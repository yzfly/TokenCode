//! The runtime: one loop that sends the conversation to the model, runs the tools it calls, and appends the
//! results; the model decides everything else, including what stays in its context.
//!
//! A run lives in a session directory with FreeHand's layout:
//!   prompt.md         system prompt, loaded at start
//!   config.json       runtime settings, loaded at start
//!   task.md           the task statement (first user message of a headless run)
//!   transcript.json   the items sent to the model, rewritten after every turn; an edited file replaces the
//!                     in-memory transcript before the next call (reverted, with the error shown, if the API rejects it)
//!   log/              journal.jsonl, harness.log, outputs/ (full tool outputs), result.md
//!   .state/           meta.json (counters, hashes), transcript.last_good.json, session.lock, last_error.txt
//! The call trace (calltrace.rs) is kept outside this tree, where the model does not look for what it removed.

pub mod failures;
pub mod transcript;

use crate::auth::{self, AuthError};
use crate::calltrace::{trace_dir, Trace};
use crate::cancel;
use crate::compaction;
use crate::config::{number, truthy, Config};
use crate::home::{self, append_line, local_time, now, read_json, sha256_hex, write_json, FileLock};
use crate::hooks::SessionHooks;
use crate::pricing;
use crate::progress;
use crate::providers::{self, http::NetError, Exchange, ProviderKind, Request, SendError};
use crate::pyjson;
use crate::shellenv;
use failures::{error_detail, failure_text, image_input_error, ModelError, USAGE_LIMIT_CODE};
use serde_json::{json, Map, Value};
use std::fs;
use std::io::{Read, Seek, SeekFrom};
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

pub const VERSION: &str = "0.1.1";
const RETRY_DELAY_S: f64 = 0.2;
const CONNECTION_RETRY_DELAY_S: f64 = 5.0;
const LOCAL_REFUSED_TRIES: u32 = 3;
const WHOLE_OUTPUT_BYTES: u64 = 4_000_000;
pub const NO_RESULT: &str = "[harness] this tool call has no result: the agent process stopped before it returned";

/// What ends a turn early.
#[derive(Debug)]
pub enum Stop {
    /// The person interrupted (Ctrl-C).
    Cancelled,
    /// A model call failed for good.
    Model(ModelError),
    /// The credentials cannot be used without signing in again.
    NeedLogin(String),
}

impl From<ModelError> for Stop {
    fn from(err: ModelError) -> Stop {
        Stop::Model(err)
    }
}

/// A turn's end: its status ("done", "replied", "error", "stopped_max_turns", ...) and summary or reply.
pub struct Outcome {
    pub status: String,
    pub summary: String,
}

impl Outcome {
    fn new(status: &str, summary: impl Into<String>) -> Outcome {
        Outcome { status: status.to_string(), summary: summary.into() }
    }
}

/// A display of what the agent does: model calls, streamed text, tools, edits, retries, log lines.
pub type Observer = Box<dyn FnMut(&str, &Value)>;

pub type Inbox = std::sync::Arc<std::sync::Mutex<Vec<(String, Vec<Value>)>>>;

/// The parts of the agent a request in flight writes to.
struct Wire {
    trace: Trace,
    req: Option<i64>,
    summary: String,
    pending_summaries: Vec<String>,
    compacting: bool,
    turn: i64,
    observer: Option<Observer>,
}

impl Wire {
    fn observe(&mut self, kind: &str, data: Value) {
        if let Some(observer) = self.observer.as_mut() {
            observer(kind, &data);
        }
    }
}

impl Exchange for Wire {
    fn sending(&mut self, body: &Value, key: &str, cache_points: Option<&[usize]>) {
        self.req = Some(self.trace.request(body, key, self.turn, cache_points));
    }

    fn on_stream(&mut self, kind: &str, data: &Value) -> Result<(), SendError> {
        if cancel::requested() {
            return Err(SendError::Cancelled);
        }
        if self.compacting {
            return Ok(());
        }
        if kind == "response.reasoning_summary_text.delta" {
            self.summary.push_str(data["delta"].as_str().unwrap_or_default());
        } else if kind == "response.reasoning_summary_part.done" && !self.summary.is_empty() {
            let summary = std::mem::take(&mut self.summary);
            let mut fields = Map::new();
            fields.insert("text".into(), json!(summary));
            self.trace.note(self.req, "summary", fields);
            // A failed attempt's thoughts must not reappear after reloading the conversation.
            self.pending_summaries.push(summary.chars().take(20000).collect());
        }
        self.observe("stream", json!({"event": kind, "data": data}));
        Ok(())
    }

    fn cancelled(&self) -> bool {
        cancel::requested()
    }
}

/// The request a compaction sends: its own items, prompt and settings, the agent's transport and accounting.
struct SummaryRequest {
    prompt: &'static str,
    cfg: Config,
    items: Vec<Value>,
    request_ends: Vec<usize>,
}

pub struct Agent {
    pub h: PathBuf,
    log_dir: PathBuf,
    state_dir: PathBuf,
    out_dir: PathBuf,
    pub cfg: Config,
    pub prompt: String,
    pub items: Vec<Value>,
    transcript_sha: String,
    saved_len: usize,
    saved_bytes: usize,
    /// An edited transcript the API has not yet accepted.
    edited_pending: bool,
    /// The estimated context after an edit, until a request reports usage.
    context_est: Option<i64>,
    /// Harness notes queued for the next turn.
    pub notes: Vec<String>,
    /// Messages sent while a turn runs, with their image parts, delivered before the model's next step. Shared so
    /// another thread can add to it while the turn runs.
    pub inbox: Inbox,
    pub meta: Map<String, Value>,
    wire: Wire,
    summary_request: Option<SummaryRequest>,
    request_ends: Vec<usize>,
    no_stream_options: bool,
    retry_waited: f64,
    pub hooks: Option<SessionHooks>,
    pub log_to_stderr: bool,
    pub login_hint: String,
    user: String,
    pub provider: ProviderKind,
}

fn user_name() -> String {
    for var in ["LOGNAME", "USER", "LNAME", "USERNAME"] {
        if let Ok(name) = std::env::var(var) {
            if !name.is_empty() {
                return name;
            }
        }
    }
    let pw = unsafe { libc::getpwuid(libc::getuid()) };
    if pw.is_null() {
        return "the current user".into();
    }
    unsafe { std::ffi::CStr::from_ptr((*pw).pw_name) }.to_string_lossy().into_owned()
}

fn int(v: &Value) -> i64 {
    number(v).unwrap_or(0.0) as i64
}

fn add_int(meta: &mut Map<String, Value>, key: &str, n: i64) {
    let cur = meta.get(key).map_or(0, int);
    meta.insert(key.into(), json!(cur + n));
}

fn add_float(meta: &mut Map<String, Value>, key: &str, x: f64) {
    let cur = meta.get(key).and_then(number).unwrap_or(0.0);
    meta.insert(key.into(), json!(cur + x));
}

fn retry_delay(attempt: u32) -> f64 {
    let jitter = 0.9 + 0.2 * (u32::from_str_radix(&home::random_hex(4), 16).unwrap_or(0) as f64 / u32::MAX as f64);
    RETRY_DELAY_S * 2f64.powi(attempt.min(32) as i32) * jitter
}

fn interrupted_problem() -> String {
    "the connection was cut before the reply was finished".into()
}

impl Agent {
    pub fn open(root: &Path) -> std::io::Result<Agent> {
        let log_dir = root.join("log");
        let state_dir = root.join(".state");
        let out_dir = log_dir.join("outputs");
        for d in [&log_dir, &state_dir, &out_dir] {
            fs::create_dir_all(d)?;
        }
        let meta = json!({
            "turn": 0, "t0": now(), "status": "running", "finish_summary": null, "model_calls": 0,
            "input_tokens": 0, "cached_tokens": 0, "cache_write_tokens": 0, "output_tokens": 0, "reasoning_tokens": 0,
            "cost_usd": 0.0, "last_context_tokens": 0, "model_latency_s": 0.0, "throttle_waits": 0, "throttle_wait_s": 0.0,
            "tool_calls": 0, "bash_calls": 0, "patches": 0, "images": 0, "restarts": 0, "crashes": 0, "transcript_edits": 0,
            "config_reloads": 0, "prompt_reloads": 0, "src_hash": "", "transcript_sha": "", "version": VERSION,
            "cost_known": true, "session_id": home::uuid4_hex(), "auth": null,
        });
        Ok(Agent {
            h: root.to_path_buf(),
            log_dir,
            state_dir,
            out_dir,
            cfg: Config::defaults(),
            prompt: String::new(),
            items: Vec::new(),
            transcript_sha: String::new(),
            saved_len: 0,
            saved_bytes: 0,
            edited_pending: false,
            context_est: None,
            notes: Vec::new(),
            inbox: Inbox::default(),
            meta: meta.as_object().cloned().unwrap_or_default(),
            wire: Wire {
                trace: Trace::open(&trace_dir(root)),
                req: None,
                summary: String::new(),
                pending_summaries: Vec::new(),
                compacting: false,
                turn: 0,
                observer: None,
            },
            summary_request: None,
            request_ends: Vec::new(),
            no_stream_options: false,
            retry_waited: 0.0,
            hooks: None,
            log_to_stderr: true,
            login_hint: "`tokencode login`".into(),
            user: user_name(),
            provider: ProviderKind::Responses,
        })
    }

    pub fn set_observer(&mut self, observer: Observer) {
        self.wire.observer = Some(observer);
    }

    pub fn tools(&self) -> Value {
        transcript::tool_specs(&self.user)
    }

    fn turn(&self) -> i64 {
        self.meta.get("turn").map_or(0, int)
    }

    fn set_turn(&mut self, turn: i64) {
        self.meta.insert("turn".into(), json!(turn));
        self.wire.turn = turn;
    }

    // ---- files ---------------------------------------------------------------------------------------------- //
    pub fn log(&mut self, msg: &str) {
        let line = format!("{} {msg}", local_time(now()).clock());
        let _ = append_line(&self.log_dir.join("harness.log"), &line);
        if self.log_to_stderr {
            eprintln!("{line}");
        }
        self.observe("log", json!({"message": msg}));
    }

    pub fn observe(&mut self, kind: &str, data: Value) {
        self.wire.observe(kind, data);
    }

    pub fn journal(&mut self, kind: &str, fields: Value) {
        let mut rec = Map::new();
        rec.insert("ts".into(), json!(pyjson::round(now(), 3)));
        rec.insert("turn".into(), json!(self.turn()));
        rec.insert("kind".into(), json!(kind));
        if let Value::Object(fields) = fields {
            rec.extend(fields);
        }
        let _ = append_line(&self.log_dir.join("journal.jsonl"), &pyjson::unicode(&Value::Object(rec)));
    }

    pub fn load_config(&mut self) {
        let p = self.h.join("config.json");
        let raw = match fs::read(&p) {
            Ok(raw) => raw,
            Err(_) => write_json(&p, &Value::Object(crate::config::default_config())).unwrap_or_default(),
        };
        let parsed: Result<Map<String, Value>, String> = String::from_utf8(raw)
            .map_err(|e| e.to_string())
            .and_then(|text| serde_json::from_str::<Value>(&text).map_err(|e| e.to_string()))
            .and_then(|data| match data {
                Value::Object(data) => Ok(data),
                _ => Err("config.json must be a JSON object".into()),
            })
            .and_then(|data| {
                compaction::validate(data.get("compaction").unwrap_or(&Value::Null))?;
                if data.get("progress_updates").is_some_and(|v| !v.is_boolean()) {
                    return Err("progress_updates must be true or false".into());
                }
                Ok(data)
            });
        match parsed {
            Ok(data) => {
                let mut cfg = Config::defaults();
                cfg.update(&data);
                self.cfg = cfg;
            }
            Err(e) => self.notes.push(format!("[harness] config.json is not valid JSON ({e}); the previous settings stay in effect.")),
        }
    }

    pub fn load_prompt(&mut self) {
        let p = self.h.join("prompt.md");
        let raw = fs::read(&p).unwrap_or_else(|_| {
            let raw = b"You are a coding agent.\n".to_vec();
            let _ = fs::write(&p, &raw);
            raw
        });
        // The prompt names the transcript by its real path, and an image in the words of the transcript's API.
        self.prompt = String::from_utf8_lossy(&raw)
            .replace("{transcript_path}", &self.h.join("transcript.json").display().to_string())
            .replace("{image_part}", self.provider.image_part());
        if self.cfg.get("progress_updates") == &Value::Bool(true) {
            self.prompt.push_str(progress::PROMPT);
        }
    }

    /// A harness note to the model where the API takes one.
    pub fn append_note(&mut self, text: &str) {
        let model = self.cfg.model();
        self.provider.add_note(&mut self.items, &model, text);
    }

    fn flush_notes(&mut self) {
        if !self.notes.is_empty() {
            let text = std::mem::take(&mut self.notes).join("\n");
            self.append_note(&text);
        }
    }

    /// Gives tool calls left without a result (a crash mid-turn) an error result, so the next request is valid.
    pub fn repair_tool_pairs(&mut self) -> usize {
        let added = self.provider.pair_calls(&mut self.items, NO_RESULT);
        if added > 0 {
            self.notes.push(format!(
                "[harness] {added} tool call(s) had no result because the agent process stopped before they returned; each got an error result. Re-run them if still needed."
            ));
            self.journal("tool_result_repair", json!({"added": added}));
            self.save_transcript(true);
            self.save_meta();
        }
        added
    }

    /// A response a safety classifier stopped ends the turn: none of it is kept or run, and it is not retried.
    fn handle_refusal(&mut self, resp: &Value) -> Option<String> {
        let mut details = resp.get("refusal").filter(|v| !v.is_null()).cloned();
        if details.is_none() {
            let refused = resp["output"].as_array().is_some_and(|out| {
                out.iter().any(|item| {
                    item["type"] == "message" && item["content"].as_array().is_some_and(|c| c.iter().any(|p| p["type"] == "refusal"))
                })
            });
            if refused {
                details = Some(json!({"type": "refusal"}));
            }
        }
        let details = details?;
        let category = details.get("category").filter(|c| truthy(c)).cloned();
        let blocks = resp["output"].as_array().map_or(0, Vec::len);
        self.journal("refusal", json!({"details": details, "discarded_blocks": blocks}));
        let mut fields = Map::new();
        fields.insert("category".into(), category.clone().unwrap_or(Value::Null));
        fields.insert("discarded_blocks".into(), json!(blocks));
        let req = self.wire.req;
        self.wire.trace.note(req, "refusal", fields);
        let cat = category.as_ref().map(|c| c.as_str().map_or_else(|| pyjson::default(c), str::to_string));
        let model = self.cfg.model();
        self.log(&format!("classifier refusal [{}] on {model}: stopped", cat.as_deref().unwrap_or("unknown")));
        Some(format!(
            "the model's safety classifier declined this turn{}; nothing from that response was kept or run",
            cat.map(|c| format!(" ({c})")).unwrap_or_default()
        ))
    }

    pub fn save_transcript(&mut self, good: bool) {
        self.meta.insert("transcript_edit_pending".into(), json!(self.edited_pending));
        let path = self.h.join("transcript.json");
        let raw = write_json(&path, &json!({"items": self.items})).unwrap_or_default();
        self.saved_bytes = raw.len();
        self.transcript_sha = sha256_hex(&raw);
        self.saved_len = self.items.len();
        self.meta.insert("transcript_sha".into(), json!(self.transcript_sha));
        // An edited transcript becomes "last good" only once the API has accepted it; a crashed turn never does.
        if good && !self.edited_pending {
            let _ = fs::copy(&path, self.state_dir.join("transcript.last_good.json"));
        }
    }

    /// Adopts an edited transcript.json. Items appended since the file was written (this turn's output, when the
    /// edit happened mid-turn through bash) are kept after the edited items.
    pub fn load_transcript_if_edited(&mut self, when: &str) {
        let Ok(raw) = fs::read(self.h.join("transcript.json")) else { return };
        let sha = sha256_hex(&raw);
        if sha == self.transcript_sha {
            return;
        }
        let tail: Vec<Value> = self.items.get(self.saved_len..).map(<[Value]>::to_vec).unwrap_or_default();
        let parsed = String::from_utf8(raw.clone())
            .map_err(|e| e.to_string())
            .and_then(|t| serde_json::from_str::<Value>(&t).map_err(|_| pyjson::decode_error(&t)))
            .and_then(|data| {
                let items = if data.is_object() { data.get("items").cloned().ok_or("'items'")? } else { data };
                match items {
                    Value::Array(list) if list.iter().all(Value::is_object) => Ok(list),
                    _ => Err("expected {\"items\": [ {...}, ... ]}".to_string()),
                }
            });
        let items = match parsed {
            Ok(items) => items,
            Err(e) => {
                self.notes.push(format!("[harness] transcript.json was edited but could not be loaded ({e}); the previous transcript is used."));
                self.transcript_sha = sha;
                return;
            }
        };
        let before = self.saved_len.min(self.items.len());
        let old: Vec<Value> = self.items[..before].to_vec();
        let turn = self.turn();
        self.wire.trace.edit(turn, when, &old, &items);
        let after_len = items.len();
        self.items = items.iter().cloned().chain(tail.iter().cloned()).collect();
        self.transcript_sha = sha;
        self.edited_pending = true;
        add_int(&mut self.meta, "transcript_edits", 1);
        let kept = if tail.is_empty() {
            String::new()
        } else {
            format!("; the {} items of the current turn were appended after them", tail.len())
        };
        self.notes.push(format!("[harness] loaded your edited transcript.json ({before} -> {after_len} items{kept})."));
        let t0 = self.context_est.filter(|t| *t != 0).unwrap_or_else(|| self.meta.get("last_context_tokens").map_or(0, int));
        let (t1, i0, i1) = transcript::estimate_tokens(t0, &old, &items);
        self.context_est = t1;
        let viewed = if when != "between turns" { transcript::viewed_images(&old, &items) } else { None };
        let t0v = if t0 != 0 { json!(t0) } else { Value::Null };
        self.journal(
            "transcript_edit",
            json!({"when": when, "items_before": before, "items_after": after_len, "tail": tail.len(),
                   "bytes_before": self.saved_bytes, "bytes_after": raw.len(), "tokens_before": t0v, "tokens_after_est": t1,
                   "images_before": i0, "images_after": i1, "viewed": viewed}),
        );
        self.observe(
            "transcript_edit",
            json!({"when": when, "before": before, "after": after_len, "bytes_before": self.saved_bytes,
                   "bytes_after": raw.len(), "tokens_before": t0v, "tokens_after_est": t1, "images_before": i0,
                   "images_after": i1, "viewed": viewed}),
        );
    }

    pub fn save_meta(&mut self) {
        let t0 = self.meta.get("t0").and_then(number).unwrap_or_else(now);
        self.meta.insert("elapsed_s".into(), json!(pyjson::round(now() - t0, 1)));
        let _ = write_json(&self.state_dir.join("meta.json"), &Value::Object(self.meta.clone()));
    }

    /// Resumes after a restart; returns whether a previous state existed.
    pub fn load_state(&mut self) -> bool {
        let Some(Value::Object(meta)) = read_json(&self.state_dir.join("meta.json")).filter(|m| truthy(m)) else { return false };
        for (k, v) in meta {
            self.meta.insert(k, v);
        }
        self.wire.turn = self.turn();
        self.edited_pending = self.meta.get("transcript_edit_pending").is_some_and(truthy);
        let p = self.h.join("transcript.json");
        if let Ok(raw) = fs::read(&p) {
            match serde_json::from_slice::<Value>(&raw).ok().and_then(|d| d["items"].as_array().cloned()) {
                Some(items) => {
                    self.items = items;
                    self.transcript_sha = sha256_hex(&raw);
                }
                None => {
                    let good = read_json(&self.state_dir.join("transcript.last_good.json"));
                    self.items = good.and_then(|g| g["items"].as_array().cloned()).unwrap_or_default();
                    self.transcript_sha = String::new();
                }
            }
            self.saved_len = self.items.len();
        }
        true
    }

    // ---- model ---------------------------------------------------------------------------------------------- //
    /// Whether the ChatGPT sign-in signs this config's calls: only OpenAI's own address, and not when the config
    /// names a key of its own. A gateway or a local server must never be sent the person's ChatGPT token.
    fn plan_signs(&self) -> bool {
        if ProviderKind::of(&self.cfg).ok() != Some(ProviderKind::Responses) {
            return false;
        }
        let mode = self.cfg.text_or("auth", "auto");
        if mode != "auto" {
            return mode == "chatgpt";
        }
        if auth::session_key_override().is_some() {
            return false;
        }
        let default = ProviderKind::Responses;
        if self.cfg.text_or("api_base", default.api_base()).trim_end_matches('/') != default.api_base() {
            return false;
        }
        if let Some(env) = self.cfg.text("api_key_env") {
            if env != default.api_key_env() && auth::api_key(env).is_some() {
                return false;
            }
        }
        auth::Store::new().has_login()
    }

    /// The secret for the next call and which credential it is: "chatgpt", "api_key" or "none".
    fn credentials(&self, force_refresh: bool) -> Result<(Option<String>, &'static str), AuthError> {
        if self.plan_signs() {
            return auth::Store::new().access_token(force_refresh).map(|t| (Some(t), "chatgpt"));
        }
        let mode = self.cfg.text_or("auth", "auto");
        if mode == "auto" || mode == "api_key" {
            let env = self.cfg.text("api_key_env").unwrap_or(self.provider.api_key_env()).to_string();
            if let Some(key) = auth::session_key(&env) {
                return Ok((Some(key), "api_key"));
            }
        }
        Ok((None, "none"))
    }

    fn retry_limit(&self, key: &str, default: u32) -> u32 {
        match self.cfg.get(key) {
            Value::Null => default,
            v => number(v).map_or(default as f64, |n| n.trunc()).clamp(0.0, 100.0) as u32,
        }
    }

    fn backoff(&mut self, wait: f64, reason: &str, attempt: u32, status: Option<u16>, detail: &str, layer: &str, max_retries: Option<u32>) -> Result<bool, Stop> {
        // An explicitly configured budget caps the waits, not the request time.
        if let Some(budget) = number(self.cfg.get("retry_budget_s")) {
            if !self.cfg.get("retry_budget_s").is_null() && self.retry_waited + wait > budget {
                return Ok(false);
            }
        }
        self.log(&format!("model call failed ({reason}); retrying in {}s ({layer} retry {})", pyjson::fmt_g(wait), attempt + 1));
        let detail: String = detail.chars().take(2000).collect();
        self.observe(
            "retry",
            json!({"reason": reason, "status": status, "wait_s": wait, "attempt": attempt + 1, "detail": detail,
                   "layer": layer, "max_retries": max_retries, "retry_at": now() + wait, "waiting_for_network": layer == "connection"}),
        );
        if !cancel::sleep(wait) {
            return Err(Stop::Cancelled);
        }
        self.retry_waited += wait;
        if status.is_some_and(|s| s == 429 || s >= 500) {
            add_int(&mut self.meta, "throttle_waits", 1);
            add_float(&mut self.meta, "throttle_wait_s", wait);
        }
        Ok(true)
    }

    fn outcome(&mut self, ok: bool, fields: Map<String, Value>) {
        if let Some(n) = self.wire.req {
            self.wire.trace.response(n, ok, fields);
        }
    }

    fn send_once(&mut self, token: Option<&str>, chatgpt: bool) -> Result<Value, SendError> {
        let t1 = now();
        self.wire.req = None;
        self.wire.summary.clear();
        self.wire.pending_summaries.clear();
        let tools = self.tools();
        let session_id = self.meta.get("session_id").and_then(Value::as_str).unwrap_or_default().to_string();
        let result = match self.summary_request.as_mut() {
            Some(s) => {
                let req = Request {
                    cfg: &s.cfg,
                    prompt: s.prompt,
                    items: &s.items,
                    tools: &json!([]),
                    session_id: &session_id,
                    request_ends: &mut s.request_ends,
                    no_stream_options: &mut self.no_stream_options,
                    token,
                    chatgpt,
                };
                providers::send(self.provider, req, &mut self.wire)
            }
            None => {
                let req = Request {
                    cfg: &self.cfg,
                    prompt: &self.prompt,
                    items: &self.items,
                    tools: &tools,
                    session_id: &session_id,
                    request_ends: &mut self.request_ends,
                    no_stream_options: &mut self.no_stream_options,
                    token,
                    chatgpt,
                };
                providers::send(self.provider, req, &mut self.wire)
            }
        };
        let latency = pyjson::round(now() - t1, 3);
        match result {
            Err(err) => {
                let (kind, status, code, error) = match &err {
                    SendError::Status { status, body, .. } => ("HTTPStatusError", json!(status), Value::Null, body.clone()),
                    SendError::StreamFailure { code, body, .. } => ("StreamFailure", Value::Null, json!(code), body.clone()),
                    SendError::Interrupted(m) => ("StreamInterrupted", Value::Null, Value::Null, m.clone()),
                    SendError::Network(net) => ("URLError", Value::Null, Value::Null, net.detail.clone()),
                    SendError::Unparseable(m) => ("JSONDecodeError", Value::Null, Value::Null, m.clone()),
                    SendError::Fatal(m) => ("URLError", Value::Null, Value::Null, m.clone()),
                    SendError::Cancelled => ("Cancelled", Value::Null, Value::Null, String::new()),
                };
                let mut fields = Map::new();
                fields.insert("latency_s".into(), json!(latency));
                fields.insert("error_type".into(), json!(kind));
                fields.insert("status".into(), status);
                fields.insert("code".into(), code);
                fields.insert("error".into(), json!(error));
                self.outcome(false, fields);
                Err(err)
            }
            Ok(mut out) => {
                let latency_s = now() - t1;
                out["_latency_s"] = json!(latency_s);
                let mut fields = Map::new();
                fields.insert("latency_s".into(), json!(pyjson::round(latency_s, 3)));
                fields.insert("status".into(), out["status"].clone());
                fields.insert("output".into(), out["output"].clone());
                fields.insert("usage".into(), out["usage"].clone());
                for key in ["incomplete_details", "refusal", "stop_reason"] {
                    if truthy(&out[key]) {
                        fields.insert(key.into(), out[key].clone());
                    }
                }
                self.outcome(true, fields);
                for summary in std::mem::take(&mut self.wire.pending_summaries) {
                    self.journal("reasoning", json!({"text": summary}));
                }
                Ok(out)
            }
        }
    }

    fn api_base(&self) -> String {
        self.cfg.text_or("api_base", "")
    }

    /// One request, retried at the request layer: 5xx without advice and connections that fail before a reply.
    fn send_request(&mut self, token: Option<&str>, chatgpt: bool) -> Result<Result<Value, SendError>, Stop> {
        let limit = self.retry_limit("request_max_retries", 4);
        let mut attempt = 0;
        loop {
            if cancel::requested() {
                return Err(Stop::Cancelled);
            }
            match self.send_once(token, chatgpt) {
                Err(SendError::Status { status, body, retry_after }) if status >= 500 => {
                    let err = ModelError::new(status, body.clone());
                    if failures::non_retryable(err.code.as_deref()) || attempt == limit {
                        return Ok(Err(SendError::Status { status, body, retry_after }));
                    }
                    let wait = retry_after.unwrap_or_else(|| retry_delay(attempt));
                    if !self.backoff(wait, &format!("HTTP {status}"), attempt, Some(status), &error_detail(&body), "request", Some(limit))? {
                        return Err(self.gave_up(Failure::Model(err), false).into());
                    }
                }
                Err(SendError::Fatal(message)) => return Err(Stop::Model(ModelError::new(0, message))),
                Err(SendError::Network(net)) => {
                    if cancel::requested() {
                        return Err(Stop::Cancelled);
                    }
                    let local = net.kind == providers::http::NetKind::Refused && failures::local_address(&self.api_base());
                    if local && attempt >= LOCAL_REFUSED_TRIES - 1 {
                        return Err(self.gave_up(Failure::Net(net), true).into());
                    }
                    if attempt == limit {
                        return Ok(Err(SendError::Network(net)));
                    }
                    let max = if local { limit.min(2) } else { limit };
                    if !self.backoff(retry_delay(attempt), &net.problem(), attempt, None, "", "request", Some(max))? {
                        return Err(self.gave_up(Failure::Net(net), false).into());
                    }
                }
                Err(SendError::Cancelled) => return Err(Stop::Cancelled),
                other => return Ok(other),
            }
            attempt += 1;
        }
    }

    fn gave_up(&mut self, last: Failure, local: bool) -> ModelError {
        let mut err = match last {
            Failure::Model(e) => ModelError::new(e.status, e.body),
            _ if local => {
                let base = self.api_base();
                let rest = base.split_once("://").map_or(base.as_str(), |(_, r)| r);
                let netloc = rest.split('/').next().unwrap_or("");
                ModelError::new(0, format!(
                    "nothing is listening at {netloc} (the connection was refused). That address is on this machine: start the server there (a gateway such as LiteLLM, or Ollama), or point api_base at the right port. Not retried for longer, because waiting does not start a server"
                ))
            }
            Failure::Net(net) => ModelError::new(0, net.problem()),
            Failure::Interrupted => ModelError::new(0, interrupted_problem()),
            Failure::SignIn(message) => ModelError::new(0, message),
        };
        err.retried_s = self.retry_waited;
        self.log(&format!("model call failed after retrying for {:.0}s: {err}", self.retry_waited));
        err
    }

    /// One model call with every retry the failure allows; the normalized response, or why there is none.
    pub fn call_model(&mut self) -> Result<Value, Stop> {
        let (mut refreshed, mut force_refresh) = (false, false);
        let (mut unreadable, mut retries, mut connection_retries) = (0, 0u32, 0u32);
        let limit = self.retry_limit("stream_max_retries", 5);
        self.retry_waited = 0.0;
        let mut last: Failure;
        loop {
            if cancel::requested() {
                return Err(Stop::Cancelled);
            }
            let (token, kind) = match self.credentials(force_refresh) {
                Ok(credentials) => credentials,
                Err(AuthError::NeedLogin(message)) => return Err(Stop::NeedLogin(message)),
                Err(AuthError::Failed(message)) => {
                    let reason = format!("sign-in refresh: {message}");
                    if retries >= limit || !self.backoff(retry_delay(retries), &reason, retries, None, "", "stream", Some(limit))? {
                        return Err(self.gave_up(Failure::SignIn(message), false).into());
                    }
                    retries += 1;
                    continue;
                }
            };
            force_refresh = false;
            self.meta.insert("auth".into(), json!(kind));
            let (mut retry_after, mut status, mut detail): (Option<f64>, Option<u16>, String) = (None, None, String::new());
            let reason: String;
            match self.send_request(token.as_deref(), kind == "chatgpt")? {
                Ok(resp) => return Ok(resp),
                Err(SendError::Unparseable(e)) => {
                    unreadable += 1;
                    let err = ModelError::new(200, format!("the API returned a response that could not be parsed ({e})"));
                    if unreadable > 1 {
                        return Err(err.into());
                    }
                    last = Failure::Model(err);
                    reason = "the response could not be read".into();
                    status = Some(200);
                }
                Err(SendError::Status { status: code, body, retry_after: after }) => {
                    let err = ModelError::new(code, body.clone());
                    if code == 401 && kind == "chatgpt" && !refreshed {
                        refreshed = true;
                        force_refresh = true;
                        continue;
                    }
                    if failures::non_retryable(err.code.as_deref()) {
                        return Err(err.into());
                    }
                    // HTTP 5xx has already used its request retries; only server advice permits another batch.
                    let rate_limit = matches!(err.code.as_deref(), Some("rate_limit_exceeded" | "rate_limit_error"));
                    let retryable = matches!(code, 408 | 409)
                        || (code == 429 && rate_limit)
                        || ((code == 429 || code >= 500) && after.is_some());
                    if !retryable {
                        return Err(self.gave_up(Failure::Model(err), false).into());
                    }
                    last = Failure::Model(err);
                    retry_after = after;
                    status = Some(code);
                    reason = format!("HTTP {code}");
                    detail = error_detail(&body);
                }
                Err(SendError::StreamFailure { code, body, retry_after: after }) => {
                    let err = ModelError::new(if code.as_deref() == Some(USAGE_LIMIT_CODE) { 429 } else { 200 }, body.clone());
                    if failures::non_retryable(code.as_deref()) || image_input_error(&body) {
                        return Err(err.into());
                    }
                    if matches!(code.as_deref(), Some("server_overloaded" | "policy_capacity_unavailable")) && after.is_none() {
                        return Err(err.into());
                    }
                    retry_after = after;
                    status = Some(err.status);
                    reason = format!("the stream failed ({})", code.as_deref().unwrap_or("None"));
                    detail = error_detail(&body);
                    last = Failure::Model(err);
                }
                Err(SendError::Interrupted(message)) => {
                    last = Failure::Interrupted;
                    reason = interrupted_problem();
                    detail = message;
                }
                Err(SendError::Network(net)) => {
                    reason = net.problem();
                    if net.kind == providers::http::NetKind::Refused && failures::local_address(&self.api_base()) {
                        return Err(self.gave_up(Failure::Net(net), true).into());
                    }
                    // A lost network can come back without a new turn; timeouts keep the bounded stream budget.
                    let unbounded = self.cfg.flag("unbounded_connection_retries", true);
                    if net.connection_failure() && unbounded {
                        let wait = (CONNECTION_RETRY_DELAY_S * 2f64.powi(connection_retries.min(4) as i32)).min(60.0);
                        let problem = reason.clone();
                        last = Failure::Net(net);
                        if !self.backoff(wait, &problem, connection_retries, None, &problem, "connection", None)? {
                            break;
                        }
                        connection_retries += 1;
                        continue;
                    }
                    last = Failure::Net(net);
                }
                Err(SendError::Fatal(m)) => return Err(ModelError::new(0, m).into()),
                Err(SendError::Cancelled) => return Err(Stop::Cancelled),
            }
            if cancel::requested() {
                return Err(Stop::Cancelled);
            }
            if retries >= limit {
                break;
            }
            let wait = retry_after.unwrap_or_else(|| retry_delay(retries));
            if !self.backoff(wait, &reason, retries, status, &detail, "stream", Some(limit))? {
                break;
            }
            retries += 1;
        }
        Err(self.gave_up(last, false).into())
    }

    pub fn failure_text(&self, err: &ModelError) -> String {
        let env = self.cfg.text("api_key_env").unwrap_or(self.provider.api_key_env()).to_string();
        let chatgpt = self.meta.get("auth").and_then(Value::as_str) == Some("chatgpt");
        failure_text(err, &self.api_base(), &self.cfg.model(), chatgpt, &env, &self.login_hint)
    }

    fn account(&mut self, resp: &Value) {
        let u = &resp["usage"];
        let inp = int(&u["input_tokens"]);
        let cached = int(&u["input_tokens_details"]["cached_tokens"]);
        let written = int(&u["input_tokens_details"]["cache_write_tokens"]);
        let out = int(&u["output_tokens"]);
        let reasoning = int(&u["output_tokens_details"]["reasoning_tokens"]);
        let priced = self.cfg.model();
        let (cost, has_cost) = match pricing::rates_for(&self.cfg) {
            Some(rates) => (pricing::cost(&rates, inp, cached, written, out), true),
            None => match u["cost_usd"].as_f64() {
                Some(reported) => (reported, true),
                None => {
                    self.meta.insert("cost_known".into(), json!(false));
                    (0.0, false)
                }
            },
        };
        let m = &mut self.meta;
        add_int(m, "model_calls", 1);
        add_int(m, "input_tokens", inp);
        add_int(m, "cached_tokens", cached);
        add_int(m, "cache_write_tokens", written);
        add_int(m, "output_tokens", out);
        add_int(m, "reasoning_tokens", reasoning);
        let total = m.get("cost_usd").and_then(number).unwrap_or(0.0) + cost;
        m.insert("cost_usd".into(), json!(pyjson::round(total, 6)));
        m.insert("last_context_tokens".into(), json!(inp));
        let latency = resp["_latency_s"].as_f64().unwrap_or(0.0);
        let total_latency = m.get("model_latency_s").and_then(number).unwrap_or(0.0) + latency;
        m.insert("model_latency_s".into(), json!(pyjson::round(total_latency, 1)));
        self.context_est = None;
        let mut fields = Map::new();
        fields.insert("request".into(), json!(self.wire.req));
        fields.insert("model".into(), resp["model"].clone());
        fields.insert("request_model".into(), json!(priced));
        if self.wire.compacting {
            fields.insert("purpose".into(), json!("compaction"));
        }
        for (k, v) in [
            ("status", resp["status"].clone()),
            ("input_tokens", json!(inp)),
            ("cached_tokens", json!(cached)),
            ("cache_write_tokens", json!(written)),
            ("output_tokens", json!(out)),
            ("reasoning_tokens", json!(reasoning)),
            ("cost_usd", if has_cost { json!(pyjson::round(cost, 6)) } else { Value::Null }),
            ("latency_s", json!(pyjson::round(latency, 1))),
            ("incomplete", resp["incomplete_details"].clone()),
        ] {
            fields.insert(k.into(), v);
        }
        self.journal("model_call", Value::Object(fields));
    }

    fn compaction_event(&mut self, kind: &str, fields: Value) {
        self.journal(kind, fields.clone());
        self.observe(kind, fields);
    }

    fn request_fingerprint(&self) -> String {
        compaction::request_fingerprint(&self.cfg, self.provider, &self.prompt, &self.tools())
    }

    fn context_tokens(&self) -> i64 {
        let baseline = self.meta.get("compaction_usage").cloned().unwrap_or(Value::Null);
        compaction::context_tokens(&baseline, &self.items, &self.request_fingerprint(), &self.prompt, &self.tools())
    }

    /// Replaces older context with a summary when it passes the threshold (or, forced, after an overflow).
    fn compact_context(&mut self, force: bool) -> Result<bool, Stop> {
        let opts = compaction::settings(&self.cfg);
        if !opts.enabled {
            return Ok(false);
        }
        let before = self.context_tokens();
        let limit = compaction::threshold(&self.cfg, &opts);
        if !force && limit.map_or(true, |l| before <= l) {
            return Ok(false);
        }
        let Some(prepared) = compaction::prepare(&self.items, opts.keep_recent_tokens) else { return Ok(false) };
        if cancel::requested() {
            return Err(Stop::Cancelled);
        }
        let original = self.items.clone();
        let original_cfg = self.cfg.clone();
        let last_context = self.meta.get("last_context_tokens").cloned().unwrap_or(json!(0));
        let context_est = self.context_est;
        let original_sha = self.transcript_sha.clone();
        let reason = if force { "overflow" } else { "threshold" };
        self.observe("compaction_start", json!({"tokens_before": before, "reason": reason}));
        self.wire.compacting = true;
        let result = self.summarize(&prepared, &original_cfg, &last_context, context_est);
        self.wire.compacting = false;
        self.summary_request = None;
        self.meta.insert("last_context_tokens".into(), last_context);
        self.context_est = context_est;
        self.save_meta();
        // The error stays out of the model's context; the original history remains authoritative.
        let summary = match result {
            Ok(summary) => summary,
            Err(SummaryFailure::Stop(Stop::Cancelled)) => return Err(Stop::Cancelled),
            Err(SummaryFailure::Stop(Stop::Model(err))) => {
                let error = self.failure_text(&err);
                self.compaction_event("compaction_failed", json!({"error": error}));
                return Ok(false);
            }
            Err(SummaryFailure::Stop(Stop::NeedLogin(error)) | SummaryFailure::Unusable(error)) => {
                self.compaction_event("compaction_failed", json!({"error": error}));
                return Ok(false);
            }
        };
        if cancel::requested() {
            return Err(Stop::Cancelled);
        }
        let text = format!("{}{summary}{}", compaction::PREFIX, compaction::SUFFIX);
        let mut replacement = vec![self.provider.user_text(&text)];
        replacement.extend(prepared.kept.iter().cloned());
        if summary.is_empty() || compaction::estimate_items(&replacement) >= compaction::estimate_items(&original) {
            self.compaction_event("compaction_failed", json!({"error": "the summary would not reduce the context"}));
            return Ok(false);
        }
        // A concurrent transcript edit wins over the summary of the old version.
        self.load_transcript_if_edited("before the call");
        if self.transcript_sha != original_sha {
            self.compaction_event("compaction_failed", json!({"error": "the transcript changed while summarizing; kept the edit"}));
            return Ok(false);
        }
        let archive = self.out_dir.join(format!("compaction-{:04}-{}.json", self.turn(), &home::uuid4_hex()[..8]));
        let _ = write_json(&archive, &json!({"items": original}));
        let turn = self.turn();
        self.wire.trace.edit(turn, "compaction", &original, &replacement);
        let new_items = replacement.len();
        self.items = replacement;
        self.request_ends.clear();
        self.meta.shift_remove("compaction_usage");
        self.context_est = Some(self.context_tokens());
        self.edited_pending = true;
        self.save_transcript(true);
        self.save_meta();
        self.compaction_event(
            "compaction",
            json!({"tokens_before": before, "estimated_tokens_after": self.context_est, "old_items": original.len(),
                   "new_items": new_items, "archive": archive.display().to_string(), "reason": reason}),
        );
        Ok(true)
    }

    fn summarize(&mut self, prepared: &compaction::Prepared, original_cfg: &Config, last_context: &Value, context_est: Option<i64>) -> Result<String, SummaryFailure> {
        let mut tasks = vec![(prepared.history.clone(), prepared.previous.clone(), false)];
        if !prepared.prefix.is_empty() {
            tasks.push((prepared.prefix.clone(), String::new(), true));
        }
        let mut parts = Vec::new();
        for (messages, previous, split) in tasks {
            if messages.is_empty() && previous.is_empty() {
                continue;
            }
            let content = compaction::prompt(&messages, self.provider, &previous, split);
            let items = vec![self.provider.user_text(&content)];
            let mut cap = original_cfg.number("max_output_tokens").map_or(16384, |n| n as i64);
            if let Some(window) = original_cfg.number("context_window") {
                cap = cap.min(window as i64 - compaction::estimate_items(&items) - compaction::estimate(&json!(compaction::SYSTEM)) - 1024);
            }
            if cap < 256 {
                return Err(SummaryFailure::Unusable("not enough context space to generate a summary".into()));
            }
            let mut extra = original_cfg.get("request_extra").as_object().cloned().unwrap_or_default();
            for key in [
                "tools", "tool_choice", "parallel_tool_calls", "messages", "input", "system", "instructions", "max_tokens",
                "max_completion_tokens", "max_output_tokens", "response_format", "text",
            ] {
                extra.shift_remove(key);
            }
            let mut cfg = original_cfg.clone();
            cfg.set("max_output_tokens", json!(cap));
            cfg.set("mid_turn_steering", json!("off"));
            cfg.set("parallel_tool_calls", json!(true));
            cfg.set("request_extra", Value::Object(extra));
            self.summary_request = Some(SummaryRequest { prompt: compaction::SYSTEM, cfg, items, request_ends: Vec::new() });
            let resp = self.call_model().map_err(SummaryFailure::Stop)?;
            self.account(&resp);
            self.meta.insert("last_context_tokens".into(), last_context.clone());
            self.context_est = context_est;
            let digest = self.provider.digest(&resp, false);
            let refused = truthy(&resp["refusal"])
                || resp["stop_reason"] == "refusal"
                || resp["output"].as_array().is_some_and(|out| {
                    out.iter().any(|item| item["content"].as_array().is_some_and(|c| c.iter().any(|p| p["type"] == "refusal")))
                });
            if resp["status"] != "completed" || !digest.calls.is_empty() || digest.text.trim().is_empty() || refused {
                return Err(SummaryFailure::Unusable("the summary was empty, incomplete, refused, or contained tool calls".into()));
            }
            parts.push(format!("{}{}", if split { "## Current Task (Early Messages)\n" } else { "" }, digest.text.trim()));
        }
        Ok(parts.join("\n\n"))
    }

    // ---- tools ---------------------------------------------------------------------------------------------- //
    fn out_path(&self, k: usize) -> PathBuf {
        self.out_dir.join(format!("t{:03}_c{k}.txt", self.turn()))
    }

    fn tool_bash(&mut self, args: &Value, k: usize) -> Result<String, BashError> {
        let cmd = match &args["command"] {
            Value::String(s) => s.clone(),
            v if !truthy(v) => String::new(),
            v => pyjson::default(v),
        };
        let raw_timeout = if args["timeout_s"].is_null() {
            let v = self.cfg.get("bash_timeout_s");
            if truthy(v) { v.clone() } else { json!(120) }
        } else {
            args["timeout_s"].clone()
        };
        let Some(timeout) = number(&raw_timeout).filter(|t| t.is_finite()).map(|t| t.trunc() as i64) else {
            let shown: String = pyjson::default(&raw_timeout).chars().take(200).collect();
            return Ok(format!("bash: timeout_s must be a number of seconds, got {shown}; the command was not run"));
        };
        if !(1..=86400).contains(&timeout) {
            return Ok(format!("bash: timeout_s must be between 1 and 86400 seconds, got {timeout}; the command was not run"));
        }
        let cwd = PathBuf::from(self.cfg.text_or("workdir", "/app"));
        let _ = fs::create_dir_all(&cwd);
        let outfile = self.out_path(k);
        let mut env = shellenv::filter_env(std::env::vars().collect(), self.cfg.get("shell_environment_policy"));
        env.insert("FREEHAND_SESSION".into(), self.h.display().to_string());
        if let Some(blocked) = self.hooks.as_ref().and_then(|h| h.pre_bash(&cmd)) {
            return Ok(format!("bash: blocked by hook: {blocked}"));
        }
        let started = Instant::now();
        let t1 = now();
        let prefix = format!("$ {cmd}\n");
        let run = (|| -> std::io::Result<(i32, bool)> {
            let out = fs::File::create(&outfile)?;
            use std::io::Write;
            (&out).write_all(prefix.as_bytes())?;
            let shell = which("bash").or_else(|| which("sh")).unwrap_or_else(|| PathBuf::from("bash"));
            let mut child = Command::new(shell)
                .arg("-lc")
                .arg(&cmd)
                .current_dir(&cwd)
                .env_clear()
                .envs(&env)
                .stdin(Stdio::null())
                .stdout(out.try_clone()?)
                .stderr(out)
                .process_group(0)
                .spawn()?;
            let deadline = started + Duration::from_secs(timeout as u64);
            let kill = |child: &std::process::Child| unsafe { libc::killpg(child.id() as libc::pid_t, libc::SIGKILL) };
            loop {
                if let Some(status) = child.try_wait()? {
                    return Ok((status.code().unwrap_or_else(|| -status.signal().unwrap_or(0)), false));
                }
                if cancel::requested() {
                    kill(&child);
                    child.wait()?;
                    return Err(std::io::Error::new(std::io::ErrorKind::Interrupted, "cancelled"));
                }
                if Instant::now() >= deadline {
                    // The child leads its own process group, so this reaches everything it started.
                    kill(&child);
                    let status = child.wait()?;
                    return Ok((status.code().unwrap_or_else(|| -status.signal().unwrap_or(0)), true));
                }
                std::thread::sleep(Duration::from_millis(10));
            }
        })();
        if cancel::requested() {
            return Err(BashError::Cancelled);
        }
        let (rc, killed) = run.map_err(BashError::Io)?;
        let dur = now() - t1;
        if let Some(hooks) = self.hooks.as_ref() {
            hooks.post_bash(&cmd, rc, dur);
        }
        let raw = read_output(&outfile).unwrap_or_default();
        let text = String::from_utf8_lossy(&raw).into_owned();
        let text = text.strip_prefix(prefix.as_str()).map(str::to_string).unwrap_or(text);
        add_int(&mut self.meta, "bash_calls", 1);
        self.journal(
            "tool_result",
            json!({"tool": "bash", "exit_code": rc, "killed": killed, "duration_s": pyjson::round(dur, 1),
                   "chars": text.chars().count(), "output": outfile.display().to_string()}),
        );
        let max = self.cfg.number("tool_output_max_chars").map_or(40000, |n| n as i64).max(0) as usize;
        let shown = transcript::truncate_middle(&text, max, Some(&outfile.display().to_string()));
        let tail = if killed { format!("[killed after {timeout}s timeout]") } else { format!("[exit {rc}, {dur:.1}s]") };
        Ok(if shown.trim().is_empty() { tail } else { format!("{}\n{tail}", shown.trim_end_matches('\n')) })
    }

    /// Holds the session's advisory lock, so two processes cannot run turns in one session at once.
    fn session_lock(&self) -> Result<FileLock, String> {
        let name = self.h.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        match FileLock::acquire(&self.state_dir.join("session.lock"), false) {
            Ok(Some(lock)) => Ok(lock),
            Ok(None) => Err(format!("session {name} is already running in another Freehand process")),
            Err(e) => Err(format!("cannot lock session {name}: {e}")),
        }
    }

    // ---- loop ----------------------------------------------------------------------------------------------- //
    pub fn status_line(&self) -> String {
        let m = &self.meta;
        let cost = if m.get("cost_known").map_or(true, truthy) {
            format!(" | ${:.2}", m.get("cost_usd").and_then(number).unwrap_or(0.0))
        } else {
            String::new()
        };
        let window = self.cfg.number("context_window").map(|w| format!(" / {}", pyjson::commas(w as i64))).unwrap_or_default();
        let get = |k: &str| pyjson::commas(m.get(k).map_or(0, int));
        let elapsed = (now() - m.get("t0").and_then(number).unwrap_or_else(now)) / 60.0;
        format!(
            "[harness] turn {} | context {}{window} tokens | total in {} (cached {}) out {}{cost} | {elapsed:.1} min elapsed",
            m.get("turn").map_or(0, int),
            get("last_context_tokens"),
            get("input_tokens"),
            get("cached_tokens"),
            get("output_tokens"),
        )
    }

    pub fn finish(&mut self, status: &str, summary: &str) {
        self.meta.insert("status".into(), json!(status));
        self.meta.insert("finish_summary".into(), json!(summary));
        let _ = fs::write(self.log_dir.join("result.md"), format!("# {status}\n\n{summary}\n"));
        let short: String = summary.chars().take(2000).collect();
        self.journal("finish", json!({"status": status, "summary": short}));
        self.save_transcript(true);
        self.save_meta();
        let cost = if self.meta.get("cost_known").map_or(true, truthy) {
            format!("${:.2}", self.meta.get("cost_usd").and_then(number).unwrap_or(0.0))
        } else {
            "cost unknown".into()
        };
        let turns = self.turn();
        self.log(&format!("finished: {status} after {turns} turns, {cost}"));
    }

    /// Loads state, config and prompt; returns whether an earlier run of this session was resumed.
    pub fn start(&mut self) -> Result<bool, String> {
        let resumed = self.load_state();
        self.load_config();
        self.provider = ProviderKind::of(&self.cfg)?;
        self.load_prompt();
        self.meta.insert("src_hash".into(), json!(format!("tokencode-{}", env!("CARGO_PKG_VERSION"))));
        if resumed {
            self.repair_tool_pairs();
        }
        Ok(resumed)
    }

    /// Headless: works on task.md until the model replies without a tool call or a stop condition is reached.
    pub fn run(&mut self) -> Result<i32, Stop> {
        let _lock = self.session_lock().map_err(|e| Stop::Model(ModelError::new(0, e)))?;
        let resumed = self.start().map_err(|e| Stop::Model(ModelError::new(0, e)))?;
        if !resumed {
            let task = fs::read_to_string(self.h.join("task.md")).unwrap_or_else(|_| "No task given.".into());
            self.items = vec![self.provider.user_text(&task)];
            self.save_transcript(true);
            let line = format!(
                "start: model={} effort={} api={}",
                self.cfg.model(),
                self.cfg.text_or("reasoning_effort", "None"),
                self.cfg.text_or("api_base", "None")
            );
            self.log(&line);
        } else {
            let line = format!("resumed at turn {} ({} items)", self.turn(), self.items.len());
            self.log(&line);
        }
        let outcome = self.run_turn(false)?;
        self.finish(&outcome.status, &outcome.summary);
        Ok(if matches!(outcome.status.as_str(), "error" | "stopped_usage_limit") { 1 } else { 0 })
    }

    /// Adds the person's message and runs one turn (the next message of a resumed session).
    pub fn submit(&mut self, text: &str) -> Result<Outcome, Stop> {
        self.submit_parts(text, Vec::new())
    }

    /// `submit` with image parts (`input_image`) after the text.
    pub fn submit_parts(&mut self, text: &str, images: Vec<Value>) -> Result<Outcome, Stop> {
        let _lock = self.session_lock().map_err(|e| Stop::Model(ModelError::new(0, e)))?;
        if cancel::requested() {
            return Err(Stop::Cancelled);
        }
        self.sync();
        self.load_transcript_if_edited("between turns");
        self.flush_notes();
        let count = images.len();
        let parts = std::iter::once(json!({"type": "input_text", "text": text})).chain(images).collect();
        self.items.push(self.provider.user(parts));
        self.journal("user", json!({"text": text, "images": count}));
        self.meta.insert("status".into(), json!("running"));
        self.save_transcript(true);
        let outcome = self.run_turn(true)?;
        let done = matches!(outcome.status.as_str(), "replied" | "done");
        self.meta.insert("status".into(), json!(if done { "idle" } else { outcome.status.as_str() }));
        self.meta.insert("finish_summary".into(), if done { Value::Null } else { json!(outcome.summary) });
        if outcome.status == "error" {
            self.journal("turn_end", json!({"status": outcome.status, "summary": outcome.summary}));
        }
        self.save_meta();
        Ok(outcome)
    }

    /// Between turns: something the person shares without asking for a turn (`!command`).
    pub fn add_user_context(&mut self, text: &str) {
        self.load_transcript_if_edited("between turns");
        self.items.push(self.provider.user_text(text));
        self.journal("user", json!({"text": text, "context_only": true}));
        self.save_transcript(true);
    }

    /// Keeps a whole message for the model's next step.
    pub fn queue_message(&self, text: &str, images: Vec<Value>) {
        self.inbox.lock().unwrap_or_else(|e| e.into_inner()).push((text.to_string(), images));
    }

    /// Queued messages with their image parts, in delivery order.
    pub fn take_pending(&self, limit: Option<usize>) -> Vec<(String, Vec<Value>)> {
        let mut inbox = self.inbox.lock().unwrap_or_else(|e| e.into_inner());
        let n = limit.unwrap_or(inbox.len()).min(inbox.len());
        inbox.drain(..n).collect()
    }

    /// One request outside the conversation, as a compaction sends it but with `prompt`: no tools and no retries
    /// (the web's prediction of the next message).
    pub fn ask_once(&mut self, prompt: &'static str, text: &str) -> Result<Value, String> {
        let (token, kind) = self.credentials(false).map_err(|e| format!("{e:?}"))?;
        let items = vec![self.provider.user_text(text)];
        self.summary_request = Some(SummaryRequest { prompt, cfg: self.cfg.clone(), items, request_ends: Vec::new() });
        let out = self.send_once(token.as_deref(), kind == "chatgpt");
        self.summary_request = None;
        out.map_err(|e| format!("{e:?}"))
    }

    /// Takes up what another process did with this session since this one last saved it.
    pub fn sync(&mut self) -> bool {
        let theirs = read_json(&self.state_dir.join("meta.json")).and_then(|m| m["transcript_sha"].as_str().map(str::to_string));
        let Some(theirs) = theirs.filter(|t| !t.is_empty() && *t != self.transcript_sha) else { return false };
        match fs::read(self.h.join("transcript.json")) {
            Ok(raw) if sha256_hex(&raw) == theirs => {}
            _ => return false,
        }
        self.load_state();
        self.context_est = None;
        true
    }

    /// The person stopped the turn: close tool calls left without a result so the transcript stays valid.
    pub fn interrupted(&mut self) {
        for call_id in self.provider.open_calls(&self.items) {
            let result = self.provider.tool_result(&call_id, "[interrupted by the user before this finished]");
            self.items.push(result);
        }
        self.notes.push("[harness] the user interrupted your previous turn.".into());
        self.journal("interrupt", json!({}));
        self.meta.insert("status".into(), json!("idle"));
        cancel::clear();
        self.save_transcript(true);
        self.save_meta();
    }

    fn context_full(&self) -> Outcome {
        let window = self.cfg.number("context_window").map(|w| format!(" of {}", pyjson::commas(w as i64))).unwrap_or_default();
        let last = pyjson::commas(self.meta.get("last_context_tokens").map_or(0, int));
        Outcome::new("context_full", format!("the context no longer fits the model's window{window} tokens (last request: {last} tokens before this turn)"))
    }

    fn max_cost_reached(&self) -> Option<Outcome> {
        let max = self.cfg.number("max_cost_usd")?;
        let cost = self.meta.get("cost_usd").and_then(number).unwrap_or(0.0);
        (cost >= max).then(|| {
            let shown = match self.cfg.get("max_cost_usd") {
                Value::Number(n) if n.is_f64() => pyjson::float_repr(n.as_f64().unwrap_or(0.0)),
                other => pyjson::default(other).trim_matches('"').to_string(),
            };
            Outcome::new("stopped_max_cost", format!("max_cost_usd={shown} reached"))
        })
    }

    /// What to do about a failed call: repair the transcript and go on, or end the turn.
    fn recover(&mut self, err: ModelError, overflow_compacted: &mut bool) -> Result<Option<Outcome>, Stop> {
        let body = err.body.clone();
        let clipped = |n: usize| body.chars().take(n).collect::<String>();
        // An effort validation error cannot be repaired by rewriting the conversation or dropping thinking.
        if err.status == 400 && failures::effort_rejected(&body) {
            return Ok(Some(Outcome::new("error", self.failure_text(&err))));
        }
        let compacting = compaction::settings(&self.cfg).enabled;
        if compacting && compaction::overflow(err.status, err.code.as_deref(), &body) {
            if !*overflow_compacted && self.compact_context(true)? {
                *overflow_compacted = true;
                return Ok(None);
            }
            return Ok(Some(self.context_full()));
        }
        let last_good = self.state_dir.join("transcript.last_good.json");
        if err.status == 400 && last_good.exists() && self.edited_pending {
            let good = read_json(&last_good).and_then(|g| g["items"].as_array().cloned()).unwrap_or_default();
            self.items = good;
            let note = format!(
                "[harness] the API rejected your edited transcript (HTTP 400); the last accepted transcript was restored. Error: {}",
                clipped(1500)
            );
            self.append_note(&note);
            self.journal("transcript_revert", json!({"error": clipped(1500)}));
            self.edited_pending = false;
            self.save_transcript(true);
            self.save_meta();
            return Ok(None);
        }
        if err.status == 400 && failures::unpaired(&body) && self.repair_tool_pairs() > 0 {
            return Ok(None);
        }
        let image_rejected = (err.status == 400 && failures::mentions_images(&body)) || (err.status == 200 && image_input_error(&body));
        if image_rejected && self.provider.strip_images(&mut self.items) > 0 {
            // A rejected image poisons every later request, crash resumes included: drop the attachments and go on.
            if err.status == 400 {
                let note = format!(
                    "[harness] the API rejected an attached image (HTTP 400), so every image attached so far was removed from your transcript. Inspect such files with bash before viewing them. Error: {}",
                    clipped(1000)
                );
                self.append_note(&note);
            }
            self.journal("image_strip", json!({"error": clipped(1000)}));
            self.save_transcript(true);
            self.save_meta();
            return Ok(None);
        }
        if err.status == 400 && failures::mentions_reasoning(&body) && self.provider.strip_reasoning(&mut self.items) > 0 {
            // Encrypted reasoning only verifies for the model that produced it.
            let note = format!("[harness] the API rejected earlier reasoning items (HTTP 400), so they were removed from your transcript. Error: {}", clipped(1000));
            self.append_note(&note);
            self.journal("reasoning_strip", json!({"error": clipped(1000)}));
            self.save_transcript(true);
            self.save_meta();
            return Ok(None);
        }
        if err.code.as_deref() == Some(USAGE_LIMIT_CODE) {
            return Ok(Some(Outcome::new(
                "stopped_usage_limit",
                format!("Usage limit reached on your ChatGPT plan (or on Freehand's share of it). Manage usage: {}", failures::USAGE_URL),
            )));
        }
        if err.code.as_deref() == Some("context_length_exceeded") || failures::context_full(&body) {
            return Ok(Some(self.context_full()));
        }
        Ok(Some(Outcome::new("error", self.failure_text(&err))))
    }

    /// Calls the model and runs its tools until the turn ends: a reply without a tool call (status "done" headless,
    /// "replied" interactive) or a stop condition.
    pub fn run_turn(&mut self, interactive: bool) -> Result<Outcome, Stop> {
        let mut empty_replies = 0;
        let mut progress = (self.cfg.get("progress_updates") == &Value::Bool(true)).then(progress::Reminder::new);
        let mut overflow_compacted = false;
        loop {
            let max_turns = self.cfg.number("max_turns").map_or(1_000_000_000, |n| n as i64);
            if self.turn() >= max_turns {
                let shown = match self.cfg.get("max_turns") {
                    Value::String(s) => s.clone(),
                    other => pyjson::default(other),
                };
                return Ok(Outcome::new("stopped_max_turns", format!("max_turns={shown} reached")));
            }
            if let Some(stop) = self.max_cost_reached() {
                return Ok(stop);
            }
            if cancel::requested() {
                return Err(Stop::Cancelled);
            }
            self.load_transcript_if_edited("before the call");
            self.flush_notes();
            for (text, images) in self.take_pending(None) {
                let count = images.len();
                let parts = std::iter::once(json!({"type": "input_text", "text": text})).chain(images.iter().cloned()).collect();
                self.items.push(self.provider.user(parts));
                self.journal("user", json!({"text": text, "queued": true, "images": count}));
                self.observe("delivered", json!({"text": text, "images": images}));
            }
            let turn = self.turn() + 1;
            self.set_turn(turn);
            if !overflow_compacted {
                self.compact_context(false)?;
            }
            if let Some(stop) = self.max_cost_reached() {
                return Ok(stop);
            }
            if let Some(note) = progress.as_mut().and_then(progress::Reminder::note) {
                self.append_note(note);
                let sent = progress.as_ref().map_or(0, |p| p.sent);
                self.journal("progress_reminder", json!({"count": sent}));
                self.save_transcript(true);
            }
            self.observe("model_call", json!({"turn": turn}));
            let checkpoint = compaction::settings(&self.cfg)
                .enabled
                .then(|| compaction::usage_checkpoint(&self.items, self.request_fingerprint()));
            let resp = match self.call_model() {
                Ok(resp) => resp,
                Err(Stop::Model(err)) => match self.recover(err, &mut overflow_compacted)? {
                    Some(outcome) => return Ok(outcome),
                    None => continue,
                },
                Err(Stop::NeedLogin(message)) => return Ok(Outcome::new("error", message)),
                Err(Stop::Cancelled) => return Err(Stop::Cancelled),
            };
            self.edited_pending = false;
            self.account(&resp);
            overflow_compacted = false;
            if let Some(mut checkpoint) = checkpoint {
                checkpoint["tokens"] = self.meta.get("last_context_tokens").cloned().unwrap_or(json!(0));
                self.meta.insert("compaction_usage".into(), checkpoint);
            }
            if let Some(refused) = self.handle_refusal(&resp) {
                self.save_transcript(true);
                self.save_meta();
                return Ok(Outcome::new("stopped_refusal", refused));
            }
            let keep = self.cfg.flag("keep_reasoning_items", true);
            let digest = self.provider.digest(&resp, keep);
            let incomplete = resp["status"] == "incomplete";
            if digest.calls.is_empty() && digest.text.trim().is_empty() && !incomplete {
                // A completed request can still hold no answer. Retry without adding empty assistant turns or notes.
                empty_replies += 1;
                self.items.extend(digest.items.into_iter().filter(|it| it["role"] == "user"));
                self.save_transcript(true);
                self.save_meta();
                if empty_replies >= 3 {
                    return Ok(Outcome::new(
                        "error",
                        "the model returned no assistant text or tool calls in 3 consecutive responses; no final answer was received",
                    ));
                }
                self.log(&format!(
                    "model returned no assistant text or tool calls; retrying in {}s ({empty_replies}/2)",
                    pyjson::fmt_g(RETRY_DELAY_S)
                ));
                self.observe(
                    "retry",
                    json!({"reason": "the model sent an empty reply", "status": null, "wait_s": RETRY_DELAY_S,
                           "attempt": empty_replies, "max_retries": 2, "layer": "empty"}),
                );
                if !cancel::sleep(RETRY_DELAY_S) {
                    return Err(Stop::Cancelled);
                }
                continue;
            }
            empty_replies = 0;
            if let Some(p) = progress.as_mut() {
                p.observe(&digest.text);
            }
            self.items.extend(digest.items);
            if incomplete {
                self.notes.push(format!("[harness] the model response was cut off: {}", pyjson::default(&resp["incomplete_details"])));
            }
            if !digest.text.is_empty() {
                self.journal("assistant", json!({"text": digest.text}));
            }
            if truthy(&resp["input_transformations"]) {
                self.journal("input_transformations", json!({"entries": resp["input_transformations"]}));
            }
            let calls = digest.calls.len();
            for (k, call) in digest.calls.iter().enumerate() {
                if cancel::requested() {
                    return Err(Stop::Cancelled);
                }
                let k = k + 1;
                let name = call.name();
                let raw_args = if call.arguments.is_empty() { "{}" } else { &call.arguments };
                let (args, mut result) = match serde_json::from_str::<Value>(raw_args) {
                    Ok(args) => {
                        let invalid = call.invalid.clone().or_else(|| transcript::invalid_arguments(&name, &args));
                        (args, invalid)
                    }
                    Err(_) => (json!({}), Some(format!("{name}: arguments are not valid JSON ({})", pyjson::decode_error(raw_args)))),
                };
                add_int(&mut self.meta, "tool_calls", 1);
                self.journal("tool_call", json!({"tool": call.name, "args": pyjson::unicode(&args)}));
                let output = (name == "bash" && result.is_none()).then(|| self.out_path(k).display().to_string());
                self.observe("tool_start", json!({"name": call.name, "args": args, "output": output}));
                if result.is_none() {
                    result = Some(if name == "bash" {
                        match self.tool_bash(&args, k) {
                            Ok(text) => text,
                            Err(BashError::Cancelled) => return Err(Stop::Cancelled),
                            Err(BashError::Io(e)) => {
                                let text = format!("{name}: the tool call failed (OSError: {e})");
                                let clipped: String = text.chars().take(3000).collect();
                                self.journal("tool_error", json!({"tool": call.name, "error": clipped}));
                                text
                            }
                        }
                    } else {
                        format!("unknown tool {name}")
                    });
                }
                let result = result.unwrap_or_default();
                let item = self.provider.tool_result(&call.call_id, &result);
                self.items.push(item);
                self.observe("tool_end", json!({"name": call.name, "args": args, "result": result}));
            }
            self.load_transcript_if_edited("mid-turn");
            self.flush_notes();
            if self.cfg.flag("status_line", true) {
                let line = self.status_line();
                self.append_note(&line);
            }
            self.save_transcript(true);
            self.save_meta();
            let line = format!("{} | {calls} tool calls | {} items", &self.status_line()[10..], self.items.len());
            self.log(&line);
            // A reply cut off by the output limit is not the model's decision to stop: it gets another call.
            if calls == 0 && !incomplete {
                return Ok(Outcome::new(if interactive { "replied" } else { "done" }, digest.text));
            }
        }
    }

    /// After a crash: the state as it was, marked so, and the reason kept beside it.
    pub fn crashed(&mut self, reason: &str) {
        self.log(&format!("crash:\n{reason}"));
        self.meta.insert("status".into(), json!("error"));
        add_int(&mut self.meta, "crashes", 1);
        self.meta.insert("finish_summary".into(), json!("harness process crashed; see .state/last_error.txt"));
        self.save_transcript(false);
        self.save_meta();
        let _ = fs::write(self.state_dir.join("last_error.txt"), reason);
    }
}

enum Failure {
    Model(ModelError),
    Net(NetError),
    Interrupted,
    /// The ChatGPT sign-in could not be refreshed (the service did not answer; a revoked sign-in is NeedLogin).
    SignIn(String),
}

enum SummaryFailure {
    Stop(Stop),
    /// No summary to use; said to the person, never to the model.
    Unusable(String),
}

enum BashError {
    Cancelled,
    Io(std::io::Error),
}

fn which(name: &str) -> Option<PathBuf> {
    std::env::var("PATH").ok()?.split(':').map(|d| Path::new(d).join(name)).find(|p| p.is_file())
}

/// The output file whole, or its two ends with a marker between them when it is too large to read.
fn read_output(path: &Path) -> std::io::Result<Vec<u8>> {
    let mut file = fs::File::open(path)?;
    let size = file.metadata()?.len();
    let mut raw = Vec::new();
    if size <= WHOLE_OUTPUT_BYTES {
        file.read_to_end(&mut raw)?;
        return Ok(raw);
    }
    let half = WHOLE_OUTPUT_BYTES / 2;
    Read::by_ref(&mut file).take(half).read_to_end(&mut raw)?;
    raw.extend_from_slice(format!("\n…[{} bytes omitted here; full output: {}]…\n", size - WHOLE_OUTPUT_BYTES, path.display()).as_bytes());
    file.seek(SeekFrom::Start(size - half))?;
    file.read_to_end(&mut raw)?;
    Ok(raw)
}
