//! The command line. `tokencode [options] -p TASK` runs the agent headless, `tokencode` alone the interactive session;
//! the first word picks a subcommand.
//!
//! Subcommands are dispatched in `main` below.

mod print;

use crate::account;
use crate::providers::NAMES as PROVIDERS;

pub const VERSION: &str = env!("CARGO_PKG_VERSION");
const EFFORTS: [&str; 5] = ["low", "medium", "high", "xhigh", "max"];
const USAGE: &str = "usage: tokencode [MESSAGE | -p TASK] [--json] [-c | --resume [SESSION]] [--fork] [--model MODEL] [--effort LEVEL]
                 [--provider {openai-responses,anthropic,openai-chat}] [--api-base URL] [--api-key-env NAME]

A Rust port of the FreeHand agent harness. Sessions live in $FREEHAND_HOME (default ~/.freehand), shared with freehand.

  MESSAGE                without -p: the interactive session, starting with MESSAGE
  -p, --print TASK       run TASK headless; activity goes to stderr, the final reply to stdout (`-p -` reads stdin)
  --json                 with -p: one JSON event per line on stdout (text, tool_start, tool_end, context_edit, ...,
                         then result)
  -c, --continue         continue the most recent session in this directory (TASK is its next message)
  --resume [SESSION]     continue a session by ID (a unique prefix); without an ID, like --continue
  --fork                 with --resume or -c: go on in a copy of the session, leaving it as it was
  --model MODEL          model for this session
  --effort LEVEL         reasoning effort: low, medium, high, xhigh or max
  --provider NAME        the model API: openai-responses (default), anthropic or openai-chat (needs --api-base)
  --api-base URL         API base URL, e.g. https://openrouter.ai/api/v1 for --provider openai-chat
  --api-key-env NAME     environment variable that holds the API key
  -V, --version

commands (each takes --help):
  login [SERVICE]        sign in with ChatGPT, or save an API key for a service
  logout [SERVICE]       sign out of ChatGPT, or forget a saved API key
  status                 who is signed in and what new sessions use
  models                 the models the provider offers (--sync updates prices and context windows)
  sessions               list, export or remove sessions
  trace [SESSION]        rebuild and verify a session's call trace
  stats                  tokens used and their cost at API prices
  mcp                    list, add, remove and call MCP servers
  skills                 the skills a session started here is told about
  runtime                run the session in $FREEHAND_SESSION, as FreeHand's task container does";

/// What `tokencode` was asked to do without a subcommand.
#[derive(Default, Debug)]
pub struct RunArgs {
    pub task: Option<String>,
    pub json: bool,
    pub cont: bool,
    /// `--resume` alone is `Some("")`.
    pub resume: Option<String>,
    pub fork: bool,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub provider: Option<String>,
    pub api_base: Option<String>,
    pub api_key_env: Option<String>,
    /// `tokencode "fix the test"`: the interactive session's first message.
    pub first: Option<String>,
}

fn parse_run(argv: &[String]) -> Result<RunArgs, String> {
    let mut args = RunArgs::default();
    let mut i = 0;
    while i < argv.len() {
        let flag = argv[i].as_str();
        let (name, inline) = match flag.split_once('=') {
            Some((n, v)) if n.starts_with("--") => (n, Some(v.to_string())),
            _ => (flag, None),
        };
        let value = |i: &mut usize| -> Result<String, String> {
            if let Some(v) = inline.clone() {
                return Ok(v);
            }
            *i += 1;
            argv.get(*i).cloned().ok_or_else(|| format!("argument {name}: expected one argument"))
        };
        match name {
            "-p" | "--print" => args.task = Some(value(&mut i)?),
            "--json" => args.json = true,
            "-c" | "--continue" => args.cont = true,
            "--fork" | "--fork-session" => args.fork = true,
            "--resume" => {
                args.resume = Some(match inline.clone() {
                    Some(v) => v,
                    None if argv.get(i + 1).is_some_and(|v| !v.starts_with('-')) => {
                        i += 1;
                        argv[i].clone()
                    }
                    None => String::new(),
                })
            }
            "--model" => args.model = Some(value(&mut i)?),
            "--effort" => {
                let v = value(&mut i)?;
                if !EFFORTS.contains(&v.as_str()) {
                    return Err(format!("argument --effort: invalid choice: '{v}' (choose from {})", EFFORTS.join(", ")));
                }
                args.effort = Some(v);
            }
            "--provider" => {
                let v = value(&mut i)?;
                if !PROVIDERS.contains(&v.as_str()) {
                    return Err(format!("argument --provider: invalid choice: '{v}' (choose from {})", PROVIDERS.join(", ")));
                }
                args.provider = Some(v);
            }
            "--api-base" => args.api_base = Some(value(&mut i)?),
            "--api-key-env" => args.api_key_env = Some(value(&mut i)?),
            other if other.starts_with('-') => return Err(format!("unrecognized arguments: {other}")),
            other => {
                if args.task.is_some() || args.first.is_some() {
                    return Err(format!("give the task once: after -p, or as '{other}' without -p"));
                }
                args.first = Some(other.to_string());
            }
        }
        i += 1;
    }
    Ok(args)
}

pub fn main(argv: Vec<String>) -> i32 {
    match argv.first().map(String::as_str) {
        Some("-V" | "--version") => {
            println!("tokencode {VERSION}");
            return 0;
        }
        Some("-h" | "--help") => {
            println!("{USAGE}");
            return 0;
        }
        Some("runtime") if argv[1..].iter().any(|a| a == "-h" || a == "--help") => {
            println!("usage: tokencode runtime   (runs the session in $FREEHAND_SESSION, default /freehand)");
            return 0;
        }
        Some("runtime") => return runtime(),
        Some("_turn") => return crate::turn::run(&argv[1..]),
        Some("_oneshot") => return crate::suggestions::run(&argv[1..]),
        _ => {}
    }
    if let Err(problem) = crate::settings::read_settings() {
        // Going on would mean the defaults, and writing over the file.
        eprintln!("{problem}");
        return 2;
    }
    if let Some((run, usage)) = argv.first().and_then(|name| subcommand(name)) {
        let rest = &argv[1..];
        if !usage.is_empty() && rest.iter().any(|a| a == "-h" || a == "--help") {
            println!("{usage}");
            return 0;
        }
        return run(rest);
    }
    let mut args = match parse_run(&argv) {
        Ok(args) => args,
        Err(problem) => {
            eprintln!("{USAGE}\nmini: error: {problem}");
            return 2;
        }
    };
    if args.provider.as_deref() == Some("openai-chat") && !(args.api_base.is_some() && args.model.is_some()) {
        eprintln!("--provider openai-chat needs --api-base and --model (for example --api-base https://openrouter.ai/api/v1 --model <model id> --api-key-env OPENROUTER_API_KEY).");
        return 2;
    }
    if args.task.is_some() && args.first.is_some() {
        eprintln!("{USAGE}\nmini: error: give the task once: after -p, or without -p");
        return 2;
    }
    match args.task.clone() {
        Some(task) => print::run(task, args),
        None => {
            let first = args.first.take();
            crate::tui::run(args, first)
        }
    }
}

/// A subcommand and its usage; an empty usage means the command prints its own (`mcp`).
fn subcommand(name: &str) -> Option<(fn(&[String]) -> i32, String)> {
    let services = || {
        let names: Vec<&str> = std::iter::once("chatgpt").chain(crate::connections::services().map(|s| s.name)).collect();
        format!("[{{{}}}]", names.join(","))
    };
    let found: (fn(&[String]) -> i32, String) = match name {
        "login" => (
            account::run_login,
            format!("usage: tokencode login [--key-env NAME] [--default] [--new-account] [--port PORT] [--no-browser] {}", services()),
        ),
        "logout" => (account::run_logout, format!("usage: tokencode logout [--key-env NAME] {}", services())),
        "status" => (account::run_status, "usage: tokencode status".into()),
        "models" => (
            account::run_models,
            format!("usage: tokencode models [--provider {{{}}}] [--sync] [--catalog-url CATALOG_URL]", PROVIDERS.join(",")),
        ),
        "sessions" => (
            crate::sessions::run,
            "usage: tokencode sessions [--all] [--limit LIMIT] [-o OUTPUT] [--html] [-y] [{list,export,rm}] [id]".into(),
        ),
        "trace" => (crate::tracecmd::run, "usage: tokencode trace [--request REQUEST] [--verify] [-o OUTPUT] [id]".into()),
        "stats" => (crate::stats::run, "usage: tokencode stats [--days DAYS] [--by-model]".into()),
        "mcp" => (crate::mcp::run, String::new()),
        "skills" => (crate::skills::run, "usage: tokencode skills".into()),
        "web" => (crate::server::run, "usage: tokencode web [--port PORT] [--no-open] [--json]".into()),
        _ => return None,
    };
    Some(found)
}

/// Container mode, as FreeHand's runtime/agent.py runs in a task container: the session directory is
/// $FREEHAND_SESSION (default /freehand), laid out by whoever started it (prompt.md, config.json, task.md).
fn runtime() -> i32 {
    crate::cancel::install_sigint();
    let root = std::env::var("FREEHAND_SESSION").ok().filter(|s| !s.is_empty()).unwrap_or_else(|| "/freehand".into());
    let mut agent = match crate::agent::Agent::open(std::path::Path::new(&root)) {
        Ok(agent) => agent,
        Err(e) => {
            eprintln!("cannot open the session {root}: {e}");
            return 1;
        }
    };
    // As in FreeHand's container mode, anything that stops the run early, Ctrl-C included, is recorded as a crash.
    match agent.run() {
        Ok(rc) => rc,
        Err(crate::agent::Stop::Cancelled) => {
            agent.crashed("KeyboardInterrupt");
            1
        }
        Err(stop) => {
            agent.crashed(&format!("{stop:?}"));
            1
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(args: &[&str]) -> Result<RunArgs, String> {
        parse_run(&args.iter().map(|s| s.to_string()).collect::<Vec<_>>())
    }

    #[test]
    fn resume_takes_an_optional_id() {
        assert_eq!(parse(&["--resume", "-p", "x"]).unwrap().resume.as_deref(), Some(""));
        assert_eq!(parse(&["--resume", "2026", "-p", "x"]).unwrap().resume.as_deref(), Some("2026"));
        assert_eq!(parse(&["--resume=ab", "-p", "x"]).unwrap().resume.as_deref(), Some("ab"));
    }

    #[test]
    fn choices_are_checked() {
        assert!(parse(&["--effort", "huge"]).is_err());
        assert!(parse(&["--provider", "x"]).is_err());
        assert_eq!(parse(&["--provider", "anthropic", "-p", "t"]).unwrap().provider.as_deref(), Some("anthropic"));
    }
}
