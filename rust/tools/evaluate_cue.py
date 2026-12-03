"""Opt-in Windows research: score Cue VAD and two local live workers on generated PCM.

Example: py tools/evaluate_cue.py --cue-dir C:/cue --old-worker A:/transcribe.exe --new-worker B:/transcribe.exe
"""

import argparse
from hashlib import sha256
from importlib.metadata import PackageNotFoundError, version
import json
import math
from pathlib import Path
import re
import subprocess
from tempfile import TemporaryDirectory


CUE_VERSION = "0.6.0"
CUE_GIT = "c9cd06d908eeb32dabfbdde6811817b5a5c3ef34"
CUE_HF = "0b404bbf29f3480ad7539de8bcbf36ea4b89a5b5"
SOURCES = ["Microphone", "Generated app"]
SPEECH = {
    "phrase-a": "The blue train leaves at noon.",
    "phrase-b": "The red boat crosses the lake.",
    "yes": "Yes.",
    "no": "No.",
    "genuine-thanks": "Thanks for watching!",
    "genuine-thank-you": "Thank you.",
}
VOICE = "Microsoft David Desktop"
SYNTHESIZE = r"""
$ErrorActionPreference = 'Stop'
Add-Type -AssemblyName System.Speech
$speaker = [System.Speech.Synthesis.SpeechSynthesizer]::new()
$speaker.SelectVoice('Microsoft David Desktop')
$format = [System.Speech.AudioFormat.SpeechAudioFormatInfo]::new(48000, 'Sixteen', 'Mono')
$lines = ConvertFrom-Json ([Console]::In.ReadToEnd())
foreach ($line in $lines.PSObject.Properties) {
    $speaker.SetOutputToWaveFile((Join-Path (Get-Location).Path ($line.Name + '.wav')), $format)
    $speaker.Speak($line.Value)
    $speaker.SetOutputToNull()
}
$speaker.Dispose()
"""


def cases(np, speech_dir):
    from types import SimpleNamespace
    import test_live_quiet as quiet

    wavs = {name: speech_dir / f"{name}.wav" for name in SPEECH}
    for path in wavs.values():
        if not path.is_file():
            raise ValueError(f"Missing speech fixture: {path}")
    first = SPEECH["phrase-a"]
    second = SPEECH["phrase-b"]
    args = SimpleNamespace(first=wavs["phrase-a"], second=wavs["phrase-b"],
                           first_word=first, second_word=second, yes=wavs["yes"], no=wavs["no"],
                           thanks=wavs["genuine-thanks"])
    rows = list(quiet.windows(args))
    t = np.arange(quiet.FRAMES) / quiet.RATE
    rng = np.random.default_rng(80201)
    white = rng.normal(0, 1, quiet.FRAMES)
    # Held-out nonverbal app/game sounds: harmonic notes, swept chirps, and impacts.
    notes = [220., 277.18, 329.63, 440., 392., 329.63]
    phase = math.tau * np.cumsum(np.choose((t / .34).astype(int) % 6, notes)) / quiet.RATE
    arpeggio = (np.sin(phase) + .45 * np.sin(2 * phase) + .2 * np.sin(3 * phase)) * np.exp(-(t % .34) * 6)
    phase = math.tau * (175 * t + 1450 * (t % .47) ** 2)
    chirps = (np.sin(phase) + .35 * np.sin(2 * phase)) * (t % .47 < .19)
    impact = np.exp(-(t % .72) * 25) * (np.sin(math.tau * (100 * t + 9 * np.sin(math.tau * 6 * t)))
                                       + .45 * np.sin(math.tau * 298 * t) + .15 * white)
    thank_you = quiet.phrase(wavs["genuine-thank-you"], 1)
    rows.extend([
        ("game arpeggio", 2600 * arpeggio, None),
        ("electronic chirps", 1300 * chirps, None),
        ("repeated game impact", 1800 * impact, None),
        ("spoken Thank you", thank_you, SPEECH["genuine-thank-you"]),
        ("repeated spoken Thank you", thank_you, SPEECH["genuine-thank-you"]),
        ("soft phrase over hum", np.asarray(quiet.phrase(wavs["phrase-a"], 8))
         + 35 * np.sin(math.tau * 60 * t), first),
        ("faint phrase over hiss", np.asarray(quiet.phrase(wavs["phrase-b"], 64))
         + rng.integers(-12, 13, quiet.FRAMES), second),
    ])
    for name, samples, expected in rows:
        data = np.asarray(samples)
        if data.dtype != "<i2":
            data = np.rint(data).clip(-32768, 32767).astype("<i2")
        yield name, data.tobytes(), expected


def cue_spans(alkove, models, data, rate):
    result = alkove.process(models, data, rate=rate, focus=False, cue=True, normalize=False)
    seconds = len(data) / rate
    return [[max(0., span.start), min(seconds, span.end)] for span in result.speech
            if max(0., span.start) < min(seconds, span.end)]


def evaluate_cue(alkove, np, models, fixtures, rate, max_gain_db):
    max_gain = 10 ** (max_gain_db / 20) if max_gain_db is not None else None
    for _, pcm, _ in fixtures:
        samples = np.frombuffer(pcm, dtype="<i2")
        result = {"raw_default": cue_spans(alkove, models, samples, rate)}
        if max_gain is not None:
            peak = max(-int(samples.min()), int(samples.max()))
            gain = max(1., min(max_gain, 8192 / peak)) if peak else 1.
            # This copy is only for Cue. The original PCM bytes always go to Whisper.
            boosted = np.rint(samples * gain).astype("<i2") if gain > 1. else samples
            result["bounded_gain"] = cue_spans(alkove, models, boosted, rate) if gain > 1. else result["raw_default"]
            result["applied_gain_db"] = round(20 * math.log10(gain), 2)
        yield result


def collect_worker(worker, root, fixtures):
    from test_live_quiet import FRAMES
    from test_live_worker import Harness, PACKET_FRAMES, encode_audio, encode_control, index_for, start
    from test_local_mp4 import create_profile

    root.mkdir()
    output, env = create_profile(root / "profile")
    harness = Harness(worker, root)
    harness.env = env
    slots = {}
    labels = [item for source in SOURCES for item in ("--source", source)]
    with harness.child("live", "--local", "--confirmed", "--output-dir", output, *labels) as child:
        child.state("ready")
        draft = str(start(child, "cue-evaluation", SOURCES))
        for i in range(len(fixtures)):
            first = i * FRAMES
            # Give the two sources distinct inputs at the same timestamp. Each sees every case once.
            pair = (i, (i + 1) % len(fixtures))
            for source, case in zip(SOURCES, pair):
                slots[(source, first, first + FRAMES)] = (source, case)
            for offset in range(0, FRAMES, PACKET_FRAMES):
                for source, case in enumerate(pair):
                    packet = fixtures[case][1][2 * offset:2 * (offset + PACKET_FRAMES)]
                    child.send(encode_audio(source, first + offset, packet))
            # Default ungated intake sends one request per full window (including empty results).
            # Await the committed statuses to bound backlog; speculative previews are not scored.
            for _ in SOURCES:
                child.state("active", lambda row: row.get("path") == draft and "hypothesis" not in row
                            and ". Request " in row["message"])
        cutoff = len(fixtures) * FRAMES
        child.send(encode_control("End", end=cutoff))
        saved = Path(child.state("complete")["path"])
        child.done()
    _, rows = index_for(saved)
    if (rows[0]["type"] != "begin" or rows[0]["sources"] != SOURCES
            or rows[-1]["type"] != "end" or rows[-1]["cutoff_frame"] != cutoff
            or rows[-1]["incomplete"] or rows[-1]["gaps"]):
        raise ValueError(f"{worker}: incomplete or unexpected live interval")
    emitted = {}
    for row in rows:
        if row["type"] != "speech":
            continue
        slot = row["source"], row["start_frame"], row["end_frame"]
        if slot not in slots:
            raise ValueError(f"{worker}: duplicate or unexpected committed window {slot}")
        emitted[slots.pop(slot)] = row["text"]
    if slots:
        raise ValueError(f"{worker}: missing completed source windows: {list(slots)}")
    return emitted


def words(text):
    return re.findall(r"[^\W_]+(?:'[^\W_]+)?", text.casefold().replace("’", "'"))


def score(reference, text):
    from live_quality_asr import word_alignment

    expected, heard = words(reference or ""), words(text)
    edits, matched = word_alignment(expected, heard)
    missing = [w for i, w in enumerate(expected) if i not in matched]
    return dict(text=text, correct_words=len(matched), missed_words=len(missing), missing=missing,
                substitutions=edits["substitutions"], deletions=edits["deletions"], insertions=edits["insertions"],
                false_utterances=int(not expected and bool(heard)), exact_speech=int(bool(expected) and not edits))


def summarize(rows, worker_names, cue_modes):
    speech = [row for row in rows if row["reference"]]
    noise = [row for row in rows if not row["reference"]]
    return {
        "speech_windows": len(speech), "noise_windows": len(noise),
        "reference_words": sum(len(words(row["reference"])) for row in speech),
        "cue_detection": {mode: {
            "missed_speech_windows": sum(not row["cue"][mode] for row in speech),
            "false_voice_windows": sum(bool(row["cue"][mode]) for row in noise),
        } for mode in cue_modes},
        "worker_words": {name: {
            key: sum(row["workers"][name][key] for row in rows)
            for key in ("correct_words", "missed_words", "substitutions", "deletions", "insertions", "false_utterances", "exact_speech")
        } for name in worker_names},
        # Counterfactual only: discard the whole window if Cue found no speech, never crop or boost ASR.
        "if_cue_gated_whole_windows": {mode: {name: {
            key: sum(r["workers"][name][key] for r in rows if r["cue"][mode])
            for key in ("correct_words", "false_utterances")
        } for name in worker_names} for mode in cue_modes},
    }


def digest(path):
    h = sha256()
    with path.open("rb") as stream:
        for chunk in iter(lambda: stream.read(1024 * 1024), b""):
            h.update(chunk)
    return h.hexdigest()


def main():
    from test_live_worker import RATE

    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--cue-dir", required=True, type=Path, help="Local directory containing pinned alkove-cue-1.alk")
    parser.add_argument("--old-worker", required=True, type=Path, help="Stock transcribe.exe with its bundled English model")
    parser.add_argument("--new-worker", required=True, type=Path, help="Candidate transcribe.exe with the same bundled model")
    parser.add_argument("--speech-dir", type=Path, help=f"Existing public/generated {RATE} Hz mono PCM16 fixture folder; default synthesizes with {VOICE}")
    parser.add_argument("--vad-gain-db", type=float, help="Also test up to this much gain (0 to 36 dB) for Cue only")
    args = parser.parse_args()
    if args.vad_gain_db is not None and not 0 <= args.vad_gain_db <= 36:
        parser.error("--vad-gain-db must be between 0 and 36")
    cue_dir = args.cue_dir.resolve()
    if not (cue_dir / "alkove-cue-1.alk").is_file():
        parser.error(f"Expected a local {cue_dir / 'alkove-cue-1.alk'}; this tool does not download weights")
    workers = {"old": args.old_worker.resolve(), "new": args.new_worker.resolve()}
    for worker in workers.values():
        if not worker.is_file():
            parser.error(f"Worker file does not exist: {worker}")
    try:
        if version("alkove") != CUE_VERSION:
            parser.error(f"Install alkove=={CUE_VERSION} in the evaluation environment")
        import alkove
        import numpy as np
    except (ImportError, PackageNotFoundError) as error:
        parser.error(f"The optional evaluation needs alkove=={CUE_VERSION} and NumPy: {error}")
    models = alkove.Models.load(["cue"], dir=str(cue_dir), download=False)
    with TemporaryDirectory(prefix="audiocapture-cue-") as scratch:
        root = Path(scratch).resolve()
        speech_dir = args.speech_dir.resolve() if args.speech_dir else root
        if args.speech_dir is None:
            result = subprocess.run(["powershell.exe", "-NoProfile", "-NonInteractive", "-Command", SYNTHESIZE],
                                    cwd=root, input=json.dumps(SPEECH), text=True, capture_output=True, timeout=30)
            if result.returncode:
                parser.error(f"Could not synthesize with {VOICE}; supply --speech-dir. {result.stderr.strip()}")
        fixtures = list(cases(np, speech_dir))
        cue = list(evaluate_cue(alkove, np, models, fixtures, RATE, args.vad_gain_db))
        emitted = {name: collect_worker(worker, root / name, fixtures) for name, worker in workers.items()}
    rows = []
    for i, (name, pcm, reference) in enumerate(fixtures):
        pcm_hash = sha256(pcm).hexdigest()
        for source in SOURCES:
            rows.append({"case": name, "source": source, "reference": reference, "pcm_sha256": pcm_hash,
                         "cue": cue[i], "workers": {k: score(reference, v[source, i]) for k, v in emitted.items()}})
    modes = ["raw_default"] if args.vad_gain_db is None else ["raw_default", "bounded_gain"]
    print(json.dumps({"cue_version": CUE_VERSION, "cue_git_revision": CUE_GIT, "cue_hf_revision": CUE_HF,
                      "sample_rate": RATE, "numpy_version": np.__version__,
                      "speech_input": "supplied fixtures" if args.speech_dir else VOICE,
                      "vad_gain_cap_db": args.vad_gain_db,
                      "worker_sha256": {k: digest(path) for k, path in workers.items()},
                      "summary_by_source": {source: summarize([r for r in rows if r["source"] == source], workers, modes)
                                            for source in SOURCES}, "cases": rows}, indent=2, allow_nan=False))


if __name__ == "__main__":
    main()
