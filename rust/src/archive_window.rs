//! Native library pages (Recordings, Search, People, Topics). The main window owns
//! navigation, recording and transcription.

mod actions;
pub mod controls;
mod health;
pub mod palette;
mod passage;
mod player;
mod recordings;
use crate::archive::{self, PersonState, Store, Window};
use palette::*;
use passage::{SEARCH_TOOLBAR_TOP, SIDEBAR, SearchLayout};
use recordings::Layout as RecordingsLayout;
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::fs::File;
use std::io::Write;
use std::mem::{size_of, zeroed};
use std::path::Path;
use std::ptr::{null, null_mut};
use std::rc::Rc;
use windows_sys::Win32::{
    Foundation::{COLORREF, HINSTANCE, HWND, LPARAM, LRESULT, RECT, SIZE, WPARAM},
    Graphics::Gdi::{
        BI_RGB, BITMAPFILEHEADER, BITMAPINFO, BITMAPINFOHEADER, BeginPaint, BitBlt,
        CLEARTYPE_QUALITY, CLIP_DEFAULT_PRECIS, CreateCompatibleBitmap, CreateCompatibleDC,
        CreateDIBSection, CreateFontW, CreatePen, CreateSolidBrush, DEFAULT_CHARSET, DEFAULT_PITCH,
        DIB_RGB_COLORS, DT_END_ELLIPSIS, DT_LEFT, DT_SINGLELINE, DT_VCENTER, DT_WORDBREAK,
        DeleteDC, DeleteObject, DrawTextW, EndPaint, FillRect, GetDC, GetStockObject,
        GetTextExtentPoint32W, HDC, HFONT, InvalidateRect, MM_ANISOTROPIC, NULL_BRUSH,
        OUT_DEFAULT_PRECIS, PAINTSTRUCT, PS_SOLID, ReleaseDC, RestoreDC, RoundRect, SRCCOPY,
        SaveDC, SelectObject, SetBkColor, SetBkMode, SetMapMode, SetTextColor, SetViewportExtEx,
        SetWindowExtEx, TRANSPARENT, UpdateWindow,
    },
    System::LibraryLoader::GetModuleHandleW,
    UI::{
        Controls::EM_SETCUEBANNER,
        HiDpi::{GetDpiForSystem, GetDpiForWindow},
        Input::KeyboardAndMouse::{GetFocus, GetKeyState},
        WindowsAndMessaging::*,
    },
};

const CLASS: &str = "AudioCaptureArchiveWindow";
const SEARCH_ID: i32 = 9001;
const EN_CHANGE: u16 = 0x0300;
const SEARCH_LIST_KEY: u32 = WM_APP + 11;
const RECORDING_FIND_KEY: u32 = WM_APP + 12;
pub const OPEN_LOCAL_TRANSCRIPTION: u32 = WM_APP + 17;
/// Posted to the owning shell when the visible view changes; `wparam` indexes [`VIEWS`].
pub const VIEW_CHANGED: u32 = WM_APP + 18;
/// View names accepted by [`set_view`], in the order the shell lists them.
pub const VIEWS: [&str; 4] = ["archive", "search", "people", "notes"];
pub const OPEN_TRANSCRIBE: &str = "Go to Transcribe";
const TOP: i32 = 58;
const ROW: i32 = 62;
const ARCHIVE_LIST_TOP: i32 = 174;
// Tall enough for the descenders of the page title.
const TITLE_TOP: i32 = 66;
const TITLE_HEIGHT: i32 = 40;
// The action row and the status line sit below the list.
const LIST_FOOT: i32 = 97;
const WM_DRAWITEM_MSG: u32 = 0x002b;
const ODS_FOCUS: u32 = 0x0010;

#[repr(C)]
#[allow(dead_code)]
struct DrawItemStruct {
    control_type: u32,
    control_id: u32,
    item_id: u32,
    item_action: u32,
    item_state: u32,
    item_window: HWND,
    dc: HDC,
    rect: RECT,
    item_data: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Tab {
    Archive,
    Search,
    People,
    Notes,
}

impl Tab {
    fn label(self) -> &'static str {
        match self {
            Self::Archive => "Recordings",
            Self::Search => "Search",
            Self::People => "People",
            Self::Notes => "Topics",
        }
    }

    fn all() -> [Self; 4] {
        [Self::Archive, Self::Search, Self::People, Self::Notes]
    }

    fn index(self) -> usize {
        Self::all().iter().position(|tab| *tab == self).unwrap_or(0)
    }

    fn next(self) -> Self {
        Self::all()[(self.index() + 1) % 4]
    }
}

struct State {
    parent: HWND,
    store: Store,
    tab: Tab,
    selected: Option<String>,
    query: String,
    font: HFONT,
    bold: HFONT,
    title: HFONT,
    mono: HFONT,
    search_font: HFONT,
    dpi: i32,
    focused: bool,
    actions: actions::Actions,
    recordings_usage: String,
    local_year: u16,
    pending_suggestions: usize,
    /// What catch-up brought in, when the main window's navigation rail cannot show it.
    catch_up: String,
    archive_health: HashMap<String, health::RecordingHealth>,
}

fn scaled(dpi: i32, value: i32) -> i32 {
    value * dpi.max(96) / 96
}

fn logical(dpi: i32, value: i32) -> i32 {
    value * 96 / dpi.max(96)
}

impl State {
    unsafe fn new(parent: HWND, hwnd: HWND) -> Result<Self, String> {
        // The native shell is already bound; the standalone archive preview is not.
        let path = crate::library::bind_archive()?;
        let store = crate::library::open_archive(&path).map_err(|error| error.to_string())?;
        let dpi = unsafe { GetDpiForWindow(hwnd) }.max(96) as i32;
        let font = unsafe { make_font(96, 13, 400) };
        let bold = unsafe { make_font(96, 13, 600) };
        let title = unsafe { make_font(96, 22, 600) };
        let mono = unsafe { make_font(96, 11, 600) };
        let search_font = unsafe { make_font(dpi, 13, 400) };
        let search = unsafe {
            CreateWindowExW(
                0,
                wide("EDIT").as_ptr(),
                wide("").as_ptr(),
                WS_CHILD | WS_TABSTOP | WS_BORDER | ES_AUTOHSCROLL as u32,
                0,
                0,
                0,
                0,
                hwnd,
                SEARCH_ID as usize as _,
                GetModuleHandleW(null()),
                null(),
            )
        };
        if search.is_null() {
            return Err("Cannot create the library search box.".into());
        }
        unsafe {
            SendMessageW(search, WM_SETFONT, search_font as usize, 1);
            SendMessageW(
                search,
                EM_SETCUEBANNER,
                0,
                wide("Search the library").as_ptr() as isize,
            );
        }
        Ok(Self {
            parent,
            store,
            tab: Tab::Archive,
            selected: None,
            query: String::new(),
            font,
            bold,
            title,
            mono,
            search_font,
            dpi,
            focused: false,
            actions: Default::default(),
            recordings_usage: String::new(),
            local_year: 0,
            pending_suggestions: 0,
            catch_up: String::new(),
            archive_health: HashMap::new(),
        })
    }

    fn refresh_archive_summary(&mut self) {
        self.local_year = recordings::local_time(archive::now_ms()).map_or(0, |t| t.wYear);
        self.recordings_usage = match self.store.usage_bytes() {
            Ok(bytes) if bytes >= 0 => format!("Recordings: {}", byte_size(bytes as u64)),
            _ => "Recording size unavailable".into(),
        };
        if self.tab != Tab::People {
            self.pending_suggestions = self
                .store
                .list_suggestions(Some("suggested"))
                .map_or(0, |items| items.len());
        }
    }

    fn select_tab(&mut self, tab: Tab) {
        self.tab = tab;
        if !self.parent.is_null() {
            unsafe { PostMessageW(self.parent, VIEW_CHANGED, tab.index(), 0) };
        }
    }

    unsafe fn set_tab(&mut self, hwnd: HWND, tab: Tab) {
        let from = (tab == Tab::Notes && self.tab == Tab::Archive && self.actions.reading)
            .then(|| self.actions.selected_turn.clone())
            .flatten();
        self.select_tab(tab);
        self.actions.renaming = None;
        self.actions.playback_stopped();
        self.leave_archive_reader();
        self.reset_offset();
        if let Err(e) = self.populate(hwnd) {
            self.error(hwnd, e);
        }
        if tab == Tab::Notes {
            if let Some(turn) = from
                && let Err(error) = self.enter_topics_from(hwnd, Some(&turn))
            {
                self.error(hwnd, error);
            }
            self.focus_topics(hwnd);
        }
        if tab == Tab::People {
            self.check_people_models(hwnd);
        }
        if tab == Tab::Search {
            self.focus_search_results(hwnd);
        }
        self.focus_queue(hwnd);
        unsafe {
            InvalidateRect(hwnd, null(), 0);
        }
    }

    unsafe fn refresh_query(&mut self, hwnd: HWND) {
        let query = actions::value(hwnd, SEARCH_ID);
        if self.query == query {
            return;
        }
        self.query = query;
        if self.tab == Tab::Search {
            self.reset_search_page();
        } else {
            self.reset_offset();
        }
        if let Err(e) = self.reload_results(hwnd) {
            self.error(hwnd, e);
        }
        self.layout_actions(hwnd);
    }
}

unsafe fn make_font(dpi: i32, points: i32, weight: i32) -> HFONT {
    let face = wide("Segoe UI Variable Text");
    unsafe {
        CreateFontW(
            -(points * dpi / 72),
            0,
            0,
            0,
            weight,
            0,
            0,
            0,
            DEFAULT_CHARSET as u32,
            OUT_DEFAULT_PRECIS as u32,
            CLIP_DEFAULT_PRECIS as u32,
            CLEARTYPE_QUALITY as u32,
            DEFAULT_PITCH as u32,
            face.as_ptr(),
        )
    }
}

fn wide(value: &str) -> Vec<u16> {
    value.encode_utf16().chain(Some(0)).collect()
}

fn fill(hdc: HDC, x: i32, y: i32, w: i32, h: i32, color: COLORREF) {
    let color = if PAINT_HC.get() {
        system_color(if color == teal_bright() {
            gdi::COLOR_HIGHLIGHT
        } else {
            gdi::COLOR_WINDOW
        })
    } else {
        color
    };
    let brush = unsafe { CreateSolidBrush(color) };
    let rect = RECT {
        left: x,
        top: y,
        right: x + w.max(0),
        bottom: y + h.max(0),
    };
    unsafe {
        FillRect(hdc, &rect, brush);
        DeleteObject(brush as _);
    }
}

fn card(hdc: HDC, x: i32, y: i32, w: i32, h: i32, fill_color: COLORREF, border: COLORREF) {
    let (fill_color, border) = if PAINT_HC.get() {
        (
            system_color(gdi::COLOR_WINDOW),
            system_color(gdi::COLOR_WINDOWTEXT),
        )
    } else {
        (fill_color, border)
    };
    let brush = unsafe { CreateSolidBrush(fill_color) };
    let pen = unsafe { CreatePen(PS_SOLID, 1, border) };
    let old_brush = unsafe { SelectObject(hdc, brush as _) };
    let old_pen = unsafe { SelectObject(hdc, pen as _) };
    unsafe {
        RoundRect(hdc, x, y, x + w, y + h, 12, 12);
        SelectObject(hdc, old_pen);
        SelectObject(hdc, old_brush);
        DeleteObject(pen as _);
        DeleteObject(brush as _);
    }
}

fn text(
    hdc: HDC,
    value: &str,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    font: HFONT,
    color: COLORREF,
    flags: u32,
) {
    let mut rect = RECT {
        left: x,
        top: y,
        right: x + w.max(0),
        bottom: y + h.max(0),
    };
    let value = wide(value);
    let old = unsafe { SelectObject(hdc, font as _) };
    unsafe {
        SetTextColor(
            hdc,
            if PAINT_HC.get() {
                system_color(gdi::COLOR_WINDOWTEXT)
            } else {
                color
            },
        );
        SetBkMode(hdc, TRANSPARENT as i32);
        DrawTextW(
            hdc,
            value.as_ptr(),
            (value.len() - 1) as i32,
            &mut rect,
            flags | gdi::DT_NOPREFIX,
        );
        SelectObject(hdc, old);
    }
}

fn text_width(hdc: HDC, value: &str, font: HFONT) -> i32 {
    let value = wide(value);
    let mut size: SIZE = unsafe { zeroed() };
    let old = unsafe { SelectObject(hdc, font as _) };
    let ok =
        unsafe { GetTextExtentPoint32W(hdc, value.as_ptr(), (value.len() - 1) as i32, &mut size) };
    unsafe { SelectObject(hdc, old) };
    if ok == 0 {
        value.len() as i32 * 7
    } else {
        size.cx
    }
}

fn byte_size(bytes: u64) -> String {
    match bytes {
        0..=999 => format!("{bytes} B"),
        1_000..=999_999 => format!("{:.1} kB", bytes as f64 / 1_000.0),
        1_000_000..=999_999_999 => format!("{:.1} MB", bytes as f64 / 1_000_000.0),
        _ => format!("{:.1} GB", bytes as f64 / 1_000_000_000.0),
    }
}

fn pill(hdc: HDC, value: &str, x: i32, y: i32, font: HFONT, color: COLORREF) -> i32 {
    let width = (text_width(hdc, value, font) + 22).max(54);
    card(hdc, x, y, width, 24, c(18, 33, 38), color);
    text(
        hdc,
        value,
        x + 10,
        y + 2,
        width - 20,
        20,
        font,
        color,
        DT_LEFT | DT_VCENTER | DT_SINGLELINE,
    );
    width
}

fn topbar(hdc: HDC, state: &State, width: i32) {
    fill(hdc, SIDEBAR, 0, width - SIDEBAR, TOP, c(11, 20, 24));
    fill(hdc, SIDEBAR, TOP - 1, width - SIDEBAR, 1, c(29, 47, 53));
    let usage_x = (width - 24 - text_width(hdc, &state.recordings_usage, state.mono) - 22).max(8);
    pill(
        hdc,
        &state.recordings_usage,
        usage_x,
        17,
        state.mono,
        teal_bright(),
    );
    let mut free_right = usage_x;
    if state.tab != Tab::People && state.pending_suggestions > 0 {
        let hint = format!("People: {} to review", state.pending_suggestions);
        let hint_x = usage_x - 32 - text_width(hdc, &hint, state.mono);
        if hint_x >= 8 {
            pill(hdc, &hint, hint_x, 17, state.mono, warn());
            free_right = hint_x;
        }
    }
    if !state.catch_up.is_empty() {
        text(
            hdc,
            &state.catch_up,
            SIDEBAR + 24,
            0,
            free_right - SIDEBAR - 40,
            TOP,
            state.font,
            mist(),
            DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS,
        );
    }
}

unsafe fn draw(hwnd: HWND, state: &mut State) {
    let mut client: RECT = unsafe { zeroed() };
    unsafe { GetClientRect(hwnd, &mut client) };
    let width = client.right.max(1);
    let height = client.bottom.max(1);
    let screen = unsafe { GetDC(hwnd) };
    let memory = unsafe { CreateCompatibleDC(screen) };
    let bitmap = unsafe { CreateCompatibleBitmap(screen, width, height) };
    let old = unsafe { SelectObject(memory, bitmap as _) };
    let dpi = state.dpi;
    unsafe {
        SetMapMode(memory, MM_ANISOTROPIC);
        SetWindowExtEx(memory, 96, 96, null_mut());
        SetViewportExtEx(memory, dpi, dpi, null_mut());
        draw_to(memory, state, width * 96 / dpi, height * 96 / dpi);
    }
    unsafe {
        BitBlt(screen, 0, 0, width, height, memory, 0, 0, SRCCOPY);
        SelectObject(memory, old);
        DeleteObject(bitmap as _);
        DeleteDC(memory);
        ReleaseDC(hwnd, screen);
    }
}

unsafe fn draw_to(hdc: HDC, state: &State, width: i32, height: i32) {
    PAINT_HC.set(controls::high_contrast());
    fill(hdc, 0, 0, width, height, bg());
    topbar(hdc, state, width);
    let content_x = SIDEBAR + 24;
    let content_w = (width - content_x - 24).max(200);
    match state.tab {
        Tab::Archive => draw_archive(hdc, state, width, height),
        Tab::Search => draw_search(hdc, state, width, height),
        Tab::People => text(
            hdc,
            state.tab.label(),
            content_x,
            TITLE_TOP - 7,
            (content_w - 172).max(68),
            TITLE_HEIGHT,
            state.title,
            paper(),
            DT_LEFT | DT_VCENTER | DT_SINGLELINE,
        ),
        Tab::Notes => state.draw_topics(hdc, width, height),
    }
}

fn draw_archive_row(hdc: HDC, state: &State, item_index: usize, rect: &RECT, item_state: u32) {
    PAINT_HC.set(controls::high_contrast());
    let Some(window) = state.actions.windows.get(item_index) else {
        return;
    };
    let dpi = state.dpi.max(96);
    let saved = unsafe { SaveDC(hdc) };
    unsafe {
        SetMapMode(hdc, MM_ANISOTROPIC);
        SetWindowExtEx(hdc, 96, 96, null_mut());
        SetViewportExtEx(hdc, dpi, dpi, null_mut());
    }
    let x = logical(dpi, rect.left);
    let y = logical(dpi, rect.top);
    let width = logical(dpi, rect.right - rect.left).max(0);
    let selected = state.selected.as_deref() == Some(window.id.as_str());
    card(
        hdc,
        x,
        y,
        width,
        ROW - 6,
        if selected { c(20, 48, 45) } else { panel() },
        if selected {
            c(36, 80, 72)
        } else {
            c(29, 47, 53)
        },
    );
    if selected {
        fill(hdc, x + 1, y + 4, 3, ROW - 14, teal_bright());
    }
    if item_state & ODS_FOCUS != 0 {
        unsafe {
            let ring = CreatePen(
                PS_SOLID,
                1,
                if PAINT_HC.get() {
                    system_color(gdi::COLOR_HIGHLIGHT)
                } else {
                    teal_bright()
                },
            );
            let old_pen = SelectObject(hdc, ring as _);
            let old_brush = SelectObject(hdc, GetStockObject(NULL_BRUSH) as _);
            RoundRect(hdc, x + 4, y + 3, x + width - 4, y + ROW - 9, 8, 8);
            SelectObject(hdc, old_brush);
            SelectObject(hdc, old_pen);
            DeleteObject(ring as _);
        }
    }
    let local = recordings::local_time(window.started_at);
    let time = local.as_ref().map_or_else(
        || "—".into(),
        |t| format!("{:02}:{:02}", t.wHour, t.wMinute),
    );
    let date = local.as_ref().map_or_else(
        || "—".into(),
        |t| recordings::short_date(t, state.local_year),
    );
    let time_width = text_width(hdc, &date, state.mono).max(54);
    let name_x = 24 + time_width;
    text(
        hdc,
        &time,
        x + 12,
        y + 5,
        58,
        18,
        state.mono,
        mist(),
        DT_LEFT | DT_VCENTER | DT_SINGLELINE,
    );
    text(
        hdc,
        &date,
        x + 12,
        y + 29,
        time_width,
        16,
        state.mono,
        dim(),
        DT_LEFT | DT_VCENTER | DT_SINGLELINE,
    );
    text(
        hdc,
        &window.title,
        x + name_x,
        y + 5,
        width - name_x - 12,
        20,
        state.bold,
        paper(),
        DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS,
    );
    let health = state.archive_health.get(&window.id);
    let status = health.map_or_else(
        || "Unknown · Source coverage unavailable".to_string(),
        |health| {
            format!(
                "{} · {} · {}",
                health.state_label(),
                health.coverage_label(),
                duration(window.started_at, window.ended_at)
            )
        },
    );
    text(
        hdc,
        &status,
        x + name_x,
        y + 28,
        width - name_x - 12,
        18,
        state.font,
        mist(),
        DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS,
    );
    if saved != 0 {
        unsafe { RestoreDC(hdc, saved) };
    }
}

fn draw_archive(hdc: HDC, state: &State, w: i32, height: i32) {
    let x = SIDEBAR + 24;
    let width = w - x - 24;
    let layout = RecordingsLayout::new(w, height, state.actions.reading);
    text(
        hdc,
        state.tab.label(),
        x,
        TITLE_TOP,
        width,
        TITLE_HEIGHT,
        state.title,
        paper(),
        DT_LEFT | DT_VCENTER | DT_SINGLELINE,
    );
    text(
        hdc,
        "Everything you recorded or transcribed, newest first.",
        x,
        104,
        width,
        20,
        state.font,
        mist(),
        DT_LEFT | DT_VCENTER | DT_SINGLELINE,
    );
    if !state.actions.search_return {
        text(
            hdc,
            "Filter",
            x,
            SEARCH_TOOLBAR_TOP,
            50,
            32,
            state.bold,
            mist(),
            DT_LEFT | DT_VCENTER | DT_SINGLELINE,
        );
    }
    let windows = &state.actions.windows;
    if windows.is_empty() {
        let welcome = state.show_start_actions();
        let card_w = if welcome { width } else { layout.list.w };
        card(hdc, x, ARCHIVE_LIST_TOP, card_w, 120, panel(), line());
        text(
            hdc,
            if welcome {
                "Nothing here yet. What you record or transcribe appears here automatically, with its text."
            } else {
                "No matching recordings. Clear the search and filters to see everything."
            },
            x + 16,
            ARCHIVE_LIST_TOP + 12,
            card_w - 32,
            56,
            state.font,
            mist(),
            DT_LEFT | DT_WORDBREAK,
        );
    }
    if let Some(window) = state
        .selected
        .as_deref()
        .and_then(|id| windows.iter().find(|window| window.id == id))
    {
        draw_detail(hdc, state, window, &layout);
    }
}

fn draw_detail(hdc: HDC, state: &State, window: &Window, layout: &RecordingsLayout) {
    let r = layout.detail;
    let (x, y, width) = (r.x, r.y, r.w);
    card(hdc, x, y, width, r.h, raised(), line());
    if !layout.compact {
        text(
            hdc,
            "SELECTED RECORDING",
            x + 16,
            y + 8,
            width - 32,
            16,
            state.mono,
            dim(),
            DT_LEFT | DT_VCENTER | DT_SINGLELINE,
        );
    }
    if state.actions.renaming.is_none() {
        text(
            hdc,
            &window.title,
            x + 16,
            layout.title_y,
            width - 118,
            28,
            state.bold,
            paper(),
            DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS,
        );
    }
    if state.actions.reading {
        return;
    }
    let mut turn_y = layout.pick_y + 38;
    let bottom = r.y + r.h;
    if turn_y + 20 > bottom {
        return;
    }
    if !state.actions.turns.is_empty() {
        text(
            hdc,
            &format!(
                "Transcript · {}",
                actions::passage_count(state.actions.turns.len())
            ),
            x + 16,
            turn_y,
            width - 32,
            16,
            state.mono,
            dim(),
            DT_LEFT | DT_VCENTER | DT_SINGLELINE,
        );
        turn_y += 24;
        for turn in state.actions.turns.iter().take(7) {
            if turn_y + 56 > bottom {
                break;
            }
            text(
                hdc,
                &clock_ms(turn.start_ms),
                x + 16,
                turn_y,
                60,
                18,
                state.mono,
                teal_bright(),
                DT_LEFT | DT_VCENTER | DT_SINGLELINE,
            );
            text(
                hdc,
                &turn.text,
                x + 88,
                turn_y,
                width - 104,
                66,
                state.font,
                paper(),
                DT_LEFT | DT_WORDBREAK,
            );
            turn_y += 72;
        }
    } else {
        text(
            hdc,
            "No transcript yet.",
            x + 16,
            turn_y,
            width - 32,
            40,
            state.font,
            mist(),
            DT_LEFT | DT_WORDBREAK,
        );
    }
}

fn draw_search(hdc: HDC, state: &State, width: i32, height: i32) {
    let layout = SearchLayout::new(width, height, state.actions.preview_open);
    let x = layout.content.x;
    let width = layout.content.w;
    text(
        hdc,
        state.tab.label(),
        x,
        TITLE_TOP,
        width,
        TITLE_HEIGHT,
        state.title,
        paper(),
        DT_LEFT | DT_VCENTER | DT_SINGLELINE,
    );
    text(
        hdc,
        "Compare passages here; open a recording to read its full transcript.",
        x,
        104,
        width,
        20,
        state.font,
        mist(),
        DT_LEFT | DT_VCENTER | DT_SINGLELINE,
    );
    if let Some(pane) = layout.preview {
        text(
            hdc,
            "Passage preview",
            pane.x,
            pane.y - 27,
            pane.w - 140,
            22,
            state.bold,
            paper(),
            DT_LEFT | DT_VCENTER | DT_SINGLELINE,
        );
    }
    let Some(list) = layout.results else { return };
    let hits = &state.actions.hits;
    let first = state.actions.search_first;
    let shown = layout.capacity().min(hits.len().saturating_sub(first));
    text(
        hdc,
        &if shown > 0 {
            format!("Rows {}–{} of {}", first + 1, first + shown, hits.len())
        } else {
            "0 passages".into()
        },
        list.x + 166,
        list.y - 24,
        list.w - 166,
        18,
        state.mono,
        dim(),
        DT_LEFT | DT_VCENTER | DT_SINGLELINE,
    );
    let selected = state.actions.hit_index();
    let focus = unsafe { GetFocus() };
    let list_focused =
        !focus.is_null() && unsafe { GetDlgCtrlID(focus) } == actions::SEARCH_RESULTS;
    for (slot, hit) in hits.iter().skip(first).take(shown).enumerate() {
        let Some(r) = layout.card(slot) else { break };
        let (x, y, width) = (r.x, r.y, r.w);
        let active = selected == Some(first + slot);
        let title = state
            .store
            .get_window(&hit.window_id)
            .ok()
            .flatten()
            .map(|window| window.title)
            .unwrap_or_else(|| hit.window_id.clone());
        card(
            hdc,
            x,
            y,
            width,
            r.h,
            panel(),
            if active && list_focused {
                copper()
            } else if active {
                teal()
            } else {
                line()
            },
        );
        if active {
            fill(hdc, x + 2, y + 8, 3, r.h - 16, teal_bright());
        }
        text(
            hdc,
            &clock_ms(hit.start_ms),
            x + 12,
            y + 8,
            74,
            18,
            state.mono,
            teal_bright(),
            DT_LEFT | DT_VCENTER | DT_SINGLELINE,
        );
        text(
            hdc,
            &title,
            x + 94,
            y + 6,
            width - 106,
            18,
            state.bold,
            mist(),
            DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS,
        );
        text(
            hdc,
            &hit.text.replace("<mark>", "").replace("</mark>", ""),
            x + 94,
            y + 26,
            width - 106,
            42,
            state.font,
            paper(),
            DT_LEFT | DT_WORDBREAK,
        );
    }
    if hits.is_empty() {
        text(
            hdc,
            "No passages on this page.",
            x,
            list.y,
            list.w,
            30,
            state.font,
            mist(),
            DT_LEFT | DT_VCENTER | DT_SINGLELINE,
        );
    }
}

fn day_label(ms: i64) -> String {
    recordings::local_time(ms).map_or_else(
        || "—".into(),
        |t| format!("{:04}-{:02}-{:02}", t.wYear, t.wMonth, t.wDay),
    )
}

fn clock(ms: i64) -> String {
    recordings::local_time(ms).map_or_else(
        || "—".into(),
        |t| format!("{:02}:{:02}", t.wHour, t.wMinute),
    )
}

fn clock_ms(ms: i64) -> String {
    let seconds = (ms / 1000).max(0);
    format!(
        "{:02}:{:02}:{:02}",
        seconds / 3600,
        (seconds / 60) % 60,
        seconds % 60
    )
}

fn duration(start: i64, end: Option<i64>) -> String {
    let seconds = ((end.unwrap_or_else(archive::now_ms) - start).max(0) / 1000) as u64;
    if seconds >= 3600 {
        format!("{}h {:02}m", seconds / 3600, (seconds / 60) % 60)
    } else {
        format!("{}m {:02}s", seconds / 60, seconds % 60)
    }
}

unsafe fn on_click(hwnd: HWND, state: &mut State, x: i32, y: i32) {
    let w = logical(state.dpi, unsafe { hwnd_width(hwnd) });
    let left = SIDEBAR + 24;
    if !(left..w - 24).contains(&x) {
        return;
    }
    let result = match state.tab {
        Tab::Search => {
            let first = state.actions.search_first;
            let count = state.actions.hits.len().saturating_sub(first);
            if let Some(slot) = state.search_layout(hwnd).hit_test(x, y, count) {
                state.preview_search_hit(hwnd, first + slot, true);
            }
            Ok(())
        }
        _ => Ok(()),
    };
    if let Err(e) = result {
        state.error(hwnd, e);
    }
}

unsafe fn hwnd_width(hwnd: HWND) -> i32 {
    let mut rect: RECT = unsafe { zeroed() };
    unsafe { GetClientRect(hwnd, &mut rect) };
    rect.right.max(1)
}

unsafe fn hwnd_height(hwnd: HWND) -> i32 {
    let mut rect: RECT = unsafe { zeroed() };
    unsafe { GetClientRect(hwnd, &mut rect) };
    rect.bottom.max(1)
}

thread_local! {
    static ACTIVE: Cell<HWND> = const { Cell::new(null_mut()) };
    static PAINT_HC: Cell<bool> = const { Cell::new(false) };
}

use windows_sys::Win32::Graphics::Gdi as gdi;

fn system_color(index: gdi::SYS_COLOR_INDEX) -> COLORREF {
    unsafe { gdi::GetSysColor(index) }
}

fn page_visible(h: HWND) -> bool {
    unsafe {
        let root = GetAncestor(h, GA_ROOT);
        GetWindowLongPtrW(h, GWL_STYLE) as u32 & WS_VISIBLE != 0
            && GetWindowLongPtrW(root, GWL_STYLE) as u32 & WS_VISIBLE != 0
            && IsIconic(root) == 0
    }
}

impl Drop for State {
    fn drop(&mut self) {
        unsafe {
            for font in [
                self.font,
                self.bold,
                self.title,
                self.mono,
                self.search_font,
            ] {
                DeleteObject(font as _);
            }
        }
    }
}

unsafe fn state_ref(h: HWND) -> Option<Rc<RefCell<State>>> {
    let p = unsafe { GetWindowLongPtrW(h, GWLP_USERDATA) } as *const RefCell<State>;
    if p.is_null() {
        None
    } else {
        unsafe {
            Rc::increment_strong_count(p);
            Some(Rc::from_raw(p))
        }
    }
}

/// Route keys from child controls through the archive, not the recorder dialog.
pub fn route_message(msg: &MSG) -> bool {
    unsafe {
        let h = ACTIVE.get();
        if h.is_null() || (h != msg.hwnd && IsChild(h, msg.hwnd) == 0) {
            return false;
        }
        if matches!(msg.message, WM_KEYDOWN | WM_KEYUP)
            && msg.wParam == 0x09
            && GetWindowLongPtrW(h, GWL_STYLE) as u32 & WS_CHILD != 0
        {
            // The host owns Tab traversal across WS_EX_CONTROLPARENT, as for Settings.
            return false;
        }
        if msg.message == WM_KEYDOWN {
            let key = msg.wParam;
            if key == 0x0d {
                let action = if msg.hwnd == GetDlgItem(h, actions::TOPIC_PASSAGES) {
                    Some(actions::TOPIC_OPEN)
                } else if msg.hwnd == GetDlgItem(h, actions::RECORDING_NAME) {
                    Some(actions::SAVE_RECORDING_NAME)
                } else {
                    None
                };
                if let Some(id) = action {
                    SendMessageW(h, WM_COMMAND, id as usize, GetDlgItem(h, id) as isize);
                    return true;
                }
            }
            if GetParent(msg.hwnd) == h
                && msg.hwnd != GetDlgItem(h, actions::SEARCH_RESULTS)
                && controls::enter_clicks(msg)
            {
                return true;
            }
            if (0x70..=0x74).contains(&key)
                || key == 0x1b
                || (msg.hwnd == GetDlgItem(h, actions::ARCHIVE_SELECTION) && key == 0x0d)
            {
                SendMessageW(h, WM_KEYDOWN, key, msg.lParam);
                return true;
            }
            if key == 0x46 && GetKeyState(0x11) < 0 {
                let archive = state_ref(h)
                    .and_then(|cell| cell.try_borrow().ok().map(|s| s.tab == Tab::Archive));
                if archive == Some(true) {
                    SendMessageW(h, RECORDING_FIND_KEY, key, 0);
                    return true;
                }
            }
            if msg.hwnd == GetDlgItem(h, actions::FIND_EDIT) && key == 0x0d {
                SendMessageW(
                    h,
                    RECORDING_FIND_KEY,
                    key,
                    isize::from(GetKeyState(0x10) < 0),
                );
                return true;
            }
            if msg.hwnd == GetDlgItem(h, actions::SEARCH_RESULTS)
                && matches!(key, 0x0d | 0x26 | 0x28)
            {
                SendMessageW(h, SEARCH_LIST_KEY, key, 0);
                return true;
            }
            if msg.hwnd == GetDlgItem(h, SEARCH_ID) && matches!(key, 0x0d | 0x26 | 0x28) {
                // Let the edit handle these rather than invoking a dialog default button.
                TranslateMessage(msg);
                DispatchMessageW(msg);
                return true;
            }
        }
        IsDialogMessageW(h, msg) != 0
    }
}

unsafe extern "system" fn window_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    unsafe {
        if msg == WM_NCDESTROY {
            let ptr = SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0) as *const RefCell<State>;
            if ACTIVE.get() == hwnd {
                ACTIVE.set(null_mut());
            }
            if !ptr.is_null() {
                drop(Rc::from_raw(ptr));
            }
            return DefWindowProcW(hwnd, msg, wp, lp);
        }
        if msg == WM_CLOSE && GetWindowLongPtrW(hwnd, GWL_STYLE) as u32 & WS_CHILD != 0 {
            return 0; // The main window owns the lifetime of the embedded page.
        }
        if matches!(
            msg,
            WM_CTLCOLOREDIT | WM_CTLCOLORSTATIC | WM_CTLCOLORLISTBOX
        ) {
            if controls::high_contrast() {
                return DefWindowProcW(hwnd, msg, wp, lp);
            }
            let dc = wp as HDC;
            SetTextColor(dc, paper());
            SetBkColor(dc, panel());
            windows_sys::Win32::Graphics::Gdi::SetDCBrushColor(dc, panel());
            return GetStockObject(windows_sys::Win32::Graphics::Gdi::DC_BRUSH) as LRESULT;
        }
        if msg == WM_GETMINMAXINFO && lp != 0 {
            let dpi = GetDpiForWindow(hwnd).max(96) as i32;
            let m = &mut *(lp as *mut MINMAXINFO);
            m.ptMinTrackSize.x = scaled(dpi, 800);
            m.ptMinTrackSize.y = scaled(dpi, 570);
            return 0;
        }
        let Some(cell) = state_ref(hwnd) else {
            return DefWindowProcW(hwnd, msg, wp, lp);
        };
        // Setting child captions, positions, and focus sends synchronous notifications.
        // The outer command owns the view. Never borrow its state again in a nested message.
        let Ok(mut state) = cell.try_borrow_mut() else {
            return DefWindowProcW(hwnd, msg, wp, lp);
        };
        match msg {
            WM_SETFOCUS | WM_KILLFOCUS => {
                state.focused = msg == WM_SETFOCUS;
                InvalidateRect(hwnd, null(), 0);
            }
            WM_DRAWITEM_MSG if lp != 0 => {
                let item = &*(lp as *const DrawItemStruct);
                if item.control_id as i32 == actions::ARCHIVE_SELECTION {
                    draw_archive_row(
                        item.dc,
                        &state,
                        item.item_id as usize,
                        &item.rect,
                        item.item_state,
                    );
                    return 1;
                }
                if item.control_type == 2 {
                    // ODT_LISTBOX: every other list on these pages is a text list.
                    controls::draw_list_row(
                        &*(lp as *const windows_sys::Win32::UI::Controls::DRAWITEMSTRUCT),
                        panel(),
                    );
                    return 1;
                }
                if item.control_type == 4 {
                    // ODT_BUTTON: the layout is the system's DRAWITEMSTRUCT.
                    controls::draw_button(
                        &*(lp as *const windows_sys::Win32::UI::Controls::DRAWITEMSTRUCT),
                        if item.control_id as i32 == actions::LOCAL_SETUP {
                            controls::Look::Primary
                        } else {
                            controls::Look::Plain
                        },
                    );
                    return 1;
                }
            }
            WM_SIZE => {
                state.resize_search(hwnd);
                state.layout_actions(hwnd);
                InvalidateRect(hwnd, null(), 0);
            }
            WM_SHOWWINDOW => {
                if state.tab == Tab::People {
                    if wp == 0 {
                        state.actions.playback_stopped();
                    } else {
                        state.set_tab(hwnd, Tab::People);
                    }
                } else if wp != 0 {
                    state.refresh_archive_summary();
                }
                drop(state);
                return DefWindowProcW(hwnd, msg, wp, lp);
            }
            WM_PAINT => {
                let mut ps: PAINTSTRUCT = zeroed();
                BeginPaint(hwnd, &mut ps);
                draw(hwnd, &mut state);
                EndPaint(hwnd, &ps);
            }
            // Printing (window capture, thumbnails) draws the same page into the caller's DC.
            WM_PRINTCLIENT => {
                let dc = wp as HDC;
                let saved = SaveDC(dc);
                let dpi = state.dpi;
                SetMapMode(dc, MM_ANISOTROPIC);
                SetWindowExtEx(dc, 96, 96, null_mut());
                SetViewportExtEx(dc, dpi, dpi, null_mut());
                draw_to(
                    dc,
                    &state,
                    hwnd_width(hwnd) * 96 / dpi,
                    hwnd_height(hwnd) * 96 / dpi,
                );
                RestoreDC(dc, saved);
            }
            WM_ERASEBKGND => return 1,
            WM_TIMER => {
                if page_visible(hwnd) || state.actions.busy() {
                    state.tick(hwnd);
                }
            }
            WM_COMMAND => {
                let id = (wp & 0xffff) as i32;
                let code = ((wp >> 16) & 0xffff) as u16;
                if id == SEARCH_ID
                    && code == EN_CHANGE
                    && matches!(state.tab, Tab::Archive | Tab::Search)
                {
                    state.refresh_query(hwnd);
                } else if id == actions::FIND_EDIT && code == EN_CHANGE && state.tab == Tab::Archive
                {
                    state.refresh_find(hwnd);
                } else if let Err(e) = state.action(hwnd, id, code) {
                    state.error(hwnd, e);
                }
            }
            WM_LBUTTONDOWN => {
                let x = logical(state.dpi, (lp as u16) as i16 as i32);
                let y = logical(state.dpi, ((lp >> 16) as u16) as i16 as i32);
                on_click(hwnd, &mut state, x, y);
            }
            WM_VSCROLL
                if state.tab == Tab::Search
                    && lp as HWND == GetDlgItem(hwnd, actions::SEARCH_SCROLL) =>
            {
                state.scroll_search(hwnd, wp & 0xffff, (wp >> 16) & 0xffff);
            }
            WM_DPICHANGED | WM_DPICHANGED_AFTERPARENT => {
                state.dpi = GetDpiForWindow(hwnd).max(96) as i32;
                if state.parent.is_null() && msg == WM_DPICHANGED && lp != 0 {
                    let r = &*(lp as *const RECT);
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
                let old = state.search_font;
                state.search_font = make_font(state.dpi, 13, 400);
                for id in actions::control_ids() {
                    let child = GetDlgItem(hwnd, id);
                    SendMessageW(child, WM_SETFONT, state.search_font as _, 1);
                    if actions::text_list(id) {
                        controls::fit_list_rows(child);
                    }
                }
                actions::fit_topic_extents(hwnd);
                DeleteObject(old as _);
                state.resize_search(hwnd);
                state.layout_actions(hwnd);
                InvalidateRect(hwnd, null(), 0);
            }
            SEARCH_LIST_KEY if state.tab == Tab::Search => match wp {
                0x0d => state.activate_search_result(hwnd),
                0x26 | 0x28 => state.move_row(hwnd, wp == 0x28),
                _ => {}
            },
            RECORDING_FIND_KEY if state.tab == Tab::Archive => {
                if wp == 0x0d {
                    state.step_find(hwnd, lp == 0);
                } else if let Err(e) = state.open_find(hwnd) {
                    state.error(hwnd, e);
                }
            }
            WM_KEYDOWN => match wp {
                0x1b => match state.leave_search_transient(hwnd) {
                    Ok(false) if state.parent.is_null() => {
                        PostMessageW(hwnd, WM_CLOSE, 0, 0);
                    }
                    Ok(_) => {}
                    Err(e) => state.error(hwnd, e),
                },
                0x70 if !state.parent.is_null() => {
                    PostMessageW(state.parent, OPEN_LOCAL_TRANSCRIPTION, 0, 0);
                }
                0x71..=0x74 => state.set_tab(hwnd, Tab::all()[wp - 0x71]),
                0x09 => {
                    let next = state.tab.next();
                    state.set_tab(hwnd, next);
                }
                0x26 | 0x28 if state.tab == Tab::Archive => {
                    state.move_row(hwnd, wp == 0x28);
                }
                0x0d if state.tab == Tab::Archive => {
                    if let Err(e) = state.action(hwnd, actions::TRANSCRIPT, 0) {
                        state.error(hwnd, e);
                    }
                }
                _ => return DefWindowProcW(hwnd, msg, wp, lp),
            },
            WM_CLOSE if state.actions.exporting() => {
                state.error(
                    hwnd,
                    "Wait for the local export to finish before closing.".into(),
                );
            }
            _ => {
                drop(state);
                return DefWindowProcW(hwnd, msg, wp, lp);
            }
        }
        0
    }
}

pub fn ready_to_close(hwnd: HWND) -> bool {
    let Some(cell) = (unsafe { state_ref(hwnd) }) else {
        return true;
    };
    let Ok(state) = cell.try_borrow() else {
        return false;
    };
    if state.actions.exporting() {
        state.error(
            hwnd,
            "Wait for the local export to finish before closing.".into(),
        );
        return false;
    }
    true
}

pub fn open_window(parent: HWND) -> Result<HWND, String> {
    unsafe {
        let current = ACTIVE.get();
        if !current.is_null() && IsWindow(current) != 0 {
            return Ok(current);
        }
        let instance: HINSTANCE = GetModuleHandleW(null());
        let class = wide(CLASS);
        let mut wc: WNDCLASSW = zeroed();
        wc.style = CS_HREDRAW | CS_VREDRAW;
        wc.lpfnWndProc = Some(window_proc);
        wc.hInstance = instance;
        wc.hCursor = LoadCursorW(null_mut(), IDC_ARROW);
        wc.hbrBackground = null_mut();
        wc.lpszClassName = class.as_ptr();
        RegisterClassW(&wc);
        // Only the standalone render tool needs its own frame.
        let (style, x, y, width, height) = if parent.is_null() {
            let (w, h) = initial_size();
            (WS_OVERLAPPEDWINDOW, CW_USEDEFAULT, CW_USEDEFAULT, w, h)
        } else {
            (WS_CHILD, 0, 0, hwnd_width(parent), hwnd_height(parent))
        };
        // Embedded, the host's dialog navigation tabs through these controls and back out.
        let extended = if parent.is_null() {
            0
        } else {
            WS_EX_CONTROLPARENT
        };
        let hwnd = CreateWindowExW(
            extended,
            class.as_ptr(),
            wide("Library").as_ptr(),
            style | WS_CLIPCHILDREN,
            x,
            y,
            width,
            height,
            parent,
            null_mut(),
            instance,
            null(),
        );
        if hwnd.is_null() {
            return Err(format!(
                "Cannot open the library: {}",
                std::io::Error::last_os_error()
            ));
        }
        let state = match State::new(parent, hwnd) {
            Ok(state) => state,
            Err(error) => {
                DestroyWindow(hwnd);
                return Err(error);
            }
        };
        let mut state = state;
        if let Err(e) = state
            .create_actions(hwnd)
            .and_then(|_| state.populate(hwnd))
        {
            DestroyWindow(hwnd);
            return Err(e);
        }
        let ptr = Rc::into_raw(Rc::new(RefCell::new(state)));
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, ptr as isize);
        ACTIVE.set(hwnd);
        SetTimer(hwnd, 1, 300, None);
        if parent.is_null() {
            ShowWindow(hwnd, SW_SHOW);
            UpdateWindow(hwnd);
        }
        Ok(hwnd)
    }
}

pub fn initial_size() -> (i32, i32) {
    let dpi = unsafe { GetDpiForSystem() }.max(96) as i32;
    let mut area: RECT = unsafe { zeroed() };
    let has_area =
        unsafe { SystemParametersInfoW(SPI_GETWORKAREA, 0, &mut area as *mut _ as _, 0) } != 0;
    let axis = |key, default, available| {
        std::env::var(key)
            .ok()
            .and_then(|n| n.parse::<i32>().ok())
            .unwrap_or_else(|| {
                let size = scaled(dpi, default);
                if has_area { size.min(available) } else { size }
            })
    };
    (
        axis("AUDIO_CAPTURE_UI_WIDTH", 1180, area.right - area.left),
        axis("AUDIO_CAPTURE_UI_HEIGHT", 820, area.bottom - area.top),
    )
}

/// Switch the visible view: one of [`VIEWS`]. Used by the shell and the preview binary.
pub fn set_view(hwnd: HWND, view: &str) {
    unsafe {
        if let Some(rc) = state_ref(hwnd)
            && let Ok(mut state) = rc.try_borrow_mut()
        {
            state.set_tab(
                hwnd,
                match view {
                    "search" => Tab::Search,
                    "people" => Tab::People,
                    "notes" | "topics" => Tab::Notes,
                    _ => Tab::Archive,
                },
            );
        }
    }
}

/// Refresh the visible library page without interrupting an in-progress command or edit.
pub fn refresh(hwnd: HWND) {
    if !hwnd.is_null()
        && page_visible(hwnd)
        && let Some(rc) = unsafe { state_ref(hwnd) }
        && let Ok(mut state) = rc.try_borrow_mut()
        && let Err(error) = state.refresh_visible(hwnd)
    {
        state.error(hwnd, error);
    }
}

/// Show what catch-up brought in on every library page; empty hides the line.
pub fn show_catch_up(hwnd: HWND, text: &str) {
    if !hwnd.is_null()
        && let Some(rc) = unsafe { state_ref(hwnd) }
        && let Ok(mut state) = rc.try_borrow_mut()
        && state.catch_up != text
    {
        text.clone_into(&mut state.catch_up);
        unsafe { InvalidateRect(hwnd, null(), 0) };
    }
}

/// Index into [`VIEWS`] of the visible view.
pub fn current_view(hwnd: HWND) -> Option<usize> {
    let cell = unsafe { state_ref(hwnd) }?;
    cell.try_borrow().ok().map(|state| state.tab.index())
}

pub fn set_query(hwnd: HWND, query: &str) {
    unsafe {
        SetWindowTextW(GetDlgItem(hwnd, SEARCH_ID), wide(query).as_ptr());
    }
}

fn write_struct<T>(file: &mut File, value: &T) -> std::io::Result<()> {
    let bytes =
        unsafe { std::slice::from_raw_parts(value as *const T as *const u8, size_of::<T>()) };
    file.write_all(bytes)
}

/// Render the archive window's client area into a 32-bit BMP.
pub fn capture(hwnd: HWND, path: &Path) -> Result<(), String> {
    unsafe {
        let cell = state_ref(hwnd).ok_or("The library is not ready.")?;
        let mut client: RECT = zeroed();
        GetClientRect(hwnd, &mut client);
        let width = client.right.max(1);
        let height = client.bottom.max(1);
        let screen = GetDC(hwnd);
        let memory = CreateCompatibleDC(screen);
        let mut info: BITMAPINFO = zeroed();
        info.bmiHeader.biSize = size_of::<BITMAPINFOHEADER>() as u32;
        info.bmiHeader.biWidth = width;
        info.bmiHeader.biHeight = -height;
        info.bmiHeader.biPlanes = 1;
        info.bmiHeader.biBitCount = 32;
        info.bmiHeader.biCompression = BI_RGB;
        let mut bits: *mut std::ffi::c_void = null_mut();
        let bitmap = CreateDIBSection(memory, &info, DIB_RGB_COLORS, &mut bits, null_mut(), 0);
        if bitmap.is_null() || bits.is_null() {
            DeleteDC(memory);
            ReleaseDC(hwnd, screen);
            return Err("Cannot allocate the library preview bitmap.".into());
        }
        let old = SelectObject(memory, bitmap as _);
        let dpi = GetDpiForWindow(hwnd).max(96) as i32;
        SetMapMode(memory, MM_ANISOTROPIC);
        SetWindowExtEx(memory, 96, 96, null_mut());
        SetViewportExtEx(memory, dpi, dpi, null_mut());
        draw_to(memory, &cell.borrow(), width * 96 / dpi, height * 96 / dpi);
        SetMapMode(memory, windows_sys::Win32::Graphics::Gdi::MM_TEXT);
        for id in actions::control_ids() {
            let child = GetDlgItem(hwnd, id);
            if GetWindowLongPtrW(child, GWL_STYLE) as u32 & WS_VISIBLE == 0 {
                continue;
            }
            let mut rc: RECT = zeroed();
            GetWindowRect(child, &mut rc);
            windows_sys::Win32::Graphics::Gdi::MapWindowPoints(
                null_mut(),
                hwnd,
                &mut rc as *mut _ as _,
                2,
            );
            let saved = windows_sys::Win32::Graphics::Gdi::SaveDC(memory);
            windows_sys::Win32::Graphics::Gdi::SetViewportOrgEx(
                memory,
                rc.left,
                rc.top,
                null_mut(),
            );
            SendMessageW(
                child,
                WM_PRINT,
                memory as usize,
                (PRF_CLIENT | PRF_NONCLIENT | PRF_ERASEBKGND | PRF_CHILDREN) as _,
            );
            windows_sys::Win32::Graphics::Gdi::RestoreDC(memory, saved);
        }
        let header_size = (size_of::<BITMAPFILEHEADER>() + size_of::<BITMAPINFOHEADER>()) as u32;
        let pixel_bytes = width as usize * height as usize * 4;
        let file_header = BITMAPFILEHEADER {
            bfType: 0x4D42,
            bfSize: header_size + pixel_bytes as u32,
            bfReserved1: 0,
            bfReserved2: 0,
            bfOffBits: header_size,
        };
        let mut file = File::create(path).map_err(|error| error.to_string())?;
        write_struct(&mut file, &file_header).map_err(|error| error.to_string())?;
        write_struct(&mut file, &info.bmiHeader).map_err(|error| error.to_string())?;
        let pixels = std::slice::from_raw_parts(bits as *const u8, pixel_bytes);
        file.write_all(pixels).map_err(|error| error.to_string())?;
        SelectObject(memory, old);
        DeleteObject(bitmap as _);
        DeleteDC(memory);
        ReleaseDC(hwnd, screen);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{
        ARCHIVE_LIST_TOP, LIST_FOOT, ROW, RecordingsLayout, SIDEBAR, Tab, logical, scaled,
    };

    #[test]
    fn tab_cycles_through_all_views() {
        let mut tab = Tab::Archive;
        for expected in [Tab::Search, Tab::People, Tab::Notes, Tab::Archive] {
            tab = tab.next();
            assert_eq!(tab, expected);
        }
    }

    #[test]
    fn archive_native_list_bounds_match_the_drawn_archive_rows() {
        for dpi in [96, 120, 144, 192] {
            let physical_width = scaled(dpi, 1180);
            let physical_height = scaled(dpi, 820);
            let width = logical(dpi, physical_width);
            let height = logical(dpi, physical_height);
            let wide = RecordingsLayout::new(width, height, false);
            assert_eq!(wide.list.x, SIDEBAR + 24, "dpi {dpi}: list x");
            assert_eq!(wide.list.y, ARCHIVE_LIST_TOP, "dpi {dpi}: list top");
            assert!(wide.list.x + wide.list.w < wide.detail.x);
            assert_eq!(wide.list.h, 820 - LIST_FOOT - ARCHIVE_LIST_TOP);
            assert_eq!(wide.page_size(), (wide.list.h / ROW) as usize);
            let narrow = RecordingsLayout::new(500, 580, false);
            assert!(narrow.detail.y > narrow.list.y + narrow.list.h);
            assert!(narrow.pick_y + 28 <= narrow.buttons_y);
            let reading = RecordingsLayout::new(500, 580, true);
            assert_eq!(reading.list.h, 0);
            assert!(reading.detail.h > narrow.detail.h);
        }
    }
}
