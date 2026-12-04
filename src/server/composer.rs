//! What the composer completes (#82): an agent's slash commands after `/`,
//! and files in its folder after `@`.
//!
//! The agent's folder is writable by the agent, so the walk trusts nothing in
//! it: it never follows a symlink, stops after a fixed number of entries and
//! a time budget, and only hands back plain relative paths a client can show
//! and insert as text. It returns names, never contents.

use std::collections::VecDeque;
use std::os::fd::{AsFd, OwnedFd};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use rustix::fs::{AtFlags, CWD, Dir, FileType, Mode, OFlags, fstat, openat, statat};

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
/// Longest path handed back.
const MAX_PATH: usize = 1024;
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

/// Walks running at once, over all clients. A folder can hold a mount that
/// never answers (a stalled network or FUSE mount); such a walk stays stuck,
/// and this bounds how many threads that can cost.
const MAX_WALKS: usize = 2;
static WALKS: AtomicUsize = AtomicUsize::new(0);
/// Held by tests that take walk slots, so they don't see each other's.
#[cfg(test)]
pub static SLOTS: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// A walk slot, given back when dropped.
pub struct Walk(());

impl Walk {
    pub fn take() -> Option<Self> {
        WALKS
            .try_update(Ordering::AcqRel, Ordering::Acquire, |n| {
                (n < MAX_WALKS).then_some(n + 1)
            })
            .ok()
            .map(|_| Walk(()))
    }
}

impl Drop for Walk {
    fn drop(&mut self) {
        WALKS.fetch_sub(1, Ordering::AcqRel);
    }
}

fn open_dir(at: impl AsFd, name: impl rustix::path::Arg) -> rustix::io::Result<OwnedFd> {
    openat(
        at,
        name,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )
}

/// The folder at `parts` under `root`, opened one component at a time
/// without following a symlink, so a folder swapped for a link while the
/// walk runs is not entered.
fn reopen(root: &OwnedFd, parts: &[String]) -> Option<OwnedFd> {
    let mut fd = open_dir(root, ".").ok()?;
    for part in parts {
        fd = open_dir(&fd, part.as_str()).ok()?;
    }
    Some(fd)
}

/// Files and folders under `root` that fit `query`, best first: relative
/// paths, folders ending in `/`. Stays on `root`'s filesystem.
pub fn search(root: &Path, query: &str) -> Result<Vec<String>, String> {
    if query.len() > MAX_QUERY || query.contains('\0') {
        return Err("query too long".into());
    }
    let query = query.trim().trim_start_matches("./").to_lowercase();
    let root = open_dir(CWD, root).map_err(|_| "the agent's folder is gone".to_string())?;
    let device = fstat(&root).map_err(|e| e.to_string())?.st_dev;
    let started = Instant::now();
    let mut found: Vec<(u8, String)> = Vec::new();
    let mut queue: VecDeque<Vec<String>> = [Vec::new()].into();
    let mut seen = 0usize;
    'walk: while let Some(parts) = queue.pop_front() {
        let Some(fd) = reopen(&root, &parts) else {
            continue;
        };
        // A mount point inside the folder is not walked.
        if fstat(&fd).map_or(true, |st| st.st_dev != device) {
            continue;
        }
        let Ok(dir) = Dir::read_from(&fd) else {
            continue;
        };
        let prefix: String = parts.iter().map(|p| format!("{p}/")).collect();
        let mut names: Vec<(String, bool)> = Vec::new();
        for entry in dir {
            seen += 1;
            if seen > MAX_ENTRIES || started.elapsed() > BUDGET {
                break 'walk;
            }
            let Ok(entry) = entry else {
                break;
            };
            let Ok(name) = entry.file_name().to_str() else {
                continue;
            };
            if name == "." || name == ".." || !plain_name(name) || name.len() > 255 {
                continue;
            }
            // The entry's own type: a symlink is neither file nor folder here.
            let kind = match entry.file_type() {
                FileType::Unknown => match statat(&fd, name, AtFlags::SYMLINK_NOFOLLOW) {
                    Ok(st) => FileType::from_raw_mode(st.st_mode),
                    Err(_) => continue,
                },
                kind => kind,
            };
            let is_dir = kind == FileType::Directory;
            if !(is_dir || kind == FileType::RegularFile) {
                continue;
            }
            if is_dir && (name.starts_with('.') || SKIP_DIRS.contains(&name)) {
                continue;
            }
            names.push((name.to_owned(), is_dir));
        }
        names.sort();
        for (name, is_dir) in names {
            let path = format!("{prefix}{name}{}", if is_dir { "/" } else { "" });
            if path.len() > MAX_PATH {
                continue;
            }
            if let Some(score) = rank(&path, &query) {
                found.push((score, path));
                // Only the best few are kept, however many fit.
                if found.len() >= 4 * MAX_RESULTS {
                    best(&mut found);
                }
            }
            if is_dir && parts.len() + 1 < MAX_DEPTH {
                let mut child = parts.clone();
                child.push(name);
                queue.push_back(child);
            }
        }
    }
    best(&mut found);
    Ok(found.into_iter().map(|(_, path)| path).collect())
}

fn best(found: &mut Vec<(u8, String)>) {
    found.sort_by(|a, b| (a.0, a.1.len(), &a.1).cmp(&(b.0, b.1.len(), &b.1)));
    found.truncate(MAX_RESULTS);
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
            "commands": agent
                .commands
                .iter()
                .filter(|c| !self.skill_hidden(&c.name))
                .collect::<Vec<_>>(),
        })
    }

    /// The folder `agent_files` searches: the agent pane's own, as set.
    /// Nothing is read from disk here: the walk runs off the daemon's loop.
    pub(super) fn agent_files_root(&self, pane: PaneId) -> Result<PathBuf, String> {
        let agent = self
            .panes
            .get(&pane)
            .and_then(|p| p.agent.as_ref())
            .ok_or_else(|| format!("pane {pane} is not an agent pane"))?;
        agent
            .spec
            .cwd
            .clone()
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
        std::fs::create_dir_all(root.join("src/server")).unwrap();
        std::fs::create_dir_all(root.join("node_modules/x")).unwrap();
        std::fs::create_dir_all(root.join(".git")).unwrap();
        std::fs::write(root.join("src/x.rs"), "").unwrap();
        std::fs::write(root.join("src/server/mix.rs"), "").unwrap();
        std::fs::write(root.join("node_modules/x/x.rs"), "").unwrap();
        std::fs::write(root.join(".git/x.rs"), "").unwrap();
        std::fs::write(root.join("with space.rs"), "").unwrap();
        std::fs::write(root.join("bad\u{202e}x.rs"), "").unwrap();
        std::os::unix::fs::symlink("/etc", root.join("etc")).unwrap();
        std::os::unix::fs::symlink("/etc/passwd", root.join("x-link.rs")).unwrap();

        assert_eq!(
            search(root, "x.rs").unwrap(),
            ["src/x.rs", "src/server/mix.rs"]
        );
        assert_eq!(search(root, "src/x").unwrap(), ["src/x.rs"]);
        assert_eq!(
            search(root, "SERVER").unwrap(),
            ["src/server/", "src/server/mix.rs"]
        );
        let all = search(root, "").unwrap();
        assert_eq!(
            all,
            ["src/", "src/x.rs", "src/server/", "src/server/mix.rs"]
        );
        assert!(search(root, "passwd").unwrap().is_empty());
        assert!(search(root, "etc").unwrap().is_empty());
    }

    #[test]
    fn the_walk_is_bounded() {
        let dir = tempfile::tempdir().unwrap();
        for i in 0..(MAX_RESULTS + 10) {
            std::fs::write(dir.path().join(format!("f{i:03}.txt")), "").unwrap();
        }
        assert_eq!(search(dir.path(), "f").unwrap().len(), MAX_RESULTS);
        let mut deep = dir.path().to_path_buf();
        for _ in 0..(MAX_DEPTH + 4) {
            deep = deep.join("d");
        }
        std::fs::create_dir_all(&deep).unwrap();
        std::fs::write(deep.join("deepest.txt"), "").unwrap();
        assert!(search(dir.path(), "deepest").unwrap().is_empty());
    }

    #[test]
    fn walks_are_capped_and_bad_queries_refused() {
        let _serial = SLOTS.lock().unwrap_or_else(|e| e.into_inner());
        let slots: Vec<_> = std::iter::from_fn(Walk::take).take(MAX_WALKS + 1).collect();
        assert_eq!(slots.len(), MAX_WALKS);
        assert!(Walk::take().is_none());
        drop(slots);
        assert!(Walk::take().is_some());
        let dir = tempfile::tempdir().unwrap();
        assert!(search(dir.path(), &"q".repeat(MAX_QUERY + 1)).is_err());
        assert!(search(dir.path(), "a\0b").is_err());
        assert!(search(&dir.path().join("gone"), "").is_err());
        // The folder itself swapped for a link is not followed.
        let link = dir.path().join("link");
        std::os::unix::fs::symlink("/etc", &link).unwrap();
        assert!(search(&link, "").is_err());
    }
}
