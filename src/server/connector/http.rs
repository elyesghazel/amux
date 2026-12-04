//! Just enough HTTP/1.1 for the connector: one bounded request per
//! connection, one response, close.

use std::io::{BufRead, BufReader, Read, Write};

use serde_json::{Value, json};

use super::super::remote::reason;

const MAX_HEAD: u64 = 16 * 1024;
pub const MAX_BODY: usize = 64 * 1024;
/// Headers that decide anything: a request with two of one is refused.
const SINGLE: [&str; 5] = [
    "host",
    "origin",
    "authorization",
    "content-type",
    "content-length",
];

pub struct Request {
    pub method: String,
    pub path: String,
    pub query: String,
    /// Names in lower case.
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl Request {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(n, _)| n == name)
            .map(|(_, v)| v.as_str())
    }

    /// The media type, without parameters.
    pub fn media_type(&self) -> &str {
        self.header("content-type")
            .and_then(|v| v.split(';').next())
            .unwrap_or("")
            .trim()
    }
}

pub fn read(stream: impl Read) -> Result<Request, Response> {
    let bad = |why: &str| Response::error(400, why);
    let mut reader = BufReader::new(stream.take(MAX_HEAD + MAX_BODY as u64));
    let mut head = 0;
    let mut line = || -> Result<(String, usize), Response> {
        let mut line = String::new();
        let n = (&mut reader)
            .take(MAX_HEAD)
            .read_line(&mut line)
            .map_err(|_| bad("unreadable request"))?;
        head += n;
        if n == 0 || !line.ends_with('\n') || head as u64 > MAX_HEAD {
            return Err(bad("truncated or oversized head"));
        }
        Ok((line.trim_end_matches(['\r', '\n']).to_string(), n))
    };
    let (first, _) = line()?;
    let mut parts = first.split(' ');
    let (Some(method), Some(target), Some(version), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return Err(bad("bad request line"));
    };
    if !version.starts_with("HTTP/1.") || !target.starts_with('/') {
        return Err(bad("bad request line"));
    }
    let (path, query) = target.split_once('?').unwrap_or((target, ""));
    let mut headers: Vec<(String, String)> = Vec::new();
    loop {
        let (header, _) = line()?;
        if header.is_empty() {
            break;
        }
        let Some((name, value)) = header.split_once(':') else {
            return Err(bad("bad header"));
        };
        if name.is_empty() || name.bytes().any(|b| b.is_ascii_whitespace()) {
            return Err(bad("bad header"));
        }
        let name = name.to_ascii_lowercase();
        if SINGLE.contains(&name.as_str()) && headers.iter().any(|(n, _)| *n == name) {
            return Err(bad("repeated header"));
        }
        headers.push((name, value.trim().to_string()));
    }
    let mut request = Request {
        method: method.to_string(),
        path: path.to_string(),
        query: query.to_string(),
        headers,
        body: Vec::new(),
    };
    if request.header("transfer-encoding").is_some() {
        return Err(Response::error(411, "send a Content-Length"));
    }
    if let Some(length) = request.header("content-length") {
        let length: usize = length.parse().map_err(|_| bad("bad content length"))?;
        if length > MAX_BODY {
            return Err(Response::error(413, "request too large"));
        }
        request.body = vec![0; length];
        reader
            .read_exact(&mut request.body)
            .map_err(|_| bad("truncated body"))?;
    }
    Ok(request)
}

pub struct Response {
    pub status: u16,
    pub kind: &'static str,
    pub headers: Vec<String>,
    pub body: String,
}

impl Response {
    pub fn json(status: u16, body: &Value) -> Self {
        Self {
            status,
            kind: "application/json",
            headers: Vec::new(),
            body: body.to_string(),
        }
    }

    pub fn error(status: u16, message: &str) -> Self {
        Self::json(status, &json!({ "error": message }))
    }

    pub fn html(status: u16, body: String) -> Self {
        Self {
            status,
            kind: "text/html; charset=utf-8",
            headers: Vec::new(),
            body,
        }
    }

    /// The same response without a body.
    pub fn empty(mut self) -> Self {
        self.body.clear();
        self
    }

    pub fn with(mut self, header: &str) -> Self {
        self.headers.push(header.to_string());
        self
    }

    pub fn write(&self, mut out: impl Write) -> std::io::Result<()> {
        let status = self.status;
        let phrase = match status {
            201 => "Created",
            202 => "Accepted",
            302 => "Found",
            _ => reason(status),
        };
        let mut head = format!(
            "HTTP/1.1 {status} {phrase}\r\nContent-Type: {}\r\nContent-Length: {}\r\n\
             Cache-Control: no-store\r\nConnection: close\r\nX-Content-Type-Options: nosniff\r\n",
            self.kind,
            self.body.len()
        );
        for header in &self.headers {
            head.push_str(header);
            head.push_str("\r\n");
        }
        head.push_str("\r\n");
        out.write_all(head.as_bytes())?;
        out.write_all(self.body.as_bytes())?;
        out.flush()
    }
}

/// `a=1&b=x%20y`. None for a broken escape, text that is not UTF-8 or a name
/// given twice.
pub fn form(text: &str) -> Option<Vec<(String, String)>> {
    let mut fields: Vec<(String, String)> = Vec::new();
    for pair in text.split('&').filter(|p| !p.is_empty()) {
        let (name, value) = pair.split_once('=').unwrap_or((pair, ""));
        let (name, value) = (decode(name)?, decode(value)?);
        if fields.iter().any(|(n, _)| *n == name) {
            return None;
        }
        fields.push((name, value));
    }
    Some(fields)
}

fn decode(text: &str) -> Option<String> {
    let mut out = Vec::with_capacity(text.len());
    let mut bytes = text.bytes();
    while let Some(byte) = bytes.next() {
        match byte {
            b'+' => out.push(b' '),
            b'%' => {
                let hex = [bytes.next()?, bytes.next()?];
                if !hex.iter().all(u8::is_ascii_hexdigit) {
                    return None;
                }
                out.push(u8::from_str_radix(std::str::from_utf8(&hex).ok()?, 16).ok()?);
            }
            other => out.push(other),
        }
    }
    String::from_utf8(out).ok()
}

/// Percent-encode a query value.
pub fn encode(text: &str) -> String {
    let mut out = String::new();
    for byte in text.bytes() {
        if byte.is_ascii_alphanumeric() || b"-._~".contains(&byte) {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}
