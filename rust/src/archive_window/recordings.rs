use super::{ARCHIVE_LIST_TOP, LIST_FOOT, ROW, SIDEBAR, passage::Bounds};
use windows_sys::Win32::{
    Foundation::{FILETIME, SYSTEMTIME},
    System::Time::{FileTimeToSystemTime, SystemTimeToTzSpecificLocalTimeEx},
};

/// Shared by the list, the recording reader and their Win32 controls, in logical pixels.
pub(super) struct Layout {
    pub list: Bounds,
    pub detail: Bounds,
    pub compact: bool,
    pub buttons_y: i32,
    pub title_y: i32,
    pub topics_y: i32,
    pub health_y: i32,
    pub health_h: i32,
    pub pick_y: i32,
}

impl Layout {
    pub fn new(w: i32, h: i32, reading: bool) -> Self {
        let left = SIDEBAR + 24;
        let width = (w - left - 24).max(0);
        let compact = width < 655;
        let buttons_y = h - if compact { 112 } else { 87 };
        let list_w = if compact { width } else { (width - 16) / 2 };
        let list_h = if compact {
            if reading {
                0
            } else {
                ((h - 440) / ROW).clamp(1, 3) * ROW
            }
        } else {
            (h - LIST_FOOT - ARCHIVE_LIST_TOP).max(ROW)
        };
        let list = Bounds::new(left, ARCHIVE_LIST_TOP, list_w, list_h);
        let (x, y, dw) = if compact {
            (
                left,
                ARCHIVE_LIST_TOP + list_h + if reading { 0 } else { 6 },
                width,
            )
        } else {
            (left + list_w + 16, ARCHIVE_LIST_TOP, width - list_w - 16)
        };
        let detail = Bounds::new(x, y, dw, (buttons_y - y - 8).max(0));
        let title_y = y + if compact { 5 } else { 26 };
        let topics_y = title_y + 32;
        let health_y = topics_y + 24;
        // Leave whole health lines, not the clipped baseline of the next source, above the picker.
        let health_h = ((y + detail.h - health_y - 34).clamp(0, 69) / 23) * 23;
        let pick_y = health_y + health_h + 3;
        Self {
            list,
            detail,
            compact,
            buttons_y,
            title_y,
            topics_y,
            health_y,
            health_h,
            pick_y,
        }
    }

    pub fn page_size(&self) -> usize {
        (self.list.h / ROW).max(1) as usize
    }
}

/// Windows applies the machine's local time-zone rules for the recording's date.
pub(super) fn local_time(ms: i64) -> Option<SYSTEMTIME> {
    let ticks = u64::try_from(ms.checked_add(11_644_473_600_000)?)
        .ok()?
        .checked_mul(10_000)?;
    let file = FILETIME {
        dwLowDateTime: ticks as u32,
        dwHighDateTime: (ticks >> 32) as u32,
    };
    unsafe {
        let mut utc = std::mem::zeroed();
        let mut local = std::mem::zeroed();
        (FileTimeToSystemTime(&file, &mut utc) != 0
            && SystemTimeToTzSpecificLocalTimeEx(std::ptr::null(), &utc, &mut local) != 0)
            .then_some(local)
    }
}

pub(super) fn short_date(time: &SYSTEMTIME, current_year: u16) -> String {
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    let month = MONTHS[usize::from(time.wMonth) - 1];
    if time.wYear == current_year {
        format!("{} {month}", time.wDay)
    } else {
        format!("{} {month} {}", time.wDay, time.wYear)
    }
}
