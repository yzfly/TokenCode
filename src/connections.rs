//! Connection profiles (`connections` in config.json) and the services `tokencode login` knows, as FreeHand's
//! connections.py keeps them: switching the default provider keeps the earlier connection as a profile.
use crate::config::truthy;
use crate::home;
use crate::providers::ProviderKind;
use crate::settings::{self, connection_config, CONNECTION_SETTINGS, PROVIDER_SETTINGS};
use serde_json::{json, Map, Value};

#[path = "services_table.rs"]
mod services_table;

pub struct Service {
    pub name: &'static str,
    pub label: &'static str,
    pub provider: &'static str,
    pub api_key_env: &'static str,
    pub api_base: &'static str,
    pub model: &'static str,
}

pub fn services() -> impl Iterator<Item = Service> {
    services_table::SERVICES.iter().map(|&(name, label, provider, api_key_env, api_base, model)| Service { name, label, provider, api_key_env, api_base, model })
}

pub fn service(name: &str) -> Option<Service> {
    services().find(|s| s.name == name)
}

#[derive(PartialEq)]
struct Identity {
    name: String,
    base: String,
    env: String,
    mode: String,
    gateway: Value,
}

fn text_or(config: &Map<String, Value>, key: &str, default: &str) -> String {
    config.get(key).filter(|v| truthy(v)).and_then(Value::as_str).unwrap_or(default).to_string()
}

fn identity(config: &Map<String, Value>) -> Result<Identity, String> {
    let name = text_or(config, "provider", ProviderKind::Responses.name());
    let kind = ProviderKind::parse(Some(&name))?;
    let base = text_or(config, "api_base", kind.api_base()).trim_end_matches('/').to_string();
    let mut mode = text_or(config, "auth", "auto");
    if mode == "auto" && (kind != ProviderKind::Responses || base != kind.api_base().trim_end_matches('/')) {
        mode = "api_key".to_string();
    }
    Ok(Identity { env: text_or(config, "api_key_env", kind.api_key_env()), name, base, mode, gateway: config.get("gateway").cloned().unwrap_or(Value::Null) })
}

/// Whether two configs sign their requests the same way (connections.identity).
pub fn same_identity(a: &Map<String, Value>, b: &Map<String, Value>) -> bool {
    matches!((identity(a), identity(b)), (Ok(x), Ok(y)) if x == y)
}

pub fn label(config: &Map<String, Value>) -> Result<String, String> {
    if config.get("gateway").is_some_and(truthy) {
        return Ok("Gateway".to_string());
    }
    let mine = identity(config)?;
    for spec in services() {
        let theirs = identity(&Map::from_iter([
            ("provider".to_string(), json!(spec.provider)),
            ("api_key_env".to_string(), json!(spec.api_key_env)),
            ("api_base".to_string(), json!(spec.api_base)),
        ]))?;
        if (&mine.name, &mine.base, &mine.env) == (&theirs.name, &theirs.base, &theirs.env) {
            return Ok(spec.label.to_string());
        }
    }
    Ok("Current connection".to_string())
}

pub fn materialize(settings: &Map<String, Value>) -> Result<Map<String, Value>, String> {
    let mut data = settings.clone();
    let profiles = data.entry("connections").or_insert_with(|| json!({}));
    let shaped = profiles.as_object().is_some_and(|p| {
        p.len() <= 100 && p.values().all(|v| v.get("name").is_some_and(Value::is_string) && v.get("config").is_some_and(Value::is_object))
    });
    if !shaped {
        return Err("Invalid connection profiles.".to_string());
    }
    let known = |data: &Map<String, Value>, cid: &str| data["connections"].get(cid).is_some();
    let active = data.get("active_connection").and_then(Value::as_str).filter(|c| !c.is_empty()).map(str::to_string);
    if !active.as_ref().is_some_and(|c| known(&data, c)) {
        if data["connections"].as_object().map_or(0, Map::len) >= 100 {
            return Err("Choose an active connection in config.json before adding another.".to_string());
        }
        let cid = if known(&data, "current") { home::uuid4_hex()[..12].to_string() } else { "current".to_string() };
        let config = connection_config(&data);
        let profile = json!({"name": label(&config)?, "config": config});
        data["connections"][&cid] = profile;
        data.insert("active_connection".into(), json!(cid));
    }
    settings::sync_connection(&mut data);
    Ok(data)
}

pub fn activate(data: &mut Map<String, Value>, cid: &str) {
    settings::sync_connection(data);
    for key in CONNECTION_SETTINGS {
        data.shift_remove(key);
    }
    if let Some(config) = data["connections"][cid]["config"].as_object().cloned() {
        data.extend(config);
    }
    data.entry("provider").or_insert_with(|| json!(ProviderKind::Responses.name()));
    data.insert("active_connection".into(), json!(cid));
}

/// Switches new sessions to provider `name` (with preset keys such as `api_base`, `api_key_env`, `model`). Earlier
/// connections are kept as profiles. Returns the settings that no longer apply, for the notice.
fn switch_provider(settings: &Map<String, Value>, name: &str, extra: &Map<String, Value>) -> Result<(Map<String, Value>, Vec<String>), String> {
    let mut data = materialize(settings)?;
    let mut config = Map::new();
    config.insert("provider".into(), json!(name));
    config.extend(extra.iter().filter(|(_, v)| !v.is_null()).map(|(k, v)| (k.clone(), v.clone())));
    let changed = identity(&config)? != identity(&connection_config(&data))?;
    let dropped: Vec<String> =
        if changed { PROVIDER_SETTINGS.iter().filter(|k| data.contains_key(**k) && !extra.contains_key(**k)).map(|k| k.to_string()).collect() } else { vec![] };
    let mut found = None;
    for (cid, profile) in data["connections"].as_object().into_iter().flatten() {
        if identity(profile["config"].as_object().ok_or("Invalid connection profiles.")?)? == identity(&config)? {
            found = Some(cid.clone());
            break;
        }
    }
    let cid = match found {
        Some(cid) => cid,
        None => {
            let cid = home::uuid4_hex()[..12].to_string();
            let profile = json!({"name": label(&config)?, "config": config});
            data["connections"][&cid] = profile;
            cid
        }
    };
    activate(&mut data, &cid);
    Ok((data, dropped))
}

pub fn set_default_provider(name: &str, extra: &Map<String, Value>) -> Result<Vec<String>, String> {
    let _lock = settings::lock().map_err(|e| format!("cannot lock {}: {e}", home::home().display()))?;
    let (updated, dropped) = switch_provider(&settings::read_settings()?, name, extra)?;
    settings::write_settings(&updated).map_err(|e| format!("cannot write {}: {e}", settings::settings_path().display()))?;
    Ok(dropped)
}
