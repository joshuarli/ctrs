//! The lines Docker CLI 29.10.0 logs through logrus on stderr: the level
//! `-l, --log-level` sets (`info` by default) and `-D, --debug` raises to
//! `debug`, and logrus's text format, which the CLI always gets without
//! colors because its stderr is not an `*os.File`:
//! `time="2006-01-02T15:04:05-07:00" level=debug msg="…" key=value`.

use std::io::Write;
use std::sync::atomic::AtomicU8;
use std::sync::atomic::Ordering;

/// logrus's levels, most severe first.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Level {
    Panic,
    Fatal,
    Error,
    Warning,
    Info,
    Debug,
    Trace,
}

impl Level {
    /// `logrus.ParseLevel`.
    pub fn parse(text: &str) -> Option<Level> {
        Some(match text.to_ascii_lowercase().as_str() {
            "panic" => Level::Panic,
            "fatal" => Level::Fatal,
            "error" => Level::Error,
            "warn" | "warning" => Level::Warning,
            "info" => Level::Info,
            "debug" => Level::Debug,
            "trace" => Level::Trace,
            _ => return None,
        })
    }

    fn name(self) -> &'static str {
        match self {
            Level::Panic => "panic",
            Level::Fatal => "fatal",
            Level::Error => "error",
            Level::Warning => "warning",
            Level::Info => "info",
            Level::Debug => "debug",
            Level::Trace => "trace",
        }
    }

    fn from_u8(n: u8) -> Level {
        [Level::Panic, Level::Fatal, Level::Error, Level::Warning, Level::Info, Level::Debug, Level::Trace].get(usize::from(n)).copied().unwrap_or(Level::Info)
    }
}

static LEVEL: AtomicU8 = AtomicU8::new(Level::Info as u8);

/// Sets the level for the rest of the process, as `SetLogLevel` and
/// `debug.Enable` set logrus's.
pub fn set_level(level: Level) {
    LEVEL.store(level as u8, Ordering::Relaxed);
}

pub fn debug(message: &str, fields: &[(&str, &str)]) {
    log(Level::Debug, message, fields);
}

pub fn info(message: &str, fields: &[(&str, &str)]) {
    log(Level::Info, message, fields);
}

pub fn warn(message: &str, fields: &[(&str, &str)]) {
    log(Level::Warning, message, fields);
}

pub fn error(message: &str, fields: &[(&str, &str)]) {
    log(Level::Error, message, fields);
}

fn log(level: Level, message: &str, fields: &[(&str, &str)]) {
    if level > Level::from_u8(LEVEL.load(Ordering::Relaxed)) {
        return;
    }
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX));
    let line = format_line(&super::format::local_rfc3339(now), level, message, fields);
    let _ = std::io::stderr().lock().write_all(line.as_bytes());
}

/// logrus's `TextFormatter.printPlain`: time, level and message, then the
/// fields in key order, each value quoted with Go's `%q` when it holds a
/// byte other than letters, digits and `-._/@^+` (an empty value is not).
fn format_line(time: &str, level: Level, message: &str, fields: &[(&str, &str)]) -> String {
    let mut pairs: Vec<(&str, &str)> = vec![("time", time), ("level", level.name())];
    if !message.is_empty() {
        pairs.push(("msg", message));
    }
    let mut rest = fields.to_vec();
    rest.sort_by(|a, b| a.0.cmp(b.0));
    pairs.extend(rest);
    let mut out = String::new();
    for (key, value) in pairs {
        if !out.is_empty() {
            out.push(' ');
        }
        out.push_str(key);
        out.push('=');
        let safe = |c: u8| c.is_ascii_alphanumeric() || b"-._/@^+".contains(&c);
        if value.bytes().all(safe) {
            out.push_str(value);
        } else {
            out.push_str(&super::template::go_quote(value));
        }
    }
    out.push('\n');
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lines_read_as_logrus_writes_them() {
        assert_eq!(format_line("2026-11-29T03:12:49-08:00", Level::Debug, "[hijack] End of stdout", &[]), "time=\"2026-11-29T03:12:49-08:00\" level=debug msg=\"[hijack] End of stdout\"\n");
        assert_eq!(format_line("t", Level::Debug, "collecting stats for container", &[("container", "c8none")]), "time=t level=debug msg=\"collecting stats for container\" container=c8none\n");
        assert_eq!(format_line("t", Level::Error, "x", &[("b", "a b"), ("a", "")]), "time=t level=error msg=x a= b=\"a b\"\n");
        assert_eq!(Level::parse("WARN"), Some(Level::Warning));
        assert_eq!(Level::parse("verbose"), None);
    }
}
