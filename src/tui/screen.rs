//! Drawing inline, the way the terminal's own scrollback keeps working: what is finished is printed once and scrolls
//! up like any output; below it the live part (activity, input, menu, footer) is drawn again in place on each frame.

use super::style::{ansi, Line};
use std::io::Write;

#[derive(Default)]
pub struct Screen {
    /// Rows the live part took when it was last drawn, and the row of it the cursor was left on.
    rows: usize,
    cursor_row: usize,
}

impl Screen {
    /// Prints `commit` above the live part, then draws `live` and leaves the cursor at `cursor` (row, column) in it,
    /// hidden when there is none. Every line must fit the width already.
    pub fn paint(&mut self, commit: &[Line], live: &[Line], cursor: Option<(usize, usize)>) {
        let mut out = String::from("\x1b[?2026h\x1b[?25l\r");
        if self.cursor_row > 0 {
            out.push_str(&format!("\x1b[{}A", self.cursor_row));
        }
        out.push_str("\x1b[J");
        for line in commit {
            out.push_str(&ansi(line));
            out.push_str("\r\n");
        }
        for (i, line) in live.iter().enumerate() {
            if i > 0 {
                out.push_str("\r\n");
            }
            out.push_str(&ansi(line));
        }
        self.rows = live.len();
        let last = live.len().saturating_sub(1);
        match cursor {
            Some((row, col)) => {
                let row = row.min(last);
                if last > row {
                    out.push_str(&format!("\x1b[{}A", last - row));
                }
                out.push('\r');
                if col > 0 {
                    out.push_str(&format!("\x1b[{col}C"));
                }
                out.push_str("\x1b[?25h");
                self.cursor_row = row;
            }
            None => self.cursor_row = last,
        }
        out.push_str("\x1b[?2026l");
        let mut stdout = std::io::stdout().lock();
        let _ = stdout.write_all(out.as_bytes());
        let _ = stdout.flush();
    }

    /// Takes the live part off the screen (before handing the terminal to another program, or at the end).
    pub fn clear(&mut self) {
        let mut out = String::from("\r");
        if self.cursor_row > 0 {
            out.push_str(&format!("\x1b[{}A", self.cursor_row));
        }
        out.push_str("\x1b[J\x1b[?25h");
        self.rows = 0;
        self.cursor_row = 0;
        let mut stdout = std::io::stdout().lock();
        let _ = stdout.write_all(out.as_bytes());
        let _ = stdout.flush();
    }

    pub fn rows(&self) -> usize {
        self.rows
    }
}
