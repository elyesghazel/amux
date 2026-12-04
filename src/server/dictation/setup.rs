//! Installing the speech engine and a Whisper model from a client (#72).
//!
//! Like provider installs (#79): one pinned whisper.cpp build and one pinned
//! revision of each model, each with its size and SHA-256. A client is shown
//! the plan first and confirms it by sending back the plan's hash. Downloads
//! go to temporary names; only a file whose size and hash match is renamed
//! into place, and the engine's archive is unpacked and tried only after its
//! hash matched. No shell, and nothing a client sends names a URL, a path or
//! a command: it picks a model size from the fixed list.
//!
//! One install runs at a time, on its own thread. Clients ask for its
//! progress; it can be cancelled, and it ends with the daemon.

use std::fs::{self, File};
use std::io::{self, Read};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use anyhow::{Context, Result, bail, ensure};
use serde::Serialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::config::DictationConfig;
use crate::proto::{Request, ServerMsg};

use super::super::ClientId;
use super::super::state::{IN_PANE, Server};
use super::super::tailscale::{clean, run_bounded};
use super::{DEFAULT_ENGINE, Engine, MODELS, executable, on_path};

/// The pinned whisper.cpp release: its build number and what it is called.
const ENGINE_BUILD: &str = "b5907";
const ENGINE_VERSION: &str = "1.9.6";
/// (arch, bytes, sha256) of the release's Linux archive.
const ENGINES: &[(&str, &str, u64, &str)] = &[
    (
        "x86_64",
        "x64",
        10_413_708,
        "a6199027fe5b4239c84171d2bca4c0ff44ec86a515494d5a39b237b212d429bd",
    ),
    (
        "aarch64",
        "arm64",
        4_623_550,
        "da2e86ac058e1db0281167355428665b82c0d92e4506d186a3894bec55ceefef",
    ),
];
/// The revision of the model repository the hashes below belong to.
const MODEL_REVISION: &str = "5359861c739e955e79d9a303bcbc70fb988958b1";
/// (size, bytes, sha256), in the order of [`MODELS`].
const MODEL_PINS: [(&str, u64, &str); 5] = [
    (
        "tiny",
        77_691_713,
        "be07e048e1e599ad46341c8d2a135645097a538221678b7acdd1b1919c6e1b21",
    ),
    (
        "base",
        147_951_465,
        "60ed5bc3dd14eea856493d334349b405782ddcaf0028d4b5df4088345fba2efe",
    ),
    (
        "small",
        487_601_967,
        "1be3a9b2063867b937e64e2ec7483364a79917e157fa98c5d94b5c1fffea987b",
    ),
    (
        "medium",
        1_533_763_059,
        "6c14d5adee5f86394037b4e4e8b59f1673b6cee10e3cf0b11bbdbee79c156208",
    ),
    (
        "large-v3",
        3_095_033_483,
        "64d182b440b98d5203c4f9bd541544d84c605196c4f7b845dfa11fb23594d1e2",
    ),
];

/// Left free on the disk after a download.
const SPARE: u64 = 200 * 1024 * 1024;
/// The longest any one download may take.
const DOWNLOAD: Duration = Duration::from_secs(if cfg!(test) { 30 } else { 3 * 60 * 60 });
const POLL: Duration = Duration::from_millis(if cfg!(test) { 10 } else { 200 });
/// Temporary files older than this were left by an install that was killed.
const STALE: Duration = Duration::from_secs(24 * 60 * 60);
const TEMP: &str = ".perch-download-";
const UNPACK: &str = ".perch-unpack-";

/// One file that can be downloaded.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub(crate) struct Pin {
    pub url: String,
    pub bytes: u64,
    pub sha256: String,
}

/// What can be installed, and which URL schemes curl may use.
#[derive(Debug, Clone)]
pub(crate) struct Catalog {
    /// None where there is no build for this machine.
    pub engine: Option<Pin>,
    /// By model size.
    pub models: Vec<(&'static str, Pin)>,
    pub protocols: &'static str,
}

impl Default for Catalog {
    fn default() -> Self {
        let engine = ENGINES
            .iter()
            .find(|e| cfg!(target_os = "linux") && e.0 == std::env::consts::ARCH)
            .map(|&(_, name, bytes, sha256)| Pin {
                url: format!(
                    "https://github.com/ggml-org/whisper.cpp/releases/download/{ENGINE_BUILD}/whisper-bin-ubuntu-{name}.tar.gz"
                ),
                bytes,
                sha256: sha256.into(),
            });
        let models = MODEL_PINS
            .iter()
            .map(|&(size, bytes, sha256)| {
                let url = format!(
                    "https://huggingface.co/ggerganov/whisper.cpp/resolve/{MODEL_REVISION}/ggml-{size}.bin"
                );
                let sha256 = sha256.into();
                (size, Pin { url, bytes, sha256 })
            })
            .collect();
        Catalog {
            engine,
            models,
            protocols: "=https",
        }
    }
}

/// Where perch's own engine lies: `providers/whisper.cpp/<build>/` next to
/// config.toml.
fn engine_folder(config_file: &Path) -> PathBuf {
    config_file
        .with_file_name("providers")
        .join("whisper.cpp")
        .join(ENGINE_BUILD)
}

/// The program perch's own engine would be, installed or not.
pub(super) fn own_engine(config_file: &Path) -> Option<PathBuf> {
    config_file.is_absolute().then(|| {
        engine_folder(config_file)
            .join("engine")
            .join(DEFAULT_ENGINE)
    })
}

/// Whether `program` is a finished install: the folder is put in place in
/// one rename, with its record inside, and only this user may write to it.
pub(super) fn installed(program: &Path) -> bool {
    let Some(folder) = program.parent() else {
        return false;
    };
    private(folder).is_ok() && folder.join("install.json").is_file() && executable(program)
}

/// A real folder of this user that nobody else may write to.
fn private(dir: &Path) -> Result<()> {
    let meta = fs::symlink_metadata(dir)?;
    ensure!(
        meta.is_dir() && meta.uid() == crate::ipc::uid() && meta.permissions().mode() & 0o022 == 0,
        "{} is not a private folder of this user",
        dir.display()
    );
    Ok(())
}

fn make_private(dir: &Path) -> Result<()> {
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)
        .with_context(|| format!("creating {}", dir.display()))?;
    private(dir)
}

/// The models folder may be one the user chose, also a link to another disk:
/// it must be theirs, and nobody else may write to it (every step there goes
/// by file name, so a group member could swap or plant names).
fn make_models(dir: &Path) -> Result<()> {
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)
        .with_context(|| format!("creating {}", dir.display()))?;
    let meta = fs::metadata(dir)?;
    ensure!(
        meta.is_dir() && meta.uid() == crate::ipc::uid() && meta.permissions().mode() & 0o022 == 0,
        "{} is not a folder of this user that others cannot write to",
        dir.display()
    );
    Ok(())
}

/// What perch notes next to a model it downloaded; only those it removes.
fn marker(model: &Path) -> PathBuf {
    let mut name = model.as_os_str().to_owned();
    name.push(".perch.json");
    PathBuf::from(name)
}

fn ours(model: &Path) -> bool {
    let Ok(text) = fs::read(marker(model)) else {
        return false;
    };
    let Ok(note) = serde_json::from_slice::<Value>(&text) else {
        return false;
    };
    fs::symlink_metadata(model).is_ok_and(|meta| {
        meta.is_file() && note["bytes"] == meta.len() && note["ino"] == meta.ino()
    })
}

/// One thing an install downloads.
#[derive(Debug, Clone, PartialEq, Serialize)]
struct Item {
    /// `engine` or `model`.
    what: &'static str,
    name: String,
    #[serde(flatten)]
    pin: Pin,
    /// The file or folder it ends up as.
    to: PathBuf,
}

/// What install will do, shown before anything runs.
#[derive(Debug, Clone, PartialEq, Serialize)]
struct Plan {
    model: &'static str,
    items: Vec<Item>,
    bytes: u64,
    notes: Vec<String>,
}

impl Plan {
    /// The hash a client sends back to confirm this exact plan.
    fn confirm(&self) -> Result<String> {
        Ok(hex(&Sha256::digest(serde_json::to_vec(self)?)))
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// The install that runs, or the last one that did.
#[derive(Debug, Default)]
struct Job {
    model: &'static str,
    /// What is being worked on: `engine` or `model`.
    what: &'static str,
    /// `downloading`, `checking`, `done`, `failed` or `cancelled`.
    state: &'static str,
    /// Bytes of the finished items.
    before: u64,
    total: u64,
    /// The file being downloaded.
    part: Option<PathBuf>,
    error: Option<String>,
}

#[derive(Default)]
struct Shared {
    job: Mutex<Option<Job>>,
    cancel: AtomicBool,
    /// Counts finished installs and removals, so clients know to look again.
    changes: AtomicU64,
}

impl Shared {
    fn job(&self) -> MutexGuard<'_, Option<Job>> {
        self.job.lock().unwrap_or_else(|poison| poison.into_inner())
    }

    fn update(&self, change: impl FnOnce(&mut Job)) {
        if let Some(job) = self.job().as_mut() {
            change(job);
        }
    }

    fn running(&self) -> bool {
        self.job()
            .as_ref()
            .is_some_and(|job| matches!(job.state, "downloading" | "checking"))
    }

    fn cancelled(&self) -> Result<()> {
        ensure!(!self.cancel.load(Ordering::SeqCst), "cancelled");
        Ok(())
    }
}

/// What the daemon needs to install dictation.
pub(crate) struct Setup {
    cfg: DictationConfig,
    config_file: PathBuf,
    pub(crate) catalog: Catalog,
    /// Where `whisper-cli` is looked for.
    pub(crate) path: Option<std::ffi::OsString>,
    shared: Arc<Shared>,
}

impl Setup {
    pub(crate) fn new(cfg: &DictationConfig, config_file: &Path) -> Self {
        Setup {
            cfg: cfg.clone(),
            config_file: config_file.to_owned(),
            catalog: Catalog::default(),
            path: std::env::var_os("PATH"),
            shared: Arc::default(),
        }
    }

    fn engine(&self) -> Engine {
        Engine {
            cfg: self.cfg.clone(),
            scratch: PathBuf::new(),
            own: own_engine(&self.config_file),
        }
    }

    /// Which engine the server would run: `config` (config.toml names it),
    /// `path`, `perch` or `none`.
    fn source(&self, engine: &Engine) -> (&'static str, Option<PathBuf>) {
        if !self.cfg.command.is_empty() {
            return ("config", engine.program().ok());
        }
        if let Some(found) = on_path(self.path.clone(), DEFAULT_ENGINE) {
            return ("path", Some(found));
        }
        match engine.own_program() {
            Some(own) => ("perch", Some(own)),
            None => ("none", None),
        }
    }

    fn status(&self) -> Value {
        let engine = self.engine();
        let (source, program) = self.source(&engine);
        let dir = engine.models_dir();
        let needed = engine.needs_model_file();
        let models: Vec<Value> = MODELS
            .iter()
            .map(|size| {
                let file = engine.model_file(size);
                let bytes = self.model_pin(size).map(|pin| pin.bytes);
                json!({
                    "id": size,
                    "bytes": bytes,
                    "installed": file.is_some(),
                    "removable": file.as_deref().is_some_and(ours),
                })
            })
            .collect();
        let job = self.shared.job().as_ref().map(|job| {
            let part = job
                .part
                .as_ref()
                .and_then(|part| fs::metadata(part).ok())
                .map_or(0, |meta| meta.len());
            json!({
                "model": job.model,
                "what": job.what,
                "state": job.state,
                "received": (job.before + part).min(job.total),
                "total": job.total,
                "error": job.error,
            })
        });
        json!({
            "ok": true,
            "enabled": self.cfg.enabled,
            "engine": {
                "source": source,
                "path": program,
                "version": (source == "perch").then_some(ENGINE_VERSION),
                "installable": source == "none" && self.catalog.engine.is_some(),
            },
            "needs_model": needed,
            "models_dir": dir,
            "models": models,
            "job": job,
            "changes": self.shared.changes.load(Ordering::SeqCst),
        })
    }

    fn model_pin(&self, size: &str) -> Option<&Pin> {
        self.catalog
            .models
            .iter()
            .find(|(name, _)| *name == size)
            .map(|(_, pin)| pin)
    }

    /// The plan to get dictation working with `model`.
    fn plan(&self, model: &str) -> Result<Plan> {
        ensure!(self.cfg.enabled, "dictation is turned off in config.toml");
        let Some(model) = MODELS.iter().find(|m| **m == model).copied() else {
            bail!("unknown model");
        };
        let engine = self.engine();
        let mut items = Vec::new();
        let mut notes = Vec::new();
        match self.source(&engine).0 {
            "none" => {
                ensure!(
                    own_engine(&self.config_file).is_some(),
                    "perch's config folder is not an absolute path, so an engine installed there \
                     would never be used: install whisper.cpp on the server yourself"
                );
                let Some(pin) = &self.catalog.engine else {
                    bail!(
                        "there is no pinned whisper.cpp build for this machine: install \
                         whisper.cpp on the server yourself"
                    );
                };
                items.push(Item {
                    what: "engine",
                    name: format!("whisper.cpp {ENGINE_VERSION} ({ENGINE_BUILD})"),
                    pin: pin.clone(),
                    to: engine_folder(&self.config_file).join("engine"),
                });
                notes.push(
                    "The engine is whisper.cpp's own Linux build. It needs glibc 2.34 or newer \
                     and libgomp, and is tried once before it is kept."
                        .into(),
                );
            }
            "config" => notes.push("The engine stays the one config.toml names.".into()),
            _ => {}
        }
        if engine.needs_model_file() && engine.model_file(model).is_none() {
            let pin = self.model_pin(model).context("no pinned file for it")?;
            let dir = engine
                .models_dir()
                .context("the server has no folder for models")?;
            items.push(Item {
                what: "model",
                name: format!("Whisper {model} model"),
                pin: pin.clone(),
                to: dir.join(format!("ggml-{model}.bin")),
            });
        }
        ensure!(!items.is_empty(), "the {model} model is already there");
        let bytes = items.iter().map(|item| item.pin.bytes).sum();
        Ok(Plan {
            model,
            items,
            bytes,
            notes,
        })
    }

    /// Start `plan` on a thread of its own.
    fn start(&self, plan: Plan) -> Result<()> {
        {
            let mut job = self.shared.job();
            ensure!(
                !job.as_ref()
                    .is_some_and(|job| matches!(job.state, "downloading" | "checking")),
                "an install is already running"
            );
            *job = Some(Job {
                model: plan.model,
                what: plan.items[0].what,
                state: "downloading",
                total: plan.bytes,
                ..Job::default()
            });
            self.shared.cancel.store(false, Ordering::SeqCst);
        }
        let shared = Arc::clone(&self.shared);
        let protocols = self.catalog.protocols;
        let spawned = thread::Builder::new()
            .name("dictation-install".into())
            .spawn(move || {
                let result = run(&shared, &plan, protocols);
                shared.changes.fetch_add(1, Ordering::SeqCst);
                shared.update(|job| {
                    job.part = None;
                    match result {
                        Ok(()) => {
                            job.state = "done";
                            job.before = job.total;
                        }
                        Err(_) if shared.cancel.load(Ordering::SeqCst) => job.state = "cancelled",
                        Err(error) => {
                            let error = format!("{error:#}");
                            eprintln!("perch: dictation install: {error}");
                            job.state = "failed";
                            job.error = Some(error);
                        }
                    }
                });
            });
        if let Err(error) = spawned {
            *self.shared.job() = None;
            return Err(error).context("starting the install");
        }
        Ok(())
    }

    fn cancel(&self) -> Result<()> {
        ensure!(self.shared.running(), "no install is running");
        self.shared.cancel.store(true, Ordering::SeqCst);
        Ok(())
    }

    fn remove(&self, model: &str) -> Result<()> {
        ensure!(MODELS.contains(&model), "unknown model");
        ensure!(!self.shared.running(), "an install is running");
        let file = self
            .engine()
            .model_file(model)
            .with_context(|| format!("the {model} model is not on the server"))?;
        ensure!(
            ours(&file),
            "perch did not download {}: remove it on the server",
            file.display()
        );
        fs::remove_file(&file).with_context(|| format!("removing {}", file.display()))?;
        let _ = fs::remove_file(marker(&file));
        self.shared.changes.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
}

/// Carry out `plan`: each item is downloaded, checked and only then put in
/// place. A failure leaves nothing behind under a real name.
fn run(shared: &Shared, plan: &Plan, protocols: &str) -> Result<()> {
    for item in &plan.items {
        shared.cancelled()?;
        shared.update(|job| {
            job.what = item.what;
            job.state = "downloading";
        });
        match item.what {
            "engine" => engine(shared, item, protocols)?,
            _ => model(shared, item, protocols)?,
        }
        shared.update(|job| {
            job.part = None;
            job.before += item.pin.bytes;
        });
    }
    Ok(())
}

fn model(shared: &Shared, item: &Item, protocols: &str) -> Result<()> {
    let dir = item.to.parent().context("no models folder")?;
    make_models(dir)?;
    sweep(dir);
    let part = download(shared, &item.pin, dir, protocols)?;
    // Only a file that is not there yet: never over one the user put there.
    ensure!(
        fs::symlink_metadata(&item.to).is_err(),
        "{} appeared during the download and is left alone",
        item.to.display()
    );
    part.persist_noclobber(&item.to)
        .with_context(|| format!("keeping {}", item.to.display()))?;
    // The note only after the model is in place, never over an existing name
    // (create_new does not follow a planted link), and tied to this file.
    let ino = fs::symlink_metadata(&item.to)?.ino();
    let note = json!({"bytes": item.pin.bytes, "sha256": item.pin.sha256, "url": item.pin.url, "ino": ino});
    let written = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(marker(&item.to))
        .and_then(|mut file| io::Write::write_all(&mut file, &serde_json::to_vec_pretty(&note)?));
    if let Err(err) = written {
        let _ = fs::remove_file(&item.to);
        return Err(err).with_context(|| format!("noting {}", item.to.display()));
    }
    Ok(())
}

fn engine(shared: &Shared, item: &Item, protocols: &str) -> Result<()> {
    let folder = item.to.parent().context("no engine folder")?;
    let package = folder.parent().context("no package folder")?;
    let providers = package.parent().context("no providers folder")?;
    for dir in [providers, package, folder] {
        make_private(dir)?;
    }
    sweep(folder);
    let archive = download(shared, &item.pin, folder, protocols)?;
    let unpacked = tempfile::Builder::new().prefix(UNPACK).tempdir_in(folder)?;
    let all = unpacked.path().join("all");
    let kept = unpacked.path().join("engine");
    make_private(&all)?;
    make_private(&kept)?;
    let mut tar = Command::new("tar");
    tar.args([
        "--extract",
        "--gzip",
        "--no-same-owner",
        "--no-same-permissions",
        "--strip-components=1",
        "--file",
    ])
    .arg(archive.path())
    .arg("--directory")
    .arg(&all)
    .env_remove("TAR_OPTIONS");
    let out = run_bounded(tar, "tar", Duration::from_secs(5 * 60))?;
    drop(archive);
    ensure!(
        out.status.success(),
        "unpacking failed: {}",
        clean(out.stderr.lines().last().unwrap_or("tar failed"))
    );
    // The program, its libraries and the licence; not the release's tests
    // and other tools.
    for entry in fs::read_dir(&all)? {
        let entry = entry?;
        let name = entry.file_name();
        let text = name.to_string_lossy();
        let library = text.starts_with("lib") && text.contains(".so");
        if !(library || text == DEFAULT_ENGINE || text == "LICENSE") {
            continue;
        }
        let meta = fs::symlink_metadata(entry.path())?;
        if meta.is_symlink() {
            // A library's short name, pointing at a file beside it.
            let target = fs::read_link(entry.path())?;
            ensure!(
                library && target.components().count() == 1 && target.file_name().is_some(),
                "{text} in the archive links outside it"
            );
        } else {
            ensure!(meta.is_file(), "{text} in the archive is not a file");
            let mode = if text == DEFAULT_ENGINE { 0o700 } else { 0o600 };
            fs::set_permissions(entry.path(), fs::Permissions::from_mode(mode))?;
        }
        fs::rename(entry.path(), kept.join(&name))?;
    }
    let program = kept.join(DEFAULT_ENGINE);
    ensure!(
        executable(&program),
        "{DEFAULT_ENGINE} is not in the archive"
    );
    shared.cancelled()?;
    shared.update(|job| job.state = "checking");
    // A machine that cannot run it should hear so now, not at the first
    // recording.
    let mut trial = Command::new(&program);
    trial.arg("--help").current_dir(&kept);
    let out = run_bounded(trial, "whisper-cli --help", Duration::from_secs(30))?;
    ensure!(
        out.status.success(),
        "the engine does not run on this server: {}",
        clean(out.stderr.lines().next().unwrap_or("it failed"))
    );
    let note = json!({"version": ENGINE_VERSION, "sha256": item.pin.sha256, "url": item.pin.url});
    fs::write(kept.join("install.json"), serde_json::to_vec_pretty(&note)?)?;
    if fs::symlink_metadata(&item.to).is_ok() {
        // What is left of an install that did not finish.
        ensure!(
            !installed(&item.to.join(DEFAULT_ENGINE)),
            "the engine is already installed"
        );
        fs::remove_dir_all(&item.to)?;
    }
    fs::rename(&kept, &item.to)?;
    Ok(())
}

/// Remove temporary files that an install which was killed left in `dir`.
fn sweep(dir: &Path) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        let old = entry
            .metadata()
            .and_then(|meta| meta.modified())
            .ok()
            .and_then(|at| SystemTime::now().duration_since(at).ok())
            .is_some_and(|age| age > STALE);
        if old && name.starts_with(TEMP) {
            let _ = fs::remove_file(entry.path());
        } else if old && name.starts_with(UNPACK) {
            let _ = fs::remove_dir_all(entry.path());
        }
    }
}

/// Bytes free for this user on the disk of `dir`, if the system says.
fn free(dir: &Path) -> Option<u64> {
    let stat = rustix::fs::statvfs(dir).ok()?;
    Some(stat.f_bavail.saturating_mul(stat.f_frsize))
}

/// Fetch `pin` into a temporary file in `dir` and check its size and hash.
fn download(
    shared: &Shared,
    pin: &Pin,
    dir: &Path,
    protocols: &str,
) -> Result<tempfile::NamedTempFile> {
    if let Some(free) = free(dir) {
        ensure!(
            free >= pin.bytes.saturating_add(SPARE),
            "not enough free space in {}: {} MB are needed",
            dir.display(),
            (pin.bytes + SPARE) / 1_000_000
        );
    }
    let mut part = tempfile::Builder::new().prefix(TEMP).tempfile_in(dir)?;
    shared.update(|job| job.part = Some(part.path().to_owned()));
    let mut curl = Command::new("curl");
    curl.args([
        "-q",
        "--fail",
        "--silent",
        "--show-error",
        "--location",
        "--proto",
        protocols,
        "--proto-redir",
        protocols,
        "--speed-limit",
        "1000",
        "--speed-time",
        "60",
        "--max-filesize",
    ])
    .arg(pin.bytes.to_string())
    .arg("--output")
    .arg(part.path())
    .arg("--")
    .arg(&pin.url)
    .stdin(Stdio::null())
    .stdout(Stdio::null())
    .stderr(Stdio::piped());
    // SAFETY: prctl and setsid are async-signal-safe.
    unsafe {
        curl.pre_exec(|| {
            // A daemon that goes away takes its download with it: this
            // thread, which the signal follows, waits here until curl ends.
            #[cfg(target_os = "linux")]
            if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL) == -1 {
                return Err(io::Error::last_os_error());
            }
            if libc::setsid() == -1 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let mut child =
        super::super::reaper::own(|| curl.spawn(), |c| Some(c.id())).context("running curl")?;
    let errors = child.stderr.take().map(|pipe| {
        thread::spawn(move || {
            let mut text = Vec::new();
            let _ = pipe.take(8 * 1024).read_to_end(&mut text);
            String::from_utf8_lossy(&text).into_owned()
        })
    });
    let deadline = Instant::now() + DOWNLOAD;
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        let long = fs::metadata(part.path()).is_ok_and(|meta| meta.len() > pin.bytes);
        let why = if shared.cancel.load(Ordering::SeqCst) {
            Some("cancelled")
        } else if long {
            Some("the download is longer than the pinned file")
        } else if Instant::now() >= deadline {
            Some("the download took too long")
        } else {
            None
        };
        if let Some(why) = why {
            let _ = child.kill();
            let _ = child.wait();
            bail!(why);
        }
        thread::sleep(POLL);
    };
    let errors = errors.and_then(|e| e.join().ok()).unwrap_or_default();
    ensure!(
        status.success(),
        "the download failed: {}",
        clean(errors.lines().last().unwrap_or("curl failed"))
    );
    shared.update(|job| job.state = "checking");
    let mut file = File::open(part.path())?;
    let length = file.metadata()?.len();
    ensure!(
        length == pin.bytes,
        "the download has {length} bytes, not the pinned {}: nothing was installed",
        pin.bytes
    );
    let mut hasher = Sha256::new();
    let mut chunk = vec![0u8; 1024 * 1024];
    loop {
        shared.cancelled()?;
        let n = file.read(&mut chunk)?;
        if n == 0 {
            break;
        }
        hasher.update(&chunk[..n]);
    }
    let got = hex(&hasher.finalize());
    ensure!(
        got == pin.sha256,
        "the download's SHA-256 is {got}, not the pinned {}: nothing was installed",
        pin.sha256
    );
    part.as_file_mut().sync_all()?;
    Ok(part)
}

impl Engine {
    /// Whether a client could get something here it needs.
    pub(super) fn installable(&self) -> bool {
        if !self.cfg.enabled {
            return false;
        }
        let engine = self.cfg.command.is_empty()
            && self.program().is_err()
            && Catalog::default().engine.is_some();
        // Without any engine to be had, a model alone changes nothing.
        let runs = self.program().is_ok() || engine;
        let model = self.needs_model_file() && !MODELS.iter().any(|size| self.installed(size));
        runs && (engine || model)
    }
}

impl Server {
    /// Answer the dictation setup requests (#72) of an attached client.
    pub(in crate::server) fn dictation_request(&mut self, client: ClientId, id: u64, req: Request) {
        let value = if self.client_in_pane(client) {
            Err(anyhow::anyhow!(IN_PANE))
        } else {
            self.dictation_answer(req)
        };
        let value =
            value.unwrap_or_else(|error| json!({"ok": false, "error": format!("{error:#}")}));
        self.send_to(
            client,
            ServerMsg::Reply {
                id,
                result: Ok(value),
            },
        );
    }

    fn dictation_answer(&mut self, req: Request) -> Result<Value> {
        match req {
            Request::DictationSetup => Ok(self.whisper.status()),
            Request::DictationInstall { model, confirm } => {
                let plan = self.whisper.plan(&model)?;
                let hash = plan.confirm()?;
                let Some(confirm) = confirm else {
                    return Ok(json!({"ok": true, "plan": plan, "confirm": hash}));
                };
                ensure!(
                    confirm == hash,
                    "the plan changed since it was shown: review it again"
                );
                self.whisper.start(plan)?;
                Ok(self.whisper.status())
            }
            Request::DictationCancel => {
                self.whisper.cancel()?;
                Ok(self.whisper.status())
            }
            Request::DictationRemove { model } => {
                self.whisper.remove(&model)?;
                Ok(self.whisper.status())
            }
            _ => bail!("not a dictation request"),
        }
    }
}

#[cfg(test)]
mod tests;
