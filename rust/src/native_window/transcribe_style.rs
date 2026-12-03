//! Draw the navigation and the Transcribe pages with the library palette. Buttons and text
//! fields remain real Win32 controls for keyboard access, selection and screen readers.
use super::*;
use audio_capture::archive_window::controls::{self, Look, rail};
use audio_capture::archive_window::palette as color;
use windows_sys::Win32::{
    Foundation::{COLORREF, POINT},
    Graphics::Gdi::*,
    UI::Controls::{DRAWITEMSTRUCT, ODT_BUTTON, ODT_LISTBOX},
};

// The transcript and status column of the live page. Everything else on that page,
// apart from the header, belongs to the setup column.
const READER: &[i32] = &[
    LIVE_PREVIEW_LABEL,
    LIVE_PREVIEW,
    JUMP_TO_LIVE,
    LIVE_STATUS_LABEL,
    LIVE_STATUS,
    RECORDING_STATUS_LABEL,
    STATUS,
    LEVELS_LABEL,
    LEVELS,
    LIVE_OPEN_TEXT,
    LIVE_OPEN_FOLDER,
    LIVE_CANCEL_PENDING,
];
const HEADER: &[i32] = &[
    LOCAL_KICKER,
    LOCAL_LIVE_AUDIO,
    LIVE_FILE_MODE,
    LIVE_LOCAL_TITLE,
    LIVE_LOCAL_HINT,
];

unsafe fn brush(dc: HDC, color: COLORREF) -> HBRUSH {
    unsafe {
        SetDCBrushColor(dc, color);
        GetStockObject(DC_BRUSH) as HBRUSH
    }
}

unsafe fn window_rect(parent: HWND, child: HWND) -> RECT {
    unsafe {
        let mut rect: RECT = zeroed();
        GetWindowRect(child, &mut rect);
        MapWindowPoints(null_mut(), parent, (&raw mut rect).cast::<POINT>(), 2);
        rect
    }
}

unsafe fn child_rect(parent: HWND, id: i32) -> RECT {
    unsafe { window_rect(parent, GetDlgItem(parent, id)) }
}

unsafe fn shown(hwnd: HWND, id: i32) -> bool {
    unsafe { GetWindowLongPtrW(GetDlgItem(hwnd, id), GWL_STYLE) as u32 & WS_VISIBLE != 0 }
}

unsafe fn label(dc: HDC, font: HFONT, text: &str, mut rect: RECT, ink: COLORREF, flags: u32) {
    unsafe {
        if !font.is_null() {
            SelectObject(dc, font as _);
        }
        SetTextColor(dc, ink);
        SetBkMode(dc, TRANSPARENT as i32);
        let text = wide(text);
        DrawTextW(dc, text.as_ptr(), text.len() as i32 - 1, &mut rect, flags);
    }
}

unsafe fn card(dc: HDC, mut rect: RECT, margin: (i32, i32)) {
    unsafe {
        InflateRect(&mut rect, margin.0, margin.1);
        FillRect(dc, &rect, brush(dc, color::panel()));
        FrameRect(dc, &rect, brush(dc, color::line()));
    }
}

// The brand, the group label and the key hint are painted: they are not controls.
unsafe fn navigation(hwnd: HWND, dc: HDC, client: &RECT, dpi: i32) {
    unsafe {
        let unit = |n: i32| (n * dpi + 48) / 96;
        let edge = color::c(29, 47, 53);
        if !native_layout::sidebar(client.right * 96 / dpi) {
            let mut strip = child_rect(hwnd, NAV_TRANSCRIBE);
            for id in NAV {
                let item = child_rect(hwnd, *id);
                strip.bottom = strip.bottom.max(item.bottom);
            }
            strip.left = 0;
            strip.right = client.right;
            strip.top -= unit(8);
            strip.bottom += unit(6);
            FillRect(dc, &strip, brush(dc, rail()));
            strip.top = strip.bottom - 1;
            FillRect(dc, &strip, brush(dc, edge));
            return;
        }
        let width = unit(native_layout::SIDEBAR_WIDTH);
        let mut band = RECT {
            left: 0,
            top: 0,
            right: width,
            bottom: client.bottom,
        };
        FillRect(dc, &band, brush(dc, rail()));
        band.left = band.right - 1;
        FillRect(dc, &band, brush(dc, edge));
        let saved = SaveDC(dc);
        let text_font = SendMessageW(GetDlgItem(hwnd, NAV_TRANSCRIBE), WM_GETFONT, 0, 0) as HFONT;
        let bold = SendMessageW(GetDlgItem(hwnd, SOURCES_SECTION), WM_GETFONT, 0, 0) as HFONT;
        let at = |x: i32, y: i32, w: i32, h: i32| RECT {
            left: unit(x),
            top: unit(y),
            right: unit(x + w),
            bottom: unit(y + h),
        };
        let line = DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX | DT_END_ELLIPSIS;
        let badge = at(18, 18, 30, 30);
        FillRect(dc, &badge, brush(dc, color::teal()));
        label(
            dc,
            bold,
            "AC",
            badge,
            color::c(8, 24, 22),
            DT_CENTER | DT_VCENTER | DT_SINGLELINE,
        );
        label(
            dc,
            bold,
            "Audio Capture",
            at(58, 16, 130, 18),
            color::paper(),
            line,
        );
        label(
            dc,
            text_font,
            env!("CARGO_PKG_VERSION"),
            at(58, 34, 130, 16),
            color::dim(),
            line,
        );
        let group = child_rect(hwnd, NAV_RECORDINGS);
        label(
            dc,
            text_font,
            "LIBRARY",
            RECT {
                left: unit(24),
                top: group.top - unit(24),
                right: width - unit(12),
                bottom: group.top - unit(4),
            },
            color::dim(),
            line,
        );
        let settings = child_rect(hwnd, LIBRARY_SETUP);
        LIBRARY_STATUS.with_borrow(|status| {
            let top = child_rect(hwnd, NAV_TOPICS).bottom + unit(20);
            if !status.is_empty() && settings.top - unit(12) > top {
                label(
                    dc,
                    text_font,
                    status,
                    RECT {
                        left: unit(24),
                        top,
                        right: width - unit(12),
                        bottom: settings.top - unit(12),
                    },
                    color::mist(),
                    DT_LEFT | DT_WORDBREAK | DT_EDITCONTROL | DT_NOPREFIX | DT_END_ELLIPSIS,
                );
            }
        });
        if settings.bottom + unit(36) <= client.bottom {
            label(
                dc,
                text_font,
                "F1–F5 switch views",
                RECT {
                    left: unit(24),
                    top: settings.bottom + unit(10),
                    right: width - unit(12),
                    bottom: settings.bottom + unit(30),
                },
                color::dim(),
                line,
            );
        }
        RestoreDC(dc, saved);
    }
}

unsafe fn backdrop(hwnd: HWND, dc: HDC) {
    unsafe {
        let mut client: RECT = zeroed();
        GetClientRect(hwnd, &mut client);
        FillRect(dc, &client, brush(dc, color::bg()));
        let dpi = GetDpiForWindow(hwnd).max(96) as i32;
        let unit = |n: i32| (n * dpi + 48) / 96;
        if shown(hwnd, LIVE_LOCAL_TITLE) {
            // One card per column, around whatever that column currently shows.
            let mut cards: [Option<RECT>; 2] = [None, None];
            let mut child = GetWindow(hwnd, GW_CHILD);
            while !child.is_null() {
                let id = GetDlgCtrlID(child);
                if GetWindowLongPtrW(child, GWL_STYLE) as u32 & WS_VISIBLE != 0
                    && id != 0
                    && !NAV.contains(&id)
                    && !HEADER.contains(&id)
                {
                    let rect = window_rect(hwnd, child);
                    let slot = &mut cards[usize::from(READER.contains(&id))];
                    *slot = Some(slot.map_or(rect, |card| RECT {
                        left: card.left.min(rect.left),
                        top: card.top.min(rect.top),
                        right: card.right.max(rect.right),
                        bottom: card.bottom.max(rect.bottom),
                    }));
                }
                child = GetWindow(child, GW_HWNDNEXT);
            }
            for rect in cards.into_iter().flatten() {
                card(dc, rect, (unit(10), unit(9)));
            }
        } else if shown(hwnd, LOCAL_TITLE) {
            let mut rect = child_rect(hwnd, LOCAL_FILE_SECTION);
            rect.bottom = child_rect(hwnd, LOCAL_MORE).top - unit(21);
            card(dc, rect, (unit(10), unit(9)));
        }
        navigation(hwnd, dc, &client, dpi);
    }
}

unsafe fn look(hwnd: HWND, id: i32) -> Look {
    unsafe {
        if NAV.contains(&id) {
            return Look::Nav {
                current: NAV_CURRENT.get() == id,
            };
        }
        let live = shown(hwnd, LIVE_LOCAL_TITLE);
        match id {
            LOCAL_LIVE_AUDIO if live => Look::Chosen,
            LIVE_FILE_MODE if !live => Look::Chosen,
            LOCAL_APPROVE | LOCAL_DOWNLOAD | LIVE_TOGGLE => Look::Primary,
            LOCAL_INPUT_BROWSE if GetWindowTextLengthW(GetDlgItem(hwnd, LOCAL_INPUT)) == 0 => {
                Look::Primary
            }
            _ => Look::Plain,
        }
    }
}

pub(super) unsafe fn message(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> Option<LRESULT> {
    if !matches!(
        msg,
        WM_ERASEBKGND
            | WM_PRINTCLIENT
            | WM_DRAWITEM
            | WM_CTLCOLORSTATIC
            | WM_CTLCOLORBTN
            | WM_CTLCOLOREDIT
            | WM_CTLCOLORLISTBOX
    ) {
        return None;
    }
    unsafe {
        if msg == WM_DRAWITEM {
            if lp == 0 {
                return None;
            }
            let item = &*(lp as *const DRAWITEMSTRUCT);
            if item.CtlType == ODT_LISTBOX {
                controls::draw_list_row(item, color::raised());
                return Some(1);
            }
            if item.CtlType != ODT_BUTTON {
                return None;
            }
            controls::draw_button(item, look(hwnd, item.CtlID as i32));
            return Some(1);
        }
        if controls::high_contrast() {
            return None;
        }
        let dc = wp as HDC;
        let (bg, ink) = match msg {
            WM_ERASEBKGND | WM_PRINTCLIENT => {
                backdrop(hwnd, dc);
                return Some(1);
            }
            // Every editable field and list on these pages is an input.
            WM_CTLCOLOREDIT | WM_CTLCOLORLISTBOX => (color::raised(), color::paper()),
            _ => match GetDlgCtrlID(lp as HWND) {
                LOCAL_KICKER => (color::bg(), color::teal_bright()),
                LOCAL_TITLE | LIVE_LOCAL_TITLE => (color::bg(), color::paper()),
                LOCAL_HINT | LIVE_LOCAL_HINT | LOCAL_SERVER_NOTE | ENDPOINT_REPLY_LABEL => {
                    (color::bg(), color::mist())
                }
                LOCAL_REVIEW | LIVE_PREVIEW | LIVE_STATUS | STATUS | LEVELS => {
                    (color::raised(), color::paper())
                }
                LOCAL_STATUS | LOCAL_MODEL | LIVE_SCOPE | SOURCE_SUMMARY => {
                    (color::panel(), color::paper())
                }
                id if HEADINGS.contains(&id) => (color::panel(), color::teal_bright()),
                _ => (color::panel(), color::mist()),
            },
        };
        SetBkColor(dc, bg);
        SetTextColor(dc, ink);
        Some(brush(dc, bg) as LRESULT)
    }
}
