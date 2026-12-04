//! Remote access from Settings and `perch remote` (#64): start and stop the
//! loopback listener, run `tailscale serve` in front of it, write
//! `config.toml`, and undo exactly what perch set up when it is turned off.
//!
//! Only a local, full-scope client outside every pane may change it or pair
//! a device (see `Caller`). The listener never binds a non-loopback address.

use std::io;
use std::net::{SocketAddr, TcpListener};
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicU64;
use std::sync::mpsc::SyncSender;
use std::sync::{Arc, Mutex, MutexGuard};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::config::{Config, RemoteMethod};

use super::ServerEvent;
use super::files::Files;
use super::listen::{self, Listener, Shared};
use super::remote::{self, Remote};
use super::tailscale::{Port, Tailscale};

/// Where `[server] listen` goes when remote access is turned on without one.
/// Tests take a free port instead.
const DEFAULT_LISTEN: &str = if cfg!(test) {
    "127.0.0.1:0"
} else {
    "127.0.0.1:7878"
};

pub const IN_PANE: &str = "refused inside a perch pane: an agent must not turn on remote access, \
                           pair or revoke devices. Do it from Settings in the app or a shell \
                           outside perch (a program started from a pane, such as a tmux \
                           server, counts as inside)";
pub const NOT_LOCAL: &str = "only a client on this machine can turn remote access on or off, \
                             change how devices reach it, pair or revoke devices";
pub const AUTO_STARTED: &str = "this daemon was started automatically and never opens a TCP \
                                listener: run `perch serve` (or the systemd unit) to let other \
                                devices connect";

/// Who asks. `control` is `Err(reason)` unless the client runs on this
/// machine, outside every pane, with full scope.
pub struct Caller {
    pub control: Result<(), &'static str>,
    /// The paired device of a TCP client.
    pub device: Option<String>,
}

/// What perch itself set up, so turning off undoes that and nothing else.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
struct Setup {
    /// The `[server] listen` value perch wrote.
    listen: Option<String>,
    /// The `[server] public_url` value perch wrote.
    public_url: Option<String>,
    /// The `tailscale serve` port perch turned on, and its target.
    serve: Option<Serve>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Serve {
    port: u16,
    target: String,
}

struct Inner {
    listener: Option<Listener>,
    method: Option<RemoteMethod>,
    setup: Setup,
    /// What turning off left reachable because perch did not set it up.
    kept: Vec<String>,
    /// The config the daemon started with, for a config.toml that is missing.
    base: Config,
}

pub struct RemoteAccess {
    remote: Arc<Remote>,
    config: PathBuf,
    state: PathBuf,
    events: SyncSender<ServerEvent>,
    ids: Arc<AtomicU64>,
    files: Arc<Files>,
    inner: Mutex<Inner>,
}

impl RemoteAccess {
    pub fn new(
        cfg: &Config,
        remote: Arc<Remote>,
        config: PathBuf,
        state: PathBuf,
        shared: &Shared,
    ) -> Self {
        let setup = std::fs::read_to_string(&state)
            .ok()
            .and_then(|text| serde_json::from_str(&text).ok())
            .unwrap_or_default();
        Self {
            remote,
            config,
            state,
            events: shared.events.clone(),
            ids: Arc::clone(&shared.ids),
            files: Arc::clone(&shared.files),
            inner: Mutex::new(Inner {
                listener: None,
                method: cfg.server.remote,
                setup,
                kept: Vec::new(),
                base: cfg.clone(),
            }),
        }
    }

    fn inner(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Serve paired devices on `listener` (bound to a loopback address).
    pub fn start(self: &Arc<Self>, listener: TcpListener, public_url: Option<&str>) -> Result<()> {
        let addr = listener.local_addr()?;
        let mut inner = self.inner();
        self.start_locked(&mut inner, listener, public_url)?;
        let paused = inner
            .setup
            .serve
            .as_ref()
            .is_some_and(|serve| serve.target == format!("http://{addr}"));
        if inner.method == Some(RemoteMethod::Tailscale) && paused {
            // The daemon turned its `tailscale serve` off when it last exited;
            // turn it back on without holding up the start.
            let access = Arc::clone(self);
            std::thread::spawn(move || access.resume_serve());
        }
        Ok(())
    }

    /// Turn the recorded `tailscale serve` back on after a restart, unless the
    /// port now serves something else.
    fn resume_serve(&self) {
        let mut inner = self.inner();
        let Some(serve) = inner.setup.serve.clone() else {
            return;
        };
        let result =
            Tailscale::find(inner.base.server.tailscale.as_deref()).and_then(|tailscale| {
                match tailscale.port(serve.port)? {
                    Port::Free => tailscale.serve(serve.port, &serve.target),
                    Port::Proxies(target) if target == serve.target => Ok(()),
                    _ => {
                        inner.setup.serve = None;
                        bail!("HTTPS port {} now serves something else", serve.port)
                    }
                }
            });
        if let Err(error) = result {
            eprintln!("perch: tailscale serve not turned back on: {error:#}");
        }
        if let Err(error) = self.save_state(&inner.setup) {
            eprintln!("perch: {error:#}");
        }
    }

    fn start_locked(
        self: &Arc<Self>,
        inner: &mut Inner,
        listener: TcpListener,
        public_url: Option<&str>,
    ) -> Result<()> {
        let addr = listener.local_addr()?;
        anyhow::ensure!(addr.ip().is_loopback(), "refusing to listen on {addr}");
        self.remote.set_listener(Some((addr, public_url)))?;
        let shared = Shared {
            events: self.events.clone(),
            ids: Arc::clone(&self.ids),
            access: Some(Arc::clone(self)),
            files: Arc::clone(&self.files),
            ports: Arc::default(),
            connector: None,
        };
        match listen::listen_tcp(listener, shared, Arc::clone(&self.remote)) {
            Ok(tcp) => {
                eprintln!("perch: listening on {addr} for paired devices");
                inner.listener = Some(tcp);
                Ok(())
            }
            Err(error) => {
                let _ = self.remote.set_listener(None);
                Err(error)
            }
        }
    }

    /// Stop the listener when the daemon exits, and turn off the `tailscale
    /// serve` perch set up, so nothing else that binds the freed port gets the
    /// tailnet's requests and device tokens. The record stays, and the next
    /// start turns it back on.
    pub fn shutdown(&self) {
        let mut inner = self.inner();
        if let Some(mut tcp) = inner.listener.take() {
            tcp.stop();
        }
        let Some(serve) = inner.setup.serve.clone() else {
            return;
        };
        let result =
            Tailscale::find(inner.base.server.tailscale.as_deref()).and_then(|tailscale| {
                match tailscale.port(serve.port)? {
                    Port::Proxies(target) if target == serve.target => {
                        tailscale.serve_off(serve.port)
                    }
                    _ => Ok(()),
                }
            });
        if let Err(error) = result {
            eprintln!(
                "perch: tailscale serve on HTTPS port {} may still point at {}: {error:#}",
                serve.port, serve.target
            );
        }
    }

    /// The current state for Settings and `perch remote status`.
    pub fn status(&self, caller: &Caller) -> Value {
        let inner = self.inner();
        self.status_locked(&inner, caller)
    }

    fn status_locked(&self, inner: &Inner, caller: &Caller) -> Value {
        let listening = inner.listener.is_some();
        let enabled = listening && inner.method.is_some();
        let tailscale = match Tailscale::find(inner.base.server.tailscale.as_deref()) {
            Ok(_) => json!({"found": true}),
            Err(error) => json!({"found": false, "error": format!("{error:#}")}),
        };
        // Off, yet still reachable: say so rather than show a plain "off".
        let mut still = Vec::new();
        if !enabled {
            if let (true, Some(addr)) = (listening, self.remote.addr()) {
                still.push(format!(
                    "perch still listens on {addr}: [server] listen is set in config.toml \
                     (remove it there and restart perch to stop)"
                ));
            }
            still.extend(inner.kept.iter().cloned());
        }
        json!({
            "ok": true,
            "enabled": enabled,
            "still_reachable": still,
            "method": inner.method,
            "listening": listening,
            "listen": self.remote.addr().map(|addr| addr.to_string()),
            "url": self.remote.url(),
            "tailscale": tailscale,
            "can_control": caller.control.is_ok(),
            "control_error": caller.control.err(),
            "this_device": caller.device,
            "devices": self.remote.list()["devices"],
        })
    }

    /// Turn remote access on (with `method`, default the configured one or
    /// Tailscale) or off.
    pub fn set(
        self: &Arc<Self>,
        caller: &Caller,
        enabled: bool,
        method: Option<RemoteMethod>,
        public_url: Option<&str>,
    ) -> Result<Value> {
        if let Err(reason) = caller.control {
            bail!(reason);
        }
        let domain = match public_url {
            Some(url) if enabled && method == Some(RemoteMethod::Loopback) => {
                Some(remote::own_domain(url)?)
            }
            Some(_) => bail!("a domain of your own goes with turning on method \"loopback\""),
            None => None,
        };
        let mut inner = self.inner();
        let _config = crate::config::config_write_lock();
        let mut cfg = self.read_config(&inner)?;
        let result = if enabled {
            let method = method.or(inner.method).unwrap_or(RemoteMethod::Tailscale);
            self.enable(&mut inner, &mut cfg, method, domain)
        } else {
            self.disable(&mut inner, &mut cfg)
        };
        // Whatever happened is written down, a failure halfway included.
        self.save_state(&inner.setup)?;
        result?;
        cfg.save_to(&self.config)
            .with_context(|| format!("writing {}", self.config.display()))?;
        inner.base = cfg;
        Ok(self.status_locked(&inner, caller))
    }

    fn enable(
        self: &Arc<Self>,
        inner: &mut Inner,
        cfg: &mut Config,
        method: RemoteMethod,
        domain: Option<String>,
    ) -> Result<()> {
        if method == RemoteMethod::Loopback {
            self.serve_off(inner, cfg)?;
        }
        let mut fresh = None;
        let addr = match self.remote.addr().filter(|_| inner.listener.is_some()) {
            Some(addr) => addr,
            None => {
                let listener = bind(cfg.server.listen.as_deref())?;
                let addr = listener.local_addr()?;
                fresh = Some(listener);
                addr
            }
        };
        let mut public_url = cfg.server.public_url.clone();
        // A URL perch wrote for the other method doesn't carry over; one set
        // by hand stays.
        let stale = public_url.is_some()
            && public_url == inner.setup.public_url
            && inner.method != Some(method);
        if stale {
            public_url = None;
        }
        let mut wrote_url = None;
        if let Some(domain) = domain {
            public_url = Some(domain.clone());
            wrote_url = Some(domain);
        }
        if method == RemoteMethod::Tailscale {
            let tailscale = Tailscale::find(cfg.server.tailscale.as_deref())?;
            let (_, name) = tailscale.status()?;
            let port = cfg.server.tailscale_https_port;
            let target = format!("http://{addr}");
            // A serve perch recorded for another port or listener goes first.
            if inner
                .setup
                .serve
                .as_ref()
                .is_some_and(|serve| serve.port != port || serve.target != target)
            {
                self.serve_off(inner, cfg)?;
            }
            match tailscale.port(port)? {
                Port::Free => {
                    // Written down first: `serve` may apply and still fail or
                    // time out, and turning off must find it then too.
                    inner.setup.serve = Some(Serve {
                        port,
                        target: target.clone(),
                    });
                    self.save_state(&inner.setup)?;
                    if let Err(error) = tailscale.serve(port, &target) {
                        if matches!(tailscale.port(port), Ok(now) if now != Port::Proxies(target)) {
                            inner.setup.serve = None;
                        }
                        return Err(error);
                    }
                }
                Port::Proxies(current) if current == target => {}
                _ => bail!(
                    "tailscale serve already uses HTTPS port {port} for something else: \
                     set [server] tailscale_https_port in config.toml to a free port"
                ),
            }
            if public_url.is_none() {
                let url = match port {
                    443 => format!("https://{name}"),
                    port => format!("https://{name}:{port}"),
                };
                wrote_url = Some(url.clone());
                public_url = Some(url);
            }
        }
        let mut wrote_listen = None;
        if let Some(listener) = fresh {
            if let Err(error) = self.start_locked(inner, listener, public_url.as_deref()) {
                let _ = self.serve_off(inner, cfg);
                return Err(error);
            }
            if cfg.server.listen.is_none() {
                let listen = addr.to_string();
                wrote_listen = Some(listen.clone());
                cfg.server.listen = Some(listen);
            }
        } else {
            self.remote
                .set_listener(Some((addr, public_url.as_deref())))?;
        }
        // Recorded only now, so a failed enable leaves no record of values it
        // never wrote to config.toml.
        if wrote_listen.is_some() {
            inner.setup.listen = wrote_listen;
        }
        if wrote_url.is_some() || stale {
            inner.setup.public_url = wrote_url;
        }
        cfg.server.public_url = public_url;
        cfg.server.remote = Some(method);
        inner.method = Some(method);
        inner.kept.clear();
        Ok(())
    }

    fn disable(&self, inner: &mut Inner, cfg: &mut Config) -> Result<()> {
        let addr = self.remote.addr();
        let ours = inner.setup.serve.as_ref().map(|serve| serve.port);
        self.serve_off(inner, cfg)?;
        inner.kept.clear();
        // A serve set up by hand that points at perch stays: say so.
        let port = cfg.server.tailscale_https_port;
        if let (Some(addr), true) = (addr, ours != Some(port))
            && let Ok(tailscale) = Tailscale::find(cfg.server.tailscale.as_deref())
            && tailscale.port(port).ok() == Some(Port::Proxies(format!("http://{addr}")))
        {
            inner.kept.push(format!(
                "tailscale serve on HTTPS port {port} still points at perch: it was set up \
                 outside perch, turn it off with `tailscale serve --https={port} off`"
            ));
        }
        // A code issued while it was on can't be used to pair once it is off.
        self.remote.cancel_code();
        if let Some(url) = inner.setup.public_url.take()
            && cfg.server.public_url.as_deref() == Some(url.as_str())
        {
            cfg.server.public_url = None;
        }
        match inner.setup.listen.take() {
            Some(listen) => {
                if cfg.server.listen.as_deref() == Some(listen.as_str()) {
                    cfg.server.listen = None;
                }
                if let Some(mut tcp) = inner.listener.take() {
                    tcp.stop();
                    // Joining waits for running connections, which may include
                    // the caller's own: let it finish on its own.
                    std::thread::spawn(move || drop(tcp));
                }
                self.remote.set_listener(None)?;
            }
            // A listener from config.toml stays: perch did not set it up.
            None => {
                if let Some(addr) = self.remote.addr() {
                    self.remote
                        .set_listener(Some((addr, cfg.server.public_url.as_deref())))?;
                }
            }
        }
        cfg.server.remote = None;
        inner.method = None;
        // Paired devices connected through what was just removed go too.
        let _ = self.events.send(ServerEvent::DropRemote);
        Ok(())
    }

    /// Turn off the `tailscale serve` port perch turned on, if it still
    /// points at perch's listener; leave anything else alone.
    fn serve_off(&self, inner: &mut Inner, cfg: &Config) -> Result<()> {
        let Some(serve) = inner.setup.serve.clone() else {
            return Ok(());
        };
        let tailscale = Tailscale::find(cfg.server.tailscale.as_deref())?;
        if tailscale.port(serve.port)? == Port::Proxies(serve.target.clone()) {
            tailscale.serve_off(serve.port)?;
        }
        inner.setup.serve = None;
        Ok(())
    }

    fn read_config(&self, inner: &Inner) -> Result<Config> {
        if !self.config.exists() {
            return Ok(inner.base.clone());
        }
        match Config::load_from(&self.config)? {
            (cfg, None) => Ok(cfg),
            (_, Some(warning)) => bail!(
                "{} has an error, fix it first: {warning}",
                self.config.display()
            ),
        }
    }

    fn save_state(&self, setup: &Setup) -> Result<()> {
        if *setup == Setup::default() {
            return match std::fs::remove_file(&self.state) {
                Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error.into()),
                _ => Ok(()),
            };
        }
        write_private(&self.state, &serde_json::to_string_pretty(setup)?)
    }

    /// Pairing and device management for a caller (Settings, `perch pair`).
    pub fn devices(&self, caller: &Caller, req: crate::proto::Request) -> Value {
        use crate::proto::Request;
        let result = match req {
            Request::Pair { .. } | Request::Revoke { .. } if caller.control.is_err() => {
                Err(anyhow::anyhow!(caller.control.err().unwrap_or(NOT_LOCAL)))
            }
            Request::Pair { label, scope } => self.remote.issue(scope, label),
            Request::Devices => Ok(self.remote.list()),
            Request::Revoke { device } => {
                self.remote.revoke(&device).map(|revoked| match revoked {
                    Some(id) => {
                        let _ = self.events.send(ServerEvent::Revoked(id.clone()));
                        json!({"ok": true, "device": id})
                    }
                    None => json!({"ok": false, "error": format!("no device '{device}'")}),
                })
            }
            _ => Err(anyhow::anyhow!("not a device request")),
        };
        result.unwrap_or_else(|error| json!({"ok": false, "error": format!("{error:#}")}))
    }
}

/// Bind `listen` (loopback only), or 127.0.0.1:7878, or a free loopback port
/// when 7878 is taken.
fn bind(listen: Option<&str>) -> Result<TcpListener> {
    let addr: SocketAddr = remote::parse_listen(listen.unwrap_or(DEFAULT_LISTEN))?;
    match TcpListener::bind(addr) {
        Ok(listener) => Ok(listener),
        Err(error) if listen.is_none() && error.kind() == io::ErrorKind::AddrInUse => {
            TcpListener::bind("127.0.0.1:0").context("binding a loopback port")
        }
        Err(error) => Err(error).with_context(|| {
            format!(
                "binding [server] listen = \"{addr}\" (config.toml is shared by every perch \
                 environment that reads it; another one may hold this port)"
            )
        }),
    }
}

pub(super) fn write_private(path: &Path, text: &str) -> Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let tmp = path.with_extension("tmp");
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(&tmp)
        .with_context(|| format!("writing {}", tmp.display()))?;
    file.write_all(text.as_bytes())?;
    file.sync_all()?;
    std::fs::rename(&tmp, path)?;
    Ok(())
}
