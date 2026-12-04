//! `tokencode _turn SESSION_DIR`: one turn of a session for the web server (src/control.rs), in a process of its
//! own so that its Ctrl-C flag, its session lock and its agent are its alone.
//!
//! stdin, one JSON object per line: first {"text", "parts", "fresh", "notes", "inbox", "cwd"}, then while the turn
//! runs {"queue": text, "parts": [...]} or {"unqueue": text}. SIGINT stops the turn.
//! stdout, one JSON object per line: {"ev": kind, "data": ...} for each observer event the page shows,
//! {"unqueued": bool} answering an unqueue, and last {"end": {...}}.

use crate::agent::{Agent, Stop};
use crate::home::{now, read_json};
use crate::hooks::SessionHooks;
use crate::pyjson;
use crate::snapshots::Snapshots;
use crate::webui::said_item;
use serde_json::{json, Value};
use std::cell::RefCell;
use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};
use std::rc::Rc;

fn send(msg: &Value) {
    let mut out = std::io::stdout().lock();
    let _ = out.write_all((msg.to_string() + "\n").as_bytes());
    let _ = out.flush();
}

fn end(fields: Value) -> i32 {
    send(&json!({"end": fields}));
    0
}

#[derive(Default)]
struct Track {
    said: String,
    completed: bool,
    tools: usize,
}

const FORWARDED: [&str; 10] = [
    "model_call", "tool_start", "tool_end", "compaction_start", "compaction", "compaction_failed", "transcript_edit",
    "delivered", "retry", "transport_fallback",
];
const STREAMED: [&str; 5] = [
    "response.output_text.delta", "response.reasoning_summary_text.delta", "response.output_item.done",
    "response.completed", "response.reasoning_summary_part.done",
];

fn notes_of(agent: &Agent) -> Value {
    json!(agent.notes)
}

/// After a turn: which files it changed, kept in the journal so the conversation shows it again later.
fn report_changes(agent: &mut Agent, snaps: &mut Snapshots, commit: Option<&str>) {
    let Some(commit) = commit.filter(|c| !c.is_empty()) else { return };
    if snaps.disabled.is_some() {
        return;
    }
    let Ok(found) = snaps.diff(commit, None, 0, "") else { return };
    let to = found["to"].as_str().unwrap_or("").to_string();
    if snaps.finish(commit, &to).is_err() {
        return;
    }
    let files: Vec<Value> = found["files"].as_array().cloned().unwrap_or_default().into_iter().take(200).collect();
    if !files.is_empty() {
        agent.journal("changes", json!({"files": files, "commit": commit, "to": found["to"]}));
        send(&json!({"ev": "changes", "data": {"files": files, "commit": commit, "to": found["to"]}}));
    }
}

pub fn run(args: &[String]) -> i32 {
    crate::cancel::install_sigint();
    let Some(dir) = args.first().map(PathBuf::from) else { return 2 };
    let stdin = std::io::stdin();
    let mut lines = stdin.lock().lines();
    let Some(Ok(first)) = lines.next() else { return 2 };
    let start: Value = serde_json::from_str(&first).unwrap_or(Value::Null);
    let text = start["text"].as_str().unwrap_or("").to_string();
    let cwd = start["cwd"].as_str().map(PathBuf::from).unwrap_or_else(|| std::env::current_dir().unwrap_or_default());
    let mut agent = match Agent::open(&dir) {
        Ok(agent) => agent,
        Err(e) => return end(json!({"outcome": "error", "summary": format!("cannot open the session: {e}")})),
    };
    agent.log_to_stderr = false;
    agent.hooks = Some(SessionHooks::attach(&dir, &cwd));
    if let Err(problem) = agent.start() {
        return end(json!({"outcome": "error", "summary": problem}));
    }
    agent.notes.extend(start["notes"].as_array().into_iter().flatten().filter_map(|n| n.as_str().map(str::to_string)));
    for pair in start["inbox"].as_array().into_iter().flatten() {
        agent.queue_message(pair[0].as_str().unwrap_or(""), pair[1].as_array().cloned().unwrap_or_default());
    }
    let inbox = agent.inbox.clone();
    std::thread::spawn(move || {
        for line in std::io::stdin().lock().lines() {
            let Ok(line) = line else { return };
            let Ok(msg) = serde_json::from_str::<Value>(&line) else { continue };
            let mut queued = inbox.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(text) = msg["queue"].as_str() {
                queued.push((text.to_string(), msg["parts"].as_array().cloned().unwrap_or_default()));
            } else if let Some(text) = msg["unqueue"].as_str() {
                let at = queued.iter().rposition(|(q, _)| q == text);
                if let Some(at) = at {
                    queued.remove(at);
                }
                drop(queued);
                send(&json!({"unqueued": at.is_some()}));
            }
        }
    });
    let track = Rc::new(RefCell::new(Track::default()));
    let seen = track.clone();
    agent.set_observer(Box::new(move |kind, data| {
        let mut t = seen.borrow_mut();
        match kind {
            "model_call" | "retry" | "transport_fallback" => {
                t.said.clear();
                t.completed = false;
            }
            "tool_start" => t.tools += 1,
            "stream" => match data["event"].as_str().unwrap_or("") {
                "response.output_text.delta" => t.said.push_str(data["data"]["delta"].as_str().unwrap_or("")),
                "response.completed" => t.completed = true,
                _ => {}
            },
            _ => {}
        }
        drop(t);
        let streamed = kind == "stream" && data["event"].as_str().is_some_and(|e| STREAMED.contains(&e));
        if streamed || FORWARDED.contains(&kind) {
            send(&json!({"ev": kind, "data": data}));
        }
    }));

    agent.sync();
    let at = agent.items.len();
    let sent = now();
    let workdir = agent.cfg.text("workdir").filter(|w| !w.is_empty()).map(PathBuf::from).unwrap_or_else(|| cwd.clone());
    let mut snaps = Snapshots::new(&dir, &workdir);
    let label: String = text.lines().next().unwrap_or("").chars().take(80).collect();
    let commit = if snaps.disabled.is_some() { None } else { snaps.checkpoint(&label) };
    record_message(&dir, at, commit.as_deref(), &text, sent);

    let parts: Vec<Value> = start["parts"].as_array().cloned().unwrap_or_default();
    let mut message = text.clone();
    if start["fresh"].as_bool() == Some(true) {
        let trusted = agent.cfg.get("project_instructions") != &json!(false);
        message = crate::session::context_block(&cwd, trusted) + &message;
    }
    let t0 = now();
    let result = agent.submit_parts(&message, parts);
    match result {
        Ok(outcome) => {
            report_changes(&mut agent, &mut snaps, commit.as_deref());
            let pending = agent.take_pending(None);
            end(json!({"outcome": "ok", "status": outcome.status, "summary": outcome.summary,
                       "elapsed_s": pyjson::round(now() - t0, 1), "notes": notes_of(&agent), "pending": pending}))
        }
        Err(Stop::Cancelled) => {
            let (said, completed, tools) = {
                let t = track.borrow();
                (t.said.trim().to_string(), t.completed, t.tools)
            };
            let cut = if completed { String::new() } else { said };
            let kept = !cut.is_empty();
            if kept {
                agent.journal("assistant", json!({"text": cut}));
            }
            agent.interrupted();
            if kept {
                let item = said_item(agent.provider, &cut);
                agent.items.push(item);
                agent.save_transcript(true);
                agent.save_meta();
            }
            let pending = agent.take_pending(None);
            if tools > 0 {
                report_changes(&mut agent, &mut snaps, commit.as_deref());
            }
            end(json!({"outcome": "cancelled", "kept": kept, "notes": notes_of(&agent), "pending": pending}))
        }
        Err(Stop::Model(err)) if err.to_string().contains("is already running in another") => {
            end(json!({"outcome": "busy", "notes": notes_of(&agent), "pending": agent.take_pending(None)}))
        }
        Err(stop) => {
            report_changes(&mut agent, &mut snaps, commit.as_deref());
            let summary = match stop {
                Stop::Model(err) => err.to_string(),
                Stop::NeedLogin(message) => message,
                Stop::Cancelled => String::new(),
            };
            end(json!({"outcome": "error", "summary": summary, "notes": notes_of(&agent), "pending": agent.take_pending(None)}))
        }
    }
}

/// messages.json, as the terminal interface keeps it: what a rewind and an undo go back to.
fn record_message(dir: &Path, at: usize, commit: Option<&str>, text: &str, sent: f64) {
    let path = dir.join("messages.json");
    let mut records = read_json(&path).and_then(|v| v.as_array().cloned()).unwrap_or_default();
    let asked: String = text.chars().take(4000).collect();
    records.push(json!({"items": at, "commit": commit, "text": asked, "time": sent}));
    let _ = std::fs::write(&path, pyjson::indented(&Value::Array(records)) + "\n");
}
