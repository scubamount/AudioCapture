//! Run only the companion's local model commands, outside the Settings message pump.
use audio_capture::transcription_config::{GUI_CONFIG_ENV, GUI_PID_ENV};
use serde::Deserialize;
use std::{
    cell::RefCell,
    os::windows::{
        io::{AsRawHandle, FromRawHandle, OwnedHandle},
        process::CommandExt,
    },
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver, TryRecvError},
    },
};
use windows_sys::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
    SetInformationJobObject, TerminateJobObject,
};
use windows_sys::Win32::System::Threading::CREATE_NO_WINDOW;

struct ProcessGroup {
    handle: OwnedHandle,
    stopping: AtomicBool,
    launching: Mutex<()>,
}

struct Lifetime {
    closed: bool,
    group: Option<Arc<ProcessGroup>>,
}
static LIFETIME: Mutex<Lifetime> = Mutex::new(Lifetime {
    closed: false,
    group: None,
});

pub(super) fn begin_lifetime() {
    let mut lifetime = LIFETIME.lock().unwrap_or_else(|poison| poison.into_inner());
    if lifetime.closed {
        *lifetime = Lifetime {
            closed: false,
            group: None,
        };
    }
}

fn process_group() -> Result<Arc<ProcessGroup>, String> {
    let mut lifetime = LIFETIME.lock().unwrap_or_else(|poison| poison.into_inner());
    if lifetime.closed {
        return Err("Audio Capture is closing.".into());
    }
    if let Some(group) = &lifetime.group {
        return Ok(group.clone());
    }
    let raw = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
    if raw.is_null() {
        return Err(format!(
            "Cannot supervise the model worker: {}",
            std::io::Error::last_os_error()
        ));
    }
    let handle = unsafe { OwnedHandle::from_raw_handle(raw) };
    let mut limits: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { std::mem::zeroed() };
    limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
    if unsafe {
        SetInformationJobObject(
            raw,
            JobObjectExtendedLimitInformation,
            (&raw const limits).cast(),
            std::mem::size_of_val(&limits) as u32,
        )
    } == 0
    {
        return Err(format!(
            "Cannot set the model worker's lifetime: {}",
            std::io::Error::last_os_error()
        ));
    }
    let group = Arc::new(ProcessGroup {
        handle,
        stopping: AtomicBool::new(false),
        launching: Mutex::new(()),
    });
    lifetime.group = Some(group.clone());
    Ok(group)
}

fn stop_group() -> Option<Arc<ProcessGroup>> {
    let mut lifetime = LIFETIME.lock().unwrap_or_else(|poison| poison.into_inner());
    lifetime.closed = true;
    let group = lifetime.group.clone()?;
    if !group.stopping.swap(true, Ordering::AcqRel) {
        unsafe { TerminateJobObject(group.handle.as_raw_handle(), 1) };
    }
    Some(group)
}

pub(super) fn shutdown() {
    stop_group();
    JOBS.with_borrow_mut(|jobs| *jobs = Jobs::default());
}

pub(super) fn finish_shutdown() {
    if let Some(group) = stop_group() {
        // Outside the UI loop only. A close that races CreateProcess must not
        // exit the recorder between spawn and assignment to its Windows job.
        drop(
            group
                .launching
                .lock()
                .unwrap_or_else(|poison| poison.into_inner()),
        );
    }
}

impl ProcessGroup {
    fn spawn(&self, command: &mut Command) -> Result<Child, String> {
        let _handoff = self
            .launching
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        if self.stopping.load(Ordering::Acquire) {
            return Err("Audio Capture is closing.".into());
        }
        let mut child = command.spawn().map_err(|error| {
            format!("Cannot start transcribe.exe beside Audio Capture. Keep the executables from the same package together. {error}")
        })?;
        if unsafe { AssignProcessToJobObject(self.handle.as_raw_handle(), child.as_raw_handle()) }
            == 0
        {
            let error = std::io::Error::last_os_error();
            if !matches!(child.try_wait(), Ok(Some(_))) {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("Cannot supervise the model worker: {error}"));
            }
        }
        if self.stopping.load(Ordering::Acquire) {
            let _ = child.kill();
            let _ = child.wait();
            return Err("Audio Capture is closing.".into());
        }
        Ok(child)
    }
}

enum Operation {
    Status,
    Install { downloads: String },
    Import(PathBuf),
}

impl Operation {
    fn pending(&self) -> &'static str {
        match self {
            Self::Status => "Checking local files without contacting a server…",
            Self::Install { downloads } if downloads == "none" => {
                "Installing verified copies on this computer without downloading. Closing Settings leaves installation running. Reopen Settings to see status. Exiting Audio Capture stops setup."
            }
            Self::Install { .. } => {
                "Setting up local models. Only the approved model files may be downloaded. Closing Settings leaves installation running. Reopen Settings to see status. Exiting Audio Capture stops setup."
            }
            Self::Import(_) => {
                "Importing from the selected folder without network access. Closing Settings leaves installation running. Reopen Settings to see status. Exiting Audio Capture stops setup."
            }
        }
    }

    fn finished(&self) -> &'static str {
        match self {
            Self::Status => "", // The checked models and their installation summary are the result.
            Self::Install { .. } => {
                "Local model setup completed. No capture or upload permission was changed."
            }
            Self::Import(_) => {
                "Offline import completed. No capture or upload permission was changed."
            }
        }
    }

    fn failure(&self) -> &'static str {
        match self {
            Self::Status => {
                "Could not check local models. Use transcribe.exe from the same Audio Capture package, then choose Check again. No server connection is required."
            }
            Self::Install { downloads } if downloads == "none" => {
                "Could not install from local copies. Check access to the copies and free disk space, then choose Check again or import a model folder."
            }
            Self::Install { .. } => {
                "Could not set up local models. Check disk space and network access, then choose Check again or import a model folder."
            }
            Self::Import(_) => {
                "Could not import local models. Check the folder contents and space available, then try again."
            }
        }
    }

    fn add_args(&self, command: &mut Command) {
        command.arg("local-setup");
        match self {
            Self::Status => command.arg("status"),
            Self::Install { downloads } => {
                command.args(["install", "--downloads", downloads.as_str(), "--confirmed"])
            }
            Self::Import(folder) => command.arg("import").arg(folder).arg("--confirmed"),
        };
    }
}

#[derive(Clone, Copy, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum Availability {
    Ready,
    Missing,
    Invalid,
    Unavailable,
}

impl Availability {
    fn wire(self) -> &'static str {
        match self {
            Self::Ready => "ready",
            Self::Missing => "missing",
            Self::Invalid => "invalid",
            Self::Unavailable => "unavailable",
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Ready => "Installed",
            Self::Missing => "Not installed",
            Self::Invalid => "Needs repair",
            Self::Unavailable => "Unavailable",
        }
    }
}

#[derive(Deserialize)]
struct Model {
    state: Availability,
    local_copy: Option<PathBuf>,
    download_file: Option<String>,
    download_bytes: u64,
}

#[derive(Deserialize)]
struct Models {
    whisper: Model,
    #[serde(rename = "alkove-cue-1.alk")]
    cue: Model,
    #[serde(rename = "alkove-timbre-1.alk")]
    timbre: Model,
    #[serde(rename = "alkove-focus-1.alk")]
    focus: Model,
}

impl Models {
    fn entries(&self) -> [&Model; 4] {
        [&self.whisper, &self.cue, &self.timbre, &self.focus]
    }
}

// Same row order as Models::entries, for both visible rows and the install offer.
const MODELS: [(&str, &str); 4] = [
    ("Whisper", "Whisper base.en (English transcription)"),
    ("Cue", "Alkove Cue 1 (speech detection)"),
    ("Timbre", "Alkove Timbre 1 (voice matching by fingerprint)"),
    ("Focus", "Alkove Focus 1 (isolated voice playback)"),
];

#[derive(Deserialize)]
struct Status {
    whisper: Availability,
    people: Availability,
    models: Models,
    download_bytes: u64,
    model_dir: String,
    whisper_dir: Option<String>,
    whisper_origin: Option<String>,
}

struct InstallOffer {
    caption: String,
    summary: String,
    details_suffix: String,
    downloads: String,
}

impl Status {
    fn readiness(&self) -> ModelReadiness {
        ModelReadiness {
            whisper: self.whisper.wire().into(),
            people: self.people.wire().into(),
            local_copy: self.models.whisper.local_copy.clone(),
            download_bytes: self.models.whisper.download_bytes,
        }
    }

    fn install_offer(&self) -> Result<Option<InstallOffer>, &'static str> {
        const UNAVAILABLE: &str = "Model setup is unavailable. Check access to the model directories, then choose Check again.";
        const INCOMPLETE: &str = "The worker returned an incomplete model setup plan. Use transcribe.exe from the same Audio Capture package, then choose Check again.";

        let models = self.models.entries();
        if self.people == Availability::Unavailable
            || self.whisper == Availability::Unavailable
            || models
                .iter()
                .any(|model| model.state == Availability::Unavailable)
        {
            return Err(UNAVAILABLE);
        }
        if self.whisper != self.models.whisper.state {
            return Err(INCOMPLETE);
        }
        if models
            .iter()
            .all(|model| model.state == Availability::Ready)
        {
            return if self.people == Availability::Ready && self.download_bytes == 0 {
                Ok(None)
            } else {
                Err(INCOMPLETE)
            };
        }

        let mut copies = Vec::new();
        if self.whisper == Availability::Ready && self.whisper_origin.as_deref() == Some("shipped")
        {
            copies.push(MODELS[0].0);
        }
        let mut names = Vec::new();
        let mut files = Vec::new();
        let mut breakdown = Vec::new();
        let mut total = 0_u64;
        for ((name, _), model) in MODELS.into_iter().zip(models) {
            if model.state == Availability::Ready {
                continue;
            }
            match (
                &model.local_copy,
                model.download_file.as_deref(),
                model.download_bytes,
            ) {
                (Some(_), None, 0) => copies.push(name),
                // Each filename must remain exactly one displayed --downloads token.
                (None, Some(file), bytes)
                    if bytes > 0 && !file.is_empty() && file != "none" && !file.contains(',') =>
                {
                    total = total.checked_add(bytes).ok_or(INCOMPLETE)?;
                    names.push(name);
                    files.push(file);
                    breakdown.push(format!("{file} ({bytes} bytes)"));
                }
                _ => return Err(INCOMPLETE),
            }
        }
        if total != self.download_bytes {
            return Err(INCOMPLETE);
        }

        let mut summary = String::new();
        if !copies.is_empty() {
            summary = format!("Verified local copies: {}. ", copies.join(", "));
        }
        let (caption, downloads, details_suffix) = if files.is_empty() {
            summary.push_str("No download needed.");
            (
                "Install from copies on this computer".into(),
                "none".into(),
                String::new(),
            )
        } else {
            let missing = names.join(", ");
            let size = short_size(total);
            // Group longer button captions by family; the notice still names every model.
            let button_names = match names.as_slice() {
                ["Whisper", _, _, ..] => "Whisper + Alkove",
                ["Cue", "Timbre", "Focus"] => "Alkove pack",
                _ => missing.as_str(),
            };
            summary.push_str(&format!("Download needed: {missing} ({size})."));
            (
                format!("Download {button_names} ({size})"),
                files.join(","),
                format!(
                    "\nDownloads ({total} bytes total):\n{}",
                    breakdown.join("\n")
                ),
            )
        };
        Ok(Some(InstallOffer {
            caption,
            summary,
            details_suffix,
            downloads,
        }))
    }
}

fn short_size(bytes: u64) -> String {
    if bytes >= 1_000_000 {
        format!("{:.2} MB", bytes as f64 / 1_000_000.0)
    } else if bytes >= 1_000 {
        format!("{:.2} kB", bytes as f64 / 1_000.0)
    } else {
        format!("{bytes} B")
    }
}

struct Report {
    status: Option<Status>,
    notice: String,
}

fn perform(group: &ProcessGroup, operation: &Operation) -> Report {
    match run(group, operation) {
        Ok(status) => Report {
            status: Some(status),
            notice: operation.finished().into(),
        },
        Err(error) => {
            let mut notice = format!("{} {error}", operation.failure());
            let mut status = None;
            if !matches!(operation, Operation::Status) && !group.stopping.load(Ordering::Acquire) {
                match run(group, &Operation::Status) {
                    Ok(rechecked) => {
                        notice.push_str(" Installed files checked again offline.");
                        status = Some(rechecked);
                    }
                    Err(check_error) => {
                        notice.push_str(&format!(" Checking installed files also failed: {check_error}. Use transcribe.exe from the same package, then choose Check again."));
                    }
                }
            }
            Report { status, notice }
        }
    }
}

struct Active {
    pending: &'static str,
    failure: &'static str,
    completed: Receiver<Report>,
}

#[derive(Default)]
struct Jobs {
    active: Option<Active>,
    status: Option<Status>,
    // Present only for the last idle View that actually offered an install.
    offered_downloads: Option<String>,
    notice: String,
    unseen_completion: bool,
}

// Owned by the UI thread, not one HWND. Closing and reopening Settings attaches
// to the same explicitly started job without spawning another process.
thread_local! {
    static JOBS: RefCell<Jobs> = RefCell::default();
}

pub(super) struct View {
    pub rows: [String; 4],
    pub directories: String,
    pub notice: String,
    pub install: Option<String>,
    pub busy: bool,
}

pub(crate) struct ModelReadiness {
    pub(crate) whisper: String,
    pub(crate) people: String,
    pub(crate) local_copy: Option<PathBuf>,
    pub(crate) download_bytes: u64,
}

pub(super) fn readiness() -> Result<ModelReadiness, String> {
    let group = process_group()?;
    run(&group, &Operation::Status).map(|status| status.readiness())
}

/// Reuse the last completed check on the Settings UI thread without starting a worker.
pub(crate) fn checked_readiness() -> Option<ModelReadiness> {
    JOBS.with_borrow(Jobs::checked_readiness)
}

pub(super) fn pending(receive: bool) -> bool {
    JOBS.with_borrow_mut(|jobs| {
        if receive {
            jobs.receive();
        }
        jobs.active.is_some()
    })
}

pub(super) fn opened() -> View {
    JOBS.with_borrow_mut(|jobs| {
        if jobs.active.is_some() {
            jobs.receive();
        } else if !jobs.unseen_completion {
            jobs.start(Operation::Status);
        }
        jobs.unseen_completion = false;
        jobs.view()
    })
}

pub(super) fn recheck() -> View {
    start(Operation::Status)
}

pub(super) fn install() -> View {
    JOBS.with_borrow_mut(|jobs| {
        if jobs.active.is_none()
            && let Some(downloads) = jobs.offered_downloads.take()
        {
            jobs.start(Operation::Install { downloads });
        }
        jobs.view()
    })
}

pub(super) fn import(folder: PathBuf) -> View {
    start(Operation::Import(folder))
}

fn start(operation: Operation) -> View {
    JOBS.with_borrow_mut(|jobs| {
        jobs.start(operation);
        jobs.view()
    })
}

pub(super) fn poll() -> Option<View> {
    JOBS.with_borrow_mut(|jobs| {
        jobs.receive();
        std::mem::take(&mut jobs.unseen_completion).then(|| jobs.view())
    })
}

impl Jobs {
    fn checked_readiness(&self) -> Option<ModelReadiness> {
        if self.active.is_some() {
            None
        } else {
            self.status.as_ref().map(Status::readiness)
        }
    }

    fn start(&mut self, operation: Operation) {
        if self.active.is_some() {
            return;
        }
        let group = match process_group() {
            Ok(group) => group,
            Err(error) => {
                self.status = None;
                self.notice = format!("{} {error}", operation.failure());
                return;
            }
        };
        let (sender, completed) = mpsc::sync_channel(1);
        let pending = operation.pending();
        let failure = operation.failure();
        match std::thread::Builder::new()
            .name("local-model-setup".into())
            .spawn(move || {
                let _ = sender.send(perform(&group, &operation));
            }) {
            Ok(_) => {
                self.active = Some(Active {
                    pending,
                    failure,
                    completed,
                })
            }
            Err(error) => {
                self.status = None;
                self.notice = format!("{failure} Could not start a background job: {error}")
            }
        }
    }

    fn receive(&mut self) {
        let Some(active) = &self.active else { return };
        let response = match active.completed.try_recv() {
            Ok(response) => response,
            Err(TryRecvError::Empty) => return,
            Err(TryRecvError::Disconnected) => Report {
                status: None,
                notice: format!(
                    "{} The background job stopped before reporting a result.",
                    active.failure
                ),
            },
        };
        self.active = None;
        self.offered_downloads = None;
        self.notice = response.notice;
        self.status = response.status;
        self.unseen_completion = true;
    }

    fn view(&mut self) -> View {
        let active = self.active.as_ref();
        let mut install = None;
        let mut details_suffix = String::new();
        self.offered_downloads = None;
        let mut notice = active.map_or_else(|| self.notice.clone(), |job| job.pending.into());
        if active.is_none()
            && let Some(status) = &self.status
        {
            let summary = match status.install_offer() {
                Ok(Some(offer)) => {
                    install = Some(offer.caption);
                    details_suffix = offer.details_suffix;
                    self.offered_downloads = Some(offer.downloads);
                    offer.summary
                }
                Ok(None) if status.whisper_origin.as_deref() == Some("shipped") => {
                    "Whisper is installed with this app; the voice models are installed in your Audio Capture model folder. No download needed.".into()
                }
                Ok(None) => {
                    "All models are installed in your Audio Capture model folder. No download needed.".into()
                }
                Err(error) => error.into(),
            };
            if !notice.is_empty() {
                notice.push('\n');
            }
            notice.push_str(&summary);
        }
        let availability = self.status.as_ref().map_or_else(
            || {
                [if active.is_some() {
                    "Checking…"
                } else {
                    "Unavailable"
                }; 4]
            },
            |status| status.models.entries().map(|model| model.state.label()),
        );
        let whisper_dir = self
            .status
            .as_ref()
            .and_then(|status| status.whisper_dir.as_deref());
        let whisper_label = match self
            .status
            .as_ref()
            .and_then(|status| status.whisper_origin.as_deref())
        {
            Some("shipped") => "Whisper (included with this app)",
            _ => "Whisper",
        };
        let people_dir = self
            .status
            .as_ref()
            .map(|status| status.model_dir.as_str())
            .filter(|path| !path.is_empty());
        let default_people = people_dir
            .is_none()
            .then(|| audio_capture::voice_models::pack_dir().ok())
            .flatten();
        let default_models = whisper_dir
            .is_none()
            .then(|| {
                audio_capture::library::config_path().ok().and_then(|path| {
                    path.parent()
                        .map(|parent| parent.join("models").join("whisper-base.en"))
                })
            })
            .flatten();
        let default_people = default_people.as_deref().map(Path::to_string_lossy);
        let default_models = default_models.as_deref().map(Path::to_string_lossy);
        View {
            rows: std::array::from_fn(|i| format!("{} · {}", MODELS[i].1, availability[i])),
            directories: format!(
                "{whisper_label}: {}\nAlkove: {}{details_suffix}",
                whisper_dir
                    .or(default_models.as_deref())
                    .unwrap_or("location unavailable"),
                people_dir
                    .or(default_people.as_deref())
                    .unwrap_or("location unavailable")
            ),
            notice,
            install,
            busy: active.is_some(),
        }
    }
}

fn run(group: &ProcessGroup, operation: &Operation) -> Result<Status, String> {
    let worker = std::env::current_exe()
        .map_err(|error| format!("Cannot locate this Audio Capture install: {error}"))?
        .with_file_name("transcribe.exe");
    let mut command = Command::new(worker);
    command
        .creation_flags(CREATE_NO_WINDOW)
        .env_remove(GUI_CONFIG_ENV)
        .env_remove(GUI_PID_ENV)
        .env_remove("AUDIO_CAPTURE_GRANT_REF")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    operation.add_args(&mut command);
    let output = group
        .spawn(&mut command)?
        .wait_with_output()
        .map_err(|error| format!("Cannot read the local model worker's response: {error}"))?;
    if output.status.success() {
        return serde_json::from_slice(&output.stdout).map_err(|_| {
            "The local setup worker returned unexpected status. Use transcribe.exe from the same Audio Capture package.".into()
        });
    }
    // Successful replies are JSON; handle either structured or plain diagnostics
    // on failure without filling the window with a whole worker transcript.
    let json: Option<serde_json::Value> = serde_json::from_slice(&output.stdout).ok();
    let stderr = String::from_utf8_lossy(&output.stderr);
    let stdout = String::from_utf8_lossy(&output.stdout);
    let detail = json
        .as_ref()
        .and_then(|value| {
            value
                .pointer("/error/message")
                .or_else(|| value.get("error"))
                .and_then(serde_json::Value::as_str)
        })
        .or_else(|| (!stderr.trim().is_empty()).then_some(stderr.trim()))
        .or_else(|| (!stdout.trim().is_empty()).then_some(stdout.trim()));
    match detail {
        Some(detail) => Err(detail
            .chars()
            .take(650)
            .map(|c| if c.is_control() { ' ' } else { c })
            .collect()),
        None => Err(format!(
            "The local setup worker exited with {}.",
            output.status
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};
    use std::ffi::OsStr;

    fn model(state: &str, local: Option<&str>, download: Option<(&str, u64)>) -> Value {
        json!({
            "state": state, "local_copy": local,
            "download_file": download.map(|(file, _)| file),
            "download_bytes": download.map_or(0, |(_, bytes)| bytes),
        })
    }

    fn installed() -> Value {
        let ready = model("ready", None, None);
        json!({
            "whisper": "ready", "whisper_origin": "shipped", "whisper_dir": "app/models/whisper",
            "people": "ready", "model_dir": "user/models/alkove", "download_bytes": 0,
            "models": {
                "whisper": ready, "alkove-cue-1.alk": ready,
                "alkove-timbre-1.alk": ready, "alkove-focus-1.alk": ready,
            },
        })
    }

    fn render(wire: Value) -> (View, Jobs) {
        let mut jobs = Jobs {
            status: Some(serde_json::from_value(wire).unwrap()),
            ..Jobs::default()
        };
        (jobs.view(), jobs)
    }

    fn assert_install_args(downloads: Option<String>, expected: &str) {
        let mut command = Command::new("transcribe.exe");
        Operation::Install {
            downloads: downloads.unwrap(),
        }
        .add_args(&mut command);
        assert!(
            command.get_args().eq([
                "local-setup",
                "install",
                "--downloads",
                expected,
                "--confirmed"
            ]
            .map(OsStr::new))
        );
    }

    #[test]
    fn installed_models_do_not_offer_install() {
        let (view, jobs) = render(installed());
        assert_eq!(view.install, None);
        assert!(jobs.offered_downloads.is_none());
        assert!(view.rows.iter().all(|row| row.ends_with(" · Installed")));
        assert!(view.directories.contains("app/models/whisper"));
        assert!(view.directories.contains("user/models/alkove"));
        assert!(view.notice.contains("Whisper is installed with this app"));
        assert!(
            view.notice
                .contains("voice models are installed in your Audio Capture model folder")
        );
        assert!(view.notice.contains("No download needed"));
    }

    #[test]
    fn setup_completion_keeps_the_installed_location_and_permissions_visible() {
        let mut wire = installed();
        wire["whisper_origin"] = json!("installed");
        wire["whisper_dir"] = json!("user/models/whisper");
        let (_, mut jobs) = render(wire);
        for operation in [
            Operation::Install {
                downloads: "none".into(),
            },
            Operation::Import(PathBuf::from("verified-copies")),
        ] {
            jobs.notice = operation.finished().into();
            let view = jobs.view();
            assert!(view.notice.starts_with(operation.finished()));
            assert!(
                view.notice
                    .contains("No capture or upload permission was changed.")
            );
            assert!(
                view.notice
                    .contains("All models are installed in your Audio Capture model folder.")
            );
            assert!(view.directories.contains("user/models/whisper"));
            assert!(view.directories.contains("user/models/alkove"));
            assert_eq!(view.install, None);
        }
    }

    #[test]
    fn verified_copies_offer_a_local_only_install() {
        let mut wire = installed();
        wire["people"] = json!("invalid");
        wire["models"]["alkove-cue-1.alk"] = model("invalid", Some("copies/cue.alk"), None);
        let (view, jobs) = render(wire);
        assert_eq!(
            view.install.as_deref(),
            Some("Install from copies on this computer")
        );
        assert!(view.rows[1].ends_with(" · Needs repair"));
        assert!(
            view.notice
                .contains("Verified local copies: Whisper, Cue. No download needed.")
        );
        assert_install_args(jobs.offered_downloads, "none");
    }

    #[test]
    fn mixed_setup_limits_downloads_to_the_displayed_files() {
        let mut wire = installed();
        wire["whisper"] = json!("missing");
        wire["whisper_origin"] = Value::Null;
        wire["models"]["whisper"] = model("missing", Some("copies/whisper"), None);
        wire["people"] = json!("missing");
        wire["models"]["alkove-cue-1.alk"] =
            model("missing", None, Some(("alkove-cue-1.alk", 1_330_001)));
        wire["models"]["alkove-focus-1.alk"] =
            model("missing", None, Some(("alkove-focus-1.alk", 2_320_033)));
        wire["download_bytes"] = json!(3_650_034);
        let (view, jobs) = render(wire);
        assert_eq!(
            view.install.as_deref(),
            Some("Download Cue, Focus (3.65 MB)")
        );
        assert!(view.rows[0].ends_with(" · Not installed"));
        assert!(view.notice.contains("Verified local copies: Whisper."));
        assert!(view.notice.contains("Cue, Focus (3.65 MB)"));
        assert!(!view.notice.contains(".alk"));
        assert!(view.directories.contains("3650034 bytes total"));
        assert!(
            view.directories
                .contains("alkove-cue-1.alk (1330001 bytes)")
        );
        assert!(
            view.directories
                .contains("alkove-focus-1.alk (2320033 bytes)")
        );

        let readiness = jobs.checked_readiness().unwrap();
        assert_eq!(readiness.whisper, "missing");
        assert_eq!(readiness.people, "missing");
        assert_eq!(
            readiness.local_copy.as_deref(),
            Some(Path::new("copies/whisper"))
        );
        assert_eq!(readiness.download_bytes, 0); // The controller needs Whisper, not the People pack.
        assert_install_args(
            jobs.offered_downloads,
            "alkove-cue-1.alk,alkove-focus-1.alk",
        );
    }

    #[test]
    fn unavailable_or_incomplete_plans_do_not_offer_install() {
        let mut wire = installed();
        wire["people"] = json!("unavailable");
        wire["models"]["alkove-focus-1.alk"] = model("unavailable", None, None);
        let (view, jobs) = render(wire);
        assert!(view.rows[3].ends_with(" · Unavailable"));
        assert_eq!(view.install, None);
        assert!(jobs.offered_downloads.is_none());

        let mut wire = installed();
        wire["people"] = json!("missing");
        wire["models"]["alkove-focus-1.alk"] = model("missing", None, None);
        let (view, jobs) = render(wire);
        assert!(view.notice.contains("Check again"));
        assert_eq!(view.install, None);
        assert!(jobs.offered_downloads.is_none());
    }

    #[test]
    fn rechecking_revokes_the_old_download_offer() {
        let mut wire = installed();
        wire["people"] = json!("missing");
        wire["models"]["alkove-cue-1.alk"] = model("missing", None, Some(("alkove-cue-1.alk", 91)));
        wire["download_bytes"] = json!(91);
        let (_, mut jobs) = render(wire);
        assert_eq!(jobs.offered_downloads.as_deref(), Some("alkove-cue-1.alk"));

        let (_sender, completed) = mpsc::sync_channel(1);
        jobs.active = Some(Active {
            pending: Operation::Status.pending(),
            failure: Operation::Status.failure(),
            completed,
        });
        let checking = jobs.view();
        assert!(checking.busy);
        assert!(jobs.checked_readiness().is_none());
        assert_eq!(checking.install, None);
        assert!(jobs.offered_downloads.is_none());
    }
}
