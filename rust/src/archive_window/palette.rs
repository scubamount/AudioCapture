//! Shared colors for the native Archive and Transcribe views.
use windows_sys::Win32::Foundation::COLORREF;

pub const fn c(red: u8, green: u8, blue: u8) -> COLORREF {
    (blue as u32) << 16 | (green as u32) << 8 | red as u32
}

pub const fn bg() -> COLORREF {
    c(11, 20, 24)
}
pub const fn panel() -> COLORREF {
    c(17, 30, 35)
}
pub const fn raised() -> COLORREF {
    c(22, 39, 45)
}
pub const fn line() -> COLORREF {
    c(38, 58, 65)
}
pub const fn paper() -> COLORREF {
    c(244, 235, 221)
}
pub const fn mist() -> COLORREF {
    c(180, 195, 192)
}
pub const fn dim() -> COLORREF {
    c(139, 159, 156)
}
pub const fn teal() -> COLORREF {
    c(43, 179, 163)
}
pub const fn teal_bright() -> COLORREF {
    c(95, 224, 206)
}
pub const fn copper() -> COLORREF {
    c(213, 134, 69)
}
pub const fn warn() -> COLORREF {
    c(224, 180, 90)
}
pub const fn danger() -> COLORREF {
    c(224, 108, 90)
}
pub const fn ok() -> COLORREF {
    c(79, 192, 141)
}
