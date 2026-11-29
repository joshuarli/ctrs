//! JSON message streams (`pull`, `push`, `load`, `import`): moby's
//! `jsonmessage.DisplayJSONMessagesStream` as Docker CLI 29.10.0 runs it.
//! Messages print as they arrive; the stream is never buffered whole.

use std::io::BufReader;
use std::io::Read;

use super::format;
use super::opts::Out;
use super::Cli;
use super::Failure;

/// One `jsonstream.Message`.
#[derive(Debug, Default)]
struct Message {
    stream: String,
    status: String,
    progress: Option<Progress>,
    id: String,
    error: Option<String>,
    aux: Option<serde_json::Value>,
}

#[derive(Debug, Default)]
struct Progress {
    current: i64,
    total: i64,
    start: i64,
    hide_counts: bool,
    units: String,
}

impl Message {
    fn from_value(v: &serde_json::Value) -> Message {
        let text = |key: &str| v.get(key).and_then(serde_json::Value::as_str).unwrap_or("").to_owned();
        let progress = v.get("progressDetail").filter(|p| p.is_object()).map(|p| {
            let int = |key: &str| p.get(key).and_then(serde_json::Value::as_i64).unwrap_or(0);
            Progress {
                current: int("current"),
                total: int("total"),
                start: int("start"),
                hide_counts: p.get("hidecounts").and_then(serde_json::Value::as_bool).unwrap_or(false),
                units: p.get("units").and_then(serde_json::Value::as_str).unwrap_or("").to_owned(),
            }
        });
        let error = v.get("errorDetail").filter(|e| e.is_object()).map(|e| e.get("message").and_then(serde_json::Value::as_str).unwrap_or("").to_owned());
        let aux = v.get("aux").filter(|a| !a.is_null()).cloned();
        Message { stream: text("stream"), status: text("status"), progress, id: text("id"), error, aux }
    }
}

/// Displays a message stream on `out` and returns the first error a
/// message carries (Docker's `errorDetail`), with status 1. `aux` gets
/// each auxiliary message instead of it being printed.
pub fn display(cli: &mut Cli, body: impl Read, out: &Out, mut aux: impl FnMut(&serde_json::Value)) -> Result<(), Failure> {
    let terminal = out.is_terminal();
    let width = if terminal { terminal_width().unwrap_or(200) } else { 200 };
    let mut ids: Vec<String> = Vec::new();
    let stream = serde_json::Deserializer::from_reader(BufReader::new(body)).into_iter::<serde_json::Value>();
    for item in stream {
        let value = item.map_err(|e| Failure::general(decode_error(&e)))?;
        let message = Message::from_value(&value);
        if let Some(data) = &message.aux {
            aux(data);
            continue;
        }
        let mut diff = 0;
        if !message.id.is_empty() && message.progress.is_some() {
            let line = match ids.iter().position(|id| *id == message.id) {
                Some(line) => line,
                None => {
                    ids.push(message.id.clone());
                    if terminal {
                        out.write(cli, "\n")?;
                    }
                    ids.len() - 1
                }
            };
            diff = ids.len() - line;
            if terminal && diff > 0 {
                out.write(cli, &format!("\x1b[{diff}A"))?;
            }
        } else {
            ids.clear();
        }
        let shown = show(cli, &message, out, terminal, width);
        if !message.id.is_empty() && terminal && diff > 0 {
            out.write(cli, &format!("\x1b[{diff}B"))?;
        }
        shown?;
    }
    Ok(())
}

/// `jsonmessage.Display`.
fn show(cli: &mut Cli, m: &Message, out: &Out, terminal: bool, width: u16) -> Result<(), Failure> {
    if let Some(error) = &m.error {
        return Err(Failure::general(error.clone()));
    }
    let mut endl = "";
    if terminal && m.stream.is_empty() && m.progress.is_some() {
        out.write(cli, "\x1b[2K\r")?;
        endl = "\r";
    } else if m.progress.as_ref().is_some_and(|p| p.current > 0 || p.total > 0) {
        return Ok(());
    }
    let mut line = String::new();
    if !m.id.is_empty() {
        line.push_str(&m.id);
        line.push_str(": ");
    }
    match &m.progress {
        Some(p) if terminal => line.push_str(&format!("{} {}{endl}", m.status, render(p, width))),
        _ if !m.stream.is_empty() => line.push_str(&format!("{}{endl}", m.stream)),
        _ => line.push_str(&format!("{}{endl}\n", m.status)),
    }
    out.write(cli, &line)
}

/// `RenderTUIProgress`.
fn render(p: &Progress, width: u16) -> String {
    if p.current <= 0 && p.total <= 0 {
        return String::new();
    }
    let human = |n: i64| format::human_size_precision(n as f64, 4);
    if p.total <= 0 {
        return if p.units.is_empty() { format!("{:>8}", human(p.current)) } else { format!("{} {}", p.current, p.units) };
    }
    let percentage = ((p.current as f64 / p.total as f64 * 100.0) as i64 / 2).min(50);
    let bar = if width > 110 { format!("[{}>{}] ", "=".repeat(percentage.max(0) as usize), " ".repeat((50 - percentage).max(0) as usize)) } else { String::new() };
    let numbers = if p.hide_counts {
        String::new()
    } else if p.units.is_empty() {
        if p.current > p.total { format!("{:>8}", human(p.current)) } else { format!("{:>8}/{}", human(p.current), human(p.total)) }
    } else if p.current > p.total {
        format!("{} {}", p.current, p.units)
    } else {
        format!("{}/{} {}", p.current, p.total, p.units)
    };
    let mut left = String::new();
    if width > 50 && p.current > 0 && p.start > 0 && percentage < 50 {
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos() as i128);
        let elapsed = now - i128::from(p.start) * 1_000_000_000;
        let per_entry = elapsed / i128::from(p.current);
        let remaining = i128::from(p.total - p.current) * per_entry;
        left = format!(" {}", go_duration((remaining + 500_000_000).div_euclid(1_000_000_000)));
    }
    format!("{bar}{numbers}{left}")
}

/// Go's `time.Duration.String` for a whole number of seconds.
fn go_duration(seconds: i128) -> String {
    if seconds == 0 {
        return "0s".to_owned();
    }
    let sign = if seconds < 0 { "-" } else { "" };
    let s = seconds.abs();
    let (h, m, sec) = (s / 3600, s % 3600 / 60, s % 60);
    if h > 0 {
        format!("{sign}{h}h{m}m{sec}s")
    } else if m > 0 {
        format!("{sign}{m}m{sec}s")
    } else {
        format!("{sign}{sec}s")
    }
}

fn decode_error(e: &serde_json::Error) -> String {
    if e.is_eof() {
        return "unexpected EOF".to_owned();
    }
    if e.is_io() {
        return e.to_string();
    }
    let text = e.to_string();
    match text.find(" at line ") {
        Some(at) => text[..at].to_owned(),
        None => text,
    }
}

fn terminal_width() -> Option<u16> {
    // SAFETY: `winsize` is plain integers, for which all-zero bits are valid.
    let mut size: libc::winsize = unsafe { std::mem::zeroed() };
    // SAFETY: TIOCGWINSZ writes one `winsize` through the pointer, which
    // points at a live, exclusively borrowed local.
    let rc = unsafe { libc::ioctl(1, libc::TIOCGWINSZ, &raw mut size) };
    (rc == 0 && size.ws_col > 0).then_some(size.ws_col)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn progress_renders_as_jsonmessage_does() {
        let p = Progress { current: 1_000_000, total: 4_000_000, start: 0, hide_counts: false, units: String::new() };
        assert_eq!(render(&p, 80), "     1MB/4MB");
        assert!(render(&p, 200).starts_with("[============>                                      ] "));
        let p = Progress { current: 3, total: 0, start: 0, hide_counts: false, units: "items".to_owned() };
        assert_eq!(render(&p, 80), "3 items");
        assert_eq!(go_duration(95), "1m35s");
        assert_eq!(go_duration(3600), "1h0m0s");
    }
}
