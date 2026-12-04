//! `tokencode web` against a fake model: who it answers, and a whole turn seen through the API and the event stream.
//! tests/differential/web_cmp.py compares the same API with FreeHand's server call by call.
mod support;
use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::process::{Child, Stdio};
use std::sync::Arc;
use support::*;

struct Web {
    child: Child,
    port: u16,
    token: String,
}

impl Drop for Web {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn start(scratch: &Scratch, model: &str) -> Web {
    std::fs::create_dir_all(scratch.home()).unwrap();
    let settings = json!({"api_base": model, "api_key_env": "TEST_KEY", "auth": "api_key", "model": "fake", "stream": false,
                          "session_titles": "off", "progress_updates": false});
    std::fs::write(scratch.home().join("config.json"), settings.to_string()).unwrap();
    let mut child = tokencode_command(scratch, &["web", "--json"], &[("TEST_KEY", "sk-test")]).stdout(Stdio::piped()).stderr(Stdio::null()).spawn().unwrap();
    let mut line = String::new();
    BufReader::new(child.stdout.take().unwrap()).read_line(&mut line).unwrap();
    let url = serde_json::from_str::<Value>(&line).unwrap()["url"].as_str().unwrap().to_string();
    let (base, token) = url.split_once("/?token=").unwrap();
    Web { child, port: base.rsplit(':').next().unwrap().parse().unwrap(), token: token.to_string() }
}

/// One request; returns the status and the body.
fn http(web: &Web, method: &str, path: &str, headers: &[(&str, String)], body: Option<&Value>) -> (u16, String) {
    let mut stream = TcpStream::connect(("127.0.0.1", web.port)).unwrap();
    let body = body.map(Value::to_string).unwrap_or_default();
    let mut head = format!("{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nConnection: close\r\nContent-Length: {}\r\n", web.port, body.len());
    for (k, v) in headers {
        head.push_str(&format!("{k}: {v}\r\n"));
    }
    stream.write_all(format!("{head}\r\n{body}").as_bytes()).unwrap();
    let mut raw = String::new();
    stream.read_to_string(&mut raw).unwrap();
    let status = raw[9..12].parse().unwrap();
    (status, raw.split_once("\r\n\r\n").map(|(_, b)| b.to_string()).unwrap_or_default())
}

fn auth(web: &Web) -> (&'static str, String) {
    ("Authorization", format!("Bearer {}", web.token))
}

fn post(web: &Web, path: &str, body: Value) -> (u16, Value) {
    let (status, text) = http(web, "POST", path, &[auth(web), ("Content-Type", "application/json".into())], Some(&body));
    (status, serde_json::from_str(&text).unwrap())
}

#[test]
fn only_the_holder_of_the_token_on_this_host_is_answered() {
    let scratch = Scratch::new("web-auth");
    let web = start(&scratch, "http://127.0.0.1:9");
    assert_eq!(http(&web, "GET", "/api/state", &[], None).0, 403);
    assert_eq!(http(&web, "GET", "/api/state", &[auth(&web)], None).0, 200);
    let (status, _) = {
        let mut s = TcpStream::connect(("127.0.0.1", web.port)).unwrap();
        s.write_all(format!("GET /api/state HTTP/1.1\r\nHost: evil.example\r\nAuthorization: Bearer {}\r\nConnection: close\r\n\r\n", web.token).as_bytes()).unwrap();
        let mut raw = String::new();
        s.read_to_string(&mut raw).unwrap();
        (raw[9..12].parse::<u16>().unwrap(), raw)
    };
    assert_eq!(status, 403);
    let form = http(&web, "POST", "/api/trust", &[auth(&web), ("Content-Type", "application/x-www-form-urlencoded".into())], None);
    assert_eq!(form.0, 403);
    let origin = http(&web, "POST", "/api/trust", &[auth(&web), ("Content-Type", "application/json".into()), ("Origin", "http://evil.example".into())], Some(&json!({})));
    assert_eq!(origin.0, 403);
    let (status, raw) = {
        let mut s = TcpStream::connect(("127.0.0.1", web.port)).unwrap();
        s.write_all(format!("GET /?token={} HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nConnection: close\r\n\r\n", web.token, web.port).as_bytes()).unwrap();
        let mut raw = String::new();
        s.read_to_string(&mut raw).unwrap();
        (raw[9..12].parse::<u16>().unwrap(), raw)
    };
    assert_eq!(status, 303);
    assert!(raw.contains(&format!("Set-Cookie: freehand_token_{}={}; HttpOnly; SameSite=Strict; Path=/", web.port, web.token)), "{raw}");
    let (status, page) = http(&web, "GET", "/", &[("Cookie", format!("freehand_token_{}={}", web.port, web.token))], None);
    assert_eq!(status, 200);
    assert!(page.contains("<html lang=\"en\">"), "with no theme chosen the page follows the system");
}

#[test]
fn a_message_runs_a_turn_reported_on_the_event_stream() {
    let model = Server::start(Arc::new(|_req: &Request| {
        (200, json!({"id": "r1", "status": "completed", "model": "fake",
                     "output": [{"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": "Hello from the model."}]}],
                     "usage": {"input_tokens": 10, "output_tokens": 5}}))
    }));
    let scratch = Scratch::new("web-turn");
    let web = start(&scratch, &model.url);
    let work = scratch.work().canonicalize().unwrap();
    assert_eq!(post(&web, "/api/trust", json!({"cwd": work, "trusted": true})).0, 200);
    let (status, made) = post(&web, "/api/sessions", json!({}));
    assert_eq!(status, 200, "{made}");
    let sid = made["id"].as_str().unwrap().to_string();

    let mut events = TcpStream::connect(("127.0.0.1", web.port)).unwrap();
    events.write_all(format!("GET /api/sessions/{sid}/events HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nAuthorization: Bearer {}\r\n\r\n", web.port, web.token).as_bytes()).unwrap();
    let mut reader = BufReader::new(events);
    let mut seen: Vec<Value> = Vec::new();
    let mut next = |seen: &mut Vec<Value>| loop {
        let mut line = String::new();
        assert!(reader.read_line(&mut line).unwrap() > 0, "the stream ended");
        if let Some(data) = line.strip_prefix("data: ") {
            seen.push(serde_json::from_str(data).unwrap());
            return seen.last().unwrap()["type"].as_str().unwrap().to_string();
        }
    };
    assert_eq!(next(&mut seen), "hello");
    assert_eq!(post(&web, &format!("/api/sessions/{sid}/message"), json!({"text": "hi"})), (200, json!({"result": "started"})));
    while next(&mut seen) != "idle" {}
    let kinds: Vec<&str> = seen.iter().map(|e| e["type"].as_str().unwrap()).collect();
    assert_eq!(kinds.first(), Some(&"hello"));
    assert_eq!(kinds[1], "user");
    assert!(kinds.ends_with(&["turn_end", "idle"]), "{kinds:?}");
    let end = seen.iter().find(|e| e["type"] == "turn_end").unwrap();
    assert_eq!(end["status"], "replied");

    let (status, text) = http(&web, "GET", &format!("/api/sessions/{sid}"), &[auth(&web)], None);
    assert_eq!(status, 200);
    let session: Value = serde_json::from_str(&text).unwrap();
    let said: Vec<(&str, &str)> = session["history"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|e| Some((e["type"].as_str()?, e.get("text")?.as_str()?)))
        .collect();
    assert_eq!(said, vec![("user", "hi"), ("assistant", "Hello from the model.")]);
    assert_eq!(session["state"]["model_calls"], 1);
}
