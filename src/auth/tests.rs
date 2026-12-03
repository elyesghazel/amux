use std::cell::Cell;
use std::rc::Rc;

use tungstenite::http::{Request, header};

use super::*;

const START_TIME: u64 = 1_800_000_000;

#[derive(Clone)]
struct TestClock {
    start: Instant,
    elapsed: Rc<Cell<Duration>>,
}

impl TestClock {
    fn new() -> Self {
        Self {
            start: Instant::now(),
            elapsed: Rc::new(Cell::new(Duration::ZERO)),
        }
    }

    fn advance(&self, duration: Duration) {
        self.elapsed.set(self.elapsed.get() + duration);
    }
}

impl Clock for TestClock {
    fn monotonic(&self) -> Instant {
        self.start + self.elapsed.get()
    }

    fn unix_seconds(&self) -> u64 {
        START_TIME + self.elapsed.get().as_secs()
    }
}

fn store() -> (tempfile::TempDir, TestClock, PairingStore<TestClock>) {
    let dir = tempfile::tempdir().unwrap();
    let clock = TestClock::new();
    let store = PairingStore::with_clock(dir.path().join("devices.toml"), clock.clone()).unwrap();
    (dir, clock, store)
}

#[test]
fn code_has_40_bits_and_can_only_be_redeemed_once() {
    let (_dir, clock, mut store) = store();
    let code = store.issue(Scope::Full).unwrap();
    assert_eq!(code.len(), 8);
    assert!(code.bytes().all(|byte| CODE_ALPHABET.contains(&byte)));
    clock.advance(Duration::from_secs(299));
    let token = store.redeem(&code, "desk").unwrap();
    assert_eq!(URL_SAFE_NO_PAD.decode(&token).unwrap().len(), 32);
    assert_eq!(store.verify(&token).unwrap().scope, Scope::Full);
    assert!(store.redeem(&code, "second").is_err());
    assert_eq!(store.list().count(), 1);
}

#[test]
fn code_expires_at_five_minutes() {
    let (_dir, clock, mut store) = store();
    let code = store.issue(Scope::Full).unwrap();
    clock.advance(Duration::from_secs(300));
    assert!(store.redeem(&code, "expired").is_err());
    assert_eq!(store.list().count(), 0);
}

#[test]
fn issuing_a_code_replaces_the_pending_code_and_sets_scope() {
    let (_dir, _clock, mut store) = store();
    let old = store.issue(Scope::Full).unwrap();
    let new = store.issue(Scope::View).unwrap();
    assert!(store.redeem(&old, "old").is_err());
    let token = store.redeem(&new, "new").unwrap();
    assert_eq!(store.verify(&token).unwrap().scope, Scope::View);
}

fn redeem_error(store: &mut PairingStore<TestClock>, code: &str) -> String {
    store.redeem(code, "guess").unwrap_err().to_string()
}

#[test]
fn five_wrong_guesses_burn_the_code_until_a_new_one_is_issued() {
    let (_dir, _clock, mut store) = store();
    let code = store.issue(Scope::Full).unwrap();
    for _ in 0..4 {
        assert_eq!(redeem_error(&mut store, "00000000"), ERR_BAD_CODE);
    }
    assert_eq!(redeem_error(&mut store, "00000000"), ERR_BURNED);
    // The right code no longer works either, and the user is told why.
    assert_eq!(redeem_error(&mut store, &code), ERR_BURNED);
    assert_eq!(store.list().count(), 0);

    let code = store.issue(Scope::Full).unwrap();
    assert!(store.redeem(&code, "desk").is_ok());
}

#[test]
fn misses_count_per_code() {
    let (_dir, _clock, mut store) = store();
    store.issue(Scope::Full).unwrap();
    for _ in 0..4 {
        assert_eq!(redeem_error(&mut store, "00000000"), ERR_BAD_CODE);
    }
    // A reissued code starts with a clean slate.
    let code = store.issue(Scope::Full).unwrap();
    for _ in 0..4 {
        assert_eq!(redeem_error(&mut store, "00000000"), ERR_BAD_CODE);
    }
    assert!(store.redeem(&code, "desk").is_ok());
}

#[test]
fn correct_code_works_after_unrelated_junk_attempts() {
    let (_dir, _clock, mut store) = store();
    // Junk while no code is outstanding fills the global backstop.
    for _ in 0..MAX_FAILURES {
        assert_eq!(redeem_error(&mut store, "00000000"), ERR_BAD_CODE);
    }
    assert_eq!(redeem_error(&mut store, "00000000"), ERR_RATE_LIMIT);
    let code = store.issue(Scope::Full).unwrap();
    assert_eq!(redeem_error(&mut store, "00000000"), ERR_RATE_LIMIT);
    // The backstop only limits misses: the correct code still pairs.
    let token = store.redeem(&code, "desk").unwrap();
    assert!(store.verify(&token).is_some());
}

#[test]
fn older_failures_leave_the_backstop_window() {
    let (_dir, clock, mut store) = store();
    for _ in 0..MAX_FAILURES {
        assert_eq!(redeem_error(&mut store, "00000000"), ERR_BAD_CODE);
    }
    clock.advance(Duration::from_secs(59));
    assert_eq!(redeem_error(&mut store, "00000000"), ERR_RATE_LIMIT);
    clock.advance(Duration::from_secs(1));
    assert_eq!(redeem_error(&mut store, "00000000"), ERR_BAD_CODE);
}

#[test]
fn disk_contains_hash_and_metadata_and_persists_last_used() {
    let (dir, clock, mut store) = store();
    let path = dir.path().join("devices.toml");
    let code = store.issue(Scope::View).unwrap();
    let token = store.redeem(&code, "phone").unwrap();
    let content = fs::read_to_string(&path).unwrap();
    assert!(!content.contains(&token));
    assert!(content.contains(&URL_SAFE_NO_PAD.encode(Sha256::digest(token.as_bytes()))));
    assert!(content.contains("scope = \"view\""));
    assert_eq!(store.list().next().unwrap().last_used, None);

    let wrong = URL_SAFE_NO_PAD.encode([0; 32]);
    assert!(store.verify(&wrong).is_none());
    assert!(store.verify("bad token").is_none());
    assert_eq!(fs::read_to_string(&path).unwrap(), content);

    drop(store);
    let mut store = PairingStore::with_clock(path.clone(), clock.clone()).unwrap();
    assert!(store.redeem(&code, "replayed").is_err());
    clock.advance(Duration::from_secs(30));
    let device = store.verify(&token).unwrap();
    assert_eq!(device.label, "phone");
    assert_eq!(device.scope, Scope::View);
    assert_eq!(device.created, START_TIME);
    assert_eq!(device.last_used, Some(START_TIME + 30));
    assert_eq!(
        fs::metadata(&path).unwrap().permissions().mode() & 0o777,
        0o600
    );
    assert!(!fs::read_to_string(&path).unwrap().contains(&token));
    let reopened = PairingStore::open(path).unwrap();
    assert_eq!(reopened.list().next(), Some(&device));
}

#[test]
fn revoke_by_label_and_id_persists_across_reopen() {
    let (dir, _clock, mut store) = store();
    let phone_code = store.issue(Scope::View).unwrap();
    let phone_token = store.redeem(&phone_code, "phone").unwrap();
    let pc_code = store.issue(Scope::Full).unwrap();
    let pc_token = store.redeem(&pc_code, "pc").unwrap();
    let pc = store.verify(&pc_token).unwrap();
    assert_ne!(phone_token, pc_token);
    assert!(store.revoke("phone").unwrap());
    assert!(store.verify(&phone_token).is_none());
    assert_eq!(store.verify(&pc_token), Some(pc.clone()));
    assert!(store.revoke(&pc.id).unwrap());
    assert!(!store.revoke("missing").unwrap());
    drop(store);

    let mut reopened = PairingStore::open(dir.path().join("devices.toml")).unwrap();
    assert_eq!(reopened.list().count(), 0);
    assert!(reopened.verify(&pc_token).is_none());
    assert!(reopened.verify(&phone_token).is_none());
}

#[test]
fn ambiguous_label_requires_an_id() {
    let (_dir, _clock, mut store) = store();
    for _ in 0..2 {
        let code = store.issue(Scope::View).unwrap();
        store.redeem(&code, "phone").unwrap();
    }
    assert!(store.revoke("phone").is_err());
    assert_eq!(store.list().count(), 2);
    let id = store.list().next().unwrap().id.clone();
    assert!(store.revoke(&id).unwrap());
    assert!(store.revoke("phone").unwrap());
}

#[test]
fn failed_write_leaves_store_and_pairing_available_for_retry() {
    let (dir, _clock, mut store) = store();
    let path = dir.path().join("devices.toml");
    let code = store.issue(Scope::Full).unwrap();
    fs::create_dir(&path).unwrap();
    assert!(store.redeem(&code, "desk").is_err());
    assert_eq!(store.list().count(), 0);
    assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
    fs::remove_dir(&path).unwrap();
    let token = store.redeem(&code, "desk").unwrap();
    let saved = fs::read_to_string(&path).unwrap();
    fs::remove_file(&path).unwrap();
    fs::create_dir(&path).unwrap();
    assert!(store.verify(&token).is_none());
    assert!(store.revoke("desk").is_err());
    assert_eq!(store.list().next().unwrap().last_used, None);
    fs::remove_dir(&path).unwrap();
    fs::write(&path, saved).unwrap();
    assert!(store.verify(&token).is_some());
}

#[test]
fn origin_matches_only_allowed_origins() {
    let own = ["https://perch.test".into(), "http://127.0.0.1:7878".into()];
    let tauri = ["tauri://localhost".into(), "http://tauri.localhost".into()];
    for origin in [
        "https://perch.test",
        "HTTPS://PERCH.TEST:443",
        "http://127.0.0.1:7878",
        "tauri://localhost",
        "http://tauri.localhost:80",
    ] {
        assert_eq!(check_origin(Some(origin), &own, &tauri), Ok(()), "{origin}");
    }
    for origin in [
        None,
        Some("https://evil.test"),
        Some("https://perch.test.evil.test"),
        Some("http://perch.test"),
        Some("https://perch.test:80"),
        Some("https://perch.test/"),
        Some("https://perch.test#fragment"),
        Some("https://evil.test@perch.test"),
        Some("https://perch.test?x=1"),
        Some("https://perch.test https://evil.test"),
        Some("https://perch.test,https://evil.test"),
        Some("https://tauri.localhost"),
        Some("tauri://evil.test"),
        Some("null"),
        Some(""),
    ] {
        assert_eq!(
            check_origin(origin, &own, &tauri),
            Err(Reject::BadOrigin),
            "{origin:?}"
        );
    }
    assert_eq!(
        check_origin(Some("https://perch.test"), &[], &[]),
        Err(Reject::BadOrigin)
    );
}

#[test]
fn absent_origin_requires_a_valid_hello_token_and_bad_origin_is_always_rejected() {
    let (_dir, _clock, mut store) = store();
    let code = store.issue(Scope::Full).unwrap();
    let token = store.redeem(&code, "native").unwrap();
    let device = store.verify(&token);
    assert_eq!(check_hello_origin(None, &[], &[], device.as_ref()), Ok(()));
    assert_eq!(
        check_hello_origin(None, &[], &[], None),
        Err(Reject::MissingOrInvalidToken)
    );
    assert_eq!(
        check_hello_origin(None, &[], &[], store.verify("invalid").as_ref()),
        Err(Reject::MissingOrInvalidToken)
    );
    assert_eq!(
        check_hello_origin(Some("https://evil.test"), &[], &[], device.as_ref()),
        Err(Reject::BadOrigin)
    );
}

#[test]
fn host_matches_only_allowed_authorities() {
    let allowlist = [
        "perch.test".into(),
        "localhost:7878".into(),
        "[::1]:443".into(),
    ];
    for host in [
        "perch.test",
        "PERCH.TEST:443",
        "perch.test:80",
        "LOCALHOST:7878",
        "[0:0:0:0:0:0:0:1]",
    ] {
        assert_eq!(check_host(Some(host), &allowlist), Ok(()), "{host}");
    }
    for host in [
        None,
        Some("evil.test"),
        Some("perch.test.evil.test"),
        Some("perch.test:7878"),
        Some("localhost"),
        Some("localhost:443"),
        Some("[::1]:80"),
        Some("[::1]:+443"),
        Some("::1"),
        Some("https://perch.test"),
        Some("evil.test@perch.test"),
        Some("perch.test:"),
        Some("perch.test:65536"),
        Some("perch.test/"),
        Some("perch.test,evil.test"),
        Some("perch.test "),
    ] {
        assert_eq!(
            check_host(host, &allowlist),
            Err(Reject::BadHost),
            "{host:?}"
        );
    }
    assert_eq!(
        check_host(Some("perch.test"), &["*".into()]),
        Err(Reject::BadHost)
    );
    assert_eq!(check_host(Some("perch.test"), &[]), Err(Reject::BadHost));
}

#[test]
fn view_scope_allows_read_and_rejects_input_and_commands() {
    for access in [Access::Read, Access::Input, Access::Command] {
        assert_eq!(Scope::Full.check(access), Ok(()));
    }
    assert_eq!(Scope::View.check(Access::Read), Ok(()));
    assert_eq!(
        Scope::View.check(Access::Input),
        Err(Reject::InsufficientScope)
    );
    assert_eq!(
        Scope::View.check(Access::Command),
        Err(Reject::InsufficientScope)
    );
}

#[test]
fn rejections_map_to_http_statuses() {
    assert_eq!(Reject::MissingOrInvalidToken.status(), 401);
    for rejection in [
        Reject::BadOrigin,
        Reject::BadHost,
        Reject::InsufficientScope,
    ] {
        assert_eq!(rejection.status(), 403);
    }
}

#[test]
fn transport_reads_bearer_or_cookie_credentials() {
    let token = URL_SAFE_NO_PAD.encode([1; 32]);
    let auth = format!("bEaReR  {token}");
    let cookie = format!("theme=dark; device={token}");
    assert_eq!(bearer_token(&auth), Some(token.as_str()));
    assert_eq!(cookie_token(&cookie, "device"), Some(token.as_str()));
    assert_eq!(
        request_token(Some(&auth), None, "device"),
        Some(token.as_str())
    );
    assert_eq!(
        request_token(None, Some(&cookie), "device"),
        Some(token.as_str())
    );
    let other = URL_SAFE_NO_PAD.encode([2; 32]);
    let other_cookie = format!("device={other}");
    assert_eq!(
        request_token(Some(&auth), Some(&other_cookie), "device"),
        Some(token.as_str())
    );
    assert_eq!(
        request_token(Some("Basic invalid"), Some(&cookie), "device"),
        None
    );
    assert_eq!(
        cookie_token(&format!("device=bad; {cookie}"), "device"),
        None
    );
    assert_eq!(
        cookie_token(&format!("device={token}; {cookie}"), "device"),
        None
    );
    assert_eq!(cookie_token(&cookie, "other"), None);
    assert_eq!(bearer_token(&format!("Bearer {token}=")), None);
    assert_eq!(bearer_token(&format!("Bearer {token}, {other}")), None);
}

#[test]
fn query_token_is_ignored() {
    let token = URL_SAFE_NO_PAD.encode([1; 32]);
    let request = Request::builder()
        .uri(format!("/ws?token={token}"))
        .body(())
        .unwrap();
    let headers = request.headers();
    let authorization = headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok());
    let cookie = headers
        .get(header::COOKIE)
        .and_then(|value| value.to_str().ok());
    assert_eq!(request_token(authorization, cookie, "device"), None);
}
