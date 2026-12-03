"""Run against an explicitly selected archive.exe; all archives and WAVs are disposable."""

import argparse
from contextlib import closing
import hashlib
import os
from pathlib import Path
import re
import sqlite3
import stat
import subprocess
import tempfile
import wave


class Fixture:
    def __init__(self, executable, root):
        self.executable = executable
        self.root = root
        root.mkdir()
        self.db = root / "test.db"

    def run(self, *args, exit_code=0):
        result = subprocess.run(
            [str(self.executable), *map(str, args)],
            cwd=self.root,
            env={**os.environ, "AUDIO_CAPTURE_ARCHIVE": str(self.db)},
            capture_output=True,
            encoding="utf-8",
            errors="replace",
            timeout=20,
        )
        assert result.returncode == exit_code, (args, result.returncode, result.stdout, result.stderr)
        return result

    def media(self, name, value, samples=100):
        path = self.root / f"{name}.wav"
        with wave.open(str(path), "wb") as file:
            file.setparams((1, 2, 8000, 0, "NONE", "not compressed"))
            file.writeframes(bytes((value, 0)) * samples)
        return path

    def read(self, sql, *args):
        with closing(sqlite3.connect(self.db)) as conn:
            return conn.execute(sql, args).fetchall()

    def write(self, sql, *args):
        with closing(sqlite3.connect(self.db)) as conn, conn:
            conn.execute("PRAGMA foreign_keys=ON")
            conn.execute(sql, args)

    def add(self, path, *, managed=False, duplicate=False):
        args = ("--managed-copy",) if managed else ()
        result = self.run("import", path, 500, *args)
        window, status, *_ = result.stdout.strip().split("\t")
        assert status == ("duplicate" if duplicate else "imported"), result.stdout
        if managed and duplicate:
            assert "no managed copy made" in result.stdout, result.stdout
        [(segment_path,)] = self.read("SELECT path FROM segments WHERE window_id=?", window)
        return window, Path(segment_path)

    def transcript(self, window, text):
        # Use a positive time range so the source remains usable as evidence.
        srt = self.root / "fixture.srt"
        srt.write_text(f"1\n00:00:00,000 --> 00:00:00,500\n{text}\n", encoding="utf-8")
        self.run("import-transcript", window, srt, "srt")
        [(turn,)] = self.read("SELECT id FROM turns WHERE window_id=?", window)
        return turn

    def retain(self, quota, windows=0, size=0, *, remaining=0, protected=0, met=True, failures=0):
        result = self.run("retain", quota, exit_code=0 if met and not failures else 1)
        if quota <= 0:
            assert result.stdout.strip().split("\t") == ["0", "0", "quota_skipped=true"], result
            return result
        wanted = [
            str(windows), str(size), f"remaining_managed_bytes={remaining}",
            f"protected_bytes={protected}", f"quota_met={str(met).lower()}",
            f"failures={failures}",
        ]
        assert result.stdout.strip().split("\t") == wanted, result
        return result


def snapshot(path):
    return hashlib.sha256(path.read_bytes()).hexdigest(), path.stat().st_mtime_ns


def managed_copy(f):
    # WINDOWS-BASELINE-CONTRACTS.json: exit 0, but stored path was the source.
    original = f.media("original", 1)
    before = snapshot(original)
    window, copied = f.add(original, managed=True)
    assert not copied.samefile(original), (original, copied)
    assert copied.parent != original.parent, copied
    assert copied.read_bytes() == original.read_bytes()
    assert snapshot(original) == before
    assert f.add(original, managed=True, duplicate=True) == (window, copied)
    assert list(copied.parent.iterdir()) == [copied]


def references(f):
    f.retain(-1)
    assert not list(f.root.iterdir()), "disabled retention must not open a DB or create a lock"
    original = f.media("reference", 2)
    before = snapshot(original)
    window, segment = f.add(original.name)
    assert segment.samefile(original)
    assert f.add(original, managed=True, duplicate=True) == (window, segment)
    turn = f.transcript(window, "reference survives")

    legacy = f.media("legacy", 3)
    legacy_before = snapshot(legacy)
    legacy_window, _ = f.add(legacy)
    f.write("UPDATE windows SET origin='capture' WHERE id=?", legacy_window)
    f.write("DROP TABLE managed_media")
    f.write("DROP TABLE archive_media_root")
    f.retain(1)
    assert f.read("SELECT * FROM managed_media") == []
    assert snapshot(original) == before and snapshot(legacy) == legacy_before
    assert f.read("SELECT id FROM turns WHERE window_id=?", window) == [(turn,)]
    assert window in f.run("search", "reference").stdout
    f.run("show", legacy_window)


def reclaim(f):
    original = f.media("old", 4, 200)
    newer = f.media("new", 5)
    before = [snapshot(path) for path in (original, newer)]
    oldest, removed = f.add(original, managed=True)
    newest, kept = f.add(newer, managed=True)
    f.write("UPDATE windows SET started_at=1 WHERE id=?", oldest)
    f.write("UPDATE windows SET started_at=2 WHERE id=?", newest)
    turn = f.transcript(oldest, "reclaimed transcript")
    f.write("UPDATE segments SET bytes=1 WHERE window_id=?", oldest)
    f.write(
        """INSERT INTO segments SELECT 'second-segment', window_id, source_id, 1,
           path, start_ms, duration_ms, 2, sha256, state, created_at
           FROM segments WHERE window_id=?""",
        oldest,
    )
    size, remaining = removed.stat().st_size, kept.stat().st_size
    f.retain(0)
    assert removed.is_file()
    f.retain(remaining, 1, size, remaining=remaining)
    assert not removed.exists() and kept.read_bytes() == newer.read_bytes()
    assert [snapshot(path) for path in (original, newer)] == before
    assert f.read("SELECT id FROM windows ORDER BY id") == [(newest,)]
    for table in ("sources", "coverage", "segments", "transcripts", "turns", "turns_fts"):
        assert f.read(f"SELECT 1 FROM {table} WHERE window_id=?", oldest) == [], table
    assert f.read("SELECT 1 FROM turns_fts WHERE turn_id=?", turn) == []
    assert f.read("PRAGMA foreign_key_check") == []
    assert f.run("search", "reclaimed").stdout == ""
    f.run("show", oldest, exit_code=1)
    f.run("show", newest)
    f.retain(remaining, remaining=remaining)


def evidence(f):
    cases = ("current", "history", "voice", "review", "queued", "running", "partial", "coverage")
    total = 0
    clips = []
    for index, reason in enumerate(cases, 10):
        window, copied = f.add(f.media(reason, index), managed=True)
        clips.append((reason, window, copied))
        total += copied.stat().st_size
        turn = f.transcript(window, f"preserved {reason} evidence")
        if reason in ("current", "history"):
            f.write("INSERT INTO notes VALUES (?, ?, 'fixture body', 'current', 2, 1, 1)", reason, reason)
            f.write("INSERT INTO note_revisions(note_id, revision, body, state, created_at) VALUES (?,1,'fixture body','current',1)", reason)
            if reason == "current":
                f.write("INSERT INTO note_sources VALUES (?, ?, ?, 0, 500)", reason, window, turn)
            else:
                f.write("INSERT INTO note_citation_history VALUES (?, 1, ?, ?, 0, 500)", reason, window, turn)
        elif reason == "voice":
            f.write("INSERT INTO voice_samples VALUES ('sample', 'person', ?, ?, '[1]', 1, 1)", window, turn)
        elif reason == "review":
            f.write("INSERT INTO match_suggestions VALUES ('review', ?, ?, 'person', 1, 'suggested', 1, NULL)", window, turn)
        elif reason == "queued":
            f.run("enqueue", "transcribe", f"transcribe:{window}", f'{{"window_id":"{window}"}}')
        elif reason == "running":
            f.write("INSERT INTO jobs (id,key,window_id,kind,payload,state,created_at,updated_at) VALUES ('r','r',?,'transcribe','{}','running',1,1)", window)
        elif reason == "partial":
            f.write("UPDATE windows SET state='partial' WHERE id=?", window)
        else:
            f.write("DELETE FROM coverage WHERE window_id=?", window)

    tables = ("notes", "note_sources", "note_revisions", "note_citation_history", "voice_samples", "match_suggestions", "jobs", "windows", "segments", "turns")
    saved = {name: f.read(f"SELECT * FROM {name}") for name in tables}
    f.retain(1, remaining=total, protected=total, met=False)
    assert {name: f.read(f"SELECT * FROM {name}") for name in tables} == saved
    for reason, window, copied in clips:
        assert copied.is_file()
        assert f"preserved {reason} evidence" in f.run("show", window).stdout
        assert window in f.run("search", reason).stdout


def retry(f):
    original = f.media("retry-source", 20)
    window, copied = f.add(original, managed=True)
    size = copied.stat().st_size
    # Abort the cleanup transaction before the filesystem action. This also
    # supplies a durable interrupted intent without killing a process.
    f.write("""CREATE TRIGGER refuse_fixture_delete BEFORE DELETE ON windows
              BEGIN SELECT RAISE(ABORT, 'fixture cleanup error'); END""")
    failure = f.retain(1, remaining=size, protected=size, met=False, failures=1)
    assert "fixture cleanup error" in failure.stderr
    assert original.read_bytes() == copied.read_bytes()
    assert f.read("SELECT pending FROM managed_media WHERE window_id=?", window) == [(1,)]
    assert window in f.run("show", window).stdout
    f.write("DROP TRIGGER refuse_fixture_delete")
    f.retain(1, 1, size)
    assert original.is_file() and not copied.exists()
    assert f.read("SELECT 1 FROM managed_media WHERE window_id=?", window) == []
    f.retain(1)


def retry_filesystem(f):
    original = f.media("read-only", 21)
    window, copied = f.add(original, managed=True)
    size = copied.stat().st_size
    try:
        copied.chmod(stat.S_IREAD)
        f.retain(1, remaining=size, protected=size, met=False, failures=1)
        assert copied.read_bytes() == original.read_bytes()
        assert f.read("SELECT 1 FROM managed_media WHERE window_id=?", window) == [(1,)]
        f.run("show", window)
    finally:
        if copied.exists():
            copied.chmod(stat.S_IREAD | stat.S_IWRITE)
    f.retain(1, 1, size)
    assert original.is_file() and not copied.exists()


def interrupted_missing(f):
    original = f.media("paused", 22)
    window, copied = f.add(original, managed=True)
    size = copied.stat().st_size
    moved = copied.with_name("fixture-moved.wav")
    f.write("UPDATE managed_media SET pending=1 WHERE window_id=?", window)
    copied.rename(moved)
    try:
        failure = f.retain(1, remaining=size, protected=size, met=False, failures=1)
        assert "pending managed removal is unconfirmed" in failure.stderr
        assert moved.read_bytes() == original.read_bytes()
        assert f.read("SELECT pending FROM managed_media WHERE window_id=?", window) == [(1,)]
        f.run("show", window)
    finally:
        moved.rename(copied)
    f.retain(1, 1, size)


def interrupted_new_work(f):
    window, copied = f.add(f.media("new-work", 23), managed=True)
    size = copied.stat().st_size
    f.write("""CREATE TRIGGER fixture_publish_work AFTER UPDATE OF pending ON managed_media
              WHEN OLD.pending=0 AND NEW.pending=1
              BEGIN
                INSERT INTO jobs (id, key, window_id, kind, payload, state, created_at, updated_at)
                VALUES ('fixture-work','fixture-work',NEW.window_id,'transcribe','{}','queued',1,1);
              END""")
    f.retain(1, remaining=size, protected=size, met=False)
    assert f.read("SELECT state FROM jobs WHERE window_id=?", window) == [("queued",)]
    assert f.read("SELECT pending FROM managed_media WHERE window_id=?", window) == [(0,)]
    assert copied.is_file()


def replaced(f):
    original = f.media("replaced", 24)
    window, copied = f.add(original, managed=True)
    size = copied.stat().st_size
    moved = copied.rename(copied.with_name("fixture-original-copy.wav"))
    copied.write_bytes(original.read_bytes())
    assert not copied.samefile(moved)
    f.retain(1, remaining=size, protected=size, met=False)
    f.run("show", window)
    assert copied.read_bytes() == moved.read_bytes()


def changed_digest(f):
    original = f.media("changed", 25)
    window, copied = f.add(original, managed=True)
    payload = original.read_bytes()
    changed = payload[:-1] + b"\x01"
    copied.write_bytes(changed)
    f.retain(1, remaining=len(payload), protected=len(payload), met=False)
    f.run("show", window)
    assert copied.read_bytes() == changed


def shared(f):
    original = f.media("shared", 26)
    window, copied = f.add(original, managed=True)
    size = copied.stat().st_size
    linked = f.root / "link.wav"
    os.link(copied, linked)
    f.retain(1, remaining=size, protected=size, met=False)
    assert linked.samefile(copied)
    f.run("show", window)
    linked.unlink()

    # A different window can index the same physical file without an OS hard link.
    referenced, _ = f.add(f.media("referenced", 27))
    alias = str(copied).lower()
    assert Path(alias).samefile(copied)
    f.write("UPDATE segments SET path=? WHERE window_id=?", alias, referenced)
    f.retain(1, remaining=size, protected=size, met=False)
    assert copied.is_file()
    f.run("show", window)
    f.run("show", referenced)


def copied_database(f):
    window, copied = f.add(f.media("database-bound", 28), managed=True)
    replacement = f.root / "fixture-backup.db"
    f.run("backup", replacement)
    f.db.rename(f.root / "fixture-original.db")
    replacement.rename(f.db)
    result = f.run("import", f.media("new-source", 29), "--managed-copy", exit_code=1)
    assert "different archive database" in result.stderr
    assert list(copied.parent.iterdir()) == [copied]
    f.run("show", window)


def recorder_lock(f):
    import ctypes
    from ctypes import wintypes

    kernel = ctypes.WinDLL("kernel32", use_last_error=True)
    kernel.CreateFileW.argtypes = (
        wintypes.LPCWSTR, wintypes.DWORD, wintypes.DWORD, wintypes.LPVOID,
        wintypes.DWORD, wintypes.DWORD, wintypes.HANDLE,
    )
    kernel.CreateFileW.restype = wintypes.HANDLE
    kernel.CloseHandle.argtypes = (wintypes.HANDLE,)
    kernel.CloseHandle.restype = wintypes.BOOL
    window, copied = f.add(f.media("locked", 30), managed=True)
    handle = kernel.CreateFileW(str(f.db) + ".recorder.lock", 0xC0000000, 0, None, 4, 0x80, None)
    if handle == wintypes.HANDLE(-1).value:
        raise ctypes.WinError(ctypes.get_last_error())
    try:
        result = f.run("retain", 1, exit_code=1)
        assert "Another recorder is using this library" in result.stderr
        assert copied.is_file()
        f.run("show", window)
    finally:
        kernel.CloseHandle(handle)


def policy_only():
    """Exercise the exact production SQLite guards without a Windows binary."""
    src = Path(__file__).resolve().parents[1] / "src"
    archive = (src / "archive.rs").read_text(encoding="utf-8")
    retention = (src / "archive" / "retention.rs").read_text(encoding="utf-8")
    base_schema = re.search(r'r#"\s*(CREATE TABLE IF NOT EXISTS schema_version.*?)"#', archive, re.S)[1]
    schema = re.search(r'const SCHEMA: &str = r#"(.*?)"#', retention, re.S)[1]
    eligible = re.search(r'const ELIGIBLE: &str = r#"(.*?)"#', retention, re.S)[1]
    with closing(sqlite3.connect(":memory:")) as conn:
        conn.executescript("PRAGMA foreign_keys=ON;" + base_schema + schema + """
            INSERT INTO windows VALUES ('w','import','fixture',1,1,'complete',2,'hash',NULL,1,1);
            INSERT INTO sources VALUES ('s','w','file','fixture',NULL,NULL,NULL,NULL,'complete',1,1);
            INSERT INTO coverage VALUES ('w','s','complete',1,1,0,NULL);
            INSERT INTO segments VALUES ('a','w','s',0,'fixture.wav',0,500,7,'hash','complete',1);
            INSERT INTO managed_media VALUES ('w','a','fixture.wav','fixture',7,'hash',0);
            INSERT INTO transcripts VALUES ('tr','w',1,'fixture',NULL,'ready',1);
            INSERT INTO turns VALUES ('turn','tr','w','s',0,500,'fixture',NULL,NULL,1);
            INSERT INTO notes VALUES ('n','fixture','body','current',1,1,1);
        """)

        def result():
            return conn.execute(eligible, ("w", "fixture.wav", "hash", "a")).fetchone()[0]

        assert result() == 1
        cases = (
            ("partial", "UPDATE windows SET state='partial'"),
            ("missing coverage", "DELETE FROM coverage"),
            ("coverage gap", "UPDATE coverage SET gap_ms=4"),
            ("second distinct file", "INSERT INTO segments VALUES ('b','w','s',1,'second.wav',0,1,7,'hash','complete',1)"),
            ("current citation", "INSERT INTO note_sources VALUES ('n','w','turn',0,500)"),
            ("historical turn citation", "INSERT INTO note_citation_history VALUES ('n',1,'other','turn',0,500)"),
            ("voice sample", "INSERT INTO voice_samples VALUES ('v','p','w','turn','[]',1,1)"),
            ("review", "INSERT INTO match_suggestions VALUES ('m','w','turn','p',1,'suggested',1,NULL)"),
            ("running", "INSERT INTO jobs (id,key,window_id,kind,payload,state,created_at,updated_at) VALUES ('j','j','w','match','{}','running',1,1)"),
            ("queued payload", "INSERT INTO jobs (id,key,kind,payload,state,created_at,updated_at) VALUES ('j','j','match','{\"window_id\":\"w\"}','queued',1,1)"),
            ("unknown pending scope", "INSERT INTO jobs (id,key,kind,payload,state,created_at,updated_at) VALUES ('j','j','match','not_json','queued',1,1)"),
        )
        for name, mutation in cases:
            conn.execute("SAVEPOINT policy")
            conn.execute(mutation)
            assert result() == 0, name
            conn.execute("ROLLBACK TO policy")
            conn.execute("RELEASE policy")
        conn.execute("INSERT INTO segments VALUES ('b','w','s',1,'fixture.wav',0,1,1,'hash','complete',1)")
        assert result() == 1, "same file with stale segment lengths counts once"
        conn.execute("DELETE FROM windows WHERE id='w'")
        assert conn.execute("SELECT COUNT(*) FROM managed_media").fetchone() == (0,)
        assert conn.execute("PRAGMA foreign_key_check").fetchall() == []
    print(f"PASS SQLite retention policy: {len(cases)} protection cases, same-file segments, receipt cascade")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("executable", type=Path, nargs="?", help="freshly extracted archive.exe")
    parser.add_argument("--fixture-parent", type=Path, help="existing disposable fixture parent")
    parser.add_argument("--only", choices=CASES)
    parser.add_argument("--policy-only", action="store_true", help="run portable SQLite checks without an executable")
    args = parser.parse_args()
    if args.policy_only:
        policy_only()
        return
    if args.executable is None or args.fixture_parent is None:
        parser.error("executable and --fixture-parent are required for CLI fixtures")
    executable = args.executable.resolve(strict=True)
    parent = args.fixture_parent.resolve(strict=True)
    with tempfile.TemporaryDirectory(prefix="ac-retention-", dir=parent) as tmp:
        for name, case in CASES.items():
            if args.only in (None, name):
                case(Fixture(executable, Path(tmp) / name))
                print(f"PASS {name}")


CASES = {
    "managed-copy": managed_copy,
    "references": references,
    "reclaim": reclaim,
    "evidence": evidence,
    "retry": retry,
    "retry-filesystem": retry_filesystem,
    "interrupted-missing": interrupted_missing,
    "interrupted-new-work": interrupted_new_work,
    "replaced": replaced,
    "changed-digest": changed_digest,
    "shared": shared,
    "copied-database": copied_database,
    "recorder-lock": recorder_lock,
}


if __name__ == "__main__":
    main()
