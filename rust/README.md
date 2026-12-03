# Audio Capture 2.3.0 for Windows

Audio Capture can record a call, write a transcript, or do both. It can also transcribe a saved file. English recognition runs on this computer by default; saving audio, remembering voices, and sending audio to a server are separate choices. `2.3.0` is the version of this Windows 11 x64 build.

To save just the words, open `audio-capture.exe` and choose **Transcribe**, then **Live audio**. Select your sources. Leave **Write a live transcript** on, **Save the audio** and **Remember people** off, and **Use configured server** off in **Transcript options**. Check the sources, destination, and transcript folder in the scope. Check **I approve this scope** and choose **Start transcription**. Choose **Stop transcription** when finished. Once the text is saved, **Open transcript** opens it and **Open folder** shows the files.

| Task | Guide |
| --- | --- |
| Record without transcribing | [Record a Discord conversation](#record-a-discord-conversation) · [Choose a recording profile](#choose-a-recording-profile) |
| Write live text, with or without saving audio | [Transcribe during a call](#transcribe-during-a-call) |
| Choose a library, folders, or models | [Set up your library once](#set-up-your-library-once) · [Install local models](#install-local-models) |
| Find older recordings and transcripts | [Earlier recordings and transcripts](#earlier-recordings-and-transcripts) |
| Find a recording, follow a topic, or save a note | [Names and Topics](#names-and-topics) |
| Remember voices and review the evidence | [Remember people for one live session](#remember-people-for-one-live-session) |
| Turn a finished recording into timed text offline | [Transcribe an MP4 offline](#transcribe-an-mp4-offline) |
| Submit an offline MP4 from an agent | [Control a local MP4 job](#control-a-local-mp4-job) |
| Use a configured service | [Transcribe during a call](#transcribe-during-a-call) · [Use an endpoint for completed files](#use-an-endpoint-for-completed-files) |
| Attribute speakers and export approved text | [Review speakers and export memory](#review-speakers-and-export-memory) |

## Open the portable package

1. Compare the private Windows x64 app ZIP's SHA-256 with the hash supplied with the build.
2. Extract the ZIP to a folder you can write to. Keep `audio-capture.exe`, `transcribe.exe`, and `archive.exe` together.
3. Open `audio-capture.exe` for everyday use. To try a separate profile, run `Start Archive Preview.cmd` instead. It puts the demo database at `preview-data\archive.db` beside the launcher and keeps its preferences, default media folders, and installed models under `preview-data`. It does not copy your normal library or start capture. Use demo folders if you change its defaults.

All six pages open in one dark window. The navigation list on the left starts with **Transcribe**. Under **LIBRARY** are **Recordings**, **Search**, **People**, and **Topics**, with **Settings** at the bottom of the list. When the app is narrow, the choices run across the top. F1–F5 open Transcribe, Recordings, Search, People, and Topics, respectively; Tab moves between controls. Opening a page, selecting a person, or checking model status does not start capture or playback, save anyone's voice, or contact a recognition service.

A new profile opens in **Transcribe** on **Live audio**. If you have an existing library or recognized recording preferences, or started with an explicit library override such as the demo launcher, the app opens in **Recordings**. Choose **Transcribe** for either **Live audio** or **Saved file**. Returning there takes you to the mode you last used, or to the live session if transcription is running.

In **Search**, type a query and select a result to preview the passage without playing audio. In a narrow view, press Enter on the result to open its preview. Choose **Open in Recordings** to read the transcript at the matching passage. **Back to results** restores your search. In **Recordings**, use **Find in this recording** or Ctrl+F to search the displayed transcript.

In **Recordings**, **Export locally** saves the selected recording under `exports` beside the library database. The destination must support hard links, as NTFS does. If a folder has no `manifest.json`, the export did not finish. Retrying creates a new destination rather than replacing the old one. A partial export keeps available text and lists missing audio. Check the manifest before sharing.

Ordinary imports, including folder imports, reference original files. `archive.exe import FILE [duration-ms] --managed-copy` makes a library-managed copy. The quota counts managed copies, including protected ones, but not originals. In this preview, use `archive.exe retain QUOTA_BYTES` only with a disposable library; close the preview app first. `archive.exe seed` and `archive.exe bench` write test entries. They refuse to run without `AUDIO_CAPTURE_ARCHIVE` set: point it at a database in a disposable test folder, never your everyday library.

Normal builds under the same Windows account share the configured library. Each copy of the demo launcher uses its own `preview-data` folder. Close the old app before opening the same library in a different build.

If the approved library is missing or has been replaced before the transcription worker is ready, transcription does not start, no transcript is written, and no audio is sent for recognition. If you started both activities, recording may already be running. Select the intended library and approve the new scope. If the text cannot be added to the library after capture starts, stopping transcription still saves the `.txt` and `.segments.jsonl` files when the transcript folder is writable. Keep both. Use the retry command from the warning, which supplies the paths, library ID, and hash:

```powershell
.\transcribe.exe archive-live "D:\Transcripts\call.segments.jsonl" --existing-library "D:\Library\archive.db" --archive-id UUID --index-sha256 HASH
```

The retry command checks both the destination and the input. `--existing-library` never creates a missing database, and `--archive-id` rejects a replacement at that path. `--index-sha256` checks the index against the original save receipt. `--existing-library` requires that hash: copy the whole command from the warning rather than calculating a new hash. The retry adds text, times, sources, and known gaps without reading audio or retaining voices. Retrying the same index does not duplicate the transcript. Use `archive-live INDEX` without the recovery flags only for a deliberate manual import.

The ZIP includes this guide, `config/transcription.example.json`, and dependency notices at `licenses/DEPENDENCIES.md`.

## Set up your library once

Open **Settings**. Under **Library**, check **Library in use now** and **Library selected for the next start**. To reuse a database, choose **Choose existing library…** and select the database file itself, not its folder or a `-wal` or `-shm` file. To keep a separate history, choose **Create new library…** and enter a new filename. **Apply** saves your choices; **Discard changes** drops edits you have not applied.

The running app keeps its original library until you restart. Choosing an existing library uses it in place, without copying the database or moving media. An `AUDIO_CAPTURE_ARCHIVE` override at launch takes priority over the saved choice, which takes priority over the default. Clear a stale override in the launching environment and reopen the app normally. If the selected database disappears or is incompatible, choose the correct one or explicitly create another. The app does not silently replace it.

Under **Folders**, you can set **Recordings folder** and **Transcript folder**, then choose **Apply**. Under **New sessions**, **Recognize voices with People** sets the initial choice for live transcription and enables voice checking for eligible earlier recordings once the voice models are installed. **On this computer** and **On my server** set the initial recognition choice. Connecting to a server does not grant permission to send audio. Before each start, check the actual sources, folders, recognition route, and what will be kept.

| What | Normal Windows location or behavior |
| --- | --- |
| Library and People evidence | `%LOCALAPPDATA%\AudioCaptureRust\archive\archive.db` by default. Short voice examples and fingerprints are stored inside the selected database. If that database is on a share or in a synced folder, its access and sync settings also apply to the evidence. |
| Recordings and imported media | `%USERPROFILE%\Documents\AudioCaptures` by default. Ordinary imports reference originals in place. An explicit `--managed-copy` saves a copy in an `archive-media-*` folder beside the database. |
| Live transcripts | `%LOCALAPPDATA%\AudioCaptureRust\Transcripts` by default. A successful stop saves the `.txt` and `.segments.jsonl` files in the displayed folder. The per-user recovery cache is under `%LOCALAPPDATA%\AudioCaptureRust\live-v1`. |
| Configuration | Under `%LOCALAPPDATA%\AudioCaptureRust`: `library.json` for the library and new-session choices, `settings.json` for recording and folder preferences, and `transcription.json` for saved server settings. Store only the API-key variable name, never the key, in these files. |
| Models | Under `%LOCALAPPDATA%\AudioCaptureRust\models`: `whisper-base.en\<revision>` for English recognition and `alkove-1\v1` for People. The app can also use a verified English model at `models\whisper-base.en\<revision>` beside `transcribe.exe`. |

Normal builds share the selected library, original media, and per-user files. Save server settings in **Settings** to reuse them in a new app folder. Loading a config does not select a server. If you saved **On my server**, the app restores that choice on launch, but approval starts unchecked and no audio is sent. Clear **Use configured server** before approving an on-device session.

## Earlier recordings and transcripts

Audio Capture checks for earlier files at startup, after you apply changes in **Settings**, and after the voice models become ready. It checks the recordings folder, the default and saved transcript folders, locations in live transcript receipts, and folders already known to the library. It does not scan the whole computer. Capture takes priority: the check stops if capture starts and resumes when capture ends.

Files from one recording become one library entry with its sources, original start and end times, and any matching transcript. If the original clock is missing, the app estimates the times from the audio duration and file time. The check reads finished live transcripts and matching batch transcript files saved alongside the original media. It does not search inside the result folders created by **Saved file**. Text with no matching audio can still appear on its own.

This check never copies, moves, renames, deletes, or retranscribes original audio. Running it again does not add duplicates. Unreadable or unfinished items are skipped and counted; readable parts can still be brought in. When there is room below **Topics** in the navigation list, you can see progress and the result, such as “Looking for earlier recordings and transcripts.” or “Added 1 recording and 2 transcripts.” A check that adds nothing leaves no result message.

With **Recognize voices with People** on in **Settings** and the voice models installed, the app also looks for voice examples. It needs a timed passage and uninterrupted audio from one separate source track. WAV, FLAC, and Opus tracks can be used; a mix alone, an MP3, or untimed text cannot supply an example. A recording without a clear example is skipped for People, not removed from the library. Retained examples and fingerprints stay in the library until forgotten.

To check by hand, run `.\transcribe.exe library-catchup` in the app folder. It prints the final summary, such as “Everything from earlier versions is already here.” For progress, run `.\transcribe.exe library-catchup --json`. It prints one JSON object per update, with `phase`, `done`, `total`, `recordings`, `transcripts`, `people`, `skipped`, and `message`. The last phase is `done` or `failed`.

Add `--people` to either command to check for voices. If the models are absent, the command reports “People skipped: voice models are not installed.” It also reports when models cannot be verified or opened, or an individual recording has to be skipped.

## Names and Topics

In **Recordings**, each row shows the recording's name and a short date in local time. The details show its topics. The app picks key phrases from available transcript text to name recordings and find topics. This happens on this computer without a model or a network request. If there is no useful phrase, the recording keeps its default name. To keep your own name, select the recording, choose **Rename…**, type the name, and choose **Save name**. Later transcript changes will not replace it.

In **Topics**, choose a topic to see its recordings and passages. Select a passage to read it, or choose **Open in Recordings** to read it in context. To make a note, choose the passage, type your note, and choose **Save note**. The app supplies a title from the note and its cited text, or uses “Saved note” if no phrase stands out. Changing passages while writing does not change the citation; clear the draft to start a note about a different passage.

Choose **All saved notes** to see notes across topics. Select a note and choose **Review source** to open its cited passage. If the note shows that its sources changed, choose **Review changes**, read each current passage, and choose **Confirm sources** only if they still support the note.

## Install local models

Recording and browsing need no model files. Whisper base.en transcribes English on this computer. Alkove Cue, Timbre, and Focus are for People. Server transcription does not require Whisper. The local models do not need Python, administrator access, an API key, or a server.

In **Settings**, find **Speech and voice models**. Each model shows **Installed**, **Not installed**, or **Needs repair**. **Unavailable** means the files could not be checked; check access and choose **Check again**. The app looks for verified copies beside the app, in the per-user model folder, and in the `models` folders of other app copies in the same parent folder. If all models are installed, there is nothing to install. If all missing files are available locally, choose **Install from copies on this computer**. Otherwise the offer names the models it needs; **Model folders and files** lists each download and its size. Setup does not record, upload audio, or send voice evidence.

For an offline installation, put the three `.alk` files below in one folder under their exact names. Include the unextracted official Whisper ZIP unless a verified Whisper copy is available. In **Settings**, choose **Use a folder…** and select that folder. For English text alone, use the model line in **Transcribe**: it offers **Install Whisper (no download)** for a verified copy, or a download labeled with its size. You can also choose **Use model ZIP…**. In **Saved file**, **More options** offers **Use model folder…**.

`.\transcribe.exe local-setup status` checks local files without downloading or installing. Its JSON reports `ready`, `missing`, `invalid`, or `unavailable` for `whisper` and `people`, with per-file voice states in `people_models`. Each entry in `models` includes `state`, `local_copy`, `download_file`, and `download_bytes`; the top-level `download_bytes` is the total. For ready Whisper, `whisper_origin` is `shipped` beside this app or `installed` in the per-user folder.

`.\transcribe.exe local-setup install --confirmed` reuses verified copies and downloads only what is missing. To allow no downloads, use `.\transcribe.exe local-setup install --downloads none --confirmed`; to approve particular downloads, replace `none` with their comma-separated filenames. `.\transcribe.exe local-setup import "D:\AudioCapture-models" --confirmed` installs from the specified folder without network access. You can leave **Settings** and stop an active transcription during installation. Exiting Audio Capture stops setup.

These downloads have fixed versions, sizes, and SHA-256 hashes. To check an offline file in PowerShell, use `(Get-Item -LiteralPath 'D:\AudioCapture-models\alkove-timbre-1.alk').Length` and `Get-FileHash -Algorithm SHA256 -LiteralPath 'D:\AudioCapture-models\alkove-timbre-1.alk'`.

| Input and version | Bytes | SHA-256 |
| --- | ---: | --- |
| [AudioCapture-Whisper-base.en-model.zip](https://github.com/scubamount/AudioCapture/releases/download/v2.3.0/AudioCapture-Whisper-base.en-model.zip) · pack `v2.2.1`, [OpenAI Whisper base.en revision `911407f4214e0e1d82085af863093ec0b66f9cd6`](https://huggingface.co/openai/whisper-base.en/tree/911407f4214e0e1d82085af863093ec0b66f9cd6) | 170,376,544 | `6b97aa2a9c1c91837fe54a9780dad70503414d814fb3a1c7dc76886700bec6d2` |
| [alkove-cue-1.alk](https://huggingface.co/alkove-ai/alkove-cue-1/resolve/0b404bbf29f3480ad7539de8bcbf36ea4b89a5b5/alkove-cue-1.alk) · Cue 1 revision `0b404bbf29f3480ad7539de8bcbf36ea4b89a5b5` | 1,334,468 | `b5b7b3e239203eac95bb4510ae7a9c057e79959926dfb64665f46eccc1e4d3de` |
| [alkove-timbre-1.alk](https://huggingface.co/alkove-ai/alkove-timbre-1/resolve/c4770d4575c7e37306708351b18b39fb211b2c14/alkove-timbre-1.alk) · Timbre 1 revision `c4770d4575c7e37306708351b18b39fb211b2c14` | 970,064 | `fc94dfff533f1a4fb2abea172c1f5ff7a92cc00c6331275ea1a26e38f877b0e8` |
| [alkove-focus-1.alk](https://huggingface.co/alkove-ai/alkove-focus-1/resolve/bb6db3ecd63f322565c1b625635c762b1a5797cd/alkove-focus-1.alk) · Focus 1 revision `bb6db3ecd63f322565c1b625635c762b1a5797cd` | 2,320,032 | `25028c1f9faf765ccab4076716b5e8a8e756cd7662babd2bc078951982df5ce4` |

The Whisper ZIP includes the model card and Apache-2.0 license. Setup also verifies the extracted `config.json` (1,937 bytes, SHA-256 `160c1df40a60d4ef5a6014d536fd845c33aabfd1f318458ac7f87cfe91ebbe76`), `tokenizer.json` (2,405,679 bytes, `5eb60cec1e77aeeb6869a2bb5a8e01a84c3fe5d072d75369343021fe6f5310d0`), and `model.safetensors` (290,401,888 bytes, `d4dd5542fd6a1d35639e21384238f3bfe6c557c849d392b5905d33ee29e71db5`).

People uses the native [Alkove SDK v0.6.0 at `c9cd06d908eeb32dabfbdde6811817b5a5c3ef34`](https://github.com/alkove-ai/alkove/tree/c9cd06d908eeb32dabfbdde6811817b5a5c3ef34). Its [model manifest](https://github.com/alkove-ai/alkove/blob/c9cd06d908eeb32dabfbdde6811817b5a5c3ef34/crates/core/models.json) pins these three weights. The app ZIP includes the SDK's Apache-2.0 licenses and notices under `licenses/alkove-engine-0.6.0/` and `licenses/alkove-core-0.6.0/`. The latter also contains each model's full `LICENSE-alkove-…` and `NOTICE-alkove-…` text, including Focus's GTCRN attribution.

## Record a Discord conversation

1. Open Discord and join the call.
2. In **Transcribe**, choose **Live audio**, then **Choose apps…**. Choose **Refresh** if needed, then select the Discord process that carries the call.
3. Select your input device under **Microphone**.
4. Under **Keep**, check **Save the audio** and clear **Write a live transcript**. Recording alone needs no speech or voice model. Leave both boxes checked if you want audio and text.
5. Open **Recording options**. Choose **Speech (Opus 32 kbps mono)** under **Recording profile**, then **Separate files** under **Recording mode**. Leave **Skip silence** off to keep quiet periods. Check **Output folder**; the default is `Documents\AudioCaptures` under your Windows user folder.
6. Read the scope, check **I approve this scope**, and choose **Start recording**. If you chose to transcribe as well, the button says **Start both**.
7. Check that Discord and your microphone show activity in **Source levels** when people speak.
8. Choose **Stop recording** to finish the recording. If both activities are running and you want to end both, leave both boxes checked and choose **Stop both**.

**Separate files** saves one track per selected program, plus your microphone if selected. The Discord track can contain several people. **Combined file** saves one mix. **Both** saves the mix and the separate files.

Each selected process includes its child processes. If Discord is missing, open **Choose apps…**, clear **Show only programs with active audio**, and choose **Refresh**. If Discord restarts, refresh and select the new process.

Use **Source levels** to check for clipping or a weak mono signal. Set **Program volume** and **Microphone volume** before you start. **Add marker** adds a numbered point marker; the first creates an Audacity-compatible `Markers-<session>.labels.txt` file beside the recordings.

All separate tracks share the same saved timeline. **Pause recording** stops saving audio until you choose **Resume recording**. **Skip silence** removes shared quiet periods. Markers follow the saved timeline, so their times may differ from elapsed call time.

### Other sources and controls

- Use Ctrl-click to select multiple programs under **Choose apps…**. Several browser tabs can share one process.
- **Capture all system audio** captures the default playback device. If you intentionally select system and program audio together, choose **Separate files** and leave **Monitor output** unset.
- To listen without recording, choose a different playback device in **Monitor output**, check **Monitor only**, check **Save the audio**, and clear **Write a live transcript**. Check that the scope says the audio is not saved, approve it, and choose **Start monitoring**. Use **Stop monitoring** to end it.
- Minimizing the app hides it in the notification area if the Audio Capture icon is available. Select the icon to restore the app.
- Under **Recording options**, enter a name in **Saved setup** and choose **Save setup** to store your sources and recording choices. Choose **Load setup** to reuse them.
- After a device change, refresh and reselect an available microphone. If several processes match a saved setup, select the one you intend to capture.

### Use a recent program

After a successful start, the app remembers the programs it used. Under **Choose apps…**, choose an entry in **Recent programs** and select **Use recent**. This selects the program's current process and its saved microphone when available. Check the sources before approving a start.

Choose **Manage recent** to turn on **Auto-select recent**. The app can select a verified match when only one process matches. Select it yourself if the executable has changed or the match is ambiguous. Choose **Forget recent** for one entry or **Clear recent** for the list. This affects the recent-program list, not People.

## Choose a recording profile

In **Live audio**, open **Recording options** to choose a profile or adjust the format, channels, bitrate, and sample rate. Available settings depend on the format.

On first launch without saved or imported settings, Audio Capture uses **Speech (Opus 32 kbps mono)**. It restores available saved settings and can read supported preferences and named presets from the original C++ recorder.

**Recording profile** sets the format, channels, and bitrate or sample rate for that format. Change the format settings directly for other combinations. The selector shows **Custom** when the choices do not match a profile.

| Recording profile | Use and tradeoff |
| --- | --- |
| **Speech (Opus 24 kbps mono)** | Use for compact call recordings. The lower bitrate can lose speech detail. |
| **Speech (Opus 32 kbps mono)** | Use for calls and transcription. It uses more space than 24 kbps Opus. |
| **Speech DTX (Opus 24 kbps mono)** | Use when storage matters most and the recording has long pauses. This experimental mode can lose quiet speech. |
| **Speech DTX (Opus 32 kbps mono)** | Use for calls with pauses when you want a higher bitrate than 24 kbps DTX. This experimental mode can still lose quiet speech. |
| **General audio (Opus 96 kbps stereo)** | Use for music and other sources that need stereo. Opus uses lossy compression. |
| **PCM reference (WAV 16 kHz mono)** | Use when a speech service needs uncompressed 16-bit PCM. It takes more space than speech Opus and saves one channel. |

Leave **Skip silence** off to keep pauses. DTX uses fewer bits during pauses instead of removing them. Test a short sample with your speech and transcription service before choosing DTX for a long recording.

WAV also offers **44100 Hz** and **48000 Hz**. **Auto (48000 Hz)** uses 48000 Hz. FLAC compresses without discarding audio information; MP3 can add encoder delay and padding.

## Transcribe during a call

In **Transcribe**, choose **Live audio**. **Write a live transcript** is on by default and **Save the audio** is off. For on-device text without voice examples, leave **Remember people** off and clear **Use configured server** in **Transcript options**. A missing local model never switches a session to a server.

1. Under **Sources**, choose the programs, system audio, or microphone you intend to transcribe. A program's audio, including Discord, can contain several people. Avoid selecting both a program and system audio if they carry the same conversation.
2. Check **Transcript output folder** in **Transcript options** and check the library shown in the scope. If no transcript folder is set, the app uses `%LOCALAPPDATA%\AudioCaptureRust\Transcripts`. Set up local models in **Settings** if needed.
3. Read the scope. It shows the sources, recognition route, destinations, and what will be kept. Choose **More details** for more information. Turn on **Remember people** only if you want to [keep voice examples](#remember-people-for-one-live-session).
4. Check **I approve this scope**, then choose **Start transcription**. Approval is for this start only. Changes to the sources, microphone, destinations, route, or what will be kept require fresh approval. Saving a preference does not grant approval.
5. Choose **Stop transcription** and wait for the result in **Transcription status**. If it says “Transcript incomplete”, open the text to review any gaps. **Open transcript** shows the words; **Open folder** shows the text and its segment index.

To use a server, enter or import its settings as [described below](#load-a-transcription-config). In **Transcript options**, check **Use configured server** and review the destination; **More details** shows the model. Approving and starting sends short WAV chunks of your selected sources, including other voices on a shared track. Requests can finish after stopping; **Cancel pending requests** cannot recall audio the server has already received. The app does not install or start a loopback service. Use HTTPS for a remote service and consider its retention policy. Voice matching stays on this computer. The server does not receive stored examples, fingerprints, or profiles, but it can hear the same speech in its input.

During a run the **Keep** boxes say what you want running; changing a box alone does not start or stop anything. To add audio to a transcript, check **Save the audio**, approve the new scope, and choose **Start recording**. To add text to a recording, check **Write a live transcript**, approve, and choose **Start transcription**. To end just one, clear its box and press the Stop button labeled for that activity. Otherwise Stop ends everything running: with both active it says **Stop both**. **Cancel transcription start** cancels a waiting transcription without ending a running recording.

A line beginning “Provisional —” in the on-device preview is tentative. After about two seconds from a source, Whisper can offer a first reading if it is free. At about four seconds, it makes a final reading from the audio from that same source. The confirmed words replace the tentative ones; if no speech is confirmed, the line disappears. App audio and microphone audio are read separately. The label identifies the source, not the speaker.

Scroll up or select text to hold your place; **Jump to live** returns to the latest words. The preview keeps up to 256 recent confirmed lines or 16 KiB of confirmed text, plus the tentative lines. Starting again clears the preview, not the previous file.

On-device recognition can miss speech or hear words in background sound. Punctuation alone does not add a line; a single spoken word or number still counts. When you stop, Whisper reads the remaining audio. Tentative words are never saved simply because you stopped. Voice matches and isolated playback do not rewrite confirmed words.

While recognition runs, the `.partial.txt` file grows with confirmed text. **Open transcript** opens the available text, and **Open folder** opens its folder. After a successful stop, that folder contains the finished `.txt` and matching `.segments.jsonl`. Known gaps remain marked. If saving is interrupted or the destination is unavailable, see [Recover transcript text](#recover-transcript-text).

**Pause recording** and **Skip silence** affect the saved audio, not live transcription. A transcript can cover time when no audio was saved. Opus DTX uses less space for quiet periods without removing their duration when **Skip silence** is off.

If you run `transcribe.exe live` directly, supply the approved sources with repeated `--source` arguments and the transcript folder with `--output-dir`. Pass `--confirmed` only for that approved start. The ordered sources in the incoming audio stream must match. Use `--local` for on-device English recognition. Without library or People options, the worker saves text and its index without writing to a library or retaining voice examples.

Add `--archive-to "D:\Library\archive.db"` to save into an absolute path to an already initialized library. The worker never creates a missing database. Without an ID, a library failure need not stop transcription. Add `--archive-id UUID` to require that specific library before transcription starts. The app supplies its library ID automatically. Add `--remember-people` only for an approved People session; it requires both `--confirmed` and `--archive-to`. For fixtures, first initialize a separate disposable library.

### Load a transcription config

For server settings shared across builds, open **Settings**, choose **Show server settings**, enter the fields or choose **Import server settings…**, then choose **Apply**. The app reads `%LOCALAPPDATA%\AudioCaptureRust\transcription.json` first. Only if it is absent does the app look beside `audio-capture.exe` for a legacy `transcription.json`; it does not silently copy that file or fall back past a malformed shared config. Check the actual transcript destination in the scope. Merely loading a config does not send audio.

The example in `config/transcription.example.json` uses OpenAI's `whisper-1` model. Copy the example before you edit it. Set `endpoint` and `model` for your service. Use these keys in a version 1 file.

| Key | Value |
| --- | --- |
| `version` | Use `1`. |
| `endpoint` | API base URL including its path prefix, for example `https://api.openai.com/v1`. |
| `model` | Model name understood by the service. |
| `api_key_env` | Name of the environment variable that contains the key. Leave it empty if the service needs no key. |
| `transcript_output_folder` | An explicit folder sets the destination for server transcription. If blank, live transcription uses the transcript folder in Settings or the per-user default, a configured batch in the app uses its recording output folder, and standalone guided batch uses `transcripts` beside the first input. |
| `request_segment_timestamps` | Set to `true` when your service supports timed segments. |
| `speech_gating`, `speaker_labels` | Keep both at `false`. These optional settings are in evaluation; neither controls speech detection in on-device live transcription. |
| `speaker_adapter_config` | Optional path to a local adapter config. Leave it empty when you have no adapter. |

Relative folder and adapter paths resolve from the directory that contains the JSON file. Store API keys in environment variables and put only their names in the config.

Run this check from the extracted folder to validate the example without opening the window or contacting the endpoint.

```powershell
$check = Start-Process -FilePath .\audio-capture.exe -Wait -PassThru -ArgumentList @(
    '--check-transcription-config', '.\config\transcription.example.json'
)
$check.ExitCode
```

Exit code `0` means the file passed validation. Omit the path to check `transcription.json` beside the executable.

### Recover transcript text

If the worker closes or the final save fails, open the partial text path shown in the status, if available. To publish text from the per-user recovery cache, run the commands below in the app folder. Replace `ID` with the ID from the list and choose a writable destination.

```powershell
.\transcribe.exe recover-live list
.\transcribe.exe recover-live publish ID --output-dir '.\recovered'
```

Recovery publishes the saved text, its segment index, and known gaps. It cannot restore words that were never saved. To remove a recovery entry, run `.\transcribe.exe recover-live discard ID --confirm`.

### Optional research: compare Cue with local Whisper

Cue detects speech; it does not write words or name speakers. Local Whisper does not wait for Cue to detect speech. To compare their responses to the same audio, use the source tree's `rust` folder and a Windows Python environment with `alkove==0.6.0` and NumPy. Supply the [pinned Cue model](https://huggingface.co/alkove-ai/alkove-cue-1/tree/0b404bbf29f3480ad7539de8bcbf36ea4b89a5b5) and two workers, each with the matching [Whisper pack](https://huggingface.co/openai/whisper-base.en/tree/911407f4214e0e1d82085af863093ec0b66f9cd6). This command does not fetch, upload, or install anything:

```powershell
py .\tools\evaluate_cue.py --cue-dir C:\eval\cue --old-worker C:\eval\stock\transcribe.exe --new-worker C:\eval\candidate\transcribe.exe --vad-gain-db 6 | Set-Content -Encoding utf8 .\cue-comparison.json
```

The script synthesizes speech in a temporary folder without capture or playback. To reuse the same audio, pass `--speech-dir C:\eval\fixtures` with six 48 kHz mono PCM16 WAVs, at most four seconds each: `phrase-a.wav` (“The blue train leaves at noon.”), `phrase-b.wav` (“The red boat crosses the lake.”), `yes.wav`, `no.wav`, `genuine-thank-you.wav` (“Thank you.”), and `genuine-thanks.wav` (“Thanks for watching!”).

`summary_by_source` counts noise samples that produced false text, recognized and missed words, and false or missed speech detections. `cases` gives the reference, confirmed text, and detected speech times. `--vad-gain-db` also tries the specified gain for Cue; omit it to use Cue's default input level only. Both workers receive identical, unchanged samples on both source labels. These are paired comparisons, not independent recordings or measurements of real-call accuracy.

## Transcribe completed files

### Transcribe an MP4 offline

1. In **Transcribe**, choose **Saved file**, then **Choose file…**. Pick one finished WAV, MP3, FLAC, Ogg Opus, M4A, or MP4. For a video, the app uses the first audio track.
2. If the English model is missing or needs repair, follow the model line. It offers **Install Whisper (no download)** if it finds a verified copy, otherwise it shows the download size. You can also select **Use model ZIP…** to import the official pack. Under **More options**, **Use model folder…** accepts an extracted model.
3. Check the save location. By default, the app creates a new folder beside the source file for `transcript.txt` and `transcript.json`. Choose **Change save folder…** to type or browse to a different existing folder. Clear the field to restore the default.
4. Choose **Transcribe**. Read the timed text under **Transcript**. **Status** shows where the files were saved.

**Cancel transcription** stops at a processing checkpoint. You can browse **Recordings** while it runs. Return to **Transcribe**, then **Saved file** if needed, for the result. No server, API key, Python, FFmpeg, or playback is required.

The local worker does not upload audio for recognition. Files stay subject to the sharing and sync settings of their folders. The worker reads 16 kHz mono audio in portions of up to 30 seconds and can carry unfinished audio into the next portion. Times start at the first decoded sample, which may not match the video player's clock if the audio track is delayed.

### Control a local MP4 job

Set up the English model in **Settings** or **Transcribe** first. Create a grant for each agent from a trusted operator session. Give the grant access only to the input and output locations the agent needs. This example uses an existing file and output directory.

```json
{
  "input_roots": ["C:\\Media\\Meeting.mp4"],
  "output_roots": ["C:\\Transcripts"],
  "operations": ["batch.transcribe", "batch.status", "transcript.fetch"],
  "profiles": ["local-whisper"],
  "allow_headless_approval": true
}
```

Save the policy as `agent-policy.json`. Use the actual spelling of the selected paths. Run the commands in PowerShell 7 from the extracted app folder. Provision the grant in an operator shell without an existing `AUDIO_CAPTURE_GRANT_REF`.

```powershell
$grant = .\transcribe.exe control grants provision --json --policy .\agent-policy.json | ConvertFrom-Json
if (!$grant.ok) { throw $grant.error.message }
$env:AUDIO_CAPTURE_GRANT_REF = $grant.grant_ref
$request = @{
    schema_version = 1
    operation = 'transcribe'
    files = @('C:\Media\Meeting.mp4')
    profile_id = 'local-whisper'
    output_dir = 'C:\Transcripts'
}
$plan = $request | ConvertTo-Json -Compress | .\transcribe.exe control batch preview --json --input - | ConvertFrom-Json
if (!$plan.ok) { throw $plan.error.message }
$plan.scope
```

Review the scope. Run the next commands to approve and check the job. Reuse the same key when retrying a commit.

```powershell
$approval = @{schema_version=1; plan_id=$plan.plan_id; approved=$true; idempotency_key=[guid]::NewGuid().ToString()}
$job = $approval | ConvertTo-Json -Compress | .\transcribe.exe control batch commit --json --input - | ConvertFrom-Json
if (!$job.ok) { throw $job.error.message }
$query = @{schema_version=1; batch_id=$job.batch_id} | ConvertTo-Json -Compress
$query | .\transcribe.exe control batch status --json --input -
```

After completion, `$query | .\transcribe.exe control transcript fetch --json --input -` reads timed text. For cancellation, include `batch.cancel` when creating the grant, then use `$query | .\transcribe.exe control batch cancel --json --input -`. To revoke a grant, use a trusted operator shell with no `AUDIO_CAPTURE_GRANT_REF` set and run `.\transcribe.exe control grants revoke --json --grant GRANT`. Replace `GRANT` with the issued reference and keep it private.

`audio-capture.exe control` accepts the same arguments without opening a console. For an MCP client, use `audio-capture.exe mcp` with redirected input and output. Supply your own executable path and grant reference:

```json
{
  "mcpServers": {
    "audio-capture": {
      "command": "C:\\Apps\\AudioCapture\\audio-capture.exe",
      "args": ["mcp"],
      "env": {"AUDIO_CAPTURE_GRANT_REF": "REPLACE_WITH_GRANT"}
    }
  }
}
```

Use `tools/list` for available operations. Call `audio_capture_batch` with `action` set to `preview`, `commit`, or `status`. Use `audio_capture_transcript` with `action` set to `fetch` to read timed text.

### Use an endpoint for completed files

The endpoint workflow uses the server details saved in **Settings** or entered in **Transcript options**. The service must accept multipart requests at `<base-url>/audio/transcriptions`.

1. In **Transcribe**, choose **Saved file**, **More options**, then **Choose files for server…**. Select the audio or video files. You can also select a finalized `Recording-<id>.timeline.jsonl`; choose either its separate tracks or its mix to avoid duplicate speech.
2. Read each question, type the answer in **Endpoint reply**, and choose **Send reply**. If no server is configured, enter its address and model. Choose a shared timeline only for synchronized tracks. Choose whether to split oversized audio and create an HTML review.
3. Check the listed inputs, destination, model, and output folder. At the final send prompt, enter `y` and choose **Send reply** only if you want those files sent. This does not require the English model.
4. Read the results. **Close session** closes the endpoint panel. Live transcription takes priority when it shares the service with a batch. A loopback address uses a service running on your computer.

You can also start the guided console from PowerShell. It reads `transcription.json` beside `transcribe.exe`. An empty output folder in this standalone mode uses `transcripts` beside the first input.

```powershell
.\transcribe.exe --guided -- '.\Discord.opus' '.\Microphone.opus'
```

Under **More options**, select **Server queue…** to manage these batches. These PowerShell commands also work. Use the ID from the list.

```powershell
.\transcribe.exe batch-queue list
.\transcribe.exe batch-queue status ID
.\transcribe.exe batch-queue pause ID
.\transcribe.exe batch-queue resume ID
.\transcribe.exe batch-queue cancel ID
```

Resume returns eligible work to the queue. An unknown result might have completed at the endpoint. Check the service before you run `batch-queue resume ID --retry-unknown`.

### Transcribe a video

For local recognition, follow [Transcribe an MP4 offline](#transcribe-an-mp4-offline). For an endpoint, use the endpoint file picker. You can include audio files in the same endpoint batch.

You can also use the guided command with your saved transcription settings.

```powershell
.\transcribe.exe --guided -- '.\meeting.mp4'
```

The worker extracts the first embedded audio track locally. It sends only 16 kHz mono WAV audio to your endpoint. A long track is split automatically at the upload limit. The original video stays on disk.

The picker accepts MP4, M4V, MOV, MKV, WebM, MPEG, MPG, AVI, and WMV. Decoding depends on the codecs installed in Windows. A video with no readable audio produces a file error. Import uses Windows Media Foundation and needs no FFmpeg installation.

Transcript timestamps start at the first decoded audio sample. For edited videos or delayed audio tracks, timestamps can differ from the video player's clock.
HTML review plays the original file through your browser. Playback depends on its codec support and choice of audio track.

### Set a bearer token for the session

If you need a token, open PowerShell in the extracted folder. Enter the token in the masked prompt. Start the recorder from that shell so its companion inherits the variable.

```powershell
$secret = Read-Host 'Transcription API key' -AsSecureString
$env:TRANSCRIPTION_API_KEY = [Net.NetworkCredential]::new('', $secret).Password
.\audio-capture.exe
```

Enter `TRANSCRIPTION_API_KEY` as the variable name in **Settings** or when the endpoint workflow asks. Run scripts that use this variable from the same shell. The worker reads its value from the environment.

## Script transcription in PowerShell

Run these examples from the extracted folder. Replace the URL, model, and input paths with your service and recordings. The examples use a loopback service that accepts Opus. Use HTTPS for a hosted service.

```powershell
.\transcribe.exe --base-url 'http://127.0.0.1:8000/v1' --model 'local-asr' --output-dir '.\transcripts' -- '.\Discord.opus'
```

Append paths after `--` to queue multiple files. This example requests timed segments and creates a review with one timeline for the two tracks.

```powershell
.\transcribe.exe --base-url 'http://127.0.0.1:8000/v1' --model 'local-asr' --output-dir '.\transcripts' --same-session --timestamps --review '.\conversation.html' -- '.\Discord.opus' '.\Microphone.opus'
```

| Option | Effect |
| --- | --- |
| `--base-url URL` | Sets the API base URL, including any prefix such as `/v1`. Required. |
| `--model MODEL` | Selects the service's model or deployment name. Required. |
| `--output-dir DIR` | Sets the directory for text, available JSON, and job state. Required. |
| `--api-key-env NAME` | Reads the bearer token from a named environment variable. |
| `--language CODE` | Requests a language code supported by the service. |
| `--max-file-mib N` | Sets the per-file limit in MiB. The default is 25. Valid values are 1 to 1024. |
| `--timestamps` | Requests `verbose_json`. The service must support this response format for timed segments. |
| `--provider-profile openai-diarized-v1` | Requests speaker-labeled segments from an endpoint and model that support this profile. Use it without `--timestamps`. |
| `--review PATH` | Creates an HTML review at a new file path. |
| `--same-session` | Groups the selected sources on one shared recording timeline. |
| `--chunk-long` | Uses FFmpeg to split audio that exceeds the configured limit. |
| `--retry-unknown` | Resends requests that may already have completed remotely. Check the service first. |
| `--allow-duplicate-sources` | Permits recognized combined and separate outputs from the same session in one batch. |
| `--allow-http` | Permits cleartext HTTP to a remote host. Loopback HTTP needs no flag. |
| `--help` | Shows the worker's command-line options. |

The service must accept the selected audio format. The worker accepts UTF-8 plain text or JSON with a string `text` field. Scripted mode starts eligible work when you run the command.

### File limits and FFmpeg

Use the service's actual upload limit. Guided mode uses the default 25 MiB limit. Set `--max-file-mib` in scripted mode when the service requires a different limit.

For oversized audio files, put `ffmpeg.exe` on PATH and enable the guided split option or `--chunk-long`. Video imports use the native splitter automatically. The worker sends one bounded 16 kHz mono WAV part at a time.

Put `ffprobe.exe` on PATH to validate full-file segment times for HTML review. The text remains available when the service returns no usable timing or ffprobe cannot check the duration. Restart Audio Capture after an environment change so the recorder and its companion see the updated PATH.

### Review and resume

Open the generated HTML in your browser. Search the text, play or loop timed segments from their source files, and export corrections as text or JSON. Keep the original recordings at their current paths for playback. The review runs locally.

Use a shared timeline only for synchronized tracks from one recording. For unrelated recordings, leave the guided choice at no or omit `--same-session`. Each file then has its own timeline. When you record in **Both** mode, choose either the mixed file or its separate tracks to avoid duplicate speech.

To resume a batch, use the same output directory, source paths, audio, endpoint, model, and request options. Keep `.audio-capture-jobs` with the results. Choose a fresh HTML path when you request another review. Matching completed jobs reuse local results even when the endpoint is offline. An uncached job can contact the endpoint.

For a fully cached run, leave the key prompt blank or omit `--api-key-env`. If you specify a key variable, it must be set even if all jobs are cached.

A job with an unknown result may have completed on the server. Check the service before you use `--retry-unknown`. Keep the same output directory to retain completed work.

## Remember people for one live session

For text without saved voices, leave **Remember people** off. If recording is also off, that live session keeps no audio examples or fingerprints. If you approve **Remember people**, short raw voice examples and reusable voice fingerprints stay in the selected library until you remove them, even if you never save the full recording. A database on a share or in a synced folder can store or copy these data elsewhere. Turning People off does not delete existing examples. Browsing and importing text alone do not retain voices. If People is enabled in **Settings**, [earlier recordings](#earlier-recordings-and-transcripts) can also supply examples.

For confirmed speech, Cue helps select an excerpt of about 1–3 seconds from one source; Timbre makes a numerical fingerprint of its voice. A new candidate starts without a name. The goal is three independent examples, not a limit: distinct matches can be kept in this and later approved sessions. A strong match can provisionally link a candidate to a passage from the same source and time. A source label such as “Microphone” is not a person's name. Live matching does not assign real names or merge people automatically.

If several voices overlap, a sample is too short or noisy, or no single person or turn is supported, the speaker should stay uncertain or unassigned. A text turn can have no saved example. Detection is not guaranteed on real calls: overlapping speakers can sound like a single speaker, different people can sound similar, and the same speaker can sound different on another microphone. Keep the words even when the acoustics do not support an identity.

With local Whisper, People can use speech timing even if you do not display timestamps. If timing becomes unreliable, matching pauses for that source until the next capture. A voice warning is not a reason to discard saved words.

Review an attachment before relying on it. In **People**, select a profile or an unassigned example to check its source, time, and status. “Candidate example (automatic)”, “Automatic match (provisional)”, and “Corrected by review” are different claims. Choose **Open linked passage** when available. **Previous** and **Next** move through up to 100 examples at a time. Browsing or selecting examples does not load or play their audio.

- **Listen raw** plays the stored excerpt. Use it to check who spoke; a shared track may contain other voices.
- **Listen isolated** uses local Focus to emphasize a voice for that playback only. It can suppress the wrong sound or leave other voices audible. Compare it with the raw excerpt and transcript. It does not prove identity, replace the original, change the transcript, or filter the audio sent to Whisper or a server.
- Use **Assign / reassign** to correct an attachment, or **Unassign** to leave the example without a person. **Details and history** shows association and naming changes. A correction affects future matching but does not rewrite confirmed words.
- If two profiles were merged by mistake, choose **Profiles and suggestions**, select the profile that was kept, choose **Undo latest merge…**, and review the confirmation. This is different from reassigning one example.
- To remove a stored example, select **Forget example…** and confirm. This removes the retrievable clip, fingerprint, and automatic association with the passage from this library. It does not erase the transcript, separately recorded media, backups, or copies already shared. **Unassign** alone does not remove the stored example.

## Review speakers and export memory

This completed-file workflow uses saved audio and its transcript. It labels speakers within the session. Inferred names cite words in the transcript, not the sound of a voice. A review can confirm a person or correct the text.

For finalized live text, run `.\transcribe.exe refine-live --index .\call.segments.jsonl --session .\session.json`, then open the resulting session with `review-session`. To refine from saved audio, use the same session and add `--timeline`, `--audio`, and `--adapter-config`. Run `refine-live --help` for the full syntax.

The optional `speaker_labels` and `speech_gating` settings are evaluation features. Use the completed-file workflow for speaker review with a local adapter.

For Discord and microphone recordings, choose **Separate files** when possible so a local speaker review can analyze them separately.

1. Run `.\transcribe.exe prepare-session --session .\session.json` to choose inputs and create a session manifest.
2. Run `.\transcribe.exe attribute --session .\session.json` to process those inputs.
3. Run `.\transcribe.exe review-session --session .\session.json` to check speakers, text, and evidence.

Repeat `--session` in the attribution command to process more sessions. Use `--json` with `review-session` to get the latest revision. Use `--apply .\edits.json` to submit a correction file.

If the recognition service labels speakers, the app can use those labels. Otherwise an optional local adapter can identify when people spoke. Untimed text is kept and uncertain speakers are left for review. The ZIP includes `tools/diarize_local.py`; install its Python runtime, models, and FFmpeg separately. Use an adapter only in a manifest you trust.

Optional speaker naming uses English introductions and supported question-and-answer exchanges. Separate tracks or provider-labeled passages can support an inferred name. With a single mixed track grouped only by the local adapter, names stay suggestions until you review the assignments or confirm an identity.

Create `scope.json` with the manifest path and revision you approve. This example selects all turns in revision 2 of one session.

```json
{"schema_major":1,"sessions":[{"manifest":"session.json","revision":2}],"include_provisional_names":false}
```

Run `.\transcribe.exe export-memory --scope .\scope.json --output .\memory` to preview it. Add `--approve` to write a JSONL batch to the selected folder. The export contains approved text and speaker data, not audio or credentials. The destination folder can still be shared or synced.

Copy the batch manifest path from the export receipt. Run `.\transcribe.exe import-memory --batch PATH --output .\agent-memory` to apply it locally.

## Troubleshooting

- Discord or your microphone is quiet: check the selected process and input device. After a restart or device change, open **Choose apps…** and choose **Refresh**. Check Windows microphone access and **Source levels** when recording.
- A source drops out: check **Recording status** or **Transcription status**. Other healthy sources can continue. Opus flushes audio about once per second, so the beginning of an interrupted recording may still play.
- Live transcription is waiting: a batch request may still be using the service. Check **Transcription status** before relying on transcript coverage, or choose **Cancel transcription start** to cancel the wait.
- The live transcript could not save: use the displayed partial text path or [publish from the recovery cache](#recover-transcript-text) to a folder you can write to.
- The transcription worker fails to start: check that `transcribe.exe` is beside `audio-capture.exe`.
- The English model is missing or needs repair: under **Speech and voice models** in **Settings**, choose **Check again**. In **Saved file**, **More options** also offers **Check model again**. For a ZIP import, use the official English model ZIP, not the app ZIP or a CTranslate2 model.
- People is not ready: check Cue, Timbre, and Focus under **Speech and voice models**. Install or import them, or clear **Remember people** and approve text without voice recognition. With valid models, a passage can still lack a clean example. Missing evidence is not proof of silence.
- An older recording is missing: check **Recordings folder** in **Settings**. If you need to see skipped items, run [`library-catchup --json`](#earlier-recordings-and-transcripts).
- The local video has no readable audio: check that it has a first audio track Windows can decode. Windows N editions may need the Media Feature Pack.
- The worker cannot connect: check that the transcription service is running and that the preview shows the correct host, port, and base URL.
- The endpoint rejects a request: check the URL prefix, model name, token variable, media format, and upload limit. Use `--language` only with a code the service accepts.
- A timed segment is missing: check that the endpoint supports `verbose_json` with segments and that ffprobe is on PATH for a full-file review.
- The review cannot play audio: check that your browser supports the format and that the original audio remains at its recorded path.

## Terms and credit

This project is provided as-is for educational and personal use.

The Rust app follows the [original AudioCapture project](https://github.com/masonasons/AudioCapture). It uses the Windows audio and media APIs, libopus, Ogg, and FLAC.
