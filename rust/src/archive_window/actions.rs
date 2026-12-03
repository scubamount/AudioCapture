#[path = "people_evidence.rs"]
mod people_evidence;
#[path = "topics_page.rs"]
mod topic_page;
use super::*;
use crate::archive::{Person, SearchHit, Suggestion, Turn};
use people_evidence as voice;
use std::sync::mpsc::{self, Receiver};
use windows_sys::Win32::UI::Controls::SetScrollInfo;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{EnableWindow, GetFocus, SetFocus};

pub(super) const TRANSCRIPT: i32 = 9003;
const EXPORT: i32 = 9004;
const PLAYER: i32 = 9005;
pub(super) const STATUS: i32 = 9006;
const DETAIL: i32 = 9007;
const ACCEPT: i32 = 9008;
const REJECT: i32 = 9009;
const DATES: i32 = 9011;
const COVERAGE: i32 = 9012;
const SOURCE: i32 = 9013;
const PERSON: i32 = 9014;
const PICK: i32 = 9015;
const SECOND: i32 = 9016;
const ENTRY: i32 = 9017;
const RENAME: i32 = 9019;
const MENTIONS: i32 = 9020;
const PLAY: i32 = 9021;
const STOP: i32 = 9022;
const OLDER: i32 = 9023;
const NEWER: i32 = 9024;
const MERGE: i32 = 9025;
const TARGET: i32 = 9026;
pub(super) const SEARCH_RESULTS: i32 = 9028;
pub(super) const PREVIEW: i32 = 9029;
const OPEN_IN_ARCHIVE: i32 = 9030;
const BACK_RESULTS: i32 = 9031;
const PREVIEW_PLAY: i32 = 9032;
const AUDIO_REASON: i32 = 9033;
pub(super) const FIND: i32 = 9034;
pub(super) const FIND_EDIT: i32 = 9035;
const FIND_PREVIOUS: i32 = 9036;
const FIND_NEXT: i32 = 9037;
const FIND_COUNT: i32 = 9038;
const PREVIEW_STOP: i32 = 9039;
pub(super) const SEARCH_SCROLL: i32 = 9040;
pub(super) const ARCHIVE_SELECTION: i32 = 9060;
const ARCHIVE_HEALTH: i32 = 9061;
pub(super) const LOCAL_SETUP: i32 = 9062;
pub(super) const TOPIC_PASSAGES: i32 = topic_page::PASSAGES;
pub(super) const TOPIC_OPEN: i32 = topic_page::OPEN;
const RENAME_RECORDING: i32 = 9113;
pub(super) const RECORDING_NAME: i32 = 9114;
pub(super) const SAVE_RECORDING_NAME: i32 = 9115;
const RECORDING_TOPICS: i32 = 9116;
const CONTROL_IDS: &[i32] = &[
    super::SEARCH_ID,
    LOCAL_SETUP,
    TRANSCRIPT,
    EXPORT,
    PLAYER,
    STATUS,
    DETAIL,
    ACCEPT,
    REJECT,
    DATES,
    COVERAGE,
    SOURCE,
    PERSON,
    PICK,
    SECOND,
    ENTRY,
    RENAME,
    MENTIONS,
    PLAY,
    STOP,
    OLDER,
    NEWER,
    MERGE,
    TARGET,
    SEARCH_RESULTS,
    PREVIEW,
    OPEN_IN_ARCHIVE,
    BACK_RESULTS,
    PREVIEW_PLAY,
    AUDIO_REASON,
    FIND,
    FIND_EDIT,
    FIND_PREVIOUS,
    FIND_NEXT,
    FIND_COUNT,
    PREVIEW_STOP,
    SEARCH_SCROLL,
    ARCHIVE_SELECTION,
    ARCHIVE_HEALTH,
    RENAME_RECORDING,
    RECORDING_NAME,
    SAVE_RECORDING_NAME,
    RECORDING_TOPICS,
];
pub(super) fn control_ids() -> impl Iterator<Item = i32> {
    CONTROL_IDS
        .iter()
        .copied()
        .chain(voice::CONTROLS.iter().map(|&(id, _)| id))
        .chain(topic_page::CONTROLS.iter().map(|&(id, _)| id))
}
const LBN_SELCHANGE: u16 = 1;
const LB_RESETCONTENT: u32 = 0x0184;
const LB_ADDSTRING: u32 = 0x0180;
const LB_SETCURSEL: u32 = 0x0186;
const LB_GETCURSEL: u32 = 0x0188;
const LB_SETITEMHEIGHT: u32 = 0x01a0;
const LBS_NOTIFY: u32 = 0x0001;
const LBS_OWNERDRAWFIXED: u32 = 0x0010;
const LBS_HASSTRINGS: u32 = 0x0040;
const LBS_NOINTEGRALHEIGHT: u32 = 0x0100;
const SEARCH_PAGE_SIZE: usize = 12;
const EM_SETSEL: u32 = 0x00b1;
const EM_SCROLLCARET: u32 = 0x00b7;
const COVER: [&str; 10] = [
    "",
    "complete",
    "partial",
    "silent",
    "source_ended",
    "device_lost",
    "ambiguous",
    "pending",
    "running",
    "failed",
];
type FormResult<T> = std::result::Result<T, String>;

#[derive(Default)]
pub(super) struct Actions {
    pub windows: Vec<Window>,
    pub hits: Vec<SearchHit>,
    pub hit_key: Option<(String, String)>,
    pub search_first: usize,
    pub search_page: usize,
    pub preview_open: bool,
    search_more: bool,
    preview_turn: Option<Turn>,
    pub(super) search_return: bool,
    offset: usize,
    people: Vec<Person>,
    voices: voice::View,
    sources: Vec<String>,
    review: Vec<Suggestion>,
    topics: topic_page::View,
    pub(super) renaming: Option<String>,
    pub(super) turns: Vec<Turn>,
    pub(super) selected_turn: Option<Turn>,
    pub reading: bool,
    clip: Option<super::player::Clip>,
    playback: Option<super::player::Playback>,
    export: Option<Receiver<String>>,
    archive_query: String,
    search_query: String,
    dates: [usize; 2],
    coverage: usize,
    source: String,
    person: Option<String>,
    full_transcript: bool,
    transcript_ranges: Vec<(usize, usize)>,
    find: Option<passage::FindMatches>,
    pending_merge: Option<(String, String)>,
}

fn control(h: HWND, id: i32) -> HWND {
    unsafe { GetDlgItem(h, id) }
}
fn label(h: HWND, id: i32, text: &str) {
    unsafe {
        SetWindowTextW(control(h, id), wide(text).as_ptr());
    }
}
pub(super) fn value(h: HWND, id: i32) -> String {
    unsafe {
        let item = control(h, id);
        let mut b = vec![0; GetWindowTextLengthW(item).clamp(0, 65535) as usize + 1];
        let n = GetWindowTextW(item, b.as_mut_ptr(), b.len() as i32);
        String::from_utf16_lossy(&b[..n.max(0) as usize])
    }
}
fn index(h: HWND, id: i32) -> usize {
    unsafe { SendMessageW(control(h, id), CB_GETCURSEL, 0, 0).max(0) as usize }
}
fn choose(h: HWND, id: i32, n: usize) {
    unsafe {
        SendMessageW(control(h, id), CB_SETCURSEL, n, 0);
    }
}
fn options(h: HWND, id: i32, values: impl IntoIterator<Item = impl AsRef<str>>, n: usize) {
    unsafe {
        let c = control(h, id);
        SendMessageW(c, CB_RESETCONTENT, 0, 0);
        for a in values {
            SendMessageW(c, CB_ADDSTRING, 0, wide(a.as_ref()).as_ptr() as _);
        }
        choose(h, id, n);
    }
}
fn enable(h: HWND, id: i32, on: bool) {
    unsafe {
        EnableWindow(control(h, id), i32::from(on));
    }
}
fn cue(h: HWND, id: i32, s: &str) {
    unsafe {
        SendMessageW(control(h, id), EM_SETCUEBANNER, 0, wide(s).as_ptr() as _);
    }
}
fn since(n: usize) -> i64 {
    match n {
        1 => archive::now_ms().div_euclid(86_400_000) * 86_400_000,
        2 => archive::now_ms() - 7 * 86_400_000,
        _ => 0,
    }
}
fn message(e: impl std::fmt::Display) -> String {
    e.to_string()
}

fn source_name<'a>(sources: &'a [archive::Source], turn: &Turn) -> &'a str {
    sources
        .iter()
        .find(|source| Some(&source.id) == turn.source_id.as_ref())
        .map(|source| source.display_name.as_str())
        .unwrap_or("Unknown source")
}

fn edit_text(text: &str) -> String {
    text.replace('\0', "\u{fffd}")
        .replace("\r\n", "\n")
        .replace('\r', "\n")
        .replace('\n', "\r\n")
}

fn passage_time(ms: i64) -> String {
    format!("{}.{:03}", clock_ms(ms), ms.max(0) % 1000)
}

pub(super) fn passage_count(count: usize) -> String {
    format!(
        "{count} {}",
        if count == 1 { "passage" } else { "passages" }
    )
}

/// Keep a reader's selection and first visible line when new library data arrives.
struct ReaderPosition {
    edit: HWND,
    start: u32,
    end: u32,
    first: isize,
}

impl ReaderPosition {
    fn get(h: HWND, id: i32) -> Self {
        let edit = control(h, id);
        let (mut start, mut end) = (0, 0);
        let first = unsafe {
            SendMessageW(
                edit,
                0x00b0,
                (&raw mut start) as usize,
                (&raw mut end) as isize,
            ); // EM_GETSEL
            SendMessageW(edit, 0x00ce, 0, 0) // EM_GETFIRSTVISIBLELINE
        };
        Self {
            edit,
            start,
            end,
            first,
        }
    }
    fn restore(self) {
        unsafe {
            SendMessageW(self.edit, EM_SETSEL, self.start as usize, self.end as isize);
            let first = SendMessageW(self.edit, 0x00ce, 0, 0);
            SendMessageW(self.edit, 0x00b6, 0, self.first - first); // EM_LINESCROLL
        }
    }
}

fn select_text(h: HWND, id: i32, (start, end): (usize, usize)) {
    unsafe {
        let edit = control(h, id);
        SendMessageW(edit, EM_SETSEL, start, end as isize);
        SendMessageW(edit, EM_SCROLLCARET, 0, 0);
    }
}

impl Actions {
    pub(super) fn exporting(&self) -> bool {
        self.export.is_some()
    }
    pub(super) fn busy(&self) -> bool {
        self.export.is_some() || self.playback.is_some() || self.voices.listening()
    }
    pub(super) fn playback_stopped(&mut self) {
        self.playback = None;
        self.clip = None;
        self.voices.stop();
    }
    pub(super) fn hit_index(&self) -> Option<usize> {
        let key = self.hit_key.as_ref()?;
        self.hits
            .iter()
            .position(|hit| hit.window_id == key.0 && hit.turn_id == key.1)
    }
}
/// Re-measure the topic lists after a font change.
pub(super) fn fit_topic_extents(h: HWND) {
    topic_page::fit_extents(h);
}

/// Lists of plain text rows, drawn with the page palette.
pub(super) fn text_list(id: i32) -> bool {
    id == voice::EXAMPLES || topic_page::list(id)
}

impl State {
    pub(super) fn move_row(&mut self, h: HWND, down: bool) {
        if self.tab == Tab::Search {
            let last = self.actions.hits.len();
            if last == 0 {
                return;
            }
            let next = self
                .actions
                .hit_index()
                .map_or(self.actions.search_first, |i| {
                    if down {
                        (i + 1).min(last - 1)
                    } else {
                        i.saturating_sub(1)
                    }
                });
            self.preview_search_hit(h, next, false);
            return;
        }
        let last = self.actions.windows.len();
        if last == 0 {
            return;
        }
        let current = self
            .actions
            .windows
            .iter()
            .position(|w| Some(&w.id) == self.selected.as_ref())
            .unwrap_or(0);
        let next = if down {
            (current + 1).min(last - 1)
        } else {
            current.saturating_sub(1)
        };
        if let Err(e) = self.select_window(h, self.actions.windows[next].id.clone()) {
            self.error(h, e);
        }
    }
    pub(super) fn create_actions(&self, h: HWND) -> FormResult<()> {
        for (id, title) in [
            (LOCAL_SETUP, OPEN_TRANSCRIBE),
            (TRANSCRIPT, "Transcript"),
            (EXPORT, "Export locally"),
            (PLAYER, "Open player"),
            (STATUS, ""),
            (DETAIL, ""),
            (ACCEPT, "Accept"),
            (REJECT, "Reject"),
            (DATES, ""),
            (COVERAGE, ""),
            (SOURCE, ""),
            (PERSON, ""),
            (PICK, ""),
            (SECOND, ""),
            (ENTRY, ""),
            (RENAME, "Rename"),
            (MENTIONS, "Mentions"),
            (PLAY, "Play"),
            (STOP, "Stop player"),
            (OLDER, "Next"),
            (NEWER, "Previous"),
            (MERGE, "Merge into"),
            (TARGET, ""),
            (ARCHIVE_SELECTION, "Recordings"),
            (RENAME_RECORDING, "Rename…"),
            (RECORDING_NAME, ""),
            (SAVE_RECORDING_NAME, "Save name"),
            (RECORDING_TOPICS, ""),
            (ARCHIVE_HEALTH, ""),
            (SEARCH_RESULTS, "Results"),
            (PREVIEW, ""),
            (OPEN_IN_ARCHIVE, "Open in Recordings"),
            (BACK_RESULTS, "Back to results"),
            (PREVIEW_PLAY, "Play from here"),
            (AUDIO_REASON, ""),
            (FIND, "Find in this recording"),
            (FIND_EDIT, ""),
            (FIND_PREVIOUS, "Prev"),
            (FIND_NEXT, "Next"),
            (FIND_COUNT, "0 of 0"),
            (PREVIEW_STOP, "Stop player"),
            (SEARCH_SCROLL, ""),
        ]
        .into_iter()
        .chain(voice::CONTROLS.iter().copied())
        .chain(topic_page::CONTROLS.iter().copied())
        {
            let (class, style) = if let Some(style) = topic_page::control_style(id) {
                style
            } else {
                match id {
                    STATUS
                    | ARCHIVE_HEALTH
                    | AUDIO_REASON
                    | FIND_COUNT
                    | voice::MODEL_STATUS
                    | voice::PROFILE_LABEL
                    | voice::EXAMPLES_LABEL
                    | voice::HISTORY_LABEL
                    | voice::USAGE => ("STATIC", 0),
                    voice::EXAMPLES => (
                        "LISTBOX",
                        WS_TABSTOP
                            | WS_BORDER
                            | WS_VSCROLL
                            | WS_HSCROLL
                            | LBS_NOTIFY
                            | controls::LIST_ROWS
                            | LBS_NOINTEGRALHEIGHT,
                    ),
                    ARCHIVE_SELECTION => (
                        "LISTBOX",
                        WS_TABSTOP
                            | WS_VSCROLL
                            | LBS_NOTIFY
                            | LBS_OWNERDRAWFIXED
                            | LBS_HASSTRINGS
                            | LBS_NOINTEGRALHEIGHT,
                    ),

                    RECORDING_TOPICS => ("STATIC", 0x4000 | 0x0080), // SS_ENDELLIPSIS | SS_NOPREFIX
                    SEARCH_SCROLL => ("SCROLLBAR", 1),               // SBS_VERT
                    SEARCH_RESULTS => ("BUTTON", WS_TABSTOP | (BS_OWNERDRAW | BS_NOTIFY) as u32),
                    DETAIL | PREVIEW | voice::HISTORY => (
                        "EDIT",
                        WS_TABSTOP
                            | WS_VSCROLL
                            | WS_BORDER
                            | (ES_READONLY | ES_MULTILINE | ES_AUTOVSCROLL | ES_NOHIDESEL) as u32,
                    ),
                    ENTRY | FIND_EDIT | RECORDING_NAME => {
                        ("EDIT", WS_TABSTOP | WS_BORDER | ES_AUTOHSCROLL as u32)
                    }
                    DATES
                    | COVERAGE
                    | SOURCE
                    | PERSON
                    | PICK
                    | SECOND
                    | TARGET
                    | voice::PROFILE
                    | voice::DESTINATION => (
                        "COMBOBOX",
                        WS_TABSTOP | WS_VSCROLL | CBS_DROPDOWNLIST as u32,
                    ),
                    _ => ("BUTTON", WS_TABSTOP | BS_OWNERDRAW as u32),
                }
            };
            let child = unsafe {
                CreateWindowExW(
                    0,
                    wide(class).as_ptr(),
                    wide(title).as_ptr(),
                    WS_CHILD | style,
                    0,
                    0,
                    0,
                    0,
                    h,
                    id as usize as _,
                    GetModuleHandleW(null()),
                    null(),
                )
            };
            if child.is_null() {
                return Err(format!("Cannot create library control {id}."));
            }
            if (matches!(id, DETAIL | PREVIEW | voice::HISTORY) || topic_page::multiline(id))
                && !crate::native_text::release_tab(child)
            {
                return Err(format!(
                    "Cannot enable keyboard navigation past library text {id}."
                ));
            }
            unsafe {
                SendMessageW(child, WM_SETFONT, self.search_font as usize, 0);
            }
            if text_list(id) {
                controls::fit_list_rows(child);
            }
        }
        options(h, DATES, ["All dates", "Today (UTC)", "Last 7 days"], 0);
        cue(h, FIND_EDIT, "Find in transcript");
        cue(h, RECORDING_NAME, "Recording name");
        options(
            h,
            COVERAGE,
            std::iter::once("All coverage").chain(COVER.iter().copied().skip(1)),
            0,
        );
        Ok(())
    }
    pub(super) fn show_start_actions(&self) -> bool {
        self.tab == Tab::Archive
            && self.actions.windows.is_empty()
            && self.query.is_empty()
            && self.actions.dates[0] == 0
            && self.actions.coverage == 0
            && !self.actions.search_return
    }

    pub(super) fn layout_actions(&self, h: HWND) {
        let dpi = self.dpi;
        let w = logical(dpi, unsafe { hwnd_width(h) });
        let ht = logical(dpi, unsafe { hwnd_height(h) });
        let left = SIDEBAR + 24;
        let width = (w - left - 24).max(100);
        let toolbar = SEARCH_TOOLBAR_TOP;
        let mut placements = Vec::new();
        let mut put = |id, x, y, cx, cy| placements.push((id, x, y, cx, cy));
        if self.tab != Tab::Archive {
            put(STATUS, left, ht - 48, width, 35);
        }
        match self.tab {
            Tab::Archive => {
                let layout = RecordingsLayout::new(w, ht, self.actions.reading);
                let d = layout.detail;
                let inner = (d.w - 24).max(1);
                if self.actions.reading
                    && self.actions.full_transcript
                    && layout.compact
                    && !self.actions.search_return
                {
                    label(h, TRANSCRIPT, "Back to list");
                } else {
                    label(h, TRANSCRIPT, "Transcript");
                }
                put(
                    STATUS,
                    left,
                    ht - if layout.compact { 38 } else { 48 },
                    width,
                    34,
                );
                let coverage_w = (width / 3).clamp(85, 148);
                let date_w = (width / 3).clamp(80, 134);
                let query_w = width - coverage_w - date_w - 16;
                if self.actions.search_return {
                    put(BACK_RESULTS, left, toolbar, 144, 32);
                } else {
                    put(SEARCH_ID, left + 54, toolbar, query_w - 54, 32);
                    put(DATES, left + query_w + 8, toolbar, date_w, 32);
                    put(
                        COVERAGE,
                        left + query_w + date_w + 16,
                        toolbar,
                        coverage_w,
                        32,
                    );
                }
                let r = layout.list;
                if !self.actions.windows.is_empty() && r.h != 0 {
                    put(ARCHIVE_SELECTION, r.x, r.y, r.w, r.h);
                }
                if self.show_start_actions() {
                    put(
                        LOCAL_SETUP,
                        left + 16,
                        ARCHIVE_LIST_TOP + 70,
                        (width - 32).min(190),
                        32,
                    );
                }
                if self.selected.is_some() {
                    let edit = self.actions.renaming.is_some();
                    let button_width = if edit { 86 } else { 80 };
                    put(
                        if edit {
                            SAVE_RECORDING_NAME
                        } else {
                            RENAME_RECORDING
                        },
                        d.x + d.w - button_width - 12,
                        layout.title_y,
                        button_width,
                        28,
                    );
                    if edit {
                        put(
                            RECORDING_NAME,
                            d.x + 12,
                            layout.title_y,
                            inner - button_width - 6,
                            28,
                        );
                    }
                    put(RECORDING_TOPICS, d.x + 12, layout.topics_y, inner, 21);
                    if layout.health_h > 16 {
                        put(
                            ARCHIVE_HEALTH,
                            d.x + 12,
                            layout.health_y,
                            inner,
                            layout.health_h,
                        );
                    }
                    if layout.pick_y + 28 <= layout.buttons_y {
                        put(PICK, d.x + 12, layout.pick_y, inner, 28);
                    }
                }
                if self.actions.reading {
                    let detail_x = d.x + 12;
                    let detail_w = inner;
                    let mut top = layout.pick_y + 33;
                    if self.actions.full_transcript {
                        if self.actions.find.is_some() {
                            put(FIND_EDIT, detail_x, top, detail_w, 28);
                            let y = top + 32;
                            put(FIND_PREVIOUS, detail_x, y, 48, 28);
                            put(FIND_NEXT, detail_x + 52, y, 48, 28);
                            put(FIND_COUNT, detail_x + 108, y + 4, detail_w - 108, 24);
                            top += 64;
                        } else {
                            put(FIND, detail_x, top, detail_w, 28);
                            top += 34;
                        }
                    }
                    put(
                        DETAIL,
                        detail_x,
                        top,
                        detail_w,
                        (layout.buttons_y - top - 8).max(24),
                    );
                }
                let cols = if layout.compact { 3 } else { 6 };
                let unit = (width - (cols - 1) * 6) / cols;
                if !self.show_start_actions() {
                    for (i, id) in [
                        NEWER,
                        OLDER,
                        TRANSCRIPT,
                        PLAYER,
                        EXPORT,
                        if self.actions.playback.is_some() {
                            STOP
                        } else {
                            PLAY
                        },
                    ]
                    .into_iter()
                    .enumerate()
                    {
                        let i = i as i32;
                        put(
                            id,
                            left + i % cols * (unit + 6),
                            layout.buttons_y + i / cols * 36,
                            unit,
                            32,
                        );
                    }
                }
            }
            Tab::Search => {
                let layout = self.search_layout(h);
                if let Some(filters) = layout.toolbar {
                    for (id, r) in [SEARCH_ID, DATES, SOURCE, PERSON].into_iter().zip(filters) {
                        put(id, r.x, r.y, r.w, r.h);
                    }
                }
                if let Some(list) = layout.results {
                    put(SEARCH_RESULTS, list.x, list.y - 26, 154, 22);
                    put(NEWER, list.x, layout.foot, 100, 32);
                    put(OLDER, list.x + 112, layout.foot, 100, 32);
                    if self.actions.hits.len() > layout.capacity()
                        && let Some(r) = layout.scrollbar()
                    {
                        put(SEARCH_SCROLL, r.x, r.y, r.w, r.h);
                    }
                }
                if let Some(pane) = layout.preview {
                    if self.actions.hit_key.is_some() {
                        put(BACK_RESULTS, pane.x + pane.w - 130, pane.y - 28, 130, 24);
                    }
                    let id = if self.actions.playback.is_some() {
                        PREVIEW_STOP
                    } else {
                        PREVIEW_PLAY
                    };
                    put(PREVIEW, pane.x, pane.y, pane.w, (pane.h - 44).max(24));
                    put(AUDIO_REASON, pane.x, layout.foot - 49, pane.w, 43);
                    let button_w = ((pane.w - 10) / 2).min(156);
                    put(OPEN_IN_ARCHIVE, pane.x, layout.foot, button_w, 32);
                    put(id, pane.x + button_w + 10, layout.foot, button_w, 32);
                }
            }
            Tab::People => self.layout_people(h, left, width, ht, &mut put),
            Tab::Notes => self.layout_topics(h, w, ht, &mut put),
        }
        unsafe {
            SendMessageW(
                control(h, ARCHIVE_SELECTION),
                LB_SETITEMHEIGHT,
                0,
                scaled(dpi, super::ROW) as isize,
            );
        }
        for id in control_ids() {
            let c = control(h, id);
            if let Some(&(_, x, y, ww, hh)) = placements.iter().find(|r| r.0 == id) {
                let height = if matches!(
                    id,
                    DATES
                        | COVERAGE
                        | SOURCE
                        | PERSON
                        | PICK
                        | SECOND
                        | TARGET
                        | voice::PROFILE
                        | voice::DESTINATION
                ) || topic_page::combo(id)
                {
                    240
                } else {
                    hh
                };
                unsafe {
                    SetWindowPos(
                        c,
                        null_mut(),
                        scaled(dpi, x),
                        scaled(dpi, y),
                        scaled(dpi, x + ww) - scaled(dpi, x),
                        scaled(dpi, y + height) - scaled(dpi, y),
                        SWP_NOACTIVATE | SWP_NOZORDER | SWP_SHOWWINDOW,
                    );
                }
            } else {
                unsafe {
                    ShowWindow(c, SW_HIDE);
                }
            }
        }
    }
    pub(super) fn populate(&mut self, h: HWND) -> FormResult<()> {
        self.refresh_archive_summary();
        self.actions.pending_merge = None;
        enable(h, LOCAL_SETUP, !self.parent.is_null());
        label(h, MERGE, "Merge into");
        if self.tab != Tab::People {
            self.actions.people = self.store.list_people().map_err(message)?;
        }
        match self.tab {
            Tab::Archive | Tab::Search => {
                let search = self.tab == Tab::Search;
                let n = usize::from(search);
                self.query = if search {
                    self.actions.search_query.clone()
                } else {
                    self.actions.archive_query.clone()
                };
                label(h, SEARCH_ID, &self.query);
                cue(
                    h,
                    SEARCH_ID,
                    if search {
                        "Find a passage"
                    } else {
                        "Filter by name"
                    },
                );
                choose(h, DATES, self.actions.dates[n]);
                choose(h, COVERAGE, self.actions.coverage);
                if search {
                    self.load_search_filters(h)?;
                }
                self.reload_results(h)?;
            }
            Tab::People => {
                if let Err(error) = self.load_people(h) {
                    self.invalidate_people(h);
                    return Err(format!("People could not be refreshed: {error}"));
                }
            }
            Tab::Notes => {
                label(h, STATUS, "");
                self.load_topics(h)?;
            }
        }
        self.layout_actions(h);
        Ok(())
    }
    pub(super) fn reload_results(&mut self, h: HWND) -> FormResult<()> {
        self.requery(h, false)
    }

    fn requery(&mut self, h: HWND, preserve: bool) -> FormResult<()> {
        if self.tab == Tab::Search {
            self.actions.search_query = self.query.clone();
            let page = self.actions.search_page;
            let pinned = preserve
                .then(|| {
                    self.actions
                        .hit_index()
                        .map(|i| (i, self.actions.hits[i].clone()))
                })
                .flatten();
            let rows = self
                .store
                .browse_passages(
                    &self.actions.search_query,
                    since(self.actions.dates[1]),
                    &self.actions.source,
                    self.actions.person.as_deref(),
                    page * SEARCH_PAGE_SIZE,
                    SEARCH_PAGE_SIZE + 1,
                )
                .map_err(message);
            let error = match rows {
                Ok(hits) => {
                    self.actions.hits = hits;
                    None
                }
                Err(e) => {
                    self.actions.hits.clear();
                    Some(e)
                }
            };
            self.actions.search_more = self.actions.hits.len() > SEARCH_PAGE_SIZE;
            self.actions.hits.truncate(SEARCH_PAGE_SIZE);
            if let Some((i, hit)) = pinned
                && self.actions.hit_index().is_none()
                && self.store.cited_turn(&hit.window_id, &hit.turn_id).is_ok()
            {
                self.actions
                    .hits
                    .insert(i.min(self.actions.hits.len()), hit);
            }
            let selected = self.actions.hit_index();
            let missing = self.actions.hit_key.is_some() && selected.is_none();
            if missing {
                self.actions.hit_key = None;
                self.actions.preview_open = false;
            }
            self.update_search_preview(h);
            self.adjust_search_scroll(h, if preserve { None } else { selected });
            enable(h, NEWER, page > 0);
            enable(h, OLDER, self.actions.search_more);
            label(h, SEARCH_RESULTS, &format!("Results · Page {}", page + 1));
            label(
                h,
                STATUS,
                if missing {
                    "The selected passage is no longer on this results page."
                } else if self.actions.hits.is_empty() {
                    "No passages on this page. Change the query or filters."
                } else {
                    "Use Up/Down in Results, then Enter or click to preview."
                },
            );
            if let Some(e) = error {
                self.layout_actions(h);
                return Err(e);
            }
        } else {
            let days = index(h, DATES);
            self.actions.dates[0] = days;
            self.actions.archive_query = self.query.clone();
            self.actions.coverage = index(h, COVERAGE);
            let list = control(h, ARCHIVE_SELECTION);
            let top_index = unsafe { SendMessageW(list, LB_GETTOPINDEX, 0, 0) }.max(0) as usize;
            let top = preserve
                .then(|| self.actions.windows.get(top_index).map(|w| w.id.clone()))
                .flatten();
            let old = self.selected.clone();
            let rows = self
                .store
                .browse_windows(
                    &self.query,
                    since(days),
                    COVER.get(self.actions.coverage).unwrap_or(&""),
                    self.actions.offset,
                )
                .map_err(message)?;
            let previous = std::mem::replace(&mut self.actions.windows, rows);
            if preserve
                && let Some(id) = &old
                && !self.actions.windows.iter().any(|w| &w.id == id)
                && let Some(recording) = self.store.get_window(id).map_err(message)?
            {
                self.actions.windows.insert(0, recording);
            }
            if !self.actions.search_return || preserve {
                if !self
                    .actions
                    .windows
                    .iter()
                    .any(|w| Some(&w.id) == self.selected.as_ref())
                {
                    self.selected = self.actions.windows.first().map(|w| w.id.clone());
                }
                self.refresh_archive_health(h)?;
                if !preserve || self.selected != old {
                    self.load_turns(h, None)?;
                } else if self.actions.reading
                    && let Some(id) = &self.selected
                    && previous.iter().find(|w| &w.id == id).map(|w| &w.title)
                        != self
                            .actions
                            .windows
                            .iter()
                            .find(|w| &w.id == id)
                            .map(|w| &w.title)
                {
                    let position = ReaderPosition::get(h, DETAIL);
                    self.render_transcript(h, !self.actions.full_transcript, false)?;
                    position.restore();
                } else if !self.actions.reading
                    && let Some(id) = &self.selected
                {
                    let latest = self.store.turns_for_window(id).map_err(message)?;
                    if self.actions.turns != latest {
                        let picked = self
                            .actions
                            .selected_turn
                            .as_ref()
                            .and_then(|t| latest.iter().position(|row| row.id == t.id))
                            .unwrap_or(0);
                        self.actions.turns = latest;
                        self.bind_turns(h, picked);
                    }
                }
                if preserve {
                    let where_to = top
                        .and_then(|id| self.actions.windows.iter().position(|w| w.id == id))
                        .unwrap_or(top_index);
                    unsafe { SendMessageW(list, LB_SETTOPINDEX, where_to, 0) };
                }
            }
            label(
                h,
                STATUS,
                if self.selected.is_some() {
                    "Select a passage to read or play."
                } else {
                    "No recordings match. Clear the filters or start a recording."
                },
            );
            enable(
                h,
                NEWER,
                !self.actions.search_return && self.actions.offset > 0,
            );
            enable(
                h,
                OLDER,
                !self.actions.search_return && self.actions.windows.len() > self.page_size(h),
            );
        }
        unsafe { InvalidateRect(h, null(), 0) };
        Ok(())
    }
    fn page_size(&self, h: HWND) -> usize {
        let (w, ht) = unsafe { (hwnd_width(h), hwnd_height(h)) };
        RecordingsLayout::new(logical(self.dpi, w), logical(self.dpi, ht), false).page_size()
    }

    fn refresh_archive_health(&mut self, h: HWND) -> FormResult<()> {
        self.archive_health.clear();
        for window in &self.actions.windows {
            let sources = self.store.list_sources(&window.id).ok().map(|rows| {
                rows.into_iter()
                    .map(|source| health::SourceInput {
                        id: source.id,
                        name: source.display_name,
                    })
                    .collect()
            });
            let coverage = self.store.coverage(&window.id).ok().map(|rows| {
                rows.into_iter()
                    .map(|row| health::CoverageInput {
                        source_id: row.source_id,
                        state: row.state.as_str().to_string(),
                        error: row.error,
                    })
                    .collect()
            });
            self.archive_health.insert(
                window.id.clone(),
                health::project(window.state.as_str(), sources, coverage),
            );
        }
        let list = control(h, ARCHIVE_SELECTION);
        unsafe {
            SendMessageW(list, LB_RESETCONTENT, 0, 0);
        }
        for window in &self.actions.windows {
            let duration = super::duration(window.started_at, window.ended_at);
            let item = self
                .archive_health
                .get(&window.id)
                .map(|health| health.row_text(&window.title, &duration))
                .unwrap_or_else(|| {
                    format!(
                        "{}; Unknown; Source coverage unavailable; {duration}",
                        window.title
                    )
                });
            let added =
                unsafe { SendMessageW(list, LB_ADDSTRING, 0, wide(&item).as_ptr() as isize) };
            if added < 0 {
                return Err("Cannot display a recording in the list.".into());
            }
        }
        let selected = self.selected.as_ref().and_then(|id| {
            self.actions
                .windows
                .iter()
                .position(|window| &window.id == id)
        });
        unsafe {
            SendMessageW(
                list,
                LB_SETCURSEL,
                selected.map_or(usize::MAX, |index| index),
                0,
            );
        }
        self.update_recording_detail(h)?;
        Ok(())
    }

    fn update_recording_detail(&self, h: HWND) -> FormResult<()> {
        let detail = self
            .selected
            .as_ref()
            .and_then(|id| self.actions.windows.iter().find(|window| &window.id == id))
            .and_then(|window| self.archive_health.get(&window.id))
            .map(health::RecordingHealth::source_detail_text)
            .unwrap_or_else(|| "Select a recording to see source coverage.".to_string());
        label(h, ARCHIVE_HEALTH, &detail);
        let topics = match &self.selected {
            Some(id) => self.store.recording_topics(id).map_err(message)?,
            None => Vec::new(),
        };
        let summary = if topics.is_empty() {
            "None yet".into()
        } else {
            topics[..topics.len().min(3)].join(", ")
        };
        label(h, RECORDING_TOPICS, &format!("Topics: {summary}"));
        Ok(())
    }

    fn load_search_filters(&mut self, h: HWND) -> FormResult<()> {
        self.actions.sources = self.store.source_labels().map_err(message)?;
        let source = &self.actions.source;
        let source_index = if source.is_empty() {
            0
        } else if let Some(i) = self.actions.sources.iter().position(|s| s == source) {
            i + 1
        } else {
            self.actions.sources.push(source.clone());
            self.actions.sources.len()
        };
        options(
            h,
            SOURCE,
            std::iter::once("All sources").chain(self.actions.sources.iter().map(String::as_str)),
            source_index,
        );
        let mut labels = vec!["All people", "Unknown speaker"];
        labels.extend(
            self.actions
                .people
                .iter()
                .map(|person| person.display_name.as_str()),
        );
        let person_index = match self.actions.person.as_deref() {
            None => 0,
            Some("") => 1,
            Some(id) => {
                if let Some(i) = self.actions.people.iter().position(|p| p.id == id) {
                    i + 2
                } else {
                    labels.push("Unavailable profile");
                    labels.len() - 1
                }
            }
        };
        options(h, PERSON, labels, person_index);
        Ok(())
    }

    pub(super) fn reset_search_page(&mut self) {
        self.actions.search_page = 0;
        self.clear_search_selection();
    }

    fn clear_search_selection(&mut self) {
        self.actions.hit_key = None;
        self.actions.search_first = 0;
        self.actions.preview_open = false;
    }

    pub(super) fn search_layout(&self, h: HWND) -> passage::SearchLayout {
        let (w, ht) = unsafe { (hwnd_width(h), hwnd_height(h)) };
        passage::SearchLayout::from_client(w, ht, self.dpi, self.actions.preview_open)
    }

    fn adjust_search_scroll(&mut self, h: HWND, reveal: Option<usize>) {
        let layout = self.search_layout(h);
        if layout.results.is_none() {
            return;
        }
        let capacity = layout.capacity().max(1);
        let max = self.actions.hits.len().saturating_sub(capacity);
        let first = self.actions.search_first;
        self.actions.search_first = reveal
            .map_or(first, |i| {
                first.min(i).max((i + 1).saturating_sub(capacity))
            })
            .min(max);
        unsafe {
            let info = SCROLLINFO {
                cbSize: size_of::<SCROLLINFO>() as u32,
                fMask: SIF_RANGE | SIF_PAGE | SIF_POS,
                nMin: 0,
                nMax: self.actions.hits.len().saturating_sub(1) as i32,
                nPage: capacity as u32,
                nPos: self.actions.search_first as i32,
                nTrackPos: 0,
            };
            SetScrollInfo(control(h, SEARCH_SCROLL), SB_CTL, &info, 1);
            InvalidateRect(h, null(), 0);
        }
    }

    pub(super) fn scroll_search(&mut self, h: HWND, command: usize, thumb: usize) {
        let first = self.actions.search_first;
        let page = self.search_layout(h).capacity().max(1);
        self.actions.search_first = match command {
            0 => first.saturating_sub(1), // SB_LINEUP
            1 => first + 1,               // SB_LINEDOWN
            2 => first.saturating_sub(page),
            3 => first + page,
            4 | 5 => thumb,
            6 => 0,
            7 => self.actions.hits.len(),
            _ => return,
        };
        self.adjust_search_scroll(h, None);
    }

    pub(super) fn resize_search(&mut self, h: HWND) {
        if self.tab != Tab::Search {
            return;
        }
        let focus = unsafe { GetFocus() };
        if [
            SEARCH_ID,
            DATES,
            SOURCE,
            PERSON,
            SEARCH_RESULTS,
            NEWER,
            OLDER,
            SEARCH_SCROLL,
        ]
        .into_iter()
        .any(|id| control(h, id) == focus)
        {
            self.actions.preview_open = false;
        } else if [
            PREVIEW,
            OPEN_IN_ARCHIVE,
            BACK_RESULTS,
            PREVIEW_PLAY,
            PREVIEW_STOP,
        ]
        .into_iter()
        .any(|id| control(h, id) == focus)
            && self.actions.hit_key.is_some()
        {
            self.actions.preview_open = true;
        }
        self.adjust_search_scroll(h, self.actions.hit_index());
    }

    pub(super) fn focus_search_results(&self, h: HWND) {
        let id = if self.actions.hits.is_empty() {
            SEARCH_ID
        } else {
            SEARCH_RESULTS
        };
        unsafe { SetFocus(control(h, id)) };
    }

    fn update_search_preview(&mut self, h: HWND) {
        self.actions.preview_turn = None;
        enable(h, OPEN_IN_ARCHIVE, false);
        enable(h, PREVIEW_PLAY, false);
        label(h, AUDIO_REASON, "");
        let Some((window_id, turn_id)) = &self.actions.hit_key else {
            label(
                h,
                PREVIEW,
                "Select a result to read it alongside nearby passages.",
            );
            return;
        };
        let context = (|| -> FormResult<_> {
            let (_, turns, matched) = self
                .store
                .passage_context(window_id, turn_id)
                .map_err(message)?
                .ok_or("This exact passage is no longer available.")?;
            let window = self
                .store
                .get_window(window_id)
                .map_err(message)?
                .ok_or("The recording for this passage is no longer available.")?;
            let sources = self.store.list_sources(window_id).map_err(message)?;
            let mut body = format!("{}\r\nPassage preview\r\n\r\n", edit_text(&window.title));
            let mut range = (0, 0);
            let mut offset = body.encode_utf16().count();
            for (i, t) in turns.iter().enumerate() {
                let header = format!(
                    "{}{} – {}  {}",
                    if i == matched { "MATCH · " } else { "" },
                    passage_time(t.start_ms),
                    passage_time(t.end_ms),
                    source_name(&sources, t)
                );
                if i == matched {
                    range = (offset, offset + "MATCH".len());
                }
                let excerpt = if i == matched {
                    edit_text(&t.text)
                } else {
                    let mut chars = t.text.chars();
                    let mut excerpt: String = chars.by_ref().take(800).collect();
                    if chars.next().is_some() {
                        excerpt.push('…');
                    }
                    edit_text(&excerpt)
                };
                let text = format!("{}\r\n{excerpt}\r\n\r\n", edit_text(&header));
                offset += text.encode_utf16().count();
                body.push_str(&text);
            }
            Ok((body, range, turns[matched].clone()))
        })();
        match context {
            Ok((body, range, turn)) => {
                label(h, PREVIEW, &body);
                select_text(h, PREVIEW, range);
                match self.locate_search_clip(&turn) {
                    Ok(_) => {
                        label(
                            h,
                            AUDIO_REASON,
                            "Local audio available. Playback starts only when requested.",
                        );
                        enable(h, PREVIEW_PLAY, true);
                    }
                    Err(e) => label(h, AUDIO_REASON, &e),
                }
                enable(h, OPEN_IN_ARCHIVE, true);
                self.actions.preview_turn = Some(turn);
            }
            Err(e) => label(h, PREVIEW, &format!("Passage unavailable. {e}")),
        }
    }

    fn locate_search_clip(&self, turn: &Turn) -> FormResult<super::player::Clip> {
        let source = turn
            .source_id
            .as_deref()
            .ok_or("No source is identified for this passage.")?;
        let segments = self.store.list_segments(&turn.window_id).map_err(message)?;
        super::player::locate(&segments, Some(source), turn.start_ms).map_err(|reason| {
            if reason.starts_with("Choose a source or a passage") {
                "Multiple audio segments cover this source and time. Playback is unavailable."
                    .into()
            } else {
                reason
            }
        })
    }

    pub(super) fn preview_search_hit(&mut self, h: HWND, n: usize, activate: bool) {
        let Some(hit) = self.actions.hits.get(n) else {
            return;
        };
        self.actions.hit_key = Some((hit.window_id.clone(), hit.turn_id.clone()));
        self.adjust_search_scroll(h, Some(n));
        let narrow = !self.search_layout(h).split;
        self.actions.preview_open = activate;
        self.layout_actions(h);
        self.update_search_preview(h);
        if activate && narrow {
            unsafe { SetFocus(control(h, BACK_RESULTS)) };
        } else {
            self.focus_search_results(h);
        }
        unsafe {
            InvalidateRect(h, null(), 0);
        }
    }

    pub(super) fn activate_search_result(&mut self, h: HWND) {
        let row = self
            .actions
            .hit_index()
            .unwrap_or(self.actions.search_first);
        self.preview_search_hit(h, row, true);
    }

    fn back_to_results(&mut self, h: HWND) -> FormResult<()> {
        let reload = self.tab == Tab::Archive;
        self.select_tab(Tab::Search);
        self.leave_archive_reader();
        let result = if reload { self.populate(h) } else { Ok(()) };
        self.adjust_search_scroll(h, self.actions.hit_index());
        self.layout_actions(h);
        self.focus_search_results(h);
        unsafe {
            InvalidateRect(h, null(), 0);
        }
        result
    }

    pub(super) fn leave_search_transient(&mut self, h: HWND) -> FormResult<bool> {
        if self.tab == Tab::Archive && self.actions.renaming.take().is_some() {
            self.layout_actions(h);
            unsafe { SetFocus(control(h, RENAME_RECORDING)) };
        } else if self.tab == Tab::Archive && self.actions.find.is_some() {
            self.close_find(h);
        } else if (self.tab == Tab::Search
            && (self.actions.preview_open
                || [
                    PREVIEW,
                    OPEN_IN_ARCHIVE,
                    BACK_RESULTS,
                    PREVIEW_PLAY,
                    PREVIEW_STOP,
                ]
                .into_iter()
                .any(|id| control(h, id) == unsafe { GetFocus() })))
            || (self.tab == Tab::Archive && self.actions.search_return)
        {
            self.back_to_results(h)?;
        } else if self.tab == Tab::Archive && self.actions.reading {
            self.close_reader(h);
        } else {
            return Ok(false);
        }
        Ok(true)
    }

    fn close_reader(&mut self, h: HWND) {
        self.actions.reading = false;
        self.actions.full_transcript = false;
        self.actions.find = None;
        self.layout_actions(h);
        unsafe {
            SetFocus(control(h, ARCHIVE_SELECTION));
            InvalidateRect(h, null(), 0);
        }
    }

    pub(super) fn leave_archive_reader(&mut self) {
        self.actions.search_return = false;
        self.actions.find = None;
        self.actions.preview_open = false;
    }

    fn load_turns(&mut self, h: HWND, picked: Option<&Turn>) -> FormResult<()> {
        self.actions.turns = match (&self.selected, picked) {
            (Some(id), Some(turn)) => self.load_exact_turns(id, &turn.transcript_id)?,
            (Some(id), None) => self.store.turns_for_window(id).map_err(message)?,
            (None, _) => vec![],
        };
        let which = if let Some(turn) = picked {
            self.actions
                .turns
                .iter()
                .position(|row| row.id == turn.id)
                .ok_or("The exact transcript passage is no longer available.")?
        } else {
            0
        };
        self.bind_turns(h, which);
        Ok(())
    }

    fn bind_turns(&mut self, h: HWND, which: usize) {
        self.reset_player();
        self.actions.reading = false;
        self.actions.full_transcript = false;
        self.actions.find = None;
        self.actions.transcript_ranges.clear();
        options(
            h,
            PICK,
            self.actions.turns.iter().map(|t| {
                format!(
                    "{}  {}",
                    clock_ms(t.start_ms),
                    t.text.chars().take(60).collect::<String>()
                )
            }),
            which,
        );
        self.actions.selected_turn = self.actions.turns.get(which).cloned();
        enable(h, TRANSCRIPT, self.selected.is_some());
        enable(
            h,
            EXPORT,
            self.selected.is_some() && self.actions.export.is_none(),
        );
        enable(h, PLAYER, self.selected.is_some());
        enable(h, PLAY, false);
    }
    fn reset_player(&mut self) {
        self.actions.playback_stopped();
    }
    fn transcript(&mut self, h: HWND, single: bool) -> FormResult<()> {
        self.render_transcript(h, single, true)
    }

    fn render_transcript(&mut self, h: HWND, single: bool, interactive: bool) -> FormResult<()> {
        let id = self.selected.as_ref().ok_or("Select a recording.")?;
        let window = self
            .store
            .get_window(id)
            .map_err(message)?
            .ok_or("The recording is no longer available.")?;
        let sources = self.store.list_sources(id).map_err(message)?;
        let mut body = edit_text(&window.title);
        if interactive {
            self.actions.find = None;
        }
        self.actions.transcript_ranges.clear();
        let turns = if single {
            self.actions.selected_turn.as_slice()
        } else {
            &self.actions.turns[..]
        };
        if turns.is_empty() {
            body.push_str("\r\n\r\nNo transcript is available for this recording.");
        } else {
            body.push_str(&format!("\r\nTranscript · {}", passage_count(turns.len())));
        }
        let mut offset = body.encode_utf16().count();
        let mut selected_range = None;
        for t in turns {
            let start = offset + 4; // Two CRLF separators are also two UTF-16 units each.
            let header = edit_text(&format!(
                "{} – {}  {}",
                passage_time(t.start_ms),
                passage_time(t.end_ms),
                source_name(&sources, t)
            ));
            let range = (start, start + header.encode_utf16().count());
            let text = format!("\r\n\r\n{header}\r\n{}", edit_text(&t.text));
            offset += text.encode_utf16().count();
            body.push_str(&text);
            self.actions.transcript_ranges.push(range);
            if self
                .actions
                .selected_turn
                .as_ref()
                .is_some_and(|selected| selected.id == t.id)
            {
                selected_range = Some(range);
            }
        }
        label(h, DETAIL, &body);
        self.actions.reading = true;
        self.actions.full_transcript = !single;
        self.layout_actions(h);
        if interactive && !single {
            if let Some(range) = selected_range {
                select_text(h, DETAIL, range);
            }
            unsafe { SetFocus(control(h, DETAIL)) };
        }
        Ok(())
    }
    pub(super) fn open_turn(&mut self, h: HWND, t: Turn) -> FormResult<()> {
        self.select_tab(Tab::Archive);
        self.actions.offset = 0;
        self.actions.archive_query.clear();
        self.actions.dates[0] = 0;
        self.actions.coverage = 0;
        self.selected = Some(t.window_id.clone());
        self.populate(h)?;
        self.selected = Some(t.window_id.clone());
        if !self.actions.windows.iter().any(|w| w.id == t.window_id) {
            if let Some(w) = self.store.get_window(&t.window_id).map_err(message)? {
                self.actions.windows.insert(0, w);
            }
        }
        self.refresh_archive_health(h)?;
        self.load_turns(h, Some(&t))?;
        self.transcript(h, true)?;
        unsafe { SetFocus(control(h, DETAIL)) };
        label(
            h,
            STATUS,
            &format!("Opened passage at {}.", clock_ms(t.start_ms)),
        );
        Ok(())
    }
    fn open_search_recording(&mut self, h: HWND) -> FormResult<()> {
        let t = self
            .actions
            .preview_turn
            .as_ref()
            .ok_or("Preview a passage first.")?;
        let window = self
            .store
            .get_window(&t.window_id)
            .map_err(message)?
            .ok_or("The selected recording is no longer available.")?;
        let turns = self.load_exact_turns(&window.id, &t.transcript_id)?;
        let which = turns
            .iter()
            .position(|row| row.window_id == t.window_id && row.id == t.id)
            .ok_or("The exact transcript passage is no longer available.")?;
        let start = t.start_ms;
        self.select_tab(Tab::Archive);
        self.actions.search_return = true;
        self.actions.offset = 0;
        self.actions.reading = false;
        self.selected = Some(window.id.clone());
        let result = self.populate(h).and_then(|()| {
            // Keep the opened recording visible even when it is outside Archive's title filter.
            self.actions.windows.retain(|row| row.id != window.id);
            self.actions.windows.insert(0, window);
            self.refresh_archive_health(h)?;
            self.actions.turns = turns;
            self.bind_turns(h, which);
            self.transcript(h, false)
        });
        if let Err(e) = result {
            let _ = self.back_to_results(h);
            return Err(e);
        }
        label(
            h,
            STATUS,
            &format!("Opened exact passage at {}.", clock_ms(start)),
        );
        Ok(())
    }

    fn load_exact_turns(&self, window: &str, transcript: &str) -> FormResult<Vec<Turn>> {
        let mut turns = self
            .store
            .turns_for_transcript(transcript)
            .map_err(message)?;
        turns.retain(|turn| turn.window_id == window);
        Ok(turns)
    }

    pub(super) fn open_find(&mut self, h: HWND) -> FormResult<()> {
        if self.tab != Tab::Archive || !self.actions.reading {
            return Ok(());
        }
        if !self.actions.full_transcript {
            self.transcript(h, false)?;
        }
        if self.actions.find.is_none() {
            self.actions.find = Some(Default::default());
            label(h, FIND_EDIT, "");
            self.refresh_find(h);
            self.layout_actions(h);
        }
        unsafe {
            SetFocus(control(h, FIND_EDIT));
            SendMessageW(control(h, FIND_EDIT), EM_SETSEL, 0, -1);
        }
        Ok(())
    }

    fn close_find(&mut self, h: HWND) {
        self.actions.find = None;
        self.layout_actions(h);
        unsafe { SetFocus(control(h, DETAIL)) };
    }

    pub(super) fn refresh_find(&mut self, h: HWND) {
        if let Some(find) = self.actions.find.as_mut() {
            let query = value(h, FIND_EDIT);
            find.replace(
                &query,
                self.actions.turns.iter().map(|turn| turn.text.as_str()),
            );
            self.present_find(h);
        }
    }

    fn present_find(&self, h: HWND) {
        let Some(find) = self.actions.find.as_ref() else {
            return;
        };
        let (i, total) = find.position();
        label(h, FIND_COUNT, &format!("{i} of {total}"));
        enable(h, FIND_PREVIOUS, total > 0);
        enable(h, FIND_NEXT, total > 0);
        if let Some(range) = find
            .current()
            .and_then(|row| self.actions.transcript_ranges.get(row))
        {
            select_text(h, DETAIL, *range);
        } else {
            unsafe { SendMessageW(control(h, DETAIL), EM_SETSEL, usize::MAX, 0) };
        }
    }

    pub(super) fn step_find(&mut self, h: HWND, next: bool) {
        if let Some(find) = self.actions.find.as_mut() {
            find.step(next);
            self.present_find(h);
        }
    }
    pub(super) fn select_window(&mut self, h: HWND, id: String) -> FormResult<()> {
        if self.actions.search_return && self.selected.as_ref() == Some(&id) {
            return Ok(());
        }
        self.actions.renaming = None;
        self.selected = Some(id);
        if let Some(index) = self.selected.as_ref().and_then(|id| {
            self.actions
                .windows
                .iter()
                .position(|window| &window.id == id)
        }) {
            unsafe {
                SendMessageW(control(h, ARCHIVE_SELECTION), LB_SETCURSEL, index, 0);
            }
        }
        self.load_turns(h, None)?;
        self.update_recording_detail(h)?;
        self.layout_actions(h);
        unsafe { InvalidateRect(h, null(), 0) };
        Ok(())
    }
    fn show_review(&self, h: HWND) -> FormResult<()> {
        let selected = self.actions.review.get(index(h, PICK));
        let detail = if let Some(s) = selected {
            let t = self
                .store
                .cited_turn(&s.window_id, &s.turn_id)
                .map_err(message)?;
            let w = self
                .store
                .get_window(&s.window_id)
                .map_err(message)?
                .ok_or("The source recording is missing.")?;
            let src = if let Some(id) = t.source_id {
                self.store
                    .get_source(&s.window_id, &id)
                    .map_err(message)?
                    .map(|v| v.display_name)
                    .unwrap_or_default()
            } else {
                String::new()
            };
            format!(
                "{} / {} / {}\r\n{}",
                w.title,
                src,
                clock_ms(t.start_ms),
                t.text
            )
        } else {
            "No pending speaker matches.".into()
        };
        label(h, DETAIL, &detail);
        label(
            h,
            STATUS,
            &format!(
                "{} pending speaker suggestions. Only an explicit decision changes the speaker.",
                self.actions.review.len()
            ),
        );
        enable(h, ACCEPT, selected.is_some());
        enable(h, REJECT, selected.is_some());
        Ok(())
    }
    pub(super) fn reset_offset(&mut self) {
        self.actions.offset = 0;
    }
    pub(super) fn action(&mut self, h: HWND, id: i32, notification: u16) -> FormResult<()> {
        if self.tab == Tab::Notes && self.topic_action(h, id, notification)? {
            self.layout_actions(h);
            unsafe { InvalidateRect(h, null(), 0) };
            return Ok(());
        }
        if self.tab == Tab::People && self.voice_action(h, id, notification)? {
            unsafe { InvalidateRect(h, null(), 0) };
            return Ok(());
        }
        if self.tab == Tab::Archive && id == ARCHIVE_SELECTION && notification == LBN_SELCHANGE {
            let selected =
                unsafe { SendMessageW(control(h, ARCHIVE_SELECTION), LB_GETCURSEL, 0, 0) };
            if selected >= 0
                && let Some(window) = self.actions.windows.get(selected as usize)
            {
                return self.select_window(h, window.id.clone());
            }
            return Ok(());
        }
        if id == SEARCH_RESULTS && matches!(notification, 6 | 7) {
            unsafe { InvalidateRect(h, null(), 0) };
            return Ok(());
        }
        if notification == 1
            && matches!(
                id,
                DATES | COVERAGE | SOURCE | PERSON | PICK | SECOND | TARGET
            )
        {
            match (self.tab, id) {
                (Tab::Archive, PICK) => {
                    self.reset_player();
                    self.actions.selected_turn = self.actions.turns.get(index(h, PICK)).cloned();
                    self.transcript(h, !self.actions.full_transcript)?;
                    enable(h, PLAY, false);
                }
                (Tab::Search, DATES | SOURCE | PERSON) => {
                    match id {
                        DATES => self.actions.dates[1] = index(h, DATES),
                        SOURCE => {
                            self.actions.source = index(h, SOURCE)
                                .checked_sub(1)
                                .and_then(|i| self.actions.sources.get(i))
                                .cloned()
                                .unwrap_or_default()
                        }
                        PERSON => match index(h, PERSON) {
                            0 => self.actions.person = None,
                            1 => self.actions.person = Some(String::new()),
                            i => {
                                if let Some(person) = self.actions.people.get(i - 2) {
                                    self.actions.person = Some(person.id.clone());
                                }
                            }
                        },
                        _ => unreachable!(),
                    }
                    self.reset_search_page();
                    self.reload_results(h)?;
                    self.layout_actions(h);
                }
                (Tab::Archive, _) => {
                    self.actions.offset = 0;
                    self.reload_results(h)?;
                    self.layout_actions(h);
                }
                (Tab::People, PICK) if self.actions.voices.managing => self.show_review(h)?,
                (Tab::People, SECOND | TARGET) if self.actions.voices.managing => {
                    self.actions.pending_merge = None;
                    label(h, MERGE, "Merge into");
                    if id == SECOND {
                        self.show_voice_history(h)?;
                    }
                }
                _ => {}
            }
            return Ok(());
        }
        if notification != 0 {
            return Ok(());
        }
        match (self.tab, id) {
            (Tab::Archive, LOCAL_SETUP) if self.show_start_actions() => {
                if !self.parent.is_null()
                    && unsafe { PostMessageW(self.parent, OPEN_LOCAL_TRANSCRIPTION, 0, 0) } == 0
                {
                    return Err("Cannot switch views.".into());
                }
            }
            (Tab::Archive, TRANSCRIPT) => {
                if self.actions.reading
                    && self.actions.full_transcript
                    && !self.actions.search_return
                    && RecordingsLayout::new(
                        logical(self.dpi, unsafe { hwnd_width(h) }),
                        logical(self.dpi, unsafe { hwnd_height(h) }),
                        true,
                    )
                    .compact
                {
                    self.close_reader(h);
                } else {
                    self.transcript(h, false)?;
                }
            }
            (Tab::Archive, RENAME_RECORDING) => {
                let recording = self
                    .actions
                    .windows
                    .iter()
                    .find(|w| Some(&w.id) == self.selected.as_ref())
                    .ok_or("Select a recording to rename.")?;
                self.actions.renaming = Some(recording.id.clone());
                label(h, RECORDING_NAME, &recording.title);
                self.layout_actions(h);
                unsafe {
                    SetFocus(control(h, RECORDING_NAME));
                    SendMessageW(control(h, RECORDING_NAME), EM_SETSEL, 0, -1);
                }
            }
            (Tab::Archive, SAVE_RECORDING_NAME) => {
                let id = self
                    .actions
                    .renaming
                    .as_deref()
                    .ok_or("Choose Rename first.")?;
                self.store
                    .rename_recording(id, &value(h, RECORDING_NAME))
                    .map_err(message)?;
                self.actions.renaming = None;
                self.refresh_visible(h)?;
                label(h, STATUS, "Recording renamed.");
                unsafe { SetFocus(control(h, RENAME_RECORDING)) };
            }
            (Tab::Archive, FIND) => self.open_find(h)?,
            (Tab::Archive, FIND_PREVIOUS | FIND_NEXT) => self.step_find(h, id == FIND_NEXT),
            (Tab::Search, SEARCH_RESULTS) => self.activate_search_result(h),
            (Tab::Search, OPEN_IN_ARCHIVE) => self.open_search_recording(h)?,
            (Tab::Search, BACK_RESULTS) => self.back_to_results(h)?,
            (Tab::Archive, BACK_RESULTS) if self.actions.search_return => {
                self.back_to_results(h)?
            }
            (Tab::Search, PREVIEW_PLAY) => {
                let t = self
                    .actions
                    .preview_turn
                    .as_ref()
                    .ok_or("Preview a passage first.")?;
                let clip = self.locate_search_clip(t).inspect_err(|reason| {
                    label(h, AUDIO_REASON, reason);
                    enable(h, PREVIEW_PLAY, false);
                })?;
                self.actions.playback = Some(clip.play()?);
                label(h, STATUS, "Opening local audio output…");
                self.layout_actions(h);
            }
            (Tab::Search, PREVIEW_STOP) => {
                self.actions.playback = None;
                label(h, STATUS, "Playback stopped.");
                self.layout_actions(h);
            }
            (Tab::Archive, PLAYER) => {
                self.reset_player();
                enable(h, PLAY, false);
                let id = self.selected.as_ref().ok_or("Select a recording.")?;
                let rows = self.store.list_segments(id).map_err(message)?;
                let t = self.actions.selected_turn.as_ref();
                let start = t.map_or(0, |t| t.start_ms);
                let clip =
                    super::player::locate(&rows, t.and_then(|t| t.source_id.as_deref()), start)?;
                label(
                    h,
                    STATUS,
                    &format!(
                        "Player ready at {} (segment +{} ms). Select Play to listen.",
                        clock_ms(start),
                        clip.offset
                    ),
                );
                self.actions.clip = Some(clip);
                enable(h, PLAY, true);
            }
            (Tab::Archive, PLAY) => {
                self.actions.playback = Some(
                    self.actions
                        .clip
                        .as_ref()
                        .ok_or("Open the player first.")?
                        .play()?,
                );
                label(h, STATUS, "Opening local audio output…");
                self.layout_actions(h);
            }
            (Tab::Archive, STOP) => {
                self.actions.playback = None;
                label(h, STATUS, "Playback stopped.");
                self.layout_actions(h);
            }
            (Tab::Archive, EXPORT) => {
                if self.actions.export.is_some() {
                    return Err("An export is in progress.".into());
                }
                let id = self.selected.clone().ok_or("Select a recording.")?;
                let db = self
                    .store
                    .path()
                    .ok_or("No local library file.")?
                    .to_owned();
                let (tx, rx) = mpsc::channel();
                std::thread::Builder::new()
                    .name("archive-export".into())
                    .spawn(move || {
                        let result = (|| -> FormResult<String> {
                            let store = crate::library::open_archive(&db).map_err(message)?;
                            let parent = db.parent().ok_or("No library folder.")?.join("exports");
                            std::fs::create_dir_all(&parent).map_err(message)?;
                            let folder = parent.join(format!(
                                "export-{}-{}",
                                std::process::id(),
                                archive::now_ms()
                            ));
                            std::fs::create_dir(&folder).map_err(message)?;
                            let out = store.export_window(&id, folder).map_err(message)?;
                            Ok(match out.status {
                                archive::ExportStatus::Complete => {
                                    format!("Exported the recording to {}", out.path.display())
                                }
                                archive::ExportStatus::Partial => format!(
                                    "Exported partially: {} audio segment(s) unavailable. {}",
                                    out.missing_audio_segments,
                                    out.path.display()
                                ),
                                archive::ExportStatus::TranscriptOnly => {
                                    format!("Exported the transcript to {}", out.path.display())
                                }
                            })
                        })();
                        let _ = tx.send(result.unwrap_or_else(|e| format!("Export failed: {e}")));
                    })
                    .map_err(message)?;
                self.actions.export = Some(rx);
                enable(h, EXPORT, false);
                label(h, STATUS, "Exporting this recording locally…");
            }
            (Tab::Search, NEWER | OLDER) => {
                if id == OLDER && self.actions.search_more {
                    self.actions.search_page += 1;
                } else if id == NEWER && self.actions.search_page > 0 {
                    self.actions.search_page -= 1;
                } else {
                    return Ok(());
                }
                self.clear_search_selection();
                self.reload_results(h)?;
                self.layout_actions(h);
                self.focus_search_results(h);
            }
            (Tab::Archive, NEWER | OLDER) if !self.actions.search_return => {
                let step = self.page_size(h);
                if id == OLDER {
                    self.actions.offset += step;
                } else {
                    self.actions.offset = self.actions.offset.saturating_sub(step);
                }
                self.reload_results(h)?;
                self.layout_actions(h);
            }
            (Tab::People, ACCEPT | REJECT) if self.actions.voices.managing => {
                let s = self
                    .actions
                    .review
                    .get(index(h, PICK))
                    .ok_or("Select a pending suggestion.")?;
                self.store
                    .decide_suggestion(&s.id, id == ACCEPT)
                    .map_err(message)?;
                self.populate(h)?;
            }
            (Tab::People, RENAME) => {
                let p = self
                    .voice_profile(h)
                    .ok_or("Select a profile or a profile's example.")?;
                let name = value(h, ENTRY);
                if name.trim().is_empty() {
                    return Err("Enter a new profile name first.".into());
                }
                let keep = p.id.clone();
                self.store
                    .rename_person(&keep, name.trim())
                    .map_err(message)?;
                self.keep_profile(keep);
                self.populate(h)?;
                label(h, STATUS, "Profile renamed. Its history is preserved.");
            }
            (Tab::People, MERGE) if self.actions.voices.managing => {
                let from = self
                    .actions
                    .people
                    .get(index(h, SECOND))
                    .ok_or("Select a profile.")?;
                let to = index(h, TARGET)
                    .checked_sub(1)
                    .and_then(|i| self.actions.people.get(i))
                    .ok_or("Choose the profile to keep.")?;
                if from.id == to.id {
                    return Err("Choose two different profiles.".into());
                }
                let pair = (from.id.clone(), to.id.clone());
                if self.actions.pending_merge.as_ref() != Some(&pair) {
                    label(
                        h,
                        STATUS,
                        &format!(
                            "Confirm merging {} into {}. The second profile survives.",
                            from.display_name, to.display_name
                        ),
                    );
                    label(h, MERGE, "Confirm merge");
                    self.actions.pending_merge = Some(pair);
                } else {
                    self.store.merge_people(&pair.0, &pair.1).map_err(message)?;
                    self.keep_profile(pair.1);
                    self.populate(h)?;
                    label(h, STATUS, "Profiles merged. Merge history saved.");
                }
            }
            (Tab::People, MENTIONS) if self.actions.voices.managing => {
                let p = self
                    .actions
                    .people
                    .get(index(h, SECOND))
                    .ok_or("Select a profile.")?
                    .id
                    .clone();
                self.actions.playback_stopped();
                self.select_tab(Tab::Search);
                self.actions.search_query.clear();
                self.actions.source.clear();
                self.actions.dates[1] = 0;
                self.reset_search_page();
                self.actions.person = Some(p);
                self.populate(h)?;
                self.focus_search_results(h);
            }
            _ => {}
        }
        unsafe { InvalidateRect(h, null(), 0) };
        Ok(())
    }
    pub(super) fn refresh_visible(&mut self, h: HWND) -> FormResult<()> {
        self.refresh_archive_summary();
        match self.tab {
            Tab::Archive => self.requery(h, true)?,
            Tab::Search => {
                let position = ReaderPosition::get(h, PREVIEW);
                self.actions.people = self.store.list_people().map_err(message)?;
                self.load_search_filters(h)?;
                self.requery(h, true)?;
                position.restore();
            }
            Tab::People => self.refresh_people(h)?,
            Tab::Notes => self.load_topics(h)?,
        }
        self.layout_actions(h);
        unsafe { InvalidateRect(h, null(), 0) };
        Ok(())
    }
    pub(super) fn tick(&mut self, h: HWND) {
        if !self.actions.busy() && page_visible(h) {
            let result = self
                .store
                .refresh_topics(3)
                .map_err(message)
                .and_then(|updated| {
                    if updated != 0 {
                        self.refresh_visible(h)?;
                    }
                    Ok(())
                });
            if let Err(error) = result {
                self.error(h, error);
            }
        }
        if self.tab == Tab::People || self.actions.voices.listening() {
            self.tick_people(h);
        }
        if let Some(rx) = &self.actions.export
            && let Ok(done) = rx.try_recv()
        {
            self.actions.export = None;
            enable(h, EXPORT, self.selected.is_some());
            label(h, STATUS, &done);
        }
        if let Some(p) = &self.actions.playback {
            match p.updates.try_recv() {
                Ok(s) => label(h, STATUS, &s),
                Err(mpsc::TryRecvError::Disconnected) => {
                    self.actions.playback = None;
                    self.layout_actions(h);
                }
                Err(_) => {}
            }
        }
    }
    pub(super) fn error(&self, h: HWND, e: String) {
        label(h, STATUS, &e);
    }
    pub(super) fn focus_queue(&self, h: HWND) {
        if self.tab == Tab::People {
            let id = if self.actions.voices.managing {
                PICK
            } else {
                voice::PROFILE
            };
            unsafe { SetFocus(control(h, id)) };
        }
    }
}
