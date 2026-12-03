//! Folders whose project settings agent panes may load.
//!
//! `claude -p` skips Claude Code's own trust dialog, so an agent pane started
//! in a cloned repository would run that repository's `.claude/settings.json`
//! hooks, take its permission rules and start the servers in its `.mcp.json`.
//! perch keeps its own list instead: in a folder on it an agent loads every
//! setting source; anywhere else it starts with `--setting-sources user
//! --strict-mcp-config`. Trust is per folder, exactly: a subfolder needs its
//! own entry.
//!
//! The list is `trusted-folders.json` in the private state dir (0700), written
//! 0600, shared by every environment of the user. It is read again before each
//! agent start, so an edit by hand takes effect without a restart.
//!
//! A worktree perch created from a trusted repository (#40) is trusted with a
//! record of that repository. The entry counts only while the folder is still
//! a linked worktree of it (its `.git` file and git's back link agree), and is
//! dropped when perch finds it isn't: at start, and when such a workspace
//! closes. A folder created later at the same path doesn't inherit it.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{OpenOptions, Permissions};
use std::io::Write;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

/// Longest list kept; a longer file is refused rather than half-read.
const MAX_FOLDERS: usize = 4096;

#[derive(Default, Serialize, Deserialize)]
struct File {
    folders: BTreeSet<PathBuf>,
    /// Trusted worktree folder -> the main repository it was created from.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    worktrees: BTreeMap<PathBuf, PathBuf>,
}

/// The trusted folders, with the file they live in (none in tests that
/// don't ask for one: nothing is trusted then until `trust`).
#[derive(Default, Clone)]
pub struct TrustedFolders {
    path: Option<PathBuf>,
    folders: BTreeSet<PathBuf>,
    worktrees: BTreeMap<PathBuf, PathBuf>,
}

impl TrustedFolders {
    pub fn path(dir: &Path) -> PathBuf {
        dir.join("trusted-folders.json")
    }

    /// The list kept in `path`; a missing file is an empty list.
    pub fn open(path: PathBuf) -> Self {
        let mut trusted = Self {
            path: Some(path),
            folders: BTreeSet::new(),
            worktrees: BTreeMap::new(),
        };
        trusted.reload();
        if let Err(e) = trusted.prune_worktrees() {
            eprintln!("perch: {e}");
        }
        trusted
    }

    /// Read the file again. An unreadable or invalid file trusts nothing.
    pub fn reload(&mut self) {
        let Some(path) = &self.path else {
            return;
        };
        let file = match std::fs::read_to_string(path) {
            Ok(text) => match serde_json::from_str::<File>(&text) {
                Ok(file) if file.folders.len() <= MAX_FOLDERS => file,
                _ => {
                    eprintln!(
                        "perch: ignoring {}: not a valid trusted folder list",
                        path.display()
                    );
                    File::default()
                }
            },
            Err(_) => File::default(),
        };
        self.folders = file.folders;
        self.worktrees = file.worktrees;
    }

    /// Whether `dir` itself is trusted. Compared after resolving symlinks, so
    /// a link into an untrusted folder doesn't borrow the trust of its name.
    /// A worktree entry counts only while the folder is still a linked
    /// worktree of the repository it was created from.
    pub fn contains(&self, dir: &Path) -> bool {
        canonical(dir).is_some_and(|dir| {
            self.folders.contains(&dir)
                && self
                    .worktrees
                    .get(&dir)
                    .is_none_or(|repo| is_worktree_of(&dir, repo))
        })
    }

    /// Trust `dir` and save the list. Returns the folder as stored.
    pub fn trust(&mut self, dir: &Path) -> Result<PathBuf, String> {
        let dir = canonical(dir).ok_or_else(|| format!("{} is not a folder", dir.display()))?;
        if dir.parent().is_none() {
            return Err("refusing to trust the root folder".into());
        }
        self.reload();
        if self.folders.len() >= MAX_FOLDERS {
            return Err("too many trusted folders".into());
        }
        self.folders.insert(dir.clone());
        self.save()?;
        Ok(dir)
    }

    fn save(&self) -> Result<(), String> {
        match &self.path {
            Some(path) => save(path, &self.folders, &self.worktrees)
                .map_err(|e| format!("saving trusted folders: {e:#}")),
            None => Ok(()),
        }
    }
}

impl TrustedFolders {
    /// Whether `dir` is on the list as written, without resolving it.
    #[cfg(test)]
    pub fn folders_contain(&self, dir: &Path) -> bool {
        self.folders.contains(dir)
    }

    /// Trust the worktree `dir`, recording the repository it belongs to.
    pub fn trust_worktree(&mut self, dir: &Path, repo: &Path) -> Result<PathBuf, String> {
        let dir = self.trust(dir)?;
        self.worktrees.insert(dir.clone(), repo.to_path_buf());
        self.save()?;
        Ok(dir)
    }

    /// Stop trusting `dir` (as stored, or as it resolves now) and save the list.
    pub fn untrust(&mut self, dir: &Path) -> Result<(), String> {
        self.reload();
        let before = (self.folders.len(), self.worktrees.len());
        let mut names = vec![dir.to_path_buf()];
        names.extend(canonical(dir));
        for name in &names {
            self.folders.remove(name);
            self.worktrees.remove(name);
        }
        if (self.folders.len(), self.worktrees.len()) != before {
            self.save()?;
        }
        Ok(())
    }

    /// Drop the worktree entries whose folder is no longer a linked worktree
    /// of their repository (removed by hand, or replaced). Returns them.
    pub fn prune_worktrees(&mut self) -> Result<Vec<PathBuf>, String> {
        self.reload();
        let gone: Vec<PathBuf> = self
            .worktrees
            .iter()
            .filter(|(dir, repo)| !is_worktree_of(dir, repo))
            .map(|(dir, _)| dir.clone())
            .collect();
        for dir in &gone {
            self.folders.remove(dir);
            self.worktrees.remove(dir);
        }
        if !gone.is_empty() {
            self.save()?;
        }
        Ok(gone)
    }
}

/// Whether `dir` is a linked worktree of the repository whose working tree is
/// `repo`: `dir/.git` is a file naming `repo/.git/worktrees/<name>`, and that
/// folder's `gitdir` names `dir/.git` back. Reads two files, runs no git.
fn is_worktree_of(dir: &Path, repo: &Path) -> bool {
    let dotgit = dir.join(".git");
    if !std::fs::symlink_metadata(&dotgit).is_ok_and(|m| m.is_file()) {
        return false;
    }
    let Ok(text) = std::fs::read_to_string(&dotgit) else {
        return false;
    };
    let Some(gitdir) = text.trim().strip_prefix("gitdir:").map(str::trim) else {
        return false;
    };
    let gitdir = Path::new(gitdir);
    if !gitdir.is_absolute() || gitdir.parent() != Some(repo.join(".git/worktrees").as_path()) {
        return false;
    }
    std::fs::read_to_string(gitdir.join("gitdir"))
        .is_ok_and(|back| Path::new(back.trim()) == dotgit)
}

fn canonical(dir: &Path) -> Option<PathBuf> {
    std::fs::canonicalize(dir).ok().filter(|d| d.is_dir())
}

/// Write the list 0600 to a temporary file and rename it over the old one.
fn save(
    path: &Path,
    folders: &BTreeSet<PathBuf>,
    worktrees: &BTreeMap<PathBuf, PathBuf>,
) -> Result<()> {
    let json = serde_json::to_string_pretty(&File {
        folders: folders.clone(),
        worktrees: worktrees.clone(),
    })?;
    let tmp = path.with_extension("json.tmp");
    let _ = std::fs::remove_file(&tmp);
    let mut file = OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&tmp)
        .with_context(|| format!("creating {}", tmp.display()))?;
    file.set_permissions(Permissions::from_mode(0o600))?;
    file.write_all(json.as_bytes())?;
    file.write_all(b"\n")?;
    file.sync_all()?;
    drop(file);
    std::fs::rename(&tmp, path).with_context(|| format!("writing {}", path.display()))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::MetadataExt;

    #[test]
    fn trusted_folders_persist_privately_and_match_exactly() {
        let dir = super::super::agent_panes::tests::scratch("trust");
        let repo = dir.join("repo");
        std::fs::create_dir_all(repo.join("sub")).unwrap();
        let path = TrustedFolders::path(&dir);
        let mut trusted = TrustedFolders::open(path.clone());
        assert!(!trusted.contains(&repo));
        trusted.trust(&repo).unwrap();
        assert!(trusted.contains(&repo));
        assert!(!trusted.contains(&repo.join("sub")), "exact folder only");
        assert!(trusted.trust(Path::new("/")).is_err());
        assert!(trusted.trust(&dir.join("missing")).is_err());
        assert_eq!(
            std::fs::metadata(&path).unwrap().mode() & 0o777,
            0o600,
            "the list is private"
        );

        // A symlink to the trusted folder is the folder; a link elsewhere isn't.
        std::os::unix::fs::symlink(&repo, dir.join("link")).unwrap();
        let reopened = TrustedFolders::open(path.clone());
        assert!(reopened.contains(&dir.join("link")));
        assert!(!reopened.contains(&dir));

        // A broken file trusts nothing.
        std::fs::write(&path, "{not json").unwrap();
        assert!(!TrustedFolders::open(path).contains(&repo));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn worktree_trust_lasts_only_while_the_worktree_does() {
        use super::super::worktree::tests::{repo, sh_git};
        let (dir, repo) = repo("trust-wt");
        let wt = dir.join("wt");
        sh_git(
            &repo,
            &["worktree", "add", "-q", "-b", "wt", wt.to_str().unwrap()],
        );
        let wt = std::fs::canonicalize(&wt).unwrap();
        let path = TrustedFolders::path(&dir);
        let mut trusted = TrustedFolders::open(path.clone());
        trusted.trust_worktree(&wt, &repo).unwrap();
        assert!(
            TrustedFolders::open(path.clone()).contains(&wt),
            "kept on disk"
        );

        // Removed by hand, and a plain folder made at the same path: it
        // doesn't inherit the entry, and the next start drops it.
        sh_git(&repo, &["worktree", "remove", wt.to_str().unwrap()]);
        std::fs::create_dir_all(&wt).unwrap();
        std::fs::write(
            wt.join(".git"),
            format!("gitdir: {}\n", repo.join(".git/worktrees/wt").display()),
        )
        .unwrap();
        assert!(!trusted.contains(&wt));
        let reopened = TrustedFolders::open(path.clone());
        assert!(!reopened.folders_contain(&wt), "pruned at start");
        assert!(
            !std::fs::read_to_string(&path)
                .unwrap()
                .contains("\"worktrees\"")
        );

        // A plain trusted folder is never pruned, even when it's gone.
        let plain = dir.join("plain");
        std::fs::create_dir_all(&plain).unwrap();
        let mut trusted = TrustedFolders::open(path.clone());
        let plain = trusted.trust(&plain).unwrap();
        std::fs::remove_dir_all(&plain).unwrap();
        assert!(TrustedFolders::open(path).folders_contain(&plain));
        let _ = std::fs::remove_dir_all(dir);
    }
}
