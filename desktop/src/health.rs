//! Whether a daemon answers, and how fast: one `GET /` without credentials.

use std::time::{Duration, Instant};

use tauri::Url;
use ureq::tls::{RootCerts, TlsConfig};

use crate::protocol_version::PROTOCOL_HEADER;

#[derive(Debug)]
pub struct Probe {
    pub ms: u32,
    pub protocol: Option<u32>,
}

const TIMEOUT: Duration = Duration::from_secs(5);

/// The round trip in milliseconds, or why the daemon can't be reached. The
/// request carries no token, cookie, query or fragment, follows no redirect
/// and its body is never read.
pub fn probe(url: &Url) -> Result<Probe, String> {
    let mut root = url.clone();
    root.set_path("/");
    root.set_query(None);
    root.set_fragment(None);
    let mut config = ureq::Agent::config_builder()
        .timeout_global(Some(TIMEOUT))
        .max_redirects(0)
        .max_redirects_will_error(false)
        .http_status_as_error(false)
        // The system's roots, as the webview that loads the page uses them.
        .tls_config(
            TlsConfig::builder()
                .root_certs(RootCerts::PlatformVerifier)
                .build(),
        );
    if super::target::is_loopback(&root) {
        config = config.proxy(None);
    }
    let agent: ureq::Agent = config.build().into();
    let start = Instant::now();
    let response = agent.get(root.as_str()).call().map_err(|e| e.to_string())?;
    let ms = start.elapsed().as_millis().clamp(1, u128::from(u32::MAX)) as u32;
    let status = response.status().as_u16();
    // `tailscale serve` and other proxies answer 502 for a daemon that is down.
    if status >= 500 {
        return Err(format!("the server answered HTTP {status}"));
    }
    // A redirect or error from a proxy says nothing about the daemon version.
    let protocol = response
        .status()
        .is_success()
        .then(|| {
            response
                .headers()
                .get(PROTOCOL_HEADER)?
                .to_str()
                .ok()?
                .parse()
                .ok()
        })
        .flatten();
    Ok(Probe { ms, protocol })
}

#[cfg(test)]
mod tests {
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::thread;

    use super::*;

    /// Serve one request with `answer`; returns the URL and the request.
    fn once(answer: impl Into<String>) -> (Url, thread::JoinHandle<String>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let url = format!("http://127.0.0.1:{port}/deep?x=1#pair=SECRET");
        let answer = answer.into();
        let seen = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = Vec::new();
            let mut part = [0; 512];
            while !request.windows(4).any(|w| w == b"\r\n\r\n") {
                let n = stream.read(&mut part).unwrap();
                assert!(n > 0);
                request.extend_from_slice(&part[..n]);
            }
            stream.write_all(answer.as_bytes()).unwrap();
            String::from_utf8_lossy(&request).into_owned()
        });
        (url.parse().unwrap(), seen)
    }

    #[test]
    fn a_daemon_that_answers_is_online() {
        let (url, seen) = once("HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n");
        let probe = probe(&url).unwrap();
        assert!(probe.ms >= 1);
        assert_eq!(probe.protocol, None);
        let request = seen.join().unwrap();
        assert!(request.starts_with("GET / HTTP/1.1\r\n"), "{request}");
        assert!(!request.contains("SECRET"), "{request}");
        assert!(!request.to_lowercase().contains("cookie"), "{request}");
    }

    #[test]
    fn only_a_successful_response_with_a_numeric_version_reports_a_protocol() {
        for (status, header, protocol) in [
            ("200 OK", "3", Some(3)),
            ("200 OK", "garbled", None),
            ("302 Found", "3", None),
            ("403 Forbidden", "3", None),
        ] {
            let response = format!(
                "HTTP/1.1 {status}\r\n{PROTOCOL_HEADER}: {header}\r\nContent-Length: 0\r\n\r\n"
            );
            let (url, seen) = once(response);
            assert_eq!(probe(&url).unwrap().protocol, protocol);
            seen.join().unwrap();
        }
    }

    #[test]
    fn a_proxy_without_its_daemon_is_offline() {
        let (url, seen) = once("HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\n\r\n");
        assert!(probe(&url).unwrap_err().contains("502"));
        seen.join().unwrap();
    }

    #[test]
    fn a_redirect_is_not_followed() {
        let (url, seen) =
            once("HTTP/1.1 302 Found\r\nLocation: http://192.0.2.1/\r\nContent-Length: 0\r\n\r\n");
        assert!(probe(&url).is_ok());
        seen.join().unwrap();
    }

    #[test]
    fn nothing_listening_is_offline() {
        let port = {
            let l = TcpListener::bind("127.0.0.1:0").unwrap();
            l.local_addr().unwrap().port()
        };
        assert!(probe(&format!("http://127.0.0.1:{port}/").parse().unwrap()).is_err());
    }
}
