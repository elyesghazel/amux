//! Full-text search over agent history (#29): an FTS5 index over the stored
//! events, kept in sync by triggers on the `events` table, so every path that
//! adds or deletes events (append, prune, the byte cap, purge, dropping closed
//! agents) updates the index in the same transaction.
//!
//! The index is an external-content FTS5 table over `search_docs`, which
//! holds the searchable text of each indexed event (extracted from its JSON
//! body by the insert trigger): the text of user prompts, assistant messages
//! and reasoning summaries, tool results, and a tool call's name and every
//! string in its input. (A view can't be the content: FTS5 can't run the
//! `json_tree` the extraction needs from inside its own queries.) FTS5's `secure-delete` option removes
//! a deleted event's terms from the index instead of leaving them behind
//! delete markers, and the connection's `secure_delete` zeroes the freed pages.
//!
//! Searches run on their own thread with a read-only connection (WAL lets it
//! read while the actor writes), so a slow query never stalls the daemon.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Sender, SyncSender, TrySendError};
use std::time::{Duration, Instant};

use rusqlite::{Connection, OpenFlags, params};
use serde_json::{Value, json};

use super::{ClientId, ServerEvent};
use crate::layout::PaneId;
use crate::proto::WorkspaceId;

/// Event kinds that are indexed.
const KINDS: &str = "'user', 'text', 'reasoning', 'tool_use', 'tool_result'";

/// Highlight markers in `snippet()`: never in the indexed text (the view
/// turns them into spaces), so they can't be forged by an agent.
const MARK_START: char = '\u{2}';
const MARK_END: char = '\u{3}';

/// The longest query accepted, in bytes, and the most terms in words mode.
pub const MAX_QUERY: usize = 512;
const MAX_TERMS: usize = 32;
/// Results per page: the default and the most a client may ask for.
const DEFAULT_LIMIT: usize = 20;
pub const MAX_LIMIT: usize = 50;
/// Characters of a snippet shown around its first match.
const SNIPPET_CHARS: usize = 240;
const SNIPPET_BEFORE: usize = 60;
/// Searches waiting for the search thread; more are refused.
const QUEUE: usize = 8;
/// How long one search may run before it is interrupted.
pub const DEADLINE: Duration = Duration::from_secs(3);
/// VM instructions between deadline checks.
const CHECK_EVERY_OPS: i32 = 1000;
/// Letters or digits a prefix (`word*`) needs: a one-letter prefix expands to
/// a large share of the vocabulary, which FTS5 merges in one step that the
/// deadline can't interrupt.
const MIN_PREFIX: usize = 2;

/// The searchable text of an event whose JSON body is `body`: the text of
/// prompts, replies, reasoning and tool results; for a tool call its name and
/// every string in its input. The highlight markers become spaces.
fn text_of(body: &str) -> String {
    format!(
        "replace(replace(
            CASE json_extract({body}, '$.kind')
                WHEN 'tool_use' THEN
                    coalesce(json_extract({body}, '$.name'), '') || char(10) ||
                    coalesce((SELECT group_concat(value, char(10))
                              FROM json_tree({body}, '$.input') WHERE type = 'text'), '')
                ELSE coalesce(json_extract({body}, '$.text'), '')
            END,
        char(2), ' '), char(3), ' ')"
    )
}

fn schema() -> String {
    let text = text_of("new.body");
    format!(
        "
CREATE TABLE IF NOT EXISTS search_docs (
    doc INTEGER PRIMARY KEY,
    agent TEXT NOT NULL,
    event INTEGER NOT NULL,
    ts INTEGER NOT NULL,
    kind TEXT NOT NULL,
    provider TEXT NOT NULL,
    text TEXT NOT NULL
);
CREATE UNIQUE INDEX IF NOT EXISTS search_docs_event ON search_docs (agent, event);
CREATE VIRTUAL TABLE IF NOT EXISTS search USING fts5(
    text,
    content = 'search_docs',
    content_rowid = 'doc',
    tokenize = 'unicode61 remove_diacritics 2'
);
CREATE TRIGGER IF NOT EXISTS events_search_insert AFTER INSERT ON events
WHEN new.kind IN ({KINDS}) AND json_valid(new.body)
BEGIN
    INSERT INTO search_docs (agent, event, ts, kind, provider, text)
    VALUES (new.agent, new.id, new.ts, new.kind,
            coalesce(json_extract(new.body, '$.provider'), ''), {text});
    INSERT INTO search (rowid, text)
    SELECT doc, text FROM search_docs WHERE agent = new.agent AND event = new.id;
END;
CREATE TRIGGER IF NOT EXISTS events_search_delete BEFORE DELETE ON events
BEGIN
    INSERT INTO search (search, rowid, text)
    SELECT 'delete', doc, text FROM search_docs WHERE agent = old.agent AND event = old.id;
    DELETE FROM search_docs WHERE agent = old.agent AND event = old.id;
END;
"
    )
}

/// Stored events looked at per transaction while the index is built.
const MIGRATE_BATCH: i64 = 5000;

/// Create the index and fill it from the events already stored. The triggers
/// index new events from the start; the stored ones are added in batches of
/// `MIGRATE_BATCH` events, each its own transaction, so a large store never
/// makes one huge transaction, and a start cut short keeps what was done:
/// the next one goes on, skipping events already indexed. Safe to run again.
pub fn migrate(db: &mut Connection) -> rusqlite::Result<()> {
    let tx = db.transaction()?;
    tx.execute_batch(&schema())?;
    tx.execute(
        "INSERT INTO search(search, rank) VALUES ('secure-delete', 1)",
        [],
    )?;
    tx.commit()?;
    fill(db, MIGRATE_BATCH, None).map(|_| ())
}

/// Index the stored events not indexed yet, `batch` events (in key order)
/// per transaction, at most `max_batches`. Logs its progress on a store
/// larger than one batch. Whether it got to the end.
fn fill(db: &mut Connection, batch: i64, max_batches: Option<usize>) -> rusqlite::Result<bool> {
    let total: i64 = db.query_row("SELECT COUNT(*) FROM events", [], |r| r.get(0))?;
    let log = total > batch;
    if log {
        eprintln!("perch: indexing {total} stored agent events for search");
    }
    let insert = format!(
        "INSERT INTO search_docs (agent, event, ts, kind, provider, text)
         SELECT agent, id, ts, kind, coalesce(json_extract(body, '$.provider'), ''), {}
         FROM events e
         WHERE (agent, id) > (?1, ?2) AND (?3 IS NULL OR (agent, id) <= (?3, ?4))
           AND kind IN ({KINDS}) AND json_valid(body)
           AND NOT EXISTS (SELECT 1 FROM search_docs d WHERE d.agent = e.agent AND d.event = e.id)
         ORDER BY agent, id",
        text_of("body")
    );
    // Keys start after ("", i64::MIN): every agent id sorts after "".
    let mut after = (String::new(), i64::MIN);
    let (mut done, mut batches, mut logged) = (0i64, 0usize, 0i64);
    loop {
        if max_batches.is_some_and(|max| batches >= max) {
            return Ok(false);
        }
        let tx = db.transaction()?;
        // The batch's last event, or None for the rest.
        let last: Option<(String, i64)> = tx
            .query_row(
                "SELECT agent, id FROM events WHERE (agent, id) > (?1, ?2)
                 ORDER BY agent, id LIMIT 1 OFFSET ?3",
                params![after.0, after.1, batch - 1],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .map(Some)
            .or_else(|e| match e {
                rusqlite::Error::QueryReturnedNoRows => Ok(None),
                e => Err(e),
            })?;
        let before: i64 =
            tx.query_row("SELECT coalesce(MAX(doc), 0) FROM search_docs", [], |r| {
                r.get(0)
            })?;
        let (to_agent, to_id) = last.clone().unzip();
        tx.execute(&insert, params![after.0, after.1, to_agent, to_id])?;
        tx.execute(
            "INSERT INTO search (rowid, text) SELECT doc, text FROM search_docs WHERE doc > ?1",
            [before],
        )?;
        tx.commit()?;
        batches += 1;
        let Some(last) = last else {
            if log {
                eprintln!("perch: indexed {total} stored agent events for search");
            }
            return Ok(true);
        };
        after = last;
        done += batch;
        if log && done - logged >= total / 10 {
            logged = done;
            eprintln!("perch: indexing for search: {done} of {total} events");
        }
    }
}

/// Empty the whole index (purge of every agent).
pub fn clear(db: &Connection) -> rusqlite::Result<()> {
    db.execute("DELETE FROM search_docs", [])?;
    db.execute("INSERT INTO search(search) VALUES ('delete-all')", [])?;
    Ok(())
}

/// Turn what a person typed into an FTS5 query that can't be a syntax error
/// or use FTS5 operators: every word or `"quoted phrase"` becomes a quoted
/// string (all must match), and a word ending in `*` matches as a prefix.
/// Column filters, `NEAR`, `AND`/`OR`/`NOT`, `^` and parentheses are plain text.
pub fn words_query(input: &str) -> Result<String, String> {
    let mut terms: Vec<(String, bool)> = Vec::new();
    let mut chars = input.chars().peekable();
    while let Some(&c) = chars.peek() {
        if c.is_whitespace() {
            chars.next();
            continue;
        }
        if c == '"' {
            chars.next();
            let phrase: String = chars.by_ref().take_while(|&c| c != '"').collect();
            terms.push((phrase, false));
            continue;
        }
        let mut word = String::new();
        while let Some(&c) = chars.peek() {
            if c.is_whitespace() || c == '"' {
                break;
            }
            word.push(c);
            chars.next();
        }
        let prefix = word.ends_with('*')
            && word
                .trim_end_matches('*')
                .chars()
                .any(char::is_alphanumeric);
        if prefix {
            word = word.trim_end_matches('*').to_string();
            short_prefix(&word)?;
        }
        terms.push((word, prefix));
    }
    // A term with no letter or digit has no tokens and would match nothing.
    terms.retain(|(term, _)| term.chars().any(char::is_alphanumeric));
    if terms.is_empty() {
        return Err("type a word to search for".into());
    }
    if terms.len() > MAX_TERMS {
        return Err(format!("at most {MAX_TERMS} words"));
    }
    Ok(terms
        .iter()
        .map(|(term, prefix)| {
            let quoted = format!("\"{}\"", term.replace('"', "\"\""));
            if *prefix { quoted + "*" } else { quoted }
        })
        .collect::<Vec<_>>()
        .join(" "))
}

/// A prefix applies to the last token of a term: it needs `MIN_PREFIX`
/// letters or digits.
fn short_prefix(term: &str) -> Result<(), String> {
    let last = term
        .trim_end_matches(|c: char| !c.is_alphanumeric())
        .chars()
        .rev()
        .take_while(|c| c.is_alphanumeric())
        .count();
    if last < MIN_PREFIX {
        return Err(format!(
            "a prefix needs at least {MIN_PREFIX} letters before the *"
        ));
    }
    Ok(())
}

/// Check an FTS5 expression typed in `fts` mode against the same limits as
/// words mode: at most `MAX_TERMS` terms and no prefix shorter than
/// `MIN_PREFIX`. Operators, `NEAR`'s distance and column names don't count.
/// FTS5 still parses it; this only bounds what a valid expression may cost.
pub fn check_fts(expr: &str) -> Result<(), String> {
    if expr.trim().is_empty() {
        return Err("type a word to search for".into());
    }
    let delimiter = |c: char| c.is_whitespace() || "\"():^+-*,{}".contains(c);
    let mut terms = 0;
    let mut chars = expr.chars().peekable();
    while let Some(c) = chars.next() {
        let term = if c == '"' {
            let mut term = String::new();
            while let Some(c) = chars.next() {
                if c != '"' {
                    term.push(c);
                } else if chars.peek() == Some(&'"') {
                    chars.next();
                    term.push('"');
                } else {
                    break;
                }
            }
            term
        } else if delimiter(c) {
            continue;
        } else {
            let mut term = String::from(c);
            while let Some(&c) = chars.peek() {
                if delimiter(c) {
                    break;
                }
                term.push(c);
                chars.next();
            }
            if matches!(term.as_str(), "AND" | "OR" | "NOT" | "NEAR")
                || chars.peek() == Some(&':')
                || term.chars().all(|c| c.is_ascii_digit())
            {
                continue;
            }
            term
        };
        if chars.peek() == Some(&'*') {
            short_prefix(&term)?;
        }
        if term.chars().any(char::is_alphanumeric) {
            terms += 1;
        }
    }
    if terms > MAX_TERMS {
        return Err(format!("at most {MAX_TERMS} words"));
    }
    Ok(())
}

/// A search, checked and ready to run.
#[derive(Debug, Clone, Default)]
pub struct Query {
    /// The FTS5 expression.
    pub fts: String,
    pub provider: Option<String>,
    /// Only these agents (from an agent, pane or workspace filter).
    pub agents: Option<Vec<String>>,
    /// Milliseconds since the epoch: `since` inclusive, `until` exclusive.
    pub since: Option<i64>,
    pub until: Option<i64>,
    /// Continue after this result (newest first): `(ts, doc)`.
    pub before: Option<(i64, i64)>,
    pub limit: usize,
}

/// Where an open agent lives now: its pane, and its workspace unless the
/// thread is archived (#32).
#[derive(Debug, Clone)]
pub struct Place {
    pub pane: PaneId,
    pub workspace: Option<(WorkspaceId, String)>,
}

pub fn limit(requested: Option<usize>) -> usize {
    requested.unwrap_or(DEFAULT_LIMIT).clamp(1, MAX_LIMIT)
}

/// A page cursor: `<ts>-<doc>` of the last result shown.
pub fn parse_cursor(cursor: &str) -> Result<(i64, i64), String> {
    let bad = || "bad cursor".to_string();
    let (ts, doc) = cursor.split_once('-').ok_or_else(bad)?;
    let ts: u64 = ts.parse().map_err(|_| bad())?;
    let doc: u64 = doc.parse().map_err(|_| bad())?;
    Ok((
        i64::try_from(ts).map_err(|_| bad())?,
        i64::try_from(doc).map_err(|_| bad())?,
    ))
}

/// Run `query` and answer with the `search` reply: a page of results, newest
/// first, and the cursor of the next page when there is one.
pub fn run(db: &mut Connection, query: &Query, places: &HashMap<String, Place>) -> Value {
    run_within(db, query, places, DEADLINE)
}

/// `run`, interrupted after `limit`. SQLite checks the deadline between VM
/// instructions, so one step that runs long (FTS5 merging a prefix's terms)
/// finishes first: the prefix and term limits bound those.
pub fn run_within(
    db: &mut Connection,
    query: &Query,
    places: &HashMap<String, Place>,
    limit: Duration,
) -> Value {
    let deadline = Instant::now() + limit;
    let armed = db.progress_handler(CHECK_EVERY_OPS, Some(move || Instant::now() >= deadline));
    let found = armed
        .map_err(sql_error)
        .and_then(|()| hits(db, query, places));
    let _ = db.progress_handler(0, None::<fn() -> bool>);
    match found {
        Ok((results, next)) => json!({ "ok": true, "results": results, "next": next }),
        Err(error) => json!({ "ok": false, "error": error }),
    }
}

fn hits(
    db: &Connection,
    query: &Query,
    places: &HashMap<String, Place>,
) -> Result<(Vec<Value>, Option<String>), String> {
    let agents = query
        .agents
        .as_ref()
        .map(|a| serde_json::to_string(a).unwrap_or_else(|_| "[]".into()));
    let (before_ts, before_doc) = query.before.unzip();
    // One statement, so the deadline covers all of it. The page: the index
    // drives the join (CROSS JOIN keeps that order), every match is looked up
    // once, then sorted by time. Snippets only for the page: each page row
    // seeks the index by its rowid (FTS5 takes `rowid =` with `MATCH`), not
    // a second full query per row.
    let mut select = db
        .prepare_cached(
            "WITH page AS MATERIALIZED (
                 SELECT d.doc, d.agent, d.event, d.ts, d.kind, d.provider
                 FROM search CROSS JOIN search_docs d ON d.doc = search.rowid
                 WHERE search MATCH ?1
                   AND (?2 IS NULL OR d.provider = ?2)
                   AND (?3 IS NULL OR d.ts >= ?3)
                   AND (?4 IS NULL OR d.ts < ?4)
                   AND (?5 IS NULL OR d.ts < ?5 OR (d.ts = ?5 AND d.doc < ?6))
                   AND (?7 IS NULL OR d.agent IN (SELECT value FROM json_each(?7)))
                 ORDER BY d.ts DESC, d.doc DESC
                 LIMIT ?8
             )
             SELECT page.doc, page.agent, page.event, page.ts, page.kind, page.provider,
                    a.label, a.cwd, a.closed_ms,
                    snippet(search, 0, char(2), char(3), '', 32)
             FROM page CROSS JOIN search ON search.rowid = page.doc
             LEFT JOIN agents a ON a.id = page.agent
             WHERE search MATCH ?1
             ORDER BY page.ts DESC, page.doc DESC",
        )
        .map_err(sql_error)?;
    struct Row {
        doc: i64,
        agent: String,
        event: i64,
        ts: i64,
        kind: String,
        provider: String,
        label: Option<String>,
        cwd: Option<String>,
        closed: Option<i64>,
        snippet: String,
    }
    let mut rows = select
        .query_map(
            params![
                query.fts,
                query.provider,
                query.since,
                query.until,
                before_ts,
                before_doc,
                agents,
                (query.limit + 1) as i64,
            ],
            |row| {
                Ok(Row {
                    doc: row.get(0)?,
                    agent: row.get(1)?,
                    event: row.get(2)?,
                    ts: row.get(3)?,
                    kind: row.get(4)?,
                    provider: row.get(5)?,
                    label: row.get(6)?,
                    cwd: row.get(7)?,
                    closed: row.get(8)?,
                    snippet: row.get(9)?,
                })
            },
        )
        .map_err(sql_error)?
        .collect::<rusqlite::Result<Vec<_>>>()
        .map_err(sql_error)?;
    let next = (rows.len() > query.limit).then(|| {
        rows.truncate(query.limit);
        let last = rows.last().expect("limit is at least 1");
        format!("{}-{}", last.ts, last.doc)
    });
    let mut results = Vec::with_capacity(rows.len());
    for row in rows {
        let (text, marks) = highlight(&row.snippet);
        let place = places.get(&row.agent);
        results.push(json!({
            "agent": row.agent,
            "label": row.label,
            "provider": row.provider,
            "kind": row.kind,
            "event": row.event,
            "ts": row.ts,
            "cwd": row.cwd,
            "closed": row.closed.is_some(),
            "pane": place.map(|p| p.pane),
            "workspace": place
                .and_then(|p| p.workspace.as_ref())
                .map(|(id, name)| json!({ "id": id, "name": name })),
            "archived": place.is_some_and(|p| p.workspace.is_none()),
            "snippet": text,
            "marks": marks,
        }));
    }
    Ok((results, next))
}

/// SQLite's message, for a query the user can fix: FTS5 reports a bad
/// expression (in `fts` mode) as a plain `SQLITE_ERROR`; I/O and other
/// failures have their own codes.
fn sql_error(error: rusqlite::Error) -> String {
    match &error {
        rusqlite::Error::SqliteFailure(e, _)
            if e.code == rusqlite::ErrorCode::OperationInterrupted =>
        {
            "search took too long, narrow the query".into()
        }
        rusqlite::Error::SqliteFailure(e, Some(message))
            if e.extended_code == rusqlite::ffi::SQLITE_ERROR =>
        {
            format!("invalid search syntax: {message}")
        }
        _ => format!("search failed: {error}"),
    }
}

/// Split a marked snippet into its text and the highlighted ranges, in UTF-16
/// code units (what a browser's string offsets count). Whitespace runs become
/// one space, and a long snippet is cut to a window around its first match,
/// with `…` where text was left out.
pub fn highlight(raw: &str) -> (String, Vec<[usize; 2]>) {
    // (char, highlighted), whitespace collapsed.
    let mut chars: Vec<(char, bool)> = Vec::with_capacity(raw.len());
    let mut on = false;
    for c in raw.chars() {
        match c {
            MARK_START => on = true,
            MARK_END => on = false,
            c if c.is_whitespace() => {
                if chars.last().is_some_and(|(last, _)| *last != ' ') {
                    chars.push((' ', false));
                }
            }
            c => chars.push((c, on)),
        }
    }
    while chars.last().is_some_and(|(c, _)| *c == ' ') {
        chars.pop();
    }
    let first = chars.iter().position(|(_, hit)| *hit).unwrap_or(0);
    let start = if chars.len() <= SNIPPET_CHARS {
        0
    } else {
        first
            .saturating_sub(SNIPPET_BEFORE)
            .min(chars.len() - SNIPPET_CHARS)
    };
    let end = (start + SNIPPET_CHARS).min(chars.len());
    let mut window: Vec<(char, bool)> = Vec::with_capacity(end - start + 2);
    if start > 0 {
        window.push(('…', false));
    }
    window.extend_from_slice(&chars[start..end]);
    if end < chars.len() {
        window.push(('…', false));
    }
    let mut text = String::new();
    let mut marks: Vec<[usize; 2]> = Vec::new();
    let mut at = 0;
    for (c, hit) in window {
        let width = c.len_utf16();
        if hit {
            match marks.last_mut() {
                Some(last) if last[1] == at => last[1] += width,
                _ => marks.push([at, at + width]),
            }
        }
        text.push(c);
        at += width;
    }
    (text, marks)
}

/// Where a finished search goes.
pub enum Reply {
    /// A legacy line-JSON request waiting on its connection thread.
    Line(Sender<Value>),
    /// A WebSocket client's `request{id}`.
    Client(ClientId, u64),
}

struct Job {
    query: Query,
    places: HashMap<String, Place>,
    reply: Reply,
}

/// The search thread. It opens its own read-only connection on first use.
pub struct Searcher {
    jobs: SyncSender<Job>,
}

impl Searcher {
    pub fn spawn(path: PathBuf, events: SyncSender<ServerEvent>) -> Self {
        let (jobs, rx) = mpsc::sync_channel::<Job>(QUEUE);
        std::thread::Builder::new()
            .name("perch-search".into())
            .spawn(move || {
                let mut db: Option<Connection> = None;
                for job in rx {
                    let answer = match connection(&mut db, &path) {
                        Ok(db) => run(db, &job.query, &job.places),
                        Err(error) => json!({ "ok": false, "error": error }),
                    };
                    match job.reply {
                        Reply::Line(reply) => {
                            let _ = reply.send(answer);
                        }
                        Reply::Client(client, id) => {
                            if events
                                .send(ServerEvent::SearchDone(client, id, answer))
                                .is_err()
                            {
                                return;
                            }
                        }
                    }
                }
            })
            .expect("spawning the search thread");
        Self { jobs }
    }

    /// Queue a search; a full queue gives the reply back with an error.
    pub fn submit(
        &self,
        query: Query,
        places: HashMap<String, Place>,
        reply: Reply,
    ) -> Result<(), (Reply, Value)> {
        let busy = |reply| {
            (
                reply,
                json!({ "ok": false, "error": "too many searches running, try again" }),
            )
        };
        match self.jobs.try_send(Job {
            query,
            places,
            reply,
        }) {
            Ok(()) => Ok(()),
            Err(TrySendError::Full(job) | TrySendError::Disconnected(job)) => Err(busy(job.reply)),
        }
    }
}

fn connection<'a>(
    db: &'a mut Option<Connection>,
    path: &Path,
) -> Result<&'a mut Connection, String> {
    if db.is_none() {
        let opened = Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .map_err(|e| format!("opening the agent store for search: {e}"))?;
        let _ = opened.busy_timeout(std::time::Duration::from_secs(2));
        *db = Some(opened);
    }
    Ok(db.as_mut().expect("just opened"))
}

impl super::state::Server {
    /// Check a search request and resolve its filters against the panes open
    /// now. Also where each open agent lives, for the results.
    fn search_query(
        &self,
        req: crate::proto::SearchReq,
    ) -> Result<(Query, HashMap<String, Place>), String> {
        if req.query.len() > MAX_QUERY {
            return Err(format!("the query is longer than {MAX_QUERY} bytes"));
        }
        let fts = match req.mode.as_deref() {
            None | Some("words") => words_query(&req.query)?,
            Some("fts") => {
                check_fts(&req.query)?;
                req.query
            }
            Some(other) => return Err(format!("unknown search mode {other:?} (words or fts)")),
        };
        let mut places = HashMap::new();
        for (index, ws) in self.workspaces.iter().enumerate() {
            for pane in self.ws_panes(index) {
                if let Some(agent) = self.panes.get(&pane).and_then(|p| p.agent.as_deref()) {
                    places.insert(
                        agent.id.clone(),
                        Place {
                            pane,
                            workspace: Some((ws.id, self.ws_name(index))),
                        },
                    );
                }
            }
        }
        for (&pane, p) in &self.panes {
            if let Some(agent) = p.agent.as_deref().filter(|a| a.links.archived) {
                places.insert(
                    agent.id.clone(),
                    Place {
                        pane,
                        workspace: None,
                    },
                );
            }
        }
        let mut agents: Option<Vec<String>> = None;
        let mut narrow = |ids: Vec<String>| {
            agents = Some(match agents.take() {
                Some(have) => have.into_iter().filter(|id| ids.contains(id)).collect(),
                None => ids,
            });
        };
        if let Some(agent) = req.agent {
            narrow(vec![agent]);
        }
        if let Some(pane) = req.pane {
            let agent = self
                .panes
                .get(&pane)
                .and_then(|p| p.agent.as_deref())
                .ok_or_else(|| format!("pane {pane} is not an agent pane"))?;
            narrow(vec![agent.id.clone()]);
        }
        if let Some(name) = req.workspace {
            let index = self
                .workspaces
                .iter()
                .enumerate()
                .find(|(i, ws)| ws.id.to_string() == name || self.ws_name(*i) == name)
                .map(|(i, _)| i)
                .ok_or_else(|| format!("no workspace {name:?}"))?;
            let ids = places
                .iter()
                .filter(|(_, place)| {
                    place
                        .workspace
                        .as_ref()
                        .is_some_and(|(id, _)| *id == self.workspaces[index].id)
                })
                .map(|(id, _)| id.clone())
                .collect();
            narrow(ids);
        }
        let ms = |v: Option<u64>| v.map(|v| i64::try_from(v).unwrap_or(i64::MAX));
        let query = Query {
            fts,
            provider: req.provider.filter(|p| !p.is_empty()),
            agents,
            since: ms(req.since),
            until: ms(req.until),
            before: req.cursor.as_deref().map(parse_cursor).transpose()?,
            limit: limit(req.limit),
        };
        Ok((query, places))
    }

    /// A search run right here on the store's connection (tests, and the
    /// `request` entry point when no actor loop routes it to the thread).
    pub fn search(&mut self, req: crate::proto::SearchReq) -> Value {
        let (query, places) = match self.search_query(req) {
            Ok(q) => q,
            Err(error) => return json!({ "ok": false, "error": error }),
        };
        match self.store.as_mut() {
            Some(store) => run(&mut store.db, &query, &places),
            None => no_store(),
        }
    }

    /// Hand a search to the search thread. Returns the answer when there is
    /// one right away (a bad request, no store, a full queue).
    pub fn search_async(&mut self, req: crate::proto::SearchReq, reply: Reply) -> Option<Value> {
        let (query, places) = match self.search_query(req) {
            Ok(q) => q,
            Err(error) => return Some(json!({ "ok": false, "error": error })),
        };
        let Some(store) = self.store.as_ref() else {
            return Some(no_store());
        };
        let path = store.path.clone();
        let events = self.events.clone();
        let searcher = self
            .searcher
            .get_or_insert_with(|| Searcher::spawn(path, events));
        searcher
            .submit(query, places, reply)
            .err()
            .map(|(_, error)| error)
    }
}

fn no_store() -> Value {
    json!({ "ok": false, "error": "no agent store: history is kept in memory only" })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn words_become_quoted_strings() {
        let cases = [
            ("hello world", r#""hello" "world""#),
            (r#"say "hi there" now"#, r#""say" "hi there" "now""#),
            // An unclosed quote runs to the end.
            (r#"he said "hi"#, r#""he" "said" "hi""#),
            (r#"a"b"#, r#""a" "b""#),
            ("deplo*", r#""deplo"*"#),
            ("NEAR(foo bar, 2)", r#""NEAR(foo" "bar," "2)""#),
            ("text:secret kind:x", r#""text:secret" "kind:x""#),
            (
                "foo AND bar OR NOT baz",
                r#""foo" "AND" "bar" "OR" "NOT" "baz""#,
            ),
            ("^start -minus +plus", r#""^start" "-minus" "+plus""#),
            ("{text} : ( )", r#""{text}""#),
            ("it's", r#""it's""#),
        ];
        for (input, want) in cases {
            assert_eq!(words_query(input).unwrap(), want, "{input}");
        }
        for empty in ["", "   ", "*", "\"\"", "\"", "** ( ) :", "- + ^"] {
            assert!(words_query(empty).is_err(), "{empty:?}");
        }
        let many = vec!["w"; MAX_TERMS + 1].join(" ");
        assert!(words_query(&many).is_err());
    }

    #[test]
    fn snippets_become_text_and_utf16_ranges() {
        let (text, marks) = highlight("run \u{2}cargo\u{3}  \n test \u{2}ü\u{3}ber 😀 \u{2}x\u{3}");
        assert_eq!(text, "run cargo test über 😀 x");
        assert_eq!(marks, vec![[4, 9], [15, 16], [23, 24]]);
        let utf16: Vec<u16> = text.encode_utf16().collect();
        assert_eq!(String::from_utf16(&utf16[23..24]).unwrap(), "x");

        let long = format!("{}\u{2}needle\u{3}{}", "a ".repeat(400), " b".repeat(400));
        let (text, marks) = highlight(&long);
        assert!(text.starts_with('…') && text.ends_with('…'), "{text}");
        assert!(text.chars().count() <= SNIPPET_CHARS + 2);
        let [s, e] = marks[0];
        let utf16: Vec<u16> = text.encode_utf16().collect();
        assert_eq!(String::from_utf16(&utf16[s..e]).unwrap(), "needle");
    }

    use super::super::agent::AgentSpec;
    use super::super::store::{Row, Store};

    fn spec(provider: &str) -> AgentSpec {
        AgentSpec {
            provider: provider.into(),
            program: vec![provider.into()],
            cwd: Some("/tmp".into()),
            env: Vec::new(),
            model: None,
            effort: None,
            permission_mode: "default".into(),
            chosen_mode: false,
            project_settings: false,
        }
    }

    /// Events as `agent_emit` stores them: `(id, ts, event)`.
    fn add(store: &mut Store, agent: &str, events: &[(u64, u64, Value)]) {
        let bodies: Vec<(u64, u64, String, String)> = events
            .iter()
            .map(|(id, ts, e)| {
                let mut e = e.clone();
                e["id"] = json!(id);
                e["ts"] = json!(ts);
                if e.get("provider").is_none() {
                    e["provider"] = json!("claude");
                }
                (
                    *id,
                    *ts,
                    e["kind"].as_str().unwrap().to_string(),
                    e.to_string(),
                )
            })
            .collect();
        let rows: Vec<Row> = bodies
            .iter()
            .map(|(id, ts, kind, body)| Row {
                id: *id,
                ts: *ts,
                kind,
                body,
            })
            .collect();
        store.append(agent, &rows, &[], &[]);
    }

    fn find(store: &mut Store, words: &str) -> Vec<(String, i64)> {
        find_q(
            store,
            Query {
                fts: words_query(words).unwrap(),
                limit: MAX_LIMIT,
                ..Query::default()
            },
        )
    }

    fn find_q(store: &mut Store, query: Query) -> Vec<(String, i64)> {
        let reply = run(&mut store.db, &query, &HashMap::new());
        assert_eq!(reply["ok"], true, "{reply}");
        reply["results"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| {
                (
                    r["agent"].as_str().unwrap().to_string(),
                    r["event"].as_i64().unwrap(),
                )
            })
            .collect()
    }

    fn sample(store: &mut Store) {
        store.add_agent("a1", "claude-agent", &spec("claude"), 1);
        store.add_agent("a2", "codex-agent", &spec("codex"), 1);
        add(
            store,
            "a1",
            &[
                (
                    1,
                    100,
                    json!({"kind": "user", "text": "Please deploy the Übersicht page"}),
                ),
                (
                    2,
                    110,
                    json!({"kind": "text", "text": "I will run the deploy script."}),
                ),
                (
                    3,
                    120,
                    json!({"kind": "tool_use", "tool_use_id": "t1", "name": "Bash",
                            "input": {"command": "./deploy.sh --prod", "description": "ship it"}}),
                ),
                (
                    4,
                    130,
                    json!({"kind": "tool_result", "tool_use_id": "t1", "is_error": false,
                            "text": "deployed revision zeta42"}),
                ),
                (
                    5,
                    140,
                    json!({"kind": "notice", "level": "info", "text": "deploy notice not indexed"}),
                ),
                (
                    6,
                    150,
                    json!({"kind": "permission", "request_id": "r", "tool_name": "Bash",
                            "input": {"command": "deploy permission not indexed"}}),
                ),
            ],
        );
        add(
            store,
            "a2",
            &[
                (
                    1,
                    105,
                    json!({"kind": "user", "text": "deploy from codex", "provider": "codex"}),
                ),
                (
                    2,
                    115,
                    json!({"kind": "reasoning", "text": "thinking about the rollout", "provider": "codex"}),
                ),
            ],
        );
    }

    #[test]
    fn events_are_indexed_by_kind_and_found_newest_first() {
        let dir = super::super::agent_panes::tests::scratch("search-index");
        let mut store = Store::open(&Store::path(&dir, "test")).unwrap();
        sample(&mut store);
        // Prompts, replies, tool calls (name and input strings) and results;
        // notices and permission cards are not indexed.
        assert_eq!(
            find(&mut store, "deploy"),
            [("a1", 3), ("a1", 2), ("a2", 1), ("a1", 1)]
                .map(|(a, e)| (a.to_string(), e))
                .to_vec()
        );
        assert_eq!(find(&mut store, "zeta42"), [("a1".to_string(), 4)]);
        assert_eq!(find(&mut store, "bash ship"), [("a1".to_string(), 3)]);
        assert_eq!(find(&mut store, "rollout"), [("a2".to_string(), 2)]);
        // Case and diacritics fold; a trailing * is a prefix.
        assert_eq!(find(&mut store, "UBERSICHT"), [("a1".to_string(), 1)]);
        assert_eq!(find(&mut store, "zet*").len(), 1);
        assert!(find(&mut store, "zet").is_empty());
        assert!(find(&mut store, "notice").is_empty());
        assert!(find(&mut store, "permission").is_empty());
        // A phrase must be in order.
        assert_eq!(find(&mut store, "\"deploy script\"").len(), 1);
        assert!(find(&mut store, "\"script deploy\"").is_empty());

        // Filters: provider, agents, dates.
        let mut q = |f: &dyn Fn(&mut Query)| {
            let mut query = Query {
                fts: words_query("deploy").unwrap(),
                limit: MAX_LIMIT,
                ..Query::default()
            };
            f(&mut query);
            find_q(&mut store, query).len()
        };
        assert_eq!(q(&|q| q.provider = Some("codex".into())), 1);
        assert_eq!(q(&|q| q.agents = Some(vec!["a1".into()])), 3);
        assert_eq!(q(&|q| q.agents = Some(vec![])), 0);
        assert_eq!(q(&|q| q.since = Some(110)), 2);
        assert_eq!(q(&|q| q.until = Some(110)), 2);

        // The result carries the agent, time and a highlighted snippet.
        let reply = run(
            &mut store.db,
            &Query {
                fts: words_query("zeta42").unwrap(),
                limit: 5,
                ..Query::default()
            },
            &HashMap::from([(
                "a1".to_string(),
                Place {
                    pane: 7,
                    workspace: Some((2, "web".into())),
                },
            )]),
        );
        let hit = &reply["results"][0];
        assert_eq!(hit["label"], "claude-agent");
        assert_eq!(hit["provider"], "claude");
        assert_eq!(hit["kind"], "tool_result");
        assert_eq!(hit["ts"], 130);
        assert_eq!(hit["pane"], 7);
        assert_eq!(hit["workspace"], json!({"id": 2, "name": "web"}));
        assert_eq!(hit["closed"], false);
        assert_eq!(hit["snippet"], "deployed revision zeta42");
        assert_eq!(hit["marks"], json!([[18, 24]]));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn typed_operators_are_text_in_words_mode_and_checked_in_fts_mode() {
        let dir = super::super::agent_panes::tests::scratch("search-escape");
        let mut store = Store::open(&Store::path(&dir, "test")).unwrap();
        store.add_agent("a1", "x", &spec("claude"), 1);
        add(
            &mut store,
            "a1",
            &[(
                1,
                1,
                json!({"kind": "user", "text": "he said \"near\" and NEAR(x y) or text:secret * ^start"}),
            )],
        );
        for typed in [
            "\"",
            "\"\"",
            "he said \"near",
            "NEAR(x y)",
            "NEAR(x y, 2)",
            "text:secret",
            "kind:user",
            "{text}:secret",
            "said AND OR NOT",
            "^start",
            "-he",
            "+he",
            "he*",
            "x*y",
            "'",
            "said)",
            "(said",
            "said:",
            "* said",
            "rowid:1",
            "search:said",
        ] {
            let reply = match words_query(typed) {
                Ok(fts) => run(
                    &mut store.db,
                    &Query {
                        fts,
                        limit: 5,
                        ..Query::default()
                    },
                    &HashMap::new(),
                ),
                Err(_) => continue,
            };
            assert_eq!(reply["ok"], true, "{typed}: {reply}");
        }
        assert_eq!(
            find(&mut store, "text:secret").len(),
            1,
            "a typed column filter is text"
        );
        assert!(
            find(&mut store, "kind:user").is_empty(),
            "and never reaches another column"
        );
        assert_eq!(find(&mut store, "NEAR(x y)").len(), 1);

        // FTS mode: the expression as typed; a mistake is an error, not a crash.
        let mut fts = |expr: &str| {
            run(
                &mut store.db,
                &Query {
                    fts: expr.into(),
                    limit: 5,
                    ..Query::default()
                },
                &HashMap::new(),
            )
        };
        assert_eq!(
            fts("near NOT missing")["results"].as_array().unwrap().len(),
            1
        );
        assert_eq!(
            fts("NEAR(said start, 20)")["results"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
        for bad in [
            "\"unclosed",
            "AND",
            "kind:user",
            "NEAR(",
            "said OR",
            "(",
            "*",
        ] {
            let reply = fts(bad);
            assert_eq!(reply["ok"], false, "{bad}: {reply}");
            assert!(
                reply["error"]
                    .as_str()
                    .unwrap()
                    .starts_with("invalid search syntax"),
                "{bad}: {reply}"
            );
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn pages_follow_the_cursor_without_gaps_or_repeats() {
        let dir = super::super::agent_panes::tests::scratch("search-pages");
        let mut store = Store::open(&Store::path(&dir, "test")).unwrap();
        store.add_agent("a1", "x", &spec("claude"), 1);
        store.add_agent("a2", "x", &spec("claude"), 1);
        // 25 hits, several with the same timestamp across two agents.
        let events: Vec<(u64, u64, Value)> = (1..=15)
            .map(|i| {
                (
                    i,
                    1000 + i / 3,
                    json!({"kind": "text", "text": format!("needle {i}")}),
                )
            })
            .collect();
        add(&mut store, "a1", &events);
        let events: Vec<(u64, u64, Value)> = (1..=10)
            .map(|i| {
                (
                    i,
                    1000 + i / 2,
                    json!({"kind": "user", "text": format!("needle {i}")}),
                )
            })
            .collect();
        add(&mut store, "a2", &events);
        let mut seen = Vec::new();
        let mut cursor = None;
        let mut pages = 0;
        loop {
            let query = Query {
                fts: words_query("needle").unwrap(),
                limit: 7,
                before: cursor.as_deref().map(parse_cursor).transpose().unwrap(),
                ..Query::default()
            };
            let reply = run(&mut store.db, &query, &HashMap::new());
            let results = reply["results"].as_array().unwrap();
            assert!(results.len() <= 7);
            for r in results {
                seen.push((
                    r["ts"].as_i64().unwrap(),
                    r["agent"].as_str().unwrap().to_string(),
                    r["event"].as_i64().unwrap(),
                ));
            }
            pages += 1;
            match reply["next"].as_str() {
                Some(next) => cursor = Some(next.to_string()),
                None => break,
            }
        }
        assert_eq!(pages, 4);
        assert_eq!(seen.len(), 25);
        let mut unique = seen.clone();
        unique.sort();
        unique.dedup();
        assert_eq!(unique.len(), 25, "no result twice");
        assert!(seen.windows(2).all(|w| w[0].0 >= w[1].0), "newest first");
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Terms the index holds, through FTS5's own vocabulary table.
    fn indexed(store: &Store, term: &str) -> bool {
        store
            .db
            .execute_batch("CREATE VIRTUAL TABLE IF NOT EXISTS temp.vocab USING fts5vocab(main, search, 'row')")
            .unwrap();
        store
            .db
            .query_row(
                "SELECT COUNT(*) FROM temp.vocab WHERE term = ?1",
                [term],
                |r| r.get::<_, i64>(0),
            )
            .unwrap()
            > 0
    }

    fn integrity(store: &Store) {
        store
            .db
            .execute(
                "INSERT INTO search(search, rank) VALUES ('integrity-check', 1)",
                [],
            )
            .expect("the index matches the events");
    }

    #[test]
    fn purged_and_pruned_events_leave_the_index_and_the_file() {
        let dir = super::super::agent_panes::tests::scratch("search-purge");
        let path = Store::path(&dir, "test");
        let mut store = Store::open(&path).unwrap();
        store.add_agent("a1", "x", &spec("claude"), 1);
        store.add_agent("a2", "x", &spec("claude"), 1);
        add(
            &mut store,
            "a1",
            &[
                (
                    1,
                    1,
                    json!({"kind": "tool_result", "tool_use_id": "t", "is_error": false,
                          "text": "token qqsecretalphaq"}),
                ),
                (
                    2,
                    2,
                    json!({"kind": "tool_use", "tool_use_id": "t", "name": "Read",
                          "input": {"file_path": "/x/qqsecretinputq"}}),
                ),
            ],
        );
        add(
            &mut store,
            "a2",
            &[(1, 1, json!({"kind": "text", "text": "qqsecretbetaq kept"}))],
        );
        assert!(indexed(&store, "qqsecretalphaq") && indexed(&store, "qqsecretinputq"));
        integrity(&store);

        let on_disk = |needle: &str| {
            ["sqlite", "sqlite-wal"].iter().any(|ext| {
                std::fs::read(path.with_extension(ext))
                    .is_ok_and(|bytes| bytes.windows(needle.len()).any(|w| w == needle.as_bytes()))
            })
        };
        store.purge(Some("a1")).unwrap();
        assert!(find(&mut store, "qqsecretalphaq").is_empty());
        assert!(find(&mut store, "qqsecretinputq").is_empty());
        assert!(
            !indexed(&store, "qqsecretalphaq"),
            "secure-delete took the term out of the index"
        );
        assert!(!indexed(&store, "qqsecretinputq"));
        assert!(
            !on_disk("secretalpha") && !on_disk("secretinput"),
            "no copy in the file or its log"
        );
        assert_eq!(
            find(&mut store, "qqsecretbetaq").len(),
            1,
            "other agents stay searchable"
        );
        integrity(&store);

        store.purge(None).unwrap();
        assert!(find(&mut store, "qqsecretbetaq").is_empty());
        assert!(!indexed(&store, "qqsecretbetaq") && !on_disk("secretbeta"));
        integrity(&store);
        let docs: i64 = store
            .db
            .query_row("SELECT COUNT(*) FROM search_docs", [], |r| r.get(0))
            .unwrap();
        assert_eq!(docs, 0);

        // Events still arrive after a purge and are found again.
        add(
            &mut store,
            "a1",
            &[(3, 3, json!({"kind": "user", "text": "after purge"}))],
        );
        assert_eq!(find(&mut store, "after purge").len(), 1);

        // An event replaced in place is indexed with its new text only.
        add(
            &mut store,
            "a1",
            &[(3, 3, json!({"kind": "user", "text": "replaced text"}))],
        );
        assert!(find(&mut store, "purge").is_empty());
        assert_eq!(find(&mut store, "replaced").len(), 1);
        integrity(&store);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn purging_one_agent_scrubs_a_large_merged_index() {
        let dir = super::super::agent_panes::tests::scratch("search-scrub");
        let path = Store::path(&dir, "test");
        let mut store = Store::open(&path).unwrap();
        store.add_agent("a1", "x", &spec("claude"), 1);
        store.add_agent("a2", "x", &spec("claude"), 1);
        // Enough text that the index spans many leaf pages and segments: a
        // term in every a1 document (a doclist over many pages), a term of
        // its own per a1 document, and a2's documents around them.
        for batch in 0..12u64 {
            let events = |agent: &str| -> Vec<(u64, u64, Value)> {
                (1..=400u64)
                    .map(|i| {
                        let n = batch * 400 + i;
                        let text = if agent == "a1" {
                            format!("qqsharedsecretq qqown{n:05}keyq filler words {n}")
                        } else {
                            format!("plain kept{n:05}text other filler {n}")
                        };
                        (n, n, json!({"kind": "text", "text": text}))
                    })
                    .collect()
            };
            add(&mut store, "a1", &events("a1"));
            add(&mut store, "a2", &events("a2"));
        }
        let leaves: i64 = store
            .db
            .query_row("SELECT COUNT(*) FROM search_data", [], |r| r.get(0))
            .unwrap();
        assert!(leaves > 40, "a multi-page index: {leaves} pages");
        // Merge the segments into one, as FTS5 does over time.
        store
            .db
            .execute("INSERT INTO search(search) VALUES ('optimize')", [])
            .unwrap();
        assert_eq!(find(&mut store, "qqsharedsecretq").len(), MAX_LIMIT);
        integrity(&store);
        let on_disk = |needle: &str| {
            ["sqlite", "sqlite-wal"].iter().any(|ext| {
                std::fs::read(path.with_extension(ext))
                    .is_ok_and(|bytes| bytes.windows(needle.len()).any(|w| w == needle.as_bytes()))
            })
        };
        assert!(
            on_disk("sharedsecret") && on_disk("keyq"),
            "the check sees them"
        );

        store.purge(Some("a1")).unwrap();
        assert!(find(&mut store, "qqsharedsecretq").is_empty());
        assert!(!indexed(&store, "qqsharedsecretq"));
        assert!(!indexed(&store, "qqown01234keyq"));
        integrity(&store);
        assert!(
            !on_disk("sharedsecret") && !on_disk("keyq"),
            "no copy in the file or its log"
        );
        assert_eq!(find(&mut store, "kept01234text").len(), 1, "a2 is kept");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn pruning_and_closed_agents_keep_the_index_in_step() {
        let dir = super::super::agent_panes::tests::scratch("search-prune");
        let path = Store::path(&dir, "test");
        let mut store = Store::open(&path).unwrap();
        store.add_agent("a1", "x", &spec("claude"), 1);
        store.add_agent("old", "x", &spec("claude"), 1);
        add(
            &mut store,
            "old",
            &[(1, 1, json!({"kind": "user", "text": "ancient words"}))],
        );
        store.close_agent("old", 1);
        let events: Vec<(u64, u64, Value)> = (1..=super::super::store::KEEP_EVENTS + 1000)
            .map(|i| (i, i, json!({"kind": "text", "text": format!("w{i}")})))
            .collect();
        for chunk in events.chunks(1000) {
            add(&mut store, "a1", chunk);
        }
        assert!(find(&mut store, "w1").is_empty(), "pruned with its event");
        assert!(find(&mut store, "w1000").is_empty());
        assert_eq!(find(&mut store, "w1001").len(), 1);
        integrity(&store);
        // Reopening drops agents closed more than 30 days ago, and their index.
        drop(store);
        let mut store = Store::open(&path).unwrap();
        assert!(find(&mut store, "ancient").is_empty());
        integrity(&store);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A store as an older perch left it: version 2 (#55), 3 (#31) or 4
    /// (#26), with three events, one of them malformed.
    fn older_store(path: &Path, version: i64) {
        let db = Connection::open(path).unwrap();
        db.execute_batch(
            "CREATE TABLE agents (id TEXT PRIMARY KEY, label TEXT NOT NULL, provider TEXT NOT NULL,
                 program TEXT NOT NULL, cwd TEXT, model TEXT, permission_mode TEXT NOT NULL,
                 session_id TEXT, created_ms INTEGER NOT NULL, closed_ms INTEGER, legs TEXT);
             CREATE TABLE events (agent TEXT NOT NULL, id INTEGER NOT NULL, ts INTEGER NOT NULL,
                 kind TEXT NOT NULL, body TEXT NOT NULL, PRIMARY KEY (agent, id)) WITHOUT ROWID;
             CREATE TABLE pending (agent TEXT NOT NULL, request_id TEXT NOT NULL,
                 event INTEGER NOT NULL, PRIMARY KEY (agent, request_id)) WITHOUT ROWID;
             INSERT INTO agents VALUES ('a1', 'x', 'claude', '[]', '/tmp', NULL, 'default', NULL, 1, NULL, NULL);
             INSERT INTO events VALUES ('a1', 1, 5, 'user', '{\"kind\":\"user\",\"text\":\"legacy prompt\",\"provider\":\"claude\"}');
             INSERT INTO events VALUES ('a1', 2, 6, 'text', 'not json at all');
             INSERT INTO events VALUES ('a1', 3, 7, 'tool_use', '{\"kind\":\"tool_use\",\"name\":\"Bash\",\"input\":{\"command\":\"legacy command\"}}');",
        )
        .unwrap();
        if version >= 3 {
            db.execute_batch("ALTER TABLE agents ADD COLUMN parked_limit TEXT;")
                .unwrap();
        }
        if version >= 4 {
            db.execute_batch(
                "CREATE TABLE schedules (id INTEGER PRIMARY KEY, body TEXT NOT NULL);
                 CREATE TABLE runs (id INTEGER PRIMARY KEY, schedule INTEGER NOT NULL, body TEXT NOT NULL);
                 CREATE TABLE meta (key TEXT PRIMARY KEY, value INTEGER NOT NULL);
                 INSERT INTO schedules VALUES (7, '{}');
                 INSERT INTO meta VALUES ('next_schedule_id', 9);",
            )
            .unwrap();
        }
        db.pragma_update(None, "user_version", version).unwrap();
    }

    fn version(store: &Store) -> i64 {
        store
            .db
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap()
    }

    #[test]
    fn an_older_store_is_indexed_once_on_open() {
        for from in [2, 3, 4] {
            let dir = super::super::agent_panes::tests::scratch(&format!("search-migrate-{from}"));
            let path = Store::path(&dir, "test");
            older_store(&path, from);
            let mut store = Store::open(&path).unwrap();
            assert_eq!(
                find(&mut store, "legacy"),
                [("a1".to_string(), 3), ("a1".to_string(), 1)],
                "from version {from}"
            );
            assert_eq!(version(&store), 11);
            assert!(store.db.prepare("SELECT plan, queue FROM agents").is_ok());
            assert!(
                store.db.prepare("SELECT meters FROM agents").is_ok(),
                "the meters column (#45) is added too"
            );
            assert!(
                store.db.prepare("SELECT links FROM agents").is_ok(),
                "and the links column (#57)"
            );
            assert!(
                store.db.prepare("SELECT profile FROM agents").is_ok(),
                "and the profile column (#34)"
            );
            integrity(&store);
            if from == 4 {
                assert_eq!(store.schedules(), ["{}"], "schedules are kept");
                assert_eq!(store.next_schedule_id(), Some(9));
            }
            drop(store);
            // Again, as after an older perch set the version back: nothing doubles.
            Connection::open(&path)
                .unwrap()
                .pragma_update(None, "user_version", from)
                .unwrap();
            let mut store = Store::open(&path).unwrap();
            assert_eq!(find(&mut store, "legacy").len(), 2);
            let docs: i64 = store
                .db
                .query_row("SELECT COUNT(*) FROM search_docs", [], |r| r.get(0))
                .unwrap();
            assert_eq!(docs, 2, "the malformed event is skipped, not an error");
            integrity(&store);
            // The malformed event can still be deleted.
            store.purge(Some("a1")).unwrap();
            integrity(&store);
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[test]
    fn a_migration_cut_short_goes_on_at_the_next_start() {
        let dir = super::super::agent_panes::tests::scratch("search-migrate-resume");
        let path = Store::path(&dir, "test");
        older_store(&path, 4);
        {
            let db = Connection::open(&path).unwrap();
            for agent in ["a0", "a2", "b"] {
                for id in 1..=7 {
                    db.execute(
                        "INSERT INTO events VALUES (?1, ?2, ?2, 'text', ?3)",
                        params![
                            agent,
                            id,
                            json!({"kind": "text", "text": format!("word{agent}x{id}")})
                                .to_string()
                        ],
                    )
                    .unwrap();
                }
            }
        }
        // 24 events, 4 per batch: two batches, then the daemon stops.
        let mut db = Connection::open(&path).unwrap();
        db.execute_batch(&schema()).unwrap();
        assert!(!fill(&mut db, 4, Some(2)).unwrap());
        let docs = |db: &Connection| -> i64 {
            db.query_row("SELECT COUNT(*) FROM search_docs", [], |r| r.get(0))
                .unwrap()
        };
        assert_eq!(docs(&db), 8, "a0's seven events and a1's first");
        // Started again, it walks the indexed events without adding them
        // and goes on after them: the third batch is new.
        assert!(!fill(&mut db, 4, Some(3)).unwrap());
        assert_eq!(
            docs(&db),
            11,
            "a1's other two (one malformed), a2's first two"
        );
        drop(db);
        // The next start finishes the rest: each event once.
        let mut store = Store::open(&path).unwrap();
        assert_eq!(version(&store), 11);
        assert_eq!(docs(&store.db), 23, "24 events, one malformed");
        for agent in ["a0", "a2", "b"] {
            for id in 1..=7 {
                assert_eq!(find(&mut store, &format!("word{agent}x{id}")).len(), 1);
            }
        }
        assert_eq!(find(&mut store, "legacy").len(), 2);
        integrity(&store);
        // Batches of one, over a store that is already indexed: nothing changes.
        assert!(fill(&mut store.db, 1, None).unwrap());
        assert_eq!(docs(&store.db), 23);
        integrity(&store);
        let _ = std::fs::remove_dir_all(dir);
    }

    fn request(h: &mut super::super::agent_panes::tests::Harness, req: Value) -> Value {
        let req: crate::proto::Request = serde_json::from_value(req).unwrap();
        h.server.request(req)
    }

    #[test]
    fn agents_are_searched_with_their_pane_and_purge_takes_them_out() {
        use super::super::agent_panes::tests::Harness;
        use crate::proto::AgentState;
        let mut h = Harness::with_store("search-agents");
        let pane = h.new_agent();
        let other = h.new_agent();
        for (p, text) in [
            (pane, "find the qqalpha bug"),
            (other, "qqalpha in another agent"),
        ] {
            h.server.agent_prompt(p, text).unwrap();
            h.pump("reply", |s| s.panes[&p].state == AgentState::Done);
        }
        let reply = request(&mut h, json!({"op": "search", "query": "qqalpha"}));
        let results = reply["results"].as_array().unwrap();
        // Each agent: the prompt and the echoed reply.
        assert_eq!(results.len(), 4, "{reply}");
        let mine: Vec<&Value> = results.iter().filter(|r| r["pane"] == pane).collect();
        assert_eq!(mine.len(), 2);
        let kinds: Vec<&str> = mine.iter().map(|r| r["kind"].as_str().unwrap()).collect();
        assert_eq!(kinds, ["text", "user"], "newest first");
        let ws = h.server.ws_of(pane).unwrap();
        assert_eq!(mine[0]["workspace"]["id"], h.server.workspaces[ws].id);
        assert_eq!(mine[0]["workspace"]["name"], h.server.ws_name(ws));
        assert_eq!(mine[0]["provider"], "claude");
        assert_eq!(mine[0]["label"], "fake-agent");
        assert_eq!(
            mine[0]["agent"],
            h.server.panes[&pane].agent.as_ref().unwrap().id
        );

        // Filters by pane, workspace (id or name) and provider.
        let n = |h: &mut Harness, extra: Value| {
            let mut req = json!({"op": "search", "query": "qqalpha"});
            req.as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            let reply = request(h, req);
            reply["results"]
                .as_array()
                .map(Vec::len)
                .unwrap_or_else(|| panic!("{reply}"))
        };
        assert_eq!(n(&mut h, json!({"pane": other})), 2);
        let ws_id = h.server.workspaces[ws].id.to_string();
        assert_eq!(n(&mut h, json!({"workspace": ws_id})), 2);
        let ws_name = h.server.ws_name(ws);
        assert_eq!(n(&mut h, json!({"workspace": ws_name})), 2);
        assert_eq!(n(&mut h, json!({"pane": other, "workspace": ws_id})), 0);
        assert_eq!(n(&mut h, json!({"provider": "codex"})), 0);
        assert_eq!(n(&mut h, json!({"limit": 1})), 1);
        let bad = request(
            &mut h,
            json!({"op": "search", "query": "x", "workspace": "nope"}),
        );
        assert_eq!(bad["ok"], false);
        let bad = request(&mut h, json!({"op": "search", "query": "x", "mode": "sql"}));
        assert_eq!(bad["ok"], false);
        let long = "x".repeat(MAX_QUERY + 1);
        let bad = request(&mut h, json!({"op": "search", "query": long}));
        assert!(bad["error"].as_str().unwrap().contains("longer"), "{bad}");

        // The search thread answers the same, on its own connection.
        let (send, answer) = mpsc::channel();
        let req: crate::proto::SearchReq =
            serde_json::from_value(json!({"query": "qqalpha", "pane": pane})).unwrap();
        assert!(h.server.search_async(req, Reply::Line(send)).is_none());
        let threaded = answer
            .recv_timeout(std::time::Duration::from_secs(5))
            .unwrap();
        assert_eq!(threaded["results"], json!(mine), "{threaded}");

        // Purging one agent takes its events out of the results; the other stays.
        let purged = request(&mut h, json!({"op": "agents_purge", "pane": pane}));
        assert_eq!(purged["ok"], true, "{purged}");
        assert_eq!(n(&mut h, json!({})), 2);
        assert_eq!(n(&mut h, json!({"pane": pane})), 0);
        let purged = request(&mut h, json!({"op": "agents_purge", "all": true}));
        assert_eq!(purged["ok"], true, "{purged}");
        assert_eq!(n(&mut h, json!({})), 0);

        // Closed agents stay searchable (no pane any more) until they expire.
        h.server.agent_prompt(other, "qqomega after").unwrap();
        h.pump("reply", |s| s.panes[&other].state == AgentState::Done);
        h.server.close_pane(other);
        let reply = request(&mut h, json!({"op": "search", "query": "qqomega"}));
        let hit = &reply["results"][0];
        assert_eq!(hit["closed"], true, "{reply}");
        assert!(hit["pane"].is_null() && hit["workspace"].is_null());
    }

    #[test]
    fn prefixes_need_two_letters_and_fts_terms_are_capped() {
        for short in ["a*", "x-a*", "ok b*", "\u{fc}*", "1*"] {
            let error = words_query(short).unwrap_err();
            assert!(error.contains("prefix"), "{short}: {error}");
        }
        assert_eq!(words_query("ab*").unwrap(), r#""ab"*"#);
        assert_eq!(words_query("x-ab*").unwrap(), r#""x-ab"*"#);
        // A lone star is no prefix, and a star inside a word is text.
        assert_eq!(words_query("ab *").unwrap(), r#""ab""#);
        assert_eq!(words_query("x*y").unwrap(), r#""x*y""#);

        for ok in [
            "ab* OR cd*",
            "deploy NOT staging",
            "NEAR(alpha beta, 10)",
            "\"exact phrase\" AND more",
            "\"two words\"*",
            "text:secret",
        ] {
            assert!(check_fts(ok).is_ok(), "{ok}");
        }
        for short in ["a*", "ab OR c*", "\"foo b\"*", "NEAR(a* bc)", "^x*"] {
            let error = check_fts(short).unwrap_err();
            assert!(error.contains("prefix"), "{short}: {error}");
        }
        assert!(check_fts("  ").is_err());
        let many = vec!["w"; MAX_TERMS + 1].join(" OR ");
        assert!(check_fts(&many).unwrap_err().contains("at most"));
        let quoted = vec!["\"w\""; MAX_TERMS + 1].join(" ");
        assert!(check_fts(&quoted).is_err());
        let fine = vec!["w"; MAX_TERMS].join(" OR ");
        assert!(check_fts(&fine).is_ok());
    }

    #[test]
    fn a_slow_search_is_interrupted_at_the_deadline() {
        let dir = super::super::agent_panes::tests::scratch("search-deadline");
        let mut store = Store::open(&Store::path(&dir, "test")).unwrap();
        store.add_agent("a1", "x", &spec("claude"), 1);
        // 4000 documents of 30 distinct words each: every prefix below
        // expands to thousands of terms and matches every document.
        let events: Vec<(u64, u64, Value)> = (1..=4000u64)
            .map(|i| {
                let text: Vec<String> = (0..30u64)
                    .map(|w| format!("q{}{}", (b'a' + (w % 26) as u8) as char, i * 31 + w))
                    .collect();
                (i, i, json!({"kind": "text", "text": text.join(" ")}))
            })
            .collect();
        for chunk in events.chunks(1000) {
            add(&mut store, "a1", chunk);
        }
        let fts = (0..26u8)
            .map(|c| format!("q{}*", (b'a' + c) as char))
            .collect::<Vec<_>>()
            .join(" OR ");
        check_fts(&fts).unwrap();
        let query = Query {
            fts,
            limit: MAX_LIMIT,
            ..Query::default()
        };
        // The full runs get room: on a loaded machine this query can take
        // longer than the normal deadline, and only the cut below is timed.
        let room = Duration::from_secs(60);
        let started = Instant::now();
        let full = run_within(&mut store.db, &query, &HashMap::new(), room);
        let took = started.elapsed();
        assert_eq!(full["ok"], true, "{full}");
        assert_eq!(full["results"].as_array().unwrap().len(), MAX_LIMIT);
        let tiny = Duration::from_micros(200);
        assert!(
            took > tiny * 5,
            "the query is slow enough to test: {took:?}"
        );
        let cut = run_within(&mut store.db, &query, &HashMap::new(), tiny);
        assert_eq!(cut["ok"], false, "{cut}");
        assert_eq!(cut["error"], "search took too long, narrow the query");
        // The connection is fine afterwards, with a deadline again.
        assert_eq!(
            run_within(&mut store.db, &query, &HashMap::new(), room)["ok"],
            true
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn cursors_parse_strictly() {
        assert_eq!(parse_cursor("1700-42").unwrap(), (1700, 42));
        for bad in [
            "",
            "1700",
            "a-1",
            "1--2",
            "-1-2",
            "1-2-3",
            "99999999999999999999-1",
        ] {
            assert!(parse_cursor(bad).is_err(), "{bad}");
        }
    }
}
