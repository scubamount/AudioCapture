//! Native controls for offline file transcription. Worker requests run off the window thread.
use super::*;
use crate::native_window::library_setup::ModelReadiness;
use crate::worker_launch::{EndpointSession, control};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    fs,
    io::{Read, Write},
    path::Path,
    sync::mpsc::{self, Receiver, TryRecvError},
    thread::JoinHandle,
    time::Duration,
};
use windows_sys::Win32::UI::WindowsAndMessaging::EN_KILLFOCUS;

const PROFILE: &str = "local-whisper";
const PAGE: u64 = 100;
const STATUS_PERIOD: Duration = Duration::from_secs(2);
const EDIT_IDLE: Duration = Duration::from_millis(350);

struct Plan {
    grant: String,
    id: String,
    file: String,
    output: String,
    description: String,
}

#[derive(Clone, Serialize, Deserialize)]
struct Receipt {
    grant: String,
    batch: String,
}

enum Reply {
    Model(Result<ModelReadiness, String>),
    Preview(Result<Plan, String>),
    Accepted(Receipt),
    Status(Value),
    Page(Value, u64),
    Reopened(Result<Option<Receipt>, String>),
}

#[derive(Default)]
pub(super) struct Panel {
    opened: bool,
    model: Option<Result<ModelReadiness, String>>,
    refresh_model: bool,
    watch_model_setup: bool,
    model_probe: Option<Receiver<Result<ModelReadiness, String>>>,
    discovering: bool,
    preview_at: Option<Instant>,
    previewing: bool,
    preview_failed: bool,
    custom_output: bool,
    editing_output: bool,
    more: bool,
    busy: Option<Receiver<Result<Reply, String>>>,
    plan: Option<Plan>,
    revoking: Vec<JoinHandle<()>>,
    job: Option<Receipt>,
    polling: bool,
    approving: bool,
    cancel_requested: bool,
    check: Option<Instant>,
    offset: u64,
    next: Option<u64>,
    endpoint: Option<EndpointSession>,
    log: Vec<u8>,
}

fn object_field<'a>(obj: &'a Value, key: &str) -> Result<&'a str, String> {
    obj[key]
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| format!("Missing worker field {key}."))
}

fn request(
    group: &str,
    action: &str,
    grant: Option<&str>,
    mut body: Value,
) -> Result<Value, String> {
    body["schema_version"] = 1.into();
    control(group, action, grant, body)
}

fn grant(
    input: Option<&Path>,
    output: Option<&Path>,
    operations: &[&str],
) -> Result<String, String> {
    let result = request(
        "grants",
        "provision",
        None,
        json!({"policy":{
            "input_roots":input.into_iter().collect::<Vec<_>>(), "output_roots":output.into_iter().collect::<Vec<_>>(),
            "profiles":[PROFILE],"operations":operations,"allow_headless_approval":true
        }}),
    )?;
    Ok(object_field(&result, "grant_ref")?.into())
}

fn revoke(grant: &str) {
    let _ = request("grants", "revoke", None, json!({"grant_ref":grant}));
}

fn commit(group: &str, grant: &str, plan_id: &str) -> Result<Value, String> {
    request(
        group,
        "commit",
        Some(grant),
        json!({
            "plan_id":plan_id, "approved":true,"idempotency_key":plan_id
        }),
    )
}

fn preview(file: String, output: String) -> Result<Plan, String> {
    let access = grant(
        Some(Path::new(&file)),
        Some(Path::new(&output)),
        &[
            "batch.transcribe",
            "batch.status",
            "batch.cancel",
            "transcript.fetch",
        ],
    )?;
    let result = (|| {
        let reply = request(
            "batch",
            "preview",
            Some(&access),
            json!({
                "operation":"transcribe","profile_id":PROFILE,"files":[file],"output_dir":output
            }),
        )?;
        let scope = &reply["scope"];
        let source = scope["files"]
            .as_array()
            .and_then(|fs| fs.first())
            .and_then(Value::as_str)
            .ok_or("The worker returned no file in the approved scope.")?;
        let output_dir = object_field(scope, "output_dir")?;
        object_field(scope, "model_revision")?;
        if scope["provider"] != "local" || scope["profile_id"] != PROFILE {
            return Err("The worker did not select the local speech profile.".into());
        }
        let description = format!(
            "Ready to transcribe locally with Whisper base.en (English).\r\nFile: {source}\r\nSave to: {output_dir}"
        );
        Ok(Plan {
            grant: access.clone(),
            id: object_field(&reply, "plan_id")?.into(),
            file,
            output,
            description,
        })
    })();
    if result.is_err() {
        revoke(&access);
    }
    result
}

enum SetupSource {
    Download,
    Zip(PathBuf),
    Folder(PathBuf),
}

fn install(source: SetupSource) -> Result<ModelReadiness, String> {
    let (input, permission, body) = match &source {
        SetupSource::Download => (
            None,
            "model.download",
            json!({"operation":"download_model"}),
        ),
        SetupSource::Zip(p) => (
            Some(p.as_path()),
            "model.import",
            json!({"operation":"import_model","source_file":p}),
        ),
        SetupSource::Folder(p) => (
            Some(p.as_path()),
            "model.import",
            json!({"operation":"import_model","source_dir":p}),
        ),
    };
    let access = grant(input, None, &[permission])?;
    let result = (|| {
        let plan = request("profile", "preview", Some(&access), body)?;
        commit("profile", &access, object_field(&plan, "plan_id")?)?;
        library_setup::model_readiness()
    })();
    revoke(&access);
    result
}

fn state_dir() -> Result<PathBuf, String> {
    let root = std::env::var_os("AUDIO_CAPTURE_STATE_DIR")
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("LOCALAPPDATA")
                .map(|p| PathBuf::from(p).join("AudioCaptureRust/native-control-v1"))
        })
        .ok_or("Cannot find the local job state folder.")?;
    Ok(root.join("receipts"))
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
enum SavedJob {
    Approved { grant: String, plan: String },
    Accepted { grant: String, batch: String },
}

fn receipt_path() -> Result<PathBuf, String> {
    let dir = state_dir()?;
    // The service already verified and created its private receipts directory during preview.
    let time = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_err(|e| e.to_string())?
        .as_nanos();
    Ok(dir.join(format!("ui-{time:032}-{}.json", std::process::id())))
}

fn remember(path: &Path, saved: &SavedJob) -> Result<(), String> {
    let tmp = path.with_extension(format!("{}.tmp", std::process::id()));
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&tmp)
        .map_err(|e| format!("Cannot save the local job reference. {e}"))?;
    let result = (|| {
        serde_json::to_writer(&mut file, saved).map_err(|e| e.to_string())?;
        file.flush()
            .and_then(|_| file.sync_all())
            .map_err(|e| e.to_string())?;
        drop(file);
        fs::rename(&tmp, path).map_err(|e| e.to_string())
    })();
    if result.is_err() {
        let _ = fs::remove_file(tmp);
    }
    result
}

fn submit_approved(path: &Path, access: String, id: &str) -> Result<Receipt, String> {
    let reply = commit("batch", &access, id)?;
    let batch = object_field(&reply, "batch_id")?.to_owned();
    // The approved record can replay this same intent if the reply or this write is lost.
    remember(
        path,
        &SavedJob::Accepted {
            grant: access.clone(),
            batch: batch.clone(),
        },
    )?;
    Ok(Receipt {
        grant: access,
        batch,
    })
}

fn reopen() -> Result<Option<Receipt>, String> {
    let entries = match fs::read_dir(state_dir()?) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.to_string()),
    };
    let mut latest = None;
    for entry in entries {
        let path = entry.map_err(|e| e.to_string())?.path();
        if path
            .file_name()
            .and_then(|s| s.to_str())
            .is_some_and(|name| name.starts_with("ui-") && name.ends_with(".json"))
            && latest.as_ref().is_none_or(|p| &path > p)
        {
            latest = Some(path);
        }
    }
    let Some(path) = latest else {
        return Ok(None);
    };
    let mut bytes = Vec::new();
    fs::File::open(&path)
        .and_then(|f| f.take(4097).read_to_end(&mut bytes))
        .map_err(|e| e.to_string())?;
    if bytes.len() > 4096 {
        return Err("Invalid saved job reference.".into());
    }
    let saved = serde_json::from_slice::<SavedJob>(&bytes)
        .map_err(|_| "Cannot read the saved local job reference.")?;
    let job = match saved {
        SavedJob::Approved { grant, plan } => submit_approved(&path, grant, &plan)?,
        SavedJob::Accepted { grant, batch } => Receipt { grant, batch },
    };
    Ok(Some(job))
}

fn format_page(response: &Value) -> Result<String, String> {
    let entries = response["segments"]
        .as_array()
        .ok_or("Missing timed segments.")?;
    let mut lines = Vec::with_capacity(entries.len());
    let timestamp = |ms: u64| format!("{}.{:03}", clock(ms / 1000), ms % 1000);
    for entry in entries {
        let start = entry["start_ms"].as_u64().ok_or("Missing start time.")?;
        let end = entry["end_ms"].as_u64().ok_or("Missing end time.")?;
        lines.push(format!(
            "[{} - {}] {}",
            timestamp(start),
            timestamp(end),
            object_field(entry, "text")?.trim()
        ));
    }
    Ok(lines.join("\r\n"))
}

impl Panel {
    pub(super) fn needs_tick(&self) -> bool {
        self.busy.is_some()
            || self.refresh_model
            || self.watch_model_setup
            || self.model_probe.is_some()
            || self.polling
            || self.endpoint.is_some()
            || (self.preview_at.is_some() && self.can_preview())
    }

    pub(super) fn approving(&self) -> bool {
        self.approving
            || self.previewing
            || self.revoking.iter().any(|worker| !worker.is_finished())
    }

    fn checked_model(&self) -> Option<&ModelReadiness> {
        self.model.as_ref()?.as_ref().ok()
    }

    pub(super) fn model_ready(&self) -> bool {
        self.checked_model()
            .is_some_and(|model| model.whisper == "ready")
    }

    pub(super) fn people_status(&self) -> &'static str {
        match &self.model {
            Some(Ok(model)) => match model.people.as_str() {
                "ready" => "ready",
                "missing" => "missing",
                "invalid" => "invalid",
                _ => "unavailable",
            },
            Some(Err(_)) => "unavailable",
            None => "checking",
        }
    }

    pub(super) fn refresh_model(&mut self, view: &View) {
        self.refresh_model = true;
        self.watch_model_setup = library_setup::model_job_pending();
        if !self.watch_model_setup
            && let Some(model) = library_setup::checked_readiness()
        {
            // Settings has just verified the same files in its background job.
            self.refresh_model = false;
            self.model_probe = None;
            self.report_model(view, Ok(model));
            self.controls(view);
            return;
        }
        self.start_model_refresh(view);
    }

    fn start_model_refresh(&mut self, view: &View) {
        if self.refresh_model && !self.watch_model_setup && self.model_probe.is_none() {
            self.refresh_model = false;
            set_changed(view, LOCAL_MODEL, "Checking the English speech model…");
            let (tx, rx) = mpsc::sync_channel(1);
            std::thread::spawn(move || {
                let _ = tx.send(library_setup::model_readiness());
            });
            self.model_probe = Some(rx);
        }
    }

    fn spawn(&mut self, job: impl FnOnce() -> Result<Reply, String> + Send + 'static) {
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            if let Err(mpsc::SendError(Ok(Reply::Preview(Ok(plan))))) = tx.send(job()) {
                revoke(&plan.grant);
            }
        });
        self.busy = Some(rx);
    }

    fn editable(&self) -> bool {
        self.busy.is_none() && !self.polling && self.endpoint.is_none()
    }

    fn can_preview(&self) -> bool {
        self.model_ready() && self.editable() && self.job.is_none()
    }

    fn can_edit_paths(&self) -> bool {
        self.editable() || self.discovering || self.previewing
    }

    pub(super) fn controls(&self, view: &View) {
        let live = view.local_live_page();
        if !live && !view.visible(LOCAL_TITLE) {
            return;
        }
        let interactive = self.endpoint.is_some();
        let editable = self.editable();
        let selected = !text(view, LOCAL_INPUT).trim().is_empty();
        let has_text = |id| unsafe { GetWindowTextLengthW(view.get(id) as Hwnd) > 0 };
        let setup = (live || (selected || self.more) && !interactive) && !self.model_ready();
        let action = self
            .checked_model()
            .is_some_and(|model| model.local_copy.is_some() || model.download_bytes != 0);
        let retry = selected && self.preview_failed && self.can_preview();
        let status = has_text(LOCAL_STATUS);
        let review = has_text(LOCAL_REVIEW);
        for (ids, show) in [
            (&[LOCAL_INPUT_LABEL, LOCAL_INPUT][..], !interactive),
            (
                &[LOCAL_OUTPUT_SUMMARY, LOCAL_OUTPUT_EDIT],
                selected && !interactive,
            ),
            (
                &[LOCAL_OUTPUT_LABEL, LOCAL_OUTPUT, LOCAL_OUTPUT_BROWSE],
                selected && self.editing_output && !interactive,
            ),
            (
                &[LOCAL_MODEL_LABEL, LOCAL_MODEL],
                setup || (!live && self.more && !interactive),
            ),
            (&[LOCAL_DOWNLOAD], setup && action),
            (&[LOCAL_IMPORT], setup && self.model.is_some()),
            (&[LOCAL_MODEL_BROWSE], setup && self.more && !live),
            (&[LOCAL_RECHECK], !live && self.more),
            (
                &[LOCAL_SERVER_NOTE, ENDPOINT_FILES, ENDPOINT_QUEUE],
                self.more,
            ),
            (&[LOCAL_PREVIEW], retry),
            (&[LOCAL_APPROVE], self.plan.is_some() && !interactive),
            (&[LOCAL_CANCEL], self.polling),
            (&[LOCAL_STATUS_LABEL, LOCAL_STATUS], status),
            (&[LOCAL_REVIEW_LABEL, LOCAL_REVIEW], review),
            (&[LOCAL_PREVIOUS], self.offset > 0),
            (&[LOCAL_NEXT], self.next.is_some()),
            (
                &[
                    ENDPOINT_REPLY_LABEL,
                    ENDPOINT_REPLY,
                    ENDPOINT_SEND,
                    ENDPOINT_CLOSE,
                ],
                interactive,
            ),
        ] {
            for &id in ids {
                view.set_visible(id, show);
            }
        }
        set_changed(
            view,
            LOCAL_INPUT_BROWSE,
            if selected {
                "Choose another file…"
            } else {
                "Choose file…"
            },
        );
        set_changed(
            view,
            LOCAL_OUTPUT_SUMMARY,
            &if self.custom_output {
                format!("Save to: {}", text(view, LOCAL_OUTPUT).trim())
            } else {
                "Save beside the recording".into()
            },
        );
        set_changed(
            view,
            LOCAL_OUTPUT_EDIT,
            if self.editing_output {
                "Hide folder editor"
            } else {
                "Change save folder…"
            },
        );
        set_changed(view, LOCAL_PREVIEW, "Try again");
        set_changed(
            view,
            LOCAL_MORE,
            if self.more {
                "Fewer options"
            } else {
                "More options"
            },
        );
        set_changed(
            view,
            LOCAL_REVIEW_LABEL,
            if interactive {
                "Server response"
            } else {
                "Transcript"
            },
        );
        enabled(view, LOCAL_MORE, !interactive);
        for id in [LOCAL_RECHECK, ENDPOINT_FILES, ENDPOINT_QUEUE] {
            enabled(view, id, editable);
        }
        for id in [LOCAL_DOWNLOAD, LOCAL_IMPORT, LOCAL_MODEL_BROWSE] {
            enabled(
                view,
                id,
                editable
                    && !self.model_ready()
                    && self.model_probe.is_none()
                    && !self.watch_model_setup,
            );
        }
        for id in [
            LOCAL_INPUT,
            LOCAL_INPUT_BROWSE,
            LOCAL_OUTPUT,
            LOCAL_OUTPUT_BROWSE,
            LOCAL_OUTPUT_EDIT,
        ] {
            enabled(view, id, self.can_edit_paths());
        }
        enabled(view, LOCAL_PREVIEW, retry);
        enabled(
            view,
            LOCAL_APPROVE,
            editable && self.model_ready() && self.plan.is_some(),
        );
        enabled(view, LOCAL_CANCEL, self.polling && self.job.is_some());
        enabled(view, LOCAL_PREVIOUS, editable && self.offset > 0);
        enabled(view, LOCAL_NEXT, editable && self.next.is_some());
    }

    pub(super) fn open(&mut self, view: &View) {
        if !self.opened {
            self.opened = true;
            self.discovering = true;
            self.spawn(|| Ok(Reply::Reopened(reopen())));
        }
        self.controls(view);
    }

    fn discard_plan(&mut self) {
        if let Some(old) = self.plan.take() {
            self.retire_plan(old);
        }
    }

    fn retire_plan(&mut self, plan: Plan) {
        self.revoking.retain(|worker| !worker.is_finished());
        self.revoking
            .push(std::thread::spawn(move || revoke(&plan.grant)));
    }

    fn changed(&mut self, view: &View, idle: Duration) {
        self.discard_plan();
        self.preview_at = Some(Instant::now() + idle);
        self.preview_failed = false;
        self.job = None;
        self.next = None;
        self.offset = 0;
        set_changed(view, LOCAL_STATUS, "");
        set_changed(view, LOCAL_REVIEW, "");
        self.controls(view);
    }

    fn selection_changed(&mut self, view: &View, id: i32, idle: Duration) {
        if id == LOCAL_OUTPUT {
            self.custom_output = !text(view, LOCAL_OUTPUT).trim().is_empty();
        } else if !self.custom_output {
            let input = text(view, LOCAL_INPUT);
            set_changed(view, LOCAL_OUTPUT, &Self::default_output(input.trim()));
        }
        self.changed(view, idle);
    }

    fn default_output(file: &str) -> String {
        Path::new(file)
            .parent()
            .unwrap_or(Path::new(""))
            .to_string_lossy()
            .into_owned()
    }

    fn selection(&self, view: &View) -> (String, String) {
        let file = text(view, LOCAL_INPUT).trim().to_owned();
        let output = if self.custom_output {
            text(view, LOCAL_OUTPUT).trim().to_owned()
        } else {
            Self::default_output(&file)
        };
        (file, output)
    }

    fn finish_edit(&mut self, view: &View) {
        if let Some(at) = &mut self.preview_at {
            *at = Instant::now();
        }
        self.prepare_selection(view);
    }

    fn prepare_selection(&mut self, view: &View) {
        if self.preview_at.is_some_and(|at| Instant::now() >= at) && self.can_preview() {
            self.start_preview(view);
        }
    }

    fn start_preview(&mut self, view: &View) {
        self.preview_at = None;
        self.preview_failed = false;
        let (file, output) = self.selection(view);
        if file.is_empty() {
            return;
        }
        if output.is_empty() {
            self.preview_failed = true;
            set_text(
                view,
                LOCAL_STATUS,
                "Choose a file and an existing folder for the transcript.",
            );
            return;
        }
        self.discard_plan();
        self.next = None;
        self.offset = 0;
        set_text(
            view,
            LOCAL_STATUS,
            "Checking the selected file, output folder and local model…",
        );
        set_text(view, LOCAL_REVIEW, "");
        self.previewing = true;
        self.spawn(move || Ok(Reply::Preview(preview(file, output))));
    }

    fn check_model(&mut self, view: &View) {
        self.discard_plan();
        if self.job.is_none() && !text(view, LOCAL_INPUT).trim().is_empty() {
            self.preview_at = Some(Instant::now());
            set_changed(view, LOCAL_STATUS, "");
        }
        self.refresh_model = true;
        self.watch_model_setup = library_setup::model_job_pending();
        self.start_model_refresh(view);
    }

    fn setup(&mut self, view: &View, id: i32) {
        let (source, progress) = match id {
            LOCAL_DOWNLOAD => {
                let Some(model) = self.checked_model() else {
                    return;
                };
                if let Some(path) = &model.local_copy {
                    let source = if path
                        .extension()
                        .is_some_and(|ext| ext.eq_ignore_ascii_case("zip"))
                    {
                        SetupSource::Zip(path.clone())
                    } else {
                        SetupSource::Folder(path.clone())
                    };
                    (
                        source,
                        "Installing the verified English model from this computer. No download needed…",
                    )
                } else if model.download_bytes > 0 {
                    (
                        SetupSource::Download,
                        "Downloading and verifying the English speech model. No audio is sent…",
                    )
                } else {
                    return;
                }
            }
            LOCAL_IMPORT => {
                let Some(path) = rfd::FileDialog::new()
                    .set_title("Import the English model ZIP")
                    .add_filter("AudioCapture model ZIP", &["zip"])
                    .pick_file()
                else {
                    return;
                };
                (
                    SetupSource::Zip(path),
                    "Verifying the model ZIP and installing it locally…",
                )
            }
            _ => {
                let Some(path) = rfd::FileDialog::new()
                    .set_title("Import the extracted English model folder")
                    .pick_folder()
                else {
                    return;
                };
                (
                    SetupSource::Folder(path),
                    "Verifying the model folder and installing it locally…",
                )
            }
        };
        self.discard_plan();
        set_text(view, LOCAL_MODEL, progress);
        self.approving = true;
        self.spawn(move || Ok(Reply::Model(install(source))));
    }

    fn report_model(&mut self, view: &View, result: Result<ModelReadiness, String>) {
        match &result {
            Ok(model) => {
                let state = match model.whisper.as_str() {
                    "ready" => "Ready. The English speech model is installed and verified.",
                    "missing" => "Not installed. Whisper base.en turns English speech into text.",
                    "invalid" => {
                        "Needs repair. The English speech model did not pass verification."
                    }
                    _ => {
                        "Could not verify the English speech model. Check access to the model folder."
                    }
                };
                if model.local_copy.is_some() {
                    set_text(
                        view,
                        LOCAL_MODEL,
                        &format!(
                            "{state} A verified copy is on this computer. No download needed."
                        ),
                    );
                    set_changed(view, LOCAL_DOWNLOAD, "Install Whisper (no download)");
                } else if model.download_bytes != 0 {
                    let mb = model.download_bytes as f64 / 1_000_000.0;
                    set_text(
                        view,
                        LOCAL_MODEL,
                        &format!(
                            "{state} Download {mb:.1} MB or use your own model files. No audio is sent."
                        ),
                    );
                    set_changed(
                        view,
                        LOCAL_DOWNLOAD,
                        &format!("Download Whisper ({mb:.1} MB)"),
                    );
                } else {
                    set_text(view, LOCAL_MODEL, state);
                }
            }
            Err(error) => set_text(
                view,
                LOCAL_MODEL,
                &format!("Model setup needs attention: {error}"),
            ),
        }
        self.model = Some(result);
    }

    fn accept(&mut self, view: &View) {
        let Some(plan) = self.plan.as_ref() else {
            return;
        };
        let (file, output) = self.selection(view);
        if plan.file != file || plan.output != output {
            self.changed(view, EDIT_IDLE);
            return;
        }
        // Record the approval before submitting it. The same key can recover a lost receipt.
        let plan = self.plan.take().expect("verified preview");
        self.approving = true;
        self.spawn(move || {
            let prepared = (|| {
                let path = receipt_path()?;
                remember(
                    &path,
                    &SavedJob::Approved {
                        grant: plan.grant.clone(),
                        plan: plan.id.clone(),
                    },
                )?;
                Ok::<_, String>(path)
            })();
            let path = match prepared {
                Ok(path) => path,
                Err(e) => {
                    revoke(&plan.grant);
                    return Err(e);
                }
            };
            submit_approved(&path, plan.grant, &plan.id).map(Reply::Accepted)
        });
        set_text(view, LOCAL_STATUS, "Submitting the approved local job…");
    }

    fn fetch(&mut self, offset: u64) {
        if let Some(job) = self.job.clone() {
            self.spawn(move || {
                request(
                    "transcript",
                    "fetch",
                    Some(&job.grant),
                    json!({"batch_id":job.batch,"offset":offset,"limit":PAGE}),
                )
                .map(|page| Reply::Page(page, offset))
            });
        }
    }

    fn endpoint(&mut self, view: &View, selected: bool, portable_folder: &Path) {
        let files = if selected {
            let Some(files) = rfd::FileDialog::new()
                .set_title("Select files for the configured endpoint")
                .add_filter(
                    "Audio and video files",
                    audio_capture::TRANSCRIPTION_EXTENSIONS,
                )
                .add_filter("Finalized recording sessions", &["jsonl"])
                .pick_files()
            else {
                return;
            };
            Some(files)
        } else {
            None
        };
        self.discard_plan();
        self.preview_at = None;
        self.preview_failed = true;
        let config = super::live::batch_transcription_config(view, portable_folder);
        match EndpointSession::start(files.as_deref(), config.as_ref()) {
            Ok(session) => {
                self.log.clear();
                self.endpoint = Some(session);
                self.next = None;
                self.offset = 0;
                set_text(view, LOCAL_REVIEW, "");
                set_text(
                    view,
                    LOCAL_STATUS,
                    "Endpoint session. Read each question and use Send reply.",
                );
            }
            Err(e) => set_text(view, LOCAL_STATUS, &e),
        }
    }

    pub(super) fn command(
        &mut self,
        view: &View,
        id: i32,
        notification: u16,
        portable_folder: &Path,
    ) {
        if (!view.visible(LOCAL_TITLE) && !view.local_live_page()) || !view.visible(id) {
            return;
        }
        if matches!(id, LOCAL_INPUT | LOCAL_OUTPUT) && self.can_edit_paths() {
            if notification == EN_CHANGE as u16 {
                self.selection_changed(view, id, EDIT_IDLE);
                return;
            }
            if notification == EN_KILLFOCUS as u16 {
                self.finish_edit(view);
                self.controls(view);
                return;
            }
        }
        if notification != BN_CLICKED {
            return;
        }
        if id == ENDPOINT_SEND {
            if let Some(worker) = &self.endpoint {
                match worker.send(text(view, ENDPOINT_REPLY)) {
                    Ok(()) => set_text(view, ENDPOINT_REPLY, ""),
                    Err(msg) => set_text(view, LOCAL_STATUS, &msg),
                }
            }
        } else if id == ENDPOINT_CLOSE && self.endpoint.take().is_some() {
            set_text(
                view,
                LOCAL_STATUS,
                "Endpoint session closed. Check the endpoint queue for saved work.",
            );
        } else if id == LOCAL_CANCEL && self.polling {
            self.cancel_requested = true;
            self.check = None;
            set_text(
                view,
                LOCAL_STATUS,
                "Requesting cancellation at the next inference checkpoint...",
            );
        } else if id == LOCAL_MORE && self.endpoint.is_none() {
            self.more = !self.more;
        } else if self.editable()
            || (self.can_edit_paths()
                && matches!(
                    id,
                    LOCAL_INPUT_BROWSE | LOCAL_OUTPUT_BROWSE | LOCAL_OUTPUT_EDIT
                ))
        {
            match id {
                LOCAL_INPUT_BROWSE => {
                    let current = text(view, LOCAL_INPUT);
                    let mut dialog = rfd::FileDialog::new()
                        .set_title("Choose a file to transcribe on this computer")
                        .add_filter(
                            "Audio and video (WAV, MP3, M4A, MP4, FLAC, Opus)",
                            audio_capture::LOCAL_TRANSCRIPTION_EXTENSIONS,
                        );
                    if let Some(dir) = Path::new(&current)
                        .parent()
                        .filter(|p| p.is_dir())
                        .map(Path::to_owned)
                        .or_else(|| std::env::var_os("USERPROFILE").map(PathBuf::from))
                    {
                        dialog = dialog.set_directory(dir);
                    }
                    if let Some(path) = dialog.pick_file() {
                        set_text(view, LOCAL_INPUT, &path.to_string_lossy());
                        self.selection_changed(view, LOCAL_INPUT, Duration::ZERO);
                        self.prepare_selection(view);
                    }
                }
                LOCAL_OUTPUT_EDIT => {
                    self.editing_output = !self.editing_output;
                    if !self.custom_output {
                        let (_, output) = self.selection(view);
                        set_changed(view, LOCAL_OUTPUT, &output);
                    }
                    if !self.editing_output {
                        self.finish_edit(view);
                    }
                }
                LOCAL_OUTPUT_BROWSE => {
                    if let Some(path) = rfd::FileDialog::new()
                        .set_title("Select an existing transcript folder")
                        .pick_folder()
                    {
                        set_text(view, LOCAL_OUTPUT, &path.to_string_lossy());
                        self.selection_changed(view, LOCAL_OUTPUT, Duration::ZERO);
                        self.prepare_selection(view);
                    }
                }
                LOCAL_IMPORT | LOCAL_MODEL_BROWSE | LOCAL_DOWNLOAD
                    if !self.model_ready()
                        && self.model_probe.is_none()
                        && !self.watch_model_setup =>
                {
                    self.setup(view, id)
                }
                LOCAL_RECHECK => self.check_model(view),
                LOCAL_PREVIEW if self.preview_failed && self.can_preview() => {
                    self.start_preview(view)
                }
                LOCAL_APPROVE if self.model_ready() => self.accept(view),
                LOCAL_PREVIOUS => self.fetch(self.offset.saturating_sub(PAGE)),
                LOCAL_NEXT => {
                    if let Some(next) = self.next {
                        self.fetch(next);
                    }
                }
                ENDPOINT_FILES | ENDPOINT_QUEUE => {
                    self.endpoint(view, id == ENDPOINT_FILES, portable_folder)
                }
                _ => {}
            }
        }
        self.controls(view);
    }

    fn update(&mut self, view: &View, reply: Reply) -> Result<(), String> {
        match reply {
            Reply::Reopened(job) => {
                self.discovering = false;
                if let Some(job) = job?
                    && self.preview_at.is_none()
                {
                    self.job = Some(job);
                    self.polling = true;
                    self.check = None;
                    set_text(view, LOCAL_STATUS, "Opening the last local job…");
                } else if self.preview_at.is_none()
                    && self.job.is_none()
                    && !text(view, LOCAL_INPUT).trim().is_empty()
                {
                    self.preview_at = Some(Instant::now());
                }
            }
            Reply::Model(model) => {
                self.report_model(view, model);
            }
            Reply::Preview(result) => match result {
                Ok(plan) => {
                    let (file, output) = self.selection(view);
                    if self.preview_at.is_some() || plan.file != file || plan.output != output {
                        self.retire_plan(plan);
                        if self.preview_at.is_none() {
                            self.changed(view, EDIT_IDLE);
                        }
                    } else {
                        set_text(view, LOCAL_STATUS, &plan.description);
                        self.plan = Some(plan);
                    }
                }
                Err(e) if self.preview_at.is_none() => {
                    self.preview_failed = true;
                    set_text(view, LOCAL_STATUS, &e);
                }
                Err(_) => {}
            },
            Reply::Accepted(job) => {
                self.plan = None; // Keep the grant for status, review and restart.
                self.job = Some(job.clone());
                self.polling = true;
                self.check = None;
                set_text(view, LOCAL_STATUS, "Local job accepted.");
            }
            Reply::Status(reply) => {
                let state = object_field(&reply, "state")?;
                let frames = reply["processed_frames"].as_u64().unwrap_or_default();
                let count = reply["segment_count"].as_u64().unwrap_or_default();
                self.polling =
                    !matches!(state, "completed" | "failed" | "cancelled" | "interrupted");
                if state == "completed" {
                    self.fetch(0);
                } else {
                    let error = reply["error"]
                        .as_str()
                        .or_else(|| reply["error"]["message"].as_str())
                        .unwrap_or("");
                    set_changed(
                        view,
                        LOCAL_STATUS,
                        &format!(
                            "Local job {state}. Processed {} of source audio. {count} segments. {error}",
                            clock(frames / 16_000)
                        ),
                    );
                }
            }
            Reply::Page(page, offset) => {
                self.offset = offset;
                self.next = page["next_offset"].as_u64();
                let content = format_page(&page)?;
                let end = offset + page["segments"].as_array().map_or(0, |s| s.len() as u64);
                let summary = if end == 0 {
                    "No speech segments.".into()
                } else {
                    format!("Showing segments {}–{end}.", offset + 1)
                };
                set_text(view, LOCAL_REVIEW, &content);
                set_text(
                    view,
                    LOCAL_STATUS,
                    &format!(
                        "Completed. {summary}\r\nText: {}\r\nTimed JSON: {}",
                        object_field(&page, "text_path")?,
                        object_field(&page, "json_path")?
                    ),
                );
            }
        }
        Ok(())
    }

    pub(super) fn poll(&mut self, view: &View) {
        if !self.needs_tick() {
            return;
        }
        if let Some(endpoint) = &mut self.endpoint {
            let mut changed = false;
            for part in endpoint.output.try_iter().take(32) {
                self.log.extend(part);
                changed = true;
            }
            if self.log.len() > 65536 {
                self.log.drain(..self.log.len() - 65536);
            }
            if changed {
                let output = String::from_utf8_lossy(&self.log)
                    .replace("\r\n", "\n")
                    .replace('\n', "\r\n");
                set_text(view, LOCAL_REVIEW, &output);
                msg(view, LOCAL_REVIEW, EM_LINESCROLL, 0, i32::MAX as isize);
            } else if let Ok(Some(success)) = endpoint.done() {
                self.endpoint = None;
                set_text(
                    view,
                    LOCAL_STATUS,
                    if success {
                        "Endpoint session finished."
                    } else {
                        "Endpoint worker reported an error. See the details below."
                    },
                );
            }
        }
        if let Some(rx) = &self.busy {
            let reply = match rx.try_recv() {
                Ok(reply) => Some(reply),
                Err(TryRecvError::Disconnected) => Some(if self.previewing {
                    Ok(Reply::Preview(Err(
                        "The worker connection closed. Try again.".into(),
                    )))
                } else {
                    Err("The worker connection closed. Reopen the current job.".into())
                }),
                Err(TryRecvError::Empty) => None,
            };
            if let Some(reply) = reply {
                self.busy = None;
                self.approving = false;
                self.previewing = false;
                if let Err(e) = reply.and_then(|r| self.update(view, r)) {
                    self.polling = false;
                    self.cancel_requested = false;
                    set_text(view, LOCAL_STATUS, &e);
                }
            }
        }
        if self.watch_model_setup && !library_setup::model_job_pending() {
            self.refresh_model(view);
        }
        if let Some(probe) = &self.model_probe {
            let reply = match probe.try_recv() {
                Ok(result) => Some(result),
                Err(TryRecvError::Empty) => None,
                Err(TryRecvError::Disconnected) => {
                    Some(Err("Model status worker stopped before replying.".into()))
                }
            };
            if let Some(result) = reply {
                self.model_probe = None;
                self.report_model(view, result);
            }
        }
        self.start_model_refresh(view);
        if self.polling
            && self.busy.is_none()
            && (self.cancel_requested || self.check.is_none_or(|t| t.elapsed() >= STATUS_PERIOD))
        {
            if let Some(job) = self.job.clone() {
                self.check = Some(Instant::now());
                let action = if std::mem::take(&mut self.cancel_requested) {
                    "cancel"
                } else {
                    "status"
                };
                self.spawn(move || {
                    request(
                        "batch",
                        action,
                        Some(&job.grant),
                        json!({"batch_id":job.batch}),
                    )
                    .map(Reply::Status)
                });
            }
        } else if !self.polling {
            self.cancel_requested = false;
        }
        self.prepare_selection(view);
        self.controls(view);
    }
}

impl Drop for Panel {
    fn drop(&mut self) {
        // Drain an unpublished preview before the GUI process can exit with its grant.
        if self.previewing
            && let Some(rx) = self.busy.take()
            && let Ok(Ok(Reply::Preview(Ok(plan)))) = rx.recv()
        {
            revoke(&plan.grant);
        }
        if let Some(plan) = self.plan.take() {
            revoke(&plan.grant);
        }
        for worker in self.revoking.drain(..) {
            let _ = worker.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn native_review_keeps_source_times_without_starting_playback() {
        let page = json!({"segments":[{"start_ms":30567,"end_ms":32412,"text":" A test. "}]});
        assert_eq!(
            format_page(&page).unwrap(),
            "[00:00:30.567 - 00:00:32.412] A test."
        );
        assert!(format_page(&json!({"segments":[{"text":"untimed"}]})).is_err());
    }
}
