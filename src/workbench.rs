//! The person's workbench in the web page: files, Git, terminals, connections and app management, as FreeHand's
//! workbench.py serves them. Nothing here reaches a model's context.

use crate::config::truthy;
use crate::control::{info_map, locked, project_path};
use crate::home::{self, now, read_json};
use crate::providers::ProviderKind;
use crate::server::{Fail, Hub};
use crate::settings;
use crate::terminals::Terminal;
use crate::wberror::{git, git_root, require, run};
use crate::webui;
use serde_json::{json, Map, Value};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};

type Res<T> = Result<T, Fail>;

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

fn wb(message: impl Into<String>, status: u16) -> Fail {
    Fail::Workbench(message.into(), status)
}

fn check(condition: bool, message: &str, status: u16) -> Res<()> {
    require(condition, message, status).map_err(Fail::from)
}

fn str_of(v: &Value) -> String {
    match v {
        Value::Null => String::new(),
        Value::String(s) => s.clone(),
        other => crate::export::pystr(other),
    }
}

/// `raw` inside `root`, symlinks resolved.
fn inside(root: &Path, raw: &Value, exists: bool) -> Res<PathBuf> {
    let raw = match raw {
        Value::Null => ".".to_string(),
        Value::String(s) if s.is_empty() => ".".to_string(),
        Value::String(s) => s.clone(),
        _ => return Err(wb("Invalid path.", 400)),
    };
    check(!raw.chars().any(|c| (c as u32) < 32), "Invalid path.", 400)?;
    let root = std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    let path = resolve(&root.join(&raw));
    check(path.starts_with(&root), "That path is outside this working folder.", 403)?;
    check(!exists || path.exists(), "That path no longer exists.", 404)?;
    Ok(path)
}

/// Path.resolve(strict=False): symlinks followed as far as the path exists, `..` taken out.
fn resolve(path: &Path) -> PathBuf {
    if let Ok(p) = std::fs::canonicalize(path) {
        return p;
    }
    let mut out = PathBuf::new();
    for part in path.components() {
        match part {
            std::path::Component::ParentDir => {
                out.pop();
            }
            std::path::Component::CurDir => {}
            other => {
                out.push(other);
                if let Ok(real) = std::fs::canonicalize(&out) {
                    out = real;
                }
            }
        }
    }
    out
}

fn all_records(trash: bool) -> Vec<Map<String, Value>> {
    let root = home::home().join(if trash { "trash" } else { "sessions" });
    let mut out = Vec::new();
    for e in std::fs::read_dir(&root).into_iter().flatten().flatten() {
        let p = e.path();
        if p.is_dir() && !p.is_symlink() && p.join("session.json").is_file() {
            let mut m = info_map(&p);
            m.insert("id".into(), json!(e.file_name().to_string_lossy()));
            m.insert("trash".into(), json!(trash));
            out.push(m);
        }
    }
    out
}

fn cwd_of(s: &Map<String, Value>) -> PathBuf {
    resolve(Path::new(&s.get("cwd").map(str_of).filter(|c| !c.is_empty()).unwrap_or_else(|| "/".into())))
}

fn inventory(root: &Path) -> (u64, u64, bool) {
    let (mut size, mut count) = (0u64, 0u64);
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for e in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
            let p = e.path();
            if p.is_symlink() {
                continue;
            }
            if p.is_dir() {
                stack.push(p);
            } else if let Ok(m) = p.metadata() {
                size += m.len();
                count += 1;
                if count >= 200_000 {
                    return (size, count, true);
                }
            }
        }
    }
    (size, count, false)
}

fn disk_free(path: &Path) -> u64 {
    use std::os::unix::ffi::OsStrExt;
    let c = std::ffi::CString::new(path.as_os_str().as_bytes()).unwrap_or_default();
    let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statvfs(c.as_ptr(), &mut st) } != 0 {
        return 0;
    }
    st.f_bavail as u64 * st.f_frsize as u64
}

// ---- small parsers -------------------------------------------------------------------------------------------- //
/// Python's shlex.split.
pub fn shlex_split(s: &str) -> Result<Vec<String>, String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut started = false;
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\'' => {
                started = true;
                loop {
                    match chars.next() {
                        Some('\'') => break,
                        Some(x) => cur.push(x),
                        None => return Err("No closing quotation".into()),
                    }
                }
            }
            '"' => {
                started = true;
                loop {
                    match chars.next() {
                        Some('"') => break,
                        Some('\\') => match chars.next() {
                            Some(x @ ('\\' | '"' | '$' | '`' | '\n')) => cur.push(x),
                            Some(x) => {
                                cur.push('\\');
                                cur.push(x);
                            }
                            None => return Err("No closing quotation".into()),
                        },
                        Some(x) => cur.push(x),
                        None => return Err("No closing quotation".into()),
                    }
                }
            }
            '\\' => {
                started = true;
                match chars.next() {
                    Some(x) => cur.push(x),
                    None => return Err("No escaped character".into()),
                }
            }
            c if c.is_whitespace() => {
                if started {
                    out.push(std::mem::take(&mut cur));
                    started = false;
                }
            }
            c => {
                started = true;
                cur.push(c);
            }
        }
    }
    if started {
        out.push(cur);
    }
    Ok(out)
}

pub fn parse_mcp(command: &str, pairs: &str) -> Res<(Vec<String>, Vec<(String, String)>)> {
    let argv = shlex_split(command).map_err(|e| wb(format!("Check the quotes: {e}"), 400))?;
    let entries = shlex_split(pairs).map_err(|e| wb(format!("Check the quotes: {e}"), 400))?;
    check(entries.iter().all(|i| i.split_once('=').is_some_and(|(k, _)| !k.is_empty())), "Use NAME=VALUE for each entry.", 400)?;
    Ok((argv, entries.iter().filter_map(|i| i.split_once('=')).map(|(k, v)| (k.to_string(), v.to_string())).collect()))
}

/// csv.reader's default dialect, each row cut to 100 fields, stopping after 1001 rows.
pub fn csv_rows(text: &str, delimiter: char) -> Vec<Vec<String>> {
    let mut rows = Vec::new();
    let mut row: Vec<String> = Vec::new();
    let mut field = String::new();
    let mut quoted = false;
    let mut in_field = false;
    let mut chars = text.chars().peekable();
    let push_row = |rows: &mut Vec<Vec<String>>, row: &mut Vec<String>| {
        let mut r = std::mem::take(row);
        r.truncate(100);
        rows.push(r);
    };
    while let Some(c) = chars.next() {
        if quoted {
            if c == '"' {
                if chars.peek() == Some(&'"') {
                    chars.next();
                    field.push('"');
                } else {
                    quoted = false;
                }
            } else {
                field.push(c);
            }
            continue;
        }
        match c {
            '"' if !in_field || field.is_empty() => {
                quoted = true;
                in_field = true;
            }
            c if c == delimiter => {
                row.push(std::mem::take(&mut field));
                in_field = false;
            }
            '\n' | '\r' => {
                if c == '\r' && chars.peek() == Some(&'\n') {
                    chars.next();
                }
                if in_field || !row.is_empty() {
                    row.push(std::mem::take(&mut field));
                }
                in_field = false;
                push_row(&mut rows, &mut row);
                if rows.len() > 1000 {
                    return rows;
                }
            }
            c => {
                field.push(c);
                in_field = true;
            }
        }
    }
    if in_field || !row.is_empty() {
        row.push(field);
        push_row(&mut rows, &mut row);
    }
    rows
}

// ---- UI state ------------------------------------------------------------------------------------------------- //
// FreeHand keeps this in workbench.sqlite3; tokencode keeps the same keys and values in a JSON file beside it.
const STATE_KEYS: [&str; 8] = ["folded", "next", "theme", "sidebar", "drawer", "codeWrap", "wide", "noside"];
const STATE_LIMIT: usize = 48_000_000;
static STATE_LOCK: Mutex<()> = Mutex::new(());

fn state_path() -> PathBuf {
    home::home().join("workbench-state.json")
}

fn state_file() -> Map<String, Value> {
    read_json(&state_path()).and_then(|v| v.as_object().cloned()).unwrap_or_default()
}

pub fn state_read() -> Map<String, Value> {
    let _g = lock(&STATE_LOCK);
    state_file().get("ui").and_then(Value::as_object).cloned().unwrap_or_default()
}

fn state_size() -> u64 {
    std::fs::metadata(state_path()).map(|m| m.len()).unwrap_or(0)
}

fn state_patch(changes: &Value, client: &Value, seq: &Value) -> Res<Value> {
    let bad = |m: &str| wb(m, 400);
    let Some(changes) = changes.as_object().filter(|c| c.len() <= 100) else { return Err(bad("Invalid UI state patch.")) };
    let client = match client {
        Value::Null => String::new(),
        Value::String(s) if s.chars().count() <= 80 => s.clone(),
        _ => return Err(bad("Invalid draft revision.")),
    };
    let seq = match seq {
        Value::Null => 0,
        Value::Number(n) if n.is_i64() && n.as_i64().unwrap_or(-1) >= 0 => n.as_i64().unwrap_or(0),
        _ => return Err(bad("Invalid draft revision.")),
    };
    let _g = lock(&STATE_LOCK);
    let mut file = state_file();
    let mut ui = file.get("ui").and_then(Value::as_object).cloned().unwrap_or_default();
    let mut revisions = file.get("revisions").and_then(Value::as_object).cloned().unwrap_or_default();
    let mut newer = |key: &str| -> bool {
        if client.is_empty() {
            return true;
        }
        let id = format!("{key}\u{1f}{client}");
        if revisions.get(&id).and_then(Value::as_i64).is_some_and(|old| old >= seq) {
            return false;
        }
        revisions.insert(id, json!(seq));
        true
    };
    for (key, value) in changes {
        if key.chars().count() > 200 || !(key.starts_with("freehand.") || STATE_KEYS.contains(&key.as_str())) {
            return Err(bad("Unknown UI state key."));
        }
        let mut value = value.clone();
        if let Value::Object(items) = &value {
            let mut merged = ui.get(key).and_then(Value::as_str).and_then(|t| serde_json::from_str::<Value>(t).ok()).and_then(|v| v.as_object().cloned()).unwrap_or_default();
            for (name, item) in items {
                if !newer(&format!("{key}\u{1f}{name}")) {
                    continue;
                }
                if item.is_null() {
                    merged.remove(name);
                } else {
                    merged.insert(name.clone(), item.clone());
                }
            }
            value = json!(crate::pyjson::unicode(&Value::Object(merged)));
        } else if !newer(key) {
            continue;
        }
        match value {
            Value::Null => {
                ui.remove(key);
            }
            Value::String(s) if s.len() <= STATE_LIMIT => {
                ui.insert(key.clone(), json!(s));
            }
            _ => return Err(bad("UI state is too large or invalid.")),
        }
    }
    let size: usize = ui.values().map(|v| v.as_str().map_or(0, str::len)).sum();
    if size > 96_000_000 {
        return Err(bad("Saved drafts exceed 96 MB. Remove some attachments before saving more."));
    }
    file.insert("ui".into(), Value::Object(ui));
    file.insert("revisions".into(), Value::Object(revisions));
    let _ = std::fs::create_dir_all(home::home());
    home::atomic_write(&state_path(), &Value::Object(file).to_string(), Some(0o600)).map_err(|e| Fail::Unexpected(e.to_string()))?;
    Ok(json!({"ok": true}))
}

// ---- connections (connections.py) ------------------------------------------------------------------------------- //
fn default_model(provider: &str) -> Value {
    match provider {
        "anthropic" => json!("claude-opus-5-5"),
        "openai-chat" => Value::Null,
        _ => json!(settings::DEFAULT_MODEL),
    }
}

/// Which credential a connection signs with, and whether it has one.
pub fn credential(config: &Map<String, Value>) -> Value {
    let provider = config.get("provider").filter(|v| truthy(v)).map(str_of).unwrap_or_else(|| "openai-responses".into());
    let kind = ProviderKind::parse(Some(&provider)).unwrap_or(ProviderKind::Responses);
    let mode = config.get("auth").filter(|v| truthy(v)).map(str_of).unwrap_or_else(|| "auto".into());
    let env = config
        .get("gateway")
        .and_then(|g| g.get("api_key_env"))
        .filter(|v| truthy(v))
        .or(config.get("api_key_env").filter(|v| truthy(v)))
        .map(str_of)
        .unwrap_or_else(|| kind.api_key_env().to_string());
    let store = crate::auth::Store::new();
    let saved = store.api_keys().iter().any(|(k, _)| *k == env);
    let source = if mode == "none" {
        "none"
    } else {
        let mut cfg = crate::config::Config::defaults();
        cfg.0.remove("api_key_env");
        cfg.update(config);
        if webui::plan_signs(&cfg) {
            if store.has_login() { "sign-in" } else { "" }
        } else if std::env::var(&env).is_ok_and(|v| !v.is_empty()) {
            "environment"
        } else if saved {
            "saved"
        } else {
            ""
        }
    };
    json!({"source": source, "variable": env, "ready": !source.is_empty(), "saved": saved})
}

fn materialized() -> Res<Map<String, Value>> {
    let s = settings::read_settings().map_err(|e| Fail::Refused(e, String::new()))?;
    crate::connections::materialize(&s).map_err(|e| wb(e, 400))
}

fn connections_overview() -> Res<Value> {
    let data = materialized()?;
    let mut presets = vec![
        json!({"id": "custom", "name": "Custom compatible service", "config": {"provider": "openai-chat", "auth": "api_key"}}),
        json!({"id": "chatgpt", "name": "ChatGPT sign-in", "config": {"provider": "openai-responses", "auth": "chatgpt"}}),
        json!({"id": "ollama", "name": "Ollama (local)", "config": {"provider": "openai-chat", "api_base": "http://localhost:11434/v1", "auth": "none"}}),
        json!({"id": "lmstudio", "name": "LM Studio (local)", "config": {"provider": "openai-chat", "api_base": "http://localhost:1234/v1", "auth": "none"}}),
    ];
    for spec in crate::connections::services() {
        let mut config = json!({"provider": spec.provider, "api_key_env": spec.api_key_env});
        if !spec.api_base.is_empty() {
            config["api_base"] = json!(spec.api_base);
        }
        if !spec.model.is_empty() {
            config["model"] = json!(spec.model);
        }
        config["auth"] = json!("api_key");
        presets.push(json!({"id": spec.name, "name": spec.label, "config": config}));
    }
    let items: Vec<Value> = data["connections"]
        .as_object()
        .into_iter()
        .flatten()
        .map(|(cid, p)| {
            let config = p["config"].as_object().cloned().unwrap_or_default();
            let provider = config.get("provider").filter(|v| truthy(v)).map(str_of).unwrap_or_else(|| "openai-responses".into());
            json!({"id": cid, "name": p["name"], "config": config, "credential": credential(&config), "default_model": default_model(&provider)})
        })
        .collect();
    Ok(json!({"active": data["active_connection"], "items": items, "presets": presets}))
}

fn validate_connection(config: &Value) -> Res<Map<String, Value>> {
    let ok = config.as_object().is_some_and(|c| c.keys().all(|k| settings::CONNECTION_SETTINGS.contains(&k.as_str())));
    check(ok, "Unknown connection setting.", 400)?;
    check(config.to_string().len() <= 100_000, "Connection is too large.", 400)?;
    let config = config.as_object().cloned().unwrap_or_default();
    validate_advanced(&config)?;
    let mut config: Map<String, Value> = config.into_iter().filter(|(_, v)| !v.is_null()).collect();
    config.entry("provider").or_insert(json!("openai-responses"));
    check(config.get("auth") != Some(&json!("none")) || config["provider"] != "anthropic", "Anthropic Messages currently requires an API key; use an API-key connection.", 400)?;
    if config.get("auth") == Some(&json!("chatgpt")) {
        let base = config.get("api_base").filter(|v| truthy(v)).map(str_of).unwrap_or_else(|| "https://api.openai.com/v1".into());
        check(config["provider"] == "openai-responses" && !config.get("gateway").is_some_and(truthy) && base.trim_end_matches('/') == "https://api.openai.com/v1",
              "ChatGPT sign-in requires the official OpenAI Responses endpoint.", 400)?;
    }
    if let Some(base) = config.get("api_base").filter(|v| truthy(v)).cloned() {
        config.insert("api_base".into(), json!(endpoint(&base)?));
    }
    Ok(config)
}

fn connections_mutate(request: &Map<String, Value>) -> Res<Value> {
    let get = |k: &str| request.get(k).cloned().unwrap_or(Value::Null);
    let operation = request.get("operation").cloned().unwrap_or(json!("save"));
    let operation = operation.as_str().filter(|o| matches!(*o, "save" | "activate" | "delete")).ok_or_else(|| wb("Unknown connection operation.", 400))?.to_string();
    for flag in ["default", "remove_key", "confirm"] {
        check(!request.contains_key(flag) || request[flag].is_boolean(), &format!("{flag} must be true or false."), 400)?;
    }
    let cid_ok = match get("id") {
        Value::Null => true,
        Value::String(s) => regex_lite::Regex::new(r"^[A-Za-z0-9_-]{1,80}$").expect("pattern").is_match(&s),
        _ => false,
    };
    check(cid_ok, "Invalid connection ID.", 400)?;
    let mut cid = get("id").as_str().map(str::to_string);
    let mut config = if operation == "save" { Some(validate_connection(&get("config"))?) } else { None };
    let (mut name, mut key) = (String::new(), None);
    if operation == "save" {
        name = get("name").as_str().map(|n| n.trim().to_string()).unwrap_or_default();
        check(get("name").as_str().is_some_and(|n| !n.trim().is_empty() && n.chars().count() <= 80), "Name the connection (1–80 characters).", 400)?;
        key = match get("key") {
            Value::Null => None,
            Value::String(k) if !k.trim().is_empty() && k.chars().count() <= 20000 => Some(k),
            _ => return Err(wb("Invalid API key.", 400)),
        };
        check(!(key.is_some() && get("remove_key") == true), "Choose either replacing or removing the key.", 400)?;
    }
    let _lock = settings::lock();
    let mut data = materialized()?;
    let active = str_of(&data["active_connection"]);
    if let Some(c) = &cid {
        check(data["connections"].get(c).is_some(), "Connection not found.", 404)?;
    }
    match operation.as_str() {
        "save" => {
            let mut config = config.take().unwrap_or_default();
            let provider = str_of(&config["provider"]);
            if cid.as_deref() == Some(active.as_str()) || get("default") == true {
                check(config.get("model").is_some_and(truthy) || !default_model(&provider).is_null(),
                      "Choose a default model before using this connection for new conversations.", 400)?;
            }
            check(cid.is_some() || data["connections"].as_object().map_or(0, Map::len) < 100, "At most 100 connections may be saved.", 400)?;
            let id = cid.clone().unwrap_or_else(|| home::uuid4_hex()[..12].to_string());
            if !config.get("api_key_env").is_some_and(truthy) && !config.get("gateway").is_some_and(truthy) && id != "current" {
                config.insert("api_key_env".into(), json!(format!("FREEHAND_CONNECTION_{}_API_KEY", id.to_uppercase())));
            }
            if key.is_some() || get("remove_key") == true {
                let env = config.get("gateway").and_then(|g| g.get("api_key_env")).filter(|v| truthy(v)).or(config.get("api_key_env").filter(|v| truthy(v))).map(str_of);
                let env = env.unwrap_or_else(|| ProviderKind::parse(Some(&provider)).map(|k| k.api_key_env().to_string()).unwrap_or_default());
                crate::auth::Store::new().set_api_key(&env, key.as_deref().map(str::trim)).map_err(|e| Fail::Refused(e, String::new()))?;
            }
            if id == active {
                for s in settings::CONNECTION_SETTINGS {
                    data.shift_remove(s);
                }
                data.extend(config.clone());
            }
            data["connections"][&id] = json!({"name": name, "config": config});
            if get("default") == true {
                crate::connections::activate(&mut data, &id);
            }
            cid = Some(id);
        }
        "activate" => {
            let Some(c) = cid.clone() else { return Err(wb("Choose a connection.", 400)) };
            let config = data["connections"][&c]["config"].clone();
            let provider = config.get("provider").filter(|v| truthy(v)).map(str_of).unwrap_or_else(|| "openai-responses".into());
            check(config.get("model").is_some_and(truthy) || !default_model(&provider).is_null(),
                  "Choose a default model before using this connection for new conversations.", 400)?;
            crate::connections::activate(&mut data, &c);
        }
        _ => {
            check(cid.as_ref().is_some_and(|c| *c != active), "Choose another default connection before deleting this one.", 409)?;
            check(get("confirm") == true, "Confirm connection removal.", 400)?;
            if let Some(p) = data.get_mut("connections").and_then(Value::as_object_mut) {
                p.shift_remove(cid.as_deref().unwrap_or(""));
            }
        }
    }
    settings::write_settings(&data).map_err(|_| wb("Could not save the connection. A submitted credential change may already be saved; check disk permissions and try again.", 500))?;
    Ok(json!({"id": cid, "ok": true}))
}

// ---- validation of advanced settings ------------------------------------------------------------------------- //
fn endpoint(value: &Value) -> Res<String> {
    let Some(v) = value.as_str() else { return Err(wb("An endpoint must be a URL.", 400)) };
    let (scheme, rest) = v.split_once("://").unwrap_or(("", v));
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    let host = if authority.starts_with('[') { authority.split(']').next().unwrap_or("").trim_start_matches('[') } else { authority.split(':').next().unwrap_or("") };
    let host = host.to_lowercase();
    let shaped = matches!(scheme, "http" | "https") && !host.is_empty() && !authority.contains('@') && !rest.contains('?') && !rest.contains('#');
    let local = scheme == "https" || matches!(host.as_str(), "127.0.0.1" | "localhost" | "::1");
    // FreeHand's checks raise inside a `try` that turns every refusal into this one message.
    check(shaped && local, "Invalid endpoint URL.", 400)?;
    Ok(v.trim_end_matches('/').to_string())
}

const ADVANCED: [&str; 19] = [
    "provider", "model", "api_base", "api_key_env", "auth", "reasoning_effort", "gateway", "request_extra", "bash_timeout_s",
    "retry_budget_s", "shell_environment_policy", "request_max_retries", "stream_max_retries", "unbounded_connection_retries",
    "stream_idle_timeout_ms", "compaction", "context_window", "max_output_tokens", "model_options",
];

fn env_name(v: &Value) -> bool {
    v.as_str().is_some_and(|s| regex_lite::Regex::new(r"^[A-Za-z_][A-Za-z0-9_]*$").expect("pattern").is_match(s))
}

fn int_in(v: &Value, lo: i64, hi: i64) -> bool {
    v.is_i64() && v.as_i64().is_some_and(|n| lo <= n && n <= hi)
}

fn validate_advanced(values: &Map<String, Value>) -> Res<()> {
    for (key, value) in values {
        if value.is_null() {
            continue;
        }
        match key.as_str() {
            "compaction" => {
                crate::compaction::validate(value).map_err(|e| wb(e, 400))?;
            }
            "api_base" => {
                endpoint(value)?;
            }
            "gateway" => {
                let ok = value.as_object().is_some_and(|g| g.keys().all(|k| ["api_base", "api_key_env", "accounts", "anthropic_api_base"].contains(&k.as_str())));
                check(ok, "Gateway uses api_base, api_key_env, accounts and optional anthropic_api_base.", 400)?;
                endpoint(&value["api_base"])?;
                if let Some(a) = value.get("anthropic_api_base") {
                    endpoint(a)?;
                }
                let accounts = value.get("accounts").cloned().unwrap_or(json!({}));
                check(accounts.as_object().is_some_and(|a| a.len() <= 100 && a.values().all(Value::is_string)), "Gateway accounts must map model prefixes to account names.", 400)?;
                check(env_name(value.get("api_key_env").unwrap_or(&json!("OPENAI_API_KEY"))), "Choose the environment variable containing the gateway key.", 400)?;
            }
            "provider" => check(value.as_str().is_some_and(|p| ["openai-responses", "openai-chat", "anthropic"].contains(&p)), "Unknown provider.", 400)?,
            "auth" => check(value.as_str().is_some_and(|p| ["auto", "chatgpt", "api_key", "none"].contains(&p)), "Unknown authentication method.", 400)?,
            "api_key_env" => check(env_name(value), "Choose the environment variable containing the API key.", 400)?,
            "context_window" | "max_output_tokens" => check(int_in(value, 1, 100_000_000), &format!("Invalid {key} token limit."), 400)?,
            "model_options" => {
                let Some(models) = value.as_object().filter(|m| m.len() <= 200) else { return Err(wb("Model options must be an object of model IDs.", 400)) };
                for (model, options) in models {
                    let ok = !model.is_empty() && model.chars().count() <= 1000
                        && options.as_object().is_some_and(|o| o.keys().all(|k| ["context_window", "max_output_tokens", "reasoning_effort", "request_extra"].contains(&k.as_str())));
                    check(ok, "Invalid model options.", 400)?;
                    validate_advanced(options.as_object().unwrap_or(&Map::new()))?;
                }
            }
            "request_extra" | "shell_environment_policy" => check(value.is_object(), &format!("{key} must be a JSON object."), 400)?,
            "bash_timeout_s" | "retry_budget_s" => {
                check(value.is_number() && value.as_f64().is_some_and(|n| (1.0..=86400.0).contains(&n)), &format!("{key} must be 1–86400 seconds."), 400)?
            }
            "request_max_retries" | "stream_max_retries" => check(int_in(value, 0, 100), &format!("{key} must be 0–100 retries."), 400)?,
            "stream_idle_timeout_ms" => check(int_in(value, 1, 86_400_000), &format!("{key} must be 1–86400000 milliseconds."), 400)?,
            "unbounded_connection_retries" => check(value.is_boolean(), &format!("{key} must be true or false."), 400)?,
            _ => check(value.as_str().is_some_and(|s| s.chars().count() <= 1000), &format!("Invalid {key}."), 400)?,
        }
    }
    Ok(())
}

/// The person's own commands for a project (Run in the header), from their config.json, never from the repository.
fn scripts(project: Option<&str>) -> Vec<Value> {
    let saved = settings::load_settings().get("project_scripts").cloned().unwrap_or(Value::Null);
    project
        .and_then(|p| saved.get(p))
        .and_then(Value::as_array)
        .map(|items| items.iter().filter(|i| i.is_object()).cloned().collect())
        .unwrap_or_default()
}

fn save_scripts(project: &str, items: &Value) -> Res<Vec<Value>> {
    let Some(items) = items.as_array().filter(|i| i.len() <= 30) else { return Err(wb("Save up to 30 scripts.", 400)) };
    let mut clean = Vec::new();
    for item in items {
        check(item.is_object(), "Invalid script.", 400)?;
        let name = item.get("name").filter(|v| truthy(v)).map(str_of).unwrap_or_default().trim().to_string();
        let command = item.get("command").filter(|v| truthy(v)).map(str_of).unwrap_or_default().trim().to_string();
        check(!name.is_empty() && !command.is_empty() && name.chars().count() <= 60 && command.chars().count() <= 4000 && !command.contains('\n'),
              "Each script needs a name (up to 60 characters) and one command line.", 400)?;
        clean.push(json!({"name": name, "command": command, "setup": item.get("setup").is_some_and(truthy)}));
    }
    let mut saved = settings::load_settings().get("project_scripts").and_then(Value::as_object).cloned().unwrap_or_default();
    if clean.is_empty() {
        saved.shift_remove(project);
    } else {
        saved.insert(project.to_string(), json!(clean));
    }
    settings::save_setting("project_scripts", Value::Object(saved)).map_err(|e| Fail::Refused(e, String::new()))?;
    Ok(clean)
}

// ---- the workbench ------------------------------------------------------------------------------------------- //
pub struct Workbench {
    started: f64,
    terminals: Mutex<Vec<Arc<Terminal>>>,
    busy: Mutex<()>,
    active: Mutex<f64>,
}

impl Workbench {
    pub fn new() -> Workbench {
        let _ = std::fs::create_dir_all(home::home());
        Workbench { started: now(), terminals: Mutex::new(Vec::new()), busy: Mutex::new(()), active: Mutex::new(now()) }
    }

    pub fn touch(&self) {
        *lock(&self.active) = now();
    }

    pub fn config_problem() -> Option<String> {
        settings::read_settings().err()
    }

    pub fn terminals_running(&self) -> bool {
        lock(&self.terminals).iter().any(|t| t.running())
    }

    pub fn owner_terminals_running(&self, sid: &str) -> bool {
        lock(&self.terminals).iter().any(|t| t.owner == sid && t.running())
    }

    pub fn forget_terminals(&self, sid: &str) {
        lock(&self.terminals).retain(|t| t.owner != sid);
    }

    pub fn close(&self) {
        for t in lock(&self.terminals).iter() {
            t.close();
        }
    }

    fn context(&self, hub: &Hub, data: &Map<String, Value>) -> Res<(Arc<crate::control::Controller>, PathBuf)> {
        let sid = data.get("session").and_then(Value::as_str).filter(|s| !s.is_empty());
        let Some(sid) = sid else { return Err(wb("Open or create a conversation first.", 409)) };
        let c = hub.controller(sid)?;
        let cwd = resolve(&c.workdir());
        check(cwd.is_dir(), "The working folder is missing. Restore it or start a conversation in another folder.", 409)?;
        Ok((c, cwd))
    }

    fn place(&self, hub: &Hub, data: &Map<String, Value>) -> Res<(PathBuf, Option<String>)> {
        if data.get("session").is_some_and(truthy) {
            let (c, cwd) = self.context(hub, data)?;
            return Ok((cwd, project_path(&info_map(&c.dir))));
        }
        let raw = data.get("folder").and_then(Value::as_str).filter(|s| !s.is_empty()).ok_or_else(|| wb("Choose a project first.", 409))?;
        let folder = resolve(&crate::control::expand_user(raw));
        let listed: Vec<PathBuf> = hub.projects(Some(&hub.cwd), usize::MAX, &[], None).iter().map(|p| resolve(Path::new(&str_of(&p["path"])))).collect();
        check(listed.contains(&folder) && folder.is_dir(), "That folder is not a project of the sidebar.", 404)?;
        let text = folder.display().to_string();
        Ok((folder, Some(text)))
    }

    /// Refuses while a conversation works in `cwd` (here or in another process), or, with `terminals`, while a
    /// terminal runs there.
    pub fn idle_folder(&self, hub: &Hub, cwd: &Path, terminals: bool) -> Res<()> {
        let cwd = resolve(cwd);
        if terminals {
            check(!lock(&self.terminals).iter().any(|t| resolve(Path::new(&t.cwd)) == cwd && t.running()),
                  "Close terminals in this working folder before moving or removing it.", 409)?;
        }
        let controllers: Vec<_> = lock(&hub.controllers).values().cloned().collect();
        for c in controllers {
            if resolve(&c.workdir()) == cwd {
                c.idle()?;
            }
        }
        for record in all_records(false) {
            if cwd_of(&record) == cwd {
                check(!locked(Path::new(&str_of(&record["path"]))), "A session is working in this folder.", 409)?;
            }
        }
        Ok(())
    }

    pub fn get(&self, hub: &Hub, action: &str, data: &Map<String, Value>) -> Res<Value> {
        match action {
            "connections" => return connections_overview(),
            "state" => return Ok(Value::Object(state_read())),
            "health" => {
                let problem = Self::config_problem();
                return Ok(json!({"version": crate::server::VERSION, "pid": std::process::id(), "started": self.started, "busy": hub.busy(),
                    "build": "", "home": home::home().display().to_string(), "git": crate::gitflow::which("git"),
                    "disk_free": disk_free(&home::home()), "ui_bytes": state_size(), "terminals": lock(&self.terminals).len(),
                    "config_ok": problem.is_none(), "config_error": problem}));
            }
            "trash" => {
                let items: Vec<Value> = all_records(true).iter().map(|s| json!({"id": s["id"], "title": s.get("title"), "cwd": s.get("cwd"), "updated": s.get("updated")})).collect();
                return Ok(json!({"items": items}));
            }
            "workspaces" => {
                let records: Vec<Map<String, Value>> = all_records(false).into_iter().chain(all_records(true)).collect();
                let mut paths: Vec<PathBuf> = std::fs::read_dir(home::home().join("workspaces")).into_iter().flatten().flatten().map(|e| e.path()).collect();
                paths.sort();
                let mut rows = Vec::new();
                for path in paths {
                    if !path.is_dir() || path.is_symlink() {
                        continue;
                    }
                    let (size, count, cut) = inventory(&path);
                    let real = resolve(&path);
                    let owners: Vec<Value> = records.iter().filter(|s| cwd_of(s) == real).map(|s| json!({"id": s["id"], "title": s.get("title"), "trash": s["trash"]})).collect();
                    rows.push(json!({"id": path.file_name().unwrap_or_default().to_string_lossy(), "path": path.display().to_string(),
                                     "bytes": size, "files": count, "partial": cut, "owners": owners}));
                }
                return Ok(json!({"items": rows, "free": disk_free(&home::home())}));
            }
            "usage" | "tasks" => {
                let seen: Value = state_read().get("freehand.seen").and_then(Value::as_str).and_then(|s| serde_json::from_str(s).ok()).unwrap_or(json!({}));
                let mut rows = Vec::new();
                for s in hub.listed_sessions() {
                    let path = PathBuf::from(str_of(&s["path"]));
                    let mut row = hub.row(&s);
                    let meta = s.get("meta").cloned().unwrap_or(json!({}));
                    let busy = row["busy"] == true || locked(&path);
                    row["busy"] = json!(busy);
                    let ended = read_json(&path.join(".state").join("workbench.json")).unwrap_or(json!({}));
                    let outcome = ended.get("outcome").filter(|v| truthy(v)).cloned();
                    let mut state = outcome.clone().unwrap_or_else(|| meta.get("status").cloned().unwrap_or(json!("")));
                    if !busy && meta.get("status") == Some(&json!("running")) {
                        state = json!("interrupted");
                    }
                    let id = str_of(&s["id"]);
                    let model = read_json(&path.join("config.json")).and_then(|c| c.get("model").cloned()).unwrap_or(json!(""));
                    for (k, v) in [
                        ("updated", s["updated"].clone()), ("cost", meta.get("cost_usd").cloned().unwrap_or(json!(0))),
                        ("cost_known", meta.get("cost_known").cloned().unwrap_or(json!(true))), ("model", model),
                        ("input", meta.get("input_tokens").cloned().unwrap_or(json!(0))), ("output", meta.get("output_tokens").cloned().unwrap_or(json!(0))),
                        ("status", state.clone()), ("seen", seen.get(&id).cloned().unwrap_or(json!(0))),
                        ("summary", json!(if outcome.as_ref() == Some(&state) { str_of(ended.get("summary").unwrap_or(&Value::Null)) } else { String::new() })),
                    ] {
                        row[k] = v;
                    }
                    if busy {
                        let c = lock(&hub.controllers).get(&id).cloned();
                        let since = c.as_ref().map(|c| c.asked_at()).filter(|a| *a != 0.0).map(|a| json!(a))
                            .unwrap_or_else(|| s.get("asked").filter(|a| truthy(a)).cloned().unwrap_or(s["updated"].clone()));
                        let live = if c.as_ref().is_some_and(|c| c.busy()) { read_json(&path.join(".state").join("meta.json")).unwrap_or(meta.clone()) } else { meta.clone() };
                        row["since"] = since;
                        row["doing"] = c.map(|c| c.doing_now()).unwrap_or(Value::Null);
                        row["steps"] = live.get("model_calls").cloned().unwrap_or(json!(0));
                        row["commands"] = live.get("bash_calls").cloned().unwrap_or(json!(0));
                    }
                    rows.push(row);
                }
                return Ok(json!({"items": rows, "note": "Local session estimates, not a provider bill or remaining subscription quota."}));
            }
            "advanced" => {
                let s = settings::read_settings().map_err(|e| Fail::Refused(e, String::new()))?;
                let values: Map<String, Value> = s.into_iter().filter(|(k, _)| ADVANCED.contains(&k.as_str())).collect();
                return Ok(json!({"values": values,
                    "defaults": {"models": {"openai-responses": settings::DEFAULT_MODEL, "anthropic": "claude-opus-5-5", "openai-chat": null}, "reasoning_effort": "high"},
                    "providers": ["openai-responses", "openai-chat", "anthropic"]}));
            }
            "skills" => {
                let root = home::home().join("skills");
                let mut found: Vec<PathBuf> = std::fs::read_dir(&root).into_iter().flatten().flatten().map(|e| e.path().join("SKILL.md")).filter(|p| p.is_file()).collect();
                found.sort();
                let rows: Vec<Value> = found
                    .into_iter()
                    .filter(|p| !p.is_symlink() && !p.parent().is_some_and(Path::is_symlink) && p.metadata().map_or(false, |m| m.len() <= 1_000_000))
                    .map(|p| json!({"name": p.parent().and_then(Path::file_name).unwrap_or_default().to_string_lossy(),
                                    "text": std::fs::read_to_string(&p).unwrap_or_default(), "path": p.display().to_string()}))
                    .collect();
                return Ok(json!({"items": rows}));
            }
            "git-summary" | "scripts" => {
                let (cwd, project) = self.place(hub, data)?;
                if action == "scripts" {
                    return Ok(json!({"items": scripts(project.as_deref()), "project": project}));
                }
                return Ok(crate::gitflow::summary(&cwd, data.get("pr") != Some(&json!("0")))?);
            }
            _ => {}
        }
        let (c, cwd) = self.context(hub, data)?;
        let d = |k: &str| data.get(k).cloned().unwrap_or(Value::Null);
        match action {
            "files" => {
                let base = resolve(if d("root") == "session" { &c.dir } else { &cwd });
                let folder = inside(&base, &d("path"), true)?;
                check(folder.is_dir(), "Select a directory.", 400)?;
                let mut entries: Vec<PathBuf> = std::fs::read_dir(&folder).into_iter().flatten().flatten().map(|e| e.path()).collect();
                entries.sort_by_key(|p| (!p.is_dir(), p.file_name().unwrap_or_default().to_string_lossy().to_lowercase()));
                let mut rows = Vec::new();
                for path in entries {
                    if rows.len() >= 2000 {
                        break;
                    }
                    if path.file_name().is_some_and(|n| n == ".git") || !resolve(&path).starts_with(&base) {
                        continue;
                    }
                    if let Ok(m) = std::fs::metadata(&path) {
                        let modified = m.modified().ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map_or(0.0, |d| d.as_secs_f64());
                        rows.push(json!({"name": path.file_name().unwrap_or_default().to_string_lossy(), "path": path.display().to_string(),
                                         "directory": path.is_dir(), "bytes": m.len(), "modified": modified, "symlink": path.is_symlink()}));
                    }
                }
                let cut = rows.len() == 2000;
                Ok(json!({"root": base.display().to_string(), "folder": folder.display().to_string(), "items": rows, "cut": cut}))
            }
            "git" => git_status(&cwd),
            "git-commit" => {
                let revision = d("commit");
                check(revision.as_str().is_some_and(|r| regex_lite::Regex::new(r"^[a-fA-F0-9]{4,64}$").expect("pattern").is_match(r)), "Invalid commit ID.", 400)?;
                let patch = git(&git_root(&cwd)?, &["show", "--no-ext-diff", "--no-textconv", "--no-color", revision.as_str().unwrap_or(""), "--"], 20)?;
                Ok(json!({"patch": webui::char_slice(&patch, 0, 400_000), "cut": webui::char_len(&patch) > 400_000}))
            }
            "git-diff" => {
                let root = git_root(&cwd)?;
                let target = inside(&root, &d("path"), false)?;
                let path = target.strip_prefix(&root).map(|p| p.display().to_string()).unwrap_or_default();
                let path = if path.is_empty() { ".".to_string() } else { path };
                let patch = if d("untracked") == "1" {
                    let file = inside(&root, &json!(path), true)?;
                    check(file.is_file() && file.metadata().map_or(false, |m| m.len() <= 1_000_000), "This file is too large to show as a diff.", 400)?;
                    match std::fs::read(&file).ok().and_then(|b| String::from_utf8(b).ok()) {
                        Some(text) => text.lines().map(|l| format!("+{l}")).collect::<Vec<_>>().join("\n"),
                        None => "Binary file. Open the file preview instead.".into(),
                    }
                } else {
                    let mut args = vec!["diff", "--no-ext-diff", "--no-textconv", "--no-color"];
                    if d("staged") == "1" {
                        args.push("--cached");
                    }
                    args.extend(["--", path.as_str()]);
                    git(&root, &args, 20)?
                };
                Ok(json!({"patch": webui::char_slice(&patch, 0, 400_000), "cut": webui::char_len(&patch) > 400_000, "path": path}))
            }
            "terminals" => {
                let after: u64 = str_of(&d("after")).parse().unwrap_or(0);
                let id = str_of(&d("id"));
                let sid = c.dir.file_name().unwrap_or_default().to_string_lossy().into_owned();
                let items: Vec<Value> = lock(&self.terminals).iter().filter(|t| t.owner == sid && (id.is_empty() || t.id == id)).map(|t| t.read(after)).collect();
                Ok(json!({"items": items}))
            }
            "csv" => {
                let path = inside(&cwd, &d("path"), true)?;
                check(path.is_file() && path.metadata().map_or(false, |m| m.len() <= 2_000_000), "CSV preview is limited to 2 MB.", 400)?;
                let raw = std::fs::read(&path).unwrap_or_default();
                let text = String::from_utf8(raw.strip_prefix(b"\xef\xbb\xbf").unwrap_or(&raw).to_vec()).map_err(|_| wb("CSV must be UTF-8 encoded.", 400))?;
                let tsv = path.extension().is_some_and(|e| e.eq_ignore_ascii_case("tsv"));
                let rows = csv_rows(&text, if tsv { '\t' } else { ',' });
                let cut = rows.len() > 1000;
                Ok(json!({"rows": rows.into_iter().take(1000).collect::<Vec<_>>(), "cut": cut, "path": path.display().to_string()}))
            }
            _ => Err(wb("Not found.", 404)),
        }
    }

    pub fn post(&self, hub: &Hub, action: &str, data: &Map<String, Value>) -> Res<Value> {
        if matches!(action, "state" | "endpoint-key" | "advanced" | "connection" | "connection-models") {
            return self.post_inner(hub, action, data);
        }
        let _g = lock(&self.busy);
        self.post_inner(hub, action, data)
    }

    fn post_inner(&self, hub: &Hub, action: &str, data: &Map<String, Value>) -> Res<Value> {
        let d = |k: &str| data.get(k).cloned().unwrap_or(Value::Null);
        let entry_name = |v: &Value| v.as_str().filter(|n| regex_lite::Regex::new(r"^[A-Za-z0-9_.-]+$").expect("pattern").is_match(n)).map(str::to_string);
        match action {
            "connection" => return connections_mutate(data),
            "connection-models" => return connection_models(hub, data),
            "state" => return state_patch(&d("changes"), &d("client"), &d("seq")),
            "restore" => {
                let name = entry_name(&d("id")).ok_or_else(|| wb("Invalid trash entry.", 400))?;
                let source = inside(&home::home().join("trash"), &json!(name), true)?;
                check(source.is_dir() && source.join("session.json").is_file(), "Not a session.", 400)?;
                let target = home::sessions_dir().join(&name);
                check(!target.exists(), "A session already has this name; nothing was overwritten.", 409)?;
                std::fs::rename(&source, &target).map_err(|e| Fail::Unexpected(e.to_string()))?;
                return Ok(json!({"id": name}));
            }
            "cleanup" => {
                let root = resolve(&home::home().join("workspaces"));
                let path = inside(&root, &d("id"), true)?;
                check(path.parent() == Some(root.as_path()) && path.is_dir(), "Select a workspace.", 400)?;
                check(d("confirm") == json!(path.file_name().unwrap_or_default().to_string_lossy()), "Type the workspace ID to confirm removal.", 400)?;
                let refs = all_records(false).into_iter().chain(all_records(true)).any(|s| cwd_of(&s) == path);
                check(!refs, "This workspace is still owned by sessions (including Trash). Restore or remove them first.", 409)?;
                self.idle_folder(hub, &path, true)?;
                std::fs::remove_dir_all(&path).map_err(|e| Fail::Unexpected(e.to_string()))?;
                return Ok(json!({"ok": true}));
            }
            "purge" => {
                let name = entry_name(&d("id")).ok_or_else(|| wb("Invalid trash entry.", 400))?;
                check(d("confirm") == json!(name), "Type the session ID to permanently delete it.", 400)?;
                let path = inside(&home::home().join("trash"), &json!(name), true)?;
                check(path.join("session.json").is_file(), "Not a session.", 400)?;
                std::fs::remove_dir_all(&path).map_err(|e| Fail::Unexpected(e.to_string()))?;
                return Ok(json!({"ok": true}));
            }
            "endpoint-key" => {
                let name = d("name");
                check(name.as_str().is_some_and(|n| regex_lite::Regex::new(r"^[A-Z_][A-Z0-9_]{0,100}$").expect("pattern").is_match(n)),
                      "Use an uppercase environment-variable name, such as CUSTOM_API_KEY.", 400)?;
                let key = d("key");
                check(key.is_null() || key.as_str().is_some_and(|k| !k.trim().is_empty() && k.chars().count() <= 20000), "Invalid API key.", 400)?;
                crate::auth::Store::new().set_api_key(name.as_str().unwrap_or(""), key.as_str().map(str::trim)).map_err(|e| Fail::Refused(e, String::new()))?;
                return Ok(json!({"ok": true}));
            }
            "advanced" => {
                let values = d("values");
                check(values.as_object().is_some_and(|v| v.keys().all(|k| ADVANCED.contains(&k.as_str()))), "Unknown advanced setting.", 400)?;
                check(values.to_string().len() <= 100_000, "Settings are too large.", 400)?;
                let values = values.as_object().cloned().unwrap_or_default();
                validate_advanced(&values)?;
                let _lock = settings::lock();
                let mut s = settings::read_settings().map_err(|e| Fail::Refused(e, String::new()))?;
                for (k, v) in values {
                    if v.is_null() {
                        s.shift_remove(&k);
                    } else {
                        s.insert(k, v);
                    }
                }
                settings::sync_connection(&mut s);
                settings::write_settings(&s).map_err(|e| Fail::Unexpected(e.to_string()))?;
                return Ok(json!({"ok": true}));
            }
            "skill" => {
                let name = d("name");
                check(name.as_str().is_some_and(|n| regex_lite::Regex::new(r"^[A-Za-z0-9][A-Za-z0-9_.-]{0,80}$").expect("pattern").is_match(n)),
                      "Use letters, numbers, dots, underscores or dashes for the skill name.", 400)?;
                let root = home::home().join("skills");
                let _ = std::fs::create_dir_all(&root);
                let root = resolve(&root);
                let path = inside(&root, &name, false)?;
                check(path.parent() == Some(root.as_path()) && !path.is_symlink(), "Invalid skill folder.", 400)?;
                let target = path.join("SKILL.md");
                check(!target.is_symlink(), "A linked skill cannot be edited here.", 400)?;
                if truthy(&d("remove")) {
                    check(d("confirm") == true, "Confirm removal.", 400)?;
                    std::fs::remove_file(&target).map_err(|e| Fail::Unexpected(e.to_string()))?;
                } else {
                    let text = d("text");
                    check(text.as_str().is_some_and(|t| !t.is_empty() && t.len() <= 1_000_000), "Skill text is empty or too large.", 400)?;
                    check(!target.exists() || d("replace") == true, "This skill exists. Confirm replacement.", 409)?;
                    std::fs::create_dir_all(&path).map_err(|e| Fail::Unexpected(e.to_string()))?;
                    let temp = path.join(".SKILL.md.tmp");
                    std::fs::write(&temp, text.as_str().unwrap_or("")).map_err(|e| Fail::Unexpected(e.to_string()))?;
                    std::fs::rename(&temp, &target).map_err(|e| Fail::Unexpected(e.to_string()))?;
                }
                return Ok(json!({"ok": true}));
            }
            "repair-config" => {
                check(d("confirm") == true && Self::config_problem().is_some(), "Only an invalid config can be reset here.", 400)?;
                let path = settings::settings_path();
                let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos());
                let backup = path.with_file_name(format!("config.recovery-{nanos}.json"));
                std::fs::rename(&path, &backup).map_err(|e| Fail::Unexpected(e.to_string()))?;
                settings::write_settings(&Map::new()).map_err(|e| Fail::Unexpected(e.to_string()))?;
                return Ok(json!({"backup": backup.display().to_string()}));
            }
            "scripts" => {
                let (_, project) = self.place(hub, data)?;
                let Some(project) = project else { return Err(wb("Project scripts belong to a project; this conversation has none.", 409)) };
                return Ok(json!({"items": save_scripts(&project, &d("items"))?}));
            }
            _ => {}
        }
        let (c, cwd) = self.context(hub, data)?;
        let sid = c.dir.file_name().unwrap_or_default().to_string_lossy().into_owned();
        match action {
            "terminal" => {
                let operation = str_of(&d("action"));
                if operation == "start" {
                    check(lock(&self.terminals).len() < 12, "Close a terminal before opening another (maximum 12).", 409)?;
                    let command = d("command");
                    check(command.is_null() || command.as_str().is_some_and(|c| c.chars().count() <= 4000), "A script is one command line of up to 4000 characters.", 400)?;
                    let term = Terminal::start(&cwd, &sid).map_err(|e| wb(e.to_string(), 400))?;
                    term.set_name(&d("name").as_str().map(|n| n.chars().take(60).collect::<String>()).unwrap_or_default());
                    lock(&self.terminals).push(term.clone());
                    if let Some(cmd) = command.as_str().filter(|c| !c.is_empty()) {
                        term.write(&format!("{}\r", cmd.trim())).map_err(|e| wb(e, 400))?;
                    }
                    return Ok(term.read(0));
                }
                let id = str_of(&d("id"));
                let term = lock(&self.terminals).iter().find(|t| t.id == id && t.owner == sid).cloned().ok_or_else(|| wb("No such terminal in this session.", 404))?;
                match operation.as_str() {
                    "input" => {
                        let text = d("text");
                        check(text.is_string(), "Terminal input must be text.", 400)?;
                        term.write(text.as_str().unwrap_or("")).map_err(|e| wb(e, 400))?;
                    }
                    "resize" => term.resize(d("rows").as_i64().unwrap_or(30), d("cols").as_i64().unwrap_or(100)),
                    "close" => {
                        term.close();
                        lock(&self.terminals).retain(|t| t.id != id);
                    }
                    _ => return Err(wb("Unknown terminal operation.", 400)),
                }
                Ok(json!({"ok": true}))
            }
            "open-folder" => {
                let opener = if cfg!(target_os = "macos") { "/usr/bin/open" } else { "xdg-open" };
                run(&cwd, &[opener, &cwd.display().to_string()], 20)?;
                Ok(json!({"ok": true}))
            }
            "editor" => {
                let editor = d("editor").as_str().filter(|e| !e.is_empty()).unwrap_or("code").to_string();
                check(["code", "cursor", "windsurf", "zed"].contains(&editor.as_str()), "Choose a supported editor.", 400)?;
                let target = inside(&cwd, &d("path"), true)?;
                let line = d("line").as_i64().unwrap_or(1).max(1);
                let args: Vec<String> = if target.is_file() && editor != "zed" {
                    vec![editor, "--goto".into(), format!("{}:{line}", target.display())]
                } else {
                    vec![editor, target.display().to_string()]
                };
                run(&cwd, &args, 20)?;
                Ok(json!({"ok": true}))
            }
            "save-as" | "promote" => {
                self.idle_folder(hub, &cwd, false)?;
                let source = inside(&cwd, &d("path"), true)?;
                let raw = d("destination");
                check(raw.as_str().is_some_and(|r| r.starts_with('/') || r.starts_with('~')), "Choose an absolute destination path.", 400)?;
                let target = resolve(&crate::control::expand_user(raw.as_str().unwrap_or("")));
                check(!target.exists(), "The destination already exists. Choose a new name; nothing was overwritten.", 409)?;
                check(target.parent().is_some_and(Path::is_dir), "The destination's parent folder does not exist.", 400)?;
                check(target != source && !target.starts_with(&source), "Choose a destination outside the source.", 400)?;
                if action == "promote" {
                    check(project_path(&info_map(&c.dir)).is_none(), "Only No project workspaces can be moved here.", 400)?;
                    check(source == cwd, "Move the whole workspace, not a subdirectory.", 400)?;
                }
                if action == "promote" && truthy(&d("move")) {
                    self.idle_folder(hub, &cwd, true)?;
                    check(d("confirm") == true, "Confirm moving the files; the old conversation stays in place.", 400)?;
                    let refs = all_records(false).into_iter().chain(all_records(true)).filter(|s| cwd_of(s) == cwd).count();
                    check(refs == 1, "This workspace is shared with another conversation or Trash entry. Copy it instead, so the other conversation keeps its files.", 409)?;
                    check(!cwd.join(".git").is_file(), "This is a linked worktree. Manage its location in Git instead.", 400)?;
                    std::fs::rename(&cwd, &target).map_err(|e| Fail::Unexpected(e.to_string()))?;
                    let _ = std::fs::create_dir_all(&cwd);
                    hub.list_project(&json!(target.display().to_string()), true)?;
                    return Ok(json!({"path": target.display().to_string(), "needs_trust": true, "original_kept": false}));
                }
                if source.is_dir() {
                    copy_tree(&source, &target).map_err(|e| Fail::Unexpected(e.to_string()))?;
                } else {
                    std::fs::copy(&source, &target).map_err(|e| Fail::Unexpected(e.to_string()))?;
                }
                if action == "promote" {
                    hub.list_project(&json!(target.display().to_string()), true)?;
                    return Ok(json!({"path": target.display().to_string(), "needs_trust": true, "original_kept": true}));
                }
                Ok(json!({"path": target.display().to_string()}))
            }
            "git" => self.git_post(hub, &cwd, data),
            _ => Err(wb("Not found.", 404)),
        }
    }

    fn git_post(&self, hub: &Hub, cwd: &Path, data: &Map<String, Value>) -> Res<Value> {
        let d = |k: &str| data.get(k).cloned().unwrap_or(Value::Null);
        self.idle_folder(hub, cwd, false)?;
        let root = git_root(cwd)?;
        let operation = str_of(&d("action"));
        let raw_paths = data.get("paths").filter(|p| truthy(p)).cloned().unwrap_or(json!([]));
        check(raw_paths.as_array().is_some_and(|p| p.iter().all(Value::is_string)), "Invalid paths.", 400)?;
        let mut paths = Vec::new();
        for p in raw_paths.as_array().into_iter().flatten() {
            let full = inside(&root, p, false)?;
            let rel = full.strip_prefix(&root).map(|r| r.display().to_string()).unwrap_or_default();
            paths.push(if rel.is_empty() { ".".to_string() } else { rel });
        }
        let reference = d("branch").as_str().map(str::to_string).filter(|_| truthy(&d("branch"))).unwrap_or_default();
        let with = |head: &[&str], rest: &[String]| -> Vec<String> { head.iter().map(|s| s.to_string()).chain(rest.iter().cloned()).collect() };
        let out = match operation.as_str() {
            "stage" | "unstage" | "discard" => {
                check(!paths.is_empty(), "Select at least one file.", 400)?;
                match operation.as_str() {
                    "stage" => git(&root, &with(&["add", "--"], &paths), 20)?,
                    "unstage" => {
                        if git(&root, &["rev-parse", "--verify", "HEAD"], 20).is_ok() {
                            git(&root, &with(&["restore", "--staged", "--"], &paths), 20)?
                        } else {
                            git(&root, &with(&["rm", "--cached", "--"], &paths), 20)?
                        }
                    }
                    _ => {
                        check(d("confirm") == true, "Confirm discarding these unstaged changes.", 400)?;
                        git(&root, &with(&["restore", "--worktree", "--"], &paths), 20)?
                    }
                }
            }
            "commit-all" | "commit-push" | "push-auto" | "create-pr" | "merge-back" => {
                check(operation == "commit-all" || d("confirm") == true, "Confirm the push.", 400)?;
                let mut out = String::new();
                if operation == "commit-all" || operation == "commit-push" {
                    out = crate::gitflow::commit_all(&root, &str_of(&d("message")))?;
                }
                if operation == "commit-push" || operation == "push-auto" {
                    out += &crate::gitflow::push(&root)?;
                }
                if operation == "create-pr" {
                    if d("message").as_str().is_some_and(|m| !m.trim().is_empty()) {
                        out = crate::gitflow::commit_all(&root, &str_of(&d("message")))?;
                    }
                    let mut pr = crate::gitflow::create_pr(&root, &str_of(&d("title")), &str_of(&d("body")))?;
                    pr["commit"] = json!(out);
                    return Ok(pr);
                }
                if operation == "merge-back" {
                    return Ok(crate::gitflow::merge_back(&root)?);
                }
                out
            }
            "commit" => {
                let message = d("message");
                check(message.as_str().is_some_and(|m| !m.trim().is_empty()), "Write a commit message.", 400)?;
                let m: String = message.as_str().unwrap_or("").chars().take(10000).collect();
                git(&root, &["commit", "-m", &m], 120)?
            }
            "remote-add" | "remote-remove" => {
                let name = d("name");
                check(name.as_str().is_some_and(|n| regex_lite::Regex::new(r"^[A-Za-z0-9][A-Za-z0-9_.-]*$").expect("pattern").is_match(n)), "Choose a valid remote name.", 400)?;
                check(d("confirm") == true, "Confirm the remote configuration change.", 400)?;
                let name = name.as_str().unwrap_or("");
                if operation == "remote-add" {
                    let url = d("url");
                    let u = url.as_str().unwrap_or("");
                    check(u.starts_with("https://") || regex_lite::Regex::new(r"^[A-Za-z0-9_.-]+@[A-Za-z0-9_.-]+:[A-Za-z0-9_./-]+$").expect("pattern").is_match(u),
                          "Use an HTTPS or user@host:repository Git URL.", 400)?;
                    if u.starts_with("https://") {
                        endpoint(&url)?;
                    }
                    git(&root, &["remote", "add", name, u], 20)?
                } else {
                    git(&root, &["remote", "remove", name], 20)?
                }
            }
            "branch-delete" => {
                git(&root, &["check-ref-format", "--branch", &reference], 20)?;
                check(d("confirm") == true && !reference.starts_with('-'), "Confirm deleting the merged branch.", 400)?;
                git(&root, &["branch", "--delete", "--", &reference], 20)?
            }
            "fetch" | "pull" | "push" => {
                check(d("confirm") == true, "Confirm the remote operation.", 400)?;
                let mut args: Vec<String> = vec![operation.clone()];
                if operation == "pull" {
                    args.push("--ff-only".into());
                }
                if operation == "push" && truthy(&d("upstream")) {
                    let remote = str_of(&d("upstream"));
                    check(git(&root, &["remote"], 20)?.lines().any(|l| l == remote), "Choose a configured remote.", 400)?;
                    let branch = git(&root, &["branch", "--show-current"], 20)?.trim().to_string();
                    check(!branch.is_empty(), "Switch to a branch before setting its upstream.", 400)?;
                    args.extend(["--set-upstream".into(), remote, branch]);
                }
                git(&root, &args, 120)?
            }
            "switch" | "branch" | "merge" | "worktree-add" => {
                git(&root, &["check-ref-format", "--branch", &reference], 20)?;
                check(!reference.starts_with('-'), "Invalid branch.", 400)?;
                if operation == "worktree-add" {
                    let parent = home::home().join("worktrees");
                    let _ = std::fs::create_dir_all(&parent);
                    let clean: String = regex_lite::Regex::new(r"[^A-Za-z0-9_.-]").expect("pattern").replace_all(&reference, "-").chars().take(60).collect();
                    let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos());
                    let target = parent.join(format!("{clean}-{nanos}"));
                    let out = git(&root, &["worktree", "add", "-b", &reference, &target.display().to_string()], 20)?;
                    hub.list_project(&json!(target.display().to_string()), true)?;
                    return Ok(json!({"output": out, "path": target.display().to_string()}));
                }
                let args: Vec<&str> = match operation.as_str() {
                    "switch" => vec!["switch", &reference],
                    "branch" => vec!["switch", "-c", &reference],
                    _ => vec!["merge", "--no-edit", &reference],
                };
                git(&root, &args, 120)?
            }
            "worktree-remove" => {
                let raw = d("path");
                check(raw.is_string(), "Select a worktree.", 400)?;
                let target = resolve(Path::new(raw.as_str().unwrap_or("")));
                let status = git_status(&root)?;
                let known = status["worktrees"].as_array().into_iter().flatten().any(|w| resolve(Path::new(&str_of(&w["worktree"]))) == target);
                check(known, "Unknown worktree.", 400)?;
                check(target != root, "Cannot remove the current worktree.", 400)?;
                check(d("confirm") == true, "Confirm removing the clean worktree.", 400)?;
                self.idle_folder(hub, &target, true)?;
                check(!all_records(false).iter().any(|s| cwd_of(s) == target), "Move active conversations to Trash before removing their worktree.", 409)?;
                git(&root, &["worktree", "remove", "--", &target.display().to_string()], 20)?
            }
            "stash" => git(&root, &["stash", "push", "-u"], 20)?,
            "stash-pop" => git(&root, &["stash", "pop"], 20)?,
            _ => return Err(wb("Unknown Git operation.", 400)),
        };
        Ok(json!({"output": out}))
    }
}

fn git_status(cwd: &Path) -> Res<Value> {
    let root = git_root(cwd)?;
    let raw = git(&root, &["status", "--porcelain=v1", "-z", "--untracked-files=normal"], 20)?;
    let mut fields: std::collections::VecDeque<&str> = raw.split('\0').collect();
    let mut rows = Vec::new();
    while let Some(row) = fields.pop_front() {
        if row.is_empty() {
            continue;
        }
        let chars: Vec<char> = row.chars().collect();
        let (i, w) = (chars.first().copied().unwrap_or(' '), chars.get(1).copied().unwrap_or(' '));
        let old = if "RC".contains(i) || "RC".contains(w) { fields.pop_front().map(str::to_string) } else { None };
        rows.push(json!({"index": i.to_string(), "worktree": w.to_string(), "path": chars.iter().skip(3).collect::<String>(), "from": old}));
    }
    let branch = git(&root, &["branch", "--show-current"], 20)?.trim().to_string();
    let branches: Vec<String> = git(&root, &["for-each-ref", "--format=%(refname:short)", "refs/heads"], 20)?.lines().map(str::to_string).collect();
    let mut worktrees = Vec::new();
    for block in git(&root, &["worktree", "list", "--porcelain"], 20)?.trim().split("\n\n") {
        let entry: Map<String, Value> = block.lines().map(|l| {
            let (k, v) = l.split_once(' ').unwrap_or((l, ""));
            (k.to_string(), json!(v))
        }).collect();
        if entry.get("worktree").is_some_and(truthy) {
            worktrees.push(Value::Object(entry));
        }
    }
    let log = if branches.is_empty() { String::new() } else { git(&root, &["log", "-30", "--format=%h%x09%an%x09%ar%x09%s"], 20)? };
    let (mut upstream, mut ahead, mut behind) = (String::new(), 0i64, 0i64);
    if let Ok(u) = git(&root, &["rev-parse", "--abbrev-ref", "@{upstream}"], 20) {
        if let Ok(counts) = git(&root, &["rev-list", "--left-right", "--count", "HEAD...@{upstream}"], 20) {
            let n: Vec<i64> = counts.split_whitespace().filter_map(|x| x.parse().ok()).collect();
            if n.len() == 2 {
                upstream = u.trim().to_string();
                ahead = n[0];
                behind = n[1];
            }
        } else {
            upstream = u.trim().to_string();
        }
    }
    Ok(json!({"root": root.display().to_string(), "branch": branch, "branches": branches, "files": rows, "log": log,
              "upstream": upstream, "ahead": ahead, "behind": behind, "worktrees": worktrees,
              "remotes": git(&root, &["remote"], 20)?.lines().collect::<Vec<_>>(), "stashes": git(&root, &["stash", "list"], 20)?.lines().collect::<Vec<_>>()}))
}

fn copy_tree(from: &Path, to: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(to)?;
    for entry in std::fs::read_dir(from)? {
        let entry = entry?;
        if entry.file_name() == ".git" {
            continue;
        }
        let target = to.join(entry.file_name());
        let kind = entry.file_type()?;
        if kind.is_symlink() {
            std::os::unix::fs::symlink(std::fs::read_link(entry.path())?, target)?;
        } else if kind.is_dir() {
            copy_tree(&entry.path(), &target)?;
        } else {
            std::fs::copy(entry.path(), target)?;
        }
    }
    Ok(())
}

/// The models of a saved connection, without the active connection's gateway or overrides leaking in.
fn connection_models(hub: &Hub, request: &Map<String, Value>) -> Res<Value> {
    let data = materialized()?;
    let cid = request.get("id").and_then(Value::as_str).filter(|c| data["connections"].get(*c).is_some()).ok_or_else(|| wb("Connection not found.", 404))?;
    let config = data["connections"][cid]["config"].as_object().cloned().unwrap_or_default();
    let provider = config.get("provider").filter(|v| truthy(v)).map(str_of).unwrap_or_else(|| "openai-responses".into());
    let mut overrides = Map::new();
    overrides.insert("provider".into(), json!(provider));
    let mut cfg = settings::new_config(&hub.cwd, true, &overrides).map_err(|e| Fail::Refused(e, String::new()))?;
    for key in settings::CONNECTION_SETTINGS.iter().chain(["accounts", "model_defaults", "connection_id"].iter()) {
        cfg.shift_remove(*key);
    }
    let kind = ProviderKind::parse(Some(&provider)).unwrap_or(ProviderKind::Responses);
    cfg.insert("provider".into(), json!(kind.name()));
    cfg.insert("api_base".into(), json!(kind.api_base()));
    cfg.insert("api_key_env".into(), json!(kind.api_key_env()));
    cfg.insert("auth".into(), json!("auto"));
    cfg.insert("gateway".into(), Value::Null);
    cfg.extend(config.clone());
    if let Some(gw) = config.get("gateway").and_then(Value::as_object).filter(|g| !g.is_empty()) {
        let model = config.get("model").filter(|v| truthy(v)).map(str_of).unwrap_or_else(|| settings::DEFAULT_MODEL.into());
        cfg.extend(settings::gateway_route(&model, gw));
    }
    let cfg = crate::config::Config(cfg);
    match crate::server::fetch_models(&cfg) {
        Ok(models) => Ok(json!({"models": models, "current": cfg.get("model")})),
        Err(_) => Err(wb("Could not load models. Check the endpoint, credentials and network. This service may not support model discovery; a model ID can still be entered manually.", 502)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shlex_splits_as_python_does() {
        assert_eq!(shlex_split(r#"server --x 'a b' "c \"d\"" e\ f"#).unwrap(), ["server", "--x", "a b", "c \"d\"", "e f"]);
        assert_eq!(shlex_split("a 'b").unwrap_err(), "No closing quotation");
        assert!(shlex_split("  ").unwrap().is_empty());
    }

    #[test]
    fn csv_reads_quotes_and_line_breaks_inside_fields() {
        let rows = csv_rows("a,\"b,c\",\"say \"\"hi\"\"\"\r\n1,\"two\nlines\",3\n\nlast", ',');
        assert_eq!(rows, vec![vec!["a", "b,c", "say \"hi\""], vec!["1", "two\nlines", "3"], vec![], vec!["last"]]);
        assert_eq!(csv_rows("x\ty", '\t'), vec![vec!["x", "y"]]);
    }

    #[test]
    fn endpoints_are_https_or_loopback() {
        assert_eq!(endpoint(&json!("https://example.com/v1/")).unwrap(), "https://example.com/v1");
        assert!(endpoint(&json!("http://localhost:11434/v1")).is_ok());
        for bad in ["http://example.com", "https://u:p@example.com", "https://example.com/?k=1", "ftp://x"] {
            assert!(matches!(endpoint(&json!(bad)), Err(Fail::Workbench(m, 400)) if m == "Invalid endpoint URL."), "{bad}");
        }
    }
}
