//! Native-side lifetime of an explicitly approved transcription worker.
use std::io::{BufRead, BufReader, Read};
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::os::windows::process::CommandExt;
use std::path::PathBuf;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Instant;

use crate::native_controller::live_reading::PreviewHistory;
use audio_capture::transcription_config::validate_connection;
use serde::Deserialize;
use windows_sys::Win32::Foundation::{ERROR_ALREADY_EXISTS, GetLastError};
use windows_sys::Win32::System::Threading::{CREATE_NO_WINDOW, CreateEventW, SetEvent};

const MAX_LINE: usize = 64 * 1024;
#[cfg(test)]
use crate::native_controller::live_reading::MAX_PREVIEW;

/// A path selects the location; the UUID selects the actual approved database
/// even if that location is redirected before the worker opens it.
#[derive(PartialEq, Eq)]
pub(crate) struct ArchiveTarget {
    pub path: PathBuf,
    pub id: String,
}

/// What an approved start keeps, as its scope states it.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct Keep {
    pub text: bool,
    pub audio: Audio,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Audio {
    /// Nothing is saved.
    Off,
    /// This start begins a recording.
    Save,
    /// This start plays the sources to the monitor output without saving them.
    Monitor,
    /// A recording is already running.
    Recording,
}

#[derive(Clone, PartialEq, Eq)]
pub(crate) struct Options {
    pub use_server: bool,
    pub endpoint: String,
    pub model: String,
    pub key_env: String,
    pub folder: PathBuf,
    pub sources: Vec<String>,
    pub gate: bool,
    pub timestamps: bool,
    pub speaker_config: Option<PathBuf>,
    pub speaker_labels: bool,
    pub archive_to: Option<Arc<ArchiveTarget>>,
    pub remember_people: bool,
}

impl Options {
    pub(crate) fn on_device(&self) -> bool {
        !self.use_server
    }

    pub(crate) fn destination(&self) -> &str {
        if self.on_device() {
            "English on this computer"
        } else {
            &self.endpoint
        }
    }

    pub(crate) fn validate(&self) -> Result<(), String> {
        if self.sources.is_empty() {
            return Err("Select a program, microphone, or system audio first.".into());
        }
        if self.folder.as_os_str().is_empty() {
            return Err("Select an output folder for the transcript.".into());
        }
        if self.sources.len() > 16
            || self.sources.iter().enumerate().any(|(index, source)| {
                source.is_empty()
                    || source.len() > 256
                    || source.chars().any(char::is_control)
                    || self.sources[..index].contains(source)
            })
        {
            return Err(
                "Live transcription needs up to 16 distinct source names of 256 bytes or less."
                    .into(),
            );
        }
        if self
            .archive_to
            .as_ref()
            .is_some_and(|target| !target.path.is_absolute())
        {
            return Err("The active library path must be absolute.".into());
        }
        if self.remember_people && self.archive_to.is_none() {
            return Err("Choose a library before remembering people.".into());
        }
        if self.on_device() {
            return Ok(());
        }
        validate_connection(&self.endpoint, &self.model, &self.key_env)?;
        if !self.key_env.is_empty()
            && std::env::var_os(&self.key_env).is_none_or(|value| value.is_empty())
        {
            return Err("The API key variable is missing or empty. Check the variable name in Transcription settings.".into());
        }
        Ok(())
    }

    pub(crate) fn disclosure(
        &self,
        scope: &str,
        recordings: &std::path::Path,
        keep: Keep,
        expanded: bool,
    ) -> String {
        use audio_capture::transcription_endpoint::canonical_key;
        use audio_capture::transcription_endpoint::{endpoint, is_loopback};
        use std::fmt::Write;

        let mut text = format!("Sources: {scope}");
        let server = (keep.text && self.use_server)
            .then(|| endpoint(&self.endpoint, false).ok())
            .flatten();
        if !keep.text {
            text.push_str("\r\nNo transcript is written.");
        } else if self.on_device() {
            text.push_str("\r\nEnglish on this computer. No audio is uploaded for transcription.");
        } else if let Some(server) = &server {
            let _ = write!(
                text,
                "\r\nSend audio from these sources to: {}\r\nPending requests can finish after Stop.",
                canonical_key(server)
            );
        } else {
            text.push_str("\r\nServer selected. Set a valid endpoint in Transcript options.");
        }
        if self.remember_people {
            if let Some(target) = &self.archive_to {
                let _ = write!(
                    text,
                    "\r\nPeople: voices are processed on this computer to match speakers across sessions. Short voice samples (1–3 seconds) and fingerprints are saved in {} until forgotten, even without a full recording.",
                    target.path.display()
                );
            }
        } else if keep.text {
            text.push_str("\r\nPeople off: no voice samples or fingerprints are kept.");
        }
        if keep.text {
            let _ = write!(text, "\r\nTranscript folder: {}", self.folder.display());
        }
        if !self.remember_people
            && let Some(target) = &self.archive_to
        {
            let _ = write!(text, "\r\nActive library: {}", target.path.display());
        }
        if expanded && let Some(target) = &self.archive_to {
            let _ = write!(text, "\r\nLibrary ID: {}", target.id);
        }
        match keep.audio {
            Audio::Off => text.push_str("\r\nThe audio is not saved."),
            Audio::Monitor => text.push_str(
                "\r\nMonitor only: the audio is played to the monitor output and not saved.",
            ),
            Audio::Save => {
                let _ = write!(text, "\r\nThe audio is saved to: {}", recordings.display());
            }
            Audio::Recording => {
                let _ = write!(
                    text,
                    "\r\nThe audio is being saved to: {}",
                    recordings.display()
                );
            }
        }
        if expanded && self.use_server && server.is_some() {
            let valid = validate_connection(&self.endpoint, &self.model, &self.key_env).is_ok();
            let _ = write!(
                text,
                "\r\nModel: {}\r\nAPI key variable: {}\r\nSpeech gating: {}\r\nSegment timestamps: {}\r\nLocal speaker labels: {}",
                if valid {
                    self.model.as_str()
                } else {
                    "Check Transcript options"
                },
                if !valid || self.key_env.is_empty() {
                    "None"
                } else {
                    self.key_env.as_str()
                },
                if self.gate { "On" } else { "Off" },
                if self.timestamps { "On" } else { "Off" },
                if self.speaker_labels { "On" } else { "Off" },
            );
            if server.is_some_and(|ep| is_loopback(&ep.host)) {
                text.push_str("\r\nStart the local speech server with the selected model. Starting here does not start it.");
            }
        }
        if self.sources.iter().any(|s| s == "System audio")
            && self
                .sources
                .iter()
                .any(|s| !matches!(s.as_str(), "System audio" | "Microphone"))
        {
            text.push_str(
                "\r\nSystem audio and a selected program can capture the same audio twice.",
            );
        }
        text
    }
}

#[derive(Default, Clone)]
pub(crate) struct Status {
    pub ready: bool,
    pub state: String,
    pub message: String,
    pub archive_warning: Option<String>,
    pub path: Option<PathBuf>,
    pub preview: PreviewHistory,
}

#[derive(Deserialize)]
struct Update {
    state: String,
    #[serde(default)]
    message: String,
    path: Option<PathBuf>,
    archive_warning: Option<String>,
    preview: Option<String>,
    hypothesis: Option<Hypothesis>,
    resolved_hypothesis: Option<HypothesisKey>,
}

#[derive(Deserialize)]
struct HypothesisKey {
    source: u16,
    first: u64,
}

#[derive(Deserialize)]
struct Hypothesis {
    source: u16,
    first: u64,
    text: String,
}

fn update(status: &mut Status, sources: &[String], line: &[u8]) {
    let Ok(value) = serde_json::from_slice::<Update>(line) else {
        return;
    };
    let publication = matches!(value.state.as_str(), "complete" | "incomplete");
    if matches!(
        status.state.as_str(),
        "complete" | "incomplete" | "cancelled"
    ) || status.state == "error" && !publication
    {
        return;
    }
    // A terminal publication must supply its own final TXT. Keep the last draft
    // for recovery, never as evidence that the worker published a complete pair.
    if publication
        && value.path.as_deref().is_none_or(|path| {
            !path.is_absolute()
                || !path
                    .extension()
                    .is_some_and(|ext| ext.eq_ignore_ascii_case("txt"))
                || path
                    .file_stem()
                    .and_then(|stem| std::path::Path::new(stem).extension())
                    .is_some_and(|ext| ext.eq_ignore_ascii_case("partial"))
        })
    {
        status.state = "error".into();
        status.message = "The worker did not report a published transcript file.".into();
        status.preview.clear_hypotheses();
        return;
    }
    let terminal = publication || matches!(value.state.as_str(), "cancelled" | "error");
    if value.state == "ready" {
        status.ready = true;
    }
    status.state = value.state;
    status.message = value.message.chars().take(1200).collect();
    // Never shorten this: it can end with a recovery command whose last argument pins the
    // published index. The whole status line is already bounded by MAX_LINE.
    if let Some(warning) = value.archive_warning {
        status.archive_warning = Some(warning);
    }
    if let Some(path) = value.path {
        status.path = Some(path);
    }
    let new_commit = value.resolved_hypothesis.is_none_or(|key| {
        status
            .preview
            .resolve_hypothesis(sources.len(), key.source, key.first)
    });
    if let Some(preview) = value.preview
        && new_commit
    {
        status.preview.push(&preview);
    }
    if terminal {
        status.preview.clear_hypotheses();
    } else if status.state != "saving"
        && let Some(hypothesis) = value.hypothesis
    {
        status.preview.set_hypothesis(
            sources,
            hypothesis.source,
            hypothesis.first,
            &hypothesis.text,
        );
    }
}

// Drain both pipes off the UI thread. A malformed worker line cannot grow memory indefinitely.
fn read_lines(reader: impl Read, mut handle: impl FnMut(&[u8])) {
    let mut reader = BufReader::new(reader);
    let mut line = Vec::new();
    let mut oversized = false;
    while let Ok(buf) = reader.fill_buf() {
        if buf.is_empty() {
            break;
        }
        let end = buf.iter().position(|b| *b == b'\n');
        let count = end.unwrap_or(buf.len());
        if line.len().saturating_add(count) > MAX_LINE {
            oversized = true;
        }
        if !oversized {
            line.extend_from_slice(&buf[..count]);
        }
        reader.consume(count + usize::from(end.is_some()));
        if end.is_some() {
            if !oversized {
                handle(&line);
            }
            oversized = false;
            line.clear();
        }
    }
    if !oversized && !line.is_empty() {
        handle(&line);
    }
}

pub(crate) struct Worker {
    child: Child,
    cancel_event: OwnedHandle,
    stdin: Option<ChildStdin>,
    status: Arc<Mutex<Status>>,
    stderr: Arc<Mutex<String>>,
    readers: [JoinHandle<()>; 2],
    pub options: Options,
    pub interval: String,
    pub started: Option<Instant>,
}

impl Worker {
    pub(crate) fn spawn(options: Options) -> Result<Self, String> {
        options.validate()?;
        let worker = std::env::current_exe()
            .map_err(|e| e.to_string())?
            .with_file_name("transcribe.exe");
        let interval = audio_capture::live_wire::new_interval_id();
        let event_name: Vec<u16> = format!(r"Local\AudioCapture.Live.Cancel.{interval}")
            .encode_utf16()
            .chain(Some(0))
            .collect();
        // The kernel owns the event until both processes close their handles.
        let handle = unsafe { CreateEventW(std::ptr::null(), 1, 0, event_name.as_ptr()) };
        if handle.is_null() {
            return Err(format!(
                "Cannot create a transcription cancel event: {}",
                std::io::Error::last_os_error()
            ));
        }
        let exists = unsafe { GetLastError() } == ERROR_ALREADY_EXISTS;
        let cancel_event = unsafe { OwnedHandle::from_raw_handle(handle) };
        if exists {
            return Err("A transcription interval with this ID already exists.".into());
        }
        let mut cmd = Command::new(worker);
        cmd.env("AUDIOCAPTURE_GUI_PID", std::process::id().to_string());
        cmd.args(["live", "--confirmed"]);
        if options.on_device() {
            cmd.arg("--local");
        } else {
            cmd.args(["--base-url", &options.endpoint, "--model", &options.model]);
            if !options.key_env.is_empty() {
                cmd.args(["--api-key-env", &options.key_env]);
            }
        }
        cmd.arg("--output-dir").arg(&options.folder);
        if let Some(target) = &options.archive_to {
            cmd.arg("--archive-to")
                .arg(&target.path)
                .arg("--archive-id")
                .arg(&target.id);
        }
        if options.remember_people {
            cmd.arg("--remember-people");
        }
        cmd.args(["--cancel-event-id", &interval]);
        for source in &options.sources {
            cmd.arg("--source").arg(source);
        }
        if options.gate {
            cmd.arg("--speech-gate");
        }
        if options.timestamps {
            cmd.arg("--timestamps");
        }
        if let Some(path) = &options.speaker_config {
            cmd.arg("--speaker-config").arg(path);
        }
        let mut child = cmd
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .creation_flags(CREATE_NO_WINDOW)
            .spawn()
            .map_err(|e| format!("Cannot start the companion transcribe.exe: {e}"))?;
        let stdin = child.stdin.take();
        let stdout = child.stdout.take().expect("piped stdout");
        let errors = child.stderr.take().expect("piped stderr");
        let status = Arc::new(Mutex::new(Status::default()));
        let stderr = Arc::new(Mutex::new(String::new()));
        let output_status = Arc::clone(&status);
        let output_errors = Arc::clone(&stderr);
        let confirmed_sources = options.sources.clone();
        let status_reader = thread::Builder::new()
            .name("live-worker-status".into())
            .spawn(move || {
                read_lines(stdout, |line| {
                    update(&mut output_status.lock().unwrap(), &confirmed_sources, line)
                })
            })
            .map_err(|e| {
                let _ = child.kill();
                format!("Cannot read transcription status: {e}")
            })?;
        let error_reader = thread::Builder::new()
            .name("live-worker-errors".into())
            .spawn(move || {
                read_lines(errors, |line| {
                    *output_errors.lock().unwrap() =
                        String::from_utf8_lossy(line).chars().take(1200).collect()
                })
            })
            .map_err(|e| {
                let _ = child.kill();
                format!("Cannot read transcription errors: {e}")
            })?;
        Ok(Self {
            child,
            cancel_event,
            stdin,
            status,
            stderr,
            readers: [status_reader, error_reader],
            options,
            interval,
            started: None,
        })
    }

    pub(crate) fn tap(&mut self) -> Result<Box<dyn audio_capture::record::LiveTap>, String> {
        let stdin = self
            .stdin
            .take()
            .ok_or("The worker input was already attached.")?;
        audio_capture::live_wire::launch_relay(
            stdin,
            self.interval.clone(),
            self.options.sources.clone(),
        )
        .map_err(|e| e.to_string())
    }

    pub(crate) fn status(&self) -> Status {
        self.status.lock().unwrap().clone()
    }

    pub(crate) fn is_ready(&self) -> bool {
        self.status.lock().unwrap().ready
    }

    pub(crate) fn cancel_drain(&self) -> Result<(), String> {
        if unsafe { SetEvent(self.cancel_event.as_raw_handle()) } == 0 {
            return Err(std::io::Error::last_os_error().to_string());
        }
        Ok(())
    }

    pub(crate) fn cancel_wait(&mut self) {
        self.stdin.take();
        // No frames have been admitted. A worker blocked on a busy batch slot may not read EOF.
        let _ = self.child.kill();
    }

    pub(crate) fn result(&mut self) -> Option<Result<Status, String>> {
        let code = match self.child.try_wait() {
            Ok(Some(code)) => code,
            Ok(None) => return None,
            Err(error) => return Some(Err(error.to_string())),
        };
        if !self.readers.iter().all(JoinHandle::is_finished) {
            return None;
        }
        let status = self.status();
        if code.success()
            && matches!(
                status.state.as_str(),
                "complete" | "incomplete" | "cancelled"
            )
        {
            return Some(Ok(status));
        }
        let detail = self.stderr.lock().unwrap();
        let reason = if !detail.is_empty() {
            detail.clone()
        } else if status.state == "error" && !status.message.is_empty() {
            status.message
        } else if !code.success() {
            format!("The transcription worker exited with {code}.")
        } else {
            "The worker ended before it reported completion.".into()
        };
        Some(Err(reason))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    const TEXT: Keep = Keep {
        text: true,
        audio: Audio::Off,
    };
    fn example_options() -> Options {
        Options {
            use_server: true,
            endpoint: "http://127.0.0.1:9090/v1".into(),
            model: "fixture".into(),
            key_env: String::new(),
            folder: PathBuf::from("output"),
            sources: vec!["Program".into(), "Microphone".into()],
            gate: false,
            timestamps: false,
            speaker_config: None,
            speaker_labels: false,
            archive_to: None,
            remember_people: false,
        }
    }
    #[test]
    fn local_live_never_requires_a_server_or_promises_a_recording() {
        let mut options = example_options();
        options.endpoint.clear();
        assert!(
            options.validate().is_err(),
            "Partial server settings are not a local choice"
        );
        options.model.clear();
        assert!(
            options.validate().is_err(),
            "An empty server choice stays a server choice"
        );
        options.use_server = false;
        options.validate().unwrap();
        assert!(options.on_device());
        let consent = options.disclosure(
            "Only the selected application",
            std::path::Path::new("recordings"),
            TEXT,
            false,
        );
        assert!(
            consent.contains("Only the selected application")
                && consent.contains("No audio is uploaded")
        );
        assert!(consent.contains("output") && !consent.contains("Send audio"));
        assert!(consent.contains("The audio is not saved.") && !consent.contains("recordings"));
        options.sources.clear();
        assert!(options.validate().is_err());
    }

    #[test]
    fn scope_states_what_is_kept_for_each_choice() {
        let mut options = example_options();
        options.use_server = false;
        let recordings = std::path::Path::new("recordings");
        let scope = |keep| options.disclosure("Program", recordings, keep, false);
        let audio_only = scope(Keep {
            text: false,
            audio: Audio::Save,
        });
        assert!(audio_only.contains("No transcript is written."));
        assert!(audio_only.contains("The audio is saved to: recordings"));
        // A recording alone names neither a transcript folder nor a recognition route.
        assert!(!audio_only.contains("Transcript folder") && !audio_only.contains("English"));
        let both = scope(Keep {
            text: true,
            audio: Audio::Recording,
        });
        assert!(both.contains("Transcript folder: output"));
        assert!(both.contains("The audio is being saved to: recordings"));
        assert!(
            scope(Keep {
                text: false,
                audio: Audio::Monitor
            })
            .contains("not saved")
        );
    }

    #[test]
    fn field_setup_names_the_local_service_and_warns_only_for_overlapping_sources() {
        let mut options = example_options();
        assert!(
            options
                .disclosure(
                    "Program and mic",
                    std::path::Path::new("recordings"),
                    TEXT,
                    true
                )
                .contains("Start the local speech server")
        );
        options.sources.push("System audio".into());
        assert!(
            options
                .disclosure(
                    "Program, system and mic",
                    std::path::Path::new("recordings"),
                    TEXT,
                    true
                )
                .contains("capture the same audio twice")
        );
        options.sources.remove(0);
        options.endpoint = "https://speech.example.org/v1".into();
        let remote = options.disclosure(
            "System and mic",
            std::path::Path::new("recordings"),
            TEXT,
            true,
        );
        assert!(
            !remote.contains("same audio twice")
                && !remote.contains("Start the local speech server")
        );
    }
    #[test]
    fn consent_lists_only_selected_capabilities_and_supports_timestamps() {
        let mut options = example_options();
        options.validate().unwrap();
        let consent = options.disclosure(
            "Program (PID 123) and Microphone: Test",
            std::path::Path::new("recordings"),
            TEXT,
            true,
        );
        assert!(consent.contains("Program (PID 123) and Microphone: Test"));
        assert!(consent.contains("http://127.0.0.1:9090/v1/audio/transcriptions"));
        assert!(consent.contains("Segment timestamps: Off"));
        assert!(consent.contains("Speech gating: Off"));
        assert!(consent.contains("API key variable: None"));
        options.timestamps = true;
        assert!(
            options
                .disclosure("Program", std::path::Path::new("recordings"), TEXT, true)
                .contains("Segment timestamps: On")
        );
    }
    #[test]
    fn validation_rejects_embedded_credentials_and_invalid_scopes_before_consent() {
        let mut options = example_options();
        options.endpoint = "https://name:password@example.org".into();
        let error = options.validate().unwrap_err();
        assert!(!error.contains("password"));
        let mut options = example_options();
        options.key_env = "test-secret-token".into();
        assert!(!options.validate().unwrap_err().contains(&options.key_env));
        options.key_env.clear();
        options.sources.push("Program".into());
        assert!(options.validate().is_err());
    }
    #[test]
    fn status_preserves_cache_and_bounds_unicode_preview() {
        let mut status = Status::default();
        update(
            &mut status,
            &[],
            br#"{"state":"ready","path":"partial.txt"}"#,
        );
        let line = serde_json::json!({"state":"active", "preview":"中".repeat(10000)}).to_string();
        update(&mut status, &[], line.as_bytes());
        assert!(status.ready);
        assert_eq!(status.path, Some(PathBuf::from("partial.txt")));
        assert_eq!(status.preview.text().chars().count(), MAX_PREVIEW);
    }
    #[test]
    fn archive_recovery_command_survives_long_paths_whole() {
        let mut status = Status::default();
        let index = format!(r"C:\{}\Transcript-one.segments.jsonl", "d".repeat(1_015));
        let digest = "0123456789abcdef".repeat(4);
        let warning = format!(
            "Library import not confirmed. Retry the saved index in PowerShell:\r\ntranscribe archive-live '{index}' --existing-library 'C:\\L\\archive.db' --archive-id 95046dd6-740d-4bba-808c-858359909e46 --index-sha256 {digest}"
        );
        assert!(warning.chars().count() > 1_200);
        let line = serde_json::json!({"state":"complete","path":r"C:\Library\Transcript-one.txt","archive_warning":warning}).to_string();
        update(&mut status, &[], line.as_bytes());
        assert_eq!(status.state, "complete");
        assert_eq!(status.archive_warning.as_deref(), Some(warning.as_str()));
    }
    #[test]
    fn terminal_status_cannot_promote_a_previous_draft_to_saved() {
        let mut status = Status::default();
        let draft = r"C:\Library\Transcript-one.partial.txt";
        let saving = serde_json::json!({"state":"saving","path":draft}).to_string();
        update(&mut status, &[], saving.as_bytes());
        for terminal in [
            serde_json::json!({"state":"complete","message":"Transcript saved"}),
            serde_json::json!({"state":"complete","path":draft}),
        ] {
            update(&mut status, &[], terminal.to_string().as_bytes());
            assert_eq!(status.state, "error");
            assert_eq!(status.path.as_deref(), Some(std::path::Path::new(draft)));
        }
        let final_text = r"C:\Library\Transcript-one.txt";
        let incomplete = serde_json::json!({"state":"incomplete","path":final_text}).to_string();
        update(&mut status, &[], incomplete.as_bytes());
        assert_eq!(status.state, "incomplete");
        assert_eq!(
            status.path.as_deref(),
            Some(std::path::Path::new(final_text))
        );
    }

    #[test]
    fn status_only_rows_do_not_duplicate_equal_spoken_phrases() {
        let mut status = Status::default();
        let phrase = br#"{"state":"active","preview":"again"}"#;
        update(&mut status, &[], phrase);
        update(
            &mut status,
            &[],
            br#"{"state":"active","message":"listening"}"#,
        );
        update(&mut status, &[], phrase);
        update(&mut status, &[], br#"{"state":"complete"}"#);
        assert_eq!(status.preview.text(), "again\nagain");
    }

    #[test]
    fn interleaved_hypotheses_use_confirmed_labels_and_commit_only_the_exact_source() {
        let sources = example_options().sources;
        let mut status = Status::default();
        for line in [
            r#"{"state":"active","hypothesis":{"source":1,"first":0,"text":"mic guess"}}"#,
            r#"{"state":"active","hypothesis":{"source":0,"first":0,"text":"program guess"}}"#,
            r#"{"state":"active","hypothesis":{"source":1,"first":0,"text":"mic revision","label":"Not confirmed"}}"#,
            r#"{"state":"active","hypothesis":{"source":2,"first":0,"text":"wrong source"}}"#,
        ] {
            update(&mut status, &sources, line.as_bytes());
        }
        assert_eq!(
            status.preview.provisional_text(),
            "Provisional — Program: program guess\nProvisional — Microphone: mic revision"
        );
        assert!(status.preview.text().is_empty());

        update(
            &mut status,
            &sources,
            br#"{"state":"active","resolved_hypothesis":{"source":0,"first":0}}"#,
        );
        assert_eq!(
            status.preview.provisional_text(),
            "Provisional — Microphone: mic revision"
        );
        assert!(status.preview.text().is_empty());

        let commit = br#"{"state":"active","resolved_hypothesis":{"source":1,"first":0},"preview":"Microphone: final recognition"}"#;
        update(&mut status, &sources, commit);
        update(&mut status, &sources, commit);
        update(
            &mut status,
            &sources,
            br#"{"state":"active","hypothesis":{"source":1,"first":0,"text":"too late"}}"#,
        );
        assert!(status.preview.provisional_text().is_empty());
        assert_eq!(status.preview.text(), "Microphone: final recognition");
    }

    #[test]
    fn a_late_guess_or_withdrawal_from_an_earlier_range_cannot_replace_the_current_one() {
        let sources = example_options().sources;
        let mut status = Status::default();
        for line in [
            r#"{"state":"active","hypothesis":{"source":1,"first":100,"text":"old mic"}}"#,
            r#"{"state":"active","hypothesis":{"source":1,"first":200,"text":"current mic"}}"#,
            r#"{"state":"active","hypothesis":{"source":1,"first":100,"text":""}}"#,
            r#"{"state":"active","resolved_hypothesis":{"source":1,"first":100},"preview":"Microphone: previous turn"}"#,
            r#"{"state":"active","hypothesis":{"source":1,"first":100,"text":"stale mic"}}"#,
        ] {
            update(&mut status, &sources, line.as_bytes());
        }
        assert_eq!(
            status.preview.provisional_text(),
            "Provisional — Microphone: current mic"
        );
        assert_eq!(status.preview.text(), "Microphone: previous turn");
        update(
            &mut status,
            &sources,
            br#"{"state":"active","hypothesis":{"source":1,"first":200,"text":""}}"#,
        );
        assert!(status.preview.provisional_text().is_empty());
    }

    #[test]
    fn terminal_events_discard_unfinished_hypotheses_and_ignore_late_previews() {
        let sources = example_options().sources;
        for ending in ["complete", "incomplete", "cancelled", "error"] {
            let mut status = Status::default();
            let provisional =
                br#"{"state":"active","hypothesis":{"source":0,"first":1,"text":"unfinished"}}"#;
            update(
                &mut status,
                &sources,
                br#"{"state":"active","preview":"confirmed"}"#,
            );
            update(&mut status, &sources, provisional);
            assert!(!status.preview.provisional_text().is_empty());
            let terminal =
                serde_json::json!({"state":ending,"path":r"C:\Library\Transcript-one.txt"})
                    .to_string();
            update(&mut status, &sources, terminal.as_bytes());
            update(&mut status, &sources, provisional);
            assert_eq!(status.state, ending);
            assert_eq!(status.preview.text(), "confirmed");
            assert!(status.preview.provisional_text().is_empty());
        }
    }

    #[test]
    fn oversized_status_does_not_hide_the_next_event() {
        let mut input = vec![b'x'; MAX_LINE + 1];
        input.extend_from_slice(b"\nlast\n");
        let mut seen = Vec::new();
        read_lines(&input[..], |line| seen.push(line.to_vec()));
        assert_eq!(seen, [b"last".to_vec()]);
    }
}
