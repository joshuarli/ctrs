//! Go's `text/tabwriter` (elastic tabstops) as the Docker CLI forks it
//! (`cli/command/formatter/tabwriter`), with flags 0 and a non-tab pad
//! character, the only configuration the CLI uses for its tables. Cell
//! width is the display width of the text, as `go-runewidth` counts it for
//! the characters engines report: East Asian wide and fullwidth characters
//! take two columns, combining marks none.

#[derive(Clone, Copy, Default)]
struct Cell {
    size: usize,
    width: usize,
    htab: bool,
}

pub struct TabWriter {
    minwidth: usize,
    padding: usize,
    padchar: u8,
    buf: Vec<u8>,
    pos: usize,
    cell: Cell,
    lines: Vec<Vec<Cell>>,
    widths: Vec<usize>,
    out: Vec<u8>,
}

impl TabWriter {
    /// `tabwriter.NewWriter(out, minwidth, _, padding, padchar, 0)`.
    pub fn new(minwidth: usize, padding: usize, padchar: u8) -> Self {
        TabWriter { minwidth, padding, padchar, buf: Vec::new(), pos: 0, cell: Cell::default(), lines: vec![Vec::new()], widths: Vec::new(), out: Vec::new() }
    }

    pub fn write(&mut self, text: &str) {
        let bytes = text.as_bytes();
        let mut n = 0;
        for (i, &ch) in bytes.iter().enumerate() {
            if matches!(ch, b'\t' | b'\x0b' | b'\n' | b'\x0c') {
                self.append(&bytes[n..i]);
                self.update_width();
                n = i + 1;
                let ncells = self.terminate_cell(ch == b'\t');
                if ch == b'\n' || ch == b'\x0c' {
                    self.lines.push(Vec::new());
                    if ch == b'\x0c' || ncells == 1 {
                        self.flush_lines();
                    }
                }
            }
        }
        self.append(&bytes[n..]);
    }

    /// Flushes buffered cells and returns everything written so far.
    pub fn finish(mut self) -> Vec<u8> {
        if self.cell.size > 0 {
            self.update_width();
            self.terminate_cell(false);
        }
        self.flush_lines();
        self.out
    }

    fn append(&mut self, text: &[u8]) {
        self.buf.extend_from_slice(text);
        self.cell.size += text.len();
    }

    fn update_width(&mut self) {
        self.cell.width += display_width(&String::from_utf8_lossy(&self.buf[self.pos..]));
        self.pos = self.buf.len();
    }

    fn terminate_cell(&mut self, htab: bool) -> usize {
        self.cell.htab = htab;
        let line = self.lines.last_mut().expect("there is always a current line");
        line.push(self.cell);
        self.cell = Cell::default();
        line.len()
    }

    fn flush_lines(&mut self) {
        let count = self.lines.len();
        self.format(0, 0, count);
        self.buf.clear();
        self.pos = 0;
        self.cell = Cell::default();
        self.lines = vec![Vec::new()];
        self.widths.clear();
    }

    fn format(&mut self, pos0: usize, mut line0: usize, line1: usize) -> usize {
        let mut pos = pos0;
        let column = self.widths.len();
        let mut this = line0;
        while this < line1 {
            if column + 1 >= self.lines[this].len() {
                this += 1;
                continue;
            }
            pos = self.write_lines(pos, line0, this);
            line0 = this;
            let mut width = self.minwidth;
            while this < line1 {
                let line = &self.lines[this];
                if column + 1 >= line.len() {
                    break;
                }
                let c = line[column];
                width = width.max(c.width + self.padding);
                this += 1;
            }
            self.widths.push(width);
            pos = self.format(pos, line0, this);
            self.widths.pop();
            line0 = this;
        }
        self.write_lines(pos, line0, line1)
    }

    fn write_lines(&mut self, pos0: usize, line0: usize, line1: usize) -> usize {
        let mut pos = pos0;
        for i in line0..line1 {
            let cells = self.lines[i].clone();
            for (j, c) in cells.iter().enumerate() {
                if c.size > 0 {
                    self.out.extend_from_slice(&self.buf[pos..pos + c.size]);
                    pos += c.size;
                }
                if let Some(&w) = self.widths.get(j) {
                    let pad = w.saturating_sub(c.width);
                    self.out.extend(std::iter::repeat_n(self.padchar, pad));
                }
            }
            if i + 1 == self.lines.len() {
                self.out.extend_from_slice(&self.buf[pos..pos + self.cell.size]);
                pos += self.cell.size;
            } else {
                self.out.push(b'\n');
            }
        }
        pos
    }
}

/// Columns a string takes on a terminal.
pub fn display_width(text: &str) -> usize {
    text.chars().map(char_width).sum()
}

fn char_width(c: char) -> usize {
    let cp = c as u32;
    if cp == 0 || (0x300..=0x36f).contains(&cp) || (0x200b..=0x200f).contains(&cp) || (0xfe00..=0xfe0f).contains(&cp) {
        return 0;
    }
    let wide = (0x1100..=0x115f).contains(&cp)
        || (0x2e80..=0x303e).contains(&cp)
        || (0x3041..=0x33ff).contains(&cp)
        || (0x3400..=0x4dbf).contains(&cp)
        || (0x4e00..=0x9fff).contains(&cp)
        || (0xa000..=0xa4cf).contains(&cp)
        || (0xac00..=0xd7a3).contains(&cp)
        || (0xf900..=0xfaff).contains(&cp)
        || (0xfe30..=0xfe4f).contains(&cp)
        || (0xff00..=0xff60).contains(&cp)
        || (0xffe0..=0xffe6).contains(&cp)
        || (0x1f300..=0x1f64f).contains(&cp)
        || (0x1f900..=0x1f9ff).contains(&cp)
        || (0x20000..=0x3fffd).contains(&cp);
    if wide { 2 } else { 1 }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn render(minwidth: usize, padding: usize, text: &str) -> String {
        let mut w = TabWriter::new(minwidth, padding, b' ');
        w.write(text);
        String::from_utf8(w.finish()).unwrap()
    }

    #[test]
    fn columns_align_per_block_and_the_last_cell_is_not_padded() {
        assert_eq!(render(10, 3, "CONTAINER ID\tIMAGE\tNAMES\nabc\talpine:3.22\tx\n"), "CONTAINER ID   IMAGE         NAMES\nabc            alpine:3.22   x\n");
        assert_eq!(render(20, 1, "Client:\n Version:\t1\n API version:\t1.57\n\nServer:\n"), "Client:\n Version:           1\n API version:       1.57\n\nServer:\n");
    }

    #[test]
    fn wide_characters_take_two_columns() {
        assert_eq!(render(0, 1, "名前\tx\nab\ty\n"), "名前 x\nab   y\n");
    }
}
