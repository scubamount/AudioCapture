"""Exercise the packaged live-journal importer without recording or contacting ASR."""
import json
from contextlib import closing
from pathlib import Path
import shutil
import sqlite3
import subprocess
import sys
import tempfile

from test_local_mp4 import create_profile


def main(exe):
    with tempfile.TemporaryDirectory(prefix="ac-journal-check-") as tmp:
        root = Path(tmp)
        _, env = create_profile(root / "private profile")
        db = Path(env["AUDIO_CAPTURE_ARCHIVE"])
        worker = root / "transcribe.exe"
        shutil.copyfile(exe, worker)  # No adjacent production configuration or model cache.
        output = root / "Call.segments.jsonl"
        rows = [
            dict(type="begin", schema=1, session="session", interval="interval", start_frame=48000, sources=["Discord.exe", "Microphone"]),
            dict(type="speech", id="one", source="Discord.exe", start_frame=48000, end_frame=96000, text="Synthetic first turn."),
            dict(type="speech", id="two", source="Microphone", start_frame=72000, end_frame=120000, text="Synthetic reply."),
            dict(type="gap", id="lost", source="Discord.exe", start_frame=96000, end_frame=144000, reason="offline"),
            dict(type="end", cutoff_frame=144000, speech_entries=2, gaps=1, incomplete=True),
        ]
        def write(path, entries):
            path.write_bytes(b"".join((json.dumps(dict(e, sequence=i)) + "\n").encode() for i, e in enumerate(entries, 1)))
        def invoke(path):
            return subprocess.run([worker, "archive-live", str(path)], cwd=root, env=env,
                                  stdin=subprocess.DEVNULL, capture_output=True, encoding="utf-8", timeout=30)
        write(output, rows)
        original = output.read_bytes()
        for _ in range(2):
            r = invoke(output)
            assert r.returncode == 0, r.stderr
        assert output.read_bytes() == original
        with closing(sqlite3.connect(db.as_uri() + "?mode=ro", uri=True)) as conn:
            assert conn.execute("select origin,state from windows").fetchall() == [("live-index", "partial")]
            assert conn.execute("select count(*) from transcripts").fetchone() == (1,)
            turns = conn.execute("select display_name, t.start_ms, t.end_ms, t.text from turns t join sources s on s.id=t.source_id order by t.start_ms").fetchall()
            assert turns == [("Discord.exe", 0, 1000, "Synthetic first turn."), ("Microphone", 500, 1500, "Synthetic reply.")], turns
            assert conn.execute("select count(*) from turns_fts where turns_fts match 'reply'").fetchone() == (1,)
            assert conn.execute("select sum(gap_ms) from coverage").fetchone() == (1000,)
            assert conn.execute("select count(*) from segments").fetchone() == (0,)
            assert not conn.execute("select id from people_voice_evidence limit 1").fetchone(), "Journal import enrolled a voice"
            assert not conn.execute("select id from turns where person_id is not null limit 1").fetchone()
        bad = root / "Incomplete.segments.jsonl"
        write(bad, rows[:-1]); assert invoke(bad).returncode != 0
        write(bad, [*rows[:-1], {**rows[-1], "gaps": 0}]); assert invoke(bad).returncode != 0
        with closing(sqlite3.connect(db.as_uri() + "?mode=ro", uri=True)) as conn:
            assert conn.execute("select count(*) from windows").fetchone() == (1,)
        print("Packaged journal import: two sources, exact relative times, FTS, gap, idempotence, invalid-input isolation, input unchanged.")


if __name__ == "__main__":
    main(Path(sys.argv[1]).resolve())
