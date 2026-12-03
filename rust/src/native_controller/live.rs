//! Connect the live controls to the shared capture session and separate worker.
use super::*;
use crate::native_live::{Audio, Keep};
use audio_capture::live_wire::{QUALIFIED_LIVE_GATE, QUALIFIED_LIVE_SPEAKERS};
use audio_capture::transcription_config::{FILENAME, TranscriptionConfig, validate_connection};
use std::path::Path;

#[derive(Clone, PartialEq, Eq)]
enum Source {
    Program { pid: u32, created: u64 },
    System { id: String, name: String },
    Microphone { id: String, name: String },
}

#[derive(Clone, PartialEq, Eq)]
pub(super) struct Scope {
    options: LiveOptions,
    // In the same order as the tap and wire labels. A label alone is never identity.
    sources: Vec<(Source, u32)>,
    session: Option<String>,
    keep: Keep,
    recordings: PathBuf,
    monitor: Option<String>,
    monitor_only: bool,
}

impl Scope {
    fn check(&self, current: &Self) -> Result<(), String> {
        if self.sources != current.sources {
            return Err(
                "The approved sources changed. Review the current sources and approve again."
                    .into(),
            );
        }
        if self != current {
            return Err("The approved scope changed. Review and approve a new start.".into());
        }
        Ok(())
    }

    fn recording_started(&mut self, session: &str) {
        // Only this Start's own effects are expected at admission. Never
        // replace the approved sources/options with a new observation.
        self.session.get_or_insert_with(|| session.to_owned());
        self.keep.audio = Audio::Recording;
    }

    fn disclosure(&self, expanded: bool) -> String {
        let mut names = Vec::with_capacity(self.sources.len());
        for (label, (source, _)) in self.options.sources.iter().zip(&self.sources) {
            names.push(match source {
                Source::Program { pid, created } => {
                    let suffix = format!(" (PID {pid})");
                    let label = label.strip_suffix(suffix.as_str()).unwrap_or(label);
                    if expanded {
                        format!("{label} (PID {pid}, created {created}; includes child processes)")
                    } else {
                        format!("{label}{suffix} and its child processes")
                    }
                }
                Source::Microphone { name, id } => {
                    if expanded {
                        format!("Microphone: {name} [{id}]")
                    } else {
                        format!("Microphone: {name}")
                    }
                }
                Source::System { name, id } => {
                    if expanded {
                        format!("System audio: {name} [{id}]")
                    } else {
                        format!("System audio: {name}")
                    }
                }
            });
        }
        let names = if names.is_empty() {
            "None selected".into()
        } else {
            names.join(" · ")
        };
        self.options
            .disclosure(&names, &self.recordings, self.keep, expanded)
    }
}

pub(super) fn editing_local_folder(view: &View) -> bool {
    view.local_live_page() && !checked(view, LIVE_SERVER)
}

// One edit control serves two pages. Its contents are a presentation, not
// the source of truth for portable configs or endpoint batch requests.
#[derive(Default)]
pub(super) struct TranscriptFolders {
    pub(super) portable: PathBuf,
    // A direct local edit wins here until another portable edit or import.
    prefer_local: bool,
}

fn config_from_controls(view: &View, portable_folder: &Path) -> TranscriptionConfig {
    TranscriptionConfig {
        endpoint: text(view, LIVE_ENDPOINT).trim().to_owned(),
        model: text(view, LIVE_MODEL).trim().to_owned(),
        api_key_env: text(view, LIVE_KEY_ENV).trim().to_owned(),
        transcript_output_folder: portable_folder.to_path_buf(),
        request_segment_timestamps: checked(view, LIVE_TIMESTAMPS),
        speech_gating: QUALIFIED_LIVE_GATE && checked(view, LIVE_GATE),
        speaker_labels: QUALIFIED_LIVE_SPEAKERS && checked(view, LIVE_SPEAKERS),
        speaker_adapter_config: PathBuf::from(text(view, LIVE_SPEAKER_CONFIG).trim()),
        ..TranscriptionConfig::default()
    }
}

pub(super) fn batch_transcription_config(
    view: &View,
    portable_folder: &Path,
) -> Option<TranscriptionConfig> {
    let mut config = config_from_controls(view, portable_folder);
    if config.endpoint.is_empty() && config.model.is_empty() && config.api_key_env.is_empty() {
        return None;
    }
    if config.transcript_output_folder.as_os_str().is_empty() {
        config.transcript_output_folder = PathBuf::from(text(view, FOLDER));
    }
    Some(config)
}

impl Controller {
    fn apply_transcription_config(&mut self, view: &View, config: TranscriptionConfig) {
        for (id, value) in [
            (LIVE_ENDPOINT, config.endpoint.as_str()),
            (LIVE_MODEL, config.model.as_str()),
            (LIVE_KEY_ENV, config.api_key_env.as_str()),
            (
                LIVE_SPEAKER_CONFIG,
                config.speaker_adapter_config.to_str().unwrap_or_default(),
            ),
        ] {
            if text(view, id).trim() != value {
                set_text(view, id, value);
            }
        }
        set_checked(view, LIVE_TIMESTAMPS, config.request_segment_timestamps);
        set_checked(view, LIVE_GATE, config.speech_gating);
        set_checked(view, LIVE_SPEAKERS, config.speaker_labels);
        self.choose_transcript_folder(false, config.transcript_output_folder);
        self.sync_transcript_folder(view);
    }

    fn save_transcription_config(&self, view: &View, destination: &Path) -> Result<(), String> {
        let mut config = config_from_controls(view, &self.transcript_folders.portable);
        for path in [
            &mut config.transcript_output_folder,
            &mut config.speaker_adapter_config,
        ] {
            if !path.as_os_str().is_empty() {
                *path = std::path::absolute(&*path).map_err(|error| {
                    format!("Cannot resolve a transcription settings path. {error}")
                })?;
            }
        }
        config.save(destination)
    }
}

fn open_transcript(view: &View, path: &std::path::Path, folder: bool) -> Result<(), String> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::UI::Shell::ShellExecuteW;
    if !path.is_absolute()
        || !path
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("txt"))
    {
        return Err("The worker has not supplied a local text file.".into());
    }
    let target = if folder {
        path.parent()
            .ok_or("The transcript has no output folder.")?
    } else {
        path
    };
    let argument: Vec<_> = target.as_os_str().encode_wide().chain(Some(0)).collect();
    let code = unsafe {
        ShellExecuteW(
            view.hwnd,
            wide("open").as_ptr(),
            argument.as_ptr(),
            ptr::null(),
            ptr::null(),
            1,
        )
    } as isize;
    if code <= 32 {
        Err(format!(
            "Windows could not open the transcript location (code {code})."
        ))
    } else {
        Ok(())
    }
}

impl Controller {
    pub(super) fn transcription_connection_changed(&mut self, view: &View) {
        let endpoint = text(view, LIVE_ENDPOINT);
        let model = text(view, LIVE_MODEL);
        let key_env = text(view, LIVE_KEY_ENV);
        self.live_note =
            if endpoint.trim().is_empty() && model.trim().is_empty() && key_env.trim().is_empty() {
                TRANSCRIPTION_SETUP_NEEDED.into()
            } else {
                match validate_connection(endpoint.trim(), model.trim(), key_env.trim()) {
                    Ok(()) => "Transcription settings configured.".into(),
                    Err(error) => format!("Check Transcription settings. {error}"),
                }
            };
        self.show_live(view);
    }

    pub(super) fn choose_transcript_folder(&mut self, local: bool, folder: PathBuf) {
        if local {
            self.settings.transcript_output_folder = (!folder.as_os_str().is_empty())
                .then(|| std::path::absolute(&folder).unwrap_or(folder));
        } else {
            self.transcript_folders.portable = folder;
        }
        self.transcript_folders.prefer_local = local;
    }

    fn folder_field(&self, local: bool) -> &Path {
        if local && self.transcript_folders.prefer_local {
            self.settings
                .transcript_output_folder
                .as_deref()
                .unwrap_or(Path::new(""))
        } else {
            &self.transcript_folders.portable
        }
    }

    pub(super) fn sync_transcript_folder(&self, view: &View) {
        let folder = self.folder_field(editing_local_folder(view));
        set_changed(view, LIVE_OUTPUT_DIR, &folder.to_string_lossy());
        self.update_live_folder_hint(view);
    }

    pub(super) fn effective_live_folder(&self, local: bool) -> Result<PathBuf, String> {
        let explicit = self.folder_field(local);
        let folder = if explicit.as_os_str().is_empty() {
            self.settings.transcript_output_folder.as_deref()
        } else {
            Some(explicit)
        };
        match folder.filter(|path| !path.as_os_str().is_empty()) {
            Some(path) => std::path::absolute(path)
                .map_err(|e| format!("Cannot resolve the transcript folder: {e}")),
            None => prefs::default_live_transcript_folder(),
        }
    }

    pub(super) fn update_live_folder_hint(&self, view: &View) {
        // A Live fallback is a cue, not an explicit portable/batch setting.
        let hint = match self.effective_live_folder(editing_local_folder(view)) {
            Ok(folder) => wide(&folder.to_string_lossy()),
            Err(_) => wide("Choose a transcript folder"),
        };
        msg(
            view,
            LIVE_OUTPUT_DIR,
            windows_sys::Win32::UI::Controls::EM_SETCUEBANNER,
            1,
            hint.as_ptr() as isize,
        );
    }

    pub(crate) fn set_library_preferences(&mut self, view: &View) -> bool {
        let settings = match audio_capture::library::load() {
            Ok(settings) => settings,
            Err(error) => {
                // An explicit archive override may be valid despite broken user
                // preferences. Surface the error and never infer People/server opt-in.
                set_checked(view, LIVE_PEOPLE, false);
                set_checked(view, LIVE_SERVER, false);
                self.live_note = format!("Library settings could not be read: {error}");
                self.setup_invitation(view, true);
                return true;
            }
        };
        self.restore_startup_choices(view, &settings)
    }

    fn restore_startup_choices(
        &self,
        view: &View,
        settings: &audio_capture::library::LibrarySettings,
    ) -> bool {
        set_checked(view, LIVE_PEOPLE, settings.prefer_people);
        // A saved route preference chooses the destination, never the grant.
        // An installed/imported endpoint alone leaves the fresh default local.
        set_checked(view, LIVE_SERVER, settings.prefer_server);
        self.sync_transcript_folder(view);
        self.setup_invitation(view, !settings.setup_complete);
        !settings.setup_complete
    }

    fn setup_invitation(&self, view: &View, first_run: bool) {
        set_changed(
            view,
            LIVE_LOCAL_HINT,
            if first_run {
                "New here? Open Settings to choose folders and set up local speech or People. Setup never starts capture."
            } else {
                "Choose sources and what to keep. Review where the audio goes, then approve this start."
            },
        );
    }

    pub(crate) fn show_library_setup(&mut self, view: &View) -> Result<(), String> {
        self.drain_library_setup(view);
        if self.session.is_none() && self.live.is_none() {
            self.read_controls(view);
        }
        let draft = self.pending_setup.as_ref();
        let recording = draft
            .and_then(|d| d.recording.as_deref())
            .unwrap_or(&self.settings.folder);
        let server = config_from_controls(view, &self.transcript_folders.portable);
        let server = draft.and_then(|d| d.server.as_ref()).unwrap_or(&server);
        let prefer_server = draft
            .and_then(|d| d.prefer_server)
            .unwrap_or_else(|| checked(view, LIVE_SERVER));
        let prefer_people = draft
            .and_then(|d| d.prefer_people)
            .unwrap_or_else(|| checked(view, LIVE_PEOPLE));
        let shown = self.folder_field(!prefer_server);
        let transcript = draft
            .and_then(|d| d.transcript.as_ref())
            .map(|path| path.as_deref())
            .unwrap_or_else(|| {
                if shown.as_os_str().is_empty() {
                    self.settings.transcript_output_folder.as_deref()
                } else {
                    Some(shown)
                }
            });
        library_setup::open_with_current(
            view.hwnd,
            recording,
            transcript,
            server,
            prefer_people,
            prefer_server,
        )
    }

    pub(super) fn drain_library_setup(&mut self, view: &View) {
        let Some(mut changed) = library_setup::take_applied(view.hwnd) else {
            return;
        };
        // A live command may drain an applied Settings change before its
        // queued library_updated notification reaches the recorder.
        if changed.prefer_people == Some(false)
            && self.catch_up.is_some()
            && !self.catch_up_text_only
            && let Err(error) = self.stop_catch_up_for_settings(view)
        {
            view.show_library_status(&error);
        }
        if changed.server.is_some() {
            // The recorder can keep editing connection fields while modeless
            // Settings is open. Only a deliberate import replaces the whole config.
            let current = self
                .pending_setup
                .as_ref()
                .and_then(|d| d.server.clone())
                .unwrap_or_else(|| config_from_controls(view, &self.transcript_folders.portable));
            changed.server = changed.merge_server_edit(current);
        }
        if let Some(draft) = &mut self.pending_setup {
            if changed.recording.is_some() {
                draft.recording = changed.recording;
            }
            if changed.transcript.is_some() {
                draft.transcript = changed.transcript;
            }
            if changed.server.is_some() {
                draft.server = changed.server;
            }
            if changed.prefer_people.is_some() {
                draft.prefer_people = changed.prefer_people;
            }
            if changed.prefer_server.is_some() {
                draft.prefer_server = changed.prefer_server;
            }
        } else {
            self.pending_setup = Some(changed);
        }
        self.apply_pending_setup(view);
        match audio_capture::library::load() {
            Ok(settings) => self.setup_invitation(view, !settings.setup_complete),
            Err(error) => self.live_note = format!("Library settings need attention: {error}"),
        }
    }

    pub(crate) fn library_updated(&mut self, view: &View, models: bool) {
        self.drain_library_setup(view);
        // Folders or the People preference may have changed what there is to bring in.
        self.catch_up_due = self.archive_target.is_some();
        if models {
            self.local_batch.refresh_model(view);
        }
        self.refresh_live_scope(view);
        self.state_controls(view);
        self.show_status(view);
        self.update_timer(view);
    }

    pub(super) fn apply_pending_setup(&mut self, view: &View) -> bool {
        // An active recorder/worker owns its original settings. Stage new values
        // for the next interval; don't retarget it or overwrite its draft on close.
        if self.live.as_ref().is_some_and(|w| w.started.is_some()) {
            return false;
        }
        let Some(mut changes) = self.pending_setup.take() else {
            return false;
        };
        if changes.server.is_none()
            && changes.prefer_server.is_none()
            && changes.prefer_people.is_none()
            && changes.transcript.is_none()
            && (changes.recording.is_none() || self.session.is_some())
        {
            if changes.recording.is_some() {
                self.pending_setup = Some(changes);
            }
            return false;
        }
        if let Some(server) = changes.server.take() {
            let keep_local = self.transcript_folders.prefer_local
                && self.transcript_folders.portable == server.transcript_output_folder;
            self.apply_transcription_config(view, server);
            if keep_local {
                self.transcript_folders.prefer_local = true;
            }
        }
        if let Some(prefer) = changes.prefer_server.take() {
            set_checked(view, LIVE_SERVER, prefer);
        }
        if let Some(prefer) = changes.prefer_people.take() {
            set_checked(view, LIVE_PEOPLE, prefer);
        }
        if let Some(folder) = changes.transcript.take() {
            let folder = folder.unwrap_or_default();
            self.choose_transcript_folder(false, folder.clone());
            self.choose_transcript_folder(true, folder);
        }
        if self.session.is_none() {
            if let Some(folder) = changes.recording.take() {
                self.settings.folder = folder;
                set_changed(view, FOLDER, &self.settings.folder.to_string_lossy());
            }
        } else if changes.recording.is_some() {
            self.pending_setup = Some(changes);
        }
        self.sync_transcript_folder(view);
        true
    }

    pub(crate) fn load_startup_transcription_config(&mut self, view: &View, exe: &Path) {
        self.apply_startup_config(view, TranscriptionConfig::load_effective_next_to(exe));
    }

    pub(crate) fn apply_startup_config(
        &mut self,
        view: &View,
        result: Result<Option<TranscriptionConfig>, String>,
    ) {
        match result {
            Ok(Some(config)) => {
                self.apply_transcription_config(view, config);
                self.live_note = "Server configuration loaded. Review the recognition route and its destination before approving a start.".into();
            }
            Ok(None) => {}
            Err(error) => {
                self.live_note = format!("Could not load {FILENAME}. {error}");
                view.show_transcription_settings();
            }
        }
    }

    pub(super) fn transcription_config_command(&mut self, view: &View, id: i32) {
        let loading = id == LOAD_LIVE_CONFIG;
        let title = if loading {
            "Load transcription config"
        } else {
            "Save transcription config"
        };
        let mut dialog = rfd::FileDialog::new()
            .set_title(title)
            .add_filter("Transcription config", &["json"]);
        if let Some(folder) = std::env::current_exe()
            .ok()
            .and_then(|exe| exe.parent().map(Path::to_path_buf))
        {
            dialog = dialog.set_directory(folder);
        }
        let path = if loading {
            dialog.pick_file()
        } else {
            dialog.set_file_name(FILENAME).save_file()
        };
        let Some(path) = path else { return };
        let result = if loading {
            TranscriptionConfig::import_shared(&path)
                .map(|config| self.apply_transcription_config(view, config))
        } else {
            self.save_transcription_config(view, &path)
        };
        let file = path
            .file_name()
            .unwrap_or(path.as_os_str())
            .to_string_lossy();
        self.live_note = match result {
            Ok(()) if loading => format!("Loaded transcription config from {file}"),
            Ok(()) => format!("Saved transcription config to {file}"),
            Err(error) => {
                unsafe {
                    MessageBoxW(
                        view.hwnd,
                        wide(&error).as_ptr(),
                        wide(title).as_ptr(),
                        MB_OK | MB_ICONERROR,
                    );
                }
                error
            }
        };
    }

    pub(super) fn show_live(&mut self, view: &View) {
        let reading = self.live_reading.interval();
        let worker = self.live.as_ref().or_else(|| {
            self.finishing
                .iter()
                .rev()
                .find(|w| reading.is_none_or(|id| id == w.interval))
        });
        let (status, interval) = if let Some(worker) = worker {
            (worker.status(), Some(worker.interval.as_str()))
        } else if reading.is_none() || reading == self.last_live_interval.as_deref() {
            (self.last_live.clone(), self.last_live_interval.as_deref())
        } else {
            (LiveStatus::default(), None)
        };
        let saving = self.live.is_none() && worker.is_some();
        let show_hypotheses = !saving
            && !matches!(
                status.state.as_str(),
                "saving" | "complete" | "incomplete" | "cancelled" | "error"
            );
        let mut text = if let Some(worker) = &self.live {
            let state = if worker.started.is_some()
                && matches!(status.state.as_str(), "ready" | "waiting")
            {
                "Starting confirmed sources".to_owned()
            } else if let Some(started) = worker.started {
                format!("Live {}", clock(started.elapsed().as_secs()))
            } else {
                "Waiting for transcription worker".to_owned()
            };
            format!(
                "{state}  |  {}  |  {}",
                worker.options.sources.join(" · "),
                worker.options.destination()
            )
        } else if saving {
            format!("Saving transcript ({})", self.finishing.len())
        } else {
            self.live_note.clone()
        };
        if !saving && !self.finishing.is_empty() {
            text.push_str(&format!(
                "  |  Saving {} earlier transcript(s)",
                self.finishing.len()
            ));
        }
        if !(worker.is_some() && matches!(status.state.as_str(), "complete" | "incomplete"))
            && !status.message.is_empty()
            && !text.contains(&status.message)
        {
            text.push_str("  |  ");
            text.push_str(&status.message);
        }
        self.shown_transcript = if let Some(path) = status.path {
            text.push_str(if status.state == "error" {
                "  |  Recovery text: "
            } else {
                "  |  "
            });
            text.push_str(&path.to_string_lossy());
            Some(path)
        } else if interval != self.last_live_interval.as_deref()
            && let Some(path) = &self.last_live.path
        {
            text.push_str("  |  Previous transcript: ");
            text.push_str(&path.to_string_lossy());
            Some(path.clone())
        } else {
            None
        };
        for (failed_interval, detail) in &self.live_failures {
            if Some(failed_interval.as_str()) != interval {
                text.push_str("\r\nEarlier transcription: ");
                text.push_str(detail);
            }
        }
        if let Some(warning) = &status.archive_warning
            && !text.contains(warning)
        {
            text.push_str("\r\n");
            text.push_str(warning);
        }
        enabled(view, LIVE_OPEN_TEXT, self.shown_transcript.is_some());
        enabled(view, LIVE_OPEN_FOLDER, self.shown_transcript.is_some());
        let first_line = msg(view, LIVE_PREVIEW, EM_GETFIRSTVISIBLELINE, 0, 0) as i32;
        let selection = super::text_selection(view, LIVE_PREVIEW);
        if show_hypotheses && !status.preview.provisional_text().is_empty() {
            text.push_str(
                "  |  Provisional words may change or disappear. Only confirmed text is saved.",
            );
        }
        if selection.is_nonempty() {
            self.live_reading.detach(first_line, selection);
        }
        if self.live_reading.is_reading() {
            text = format!("Reading earlier text  |  {text}");
        }
        set_changed(view, LIVE_STATUS, &text);

        if view.local_live_page() && interval.is_none() && status.preview.text().is_empty() {
            set_changed(
                view,
                LIVE_PREVIEW,
                "Your live transcript will appear here after you start transcription and the selected source speaks.",
            );
            return;
        }

        let presentation = self
            .live_reading
            .present(interval, &status.preview, show_hypotheses);
        match presentation.edit {
            live_reading::Edit::Keep => {}
            live_reading::Edit::Reset | live_reading::Edit::ResetReading(_) => {
                set_text(view, LIVE_PREVIEW, &presentation.text.replace('\n', "\r\n"))
            }
            live_reading::Edit::AppendFrom(start) => {
                let suffix = wide(&presentation.text[start..].replace('\n', "\r\n"));
                msg(
                    view,
                    LIVE_PREVIEW,
                    EM_SETSEL,
                    i32::MAX as usize,
                    i32::MAX as isize,
                );
                msg(
                    view,
                    LIVE_PREVIEW,
                    EM_REPLACESEL,
                    0,
                    suffix.as_ptr() as isize,
                );
            }
        }
        if let live_reading::Edit::ResetReading(limit) = presentation.edit {
            msg(
                view,
                LIVE_PREVIEW,
                EM_SETSEL,
                selection.start.min(limit) as usize,
                selection.end.min(limit) as isize,
            );
            let current = msg(view, LIVE_PREVIEW, EM_GETFIRSTVISIBLELINE, 0, 0);
            if current != first_line as isize {
                msg(
                    view,
                    LIVE_PREVIEW,
                    EM_LINESCROLL,
                    0,
                    first_line as isize - current,
                );
            }
        } else if presentation.edit != live_reading::Edit::Keep {
            msg(
                view,
                LIVE_PREVIEW,
                EM_SETSEL,
                i32::MAX as usize,
                i32::MAX as isize,
            );
            let lines = msg(view, LIVE_PREVIEW, EM_GETLINECOUNT, 0, 0);
            msg(view, LIVE_PREVIEW, EM_LINESCROLL, 0, lines);
            let first_line = msg(view, LIVE_PREVIEW, EM_GETFIRSTVISIBLELINE, 0, 0) as i32;
            self.live_reading.note_follow_position(first_line);
        }
        enabled(
            view,
            JUMP_TO_LIVE,
            !self.closing && self.live_reading.is_reading(),
        );
    }

    fn live_options(
        &self,
        view: &View,
        sources: Vec<String>,
        text: bool,
    ) -> Result<LiveOptions, String> {
        let use_server = checked(view, LIVE_SERVER);
        let transcription = if use_server {
            config_from_controls(view, &self.transcript_folders.portable)
        } else {
            TranscriptionConfig::default()
        };
        Ok(LiveOptions {
            use_server,
            endpoint: transcription.endpoint,
            model: transcription.model,
            key_env: transcription.api_key_env,
            // A recording alone writes no transcript and needs no transcript folder.
            folder: if text {
                self.effective_live_folder(!use_server)?
            } else {
                PathBuf::new()
            },
            sources,
            gate: transcription.speech_gating,
            timestamps: transcription.request_segment_timestamps,
            speaker_config: (QUALIFIED_LIVE_SPEAKERS
                && !transcription.speaker_adapter_config.as_os_str().is_empty())
            .then_some(transcription.speaker_adapter_config),
            speaker_labels: transcription.speaker_labels,
            archive_to: self.archive_target.clone(),
            remember_people: text && checked(view, LIVE_PEOPLE),
        })
    }

    fn snapshot(&self, view: &View, verify: bool) -> Result<(Scope, record::Config), String> {
        // An existing recorder already pinned its inputs, especially its render endpoint.
        let mut config = if self.session.is_some() {
            self.session_config
                .clone()
                .ok_or("Cannot identify the running capture sources.")?
        } else {
            self.selected_config(false)?
        };
        if verify {
            // A native list selection can change before LBN_SELCHANGE is dispatched.
            // Never promote an unread/different control state to an approved route.
            if self.visible.iter().enumerate().any(|(row, &index)| {
                (msg(view, PROCESS_LIST, LB_GETSEL, row, 0) > 0)
                    != self.selected.contains_key(&self.processes[index].pid)
            }) {
                return Err(
                    "Program selection changed. Review the sources and approve again.".into(),
                );
            }
            let selected_matches_capture = config.inputs.iter().all(|(_, input, _)| match input {
                capture::Input::SelectedProcess { pid, created } => {
                    self.selected.get(pid) == Some(created)
                }
                capture::Input::Mic(id) => self.settings.mic.as_ref() == Some(id),
                capture::Input::System | capture::Input::SystemEndpoint(_) => self.settings.system,
                _ => false,
            }) && config.inputs.len()
                == self.selected.len()
                    + usize::from(self.settings.mic.is_some())
                    + usize::from(self.settings.system);
            if !selected_matches_capture {
                return Err("The capturing session and selected sources differ. Review the current sources before starting.".into());
            }
        }
        sources::validate_routes(&mut config.inputs, false, None)?;
        let devices = if verify
            && config.inputs.iter().any(|(_, input, _)| {
                matches!(
                    input,
                    capture::Input::Mic(_) | capture::Input::SystemEndpoint(_)
                )
            }) {
            Some(sources::devices()?)
        } else {
            None
        };
        let mut sources = Vec::with_capacity(config.inputs.len());
        let mut labels = Vec::with_capacity(config.inputs.len());
        for (label, input, gain) in &config.inputs {
            let source = match input {
                capture::Input::SelectedProcess { pid, created } => {
                    if verify && sources::process_identity(*pid).ok() != Some(*created) {
                        return Err(format!(
                            "{label} exited or was replaced. Refresh the sources and approve again."
                        ));
                    }
                    Source::Program {
                        pid: *pid,
                        created: *created,
                    }
                }
                capture::Input::Mic(id) | capture::Input::SystemEndpoint(id) => {
                    let mic = matches!(input, capture::Input::Mic(_));
                    let entries = if let Some((inputs, outputs)) = &devices {
                        if mic { inputs } else { outputs }
                    } else if mic {
                        &self.inputs
                    } else {
                        &self.outputs
                    };
                    let name = entries.iter().find(|(key, _)| key == id);
                    if verify && name.is_none() {
                        return Err(format!(
                            "{label} is unavailable. Select and approve the current device."
                        ));
                    }
                    let name = name.map_or_else(|| id.clone(), |(_, name)| name.clone());
                    if mic {
                        Source::Microphone {
                            id: id.clone(),
                            name,
                        }
                    } else {
                        Source::System {
                            id: id.clone(),
                            name,
                        }
                    }
                }
                _ => {
                    return Err(
                        "The selected source was not resolved. Refresh and select it again.".into(),
                    );
                }
            };
            labels.push(label.clone());
            sources.push((source, gain.to_bits()));
        }
        let keep = Keep {
            text: checked(view, LIVE_TEXT),
            audio: if self.recording() {
                Audio::Recording
            } else if !checked(view, LIVE_AUDIO) {
                Audio::Off
            } else if config.monitor_only {
                Audio::Monitor
            } else {
                Audio::Save
            },
        };
        let options = self.live_options(view, labels, keep.text)?;
        if verify && let Some(target) = &options.archive_to {
            let path = &target.path;
            let meta = std::fs::metadata(path).map_err(|e| {
                format!(
                    "Active library {} is unavailable: {e}. Review Settings.",
                    path.display()
                )
            })?;
            if !meta.is_file() {
                return Err(format!(
                    "Active library {} is no longer a database file.",
                    path.display()
                ));
            }
        }
        let recordings = std::path::absolute(if config.folder.as_os_str().is_empty() {
            Path::new(".")
        } else {
            &config.folder
        })
        .map_err(|e| format!("Cannot resolve the recording folder: {e}"))?;
        Ok((
            Scope {
                options,
                sources,
                recordings,
                session: self.session.as_ref().map(|s| s.session_id().to_owned()),
                keep,
                monitor: config.monitor.clone(),
                monitor_only: config.monitor_only,
            },
            config,
        ))
    }

    fn ready_for(&self, scope: &Scope) -> Result<(), String> {
        if !scope.keep.text {
            // A recording alone needs sources and nothing from transcription.
            return if scope.keep.audio == Audio::Off {
                Err("Choose what to keep: a live transcript, the audio, or both.".into())
            } else if scope.sources.is_empty() {
                Err("Select a program, microphone, or system audio first.".into())
            } else {
                Ok(())
            };
        }
        if scope.monitor_only {
            return Err("Turn off Monitor only before starting transcription.".into());
        }
        if scope.options.remember_people && self.local_batch.people_status() != "ready" {
            return Err(format!(
                "People models: {}. Set up local models in Settings, or uncheck Remember people for text only.",
                self.local_batch.people_status()
            ));
        }
        scope.options.validate()?;
        if scope.options.on_device() && !self.local_batch.model_ready() {
            return Err(
                "English recognition is not ready. Open Settings to check or install it.".into(),
            );
        }
        if scope.options.speaker_labels && scope.options.speaker_config.is_none() {
            return Err("Choose a qualified local speaker configuration first.".into());
        }
        Ok(())
    }

    pub(super) fn capturing(&self) -> bool {
        self.recording() || (self.settings.monitor_only && self.session.is_some())
    }

    fn waiting(&self) -> bool {
        self.live.as_ref().is_some_and(|w| w.started.is_none())
    }

    // Ticked and not running yet: what an approved Start would begin.
    fn additions(&self, view: &View) -> (bool, bool) {
        (
            checked(view, LIVE_TEXT) && self.live.is_none(),
            checked(view, LIVE_AUDIO) && !self.capturing(),
        )
    }

    /// What Stop ends, as (transcription, recording): a waiting start alone, else what
    /// was unticked while running, else everything that runs.
    pub(super) fn stop_plan(&self, view: &View) -> (bool, bool) {
        if self.waiting() {
            return (true, false);
        }
        let (live, capturing) = (self.live.is_some(), self.capturing());
        match (
            live && !checked(view, LIVE_TEXT),
            capturing && !checked(view, LIVE_AUDIO),
        ) {
            (false, false) => (live, capturing),
            unticked => unticked,
        }
    }

    pub(super) fn enable_live_start(&self, view: &View) {
        enabled(
            view,
            LIVE_TOGGLE,
            !self.closing && self.live_grant.is_some(),
        );
        // Stop/cancel never depends on a model, configuration validity or a new checkbox.
        enabled(view, LIVE_STOP, self.live.is_some() || self.capturing());
    }

    pub(super) fn activity_scope_changed(&self) -> bool {
        self.live.is_none()
            && self.visible_scope.as_ref().map_or(
                self.scope_warning.is_none()
                    && (self.session.is_some() || !self.retiring.is_empty()),
                |scope| {
                    scope.session.as_deref()
                        != self.session.as_ref().map(record::Session::session_id)
                        || (scope.keep.audio == Audio::Recording) != self.recording()
                },
            )
    }

    pub(super) fn refresh_live_scope(&mut self, view: &View) {
        if self.live.as_ref().is_some_and(|w| w.started.is_some())
            && self.additions(view) == (false, false)
        {
            if let Some(scope) = &self.interval_scope {
                // The approved interval, with what the recorder is doing now.
                let mut shown = scope.clone();
                shown.keep.audio = if self.recording() {
                    Audio::Recording
                } else {
                    Audio::Off
                };
                if self.visible_scope.as_ref() != Some(&shown) {
                    view.show_scope(&shown.disclosure(self.scope_details));
                    self.visible_scope = Some(shown);
                }
            }
            if self.live_grant.take().is_some() {
                set_checked(view, LIVE_CONSENT, false);
            }
            enabled(view, LIVE_CONSENT, false);
            self.enable_live_start(view);
            return;
        }
        let verify = self.live_grant.is_some()
            && self
                .scope_checked_at
                .is_none_or(|at| at.elapsed().as_secs() >= 1);
        if verify {
            self.scope_checked_at = Some(Instant::now());
        }
        let observed = self.snapshot(view, verify).map(|(s, _)| s);
        let next = observed.as_ref().ok();
        let mut reason = observed
            .as_ref()
            .err()
            .cloned()
            .or_else(|| next.and_then(|s| self.ready_for(s).err()));
        if self.waiting() && (self.interval_scope.as_ref() != next || reason.is_some()) {
            let _ = self.stop_live(); // An unstarted worker has no attached tap.
            self.live_note = "The waiting scope changed. Review it and approve a new start.".into();
        }
        if self.live_grant.is_some() && (self.live_grant.as_ref() != next || reason.is_some()) {
            self.live_grant = None;
            set_checked(view, LIVE_CONSENT, false);
            self.live_note = "Scope changed. Review the current sources and approve again.".into();
        }
        // An approval covers only what it would start.
        let can_approve = self.additions(view) != (false, false)
            && next.is_some()
            && reason.is_none()
            && !self.waiting()
            && !self.closing;
        enabled(view, LIVE_CONSENT, can_approve);
        self.enable_live_start(view);
        if !self.missing.is_empty() {
            let mut note = format!("Not included (unresolved): {}", self.missing.join(", "));
            if let Some(warning) = reason {
                note.push_str("\r\n");
                note.push_str(&warning);
            }
            reason = Some(note);
        }
        if self.visible_scope.as_ref() != next || self.scope_warning != reason {
            let mut summary = match next {
                Some(scope) => scope.disclosure(self.scope_details),
                None => {
                    let text = checked(view, LIVE_TEXT);
                    self.live_options(view, Vec::new(), text)
                        .map(|o| {
                            o.disclosure(
                                &self.scope_summary(),
                                &self.settings.folder,
                                Keep {
                                    text,
                                    audio: if self.recording() {
                                        Audio::Recording
                                    } else if checked(view, LIVE_AUDIO) {
                                        Audio::Save
                                    } else {
                                        Audio::Off
                                    },
                                },
                                self.scope_details,
                            )
                        })
                        .unwrap_or_else(|_| {
                            "Review the sources, library and output folders.".into()
                        })
                }
            };
            if let Some(warning) = &reason {
                summary.push_str(&format!("\r\n{warning}"));
            }
            view.show_scope(&summary);
            self.scope_warning = reason;
        }
        self.visible_scope = observed.ok();
    }

    fn approve_live(&mut self, view: &View) -> Result<(), String> {
        self.drain_library_setup(view);
        self.live_grant = None;
        if !checked(view, LIVE_CONSENT) || self.waiting() || self.closing {
            return Ok(());
        }
        // Compare to what was displayed *before* the click, not just the fresh controls.
        self.read_controls(view);
        let approved = self.snapshot(view, true).and_then(|(scope, _)| {
            self.ready_for(&scope)?;
            if self.visible_scope.as_ref() != Some(&scope) {
                return Err("Scope changed. Review the current sources and approve again.".into());
            }
            Ok(scope)
        });
        match approved {
            Ok(scope) => {
                self.live_grant = Some(scope);
                self.scope_checked_at = Some(Instant::now());
                Ok(())
            }
            Err(error) => {
                set_checked(view, LIVE_CONSENT, false);
                Err(error)
            }
        }
    }

    fn start_approved(&mut self, view: &View) -> Result<(), String> {
        let checked_now = checked(view, LIVE_CONSENT);
        set_checked(view, LIVE_CONSENT, false);
        let mut grant = self
            .live_grant
            .take()
            .filter(|_| checked_now)
            .ok_or("Review and approve this scope before starting.")?;
        let (add_text, add_audio) = self.additions(view);
        if add_text
            && (self.finishing.len() >= 4 || (self.session.is_none() && self.retiring.len() >= 4))
        {
            return Err("Wait for a pending transcript to finish before starting another.".into());
        }
        self.read_controls(view);
        if !self.confirm_source_selection(view) {
            return Ok(());
        }
        self.drain_library_setup(view);
        let (observed, config) = self.snapshot(view, true)?;
        grant.check(&observed)?;
        self.ready_for(&grant)?;
        self.pause_catch_up(view)?;
        // A waiting worker can be cancelled without a trace; a recording cannot.
        let mut worker = if add_text {
            Some(LiveWorker::spawn(grant.options.clone())?)
        } else {
            None
        };
        if add_audio {
            if let Err(error) = self.start_recording(config) {
                if let Some(worker) = &mut worker {
                    worker.cancel_wait();
                    self.live_note =
                        "The recording could not start, so the transcript was not started.".into();
                }
                self.status = error;
                return Ok(());
            }
            if worker.is_some() {
                grant.recording_started(
                    self.session
                        .as_ref()
                        .expect("started recorder")
                        .session_id(),
                );
            }
        }
        if let Some(worker) = worker {
            self.live_reading.begin_interval(worker.interval.clone());
            self.live = Some(worker);
            self.interval_scope = Some(grant);
            self.live_note = "Starting transcription".into();
        }
        Ok(())
    }

    fn stop_requested(&mut self, view: &View) -> Result<(), String> {
        match self.stop_plan(view) {
            (true, true) => self.stop_both(),
            (true, false) => self.stop_live()?,
            (false, true) => self.stop_recording(view),
            (false, false) => {}
        }
        Ok(())
    }

    fn admit_live(&mut self, view: &View) -> Result<(), String> {
        // The worker has not received a Start frame or audio. Recheck *all* effective
        // launch inputs, including OS identity, after its possibly long readiness wait.
        self.drain_library_setup(view);
        self.read_controls(view);
        let (current, config) = self.snapshot(view, true)?;
        self.interval_scope
            .as_ref()
            .ok_or("Transcription start was cancelled.")?
            .check(&current)?;
        self.ready_for(&current)?;
        let worker = self
            .live
            .as_mut()
            .ok_or("Transcription start was cancelled.")?;
        // The worker is ready but has not received any audio or created an interval yet.
        std::fs::create_dir_all(&worker.options.folder).map_err(|e| {
            format!(
                "Cannot create transcript folder {}: {e}",
                worker.options.folder.display()
            )
        })?;
        let tap = worker.tap()?;
        if let Some(session) = &self.session {
            session.attach_live(tap)?;
        } else {
            self.session = Some(record::Session::start_live(config.clone(), tap)?);
            self.session_config = Some(config);
        }
        worker.started = Some(Instant::now());
        if current.options.speaker_labels {
            if let Some(session) = &self.session {
                if let Err(error) = session.set_live_speakers(true) {
                    set_checked(view, LIVE_SPEAKERS, false);
                    self.live_note = format!("Speaker labels unavailable: {error}");
                }
            }
        }
        self.remember_selection();
        Ok(())
    }

    pub(super) fn stop_live(&mut self) -> Result<(), String> {
        let Some(worker) = self.live.as_ref() else {
            return Ok(());
        };
        if worker.started.is_some()
            && let Some(s) = &self.session
            && let Err(error) = s.stop_live()
            && s.transcribing()
        {
            return Err(error);
        }
        let mut worker = self.live.take().expect("live worker");
        self.interval_scope = None;
        self.visible_scope = None;
        if worker.started.is_some() {
            self.finishing.push(worker);
            self.retire_if_stopped();
        } else {
            worker.cancel_wait();
            self.live_note = "Transcription start cancelled.".into();
        }
        Ok(())
    }

    pub(super) fn stop_both(&mut self) {
        let recording = self.recording();
        if let Some(session) = &self.session {
            if let Err(error) = session.stop_both() {
                self.status = error;
                if !session.is_finished()
                    && (session.recording() || session.transcribing() || self.settings.monitor_only)
                {
                    return;
                }
            }
        }
        self.retire_if_stopped();
        if recording {
            self.status = format!("Finishing recording  |  {}", self.settings.folder.display());
        }
        self.recording_started = None;
        self.paused = false;
        self.interval_scope = None;
        self.visible_scope = None;
        if let Some(mut worker) = self.live.take() {
            if worker.started.is_some() {
                self.finishing.push(worker);
            } else {
                worker.cancel_wait();
                self.live_note = "Transcription start cancelled.".into();
            }
        }
    }

    pub(super) fn live_command(&mut self, view: &View, id: i32) {
        let result = match id {
            LIVE_CONSENT => self.approve_live(view),
            LIVE_TEXT | LIVE_AUDIO | LIVE_PEOPLE | LIVE_SERVER => {
                self.sync_transcript_folder(view);
                Ok(())
            }
            LIVE_DETAILS => {
                self.scope_details = !self.scope_details;
                self.visible_scope = None;
                set_changed(
                    view,
                    LIVE_DETAILS,
                    if self.scope_details {
                        "Fewer details"
                    } else {
                        "More details"
                    },
                );
                Ok(())
            }
            JUMP_TO_LIVE => {
                self.live_reading.jump_to_live();
                Ok(())
            }
            LIVE_TOGGLE => self.start_approved(view),
            LIVE_STOP => self.stop_requested(view),
            LIVE_CANCEL_PENDING => self
                .finishing
                .last()
                .map_or(Ok(()), LiveWorker::cancel_drain),
            LIVE_SPEAKERS if !audio_capture::live_wire::QUALIFIED_LIVE_SPEAKERS => {
                set_checked(view, LIVE_SPEAKERS, false);
                Err("Live speaker labels are available only for evaluation. Use offline attribution on a saved recording.".into())
            }
            LIVE_SPEAKERS if self.live.as_ref().is_some_and(|w| w.started.is_some()) => {
                let on = checked(view, LIVE_SPEAKERS);
                if on
                    && self
                        .live
                        .as_ref()
                        .is_none_or(|w| w.options.speaker_config.is_none())
                {
                    set_checked(view, LIVE_SPEAKERS, false);
                    Err("Start a new transcription interval with a local speaker configuration to enable labels.".into())
                } else {
                    self.session
                        .as_ref()
                        .map_or(Ok(()), |s| s.set_live_speakers(on))
                }
            }
            LIVE_OPEN_TEXT | LIVE_OPEN_FOLDER => self
                .shown_transcript
                .as_deref()
                .ok_or_else(|| "No readable transcript is available yet.".to_string())
                .and_then(|path| open_transcript(view, path, id == LIVE_OPEN_FOLDER)),
            _ => Ok(()),
        };
        if let Err(error) = result {
            self.live_note = error.clone();
            if self.live.is_some() || !self.finishing.is_empty() {
                unsafe {
                    MessageBoxW(
                        view.hwnd,
                        wide(&error).as_ptr(),
                        wide("Live transcription").as_ptr(),
                        MB_OK | MB_ICONERROR,
                    );
                }
            }
        }
    }

    pub(super) fn poll_live(&mut self, view: &View) {
        let ended = self.live.as_mut().and_then(LiveWorker::result);
        if let Some(result) = ended {
            let worker = self.live.take().expect("worker with completed status");
            if worker.started.is_some() {
                if let Some(s) = &self.session {
                    let _ = s.stop_live();
                }
            }
            self.interval_scope = None;
            self.visible_scope = None;
            self.refresh_live_scope(view);
            self.set_live_result(worker, result);
        } else if self
            .live
            .as_ref()
            .is_some_and(|w| w.started.is_none() && w.is_ready())
        {
            if let Err(error) = self.admit_live(view) {
                let _ = self.stop_live();
                self.refresh_live_scope(view);
                self.live_note = error;
            }
        } else if self.live.as_ref().is_some_and(|w| w.started.is_some())
            && self.session.as_ref().is_none_or(|s| !s.transcribing())
        {
            self.interval_scope = None;
            self.visible_scope = None;
            self.finishing.push(self.live.take().expect("live worker"));
            self.refresh_live_scope(view);
        }
        let mut index = 0;
        while index < self.finishing.len() {
            if let Some(result) = self.finishing[index].result() {
                let worker = self.finishing.remove(index);
                self.set_live_result(worker, result);
            } else {
                index += 1;
            }
        }
    }

    fn set_live_result(&mut self, worker: LiveWorker, result: Result<LiveStatus, String>) {
        let (status, error) = match result {
            Ok(status) => (status, None),
            Err(error) => (worker.status(), Some(error)),
        };
        self.transcript_completed(worker.interval, status, error);
    }

    pub(super) fn transcript_completed(
        &mut self,
        interval: String,
        mut status: LiveStatus,
        error: Option<String>,
    ) {
        status.preview.clear_hypotheses();
        let (note, failed) = if let Some(error) = error {
            status.state = "error".into();
            status.message = error;
            ("Transcription stopped", true)
        } else {
            match status.state.as_str() {
                "complete" if status.path.is_some() => ("Transcript saved", false),
                "incomplete" => ("Transcript incomplete. Open the text to review gaps.", true),
                "cancelled" => ("Pending transcription cancelled", false),
                _ => ("No saved transcript was confirmed.", true),
            }
        };
        let current = self.live_reading.interval();
        let selected = current.is_none_or(|id| id == interval);
        let keep_latest = !selected && current == self.last_live_interval.as_deref();
        if failed {
            let summary = if status.state == "incomplete" {
                "Transcript incomplete"
            } else {
                note
            };
            let mut detail = format!("{summary}  |  {}", status.message);
            if let Some(path) = &status.path {
                detail.push_str(&format!("  |  Recovery text: {}", path.display()));
                if self.closing {
                    self.close_recovery
                        .get_or_insert_with(|| (interval.clone(), status.clone()));
                }
            }
            if self.closing {
                self.remember_close_error(&detail);
            }
            self.live_failures.push((interval.clone(), detail));
        } else if let Some(warning) = &status.archive_warning {
            self.live_failures
                .push((interval.clone(), format!("Transcript saved | {warning}")));
        }
        if selected {
            self.live_note = note.into();
        }
        if !keep_latest {
            self.last_live_interval = Some(interval);
            self.last_live = status;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::native_window::{JUMP_TO_LIVE, create_view};
    use std::{
        path::PathBuf,
        ptr::{null, null_mut},
    };
    use windows_sys::Win32::{
        Foundation::HWND,
        System::LibraryLoader::GetModuleHandleW,
        UI::WindowsAndMessaging::{CreateWindowExW, DestroyWindow, WS_POPUP},
    };

    struct HiddenWindow(HWND);

    impl Drop for HiddenWindow {
        fn drop(&mut self) {
            unsafe { DestroyWindow(self.0) };
        }
    }

    fn hidden_preview() -> (HiddenWindow, View) {
        unsafe {
            let instance = GetModuleHandleW(null());
            let class = wide("STATIC");
            let hwnd = CreateWindowExW(
                0,
                class.as_ptr(),
                null(),
                WS_POPUP,
                0,
                0,
                420,
                420,
                null_mut(),
                null_mut(),
                instance,
                null(),
            );
            assert!(!hwnd.is_null());
            let window = HiddenWindow(hwnd);
            let view = create_view(hwnd, instance).expect("hidden native test controls");
            view.place(LIVE_PREVIEW, 10, 10, 320, 80);
            view.set_visible(LIVE_PREVIEW, true);
            (window, view)
        }
    }

    fn selected_preview() -> (HiddenWindow, View, Controller) {
        let (window, view) = hidden_preview();
        let mut controller = Controller::for_live_reading_test();
        controller.live_reading.begin_interval("first");
        controller.last_live_interval = Some("first".into());
        controller.last_live.path = Some(PathBuf::from("synthetic.txt"));
        controller.last_live.preview = "🙂 selected text".into();
        controller.show_status(&view);
        msg(&view, LIVE_PREVIEW, EM_SETSEL, 0, 2);
        controller.show_status(&view);
        controller.last_live.preview = "newer text".into();
        controller.show_status(&view);
        assert!(controller.live_reading.is_reading());
        assert_eq!(text(&view, LIVE_PREVIEW), "🙂 selected text");
        assert_eq!(
            text_selection(&view, LIVE_PREVIEW),
            live_reading::Selection { start: 0, end: 2 }
        );
        assert_eq!(controller.live_reading.latest_tail(), "newer text");
        (window, view, controller)
    }

    #[test]
    fn start_both_allows_recording_activity_but_not_a_substituted_system_endpoint() {
        let (_window, view) = hidden_preview();
        let app = Controller::for_live_reading_test();
        let source = |id: &str| {
            (
                Source::System {
                    id: id.into(),
                    name: "Speakers".into(),
                },
                1.0f32.to_bits(),
            )
        };
        let mut approved = Scope {
            options: app
                .live_options(&view, vec!["System audio".into()], true)
                .unwrap(),
            sources: vec![source("render-A")],
            session: None,
            keep: Keep {
                text: true,
                audio: Audio::Save,
            },
            recordings: PathBuf::from(r"C:\Fixture recordings"),
            monitor: None,
            monitor_only: false,
        };
        let mut observed = approved.clone();
        observed.session = Some("new-session".into());
        observed.keep.audio = Audio::Recording;
        approved.recording_started("new-session");
        approved.check(&observed).unwrap();

        observed.sources[0] = source("render-B");
        assert!(
            approved
                .check(&observed)
                .unwrap_err()
                .contains("sources changed")
        );
        observed.sources[0] = source("render-A");
        observed.session = Some("replacement-session".into());
        assert!(approved.check(&observed).is_err());
    }

    #[test]
    fn saved_route_restores_its_destination_but_not_permission_to_start() {
        let (_window, view) = hidden_preview();
        let mut app = Controller::for_live_reading_test();
        let config = TranscriptionConfig {
            endpoint: "http://127.0.0.1:8123/v1".into(),
            model: "fixture".into(),
            transcript_output_folder: PathBuf::from(r"C:\Fixture transcripts"),
            ..Default::default()
        };
        app.apply_transcription_config(&view, config.clone());
        for prefer_server in [false, true] {
            app.restore_startup_choices(
                &view,
                &audio_capture::library::LibrarySettings {
                    prefer_server,
                    prefer_people: true,
                    ..Default::default()
                },
            );
            let options = app
                .live_options(&view, vec!["Fixture".into()], true)
                .unwrap();
            assert_eq!(options.on_device(), !prefer_server);
            assert_eq!(
                options.endpoint,
                if prefer_server {
                    config.endpoint.as_str()
                } else {
                    ""
                }
            );
            assert!(options.remember_people);
            assert!(!checked(&view, LIVE_CONSENT));
            assert!(app.start_approved(&view).is_err());
            assert!(app.live.is_none() && app.session.is_none());
        }
    }

    #[test]
    fn live_folder_choices_and_config_imports_do_not_leak_into_each_others_destinations() {
        let (_window, view) = hidden_preview();
        let mut controller = Controller::for_live_reading_test();
        let saved = Path::new(r"C:\My transcripts");
        let recording = Path::new(r"C:\Recordings");
        set_text(&view, FOLDER, recording.to_str().unwrap());
        let configured = Path::new(r"D:\Configured transcripts");
        let chosen = Path::new(r"C:\Live only");
        controller.settings.transcript_output_folder = Some(saved.into());
        controller.update_live_folder_hint(&view);
        assert!(text(&view, LIVE_OUTPUT_DIR).is_empty());

        let exported = |app: &Controller| {
            let export = std::env::temp_dir().join(format!(
                "ac-live-config-{}.json",
                audio_capture::live_wire::new_interval_id()
            ));
            app.save_transcription_config(&view, &export).unwrap();
            let reloaded = TranscriptionConfig::load(&export);
            std::fs::remove_file(export).unwrap();
            reloaded.unwrap().transcript_output_folder
        };
        let mut config = TranscriptionConfig {
            endpoint: "http://127.0.0.1:8123/v1".into(),
            model: "fixture".into(),
            transcript_output_folder: configured.into(),
            ..TranscriptionConfig::default()
        };
        controller.apply_transcription_config(&view, config.clone());
        let check_live = |app: &Controller, local, expected: &Path| {
            assert_eq!(
                app.effective_live_folder(local).unwrap().as_path(),
                expected
            );
        };
        check_live(&controller, true, configured);
        assert_eq!(
            controller.settings.transcript_output_folder.as_deref(),
            Some(saved)
        );

        // Browse and typing on Live use this branch. Even while its HWND
        // contains the new local path, neither server destination changes.
        set_text(&view, LIVE_OUTPUT_DIR, chosen.to_str().unwrap());
        controller.choose_transcript_folder(true, chosen.into());
        check_live(&controller, true, chosen);
        check_live(&controller, false, configured);
        let portable = &controller.transcript_folders.portable;
        assert_eq!(exported(&controller).as_path(), configured);
        assert_eq!(
            batch_transcription_config(&view, portable)
                .unwrap()
                .transcript_output_folder
                .as_path(),
            configured
        );

        controller.apply_transcription_config(&view, config.clone());
        check_live(&controller, true, configured);
        config.transcript_output_folder = PathBuf::new();
        controller.apply_transcription_config(&view, config);
        assert!(text(&view, LIVE_OUTPUT_DIR).is_empty());
        check_live(&controller, true, chosen);
        assert_eq!(
            controller.settings.transcript_output_folder.as_deref(),
            Some(chosen)
        );
        let portable = &controller.transcript_folders.portable;
        let batch = batch_transcription_config(&view, portable).unwrap();
        assert_eq!(batch.transcript_output_folder.as_path(), recording);

        assert!(exported(&controller).as_os_str().is_empty());

        // With the server route ticked, an explicit edit is portable, not
        // the independently remembered local preference.
        let manual = Path::new(r"D:\Server edit");
        set_checked(&view, LIVE_SERVER, true);
        set_text(&view, LIVE_OUTPUT_DIR, manual.to_str().unwrap());
        controller.command(&view, LIVE_OUTPUT_DIR, EN_CHANGE as u16);
        assert_eq!(controller.transcript_folders.portable.as_path(), manual);
        check_live(&controller, true, manual);
        assert_eq!(
            controller.settings.transcript_output_folder.as_deref(),
            Some(chosen)
        );
        set_text(&view, LIVE_OUTPUT_DIR, "");
        controller.command(&view, LIVE_OUTPUT_DIR, EN_CHANGE as u16);
        check_live(&controller, true, chosen);
    }

    #[test]
    fn latest_stopped_interval_keeps_its_visible_open_target_when_an_older_save_finishes() {
        let (_window, view) = hidden_preview();
        let mut controller = Controller::for_live_reading_test();
        controller.live_reading.begin_interval("new");
        let newest = PathBuf::from(r"C:\Chosen\Transcript-new.txt");
        let earlier = PathBuf::from(r"C:\Other\Transcript-old.partial.txt");
        controller.closing = true;
        controller.transcript_completed(
            "new".into(),
            LiveStatus {
                state: "complete".into(),
                path: Some(newest.clone()),
                ..Default::default()
            },
            None,
        );
        controller.transcript_completed(
            "old".into(),
            LiveStatus {
                path: Some(earlier.clone()),
                ..Default::default()
            },
            Some("Could not publish the earlier transcript".into()),
        );
        controller.show_live(&view);
        let status = text(&view, LIVE_STATUS);
        let (active, warning) = status.split_once("Earlier transcription: ").unwrap();
        assert!(active.contains("Transcript saved") && active.contains(newest.to_str().unwrap()));
        assert!(warning.contains(earlier.to_str().unwrap()));
        assert_eq!(
            controller.shown_transcript.as_deref(),
            Some(newest.as_path())
        );

        let close_error = controller.take_close_error().unwrap();
        assert!(close_error.contains(earlier.to_str().unwrap()));
        controller.show_live(&view);
        let recovery = text(&view, LIVE_STATUS);
        assert!(recovery.contains("Recovery text: "));
        assert!(recovery.contains(earlier.to_str().unwrap()));
        assert!(!recovery.contains("Transcript saved"));
        assert_eq!(
            controller.shown_transcript.as_deref(),
            Some(earlier.as_path())
        );
    }

    #[test]
    fn earlier_failure_stays_visible_in_both_completion_orders_without_redirecting_open() {
        let newest = Path::new(r"C:\Chosen\Transcript-new.txt");
        let earlier = Path::new(r"C:\Other\Transcript-old.partial.txt");
        for late in [false, true] {
            let (_window, view) = hidden_preview();
            let mut controller = Controller::for_live_reading_test();
            let failed = |app: &mut Controller| {
                app.transcript_completed(
                    "old".into(),
                    LiveStatus {
                        path: Some(earlier.into()),
                        ..Default::default()
                    },
                    Some("Earlier disk unavailable".into()),
                );
            };
            controller.live_reading.begin_interval("old");
            if !late {
                failed(&mut controller);
                controller.show_live(&view);
                let selected = text(&view, LIVE_STATUS);
                assert!(!selected.contains("Earlier transcription:"));
                assert!(selected.contains("Earlier disk unavailable"));
                assert_eq!(controller.shown_transcript.as_deref(), Some(earlier));
            }
            controller.live_reading.begin_interval("new");
            controller.transcript_completed(
                "new".into(),
                LiveStatus {
                    state: "complete".into(),
                    path: Some(newest.into()),
                    ..Default::default()
                },
                None,
            );
            if late {
                failed(&mut controller);
            }
            controller.status = "Recording saved".into();
            controller.refresh_live_controls(&view);
            let status = text(&view, LIVE_STATUS);
            assert!(status.contains("Transcript saved"));
            assert!(status.contains(newest.to_str().unwrap()));
            assert!(status.contains("Earlier transcription:"));
            assert!(status.contains("Earlier disk unavailable"));
            assert!(status.contains(earlier.to_str().unwrap()));
            assert_eq!(controller.shown_transcript.as_deref(), Some(newest));
        }
    }

    #[test]
    fn stopped_preview_removes_unsaved_words_without_losing_the_native_selection() {
        let (_window, view) = hidden_preview();
        let mut controller = Controller::for_live_reading_test();
        controller.live_reading.begin_interval("one");
        controller.last_live_interval = Some("one".into());
        controller.last_live = LiveStatus {
            state: "active".into(),
            path: Some(PathBuf::from(r"C:\Library\Transcript-one.txt")),
            preview: "🙂 earlier text".into(),
            ..Default::default()
        };
        controller
            .last_live
            .preview
            .set_hypothesis(&["Microphone".into()], 0, 0, "unsaved words");
        controller.show_live(&view);
        assert!(text(&view, LIVE_PREVIEW).contains("Provisional — Microphone: unsaved words"));
        assert!(text(&view, LIVE_STATUS).contains("Only confirmed text is saved."));
        msg(&view, LIVE_PREVIEW, EM_SETSEL, 0, 2);

        let mut status = controller.last_live.clone();
        status.state = "complete".into();
        status.preview.push("Microphone: final words");
        controller.transcript_completed("one".into(), status, None);
        controller.show_live(&view);
        assert_eq!(text(&view, LIVE_PREVIEW), "🙂 earlier text");
        assert!(!text(&view, LIVE_STATUS).contains("Provisional words"));
        assert_eq!(
            text_selection(&view, LIVE_PREVIEW),
            live_reading::Selection { start: 0, end: 2 }
        );
        assert!(controller.live_reading.is_reading());

        controller.command(&view, JUMP_TO_LIVE, BN_CLICKED);
        assert!(
            text(&view, LIVE_PREVIEW)
                .lines()
                .eq(["🙂 earlier text", "Microphone: final words"])
        );
    }

    #[test]
    fn synthetic_jump_leaves_a_nonempty_native_selection() {
        let (_window, view, mut controller) = selected_preview();
        controller.command(&view, JUMP_TO_LIVE, BN_CLICKED);
        assert_eq!(text(&view, LIVE_PREVIEW), "newer text");
        assert!(!controller.live_reading.is_reading());
        assert!(!text_selection(&view, LIVE_PREVIEW).is_nonempty());
    }

    #[test]
    fn synthetic_new_interval_ignores_previous_native_selection() {
        let (_window, view, mut controller) = selected_preview();
        controller.live_reading.begin_interval("second");
        controller.last_live_interval = Some("second".into());
        controller.last_live.preview = "second interval".into();
        controller.show_status(&view);
        assert_eq!(text(&view, LIVE_PREVIEW), "second interval");
        assert!(!controller.live_reading.is_reading());
        assert!(!text_selection(&view, LIVE_PREVIEW).is_nonempty());
    }

    #[test]
    fn synthetic_refresh_freezes_reading_and_jump_changes_only_the_display() {
        unsafe {
            let (_window, view) = hidden_preview();
            let mut controller = Controller::for_live_reading_test();
            controller
                .live_reading
                .begin_interval("synthetic-interval-1");
            controller.last_live_interval = Some("synthetic-interval-1".into());
            controller.last_live = LiveStatus {
                state: "active".into(),
                path: Some(PathBuf::from("synthetic.txt")),
                preview: (0..40)
                    .map(|line| format!("Synthetic line {line}"))
                    .collect::<Vec<_>>()
                    .join("\n")
                    .into(),
                ..Default::default()
            };
            controller.show_status(&view);
            let original = text(&view, LIVE_PREVIEW);
            assert!(original.contains("Synthetic line 39"));
            let bottom = msg(&view, LIVE_PREVIEW, EM_GETFIRSTVISIBLELINE, 0, 0) as i32;
            assert!(bottom > 0, "the preview should have scrolled to its end");
            msg(&view, LIVE_PREVIEW, EM_LINESCROLL, 0, 40);
            assert_eq!(
                msg(&view, LIVE_PREVIEW, EM_GETFIRSTVISIBLELINE, 0, 0) as i32,
                bottom
            );

            // A programmatic scroll changes the control but does not signal user intent.
            msg(&view, LIVE_PREVIEW, EM_LINESCROLL, 0, -2);
            let manually_positioned = msg(&view, LIVE_PREVIEW, EM_GETFIRSTVISIBLELINE, 0, 0) as i32;
            controller.show_status(&view);
            assert!(!controller.live_reading.is_reading());
            assert_eq!(
                msg(&view, LIVE_PREVIEW, EM_GETFIRSTVISIBLELINE, 0, 0) as i32,
                manually_positioned
            );

            let selected = live_reading::Selection { start: 1, end: 5 };
            msg(
                &view,
                LIVE_PREVIEW,
                EM_SETSEL,
                selected.start as usize,
                selected.end as isize,
            );
            controller.show_status(&view);
            controller.state_controls(&view);
            let frozen_text = text(&view, LIVE_PREVIEW);
            let frozen_line = msg(&view, LIVE_PREVIEW, EM_GETFIRSTVISIBLELINE, 0, 0);
            assert!(controller.live_reading.is_reading());
            assert_ne!(IsWindowEnabled(view.get(JUMP_TO_LIVE)), 0);
            assert!(text(&view, LIVE_STATUS).contains("Reading earlier text"));
            assert_eq!(text_selection(&view, LIVE_PREVIEW), selected);

            let latest = "🙂 synthetic update ".repeat(180);
            controller.last_live.preview = latest.into();
            controller.show_status(&view);
            controller.last_live.state = "complete".into();
            controller.last_live.preview = "final tail from the same interval".into();
            controller.show_status(&view);
            assert_eq!(text(&view, LIVE_PREVIEW), frozen_text);
            assert_eq!(
                msg(&view, LIVE_PREVIEW, EM_GETFIRSTVISIBLELINE, 0, 0),
                frozen_line
            );
            assert_eq!(text_selection(&view, LIVE_PREVIEW), selected);
            assert_eq!(
                controller.live_reading.latest_tail(),
                "final tail from the same interval"
            );

            let had_session = controller.session.is_some();
            let had_worker = controller.live.is_some() || !controller.finishing.is_empty();
            controller.command(&view, JUMP_TO_LIVE, BN_CLICKED);
            assert_eq!(
                text(&view, LIVE_PREVIEW),
                "final tail from the same interval"
            );
            assert!(!controller.live_reading.is_reading());
            assert_eq!(controller.session.is_some(), had_session);
            assert_eq!(
                controller.live.is_some() || !controller.finishing.is_empty(),
                had_worker
            );

            controller.last_live.preview = "later update after jump".into();
            controller.show_status(&view);
            assert_eq!(text(&view, LIVE_PREVIEW), "later update after jump");

            controller
                .live_reading
                .begin_interval("synthetic-interval-2");
            controller.last_live_interval = Some("synthetic-interval-2".into());
            controller.last_live.state = "active".into();
            controller.last_live.preview = "new interval only".into();
            controller.show_status(&view);
            assert_eq!(text(&view, LIVE_PREVIEW), "new interval only");
            assert!(!controller.live_reading.is_reading());
            assert!(controller.close_ready());
        }
    }
}
