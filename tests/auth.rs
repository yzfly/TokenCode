//! Sign in with ChatGPT against a fake OpenAI auth server (the browser is simulated by following the redirect),
//! saved API keys, and the credential files shared with the Python tool.
mod support;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::os::unix::fs::PermissionsExt;
use support::*;

fn auth_json(s: &Scratch) -> Value {
    read_json(&s.home().join("auth.json"))
}

fn mode(path: &std::path::Path) -> u32 {
    std::fs::metadata(path).unwrap().permissions().mode() & 0o777
}

fn b64url(data: &[u8]) -> String {
    const ABC: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut out = String::new();
    for chunk in data.chunks(3) {
        let n = chunk.iter().enumerate().fold(0u32, |n, (i, b)| n | (*b as u32) << (16 - 8 * i));
        for i in 0..=chunk.len() {
            out.push(ABC[(n >> (18 - 6 * i) & 63) as usize] as char);
        }
    }
    out
}

/// An auth.json for an already signed-in account, in the layout the Python tool writes.
fn signed_in(s: &Scratch, expires_in: f64) {
    std::fs::create_dir_all(s.home()).unwrap();
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs_f64();
    let record = json!({"subject": "user-1", "email": "dev@example.com", "client_id": "oaiapp_test", "access_token": "access-0",
        "refresh_token": "refresh-0", "expires_at": now + expires_in, "plan_usage": true, "scopes": ["chatgpt.tokens.use.direct"]});
    std::fs::write(s.home().join("auth.json"), json!({"active": "user-1", "accounts": {"user-1": record}}).to_string()).unwrap();
}

fn plan_config(s: &Scratch, auth: &FakeAuth) {
    std::fs::create_dir_all(s.home()).unwrap();
    std::fs::write(s.home().join("config.json"), json!({"api_base": format!("{}/v1", auth.server.url)}).to_string()).unwrap();
}

fn env(auth: &FakeAuth) -> Vec<(&'static str, String)> {
    vec![("FREEHAND_AUTH_BASE", auth.server.url.clone())]
}

fn run(s: &Scratch, auth: &FakeAuth, args: &[&str]) -> Output {
    let e = env(auth);
    let pairs: Vec<(&str, &str)> = e.iter().map(|(k, v)| (*k, v.as_str())).collect();
    tokencode(s, args, &pairs, "")
}

#[test]
fn first_sign_in_registers_and_stores_credentials_privately() {
    let (s, auth) = (Scratch::new("first"), FakeAuth::start());
    let run = browser_login(&s, &auth, &[], &Browser::default());
    assert_eq!(run.output.code, 0, "{}{}", run.output.stdout, run.output.stderr);
    assert!(run.output.stdout.contains("Signed in with ChatGPT as dev@example.com."));
    assert!(run.output.stdout.contains("You're using your ChatGPT plan"), "the first sign-in explains plan usage");

    let q = &run.authorize;
    assert_eq!(q["client_id"], "dynamic_agent_client");
    assert_eq!(q["agent_name_hint"], "Freehand");
    assert!(q["ext_agent_host_id"].starts_with("urn:uuid:"));
    assert_eq!(q["scope"].split(' ').collect::<Vec<_>>(), ["openid", "profile", "email", "offline_access", "resource.invoke", "chatgpt.tokens.use.direct"]);
    assert_eq!(q["resource"], "https://api.openai.com/v1");
    assert_eq!(q["code_challenge_method"], "S256");
    assert!(q["redirect_uri"].starts_with("http://127.0.0.1:") && q["redirect_uri"].ends_with("/auth/callback"));

    let form = &auth.forms()[0];
    assert_eq!(form["grant_type"], "authorization_code");
    assert_eq!(form["client_id"], "oaiapp_test");
    assert_eq!(form["redirect_uri"], q["redirect_uri"]);
    assert_eq!(form["resource"], "https://api.openai.com/v1");
    assert_eq!(b64url(&Sha256::digest(form["code_verifier"].as_bytes())), q["code_challenge"]);

    assert_eq!(mode(&s.home().join("auth.json")), 0o600);
    let saved = auth_json(&s);
    assert_eq!(saved["active"], "user-1");
    let account = &saved["accounts"]["user-1"];
    assert_eq!(account["refresh_token"], "refresh-1");
    assert_eq!(account["plan_usage"], true);
    assert_eq!(account["ext_agent_host_id"], q["ext_agent_host_id"]);
    assert_eq!(std::fs::read_to_string(s.home().join("host_id")).unwrap().trim(), q["ext_agent_host_id"]);
    assert_eq!(mode(&s.home().join("host_id")), 0o600);
    assert_eq!(mode(&s.home()), 0o700);
    assert!(std::fs::read_to_string(s.home().join("auth.json")).unwrap().starts_with("{\n \"active\""), "indent=1, as Python writes it");
}

#[test]
fn a_forged_callback_is_refused_and_the_real_one_still_completes() {
    let (s, auth) = (Scratch::new("forged"), FakeAuth::start());
    let run = browser_login(&s, &auth, &[], &Browser { forge_first: true, ..Browser::default() });
    assert_eq!(run.callback_statuses, [400, 200]);
    assert_eq!(run.output.code, 0);
    assert_eq!(auth.forms().len(), 1);
}

#[test]
fn registration_without_an_issued_client_id_is_incomplete() {
    let (s, auth) = (Scratch::new("incomplete"), FakeAuth::start());
    let run = browser_login(&s, &auth, &[], &Browser { client_id: None, ..Browser::default() });
    assert_eq!(run.output.code, 1);
    assert!(run.output.stderr.contains("registration incomplete"));
    assert!(auth.forms().is_empty());
}

#[test]
fn a_later_sign_in_reuses_the_issued_client_id() {
    let (s, auth) = (Scratch::new("reauth"), FakeAuth::start());
    browser_login(&s, &auth, &[], &Browser::default());
    assert_eq!(run(&s, &auth, &["logout"]).code, 0);
    let again = browser_login(&s, &auth, &[], &Browser { client_id: None, ..Browser::default() });
    assert_eq!(again.output.code, 0, "{}", again.output.stderr);
    assert!(!again.output.stdout.contains("You're using your ChatGPT plan"), "not the first sign-in");
    assert_eq!(again.authorize["client_id"], "oaiapp_test");
    assert!(!again.authorize.contains_key("agent_name_hint"));
    assert_eq!(again.authorize["login_hint"], "dev@example.com");
}

#[test]
fn a_different_client_id_in_the_callback_is_not_saved() {
    let (s, auth) = (Scratch::new("otherclient"), FakeAuth::start());
    browser_login(&s, &auth, &[], &Browser::default());
    let before = auth_json(&s);
    let again = browser_login(&s, &auth, &[], &Browser { client_id: Some("someone-else".into()), ..Browser::default() });
    assert_eq!(again.output.code, 1);
    assert!(again.output.stderr.contains("different client ID"));
    assert_eq!(auth_json(&s), before);
}

#[test]
fn a_nonce_that_does_not_match_is_rejected() {
    let (s, auth) = (Scratch::new("nonce"), FakeAuth::start());
    // The fake server signs the nonce of the latest sign-in; a second sign-in changes it while the first is open.
    let run = {
        let mut child = tokencode_command(&s, &["login", "--no-browser", "--port", "0"], &[("FREEHAND_AUTH_BASE", &auth.server.url)]).stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::piped()).spawn().unwrap();
        use std::io::{BufRead, Read};
        let mut out = std::io::BufReader::new(child.stdout.take().unwrap());
        let mut line = String::new();
        while !line.starts_with("http") {
            line.clear();
            out.read_line(&mut line).unwrap();
        }
        let query = line.trim().split_once('?').unwrap().1.to_string();
        let find = |key: &str| query.split('&').find_map(|p| p.strip_prefix(&format!("{key}="))).map(decode).unwrap();
        *auth.nonce.lock().unwrap() = "another-sign-in".into();
        ureq::get(&format!("{}?code=c&state={}&client_id=oaiapp_test", find("redirect_uri"), find("state"))).call().unwrap();
        let mut err = String::new();
        child.stderr.take().unwrap().read_to_string(&mut err).unwrap();
        (child.wait().unwrap().code().unwrap(), err)
    };
    assert_eq!(run.0, 1);
    assert!(run.1.contains("nonce"), "{}", run.1);
    assert!(!s.home().join("auth.json").exists());
}

#[test]
fn a_denied_sign_in_says_so() {
    let (s, auth) = (Scratch::new("denied"), FakeAuth::start());
    let run = browser_login(&s, &auth, &[], &Browser { error: Some("access_denied".into()), ..Browser::default() });
    assert_eq!(run.output.code, 1);
    assert!(run.output.stderr.contains("ChatGPT sign-in was not completed (access_denied)"));
    assert!(auth.forms().is_empty());
}

#[test]
fn a_grant_without_the_plan_scope_disables_plan_usage() {
    let (s, auth) = (Scratch::new("noplan"), FakeAuth::start());
    *auth.scope.lock().unwrap() = "openid profile email offline_access".into();
    let run = browser_login(&s, &auth, &[], &Browser::default());
    assert_eq!(run.output.code, 1);
    assert!(run.output.stdout.contains("Plan usage was not granted"));
    assert_eq!(auth_json(&s)["accounts"]["user-1"]["plan_usage"], false);
    let status = tokencode(&s, &["status"], &[], "");
    assert!(status.stdout.contains("Plan usage is not enabled for this sign-in"));
}

#[test]
fn refresh_rotates_tokens_without_sending_scope_and_only_when_due() {
    let (s, auth) = (Scratch::new("refresh"), FakeAuth::start());
    signed_in(&s, 10.0);
    plan_config(&s, &auth);
    let listed = run(&s, &auth, &["models"]);
    assert_eq!(listed.code, 0, "{}", listed.stderr);
    assert_eq!(listed.stdout, "gpt-6.1-sol  (GPT-6.1 Sol)\n", "only models the plan lists");
    let forms = auth.forms();
    assert_eq!(forms.len(), 1);
    let form = &forms[0];
    assert_eq!(form["grant_type"], "refresh_token");
    assert_eq!(form["client_id"], "oaiapp_test");
    assert_eq!(form["refresh_token"], "refresh-0");
    assert_eq!(form["resource"], "https://api.openai.com/v1");
    assert!(!form.contains_key("scope"));
    assert_eq!(auth_json(&s)["accounts"]["user-1"]["refresh_token"], "refresh-1");
    let bearer = auth.server.requests.lock().unwrap().iter().find(|r| r.path == "/v1/models").unwrap().headers["authorization"].clone();
    assert_eq!(bearer, "Bearer access-1");
    run(&s, &auth, &["models"]);
    assert_eq!(auth.forms().len(), 1, "the new token is still valid: no second refresh");
    let cache = read_json(&s.home().join("models.json"));
    assert_eq!(cache["models"]["gpt-6.1-sol"], json!({"display_name": "GPT-6.1 Sol", "context_window": 500000, "visibility": "list"}));
}

#[test]
fn a_terminal_refresh_error_clears_tokens_but_keeps_the_registration() {
    let (s, auth) = (Scratch::new("terminal"), FakeAuth::start());
    signed_in(&s, 10.0);
    plan_config(&s, &auth);
    *auth.refresh_error.lock().unwrap() = Some("refresh_token_reused".into());
    let listed = run(&s, &auth, &["models"]);
    assert_eq!(listed.code, 1);
    assert!(listed.stderr.contains("Could not list models: the ChatGPT sign-in is no longer valid (refresh_token_reused)"));
    let account = &auth_json(&s)["accounts"]["user-1"];
    assert!(account.get("refresh_token").is_none() && account.get("access_token").is_none());
    assert_eq!(account["client_id"], "oaiapp_test");
    let status = run(&s, &auth, &["status"]);
    assert!(status.stdout.starts_with("Not signed in with ChatGPT"));
}

#[test]
fn logout_revokes_the_refresh_token_and_keeps_the_ids() {
    let (s, auth) = (Scratch::new("logout"), FakeAuth::start());
    signed_in(&s, 3600.0);
    let out = run(&s, &auth, &["logout"]);
    assert_eq!(out.code, 0);
    assert_eq!(out.stdout, "Signed out; the refresh token was revoked.\n");
    let revoked = auth.revoked();
    assert_eq!(revoked.len(), 1);
    assert_eq!(revoked[0]["token"], "refresh-0");
    assert_eq!(revoked[0]["token_type_hint"], "refresh_token");
    assert_eq!(revoked[0]["client_id"], "oaiapp_test");
    let account = &auth_json(&s)["accounts"]["user-1"];
    assert!(account.get("refresh_token").is_none());
    assert_eq!(account["client_id"], "oaiapp_test");
    assert_eq!(run(&s, &auth, &["logout"]).stdout, "Not signed in.\n");
}

#[test]
fn a_python_written_credential_file_signs_in_and_status_reports_it() {
    let (s, auth) = (Scratch::new("shared"), FakeAuth::start());
    signed_in(&s, 3600.0);
    let status = run(&s, &auth, &["status"]);
    assert_eq!(status.code, 0);
    let lines: Vec<&str> = status.stdout.lines().collect();
    assert_eq!(lines[0], "Signed in with ChatGPT as dev@example.com");
    assert_eq!(lines[1], "Using ChatGPT plan · Manage usage: https://chatgpt.com/settings/usage");
    assert!(lines[2].starts_with("Access token: valid for 59 min"), "{}", lines[2]);
    assert!(lines.iter().any(|l| l.starts_with("Credentials: ") && l.ends_with("auth.json")));
}

#[test]
fn saved_api_keys_sign_requests_and_are_never_printed() {
    let s = Scratch::new("keys");
    let out = tokencode(&s, &["login", "openai"], &[], "sk-saved-key\n");
    assert_eq!(out.code, 0, "{}", out.stderr);
    assert!(out.stdout.contains("Saved in ") && out.stdout.contains("(only your account can read it)"));
    assert!(!out.stdout.contains("New sessions use"), "OpenAI is already the provider of new sessions: {}", out.stdout);
    assert_eq!(mode(&s.home().join("auth.json")), 0o600);
    assert_eq!(auth_json(&s)["api_keys"], json!({"OPENAI_API_KEY": "sk-saved-key"}));
    let status = tokencode(&s, &["status"], &[], "");
    assert_eq!(status.code, 0);
    assert!(status.stdout.contains("API key OPENAI_API_KEY: saved"));
    assert!(!(status.stdout.clone() + &status.stderr).contains("sk-saved-key"));
    assert!(tokencode(&s, &["status"], &[("OPENAI_API_KEY", "x")], "").stdout.contains("API key OPENAI_API_KEY: environment"));

    let removed = tokencode(&s, &["logout", "openai"], &[], "");
    assert_eq!(removed.stdout, "Removed the saved OpenAI API key.\n");
    assert_eq!(auth_json(&s)["api_keys"], json!({}));
    assert_eq!(tokencode(&s, &["logout", "openai"], &[], "").stdout, "No OpenAI API key is saved.\n");
    assert_eq!(tokencode(&s, &["status"], &[], "").code, 1, "nothing to sign requests with");
}

#[test]
fn the_only_credential_decides_the_provider_and_a_second_one_changes_nothing_by_itself() {
    let s = Scratch::new("provider");
    std::fs::create_dir_all(s.home()).unwrap();
    std::fs::write(s.home().join("config.json"), r#"{"model": "gpt-6-astra"}"#).unwrap();
    let first = tokencode(&s, &["login", "anthropic"], &[], "sk-ant\n");
    assert!(first.stdout.contains("New sessions use Anthropic (removed the previous provider's model from"), "{}", first.stdout);
    let config = read_json(&s.home().join("config.json"));
    assert_eq!(config["provider"], "anthropic");
    assert!(config.get("model").is_none());
    assert_eq!(config["connections"]["current"]["config"]["model"], "gpt-6-astra");
    assert_eq!(config["active_connection"].as_str().map(str::len), Some(12));

    let second = tokencode(&s, &["login", "openai"], &[], "sk-openai\n");
    assert!(second.stdout.contains("--default"), "{}", second.stdout);
    assert_eq!(read_json(&s.home().join("config.json"))["provider"], "anthropic");
    tokencode(&s, &["login", "openai", "--default"], &[], "sk-openai\n");
    assert_eq!(read_json(&s.home().join("config.json"))["provider"], "openai-responses");
}

#[test]
fn a_key_for_a_named_variable_is_saved_under_that_name() {
    let s = Scratch::new("keyenv");
    let out = tokencode(&s, &["login", "--key-env", "GATEWAY_API_KEY"], &[], "gw-key\n");
    assert_eq!(out.code, 0);
    assert!(out.stdout.contains("\"api_key_env\": \"GATEWAY_API_KEY\""));
    assert_eq!(auth_json(&s)["api_keys"]["GATEWAY_API_KEY"], "gw-key");
    assert!(!s.home().join("config.json").exists(), "a key for an unknown service changes no settings");
    tokencode(&s, &["logout", "--key-env", "GATEWAY_API_KEY"], &[], "");
    assert_eq!(auth_json(&s)["api_keys"], json!({}));
}

#[test]
fn an_empty_key_saves_nothing() {
    let s = Scratch::new("emptykey");
    let out = tokencode(&s, &["login", "openai"], &[], "\n");
    assert_eq!(out.code, 1);
    assert_eq!(out.stderr, "No key given; nothing was saved.\n");
    assert!(!s.home().join("auth.json").exists());
}

#[test]
fn a_broken_settings_file_stops_every_command_without_touching_it() {
    let s = Scratch::new("broken");
    std::fs::create_dir_all(s.home()).unwrap();
    let broken = "{\n \"model\": \n";
    std::fs::write(s.home().join("config.json"), broken).unwrap();
    let out = tokencode(&s, &["status"], &[], "");
    assert_eq!(out.code, 2);
    assert!(out.stderr.contains("config.json is not valid JSON (line 3, column ") && out.stderr.contains("Fix it"), "{}", out.stderr);
    assert_eq!(std::fs::read_to_string(s.home().join("config.json")).unwrap(), broken);
    std::fs::write(s.home().join("config.json"), r#"["model"]"#).unwrap();
    let out = tokencode(&s, &["sessions"], &[], "");
    assert_eq!(out.code, 2);
    assert!(out.stderr.contains("must hold a JSON object ({...}), not list"));
}

#[test]
fn models_from_an_api_key_endpoint_and_the_catalog_sync_fill_models_json() {
    let s = Scratch::new("catalog");
    let server = Server::start(std::sync::Arc::new(|req: &Request| match req.path.as_str() {
        "/keys/v1/models" => (200, json!({"data": [{"id": "gpt-x", "name": "Nice X", "context_length": 4096}, {"id": "plain"}, {"object": "m"}]})),
        "/catalog.json" => (200, json!({"openai": {"models": {
            "gpt-x": {"name": "GPT X", "limit": {"context": 128000}, "cost": {"input": 2.5, "output": 10, "cache_read": 0.25}},
            "vendor/gpt-y": {"name": "Y", "cost": {"input": 1, "output": 2, "cache_write": 3}}, "bad": 5}}, "skip": 7})),
        _ => (404, json!({})),
    }));
    std::fs::create_dir_all(s.home()).unwrap();
    std::fs::write(s.home().join("config.json"), json!({"provider": "openai-chat", "api_base": format!("{}/keys/v1", server.url), "api_key_env": "K"}).to_string()).unwrap();
    let listed = tokencode(&s, &["models"], &[("K", "abc")], "");
    assert_eq!(listed.stdout, "gpt-x\nplain\n", "{}", listed.stderr);
    let seen = server.requests.lock().unwrap();
    assert_eq!(seen[0].headers["authorization"], "Bearer abc");
    drop(seen);

    let synced = tokencode(&s, &["models", "--sync", "--catalog-url", &format!("{}/catalog.json", server.url)], &[], "");
    assert_eq!(synced.code, 0, "{}", synced.stderr);
    assert!(synced.stdout.starts_with("Synced 3 model entries into "), "{}", synced.stdout);
    let cache = read_json(&s.home().join("models.json"));
    assert_eq!(cache["models"]["gpt-x"], json!({"display_name": "GPT X", "context_window": 128000,
        "pricing": {"input": 2.5e-6, "cached_input": 2.5e-7, "cache_write": 2.5e-6, "output": 1e-5}}));
    assert_eq!(cache["models"]["gpt-y"]["pricing"]["cache_write"], 3e-6, "the short name of vendor/gpt-y is kept too");
    assert!(cache["catalog_synced"].is_number() && cache["models"]["vendor/gpt-y"].is_object());

    std::fs::write(s.home().join("config.json"), r#"{"model_catalog_url": null}"#).unwrap();
    let disabled = tokencode(&s, &["models", "--sync"], &[], "");
    assert_eq!(disabled.stdout, "Catalog sync is disabled (`model_catalog_url` is empty/null) or returned no entries.\n");
}

#[test]
fn models_without_any_credential_say_how_to_get_one() {
    let s = Scratch::new("nocred");
    let out = tokencode(&s, &["models"], &[], "");
    assert_eq!(out.code, 1);
    assert!(out.stderr.contains("Not signed in. One of these sets tokencode up:") && out.stderr.contains("tokencode login anthropic"));
    let out = tokencode(&s, &["models", "--provider", "anthropic"], &[], "");
    assert!(out.stderr.starts_with("No Anthropic API key. Save one with `tokencode login anthropic`, or set ANTHROPIC_API_KEY."));
}

#[test]
fn a_run_on_the_plan_refreshes_an_expired_sign_in_before_calling_the_model() {
    let (s, auth) = (Scratch::new("runrefresh"), FakeAuth::start());
    signed_in(&s, -10.0);
    let config = json!({"api_base": format!("{}/v1", auth.server.url), "auth": "chatgpt"});
    std::fs::write(s.home().join("config.json"), config.to_string()).unwrap();
    tokencode(&s, &["-p", "hi"], &[("FREEHAND_AUTH_BASE", &auth.server.url)], "");
    assert_eq!(auth.forms().len(), 1, "one refresh before the call");
    assert_eq!(auth.forms()[0]["grant_type"], "refresh_token");
    let requests = auth.server.requests.lock().unwrap();
    let call = requests.iter().find(|r| r.path == "/v1/responses").expect("the model was called");
    assert_eq!(call.headers["authorization"], "Bearer access-1");
    assert_eq!(auth_json(&s)["accounts"]["user-1"]["access_token"], "access-1");
}

#[test]
fn the_tokencode_key_variable_wins_over_the_service_variable_and_a_saved_key() {
    let (s, auth) = (Scratch::new("ownkey"), FakeAuth::start());
    tokencode(&s, &["login", "openai"], &[], "sk-saved-key\n");
    let config = json!({"api_base": format!("{}/v1", auth.server.url)});
    std::fs::write(s.home().join("config.json"), config.to_string()).unwrap();
    tokencode(&s, &["-p", "hi"], &[("OPENAI_API_KEY", "sk-from-openai"), ("TOKENCODE_API_KEY", "sk-from-tokencode")], "");
    tokencode(&s, &["-p", "hi"], &[("OPENAI_API_KEY", "sk-from-openai")], "");
    let requests = auth.server.requests.lock().unwrap();
    let sent: Vec<&str> = requests.iter().filter(|r| r.path == "/v1/responses").map(|r| r.headers["authorization"].as_str()).collect();
    assert_eq!(sent, ["Bearer sk-from-tokencode", "Bearer sk-from-openai"]);
}
