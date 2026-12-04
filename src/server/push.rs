//! Rings on a phone (#35): Web Push (RFC 8030), encrypted per RFC 8291 and
//! signed with VAPID per RFC 8292, and optionally an ntfy topic.
//!
//! The daemon posts only to the push services browsers use (`push_target`),
//! never to any other address a client names, and to the ntfy topic set in
//! config.toml. Every send runs on its own thread with bounded timeouts, so a
//! slow service never holds up the daemon.

use std::fs::OpenOptions;
use std::io::{self, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, anyhow, bail, ensure};
use base64::Engine;
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use ring::rand::SystemRandom;
use ring::signature::{ECDSA_P256_SHA256_FIXED_SIGNING, EcdsaKeyPair, KeyPair};
use ring::{aead, agreement, hkdf};
use rustls::pki_types::ServerName;
use rustls::{ClientConnection, StreamOwned};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::config::NotifyConfig;
use crate::layout::PaneId;
use crate::proto::Request;

use super::remote_access::write_private;
use super::state::Server;

/// Phones subscribed at once; a new one past this drops the oldest.
const MAX_SUBSCRIPTIONS: usize = 20;
/// Connect, read and write timeout of one send.
const TIMEOUT: Duration = Duration::from_secs(10);
/// How long one send may take in all.
const DEADLINE: Duration = Duration::from_secs(30);
/// How much of a reply is read: only its status line matters.
const MAX_REPLY: usize = 16 << 10;
/// Sends running at once; more are dropped.
const MAX_IN_FLIGHT: usize = 64;
const RECORD_SIZE: u32 = 4096;
/// A ring's text in a notification, in characters.
const MAX_TITLE: usize = 120;
const MAX_BODY: usize = 1000;
const SUBJECT: &str = "https://github.com/elyesghazel/perch";
/// The push services of the browsers: subscription endpoints must be one.
const PUSH_HOSTS: &[&str] = &["fcm.googleapis.com", "updates.push.services.mozilla.com"];
const PUSH_SUFFIXES: &[&str] = &[".push.apple.com", ".notify.windows.com"];

/// One https POST.
#[derive(Debug, Clone)]
pub struct Outgoing {
    pub host: String,
    pub port: u16,
    pub path: String,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

/// Sends a POST and gives back the HTTP status.
pub type Poster = Arc<dyn Fn(&Outgoing) -> Result<u16> + Send + Sync>;

/// A browser's push subscription.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Subscription {
    pub endpoint: String,
    pub p256dh: String,
    pub auth: String,
    /// The paired device that subscribed; revoking it drops the
    /// subscription. None: a client on this machine.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device: Option<String>,
}

/// Where a POST goes, from a checked https URL.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Target {
    host: String,
    port: u16,
    path: String,
}

pub struct Push {
    /// The VAPID key (PKCS#8) and the subscriptions file; None without a
    /// state dir, and then push is off.
    files: Option<(PathBuf, PathBuf)>,
    key: Mutex<Option<Arc<EcdsaKeyPair>>>,
    subs: Arc<Mutex<Vec<Subscription>>>,
    post: Poster,
    in_flight: Arc<AtomicUsize>,
}

impl Default for Push {
    fn default() -> Self {
        Self {
            files: None,
            key: Mutex::new(None),
            subs: Default::default(),
            post: default_poster(),
            in_flight: Default::default(),
        }
    }
}

/// Tests never reach the network: they pass their own poster.
fn default_poster() -> Poster {
    if cfg!(test) {
        Arc::new(|_: &Outgoing| bail!("tests never reach the network"))
    } else {
        Arc::new(https_post)
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|p| p.into_inner())
}

impl Push {
    /// Push with its key and subscriptions in `dir` (the private state dir).
    pub fn open(dir: &Path, env: &str) -> Self {
        let key = dir.join(format!("push-{env}.key"));
        let subs = dir.join(format!("push-{env}.json"));
        let list = std::fs::read_to_string(&subs)
            .ok()
            .and_then(|text| serde_json::from_str(&text).ok())
            .unwrap_or_default();
        Self {
            files: Some((key, subs)),
            subs: Arc::new(Mutex::new(list)),
            ..Self::default()
        }
    }

    #[cfg(test)]
    fn with_poster(mut self, post: Poster) -> Self {
        self.post = post;
        self
    }

    /// The VAPID key, made and stored (0600) the first time.
    fn key(&self) -> Result<Arc<EcdsaKeyPair>> {
        let mut cached = lock(&self.key);
        if let Some(key) = cached.as_ref() {
            return Ok(Arc::clone(key));
        }
        let (path, _) = self
            .files
            .as_ref()
            .context("push needs the daemon's state dir, which is not available")?;
        let rng = SystemRandom::new();
        let pkcs8 = match std::fs::read(path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                let made = EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, &rng)
                    .map_err(|_| anyhow!("making the push key"))?;
                let mut file = OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .mode(0o600)
                    .open(path)
                    .with_context(|| format!("writing {}", path.display()))?;
                file.write_all(made.as_ref())?;
                file.sync_all()?;
                made.as_ref().to_vec()
            }
            Err(error) => return Err(error).with_context(|| format!("reading {}", path.display())),
        };
        let key = EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, &pkcs8, &rng)
            .map_err(|e| anyhow!("{} is not a push key: {e}", path.display()))?;
        let key = Arc::new(key);
        *cached = Some(Arc::clone(&key));
        Ok(key)
    }

    /// The public key browsers subscribe with (`applicationServerKey`).
    pub fn public_key(&self) -> Result<String> {
        Ok(URL_SAFE_NO_PAD.encode(self.key()?.public_key().as_ref()))
    }

    pub fn count(&self) -> usize {
        lock(&self.subs).len()
    }

    pub fn subscribe(&self, sub: Subscription) -> Result<()> {
        push_target(&sub.endpoint)?;
        let p256dh = decode::<65>(&sub.p256dh).context("p256dh must be a 65-byte P-256 key")?;
        decode::<16>(&sub.auth).context("auth must be 16 bytes")?;
        // Only a point on the curve can be encrypted to.
        let rng = SystemRandom::new();
        let probe = agreement::EphemeralPrivateKey::generate(&agreement::ECDH_P256, &rng)
            .map_err(|_| anyhow!("no random bytes"))?;
        let peer = agreement::UnparsedPublicKey::new(&agreement::ECDH_P256, p256dh);
        agreement::agree_ephemeral(probe, &peer, |_| ())
            .map_err(|_| anyhow!("p256dh is not a P-256 public key"))?;
        let path = self.subs_path()?;
        let mut subs = lock(&self.subs);
        subs.retain(|s| s.endpoint != sub.endpoint);
        subs.push(sub);
        if subs.len() > MAX_SUBSCRIPTIONS {
            let extra = subs.len() - MAX_SUBSCRIPTIONS;
            subs.drain(..extra);
        }
        save(path, &subs)
    }

    /// Drop the subscriptions of a revoked device.
    pub fn forget_device(&self, device: &str) -> Result<()> {
        let path = self.subs_path()?;
        let mut subs = lock(&self.subs);
        let before = subs.len();
        subs.retain(|s| s.device.as_deref() != Some(device));
        if subs.len() == before {
            return Ok(());
        }
        save(path, &subs)
    }

    pub fn unsubscribe(&self, endpoint: &str) -> Result<()> {
        let path = self.subs_path()?;
        let mut subs = lock(&self.subs);
        subs.retain(|s| s.endpoint != endpoint);
        save(path, &subs)
    }

    fn subs_path(&self) -> Result<&Path> {
        self.files
            .as_ref()
            .map(|(_, subs)| subs.as_path())
            .context("push needs the daemon's state dir, which is not available")
    }

    /// Run `job` on its own thread, unless too many sends are running.
    fn spawn(&self, job: impl FnOnce() + Send + 'static) -> bool {
        struct Slot(Arc<AtomicUsize>);
        impl Drop for Slot {
            fn drop(&mut self) {
                self.0.fetch_sub(1, Ordering::SeqCst);
            }
        }
        if self.in_flight.fetch_add(1, Ordering::SeqCst) >= MAX_IN_FLIGHT {
            self.in_flight.fetch_sub(1, Ordering::SeqCst);
            eprintln!("perch: too many notifications in flight, one dropped");
            return false;
        }
        let slot = Slot(Arc::clone(&self.in_flight));
        thread::Builder::new()
            .name("perch-push".into())
            .spawn(move || {
                let _slot = slot;
                job();
            })
            .is_ok()
    }

    /// Send a ring to every subscribed phone and to ntfy. Gives back how
    /// many phones it goes to and whether it goes to ntfy.
    pub fn ring(
        &self,
        cfg: &NotifyConfig,
        title: &str,
        message: &str,
        pane: Option<PaneId>,
        kind: &str,
    ) -> (usize, bool) {
        let title = clip(title, MAX_TITLE);
        let body = clip(message, MAX_BODY);
        (
            self.web_push(&title, &body, pane, kind),
            self.ntfy(cfg, &title, &body, kind),
        )
    }

    fn web_push(&self, title: &str, body: &str, pane: Option<PaneId>, kind: &str) -> usize {
        let subs = lock(&self.subs).clone();
        if subs.is_empty() {
            return 0;
        }
        let key = match self.key() {
            Ok(key) => key,
            Err(error) => {
                eprintln!("perch: web push: {error:#}");
                return 0;
            }
        };
        let payload = push_payload(title, body, pane, kind);
        let mut sent = 0;
        for sub in subs {
            let key = Arc::clone(&key);
            let payload = payload.clone();
            let post = Arc::clone(&self.post);
            let all = Arc::clone(&self.subs);
            let path = self.files.as_ref().map(|(_, subs)| subs.clone());
            let spawned = self.spawn(move || {
                let result = web_push_request(&key, &sub, payload.as_bytes(), now())
                    .and_then(|out| post(&out).map(|status| (out.host, status)));
                match result {
                    // The browser dropped the subscription.
                    Ok((_, 404 | 410)) => {
                        let mut all = lock(&all);
                        all.retain(|s| s.endpoint != sub.endpoint);
                        if let Some(path) = path
                            && let Err(error) = save(&path, &all)
                        {
                            eprintln!("perch: web push: {error:#}");
                        }
                    }
                    Ok((_, 200..=299)) => {}
                    Ok((host, status)) => eprintln!("perch: web push to {host} answered {status}"),
                    Err(error) => eprintln!("perch: web push: {error:#}"),
                }
            });
            sent += usize::from(spawned);
        }
        sent
    }

    fn ntfy(&self, cfg: &NotifyConfig, title: &str, body: &str, kind: &str) -> bool {
        let Some(url) = cfg.ntfy_url.as_deref() else {
            return false;
        };
        let out = match ntfy_request(url, cfg.ntfy_token.as_deref(), title, body, kind) {
            Ok(out) => out,
            Err(error) => {
                eprintln!("perch: ntfy: {error:#}");
                return false;
            }
        };
        let post = Arc::clone(&self.post);
        self.spawn(move || match post(&out) {
            Ok(200..=299) => {}
            Ok(status) => eprintln!("perch: ntfy at {} answered {status}", out.host),
            Err(error) => eprintln!("perch: ntfy: {error:#}"),
        })
    }
}

fn save(path: &Path, subs: &[Subscription]) -> Result<()> {
    write_private(path, &serde_json::to_string_pretty(subs)?)
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

/// Most bytes of the JSON a push carries: one 4096-byte record minus the
/// tag and delimiter, with room under what push services accept (#35).
const MAX_PAYLOAD: usize = 3000;

/// The push JSON, with the body cut (on a char boundary) until it fits:
/// emoji and escaped control characters take more bytes than chars.
fn push_payload(title: &str, body: &str, pane: Option<PaneId>, kind: &str) -> String {
    let mut body = body.to_owned();
    loop {
        let payload = json!({"title": title, "body": body, "pane": pane, "kind": kind}).to_string();
        if payload.len() <= MAX_PAYLOAD || body.is_empty() {
            return payload;
        }
        let over = payload.len() - MAX_PAYLOAD;
        let mut cut = body.len().saturating_sub(over.max(1));
        while !body.is_char_boundary(cut) {
            cut -= 1;
        }
        body.truncate(cut);
    }
}

fn clip(text: &str, max: usize) -> String {
    match text.char_indices().nth(max) {
        Some((end, _)) => format!("{}…", &text[..end]),
        None => text.to_owned(),
    }
}

fn decode<const N: usize>(text: &str) -> Result<[u8; N]> {
    let bytes = URL_SAFE_NO_PAD.decode(text.trim_end_matches('='))?;
    bytes
        .try_into()
        .map_err(|bytes: Vec<u8>| anyhow!("{} bytes, not {N}", bytes.len()))
}

/// Split a checked `https://host[:port]/path` URL. No user info, no IP
/// address in brackets, no fragment, nothing a header could be split on.
fn parse_https(url: &str) -> Result<Target> {
    ensure!(url.len() <= 2048, "the URL is too long");
    ensure!(
        !url.chars()
            .any(|c| c.is_control() || c.is_whitespace() || c == '\\' || c == '#'),
        "the URL has characters a URL can't have"
    );
    let rest = match url.get(..8) {
        Some(scheme) if scheme.eq_ignore_ascii_case("https://") => &url[8..],
        _ => bail!("the URL must start with https://"),
    };
    let end = rest.find(['/', '?']).unwrap_or(rest.len());
    let (authority, path) = rest.split_at(end);
    ensure!(
        !authority.contains('@'),
        "the URL must not hold a user name"
    );
    ensure!(
        !authority.starts_with('['),
        "the URL must name a host, not an IP address"
    );
    let (host, port) = match authority.rsplit_once(':') {
        Some((host, port)) => (
            host,
            port.parse::<u16>()
                .ok()
                .filter(|p| *p != 0)
                .context("the URL has a bad port")?,
        ),
        None => (authority, 443),
    };
    let host = host.to_ascii_lowercase();
    ensure!(
        !host.is_empty()
            && host.len() <= 253
            && host.split('.').all(|label| {
                !label.is_empty()
                    && label.len() <= 63
                    && label.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
            }),
        "the URL has a bad host"
    );
    let path = match path {
        "" => "/".to_owned(),
        p if p.starts_with('?') => format!("/{p}"),
        p => p.to_owned(),
    };
    Ok(Target { host, port, path })
}

/// A subscription endpoint: https on port 443 at one of the browsers' push
/// services, so a client can't make the daemon post anywhere else.
fn push_target(endpoint: &str) -> Result<Target> {
    let target = parse_https(endpoint).context("not a push subscription endpoint")?;
    ensure!(target.port == 443, "a push endpoint uses port 443");
    let known = PUSH_HOSTS.contains(&target.host.as_str())
        || PUSH_SUFFIXES
            .iter()
            .any(|s| target.host.len() > s.len() && target.host.ends_with(s));
    ensure!(
        known,
        "{} is not a browser push service (allowed: {}, *{})",
        target.host,
        PUSH_HOSTS.join(", "),
        PUSH_SUFFIXES.join(", *")
    );
    Ok(target)
}

/// An ntfy topic URL: https, a host name (no IP address, not localhost)
/// and a topic.
fn ntfy_target(url: &str) -> Result<Target> {
    let target = parse_https(url).context("not an ntfy topic URL")?;
    let last = target.host.rsplit('.').next().unwrap_or_default();
    // A numeric last label is an IPv4 address in one of its spellings.
    let numeric = last.chars().all(|c| c.is_ascii_digit())
        || (last.starts_with("0x") && last[2..].chars().all(|c| c.is_ascii_hexdigit()));
    ensure!(!numeric, "the ntfy URL must name a host, not an IP address");
    ensure!(
        target.host != "localhost" && !target.host.ends_with(".localhost"),
        "the ntfy URL must not point at this machine"
    );
    let topic = target.path.trim_start_matches('/');
    ensure!(
        !topic.is_empty() && !target.path.contains('?'),
        "the ntfy URL must end in the topic, e.g. https://ntfy.sh/my-topic"
    );
    Ok(target)
}

fn ntfy_token(token: &str) -> Result<()> {
    ensure!(
        (1..=256).contains(&token.len())
            && token
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.')),
        "not an ntfy access token"
    );
    Ok(())
}

/// A header value: control characters (a CR or LF would split the request)
/// become spaces, anything not ASCII goes as an RFC 2047 word.
fn header_text(text: &str) -> String {
    let clean: String = text
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    if clean.is_ascii() {
        clean
    } else {
        format!("=?UTF-8?B?{}?=", STANDARD.encode(clean))
    }
}

fn ntfy_request(
    url: &str,
    token: Option<&str>,
    title: &str,
    body: &str,
    kind: &str,
) -> Result<Outgoing> {
    let target = ntfy_target(url)?;
    let tags = match kind {
        "attention" => "warning",
        "done" => "white_check_mark",
        _ => "bell",
    };
    let mut headers = vec![
        ("Title".to_owned(), header_text(title)),
        ("Tags".to_owned(), tags.to_owned()),
        (
            "Content-Type".to_owned(),
            "text/plain; charset=utf-8".to_owned(),
        ),
    ];
    if let Some(token) = token.filter(|t| !t.is_empty()) {
        ntfy_token(token)?;
        headers.push(("Authorization".to_owned(), format!("Bearer {token}")));
    }
    Ok(Outgoing {
        host: target.host,
        port: target.port,
        path: target.path,
        headers,
        body: body.as_bytes().to_vec(),
    })
}

/// The VAPID JWT (ES256) for push service `aud` (scheme://host).
fn vapid_jwt(key: &EcdsaKeyPair, aud: &str, exp: u64) -> Result<String> {
    let header = URL_SAFE_NO_PAD.encode(r#"{"typ":"JWT","alg":"ES256"}"#);
    let claims =
        URL_SAFE_NO_PAD.encode(json!({"aud": aud, "exp": exp, "sub": SUBJECT}).to_string());
    let input = format!("{header}.{claims}");
    let signature = key
        .sign(&SystemRandom::new(), input.as_bytes())
        .map_err(|_| anyhow!("signing the push token"))?;
    Ok(format!(
        "{input}.{}",
        URL_SAFE_NO_PAD.encode(signature.as_ref())
    ))
}

struct Len(usize);

impl hkdf::KeyType for Len {
    fn len(&self) -> usize {
        self.0
    }
}

/// `plain` as one aes128gcm record (RFC 8188) for the browser key `ua` and
/// auth secret `auth` (RFC 8291), with ephemeral key `eph` and `salt`.
fn encrypt(
    plain: &[u8],
    ua: &[u8; 65],
    auth: &[u8; 16],
    eph: agreement::EphemeralPrivateKey,
    salt: [u8; 16],
) -> Result<Vec<u8>> {
    // One record: the plaintext, the 0x02 delimiter and the tag must fit.
    ensure!(
        plain.len() + 1 + 16 <= RECORD_SIZE as usize,
        "the notification is too long"
    );
    let fail = |_| anyhow!("encrypting the notification");
    let public = eph.compute_public_key().map_err(fail)?;
    let public = public.as_ref();
    let peer = agreement::UnparsedPublicKey::new(&agreement::ECDH_P256, ua);
    let secret = agreement::agree_ephemeral(eph, &peer, |s| s.to_vec()).map_err(fail)?;
    let mut ikm = [0u8; 32];
    hkdf::Salt::new(hkdf::HKDF_SHA256, auth)
        .extract(&secret)
        .expand(&[b"WebPush: info\0", ua, public], Len(32))
        .and_then(|okm| okm.fill(&mut ikm))
        .map_err(fail)?;
    let prk = hkdf::Salt::new(hkdf::HKDF_SHA256, &salt).extract(&ikm);
    let cek: aead::UnboundKey = prk
        .expand(&[b"Content-Encoding: aes128gcm\0"], &aead::AES_128_GCM)
        .map_err(fail)?
        .into();
    let mut nonce = [0u8; 12];
    prk.expand(&[b"Content-Encoding: nonce\0"], Len(12))
        .and_then(|okm| okm.fill(&mut nonce))
        .map_err(fail)?;
    let mut record = plain.to_vec();
    record.push(2);
    aead::LessSafeKey::new(cek)
        .seal_in_place_append_tag(
            aead::Nonce::assume_unique_for_key(nonce),
            aead::Aad::empty(),
            &mut record,
        )
        .map_err(fail)?;
    let mut out = Vec::with_capacity(86 + record.len());
    out.extend_from_slice(&salt);
    out.extend_from_slice(&RECORD_SIZE.to_be_bytes());
    out.push(public.len() as u8);
    out.extend_from_slice(public);
    out.extend_from_slice(&record);
    Ok(out)
}

fn web_push_request(
    key: &EcdsaKeyPair,
    sub: &Subscription,
    payload: &[u8],
    now: u64,
) -> Result<Outgoing> {
    let target = push_target(&sub.endpoint)?;
    let ua = decode::<65>(&sub.p256dh)?;
    let auth = decode::<16>(&sub.auth)?;
    let rng = SystemRandom::new();
    let eph = agreement::EphemeralPrivateKey::generate(&agreement::ECDH_P256, &rng)
        .map_err(|_| anyhow!("no random bytes"))?;
    let mut salt = [0u8; 16];
    getrandom::fill(&mut salt).map_err(|e| anyhow!("no random bytes: {e}"))?;
    let body = encrypt(payload, &ua, &auth, eph, salt)?;
    let jwt = vapid_jwt(key, &format!("https://{}", target.host), now + 12 * 3600)?;
    let k = URL_SAFE_NO_PAD.encode(key.public_key().as_ref());
    Ok(Outgoing {
        host: target.host,
        port: target.port,
        path: target.path,
        headers: vec![
            ("Authorization".into(), format!("vapid t={jwt}, k={k}")),
            ("TTL".into(), "86400".into()),
            ("Content-Encoding".into(), "aes128gcm".into()),
            ("Content-Type".into(), "application/octet-stream".into()),
            ("Urgency".into(), "high".into()),
        ],
        body,
    })
}

/// POST `out` over TLS (webpki roots, verification on) and read the status.
fn https_post(out: &Outgoing) -> Result<u16> {
    let start = Instant::now();
    let mut last = None;
    let mut stream = None;
    for addr in (out.host.as_str(), out.port)
        .to_socket_addrs()
        .with_context(|| format!("looking up {}", out.host))?
    {
        match TcpStream::connect_timeout(&addr, TIMEOUT) {
            Ok(tcp) => {
                stream = Some(tcp);
                break;
            }
            Err(error) => last = Some(error),
        }
        if start.elapsed() > DEADLINE {
            break;
        }
    }
    let stream = match (stream, last) {
        (Some(stream), _) => stream,
        (None, Some(error)) => {
            return Err(error).with_context(|| format!("connecting to {}", out.host));
        }
        (None, None) => bail!("{} has no address", out.host),
    };
    stream.set_read_timeout(Some(TIMEOUT))?;
    stream.set_write_timeout(Some(TIMEOUT))?;
    let name = ServerName::try_from(out.host.clone())?;
    let conn = ClientConnection::new(crate::transport::tls_config(), name)?;
    let mut tls = StreamOwned::new(conn, stream);
    let mut head = format!(
        "POST {} HTTP/1.1\r\nHost: {}\r\nContent-Length: {}\r\nConnection: close\r\n\
         User-Agent: perch\r\n",
        out.path,
        out.host,
        out.body.len()
    );
    for (name, value) in &out.headers {
        head.push_str(&format!("{name}: {}\r\n", header_text(value)));
    }
    head.push_str("\r\n");
    tls.write_all(head.as_bytes())
        .and_then(|()| tls.write_all(&out.body))
        .and_then(|()| tls.flush())
        .with_context(|| format!("sending to {}", out.host))?;
    let mut reply = Vec::new();
    let mut chunk = [0u8; 1024];
    while !reply.contains(&b'\n') && reply.len() < MAX_REPLY && start.elapsed() < DEADLINE {
        match tls.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => reply.extend_from_slice(&chunk[..n]),
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => {
                return Err(error).with_context(|| format!("reading from {}", out.host));
            }
        }
    }
    let line = String::from_utf8_lossy(&reply);
    line.lines()
        .next()
        .filter(|l| l.starts_with("HTTP/"))
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|code| code.parse().ok())
        .with_context(|| format!("{} did not answer HTTP", out.host))
}

impl Server {
    /// `notify_status`, `push_subscribe`, `push_unsubscribe`, `ntfy_set`
    /// and `notify_test` (#35). Refused inside a pane by the caller.
    pub(super) fn notify_request(&mut self, req: Request, device: Option<String>) -> Value {
        let result = match req {
            Request::NotifyStatus => self.push.public_key().map(|key| {
                json!({
                    "ok": true,
                    "push": {"key": key, "subscriptions": self.push.count()},
                    "ntfy": {
                        "url": self.cfg.notify.ntfy_url,
                        "token": self.cfg.notify.ntfy_token.is_some(),
                    },
                })
            }),
            Request::PushSubscribe {
                endpoint,
                p256dh,
                auth,
            } => self
                .push
                .subscribe(Subscription {
                    endpoint,
                    p256dh,
                    auth,
                    device,
                })
                .map(|()| json!({"ok": true})),
            Request::PushUnsubscribe { endpoint } => self
                .push
                .unsubscribe(&endpoint)
                .map(|()| json!({"ok": true})),
            Request::NtfySet { url, token } => {
                self.ntfy_set(url, token).map(|()| json!({"ok": true}))
            }
            Request::NotifyTest => {
                let (push, ntfy) = self.push.ring(
                    &self.cfg.notify,
                    "perch",
                    "Test notification: rings from your agents arrive here.",
                    None,
                    "done",
                );
                Ok(json!({"ok": true, "push": push, "ntfy": ntfy}))
            }
            _ => Err(anyhow!("not a notification request")),
        };
        result.unwrap_or_else(|error| json!({"ok": false, "error": format!("{error:#}")}))
    }

    /// Write `[notify] ntfy_url` and `ntfy_token` to config.toml (as it is
    /// on disk). No URL turns ntfy off and drops the token; no token keeps
    /// the one set, an empty one removes it.
    fn ntfy_set(&mut self, url: Option<String>, token: Option<String>) -> Result<()> {
        let url = url.map(|u| u.trim().to_owned()).filter(|u| !u.is_empty());
        if let Some(url) = &url {
            ntfy_target(url)?;
        }
        if let Some(token) = token.as_deref().filter(|t| !t.is_empty()) {
            ntfy_token(token)?;
        }
        let _config = crate::config::config_write_lock();
        let mut cfg = self.read_config_file()?;
        // A kept token only goes back to the same server: a new host must be
        // given its own token (or none), so a changed URL never carries it.
        let same_server = match (&url, &cfg.notify.ntfy_url) {
            (Some(new), Some(old)) => ntfy_target(new)
                .ok()
                .zip(ntfy_target(old).ok())
                .is_some_and(|(a, b)| a.host == b.host && a.port == b.port),
            _ => false,
        };
        let token = match (&url, token) {
            (None, _) => None,
            (Some(_), None) => cfg.notify.ntfy_token.take().filter(|_| same_server),
            (Some(_), Some(token)) => Some(token).filter(|t| !t.is_empty()),
        };
        cfg.notify.ntfy_url = url;
        cfg.notify.ntfy_token = token;
        // A token makes config.toml 0600 before it is written (atomic write).
        self.write_config_file(&cfg)?;
        self.cfg.notify.ntfy_url = cfg.notify.ntfy_url;
        self.cfg.notify.ntfy_token = cfg.notify.ntfy_token;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::MetadataExt;

    use super::*;
    use crate::config::Config;
    use crate::server::agent_panes::tests::Harness;

    fn b64(text: &str) -> Vec<u8> {
        URL_SAFE_NO_PAD.decode(text).unwrap()
    }

    const UA_PUBLIC: &str =
        "BCVxsr7N_eNgVRqvHtD0zTZsEc6-VV-JvLexhqUzORcxaOzi6-AYWXvTBHm4bjyPjs7Vd8pZGH6SRpkNtoIAiw4";
    const AUTH: &str = "BTBZMqHH6r4Tts7J_aSIgg";

    #[test]
    #[allow(deprecated)]
    fn encryption_matches_the_rfc_8291_example() {
        let private = b64("yfWPiYE-n46HLnH0KqZOF1fJJU3MYrct3AELtAQ-oRw");
        let rng = ring::test::rand::FixedSliceRandom { bytes: &private };
        let eph = agreement::EphemeralPrivateKey::generate(&agreement::ECDH_P256, &rng).unwrap();
        let ua: [u8; 65] = b64(UA_PUBLIC).try_into().unwrap();
        let auth: [u8; 16] = b64(AUTH).try_into().unwrap();
        let salt: [u8; 16] = b64("DGv6ra1nlYgDCS1FRnbzlw").try_into().unwrap();
        let out = encrypt(
            b"When I grow up, I want to be a watermelon",
            &ua,
            &auth,
            eph,
            salt,
        )
        .unwrap();
        assert_eq!(
            URL_SAFE_NO_PAD.encode(out),
            "DGv6ra1nlYgDCS1FRnbzlwAAEABBBP4z9KsN6nGRTbVYI_c7VJSPQTBtkgcy27ml\
             mlMoZIIgDll6e3vCYLocInmYWAmS6TlzAC8wEqKK6PBru3jl7A_yl95bQpu6cVPT\
             pK4Mqgkf1CXztLVBSt2Ks3oZwbuwXPXLWyouBWLVWGNWQexSgSxsj_Qulcy4a-fN"
        );
    }

    #[test]
    fn vapid_token_verifies_with_the_public_key() {
        let rng = SystemRandom::new();
        let pkcs8 = EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, &rng).unwrap();
        let key = EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, pkcs8.as_ref(), &rng)
            .unwrap();
        let jwt = vapid_jwt(&key, "https://fcm.googleapis.com", 1_000).unwrap();
        let (input, signature) = jwt.rsplit_once('.').unwrap();
        let public = ring::signature::UnparsedPublicKey::new(
            &ring::signature::ECDSA_P256_SHA256_FIXED,
            key.public_key().as_ref(),
        );
        public.verify(input.as_bytes(), &b64(signature)).unwrap();
        let (header, claims) = input.split_once('.').unwrap();
        let header: Value = serde_json::from_slice(&b64(header)).unwrap();
        let claims: Value = serde_json::from_slice(&b64(claims)).unwrap();
        assert_eq!(header["alg"], "ES256");
        assert_eq!(
            claims,
            json!({"aud": "https://fcm.googleapis.com", "exp": 1000, "sub": SUBJECT})
        );
        assert!(public.verify(b"other", &b64(signature)).is_err());
    }

    #[test]
    fn only_browser_push_services_are_endpoints() {
        for ok in [
            "https://fcm.googleapis.com/fcm/send/abc:def",
            "https://updates.push.services.mozilla.com/wpush/v2/gAAA",
            "https://web.push.apple.com/QF3k",
            "https://wns2-par02p.notify.windows.com/w/?token=AwYA",
            "HTTPS://FCM.googleapis.com:443/fcm/send/x",
        ] {
            let target = push_target(ok).unwrap_or_else(|e| panic!("{ok}: {e:#}"));
            assert_eq!(target.port, 443);
        }
        assert_eq!(
            push_target("https://web.push.apple.com/a?b").unwrap().path,
            "/a?b"
        );
        for bad in [
            "http://fcm.googleapis.com/fcm/send/x",
            "https://fcm.googleapis.com:8443/x",
            "https://user@fcm.googleapis.com/x",
            "https://fcm.googleapis.com@evil.example/x",
            "https://evil.example/fcm.googleapis.com",
            "https://fcm.googleapis.com.evil.example/x",
            "https://evilfcm.googleapis.com/x",
            "https://push.apple.com/x",
            "https://.push.apple.com/x",
            "https://notapush.apple.com/x",
            "https://127.0.0.1/x",
            "https://[::1]/x",
            "https://localhost/x",
            "https://fcm.googleapis.com/x\r\nHost: evil",
            "https://fcm.googleapis.com/x#frag",
            "https://fcm.googleapis.com\\@evil/x",
            "fcm.googleapis.com/x",
            "",
        ] {
            assert!(push_target(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn ntfy_urls_need_https_a_host_name_and_a_topic() {
        let target = ntfy_target("https://ntfy.sh/perch-abc").unwrap();
        assert_eq!((target.host.as_str(), target.port), ("ntfy.sh", 443));
        assert_eq!(
            ntfy_target("https://ntfy.example.org:8443/t").unwrap().port,
            8443
        );
        for bad in [
            "http://ntfy.sh/topic",
            "https://ntfy.sh",
            "https://ntfy.sh/",
            "https://ntfy.sh/topic?x=1",
            "https://127.0.0.1/topic",
            "https://10.0.0.1/topic",
            "https://2130706433/topic",
            "https://0x7f000001/topic",
            "https://[::1]/topic",
            "https://localhost/topic",
            "https://a.localhost/topic",
            "https://u:p@ntfy.sh/topic",
        ] {
            assert!(ntfy_target(bad).is_err(), "{bad}");
        }
        assert!(ntfy_token("tk_abc123").is_ok());
        assert!(ntfy_token("tk\r\nX: y").is_err());
        assert_eq!(header_text("a\r\nb"), "a  b");
        assert_eq!(header_text("perch · x"), "=?UTF-8?B?cGVyY2ggwrcgeA==?=");
    }

    /// A poster that records what would be sent and answers `status`.
    fn recorder(status: u16) -> (Poster, Arc<Mutex<Vec<Outgoing>>>) {
        let sent = Arc::new(Mutex::new(Vec::new()));
        let log = Arc::clone(&sent);
        let post: Poster = Arc::new(move |out: &Outgoing| {
            lock(&log).push(out.clone());
            Ok(status)
        });
        (post, sent)
    }

    fn wait_for(what: &str, done: impl Fn() -> bool) {
        let start = Instant::now();
        while !done() {
            assert!(start.elapsed() < Duration::from_secs(10), "{what}");
            thread::sleep(Duration::from_millis(10));
        }
    }

    fn subscribe(endpoint: &str) -> Request {
        Request::PushSubscribe {
            endpoint: endpoint.into(),
            p256dh: UA_PUBLIC.into(),
            auth: AUTH.into(),
        }
    }

    #[test]
    fn subscriptions_are_kept_private_capped_and_sent_encrypted() {
        let mut h = Harness::new("push-subscribe");
        let (post, sent) = recorder(201);
        h.server.push = Push::open(&h.dir, "test").with_poster(post);
        let status = h.server.request(Request::NotifyStatus);
        assert_eq!(status["ok"], true, "{status}");
        assert_eq!(b64(status["push"]["key"].as_str().unwrap()).len(), 65);
        assert_eq!(status["ntfy"], json!({"url": null, "token": false}));
        let key = h.dir.join("push-test.key");
        assert_eq!(std::fs::metadata(&key).unwrap().mode() & 0o777, 0o600);

        for i in 0..22 {
            let reply = h.server.request(subscribe(&format!(
                "https://fcm.googleapis.com/fcm/send/{i}"
            )));
            assert_eq!(reply, json!({"ok": true}));
        }
        // Again: replaces, doesn't add.
        h.server
            .request(subscribe("https://fcm.googleapis.com/fcm/send/21"));
        assert_eq!(h.server.push.count(), MAX_SUBSCRIPTIONS);
        let file = h.dir.join("push-test.json");
        assert_eq!(std::fs::metadata(&file).unwrap().mode() & 0o777, 0o600);
        let stored: Vec<Subscription> =
            serde_json::from_str(&std::fs::read_to_string(&file).unwrap()).unwrap();
        assert_eq!(stored.len(), MAX_SUBSCRIPTIONS);
        assert!(stored[0].endpoint.ends_with("/2"), "the oldest go first");

        for i in 2..21 {
            let endpoint = format!("https://fcm.googleapis.com/fcm/send/{i}");
            let reply = h.server.request(Request::PushUnsubscribe { endpoint });
            assert_eq!(reply, json!({"ok": true}));
        }
        assert_eq!(h.server.push.count(), 1);
        let reply = h.server.request(Request::NotifyTest);
        assert_eq!(reply, json!({"ok": true, "push": 1, "ntfy": false}));
        wait_for("the push was sent", || lock(&sent).len() == 1);
        let out = lock(&sent)[0].clone();
        assert_eq!((out.host.as_str(), out.port), ("fcm.googleapis.com", 443));
        assert_eq!(out.path, "/fcm/send/21");
        let header = |name: &str| {
            out.headers
                .iter()
                .find(|(n, _)| n == name)
                .map(|(_, v)| v.clone())
                .unwrap()
        };
        assert!(header("Authorization").starts_with("vapid t="));
        assert!(
            header("Authorization")
                .ends_with(&format!(", k={}", status["push"]["key"].as_str().unwrap()))
        );
        assert_eq!(header("TTL"), "86400");
        assert_eq!(header("Content-Encoding"), "aes128gcm");
        assert_eq!(header("Urgency"), "high");
        assert_eq!(&out.body[16..21], &[0, 0, 16, 0, 65]);
        assert!(!String::from_utf8_lossy(&out.body).contains("Test notification"));
    }

    #[test]
    fn bad_subscriptions_are_refused() {
        let mut h = Harness::new("push-refused");
        h.server.push = Push::open(&h.dir, "test").with_poster(recorder(201).0);
        let mut point = b64(UA_PUBLIC);
        point[64] ^= 1;
        for req in [
            subscribe("https://evil.example/push"),
            subscribe("http://fcm.googleapis.com/x"),
            Request::PushSubscribe {
                endpoint: "https://fcm.googleapis.com/x".into(),
                p256dh: URL_SAFE_NO_PAD.encode(&point),
                auth: AUTH.into(),
            },
            Request::PushSubscribe {
                endpoint: "https://fcm.googleapis.com/x".into(),
                p256dh: UA_PUBLIC.into(),
                auth: "AAAA".into(),
            },
        ] {
            let reply = h.server.request(req);
            assert_eq!(reply["ok"], false, "{reply}");
        }
        assert_eq!(h.server.push.count(), 0);
        for req in [
            Request::NotifyStatus,
            subscribe("https://fcm.googleapis.com/x"),
            Request::PushUnsubscribe {
                endpoint: "x".into(),
            },
            Request::NtfySet {
                url: None,
                token: None,
            },
            Request::NotifyTest,
        ] {
            assert!(req.refused_in_pane());
        }
        // Without a state dir push is off and says so.
        h.server.push = Push::default();
        let reply = h.server.request(Request::NotifyStatus);
        assert_eq!(reply["ok"], false);
    }

    #[test]
    fn a_gone_subscription_is_dropped() {
        let mut h = Harness::new("push-gone");
        let (post, sent) = recorder(410);
        h.server.push = Push::open(&h.dir, "test").with_poster(post);
        h.server
            .request(subscribe("https://web.push.apple.com/gone"));
        assert_eq!(h.server.push.count(), 1);
        h.server.request(Request::NotifyTest);
        wait_for("the gone subscription was dropped", || {
            h.server.push.count() == 0
        });
        assert_eq!(lock(&sent).len(), 1);
        let stored = std::fs::read_to_string(h.dir.join("push-test.json")).unwrap();
        assert_eq!(stored.trim(), "[]");
    }

    #[test]
    fn ntfy_is_set_in_config_toml_and_gets_rings() {
        let mut h = Harness::new("push-ntfy");
        let (post, sent) = recorder(200);
        h.server.push = Push::open(&h.dir, "test").with_poster(post);
        let path = h.server.config_file.clone();
        let mut on_disk = h.server.cfg.clone();
        on_disk.scrollback = 999;
        on_disk.save_to(&path).unwrap();

        for (url, token) in [
            (Some("http://ntfy.sh/t"), None),
            (Some("https://127.0.0.1/t"), None),
            (Some("https://ntfy.sh/t"), Some("bad token")),
        ] {
            let reply = h.server.request(Request::NtfySet {
                url: url.map(Into::into),
                token: token.map(Into::into),
            });
            assert_eq!(reply["ok"], false, "{url:?} {token:?}");
        }
        let reply = h.server.request(Request::NtfySet {
            url: Some("https://ntfy.sh/perch-test".into()),
            token: Some("tk_secret".into()),
        });
        assert_eq!(reply, json!({"ok": true}));
        let (saved, _) = Config::load_from(&path).unwrap();
        assert_eq!(saved.scrollback, 999, "a hand edit was lost");
        assert_eq!(saved.notify.ntfy_token.as_deref(), Some("tk_secret"));
        assert_eq!(std::fs::metadata(&path).unwrap().mode() & 0o777, 0o600);

        let status = h.server.request(Request::NotifyStatus);
        assert_eq!(
            status["ntfy"],
            json!({"url": "https://ntfy.sh/perch-test", "token": true})
        );
        assert!(!status.to_string().contains("tk_secret"));

        // A new URL without a token keeps the token.
        h.server.request(Request::NtfySet {
            url: Some("https://ntfy.sh/perch-other".into()),
            token: None,
        });
        assert_eq!(h.server.cfg.notify.ntfy_token.as_deref(), Some("tk_secret"));

        let reply = h.server.request(Request::NotifyTest);
        assert_eq!(reply, json!({"ok": true, "push": 0, "ntfy": true}));
        wait_for("ntfy was posted", || lock(&sent).len() == 1);
        let out = lock(&sent)[0].clone();
        assert_eq!(
            (out.host.as_str(), out.path.as_str()),
            ("ntfy.sh", "/perch-other")
        );
        assert!(
            out.headers
                .contains(&("Authorization".into(), "Bearer tk_secret".into()))
        );
        assert!(out.headers.contains(&("Title".into(), "perch".into())));
        assert!(String::from_utf8_lossy(&out.body).contains("Test notification"));

        let reply = h.server.request(Request::NtfySet {
            url: None,
            token: None,
        });
        assert_eq!(reply, json!({"ok": true}));
        let (saved, _) = Config::load_from(&path).unwrap();
        assert!(saved.notify.ntfy_url.is_none() && saved.notify.ntfy_token.is_none());
        assert_eq!(
            h.server.request(Request::NotifyTest),
            json!({"ok": true, "push": 0, "ntfy": false})
        );
    }

    #[test]
    fn a_changed_ntfy_host_drops_the_kept_token() {
        let mut h = Harness::new("push-ntfy-host");
        let (post, _) = recorder(200);
        h.server.push = Push::open(&h.dir, "test").with_poster(post);
        h.server.request(Request::NtfySet {
            url: Some("https://ntfy.sh/a".into()),
            token: Some("tk_secret".into()),
        });
        h.server.request(Request::NtfySet {
            url: Some("https://ntfy.example.com/a".into()),
            token: None,
        });
        assert_eq!(h.server.cfg.notify.ntfy_token, None);
        let disk = std::fs::read_to_string(&h.server.config_file).unwrap();
        assert!(!disk.contains("tk_secret"));
    }

    #[test]
    fn revoking_a_device_drops_its_subscriptions() {
        let h = Harness::new("push-revoke");
        let push = Push::open(&h.dir, "test");
        let sub = |endpoint: &str, device: Option<&str>| Subscription {
            endpoint: endpoint.into(),
            p256dh: UA_PUBLIC.into(),
            auth: AUTH.into(),
            device: device.map(Into::into),
        };
        push.subscribe(sub("https://fcm.googleapis.com/fcm/send/a", Some("dev1")))
            .unwrap();
        push.subscribe(sub("https://fcm.googleapis.com/fcm/send/b", None))
            .unwrap();
        push.forget_device("dev1").unwrap();
        assert_eq!(push.count(), 1);
        let stored = std::fs::read_to_string(h.dir.join("push-test.json")).unwrap();
        assert!(stored.contains("/b") && !stored.contains("/a\""));
    }

    #[test]
    fn push_payload_fits_one_record_whatever_the_text() {
        for body in [
            "\u{1F600}".repeat(1000),
            "\u{1}".repeat(1000),
            "x".repeat(1000),
        ] {
            let payload = push_payload(&"t".repeat(120), &body, Some(7), "done");
            assert!(payload.len() <= MAX_PAYLOAD, "{}", payload.len());
            let value: Value = serde_json::from_str(&payload).unwrap();
            assert_eq!(value["pane"], 7);
        }
    }
}
