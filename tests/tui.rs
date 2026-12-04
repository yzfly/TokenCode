//! The interactive session driven as a person drives it: `tokencode` in a pseudo-terminal against a scripted model.
//! Each test leaves the screen it ended on in target/tmp/tui-screens/ for a person to look at.

mod support;
mod terminal;

use serde_json::{json, Value};
use support::Scratch;
use terminal::{bash, say, Model, Step, Term};

const BIN: &str = env!("CARGO_BIN_EXE_tokencode");

struct Setup {
    scratch: Scratch,
    model: Model,
}

impl Setup {
    fn new(label: &str, script: Vec<Step>) -> Setup {
        let scratch = Scratch::new(label);
        let model = Model::start(script);
        let work = std::fs::canonicalize(scratch.work()).unwrap();
        std::fs::create_dir_all(scratch.home()).unwrap();
        let settings = json!({"api_base": model.url, "projects": {work.display().to_string(): "trusted"}});
        std::fs::write(scratch.home().join("config.json"), settings.to_string()).unwrap();
        Setup { scratch, model }
    }

    fn env(&self) -> Vec<(&'static str, String)> {
        vec![
            ("FREEHAND_HOME", self.scratch.home().display().to_string()),
            ("HOME", self.scratch.0.join("empty-home").display().to_string()),
            ("TERM", "xterm-256color".into()),
            ("LANG", "C.UTF-8".into()),
            ("TZ", "UTC".into()),
            ("OPENAI_API_KEY", "sk-test".into()),
        ]
    }

    fn start(&self, args: &[&str]) -> Term {
        Term::start(BIN, args, &self.scratch.work(), &self.env(), 90, 30)
    }

    fn session(&self) -> std::path::PathBuf {
        let dir = self.scratch.home().join("sessions");
        let mut found: Vec<_> = std::fs::read_dir(dir).unwrap().flatten().map(|e| e.path()).collect();
        found.sort();
        found.pop().unwrap()
    }

    fn journal(&self) -> Vec<Value> {
        let raw = std::fs::read_to_string(self.session().join("log/journal.jsonl")).unwrap_or_default();
        raw.lines().filter_map(|l| serde_json::from_str(l).ok()).collect()
    }
}

fn quit(term: &mut Term) {
    term.send("\x04");
    assert_eq!(term.wait_exit(), 0);
}

#[test]
fn a_full_turn_shows_the_message_the_command_and_the_reply() {
    let md = "Here is **bold** and `code`.\n\n- one\n- two\n\n```python\nprint('hi')\n```\n";
    let s = Setup::new("tui-turn", vec![bash("echo hello; echo world"), say(md)]);
    let mut t = s.start(&[]);
    t.wait_for("Ask anything");
    t.send("run it\r");
    t.wait_for("Worked for");
    let shown = t.vt.all();
    for words in ["TokenCode", "› run it", "● Bash(echo hello; echo world)", "⎿  hello", "world", "● Here is bold and code.", "- one", "print('hi')", "✓ Worked for"] {
        assert!(shown.contains(words), "{words:?} missing from:\n{shown}");
    }
    assert!(!shown.contains("**bold**"), "Markdown was not rendered:\n{shown}");
    let path = terminal::save_screen("full_turn", &t.screen());
    quit(&mut t);
    let after = t.vt.all();
    assert!(after.contains("Session saved") && after.contains("tokencode -c resumes it here"), "{after}");
    let raw = t.raw_output();
    assert!(raw.rfind("\x1b[?2004l") > raw.rfind("\x1b[?2004h"), "bracketed paste left on");
    assert!(raw.rfind("\x1b[?25h") > raw.rfind("\x1b[?25l"), "cursor left hidden");
    let session = s.session();
    let config: Value = serde_json::from_str(&std::fs::read_to_string(session.join("config.json")).unwrap()).unwrap();
    assert_eq!(config["max_turns"], Value::Null, "an interactive session's config");
    assert!(std::fs::read_to_string(session.join("prompt.md")).unwrap().contains("interactive session with a person"));
    assert!(s.model.user_texts(0)[0].ends_with("run it"), "the first message carries the context block before it");
    eprintln!("screen: {}", path.display());
}

#[test]
fn esc_stops_the_turn_and_keeps_what_was_read() {
    let s = Setup::new("tui-stop", vec![Step::Hang("partial answer".into()), say("after the stop")]);
    let mut t = s.start(&[]);
    t.wait_for("Ask anything");
    t.send("go\r");
    t.wait_for("partial answer");
    t.wait_for("esc to interrupt");
    t.send("\x1b");
    t.wait_for("Interrupted");
    terminal::save_screen("stopped", &t.screen());
    t.send("go on\r");
    t.wait_for("after the stop");
    t.wait_for("Worked for");
    quit(&mut t);
    let journal = s.journal();
    assert!(journal.iter().any(|e| e["kind"] == "interrupt"));
    assert!(journal.iter().any(|e| e["kind"] == "assistant" && e["text"] == "partial answer"));
    let second = s.model.request(1);
    let items = second["input"].as_array().unwrap();
    assert!(items.iter().any(|i| i["role"] == "assistant" && i["content"][0]["text"] == "partial answer"), "the cut reply goes on in the transcript");
}

#[test]
fn a_message_sent_while_the_model_works_reaches_its_next_step() {
    let s = Setup::new("tui-queue", vec![bash("sleep 2; echo slept"), say("got both")]);
    let mut t = s.start(&[]);
    t.wait_for("Ask anything");
    t.send("first\r");
    t.wait_for("$ sleep 2");
    t.send("also this\r");
    t.wait_for("↳ also this · at the next step");
    terminal::save_screen("queued", &t.screen());
    t.wait_for("got both");
    t.wait_for("Worked for");
    quit(&mut t);
    assert_eq!(s.model.user_texts(1).last().map(String::as_str), Some("also this"));
    assert!(s.journal().iter().any(|e| e["kind"] == "user" && e["text"] == "also this" && e["queued"] == true));
    assert!(t.vt.all().contains("› also this"), "the delivered message shows in the conversation");
}

#[test]
fn slash_commands_and_files_complete() {
    let s = Setup::new("tui-complete", vec![say("seen")]);
    std::fs::create_dir_all(s.scratch.work().join("src")).unwrap();
    std::fs::write(s.scratch.work().join("src/main.rs"), "").unwrap();
    let mut t = s.start(&[]);
    t.wait_for("Ask anything");
    t.send("/eff");
    t.wait_for("reasoning effort: low");
    t.send("\t");
    t.wait_for("› /effort");
    t.send("\x15look at @src/ma");
    t.wait_for("src/main.rs");
    terminal::save_screen("completion", &t.screen());
    t.send("\t");
    t.wait_for("› look at @src/main.rs");
    t.send("\r");
    t.wait_for("seen");
    t.send("/effort low\r");
    t.wait_for("Reasoning effort: low");
    quit(&mut t);
    assert!(s.model.user_texts(0)[0].ends_with("look at @src/main.rs "));
    let config: Value = serde_json::from_str(&std::fs::read_to_string(s.session().join("config.json")).unwrap()).unwrap();
    assert_eq!(config["reasoning_effort"], "low");
}

#[test]
fn continue_opens_the_last_session_with_its_conversation() {
    let s = Setup::new("tui-resume", vec![say("first answer"), say("second answer")]);
    let mut t = s.start(&[]);
    t.wait_for("Ask anything");
    t.send("hello\r");
    t.wait_for("Worked for");
    quit(&mut t);
    let mut t = s.start(&["-c"]);
    t.wait_for("Resumed · 1 model calls so far");
    let shown = t.vt.all();
    assert!(shown.contains("› hello") && shown.contains("first answer"), "{shown}");
    t.send("again\r");
    t.wait_for("second answer");
    terminal::save_screen("resumed", &t.screen());
    quit(&mut t);
    let sent = s.model.user_texts(1);
    assert!(sent.first().is_some_and(|m| m.ends_with("hello")) && sent.last().map(String::as_str) == Some("again"), "{sent:?}");
}

#[test]
fn cjk_text_moves_and_wraps_by_cells() {
    let s = Setup::new("tui-cjk", vec![say("收到")]);
    let mut t = s.start(&[]);
    t.wait_for("Ask anything");
    t.send("你好世界");
    t.send("\x1b[D\x1b[D");
    t.send("X");
    t.wait_for("你好X世界");
    t.settle();
    let row = t.vt.screen().iter().position(|l| l.contains("你好X世界")).unwrap();
    assert_eq!((t.vt.row, t.vt.col), (row, 10), "the cursor sits after X: 5 cells of frame, 4 of 你好, 1 of X");
    t.send("\x01");
    t.settle();
    assert_eq!(t.vt.col, 5);
    let long = "长".repeat(60);
    t.send(&format!("\x0b{long}"));
    t.wait_for("长长长");
    terminal::save_screen("cjk", &t.screen());
    t.send("\x15\x0b你好\r");
    t.wait_for("收到");
    quit(&mut t);
    assert!(s.model.user_texts(0)[0].ends_with("你好"));
}

#[test]
fn colours_follow_what_the_terminal_can_show() {
    let s = Setup::new("tui-colour", vec![]);
    let run = |extra: &[(&'static str, &str)]| {
        let mut env = s.env();
        env.retain(|(k, _)| *k != "TERM");
        env.extend(extra.iter().map(|(k, v)| (*k, v.to_string())));
        let mut t = Term::start(BIN, &[], &s.scratch.work(), &env, 80, 24);
        t.wait_for("Ask anything");
        quit(&mut t);
        t.raw_output()
    };
    let truecolor = run(&[("TERM", "xterm-256color"), ("COLORTERM", "truecolor")]);
    assert!(truecolor.contains("\x1b[38;2;"));
    let indexed = run(&[("TERM", "xterm-256color")]);
    assert!(indexed.contains("\x1b[38;5;") && !indexed.contains("\x1b[38;2;"));
    let basic = run(&[("TERM", "xterm")]);
    assert!(basic.contains(";94m") && !basic.contains("\x1b[38;"));
    let none = run(&[("TERM", "xterm-256color"), ("NO_COLOR", "1")]);
    assert!(!none.contains("\x1b[38;") && !none.contains("94m") && !none.contains("90m"), "NO_COLOR drew colours");
    assert!(none.contains("TokenCode"));
}
