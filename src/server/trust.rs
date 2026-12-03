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

use std::collections::BTreeSet;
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
}

/// The trusted folders, with the file they live in (none in tests that
/// don't ask for one: nothing is trusted then until `trust`).
#[derive(Default)]
pub struct TrustedFolders {
    path: Option<PathBuf>,
    folders: BTreeSet<PathBuf>,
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
        };
        trusted.reload();
        trusted
    }

    /// Read the file again. An unreadable or invalid file trusts nothing.
    pub fn reload(&mut self) {
        let Some(path) = &self.path else {
            return;
        };
        self.folders = match std::fs::read_to_string(path) {
            Ok(text) => match serde_json::from_str::<File>(&text) {
                Ok(file) if file.folders.len() <= MAX_FOLDERS => file.folders,
                _ => {
                    eprintln!(
                        "perch: ignoring {}: not a valid trusted folder list",
                        path.display()
                    );
                    BTreeSet::new()
                }
            },
            Err(_) => BTreeSet::new(),
        };
    }

    /// Whether `dir` itself is trusted. Compared after resolving symlinks, so
    /// a link into an untrusted folder doesn't borrow the trust of its name.
    pub fn contains(&self, dir: &Path) -> bool {
        canonical(dir).is_some_and(|dir| self.folders.contains(&dir))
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
        if let Some(path) = &self.path {
            save(path, &self.folders).map_err(|e| format!("saving trusted folders: {e:#}"))?;
        }
        Ok(dir)
    }
}

impl TrustedFolders {
    /// Whether `dir` is on the list as written, without resolving it.
    #[cfg(test)]
    pub fn folders_contain(&self, dir: &Path) -> bool {
        self.folders.contains(dir)
    }

    /// Stop trusting `dir` (as stored, or as it resolves now) and save the list.
    pub fn untrust(&mut self, dir: &Path) -> Result<(), String> {
        self.reload();
        let before = self.folders.len();
        self.folders.remove(dir);
        if let Some(dir) = canonical(dir) {
            self.folders.remove(&dir);
        }
        if self.folders.len() != before
            && let Some(path) = &self.path
        {
            save(path, &self.folders).map_err(|e| format!("saving trusted folders: {e:#}"))?;
        }
        Ok(())
    }
}

fn canonical(dir: &Path) -> Option<PathBuf> {
    std::fs::canonicalize(dir).ok().filter(|d| d.is_dir())
}

/// Write the list 0600 to a temporary file and rename it over the old one.
fn save(path: &Path, folders: &BTreeSet<PathBuf>) -> Result<()> {
    let json = serde_json::to_string_pretty(&File {
        folders: folders.clone(),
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
}
