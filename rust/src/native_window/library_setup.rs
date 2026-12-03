//! Settings is a recorder page, or a standalone repair window before the recorder opens.
//! Choosing preferences is not permission to record, recognize voices, or send audio.
mod layout;
mod model_job;
pub(crate) use model_job::{ModelReadiness, checked_readiness};

use super::wide;
use audio_capture::{
    library, prefs,
    transcription_config::{
        FILENAME, MAX_ENDPOINT_UNITS, MAX_FIELD_UNITS, MAX_PATH_UNITS, TranscriptionConfig,
    },
};
use raw_window_handle::{
    DisplayHandle, HandleError, HasDisplayHandle, HasWindowHandle, RawWindowHandle,
    Win32WindowHandle, WindowHandle,
};
use std::{
    cell::{Cell, RefCell},
    mem::{size_of, zeroed},
    num::NonZeroIsize,
    path::{Path, PathBuf},
    ptr::{null, null_mut},
    rc::Rc,
};
use windows_sys::Win32::{
    Foundation::{ERROR_CLASS_ALREADY_EXISTS, GetLastError, HWND, LPARAM, LRESULT, RECT, WPARAM},
    Graphics::Gdi::{
        COLOR_BTNFACE, GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromWindow,
    },
    System::LibraryLoader::GetModuleHandleW,
    UI::{
        HiDpi::{GetDpiForSystem, GetDpiForWindow},
        Input::KeyboardAndMouse::{
            EnableWindow, GetFocus, IsWindowEnabled, SetActiveWindow, SetFocus, VK_ESCAPE, VK_F1,
            VK_F5, VK_NEXT, VK_PRIOR, VK_TAB,
        },
        WindowsAndMessaging::*,
    },
};

// Stable native IDs. Body controls are descendants of the scrollable form (299);
// Apply (IDOK=1), Discard (IDCANCEL=2) and the footer are direct window children.
const SUMMARY: i32 = 300;
const ACTIVE: i32 = 301;
const CONFIGURED: i32 = 302;
const EXISTING: i32 = 303;
const CREATE: i32 = 304;
const ARCHIVE_NOTE: i32 = 305;
const RECORDING: i32 = 306;
const BROWSE_RECORDING: i32 = 307;
const TRANSCRIPT: i32 = 308;
const BROWSE_TRANSCRIPT: i32 = 309;
const DEFAULT_TRANSCRIPT: i32 = 310;
const PEOPLE: i32 = 311;
const LOCAL: i32 = 312;
const SERVER: i32 = 313;
const SERVER_TOGGLE: i32 = 314;
const ENDPOINT: i32 = 315;
const SERVER_MODEL: i32 = 316;
const KEY_ENV: i32 = 317;
const IMPORT_CONFIG: i32 = 318;
const SERVER_NOTE: i32 = 319;
const WHISPER: i32 = 320;
const CUE: i32 = 321;
const TIMBRE: i32 = 322;
const FOCUS: i32 = 323;
const MODEL_DIR: i32 = 324;
const MODEL_NOTICE: i32 = 325;
const INSTALL: i32 = 326;
const IMPORT_MODELS: i32 = 327;
const RECHECK: i32 = 328;
const LOCATIONS: i32 = 329;
const SOURCES: i32 = 330;
const FOLDER_NOTE: i32 = 331;
const FOOTER: i32 = 332;
const MODEL_TIMER: usize = 1;
const REFLOW: u32 = WM_APP + 30;
const CLASS: &str = "AudioCaptureLibrarySetup";
pub(crate) const SETUP_APPLIED: u32 = WM_APP + 74;
pub(crate) const SETUP_MODELS: u32 = WM_APP + 75;
/// Sent, not posted, before Apply turns People off or changes the library: the owner stops
/// bringing in earlier recordings and returns 1, or 0 if it could not.
pub(crate) const SETUP_STOP_CATCH_UP: u32 = WM_APP + 76;
const URL_EDIT: u8 = 1;
const MODEL_EDIT: u8 = 2;
const ENV_EDIT: u8 = 4;
const FULL_IMPORT: u8 = 8;

#[derive(Default)]
pub(crate) struct Applied {
    pub(crate) recording: Option<PathBuf>,
    pub(crate) transcript: Option<Option<PathBuf>>,
    pub(crate) server: Option<TranscriptionConfig>,
    pub(crate) prefer_people: Option<bool>,
    pub(crate) prefer_server: Option<bool>,
    server_fields: u8,
}

fn overlay_connection(
    mut current: TranscriptionConfig,
    edited: &TranscriptionConfig,
    mask: u8,
) -> TranscriptionConfig {
    if mask & FULL_IMPORT != 0 {
        return edited.clone();
    }
    if mask & URL_EDIT != 0 {
        current.endpoint.clone_from(&edited.endpoint);
    }
    if mask & MODEL_EDIT != 0 {
        current.model.clone_from(&edited.model);
    }
    if mask & ENV_EDIT != 0 {
        current.api_key_env.clone_from(&edited.api_key_env);
    }
    current
}

impl Applied {
    pub(crate) fn merge_server_edit(
        &self,
        current: TranscriptionConfig,
    ) -> Option<TranscriptionConfig> {
        self.server
            .as_ref()
            .map(|edited| overlay_connection(current, edited, self.server_fields))
    }

    fn changed(&self) -> bool {
        self.recording.is_some()
            || self.transcript.is_some()
            || self.server.is_some()
            || self.prefer_people.is_some()
            || self.prefer_server.is_some()
    }

    fn merge(&mut self, mut next: Self) {
        if let Some(edited) = next.server.take() {
            self.server = Some(match self.server.take() {
                Some(previous) => overlay_connection(previous, &edited, next.server_fields),
                None => edited,
            });
            self.server_fields |= next.server_fields;
        }
        if next.recording.is_some() {
            self.recording = next.recording;
        }
        if next.transcript.is_some() {
            self.transcript = next.transcript;
        }
        if next.prefer_people.is_some() {
            self.prefer_people = next.prefer_people;
        }
        if next.prefer_server.is_some() {
            self.prefer_server = next.prefer_server;
        }
    }
}

struct Current {
    recording: PathBuf,
    transcript: Option<PathBuf>,
    server: TranscriptionConfig,
    prefer_people: bool,
    prefer_server: bool,
}

pub(crate) fn show(owner: HWND) -> Result<(), String> {
    let window = open(owner, None)?;
    if !owner.is_null() {
        return Ok(());
    }
    // Only pre-recorder repair has no parent message pump.
    let mut msg: MSG = unsafe { zeroed() };
    while unsafe { IsWindow(window.hwnd) } != 0 {
        let got = unsafe { GetMessageW(&mut msg, null_mut(), 0, 0) };
        if got <= 0 {
            let error = std::io::Error::last_os_error();
            unsafe { DestroyWindow(window.hwnd) };
            if got == 0 {
                unsafe { PostQuitMessage(msg.wParam as i32) };
                break;
            }
            return Err(format!("Settings message loop stopped: {error}"));
        }
        if !route_message(&msg) {
            unsafe {
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
    }
    Ok(())
}

/// Offline verification of installed assets. The caller runs it on a worker thread.
pub(crate) fn model_readiness() -> Result<ModelReadiness, String> {
    model_job::readiness()
}

/// Observe a Settings job from the same UI thread without starting any work.
pub(crate) fn model_job_pending() -> bool {
    model_job::pending(!OPEN.with_borrow(|open| open.is_some()))
}

pub(crate) fn open_with_current(
    owner: HWND,
    recording: &Path,
    transcript: Option<&Path>,
    server: &TranscriptionConfig,
    prefer_people: bool,
    prefer_server: bool,
) -> Result<(), String> {
    if let Some(window) = for_owner(owner) {
        // Keep the actual controls, including unsaved text and picker choices.
        // Only untouched fields follow changes made elsewhere in the recorder.
        if let Ok(mut panel) = window.panel.try_borrow_mut() {
            panel.refresh_current(recording, transcript, server, prefer_people, prefer_server);
            panel.model_view(model_job::opened());
        }
        return Ok(());
    }
    open(
        owner,
        Some(Current {
            recording: recording.to_owned(),
            transcript: transcript.map(Path::to_owned),
            server: server.clone(),
            prefer_people,
            prefer_server,
        }),
    )
    .map(drop)
}

// FileDialog copies the Win32 value. All six picker calls below are synchronous
// on this window's creating thread and return before the Settings HWND is released.
struct PickerOwner(NonZeroIsize);
impl HasWindowHandle for PickerOwner {
    fn window_handle(&self) -> Result<WindowHandle<'_>, HandleError> {
        Ok(unsafe {
            WindowHandle::borrow_raw(RawWindowHandle::Win32(Win32WindowHandle::new(self.0)))
        })
    }
}
impl HasDisplayHandle for PickerOwner {
    fn display_handle(&self) -> Result<DisplayHandle<'_>, HandleError> {
        Ok(DisplayHandle::windows())
    }
}

enum Selection {
    Existing(PathBuf),
    Create(PathBuf),
}
impl Selection {
    fn path(&self) -> &Path {
        match self {
            Self::Existing(path) | Self::Create(path) => path,
        }
    }
}

struct Panel {
    form: layout::Form,
    base: Current,
    applied: Applied,
    active: Result<PathBuf, String>,
    saved_archive: Option<PathBuf>,
    default_archive: Result<PathBuf, String>,
    default_transcript: Result<PathBuf, String>,
    launch_override: Option<PathBuf>,
    selection: Option<Selection>,
    library_problem: Option<String>,
    shared_config: Result<PathBuf, String>,
    server_origin: String,
    imported: Option<(PathBuf, TranscriptionConfig)>,
    reset_transcript: bool,
}

fn path_text(result: &Result<PathBuf, String>) -> String {
    match result {
        Ok(path) => path.display().to_string(),
        Err(error) => format!("Unavailable: {error}"),
    }
}

fn source_description(
    shared: &Result<PathBuf, String>,
    portable: &Result<PathBuf, String>,
) -> String {
    for (which, location) in [
        ("your settings", shared),
        ("next to Audio Capture", portable),
    ] {
        match location {
            Ok(path) => match path.try_exists() {
                Ok(true) => return format!("{which}: {}", path.display()),
                Ok(false) => continue,
                Err(error) => return format!("could not inspect {}: {error}", path.display()),
            },
            Err(error) => return format!("unavailable: {error}"),
        }
    }
    "no saved server settings".into()
}

impl Panel {
    fn new(form: layout::Form, current: Option<Current>) -> Self {
        let library = library::load();
        let library_problem = library.as_ref().err().cloned();
        let saved_archive = library
            .as_ref()
            .ok()
            .and_then(|settings| settings.archive.clone());
        let setup_complete = library
            .as_ref()
            .is_ok_and(|settings| settings.setup_complete);
        let exe = std::env::current_exe().map_err(|error| error.to_string());
        let portable = exe
            .as_ref()
            .map(|exe| exe.with_file_name(FILENAME))
            .map_err(Clone::clone);
        let shared_config = library::shared_transcription_path();
        let mut server_origin = source_description(&shared_config, &portable);
        let from_recorder = current.is_some();
        let mut prefs_problem = None;
        let base = current.unwrap_or_else(|| {
            let (recording, transcript) = match prefs::load() {
                Ok(settings) => (settings.folder, settings.transcript_output_folder),
                Err(error) => {
                    prefs_problem = Some(error);
                    (PathBuf::new(), None)
                }
            };
            let server = match exe
                .as_ref()
                .map_err(Clone::clone)
                .and_then(|exe| TranscriptionConfig::load_effective_next_to(exe))
            {
                Ok(config) => config.unwrap_or_default(),
                Err(error) => {
                    server_origin = format!("{server_origin} (could not open settings: {error})");
                    TranscriptionConfig::default()
                }
            };
            Current {
                recording,
                transcript,
                server,
                prefer_people: library
                    .as_ref()
                    .is_ok_and(|settings| settings.prefer_people),
                prefer_server: library
                    .as_ref()
                    .is_ok_and(|settings| settings.prefer_server),
            }
        });
        let mut panel = Self {
            form,
            base,
            applied: Applied::default(),
            active: library::archive_path(),
            saved_archive,
            default_archive: library::default_path(),
            default_transcript: prefs::default_live_transcript_folder(),
            launch_override: std::env::var_os("AUDIO_CAPTURE_ARCHIVE").map(PathBuf::from),
            selection: None,
            library_problem,
            shared_config,
            server_origin,
            imported: None,
            reset_transcript: false,
        };
        let source = if from_recorder {
            "These are the folders currently selected in Audio Capture."
        } else {
            "These are your saved folders."
        };
        let transcript_source = if panel.base.transcript.is_some() {
            "Transcripts go to the folder you chose."
        } else {
            "Transcripts go to your default folder."
        };
        let folder_note = format!(
            "{source} {transcript_source} Clear a field and choose Apply to use its default folder.{}",
            prefs_problem.map_or_else(String::new, |error| format!(
                " Could not load saved recording preferences: {error}"
            ))
        );
        panel.form.caption(FOLDER_NOTE, &folder_note);
        panel.form.set_path(RECORDING, &panel.base.recording);
        panel.show_transcript_path();
        panel.form.check(PEOPLE, panel.base.prefer_people);
        panel.form.select_route(panel.base.prefer_server);
        panel.connection_fields();
        panel.archive_fields();
        panel.summary();
        if !setup_complete {
            panel
                .form
                .caption(FOOTER, "Choose Apply to finish setting up.");
        }
        panel
    }

    fn refresh_current(
        &mut self,
        recording: &Path,
        transcript: Option<&Path>,
        server: &TranscriptionConfig,
        prefer_people: bool,
        prefer_server: bool,
    ) {
        if recording != self.base.recording {
            if self.form.path(RECORDING) == self.base.recording {
                self.form.set_path(RECORDING, recording);
            }
            self.base.recording = recording.to_owned();
        }
        if transcript != self.base.transcript.as_deref() {
            let displayed = self
                .base
                .transcript
                .as_deref()
                .or_else(|| self.default_transcript.as_deref().ok())
                .unwrap_or(Path::new(""));
            let untouched = !self.reset_transcript && self.form.path(TRANSCRIPT) == displayed;
            self.base.transcript = transcript.map(Path::to_owned);
            if untouched {
                self.show_transcript_path();
            }
        }
        if server != &self.base.server {
            if self.imported.is_none() {
                for (id, before, after) in [
                    (ENDPOINT, &self.base.server.endpoint, &server.endpoint),
                    (SERVER_MODEL, &self.base.server.model, &server.model),
                    (KEY_ENV, &self.base.server.api_key_env, &server.api_key_env),
                ] {
                    if before != after && self.form.units(id).into_iter().eq(before.encode_utf16())
                    {
                        self.form.caption(id, after);
                    }
                }
            }
            self.base.server.clone_from(server);
        }
        if prefer_people != self.base.prefer_people {
            if self.form.checked(PEOPLE) == self.base.prefer_people {
                self.form.check(PEOPLE, prefer_people);
            }
            self.base.prefer_people = prefer_people;
        }
        if prefer_server != self.base.prefer_server {
            if self.form.checked(SERVER) == self.base.prefer_server {
                self.form.select_route(prefer_server);
            }
            self.base.prefer_server = prefer_server;
        }
        self.summary();
    }

    fn settings_locations(&mut self) {
        let source = match prefs::settings_source() {
            Ok(Some(path)) => path.display().to_string(),
            Ok(None) => "default folders (no saved settings)".into(),
            Err(error) => format!("Unavailable: {error}"),
        };
        self.form.caption(SOURCES, &format!("Folders read from: {source}\r\nFolders saved to: {}\r\nLibrary and new session choices saved to: {}\r\nServer settings read from: {}\r\nServer settings saved to: {}",
            path_text(&prefs::settings_path()), path_text(&library::config_path()), self.server_origin, path_text(&self.shared_config)));
    }

    fn summary(&mut self) {
        let route = if self.form.checked(SERVER) {
            "your server"
        } else {
            "this computer"
        };
        let people = if self.form.checked(PEOPLE) {
            "on after you approve it for that session"
        } else {
            "off by default"
        };
        self.form.caption(SUMMARY, &format!("Transcription: {route}. Voice recognition: {people}. Nothing in Settings starts a recording or approves a session."));
    }

    fn archive_fields(&mut self) {
        if self.form.owner.is_null() {
            self.form.caption(ACTIVE, "No library is open.");
        } else {
            match &self.active {
                Ok(path) => self.form.set_path(ACTIVE, path),
                Err(error) => self.form.caption(
                    ACTIVE,
                    &format!("This library could not be opened: {error}"),
                ),
            }
        }
        let saved = self
            .selection
            .as_ref()
            .map(Selection::path)
            .or(self.saved_archive.as_deref());
        let configured = saved.or_else(|| {
            self.library_problem
                .is_none()
                .then(|| self.default_archive.as_deref().ok())
                .flatten()
        });
        match configured {
            Some(path) => self.form.set_path(CONFIGURED, path),
            None if self.library_problem.is_some() => self
                .form
                .caption(CONFIGURED, "Your saved library choice could not be read"),
            None => self
                .form
                .caption(CONFIGURED, &path_text(&self.default_archive)),
        }
        let mut note = match &self.selection {
            Some(Selection::Create(_)) => {
                "Choose Apply to create an empty library here. No existing file will be replaced."
                    .to_owned()
            }
            Some(Selection::Existing(_)) => {
                "Choose Apply to save this library choice. Its contents will not be copied."
                    .to_owned()
            }
            None if self.library_problem.is_some() => {
                "Choose a library to repair your saved choice.".to_owned()
            }
            None if self.saved_archive.is_some() => "You chose the library shown above.".to_owned(),
            None => "Audio Capture will use your default library.".to_owned(),
        };
        if let Some(path) = &self.launch_override {
            note.push_str(&format!(" This start used a library chosen at launch: {}. Restart without that choice to use your saved library.", path.display()));
        } else if self.form.owner.is_null() {
            note.push_str(
                " After applying your choice, close Settings to try opening the library again.",
            );
        } else if self.active.as_deref().ok() != configured || self.selection.is_some() {
            note.push_str(" Your current library stays open until you restart Audio Capture.");
        } else {
            note.push_str(" Changing your library takes effect after you restart Audio Capture.");
        }
        if let Some(error) = &self.library_problem {
            note.push_str(&format!(" Your saved settings could not be read: {error}"));
        }
        self.form.caption(ARCHIVE_NOTE, &note);
    }

    fn show_transcript_path(&self) {
        let path = self
            .base
            .transcript
            .as_deref()
            .or_else(|| self.default_transcript.as_deref().ok());
        self.form
            .set_path(TRANSCRIPT, path.unwrap_or(Path::new("")));
    }

    fn connection_fields(&mut self) {
        let (source, config) = self
            .imported
            .as_ref()
            .map_or((None, &self.base.server), |(path, config)| {
                (Some(path), config)
            });
        self.form.caption(ENDPOINT, &config.endpoint);
        self.form.caption(SERVER_MODEL, &config.model);
        self.form.caption(KEY_ENV, &config.api_key_env);
        let origin = source.map_or_else(
            || format!("Saved connection: {}.", self.server_origin),
            |path| {
                let folder = if config.transcript_output_folder.as_os_str().is_empty() {
                    "not set".into()
                } else {
                    config.transcript_output_folder.display().to_string()
                };
                format!(
                    "Not yet applied: settings from {}. Transcript folder in that file: {folder}.",
                    path.display()
                )
            },
        );
        self.form.caption(SERVER_NOTE, &format!("{origin} Apply saves these settings to {}. Only the name of a variable is saved, never the key itself. Audio Capture does not read the key or contact the server here.", path_text(&self.shared_config)));
    }

    fn picker(&self, title: &str, initial_dir: Option<&Path>) -> rfd::FileDialog {
        let owner = PickerOwner(
            NonZeroIsize::new(self.form.dialog_owner() as isize)
                .expect("a Settings picker has a live window"),
        );
        let picker = rfd::FileDialog::new().set_parent(&owner).set_title(title);
        let dir = initial_dir
            .filter(|path| path.is_absolute() && path.is_dir())
            .map(Path::to_owned)
            .or_else(|| {
                ["LOCALAPPDATA", "USERPROFILE"]
                    .into_iter()
                    .filter_map(std::env::var_os)
                    .map(PathBuf::from)
                    .find(|path| path.is_absolute() && path.is_dir())
            });
        match dir {
            Some(path) => picker.set_directory(path),
            None => picker,
        }
    }

    fn archive_picker(&mut self, create: bool) -> Result<(), String> {
        let path = self.form.path(CONFIGURED);
        let title = if create {
            "Create a new library (never replaces an existing file)"
        } else {
            "Choose an existing library"
        };
        let picker = self
            .picker(title, path.parent())
            .add_filter("Audio Capture library", &["db", "sqlite", "sqlite3"])
            .add_filter("All files", &["*"]);
        let chosen = if create {
            picker.set_file_name("library.db").save_file()
        } else {
            picker.pick_file()
        };
        let Some(path) = chosen else { return Ok(()) };
        library::validate_archive_destination(&path)?;
        self.selection = Some(if create {
            if path
                .try_exists()
                .map_err(|error| format!("Cannot inspect {}: {error}", path.display()))?
            {
                return Err("That file already exists. Choose an existing library to use it, or choose a different name. Nothing was replaced.".into());
            }
            Selection::Create(path)
        } else {
            library::probe_archive(&path)?;
            Selection::Existing(path)
        });
        self.archive_fields();
        self.form
            .caption(FOOTER, "Choose Apply to save this library choice.");
        Ok(())
    }

    fn set_server_open(&mut self, yes: bool) {
        self.form.server_open = yes;
        self.form.caption(
            SERVER_TOGGLE,
            if yes {
                "Hide server settings"
            } else {
                "Show server settings"
            },
        );
    }

    fn model_view(&mut self, view: model_job::View) {
        let focus = unsafe { GetFocus() };
        let moving_focus = ((view.busy || view.install.is_none())
            && focus == self.form.control(INSTALL))
            || (view.busy
                && [IMPORT_MODELS, RECHECK]
                    .iter()
                    .any(|id| self.form.control(*id) == focus));
        let focus_was_visible = self.form.row_in_view(focus);
        for (id, text) in [WHISPER, CUE, TIMBRE, FOCUS].into_iter().zip(&view.rows) {
            self.form.caption(id, text);
        }
        self.form
            .caption(MODEL_DIR, &view.directories.replace('\n', "\r\n"));
        self.form
            .caption(MODEL_NOTICE, &view.notice.replace('\n', "\r\n"));
        self.form
            .caption(INSTALL, view.install.as_deref().unwrap_or(""));
        for id in [INSTALL, IMPORT_MODELS, RECHECK] {
            unsafe { EnableWindow(self.form.control(id), i32::from(!view.busy)) };
        }
        unsafe {
            if view.busy {
                SetTimer(self.form.hwnd, MODEL_TIMER, 150, None);
            } else {
                KillTimer(self.form.hwnd, MODEL_TIMER);
            }
        }
        if unsafe { IsWindowVisible(self.form.hwnd) } != 0 {
            self.form.layout();
            if moving_focus {
                self.form.focus(if view.busy { MODEL_DIR } else { RECHECK });
            } else if focus_was_visible {
                self.form.reveal(focus);
            }
            self.form.announce(MODEL_NOTICE);
        }
        notify_owner(self.form.owner, SETUP_MODELS);
    }

    fn command(&mut self, id: i32) -> Result<(), String> {
        match id {
            EXISTING | CREATE => self.archive_picker(id == CREATE)?,
            BROWSE_RECORDING | BROWSE_TRANSCRIPT => {
                let recording = id == BROWSE_RECORDING;
                let dest = if recording { RECORDING } else { TRANSCRIPT };
                let initial = self.form.path(dest);
                if let Some(path) = self
                    .picker(
                        if recording {
                            "Choose recordings folder"
                        } else {
                            "Choose transcripts folder"
                        },
                        Some(&initial),
                    )
                    .pick_folder()
                {
                    self.form.set_path(dest, &path);
                    if !recording {
                        self.reset_transcript = false;
                    }
                    self.form
                        .caption(FOLDER_NOTE, "Choose Apply to save your folder changes.");
                }
            }
            DEFAULT_TRANSCRIPT => {
                let path = self.default_transcript.as_ref().map_err(Clone::clone)?;
                self.form.set_path(TRANSCRIPT, path);
                self.reset_transcript = true;
                self.form.caption(
                    FOLDER_NOTE,
                    "Choose Apply to use your default transcript folder.",
                );
            }
            LOCAL | SERVER => {
                self.form.select_route(id == SERVER);
                self.summary();
                if id == SERVER && self.form.units(ENDPOINT).is_empty() {
                    self.set_server_open(true);
                }
            }
            PEOPLE => self.summary(),
            SERVER_TOGGLE => self.set_server_open(!self.form.server_open),
            LOCATIONS => {
                self.form.locations_open = !self.form.locations_open;
                if self.form.locations_open {
                    self.settings_locations();
                }
                self.form.caption(
                    LOCATIONS,
                    if self.form.locations_open {
                        "Hide settings locations"
                    } else {
                        "Show settings locations"
                    },
                );
            }
            IMPORT_CONFIG => {
                let dir = self.shared_config.as_deref().ok().and_then(Path::parent);
                if let Some(path) = self
                    .picker("Import server settings", dir)
                    .add_filter("Server settings", &["json"])
                    .pick_file()
                {
                    // load resolves paths against the chosen file; only Apply writes the per-user copy.
                    let config = TranscriptionConfig::load(&path)?;
                    self.imported = Some((path, config));
                    self.connection_fields();
                    self.form
                        .caption(FOOTER, "Choose Apply to save the imported settings.");
                }
            }
            INSTALL => {
                self.model_view(model_job::install());
                return Ok(());
            }
            RECHECK => {
                self.model_view(model_job::recheck());
                return Ok(());
            }
            IMPORT_MODELS => {
                if let Some(folder) = self.picker("Import local model folder", None).pick_folder() {
                    self.model_view(model_job::import(folder));
                }
                return Ok(());
            }
            IDOK => self.apply()?,
            _ => return Ok(()),
        }
        self.form.layout();
        self.form.reveal(unsafe { GetFocus() });
        Ok(())
    }

    fn config_change(
        &mut self,
        activate_server: bool,
    ) -> Result<Option<(TranscriptionConfig, u8)>, String> {
        let mut candidate = self
            .imported
            .as_ref()
            .map_or(&self.base.server, |(_, config)| config)
            .clone();
        for (id, field) in [
            (ENDPOINT, &mut candidate.endpoint),
            (SERVER_MODEL, &mut candidate.model),
            (KEY_ENV, &mut candidate.api_key_env),
        ] {
            let value = String::from_utf16(&self.form.units(id))
                .map_err(|_| "A server field contains invalid Unicode.".to_owned())?;
            if *field != value {
                *field = value.trim().to_owned();
            }
        }
        let initial = &self.base.server;
        let mask = if self.imported.is_some() {
            FULL_IMPORT
        } else {
            u8::from(candidate.endpoint != initial.endpoint) * URL_EDIT
                | u8::from(candidate.model != initial.model) * MODEL_EDIT
                | u8::from(candidate.api_key_env != initial.api_key_env) * ENV_EDIT
        };
        if mask == 0 && !activate_server {
            return Ok(None);
        }
        if let Err(error) = candidate.validate() {
            self.set_server_open(true);
            self.form.layout();
            self.form.focus(if candidate.endpoint.is_empty() {
                ENDPOINT
            } else if candidate.model.is_empty() {
                SERVER_MODEL
            } else {
                ENDPOINT
            });
            return Err(error);
        }
        // Values already loaded from a file are absolute. Recorder fields may be
        // relative to the current process, never to the destination of this save.
        for path in [
            &mut candidate.transcript_output_folder,
            &mut candidate.speaker_adapter_config,
        ] {
            if !path.as_os_str().is_empty() && !path.is_absolute() {
                *path = std::path::absolute(&*path).map_err(|error| {
                    format!("Cannot find the full path in the server settings: {error}")
                })?;
            }
        }
        Ok(Some((candidate, mask)))
    }

    fn folder_changes(&self) -> Result<(Option<PathBuf>, Option<Option<PathBuf>>), String> {
        let recording = self.form.path(RECORDING);
        let recording = if recording == self.base.recording {
            None
        } else {
            let recording = if recording.as_os_str().is_empty() {
                prefs::Settings::historical_defaults().folder
            } else {
                recording
            };
            Some(
                std::path::absolute(&recording)
                    .map_err(|error| format!("Cannot resolve the recordings folder: {error}"))?,
            )
        };
        let transcript = self.form.path(TRANSCRIPT);
        let default = self.default_transcript.as_deref().ok();
        let original = self
            .base
            .transcript
            .as_deref()
            .or(default)
            .unwrap_or(Path::new(""));
        let desired = if transcript.as_os_str().is_empty()
            || (self.reset_transcript && default == Some(transcript.as_path()))
        {
            None
        } else if original == transcript {
            self.base.transcript.clone()
        } else {
            Some(
                std::path::absolute(transcript)
                    .map_err(|error| format!("Cannot resolve the transcript folder: {error}"))?,
            )
        };
        if desired.is_none() && desired != self.base.transcript {
            self.default_transcript.as_ref().map_err(Clone::clone)?;
        }
        Ok((
            recording,
            (desired != self.base.transcript).then_some(desired),
        ))
    }

    fn confirm_repair(&self, location: &str, error: &str) -> bool {
        let message = format!(
            "These settings cannot be read:\n{location}\n\n{error}\n\nReplace this settings file with the choices shown? No library, recording or transcript will be removed."
        );
        unsafe {
            MessageBoxW(
                self.form.dialog_owner(),
                wide(&message).as_ptr(),
                wide("Replace unreadable settings?").as_ptr(),
                MB_YESNO | MB_ICONWARNING | MB_DEFBUTTON2,
            ) == IDYES
        }
    }

    fn apply(&mut self) -> Result<(), String> {
        // Preflight the whole Apply before reserving a filename or writing even
        // an unrelated preference. The independent writers also guard their own
        // destinations at commit time.
        library::validate_settings_destinations()?;
        let stored = library::load();
        let configured = self
            .selection
            .as_ref()
            .map(Selection::path)
            .or_else(|| match &stored {
                Ok(settings) => settings.archive.as_deref(),
                Err(_) => self.saved_archive.as_deref(),
            });
        let launch = self
            .launch_override
            .as_deref()
            .filter(|path| !path.as_os_str().is_empty())
            .map(std::path::absolute)
            .transpose()
            .map_err(|error| format!("Cannot find the library selected at startup: {error}"))?;
        let archives = [configured, self.active.as_deref().ok(), launch.as_deref()];
        for (index, path) in archives.iter().copied().enumerate() {
            if let Some(path) = path
                && !archives[..index].contains(&Some(path))
            {
                library::validate_archive_destination(path)?;
            }
        }
        let people = self.form.checked(PEOPLE);
        let server = self.form.checked(SERVER);
        // Earlier recordings must not keep adding voices, or reach a library that is
        // no longer chosen, after this Apply reports success.
        if ((self.base.prefer_people && !people) || self.selection.is_some())
            && !self.form.owner.is_null()
            && unsafe { SendMessageW(self.form.owner, SETUP_STOP_CATCH_UP, 0, 0) } == 0
        {
            return Err(
                "Earlier recordings are still being brought in and could not be paused. Nothing was saved. Choose Apply again."
                    .into(),
            );
        }
        let config = self.config_change(server && !self.base.prefer_server)?;
        let (recording, transcript) = self.folder_changes()?;
        let mut folders = if recording.is_some() || transcript.is_some() {
            Some(prefs::load()?)
        } else {
            None
        };
        if let Some(folders) = folders.as_mut() {
            if let Some(path) = &recording {
                folders.folder = path.clone();
            }
            if let Some(path) = &transcript {
                folders.transcript_output_folder = path.clone();
            }
        }
        let mut settings = match stored {
            Ok(settings) => Some(settings),
            Err(error) if self.selection.is_none() => {
                // An unreadable archive choice must not silently become the
                // default, nor prevent a separate folder or connection save.
                self.library_problem = Some(error);
                None
            }
            Err(error) => {
                if !self.confirm_repair(&path_text(&library::config_path()), &error) {
                    return Ok(());
                }
                Some(library::LibrarySettings {
                    archive: None,
                    setup_complete: false,
                    prefer_people: people,
                    prefer_server: server,
                })
            }
        };
        let mut save_library = false;
        if let Some(settings) = &mut settings {
            save_library = !settings.setup_complete;
            if self.base.prefer_people != people {
                settings.prefer_people = people;
                save_library = true;
            }
            if self.base.prefer_server != server {
                settings.prefer_server = server;
                save_library = true;
            }
            if let Some(choice) = &self.selection {
                settings.archive = Some(choice.path().to_owned());
                save_library = true;
            }
            settings.setup_complete = true;
        }
        if save_library
            && !matches!(self.selection.as_ref(), Some(Selection::Create(_)))
            && let Some(path) = settings
                .as_ref()
                .and_then(|settings| settings.archive.as_deref())
        {
            // An existing choice may have disappeared since the picker. Never
            // create a replacement or partially apply the other fields for it.
            library::probe_archive(path)?;
        }
        let config = if let Some((shown, mask)) = config {
            let persisted = match TranscriptionConfig::load_shared() {
                Ok(Some(_)) if mask == 0 => None,
                Ok(Some(latest)) => Some(overlay_connection(latest, &shown, mask)),
                Ok(None) => Some(shown.clone()),
                Err(error) => {
                    if !self.confirm_repair(&path_text(&self.shared_config), &error) {
                        return Ok(());
                    }
                    Some(shown.clone())
                }
            };
            if let Some(value) = &persisted {
                value.validate()?;
            }
            persisted.map(|value| (shown, mask, value))
        } else {
            None
        };
        // The legacy profile, shared server config and library settings are
        // independent files. Report any successful writes if a later one fails.
        let mut written = [""; 3];
        let write_error = |error: String, written: &[&str; 3]| {
            let parts: Vec<_> = written
                .iter()
                .copied()
                .filter(|part| !part.is_empty())
                .collect();
            if parts.is_empty() {
                error
            } else {
                format!(
                    "{error}\n\nAlready saved: {}. Correct the issue and Apply to retry the remaining changes.",
                    parts.join(", ")
                )
            }
        };
        if let Some(Selection::Create(path)) = &self.selection {
            library::create_archive(path)?;
            written[0] = "new empty library";
            // If a later independent preferences write fails, retry selection,
            // never try to recreate or delete the already-created database.
            self.selection = Some(Selection::Existing(path.clone()));
            self.archive_fields();
        }
        if let Some((shown, mask, persisted)) = config {
            persisted
                .save_shared()
                .map_err(|error| write_error(error, &written))?;
            written[1] = "server settings";
            if mask != 0 {
                self.applied.server = Some(shown.clone());
                self.applied.server_fields = mask;
            }
            self.base.server = shown;
            self.imported = None;
            self.server_origin = path_text(&self.shared_config);
            self.connection_fields();
        }
        if let Some(folders) = folders {
            prefs::save(&folders).map_err(|error| write_error(error, &written))?;
            written[2] = "recording and transcript folders";
            if let Some(path) = recording {
                self.form.set_path(RECORDING, &path);
                self.base.recording = path.clone();
                self.applied.recording = Some(path);
            }
            if let Some(path) = transcript {
                self.base.transcript = path.clone();
                self.applied.transcript = Some(path);
                self.reset_transcript = false;
                self.show_transcript_path();
            }
            self.form.caption(
                FOLDER_NOTE,
                if self.base.transcript.is_some() {
                    "Folders saved. Transcripts go to the folder you chose."
                } else {
                    "Folders saved. Transcripts go to your default folder."
                },
            );
        }
        let Some(settings) = settings else {
            self.archive_fields();
            if self.form.locations_open {
                self.settings_locations();
            }
            if self.base.prefer_people != people
                || self.base.prefer_server != server
                || written.iter().all(|part| part.is_empty())
            {
                return Err(write_error(
                    format!(
                        "{} Choose an existing library or create a new one to repair your saved choice.",
                        self.library_problem.as_deref().unwrap_or_default()
                    ),
                    &written,
                ));
            }
            self.form
                .caption(FOOTER, "Saved. Library still needs repair.");
            self.form.announce(FOOTER);
            return Ok(());
        };
        if save_library {
            library::save(&settings).map_err(|error| write_error(error, &written))?;
        }
        if self.base.prefer_people != people {
            self.applied.prefer_people = Some(people);
            self.base.prefer_people = people;
        }
        if self.base.prefer_server != server {
            self.applied.prefer_server = Some(server);
            self.base.prefer_server = server;
        }
        let selected_archive = self.selection.take().is_some();
        self.saved_archive = settings.archive;
        self.library_problem = None;
        self.archive_fields();
        self.summary();
        if self.form.locations_open {
            self.settings_locations();
        }
        self.form.caption(
            FOOTER,
            if selected_archive && self.form.owner.is_null() && self.launch_override.is_none() {
                "Saved. Close Settings to open your library."
            } else if selected_archive {
                "Saved. Restart to use the new library."
            } else {
                "Preferences saved."
            },
        );
        self.form.announce(FOOTER);
        Ok(())
    }
}

struct SetupWindow {
    hwnd: HWND,
    owner: HWND,
    last_focus: Cell<HWND>,
    panel: RefCell<Panel>,
    layout_posted: Cell<bool>,
    close_requested: Cell<bool>,
}

thread_local! {
    static OPEN: RefCell<Option<Rc<SetupWindow>>> = const { RefCell::new(None) };
    // A fast Close must not lose an Apply whose owner message is still queued.
    static APPLIED: RefCell<Option<(HWND, Applied)>> = const { RefCell::new(None) };
}

fn notify_owner(owner: HWND, message: u32) {
    if !owner.is_null() {
        unsafe { PostMessageW(owner, message, 0, 0) };
    }
}

fn publish(owner: HWND, change: Applied) {
    if owner.is_null() {
        return;
    }
    APPLIED.with_borrow_mut(|pending| match pending {
        Some((target, previous)) if *target == owner => previous.merge(change),
        _ => *pending = Some((owner, change)),
    });
    notify_owner(owner, SETUP_APPLIED);
}

pub(crate) fn take_applied(owner: HWND) -> Option<Applied> {
    APPLIED.with_borrow_mut(|pending| {
        if pending.as_ref().is_some_and(|(target, _)| *target == owner) {
            pending.take().map(|(_, change)| change)
        } else {
            None
        }
    })
}

fn current_window(hwnd: HWND) -> Option<Rc<SetupWindow>> {
    OPEN.with_borrow(|open| open.as_ref().filter(|w| w.hwnd == hwnd).cloned())
}

fn for_owner(owner: HWND) -> Option<Rc<SetupWindow>> {
    OPEN.with_borrow(|open| {
        open.as_ref()
            .filter(|window| window.owner == owner)
            .cloned()
    })
}

/// Find the Settings window for this owner without opening or activating it.
pub(crate) fn pane(owner: HWND) -> HWND {
    OPEN.with_borrow(|open| {
        open.as_ref()
            .filter(|window| window.owner == owner)
            .map_or(null_mut(), |window| window.hwnd)
    })
}

/// Called after navigation has shown and sized the page, never while it is hidden.
pub(crate) fn focus_pane(owner: HWND) {
    if let Some(window) = for_owner(owner) {
        window.focus_form();
    }
}

impl SetupWindow {
    fn focus_form(&self) {
        if unsafe { IsWindowVisible(self.hwnd) == 0 || IsWindowEnabled(self.hwnd) == 0 } {
            return;
        }
        if let Ok(mut panel) = self.panel.try_borrow_mut() {
            // WM_SIZE may still have a reflow queued when the host gives us focus.
            panel.form.layout();
            let last = self.last_focus.get();
            let target = if unsafe {
                IsChild(self.hwnd, last) != 0
                    && IsWindowEnabled(last) != 0
                    && IsWindowVisible(last) != 0
            } {
                last
            } else {
                panel.form.control(EXISTING)
            };
            unsafe { SetFocus(target) };
            panel.form.reveal(target);
            self.last_focus.set(target);
        }
    }

    fn remember_focus(&self, focus: HWND) {
        if !focus.is_null()
            && self.last_focus.replace(focus) != focus
            && let Ok(mut panel) = self.panel.try_borrow_mut()
        {
            panel.form.reveal(focus);
        }
    }
}

unsafe extern "system" fn window_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    if msg == WM_NCDESTROY {
        let closed = OPEN.with_borrow_mut(|open| {
            if open.as_ref().is_some_and(|w| w.hwnd == hwnd) {
                open.take()
            } else {
                None
            }
        });
        if closed.is_some_and(|w| w.owner.is_null()) {
            unsafe { PostMessageW(null_mut(), WM_NULL, 0, 0) };
        }
        return unsafe { DefWindowProcW(hwnd, msg, wp, lp) };
    }
    if let Some(result) = unsafe { layout::paint(hwnd, msg, wp, lp) } {
        return result;
    }
    let Some(window) = current_window(hwnd) else {
        return unsafe { DefWindowProcW(hwnd, msg, wp, lp) };
    };
    if msg == WM_DPICHANGED && lp != 0 && window.owner.is_null() {
        let r = unsafe { *(lp as *const RECT) };
        unsafe {
            SetWindowPos(
                hwnd,
                null_mut(),
                r.left,
                r.top,
                r.right - r.left,
                r.bottom - r.top,
                SWP_NOZORDER | SWP_NOACTIVATE,
            );
        }
        unsafe { PostMessageW(hwnd, REFLOW, 0, 0) };
        return 0;
    }
    // An embedded page follows the host's client rectangle, including DPI changes.
    match msg {
        DM_GETDEFID => return ((DC_HASDEFID as isize) << 16) | IDOK as isize,
        WM_CLOSE => {
            if window.panel.try_borrow().is_err() {
                window.close_requested.set(true);
            } else {
                // A recorder hidden in the tray can still have Settings selected.
                let return_to_transcribe = !window.owner.is_null()
                    && unsafe { GetWindowLongPtrW(hwnd, GWL_STYLE) as u32 & WS_VISIBLE != 0 };
                unsafe { DestroyWindow(hwnd) };
                if return_to_transcribe {
                    unsafe {
                        PostMessageW(window.owner, WM_COMMAND, super::NAV_TRANSCRIBE as usize, 0)
                    };
                }
            }
        }
        WM_SIZE | WM_DPICHANGED_AFTERPARENT => {
            if !window.layout_posted.replace(true) {
                unsafe { PostMessageW(hwnd, REFLOW, 0, 0) };
            }
        }
        REFLOW => {
            window.layout_posted.set(false);
            if let Ok(mut panel) = window.panel.try_borrow_mut() {
                panel.form.layout();
                panel.form.reveal(unsafe { GetFocus() });
            }
        }
        WM_COMMAND => {
            // Native buttons (BS_NOTIFY) and edits report focus even when Tab
            // came from the recorder's own IsDialogMessage, outside this pane.
            if lp != 0 && unsafe { GetFocus() } == lp as HWND {
                window.remember_focus(lp as HWND);
            }
            if wp >> 16 != BN_CLICKED as usize {
                return 0;
            }
            let id = (wp & 0xffff) as i32;
            if id == IDCANCEL {
                unsafe { PostMessageW(hwnd, WM_CLOSE, 0, 0) };
                return 0;
            }
            if let Ok(mut panel) = window.panel.try_borrow_mut() {
                let result = panel.command(id);
                if unsafe { IsWindow(hwnd) } == 0 {
                    return 0;
                }
                if id == IDOK && (result.is_ok() || panel.applied.changed()) {
                    publish(window.owner, std::mem::take(&mut panel.applied));
                }
                if let Err(error) = result {
                    panel.form.caption(FOOTER, "Action needs attention.");
                    panel.form.layout();
                    unsafe {
                        MessageBoxW(
                            panel.form.dialog_owner(),
                            wide(&error).as_ptr(),
                            wide("Settings — action needed").as_ptr(),
                            MB_OK | MB_ICONERROR,
                        )
                    };
                }
            }
            if window.close_requested.replace(false) {
                unsafe { PostMessageW(hwnd, WM_CLOSE, 0, 0) };
            }
        }
        WM_TIMER if wp == MODEL_TIMER => {
            if let Ok(mut panel) = window.panel.try_borrow_mut() {
                if let Some(view) = model_job::poll() {
                    panel.model_view(view);
                }
            }
        }
        WM_VSCROLL => {
            if let Ok(mut panel) = window.panel.try_borrow_mut() {
                panel.form.scroll((wp & 0xffff) as i32);
            }
        }
        WM_MOUSEWHEEL => {
            if let Ok(mut panel) = window.panel.try_borrow_mut() {
                panel.form.wheel((wp >> 16) as i16 as i32);
            }
        }
        _ => return unsafe { DefWindowProcW(hwnd, msg, wp, lp) },
    }
    0
}

fn register_class(name: &str, proc: WNDPROC) -> Result<(), String> {
    let class = wide(name);
    let wc = WNDCLASSW {
        style: CS_HREDRAW | CS_VREDRAW,
        lpfnWndProc: proc,
        hInstance: unsafe { GetModuleHandleW(null()) },
        hCursor: unsafe { LoadCursorW(null_mut(), IDC_ARROW) },
        hbrBackground: (COLOR_BTNFACE + 1) as _,
        lpszClassName: class.as_ptr(),
        ..unsafe { zeroed() }
    };
    if unsafe { RegisterClassW(&wc) } == 0
        && unsafe { GetLastError() } != ERROR_CLASS_ALREADY_EXISTS
    {
        return Err(format!(
            "Could not open Settings: {}",
            std::io::Error::last_os_error()
        ));
    }
    Ok(())
}

fn repair_rect() -> RECT {
    let mut monitor: MONITORINFO = unsafe { zeroed() };
    monitor.cbSize = size_of::<MONITORINFO>() as u32;
    let work = if unsafe {
        GetMonitorInfoW(
            MonitorFromWindow(null_mut(), MONITOR_DEFAULTTONEAREST),
            &mut monitor,
        )
    } != 0
    {
        monitor.rcWork
    } else {
        RECT {
            left: 0,
            top: 0,
            right: 800,
            bottom: 600,
        }
    };
    let dpi = unsafe { GetDpiForSystem() }.max(96) as i32;
    let w = (700 * dpi / 96).min(work.right - work.left);
    let h = (740 * dpi / 96).min(work.bottom - work.top);
    let left = work.left + (work.right - work.left - w) / 2;
    let top = work.top + (work.bottom - work.top - h) / 2;
    RECT {
        left,
        top,
        right: left + w,
        bottom: top + h,
    }
}

/// Route keys and focus only for Settings descendants. The recorder continues
/// to receive its own Stop, timer and worker messages in its ordinary loop.
pub(crate) fn route_message(msg: &MSG) -> bool {
    let Some(window) = OPEN.with_borrow(|open| open.clone()) else {
        return false;
    };
    let hwnd = window.hwnd;
    if msg.hwnd != hwnd && unsafe { IsChild(hwnd, msg.hwnd) } == 0 {
        return false;
    }
    if !window.owner.is_null()
        && matches!(msg.message, WM_KEYDOWN | WM_KEYUP)
        && (msg.wParam == VK_TAB as usize
            || (VK_F1 as usize..=VK_F5 as usize).contains(&msg.wParam))
    {
        // The host owns page shortcuts and Tab traversal across WS_EX_CONTROLPARENT.
        return false;
    }
    let details = [MODEL_DIR, SOURCES].contains(&unsafe { GetDlgCtrlID(msg.hwnd) });
    if msg.message == WM_KEYDOWN && msg.wParam == VK_ESCAPE as usize {
        unsafe { PostMessageW(hwnd, WM_CLOSE, 0, 0) };
    } else if msg.message == WM_KEYDOWN
        && !details
        && [VK_PRIOR as usize, VK_NEXT as usize].contains(&msg.wParam)
    {
        if let Ok(mut panel) = window.panel.try_borrow_mut() {
            panel.form.scroll(if msg.wParam == VK_PRIOR as usize {
                SB_PAGEUP
            } else {
                SB_PAGEDOWN
            });
        }
    } else if msg.message == WM_MOUSEWHEEL
        && !details
        && let Ok(mut panel) = window.panel.try_borrow_mut()
        && panel.form.inside(msg.pt)
    {
        panel.form.wheel((msg.wParam >> 16) as i16 as i32);
    } else if audio_capture::archive_window::controls::enter_clicks(msg) {
        return true;
    } else if unsafe { IsDialogMessageW(hwnd, msg) } == 0 {
        unsafe {
            TranslateMessage(msg);
            DispatchMessageW(msg);
        }
    }
    let focus = unsafe { GetFocus() };
    if unsafe { IsChild(hwnd, focus) } != 0 {
        window.remember_focus(focus);
    }
    true
}

pub(crate) fn close_for_owner(owner: HWND) {
    let window = for_owner(owner);
    if window.is_some() || OPEN.with_borrow(Option::is_none) {
        model_job::shutdown();
    }
    if let Some(window) = window {
        // Do not use WM_CLOSE here: destroying the recorder must not navigate.
        unsafe { DestroyWindow(window.hwnd) };
    }
    take_applied(owner);
}

pub(crate) fn begin_lifetime() {
    model_job::begin_lifetime();
}

pub(crate) fn finish_shutdown() {
    model_job::finish_shutdown();
}

fn open(owner: HWND, current: Option<Current>) -> Result<Rc<SetupWindow>, String> {
    if let Some(window) = OPEN.with_borrow(|open| open.clone()) {
        if window.owner != owner {
            return Err("Settings is already open in another Audio Capture session.".into());
        }
        if let Ok(mut panel) = window.panel.try_borrow_mut() {
            panel.model_view(model_job::opened());
        }
        if owner.is_null() {
            unsafe {
                ShowWindow(window.hwnd, SW_SHOW);
                SetActiveWindow(window.hwnd)
            };
            window.focus_form();
        }
        return Ok(window);
    }
    register_class(CLASS, Some(window_proc))?;
    register_class(layout::BODY_CLASS, Some(layout::body_proc))?;
    let (r, style) = if owner.is_null() {
        (
            repair_rect(),
            WS_OVERLAPPED | WS_CAPTION | WS_SYSMENU | WS_THICKFRAME | WS_MAXIMIZEBOX,
        )
    } else {
        (
            RECT {
                left: 0,
                top: 0,
                right: 0,
                bottom: 0,
            },
            WS_CHILD | WS_CLIPSIBLINGS,
        )
    };
    let hwnd = unsafe {
        CreateWindowExW(
            WS_EX_CONTROLPARENT,
            wide(CLASS).as_ptr(),
            wide("Settings").as_ptr(),
            style | WS_CLIPCHILDREN,
            r.left,
            r.top,
            r.right - r.left,
            r.bottom - r.top,
            owner,
            null_mut(),
            GetModuleHandleW(null()),
            null(),
        )
    };
    if hwnd.is_null() {
        return Err(format!(
            "Could not open Settings: {}",
            std::io::Error::last_os_error()
        ));
    }
    let form = match layout::Form::create(hwnd, owner) {
        Ok(form) => form,
        Err(error) => {
            unsafe { DestroyWindow(hwnd) };
            return Err(error);
        }
    };
    let window = Rc::new(SetupWindow {
        hwnd,
        owner,
        last_focus: Cell::new(null_mut()),
        panel: RefCell::new(Panel::new(form, current)),
        layout_posted: Cell::new(false),
        close_requested: Cell::new(false),
    });
    OPEN.with_borrow_mut(|open| *open = Some(window.clone()));
    window.panel.borrow_mut().model_view(model_job::opened());
    if owner.is_null() {
        unsafe {
            ShowWindow(hwnd, SW_SHOW);
            SetActiveWindow(hwnd);
        }
        window.focus_form();
    }
    Ok(window)
}
