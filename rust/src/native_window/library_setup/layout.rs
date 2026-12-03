//! Native Settings controls. The body scrolls; Apply and Discard stay in reach.
use super::*;
use audio_capture::archive_window::{controls, palette as color};
use windows_sys::Win32::Foundation::{COLORREF, POINT};
use windows_sys::Win32::Graphics::Gdi::{
    BeginPaint, DC_BRUSH, DC_PEN, DT_CALCRECT, DT_EDITCONTROL, DT_LEFT, DT_NOPREFIX, DT_WORDBREAK,
    DeleteObject, DrawTextW, Ellipse, EndPaint, FillRect, FrameRect, GetDC, GetStockObject,
    GetTextMetricsW, GetWindowDC, HBRUSH, HDC, HFONT, InvalidateRect, PAINTSTRUCT, Polyline,
    ReleaseDC, RestoreDC, SaveDC, SelectObject, SetBkColor, SetBkMode, SetDCBrushColor,
    SetDCPenColor, SetTextColor, TEXTMETRICW, TRANSPARENT,
};
use windows_sys::Win32::UI::Controls::{
    DRAWITEMSTRUCT, EM_GETLINECOUNT, EM_LIMITTEXT, ODT_BUTTON, STATE_SYSTEM_INVISIBLE,
    STATE_SYSTEM_PRESSED, STATE_SYSTEM_UNAVAILABLE, SetScrollInfo,
};
use windows_sys::Win32::UI::Shell::{DefSubclassProc, SetWindowSubclass};

pub(super) const BODY_CLASS: &str = "AudioCaptureLibraryForm";
const BODY: i32 = 299;
const ENDPOINT_LABEL: i32 = 350;
const MODEL_LABEL: i32 = 351;
const KEY_LABEL: i32 = 352;
const LIBRARY_HEADING: i32 = 340;
const FOLDERS_HEADING: i32 = 346;
const MODELS_HEADING: i32 = 343;
const SESSIONS_HEADING: i32 = 349;
const WRAPPED_TEXT: u32 = 0x0080 | 0x2000; // SS_NOPREFIX | SS_EDITCONTROL
const SAVE_NOTE: &str = "Choose Apply to save your changes.";

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Heading,
    Note,
    Label,
    Field,
    ReadPath,
    Details,
    Button,
    Check,
    FirstRadio,
    LastRadio,
}
use Kind::*;

const ROWS: &[(i32, Kind, &str)] = &[
    (LIBRARY_HEADING, Heading, "Library & models"),
    (341, Label, "Library in use now"),
    (ACTIVE, ReadPath, ""),
    (342, Label, "Library selected for the next start"),
    (CONFIGURED, ReadPath, ""),
    (EXISTING, Button, "Choose existing library…"),
    (CREATE, Button, "Create new library…"),
    (ARCHIVE_NOTE, Note, ""),
    (FOLDERS_HEADING, Heading, "Folders"),
    (347, Label, "Recordings folder"),
    (RECORDING, Field, ""),
    (BROWSE_RECORDING, Button, "Choose recordings folder…"),
    (348, Label, "Transcript folder"),
    (TRANSCRIPT, Field, ""),
    (BROWSE_TRANSCRIPT, Button, "Choose transcripts folder…"),
    (DEFAULT_TRANSCRIPT, Button, "Use default transcript folder"),
    (FOLDER_NOTE, Note, ""),
    (MODELS_HEADING, Heading, "Speech and voice models"),
    (
        344,
        Note,
        "Speech transcription and voice recognition run on this computer. Setting up models does not record, save anyone’s voice or upload audio.",
    ),
    (WHISPER, Note, ""),
    (CUE, Note, ""),
    (TIMBRE, Note, ""),
    (FOCUS, Note, ""),
    (MODEL_NOTICE, Note, ""),
    (356, Label, "Model folders and files"),
    (MODEL_DIR, Details, ""),
    (INSTALL, Button, ""),
    (IMPORT_MODELS, Button, "Use a folder…"),
    (RECHECK, Button, "Check again"),
    (
        345,
        Note,
        "Already have the files? Import their folder to set up without downloading. Downloads, when needed, come from Audio Capture on GitHub and Alkove on Hugging Face.",
    ),
    (SESSIONS_HEADING, Heading, "New sessions"),
    (SUMMARY, Note, ""),
    (PEOPLE, Check, "Recognize voices with People"),
    (
        353,
        Note,
        "You must approve the audio sources and where to save each session. With People on, short voice examples and voice fingerprints stay in this library until you remove them. With People off, text-only sessions keep no voice examples.",
    ),
    (354, Label, "Where to transcribe audio"),
    (LOCAL, FirstRadio, "On this computer"),
    (SERVER, LastRadio, "On my server"),
    (
        355,
        Note,
        "Transcribing on this computer never switches to a server. If you approve a server session, the selected audio is sent to your server. Editing the connection does not select the server.",
    ),
    (SERVER_TOGGLE, Button, "Show server settings"),
    (
        ENDPOINT_LABEL,
        Label,
        "Server address (OpenAI-compatible, for example https://host.example/v1)",
    ),
    (ENDPOINT, Field, ""),
    (MODEL_LABEL, Label, "Server model name"),
    (SERVER_MODEL, Field, ""),
    (
        KEY_LABEL,
        Label,
        "Environment variable holding your API key (optional; enter its name, never the key)",
    ),
    (KEY_ENV, Field, ""),
    (IMPORT_CONFIG, Button, "Import server settings…"),
    (SERVER_NOTE, Note, ""),
    (LOCATIONS, Button, "Show settings locations"),
    (SOURCES, Details, ""),
];

fn is_server_detail(id: i32) -> bool {
    matches!(
        id,
        ENDPOINT_LABEL
            | ENDPOINT
            | MODEL_LABEL
            | SERVER_MODEL
            | KEY_LABEL
            | KEY_ENV
            | IMPORT_CONFIG
            | SERVER_NOTE
    )
}

struct Row {
    id: i32,
    kind: Kind,
    hwnd: HWND,
    caption: Vec<u16>,
    rect: RECT,
    shown: bool,
}

pub(super) struct Form {
    pub hwnd: HWND,
    pub owner: HWND,
    body: HWND,
    rows: Vec<Row>,
    footer: Vec<u16>,
    font: HFONT,
    heading: HFONT,
    dpi: u32,
    scroll: i32,
    extent: i32,
    viewport: i32,
    wheel_remainder: i32,
    pub server_open: bool,
    pub locations_open: bool,
}

/// Drawing must also work while positioning or updating controls re-enters the window.
/// It uses only the native control IDs; it never borrows the active form.
pub(super) unsafe fn paint(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> Option<LRESULT> {
    unsafe {
        if msg == WM_DRAWITEM && lp != 0 {
            let item = &*(lp as *const DRAWITEMSTRUCT);
            if item.CtlType == ODT_BUTTON {
                controls::draw_button(
                    item,
                    if matches!(item.CtlID as i32, IDOK | INSTALL) {
                        controls::Look::Primary
                    } else {
                        controls::Look::Plain
                    },
                );
                return Some(1);
            }
        }
        if !matches!(
            msg,
            WM_ERASEBKGND | WM_PRINTCLIENT | WM_CTLCOLORSTATIC | WM_CTLCOLORBTN | WM_CTLCOLOREDIT
        ) || controls::high_contrast()
        {
            return None;
        }
        let dc = wp as HDC;
        let surface = if GetDlgCtrlID(hwnd) == BODY {
            color::panel()
        } else {
            color::bg()
        };
        let brush = GetStockObject(DC_BRUSH) as HBRUSH;
        if matches!(msg, WM_ERASEBKGND | WM_PRINTCLIENT) {
            let mut rect: RECT = zeroed();
            GetClientRect(hwnd, &mut rect);
            SetDCBrushColor(dc, surface);
            FillRect(dc, &rect, brush);
            return Some(1);
        }
        let (background, ink) = match GetDlgCtrlID(lp as HWND) {
            LIBRARY_HEADING | FOLDERS_HEADING | MODELS_HEADING | SESSIONS_HEADING => {
                (surface, color::teal_bright())
            }
            ACTIVE | CONFIGURED | RECORDING | TRANSCRIPT | ENDPOINT | SERVER_MODEL | KEY_ENV
            | MODEL_DIR | SOURCES => (color::raised(), color::paper()),
            PEOPLE | LOCAL | SERVER | WHISPER | CUE | TIMBRE | FOCUS | MODEL_NOTICE => {
                (surface, color::paper())
            }
            _ => (surface, color::mist()),
        };
        SetTextColor(dc, ink);
        SetBkColor(dc, background);
        SetDCBrushColor(dc, background);
        Some(brush as LRESULT)
    }
}

unsafe fn brush(dc: HDC, ink: COLORREF) -> HBRUSH {
    unsafe {
        SetDCBrushColor(dc, ink);
        GetStockObject(DC_BRUSH) as HBRUSH
    }
}

/// Dress the *actual* non-client scrollbar. USER32 still owns its hit tests,
/// capture, arrows, thumb tracking, wheel behaviour and accessible scroll state.
/// The same window-relative geometry is used for WM_PRINT and the window DC.
unsafe fn paint_frame(hwnd: HWND, dc: HDC, edit: bool) {
    unsafe {
        let mut bounds: RECT = zeroed();
        if dc.is_null() || GetWindowRect(hwnd, &mut bounds) == 0 {
            return;
        }
        let saved = SaveDC(dc);
        if edit {
            let edge = RECT {
                left: 0,
                top: 0,
                right: bounds.right - bounds.left,
                bottom: bounds.bottom - bounds.top,
            };
            let ink = if GetFocus() == hwnd {
                color::teal()
            } else {
                color::line()
            };
            FrameRect(dc, &edge, brush(dc, ink));
        }
        let mut bar: SCROLLBARINFO = zeroed();
        bar.cbSize = size_of::<SCROLLBARINFO>() as u32;
        if GetWindowLongPtrW(hwnd, GWL_STYLE) as u32 & WS_VSCROLL != 0
            && GetScrollBarInfo(hwnd, OBJID_VSCROLL, &mut bar) != 0
            && bar.rgstate[0] & STATE_SYSTEM_INVISIBLE == 0
        {
            let track = RECT {
                left: bar.rcScrollBar.left - bounds.left,
                right: bar.rcScrollBar.right - bounds.left,
                top: bar.rcScrollBar.top - bounds.top,
                bottom: bar.rcScrollBar.bottom - bounds.top,
            };
            FillRect(dc, &track, brush(dc, color::bg()));
            let ink = |part: usize| {
                let state = bar.rgstate[0] | bar.rgstate[part];
                if state & STATE_SYSTEM_UNAVAILABLE != 0 {
                    color::line()
                } else if state & STATE_SYSTEM_PRESSED != 0 {
                    color::teal_bright()
                } else if state & STATE_SYSTEM_HOTTRACKED != 0 {
                    color::paper()
                } else {
                    color::dim()
                }
            };
            let width = (track.right - track.left).max(1);
            let arrow = bar.dxyLineButton.min((track.bottom - track.top) / 2);
            if arrow > 0 {
                SelectObject(dc, GetStockObject(DC_PEN));
                let x = track.left + width / 2;
                let size = (width.min(arrow) / 4).max(1);
                for (part, y, dir) in [
                    (1, track.top + arrow / 2, -1),
                    (5, track.bottom - arrow / 2, 1),
                ] {
                    if bar.rgstate[part] & STATE_SYSTEM_INVISIBLE == 0 {
                        SetDCPenColor(dc, ink(part));
                        let points = [
                            POINT {
                                x: x - size,
                                y: y - dir * size / 2,
                            },
                            POINT {
                                x,
                                y: y + dir * size / 2,
                            },
                            POINT {
                                x: x + size,
                                y: y - dir * size / 2,
                            },
                        ];
                        Polyline(dc, points.as_ptr(), points.len() as i32);
                    }
                }
            }
            if bar.xyThumbBottom > bar.xyThumbTop && bar.rgstate[3] & STATE_SYSTEM_INVISIBLE == 0 {
                let thumb = RECT {
                    left: track.left + width / 4,
                    right: track.right - width / 4,
                    top: track.top + bar.xyThumbTop,
                    bottom: track.top + bar.xyThumbBottom,
                };
                FillRect(dc, &thumb, brush(dc, ink(3)));
            }
        }
        RestoreDC(dc, saved);
    }
}

unsafe fn refresh_frame(hwnd: HWND, edit: bool) {
    unsafe {
        if IsWindowVisible(hwnd) != 0 {
            let dc = GetWindowDC(hwnd);
            if !dc.is_null() {
                paint_frame(hwnd, dc, edit);
                ReleaseDC(hwnd, dc);
            }
        }
    }
}

unsafe extern "system" fn frame_proc(
    hwnd: HWND,
    msg: u32,
    wp: WPARAM,
    lp: LPARAM,
    _: usize,
    edit: usize,
) -> LRESULT {
    unsafe {
        // Never replace the native input or tracking procedure. It may repaint
        // the non-client area itself while handling a scroll, focus or hover.
        let result = DefSubclassProc(hwnd, msg, wp, lp);
        match msg {
            WM_PRINT if lp & PRF_NONCLIENT as isize != 0 && !controls::high_contrast() => {
                paint_frame(hwnd, wp as HDC, edit != 0);
            }
            WM_NCPAINT | WM_PAINT | WM_NCMOUSEMOVE | WM_NCMOUSELEAVE | WM_NCLBUTTONDOWN
            | WM_NCLBUTTONUP | WM_CAPTURECHANGED | WM_VSCROLL | WM_MOUSEWHEEL | WM_SETFOCUS
            | WM_KILLFOCUS | WM_THEMECHANGED
                if !controls::high_contrast() =>
            {
                refresh_frame(hwnd, edit != 0);
            }
            _ => {}
        }
        result
    }
}

/// Keep BS_AUTORADIOBUTTON's native group, checked state, focus and activation;
/// only its pixels differ outside Windows high contrast.
unsafe fn paint_radio(hwnd: HWND, dc: HDC) {
    unsafe {
        let saved = SaveDC(dc);
        let mut r: RECT = zeroed();
        GetClientRect(hwnd, &mut r);
        FillRect(dc, &r, brush(dc, color::panel()));
        let checked = SendMessageW(hwnd, BM_GETCHECK, 0, 0) == 1;
        let pressed = SendMessageW(hwnd, BM_GETSTATE, 0, 0) & 4 != 0;
        let enabled = IsWindowEnabled(hwnd) != 0;
        let ink = if enabled {
            color::paper()
        } else {
            color::dim()
        };
        let edge = if checked && enabled {
            color::teal_bright()
        } else {
            color::dim()
        };
        let dpi = GetDpiForWindow(hwnd).max(96) as i32;
        let unit = |v| (v * dpi + 48) / 96;
        let side = unit(16);
        let top = (r.bottom - side) / 2;
        SelectObject(dc, GetStockObject(DC_PEN));
        SelectObject(dc, GetStockObject(DC_BRUSH));
        SetDCPenColor(dc, edge);
        SetDCBrushColor(
            dc,
            if pressed {
                color::line()
            } else {
                color::raised()
            },
        );
        Ellipse(dc, 0, top, side, top + side);
        if checked {
            let pad = unit(4);
            SetDCBrushColor(dc, edge);
            Ellipse(dc, pad, top + pad, side - pad, top + side - pad);
        }
        let font = SendMessageW(hwnd, WM_GETFONT, 0, 0);
        if font != 0 {
            SelectObject(dc, font as _);
        }
        let mut caption = [0u16; 64];
        let n = GetWindowTextW(hwnd, caption.as_mut_ptr(), caption.len() as i32);
        let mut label = RECT {
            left: side + unit(8),
            ..r
        };
        let mut measured = label;
        let flags = DT_LEFT | DT_WORDBREAK | DT_NOPREFIX;
        DrawTextW(dc, caption.as_ptr(), n, &mut measured, flags | DT_CALCRECT);
        label.top = ((r.bottom - measured.bottom) / 2).max(0);
        SetTextColor(dc, ink);
        SetBkMode(dc, TRANSPARENT as i32);
        DrawTextW(dc, caption.as_ptr(), n, &mut label, flags);
        if GetFocus() == hwnd {
            let focus = RECT {
                left: label.left - unit(2),
                top: (label.top - 1).max(0),
                right: (measured.right + unit(2)).min(r.right),
                bottom: (label.top + measured.bottom + 1).min(r.bottom),
            };
            FrameRect(dc, &focus, brush(dc, ink));
        }
        RestoreDC(dc, saved);
    }
}

unsafe extern "system" fn radio_proc(
    hwnd: HWND,
    msg: u32,
    wp: WPARAM,
    lp: LPARAM,
    _: usize,
    _: usize,
) -> LRESULT {
    unsafe {
        match msg {
            WM_PAINT | WM_PRINTCLIENT | WM_ERASEBKGND if !controls::high_contrast() => {
                if msg == WM_PAINT {
                    let mut ps: PAINTSTRUCT = zeroed();
                    let dc = BeginPaint(hwnd, &mut ps);
                    paint_radio(hwnd, dc);
                    EndPaint(hwnd, &ps);
                } else if msg == WM_PRINTCLIENT {
                    paint_radio(hwnd, wp as HDC);
                }
                return 1;
            }
            BM_SETCHECK | BM_SETSTATE | BM_SETSTYLE | WM_SETFOCUS | WM_KILLFOCUS | WM_ENABLE
            | WM_SETTEXT | WM_UPDATEUISTATE
                if !controls::high_contrast() =>
            {
                let shown = GetWindowLongPtrW(hwnd, GWL_STYLE) as u32 & WS_VISIBLE != 0;
                if shown {
                    DefSubclassProc(hwnd, WM_SETREDRAW, 0, 0);
                }
                let result = DefSubclassProc(hwnd, msg, wp, lp);
                if shown {
                    DefSubclassProc(hwnd, WM_SETREDRAW, 1, 0);
                    InvalidateRect(hwnd, null(), 0);
                }
                return result;
            }
            _ => {}
        }
        DefSubclassProc(hwnd, msg, wp, lp)
    }
}

pub(super) unsafe extern "system" fn body_proc(
    hwnd: HWND,
    msg: u32,
    wp: WPARAM,
    lp: LPARAM,
) -> LRESULT {
    if let Some(result) = unsafe { paint(hwnd, msg, wp, lp) } {
        return result;
    }
    match msg {
        WM_COMMAND | WM_MOUSEWHEEL | WM_VSCROLL => unsafe {
            SendMessageW(GetParent(hwnd), msg, wp, lp)
        },
        _ => unsafe { DefWindowProcW(hwnd, msg, wp, lp) },
    }
}

fn child(
    parent: HWND,
    class: &str,
    id: i32,
    caption: &str,
    styles: u32,
    ex: u32,
) -> Result<HWND, String> {
    let hwnd = unsafe {
        CreateWindowExW(
            ex,
            wide(class).as_ptr(),
            wide(caption).as_ptr(),
            WS_CHILD | WS_VISIBLE | styles,
            0,
            0,
            1,
            1,
            parent,
            id as isize as _,
            GetModuleHandleW(null()),
            null(),
        )
    };
    if hwnd.is_null() {
        Err(format!(
            "Cannot create Settings control {id}: {}",
            std::io::Error::last_os_error()
        ))
    } else {
        Ok(hwnd)
    }
}

fn place(hwnd: HWND, x: i32, y: i32, w: i32, h: i32) {
    unsafe {
        SetWindowPos(
            hwnd,
            null_mut(),
            x,
            y,
            w.max(1),
            h.max(1),
            SWP_NOZORDER | SWP_NOACTIVATE | SWP_NOCOPYBITS,
        )
    };
}

impl Form {
    pub fn create(hwnd: HWND, owner: HWND) -> Result<Self, String> {
        let body = child(
            hwnd,
            BODY_CLASS,
            BODY,
            "Settings",
            WS_VSCROLL | WS_CLIPCHILDREN,
            WS_EX_CONTROLPARENT,
        )?;
        if unsafe { SetWindowSubclass(body, Some(frame_proc), 1, 0) } == 0 {
            return Err("Could not display the Settings scroll bar.".into());
        }
        let mut rows = Vec::with_capacity(ROWS.len());
        for &(id, kind, caption) in ROWS {
            let (class, style, ex) = match kind {
                Heading | Note | Label => ("STATIC", WRAPPED_TEXT, 0),
                Field | ReadPath => (
                    "EDIT",
                    WS_TABSTOP
                        | WS_BORDER
                        | ES_AUTOHSCROLL as u32
                        | if kind == ReadPath {
                            ES_READONLY as u32
                        } else {
                            0
                        },
                    0,
                ),
                Details => (
                    "EDIT",
                    WS_TABSTOP | WS_BORDER | WS_VSCROLL | ES_MULTILINE as u32 | ES_READONLY as u32,
                    0,
                ),
                Check => (
                    "BUTTON",
                    WS_TABSTOP | BS_NOTIFY as u32 | BS_AUTOCHECKBOX as u32 | BS_MULTILINE as u32,
                    0,
                ),
                FirstRadio | LastRadio => (
                    "BUTTON",
                    BS_AUTORADIOBUTTON as u32
                        | BS_NOTIFY as u32
                        | BS_MULTILINE as u32
                        | if kind == FirstRadio {
                            WS_GROUP | WS_TABSTOP
                        } else {
                            0
                        },
                    0,
                ),
                Button => (
                    "BUTTON",
                    WS_TABSTOP
                        | BS_NOTIFY as u32
                        | BS_OWNERDRAW as u32
                        | if id == SERVER_TOGGLE { WS_GROUP } else { 0 },
                    0,
                ),
            };
            let control = child(body, class, id, caption, style, ex)?;
            if kind == Check && !controls::dark_checkbox(control) {
                return Err("Cannot display the voice recognition option.".into());
            }
            if matches!(kind, FirstRadio | LastRadio)
                && unsafe { SetWindowSubclass(control, Some(radio_proc), 1, 0) } == 0
            {
                return Err("Could not display the transcription choices.".into());
            }
            if matches!(kind, Field | ReadPath | Details)
                && unsafe { SetWindowSubclass(control, Some(frame_proc), 1, 1) } == 0
            {
                return Err("Could not display a Settings field.".into());
            }
            if kind == Details && !audio_capture::native_text::release_tab(control) {
                return Err("Cannot enable keyboard navigation past settings details.".into());
            }
            if kind == Field {
                let limit = match id {
                    ENDPOINT => MAX_ENDPOINT_UNITS,
                    SERVER_MODEL | KEY_ENV => MAX_FIELD_UNITS,
                    _ => MAX_PATH_UNITS,
                };
                unsafe { SendMessageW(control, EM_LIMITTEXT, limit, 0) };
            }
            rows.push(Row {
                id,
                kind,
                hwnd: control,
                caption: wide(caption),
                rect: unsafe { zeroed() },
                shown: true,
            });
        }
        child(hwnd, "STATIC", FOOTER, SAVE_NOTE, WRAPPED_TEXT, 0)?;
        child(
            hwnd,
            "BUTTON",
            IDOK,
            "&Apply",
            WS_TABSTOP | BS_NOTIFY as u32 | BS_OWNERDRAW as u32,
            0,
        )?;
        child(
            hwnd,
            "BUTTON",
            IDCANCEL,
            "&Discard changes",
            WS_TABSTOP | BS_NOTIFY as u32 | BS_OWNERDRAW as u32,
            0,
        )?;
        Ok(Self {
            hwnd,
            owner,
            body,
            rows,
            footer: wide(SAVE_NOTE),
            font: null_mut(),
            heading: null_mut(),
            dpi: 0,
            scroll: 0,
            extent: 0,
            viewport: 0,
            wheel_remainder: 0,
            server_open: false,
            locations_open: false,
        })
    }

    pub fn dialog_owner(&self) -> HWND {
        if self.owner.is_null() {
            self.hwnd
        } else {
            self.owner
        }
    }

    pub fn control(&self, id: i32) -> HWND {
        unsafe {
            GetDlgItem(
                if matches!(id, IDOK | IDCANCEL | FOOTER) {
                    self.hwnd
                } else {
                    self.body
                },
                id,
            )
        }
    }

    pub fn caption(&mut self, id: i32, caption: &str) {
        let value = wide(caption);
        if let Some(row) = self.rows.iter_mut().find(|row| row.id == id) {
            if row.kind == Field || row.caption != value {
                unsafe { SetWindowTextW(row.hwnd, value.as_ptr()) };
                row.caption = value;
            }
        } else if id == FOOTER && self.footer != value {
            unsafe { SetWindowTextW(self.control(id), value.as_ptr()) };
            self.footer = value;
        }
    }

    pub fn set_path(&self, id: i32, path: &Path) {
        use std::os::windows::ffi::OsStrExt;
        let units: Vec<_> = path.as_os_str().encode_wide().chain([0]).collect();
        unsafe { SetWindowTextW(self.control(id), units.as_ptr()) };
    }

    pub fn units(&self, id: i32) -> Vec<u16> {
        let hwnd = self.control(id);
        unsafe {
            let mut units = vec![0; GetWindowTextLengthW(hwnd).max(0) as usize + 1];
            let count = GetWindowTextW(hwnd, units.as_mut_ptr(), units.len() as i32);
            units.truncate(count.max(0) as usize);
            units
        }
    }

    pub fn path(&self, id: i32) -> PathBuf {
        use std::os::windows::ffi::OsStringExt;
        PathBuf::from(std::ffi::OsString::from_wide(&self.units(id)))
    }

    pub fn checked(&self, id: i32) -> bool {
        unsafe { SendMessageW(self.control(id), BM_GETCHECK, 0, 0) == 1 }
    }
    pub fn check(&self, id: i32, yes: bool) {
        unsafe { SendMessageW(self.control(id), BM_SETCHECK, usize::from(yes), 0) };
    }

    pub fn select_route(&self, use_server: bool) {
        for (id, selected) in [(LOCAL, !use_server), (SERVER, use_server)] {
            let hwnd = self.control(id);
            self.check(id, selected);
            unsafe {
                let style = GetWindowLongPtrW(hwnd, GWL_STYLE) as u32;
                SetWindowLongPtrW(
                    hwnd,
                    GWL_STYLE,
                    (if selected {
                        style | WS_TABSTOP
                    } else {
                        style & !WS_TABSTOP
                    }) as isize,
                );
            }
        }
    }

    pub fn announce(&self, id: i32) {
        unsafe {
            super::super::NotifyWinEvent(EVENT_OBJECT_NAMECHANGE, self.control(id), OBJID_CLIENT, 0)
        };
    }

    fn scaled(&self, units: i32) -> i32 {
        (units * self.dpi as i32 + 48) / 96
    }

    fn update_font(&mut self, dpi: u32) {
        if dpi == self.dpi {
            return;
        }
        let old_dpi = self.dpi.max(96);
        self.scroll = ((i64::from(self.scroll) * i64::from(dpi)) / i64::from(old_dpi)) as i32;
        self.dpi = dpi;
        let font = super::super::ui_font(dpi, 10, 400);
        let heading = super::super::ui_font(dpi, 13, 600);
        unsafe {
            for row in &self.rows {
                let use_font = if row.kind == Heading && !heading.is_null() {
                    heading
                } else {
                    font
                };
                SendMessageW(row.hwnd, WM_SETFONT, use_font as usize, 1);
            }
            for id in [FOOTER, IDOK, IDCANCEL] {
                SendMessageW(self.control(id), WM_SETFONT, font as usize, 1);
            }
            for old in [self.font, self.heading] {
                if !old.is_null() {
                    DeleteObject(old as _);
                }
            }
        }
        self.font = font;
        self.heading = heading;
    }

    pub fn layout(&mut self) {
        let dpi = unsafe { GetDpiForWindow(self.hwnd) }.max(96);
        self.update_font(dpi);
        let mut client: RECT = unsafe { zeroed() };
        unsafe { GetClientRect(self.hwnd, &mut client) };
        if client.right == 0 || client.bottom == 0 {
            return; // The host has not positioned its new child page yet.
        }
        let margin = self.scaled(14);
        let gap = self.scaled(8);
        let small = client.right < self.scaled(510);
        let button_h = self.scaled(32);
        let right = client.right - margin;
        let inner = (right - margin).max(1);
        let apply_w = self.scaled(84).min(((inner - gap) / 3).max(1));
        let discard_w = self.scaled(144).min((inner - gap - apply_w).max(1));
        let apply_x = right - discard_w - gap - apply_w;
        let note_w = if small {
            inner
        } else {
            (apply_x - gap - margin).max(1)
        };
        let dc = unsafe { GetDC(self.body) };
        let old = if dc.is_null() {
            null_mut()
        } else {
            unsafe { SelectObject(dc, self.font as _) }
        };
        let note_h = self
            .text_height(dc, self.font, &self.footer, note_w)
            .max(self.scaled(18));
        let footer_h = if small {
            button_h + gap + note_h
        } else {
            button_h.max(note_h)
        } + 2 * gap;
        self.viewport = (client.bottom - footer_h).max(1);
        let y = client.bottom - gap - button_h;
        place(
            self.control(IDCANCEL),
            right - discard_w,
            y,
            discard_w,
            button_h,
        );
        place(self.control(IDOK), apply_x, y, apply_w, button_h);
        let note_y = if small {
            self.viewport + gap
        } else {
            self.viewport + (footer_h - note_h) / 2
        };
        place(self.control(FOOTER), margin, note_y, note_w, note_h);
        place(self.body, 0, 0, client.right, self.viewport);
        unsafe { GetClientRect(self.body, &mut client) };
        let width = (client.right - 2 * margin).max(1);
        let two = width >= self.scaled(478);
        let mut top = margin;
        let mut i = 0;
        while i < self.rows.len() {
            let id = self.rows[i].id;
            let row = &self.rows[i];
            let optional = id == INSTALL || matches!(row.kind, Note | Details);
            let show = (!is_server_detail(id) || self.server_open)
                && (id != SOURCES || self.locations_open)
                && (!optional || row.caption.len() > 1);
            if self.rows[i].shown != show {
                unsafe { ShowWindow(self.rows[i].hwnd, if show { SW_SHOWNA } else { SW_HIDE }) };
                self.rows[i].shown = show;
            }
            if !show {
                i += 1;
                continue;
            }
            if self.rows[i].kind == Heading && i != 0 {
                top += gap;
            }
            let paired = two && matches!(id, EXISTING | IMPORT_MODELS | BROWSE_TRANSCRIPT | LOCAL);
            let columns = if paired { 2 } else { 1 };
            let cell_w = if paired { (width - gap) / 2 } else { width };
            let mut max_h = 0;
            for column in 0..columns {
                let x = margin + column as i32 * (cell_w + gap);
                let available = if paired && column == 1 {
                    width - cell_w - gap
                } else {
                    cell_w
                };
                let row = &self.rows[i + column];
                let font = if row.kind == Heading {
                    self.heading
                } else {
                    self.font
                };
                let h = self.height(dc, font, row, available);
                self.rows[i + column].rect = RECT {
                    left: x,
                    top,
                    right: x + available,
                    bottom: top + h,
                };
                max_h = max_h.max(h);
            }
            top += max_h
                + if self.rows[i].kind == Label {
                    self.scaled(3)
                } else {
                    gap
                };
            i += columns;
        }
        if !dc.is_null() {
            unsafe {
                SelectObject(dc, old);
                ReleaseDC(self.body, dc);
            }
        }
        self.extent = top + margin;
        self.place_rows(self.scroll);
    }

    fn height(&self, dc: HDC, font: HFONT, row: &Row, width: i32) -> i32 {
        match row.kind {
            Field | ReadPath => return self.scaled(28),
            Details => {
                // Measure the EDIT's actual wrapped lines, including long filenames
                // and paths with no spaces. Keep every line selectable even when the
                // list is longer than the whole viewport.
                let lines = unsafe {
                    if row.rect.right - row.rect.left != width {
                        SetWindowPos(
                            row.hwnd,
                            null_mut(),
                            0,
                            0,
                            width,
                            (row.rect.bottom - row.rect.top).max(self.scaled(44)),
                            SWP_NOMOVE | SWP_NOACTIVATE | SWP_NOZORDER | SWP_NOREDRAW,
                        );
                    }
                    SendMessageW(row.hwnd, EM_GETLINECOUNT, 0, 0).max(1) as i32
                };
                let mut metrics: TEXTMETRICW = unsafe { zeroed() };
                let line_height = if dc.is_null() {
                    self.scaled(17)
                } else {
                    unsafe { SelectObject(dc, font as _) };
                    if unsafe { GetTextMetricsW(dc, &mut metrics) } != 0 {
                        metrics.tmHeight
                    } else {
                        self.scaled(17)
                    }
                };
                let min = self.scaled(44);
                return (lines * line_height + self.scaled(12))
                    .clamp(min, (self.viewport - self.scaled(32)).max(min));
            }
            _ => {}
        }
        let (inset, padding, min) = match row.kind {
            Button => (20, 12, 32),
            Check | FirstRadio | LastRadio => (34, 6, 28),
            Heading => (0, 2, 24),
            _ => (0, 2, 18),
        };
        let text_h = self.text_height(dc, font, &row.caption, (width - self.scaled(inset)).max(1));
        (text_h + self.scaled(padding)).max(self.scaled(min))
    }

    fn text_height(&self, dc: HDC, font: HFONT, text: &[u16], width: i32) -> i32 {
        let mut rect = RECT {
            left: 0,
            top: 0,
            right: width,
            bottom: 0,
        };
        if !dc.is_null() {
            unsafe {
                SelectObject(dc, font as _);
                DrawTextW(
                    dc,
                    text.as_ptr(),
                    text.len().saturating_sub(1) as i32,
                    &mut rect,
                    DT_CALCRECT | DT_WORDBREAK | DT_NOPREFIX | DT_EDITCONTROL,
                );
            }
        }
        rect.bottom
    }

    pub fn row_in_view(&self, hwnd: HWND) -> bool {
        self.rows.iter().any(|row| {
            row.hwnd == hwnd
                && row.shown
                && row.rect.bottom > self.scroll
                && row.rect.top < self.scroll + self.viewport
        })
    }

    fn place_rows(&mut self, target: i32) {
        self.scroll = target.clamp(0, (self.extent - self.viewport).max(0));
        let info = SCROLLINFO {
            cbSize: size_of::<SCROLLINFO>() as u32,
            fMask: SIF_RANGE | SIF_PAGE | SIF_POS | SIF_DISABLENOSCROLL,
            nMin: 0,
            nMax: (self.extent - 1).max(0),
            nPage: self.viewport as u32,
            nPos: self.scroll,
            nTrackPos: 0,
        };
        let system = controls::high_contrast();
        unsafe {
            SetScrollInfo(self.body, SB_VERT, &info, i32::from(system));
            if !system {
                refresh_frame(self.body, false);
            }
        }
        for row in &self.rows {
            if row.shown {
                let r = row.rect;
                place(
                    row.hwnd,
                    r.left,
                    r.top - self.scroll,
                    r.right - r.left,
                    r.bottom - r.top,
                );
            }
        }
    }

    pub fn scroll(&mut self, command: i32) {
        let line = self.scaled(28);
        let page = (self.viewport - line).max(line);
        let target = match command {
            SB_LINEUP => self.scroll - line,
            SB_LINEDOWN => self.scroll + line,
            SB_PAGEUP => self.scroll - page,
            SB_PAGEDOWN => self.scroll + page,
            SB_TOP => 0,
            SB_BOTTOM => self.extent,
            SB_THUMBPOSITION | SB_THUMBTRACK => {
                let mut info: SCROLLINFO = unsafe { zeroed() };
                info.cbSize = size_of::<SCROLLINFO>() as u32;
                info.fMask = SIF_TRACKPOS;
                if unsafe { GetScrollInfo(self.body, SB_VERT, &mut info) } == 0 {
                    return;
                }
                info.nTrackPos
            }
            _ => return,
        };
        self.place_rows(target);
    }

    pub fn wheel(&mut self, delta: i32) {
        self.wheel_remainder += delta * self.scaled(60);
        let pixels = self.wheel_remainder / 120;
        self.wheel_remainder %= 120;
        if pixels != 0 {
            self.place_rows(self.scroll - pixels);
        }
    }

    pub fn reveal(&mut self, hwnd: HWND) {
        let Some(i) = self
            .rows
            .iter()
            .position(|row| row.hwnd == hwnd && row.shown)
        else {
            return;
        };
        let r = self.rows[i].rect;
        let prev = i.checked_sub(1).map(|index| &self.rows[index]);
        let top = prev
            .filter(|row| row.shown && row.kind == Label)
            .map_or(r.top, |row| row.rect.top);
        let pad = self.scaled(7);
        if top < self.scroll {
            self.place_rows(top - pad);
        } else if r.bottom > self.scroll + self.viewport {
            self.place_rows(r.bottom - self.viewport + pad);
        }
    }

    pub fn focus(&mut self, id: i32) {
        let hwnd = self.control(id);
        unsafe { SetFocus(hwnd) };
        self.reveal(hwnd);
    }

    pub fn inside(&self, point: POINT) -> bool {
        let mut rect: RECT = unsafe { zeroed() };
        unsafe { GetWindowRect(self.body, &mut rect) };
        point.x >= rect.left && point.x < rect.right && point.y >= rect.top && point.y < rect.bottom
    }
}

impl Drop for Form {
    fn drop(&mut self) {
        for font in [self.font, self.heading] {
            if !font.is_null() {
                unsafe { DeleteObject(font as _) };
            }
        }
    }
}
