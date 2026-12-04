//! File transfer between a client and an agent pane's folder (#28):
//! `PUT /files/<pane>?name=<name>` uploads, `GET`/`HEAD
//! /files/<pane>?path=<relative path>` downloads.
//!
//! It is plain HTTP on the two listeners the daemon already has (loopback TCP
//! for paired devices, the Unix socket for the local CLI), so a file is
//! streamed to disk in chunks instead of crossing the WebSocket as one frame.
//!
//! The folder an agent runs in is writable by the agent, so nothing in it is
//! trusted: a path is walked one component at a time with `openat` and
//! `O_NOFOLLOW`, and what was opened is checked after opening.

use std::collections::HashMap;
use std::ffi::{CStr, CString, OsStr};
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::net::Shutdown;
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, SyncSender};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use crate::auth::Reject;
use crate::config::ServerConfig;
use crate::layout::PaneId;
use crate::transport::Stream;

use super::ServerEvent;
use super::agent::{invisible, visible};
use super::dictation::Dictation;
use super::remote::{self, Head, Remote};

/// The request target every file transfer starts with.
const PREFIX: &str = "/files/";
/// Where uploads go unless the client asks for the folder itself. It lies in
/// the agent's folder so the agent can read what arrives without leaving it.
pub const UPLOADS_DIR: &str = ".perch-uploads";
/// Bytes of a body held in memory at a time.
const CHUNK: usize = 64 * 1024;
/// Transfers running at once, in total and per device (the local user counts
/// as one device).
pub const MAX_TRANSFERS: usize = 4;
pub const MAX_DEVICE_TRANSFERS: usize = 2;
const MAX_NAME: usize = 120;
const MAX_PATH: usize = 4096;
const MAX_DEPTH: usize = 64;
/// Names tried when keeping both files on a clash.
const MAX_RENAMES: u32 = 999;
/// How often a blocked transfer looks at its limits.
const POLL: Duration = Duration::from_millis(if cfg!(test) { 20 } else { 200 });
/// A transfer that moves no byte for this long is dropped.
const IDLE: Duration = Duration::from_secs(if cfg!(test) { 1 } else { 20 });
/// The longest one transfer may take.
const DEADLINE: Duration = Duration::from_secs(if cfg!(test) { 20 } else { 600 });
/// How often a running transfer checks that its device was not revoked.
const REVOKE_CHECK: Duration = Duration::from_millis(250);
/// Time spent reading the rest of a refused body, so the client gets to see
/// the answer instead of a reset.
const DRAIN: Duration = Duration::from_secs(if cfg!(test) { 2 } else { 15 });
const DRAIN_IDLE: Duration = Duration::from_millis(if cfg!(test) { 200 } else { 2000 });
/// Body drained for a request that was not authenticated.
const STRANGER_DRAIN: u64 = 64 * 1024;

/// What the actor knows about an agent pane that files go to and come from.
pub struct AgentFolder {
    pub dir: Option<PathBuf>,
    pub agent: String,
}

/// A refused request: the status, why, and how much of the body to swallow.
#[derive(Debug)]
pub struct Refusal {
    pub status: u16,
    pub message: String,
    pub(super) drain: u64,
}

impl Refusal {
    pub(super) fn new(status: u16, message: impl Into<String>) -> Self {
        Self {
            status,
            message: message.into(),
            drain: STRANGER_DRAIN,
        }
    }

    fn io(what: &str, error: &io::Error) -> Self {
        eprintln!("perch: file transfer: {what}: {error}");
        Self::new(500, format!("could not {what}"))
    }

    pub fn busy() -> Self {
        Self::new(503, "too many file transfers at once, try again")
    }
}

type Checked<T> = Result<T, Refusal>;

/// Folders and files nothing may be read from or written to, whatever pane
/// they are reached through.
pub struct Guard {
    home: Option<PathBuf>,
    protected: Vec<PathBuf>,
    /// Device and inode of each protected place that existed at start, so one
    /// moved into an agent's folder later is still recognised.
    pinned: Vec<(u64, u64)>,
}

impl Guard {
    fn new(home: Option<PathBuf>, protected: Vec<PathBuf>) -> Self {
        let pinned = protected
            .iter()
            .filter_map(|entry| fs::metadata(entry).ok())
            .map(|meta| (meta.dev(), meta.ino()))
            .collect();
        Self {
            home,
            protected,
            pinned,
        }
    }

    /// perch's own config, state and runtime folders, and the places that hold
    /// this user's keys and tokens.
    pub fn system() -> Self {
        let home = dirs::home_dir();
        let mut protected = vec![crate::config::config_dir()];
        protected.extend(dirs::config_dir().map(|dir| dir.join("amux")));
        protected.extend(crate::ipc::state_dir().ok());
        protected.extend(
            crate::ipc::socket_path("default")
                .parent()
                .map(Path::to_path_buf),
        );
        if let Some(home) = &home {
            for name in [
                ".ssh",
                ".claude",
                ".claude.json",
                ".codex",
                ".gnupg",
                ".aws",
                ".kube",
                ".netrc",
                ".git-credentials",
                ".config/gh",
                ".config/gcloud",
                ".docker/config.json",
            ] {
                protected.push(home.join(name));
            }
        }
        for var in ["CODEX_HOME", "CLAUDE_CONFIG_DIR"] {
            protected.extend(
                std::env::var_os(var)
                    .filter(|value| !value.is_empty())
                    .map(PathBuf::from),
            );
        }
        Self::new(home, protected)
    }

    /// Whether a canonical path is a protected place or lies inside one.
    fn blocks(&self, path: &Path) -> bool {
        self.protected.iter().any(|entry| {
            path.starts_with(entry)
                || fs::canonicalize(entry).is_ok_and(|real| path.starts_with(real))
        })
    }

    /// Whether an opened file or folder is one of the protected ones, reached
    /// under another name (a bind mount, a case-insensitive filesystem).
    fn is_protected(&self, file: &File) -> bool {
        let Ok(opened) = file.metadata() else {
            return true;
        };
        let id = (opened.dev(), opened.ino());
        self.pinned.contains(&id)
            || self
                .protected
                .iter()
                .any(|entry| fs::metadata(entry).is_ok_and(|meta| (meta.dev(), meta.ino()) == id))
    }

    /// The canonical folder transfers of an agent pane are confined to. `/`
    /// and the home folder would confine nothing.
    fn root(&self, dir: &Path) -> Checked<PathBuf> {
        let root = fs::canonicalize(dir)
            .map_err(|_| Refusal::new(404, "the agent's folder is not there any more"))?;
        let home = self
            .home
            .as_ref()
            .map(|home| fs::canonicalize(home).unwrap_or_else(|_| home.clone()));
        if root.parent().is_none() || home.is_some_and(|home| home.starts_with(&root)) {
            return Err(Refusal::new(
                403,
                "no file transfer for an agent running in / or your home folder: start it in a \
                 project folder",
            ));
        }
        if self.blocks(&root) {
            return Err(Refusal::new(403, "that folder is protected"));
        }
        // Another user who can rename the folder or one above it could swap
        // in their own files under the paths perch hands out.
        let shared = root.ancestors().find(|dir| {
            fs::symlink_metadata(dir).map_or(true, |meta| !private(&meta, *dir == root))
        });
        if let Some(dir) = shared {
            return Err(Refusal::new(
                403,
                format!(
                    "no file transfer: {} can be changed by other users",
                    visible(&dir.display().to_string())
                ),
            ));
        }
        // The path goes into a prompt, one per line.
        if root
            .to_str()
            .is_none_or(|s| s.chars().any(char::is_control))
        {
            return Err(Refusal::new(
                403,
                "the agent's folder name has characters perch can't pass on",
            ));
        }
        Ok(root)
    }

    /// Open the canonical root itself.
    fn open_root(&self, root: &Path) -> Checked<File> {
        let path = c_name(root.as_os_str())?;
        let dir = open_at(None, &path, libc::O_RDONLY | libc::O_DIRECTORY, 0)
            .map_err(|error| Refusal::io("open the agent's folder", &error))?;
        if self.is_protected(&dir) {
            return Err(Refusal::new(403, "that folder is protected"));
        }
        Ok(dir)
    }

    /// Open a file below `dir` for download. `relative` may pass through
    /// symlinks that stay inside the folder, never through ones leaving it.
    pub fn open_download(&self, dir: &Path, relative: &str, limit: u64) -> Checked<(File, u64)> {
        check_relative(relative)?;
        let root = self.root(dir)?;
        let real = fs::canonicalize(root.join(relative)).map_err(|error| match error.kind() {
            io::ErrorKind::NotFound => Refusal::new(404, "no such file"),
            _ => Refusal::new(403, "that path can't be followed"),
        })?;
        let inside = real
            .strip_prefix(&root)
            .ok()
            .filter(|rest| !rest.as_os_str().is_empty())
            .ok_or_else(|| Refusal::new(403, "that path leaves the agent's folder"))?;
        if self.blocks(&real) {
            return Err(Refusal::new(403, "that file is protected"));
        }
        // `real` has no symlinks left; one swapped in since fails to open.
        let mut at = self.open_root(&root)?;
        let mut parts = inside.iter().peekable();
        while let Some(part) = parts.next() {
            let last = parts.peek().is_none();
            let flags =
                libc::O_RDONLY | libc::O_NONBLOCK | if last { 0 } else { libc::O_DIRECTORY };
            at = open_at(Some(&at), &c_name(part)?, flags, 0)
                .map_err(|_| Refusal::new(403, "that path changed while it was opened"))?;
            if self.is_protected(&at) {
                return Err(Refusal::new(403, "that file is protected"));
            }
        }
        let meta = at
            .metadata()
            .map_err(|error| Refusal::io("read the file", &error))?;
        if !meta.is_file() {
            return Err(Refusal::new(403, "only plain files can be downloaded"));
        }
        // A second name could be a file from anywhere on the same disk.
        if meta.nlink() > 1 {
            return Err(Refusal::new(
                403,
                "that file has other hard links, so perch won't send it",
            ));
        }
        if meta.len() > limit {
            return Err(Refusal::new(
                413,
                format!(
                    "the file is larger than the download limit of {}",
                    size(limit)
                ),
            ));
        }
        Ok((at, meta.len()))
    }

    /// A temporary file in the destination folder, to be renamed to `name`
    /// once the whole body arrived.
    pub fn upload(
        &self,
        dir: &Path,
        agent: &str,
        name: &str,
        dest: Dest,
        exists: Exists,
    ) -> Checked<Upload> {
        let root = self.root(dir)?;
        let mut shown = root.clone();
        let mut at = self.open_root(&root)?;
        if dest == Dest::Uploads {
            // The agent id names a folder: only what perch itself generates.
            if agent.is_empty() || !agent.bytes().all(|c| c.is_ascii_alphanumeric()) {
                return Err(Refusal::new(500, "this agent has an unusable id"));
            }
            for (depth, part) in [UPLOADS_DIR, agent].into_iter().enumerate() {
                at = self.make_dir(&at, part)?;
                shown.push(part);
                if depth == 0 {
                    keep_out_of_git(&at);
                }
            }
        }
        if self.blocks(&shown) || self.blocks(&shown.join(name)) {
            return Err(Refusal::new(403, "that place is protected"));
        }
        let name = c_name(OsStr::new(name))?;
        if exists == Exists::Fail && stat_at(&at, &name)?.is_some() {
            return Err(exists_already(&shown, &name));
        }
        if exists == Exists::Replace
            && stat_at(&at, &name)?.is_some_and(|mode| mode & libc::S_IFMT != libc::S_IFREG)
        {
            return Err(Refusal::new(409, "only a plain file can be replaced"));
        }
        let mut random = [0u8; 12];
        getrandom::fill(&mut random).map_err(|_| Refusal::new(500, "no random bytes"))?;
        let tmp: String = random.iter().map(|b| format!("{b:02x}")).collect();
        let tmp = c_name(OsStr::new(&format!(".perch-part-{tmp}")))?;
        let file = open_at(
            Some(&at),
            &tmp,
            libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL,
            0o600,
        )
        .map_err(|error| Refusal::io("create the file", &error))?;
        Ok(Upload {
            dir: at,
            shown,
            name,
            tmp: Some(tmp),
            file,
            exists,
        })
    }

    /// `name` below `at`, created if missing. A symlink or a file in its place
    /// is refused rather than followed.
    fn make_dir(&self, at: &File, name: &str) -> Checked<File> {
        let name = c_name(OsStr::new(name))?;
        // SAFETY: `at` is an open folder and `name` a NUL-terminated string.
        if unsafe { libc::mkdirat(at.as_raw_fd(), name.as_ptr(), 0o700) } != 0 {
            let error = io::Error::last_os_error();
            if error.kind() != io::ErrorKind::AlreadyExists {
                return Err(Refusal::io("create the uploads folder", &error));
            }
        }
        let dir = open_at(Some(at), &name, libc::O_RDONLY | libc::O_DIRECTORY, 0)
            .map_err(|_| Refusal::new(403, "the uploads folder is not a plain folder"))?;
        if self.is_protected(&dir) {
            return Err(Refusal::new(403, "that folder is protected"));
        }
        // Made by someone else, or open to them: they could swap the files.
        let meta = dir
            .metadata()
            .map_err(|error| Refusal::io("look at the uploads folder", &error))?;
        if meta.uid() != euid() || meta.mode() & 0o022 != 0 {
            return Err(Refusal::new(
                403,
                "the uploads folder belongs to or is writable by someone else",
            ));
        }
        Ok(dir)
    }
}

fn euid() -> u32 {
    // SAFETY: geteuid has no preconditions and cannot fail.
    unsafe { libc::geteuid() }
}

/// Whether only this user (and root) can rename what is in a folder. A sticky
/// folder such as `/tmp` only lets owners rename their own entries; a folder
/// writable by the user's own group counts as private, as with user private
/// groups. The agent's folder itself may not be open to everyone at all.
fn private(meta: &fs::Metadata, own: bool) -> bool {
    let mode = meta.mode();
    let sticky = mode & 0o1000 != 0;
    // SAFETY: getegid has no preconditions and cannot fail.
    let group = meta.gid() == unsafe { libc::getegid() };
    (meta.uid() == euid() || meta.uid() == 0)
        && (mode & 0o002 == 0 || (sticky && !own))
        && (mode & 0o020 == 0 || sticky || group)
}

/// Uploads are not part of the project: a `.gitignore` keeps them out of it.
fn keep_out_of_git(dir: &File) {
    let flags = libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL;
    if let Ok(mut file) = open_at(Some(dir), c".gitignore", flags, 0o600) {
        let _ = file.write_all(b"*\n");
    }
}

/// Open relative to `dir` (or an absolute path without one), never following a
/// symlink in the last component and never keeping the descriptor across exec.
fn open_at(dir: Option<&File>, name: &CStr, flags: i32, mode: libc::c_uint) -> io::Result<File> {
    let at = dir.map_or(libc::AT_FDCWD, |dir| dir.as_raw_fd());
    let flags = flags | libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NOCTTY;
    // SAFETY: `at` is AT_FDCWD or an open folder, `name` is NUL-terminated.
    let fd = unsafe { libc::openat(at, name.as_ptr(), flags, mode) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: openat returned a new descriptor that nothing else owns.
    Ok(unsafe { File::from_raw_fd(fd) })
}

/// The file type and mode of `name` in `dir`, without following a symlink.
fn stat_at(dir: &File, name: &CStr) -> Checked<Option<libc::mode_t>> {
    // SAFETY: an all-zero stat is a valid buffer for fstatat to fill.
    let mut stat: libc::stat = unsafe { std::mem::zeroed() };
    // SAFETY: `dir` is an open folder, `name` is NUL-terminated.
    let rc = unsafe {
        libc::fstatat(
            dir.as_raw_fd(),
            name.as_ptr(),
            &mut stat,
            libc::AT_SYMLINK_NOFOLLOW,
        )
    };
    if rc == 0 {
        return Ok(Some(stat.st_mode));
    }
    let error = io::Error::last_os_error();
    match error.kind() {
        io::ErrorKind::NotFound => Ok(None),
        _ => Err(Refusal::io("look at the destination", &error)),
    }
}

fn unlink_at(dir: &File, name: &CStr) {
    // SAFETY: `dir` is an open folder, `name` is NUL-terminated.
    unsafe { libc::unlinkat(dir.as_raw_fd(), name.as_ptr(), 0) };
}

fn rename_at(dir: &File, from: &CStr, to: &CStr) -> io::Result<()> {
    let fd = dir.as_raw_fd();
    // SAFETY: `fd` is an open folder, both names are NUL-terminated.
    match unsafe { libc::renameat(fd, from.as_ptr(), fd, to.as_ptr()) } {
        0 => Ok(()),
        _ => Err(io::Error::last_os_error()),
    }
}

/// Give `from` the name `to` only if nothing has it. `from` is gone after
/// success.
fn move_new(dir: &File, from: &CStr, to: &CStr) -> io::Result<()> {
    let fd = dir.as_raw_fd();
    // SAFETY: `fd` is an open folder, both names are NUL-terminated.
    if unsafe { libc::linkat(fd, from.as_ptr(), fd, to.as_ptr(), 0) } == 0 {
        unlink_at(dir, from);
        return Ok(());
    }
    let error = io::Error::last_os_error();
    if !matches!(
        error.raw_os_error(),
        Some(libc::EPERM | libc::EOPNOTSUPP | libc::ENOSYS)
    ) {
        return Err(error);
    }
    // No hard links on this filesystem: reserve the name, then move over it.
    let flags = libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL;
    drop(open_at(Some(dir), to, flags, 0o600)?);
    rename_at(dir, from, to).inspect_err(|_| unlink_at(dir, to))
}

fn c_name(name: &OsStr) -> Checked<CString> {
    CString::new(name.as_bytes()).map_err(|_| Refusal::new(400, "a name holds a NUL byte"))
}

fn exists_already(dir: &Path, name: &CStr) -> Refusal {
    let path = dir.join(OsStr::from_bytes(name.to_bytes()));
    Refusal::new(
        409,
        format!("{} exists already", visible(&path.display().to_string())),
    )
}

/// A download path: relative, with plain components only.
fn check_relative(path: &str) -> Checked<()> {
    let bad = |why| Err(Refusal::new(400, why));
    if path.is_empty() || path.len() > MAX_PATH || path.contains('\0') {
        return bad("bad path");
    }
    if path.starts_with('/') {
        return bad("the path must be relative to the agent's folder");
    }
    if path.split('/').count() > MAX_DEPTH
        || path.split('/').any(|part| matches!(part, "" | "." | ".."))
    {
        return bad("the path may not hold \"..\", \".\" or empty parts");
    }
    Ok(())
}

/// A safe file name made of whatever a client called the file: one component,
/// never hidden, never starting like a flag, no spaces, controls or invisible
/// characters.
pub fn clean_name(raw: &str) -> String {
    let base = raw.rsplit(['/', '\\']).next().unwrap_or_default();
    let mapped: String = base
        .chars()
        .filter(|c| !c.is_control() && !invisible(*c))
        .map(|c| {
            if c.is_alphanumeric() || "._-+()@,".contains(c) {
                c
            } else {
                '_'
            }
        })
        .collect();
    let trimmed = mapped.trim_start_matches(['.', '-']).trim_end_matches('.');
    if trimmed.is_empty() {
        return "upload".into();
    }
    if trimmed.len() <= MAX_NAME {
        return trimmed.into();
    }
    let (stem, extension) = split_name(trimmed);
    let extension = if extension.len() <= 16 { extension } else { "" };
    let mut end = MAX_NAME - extension.len();
    while !stem.is_char_boundary(end.min(stem.len())) {
        end -= 1;
    }
    format!("{}{extension}", &stem[..end.min(stem.len())])
}

/// `photo.jpg` as `("photo", ".jpg")`.
fn split_name(name: &str) -> (&str, &str) {
    match name.rfind('.') {
        Some(at) if at > 0 => name.split_at(at),
        _ => (name, ""),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Dest {
    /// `<folder>/.perch-uploads/<agent id>/`.
    Uploads,
    /// The agent's folder itself.
    Folder,
}

/// What to do when the name is taken. Replacing is only ever asked for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Exists {
    Fail,
    Rename,
    Replace,
}

/// An upload in progress. Dropping it unfinished removes the partial file.
pub struct Upload {
    dir: File,
    shown: PathBuf,
    name: CString,
    tmp: Option<CString>,
    file: File,
    exists: Exists,
}

impl Upload {
    /// Move the complete file to its name and return the path it has.
    pub fn finish(mut self) -> Checked<PathBuf> {
        self.file
            .sync_all()
            .map_err(|error| Refusal::io("write the file", &error))?;
        let tmp = self.tmp.clone().expect("not finished yet");
        let wanted = self.name.to_string_lossy().into_owned();
        let mut name = self.name.clone();
        let failed = |error| Refusal::io("name the file", &error);
        match self.exists {
            Exists::Replace => rename_at(&self.dir, &tmp, &name).map_err(failed)?,
            Exists::Fail => match move_new(&self.dir, &tmp, &name) {
                Ok(()) => {}
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                    return Err(exists_already(&self.shown, &name));
                }
                Err(error) => return Err(failed(error)),
            },
            Exists::Rename => {
                let (stem, extension) = split_name(&wanted);
                let mut number = 1;
                loop {
                    match move_new(&self.dir, &tmp, &name) {
                        Ok(()) => break,
                        Err(error)
                            if error.kind() == io::ErrorKind::AlreadyExists
                                && number < MAX_RENAMES =>
                        {
                            number += 1;
                            name = c_name(OsStr::new(&format!("{stem}-{number}{extension}")))?;
                        }
                        Err(error) => return Err(failed(error)),
                    }
                }
            }
        }
        self.tmp = None;
        // The new name is on disk before the client hears of it.
        let _ = self.dir.sync_all();
        Ok(self.shown.join(OsStr::from_bytes(name.to_bytes())))
    }
}

impl Drop for Upload {
    fn drop(&mut self) {
        if let Some(tmp) = &self.tmp {
            unlink_at(&self.dir, tmp);
        }
    }
}

/// What the daemon's connections share about file transfers.
pub struct Files {
    upload_limit: u64,
    download_limit: u64,
    guard: Guard,
    running: Mutex<HashMap<String, usize>>,
    stopping: AtomicBool,
    /// Dictation (#63) shares the listeners' transfer rules.
    pub(super) dictation: Dictation,
}

/// One of the running transfers, released on drop.
pub struct Slot {
    files: Arc<Files>,
    key: String,
}

impl Drop for Slot {
    fn drop(&mut self) {
        let mut running = self.files.running();
        if let Some(count) = running.get_mut(&self.key) {
            *count -= 1;
            if *count == 0 {
                running.remove(&self.key);
            }
        }
    }
}

impl Files {
    pub fn new(cfg: &ServerConfig) -> Self {
        Self {
            upload_limit: cfg.max_upload_mb.saturating_mul(1024 * 1024),
            download_limit: cfg.max_download_mb.saturating_mul(1024 * 1024),
            guard: Guard::system(),
            running: Mutex::new(HashMap::new()),
            stopping: AtomicBool::new(false),
            dictation: Dictation::default(),
        }
    }

    /// Also take recordings for dictation.
    pub fn with_dictation(mut self, dictation: Dictation) -> Self {
        self.dictation = dictation;
        self
    }

    /// The daemon is going away: running transfers end at their next poll.
    pub fn stop(&self) {
        self.stopping.store(true, Ordering::Relaxed);
    }

    fn running(&self) -> MutexGuard<'_, HashMap<String, usize>> {
        self.running
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
    }

    pub fn reserve(self: &Arc<Self>, request: &Request) -> Option<Slot> {
        let key = request.device.clone().unwrap_or_default();
        let mut running = self.running();
        if running.values().sum::<usize>() >= MAX_TRANSFERS
            || running.get(&key).copied().unwrap_or(0) >= MAX_DEVICE_TRANSFERS
        {
            return None;
        }
        *running.entry(key.clone()).or_default() += 1;
        Some(Slot {
            files: Arc::clone(self),
            key,
        })
    }

    /// Check who asks and what for. Nothing is read from disk here.
    pub fn parse(&self, head: &[u8], peer: Peer) -> Checked<Request> {
        let head = request_head(head)?;
        let (method, target) = (head.method, head.target);
        let device = authorize(&head, method == "PUT", peer)?;
        // Everything below is for an authenticated client only.
        let length = head.content_length()?;
        let drain = length
            .unwrap_or(0)
            .min(self.upload_limit.max(1024 * 1024).saturating_mul(4));
        let authenticated = |mut refusal: Refusal| {
            refusal.drain = drain;
            refusal
        };
        let chunked = head.only("transfer-encoding")?.is_some();
        let (pane, op) = self
            .operation(method, target, length, chunked)
            .map_err(authenticated)?;
        let expect_continue = head
            .only("expect")?
            .is_some_and(|value| value.eq_ignore_ascii_case("100-continue"));
        Ok(Request {
            pane,
            op,
            device,
            expect_continue,
        })
    }

    fn operation(
        &self,
        method: &str,
        target: &str,
        length: Option<u64>,
        chunked: bool,
    ) -> Checked<(PaneId, Op)> {
        let bad = |why: &str| Refusal::new(400, why);
        if !matches!(method, "PUT" | "GET" | "HEAD") {
            return Err(Refusal::new(405, "method not allowed"));
        }
        let rest = target
            .strip_prefix(PREFIX)
            .ok_or_else(|| Refusal::new(404, "not found"))?;
        let (pane, query) = rest.split_once('?').unwrap_or((rest, ""));
        let pane: PaneId = pane
            .parse()
            .map_err(|_| Refusal::new(404, "no such pane"))?;
        let mut params = parse_query(query).ok_or_else(|| bad("bad query"))?;
        let op = if method == "PUT" {
            let name = params
                .remove("name")
                .ok_or_else(|| bad("name is missing"))?;
            let dest = match params.remove("dest").as_deref() {
                None | Some("uploads") => Dest::Uploads,
                Some("folder") => Dest::Folder,
                Some(_) => return Err(bad("dest is \"uploads\" or \"folder\"")),
            };
            let exists = match params.remove("exists").as_deref() {
                None | Some("fail") => Exists::Fail,
                Some("rename") => Exists::Rename,
                Some("replace") => Exists::Replace,
                Some(_) => return Err(bad("exists is \"fail\", \"rename\" or \"replace\"")),
            };
            if chunked {
                return Err(bad("send the file with a Content-Length, not chunked"));
            }
            let length = length.ok_or_else(|| Refusal::new(411, "Content-Length is missing"))?;
            if length > self.upload_limit {
                return Err(Refusal::new(
                    413,
                    format!(
                        "the file is larger than the upload limit of {}",
                        size(self.upload_limit)
                    ),
                ));
            }
            Op::Upload {
                name: clean_name(&name),
                dest,
                exists,
                length,
            }
        } else {
            let path = params
                .remove("path")
                .ok_or_else(|| bad("path is missing"))?;
            check_relative(&path)?;
            Op::Download {
                path,
                head: method == "HEAD",
            }
        };
        if !params.is_empty() {
            return Err(bad("unknown query parameter"));
        }
        Ok((pane, op))
    }
}

/// A request head split into its parts, not yet authorized.
pub(super) struct RequestHead<'a> {
    pub method: &'a str,
    pub target: &'a str,
    headers: Vec<(&'a str, &'a str)>,
}

impl<'a> RequestHead<'a> {
    pub fn headers(&self) -> Vec<(&'a str, &'a str)> {
        self.headers.clone()
    }

    /// A header that may appear once at most.
    pub fn only(&self, wanted: &str) -> Checked<Option<&'a str>> {
        let mut found = self
            .headers
            .iter()
            .filter(|(name, _)| name.eq_ignore_ascii_case(wanted))
            .map(|(_, value)| *value);
        match (found.next(), found.next()) {
            (value, None) => Ok(value),
            _ => Err(Refusal::new(400, format!("repeated {wanted} header"))),
        }
    }

    pub fn content_length(&self) -> Checked<Option<u64>> {
        self.only("content-length")?
            .map(|value| {
                value
                    .bytes()
                    .all(|c| c.is_ascii_digit())
                    .then(|| value.parse::<u64>().ok())
                    .flatten()
                    .ok_or_else(|| Refusal::new(400, "bad content length"))
            })
            .transpose()
    }
}

pub(super) fn request_head(head: &[u8]) -> Checked<RequestHead<'_>> {
    let bad = |why: &str| Refusal::new(400, why);
    let head = std::str::from_utf8(head).map_err(|_| bad("bad request"))?;
    let mut lines = head.split("\r\n");
    let mut first = lines.next().unwrap_or_default().split(' ');
    let (method, target, version) = (first.next(), first.next(), first.next());
    let (Some(method), Some(target)) = (method, target) else {
        return Err(bad("bad request"));
    };
    if first.next().is_some() || !version.is_some_and(|v| v.starts_with("HTTP/1.")) {
        return Err(bad("bad request"));
    }
    let mut headers = Vec::new();
    for line in lines.filter(|line| !line.is_empty()) {
        let (name, value) = line.split_once(':').ok_or_else(|| bad("bad header"))?;
        headers.push((name.trim(), value.trim()));
    }
    Ok(RequestHead {
        method,
        target,
        headers,
    })
}

/// Who may go on: the device that asked, or `None` for the local user.
pub(super) fn authorize(head: &RequestHead, writes: bool, peer: Peer) -> Checked<Option<String>> {
    match peer {
        Peer::Local { in_pane: true } => Err(Refusal::new(403, IN_PANE)),
        Peer::Local { in_pane: false } => Ok(None),
        Peer::Remote(remote) => {
            let site = head.only("sec-fetch-site")?;
            let checked = Head::from_pairs(head.headers.iter().copied())
                .and_then(|parsed| remote.check_files(&parsed, writes, site));
            Ok(Some(checked.map_err(refused)?.id))
        }
    }
}

const IN_PANE: &str = "refused inside a perch pane: a process a pane started must not move files \
     through the daemon";

/// Who sent the request.
#[derive(Clone, Copy)]
pub enum Peer<'a> {
    /// The same user on the Unix socket.
    Local { in_pane: bool },
    /// A TCP peer, which needs a device token.
    Remote(&'a Remote),
}

fn refused(reject: Reject) -> Refusal {
    Refusal::new(reject.status(), remote::reject_message(reject))
}

/// An authorized, well-formed request.
#[derive(Debug)]
pub struct Request {
    pane: PaneId,
    op: Op,
    /// The paired device that asked; `None` for the local user.
    pub device: Option<String>,
    expect_continue: bool,
}

#[derive(Debug)]
enum Op {
    Upload {
        name: String,
        dest: Dest,
        exists: Exists,
        length: u64,
    },
    Download {
        path: String,
        head: bool,
    },
}

/// Whether a request head is for the file endpoints.
pub fn handles(head: &[u8]) -> bool {
    head.split(|byte| *byte == b' ')
        .nth(1)
        .is_some_and(|target| target.starts_with(PREFIX.as_bytes()))
}

/// `a=1&b=x%20y`. `None` for a malformed or repeated parameter.
pub(super) fn parse_query(query: &str) -> Option<HashMap<String, String>> {
    let mut params = HashMap::new();
    for pair in query.split('&').filter(|pair| !pair.is_empty()) {
        let (key, value) = pair.split_once('=')?;
        if params
            .insert(key.to_owned(), percent_decode(value)?)
            .is_some()
        {
            return None;
        }
    }
    Some(params)
}

/// Strict percent decoding to UTF-8; `+` stays a plus.
fn percent_decode(value: &str) -> Option<String> {
    let mut bytes = value.bytes();
    let mut out = Vec::with_capacity(value.len());
    while let Some(byte) = bytes.next() {
        if byte != b'%' {
            out.push(byte);
            continue;
        }
        let mut digit = || char::from(bytes.next()?).to_digit(16);
        let (high, low) = (digit()?, digit()?);
        out.push((high * 16 + low) as u8);
    }
    String::from_utf8(out).ok().filter(|s| !s.contains('\0'))
}

/// Everything but the characters RFC 3986 never needs escaped.
pub fn percent_encode(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || b"-._~".contains(&byte) {
            out.push(char::from(byte));
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

fn size(bytes: u64) -> String {
    format!("{} MiB", bytes / (1024 * 1024))
}

/// `attachment` with the file's name, twice: ASCII for old clients and RFC 8187
/// for the rest. The name comes from the agent's folder, so nothing of it
/// reaches the header unescaped.
fn disposition(path: &str) -> String {
    let name: String = path
        .rsplit('/')
        .next()
        .unwrap_or_default()
        .chars()
        .map(|c| {
            if c.is_control() || invisible(c) {
                '_'
            } else {
                c
            }
        })
        .collect();
    let ascii: String = name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || "._- ".contains(c) {
                c
            } else {
                '_'
            }
        })
        .collect();
    format!(
        "attachment; filename=\"{ascii}\"; filename*=UTF-8''{}",
        percent_encode(&name)
    )
}

pub(super) fn json_response(status: u16, body: &Value) -> Vec<u8> {
    let body = body.to_string();
    format!(
        "HTTP/1.1 {status} {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\
         Cache-Control: no-store\r\nX-Content-Type-Options: nosniff\r\n\
         Cross-Origin-Resource-Policy: same-origin\r\nConnection: close\r\n\r\n{body}",
        remote::reason(status),
        body.len()
    )
    .into_bytes()
}

/// The headers of a download: always an attachment of opaque bytes, so no
/// browser renders what an agent wrote as a page of the app's origin.
/// A tag that changes when the file is replaced or written to, so a live
/// preview (#37) can ask with `HEAD` whether it has to fetch the file again.
fn version_tag(meta: &fs::Metadata, length: u64) -> String {
    format!(
        "\"{:x}-{:x}.{:x}-{length:x}\"",
        meta.ino(),
        meta.mtime(),
        meta.mtime_nsec()
    )
}

fn download_head(path: &str, length: u64, tag: &str) -> Vec<u8> {
    format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nContent-Length: {length}\r\n\
         ETag: {tag}\r\nContent-Disposition: {}\r\nX-Content-Type-Options: nosniff\r\n\
         Content-Security-Policy: default-src 'none'; sandbox; frame-ancestors 'none'\r\n\
         Cross-Origin-Resource-Policy: same-origin\r\nReferrer-Policy: no-referrer\r\n\
         X-Frame-Options: DENY\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n",
        disposition(path)
    )
    .into_bytes()
}

/// A connection in the middle of a transfer: every blocking call returns after
/// [`POLL`] so the limits below are looked at.
pub(super) struct Link<'a> {
    conn: Stream,
    files: &'a Files,
    alive: &'a dyn Fn() -> bool,
    deadline: Instant,
    moved: Instant,
    checked: Instant,
}

impl<'a> Link<'a> {
    pub(super) fn new(
        conn: Stream,
        files: &'a Files,
        alive: &'a dyn Fn() -> bool,
    ) -> io::Result<Self> {
        conn.set_read_timeout(Some(POLL))?;
        conn.set_write_timeout(Some(POLL))?;
        let now = Instant::now();
        Ok(Self {
            conn,
            files,
            alive,
            deadline: now + DEADLINE,
            moved: now,
            checked: now,
        })
    }

    fn check(&mut self) -> io::Result<()> {
        let now = Instant::now();
        let why = if self.files.stopping.load(Ordering::Relaxed) {
            "the daemon is stopping"
        } else if now >= self.deadline {
            "the transfer took too long"
        } else if now.duration_since(self.moved) >= IDLE {
            "the transfer stalled"
        } else if now.duration_since(self.checked) >= REVOKE_CHECK {
            self.checked = now;
            if (self.alive)() {
                return Ok(());
            }
            "the device was revoked"
        } else {
            return Ok(());
        };
        Err(io::Error::new(io::ErrorKind::TimedOut, why))
    }

    /// Give what comes next `time` from now instead of what is left.
    pub(super) fn allow(&mut self, time: Duration) {
        self.deadline = Instant::now() + time;
    }

    pub(super) fn into_conn(self) -> Stream {
        self.conn
    }

    /// While nothing is due from the client: fail when the transfer's limits
    /// are up (a stall aside) or the client closed the connection.
    pub(super) fn waiting(&mut self) -> io::Result<()> {
        self.moved = Instant::now();
        self.check()?;
        let mut byte = [0u8; 1];
        match self.conn.read(&mut byte) {
            Ok(0) => Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "the client went away",
            )),
            Ok(_) => Ok(()),
            Err(error) if retry(&error) => Ok(()),
            Err(error) => Err(error),
        }
    }

    pub(super) fn receive(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        loop {
            self.check()?;
            match self.conn.read(buf) {
                Ok(0) => {
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "the upload ended early",
                    ));
                }
                Ok(n) => {
                    self.moved = Instant::now();
                    return Ok(n);
                }
                Err(error) if retry(&error) => {}
                Err(error) => return Err(error),
            }
        }
    }

    pub(super) fn send(&mut self, mut bytes: &[u8]) -> io::Result<()> {
        while !bytes.is_empty() {
            self.check()?;
            match self.conn.write(bytes) {
                Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
                Ok(n) => {
                    self.moved = Instant::now();
                    bytes = &bytes[n..];
                }
                Err(error) if retry(&error) => {}
                Err(error) => return Err(error),
            }
        }
        self.conn.flush()
    }
}

fn retry(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut | io::ErrorKind::Interrupted
    )
}

/// Answer a refused request, then swallow some of its body so the answer is
/// not lost to a reset.
pub fn refuse(mut conn: Stream, already: usize, refusal: Refusal) -> io::Result<()> {
    conn.set_write_timeout(Some(DRAIN_IDLE))?;
    conn.set_read_timeout(Some(DRAIN_IDLE))?;
    let mut body = json!({"ok": false, "error": refusal.message});
    if refusal.status == 409 {
        body["exists"] = true.into();
    }
    conn.write_all(&json_response(refusal.status, &body))?;
    conn.flush()?;
    let _ = conn.shutdown(Shutdown::Write);
    let mut left = refusal.drain.saturating_sub(already as u64);
    let until = Instant::now() + DRAIN;
    let mut buf = vec![0u8; CHUNK];
    while left > 0 && Instant::now() < until {
        match conn.read(&mut buf) {
            Ok(0) | Err(_) => break,
            Ok(n) => left = left.saturating_sub(n as u64),
        }
    }
    Ok(())
}

fn agent_folder(events: &SyncSender<ServerEvent>, pane: PaneId) -> Checked<(PathBuf, String)> {
    let gone = || Refusal::new(503, "the daemon is not answering");
    let (send, reply) = mpsc::channel();
    events
        .send(ServerEvent::AgentFolder(pane, send))
        .map_err(|_| gone())?;
    let folder = reply
        .recv_timeout(Duration::from_secs(10))
        .map_err(|_| gone())?
        .ok_or_else(|| Refusal::new(404, format!("pane {pane} is not an agent pane")))?;
    let dir = folder
        .dir
        .ok_or_else(|| Refusal::new(404, "this agent has no folder"))?;
    Ok((dir, folder.agent))
}

/// Carry out an authorized request. `rest` is what of the body arrived with
/// the head; `alive` says whether the device is still paired.
pub fn run(
    slot: Slot,
    conn: Stream,
    request: Request,
    rest: &[u8],
    events: &SyncSender<ServerEvent>,
    alive: &dyn Fn() -> bool,
) -> io::Result<()> {
    let files = Arc::clone(&slot.files);
    let Request {
        pane,
        op,
        device,
        expect_continue,
    } = request;
    let drain = match &op {
        Op::Upload { length, .. } => *length,
        Op::Download { .. } => 0,
    };
    let refuse_after = |conn: Stream, mut refusal: Refusal| {
        refusal.drain = drain;
        refuse(conn, rest.len(), refusal)
    };
    let (dir, agent) = match agent_folder(events, pane) {
        Ok(found) => found,
        Err(refusal) => return refuse_after(conn, refusal),
    };
    match op {
        Op::Download { path, head } => {
            let opened = files.guard.open_download(&dir, &path, files.download_limit);
            let (file, length) = match opened {
                Ok(opened) => opened,
                Err(refusal) => return refuse_after(conn, refusal),
            };
            let tag = file
                .metadata()
                .map(|meta| version_tag(&meta, length))
                .unwrap_or_else(|_| "\"0\"".into());
            let mut link = Link::new(conn, &files, alive)?;
            link.send(&download_head(&path, length, &tag))?;
            if !head {
                // Exactly the announced length, even if the file changes.
                let mut file = file.take(length);
                let mut buf = vec![0u8; CHUNK];
                loop {
                    let n = file.read(&mut buf)?;
                    if n == 0 {
                        break;
                    }
                    link.send(&buf[..n])?;
                }
            }
            link.conn.shutdown(Shutdown::Write)
        }
        Op::Upload {
            name,
            dest,
            exists,
            length,
        } => {
            let upload = files.guard.upload(&dir, &agent, &name, dest, exists);
            let mut upload = match upload {
                Ok(upload) => upload,
                Err(refusal) => return refuse_after(conn, refusal),
            };
            let mut link = Link::new(conn, &files, alive)?;
            if expect_continue {
                link.send(b"HTTP/1.1 100 Continue\r\n\r\n")?;
            }
            let received = receive(&mut link, &mut upload.file, rest, length);
            // A revoke during the last chunk must not leave the file behind.
            let finished = match received {
                Ok(()) if alive() => upload.finish(),
                Ok(()) => {
                    drop(upload);
                    Err(Refusal::new(401, "the device was revoked"))
                }
                Err(error) => {
                    // The partial file goes before the client hears of it.
                    drop(upload);
                    Err(Refusal::new(400, format!("upload failed: {error}")))
                }
            };
            let (status, body) = match finished {
                Ok(path) => {
                    let path = path.display().to_string();
                    eprintln!(
                        "perch: {} uploaded {length} bytes to {}",
                        device.as_deref().unwrap_or("local user"),
                        visible(&path)
                    );
                    let name = path.rsplit('/').next().unwrap_or_default().to_owned();
                    (
                        200,
                        json!({"ok": true, "path": path, "name": name, "bytes": length}),
                    )
                }
                Err(refusal) => {
                    let mut body = json!({"ok": false, "error": refusal.message});
                    if refusal.status == 409 {
                        body["exists"] = true.into();
                    }
                    (refusal.status, body)
                }
            };
            link.conn.set_write_timeout(Some(DRAIN_IDLE))?;
            link.conn.write_all(&json_response(status, &body))?;
            link.conn.flush()?;
            link.conn.shutdown(Shutdown::Write)
        }
    }
}

/// Stream `length` bytes of body into `file`, starting with what is already
/// here. Anything past the length is ignored.
fn receive(link: &mut Link, file: &mut File, rest: &[u8], length: u64) -> io::Result<()> {
    let first = rest
        .len()
        .min(usize::try_from(length).unwrap_or(usize::MAX));
    file.write_all(&rest[..first])?;
    let mut left = length - first as u64;
    let mut buf = vec![0u8; CHUNK];
    while left > 0 {
        let want = buf.len().min(usize::try_from(left).unwrap_or(usize::MAX));
        let n = link.receive(&mut buf[..want])?;
        file.write_all(&buf[..n])?;
        left -= n as u64;
    }
    Ok(())
}

#[cfg(test)]
mod tests;
