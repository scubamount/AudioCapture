mod live;
pub(crate) mod live_reading;
mod local_batch;
mod recents;

use std::cell::Cell;
use std::collections::HashMap;
use std::ffi::c_void;
use std::path::PathBuf;
use std::ptr;

use crate::native_live::{Options as LiveOptions, Status as LiveStatus, Worker as LiveWorker};
use crate::native_window::*;
use audio_capture::capture_policy::{Candidate, CapturePolicy, SourceIdentity, SourceState};
use audio_capture::{archive, capture, catchup, prefs, record, sources};
use std::time::Instant;
use windows_sys::Win32::UI::WindowsAndMessaging::{EN_CHANGE, MB_ICONERROR, MB_OK};

type Hwnd = *mut c_void;
#[link(name = "user32")]
unsafe extern "system" {
    fn SendMessageW(hwnd: Hwnd, message: u32, wparam: usize, lparam: isize) -> isize;
    fn GetWindowTextLengthW(hwnd: Hwnd) -> i32;
    fn GetWindowTextW(hwnd: Hwnd, text: *mut u16, count: i32) -> i32;
    fn SetWindowTextW(hwnd: Hwnd, text: *const u16) -> i32;
    fn EnableWindow(hwnd: Hwnd, enable: i32) -> i32;
    fn IsWindowEnabled(hwnd: Hwnd) -> i32;
    fn MessageBoxW(hwnd: Hwnd, text: *const u16, caption: *const u16, style: u32) -> i32;
    fn SetTimer(hwnd: Hwnd, id: usize, milliseconds: u32, callback: *const c_void) -> usize;
    fn KillTimer(hwnd: Hwnd, id: usize) -> i32;
}

const CB_ADDSTRING: u32 = 0x0143;
const CB_GETCURSEL: u32 = 0x0147;
const CB_SETCURSEL: u32 = 0x014e;
const CB_RESETCONTENT: u32 = 0x014b;
const LB_ADDSTRING: u32 = 0x0180;
const LB_RESETCONTENT: u32 = 0x0184;
const LB_SETSEL: u32 = 0x0185;
const LB_GETSEL: u32 = 0x0187;
const BM_GETCHECK: u32 = 0x00f0;
const BM_SETCHECK: u32 = 0x00f1;
const EM_GETFIRSTVISIBLELINE: u32 = 0x00ce;
const EM_LINESCROLL: u32 = 0x00b6;
const EM_GETSEL: u32 = 0x00b0;
const EM_SETSEL: u32 = 0x00b1;
const EM_REPLACESEL: u32 = 0x00c2;
const EM_GETLINECOUNT: u32 = 0x00ba;
const CBN_SELCHANGE: u16 = 1;
const LBN_SELCHANGE: u16 = 1;
const BN_CLICKED: u16 = 0;
pub(crate) const TRANSCRIPTION_SETUP_NEEDED: &str = "Select your audio sources and start transcription. English runs on this computer unless you choose a server.";
const SESSION_TIMER: usize = 1;
const FORMATS: [&str; 5] = ["wav", "mp3", "opus", "flac", "opus-speech"];
const SAMPLE_RATES: [u32; 4] = [0, 16_000, 44_100, 48_000];
const OPUS_BITRATES: [u32; 8] = [24, 32, 48, 64, 96, 128, 192, 256];
const MP3_BITRATES: [u32; 4] = [128, 192, 256, 320];
const FLAC_LEVELS: [u32; 9] = [0, 1, 2, 3, 4, 5, 6, 7, 8];

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}
fn msg(view: &View, id: i32, message: u32, wparam: usize, lparam: isize) -> isize {
    unsafe { SendMessageW(view.get(id) as Hwnd, message, wparam, lparam) }
}
fn text(view: &View, id: i32) -> String {
    let handle = view.get(id) as Hwnd;
    let len = unsafe { GetWindowTextLengthW(handle) }.max(0) as usize;
    let mut data = vec![0u16; len + 1];
    let n = unsafe { GetWindowTextW(handle, data.as_mut_ptr(), data.len() as i32) }.max(0) as usize;
    String::from_utf16_lossy(&data[..n])
}
fn set_text(view: &View, id: i32, value: &str) {
    unsafe {
        SetWindowTextW(view.get(id) as Hwnd, wide(value).as_ptr());
    }
}
fn set_levels(view: &View, value: &str) {
    let rendered = value.replace("\r\n", "\n").replace('\n', "\r\n");
    if text(view, LEVELS) == rendered {
        return;
    }
    // Restore the top visible source when the live levels change.
    let line = msg(view, LEVELS, EM_GETFIRSTVISIBLELINE, 0, 0);
    set_text(view, LEVELS, &rendered);
    msg(view, LEVELS, EM_LINESCROLL, 0, line);
}
fn text_selection(view: &View, id: i32) -> live_reading::Selection {
    let mut start = 0u32;
    let mut end = 0u32;
    msg(
        view,
        id,
        EM_GETSEL,
        &mut start as *mut u32 as usize,
        &mut end as *mut u32 as isize,
    );
    live_reading::Selection { start, end }
}
fn clock(seconds: u64) -> String {
    format!(
        "{:02}:{:02}:{:02}",
        seconds / 3600,
        (seconds / 60) % 60,
        seconds % 60
    )
}

fn gain_index(gain: f32) -> usize {
    (gain.clamp(0.0, 1.0) * 100.0).round() as usize
}
fn gain_value(index: usize) -> f32 {
    index.min(100) as f32 / 100.0
}
fn select_format(settings: &mut prefs::Settings, index: usize) {
    settings.format = FORMATS[index.min(FORMATS.len() - 1)].into();
    if settings.format == "opus-speech" {
        settings.channels = 1;
    }
}
fn selected(view: &View, id: i32) -> usize {
    let result = msg(view, id, CB_GETCURSEL, 0, 0);
    if result < 0 { 0 } else { result as usize }
}
fn combo(view: &View, id: i32, entries: &[impl AsRef<str>], chosen: usize) {
    msg(view, id, CB_RESETCONTENT, 0, 0);
    for entry in entries {
        msg(
            view,
            id,
            CB_ADDSTRING,
            0,
            wide(entry.as_ref()).as_ptr() as isize,
        );
    }
    set_selected(view, id, chosen.min(entries.len().saturating_sub(1)));
}
fn set_selected(view: &View, id: i32, index: usize) {
    msg(view, id, CB_SETCURSEL, index, 0);
}
fn checked(view: &View, id: i32) -> bool {
    msg(view, id, BM_GETCHECK, 0, 0) == 1
}
fn set_checked(view: &View, id: i32, checked: bool) {
    msg(view, id, BM_SETCHECK, usize::from(checked), 0);
}
fn enabled(view: &View, id: i32, enable: bool) {
    unsafe {
        let hwnd = view.get(id) as Hwnd;
        if (IsWindowEnabled(hwnd) != 0) != enable {
            EnableWindow(hwnd, i32::from(enable));
        }
    }
}
fn accepts_command(id: i32, scope_locked: bool) -> bool {
    !scope_locked
        || [
            PAUSE,
            MARK,
            LIVE_TOGGLE,
            LIVE_STOP,
            RECONNECT,
            LIVE_CONSENT,
            LIVE_TEXT,
            LIVE_AUDIO,
            LIVE_SERVER,
            LIVE_PEOPLE,
            LIVE_DETAILS,
            LIVE_SPEAKERS,
            LIVE_CANCEL_PENDING,
            JUMP_TO_LIVE,
            LIVE_OPEN_TEXT,
            LIVE_OPEN_FOLDER,
            LIVE_BROWSE,
            LOAD_LIVE_CONFIG,
            SAVE_LIVE_CONFIG,
        ]
        .contains(&id)
}

fn encoding_label(settings: &prefs::Settings) -> String {
    let channels = if settings.channels == 1 {
        "mono"
    } else {
        "stereo"
    };
    if settings.format == "wav" {
        let auto = if settings.wav_rate == 0 {
            " (Auto)"
        } else {
            ""
        };
        return format!("WAV {} Hz {channels}{auto}", settings.encoding_rate());
    }
    if let Some(profile) = prefs::matched_encoding_profile(settings) {
        return profile.label.to_owned();
    }
    match settings.format.as_str() {
        "opus" => format!("Opus {} kbps {channels}", settings.opus_kbps),
        "opus-speech" => format!("Opus speech DTX {} kbps {channels}", settings.opus_kbps),
        "mp3" => format!("MP3 {} kbps {channels}", settings.mp3_kbps),
        "flac" => format!("FLAC level {} {channels}", settings.flac_level),
        format => format!("{format} {channels}"),
    }
}

fn set_changed(view: &View, id: i32, value: &str) {
    if text(view, id) != value {
        set_text(view, id, value);
    }
}

fn retain_live_selections(
    selected: &mut HashMap<u32, u64>,
    old: &[sources::Process],
    current: &[sources::Process],
    identity: impl Fn(u32) -> Result<u64, String>,
) -> Vec<String> {
    let mut expired = Vec::new();
    selected.retain(|pid, expected| {
        let still_listed = current.iter().any(|process| process.pid == *pid);
        let unchanged = still_listed && identity(*pid).ok() == Some(*expected);
        if !unchanged {
            let name = old
                .iter()
                .find(|process| process.pid == *pid)
                .map(|process| process.name.as_str())
                .unwrap_or("Program");
            expired.push(format!("{name} (PID {pid})"));
        }
        unchanged
    });
    expired.sort();
    expired
}

pub struct Controller {
    settings: prefs::Settings,
    encoding_summary: String,
    processes: Vec<sources::Process>,
    visible: Vec<usize>,
    selected: HashMap<u32, u64>,
    inputs: Vec<(String, String)>,
    outputs: Vec<(String, String)>,
    missing: Vec<String>,
    session: Option<record::Session>,
    // Exact inputs (including the pinned render endpoint) used to acquire this session.
    session_config: Option<record::Config>,
    retiring: Vec<record::Session>,
    recents: recents::Recents,
    live: Option<LiveWorker>,
    visible_scope: Option<live::Scope>,
    live_grant: Option<live::Scope>,
    interval_scope: Option<live::Scope>,
    scope_checked_at: Option<Instant>,
    scope_details: bool,
    scope_warning: Option<String>,
    pending_setup: Option<library_setup::Applied>,
    transcript_folders: live::TranscriptFolders,
    finishing: Vec<LiveWorker>,
    last_live: LiveStatus,
    last_live_interval: Option<String>,
    shown_transcript: Option<PathBuf>,
    live_reading: live_reading::ReadingDisplay,
    live_note: String,
    live_failures: Vec<(String, String)>,
    recording_started: Option<Instant>,
    recording_warning: Option<String>,
    closing: bool,
    close_errors: Vec<String>,
    close_recovery: Option<(String, LiveStatus)>,
    timer_on: Cell<bool>,
    local_batch: local_batch::Panel,
    paused: bool,
    status: String,
    discovery_warning: Option<String>,
    marker_count: u64,
    settings_load_failed: bool,
    archive: Option<archive::Store>,
    archive_target: Option<std::sync::Arc<crate::native_live::ArchiveTarget>>,
    archive_window: Option<String>,
    archive_started: Option<i64>,
    archive_sources: Vec<(String, String)>,
    archive_seq: i64,
    archive_policy: Option<CapturePolicy>,
    archive_offset_ms: i64,
    archive_session_started: Option<i64>,
    restart_pending: Option<String>,
    catch_up: Option<crate::worker_launch::CatchUp>,
    catch_up_due: bool,
    catch_up_text_only: bool,
    catch_up_added: u32,
}

fn archive_source_index(sources: &[(String, String)], path: &std::path::Path) -> Option<usize> {
    if sources.len() == 1 {
        return Some(0);
    }
    let file = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("");
    sources
        .iter()
        .position(|(_, label)| file.starts_with(&format!("{}-", record::safe_name(label))))
}

impl Controller {
    pub fn new(archive: archive::Store) -> archive::Result<Self> {
        let (settings, status, settings_load_failed) = match prefs::load() {
            Ok(value) => (value, String::new(), false),
            Err(error) => (
                prefs::Settings::historical_defaults(),
                format!("{error}. Settings will not be overwritten."),
                true,
            ),
        };
        Self::assemble(settings, status, settings_load_failed, Some(archive))
    }

    #[cfg(test)]
    pub(crate) fn for_live_reading_test() -> Self {
        Self::assemble(prefs::Settings::default(), String::new(), false, None)
            .expect("control-only fixture has no archive")
    }

    fn assemble(
        settings: prefs::Settings,
        status: String,
        settings_load_failed: bool,
        archive: Option<archive::Store>,
    ) -> archive::Result<Self> {
        let archive_target = if let Some(store) = &archive
            && let Some(path) = store.path()
        {
            Some(std::sync::Arc::new(crate::native_live::ArchiveTarget {
                path: path.to_owned(),
                id: store.library_id()?,
            }))
        } else {
            None
        };
        let missing = settings.process_names.clone();
        // Earlier recordings are brought in once per launch, and again when Settings change.
        let catch_up_due = archive_target.is_some();
        Ok(Self {
            encoding_summary: encoding_label(&settings),
            settings,
            processes: Vec::new(),
            visible: Vec::new(),
            selected: HashMap::new(),
            inputs: Vec::new(),
            outputs: Vec::new(),
            missing,
            session: None,
            session_config: None,
            retiring: Vec::new(),
            recents: recents::Recents::default(),
            live: None,
            visible_scope: None,
            live_grant: None,
            interval_scope: None,
            scope_checked_at: None,
            scope_details: false,
            scope_warning: None,
            pending_setup: None,
            transcript_folders: Default::default(),
            finishing: Vec::new(),
            last_live: LiveStatus::default(),
            last_live_interval: None,
            shown_transcript: None,
            live_reading: live_reading::ReadingDisplay::default(),
            live_note: TRANSCRIPTION_SETUP_NEEDED.into(),
            live_failures: Vec::new(),
            recording_started: None,
            recording_warning: None,
            closing: false,
            close_errors: Vec::new(),
            close_recovery: None,
            timer_on: Cell::new(false),
            local_batch: Default::default(),
            paused: false,
            status,
            discovery_warning: None,
            marker_count: 0,
            settings_load_failed,
            archive,
            archive_target,
            archive_window: None,
            archive_started: None,
            archive_sources: Vec::new(),
            archive_seq: 0,
            archive_policy: None,
            archive_offset_ms: 0,
            archive_session_started: None,
            restart_pending: None,
            catch_up: None,
            catch_up_due,
            catch_up_text_only: false,
            catch_up_added: 0,
        })
    }

    fn save_names(&mut self) {
        // Keep unresolved legacy selections until the user explicitly clears them.
        self.settings.process_names = self
            .processes
            .iter()
            .filter(|p| self.selected.contains_key(&p.pid))
            .map(|p| p.name.clone())
            .chain(self.missing.iter().cloned())
            .collect();
        self.settings.remembered_program = self.recent_source_marker();
    }

    fn process_list(&mut self, view: &View) {
        let mut widest = 0usize;
        self.visible.clear();
        msg(view, PROCESS_LIST, LB_RESETCONTENT, 0, 0);
        for (index, process) in self.processes.iter().enumerate() {
            if self.settings.active_only
                && self.discovery_warning.is_none()
                && !process.active
                && !self.selected.contains_key(&process.pid)
                && !self
                    .missing
                    .iter()
                    .any(|name| process.name.eq_ignore_ascii_case(name))
            {
                continue;
            }
            let path = self
                .recent_image(process.pid)
                .map(|path| format!("  |  {}", path.display()))
                .unwrap_or_default();
            let row = format!(
                "{}  |  PID {}  |  {}{path}",
                process.name, process.pid, process.title
            );
            widest = widest.max(row.encode_utf16().count());
            let n = msg(
                view,
                PROCESS_LIST,
                LB_ADDSTRING,
                0,
                wide(&row).as_ptr() as isize,
            );
            if n >= 0 {
                self.visible.push(index);
                if self.selected.contains_key(&process.pid) {
                    msg(view, PROCESS_LIST, LB_SETSEL, 1, n);
                }
            }
        }
        let dpi =
            unsafe { windows_sys::Win32::UI::HiDpi::GetDpiForWindow(view.hwnd) }.max(96) as usize;
        msg(
            view,
            PROCESS_LIST,
            0x0194,
            widest.saturating_mul(12 * dpi) / 96,
            0,
        );
    }

    fn update_selection(&mut self, view: &View) {
        for (row, index) in self.visible.iter().copied().enumerate() {
            let process = &self.processes[index];
            let is_selected = msg(view, PROCESS_LIST, LB_GETSEL, row, 0) > 0;
            if is_selected && !self.selected.contains_key(&process.pid) {
                match sources::process_identity(process.pid) {
                    Ok(identity) => {
                        self.selected.insert(process.pid, identity);
                    }
                    Err(error) => {
                        self.status = format!("Cannot select {}: {error}", process.name);
                        msg(view, PROCESS_LIST, LB_SETSEL, 0, row as isize);
                    }
                }
            } else if !is_selected {
                self.selected.remove(&process.pid);
            }
        }
        // Selecting one candidate resolves an ambiguous legacy name explicitly.
        self.missing.retain(|name| {
            !self
                .processes
                .iter()
                .any(|p| self.selected.contains_key(&p.pid) && p.name.eq_ignore_ascii_case(name))
        });
    }

    fn device_combo(view: &View, id: i32, devices: &[(String, String)], saved: &Option<String>) {
        let mut entries = vec!["Off".to_owned()];
        entries.extend(devices.iter().map(|(_, name)| name.clone()));
        let index = saved
            .as_ref()
            .and_then(|id| devices.iter().position(|(key, _)| key == id))
            .map(|n| n + 1);
        if saved.is_some() && index.is_none() {
            entries.push("Unavailable — select a device".into());
            combo(view, id, &entries, entries.len() - 1);
        } else {
            combo(view, id, &entries, index.unwrap_or(0));
        }
    }

    pub fn initialize(&mut self, view: &View) {
        let mut profiles: Vec<_> = prefs::ENCODING_PROFILES.iter().map(|p| p.label).collect();
        profiles.push("Custom");
        combo(view, PROFILE, &profiles, 0);
        combo(
            view,
            FORMAT,
            &[
                "WAV",
                "MP3",
                "Opus",
                "FLAC",
                "Opus speech DTX (experimental)",
            ],
            0,
        );
        combo(
            view,
            SAMPLE,
            &["Auto (48000 Hz)", "16000 Hz", "44100 Hz", "48000 Hz"],
            0,
        );
        combo(view, CHANNEL, &["Mono", "Stereo"], 0);
        set_checked(view, LIVE_CONSENT, false);
        self.sync_transcript_folder(view);
        if let Ok(exe) = std::env::current_exe() {
            self.load_startup_transcription_config(view, &exe);
        }
        self.sync_full(view);
        self.initialize_recents(view);
        self.local_batch.refresh_model(view);
        self.update_timer(view);
    }

    fn sync_full(&mut self, view: &View) {
        let presets = prefs::presets().unwrap_or_default();
        let old_preset = text(view, PRESET);
        combo(view, PRESET, &presets, 0);
        set_text(view, PRESET, &old_preset);
        self.process_list(view);
        set_checked(view, FILTER, self.settings.active_only);
        set_checked(view, SYSTEM, self.settings.system);
        set_checked(view, MONITOR_ONLY, self.settings.monitor_only);
        set_checked(view, SILENCE, self.settings.skip_silence);
        self.sync_encoding(view);
        Self::device_combo(view, MIC, &self.inputs, &self.settings.mic);
        Self::device_combo(view, MONITOR, &self.outputs, &self.settings.monitor);
        let gain: Vec<_> = (0..=100).map(|n| format!("{n}%")).collect();
        combo(view, APP_GAIN, &gain, gain_index(self.settings.app_gain));
        combo(view, MIC_GAIN, &gain, gain_index(self.settings.mic_gain));
        let mode = match (self.settings.separate, self.settings.mixed) {
            (false, true) => 1,
            (true, true) => 2,
            _ => 0,
        };
        combo(
            view,
            MODE,
            &["Separate files", "Combined file", "Both"],
            mode,
        );
        set_text(view, FOLDER, &self.settings.folder.to_string_lossy());
        self.state_controls(view);
        self.show_status(view);
    }

    fn sync_encoding(&mut self, view: &View) {
        if self.settings.format == "mp3" && self.settings.channels == 1 {
            self.settings.mp3_kbps = 128;
        }
        set_selected(
            view,
            FORMAT,
            FORMATS
                .iter()
                .position(|s| *s == self.settings.format)
                .unwrap_or(0),
        );
        let rate = if self.settings.format == "wav" {
            self.settings.wav_rate
        } else {
            self.settings.encoding_rate()
        };
        set_selected(
            view,
            SAMPLE,
            SAMPLE_RATES.iter().position(|n| *n == rate).unwrap_or(0),
        );
        set_selected(view, CHANNEL, usize::from(self.settings.channels == 2));
        self.sync_bitrate(view);
        self.sync_profile(view);
        self.encoding_enabled(view);
    }

    fn sync_profile(&mut self, view: &View) {
        self.encoding_summary = encoding_label(&self.settings);
        let matched = prefs::matched_encoding_profile(&self.settings);
        let index = matched
            .and_then(|matched| prefs::ENCODING_PROFILES.iter().position(|p| p == matched))
            .unwrap_or(prefs::ENCODING_PROFILES.len());
        set_selected(view, PROFILE, index);
        set_text(
            view,
            PROFILE_HELP,
            matched.map_or("Current settings do not match a built-in profile.", |p| {
                p.summary
            }),
        );
    }

    fn sync_bitrate(&self, view: &View) {
        let (label, choices, value): (&str, &[u32], u32) = match self.settings.format.as_str() {
            "opus" | "opus-speech" => (
                "Opus bitrate (kbps)",
                &OPUS_BITRATES,
                self.settings.opus_kbps,
            ),
            "mp3" => (
                "MP3 bitrate (kbps)",
                if self.settings.channels == 1 {
                    &MP3_BITRATES[..1]
                } else {
                    &MP3_BITRATES
                },
                self.settings.mp3_kbps,
            ),
            "flac" => (
                "FLAC compression level",
                &FLAC_LEVELS,
                self.settings.flac_level.into(),
            ),
            _ => {
                let pcm_kbps =
                    self.settings.encoding_rate() * u32::from(self.settings.channels) * 16;
                set_text(view, BITRATE_LABEL, "PCM bitrate (kbps)");
                combo(
                    view,
                    BITRATE,
                    &[(f64::from(pcm_kbps) / 1000.0).to_string()],
                    0,
                );
                return;
            }
        };
        set_text(view, BITRATE_LABEL, label);
        let labels: Vec<_> = choices.iter().map(u32::to_string).collect();
        combo(
            view,
            BITRATE,
            &labels,
            choices.iter().position(|n| *n == value).unwrap_or(0),
        );
    }

    fn encoding_enabled(&self, view: &View) {
        let idle = self.session.is_none() && self.live.is_none();
        let wav = self.settings.format == "wav";
        enabled(view, PROFILE, idle);
        enabled(view, FORMAT, idle);
        enabled(view, BITRATE, idle && !wav);
        enabled(view, SAMPLE, idle && wav);
        enabled(view, CHANNEL, idle && self.settings.format != "opus-speech");
    }

    fn read_controls(&mut self, view: &View) {
        self.settings.active_only = checked(view, FILTER);
        self.settings.system = checked(view, SYSTEM);
        self.settings.monitor_only = checked(view, MONITOR_ONLY);
        self.settings.skip_silence = checked(view, SILENCE);
        self.settings.folder = PathBuf::from(text(view, FOLDER));
        if self.settings.format == "wav" {
            self.settings.wav_rate =
                SAMPLE_RATES[selected(view, SAMPLE).min(SAMPLE_RATES.len() - 1)];
        }
        self.settings.channels = if selected(view, CHANNEL) == 0 { 1 } else { 2 };
        self.settings.app_gain = gain_value(selected(view, APP_GAIN));
        self.settings.mic_gain = gain_value(selected(view, MIC_GAIN));
        let mode = selected(view, MODE).min(2);
        self.settings.separate = mode != 1;
        self.settings.mixed = mode != 0;
        let mic = selected(view, MIC);
        if mic <= self.inputs.len() {
            self.settings.mic = mic.checked_sub(1).map(|i| self.inputs[i].0.clone());
        }
        let monitor = selected(view, MONITOR);
        if monitor <= self.outputs.len() {
            self.settings.monitor = monitor.checked_sub(1).map(|i| self.outputs[i].0.clone());
        }
    }

    fn state_controls(&mut self, view: &View) {
        let running = self.session.is_some() || self.live.is_some();
        let recording = self.recording();
        let monitoring = self.settings.monitor_only && self.session.is_some();
        for id in [
            PRESET,
            SAVE,
            LOAD,
            DELETE,
            PROCESS_LIST,
            REFRESH,
            FILTER,
            SYSTEM,
            MIC,
            MONITOR,
            MONITOR_ONLY,
            APP_GAIN,
            MIC_GAIN,
            MODE,
            SILENCE,
            FOLDER,
            BROWSE,
        ] {
            enabled(view, id, !running);
        }
        let live = self.live.is_some();
        let started = self.live.as_ref().is_some_and(|w| w.started.is_some());
        let waiting = live && !started;
        let capturing = recording || monitoring;
        // The boxes say what should be running. Start adds what is ticked and not
        // running; Stop ends what was unticked, or everything when nothing was.
        let text = checked(view, LIVE_TEXT);
        let audio = checked(view, LIVE_AUDIO);
        enabled(view, LIVE_TEXT, !self.closing && !waiting);
        enabled(view, LIVE_AUDIO, !self.closing && !waiting);
        let can_configure = !live && !self.closing;
        enabled(view, LIVE_PEOPLE, can_configure && text);
        enabled(view, RECONNECT, !self.closing);
        enabled(view, PAUSE, capturing);
        enabled(view, MARK, recording && !self.settings.monitor_only);
        self.enable_live_start(view);
        let (add_text, add_audio) = (text && !live, audio && !capturing);
        set_changed(
            view,
            LIVE_TOGGLE,
            match (add_text, add_audio) {
                (true, true) => "Start both",
                (false, true) if self.settings.monitor_only => "Start monitoring",
                (false, true) => "Start recording",
                _ => "Start transcription",
            },
        );
        view.set_visible(LIVE_TOGGLE, add_text || add_audio || !(live || capturing));
        set_changed(
            view,
            LIVE_STOP,
            match self.stop_plan(view) {
                _ if waiting => "Cancel transcription start",
                (true, true) => "Stop both",
                (true, false) => "Stop transcription",
                _ if monitoring => "Stop monitoring",
                _ => "Stop recording",
            },
        );
        let kept = audio
            || self.session.is_some()
            || !self.retiring.is_empty()
            || !self.status.is_empty()
            || self.discovery_warning.is_some()
            || self.recording_warning.is_some();
        view.set_visible(RECORDING_STATUS_LABEL, kept);
        view.set_visible(STATUS, kept);
        view.set_visible(LEVELS_LABEL, self.session.is_some());
        view.set_visible(LEVELS, self.session.is_some());
        for id in [
            LIVE_SERVER,
            LIVE_ENDPOINT,
            LIVE_MODEL,
            LIVE_KEY_ENV,
            LIVE_OUTPUT_DIR,
            LIVE_BROWSE,
            LIVE_TIMESTAMPS,
            LOAD_LIVE_CONFIG,
            SAVE_LIVE_CONFIG,
        ] {
            enabled(view, id, can_configure);
        }
        self.recent_controls(view);
        enabled(
            view,
            LIVE_GATE,
            can_configure && audio_capture::live_wire::QUALIFIED_LIVE_GATE,
        );
        enabled(
            view,
            LIVE_SPEAKER_CONFIG,
            can_configure && audio_capture::live_wire::QUALIFIED_LIVE_SPEAKERS,
        );
        enabled(
            view,
            LIVE_SPEAKERS,
            !waiting && !self.closing && audio_capture::live_wire::QUALIFIED_LIVE_SPEAKERS,
        );
        enabled(view, LIVE_CANCEL_PENDING, !self.finishing.is_empty());
        enabled(
            view,
            JUMP_TO_LIVE,
            !self.closing && self.live_reading.is_reading(),
        );
        view.set_visible(
            LIVE_PREVIEW,
            view.local_live_page()
                || self.live.is_some()
                || !self.finishing.is_empty()
                || self.last_live.path.is_some(),
        );
        set_changed(
            view,
            PAUSE,
            if self.paused {
                "Resume recording"
            } else {
                "Pause recording"
            },
        );
        self.encoding_enabled(view);
    }

    fn show_status(&mut self, view: &View) {
        let status = if self.recording() || (self.settings.monitor_only && self.session.is_some()) {
            let elapsed = self
                .recording_started
                .map(|t| clock(t.elapsed().as_secs()))
                .unwrap_or_default();
            let state = self
                .session
                .as_ref()
                .map(|s| s.status())
                .unwrap_or_default();
            if self.settings.monitor_only {
                format!("{state}  {elapsed}  |  {}", self.settings.folder.display())
            } else {
                format!(
                    "{state}  {elapsed}  |  {}  |  {}",
                    self.encoding_summary,
                    self.settings.folder.display()
                )
            }
        } else if self.status.is_empty() {
            format!(
                "Ready  |  {}  |  {}",
                self.encoding_summary,
                self.settings.folder.display()
            )
        } else {
            self.status.clone()
        };
        let status = if self.missing.is_empty() {
            status
        } else {
            format!(
                "{status}   Unavailable or ambiguous programs: {}",
                self.missing.join(", ")
            )
        };
        let status = if self.session.is_some() && self.marker_count > 0 {
            format!("{status}   Marker {} queued.", self.marker_count)
        } else {
            status
        };
        let status = if let Some(warning) = &self.discovery_warning {
            format!("{status}   Audio activity list incomplete: {warning}. Showing all programs.")
        } else {
            status
        };
        let status = if let Some(warning) = &self.recording_warning {
            format!("{status}  |  {warning}")
        } else {
            status
        };
        set_changed(view, STATUS, &status);
        let summary = self.scope_summary();
        set_changed(
            view,
            SOURCE_SUMMARY,
            if summary.is_empty() {
                "Select a program or microphone"
            } else {
                &summary
            },
        );
        self.show_live(view);
    }

    fn confirm_source_selection(&mut self, view: &View) -> bool {
        if self.missing.is_empty() {
            return true;
        }
        let prompt = format!(
            "These saved programs are unavailable or ambiguous: {}. Clear them and continue with the selected sources?",
            self.missing.join(", ")
        );
        let confirmed = unsafe {
            MessageBoxW(
                view.hwnd,
                wide(&prompt).as_ptr(),
                wide("Unresolved programs").as_ptr(),
                0x124,
            )
        } == 6;
        if confirmed {
            self.missing.clear();
        }
        confirmed
    }

    fn config(&self) -> Result<record::Config, String> {
        if !self.missing.is_empty() {
            return Err(format!(
                "Select the unresolved programs or clear them when prompted: {}",
                self.missing.join(", ")
            ));
        }
        let mut config = self.selected_config(true)?;
        sources::validate_routes(&mut config.inputs, false, None)?;
        Ok(config)
    }

    fn selected_config(&self, validate: bool) -> Result<record::Config, String> {
        let mut inputs = Vec::new();
        for p in self
            .processes
            .iter()
            .filter(|p| self.selected.contains_key(&p.pid))
        {
            if validate
                && sources::process_identity(p.pid).ok() != self.selected.get(&p.pid).copied()
            {
                return Err(format!("{} exited. Refresh and select it again.", p.name));
            }
            let same_name = self
                .processes
                .iter()
                .filter(|q| {
                    self.selected.contains_key(&q.pid) && q.name.eq_ignore_ascii_case(&p.name)
                })
                .count();
            let label = if same_name > 1 {
                format!("{} (PID {})", p.name, p.pid)
            } else {
                p.name.clone()
            };
            inputs.push((
                label,
                capture::Input::SelectedProcess {
                    pid: p.pid,
                    created: self.selected[&p.pid],
                },
                self.settings.app_gain,
            ));
        }
        if self.settings.system {
            inputs.push((
                "System audio".into(),
                capture::Input::System,
                self.settings.app_gain,
            ));
        }
        if let Some(id) = &self.settings.mic {
            if validate && !self.inputs.iter().any(|(key, _)| key == id) {
                return Err("The selected microphone is unavailable.".into());
            }
            inputs.push((
                "Microphone".into(),
                capture::Input::Mic(id.clone()),
                self.settings.mic_gain,
            ));
        }
        let config = record::Config {
            inputs,
            folder: self.settings.folder.clone(),
            format: self.settings.format.clone(),
            rate: self.settings.encoding_rate(),
            channels: self.settings.channels,
            bitrate: if self.settings.format == "mp3" {
                self.settings.mp3_kbps
            } else {
                self.settings.opus_kbps
            },
            flac_level: self.settings.flac_level,
            separate: self.settings.separate,
            mixed: self.settings.mixed,
            skip_silence: self.settings.skip_silence,
            segment_seconds: 300,
            monitor: self.settings.monitor.clone(),
            monitor_only: self.settings.monitor_only,
        };
        if validate && config.inputs.is_empty() {
            return Err("Select a program, microphone, or system audio first.".into());
        }
        Ok(config)
    }

    fn recording(&self) -> bool {
        self.session.as_ref().is_some_and(|s| s.recording())
    }

    fn approved_archive_sources(&self) -> Vec<(SourceIdentity, String)> {
        let mut approved = self
            .processes
            .iter()
            .filter(|process| self.selected.contains_key(&process.pid))
            .map(|process| {
                (
                    SourceIdentity::process(process.name.clone()),
                    process.name.clone(),
                )
            })
            .collect::<Vec<_>>();
        if self.settings.system {
            approved.push((SourceIdentity::system(), "System audio".into()));
        }
        if let Some(endpoint) = &self.settings.mic {
            let name = self
                .inputs
                .iter()
                .find(|(key, _)| key == endpoint)
                .map(|(_, name)| name.clone())
                .unwrap_or_else(|| "Microphone".into());
            approved.push((SourceIdentity::microphone(endpoint.clone()), name));
        }
        approved
    }

    fn rebuild_archive_policy(&mut self) {
        let mut policy = CapturePolicy::new(self.approved_archive_sources());
        policy.activate_all(archive::now_ms());
        self.archive_policy = Some(policy);
    }

    fn start_recording(&mut self, config: record::Config) -> Result<(), String> {
        if self.session.is_none() && self.retiring.len() >= 4 {
            return Err("Wait for a previous recording to finish saving.".into());
        }
        let session_started = archive::now_ms();
        if let Some(session) = &self.session {
            session.start_recording()?;
        } else {
            if let Some(id) = &config.monitor
                && !self.outputs.iter().any(|(key, _)| key == id)
            {
                return Err("The selected monitor output is unavailable. Choose another output in Record settings.".into());
            }
            self.session = Some(record::Session::start(config.clone())?);
            self.session_config = Some(config);
        }
        self.recording_started = Some(Instant::now());
        self.archive_session_started = Some(session_started);
        self.encoding_summary = encoding_label(&self.settings);
        self.recording_warning = None;
        if let Err(error) = self.begin_archive_window() {
            self.report_archive_error(error);
        }
        self.marker_count = 0;
        self.paused = false;
        self.remember_selection();
        Ok(())
    }

    fn report_archive_error(&mut self, error: archive::ArchiveError) {
        let detail =
            format!("Library update failed: {error}. Check the active library in Settings.");
        self.remember_close_error(&detail);
        self.recording_warning = Some(detail);
    }

    fn begin_archive_window(&mut self) -> archive::Result<()> {
        if self.archive_window.is_some() {
            return Ok(());
        }
        let Some(store) = self.archive.as_ref() else {
            return Ok(());
        };
        let title = self.scope_summary();
        let title = if title.is_empty() {
            "Recording"
        } else {
            title.as_str()
        };
        let window = store.create_window("capture", title)?;
        self.archive_window = Some(window.id.clone());
        store.set_window_folder(&window.id, &self.settings.folder.to_string_lossy())?;
        let mut sources = Vec::new();
        let selected: Vec<(u32, String)> = self
            .processes
            .iter()
            .filter(|process| self.selected.contains_key(&process.pid))
            .map(|process| (process.pid, process.name.clone()))
            .collect();
        for (pid, name) in &selected {
            let exe = self
                .recent_image(*pid)
                .map(|path| path.to_string_lossy().to_string());
            let created = self
                .selected
                .get(pid)
                .map(|value| (*value).min(i64::MAX as u64) as i64);
            let source = store.add_source(
                &window.id,
                archive::SourceKind::Process,
                name,
                exe.as_deref(),
                Some(*pid),
                created,
                None,
            )?;
            sources.push((source.id, name.clone()));
        }
        if self.settings.system {
            let source = store.add_source(
                &window.id,
                archive::SourceKind::System,
                "System audio",
                None,
                None,
                None,
                None,
            )?;
            sources.push((source.id, "System audio".into()));
        }
        if let Some(endpoint) = &self.settings.mic {
            let name = self
                .inputs
                .iter()
                .find(|(key, _)| key == endpoint)
                .map(|(_, name)| name.clone())
                .unwrap_or_else(|| "Microphone".into());
            let source = store.add_source(
                &window.id,
                archive::SourceKind::Microphone,
                &name,
                None,
                None,
                None,
                Some(endpoint),
            )?;
            sources.push((source.id, name));
        }
        self.archive_started = Some(self.archive_session_started.unwrap_or_else(archive::now_ms));
        self.archive_sources = sources;
        self.archive_seq = 0;
        self.archive_offset_ms = 0;
        self.rebuild_archive_policy();
        Ok(())
    }

    fn supervise_archive_sources(&mut self) {
        if self.archive_policy.is_none() || self.recording_started.is_none() {
            return;
        }
        let Some(started) = self.archive_started else {
            return;
        };
        let now = archive::now_ms();
        if now.saturating_sub(started) < 2_000 {
            return;
        }
        let labels: Vec<&str> = self
            .archive_sources
            .iter()
            .map(|(_, label)| label.as_str())
            .collect();
        let live = sources::processes().unwrap_or_default();
        let mut candidates = Vec::new();
        for process in &live {
            if !labels
                .iter()
                .any(|label| process.name.eq_ignore_ascii_case(label))
            {
                continue;
            }
            let Ok(created) = sources::process_identity(process.pid) else {
                continue;
            };
            candidates.push(Candidate::process(
                process.name.clone(),
                process.pid,
                created.min(i64::MAX as u64) as i64,
            ));
        }
        if self.settings.system {
            candidates.push(Candidate::system());
        }
        if let Some(endpoint) = &self.settings.mic
            && self.inputs.iter().any(|(key, _)| key == endpoint)
        {
            candidates.push(Candidate::microphone(endpoint.clone()));
        }
        let warning = {
            let Some(policy) = self.archive_policy.as_mut() else {
                return;
            };
            policy.tick(now, &candidates);
            policy
                .statuses()
                .iter()
                .find(|source| {
                    matches!(
                        &source.state,
                        SourceState::Backoff { .. } | SourceState::NeedsReview { .. }
                    )
                })
                .map(|source| format!("{}: {}", source.label, source.state.as_str()))
        };
        if self.recording_warning.is_none()
            && let Some(warning) = warning
        {
            self.recording_warning = Some(warning);
        }
        if self.restart_pending.is_none()
            && let Some(target) = self.plan_archive_restart()
        {
            self.begin_archive_restart(target);
        }
    }

    fn reconnect_source(&mut self) {
        let Some(policy) = self.archive_policy.as_ref() else {
            self.status = "Start recording before reconnecting a source.".into();
            return;
        };
        let targets: Vec<(u32, String)> = policy
            .statuses()
            .iter()
            .filter(|source| {
                matches!(
                    source.state,
                    SourceState::Backoff { .. } | SourceState::NeedsReview { .. }
                )
            })
            .filter_map(|source| source.pid.map(|pid| (pid, source.label.clone())))
            .collect();
        if targets.is_empty() {
            self.status = "No source is waiting for reconnection.".into();
            return;
        }
        let old_pids: Vec<u32> = targets.iter().map(|(pid, _)| *pid).collect();
        let live = sources::processes().unwrap_or_default();
        let candidate = live.iter().find(|process| {
            self.selected.contains_key(&process.pid)
                && !old_pids.contains(&process.pid)
                && targets
                    .iter()
                    .any(|(_, label)| process.name.eq_ignore_ascii_case(label))
        });
        let Some(process) = candidate else {
            self.status =
                "Select the replacement process in the list, then click Reconnect.".into();
            return;
        };
        let Some((old_pid, label)) = targets
            .iter()
            .find(|(_, label)| process.name.eq_ignore_ascii_case(label))
            .cloned()
        else {
            self.status = "No matching replacement process.".into();
            return;
        };
        let created = self.selected.get(&process.pid).copied().unwrap_or_default();
        if self.recording_started.is_some() {
            self.begin_archive_restart((old_pid, process.pid, created, label));
        } else {
            self.selected.remove(&old_pid);
            self.selected.insert(process.pid, created);
            self.rebuild_archive_policy();
            self.status = format!("Reconnected {label}.");
        }
    }

    fn plan_archive_restart(&self) -> Option<(u32, u32, u64, String)> {
        let policy = self.archive_policy.as_ref()?;
        for source in policy.statuses() {
            if !matches!(&source.state, SourceState::Backoff { .. }) {
                continue;
            }
            let Some(old_pid) = source.pid else {
                continue;
            };
            if !self.selected.contains_key(&old_pid) {
                continue;
            }
            let processes = sources::processes().ok()?;
            let mut candidates = processes.iter().filter(|process| {
                process.name.eq_ignore_ascii_case(&source.label)
                    && !self.selected.contains_key(&process.pid)
            });
            let Some(replacement) = candidates.next() else {
                continue;
            };
            if candidates.next().is_some() {
                continue;
            }
            let Some(created) = sources::process_identity(replacement.pid).ok() else {
                continue;
            };
            return Some((old_pid, replacement.pid, created, source.label.clone()));
        }
        None
    }

    fn begin_archive_restart(&mut self, target: (u32, u32, u64, String)) {
        let (old_pid, new_pid, created, label) = target;
        // Recording may follow its approved restart policy. A transcription grant
        // is for one process *instance*, and never follows that replacement.
        if self.live.is_some() {
            if let Err(error) = self.stop_live() {
                self.live_note = error;
                return;
            }
            self.live_note =
                "A program was replaced. Review and approve its new transcription scope.".into();
        }
        self.selected.remove(&old_pid);
        self.selected.insert(new_pid, created);
        if !self.processes.iter().any(|process| process.pid == new_pid) {
            self.processes.push(sources::Process {
                pid: new_pid,
                name: label.clone(),
                title: String::new(),
                active: true,
            });
        }
        let mut library_error = None;
        if let (Some(store), Some(window_id), Some(started)) = (
            self.archive.as_ref(),
            self.archive_window.clone(),
            self.archive_started,
        ) {
            let offset = archive::now_ms().saturating_sub(started);
            for (source_id, source_label) in &self.archive_sources {
                if source_label == &label {
                    if let Err(error) = store.set_coverage(
                        &window_id,
                        source_id,
                        archive::CoverageState::SourceEnded,
                        offset,
                        Some("source restarted"),
                    ) {
                        library_error = Some(error);
                    }
                }
            }
        }
        if let Some(error) = library_error {
            self.report_archive_error(error);
        }
        if let Some(session) = &self.session {
            let _ = session.stop_recording();
        }
        self.retire_if_stopped();
        self.recording_started = None;
        self.restart_pending = Some(label.clone());
        self.status = format!("Source lost; restarting {label}");
    }

    fn commit_archive_recording(&mut self, path: &std::path::Path) -> archive::Result<()> {
        let (Some(store), Some(window_id), Some(started)) = (
            self.archive.as_ref(),
            self.archive_window.clone(),
            self.archive_started,
        ) else {
            return Ok(());
        };
        let mut segments = Vec::new();
        let manifest_path = path.with_extension("segments.jsonl");
        if let Ok(text) = std::fs::read_to_string(&manifest_path) {
            for line in text.lines() {
                let Ok(value) = serde_json::from_str::<serde_json::Value>(line) else {
                    continue;
                };
                let (Some(segment_path), Some(start_frame), Some(frames)) = (
                    value.get("path").and_then(|value| value.as_str()),
                    value.get("start_frame").and_then(|value| value.as_u64()),
                    value.get("frames").and_then(|value| value.as_u64()),
                ) else {
                    continue;
                };
                segments.push((segment_path.to_string(), start_frame, frames));
            }
        }
        if segments.is_empty() {
            let session_started = self.archive_session_started.unwrap_or(started);
            let frames =
                ((archive::now_ms() - session_started).max(0) as u64) * record::SAMPLE_RATE / 1000;
            segments.push((path.to_string_lossy().to_string(), 0, frames));
        }
        let base = self.archive_seq;
        let target = archive_source_index(&self.archive_sources, path);
        let selected_sources: Vec<&String> = match target {
            Some(index) => vec![&self.archive_sources[index].0],
            None => self
                .archive_sources
                .iter()
                .map(|(source_id, _)| source_id)
                .collect(),
        };
        let mut first_error = None;
        for (index, (segment_path, start_frame, frames)) in segments.iter().enumerate() {
            let start_ms =
                (*start_frame as i64) * 1000 / record::SAMPLE_RATE as i64 + self.archive_offset_ms;
            let duration_ms = (*frames as i64) * 1000 / record::SAMPLE_RATE as i64;
            let bytes = std::fs::metadata(segment_path)?.len().min(i64::MAX as u64) as i64;
            let hash = archive::sha256_file(std::path::Path::new(segment_path))?;
            for source_id in &selected_sources {
                let segment = store.add_segment(archive::NewSegment {
                    window_id: &window_id,
                    source_id: source_id.as_str(),
                    seq: base + index as i64,
                    path: segment_path,
                    start_ms,
                    duration_ms,
                    bytes,
                    sha256: &hash,
                });
                let failed = segment.is_err();
                if let Err(error) = segment {
                    first_error.get_or_insert(error);
                }
                if let Err(error) = store.set_coverage(
                    &window_id,
                    source_id,
                    if failed {
                        archive::CoverageState::Failed
                    } else {
                        archive::CoverageState::Complete
                    },
                    0,
                    failed.then_some("segment commit failed"),
                ) {
                    first_error.get_or_insert(error);
                }
            }
        }
        self.archive_seq += segments.len() as i64;
        first_error.map_or(Ok(()), Err)
    }

    fn fail_archive_recording(&mut self, error: &str) -> archive::Result<()> {
        let (Some(store), Some(window_id)) = (self.archive.as_ref(), self.archive_window.clone())
        else {
            return Ok(());
        };
        for (source_id, _) in &self.archive_sources {
            store.set_coverage(
                &window_id,
                source_id,
                archive::CoverageState::Failed,
                0,
                Some(error),
            )?;
        }
        Ok(())
    }

    fn finish_archive_window(&mut self) {
        self.archive_policy = None;
        self.archive_offset_ms = 0;
        self.archive_session_started = None;
        self.restart_pending = None;
        let Some(store) = self.archive.as_ref() else {
            return;
        };
        let Some(window_id) = self.archive_window.take() else {
            return;
        };
        let result = (|| -> archive::Result<()> {
            let coverage = store.coverage(&window_id)?;
            let state = if !coverage.is_empty()
                && coverage
                    .iter()
                    .all(|source| source.state == archive::CoverageState::Complete)
            {
                archive::WindowState::Complete
            } else if coverage.iter().any(|source| {
                matches!(
                    source.state,
                    archive::CoverageState::Complete | archive::CoverageState::Silent
                )
            }) {
                archive::WindowState::Partial
            } else {
                archive::WindowState::Failed
            };
            store.close_window(&window_id, state)?;
            store.enqueue(
                archive::JobKind::Transcribe,
                &format!("transcribe:{window_id}"),
                &serde_json::json!({ "window_id": window_id }).to_string(),
            )?;
            Ok(())
        })();
        if let Err(error) = result {
            self.report_archive_error(error);
        }
        self.archive_started = None;
        self.archive_sources.clear();
        self.archive_seq = 0;
    }

    fn scope_summary(&self) -> String {
        let mut names: Vec<_> = self
            .processes
            .iter()
            .filter(|p| self.selected.contains_key(&p.pid))
            .map(|p| format!("{} (PID {})", p.name, p.pid))
            .collect();
        if self.settings.system {
            names.push("System audio".into());
        }
        if let Some(id) = &self.settings.mic {
            let name = self
                .inputs
                .iter()
                .find(|(key, _)| key == id)
                .map(|(_, name)| name.as_str())
                .unwrap_or("Unavailable");
            names.push(format!("Microphone: {name}"));
        }
        names.join(" · ")
    }

    fn update_timer(&self, view: &View) {
        let needed = !self.close_ready()
            || self.recents.needs_tick()
            || self.local_batch.needs_tick()
            || self.live_grant.is_some()
            || self.catch_up.is_some()
            || self.catch_up_due;
        if self.timer_on.get() == needed {
            return;
        }
        unsafe {
            if needed {
                self.timer_on
                    .set(SetTimer(view.hwnd, SESSION_TIMER, 250, ptr::null()) != 0);
            } else {
                KillTimer(view.hwnd, SESSION_TIMER);
                self.timer_on.set(false);
            }
        }
    }

    pub fn command(&mut self, view: &View, id: i32, notification: u16) {
        let locked = self.session.is_some() || self.live.is_some();
        if self.closing {
            if notification == BN_CLICKED
                && matches!(
                    id,
                    LIVE_CANCEL_PENDING | LIVE_OPEN_TEXT | LIVE_OPEN_FOLDER | LIVE_STOP
                )
            {
                self.live_command(view, id);
                self.show_status(view);
            }
            return;
        }
        if id == LIVE_OUTPUT_DIR && notification == EN_CHANGE as u16 {
            let folder = PathBuf::from(text(view, id).trim());
            let empty = folder.as_os_str().is_empty();
            self.choose_transcript_folder(live::editing_local_folder(view), folder);
            if empty {
                self.update_live_folder_hint(view);
            }
            self.refresh_live_scope(view);
            return;
        }
        if id == FOLDER && notification == EN_CHANGE as u16 && !locked {
            self.settings.folder = PathBuf::from(text(view, id));
            self.refresh_live_scope(view);
            return;
        }
        if notification == EN_CHANGE as u16
            && matches!(
                id,
                LIVE_ENDPOINT | LIVE_MODEL | LIVE_KEY_ENV | LIVE_SPEAKER_CONFIG
            )
        {
            if self.live.is_none() {
                self.transcription_connection_changed(view);
            }
            self.refresh_live_scope(view);
            return;
        }
        if LOCAL_PANEL.contains(&id) {
            self.local_batch
                .command(view, id, notification, &self.transcript_folders.portable);
            self.update_timer(view);
            return;
        }
        if self.recent_command(view, id, notification) {
            self.refresh_live_scope(view);
            self.update_timer(view);
            return;
        }
        if !locked
            && [SYSTEM, MIC, PROCESS_LIST, LOAD].contains(&id)
            && [LBN_SELCHANGE, BN_CLICKED].contains(&notification)
        {
            self.recents.manual_source_choice();
        }
        if !locked
            && ((id == MIC && notification == CBN_SELCHANGE)
                || (matches!(id, MONITOR | APP_GAIN | MIC_GAIN) && notification == CBN_SELCHANGE)
                || (matches!(id, SYSTEM | MONITOR_ONLY) && notification == BN_CLICKED))
        {
            self.read_controls(view);
        }
        if !locked && id == PROCESS_LIST && notification == LBN_SELCHANGE {
            self.update_selection(view);
            self.refresh_live_scope(view);
            self.show_status(view);
            return;
        }
        if !accepts_command(id, locked) {
            return;
        }
        if id == PROFILE && notification == CBN_SELCHANGE {
            let index = msg(view, PROFILE, CB_GETCURSEL, 0, 0);
            if let Some(profile) = prefs::ENCODING_PROFILES.get(index as usize) {
                profile.apply(&mut self.settings);
                self.sync_encoding(view);
            } else {
                // Custom describes an unmatched encoding and does not apply settings.
                self.sync_profile(view);
            }
        } else if id == FORMAT && notification == CBN_SELCHANGE {
            select_format(&mut self.settings, selected(view, FORMAT));
            self.sync_encoding(view);
        } else if id == BITRATE && notification == CBN_SELCHANGE {
            let n = selected(view, BITRATE);
            match self.settings.format.as_str() {
                "opus" | "opus-speech" => {
                    self.settings.opus_kbps = OPUS_BITRATES[n.min(OPUS_BITRATES.len() - 1)]
                }
                "mp3" => {
                    self.settings.mp3_kbps = if self.settings.channels == 1 {
                        MP3_BITRATES[0]
                    } else {
                        MP3_BITRATES[n.min(MP3_BITRATES.len() - 1)]
                    }
                }
                "flac" => {
                    self.settings.flac_level = FLAC_LEVELS[n.min(FLAC_LEVELS.len() - 1)] as u8
                }
                _ => {}
            }
            self.sync_profile(view);
        } else if id == SAMPLE && notification == CBN_SELCHANGE && self.settings.format == "wav" {
            self.settings.wav_rate =
                SAMPLE_RATES[selected(view, SAMPLE).min(SAMPLE_RATES.len() - 1)];
            self.sync_bitrate(view);
            self.sync_profile(view);
        } else if id == CHANNEL && notification == CBN_SELCHANGE {
            self.settings.channels = if selected(view, CHANNEL) == 0 { 1 } else { 2 };
            self.sync_encoding(view);
        } else if id == FILTER && notification == BN_CLICKED {
            self.settings.active_only = checked(view, FILTER);
            self.process_list(view);
        } else if id == REFRESH && notification == BN_CLICKED {
            self.read_controls(view);
            self.refresh_recent_sources(view);
            self.update_timer(view);
        } else if id == RECONNECT && notification == BN_CLICKED {
            self.reconnect_source();
            self.show_status(view);
        } else if id == BROWSE && notification == BN_CLICKED {
            if let Some(path) = rfd::FileDialog::new()
                .set_directory(text(view, FOLDER))
                .pick_folder()
            {
                self.settings.folder = path;
                set_text(view, FOLDER, &self.settings.folder.to_string_lossy());
            }
        } else if id == LIVE_BROWSE && self.live.is_none() && notification == BN_CLICKED {
            let local = live::editing_local_folder(view);
            let mut dialog = rfd::FileDialog::new();
            if let Ok(folder) = self.effective_live_folder(local) {
                dialog = dialog.set_directory(folder);
            }
            if let Some(folder) = dialog.pick_folder() {
                set_text(view, LIVE_OUTPUT_DIR, &folder.to_string_lossy());
                self.choose_transcript_folder(local, folder);
            }
        } else if matches!(id, LOAD_LIVE_CONFIG | SAVE_LIVE_CONFIG)
            && self.live.is_none()
            && notification == BN_CLICKED
        {
            self.transcription_config_command(view, id);
        } else if [
            LIVE_TOGGLE,
            LIVE_STOP,
            LIVE_CONSENT,
            LIVE_PEOPLE,
            LIVE_SERVER,
            LIVE_DETAILS,
            LIVE_TEXT,
            LIVE_AUDIO,
            LIVE_SPEAKERS,
            LIVE_CANCEL_PENDING,
            JUMP_TO_LIVE,
            LIVE_OPEN_TEXT,
            LIVE_OPEN_FOLDER,
        ]
        .contains(&id)
            && notification == BN_CLICKED
        {
            self.live_command(view, id);
            self.state_controls(view);
            self.update_timer(view);
        } else if [SAVE, LOAD, DELETE].contains(&id) && notification == BN_CLICKED {
            self.read_controls(view);
            let name = text(view, PRESET);
            let result = if id == SAVE {
                self.save_names();
                prefs::save_preset(&name, &self.settings).map(|_| "Setup saved".to_owned())
            } else if id == LOAD {
                prefs::load_preset(&name).map(|mut settings| {
                    settings.transcript_output_folder =
                        self.settings.transcript_output_folder.take();
                    self.settings = settings;
                    self.missing = self.settings.process_names.clone();
                    self.selected.clear();
                    "Setup loaded".to_owned()
                })
            } else {
                let question = format!("Delete setup \"{name}\"?");
                if unsafe {
                    MessageBoxW(
                        view.hwnd as Hwnd,
                        wide(&question).as_ptr(),
                        wide("Delete setup").as_ptr(),
                        0x24,
                    )
                } != 6
                {
                    return;
                }
                prefs::delete_preset(&name).map(|_| "Setup deleted".to_owned())
            };
            self.status = result.unwrap_or_else(|e| e);
            self.sync_full(view);
            set_text(view, PRESET, &name);
        } else if id == PAUSE && notification == BN_CLICKED {
            if let Some(session) = &self.session {
                self.paused = !self.paused;
                session.pause(self.paused);
            }
            self.state_controls(view);
        } else if id == MARK && notification == BN_CLICKED {
            if let Some(session) = &self.session {
                let number = self.marker_count + 1;
                match session.mark(&format!("Marker {number}")) {
                    Ok(()) => self.marker_count = number,
                    Err(error) => unsafe {
                        MessageBoxW(
                            view.hwnd as Hwnd,
                            wide(&error).as_ptr(),
                            wide("Could not add marker").as_ptr(),
                            0x10,
                        );
                    },
                }
            }
        }
        if matches!(notification, BN_CLICKED | CBN_SELCHANGE)
            && matches!(
                id,
                RECONNECT
                    | LIVE_TEXT
                    | LIVE_AUDIO
                    | MIC
                    | SYSTEM
                    | MONITOR_ONLY
                    | MONITOR
                    | APP_GAIN
                    | MIC_GAIN
                    | BROWSE
                    | LOAD
                    | LOAD_LIVE_CONFIG
                    | LIVE_BROWSE
                    | LIVE_TOGGLE
                    | LIVE_STOP
                    | LIVE_CONSENT
                    | LIVE_PEOPLE
                    | LIVE_SERVER
                    | LIVE_DETAILS
                    | LIVE_GATE
                    | LIVE_TIMESTAMPS
                    | LIVE_SPEAKERS
            )
        {
            self.apply_pending_setup(view);
            self.refresh_live_scope(view);
        }
        self.show_status(view);
    }

    pub(super) fn live_preview_scrolled(&mut self, view: &View) {
        let first_line = msg(view, LIVE_PREVIEW, EM_GETFIRSTVISIBLELINE, 0, 0) as i32;
        if self
            .live_reading
            .user_scrolled(first_line, text_selection(view, LIVE_PREVIEW))
        {
            self.state_controls(view);
            self.show_status(view);
        }
    }

    fn retire_if_stopped(&mut self) {
        if self
            .session
            .as_ref()
            .is_some_and(|s| !s.recording() && !s.transcribing())
        {
            self.retiring
                .push(self.session.take().expect("stopped capture"));
        }
    }

    fn stop_recording(&mut self, view: &View) {
        self.restart_pending = None;
        if let Some(session) = &self.session {
            let stop = if self.settings.monitor_only {
                session.stop_both()
            } else {
                session.stop_recording()
            };
            if let Err(error) = stop {
                self.status = error;
                self.show_status(view);
                return;
            }
        }
        self.status = if self.settings.monitor_only {
            "Monitoring stopped".into()
        } else {
            format!("Finishing recording  |  {}", self.settings.folder.display())
        };
        self.retire_if_stopped();
        self.recording_started = None;
        self.paused = false;
        self.state_controls(view);
        self.show_status(view);
    }

    fn remember_close_error(&mut self, detail: &str) {
        if self.closing && !self.close_errors.iter().any(|error| error == detail) {
            self.close_errors.push(detail.to_owned());
        }
    }

    fn recording_completed(&mut self, result: Result<PathBuf, String>) {
        let status = match &result {
            Ok(path) => format!("Recording saved  |  {}", path.display()),
            Err(error) => {
                let detail = format!("Recording failed  |  {error}");
                self.remember_close_error(&detail);
                if self.recording() {
                    self.recording_warning = Some(format!("Earlier recording failed: {error}"));
                }
                detail
            }
        };
        let archived = match &result {
            Ok(path) => self.commit_archive_recording(path),
            Err(error) => self.fail_archive_recording(error),
        };
        if let Err(error) = archived {
            self.report_archive_error(error);
        }
        if !self.recording() {
            self.status = status;
        }
    }

    fn session_ended(&mut self, mut session: record::Session, current: bool) {
        let joined = session.stop();
        while let Some(result) = session.take_recording_result() {
            self.recording_completed(result);
        }
        if let Err(error) = joined {
            self.recording_completed(Err(error));
        }
        if !current && (self.session.is_some() || !self.retiring.is_empty()) {
            return;
        }
        if self.restart_pending.is_none()
            && self.recording_started.is_some()
            && self.archive_policy.is_some()
        {
            self.supervise_archive_sources();
            if self.restart_pending.is_none()
                && let Some(target) = self.plan_archive_restart()
            {
                self.begin_archive_restart(target);
            }
        }
        if let Some(label) = self.restart_pending.take() {
            if let Some(started) = self.archive_started {
                self.archive_offset_ms = archive::now_ms().saturating_sub(started);
            }
            match self
                .config()
                .and_then(|config| self.start_recording(config))
            {
                Ok(()) => {
                    self.rebuild_archive_policy();
                    self.status = format!("Recording restarted  |  {label}");
                }
                Err(error) => {
                    self.recording_warning = Some(format!("Restart failed: {error}"));
                    self.finish_archive_window();
                }
            }
        } else {
            self.finish_archive_window();
        }
    }

    fn take_close_error(&mut self) -> Option<String> {
        if self.close_errors.is_empty() {
            return None;
        }
        if let Some((interval, recovery)) = self.close_recovery.take() {
            self.live_reading.begin_interval(interval.clone());
            self.last_live_interval = Some(interval);
            self.last_live = recovery;
            self.live_note = "Review transcript recovery".into();
        }
        self.closing = false;
        let errors = std::mem::take(&mut self.close_errors).join("\n");
        Some(format!(
            "{errors}\n\nReview the output. Close the window again to exit."
        ))
    }

    pub fn live_active(&self) -> bool {
        self.live.is_some()
    }

    pub fn open_local_panel(&mut self, view: &View) {
        if view.local_live_page() {
            self.local_batch.controls(view);
        } else {
            self.local_batch.open(view);
        }
        self.refresh_live_controls(view);
        self.update_timer(view);
    }

    pub fn refresh_live_controls(&mut self, view: &View) {
        self.sync_transcript_folder(view);
        self.refresh_live_scope(view);
        self.state_controls(view);
        self.show_live(view);
    }

    fn pause_catch_up(&mut self, view: &View) -> Result<(), String> {
        if let Some(job) = &mut self.catch_up {
            job.stop()
                .map_err(|e| format!("Cannot stop the library catch-up worker: {e}"))?;
            self.catch_up = None;
            self.catch_up_due = !self.closing;
            // A transaction may have committed since the last progress message.
            view.library_changed();
            view.show_library_status("");
        }
        Ok(())
    }

    /// Settings must finish stopping any old People replay before it confirms Apply.
    pub fn stop_catch_up_for_settings(&mut self, view: &View) -> Result<(), String> {
        self.pause_catch_up(view)?;
        self.catch_up_text_only = true;
        Ok(())
    }

    // Bring earlier recordings into the library while nothing is being captured.
    fn poll_catch_up(&mut self, view: &View) {
        let busy = self.closing || !self.capture_idle();
        if busy {
            if let Err(error) = self.pause_catch_up(view) {
                view.show_library_status(&error);
            }
            return;
        }
        if let Some(job) = &mut self.catch_up {
            let (step, exited) = job.poll();
            if let Some(step) = step {
                let added = step.recordings + step.transcripts + step.people;
                if added != self.catch_up_added {
                    self.catch_up_added = added;
                    view.library_changed();
                }
                // A run that found nothing new has nothing to say.
                let quiet = step.phase == catchup::Phase::Done && added == 0;
                view.show_library_status(if quiet { "" } else { &step.message });
            }
            if exited {
                self.catch_up = None;
                self.catch_up_text_only = false;
            }
        } else if self.catch_up_due
            && self.local_batch.people_status() != "checking"
            && let Some(target) = &self.archive_target
        {
            self.catch_up_due = false;
            self.catch_up_added = 0;
            let people = !self.catch_up_text_only
                && self.local_batch.people_status() == "ready"
                && audio_capture::library::load().is_ok_and(|settings| settings.prefer_people)
                && audio_capture::library::next_archive_path()
                    .is_ok_and(|next| next == target.path);
            match crate::worker_launch::CatchUp::start(target, people) {
                Ok(job) => self.catch_up = Some(job),
                Err(error) => view.show_library_status(&error),
            }
        }
    }

    pub fn tick(&mut self, view: &View) {
        let model_was_ready = self.local_batch.model_ready();
        let people_was_ready = self.local_batch.people_status();
        self.local_batch.poll(view);
        self.poll_catch_up(view);
        if self.closing && (self.session.is_some() || self.live.is_some()) {
            self.stop_both();
        }
        self.supervise_archive_sources();
        let sources_changed = self.poll_recent_sources(view);
        let live_model_changed = self.local_batch.model_ready() != model_was_ready
            || self.local_batch.people_status() != people_was_ready;
        if self.archive_target.is_some()
            && !matches!(people_was_ready, "checking" | "ready")
            && self.local_batch.people_status() == "ready"
        {
            // Voice models that were just installed let earlier recordings fill People.
            self.catch_up_due = true;
        }
        let check_grant = self.live_grant.is_some()
            && self
                .scope_checked_at
                .is_none_or(|at| at.elapsed().as_secs() >= 1);
        if sources_changed || live_model_changed || check_grant {
            self.refresh_live_scope(view);
        }
        if self.close_ready()
            && !self.closing
            && !sources_changed
            && !live_model_changed
            && !check_grant
        {
            self.update_timer(view);
            return;
        }
        let mut index = 0;
        while index < self.retiring.len() {
            if self.retiring[index].is_finished() {
                let ended = self.retiring.remove(index);
                self.session_ended(ended, false);
            } else {
                index += 1;
            }
        }
        if self.session.as_ref().is_some_and(|s| s.is_finished()) {
            if let Some(ended) = self.session.take() {
                self.session_ended(ended, true);
            }
            self.paused = false;
            self.recording_started = None;
            set_levels(view, "Source levels appear during capture.");
        }
        if self.recording_started.is_some() && !self.settings.monitor_only && !self.recording() {
            self.recording_started = None;
            if let Some(session) = &self.session {
                self.status = session.status();
            }
        }
        self.poll_live(view);
        if self.apply_pending_setup(view) || self.activity_scope_changed() {
            self.refresh_live_scope(view);
        }
        if let Some(session) = &self.session {
            set_levels(view, &session.levels());
            if let Some(result) = session.take_recording_result() {
                self.recording_completed(result);
            }
        }
        self.state_controls(view);
        self.show_status(view);
        self.update_timer(view);
        if self.closing && self.close_ready() {
            unsafe {
                windows_sys::Win32::UI::WindowsAndMessaging::PostMessageW(
                    view.hwnd,
                    windows_sys::Win32::UI::WindowsAndMessaging::WM_CLOSE,
                    0,
                    0,
                );
            }
        }
    }

    fn capture_idle(&self) -> bool {
        self.session.is_none()
            && self.live.is_none()
            && self.finishing.is_empty()
            && self.retiring.is_empty()
    }

    pub fn close_ready(&self) -> bool {
        self.capture_idle() && !self.local_batch.approving()
    }

    pub fn shutdown(&mut self, view: &View) -> Result<(), String> {
        self.drain_library_setup(view);
        let mut errors = Vec::new();
        if !self.close_ready() {
            if !self.closing {
                self.closing = true;
                self.stop_both();
                self.state_controls(view);
                self.show_status(view);
                self.update_timer(view);
            }
            return Ok(());
        }
        self.paused = false;
        if let Some(error) = self.take_close_error() {
            self.status = error.clone();
            self.state_controls(view);
            self.show_status(view);
            return Err(error);
        }
        self.apply_pending_setup(view);
        self.read_controls(view);
        self.save_names();
        if !self.settings_load_failed {
            if let Err(error) = prefs::save(&self.settings) {
                errors.push(format!("Settings: {error}"));
            }
        }
        if errors.is_empty() {
            Ok(())
        } else {
            self.closing = false;
            let error = errors.join("\n");
            self.status = error.clone();
            self.state_controls(view);
            self.show_status(view);
            Err(error)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn running_catch_up(app: &mut Controller) -> std::os::windows::io::OwnedHandle {
        use std::os::windows::io::AsHandle;
        use std::process::{Command, Stdio};
        // The child stays alive until it receives a line or its owner actually terminates it.
        let child = Command::new("cmd.exe")
            .args(["/d", "/q", "/c", "set /p hold="])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        let handle = child.as_handle().try_clone_to_owned().unwrap();
        app.catch_up = Some(crate::worker_launch::CatchUp::from_test_child(child));
        handle
    }

    fn assert_stopped(handle: &std::os::windows::io::OwnedHandle) {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::{
            Foundation::WAIT_OBJECT_0, System::Threading::WaitForSingleObject,
        };
        assert_eq!(
            unsafe { WaitForSingleObject(handle.as_raw_handle(), 0) },
            WAIT_OBJECT_0
        );
    }

    #[test]
    fn settings_revocation_reaps_the_old_worker_before_returning() {
        let mut app = Controller::for_live_reading_test();
        let handle = running_catch_up(&mut app);
        app.stop_catch_up_for_settings(&View::headless()).unwrap();
        assert_stopped(&handle);
        assert!(app.catch_up.is_none() && app.catch_up_due && app.catch_up_text_only);
    }

    #[test]
    fn recording_uses_the_verified_config_and_blocks_catch_up_until_its_result_is_collected() {
        let mut app = Controller::for_live_reading_test();
        let mut config = app.selected_config(false).unwrap();
        let endpoint = "fixture:unavailable-render-endpoint";
        // No real output or input: the writer cannot use an executable as a directory
        // and this synthetic endpoint cannot acquire a playback device.
        config.folder = std::env::current_exe().unwrap();
        config.inputs = vec![(
            "System audio".into(),
            capture::Input::SystemEndpoint(endpoint.into()),
            1.0,
        )];
        config.monitor = None;
        config.monitor_only = false;
        config.separate = true;
        app.start_recording(config).unwrap();
        assert!(matches!(&app.session_config.as_ref().unwrap().inputs[0].1,
            capture::Input::SystemEndpoint(id) if id == endpoint));
        let session = app.session.take().unwrap();
        app.retiring.push(session);
        let handle = running_catch_up(&mut app);
        let view = View::headless();
        app.poll_catch_up(&view);
        assert_stopped(&handle);
        assert!(app.catch_up.is_none() && app.catch_up_due);
        let session = app.retiring.pop().unwrap();
        app.session_ended(session, false);
        assert!(app.capture_idle());
    }

    #[test]
    fn close_reports_failed_publication_once_and_restores_the_recovery_path() {
        let mut app = Controller::for_live_reading_test();
        app.closing = true;
        app.recording_completed(Err("first.wav: disk full".into()));
        let partial = PathBuf::from("first.partial.txt");
        app.transcript_completed(
            "first".into(),
            LiveStatus {
                path: Some(partial.clone()),
                ..Default::default()
            },
            Some("Output folder is unavailable".into()),
        );
        app.recording_completed(Ok(PathBuf::from("second.wav")));
        app.transcript_completed(
            "second".into(),
            LiveStatus {
                state: "complete".into(),
                path: Some("second.txt".into()),
                ..Default::default()
            },
            None,
        );
        let error = app
            .take_close_error()
            .expect("A failed save must interrupt close");
        assert!(error.contains("first.wav: disk full"));
        assert!(error.contains("Output folder is unavailable"));
        assert!(error.contains("first.partial.txt"));
        assert_eq!(app.last_live.path, Some(partial));
        assert_eq!(app.live_reading.interval(), Some("first"));
        assert!(!app.closing);
        assert!(app.close_ready());
        assert!(
            app.take_close_error().is_none(),
            "An explicit second close can exit"
        );
    }

    #[test]
    fn activity_controls_stay_available_while_sources_are_locked() {
        assert!(accepts_command(PROCESS_LIST, false));
        assert!(!accepts_command(PROCESS_LIST, true));
        assert!(!accepts_command(FOLDER, true));
        for id in [LIVE_TOGGLE, LIVE_STOP, LIVE_TEXT, LIVE_AUDIO, PAUSE, MARK] {
            assert!(accepts_command(id, true));
        }
    }

    fn process(pid: u32, name: &str) -> sources::Process {
        sources::Process {
            pid,
            name: name.to_owned(),
            title: String::new(),
            active: true,
        }
    }

    #[test]
    fn gain_control_preserves_legacy_percentages() {
        for percent in 0..=100 {
            let saved = percent as f32 / 100.0;
            let read_back = gain_value(gain_index(saved));
            assert!((saved - read_back).abs() < f32::EPSILON);
        }
        assert_eq!(gain_index(0.34), 34);
        assert!((gain_value(34) - 0.34).abs() < f32::EPSILON);
    }

    #[test]
    fn speech_format_selects_mono_and_preserves_bitrate() {
        let mut settings = prefs::Settings {
            format: "opus".into(),
            channels: 2,
            opus_kbps: 32,
            ..Default::default()
        };
        select_format(&mut settings, 4);
        assert_eq!(settings.format, "opus-speech");
        assert_eq!(settings.channels, 1);
        assert_eq!(settings.opus_kbps, 32);
        select_format(&mut settings, 2);
        assert_eq!(settings.format, "opus");
        assert_eq!(settings.opus_kbps, 32);
    }

    #[test]
    fn recording_readout_preserves_profile_and_shows_effective_wav_rate() {
        let mut settings = prefs::Settings::default();
        let original = settings.clone();
        assert_eq!(encoding_label(&settings), "Speech (Opus 32 kbps mono)");
        assert_eq!(settings, original);
        settings.format = "opus-speech".into();
        assert_eq!(encoding_label(&settings), "Speech DTX (Opus 32 kbps mono)");
        settings.format = "wav".into();
        settings.wav_rate = 16_000;
        assert_eq!(encoding_label(&settings), "WAV 16000 Hz mono");
        settings.wav_rate = 0;
        assert_eq!(encoding_label(&settings), "WAV 48000 Hz mono (Auto)");
        assert_eq!(settings.wav_rate, 0);
        settings.channels = 2;
        settings.wav_rate = 44_100;
        assert_eq!(encoding_label(&settings), "WAV 44100 Hz stereo");
    }

    #[test]
    fn refresh_keeps_selected_identity_without_matching_same_name_siblings() {
        let old = vec![process(10, "app.exe"), process(20, "app.exe")];
        let current = vec![process(10, "app.exe"), process(20, "app.exe")];
        let mut selected = HashMap::from([(10, 101)]);
        let expired = retain_live_selections(&mut selected, &old, &current, |pid| match pid {
            10 => Ok(101),
            20 => Ok(202),
            _ => Err("Missing process".into()),
        });
        assert_eq!(selected, HashMap::from([(10, 101)]));
        assert!(expired.is_empty());

        // A reused PID and a surviving same-name sibling must not be selected.
        let expired = retain_live_selections(&mut selected, &old, &current, |pid| match pid {
            10 => Ok(999),
            20 => Ok(202),
            _ => Err("Missing process".into()),
        });
        assert!(selected.is_empty());
        assert_eq!(expired, vec!["app.exe (PID 10)"]);
    }

    #[test]
    fn refresh_removes_a_disappeared_pid() {
        let old = vec![process(10, "app.exe"), process(20, "app.exe")];
        let current = vec![process(20, "app.exe")];
        let mut selected = HashMap::from([(10, 101)]);
        let expired = retain_live_selections(&mut selected, &old, &current, |_| {
            panic!("identity query for a disappeared process")
        });
        assert!(selected.is_empty());
        assert_eq!(expired, vec!["app.exe (PID 10)"]);
    }

    #[test]
    #[ignore = "requires a Windows audio device and the ac_source example"]
    fn live_process_restart_keeps_window_clock() {
        use std::process::Command;
        use std::thread;
        use std::time::{Duration, Instant};

        let test_exe = std::env::current_exe().expect("test executable");
        let release = test_exe
            .parent()
            .and_then(|deps| deps.parent())
            .expect("target/release");
        let source_exe = release.join("examples").join("ac_source.exe");
        assert!(source_exe.is_file(), "missing {}", source_exe.display());

        let root = std::env::temp_dir().join(format!("ac-restart-{}", std::process::id()));
        std::fs::create_dir_all(&root).expect("test folder");
        let test_archive = root.join("archive.db");

        let mut settings = prefs::Settings::historical_defaults();
        settings.folder = root.join("out");
        settings.system = false;
        let mut app = Controller::assemble(
            settings,
            String::new(),
            false,
            Some(archive::Store::open(&test_archive).expect("fixture archive")),
        )
        .expect("fixture archive identity");
        let view = View::headless();

        let mut child = Command::new(&source_exe).spawn().expect("source");
        thread::sleep(Duration::from_secs(2));
        let deadline = Instant::now() + Duration::from_secs(10);
        let (pid, created) = loop {
            if let Some(process) =
                sources::processes()
                    .unwrap_or_default()
                    .into_iter()
                    .find(|process| {
                        process.name.eq_ignore_ascii_case("ac_source.exe") && process.active
                    })
            {
                if let Ok(created) = sources::process_identity(process.pid) {
                    break (process.pid, created);
                }
            }
            assert!(Instant::now() < deadline, "source did not appear");
            thread::sleep(Duration::from_millis(200));
        };
        app.processes = vec![sources::Process {
            pid,
            name: "ac_source.exe".into(),
            title: String::new(),
            active: true,
        }];
        app.selected.insert(pid, created);
        app.start_recording(app.config().unwrap())
            .expect("start recording");
        assert!(app.recording(), "recorder did not start: {}", app.status);
        thread::sleep(Duration::from_secs(3));

        child.kill().expect("kill first source");
        let _ = child.wait();
        let mut replacement = Command::new(&source_exe).spawn().expect("replacement");
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if sources::processes()
                .unwrap_or_default()
                .into_iter()
                .any(|process| {
                    process.pid != pid && process.name.eq_ignore_ascii_case("ac_source.exe")
                })
            {
                break;
            }
            assert!(Instant::now() < deadline, "replacement did not appear");
            thread::sleep(Duration::from_millis(100));
        }
        let deadline = Instant::now() + Duration::from_secs(30);
        while Instant::now() < deadline {
            app.supervise_archive_sources();
            let mut index = 0;
            while index < app.retiring.len() {
                if app.retiring[index].is_finished() {
                    let ended = app.retiring.remove(index);
                    app.session_ended(ended, false);
                } else {
                    index += 1;
                }
            }
            if app
                .session
                .as_ref()
                .is_some_and(|session| session.is_finished())
            {
                let ended = app.session.take().expect("finished session");
                app.session_ended(ended, true);
            }
            if app.archive_offset_ms > 0 && app.session.is_some() {
                break;
            }
            thread::sleep(Duration::from_millis(200));
        }
        assert!(
            app.archive_offset_ms > 0,
            "restart was not scheduled: {}",
            app.status
        );

        let window = app.archive_window.clone().expect("archive window");
        app.stop_recording(&view);
        let deadline = Instant::now() + Duration::from_secs(20);
        while Instant::now() < deadline && !app.close_ready() {
            app.tick(&view);
            thread::sleep(Duration::from_millis(200));
        }
        let _ = replacement.kill();
        let _ = replacement.wait();

        eprintln!(
            "archive={} path={:?} window={:?} status={}",
            app.archive.is_some(),
            test_archive,
            app.archive_window,
            app.status
        );
        let segments = app
            .archive
            .as_ref()
            .expect("archive")
            .list_segments(&window)
            .expect("segments");
        assert!(
            segments.len() >= 2,
            "expected two segments, got {}",
            segments.len()
        );
        assert_eq!(segments[0].start_ms, 0);
        assert!(segments[1].start_ms > 0, "second segment reset the clock");
        let first_end = segments[0].start_ms + segments[0].duration_ms;
        assert!(
            segments[1].start_ms + 250 >= first_end,
            "segments overlap: first ends at {first_end}, second starts at {}",
            segments[1].start_ms
        );
    }

    #[test]
    fn archive_source_index_matches_separate_outputs() {
        let sources = vec![
            ("s1".to_string(), "Microsoft Teams".to_string()),
            ("s2".to_string(), "System audio".to_string()),
        ];
        assert_eq!(
            archive_source_index(
                &sources,
                std::path::Path::new("C:\\out\\Microsoft Teams-1-42.wav")
            ),
            Some(0)
        );
        assert_eq!(
            archive_source_index(
                &sources,
                std::path::Path::new("C:\\out\\System audio-2-42.wav")
            ),
            Some(1)
        );
        assert_eq!(
            archive_source_index(&sources, std::path::Path::new("C:\\out\\Combined-42.wav")),
            None
        );
        assert_eq!(
            archive_source_index(&sources[..1], std::path::Path::new("anything.wav")),
            Some(0)
        );
    }
}
