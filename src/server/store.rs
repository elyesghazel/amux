//! The agent event store: one SQLite file per environment in the private
//! state dir. Agent panes outlive the daemon through it: every event is kept
//! with its per-agent id, so a client resumes from its last id and a
//! restarted daemon brings the panes back and resumes their sessions.
//!
//! Only the actor thread touches it. A failing write is reported once and the
//! daemon carries on with memory only; the store never takes the daemon down.

use std::collections::HashMap;
use std::fs::{OpenOptions, Permissions};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, Result};
use rusqlite::{Connection, params};

use super::agent::{AgentPane, AgentSpec, valid_session_id};

/// Events kept per agent; older ones are pruned.
pub(super) const KEEP_EVENTS: u64 = 50_000;
/// Prune every this many events.
const PRUNE_EVERY: u64 = 1_000;
/// Closed agents are kept this long (for later history search), then dropped.
const KEEP_CLOSED_MS: i64 = 30 * 24 * 3600 * 1000;
/// Bytes of events kept per agent, with their searchable text (#29); the
/// oldest go first. With 32 KiB texts and 256 KiB permission inputs, the
/// event count alone doesn't bound it.
const KEEP_BYTES: u64 = 64 << 20;
/// Check an agent's total after about this many new bytes.
const CHECK_BYTES_EVERY: u64 = 1 << 20;

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS agents (
    id TEXT PRIMARY KEY,
    label TEXT NOT NULL,
    provider TEXT NOT NULL,
    program TEXT NOT NULL,
    cwd TEXT,
    model TEXT,
    permission_mode TEXT NOT NULL,
    session_id TEXT,
    created_ms INTEGER NOT NULL,
    closed_ms INTEGER
);
CREATE TABLE IF NOT EXISTS events (
    agent TEXT NOT NULL,
    id INTEGER NOT NULL,
    ts INTEGER NOT NULL,
    kind TEXT NOT NULL,
    body TEXT NOT NULL,
    PRIMARY KEY (agent, id)
) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS pending (
    agent TEXT NOT NULL,
    request_id TEXT NOT NULL,
    event INTEGER NOT NULL,
    PRIMARY KEY (agent, request_id)
) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS schedules (
    id INTEGER PRIMARY KEY,
    body TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS runs (
    id INTEGER PRIMARY KEY,
    schedule INTEGER NOT NULL,
    body TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS runs_by_schedule ON runs (schedule, id);
CREATE TABLE IF NOT EXISTS watchers (
    id INTEGER PRIMARY KEY,
    body TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS watch_items (
    id INTEGER PRIMARY KEY,
    watcher INTEGER NOT NULL,
    body TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS meta (
    key TEXT PRIMARY KEY,
    value INTEGER NOT NULL
);
";

/// How long a write or a purge's checkpoint waits for the search thread.
const BUSY: std::time::Duration = std::time::Duration::from_secs(5);

/// Schema version: 2 added `agents.legs` (#55), 3 `agents.parked_limit`
/// (#31), 4 the schedules (#26), 5 the search index (#29), 6 `agents.meters`
/// (#45), 7 `agents.links` (#57), 8 `agents.profile` (#34), 9 `agents.plan`
/// (#46), 10 `agents.queue` (#80), 11 the history export feed (#114).
/// Version 12 adds the native Codex fork boundary (#81).
const VERSION: i64 = 12;
/// Pre-profile daemons reject this provider instead of resuming the session
/// with the ordinary Claude preset. Current readers require its binding.
const PROFILE_PROVIDER: &str = "claude-profile";

/// An agent that was open when the daemon stopped.
pub struct StoredAgent {
    pub id: String,
    pub label: String,
    pub spec: AgentSpec,
    pub session_id: Option<String>,
    pub last_id: u64,
    pub codex_fork: Option<String>,
    /// Requests that were open: nobody can answer them any more.
    pub pending: Vec<String>,
    /// The current preset and the parked providers after a handoff (#55), as JSON.
    pub legs: Option<String>,
    /// The usage limit the agent is parked at (#31), as `AgentLimit` JSON.
    pub limit: Option<String>,
    /// The agent's meters (`proto::AgentMeters`), as JSON.
    pub meters: Option<String>,
    /// The agent's todo list (`proto::AgentPlan`, #46), as JSON.
    pub plan: Option<String>,
    /// Prompts waiting for a turn (`Vec<proto::QueuedPrompt>`, #80), as JSON.
    pub queue: Option<String>,
    /// Continued in / from another thread (#57, `agent::Links`), as JSON.
    pub links: Option<String>,
    pub last_activity_ms: u64,
    /// The profile and thread a profile session belongs to (#34), as JSON.
    pub profile: Option<String>,
}

pub struct Store {
    pub(super) db: Connection,
    /// Where the file is, for the search thread's own connection.
    pub path: PathBuf,
    failed: bool,
    /// Bytes appended per agent since its total was last checked.
    unchecked: HashMap<String, u64>,
    keep_bytes: u64,
    check_every: u64,
}

/// One numbered event, as `agent_emit` hands it over.
pub struct Row<'a> {
    pub id: u64,
    pub ts: u64,
    pub kind: &'a str,
    pub body: &'a str,
}

impl Store {
    /// The store of environment `env` in `dir` (which must already be 0700).
    pub fn path(dir: &Path, env: &str) -> PathBuf {
        dir.join(format!("agents-{env}.sqlite"))
    }

    /// Open or create the store. The file is created 0600 (or tightened to
    /// it) before SQLite opens it; SQLite gives its -wal and -shm files the
    /// same mode.
    pub fn open(path: &Path) -> Result<Self> {
        let file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(path)
            .with_context(|| format!("opening {}", path.display()))?;
        if file.metadata()?.permissions().mode() & 0o7777 != 0o600 {
            file.set_permissions(Permissions::from_mode(0o600))?;
        }
        drop(file);
        let mut db =
            Connection::open(path).with_context(|| format!("opening {}", path.display()))?;
        db.pragma_update(None, "journal_mode", "WAL")?;
        db.pragma_update(None, "synchronous", "NORMAL")?;
        // Deleted events are overwritten with zeros, not left in free pages.
        db.pragma_update(None, "secure_delete", "ON")?;
        // An event replaced in place leaves the search index through the
        // delete trigger too.
        db.pragma_update(None, "recursive_triggers", "ON")?;
        // The search thread reads in parallel; a checkpoint waits for it.
        db.busy_timeout(BUSY)?;
        let version: i64 = db.query_row("PRAGMA user_version", [], |row| row.get(0))?;
        // A newer perch may keep limits on an agent that this one would not
        // read, and so would bring it back without them.
        anyhow::ensure!(
            version <= VERSION,
            "{} was written by a newer perch (store version {version}, this one reads up to {VERSION})",
            path.display()
        );
        db.execute_batch(SCHEMA)
            .context("creating the agent store")?;
        // Version 2 (#55): the providers a thread was handed between.
        let has_legs = db
            .prepare("SELECT 1 FROM pragma_table_info('agents') WHERE name = 'legs'")?
            .exists([])?;
        if !has_legs {
            db.execute_batch("ALTER TABLE agents ADD COLUMN legs TEXT;")
                .context("upgrading the agent store")?;
        }
        // Version 3 (#31): the usage limit an agent is parked at.
        let has_limit = db
            .prepare("SELECT 1 FROM pragma_table_info('agents') WHERE name = 'parked_limit'")?
            .exists([])?;
        if !has_limit {
            db.execute_batch("ALTER TABLE agents ADD COLUMN parked_limit TEXT;")
                .context("upgrading the agent store")?;
        }
        // Version 4: schedule ids are never reused, so the next one is kept
        // (from the highest id still known when upgrading).
        db.execute(
            "INSERT OR IGNORE INTO meta (key, value) SELECT 'next_schedule_id',
                 1 + MAX(COALESCE((SELECT MAX(id) FROM schedules), 0),
                         COALESCE((SELECT MAX(schedule) FROM runs), 0))",
            [],
        )
        .context("upgrading the agent store")?;
        // Version 6 (#45): each agent's context, cost and run time.
        let has_meters = db
            .prepare("SELECT 1 FROM pragma_table_info('agents') WHERE name = 'meters'")?
            .exists([])?;
        if !has_meters {
            db.execute_batch("ALTER TABLE agents ADD COLUMN meters TEXT;")
                .context("upgrading the agent store")?;
        }
        // Version 7 (#57): the links between a thread and its continuation.
        let has_links = db
            .prepare("SELECT 1 FROM pragma_table_info('agents') WHERE name = 'links'")?
            .exists([])?;
        if !has_links {
            db.execute_batch("ALTER TABLE agents ADD COLUMN links TEXT;")
                .context("upgrading the agent store")?;
        }
        // Version 8 (#34): the profile sessions and the threads they belong to.
        let has_profile = db
            .prepare("SELECT 1 FROM pragma_table_info('agents') WHERE name = 'profile'")?
            .exists([])?;
        if !has_profile {
            db.execute_batch("ALTER TABLE agents ADD COLUMN profile TEXT;")
                .context("upgrading the agent store")?;
        }
        // Version 9 (#46): the agent's todo list.
        let has_plan = db
            .prepare("SELECT 1 FROM pragma_table_info('agents') WHERE name = 'plan'")?
            .exists([])?;
        if !has_plan {
            db.execute_batch("ALTER TABLE agents ADD COLUMN plan TEXT;")
                .context("upgrading the agent store")?;
        }
        // Version 10 (#80): prompts waiting for a turn.
        let has_queue = db
            .prepare("SELECT 1 FROM pragma_table_info('agents') WHERE name = 'queue'")?
            .exists([])?;
        if !has_queue {
            db.execute_batch("ALTER TABLE agents ADD COLUMN queue TEXT;")
                .context("upgrading the agent store")?;
        }
        // Version 5 (#29): the search index, built from the events already
        // stored, in batches. The version is set once every event is in, so
        // a start cut short goes on at the next one; an older perch that set
        // the version back only makes the next start look over them again.
        if version < 5 {
            super::search::migrate(&mut db).context("building the search index")?;
        }
        if version < 11 {
            super::history::migrate(&mut db).context("building the history export feed")?;
        }
        if version < VERSION {
            let tx = db.transaction()?;
            let has_fork = tx
                .prepare("SELECT 1 FROM pragma_table_info('agents') WHERE name = 'codex_fork'")?
                .exists([])?;
            if !has_fork {
                tx.execute_batch("ALTER TABLE agents ADD COLUMN codex_fork TEXT;")?;
            }
            tx.pragma_update(None, "user_version", VERSION)?;
            tx.commit().context("upgrading the agent store")?;
        }
        let store = Self {
            db,
            path: path.to_path_buf(),
            failed: false,
            unchecked: HashMap::new(),
            keep_bytes: KEEP_BYTES,
            check_every: CHECK_BYTES_EVERY,
        };
        store.prune_closed()?;
        Ok(store)
    }

    /// Report the first failure only; a broken disk shouldn't flood the log.
    /// Errors name the operation, never the data.
    fn check<T>(&mut self, what: &str, result: rusqlite::Result<T>) -> Option<T> {
        match result {
            Ok(value) => Some(value),
            Err(error) => {
                if !self.failed {
                    self.failed = true;
                    eprintln!("perch: agent store: {what} failed ({error}); continuing in memory");
                }
                None
            }
        }
    }

    pub fn add_agent(&mut self, id: &str, label: &str, spec: &AgentSpec, now_ms: u64) {
        let result = self.insert_agent(id, label, spec, None, now_ms);
        self.check("adding an agent", result);
    }

    fn insert_agent(
        &self,
        id: &str,
        label: &str,
        spec: &AgentSpec,
        profile: Option<&str>,
        now_ms: u64,
    ) -> rusqlite::Result<usize> {
        let program = serde_json::to_string(&spec.program).unwrap_or_else(|_| "[]".into());
        let provider = profile.map_or(spec.provider.as_str(), |_| PROFILE_PROVIDER);
        self.db.execute(
            "INSERT OR REPLACE INTO agents
             (id, label, provider, program, cwd, model, permission_mode, session_id, created_ms,
              profile)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, NULL, ?8, ?9)",
            params![
                id,
                label,
                provider,
                program,
                spec.cwd.as_ref().map(|p| p.display().to_string()),
                spec.model,
                spec.permission_mode,
                now_ms as i64,
                profile,
            ],
        )
    }

    /// Save a fork boundary and the display transcript together. A restart
    /// either sees both or sees no fork pane to resume.
    pub(super) fn add_codex_fork(
        &mut self,
        agent: &AgentPane,
        label: &str,
        created_ms: u64,
        rows: &[Row<'_>],
    ) -> bool {
        let Some(point) = agent.codex_fork.as_ref() else {
            return false;
        };
        let Ok(point) = serde_json::to_string(point) else {
            return false;
        };
        let result = (|| {
            let tx = self.db.unchecked_transaction()?;
            if tx
                .prepare("SELECT 1 FROM agents WHERE id = ?1")?
                .exists([&agent.id])?
            {
                return Err(rusqlite::Error::InvalidQuery);
            }
            self.insert_agent(&agent.id, label, &agent.spec, None, created_ms)?;
            tx.execute(
                "UPDATE agents SET codex_fork = ?2 WHERE id = ?1",
                params![agent.id, point],
            )?;
            Self::insert_rows(&tx, &agent.id, rows)?;
            tx.commit()
        })();
        self.check("saving the fork history", result).is_some()
    }

    /// The provider has verified its fork. Persist its ID before dispatching
    /// any queued text. The anchor stays as a marker for strict resumption.
    pub(super) fn finish_codex_fork(&mut self, agent: &str, session: &str) -> bool {
        if !valid_session_id(session) {
            return false;
        }
        let result = self.db.execute(
            "UPDATE agents SET session_id = ?2
             WHERE id = ?1 AND session_id IS NULL AND codex_fork IS NOT NULL AND closed_ms IS NULL",
            params![agent, session],
        );
        self.check("saving the verified fork session", result) == Some(1)
    }

    pub fn set_session(&mut self, agent: &str, session: Option<&str>) {
        let session = session.filter(|s| valid_session_id(s));
        let result = self.db.execute(
            "UPDATE agents SET session_id = ?2 WHERE id = ?1",
            params![agent, session],
        );
        self.check("saving a session id", result);
    }

    pub fn set_meters(&mut self, agent: &str, meters: &str) {
        let result = self.db.execute(
            "UPDATE agents SET meters = ?2 WHERE id = ?1",
            params![agent, meters],
        );
        self.check("saving an agent's meters", result);
    }

    pub fn set_plan(&mut self, agent: &str, plan: Option<&str>) {
        let result = self.db.execute(
            "UPDATE agents SET plan = ?2 WHERE id = ?1",
            params![agent, plan],
        );
        self.check("saving an agent's plan", result);
    }

    pub fn set_queue(&mut self, agent: &str, queue: Option<&str>) {
        let result = self.db.execute(
            "UPDATE agents SET queue = ?2 WHERE id = ?1",
            params![agent, queue],
        );
        self.check("saving an agent's queue", result);
    }

    /// The agent moved to another provider (#55): its current provider and
    /// settings, its session, and the providers it can switch back to.
    pub fn set_provider(
        &mut self,
        agent: &str,
        spec: &AgentSpec,
        session: Option<&str>,
        legs: &str,
    ) {
        let program = serde_json::to_string(&spec.program).unwrap_or_else(|_| "[]".into());
        let session = session.filter(|s| valid_session_id(s));
        let result = self.db.execute(
            "UPDATE agents SET provider = ?2, program = ?3, model = ?4, permission_mode = ?5,
                 session_id = ?6, legs = ?7, parked_limit = NULL WHERE id = ?1",
            params![
                agent,
                spec.provider,
                program,
                spec.model,
                spec.permission_mode,
                session,
                legs
            ],
        );
        self.check("saving a handoff", result);
    }

    /// The usage limit `agent` is parked at (#31), or None once it goes on.
    /// The permission mode a client switched `agent` to (#62). A restored
    /// agent takes its preset's mode; this only lets it say what changed.
    pub fn set_links(&mut self, agent: &str, links: &str) -> bool {
        let result = self.db.execute(
            "UPDATE agents SET links = ?2 WHERE id = ?1",
            params![agent, links],
        );
        self.check("saving thread state", result) == Some(1)
    }

    /// Record a profile session (#34), its row and binding in one write: a
    /// row without the binding would come back without the profile's limits.
    /// Whether it was saved.
    pub fn add_profile_agent(
        &mut self,
        id: &str,
        label: &str,
        spec: &AgentSpec,
        profile: &str,
        now_ms: u64,
    ) -> bool {
        let result = self.insert_agent(id, label, spec, Some(profile), now_ms);
        self.check("adding a profile session", result) == Some(1)
    }

    /// The closed session with this binding, the latest closed one.
    pub fn closed_profile_agent(&mut self, profile: &str) -> Option<StoredAgent> {
        self.load_agents(
            "closed_ms IS NOT NULL AND profile = ?1 ORDER BY closed_ms DESC LIMIT 1",
            &[&profile],
        )
        .pop()
    }

    /// A closed agent is open again (#34): a restart brings it back.
    pub fn reopen_profile(&mut self, agent: &str, links: &str) -> bool {
        let result = self.db.execute(
            "UPDATE agents SET closed_ms = NULL, links = ?2 WHERE id = ?1 AND closed_ms IS NOT NULL",
            params![agent, links],
        );
        self.check("reopening a profile session", result) == Some(1)
    }

    pub fn set_mode(&mut self, agent: &str, mode: &str) {
        let result = self.db.execute(
            "UPDATE agents SET permission_mode = ?2 WHERE id = ?1",
            params![agent, mode],
        );
        self.check("saving a permission mode", result);
    }

    pub fn set_model(&mut self, agent: &str, model: Option<&str>) {
        let result = self.db.execute(
            "UPDATE agents SET model = ?2 WHERE id = ?1",
            params![agent, model],
        );
        self.check("saving a model", result);
    }

    pub fn set_limit(&mut self, agent: &str, limit: Option<&str>) {
        let result = self.db.execute(
            "UPDATE agents SET parked_limit = ?2 WHERE id = ?1",
            params![agent, limit],
        );
        self.check("saving a usage limit", result);
    }

    /// Append numbered events and track which permission requests are open,
    /// in one transaction.
    pub fn append(&mut self, agent: &str, rows: &[Row], opened: &[(&str, u64)], closed: &[&str]) {
        if rows.is_empty() {
            return;
        }
        let mut pruned = false;
        let result = (|| {
            let tx = self.db.transaction()?;
            {
                Self::insert_rows(&tx, agent, rows)?;
                for (request, event) in opened {
                    tx.execute(
                        "INSERT OR REPLACE INTO pending (agent, request_id, event) VALUES (?1, ?2, ?3)",
                        params![agent, request, *event as i64],
                    )?;
                }
                for request in closed {
                    tx.execute(
                        "DELETE FROM pending WHERE agent = ?1 AND request_id = ?2",
                        params![agent, request],
                    )?;
                }
                let crossed = rows.iter().any(|r| r.id % PRUNE_EVERY == 0);
                let last = rows.last().map_or(0, |r| r.id);
                if crossed && last > KEEP_EVENTS {
                    pruned = tx.execute(
                        "DELETE FROM events WHERE agent = ?1 AND id <= ?2",
                        params![agent, (last - KEEP_EVENTS) as i64],
                    )? > 0;
                }
            }
            tx.commit()
        })();
        self.check("saving agent events", result);
        if pruned {
            let result = self.truncate_log(false);
            self.check("emptying the write-ahead log", result);
        }
        let added: u64 = rows.iter().map(|r| r.body.len() as u64).sum();
        let unchecked = self.unchecked.entry(agent.to_string()).or_default();
        *unchecked += added;
        if *unchecked >= self.check_every {
            self.unchecked.remove(agent);
            let result = self.cap_bytes(agent);
            self.check("pruning agent events", result);
        }
    }

    fn insert_rows(db: &Connection, agent: &str, rows: &[Row<'_>]) -> rusqlite::Result<()> {
        let mut insert = db.prepare_cached(
            "INSERT OR REPLACE INTO events (agent, id, ts, kind, body) VALUES (?1, ?2, ?3, ?4, ?5)",
        )?;
        for row in rows {
            insert.execute(params![
                agent,
                row.id as i64,
                row.ts as i64,
                row.kind,
                row.body
            ])?;
        }
        Ok(())
    }

    /// Drop an agent's oldest events until the rest fit in `keep_bytes`,
    /// counting each event's body and its copy in the search index.
    fn cap_bytes(&mut self, agent: &str) -> rusqlite::Result<()> {
        let mut query = self.db.prepare_cached(
            "SELECT id FROM (
                 SELECT e.id, SUM(length(CAST(e.body AS BLOB))
                                  + coalesce(length(CAST(d.text AS BLOB)), 0))
                              OVER (ORDER BY e.id DESC) AS newer
                 FROM events e LEFT JOIN search_docs d ON d.agent = e.agent AND d.event = e.id
                 WHERE e.agent = ?1
             ) WHERE newer > ?2 ORDER BY id DESC LIMIT 1",
        )?;
        let cut: Option<i64> = query
            .query_map(params![agent, self.keep_bytes as i64], |row| row.get(0))?
            .next()
            .transpose()?;
        drop(query);
        if let Some(cut) = cut {
            self.db.execute(
                "DELETE FROM events WHERE agent = ?1 AND id <= ?2",
                params![agent, cut],
            )?;
            self.truncate_log(false)?;
        }
        Ok(())
    }

    /// Copy the write-ahead log into the file and empty it: `secure_delete`
    /// zeroes deleted events in the file, but the log still holds the pages
    /// as they were. With `wait`, a search still reading is waited for (the
    /// busy timeout); without, a busy log is left for the next prune.
    /// Whether the log was emptied.
    fn truncate_log(&self, wait: bool) -> rusqlite::Result<bool> {
        if !wait {
            self.db.busy_timeout(std::time::Duration::ZERO)?;
        }
        let busy = self
            .db
            .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |row| {
                row.get::<_, i64>(0)
            });
        if !wait {
            self.db.busy_timeout(BUSY)?;
        }
        Ok(busy? == 0)
    }

    /// Delete the stored events of `agent`, or of every agent along with the
    /// closed agents' rows, then truncate the write-ahead log so no copy stays there.
    /// Returns the events deleted.
    pub fn purge(&mut self, agent: Option<&str>) -> Result<usize, String> {
        let result = (|| {
            let tx = self.db.transaction()?;
            super::history::record_deletion(&tx, agent, super::agent_panes::now_ms() as i64)?;
            let deleted = match agent {
                // Open requests stay tracked: a restart still reports them lost.
                Some(agent) => tx.execute("DELETE FROM events WHERE agent = ?1", params![agent])?,
                None => {
                    tx.execute("DELETE FROM agents WHERE closed_ms IS NOT NULL", [])?;
                    // The whole index at once instead of event by event in
                    // the delete trigger.
                    super::search::clear(&tx)?;
                    tx.execute("DELETE FROM events", [])?
                }
            };
            tx.commit()?;
            // A reader (the search thread) can hold the log; the busy timeout
            // waits for it, and a log that still could not be emptied is an error.
            if !self.truncate_log(true)? {
                return Err(rusqlite::Error::SqliteFailure(
                    rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_BUSY),
                    Some("the write-ahead log is in use; purge again".into()),
                ));
            }
            Ok::<_, rusqlite::Error>(deleted)
        })();
        match agent {
            Some(agent) => {
                self.unchecked.remove(agent);
            }
            None => self.unchecked.clear(),
        }
        result.map_err(|e| format!("purging the agent store: {e}"))
    }

    /// Events after `after`, oldest first, at most `limit`.
    pub fn events_after(&mut self, agent: &str, after: u64, limit: usize) -> Vec<(u64, Arc<str>)> {
        let result = (|| {
            let mut query = self.db.prepare_cached(
                "SELECT id, body FROM events WHERE agent = ?1 AND id > ?2 ORDER BY id LIMIT ?3",
            )?;
            let rows = query.query_map(params![agent, after as i64, limit as i64], |row| {
                Ok((
                    row.get::<_, i64>(0)? as u64,
                    Arc::from(row.get::<_, String>(1)?),
                ))
            })?;
            rows.collect::<rusqlite::Result<Vec<_>>>()
        })();
        self.check("reading agent events", result)
            .unwrap_or_default()
    }

    /// The newest `limit` events, oldest first.
    pub fn tail(&mut self, agent: &str, limit: usize) -> Vec<(u64, Arc<str>)> {
        let result = (|| {
            let mut query = self.db.prepare_cached(
                "SELECT id, body FROM events WHERE agent = ?1 ORDER BY id DESC LIMIT ?2",
            )?;
            let rows = query.query_map(params![agent, limit as i64], |row| {
                Ok((
                    row.get::<_, i64>(0)? as u64,
                    Arc::from(row.get::<_, String>(1)?),
                ))
            })?;
            let mut rows = rows.collect::<rusqlite::Result<Vec<_>>>()?;
            rows.reverse();
            Ok(rows)
        })();
        self.check("reading agent events", result)
            .unwrap_or_default()
    }

    /// The pane was closed: its agent is not brought back any more.
    pub fn close_agent(&mut self, agent: &str, now_ms: u64) {
        let result = (|| {
            self.db.execute(
                "UPDATE agents SET closed_ms = ?2 WHERE id = ?1",
                params![agent, now_ms as i64],
            )?;
            self.db
                .execute("DELETE FROM pending WHERE agent = ?1", params![agent])
        })();
        self.check("closing an agent", result);
    }

    fn prune_closed(&self) -> Result<()> {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as i64;
        let cutoff = now - KEEP_CLOSED_MS;
        let tx = self.db.unchecked_transaction()?;
        tx.execute(
            "INSERT INTO history_feed (agent, ts)
             SELECT id, ?2 FROM agents WHERE closed_ms < ?1 AND
                 (profile IS NULL OR session_id IS NULL OR
                  EXISTS (SELECT 1 FROM events WHERE events.agent = agents.id))",
            params![cutoff, now],
        )?;
        let deleted = tx.execute(
            "DELETE FROM events WHERE agent IN (SELECT id FROM agents WHERE closed_ms < ?1)",
            params![cutoff],
        )?;
        // A profile session's row stays (its events are gone): it holds the
        // session id the next mention in that thread resumes (#34).
        tx.execute(
            "DELETE FROM agents WHERE closed_ms < ?1 AND (profile IS NULL OR session_id IS NULL)",
            params![cutoff],
        )?;
        // Nothing can mention a profile in a thread that is gone for good.
        tx.execute(
            "DELETE FROM agents WHERE closed_ms < ?1 AND profile IS NOT NULL
             AND (CASE WHEN json_valid(profile) THEN json_extract(profile, '$.thread') END)
                 NOT IN (SELECT id FROM agents)",
            params![cutoff],
        )?;
        tx.commit()?;
        if deleted > 0 {
            self.truncate_log(false)?;
        }
        Ok(())
    }

    /// Agents that were open when the daemon last stopped, host threads first.
    /// Preset environments are not stored (they may hold secrets); the caller
    /// takes them from the preset again.
    pub fn open_agents(&mut self) -> Vec<StoredAgent> {
        self.load_agents(
            "closed_ms IS NULL ORDER BY profile IS NOT NULL, created_ms, id",
            &[],
        )
    }

    /// The agents matching `filter`, a fixed clause of this file.
    fn load_agents(
        &mut self,
        filter: &'static str,
        values: &[&dyn rusqlite::ToSql],
    ) -> Vec<StoredAgent> {
        let result = (|| {
            let mut query = self.db.prepare(&format!(
                "SELECT id, label, provider, program, cwd, model, permission_mode, session_id,
                        (SELECT MAX(id) FROM events WHERE agent = agents.id), legs, parked_limit, meters,
                        links, profile, plan, queue, COALESCE(
                            (SELECT ts FROM events WHERE agent = agents.id AND kind IN ('user', 'turn_end')
                             ORDER BY id DESC LIMIT 1), created_ms), codex_fork
                 FROM agents WHERE {filter}",
            ))?;
            let agents = query
                .query_map(values, |row| {
                    let program: String = row.get(3)?;
                    let provider: String = row.get(2)?;
                    let profile: Option<String> = row.get(13)?;
                    let provider = if provider == PROFILE_PROVIDER && profile.is_some() {
                        "claude".into()
                    } else {
                        provider
                    };
                    Ok(StoredAgent {
                        id: row.get(0)?,
                        label: row.get(1)?,
                        spec: AgentSpec {
                            provider,
                            program: serde_json::from_str(&program).unwrap_or_default(),
                            cwd: row.get::<_, Option<String>>(4)?.map(PathBuf::from),
                            env: Vec::new(),
                            model: row.get(5)?,
                            effort: None,
                            permission_mode: row.get(6)?,
                            chosen_mode: false,
                            project_settings: false,
                        },
                        session_id: row.get(7)?,
                        last_id: row.get::<_, Option<i64>>(8)?.unwrap_or(0) as u64,
                        pending: Vec::new(),
                        legs: row.get(9)?,
                        limit: row.get(10)?,
                        meters: row.get(11)?,
                        links: row.get(12)?,
                        profile,
                        plan: row.get(14)?,
                        queue: row.get(15)?,
                        last_activity_ms: row.get::<_, i64>(16)?.max(0) as u64,
                        codex_fork: row.get(17)?,
                    })
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            let mut out = Vec::with_capacity(agents.len());
            let mut pending = self
                .db
                .prepare("SELECT request_id FROM pending WHERE agent = ?1 ORDER BY event")?;
            for mut agent in agents {
                agent.pending = pending
                    .query_map(params![agent.id], |row| row.get(0))?
                    .collect::<rusqlite::Result<Vec<String>>>()?;
                out.push(agent);
            }
            Ok(out)
        })();
        self.check("loading agents", result).unwrap_or_default()
    }

    /// Watchers (#30), as JSON bodies.
    pub fn watchers(&mut self) -> Vec<String> {
        self.bodies("SELECT body FROM watchers ORDER BY id", "loading watchers")
    }

    /// Watcher items, oldest first.
    pub fn watch_items(&mut self) -> Vec<String> {
        self.bodies(
            "SELECT body FROM watch_items ORDER BY id",
            "loading watcher items",
        )
    }

    fn bodies(&mut self, sql: &str, what: &str) -> Vec<String> {
        let result = (|| {
            let mut query = self.db.prepare(sql)?;
            query
                .query_map([], |row| row.get(0))?
                .collect::<rusqlite::Result<Vec<String>>>()
        })();
        self.check(what, result).unwrap_or_default()
    }

    pub fn save_watcher(&mut self, id: u64, body: &str) {
        let result = self.db.execute(
            "INSERT OR REPLACE INTO watchers (id, body) VALUES (?1, ?2)",
            params![id as i64, body],
        );
        self.check("saving a watcher", result);
    }

    pub fn save_watch_item(&mut self, id: u64, watcher: u64, body: &str) {
        let result = self.db.execute(
            "INSERT OR REPLACE INTO watch_items (id, watcher, body) VALUES (?1, ?2, ?3)",
            params![id as i64, watcher as i64, body],
        );
        self.check("saving a watcher item", result);
    }

    pub fn delete_watch_item(&mut self, id: u64) {
        let result = self
            .db
            .execute("DELETE FROM watch_items WHERE id = ?1", params![id as i64]);
        self.check("deleting a watcher item", result);
    }

    /// Delete a watcher and its items.
    pub fn delete_watcher(&mut self, id: u64) {
        let result = (|| {
            let tx = self.db.transaction()?;
            tx.execute("DELETE FROM watchers WHERE id = ?1", params![id as i64])?;
            tx.execute(
                "DELETE FROM watch_items WHERE watcher = ?1",
                params![id as i64],
            )?;
            tx.commit()
        })();
        self.check("deleting a watcher", result);
    }

    /// The next unused watcher (`next_watcher_id`) or item id.
    pub fn counter(&mut self, key: &str) -> u64 {
        let result = self.db.query_row(
            "SELECT COALESCE((SELECT value FROM meta WHERE key = ?1), 1)",
            params![key],
            |row| row.get::<_, i64>(0),
        );
        self.check("loading a counter", result).unwrap_or(1).max(1) as u64
    }

    pub fn set_counter(&mut self, key: &str, next: u64) {
        let result = self.db.execute(
            "INSERT OR REPLACE INTO meta (key, value) VALUES (?1, ?2)",
            params![key, next as i64],
        );
        self.check("saving a counter", result);
    }

    /// Schedules (#26), as JSON bodies.
    pub fn schedules(&mut self) -> Vec<String> {
        let result = (|| {
            let mut query = self.db.prepare("SELECT body FROM schedules ORDER BY id")?;
            query
                .query_map([], |row| row.get(0))?
                .collect::<rusqlite::Result<Vec<String>>>()
        })();
        self.check("loading schedules", result).unwrap_or_default()
    }

    pub fn save_schedule(&mut self, id: u64, body: &str) {
        let result = self.db.execute(
            "INSERT OR REPLACE INTO schedules (id, body) VALUES (?1, ?2)",
            params![id as i64, body],
        );
        self.check("saving a schedule", result);
    }

    /// The next unused schedule id (#26); ids are never handed out twice.
    pub fn next_schedule_id(&mut self) -> Option<u64> {
        let result = self.db.query_row(
            "SELECT value FROM meta WHERE key = 'next_schedule_id'",
            [],
            |row| row.get::<_, i64>(0),
        );
        self.check("loading the next schedule id", result)
            .map(|v| v.max(1) as u64)
    }

    pub fn set_next_schedule_id(&mut self, next: u64) {
        let result = self.db.execute(
            "INSERT OR REPLACE INTO meta (key, value) VALUES ('next_schedule_id', ?1)",
            params![next as i64],
        );
        self.check("saving the next schedule id", result);
    }

    /// Delete a schedule and its runs.
    pub fn delete_schedule(&mut self, id: u64) {
        let result = (|| {
            let tx = self.db.transaction()?;
            tx.execute("DELETE FROM schedules WHERE id = ?1", params![id as i64])?;
            tx.execute("DELETE FROM runs WHERE schedule = ?1", params![id as i64])?;
            tx.commit()
        })();
        self.check("deleting a schedule", result);
    }

    /// Runs of every schedule, oldest first, as JSON bodies.
    pub fn runs(&mut self) -> Vec<String> {
        let result = (|| {
            let mut query = self.db.prepare("SELECT body FROM runs ORDER BY id")?;
            query
                .query_map([], |row| row.get(0))?
                .collect::<rusqlite::Result<Vec<String>>>()
        })();
        self.check("loading runs", result).unwrap_or_default()
    }

    /// Save a run and keep the newest `keep` of its schedule.
    pub fn save_run(&mut self, id: u64, schedule: u64, body: &str, keep: usize) {
        let result = (|| {
            let tx = self.db.transaction()?;
            tx.execute(
                "INSERT OR REPLACE INTO runs (id, schedule, body) VALUES (?1, ?2, ?3)",
                params![id as i64, schedule as i64, body],
            )?;
            tx.execute(
                "DELETE FROM runs WHERE schedule = ?1 AND id NOT IN
                     (SELECT id FROM runs WHERE schedule = ?1 ORDER BY id DESC LIMIT ?2)",
                params![schedule as i64, keep as i64],
            )?;
            tx.commit()
        })();
        self.check("saving a run", result);
    }

    #[cfg(test)]
    pub fn event_count(&self, agent: &str) -> u64 {
        self.db
            .query_row(
                "SELECT COUNT(*) FROM events WHERE agent = ?1",
                params![agent],
                |row| row.get::<_, i64>(0),
            )
            .unwrap_or(0) as u64
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::MetadataExt;

    fn spec() -> AgentSpec {
        AgentSpec {
            provider: "claude".into(),
            program: vec!["claude".into()],
            cwd: Some("/tmp".into()),
            env: vec![("SECRET".into(), "x".into())],
            model: Some("haiku".into()),
            effort: None,
            permission_mode: "default".into(),
            chosen_mode: false,
            project_settings: false,
        }
    }

    #[test]
    fn codex_fork_snapshot_is_atomic_and_restores_its_verified_session() {
        let dir = super::super::agent_panes::tests::scratch("store-codex-fork");
        let path = Store::path(&dir, "test");
        let mut store = Store::open(&path).unwrap();
        let mut fork = AgentPane::new(
            "fork-agent".into(),
            AgentSpec {
                provider: "codex".into(),
                program: vec!["codex".into()],
                ..spec()
            },
        );
        fork.codex_fork = Some(super::super::agent::CodexForkPoint {
            thread: "source-thread".into(),
            turn: "source-turn".into(),
        });
        let rows = [Row {
            id: 1,
            ts: 2,
            kind: "text",
            body: r#"{"id":1,"ts":2,"kind":"text","text":"copied reply"}"#,
        }];
        store
            .db
            .execute_batch(
                "CREATE TRIGGER reject_fork BEFORE INSERT ON events
                 BEGIN SELECT RAISE(ABORT, 'fixture write failure'); END;",
            )
            .unwrap();
        assert!(!store.add_codex_fork(&fork, "codex", 1, &rows));
        assert!(store.open_agents().is_empty());
        assert_eq!(store.event_count(&fork.id), 0);
        store.db.execute_batch("DROP TRIGGER reject_fork").unwrap();

        assert!(store.add_codex_fork(&fork, "codex", 1, &rows));
        drop(store);
        let mut store = Store::open(&path).unwrap();
        let pending = store.open_agents().pop().unwrap();
        assert_eq!(pending.id, fork.id);
        assert!(pending.session_id.is_none());
        let anchor: super::super::agent::CodexForkPoint =
            serde_json::from_str(pending.codex_fork.as_deref().unwrap()).unwrap();
        assert_eq!(anchor.thread, "source-thread");
        assert_eq!(anchor.turn, "source-turn");
        assert_eq!(pending.last_id, 1);
        assert_eq!(
            store.events_after(&fork.id, 0, 1)[0].1.as_ref(),
            rows[0].body
        );

        assert!(!store.finish_codex_fork(&fork.id, "invalid id"));
        assert!(store.finish_codex_fork(&fork.id, "new-native-thread"));
        assert!(!store.finish_codex_fork(&fork.id, "different-thread"));
        drop(store);
        let mut store = Store::open(&path).unwrap();
        let verified = store.open_agents().pop().unwrap();
        assert_eq!(verified.session_id.as_deref(), Some("new-native-thread"));
        assert!(verified.codex_fork.is_some());
        assert_eq!(verified.last_id, 1);
        drop(store);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_newer_store_is_not_opened() {
        let dir = super::super::agent_panes::tests::scratch("store-newer");
        let path = Store::path(&dir, "test");
        drop(Store::open(&path).unwrap());
        Connection::open(&path)
            .unwrap()
            .pragma_update(None, "user_version", VERSION + 1)
            .unwrap();
        let error = Store::open(&path).err().unwrap().to_string();
        assert!(error.contains("newer perch"), "{error}");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn store_is_private_and_survives_reopen() {
        let dir = super::super::agent_panes::tests::scratch("store");
        let path = Store::path(&dir, "test");
        let mut store = Store::open(&path).unwrap();
        store.add_agent("a1", "claude-agent", &spec(), 1);
        let bodies: Vec<String> = (1..=3).map(|i| format!("{{\"id\":{i}}}")).collect();
        let rows: Vec<Row> = bodies
            .iter()
            .enumerate()
            .map(|(i, body)| Row {
                id: i as u64 + 1,
                ts: 5,
                kind: if i == 1 { "permission" } else { "text" },
                body,
            })
            .collect();
        store.append("a1", &rows, &[("req-1", 2)], &[]);
        store.set_session("a1", Some("sess-1"));
        store.set_meters("a1", r#"{"run_ms":42}"#);
        store.set_plan("a1", Some(r#"{"items":[]}"#));
        store.set_queue("a1", Some(r#"[{"id":1,"text":"next"}]"#));
        drop(store);
        for file in [path.clone(), path.with_extension("sqlite-wal")] {
            if let Ok(meta) = std::fs::metadata(&file) {
                assert_eq!(meta.mode() & 0o777, 0o600, "{}", file.display());
            }
        }

        let mut store = Store::open(&path).unwrap();
        let agents = store.open_agents();
        assert_eq!(agents.len(), 1);
        let a = &agents[0];
        assert_eq!((a.id.as_str(), a.label.as_str()), ("a1", "claude-agent"));
        assert_eq!(a.session_id.as_deref(), Some("sess-1"));
        assert_eq!(a.last_id, 3);
        assert_eq!(a.meters.as_deref(), Some(r#"{"run_ms":42}"#));
        assert_eq!(a.plan.as_deref(), Some(r#"{"items":[]}"#));
        assert_eq!(a.queue.as_deref(), Some(r#"[{"id":1,"text":"next"}]"#));
        assert_eq!(a.pending, vec!["req-1".to_string()]);
        assert!(a.spec.env.is_empty(), "preset env is never stored");
        assert_eq!(a.spec.program, vec!["claude".to_string()]);
        let after: Vec<u64> = store
            .events_after("a1", 1, 10)
            .iter()
            .map(|e| e.0)
            .collect();
        assert_eq!(after, vec![2, 3]);
        let tail: Vec<u64> = store.tail("a1", 2).iter().map(|e| e.0).collect();
        assert_eq!(tail, vec![2, 3]);

        store.close_agent("a1", 10);
        assert!(store.open_agents().is_empty());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn old_events_are_pruned() {
        let dir = super::super::agent_panes::tests::scratch("store-prune");
        let mut store = Store::open(&Store::path(&dir, "test")).unwrap();
        store.add_agent("a1", "x", &spec(), 1);
        let body = "{}".to_string();
        let total = KEEP_EVENTS + PRUNE_EVERY;
        let rows: Vec<Row> = (1..=total)
            .map(|id| Row {
                id,
                ts: 0,
                kind: "text",
                body: &body,
            })
            .collect();
        for chunk in rows.chunks(PRUNE_EVERY as usize) {
            store.append("a1", chunk, &[], &[]);
        }
        assert_eq!(store.event_count("a1"), KEEP_EVENTS);
        assert_eq!(store.events_after("a1", 0, 1)[0].0, PRUNE_EVERY + 1);
        let _ = std::fs::remove_dir_all(dir);
    }

    fn append_bodies(store: &mut Store, agent: &str, from: u64, bodies: &[String]) {
        let rows: Vec<Row> = bodies
            .iter()
            .enumerate()
            .map(|(i, body)| Row {
                id: from + i as u64,
                ts: 0,
                kind: "text",
                body,
            })
            .collect();
        store.append(agent, &rows, &[], &[]);
    }

    #[test]
    fn each_agent_keeps_a_bounded_number_of_bytes() {
        let dir = super::super::agent_panes::tests::scratch("store-bytes");
        let mut store = Store::open(&Store::path(&dir, "test")).unwrap();
        store.keep_bytes = 10_000;
        store.check_every = 3_000;
        store.add_agent("a1", "x", &spec(), 1);
        store.add_agent("a2", "x", &spec(), 1);
        append_bodies(&mut store, "a2", 1, &["b".repeat(1000)]);
        // 30 events of 1000 bytes, appended 2 at a time: checked every 3 KB.
        let body = vec!["a".repeat(1000); 2];
        for i in 0..15 {
            append_bodies(&mut store, "a1", 1 + i * 2, &body);
        }
        let ids: Vec<u64> = store
            .events_after("a1", 0, 100)
            .iter()
            .map(|e| e.0)
            .collect();
        assert!(
            ids.len() <= 10 + 3,
            "at most the cap plus what came since the check: {ids:?}"
        );
        assert_eq!(*ids.last().unwrap(), 30, "the newest stay");
        assert_eq!(store.event_count("a2"), 1, "other agents are untouched");
        let secure: i64 = store
            .db
            .query_row("PRAGMA secure_delete", [], |r| r.get(0))
            .unwrap();
        assert_eq!(secure, 1);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn the_byte_cap_counts_the_searchable_copy() {
        let dir = super::super::agent_panes::tests::scratch("store-bytes-search");
        let mut store = Store::open(&Store::path(&dir, "test")).unwrap();
        store.keep_bytes = 10_000;
        store.check_every = 1;
        store.add_agent("a1", "x", &spec(), 1);
        // About 930 bytes of body and 900 of indexed text each: the bodies of
        // eight fit in the cap, bodies and text of five.
        let body = format!("{{\"kind\":\"text\",\"text\":\"{}\"}}", "w ".repeat(450));
        for id in 1..=8 {
            append_bodies(&mut store, "a1", id, std::slice::from_ref(&body));
        }
        let ids: Vec<u64> = store
            .events_after("a1", 0, 100)
            .iter()
            .map(|e| e.0)
            .collect();
        assert_eq!(ids, [4, 5, 6, 7, 8]);
        let docs: i64 = store
            .db
            .query_row("SELECT COUNT(*) FROM search_docs", [], |r| r.get(0))
            .unwrap();
        assert_eq!(docs, 5, "the index lost the pruned ones");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn pruned_events_leave_the_log_too() {
        let dir = super::super::agent_panes::tests::scratch("store-prune-log");
        let path = Store::path(&dir, "test");
        let on_disk = |needle: &str| {
            ["sqlite", "sqlite-wal"].iter().any(|ext| {
                std::fs::read(path.with_extension(ext))
                    .is_ok_and(|bytes| bytes.windows(needle.len()).any(|w| w == needle.as_bytes()))
            })
        };
        let mut store = Store::open(&path).unwrap();
        store.keep_bytes = 10_000;
        store.check_every = 3_000;
        store.add_agent("a1", "x", &spec(), 1);
        store.add_agent("old", "x", &spec(), 1);
        append_bodies(
            &mut store,
            "a1",
            1,
            &["{\"text\":\"capped-0123456789\"}".into()],
        );
        append_bodies(
            &mut store,
            "old",
            1,
            &["{\"text\":\"closed-0123456789\"}".into()],
        );
        store.close_agent("old", 5);
        assert!(on_disk("capped-0123") && on_disk("closed-0123"));
        // The byte cap drops the oldest event.
        for i in 0..15 {
            append_bodies(&mut store, "a1", 2 + i * 2, &vec!["a".repeat(1000); 2]);
        }
        assert!(
            store.events_after("a1", 0, 1)[0].0 > 1,
            "the first event is gone"
        );
        assert!(
            !on_disk("capped-0123"),
            "no copy left in the file or the log"
        );
        // Reopening drops the agent closed long ago.
        drop(store);
        let _store = Store::open(&path).unwrap();
        assert!(
            !on_disk("closed-0123"),
            "no copy left in the file or the log"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn purge_deletes_events_from_the_file_and_its_log() {
        let dir = super::super::agent_panes::tests::scratch("store-purge");
        let path = Store::path(&dir, "test");
        let mut store = Store::open(&path).unwrap();
        for agent in ["a1", "a2", "gone"] {
            store.add_agent(agent, "x", &spec(), 1);
        }
        let secret = |agent: &str| vec![format!("{{\"text\":\"marker-{agent}-0123456789\"}}")];
        for agent in ["a1", "a2", "gone"] {
            append_bodies(&mut store, agent, 1, &secret(agent));
        }
        store.append(
            "a1",
            &[Row {
                id: 2,
                ts: 0,
                kind: "permission",
                body: "{}",
            }],
            &[("req", 2)],
            &[],
        );
        store.close_agent("gone", 5);
        let on_disk = |needle: &str| {
            ["sqlite", "sqlite-wal"].iter().any(|ext| {
                std::fs::read(path.with_extension(ext))
                    .is_ok_and(|bytes| bytes.windows(needle.len()).any(|w| w == needle.as_bytes()))
            })
        };
        assert!(on_disk("marker-a1"));

        assert_eq!(store.purge(Some("a1")).unwrap(), 2);
        assert_eq!(store.event_count("a1"), 0);
        assert_eq!(store.event_count("a2"), 1);
        assert!(!on_disk("marker-a1"), "no copy left in the file or the log");
        assert!(on_disk("marker-a2"));
        let open = store.open_agents();
        assert_eq!(open.len(), 2, "purging keeps open agents");
        assert_eq!(
            open[0].pending,
            ["req"],
            "and still knows their open requests"
        );

        assert_eq!(store.purge(None).unwrap(), 2);
        assert!(!on_disk("marker-a2") && !on_disk("marker-gone"));
        assert_eq!(store.open_agents().len(), 2);
        let closed: i64 = store
            .db
            .query_row(
                "SELECT COUNT(*) FROM agents WHERE closed_ms IS NOT NULL",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(closed, 0, "closed agents are gone");
        let _ = std::fs::remove_dir_all(dir);
    }
}
