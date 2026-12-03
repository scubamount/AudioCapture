//! Private-desktop render check. GDI device contexts belong to the drawing process.
use super::*;
use std::{
    fs::OpenOptions,
    io::Write,
    path::Path,
    time::{Duration, Instant},
};
use windows_sys::Win32::Graphics::Gdi::*;

unsafe fn capture(hwnd: HWND, dest: &Path) {
    unsafe {
        let mut rc: RECT = zeroed();
        assert_ne!(GetClientRect(hwnd, &mut rc), 0);
        let (w, h) = (rc.right, rc.bottom);
        assert!(w > 240 && h > 180 && w <= 4096 && h <= 2400);
        let dc = CreateCompatibleDC(null_mut());
        assert!(!dc.is_null());
        let mut info: BITMAPINFO = zeroed();
        info.bmiHeader.biSize = size_of::<BITMAPINFOHEADER>() as u32;
        info.bmiHeader.biWidth = w;
        info.bmiHeader.biHeight = -h;
        info.bmiHeader.biPlanes = 1;
        info.bmiHeader.biBitCount = 32;
        let mut bits = null_mut();
        let bmp = CreateDIBSection(dc, &info, DIB_RGB_COLORS, &mut bits, null_mut(), 0);
        assert!(!bmp.is_null() && !bits.is_null());
        let old = SelectObject(dc, bmp);
        SendMessageW(hwnd, WM_PRINTCLIENT, dc as _, PRF_CLIENT as _);
        let mut child = GetWindow(hwnd, GW_CHILD);
        while !child.is_null() {
            if GetWindowLongPtrW(child, GWL_STYLE) as u32 & WS_VISIBLE != 0 {
                let mut bounds: RECT = zeroed();
                GetWindowRect(child, &mut bounds);
                MapWindowPoints(null_mut(), hwnd, (&raw mut bounds).cast(), 2);
                let saved = SaveDC(dc);
                SetViewportOrgEx(dc, bounds.left, bounds.top, null_mut());
                IntersectClipRect(
                    dc,
                    0,
                    0,
                    bounds.right - bounds.left,
                    bounds.bottom - bounds.top,
                );
                SendMessageW(
                    child,
                    WM_PRINT,
                    dc as _,
                    (PRF_CLIENT | PRF_NONCLIENT | PRF_ERASEBKGND | PRF_CHILDREN) as _,
                );
                RestoreDC(dc, saved);
            }
            child = GetWindow(child, GW_HWNDNEXT);
        }
        GdiFlush();
        let length = (w * h * 4) as usize;
        let bytes = std::slice::from_raw_parts(bits.cast::<u8>(), length);
        let has_ink = bytes.chunks_exact(4).any(|px| px[..3] == [221, 235, 244]);
        let mut f = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(dest)
            .unwrap();
        f.write_all(b"BM").unwrap();
        f.write_all(&(54 + length as u32).to_le_bytes()).unwrap();
        f.write_all(&[0; 4]).unwrap();
        f.write_all(&54u32.to_le_bytes()).unwrap();
        f.write_all(std::slice::from_raw_parts(
            (&raw const info.bmiHeader).cast(),
            40,
        ))
        .unwrap();
        f.write_all(bytes).unwrap();
        SelectObject(dc, old);
        DeleteObject(bmp);
        DeleteDC(dc);
        assert!(has_ink, "no native caption ink in window render");
    }
}

#[test]
#[ignore = "Run on a private desktop with a disposable profile and the packaged model"]
fn render_live_and_saved_file() {
    let dir = std::path::PathBuf::from(
        std::env::var_os("AUDIO_CAPTURE_TEST_RENDER_DIR").expect("fixture output"),
    );
    assert!(std::env::var_os("AUDIO_CAPTURE_ARCHIVE").is_some());
    run_window(|hwnd| unsafe {
        SendMessageW(hwnd, WM_COMMAND, NAV_TRANSCRIBE as _, 0);
        let start = Instant::now();
        let ready: Vec<u16> = "Ready.".encode_utf16().collect();
        let mut status = [0u16; 128];
        loop {
            let mut message: MSG = zeroed();
            while PeekMessageW(&mut message, null_mut(), 0, 0, PM_REMOVE) != 0 {
                TranslateMessage(&message);
                DispatchMessageW(&message);
            }
            GetWindowTextW(
                GetDlgItem(hwnd, LOCAL_MODEL),
                status.as_mut_ptr(),
                status.len() as i32,
            );
            if status.starts_with(&ready)
                && GetWindowLongPtrW(GetDlgItem(hwnd, LOCAL_IMPORT), GWL_STYLE) as u32 & WS_VISIBLE
                    == 0
            {
                break;
            }
            assert!(
                start.elapsed() < Duration::from_secs(15),
                "fixture needs portable model"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(IsWindowEnabled(GetDlgItem(hwnd, LIVE_TOGGLE)), 0);
        assert_eq!(
            SendMessageW(GetDlgItem(hwnd, LIVE_CONSENT), BM_GETCHECK, 0, 0),
            0
        );
        capture(hwnd, &dir.join("live.bmp"));
        SendMessageW(hwnd, WM_COMMAND, LIVE_FILE_MODE as _, 0);
        capture(hwnd, &dir.join("saved-file.bmp"));
        PostMessageW(hwnd, WM_CLOSE, 0, 0);
    })
    .unwrap();
}
