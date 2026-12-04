//! A session's history from its journal (`log/journal.jsonl`): the Markdown and HTML exports of `tokencode sessions export`.
//!
//! The journal records everything that happened, including what the model later cut from its own context. Attached
//! images are stored in the session's `images/` directory in the order they were sent.
use crate::config::{int_of, truthy};
use crate::{config, home, pyjson};
use base64::Engine;
use crate::markdown;
use crate::session;
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

const MAX_OUTPUT_LINES: usize = 400;
/// Before 0.1 the journal kept this many characters of a reply, and this many of a tool call's JSON.
const OLD_TEXT_CUT: usize = 4000;
const OLD_ARGS_CUT: usize = 3000;

/// Python's `str.splitlines`.
pub fn splitlines(text: &str) -> Vec<&str> {
    let mut lines = vec![];
    let mut start = 0;
    let mut chars = text.char_indices().peekable();
    while let Some((i, c)) = chars.next() {
        if !matches!(c, '\n' | '\r' | '\u{b}' | '\u{c}' | '\u{1c}' | '\u{1d}' | '\u{1e}' | '\u{85}' | '\u{2028}' | '\u{2029}') {
            continue;
        }
        lines.push(&text[start..i]);
        start = i + c.len_utf8();
        if c == '\r' && chars.peek().is_some_and(|(_, n)| *n == '\n') {
            chars.next();
            start += 1;
        }
    }
    if start < text.len() {
        lines.push(&text[start..]);
    }
    lines
}

fn read_lossy(path: &Path) -> Option<String> {
    fs::read(path).ok().map(|b| String::from_utf8_lossy(&b).into_owned())
}

pub fn journal(dir: &Path) -> Vec<Value> {
    let text = read_lossy(&dir.join("log").join("journal.jsonl")).unwrap_or_default();
    splitlines(&text).into_iter().filter_map(|l| serde_json::from_str(l).ok()).collect()
}

fn char_prefix(text: &str, n: usize) -> &str {
    text.char_indices().nth(n).map_or(text, |(i, _)| &text[..i])
}

/// A tool call's arguments from the journal. Before 0.1 the journal kept only the first 3000 characters of their JSON;
/// such a call is found whole in transcript.json when it is still there (`known`), otherwise its first string value is
/// read as far as it goes (`_partial`).
pub fn call_args(raw: &str, known: &HashMap<String, Value>) -> Map<String, Value> {
    let source = if raw.is_empty() { "{}" } else { raw };
    if let Ok(parsed) = serde_json::from_str::<Value>(source) {
        return parsed.as_object().cloned().unwrap_or_default();
    }
    if let Some(args) = known.get(raw) {
        return args.as_object().cloned().unwrap_or_default();
    }
    if let Some(rest) = raw.strip_prefix("{\"") {
        let name: String = rest.chars().take_while(|c| c.is_alphanumeric() || *c == '_').collect();
        if let Some(body) = rest[name.len()..].strip_prefix("\": \"").filter(|_| !name.is_empty()) {
            let total = body.chars().count();
            for cut in 0..8 {
                let Some(keep) = total.checked_sub(cut) else { break };
                if let Ok(value) = serde_json::from_str::<String>(&format!("\"{}\"", char_prefix(body, keep))) {
                    let mut args = Map::new();
                    args.insert(name.clone(), json!(value));
                    args.insert("_partial".into(), json!(true));
                    return args;
                }
            }
        }
    }
    let mut args = Map::new();
    args.insert("_truncated".into(), json!(raw));
    args
}

/// A message as the person wrote it: without the project context FreeHand put before the first one.
pub fn user_text(text: &str) -> String {
    match text.strip_prefix("<context>") {
        Some(after) => after.split_once("</context>").map_or("", |(_, rest)| rest).trim().to_string(),
        None => text.trim().to_string(),
    }
}

/// Tool calls and replies still in transcript.json, keyed the way the old journal cut them, to restore them.
pub fn known_calls(dir: &Path) -> HashMap<String, Value> {
    let mut out = HashMap::new();
    let Some(data) = home::read_json(&dir.join("transcript.json")) else { return out };
    let items = if data.is_object() { &data["items"] } else { &data };
    for item in items.as_array().into_iter().flatten() {
        if item["role"] == "assistant" {
            if let Some(content) = item["content"].as_array() {
                let text: String = content.iter().filter(|c| c.is_object()).map(|c| pystr_or_empty(&c["text"])).collect();
                if text.chars().count() > OLD_TEXT_CUT {
                    out.insert(format!("text:{}", char_prefix(&text, OLD_TEXT_CUT)), json!(text));
                }
            }
        }
        if let Some(Ok(args)) = item["arguments"].as_str().map(serde_json::from_str::<Value>) {
            if args.is_object() {
                out.insert(char_prefix(&pyjson::default(&args), OLD_ARGS_CUT).to_string(), args);
            }
        }
    }
    out
}

fn pystr_or_empty(v: &Value) -> String {
    if truthy(v) { pystr(v) } else { String::new() }
}

/// Python's `str(value)` for the JSON values the journal holds.
pub fn pystr(v: &Value) -> String {
    match v {
        Value::Null => "None".to_string(),
        Value::Bool(true) => "True".to_string(),
        Value::Bool(false) => "False".to_string(),
        Value::String(s) => s.clone(),
        Value::Number(_) => pyjson::default(v),
        other => pyjson::default(other),
    }
}

pub struct ToolEntry {
    pub kind: String,
    pub args: Map<String, Value>,
    pub result: Option<Value>,
}

pub enum Entry {
    User { text: String, queued: bool, images: usize },
    Shared(String),
    Assistant { text: String },
    Tool(ToolEntry),
    Finish { summary: String, partial: bool },
    Edit(Value),
    Compaction(Value),
    Interrupt,
    Refusal,
}

fn is_user_start(e: &Entry) -> bool {
    matches!(e, Entry::User { queued: false, .. })
}

/// What happened, in order. A rewind (Esc Esc) takes back everything from the message it went back before.
pub fn timeline(dir: &Path) -> Vec<Entry> {
    enum Raw {
        Entry(Entry),
        Rewind(usize),
    }
    let known = known_calls(dir);
    let mut raw: Vec<Raw> = vec![];
    let mut pending: Option<ToolEntry> = None;
    let flush = |pending: &mut Option<ToolEntry>, raw: &mut Vec<Raw>| {
        if let Some(entry) = pending.take() {
            raw.push(Raw::Entry(Entry::Tool(entry)));
        }
    };
    for ev in journal(dir) {
        let kind = ev["kind"].as_str().unwrap_or("");
        if matches!(kind, "user" | "interrupt" | "assistant" | "rewind") {
            flush(&mut pending, &mut raw);
        }
        match kind {
            "user" => {
                let text = pystr(&ev["text"]);
                let text = if ev["text"].is_null() { String::new() } else { text };
                raw.push(Raw::Entry(if truthy(&ev["context_only"]) {
                    Entry::Shared(text)
                } else {
                    Entry::User { text: user_text(&text), queued: truthy(&ev["queued"]), images: int_of(&ev["images"]).max(0) as usize }
                }));
            }
            "assistant" => {
                let text = if ev["text"].is_null() { String::new() } else { pystr(&ev["text"]) };
                let whole = (text.chars().count() == OLD_TEXT_CUT).then(|| known.get(&format!("text:{text}")).and_then(Value::as_str).map(str::to_string)).flatten();
                raw.push(Raw::Entry(Entry::Assistant { text: whole.unwrap_or(text) }));
            }
            "tool_call" => {
                flush(&mut pending, &mut raw);
                let args = call_args(ev["args"].as_str().unwrap_or(""), &known);
                if ev["tool"] == "finish" {
                    let summary = args.get("summary").map(pystr).unwrap_or_default();
                    raw.push(Raw::Entry(Entry::Finish { summary, partial: args.get("_partial").is_some_and(truthy) }));
                } else {
                    pending = Some(ToolEntry { kind: pystr(&ev["tool"]), args, result: None });
                }
            }
            "tool_result" => {
                if let Some(entry) = pending.as_mut().filter(|p| Value::String(p.kind.clone()) == ev["tool"]) {
                    entry.result = Some(ev.clone());
                    flush(&mut pending, &mut raw);
                }
            }
            "transcript_edit" => raw.push(Raw::Entry(Entry::Edit(json!({
                "you": ev["when"] == "between turns",
                "before": ev["items_before"], "after": ev["items_after"],
                "tokens_before": ev["tokens_before"], "tokens_after_est": ev["tokens_after_est"],
                "images_before": ev["images_before"], "images_after": ev["images_after"], "viewed": ev["viewed"],
            })))),
            "compaction" | "compaction_failed" => raw.push(Raw::Entry(Entry::Compaction(json!({
                "tokens_before": ev["tokens_before"], "estimated_tokens_after": ev["estimated_tokens_after"], "error": ev["error"],
            })))),
            "interrupt" => raw.push(Raw::Entry(Entry::Interrupt)),
            "rewind" => raw.push(Raw::Rewind(int_of(&ev["users"]).max(0) as usize)),
            "refusal" => raw.push(Raw::Entry(Entry::Refusal)),
            _ => {}
        }
    }
    flush(&mut pending, &mut raw);
    let mut out: Vec<Entry> = vec![];
    for item in raw {
        match item {
            Raw::Entry(e) => out.push(e),
            Raw::Rewind(n) => {
                let starts: Vec<usize> = out.iter().enumerate().filter(|(_, e)| is_user_start(e)).map(|(i, _)| i).collect();
                out.truncate(starts.get(n).copied().unwrap_or(out.len()));
            }
        }
    }
    out
}

/// The command's full output from its output file, without the `$ command` line the file starts with.
pub fn bash_output(entry: &ToolEntry) -> String {
    let Some(result) = &entry.result else { return String::new() };
    let Some(text) = read_lossy(Path::new(&pystr(&result["output"]))) else { return String::new() };
    match entry.args.get("command").and_then(Value::as_str).map(|c| format!("$ {c}\n")) {
        Some(prefix) if text.starts_with(&prefix) => text[prefix.len()..].to_string(),
        _ => text.split_once('\n').map_or(text.clone(), |(_, rest)| rest.to_string()),
    }
}

fn stored_images(dir: &Path) -> Vec<PathBuf> {
    let mut found: Vec<PathBuf> = fs::read_dir(dir.join("images")).into_iter().flatten().flatten().map(|e| e.path()).collect();
    found.sort();
    found
}

pub fn image_mime(data: &[u8]) -> &'static str {
    if data.starts_with(b"\x89PNG\r\n\x1a\n") {
        "image/png"
    } else if data.starts_with(b"\xff\xd8\xff") {
        "image/jpeg"
    } else if data.starts_with(b"GIF87a") || data.starts_with(b"GIF89a") {
        "image/gif"
    } else if data.len() >= 12 && &data[..4] == b"RIFF" && &data[8..12] == b"WEBP" {
        "image/webp"
    } else {
        ""
    }
}

/// Python's `html.escape`.
fn esc(text: &str) -> String {
    markdown::escape(text).replace('\'', "&#x27;")
}

fn img(path: &Path) -> String {
    let Ok(data) = fs::read(path) else { return String::new() };
    let mime = image_mime(&data);
    if mime.is_empty() || data.len() > 8_000_000 {
        return String::new();
    }
    let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    format!("<img class=\"att\" alt=\"{}\" src=\"data:{mime};base64,{}\">", esc(&name), base64::engine::general_purpose::STANDARD.encode(&data))
}

fn tool_block(class: &str, name: &str, arg: &str, side: &str, body: &str) -> String {
    format!(
        "<details class=\"tool {class}\"><summary><span class=\"dot\">●</span><span class=\"name\">{}</span><span class=\"arg\">{}</span><span class=\"side\">{}</span></summary><div class=\"body\">{body}</div></details>",
        esc(name),
        esc(arg),
        esc(side)
    )
}

fn diff_block(patch: &str) -> String {
    let rows: String = splitlines(patch)
        .into_iter()
        .filter(|l| *l != "*** Begin Patch" && *l != "*** End Patch")
        .map(|line| {
            let class = if line.starts_with("***") || line.starts_with("@@") {
                "f"
            } else if line.starts_with('+') {
                "a"
            } else if line.starts_with('-') {
                "d"
            } else {
                ""
            };
            let text = esc(line);
            format!("<div class=\"{class}\">{}</div>", if text.is_empty() { " " } else { &text })
        })
        .collect();
    format!("<div class=\"diff\">{rows}</div>")
}

pub fn kfmt(n: f64) -> String {
    if n >= 1e6 {
        format!("{:.1}M", n / 1e6)
    } else if n >= 1e3 {
        format!("{:.1}K", n / 1e3)
    } else {
        format!("{}", n as i64)
    }
}

/// What a context edit did, in tokens: `48.2K → ≈9.6K tokens (-80%)`; in items when no request has reported usage yet.
pub fn edit_note(d: &Value) -> String {
    let t0 = int_of(&d["tokens_before"]);
    let mut note = if t0 != 0 && !d["tokens_after_est"].is_null() {
        let t1 = config::number(&d["tokens_after_est"]).unwrap_or(0.0);
        format!("{} → ≈{} tokens ({:+.0}%)", kfmt(t0 as f64), kfmt(t1), 100.0 * (t1 - t0 as f64) / t0 as f64)
    } else {
        format!("{} → {} items", pystr(&d["before"]), pystr(&d["after"]))
    };
    let images = int_of(&d["images_after"]) - int_of(&d["images_before"]);
    if images != 0 {
        note.push_str(&format!(" · {images:+} image{}", if images.abs() != 1 { "s" } else { "" }));
    }
    note
}

/// The images a model put into its context to view them: `2 images · 1400×954, 1400×954`.
pub fn viewed_note(viewed: &[Value]) -> String {
    let sizes: Vec<String> = viewed
        .iter()
        .map(|v| if truthy(&v["w"]) { format!("{}×{}", pystr(&v["w"]), pystr(&v["h"])) } else { format!("{} KB", if v["kb"].is_null() { "0".to_string() } else { pystr(&v["kb"]) }) })
        .collect();
    let mut shown = sizes.iter().take(3).cloned().collect::<Vec<_>>().join(", ");
    if sizes.len() > 3 {
        shown.push_str(&format!(", +{}", sizes.len() - 3));
    }
    format!("{} image{} · {shown}", viewed.len(), if viewed.len() != 1 { "s" } else { "" })
}

pub fn compaction_note(d: &Value) -> String {
    if truthy(&d["error"]) {
        return format!("Context compaction skipped: {}", pystr(&d["error"]));
    }
    format!(
        "Context compacted: {} → ~{} tokens; original transcript archived",
        crate::tracecmd::thousands(int_of(&d["tokens_before"])),
        crate::tracecmd::thousands(int_of(&d["estimated_tokens_after"]))
    )
}

const CSS: &str = include_str!("export.css");

fn relative(path: &str, cwd: &Path) -> String {
    let p = Path::new(path);
    match p.strip_prefix(cwd) {
        Ok(rest) if p.is_absolute() => {
            if rest.as_os_str().is_empty() { ".".to_string() } else { rest.display().to_string() }
        }
        _ => path.to_string(),
    }
}

pub fn export_html(dir: &Path) -> String {
    let info = session::info(dir);
    let (title, meta, cwd_text, created) = match &info {
        Some(s) => (s.title.clone(), s.meta.clone(), s.cwd().unwrap_or("").to_string(), s.data.get("created").map(pystr).unwrap_or_default()),
        None => (String::new(), json!({}), String::new(), String::new()),
    };
    let dir_name = dir.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let title = if title.is_empty() { dir_name.clone() } else { title };
    let cfg = home::read_json(&dir.join("config.json")).unwrap_or(json!({}));
    let mut images = stored_images(dir).into_iter();
    let cwd = PathBuf::from(if cwd_text.is_empty() { "/" } else { &cwd_text });
    let mut out: Vec<String> = vec![];
    for entry in timeline(dir) {
        match entry {
            Entry::User { text, queued, images: count } => {
                let pics: String = (0..count).filter_map(|_| images.next()).map(|p| img(&p)).collect();
                let label = format!("You{}", if queued { " · sent while the model worked" } else { "" });
                out.push(format!("<div class=\"entry\"><div class=\"label\">{label}</div><div class=\"you\">{}</div>{pics}</div>", esc(&text)));
            }
            Entry::Shared(text) => out.push(format!("<div class=\"entry\"><div class=\"label\">You · shared output</div><pre class=\"out\">{}</pre></div>", esc(&text))),
            Entry::Assistant { text } => out.push(format!("<div class=\"entry reply\">{}</div>", markdown::render(&text))),
            Entry::Tool(e) => {
                let r = e.result.clone().unwrap_or(Value::Null);
                match e.kind.as_str() {
                    "bash" => {
                        let command = e.args.get("command").filter(|v| truthy(v)).or_else(|| e.args.get("_truncated")).map(pystr).unwrap_or_default();
                        let ok = r["exit_code"] == 0 && !truthy(&r["killed"]);
                        let side = if e.result.is_none() {
                            "interrupted".to_string()
                        } else {
                            let head = if truthy(&r["killed"]) { "killed (timeout)".to_string() } else { format!("exit {}", pystr(&r["exit_code"])) };
                            if r["duration_s"].is_null() { head } else { format!("{head} · {}s", pystr(&r["duration_s"])) }
                        };
                        let output = bash_output(&e);
                        let mut lines: Vec<String> = splitlines(output.trim_end_matches('\n')).into_iter().map(str::to_string).collect();
                        if lines.len() > MAX_OUTPUT_LINES {
                            let half = MAX_OUTPUT_LINES / 2;
                            let hidden = format!("… {} lines …", lines.len() - MAX_OUTPUT_LINES);
                            let tail = lines.split_off(lines.len() - half);
                            lines.truncate(half);
                            lines.push(hidden);
                            lines.extend(tail);
                        }
                        let shown = if lines.is_empty() { String::new() } else { format!("<pre class=\"out\">{}</pre>", esc(&lines.join("\n"))) };
                        let body = format!("<pre class=\"out\"><code>$ {}</code></pre>{shown}", esc(&command));
                        let first = splitlines(&command).first().copied().unwrap_or("").to_string();
                        out.push(format!("<div class=\"entry\">{}</div>", tool_block(if ok { "" } else { "bad" }, "Bash", &first, &side, &body)));
                    }
                    "apply_patch" => {
                        let patch = e.args.get("patch").filter(|v| truthy(v)).or_else(|| e.args.get("_truncated")).map(pystr).unwrap_or_default();
                        let files: Vec<String> = match r["files"].as_array().filter(|f| !f.is_empty()) {
                            Some(files) => files.iter().map(pystr).collect(),
                            None => splitlines(&patch)
                                .into_iter()
                                .filter(|l| ["*** Update File:", "*** Add File:", "*** Delete File:"].iter().any(|p| l.starts_with(p)))
                                .map(|l| l.split_once(':').map_or("", |(_, f)| f).trim().to_string())
                                .collect(),
                        };
                        let lines = splitlines(&patch);
                        let adds = lines.iter().filter(|l| l.starts_with('+')).count();
                        let dels = lines.iter().filter(|l| l.starts_with('-')).count();
                        let ok = r["ok"] != Value::Bool(false);
                        let failure = if ok { String::new() } else { format!("<pre class=\"out\">{}</pre>", esc(&pystr_or_empty(&r["error"]))) };
                        let names: Vec<String> = files.iter().map(|f| relative(f, &cwd)).collect();
                        let body = diff_block(&patch) + &failure;
                        out.push(format!("<div class=\"entry\">{}</div>", tool_block(if ok { "" } else { "bad" }, "Edit", &names.join(", "), &format!("+{adds} −{dels}"), &body)));
                    }
                    "view_image" => {
                        let given = [&r["path"], &e.args.get("path").cloned().unwrap_or(Value::Null)].into_iter().find(|v| truthy(v)).map(pystr).unwrap_or_default();
                        let path = if given.is_empty() { ".".to_string() } else { given };
                        let ok = r["ok"] != Value::Bool(false);
                        let body = if ok { img(Path::new(&path)) } else { String::new() };
                        out.push(format!("<div class=\"entry\">{}</div>", tool_block(if ok { "" } else { "bad" }, "View", &relative(&path, &cwd), "", &body)));
                    }
                    _ => {}
                }
            }
            Entry::Finish { summary, partial } => {
                let cut = if partial { "<p class=\"note\">… the rest of this reply was not kept in the log</p>" } else { "" };
                out.push(format!("<div class=\"entry done reply\">{}{cut}</div>", markdown::render(&summary)));
            }
            Entry::Edit(e) => match e["viewed"].as_array().filter(|v| !v.is_empty()) {
                Some(viewed) => out.push(format!("<div class=\"entry\">{}</div>", tool_block("", "View", &viewed_note(viewed), "", ""))),
                None => {
                    let who = if e["you"] == true { "You edited the context" } else { "The model edited its context" };
                    out.push(format!("<div class=\"note\">✂ {who}: {}</div>", esc(&edit_note(&e))));
                }
            },
            Entry::Compaction(e) => out.push(format!("<div class=\"note\">{}</div>", esc(&compaction_note(&e)))),
            Entry::Interrupt => out.push("<div class=\"note\">Interrupted</div>".to_string()),
            Entry::Refusal => out.push("<div class=\"note\">The model declined to continue</div>".to_string()),
        }
    }
    let mut stats: Vec<(&str, String)> = vec![];
    if meta.as_object().is_some_and(|m| !m.is_empty()) {
        let input = int_of(&meta["input_tokens"]);
        let cached = if input != 0 { format!("{:.0}%", 100.0 * int_of(&meta["cached_tokens"]) as f64 / input as f64) } else { "–".to_string() };
        let chatgpt = meta["auth"] == "chatgpt";
        let cost = if meta.get("cost_known").map_or(true, truthy) {
            format!("{}${:.2}", if chatgpt { "≈" } else { "" }, config::number(&meta["cost_usd"]).unwrap_or(0.0))
        } else {
            "unknown".to_string()
        };
        let count = |key: &str| if meta[key].is_null() { "0".to_string() } else { pystr(&meta[key]) };
        stats = vec![
            ("Model calls", count("model_calls")),
            ("Tool calls", count("tool_calls")),
            ("Input tokens", crate::tracecmd::thousands(input)),
            ("Cached", cached),
            ("Output tokens", crate::tracecmd::thousands(int_of(&meta["output_tokens"]))),
            (if chatgpt { "Cost at API prices" } else { "Cost" }, cost),
            ("Context edits", count("transcript_edits")),
        ];
    }
    let started: String = created.replace('T', " ").chars().take(16).collect();
    let text = |key: &str| if cfg[key].is_null() { String::new() } else { pystr(&cfg[key]) };
    let stat_html: String = stats.iter().map(|(k, v)| format!("<div class=\"stat\"><b>{}</b>{}</div>", esc(v), esc(k))).collect();
    let head = format!(
        "<header><h1>{}</h1><div class=\"meta\">{} · {} · {} · started {}</div></header><div class=\"stats\">{stat_html}</div>",
        esc(&title),
        esc(&text("model")),
        esc(&text("reasoning_effort")),
        esc(&cwd_text),
        esc(&started)
    );
    format!(
        "<!doctype html><html lang=\"en\"><head><meta charset=\"utf-8\"><meta name=\"viewport\" content=\"width=device-width, initial-scale=1\"><title>{} · Freehand</title><style>{CSS}</style></head><body><main>{head}{}<footer>Exported from tokencode {} on {} · session {}</footer></main></body></html>\n",
        esc(&title),
        out.join("\n"),
        env!("CARGO_PKG_VERSION"),
        home::local_time(home::now()).minutes(),
        esc(&dir_name)
    )
}

/// The whole session as Markdown, from its journal: every message, command, output, patch and context edit, including
/// what the model later removed from its own context.
pub fn export_markdown(dir: &Path) -> String {
    const MAX_OUTPUT_LINES: usize = 60;
    let info = session::info(dir);
    let dir_name = dir.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let meta = info.as_ref().map_or(json!({}), |s| s.meta.clone());
    let title = info.as_ref().map(|s| s.title.clone()).filter(|t| !t.is_empty()).unwrap_or_else(|| dir_name.clone());
    let cfg = home::read_json(dir.join("config.json").as_path()).filter(Value::is_object).unwrap_or(json!({}));
    let data = |key: &str| info.as_ref().and_then(|s| s.data.get(key)).map_or("None".to_string(), pystr);
    let provider = if cfg["provider"].is_null() { "openai-responses".to_string() } else { pystr(&cfg["provider"]) };
    let mut out: Vec<String> = vec![
        format!("# {title}"),
        String::new(),
        format!("Freehand session `{dir_name}` · {} · {provider} {} · started {}", data("cwd"), pystr(&cfg["model"]), data("created")),
        String::new(),
    ];
    let fence = "````";
    let known = known_calls(dir);
    for ev in journal(dir) {
        match ev["kind"].as_str().unwrap_or("") {
            "user" if !truthy(&ev["context_only"]) => {
                let queued = if truthy(&ev["queued"]) { " (queued while the model worked)" } else { "" };
                out.extend([format!("## You{queued}"), String::new(), user_text(&pystr_or_none(&ev["text"])), String::new()]);
            }
            "user" => out.extend(["## You (shared)".to_string(), String::new(), format!("{fence}text"), pystr_or_none(&ev["text"]), fence.to_string(), String::new()]),
            "assistant" if truthy(&ev["text"]) => out.extend(["## Model".to_string(), String::new(), pystr(&ev["text"]), String::new()]),
            "tool_call" => {
                let args = call_args(ev["args"].as_str().unwrap_or(""), &known);
                let arg = |k: &str, default: &str| args.get(k).map_or(default.to_string(), pystr);
                match ev["tool"].as_str() {
                    Some("bash") => out.extend([format!("{fence}console"), format!("$ {}", arg("command", ""))]),
                    Some("apply_patch") => out.extend([format!("{fence}diff"), arg("patch", "").trim().to_string(), fence.to_string(), String::new()]),
                    Some("finish") => out.extend([format!("**Finished:** {}", arg("summary", "")), String::new()]),
                    _ => out.extend([format!("`{}` {}", pystr(&ev["tool"]), pyjson::default(&Value::Object(args))), String::new()]),
                }
            }
            "tool_result" if ev["tool"] == "bash" => {
                let text = read_lossy(Path::new(&pystr(&ev["output"]))).map(|t| t.split_once('\n').map_or(t.clone(), |(_, r)| r.to_string())).unwrap_or_default();
                let mut body: Vec<String> = splitlines(text.trim_end_matches('\n')).into_iter().map(str::to_string).collect();
                if body.len() > MAX_OUTPUT_LINES {
                    let hidden = format!("… {} lines …", body.len() - MAX_OUTPUT_LINES);
                    let tail = body.split_off(body.len() - MAX_OUTPUT_LINES / 2);
                    body.truncate(MAX_OUTPUT_LINES / 2);
                    body.push(hidden);
                    body.extend(tail);
                }
                let status = if truthy(&ev["killed"]) { "killed (timeout)".to_string() } else { format!("exit {}", pystr(&ev["exit_code"])) };
                out.extend(body);
                out.extend([format!("[{status}, {}s]", pystr(&ev["duration_s"])), fence.to_string(), String::new()]);
            }
            "transcript_edit" if ev["viewed"].as_array().is_some_and(|v| !v.is_empty()) => {
                out.extend([format!("> ◉ The model viewed {}", viewed_note(ev["viewed"].as_array().expect("checked above"))), String::new()]);
            }
            "transcript_edit" => {
                let who = if ev["when"] == "between turns" { "You edited" } else { "The model edited" };
                let note = edit_note(&json!({
                    "tokens_before": ev["tokens_before"], "tokens_after_est": ev["tokens_after_est"], "images_before": ev["images_before"],
                    "images_after": ev["images_after"], "before": ev["items_before"], "after": ev["items_after"],
                }));
                out.extend([format!("> ↺ {who} the context: {note}"), String::new()]);
            }
            "interrupt" => out.extend(["> ⏹ interrupted".to_string(), String::new()]),
            _ => {}
        }
    }
    if meta.as_object().is_some_and(|m| !m.is_empty()) {
        let input = int_of(&meta["input_tokens"]);
        let cached = if input != 0 { 100.0 * int_of(&meta["cached_tokens"]) as f64 / input as f64 } else { 0.0 };
        let count = |key: &str| if meta[key].is_null() { "0".to_string() } else { pystr(&meta[key]) };
        let cost = if meta.get("cost_known").map_or(true, truthy) {
            format!("${:.2} at API prices", if meta["cost_usd"].is_null() { 0.0 } else { config::number(&meta["cost_usd"]).unwrap_or(0.0) })
        } else {
            "cost unknown".to_string()
        };
        out.extend([
            "---".to_string(),
            String::new(),
            format!(
                "{} model calls · {} tool calls · input {} tokens ({cached:.0}% cached) · output {} · {cost}",
                count("model_calls"),
                count("tool_calls"),
                crate::tracecmd::thousands(input),
                crate::tracecmd::thousands(int_of(&meta["output_tokens"])),
            ),
            String::new(),
        ]);
    }
    out.join("\n")
}

fn pystr_or_none(v: &Value) -> String {
    if v.is_null() { String::new() } else { pystr(v) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splitlines_follows_python() {
        assert_eq!(splitlines("a\nb\r\nc\rd\u{2028}e\n"), ["a", "b", "c", "d", "e"]);
        assert_eq!(splitlines("x\n\ny"), ["x", "", "y"]);
        assert!(splitlines("").is_empty());
    }
}
