//! Sign in with ChatGPT (OpenAI's self-serve flow for locally run apps) and the credential store both FreeHand and
//! `tokencode` read: `$FREEHAND_HOME/auth.json`, written atomically with mode 0600. Tokens are never logged or printed.
use crate::config::truthy;
use crate::home::FileLock;
use crate::{config, home, pyjson};
use base64::engine::general_purpose::{GeneralPurpose, GeneralPurposeConfig, URL_SAFE_NO_PAD};
use base64::engine::DecodePaddingMode;
use base64::Engine;
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::fs;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::os::unix::fs::DirBuilderExt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::sync::Arc;
use std::time::Duration;

pub const AGENT_NAME: &str = "Freehand";
pub const DYNAMIC_CLIENT_ID: &str = "dynamic_agent_client";
pub const RESOURCE: &str = "https://api.openai.com/v1";
pub const PLAN_SCOPE: &str = "chatgpt.tokens.use.direct";
const SCOPE: &str = "openid profile email offline_access resource.invoke chatgpt.tokens.use.direct";
const CALLBACK_PATH: &str = "/auth/callback";
pub const DEFAULT_PORT: u16 = 1455;
pub const USAGE_URL: &str = "https://chatgpt.com/settings/usage";
const REFRESH_MARGIN_S: f64 = 300.0;
const TERMINAL_REFRESH_ERRORS: [&str; 6] = [
    "invalid_grant",
    "invalid_refresh_token",
    "token_expired",
    "refresh_token_expired",
    "refresh_token_invalidated",
    "refresh_token_reused",
];

/// A sign-in or refresh problem. `NeedLogin` means the stored credentials are unusable; the rest are temporary.
#[derive(Debug, PartialEq)]
pub enum AuthError {
    NeedLogin(String),
    Failed(String),
}

impl std::fmt::Display for AuthError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            AuthError::NeedLogin(m) | AuthError::Failed(m) => f.write_str(m),
        }
    }
}

fn failed<T>(message: impl Into<String>) -> Result<T, AuthError> {
    Err(AuthError::Failed(message.into()))
}

pub fn auth_base() -> String {
    match std::env::var("FREEHAND_AUTH_BASE") {
        Ok(base) if !base.is_empty() => base.trim_end_matches('/').to_string(),
        _ => "https://auth.openai.com".to_string(),
    }
}

// ---- HTTP ----------------------------------------------------------------------------------------------------- //
/// What urllib would raise: an HTTP error status, a failure to reach the server, or an unreadable body.
#[derive(Debug)]
pub enum HttpFail {
    Status { code: u16, reason: String, body: String },
    Transport(String),
    NotJson,
}

impl std::fmt::Display for HttpFail {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            HttpFail::Status { code, reason, .. } => write!(f, "HTTP Error {code}: {reason}"),
            HttpFail::Transport(e) => write!(f, "<urlopen error {e}>"),
            HttpFail::NotJson => f.write_str("Expecting value: line 1 column 1 (char 0)"),
        }
    }
}

pub fn http_agent(timeout: Duration) -> ureq::Agent {
    ureq::AgentBuilder::new().try_proxy_from_env(true).timeout(timeout).build()
}

fn read_reply(result: Result<ureq::Response, ureq::Error>) -> Result<Value, HttpFail> {
    match result {
        Ok(resp) => {
            let body = resp.into_string().map_err(|e| HttpFail::Transport(e.to_string()))?;
            if body.trim().is_empty() {
                return Ok(json!({}));
            }
            serde_json::from_str(&body).map_err(|_| HttpFail::NotJson)
        }
        Err(ureq::Error::Status(code, resp)) => {
            let reason = resp.status_text().to_string();
            Err(HttpFail::Status { code, reason, body: resp.into_string().unwrap_or_default() })
        }
        Err(ureq::Error::Transport(t)) => Err(HttpFail::Transport(t.to_string())),
    }
}

pub fn post_form(url: &str, fields: &[(&str, &str)], timeout: Duration) -> Result<Value, HttpFail> {
    read_reply(http_agent(timeout).post(url).set("Accept", "application/json").send_form(fields))
}

pub fn get_json(url: &str, token: Option<&str>, timeout: Duration) -> Result<Value, HttpFail> {
    let mut request = http_agent(timeout).get(url).set("Accept", "application/json");
    if let Some(token) = token {
        request = request.set("Authorization", &format!("Bearer {token}"));
    }
    read_reply(request.call())
}

const TIMEOUT: Duration = Duration::from_secs(60);

pub fn error_code(body: &str) -> Option<String> {
    let data: Value = serde_json::from_str(body).ok()?;
    let data = data.as_object()?;
    let text = |v: &Value| v.as_str().filter(|s| !s.is_empty()).map(str::to_string);
    match data.get("error") {
        Some(Value::Object(err)) => err.get("code").and_then(text).or_else(|| err.get("type").and_then(text)),
        Some(Value::String(s)) => Some(s.clone()),
        _ => data.get("code").and_then(text),
    }
}

// ---- store ---------------------------------------------------------------------------------------------------- //
/// auth.json: `{"active": <subject>, "accounts": {<subject>: record}, "api_keys": {...}}`, plus a per-install host ID.
pub struct Store {
    pub root: PathBuf,
    pub path: PathBuf,
}

pub type Record = Map<String, Value>;

fn active_subject(data: &Value) -> Option<String> {
    data["active"].as_str().filter(|s| !s.is_empty()).map(str::to_string)
}

fn active_record(data: &Value) -> Option<&Record> {
    data["accounts"].get(active_subject(data)?)?.as_object()
}

fn active_record_mut(data: &mut Value) -> Option<&mut Record> {
    let subject = active_subject(data)?;
    data["accounts"].get_mut(subject)?.as_object_mut()
}

fn text(record: &Record, key: &str) -> Option<String> {
    record.get(key).and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_string)
}

fn clear_tokens(record: &mut Record) {
    for key in ["access_token", "refresh_token", "id_token", "expires_at"] {
        record.shift_remove(key);
    }
}

/// The key named `env_name`: from the environment, else the one `tokencode login <service>` saved under that name.
pub fn api_key(env_name: &str) -> Option<String> {
    if env_name.is_empty() {
        return None;
    }
    match std::env::var(env_name) {
        Ok(key) if !key.is_empty() => Some(key),
        _ => Store::new().api_key(env_name),
    }
}

/// Names the variable that holds a key for whichever service the session uses.
pub const SESSION_KEY_ENV: &str = "TOKENCODE_API_KEY";

pub fn session_key_override() -> Option<String> {
    std::env::var(SESSION_KEY_ENV).ok().filter(|k| !k.is_empty())
}

/// The key a session sends: `TOKENCODE_API_KEY` when set, else the service's own (`api_key`).
pub fn session_key(env_name: &str) -> Option<String> {
    session_key_override().or_else(|| api_key(env_name))
}

impl Store {
    pub fn new() -> Store {
        Store::at(home::home())
    }

    pub fn at(root: PathBuf) -> Store {
        let path = root.join("auth.json");
        Store { root, path }
    }

    pub fn load(&self) -> Result<Value, String> {
        let mut data = match fs::read_to_string(&self.path) {
            Ok(text) => serde_json::from_str::<Value>(&text).map_err(|e| format!("{} is not valid JSON ({e})", self.path.display()))?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => json!({}),
            Err(e) => return Err(format!("{} cannot be read ({e})", self.path.display())),
        };
        let object = data.as_object_mut().ok_or_else(|| format!("{} must hold a JSON object", self.path.display()))?;
        object.entry("active").or_insert(Value::Null);
        object.entry("accounts").or_insert_with(|| json!({}));
        Ok(data)
    }

    fn write_private(&self, path: &std::path::Path, text: &str) -> Result<(), String> {
        fs::DirBuilder::new().recursive(true).mode(0o700).create(&self.root).map_err(|e| e.to_string())?;
        home::atomic_write(path, text, Some(0o600)).map_err(|e| format!("cannot write {}: {e}", path.display()))
    }

    pub fn save(&self, data: &Value) -> Result<(), String> {
        self.write_private(&self.path, &(pyjson::indented_ascii(data) + "\n"))
    }

    /// An opaque, stable, per-install ID (`urn:uuid:` form), created once before the first sign-in.
    pub fn host_id(&self) -> Result<String, String> {
        let path = self.root.join("host_id");
        if let Ok(value) = fs::read_to_string(&path) {
            if value.trim().starts_with("urn:uuid:") {
                return Ok(value.trim().to_string());
            }
        }
        let value = format!("urn:uuid:{}", home::dashed_uuid(&home::uuid4_hex()));
        self.write_private(&path, &(value.clone() + "\n"))?;
        Ok(value)
    }

    pub fn active(&self) -> Option<Record> {
        active_record(&self.load().ok()?).cloned()
    }

    pub fn has_login(&self) -> bool {
        self.active().is_some_and(|a| a.get("refresh_token").is_some_and(truthy) && a.get("plan_usage").is_some_and(truthy))
    }

    /// API keys saved with `login <provider>`, each under the name of the environment variable it stands in for.
    pub fn api_keys(&self) -> Vec<(String, String)> {
        let Ok(data) = self.load() else { return vec![] };
        data["api_keys"].as_object().map_or(vec![], |keys| {
            keys.iter().filter_map(|(k, v)| Some((k.clone(), v.as_str().filter(|s| !s.is_empty())?.to_string()))).collect()
        })
    }

    fn api_key(&self, name: &str) -> Option<String> {
        self.api_keys().into_iter().find(|(k, _)| k == name).map(|(_, v)| v)
    }

    /// Save a key under `name`, or remove it with `None`. Returns whether anything changed.
    pub fn set_api_key(&self, name: &str, value: Option<&str>) -> Result<bool, String> {
        let _lock = self.lock()?;
        let mut data = self.load()?;
        let mut keys = data["api_keys"].as_object().cloned().unwrap_or_default();
        if value.is_none() && !keys.contains_key(name) {
            return Ok(false);
        }
        match value {
            Some(v) => keys.insert(name.to_string(), json!(v)),
            None => keys.shift_remove(name),
        };
        data["api_keys"] = Value::Object(keys);
        self.save(&data)?;
        Ok(true)
    }

    /// Serializes refreshes across processes: refresh tokens rotate, and a race invalidates one of them.
    fn lock(&self) -> Result<FileLock, String> {
        let locked = FileLock::acquire(&self.root.join("auth.lock"), true)
            .and_then(|l| l.ok_or_else(|| std::io::Error::other("auth.lock is held")));
        locked.map_err(|e| format!("cannot lock {}: {e}", self.root.display()))
    }

    /// A valid access token for the active account, refreshed when it is near expiry (or when forced).
    pub fn access_token(&self, force_refresh: bool) -> Result<String, AuthError> {
        let need = || AuthError::NeedLogin("not signed in with ChatGPT; run `tokencode login`".to_string());
        let fresh = |acct: &Record| config::number(acct.get("expires_at").unwrap_or(&Value::Null)).unwrap_or(0.0) - REFRESH_MARGIN_S > home::now();
        let acct = self.active().filter(|a| a.get("refresh_token").is_some_and(truthy)).ok_or_else(need)?;
        if !force_refresh && fresh(&acct) {
            return Ok(text(&acct, "access_token").unwrap_or_default());
        }
        let seen = text(&acct, "access_token");
        let _lock = self.lock().map_err(AuthError::Failed)?;
        let mut data = self.load().map_err(AuthError::Failed)?;
        let acct = active_record(&data).filter(|a| a.get("refresh_token").is_some_and(truthy)).cloned().ok_or_else(need)?;
        if fresh(&acct) && (!force_refresh || text(&acct, "access_token") != seen) {
            return Ok(text(&acct, "access_token").unwrap_or_default());
        }
        let client_id = text(&acct, "client_id").unwrap_or_default();
        let refresh_token = text(&acct, "refresh_token").unwrap_or_default();
        let url = format!("{}/api/accounts/oauth/token", auth_base());
        let reply = post_form(
            &url,
            &[("grant_type", "refresh_token"), ("client_id", &client_id), ("refresh_token", &refresh_token), ("resource", RESOURCE)],
            TIMEOUT,
        );
        let token = match reply {
            Ok(token) => token,
            Err(fail @ HttpFail::Status { .. }) => {
                let HttpFail::Status { code, body, .. } = &fail else { unreachable!() };
                let error = error_code(body);
                if error.as_deref().is_some_and(|c| TERMINAL_REFRESH_ERRORS.contains(&c)) {
                    clear_tokens(active_record_mut(&mut data).expect("active record exists"));
                    self.save(&data).map_err(AuthError::Failed)?;
                    return Err(AuthError::NeedLogin(format!(
                        "the ChatGPT sign-in is no longer valid ({}); run `tokencode login`",
                        error.unwrap_or_default()
                    )));
                }
                return failed(format!("token refresh failed (HTTP {code}, {})", error.unwrap_or_else(|| "no error code".to_string())));
            }
            Err(HttpFail::Transport(_)) => return failed("token refresh failed (URLError)"),
            Err(HttpFail::NotJson) => return failed("token refresh failed (JSONDecodeError)"),
        };
        let record = active_record_mut(&mut data).expect("active record exists");
        apply_token_response(record, &token)?;
        let access = text(record, "access_token").unwrap_or_default();
        self.save(&data).map_err(AuthError::Failed)?;
        Ok(access)
    }
}

/// Replace access token, expiry, scopes and the (rotated) refresh token together.
fn apply_token_response(acct: &mut Record, token: &Value) -> Result<(), AuthError> {
    for field in ["access_token", "refresh_token", "expires_in"] {
        if !token.get(field).is_some_and(truthy) {
            return failed(format!("token response is missing {field}"));
        }
    }
    let mut scopes: Vec<Value> = token["scope"].as_str().unwrap_or("").split_whitespace().map(|s| json!(s)).collect();
    if scopes.is_empty() {
        scopes = acct.get("scopes").and_then(Value::as_array).cloned().unwrap_or_default();
    }
    let plan_usage = scopes.iter().any(|s| s.as_str() == Some(PLAN_SCOPE));
    let now = home::now();
    let mut set = |key: &str, value: Value| {
        acct.insert(key.to_string(), value);
    };
    set("access_token", token["access_token"].clone());
    set("refresh_token", token["refresh_token"].clone());
    set("token_type", if truthy(&token["token_type"]) { token["token_type"].clone() } else { json!("Bearer") });
    set("expires_at", json!(now + config::number(&token["expires_in"]).unwrap_or(0.0)));
    set("scopes", Value::Array(scopes));
    set("plan_usage", json!(plan_usage));
    set("saved_at", json!(home::iso_utc(now)));
    if truthy(&token["id_token"]) {
        set("id_token", token["id_token"].clone());
    }
    Ok(())
}

// ---- browser callback ----------------------------------------------------------------------------------------- //
/// The loopback listener for the browser redirect. It is started before the browser opens.
struct Callback {
    port: u16,
    results: Receiver<HashMap<String, String>>,
    stop: Arc<AtomicBool>,
}

fn quote_plus(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'_' | b'.' | b'-' | b'~' => out.push(b as char),
            b' ' => out.push('+'),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

fn unquote_plus(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => out.push(b' '),
            b'%' if i + 2 < bytes.len() && bytes[i + 1].is_ascii_hexdigit() && bytes[i + 2].is_ascii_hexdigit() => {
                out.push(u8::from_str_radix(&s[i + 1..i + 3], 16).expect("two hex digits"));
                i += 2;
            }
            b => out.push(b),
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// `parse_qs`, first value of each key, blank values dropped.
fn parse_query(query: &str) -> HashMap<String, String> {
    let mut out = HashMap::new();
    for pair in query.split('&').filter(|p| !p.is_empty()) {
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        if !v.is_empty() {
            out.entry(unquote_plus(k)).or_insert_with(|| unquote_plus(v));
        }
    }
    out
}

fn respond(stream: &mut TcpStream, status: u16, message: &str) {
    let body = format!(
        "<!doctype html><meta charset=utf-8><title>Freehand</title><body style='font-family:system-ui;padding:3em'><p>{message}</p></body>"
    );
    let reason = match status {
        200 => "OK",
        400 => "Bad Request",
        404 => "Not Found",
        _ => "Not Implemented",
    };
    let head = format!(
        "HTTP/1.0 {status} {reason}\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    let _ = stream.write_all(head.as_bytes());
    let _ = stream.write_all(body.as_bytes());
}

fn handle_connection(mut stream: TcpStream, state: &str) -> Option<HashMap<String, String>> {
    let _ = stream.set_nonblocking(false);
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let mut head = Vec::new();
    let mut chunk = [0u8; 2048];
    while !head.windows(4).any(|w| w == b"\r\n\r\n") && head.len() < 16_384 {
        match stream.read(&mut chunk) {
            Ok(0) | Err(_) => break,
            Ok(n) => head.extend_from_slice(&chunk[..n]),
        }
    }
    let head = String::from_utf8_lossy(&head);
    let mut parts = head.lines().next().unwrap_or("").split(' ');
    let (method, target) = (parts.next().unwrap_or(""), parts.next().unwrap_or(""));
    if method != "GET" {
        respond(&mut stream, 501, "Unsupported method.");
        return None;
    }
    let (path, query) = target.split_once('?').unwrap_or((target, ""));
    if path != CALLBACK_PATH {
        respond(&mut stream, 404, "Not found.");
        return None;
    }
    let mut q = parse_query(query);
    if q.get("state").map(String::as_str) != Some(state) {
        respond(&mut stream, 400, "This sign-in link does not match the pending Freehand sign-in.");
        return None;
    }
    if q.contains_key("error") {
        respond(&mut stream, 400, "ChatGPT was not connected. You can close this window.");
    } else if !q.contains_key("code") {
        respond(&mut stream, 400, "The callback did not contain an authorization code.");
        q = HashMap::from([("error".to_string(), "missing_code".to_string())]);
    } else {
        respond(&mut stream, 200, "Signed in. You can close this window and return to the terminal.");
    }
    Some(q)
}

impl Callback {
    fn start(state: &str, port: u16) -> Result<Callback, AuthError> {
        let listener = TcpListener::bind(("127.0.0.1", port))
            .or_else(|e| if port == 0 { Err(e) } else { TcpListener::bind(("127.0.0.1", 0)) })
            .map_err(|e| AuthError::Failed(format!("cannot listen on 127.0.0.1: {e}")))?;
        listener.set_nonblocking(true).map_err(|e| AuthError::Failed(e.to_string()))?;
        let port = listener.local_addr().map_err(|e| AuthError::Failed(e.to_string()))?.port();
        let (sender, results) = mpsc::channel();
        let stop = Arc::new(AtomicBool::new(false));
        let (state, flag) = (state.to_string(), stop.clone());
        std::thread::spawn(move || {
            while !flag.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        if let Some(result) = handle_connection(stream, &state) {
                            let _ = sender.send(result);
                        }
                    }
                    Err(_) => std::thread::sleep(Duration::from_millis(10)),
                }
            }
        });
        Ok(Callback { port, results, stop })
    }

    /// 127.0.0.1, never localhost.
    fn redirect_uri(&self) -> String {
        format!("http://127.0.0.1:{}{CALLBACK_PATH}", self.port)
    }
}

impl Drop for Callback {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

fn jwt_claims(token: &str) -> Result<Value, AuthError> {
    let malformed = |why: &str| AuthError::Failed(format!("malformed ID token ({why})"));
    let payload = token.split('.').nth(1).ok_or_else(|| malformed("list index out of range"))?;
    // Python's urlsafe_b64decode after padding the text out, so a payload with or without its `=` decodes.
    let lenient = GeneralPurpose::new(
        &base64::alphabet::URL_SAFE,
        GeneralPurposeConfig::new().with_decode_padding_mode(DecodePaddingMode::Indifferent),
    );
    let bytes = lenient.decode(payload).map_err(|_| malformed("Incorrect padding"))?;
    serde_json::from_slice(&bytes).map_err(|e| malformed(&e.to_string()))
}

/// Validates the ID token's claims. It arrives straight from the token endpoint over TLS, which OpenID Connect Core
/// (3.1.3.7) accepts in place of checking the signature.
fn check_id_token(id_token: &str, client_id: &str, nonce: &str) -> Result<Value, AuthError> {
    let claims = jwt_claims(id_token)?;
    let audience_ok = match &claims["aud"] {
        Value::Array(list) => list.iter().any(|a| a.as_str() == Some(client_id)),
        other => other.as_str() == Some(client_id),
    };
    if claims["iss"].as_str() != Some(auth_base().as_str()) {
        return failed("ID token issuer does not match");
    }
    if !audience_ok {
        return failed("ID token audience does not match the issued client ID");
    }
    if config::number(&claims["exp"]).unwrap_or(0.0) < home::now() - 60.0 {
        return failed("ID token has expired");
    }
    if claims["nonce"].as_str() != Some(nonce) {
        return failed("ID token nonce does not match this sign-in");
    }
    if !truthy(&claims["sub"]) {
        return failed("ID token has no subject");
    }
    Ok(claims)
}

pub struct LoginOptions<'a> {
    pub new_account: bool,
    pub port: u16,
    pub open_browser: &'a dyn Fn(&str),
    pub notify: &'a dyn Fn(&str),
    pub timeout: Duration,
}

/// Runs the browser sign-in. Returns the account record and whether it was the first sign-in of this account.
pub fn login(store: &Store, opts: &LoginOptions) -> Result<(Record, bool), AuthError> {
    let host_id = store.host_id().map_err(AuthError::Failed)?;
    let existing = if opts.new_account { None } else { store.active() };
    let existing_client = existing.as_ref().and_then(|e| text(e, "client_id"));
    let reauth = existing_client.is_some();
    let client_id = existing_client.clone().unwrap_or_else(|| DYNAMIC_CLIENT_ID.to_string());
    let verifier = URL_SAFE_NO_PAD.encode(&home::random_bytes(32));
    let state = URL_SAFE_NO_PAD.encode(&home::random_bytes(32));
    let nonce = URL_SAFE_NO_PAD.encode(&home::random_bytes(32));
    let callback = Callback::start(&state, opts.port)?;
    let redirect_uri = callback.redirect_uri();
    let challenge = URL_SAFE_NO_PAD.encode(&Sha256::digest(verifier.as_bytes()));
    let mut params = vec![
        ("client_id", client_id.clone()),
        ("response_type", "code".to_string()),
        ("redirect_uri", redirect_uri.clone()),
        ("scope", SCOPE.to_string()),
        ("resource", RESOURCE.to_string()),
        ("state", state.clone()),
        ("nonce", nonce.clone()),
        ("code_challenge", challenge),
        ("code_challenge_method", "S256".to_string()),
        ("ext_agent_host_id", host_id.clone()),
    ];
    match existing.as_ref().and_then(|e| text(e, "email")).filter(|_| reauth) {
        Some(email) => params.push(("login_hint", email)),
        None if !reauth => params.push(("agent_name_hint", AGENT_NAME.to_string())),
        None => {}
    }
    let query: Vec<String> = params.iter().map(|(k, v)| format!("{k}={}", quote_plus(v))).collect();
    let url = format!("{}/api/accounts/authorize?{}", auth_base(), query.join("&"));
    (opts.notify)(&format!("Continue with ChatGPT in your browser. If it does not open, visit:\n{url}"));
    (opts.open_browser)(&url);
    let result = callback
        .results
        .recv_timeout(opts.timeout)
        .map_err(|_| AuthError::Failed("timed out waiting for the browser sign-in".to_string()))?;
    drop(callback);
    if let Some(error) = result.get("error") {
        return failed(format!("ChatGPT sign-in was not completed ({error})"));
    }
    let issued = match (&existing_client, result.get("client_id")) {
        (Some(known), Some(issued)) if issued != known => {
            return failed("the callback returned a different client ID than this registration; not saved")
        }
        (Some(known), _) => known.clone(),
        (None, Some(issued)) if issued != DYNAMIC_CLIENT_ID => issued.clone(),
        (None, _) => return failed("registration incomplete: the callback did not contain an issued client ID"),
    };
    let url = format!("{}/api/accounts/oauth/token", auth_base());
    let code = result.get("code").cloned().unwrap_or_default();
    let reply = post_form(
        &url,
        &[
            ("grant_type", "authorization_code"),
            ("client_id", &issued),
            ("code", &code),
            ("code_verifier", &verifier),
            ("redirect_uri", &redirect_uri),
            ("resource", RESOURCE),
        ],
        TIMEOUT,
    );
    let token = match reply {
        Ok(token) => token,
        Err(HttpFail::Status { code, body, .. }) => {
            return failed(format!(
                "code exchange failed (HTTP {code}, {}); run `tokencode login` again",
                error_code(&body).unwrap_or_else(|| "no error code".to_string())
            ))
        }
        Err(other) => return failed(other.to_string()),
    };
    let Some(id_token) = token["id_token"].as_str().filter(|s| !s.is_empty()) else {
        return failed("token response did not contain an ID token");
    };
    let claims = check_id_token(id_token, &issued, &nonce)?;
    let subject = claims["sub"].as_str().unwrap_or_default().to_string();
    if let Some(known) = existing.as_ref().and_then(|e| text(e, "subject")).filter(|_| reauth) {
        if known != subject {
            return failed("signed in as a different account; use `tokencode login --new-account` to add it");
        }
    }
    let mut data = store.load().map_err(AuthError::Failed)?;
    let mut acct = data["accounts"][&subject].as_object().cloned().unwrap_or_default();
    let first = text(&acct, "client_id").is_none();
    acct.insert("subject".into(), json!(subject));
    acct.insert("email".into(), claims["email"].clone());
    acct.insert("issuer".into(), claims["iss"].clone());
    acct.insert("client_id".into(), json!(issued));
    acct.insert("ext_agent_host_id".into(), json!(host_id));
    apply_token_response(&mut acct, &token)?;
    data["accounts"][&subject] = Value::Object(acct.clone());
    data["active"] = json!(subject);
    store.save(&data).map_err(AuthError::Failed)?;
    Ok((acct, first))
}

/// Revokes the refresh token, then clears the tokens; keeps the issued client ID and the host ID. Returns whether
/// revocation was confirmed.
pub fn logout(store: &Store) -> Result<bool, String> {
    let mut data = store.load()?;
    let Some(acct) = active_record(&data).filter(|a| a.get("refresh_token").is_some_and(truthy)).cloned() else {
        return Ok(true);
    };
    let refresh_token = text(&acct, "refresh_token").unwrap_or_default();
    let client_id = text(&acct, "client_id").unwrap_or_default();
    let mut revoked = false;
    for attempt in 0..3u64 {
        let outcome = get_json(&format!("{}/.well-known/openid-configuration", auth_base()), None, TIMEOUT).and_then(|config| {
            let endpoint = config["revocation_endpoint"].as_str().ok_or(HttpFail::NotJson)?.to_string();
            post_form(&endpoint, &[("token", &refresh_token), ("token_type_hint", "refresh_token"), ("client_id", &client_id)], TIMEOUT)
        });
        match outcome {
            Ok(_) => {
                revoked = true;
                break;
            }
            Err(HttpFail::Status { code, .. }) if code < 500 => break,
            Err(_) => std::thread::sleep(Duration::from_secs(attempt + 1)),
        }
    }
    clear_tokens(active_record_mut(&mut data).expect("active record exists"));
    store.save(&data)?;
    Ok(revoked)
}

/// Models this credential may use, in the server's order, as `(slug, name)`. Plan sign-in returns `{"models": [...]}`
/// (only `visibility == "list"` is shown); an API key returns the standard `{"data": [{"id": ...}]}`.
pub fn list_models(token: &str, api_base: &str) -> Result<Vec<(String, String)>, HttpFail> {
    let data = get_json(&format!("{}/models", api_base.trim_end_matches('/')), Some(token).filter(|t| !t.is_empty()), TIMEOUT)?;
    if let Some(models) = data["models"].as_array() {
        return Ok(models
            .iter()
            .filter(|m| m["visibility"].as_str().unwrap_or("list") == "list")
            .filter_map(|m| {
                let slug = m["slug"].as_str().filter(|s| !s.is_empty())?;
                let name = m["display_name"].as_str().filter(|s| !s.is_empty()).unwrap_or(slug);
                Some((slug.to_string(), name.to_string()))
            })
            .collect());
    }
    Ok(data["data"]
        .as_array()
        .map(|list| list.iter().filter_map(|m| m["id"].as_str().filter(|s| !s.is_empty())).map(|id| (id.to_string(), id.to_string())).collect())
        .unwrap_or_default())
}
