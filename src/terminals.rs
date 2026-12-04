//! User-operated PTYs. They do not send commands or output to the agent.
#![allow(dead_code)]

use serde_json::{json, Value};
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

const KEEP_CHARS: usize = 1_000_000;

/// The last KEEP_CHARS characters of a terminal's output; `offset` counts the characters dropped before them, so a
/// reader's cursor stays meaningful.
#[derive(Default)]
struct Scrollback {
    output: String,
    chars: usize,
    offset: u64,
}

impl Scrollback {
    fn push(&mut self, text: &str, keep: usize) {
        self.output.push_str(text);
        self.chars += text.chars().count();
        if self.chars > keep {
            let cut = self.chars - keep;
            let at = self.output.char_indices().nth(cut).map_or(self.output.len(), |(i, _)| i);
            self.output.drain(..at);
            self.chars = keep;
            self.offset += cut as u64;
        }
    }

    fn after(&self, after: u64) -> &str {
        let skip = after.saturating_sub(self.offset) as usize;
        if skip >= self.chars {
            return "";
        }
        self.output.char_indices().nth(skip).map_or("", |(i, _)| &self.output[i..])
    }
}

/// codecs.getincrementaldecoder("utf-8")("replace"): a character split across two reads is kept for the next.
#[derive(Default)]
struct Utf8Decoder {
    pending: Vec<u8>,
}

impl Utf8Decoder {
    fn decode(&mut self, data: &[u8]) -> String {
        self.pending.extend_from_slice(data);
        let mut out = String::new();
        let mut rest: &[u8] = &self.pending;
        loop {
            match std::str::from_utf8(rest) {
                Ok(text) => {
                    out.push_str(text);
                    rest = &[];
                    break;
                }
                Err(err) => {
                    let valid = err.valid_up_to();
                    out.push_str(std::str::from_utf8(&rest[..valid]).unwrap_or_default());
                    match err.error_len() {
                        Some(bad) => {
                            out.push('\u{FFFD}');
                            rest = &rest[valid + bad..];
                        }
                        None => {
                            rest = &rest[valid..];
                            break;
                        }
                    }
                }
            }
        }
        self.pending = rest.to_vec();
        out
    }
}

pub struct Terminal {
    pub id: String,
    pub owner: String,
    pub cwd: String,
    pub started: f64,
    name: Mutex<String>,
    fd: OwnedFd,
    pid: i32,
    process: Mutex<Child>,
    state: Mutex<Scrollback>,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

fn check(result: libc::c_int) -> io::Result<libc::c_int> {
    if result < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(result)
    }
}

fn set_size(fd: RawFd, rows: u16, cols: u16) -> io::Result<()> {
    let size = libc::winsize { ws_row: rows, ws_col: cols, ws_xpixel: 0, ws_ypixel: 0 };
    check(unsafe { libc::ioctl(fd, libc::TIOCSWINSZ, &size) }).map(drop)
}

fn wait_readable(fd: RawFd, events: libc::c_short, timeout_ms: libc::c_int) {
    let mut poll = libc::pollfd { fd, events, revents: 0 };
    unsafe { libc::poll(&mut poll, 1, timeout_ms) };
}

impl Terminal {
    pub fn start(cwd: &Path, owner: &str) -> io::Result<Arc<Terminal>> {
        let shell = std::env::var("SHELL").ok().filter(|s| !s.is_empty()).unwrap_or_else(|| "/bin/bash".into());
        Terminal::start_shell(cwd, owner, &shell)
    }

    fn start_shell(cwd: &Path, owner: &str, shell: &str) -> io::Result<Arc<Terminal>> {
        let (mut master, mut slave) = (0, 0);
        check(unsafe {
            libc::openpty(&mut master, &mut slave, std::ptr::null_mut(), std::ptr::null_mut::<libc::termios>() as _, std::ptr::null_mut::<libc::winsize>() as _)
        })?;
        let (master, slave) = unsafe { (OwnedFd::from_raw_fd(master), OwnedFd::from_raw_fd(slave)) };
        for fd in [master.as_raw_fd(), slave.as_raw_fd()] {
            check(unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) })?;
        }
        let flags = check(unsafe { libc::fcntl(master.as_raw_fd(), libc::F_GETFL) })?;
        check(unsafe { libc::fcntl(master.as_raw_fd(), libc::F_SETFL, flags | libc::O_NONBLOCK) })?;
        set_size(slave.as_raw_fd(), 30, 100)?;
        let mut command = Command::new(shell);
        command
            .arg("-i")
            .current_dir(cwd)
            .env("TERM", "xterm-256color")
            .env("COLORTERM", "truecolor")
            .stdin(Stdio::from(slave.try_clone()?))
            .stdout(Stdio::from(slave.try_clone()?))
            .stderr(Stdio::from(slave));
        // runs in the child after its stdio is the slave: a session of its own, with the PTY as its terminal
        unsafe {
            command.pre_exec(|| {
                check(libc::setsid())?;
                check(libc::ioctl(0, libc::TIOCSCTTY as _, 0))?;
                Ok(())
            });
        }
        let process = command.spawn()?;
        drop(command);
        let terminal = Arc::new(Terminal {
            id: crate::home::uuid4_hex(),
            owner: owner.to_string(),
            cwd: cwd.display().to_string(),
            started: crate::home::now(),
            name: Mutex::new(String::new()),
            fd: master,
            pid: process.id() as i32,
            process: Mutex::new(process),
            state: Mutex::new(Scrollback::default()),
        });
        let reader = terminal.clone();
        std::thread::Builder::new().name("freehand-terminal".into()).spawn(move || reader.read_loop())?;
        Ok(terminal)
    }

    fn read_loop(&self) {
        let fd = self.fd.as_raw_fd();
        let mut decoder = Utf8Decoder::default();
        let mut buf = vec![0u8; 16384];
        loop {
            wait_readable(fd, libc::POLLIN, -1);
            let n = unsafe { libc::read(fd, buf.as_mut_ptr().cast(), buf.len()) };
            if n < 0 {
                let err = io::Error::last_os_error();
                if matches!(err.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted) {
                    continue;
                }
                break;
            }
            if n == 0 {
                break;
            }
            let text = decoder.decode(&buf[..n as usize]);
            lock(&self.state).push(&text, KEEP_CHARS);
        }
        while self.exit().is_none() {
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    /// Popen.poll(): None while it runs, else its exit code, negative for the signal that ended it.
    fn exit(&self) -> Option<i32> {
        let status = lock(&self.process).try_wait().ok()??;
        status.code().or_else(|| status.signal().map(|s| -s))
    }

    pub fn running(&self) -> bool {
        self.exit().is_none()
    }

    pub fn name(&self) -> String {
        lock(&self.name).clone()
    }

    pub fn set_name(&self, name: &str) {
        *lock(&self.name) = name.to_string();
    }

    pub fn read(&self, after: u64) -> Value {
        let state = lock(&self.state);
        json!({"id": self.id, "cwd": self.cwd, "owner": self.owner, "started": self.started, "name": self.name(),
               "output": state.after(after), "reset": after < state.offset,
               "cursor": state.offset + state.chars as u64, "exit": self.exit()})
    }

    pub fn write(&self, text: &str) -> Result<(), String> {
        if !self.running() {
            return Err("This terminal has exited. Start a new terminal.".into());
        }
        let mut data = text.as_bytes();
        if data.len() > 65536 {
            return Err("Terminal input is limited to 64 KB.".into());
        }
        let deadline = Instant::now() + Duration::from_secs(2);
        while !data.is_empty() {
            if Instant::now() >= deadline {
                return Err("Terminal input is blocked; only part of the paste may have been accepted.".into());
            }
            let n = unsafe { libc::write(self.fd.as_raw_fd(), data.as_ptr().cast(), data.len()) };
            if n >= 0 {
                data = &data[n as usize..];
                continue;
            }
            match io::Error::last_os_error().kind() {
                io::ErrorKind::WouldBlock => wait_readable(self.fd.as_raw_fd(), libc::POLLOUT, 100),
                io::ErrorKind::Interrupted => {}
                _ => return Err("This terminal has closed.".into()),
            }
        }
        Ok(())
    }

    pub fn resize(&self, rows: i64, cols: i64) {
        if self.running() {
            let _ = set_size(self.fd.as_raw_fd(), rows.clamp(2, 200) as u16, cols.clamp(10, 500) as u16);
            unsafe { libc::killpg(self.pid, libc::SIGWINCH) };
        }
    }

    pub fn close(&self) {
        if !self.running() {
            return;
        }
        for signal in [libc::SIGHUP, libc::SIGKILL] {
            if unsafe { libc::killpg(self.pid, signal) } != 0 {
                return;
            }
            let deadline = Instant::now() + Duration::from_secs(2);
            while Instant::now() < deadline {
                if !self.running() {
                    return;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn wait_for(what: &str, mut done: impl FnMut() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while !done() {
            assert!(Instant::now() < deadline, "timed out waiting for {what}");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    #[test]
    fn a_shell_runs_in_the_folder_with_a_terminal_of_its_own() {
        let dir = std::env::temp_dir().join(format!("tokencode-term-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let term = Terminal::start_shell(&dir, "browser", "/bin/sh").unwrap();
        assert_eq!(term.id.len(), 32);
        term.set_name("build");
        let first = term.read(0);
        assert_eq!(
            first.as_object().unwrap().keys().collect::<Vec<_>>(),
            ["id", "cwd", "owner", "started", "name", "output", "reset", "cursor", "exit"]
        );
        assert_eq!((first["owner"].as_str(), first["name"].as_str(), &first["exit"]), (Some("browser"), Some("build"), &Value::Null));
        term.write("printf 'tty=%s term=%s %s/%s cols=%s\\n' \"$( (: </dev/tty) 2>/dev/null && echo yes)\" \"$TERM\" \"$COLORTERM\" \"$(pwd)\" \"$(stty size)\"\n").unwrap();
        let wanted = format!("tty=yes term=xterm-256color truecolor/{} cols=30 100", dir.canonicalize().unwrap().display());
        wait_for("the shell's answer", || term.read(0)["output"].as_str().unwrap().contains(&wanted));
        term.resize(1, 1000);
        term.write("stty size\n").unwrap();
        wait_for("the new size", || term.read(0)["output"].as_str().unwrap().contains("2 500"));
        let now = term.read(0);
        let cursor = now["cursor"].as_u64().unwrap();
        assert_eq!(cursor as usize, now["output"].as_str().unwrap().chars().count());
        assert_eq!(term.read(cursor)["output"], "");
        assert_eq!(term.read(cursor)["reset"], false);
        term.write("printf '\\303\\251t\\303\\251\\n'\n").unwrap();
        wait_for("UTF-8 output", || term.read(cursor)["output"].as_str().unwrap().contains("été"));
        assert_eq!(term.write(&"x".repeat(65537)), Err("Terminal input is limited to 64 KB.".to_string()));
        term.close();
        assert!(!term.running());
        assert!(term.read(0)["exit"].as_i64().is_some());
        assert_eq!(term.write("ls\n"), Err("This terminal has exited. Start a new terminal.".to_string()));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_shell_that_exits_reports_its_code() {
        let term = Terminal::start_shell(&std::env::temp_dir(), "o", "/bin/sh").unwrap();
        term.write("exit 7\n").unwrap();
        wait_for("the exit", || !term.running());
        assert_eq!(term.read(0)["exit"], 7);
    }

    #[test]
    fn the_scrollback_keeps_the_last_characters_and_counts_the_rest() {
        let mut s = Scrollback::default();
        s.push("héllo", 3);
        assert_eq!((s.output.as_str(), s.offset, s.chars), ("llo", 2, 3));
        s.push("wörld", 3);
        assert_eq!((s.output.as_str(), s.offset), ("rld", 7));
        assert_eq!(s.after(0), "rld");
        assert_eq!(s.after(8), "ld");
        assert_eq!(s.after(10), "");
        assert_eq!(s.after(99), "");
    }

    #[test]
    fn a_character_split_across_reads_is_decoded_whole() {
        let mut d = Utf8Decoder::default();
        let bytes = "说a".as_bytes();
        assert_eq!(d.decode(&bytes[..1]), "");
        assert_eq!(d.decode(&bytes[1..2]), "");
        assert_eq!(d.decode(&bytes[2..]), "说a");
        assert_eq!(d.decode(b"\xffb\xe8\xaf"), "\u{FFFD}b");
        assert_eq!(d.decode(b"c"), "\u{FFFD}c");
    }
}
