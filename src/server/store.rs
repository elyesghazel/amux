//! The agent event store: one SQLite file per environment in the private
//! state dir. Agent panes outlive the daemon through it: every event is kept
//! with its per-agent id, so a client resumes from its last id and a
//! restarted daemon brings the panes back and resumes their sessions.
//!
//! Only the actor thread touches it. A failing write is reported once and the
//! daemon carries on with memory only; the store never takes the daemon down.

use std::fs::{OpenOptions, Permissions};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, Result};
use rusqlite::{Connection, params};

use super::agent::AgentSpec;

/// Events kept per agent; older ones are pruned.
const KEEP_EVENTS: u64 = 50_000;
/// Prune every this many events.
const PRUNE_EVERY: u64 = 1_000;
/// Closed agents are kept this long (for later history search), then dropped.
const KEEP_CLOSED_MS: i64 = 30 * 24 * 3600 * 1000;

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
PRAGMA user_version = 1;
";

/// An agent that was open when the daemon stopped.
pub struct StoredAgent {
    pub id: String,
    pub label: String,
    pub spec: AgentSpec,
    pub session_id: Option<String>,
    pub last_id: u64,
    /// Requests that were open: nobody can answer them any more.
    pub pending: Vec<String>,
}

pub struct Store {
    db: Connection,
    failed: bool,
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
        let db = Connection::open(path).with_context(|| format!("opening {}", path.display()))?;
        db.pragma_update(None, "journal_mode", "WAL")?;
        db.pragma_update(None, "synchronous", "NORMAL")?;
        db.execute_batch(SCHEMA)
            .context("creating the agent store")?;
        let store = Self { db, failed: false };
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
        let program = serde_json::to_string(&spec.program).unwrap_or_else(|_| "[]".into());
        let result = self.db.execute(
            "INSERT OR REPLACE INTO agents
             (id, label, provider, program, cwd, model, permission_mode, session_id, created_ms)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, NULL, ?8)",
            params![
                id,
                label,
                spec.provider,
                program,
                spec.cwd.as_ref().map(|p| p.display().to_string()),
                spec.model,
                spec.permission_mode,
                now_ms as i64,
            ],
        );
        self.check("adding an agent", result);
    }

    pub fn set_session(&mut self, agent: &str, session: Option<&str>) {
        let session = session.filter(|s| super::agent::valid_session_id(s));
        let result = self.db.execute(
            "UPDATE agents SET session_id = ?2 WHERE id = ?1",
            params![agent, session],
        );
        self.check("saving a session id", result);
    }

    /// Append numbered events and track which permission requests are open,
    /// in one transaction.
    pub fn append(&mut self, agent: &str, rows: &[Row], opened: &[(&str, u64)], closed: &[&str]) {
        if rows.is_empty() {
            return;
        }
        let result = (|| {
            let tx = self.db.transaction()?;
            {
                let mut insert = tx.prepare_cached(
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
                    tx.execute(
                        "DELETE FROM events WHERE agent = ?1 AND id <= ?2",
                        params![agent, (last - KEEP_EVENTS) as i64],
                    )?;
                }
            }
            tx.commit()
        })();
        self.check("saving agent events", result);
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
        self.db.execute(
            "DELETE FROM events WHERE agent IN (SELECT id FROM agents WHERE closed_ms < ?1)",
            params![cutoff],
        )?;
        self.db
            .execute("DELETE FROM agents WHERE closed_ms < ?1", params![cutoff])?;
        Ok(())
    }

    /// Agents that were open when the daemon last stopped, oldest first.
    /// Preset environments are not stored (they may hold secrets); the caller
    /// takes them from the preset again.
    pub fn open_agents(&mut self) -> Vec<StoredAgent> {
        let result = (|| {
            let mut query = self.db.prepare(
                "SELECT id, label, provider, program, cwd, model, permission_mode, session_id,
                        (SELECT MAX(id) FROM events WHERE agent = agents.id)
                 FROM agents WHERE closed_ms IS NULL ORDER BY created_ms, id",
            )?;
            let agents = query
                .query_map([], |row| {
                    let program: String = row.get(3)?;
                    Ok(StoredAgent {
                        id: row.get(0)?,
                        label: row.get(1)?,
                        spec: AgentSpec {
                            provider: row.get(2)?,
                            program: serde_json::from_str(&program).unwrap_or_default(),
                            cwd: row.get::<_, Option<String>>(4)?.map(PathBuf::from),
                            env: Vec::new(),
                            model: row.get(5)?,
                            permission_mode: row.get(6)?,
                            project_settings: false,
                        },
                        session_id: row.get(7)?,
                        last_id: row.get::<_, Option<i64>>(8)?.unwrap_or(0) as u64,
                        pending: Vec::new(),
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
            permission_mode: "default".into(),
            project_settings: false,
        }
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
}
