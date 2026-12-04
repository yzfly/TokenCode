//! Terminal cells: how wide a character is (CJK and emoji take two, combining marks none), and text cut, padded or
//! wrapped to a number of cells.

/// East Asian Wide and Fullwidth ranges, and the emoji that terminals draw two cells wide.
const WIDE: &[(u32, u32)] = &[
    (0x1100, 0x115F),
    (0x231A, 0x231B),
    (0x2329, 0x232A),
    (0x23E9, 0x23EC),
    (0x23F0, 0x23F0),
    (0x23F3, 0x23F3),
    (0x25FD, 0x25FE),
    (0x2614, 0x2615),
    (0x2648, 0x2653),
    (0x267F, 0x267F),
    (0x2693, 0x2693),
    (0x26A1, 0x26A1),
    (0x26AA, 0x26AB),
    (0x26BD, 0x26BE),
    (0x26C4, 0x26C5),
    (0x26CE, 0x26CE),
    (0x26D4, 0x26D4),
    (0x26EA, 0x26EA),
    (0x26F2, 0x26F3),
    (0x26F5, 0x26F5),
    (0x26FA, 0x26FA),
    (0x26FD, 0x26FD),
    (0x2705, 0x2705),
    (0x270A, 0x270B),
    (0x2728, 0x2728),
    (0x274C, 0x274C),
    (0x274E, 0x274E),
    (0x2753, 0x2755),
    (0x2757, 0x2757),
    (0x2795, 0x2797),
    (0x27B0, 0x27B0),
    (0x27BF, 0x27BF),
    (0x2B1B, 0x2B1C),
    (0x2B50, 0x2B50),
    (0x2B55, 0x2B55),
    (0x2E80, 0x303E),
    (0x3041, 0x33FF),
    (0x3400, 0x4DBF),
    (0x4E00, 0x9FFF),
    (0xA000, 0xA4CF),
    (0xA960, 0xA97F),
    (0xAC00, 0xD7A3),
    (0xF900, 0xFAFF),
    (0xFE10, 0xFE19),
    (0xFE30, 0xFE6F),
    (0xFF00, 0xFF60),
    (0xFFE0, 0xFFE6),
    (0x16FE0, 0x16FE4),
    (0x17000, 0x18CFF),
    (0x1AFF0, 0x1B2FF),
    (0x1F004, 0x1F004),
    (0x1F0CF, 0x1F0CF),
    (0x1F18E, 0x1F18E),
    (0x1F191, 0x1F19A),
    (0x1F200, 0x1F251),
    (0x1F300, 0x1F320),
    (0x1F32D, 0x1F335),
    (0x1F337, 0x1F37C),
    (0x1F37E, 0x1F393),
    (0x1F3A0, 0x1F3CA),
    (0x1F3CF, 0x1F3D3),
    (0x1F3E0, 0x1F3F0),
    (0x1F3F4, 0x1F3F4),
    (0x1F3F8, 0x1F43E),
    (0x1F440, 0x1F440),
    (0x1F442, 0x1F4FC),
    (0x1F4FF, 0x1F53D),
    (0x1F54B, 0x1F54E),
    (0x1F550, 0x1F567),
    (0x1F57A, 0x1F57A),
    (0x1F595, 0x1F596),
    (0x1F5A4, 0x1F5A4),
    (0x1F5FB, 0x1F64F),
    (0x1F680, 0x1F6C5),
    (0x1F6CC, 0x1F6CC),
    (0x1F6D0, 0x1F6D2),
    (0x1F6D5, 0x1F6D7),
    (0x1F6DC, 0x1F6DF),
    (0x1F6EB, 0x1F6EC),
    (0x1F6F4, 0x1F6FC),
    (0x1F7E0, 0x1F7EB),
    (0x1F7F0, 0x1F7F0),
    (0x1F90C, 0x1F93A),
    (0x1F93C, 0x1F945),
    (0x1F947, 0x1F9FF),
    (0x1FA70, 0x1FAFF),
    (0x20000, 0x2FFFD),
    (0x30000, 0x3FFFD),
];

/// Marks drawn on the character before them, and the invisible format characters.
const ZERO: &[(u32, u32)] = &[
    (0x0300, 0x036F),
    (0x0483, 0x0489),
    (0x0591, 0x05BD),
    (0x0610, 0x061A),
    (0x064B, 0x065F),
    (0x0E31, 0x0E31),
    (0x0E34, 0x0E3A),
    (0x0E47, 0x0E4E),
    (0x1AB0, 0x1AFF),
    (0x1DC0, 0x1DFF),
    (0x200B, 0x200F),
    (0x202A, 0x202E),
    (0x2060, 0x2064),
    (0x20D0, 0x20FF),
    (0x302A, 0x302D),
    (0x3099, 0x309A),
    (0xFE00, 0xFE0F),
    (0xFE20, 0xFE2F),
    (0xFEFF, 0xFEFF),
    (0x1F3FB, 0x1F3FF),
    (0xE0000, 0xE0FFF),
];

fn within(table: &[(u32, u32)], c: u32) -> bool {
    table.binary_search_by(|&(lo, hi)| if hi < c { std::cmp::Ordering::Less } else if lo > c { std::cmp::Ordering::Greater } else { std::cmp::Ordering::Equal }).is_ok()
}

pub fn char_width(ch: char) -> usize {
    let c = ch as u32;
    if c < 0x20 || (0x7F..0xA0).contains(&c) {
        return 0;
    }
    if c < 0x300 {
        return 1;
    }
    if within(ZERO, c) {
        0
    } else if within(WIDE, c) {
        2
    } else {
        1
    }
}

pub fn width(text: &str) -> usize {
    text.chars().map(char_width).sum()
}

/// `text` cut to `cells`, ending in … when something was cut.
pub fn fit(text: &str, cells: usize) -> String {
    if width(text) <= cells {
        return text.to_string();
    }
    let mut out = String::new();
    let mut used = 0;
    for ch in text.chars() {
        let w = char_width(ch);
        if used + w + 1 > cells {
            break;
        }
        out.push(ch);
        used += w;
    }
    if cells > 0 {
        out.push('…');
    }
    out
}

/// The cells of `text` from column `skip` on, for a view that starts partway into a line.
pub fn skip_cells(text: &str, skip: usize) -> &str {
    let mut used = 0;
    for (i, ch) in text.char_indices() {
        if used >= skip {
            return &text[i..];
        }
        used += char_width(ch);
    }
    ""
}

pub fn pad(text: &str, cells: usize) -> String {
    let w = width(text);
    format!("{text}{}", " ".repeat(cells.saturating_sub(w)))
}

/// CJK characters break anywhere; other text breaks at spaces. Closing punctuation stays on the character before it.
fn breaks_anywhere(ch: char) -> bool {
    char_width(ch) == 2
}

const CLOSING: &str = "，。、；：！？）」』】》〉〕］｝”’…—·％,.;:!?)";

/// Word-wraps `text` (one paragraph, no newlines) to lines of at most `cells`; a word longer than a line is split.
pub fn wrap(text: &str, cells: usize) -> Vec<String> {
    let cells = cells.max(1);
    let mut lines: Vec<String> = vec![];
    let mut line = String::new();
    let mut used = 0;
    // Pieces: a run of spaces, a wide character (with closing punctuation after it), or a run of other characters.
    let mut pieces: Vec<String> = vec![];
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        let mut piece = ch.to_string();
        if ch == ' ' {
            while chars.peek() == Some(&' ') {
                piece.push(chars.next().unwrap_or(' '));
            }
        } else if breaks_anywhere(ch) {
            while chars.peek().is_some_and(|c| CLOSING.contains(*c)) {
                piece.push(chars.next().unwrap_or(' '));
            }
        } else {
            while chars.peek().is_some_and(|c| *c != ' ' && !breaks_anywhere(*c)) {
                piece.push(chars.next().unwrap_or(' '));
            }
            while chars.peek().is_some_and(|c| CLOSING.contains(*c)) {
                piece.push(chars.next().unwrap_or(' '));
            }
        }
        pieces.push(piece);
    }
    for piece in pieces {
        let w = width(&piece);
        if piece.starts_with(' ') {
            if used + w <= cells {
                line.push_str(&piece);
                used += w;
            } else {
                lines.push(std::mem::take(&mut line).trim_end().to_string());
                used = 0;
            }
            continue;
        }
        if used + w > cells && used > 0 {
            lines.push(std::mem::take(&mut line).trim_end().to_string());
            used = 0;
        }
        if w > cells {
            for ch in piece.chars() {
                let cw = char_width(ch);
                if used + cw > cells && used > 0 {
                    lines.push(std::mem::take(&mut line));
                    used = 0;
                }
                line.push(ch);
                used += cw;
            }
        } else {
            line.push_str(&piece);
            used += w;
        }
    }
    lines.push(line.trim_end().to_string());
    lines
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cjk_and_emoji_take_two_cells() {
        assert_eq!(width("abc"), 3);
        assert_eq!(width("中文"), 4);
        assert_eq!(width("한국어"), 6);
        assert_eq!(width("e\u{301}"), 1);
        assert_eq!(width("🚀"), 2);
    }

    #[test]
    fn fit_and_pad_count_cells() {
        assert_eq!(fit("中文字符", 5), "中文…");
        assert_eq!(fit("short", 10), "short");
        assert_eq!(pad("中", 4), "中  ");
    }

    #[test]
    fn wrapping_breaks_words_at_spaces_and_cjk_anywhere() {
        assert_eq!(wrap("hello brave new world", 11), vec!["hello brave", "new world"]);
        assert_eq!(wrap("这是一个很长的中文句子。", 8), vec!["这是一个", "很长的中", "文句子。"]);
        assert_eq!(wrap("abcdefghij", 4), vec!["abcd", "efgh", "ij"]);
        assert_eq!(wrap("", 10), vec![""]);
    }
}
