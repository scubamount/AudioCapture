# Audio Capture

![Audio Capture beside teal and copper waveforms and transcript lines](docs/images/audio-capture-banner.webp)

Record audio from selected Windows apps, the default playback device, or a microphone. Save a mix, separate tracks, or both. Transcribe a finished English MP4 offline on your computer.

## Download for Windows 11 x64

**[Download Audio Capture 2.3.0](https://github.com/scubamount/AudioCapture/releases/download/v2.3.0/AudioCapture-Rust-Windows-x64.zip)** · [Optional Whisper base.en model](https://github.com/scubamount/AudioCapture/releases/download/v2.3.0/AudioCapture-Whisper-base.en-model.zip) · [SHA-256 checksums](https://github.com/scubamount/AudioCapture/releases/download/v2.3.0/SHA256SUMS.txt) · [Release notes](https://github.com/scubamount/AudioCapture/releases/tag/v2.3.0)

1. Extract the app ZIP to a writable folder.
2. Keep `audio-capture.exe`, `transcribe.exe`, and `archive.exe` together.
3. Run `audio-capture.exe`.

Download the model only if you want on-device English text. The app ZIP includes the operator guide, a demo-library launcher, `config/transcription.example.json`, and dependency notices. [Verify the downloads](#verify-the-downloads)

![The Audio Capture window with source selection, recording, live transcription, and completed-file controls](docs/images/recorder-overview.png)

## Record your sources

1. Choose **Transcribe**, then **Live audio**.
2. Open **Choose apps…**. Select the programs you want to record, or choose which audio to capture.
3. Add a microphone under **Sources** if you want your own voice.
4. Check **Save the audio** (and possibly **Write a live transcript**). Check **I approve this scope**.
5. Choose **Start recording** or **Start both**. Choose **Stop** to finish.

The **Keep** boxes choose what runs: **Write a live transcript**, **Save the audio**, and **Remember people**. While something is running you can add the other activity (with fresh approval) or end just one of them. For all output from the default playback device, choose **System audio**. [Recording guide](rust/README.md#record-a-discord-conversation)

The first-run profile is **Speech (Opus 32 kbps mono)**. Other profiles include Opus DTX, stereo Opus, and 16 kHz mono WAV. You can also select FLAC or MP3. **Skip silence** removes quiet intervals from the saved timeline. [Choose a profile](rust/README.md#choose-a-recording-profile) · [Recording settings screenshot](docs/images/recording-profiles.png)

## One library for everything

Recordings and their transcripts enter one local library. In the same window, **Recordings** lists them newest first with an automatic name, **Search** finds passages, **People** holds voice examples, and **Topics** groups what was said. Audio and the SQLite index stay on this PC. [Library guide](rust/README.md#earlier-recordings-and-transcripts)

Earlier recordings and transcripts in your recordings and transcript folders are brought in automatically at startup, and again after you change Settings or install the voice models. Nothing is moved, copied, or deleted. The library keeps working in one database; a library chosen in **Settings** is used from the next start. `archive.exe` lists, searches, exports, backs up, and trims the library.

## Transcribe an English MP4 offline

1. On first use, open **Settings** and install the English model, or follow the model line in **Transcribe** and choose **Use model ZIP…** with the downloaded pack.
2. In **Transcribe**, choose **Saved file**, then **Choose file…**. Pick one finished WAV, MP3, FLAC, Ogg Opus, M4A, or MP4.
3. Check the save location. By default, the app creates a new folder beside the source file for `transcript.txt` and `transcript.json`. Choose **Change save folder…** to use another existing folder.
4. Choose **Transcribe**. Read the timed text under **Transcript**. **Status** shows where the files were saved.

Each job transcribes the first audio track of one finished file. Audio Capture runs Whisper on the CPU without sending the file to a service. [Offline setup and output files](rust/README.md#transcribe-an-mp4-offline) · [Model import screenshot](docs/images/local-mp4.png)

![Completed MP4 job showing two timed transcript segments from generated speech](docs/images/local-mp4-review.png)

### Run a local job from an agent or script

The Windows UI, JSON CLI, and Model Context Protocol (MCP) server use the same local job queue. Use an operator-provisioned grant to limit an agent to selected input and output paths. Preview the job. Approve it to start work. [Grant and job examples](rust/README.md#control-a-local-mp4-job)

| Interface | Entry point |
| --- | --- |
| JSON CLI | `audio-capture.exe control` |
| stdio MCP | `audio-capture.exe mcp` |
| Existing terminal CLI | `transcribe.exe control` |

From PowerShell in the app folder, query the supported operations.

```powershell
'{"schema_version":1}' | .\audio-capture.exe control diagnostics capabilities --json --input -
```

## Transcribe through an endpoint

Open **Transcript options** in **Live audio** to load your config or enter a compatible endpoint and model. For speech during a call, approve the scope and use **Start transcription**. Recording and live transcription start and stop independently, or together with **Start both**. [Live transcription guide](docs/live-transcription.md) · [Live settings screenshot](docs/images/live-transcription.png)

For completed audio or video files, choose **Transcribe**, then **Saved file**, and select **Use an endpoint…**. Review the transfer before you approve it. For video, the worker extracts the first audio track and sends only audio. [Endpoint batch guide](rust/README.md#use-an-endpoint-for-completed-files)

Speaker attribution, name review, and memory export are separate workflows for finished transcripts. Speaker analysis can use compatible provider results or an optional local adapter. [Speaker and memory guide](docs/speaker-workflow.md)

## Measured on Windows

One 5-minute 49-second English MP4 produced identical text and timed JSON through the native UI, CLI, and MCP. Each interface processed the file once on the same Windows PC. The three runs took 119 to 154 seconds and used about 571 MiB of peak committed memory per process. [Method and results](docs/performance.md#offline-mp4-transcription)

![Elapsed MP4 transcription time for each interface and the decoded audio duration](docs/images/benchmarks/local-mp4.svg)

Explore storage and recording measurements in the benchmark guide. [All benchmark figures](docs/benchmarks/README.md)

## Verify the downloads

Save `SHA256SUMS.txt` beside the ZIP files. Run these commands in PowerShell before you extract them. The check covers the Windows app ZIP and the model ZIP if present.

```powershell
$zipNames = @('AudioCapture-Rust-Windows-x64.zip')
$modelZip = 'AudioCapture-Whisper-base.en-model.zip'
if (Test-Path -LiteralPath $modelZip) { $zipNames += $modelZip }
$checksums = Get-Content -LiteralPath .\SHA256SUMS.txt

foreach ($zip in $zipNames) {
    $pattern = '^([0-9a-f]{64})\s+\*?' + [regex]::Escape($zip) + '$'
    $line = $checksums | Where-Object { $_ -match $pattern } | Select-Object -First 1
    if (!$line) { throw "Missing checksum for $zip." }

    $expected = ($line -split '\s+', 2)[0]
    $actual = (Get-FileHash -LiteralPath $zip -Algorithm SHA256).Hash
    if ($actual -ne $expected) { throw "Checksum mismatch for $zip." }
    "Verified $zip"
}
```

## Project documentation

| Task | Guide |
| --- | --- |
| Run the app, load a config, or fix a problem | [Operator guide](rust/README.md) |
| Build the portable app from source | [Build guide](BUILD.md) |
| Locate code, tests, and specifications | [Maintainer wiki](docs/wiki/README.md) |
| Track the native transcription and agent controls | [OpenSpec implementation notes](openspec/changes/integrate-native-workflows-and-agent-control/tasks.md) |
| Use the original Win32 recorder | [Legacy guide](docs/legacy/README.md) · [Legacy build](docs/legacy/BUILD.md) · [Original download](https://github.com/masonasons/AudioCapture/releases/tag/latest) |

## License

This project is provided as-is for educational and personal use.

## Credits

The original AudioCapture project is by masonasons. Its README states, “This was written with Claude Code.” [Original project](https://github.com/masonasons/AudioCapture)

The Rust app uses WASAPI for capture, Win32 for its controls, and Media Foundation for decoding video audio. Candle runs the offline model. See `licenses/DEPENDENCIES.md` in the app ZIP for dependency notices.
