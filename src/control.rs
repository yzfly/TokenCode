//! One session driven by the web interface, as FreeHand's control.py drives it: a turn at a time, messages typed
//! meanwhile delivered at the model's next step or kept for after the turn, and what happens reported as events to
//! whoever listens.
//!
//! Each turn runs in a process of its own (`tokencode _turn`, src/turn.rs): the agent and its Ctrl-C flag are one
//! per process, so a server running several sessions at once stops one of them with a signal to its process, and
//! the journal, transcript and session lock are written by the same code as `tokencode -p`. The process reports
//! the agent's observer events as JSON lines; messages for the running turn go to it the same way.

use crate::config::{truthy, Config};
use crate::home::{self, now, read_json};
use crate::providers::ProviderKind;
use crate::pyjson;
use crate::session;
use crate::settings;
use crate::snapshots::Snapshots;
use crate::webui::{self, asked, clip, edit_event, history, image_part, part_bytes, store_image, OUTPUT_MAX};
use serde_json::{json, Map, Value};
use std::collections::VecDeque;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

pub const IMAGES_MAX: usize = 8;
const WATCH_EVERY: Duration = Duration::from_millis(500);
const TAIL_EVERY: Duration = Duration::from_millis(200);
const BUFFER: usize = 500;

#[derive(Debug)]
pub struct ControlError {
    pub message: String,
    pub detail: String,
}

impl ControlError {
    pub fn new(message: impl Into<String>) -> ControlError {
        ControlError { message: message.into(), detail: String::new() }
    }
}

pub type Images = Vec<(String, Vec<u8>)>;

/// What a working turn is at after `event`, for Activity: thinking, writing, a command, a tool, retrying,
/// compacting; None once it ended.
fn doing(event: &Value, was: Option<Value>) -> Option<Value> {
    let kind = event["type"].as_str().unwrap_or("");
    let label = was.as_ref().and_then(|w| w.get("label")).filter(|l| truthy(l)).cloned();
    let with_label = |mut v: Value, label: &Option<Value>| {
        if let Some(l) = label {
            v["label"] = l.clone();
        }
        v
    };
    match kind {
        "model_call" | "reasoning" | "tool_end" | "retry_end" => {
            if kind == "reasoning" && was.as_ref().is_some_and(|w| w["kind"] == "thinking") {
                return was;
            }
            Some(with_label(json!({"kind": "thinking"}), &label))
        }
        "text" => {
            if was.as_ref().is_some_and(|w| w["kind"] == "writing") {
                return was;
            }
            Some(with_label(json!({"kind": "writing"}), &label))
        }
        "tool_start" => {
            let args = event["args"].as_object().cloned().unwrap_or_default();
            let description = args.get("description").and_then(Value::as_str).map(|d| {
                d.split_whitespace().collect::<Vec<_>>().join(" ").chars().take(120).collect::<String>()
            });
            let description = description.unwrap_or_default();
            let command = args.get("command").map(crate::export::pystr).unwrap_or_default();
            let line = if description.is_empty() {
                command.lines().map(str::trim).find(|l| !l.is_empty()).unwrap_or("").to_string()
            } else {
                description.clone()
            };
            let label = if description.is_empty() { label } else { Some(json!(description)) };
            Some(if event["name"] == "bash" {
                with_label(json!({"kind": "command", "text": line.chars().take(160).collect::<String>()}), &label)
            } else {
                with_label(json!({"kind": "tool", "text": crate::export::pystr(&event["name"])}), &label)
            })
        }
        "retry" => Some(with_label(json!({"kind": "retrying"}), &label)),
        "compaction_start" => Some(with_label(json!({"kind": "compacting"}), &label)),
        "turn_end" | "idle" | "interrupt" => None,
        _ => was,
    }
}

/// The running turn's process: its stdin takes messages for the model's next step.
struct Link {
    child: Child,
    stdin: ChildStdin,
    replies: Receiver<bool>,
}

struct Inner {
    listeners: Vec<(u64, Sender<Value>)>,
    next_listener: u64,
    busy: bool,
    stopping: bool,
    interrupted_event: Option<Value>,
    queued: Vec<String>,
    waiting: Vec<Value>,
    deferred: Vec<(String, Images)>,
    /// Messages the last turn's process had not delivered: the next turn starts with them.
    carry: Vec<(String, Vec<Value>)>,
    pending: Map<String, Value>,
    retry: Option<Value>,
    doing: Option<Value>,
    transport_notice: Option<Value>,
    seq: u64,
    buffer: VecDeque<Value>,
    asked_at: f64,
    elsewhere: bool,
    elsewhere_since: Option<f64>,
    journal_size: u64,
    closed: bool,
    suggestion_turn: Option<String>,
    fresh: bool,
    notes: Vec<String>,
    titling: bool,
    shell: Option<Arc<Mutex<Option<i32>>>>,
    tail: Option<Arc<std::sync::atomic::AtomicBool>>,
    items_cache: Option<(Option<std::time::SystemTime>, u64, usize)>,
}

pub struct Controller {
    pub dir: PathBuf,
    pub cwd: PathBuf,
    inner: Mutex<Inner>,
    link: Mutex<Option<Link>>,
    worker: Mutex<Option<std::thread::JoinHandle<()>>>,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

fn journal_size(dir: &Path) -> u64 {
    std::fs::metadata(dir.join("log").join("journal.jsonl")).map(|m| m.len()).unwrap_or(0)
}

/// The session's config as its agent reads it: the defaults, then config.json.
pub fn session_config(dir: &Path) -> Config {
    let mut cfg = Config::defaults();
    if let Some(Value::Object(data)) = read_json(&dir.join("config.json")) {
        cfg.update(&data);
    }
    cfg
}

fn session_meta(dir: &Path) -> Map<String, Value> {
    read_json(&dir.join(".state").join("meta.json")).and_then(|m| m.as_object().cloned()).unwrap_or_default()
}

fn transcript_items(dir: &Path) -> Vec<Value> {
    read_json(&dir.join("transcript.json")).and_then(|t| t["items"].as_array().cloned()).unwrap_or_default()
}

/// The session.json fields and what session.info adds, as FreeHand's info() dict.
pub fn info_map(dir: &Path) -> Map<String, Value> {
    let Some(s) = session::info(dir) else { return Map::new() };
    let mut m = s.data.clone();
    m.insert("turns".into(), json!(s.turns));
    m.insert("updated".into(), json!(s.updated));
    m.insert("asked".into(), json!(s.asked));
    m.insert("has_messages".into(), json!(s.has_messages));
    m.insert("title".into(), json!(s.title));
    m.insert("path".into(), json!(s.path.display().to_string()));
    m.insert("meta".into(), s.meta.clone());
    m.insert("id".into(), json!(s.id));
    m
}

/// The selected folder, not the working directory; older sessions were always started in a project.
pub fn project_path(info: &Map<String, Value>) -> Option<String> {
    match info.get("project") {
        Some(Value::String(p)) => Some(p.clone()),
        Some(_) => None,
        None => info.get("cwd").and_then(Value::as_str).map(str::to_string),
    }
}

/// Whether another process holds the session's lock (runs a turn of it now).
pub fn locked(dir: &Path) -> bool {
    use std::os::unix::io::AsRawFd;
    let Ok(f) = std::fs::File::open(dir.join(".state").join("session.lock")) else { return false };
    let fd = f.as_raw_fd();
    if unsafe { libc::flock(fd, libc::LOCK_SH | libc::LOCK_NB) } != 0 {
        return true;
    }
    unsafe { libc::flock(fd, libc::LOCK_UN) };
    false
}

impl Controller {
    pub fn open(dir: &Path, cwd: &Path) -> Arc<Controller> {
        let items = transcript_items(dir);
        let resumed = session_meta(dir).values().next().is_some();
        let marker = read_json(&dir.join(".state").join("workbench.json")).unwrap_or(Value::Null);
        let suggestion_turn = (matches!(marker["outcome"].as_str(), Some("replied" | "done")))
            .then(|| marker["turn_id"].as_str().map(str::to_string))
            .flatten();
        let c = Arc::new(Controller {
            dir: dir.to_path_buf(),
            cwd: cwd.to_path_buf(),
            inner: Mutex::new(Inner {
                listeners: Vec::new(),
                next_listener: 0,
                busy: false,
                stopping: false,
                interrupted_event: None,
                queued: Vec::new(),
                waiting: Vec::new(),
                deferred: Vec::new(),
                carry: Vec::new(),
                pending: Map::new(),
                retry: None,
                doing: None,
                transport_notice: None,
                seq: 0,
                buffer: VecDeque::new(),
                asked_at: 0.0,
                elsewhere: locked(dir),
                elsewhere_since: None,
                journal_size: journal_size(dir),
                closed: false,
                suggestion_turn,
                fresh: !resumed || items.is_empty(),
                notes: Vec::new(),
                titling: false,
                shell: None,
                tail: None,
                items_cache: None,
            }),
            link: Mutex::new(None),
            worker: Mutex::new(None),
        });
        let watcher = Arc::downgrade(&c);
        std::thread::spawn(move || loop {
            std::thread::sleep(WATCH_EVERY);
            let Some(c) = watcher.upgrade() else { return };
            if lock(&c.inner).closed {
                return;
            }
            c.watch_once();
        });
        c
    }

    pub fn workdir(&self) -> PathBuf {
        let cfg = session_config(&self.dir);
        cfg.text("workdir").filter(|w| !w.is_empty()).map(PathBuf::from).unwrap_or_else(|| self.cwd.clone())
    }

    pub fn config(&self) -> Config {
        session_config(&self.dir)
    }

    pub fn busy(&self) -> bool {
        lock(&self.inner).busy
    }

    pub fn elsewhere(&self) -> bool {
        lock(&self.inner).elsewhere
    }

    pub fn asked_at(&self) -> f64 {
        let inner = lock(&self.inner);
        if inner.asked_at != 0.0 { inner.asked_at } else { inner.elsewhere_since.unwrap_or(0.0) }
    }

    pub fn doing_now(&self) -> Value {
        let inner = lock(&self.inner);
        if inner.busy { inner.doing.clone().unwrap_or(Value::Null) } else { Value::Null }
    }

    pub fn close(&self) {
        lock(&self.inner).closed = true;
    }

    pub fn idle(&self) -> Result<(), ControlError> {
        if self.busy() {
            return Err(ControlError::new("This waits until the model is done."));
        }
        Ok(())
    }

    pub fn locked_elsewhere(&self) -> bool {
        !self.busy() && locked(&self.dir)
    }

    // ---- what listeners get -------------------------------------------------------------------------------- //
    pub fn emit(&self, event: Value) {
        if event["type"] == "turn_end" {
            let turn = matches!(event["status"].as_str(), Some("replied" | "done")).then(home::uuid4_hex);
            lock(&self.inner).suggestion_turn = turn.clone();
            let summary: String = event["summary"].as_str().unwrap_or("").chars().take(300).collect();
            let _ = std::fs::create_dir_all(self.dir.join(".state"));
            let _ = home::atomic_write_json(
                &self.dir.join(".state").join("workbench.json"),
                &json!({"outcome": event["status"], "time": now(), "turn_id": turn, "summary": summary}),
            );
        }
        let mut inner = lock(&self.inner);
        let kind = event["type"].as_str().unwrap_or("").to_string();
        if kind == "retry" {
            inner.retry = Some(event.clone());
        } else if matches!(kind.as_str(), "model_call" | "text" | "reasoning" | "tool_start" | "retry_end" | "turn_end" | "transport_fallback") {
            inner.retry = None;
        }
        let was = inner.doing.take();
        inner.doing = doing(&event, was);
        if kind == "transport_fallback" {
            inner.transport_notice = Some(event.clone());
        } else if kind == "model_call" || kind == "turn_end" {
            inner.transport_notice = None;
        }
        inner.seq += 1;
        let mut event = event;
        event["seq"] = json!(inner.seq);
        inner.buffer.push_back(event.clone());
        while inner.buffer.len() > BUFFER {
            inner.buffer.pop_front();
        }
        inner.listeners.retain(|(_, tx)| tx.send(event.clone()).is_ok());
    }

    /// A new listener, and what to send it first: the state, and the events after `after` when they are still kept.
    pub fn listen(&self, after: Option<u64>) -> (u64, Receiver<Value>, Value) {
        let (tx, rx) = mpsc::channel();
        let state = self.state();
        let mut inner = lock(&self.inner);
        let missed = after.and_then(|a| {
            if a > inner.seq {
                return None;
            }
            if a == inner.seq {
                return Some(Vec::new());
            }
            match inner.buffer.front() {
                Some(first) if first["seq"].as_u64().unwrap_or(0) <= a + 1 => {
                    Some(inner.buffer.iter().filter(|e| e["seq"].as_u64().unwrap_or(0) > a).cloned().collect())
                }
                _ => None,
            }
        });
        let id = inner.next_listener;
        inner.next_listener += 1;
        inner.listeners.push((id, tx));
        let hello = json!({"type": "hello", "state": state, "resumed": missed.is_some(), "seq": inner.seq});
        let mut first = vec![hello];
        first.extend(missed.unwrap_or_default());
        (id, rx, Value::Array(first))
    }

    pub fn unlisten(&self, id: u64) {
        lock(&self.inner).listeners.retain(|(i, _)| *i != id);
    }

    fn items_count(&self, inner: &mut Inner) -> usize {
        let path = self.dir.join("transcript.json");
        let meta = std::fs::metadata(&path).ok();
        let key = (meta.as_ref().and_then(|m| m.modified().ok()), meta.as_ref().map_or(0, |m| m.len()));
        if let Some((t, n, count)) = inner.items_cache {
            if (t, n) == key {
                return count;
            }
        }
        let count = transcript_items(&self.dir).len();
        inner.items_cache = Some((key.0, key.1, count));
        count
    }

    /// What the page shows around the conversation: the model, the context, the cost.
    pub fn state(&self) -> Value {
        let cfg = self.config();
        let m = session_meta(&self.dir);
        let info = info_map(&self.dir);
        let mut inner = lock(&self.inner);
        let items = self.items_count(&mut inner);
        let since = if inner.busy {
            json!(inner.asked_at)
        } else if inner.elsewhere {
            json!(inner.elsewhere_since)
        } else {
            Value::Null
        };
        let undo_off = Snapshots::new(&self.dir, &self.workdir_of(&cfg)).disabled.map_or(Value::Null, Value::String);
        json!({
            "id": self.dir.file_name().unwrap_or_default().to_string_lossy(),
            "title": info.get("title").cloned().unwrap_or(json!("")),
            "cwd": self.cwd.display().to_string(), "busy": inner.busy,
            "project": project_path(&info), "stopping": inner.stopping,
            "retry": inner.retry, "transport_notice": inner.transport_notice,
            "elsewhere": inner.elsewhere && !inner.busy,
            "pinned": info.get("pinned").is_some_and(truthy), "archived": info.get("archived").is_some_and(truthy),
            "model": cfg.get("model"), "reasoning_effort": cfg.get("reasoning_effort"),
            "compaction": cfg.get("compaction"), "progress_updates": cfg.get("progress_updates") == &json!(true),
            "next_question": cfg.get("next_question") == &json!(true), "suggestion_turn": inner.suggestion_turn,
            "provider": cfg.text("provider").filter(|p| !p.is_empty()).unwrap_or("openai-responses"),
            "account": webui::account(&cfg, &m),
            "context_tokens": m.get("last_context_tokens").filter(|v| truthy(v)).cloned().unwrap_or(json!(0)),
            "context_window": cfg.get("context_window"),
            "context_share": webui::context_share(&cfg, &m), "cost": webui::cost_text(&m, false),
            "model_calls": m.get("model_calls").cloned().unwrap_or(json!(0)),
            "since": since,
            "steer": false,
            "commands": m.get("bash_calls").cloned().unwrap_or(json!(0)), "items": items,
            "undo_off": undo_off, "queued": inner.queued,
            "queued_messages": inner.waiting, "pending": inner.pending,
        })
    }

    fn workdir_of(&self, cfg: &Config) -> PathBuf {
        cfg.text("workdir").filter(|w| !w.is_empty()).map(PathBuf::from).unwrap_or_else(|| self.cwd.clone())
    }

    fn snapshots(&self) -> Snapshots {
        Snapshots::new(&self.dir, &self.workdir())
    }

    pub fn suggestion_turn(&self) -> Option<String> {
        lock(&self.inner).suggestion_turn.clone()
    }

    pub fn invalidate_suggestion(&self, persist: bool) {
        lock(&self.inner).suggestion_turn = None;
        crate::suggestions::cancel(&self.dir);
        if !persist {
            return;
        }
        let path = self.dir.join(".state").join("workbench.json");
        if let Some(Value::Object(mut marker)) = read_json(&path) {
            marker.remove("turn_id");
            let _ = home::atomic_write_json(&path, &Value::Object(marker));
        }
    }

    pub fn suggest(self: &Arc<Self>, turn: &str, cancel: bool) -> Value {
        let current = self.suggestion_turn();
        if turn.is_empty() || Some(turn) != current.as_deref() {
            return json!({"turn": turn, "status": "stale", "text": ""});
        }
        if cancel {
            crate::suggestions::cancel_turn(&self.dir, turn);
            return json!({"turn": turn, "status": "cancelled", "text": ""});
        }
        let cfg = self.config();
        let (closed, busy, elsewhere) = {
            let inner = lock(&self.inner);
            (inner.closed, inner.busy, inner.elsewhere)
        };
        if closed || busy || elsewhere || cfg.get("next_question") != &json!(true) {
            return json!({"turn": turn, "status": "disabled", "text": ""});
        }
        let me = Arc::downgrade(self);
        crate::suggestions::request(&self.dir, turn, &cfg, &history(&self.dir), move |result| {
            if let Some(c) = me.upgrade() {
                let ok = {
                    let inner = lock(&c.inner);
                    !inner.closed && !inner.busy && inner.suggestion_turn.as_deref() == result["turn"].as_str()
                };
                if ok && c.config().get("next_question") == &json!(true) {
                    let mut event = json!({"type": "suggestion"});
                    for (k, v) in result.as_object().into_iter().flatten() {
                        event[k] = v.clone();
                    }
                    c.emit(event);
                }
            }
        })
    }

    // ---- another process at work on this session ----------------------------------------------------------- //
    fn watch_once(&self) {
        let (busy, known, was) = {
            let inner = lock(&self.inner);
            (inner.busy, inner.journal_size, inner.elsewhere)
        };
        if busy {
            return;
        }
        let size = journal_size(&self.dir);
        if size == known && !was {
            return;
        }
        let now_locked = locked(&self.dir);
        if size == known && now_locked == was {
            return;
        }
        if lock(&self.inner).busy {
            return;
        }
        let shown = history(&self.dir);
        self.invalidate_suggestion(false);
        let asks: Vec<&Value> = shown.iter().filter(|e| e["type"] == "user" && !truthy(&e["queued"])).collect();
        {
            let mut inner = lock(&self.inner);
            inner.journal_size = size;
            inner.elsewhere = now_locked;
            if !now_locked {
                inner.fresh = inner.fresh && transcript_items(&self.dir).is_empty();
            }
            inner.elsewhere_since = now_locked.then(|| asks.last().and_then(|a| a["at"].as_f64()).unwrap_or_else(now));
        }
        let state = self.state();
        self.emit(json!({"type": "external", "state": state, "history": shown, "done": was && !now_locked}));
    }

    fn mine(&self) {
        lock(&self.inner).journal_size = journal_size(&self.dir);
    }

    // ---- turns --------------------------------------------------------------------------------------------- //
    /// Starts a turn, or keeps the message for the running one ("steer": its next step; "queue": a turn of its
    /// own after it). Returns "started" or "queued".
    pub fn send(self: &Arc<Self>, text: &str, images: Images, mode: &str) -> Result<&'static str, ControlError> {
        if mode != "steer" && mode != "queue" {
            return Err(ControlError::new("Message mode must be steer or queue."));
        }
        let text = text.trim();
        if text.is_empty() && images.is_empty() {
            return Err(ControlError::new("The message is empty."));
        }
        let text = if text.is_empty() { "(see the image)" } else { text }.to_string();
        let mut inner = lock(&self.inner);
        if inner.busy {
            let parts: Vec<Value> = images.iter().filter_map(|(_, d)| image_part(d)).collect();
            let queue_dir = self.dir.join(".state").join("queue");
            let attachments: Vec<Value> = images
                .iter()
                .map(|(name, data)| {
                    let stored = store_image(&queue_dir, data).ok().and_then(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()));
                    json!({"name": name, "picture": stored})
                })
                .collect();
            inner.queued.push(text.clone());
            inner.waiting.push(json!({"id": home::uuid4_hex(), "text": text, "mode": mode, "images": attachments}));
            if mode == "queue" {
                inner.deferred.push((text, images));
            } else {
                drop(inner);
                self.queue_message(&text, parts);
                inner = lock(&self.inner);
            }
            drop(inner);
            let state = self.state();
            self.emit(json!({"type": "queue_changed", "state": state}));
            return Ok("queued");
        }
        if locked(&self.dir) {
            inner.elsewhere = true;
            return Err(ControlError::new(
                "The model is working on this session in another TokenCode window or terminal. Your message stays in the input: send it once that turn is done.",
            ));
        }
        if let Some(problem) = settings::credentials_problem(&self.config()) {
            return Err(ControlError::new(problem));
        }
        drop(inner);
        self.invalidate_suggestion(true);
        {
            let mut inner = lock(&self.inner);
            inner.stopping = false;
            inner.busy = true;
            inner.asked_at = now();
        }
        let n = asked(&self.dir).len();
        self.emit(json!({"type": "user", "text": text, "images": images.len(), "n": n}));
        let me = Arc::clone(self);
        let handle = std::thread::spawn(move || me.work(text, images));
        *lock(&self.worker) = Some(handle);
        Ok("started")
    }

    /// Waits for the running turn's thread, for a server that is stopping.
    pub fn join(&self, timeout: Duration) {
        let until = std::time::Instant::now() + timeout;
        while self.busy() && std::time::Instant::now() < until {
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    fn queue_message(&self, text: &str, parts: Vec<Value>) {
        let mut link = lock(&self.link);
        if let Some(l) = link.as_mut() {
            let line = json!({"queue": text, "parts": parts}).to_string() + "\n";
            if l.stdin.write_all(line.as_bytes()).and_then(|_| l.stdin.flush()).is_ok() {
                return;
            }
        }
        drop(link);
        lock(&self.inner).carry.push((text.to_string(), parts));
    }

    /// Takes a message back from the running turn's inbox, unless the model has read it.
    fn agent_unqueue(&self, text: &str) -> bool {
        {
            let mut inner = lock(&self.inner);
            if let Some(at) = inner.carry.iter().rposition(|(t, _)| t == text) {
                inner.carry.remove(at);
                return true;
            }
        }
        let mut link = lock(&self.link);
        let Some(l) = link.as_mut() else { return false };
        let line = json!({"unqueue": text}).to_string() + "\n";
        if l.stdin.write_all(line.as_bytes()).and_then(|_| l.stdin.flush()).is_err() {
            return false;
        }
        l.replies.recv_timeout(Duration::from_secs(10)).unwrap_or(false)
    }

    fn forget_waiting(inner: &mut Inner, text: &str, mode: &str, latest: bool) -> Option<Value> {
        let matches = |e: &Value| e["text"] == text && e["mode"] == mode;
        let at = if latest { inner.waiting.iter().rposition(matches) } else { inner.waiting.iter().position(matches) };
        let entry = at.map(|i| inner.waiting.remove(i));
        if entry.is_some() {
            if let Some(i) = inner.queued.iter().position(|q| q == text) {
                inner.queued.remove(i);
            }
        }
        entry
    }

    /// Takes back a message sent while the model worked. An ID names one of several with the same text.
    pub fn unqueue(&self, text: &str, queue_id: &str) -> Result<(), ControlError> {
        let read_already = || ControlError::new("The model has read it already.");
        let mut text = text.to_string();
        let entry = {
            let inner = lock(&self.inner);
            if queue_id.is_empty() { None } else { inner.waiting.iter().find(|e| e["id"] == queue_id).cloned() }
        };
        if !queue_id.is_empty() && entry.is_none() {
            return Err(read_already());
        }
        if let Some(e) = &entry {
            text = e["text"].as_str().unwrap_or("").to_string();
        }
        if entry.as_ref().map_or(true, |e| e["mode"] == "queue") {
            let mut inner = lock(&self.inner);
            let deferred: Vec<Value> = inner.waiting.iter().filter(|e| e["mode"] == "queue").cloned().collect();
            let index = (0..inner.deferred.len()).rev().find(|&i| {
                if queue_id.is_empty() { inner.deferred[i].0 == text } else { deferred.get(i).is_some_and(|d| d["id"] == queue_id) }
            });
            if let Some(index) = index {
                inner.deferred.remove(index);
                let removed = deferred.get(index).cloned();
                if let Some(r) = &removed {
                    if let Some(i) = inner.waiting.iter().position(|w| w == r) {
                        inner.waiting.remove(i);
                    }
                }
                if let Some(i) = inner.queued.iter().position(|q| *q == text) {
                    inner.queued.remove(i);
                }
                drop(inner);
                let state = self.state();
                self.emit(json!({"type": "unqueued", "text": text, "queue_id": removed.map(|r| r["id"].clone()), "state": state}));
                return Ok(());
            }
        }
        if let Some(e) = &entry {
            let inner = lock(&self.inner);
            let last = inner.waiting.iter().filter(|w| w["mode"] == "steer" && w["text"] == text.as_str()).last();
            if last.map(|l| l["id"] != e["id"]).unwrap_or(true) {
                return Err(ControlError::new("Take back the newest matching message first."));
            }
        }
        if !lock(&self.inner).queued.contains(&text) || !self.agent_unqueue(&text) {
            return Err(read_already());
        }
        let removed = Self::forget_waiting(&mut lock(&self.inner), &text, "steer", true);
        let state = self.state();
        self.emit(json!({"type": "unqueued", "text": text, "queue_id": removed.map(|r| r["id"].clone()), "state": state}));
        Ok(())
    }

    fn work(self: Arc<Self>, text: String, images: Images) {
        let mut message = Some(text);
        let mut images = images;
        while let Some(m) = message.take() {
            if !self.turn(&m, &images) {
                break;
            }
            let mut inner = lock(&self.inner);
            let mut mode = "steer";
            let mut parts: Vec<Value> = Vec::new();
            if !inner.carry.is_empty() {
                let (t, p) = inner.carry.remove(0);
                images = p.iter().map(|part| ("image".to_string(), part_bytes(part))).collect();
                parts = p;
                message = Some(t);
            } else if !inner.deferred.is_empty() {
                let (t, i) = inner.deferred.remove(0);
                parts = i.iter().filter_map(|(_, d)| image_part(d)).collect();
                images = i;
                message = Some(t);
                mode = "queue";
            }
            let Some(next) = message.clone() else { break };
            let entry = Self::forget_waiting(&mut inner, &next, mode, false);
            drop(inner);
            let n = asked(&self.dir).len();
            let pics: Vec<Value> = parts.iter().map(|p| p["image_url"].clone()).collect();
            self.emit(json!({"type": "user", "text": next, "images": images.len(),
                             "queue_id": entry.map(|e| e["id"].clone()), "pics": pics, "n": n}));
        }
        if let Some(tail) = lock(&self.inner).tail.take() {
            tail.store(true, std::sync::atomic::Ordering::SeqCst);
        }
        self.mine();
        let returned = {
            let mut inner = lock(&self.inner);
            inner.busy = false;
            inner.stopping = false;
            let deferred = std::mem::take(&mut inner.deferred);
            inner.queued.clear();
            inner.waiting.clear();
            deferred
        };
        if !returned.is_empty() {
            use base64::Engine;
            let b64 = |d: &[u8]| base64::engine::general_purpose::STANDARD.encode(d);
            let texts: Vec<&String> = returned.iter().map(|(t, _)| t).collect();
            let images: Vec<Value> = returned
                .iter()
                .flat_map(|(_, imgs)| imgs.iter())
                .map(|(name, data)| json!({"name": name, "data": b64(data), "url": image_part(data).map(|p| p["image_url"].clone())}))
                .collect();
            self.emit(json!({"type": "returned", "texts": texts, "images": images}));
        }
        let problem = self.apply_pending();
        let state = self.state();
        let stopped = lock(&self.inner).interrupted_event.take();
        if let Some(mut stopped) = stopped {
            stopped["state"] = state.clone();
            self.emit(stopped);
        }
        let mut idle = json!({"type": "idle", "state": state});
        if let Some(p) = problem {
            idle["problem"] = json!(p);
        }
        self.emit(idle);
    }

    fn apply_pending(&self) -> Option<String> {
        let pending = std::mem::take(&mut lock(&self.inner).pending);
        for (key, value) in pending {
            if let Err(e) = self.configure(&key, value) {
                return Some(e.message);
            }
        }
        None
    }

    /// One turn in its own process. Returns whether it ended with a reply (so a queued message may follow).
    fn turn(self: &Arc<Self>, text: &str, images: &Images) -> bool {
        for (_, data) in images {
            let _ = store_image(&self.dir, data);
        }
        let parts: Vec<Value> = images.iter().filter_map(|(_, d)| image_part(d)).collect();
        let (fresh, notes, inbox) = {
            let mut inner = lock(&self.inner);
            let fresh = inner.fresh;
            inner.fresh = false;
            (fresh, std::mem::take(&mut inner.notes), std::mem::take(&mut inner.carry))
        };
        let start = json!({"text": text, "parts": parts, "fresh": fresh, "notes": notes, "inbox": inbox, "cwd": self.cwd.display().to_string()});
        let exe = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("tokencode"));
        let spawned = Command::new(exe)
            .arg("_turn")
            .arg(&self.dir)
            .current_dir(&self.cwd)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn();
        let mut child = match spawned {
            Ok(child) => child,
            Err(e) => {
                self.emit(json!({"type": "turn_end", "status": "error", "summary": format!("the turn could not start: {e}")}));
                return false;
            }
        };
        let (Some(mut stdin), Some(stdout), Some(mut stderr)) = (child.stdin.take(), child.stdout.take(), child.stderr.take()) else {
            return false;
        };
        let _ = stdin.write_all((start.to_string() + "\n").as_bytes());
        let _ = stdin.flush();
        let (reply_tx, reply_rx) = mpsc::channel();
        *lock(&self.link) = Some(Link { child, stdin, replies: reply_rx });
        let err_reader = std::thread::spawn(move || {
            let mut text = String::new();
            let _ = stderr.read_to_string(&mut text);
            text
        });
        let mut end: Option<Value> = None;
        let mut tools = 0;
        for line in BufReader::new(stdout).lines() {
            let Ok(line) = line else { break };
            let Ok(msg) = serde_json::from_str::<Value>(&line) else { continue };
            if let Some(kind) = msg["ev"].as_str() {
                if kind == "tool_start" {
                    tools += 1;
                }
                self.observe(kind, &msg["data"]);
            } else if let Some(b) = msg["unqueued"].as_bool() {
                let _ = reply_tx.send(b);
            } else if !msg["end"].is_null() {
                end = Some(msg["end"].clone());
            }
        }
        let link = lock(&self.link).take();
        if let Some(mut link) = link {
            let _ = link.child.wait();
        }
        let stderr_text = err_reader.join().unwrap_or_default();
        let _ = tools;
        let Some(end) = end else {
            let detail = stderr_text.lines().last().unwrap_or("").to_string();
            self.emit(json!({"type": "turn_end", "status": "error",
                             "summary": format!("the turn's process stopped unexpectedly{}", if detail.is_empty() { String::new() } else { format!(": {detail}") })}));
            return false;
        };
        {
            let mut inner = lock(&self.inner);
            let mut notes: Vec<String> = end["notes"].as_array().into_iter().flatten().filter_map(|n| n.as_str().map(str::to_string)).collect();
            notes.append(&mut inner.notes);
            inner.notes = notes;
            let mut carry: Vec<(String, Vec<Value>)> = end["pending"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|p| (p[0].as_str().unwrap_or("").to_string(), p[1].as_array().cloned().unwrap_or_default()))
                .collect();
            carry.append(&mut inner.carry);
            inner.carry = carry;
        }
        match end["outcome"].as_str().unwrap_or("") {
            "cancelled" => {
                let (deferred, give_back) = {
                    let mut inner = lock(&self.inner);
                    (std::mem::take(&mut inner.deferred), inner.queued.clone())
                };
                let mut pending = std::mem::take(&mut lock(&self.inner).carry);
                pending.extend(deferred.into_iter().map(|(t, imgs)| (t, imgs.iter().filter_map(|(_, d)| image_part(d)).collect())));
                let dropped: Vec<&String> = pending.iter().map(|(t, _)| t).collect();
                let returned_images: Vec<Value> = pending
                    .iter()
                    .flat_map(|(_, parts)| parts.iter())
                    .map(|p| {
                        let url = p["image_url"].as_str().unwrap_or("");
                        json!({"name": "image", "data": url.split_once(',').map_or("", |(_, b)| b), "url": url})
                    })
                    .collect();
                lock(&self.inner).interrupted_event = Some(json!({"type": "turn_end", "status": "interrupted", "summary": "",
                    "not_sent": dropped, "give_back": give_back, "returned_images": returned_images, "kept": end["kept"]}));
                false
            }
            "busy" => {
                lock(&self.inner).elsewhere = true;
                self.emit(json!({"type": "turn_end", "status": "error", "not_sent": [text], "give_back": [text],
                                 "summary": "The model is working on this session in another TokenCode window or terminal; your message was not sent."}));
                false
            }
            "error" => {
                self.emit(json!({"type": "turn_end", "status": "error", "summary": end["summary"]}));
                false
            }
            _ => {
                let status = end["status"].as_str().unwrap_or("").to_string();
                let summary = if status != "replied" { end["summary"].clone() } else { json!("") };
                let elapsed = end["elapsed_s"].clone();
                self.emit(json!({"type": "turn_end", "status": status, "summary": summary, "elapsed_s": elapsed}));
                let mut payload = Map::new();
                payload.insert("session".into(), json!(self.dir.file_name().unwrap_or_default().to_string_lossy()));
                payload.insert("cwd".into(), json!(self.cwd.display().to_string()));
                payload.insert("status".into(), json!(status));
                payload.insert("elapsed_s".into(), elapsed);
                crate::hooks::run_event("post_turn", payload, Some(&self.cwd), false);
                let done = status == "replied" || status == "done";
                let title = done && {
                    let mut inner = lock(&self.inner);
                    let first = !inner.titling;
                    inner.titling = true;
                    first
                } && settings::load_settings().get("session_titles").and_then(Value::as_str) != Some("off");
                if title {
                    let me = Arc::clone(self);
                    std::thread::spawn(move || {
                        if let Some(title) = crate::suggestions::auto_title(&me.dir) {
                            me.emit(json!({"type": "title", "title": title}));
                        }
                    });
                }
                done
            }
        }
    }

    fn observe(self: &Arc<Self>, kind: &str, data: &Value) {
        match kind {
            "model_call" => self.emit(json!({"type": "model_call", "turn": data["turn"]})),
            "stream" => {
                if lock(&self.inner).retry.is_some() {
                    self.emit(json!({"type": "retry_end"}));
                }
                let d = &data["data"];
                match data["event"].as_str().unwrap_or("") {
                    "response.output_text.delta" => self.emit(json!({"type": "text", "delta": d.get("delta").cloned().unwrap_or(json!(""))})),
                    "response.reasoning_summary_text.delta" => {
                        self.emit(json!({"type": "reasoning", "delta": d.get("delta").cloned().unwrap_or(json!(""))}))
                    }
                    "response.output_item.done" | "response.completed" | "response.reasoning_summary_part.done" => {
                        self.emit(json!({"type": "block_end"}))
                    }
                    _ => {}
                }
            }
            "tool_start" => {
                self.emit(json!({"type": "tool_start", "name": data["name"], "args": data["args"]}));
                if data["name"] == "bash" {
                    self.follow_output(data["output"].as_str().map(PathBuf::from));
                }
            }
            "tool_end" => {
                if let Some(tail) = lock(&self.inner).tail.take() {
                    tail.store(true, std::sync::atomic::Ordering::SeqCst);
                }
                let result = crate::export::pystr(&data["result"]);
                let (output, ok, status) = if data["name"] == "bash" { webui::bash_parts(&result) } else { (result, true, String::new()) };
                self.emit(json!({"type": "tool_end", "name": data["name"], "output": clip(&output, OUTPUT_MAX), "ok": ok, "status": status}));
            }
            "compaction_start" => self.emit(json!({"type": "compaction_start"})),
            "compaction" | "compaction_failed" => {
                let state = self.state();
                self.emit(json!({"type": "compaction", "note": crate::export::compaction_note(data), "state": state}));
            }
            "transcript_edit" => {
                let state = self.state();
                let mut event = edit_event(data, data["when"] == "between turns");
                event["state"] = state;
                self.emit(event);
            }
            "delivered" => {
                let text = crate::export::pystr(&data["text"]);
                let (entry, pictures) = {
                    let mut inner = lock(&self.inner);
                    let entry = Self::forget_waiting(&mut inner, &text, "steer", false);
                    let pictures: Vec<String> = data["images"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter_map(|p| store_image(&self.dir, &part_bytes(p)).ok())
                        .map(|p| p.file_name().unwrap_or_default().to_string_lossy().into_owned())
                        .collect();
                    (entry, pictures)
                };
                self.emit(json!({"type": "user", "text": text, "queued": true, "queue_id": entry.map(|e| e["id"].clone()),
                                 "images": pictures.len(), "pictures": pictures}));
            }
            "changes" => self.emit(json!({"type": "changes", "files": data["files"], "commit": data["commit"], "to": data["to"]})),
            "retry" | "transport_fallback" => {
                let mut event = json!({"type": kind});
                for (k, v) in data.as_object().into_iter().flatten() {
                    event[k] = v.clone();
                }
                self.emit(event);
            }
            _ => {}
        }
    }

    /// While a command runs, its output as it comes, read from the file the runtime writes it to.
    fn follow_output(self: &Arc<Self>, path: Option<PathBuf>) {
        let Some(path) = path else { return };
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        lock(&self.inner).tail = Some(stop.clone());
        let c = Arc::clone(self);
        std::thread::spawn(move || {
            let mut pos = 0u64;
            let mut sent = 0usize;
            let mut skipped = false;
            let mut pending: Vec<u8> = Vec::new();
            while sent < OUTPUT_MAX {
                std::thread::sleep(TAIL_EVERY);
                let done = stop.load(std::sync::atomic::Ordering::SeqCst);
                let mut raw = Vec::new();
                if let Ok(mut f) = std::fs::File::open(&path) {
                    use std::io::Seek;
                    if f.seek(std::io::SeekFrom::Start(pos)).is_ok() {
                        let _ = Read::by_ref(&mut f).take((OUTPUT_MAX * 4) as u64).read_to_end(&mut raw);
                    }
                }
                pos += raw.len() as u64;
                pending.extend_from_slice(&raw);
                let cut = utf8_complete(&pending);
                let mut text = String::from_utf8_lossy(&pending[..cut]).into_owned();
                pending.drain(..cut);
                if !skipped {
                    match text.split_once('\n') {
                        Some((_, rest)) => {
                            text = rest.to_string();
                            skipped = true;
                        }
                        None => text.clear(),
                    }
                }
                if !text.is_empty() && !done {
                    sent += webui::char_len(&text);
                    c.emit(json!({"type": "tool_output", "delta": text}));
                }
                if done {
                    return;
                }
            }
        });
    }

    pub fn interrupt(&self) {
        let shell = lock(&self.inner).shell.clone();
        if let Some(shell) = shell {
            if let Some(pid) = *lock(&shell) {
                stop_group(pid);
            } else {
                *lock(&shell) = Some(-1);
            }
            return;
        }
        let first = {
            let mut inner = lock(&self.inner);
            if !inner.busy {
                return;
            }
            let first = !inner.stopping;
            inner.stopping = true;
            first
        };
        if first {
            self.emit(json!({"type": "stopping"}));
        }
        if let Some(link) = lock(&self.link).as_ref() {
            unsafe { libc::kill(link.child.id() as i32, libc::SIGINT) };
        }
    }

    // ---- the person's own commands ------------------------------------------------------------------------- //
    /// `!command`: run in the person's shell in the working directory; the model gets the output with the next
    /// message unless `share` is off.
    pub fn shell(&self, command: &str, share: bool) -> Result<Value, ControlError> {
        let command = command.trim().to_string();
        if command.is_empty() {
            return Err(ControlError::new("There is no command."));
        }
        let slot = Arc::new(Mutex::new(None::<i32>));
        {
            let mut inner = lock(&self.inner);
            if inner.shell.is_some() {
                return Err(ControlError::new("A shell command is already running. Stop it before starting another."));
            }
            inner.shell = Some(slot.clone());
        }
        self.invalidate_suggestion(true);
        self.emit(json!({"type": "shell_start", "command": command}));
        let max = self.config().number("tool_output_max_chars").filter(|n| *n != 0.0).unwrap_or(40000.0) as usize;
        let result = run_shell(&command, &self.cwd, max, &slot);
        lock(&self.inner).shell = None;
        let (rc, mut output, signalled) = result;
        if signalled {
            output.push_str("\n[stopped]");
        }
        if share {
            let shared = format!("I ran this command myself:\n$ {command}\n{}\n[exit {rc}]", output.trim_end());
            if self.busy() {
                self.queue_message(&shared, Vec::new());
            } else {
                self.with_agent(|agent| agent.add_user_context(&shared));
                self.mine();
            }
        }
        let event = json!({"type": "shell", "command": command, "rc": rc, "output": clip(output.trim_end_matches('\n'), OUTPUT_MAX), "shared": share});
        self.emit(event.clone());
        Ok(event)
    }

    /// The session's agent, between turns, for an edit of its transcript; harness notes it makes wait for the
    /// next turn.
    fn with_agent<T>(&self, f: impl FnOnce(&mut crate::agent::Agent) -> T) -> Option<T> {
        let mut agent = crate::agent::Agent::open(&self.dir).ok()?;
        agent.log_to_stderr = false;
        agent.start().ok()?;
        let out = f(&mut agent);
        agent.save_meta();
        let notes = std::mem::take(&mut agent.notes);
        lock(&self.inner).notes.extend(notes);
        Some(out)
    }

    pub fn add_note(&self, note: String) {
        lock(&self.inner).notes.push(note);
    }

    /// A diff of the working directory: between two checkpoints of a turn, or since the person's last message.
    pub fn changes(&self, commit: Option<&str>, to: Option<&str>) -> Result<Value, ControlError> {
        let mut snaps = self.snapshots();
        if let Some(off) = &snaps.disabled {
            return Ok(json!({"off": off, "files": [], "patch": "", "label": ""}));
        }
        let mut label = String::new();
        let commit = match commit {
            Some(c) => c.to_string(),
            None => {
                let entries = snaps.entries();
                let Some(last) = entries.last() else { return Ok(json!({"files": [], "patch": "", "label": ""})) };
                label = last["label"].as_str().unwrap_or("").to_string();
                last["commit"].as_str().unwrap_or("").to_string()
            }
        };
        match snaps.diff(&commit, to, 400_000, "") {
            Ok(mut found) => {
                found["label"] = json!(label);
                Ok(found)
            }
            Err(e) => Err(ControlError {
                message: "The saved checkpoint for these changes could not be read, so they cannot be shown here. The Git panel still shows the folder's uncommitted changes.".into(),
                detail: e.to_string(),
            }),
        }
    }

    fn undone_note(&self, label: &str, done: &[(String, String)]) {
        if done.is_empty() {
            return;
        }
        let mut files = done.iter().take(20).map(|(_, p)| p.as_str()).collect::<Vec<_>>().join(", ");
        if done.len() > 20 {
            files.push_str(&format!(" and {} more", done.len() - 20));
        }
        self.add_note(format!(
            "[harness] the user undid the file changes made since their message “{label}”; these files are back to their earlier state: {files}."
        ));
    }

    pub fn undo(&self) -> Result<Value, ControlError> {
        self.idle()?;
        self.invalidate_suggestion(true);
        let mut snaps = self.snapshots();
        if let Some(off) = snaps.disabled.clone() {
            return Err(ControlError::new(off));
        }
        let entries = snaps.entries();
        let Some(last_entry) = entries.last().cloned() else { return Err(ControlError::new("Nothing to undo in this session.")) };
        let (last, done) = match snaps.undo(true) {
            Ok(Some(found)) => found,
            Ok(None) => (last_entry, Vec::new()),
            Err(e) => return Err(ControlError::new(format!("The files could not be restored: {e}"))),
        };
        let label = last["label"].as_str().unwrap_or("").to_string();
        self.undone_note(&label, &done);
        Ok(json!({"label": label, "files": done.iter().map(|(s, p)| json!({"status": s, "path": p})).collect::<Vec<_>>()}))
    }

    pub fn revert_files(&self, paths: &[String]) -> Result<Value, ControlError> {
        self.idle()?;
        self.invalidate_suggestion(true);
        let mut snaps = self.snapshots();
        if let Some(off) = snaps.disabled.clone() {
            return Err(ControlError::new(off));
        }
        let entries = snaps.entries();
        let Some(last) = entries.last().cloned() else {
            return Err(ControlError::new("There is no checkpoint to put these files back to."));
        };
        let done = snaps.restore_paths(last["commit"].as_str().unwrap_or(""), paths).map_err(|e| ControlError {
            message: "The files could not be put back: the saved checkpoint could not be read.".into(),
            detail: e.to_string(),
        })?;
        let label = last["label"].as_str().unwrap_or("").to_string();
        self.undone_note(&label, &done);
        Ok(json!({"label": label, "files": done.iter().map(|(s, p)| json!({"status": s, "path": p})).collect::<Vec<_>>()}))
    }

    fn messages(&self) -> Vec<Value> {
        read_json(&self.dir.join("messages.json")).and_then(|v| v.as_array().cloned()).unwrap_or_default()
    }

    fn save_messages(&self, records: &[Value]) {
        let _ = std::fs::write(self.dir.join("messages.json"), pyjson::indented(&Value::Array(records.to_vec())) + "\n");
    }

    /// Where the transcript goes back to: before the message's item. None when a context edit took it out.
    fn cut_point(items: &[Value], record: Option<&Value>, text: &str, nth: usize) -> Option<usize> {
        let snippet: String = text.trim().chars().take(200).collect();
        let found: Vec<usize> = items
            .iter()
            .enumerate()
            .filter(|(_, item)| !snippet.is_empty() && webui::user_item_text(item).contains(&snippet))
            .map(|(i, _)| i)
            .collect();
        if let Some(record) = record {
            let at = crate::config::int_of(&record["items"]).max(0) as usize;
            if found.iter().any(|&i| at <= i && i <= at + 2) {
                return Some(at);
            }
        }
        if found.is_empty() {
            None
        } else {
            Some(found[nth.min(found.len() - 1)])
        }
    }

    fn first_lines(shown: &[Map<String, Value>]) -> Vec<String> {
        shown.iter().map(|e| e["text"].as_str().unwrap_or("").trim().lines().next().unwrap_or("").to_string()).collect()
    }

    pub fn rewind_preview(&self, n: i64) -> Result<Value, ControlError> {
        self.idle()?;
        let shown = asked(&self.dir);
        let records = self.messages();
        if n < 0 || n as usize >= shown.len() {
            return Err(ControlError::new("There is no such message to go back to."));
        }
        let at = n - (shown.len() as i64 - records.len() as i64);
        let record = (at >= 0 && (at as usize) < records.len()).then(|| records[at as usize].clone());
        let mut snaps = self.snapshots();
        let commit = record.as_ref().and_then(|r| r["commit"].as_str().filter(|c| !c.is_empty()).map(str::to_string));
        if snaps.disabled.is_some() || commit.is_none() {
            return Ok(json!({"files": [], "off": snaps.disabled.clone().unwrap_or_else(|| "No saved file checkpoint for this message.".into())}));
        }
        match snaps.preview_restore_to(&commit.unwrap_or_default()) {
            Ok(files) => Ok(json!({"files": files})),
            Err(e) => Ok(json!({"files": [], "off": e.to_string()})),
        }
    }

    /// Back to before the person's message number `n`: the "conversation", the "code", or "both".
    pub fn rewind(&self, n: i64, what: &str) -> Result<Value, ControlError> {
        self.idle()?;
        self.invalidate_suggestion(true);
        let shown = asked(&self.dir);
        if n < 0 || n as usize >= shown.len() || !matches!(what, "conversation" | "code" | "both") {
            return Err(ControlError::new("There is no such message to go back to."));
        }
        let n = n as usize;
        let records = self.messages();
        let offset = shown.len() as i64 - records.len() as i64;
        let ri = n as i64 - offset;
        let record = (ri >= 0 && (ri as usize) < records.len()).then(|| records[ri as usize].clone());
        let firsts = Self::first_lines(&shown);
        let text = shown[n]["text"].as_str().unwrap_or("").to_string();
        let nth = firsts[..n].iter().filter(|f| **f == firsts[n]).count();
        let items = transcript_items(&self.dir);
        let cut = Self::cut_point(&items, record.as_ref(), &text, nth);
        let mut snaps = self.snapshots();
        let commit = record.as_ref().and_then(|r| r["commit"].as_str().filter(|c| !c.is_empty()).map(str::to_string));
        let mut changes: Vec<(String, String)> = match (&commit, &snaps.disabled) {
            (Some(c), None) => snaps.changes_since(c).unwrap_or_default(),
            _ => Vec::new(),
        };
        let code = what == "code" || what == "both";
        let talk = what == "conversation" || what == "both";
        if talk && cut.is_none() {
            return Err(ControlError::new("A context edit took this message out of the transcript; only the files can go back."));
        }
        if code && !talk && changes.is_empty() {
            return Err(ControlError::new("The files have not changed since this message."));
        }
        let listing = |changes: &[(String, String)]| {
            let more = if changes.len() > 20 { format!(" and {} more", changes.len() - 20) } else { String::new() };
            changes.iter().take(20).map(|(_, p)| p.as_str()).collect::<Vec<_>>().join(", ") + &more
        };
        let mut listed = listing(&changes);
        if code && record.is_some() && !changes.is_empty() {
            changes = snaps
                .restore_to(commit.as_deref().unwrap_or(""), true)
                .map_err(|e| ControlError::new(format!("The files could not be restored: {e}")))?;
            listed = listing(&changes);
        }
        if let (true, Some(cut)) = (talk, cut) {
            self.with_agent(|agent| {
                agent.items.truncate(cut);
                agent.save_transcript(true);
                agent.journal("rewind", json!({"users": n}));
                agent.save_meta();
            });
            self.mine();
            let keep = (n as i64 - offset).max(0) as usize;
            self.save_messages(&records[..keep.min(records.len())]);
            let mut inner = lock(&self.inner);
            inner.fresh = inner.fresh || cut == 0;
            drop(inner);
            if !code && !changes.is_empty() {
                self.add_note(format!(
                    "[harness] the user rewound the conversation to before one of their messages; the files kept the changes made after it: {listed}."
                ));
            }
        } else if code && !changes.is_empty() {
            let first: String = firsts[n].chars().take(80).collect();
            self.add_note(format!("[harness] the user put the files back as they were before their message “{first}”: {listed}."));
        }
        Ok(json!({"text": if talk { text } else { String::new() }, "files": if code { changes.len() } else { 0 }, "conversation": talk}))
    }

    /// A new session holding this one up to the end of the turn the person's message number `n` started.
    pub fn branch(&self, n: i64) -> Result<PathBuf, ControlError> {
        self.idle()?;
        let shown = asked(&self.dir);
        if n < 0 || n as usize >= shown.len() {
            return Err(ControlError::new("There is no such reply to branch from."));
        }
        let n = n as usize;
        let records = self.messages();
        let offset = shown.len() as i64 - records.len() as i64;
        let mut items = transcript_items(&self.dir);
        let kept_n = (n as i64 + 1 - offset).max(0) as usize;
        let kept: Vec<Value> = records[..kept_n.min(records.len())].to_vec();
        if n + 1 < shown.len() {
            let nxt = n + 1;
            let ri = nxt as i64 - offset;
            let record = (ri >= 0 && (ri as usize) < records.len()).then(|| records[ri as usize].clone());
            let firsts = Self::first_lines(&shown);
            let nth = firsts[..nxt].iter().filter(|f| **f == firsts[nxt]).count();
            let cut = Self::cut_point(&items, record.as_ref(), shown[nxt]["text"].as_str().unwrap_or(""), nth).ok_or_else(|| {
                ControlError::new("A context edit took the next message out of the transcript, so the conversation cannot be cut after this reply.")
            })?;
            items.truncate(cut);
        }
        let info = info_map(&self.dir);
        let project = project_path(&info).is_some();
        let d = session::create(&self.cwd, true, &Map::new(), project).map_err(ControlError::new)?;
        for name in ["config.json", "prompt.md", "snapshots.json"] {
            if self.dir.join(name).exists() {
                let _ = std::fs::copy(self.dir.join(name), d.join(name));
            }
        }
        for name in ["images", "snapshots.git"] {
            if self.dir.join(name).is_dir() {
                let _ = copy_tree(&self.dir.join(name), &d.join(name));
            }
        }
        let _ = std::fs::create_dir_all(d.join("log"));
        let journal = self.dir.join("log").join("journal.jsonl");
        if journal.exists() {
            let _ = std::fs::copy(&journal, d.join("log").join("journal.jsonl"));
        }
        let meta = session_meta(&self.dir);
        if n + 1 < shown.len() {
            let turn = meta.get("turn").cloned().unwrap_or(json!(0));
            let line = pyjson::default(&json!({"ts": pyjson::round(now(), 3), "turn": turn, "kind": "rewind", "users": n + 1}));
            let _ = home::append_line(&d.join("log").join("journal.jsonl"), &line);
        }
        let _ = std::fs::write(d.join("messages.json"), pyjson::indented(&Value::Array(kept)) + "\n");
        let _ = std::fs::create_dir_all(d.join(".state"));
        let mut meta = meta;
        meta.insert("status".into(), json!("idle"));
        meta.insert("finish_summary".into(), Value::Null);
        let _ = std::fs::write(d.join(".state").join("meta.json"), pyjson::indented_ascii(&Value::Object(meta)) + "\n");
        if let Ok(mut copy) = crate::agent::Agent::open(&d) {
            copy.log_to_stderr = false;
            let _ = copy.start();
            copy.items = items;
            copy.save_transcript(true);
            copy.save_meta();
        }
        let title = info.get("title").and_then(Value::as_str).filter(|t| !t.is_empty()).unwrap_or("Untitled").to_string();
        let title = if title.ends_with("(branch)") { title } else { format!("{title} (branch)") };
        let _ = session::set_title(&d, &title);
        Ok(d)
    }

    /// An image a reply shows (`![...](path)`), only from the working, session or temporary directories.
    pub fn image_file(&self, raw: &str) -> Result<(Vec<u8>, &'static str), (u16, &'static str)> {
        let workdir = self.workdir();
        let raw = raw.strip_prefix("file://").unwrap_or(raw);
        let path = expand_user(raw);
        let path = if path.is_absolute() { path } else { workdir.join(path) };
        let path = std::fs::canonicalize(&path).unwrap_or(path);
        let roots = roots(&workdir, &self.dir);
        if !roots.iter().any(|r| path.starts_with(r)) || !path.is_file() {
            return Err((404, "No such image here."));
        }
        if std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0) > 20_000_000 {
            return Err((413, "The image is too large to show."));
        }
        let data = std::fs::read(&path).map_err(|_| (404, "No such image here."))?;
        let kind = crate::export::image_mime(&data);
        if kind.is_empty() {
            return Err((404, "That is not an image."));
        }
        Ok((data, kind))
    }

    /// The transcript the model edits, item by item, for looking at.
    pub fn context(&self) -> Value {
        let items = transcript_items(&self.dir);
        let mut rows: Vec<Value> = items.iter().map(webui::item_summary).collect();
        let total: u64 = rows.iter().map(|r| r["chars"].as_u64().unwrap_or(0)).sum::<u64>().max(1);
        let meta = session_meta(&self.dir);
        let tokens = meta.get("last_context_tokens").and_then(Value::as_i64).unwrap_or(0);
        for r in &mut rows {
            let chars = r["chars"].as_u64().unwrap_or(0) as f64;
            r["tokens"] = json!(if tokens != 0 { (tokens as f64 * chars / total as f64).round_ties_even() as i64 } else { (chars / 4.0).round_ties_even() as i64 });
        }
        json!({"items": rows, "tokens": tokens, "window": self.config().get("context_window"),
               "path": self.dir.join("transcript.json").display().to_string()})
    }

    /// The model or reasoning effort of this session (and, like /model, of new ones), and its other options.
    pub fn configure(&self, key: &str, value: Value) -> Result<(), ControlError> {
        let value = value;
        if key == "reasoning_effort" && !value.as_str().is_some_and(|v| webui::EFFORTS.contains(&v)) {
            return Err(ControlError::new(format!("The effort is one of {}.", webui::EFFORTS.join(", "))));
        }
        if key == "progress_updates" || key == "next_question" {
            if !value.is_boolean() {
                return Err(ControlError::new(format!("{key} must be true or false.")));
            }
        } else if key == "compaction" {
            crate::compaction::validate(&value).map_err(ControlError::new)?;
        } else if !(key == "model" || key == "reasoning_effort") || !value.as_str().is_some_and(|v| !v.is_empty()) {
            return Err(ControlError::new(format!("{key} cannot be set here.")));
        }
        {
            let mut inner = lock(&self.inner);
            if inner.busy {
                inner.pending.insert(key.to_string(), value);
                return Ok(());
            }
        }
        crate::suggestions::cancel(&self.dir);
        let cfg = self.config();
        let mut changes = Map::new();
        changes.insert(key.to_string(), value.clone());
        if key == "model" {
            let model = value.as_str().unwrap_or("");
            if let Some(gw) = cfg.get("gateway").as_object().filter(|g| !g.is_empty()) {
                let route = settings::gateway_route(model, gw);
                let provider = ProviderKind::of(&cfg).map(|p| p.name()).unwrap_or("");
                if route.get("provider").and_then(Value::as_str).is_some_and(|p| p != provider) {
                    return Err(ControlError::new(
                        "Switching this session to a model of another API is not supported by tokencode yet; start a new conversation with that model.",
                    ));
                }
                changes.extend(route);
            }
            let raw = read_json(&self.dir.join("config.json")).and_then(|v| v.as_object().cloned()).unwrap_or_default();
            changes.extend(settings::model_changes(&raw, model));
        }
        let path = self.dir.join("config.json");
        let mut raw = read_json(&path).and_then(|v| v.as_object().cloned()).unwrap_or_default();
        raw.extend(changes);
        let _ = std::fs::write(&path, pyjson::indented_ascii(&Value::Object(raw.clone())) + "\n");
        self.mine();
        if key == "model" || key == "reasoning_effort" {
            save_session_setting(&raw, key, value);
        } else {
            let _ = settings::save_setting(key, value);
        }
        Ok(())
    }
}

/// A model chosen in a session of an older connection must not overwrite a different new-session default.
fn save_session_setting(config: &Map<String, Value>, key: &str, value: Value) {
    let Ok(_lock) = settings::lock() else { return };
    let Ok(mut data) = settings::read_settings() else { return };
    if let Some(active) = data.get("active_connection").filter(|v| truthy(v)) {
        if config.get("connection_id") != Some(active) {
            return;
        }
    }
    let null = Value::Null;
    if config.get("gateway").unwrap_or(&null) != data.get("gateway").unwrap_or(&null) {
        return;
    }
    if !config.get("gateway").is_some_and(truthy) && !crate::connections::same_identity(config, &data) {
        return;
    }
    data.insert(key.to_string(), value);
    settings::sync_connection(&mut data);
    let _ = settings::write_settings(&data);
}

fn utf8_complete(bytes: &[u8]) -> usize {
    match std::str::from_utf8(bytes) {
        Ok(_) => bytes.len(),
        Err(e) if e.error_len().is_none() => e.valid_up_to(),
        Err(_) => bytes.len(),
    }
}

pub fn expand_user(raw: &str) -> PathBuf {
    if raw == "~" {
        return home::user_home();
    }
    match raw.strip_prefix("~/") {
        Some(rest) => home::user_home().join(rest),
        None => PathBuf::from(raw),
    }
}

/// Where a reply may point at files: the working, session and temporary directories.
pub fn roots(workdir: &Path, dir: &Path) -> Vec<PathBuf> {
    let tmp = std::env::var("TMPDIR").ok().filter(|t| !t.is_empty()).map(PathBuf::from).unwrap_or_else(|| PathBuf::from("/tmp"));
    [workdir.to_path_buf(), dir.to_path_buf(), tmp, PathBuf::from("/tmp")]
        .into_iter()
        .map(|p| std::fs::canonicalize(&p).unwrap_or(p))
        .collect()
}

fn copy_tree(from: &Path, to: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(to)?;
    for entry in std::fs::read_dir(from)? {
        let entry = entry?;
        let target = to.join(entry.file_name());
        if entry.file_type()?.is_dir() {
            copy_tree(&entry.path(), &target)?;
        } else {
            std::fs::copy(entry.path(), target)?;
        }
    }
    Ok(())
}

fn stop_group(pid: i32) {
    unsafe { libc::killpg(pid, libc::SIGTERM) };
    for _ in 0..40 {
        if unsafe { libc::kill(pid, 0) } != 0 {
            return;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    unsafe { libc::killpg(pid, libc::SIGKILL) };
}

/// The person's own `!command`, in a process group of its own so that stopping it stops what it started.
/// Returns (exit code, output truncated in the middle, whether it was stopped by a signal).
fn run_shell(command: &str, cwd: &Path, max_chars: usize, slot: &Arc<Mutex<Option<i32>>>) -> (i32, String, bool) {
    use std::os::unix::process::{CommandExt, ExitStatusExt};
    let (mut reader, writer) = match std::io::pipe() {
        Ok(pair) => pair,
        Err(e) => return (127, e.to_string(), false),
    };
    let both = writer.try_clone().map(Stdio::from);
    let spawned = both.and_then(|both| {
        Command::new("bash")
            .args(["-lc", command])
            .current_dir(cwd)
            .stdin(Stdio::null())
            .stdout(Stdio::from(writer))
            .stderr(both)
            .process_group(0)
            .spawn()
    });
    let mut child = match spawned {
        Ok(c) => c,
        Err(e) => return (127, e.to_string(), false),
    };
    let pid = child.id() as i32;
    let cancelled = { std::mem::replace(&mut *lock(slot), Some(pid)) == Some(-1) };
    if cancelled {
        stop_group(pid);
    }
    let mut buf = Vec::new();
    let _ = reader.read_to_end(&mut buf);
    let status = child.wait();
    let (rc, signalled) = match status {
        Ok(s) => match (s.code(), s.signal()) {
            (Some(c), _) => (c, false),
            (None, Some(sig)) => (-sig, true),
            _ => (-1, true),
        },
        Err(_) => (-1, true),
    };
    let text = String::from_utf8_lossy(&buf).into_owned();
    (rc, crate::agent::transcript::truncate_middle(&text, max_chars, None), signalled)
}
