"""Exercise folder import with synthetic local files and a packaged CLI."""
from contextlib import closing
import os
from pathlib import Path
import sqlite3
import subprocess
import sys
import tempfile


def invoke(exe, database, folder, recursive=False, quiet_seconds=0):
    env = {**os.environ, "AUDIO_CAPTURE_ARCHIVE": str(database)}
    args = [exe, "import-folder", str(folder)]
    if recursive:
        args.append("recursive")
    if quiet_seconds:
        args.append(str(quiet_seconds))
    return subprocess.run(args, env=env, capture_output=True, text=True, timeout=30)


def windows_count(database):
    with closing(sqlite3.connect(database)) as connection:
        return connection.execute("SELECT COUNT(*) FROM windows").fetchone()[0]


def test_non_directory_root_is_rejected(exe, root):
    database = root / "invalid-root.db"
    not_a_folder = root / "not-a-folder.txt"
    not_a_folder.write_bytes(b"synthetic fixture")

    result = invoke(exe, database, not_a_folder)

    assert result.returncode != 0, result.stdout
    assert result.stdout.strip() == "", result.stdout
    assert windows_count(database) == 0


def test_nested_import_duplicates_and_quiet_period(exe, root):
    database = root / "nested.db"
    folder = root / "ordinary"
    nested = folder / "nested"
    nested.mkdir(parents=True)
    (folder / "top.wav").write_bytes(b"synthetic top-level media")
    (nested / "deep.wav").write_bytes(b"synthetic nested media")
    (nested / "deep.srt").write_bytes(
        b"1\n00:00:00,000 --> 00:00:01,000\nSynthetic sidecar line.\n"
    )

    top_level = invoke(exe, database, folder)
    assert top_level.returncode == 0, top_level.stderr
    assert top_level.stdout.strip().split("\t") == ["1", "0", "0"]
    assert windows_count(database) == 1

    recursive = invoke(exe, database, folder, recursive=True)
    assert recursive.returncode == 0, recursive.stderr
    assert recursive.stdout.strip().split("\t") == ["1", "1", "0"]
    assert windows_count(database) == 2
    with closing(sqlite3.connect(database)) as connection:
        turns = connection.execute("SELECT text FROM turns").fetchall()
    assert turns == [("Synthetic sidecar line.",)], turns

    duplicate = invoke(exe, database, folder, recursive=True)
    assert duplicate.returncode == 0, duplicate.stderr
    assert duplicate.stdout.strip().split("\t") == ["0", "2", "0"]
    assert windows_count(database) == 2

    (folder / "recent.wav").write_bytes(b"synthetic quiet-period fixture")
    quiet = invoke(exe, database, folder, recursive=True, quiet_seconds=86_400)
    assert quiet.returncode == 0, quiet.stderr
    assert quiet.stdout.strip().split("\t") == ["0", "0", "3"]
    assert windows_count(database) == 2


def main(exe):
    with tempfile.TemporaryDirectory(prefix="ac-folder-contract-") as tmp:
        root = Path(tmp)
        test_non_directory_root_is_rejected(exe, root)
        test_nested_import_duplicates_and_quiet_period(exe, root)
    print("Folder import: rejects non-directory roots; preserves recursion, sidecars, duplicates, and quiet periods.")


if __name__ == "__main__":
    main(str(Path(sys.argv[1]).resolve()))
