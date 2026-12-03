//! Keyboard behavior shared by the native windows' read-only text fields.
use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::VK_TAB;
use windows_sys::Win32::UI::Shell::{DefSubclassProc, SetWindowSubclass};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    DLGC_WANTALLKEYS, DLGC_WANTTAB, MSG, WM_GETDLGCODE, WM_KEYDOWN,
};

const RELEASE_TAB: usize = 0x5441_4221;

/// A multiline EDIT asks the dialog manager for every key, then forwards Tab to its parent as
/// WM_NEXTDLGCTL, which only a real dialog procedure handles. These windows are not dialogs, so
/// read-only text trapped keyboard focus. Let IsDialogMessage move focus on Tab and Shift+Tab;
/// arrows, selection and copying still reach the field.
pub fn release_tab(field: HWND) -> bool {
    unsafe { SetWindowSubclass(field, Some(release_tab_proc), RELEASE_TAB, 0) != 0 }
}

unsafe extern "system" fn release_tab_proc(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    _subclass_id: usize,
    _ref_data: usize,
) -> LRESULT {
    let code = unsafe { DefSubclassProc(hwnd, message, wparam, lparam) };
    if message == WM_GETDLGCODE && lparam != 0 {
        let key = unsafe { &*(lparam as *const MSG) };
        if key.message == WM_KEYDOWN && key.wParam == usize::from(VK_TAB) {
            return code & !((DLGC_WANTALLKEYS | DLGC_WANTTAB) as LRESULT);
        }
    }
    code
}
