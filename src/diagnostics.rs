//! Crash and lifecycle diagnostics for Commet.
//!
//! Installs a panic hook that records a timestamped panic report (message,
//! source location, and a forced backtrace) to `%APPDATA%\commet\crash.log`
//! (falling back to `%TEMP%\commet\crash.log` when `APPDATA` is unavailable),
//! prints the report to stderr, and chains to the previously installed hook.
//! Set `COMMET_CRASH_LOG` to override the log path.
//!
//! [`append_event`] writes single-line, timestamped lifecycle events to the
//! same file. All file writes are best-effort and use only the standard
//! library.

use std::any::Any;
use std::backtrace::Backtrace;
use std::env;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

static APPEND_LOCK: Mutex<()> = Mutex::new(());
static HOOK_INSTALLED: AtomicBool = AtomicBool::new(false);

/// Returns the path of the crash/event log.
///
/// `COMMET_CRASH_LOG`, when set and non-empty, overrides the default path.
/// Otherwise the log lives at `%APPDATA%\commet\crash.log`, or
/// `<temp_dir>\commet\crash.log` if `APPDATA` is missing or empty.
pub fn crash_log_path() -> PathBuf {
    if let Some(override_path) = env::var_os("COMMET_CRASH_LOG") {
        if !override_path.is_empty() {
            return PathBuf::from(override_path);
        }
    }

    if let Some(appdata) = env::var_os("APPDATA") {
        if !appdata.is_empty() {
            return PathBuf::from(appdata).join("commet").join("crash.log");
        }
    }

    env::temp_dir().join("commet").join("crash.log")
}

/// Installs the panic hook, chaining to any hook that was already installed.
///
/// Calling this more than once is a no-op, which avoids wrapping our own hook
/// repeatedly. The hook never unwinds on logging failures.
pub fn install_panic_hook() {
    if HOOK_INSTALLED
        .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
        .is_err()
    {
        return;
    }

    let previous_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let message = panic_payload_message(info.payload());
        let location = match info.location() {
            Some(location) => format!(
                "{}:{}:{}",
                location.file(),
                location.line(),
                location.column()
            ),
            None => "<unknown>".to_owned(),
        };
        let backtrace = Backtrace::force_capture();
        let report = format_panic_report(&now_timestamp(), &message, &location, &backtrace);

        let path = crash_log_path();
        let _ = append_to_path(&path, &report);

        let mut stderr = io::stderr().lock();
        let _ = stderr.write_all(report.as_bytes());
        let _ = stderr.flush();

        previous_hook(info);
    }));
}

/// Appends a timestamped, single-line event to the crash/event log.
///
/// Newlines in `kind` and `detail` are escaped so the record always occupies
/// exactly one line. Failures are ignored; this function is intended for
/// best-effort lifecycle/startup/shutdown diagnostics and never propagates a
/// panic.
pub fn append_event(kind: &str, detail: &str) {
    let line = format_event_line(&now_timestamp(), kind, detail);
    let path = crash_log_path();
    let _ = append_to_path(&path, &line);
}

fn current_utc_epoch_seconds() -> i64 {
    match SystemTime::now().duration_since(UNIX_EPOCH) {
        Ok(duration) => i64::try_from(duration.as_secs()).unwrap_or(i64::MAX),
        Err(error) => {
            let duration = error.duration();
            let seconds = i64::try_from(duration.as_secs()).unwrap_or(i64::MAX);
            let negative = seconds.saturating_neg();
            if duration.subsec_nanos() == 0 {
                negative
            } else {
                negative.saturating_sub(1)
            }
        }
    }
}

fn now_timestamp() -> String {
    let epoch_seconds = current_utc_epoch_seconds();
    format!(
        "{} (epoch {}s)",
        format_utc_timestamp(epoch_seconds),
        epoch_seconds
    )
}

fn format_utc_timestamp(epoch_seconds: i64) -> String {
    let epoch = i128::from(epoch_seconds);
    let days = epoch.div_euclid(86_400);
    let seconds_of_day = epoch.rem_euclid(86_400) as u32;
    let hour = seconds_of_day / 3_600;
    let minute = (seconds_of_day % 3_600) / 60;
    let second = seconds_of_day % 60;

    // Civil-from-days conversion (Howard Hinnant's algorithm), using i128 so
    // extreme timestamps cannot overflow the intermediate arithmetic.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let day_of_era = z - era * 146_097;
    let year_of_era =
        (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let year_estimate = year_of_era + era * 400;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_prime = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month_prime + 2) / 5 + 1;
    let month = if month_prime < 10 {
        month_prime + 3
    } else {
        month_prime - 9
    };
    let year = year_estimate + i128::from(month <= 2);

    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}Z",
        year, month, day, hour, minute, second
    )
}

fn panic_payload_message(payload: &(dyn Any + Send)) -> String {
    if let Some(message) = payload.downcast_ref::<&'static str>() {
        (*message).to_owned()
    } else if let Some(message) = payload.downcast_ref::<String>() {
        message.clone()
    } else {
        "non-string panic payload".to_owned()
    }
}

fn format_panic_report(
    timestamp: &str,
    message: &str,
    location: &str,
    backtrace: &Backtrace,
) -> String {
    format!(
        "========== COMMET PANIC ==========\ntimestamp: {}\nmessage: {}\nlocation: {}\nbacktrace:\n{}\n==================================\n",
        timestamp, message, location, backtrace
    )
}

fn escape_single_line(input: &str) -> String {
    let mut escaped = String::with_capacity(input.len());
    for character in input.chars() {
        match character {
            '\n' => escaped.push_str("\\n"),
            '\r' => escaped.push_str("\\r"),
            _ => escaped.push(character),
        }
    }
    escaped
}

fn format_event_line(timestamp: &str, kind: &str, detail: &str) -> String {
    format!(
        "{} [EVENT] {}: {}\n",
        timestamp,
        escape_single_line(kind),
        escape_single_line(detail)
    )
}

fn append_to_path(path: &Path, text: &str) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)?;
        }
    }

    let _guard = APPEND_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let mut file = OpenOptions::new().create(true).append(true).open(path)?;
    file.write_all(text.as_bytes())?;
    file.flush()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process;
    use std::sync::atomic::AtomicU64;

    #[test]
    fn formats_known_utc_timestamps() {
        assert_eq!(format_utc_timestamp(0), "1970-01-01T00:00:00Z");
        assert_eq!(format_utc_timestamp(1_700_000_000), "2023-11-14T22:13:20Z");
        assert_eq!(format_utc_timestamp(951_782_400), "2000-02-29T00:00:00Z");
        assert_eq!(format_utc_timestamp(-1), "1969-12-31T23:59:59Z");
    }

    #[test]
    fn event_lines_are_single_timestamped_lines() {
        let line = format_event_line(
            "1970-01-01T00:00:00Z (epoch 0s)",
            "startup\n",
            "ready\r\nnow",
        );

        assert_eq!(
            line,
            "1970-01-01T00:00:00Z (epoch 0s) [EVENT] startup\\n: ready\\r\\nnow\n"
        );
        assert_eq!(line.matches('\n').count(), 1);
        assert!(line.ends_with('\n'));
    }

    #[test]
    fn formats_string_and_non_string_panic_payloads() {
        let literal_payload: &(dyn Any + Send) = &"literal panic";
        assert_eq!(panic_payload_message(literal_payload), "literal panic");

        let owned = String::from("owned panic");
        let owned_payload: &(dyn Any + Send) = &owned;
        assert_eq!(panic_payload_message(owned_payload), "owned panic");

        let other = 42_u32;
        let other_payload: &(dyn Any + Send) = &other;
        assert_eq!(
            panic_payload_message(other_payload),
            "non-string panic payload"
        );
    }

    #[test]
    fn panic_report_contains_timestamp_message_location_and_backtrace() {
        let backtrace = Backtrace::force_capture();
        let report = format_panic_report(
            "1970-01-01T00:00:00Z (epoch 0s)",
            "boom\nsecond line",
            "src/main.rs:42:7",
            &backtrace,
        );

        assert!(report.contains("timestamp: 1970-01-01T00:00:00Z (epoch 0s)"));
        assert!(report.contains("message: boom\nsecond line"));
        assert!(report.contains("location: src/main.rs:42:7"));
        assert!(report.contains("backtrace:\n"));
        assert!(report.ends_with("==================================\n"));
    }

    #[test]
    fn appends_events_to_isolated_temp_file() {
        static TEST_COUNTER: AtomicU64 = AtomicU64::new(0);

        let id = TEST_COUNTER.fetch_add(1, Ordering::SeqCst);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_nanos())
            .unwrap_or(0);
        let root = env::temp_dir().join(format!(
            "commet-diagnostics-test-{}-{}-{}",
            process::id(),
            id,
            nanos
        ));
        let path = root.join("nested").join("events.log");

        let first = format_event_line("1970-01-01T00:00:00Z", "startup", "started");
        let second = format_event_line("1970-01-01T00:00:01Z", "shutdown", "stopped");

        append_to_path(&path, &first).expect("first append should create parent directories");
        append_to_path(&path, &second).expect("second append should succeed");

        let contents = fs::read_to_string(&path).expect("event log should be readable");
        assert_eq!(contents, format!("{first}{second}"));

        let _ = fs::remove_dir_all(&root);
    }
}
