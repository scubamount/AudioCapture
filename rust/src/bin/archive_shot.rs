//! Render the archive window to a BMP for visual verification.

use std::path::Path;
use std::ptr::null_mut;
use windows_sys::Win32::UI::WindowsAndMessaging::DestroyWindow;

fn main() -> std::process::ExitCode {
    let mut args = std::env::args().skip(1);
    let Some(path) = args.next() else {
        eprintln!("usage: archive_shot <file.bmp>");
        return std::process::ExitCode::FAILURE;
    };
    let hwnd = match audio_capture::archive_window::open_window(null_mut()) {
        Ok(hwnd) => hwnd,
        Err(error) => {
            eprintln!("{error}");
            return std::process::ExitCode::FAILURE;
        }
    };
    if let Some(view) = args.next() {
        audio_capture::archive_window::set_view(hwnd, &view);
    }
    if let Some(query) = args.next() {
        audio_capture::archive_window::set_query(hwnd, &query);
    }
    std::thread::sleep(std::time::Duration::from_millis(400));
    let result = audio_capture::archive_window::capture(hwnd, Path::new(&path));
    unsafe { DestroyWindow(hwnd) };
    match result {
        Ok(()) => {
            println!("{path}");
            std::process::ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("{error}");
            std::process::ExitCode::FAILURE
        }
    }
}
