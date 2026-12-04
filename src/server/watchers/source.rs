//! Where watcher events come from (#30). Everything read here is external
//! text: it is bounded, never interpreted, and reaches an agent only through
//! `prompt::render`.

use std::fs;
use std::io::Read;
use std::path::Path;
use std::time::UNIX_EPOCH;

use serde_json::Value;

use crate::proto::{WatcherFilter, WatcherSource};

use super::publish;

/// Bytes of a title and a body kept from an event.
const MAX_TITLE: usize = 200;
pub const MAX_BODY: usize = 8 * 1024;
/// Files a file watcher looks at.
const MAX_FILES: usize = 5000;
const MAX_DEPTH: usize = 12;
/// Changed files named in one event.
const MAX_NAMED: usize = 100;
/// Mail messages looked at (the newest), and bytes read of each.
const MAX_MAILS: usize = 500;
const MAX_MAIL: u64 = 64 * 1024;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Event {
    /// What marks it as seen. A file event has one key per file version.
    pub keys: Vec<String>,
    pub title: String,
    pub body: String,
    /// Everyone whose text or action is behind it. All of them have to be on
    /// the allowlist.
    pub authors: Vec<String>,
    pub labels: Vec<String>,
    pub url: Option<String>,
    pub number: Option<u64>,
}

fn clip(text: &str, max: usize) -> String {
    super::super::agent::clip(text, max)
}

/// Whether events of this source name who is behind them, so an author
/// allowlist is required.
pub fn has_authors(source: &WatcherSource) -> bool {
    matches!(
        source,
        WatcherSource::GithubIssues { .. }
            | WatcherSource::GithubReviewComments { .. }
            | WatcherSource::GithubCi { .. }
            | WatcherSource::Mail { .. }
    )
}

/// Whether items of this source never start on their own.
pub fn requires_approval(source: &WatcherSource) -> bool {
    matches!(
        source,
        WatcherSource::Mail { .. }
            | WatcherSource::GithubIssues { .. }
            | WatcherSource::GithubReviewComments { .. }
            | WatcherSource::Mcp
    )
}

/// The GitHub repository of the source.
pub fn repo(source: &WatcherSource) -> Option<&str> {
    match source {
        WatcherSource::GithubIssues { repo }
        | WatcherSource::GithubReviewComments { repo }
        | WatcherSource::GithubCi { repo } => Some(repo),
        _ => None,
    }
}

pub fn valid_repo(repo: &str) -> bool {
    let Some((owner, name)) = repo.split_once('/') else {
        return false;
    };
    let part = |s: &str| {
        !s.is_empty()
            && s.len() <= 100
            && !s.starts_with(['-', '.'])
            && s.chars()
                .all(|c| c.is_ascii_alphanumeric() || "-_.".contains(c))
    };
    part(owner) && part(name)
}

/// Seconds between polls: the default and the least.
pub fn interval(source: &WatcherSource, wanted: Option<u64>) -> u64 {
    let (default, min) = match source {
        WatcherSource::Files { .. } | WatcherSource::Mail { .. } => (30, 5),
        _ => (120, 30),
    };
    wanted.unwrap_or(default).clamp(min, 24 * 3600)
}

/// Why an event doesn't count.
#[derive(Debug, PartialEq, Eq)]
pub enum Refused {
    /// Labels or text don't match (yet): looked at again next time.
    Filtered,
    /// Someone behind it isn't allowed to trigger this watcher.
    Author(String),
}

pub fn accept(
    filter: &WatcherFilter,
    source: &WatcherSource,
    event: &Event,
) -> Result<(), Refused> {
    let has = |label: &String| event.labels.iter().any(|l| l.eq_ignore_ascii_case(label));
    if !filter.labels.iter().all(has) {
        return Err(Refused::Filtered);
    }
    if let Some(needle) = filter.contains.as_deref() {
        let needle = needle.to_lowercase();
        if !event.title.to_lowercase().contains(&needle)
            && !event.body.to_lowercase().contains(&needle)
        {
            return Err(Refused::Filtered);
        }
    }
    // A source with authors never lets anyone in by default.
    if has_authors(source) || !filter.authors.is_empty() {
        if event.authors.is_empty() {
            return Err(Refused::Author("an event without a clear author".into()));
        }
        let allowed = |a: &str| filter.authors.iter().any(|x| x.eq_ignore_ascii_case(a));
        if let Some(stranger) = event.authors.iter().find(|a| !allowed(a)) {
            return Err(Refused::Author(format!(
                "{} is not on the author allowlist",
                clip(stranger, 100)
            )));
        }
    }
    Ok(())
}

/// Read the source's current events, oldest first. Blocking: runs on a
/// worker thread.
pub fn fetch(
    source: &WatcherSource,
    filter: &WatcherFilter,
    gh: &str,
) -> Result<Vec<Event>, String> {
    match source {
        WatcherSource::GithubIssues { repo } => {
            let mut fields = vec![
                "state=open".to_string(),
                "per_page=50".into(),
                "sort=updated".into(),
                "direction=desc".into(),
            ];
            if !filter.labels.is_empty() {
                fields.push(format!("labels={}", filter.labels.join(",")));
            }
            let json = publish::gh_get(gh, &format!("repos/{repo}/issues"), &fields)?;
            Ok(github_issues(&json))
        }
        WatcherSource::GithubReviewComments { repo } => {
            let fields = [
                "per_page=50".to_string(),
                "sort=created".into(),
                "direction=desc".into(),
            ];
            let json = publish::gh_get(gh, &format!("repos/{repo}/pulls/comments"), &fields)?;
            Ok(github_comments(&json))
        }
        WatcherSource::GithubCi { repo } => {
            let fields = ["status=failure".to_string(), "per_page=30".into()];
            let json = publish::gh_get(gh, &format!("repos/{repo}/actions/runs"), &fields)?;
            Ok(github_runs(&json))
        }
        WatcherSource::Mail { dir } => mail(dir),
        WatcherSource::Files { dir, pattern } => files(dir, pattern.as_deref()),
        WatcherSource::Webhook | WatcherSource::Schedule { .. } | WatcherSource::Mcp => {
            Ok(Vec::new())
        }
    }
}

fn text(v: &Value) -> &str {
    v.as_str().unwrap_or_default()
}

fn logins(values: &[&Value]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for v in values {
        // A missing login is nobody: it makes the event authorless below.
        let login = text(v);
        if login.is_empty() {
            return Vec::new();
        }
        if !out.iter().any(|o| o == login) {
            out.push(login.to_string());
        }
    }
    out
}

fn labels(v: &Value) -> Vec<String> {
    v.as_array()
        .into_iter()
        .flatten()
        .filter_map(|l| l["name"].as_str().map(|n| clip(n, 100)))
        .collect()
}

fn url(v: &Value) -> Option<String> {
    v.as_str()
        .filter(|u| u.starts_with("https://") && !u.contains(char::is_whitespace))
        .map(|u| clip(u, 500))
}

pub fn github_issues(json: &Value) -> Vec<Event> {
    let mut out: Vec<Event> = json
        .as_array()
        .into_iter()
        .flatten()
        .filter(|i| i.get("pull_request").is_none())
        .filter_map(|i| {
            let number = i["number"].as_u64()?;
            Some(Event {
                keys: vec![format!("issue:{number}")],
                title: clip(text(&i["title"]), MAX_TITLE),
                body: clip(text(&i["body"]), MAX_BODY),
                authors: logins(&[&i["user"]["login"]]),
                labels: labels(&i["labels"]),
                url: url(&i["html_url"]),
                number: Some(number),
            })
        })
        .collect();
    out.reverse();
    out
}

pub fn github_comments(json: &Value) -> Vec<Event> {
    let mut out: Vec<Event> = json
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|c| {
            let id = c["id"].as_u64()?;
            let number = text(&c["pull_request_url"])
                .rsplit('/')
                .next()
                .and_then(|n| n.parse::<u64>().ok());
            Some(Event {
                keys: vec![format!("comment:{id}")],
                title: clip(
                    &format!(
                        "Review comment on #{} in {}",
                        number.unwrap_or(0),
                        text(&c["path"])
                    ),
                    MAX_TITLE,
                ),
                body: clip(text(&c["body"]), MAX_BODY),
                authors: logins(&[&c["user"]["login"]]),
                labels: Vec::new(),
                url: url(&c["html_url"]),
                number,
            })
        })
        .collect();
    out.reverse();
    out
}

pub fn github_runs(json: &Value) -> Vec<Event> {
    let mut out: Vec<Event> = json["workflow_runs"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|r| {
            let id = r["id"].as_u64()?;
            let attempt = r["run_attempt"].as_u64().unwrap_or(1);
            let branch = text(&r["head_branch"]);
            Some(Event {
                keys: vec![format!("run:{id}:{attempt}")],
                title: clip(&format!("CI failed: {}", text(&r["name"])), MAX_TITLE),
                body: clip(
                    &format!(
                        "{}\nbranch: {branch}\ncommit: {}",
                        text(&r["display_title"]),
                        text(&r["head_sha"])
                    ),
                    MAX_BODY,
                ),
                // Who started it and who (re)ran it.
                authors: logins(&[&r["actor"]["login"], &r["triggering_actor"]["login"]]),
                labels: Vec::new(),
                url: url(&r["html_url"]),
                number: None,
            })
        })
        .collect();
    out.reverse();
    out
}

/// A webhook's JSON body, GitHub shaped or plain `{title, body, author, url}`.
pub fn webhook(key: String, body: &Value) -> Event {
    let first = |paths: &[&[&str]]| {
        paths.iter().find_map(|path| {
            path.iter()
                .try_fold(body, |v, k| v.get(k))
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
        })
    };
    // Every person a GitHub payload names as writing or doing something.
    let mut authors = Vec::new();
    let mut nameless = false;
    for (object, field) in [
        ("sender", "login"),
        ("issue", "user"),
        ("pull_request", "user"),
        ("comment", "user"),
        ("review", "user"),
    ] {
        let Some(v) = body.get(object) else { continue };
        let login = match field {
            "login" => &v["login"],
            _ => &v[field]["login"],
        };
        match login.as_str().filter(|l| !l.is_empty()) {
            Some(l) => authors.push(l.to_string()),
            None => nameless = true,
        }
    }
    if let Some(a) = body["author"].as_str().filter(|a| !a.is_empty()) {
        authors.push(a.to_string());
    }
    if nameless {
        authors.clear();
    }
    authors.dedup();
    let number = ["issue", "pull_request"]
        .iter()
        .find_map(|k| body[k]["number"].as_u64());
    let found = [
        &body["issue"]["labels"],
        &body["pull_request"]["labels"],
        &body["labels"],
    ]
    .iter()
    .flat_map(|v| match v.as_array() {
        Some(list) => list
            .iter()
            .filter_map(|l| l.as_str().or_else(|| l["name"].as_str()))
            .map(|l| clip(l, 100))
            .collect(),
        None => Vec::new(),
    })
    .collect();
    let content = first(&[
        &["comment", "body"],
        &["review", "body"],
        &["issue", "body"],
        &["pull_request", "body"],
        &["body"],
    ]);
    Event {
        keys: vec![key],
        title: clip(
            first(&[&["issue", "title"], &["pull_request", "title"], &["title"]])
                .unwrap_or("Webhook"),
            MAX_TITLE,
        ),
        body: match content {
            Some(c) => clip(c, MAX_BODY),
            None => clip(
                &serde_json::to_string_pretty(body).unwrap_or_default(),
                MAX_BODY,
            ),
        },
        authors,
        labels: found,
        url: [
            &body["issue"]["html_url"],
            &body["pull_request"]["html_url"],
            &body["url"],
        ]
        .iter()
        .find_map(|v| url(v)),
        number,
    }
}

/// One address from a `From` header, or None when it isn't exactly one.
fn address(from: &str) -> Option<String> {
    if from.matches('<').count() > 1 {
        return None;
    }
    let addr = match from.split_once('<') {
        // A display name with an `@` or a comma could pose as the address.
        Some((_, rest)) => {
            rest.split_once('>')
                .filter(|(_, tail)| tail.trim().is_empty())?
                .0
        }
        None => from,
    }
    .trim();
    let ok = addr.matches('@').count() == 1
        && !addr.contains(|c: char| c.is_whitespace() || ",;\"<>()".contains(c));
    ok.then(|| addr.to_lowercase())
}

pub fn parse_mail(key: String, raw: &str) -> Event {
    let raw = raw.replace("\r\n", "\n");
    let (head, body) = raw.split_once("\n\n").unwrap_or((&raw, ""));
    let mut headers: Vec<(String, String)> = Vec::new();
    for line in head.lines() {
        match line.starts_with([' ', '\t']) {
            true => {
                if let Some(last) = headers.last_mut() {
                    last.1.push(' ');
                    last.1.push_str(line.trim());
                }
            }
            false => {
                if let Some((name, value)) = line.split_once(':') {
                    headers.push((name.trim().to_ascii_lowercase(), value.trim().to_string()));
                }
            }
        }
    }
    let all = |name: &str| -> Vec<&str> {
        headers
            .iter()
            .filter(|(n, _)| n == name)
            .map(|(_, v)| v.as_str())
            .collect()
    };
    let authors = match all("from")[..] {
        [one] => address(one).into_iter().collect(),
        _ => Vec::new(),
    };
    Event {
        keys: vec![key],
        title: clip(all("subject").first().unwrap_or(&"(no subject)"), MAX_TITLE),
        body: clip(body, MAX_BODY),
        authors,
        ..Event::default()
    }
}

/// The messages of a Maildir (`new/` and `cur/`). Hold the directory
/// descriptors from listing through reading, so a renamed folder or a
/// substituted symlink cannot change which mailbox is read.
fn mail(dir: &Path) -> Result<Vec<Event>, String> {
    use rustix::fs::{AtFlags, Dir, FileType, Mode, OFlags, open, openat, statat};

    let directory = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let err = |e| format!("{}: {e}", dir.display());
    let mut root = open("/", directory, Mode::empty()).map_err(err)?;
    for part in dir.components() {
        use std::path::Component;
        match part {
            Component::RootDir => {}
            Component::Normal(name) => {
                root = openat(&root, name, directory, Mode::empty()).map_err(err)?
            }
            _ => return Err(format!("invalid Maildir path {}", dir.display())),
        }
    }

    let mut folders = Vec::new();
    let mut found = Vec::new();
    for sub in ["new", "cur"] {
        let Ok(folder) = openat(&root, sub, directory, Mode::empty()) else {
            continue;
        };
        let Ok(entries) = Dir::read_from(&folder) else {
            continue;
        };
        let index = folders.len();
        for entry in entries.take(20_000).flatten() {
            let name = entry.file_name();
            if name.to_bytes().starts_with(b".") {
                continue;
            }
            let Ok(stat) = statat(&folder, name, AtFlags::SYMLINK_NOFOLLOW) else {
                continue;
            };
            if FileType::from_raw_mode(stat.st_mode) != FileType::RegularFile {
                continue;
            }
            let key = name.to_string_lossy();
            let id = key.split(':').next().unwrap_or(&key).to_string();
            found.push((
                stat.st_mtime,
                stat.st_mtime_nsec,
                id,
                index,
                name.to_owned(),
            ));
        }
        folders.push(folder);
    }
    if folders.is_empty() {
        return Err(format!(
            "{} is not a Maildir (no regular new/ or cur/ directory)",
            dir.display()
        ));
    }
    found.sort_unstable();
    let skip = found.len().saturating_sub(MAX_MAILS);
    Ok(found
        .into_iter()
        .skip(skip)
        .filter_map(|(_, _, id, index, name)| {
            let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK;
            let file = fs::File::from(openat(&folders[index], &*name, flags, Mode::empty()).ok()?);
            if !file.metadata().ok()?.is_file() {
                return None;
            }
            let mut raw = Vec::new();
            file.take(MAX_MAIL).read_to_end(&mut raw).ok()?;
            Some(parse_mail(
                format!("mail:{id}"),
                &String::from_utf8_lossy(&raw),
            ))
        })
        .collect())
}

/// Match a file pattern where `*` stands for any sequence of bytes.
pub fn matches(pattern: &str, path: &str) -> bool {
    let (p, t) = (pattern.as_bytes(), path.as_bytes());
    let (mut i, mut j, mut star) = (0, 0, None);
    while j < t.len() {
        if i < p.len() && p[i] == b'*' {
            star = Some((i, j));
            i += 1;
        } else if i < p.len() && p[i] == t[j] {
            i += 1;
            j += 1;
        } else if let Some((si, sj)) = star {
            i = si + 1;
            j = sj + 1;
            star = Some((si, sj + 1));
        } else {
            return false;
        }
    }
    p[i..].iter().all(|&c| c == b'*')
}

/// The files under `dir`, each as a key naming its version.
fn files(dir: &Path, pattern: Option<&str>) -> Result<Vec<Event>, String> {
    if !dir.is_dir() {
        return Err(format!("{} is not a folder", dir.display()));
    }
    let mut found = Vec::new();
    let mut stack = vec![(dir.to_path_buf(), 0)];
    let mut seen = 0;
    while let Some((folder, depth)) = stack.pop() {
        let Ok(entries) = fs::read_dir(&folder) else {
            continue;
        };
        for entry in entries.flatten() {
            seen += 1;
            if seen > MAX_FILES * 4 || found.len() >= MAX_FILES {
                break;
            }
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.starts_with('.') || name == "target" || name == "node_modules" {
                continue;
            }
            // `metadata` of an entry doesn't follow links.
            let Ok(meta) = entry.metadata() else { continue };
            if meta.is_dir() {
                if depth < MAX_DEPTH {
                    stack.push((entry.path(), depth + 1));
                }
                continue;
            }
            if !meta.is_file() {
                continue;
            }
            let path = entry.path();
            let Ok(below) = path.strip_prefix(dir) else {
                continue;
            };
            let below = below.to_string_lossy().into_owned();
            if pattern.is_some_and(|p| !matches(p, &below)) {
                continue;
            }
            let at = meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map_or(0, |d| d.as_nanos());
            found.push((below, at, meta.len()));
        }
    }
    found.sort();
    Ok(found
        .into_iter()
        .map(|(path, at, len)| Event {
            keys: vec![format!("file:{path}@{at}:{len}")],
            title: clip(&path, MAX_TITLE),
            ..Event::default()
        })
        .collect())
}

/// The changed files of one poll as one event.
pub fn batch(changed: Vec<Event>) -> Option<Event> {
    let count = changed.len();
    let mut names: Vec<&str> = changed
        .iter()
        .take(MAX_NAMED)
        .map(|e| e.title.as_str())
        .collect();
    if count > MAX_NAMED {
        names.push("...");
    }
    let title = match count {
        0 => return None,
        1 => format!("Changed: {}", names[0]),
        n => format!("{n} files changed"),
    };
    let body = clip(&names.join("\n"), MAX_BODY);
    Some(Event {
        title: clip(&title, MAX_TITLE),
        body,
        keys: changed.into_iter().flat_map(|e| e.keys).collect(),
        ..Event::default()
    })
}
