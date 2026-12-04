//! What the person types: `/` command and `@` file suggestions, the history of what was sent (one file shared with
//! FreeHand), and `!command`.

use crate::home;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

const SKIP_DIRS: [&str; 12] = [".git", "node_modules", ".venv", "venv", "__pycache__", ".mypy_cache", ".pytest_cache", "dist", "build", ".tox", ".next", "target"];
const MAX_FILES: usize = 20000;

fn generated(path: &str) -> bool {
    let dirs = ["__pycache__/", ".pytest_cache/", ".mypy_cache/", ".ruff_cache/", "node_modules/"];
    dirs.iter().any(|d| path.starts_with(d) || path.contains(&format!("/{d}")))
        || path.ends_with(".pyc")
        || path.ends_with(".pyo")
        || path.ends_with(".DS_Store")
}

/// The project's files for `@`: `git ls-files` in a repository, else a walk that skips hidden and dependency
/// folders. Read again at most every 15 seconds.
pub struct FileIndex {
    root: PathBuf,
    files: Vec<String>,
    dirs: Vec<String>,
    loaded: Option<Instant>,
}

impl FileIndex {
    pub fn new(root: &Path) -> FileIndex {
        FileIndex { root: root.to_path_buf(), files: vec![], dirs: vec![], loaded: None }
    }

    fn scan(&self) -> Vec<String> {
        let git = Command::new("git")
            .args(["-c", "core.quotePath=false", "ls-files", "-co", "--exclude-standard"])
            .current_dir(&self.root)
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output();
        if let Ok(out) = git {
            if out.status.success() {
                return String::from_utf8_lossy(&out.stdout).lines().filter(|f| !generated(f)).take(MAX_FILES).map(str::to_string).collect();
            }
        }
        let mut found = vec![];
        let mut stack = vec![self.root.clone()];
        while let Some(dir) = stack.pop() {
            let Ok(entries) = std::fs::read_dir(&dir) else { continue };
            let mut entries: Vec<_> = entries.flatten().collect();
            entries.sort_by_key(|e| e.file_name());
            for e in entries {
                let name = e.file_name().to_string_lossy().into_owned();
                let path = e.path();
                if path.is_dir() {
                    if !name.starts_with('.') && !SKIP_DIRS.contains(&name.as_str()) {
                        stack.push(path);
                    }
                } else if let Ok(rel) = path.strip_prefix(&self.root) {
                    let rel = rel.to_string_lossy().into_owned();
                    if !generated(&rel) {
                        found.push(rel);
                    }
                }
            }
            if found.len() >= MAX_FILES {
                break;
            }
        }
        found.sort();
        found.truncate(MAX_FILES);
        found
    }

    fn list(&mut self) {
        if self.loaded.is_some_and(|t| t.elapsed() < Duration::from_secs(15)) {
            return;
        }
        self.files = self.scan();
        let mut dirs: Vec<String> = self
            .files
            .iter()
            .flat_map(|f| f.match_indices('/').map(move |(i, _)| format!("{}/", &f[..i])))
            .collect();
        dirs.sort();
        dirs.dedup();
        self.dirs = dirs;
        self.loaded = Some(Instant::now());
    }

    /// Files and folders that match `query`, best first: a prefix of the path, of the name, inside the name, inside
    /// the path, then the letters in order.
    pub fn matches(&mut self, query: &str, limit: usize) -> Vec<String> {
        self.list();
        let q = query.to_lowercase();
        let rank = |path: &str| -> Option<u8> {
            let p = path.trim_end_matches('/').to_lowercase();
            let base = p.rsplit('/').next().unwrap_or(&p).to_string();
            if p.starts_with(&q) {
                Some(0)
            } else if base.starts_with(&q) {
                Some(1)
            } else if base.contains(&q) {
                Some(2)
            } else if p.contains(&q) {
                Some(3)
            } else {
                let mut it = p.chars();
                q.chars().all(|c| it.any(|x| x == c)).then_some(4)
            }
        };
        let mut scored: Vec<(u8, usize, &String)> =
            self.files.iter().chain(self.dirs.iter()).filter_map(|p| rank(p).map(|r| (r, p.chars().count(), p))).collect();
        scored.sort();
        scored.into_iter().take(limit).map(|(_, _, p)| p.clone()).collect()
    }
}

/// What was sent, from every folder, in `$FREEHAND_HOME/history` (FreeHand's format: a `# time · folder` line,
/// then the message's lines each after a `+`). This folder's come last, so ↑ reaches them first.
pub struct History {
    path: PathBuf,
    cwd: String,
}

impl History {
    pub fn new(cwd: &Path) -> History {
        History { path: home::home().join("history"), cwd: cwd.display().to_string() }
    }

    pub fn load(&self) -> Vec<String> {
        let Ok(raw) = std::fs::read(&self.path) else { return vec![] };
        let text = String::from_utf8_lossy(&raw);
        let (mut here, mut elsewhere) = (vec![], vec![]);
        let mut lines: Vec<&str> = vec![];
        let mut at_here = false;
        let mut add = |lines: &mut Vec<&str>, at_here: bool| {
            if !lines.is_empty() {
                let entry = lines.join("\n");
                if at_here {
                    here.push(entry);
                } else {
                    elsewhere.push(entry);
                }
                lines.clear();
            }
        };
        for line in text.split('\n') {
            if let Some(rest) = line.strip_prefix('+') {
                lines.push(rest);
                continue;
            }
            add(&mut lines, at_here);
            if let Some(header) = line.strip_prefix("# ") {
                at_here = header.split_once(" · ").is_some_and(|(_, w)| w.trim() == self.cwd);
            }
        }
        add(&mut lines, at_here);
        elsewhere.extend(here);
        elsewhere
    }

    pub fn store(&self, text: &str) {
        let t = home::now();
        let lt = home::local_time(t);
        let micros = ((t.fract()) * 1e6) as u32;
        let stamp = format!("{:04}-{:02}-{:02} {:02}:{:02}:{:02}.{micros:06}", lt.year, lt.month, lt.day, lt.hour, lt.minute, lt.second);
        let mut entry = format!("\n# {stamp} · {}\n", self.cwd);
        for line in text.split('\n') {
            entry.push_str(&format!("+{line}\n"));
        }
        if let Some(parent) = self.path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(&self.path) {
            let _ = f.write_all(entry.as_bytes());
        }
    }
}

/// `!command` in the person's shell: (exit code, output with its middle cut when longer than `max_chars`).
pub fn run_shell(command: &str, cwd: &Path, max_chars: usize) -> (i32, String) {
    use std::os::unix::process::CommandExt;
    let out = Command::new("bash").args(["-lc", command]).current_dir(cwd).stdin(Stdio::null()).process_group(0).output();
    match out {
        Ok(out) => {
            let mut text = String::from_utf8_lossy(&out.stdout).into_owned();
            text.push_str(&String::from_utf8_lossy(&out.stderr));
            let n = text.chars().count();
            if n > max_chars {
                let head: String = text.chars().take(max_chars / 2).collect();
                let tail: String = text.chars().skip(n - max_chars / 2).collect();
                text = format!("{head}\n…[{} characters omitted]…\n{tail}", n - max_chars);
            }
            (out.status.code().unwrap_or(-1), text)
        }
        Err(e) => (-1, format!("cannot run bash: {e}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn files_rank_prefix_then_name_then_inside() {
        let dir = std::env::temp_dir().join(format!("tokencode-fileindex-{}", std::process::id()));
        for f in ["src/main.rs", "src/tui/mod.rs", "README.md", "docs/读我.md", "node_modules/x.js"] {
            let p = dir.join(f);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, "").unwrap();
        }
        let mut idx = FileIndex::new(&dir);
        assert_eq!(idx.matches("src/m", 5), vec!["src/main.rs", "src/tui/mod.rs"]);
        assert_eq!(idx.matches("mod", 5), vec!["src/tui/mod.rs"]);
        assert_eq!(idx.matches("读", 5), vec!["docs/读我.md"]);
        assert!(idx.matches("x.js", 5).is_empty());
        assert_eq!(idx.matches("tui", 2), vec!["src/tui/", "src/tui/mod.rs"]);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
