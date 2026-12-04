//! The account commands: `login`, `logout`, `status`, `models`, plus the dispatch for every account and session
//! subcommand (`sessions`, `trace`, `stats` live in their own modules).
use crate::auth::{self, LoginOptions, Store};
use crate::cliargs::{self, Parsed};
use crate::config::Config;
use crate::providers::{self, ProviderKind};
use crate::{connections, models, settings};
use crate::config::truthy;
use crate::{config, home, pyjson};
use serde_json::{json, Map, Value};
use std::io::{BufRead, IsTerminal, Write};
use std::path::Path;
use std::time::Duration;

fn plan_line() -> String {
    format!("Using ChatGPT plan · Manage usage: {}", auth::USAGE_URL)
}

/// A key typed without echo, or the first line of a pipe; never an argument, which the shell would record.
fn read_secret(prompt: &str) -> Option<String> {
    let stdin = std::io::stdin();
    if !stdin.is_terminal() {
        let mut line = String::new();
        let _ = stdin.lock().read_line(&mut line);
        return Some(line.trim().to_string());
    }
    eprint!("{prompt}");
    let _ = std::io::stderr().flush();
    let mut term: libc::termios = unsafe { std::mem::zeroed() };
    let hidden = unsafe { libc::tcgetattr(0, &mut term) } == 0;
    if hidden {
        let mut quiet = term;
        quiet.c_lflag &= !libc::ECHO;
        unsafe { libc::tcsetattr(0, libc::TCSAFLUSH, &quiet) };
    }
    let mut line = String::new();
    let read = stdin.lock().read_line(&mut line);
    if hidden {
        unsafe { libc::tcsetattr(0, libc::TCSAFLUSH, &term) };
    }
    eprintln!();
    read.ok().filter(|n| *n > 0).map(|_| line.trim().to_string())
}

/// What `login`/`logout` act on when it is an API key: (label, provider or none, variable name).
fn key_target(service: &str, key_env: Option<&str>) -> Option<(String, Option<&'static str>, String)> {
    if let Some(name) = key_env {
        return Some((name.to_string(), None, name.to_string()));
    }
    connections::service(service).map(|s| (s.label.to_string(), Some(s.provider), s.api_key_env.to_string()))
}

/// Saves `key` under `name` in auth.json (nowhere else) and, when it is the only credential there is or `default` is
/// set, makes its provider (and service preset) the one new sessions use. Returns what to tell the person, and whether
/// another provider/service is still the default.
fn save_key(label: &str, provider: Option<&str>, name: &str, key: &str, default: bool, service: &str) -> Result<(Vec<String>, bool), String> {
    let store = Store::new();
    let others = store.has_login() || connections::services().any(|s| crate::auth::api_key(s.api_key_env).is_some());
    store.set_api_key(name, Some(key))?;
    let mut said = vec![format!("Saved in {} (only your account can read it). It is used when {name} is not set in the environment.", store.path.display())];
    let Some(provider) = provider else {
        said.push(format!("Name it in the settings that use it: \"api_key_env\": \"{name}\"."));
        return Ok((said, false));
    };
    let preset = connections::service(service);
    let mut extra = Map::new();
    if let (Some(p), true) = (&preset, provider == ProviderKind::Chat.name()) {
        for (k, v) in [("api_base", p.api_base), ("api_key_env", p.api_key_env), ("model", p.model)] {
            if !v.is_empty() {
                extra.insert(k.to_string(), json!(v));
            }
        }
    }
    let current = settings::read_settings()?;
    let current_provider = current.get("provider").filter(|v| truthy(v)).and_then(Value::as_str).unwrap_or(ProviderKind::Responses.name()).to_string();
    let same_service = current_provider == provider && extra.iter().filter(|(k, _)| *k != "model").all(|(k, v)| current.get(k) == Some(v));
    if default || (!same_service && !others) {
        let dropped = connections::set_default_provider(provider, &extra)?;
        let removed = if dropped.is_empty() { String::new() } else { format!(" (removed the previous provider's {} from {})", dropped.join(", "), settings::settings_path().display()) };
        said.push(format!("New sessions use {label}{}.", if removed.is_empty() { String::new() } else { removed }));
        return Ok((said, false));
    }
    Ok((said, !same_service))
}

fn login_key(parsed: &Parsed, service: &str, label: &str, provider: Option<&str>, name: &str) -> i32 {
    let Some(key) = read_secret(&format!("{label} API key (not shown): ")) else {
        println!();
        return 1;
    };
    if key.is_empty() {
        eprintln!("No key given; nothing was saved.");
        return 1;
    }
    let (said, other_default) = match save_key(label, provider, name, &key, parsed.flag("--default"), service) {
        Ok(r) => r,
        Err(e) => {
            eprintln!("{e}");
            return 1;
        }
    };
    println!("{}", said.join("\n"));
    if other_default {
        let provider = provider.unwrap_or_default();
        let base = connections::service(service).map(|s| s.api_base).unwrap_or("");
        let flags = if base.is_empty() { format!("--provider {provider}") } else { format!("--provider {provider} --api-base {base} --api-key-env {name}") };
        println!("Use it with `tokencode {flags}`, or make it the default: `tokencode login {service} --default`.");
    }
    0
}

/// On a machine reached over SSH, or in a container, the browser that signs in is on another computer, and the sign-in
/// ends at 127.0.0.1 on this one, which that browser cannot reach.
fn remote_sign_in(port: u16) -> Option<String> {
    if std::env::var_os("SSH_CONNECTION").is_some_and(|v| !v.is_empty()) || std::env::var_os("SSH_TTY").is_some_and(|v| !v.is_empty()) {
        return Some(format!(
            "This is a remote machine: the sign-in ends at 127.0.0.1:{port} here. Forward that port from your own computer first (ssh -L {port}:127.0.0.1:{port} <this host>), then open the link there."
        ));
    }
    if Path::new("/.dockerenv").exists() || Path::new("/run/.containerenv").exists() {
        return Some(format!(
            "This is a container: the sign-in ends at 127.0.0.1:{port} inside it, which your browser cannot reach. Sign in on your own machine instead, or publish the port."
        ));
    }
    None
}

fn open_in_browser(url: &str) {
    let opener = if cfg!(target_os = "macos") { "open" } else { "xdg-open" };
    let _ = std::process::Command::new(opener).arg(url).stdin(std::process::Stdio::null()).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null()).spawn();
}

fn service_choices() -> Vec<&'static str> {
    std::iter::once("chatgpt").chain(connections::services().map(|s| s.name)).collect()
}

pub fn run_login(args: &[String]) -> i32 {
    let parsed = match cliargs::parse("login", args, &["--key-env", "--port"], &["--default", "--new-account", "--no-browser"]) {
        Ok(p) => p,
        Err(code) => return code,
    };
    let service = parsed.positional.first().map_or("chatgpt", String::as_str);
    if let Err(code) = cliargs::choice("login", "service", service, &service_choices()) {
        return code;
    }
    let port = match parsed.value("--port").map(|p| p.parse::<u16>().map_err(|_| p)) {
        Some(Err(p)) => return cliargs::usage_error("login", &format!("argument --port: invalid int value: '{p}'")),
        Some(Ok(p)) => p,
        None => auth::DEFAULT_PORT,
    };
    if let Some((label, provider, name)) = key_target(service, parsed.value("--key-env")) {
        return login_key(&parsed, service, &label, provider, &name);
    }
    let store = Store::new();
    let hint = remote_sign_in(port);
    if let Some(hint) = &hint {
        eprintln!("{hint}");
    }
    let skip_browser = parsed.flag("--no-browser") || hint.is_some();
    let notify = |text: &str| println!("{text}");
    let open: &dyn Fn(&str) = if skip_browser { &|_| {} } else { &open_in_browser };
    let options = LoginOptions { new_account: parsed.flag("--new-account"), port, open_browser: open, notify: &notify, timeout: Duration::from_secs(600) };
    let (acct, first) = match auth::login(&store, &options) {
        Ok(r) => r,
        Err(e) => {
            eprintln!("Sign-in failed: {e}");
            return 1;
        }
    };
    let who = ["email", "subject"].iter().find_map(|k| acct.get(*k).and_then(Value::as_str).filter(|s| !s.is_empty())).unwrap_or("");
    println!("Signed in with ChatGPT as {who}.");
    if !acct.get("plan_usage").is_some_and(truthy) {
        println!(
            "Plan usage was not granted, so tokencode cannot use your ChatGPT plan with this sign-in. Run `tokencode login` again and allow it, or use your own API key (`tokencode login openai`)."
        );
        return 1;
    }
    if first {
        println!(
            "\nYou're using your ChatGPT plan\nmini's requests count toward your ChatGPT plan usage. You can cap its weekly share or check your usage at {}\n",
            auth::USAGE_URL
        );
    }
    println!("{}", plan_line());
    if parsed.flag("--default") {
        if let Err(e) = connections::set_default_provider(ProviderKind::Responses.name(), &Map::new()) {
            eprintln!("{e}");
            return 1;
        }
    }
    0
}

pub fn run_logout(args: &[String]) -> i32 {
    let parsed = match cliargs::parse("logout", args, &["--key-env"], &[]) {
        Ok(p) => p,
        Err(code) => return code,
    };
    let service = parsed.positional.first().map_or("chatgpt", String::as_str);
    if let Err(code) = cliargs::choice("logout", "service", service, &service_choices()) {
        return code;
    }
    let store = Store::new();
    if let Some((label, _, name)) = key_target(service, parsed.value("--key-env")) {
        match store.set_api_key(&name, None) {
            Ok(true) => println!("Removed the saved {label} API key."),
            Ok(false) => println!("No {label} API key is saved."),
            Err(e) => {
                eprintln!("{e}");
                return 1;
            }
        }
        return 0;
    }
    if !store.active().is_some_and(|a| a.get("refresh_token").is_some_and(truthy)) {
        println!("Not signed in.");
        return 0;
    }
    match auth::logout(&store) {
        Ok(true) => println!("Signed out; the refresh token was revoked."),
        Ok(false) => println!(
            "Signed out locally, but revocation could not be confirmed. To be sure, disconnect Freehand in ChatGPT Settings > Security and login > Sign in with ChatGPT."
        ),
        Err(e) => {
            eprintln!("{e}");
            return 1;
        }
    }
    0
}

/// Every credential tokencode could use, without showing any of them.
pub fn run_status(args: &[String]) -> i32 {
    if let Err(code) = cliargs::parse("status", args, &[], &[]) {
        return code;
    }
    let store = Store::new();
    let acct = store.active();
    let signed_in = acct.as_ref().is_some_and(|a| a.get("refresh_token").is_some_and(truthy));
    match acct.filter(|_| signed_in) {
        Some(acct) => {
            let who = ["email", "subject"].iter().find_map(|k| acct.get(*k).and_then(Value::as_str).filter(|s| !s.is_empty())).unwrap_or("");
            println!("Signed in with ChatGPT as {who}");
            if acct.get("plan_usage").is_some_and(truthy) {
                println!("{}", plan_line());
            } else {
                println!("Plan usage is not enabled for this sign-in; run `tokencode login` again and allow it.");
            }
            let left = config::number(acct.get("expires_at").unwrap_or(&Value::Null)).unwrap_or(0.0) - home::now();
            let token = if left > 0.0 { format!("valid for {} min", (left / 60.0).floor() as i64) } else { "expired".to_string() };
            println!("Access token: {token} (refreshed automatically)");
        }
        None => println!("Not signed in with ChatGPT (`tokencode login`)."),
    }
    let saved = store.api_keys();
    let mut names: Vec<String> = connections::services().map(|s| s.api_key_env.to_string()).chain(saved.iter().map(|(k, _)| k.clone())).collect();
    names.sort();
    names.dedup();
    let in_environment = |n: &str| std::env::var(n).is_ok_and(|v| !v.is_empty());
    let found: Vec<(&String, &str)> = names.iter().filter(|n| in_environment(n) || saved.iter().any(|(k, _)| k == *n)).map(|n| (n, if in_environment(n) { "environment" } else { "saved" })).collect();
    for (name, where_) in &found {
        println!("API key {name}: {where_}");
    }
    if found.is_empty() {
        println!("No API keys (`tokencode login openai`, `tokencode login anthropic`, or the environment).");
    }
    let config = settings::load_settings();
    let provider = config.get("provider").filter(|v| truthy(v)).and_then(Value::as_str).unwrap_or(ProviderKind::Responses.name());
    println!("Provider of new sessions: {provider}{}", if settings::gateway(&config).is_some() { " (through the gateway in config.json)" } else { "" });
    println!("Credentials: {}", store.path.display());
    i32::from(!(signed_in || !found.is_empty()))
}

pub fn run_models(args: &[String]) -> i32 {
    let parsed = match cliargs::parse("models", args, &["--provider", "--catalog-url"], &["--sync"]) {
        Ok(p) => p,
        Err(code) => return code,
    };
    if let Some(p) = parsed.value("--provider") {
        if let Err(code) = cliargs::choice("models", "--provider", p, &providers::NAMES) {
            return code;
        }
    }
    if parsed.flag("--sync") {
        let url = parsed.value("--catalog-url").filter(|u| !u.is_empty());
        return match models::sync_catalog(url) {
            Err(e) => {
                eprintln!("Could not sync model catalog: {e}");
                1
            }
            Ok(0) => {
                println!("Catalog sync is disabled (`model_catalog_url` is empty/null) or returned no entries.");
                0
            }
            Ok(count) => {
                println!("Synced {count} model entries into {}.", home::home().join("models.json").display());
                0
            }
        };
    }
    let config = settings::load_settings();
    let requested = parsed.value("--provider");
    let gateway = if requested.is_some() { None } else { settings::gateway(&config) };
    let configured = config.get("provider").filter(|v| truthy(v)).and_then(Value::as_str).unwrap_or(ProviderKind::Responses.name());
    let name = requested.unwrap_or(configured);
    let prov = match ProviderKind::parse(Some(name)) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("{e}");
            return 1;
        }
    };
    let mine = configured == name;
    let pick = |from_gateway: Option<&Value>, from_settings: Option<&Value>, default: &str| {
        [from_gateway, from_settings.filter(|_| mine)].into_iter().flatten().find(|v| truthy(v)).map_or(default.to_string(), |v| v.as_str().map_or_else(|| pyjson::default(v), str::to_string))
    };
    let base = pick(gateway.and_then(|g| g.get("api_base")), config.get("api_base"), prov.api_base());
    let env = pick(gateway.and_then(|g| g.get("api_key_env")), config.get("api_key_env"), prov.api_key_env());
    if base.is_empty() {
        eprintln!("This provider has no address of its own: set \"api_base\" in config.json.");
        return 1;
    }
    let store = Store::new();
    let listed: Result<Vec<(String, String)>, String> = if name == ProviderKind::Responses.name() && gateway.is_none() && store.has_login() {
        store.access_token(false).map_err(|e| e.to_string()).and_then(|token| {
            let models = auth::list_models(&token, &base).map_err(|e| e.to_string())?;
            models::refresh_models(&token, &base, name)?;
            Ok(models)
        })
    } else {
        let key = crate::auth::session_key(&env);
        if key.is_none() && base.trim_end_matches('/') == prov.api_base().trim_end_matches('/') {
            eprintln!("{}", settings::credentials_problem(&Config(Map::from_iter([("provider".to_string(), json!(name))]))).unwrap_or_else(|| format!("Set {env}.")));
            return 1;
        }
        let key = key.unwrap_or_default();
        if name == ProviderKind::Anthropic.name() {
            models::refresh_models(&key, &base, name).map(|models| {
                models
                    .iter()
                    .map(|m| {
                        let slug = m["slug"].as_str().unwrap_or("").to_string();
                        let shown = m["display_name"].as_str().filter(|s| !s.is_empty()).unwrap_or(&slug).to_string();
                        (slug, shown)
                    })
                    .collect()
            })
        } else {
            auth::list_models(&key, &base).map_err(|e| e.to_string())
        }
    };
    match listed {
        Ok(models) => {
            for (slug, shown) in models {
                println!("{}", if shown == slug { slug } else { format!("{slug}  ({shown})") });
            }
            0
        }
        Err(e) => {
            eprintln!("Could not list models: {e}");
            1
        }
    }
}
