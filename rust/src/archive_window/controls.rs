//! Push buttons and check boxes drawn with the app palette, shared by every window.
//! They stay real Win32 controls: state, keyboard access and accessibility are the system's.
use super::palette as color;
use std::mem::{size_of, zeroed};
use std::ptr::{null, null_mut};
use windows_sys::Win32::{
    Foundation::{COLORREF, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM},
    Graphics::Gdi::*,
    UI::{
        Accessibility::{HCF_HIGHCONTRASTON, HIGHCONTRASTW},
        Controls::{DRAWITEMSTRUCT, ODS_DISABLED, ODS_FOCUS, ODS_NOFOCUSRECT, ODS_SELECTED},
        HiDpi::GetDpiForWindow,
        Input::KeyboardAndMouse::{GetFocus, IsWindowEnabled},
        Shell::{DefSubclassProc, SetWindowSubclass},
        WindowsAndMessaging::*,
    },
};

/// How a push button reads on its page.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Look {
    Plain,
    /// The one action a page is for.
    Primary,
    /// The chosen one of a row of alternatives.
    Chosen,
    /// An entry of the navigation list.
    Nav {
        current: bool,
    },
}

pub const fn rail() -> COLORREF {
    color::c(13, 24, 29)
}

/// The user's high-contrast theme replaces the palette everywhere.
pub fn high_contrast() -> bool {
    unsafe {
        let mut hc: HIGHCONTRASTW = zeroed();
        hc.cbSize = size_of::<HIGHCONTRASTW>() as u32;
        SystemParametersInfoW(SPI_GETHIGHCONTRAST, hc.cbSize, (&raw mut hc).cast(), 0) != 0
            && hc.dwFlags & HCF_HIGHCONTRASTON != 0
    }
}

unsafe fn brush(dc: HDC, color: COLORREF) -> HBRUSH {
    unsafe {
        SetDCBrushColor(dc, color);
        GetStockObject(DC_BRUSH) as HBRUSH
    }
}

/// Paint an owner-drawn push button from its `WM_DRAWITEM`.
pub unsafe fn draw_button(item: &DRAWITEMSTRUCT, look: Look) {
    unsafe {
        let dc = item.hDC;
        let saved = SaveDC(dc);
        let disabled = item.itemState & ODS_DISABLED != 0;
        let pressed = item.itemState & ODS_SELECTED != 0;
        let system = high_contrast();
        let current = look == Look::Nav { current: true };
        let nav = matches!(look, Look::Nav { .. });
        let (face, ink, border) = if system {
            let highlighted = !disabled && (look == Look::Primary || pressed || current);
            (
                GetSysColor(if highlighted {
                    COLOR_HIGHLIGHT
                } else {
                    COLOR_BTNFACE
                }),
                GetSysColor(if disabled {
                    COLOR_GRAYTEXT
                } else if highlighted {
                    COLOR_HIGHLIGHTTEXT
                } else {
                    COLOR_BTNTEXT
                }),
                GetSysColor(COLOR_WINDOWTEXT),
            )
        } else if current {
            (
                color::c(22, 49, 47),
                color::c(223, 248, 242),
                color::c(36, 80, 72),
            )
        } else if nav {
            let face = if pressed { color::line() } else { rail() };
            (face, color::mist(), face)
        } else if disabled {
            (color::panel(), color::dim(), color::line())
        } else {
            match look {
                Look::Chosen => (color::raised(), color::teal_bright(), color::teal()),
                Look::Primary => (
                    if pressed {
                        color::teal_bright()
                    } else {
                        color::teal()
                    },
                    color::bg(),
                    color::teal_bright(),
                ),
                _ => (
                    if pressed {
                        color::line()
                    } else {
                        color::raised()
                    },
                    color::paper(),
                    color::dim(),
                ),
            }
        };
        let mut rect = item.rcItem;
        FillRect(dc, &rect, brush(dc, face));
        FrameRect(dc, &rect, brush(dc, border));
        if look == Look::Chosen {
            let mut line = rect;
            line.top = line.bottom - 3;
            let underline = if system {
                GetSysColor(COLOR_WINDOWTEXT)
            } else {
                color::teal()
            };
            FillRect(dc, &line, brush(dc, underline));
        }
        let mut caption = [0u16; 96];
        let n = GetWindowTextW(item.hwndItem, caption.as_mut_ptr(), caption.len() as i32);
        let font = SendMessageW(item.hwndItem, WM_GETFONT, 0, 0) as HFONT;
        if !font.is_null() {
            SelectObject(dc, font as _);
        }
        SetTextColor(dc, ink);
        SetBkMode(dc, TRANSPARENT as i32);
        // Entries of a navigation list read from the left; everything else is centred.
        let dpi = GetDpiForWindow(item.hwndItem).max(96) as i32;
        let listed = nav && rect.right - rect.left >= 140 * dpi / 96;
        let mut text = rect;
        if listed {
            text.left += 14 * dpi / 96;
        }
        let align = if listed { DT_LEFT } else { DT_CENTER };
        DrawTextW(
            dc,
            caption.as_ptr(),
            n,
            &mut text,
            align | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS,
        );
        if item.itemState & ODS_FOCUS != 0 {
            InflateRect(&mut rect, -4, -4);
            FrameRect(dc, &rect, brush(dc, ink));
        }
        RestoreDC(dc, saved);
    }
}

/// Styles of a text list whose rows `draw_list_row` paints.
pub const LIST_ROWS: u32 = (LBS_OWNERDRAWFIXED | LBS_HASSTRINGS) as u32;

/// Paint one row of a `LIST_ROWS` list box from its `WM_DRAWITEM`, on the list's `surface`.
pub unsafe fn draw_list_row(item: &DRAWITEMSTRUCT, surface: COLORREF) {
    unsafe {
        let dc = item.hDC;
        let saved = SaveDC(dc);
        let system = high_contrast();
        let selected = item.itemState & ODS_SELECTED != 0;
        let disabled = item.itemState & ODS_DISABLED != 0;
        let (face, ink, mark) = if system {
            (
                GetSysColor(if selected {
                    COLOR_HIGHLIGHT
                } else {
                    COLOR_WINDOW
                }),
                GetSysColor(if disabled {
                    COLOR_GRAYTEXT
                } else if selected {
                    COLOR_HIGHLIGHTTEXT
                } else {
                    COLOR_WINDOWTEXT
                }),
                GetSysColor(COLOR_WINDOWTEXT),
            )
        } else if selected {
            (
                color::c(22, 49, 47),
                color::c(223, 248, 242),
                color::teal_bright(),
            )
        } else {
            (
                surface,
                if disabled {
                    color::dim()
                } else {
                    color::paper()
                },
                color::teal_bright(),
            )
        };
        let rect = item.rcItem;
        FillRect(dc, &rect, brush(dc, face));
        let dpi = GetDpiForWindow(item.hwndItem).max(96) as i32;
        if selected && !system {
            let bar = RECT {
                right: rect.left + 3 * dpi / 96,
                ..rect
            };
            FillRect(dc, &bar, brush(dc, mark));
        }
        let row = item.itemID as usize;
        let length = if item.itemID == u32::MAX {
            0
        } else {
            SendMessageW(item.hwndItem, LB_GETTEXTLEN, row, 0)
        };
        if length > 0 {
            let mut caption = vec![0u16; length as usize + 1];
            let n = SendMessageW(item.hwndItem, LB_GETTEXT, row, caption.as_mut_ptr() as _);
            SetTextColor(dc, ink);
            SetBkMode(dc, TRANSPARENT as i32);
            let mut text = RECT {
                left: rect.left + 8 * dpi / 96,
                ..rect
            };
            DrawTextW(
                dc,
                caption.as_ptr(),
                n.max(0) as i32,
                &mut text,
                DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX | DT_NOCLIP,
            );
        }
        if item.itemState & ODS_FOCUS != 0 && item.itemState & ODS_NOFOCUSRECT == 0 {
            FrameRect(dc, &rect, brush(dc, mark));
        }
        RestoreDC(dc, saved);
    }
}

/// Give the rows of a `LIST_ROWS` list box the height of its font.
pub fn fit_list_rows(list: HWND) {
    unsafe {
        let dc = GetDC(list);
        if dc.is_null() {
            return;
        }
        let font = SendMessageW(list, WM_GETFONT, 0, 0) as HFONT;
        let previous = if font.is_null() {
            null_mut()
        } else {
            SelectObject(dc, font as _)
        };
        let mut metrics: TEXTMETRICW = zeroed();
        let measured = GetTextMetricsW(dc, &mut metrics) != 0;
        if !previous.is_null() {
            SelectObject(dc, previous);
        }
        ReleaseDC(list, dc);
        if measured {
            let dpi = GetDpiForWindow(list).max(96) as i32;
            let height = metrics.tmHeight + metrics.tmExternalLeading + 6 * dpi / 96;
            SendMessageW(list, LB_SETITEMHEIGHT, 0, height as isize);
        }
    }
}

unsafe fn paint_check(hwnd: HWND, dc: HDC) {
    unsafe {
        let saved = SaveDC(dc);
        let mut client: RECT = zeroed();
        GetClientRect(hwnd, &mut client);
        // The parent chooses the surface this box sits on, as for any other label.
        let surface = SendMessageW(
            GetParent(hwnd),
            WM_CTLCOLORSTATIC,
            dc as usize,
            hwnd as isize,
        );
        let surface = if surface == 0 {
            SetTextColor(dc, color::mist());
            brush(dc, color::panel())
        } else {
            surface as HBRUSH
        };
        FillRect(dc, &client, surface);
        let enabled = IsWindowEnabled(hwnd) != 0;
        let checked = SendMessageW(hwnd, BM_GETCHECK, 0, 0) == 1; // BST_CHECKED
        let pressed = SendMessageW(hwnd, BM_GETSTATE, 0, 0) & 4 != 0; // BST_PUSHED
        let ink = if enabled {
            GetTextColor(dc)
        } else {
            color::c(96, 114, 116)
        };
        let dpi = GetDpiForWindow(hwnd).max(96) as i32;
        let unit = |n: i32| (n * dpi + 48) / 96;
        let side = unit(16);
        let top = (client.bottom - side) / 2;
        let frame = RECT {
            left: 0,
            top,
            right: side,
            bottom: top + side,
        };
        let face = match (checked, enabled, pressed) {
            (true, true, _) => color::teal(),
            (true, false, _) | (false, _, true) => color::line(),
            (false, _, false) => color::raised(),
        };
        FillRect(dc, &frame, brush(dc, face));
        let edge = if !enabled {
            color::line()
        } else if checked {
            color::teal_bright()
        } else {
            color::dim()
        };
        FrameRect(dc, &frame, brush(dc, edge));
        if checked {
            let pen = CreatePen(PS_SOLID, unit(2), color::bg());
            let old = SelectObject(dc, pen as _);
            let at = |x: i32, y: i32| POINT {
                x: frame.left + unit(x),
                y: frame.top + unit(y),
            };
            let mark = [at(4, 8), at(7, 11), at(12, 5)];
            Polyline(dc, mark.as_ptr(), mark.len() as i32);
            SelectObject(dc, old);
            DeleteObject(pen as _);
        }
        let mut caption = [0u16; 160];
        let n = GetWindowTextW(hwnd, caption.as_mut_ptr(), caption.len() as i32);
        let font = SendMessageW(hwnd, WM_GETFONT, 0, 0) as HFONT;
        if !font.is_null() {
            SelectObject(dc, font as _);
        }
        SetTextColor(dc, ink);
        SetBkMode(dc, TRANSPARENT as i32);
        let mut text = RECT {
            left: side + unit(8),
            ..client
        };
        let mut wanted = text;
        DrawTextW(
            dc,
            caption.as_ptr(),
            n,
            &mut wanted,
            DT_LEFT | DT_WORDBREAK | DT_CALCRECT,
        );
        // Wrapped captions stay centred on the box.
        let height = (wanted.bottom - wanted.top).min(client.bottom);
        text.top = (client.bottom - height) / 2;
        text.bottom = text.top + height;
        text.right = text.right.min(wanted.right.max(text.left));
        DrawTextW(dc, caption.as_ptr(), n, &mut text, DT_LEFT | DT_WORDBREAK);
        if GetFocus() == hwnd {
            InflateRect(&mut text, unit(2), unit(1));
            text.right = text.right.min(client.right);
            FrameRect(dc, &text, brush(dc, ink));
        }
        RestoreDC(dc, saved);
    }
}

unsafe extern "system" fn check_proc(
    hwnd: HWND,
    msg: u32,
    wp: WPARAM,
    lp: LPARAM,
    _id: usize,
    _data: usize,
) -> LRESULT {
    unsafe {
        if high_contrast() {
            return DefSubclassProc(hwnd, msg, wp, lp);
        }
        match msg {
            WM_PAINT => {
                let mut paint: PAINTSTRUCT = zeroed();
                let dc = BeginPaint(hwnd, &mut paint);
                paint_check(hwnd, dc);
                EndPaint(hwnd, &paint);
                0
            }
            WM_PRINTCLIENT => {
                paint_check(hwnd, wp as HDC);
                0
            }
            WM_ERASEBKGND => 1,
            // The system control draws these changes straight to the screen. Let it
            // update its state unseen, then repaint through WM_PAINT above.
            BM_SETCHECK | BM_SETSTATE | BM_SETSTYLE | WM_ENABLE | WM_SETFOCUS | WM_KILLFOCUS
            | WM_SETTEXT | WM_UPDATEUISTATE => {
                let shown = GetWindowLongPtrW(hwnd, GWL_STYLE) as u32 & WS_VISIBLE != 0;
                if shown {
                    DefSubclassProc(hwnd, WM_SETREDRAW, 0, 0);
                }
                let result = DefSubclassProc(hwnd, msg, wp, lp);
                if shown {
                    DefSubclassProc(hwnd, WM_SETREDRAW, 1, 0);
                    InvalidateRect(hwnd, null(), 0);
                }
                result
            }
            _ => DefSubclassProc(hwnd, msg, wp, lp),
        }
    }
}

/// Draw a check box (`BS_AUTOCHECKBOX`) with the palette. False if it cannot be installed.
pub fn dark_checkbox(hwnd: HWND) -> bool {
    unsafe { SetWindowSubclass(hwnd, Some(check_proc), 1, 0) != 0 }
}

/// Enter on a focused button clicks it; a dialog does that only for its default button.
/// True if the key was used.
pub fn enter_clicks(msg: &MSG) -> bool {
    unsafe {
        let used = msg.message == WM_KEYDOWN
            && msg.wParam == 0x0d
            && msg.lParam as usize & (1 << 30) == 0
            && msg.hwnd == GetFocus()
            && IsWindowEnabled(msg.hwnd) != 0
            && SendMessageW(msg.hwnd, WM_GETDLGCODE, 0, 0) as u32 & DLGC_BUTTON != 0;
        if used {
            SendMessageW(msg.hwnd, BM_CLICK, 0, 0);
        }
        used
    }
}
