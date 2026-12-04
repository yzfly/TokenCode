//! The palette, in one place, shared with the web interface's: a calm page of neutral greys with one blue-to-violet
//! accent for the prompt marker, what is active, and the context bar. Each role has a light and a dark true colour;
//! terminals with 256 or 16 colours get the nearest one they have, and NO_COLOR keeps only bold, dim and italic.

use super::width::width;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};

type Rgb = (u8, u8, u8);

/// (light, dark) for each role.
fn pair(role: Role) -> (Rgb, Rgb) {
    match role {
        Role::Accent => ((0x4E, 0x6E, 0xF2), (0x6E, 0x8B, 0xFF)),
        Role::Dim => ((0x55, 0x5B, 0x65), (0xA2, 0xA7, 0xAF)),
        Role::Faint => ((0x67, 0x6D, 0x77), (0x8E, 0x93, 0x9B)),
        Role::Border => ((0xC9, 0xCD, 0xD4), (0x44, 0x47, 0x4E)),
        Role::Link | Role::Code => ((0x3D, 0x5C, 0xE0), (0x8F, 0xA5, 0xFF)),
        Role::Ok | Role::Add => ((0x12, 0x80, 0x5C), (0x4C, 0xC3, 0x8A)),
        Role::Err | Role::Del => ((0xD9, 0x2D, 0x20), (0xFF, 0x6B, 0x5E)),
        Role::Warn => ((0xA1, 0x5C, 0x07), (0xE5, 0xA4, 0x43)),
    }
}

/// The accent's run, from its colour to the gradient's end (the wordmark, the context bar, the working dot).
fn accent_run() -> (Rgb, Rgb) {
    if dark() {
        ((0x6E, 0x8B, 0xFF), (0x84, 0x66, 0xFF))
    } else {
        ((0x4E, 0x6E, 0xF2), (0x7B, 0x5C, 0xFF))
    }
}

static DARK: AtomicBool = AtomicBool::new(true);

pub fn dark() -> bool {
    DARK.load(Ordering::Relaxed)
}

pub fn set_dark(dark: bool) {
    DARK.store(dark, Ordering::Relaxed);
}

/// The theme from the "theme" setting (light, dark), else the terminal's background as COLORFGBG gives it; dark
/// when nothing says.
pub fn detect_dark(setting: Option<&str>, background: Option<bool>) -> bool {
    match setting {
        Some("light") => return false,
        Some("dark") => return true,
        _ => {}
    }
    if let Some(dark) = background {
        return dark;
    }
    let fgbg = std::env::var("COLORFGBG").unwrap_or_default();
    match fgbg.rsplit(';').next().and_then(|b| b.parse::<u8>().ok()) {
        Some(bg) => !(bg == 7 || bg == 15),
        None => true,
    }
}

fn rgb(role: Role) -> Rgb {
    let (light, dark_rgb) = pair(role);
    if dark() {
        dark_rgb
    } else {
        light
    }
}

/// What 16-colour terminals get: ANSI foreground codes.
fn basic(role: Role) -> u8 {
    match role {
        Role::Accent => 94,
        Role::Dim | Role::Faint | Role::Border => 90,
        Role::Link | Role::Code => 34,
        Role::Ok | Role::Add => 32,
        Role::Err | Role::Del => 31,
        Role::Warn => 33,
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Role {
    Accent,
    Dim,
    Faint,
    Border,
    Link,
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

pub fn border() -> Style {
    Style::role(Role::Border)
}

#[derive(Clone, PartialEq, Debug)]
pub struct Span {
    pub text: String,
    pub style: Style,
}

pub fn span(text: impl Into<String>, style: Style) -> Span {
    Span { text: text.into(), style }
}

#[cfg(test)]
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

    #[cfg(test)]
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

fn mix(t: f32) -> Rgb {
    let t = t.clamp(0.0, 1.0);
    let (from, to) = accent_run();
    let lerp = |a: u8, b: u8| (a as f32 + (b as f32 - a as f32) * t).round() as u8;
    (lerp(from.0, to.0), lerp(from.1, to.1), lerp(from.2, to.2))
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
        if let Some(Color::Role(Role::Dim | Role::Faint | Role::Border)) = style.fg {
            codes.push("2".into());
        }
    }
    if codes.is_empty() {
        String::new()
    } else {
        format!("\x1b[{}m", codes.join(";"))
    }
}

/// The line as the terminal draws it, ending with the attributes reset; runs that look the same share one code.
pub fn ansi(line: &Line) -> String {
    let mut out = String::new();
    let mut current = String::new();
    for s in &line.0 {
        let code = sgr(s.style);
        if code != current {
            if !current.is_empty() {
                out.push_str("\x1b[0m");
            }
            out.push_str(&code);
            current = code;
        }
        out.push_str(&s.text);
    }
    if !current.is_empty() {
        out.push_str("\x1b[0m");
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
        set_dark(false);
        assert_eq!(sgr(accent), "\x1b[38;2;78;110;242m");
        set_dark(true);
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
