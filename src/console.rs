// SPDX-License-Identifier: MIT
//! One format on every console line: ESP-IDF's letter for the level and the time, `I (YYYY-MM-DD HH:MM:SS.sss)` in UTC
//! once the clock is set, `I (up S.sss)` seconds since start until then. The crate's `println!` (I), `warnln!` (W) and
//! `eprintln!` (E) put it first. On the device, `install` also restamps ESP-IDF's own log lines and those of Rust's
//! `log` crate, such as `I (…) wifi: …`.
use std::time::{SystemTime, UNIX_EPOCH};

/// Clock readings before November 2023 count as unset.
const CLOCK_SET_S: u64 = 1_700_000_000;

/// Prefix the crate's `println!`, `warnln!` and `eprintln!` lines. A failed write is ignored, unlike std's macros, which panic:
/// ESP-IDF's USB console fails every write while no computer reads it, as on a charger, and a panic restarts the relay.
#[macro_export]
macro_rules! println {
    () => { $crate::console::out(::std::format_args!("{}\n", $crate::console::stamp('I'))) };
    ($($arg:tt)*) => {
        $crate::console::out(::std::format_args!("{}{}\n", $crate::console::stamp('I'), ::std::format_args!($($arg)*)))
    };
}

/// A line about something that failed and is retried, worked around or skipped.
#[macro_export]
macro_rules! warnln {
    () => { $crate::console::out(::std::format_args!("{}\n", $crate::console::stamp('W'))) };
    ($($arg:tt)*) => {
        $crate::console::out(::std::format_args!("{}{}\n", $crate::console::stamp('W'), ::std::format_args!($($arg)*)))
    };
}

#[macro_export]
macro_rules! eprintln {
    () => { $crate::console::err(::std::format_args!("{}\n", $crate::console::stamp('E'))) };
    ($($arg:tt)*) => {
        $crate::console::err(::std::format_args!("{}{}\n", $crate::console::stamp('E'), ::std::format_args!($($arg)*)))
    };
}

/// Write to stdout, ignoring failure. Use through [`println!`].
pub fn out(text: std::fmt::Arguments<'_>) {
    use std::io::Write;
    let _ = std::io::stdout().write_fmt(text);
}

/// Write to stderr, ignoring failure. Use through [`eprintln!`].
pub fn err(text: std::fmt::Arguments<'_>) {
    use std::io::Write;
    let _ = std::io::stderr().write_fmt(text);
}

/// `I (time) ` for the start of a line, with ESP-IDF's letter for its level: `E`, `W` or `I`.
pub fn stamp(level: char) -> String {
    format!("{level} ({}) ", time())
}

/// The calendar time, or the uptime while the clock is unset.
pub fn time() -> String {
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default();
    if now.as_secs() >= CLOCK_SET_S {
        wall(now.as_millis() as u64)
    } else {
        let up = uptime_ms();
        format!("up {}.{:03}", up / 1000, up % 1000)
    }
}

/// `YYYY-MM-DD HH:MM:SS.sss` for milliseconds since the epoch.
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
        "{year:04}-{month:02}-{day:02} {:02}:{:02}:{:02}.{ms:03}",
        t / 3600,
        t / 60 % 60,
        t % 60
    )
}

/// Replace the time in an ESP-IDF line start such as `I (1234) tag: ` with `time`. `None` for other text.
pub fn restamp(line: &[u8], time: &str) -> Option<Vec<u8>> {
    let [level, b' ', b'(', rest @ ..] = line else {
        return None;
    };
    if !b"EWIDV".contains(level) {
        return None;
    }
    // ESP-IDF's own stamps are short: milliseconds, or a date and time.
    let close = rest.iter().take(32).position(|&b| b == b')')?;
    let mut out = Vec::with_capacity(line.len() + time.len());
    out.extend_from_slice(&line[..3]);
    out.extend_from_slice(time.as_bytes());
    out.extend_from_slice(&rest[close..]);
    Some(out)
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

#[cfg(target_os = "espidf")]
pub use device::install;

#[cfg(target_os = "espidf")]
mod device {
    use esp_idf_svc::sys;
    use std::{
        ffi::{CStr, CString, c_char, c_int},
        sync::atomic::{AtomicUsize, Ordering::SeqCst},
    };

    unsafe extern "C" {
        // The C library's, which esp-idf-sys does not bind.
        fn vsnprintf(buffer: *mut c_char, size: usize, format: *const c_char, args: sys::va_list) -> c_int;
    }

    type Print = unsafe extern "C" fn(*const c_char, sys::va_list) -> c_int;

    /// The print function ESP-IDF had before `install`.
    static PREVIOUS: AtomicUsize = AtomicUsize::new(0);
    /// Longest restamped line; longer ones end in `…`.
    const LINE_BYTES: usize = 384;

    /// Whether a log print call starts a line with a time: log V2's prefix call, or a whole line formatted in the
    /// older style, as the Wi-Fi libraries print them (`I (%d) %s: …` or `%c (%d) %s:`).
    fn stamped(format: &[u8]) -> bool {
        format == b"%s%c %s%s%s%s%s"
            || format.starts_with(b"%c (%")
            || matches!(format, [level, b' ', b'(', b'%', ..] if b"EWIDV".contains(level))
    }

    /// Takes over ESP-IDF's log output: restamps line starts and passes everything else through unchanged.
    unsafe extern "C" fn print(format: *const c_char, args: sys::va_list) -> c_int {
        let previous = PREVIOUS.load(SeqCst);
        if format.is_null() || !stamped(unsafe { CStr::from_ptr(format) }.to_bytes()) {
            return if previous == 0 {
                unsafe { sys::esp_rom_vprintf(format, args) }
            } else {
                let previous: Print = unsafe { std::mem::transmute::<usize, Print>(previous) };
                unsafe { previous(format, args) }
            };
        }
        let mut buffer = vec![0u8; LINE_BYTES];
        let n = unsafe { vsnprintf(buffer.as_mut_ptr().cast(), LINE_BYTES, format, args) };
        let Ok(length) = usize::try_from(n) else {
            return n;
        };
        buffer.truncate(length.min(LINE_BYTES - 1));
        if length >= LINE_BYTES {
            buffer.extend_from_slice("…\n".as_bytes());
        }
        let line = super::restamp(&buffer, &super::time()).unwrap_or(buffer);
        if let Ok(line) = CString::new(line) {
            unsafe { sys::printf(c"%s".as_ptr(), line.as_ptr()) };
        }
        n
    }

    /// Rust `log` records in ESP-IDF's layout and with its per-tag levels, in our time format.
    struct Logger;

    impl log::Log for Logger {
        fn enabled(&self, metadata: &log::Metadata<'_>) -> bool {
            let Ok(tag) = CString::new(metadata.target()) else {
                return true;
            };
            metadata.level() as u32 <= unsafe { sys::esp_log_level_get(tag.as_ptr()) }
        }

        fn log(&self, record: &log::Record<'_>) {
            if self.enabled(record.metadata()) {
                let level = match record.level() {
                    log::Level::Error => 'E',
                    log::Level::Warn => 'W',
                    log::Level::Info => 'I',
                    log::Level::Debug => 'D',
                    log::Level::Trace => 'V',
                };
                super::out(format_args!(
                    "{level} ({}) {}: {}\n",
                    super::time(),
                    record.target(),
                    record.args()
                ));
            }
        }

        fn flush(&self) {}
    }

    static LOGGER: Logger = Logger;

    /// Restamp ESP-IDF's log output and take Rust's `log` records. Call first in `main`.
    pub fn install() {
        let previous = unsafe { sys::esp_log_set_vprintf(Some(print)) };
        PREVIOUS.store(previous.map_or(0, |f| f as usize), SeqCst);
        if log::set_logger(&LOGGER).is_ok() {
            log::set_max_level(log::LevelFilter::Info);
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn wall_time_has_a_four_digit_year() {
        // Expected values from an independent calendar library.
        assert_eq!(super::wall(1_765_000_000_042), "2025-12-06 05:46:40.042");
        assert_eq!(super::wall(951_782_400_999), "2000-02-29 00:00:00.999");
    }

    #[test]
    fn our_lines_start_like_those_of_idf() {
        let line = format!("{}Radio: off\n", super::stamp('W'));
        assert!(line.starts_with("W (") && line.ends_with(") Radio: off\n"), "{line}");
        assert_eq!(
            super::restamp(line.as_bytes(), &super::time()).map(|l| l[0]),
            Some(b'W')
        );
    }

    #[test]
    fn idf_line_starts_take_our_time() {
        let time = "2026-12-18 20:23:58.107";
        let restamp = |line: &str| super::restamp(line.as_bytes(), time).map(|b| String::from_utf8(b).unwrap());
        assert_eq!(
            restamp("I (2277) wifi:wifi driver task: 3fcee680\n").as_deref(),
            Some("I (2026-12-18 20:23:58.107) wifi:wifi driver task: 3fcee680\n")
        );
        assert_eq!(
            restamp("W (26-12-18 20:23:58.704) wifi_init: ").as_deref(),
            Some("W (2026-12-18 20:23:58.107) wifi_init: ")
        );
        // Message text and malformed starts pass unchanged.
        for other in [
            "Rollback to previously worked partition.",
            "X (1) tag: ",
            "I (no close",
            "I",
        ] {
            assert_eq!(restamp(other), None, "{other}");
        }
    }
}
