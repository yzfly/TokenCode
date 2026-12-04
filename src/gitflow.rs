//! Git actions the person starts from the page's header and composer: the one-click action (commit, push, open a
//! pull request), the branch, and a worktree of its own for a new conversation. Nothing here runs for the model.
#![allow(dead_code)]

use crate::home;
use crate::wberror::{git, git_root, require, run, WorkbenchError};
use regex_lite::Regex;
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

type PrCache = HashMap<(String, String), (Instant, Option<Value>)>;
static PRS: LazyLock<Mutex<PrCache>> = LazyLock::new(|| Mutex::new(HashMap::new()));
const PR_TTL: Duration = Duration::from_secs(60);

/// The web page of a GitHub (or GitHub-like) remote, for its compare and pull request pages.
pub fn web_url(remote: &str) -> Option<String> {
    static SCP: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^[\w.-]+@([\w.-]+):([\w./-]+?)(?:\.git)?/?$").unwrap());
    static URL: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"^(?:https|ssh)://(?:[^@/]+@)?([\w.-]+)(?::\d+)?/([\w./-]+?)(?:\.git)?/?$").unwrap()
    });
    let remote = remote.trim();
    let found = SCP.captures(remote).or_else(|| URL.captures(remote))?;
    Some(format!("https://{}/{}", &found[1], &found[2]))
}

fn try_git(root: &Path, args: &[&str]) -> String {
    git(root, args, 20).map(|out| out.trim().to_string()).unwrap_or_default()
}

/// str.splitlines()
fn splitlines(text: &str) -> Vec<String> {
    let breaks = ['\n', '\r', '\x0b', '\x0c', '\x1c', '\x1d', '\x1e', '\u{85}', '\u{2028}', '\u{2029}'];
    let mut lines = Vec::new();
    let mut line = String::new();
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if breaks.contains(&c) {
            if c == '\r' && chars.peek() == Some(&'\n') {
                chars.next();
            }
            lines.push(std::mem::take(&mut line));
        } else {
            line.push(c);
        }
    }
    if !line.is_empty() {
        lines.push(line);
    }
    lines
}

fn first_chars(text: &str, n: usize) -> &str {
    text.char_indices().nth(n).map_or(text, |(at, _)| &text[..at])
}

fn truthy(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64() != Some(0.0),
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::Object(o)) => !o.is_empty(),
    }
}

#[cfg(test)]
thread_local! {
    static HIDE_GH: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

pub fn which(name: &str) -> bool {
    use std::os::unix::fs::PermissionsExt;
    #[cfg(test)]
    if name == "gh" && HIDE_GH.get() {
        return false;
    }
    let path = std::env::var_os("PATH").unwrap_or_default();
    std::env::split_paths(&path).any(|dir| {
        std::fs::metadata(dir.join(name)).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
    })
}

pub fn default_branch(root: &Path, remote: &str) -> String {
    let head = if remote.is_empty() {
        String::new()
    } else {
        try_git(root, &["symbolic-ref", "--quiet", "--short", &format!("refs/remotes/{remote}/HEAD")])
    };
    if !head.is_empty() {
        return head.split_once('/').map_or(head.as_str(), |(_, rest)| rest).to_string();
    }
    let branches = splitlines(&try_git(root, &["for-each-ref", "--format=%(refname:short)", "refs/heads"]));
    ["main", "master", "trunk"].into_iter().find(|b| branches.iter().any(|x| x == b)).unwrap_or("").to_string()
}

/// The open or last pull request of `branch`, through the GitHub CLI when it is installed and signed in. A
/// minute's cache: the header asks after every turn, and `gh` asks the network.
pub fn pull_request(root: &Path, branch: &str) -> Option<Value> {
    if branch.is_empty() || !which("gh") {
        return None;
    }
    let key = (root.display().to_string(), branch.to_string());
    if let Some((at, found)) = PRS.lock().unwrap_or_else(|e| e.into_inner()).get(&key) {
        if at.elapsed() < PR_TTL {
            return found.clone();
        }
    }
    let found = run(root, &["gh", "pr", "view", branch, "--json", "number,url,state,title"], 8)
        .ok()
        .and_then(|out| serde_json::from_str::<Value>(&out).ok())
        .filter(|data| data.is_object() && truthy(data.get("url")))
        .map(|data| {
            let picked: Map<String, Value> = ["number", "url", "state", "title"]
                .iter()
                .map(|k| (k.to_string(), data.get(*k).cloned().unwrap_or(Value::Null)))
                .collect();
            Value::Object(picked)
        });
    PRS.lock().unwrap_or_else(|e| e.into_inner()).insert(key, (Instant::now(), found.clone()));
    found
}

pub fn forget_pull_request(root: &Path, branch: &str) {
    PRS.lock().unwrap_or_else(|e| e.into_inner()).remove(&(root.display().to_string(), branch.to_string()));
}

pub fn main_worktree(root: &Path) -> PathBuf {
    let listed = try_git(root, &["worktree", "list", "--porcelain"]);
    let first = listed.split('\n').next().unwrap_or("");
    match first.strip_prefix("worktree ") {
        Some(path) => {
            let path = PathBuf::from(path);
            path.canonicalize().unwrap_or(path)
        }
        None => root.to_path_buf(),
    }
}

/// What the header and the composer show about the repository `cwd` is in, and the one action offered.
pub fn summary(cwd: &Path, pr: bool) -> Result<Value, WorkbenchError> {
    let Ok(root) = git_root(cwd) else {
        return Ok(json!({"repo": false}));
    };
    let branch = try_git(&root, &["branch", "--show-current"]);
    let files: Vec<String> = splitlines(&git(&root, &["status", "--porcelain=v1", "--untracked-files=normal"], 20)?)
        .into_iter()
        .filter(|line| !line.is_empty())
        .collect();
    let remotes = splitlines(&try_git(&root, &["remote"]));
    let upstream = try_git(&root, &["rev-parse", "--abbrev-ref", "@{upstream}"]);
    let (mut ahead, mut behind) = (0i64, 0i64);
    if !upstream.is_empty() {
        let counts = try_git(&root, &["rev-list", "--left-right", "--count", "HEAD...@{upstream}"]);
        let counts: Vec<&str> = counts.split_whitespace().collect();
        if counts.len() == 2 {
            ahead = counts[0].parse().unwrap_or(0);
            behind = counts[1].parse().unwrap_or(0);
        }
    } else if !branch.is_empty() {
        ahead = try_git(&root, &["rev-list", "--count", "HEAD"]).parse().unwrap_or(0);
    }
    let remote = if !upstream.is_empty() {
        upstream.split('/').next().unwrap_or("").to_string()
    } else if remotes.iter().any(|r| r == "origin") {
        "origin".to_string()
    } else {
        remotes.first().cloned().unwrap_or_default()
    };
    let base = default_branch(&root, &remote);
    let main = main_worktree(&root);
    let changed: Vec<String> = files
        .iter()
        .take(20)
        .map(|line| {
            let rest: String = line.chars().skip(3).collect();
            rest.rsplit(" -> ").next().unwrap_or("").trim_matches('"').to_string()
        })
        .collect();
    let web = if remote.is_empty() { None } else { web_url(&try_git(&root, &["remote", "get-url", &remote])) };
    let branches = splitlines(&try_git(
        &root,
        &["for-each-ref", "--sort=-committerdate", "--count=200", "--format=%(refname:short)", "refs/heads"],
    ));
    let pr = if pr && !remote.is_empty() && !branch.is_empty() && branch != base {
        pull_request(&root, &branch)
    } else {
        None
    };
    let mut out = json!({
        "repo": true, "root": root.display().to_string(), "branch": branch, "changes": files.len(),
        "upstream": upstream, "changed": changed, "ahead": ahead, "behind": behind, "remote": remote,
        "default": base, "web": web, "worktree": main != root, "main": main.display().to_string(),
        "gh": which("gh"), "branches": branches, "pr": pr,
    });
    out["quick"] = quick_action(&out);
    Ok(out)
}

/// The header's one button, after the state of the branch: what most people do next with it. The person still
/// confirms what it does (a commit asks for its message, a push or a pull request says where it goes).
pub fn quick_action(s: &Value) -> Value {
    let hint = |label: &str, why: &str| json!({"label": label, "action": null, "hint": why});
    let action = |label: &str, action: &str| json!({"label": label, "action": action});
    if !truthy(s.get("repo")) {
        return hint("Commit", "This folder is not a Git repository.");
    }
    if !truthy(s.get("branch")) {
        return hint("Commit", "Switch to a branch first (the repository is on a detached HEAD).");
    }
    let open_pr = truthy(s.get("pr"))
        && s["pr"].get("state").and_then(Value::as_str).unwrap_or("").to_uppercase() == "OPEN";
    let on_default = Some(&s["branch"]) == s.get("default");
    if truthy(s.get("changes")) {
        if !truthy(s.get("remote")) || truthy(s.get("behind")) {
            return action("Commit", "commit");
        }
        if open_pr || on_default {
            return action("Commit & push", "commit-push");
        }
        return action("Commit, push & PR", "commit-push-pr");
    }
    if !truthy(s.get("remote")) {
        return hint("Commit", "Nothing to commit, and no remote to push to.");
    }
    if truthy(s.get("behind")) && truthy(s.get("ahead")) {
        return hint("Sync", "The branch and its upstream have diverged: pull or rebase in the terminal.");
    }
    if truthy(s.get("behind")) {
        return action("Pull", "pull");
    }
    if truthy(s.get("ahead")) {
        if open_pr || on_default {
            return action("Push", "push");
        }
        return action("Push & create PR", "push-pr");
    }
    if open_pr {
        return action("View PR", "view-pr");
    }
    if !on_default && truthy(s.get("upstream")) {
        return action("Create PR", "pr");
    }
    hint("Up to date", "Nothing to commit or push.")
}

pub fn commit_all(root: &Path, message: &str) -> Result<String, WorkbenchError> {
    require(!message.trim().is_empty(), "Write a commit message.", 400)?;
    git(root, &["add", "--all"], 20)?;
    git(root, &["commit", "-m", first_chars(message, 10000)], 120)
}

pub fn push(root: &Path) -> Result<String, WorkbenchError> {
    let branch = try_git(root, &["branch", "--show-current"]);
    require(!branch.is_empty(), "Switch to a branch before pushing.", 400)?;
    if !try_git(root, &["rev-parse", "--abbrev-ref", "@{upstream}"]).is_empty() {
        return git(root, &["push"], 120);
    }
    let remotes = splitlines(&try_git(root, &["remote"]));
    require(!remotes.is_empty(), "Add a remote in the Git panel before pushing.", 400)?;
    let remote = if remotes.iter().any(|r| r == "origin") { "origin" } else { remotes[0].as_str() };
    git(root, &["push", "--set-upstream", remote, &branch], 120)
}

/// A pull request of the current branch into the default one: with the GitHub CLI when there is one, else the
/// compare page in the browser, where the person writes it.
pub fn create_pr(root: &Path, title: &str, body: &str) -> Result<Value, WorkbenchError> {
    let s = summary(root, false)?;
    let text = |key: &str| s.get(key).and_then(Value::as_str).unwrap_or("").to_string();
    let (branch, default) = (text("branch"), text("default"));
    require(
        !branch.is_empty() && branch != default,
        format!(
            "Create a branch for this work first: pull requests go into {}.",
            if default.is_empty() { "the default branch" } else { &default }
        ),
        400,
    )?;
    if !truthy(s.get("upstream")) || truthy(s.get("ahead")) {
        push(root)?;
    }
    forget_pull_request(root, &branch);
    if truthy(s.get("gh")) {
        let mut args: Vec<String> = ["gh", "pr", "create", "--head", &branch].map(String::from).to_vec();
        if !default.is_empty() {
            args.extend(["--base".to_string(), default.clone()]);
        }
        if !title.trim().is_empty() {
            args.extend([
                "--title".to_string(),
                first_chars(title, 300).to_string(),
                "--body".to_string(),
                first_chars(body, 20000).to_string(),
            ]);
        } else {
            args.push("--fill".to_string());
        }
        let out = run(root, &args, 120)?;
        let url = out.split_whitespace().rev().find(|w| w.starts_with("https://")).unwrap_or("");
        return Ok(json!({"url": url, "output": out, "created": true}));
    }
    let web = text("web");
    require(
        !web.is_empty(),
        "Install the GitHub CLI (gh), or add a GitHub remote, to open a pull request from here.",
        400,
    )?;
    let into = if default.is_empty() { "main" } else { &default };
    Ok(json!({"url": format!("{web}/compare/{into}...{branch}?expand=1"), "created": false}))
}

pub fn branch_name(raw: &Value) -> Result<String, WorkbenchError> {
    let raw = raw.as_str().unwrap_or("");
    require(!raw.trim().is_empty(), "Name the branch.", 400)?;
    let name = raw.trim();
    require(!name.starts_with('-') && name.chars().count() <= 200, "Invalid branch name.", 400)?;
    Ok(name.to_string())
}

fn safe_name(raw: &str) -> String {
    raw.chars().map(|c| if c.is_ascii_alphanumeric() || "_.-".contains(c) { c } else { '-' }).collect()
}

/// A worktree of `project`'s repository on a new `branch` (from `base`, else from what is checked out), in
/// ~/.freehand/worktrees/<repository>/: its own files and index, the same history.
pub fn new_worktree(project: &Path, branch: &str, base: &str) -> Result<PathBuf, WorkbenchError> {
    let root = git_root(project)?;
    let branch = branch_name(&Value::String(branch.to_string()))?;
    git(&root, &["check-ref-format", "--branch", &branch], 20)?;
    let existing = splitlines(&try_git(&root, &["for-each-ref", "--format=%(refname:short)", "refs/heads"]));
    require(
        !existing.contains(&branch),
        format!("A branch named {branch} already exists. Choose another name."),
        409,
    )?;
    if !base.is_empty() {
        require(!base.starts_with('-'), "Invalid base branch.", 400)?;
        git(&root, &["rev-parse", "--verify", "--quiet", &format!("{base}^{{commit}}")], 20)?;
    }
    let repo = safe_name(&root.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default());
    let parent = home::home().join("worktrees").join(if repo.is_empty() { "repository".to_string() } else { repo });
    std::fs::create_dir_all(&parent).map_err(|e| WorkbenchError::new(e.to_string(), 500))?;
    let nanos = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_nanos());
    let short: String = safe_name(&branch).chars().take(60).collect();
    let target = parent.join(format!("{short}-{:06x}", nanos % (1 << 24)));
    let target_text = target.display().to_string();
    let mut args = vec!["worktree", "add", "-b", &branch, &target_text];
    if !base.is_empty() {
        args.push(base);
    }
    git(&root, &args, 120)?;
    Ok(target.canonicalize().unwrap_or(target))
}

/// Merge the branch of a linked worktree into the branch checked out in the repository's main folder. Refused,
/// not half done, when the main folder has changes of its own; a merge that conflicts is aborted.
pub fn merge_back(worktree: &Path) -> Result<Value, WorkbenchError> {
    let root = git_root(worktree)?;
    let main = main_worktree(&root);
    require(main != root, "This conversation is not in a linked worktree.", 400)?;
    let branch = try_git(&root, &["branch", "--show-current"]);
    require(!branch.is_empty(), "The worktree is not on a branch.", 400)?;
    require(
        git(&root, &["status", "--porcelain=v1", "--untracked-files=no"], 20)?.trim().is_empty(),
        "Commit the worktree's changes first: only commits are merged.",
        409,
    )?;
    let target = try_git(&main, &["branch", "--show-current"]);
    require(!target.is_empty(), "The main folder is not on a branch.", 409)?;
    require(target != branch, "The main folder has this branch checked out already.", 409)?;
    require(
        git(&main, &["status", "--porcelain=v1", "--untracked-files=no"], 20)?.trim().is_empty(),
        format!("The main folder ({}) has uncommitted changes. Commit or stash them, then merge again.", main.display()),
        409,
    )?;
    let out = match git(&main, &["merge", "--no-ff", "--no-edit", &branch], 120) {
        Ok(out) => out,
        Err(exc) => {
            try_git(&main, &["merge", "--abort"]);
            return Err(WorkbenchError::new(
                format!(
                    "The merge into {target} conflicts, so it was undone; nothing changed in {}. Merge in a terminal \
                     to resolve it.\n\n{exc}",
                    main.display()
                ),
                409,
            ));
        }
    };
    Ok(json!({"output": out, "into": target, "main": main.display().to_string(), "branch": branch}))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::settings::test_home::scratch_home;
    use std::fs;

    fn sh_git(cwd: &Path, args: &[&str]) -> String {
        let out = std::process::Command::new("git").args(args).current_dir(cwd).output().unwrap();
        assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8_lossy(&out.stdout).into_owned()
    }

    fn repo(cwd: &Path, remote: Option<&Path>) {
        fs::create_dir_all(cwd).unwrap();
        sh_git(cwd, &["init", "-q", "-b", "main"]);
        sh_git(cwd, &["config", "user.name", "Test"]);
        sh_git(cwd, &["config", "user.email", "test@example.invalid"]);
        sh_git(cwd, &["config", "commit.gpgsign", "false"]);
        fs::write(cwd.join("a.txt"), "one\n").unwrap();
        sh_git(cwd, &["add", "."]);
        sh_git(cwd, &["commit", "-qm", "initial"]);
        if let Some(remote) = remote {
            fs::create_dir_all(remote).unwrap();
            sh_git(remote, &["init", "-q", "--bare", "-b", "main"]);
            sh_git(cwd, &["remote", "add", "origin", remote.to_str().unwrap()]);
            sh_git(cwd, &["push", "-q", "-u", "origin", "main"]);
        }
    }

    #[test]
    fn the_quick_action_follows_the_branch() {
        let cases: Vec<(Value, Option<&str>)> = vec![
            (json!({"repo": false}), None),
            (json!({"branch": "", "changes": 1}), None),
            (json!({"changes": 2, "remote": ""}), Some("commit")),
            (json!({"changes": 2, "behind": 1}), Some("commit")),
            (json!({"changes": 2, "branch": "main"}), Some("commit-push")),
            (json!({"changes": 2, "branch": "feature"}), Some("commit-push-pr")),
            (json!({"changes": 2, "branch": "feature", "pr": {"state": "OPEN"}}), Some("commit-push")),
            (json!({"behind": 3}), Some("pull")),
            (json!({"behind": 3, "ahead": 1}), None),
            (json!({"ahead": 1, "branch": "main"}), Some("push")),
            (json!({"ahead": 1, "branch": "feature"}), Some("push-pr")),
            (json!({"branch": "feature", "pr": {"state": "OPEN"}}), Some("view-pr")),
            (json!({"branch": "feature"}), Some("pr")),
            (json!({"branch": "main"}), None),
        ];
        for (state, expected) in cases {
            let mut s = json!({"repo": true, "branch": "feature", "changes": 0, "remote": "origin",
                               "upstream": "origin/x", "ahead": 0, "behind": 0, "default": "main", "pr": null});
            for (k, v) in state.as_object().unwrap() {
                s[k] = v.clone();
            }
            let found = quick_action(&s);
            assert_eq!(found["action"].as_str(), expected, "{state}");
            assert!(truthy(found.get("label")));
            assert!(expected.is_some() || truthy(found.get("hint")));
        }
    }

    #[test]
    fn web_addresses_of_remotes() {
        assert_eq!(web_url("git@github.com:me/proj.git").as_deref(), Some("https://github.com/me/proj"));
        assert_eq!(web_url("https://github.com/me/proj.git").as_deref(), Some("https://github.com/me/proj"));
        assert_eq!(
            web_url("ssh://git@gitlab.example.com:22/team/proj.git").as_deref(),
            Some("https://gitlab.example.com/team/proj")
        );
        assert_eq!(web_url("/some/local/path"), None);
    }

    #[test]
    fn branch_names_are_checked() {
        assert_eq!(branch_name(&json!("  fh/task ")).unwrap(), "fh/task");
        assert_eq!(branch_name(&json!(" ")).unwrap_err().message, "Name the branch.");
        assert_eq!(branch_name(&json!(3)).unwrap_err().message, "Name the branch.");
        assert_eq!(branch_name(&json!("-x")).unwrap_err().message, "Invalid branch name.");
    }

    #[test]
    fn commit_push_and_the_pr_page_without_gh() {
        let home = scratch_home("gitflow-commit");
        let cwd = home.dir.join("project");
        let remote = home.dir.join("remote.git");
        repo(&cwd, Some(&remote));
        fs::write(cwd.join("b.txt"), "two\n").unwrap();
        let s = summary(&cwd, true).unwrap();
        assert_eq!(s["branch"], "main");
        assert_eq!(s["changes"], 1);
        assert_eq!(s["changed"], json!(["b.txt"]));
        assert_eq!(s["default"], "main");
        assert_eq!(s["quick"]["action"], "commit-push");
        assert_eq!(commit_all(&cwd, "  ").unwrap_err().message, "Write a commit message.");
        commit_all(&cwd, "add b").unwrap();
        push(&cwd).unwrap();
        assert_eq!(sh_git(&remote, &["log", "--format=%s", "-1"]).trim(), "add b");
        sh_git(&cwd, &["switch", "-q", "-c", "feature"]);
        fs::write(cwd.join("c.txt"), "three\n").unwrap();
        let s = summary(&cwd, false).unwrap();
        assert_eq!(s["quick"]["action"], "commit-push-pr");
        sh_git(&cwd, &["remote", "set-url", "origin", "git@github.com:me/proj.git"]);
        sh_git(&cwd, &["remote", "set-url", "--push", "origin", remote.to_str().unwrap()]);
        commit_all(&cwd, "add c").unwrap();
        HIDE_GH.set(true);
        let pr = create_pr(&cwd, "", "").unwrap();
        HIDE_GH.set(false);
        assert_eq!(pr["url"], "https://github.com/me/proj/compare/main...feature?expand=1");
        assert_eq!(pr["created"], false);
        assert!(sh_git(&remote, &["branch"]).contains("feature"));
        sh_git(&cwd, &["switch", "-q", "main"]);
        let err = create_pr(&cwd, "", "").unwrap_err();
        assert_eq!(err.message, "Create a branch for this work first: pull requests go into main.");
    }

    #[test]
    fn a_new_worktree_merges_back_into_the_main_folder() {
        let home = scratch_home("gitflow-worktree");
        let cwd = home.dir.join("project");
        repo(&cwd, None);
        let work = new_worktree(&cwd, "fh/task", "").unwrap();
        assert!(work.starts_with(home.dir.canonicalize().unwrap().join("home").join("worktrees").join("project")));
        assert!(work.file_name().unwrap().to_str().unwrap().starts_with("fh-task-"));
        assert_eq!(sh_git(&work, &["branch", "--show-current"]).trim(), "fh/task");
        let again = new_worktree(&cwd, "fh/task", "").unwrap_err();
        assert_eq!(again.status, 409);
        assert!(again.message.contains("already exists"));
        fs::write(work.join("a.txt"), "from the worktree\n").unwrap();
        let s = summary(&work, false).unwrap();
        assert_eq!(s["worktree"], true);
        assert_eq!(s["main"], cwd.canonicalize().unwrap().display().to_string());
        let refused = merge_back(&work).unwrap_err();
        assert_eq!(refused.status, 409);
        assert!(refused.message.contains("Commit the worktree"));
        sh_git(&work, &["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-qam", "work"]);
        let merged = merge_back(&work).unwrap();
        assert_eq!(merged["into"], "main");
        assert_eq!(fs::read_to_string(cwd.join("a.txt")).unwrap(), "from the worktree\n");
        assert_eq!(merge_back(&cwd).unwrap_err().message, "This conversation is not in a linked worktree.");
    }

    #[test]
    fn outside_a_repository_there_is_nothing_to_do() {
        let home = scratch_home("gitflow-norepo");
        let s = summary(&home.dir, true).unwrap();
        assert_eq!(s, json!({"repo": false}));
        assert_eq!(quick_action(&s)["hint"], "This folder is not a Git repository.");
    }
}
