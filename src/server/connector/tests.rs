use std::cell::RefCell;

use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use super::http::{Request, Response, encode};
use super::*;

const ORIGIN: &str = "https://perch.example";
const CALLBACK: &str = "https://claude.ai/api/mcp/auth_callback";
const VERIFIER: &str = "a-verifier-that-is-long-enough-for-pkce-0123456789";

fn connector() -> (tempfile::TempDir, Connector) {
    let dir = tempfile::tempdir().unwrap();
    let cfg = ConnectorConfig {
        listen: Some("127.0.0.1:7879".into()),
        public_url: Some(format!("{ORIGIN}/")),
        redirect_hosts: vec![],
    };
    let store = store_path(&dir.path().join("devices-x.toml"), "x");
    let c = Connector::open(&cfg, "127.0.0.1:7879".parse().unwrap(), &store).unwrap();
    (dir, c)
}

fn request(method: &str, target: &str, headers: &[(&str, &str)], body: &str) -> Request {
    let (path, query) = target.split_once('?').unwrap_or((target, ""));
    let mut all = vec![("host".to_string(), "perch.example".to_string())];
    for (n, v) in headers {
        all.retain(|(name, _)| name != n);
        all.push((n.to_string(), v.to_string()));
    }
    Request {
        method: method.into(),
        path: path.into(),
        query: query.into(),
        headers: all,
        body: body.as_bytes().to_vec(),
    }
}

fn no_tool(_: Call) -> Result<Value, String> {
    panic!("no tool call expected")
}

fn send(c: &Connector, r: Request) -> Response {
    c.handle(&r, &no_tool)
}

fn body(r: &Response) -> Value {
    serde_json::from_str(&r.body).unwrap_or(Value::Null)
}

fn header<'a>(r: &'a Response, name: &str) -> Option<&'a str> {
    r.headers
        .iter()
        .find_map(|h| h.strip_prefix(name)?.strip_prefix(": "))
}

fn register(c: &Connector, uris: Value) -> Response {
    let reg = json!({ "client_name": "Claude", "redirect_uris": uris }).to_string();
    send(
        c,
        request(
            "POST",
            "/oauth/register",
            &[("content-type", "application/json")],
            &reg,
        ),
    )
}

fn challenge(verifier: &str) -> String {
    URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()))
}

fn approve_form(client_id: &str, code: &str) -> String {
    format!(
        "response_type=code&client_id={}&redirect_uri={}&code_challenge={}&\
         code_challenge_method=S256&state=s1&pairing_code={code}",
        encode(client_id),
        encode(CALLBACK),
        challenge(VERIFIER)
    )
}

fn approve(c: &Connector, client_id: &str, code: &str, origin: Option<&str>) -> Response {
    let mut headers = vec![("content-type", "application/x-www-form-urlencoded")];
    if let Some(origin) = origin {
        headers.push(("origin", origin));
    }
    send(
        c,
        request(
            "POST",
            "/oauth/authorize",
            &headers,
            &approve_form(client_id, code),
        ),
    )
}

/// The `code` a redirect hands back.
fn grant_code(r: &Response) -> String {
    assert_eq!(r.status, 302, "{}", r.body);
    let location = header(r, "Location").unwrap();
    assert!(location.starts_with(CALLBACK), "{location}");
    assert!(location.contains("&state=s1"), "{location}");
    let code = location.split("code=").nth(1).unwrap();
    code.split('&').next().unwrap().to_string()
}

fn token(c: &Connector, client_id: &str, code: &str, verifier: &str) -> Response {
    let form = format!(
        "grant_type=authorization_code&code={code}&code_verifier={verifier}&client_id={}&\
         redirect_uri={}",
        encode(client_id),
        encode(CALLBACK)
    );
    send(
        c,
        request(
            "POST",
            "/oauth/token",
            &[("content-type", "application/x-www-form-urlencoded")],
            &form,
        ),
    )
}

fn link_code(c: &Connector) -> String {
    c.link().unwrap()["code"].as_str().unwrap().to_string()
}

/// Sign in a client and return its access token.
fn sign_in(c: &Connector, client_id: &str) -> String {
    let code = link_code(c);
    let grant = grant_code(&approve(c, client_id, &code, Some(ORIGIN)));
    let r = token(c, client_id, &grant, VERIFIER);
    assert_eq!(r.status, 200, "{}", r.body);
    body(&r)["access_token"].as_str().unwrap().to_string()
}

fn mcp(c: &Connector, token: &str, message: Value, tool: Tool<'_>) -> Response {
    let auth = format!("Bearer {token}");
    let r = request(
        "POST",
        "/mcp",
        &[
            ("content-type", "application/json"),
            ("authorization", &auth),
        ],
        &message.to_string(),
    );
    c.handle(&r, tool)
}

#[test]
fn discovery_and_an_unauthenticated_call_point_at_the_sign_in() {
    let (_dir, c) = connector();
    let r = send(
        &c,
        request("GET", "/.well-known/oauth-protected-resource", &[], ""),
    );
    assert_eq!(body(&r)["resource"], format!("{ORIGIN}/mcp"));
    let r = send(
        &c,
        request("GET", "/.well-known/oauth-authorization-server", &[], ""),
    );
    assert_eq!(
        body(&r)["code_challenge_methods_supported"],
        json!(["S256"])
    );
    let r = send(
        &c,
        request(
            "POST",
            "/mcp",
            &[("content-type", "application/json")],
            "{}",
        ),
    );
    assert_eq!(r.status, 401);
    assert!(
        header(&r, "WWW-Authenticate")
            .unwrap()
            .contains("resource_metadata")
    );
    // Hosts that aren't ours are refused before anything else.
    let r = send(
        &c,
        request(
            "GET",
            "/.well-known/oauth-authorization-server",
            &[("host", "evil.example")],
            "",
        ),
    );
    assert_eq!(r.status, 403);
}

#[test]
fn only_allowed_https_redirects_register() {
    let (_dir, c) = connector();
    assert_eq!(register(&c, json!([CALLBACK])).status, 201);
    for bad in [
        "https://evil.example/cb",
        "http://claude.ai/cb",
        "https://claude.ai.evil.example/cb",
        "https://evil.example@claude.ai/cb",
        "https://claude.ai/cb#x",
        "javascript:alert(1)",
        // Only the connector callbacks of the built-in hosts.
        "https://claude.ai/login?next=x",
        "https://claude.ai/api/mcp/auth_callback/../x",
        "https://chatgpt.com/share/x",
    ] {
        assert_eq!(register(&c, json!([bad])).status, 400, "{bad}");
    }
    assert_eq!(register(&c, json!([])).status, 400);
    for good in [
        "https://claude.com/api/mcp/auth_callback",
        "https://chatgpt.com/connector_platform_oauth_redirect",
        "https://chatgpt.com/aip/g-abc/oauth/callback",
    ] {
        assert_eq!(register(&c, json!([good])).status, 201, "{good}");
    }
}

#[test]
fn the_full_sign_in_flow_and_its_refusals() {
    let (_dir, c) = connector();
    let client_id = body(&register(&c, json!([CALLBACK])))["client_id"]
        .as_str()
        .unwrap()
        .to_string();
    let consent = send(
        &c,
        request(
            "GET",
            &format!("/oauth/authorize?{}", approve_form(&client_id, "")),
            &[],
            "",
        ),
    );
    assert_eq!(consent.status, 200);
    assert!(consent.body.contains("perch connector link"));
    assert!(
        header(&consent, "Content-Security-Policy")
            .unwrap()
            .contains("frame-ancestors 'none'")
    );

    let code = link_code(&c);
    // The approval form only posts from our own page.
    assert_eq!(approve(&c, &client_id, &code, None).status, 403);
    assert_eq!(
        approve(&c, &client_id, &code, Some("https://evil.example")).status,
        403
    );
    // A wrong code is refused.
    assert_eq!(
        approve(&c, &client_id, "WRONGCODE", Some(ORIGIN)).status,
        401
    );
    let grant = grant_code(&approve(&c, &client_id, &code, Some(ORIGIN)));
    // The pairing code is used up.
    assert_eq!(approve(&c, &client_id, &code, Some(ORIGIN)).status, 401);
    // A wrong verifier spends the grant: it can't be retried.
    let other = "another-verifier-that-is-long-enough-for-pkce-0123";
    assert_eq!(
        body(&token(&c, &client_id, &grant, other))["error"],
        "invalid_grant"
    );
    assert_eq!(
        body(&token(&c, &client_id, &grant, VERIFIER))["error"],
        "invalid_grant"
    );

    let access = sign_in(&c, &client_id);
    let listed = c.list();
    assert_eq!(listed.as_array().unwrap().len(), 1);
    assert!(listed[0]["label"].as_str().unwrap().contains("claude.ai"));
    // A grant is good once.
    let code = link_code(&c);
    let grant = grant_code(&approve(&c, &client_id, &code, Some(ORIGIN)));
    assert_eq!(token(&c, &client_id, &grant, VERIFIER).status, 200);
    assert_eq!(token(&c, &client_id, &grant, VERIFIER).status, 400);

    // A signed-in call reaches the daemon with the client's id.
    let seen = RefCell::new(None);
    let tool = |call: Call| {
        *seen.borrow_mut() = Some(call.client.clone());
        Ok(json!({"targets": ["inbox"]}))
    };
    let init = mcp(
        &c,
        &access,
        json!({"jsonrpc": "2.0", "id": 1, "method": "initialize",
        "params": {"protocolVersion": "2025-06-18"}}),
        &tool,
    );
    assert_eq!(body(&init)["result"]["protocolVersion"], "2025-06-18");
    let call = mcp(
        &c,
        &access,
        json!({"jsonrpc": "2.0", "id": 2, "method": "tools/call",
        "params": {"name": "list_targets", "arguments": {}}}),
        &tool,
    );
    assert!(
        body(&call)["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("inbox")
    );
    assert_eq!(
        seen.borrow().as_deref(),
        Some(listed[0]["id"].as_str().unwrap())
    );
    let unknown = mcp(
        &c,
        &access,
        json!({"jsonrpc": "2.0", "id": 3, "method": "tools/call",
        "params": {"name": "rm_rf", "arguments": {}}}),
        &tool,
    );
    assert_eq!(body(&unknown)["error"]["code"], -32602);

    // Revoked, the token is dead.
    let id = listed[0]["id"].as_str().unwrap();
    assert_eq!(c.revoke(id).unwrap().as_deref(), Some(id));
    let r = mcp(
        &c,
        &access,
        json!({"jsonrpc": "2.0", "id": 4, "method": "ping"}),
        &tool,
    );
    assert_eq!(r.status, 401);
}

#[test]
fn a_device_token_is_no_connector_token() {
    let dir = tempfile::tempdir().unwrap();
    let mut devices = PairingStore::open(&dir.path().join("devices-x.toml")).unwrap();
    let (device_token, _) = devices.mint("phone", Scope::Full).unwrap();
    let cfg = ConnectorConfig {
        listen: None,
        public_url: Some(ORIGIN.into()),
        redirect_hosts: vec![],
    };
    let store = store_path(&dir.path().join("devices-x.toml"), "x");
    let c = Connector::open(&cfg, "127.0.0.1:7879".parse().unwrap(), &store).unwrap();
    let r = mcp(
        &c,
        &device_token,
        json!({"jsonrpc": "2.0", "id": 1, "method": "ping"}),
        &no_tool,
    );
    assert_eq!(r.status, 401);
}

#[test]
fn the_listener_and_public_url_are_checked() {
    assert!(parse_listen("127.0.0.1:7879").is_ok());
    assert!(parse_listen("0.0.0.0:7879").is_err());
    assert!(parse_listen("100.64.0.1:7879").is_err());
    assert!(public_origin("https://perch.example").is_ok());
    assert!(public_origin("http://perch.example").is_err());
    assert!(public_origin("https://perch.example/sub").is_err());
    assert!(public_origin("http://127.0.0.1:7879").is_ok());
}
