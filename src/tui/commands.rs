//! The slash commands, as FreeHand's interactive session has them, and the person's own commands (usercommands.rs)
//! whose text is the message. A command this port does not have says so instead of pretending.

use super::app::{App, Choice, Pick, Picker};
use super::style::{accent, dim, span, Line, Role, Style};
use super::thread::Thinking;
use super::width::{fit, pad};
use super::worker::Cmd;
use crate::config::{number, truthy};
use crate::{session, settings, usercommands};
use serde_json::{json, Map, Value};
use std::path::PathBuf;

const EFFORTS: [&str; 5] = ["low", "medium", "high", "xhigh", "max"];
pub const NEEDS_ARG: [&str; 1] = ["/rename"];
const ALIASES: [(&str, &str); 3] = [("/exit", "/quit"), ("/clear", "/new"), ("/branch", "/fork")];
const BUSY_OK: [&str; 9] = ["/help", "/status", "/usage", "/thinking", "/theme", "/skills", "/copy", "/quit", "/export"];
const NOT_PORTED: &str = "is not part of tokencode yet";

pub const GROUPS: [(&str, &[(&str, &str)]); 4] = [
    (
        "Conversation",
        &[
            ("/diff", "file changes since your last message (not part of tokencode yet)"),
            ("/undo", "put the files back as they were before your last message (not part of tokencode yet)"),
            ("/copy", "copy the model's last reply (/copy 2: the one before it; /copy code: a code block in it)"),
            ("/fork", "copy this conversation into a new session and go on there (also /branch)"),
            ("/context", "open the model's editable transcript in $EDITOR"),
            ("/thinking", "show the model's reasoning summaries (full) or leave them out"),
            ("/export", "save this session as a web page (or Markdown: /export notes.md)"),
        ],
    ),
    (
        "Session",
        &[
            ("/new", "start a new session in this directory (also /clear)"),
            ("/resume", "switch to an earlier session in this directory"),
            ("/rename", "give this session a title"),
            ("/status", "model, credentials, context and cost of this session"),
            ("/quit", "leave (Ctrl-D also works)"),
        ],
    ),
    (
        "Model",
        &[
            ("/model", "switch the model"),
            ("/effort", "reasoning effort: low, medium, high, xhigh or max"),
            ("/usage", "this session's tokens and cost"),
        ],
    ),
    (
        "Setup",
        &[
            ("/login", "sign in or save an API key (run `tokencode login` for now)"),
            ("/logout", "remove a sign-in or a saved key (run `tokencode logout` for now)"),
            ("/mcp", "your MCP servers"),
            ("/skills", "the skills a new session here is told about"),
            ("/theme", "dark or light colours, or auto (the terminal's)"),
            ("/help", "commands and keys"),
        ],
    ),
];

fn builtins() -> Vec<(&'static str, &'static str)> {
    GROUPS.iter().flat_map(|(_, g)| g.iter().copied()).collect()
}

fn taken() -> Vec<&'static str> {
    builtins().into_iter().map(|(n, _)| n).chain(ALIASES.iter().map(|(a, _)| *a)).collect()
}

fn trusted(app: &App) -> bool {
    app.cfg.get("project_instructions") != &Value::Bool(false)
}

/// The `/` menu: TokenCode's commands, then the ones that are messages (yours, the project's, skills, /init, /review).
pub fn menu(app: &App) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = builtins().into_iter().map(|(n, d)| (n.to_string(), d.to_string())).collect();
    for c in usercommands::available(&app.cwd, trusted(app), &taken()) {
        let skill = if c.kind == usercommands::Kind::Skill { " (skill)" } else { "" };
        out.push((format!("/{}", c.name), format!("{}{skill}", c.description)));
    }
    out
}

/// A command of the person's own (or a skill, /init, /review): the message it stands for.
pub fn user_command(app: &App, text: &str) -> Option<String> {
    let cmd = text.split_whitespace().next()?;
    if !cmd.starts_with('/') {
        return None;
    }
    usercommands::expand(&app.cwd, text, trusted(app), &taken())
}

fn valid_name(cmd: &str) -> bool {
    let rest = &cmd[1..];
    !rest.is_empty() && rest.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '-')
}

fn say(app: &mut App, text: &str) {
    app.thread.say(text, Style::PLAIN);
}

fn note(app: &mut App, text: &str) {
    app.thread.say(text, dim());
}

fn warn(app: &mut App, text: &str) {
    app.thread.say(text, Style::role(Role::Warn));
}

/// Runs `text` when it is one of TokenCode's commands (Some); None when it is a message for the model.
pub fn run(app: &mut App, text: &str) -> Option<()> {
    let mut cmd = text.split_whitespace().next().unwrap_or_default().to_string();
    let mut text = text.to_string();
    if let Some((_, to)) = ALIASES.iter().find(|(a, _)| *a == cmd) {
        text = format!("{to}{}", &text[cmd.len()..]);
        cmd = to.to_string();
    }
    let known = builtins().iter().any(|(n, _)| *n == cmd);
    if !known {
        if user_command(app, &text).is_some() || !valid_name(&cmd) {
            return None;
        }
        app.thread.command(&text);
        let names: Vec<String> = app.commands.iter().map(|(n, _)| n.clone()).collect();
        let near = names.iter().find(|n| n.starts_with(&cmd[..cmd.len().min(3)])).cloned();
        let meant = near.map(|n| format!(" Did you mean {n}?")).unwrap_or_default();
        warn(app, &format!("No command {cmd}.{meant} /help lists them; a space first sends it to the model."));
        app.editor.set(&text);
        return Some(());
    }
    app.thread.command(&text);
    if app.busy && !BUSY_OK.contains(&cmd.as_str()) {
        note(app, &format!("{cmd} runs once the model is done; it is back in the input (esc stops the model)"));
        app.editor.set(&text);
        return Some(());
    }
    let arg = text[cmd.len()..].trim().to_string();
    match cmd.as_str() {
        "/quit" if app.busy => app.stop_and_quit(),
        "/quit" => app.quit = true,
        "/help" => help(app),
        "/model" => model(app, &arg),
        "/effort" => effort(app, &arg),
        "/thinking" => thinking(app, &arg),
        "/theme" => theme(app, &arg),
        "/status" => status(app),
        "/usage" => usage(app),
        "/new" => {
            let mut overrides = app.overrides.clone();
            overrides.insert("project_instructions".into(), json!(trusted(app)));
            match session::create(&app.cwd, true, &overrides, true) {
                Ok(d) => switch(app, d, "New session"),
                Err(e) => app.thread.say(&e, Style::role(Role::Err)),
            }
        }
        "/fork" => {
            if app.meta.get("model_calls").and_then(number).unwrap_or(0.0) == 0.0 && !app.resumed {
                note(app, "Nothing to fork yet: send a message first.");
            } else {
                let before = app.dir.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                match session::fork(&app.dir) {
                    Ok(d) => switch(app, d, &format!("Forked from {before}, which is kept as it was (/resume or tokencode --resume {before}) ·")),
                    Err(e) => app.thread.say(&e, Style::role(Role::Err)),
                }
            }
        }
        "/resume" => resume(app),
        "/rename" => {
            if arg.is_empty() {
                note(app, "Usage: /rename <title>");
            } else {
                match session::set_title(&app.dir, &arg) {
                    Ok(()) => note(app, &format!("Renamed: {arg}")),
                    Err(e) => app.thread.say(&e, Style::role(Role::Err)),
                }
            }
        }
        "/export" => export(app, &arg),
        "/copy" => copy(app, &arg),
        "/context" => context(app),
        "/skills" => {
            let found = crate::skills::skills(&app.cwd, trusted(app));
            if found.is_empty() {
                note(app, "No skills: `tokencode skills` says where they go.");
            }
            let w = found.iter().map(|s| s.name.chars().count()).max().unwrap_or(0) + 2;
            let lines = found.iter().map(|s| Line::from(vec![span(format!("   {}", pad(&s.name, w)), accent()), span(fit(&s.description, app.width.saturating_sub(w + 6)), dim())])).collect();
            app.thread.lines(lines);
        }
        "/mcp" => {
            let found = crate::mcp::servers(&settings::load_settings());
            if found.is_empty() {
                note(app, "No MCP servers: `tokencode mcp add NAME -- COMMAND` adds one.");
            }
            for (name, spec) in found {
                let line = Line::from(vec![span(format!("   {name}  "), accent()), span(crate::mcp::describe(&spec), dim())]);
                app.thread.lines(vec![line]);
            }
            if !arg.is_empty() {
                note(app, &format!("`tokencode mcp tools {arg}` lists a server's tools."));
            }
        }
        "/login" | "/logout" => note(app, &format!("{cmd} {NOT_PORTED} inside the session: run `tokencode {}` in another terminal; this session picks it up at its next message.", &cmd[1..])),
        "/diff" | "/undo" => note(app, &format!("{cmd} {NOT_PORTED}: it needs FreeHand's file snapshots. `git diff` in a shell (!git diff) shows uncommitted changes.")),
        _ => {}
    }
    Some(())
}

fn switch(app: &mut App, dir: PathBuf, said: &str) {
    let name = dir.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    note(app, &format!("{said} {name}"));
    let rule = Line::text("─".repeat(app.width.saturating_sub(2).max(10)), super::style::border());
    app.thread.lines(vec![Line::new(), rule]);
    app.pastes.clear();
    app.opened = false;
    app.worker.send(Cmd::Open(dir));
}

fn help(app: &mut App) {
    let mut lines = vec![];
    let w = 12;
    for (n, (title, group)) in GROUPS.iter().enumerate() {
        if n > 0 {
            lines.push(Line::new());
        }
        lines.push(Line::text(format!("   {title}"), Style::PLAIN.bold()));
        for (name, about) in group.iter() {
            lines.push(Line::from(vec![span(format!("     {}", pad(name, w)), accent()), span(fit(about, app.width.saturating_sub(w + 8)), dim())]));
        }
    }
    lines.push(Line::new());
    lines.push(Line::text("   Keys", Style::PLAIN.bold()));
    for (k, d) in super::app::SHORTCUTS {
        lines.push(Line::from(vec![span(format!("     {}", pad(k, w)), accent()), span(d, dim())]));
    }
    app.thread.lines(lines);
}

/// Saves a choice as the default for new sessions too, unless this session belongs to another connection.
fn save_default(app: &App, key: &str, value: &Value) {
    let data = settings::load_settings();
    let active = data.get("active_connection").filter(|v| truthy(v));
    if active.is_some() && app.cfg.get("connection_id") != active.unwrap_or(&Value::Null) {
        return;
    }
    if app.cfg.get("gateway") != data.get("gateway").unwrap_or(&Value::Null) {
        return;
    }
    let same = |k: &str, default: &str| {
        let mine = app.cfg.text_or(k, default);
        let theirs = data.get(k).and_then(Value::as_str).unwrap_or(default).to_string();
        mine.trim_end_matches('/') == theirs.trim_end_matches('/')
    };
    if app.cfg.get("gateway").is_null() && !same("provider", "openai-responses") {
        return;
    }
    let _ = settings::save_setting(key, value.clone());
}

fn set_config(app: &mut App, changes: Map<String, Value>) {
    app.cfg.update(&changes);
    app.worker.send(Cmd::Config(changes));
}

pub fn models(app: &App) -> Vec<String> {
    let cache = settings::models_cache();
    let mut found: Vec<String> = cache.get("models").and_then(Value::as_object).map(|m| m.keys().cloned().collect()).unwrap_or_default();
    found.sort();
    let current = app.cfg.text_or("model", "");
    if !current.is_empty() && !found.contains(&current) {
        found.insert(0, current);
    }
    found
}

pub fn model_picker(app: &mut App) {
    let found = models(app);
    let current = app.cfg.text_or("model", "");
    let rows = found.iter().map(|m| (m.clone(), if *m == current { "current".into() } else { String::new() })).collect();
    let at = found.iter().position(|m| *m == current).unwrap_or(0);
    app.open_picker("Model", "Used for this session and new ones · type a name the list does not have to use it", rows, at, true, Pick::Model(found));
    if let Some(p) = app.picker.as_mut() {
        p.typed = Some("Use “{}”".into());
    }
}

fn switch_model(app: &mut App, name: &str) {
    if name.is_empty() || app.cfg.text("model") == Some(name) {
        say(app, &format!("Model: {}", app.cfg.text_or("model", "?")));
        return;
    }
    let mut changes = Map::new();
    changes.insert("model".into(), json!(name));
    let mut with = app.cfg.0.clone();
    with.insert("model".into(), json!(name));
    changes.extend(settings::model_changes(&with, name));
    if let Some(gw) = app.cfg.get("gateway").as_object() {
        let route = settings::gateway_route(name, gw);
        if route.get("provider").and_then(Value::as_str).is_some_and(|p| p != app.cfg.text_or("provider", "openai-responses")) {
            warn(app, "That model takes another API; switching the API of a running session is not part of tokencode yet. /new starts a session with it.");
            return;
        }
        changes.extend(route);
    }
    save_default(app, "model", &json!(name));
    if app.overrides.contains_key("model") {
        app.overrides.insert("model".into(), json!(name));
    }
    set_config(app, changes);
    say(app, &format!("Model: {name}"));
}

fn model(app: &mut App, arg: &str) {
    if arg.is_empty() {
        model_picker(app);
    } else {
        switch_model(app, arg);
    }
}

fn effort(app: &mut App, arg: &str) {
    if arg.is_empty() {
        let current = app.cfg.text_or("reasoning_effort", "");
        let rows = EFFORTS.iter().map(|e| (e.to_string(), if *e == current { "current".into() } else { String::new() })).collect();
        let at = EFFORTS.iter().position(|e| *e == current).unwrap_or(2);
        app.open_picker("Reasoning effort", "", rows, at, false, Pick::Effort);
        return;
    }
    if !EFFORTS.contains(&arg) {
        app.thread.say(&format!("effort must be one of {}", EFFORTS.join(", ")), Style::role(Role::Err));
        return;
    }
    save_default(app, "reasoning_effort", &json!(arg));
    if app.overrides.contains_key("reasoning_effort") {
        app.overrides.insert("reasoning_effort".into(), json!(arg));
    }
    let mut changes = Map::new();
    changes.insert("reasoning_effort".into(), json!(arg));
    set_config(app, changes);
    say(app, &format!("Reasoning effort: {arg}"));
}

fn thinking(app: &mut App, arg: &str) {
    if arg.is_empty() {
        let about = [("titles", "not in the conversation (the default)"), ("full", "each step's whole summary in the conversation"), ("off", "nothing anywhere")];
        let rows = about.iter().map(|(m, d)| (m.to_string(), d.to_string())).collect();
        let at = ["titles", "full", "off"].iter().position(|m| *m == app.thread.thinking.name()).unwrap_or(0);
        app.open_picker("Reasoning summaries", "", rows, at, false, Pick::Thinking);
        return;
    }
    match Thinking::parse(arg) {
        Some(t) => {
            app.thread.thinking = t;
            let _ = settings::save_setting("show_thinking", json!(arg));
            say(app, &format!("Reasoning summaries: {arg} (the full text is always kept in the transcript)"));
        }
        None => app.thread.say("use one of: titles, full, off", Style::role(Role::Err)),
    }
}

fn theme(app: &mut App, arg: &str) {
    match arg {
        "light" | "dark" | "auto" => {
            let _ = settings::save_setting("theme", json!(arg));
            let dark = super::style::detect_dark(Some(arg), super::background());
            super::style::set_dark(dark);
            say(app, &format!("Theme: {arg}"));
        }
        "" => {
            let current = settings::load_settings().get("theme").and_then(Value::as_str).unwrap_or("auto").to_string();
            say(app, &format!("Theme: {current} · /theme light, /theme dark or /theme auto"));
        }
        _ => app.thread.say("/theme takes one of: auto, dark, light", Style::role(Role::Err)),
    }
}

fn int(app: &App, key: &str) -> i64 {
    app.meta.get(key).and_then(number).unwrap_or(0.0) as i64
}

fn status(app: &mut App) {
    let window = app.cfg.number("context_window").unwrap_or(0.0) as i64;
    let used = int(app, "last_context_tokens");
    let input = int(app, "input_tokens");
    let cached = if input > 0 { format!(" ({:.0}% cached)", 100.0 * int(app, "cached_tokens") as f64 / input as f64) } else { String::new() };
    let cost = app.cost_text(true).map(|c| format!(" · {c}")).unwrap_or_default();
    let context = if window > 0 { format!("{} tokens of {} ({:.0}%)", crate::pyjson::commas(used), crate::pyjson::commas(window), 100.0 * used as f64 / window as f64) } else { format!("{} tokens", crate::pyjson::commas(used)) };
    let servers = crate::mcp::servers(&settings::load_settings()).len();
    let skills = crate::skills::skills(&app.cwd, trusted(app)).len();
    let key_env = if crate::auth::session_key_override().is_some() { crate::auth::SESSION_KEY_ENV.to_string() } else { app.cfg.text_or("api_key_env", "") };
    let credentials = match settings::credentials_problem(&app.cfg) {
        Some(p) => p,
        None if !key_env.is_empty() && std::env::var(&key_env).is_ok_and(|v| !v.is_empty()) => format!("{key_env} in the environment"),
        None => "ready".into(),
    };
    let rows = [
        ("Model", format!("{} · {} · {}", app.cfg.text_or("model", "?"), app.cfg.text_or("reasoning_effort", "None"), app.cfg.text_or("provider", "openai-responses"))),
        ("Credentials", credentials),
        ("Context", context),
        ("This session", format!("model calls {} · tool calls {} · context edits {}", int(app, "model_calls"), int(app, "tool_calls"), int(app, "transcript_edits"))),
        ("Tokens", format!("in {}{cached} · out {}{cost}", crate::pyjson::commas(input), crate::pyjson::commas(int(app, "output_tokens")))),
        ("Extras", format!("{servers} MCP server{} (/mcp) · {skills} skill{} (/skills)", if servers != 1 { "s" } else { "" }, if skills != 1 { "s" } else { "" })),
        ("Session", super::short_path(&app.dir)),
    ];
    let lines = rows.iter().map(|(k, v)| Line::from(vec![span(format!("   {}", pad(k, 14)), dim()), span(v.clone(), Style::PLAIN)])).collect();
    app.thread.lines(lines);
}

fn usage(app: &mut App) {
    let calls = int(app, "model_calls");
    let input = int(app, "input_tokens");
    let cached = if input > 0 { format!(" ({:.0}% cached)", 100.0 * int(app, "cached_tokens") as f64 / input as f64) } else { String::new() };
    let cost = app.cost_text(true).map(|c| format!(" · {c}")).unwrap_or_default();
    say(app, &format!("This session: {calls} model call{} · in {}{cached} · out {}{cost}", if calls != 1 { "s" } else { "" }, crate::pyjson::commas(input), crate::pyjson::commas(int(app, "output_tokens"))));
}

fn export(app: &mut App, arg: &str) {
    let name = app.dir.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let target = if arg.is_empty() {
        app.cwd.join(format!("tokencode-{name}.html"))
    } else {
        let p = PathBuf::from(arg.replacen('~', &crate::home::user_home().display().to_string(), 1));
        if p.is_absolute() { p } else { app.cwd.join(p) }
    };
    let markdown = target.extension().is_some_and(|e| e.eq_ignore_ascii_case("md") || e.eq_ignore_ascii_case("markdown"));
    let text = if markdown { crate::export::export_markdown(&app.dir) } else { crate::export::export_html(&app.dir) };
    match std::fs::write(&target, text) {
        Ok(()) => say(app, &format!("Saved {}", super::short_path(&target))),
        Err(e) => app.thread.say(&format!("/export failed, {e}: {}", target.display()), Style::role(Role::Err)),
    }
}

fn replies(app: &App) -> Vec<String> {
    crate::export::timeline(&app.dir)
        .into_iter()
        .filter_map(|e| match e {
            crate::export::Entry::Assistant { text } if !text.trim().is_empty() => Some(text),
            crate::export::Entry::Finish { summary, .. } if !summary.trim().is_empty() => Some(summary),
            _ => None,
        })
        .collect()
}

fn copy(app: &mut App, arg: &str) {
    let all = replies(app);
    let (nth, code) = match arg {
        "code" => (1, true),
        a => (a.parse::<usize>().unwrap_or(1).max(1), false),
    };
    let Some(reply) = all.iter().rev().nth(nth - 1).cloned() else {
        note(app, "No reply to copy yet.");
        return;
    };
    let text = if code {
        let mut blocks = vec![];
        let mut cur: Option<String> = None;
        for line in reply.lines() {
            if line.trim_start().starts_with("```") {
                match cur.take() {
                    Some(b) => blocks.push(b),
                    None => cur = Some(String::new()),
                }
            } else if let Some(b) = cur.as_mut() {
                b.push_str(line);
                b.push('\n');
            }
        }
        match blocks.pop() {
            Some(b) => b,
            None => {
                note(app, "The last reply has no code block.");
                return;
            }
        }
    } else {
        reply
    };
    use base64::Engine;
    let encoded = base64::engine::general_purpose::STANDARD.encode(text.as_bytes());
    print!("\x1b]52;c;{encoded}\x07");
    note(app, &format!("Copied {} characters (through the terminal's clipboard, where it allows that)", text.chars().count()));
}

fn context(app: &mut App) {
    let path = app.dir.join("transcript.json");
    let before = std::fs::read(&path).unwrap_or_default();
    let editor = std::env::var("VISUAL").or_else(|_| std::env::var("EDITOR")).unwrap_or_else(|_| "vi".into());
    let ran = app.hand_over(|| std::process::Command::new("sh").arg("-c").arg(format!("{editor} \"$1\"")).arg("sh").arg(&path).status());
    if ran.is_err() {
        app.thread.say(&format!("/context failed: cannot run {editor}"), Style::role(Role::Err));
    } else if std::fs::read(&path).unwrap_or_default() == before {
        note(app, "The context is unchanged.");
    } else {
        note(app, "Your edits are sent with the next message (an invalid edit is reported and ignored).");
    }
}

fn ago(ts: f64) -> String {
    let s = (crate::home::now() - ts).max(0.0) as i64;
    match s {
        s if s < 60 => "just now".into(),
        s if s < 3600 => format!("{}m ago", s / 60),
        s if s < 86400 => format!("{}h ago", s / 3600),
        s if s < 2 * 86400 => "yesterday".into(),
        s if s < 30 * 86400 => format!("{}d ago", s / 86400),
        _ => crate::home::local_time(ts).date(),
    }
}

fn resume(app: &mut App) {
    let found: Vec<session::SessionInfo> = session::for_cwd(&app.cwd, false).into_iter().filter(|s| s.path != app.dir).collect();
    if found.is_empty() {
        note(app, "No earlier sessions in this folder (`tokencode sessions --all` lists every folder's).");
        return;
    }
    let rows = found
        .iter()
        .map(|s| {
            let m = &s.meta;
            let cost = m["cost_usd"].as_f64().unwrap_or(0.0);
            let cost = if m.get("cost_known").map_or(true, truthy) && cost >= 0.01 { format!(" · ${cost:.2}") } else { String::new() };
            let title = if s.title.is_empty() { "(no title)".to_string() } else { s.title.clone() };
            (title, format!("{} · {} call{}{cost}", ago(s.updated), s.turns, if s.turns != 1 { "s" } else { "" }))
        })
        .collect();
    let paths = found.iter().map(|s| s.path.clone()).collect();
    app.open_picker("Resume a session", "", rows, 0, true, Pick::Resume(paths));
}

/// What a picker's choice does.
pub fn picked(app: &mut App, picker: Picker, choice: Choice) {
    match (picker.action, choice) {
        (Pick::Model(found), Choice::Row(i)) => switch_model(app, &found[i]),
        (Pick::Model(_), Choice::Typed(name)) => switch_model(app, &name),
        (Pick::Effort, Choice::Row(i)) => effort(app, EFFORTS[i]),
        (Pick::Thinking, Choice::Row(i)) => thinking(app, ["titles", "full", "off"][i]),
        (Pick::Resume(paths), Choice::Row(i)) => switch(app, paths[i].clone(), "Resumed"),
        (Pick::History(sent), Choice::Row(i)) => {
            app.editor.set(&sent[i]);
        }
        _ => {}
    }
}
