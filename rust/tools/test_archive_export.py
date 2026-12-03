#!/usr/bin/env python3
"""Exercise archive export with disposable files through archive.exe."""

from __future__ import annotations

import argparse
from contextlib import closing
import json
import os
from pathlib import Path
import sqlite3
import subprocess
import tempfile
from threading import Barrier, Thread


def invoke(exe: Path, archive: Path, cwd: Path, *args: str) -> subprocess.CompletedProcess[str]:
    env = os.environ.copy()
    env["AUDIO_CAPTURE_ARCHIVE"] = str(archive)
    return subprocess.run(
        [str(exe), *args],
        cwd=cwd,
        env=env,
        capture_output=True,
        text=True,
        encoding="utf-8",
        timeout=30,
        check=False,
    )


def require(condition: bool, message: str) -> None:
    if not condition:
        raise AssertionError(message)


def import_fixture(exe: Path, archive: Path, root: Path, name: str, payload: bytes) -> tuple[str, Path]:
    source = root / name
    source.write_bytes(payload)
    result = invoke(exe, archive, root, "import", str(source), "1200")
    require(result.returncode == 0, f"fixture import failed: {result.stderr}")
    window_id = result.stdout.split("\t", 1)[0].strip()
    require(bool(window_id), f"import did not report a window id: {result.stdout!r}")
    return window_id, source


def read_manifest(directory: Path) -> dict:
    return json.loads((directory / "manifest.json").read_text(encoding="utf-8"))


def manifest_strings(value: object) -> list[str]:
    if isinstance(value, dict):
        return [text for item in value.values() for text in manifest_strings(item)]
    if isinstance(value, list):
        return [text for item in value for text in manifest_strings(item)]
    return [value] if isinstance(value, str) else []


def test_complete_export_preserves_bytes(exe: Path, root: Path) -> None:
    archive = root / "complete.db"
    payload = b"generated disposable audio fixture\x00\x01"
    window_id, source = import_fixture(exe, archive, root, "meeting.wav", payload)
    output = root / "complete-output"
    result = invoke(exe, archive, root, "export", str(output), window_id)
    require(result.returncode == 0, f"complete export failed: {result.stderr}")
    require("\tcomplete\t" in result.stdout, f"CLI did not report complete status: {result.stdout!r}")
    window_dir = output / f"window-{window_id}"
    manifest = read_manifest(window_dir)
    require(manifest["status"] == "complete", "manifest did not record completion")
    segment = manifest["segments"][0]
    require(segment["status"] == "available", "present media was not marked available")
    require(segment["source_id"], "manifest omitted the segment source identity")
    relative = Path(segment["path"])
    require(not relative.is_absolute() and ".." not in relative.parts, "manifest path is not portable")
    require((window_dir / relative).read_bytes() == payload, "export changed audio bytes")
    require(str(source) not in manifest_strings(manifest), "manifest disclosed the original media path")


def test_missing_media_is_partial_and_not_playable(exe: Path, root: Path) -> None:
    archive = root / "partial.db"
    payload = b"generated missing-media fixture"
    window_id, source = import_fixture(exe, archive, root, "missing.wav", payload)
    source.unlink()
    output = root / "partial-output"
    result = invoke(exe, archive, root, "export", str(output), window_id)
    require(result.returncode != 0, "partial export returned success")
    require("\tpartial\t" in result.stdout, f"CLI omitted partial status: {result.stdout!r}")
    window_dir = output / f"window-{window_id}"
    manifest = read_manifest(window_dir)
    require(manifest["status"] == "partial", "manifest did not record partial completion")
    segment = manifest["segments"][0]
    require(segment["id"] and segment["source_id"], "missing segment identity was lost")
    require(segment["start_ms"] == 0 and segment["duration_ms"] == 1200, "missing segment time was lost")
    require(segment["status"] == "unavailable", "missing segment was not marked unavailable")
    require(segment["path"] is None, "missing segment advertised a playable path")
    require(manifest["missing_audio_segments"] == 1, "manifest missing-media count is wrong")
    require(str(source) not in manifest_strings(manifest), "manifest disclosed the missing source path")


def test_existing_file_and_empty_directory_are_never_replaced(exe: Path, root: Path) -> None:
    archive = root / "collisions.db"
    first_id, _ = import_fixture(exe, archive, root, "file-collision.wav", b"file collision")
    file_output = root / "file-output"
    file_output.mkdir()
    target_file = file_output / f"window-{first_id}"
    sentinel = b"pre-existing output"
    target_file.write_bytes(sentinel)
    result = invoke(exe, archive, root, "export", str(file_output), first_id)
    require(result.returncode != 0, "existing file destination was accepted")
    require(target_file.read_bytes() == sentinel, "existing file destination was modified")

    second_id, _ = import_fixture(exe, archive, root, "directory-collision.wav", b"directory collision")
    directory_output = root / "directory-output"
    directory_output.mkdir()
    target_dir = directory_output / f"window-{second_id}"
    target_dir.mkdir()
    result = invoke(exe, archive, root, "export", str(directory_output), second_id)
    require(result.returncode != 0, "existing empty directory destination was accepted")
    require(target_dir.is_dir() and not any(target_dir.iterdir()), "empty destination directory was modified")


def test_batch_preflight_writes_no_window_on_conflict(exe: Path, root: Path) -> None:
    archive = root / "batch.db"
    first_id, _ = import_fixture(exe, archive, root, "batch-one.wav", b"batch one")
    second_id, _ = import_fixture(exe, archive, root, "batch-two.wav", b"batch two")
    output = root / "batch-output"
    output.mkdir()
    conflict = output / f"window-{second_id}"
    conflict.mkdir()
    sentinel = conflict / "keep.bin"
    sentinel.write_bytes(b"keep")

    result = invoke(exe, archive, root, "export", str(output))
    require(result.returncode != 0, "batch with a preflight conflict returned success")
    require(not (output / f"window-{first_id}").exists(), "batch wrote a payload before preflight completed")
    require(sentinel.read_bytes() == b"keep", "batch conflict data was modified")


def test_competing_exports_have_one_exclusive_winner(exe: Path, root: Path) -> None:
    archive = root / "competing.db"
    window_id, _ = import_fixture(exe, archive, root, "competing.wav", b"competing export")
    output = root / "competing-output"
    output.mkdir()
    gate = Barrier(2)
    results: list[subprocess.CompletedProcess[str]] = []

    def export() -> None:
        gate.wait(timeout=10)
        results.append(invoke(exe, archive, root, "export", str(output), window_id))

    threads = [Thread(target=export), Thread(target=export)]
    for thread in threads:
        thread.start()
    for thread in threads:
        thread.join(timeout=40)
    require(all(not thread.is_alive() for thread in threads), "competing exports did not finish")
    require(len(results) == 2, "one competing export did not return")
    require(sorted(result.returncode == 0 for result in results) == [False, True], "exports did not have exactly one winner")
    manifest = read_manifest(output / f"window-{window_id}")
    require(manifest["status"] == "complete", "winning export lacks a completed manifest")


def test_hard_copy_error_has_no_completion_manifest(exe: Path, root: Path) -> None:
    archive = root / "hard-error.db"
    window_id, source = import_fixture(exe, archive, root, "blocked.wav", b"hard failure fixture")
    source.unlink()
    source.mkdir()
    output = root / "hard-error-output"
    result = invoke(exe, archive, root, "export", str(output), window_id)
    require(result.returncode != 0, "hard copy error returned success")
    require(not (output / f"window-{window_id}" / "manifest.json").exists(), "hard failure published a completion manifest")


def test_batch_failure_keeps_and_reports_finished_windows(exe: Path, root: Path) -> None:
    archive = root / "batch-failure.db"
    failed_id, failed_source = import_fixture(exe, archive, root, "batch-failure.wav", b"failed batch fixture")
    failed_source.unlink()
    failed_source.mkdir()
    finished_id, _ = import_fixture(exe, archive, root, "batch-finished.wav", b"finished batch fixture")
    with closing(sqlite3.connect(archive)) as database, database:
        database.execute("UPDATE windows SET started_at = 100 WHERE id = ?", (failed_id,))
        database.execute("UPDATE windows SET started_at = 200 WHERE id = ?", (finished_id,))

    output = root / "batch-failure-output"
    result = invoke(exe, archive, root, "export", str(output))
    require(result.returncode != 0, "batch hard failure returned success")
    require("\tcomplete\t" in result.stdout, "CLI did not report the window completed before failure")
    require("stopped after 1 completed window" in result.stderr, "CLI omitted prior batch completion status")
    require(read_manifest(output / f"window-{finished_id}")["status"] == "complete", "finished window was lost")
    require(not (output / f"window-{failed_id}" / "manifest.json").exists(), "failed window has a completion manifest")


def run(exe: Path) -> None:
    with tempfile.TemporaryDirectory(prefix="audio-capture-export-") as temporary:
        root = Path(temporary)
        for test in (
            test_complete_export_preserves_bytes,
            test_missing_media_is_partial_and_not_playable,
            test_existing_file_and_empty_directory_are_never_replaced,
            test_batch_preflight_writes_no_window_on_conflict,
            test_competing_exports_have_one_exclusive_winner,
            test_hard_copy_error_has_no_completion_manifest,
            test_batch_failure_keeps_and_reports_finished_windows,
        ):
            case_root = root / test.__name__
            case_root.mkdir()
            test(exe, case_root)
    print("Archive export CLI contracts passed: bytes, availability, collisions, preflight, concurrency, and failure status.")


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("archive_exe", type=Path, help="path to the native archive.exe")
    args = parser.parse_args()
    exe = args.archive_exe.resolve(strict=True)
    if not exe.is_file():
        parser.error("archive_exe must be a file")
    run(exe)


if __name__ == "__main__":
    main()
