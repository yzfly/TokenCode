//! The terminal: raw input through termios, its size, a pipe that wakes the input loop (the agent's thread and
//! SIGWINCH write to it), and the keys parsed out of the bytes the terminal sends.

use std::io::Write;
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::time::Duration;

static WAKE_WRITE: AtomicI32 = AtomicI32::new(-1);
static RESIZED: AtomicBool = AtomicBool::new(false);

extern "C" fn on_winch(_: libc::c_int) {
    RESIZED.store(true, Ordering::SeqCst);
    wake();
}

/// Makes the input loop look again (async-signal-safe).
pub fn wake() {
    let fd = WAKE_WRITE.load(Ordering::SeqCst);
    if fd >= 0 {
        unsafe {
            libc::write(fd, b"x".as_ptr().cast(), 1);
        }
    }
}

pub fn take_resized() -> bool {
    RESIZED.swap(false, Ordering::SeqCst)
}

pub fn size() -> (usize, usize) {
    let mut ws: libc::winsize = unsafe { std::mem::zeroed() };
    let ok = unsafe { libc::ioctl(libc::STDOUT_FILENO, libc::TIOCGWINSZ, &mut ws) } == 0;
    if ok && ws.ws_col > 0 && ws.ws_row > 0 {
        (ws.ws_col as usize, ws.ws_row as usize)
    } else {
        (80, 24)
    }
}

pub fn is_tty() -> bool {
    unsafe { libc::isatty(libc::STDIN_FILENO) == 1 && libc::isatty(libc::STDOUT_FILENO) == 1 }
}

/// The terminal in raw mode for as long as this lives; bracketed paste on.
pub struct Raw {
    saved: libc::termios,
    wake_read: i32,
}

const ENTER_MODES: &str = "\x1b[?2004h";
const LEAVE_MODES: &str = "\x1b[?2004l\x1b[0m\x1b[?25h";

static SAVED: std::sync::Mutex<Option<libc::termios>> = std::sync::Mutex::new(None);

fn restore_saved() {
    if let Some(saved) = *SAVED.lock().unwrap_or_else(|e| e.into_inner()) {
        unsafe {
            libc::tcsetattr(libc::STDIN_FILENO, libc::TCSADRAIN, &saved);
        }
        let mut out = std::io::stdout();
        let _ = out.write_all(LEAVE_MODES.as_bytes());
        let _ = out.flush();
    }
}

impl Raw {
    pub fn enter() -> std::io::Result<Raw> {
        let mut saved: libc::termios = unsafe { std::mem::zeroed() };
        if unsafe { libc::tcgetattr(libc::STDIN_FILENO, &mut saved) } != 0 {
            return Err(std::io::Error::last_os_error());
        }
        *SAVED.lock().unwrap_or_else(|e| e.into_inner()) = Some(saved);
        let mut fds = [0i32; 2];
        if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
            return Err(std::io::Error::last_os_error());
        }
        for fd in fds {
            unsafe {
                libc::fcntl(fd, libc::F_SETFL, libc::O_NONBLOCK);
                libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC);
            }
        }
        WAKE_WRITE.store(fds[1], Ordering::SeqCst);
        unsafe {
            let mut action: libc::sigaction = std::mem::zeroed();
            action.sa_sigaction = on_winch as *const () as usize;
            action.sa_flags = libc::SA_RESTART;
            libc::sigemptyset(&mut action.sa_mask);
            libc::sigaction(libc::SIGWINCH, &action, std::ptr::null_mut());
        }
        let previous = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            restore_saved();
            previous(info);
        }));
        let raw = Raw { saved, wake_read: fds[0] };
        raw.resume();
        Ok(raw)
    }

    /// Raw again after the terminal was handed to someone else (an editor, a suspend).
    pub fn resume(&self) {
        let mut t = self.saved;
        t.c_iflag &= !(libc::BRKINT | libc::ICRNL | libc::INPCK | libc::ISTRIP | libc::IXON);
        t.c_lflag &= !(libc::ECHO | libc::ICANON | libc::IEXTEN | libc::ISIG);
        t.c_cc[libc::VMIN] = 1;
        t.c_cc[libc::VTIME] = 0;
        unsafe {
            libc::tcsetattr(libc::STDIN_FILENO, libc::TCSADRAIN, &t);
        }
        let mut out = std::io::stdout();
        let _ = out.write_all(ENTER_MODES.as_bytes());
        let _ = out.flush();
    }

    /// The terminal as it was, for a program that takes it over for a while.
    pub fn pause(&self) {
        unsafe {
            libc::tcsetattr(libc::STDIN_FILENO, libc::TCSADRAIN, &self.saved);
        }
        let mut out = std::io::stdout();
        let _ = out.write_all(LEAVE_MODES.as_bytes());
        let _ = out.flush();
    }

    /// Waits for input, a wake-up, or `timeout`; returns the bytes typed (empty for a wake-up or a timeout).
    pub fn read(&self, timeout: Option<Duration>) -> Vec<u8> {
        let mut fds = [
            libc::pollfd { fd: libc::STDIN_FILENO, events: libc::POLLIN, revents: 0 },
            libc::pollfd { fd: self.wake_read, events: libc::POLLIN, revents: 0 },
        ];
        let ms = timeout.map_or(-1, |t| t.as_millis().min(i32::MAX as u128) as i32);
        let n = unsafe { libc::poll(fds.as_mut_ptr(), 2, ms) };
        if n <= 0 {
            return vec![];
        }
        if fds[1].revents != 0 {
            let mut sink = [0u8; 256];
            while unsafe { libc::read(self.wake_read, sink.as_mut_ptr().cast(), sink.len()) } > 0 {}
        }
        let mut buf = vec![];
        if fds[0].revents & (libc::POLLIN | libc::POLLHUP) != 0 {
            let mut chunk = [0u8; 4096];
            let got = unsafe { libc::read(libc::STDIN_FILENO, chunk.as_mut_ptr().cast(), chunk.len()) };
            if got > 0 {
                buf.extend_from_slice(&chunk[..got as usize]);
            } else if got == 0 {
                buf.push(4);
            }
        }
        buf
    }
}

impl Drop for Raw {
    fn drop(&mut self) {
        self.pause();
        *SAVED.lock().unwrap_or_else(|e| e.into_inner()) = None;
        WAKE_WRITE.store(-1, Ordering::SeqCst);
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum Key {
    Char(char),
    Ctrl(char),
    Alt(char),
    Enter,
    /// Alt-, Shift- or Ctrl-Enter, Ctrl-J: a new line in the input.
    NewLine,
    Tab,
    BackTab,
    Backspace,
    AltBackspace,
    Delete,
    Esc,
    Up,
    Down,
    Left,
    Right,
    WordLeft,
    WordRight,
    Home,
    End,
    PageUp,
    PageDown,
    Paste(String),
}

/// Turns the terminal's bytes into keys; an escape sequence split across reads waits for the rest.
#[derive(Default)]
pub struct Keys {
    buf: Vec<u8>,
}

enum Parsed {
    Key(Key, usize),
    Skip(usize),
    Incomplete,
}

const PASTE_START: &[u8] = b"\x1b[200~";
const PASTE_END: &[u8] = b"\x1b[201~";

fn find(hay: &[u8], needle: &[u8]) -> Option<usize> {
    hay.windows(needle.len()).position(|w| w == needle)
}

fn csi_key(params: &[u8], fin: u8) -> Option<Key> {
    let params = String::from_utf8_lossy(params);
    let nums: Vec<u32> = params.split(';').map(|p| p.parse().unwrap_or(0)).collect();
    let modifier = nums.get(1).copied().unwrap_or(1);
    let alt_or_ctrl = matches!(modifier, 3 | 5 | 7);
    Some(match (fin, nums.first().copied().unwrap_or(0)) {
        (b'A', _) => Key::Up,
        (b'B', _) => Key::Down,
        (b'C', _) if alt_or_ctrl => Key::WordRight,
        (b'D', _) if alt_or_ctrl => Key::WordLeft,
        (b'C', _) => Key::Right,
        (b'D', _) => Key::Left,
        (b'H', _) => Key::Home,
        (b'F', _) => Key::End,
        (b'Z', _) => Key::BackTab,
        (b'u', 13) => Key::NewLine,
        (b'~', 1 | 7) => Key::Home,
        (b'~', 4 | 8) => Key::End,
        (b'~', 3) => Key::Delete,
        (b'~', 5) => Key::PageUp,
        (b'~', 6) => Key::PageDown,
        (b'~', 27) if nums.get(2) == Some(&13) => Key::NewLine,
        _ => return None,
    })
}

impl Keys {
    pub fn feed(&mut self, bytes: &[u8]) {
        self.buf.extend_from_slice(bytes);
    }

    pub fn pending(&self) -> bool {
        !self.buf.is_empty()
    }

    /// The next key, if the bytes hold a whole one. `flush`: no more bytes are coming soon, so a lone Esc is Esc.
    pub fn next(&mut self, flush: bool) -> Option<Key> {
        loop {
            if self.buf.is_empty() {
                return None;
            }
            match self.parse(flush) {
                Parsed::Key(key, n) => {
                    self.buf.drain(..n);
                    return Some(key);
                }
                Parsed::Skip(n) => {
                    self.buf.drain(..n);
                }
                Parsed::Incomplete => return None,
            }
        }
    }

    fn parse(&self, flush: bool) -> Parsed {
        let b = &self.buf;
        if b.starts_with(PASTE_START) {
            return match find(&b[PASTE_START.len()..], PASTE_END) {
                Some(end) => {
                    let text = String::from_utf8_lossy(&b[PASTE_START.len()..PASTE_START.len() + end]).into_owned();
                    Parsed::Key(Key::Paste(text), PASTE_START.len() + end + PASTE_END.len())
                }
                None => Parsed::Incomplete,
            };
        }
        match b[0] {
            0x1b => self.escape(flush),
            b'\r' => Parsed::Key(Key::Enter, 1),
            b'\n' => Parsed::Key(Key::NewLine, 1),
            b'\t' => Parsed::Key(Key::Tab, 1),
            0x7f | 0x08 => Parsed::Key(Key::Backspace, 1),
            c @ 0x01..=0x1a => Parsed::Key(Key::Ctrl((b'a' + c - 1) as char), 1),
            0x00 | 0x1c..=0x1f => Parsed::Skip(1),
            _ => match utf8_char(b) {
                Some((ch, n)) => Parsed::Key(Key::Char(ch), n),
                None if b.len() < 4 && !flush => Parsed::Incomplete,
                None => Parsed::Skip(1),
            },
        }
    }

    fn escape(&self, flush: bool) -> Parsed {
        let b = &self.buf;
        if b.len() == 1 {
            return if flush { Parsed::Key(Key::Esc, 1) } else { Parsed::Incomplete };
        }
        match b[1] {
            b'[' => {
                let mut i = 2;
                while i < b.len() && (0x30..=0x3f).contains(&b[i]) {
                    i += 1;
                }
                while i < b.len() && (0x20..=0x2f).contains(&b[i]) {
                    i += 1;
                }
                if i >= b.len() {
                    return if flush { Parsed::Skip(b.len()) } else { Parsed::Incomplete };
                }
                match csi_key(&b[2..i], b[i]) {
                    Some(key) => Parsed::Key(key, i + 1),
                    None => Parsed::Skip(i + 1),
                }
            }
            b'O' => match b.get(2) {
                None if !flush => Parsed::Incomplete,
                Some(c) => match csi_key(b"", *c) {
                    Some(key) => Parsed::Key(key, 3),
                    None => Parsed::Skip(3),
                },
                None => Parsed::Skip(2),
            },
            b']' => {
                // A terminal's reply (OSC): up to BEL or ST, never a key.
                match b.iter().position(|&c| c == 0x07).or_else(|| find(b, b"\x1b\\").map(|p| p + 1)) {
                    Some(end) => Parsed::Skip(end + 1),
                    None if flush => Parsed::Skip(b.len()),
                    None => Parsed::Incomplete,
                }
            }
            b'\r' | b'\n' => Parsed::Key(Key::NewLine, 2),
            0x7f | 0x08 => Parsed::Key(Key::AltBackspace, 2),
            0x1b => Parsed::Key(Key::Esc, 1),
            c if c.is_ascii_graphic() => Parsed::Key(
                match c {
                    b'b' => Key::WordLeft,
                    b'f' => Key::WordRight,
                    _ => Key::Alt(c as char),
                },
                2,
            ),
            _ => Parsed::Key(Key::Esc, 1),
        }
    }
}

fn utf8_char(b: &[u8]) -> Option<(char, usize)> {
    let n = match b[0] {
        0x00..=0x7f => 1,
        0xc0..=0xdf => 2,
        0xe0..=0xef => 3,
        0xf0..=0xf7 => 4,
        _ => return None,
    };
    let s = std::str::from_utf8(b.get(..n)?).ok()?;
    s.chars().next().map(|c| (c, n))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn keys(bytes: &[u8]) -> Vec<Key> {
        let mut k = Keys::default();
        k.feed(bytes);
        std::iter::from_fn(|| k.next(true)).collect()
    }

    #[test]
    fn sequences_become_keys() {
        assert_eq!(keys(b"a\r"), vec![Key::Char('a'), Key::Enter]);
        assert_eq!(keys(b"\x1b[A\x1b[1;5C\x1b[3~"), vec![Key::Up, Key::WordRight, Key::Delete]);
        assert_eq!(keys(b"\x1b\r\x1b[13;2u"), vec![Key::NewLine, Key::NewLine]);
        assert_eq!(keys(b"\x03\x04"), vec![Key::Ctrl('c'), Key::Ctrl('d')]);
        assert_eq!(keys("中".as_bytes()), vec![Key::Char('中')]);
        assert_eq!(keys(b"\x1b[200~a\nb\x1b[201~"), vec![Key::Paste("a\nb".into())]);
        assert_eq!(keys(b"\x1b]11;rgb:0/0/0\x07x"), vec![Key::Char('x')]);
    }

    #[test]
    fn a_split_sequence_waits_and_a_lone_escape_is_esc() {
        let mut k = Keys::default();
        k.feed(b"\x1b");
        assert_eq!(k.next(false), None);
        k.feed(b"[B");
        assert_eq!(k.next(false), Some(Key::Down));
        k.feed(b"\x1b");
        assert_eq!(k.next(true), Some(Key::Esc));
        k.feed(&"中".as_bytes()[..2]);
        assert_eq!(k.next(false), None);
        k.feed(&"中".as_bytes()[2..]);
        assert_eq!(k.next(false), Some(Key::Char('中')));
    }
}
