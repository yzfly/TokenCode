//! What the web interface shows of a session, in the shapes FreeHand's control.py and ui.py give it: the
//! conversation read back from the journal (`history`), the words for cost, context and sign-in, and the transcript
//! item by item.

use crate::config::{int_of, number, truthy, Config};
use crate::export::{self, call_args, journal, known_calls, pystr, user_text};
use crate::providers::ProviderKind;
use crate::pyjson;
use serde_json::{json, Map, Value};
use std::path::{Path, PathBuf};

pub const OUTPUT_MAX: usize = 20000;
pub const EFFORTS: [&str; 5] = ["low", "medium", "high", "xhigh", "max"];
const OLD_TEXT_CUT: usize = 4000;

pub fn char_len(text: &str) -> usize {
    text.chars().count()
}

pub fn char_slice(text: &str, start: usize, end: usize) -> String {
    text.chars().skip(start).take(end.saturating_sub(start)).collect()
}

/// A long command output as its two ends, with how much was left out between them.
pub fn clip(text: &str, limit: usize) -> String {
    let n = char_len(text);
    if n <= limit {
        return text.to_string();
    }
    format!(
        "{}\n… {} characters …\n{}",
        char_slice(text, 0, limit / 2),
        pyjson::commas((n - limit) as i64),
        char_slice(text, n - limit / 2, n)
    )
}

pub fn edit_event(data: &Value, you: bool) -> Value {
    if let Some(viewed) = data["viewed"].as_array().filter(|v| !v.is_empty()) {
        return json!({"type": "context_edit", "viewed": true, "note": export::viewed_note(viewed)});
    }
    json!({"type": "context_edit", "you": you, "note": export::edit_note(data),
           "tokens_before": data["tokens_before"], "tokens_after": data["tokens_after_est"]})
}

fn opt(v: &Value) -> Value {
    v.clone()
}

/// The journal as the entries of a conversation, FreeHand's export.timeline with every field the web uses. A
/// rewind takes back everything from the message it went back before.
pub fn timeline(d: &Path) -> Vec<Map<String, Value>> {
    let known = known_calls(d);
    let mut raw: Vec<Map<String, Value>> = Vec::new();
    let mut pending: Option<Map<String, Value>> = None;
    let obj = |v: Value| v.as_object().cloned().unwrap_or_default();
    for ev in journal(d) {
        let kind = ev["kind"].as_str().unwrap_or("");
        if matches!(kind, "user" | "interrupt" | "assistant" | "rewind") {
            if let Some(mut p) = pending.take() {
                p.insert("stopped".into(), json!(kind == "interrupt"));
                raw.push(p);
            }
        }
        let text = || if ev["text"].is_null() { String::new() } else { pystr(&ev["text"]) };
        match kind {
            "user" => {
                if truthy(&ev["context_only"]) {
                    raw.push(obj(json!({"kind": "shared", "text": text()})));
                } else {
                    raw.push(obj(json!({"kind": "user", "text": user_text(&text()), "queued": truthy(&ev["queued"]),
                                        "images": int_of(&ev["images"]), "ts": opt(&ev["ts"])})));
                }
            }
            "assistant" => {
                let t = text();
                let cut = char_len(&t) == OLD_TEXT_CUT;
                let whole = if cut { known.get(&format!("text:{t}")).and_then(Value::as_str).map(str::to_string) } else { None };
                raw.push(obj(json!({"kind": "assistant", "partial": cut && whole.is_none(), "text": whole.unwrap_or(t),
                                    "ts": opt(&ev["ts"])})));
            }
            "tool_call" => {
                if let Some(p) = pending.take() {
                    raw.push(p);
                }
                let args = call_args(ev["args"].as_str().unwrap_or(""), &known);
                if ev["tool"] == "finish" {
                    raw.push(obj(json!({"kind": "finish", "summary": args.get("summary").map(pystr).unwrap_or_default(),
                                        "partial": args.get("_partial").is_some_and(truthy), "ts": opt(&ev["ts"])})));
                } else {
                    pending = Some(obj(json!({"kind": pystr(&ev["tool"]), "args": args, "result": null})));
                }
            }
            "tool_result" => {
                if pending.as_ref().is_some_and(|p| p["kind"] == ev["tool"]) {
                    let mut p = pending.take().unwrap_or_default();
                    p.insert("result".into(), ev.clone());
                    raw.push(p);
                }
            }
            "transcript_edit" => raw.push(obj(json!({
                "kind": "edit", "you": ev["when"] == "between turns", "before": ev["items_before"],
                "after": ev["items_after"], "tokens_before": ev["tokens_before"],
                "tokens_after_est": ev["tokens_after_est"], "images_before": ev["images_before"],
                "images_after": ev["images_after"], "viewed": ev["viewed"]}))),
            "compaction" | "compaction_failed" => raw.push(obj(json!({
                "kind": kind, "tokens_before": ev["tokens_before"], "estimated_tokens_after": ev["estimated_tokens_after"],
                "error": ev["error"], "archive": ev["archive"]}))),
            "interrupt" => raw.push(obj(json!({"kind": "interrupt", "ts": opt(&ev["ts"])}))),
            "reasoning" => raw.push(obj(json!({"kind": "reasoning", "text": text(), "ts": opt(&ev["ts"])}))),
            "changes" => raw.push(obj(json!({"kind": "changes", "files": if truthy(&ev["files"]) { ev["files"].clone() } else { json!([]) },
                                             "commit": ev["commit"], "to": ev["to"]}))),
            "rewind" => raw.push(obj(json!({"kind": "rewind", "users": ev["users"]}))),
            "refusal" => raw.push(obj(json!({"kind": "refusal", "details": ev["details"]}))),
            "turn_end" => raw.push(obj(json!({"kind": "turn_end", "status": ev["status"],
                                              "summary": ev.get("summary").cloned().unwrap_or(json!("")), "ts": opt(&ev["ts"])}))),
            "model_call" => raw.push(obj(json!({"kind": "step", "model": ev["model"], "input_tokens": ev["input_tokens"],
                                                "cached_tokens": ev["cached_tokens"], "output_tokens": ev["output_tokens"]}))),
            _ => {}
        }
    }
    if let Some(p) = pending {
        raw.push(p);
    }
    let mut out: Vec<Map<String, Value>> = Vec::new();
    for e in raw {
        if e["kind"] != "rewind" {
            out.push(e);
            continue;
        }
        let starts: Vec<usize> =
            out.iter().enumerate().filter(|(_, x)| x["kind"] == "user" && !truthy(&x["queued"])).map(|(i, _)| i).collect();
        let n = int_of(&e["users"]).max(0) as usize;
        let at = starts.get(n).copied().unwrap_or(out.len());
        out.truncate(at);
    }
    out
}

pub fn stored_images(d: &Path) -> Vec<PathBuf> {
    let mut found: Vec<PathBuf> = std::fs::read_dir(d.join("images")).into_iter().flatten().flatten().map(|e| e.path()).collect();
    found.sort();
    found
}

/// Keeps an image with the session (or its queue folder): images/0001.png, numbered in the order they came.
pub fn store_image(d: &Path, data: &[u8]) -> std::io::Result<PathBuf> {
    let folder = d.join("images");
    std::fs::create_dir_all(&folder)?;
    let ext = match export::image_mime(data) {
        "image/png" => ".png",
        "image/jpeg" => ".jpg",
        "image/gif" => ".gif",
        "image/webp" => ".webp",
        _ => ".bin",
    };
    let n = std::fs::read_dir(&folder)?.count() + 1;
    let path = folder.join(format!("{n:04}{ext}"));
    std::fs::write(&path, data)?;
    Ok(path)
}

/// An `input_image` part, or None when the bytes are not a png, jpeg, gif or webp image.
pub fn image_part(data: &[u8]) -> Option<Value> {
    use base64::Engine;
    let mime = export::image_mime(data);
    if mime.is_empty() {
        return None;
    }
    let url = format!("data:{mime};base64,{}", base64::engine::general_purpose::STANDARD.encode(data));
    Some(json!({"type": "input_image", "image_url": url, "detail": "auto"}))
}

pub fn part_bytes(part: &Value) -> Vec<u8> {
    use base64::Engine;
    let url = part["image_url"].as_str().unwrap_or("");
    let b64 = url.split_once(',').map_or("", |(_, b)| b);
    base64::engine::general_purpose::STANDARD.decode(b64).unwrap_or_default()
}

fn bash_output(entry: &Map<String, Value>) -> String {
    let result = &entry["result"];
    let Ok(raw) = std::fs::read(pystr(&result["output"])) else { return String::new() };
    let text = String::from_utf8_lossy(&raw).into_owned();
    match entry["args"]["command"].as_str().map(|c| format!("$ {c}\n")) {
        Some(prefix) if text.starts_with(&prefix) => text[prefix.len()..].to_string(),
        _ => text.split_once('\n').map_or(text.clone(), |(_, rest)| rest.to_string()),
    }
}

fn fmt1(x: f64) -> String {
    format!("{x:.1}")
}

/// The session so far as the events the page shows, from its journal. "at" is when each happened.
pub fn history(d: &Path) -> Vec<Value> {
    let mut out: Vec<Value> = Vec::new();
    let mut asked = 0;
    let mut stored = stored_images(d).into_iter();
    let mut pictures: Vec<(Value, Vec<String>)> = Vec::new();
    for ev in journal(d) {
        let n = int_of(&ev["images"]);
        if ev["kind"] == "user" && n > 0 {
            let names = (0..n).filter_map(|_| stored.next()).map(|p| p.file_name().unwrap_or_default().to_string_lossy().into_owned()).collect();
            pictures.retain(|(ts, _)| *ts != ev["ts"]);
            pictures.push((ev["ts"].clone(), names));
        }
    }
    let pictures_at = |ts: &Value| pictures.iter().find(|(t, _)| t == ts).map(|(_, p)| p.clone()).unwrap_or_default();
    for e in timeline(d) {
        let k = e["kind"].as_str().unwrap_or("").to_string();
        match k.as_str() {
            "user" => {
                let mut entry = json!({"type": "user", "text": e["text"], "queued": truthy(&e["queued"]), "images": e["images"],
                                       "at": e["ts"], "pictures": pictures_at(&e["ts"])});
                if !truthy(&e["queued"]) {
                    entry["n"] = json!(asked);
                    asked += 1;
                }
                out.push(entry);
            }
            "shared" => out.push(json!({"type": "shared", "text": clip(e["text"].as_str().unwrap_or(""), OUTPUT_MAX)})),
            "assistant" => out.push(json!({"type": "assistant", "text": e["text"], "at": e["ts"]})),
            "reasoning" => out.push(json!({"type": "thought", "text": e["text"], "at": e["ts"]})),
            "finish" => out.push(json!({"type": "finish", "summary": e["summary"], "at": e["ts"]})),
            "edit" => {
                let data = json!({"tokens_before": e["tokens_before"], "tokens_after_est": e["tokens_after_est"],
                                  "before": e["before"], "after": e["after"], "viewed": e["viewed"],
                                  "images_before": e["images_before"], "images_after": e["images_after"]});
                out.push(edit_event(&data, truthy(&e["you"])));
            }
            "compaction" | "compaction_failed" => {
                out.push(json!({"type": "compaction", "note": export::compaction_note(&Value::Object(e.clone()))}))
            }
            "interrupt" => {
                if let Some(last) = out.last_mut().filter(|l| l["type"] == "assistant") {
                    last["cut"] = json!(true);
                }
                out.push(json!({"type": "interrupt", "at": e["ts"]}));
            }
            "refusal" => out.push(json!({"type": "turn_end", "status": "stopped_refusal", "summary": ""})),
            "turn_end" => out.push(json!({"type": "turn_end", "status": e["status"], "summary": e["summary"], "at": e["ts"]})),
            "changes" => out.push(json!({"type": "changes", "files": e["files"], "commit": e["commit"], "to": e["to"]})),
            "bash" | "apply_patch" | "view_image" => {
                let r = e["result"].as_object().cloned().unwrap_or_default();
                let done = !r.is_empty();
                let args = match e["args"].get("_truncated") {
                    Some(t) => json!({"command": t}),
                    None => e["args"].clone(),
                };
                let mut entry = json!({"type": "tool", "name": k, "args": args, "done": done, "ok": true, "status": "",
                                       "at": r.get("ts").cloned().unwrap_or(Value::Null)});
                if k == "bash" && done {
                    let took = format!("{}s", fmt1(r.get("duration_s").and_then(number).unwrap_or(0.0)));
                    let killed = r.get("killed").is_some_and(truthy);
                    let ok = r.get("exit_code") == Some(&json!(0)) && !killed;
                    entry["output"] = json!(clip(bash_output(&e).trim_end_matches('\n'), OUTPUT_MAX));
                    entry["ok"] = json!(ok);
                    entry["status"] = json!(if killed {
                        format!("killed after {took}")
                    } else if ok {
                        took
                    } else {
                        format!("exit {} · {took}", pystr(r.get("exit_code").unwrap_or(&Value::Null)))
                    });
                } else if !done {
                    entry["ok"] = json!(false);
                    entry["status"] = json!(if truthy(&e["stopped"]) { "stopped" } else { "no result" });
                }
                out.push(entry);
            }
            _ => {}
        }
    }
    out
}

/// The messages the person sent as turns (not the ones delivered mid-turn), oldest first.
pub fn asked(d: &Path) -> Vec<Map<String, Value>> {
    timeline(d).into_iter().filter(|e| e["kind"] == "user" && !truthy(&e["queued"])).collect()
}

/// A bash result as (output, succeeded, status such as "2.0s" or "exit 1 · 2.0s").
pub fn bash_parts(result: &str) -> (String, bool, String) {
    let (mut body, mut tail) = match result.rfind('\n') {
        Some(i) => (result[..i].to_string(), result[i + 1..].to_string()),
        None => (String::new(), result.to_string()),
    };
    if !tail.starts_with('[') {
        body = result.to_string();
        tail = String::new();
    }
    let ok = tail.starts_with("[exit 0");
    let parts: Vec<String> = if tail.is_empty() {
        vec!["not run".into()]
    } else {
        tail.trim_matches(|c| c == '[' || c == ']').split(", ").map(str::to_string).collect()
    };
    let shown = if ok { parts[1..].join(" · ") } else { parts.join(" · ") };
    (body, ok, shown)
}

/// What the model had written of a reply when it was stopped, as an item of its transcript.
pub fn said_item(provider: ProviderKind, text: &str) -> Value {
    match provider {
        ProviderKind::Responses => json!({"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": text}]}),
        ProviderKind::Chat => json!({"role": "assistant", "content": text}),
        ProviderKind::Anthropic => json!({"role": "assistant", "content": [{"type": "text", "text": text}]}),
    }
}

pub fn user_item_text(item: &Value) -> String {
    if item["role"] != "user" {
        return String::new();
    }
    match &item["content"] {
        Value::String(s) => s.clone(),
        Value::Array(parts) => {
            parts.iter().filter(|b| b.is_object()).map(|b| pystr(b.get("text").unwrap_or(&json!("")))).collect::<Vec<_>>().join(" ")
        }
        _ => String::new(),
    }
}

pub fn cost_text(meta: &Map<String, Value>, long: bool) -> String {
    let known = meta.get("cost_known").map_or(true, truthy);
    if !known || int_of(meta.get("input_tokens").unwrap_or(&Value::Null)) == 0 {
        return String::new();
    }
    let cost = meta.get("cost_usd").and_then(number).unwrap_or(0.0);
    if meta.get("auth").and_then(Value::as_str) == Some("chatgpt") {
        return format!("≈${cost:.2}{}", if long { " at API prices" } else { "" });
    }
    format!("${cost:.2}")
}

pub fn context_share(cfg: &Config, meta: &Map<String, Value>) -> Value {
    let window = cfg.number("context_window").unwrap_or(0.0);
    let used = meta.get("last_context_tokens").and_then(number).unwrap_or(0.0);
    if window != 0.0 && used != 0.0 {
        json!((used / window).min(1.0))
    } else {
        Value::Null
    }
}

fn key_text(env: &str) -> String {
    if crate::auth::session_key_override().is_some() {
        return format!("{} in the environment", crate::auth::SESSION_KEY_ENV);
    }
    if env.is_empty() {
        return String::new();
    }
    if std::env::var(env).is_ok_and(|v| !v.is_empty()) {
        format!("{env} in the environment")
    } else if crate::auth::api_key(env).is_some() {
        format!("{env} saved")
    } else {
        String::new()
    }
}

/// urlparse(url).netloc, or "the server".
fn host_of(url: &str) -> String {
    let rest = match url.split_once("://") {
        Some((_, r)) => r,
        None if url.starts_with("//") => &url[2..],
        None => return "the server".into(),
    };
    let netloc = rest.split(['/', '?', '#']).next().unwrap_or("");
    if netloc.is_empty() { "the server".into() } else { netloc.to_string() }
}

/// Whether the ChatGPT sign-in signs this config's calls (agent.plan_signs).
pub fn plan_signs(cfg: &Config) -> bool {
    if ProviderKind::of(cfg).ok() != Some(ProviderKind::Responses) {
        return false;
    }
    let mode = cfg.text_or("auth", "auto");
    if mode != "auto" {
        return mode == "chatgpt";
    }
    if crate::auth::session_key_override().is_some() {
        return false;
    }
    let default = ProviderKind::Responses;
    if cfg.text_or("api_base", default.api_base()).trim_end_matches('/') != default.api_base() {
        return false;
    }
    if let Some(env) = cfg.text("api_key_env") {
        if env != default.api_key_env() && crate::auth::api_key(env).is_some() {
            return false;
        }
    }
    crate::auth::Store::new().has_login()
}

/// How a session signs its requests (ui.plan_text).
pub fn plan_text(cfg: &Config, meta: &Map<String, Value>) -> String {
    let provider = cfg.text_or("provider", "openai-responses").to_string();
    let env = cfg.text_or("api_key_env", "").to_string();
    let base = cfg.text_or("api_base", "").trim_end_matches('/').to_string();
    let own = ProviderKind::parse(Some(&provider)).map(|k| k.api_base().trim_end_matches('/').to_string()).unwrap_or_default();
    let via = if !base.is_empty() && !own.is_empty() && base != own { format!(" via {}", host_of(&base)) } else { String::new() };
    if provider == "anthropic" {
        let key = key_text(&env);
        return if key.is_empty() { "Anthropic API · no key: tokencode login anthropic".into() } else { format!("Anthropic API{via} · {key}") };
    }
    if provider == "openai-chat" {
        let key = key_text(&env);
        return format!("{} · {}", cfg.text("api_base").filter(|s| !s.is_empty()).unwrap_or("set api_base"), if key.is_empty() { "no API key" } else { &key });
    }
    let kind = meta.get("auth").and_then(Value::as_str).unwrap_or("");
    if kind == "chatgpt" || (kind.is_empty() && plan_signs(cfg)) {
        return format!("Using ChatGPT plan · Manage usage: {}", crate::auth::USAGE_URL);
    }
    let key = key_text(&env);
    if !key.is_empty() {
        return format!("Using {key}{via}");
    }
    if kind == "api_key" {
        return format!("Using an API key{via}");
    }
    "Not signed in: /login, or set OPENAI_API_KEY".into()
}

/// How this session signs its requests, in the page's words.
pub fn account(cfg: &Config, meta: &Map<String, Value>) -> String {
    let text = plan_text(cfg, meta);
    if crate::settings::credentials_problem(cfg).is_none() && (text.starts_with("Not signed in") || text.ends_with("no API key")) {
        return format!("Using {}", cfg.text("api_base").filter(|s| !s.is_empty()).unwrap_or("the configured service"));
    }
    text.replace("/login, or set", "sign in under Settings, or set").replace("no key: tokencode login anthropic", "no key: add one under Settings")
}

/// One item of the transcript for the context view: what it is, how big, and how it starts.
pub fn item_summary(item: &Value) -> Value {
    let dumped = pyjson::unicode(item);
    let size = char_len(&dumped);
    let mut kind = "note";
    let mut texts: Vec<String> = Vec::new();
    if let Some(map) = item.as_object() {
        let role = map.get("role").and_then(Value::as_str);
        let typ = map.get("type").and_then(Value::as_str);
        let content = map.get("content");
        let blocks: Vec<&Value> = content.and_then(Value::as_array).map(|a| a.iter().collect()).unwrap_or_default();
        let types: Vec<&str> = blocks.iter().filter_map(|b| b.get("type").and_then(Value::as_str)).collect();
        let has = |t: &str| types.contains(&t);
        if typ == Some("reasoning") || ((has("thinking") || has("redacted_thinking")) && !(has("text") || has("tool_use"))) {
            kind = "reasoning";
        } else if typ == Some("function_call") || (role == Some("assistant") && (map.get("tool_calls").is_some_and(truthy) || has("tool_use"))) {
            kind = "call";
        } else if typ == Some("function_call_output") || role == Some("tool") || has("tool_result") {
            kind = "result";
        } else if role == Some("user") {
            kind = "user";
        } else if role == Some("assistant") {
            kind = "assistant";
        }
        if let Some(Value::String(s)) = content {
            texts.push(s.clone());
        }
        let s = |v: Option<&Value>| v.filter(|v| truthy(v)).map(pystr);
        for b in &blocks {
            if b.is_object() {
                let t = s(b.get("text")).or_else(|| s(b.get("content"))).or_else(|| s(b.get("input").and_then(|i| i.get("command")))).unwrap_or_default();
                texts.push(t);
            }
        }
        texts.push(s(map.get("output")).unwrap_or_default());
        for part in map.get("summary").and_then(Value::as_array).into_iter().flatten() {
            if part.is_object() {
                texts.push(s(part.get("text")).unwrap_or_default());
            }
        }
        if typ == Some("function_call") {
            let raw = map.get("arguments").and_then(Value::as_str).unwrap_or("{}");
            let raw = if raw.is_empty() { "{}" } else { raw };
            match serde_json::from_str::<Value>(raw) {
                Ok(args) => texts.push(s(args.get("command")).unwrap_or_else(|| pystr(map.get("arguments").unwrap_or(&Value::Null)))),
                Err(_) => texts.push(pystr(map.get("arguments").unwrap_or(&Value::Null))),
            }
        }
        for call in map.get("tool_calls").and_then(Value::as_array).into_iter().flatten() {
            texts.push(s(call.get("function").and_then(|f| f.get("arguments"))).unwrap_or_default());
        }
    }
    let images = if size < 5_000_000 {
        let ascii = pyjson::default(item);
        ascii.matches("\"input_image\"").count() + ascii.matches("\"image\"").count()
    } else {
        0
    };
    let joined: Vec<&str> = texts.iter().map(String::as_str).filter(|t| !t.is_empty()).collect();
    let preview: String = joined.join(" ").split_whitespace().collect::<Vec<_>>().join(" ").chars().take(160).collect();
    if kind == "user" && preview.starts_with("[harness]") {
        kind = "note";
    }
    json!({"kind": kind, "chars": size, "preview": preview, "images": images})
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bash_results_split_into_output_and_status() {
        assert_eq!(bash_parts("hi\n[exit 0, 0.1s]"), ("hi".into(), true, "0.1s".into()));
        assert_eq!(bash_parts("boom\n[exit 2, 1.5s]"), ("boom".into(), false, "exit 2 · 1.5s".into()));
        assert_eq!(bash_parts("no status"), ("no status".into(), false, "not run".into()));
    }

    #[test]
    fn long_output_keeps_both_ends() {
        let text = "a".repeat(30) + &"b".repeat(30);
        assert_eq!(clip(&text, 20), format!("{}\n… 40 characters …\n{}", "a".repeat(10), "b".repeat(10)));
        assert_eq!(clip("short", 20), "short");
    }
}
