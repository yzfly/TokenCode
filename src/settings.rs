//! The person's settings ($FREEHAND_HOME/config.json): what a new session's config.json is made from, which folders
//! they trust, and the shared read-modify-write lock FreeHand uses for the file.

use crate::config::{truthy, Config};
use crate::home::{self, atomic_write_json, read_json, FileLock};
use crate::providers::ProviderKind;
use serde_json::{json, Map, Value};
use std::path::{Path, PathBuf};
use std::process::Command;

pub const DEFAULT_MODEL: &str = "gpt-6.1-sol";
const USER_SETTINGS: [&str; 19] = [
    "model", "reasoning_effort", "api_base", "auth", "api_key_env", "bash_timeout_s", "request_extra",
    "shell_environment_policy", "retry_budget_s", "request_max_retries", "stream_max_retries",
    "unbounded_connection_retries", "stream_idle_timeout_ms", "compaction", "progress_updates", "next_question",
    "context_window", "max_output_tokens", "model_options",
];
pub const PROVIDER_SETTINGS: [&str; 8] =
    ["model", "api_base", "auth", "api_key_env", "request_extra", "context_window", "max_output_tokens", "model_options"];
/// What a connection profile (`connections` in config.json) records of the flat settings.
pub const CONNECTION_SETTINGS: [&str; 11] = [
    "provider", "gateway", "reasoning_effort", "model", "api_base", "auth", "api_key_env", "request_extra",
    "context_window", "max_output_tokens", "model_options",
];
const CONTEXT_WINDOWS: &[(&str, i64)] = &[
    ("gpt-6.2-astra", 1050000), ("gpt-6.2-sol", 1050000), ("gpt-6.1-terra", 1050000), ("gpt-6.1-sol", 500000),
    ("gpt-6-astra", 272000), ("gpt-6-sol", 272000), ("gpt-6-luna", 272000), ("gpt-5.6-sol", 272000),
    ("gpt-5.6-terra", 272000), ("gpt-5.6-luna", 272000), ("claude-fable-5-2", 1000000), ("claude-fable-5-1", 1000000),
    ("claude-fable-5", 1000000), ("claude-opus-5-5", 1000000), ("claude-opus-5", 1000000), ("claude-opus-4-8", 1000000),
    ("claude-opus-4-7", 1000000), ("claude-opus-4-6", 1000000), ("claude-sonnet-4-6", 1000000),
    ("claude-sonnet-5-5", 1000000), ("claude-sonnet-5", 1000000), ("claude-haiku-5-5", 1000000),
    ("claude-haiku-4-5", 200000), ("claude-sonnet-4-5", 200000), ("claude-opus-4-5", 200000),
    ("gemini-4-neon", 1048576), ("gemini-4-hydrogen", 1048576), ("gemini-4-carbon", 1048576),
    ("gemini-4-argon", 1048576), ("gemini-3.8-flash", 1048576), ("gemini-3.1-pro-preview", 1048576),
    ("gemini-2.5-pro", 1048576), ("gemini-2.5-flash", 1048576), ("deepseek-v4-pro", 1048576),
    ("deepseek-v4.1-flash", 1048576), ("deepseek-v4-flash", 1048576), ("deepseek-chat", 128000),
    ("deepseek-reasoner", 128000), ("kimi-k3.1-pro", 1048576), ("kimi-k3", 1048576), ("kimi-k2.7-code", 262144),
    ("kimi-k2.6", 262144), ("qwen4-max", 1000000), ("qwen3.8-max", 1000000), ("qwen3.8-flash", 1000000),
    ("glm-5.3", 1048576), ("glm-5.3-flash", 1048576), ("glm-5", 200000), ("glm-4.7", 200000), ("MiniMax-M3", 1000000),
    ("MiniMax-M3.1-Flash", 1048576), ("minimax-m3", 1000000), ("minimax-m3.1-flash", 1048576),
    ("mistral-large-4", 1048576), ("mistral-large-4-0", 1048576), ("devstral-2512", 262144), ("gpt-oss-120b", 131072),
    ("grok-4.7", 500000), ("grok-4.6", 500000), ("grok-4.5", 500000), ("grok-4", 256000),
];

pub fn settings_path() -> PathBuf {
    home::home().join("config.json")
}

/// The person's settings; empty when there is no file. A file that is not a JSON object is an error that says
/// where and why, so nothing goes on as if the settings were the defaults (and nothing writes over the file).
pub fn read_settings() -> Result<Map<String, Value>, String> {
    let path = settings_path();
    let text = match std::fs::read(&path) {
        Ok(raw) => String::from_utf8(raw).map_err(|e| format!("{} cannot be read ({e}).", path.display()))?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Map::new()),
        Err(e) => return Err(format!("{} cannot be read ({e}).", path.display())),
    };
    let data: Value = serde_json::from_str(&text).map_err(|e| {
        format!(
            "{} is not valid JSON (line {}, column {}: {e}). Fix it, or move the file away to start from the defaults.",
            path.display(),
            e.line(),
            e.column()
        )
    })?;
    let Value::Object(data) = data else {
        let kind = match data {
            Value::Array(_) => "list",
            Value::String(_) => "str",
            Value::Number(_) => "number",
            Value::Bool(_) => "bool",
            _ => "NoneType",
        };
        return Err(format!(
            "{} must hold a JSON object ({{...}}), not {kind}. Fix it, or move the file away to start from the defaults.",
            path.display()
        ));
    };
    crate::compaction::validate(data.get("compaction").unwrap_or(&Value::Null)).map_err(|e| format!("{}: {e}", path.display()))?;
    Ok(data)
}

/// The settings, or none when the file cannot be used (the command line refuses to start with such a file).
pub fn load_settings() -> Map<String, Value> {
    read_settings().unwrap_or_default()
}

/// The `gateway` setting, when it names an `api_base`.
pub fn gateway(settings: &Map<String, Value>) -> Option<&Map<String, Value>> {
    settings.get("gateway").and_then(Value::as_object).filter(|g| g.get("api_base").is_some_and(truthy))
}

/// Holds config.json's lock for read-modify-write across concurrent processes.
pub fn lock() -> std::io::Result<FileLock> {
    FileLock::acquire(&home::home().join("config.lock"), true)?.ok_or_else(|| std::io::Error::other("config.lock"))
}

pub fn write_settings(data: &Map<String, Value>) -> std::io::Result<()> {
    atomic_write_json(&settings_path(), &Value::Object(data.clone()))
}

pub fn connection_config(settings: &Map<String, Value>) -> Map<String, Value> {
    CONNECTION_SETTINGS.iter().filter_map(|k| Some((k.to_string(), settings.get(*k)?.clone()))).collect()
}

/// Keeps the active connection profile in step with the flat settings, which older writers change directly.
pub fn sync_connection(data: &mut Map<String, Value>) {
    let Some(id) = data.get("active_connection").and_then(Value::as_str).filter(|c| !c.is_empty()).map(str::to_string)
    else {
        return;
    };
    let config = Value::Object(connection_config(data));
    if let Some(profile) = data.get_mut("connections").and_then(|p| p.get_mut(&id)).and_then(Value::as_object_mut) {
        profile.insert("config".into(), config);
    }
}

/// Sets one key under the lock, refusing to replace a file it could not read.
pub fn save_setting(key: &str, value: Value) -> Result<(), String> {
    let _lock = lock().map_err(|e| format!("config.lock cannot be opened ({e})."))?;
    let mut data = read_settings()?;
    data.insert(key.to_string(), value);
    sync_connection(&mut data);
    write_settings(&data).map_err(|e| format!("{} cannot be written ({e}).", settings_path().display()))
}

/// Provider settings for `model` through a gateway: Claude models take the Messages API at the base without /v1 (or
/// at `anthropic_api_base`), Gemini models Chat Completions, the rest the Responses API.
pub fn gateway_route(model: &str, gw: &Map<String, Value>) -> Map<String, Value> {
    let base = gw.get("api_base").and_then(Value::as_str).unwrap_or("").trim_end_matches('/').to_string();
    let mut route = Map::new();
    let null = Value::Null;
    let (provider, api_base) = if model.contains("claude-") {
        let anthropic = gw.get("anthropic_api_base").filter(|v| truthy(v)).cloned();
        let stripped = base.strip_suffix("/v1").unwrap_or(&base).to_string();
        ("anthropic", anthropic.unwrap_or_else(|| json!(stripped)))
    } else if model.contains("gemini-") {
        ("openai-chat", json!(base))
    } else {
        ("openai-responses", json!(base))
    };
    route.insert("provider".into(), json!(provider));
    if provider != "anthropic" {
        route.insert("api_base".into(), api_base.clone());
    }
    route.insert("api_key_env".into(), gw.get("api_key_env").unwrap_or(&null).clone());
    route.insert("auth".into(), json!("api_key"));
    route.insert("accounts".into(), gw.get("accounts").unwrap_or(&null).clone());
    if provider == "anthropic" {
        route.insert("api_base".into(), api_base);
    }
    route
}

pub fn models_cache() -> Map<String, Value> {
    match read_json(&home::home().join("models.json")) {
        Some(Value::Object(m)) => m,
        _ => Map::new(),
    }
}

/// The model's context window: models.json's cached figure, else the built-in table.
pub fn context_window(model: &str) -> Option<i64> {
    let cache = models_cache();
    let cached = cache.get("models").and_then(|m| m.get(model)).and_then(|e| e.get("context_window"));
    if let Some(window) = cached.filter(|w| truthy(w)).and_then(Value::as_i64) {
        return Some(window);
    }
    let bm = crate::pricing::base_model(model);
    let lookup = |name: &str| CONTEXT_WINDOWS.iter().find(|(n, _)| *n == name).map(|(_, w)| *w);
    lookup(model).or_else(|| lookup(&bm)).or_else(|| lookup(&bm.to_lowercase()))
}

/// Only explicitly configured per-model options override connection defaults.
pub fn model_changes(config: &Map<String, Value>, model: &str) -> Map<String, Value> {
    let options = config.get("model_options").filter(|o| truthy(o)).cloned().unwrap_or_else(|| json!({}));
    let defaults = config.get("model_defaults").filter(|d| truthy(d)).cloned().unwrap_or_else(|| json!({}));
    let mut changed = Map::new();
    if options.as_object().map_or(true, Map::is_empty) {
        let window = defaults["context_window"].clone();
        let window = if truthy(&window) { window } else { json!(context_window(model)) };
        changed.insert("context_window".into(), window);
        return changed;
    }
    for k in ["context_window", "max_output_tokens", "request_extra"] {
        changed.insert(k.into(), defaults.get(k).cloned().unwrap_or(Value::Null));
    }
    changed.insert("reasoning_effort".into(), defaults.get("reasoning_effort").cloned().unwrap_or_else(|| json!("high")));
    if let Some(Value::Object(mine)) = options.get(model) {
        for (k, v) in mine {
            if !v.is_null() {
                changed.insert(k.clone(), v.clone());
            }
        }
    }
    if !changed.get("context_window").is_some_and(truthy) {
        changed.insert("context_window".into(), json!(context_window(model)));
    }
    changed
}

fn default_model(kind: ProviderKind) -> Value {
    match kind {
        ProviderKind::Responses => json!(DEFAULT_MODEL),
        ProviderKind::Anthropic => json!("claude-opus-5-5"),
        ProviderKind::Chat => Value::Null,
    }
}

/// The config.json a session started in `cwd` now would get: the settings, the gateway's route, the overrides.
pub fn new_config(cwd: &Path, interactive: bool, overrides: &Map<String, Value>) -> Result<Map<String, Value>, String> {
    let settings = load_settings();
    let mut gw = gateway(&settings).cloned();
    if overrides.get("provider").is_some_and(truthy) {
        gw = None;
    }
    let route = gw.as_ref().map(|gw| {
        let model = [overrides.get("model"), settings.get("model")]
            .into_iter()
            .flatten()
            .find(|v| truthy(v))
            .and_then(Value::as_str)
            .unwrap_or(DEFAULT_MODEL)
            .to_string();
        let mut route = Map::new();
        route.insert("model".into(), json!(model));
        route.extend(gateway_route(&model, gw));
        route
    });
    let name = [route.as_ref().and_then(|r| r.get("provider")), overrides.get("provider"), settings.get("provider")]
        .into_iter()
        .flatten()
        .find(|v| truthy(v))
        .and_then(Value::as_str)
        .unwrap_or("openai-responses")
        .to_string();
    let kind = ProviderKind::parse(Some(&name))?;
    let mut config = Map::new();
    config.insert("provider".into(), json!(name));
    config.insert("model".into(), default_model(kind));
    config.insert("reasoning_effort".into(), json!("high"));
    config.insert("workdir".into(), json!(cwd.display().to_string()));
    config.insert("auth".into(), json!("auto"));
    config.insert("api_key_env".into(), json!(kind.api_key_env()));
    config.insert("retry_budget_s".into(), Value::Null);
    if !kind.api_base().is_empty() {
        config.insert("api_base".into(), json!(kind.api_base()));
    }
    let settings_provider = settings.get("provider").filter(|v| truthy(v)).and_then(Value::as_str).unwrap_or("openai-responses");
    let same = route.is_some() || settings_provider == name;
    for (k, v) in &settings {
        if USER_SETTINGS.contains(&k.as_str()) && (same || !PROVIDER_SETTINGS.contains(&k.as_str())) {
            config.insert(k.clone(), v.clone());
        }
    }
    if let Some(route) = &route {
        config.extend(route.clone());
    }
    if interactive {
        config.insert("max_turns".into(), Value::Null);
        config.insert("reasoning_summary".into(), json!("auto"));
        config.entry("progress_updates").or_insert(json!(true));
    }
    config.insert("gateway".into(), gw.map_or(Value::Null, Value::Object));
    let connection = settings.get("active_connection").filter(|v| truthy(v)).cloned().unwrap_or_else(|| json!("current"));
    config.insert("connection_id".into(), connection);
    let mut model_defaults = Map::new();
    for k in ["reasoning_effort", "context_window", "max_output_tokens", "request_extra"] {
        let v = overrides.get(k).or_else(|| config.get(k)).cloned().unwrap_or(Value::Null);
        model_defaults.insert(k.into(), v);
    }
    config.insert("model_defaults".into(), Value::Object(model_defaults));
    let model = [overrides.get("model"), config.get("model")]
        .into_iter()
        .flatten()
        .find(|v| truthy(v))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let changes = model_changes(&config, &model);
    config.extend(changes);
    config.extend(overrides.clone());
    if !config.contains_key("context_window") {
        let window = config.get("model").and_then(Value::as_str).filter(|m| !m.is_empty()).and_then(context_window);
        config.insert("context_window".into(), json!(window));
    }
    Ok(config)
}

/// Why a session with this config has nothing to sign its requests with, in words for the person. None when it
/// has, and for any service but the two public ones: a gateway or a local server may need no key at all.
pub fn credentials_problem(cfg: &Config) -> Option<String> {
    let kind = ProviderKind::of(cfg).ok()?;
    let mode = cfg.text_or("auth", "auto");
    let env = cfg.text_or("api_key_env", kind.api_key_env());
    if mode == "none" || kind == ProviderKind::Chat {
        return None;
    }
    if cfg.text_or("api_base", kind.api_base()).trim_end_matches('/') != kind.api_base().trim_end_matches('/') {
        return None;
    }
    if kind == ProviderKind::Responses && (mode == "auto" || mode == "chatgpt") && crate::auth::Store::new().has_login() {
        return None;
    }
    if (mode == "auto" || mode == "api_key") && crate::auth::api_key(&env).is_some() {
        return None;
    }
    if kind == ProviderKind::Anthropic {
        return Some(format!(
            "No Anthropic API key. Save one with `tokencode login anthropic`, or set {env}.\n(Claude subscriptions cannot be used; Claude models need an API key.)"
        ));
    }
    if mode == "chatgpt" {
        return Some("Not signed in with ChatGPT. Run `tokencode login`.".into());
    }
    Some(format!(
        "Not signed in. One of these sets tokencode up:\n  tokencode login             sign in with ChatGPT (uses your Plus or Pro plan)\n  tokencode login openai      save an OpenAI API key (or set {env})\n  tokencode login anthropic   save an Anthropic API key and use Claude models"
    ))
}

/// Git run in a folder nobody has looked at yet: a repository's own config can name a command (core.fsmonitor)
/// that `git status` would run, so opening a folder would run code from it.
pub fn git_root(cwd: &Path) -> Option<PathBuf> {
    let out = Command::new("git")
        .args(["-c", "core.fsmonitor=false", "rev-parse", "--show-toplevel"])
        .current_dir(cwd)
        .stderr(std::process::Stdio::null())
        .output()
        .ok()?;
    let root = String::from_utf8_lossy(&out.stdout).trim().to_string();
    (out.status.success() && !root.is_empty()).then(|| PathBuf::from(root))
}

/// What a trust decision is recorded for: the repository a folder is in, or the folder itself.
pub fn project_key(cwd: &Path) -> String {
    let resolved = cwd.canonicalize().unwrap_or_else(|_| cwd.to_path_buf());
    git_root(&resolved).unwrap_or(resolved).display().to_string()
}

/// Whether the person trusts this folder (`projects` in config.json); None until they have said.
pub fn trust(cwd: &Path) -> Option<bool> {
    let settings = load_settings();
    match settings.get("projects").and_then(|p| p.get(project_key(cwd))).and_then(Value::as_str) {
        Some("trusted") => Some(true),
        Some("untrusted") => Some(false),
        _ => None,
    }
}

#[allow(dead_code)] // asked by an interface the first time in a folder
pub fn set_trust(cwd: &Path, trusted: bool) -> Result<(), String> {
    let _lock = lock().map_err(|e| e.to_string())?;
    let mut data = read_settings()?;
    let mut projects = data.get("projects").and_then(Value::as_object).cloned().unwrap_or_default();
    projects.insert(project_key(cwd), json!(if trusted { "trusted" } else { "untrusted" }));
    data.insert("projects".into(), Value::Object(projects));
    write_settings(&data).map_err(|e| e.to_string())
}

#[cfg(test)]
pub mod test_home {
    use std::path::PathBuf;
    use std::sync::{Mutex, MutexGuard};

    static LOCK: Mutex<()> = Mutex::new(());

    /// A scratch FREEHAND_HOME for one test; such tests run one at a time because the variable is process-wide.
    pub struct ScratchHome {
        pub dir: PathBuf,
        _guard: MutexGuard<'static, ()>,
    }

    pub fn scratch_home(name: &str) -> ScratchHome {
        let guard = LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!("tokencode-unit-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("home")).unwrap();
        std::env::set_var("FREEHAND_HOME", dir.join("home"));
        ScratchHome { dir, _guard: guard }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gateway_routes_claude_to_messages_without_v1() {
        let gw = json!({"api_base": "http://127.0.0.1:4000/v1/", "api_key_env": "GW"}).as_object().cloned().unwrap();
        let claude = gateway_route("claude-opus-5-5", &gw);
        assert_eq!(claude["provider"], "anthropic");
        assert_eq!(claude["api_base"], "http://127.0.0.1:4000");
        assert_eq!(gateway_route("gemini-4-neon", &gw)["provider"], "openai-chat");
        assert_eq!(gateway_route("gpt-6-sol", &gw)["api_base"], "http://127.0.0.1:4000/v1");
    }

    #[test]
    fn context_window_falls_back_to_the_base_model() {
        assert_eq!(context_window("gw-gpt-6-astra"), Some(272000));
        assert_eq!(context_window("nonesuch"), None);
    }
}
