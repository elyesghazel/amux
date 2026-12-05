//! "No folder" chats (#111): an agent started without a workspace gets a
//! fresh, empty folder of its own under `[chats] dir`
//! (`<dir>/<YYYY-MM-DD>-<slug>`), and that folder can later be moved out to
//! become a workspace. Chat folders are never trusted by perch.

use std::fs::DirBuilder;
use std::io::ErrorKind;
use std::os::unix::fs::{DirBuilderExt, MetadataExt};
use std::path::{Path, PathBuf};

use super::state::Server;
use crate::layout::PaneId;

/// Longest slug in a folder name.
const MAX_SLUG: usize = 40;
/// Most `-2`, `-3`... suffixes tried before giving up.
const MAX_TRIES: u32 = 1000;

/// `title` as lowercase ASCII letters, digits and single dashes, at most
/// [`MAX_SLUG`] long; "chat" when nothing is left.
pub fn slug(title: &str) -> String {
    let mut out = String::new();
    for c in title.chars().flat_map(char::to_lowercase) {
        if c.is_ascii_lowercase() || c.is_ascii_digit() {
            if out.len() >= MAX_SLUG {
                break;
            }
            out.push(c);
        } else if !out.is_empty() && !out.ends_with('-') {
            if out.len() + 1 >= MAX_SLUG {
                break;
            }
            out.push('-');
        }
    }
    let out = out.trim_end_matches('-');
    if out.is_empty() {
        "chat".into()
    } else {
        out.into()
    }
}

/// The chats folder, created 0700 when missing. It must be a real folder of
/// this user, not a symlink; the answer is its canonical path.
pub fn open_root(root: &Path) -> Result<PathBuf, String> {
    if !root.is_absolute() {
        return Err(format!(
            "the chats folder must be absolute: {}",
            root.display()
        ));
    }
    match std::fs::symlink_metadata(root) {
        Ok(_) => {}
        Err(e) if e.kind() == ErrorKind::NotFound => DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(root)
            .map_err(|e| format!("can't create the chats folder {}: {e}", root.display()))?,
        Err(e) => {
            return Err(format!(
                "can't read the chats folder {}: {e}",
                root.display()
            ));
        }
    }
    let meta = std::fs::symlink_metadata(root)
        .map_err(|e| format!("can't read the chats folder {}: {e}", root.display()))?;
    if !meta.is_dir() {
        return Err(format!(
            "the chats folder {} is a symlink or not a folder",
            root.display()
        ));
    }
    // SAFETY: getuid never fails.
    if meta.uid() != unsafe { libc::getuid() } {
        return Err(format!(
            "the chats folder {} belongs to another user",
            root.display()
        ));
    }
    root.canonicalize()
        .map_err(|e| format!("can't resolve the chats folder {}: {e}", root.display()))
}

/// A new, empty folder `<root>/<date>-<slug>` (with `-2`, `-3`... when taken).
/// Never reuses an existing folder.
pub fn create(root: &Path, date: &str, title: &str) -> Result<PathBuf, String> {
    let root = open_root(root)?;
    let base = format!("{date}-{}", slug(title));
    for n in 1..=MAX_TRIES {
        let name = match n {
            1 => base.clone(),
            n => format!("{base}-{n}"),
        };
        let dir = root.join(name);
        match DirBuilder::new().mode(0o700).create(&dir) {
            Ok(()) => return Ok(dir),
            Err(e) if e.kind() == ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(format!("can't create {}: {e}", dir.display())),
        }
    }
    Err(format!("too many chats named {base}"))
}

/// Today in the daemon's local time, `YYYY-MM-DD`.
pub fn today() -> String {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64);
    let t = super::cron::local(secs);
    format!("{:04}-{:02}-{:02}", t.year, t.month, t.day)
}

/// A title from a prompt: its first non-empty line.
pub fn title_of(prompt: Option<&str>) -> String {
    prompt
        .and_then(|p| p.lines().map(str::trim).find(|l| !l.is_empty()))
        .unwrap_or("")
        .chars()
        .take(200)
        .collect()
}

/// Whether a folder name looks like one `new_chat_dir` makes: `YYYY-MM-DD-slug`.
fn is_chat_name(name: Option<&std::ffi::OsStr>) -> bool {
    let Some(name) = name.and_then(|n| n.to_str()) else {
        return false;
    };
    let b = name.as_bytes();
    b.len() > 11
        && b[..10].iter().enumerate().all(|(i, c)| match i {
            4 | 7 => *c == b'-',
            _ => c.is_ascii_digit(),
        })
        && b[10] == b'-'
        && b[11..]
            .iter()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == b'-')
}

/// Check a move of chat folder `path` to `dest`, answering the canonical
/// source and the destination. `path` must be a direct child of the chats
/// folder and no symlink; `dest` must be absolute, not exist, and sit in an
/// existing folder outside the chat itself.
pub fn check_move(root: &Path, path: &Path, dest: &Path) -> Result<(PathBuf, PathBuf), String> {
    let root = open_root(root)?;
    if !path.is_absolute() || !dest.is_absolute() {
        return Err("both folders must be absolute paths".into());
    }
    let meta = std::fs::symlink_metadata(path)
        .map_err(|e| format!("no chat folder {}: {e}", path.display()))?;
    if !meta.is_dir() {
        return Err(format!("{} is a symlink or not a folder", path.display()));
    }
    let source = path
        .canonicalize()
        .map_err(|e| format!("can't resolve {}: {e}", path.display()))?;
    if !is_chat_name(source.file_name()) {
        return Err(format!(
            "{} is not a chat folder (not named <date>-<title>)",
            path.display()
        ));
    }
    if source.parent() != Some(root.as_path()) {
        return Err(format!(
            "{} is not a chat folder (not directly in {})",
            path.display(),
            root.display()
        ));
    }
    match std::fs::symlink_metadata(dest) {
        Err(e) if e.kind() == ErrorKind::NotFound => {}
        Ok(_) => return Err(format!("{} already exists", dest.display())),
        Err(e) => return Err(format!("can't check {}: {e}", dest.display())),
    }
    let (Some(parent), Some(name)) = (dest.parent(), dest.file_name()) else {
        return Err(format!("{} has no parent folder", dest.display()));
    };
    if !parent.is_dir() {
        return Err(format!("{} is not a folder", parent.display()));
    }
    let parent = parent
        .canonicalize()
        .map_err(|e| format!("can't resolve {}: {e}", parent.display()))?;
    if parent.starts_with(&source) {
        return Err("a chat folder can't move into itself".into());
    }
    Ok((source, parent.join(name)))
}

/// Rename without replacing: the destination may appear between the check
/// and the move.
fn rename_new(from: &Path, to: &Path) -> std::io::Result<()> {
    #[cfg(target_os = "linux")]
    {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;
        let from = CString::new(from.as_os_str().as_bytes())?;
        let to = CString::new(to.as_os_str().as_bytes())?;
        // The raw syscall, because the static musl builds have no renameat2
        // wrapper. SAFETY: both are valid NUL-terminated paths for the call's
        // length.
        let rc = unsafe {
            libc::syscall(
                libc::SYS_renameat2,
                libc::AT_FDCWD,
                from.as_ptr(),
                libc::AT_FDCWD,
                to.as_ptr(),
                libc::RENAME_NOREPLACE,
            )
        };
        if rc == 0 {
            Ok(())
        } else {
            Err(std::io::Error::last_os_error())
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        if std::fs::symlink_metadata(to).is_ok() {
            return Err(ErrorKind::AlreadyExists.into());
        }
        std::fs::rename(from, to)
    }
}

impl Server {
    /// The configured chats folder, `~` expanded.
    pub fn chats_dir(&self) -> Result<PathBuf, String> {
        self.cfg.chats.resolved()
    }

    /// A fresh folder for a "No folder" chat. Not trusted: nothing here
    /// touches the trusted folder list.
    pub(super) fn new_chat_dir(&self, title: &str) -> Result<PathBuf, String> {
        create(&self.chats_dir()?, &today(), title)
    }

    /// Panes that still run in (or would restart in) `dir`.
    fn panes_in(&self, dir: &Path) -> Vec<PaneId> {
        let mut panes: Vec<PaneId> = self
            .panes
            .iter()
            .filter(|(_, p)| {
                let canon = |c: &Path| c.canonicalize().unwrap_or_else(|_| c.to_path_buf());
                p.cwd.as_deref().is_some_and(|c| canon(c).starts_with(dir))
                    || p.agent.as_ref().is_some_and(|a| {
                        a.spec
                            .cwd
                            .as_deref()
                            .is_some_and(|c| canon(c).starts_with(dir))
                    })
            })
            .map(|(id, _)| *id)
            .collect();
        panes.sort_unstable();
        panes
    }

    /// `chat_to_workspace` (#111): move a chat folder to `dest`.
    pub(super) fn chat_to_workspace(
        &mut self,
        path: &str,
        dest: &str,
        check: bool,
    ) -> Result<PathBuf, String> {
        let (source, dest) = check_move(&self.chats_dir()?, Path::new(path), Path::new(dest))?;
        if check {
            return Ok(dest);
        }
        let busy = self.panes_in(&source);
        if !busy.is_empty() {
            let list: Vec<String> = busy.iter().map(ToString::to_string).collect();
            return Err(format!(
                "pane {} still runs in this chat's folder: close it first",
                list.join(", ")
            ));
        }
        // Trust is kept per path and outlives a deleted folder: a stale entry
        // must not make the moved chat (written by an untrusted agent)
        // trusted at once.
        self.trust.untrust(&dest)?;
        rename_new(&source, &dest).map_err(|e| match e.raw_os_error() {
            Some(libc::EXDEV) => format!(
                "{} is on another file system than the chats folder: pick a folder on the same one",
                dest.display()
            ),
            _ => format!("can't move the chat to {}: {e}", dest.display()),
        })?;
        Ok(dest)
    }
}
