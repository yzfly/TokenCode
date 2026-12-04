//! The interactive session's loop on the interface thread: keys in, the agent's events in, frames out. The agent
//! runs on its own thread (worker.rs), so the input stays live while a turn runs.

use super::editor::Editor;
use super::inputs::{FileIndex, History};
use super::screen::Screen;
use super::style::{self, accent, dim, faint, span, Line, Role, Style};
use super::term::{self, Key, Keys, Raw};
use super::thread::{duration, kfmt, Thread};
use super::width::{fit, pad, width};
use super::worker::{Cmd, Ev, Worker};
use crate::config::{number, truthy, Config};
use serde_json::{Map, Value};
use std::path::PathBuf;
use std::time::{Duration, Instant};

pub const SHORTCUTS: [(&str, &str); 16] = [
    ("/", "commands"),
    ("@", "mention a file"),
    ("!", "shell command"),
    ("enter", "send"),
    ("alt+enter", "new line"),
    ("↑ ↓", "history"),
    ("ctrl+r", "search history"),
    ("ctrl+g", "edit in $EDITOR"),
    ("alt+p", "switch model"),
    ("esc", "stop the model"),
    ("ctrl+o", "command output"),
    ("ctrl+l", "redraw"),
    ("ctrl+z", "suspend"),
    ("ctrl+c", "clear, or stop"),
    ("ctrl+d", "quit"),
    ("\\ enter", "new line"),
];
const MENU_ROWS: usize = 8;
const INPUT_ROWS: usize = 10;
const TAIL_LINES: usize = 4;
const FRAME: Duration = Duration::from_millis(80);
const BAR_CELLS: usize = 16;

/// What a picker does with the row picked.
#[derive(Clone)]
pub enum Pick {
    Model(Vec<String>),
    Effort,
    Thinking,
    Resume(Vec<PathBuf>),
    History(Vec<String>),
}

pub struct Picker {
    pub title: String,
    pub subtitle: String,
    pub rows: Vec<(String, String)>,
    pub at: usize,
    pub filter: String,
    pub filterable: bool,
    /// Text typed that matches no row can be picked as it is (a model the list does not have).
    pub typed: Option<String>,
    pub action: Pick,
}

impl Picker {
    pub fn shown(&self) -> Vec<usize> {
        let q = self.filter.to_lowercase();
        (0..self.rows.len()).filter(|&i| q.is_empty() || self.rows[i].0.to_lowercase().contains(&q) || self.rows[i].1.to_lowercase().contains(&q)).collect()
    }
}

pub enum Choice {
    Row(usize),
    Typed(String),
}

pub struct App {
    pub raw: Raw,
    keys: Keys,
    screen: Screen,
    pub thread: Thread,
    pub editor: Editor,
    history: History,
    pub files: FileIndex,
    pub worker: Worker,
    pub cwd: PathBuf,
    pub dir: PathBuf,
    pub cfg: Config,
    pub meta: Map<String, Value>,
    pub overrides: Map<String, Value>,
    pub busy: bool,
    stopping: bool,
    turn_t0: Instant,
    pub queued: Vec<String>,
    pub menu: Vec<(String, String, String)>,
    menu_at: usize,
    menu_closed: bool,
    help: bool,
    flash: Option<(String, Instant)>,
    pub picker: Option<Picker>,
    pub pastes: Vec<String>,
    last_esc: Option<Instant>,
    last_ctrl_c: Option<Instant>,
    last_ctrl_d: Option<Instant>,
    pub quit: bool,
    quit_after_turn: bool,
    pub width: usize,
    pub height: usize,
    /// A message to send once the session is open (`tokencode "task"`).
    pub first: Option<String>,
    pub opened: bool,
    pub resumed: bool,
    pub commands: Vec<(String, String)>,
    /// --model and --effort given for a resumed session: over its own config, for this run.
    pub resume_overrides: Map<String, Value>,
}

fn now_flash(text: &str, secs: f64) -> Option<(String, Instant)> {
    Some((text.to_string(), Instant::now() + Duration::from_secs_f64(secs)))
}

fn paste_lines(data: &str) -> usize {
    data.trim_end_matches('\n').matches('\n').count() + 1
}

impl App {
    pub fn new(raw: Raw, cwd: PathBuf, dir: PathBuf, overrides: Map<String, Value>, first: Option<String>) -> App {
        let (width, height) = term::size();
        let settings = crate::settings::load_settings();
        let thinking = settings.get("show_thinking").and_then(Value::as_str).and_then(super::thread::Thinking::parse).unwrap_or(super::thread::Thinking::Titles);
        let history = History::new(&cwd);
        let editor = Editor::with_history(history.load());
        let worker = Worker::start(cwd.clone());
        worker.send(Cmd::Open(dir.clone()));
        App {
            raw,
            keys: Keys::default(),
            screen: Screen::default(),
            thread: Thread::new(width, thinking, cwd.clone()),
            editor,
            history,
            files: FileIndex::new(&cwd),
            worker,
            cwd,
            dir,
            cfg: Config::defaults(),
            meta: Map::new(),
            overrides,
            busy: false,
            stopping: false,
            turn_t0: Instant::now(),
            queued: vec![],
            menu: vec![],
            menu_at: 0,
            menu_closed: false,
            help: false,
            flash: None,
            picker: None,
            pastes: vec![],
            last_esc: None,
            last_ctrl_c: None,
            last_ctrl_d: None,
            quit: false,
            quit_after_turn: false,
            width,
            height,
            first,
            opened: false,
            resumed: false,
            commands: vec![],
            resume_overrides: Map::new(),
        }
    }

    pub fn run(&mut self) -> i32 {
        loop {
            while let Ok(ev) = self.worker.rx.try_recv() {
                self.on_event(ev);
            }
            if self.quit && !self.busy {
                break;
            }
            self.paint();
            let timeout = if self.busy || self.flash.is_some() { Some(FRAME) } else { None };
            let bytes = self.raw.read(timeout);
            if term::take_resized() {
                let (w, h) = term::size();
                self.width = w;
                self.height = h;
                self.thread.width = w;
            }
            if self.flash.as_ref().is_some_and(|(_, until)| Instant::now() > *until) {
                self.flash = None;
            }
            self.keys.feed(&bytes);
            self.drain_keys(false);
            if self.keys.pending() {
                let more = self.raw.read(Some(Duration::from_millis(30)));
                self.keys.feed(&more);
                self.drain_keys(more.is_empty());
            }
        }
        self.finish()
    }

    fn drain_keys(&mut self, flush: bool) {
        while let Some(key) = self.keys.next(flush) {
            if self.picker.is_some() {
                self.picker_key(key);
            } else {
                self.key(key);
            }
        }
    }

    fn finish(&mut self) -> i32 {
        self.thread.close_line();
        let commit = std::mem::take(&mut self.thread.out);
        self.screen.paint(&commit, &[], None);
        self.screen.clear();
        self.worker.stop();
        let m = &self.meta;
        let get = |k: &str| m.get(k).and_then(number).unwrap_or(0.0);
        let mut parts = vec!["Session saved".to_string()];
        if get("input_tokens") > 0.0 {
            parts.push(format!("{} in · {} out", kfmt(get("input_tokens")), kfmt(get("output_tokens"))));
        }
        if let Some(cost) = self.cost_text(false) {
            parts.push(cost);
        }
        let id = self.dir.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        parts.push(format!("tokencode -c resumes it here (or --resume {id})"));
        println!("\r\n{}\r", style::ansi(&Line::text(parts.join(" · "), dim())));
        0
    }

    // ---- the agent's events --------------------------------------------------------------------------------- //
    fn on_event(&mut self, ev: Ev) {
        match ev {
            Ev::Opened { dir, resumed, cfg, meta, items } => {
                self.dir = dir;
                self.cfg = Config(cfg);
                let kept = std::mem::take(&mut self.resume_overrides);
                self.cfg.update(&kept);
                self.meta = meta;
                self.resumed = resumed && items > 0;
                self.opened = true;
                self.thread.server = super::host_of(self.cfg.text("api_base").unwrap_or_default());
                if let Some(w) = self.cfg.text("workdir") {
                    self.thread.workdir = PathBuf::from(w);
                }
                self.refresh_commands();
                super::start_screen(self);
                if let Some(first) = self.first.take() {
                    self.submit(first);
                }
            }
            Ev::OpenFailed(problem) => {
                self.thread.notice(&problem, Style::role(Role::Err));
                self.quit = true;
            }
            Ev::Observed(kind, data) => {
                if kind == "delivered" && !self.queued.is_empty() {
                    self.queued.remove(0);
                }
                if matches!(kind.as_str(), "model_call" | "tool_end") {
                    self.reload_meta();
                }
                self.thread.event(&kind, &data);
            }
            Ev::Meta(meta) => self.meta = meta,
            Ev::TurnEnd { status, summary, elapsed } => self.turn_end(&status, &summary, elapsed),
            Ev::Followup(text) => {
                self.queued.clear();
                self.busy = true;
                self.thread.user(&text);
            }
            Ev::Returned(texts) => {
                self.queued.clear();
                let shown: Vec<String> = texts.iter().map(|t| t.lines().next().unwrap_or_default().chars().take(60).collect()).collect();
                self.thread.say(&format!("Not sent: {} · back in the input", shown.join(" / ")), dim());
                let typed = self.editor.text.clone();
                let mut joined = texts.join("\n\n");
                let at = joined.len();
                if !typed.trim().is_empty() {
                    joined.push_str("\n\n");
                    joined.push_str(&typed);
                }
                self.editor.set(&joined);
                self.editor.cursor = at;
            }
        }
    }

    fn reload_meta(&mut self) {
        if let Some(Value::Object(m)) = crate::home::read_json(&self.dir.join(".state").join("meta.json")) {
            self.meta = m;
        }
    }

    fn turn_end(&mut self, status: &str, summary: &str, elapsed: f64) {
        self.reload_meta();
        match status {
            "replied" | "done" => {
                self.thread.close_turn(span("✓", Style::role(Role::Ok)), &format!("Worked for {}", duration(elapsed)), dim());
            }
            "interrupted" => self.thread.interrupted(),
            "context_full" => self.thread.close_turn(
                span("✗", Style::role(Role::Err)),
                &format!("The conversation no longer fits: {summary}. /context opens the transcript so you can cut it down, /new starts a fresh session, /model can switch to a model with a larger window."),
                Style::role(Role::Err),
            ),
            _ => {
                let text = if summary.is_empty() { status.to_string() } else { format!("{status}: {summary}") };
                self.thread.close_turn(span("✗", Style::role(Role::Err)), &text, Style::role(Role::Err));
            }
        }
        if !matches!(status, "replied" | "done") || self.worker.inbox.lock().map_or(true, |i| i.is_empty()) {
            self.busy = false;
            self.stopping = false;
        }
        if elapsed >= 30.0 && crate::settings::load_settings().get("notify").and_then(Value::as_str) != Some("off") {
            print!("\x07");
        }
        let window = self.cfg.number("context_window").unwrap_or(0.0);
        let used = self.meta.get("last_context_tokens").and_then(number).unwrap_or(0.0);
        if window > 0.0 && used >= 0.85 * window && status != "context_full" {
            self.thread.notice(
                &format!("The context is {:.0}% full. The model sees this too and can trim its transcript; /context lets you do it.", 100.0 * used / window),
                Style::role(Role::Warn),
            );
        }
        if self.quit_after_turn {
            self.quit = true;
        }
    }

    // ---- sending -------------------------------------------------------------------------------------------- //
    pub fn submit(&mut self, text: String) {
        let stripped = text.trim().to_string();
        if stripped.is_empty() {
            return;
        }
        let literal = text.starts_with(char::is_whitespace);
        if !literal && stripped.starts_with('!') {
            self.shell(&stripped);
            return;
        }
        if !literal && stripped.starts_with('/') {
            if let Some(()) = super::commands::run(self, &stripped) {
                return;
            }
        }
        let expanded = self.expand_pastes(&text);
        let model_text = super::commands::user_command(self, &stripped).unwrap_or(expanded);
        if self.busy {
            self.queued.push(stripped);
            self.worker.queue(&model_text);
            return;
        }
        if let Some(problem) = crate::settings::credentials_problem(&self.cfg) {
            self.thread.notice(&format!("{problem}\nYour message is back in the input: run `tokencode login` in another terminal, then Enter sends it."), Style::role(Role::Warn));
            self.editor.set(&text);
            return;
        }
        self.thread.user(&stripped);
        self.start_turn(model_text);
    }

    fn start_turn(&mut self, text: String) {
        self.busy = true;
        self.stopping = false;
        self.turn_t0 = Instant::now();
        self.thread.stream_chars = 0;
        self.pastes.clear();
        self.worker.send(Cmd::Turn(text));
    }

    fn expand_pastes(&self, text: &str) -> String {
        let mut out = text.to_string();
        for (i, body) in self.pastes.iter().enumerate() {
            out = out.replace(&format!("[Pasted text #{} +{} lines]", i + 1, paste_lines(body)), body);
        }
        out
    }

    fn shell(&mut self, text: &str) {
        let share = !text.starts_with("!!");
        let command = text.trim_start_matches('!').trim().to_string();
        if command.is_empty() {
            return;
        }
        let limit = self.cfg.number("tool_output_max_chars").unwrap_or(40000.0) as usize;
        self.flash = now_flash(&format!("Running {}", fit(&command, 48)), 600.0);
        self.paint();
        let (rc, output) = super::inputs::run_shell(&command, &self.cwd, limit);
        self.flash = None;
        self.thread.close_line();
        self.thread.lines(vec![Line::new(), Line::from(vec![span(" ! ", Style::role(Role::Warn).bold()), span(command.clone(), Style::role(Role::Warn))])]);
        let keep = self.height.saturating_sub(12).max(20);
        let mut lines: Vec<&str> = output.trim_end_matches('\n').lines().collect();
        if lines.len() > keep {
            let n = lines.len() - keep;
            lines = lines.split_off(n);
            self.thread.say(&format!("… {n} earlier lines"), faint());
        }
        let room = self.width.saturating_sub(8);
        let body: Vec<Line> = lines.iter().map(|l| Line::text(format!("     {}", fit(&super::thread::plain_line(l), room)), dim())).collect();
        self.thread.lines(body);
        if rc != 0 {
            self.thread.say(&format!("  exit {rc}"), Style::role(Role::Err));
        }
        if !share {
            return;
        }
        let shared = format!("I ran this command myself:\n$ {command}\n{}\n[exit {rc}]", output.trim_end());
        if self.busy {
            self.worker.queue(&shared);
        } else {
            self.worker.send(Cmd::Share(shared));
        }
        let later = if self.busy { "at its next step" } else { "with your next message" };
        self.thread.say(&format!("The model will see this output {later} (!! runs without sharing)."), dim());
    }

    pub fn interrupt(&mut self) {
        if self.busy && !self.stopping {
            self.stopping = true;
            self.worker.interrupt();
        }
    }

    pub fn stop_and_quit(&mut self) {
        self.interrupt();
        self.quit_after_turn = true;
    }

    pub fn set_flash(&mut self, text: &str, secs: f64) {
        self.flash = now_flash(text, secs);
    }

    pub fn refresh_commands(&mut self) {
        self.commands = super::commands::menu(self);
    }

    // ---- keys ------------------------------------------------------------------------------------------------ //
    fn input_cells(&self) -> usize {
        self.width.saturating_sub(8).max(10)
    }

    fn menu_visible(&self) -> bool {
        !self.menu.is_empty() && !self.menu_closed
    }

    fn text_changed(&mut self) {
        self.menu_closed = false;
        self.help = false;
        self.menu_at = 0;
        self.menu = self.suggest();
    }

    fn suggest(&mut self) -> Vec<(String, String, String)> {
        let before = self.editor.before_cursor().to_string();
        if before.starts_with('/') && !before.contains(' ') && !before.contains('\n') {
            let starts = self.commands.iter().filter(|(c, _)| c.starts_with(&before));
            let inside = self.commands.iter().filter(|(c, _)| before.len() > 1 && !c.starts_with(&before) && c[1..].contains(&before[1..]));
            return starts.chain(inside).map(|(c, d)| (c.clone(), c.clone(), d.clone())).collect();
        }
        let word = if before.ends_with(char::is_whitespace) { "" } else { before.rsplit(char::is_whitespace).next().unwrap_or_default() };
        if let Some(query) = word.strip_prefix('@') {
            return self
                .files
                .matches(query, 30)
                .into_iter()
                .map(|p| {
                    let folder = p.ends_with('/');
                    (format!("@{p}{}", if folder { "" } else { " " }), p, if folder { "folder".into() } else { String::new() })
                })
                .collect();
        }
        vec![]
    }

    /// The suggestion marked goes in place of what it completes; returns it.
    fn accept_menu(&mut self) -> String {
        let insert = self.menu[self.menu_at].0.clone();
        let before = self.editor.before_cursor().to_string();
        let token = if insert.starts_with('/') { before.len() } else { before.rsplit(char::is_whitespace).next().unwrap_or_default().len() };
        let start = self.editor.cursor - token;
        self.editor.cut(start, self.editor.cursor);
        self.editor.insert(&insert);
        self.text_changed();
        self.menu_closed = !insert.ends_with('/');
        insert
    }

    fn send_input(&mut self) {
        let text = self.editor.take();
        if !text.trim().is_empty() {
            let kept = self.expand_pastes(&text);
            self.editor.remember(&kept);
            self.history.store(&kept);
        }
        self.text_changed();
        self.submit(text);
    }

    fn placeholder_at(&self, before: bool) -> Option<(usize, usize)> {
        let text = &self.editor.text;
        let pos = self.editor.cursor;
        let mut from = 0;
        while let Some(i) = text[from..].find("[Pasted text #") {
            let start = from + i;
            let end = text[start..].find(']').map(|j| start + j + 1)?;
            if (before && start < pos && pos <= end) || (!before && start <= pos && pos < end) {
                return Some((start, end));
            }
            from = end;
        }
        None
    }

    fn key(&mut self, key: Key) {
        let editing = !matches!(key, Key::Esc | Key::Ctrl('c') | Key::Ctrl('d'));
        if editing {
            self.last_esc = None;
        }
        match key {
            Key::Enter if self.menu_visible() => {
                let insert = self.menu[self.menu_at].0.clone();
                if insert.starts_with('/') {
                    if super::commands::NEEDS_ARG.contains(&insert.as_str()) {
                        self.accept_menu();
                        self.editor.insert(" ");
                        self.text_changed();
                        return;
                    }
                    self.accept_menu();
                    self.send_input();
                } else {
                    self.accept_menu();
                }
            }
            Key::Enter => {
                if self.editor.before_cursor().ends_with('\\') {
                    self.editor.backspace();
                    self.editor.insert("\n");
                } else {
                    self.send_input();
                }
            }
            Key::Tab if self.menu_visible() => {
                self.accept_menu();
            }
            Key::Tab => {}
            Key::NewLine => {
                self.editor.insert("\n");
                self.text_changed();
            }
            Key::Up if self.menu_visible() => self.menu_at = (self.menu_at + self.menu.len() - 1) % self.menu.len(),
            Key::Down if self.menu_visible() => self.menu_at = (self.menu_at + 1) % self.menu.len(),
            Key::Ctrl('p') if self.menu_visible() => self.menu_at = (self.menu_at + self.menu.len() - 1) % self.menu.len(),
            Key::Ctrl('n') if self.menu_visible() => self.menu_at = (self.menu_at + 1) % self.menu.len(),
            Key::Up if self.editor.text.is_empty() && self.busy && !self.queued.is_empty() => {
                let last = self.queued.last().cloned().unwrap_or_default();
                let sent = self.expand_pastes(&last);
                let sent = super::commands::user_command(self, &last).unwrap_or(sent);
                if self.worker.unqueue(&sent) {
                    self.queued.pop();
                    self.editor.set(&last);
                } else {
                    self.set_flash("The model has read it already", 2.0);
                }
            }
            Key::Up | Key::Ctrl('p') => {
                let cells = self.input_cells();
                if !self.editor.vertical(false, cells) {
                    self.editor.history_prev();
                }
            }
            Key::Down | Key::Ctrl('n') => {
                let cells = self.input_cells();
                if !self.editor.vertical(true, cells) {
                    self.editor.history_next();
                }
            }
            Key::Left | Key::Ctrl('b') => self.editor.left(),
            Key::Right | Key::Ctrl('f') => self.editor.right(),
            Key::WordLeft => self.editor.word_left(),
            Key::WordRight => self.editor.word_right(),
            Key::Home | Key::Ctrl('a') => self.editor.home(),
            Key::End | Key::Ctrl('e') => self.editor.end(),
            Key::Backspace | Key::Ctrl('h') => {
                match self.placeholder_at(true) {
                    Some((s, e)) => self.editor.cut(s, e),
                    None => self.editor.backspace(),
                }
                self.text_changed();
            }
            Key::Delete => {
                match self.placeholder_at(false) {
                    Some((s, e)) => self.editor.cut(s, e),
                    None => self.editor.delete(),
                }
                self.text_changed();
            }
            Key::AltBackspace | Key::Ctrl('w') => {
                self.editor.delete_word_before();
                self.text_changed();
            }
            Key::Ctrl('k') => {
                self.editor.kill_to_end();
                self.text_changed();
            }
            Key::Ctrl('u') => {
                self.editor.kill_to_start();
                self.text_changed();
            }
            Key::Esc => self.escape(),
            Key::Ctrl('c') => {
                if self.busy {
                    self.interrupt();
                } else if !self.editor.text.is_empty() {
                    self.clear_input();
                } else if self.last_ctrl_c.is_some_and(|t| t.elapsed() < Duration::from_millis(1500)) {
                    self.quit = true;
                } else {
                    self.last_ctrl_c = Some(Instant::now());
                    self.set_flash("Press Ctrl-C again to quit", 1.5);
                }
            }
            Key::Ctrl('d') => {
                if !self.editor.text.is_empty() {
                    self.editor.delete();
                    self.text_changed();
                } else if self.busy && !self.last_ctrl_d.is_some_and(|t| t.elapsed() < Duration::from_secs(3)) {
                    self.last_ctrl_d = Some(Instant::now());
                    self.set_flash("The model is working: Esc stops the turn; Ctrl-D again stops it and quits", 3.0);
                } else if self.busy {
                    self.stop_and_quit();
                } else {
                    self.quit = true;
                }
            }
            Key::Ctrl('l') => {
                print!("\x1b[2J\x1b[H");
                self.screen = Screen::default();
            }
            Key::Ctrl('o') => self.thread.expand_last(),
            Key::Ctrl('g') => self.edit_in_editor(),
            Key::Ctrl('z') => self.suspend(),
            Key::Ctrl('r') => {
                let sent: Vec<String> = {
                    let mut seen = std::collections::HashSet::new();
                    self.editor.history().iter().rev().filter(|t| seen.insert((*t).clone())).cloned().collect()
                };
                if sent.is_empty() {
                    self.set_flash("Nothing sent yet", 1.5);
                } else {
                    let rows = sent
                        .iter()
                        .map(|t| {
                            let n = t.lines().count();
                            (t.lines().next().unwrap_or_default().chars().take(200).collect(), if n > 1 { format!("+{} lines", n - 1) } else { String::new() })
                        })
                        .collect();
                    self.open_picker("Search what you sent", "Type to filter · Enter puts it in the input", rows, 0, true, Pick::History(sent));
                }
            }
            Key::Alt('p') | Key::Alt('P') => {
                if self.busy {
                    self.set_flash("Alt-P switches the model once it is done (esc stops it)", 2.0);
                } else {
                    super::commands::model_picker(self);
                }
            }
            Key::Char('?') if self.editor.text.is_empty() => self.help = !self.help,
            Key::Char(c) => {
                self.editor.insert(&c.to_string());
                self.text_changed();
            }
            Key::Paste(data) => {
                let data = data.replace("\r\n", "\n").replace('\r', "\n");
                let lines = paste_lines(&data);
                if data.len() > 1500 || lines > 20 {
                    self.pastes.push(data);
                    let token = format!("[Pasted text #{} +{lines} lines] ", self.pastes.len());
                    self.editor.insert(&token);
                } else {
                    self.editor.insert(&data);
                }
                self.text_changed();
            }
            _ => {}
        }
    }

    fn escape(&mut self) {
        if self.menu_visible() {
            self.menu_closed = true;
        } else if self.help {
            self.help = false;
        } else if self.busy {
            self.interrupt();
        } else if self.last_esc.is_some_and(|t| t.elapsed() < Duration::from_secs(1)) {
            self.last_esc = None;
            if self.editor.text.is_empty() {
                self.set_flash("Rewinding the conversation is not part of tokencode yet", 2.5);
            } else {
                self.clear_input();
            }
        } else {
            self.last_esc = Some(Instant::now());
            let what = if self.editor.text.is_empty() { "Esc again to rewind" } else { "Esc again to clear the input" };
            self.set_flash(what, 1.0);
        }
    }

    fn clear_input(&mut self) {
        let text = self.editor.take();
        self.editor.remember(&text);
        self.text_changed();
        self.set_flash("Cleared · ↑ brings it back", 2.0);
    }

    /// Hands the terminal to another program for a while (an editor), and takes it back.
    pub fn hand_over<T>(&mut self, work: impl FnOnce() -> T) -> T {
        self.screen.clear();
        self.raw.pause();
        let result = work();
        self.raw.resume();
        self.screen = Screen::default();
        result
    }

    fn edit_in_editor(&mut self) {
        let path = std::env::temp_dir().join(format!("tokencode-message-{}.md", std::process::id()));
        if std::fs::write(&path, &self.editor.text).is_err() {
            return;
        }
        let editor = std::env::var("VISUAL").or_else(|_| std::env::var("EDITOR")).unwrap_or_else(|_| "vi".into());
        let status = self.hand_over(|| std::process::Command::new("sh").arg("-c").arg(format!("{editor} \"$1\"")).arg("sh").arg(&path).status());
        match status {
            Ok(s) if s.success() => {
                if let Ok(text) = std::fs::read_to_string(&path) {
                    self.editor.set(text.trim_end_matches('\n'));
                    self.text_changed();
                }
            }
            _ => self.set_flash(&format!("{editor} did not save the message"), 3.0),
        }
        let _ = std::fs::remove_file(&path);
    }

    fn suspend(&mut self) {
        self.hand_over(|| unsafe {
            libc::kill(0, libc::SIGTSTP);
        });
    }

    // ---- pickers --------------------------------------------------------------------------------------------- //
    pub fn open_picker(&mut self, title: &str, subtitle: &str, rows: Vec<(String, String)>, at: usize, filterable: bool, action: Pick) {
        self.picker = Some(Picker { title: title.into(), subtitle: subtitle.into(), rows, at, filter: String::new(), filterable, typed: None, action });
    }

    fn picker_key(&mut self, key: Key) {
        let Some(p) = self.picker.as_mut() else { return };
        let shown = p.shown();
        let pos = shown.iter().position(|&i| i == p.at).unwrap_or(0);
        match key {
            Key::Esc | Key::Ctrl('c') => self.picker = None,
            Key::Up | Key::Ctrl('p') if !shown.is_empty() => p.at = shown[(pos + shown.len() - 1) % shown.len()],
            Key::Down | Key::Ctrl('n') | Key::Tab if !shown.is_empty() => p.at = shown[(pos + 1) % shown.len()],
            Key::Enter => {
                let choice = if shown.contains(&p.at) {
                    Some(Choice::Row(p.at))
                } else if p.typed.is_some() && !p.filter.trim().is_empty() {
                    Some(Choice::Typed(p.filter.trim().to_string()))
                } else {
                    None
                };
                if let Some(choice) = choice {
                    let picker = self.picker.take();
                    if let Some(picker) = picker {
                        super::commands::picked(self, picker, choice);
                    }
                }
            }
            Key::Backspace if p.filterable => {
                p.filter.pop();
                let shown = p.shown();
                if !shown.contains(&p.at) {
                    p.at = shown.first().copied().unwrap_or(0);
                }
            }
            Key::Char(c) if p.filterable => {
                p.filter.push(c);
                let shown = p.shown();
                if !shown.contains(&p.at) {
                    p.at = shown.first().copied().unwrap_or(usize::MAX);
                }
            }
            Key::Paste(text) if p.filterable => p.filter.push_str(text.trim()),
            _ => {}
        }
    }

    // ---- the live part of the screen ------------------------------------------------------------------------- //
    pub fn cost_text(&self, long: bool) -> Option<String> {
        let m = &self.meta;
        if !m.get("cost_known").map_or(true, truthy) || m.get("input_tokens").and_then(number).unwrap_or(0.0) == 0.0 {
            return None;
        }
        let cost = m.get("cost_usd").and_then(number).unwrap_or(0.0);
        if m.get("auth").and_then(Value::as_str) == Some("chatgpt") {
            return Some(format!("≈${cost:.2}{}", if long { " at API prices" } else { "" }));
        }
        Some(format!("${cost:.2}"))
    }

    pub fn context_level(&self) -> Option<f64> {
        let window = self.cfg.number("context_window").filter(|w| *w > 0.0)?;
        let used = self.meta.get("last_context_tokens").and_then(number).filter(|u| *u > 0.0)?;
        Some((used / window).min(1.0))
    }

    fn paint(&mut self) {
        let commit = std::mem::take(&mut self.thread.out);
        let (live, cursor) = self.compose();
        self.screen.paint(&commit, &live, cursor);
    }

    fn compose(&mut self) -> (Vec<Line>, Option<(usize, usize)>) {
        let w = self.width.saturating_sub(super::thread::MARGIN).max(20);
        let mut live: Vec<Line> = vec![];
        let mut below: Vec<Line> = vec![];
        let mut cursor = None;
        if let Some(p) = &self.picker {
            below = picker_lines(p, w, self.height);
        } else {
            let (input, at) = self.input_box(w);
            if self.menu_visible() {
                below = self.menu_lines(w);
            } else if self.help {
                below = help_lines(w, self.height.saturating_sub(8));
            } else {
                below.push(self.footer(w));
            }
            let busy_lines = if self.busy { self.activity(w) } else { vec![] };
            let room = self.height.saturating_sub(input.len() + below.len() + busy_lines.len() + 3);
            let pending = self.thread.pending(room.min(self.height / 2));
            live.extend(pending);
            live.push(Line::new());
            live.extend(busy_lines);
            if self.busy {
                live.push(Line::new());
            }
            cursor = Some((live.len() + at.0, at.1));
            live.extend(input);
        }
        live.extend(below);
        if self.picker.is_some() {
            live.insert(0, Line::new());
        }
        let max = self.height.saturating_sub(1).max(3);
        if live.len() > max {
            let cut = live.len() - max;
            live.drain(..cut);
            cursor = cursor.map(|(r, c)| (r.saturating_sub(cut), c));
        }
        (live.into_iter().map(|l| l.fit(w)).collect(), cursor)
    }

    fn input_box(&self, w: usize) -> (Vec<Line>, (usize, usize)) {
        let inner = w.saturating_sub(7).max(4);
        let shell = self.editor.text.starts_with('!');
        let border = super::style::border();
        let mut lines = vec![Line::from(vec![span(" ╭", border), span("─".repeat(w.saturating_sub(3)), border), span("╮", border)])];
        let (rows, (crow, ccol)) = self.editor.layout(inner);
        let first_row = if crow >= INPUT_ROWS { crow + 1 - INPUT_ROWS } else { 0 };
        let shown = &rows[first_row..rows.len().min(first_row + INPUT_ROWS)];
        let empty = self.editor.text.is_empty();
        for (i, row) in shown.iter().enumerate() {
            let mut l = Line::from(vec![span(" │ ", border)]);
            if i + first_row == 0 {
                if shell {
                    l.push("! ", Style::role(Role::Warn).bold());
                } else {
                    l.push("› ", accent().bold());
                }
            } else {
                l.push("  ", Style::PLAIN);
            }
            let text = &self.editor.text[row.start..row.end];
            let text = if i + first_row == 0 && shell { text.strip_prefix('!').unwrap_or(text) } else { text };
            if empty {
                let hint = if self.busy { "Write to the model; it reads this before its next step" } else { "Ask anything · / commands · @ files" };
                l.push(pad(&fit(hint, inner), inner), dim());
            } else {
                let extra = if i + first_row == 0 && shell { 1 } else { 0 };
                l.push(pad(text, inner + extra), Style::PLAIN);
                if extra == 1 {
                    l.push("", Style::PLAIN);
                }
            }
            l.push(" │", border);
            lines.push(l);
        }
        lines.push(Line::from(vec![span(" ╰", border), span("─".repeat(w.saturating_sub(3)), border), span("╯", border)]));
        let shell_shift = if shell && crow == 0 { 1 } else { 0 };
        (lines, (crow - first_row + 1, 5 + ccol - shell_shift.min(ccol)))
    }

    fn activity(&self, w: usize) -> Vec<Line> {
        let t = &self.thread;
        let now = Instant::now();
        let secs = now.duration_since(self.turn_t0).as_secs_f64();
        let phase = (secs * 1.2).fract() as f32;
        let pulse = 0.5 + 0.5 * (phase * std::f32::consts::TAU).sin();
        let mut parts = vec![duration(secs)];
        let tokens = (t.stream_chars as f64 / 4.0).round();
        if tokens > 0.0 {
            parts.push(format!("↓ {} tokens", kfmt(tokens).to_lowercase()));
        }
        if !self.stopping {
            parts.push("esc to interrupt".into());
        }
        let doing = if self.stopping { "Stopping".to_string() } else { t.doing() };
        let mut tail = format!("  {}", parts.join(" · "));
        while parts.len() > 1 && width(&doing) + width(&tail) + 6 > w {
            parts.pop();
            tail = format!("  {}", parts.join(" · "));
        }
        let doing = fit(&doing, w.saturating_sub(width(&tail) + 6).max(12));
        let doing = if doing.ends_with('…') { doing } else { format!("{doing}…") };
        let mut line = Line::from(vec![span(" ", Style::PLAIN), span("●", Style { fg: Some(style::gradient(pulse)), ..Style::PLAIN }), span(" ", Style::PLAIN)]);
        line.0.extend(shimmer(&doing, secs));
        line.push(tail, dim());
        let mut out = vec![line];
        if let Some(tool) = &t.tool {
            let clock = format!(" · {}", duration(tool.started.elapsed().as_secs_f64()));
            if tool.name == "bash" {
                let command = tool.args["command"].as_str().unwrap_or_default().trim();
                let first = command.lines().next().unwrap_or_default();
                out.push(Line::from(vec![
                    span("   $ ", faint()),
                    span(fit(first, w.saturating_sub(8 + width(&clock)).max(12)), Style::PLAIN),
                    span(clock, dim()),
                ]));
                for l in t.live_tail(TAIL_LINES) {
                    out.push(Line::text(format!("     {}", fit(&l, w.saturating_sub(8).max(12))), dim()));
                }
            } else {
                out.push(Line::from(vec![span("   ", Style::PLAIN), span(tool.name.clone(), Style::PLAIN.bold()), span(clock, dim())]));
            }
        }
        let count = self.queued.len();
        for (n, text) in self.queued.iter().enumerate() {
            let first = text.lines().next().unwrap_or_default();
            let mut note = " · at the next step".to_string();
            if n + 1 == count && width(first) + note.len() + 26 <= w {
                note.push_str(" · ↑ takes it back");
            }
            out.push(Line::from(vec![span("   ↳ ", accent()), span(fit(first, w.saturating_sub(8 + width(&note)).max(12)), Style::PLAIN), span(note, dim())]));
        }
        out
    }

    fn menu_lines(&self, w: usize) -> Vec<Line> {
        let start = self.menu_at.saturating_sub(MENU_ROWS / 2).min(self.menu.len().saturating_sub(MENU_ROWS));
        let label_w = (self.menu.iter().map(|r| width(&r.1)).max().unwrap_or(0) + 3).min(40).min(w.saturating_sub(4));
        let mut out = vec![];
        for (i, (_, label, desc)) in self.menu.iter().enumerate().skip(start).take(MENU_ROWS) {
            let sel = i == self.menu_at;
            let mut l = Line::new();
            l.push(if sel { " ❯ " } else { "   " }, accent());
            l.push(pad(&fit(label, label_w.saturating_sub(1)), label_w), if sel { accent().bold() } else { Style::PLAIN });
            if !desc.is_empty() && w.saturating_sub(label_w + 4) >= 12 {
                l.push(fit(desc, w - label_w - 4), if sel { Style::PLAIN } else { dim() });
            }
            out.push(l);
        }
        if self.menu.len() > MENU_ROWS {
            out.push(Line::text(format!("   {} of {} · ↑↓ for more", self.menu_at + 1, self.menu.len()), faint()));
        }
        out
    }

    fn footer(&self, w: usize) -> Line {
        let model = format!("{} · {}", self.cfg.text_or("model", "?"), self.cfg.text_or("reasoning_effort", "None"));
        let flash = self.flash.as_ref().map(|(t, _)| t.clone());
        let hint: Vec<super::style::Span> = match &flash {
            Some(text) => vec![span(text.clone(), accent())],
            None if self.editor.text.starts_with('!') => vec![span("! shell", Style::role(Role::Warn)), span(" · the model sees the output · !! keeps it private", dim())],
            None if self.busy => vec![span("enter queues a message", dim())],
            None => vec![span("? for shortcuts", dim())],
        };
        let level = self.context_level();
        let cost = self.cost_text(false).filter(|_| self.meta.get("cost_usd").and_then(number).unwrap_or(0.0) >= 0.01);
        let build = |bar: usize, with_cost: bool, with_hint: bool| -> (Line, Line) {
            let mut left = Line::text(format!("  {model}"), dim());
            if with_hint {
                left.push("   ", Style::PLAIN);
                left.0.extend(hint.clone());
            }
            let mut right = Line::new();
            if let Some(level) = level {
                if bar > 0 {
                    right.push("context ", dim());
                    right.0.extend(context_bar(level, bar));
                    right.push(format!(" {:>3.0}%", level * 100.0), dim());
                } else {
                    right.push(format!("{:.0}% context", level * 100.0), dim());
                }
            }
            if let Some(c) = cost.as_ref().filter(|_| with_cost) {
                right.push(format!("{}{c}", if right.0.is_empty() { "" } else { "   " }), dim());
            }
            right.push(" ", Style::PLAIN);
            (left, right)
        };
        let tries = [(BAR_CELLS, true, true), (8, true, true), (0, true, true), (0, false, true), (0, false, flash.is_some()), (0, false, false)];
        for (bar, with_cost, with_hint) in tries {
            let (mut left, right) = build(bar, with_cost, with_hint);
            let used = left.width() + right.width();
            if used + 1 <= w {
                left.push(" ".repeat(w - used), Style::PLAIN);
                left.extend(right);
                return left;
            }
        }
        Line::text(format!("  {}", fit(&model, w.saturating_sub(3))), dim())
    }
}

/// A band of light moving along the words of the activity line.
fn shimmer(text: &str, secs: f64) -> Vec<super::style::Span> {
    let n = text.chars().count().max(1) as f64;
    let at = (secs * 12.0) % (n + 8.0) - 4.0;
    text.chars()
        .enumerate()
        .map(|(i, ch)| {
            let d = (i as f64 - at).abs();
            let style = if d < 1.5 { accent().bold() } else if d < 3.5 { accent() } else { Style::PLAIN };
            span(ch.to_string(), style)
        })
        .collect()
}

/// The share of the context window used, as a bar in the accent; what is left is drawn faint.
pub fn context_bar(level: f64, cells: usize) -> Vec<super::style::Span> {
    let filled = ((level * cells as f64).round() as usize).min(cells);
    let filled = if level >= 0.005 { filled.max(1) } else { 0 };
    let mut out = vec![];
    for i in 0..cells {
        if i < filled {
            out.push(span("━", Style { fg: Some(style::gradient(i as f32 / cells.max(2) as f32)), ..Style::PLAIN }));
        } else {
            out.push(span("─", faint()));
        }
    }
    out
}

fn help_lines(w: usize, rows: usize) -> Vec<Line> {
    let key_w = SHORTCUTS.iter().map(|(k, _)| width(k)).max().unwrap_or(0) + 1;
    let what_w = SHORTCUTS.iter().map(|(_, d)| width(d)).max().unwrap_or(0) + 1;
    let cols = ((w.saturating_sub(1)) / (2 + key_w + what_w)).clamp(1, 3);
    let per = SHORTCUTS.len().div_ceil(cols);
    let mut out = vec![];
    for r in 0..per.min(rows.max(2)) {
        let mut l = Line::new();
        for c in 0..cols {
            if let Some((k, d)) = SHORTCUTS.get(c * per + r) {
                l.push(format!("  {}", pad(k, key_w)), accent());
                l.push(pad(d, what_w), dim());
            }
        }
        out.push(l);
    }
    out
}

pub fn picker_lines(p: &Picker, w: usize, height: usize) -> Vec<Line> {
    let mut out = vec![Line::text(format!("  {}", p.title), Style::PLAIN.bold())];
    for line in p.subtitle.lines() {
        for piece in super::width::wrap(line, w.saturating_sub(3)) {
            out.push(Line::text(format!("  {piece}"), dim()));
        }
    }
    out.push(Line::new());
    let shown = p.shown();
    let rows = height.saturating_sub(out.len() + 6).clamp(3, 12);
    let pos = shown.iter().position(|&i| i == p.at).unwrap_or(0);
    let start = pos.saturating_sub(rows / 2).min(shown.len().saturating_sub(rows));
    let label_w = (p.rows.iter().map(|r| width(&r.0)).max().unwrap_or(0) + 3).min(44).min(w.saturating_sub(6));
    for &i in shown.iter().skip(start).take(rows) {
        let sel = i == p.at;
        let (label, detail) = &p.rows[i];
        let mut l = Line::new();
        l.push(if sel { " ❯ " } else { "   " }, accent());
        l.push(pad(&fit(label, label_w.saturating_sub(1)), label_w), if sel { accent().bold() } else { Style::PLAIN });
        if !detail.is_empty() {
            l.push(fit(detail, w.saturating_sub(label_w + 4)), dim());
        }
        out.push(l);
    }
    if shown.is_empty() {
        let text = match &p.typed {
            Some(t) if !p.filter.trim().is_empty() => t.replace("{}", p.filter.trim()),
            _ => "nothing matches".into(),
        };
        out.push(Line::from(vec![span(" ❯ ", accent()), span(text, accent())]));
    }
    out.push(Line::new());
    let mut foot = Line::new();
    if p.filterable {
        foot.push("  filter: ", faint());
        foot.push(p.filter.clone(), Style::PLAIN);
        foot.push("   ", Style::PLAIN);
    } else {
        foot.push("  ", Style::PLAIN);
    }
    foot.push("↑↓ move · enter picks · esc cancels", faint());
    out.push(foot);
    out
}
