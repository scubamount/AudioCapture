"""Compare the v2.0.0 and current recorder windows on isolated Windows desktops."""

import argparse
from contextlib import ExitStack
import ctypes
from ctypes import wintypes
import json
from pathlib import Path
import shutil
import statistics
import subprocess
import time

import psutil

from test_archive_ui import ArchiveDesktop
from test_live_performance import MIB, digest, sample, summarize, tone_peak, write_json
from test_live_ui_latency import (
    LB_GETCOUNT, LB_GETTEXT, LB_SETSEL, LIVE, LIVE_AUDIO, LIVE_STOP, LIVE_TEXT, PROCESS_LIST,
    WM_CLOSE, WM_COMMAND, approve_live, private_package, select_sources, set_checkbox, until,
)
from test_local_mp4 import create_profile


LEGACY_START, LEGACY_STOP = 134, 136  # v2.0.0 only


def legacy_source(api, window, pid):
    listing = api.control(window, PROCESS_LIST)
    until("visible source list", lambda: api.shown(listing))
    api.button(window, 108)  # Refresh

    def find_player():
        for index in range(api.send(listing, LB_GETCOUNT)):
            label = ctypes.create_unicode_buffer(32768)
            api.send(listing, LB_GETTEXT, index, ctypes.addressof(label))
            if f"PID {pid} " in label.value and "ffplay" in label.value.lower():
                return index + 1  # Index zero is valid.
        return None

    chosen = until("generated ffplay process", find_player)
    api.send(listing, LB_SETSEL, 0, -1)
    assert api.send(listing, LB_SETSEL, 1, chosen - 1) == 0
    api.send(window, WM_COMMAND, PROCESS_LIST | (1 << 16), listing)


def sample_phase(subject, seconds):
    started = time.monotonic()
    readings = []
    while True:
        elapsed = time.monotonic() - started
        readings.append(sample(subject, elapsed))
        if elapsed >= seconds:
            break
        time.sleep(0.2)
    result = summarize(readings)
    result["cpu_seconds"] = readings[-1]["cpu_s"] - readings[0]["cpu_s"]
    result["max_sampled_working_set_bytes"] = max(row["working_set"] for row in readings)
    return result


def validate_tracks(recorded, count):
    tracks = sorted(recorded.glob("*.opus"))
    if len(tracks) != count:
        raise RuntimeError(f"Expected {count} Opus tracks, found {len(tracks)}")
    amplitudes = []
    for path in tracks:
        raw = subprocess.check_output([
            "ffmpeg", "-v", "error", "-i", path, "-t", "2", "-ar", "16000", "-ac", "1",
            "-f", "s16le", "-",
        ])
        signal = tone_peak(raw, 600)
        if signal < 4 or signal < 2 * tone_peak(raw, 750):
            raise RuntimeError("The recorded track does not contain the assigned 600 Hz source")
        amplitudes.append(round(signal, 3))
    return amplitudes


def run(api, executable, ffplay, folder, baseline, seconds, warm_restart):
    folder.mkdir()
    _, env = create_profile(folder / "profile")
    recorded = folder / "recordings"
    recorded.mkdir()
    prefs = Path(env["LOCALAPPDATA"]) / "AudioCaptureRust" / "settings.json"
    prefs.parent.mkdir()
    if not baseline:
        executable = private_package(folder / "private package", executable)
    start, stop = (LEGACY_START, LEGACY_STOP) if baseline else (LIVE, LIVE_STOP)
    prefs.write_text(json.dumps({"version": 1, "settings": {
        "folder": str(recorded), "format": "opus", "opus_kbps": 32, "channels": 1,
        "separate": True, "mixed": False, "skip_silence": False, "active_only": True,
        "system": False, "mic": None,
    }}), encoding="utf-8")
    with ExitStack() as stack:
        name, desktop = stack.enter_context(api.desktop())
        player = stack.enter_context(api.process(ffplay, name, env, folder, args=[
            "-nostats", "-loglevel", "quiet", "-volume", "100", "-window_title", "Recorder fixture",
            "-showmode", "1", "-f", "lavfi", "-i", "sine=frequency=600:sample_rate=48000,volume=0.0078125",
        ]))
        time.sleep(2)  # Allow WASAPI to create the renderer's audio session.
        recorder = stack.enter_context(api.process(executable, name, env, folder))
        window = until("recorder window", lambda: api.window(desktop, recorder.pid, "Audio Capture"))
        if not baseline:
            api.navigate(window, "Transcribe")
        api.checked(api.user.SetWindowPos(window, None, 14, 14, 900, 700, 0x14))
        if baseline:
            legacy_source(api, window, player.pid)
        else:
            select_sources(api, window, [player.pid], ffplay)
            set_checkbox(api, api.control(window, LIVE_TEXT), False)
            set_checkbox(api, api.control(window, LIVE_AUDIO), True)

        def start_recording():
            if not baseline:
                assert api.read_text(api.control(window, start)) == "Start recording"
                approve_live(api, window)
            api.button(window, start)

        start_recording()
        active_tracks = "*.opus" if baseline else "*.opus.part"
        first, = until("first recording", lambda: list(recorded.glob(active_tracks)))
        subject = psutil.Process(recorder.pid)
        phases = {key: sample_phase(subject, seconds) for key in ["cold", "steady"]}
        api.button(window, stop)
        time.sleep(1)
        phases["stopped"] = sample_phase(subject, seconds)
        if warm_restart:
            start_recording()
            until("second recording", lambda: set(recorded.glob(active_tracks)) - {first})
            phases["warm_restart"] = sample_phase(subject, seconds)
            api.button(window, stop)
            time.sleep(0.6)
        api.post(window, WM_CLOSE)
        if api.kernel.WaitForSingleObject(recorder.process, 8000) != 0:
            raise RuntimeError("Recorder did not close after the final stop")
    signal = validate_tracks(recorded, 2 if warm_restart else 1)
    recorded_phases = [phases["cold"], phases["steady"]]
    cpu = 100 * sum(p["cpu_seconds"] for p in recorded_phases) / sum(p["elapsed_s"] for p in recorded_phases)
    return {"phases": phases, "overall_cpu_percent_one_core": cpu, "tone_amplitudes": signal}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    comparison = parser.add_mutually_exclusive_group(required=True)
    comparison.add_argument("--baseline", type=Path, help="v2.0.0 audio-capture.exe for paired measurements")
    comparison.add_argument("--candidate-only", action="store_true",
                            help="Exercise the candidate's cold and warm recording; do not report a comparison")
    parser.add_argument("--candidate", type=Path, required=True)
    parser.add_argument("--output", type=Path, required=True, help="New private results directory")
    parser.add_argument("--pairs", type=int, default=5)
    parser.add_argument("--phase-seconds", type=int, default=10)
    args = parser.parse_args()
    if not 1 <= args.pairs <= 100 or not 2 <= args.phase_seconds <= 600:
        parser.error("Use 1–100 pairs and 2–600 seconds per phase")
    candidate = args.candidate.resolve(strict=True)
    ffplay = shutil.which("ffplay")
    if not ffplay or not shutil.which("ffmpeg"):
        parser.error("FFmpeg and ffplay must be on PATH")
    ffplay = Path(ffplay).resolve(strict=True)  # The source list names the executable, not its PATH link.
    root = args.output.resolve()
    root.mkdir(parents=True, exist_ok=False)
    api = ArchiveDesktop()
    api.bind(api.user, "SetWindowPos", wintypes.BOOL, wintypes.HWND, wintypes.HWND, ctypes.c_int,
             ctypes.c_int, ctypes.c_int, ctypes.c_int, wintypes.UINT)
    if args.candidate_only:
        measured = run(api, candidate, ffplay, root / "candidate", False, args.phase_seconds, True)
        write_json(root / "result.json", {"candidate_sha256": digest(candidate), "candidate": measured})
        print("Candidate recording and warm restart passed; no baseline comparison was made.")
        return
    executables = {"baseline": args.baseline.resolve(strict=True), "candidate": candidate}
    result = {"sha256": {k: digest(v) for k, v in executables.items()}, "pairs": []}
    cpu_changes, peak_changes = [], []
    for pair in range(args.pairs):
        rows = {}
        for label in (["baseline", "candidate"] if pair % 2 == 0 else ["candidate", "baseline"]):
            print(f"Pair {pair + 1}: {label}", flush=True)
            rows[label] = run(api, executables[label], ffplay, root / f"{pair + 1}-{label}", label == "baseline",
                              args.phase_seconds, pair == 0)
        cpu_changes.append(rows["candidate"]["overall_cpu_percent_one_core"] - rows["baseline"]["overall_cpu_percent_one_core"])
        peak_changes.append(rows["candidate"]["phases"]["steady"]["peak_working_set_bytes"]
                            - rows["baseline"]["phases"]["steady"]["peak_working_set_bytes"])
        result["pairs"].append(rows)
        result["median_paired_cpu_delta_points"] = statistics.median(cpu_changes)
        result["max_paired_windows_peak_delta_bytes"] = max(peak_changes)
        write_json(root / "result.json", result)
    if args.pairs >= 5 and (statistics.median(cpu_changes) > 1 or max(peak_changes) > 2 * MIB):
        raise SystemExit("Native recording exceeded its CPU or lifetime peak working-set limit")


if __name__ == "__main__":
    main()
