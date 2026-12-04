//! Per-turn snapshots of the working directory, for /undo.
//!
//! Every folder worked in has one private git repository under ~/.freehand/snapshots/, shared by all its sessions: its
//! work tree is the folder, and before every turn the current files are committed there; /undo compares that
//! checkpoint with the files now and restores what the turn changed. A session only keeps the list of its own
//! checkpoints (snapshots.json), so a second session in a folder adds what changed, not another copy of everything.
//! In a git repository the private one borrows the project's object store (objects/info/alternates): files the
//! project has committed are already there and are not stored again. Nothing is ever written to the project's own
//! repository, index or branches. Files the project's .gitignore excludes are not snapshotted (and so not restored).
//! Sessions from before this keep their own <session>/snapshots.git.
//!
//! Methods take `&mut self`: a caller that reaches one `Snapshots` from several threads (a diff asked for while a
//! turn checkpoints) shares it as `Mutex<Snapshots>`. Other processes are kept out by the file lock in the store.
#![allow(dead_code)]

use crate::home;
use crate::pyjson;
use crate::wberror::{output_within, without_git_env};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

pub const TIMEOUT_S: u64 = 30;
// Left out of snapshots: a file larger than this (data, media, archives: rarely what a turn edits, and copying them
// into every session cost seconds before the first model call and hundreds of megabytes per session), and what
// can be made again. A file once left out stays out for the session, so undo never mistakes it for a new file.
pub const MAX_FILE_BYTES: u64 = 1024 * 1024;
pub const ALWAYS_LEFT_OUT: [&str; 10] = [
    "node_modules/", ".venv/", "venv/", "__pycache__/", "*.pyc", ".mypy_cache/", ".pytest_cache/", ".ruff_cache/",
    ".tox/", ".DS_Store",
];
// The project's own .git/config is read by rev-parse here, and core.fsmonitor there would run a command it names.
// core.quotePath=false: paths as they are (说明.md, not "\350…").
const GIT: [&str; 5] = ["git", "-c", "core.fsmonitor=false", "-c", "core.quotePath=false"];
const IDENTITY: [&str; 6] =
    ["-c", "user.name=freehand", "-c", "user.email=freehand@localhost", "-c", "commit.gpgsign=false"];

#[derive(Debug, Clone, PartialEq)]
pub struct SnapshotError(pub String);

impl std::fmt::Display for SnapshotError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for SnapshotError {}

impl From<io::Error> for SnapshotError {
    fn from(err: io::Error) -> SnapshotError {
        SnapshotError(err.to_string())
    }
}

pub type Change = (String, String);

/// Path.resolve(): the real path when there is one, else the path as given.
fn resolve(path: &Path) -> PathBuf {
    path.canonicalize().unwrap_or_else(|_| path.to_path_buf())
}

fn first_chars(text: &str, n: usize) -> &str {
    text.char_indices().nth(n).map_or(text, |(at, _)| &text[..at])
}

/// The folder's snapshot repository, shared by every session that works in it.
pub fn store_for(workdir: &Path) -> PathBuf {
    let resolved = resolve(workdir);
    let key = home::sha256_hex(resolved.as_os_str().as_encoded_bytes());
    let name = resolved.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let name = if name.is_empty() { "root".to_string() } else { name };
    home::home().join("snapshots").join(format!("{name}-{}", &key[..16]))
}

/// A path as a gitignore pattern that matches only itself.
fn literal(path: &str) -> String {
    let mut out = String::new();
    for ch in path.chars() {
        if "*?[]\\!#".contains(ch) {
            out.push('\\');
        }
        out.push(ch);
    }
    if out.ends_with(' ') {
        out.pop();
        out.push_str("\\ ");
    }
    out
}

fn pairs(out: &str) -> Vec<Change> {
    let parts: Vec<&str> = out.split('\0').filter(|p| !p.is_empty()).collect();
    parts.chunks_exact(2).map(|c| (c[0].to_string(), c[1].to_string())).collect()
}

fn commit_of(entry: &Value) -> &str {
    entry.get("commit").and_then(Value::as_str).unwrap_or("")
}

fn number(entry: &Value, key: &str, default: f64) -> f64 {
    entry.get(key).and_then(Value::as_f64).unwrap_or(default)
}

pub struct Snapshots {
    pub git_dir: PathBuf,
    pub index: PathBuf,
    pub workdir: PathBuf,
    pub disabled: Option<String>,
    pub left_out: usize,
    held: usize,
}

impl Snapshots {
    pub fn new(session_dir: &Path, workdir: &Path) -> Snapshots {
        let own = session_dir.join("snapshots.git");
        let git_dir = if own.join("HEAD").exists() { own } else { store_for(workdir) };
        let resolved = resolve(workdir);
        let disabled = (resolved == resolve(&home::user_home()) || resolved == Path::new("/"))
            .then(|| format!("undo is off when working directly in {}", workdir.display()));
        Snapshots {
            git_dir,
            index: session_dir.join("snapshots.json"),
            workdir: workdir.to_path_buf(),
            disabled,
            left_out: 0,
            held: 0,
        }
    }

    /// One git at a time in the repository, across processes (the terminal and the browser may work in the same
    /// folder at once); nested calls hold the lock already.
    fn locked<T>(&mut self, f: impl FnOnce(&mut Self) -> Result<T, SnapshotError>) -> Result<T, SnapshotError> {
        if self.held > 0 {
            self.held += 1;
            let out = f(self);
            self.held -= 1;
            return out;
        }
        fs::create_dir_all(&self.git_dir)?;
        let file = fs::OpenOptions::new().create(true).append(true).read(true).open(self.git_dir.join("freehand.lock"))?;
        // no flock: the caller's Mutex still keeps this process's threads apart
        unsafe { libc::flock(std::os::unix::io::AsRawFd::as_raw_fd(&file), libc::LOCK_EX) };
        self.held = 1;
        let out = f(self);
        self.held = 0;
        drop(file);
        out
    }

    fn git(&mut self, args: &[&str], check: bool) -> Result<String, SnapshotError> {
        let mut git_dir = OsString::from("--git-dir=");
        git_dir.push(&self.git_dir);
        let mut work_tree = OsString::from("--work-tree=");
        work_tree.push(&self.workdir);
        let mut command = Command::new(GIT[0]);
        without_git_env(&mut command)
            .args(&GIT[1..])
            .arg(git_dir)
            .arg(work_tree)
            .args(IDENTITY)
            .args(args)
            .current_dir(&self.workdir)
            .stdin(Stdio::null());
        let out = self.locked(|_| match output_within(&mut command, Duration::from_secs(TIMEOUT_S)) {
            Ok(Some(out)) => Ok(out),
            Ok(None) => Err(SnapshotError(format!("snapshot took longer than {TIMEOUT_S}s (too many files?)"))),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Err(SnapshotError("git is not installed".into())),
            Err(e) => Err(e.into()),
        })?;
        let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
        if check && !out.status.success() {
            let stderr = String::from_utf8_lossy(&out.stderr);
            let text = if stderr.is_empty() { stdout.as_str() } else { &stderr };
            return Err(SnapshotError(first_chars(text.trim(), 500).to_string()));
        }
        Ok(stdout)
    }

    pub fn entries(&self) -> Vec<Value> {
        match home::read_json(&self.index) {
            Some(Value::Array(entries)) => entries,
            _ => Vec::new(),
        }
    }

    fn save(&self, entries: &[Value]) -> Result<(), SnapshotError> {
        fs::write(&self.index, pyjson::indented_ascii(&Value::Array(entries.to_vec())) + "\n")?;
        Ok(())
    }

    fn commit(&mut self, message: &str) -> Result<String, SnapshotError> {
        self.locked(|s| {
            if !s.git_dir.join("HEAD").exists() {
                s.git(&["init", "-q"], true)?;
                let info = s.git_dir.join("info");
                if !info.is_dir() {
                    fs::create_dir(&info)?;
                }
                let mut exclude = fs::OpenOptions::new().create(true).append(true).open(info.join("exclude"))?;
                exclude.write_all((ALWAYS_LEFT_OUT.join("\n") + "\n").as_bytes())?;
                fs::write(s.git_dir.join("workdir"), format!("{}\n", resolve(&s.workdir).display()))?;
                s.borrow_objects()?;
            }
            s.leave_out_large()?;
            s.git(&["add", "-A"], true)?;
            s.git(&["commit", "-q", "--allow-empty", "--no-verify", "-m", message], true)?;
            Ok(s.git(&["rev-parse", "HEAD"], true)?.trim().to_string())
        })
    }

    /// In a git repository: read the project's objects instead of storing a copy (never written to).
    fn borrow_objects(&mut self) -> Result<(), SnapshotError> {
        let mut command = Command::new(GIT[0]);
        without_git_env(&mut command)
            .args(&GIT[1..])
            .args(["rev-parse", "--git-common-dir"])
            .current_dir(&self.workdir)
            .stdin(Stdio::null());
        let Ok(Some(out)) = output_within(&mut command, Duration::from_secs(TIMEOUT_S)) else {
            return Ok(());
        };
        let common = if out.status.success() { String::from_utf8_lossy(&out.stdout).trim().to_string() } else { String::new() };
        if common.is_empty() {
            return Ok(());
        }
        let objects = resolve(&self.workdir.join(&common)).join("objects");
        if objects.is_dir() && resolve(&objects) != resolve(&self.git_dir.join("objects")) {
            fs::create_dir_all(self.git_dir.join("objects").join("info"))?;
            fs::write(self.git_dir.join("objects").join("info").join("alternates"), format!("{}\n", objects.display()))?;
        }
        Ok(())
    }

    /// Files not in the snapshots yet that are larger than MAX_FILE_BYTES: excluded for good (see above).
    fn leave_out_large(&mut self) -> Result<(), SnapshotError> {
        let listed = self.git(&["ls-files", "--others", "--exclude-standard", "-z"], true)?;
        let big: Vec<&str> = listed
            .split('\0')
            .filter(|path| !path.is_empty())
            .filter(|path| fs::metadata(self.workdir.join(path)).is_ok_and(|m| m.len() > MAX_FILE_BYTES))
            .collect();
        if !big.is_empty() {
            let mut exclude =
                fs::OpenOptions::new().create(true).append(true).open(self.git_dir.join("info").join("exclude"))?;
            let lines: String = big.iter().map(|p| format!("/{}\n", literal(p))).collect();
            exclude.write_all(lines.as_bytes())?;
        }
        self.left_out += big.len();
        Ok(())
    }

    /// Record the files as they are before a turn. Returns the commit, or None when undo is unavailable.
    pub fn checkpoint(&mut self, label: &str) -> Option<String> {
        if self.disabled.is_some() {
            return None;
        }
        let label = first_chars(label, 200);
        let recorded = self.commit(&format!("before: {label}")).and_then(|commit| {
            let mut entries = self.entries();
            let owner = self.index.parent().and_then(Path::file_name).map(|n| n.to_string_lossy().into_owned());
            entries.push(json!({"commit": commit, "label": label, "time": home::now(), "owner": owner.unwrap_or_default()}));
            self.save(&entries)?;
            Ok(commit)
        });
        match recorded {
            Ok(commit) => Some(commit),
            Err(exc) => {
                self.disabled = Some(format!("undo is off for this session: {exc}"));
                None
            }
        }
    }

    /// Record the end of a turn, so undo cannot claim later edits as that turn's work.
    pub fn finish(&mut self, commit: &str, end: &str) -> Result<(), SnapshotError> {
        self.locked(|s| {
            let mut entries = s.entries();
            for entry in entries.iter_mut().filter(|e| commit_of(e) == commit) {
                if let Some(entry) = entry.as_object_mut() {
                    entry.insert("end".into(), json!(end));
                    entry.insert("end_time".into(), json!(home::now()));
                }
            }
            s.save(&entries)
        })
    }

    fn name_status(&mut self, from: &str, to: &str) -> Result<Vec<Change>, SnapshotError> {
        Ok(pairs(&self.git(&["diff", "--name-status", "--no-renames", "-z", from, to], true)?))
    }

    fn safe_changes(&mut self, entries: &[Value]) -> Result<Option<Vec<Change>>, SnapshotError> {
        let ended = |e: &Value| e.get("end").is_some_and(|v| !v.is_null() && v != "" && v != false);
        if entries.is_empty() || !entries.iter().all(ended) {
            return Ok(None); // Older snapshots have no end boundary; their original semantics are retained.
        }
        let (first, last) = (&entries[0], &entries[entries.len() - 1]);
        // Checkpoints can overlap across processes. A whole-folder snapshot cannot establish authorship then.
        let ours: HashSet<&str> = entries.iter().map(commit_of).collect();
        let root = self.index.parent().and_then(Path::parent).map(Path::to_path_buf).unwrap_or_default();
        let workdir = resolve(&self.workdir);
        for dir in fs::read_dir(&root).into_iter().flatten().flatten() {
            let index = dir.path().join("snapshots.json");
            if index == self.index || !index.exists() {
                continue;
            }
            let (Some(others), Some(cfg)) = (home::read_json(&index), home::read_json(&dir.path().join("config.json")))
            else {
                continue;
            };
            let cfg_workdir = cfg.get("workdir").and_then(Value::as_str).filter(|w| !w.is_empty()).unwrap_or("/");
            if resolve(Path::new(cfg_workdir)) != workdir {
                continue;
            }
            let name = dir.file_name().to_string_lossy().into_owned();
            for other in others.as_array().into_iter().flatten() {
                if other.get("owner").and_then(Value::as_str) != Some(name.as_str()) || ours.contains(commit_of(other)) {
                    continue;
                }
                if number(other, "time", 0.0) < number(last, "end_time", 0.0)
                    && number(other, "end_time", f64::INFINITY) > number(first, "time", 0.0)
                {
                    return Err(SnapshotError(
                        "Another session overlapped this turn in the same folder. Authorship is ambiguous; review \
                         the diff and restore individual changes in Git, or use separate worktrees for parallel work."
                            .into(),
                    ));
                }
            }
        }
        let mut owned = HashSet::new();
        for entry in entries {
            let end = entry.get("end").and_then(Value::as_str).unwrap_or("").to_string();
            owned.extend(self.name_status(commit_of(entry), &end)?.into_iter().map(|(_, p)| p));
        }
        let now = self.commit("before safe restore")?;
        let last_end = last.get("end").and_then(Value::as_str).unwrap_or("").to_string();
        let changed: HashSet<String> = self.name_status(&last_end, &now)?.into_iter().map(|(_, p)| p).collect();
        let mut conflict: Vec<&String> = owned.intersection(&changed).collect();
        if !conflict.is_empty() {
            conflict.sort();
            let named: Vec<&str> = conflict.iter().take(10).map(|p| p.as_str()).collect();
            return Err(SnapshotError(format!(
                "These files changed after this session's turn: {}. Nothing was restored. Review the current diff first.",
                named.join(", ")
            )));
        }
        let from = commit_of(first).to_string();
        Ok(Some(self.name_status(&from, &now)?.into_iter().filter(|(_, p)| owned.contains(p)).collect()))
    }

    /// (status, path) for every file that differs between `commit` and the files now: A added, M modified,
    /// D deleted since the checkpoint.
    pub fn changes_since(&mut self, commit: &str) -> Result<Vec<Change>, SnapshotError> {
        let now = self.commit("now")?;
        self.name_status(commit, &now)
    }

    /// What changed between `commit` and `to` (the files now when None): each file with its status and line
    /// counts, and the unified diff (cut at `max_chars`). `path` narrows it to a file or a folder.
    pub fn diff(&mut self, commit: &str, to: Option<&str>, max_chars: usize, path: &str) -> Result<Value, SnapshotError> {
        let (to, files, patch) = self.locked(|s| {
            let to = match to {
                Some(to) if !to.is_empty() => to.to_string(),
                _ => s.commit("now")?,
            };
            let mut args = vec![commit, to.as_str()];
            if !path.is_empty() {
                args.extend(["--", path]);
            }
            let with = |head: &[&'static str]| -> Vec<String> {
                head.iter().copied().chain(args.iter().copied()).map(String::from).collect()
            };
            let run = |s: &mut Self, all: Vec<String>| {
                let all: Vec<&str> = all.iter().map(String::as_str).collect();
                s.git(&all, true)
            };
            let status: HashMap<String, String> =
                pairs(&run(s, with(&["diff", "--name-status", "--no-renames", "-z"]))?).into_iter().map(|(st, p)| (p, st)).collect();
            let mut files = Vec::new();
            for row in run(s, with(&["diff", "--numstat", "--no-renames", "-z"]))?.split('\0') {
                let (added, rest) = row.split_once('\t').unwrap_or((row, ""));
                let (deleted, file) = rest.split_once('\t').unwrap_or((rest, ""));
                if file.is_empty() {
                    continue;
                }
                let count = |n: &str| if !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()) { n.parse::<u64>().unwrap_or(0) } else { 0 };
                files.push(json!({"path": file, "status": status.get(file).map_or("M", String::as_str),
                                  "binary": added == "-", "added": count(added), "deleted": count(deleted)}));
            }
            let patch = if max_chars > 0 {
                run(s, with(&["diff", "--no-renames", "--no-color", "--no-ext-diff", "--unified=3"]))?
            } else {
                String::new()
            };
            Ok((to, files, patch))
        })?;
        let cut = patch.chars().count() > max_chars;
        Ok(json!({"commit": commit, "to": to, "files": files, "patch": first_chars(&patch, max_chars), "cut": cut}))
    }

    /// Restore the files to the last checkpoint and drop it. Returns (checkpoint, changes undone), or None.
    pub fn undo(&mut self, require_end: bool) -> Result<Option<(Value, Vec<Change>)>, SnapshotError> {
        let entries = self.entries();
        let Some(last) = entries.last().cloned() else {
            return Ok(None);
        };
        let changes = self.locked(|s| {
            let safe = s.safe_changes(std::slice::from_ref(&last))?;
            if require_end && safe.is_none() {
                return Err(SnapshotError(
                    "This checkpoint has no recorded turn end. Its authorship cannot be established; inspect the diff \
                     and restore individual files in Git instead."
                        .into(),
                ));
            }
            let changes = s.restore_changes(commit_of(&last), safe)?;
            s.save(&entries[..entries.len() - 1])?;
            Ok(changes)
        })?;
        Ok(Some((last, changes)))
    }

    fn position(entries: &[Value], commit: &str) -> usize {
        entries.iter().position(|e| commit_of(e) == commit).unwrap_or(entries.len())
    }

    /// The same ownership checks as rewind, without restoring files or dropping checkpoints.
    pub fn preview_restore_to(&mut self, commit: &str) -> Result<Vec<Value>, SnapshotError> {
        self.locked(|s| {
            let entries = s.entries();
            let at = Self::position(&entries, commit);
            let Some(safe) = s.safe_changes(&entries[at..])? else {
                return Err(SnapshotError(
                    "These checkpoints have no recorded turn end. Use Git to restore reviewed files.".into(),
                ));
            };
            let paths: HashSet<String> = safe.into_iter().map(|(_, p)| p).collect();
            let diff = s.diff(commit, None, 0, "")?;
            Ok(diff["files"]
                .as_array()
                .into_iter()
                .flatten()
                .filter(|f| f["path"].as_str().is_some_and(|p| paths.contains(p)))
                .cloned()
                .collect())
        })
    }

    /// Rewind: the files as they were at `commit`, which and the later checkpoints are dropped.
    pub fn restore_to(&mut self, commit: &str, require_end: bool) -> Result<Vec<Change>, SnapshotError> {
        self.locked(|s| {
            let entries = s.entries();
            let at = Self::position(&entries, commit);
            let safe = s.safe_changes(&entries[at..])?;
            if require_end && safe.is_none() {
                return Err(SnapshotError(
                    "These checkpoints have no recorded turn end. Use Git to restore reviewed files.".into(),
                ));
            }
            let changes = s.restore_changes(commit, safe)?;
            s.save(&entries[..at])?;
            Ok(changes)
        })
    }

    /// Put back only `paths`, of the files that changed since `commit`; the checkpoint stays.
    pub fn restore_paths(&mut self, commit: &str, paths: &[String]) -> Result<Vec<Change>, SnapshotError> {
        let wanted: HashSet<&str> = paths.iter().map(String::as_str).collect();
        self.locked(|s| {
            let changes = s.changes_since(commit)?.into_iter().filter(|(_, p)| wanted.contains(p.as_str())).collect();
            s.restore_changes(commit, Some(changes))
        })
    }

    /// Put back every file that changed since `commit`. Returns those changes.
    pub fn restore(&mut self, commit: &str) -> Result<Vec<Change>, SnapshotError> {
        self.locked(|s| s.restore_changes(commit, None))
    }

    fn restore_changes(&mut self, commit: &str, changes: Option<Vec<Change>>) -> Result<Vec<Change>, SnapshotError> {
        let changes = match changes {
            Some(changes) => changes,
            None => self.changes_since(commit)?,
        };
        let mut to_checkout: Vec<&str> = Vec::new();
        for (status, path) in &changes {
            let target = self.workdir.join(path);
            let is_dir = target.is_dir() && !target.is_symlink();
            if status == "A" {
                let removed = if is_dir { fs::remove_dir_all(&target) } else { fs::remove_file(&target) };
                match removed {
                    Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e.into()),
                    _ => {}
                }
                let mut parent = target.parent().map(Path::to_path_buf);
                while let Some(dir) = parent {
                    if dir == self.workdir || !dir.is_dir() || fs::read_dir(&dir)?.next().is_some() {
                        break;
                    }
                    fs::remove_dir(&dir)?;
                    parent = dir.parent().map(Path::to_path_buf);
                }
            } else {
                if is_dir {
                    fs::remove_dir_all(&target)?;
                }
                to_checkout.push(path);
            }
        }
        for chunk in to_checkout.chunks(200) {
            let mut args = vec!["checkout", commit, "--"];
            args.extend_from_slice(chunk);
            self.git(&args, true)?;
        }
        Ok(changes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::settings::test_home::{scratch_home, ScratchHome};

    fn git(cwd: &Path, args: &[&str]) -> String {
        let out = Command::new("git").args(args).current_dir(cwd).output().unwrap();
        assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8_lossy(&out.stdout).into_owned()
    }

    fn setup(name: &str) -> (ScratchHome, PathBuf, PathBuf) {
        let home = scratch_home(name);
        let work = home.dir.join("work");
        let session = home.dir.join("sessions").join("s1");
        fs::create_dir_all(&work).unwrap();
        fs::create_dir_all(&session).unwrap();
        (home, work, session)
    }

    fn read(path: PathBuf) -> String {
        fs::read_to_string(path).unwrap()
    }

    fn sorted(mut v: Vec<Change>) -> Vec<Change> {
        v.sort();
        v
    }

    fn ch(status: &str, path: &str) -> Change {
        (status.into(), path.into())
    }

    #[test]
    fn undo_restores_modified_deleted_and_removes_added_files() {
        let (_home, work, session) = setup("snap-undo");
        fs::write(work.join("a.txt"), "a1").unwrap();
        fs::write(work.join("b.txt"), "b1").unwrap();
        let mut snaps = Snapshots::new(&session, &work);
        assert!(snaps.checkpoint("edit things").is_some());
        fs::write(work.join("a.txt"), "a2").unwrap();
        fs::remove_file(work.join("b.txt")).unwrap();
        fs::create_dir_all(work.join("new/deep")).unwrap();
        fs::write(work.join("new/deep/c.txt"), "c").unwrap();
        let commit = commit_of(&snaps.entries()[0]).to_string();
        assert_eq!(
            sorted(snaps.changes_since(&commit).unwrap()),
            vec![ch("A", "new/deep/c.txt"), ch("D", "b.txt"), ch("M", "a.txt")]
        );
        let (last, done) = snaps.undo(false).unwrap().unwrap();
        assert_eq!(last["label"], "edit things");
        assert_eq!(last["owner"], "s1");
        assert_eq!(done.len(), 3);
        assert_eq!(read(work.join("a.txt")), "a1");
        assert_eq!(read(work.join("b.txt")), "b1");
        assert!(!work.join("new").exists());
        assert!(snaps.entries().is_empty());
    }

    #[test]
    fn a_diff_names_a_file_with_chinese_in_its_name_as_it_is() {
        let (_home, work, session) = setup("snap-chinese");
        fs::create_dir_all(work.join("docs")).unwrap();
        let mut snaps = Snapshots::new(&session, &work);
        assert!(snaps.checkpoint("write docs").is_some());
        fs::write(work.join("docs/说明.md"), "这个文件\n").unwrap();
        let commit = commit_of(&snaps.entries()[0]).to_string();
        let d = snaps.diff(&commit, None, 400_000, "").unwrap();
        assert_eq!(d["files"], json!([{"path": "docs/说明.md", "status": "A", "binary": false, "added": 1, "deleted": 0}]));
        let patch = d["patch"].as_str().unwrap();
        assert!(patch.contains("b/docs/说明.md") && !patch.contains("\\350"));
        assert_eq!(d["cut"], false);
        let cut = snaps.diff(&commit, d["to"].as_str(), 10, "").unwrap();
        assert_eq!(cut["cut"], true);
        assert_eq!(cut["patch"].as_str().unwrap().chars().count(), 10);
        assert_eq!(cut["to"], d["to"]);
        let narrowed = snaps.diff(&commit, d["to"].as_str(), 400_000, "elsewhere").unwrap();
        assert_eq!(narrowed["files"], json!([]));
    }

    #[test]
    fn snapshots_never_touch_the_projects_own_repository() {
        let (_home, work, session) = setup("snap-project");
        git(&work, &["init", "-q"]);
        fs::write(work.join(".gitignore"), "build/\n").unwrap();
        fs::write(work.join("a.txt"), "a1").unwrap();
        git(&work, &["add", "-A"]);
        git(&work, &["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-qm", "init"]);
        fs::write(work.join("staged.txt"), "s").unwrap();
        git(&work, &["add", "staged.txt"]);
        let (head, status) = (git(&work, &["rev-parse", "HEAD"]), git(&work, &["status", "--porcelain"]));
        let mut snaps = Snapshots::new(&session, &work);
        snaps.checkpoint("turn 1").unwrap();
        fs::create_dir_all(work.join("build")).unwrap();
        fs::write(work.join("build/out.bin"), "ignored output").unwrap();
        fs::write(work.join("a.txt"), "a2").unwrap();
        snaps.undo(false).unwrap();
        assert_eq!(read(work.join("a.txt")), "a1");
        assert_eq!(read(work.join("build/out.bin")), "ignored output");
        assert_eq!(git(&work, &["rev-parse", "HEAD"]), head);
        assert_eq!(git(&work, &["status", "--porcelain"]), status);
    }

    #[test]
    fn two_undos_go_back_two_turns() {
        let (_home, work, session) = setup("snap-two");
        let mut snaps = Snapshots::new(&session, &work);
        fs::write(work.join("f.txt"), "v1").unwrap();
        snaps.checkpoint("one").unwrap();
        fs::write(work.join("f.txt"), "v2").unwrap();
        snaps.checkpoint("two").unwrap();
        fs::write(work.join("f.txt"), "v3").unwrap();
        snaps.undo(false).unwrap();
        assert_eq!(read(work.join("f.txt")), "v2");
        snaps.undo(false).unwrap();
        assert_eq!(read(work.join("f.txt")), "v1");
        assert!(snaps.undo(false).unwrap().is_none());
    }

    #[test]
    fn undo_is_off_in_the_home_directory() {
        let (home, _work, _session) = setup("snap-home");
        let mut snaps = Snapshots::new(&home.dir, &home::user_home());
        assert!(snaps.disabled.is_some() && snaps.checkpoint("x").is_none());
        assert!(Snapshots::new(&home.dir, Path::new("/")).disabled.is_some());
    }

    #[test]
    fn large_files_and_what_can_be_made_again_are_left_out_and_stay_out() {
        let (_home, work, session) = setup("snap-large");
        fs::create_dir_all(work.join("node_modules/x")).unwrap();
        fs::write(work.join("node_modules/x/index.js"), "module").unwrap();
        fs::write(work.join("data [1].bin"), vec![b'x'; MAX_FILE_BYTES as usize + 1]).unwrap();
        fs::write(work.join("code.py"), "print(1)").unwrap();
        let mut snaps = Snapshots::new(&session, &work);
        let commit = snaps.checkpoint("first").unwrap();
        let mut dir = OsString::from("--git-dir=");
        dir.push(&snaps.git_dir);
        let out = Command::new("git").arg(dir).args(["ls-tree", "-r", "--name-only", &commit]).output().unwrap();
        assert_eq!(String::from_utf8_lossy(&out.stdout), "code.py\n");
        assert_eq!(snaps.left_out, 1);
        fs::write(work.join("data [1].bin"), "small now").unwrap();
        fs::write(work.join("code.py"), "print(2)").unwrap();
        assert_eq!(snaps.changes_since(&commit).unwrap(), vec![ch("M", "code.py")]);
        snaps.undo(false).unwrap();
        assert_eq!(read(work.join("data [1].bin")), "small now");
        assert_eq!(read(work.join("code.py")), "print(1)");
    }

    fn objects_in(git_dir: &Path) -> usize {
        let mut count = 0;
        for dir in fs::read_dir(git_dir.join("objects")).unwrap().flatten() {
            if dir.file_name().len() == 2 && dir.path().is_dir() {
                count += fs::read_dir(dir.path()).unwrap().count();
            }
        }
        count
    }

    #[test]
    fn sessions_in_one_folder_share_one_store_and_a_repository_lends_its_objects() {
        let (home, work, one) = setup("snap-shared");
        git(&work, &["init", "-q"]);
        for k in 0..20 {
            fs::write(work.join(format!("f{k}.py")), format!("print({k})\n").repeat(50)).unwrap();
        }
        git(&work, &["add", "-A"]);
        git(&work, &["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-q", "-m", "init"]);
        let project_objects = objects_in(&work.join(".git"));
        fs::write(work.join("f0.py"), "changed\n").unwrap();
        let status = git(&work, &["status", "--porcelain"]);
        let two = home.dir.join("sessions").join("s2");
        fs::create_dir_all(&two).unwrap();
        let (mut a, mut b) = (Snapshots::new(&one, &work), Snapshots::new(&two, &work));
        assert_eq!(a.git_dir, b.git_dir);
        assert!(a.git_dir.starts_with(home.dir.join("home").join("snapshots")));
        assert!(a.git_dir.file_name().unwrap().to_str().unwrap().starts_with("work-"));
        assert!(!one.join("snapshots.git").exists());
        assert!(a.checkpoint("first").is_some());
        assert_eq!(
            read(a.git_dir.join("objects/info/alternates")).trim(),
            work.join(".git/objects").canonicalize().unwrap().display().to_string()
        );
        assert_eq!(read(a.git_dir.join("workdir")), format!("{}\n", work.canonicalize().unwrap().display()));
        let stored = objects_in(&a.git_dir);
        assert!(stored <= 4, "{stored}");
        assert!(b.checkpoint("second session").is_some());
        assert!(objects_in(&a.git_dir) <= stored + 1);
        assert_eq!(objects_in(&work.join(".git")), project_objects);
        fs::write(work.join("f1.py"), "broken\n").unwrap();
        b.undo(false).unwrap();
        assert_eq!(git(&work, &["status", "--porcelain"]), status);
        assert_eq!(read(work.join("f1.py")), "print(1)\n".repeat(50));
        assert_eq!(read(work.join("f0.py")), "changed\n");
        let labels: Vec<Value> = a.entries().iter().map(|e| e["label"].clone()).collect();
        assert_eq!(labels, vec![json!("first")]);
    }

    #[test]
    fn a_session_from_before_the_shared_store_keeps_its_own() {
        let (home, work, _session) = setup("snap-legacy");
        fs::write(work.join("a.txt"), "a1").unwrap();
        let old = home.dir.join("old");
        fs::create_dir_all(old.join("snapshots.git")).unwrap();
        git(&home.dir, &[&format!("--git-dir={}", old.join("snapshots.git").display()), "init", "-q"]);
        let mut snaps = Snapshots::new(&old, &work);
        assert_eq!(snaps.git_dir, old.join("snapshots.git"));
        assert!(snaps.checkpoint("old style").is_some());
        fs::write(work.join("a.txt"), "a2").unwrap();
        snaps.undo(false).unwrap();
        assert_eq!(read(work.join("a.txt")), "a1");
    }

    #[test]
    fn a_finished_turn_is_undone_only_where_nothing_changed_after_it() {
        let (_home, work, session) = setup("snap-safe");
        fs::write(work.join("a.txt"), "a1").unwrap();
        fs::write(work.join("b.txt"), "b1").unwrap();
        let mut snaps = Snapshots::new(&session, &work);
        let commit = snaps.checkpoint("turn").unwrap();
        fs::write(work.join("a.txt"), "a2").unwrap();
        let end = snaps.commit("end").unwrap();
        snaps.finish(&commit, &end).unwrap();
        assert_eq!(snaps.entries()[0]["end"], json!(end));
        fs::write(work.join("b.txt"), "b2").unwrap();
        assert_eq!(snaps.preview_restore_to(&commit).unwrap()[0]["path"], "a.txt");
        assert_eq!(snaps.preview_restore_to(&commit).unwrap().len(), 1);
        let (_, done) = snaps.undo(true).unwrap().unwrap();
        assert_eq!(done, vec![ch("M", "a.txt")]);
        assert_eq!(read(work.join("a.txt")), "a1");
        assert_eq!(read(work.join("b.txt")), "b2");

        let commit = snaps.checkpoint("again").unwrap();
        fs::write(work.join("a.txt"), "a3").unwrap();
        let end = snaps.commit("end").unwrap();
        snaps.finish(&commit, &end).unwrap();
        fs::write(work.join("a.txt"), "a4").unwrap();
        let err = snaps.restore_to(&commit, true).unwrap_err();
        assert_eq!(
            err.0,
            "These files changed after this session's turn: a.txt. Nothing was restored. Review the current diff first."
        );
        assert_eq!(read(work.join("a.txt")), "a4");
        assert_eq!(snaps.entries().len(), 1);
    }

    #[test]
    fn a_turn_without_an_end_is_refused_when_one_is_required() {
        let (_home, work, session) = setup("snap-noend");
        let mut snaps = Snapshots::new(&session, &work);
        let commit = snaps.checkpoint("turn").unwrap();
        fs::write(work.join("x.txt"), "x").unwrap();
        assert!(snaps.undo(true).unwrap_err().0.starts_with("This checkpoint has no recorded turn end."));
        assert_eq!(
            snaps.preview_restore_to(&commit).unwrap_err().0,
            "These checkpoints have no recorded turn end. Use Git to restore reviewed files."
        );
        assert!(snaps.restore_to(&commit, true).is_err());
        assert_eq!(snaps.restore_to(&commit, false).unwrap(), vec![ch("A", "x.txt")]);
        assert!(!work.join("x.txt").exists() && snaps.entries().is_empty());
    }

    #[test]
    fn single_files_are_put_back_and_the_rest_stay() {
        let (_home, work, session) = setup("snap-paths");
        fs::write(work.join("keep.txt"), "before").unwrap();
        fs::write(work.join("back.txt"), "before").unwrap();
        let mut snaps = Snapshots::new(&session, &work);
        let commit = snaps.checkpoint("turn A").unwrap();
        fs::write(work.join("keep.txt"), "after").unwrap();
        fs::write(work.join("back.txt"), "after").unwrap();
        fs::write(work.join("new.txt"), "made").unwrap();
        let done = snaps.restore_paths(&commit, &["back.txt".into(), "new.txt".into()]).unwrap();
        assert_eq!(sorted(done), vec![ch("A", "new.txt"), ch("M", "back.txt")]);
        assert_eq!(read(work.join("back.txt")), "before");
        assert!(!work.join("new.txt").exists());
        assert_eq!(read(work.join("keep.txt")), "after");
        assert_eq!(snaps.entries().len(), 1);
        assert_eq!(snaps.restore(&commit).unwrap(), vec![ch("M", "keep.txt")]);
        assert_eq!(read(work.join("keep.txt")), "before");
    }

    #[test]
    fn another_sessions_overlapping_turn_makes_authorship_ambiguous() {
        let (home, work, one) = setup("snap-overlap");
        let two = home.dir.join("sessions").join("s2");
        fs::create_dir_all(&two).unwrap();
        fs::write(two.join("config.json"), pyjson::indented(&json!({"workdir": work.display().to_string()}))).unwrap();
        let (mut a, mut b) = (Snapshots::new(&one, &work), Snapshots::new(&two, &work));
        let commit = a.checkpoint("mine").unwrap();
        b.checkpoint("theirs").unwrap();
        fs::write(work.join("f.txt"), "x").unwrap();
        let end = a.commit("end").unwrap();
        a.finish(&commit, &end).unwrap();
        assert!(a.undo(true).unwrap_err().0.starts_with("Another session overlapped this turn"));
    }

    #[test]
    fn gitignore_patterns_match_only_the_path_itself() {
        assert_eq!(literal("data [1].bin"), "data \\[1\\].bin");
        assert_eq!(literal("#a!b*?\\c "), "\\#a\\!b\\*\\?\\\\c\\ ");
    }
}
