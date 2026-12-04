//! `tokencode web`: the sessions of this machine in a browser window, FreeHand's web page over the same JSON API
//! FreeHand's server.py serves, with one stream of events per session (server-sent events).
//!
//! Whoever can call this API can run commands as you, so three things keep it to the person who started it:
//! - it listens on 127.0.0.1 only;
//! - every request needs the token made at startup. The address `tokencode web` prints carries it once; the page
//!   then holds it in a cookie that other sites cannot send (SameSite=Strict) or read (HttpOnly);
//! - the Host header must be this server's own, so a foreign name pointed at 127.0.0.1 (DNS rebinding) is refused,
//!   and a request that changes something must come from this server's own page (Origin) and be JSON.

use crate::auth;
use crate::config::{truthy, Config};
use crate::control::{self, info_map, project_path, ControlError, Controller, Images, IMAGES_MAX};
use crate::home::{self, now};
use crate::providers::ProviderKind;
use crate::session;
use crate::settings;
use crate::wberror::WorkbenchError;
use crate::webui::{self, history, EFFORTS};
use crate::workbench::{self, Workbench};
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

mod files {
    include!(concat!(env!("OUT_DIR"), "/static_files.rs"));
}

pub const VERSION: &str = env!("CARGO_PKG_VERSION");
const PING: Duration = Duration::from_secs(15);
const BODY_MAX: usize = 64_000_000;
const IMAGE_MAX: usize = 4_000_000;
const FILES_MAX: usize = 20000;
const MAX_LISTED: usize = 60;
const PAGE_COMMANDS: [&str; 17] = [
    "new", "model", "effort", "diff", "undo", "rewind", "context", "rename", "export", "copy", "mcp", "skills", "login",
    "settings", "help", "pin", "archive",
];
const PREVIEW_FILES: [&str; 10] = [".pdf", ".png", ".jpg", ".jpeg", ".gif", ".webp", ".tif", ".tiff", ".bmp", ".heic"];
const OPEN_FILES: [&str; 14] = [".txt", ".md", ".csv", ".tsv", ".json", ".log", ".rtf", ".docx", ".xlsx", ".pptx", ".odt", ".ods", ".odp", ".svg"];
const DOWNLOAD_MAX: u64 = 100_000_000;
const TEXT_PREVIEW_MAX: u64 = 2_000_000;
const PAGE_CSP: &str = "default-src 'self'; img-src 'self' data: blob: https://www.google.com https://*.gstatic.com; frame-src 'self' blob: http://localhost:* http://127.0.0.1:*; frame-ancestors 'none'";

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Why a request failed, and how the page is told.
#[derive(Debug)]
pub enum Fail {
    Api(u16, Value),
    Refused(String, String),
    Workbench(String, u16),
    Unexpected(String),
}

pub fn api(status: u16, message: impl Into<String>) -> Fail {
    Fail::Api(status, json!({"error": message.into(), "code": "error"}))
}

fn api_code(status: u16, message: &str, code: &str) -> Fail {
    Fail::Api(status, json!({"error": message, "code": code}))
}

fn api_with(status: u16, message: &str, extra: Value) -> Fail {
    let mut payload = json!({"error": message, "code": "error"});
    for (k, v) in extra.as_object().into_iter().flatten() {
        payload[k] = v.clone();
    }
    Fail::Api(status, payload)
}

impl From<ControlError> for Fail {
    fn from(e: ControlError) -> Fail {
        Fail::Refused(e.message, e.detail)
    }
}

impl From<WorkbenchError> for Fail {
    fn from(e: WorkbenchError) -> Fail {
        Fail::Workbench(e.message, e.status)
    }
}

impl Fail {
    fn reply(&self) -> (u16, Value) {
        match self {
            Fail::Api(status, payload) => (*status, payload.clone()),
            Fail::Refused(message, detail) => (409, json!({"error": message, "code": "refused", "detail": detail})),
            Fail::Workbench(message, status) => (*status, json!({"error": message, "code": "workbench"})),
            Fail::Unexpected(detail) => (500, json!({
                "error": "Something went wrong in TokenCode's local service. Try again; if it happens again, Service health in Settings has diagnostics to copy.",
                "detail": detail.chars().take(2000).collect::<String>(), "code": "error"})),
        }
    }
}

type Res<T> = Result<T, Fail>;

fn refused(message: String) -> Fail {
    Fail::Refused(message, String::new())
}

// ---- the hub: what one server process holds -------------------------------------------------------------------- //
pub struct Hub {
    pub cwd: PathBuf,
    pub token: String,
    pub port: u16,
    pub controllers: Mutex<HashMap<String, Arc<Controller>>>,
    signin: Arc<Mutex<Value>>,
    pub workbench: Workbench,
    models_seen: Mutex<HashMap<String, Vec<String>>>,
}

fn sid_of(dir: &Path) -> String {
    dir.file_name().unwrap_or_default().to_string_lossy().into_owned()
}

fn is_dir(p: &str) -> bool {
    Path::new(p).is_dir()
}

fn name_of(p: &str) -> String {
    Path::new(p).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()
}

fn str_of(v: &Value) -> String {
    match v {
        Value::Null => String::new(),
        Value::String(s) => s.clone(),
        other => crate::export::pystr(other),
    }
}

impl Hub {
    pub fn new(cwd: &Path, port: u16) -> Hub {
        let cwd = std::fs::canonicalize(cwd).unwrap_or_else(|_| cwd.to_path_buf());
        use base64::Engine;
        let token = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(home::random_bytes(24));
        Hub {
            cwd,
            token,
            port,
            controllers: Mutex::new(HashMap::new()),
            signin: Arc::new(Mutex::new(json!({}))),
            workbench: Workbench::new(),
            models_seen: Mutex::new(HashMap::new()),
        }
    }

    pub fn busy(&self) -> bool {
        lock(&self.controllers).values().any(|c| c.busy())
    }

    pub fn folder(&self, raw: &Value) -> Res<PathBuf> {
        let path = if truthy(raw) { control::expand_user(&str_of(raw)) } else { self.cwd.clone() };
        if !path.exists() {
            return Err(api(400, format!("{} does not exist.", path.display())));
        }
        if !path.is_dir() {
            return Err(api(400, format!("{} is not a folder.", path.display())));
        }
        Ok(std::fs::canonicalize(&path).unwrap_or(path))
    }

    /// An explicit No project selection is different from omitting cwd (the server's launch folder).
    pub fn location(&self, data: &Map<String, Value>) -> Res<Option<PathBuf>> {
        let no = data.get("no_project");
        if no == Some(&json!(true)) || no == Some(&json!("1")) || data.get("project") == Some(&Value::Null) {
            return Ok(None);
        }
        self.folder(data.get("cwd").unwrap_or(&Value::Null)).map(Some)
    }

    pub fn controller(&self, sid: &str) -> Res<Arc<Controller>> {
        let mut all = lock(&self.controllers);
        if let Some(c) = all.get(sid) {
            return Ok(c.clone());
        }
        let d = home::sessions_dir().join(sid);
        if sid.contains('/') || sid == "." || sid == ".." || sid.is_empty() || !d.join("session.json").is_file() {
            return Err(api(404, "No such session."));
        }
        let info = info_map(&d);
        let cwd = info.get("cwd").and_then(Value::as_str).filter(|c| !c.is_empty()).map(PathBuf::from).unwrap_or_else(|| self.cwd.clone());
        let c = Controller::open(&d, &cwd);
        all.insert(sid.to_string(), c.clone());
        Ok(c)
    }

    fn get_controller(&self, sid: &str) -> Option<Arc<Controller>> {
        lock(&self.controllers).get(sid).cloned()
    }

    pub fn listed_sessions(&self) -> Vec<Map<String, Value>> {
        let mut found: Vec<Map<String, Value>> = session::all_sessions().iter().map(|s| info_map(&s.path)).collect();
        let known: Vec<String> = found.iter().map(|s| str_of(&s["id"])).collect();
        let starting: Vec<Arc<Controller>> =
            lock(&self.controllers).values().filter(|c| c.busy() && !known.contains(&sid_of(&c.dir))).cloned().collect();
        for c in starting {
            let mut s = info_map(&c.dir);
            if !s.is_empty() {
                let asked = c.asked_at();
                if asked != 0.0 {
                    s.insert("asked".into(), json!(asked));
                }
                found.push(s);
            }
        }
        found.sort_by(|a, b| b["asked"].as_f64().unwrap_or(0.0).total_cmp(&a["asked"].as_f64().unwrap_or(0.0)));
        found
    }

    /// A session as the sidebar lists it.
    pub fn row(&self, s: &Map<String, Value>) -> Value {
        let id = str_of(&s["id"]);
        let busy = self.get_controller(&id).is_some_and(|c| c.busy() || c.elsewhere());
        let folder = project_path(s);
        json!({"id": id, "title": s.get("title").cloned().unwrap_or(json!("")), "updated": s["updated"], "asked": s["asked"],
               "project": folder.as_deref().map(name_of).unwrap_or_else(|| "No project".into()),
               "branch": s.get("worktree").and_then(|w| w.get("branch")).map(str_of).unwrap_or_default(),
               "calls": s.get("turns").cloned().unwrap_or(json!(0)), "busy": busy,
               "pinned": s.get("pinned").is_some_and(truthy), "archived": s.get("archived").is_some_and(truthy)})
    }

    pub fn projects(&self, cwd: Option<&Path>, limit: usize, every: &[Option<String>], found: Option<&[Map<String, Value>]>) -> Vec<Value> {
        let saved = settings::load_settings().get("web_projects").cloned().filter(Value::is_object).unwrap_or(json!({}));
        let owned;
        let found = match found {
            Some(f) => f,
            None => {
                owned = self.listed_sessions();
                &owned
            }
        };
        let mut rows: Vec<(String, Vec<Value>)> = Vec::new();
        let mut archived: HashMap<String, usize> = HashMap::new();
        let slot = |rows: &mut Vec<(String, Vec<Value>)>, folder: &str| -> usize {
            match rows.iter().position(|(f, _)| f == folder) {
                Some(i) => i,
                None => {
                    rows.push((folder.to_string(), Vec::new()));
                    rows.len() - 1
                }
            }
        };
        for s in found {
            let Some(folder) = project_path(s).filter(|f| !f.is_empty()) else { continue };
            if !s.get("interactive").is_some_and(truthy) {
                continue;
            }
            let i = slot(&mut rows, &folder);
            if s.get("archived").is_some_and(truthy) {
                *archived.entry(folder).or_default() += 1;
                continue;
            }
            rows[i].1.push(self.row(s));
        }
        for (_, listed) in rows.iter_mut() {
            listed.sort_by_key(|r| !r["pinned"].as_bool().unwrap_or(false));
        }
        let added: Vec<String> = saved["added"].as_array().into_iter().flatten().filter_map(|p| p.as_str().map(str::to_string)).collect();
        let mut candidates: Vec<String> = cwd.map(|c| c.display().to_string()).into_iter().collect();
        candidates.extend(added.into_iter().rev());
        let mut fresh: Vec<String> = Vec::new();
        for p in candidates {
            if !fresh.contains(&p) && !rows.iter().any(|(f, _)| *f == p) && is_dir(&p) {
                fresh.push(p);
            }
        }
        let cwd_text = cwd.map(|c| c.display().to_string());
        let hidden: Vec<String> = saved["hidden"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|p| p.as_str().map(str::to_string))
            .filter(|p| Some(p) != cwd_text.as_ref())
            .collect();
        let shown: Vec<String> = rows.iter().map(|(f, _)| f.clone()).chain(fresh).filter(|p| !hidden.contains(p)).collect();
        let names: Vec<String> = shown.iter().map(|p| { let n = name_of(p); if n.is_empty() { p.clone() } else { n } }).collect();
        shown
            .iter()
            .zip(names.iter())
            .take(limit.max(1))
            .map(|(p, n)| {
                let twice = names.iter().filter(|x| *x == n).count() > 1;
                let parent = Path::new(p).parent().map(|q| name_of(&q.display().to_string())).unwrap_or_default();
                let sessions = rows.iter().find(|(f, _)| f == p).map(|(_, r)| r.clone()).unwrap_or_default();
                let count = sessions.len();
                let listed = if every.contains(&Some(p.clone())) { sessions } else { sessions.into_iter().take(MAX_LISTED).collect() };
                json!({"path": p, "name": if twice && !parent.is_empty() { format!("{parent}/{n}") } else { n.clone() },
                       "missing": !is_dir(p), "sessions": listed, "count": count, "archived": archived.get(p).copied().unwrap_or(0)})
            })
            .collect()
    }

    fn flag(&self, sid: &str, name: &str, on: bool) -> Res<()> {
        let c = self.controller(sid)?;
        let path = c.dir.join("session.json");
        let mut data = home::read_json(&path).and_then(|v| v.as_object().cloned()).ok_or_else(|| Fail::Unexpected("session.json".into()))?;
        if on {
            data.insert(name.into(), json!(true));
        } else {
            data.remove(name);
        }
        if name == "archived" && on {
            data.remove("pinned");
        }
        std::fs::write(&path, crate::pyjson::indented_ascii(&Value::Object(data)) + "\n").map_err(|e| Fail::Unexpected(e.to_string()))?;
        let state = c.state();
        c.emit(json!({"type": "flags", "state": state}));
        Ok(())
    }

    fn search(&self, q: &str, limit: usize) -> Vec<Value> {
        let needle = q.trim().to_lowercase();
        if needle.is_empty() {
            return Vec::new();
        }
        let mut hits = Vec::new();
        for s in session::all_sessions() {
            let m = info_map(&s.path);
            if !(m.get("interactive").is_some_and(truthy) && m.get("cwd").is_some_and(truthy)) {
                continue;
            }
            let title = str_of(m.get("title").unwrap_or(&Value::Null));
            let row = self.row(&m);
            let project = str_of(&row["project"]);
            let mut line = String::new();
            if !title.to_lowercase().contains(&needle) && !project.to_lowercase().contains(&needle) {
                let Ok(raw) = std::fs::read(s.path.join("log").join("journal.jsonl")) else { continue };
                if !String::from_utf8_lossy(&raw).to_lowercase().contains(&needle) {
                    continue;
                }
                let said: Vec<String> = webui::timeline(&s.path)
                    .into_iter()
                    .filter(|e| e["kind"] == "user" || e["kind"] == "assistant")
                    .map(|e| str_of(&e["text"]))
                    .collect();
                line = said.iter().flat_map(|t| t.lines()).find(|l| l.to_lowercase().contains(&needle)).unwrap_or("").trim().to_string();
                if line.is_empty() {
                    continue;
                }
                let lower = line.to_lowercase();
                let at_byte = lower.find(&needle).unwrap_or(0);
                let at = lower[..at_byte].chars().count();
                line = format!("{}{}", if at > 40 { "…" } else { "" }, webui::char_slice(&line, at.saturating_sub(40), at + 80));
            }
            let mut hit = row;
            hit["line"] = json!(line);
            hits.push(hit);
            if hits.len() >= limit {
                break;
            }
        }
        hits
    }

    pub fn list_project(&self, raw: &Value, listed: bool) -> Res<String> {
        let path = if listed { self.folder(raw)?.display().to_string() } else { str_of(raw) };
        if path.is_empty() {
            return Err(api(400, "Which folder?"));
        }
        let saved = settings::load_settings().get("web_projects").cloned().filter(Value::is_object).unwrap_or(json!({}));
        let list = |k: &str| -> Vec<String> { saved[k].as_array().into_iter().flatten().filter_map(|p| p.as_str().map(str::to_string)).filter(|p| *p != path).collect() };
        let (mut added, mut hidden) = (list("added"), list("hidden"));
        if listed {
            added.push(path.clone());
        } else {
            hidden.push(path.clone());
        }
        settings::save_setting("web_projects", json!({"added": added, "hidden": hidden})).map_err(refused)?;
        Ok(path)
    }

    fn found_projects(&self, q: &str, cwd: Option<&Path>) -> Vec<Value> {
        let needle = q.trim().to_lowercase();
        if needle.is_empty() {
            return Vec::new();
        }
        self.projects(cwd, usize::MAX, &[], None)
            .into_iter()
            .filter(|p| str_of(&p["name"]).to_lowercase().contains(&needle) && p["missing"] == false)
            .take(10)
            .map(|p| json!({"path": p["path"], "name": p["name"], "count": p["count"]}))
            .collect()
    }

    fn overview(&self, cwd: Option<&Path>, limit: usize, every: &[Option<String>]) -> Res<Value> {
        let found = self.listed_sessions();
        let all_projects = self.projects(cwd, usize::MAX, every, Some(&found));
        let listed: Vec<String> = all_projects.iter().map(|p| str_of(&p["path"])).collect();
        let loose_all: Vec<&Map<String, Value>> = found.iter().filter(|s| s.get("interactive").is_some_and(truthy) && project_path(s).is_none()).collect();
        let archived = loose_all.iter().filter(|s| s.get("archived").is_some_and(truthy)).count();
        let mut loose: Vec<Value> = loose_all.iter().filter(|s| !s.get("archived").is_some_and(truthy)).map(|s| self.row(s)).collect();
        loose.sort_by_key(|r| !r["pinned"].as_bool().unwrap_or(false));
        let count = loose.len();
        let loose_shown: Vec<Value> = if every.contains(&None) { loose.clone() } else { loose.iter().take(MAX_LISTED).cloned().collect() };
        let no_project = json!({"path": null, "name": "No project", "missing": false, "sessions": loose_shown, "count": count, "archived": archived});
        let pinned: Vec<Value> = found
            .iter()
            .filter(|s| s.get("interactive").is_some_and(truthy) && s.get("pinned").is_some_and(truthy) && !s.get("archived").is_some_and(truthy))
            .filter(|s| project_path(s).map_or(true, |p| listed.contains(&p)))
            .map(|s| self.row(s))
            .collect();
        let total = all_projects.len();
        let projects: Vec<Value> = all_projects.into_iter().take(limit.max(1)).collect();
        let rows = match cwd {
            Some(c) => projects.iter().find(|p| p["path"] == json!(c.display().to_string())).map(|p| p["sessions"].clone()).unwrap_or(json!([])),
            None => no_project["sessions"].clone(),
        };
        let s = settings::load_settings();
        let fresh = settings::new_config(cwd.unwrap_or(&self.cwd), true, &Map::new()).map_err(refused)?;
        Ok(json!({"version": VERSION, "message_modes": ["steer", "queue"],
            "cwd": cwd.map(|c| c.display().to_string()), "no_project": no_project,
            "home": home::user_home().display().to_string(), "sessions": rows,
            "model": fresh.get("model"), "reasoning_effort": fresh.get("reasoning_effort"),
            "projects": projects, "projects_total": total, "pinned": pinned,
            "trust": cwd.map(settings::trust).map_or(Value::Null, |t| json!(t)),
            "project": cwd.map(settings::project_key),
            "efforts": EFFORTS,
            "theme": s.get("web_theme").filter(|v| truthy(v)).cloned().unwrap_or(json!("system")),
            "show_thinking": s.get("show_thinking").filter(|v| truthy(v)).cloned().unwrap_or(json!("full")),
            "ready": self.ready(&s), "git": cwd.is_some_and(|c| settings::git_root(c).is_some())}))
    }

    /// Whether a new session would have something to sign its requests with.
    fn ready(&self, s: &Map<String, Value>) -> bool {
        if s.get("gateway").is_some_and(truthy) {
            return true;
        }
        if s.get("active_connection").is_some_and(truthy) {
            return workbench::credential(s)["ready"] == true;
        }
        let cfg: Map<String, Value> = ["provider", "api_base", "api_key_env", "auth"]
            .iter()
            .filter_map(|k| Some((k.to_string(), s.get(*k).filter(|v| !v.is_null())?.clone())))
            .collect();
        settings::credentials_problem(&Config(cfg)).is_none()
    }

    fn credentials(&self) -> Vec<Value> {
        let store = auth::Store::new();
        let acct = store.active().unwrap_or_default();
        let signed_in = acct.get("refresh_token").is_some_and(truthy);
        let detail = if signed_in { str_of(acct.get("email").filter(|v| truthy(v)).or(acct.get("plan")).unwrap_or(&Value::Null)) } else { String::new() };
        let mut rows = vec![json!({"id": "chatgpt", "label": "ChatGPT", "present": signed_in, "source": if signed_in { "sign-in" } else { "" },
                                   "detail": detail, "primary": true, "name": "ChatGPT"})];
        let saved = store.api_keys();
        for spec in crate::connections::services() {
            let env = spec.api_key_env;
            let source = if std::env::var(env).is_ok_and(|v| !v.is_empty()) {
                "environment"
            } else if saved.iter().any(|(k, _)| k == env) {
                "saved"
            } else {
                ""
            };
            rows.push(json!({"id": spec.name, "label": format!("{} API key", spec.label), "name": spec.label, "present": !source.is_empty(),
                             "source": source, "detail": env, "provider": spec.provider,
                             "primary": spec.name == "openai" || spec.name == "anthropic"}));
        }
        rows
    }

    fn current_service(s: &Map<String, Value>) -> Value {
        if s.get("gateway").is_some_and(truthy) {
            return Value::Null;
        }
        let name = s.get("provider").filter(|v| truthy(v)).map(str_of).unwrap_or_else(|| "openai-responses".into());
        let Ok(kind) = ProviderKind::parse(Some(&name)) else { return Value::Null };
        let own = kind.api_base().trim_end_matches('/').to_string();
        let base = s.get("api_base").filter(|v| truthy(v)).map(str_of).unwrap_or(own.clone()).trim_end_matches('/').to_string();
        if kind == ProviderKind::Responses {
            let mut cfg = Config::defaults();
            cfg.update(s);
            return if base != own { Value::Null } else if webui::plan_signs(&cfg) { json!("chatgpt") } else { json!("openai") };
        }
        for spec in crate::connections::services() {
            let spec_base = if spec.api_base.is_empty() { own.clone() } else { spec.api_base.to_string() };
            if spec.provider == name && spec_base.trim_end_matches('/') == base {
                return json!(spec.name);
            }
        }
        Value::Null
    }

    pub fn settings(&self, cwd: Option<&Path>) -> Res<Value> {
        let s = settings::load_settings();
        let user = home::home().join("AGENTS.md");
        let signin = lock(&self.signin).clone();
        let skills_root = cwd.map(Path::to_path_buf).unwrap_or_else(home::home);
        let trusted = cwd.is_some_and(|c| settings::trust(c) == Some(true));
        let skills: Vec<Value> = crate::skills::skills(&skills_root, trusted)
            .into_iter()
            .map(|k| json!({"name": k.name, "description": k.description, "path": k.path.display().to_string()}))
            .collect();
        let mcp: Vec<Value> = crate::mcp::servers(&s)
            .into_iter()
            .map(|(n, spec)| json!({"name": n, "target": crate::mcp::describe(&spec), "kind": if spec.get("url").is_some_and(truthy) { "url" } else { "command" }}))
            .collect();
        let active = s.get("active_connection").map(str_of).unwrap_or_default();
        let values: Map<String, Value> = SETTINGS.iter().map(|(k, _)| (k.to_string(), s.get(*k).cloned().unwrap_or(Value::Null))).collect();
        Ok(json!({"credentials": self.credentials(),
            "signin": {"url": signin.get("url").cloned().unwrap_or(Value::Null), "error": signin.get("error").cloned().unwrap_or(Value::Null), "done": signin.get("done").cloned().unwrap_or(Value::Null)},
            "provider": s.get("provider").filter(|v| truthy(v)).cloned().unwrap_or(json!("openai-responses")),
            "model": settings::new_config(cwd.unwrap_or(&self.cwd), true, &Map::new()).map_err(refused)?.get("model"),
            "current": Self::current_service(&s),
            "gateway": s.get("gateway").is_some_and(truthy), "api_base": s.get("api_base"),
            "connection_name": s.get("connections").and_then(|c| c.get(&active)).and_then(|p| p.get("name")),
            "connection_credential": workbench::credential(&s),
            "values": values, "mcp": mcp, "skills": skills,
            "instructions": user.is_file().then(|| user.display().to_string()),
            "home": home::home().display().to_string(), "version": VERSION,
            "paths": {"config": settings::settings_path().display().to_string(), "sessions": home::sessions_dir().display().to_string()}}))
    }

    fn save_key(&self, service: &str, key: &str, make_default: bool) -> Res<()> {
        let spec = crate::connections::service(service).filter(|_| !key.trim().is_empty()).ok_or_else(|| api(400, "No key was given."))?;
        let store = auth::Store::new();
        let others = store.has_login() || crate::connections::services().any(|s| auth::api_key(s.api_key_env).is_some());
        store.set_api_key(spec.api_key_env, Some(key.trim())).map_err(refused)?;
        if make_default || !others {
            crate::connections::set_default_provider(spec.provider, &Self::preset(service)).map_err(refused)?;
        }
        Ok(())
    }

    fn use_service(&self, service: &str) -> Res<()> {
        if service == "chatgpt" {
            crate::connections::set_default_provider("openai-responses", &Self::preset(service)).map_err(refused)?;
            return Ok(());
        }
        let spec = crate::connections::service(service).ok_or_else(|| api(400, format!("Unknown service {}.", crate::pyjson::py_repr(service))))?;
        crate::connections::set_default_provider(spec.provider, &Self::preset(service)).map_err(refused)?;
        Ok(())
    }

    fn preset(service: &str) -> Map<String, Value> {
        let mut m = Map::new();
        match service {
            "chatgpt" => {
                m.insert("auth".into(), json!("auto"));
            }
            "openai" => {
                m.insert("auth".into(), json!("api_key"));
            }
            _ => {
                if let Some(spec) = crate::connections::service(service).filter(|s| s.provider == "openai-chat") {
                    if !spec.api_base.is_empty() {
                        m.insert("api_base".into(), json!(spec.api_base));
                    }
                    if !spec.api_key_env.is_empty() {
                        m.insert("api_key_env".into(), json!(spec.api_key_env));
                    }
                    if !spec.model.is_empty() {
                        m.insert("model".into(), json!(spec.model));
                    }
                }
            }
        }
        m
    }

    fn sign_out(&self, service: &str) -> Res<()> {
        let store = auth::Store::new();
        if let Some(spec) = crate::connections::service(service) {
            store.set_api_key(spec.api_key_env, None).map_err(refused)?;
        } else if service == "chatgpt" {
            auth::logout(&store).map_err(refused)?;
        } else {
            return Err(api(400, "There is no such credential."));
        }
        Ok(())
    }

    /// Starts the ChatGPT sign-in: the browser part happens at the address returned; settings() says when it is done.
    fn sign_in(&self) -> Value {
        let state = Arc::new(Mutex::new(json!({"url": null, "error": null, "done": false})));
        *lock(&self.signin) = Value::Null;
        let (tx, rx) = std::sync::mpsc::channel::<()>();
        let shared = state.clone();
        let hub_signin = self.signin.clone();
        std::thread::spawn(move || {
            let opened_state = shared.clone();
            let opened_tx = tx.clone();
            let opened = move |url: &str| {
                lock(&opened_state)["url"] = json!(url);
                let _ = opened_tx.send(());
            };
            let opts = auth::LoginOptions { new_account: false, port: 1455, open_browser: &opened, notify: &|_| {}, timeout: Duration::from_secs(600) };
            match auth::login(&auth::Store::new(), &opts) {
                Ok(_) => lock(&shared)["done"] = json!(true),
                Err(e) => lock(&shared)["error"] = json!(e.to_string()),
            }
            *lock(&hub_signin) = lock(&shared).clone();
            let _ = tx.send(());
        });
        let _ = rx.recv_timeout(Duration::from_secs(20));
        let now = lock(&state).clone();
        *lock(&self.signin) = now.clone();
        json!({"url": now["url"], "error": now["error"], "done": now["done"]})
    }

    fn remove(&self, sid: &str) -> Res<()> {
        let c = self.controller(sid)?;
        c.idle()?;
        if c.locked_elsewhere() {
            return Err(api(409, "This session is working in another process. Stop it before deleting it."));
        }
        if self.workbench.owner_terminals_running(sid) {
            return Err(api(409, "Close this conversation's integrated terminals before deleting it."));
        }
        self.workbench.forget_terminals(sid);
        c.emit(json!({"type": "deleted"}));
        c.close();
        crate::suggestions::cancel(&c.dir);
        lock(&self.controllers).remove(sid);
        let trash = home::home().join("trash");
        let _ = std::fs::create_dir_all(&trash);
        let mut target = trash.join(sid);
        if target.exists() {
            target = trash.join(format!("{sid}-{}", now() as i64));
        }
        std::fs::rename(&c.dir, &target).map_err(|e| Fail::Unexpected(format!("OSError: {e}")))?;
        Ok(())
    }

    /// Paths in `cwd` that match what was typed after an @, best first: git's own list where there is one.
    fn files(&self, cwd: &Path, q: &str) -> Vec<String> {
        let listed = std::process::Command::new("git")
            .args(["-c", "core.fsmonitor=false", "ls-files", "--cached", "--others", "--exclude-standard"])
            .current_dir(cwd)
            .stdin(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .output()
            .ok()
            .filter(|o| o.status.success())
            .map(|o| String::from_utf8_lossy(&o.stdout).lines().map(str::to_string).collect::<Vec<_>>());
        let names = listed.unwrap_or_else(|| {
            let mut names = Vec::new();
            walk(cwd, cwd, &mut names);
            names
        });
        let q = q.to_lowercase();
        let base = |n: &str| Path::new(n).file_name().map(|b| b.to_string_lossy().to_lowercase()).unwrap_or_default();
        let mut hits: Vec<String> = names.into_iter().take(FILES_MAX).filter(|n| n.to_lowercase().contains(&q)).collect();
        hits.sort_by_key(|n| (!base(n).contains(&q), !base(n).starts_with(&q), n.chars().count()));
        hits.truncate(30);
        hits
    }

    fn commands(&self, cwd: Option<&Path>, c: Option<&Arc<Controller>>) -> Vec<Value> {
        let (dir, project) = match c {
            Some(c) => (c.cwd.clone(), c.config().get("project_instructions") != &json!(false)),
            None => (cwd.map(Path::to_path_buf).unwrap_or_else(home::home), cwd.is_some_and(|c| settings::trust(c) == Some(true))),
        };
        crate::usercommands::available(&dir, project, &PAGE_COMMANDS)
            .into_iter()
            .map(|cmd| json!({"name": cmd.name, "description": cmd.description, "kind": match cmd.kind {
                crate::usercommands::Kind::Builtin => "builtin",
                crate::usercommands::Kind::File => "file",
                crate::usercommands::Kind::Skill => "skill",
            }}))
            .collect()
    }

    fn expand(&self, c: &Controller, text: &str) -> String {
        if !text.trim_start().starts_with('/') {
            return text.to_string();
        }
        let project = c.config().get("project_instructions") != &json!(false);
        crate::usercommands::expand(&c.cwd, text, project, &PAGE_COMMANDS).unwrap_or_else(|| text.to_string())
    }

    fn pictures(&self, c: &Controller, names: &Value) -> Res<Images> {
        let mut found = Vec::new();
        for name in names.as_array().into_iter().flatten().take(IMAGES_MAX) {
            let name = str_of(name);
            let path = c.dir.join("images").join(&name);
            if !picture_name(&name) || !path.is_file() {
                return Err(api(404, "An image of that message is no longer there."));
            }
            found.push((name, std::fs::read(&path).unwrap_or_default()));
        }
        Ok(found)
    }

    /// A new session in `cwd`, started as the terminal interface starts one.
    fn create(&self, cwd: Option<&Path>, worktree: &Value) -> Res<Arc<Controller>> {
        if Workbench::config_problem().is_some() {
            return Err(api(409, "Fix the invalid configuration in Service health before starting a conversation."));
        }
        if let Some(c) = cwd {
            if settings::trust(c).is_none() {
                return Err(api_with(409, "Do you trust the files in this folder?", json!({"code": "needs_trust", "project": settings::project_key(c)})));
            }
        }
        let d = match (truthy(worktree), cwd) {
            (true, Some(cwd)) => {
                let Some(w) = worktree.as_object() else { return Err(api(400, "Invalid worktree.")) };
                let base = w.get("base").map(str_of).unwrap_or_default();
                let target = crate::gitflow::new_worktree(cwd, &str_of(w.get("branch").unwrap_or(&Value::Null)), &base)?;
                create_session(Some(&target), Some((cwd, &str_of(&w["branch"]), &base))).map_err(refused)?
            }
            _ => create_session(cwd, None).map_err(refused)?,
        };
        if let Some(c) = cwd {
            let hidden = settings::load_settings().get("web_projects").and_then(|w| w.get("hidden")).cloned().unwrap_or(json!([]));
            if hidden.as_array().is_some_and(|h| h.contains(&json!(c.display().to_string()))) {
                self.list_project(&json!(c.display().to_string()), true)?;
            }
        }
        let info = info_map(&d);
        let c = Controller::open(&d, Path::new(&str_of(&info["cwd"])));
        lock(&self.controllers).insert(sid_of(&d), c.clone());
        Ok(c)
    }

    /// The models a session with this config can switch to: at once when fetched before, else fetched now.
    fn models_now(&self, cfg: &Config) -> Res<Vec<String>> {
        let key = models_key(cfg);
        if let Some(hit) = lock(&self.models_seen).get(&key).cloned() {
            return Ok(hit);
        }
        let got = fetch_models(cfg).map_err(|e| api(502, e))?;
        lock(&self.models_seen).insert(key, got.clone());
        Ok(got)
    }
}

fn models_key(cfg: &Config) -> String {
    if let Some(gw) = cfg.get("gateway").as_object().filter(|g| !g.is_empty()) {
        return format!("gateway|{}|{}|{}", str_of(gw.get("api_base").unwrap_or(&Value::Null)), str_of(gw.get("api_key_env").unwrap_or(&Value::Null)), Value::Object(gw.clone()));
    }
    format!("{}|{}|{}|{}", cfg.text_or("provider", "openai-responses"), cfg.text_or("api_base", ""), cfg.text_or("api_key_env", ""), cfg.text_or("auth", "auto"))
}

/// ui._fetch_models: the model list of the service a config signs in to.
pub fn fetch_models(cfg: &Config) -> Result<Vec<String>, String> {
    let failed = |e: String| format!("Could not list models: {e}");
    let provider = cfg.text_or("provider", "openai-responses");
    if let Some(gw) = cfg.get("gateway").as_object().filter(|g| !g.is_empty()) {
        let key = auth::api_key(&str_of(gw.get("api_key_env").unwrap_or(&Value::Null))).unwrap_or_default();
        return auth::list_models(&key, &str_of(gw.get("api_base").unwrap_or(&Value::Null))).map(|m| m.into_iter().map(|(s, _)| s).collect()).map_err(|e| failed(e.to_string()));
    }
    let base = cfg.text_or("api_base", "");
    let official = base.trim_end_matches('/') == ProviderKind::Responses.api_base();
    if provider == "openai-responses" && official && webui::plan_signs(cfg) {
        let token = auth::Store::new().access_token(false).map_err(|e| failed(e.to_string()))?;
        let _ = crate::models::refresh_models(&token, &base, &provider);
        return auth::list_models(&token, &base).map(|m| m.into_iter().map(|(s, _)| s).collect()).map_err(|e| failed(e.to_string()));
    }
    let key = if cfg.text_or("auth", "auto") == "none" { None } else { auth::session_key(&cfg.text_or("api_key_env", "")) };
    if provider == "anthropic" {
        let Some(key) = key else {
            return Err(format!("No Anthropic API key: `tokencode login anthropic` saves one (or set ${}).", cfg.text_or("api_key_env", "None")));
        };
        return crate::models::refresh_models(&key, &base, &provider).map(|m| m.iter().filter_map(|x| x["slug"].as_str().map(str::to_string)).collect()).map_err(failed);
    }
    let can_list = key.is_some() || provider == "openai-chat" || cfg.text_or("auth", "auto") == "none";
    if !can_list {
        return Ok(Vec::new());
    }
    auth::list_models(&key.unwrap_or_default(), &base).map(|m| m.into_iter().map(|(s, _)| s).collect()).map_err(|e| failed(e.to_string()))
}

fn walk(root: &Path, dir: &Path, names: &mut Vec<String>) {
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    let mut dirs = Vec::new();
    for e in entries.flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        let path = e.path();
        if path.is_dir() {
            if !name.starts_with('.') && name != "node_modules" && name != "__pycache__" {
                dirs.push(path);
            }
        } else if let Ok(rel) = path.strip_prefix(root) {
            names.push(rel.display().to_string());
        }
    }
    if names.len() > FILES_MAX {
        return;
    }
    for d in dirs {
        walk(root, &d, names);
        if names.len() > FILES_MAX {
            return;
        }
    }
}

fn picture_name(name: &str) -> bool {
    let b = name.as_bytes();
    b.len() >= 8 && b[..4].iter().all(u8::is_ascii_digit) && b[4] == b'.' && matches!(&name[5..], "png" | "jpg" | "gif" | "webp")
}

const DISPLAY_NOTE: &str = "\n## Displaying images\n\nIn the web and desktop interfaces, show a local image in your reply with `![description](path/to/image.png)`.\nPaths can be absolute or relative to the working directory. Images must be in the working directory, session directory,\nor system temporary directory. Adding an image to your transcript lets you inspect it; it does not display it in your\nreply.\n";
const INTERACTIVE_NOTE: &str = "\nThis is an interactive session with a person. A reply without a tool call ends your turn and is shown to them; their next message continues the session.\n";

/// session.create(cwd, interactive=True, web=True[, worktree]): a folder of its own under workspaces/ for No
/// project, the display note in the prompt.
pub fn create_session(cwd: Option<&Path>, worktree: Option<(&Path, &str, &str)>) -> Result<PathBuf, String> {
    let sid = format!("{}-{}", home::local_time(now()).compact(), &home::uuid4_hex()[..6]);
    let d = home::sessions_dir().join(&sid);
    std::fs::create_dir_all(&d).map_err(|e| e.to_string())?;
    let (cwd, project) = match cwd {
        Some(c) => (c.to_path_buf(), true),
        None => {
            let w = home::home().join("workspaces").join(&sid);
            std::fs::create_dir_all(&w).map_err(|e| e.to_string())?;
            (std::fs::canonicalize(&w).unwrap_or(w), false)
        }
    };
    std::fs::write(d.join("prompt.md"), format!("{}{DISPLAY_NOTE}{INTERACTIVE_NOTE}", session::PROMPT)).map_err(|e| e.to_string())?;
    let mut config = settings::new_config(&cwd, true, &Map::new())?;
    let trusted_in = worktree.map(|(p, _, _)| p.to_path_buf()).unwrap_or_else(|| cwd.clone());
    config.entry("project_instructions").or_insert(json!(project && settings::trust(&trusted_in) == Some(true)));
    if !project {
        config.insert("workdir".into(), json!(cwd.display().to_string()));
        config.insert("project_instructions".into(), json!(false));
    }
    std::fs::write(d.join("config.json"), crate::pyjson::indented_ascii(&Value::Object(config)) + "\n").map_err(|e| e.to_string())?;
    let mut info = json!({"id": sid, "cwd": cwd.display().to_string(), "project": if project { json!(cwd.display().to_string()) } else { Value::Null },
                          "created": home::local_time(now()).iso(), "interactive": true});
    if let (Some((p, branch, base)), true) = (worktree, project) {
        info["project"] = json!(p.display().to_string());
        info["worktree"] = json!({"branch": branch, "base": base});
    }
    std::fs::write(d.join("session.json"), crate::pyjson::indented_ascii(&info) + "\n").map_err(|e| e.to_string())?;
    Ok(d)
}

const SETTINGS: [(&str, &[&str]); 5] = [
    ("show_thinking", &["titles", "full", "off"]),
    ("web_theme", &["system", "light", "dark"]),
    ("notify", &["bell", "system", "off"]),
    ("progress_updates", &[]),
    ("next_question", &[]),
];

// ---- files a reply points at ------------------------------------------------------------------------------------ //
fn suffix(path: &Path) -> String {
    path.extension().map(|e| format!(".{}", e.to_string_lossy().to_lowercase())).unwrap_or_default()
}

fn percent_decode(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() + 0 && i + 2 <= bytes.len() - 1 {
            if let Ok(b) = u8::from_str_radix(&raw[i + 1..i + 3], 16) {
                out.push(b);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// A path a reply links to, resolved in the session's working directory and kept to the same roots as its images.
fn linked_file(c: &Controller, raw: &str) -> Res<PathBuf> {
    let bad = || api(400, "That is not a local file path.");
    if raw.is_empty() || raw.chars().any(|ch| (ch as u32) < 32) {
        return Err(bad());
    }
    let mut raw = raw.to_string();
    if raw.to_lowercase().starts_with("file:") {
        let rest = &raw[5..];
        let (netloc, path) = match rest.strip_prefix("//") {
            Some(r) => match r.find('/') {
                Some(i) => (&r[..i], &r[i..]),
                None => (r, ""),
            },
            None => ("", rest),
        };
        if !(netloc.is_empty() || netloc == "localhost") || !path.starts_with('/') {
            return Err(bad());
        }
        raw = path.split(['?', '#']).next().unwrap_or("").to_string();
    } else if regex_lite::Regex::new(r"^[a-zA-Z][a-zA-Z0-9+.-]*:").expect("pattern").is_match(&raw) {
        return Err(bad());
    }
    let raw = percent_decode(&raw);
    if raw.starts_with("//") || raw.starts_with('\\') || raw.chars().any(|ch| (ch as u32) < 32) {
        return Err(bad());
    }
    let workdir = std::fs::canonicalize(c.workdir()).unwrap_or_else(|_| c.workdir());
    let roots = control::roots(&workdir, &c.dir);
    let path = control::expand_user(&raw);
    let path = if path.is_absolute() { path } else { workdir.join(path) };
    let path = std::fs::canonicalize(&path).unwrap_or(path);
    if !roots.iter().any(|r| path.starts_with(r)) {
        return Err(api(404, "This file is outside the session's working, session and temporary directories."));
    }
    if !path.is_file() {
        return Err(api(404, "This file no longer exists, or is not a regular file."));
    }
    Ok(path)
}

fn linked_file_info(path: &Path) -> Value {
    use std::os::unix::fs::PermissionsExt;
    let s = suffix(path);
    let executable = std::fs::metadata(path).map(|m| m.permissions().mode() & 0o111 != 0).unwrap_or(false);
    let can_open = (PREVIEW_FILES.contains(&s.as_str()) || OPEN_FILES.contains(&s.as_str())) && !executable;
    json!({"path": path.display().to_string(), "name": path.file_name().unwrap_or_default().to_string_lossy(), "can_open": can_open,
           "can_preview": can_open && cfg!(target_os = "macos") && PREVIEW_FILES.contains(&s.as_str()),
           "reveal_label": if cfg!(target_os = "macos") { "Show in Finder" } else { "Show in folder" }})
}

fn file_preview(path: &Path) -> Res<Value> {
    let info = linked_file_info(path);
    let s = suffix(path);
    let image = [".png", ".jpg", ".jpeg", ".gif", ".webp"].contains(&s.as_str());
    let with = |status: u16, message: &str| api_with(status, message, json!({"file": info.clone()}));
    if [".docx", ".xlsx", ".pptx", ".odt", ".ods", ".odp", ".zip"].contains(&s.as_str()) {
        return Err(with(415, "This document type has no inline preview. Download it or open it with an app instead."));
    }
    let size = std::fs::metadata(path).map(|m| m.len()).map_err(|_| api(404, "This file could not be found or read."))?;
    let merged = |extra: Value| {
        let mut v = info.clone();
        for (k, x) in extra.as_object().into_iter().flatten() {
            v[k] = x.clone();
        }
        v
    };
    if s == ".pdf" {
        if size > 30_000_000 {
            return Err(with(413, "PDF preview is limited to 30 MB. Use Download or Open in app."));
        }
        let mut head = [0u8; 5];
        let ok = std::fs::File::open(path).and_then(|mut f| f.read_exact(&mut head)).is_ok() && &head == b"%PDF-";
        if !ok {
            return Err(with(415, "This file does not look like a PDF."));
        }
        return Ok(merged(json!({"kind": "pdf", "size": size})));
    }
    let limit = if image { IMAGE_MAX as u64 } else { TEXT_PREVIEW_MAX };
    if size > limit {
        return Err(with(413, &format!("This file is too large to preview (limit {} MB). Download it or open it with an app instead.", limit / 1_000_000)));
    }
    if image {
        return Ok(merged(json!({"kind": "image", "size": size})));
    }
    let data = std::fs::read(path).map_err(|_| api(404, "This file could not be found or read."))?;
    let binary = || with(415, "This is a binary file or not UTF-8 text. Download it or open it with an app instead.");
    let text = String::from_utf8(data.strip_prefix(b"\xef\xbb\xbf").unwrap_or(&data).to_vec()).map_err(|_| binary())?;
    if text.chars().any(|c| (c as u32) < 32 && !"\n\r\t\x0c".contains(c)) {
        return Err(binary());
    }
    if s == ".csv" || s == ".tsv" {
        let rows = workbench::csv_rows(&text, if s == ".tsv" { '\t' } else { ',' });
        let cut = rows.len() > 1000;
        return Ok(merged(json!({"kind": "csv", "size": data.len(), "rows": rows.into_iter().take(1000).collect::<Vec<_>>(), "cut": cut})));
    }
    Ok(merged(json!({"kind": "text", "size": data.len(), "text": text})))
}

fn linked_file_action(path: &Path, action: &str) -> Res<()> {
    let info = linked_file_info(path);
    if !matches!(action, "open" | "reveal" | "preview") {
        return Err(api(400, "Unknown file action."));
    }
    if action == "open" && info["can_open"] != true {
        return Err(api(415, "This type of file is not opened automatically. Use Show in folder or Download instead."));
    }
    if action == "preview" && info["can_preview"] != true {
        return Err(api(415, "Preview is available for PDFs and images on macOS."));
    }
    let mut cmd = if cfg!(target_os = "macos") {
        let mut c = std::process::Command::new("/usr/bin/open");
        match action {
            "reveal" => {
                c.arg("-R");
            }
            "preview" => {
                c.args(["-a", "Preview"]);
            }
            _ => {}
        }
        c.arg(path);
        c
    } else {
        let mut c = std::process::Command::new("xdg-open");
        c.arg(if action == "reveal" { path.parent().unwrap_or(path) } else { path });
        c
    };
    let run = cmd.stdin(std::process::Stdio::null()).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null()).status();
    match run {
        Ok(s) if s.success() => Ok(()),
        Ok(_) => Err(api(409, "The system could not open this file. Check that a suitable application is installed.")),
        Err(_) => Err(api(409, "The system could not open this file. Use Download or Copy path instead.")),
    }
}

// ---- HTTP ------------------------------------------------------------------------------------------------------- //
struct Request {
    method: String,
    target: String,
    headers: Vec<(String, String)>,
}

impl Request {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_str())
    }
}

/// Python's urllib.parse.parse_qs, first value of each, blank values left out.
fn parse_query(q: &str) -> Map<String, Value> {
    let mut out = Map::new();
    for pair in q.split('&') {
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        if v.is_empty() || k.is_empty() {
            continue;
        }
        let k = percent_decode(&k.replace('+', " "));
        let v = percent_decode(&v.replace('+', " "));
        out.entry(k).or_insert(json!(v));
    }
    out
}

pub struct Response {
    status: u16,
    body: Vec<u8>,
    kind: String,
    headers: Vec<(String, String)>,
}

impl Response {
    fn new(status: u16, body: Vec<u8>, kind: &str) -> Response {
        Response { status, body, kind: kind.to_string(), headers: Vec::new() }
    }

    fn json(status: u16, payload: &Value) -> Response {
        Response::new(status, payload.to_string().into_bytes(), "application/json; charset=utf-8")
    }

    fn header(mut self, k: &str, v: &str) -> Response {
        self.headers.push((k.to_string(), v.to_string()));
        self
    }
}

fn reason(status: u16) -> &'static str {
    match status {
        200 => "OK",
        303 => "See Other",
        400 => "Bad Request",
        403 => "Forbidden",
        404 => "Not Found",
        409 => "Conflict",
        413 => "Request Entity Too Large",
        415 => "Unsupported Media Type",
        500 => "Internal Server Error",
        502 => "Bad Gateway",
        _ => "",
    }
}

fn write_response(out: &mut TcpStream, r: &Response, close: bool) -> std::io::Result<()> {
    let mut head = format!(
        "HTTP/1.1 {} {}\r\nServer: freehand\r\nContent-Type: {}\r\nContent-Length: {}\r\nCache-Control: no-store\r\nX-Content-Type-Options: nosniff\r\nReferrer-Policy: no-referrer\r\n",
        r.status,
        reason(r.status),
        r.kind,
        r.body.len()
    );
    if close {
        head.push_str("Connection: close\r\n");
    }
    for (k, v) in &r.headers {
        if k == "Cache-Control" {
            head = head.replace("Cache-Control: no-store\r\n", &format!("Cache-Control: {v}\r\n"));
            continue;
        }
        head.push_str(&format!("{k}: {v}\r\n"));
    }
    head.push_str("\r\n");
    out.write_all(head.as_bytes())?;
    out.write_all(&r.body)?;
    out.flush()
}

fn read_request(reader: &mut BufReader<TcpStream>) -> Option<Request> {
    let mut line = String::new();
    if reader.read_line(&mut line).ok()? == 0 {
        return None;
    }
    let mut parts = line.split_whitespace();
    let method = parts.next()?.to_string();
    let target = parts.next()?.to_string();
    let mut headers = Vec::new();
    loop {
        let mut h = String::new();
        if reader.read_line(&mut h).ok()? == 0 {
            return None;
        }
        let h = h.trim_end_matches(['\r', '\n']);
        if h.is_empty() {
            break;
        }
        if let Some((k, v)) = h.split_once(':') {
            headers.push((k.trim().to_string(), v.trim().to_string()));
        }
        if headers.len() > 200 {
            return None;
        }
    }
    Some(Request { method, target, headers })
}

pub struct Server {
    pub hub: Arc<Hub>,
    listener: TcpListener,
}

impl Server {
    pub fn bind(cwd: &Path, port: u16) -> std::io::Result<Server> {
        let listener = TcpListener::bind(("127.0.0.1", port))?;
        let port = listener.local_addr()?.port();
        Ok(Server { hub: Arc::new(Hub::new(cwd, port)), listener })
    }

    pub fn address(&self) -> String {
        format!("http://127.0.0.1:{}/?token={}", self.hub.port, self.hub.token)
    }

    pub fn serve(&self) {
        for stream in self.listener.incoming().flatten() {
            let hub = self.hub.clone();
            std::thread::spawn(move || connection(hub, stream));
        }
    }
}

fn connection(hub: Arc<Hub>, stream: TcpStream) {
    let Ok(read_half) = stream.try_clone() else { return };
    let mut out = stream;
    let mut reader = BufReader::new(read_half);
    loop {
        let Some(req) = read_request(&mut reader) else { return };
        let keep = handle(&hub, &req, &mut reader, &mut out);
        if !keep {
            return;
        }
    }
}

fn own_origins(hub: &Hub) -> [String; 2] {
    [format!("http://127.0.0.1:{}", hub.port), format!("http://localhost:{}", hub.port)]
}

fn cookie_name(hub: &Hub) -> String {
    format!("freehand_token_{}", hub.port)
}

fn allowed(hub: &Hub, req: &Request, changing: bool) -> bool {
    let own = own_origins(hub);
    if !own.contains(&format!("http://{}", req.header("Host").unwrap_or(""))) {
        return false;
    }
    if let Some(origin) = req.header("Origin") {
        if !own.iter().any(|o| o == origin) {
            return false;
        }
    }
    if changing && req.header("Content-Type").unwrap_or("").split(';').next().unwrap_or("").trim() != "application/json" {
        return false;
    }
    let mut given = String::new();
    for part in req.header("Cookie").unwrap_or("").split(';') {
        let (name, value) = part.trim().split_once('=').unwrap_or((part.trim(), ""));
        if name == cookie_name(hub) {
            given = value.to_string();
        }
    }
    if let Some(bearer) = req.header("Authorization").and_then(|a| a.strip_prefix("Bearer ")) {
        given = bearer.to_string();
    }
    constant_eq(given.as_bytes(), hub.token.as_bytes())
}

fn constant_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// Answers one request; returns whether the connection can carry another.
fn handle(hub: &Arc<Hub>, req: &Request, reader: &mut BufReader<TcpStream>, out: &mut TcpStream) -> bool {
    let (path, query) = req.target.split_once('?').unwrap_or((&req.target, ""));
    let path = path.to_string();
    let query = parse_query(query);
    let mut close = req.header("Connection").is_some_and(|c| c.eq_ignore_ascii_case("close"));
    hub.workbench.touch();
    if req.method == "GET" || req.method == "HEAD" {
        if path == "/" && query.contains_key("token") {
            let ok = constant_eq(str_of(&query["token"]).as_bytes(), hub.token.as_bytes())
                && own_origins(hub).contains(&format!("http://{}", req.header("Host").unwrap_or("")));
            let r = if ok {
                Response::new(303, Vec::new(), "text/plain; charset=utf-8")
                    .header("Location", "/")
                    .header("Set-Cookie", &format!("{}={}; HttpOnly; SameSite=Strict; Path=/", cookie_name(hub), hub.token))
            } else {
                Response::new(403, b"This link is not valid for the running server.\n".to_vec(), "text/plain; charset=utf-8")
            };
            return write_response(out, &r, close).is_ok() && !close;
        }
        if !allowed(hub, req, false) {
            let r = Response::new(403, b"Open TokenCode with the address `tokencode web` printed; this one carries no sign-in.\n".to_vec(), "text/plain; charset=utf-8");
            return write_response(out, &r, close).is_ok() && !close;
        }
        if let Some((data, kind)) = files::FILES.iter().find(|(name, _, _)| *name == path).map(|(_, d, k)| (*d, *k)) {
            let body = if path == "/" { themed(data) } else { data.to_vec() };
            let r = Response::new(200, body, kind).header("Content-Security-Policy", PAGE_CSP);
            return write_response(out, &r, close).is_ok() && !close;
        }
        let parts: Vec<&str> = path.split('/').filter(|p| !p.is_empty()).collect();
        if parts.len() == 4 && parts[..2] == ["api", "sessions"] && parts[3] == "events" {
            let after = req.header("Last-Event-ID").map(str::to_string).or_else(|| query.get("after").map(str_of)).filter(|a| !a.is_empty() && a.bytes().all(|b| b.is_ascii_digit())).and_then(|a| a.parse().ok());
            match hub.controller(parts[2]) {
                Ok(c) => events(&c, after, out),
                Err(e) => {
                    let (status, payload) = e.reply();
                    let _ = write_response(out, &Response::json(status, &payload), close);
                }
            }
            return false;
        }
        let r = match get(hub, &parts, &query) {
            Ok(r) => r,
            Err(e) => {
                let (status, payload) = e.reply();
                Response::json(status, &payload)
            }
        };
        return write_response(out, &r, close).is_ok() && !close;
    }
    if req.method == "POST" {
        if !allowed(hub, req, true) {
            let r = Response::json(403, &json!({"error": "This request did not come from TokenCode's own page.", "code": "forbidden"}));
            let _ = write_response(out, &r, true);
            return false;
        }
        let parts: Vec<&str> = path.split('/').filter(|p| !p.is_empty()).collect();
        let body = read_body(req, reader);
        let result = body.and_then(|data| post(hub, &parts, data));
        let r = match result {
            Ok(payload) => Response::json(200, &payload),
            Err(e) => {
                let (status, payload) = e.reply();
                if matches!(e, Fail::Api(400 | 413, _)) {
                    close = true;
                }
                Response::json(status, &payload)
            }
        };
        return write_response(out, &r, close).is_ok() && !close;
    }
    let r = Response::new(501, b"Unsupported method\n".to_vec(), "text/plain; charset=utf-8");
    let _ = write_response(out, &r, true);
    false
}

fn read_body(req: &Request, reader: &mut BufReader<TcpStream>) -> Res<Map<String, Value>> {
    let raw_len = req.header("Content-Length").unwrap_or("0").trim();
    let n: i64 = raw_len.parse().map_err(|_| api(400, "Invalid Content-Length header."))?;
    if n < 0 {
        return Err(api(400, "Invalid Content-Length header."));
    }
    if n as usize > BODY_MAX {
        return Err(api(413, "The request is too large."));
    }
    let mut buf = vec![0u8; n as usize];
    reader.read_exact(&mut buf).map_err(|_| api(400, "The request body is not JSON."))?;
    let data: Value = if buf.is_empty() { json!({}) } else { serde_json::from_slice(&buf).map_err(|_| api(400, "The request body is not JSON."))? };
    match data {
        Value::Object(m) => Ok(m),
        _ => Err(api(400, "The request body must be a JSON object.")),
    }
}

/// The page with the chosen theme already on it, for the first paint.
fn themed(page: &[u8]) -> Vec<u8> {
    let theme = settings::load_settings().get("web_theme").filter(|v| truthy(v)).map(str_of).unwrap_or_else(|| "system".into());
    if theme != "light" && theme != "dark" {
        return page.to_vec();
    }
    let text = String::from_utf8_lossy(page);
    text.replacen("<html lang=\"en\">", &format!("<html lang=\"en\" data-theme=\"{theme}\">"), 1).into_bytes()
}

/// Server-sent events: the session's state first, then missed buffered events (Last-Event-ID), then live ones.
fn events(c: &Arc<Controller>, after: Option<u64>, out: &mut TcpStream) {
    let (id, rx, first) = c.listen(after);
    let head = "HTTP/1.1 200 OK\r\nServer: freehand\r\nContent-Type: text/event-stream; charset=utf-8\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n";
    let write_event = |out: &mut TcpStream, event: &Value| -> std::io::Result<()> {
        let id = event.get("seq").map(|s| format!("id: {s}\n")).unwrap_or_default();
        out.write_all(format!("{id}data: {}\n\n", event).as_bytes())?;
        out.flush()
    };
    let result = (|| -> std::io::Result<()> {
        out.write_all(head.as_bytes())?;
        for event in first.as_array().into_iter().flatten() {
            write_event(out, event)?;
        }
        loop {
            match rx.recv_timeout(PING) {
                Ok(event) => write_event(out, &event)?,
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                    out.write_all(b": ping\n\n")?;
                    out.flush()?;
                }
                Err(_) => return Ok(()),
            }
        }
    })();
    let _ = result;
    c.unlisten(id);
}

fn q<'a>(query: &'a Map<String, Value>, key: &str) -> &'a str {
    query.get(key).and_then(Value::as_str).unwrap_or("")
}

fn get(hub: &Arc<Hub>, parts: &[&str], query: &Map<String, Value>) -> Res<Response> {
    let ok = |v: Value| Ok(Response::json(200, &v));
    match parts {
        ["api", "workbench", "bootstrap.js"] => {
            let values = serde_json::to_string(&workbench::state_read()).unwrap_or_default();
            let values = crate::pyjson::default(&serde_json::from_str::<Value>(&values).unwrap_or(json!({}))).replace('<', "\\u003c");
            Ok(Response::new(200, format!("window.freehandSavedState={values};").into_bytes(), "text/javascript; charset=utf-8"))
        }
        ["api", "workbench", action] => ok(hub.workbench.get(hub, action, query)?),
        ["api", "sessions", sid, "pdf"] => {
            let file = linked_file(&*hub.controller(sid)?, q(query, "path"))?;
            let info = file_preview(&file)?;
            if info["kind"] != "pdf" {
                return Err(api(415, "Not a PDF."));
            }
            let body = std::fs::read(&file).map_err(|_| api(404, "This file could not be found or read."))?;
            if body.len() > 30_000_000 {
                return Err(api(413, "PDF is too large."));
            }
            Ok(Response::new(200, body, "application/pdf").header("Content-Disposition", "inline").header("Content-Security-Policy", "sandbox; frame-ancestors 'self'"))
        }
        ["api", "ping"] => ok(json!({"build": "", "version": VERSION, "busy": hub.busy() || hub.workbench.terminals_running(), "pid": std::process::id()})),
        ["api", "state"] => {
            let limit = q(query, "projects").parse::<usize>().ok().filter(|_| q(query, "projects").bytes().all(|b| b.is_ascii_digit())).unwrap_or(MAX_LISTED);
            let mut every: Vec<Option<String>> = q(query, "all").split('\n').filter(|p| !p.is_empty()).map(|p| Some(p.to_string())).collect();
            if q(query, "all_no_project") == "1" {
                every.push(None);
            }
            let cwd = hub.location(query)?;
            ok(hub.overview(cwd.as_deref(), limit, &every)?)
        }
        ["api", "models"] => {
            let cwd = hub.location(query)?.unwrap_or_else(|| hub.cwd.clone());
            let cfg = Config(settings::new_config(&cwd, true, &Map::new()).map_err(refused)?);
            ok(json!({"models": hub.models_now(&cfg)?, "current": cfg.get("model")}))
        }
        ["api", "model-icons", name] if name.ends_with(".svg") => {
            let body = crate::modelicons::svg(&name[..name.len() - 4]).ok_or_else(|| api(404, "No such icon."))?;
            Ok(Response::new(200, body, "image/svg+xml")
                .header("Cache-Control", "max-age=604800")
                .header("Content-Security-Policy", "sandbox; default-src 'none'; style-src 'unsafe-inline'"))
        }
        ["api", "archived"] => {
            let project = if q(query, "no_project") == "1" { None } else { Some(q(query, "path").to_string()) };
            let hits: Vec<Value> = session::all_sessions()
                .iter()
                .map(|s| info_map(&s.path))
                .filter(|s| s.get("archived").is_some_and(truthy) && s.get("interactive").is_some_and(truthy) && project_path(s) == project)
                .map(|s| hub.row(&s))
                .collect();
            ok(json!({"hits": hits}))
        }
        ["api", "commands"] => {
            let sid = q(query, "session");
            let c = if sid.is_empty() { None } else { Some(hub.controller(sid)?) };
            let cwd = hub.location(query)?;
            ok(json!({"commands": hub.commands(cwd.as_deref(), c.as_ref())}))
        }
        ["api", "settings"] => {
            let cwd = hub.location(query)?;
            ok(hub.settings(cwd.as_deref())?)
        }
        ["api", "search"] => {
            let text: String = q(query, "q").chars().take(200).collect();
            let cwd = hub.location(query)?;
            ok(json!({"hits": hub.search(&text, 40), "projects": hub.found_projects(&text, cwd.as_deref())}))
        }
        ["api", "files"] => {
            let cwd = hub.location(query)?;
            ok(json!({"files": cwd.map(|c| hub.files(&c, q(query, "q"))).unwrap_or_default()}))
        }
        ["api", "mcp", name, "tools"] => {
            let s = settings::load_settings();
            let spec = crate::mcp::servers(&s).into_iter().find(|(n, _)| n == name).map(|(_, spec)| spec).ok_or_else(|| api(404, "No such MCP server."))?;
            let mut client = crate::mcp::open_client(name, &spec, Duration::from_secs(30)).map_err(|e| api(502, format!("{name}: {e}")))?;
            let tools = client.tools().map_err(|e| api(502, format!("{name}: {e}")))?;
            let tools: Vec<Value> = tools
                .iter()
                .map(|t| json!({"name": t["name"], "description": str_of(t.get("description").filter(|d| truthy(d)).unwrap_or(&json!(""))).trim().chars().take(400).collect::<String>()}))
                .collect();
            ok(json!({"tools": tools}))
        }
        ["api", "sessions", sid] => {
            let c = hub.controller(sid)?;
            ok(json!({"state": c.state(), "history": history(&c.dir)}))
        }
        ["api", "sessions", sid, which @ ("images" | "queued-images"), name] => {
            if !picture_name(name) {
                return Err(api(404, "No such image."));
            }
            let mut folder = hub.controller(sid)?.dir.clone();
            if *which == "queued-images" {
                folder = folder.join(".state").join("queue");
            }
            let path = folder.join("images").join(name);
            let data = std::fs::read(&path).map_err(|_| api(404, "No such image."))?;
            let kind = match &name[5..] {
                "png" => "image/png",
                "jpg" => "image/jpeg",
                "gif" => "image/gif",
                _ => "image/webp",
            };
            Ok(Response::new(200, data, kind).header("Cache-Control", "private, max-age=86400"))
        }
        ["api", "sessions", sid, "file"] => {
            let c = hub.controller(sid)?;
            let (data, kind) = c.image_file(q(query, "path")).map_err(|(s, m)| api(s, m))?;
            Ok(Response::new(200, data, kind))
        }
        ["api", "sessions", sid, which @ ("file-info" | "file-preview" | "download")] => {
            let path = linked_file(&*hub.controller(sid)?, q(query, "path"))?;
            match *which {
                "file-info" => ok(linked_file_info(&path)),
                "file-preview" => ok(file_preview(&path)?),
                _ => {
                    let too_large = || api(413, "This file is too large to download here. Use Show in folder instead.");
                    let size = std::fs::metadata(&path).map(|m| m.len()).map_err(|_| api(404, "This file could not be found or read."))?;
                    if size > DOWNLOAD_MAX {
                        return Err(too_large());
                    }
                    let body = std::fs::read(&path).map_err(|_| api(404, "This file could not be found or read."))?;
                    let name = path.file_name().unwrap_or_default().to_string_lossy().into_owned();
                    Ok(Response::new(200, body, "application/octet-stream")
                        .header("Content-Disposition", &format!("attachment; filename=download; filename*=UTF-8''{}", quote(&name)))
                        .header("Content-Security-Policy", "sandbox; default-src 'none'; frame-ancestors 'none'"))
                }
            }
        }
        ["api", "sessions", sid, "changes"] => {
            let c = hub.controller(sid)?;
            let sha = regex_lite::Regex::new(r"^[0-9a-f]{7,64}$").expect("pattern");
            for name in ["commit", "to"] {
                if !q(query, name).is_empty() && !sha.is_match(q(query, name)) {
                    return Err(api(400, "That is not a checkpoint."));
                }
            }
            let some = |k: &str| Some(q(query, k)).filter(|v| !v.is_empty());
            ok(c.changes(some("commit"), some("to"))?)
        }
        ["api", "sessions", sid, "rewind-preview"] => {
            let c = hub.controller(sid)?;
            let n: i64 = q(query, "n").parse().unwrap_or(-1);
            let mut preview = c.rewind_preview(n)?;
            if hub.workbench.idle_folder(hub, &c.workdir(), false).is_err() {
                preview = json!({"files": [], "off": "Another conversation is working in this folder. Only the conversation will be undone."});
            }
            ok(preview)
        }
        ["api", "sessions", sid, "context"] => ok(hub.controller(sid)?.context()),
        ["api", "sessions", sid, "export"] => {
            let c = hub.controller(sid)?;
            let md = q(query, "format") == "md";
            let body = if md { crate::export::export_markdown(&c.dir) } else { crate::export::export_html(&c.dir) };
            let ext = if md { "md" } else { "html" };
            let title = info_map(&c.dir).get("title").map(str_of).unwrap_or_default();
            let cleaned = regex_lite::Regex::new(r#"[\\/:*?"<>|\x00-\x1f]+"#).expect("pattern").replace_all(&title, "").into_owned();
            let cleaned = regex_lite::Regex::new(r"[\s.]+").expect("pattern").replace_all(&cleaned, "-").into_owned();
            let title: String = cleaned.trim_matches(['-', '_']).chars().take(80).collect();
            let plain = regex_lite::Regex::new(r"[^A-Za-z0-9_-]+").expect("pattern").replace_all(&title, "").trim_matches(['-', '_']).to_string();
            let plain = if plain.is_empty() { sid.to_string() } else { plain };
            let wide = quote(&format!("freehand-{}.{ext}", if title.is_empty() { sid.to_string() } else { title }));
            Ok(Response::new(200, body.into_bytes(), if md { "text/markdown; charset=utf-8" } else { "text/html; charset=utf-8" })
                .header("Content-Disposition", &format!("attachment; filename=\"freehand-{plain}.{ext}\"; filename*=UTF-8''{wide}"))
                .header("Content-Security-Policy", "sandbox"))
        }
        ["api", "sessions", sid, "models"] => {
            let c = hub.controller(sid)?;
            let cfg = c.config();
            ok(json!({"models": hub.models_now(&cfg)?, "current": cfg.get("model")}))
        }
        _ => Err(api(404, "Not found.")),
    }
}

/// urllib.parse.quote(s, safe=""): every byte but letters, digits and `_.-~` escaped.
fn quote(s: &str) -> String {
    s.bytes().map(|b| if b.is_ascii_alphanumeric() || b"_.-~".contains(&b) { (b as char).to_string() } else { format!("%{b:02X}") }).collect()
}

fn post(hub: &Arc<Hub>, parts: &[&str], data: Map<String, Value>) -> Res<Value> {
    let d = |k: &str| data.get(k).cloned().unwrap_or(Value::Null);
    let location = |data: &Map<String, Value>| hub.location(data);
    match parts {
        ["api", "model-icons"] => {
            let names: Vec<String> = d("models").as_array().into_iter().flatten().take(1000).filter(|n| truthy(n)).map(|n| str_of(n).chars().take(200).collect()).collect();
            Ok(json!({"icons": crate::modelicons::icons_for(&names)}))
        }
        ["api", "workbench", action] => Ok(hub.workbench.post(hub, action, &data)?),
        ["api", "shutdown"] => Err(api(404, "Not found.")),
        ["api", "trust"] => {
            let folder = hub.folder(&d("cwd"))?;
            settings::set_trust(&folder, truthy(&d("trusted"))).map_err(refused)?;
            Ok(json!({"ok": true}))
        }
        ["api", "sessions"] => {
            let cwd = location(&data)?;
            let c = hub.create(cwd.as_deref(), &d("worktree"))?;
            Ok(json!({"id": sid_of(&c.dir)}))
        }
        ["api", "projects"] => Ok(json!({"path": hub.list_project(&d("path"), !truthy(&d("remove")))?})),
        ["api", "settings"] => {
            let key = str_of(&d("key"));
            let value = d("value");
            let allowed = SETTINGS.iter().find(|(k, _)| *k == key).is_some_and(|(k, values)| {
                value.is_null()
                    || if *k == "progress_updates" || *k == "next_question" { value.is_boolean() } else { value.as_str().is_some_and(|v| values.contains(&v)) }
            });
            if !allowed {
                return Err(api(400, format!("{} cannot be set to that here.", if data.contains_key("key") { crate::export::pystr(&d("key")) } else { "None".into() })));
            }
            if value.is_null() {
                let _lock = settings::lock();
                let mut kept = settings::read_settings().map_err(refused)?;
                kept.remove(&key);
                settings::write_settings(&kept).map_err(|e| refused(e.to_string()))?;
            } else {
                settings::save_setting(&key, value).map_err(refused)?;
            }
            let cwd = location(&data)?;
            hub.settings(cwd.as_deref())
        }
        ["api", "login"] => {
            if d("service") == "chatgpt" {
                return Ok(json!({"signin": hub.sign_in()}));
            }
            hub.save_key(&str_of(&d("service")), &str_of(&d("key")), truthy(&d("default")))?;
            let cwd = location(&data)?;
            hub.settings(cwd.as_deref())
        }
        ["api", "provider"] => {
            hub.use_service(&str_of(&d("service")))?;
            let cwd = location(&data)?;
            hub.settings(cwd.as_deref())
        }
        ["api", "logout"] => {
            hub.sign_out(&str_of(&d("service")))?;
            let cwd = location(&data)?;
            hub.settings(cwd.as_deref())
        }
        ["api", "mcp"] => {
            let name = str_of(&d("name"));
            let raw = settings::read_settings().map_err(refused)?.get("mcp_servers").and_then(Value::as_object).cloned().unwrap_or_default();
            if truthy(&d("remove")) {
                let kept: Map<String, Value> = raw.into_iter().filter(|(k, _)| *k != name).collect();
                settings::save_setting("mcp_servers", Value::Object(kept)).map_err(refused)?;
                let cwd = location(&data)?;
                return hub.settings(cwd.as_deref());
            }
            if !regex_lite::Regex::new(r"^[A-Za-z0-9][A-Za-z0-9_.-]*$").expect("pattern").is_match(&name) {
                return Err(api(400, "A server's name is letters, digits, `_`, `.` and `-`."));
            }
            let mut data = data.clone();
            if data.contains_key("command_line") || data.contains_key("pairs_line") {
                let (argv, pairs) = workbench::parse_mcp(&str_of(&d("command_line")), &str_of(&d("pairs_line")))?;
                data.insert("argv".into(), json!(argv));
                data.insert("pairs".into(), Value::Object(pairs.into_iter().map(|(k, v)| (k, json!(v))).collect()));
            }
            let pairs: Map<String, Value> = data.get("pairs").and_then(Value::as_object).into_iter().flatten().filter(|(_, v)| v.is_string()).map(|(k, v)| (k.clone(), v.clone())).collect();
            let url = data.get("url").map(str_of).unwrap_or_default();
            let spec = if url.starts_with("http://") || url.starts_with("https://") {
                let mut spec = json!({"url": url});
                if !pairs.is_empty() {
                    spec["headers"] = Value::Object(pairs);
                }
                spec
            } else if let Some(argv) = data.get("argv").and_then(Value::as_array).filter(|a| !a.is_empty() && a.iter().all(Value::is_string)) {
                let mut spec = json!({"command": argv[0], "args": argv[1..]});
                if !pairs.is_empty() {
                    spec["env"] = Value::Object(pairs);
                }
                spec
            } else {
                return Err(api(400, "Give the command that starts the server, or its http(s) address."));
            };
            let mut all = raw;
            all.insert(name, spec);
            settings::save_setting("mcp_servers", Value::Object(all)).map_err(refused)?;
            let cwd = location(&data)?;
            hub.settings(cwd.as_deref())
        }
        ["api", "sessions", sid, action] => session_post(hub, sid, action, &data),
        _ => Err(api(404, "Not found.")),
    }
}

fn session_post(hub: &Arc<Hub>, sid: &str, action: &str, data: &Map<String, Value>) -> Res<Value> {
    let c = hub.controller(sid)?;
    let d = |k: &str| data.get(k).cloned().unwrap_or(Value::Null);
    let n_of = |v: Value| -> Res<i64> {
        match v {
            Value::Null => Ok(-1),
            Value::Number(n) => n.as_i64().ok_or_else(|| Fail::Unexpected(format!("ValueError: {n}"))),
            Value::String(s) => s.trim().parse().map_err(|_| Fail::Unexpected(format!("ValueError: invalid literal for int() with base 10: {}", crate::pyjson::py_repr(&s)))),
            Value::Bool(b) => Ok(b as i64),
            other => Err(Fail::Unexpected(format!("TypeError: {other}"))),
        }
    };
    match action {
        "file-action" => {
            let path = linked_file(&c, &str_of(&d("path")))?;
            linked_file_action(&path, &str_of(&d("action")))?;
            Ok(json!({"ok": true}))
        }
        "message" => {
            use base64::Engine;
            let mut images: Images = Vec::new();
            for img in d("images").as_array().into_iter().flatten().take(IMAGES_MAX) {
                let raw = img.get("data").map(str_of).unwrap_or_default();
                let bytes = base64::engine::general_purpose::STANDARD.decode(raw.as_bytes()).map_err(|_| api(400, "An image could not be read."))?;
                let name = img.get("name").filter(|n| truthy(n)).map(str_of);
                if bytes.len() > IMAGE_MAX {
                    return Err(api(413, format!("{} is larger than 4 MB.", name.as_deref().unwrap_or("An image"))));
                }
                images.push((name.unwrap_or_else(|| "image".into()), bytes));
            }
            images.extend(hub.pictures(&c, &d("pictures"))?);
            images.truncate(IMAGES_MAX);
            let mode = data.get("mode").cloned().unwrap_or(json!("steer"));
            let mode = mode.as_str().filter(|m| *m == "steer" || *m == "queue").ok_or_else(|| api(400, "Message mode must be steer or queue."))?;
            let text = hub.expand(&c, &str_of(&d("text")));
            Ok(json!({"result": c.send(&text, images, mode)?}))
        }
        "shell" => Ok(c.shell(&str_of(&d("command")), d("share") != false)?),
        "revert-files" => {
            let paths: Vec<String> = match d("paths") {
                Value::Array(p) if !p.is_empty() && p.iter().all(Value::is_string) => p.iter().map(str_of).collect(),
                _ => return Err(api(400, "Choose the files to put back.")),
            };
            Ok(c.revert_files(&paths)?)
        }
        "undo" => {
            hub.workbench.idle_folder(hub, &c.workdir(), false)?;
            let mut done = c.undo()?;
            done["state"] = c.state();
            Ok(done)
        }
        "rewind" => {
            c.idle()?;
            let what = str_of(&d("what"));
            if what == "code" || what == "both" {
                if hub.workbench.idle_folder(hub, &c.workdir(), false).is_err() {
                    return Err(api_code(409, "Another conversation is working in this folder. Uncheck ‘Revert file changes’ to undo the conversation only, or stop that conversation first.", "folder_busy"));
                }
            }
            let n = n_of(d("n"))?;
            let asked: Vec<Value> = history(&c.dir).into_iter().filter(|e| e["type"] == "user" && e.get("n") == Some(&json!(n))).collect();
            let mut done = c.rewind(n, &what)?;
            let pictures = if done["conversation"] == true { asked.first().map(|a| a["pictures"].clone()).unwrap_or(json!([])) } else { json!([]) };
            done["pictures"] = pictures;
            done["state"] = c.state();
            done["history"] = json!(history(&c.dir));
            Ok(done)
        }
        "flag" => {
            let name = str_of(&d("name"));
            if name != "pinned" && name != "archived" {
                return Err(api(400, "A session is pinned or archived."));
            }
            hub.flag(sid, &name, truthy(&d("on")))?;
            Ok(json!({"state": c.state()}))
        }
        "branch" => Ok(json!({"id": sid_of(&c.branch(n_of(d("n"))?)?)})),
        "delete" => {
            hub.remove(sid)?;
            Ok(json!({"ok": true}))
        }
        "interrupt" => {
            c.interrupt();
            Ok(json!({"ok": true}))
        }
        "unqueue" => {
            c.unqueue(&str_of(&d("text")), &str_of(&d("queue_id")))?;
            Ok(json!({"state": c.state()}))
        }
        "suggestion" => Ok(c.suggest(&str_of(&d("turn")), d("cancel") == true)),
        "config" => {
            let key = if data.contains_key("key") { crate::export::pystr(&d("key")) } else { "None".into() };
            c.configure(&key, d("value"))?;
            Ok(json!({"state": c.state()}))
        }
        "title" => {
            let title: String = str_of(&d("title")).split_whitespace().collect::<Vec<_>>().join(" ").chars().take(200).collect();
            session::set_title(&c.dir, &title).map_err(refused)?;
            let shown = c.state()["title"].clone();
            c.emit(json!({"type": "title", "title": shown}));
            Ok(json!({"state": c.state()}))
        }
        _ => Err(api(404, "Not found.")),
    }
}

/// `tokencode web [--port N] [--no-open] [--json]`.
pub fn run(args: &[String]) -> i32 {
    let mut port: u16 = 0;
    let (mut no_open, mut as_json) = (false, false);
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--port" => match it.next().and_then(|p| p.parse().ok()) {
                Some(p) => port = p,
                None => {
                    eprintln!("usage: tokencode web [--port PORT] [--no-open] [--json]\ntokencode web: error: argument --port: expected an integer");
                    return 2;
                }
            },
            "--no-open" => no_open = true,
            "--json" => as_json = true,
            "--background" | "--daemon" => {
                eprintln!("tokencode web: {a} (the desktop app's background server) is not supported; run `tokencode web` in a terminal.");
                return 2;
            }
            other => {
                eprintln!("usage: tokencode web [--port PORT] [--no-open] [--json]\ntokencode web: error: unrecognized arguments: {other}");
                return 2;
            }
        }
    }
    let cwd = std::env::current_dir().unwrap_or_default();
    let server = match Server::bind(&cwd, port) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("Could not listen on 127.0.0.1:{port} ({e}).");
            return 1;
        }
    };
    let url = server.address();
    if as_json {
        println!("{}", json!({"url": url, "version": VERSION}));
    } else {
        println!("tokencode {VERSION} is at {url}\nIt answers this machine only, and only someone with this address. Ctrl-C stops it.");
        if !no_open {
            let opener = if cfg!(target_os = "macos") { "open" } else { "xdg-open" };
            let _ = std::process::Command::new(opener).arg(&url).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null()).spawn();
        }
    }
    let _ = std::io::stdout().flush();
    crate::cancel::install_sigint();
    let hub = server.hub.clone();
    std::thread::spawn(move || server.serve());
    while !crate::cancel::requested() {
        std::thread::sleep(Duration::from_millis(100));
    }
    // Stop what is running so every transcript is left closed.
    let all: Vec<Arc<Controller>> = lock(&hub.controllers).values().cloned().collect();
    for c in &all {
        c.interrupt();
    }
    for c in &all {
        c.join(Duration::from_secs(15));
        c.close();
    }
    hub.workbench.close();
    0
}
