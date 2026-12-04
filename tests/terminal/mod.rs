//! For the interactive session's tests: `tokencode` in a pseudo-terminal, a small VT screen that reads back what
//! it drew, and a scripted Responses API that streams its replies.
#![allow(dead_code)]

use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

// ---- a scripted model ------------------------------------------------------------------------------------------ //
#[derive(Clone)]
pub enum Step {
    Say(String),
    Bash(String),
    /// Streams `text`, then keeps the response open until the client goes away.
    Hang(String),
}

pub fn say(text: &str) -> Step {
    Step::Say(text.into())
}

pub fn bash(command: &str) -> Step {
    Step::Bash(command.into())
}

pub struct Model {
    pub url: String,
    pub requests: Arc<Mutex<Vec<Value>>>,
}

fn sse(stream: &mut TcpStream, events: &[Value]) -> std::io::Result<()> {
    for ev in events {
        stream.write_all(format!("event: {}\ndata: {}\n\n", ev["type"].as_str().unwrap_or(""), ev).as_bytes())?;
    }
    stream.flush()
}

fn serve(mut stream: TcpStream, script: &[Step], requests: &Mutex<Vec<Value>>) {
    let mut reader = BufReader::new(stream.try_clone().unwrap());
    let mut line = String::new();
    if reader.read_line(&mut line).is_err() || line.is_empty() {
        return;
    }
    let mut length = 0;
    loop {
        let mut h = String::new();
        if reader.read_line(&mut h).is_err() {
            return;
        }
        let h = h.trim_end();
        if h.is_empty() {
            break;
        }
        if let Some((k, v)) = h.split_once(':') {
            if k.eq_ignore_ascii_case("content-length") {
                length = v.trim().parse().unwrap_or(0);
            }
        }
    }
    let mut body = vec![0u8; length];
    if reader.read_exact(&mut body).is_err() {
        return;
    }
    let body: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
    let k = {
        let mut seen = requests.lock().unwrap();
        seen.push(body);
        seen.len() - 1
    };
    let step = script.get(k).cloned().unwrap_or_else(|| say("script exhausted"));
    let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n");
    let created = json!({"type": "response.created", "response": {"id": format!("resp{k}"), "status": "in_progress", "output": []}});
    let item = match &step {
        Step::Say(text) | Step::Hang(text) => {
            json!({"type": "message", "id": format!("msg{k}"), "role": "assistant", "status": "completed", "content": [{"type": "output_text", "text": text, "annotations": []}]})
        }
        Step::Bash(command) => json!({"type": "function_call", "id": format!("fc_{k}"), "call_id": format!("call_{k}"), "name": "bash",
                                      "arguments": json!({"command": command}).to_string()}),
    };
    let mut events = vec![created, json!({"type": "response.output_item.added", "output_index": 0, "item": item})];
    if let Step::Say(text) | Step::Hang(text) = &step {
        events.push(json!({"type": "response.output_text.delta", "output_index": 0, "delta": text}));
    }
    if let Step::Hang(_) = step {
        let _ = sse(&mut stream, &events);
        let mut sink = [0u8; 64];
        let _ = stream.set_read_timeout(Some(Duration::from_secs(30)));
        let _ = stream.read(&mut sink);
        return;
    }
    events.push(json!({"type": "response.output_item.done", "output_index": 0, "item": item}));
    let usage = json!({"input_tokens": 1000 + k, "input_tokens_details": {"cached_tokens": 900}, "output_tokens": 50, "output_tokens_details": {"reasoning_tokens": 20}});
    events.push(json!({"type": "response.completed", "response": {"id": format!("resp{k}"), "status": "completed", "model": "fake", "output": [], "usage": usage}}));
    let _ = sse(&mut stream, &events);
}

impl Model {
    pub fn start(script: Vec<Step>) -> Model {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
        let requests = Arc::new(Mutex::new(vec![]));
        let (seen, script) = (requests.clone(), Arc::new(script));
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let (seen, script) = (seen.clone(), script.clone());
                std::thread::spawn(move || serve(stream, &script, &seen));
            }
        });
        Model { url, requests }
    }

    pub fn request(&self, k: usize) -> Value {
        self.requests.lock().unwrap().get(k).cloned().unwrap_or(Value::Null)
    }

    /// The text of every user message the k-th request sent.
    pub fn user_texts(&self, k: usize) -> Vec<String> {
        let req = self.request(k);
        req["input"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|i| i["role"] == "user")
            .flat_map(|i| i["content"].as_array().cloned().unwrap_or_default())
            .filter_map(|c| c["text"].as_str().map(str::to_string))
            .collect()
    }
}

// ---- a screen that reads back what was drawn -------------------------------------------------------------------- //
pub fn char_width(c: char) -> usize {
    let c = c as u32;
    let wide = [(0x1100, 0x115F), (0x2E80, 0x303E), (0x3041, 0x33FF), (0x3400, 0x4DBF), (0x4E00, 0x9FFF), (0xA000, 0xA4CF), (0xAC00, 0xD7A3), (0xF900, 0xFAFF), (0xFE30, 0xFE4F), (0xFF00, 0xFF60), (0xFFE0, 0xFFE6), (0x1F300, 0x1FAFF), (0x20000, 0x3FFFD)];
    if wide.iter().any(|&(lo, hi)| (lo..=hi).contains(&c)) {
        2
    } else {
        1
    }
}

/// Enough of a VT100 for this program's output: cursor moves, erasing, scrolling into a scrollback, wide characters.
pub struct Vt {
    pub cols: usize,
    pub rows: usize,
    grid: Vec<Vec<char>>,
    pub scrollback: Vec<String>,
    pub row: usize,
    pub col: usize,
    pending_wrap: bool,
    state: Vec<u8>,
}

impl Vt {
    pub fn new(cols: usize, rows: usize) -> Vt {
        Vt { cols, rows, grid: vec![vec![' '; cols]; rows], scrollback: vec![], row: 0, col: 0, pending_wrap: false, state: vec![] }
    }

    fn line_text(cells: &[char]) -> String {
        cells.iter().filter(|c| **c != '\0').collect::<String>().trim_end().to_string()
    }

    fn line_feed(&mut self) {
        if self.row + 1 >= self.rows {
            let top = self.grid.remove(0);
            self.scrollback.push(Self::line_text(&top));
            self.grid.push(vec![' '; self.cols]);
        } else {
            self.row += 1;
        }
    }

    fn put(&mut self, ch: char) {
        let w = char_width(ch);
        if self.pending_wrap || self.col + w > self.cols {
            self.col = 0;
            self.line_feed();
            self.pending_wrap = false;
        }
        self.grid[self.row][self.col] = ch;
        if w == 2 && self.col + 1 < self.cols {
            self.grid[self.row][self.col + 1] = '\0';
        }
        self.col += w;
        if self.col >= self.cols {
            self.col = self.cols - 1;
            self.pending_wrap = true;
        }
    }

    fn csi(&mut self, params: &str, fin: char) {
        if params.starts_with('?') {
            return;
        }
        let nums: Vec<usize> = params.split(';').map(|p| p.parse().unwrap_or(0)).collect();
        let n = nums.first().copied().unwrap_or(0).max(1);
        self.pending_wrap = false;
        match fin {
            'A' => self.row = self.row.saturating_sub(n),
            'B' => self.row = (self.row + n).min(self.rows - 1),
            'C' => self.col = (self.col + n).min(self.cols - 1),
            'D' => self.col = self.col.saturating_sub(n),
            'G' => self.col = (n - 1).min(self.cols - 1),
            'H' | 'f' => {
                self.row = (nums.first().copied().unwrap_or(1).max(1) - 1).min(self.rows - 1);
                self.col = (nums.get(1).copied().unwrap_or(1).max(1) - 1).min(self.cols - 1);
            }
            'J' => {
                let mode = nums.first().copied().unwrap_or(0);
                if mode == 0 {
                    for c in self.col..self.cols {
                        self.grid[self.row][c] = ' ';
                    }
                    for r in self.row + 1..self.rows {
                        self.grid[r] = vec![' '; self.cols];
                    }
                } else {
                    self.grid = vec![vec![' '; self.cols]; self.rows];
                }
            }
            'K' => {
                for c in self.col..self.cols {
                    self.grid[self.row][c] = ' ';
                }
            }
            _ => {}
        }
    }

    pub fn feed(&mut self, bytes: &[u8]) {
        self.state.extend_from_slice(bytes);
        let data = std::mem::take(&mut self.state);
        let text = match std::str::from_utf8(&data) {
            Ok(t) => t.to_string(),
            Err(e) => {
                let ok = e.valid_up_to();
                self.state = data[ok..].to_vec();
                String::from_utf8_lossy(&data[..ok]).into_owned()
            }
        };
        let chars: Vec<char> = text.chars().collect();
        let mut i = 0;
        while i < chars.len() {
            let c = chars[i];
            match c {
                '\x1b' => {
                    let start = i;
                    match chars.get(i + 1) {
                        Some('[') => {
                            let mut j = i + 2;
                            while j < chars.len() && !('@'..='~').contains(&chars[j]) {
                                j += 1;
                            }
                            if j >= chars.len() {
                                self.state = chars[start..].iter().collect::<String>().into_bytes();
                                return;
                            }
                            let params: String = chars[i + 2..j].iter().collect();
                            self.csi(&params, chars[j]);
                            i = j + 1;
                        }
                        Some(']') => {
                            let mut j = i + 2;
                            while j < chars.len() && chars[j] != '\x07' && !(chars[j] == '\x1b' && chars.get(j + 1) == Some(&'\\')) {
                                j += 1;
                            }
                            if j >= chars.len() {
                                self.state = chars[start..].iter().collect::<String>().into_bytes();
                                return;
                            }
                            i = if chars[j] == '\x07' { j + 1 } else { j + 2 };
                        }
                        Some(_) => i += 2,
                        None => {
                            self.state = b"\x1b".to_vec();
                            return;
                        }
                    }
                }
                '\r' => {
                    self.col = 0;
                    self.pending_wrap = false;
                    i += 1;
                }
                '\n' => {
                    self.line_feed();
                    self.pending_wrap = false;
                    i += 1;
                }
                '\x08' => {
                    self.col = self.col.saturating_sub(1);
                    i += 1;
                }
                '\x07' => i += 1,
                c if (c as u32) < 0x20 => i += 1,
                c => {
                    self.put(c);
                    i += 1;
                }
            }
        }
    }

    pub fn screen(&self) -> Vec<String> {
        self.grid.iter().map(|r| Self::line_text(r)).collect()
    }

    /// The scrollback and the screen, as the person could scroll through them.
    pub fn all(&self) -> String {
        let mut lines = self.scrollback.clone();
        lines.extend(self.screen());
        while lines.last().is_some_and(|l| l.is_empty()) {
            lines.pop();
        }
        lines.join("\n")
    }
}

// ---- the program in a pseudo-terminal --------------------------------------------------------------------------- //
pub struct Term {
    master: i32,
    pub child: Child,
    raw: Arc<(Mutex<Vec<u8>>, Condvar)>,
    pub vt: Vt,
    fed: usize,
}

impl Term {
    pub fn start(bin: &str, args: &[&str], cwd: &Path, env: &[(&str, String)], cols: u16, rows: u16) -> Term {
        let (mut master, mut slave) = (0, 0);
        let ws = libc::winsize { ws_row: rows, ws_col: cols, ws_xpixel: 0, ws_ypixel: 0 };
        let rc = unsafe { libc::openpty(&mut master, &mut slave, std::ptr::null_mut(), std::ptr::null_mut::<libc::termios>() as _, &ws as *const libc::winsize as _) };
        assert_eq!(rc, 0, "openpty");
        let mut cmd = Command::new(bin);
        cmd.args(args).current_dir(cwd).env_clear().env("PATH", std::env::var("PATH").unwrap_or_default());
        for (k, v) in env {
            cmd.env(k, v);
        }
        let fd = |f: i32| unsafe { Stdio::from_raw_fd_dup(f) };
        cmd.stdin(fd(slave)).stdout(fd(slave)).stderr(fd(slave));
        unsafe {
            cmd.pre_exec(|| {
                libc::setsid();
                libc::ioctl(0, libc::TIOCSCTTY as _, 0);
                Ok(())
            });
        }
        let child = cmd.spawn().expect("tokencode starts");
        unsafe { libc::close(slave) };
        let raw: Arc<(Mutex<Vec<u8>>, Condvar)> = Arc::new((Mutex::new(vec![]), Condvar::new()));
        let sink = raw.clone();
        std::thread::spawn(move || {
            let mut buf = [0u8; 65536];
            loop {
                let n = unsafe { libc::read(master, buf.as_mut_ptr().cast(), buf.len()) };
                if n <= 0 {
                    return;
                }
                let (lock, cv) = &*sink;
                lock.lock().unwrap().extend_from_slice(&buf[..n as usize]);
                cv.notify_all();
            }
        });
        Term { master, child, raw, vt: Vt::new(cols as usize, rows as usize), fed: 0 }
    }

    fn pump(&mut self) {
        let data = self.raw.0.lock().unwrap();
        if data.len() > self.fed {
            let new = data[self.fed..].to_vec();
            self.fed = data.len();
            drop(data);
            self.vt.feed(&new);
        }
    }

    pub fn raw_output(&self) -> String {
        String::from_utf8_lossy(&self.raw.0.lock().unwrap()).into_owned()
    }

    pub fn send(&self, keys: &str) {
        let bytes = keys.as_bytes();
        unsafe { libc::write(self.master, bytes.as_ptr().cast(), bytes.len()) };
        std::thread::sleep(Duration::from_millis(60));
    }

    /// Waits until `words` are on the screen or in its scrollback.
    pub fn wait_for(&mut self, words: &str) {
        self.wait_until(words, |t| t.contains(words));
    }

    pub fn wait_until(&mut self, what: &str, done: impl Fn(&str) -> bool) {
        let end = Instant::now() + Duration::from_secs(20);
        loop {
            self.pump();
            if done(&self.vt.all()) {
                return;
            }
            if Instant::now() > end {
                panic!("{what:?} did not appear; the screen had:\n{}", self.vt.all());
            }
            std::thread::sleep(Duration::from_millis(30));
        }
    }

    pub fn settle(&mut self) {
        std::thread::sleep(Duration::from_millis(300));
        self.pump();
    }

    pub fn screen(&mut self) -> String {
        self.pump();
        self.vt.screen().join("\n")
    }

    pub fn wait_exit(&mut self) -> i32 {
        let end = Instant::now() + Duration::from_secs(20);
        loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                std::thread::sleep(Duration::from_millis(150));
                self.pump();
                return status.code().unwrap_or(-1);
            }
            if Instant::now() > end {
                let _ = self.child.kill();
                panic!("tokencode did not exit; the screen had:\n{}", self.vt.all());
            }
            std::thread::sleep(Duration::from_millis(30));
        }
    }
}

impl Drop for Term {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        unsafe { libc::close(self.master) };
    }
}

trait FromRawDup {
    unsafe fn from_raw_fd_dup(fd: i32) -> Stdio;
}

impl FromRawDup for Stdio {
    unsafe fn from_raw_fd_dup(fd: i32) -> Stdio {
        use std::os::unix::io::FromRawFd;
        Stdio::from_raw_fd(libc::dup(fd))
    }
}

/// Where a test leaves the screens it captured, for a person to read.
pub fn save_screen(name: &str, text: &str) -> PathBuf {
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("tui-screens");
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join(format!("{name}.txt"));
    std::fs::write(&path, text).unwrap();
    path
}
