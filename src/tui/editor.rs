//! The text being typed: a multi-line buffer with a cursor, laid out in rows of terminal cells (a CJK character
//! takes two), with the usual Emacs-style keys and a history of what was sent.

use super::width::char_width;

#[derive(Default)]
pub struct Editor {
    pub text: String,
    /// A byte offset on a character boundary.
    pub cursor: usize,
    /// The column Up and Down try to keep, across rows shorter than it.
    goal: Option<usize>,
    history: Vec<String>,
    /// Where Up has gone in the history (None: at the text being written), and that text, kept to come back to.
    at: Option<usize>,
    draft: String,
}

/// One row of the input as drawn: the bytes it holds.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Row {
    pub start: usize,
    pub end: usize,
}

impl Editor {
    pub fn with_history(history: Vec<String>) -> Editor {
        Editor { history, ..Editor::default() }
    }

    pub fn set(&mut self, text: &str) {
        self.text = text.to_string();
        self.cursor = self.text.len();
        self.goal = None;
    }

    pub fn take(&mut self) -> String {
        self.at = None;
        self.goal = None;
        self.cursor = 0;
        std::mem::take(&mut self.text)
    }

    pub fn before_cursor(&self) -> &str {
        &self.text[..self.cursor]
    }

    pub fn remember(&mut self, text: &str) {
        if !text.trim().is_empty() && self.history.last().map(String::as_str) != Some(text) {
            self.history.push(text.to_string());
        }
        self.at = None;
    }

    pub fn history(&self) -> &[String] {
        &self.history
    }

    pub fn insert(&mut self, s: &str) {
        self.text.insert_str(self.cursor, s);
        self.cursor += s.len();
        self.goal = None;
    }

    fn prev_boundary(&self, i: usize) -> usize {
        self.text[..i].char_indices().next_back().map_or(0, |(j, _)| j)
    }

    fn next_boundary(&self, i: usize) -> usize {
        self.text[i..].chars().next().map_or(i, |c| i + c.len_utf8())
    }

    pub fn backspace(&mut self) {
        if self.cursor > 0 {
            let start = self.prev_boundary(self.cursor);
            self.text.replace_range(start..self.cursor, "");
            self.cursor = start;
        }
        self.goal = None;
    }

    pub fn delete(&mut self) {
        if self.cursor < self.text.len() {
            let end = self.next_boundary(self.cursor);
            self.text.replace_range(self.cursor..end, "");
        }
        self.goal = None;
    }

    /// Removes the bytes `start..end` (a placeholder taken out whole) and leaves the cursor there.
    pub fn cut(&mut self, start: usize, end: usize) {
        self.text.replace_range(start..end, "");
        self.cursor = start;
        self.goal = None;
    }

    pub fn left(&mut self) {
        self.cursor = self.prev_boundary(self.cursor);
        self.goal = None;
    }

    pub fn right(&mut self) {
        self.cursor = self.next_boundary(self.cursor);
        self.goal = None;
    }

    fn line_start(&self) -> usize {
        self.text[..self.cursor].rfind('\n').map_or(0, |i| i + 1)
    }

    fn line_end(&self) -> usize {
        self.text[self.cursor..].find('\n').map_or(self.text.len(), |i| self.cursor + i)
    }

    pub fn home(&mut self) {
        self.cursor = self.line_start();
        self.goal = None;
    }

    pub fn end(&mut self) {
        self.cursor = self.line_end();
        self.goal = None;
    }

    fn word_start(&self) -> usize {
        let before: Vec<(usize, char)> = self.text[..self.cursor].char_indices().collect();
        let mut i = before.len();
        while i > 0 && !before[i - 1].1.is_alphanumeric() {
            i -= 1;
        }
        while i > 0 && before[i - 1].1.is_alphanumeric() {
            i -= 1;
        }
        before.get(i).map_or(if i == 0 { 0 } else { self.cursor }, |(j, _)| *j)
    }

    fn word_end(&self) -> usize {
        let mut it = self.text[self.cursor..].char_indices().peekable();
        while it.peek().is_some_and(|(_, c)| !c.is_alphanumeric()) {
            it.next();
        }
        while it.peek().is_some_and(|(_, c)| c.is_alphanumeric()) {
            it.next();
        }
        it.peek().map_or(self.text.len(), |(j, _)| self.cursor + j)
    }

    pub fn word_left(&mut self) {
        self.cursor = self.word_start();
        self.goal = None;
    }

    pub fn word_right(&mut self) {
        self.cursor = self.word_end();
        self.goal = None;
    }

    pub fn delete_word_before(&mut self) {
        let start = self.word_start();
        self.text.replace_range(start..self.cursor, "");
        self.cursor = start;
        self.goal = None;
    }

    /// Ctrl-K: to the end of the line, or the line break itself at its end.
    pub fn kill_to_end(&mut self) {
        let end = self.line_end();
        let end = if end == self.cursor { self.next_boundary(end) } else { end };
        self.text.replace_range(self.cursor..end, "");
    }

    /// Ctrl-U: back to the start of the line.
    pub fn kill_to_start(&mut self) {
        let start = self.line_start();
        self.text.replace_range(start..self.cursor, "");
        self.cursor = start;
    }

    /// The rows the text takes at `cells` wide, and the cursor's (row, column) in them.
    pub fn layout(&self, cells: usize) -> (Vec<Row>, (usize, usize)) {
        let cells = cells.max(2);
        let mut rows = vec![];
        let mut cursor = None;
        let mut start = 0;
        for line in self.text.split('\n') {
            let end_of_line = start + line.len();
            let mut row_start = start;
            let mut used = 0;
            for (i, ch) in line.char_indices() {
                let at = start + i;
                let w = char_width(ch);
                if used + w > cells {
                    rows.push(Row { start: row_start, end: at });
                    row_start = at;
                    used = 0;
                }
                if at == self.cursor {
                    cursor = Some((rows.len(), used));
                }
                used += w;
            }
            if self.cursor == end_of_line {
                cursor = Some(if used >= cells { (rows.len() + 1, 0) } else { (rows.len(), used) });
            }
            rows.push(Row { start: row_start, end: end_of_line });
            if cursor.is_some_and(|(r, _)| r == rows.len()) {
                rows.push(Row { start: end_of_line, end: end_of_line });
            }
            start = end_of_line + 1;
        }
        (rows, cursor.unwrap_or((0, 0)))
    }

    /// Up or Down one row; false when there is no row that way (so the history can take the key).
    pub fn vertical(&mut self, down: bool, cells: usize) -> bool {
        let (rows, (row, col)) = self.layout(cells);
        let target = if down { row + 1 } else { row.wrapping_sub(1) };
        let Some(r) = rows.get(target) else { return false };
        let goal = *self.goal.get_or_insert(col);
        let mut used = 0;
        let mut at = r.end;
        for (i, ch) in self.text[r.start..r.end].char_indices() {
            let w = char_width(ch);
            if used + w > goal {
                at = r.start + i;
                break;
            }
            used += w;
        }
        self.cursor = at;
        true
    }

    pub fn history_prev(&mut self) -> bool {
        let next = match self.at {
            None if self.history.is_empty() => return false,
            None => self.history.len() - 1,
            Some(0) => return false,
            Some(i) => i - 1,
        };
        if self.at.is_none() {
            self.draft = self.text.clone();
        }
        self.at = Some(next);
        let text = self.history[next].clone();
        self.set(&text);
        true
    }

    pub fn history_next(&mut self) -> bool {
        let Some(i) = self.at else { return false };
        if i + 1 < self.history.len() {
            self.at = Some(i + 1);
            let text = self.history[i + 1].clone();
            self.set(&text);
        } else {
            self.at = None;
            let draft = std::mem::take(&mut self.draft);
            self.set(&draft);
        }
        true
    }

    #[cfg(test)]
    pub fn cursor_cells(&self) -> usize {
        super::width::width(&self.text[self.line_start()..self.cursor])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn typed(text: &str) -> Editor {
        let mut e = Editor::default();
        e.insert(text);
        e
    }

    #[test]
    fn cjk_moves_a_character_at_a_time_and_counts_two_cells() {
        let mut e = typed("你好ab");
        e.left();
        e.left();
        e.left();
        assert_eq!(e.before_cursor(), "你");
        assert_eq!(e.cursor_cells(), 2);
        e.backspace();
        assert_eq!(e.text, "好ab");
        e.insert("世界");
        assert_eq!(e.text, "世界好ab");
        assert_eq!(e.cursor_cells(), 4);
    }

    #[test]
    fn rows_wrap_at_the_width_and_the_cursor_follows() {
        let e = typed("一二三四五");
        let (rows, cursor) = e.layout(4);
        assert_eq!(rows.len(), 3);
        assert_eq!(&e.text[rows[2].start..rows[2].end], "五");
        assert_eq!(cursor, (2, 2));
        let full = typed("abcd");
        let (rows, cursor) = full.layout(4);
        assert_eq!((rows.len(), cursor), (2, (1, 0)));
        let lines = typed("ab\ncd");
        assert_eq!(lines.layout(10).1, (1, 2));
    }

    #[test]
    fn up_and_down_keep_the_column_across_wide_characters() {
        let mut e = typed("abcdef\n中文字");
        assert!(e.vertical(false, 20));
        assert_eq!(e.before_cursor(), "abcdef");
        assert!(e.vertical(true, 20));
        assert_eq!(e.before_cursor(), "abcdef\n中文字");
        e.home();
        e.right();
        assert!(e.vertical(false, 20));
        assert_eq!(e.before_cursor(), "ab");
        assert!(!e.vertical(false, 20));
    }

    #[test]
    fn history_comes_back_to_the_draft() {
        let mut e = Editor::with_history(vec!["one".into(), "two".into()]);
        e.insert("draft");
        assert!(e.history_prev());
        assert_eq!(e.text, "two");
        assert!(e.history_prev());
        assert_eq!(e.text, "one");
        assert!(!e.history_prev());
        assert!(e.history_next());
        assert!(e.history_next());
        assert_eq!(e.text, "draft");
    }

    #[test]
    fn words_and_kills() {
        let mut e = typed("git commit -m");
        e.delete_word_before();
        assert_eq!(e.text, "git commit -");
        e.word_left();
        assert_eq!(e.before_cursor(), "git ");
        e.kill_to_end();
        assert_eq!(e.text, "git ");
        e.kill_to_start();
        assert_eq!(e.text, "");
    }
}
