//! The palette, in one place: a calm page of neutral greys with one blue-to-violet accent for the prompt marker,
//! what is active, and the context bar. Each role has a true colour; terminals with 256 or 16 colours get the
//! nearest one they have, and NO_COLOR keeps only bold, dim and italic.

use super::width::width;
use std::sync::atomic::{AtomicU8, Ordering};

/// The accent runs from the first of these to the second (the wordmark, the context bar).
pub const ACCENT_FROM: (u8, u8, u8) = (0x4E, 0x6E, 0xF2);
pub const ACCENT_TO: (u8, u8, u8) = (0x7B, 0x5C, 0xFF);

/// Mid-tone colours, so each reads on a light terminal and on a dark one alike.
fn rgb(role: Role) -> (u8, u8, u8) {
    match role {
        Role::Accent => (0x64, 0x65, 0xF8),
        Role::Dim => (0x8A, 0x8F, 0xA0),
        Role::Faint => (0xA6, 0xAB, 0xBA),
        Role::Ok => (0x22, 0xA0, 0x6B),
        Role::Err => (0xE5, 0x48, 0x4D),
        Role::Warn => (0xD0, 0x8A, 0x1E),
        Role::Code => (0xC0, 0x6A, 0x3A),
        Role::Add => (0x2D, 0xA4, 0x4E),
        Role::Del => (0xE0, 0x56, 0x4E),
    }
}

/// What 16-colour terminals get: ANSI foreground codes.
fn basic(role: Role) -> u8 {
    match role {
        Role::Accent => 94,
        Role::Dim | Role::Faint => 90,
        Role::Ok | Role::Add => 32,
        Role::Err | Role::Del => 31,
        Role::Warn | Role::Code => 33,
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Role {
    Accent,
    Dim,
    Faint,
    Ok,
    Err,
    Warn,
    Code,
    Add,
    Del,
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Color {
    Role(Role),
    Rgb(u8, u8, u8),
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Mode {
    None = 0,
    Basic = 1,
    Indexed = 2,
    True = 3,
}

static MODE: AtomicU8 = AtomicU8::new(Mode::True as u8);

pub fn mode() -> Mode {
    match MODE.load(Ordering::Relaxed) {
        0 => Mode::None,
        1 => Mode::Basic,
        2 => Mode::Indexed,
        _ => Mode::True,
    }
}

pub fn set_mode(mode: Mode) {
    MODE.store(mode as u8, Ordering::Relaxed);
}

/// What the terminal can show, from the environment: NO_COLOR, COLORTERM, TERM.
pub fn detect() -> Mode {
    let var = |k: &str| std::env::var(k).unwrap_or_default();
    if !var("NO_COLOR").is_empty() || var("TERM") == "dumb" {
        return Mode::None;
    }
    let colorterm = var("COLORTERM").to_lowercase();
    if colorterm.contains("truecolor") || colorterm.contains("24bit") {
        return Mode::True;
    }
    if var("TERM").contains("256") {
        return Mode::Indexed;
    }
    Mode::Basic
}

#[derive(Clone, Copy, PartialEq, Default, Debug)]
pub struct Style {
    pub fg: Option<Color>,
    pub bold: bool,
    pub dim: bool,
    pub italic: bool,
    pub underline: bool,
    pub strike: bool,
    pub reverse: bool,
}

impl Style {
    pub const PLAIN: Style = Style { fg: None, bold: false, dim: false, italic: false, underline: false, strike: false, reverse: false };

    pub fn role(role: Role) -> Style {
        Style { fg: Some(Color::Role(role)), ..Style::PLAIN }
    }

    pub fn bold(self) -> Style {
        Style { bold: true, ..self }
    }

    pub fn italic(self) -> Style {
        Style { italic: true, ..self }
    }
}

pub fn accent() -> Style {
    Style::role(Role::Accent)
}

pub fn dim() -> Style {
    Style::role(Role::Dim)
}

pub fn faint() -> Style {
    Style::role(Role::Faint)
}

#[derive(Clone, PartialEq, Debug)]
pub struct Span {
    pub text: String,
    pub style: Style,
}

pub fn span(text: impl Into<String>, style: Style) -> Span {
    Span { text: text.into(), style }
}

pub fn plain(text: impl Into<String>) -> Span {
    span(text, Style::PLAIN)
}

/// One row of the screen.
#[derive(Clone, PartialEq, Default, Debug)]
pub struct Line(pub Vec<Span>);

impl Line {
    pub fn new() -> Line {
        Line(vec![])
    }

    pub fn from(spans: Vec<Span>) -> Line {
        Line(spans)
    }

    pub fn text(text: impl Into<String>, style: Style) -> Line {
        Line(vec![span(text, style)])
    }

    pub fn push(&mut self, text: impl Into<String>, style: Style) -> &mut Line {
        let text = text.into();
        if !text.is_empty() {
            self.0.push(span(text, style));
        }
        self
    }

    pub fn extend(&mut self, other: Line) -> &mut Line {
        self.0.extend(other.0);
        self
    }

    pub fn width(&self) -> usize {
        self.0.iter().map(|s| width(&s.text)).sum()
    }

    pub fn plain(&self) -> String {
        self.0.iter().map(|s| s.text.as_str()).collect()
    }

    /// The line cut to `cells`, ending in … where cut.
    pub fn fit(&self, cells: usize) -> Line {
        if self.width() <= cells {
            return self.clone();
        }
        let mut out = Line::new();
        let mut used = 0;
        for s in &self.0 {
            let w = width(&s.text);
            if used + w + 1 <= cells {
                out.0.push(s.clone());
                used += w;
                continue;
            }
            out.0.push(span(super::width::fit(&s.text, cells - used), s.style));
            break;
        }
        out
    }
}

fn mix(t: f32) -> (u8, u8, u8) {
    let t = t.clamp(0.0, 1.0);
    let lerp = |a: u8, b: u8| (a as f32 + (b as f32 - a as f32) * t).round() as u8;
    (lerp(ACCENT_FROM.0, ACCENT_TO.0), lerp(ACCENT_FROM.1, ACCENT_TO.1), lerp(ACCENT_FROM.2, ACCENT_TO.2))
}

/// The accent at `t` along its run from blue (0) to violet (1).
pub fn gradient(t: f32) -> Color {
    let (r, g, b) = mix(t);
    Color::Rgb(r, g, b)
}

/// `text` with the accent running across it, one colour per character.
pub fn gradient_spans(text: &str, bold: bool) -> Vec<Span> {
    let n = text.chars().count().max(2) - 1;
    text.chars()
        .enumerate()
        .map(|(i, ch)| span(ch.to_string(), Style { fg: Some(gradient(i as f32 / n as f32)), bold, ..Style::PLAIN }))
        .collect()
}

fn cube(v: u8) -> u8 {
    if v < 48 {
        0
    } else if v < 115 {
        1
    } else {
        (v - 35) / 40
    }
}

fn indexed((r, g, b): (u8, u8, u8)) -> u8 {
    16 + 36 * cube(r) + 6 * cube(g) + cube(b)
}

/// 16-colour terminals: the accent's blue half is bright blue, its violet half magenta.
fn basic_rgb((r, g, b): (u8, u8, u8)) -> u8 {
    if b > 200 && r > 0x68 {
        95
    } else if b > 200 {
        94
    } else if r > g && r > b {
        31
    } else if g > r && g > b {
        32
    } else {
        90
    }
}

fn fg_code(color: Color, mode: Mode) -> String {
    let (rgb_value, basic_code) = match color {
        Color::Role(role) => (rgb(role), basic(role)),
        Color::Rgb(r, g, b) => ((r, g, b), basic_rgb((r, g, b))),
    };
    match mode {
        Mode::None => String::new(),
        Mode::Basic => basic_code.to_string(),
        Mode::Indexed => format!("38;5;{}", indexed(rgb_value)),
        Mode::True => format!("38;2;{};{};{}", rgb_value.0, rgb_value.1, rgb_value.2),
    }
}

pub fn sgr(style: Style) -> String {
    let mode = mode();
    let mut codes: Vec<String> = vec![];
    if style.bold {
        codes.push("1".into());
    }
    if style.dim {
        codes.push("2".into());
    }
    if style.italic {
        codes.push("3".into());
    }
    if style.underline {
        codes.push("4".into());
    }
    if style.reverse {
        codes.push("7".into());
    }
    if style.strike {
        codes.push("9".into());
    }
    if let Some(color) = style.fg {
        let code = fg_code(color, mode);
        if !code.is_empty() {
            codes.push(code);
        }
    }
    if mode == Mode::None && !style.dim {
        if let Some(Color::Role(Role::Dim | Role::Faint)) = style.fg {
            codes.push("2".into());
        }
    }
    if codes.is_empty() {
        String::new()
    } else {
        format!("\x1b[{}m", codes.join(";"))
    }
}

/// The line as the terminal draws it, ending with the attributes reset.
pub fn ansi(line: &Line) -> String {
    let mut out = String::new();
    for s in &line.0 {
        let code = sgr(s.style);
        if code.is_empty() {
            out.push_str(&s.text);
        } else {
            out.push_str(&code);
            out.push_str(&s.text);
            out.push_str("\x1b[0m");
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn colours_degrade_with_the_terminal() {
        let accent = Style::role(Role::Accent);
        set_mode(Mode::True);
        assert_eq!(sgr(accent), "\x1b[38;2;100;101;248m");
        set_mode(Mode::Indexed);
        assert!(sgr(accent).starts_with("\x1b[38;5;"));
        set_mode(Mode::Basic);
        assert_eq!(sgr(accent), "\x1b[94m");
        set_mode(Mode::None);
        assert_eq!(sgr(accent), "");
        assert_eq!(sgr(accent.bold()), "\x1b[1m");
        assert_eq!(sgr(dim()), "\x1b[2m");
        set_mode(Mode::True);
    }

    #[test]
    fn fit_keeps_styles_and_marks_the_cut() {
        let line = Line::from(vec![span("hello ", accent()), plain("world")]);
        let cut = line.fit(8);
        assert_eq!(cut.plain(), "hello w…");
        assert_eq!(cut.0[0].style, accent());
    }
}
