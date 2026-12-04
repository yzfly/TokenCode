//! The interactive session: `tokencode` without -p. The conversation scrolls up in the terminal's own scrollback;
//! the input, what the model is doing and a footer with the model, the context bar and the cost stay at the bottom.

mod app;
mod commands;
mod editor;
mod inputs;
mod markdown;
mod screen;
mod style;
mod term;
mod thread;
mod width;
mod worker;

use crate::cli::RunArgs;
use crate::export::{self, Entry};
use crate::{cancel, session, settings};
use app::{picker_lines, App, Pick, Picker};
use serde_json::{json, Map, Value};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::Duration;
use style::{dim, Line, Style};

const REPLAY_STEPS: usize = 40;

static BACKGROUND: OnceLock<Option<bool>> = OnceLock::new();

/// Whether the terminal's background is dark, as it answered OSC 11 at the start (None: it did not).
pub fn background() -> Option<bool> {
    BACKGROUND.get().copied().flatten()
}

fn ask_background(raw: &term::Raw) -> Option<bool> {
    use std::io::Write;
    let mut out = std::io::stdout();
    let _ = out.write_all(b"\x1b]11;?\x1b\\");
    let _ = out.flush();
    let mut reply = Vec::new();
    let end = std::time::Instant::now() + Duration::from_millis(150);
    while std::time::Instant::now() < end && !(reply.ends_with(b"\x07") || reply.ends_with(b"\x1b\\")) {
        let got = raw.read(Some(end.saturating_duration_since(std::time::Instant::now())));
        if got.is_empty() {
            break;
        }
        reply.extend(got);
    }
    let text = String::from_utf8_lossy(&reply);
    let rgb = text.split("rgb:").nth(1)?;
    let parts: Vec<f64> = rgb
        .split(['/', '\x07', '\x1b'])
        .take(3)
        .filter_map(|h| u32::from_str_radix(h, 16).ok().map(|v| v as f64 / (16f64.powi(h.len() as i32) - 1.0)))
        .collect();
    if parts.len() < 3 {
        return None;
    }
    Some(0.2126 * parts[0] + 0.7152 * parts[1] + 0.0722 * parts[2] <= 0.5)
}

pub fn short_path(p: &Path) -> String {
    let home = crate::home::user_home().display().to_string();
    let s = p.display().to_string();
    match s.strip_prefix(&home) {
        Some(rest) if rest.is_empty() || rest.starts_with('/') => format!("~{rest}"),
        _ => s,
    }
}

pub fn host_of(url: &str) -> String {
    let rest = url.split("://").nth(1).unwrap_or(url);
    let host = rest.split('/').next().unwrap_or(rest);
    if host.is_empty() { "the server".into() } else { host.to_string() }
}

/// The first time in a folder: whether the person trusts what is in it (None: they backed out).
fn ask_trust(raw: &term::Raw, cwd: &Path) -> Option<bool> {
    let mut picker = Picker {
        title: "Do you trust the files in this folder?".into(),
        subtitle: format!("{}\nEither way, commands run with your permissions: TokenCode has no sandbox. Use a container for code you do not trust.", settings::project_key(cwd)),
        rows: vec![("Yes, I trust this folder".into(), "its AGENTS.md and project skills are loaded".into()), ("No".into(), "its AGENTS.md and project skills are left out".into())],
        at: 0,
        filter: String::new(),
        filterable: false,
        typed: None,
        action: Pick::Effort,
    };
    let mut screen = screen::Screen::default();
    let mut keys = term::Keys::default();
    let answer = loop {
        let (w, h) = term::size();
        let lines: Vec<Line> = std::iter::once(Line::new()).chain(picker_lines(&picker, w.saturating_sub(1), h)).map(|l| l.fit(w.saturating_sub(1))).collect();
        screen.paint(&[], &lines, None);
        let bytes = raw.read(None);
        keys.feed(&bytes);
        let mut done = None;
        while let Some(key) = keys.next(true) {
            match key {
                term::Key::Up | term::Key::Down | term::Key::Tab => picker.at = 1 - picker.at,
                term::Key::Enter => done = Some(Some(picker.at == 0)),
                term::Key::Esc | term::Key::Ctrl('c') | term::Key::Ctrl('d') => done = Some(None),
                _ => {}
            }
        }
        if let Some(d) = done {
            break d;
        }
    };
    screen.clear();
    if let Some(trusted) = answer {
        let _ = settings::set_trust(cwd, trusted);
    }
    answer
}

/// The welcome, then the conversation so far when the session is resumed.
fn start_screen(app: &mut App) {
    let cfg = &app.cfg;
    let mut about = vec![cfg.text_or("model", "?"), cfg.text_or("reasoning_effort", "None")];
    let provider = cfg.text_or("provider", "openai-responses");
    if provider != "openai-responses" {
        about.push(provider);
    }
    let env = if crate::auth::session_key_override().is_some() { crate::auth::SESSION_KEY_ENV.to_string() } else { cfg.text_or("api_key_env", "") };
    if !env.is_empty() && std::env::var(&env).is_ok_and(|v| !v.is_empty()) {
        about.push(format!("{env} in the environment"));
    }
    let workdir = cfg.text("workdir").map(PathBuf::from).unwrap_or_else(|| app.cwd.clone());
    app.thread.banner(crate::cli::VERSION, &about.join(" · "), &short_path(&workdir));
    if let Some(problem) = settings::credentials_problem(&app.cfg) {
        app.thread.notice(&problem, Style::role(style::Role::Warn));
    }
    if !app.resumed {
        return;
    }
    let entries: Vec<Entry> = export::timeline(&app.dir).into_iter().filter(|e| !matches!(e, Entry::Shared(_) | Entry::Refusal)).collect();
    let mut start = entries.len().saturating_sub(REPLAY_STEPS);
    while start < entries.len() && start > 0 && !matches!(entries[start], Entry::User { queued: false, .. }) {
        start += 1;
    }
    if start > 0 {
        app.thread.notice(&format!("… {start} earlier steps (/export saves the whole session)"), dim());
    }
    let mut open = false;
    for e in &entries[start..] {
        if matches!(e, Entry::User { queued: false, .. }) {
            if open {
                app.thread.close_turn(style::span("✓", Style::role(style::Role::Ok)), "Done", dim());
            }
            open = true;
        }
        if matches!(e, Entry::Interrupt) {
            open = false;
        }
        app.thread.replay(e);
    }
    if open {
        app.thread.close_turn(style::span("✓", Style::role(style::Role::Ok)), "Done", dim());
    }
    let calls = app.meta.get("turn").and_then(Value::as_i64).unwrap_or(0);
    let mut line = format!("Resumed · {calls} model calls so far · {} · {}", app.cfg.text_or("model", "?"), app.cfg.text_or("reasoning_effort", "None"));
    if let Some(level) = app.context_level() {
        line.push_str(&format!(" · {:.0}% context", level * 100.0));
    }
    if let Some(cost) = app.cost_text(false) {
        line.push_str(&format!(" · {cost}"));
    }
    app.thread.notice(&line, dim());
}

pub fn run(args: RunArgs, first: Option<String>) -> i32 {
    if !term::is_tty() {
        eprintln!("The interactive session needs a terminal; use `tokencode -p \"<task>\"` for scripts.");
        return 2;
    }
    let cwd = std::env::current_dir().unwrap_or_default();
    let mut overrides = Map::new();
    for (key, value) in [("model", &args.model), ("reasoning_effort", &args.effort), ("provider", &args.provider), ("api_base", &args.api_base), ("api_key_env", &args.api_key_env)] {
        if let Some(v) = value.as_ref().filter(|v| !v.is_empty()) {
            overrides.insert(key.into(), json!(v));
        }
    }
    let mut found: Option<PathBuf> = None;
    match args.resume.as_deref() {
        Some(id) if !id.is_empty() => match session::find(id) {
            Some(d) => found = Some(d),
            None => {
                eprintln!("No single session matches '{id}' (see `tokencode sessions list --all`).");
                return 2;
            }
        },
        resume => {
            if args.cont || resume.is_some() {
                match session::for_cwd(&cwd, false).first() {
                    Some(s) => found = Some(s.path.clone()),
                    None => eprintln!("No earlier session in this directory; starting a new one."),
                }
            }
        }
    }
    if let Some(d) = found.take() {
        found = Some(if args.fork {
            match session::fork(&d) {
                Ok(copy) => {
                    eprintln!("Forked {} into {}.", d.file_name().unwrap_or_default().to_string_lossy(), copy.file_name().unwrap_or_default().to_string_lossy());
                    copy
                }
                Err(e) => {
                    eprintln!("cannot fork {}: {e}", d.display());
                    return 1;
                }
            }
        } else {
            d
        });
    }
    let raw = match term::Raw::enter() {
        Ok(raw) => raw,
        Err(e) => {
            eprintln!("cannot set up the terminal: {e}");
            return 1;
        }
    };
    style::set_mode(style::detect());
    let theme = settings::load_settings().get("theme").and_then(Value::as_str).map(str::to_string);
    let asked = if style::mode() == style::Mode::None || matches!(theme.as_deref(), Some("light" | "dark")) { None } else { ask_background(&raw) };
    let _ = BACKGROUND.set(asked);
    style::set_dark(style::detect_dark(theme.as_deref(), asked));
    cancel::install_sigint();
    let resumed = found.is_some();
    let dir = match found {
        Some(d) => d,
        None => {
            if settings::trust(&cwd).is_none() && ask_trust(&raw, &cwd).is_none() {
                return 0;
            }
            match session::create(&cwd, true, &overrides, true) {
                Ok(d) => d,
                Err(e) => {
                    drop(raw);
                    eprintln!("{e}");
                    return 2;
                }
            }
        }
    };
    let mut app = App::new(raw, cwd, dir, overrides.clone(), first);
    if resumed {
        let bound: Vec<&str> = ["provider", "api_base", "api_key_env"].into_iter().filter(|k| overrides.contains_key(*k)).collect();
        if !bound.is_empty() {
            let flags: Vec<String> = bound.iter().map(|k| format!("--{}", k.replace('_', "-"))).collect();
            app.thread.notice(&format!("Ignored for a resumed session: {}.", flags.join(", ")), dim());
        }
        let kept: Map<String, Value> = overrides.into_iter().filter(|(k, _)| !bound.contains(&k.as_str())).collect();
        if !kept.is_empty() {
            app.worker.send(worker::Cmd::Override(kept.clone()));
            app.resume_overrides = kept;
        }
    }
    app.run()
}
