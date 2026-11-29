//! Docker CLI 29.10.0's `internal/tui`: notes and warnings, in color on a
//! terminal unless `NO_COLOR` is set, plain otherwise. Colors are the
//! `morikuni/aec` SGR sequences Docker writes.

use super::streams::Fd;
use super::Environment;

const RESET: &str = "\x1b[0m";
const BOLD: &str = "\x1b[1m";
const ITALIC: &str = "\x1b[3m";

/// `aec`'s `Apply`: the sequence, the text, a reset.
fn apply(sgr: &str, text: &str) -> String {
    format!("{sgr}{text}{RESET}")
}

/// A note's or warning's header, plain and in color.
struct Header {
    plain: &'static str,
    letter: &'static str,
    word: &'static str,
    background: &'static str,
    foreground: &'static str,
}

const INFO: Header = Header { plain: " Info -> ", letter: "i", word: "Info \u{2192} ", background: "\x1b[106m", foreground: "\x1b[96m" };
const WARN: Header = Header { plain: " Warn -> ", letter: "w", word: "Warn \u{2192} ", background: "\x1b[103m", foreground: "\x1b[93m" };

/// `tui.Output`: whether what goes to one stream is colored.
#[derive(Clone, Copy, Debug)]
pub struct Output {
    color: bool,
}

impl Output {
    /// `tui.NewOutput`: color on a terminal, unless `NO_COLOR` is set to
    /// anything.
    pub fn new(fd: Fd, env: &Environment) -> Output {
        Output { color: fd.is_terminal() && env.get_os("NO_COLOR").is_none() }
    }

    /// `PrintNote`.
    pub fn note(self, text: &str) -> String {
        self.print(&INFO, text)
    }

    /// `PrintWarning`.
    pub fn warning(self, text: &str) -> String {
        self.print(&WARN, text)
    }

    /// `printNoteWithOptions`: a blank line, the header, and each line of
    /// the text, the later ones indented under the first; in color,
    /// `--platform` is bold and every line italic.
    fn print(self, header: &Header, text: &str) -> String {
        let head = if self.color {
            apply(BOLD, &format!("{} {}", apply(header.background, &apply("\x1b[30m", header.letter)), apply(header.foreground, header.word)))
        } else {
            header.plain.to_owned()
        };
        let text = if self.color { text.replace("--platform", &apply(BOLD, "--platform")) } else { text.to_owned() };
        let mut out = format!("\n{head}");
        for (i, line) in text.split('\n').enumerate() {
            if i > 0 {
                out.push_str(&" ".repeat(header.plain.chars().count()));
            }
            out.push_str(&if self.color { apply(ITALIC, line) } else { line.to_owned() });
            out.push('\n');
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn notes_are_dockers_bytes() {
        let plain = Output { color: false };
        assert_eq!(plain.note("a\nb"), "\n Info -> a\n         b\n");
        let color = Output { color: true };
        assert_eq!(color.warning("x --platform"), "\n\x1b[1m\x1b[103m\x1b[30mw\x1b[0m\x1b[0m \x1b[93mWarn \u{2192} \x1b[0m\x1b[0m\x1b[3mx \x1b[1m--platform\x1b[0m\x1b[0m\n");
    }
}
