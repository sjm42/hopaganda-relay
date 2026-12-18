// SPDX-License-Identifier: MIT
//! Console lines start with the time the way ESP-IDF's own log lines do: `(YY-MM-DD HH:MM:SS.sss)` in UTC once the
//! clock is set, `(up S.sss)` seconds since start until then. The crate's `println!` and `eprintln!` add it.
use std::time::{SystemTime, UNIX_EPOCH};

/// Clock readings before November 2023 count as unset.
const CLOCK_SET_S: u64 = 1_700_000_000;

/// Prefix the crate's `println!` and `eprintln!` lines.
#[macro_export]
macro_rules! println {
    () => { ::std::println!("{}", $crate::console::stamp()) };
    ($($arg:tt)*) => { ::std::println!("{}{}", $crate::console::stamp(), format_args!($($arg)*)) };
}

#[macro_export]
macro_rules! eprintln {
    () => { ::std::eprintln!("{}", $crate::console::stamp()) };
    ($($arg:tt)*) => { ::std::eprintln!("{}{}", $crate::console::stamp(), format_args!($($arg)*)) };
}

pub fn stamp() -> String {
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default();
    if now.as_secs() >= CLOCK_SET_S {
        wall(now.as_millis() as u64)
    } else {
        let up = uptime_ms();
        format!("(up {}.{:03}) ", up / 1000, up % 1000)
    }
}

/// `(YY-MM-DD HH:MM:SS.sss) ` for milliseconds since the epoch.
pub fn wall(ms: u64) -> String {
    let (s, ms) = (ms / 1000, ms % 1000);
    // Civil date from days since the epoch (Howard Hinnant's algorithm).
    let days = (s / 86_400) as i64 + 719_468;
    let era = days.div_euclid(146_097);
    let doe = days - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    let t = s % 86_400;
    format!(
        "({:02}-{month:02}-{day:02} {:02}:{:02}:{:02}.{ms:03}) ",
        year % 100,
        t / 3600,
        t / 60 % 60,
        t % 60
    )
}

#[cfg(target_os = "espidf")]
fn uptime_ms() -> u64 {
    (unsafe { esp_idf_svc::sys::esp_timer_get_time() } / 1000) as u64
}

#[cfg(not(target_os = "espidf"))]
fn uptime_ms() -> u64 {
    static START: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
    START.get_or_init(std::time::Instant::now).elapsed().as_millis() as u64
}

#[cfg(test)]
mod tests {
    #[test]
    fn wall_time_matches_the_idf_format() {
        // Expected values from an independent calendar library.
        assert_eq!(super::wall(1_765_000_000_042), "(25-12-06 05:46:40.042) ");
        assert_eq!(super::wall(951_782_400_999), "(00-02-29 00:00:00.999) ");
    }
}
