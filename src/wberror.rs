//! The workbench's error (a message and the HTTP status it is answered with) and the helpers that run git and other
//! programs for the person's actions in the browser (workbench.py's WorkbenchError, require, run, git, git_root).
#![allow(dead_code)]

use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

#[derive(Debug, Clone, PartialEq)]
pub struct WorkbenchError {
    pub message: String,
    pub status: u16,
}

impl WorkbenchError {
    pub fn new(message: impl Into<String>, status: u16) -> WorkbenchError {
        WorkbenchError { message: message.into(), status }
    }
}

impl std::fmt::Display for WorkbenchError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for WorkbenchError {}

pub fn require(condition: bool, message: impl Into<String>, status: u16) -> Result<(), WorkbenchError> {
    if condition {
        Ok(())
    } else {
        Err(WorkbenchError::new(message, status))
    }
}

pub const GIT: [&str; 5] = ["git", "-c", "core.fsmonitor=false", "-c", "credential.interactive=false"];

/// The environment with no GIT_* variable: a git started from inside a hook or another git must not act on that one's
/// repository.
pub fn without_git_env(command: &mut Command) -> &mut Command {
    for (key, _) in std::env::vars_os() {
        if key.to_string_lossy().starts_with("GIT_") {
            command.env_remove(key);
        }
    }
    command
}

/// `subprocess.run(..., capture_output=True, timeout=...)`: None when it ran out of time (the program is killed).
pub fn output_within(command: &mut Command, timeout: Duration) -> io::Result<Option<Output>> {
    let mut child = command.stdout(Stdio::piped()).stderr(Stdio::piped()).spawn()?;
    let drain = |pipe: Option<Box<dyn Read + Send>>| {
        std::thread::spawn(move || {
            let mut buf = Vec::new();
            if let Some(mut pipe) = pipe {
                let _ = pipe.read_to_end(&mut buf);
            }
            buf
        })
    };
    let stdout = drain(child.stdout.take().map(|p| Box::new(p) as Box<dyn Read + Send>));
    let stderr = drain(child.stderr.take().map(|p| Box::new(p) as Box<dyn Read + Send>));
    let deadline = Instant::now() + timeout;
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            // a program it started may hold the pipes open: the readers are left to finish on their own
            return Ok(None);
        }
        std::thread::sleep(Duration::from_millis(10));
    };
    Ok(Some(Output { status, stdout: stdout.join().unwrap_or_default(), stderr: stderr.join().unwrap_or_default() }))
}

fn last_chars(text: &str, n: usize) -> &str {
    let count = text.chars().count();
    match text.char_indices().nth(count.saturating_sub(n)) {
        Some((at, _)) if count > n => &text[at..],
        _ => text,
    }
}

fn first_chars(text: &str, n: usize) -> &str {
    text.char_indices().nth(n).map_or(text, |(at, _)| &text[..at])
}

pub fn run<S: AsRef<str>>(cwd: &Path, args: &[S], timeout: u64) -> Result<String, WorkbenchError> {
    let args: Vec<&str> = args.iter().map(AsRef::as_ref).collect();
    let mut command = Command::new(args[0]);
    without_git_env(&mut command)
        .args(&args[1..])
        .current_dir(cwd)
        .stdin(Stdio::null())
        .env("GIT_LITERAL_PATHSPECS", "1")
        .env("GIT_TERMINAL_PROMPT", "0");
    let out = match output_within(&mut command, Duration::from_secs(timeout)) {
        Ok(Some(out)) => out,
        Ok(None) => {
            return Err(WorkbenchError::new(
                "The operation timed out. Check the terminal before trying it again.",
                409,
            ))
        }
        Err(_) => return Err(WorkbenchError::new(format!("Could not start {}. Is it installed?", args[0]), 409)),
    };
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
    if !out.status.success() {
        let text = [stderr.as_str(), stdout.as_str()].into_iter().find(|t| !t.is_empty());
        return Err(WorkbenchError::new(last_chars(text.unwrap_or("The operation failed."), 4000), 409));
    }
    Ok(first_chars(&stdout, 1_000_000).to_string())
}

pub fn git<S: AsRef<str>>(cwd: &Path, args: &[S], timeout: u64) -> Result<String, WorkbenchError> {
    let mut all: Vec<&str> = GIT.to_vec();
    all.extend(args.iter().map(AsRef::as_ref));
    run(cwd, &all, timeout)
}

pub fn git_root(cwd: &Path) -> Result<PathBuf, WorkbenchError> {
    let top = PathBuf::from(git(cwd, &["rev-parse", "--show-toplevel"], 20)?.trim());
    Ok(top.canonicalize().unwrap_or(top))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_failure_is_a_409_with_the_end_of_what_it_said() {
        let dir = std::env::temp_dir();
        let err = run(&dir, &["sh", "-c", "echo out; echo boom >&2; exit 3"], 20).unwrap_err();
        assert_eq!(err, WorkbenchError::new("boom\n", 409));
        let err = run(&dir, &["sh", "-c", "exit 1"], 20).unwrap_err();
        assert_eq!(err.message, "The operation failed.");
        assert_eq!(run(&dir, &["sh", "-c", "printf ok"], 20).unwrap(), "ok");
    }

    #[test]
    fn a_missing_program_and_a_timeout_are_explained() {
        let dir = std::env::temp_dir();
        let err = run(&dir, &["no-such-program-anywhere"], 20).unwrap_err();
        assert_eq!(err, WorkbenchError::new("Could not start no-such-program-anywhere. Is it installed?", 409));
        let started = Instant::now();
        let err = run(&dir, &["sleep", "5"], 1).unwrap_err();
        assert_eq!(err.message, "The operation timed out. Check the terminal before trying it again.");
        assert!(started.elapsed() < Duration::from_secs(4));
    }

    #[test]
    fn git_sees_no_git_variables_and_takes_paths_literally() {
        let dir = std::env::temp_dir();
        let out = run(&dir, &["sh", "-c", "env | grep ^GIT_ | sort"], 20).unwrap();
        assert_eq!(out, "GIT_LITERAL_PATHSPECS=1\nGIT_TERMINAL_PROMPT=0\n");
        assert!(require(true, "x", 400).is_ok());
        assert_eq!(require(false, "Name the branch.", 400).unwrap_err().status, 400);
    }
}
