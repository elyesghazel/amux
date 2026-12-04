//! What the composer completes (#82): an agent's slash commands after `/`,
//! and files in its folder after `@`.
//!
//! The agent's folder is writable by the agent, so the walk trusts nothing in
//! it: it never follows a symlink, stops after a fixed number of entries and
//! a time budget, and only hands back plain relative paths a client can show
//! and insert as text. It returns names, never contents.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use super::agent::invisible;
use super::state::Server;
use crate::layout::PaneId;

/// Most paths one answer holds.
pub const MAX_RESULTS: usize = 30;
/// Most directory entries one search looks at.
const MAX_ENTRIES: usize = 20_000;
const MAX_DEPTH: usize = 16;
const BUDGET: Duration = Duration::from_millis(300);
/// Longest query a client may send.
pub const MAX_QUERY: usize = 200;
/// Folders that are build output or dependencies, never worth a mention.
const SKIP_DIRS: &[&str] = &["node_modules", "target", "dist", "build", "__pycache__"];

/// A name that can stand in an `@path` as plain text: printable, no spaces
/// (a space ends the mention), nothing that draws nothing.
fn plain_name(name: &str) -> bool {
    !name.is_empty()
        && !name
            .chars()
            .any(|c| c.is_control() || c.is_whitespace() || invisible(c))
}

/// How well `path` fits `query` (lower is better), or None.
fn rank(path: &str, query: &str) -> Option<u8> {
    if query.is_empty() {
        return Some(0);
    }
    let lower = path.to_lowercase();
    let base = lower
        .trim_end_matches('/')
        .rsplit('/')
        .next()
        .unwrap_or(&lower);
    if base.starts_with(query) {
        Some(0)
    } else if lower.starts_with(query) {
        Some(1)
    } else if base.contains(query) {
        Some(2)
    } else if lower.contains(query) {
        Some(3)
    } else {
        None
    }
}

/// Files and folders under `root` that fit `query`, best first: relative
/// paths, folders ending in `/`.
pub fn search(root: &Path, query: &str) -> Vec<String> {
    let query = query.trim().trim_start_matches("./").to_lowercase();
    let started = Instant::now();
    let mut found: Vec<(u8, String)> = Vec::new();
    let mut queue: std::collections::VecDeque<(PathBuf, String, usize)> =
        [(root.to_path_buf(), String::new(), 0)].into();
    let mut seen = 0usize;
    'walk: while let Some((dir, prefix, depth)) = queue.pop_front() {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        let mut names: Vec<(String, bool)> = Vec::new();
        for entry in entries.flatten() {
            seen += 1;
            if seen > MAX_ENTRIES || started.elapsed() > BUDGET {
                break 'walk;
            }
            // The entry's own type: a symlink is neither file nor folder here.
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            if !(kind.is_file() || kind.is_dir()) {
                continue;
            }
            let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
                continue;
            };
            if !plain_name(&name)
                || (kind.is_dir() && (name.starts_with('.') || SKIP_DIRS.contains(&name.as_str())))
            {
                continue;
            }
            names.push((name, kind.is_dir()));
        }
        names.sort();
        for (name, is_dir) in names {
            let path = format!("{prefix}{name}{}", if is_dir { "/" } else { "" });
            if let Some(score) = rank(&path, &query) {
                found.push((score, path.clone()));
            }
            if is_dir && depth + 1 < MAX_DEPTH {
                queue.push_back((dir.join(&name), path, depth + 1));
            }
        }
    }
    found.sort_by(|a, b| (a.0, a.1.len(), &a.1).cmp(&(b.0, b.1.len(), &b.1)));
    found
        .into_iter()
        .take(MAX_RESULTS)
        .map(|(_, path)| path)
        .collect()
}

impl Server {
    /// `agent_commands`: the slash commands agent pane `pane` reported.
    pub(super) fn agent_commands(&self, pane: PaneId) -> Value {
        let Some(agent) = self.panes.get(&pane).and_then(|p| p.agent.as_ref()) else {
            return json!({"ok": false, "error": format!("pane {pane} is not an agent pane")});
        };
        json!({
            "ok": true,
            "provider": agent.spec.provider,
            "commands": agent.commands,
        })
    }

    /// The folder `agent_files` searches: the agent pane's own.
    pub(super) fn agent_files_root(&self, pane: PaneId, query: &str) -> Result<PathBuf, String> {
        if query.len() > MAX_QUERY || query.contains('\0') {
            return Err("query too long".into());
        }
        let agent = self
            .panes
            .get(&pane)
            .and_then(|p| p.agent.as_ref())
            .ok_or_else(|| format!("pane {pane} is not an agent pane"))?;
        agent
            .spec
            .workdir()
            .ok_or_else(|| "the agent has no folder".into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_files_by_name_and_path_and_skips_what_it_should() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::create_dir_all(root.join("src/server")).unwrap();
        fs::create_dir_all(root.join("node_modules/x")).unwrap();
        fs::create_dir_all(root.join(".git")).unwrap();
        fs::write(root.join("src/x.rs"), "").unwrap();
        fs::write(root.join("src/server/mix.rs"), "").unwrap();
        fs::write(root.join("node_modules/x/x.rs"), "").unwrap();
        fs::write(root.join(".git/x.rs"), "").unwrap();
        fs::write(root.join("with space.rs"), "").unwrap();
        fs::write(root.join("bad\u{202e}x.rs"), "").unwrap();
        std::os::unix::fs::symlink("/etc", root.join("etc")).unwrap();
        std::os::unix::fs::symlink("/etc/passwd", root.join("x-link.rs")).unwrap();

        assert_eq!(search(root, "x.rs"), ["src/x.rs", "src/server/mix.rs"]);
        assert_eq!(search(root, "src/x"), ["src/x.rs"]);
        assert_eq!(search(root, "SERVER"), ["src/server/", "src/server/mix.rs"]);
        let all = search(root, "");
        assert_eq!(
            all,
            ["src/", "src/x.rs", "src/server/", "src/server/mix.rs"]
        );
        assert!(search(root, "passwd").is_empty());
        assert!(search(root, "etc").is_empty());
    }

    #[test]
    fn the_walk_is_bounded() {
        let dir = tempfile::tempdir().unwrap();
        for i in 0..(MAX_RESULTS + 10) {
            fs::write(dir.path().join(format!("f{i:03}.txt")), "").unwrap();
        }
        assert_eq!(search(dir.path(), "f").len(), MAX_RESULTS);
        let mut deep = dir.path().to_path_buf();
        for _ in 0..(MAX_DEPTH + 4) {
            deep = deep.join("d");
        }
        fs::create_dir_all(&deep).unwrap();
        fs::write(deep.join("deepest.txt"), "").unwrap();
        assert!(search(dir.path(), "deepest").is_empty());
    }
}
