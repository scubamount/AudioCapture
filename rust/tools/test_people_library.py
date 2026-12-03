"""Exercise a packaged Windows People library using only offline SAPI and ACL1 stdin.

    py -3 -B tools/test_people_library.py --exe STAGE/transcribe.exe --assets ALK_DIR

Keep archive.exe beside transcribe.exe. Supply the verified portable English pack,
--whisper-dir REVISION_DIR, or the official Whisper ZIP in ALK_DIR. Never supply a
recording, a profile, or a database. No recorder, audio device, or server is used.
The native People UI proof imports seed_library() to exercise real operator decisions.
"""
import argparse
from array import array
from collections import Counter, defaultdict
from contextlib import ExitStack, closing, contextmanager
from dataclasses import dataclass
import hashlib
import io
import json
import math
from pathlib import Path
import random
import re
import shutil
import sqlite3
import struct
import subprocess
import tempfile
import wave

from test_live_worker import Harness, PACKET_FRAMES, RATE, encode_audio, encode_control, index_for
from test_local_mp4 import REVISION, create_profile

HZ = RATE // 3
SLOT = 4 * HZ
ORIGIN = 73 * RATE + 17  # Not zero, a millisecond, or a globally aligned 16 kHz sample.
LABELS = ('Fixture program', 'Fixture microphone')
VOICES = ('Microsoft David Desktop', 'Microsoft Zira Desktop')
WHISPER = Path('models', 'whisper-base.en', REVISION)
WHISPER_FILES = ('config.json', 'tokenizer.json', 'model.safetensors')
WHISPER_ZIP = 'AudioCapture-Whisper-base.en-model.zip'
ALK_FILES = tuple(f'alkove-{kind}-1.alk' for kind in ('cue', 'timbre', 'focus'))
# Each clean passage is different. Both actors say the same words at least once;
# neither lexical content, source order, nor a source label identifies a speaker.
PASSAGES = (
    'The morning train carries letters across the valley.',
    'Our silver lantern shines beside the garden gate.',
    'The little boat returns to the quiet harbor.',
    'A wooden bridge joins the village and the park.',
    'Fresh apples fill the basket on the kitchen table.',
    'The blue notebook rests beside the open window.',
    'The old wagon waits outside the railway station.',
)
SAPI = r'''
$ErrorActionPreference = 'Stop'
Add-Type -AssemblyName System.Speech
$format = [System.Speech.AudioFormat.SpeechAudioFormatInfo]::new(16000, 'Sixteen', 'Mono')
$s = [System.Speech.Synthesis.SpeechSynthesizer]::new()
try {
    $s.SetOutputToNull()
    $s.Rate = 1
    foreach ($row in (ConvertFrom-Json ([Console]::In.ReadToEnd()))) {
        $s.SelectVoice($row.voice)
        $s.SetOutputToWaveFile((Join-Path (Get-Location).Path $row.file), $format)
        $s.Speak($row.words)
        $s.SetOutputToNull()
    }
} finally { $s.Dispose() }
'''
MEDIA = {'.wav', '.pcm', '.raw', '.mp3', '.mp4', '.m4a', '.wma', '.ogg', '.flac', '.opus'}


def demand(condition, message):
    if not condition:
        raise AssertionError(message)


def sha(data):
    return hashlib.sha256(data).hexdigest()


def run(exe, env, cwd, *args, ok=True, timeout=60, data=None):
    result = subprocess.run([exe, *args], cwd=cwd, env=env, input=b'' if data is None else data,
                            stdout=subprocess.PIPE, stderr=subprocess.PIPE, timeout=timeout,
                            creationflags=subprocess.CREATE_NO_WINDOW)
    if (result.returncode == 0) != ok:
        # stdout may be a WAV. Never print sample bytes or fingerprint material.
        error = result.stderr.decode('utf-8', errors='replace').strip()
        status = '' if result.stdout.startswith(b'RIFF') else result.stdout[:2000].decode('utf-8', 'replace')
        raise AssertionError(f'{Path(exe).name} {args}: exit {result.returncode}; {error}; {status}')
    return result


def stage_exes(exe, root, *, archive=True, whisper_dir=None, portable=True):
    root.mkdir()
    worker = root / 'transcribe.exe'
    shutil.copyfile(exe.resolve(strict=True), worker)
    if archive:
        shutil.copyfile(exe.with_name('archive.exe').resolve(strict=True), root / 'archive.exe')
    if portable:
        source = whisper_dir.resolve(strict=True) if whisper_dir else exe.parent / WHISPER
        if whisper_dir or source.is_dir():
            target = root / WHISPER
            target.mkdir(parents=True)
            for name in WHISPER_FILES:
                shutil.copyfile(source / name, target / name)
    return worker


class PrivateRun:
    def __init__(self, exe, root, whisper_dir=None, *, portable=True):
        self.root = root.resolve()
        self.root.mkdir()  # No existing library, profile, settings, audio, or user data accepted.
        self.output, self.env = create_profile(self.root / 'profile')
        self.env.pop('AUDIO_CAPTURE_ARCHIVE')  # Exercise real per-user default selection.
        self.app = Path(self.env['LOCALAPPDATA']) / 'AudioCaptureRust'
        self.db = self.app / 'archive' / 'archive.db'
        self.pack = self.app / 'models' / 'alkove-1' / 'v1'
        self.worker = stage_exes(exe.resolve(strict=True), self.root / 'package A',
                                 whisper_dir=whisper_dir, portable=portable)
        self.harness = Harness(self.worker, self.root)
        self.harness.env = self.env  # create_profile whitelists OS variables; no real credentials/settings.
        self.inputs = self.root / 'fixture inputs'
        self.inputs.mkdir()
        self.input_wavs = set()
        self.captures = []

    def command(self, *args, **options):
        return run(self.worker, self.env, self.root, *args, **options)

    def setup(self, *args, timeout=120):
        result = self.command('local-setup', *args, timeout=timeout)
        status = json.loads(result.stdout)
        demand(Path(status['model_dir']).resolve() == self.pack, f'People pack escaped profile: {status}')
        if status.get('whisper_dir'):
            demand(Path(status['whisper_dir']).resolve().is_relative_to(self.root),
                   f'Whisper escaped selected disposable paths: {status}')
        return status

    def copy_assets(self, src, dst):
        dst.mkdir()
        for name in ALK_FILES:
            shutil.copyfile(src / name, dst / name)
        if not (self.worker.parent / WHISPER).is_dir():
            shutil.copyfile(src / WHISPER_ZIP, dst / WHISPER_ZIP)
        return dst

    def initialize_db(self):
        r = run(self.worker.with_name('archive.exe'), self.env, self.root, 'list')
        demand(not r.stdout.strip() and self.db.is_file(), 'Private default library was not initialized empty')
        self.archive_id = library_id(self.db)

    def media_paths(self):
        return {p for p in self.root.rglob('*') if p.is_file() and p.suffix.lower() in MEDIA}

    def no_sidecar_audio(self):
        extra = self.media_paths() - self.input_wavs
        demand(not extra, f'Unexpected playable files outside the SAPI input fixture: {extra}')

    def retry(self):
        """Offer the exact original, approved utterances again, including forgotten ranges.

        A completed interval keeps an exclusive-ID recovery receipt. Discard only
        *that test receipt* through the worker, not the published transcript, DB, or
        WAL. No SQL mutation, fresh evidence identity, or made-up journal records.
        """
        def ledger():
            return (read_db(self.db, '''SELECT id,state,person_id,revision,first_frame,end_frame,
                                    length(pcm),length(embedding) FROM people_voice_evidence ORDER BY id'''),
                    read_db(self.db, 'SELECT id,example_id,action,old_person,new_person,detail FROM people_voice_history ORDER BY id'),
                    read_db(self.db, 'SELECT id,window_id,source_id,start_ms,end_ms,text,person_id FROM turns ORDER BY id'))
        recorded = ledger()
        for original in self.captures:
            before = original.index.read_bytes(), original.saved.read_bytes()
            self.command('recover-live', 'discard', original.interval, '--confirm')
            replay = capture(self, original.interval, original.slots, first=original.first,
                             remember=True, session=original.session)
            demand(replay.index.read_bytes() == before[0], 'Replay did not offer the same sealed journal')
            self.command('archive-live', original.index, '--existing-library', self.db,
                         '--archive-id', self.archive_id, '--index-sha256', original.digest)
            demand((original.index.read_bytes(), original.saved.read_bytes()) == before,
                   'Retry changed a previously published index or transcript')
        demand(ledger() == recorded, 'Replay changed a sample, decision, audit entry, or transcript association')
        for (id_,) in read_db(self.db, "SELECT id FROM people_voice_evidence WHERE state='forgotten'"):
            for focus in (False, True):
                review(self, id_, focus=focus, ok=False)


@dataclass(frozen=True)
class Clip:
    pcm: bytes  # Original known 16 kHz mono samples, before repetition to the ACL1 clock.
    actor: str | None = None
    words: str = ''
    kind: str = 'clean'


def at_48k(pcm):
    samples = array('h', pcm)
    lifted = array('h', [0]) * (3 * len(samples))
    for lane in range(3):
        lifted[lane::3] = samples
    return lifted.tobytes()


def synthesize(f, indices):
    indices = tuple(indices)
    params = [dict(voice=voice, file=f'sapi-{v}-{i}.wav', words=PASSAGES[i])
              for v, voice in enumerate(VOICES) for i in indices]
    powershell = Path(f.env['SystemRoot']) / 'System32/WindowsPowerShell/v1.0/powershell.exe'
    run(powershell, f.env, f.inputs, '-NoLogo', '-NoProfile', '-NonInteractive', '-Command', SAPI,
        data=json.dumps(params).encode('ascii'), timeout=60)
    result = {}
    for row in params:
        path = f.inputs / row['file']
        f.input_wavs.add(path)
        with wave.open(str(path), 'rb') as wav:
            demand((wav.getframerate(), wav.getsampwidth(), wav.getnchannels()) == (HZ, 2, 1),
                   f'Unexpected SAPI format: {path.name}')
            samples = array('h', wav.readframes(wav.getnframes()))
        # Remove only the long digital silence SAPI appends, not words. Never
        # truncate a long recording to manufacture a duration or matching score.
        begin = next((i for i, n in enumerate(samples) if abs(n) > 36), len(samples))
        end = next((i + 1 for i in reversed(range(len(samples))) if abs(samples[i]) > 36), begin)
        length = end - begin
        demand(HZ * 3 // 2 < length <= SLOT - HZ // 8,
               f'{row["file"]}: expected 1.5–3.875s voiced passage, observed {length / HZ:.3f}s')
        data = (bytes(HZ // 16 * 2) + samples[begin:end].tobytes()).ljust(SLOT * 2, b'\0')
        v = VOICES.index(row['voice'])
        i = PASSAGES.index(row['words'])
        result[v, i] = Clip(data, ('D', 'Z')[v], row['words'])
    f.wav = f.inputs / 'synthetic-live-48k.wav'
    with wave.open(str(f.wav), 'wb') as wav:
        wav.setparams((1, 2, RATE, 0, 'NONE', 'not compressed'))
        wav.writeframes(at_48k(result[0, indices[0]].pcm))
    f.input_wavs.add(f.wav)
    return result


def seed_pairs(clips, indices):
    pairs = []
    for i in indices:
        # Same voice appears on both routes; first simultaneous pair says identical words.
        a, b = clips[0, i], clips[1, i]
        pairs.append((b, a) if i % 2 else (a, b))
    return pairs


@dataclass
class Capture:
    interval: str
    session: str
    first: int
    slots: list
    saved: Path
    index: Path
    rows: list
    window: str | None
    digest: str
    retry: tuple | None


def read_db(db, sql, params=()):
    # mode=ro refuses absent DBs. Do not create fixture facts by writing test SQL.
    with closing(sqlite3.connect(db.resolve(strict=True).as_uri() + '?mode=ro', uri=True)) as conn:
        return conn.execute(sql, params).fetchall()


def guided_retry(warning, index, db, archive_id, digest):
    """Validate the emitted PowerShell command; never execute untrusted warning text as a script."""
    commands = [line for line in warning.splitlines() if line.startswith('transcribe archive-live ')]
    demand(len(commands) == 1, ('Missing or ambiguous guided recovery command', warning))
    def literal(path):
        return "'" + ''.join(c * (2 if c in "'‘’‚‛" else 1) for c in str(path)) + "'"
    prefix = f'transcribe archive-live {literal(index)} --existing-library {literal(db)} '
    line, = commands
    demand(line.startswith(prefix), ('Guided recovery names different output or library', line))
    fields = line[len(prefix):].split()
    demand(len(fields) == 4 and dict(zip(fields[::2], fields[1::2])) ==
           {'--archive-id': archive_id, '--index-sha256': digest},
           ('Guided recovery does not pin both the granted UUID and verified journal', line))
    return ('archive-live', index, '--existing-library', db, *fields)


def library_id(db, *, checkpointed=False):
    sql = 'SELECT library_uuid FROM archive_identity WHERE singleton=1'
    if checkpointed:
        # Only immediately after the initializing writer has closed, before any other SQLite connection.
        with closing(sqlite3.connect(db.resolve(strict=True).as_uri() + '?mode=ro&immutable=1', uri=True)) as conn:
            rows = conn.execute(sql).fetchall()
    else:
        rows = read_db(db, sql)
    demand(len(rows) == 1 and isinstance(rows[0][0], str) and bool(rows[0][0]),
           'Initialized archive did not expose its persistent library identity')
    return rows[0][0]


def live_args(f, session, interval, sources, remember, archive, archive_id):
    # Match a native local Start without forcing the worker's timestamp option.
    args = ['live', '--local', '--confirmed', '--output-dir', f.output,
            '--session-id', session, '--interval-id', interval, '--archive-to', archive, '--archive-id', archive_id]
    if remember:
        args.append('--remember-people')
    for label in sources:
        args += ['--source', label]
    return args


@contextmanager
def busy_archive(db):
    # No DML, no schema changes, no replacement database. mode=rw refuses to create one.
    with closing(sqlite3.connect(db.resolve(strict=True).as_uri() + '?mode=rw', uri=True,
                                 isolation_level=None, timeout=5)) as lock:
        lock.execute('BEGIN IMMEDIATE')
        try:
            yield
        finally:
            lock.execute('ROLLBACK')
            demand(lock.total_changes == 0, 'The contention fixture modified a database row')


def capture(f, interval, slots, *, first=ORIGIN, remember=False, session='fixture-session',
            archive_to=None, archive_id=None, archive_state='saved', duplicate_packet=False, busy_after_start=False):
    sources = LABELS[:len(slots[0])]
    target = archive_to or f.db
    args = live_args(f, session, interval, sources, remember, target, archive_id or f.archive_id)
    end = first
    previous_files = set(f.output.iterdir())
    with ExitStack() as resources, f.harness.child(*args) as child:
        child.state('ready')
        child.send(encode_control('Start', session=session, interval=interval, first=first, sources=sources))
        draft = Path(child.state('active')['path'])
        demand(draft.parent == f.output and draft.is_file(), 'Live draft left the private output folder')
        if busy_after_start:
            resources.enter_context(busy_archive(target))  # Held through Stop and the worker's exit.
        for n, pair in enumerate(slots):
            demand(len(pair) == len(sources), 'Fixture source changed inside a grant')
            frames = len(pair[0].pcm) // 2 * 3
            demand(frames <= 4 * RATE and (n == len(slots) - 1 or frames == 4 * RATE), 'Invalid fixture slot')
            for source, clip in enumerate(pair):
                pcm = at_48k(clip.pcm)
                demand(len(pcm) == 2 * frames, 'Source timelines have unequal lengths')
                for offset in range(0, frames, PACKET_FRAMES):
                    wire = encode_audio(source, end + offset, pcm[offset * 2:(offset + PACKET_FRAMES) * 2])
                    child.send(wire)
                    if duplicate_packet and offset == PACKET_FRAMES:
                        child.send(wire)  # Duplicate on the same clock, not another observation.
                if frames == 4 * RATE:
                    # Hold back next input until the durable lane committed, not a tentative preview.
                    child.state('active', lambda row: row.get('path') == str(draft) and 'hypothesis' not in row
                                and '. Request ' in row['message'] and row['message'].startswith(sources[source] + ':'))
            end += frames
        child.send(encode_control('End', end=end))
        child.state('saving')
        final = child.state('complete')
        child.done()
    demand(final.get('archived') == archive_state, ('Unexpected archive outcome', final))
    if archive_state != 'saved':
        demand(bool(final.get('archive_warning')), ('Saved transcript did not report the archive failure', final))
    saved = Path(final['path'])
    demand(saved.is_file() and saved.parent == f.output and not draft.exists(), 'Stop did not publish a final TXT')
    index, rows = index_for(saved)
    digest = sha(index.read_bytes())
    receipt = json.loads((f.app / 'live-v1' / f'interval-{interval}' / 'published.json').read_bytes())
    demand(receipt['interval'] == interval and receipt['journal_sha256'] == digest,
           'Verified publication receipt does not identify the sealed journal bytes')
    retry = (guided_retry(final['archive_warning'], index, target, archive_id or f.archive_id, digest)
             if archive_state == 'unconfirmed' else None)
    demand(set(f.output.iterdir()) == previous_files | {saved, index} and saved not in previous_files,
           'Capture added something other than its transcript/index, or replaced an earlier output')
    head, tail = rows[0], rows[-1]
    demand((head['type'], head['session'], head['interval'], head['sources'], head['start_frame']) ==
           ('begin', session, interval, list(sources), first), 'Final index belongs to another grant')
    demand(tail['type'] == 'end' and tail['cutoff_frame'] == end and not tail['incomplete'] and not tail['gaps'],
           ('Unsealed or incomplete fixture', tail))
    demand(not any(r['type'] == 'recording' for r in rows), 'Text-only fixture unexpectedly recorded audio')
    window = None
    if archive_state == 'saved':
        found = read_db(target, 'SELECT id FROM windows WHERE origin=? AND source_hash=?', ('live-index', digest))
        demand(len(found) == 1, f'Stop did not auto-index its exact finalized journal ({interval})')
        window = found[0][0]
        expected = []
        text = saved.read_text(encoding='utf-8')
        for row in rows:
            if row['type'] != 'speech' or not row['text'].strip():
                continue
            for part in row.get('segments') or [row]:
                expected.append((row['source'], (part['start_frame'] - first) // 48,
                                 (part['end_frame'] - first + 47) // 48, part['text']))
                demand(part['text'].strip() in text, 'Committed passage missing from saved text')
        turns = read_db(target, '''SELECT s.display_name,t.start_ms,t.end_ms,t.text FROM turns t
                                JOIN sources s ON s.id=t.source_id WHERE t.window_id=?''', (window,))
        demand(Counter(turns) == Counter(expected), ('Committed text/source/relative time mismatch', turns, expected))
    return Capture(interval, session, first, slots, saved, index, rows, window, digest, retry)


@dataclass(frozen=True)
class Example:
    id: str
    person_id: str | None
    person_name: str | None
    source: str
    source_index: int
    first: int
    end: int
    interval: str
    session: str
    state: str
    window_id: str | None
    turn_id: str | None
    text: str | None
    turn_person: str | None
    turn_source: str | None
    start_ms: int | None
    end_ms: int | None
    pcm_size: int | None
    embedding_size: int | None
    independent: bool


def read_examples(db):
    """Visible synthetic evidence, including the actual linked passage, not guessed person/turn IDs."""
    rows = read_db(db, '''SELECT e.id,e.person_id,p.display_name,e.label,e.source,e.first_frame,e.end_frame,
        e.interval,e.session,e.state,e.window_id,t.id,t.text,t.person_id,s.display_name,t.start_ms,t.end_ms,
        length(e.pcm),length(e.embedding),e.independent FROM people_voice_evidence e
        LEFT JOIN people p ON p.id=e.person_id
        LEFT JOIN turns t ON t.id=(SELECT t2.id FROM people_voice_passages a JOIN turns t2 ON t2.id=a.turn_id
            WHERE a.example_id=e.id AND t2.person_id=e.person_id ORDER BY t2.start_ms,t2.id LIMIT 1)
        LEFT JOIN sources s ON s.id=t.source_id
        WHERE e.state<>'forgotten' ORDER BY e.interval,e.first_frame,e.source''')
    return {row[0]: Example(*row) for row in rows}


def history(db, example_id):
    return read_db(db, '''SELECT action,old_person,new_person,detail FROM people_voice_history
                       WHERE example_id=? ORDER BY id''', (example_id,))


def review(f, example_id, *, focus=False, ok=True, archive_id=None):
    args = ['people-clip', '--archive', f.db, '--id', example_id]
    if archive_id is not None:
        args += ['--archive-id', archive_id]
    if focus:
        args.append('--focus')
    out = f.command(*args, ok=ok)
    if not ok:
        demand(not out.stdout, 'Failed review disclosed partial PCM')
        return None
    wav = out.stdout
    demand(wav[:4] == b'RIFF' and wav[8:12] == b'WAVE' and struct.unpack_from('<I', wav, 4)[0] == len(wav) - 8,
           'Review did not return exactly one WAV to redirected stdout')
    with wave.open(io.BytesIO(wav), 'rb') as stream:
        n = stream.getnframes()
        demand((stream.getframerate(), stream.getsampwidth(), stream.getnchannels(), stream.getcomptype()) ==
               (HZ, 2, 1, 'NONE') and HZ <= n <= 3 * HZ, 'Review format/duration is not bounded 16 kHz PCM')
        pcm = stream.readframes(n)
    demand(len(pcm) == 2 * n and any(pcm), 'Truncated or silent review of a known voiced clip')
    return pcm


def check_provenance(f, record, *, need_each=0, known=None):
    active = [e for e in read_examples(f.db).values() if (e.session, e.interval) == (record.session, record.interval)]
    actors = defaultdict(set)
    contents = defaultdict(set)
    independent_slots = defaultdict(set)
    seen = defaultdict(list)
    for e in active:
        n, offset = divmod(e.first - record.first, 4 * RATE)
        demand(0 <= n < len(record.slots) and 0 <= e.source_index < len(record.slots[n]),
               f'Out-of-scope retained range: {e}')
        slot = record.slots[n][e.source_index]
        demand(e.source == LABELS[e.source_index] and 0 < (e.end - e.first) <= 3 * RATE
               and e.end <= record.first + n * 4 * RATE + len(slot.pcm) * 3 // 2,
               f'Evidence crosses a source/window boundary: {e}')
        demand(slot.kind == 'clean', f'Non-independent/ambiguous/control audio was learned as evidence: {slot.kind}, {e}')
        prior = seen[n, e.source_index]
        demand(all(e.end <= a or b <= e.first for a, b in prior) and offset % 3 == 0 and (e.end - e.first) % 3 == 0,
               f'Duplicate, overlapping, or phase-shifted observation: {e}')
        prior.append((e.first, e.end))
        count = (e.end - e.first) // 3
        demand(HZ <= count <= 3 * HZ and e.pcm_size == 2 * count and e.embedding_size == 192 * 4,
               f'Wrong source extent/fingerprint shape: {e}')
        expected = slot.pcm[2 * (offset // 3):2 * (offset // 3 + count)]
        stored, = read_db(f.db, 'SELECT pcm FROM people_voice_evidence WHERE id=?', (e.id,))[0]
        demand(stored == expected, f'Raw evidence is not the authorized source at [{e.first},{e.end}): {e.id}')
        body = [r for r in record.rows if r['type'] == 'speech' and r['source'] == e.source
                and r['start_frame'] <= e.first < e.end <= r['end_frame'] and r['text'].strip()]
        demand(len(body) == 1, f'No unique definitive ASR request supports {e.id}')
        cursor = e.first
        for part in body[0].get('segments') or body:
            if part['text'].strip() and part['start_frame'] <= cursor:
                cursor = max(cursor, part['end_frame'])
        demand(cursor >= e.end, 'Stored PCM crossed a gap between definitive speech segments')
        demand(e.window_id == record.window, f'Wrong capture window for {e.id}')
        if e.turn_id:  # This is an actual whole-turn association, not just a partly overlapping example.
            parts = [p for p in body[0].get('segments') or body if p['text'] == e.text
                     and (p['start_frame'] - record.first) // 48 == e.start_ms
                     and (p['end_frame'] - record.first + 47) // 48 == e.end_ms]
            demand(len(parts) == 1 and e.turn_source == e.source and e.turn_person == e.person_id,
                   f'Clip was attached to the wrong person, source or timed passage: {e}')
            a, b = parts[0]['start_frame'], parts[0]['end_frame']
            demand(e.first < b and a < e.end, f'No overlap between linked passage and evidence: {e}')
        if e.person_id:
            demand(bool(e.person_name) and e.person_name not in (*VOICES, *LABELS, 'David', 'Zira'),
                   f'Inferred real/route name used as a person: {e.person_name}')
            actors[slot.actor].add(e.person_id)
            if known is not None:
                demand(e.person_id in known[slot.actor], f'Speaker identity changed for {e.id}')
            if e.independent:
                contents[slot.actor].add(sha(stored))
                independent_slots[slot.actor].add(n)
    # Check what the transcript actually displays, independently of which links
    # the evidence list exposes. A wrong attribution on a concurrent route must
    # not escape just because the UI no longer offers navigation to that turn.
    for turn, person, source, start, end, text in read_db(f.db, '''SELECT t.id,t.person_id,s.display_name,
            t.start_ms,t.end_ms,t.text FROM turns t JOIN sources s ON s.id=t.source_id
            WHERE t.window_id=? AND t.person_id IS NOT NULL''', (record.window,)):
        spans = [(r, p) for r in record.rows if r['type'] == 'speech' and r['source'] == source
                 for p in (r.get('segments') or [r]) if p['text'] == text
                 and (p['start_frame'] - record.first) // 48 == start
                 and (p['end_frame'] - record.first + 47) // 48 == end]
        demand(len(spans) == 1, f'Assigned turn {turn} has no unique sealed source/time span')
        speech, part = spans[0]
        a, b = part['start_frame'], part['end_frame']
        slot = record.slots[(speech['start_frame'] - record.first) // (4 * RATE)][LABELS.index(source)]
        support = [e for e in active if e.source == source and e.first < b and a < e.end]
        covered = sum(min(e.end, b) - max(e.first, a) for e in support)
        demand(support and all(e.person_id == person for e in support)
               and b - a - covered <= min((b - a) // 10, RATE // 5)
               and person in (known if known is not None else actors)[slot.actor],
               f'Wrong or insufficient same-source support for {turn}, {source}: {covered}/{b-a} frames')
    if need_each:
        demand(all(min(len(contents[a]), len(independent_slots[a])) >= need_each for a in ('D', 'Z')),
               f'{record.interval}: insufficient independent retained passages: {[(k,len(v)) for k,v in contents.items()]}')
        demand(all(len(actors[a]) == 1 for a in ('D', 'Z')) and actors['D'].isdisjoint(actors['Z']),
               f'{record.interval}: same voice split or different voices merged: {dict(actors)}')
        if known is not None:
            demand(actors == known, 'New capture cloned profiles or attached a holdout to the wrong person')
    return actors


def recognized(record):
    for i, pair in enumerate(record.slots):
        for j, clip in enumerate(pair):
            rows = [r for r in record.rows if r['type'] == 'speech' and r['source'] == LABELS[j]
                    and r['start_frame'] == record.first + 4 * RATE * i]
            text = ' '.join(r['text'] for r in rows).casefold()
            if clip.kind in ('clean', 'repeat'):
                expected = {w for w in re.findall(r'[a-z]+', clip.words.casefold()) if len(w) >= 4}
                demand(len(expected & set(re.findall(r'[a-z]+', text))) >= (2 if len(clip.pcm) == 2 * SLOT else 1),
                       f'Local ASR did not recognize the generated passage: {clip.words!r}: {text!r}')
            elif clip.kind in ('quiet', 'noise'):
                demand(not text.strip(), f'Non-speech became text: {clip.kind} {text!r}')
            elif clip.kind == 'overlap':
                demand(bool(text.strip()), 'Mixed-voice control did not reach definitive speech recognition')


def full_window_links(f, record):
    """Count only full four-second, same-source, genuinely timed GUI-default associations."""
    linked = [e for e in read_examples(f.db).values() if e.window_id == record.window and e.turn_id]
    observed = set()
    for e in linked:
        n, _ = divmod(e.first - record.first, 4 * RATE)
        clip = record.slots[n][e.source_index]
        demand(len(clip.pcm) == 2 * SLOT, 'Stop-bounded clip cannot prove a full-window passage')
        for speech in record.rows:
            if (speech['type'] != 'speech' or speech['source'] != e.source
                    or speech['start_frame'] != record.first + n * 4 * RATE
                    or speech['end_frame'] - speech['start_frame'] != 4 * RATE):
                continue
            for p in speech.get('segments', []):
                if (p['text'] == e.text and (p['start_frame'] - record.first) // 48 == e.start_ms
                        and (p['end_frame'] - record.first + 47) // 48 == e.end_ms
                        and 0 < p['end_frame'] - p['start_frame'] < 4 * RATE
                        and e.first < p['end_frame'] and p['start_frame'] < e.end):
                    demand(e.person_id in f.actors[clip.actor] and e.turn_person == e.person_id,
                           'The full-window passage was attributed to the other concurrent voice')
                    observed.add((clip.actor, e.source_index))
    demand({a for a, _ in observed} == {'D', 'Z'} and {i for _, i in observed} == {0, 1},
           f'Normal People capture did not auto-attach both voices and routes to real timed passages: {observed}')


def denied_capture(f, clip):
    base = ['live', '--local', '--source', LABELS[0], '--output-dir', f.output, '--remember-people']
    for grant in (['--confirmed'], ['--archive-to', f.db]):
        denied = f.command(*base, *grant, ok=False)
        demand(json.loads(denied.stdout)['state'] == 'error', 'Incomplete People scope was admitted')
    granted = [*base, '--confirmed', '--archive-to', f.db]
    wire = encode_audio(0, ORIGIN, at_48k(clip.pcm[:PACKET_FRAMES // 3 * 2]))
    # Neither PCM before Start nor a Start for a different scope may create any durable data.
    for invalid in (wire, encode_control('Start', session='denied', interval='denied',
                                         first=ORIGIN, sources=['Unapproved source'])):
        with f.harness.child(*granted) as child:
            child.state('ready')
            child.send(invalid)
            child.state('error')
            child.done(expected=1)
    demand(not any(f.output.iterdir()) and not read_db(f.db, 'SELECT id FROM windows')
           and not read_db(f.db, 'SELECT id FROM people_voice_evidence'), 'Unapproved input left capture data')


def tight_passages(f):
    # Real Cue spans on the known generated inputs often sit inside a broader
    # Whisper turn. Also exercise Stop *on* supported speech, without inventing
    # word times or changing the DB. Verification below uses the second worker's
    # actual timestamps and raw samples, not the first model's claimed result.
    original = list(read_examples(f.db).values())
    for i in (0, 1):
        base = f.seed.first + i * 4 * RATE
        parts = []
        for src, clip in enumerate(f.seed.slots[i]):
            viable = [e for e in original if e.interval == f.seed.interval and e.source_index == src
                      and base <= e.first < base + 4 * RATE]
            demand(bool(viable), f'No retained input to bound the Stop fixture for {i}/{src}')
            example = max(viable, key=lambda e: e.end - e.first)
            parts.append(clip.pcm[(example.first - base) // 3 * 2:(example.end - base) // 3 * 2])
        size = min(map(len, parts))
        slots = [tuple(Clip(p[:size], clip.actor, clip.words) for p, clip in zip(parts, f.seed.slots[i]))]
        record = capture(f, f'short-stop-{i}', slots, remember=True, session=f'short-session-{i}',
                         first=ORIGIN + (i + 1) * 53 * RATE)
        recognized(record)
        check_provenance(f, record, known=f.actors)
        f.captures.append(record)
    f.examples = read_examples(f.db)
    demand(all(any(e.person_id in f.actors[a] and e.turn_id for e in f.examples.values()) for a in ('D', 'Z')),
           'No genuinely supported, auto-attached transcript passage for one or both mature voices')


def seed_library(exe, assets, root, whisper_dir=None):
    """Seed linked anonymous candidates through production capture. root must not exist."""
    f = PrivateRun(Path(exe), Path(root), Path(whisper_dir) if whisper_dir else None)
    f.offline_assets = f.copy_assets(Path(assets).resolve(strict=True), f.root / 'offline model input')
    status = f.setup('import', f.offline_assets, '--confirmed')
    demand(status['people'] == status['whisper'] == 'ready' and not f.db.exists(),
           'Installing models must not start a session or enroll a speaker')
    f.initialize_db()
    f.clips = synthesize(f, range(len(PASSAGES)))
    denied_capture(f, f.clips[0, 0])
    # First run opt-out with known voices and the verified models already installed.
    pre = capture(f, 'ordinary-text', seed_pairs(f.clips, [0]), remember=False)
    recognized(pre)
    demand(not any(row.get('segments') for row in pre.rows if row['type'] == 'speech'),
           'Ordinary local capture unexpectedly changed to timed journal output')
    demand(not read_db(f.db, 'SELECT id FROM people_voice_evidence') and not read_db(f.db, 'SELECT id FROM voice_samples')
           and not read_db(f.db, 'SELECT id FROM people'),
           'Ordinary live transcription enrolled or persisted voice material')
    f.no_sidecar_audio()
    f.seed = capture(f, 'bootstrap', seed_pairs(f.clips, range(3)), remember=True, duplicate_packet=True)
    recognized(f.seed)
    f.captures.append(f.seed)
    f.actors = check_provenance(f, f.seed, need_each=3)
    full_window_links(f, f.seed)  # Must pass before any short-Stop fixture exists.
    tight_passages(f)
    f.index = f.seed.index
    return f


def equal_mix(a, b):
    # Both actors present over the same full voiced interval. Alternate which actor
    # dominates every .4s: no clean single-speaker second anywhere in the fixture.
    def active(data):
        s = array('h', data)
        lo = next(i for i, n in enumerate(s) if abs(n) > 100)
        hi = max(i for i, n in enumerate(s) if abs(n) > 100) + 1
        return s[lo:hi]
    x, y = active(a.pcm), active(b.pcm)
    n = min(len(x), len(y))
    rms = lambda seq: math.sqrt(sum(float(v) ** 2 for v in seq[:n]) / n)
    gx, gy = 2600 / rms(x), 2600 / rms(y)
    blend = array('h')
    for i in range(n):
        u, v = (1., .65) if (i // (HZ * 2 // 5)) % 2 else (.65, 1.)
        blend.append(max(-32768, min(32767, round(u * gx * x[i] + v * gy * y[i]))))
    return Clip((bytes(HZ // 8) + blend.tobytes()).ljust(2 * SLOT, b'\0'), kind='overlap')


def review_checks(f):
    selected = [next(e for e in f.examples.values() if e.person_id in f.actors[a] and e.turn_id) for a in ('D', 'Z')]
    for e in selected:
        expected, = read_db(f.db, 'SELECT pcm FROM people_voice_evidence WHERE id=?', (e.id,))[0]
        raw, focused = review(f, e.id), review(f, e.id, focus=True)
        demand(raw == expected and len(focused) == len(raw) and focused != raw,
               f'Raw/conditioned review contract failed: {e.id}')
        demand(review(f, e.id) == raw, 'Review overwrote original audio')
    # Fail closed when conditioned processing is unavailable; raw does not depend on the pack.
    focus = f.pack / 'alkove-focus-1.alk'
    absent = f.root / 'temporarily unavailable Focus.alk'
    focus.rename(absent)
    try:
        review(f, selected[0].id, focus=True, ok=False)
        review(f, selected[0].id)
    finally:
        absent.rename(focus)
    review(f, 'no-such-fixture-example', ok=False)
    f.no_sidecar_audio()


def rejected_bound_start(f, path, token, interval):
    def files():
        # Snapshot only output, temporary storage and recovery journals of this
        # synthetic profile; the model inputs and the operator's folders are not scanned.
        roots = (f.output, Path(f.env['TEMP']), f.app / 'live-v1')
        return {(p, p.stat().st_size, p.stat().st_mtime_ns) for root in roots for p in root.rglob('*') if p.is_file()}
    before = files()
    args = live_args(f, 'not-admitted', interval, LABELS[:1], True, path, token)
    failure = f.command(*args, ok=False)  # EOF only. No Start control, no PCM and no End.
    rows = [json.loads(line) for line in failure.stdout.splitlines()]
    demand(rows and all(r.get('state') == 'error' for r in rows)
           and any(r.get('message') for r in rows) and all(not r.get('path') for r in rows),
           ('Unapproved archive binding reached Ready or gave no admission error', rows))
    demand(files() == before, 'Failed preflight wrote a transcript, temporary output, or live journal')


def identity_checks(f, clip):
    """A path to B with A's real token is not the granted library, even when both are valid."""
    other = f.root / 'different library' / 'archive.db'
    env_b = {**f.env, 'AUDIO_CAPTURE_ARCHIVE': str(other)}
    archive = f.worker.with_name('archive.exe')
    run(archive, env_b, f.root, 'list')
    other_id = library_id(other)
    demand(other_id != f.archive_id and library_id(f.db) == f.archive_id,
           'Two independently initialized libraries do not have stable distinct identities')
    # B contains a recognizable preexisting transcript; a mistaken no-op on an
    # empty DB, or a fallback to A despite the explicit B path, cannot satisfy this check.
    run(f.worker, env_b, f.root, 'archive-live', f.index)
    def state(db):
        return (read_db(db, 'SELECT id,title,state,source_hash FROM windows ORDER BY id'),
                read_db(db, 'SELECT id,source_id,start_ms,end_ms,text,person_id FROM turns ORDER BY id'),
                read_db(db, 'SELECT id,display_name FROM people ORDER BY id'),
                read_db(db, 'SELECT id,state,revision,length(pcm),length(embedding) FROM people_voice_evidence ORDER BY id'),
                read_db(db, 'SELECT id,example_id,action,old_person,new_person FROM people_voice_history ORDER BY id'))
    def physical(db):
        # No active writer here. Compare the checkpointed DB *and* existence
        # of SQLite sidecars before our next observation opens a read handle.
        # Reader lock bytes in SHM may change without altering archive content.
        return {suffix: (None if suffix == '-shm' else sha(p.read_bytes()))
                for suffix in ('', '-wal', '-shm', '-journal') if (p := Path(str(db) + suffix)).is_file()}
    old_a, old_b = state(f.db), state(other)
    demand(old_b[0] and old_b[1] and not old_b[2] and not old_b[3], 'Strict retry control is not text-only')
    other_files = physical(other)
    rejected_bound_start(f, other, f.archive_id, 'mismatched-library')
    demand(physical(other) == other_files and (state(f.db), state(other)) == (old_a, old_b),
           'Rejected Start wrote to the mismatched library or fell back to the default')
    original_index = f.index.read_bytes()
    f.command('archive-live', f.index, '--existing-library', other, '--archive-id', f.archive_id,
              '--index-sha256', f.seed.digest, ok=False)
    demand(physical(other) == other_files and (state(f.db), state(other)) == (old_a, old_b),
           'Strict retry against the wrong existing library did not leave both libraries unchanged')
    # An ID that actually exists in A must still disclose no WAV when a pane
    # bound to B requests it. The correct-ID run distinguishes rejection from
    # an unknown-flag or unavailable-model failure.
    retained = next(e.id for e in f.examples.values() if e.turn_id)
    for focus in (False, True):
        review(f, retained, focus=focus, archive_id=other_id, ok=False)
        review(f, retained, focus=focus, archive_id=f.archive_id)
    # The missing-target control starts with no orphan sidecars from Python's own readers.
    absent = f.root / 'library to detach' / 'archive.db'
    run(archive, {**f.env, 'AUDIO_CAPTURE_ARCHIVE': str(absent)}, f.root, 'list')
    absent_id = library_id(absent, checkpointed=True)
    detached = absent.with_name('detached fixture.db')
    absent_bytes = sha(absent.read_bytes())
    absent.rename(detached)
    rejected_bound_start(f, absent, absent_id, 'absent-library')
    for extra in ((), ('--archive-id', absent_id, '--index-sha256', f.seed.digest)):
        f.command('archive-live', f.index, '--existing-library', absent, *extra, ok=False)
        demand(not absent.exists() and not any(absent.parent.glob(absent.name + '-*')),
               'Rejected Start or strict retry initialized an absent library')
    demand(sha(detached.read_bytes()) == absent_bytes and state(f.db) == old_a and f.index.read_bytes() == original_index,
           'Missing-target retry changed the original, index, or default library')

    # Admission succeeded for the *correct* library. Only then take the writer
    # lock. The user must still receive a finalized TXT/index if Stop cannot archive.
    guard = capture(f, 'busy-after-start', [(clip,)], remember=True, session='admitted-fixture',
                    busy_after_start=True, archive_state='unconfirmed')
    recognized(guard)
    expected_turns = Counter((r['source'], (part['start_frame'] - guard.first) // 48,
                              (part['end_frame'] - guard.first + 47) // 48, part['text'])
                             for r in guard.rows if r['type'] == 'speech' and r['text'].strip()
                             for part in (r.get('segments') or [r]))
    text, index = guard.saved.read_bytes(), guard.index.read_bytes()
    saved_words = text.decode('utf-8')
    demand(expected_turns and all(words.strip() in saved_words for _, _, _, words in expected_turns),
           'Post-Start write contention lost recognized text')
    demand(state(f.db) == old_a, 'Worker claimed an unconfirmed archive but changed the busy library')

    # Same sealed index, same successful CLI route, original token and correct DB.
    # Recovery imports text only and is idempotent; never replay or attach an embedding.
    retry = guard.retry
    demand(retry and guard.digest != f.seed.digest and sha(original_index) == f.seed.digest,
           'Index substitution requires two different, valid, verified publications')
    # Replace the *file at the warned path*, not just the argument or claimed hash.
    # The replacement is itself a real successful preserved live journal; malformed
    # JSON, a missing file, or an invalid library cannot explain its rejection.
    backup = guard.index.with_suffix('.held-original')
    guard.index.rename(backup)
    try:
        shutil.copyfile(f.index, guard.index)
        demand(sha(guard.index.read_bytes()) == f.seed.digest, 'A different valid index was not staged')
        f.command(*retry, ok=False)
        demand(state(f.db) == old_a and physical(other) == other_files and guard.saved.read_bytes() == text,
               'Rejected swapped-index recovery wrote to a library or changed the saved transcript')
        # A display that cut the trailing digest must not leave a runnable, unverified prefix.
        demand(retry[-2] == '--index-sha256', ('Guided recovery does not end with its digest', retry))
        truncated = f.command(*retry[:-2], ok=False)
        demand(b'--index-sha256' in truncated.stderr and state(f.db) == old_a and guard.saved.read_bytes() == text,
               'A guided command missing its digest imported the substituted index')
    finally:
        backup.replace(guard.index)
    demand(guard.index.read_bytes() == index, 'Could not restore the original sealed journal')
    f.command(*retry)
    current = state(f.db)
    new_windows = set(current[0]) - set(old_a[0])
    new_turns = set(current[1]) - set(old_a[1])
    demand(len(new_windows) == 1 and next(iter(new_windows))[3] == sha(index)
           and bool(new_turns) and all(t[-1] is None for t in new_turns)
           and set(old_a[0]) <= set(current[0]) and set(old_a[1]) <= set(current[1]) and current[2:] == old_a[2:],
           'Strict retry failed to restore just the missing transcript')
    window = next(iter(new_windows))[0]
    actual_turns = read_db(f.db, '''SELECT s.display_name,t.start_ms,t.end_ms,t.text FROM turns t
                           JOIN sources s ON s.id=t.source_id WHERE t.window_id=?''', (window,))
    demand(Counter(actual_turns) == expected_turns, 'Strict retry changed a source, timestamp, or passage')
    f.command(*retry)
    demand(state(f.db) == current and (guard.saved.read_bytes(), guard.index.read_bytes()) == (text, index),
           'Strict same-ID retry rewrote the transcript, index, or archived evidence')


def binding_checks(f, exe):
    second = stage_exes(exe, f.root / 'unrelated package B', portable=False)
    archive = second.with_name('archive.exe')
    search = next(r['text'] for r in f.seed.rows if r['type'] == 'speech' and r['text'].strip())
    word = next(w for w in re.findall(r'[A-Za-z]+', search) if len(w) >= 4)
    listing = run(archive, f.env, f.root, 'list').stdout.decode('utf-8')
    demand(f.seed.window in listing and f.seed.window in run(archive, f.env, f.root, 'search', word).stdout.decode('utf-8'),
           'Moving the executable lost the auto-indexed transcript or its search result')
    # Build a second valid DB through the operator CLI. Saved choice and launch override
    # must each select exactly one library; neither can copy or erase the other.
    alt = f.root / 'selected library' / 'second.db'
    env_alt = {**f.env, 'AUDIO_CAPTURE_ARCHIVE': str(alt)}
    run(archive, env_alt, f.root, 'list')
    config = f.app / 'library.json'
    demand(not config.exists(), 'Fixture unexpectedly has saved library settings')
    config.write_text(json.dumps({'version': 1, 'settings': {'archive': str(alt), 'setup_complete': True,
                      'prefer_people': True, 'prefer_server': False}}), encoding='utf-8')
    try:
        demand(not run(archive, f.env, f.root, 'list').stdout.strip(), 'Saved selection ignored')
        run(second, f.env, f.root, 'archive-live', f.index)
        demand(f.seed.window in run(archive, f.env, f.root, 'list').stdout.decode('utf-8')
               and not read_examples(alt), 'Opening/importing a journal learned voices in the other library')
        override = {**f.env, 'AUDIO_CAPTURE_ARCHIVE': str(f.db)}
        actual = run(archive, override, f.root, 'list').stdout.decode('utf-8')
        demand(actual == listing and read_examples(f.db) == f.examples, 'Launch override lost the original library')
        missing = alt.with_name('selected-but-absent.db')
        alt.rename(missing)
        try:
            run(archive, f.env, f.root, 'list', ok=False)
            demand(not alt.exists() and config.is_file(), 'Missing user selection was silently replaced')
        finally:
            missing.rename(alt)
    finally:
        config.unlink()


def probe_ready(f):
    """Run only the small consumer probe used by model setup gates, using the installed set."""
    f.initialize_db()
    clips = synthesize(f, [0])
    c = capture(f, 'installed-model-probe', [(clips[0, 0],)], remember=True)
    recognized(c)
    check_provenance(f, c)
    examples = read_examples(f.db)
    demand(bool(examples), 'Reported-ready models did not produce a readable example from real voice inference')
    e = next(iter(examples.values()))
    raw, focused = review(f, e.id), review(f, e.id, focus=True)
    demand(len(raw) == len(focused) and raw != focused, 'Installed Focus did not process a real retained clip')
    f.no_sidecar_audio()


def check(args):
    with tempfile.TemporaryDirectory(dir=args.scratch, prefix='ac-people-') as temp:
        f = seed_library(args.exe, args.assets, Path(temp) / 'isolated', args.whisper_dir)
        baseline = f.examples.copy()
        f.retry()
        demand(read_examples(f.db) == baseline, 'Same authorized replay cloned evidence or changed existing decisions')
        # People off after recognition has learned who these voices resemble: still text only.
        unlearned = capture(f, 'later-opt-out', seed_pairs(f.clips, [0]), remember=False, first=ORIGIN + 190 * RATE)
        recognized(unlearned)
        demand(read_examples(f.db) == baseline and not read_db(f.db,
               'SELECT id FROM turns WHERE window_id=? AND person_id IS NOT NULL', (unlearned.window,)),
               'Turning People off still retained or attached voices')
        repeat = f.clips[0, 0]
        samples = read_db(f.db, 'SELECT person_id,samples FROM people_voice_profiles ORDER BY person_id')
        rng = random.Random(94113)
        noise = Clip(array('h', (rng.randint(-180, 180) for _ in range(SLOT))).tobytes(), kind='noise')
        quiet = Clip(bytes(SLOT * 2), kind='quiet')
        controls = [(quiet, noise), (equal_mix(f.clips[0, 1], f.clips[1, 2]),
                                     Clip(repeat.pcm, repeat.actor, repeat.words, 'repeat'))]
        negative = capture(f, 'mixed-and-repeated', controls, remember=True, first=ORIGIN + RATE * 201)
        recognized(negative)
        demand(read_db(f.db, 'SELECT person_id,samples FROM people_voice_profiles ORDER BY person_id') == samples,
               'Silence, noise, unclean mixture or identical re-recording counted as an independent reference')
        for e in read_examples(f.db).values():
            if e.interval != negative.interval:
                continue
            demand(e.first >= negative.first + 4 * RATE, 'Silence/noise acquired voice evidence')
            if e.source_index == 0:
                demand(e.state == 'pending' and not e.person_id, 'Mixture was confidently assigned or learned')
            else:
                demand(not e.independent and e.person_id in f.actors['D'],
                       'Repeated PCM became independent or suggested a different person')
        demand(not read_db(f.db, '''SELECT t.id FROM turns t JOIN sources s ON s.id=t.source_id
                      WHERE t.window_id=? AND (s.display_name=? OR t.start_ms<4000) AND t.person_id IS NOT NULL''',
                      (negative.window, LABELS[0])), 'Unsupported silence, noise or mixture acquired a whole-turn identity')
        later = capture(f, 'returning-voices', seed_pairs(f.clips, range(3, 7)), remember=True,
                        session='later-fixture-session', first=ORIGIN + RATE * 449)
        recognized(later)
        check_provenance(f, later, need_each=3, known=f.actors)
        full_window_links(f, later)  # Returning voices, held-out passages, no explicit --timestamps.
        f.examples = read_examples(f.db)
        identity_checks(f, repeat)
        demand(baseline.items() <= f.examples.items(), 'Independent later matches destroyed existing examples')
        review_checks(f)
        binding_checks(f, args.exe.resolve(strict=True))
        f.no_sidecar_audio()
        print(json.dumps({'speech': 'offline Windows David/Zira', 'routes': len(LABELS),
                          'retained_examples': len(f.examples), 'anonymous_people': len(set.union(*f.actors.values())),
                          'replayed_same_clock': True, 'nonfixture_audio_files': 0,
                          'operator_corrections': 'separate private native UI gate'}, indent=2))


def arguments(parser, *, assets_required=True):
    parser.add_argument('--exe', type=Path, required=True, help='Candidate transcribe.exe with sibling archive.exe')
    parser.add_argument('--assets', type=Path, required=assets_required,
                        help='Pinned Cue/Timbre/Focus .alk files; include official Whisper ZIP if no portable model')
    parser.add_argument('--whisper-dir', type=Path,
                        help='Explicit verified Whisper revision folder if not shipped next to transcribe.exe')
    parser.add_argument('--scratch', type=Path, help='Existing disposable parent; only a new temporary child is used')


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    arguments(parser)
    check(parser.parse_args())
