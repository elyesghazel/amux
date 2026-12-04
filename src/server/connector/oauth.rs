//! The OAuth the connector offers: discovery documents, open client
//! registration, and the authorization code flow with PKCE.
//!
//! Registration is open (clients register themselves), so a client id proves
//! nothing and nothing is stored for it: it only carries the client's name and
//! redirect URIs. What protects the flow is that a redirect may only go to an
//! allowed host over https, that signing in takes a one-time code the person
//! gets on the daemon's host, and PKCE.

use std::time::{Duration, Instant};

use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;

use crate::auth::{self, Scope};

use super::http::{Request, Response, encode, form};
use super::{Connector, MAX_CLIENTS};

/// Hosts a sign-in may return to, besides `[connector] redirect_hosts`.
pub const REDIRECT_HOSTS: [&str; 3] = ["claude.ai", "claude.com", "chatgpt.com"];
const MAX_REDIRECTS: usize = 5;
const MAX_URI: usize = 512;
const MAX_STATE: usize = 1024;
const MAX_NAME: usize = 48;
const MAX_CLIENT_ID: usize = 4096;
/// An authorization code must be exchanged within this.
const GRANT_TTL: Duration = Duration::from_secs(60);
const MAX_GRANTS: usize = 8;

#[derive(Serialize, Deserialize)]
struct Client {
    n: String,
    r: Vec<String>,
}

struct Grant {
    code: [u8; 32],
    client_id: String,
    redirect_uri: String,
    challenge: String,
    label: String,
    expires: Instant,
}

/// Approved sign-ins waiting for their client to fetch the token.
#[derive(Default)]
pub struct Grants(Vec<Grant>);

impl Grants {
    pub fn clear(&mut self) {
        self.0.clear();
    }

    fn add(&mut self, grant: Grant) {
        let now = Instant::now();
        self.0.retain(|g| g.expires > now);
        if self.0.len() >= MAX_GRANTS {
            self.0.remove(0);
        }
        self.0.push(grant);
    }

    /// Take the grant of `code`: it works once, whatever comes next.
    fn take(&mut self, code: &str) -> Option<Grant> {
        let hash: [u8; 32] = Sha256::digest(code.as_bytes()).into();
        let at = self
            .0
            .iter()
            .position(|g| bool::from(g.code.ct_eq(&hash)))?;
        let grant = self.0.remove(at);
        (grant.expires > Instant::now()).then_some(grant)
    }
}

/// A name a stranger chose, made safe to show: printable ASCII, short.
fn client_name(name: &str) -> String {
    let name: String = name
        .chars()
        .filter(|c| c.is_ascii_graphic() || *c == ' ')
        .take(MAX_NAME)
        .collect();
    match name.trim() {
        "" => "client".into(),
        name => name.into(),
    }
}

/// The host of a redirect URI a sign-in may return to, parsed strictly: no
/// user info, fragment, backslash or anything a browser reads differently.
fn redirect_host<'a>(uri: &'a str, allowed: &[String]) -> Option<&'a str> {
    if uri.len() > MAX_URI
        || !uri.bytes().all(|b| b.is_ascii_graphic())
        || uri.contains(['\\', '#', '"', '\'', '<', '>', ';', ','])
    {
        return None;
    }
    let (https, rest) = match uri.strip_prefix("https://") {
        Some(rest) => (true, rest),
        None => (false, uri.strip_prefix("http://")?),
    };
    let authority = &rest[..rest.find(['/', '?']).unwrap_or(rest.len())];
    let (host, port) = match authority.rsplit_once(':') {
        Some((host, port)) => (host, Some(port)),
        None => (authority, None),
    };
    if port.is_some_and(|p| p.parse::<u16>().is_err() || !p.bytes().all(|b| b.is_ascii_digit()))
        || !host
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'.' || b == b'-')
        || !allowed.iter().any(|a| a == host)
    {
        return None;
    }
    // The built-in hosts are large shared sites: only their connector
    // callbacks, so an open redirect elsewhere on them can't carry a code off.
    let path = &rest[authority.len()..];
    let path = &path[..path.find('?').unwrap_or(path.len())];
    let callback = match host {
        "claude.ai" | "claude.com" => path == "/api/mcp/auth_callback",
        "chatgpt.com" => {
            path == "/connector_platform_oauth_redirect"
                || (path.starts_with("/aip/") && path.ends_with("/oauth/callback"))
        }
        _ => true,
    };
    let loopback = host == "localhost" || host == "127.0.0.1";
    (callback && (https || loopback)).then_some(host)
}

fn client_of(id: &str) -> Option<Client> {
    if id.len() > MAX_CLIENT_ID {
        return None;
    }
    serde_json::from_slice(&URL_SAFE_NO_PAD.decode(id).ok()?).ok()
}

/// What an authorization request asks for, checked.
struct Authorize {
    client_id: String,
    name: String,
    redirect_uri: String,
    host: String,
    state: Option<String>,
    challenge: String,
}

fn oauth_error(status: u16, error: &str, description: &str) -> Response {
    Response::json(
        status,
        &json!({ "error": error, "error_description": description }),
    )
}

fn escape(text: &str) -> String {
    let mut out = String::new();
    for c in text.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            c => out.push(c),
        }
    }
    out
}

/// A page of the sign-in flow. `redirect` is where its form may end up, which
/// browsers check against `form-action`.
fn page(status: u16, redirect: Option<&str>, body: &str) -> Response {
    let html = format!(
        "<!doctype html><html lang=\"en\"><head><meta charset=\"utf-8\">\
         <meta name=\"viewport\" content=\"width=device-width,initial-scale=1\">\
         <title>Connect to perch</title><style>\
         body{{background:#111112;color:#ededed;font:15px/1.5 system-ui,sans-serif;margin:0;padding:24px}}\
         main{{max-width:420px;margin:8vh auto}}h1{{font-size:20px}}\
         p{{color:#b4b4b8}}b{{color:#ededed;overflow-wrap:anywhere}}\
         input[type=text]{{box-sizing:border-box;width:100%;padding:10px;border-radius:8px;\
         border:1px solid #333338;background:#19191b;color:#ededed;font:18px ui-monospace,monospace;\
         letter-spacing:.15em;text-transform:uppercase}}\
         button{{margin-top:12px;width:100%;padding:10px;border-radius:8px;border:0;\
         background:#e0b056;color:#111112;font-weight:600;font-size:15px}}\
         .error{{color:#e5867a}}</style></head><body><main>{body}</main></body></html>"
    );
    let target = redirect.map(|r| format!(" {r}")).unwrap_or_default();
    Response::html(status, html)
        .with(&format!(
            "Content-Security-Policy: default-src 'none'; style-src 'unsafe-inline'; \
             form-action 'self'{target}; frame-ancestors 'none'; base-uri 'none'"
        ))
        .with("X-Frame-Options: DENY")
        .with("Referrer-Policy: same-origin")
}

fn consent_page(status: u16, ask: &Authorize, error: Option<&str>) -> Response {
    let hidden = |name: &str, value: &str| {
        format!(
            "<input type=\"hidden\" name=\"{name}\" value=\"{}\">",
            escape(value)
        )
    };
    let mut fields = [
        hidden("response_type", "code"),
        hidden("client_id", &ask.client_id),
        hidden("redirect_uri", &ask.redirect_uri),
        hidden("code_challenge", &ask.challenge),
        hidden("code_challenge_method", "S256"),
    ]
    .concat();
    if let Some(state) = &ask.state {
        fields.push_str(&hidden("state", state));
    }
    let error = error
        .map(|e| format!("<p class=\"error\" role=\"alert\">{}</p>", escape(e)))
        .unwrap_or_default();
    let body = format!(
        "<h1>Connect to perch</h1><p>A client calling itself <b>{}</b> wants to hand tasks to \
         this perch and read how they are doing. It returns to <b>{}</b>.</p>\
         <p>Continue only if you just added this connector yourself. Then run \
         <b>perch connector link</b> on the machine perch runs on and enter the code.</p>{error}\
         <form method=\"post\" action=\"/oauth/authorize\">{fields}\
         <label for=\"code\">One-time code</label>\
         <input id=\"code\" type=\"text\" name=\"pairing_code\" maxlength=\"16\" \
         autocomplete=\"off\" autocapitalize=\"characters\" required autofocus>\
         <button type=\"submit\">Connect</button></form>",
        escape(&ask.name),
        escape(&ask.redirect_uri),
    );
    // The origin the form's redirect goes to.
    let scheme = ask.redirect_uri.split("://").next().unwrap_or("https");
    let rest = &ask.redirect_uri[scheme.len() + 3..];
    let authority = &rest[..rest.find(['/', '?']).unwrap_or(rest.len())];
    page(status, Some(&format!("{scheme}://{authority}")), &body)
}

fn refused_page(why: &str) -> Response {
    page(
        400,
        None,
        &format!(
            "<h1>Can't connect</h1><p class=\"error\">{}</p>",
            escape(why)
        ),
    )
}

impl Connector {
    pub(super) fn resource_metadata(&self) -> Response {
        Response::json(
            200,
            &json!({
                "resource": self.url(),
                "authorization_servers": [self.origin],
                "bearer_methods_supported": ["header"],
                "resource_name": "perch",
            }),
        )
    }

    pub(super) fn server_metadata(&self) -> Response {
        let at = |path: &str| format!("{}{path}", self.origin);
        Response::json(
            200,
            &json!({
                "issuer": self.origin,
                "authorization_endpoint": at("/oauth/authorize"),
                "token_endpoint": at("/oauth/token"),
                "registration_endpoint": at("/oauth/register"),
                "response_types_supported": ["code"],
                "grant_types_supported": ["authorization_code"],
                "code_challenge_methods_supported": ["S256"],
                "token_endpoint_auth_methods_supported": ["none"],
                "authorization_response_iss_parameter_supported": true,
            }),
        )
    }

    pub(super) fn register(&self, request: &Request) -> Response {
        let invalid = |why: &str| oauth_error(400, "invalid_client_metadata", why);
        let Ok(body) = serde_json::from_slice::<Value>(&request.body) else {
            return invalid("expected a JSON body");
        };
        let Some(uris) = body["redirect_uris"]
            .as_array()
            .filter(|u| (1..=MAX_REDIRECTS).contains(&u.len()))
        else {
            return invalid("redirect_uris: give 1 to 5");
        };
        let mut redirects = Vec::new();
        for uri in uris {
            match uri
                .as_str()
                .filter(|u| redirect_host(u, &self.redirect_hosts).is_some())
            {
                Some(uri) => redirects.push(uri.to_string()),
                None => {
                    return oauth_error(
                        400,
                        "invalid_redirect_uri",
                        "a redirect URI is not https on an allowed host ([connector] \
                         redirect_hosts)",
                    );
                }
            }
        }
        let client = Client {
            n: client_name(body["client_name"].as_str().unwrap_or("")),
            r: redirects,
        };
        let id = URL_SAFE_NO_PAD.encode(serde_json::to_vec(&client).unwrap_or_default());
        if id.len() > MAX_CLIENT_ID {
            return invalid("redirect URIs are too long together");
        }
        Response::json(
            201,
            &json!({
                "client_id": id,
                "client_name": client.n,
                "redirect_uris": client.r,
                "token_endpoint_auth_method": "none",
                "grant_types": ["authorization_code"],
                "response_types": ["code"],
            }),
        )
    }

    /// Check an authorization request. A bad one never redirects: the URI may
    /// be what is wrong with it.
    fn authorize(&self, fields: &[(String, String)]) -> Result<Authorize, Response> {
        let get = |name: &str| {
            fields
                .iter()
                .find(|(n, _)| n == name)
                .map(|(_, v)| v.as_str())
        };
        let client_id = get("client_id").unwrap_or("");
        let client = client_of(client_id).ok_or_else(|| refused_page("unknown client"))?;
        let redirect_uri = get("redirect_uri").unwrap_or("");
        let host = redirect_host(redirect_uri, &self.redirect_hosts)
            .filter(|_| client.r.iter().any(|r| r == redirect_uri))
            .ok_or_else(|| refused_page("the return address is not allowed"))?;
        if get("response_type") != Some("code") {
            return Err(refused_page("only the code flow is offered"));
        }
        let challenge = get("code_challenge").unwrap_or("");
        if get("code_challenge_method") != Some("S256")
            || challenge.len() != 43
            || !challenge
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        {
            return Err(refused_page("the client did not send an S256 challenge"));
        }
        if let Some(resource) = get("resource")
            && resource.trim_end_matches('/') != self.url()
            && resource.trim_end_matches('/') != self.origin
        {
            return Err(refused_page("the sign-in is meant for another server"));
        }
        let state = get("state");
        if state.is_some_and(|s| s.len() > MAX_STATE) {
            return Err(refused_page("state is too long"));
        }
        Ok(Authorize {
            client_id: client_id.to_string(),
            name: client_name(&client.n),
            redirect_uri: redirect_uri.to_string(),
            host: host.to_string(),
            state: state.map(str::to_string),
            challenge: challenge.to_string(),
        })
    }

    pub(super) fn consent(&self, request: &Request) -> Response {
        let Some(fields) = form(&request.query) else {
            return refused_page("malformed request");
        };
        match self.authorize(&fields) {
            Ok(ask) => consent_page(200, &ask, None),
            Err(response) => response,
        }
    }

    pub(super) fn approve(&self, request: &Request) -> Response {
        // A browser always names the origin of a form it posts.
        if request.header("origin").is_none() {
            return Response::error(403, "origin not allowed");
        }
        let fields = std::str::from_utf8(&request.body)
            .ok()
            .filter(|_| request.media_type() == "application/x-www-form-urlencoded")
            .and_then(form);
        let Some(fields) = fields else {
            return refused_page("malformed request");
        };
        let ask = match self.authorize(&fields) {
            Ok(ask) => ask,
            Err(response) => return response,
        };
        let typed: String = fields
            .iter()
            .find(|(n, _)| n == "pairing_code")
            .map(|(_, v)| v.as_str())
            .unwrap_or("")
            .chars()
            .filter(|c| !c.is_whitespace() && *c != '-')
            .map(|c| c.to_ascii_uppercase())
            .collect();
        let mut bytes = [0u8; 32];
        if getrandom::fill(&mut bytes).is_err() {
            return Response::error(500, "no randomness");
        }
        let code = URL_SAFE_NO_PAD.encode(bytes);
        {
            let mut state = self.state();
            if let Err(error) = state.store.spend(&typed) {
                let why = error.to_string();
                let status = if why == auth::ERR_RATE_LIMIT {
                    429
                } else {
                    401
                };
                return consent_page(status, &ask, Some(&why));
            }
            state.grants.add(Grant {
                code: Sha256::digest(code.as_bytes()).into(),
                client_id: ask.client_id.clone(),
                redirect_uri: ask.redirect_uri.clone(),
                challenge: ask.challenge.clone(),
                label: format!("{} ({})", ask.name, ask.host),
                expires: Instant::now() + GRANT_TTL,
            });
        }
        let mut target = ask.redirect_uri.clone();
        target.push(if target.contains('?') { '&' } else { '?' });
        target.push_str(&format!("code={code}&iss={}", encode(&self.origin)));
        if let Some(state) = &ask.state {
            target.push_str(&format!("&state={}", encode(state)));
        }
        Response::html(302, String::new())
            .with(&format!("Location: {target}"))
            .with("Referrer-Policy: no-referrer")
    }

    pub(super) fn token(&self, request: &Request) -> Response {
        let fields = std::str::from_utf8(&request.body)
            .ok()
            .filter(|_| request.media_type() == "application/x-www-form-urlencoded")
            .and_then(form);
        let Some(fields) = fields else {
            return oauth_error(400, "invalid_request", "expected a form body");
        };
        let get = |name: &str| {
            fields
                .iter()
                .find(|(n, _)| n == name)
                .map(|(_, v)| v.as_str())
                .unwrap_or("")
        };
        if get("grant_type") != "authorization_code" {
            return oauth_error(400, "unsupported_grant_type", "use authorization_code");
        }
        let mut state = self.state();
        let refused = || oauth_error(400, "invalid_grant", "the code is not valid");
        let Some(grant) = state.grants.take(get("code")) else {
            return refused();
        };
        let verifier = get("code_verifier");
        let proof = URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()));
        if !(43..=128).contains(&verifier.len())
            || !bool::from(proof.as_bytes().ct_eq(grant.challenge.as_bytes()))
            || get("client_id") != grant.client_id
            || get("redirect_uri") != grant.redirect_uri
        {
            return refused();
        }
        if state.store.list().count() >= MAX_CLIENTS {
            return oauth_error(400, "invalid_grant", "too many connected clients");
        }
        match state.store.mint(&grant.label, Scope::Full) {
            Ok((token, _)) => Response::json(
                200,
                &json!({ "access_token": token, "token_type": "Bearer" }),
            ),
            Err(_) => Response::error(500, "could not store the client"),
        }
    }
}
