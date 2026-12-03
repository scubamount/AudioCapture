"""Qualify library-catchup offline with a supplied transcribe.exe and writable scratch folder."""

import argparse
from array import array
from contextlib import closing, contextmanager
import ctypes as c
from ctypes import wintypes as w
from dataclasses import dataclass
import hashlib
import json
import os
from pathlib import Path
import shutil
import sqlite3
import struct
import subprocess
import tempfile
from time import perf_counter
import wave


RATE = 48_000
VOICE_RATE = 16_000
FRAMES_PER_MS = RATE // 1000
EPOCH_MS = 1_735_689_600_000
FIXTURE_PID = 4242
SOURCES = ("Program.exe", "Microphone")
COUNT_FIELDS = ("recordings", "transcripts", "people", "skipped")
PHASES = {"scanning", "recordings", "transcripts", "people", "done", "failed"}


def demand(condition, message):
    if not condition:
        raise AssertionError(message)


class FileInformation(c.Structure):
    _fields_ = [
        ("attributes", w.DWORD), ("created", w.FILETIME), ("accessed", w.FILETIME),
        ("modified", w.FILETIME), ("volume", w.DWORD), ("size_hi", w.DWORD),
        ("size_lo", w.DWORD), ("links", w.DWORD), ("index_hi", w.DWORD), ("index_lo", w.DWORD),
    ]


class WindowsFiles:
    def __init__(self):
        kernel = c.WinDLL("kernel32", use_last_error=True)
        self.info = kernel.GetFileInformationByHandle
        self.info.argtypes = (w.HANDLE, c.POINTER(FileInformation))
        self.info.restype = w.BOOL
        self.open = kernel.CreateFileW
        self.open.argtypes = (w.LPCWSTR, w.DWORD, w.DWORD, w.LPVOID, w.DWORD, w.DWORD, w.HANDLE)
        self.open.restype = w.HANDLE
        self.close = kernel.CloseHandle
        self.close.argtypes = (w.HANDLE,)
        self.close.restype = w.BOOL

    def identity_row(self, path):
        from msvcrt import get_osfhandle

        info = FileInformation()
        with path.open("rb") as stream:
            if not self.info(get_osfhandle(stream.fileno()), c.byref(info)):
                raise c.WinError(c.get_last_error())
        return dict(type="file_identity", file=path.name, volume=info.volume,
                    bytes=(info.size_hi << 32) | info.size_lo,
                    last_write=(info.modified.dwHighDateTime << 32) | info.modified.dwLowDateTime,
                    file_index=(info.index_hi << 32) | info.index_lo)

    @contextmanager
    def writer_open(self, path):
        # GENERIC_WRITE, share everything, OPEN_EXISTING. No bytes are written. A reader
        # pinning FILE_SHARE_READ will still get a sharing violation until this closes.
        handle = self.open(str(path), 0x40000000, 7, None, 3, 0x80, None)
        if handle == c.c_void_p(-1).value:
            raise c.WinError(c.get_last_error())
        try:
            yield
        finally:
            if not self.close(handle):
                raise c.WinError(c.get_last_error())


def json_bytes(value):
    return json.dumps(value, separators=(",", ":")).encode("utf-8")


def json_lines(path, rows):
    path.write_bytes(b"\n".join(json_bytes(row) for row in rows) + b"\n")


def set_modified(path, unix_ms):
    ns = unix_ms * 1_000_000
    os.utime(path, ns=(ns, ns))


def sha256(path):
    return hashlib.sha256(path.read_bytes()).hexdigest()


def native_id(unix_ms):
    return str((unix_ms * 1_000_000 << 32) | FIXTURE_PID)


@dataclass(frozen=True)
class Recording:
    ident: str
    session: str
    first: int
    end: int
    started_at: int
    ended_at: int
    paths: tuple


def recording(directory, native, number, *, interval=None, mono16=None, timeline_file=True):
    started = EPOCH_MS + number * 60_000
    if mono16 is None:
        duration, rate, channels = 1250, RATE, 2
    else:
        rate, channels = VOICE_RATE, 1
        size = len(mono16[0])
        demand(len(mono16) == len(SOURCES) and all(len(pcm) == size for pcm in mono16)
               and size % (rate // 1000 * 2) == 0, "Expected equally long whole-millisecond mono PCM16 stems")
        duration = size // (rate // 1000 * 2)
    first = (7 + number) * RATE + 17
    frames = duration * FRAMES_PER_MS
    ident = native_id(started)
    session = f"session-{FIXTURE_PID}-{native_id(started - first // FRAMES_PER_MS)}"
    rec = Recording(ident, session, first, first + frames, started, started + duration,
                    tuple(directory / f"{source}-{i + 1}-{ident}.wav" for i, source in enumerate(SOURCES)))
    # Delayed finalization: modification time is deliberately not the recording clock.
    flushed_at = rec.ended_at + 15_000
    timeline = [
        dict(v=1, type="recording", recording=ident, session=session, start=first, rate=RATE,
             sources=list(SOURCES), outputs=[dict(file=p.name, source=i) for i, p in enumerate(rec.paths)],
             format="wav", output_rate=rate, seek_precision="pcm-frame", mapped_from=first,
             saved_at_mapped_from=0),
        dict(type="span", start=first, end=rec.end, saved=0, kind="saved"),
    ]
    if interval:
        timeline.append(dict(type="transcript", interval=interval, start=first, end=rec.end))
    for i, path in enumerate(rec.paths):
        sample = 100 * number + i + 1
        with wave.open(str(path), "wb") as wav:
            wav.setparams((channels, 2, rate, 0, "NONE", "not compressed"))
            wav.writeframes(struct.pack("<hh", sample, -sample) * frames if mono16 is None else mono16[i])
        set_modified(path, flushed_at)
        manifest = path.with_suffix(".segments.jsonl")
        # FileOutput receives stereo input and divides its segment counters by output channels.
        json_lines(manifest, [dict(path=str(path), start_frame=0, frames=frames * 2 // channels)])
        set_modified(manifest, flushed_at)
        timeline.extend([native.identity_row(path),
                         dict(type="pcm_part", file=path.name, first_sample=0, samples=frames * rate // RATE, rate=rate)])
    timeline.append(dict(type="end", end=rec.end, saved_frames=frames, complete=True))
    if timeline_file:
        path = directory / f"Recording-{ident}.timeline.jsonl"
        json_lines(path, timeline)
        set_modified(path, flushed_at)
    return rec


def live_index(directory, session, interval, first, end, ended_at, passages, *, linked=None, number=0):
    sources = SOURCES if linked else tuple(dict.fromkeys(row[0] for row in passages))
    rows = [dict(type="begin", schema=1, session=session, interval=interval,
                 start_frame=first, sources=list(sources))]
    rendered = [f"Audio Capture | session {session} | transcript {interval}"]
    for i, (source, a, b, text) in enumerate(passages, 1):
        chunk = dict(id=f"chunk-{i}", source=source, start_frame=a, end_frame=b)
        rows.extend([dict(type="request", **chunk),
                     dict(type="speech", **chunk, text=text, speaker=None,
                          segments=[dict(start_frame=a, end_frame=b, speaker=None, text=text)])])
        seconds = a // RATE
        rendered.append(f"{seconds // 60:02}:{seconds % 60:02} {source}: {text}")
    if linked:
        rows.append(dict(type="recording", id=linked.ident, start_frame=linked.first, end_frame=linked.end))
    rows.append(dict(type="end", cutoff_frame=end, incomplete=False, speech_entries=len(passages), gaps=0))
    stem = f"Transcript-{interval}" + (f"-{number}" if number else "")
    index = directory / f"{stem}.segments.jsonl"
    json_lines(index, (dict(row, sequence=i) for i, row in enumerate(rows, 1)))
    set_modified(index, ended_at)
    if not linked:
        return index, None
    text = directory / f"{stem}.txt"
    text.write_bytes(("\n".join([*rendered, "[Status] Complete"]) + "\n").encode("utf-8"))
    set_modified(text, ended_at)
    return index, text


def absolute_passages(first, passages):
    # Land inside the millisecond bins, not on their edges: start rounds down, end up,
    # and the nonaligned recording origin has to be subtracted *before* rounding.
    inset = FRAMES_PER_MS - 1
    return [(source, first + a * FRAMES_PER_MS + inset, first + b * FRAMES_PER_MS - inset, text)
            for source, a, b, text in passages]


def orphan_index(directory, label, ended_at, passage):
    first = 18 * RATE + 11
    index, _ = live_index(directory, f"session-{label}", f"live-{label}", first, first + RATE, ended_at,
                          absolute_passages(first, [passage]))
    return index


def batch_pair(audio, model, cues, *, receipt=True):
    # Match jobs.rs::process_part: hash the request tuple, not just the WAV. The raw
    # provider response has no input identity; the completed local job records it.
    source = sha256(audio)
    native_input = "\\\\?\\" + str(audio.resolve())
    endpoint = "fixture.invalid/transcriptions"
    ident = hashlib.sha256(json_bytes([native_input, source, source, None, endpoint, model, None, True])).hexdigest()
    segments = [dict(start=a / 1000, end=b / 1000, text=text) for a, b, text in cues]
    text = " ".join(cue[2] for cue in cues)
    prefix = f"{audio.stem}-{ident[:16]}"
    txt = audio.with_name(f"{prefix}.txt")
    txt.write_bytes(text.encode("utf-8"))
    index = audio.with_name(f"{prefix}.json")
    index.write_bytes(json_bytes(dict(text=text, segments=segments)))
    if receipt:
        jobs = audio.parent / ".audio-capture-jobs"
        jobs.mkdir(exist_ok=True)
        (jobs / f"{ident}.json").write_bytes(json_bytes(dict(version=1, identity=ident, status="complete",
            input=native_input, source_sha256=source, endpoint=endpoint, model=model, language=None,
            timestamps=True, text="\\\\?\\" + str(txt), json="\\\\?\\" + str(index),
            chunk_offset_frames=None, chunk_frames=None)))
    return index


class Workspace:
    def __init__(self, root, exe):
        self.root = root
        self.worker = root / "transcribe.exe"
        shutil.copyfile(exe, self.worker)  # Deliberately no adjacent settings or shipped models.
        profile = root / "Profile"
        local = profile / "Local"
        roaming = profile / "Roaming"
        temp = root / "Temp"
        state = root / "State"
        self.app = local / "AudioCaptureRust"
        self.default_transcripts = self.app / "Transcripts"
        self.cache = self.app / "live-v1"
        self.recordings = root / "Saved recordings"
        self.transcripts = root / "Custom transcripts"
        self.publication = root / "Published elsewhere"
        self.db = root / "Library.db"
        for path in (roaming, temp, state, self.default_transcripts, self.cache,
                     self.recordings, self.transcripts, self.publication):
            path.mkdir(parents=True)
        self.env = {name: os.environ[name] for name in ("SystemRoot", "WINDIR", "SystemDrive", "COMSPEC",
                    "NUMBER_OF_PROCESSORS", "PROCESSOR_ARCHITECTURE") if name in os.environ}
        self.env.update(PATH="", LOCALAPPDATA=str(local), APPDATA=str(roaming), USERPROFILE=str(profile),
                        HOME=str(profile), HOMEDRIVE=profile.drive, HOMEPATH=str(profile)[len(profile.drive):],
                        TEMP=str(temp), TMP=str(temp), TMPDIR=str(temp), AUDIO_CAPTURE_ARCHIVE=str(self.db),
                        AUDIO_CAPTURE_STATE_DIR=str(state))
        self.settings = self.app / "settings.json"
        self.settings.write_bytes(json_bytes(dict(version=1, settings=dict(folder=str(self.recordings),
                                  transcript_output_folder=str(self.transcripts)))))

    def fixture_signatures(self):
        paths = [self.settings]
        for folder in (self.recordings, self.transcripts, self.default_transcripts, self.cache, self.publication):
            paths.extend(path for path in folder.rglob("*") if path.is_file())
        signatures = {}
        for path in paths:
            stat = path.stat()
            signatures[path.relative_to(self.root)] = (stat.st_size, stat.st_mtime_ns, stat.st_ino, sha256(path))
        return signatures

    def assert_fixtures(self, before):
        after = self.fixture_signatures()
        changed = sorted(str(p) for p in before.keys() | after.keys() if before.get(p) != after.get(p))
        demand(not changed, f"Catchup added, removed, or modified input files: {changed}")

    def invoke(self, *args, env=None):
        start = perf_counter()
        result = subprocess.run([self.worker, "library-catchup", *args], cwd=self.root,
                                env=self.env if env is None else env, stdin=subprocess.DEVNULL,
                                capture_output=True, encoding="utf-8", timeout=60,
                                creationflags=subprocess.CREATE_NO_WINDOW)
        return result, perf_counter() - start

    def progress(self, label, *flags, env=None, failed=False, allow_stderr=False):
        result, elapsed = self.invoke("--json", *flags, env=env)
        diagnosis = f"{label}: exit {result.returncode}\nstdout: {result.stdout[-4000:]}\nstderr: {result.stderr[-4000:]}"
        demand(result.returncode == int(failed), diagnosis)
        if failed:
            demand(result.stderr.strip(), f"Missing fatal diagnostic on stderr: {diagnosis}")
        elif not allow_stderr:
            demand(not result.stderr, diagnosis)
        lines = result.stdout.splitlines()
        demand(lines, f"Missing JSON Progress: {diagnosis}")
        try:
            events = [json.loads(line) for line in lines]
        except json.JSONDecodeError as error:
            raise AssertionError(f"Invalid JSON Progress: {diagnosis}") from error
        previous = (0,) * len(COUNT_FIELDS)
        for event in events:
            demand(isinstance(event, dict) and event.get("phase") in PHASES, f"Unknown Progress: {event}")
            demand(isinstance(event.get("message"), str) and event["message"].strip(), f"Missing message: {event}")
            for name in ("done", "total", *COUNT_FIELDS):
                value = event.get(name)
                demand(type(value) is int and 0 <= value < 2**32, f"Invalid {name}: {event}")
            demand(event["done"] <= event["total"], f"Progress exceeds total: {event}")
            counts = tuple(event[name] for name in COUNT_FIELDS)
            demand(all(before <= now for before, now in zip(previous, counts)), f"Counts went backwards: {event}")
            previous = counts
        terminal = [event["phase"] for event in events if event["phase"] in ("done", "failed")]
        expected = "failed" if failed else "done"
        demand(terminal == [expected] and events[-1]["phase"] == expected, f"Missing final {expected}: {diagnosis}")
        print(f"{label} ({elapsed:.3f}s): Progress {lines[-1]}", flush=True)
        return events, elapsed

    def archive_live(self, path, *, success=True):
        result = subprocess.run([self.worker, "archive-live", path], cwd=self.root, env=self.env,
                                stdin=subprocess.DEVNULL, capture_output=True, encoding="utf-8",
                                timeout=30, creationflags=subprocess.CREATE_NO_WINDOW)
        demand((result.returncode == 0) == success, (result.stdout, result.stderr))
        return result.stdout

    def database(self):
        return closing(sqlite3.connect(self.db.as_uri() + "?mode=ro", uri=True))


def expect_added(events, recordings, transcripts, *, people=0, skipped=None):
    last = events[-1]
    demand(tuple(last[key] for key in COUNT_FIELDS[:3]) == (recordings, transcripts, people),
           f"Expected {recordings} recordings, {transcripts} transcripts, {people} new people; got {last}")
    if skipped is not None:
        demand(last["skipped"] == skipped, f"Expected {skipped} skipped inputs; got {last}")


def snapshot(db):
    # Only archive rows that drive user-visible data; never read the catchup ledger.
    queries = {
        "windows": "id, origin, title, started_at, ended_at, state, revision",
        "sources": "id, window_id, display_name, kind, started_at, ended_at, state",
        "segments": "id, window_id, source_id, seq, path, start_ms, duration_ms, bytes, sha256, state",
        "transcripts": "id, window_id, revision, engine, state",
        "turns": "id, transcript_id, window_id, source_id, start_ms, end_ms, text, person_id",
    }
    return {table: db.execute(f"SELECT {columns} FROM {table} ORDER BY id").fetchall()
            for table, columns in queries.items()}


def expect_sizes(data, **expected):
    sizes = {key: len(data[key]) for key in expected}
    demand(sizes == expected, f"Archive row counts: expected {expected}, got {sizes}")


def path_key(path):
    # Do not follow a path supplied by the database merely to compare it.
    raw = str(path)
    if raw.startswith("\\\\?\\UNC\\"):
        raw = "\\\\" + raw[8:]
    return os.path.normcase(os.path.normpath(raw.removeprefix("\\\\?\\")))


def expect_recording(db, rec):
    by_path = {path_key(path): (label, path) for label, path in zip(SOURCES, rec.paths)}
    observed = [row for row in db.execute("""SELECT w.id, w.started_at, w.ended_at, w.state,
                s.display_name, a.path, a.start_ms, a.duration_ms, a.bytes, a.sha256
                FROM segments a JOIN windows w ON w.id=a.window_id
                JOIN sources s ON s.id=a.source_id AND s.window_id=w.id""") if path_key(row[5]) in by_path]
    owners = {row[0] for row in observed}
    demand(len(observed) == len(by_path) and {path_key(row[5]) for row in observed} == by_path.keys()
           and len(owners) == 1, f"Expected both distinct files in one recording: {observed}")
    window = next(iter(owners))
    for _, started, ended, state, label, path, offset, duration, size, sha in observed:
        source, fixture = by_path[path_key(path)]
        demand((started, ended, state, label, offset, duration, size, sha) ==
               (rec.started_at, rec.ended_at, "complete", source, 0, rec.ended_at - rec.started_at,
                fixture.stat().st_size, sha256(fixture)), f"Wrong saved recording data: {observed}")
    labels = db.execute("SELECT display_name FROM sources WHERE window_id=? ORDER BY display_name", (window,)).fetchall()
    demand(labels == [(source,) for source in sorted(SOURCES)], f"Expected exactly two named sources: {labels}")
    return window


def expect_turns(db, window, expected):
    actual = db.execute("""SELECT s.display_name, t.start_ms, t.end_ms, t.text
                            FROM turns t LEFT JOIN sources s ON s.id=t.source_id AND s.window_id=t.window_id
                            WHERE t.window_id=? ORDER BY t.start_ms, t.end_ms, t.text""", (window,)).fetchall()
    demand(actual == list(expected), f"Wrong transcript source, time, or text: expected {expected}, got {actual}")


def expect_orphan(db, ended_at, passage):
    matches = db.execute("""SELECT w.id, w.started_at, w.ended_at, w.state
                            FROM windows w JOIN turns t ON t.window_id=w.id WHERE t.text=?""", (passage[3],)).fetchall()
    demand(len(matches) == 1 and matches[0][1:] == (ended_at - 1000, ended_at, "complete"),
           f"The orphan live transcript did not retain its own clock: {matches}")
    window = matches[0][0]
    demand(db.execute("SELECT count(*) FROM segments WHERE window_id=?", (window,)).fetchone() == (0,),
           "The orphan transcript was given a recording it did not have")
    expect_turns(db, window, [passage])
    return window


def expect_no_people(db):
    tables = ("people", "voice_samples", "match_suggestions", "people_voice_evidence", "people_voice_profiles",
              "people_voice_passages", "people_voice_assignments", "people_voice_history")
    nonempty = [name for name in tables if db.execute(f"SELECT 1 FROM {name} LIMIT 1").fetchone()]
    demand(not nonempty, f"Missing models must not create People data: {nonempty}")
    demand(not db.execute("SELECT 1 FROM turns WHERE person_id IS NOT NULL LIMIT 1").fetchone(),
           "Missing models must not attach a person to a passage")


def check(exe, root, *, phase_one):
    workspace = Workspace(root, exe)
    native = WindowsFiles()
    next_db = root / "Next library.db"
    empty, _ = workspace.progress("Create another private library before adding fixtures",
                                  env=dict(workspace.env, AUDIO_CAPTURE_ARCHIVE=str(next_db)))
    expect_added(empty, 0, 0, skipped=0)
    interval = "live-fixture-publication"
    primary = recording(workspace.recordings, native, 1, interval=interval)
    live_turns = [(SOURCES[0], 125, 375, "The synthetic program begins."),
                  (SOURCES[1], 500, 875, "The synthetic microphone replies.")]
    pad = 250 * FRAMES_PER_MS
    index, text = live_index(workspace.publication, primary.session, interval, primary.first - pad,
                             primary.end + pad, primary.ended_at + 250,
                             absolute_passages(primary.first, live_turns), linked=primary, number=2)
    receipt = workspace.cache / f"interval-{interval}"
    receipt.mkdir()
    (receipt / "interval.json").write_bytes(json_bytes(dict(schema=1, session=primary.session,
         interval=interval, start=primary.first - pad, sources=list(SOURCES), output=str(workspace.publication))))
    (receipt / "writer.lock").touch()
    (receipt / "published.json").write_bytes(json_bytes(dict(interval=interval, number=2,
         directory=str(workspace.publication), text_sha256=sha256(text), journal_sha256=sha256(index))))
    orphan = (SOURCES[1], 200, 625, "An orphan transcript has its own clock.")
    orphan_end = EPOCH_MS + 20_000
    orphan_index(workspace.default_transcripts, "fixture-orphan", orphan_end, orphan)

    original = workspace.fixture_signatures()
    initial, _ = workspace.progress("Recording, published receipt, and orphan")
    expect_added(initial, 1, 2, skipped=0)
    demand(initial[0]["phase"] == "scanning", f"Missing scanning progress: {initial}")
    for phase in ("recordings", "transcripts"):
        demand(any(e["phase"] == phase and e["done"] == e["total"] > 0 for e in initial),
               f"Missing {phase} progress for new inputs: {initial}")
    with workspace.database() as db:
        original_window = expect_recording(db, primary)
        open_id, = db.execute("SELECT library_uuid FROM archive_identity WHERE singleton=1").fetchone()
        expect_turns(db, original_window, live_turns)
        demand(expect_orphan(db, orphan_end, orphan) != original_window, "Orphan was attached to recorded audio")
        expect_sizes(snapshot(db), windows=2, sources=3, segments=2, transcripts=2, turns=3)
    workspace.assert_fixtures(original)
    message = workspace.archive_live(index)
    demand("already in the library" in message.lower() and original_window in message,
           f"archive-live did not reuse the real recording: {message}")
    with workspace.database() as db:
        expect_sizes(snapshot(db), windows=2, sources=3, segments=2, transcripts=2, turns=3)

    secondary = recording(workspace.recordings, native, 2)
    batch = [(125, 375, "The batch transcript starts on the microphone."),
             (625, 875, "A second batch cue remains timed.")]
    batch_pair(secondary.paths[1], "9f42cb7315ad0e60", batch)
    original = workspace.fixture_signatures()
    # Settings chose B for the next start; the running desktop still owns A.
    no_override = workspace.env.copy()
    del no_override["AUDIO_CAPTURE_ARCHIVE"]
    (workspace.app / "library.json").write_bytes(json_bytes(dict(version=1, settings=dict(
        archive=str(next_db), setup_complete=True, prefer_people=True, prefer_server=False))))
    def next_files():
        return {p.name: sha256(p) for p in root.glob(next_db.name + "*")}
    unchanged = next_files()
    wrong, _ = workspace.progress("Correct path but wrong library identity", "--people",
                                  "--existing-library", next_db, "--archive-id", open_id,
                                  env=no_override, failed=True)
    expect_added(wrong, 0, 0, skipped=0)
    demand("does not match the approved library" in wrong[-1]["message"], wrong)
    demand(next_files() == unchanged, "A UUID mismatch changed the other database or its sidecars")
    added, _ = workspace.progress("Pinned library A, independent recording and paired batch outputs",
                                  "--existing-library", workspace.db, "--archive-id", open_id,
                                  env=no_override)
    demand(next_files() == unchanged, "Pinned catch-up touched the library selected for the next start")
    expect_added(added, 1, 1, skipped=0)
    with workspace.database() as db:
        batch_window = expect_recording(db, secondary)
        demand(batch_window != original_window, "Independent recordings were merged")
        expect_turns(db, batch_window, [(SOURCES[1], *cue) for cue in batch])
        expect_turns(db, original_window, live_turns)
        expect_no_people(db)
        populated = snapshot(db)
        expect_sizes(populated, windows=3, sources=5, segments=4, transcripts=3, turns=5)

    repeat, _ = workspace.progress("Unchanged replay")
    expect_added(repeat, 0, 0, skipped=0)
    plain, elapsed = workspace.invoke()
    demand(plain.returncode == 0 and not plain.stderr and plain.stdout.splitlines() == [repeat[-1]["message"]],
           f"Plain CLI did not emit only the final message: {plain.returncode}, {plain.stdout!r}, {plain.stderr!r}")
    print(f"Plain CLI ({elapsed:.3f}s): {plain.stdout.rstrip()}", flush=True)

    bad_library = root / "Not a library.db"
    bad_bytes = b"not a SQLite library\n"
    bad_library.write_bytes(bad_bytes)
    failed, _ = workspace.progress("Invalid library (expected failure)", failed=True,
                                   env=dict(workspace.env, AUDIO_CAPTURE_ARCHIVE=str(bad_library)))
    expect_added(failed, 0, 0)
    demand(bad_library.read_bytes() == bad_bytes, "A failing run changed the selected file")
    with workspace.database() as db:
        demand(snapshot(db) == populated, "Replay or a failing run changed the archive")
        expect_no_people(db)
    workspace.assert_fixtures(original)

    retry = (SOURCES[0], 125, 750, "A busy transcript can be imported on retry.")
    retry_end = EPOCH_MS + 30_000
    locked = orphan_index(workspace.transcripts, "fixture-retry", retry_end, retry)
    original = workspace.fixture_signatures()
    with native.writer_open(locked):
        busy, _ = workspace.progress("Busy transcript", allow_stderr=True)
        expect_added(busy, 0, 0, skipped=1)
        demand(any(locked.name in event["message"] for event in busy), f"No diagnostic for busy input: {busy}")
    with workspace.database() as db:
        demand(snapshot(db) == populated, "Busy transcript changed archive rows before it could be read")
    workspace.assert_fixtures(original)
    unlocked, _ = workspace.progress("Same transcript after releasing the writer")
    expect_added(unlocked, 0, 1, skipped=0)
    with workspace.database() as db:
        expect_orphan(db, retry_end, retry)
        populated = snapshot(db)
        expect_sizes(populated, windows=4, sources=6, segments=4, transcripts=4, turns=6)
    workspace.assert_fixtures(original)

    # A completed batch with no speech can have an empty TXT and a valid JSON response
    # with no cues. Prime 1,024 small known sidecars without creating 512 library entries.
    known_empty = batch_pair(secondary.paths[1], f"{0:016x}", [], receipt=False)
    for i in range(1, 512):
        batch_pair(secondary.paths[1], f"{i:016x}", [], receipt=False)
    original = workspace.fixture_signatures()
    cold, cold_s = workspace.progress("Prime 1,024 empty batch sidecars")
    expect_added(cold, 0, 0, skipped=512)
    # A stopwatch alone cannot distinguish a fast reparse from a metadata-only scan.
    # Neither a known empty response nor known recording bytes should be reopened here.
    with native.writer_open(known_empty), native.writer_open(secondary.paths[1]):
        warm, warm_s = workspace.progress("No-change replay with 1,024 known sidecars")
    expect_added(warm, 0, 0, skipped=0)
    print(f"Sidecar scan timing: {cold_s:.3f}s first scan, {warm_s:.3f}s unchanged", flush=True)
    with workspace.database() as db:
        demand(snapshot(db) == populated, "Known sidecar replay changed recordings or transcripts")
        expect_no_people(db)
    workspace.assert_fixtures(original)

    if not phase_one:
        # Missing optional models must not prevent normal catchup of a new recording.
        third = recording(workspace.recordings, native, 3)
        original = workspace.fixture_signatures()
        people, _ = workspace.progress("New recording without People models", "--people")
        expect_added(people, 1, 0)
        reason = people[-1]["message"].lower()
        unavailable = ("missing", "unavailable", "unable", "could not", "cannot", "not ", "no verified",
                       "require", "need", "install", "set up", "setup")
        demand("people" in reason and "model" in reason and any(word in reason for word in unavailable),
               f"Expected an explicit reason People could not run: {people[-1]}")
        with workspace.database() as db:
            expect_recording(db, third)
            expect_sizes(snapshot(db), windows=5, sources=8, segments=6, transcripts=4, turns=6)
            expect_no_people(db)
        workspace.assert_fixtures(original)


def check_live_recovery_and_import_order(exe, root):
    root.mkdir()
    workspace = Workspace(root, exe)
    interval = "live-recovered"
    draft = workspace.transcripts / f"Transcript-{interval}-draft_scratch.partial.txt"
    draft.write_text("Unsealed private draft.", encoding="utf-8")
    ignored, _ = workspace.progress("Interrupted live draft")
    expect_added(ignored, 0, 0, skipped=0)
    (workspace.transcripts / f"Transcript-{interval}.txt").write_text("No sealed index yet.", encoding="utf-8")
    unsealed, _ = workspace.progress("Live text without a sealed index")
    expect_added(unsealed, 0, 0, skipped=1)
    with workspace.database() as db:
        expect_sizes(snapshot(db), windows=0, transcripts=0, turns=0)
    rec = recording(workspace.recordings, WindowsFiles(), 5, interval=interval)
    turns = [(SOURCES[1], 125, 750, "The recovered publication.")]
    index, _ = live_index(workspace.transcripts, rec.session, interval, rec.first, rec.end, rec.ended_at,
                          absolute_passages(rec.first, turns), linked=rec)
    workspace.archive_live(index)
    caught, _ = workspace.progress("Catch-up after archive-live")
    expect_added(caught, 1, 0, skipped=0)
    with workspace.database() as db:
        window = expect_recording(db, rec)
        expect_turns(db, window, turns)
        settled = snapshot(db)
        expect_sizes(settled, windows=1, transcripts=1, turns=1)
    message = workspace.archive_live(index)
    demand("already in the library" in message.lower() and window in message, message)
    expect_added(workspace.progress("Same recovered publication")[0], 0, 0, skipped=0)
    # A different, still sealed file reusing that session/interval is not an idempotent replay.
    index.write_bytes(index.read_bytes().replace(b"The recovered publication.", b"Other publication."))
    workspace.archive_live(index, success=False)
    with workspace.database() as db:
        demand(snapshot(db) == settled, "A duplicate or conflicting journal changed the existing projection")


VOICE_FILES = tuple(f"alkove-{kind}-1.alk" for kind in ("cue", "timbre", "focus"))
SPOKEN = ("The morning train carries letters across the valley.",
          "Our silver lantern shines beside the garden gate.",
          "The little boat returns to the quiet harbor.")


def pack_signatures(folder):
    return {name: ((folder / name).stat().st_mtime_ns, sha256(folder / name)) for name in VOICE_FILES}


def install_voice_pack(workspace, assets):
    # The full offline installer additionally requires Whisper. This test does not
    # transcribe: stage only the three supplied People assets and ask the worker to verify its pins.
    pack = workspace.app / "models" / "alkove-1" / "v1"
    pack.mkdir(parents=True)
    for name in VOICE_FILES:
        shutil.copyfile(assets / name, pack / name)
    result = subprocess.run([workspace.worker, "local-setup", "status"], env=workspace.env, cwd=workspace.root,
                            stdin=subprocess.DEVNULL, capture_output=True, encoding="utf-8", timeout=60,
                            creationflags=subprocess.CREATE_NO_WINDOW)
    demand(result.returncode == 0, f"Offline model verification failed: {result.stderr}")
    status = json.loads(result.stdout)
    demand(path_key(status["model_dir"]) == path_key(pack) and status["people"] == "ready"
           and status["people_models"] == dict.fromkeys(VOICE_FILES, "ready"),
           f"The worker did not verify all three private People models: {status}")
    return pack


def synthetic_passages(workspace, voice=0, phrases=SPOKEN):
    # The synthesizer writes WAVs, never plays through a speaker or opens a microphone.
    script = r"""
$ErrorActionPreference = 'Stop'
Add-Type -AssemblyName System.Speech
$s = [System.Speech.Synthesis.SpeechSynthesizer]::new()
try {
    $s.SetOutputToNull()
    $voices = @($s.GetInstalledVoices() | Where-Object {
        $_.Enabled -and $_.VoiceInfo.Culture.TwoLetterISOLanguageName -eq 'en'
    })
    $n = [int]$env:FIXTURE_VOICE
    if ($n -ge $voices.Count) { throw 'This test needs two installed English SAPI voices.' }
    $s.SelectVoice($voices[$n].VoiceInfo.Name)
    $s.Rate = 1
    $format = [System.Speech.AudioFormat.SpeechAudioFormatInfo]::new(16000, 'Sixteen', 'Mono')
    foreach ($row in (ConvertFrom-Json ([Console]::In.ReadToEnd()))) {
        $s.SetOutputToWaveFile($row.path, $format)
        $s.Speak($row.words)
        $s.SetOutputToNull()
    }
} finally { $s.Dispose() }
"""
    speech_dir = workspace.root / f"Synthetic speech {voice}"
    speech_dir.mkdir()
    inputs = [dict(path=str(speech_dir / f"phrase-{i}.wav"), words=words) for i, words in enumerate(phrases)]
    powershell = Path(workspace.env["SystemRoot"]) / "System32/WindowsPowerShell/v1.0/powershell.exe"
    result = subprocess.run([powershell, "-NoLogo", "-NoProfile", "-NonInteractive", "-Command", script],
                            input=json_bytes(inputs), capture_output=True, env=dict(workspace.env, FIXTURE_VOICE=str(voice)), cwd=speech_dir,
                            timeout=60, creationflags=subprocess.CREATE_NO_WINDOW)
    demand(result.returncode == 0, f"Synthetic speech failed: {result.stderr.decode(errors='replace')}")
    # Distinct short phrases, separated by more than four seconds of silence. Put real waveform
    # on the second source; a worker reading the first source instead cannot pass the PCM check.
    slot = 8 * VOICE_RATE
    mic = bytearray(2 * slot * len(inputs))
    cues = []
    for i, row in enumerate(inputs):
        with wave.open(row["path"], "rb") as wav:
            demand((wav.getsampwidth(), wav.getframerate(), wav.getnchannels()) == (2, VOICE_RATE, 1),
                   "SAPI did not produce 16 kHz mono PCM16")
            samples = array("h", wav.readframes(wav.getnframes()))
        # Remove only digital lead-in and trailing silence, not spoken words.
        first = next((n for n, s in enumerate(samples) if abs(s) > 36), len(samples))
        end = next((n + 1 for n in reversed(range(len(samples))) if abs(samples[n]) > 36), first)
        length = end - first
        demand(VOICE_RATE * 3 // 2 <= length <= VOICE_RATE * 31 // 8,
               f"Expected 1.5–3.875 seconds of synthetic speech for phrase {i + 1}; got {length / VOICE_RATE:.3f}s")
        start = i * slot + VOICE_RATE // 8
        mic[2 * start:2 * (start + length)] = memoryview(samples)[first:end].cast("B")
        # Both cue ends are exactly representable in the provider's fractional-second JSON.
        unit = VOICE_RATE // 8
        cues.append((start // unit * 125, (start + length + unit - 1) // unit * 125, row["words"]))
    return mic, cues


def voice_state(db, window, rec, mic, cues, model_digest):
    evidence = db.execute("""SELECT id, window_id, session, source, label, first_frame, end_frame,
        model_id, pcm, pcm_digest, embedding, state, person_id, revision, independent
        FROM people_voice_evidence ORDER BY id""").fetchall()
    links = db.execute("""SELECT p.example_id,t.id,t.window_id,s.display_name,t.start_ms,t.end_ms,t.text,t.person_id
        FROM people_voice_passages p JOIN turns t ON t.id=p.turn_id
        JOIN sources s ON s.id=t.source_id AND s.window_id=t.window_id ORDER BY p.example_id,t.id""").fetchall()
    demand(evidence, "Verified models produced no People evidence from the recorded synthetic speech")
    demand([row[0] for row in links] == [row[0] for row in evidence],
           "Expected exactly one real, source-specific transcript passage for each retained example")
    for row, link in zip(evidence, links):
        example, owner, session, ordinal, label, a, b, model, pcm, digest, vector, _, person, _, _ = row
        _, _, turn_owner, turn_source, lo, hi, text, turn_person = link
        demand((owner, session, ordinal, label, turn_owner, turn_source) ==
               (window, rec.session, 1, SOURCES[1], window, SOURCES[1]), f"Wrong source or recording for {example}")
        demand((lo, hi, text) in cues and rec.first + lo * FRAMES_PER_MS <= a < b <= rec.first + hi * FRAMES_PER_MS
               and (turn_person is None or turn_person == person), f"Wrong transcript association for {example}")
        start, rem = divmod(a - rec.first, 3)
        samples, extra = divmod(b - a, 3)
        demand(rem == extra == 0 and VOICE_RATE <= samples <= 3 * VOICE_RATE and len(pcm) == 2 * samples,
               f"Wrong retained sample clock or duration for {example}")
        demand(pcm == memoryview(mic)[2 * start:2 * (start + samples)] and any(pcm)
               and hashlib.sha256(pcm).digest() == digest, f"Retained PCM is not the exact microphone excerpt: {example}")
        demand(model.endswith(model_digest) and len(vector) == 192 * 4 and
               0.98 <= sum(x*x for x in struct.unpack("<192f", vector)) <= 1.02,
               f"Invalid stored fingerprint or unverified model identity: {example}")
    groups = db.execute("SELECT id,display_name,state,revision FROM people ORDER BY id").fetchall()
    profiles = db.execute("SELECT person_id,model_id,samples,vector_sum FROM people_voice_profiles ORDER BY 1,2").fetchall()
    history = db.execute("SELECT id,example_id,action,old_person,new_person FROM people_voice_history ORDER BY id").fetchall()
    return groups, evidence, links, profiles, history


def check_positive_people(exe, root, assets):
    root.mkdir()
    workspace = Workspace(root, exe)
    supplied = pack_signatures(assets)
    pack = install_voice_pack(workspace, assets)
    installed = pack_signatures(pack)
    model_digest = installed["alkove-timbre-1.alk"][1]
    mic, cues = synthetic_passages(workspace)
    old_mic, old_cues = synthetic_passages(workspace, 1, SPOKEN[1:] + SPOKEN[:1])
    legacy = recording(workspace.recordings, WindowsFiles(), 6, mono16=(bytes(len(old_mic)), old_mic),
                       timeline_file=False)
    batch_pair(legacy.paths[1], "old-recording-job", old_cues)
    old_size, old_hash = legacy.paths[1].stat().st_size, sha256(legacy.paths[1])
    with wave.open(str(legacy.paths[1]), "wb") as replacement:
        replacement.setparams((1, 2, VOICE_RATE, 0, "NONE", "not compressed"))
        replacement.writeframes(mic)
    demand(legacy.paths[1].stat().st_size == old_size and sha256(legacy.paths[1]) != old_hash,
           "Expected different speech at the same path, file size and duration")
    # Even a plausible filename hash is not the missing local job receipt.
    unbound = legacy.paths[1].with_name(f"{legacy.paths[1].stem}-{sha256(legacy.paths[1])[:16]}.json")
    unbound.write_bytes(json_bytes(dict(segments=[dict(start=0, end=2, text="No original job receipt.")])))
    stale, _ = workspace.progress("Replaced legacy WAV and missing provenance, verified People models", "--people")
    expect_added(stale, 1, 2, skipped=0)
    with workspace.database() as db:
        [(owner,)] = [row[:1] for row in db.execute("SELECT window_id,path FROM segments")
                      if path_key(row[1]) == path_key(legacy.paths[1])]
        expect_turns(db, owner, [])
        words = db.execute("SELECT t.text FROM turns t JOIN windows w ON w.id=t.window_id "
                           "WHERE w.origin='catchup-batch' ORDER BY t.text").fetchall()
        demand(words == sorted([(cue[2],) for cue in old_cues] + [("No original job receipt.",)]),
               f"Unbound transcript text was lost: {words}")
        expect_no_people(db)
    rec = recording(workspace.recordings, WindowsFiles(), 4, mono16=(bytes(len(mic)), mic))
    batch_pair(rec.paths[1], "8de216f04879ba3c", cues)
    inputs = workspace.fixture_signatures()
    off, _ = workspace.progress("Verified models, ordinary catchup")
    expect_added(off, 1, 1, skipped=0)
    with workspace.database() as db:
        window = expect_recording(db, rec)
        expect_turns(db, window, [(SOURCES[1], *cue) for cue in cues])
        expect_no_people(db)
    # Change one sample in the tail beyond the chosen speech while keeping the
    # file ID, size and timestamp. A metadata or excerpt-only check would accept it.
    stem = rec.paths[1]
    stamp = stem.stat()
    def flip_tail():
        with stem.open("r+b") as f:
            f.seek(-1, os.SEEK_END)
            byte = f.read(1)[0]
            f.seek(-1, os.SEEK_END)
            f.write(bytes([byte ^ 1]))
        os.utime(stem, ns=(stamp.st_atime_ns, stamp.st_mtime_ns))
    flip_tail()
    changed, _ = workspace.progress("People refuses changed bytes with identical metadata", "--people")
    expect_added(changed, 0, 0, skipped=1)
    demand(any(e["phase"] == "people" and stem.name in e["message"] and "SHA-256" in e["message"]
               for e in changed), "The digest mismatch was not explained")
    with workspace.database() as db:
        expect_no_people(db)
    flip_tail()  # Restoring the original permits real People analysis on retry.
    on, _ = workspace.progress("Real People replay on synthetic speech", "--people")
    with workspace.database() as db:
        state = voice_state(db, window, rec, mic, cues, model_digest)
        groups, examples = len(state[0]), len(state[1])
        demand(groups > 0, "Synthetic speech produced no new People entry")
        expect_added(on, 0, 0, people=groups, skipped=0)
        archive = snapshot(db)
    again, _ = workspace.progress("Unchanged synthetic People replay", "--people")
    expect_added(again, 0, 0, skipped=0)
    with workspace.database() as db:
        demand(voice_state(db, window, rec, mic, cues, model_digest) == state and snapshot(db) == archive,
               "Unchanged replay altered People evidence, references, history, or a passage association")
    workspace.assert_fixtures(inputs)
    demand(pack_signatures(assets) == supplied and pack_signatures(pack) == installed,
           "People replay changed the supplied or privately installed model files")
    print(f"Offline People evidence: {examples} exact synthetic microphone excerpt(s); {groups} new People entries; "
          "no additions on replay.", flush=True)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("exe", type=Path, help="Path to the Windows transcribe.exe")
    parser.add_argument("scratch", type=Path, help="Existing writable directory; only a fresh child is used")
    mode = parser.add_mutually_exclusive_group()
    mode.add_argument("--phase-one", action="store_true", help="Skip only the optional --people model check")
    mode.add_argument("--voice-assets", type=Path, metavar="DIR",
                      help="Also run real synthetic speech replay using the three pinned offline .alk files in DIR")
    args = parser.parse_args()
    if os.name != "nt":
        parser.error("This qualification harness requires Windows file identity and sharing semantics.")
    exe = args.exe.resolve()
    scratch = args.scratch.resolve()
    if not exe.is_file() or not scratch.is_dir():
        parser.error("Supply an existing executable and scratch directory.")
    assets = args.voice_assets.resolve() if args.voice_assets is not None else None
    if assets is not None and not all((assets / name).is_file() for name in VOICE_FILES):
        parser.error("--voice-assets needs the directory containing all three offline People .alk files.")
    with tempfile.TemporaryDirectory(dir=scratch, prefix="ac-catchup-") as tmp:
        check(exe, Path(tmp), phase_one=args.phase_one)
        check_live_recovery_and_import_order(exe, Path(tmp) / "Live recovery")
        if assets is not None:
            check_positive_people(exe, Path(tmp) / "Positive People", assets)
    print("Catchup passed: recording times and sources, live and batch transcripts, retry, and input preservation.")


if __name__ == "__main__":
    main()
