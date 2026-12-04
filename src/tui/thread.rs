//! The conversation as it scrolls up: your messages (`› …`), the model's replies (`● …`, Markdown), each tool call
//! as `● Bash(…)` with its output under `⎿`, context edits, and how each turn ended. It also keeps what the model is
//! doing right now (thinking, writing, running a command) for the activity line above the input.

use super::markdown;
use super::style::{accent, dim, faint, span, Line, Role, Span, Style};
use super::width::{fit, width};
use crate::export::{self, Entry};
use serde_json::Value;
use std::path::PathBuf;
use std::time::{Duration, Instant};

const KEEP_LINES: usize = 6;
const WAIT_NOTE: Duration = Duration::from_secs(5);
pub const MARGIN: usize = 1;

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Thinking {
    Titles,
    Full,
    Off,
}

impl Thinking {
    pub fn parse(s: &str) -> Option<Thinking> {
        match s {
            "titles" => Some(Thinking::Titles),
            "full" => Some(Thinking::Full),
            "off" => Some(Thinking::Off),
            _ => None,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Thinking::Titles => "titles",
            Thinking::Full => "full",
            Thinking::Off => "off",
        }
    }
}

#[derive(Clone, Copy, PartialEq)]
pub enum Phase {
    Thinking,
    Writing,
    Tool,
}

pub struct Running {
    pub name: String,
    pub args: Value,
    pub output: Option<String>,
    pub started: Instant,
}

pub struct Thread {
    /// Finished lines, printed above the live part at the next frame.
    pub out: Vec<Line>,
    pub width: usize,
    pub thinking: Thinking,
    pub workdir: PathBuf,
    pub server: String,
    partial: String,
    md: Vec<String>,
    fence: bool,
    in_reply: bool,
    printed: bool,
    pub phase: Phase,
    pub phase_t0: Instant,
    pub title: Option<String>,
    summary: String,
    summary_shown: usize,
    pub tool: Option<Running>,
    pub retrying: Option<(String, Instant)>,
    heard: bool,
    pub stream_chars: usize,
    /// Since the model call began: lines were printed that a retry cannot take back.
    streamed: bool,
    /// The last tool call: its header and whole result, for ctrl+o.
    pub last_output: Option<(Line, String)>,
}

/// A line of a command's output as text for the screen: its escapes and control characters left out.
pub fn plain_line(line: &str) -> String {
    let mut out = String::new();
    let mut chars = line.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\x1b' => {
                if chars.peek() == Some(&'[') {
                    chars.next();
                    while let Some(n) = chars.next() {
                        if ('@'..='~').contains(&n) {
                            break;
                        }
                    }
                } else if chars.peek() == Some(&']') {
                    while let Some(n) = chars.next() {
                        if n == '\x07' {
                            break;
                        }
                        if n == '\x1b' {
                            chars.next();
                            break;
                        }
                    }
                } else {
                    chars.next();
                }
            }
            '\t' => out.push_str("    "),
            c if (c as u32) < 0x20 || c == '\x7f' => {}
            c => out.push(c),
        }
    }
    out
}

/// A bash result as (output, succeeded, status such as "2.0s" or "exit 1 · 2.0s").
pub fn bash_parts(result: &str) -> (String, bool, String) {
    let (body, tail) = match result.rsplit_once('\n') {
        Some((b, t)) if t.starts_with('[') => (b.to_string(), t.to_string()),
        _ if result.starts_with('[') && !result.contains('\n') => (String::new(), result.to_string()),
        _ => (result.to_string(), String::new()),
    };
    let ok = tail.starts_with("[exit 0");
    let parts: Vec<&str> = if tail.is_empty() { vec!["not run"] } else { tail.trim_matches(|c| c == '[' || c == ']').split(", ").collect() };
    let status = if ok { parts[1..].join(" · ") } else { parts.join(" · ") };
    (body, ok, status)
}

pub fn duration(seconds: f64) -> String {
    let s = seconds.max(0.0) as u64;
    if s < 60 {
        format!("{s}s")
    } else if s < 3600 {
        format!("{}m {:02}s", s / 60, s % 60)
    } else {
        format!("{}h {:02}m", s / 3600, s % 3600 / 60)
    }
}

pub fn kfmt(n: f64) -> String {
    export::kfmt(n)
}

fn looks_like_diff(lines: &[String]) -> bool {
    lines.iter().any(|l| l.starts_with("@@ ") || l.starts_with("diff --git ") || l.starts_with("+++ "))
}

fn diff_style(line: &str) -> Style {
    if line.starts_with("+++") || line.starts_with("---") || line.starts_with("diff ") {
        Style::PLAIN.bold()
    } else if line.starts_with('+') {
        Style::role(Role::Add)
    } else if line.starts_with('-') {
        Style::role(Role::Del)
    } else if line.starts_with("@@") {
        accent()
    } else {
        dim()
    }
}

/// "Clarifying the task" becomes "Clarified the task" once the step is over: only a leading -ing word changes.
pub fn past_tense(title: &str) -> String {
    const IRREGULAR: &[(&str, &str)] = &[
        ("being", "was"), ("building", "built"), ("choosing", "chose"), ("doing", "did"), ("finding", "found"),
        ("getting", "got"), ("giving", "gave"), ("going", "went"), ("having", "had"), ("keeping", "kept"),
        ("making", "made"), ("putting", "put"), ("reading", "read"), ("running", "ran"), ("seeing", "saw"),
        ("setting", "set"), ("taking", "took"), ("thinking", "thought"), ("understanding", "understood"),
        ("writing", "wrote"), ("splitting", "split"), ("cutting", "cut"), ("bringing", "brought"),
    ];
    const NOT_VERBS: &[&str] = &["anything", "nothing", "something", "everything", "thing", "things", "string", "morning", "evening", "pricing", "billing"];
    let mut words: Vec<String> = title.split(' ').map(str::to_string).collect();
    let past = |word: &str| -> Option<String> {
        let low = word.to_lowercase();
        if !low.ends_with("ing") || low.len() < 5 || !low.chars().all(char::is_alphabetic) || NOT_VERBS.contains(&low.as_str()) {
            return None;
        }
        let done = IRREGULAR.iter().find(|(ing, _)| *ing == low).map(|(_, d)| d.to_string()).unwrap_or_else(|| {
            let stem = &low[..low.len() - 3];
            if stem.ends_with('y') && !stem[..stem.len() - 1].ends_with(['a', 'e', 'i', 'o', 'u']) {
                format!("{}ied", &stem[..stem.len() - 1])
            } else if stem.ends_with('e') {
                format!("{stem}d")
            } else {
                format!("{stem}ed")
            }
        });
        Some(if word.starts_with(char::is_uppercase) { done[..1].to_uppercase() + &done[1..] } else { done })
    };
    match words.first().and_then(|w| past(w)) {
        Some(first) => words[0] = first,
        None => return title.to_string(),
    }
    words.join(" ")
}

impl Thread {
    pub fn new(width: usize, thinking: Thinking, workdir: PathBuf) -> Thread {
        Thread {
            out: vec![],
            width,
            thinking,
            workdir,
            server: "the server".into(),
            partial: String::new(),
            md: vec![],
            fence: false,
            in_reply: false,
            printed: false,
            phase: Phase::Thinking,
            phase_t0: Instant::now(),
            title: None,
            summary: String::new(),
            summary_shown: 0,
            tool: None,
            retrying: None,
            heard: false,
            stream_chars: 0,
            streamed: false,
            last_output: None,
        }
    }

    fn cells(&self) -> usize {
        self.width.saturating_sub(MARGIN).max(20)
    }

    fn gap(&mut self) {
        if self.printed {
            self.out.push(Line::new());
        }
        self.printed = true;
    }

    /// Lines beside a mark: `mark` before the first, as many spaces before the rest.
    fn marked(&mut self, mark: Vec<Span>, spans: &[Span]) {
        let first = Line::from(mark);
        let rest = Line::text(" ".repeat(first.width()), Style::PLAIN);
        let lines = markdown::wrap_spans(spans, self.cells(), &first, &rest);
        self.out.extend(lines);
    }

    pub fn banner(&mut self, version: &str, about: &str, folder: &str) {
        let mut name = Line::from(super::style::gradient_spans("TokenCode", true));
        name.push(format!("  {version}"), dim());
        self.out.push(Line::new());
        let mut l = Line::text(" ", Style::PLAIN);
        l.extend(name);
        self.out.push(l);
        let room = self.cells().saturating_sub(2);
        self.out.push(Line::text(format!(" {}", fit(about, room)), dim()));
        self.out.push(Line::text(format!(" {}", fit(folder, room)), dim()));
        self.printed = true;
    }

    pub fn user(&mut self, text: &str) {
        self.close_line();
        self.in_reply = false;
        self.gap();
        let mut lines: Vec<&str> = text.lines().collect();
        if lines.is_empty() {
            lines.push("");
        }
        let shown: Vec<String> = if lines.len() > 12 {
            let mut s: Vec<String> = lines[..6].iter().map(|l| l.to_string()).collect();
            s.push(format!("… {} more lines", lines.len() - 9));
            s.extend(lines[lines.len() - 3..].iter().map(|l| l.to_string()));
            s
        } else {
            lines.iter().map(|l| l.to_string()).collect()
        };
        for (i, line) in shown.iter().enumerate() {
            let mark = if i == 0 { vec![span(" › ", accent().bold())] } else { vec![span("   ", Style::PLAIN)] };
            self.marked(mark, &[span(line.clone(), Style::PLAIN.bold())]);
        }
    }

    /// A slash command as typed: a word to TokenCode, not to the model.
    pub fn command(&mut self, text: &str) {
        self.close_line();
        self.gap();
        self.marked(vec![span(" › ", accent())], &[span(text, dim())]);
    }

    /// A line said by TokenCode (a command's answer, a notice), indented under what it answers.
    pub fn say(&mut self, text: &str, style: Style) {
        self.close_line();
        for line in text.lines() {
            self.marked(vec![span("   ", Style::PLAIN)], &[span(line, style)]);
        }
    }

    pub fn notice(&mut self, text: &str, style: Style) {
        self.close_line();
        self.gap();
        self.say(text, style);
    }

    /// Lines as given; one wider than the screen wraps under where its text starts.
    pub fn lines(&mut self, lines: Vec<Line>) {
        self.close_line();
        let cells = self.cells();
        for line in lines {
            if line.width() <= cells {
                self.out.push(line);
                continue;
            }
            let first = Line::from(line.0[..1].to_vec());
            let rest = Line::text(" ".repeat(first.width().min(cells / 2)), Style::PLAIN);
            self.out.extend(markdown::wrap_spans(&line.0[1..], cells, &first, &rest));
        }
    }

    pub fn close_turn(&mut self, mark: Span, text: &str, style: Style) {
        self.close_line();
        self.settle(false);
        self.gap();
        self.marked(vec![span(" ", Style::PLAIN), mark, span(" ", Style::PLAIN)], &[span(text, style)]);
        self.in_reply = false;
        self.tool = None;
        self.retrying = None;
    }

    pub fn interrupted(&mut self) {
        self.close_turn(span("■", Style::role(Role::Err)), "Interrupted · tell the model what to do instead", dim());
    }

    // ---- streamed text -------------------------------------------------------------------------------------- //
    pub fn close_line(&mut self) {
        if !self.partial.is_empty() {
            let line = std::mem::take(&mut self.partial);
            self.emit(&line);
        }
        self.flush_md();
    }

    fn flush_md(&mut self) {
        if self.md.is_empty() {
            return;
        }
        let text = std::mem::take(&mut self.md).join("\n");
        self.fence = false;
        self.reply(&text, None);
    }

    pub fn reply(&mut self, text: &str, mark: Option<Span>) {
        let cells = self.cells().saturating_sub(3);
        let lines = markdown::render(text, cells);
        if lines.is_empty() {
            return;
        }
        self.gap();
        let first = !self.in_reply;
        self.in_reply = true;
        for (i, line) in lines.into_iter().enumerate() {
            let mut l = if i == 0 && first {
                Line::from(vec![span(" ", Style::PLAIN), mark.clone().unwrap_or_else(|| span("●", Style::PLAIN)), span(" ", Style::PLAIN)])
            } else {
                Line::text("   ", Style::PLAIN)
            };
            l.extend(line);
            self.out.push(l);
        }
        self.streamed = true;
    }

    fn write(&mut self, text: &str) {
        self.phase = Phase::Writing;
        self.partial.push_str(text);
        while let Some(i) = self.partial.find('\n') {
            let line = self.partial[..i].to_string();
            self.partial.drain(..=i);
            self.emit(&line);
        }
    }

    /// Reply text is rendered a Markdown block at a time: at a blank line, or when a code fence closes.
    fn emit(&mut self, line: &str) {
        let stripped = line.trim();
        if stripped.starts_with("```") || stripped.starts_with("~~~") {
            self.md.push(line.to_string());
            self.fence = !self.fence;
            if !self.fence {
                self.flush_md();
            }
        } else if self.fence {
            self.md.push(line.to_string());
        } else if stripped.is_empty() {
            self.flush_md();
        } else {
            self.md.push(line.to_string());
        }
    }

    /// The block being written, not yet complete, as it stands: shown live under the conversation.
    pub fn pending(&self, rows: usize) -> Vec<Line> {
        let mut text: Vec<String> = self.md.clone();
        if !self.partial.is_empty() {
            text.push(self.partial.clone());
        }
        if text.is_empty() || rows == 0 {
            return vec![];
        }
        let cells = self.cells().saturating_sub(3);
        let mut lines: Vec<Line> = vec![];
        for (i, raw) in text.iter().enumerate() {
            for (k, piece) in super::width::wrap(&plain_line(raw), cells).into_iter().enumerate() {
                let lead = if i == 0 && k == 0 && !self.in_reply { " ● " } else { "   " };
                let mut l = Line::text(lead, Style::PLAIN);
                l.push(piece, Style::PLAIN);
                lines.push(l);
            }
        }
        let skip = lines.len().saturating_sub(rows);
        let mut shown: Vec<Line> = lines.split_off(skip);
        if self.printed {
            shown.insert(0, Line::new());
        }
        shown
    }

    // ---- events ----------------------------------------------------------------------------------------------- //
    pub fn event(&mut self, kind: &str, data: &Value) {
        match kind {
            "model_call" => {
                self.settle(true);
                self.in_reply = false;
                self.retrying = None;
                self.heard = false;
                self.streamed = false;
                self.phase = Phase::Thinking;
                self.phase_t0 = Instant::now();
            }
            "retry" => self.retry(data),
            "transport_fallback" => {
                let reason = data["message"].as_str().unwrap_or("falling back");
                self.notice(reason, Style::role(Role::Warn));
            }
            "stream" => {
                self.retrying = None;
                self.heard = true;
                let d = &data["data"];
                match data["event"].as_str().unwrap_or_default() {
                    "response.output_text.delta" => {
                        self.settle(true);
                        let delta = d["delta"].as_str().unwrap_or_default();
                        self.stream_chars += delta.chars().count();
                        self.write(delta);
                    }
                    "response.reasoning_summary_part.added" => self.settle(true),
                    "response.reasoning_summary_text.delta" => {
                        let delta = d["delta"].as_str().unwrap_or_default();
                        self.stream_chars += delta.chars().count();
                        self.summary.push_str(delta);
                        self.find_title(false);
                    }
                    "response.reasoning_summary_part.done" => self.find_title(true),
                    "response.output_item.done" | "response.completed" => {
                        self.settle(true);
                        self.close_line();
                    }
                    _ => {}
                }
            }
            "tool_start" => {
                self.settle(true);
                self.close_line();
                self.phase = Phase::Tool;
                self.phase_t0 = Instant::now();
                self.tool = Some(Running {
                    name: data["name"].as_str().unwrap_or("tool").to_string(),
                    args: data["args"].clone(),
                    output: data["output"].as_str().map(str::to_string),
                    started: Instant::now(),
                });
            }
            "tool_end" => {
                self.tool = None;
                self.phase = Phase::Thinking;
                self.phase_t0 = Instant::now();
                self.heard = true;
                let name = data["name"].as_str().unwrap_or("tool");
                let result = data["result"].as_str().map_or_else(|| crate::pyjson::default(&data["result"]), str::to_string);
                self.tool_end(name, &data["args"], &result);
            }
            "compaction_start" => self.title = Some("Compacting the context".into()),
            "compaction" | "compaction_failed" => {
                self.title = None;
                let warn = crate::config::truthy(&data["error"]);
                self.notice(&export::compaction_note(data), if warn { Style::role(Role::Warn) } else { dim() });
            }
            "transcript_edit" => {
                if data["viewed"].as_array().is_some_and(|v| !v.is_empty()) {
                    self.images_viewed(data);
                } else {
                    self.context_edit(data);
                }
            }
            "delivered" => self.user(data["text"].as_str().unwrap_or_default()),
            _ => {}
        }
    }

    fn retry(&mut self, data: &Value) {
        let reason = data["reason"].as_str().unwrap_or_default().to_string();
        let status = if !data["status"].is_null() {
            format!("HTTP {}", data["status"])
        } else if reason.contains("cut") {
            "connection cut".into()
        } else if reason.contains("refused") {
            "connection refused".into()
        } else if reason.is_empty() {
            "failed".into()
        } else {
            reason.clone()
        };
        let mut why = match data["detail"].as_str().filter(|d| !d.is_empty()) {
            Some(d) => format!("{status}: {d}"),
            None if reason.contains("refused") => format!("{status}: is the server running at {}?", self.server),
            None => status,
        };
        match (data["attempt"].as_i64(), data["max_retries"].as_i64()) {
            (Some(a), Some(m)) => why.push_str(&format!(" · {} retry {a}/{m}", data["layer"].as_str().unwrap_or("stream"))),
            (Some(a), None) => why.push_str(&format!(" · attempt {}", a + 1)),
            _ => {}
        }
        let wait = data["wait_s"].as_f64().unwrap_or(0.0);
        let had = !self.md.is_empty() || !self.partial.is_empty();
        self.md.clear();
        self.partial.clear();
        self.fence = false;
        self.summary.clear();
        self.summary_shown = 0;
        self.title = None;
        if self.streamed || had {
            if self.streamed {
                self.notice("The reply was cut off; it starts again below.", dim());
            }
            self.streamed = false;
            self.in_reply = false;
        }
        self.retrying = Some((why, Instant::now() + Duration::from_secs_f64(wait.max(0.0))));
    }

    fn find_title(&mut self, last: bool) {
        if self.title.is_some() {
            return;
        }
        let s = self.summary.trim_start();
        if let Some(rest) = s.strip_prefix("**") {
            if let Some(end) = rest.find("**") {
                self.title = Some(rest[..end].trim().to_string());
                self.summary_shown = self.summary.len() - rest.len() + end + 2;
                return;
            }
        }
        if last && !s.trim().is_empty() {
            let first = s.lines().find(|l| !l.trim().is_empty()).unwrap_or_default();
            self.title = Some(first.chars().take(100).collect());
            self.summary_shown = self.summary.find(first).map_or(0, |i| i + first.len());
        }
    }

    /// A reasoning step has ended: with /thinking full its title (in the past tense) and its paragraph are shown.
    pub fn settle(&mut self, finished: bool) {
        self.find_title(true);
        let title = self.title.take();
        let body = self.summary.get(self.summary_shown..).unwrap_or_default().trim().to_string();
        self.summary.clear();
        self.summary_shown = 0;
        let Some(title) = title else { return };
        if self.thinking != Thinking::Full {
            return;
        }
        self.close_line();
        self.gap();
        let shown = if finished { past_tense(&title) } else { title };
        self.marked(vec![span(" ◇ ", faint())], &[span(shown, dim())]);
        for line in body.lines().filter(|l| !l.trim().is_empty()) {
            self.marked(vec![span("   ", Style::PLAIN)], &[span(line, dim().italic())]);
        }
    }

    // ---- tools ------------------------------------------------------------------------------------------------ //
    fn header(&self, name: &str, args: &Value, status: Option<(String, bool)>) -> Line {
        let edge = self.cells().min(110);
        let mut line = Line::text(" ", Style::PLAIN);
        let ok = status.as_ref().map_or(true, |(_, ok)| *ok);
        line.push("●", if ok { faint() } else { Style::role(Role::Err) });
        line.push(" ", Style::PLAIN);
        let meta = status.map(|(s, ok)| span(s, if ok { dim() } else { Style::role(Role::Err) }));
        let meta_w = meta.as_ref().map_or(0, |m| width(&m.text) + 2);
        if name == "bash" {
            let command = args["command"].as_str().unwrap_or_default().trim().to_string();
            let lines: Vec<&str> = command.lines().collect();
            let more = if lines.len() > 1 { format!(" +{} line{}", lines.len() - 1, if lines.len() > 2 { "s" } else { "" }) } else { String::new() };
            let room = edge.saturating_sub(line.width() + 6 + width(&more) + meta_w).max(12);
            line.push("Bash", Style::PLAIN.bold());
            line.push("(", faint());
            line.push(fit(lines.first().copied().unwrap_or_default(), room), Style::PLAIN);
            line.push(")", faint());
            line.push(more, dim());
        } else {
            let shown = crate::pyjson::unicode(args);
            let room = edge.saturating_sub(line.width() + width(name) + 2 + meta_w).max(12);
            line.push(name.to_string(), Style::PLAIN.bold());
            line.push(format!("({})", fit(&shown, room)), dim());
        }
        if let Some(m) = meta {
            line.push("  ", Style::PLAIN);
            line.0.push(m);
        }
        line
    }

    fn output(&mut self, body: &str, keep: usize, status: Option<&str>) {
        let all: Vec<String> = body.trim_end_matches('\n').lines().map(plain_line).collect();
        let diff = looks_like_diff(&all);
        let mut shown: Vec<(String, bool)> = all.iter().map(|l| (l.clone(), false)).collect();
        if shown.len() > keep {
            let head = keep / 2;
            let tail = keep - head - 1;
            let more = format!("… +{} lines (ctrl+o for all of it)", shown.len() - head - tail);
            let rest = shown.split_off(shown.len() - tail);
            shown.truncate(head);
            shown.push((more, true));
            shown.extend(rest);
        }
        if shown.is_empty() {
            shown.push(("(no output)".into(), true));
        }
        if let Some(s) = status {
            shown.push((s.to_string(), false));
        }
        let room = self.cells().saturating_sub(7).max(10);
        let count = shown.len();
        for (i, (text, note)) in shown.into_iter().enumerate() {
            let lead = if i == 0 { "   ⎿  " } else { "      " };
            let style = if status.is_some() && i + 1 == count {
                Style::role(Role::Err)
            } else if note {
                faint()
            } else if diff {
                diff_style(&text)
            } else {
                dim()
            };
            let mut l = Line::text(lead, faint());
            l.push(fit(&text, room), style);
            self.out.push(l);
        }
    }

    pub fn tool_end(&mut self, name: &str, args: &Value, result: &str) {
        self.close_line();
        self.gap();
        if name == "bash" {
            let (body, ok, status) = bash_parts(result);
            let head = self.header(name, args, Some((status, ok)));
            self.out.push(head.clone());
            self.output(&body, KEEP_LINES, None);
            self.last_output = Some((head, body));
        } else {
            let head = self.header(name, args, Some(("failed".into(), false)));
            self.out.push(head.clone());
            let first: Vec<&str> = result.lines().take(3).collect();
            self.output(&first.join("\n"), 3, None);
            self.last_output = Some((head, result.to_string()));
        }
        self.streamed = true;
    }

    /// ctrl+o: the last command again, with all of its output.
    pub fn expand_last(&mut self) {
        let Some((head, body)) = self.last_output.clone() else { return };
        self.close_line();
        self.gap();
        self.out.push(head);
        let n = body.lines().count().max(1);
        self.output(&body, n.min(2000), None);
    }

    fn context_edit(&mut self, data: &Value) {
        self.close_line();
        self.gap();
        let who = if data["when"] == "between turns" { "You edited the context" } else { "The model edited its own context" };
        let mut l = Line::from(vec![span(" ◆ ", accent()), span(who, Style::PLAIN.bold()), span(" · ", dim())]);
        l.push(export::edit_note(data), Style::PLAIN);
        self.out.push(l.fit(self.cells()));
    }

    fn images_viewed(&mut self, data: &Value) {
        self.close_line();
        self.gap();
        let viewed = data["viewed"].as_array().cloned().unwrap_or_default();
        let mut l = Line::from(vec![span(" ◉ ", accent()), span("Viewed ", Style::PLAIN)]);
        l.push(export::viewed_note(&viewed), Style::PLAIN);
        self.out.push(l.fit(self.cells()));
    }

    // ---- the activity line ------------------------------------------------------------------------------------- //
    /// What the model is doing right now, in a few words.
    pub fn doing(&self) -> String {
        if self.tool.as_ref().is_some_and(|t| t.name == "bash") {
            return "Running".into();
        }
        if let Some((why, until)) = &self.retrying {
            let left = until.saturating_duration_since(Instant::now()).as_secs_f64().ceil() as u64;
            return if left > 0 { format!("Retrying in {left}s · {why}") } else { format!("Retrying now · {why}") };
        }
        if self.phase == Phase::Thinking && !self.heard && self.phase_t0.elapsed() > WAIT_NOTE {
            return format!("Waiting for {} to answer", self.server);
        }
        if let Some(t) = &self.title {
            return t.clone();
        }
        if self.phase == Phase::Writing {
            "Writing".into()
        } else {
            "Thinking".into()
        }
    }

    /// The end of what the running command has written so far, read from its output file.
    pub fn live_tail(&self, limit: usize) -> Vec<String> {
        let Some(tool) = &self.tool else { return vec![] };
        let Some(path) = &tool.output else { return vec![] };
        let Ok(raw) = std::fs::read(path) else { return vec![] };
        let start = raw.len().saturating_sub(16384);
        let mut text = String::from_utf8_lossy(&raw[start..]).into_owned();
        if start == 0 {
            let prefix = format!("$ {}\n", tool.args["command"].as_str().unwrap_or_default());
            if let Some(rest) = text.strip_prefix(&prefix) {
                text = rest.to_string();
            }
        }
        let lines: Vec<String> = text
            .replace("\r\n", "\n")
            .split('\n')
            .map(|l| l.rsplit('\r').next().unwrap_or_default().to_string())
            .filter(|l| !l.trim().is_empty())
            .collect();
        lines[lines.len().saturating_sub(limit)..].iter().map(|l| plain_line(l)).collect()
    }

    // ---- a resumed session -------------------------------------------------------------------------------------- //
    pub fn replay(&mut self, entry: &Entry) {
        match entry {
            Entry::User { text, images, .. } => {
                self.user(text);
                if *images > 0 {
                    self.say(&format!("⎿  {images} image{}", if *images != 1 { "s" } else { "" }), dim());
                }
            }
            Entry::Assistant { text } => {
                self.close_line();
                self.in_reply = false;
                self.write(&format!("{text}\n"));
                self.close_line();
            }
            Entry::Finish { summary, .. } => {
                self.in_reply = false;
                if !summary.trim().is_empty() {
                    self.reply(summary, Some(span("✓", Style::role(Role::Ok))));
                }
            }
            Entry::Edit(data) => {
                let mut d = data.clone();
                d["when"] = Value::from(if data["you"].as_bool() == Some(true) { "between turns" } else { "" });
                self.event("transcript_edit", &d);
            }
            Entry::Compaction(data) => {
                let warn = crate::config::truthy(&data["error"]);
                self.notice(&export::compaction_note(data), if warn { Style::role(Role::Warn) } else { dim() });
            }
            Entry::Interrupt => self.interrupted(),
            Entry::Tool(t) if t.kind == "bash" => {
                let args = Value::Object(t.args.clone());
                if t.args.contains_key("_truncated") {
                    let shown = serde_json::json!({"command": t.args["_truncated"]});
                    self.gap();
                    let head = self.header("bash", &shown, None);
                    self.out.push(head);
                    return;
                }
                match &t.result {
                    Some(r) => {
                        let tail = if crate::config::truthy(&r["killed"]) {
                            format!("[killed after {}s timeout]", export::pystr(&r["duration_s"]))
                        } else {
                            format!("[exit {}, {:.1}s]", export::pystr(&r["exit_code"]), r["duration_s"].as_f64().unwrap_or(0.0))
                        };
                        let body = export::bash_output(t);
                        self.tool_end("bash", &args, &format!("{}\n{tail}", body.trim_end_matches('\n')));
                    }
                    None => {
                        self.gap();
                        let head = self.header("bash", &args, Some(("stopped".into(), true)));
                        self.out.push(head);
                    }
                }
            }
            Entry::Tool(t) => {
                self.gap();
                let head = self.header(&t.kind, &Value::Object(t.args.clone()), None);
                self.out.push(head);
            }
            Entry::Shared(_) | Entry::Refusal => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn shown(t: &mut Thread) -> Vec<String> {
        std::mem::take(&mut t.out).iter().map(Line::plain).collect()
    }

    #[test]
    fn a_turn_reads_as_message_tool_and_reply() {
        let mut t = Thread::new(60, Thinking::Titles, PathBuf::from("/w"));
        t.user("run it");
        t.event("model_call", &json!({"turn": 1}));
        t.event("tool_start", &json!({"name": "bash", "args": {"command": "echo hi"}, "output": null}));
        t.event("tool_end", &json!({"name": "bash", "args": {"command": "echo hi"}, "result": "hi\n[exit 0, 0.0s]"}));
        t.event("model_call", &json!({"turn": 2}));
        for piece in ["Here is **bold**", " text.\n\n- one\n", "- two\n"] {
            t.event("stream", &json!({"event": "response.output_text.delta", "data": {"delta": piece}}));
        }
        t.event("stream", &json!({"event": "response.output_item.done", "data": {}}));
        assert_eq!(
            shown(&mut t),
            vec![" › run it", "", " ● Bash(echo hi)  0.0s", "   ⎿  hi", "", " ● Here is bold text.", "", "   - one", "   - two"]
        );
    }

    #[test]
    fn long_output_keeps_its_ends_and_a_failure_shows_its_exit() {
        let mut t = Thread::new(60, Thinking::Titles, PathBuf::from("/w"));
        let body: Vec<String> = (1..=10).map(|i| format!("line {i}")).collect();
        t.tool_end("bash", &json!({"command": "seq"}), &format!("{}\n[exit 2, 1.5s]", body.join("\n")));
        let lines = shown(&mut t);
        assert_eq!(lines[0], " ● Bash(seq)  exit 2 · 1.5s");
        assert_eq!(&lines[1..], ["   ⎿  line 1", "      line 2", "      line 3", "      … +5 lines (ctrl+o for all of it)", "      line 9", "      line 10"]);
    }

    #[test]
    fn a_diff_in_the_output_is_coloured() {
        let mut t = Thread::new(60, Thinking::Titles, PathBuf::from("/w"));
        t.tool_end("bash", &json!({"command": "git diff"}), "@@ -1 +1 @@\n-old\n+new\n[exit 0, 0.1s]");
        let styles: Vec<Style> = t.out.iter().skip(1).map(|l| l.0.last().unwrap().style).collect();
        assert_eq!(styles, vec![accent(), Style::role(Role::Del), Style::role(Role::Add)]);
    }

    #[test]
    fn the_pending_block_shows_while_it_streams() {
        let mut t = Thread::new(40, Thinking::Titles, PathBuf::from("/w"));
        t.event("stream", &json!({"event": "response.output_text.delta", "data": {"delta": "partial wor"}}));
        assert!(t.out.is_empty());
        assert_eq!(t.pending(5).iter().map(Line::plain).collect::<Vec<_>>(), vec![" ● partial wor"]);
    }

    #[test]
    fn bash_results_split_into_output_and_status() {
        assert_eq!(bash_parts("out\n[exit 0, 2.0s]"), ("out".into(), true, "2.0s".into()));
        assert_eq!(bash_parts("[exit 1, 0.1s]"), ("".into(), false, "exit 1 · 0.1s".into()));
        assert_eq!(past_tense("Clarifying the task"), "Clarified the task");
        assert_eq!(past_tense("Reading files"), "Read files");
        assert_eq!(duration(75.0), "1m 15s");
    }
}
