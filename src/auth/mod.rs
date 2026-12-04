//! Pairing, device credentials and request checks for the remote listener.

use std::collections::VecDeque;
use std::fs::{self, DirBuilder, Permissions};
use std::io::{self, Write};
use std::net::Ipv6Addr;
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, ensure};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;
use tempfile::NamedTempFile;

const CODE_ALPHABET: &[u8; 32] = b"ABCDEFGHJKLMNPQRSTUVWXYZ23456789";
const CODE_LENGTH: usize = 8;
const CODE_TTL: Duration = Duration::from_secs(5 * 60);
/// Wrong guesses that invalidate the outstanding code.
const MAX_CODE_MISSES: u32 = 5;
/// A brute-force backstop across codes. It only limits misses: a correct code
/// is always accepted.
const MAX_FAILURES: usize = 30;
const FAILURE_WINDOW: Duration = Duration::from_secs(60);
pub const ERR_RATE_LIMIT: &str = "pairing rate limit exceeded";
pub const ERR_BAD_CODE: &str = "invalid or expired pairing code";
pub const ERR_BURNED: &str =
    "pairing code invalidated after too many wrong attempts; issue a new one";
const TOKEN_BYTES: usize = 32;
const TOKEN_LENGTH: usize = 43;

// The public entry points are unused by the binary until step 7 wires the listener.
#[allow(dead_code)]
pub trait Clock {
    fn monotonic(&self) -> Instant;
    fn unix_seconds(&self) -> u64;
}

#[allow(dead_code)]
pub struct SystemClock;

impl Clock for SystemClock {
    fn monotonic(&self) -> Instant {
        Instant::now()
    }

    fn unix_seconds(&self) -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Scope {
    Full,
    View,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(dead_code)]
pub enum Access {
    Read,
    Input,
    Command,
}

impl Scope {
    /// Classify any request that can mutate daemon state as a command.
    #[allow(dead_code)]
    pub fn check(self, access: Access) -> Result<(), Reject> {
        if self == Self::Full || access == Access::Read {
            Ok(())
        } else {
            Err(Reject::InsufficientScope)
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Device {
    pub id: String,
    pub label: String,
    pub scope: Scope,
    /// Seconds since the Unix epoch.
    pub created: u64,
    /// Seconds since the Unix epoch, once the device has authenticated.
    pub last_used: Option<u64>,
}

#[derive(Clone, Serialize, Deserialize)]
struct StoredDevice {
    #[serde(flatten)]
    device: Device,
    token_hash: String,
}

#[derive(Clone, Default, Serialize, Deserialize)]
struct DeviceFile {
    devices: Vec<StoredDevice>,
}

struct Pairing {
    code: [u8; CODE_LENGTH],
    expires: Instant,
    scope: Scope,
    /// Wrong guesses while this code was outstanding.
    misses: u32,
}

/// A daemon-owned store. Route all operations for a file through a single instance.
#[allow(dead_code)]
pub struct PairingStore<C = SystemClock> {
    path: PathBuf,
    file: DeviceFile,
    clock: C,
    pending: Option<Pairing>,
    failures: VecDeque<Instant>,
}

impl PairingStore {
    #[allow(dead_code)]
    pub fn open(path: impl Into<PathBuf>) -> Result<Self> {
        Self::with_clock(path, SystemClock)
    }
}

#[allow(dead_code)]
impl<C: Clock> PairingStore<C> {
    pub fn with_clock(path: impl Into<PathBuf>, clock: C) -> Result<Self> {
        let path = path.into();
        let file: DeviceFile = match fs::read_to_string(&path) {
            Ok(content) => toml::from_str(&content).context("parse device file")?,
            Err(error) if error.kind() == io::ErrorKind::NotFound => DeviceFile::default(),
            Err(error) => return Err(error).context("read device file"),
        };
        ensure!(
            file.devices
                .iter()
                .all(|stored| valid_token(&stored.token_hash)),
            "invalid token hash in device file"
        );
        Ok(Self {
            path,
            file,
            clock,
            pending: None,
            failures: VecDeque::new(),
        })
    }

    /// Issue a new code, replacing any outstanding code. The issuer chooses the scope.
    pub fn issue(&mut self, scope: Scope) -> Result<String> {
        let code = random_bytes::<CODE_LENGTH>()?.map(|byte| CODE_ALPHABET[usize::from(byte & 31)]);
        self.pending = Some(Pairing {
            code,
            expires: self.clock.monotonic() + CODE_TTL,
            scope,
            misses: 0,
        });
        Ok(String::from_utf8(code.to_vec()).expect("pairing alphabet is ASCII"))
    }

    /// Drop the outstanding code, if any.
    pub fn cancel(&mut self) {
        self.pending = None;
    }

    /// Check a guess against the outstanding code, without using it up. Each
    /// code allows `MAX_CODE_MISSES` wrong guesses, then stays invalid until a
    /// new one is issued, so junk requests cost one reissue rather than
    /// locking pairing out. Without `burn`, wrong guesses only count against
    /// the rate limit, which never refuses the right code.
    fn check_code(&mut self, code: &str, burn: bool) -> Result<Scope> {
        let now = self.clock.monotonic();
        while self
            .failures
            .front()
            .is_some_and(|failure| now - *failure >= FAILURE_WINDOW)
        {
            self.failures.pop_front();
        }
        let live = self
            .pending
            .as_mut()
            .filter(|pairing| now < pairing.expires);
        let burned = live
            .as_ref()
            .is_some_and(|pairing| burn && pairing.misses >= MAX_CODE_MISSES);
        let matches = live
            .as_ref()
            .is_some_and(|pairing| bool::from(code.as_bytes().ct_eq(&pairing.code)));
        if burned {
            anyhow::bail!(ERR_BURNED);
        }
        let Some(pairing) = live.filter(|_| matches) else {
            if self.failures.len() >= MAX_FAILURES {
                anyhow::bail!(ERR_RATE_LIMIT);
            }
            self.failures.push_back(now);
            if let Some(pairing) = self
                .pending
                .as_mut()
                .filter(|pairing| burn && now < pairing.expires)
            {
                pairing.misses += 1;
                if pairing.misses >= MAX_CODE_MISSES {
                    anyhow::bail!(ERR_BURNED);
                }
            }
            anyhow::bail!(ERR_BAD_CODE);
        };
        Ok(pairing.scope)
    }

    /// Redeem the outstanding code for a new device and its token.
    pub fn redeem(&mut self, code: &str, label: &str) -> Result<String> {
        let scope = self.check_code(code, true)?;
        let (token, _) = self.mint(label, scope)?;
        self.pending = None;
        Ok(token)
    }

    /// Use the outstanding code up without creating a device yet: the OAuth
    /// flow of the remote connector (#39) mints one when the client comes back
    /// for its token. Wrong guesses don't burn the code: the consent page is
    /// public, and behind a proxy every peer looks the same, so burning would
    /// let anyone lock sign-in out. A 40-bit code with the global rate limit
    /// still holds against guessing.
    pub fn spend(&mut self, code: &str) -> Result<()> {
        self.check_code(code, false)?;
        self.pending = None;
        Ok(())
    }

    /// Store a new device and return its token, which is not kept.
    pub fn mint(&mut self, label: &str, scope: Scope) -> Result<(String, Device)> {
        let token = URL_SAFE_NO_PAD.encode(random_bytes::<TOKEN_BYTES>()?);
        let id = URL_SAFE_NO_PAD.encode(random_bytes::<16>()?);
        let device = Device {
            id,
            label: label.to_owned(),
            scope,
            created: self.clock.unix_seconds(),
            last_used: None,
        };
        let mut file = self.file.clone();
        file.devices.push(StoredDevice {
            device: device.clone(),
            token_hash: hash_token(&token),
        });
        self.replace_file(file)?;
        Ok((token, device))
    }

    /// Validate the token and persist `last_used`. A failed write rejects authentication.
    pub fn verify(&mut self, token: &str) -> Option<Device> {
        if !valid_token(token) {
            return None;
        }
        let hash = hash_token(token);
        let mut matched = None;
        for (index, stored) in self.file.devices.iter().enumerate() {
            if bool::from(hash.as_bytes().ct_eq(stored.token_hash.as_bytes())) {
                matched = Some(index);
            }
        }
        let index = matched?;
        let device = &self.file.devices[index].device;
        let timestamp = self.clock.unix_seconds().max(device.created);
        if device
            .last_used
            .is_none_or(|last_used| timestamp > last_used)
        {
            let mut file = self.file.clone();
            file.devices[index].device.last_used = Some(timestamp);
            self.replace_file(file).ok()?;
        }
        Some(self.file.devices[index].device.clone())
    }

    pub fn list(&self) -> impl Iterator<Item = &Device> {
        self.file.devices.iter().map(|stored| &stored.device)
    }

    /// An exact ID takes precedence. A shared label requires an ID to disambiguate.
    pub fn revoke(&mut self, id_or_label: &str) -> Result<bool> {
        let by_id = self.list().position(|device| device.id == id_or_label);
        let index = if let Some(index) = by_id {
            index
        } else {
            let mut matches = self
                .list()
                .enumerate()
                .filter(|(_, device)| device.label == id_or_label);
            let Some((index, _)) = matches.next() else {
                return Ok(false);
            };
            ensure!(
                matches.next().is_none(),
                "label is ambiguous; use a device ID"
            );
            index
        };

        let mut file = self.file.clone();
        file.devices.remove(index);
        self.replace_file(file)?;
        Ok(true)
    }
}

impl<C> PairingStore<C> {
    fn replace_file(&mut self, file: DeviceFile) -> Result<()> {
        let content = toml::to_string(&file).context("serialize device file")?;
        let parent = self
            .path
            .parent()
            .filter(|path| !path.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(parent)?;
        let mut tmp = NamedTempFile::new_in(parent)?;
        tmp.as_file()
            .set_permissions(Permissions::from_mode(0o600))?;
        tmp.write_all(content.as_bytes())?;
        tmp.as_file().sync_all()?;
        tmp.persist(&self.path).context("replace device file")?;
        self.file = file;
        Ok(())
    }
}

fn random_bytes<const N: usize>() -> Result<[u8; N]> {
    let mut bytes = [0; N];
    getrandom::fill(&mut bytes).context("get random bytes")?;
    Ok(bytes)
}

fn valid_token(token: &str) -> bool {
    token.len() == TOKEN_LENGTH
        && URL_SAFE_NO_PAD.decode_slice(token, &mut [0; TOKEN_BYTES]) == Ok(TOKEN_BYTES)
}

fn hash_token(token: &str) -> String {
    URL_SAFE_NO_PAD.encode(Sha256::digest(token.as_bytes()))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(dead_code)]
pub enum Reject {
    MissingOrInvalidToken,
    BadOrigin,
    BadHost,
    InsufficientScope,
}

impl Reject {
    #[allow(dead_code)]
    pub fn status(self) -> u16 {
        match self {
            Self::MissingOrInvalidToken => 401,
            Self::BadOrigin | Self::BadHost | Self::InsufficientScope => 403,
        }
    }
}

/// Validate a browser Origin before upgrading. An absent Origin fails here.
#[allow(dead_code)]
pub fn check_origin(
    origin: Option<&str>,
    own_origins: &[String],
    tauri_origins: &[String],
) -> Result<(), Reject> {
    let origin = origin.and_then(parse_origin).ok_or(Reject::BadOrigin)?;
    if own_origins
        .iter()
        .chain(tauri_origins)
        .filter_map(|allowed| parse_origin(allowed))
        .any(|allowed| origin == allowed)
    {
        Ok(())
    } else {
        Err(Reject::BadOrigin)
    }
}

/// Missing Origin is allowed only on the native-client path. Require a verified token
/// from the first `hello` before any other messages. Pass the device obtained by
/// verifying that token here. Cookie and Authorization credentials cannot substitute.
/// When Origin is present, callers must also authenticate the client separately.
#[allow(dead_code)]
pub fn check_hello_origin(
    origin: Option<&str>,
    own_origins: &[String],
    tauri_origins: &[String],
    verified_hello: Option<&Device>,
) -> Result<(), Reject> {
    match origin {
        Some(_) => check_origin(origin, own_origins, tauri_origins),
        None => verified_hello
            .map(|_| ())
            .ok_or(Reject::MissingOrInvalidToken),
    }
}

#[allow(dead_code)]
pub fn check_host(host: Option<&str>, allowlist: &[String]) -> Result<(), Reject> {
    let (host, port) = host.and_then(parse_authority).ok_or(Reject::BadHost)?;
    if allowlist
        .iter()
        .filter_map(|allowed| parse_authority(allowed))
        .any(|(allowed_host, allowed_port)| {
            host == allowed_host && host_ports_match(port, allowed_port)
        })
    {
        Ok(())
    } else {
        Err(Reject::BadHost)
    }
}

fn host_ports_match(port: Option<u16>, allowed: Option<u16>) -> bool {
    // Host has no scheme. An omitted port can be either HTTP or HTTPS's default.
    match (port, allowed) {
        (None, Some(80 | 443)) | (Some(80 | 443), None) => true,
        _ => port == allowed,
    }
}

fn parse_origin(origin: &str) -> Option<(String, String, Option<u16>)> {
    let (scheme, authority) = origin.split_once("://")?;
    let scheme = scheme.to_ascii_lowercase();
    let default_port = match scheme.as_str() {
        "http" => Some(80),
        "https" => Some(443),
        "tauri" => None,
        _ => return None,
    };
    let (host, port) = parse_authority(authority)?;
    Some((
        scheme,
        host,
        port.filter(|port| Some(*port) != default_port),
    ))
}

fn parse_authority(authority: &str) -> Option<(String, Option<u16>)> {
    let (host, port) = if let Some(ipv6) = authority.strip_prefix('[') {
        let (address, suffix) = ipv6.split_once(']')?;
        let address: Ipv6Addr = address.parse().ok()?;
        let port = if suffix.is_empty() {
            None
        } else {
            Some(suffix.strip_prefix(':')?)
        };
        (format!("[{address}]"), port)
    } else {
        let (host, port) = match authority.split_once(':') {
            Some((host, port)) => (host, Some(port)),
            None => (authority, None),
        };
        let valid_label = |label: &str| {
            !label.is_empty()
                && label.len() <= 63
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
        };
        let dns_name = host.strip_suffix('.').unwrap_or(host);
        if dns_name.len() > 253 || !dns_name.split('.').all(valid_label) {
            return None;
        }
        (host.to_ascii_lowercase(), port)
    };
    let port = match port {
        Some(port) if !port.is_empty() && port.bytes().all(|byte| byte.is_ascii_digit()) => {
            Some(port.parse().ok()?)
        }
        Some(_) => return None,
        None => None,
    };
    Some((host, port))
}

#[allow(dead_code)]
pub fn bearer_token(header: &str) -> Option<&str> {
    let (scheme, token) = header.trim_matches([' ', '\t']).split_once(' ')?;
    let token = token.trim_start_matches(' ');
    (scheme.eq_ignore_ascii_case("bearer") && valid_token(token)).then_some(token)
}

/// Read a named credential from Cookie. Set-Cookie must use HttpOnly and SameSite=Strict.
#[allow(dead_code)]
pub fn cookie_token<'a>(header: &'a str, name: &str) -> Option<&'a str> {
    let mut token = None;
    for (key, value) in header
        .split(';')
        .filter_map(|pair| pair.trim_matches([' ', '\t']).split_once('='))
    {
        if key == name && token.replace(value).is_some() {
            return None;
        }
    }
    token.filter(|value| valid_token(value))
}

/// Read credentials from headers. Authorization takes precedence over Cookie.
#[allow(dead_code)]
pub fn request_token<'a>(
    authorization: Option<&'a str>,
    cookie: Option<&'a str>,
    cookie_name: &str,
) -> Option<&'a str> {
    match authorization {
        Some(header) => bearer_token(header),
        None => cookie.and_then(|header| cookie_token(header, cookie_name)),
    }
}

#[cfg(test)]
mod tests;
