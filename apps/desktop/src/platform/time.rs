//! Local-timezone wall-clock formatting for message and event timestamps.
//!
//! Uses Win32 `SystemTimeToTzSpecificLocalTime` on Windows so historical
//! timestamps reflect the right DST offset for their date without pulling in
//! a timezone database crate. Non-Windows builds fall back to UTC with date.

use std::time::{SystemTime, UNIX_EPOCH};

/// Use the same local civil date as messages. A display refresh can cross
/// midnight without a navigation, so cache the conversion for one minute.
pub fn today() -> (u32, u32, &'static str, u32) {
    type Date = (u32, u32, &'static str, u32);
    thread_local! {
        static MINUTE: std::cell::Cell<Option<(u64, Date)>> = const { std::cell::Cell::new(None) };
    }
    let secs = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs());
    if let Some((minute, date)) = MINUTE.get() && minute == secs / 60 {
        return date;
    }
    let (dt, _) = to_local_parts(secs.saturating_mul(1000));
    let year = dt.year - i32::from(dt.month < 3);
    // Gregorian weekday offsets for March-based years, indexed by month.
    let offset = [0, 3, 2, 5, 0, 3, 5, 1, 4, 6, 2, 4][dt.month as usize - 1];
    let day = (year + year / 4 - year / 100 + year / 400 + offset + dt.day as i32).rem_euclid(7);
    let weekday = ["星期日", "星期一", "星期二", "星期三", "星期四", "星期五", "星期六"][day as usize];
    let date = (dt.month, dt.day, weekday, dt.hour);
    MINUTE.set(Some((secs / 60, date)));
    date
}

/// Format `ms` (Unix epoch milliseconds) relative to the current local date:
/// - same day: `HH:MM`
/// - same year: `MM-DD HH:MM`
/// - other year: `YYYY-MM-DD HH:MM`
pub fn format_local(ms: u64) -> String {
    let now_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX));
    let (dt, suffix) = to_local_parts(ms);
    let (now, _) = to_local_parts(now_ms);
    if dt.year == now.year && dt.month == now.month && dt.day == now.day {
        format!("{:02}:{:02}{suffix}", dt.hour, dt.minute)
    } else if dt.year == now.year {
        format!(
            "{:02}-{:02} {:02}:{:02}{suffix}",
            dt.month, dt.day, dt.hour, dt.minute
        )
    } else {
        format!(
            "{:04}-{:02}-{:02} {:02}:{:02}{suffix}",
            dt.year, dt.month, dt.day, dt.hour, dt.minute
        )
    }
}

#[derive(Clone, Copy)]
struct Parts {
    year: i32,
    month: u32,
    day: u32,
    hour: u32,
    minute: u32,
}

#[cfg(windows)]
fn to_local_parts(ms: u64) -> (Parts, &'static str) {
    use windows_sys::Win32::Foundation::{FILETIME, SYSTEMTIME};
    use windows_sys::Win32::System::Time::{
        FileTimeToSystemTime, SystemTimeToTzSpecificLocalTime,
    };

    // Windows FILETIME counts 100-ns intervals since 1601-01-01 UTC.
    const EPOCH_DIFF_100NS: u128 = 116_444_736_000_000_000;
    let ticks = (ms as u128)
        .saturating_mul(10_000)
        .saturating_add(EPOCH_DIFF_100NS);
    let ticks = ticks.min(u64::MAX as u128) as u64;
    let ft = FILETIME {
        dwLowDateTime: ticks as u32,
        dwHighDateTime: (ticks >> 32) as u32,
    };
    let mut utc = SYSTEMTIME::default();
    let mut local = SYSTEMTIME::default();
    // SAFETY: valid stack structs; null timezone selects the OS current local tz.
    let ok = unsafe {
        FileTimeToSystemTime(&ft, &mut utc) != 0
            && SystemTimeToTzSpecificLocalTime(std::ptr::null(), &utc, &mut local) != 0
    };
    if ok {
        (
            Parts {
                year: local.wYear as i32,
                month: local.wMonth as u32,
                day: local.wDay as u32,
                hour: local.wHour as u32,
                minute: local.wMinute as u32,
            },
            "",
        )
    } else {
        (to_utc_parts(ms), " UTC")
    }
}

#[cfg(not(windows))]
fn to_local_parts(ms: u64) -> (Parts, &'static str) {
    (to_utc_parts(ms), " UTC")
}

/// Howard Hinnant's civil-from-days Gregorian conversion (UTC fallback).
fn to_utc_parts(ms: u64) -> Parts {
    let total_secs = (ms / 1000) as i64;
    let days = total_secs.div_euclid(86_400);
    let sec_of_day = total_secs.rem_euclid(86_400);
    let hour = (sec_of_day / 3600) as u32;
    let minute = ((sec_of_day % 3600) / 60) as u32;

    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let mut year = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let month = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    if month <= 2 {
        year += 1;
    }
    Parts {
        year: year as i32,
        month,
        day,
        hour,
        minute,
    }
}
