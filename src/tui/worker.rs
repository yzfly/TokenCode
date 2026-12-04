//! The agent's own thread. `Agent` is single-threaded, so it lives here for the whole session and nowhere else; the
//! interface thread talks to it only through messages, the inbox (what is typed while a turn runs) and the
//! process-wide cancel flag. Stopping a turn sets the flag and sends this thread SIGINT, which cuts a network read
//! that is waiting (the handler is installed without SA_RESTART).

use crate::agent::{Agent, Inbox, Stop};
use crate::hooks::{self, SessionHooks};
use crate::providers::ProviderKind;
use crate::{cancel, pyjson, session};
use serde_json::{json, Map, Value};
use std::cell::RefCell;
use std::os::unix::thread::JoinHandleExt;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::mpsc::{channel, Receiver, Sender};
use std::time::Instant;

pub enum Cmd {
    Open(PathBuf),
    /// A message from the person; the first one of a fresh session gets the context block in front.
    Turn(String),
    /// Something the person shares between turns without asking for one (`!command` output).
    Share(String),
    /// Session settings: in the running agent and in its config.json.
    Config(Map<String, Value>),
    /// --model, --effort for a resumed session: this run only, not written to it.
    Override(Map<String, Value>),
    Quit,
}

pub enum Ev {
    Opened { dir: PathBuf, resumed: bool, cfg: Map<String, Value>, meta: Map<String, Value>, items: usize },
    OpenFailed(String),
    Observed(String, Value),
    /// The turn is over: "replied", "interrupted", "error", a stop condition.
    TurnEnd { status: String, summary: String, elapsed: f64 },
    /// Messages sent after the model's last step: they are the next message, sent now.
    Followup(String),
    /// Messages the model never took in (the turn failed or was stopped): back to the person.
    Returned(Vec<String>),
    Meta(Map<String, Value>),
}

pub struct Worker {
    tx: Sender<Cmd>,
    pub rx: Receiver<Ev>,
    handle: Option<std::thread::JoinHandle<()>>,
    pub inbox: Inbox,
}

impl Worker {
    pub fn start(cwd: PathBuf) -> Worker {
        let (tx, cmds) = channel::<Cmd>();
        let (evs, rx) = channel::<Ev>();
        let inbox: Inbox = Default::default();
        let shared = inbox.clone();
        let handle = std::thread::Builder::new()
            .name("tokencode-agent".into())
            .spawn(move || run(cwd, cmds, evs, shared))
            .expect("the agent thread starts");
        Worker { tx, rx, handle: Some(handle), inbox }
    }

    pub fn send(&self, cmd: Cmd) {
        let _ = self.tx.send(cmd);
    }

    pub fn interrupt(&self) {
        cancel::request();
        if let Some(h) = &self.handle {
            unsafe {
                libc::pthread_kill(h.as_pthread_t() as libc::pthread_t, libc::SIGINT);
            }
        }
    }

    pub fn queue(&self, text: &str) {
        self.inbox.lock().unwrap_or_else(|e| e.into_inner()).push((text.to_string(), Vec::new()));
    }

    /// The last queued message back, unless the model has taken it in already.
    pub fn unqueue(&self, text: &str) -> bool {
        let mut inbox = self.inbox.lock().unwrap_or_else(|e| e.into_inner());
        match inbox.iter().rposition(|(t, _)| t == text) {
            Some(i) => {
                inbox.remove(i);
                true
            }
            None => false,
        }
    }

    pub fn stop(&mut self) {
        let _ = self.tx.send(Cmd::Quit);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

fn post(tx: &Sender<Ev>, ev: Ev) {
    let _ = tx.send(ev);
    super::term::wake();
}

/// What the model had written of a reply when it was stopped, as a transcript item: it goes on from there.
fn said_item(provider: ProviderKind, text: &str) -> Value {
    match provider {
        ProviderKind::Responses => json!({"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": text}]}),
        ProviderKind::Chat => json!({"role": "assistant", "content": text}),
        ProviderKind::Anthropic => json!({"role": "assistant", "content": [{"type": "text", "text": text}]}),
    }
}

/// The reply being streamed, while its response is still open: what the person has read of it.
#[derive(Default)]
struct Said {
    text: String,
    open: bool,
}

struct Session {
    agent: Agent,
    dir: PathBuf,
    fresh: bool,
    said: Rc<RefCell<Said>>,
}

fn open(dir: &Path, cwd: &Path, tx: &Sender<Ev>, inbox: &Inbox) -> Result<Session, String> {
    let mut agent = Agent::open(dir).map_err(|e| format!("cannot open the session {}: {e}", dir.display()))?;
    agent.log_to_stderr = false;
    agent.login_hint = "`tokencode login`".into();
    let resumed = agent.start()?;
    let workdir = agent.cfg.text("workdir").map(PathBuf::from).unwrap_or_else(|| cwd.to_path_buf());
    agent.hooks = Some(SessionHooks::attach(dir, &workdir));
    agent.inbox = inbox.clone();
    let said: Rc<RefCell<Said>> = Default::default();
    let (seen, events) = (said.clone(), tx.clone());
    agent.set_observer(Box::new(move |kind, data| {
        let mut said = seen.borrow_mut();
        match kind {
            "model_call" => *said = Said { text: String::new(), open: true },
            "stream" if data["event"] == "response.output_text.delta" => {
                said.text.push_str(data["data"]["delta"].as_str().unwrap_or_default());
            }
            "stream" if data["event"] == "response.completed" => said.open = false,
            "tool_start" => said.open = false,
            "retry" | "transport_fallback" | "compaction_start" | "compaction" | "compaction_failed" => said.text.clear(),
            _ => {}
        }
        drop(said);
        post(&events, Ev::Observed(kind.to_string(), data.clone()));
    }));
    let fresh = !resumed || agent.items.is_empty();
    post(
        tx,
        Ev::Opened { dir: dir.to_path_buf(), resumed, cfg: agent.cfg.0.clone(), meta: agent.meta.clone(), items: agent.items.len() },
    );
    Ok(Session { agent, dir: dir.to_path_buf(), fresh, said })
}

fn run(cwd: PathBuf, cmds: Receiver<Cmd>, tx: Sender<Ev>, inbox: Inbox) {
    let mut current: Option<Session> = None;
    for cmd in cmds {
        match cmd {
            Cmd::Quit => break,
            Cmd::Open(dir) => {
                current = None;
                match open(&dir, &cwd, &tx, &inbox) {
                    Ok(s) => current = Some(s),
                    Err(e) => post(&tx, Ev::OpenFailed(e)),
                }
            }
            Cmd::Turn(text) => {
                if let Some(s) = current.as_mut() {
                    turn(s, text, &cwd, &tx, &inbox);
                    post(&tx, Ev::Meta(s.agent.meta.clone()));
                }
            }
            Cmd::Share(text) => {
                if let Some(s) = current.as_mut() {
                    let agent = &mut s.agent;
                    agent.load_transcript_if_edited("between turns");
                    let item = agent.provider.user_text(&text);
                    agent.items.push(item);
                    agent.journal("user", json!({"text": text, "context_only": true}));
                    agent.save_transcript(true);
                }
            }
            Cmd::Override(changes) => {
                if let Some(s) = current.as_mut() {
                    s.agent.cfg.update(&changes);
                }
            }
            Cmd::Config(changes) => {
                if let Some(s) = current.as_mut() {
                    s.agent.cfg.update(&changes);
                    let path = s.dir.join("config.json");
                    let mut cfg = crate::home::read_json(&path).and_then(|v| v.as_object().cloned()).unwrap_or_default();
                    cfg.extend(changes);
                    let _ = std::fs::write(&path, pyjson::indented_ascii(&Value::Object(cfg)) + "\n");
                }
            }
        }
    }
}

fn take_all(inbox: &Inbox) -> Vec<String> {
    std::mem::take(&mut *inbox.lock().unwrap_or_else(|e| e.into_inner())).into_iter().map(|(text, _)| text).collect()
}

fn turn(s: &mut Session, text: String, cwd: &Path, tx: &Sender<Ev>, inbox: &Inbox) {
    cancel::clear();
    let mut message = text;
    loop {
        if s.fresh {
            let trusted = s.agent.cfg.get("project_instructions") != &Value::Bool(false);
            message = session::context_block(cwd, trusted) + &message;
            s.fresh = false;
        }
        *s.said.borrow_mut() = Said::default();
        let t0 = Instant::now();
        let result = s.agent.submit(&message);
        let elapsed = t0.elapsed().as_secs_f64();
        match result {
            Ok(outcome) => {
                let ok = matches!(outcome.status.as_str(), "replied" | "done");
                let mut payload = Map::new();
                payload.insert("session".into(), json!(s.dir.file_name().map(|n| n.to_string_lossy().into_owned())));
                payload.insert("cwd".into(), json!(cwd.display().to_string()));
                payload.insert("status".into(), json!(outcome.status));
                payload.insert("elapsed_s".into(), json!(pyjson::round(elapsed, 1)));
                hooks::run_event("post_turn", payload, Some(cwd), false);
                post(tx, Ev::TurnEnd { status: outcome.status, summary: outcome.summary, elapsed });
                let leftovers = take_all(inbox);
                if ok && !leftovers.is_empty() {
                    message = leftovers.join("\n\n");
                    post(tx, Ev::Followup(message.clone()));
                    continue;
                }
                if !leftovers.is_empty() {
                    post(tx, Ev::Returned(leftovers));
                }
            }
            Err(Stop::Cancelled) => {
                let said = std::mem::take(&mut *s.said.borrow_mut());
                let cut = said.text.trim().to_string();
                let kept = !cut.is_empty() && said.open;
                if kept {
                    s.agent.journal("assistant", json!({"text": cut}));
                }
                s.agent.interrupted();
                if kept {
                    let item = said_item(s.agent.provider, &cut);
                    s.agent.items.push(item);
                    s.agent.save_transcript(true);
                    s.agent.save_meta();
                }
                post(tx, Ev::TurnEnd { status: "interrupted".into(), summary: String::new(), elapsed });
                let pending = take_all(inbox);
                if !pending.is_empty() {
                    post(tx, Ev::Returned(pending));
                }
            }
            Err(Stop::Model(err)) => {
                post(tx, Ev::TurnEnd { status: "error".into(), summary: err.to_string(), elapsed });
                let pending = take_all(inbox);
                if !pending.is_empty() {
                    post(tx, Ev::Returned(pending));
                }
            }
            Err(Stop::NeedLogin(m)) => {
                post(tx, Ev::TurnEnd { status: "error".into(), summary: m, elapsed });
                let pending = take_all(inbox);
                if !pending.is_empty() {
                    post(tx, Ev::Returned(pending));
                }
            }
        }
        cancel::clear();
        return;
    }
}
