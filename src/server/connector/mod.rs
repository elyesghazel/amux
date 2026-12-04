//! The remote connector (#39): an MCP server over HTTP, so Claude web or
//! ChatGPT can hand tasks to perch and ask how they are doing.
//!
//! It has its own loopback listener (`[connector] listen`, off when unset),
//! so what the user puts on the public internet in front of it reaches only
//! this: never the web client, pairing, the WebSocket or files. Clients sign
//! in with OAuth (authorization code with PKCE); the person approves by typing
//! a one-time code from `perch connector link`. Tokens live in their own store
//! and are no device tokens.
//!
//! A connected client can only hand text to a watcher of the source
//! "remote tasks" and read the state of what it handed over itself. Folder,
//! agent, limits and prompt template are the watcher's, and every task waits
//! for approval in the inbox.

mod http;
mod oauth;
mod rpc;
#[cfg(test)]
mod tests;

use std::io::Read;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};

use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};

use crate::auth::{self, PairingStore, Scope};
use crate::config::ConnectorConfig;

pub use http::{Request, Response};
pub use rpc::{Call, Tool};

/// The most connected clients.
const MAX_CLIENTS: usize = 16;

/// The client store, next to the device store.
pub fn store_path(devices: &Path, env: &str) -> PathBuf {
    devices.with_file_name(format!("connectors-{env}.toml"))
}

/// Where the connector listens: a loopback address only.
pub fn parse_listen(value: &str) -> Result<SocketAddr> {
    let addr: SocketAddr = value.trim().parse().with_context(|| {
        format!("[connector] listen = \"{value}\": use an IP and port like \"127.0.0.1:7879\"")
    })?;
    ensure!(
        addr.ip().is_loopback(),
        "refusing to listen on {addr}: [connector] listen must be a loopback address; put a \
         TLS proxy or `tailscale funnel` in front of it"
    );
    Ok(addr)
}

struct State {
    store: PairingStore,
    grants: oauth::Grants,
}

pub struct Connector {
    /// The public origin clients use, e.g. `https://perch.example`.
    origin: String,
    /// `Host` values accepted: the public one and the listener's own.
    hosts: Vec<String>,
    redirect_hosts: Vec<String>,
    state: Mutex<State>,
}

impl Connector {
    pub fn open(cfg: &ConnectorConfig, listener: SocketAddr, store: &Path) -> Result<Self> {
        let url = cfg.public_url.as_deref().context(
            "[connector] public_url is not set: give the https URL clients reach it under",
        )?;
        let (origin, authority) = public_origin(url)?;
        let mut redirect_hosts: Vec<String> = oauth::REDIRECT_HOSTS.map(str::to_string).to_vec();
        redirect_hosts.extend(cfg.redirect_hosts.iter().map(|h| h.to_ascii_lowercase()));
        Ok(Self {
            origin,
            hosts: vec![
                authority,
                listener.to_string(),
                format!("localhost:{}", listener.port()),
            ],
            redirect_hosts,
            state: Mutex::new(State {
                store: PairingStore::open(store)?,
                grants: oauth::Grants::default(),
            }),
        })
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// The URL to enter in the client.
    pub fn url(&self) -> String {
        format!("{}/mcp", self.origin)
    }

    /// A one-time code that lets one client sign in.
    pub fn link(&self) -> Result<Value> {
        let mut state = self.state();
        ensure!(
            state.store.list().count() < MAX_CLIENTS,
            "{MAX_CLIENTS} clients are connected; revoke one first"
        );
        let code = state.store.issue(Scope::Full)?;
        Ok(json!({ "code": code, "url": self.url() }))
    }

    pub fn list(&self) -> Value {
        json!(self.state().store.list().collect::<Vec<_>>())
    }

    /// Revoke a client by id or label. Its id, None when there is none.
    pub fn revoke(&self, key: &str) -> Result<Option<String>> {
        let mut state = self.state();
        // A sign-in that has not fetched its token yet goes too.
        state.grants.clear();
        let id = state
            .store
            .list()
            .find(|c| c.id == key)
            .or_else(|| state.store.list().find(|c| c.label == key))
            .map(|c| c.id.clone());
        let Some(id) = id else {
            return Ok(None);
        };
        Ok(state.store.revoke(&id)?.then_some(id))
    }

    /// Read one request from `stream`. Errors are the response to send.
    pub fn read(stream: impl Read) -> Result<Request, Response> {
        http::read(stream)
    }

    /// Answer one request. `tool` runs a tool call of an authenticated client
    /// on the daemon.
    pub fn handle(&self, request: &Request, tool: Tool<'_>) -> Response {
        if auth::check_host(request.header("host"), &self.hosts).is_err() {
            return Response::error(403, "host not allowed");
        }
        // Clients call from servers, without an `Origin`; the only page that
        // posts here is our own consent page.
        if let Some(origin) = request.header("origin")
            && auth::check_origin(Some(origin), std::slice::from_ref(&self.origin), &[]).is_err()
        {
            return Response::error(403, "origin not allowed");
        }
        match (request.method.as_str(), request.path.as_str()) {
            ("GET", "/.well-known/oauth-protected-resource")
            | ("GET", "/.well-known/oauth-protected-resource/mcp") => self.resource_metadata(),
            ("GET", "/.well-known/oauth-authorization-server") => self.server_metadata(),
            ("POST", "/oauth/register") => self.register(request),
            ("GET", "/oauth/authorize") => self.consent(request),
            ("POST", "/oauth/authorize") => self.approve(request),
            ("POST", "/oauth/token") => self.token(request),
            (method, "/mcp") => {
                let Some(client) = request
                    .header("authorization")
                    .and_then(auth::bearer_token)
                    .and_then(|token| self.state().store.verify(token))
                else {
                    return self.unauthorized();
                };
                match method {
                    "POST" => rpc::serve(request, &client, tool),
                    // No server-sent stream and no sessions to end.
                    _ => Response::error(405, "use POST").with("Allow: POST"),
                }
            }
            _ => Response::error(404, "not found"),
        }
    }

    fn unauthorized(&self) -> Response {
        Response::error(401, "sign in first").with(&format!(
            "WWW-Authenticate: Bearer resource_metadata=\"{}/.well-known/oauth-protected-resource\"",
            self.origin
        ))
    }
}

/// `https://host[:port]`, or plain http for this machine only, without a path.
fn public_origin(url: &str) -> Result<(String, String)> {
    let url = url.trim().trim_end_matches('/');
    let (scheme, authority) = url
        .split_once("://")
        .with_context(|| format!("[connector] public_url \"{url}\" needs https://"))?;
    let local = ["127.0.0.1", "localhost", "[::1]"]
        .iter()
        .any(|h| authority == *h || authority.starts_with(&format!("{h}:")));
    ensure!(
        scheme == "https" || (scheme == "http" && local),
        "[connector] public_url \"{url}\" must be https"
    );
    ensure!(
        auth::check_host(Some(authority), &[authority.to_string()]).is_ok(),
        "[connector] public_url \"{url}\" must be https://host[:port] without a path"
    );
    let authority = authority.to_ascii_lowercase();
    Ok((format!("{scheme}://{authority}"), authority))
}
