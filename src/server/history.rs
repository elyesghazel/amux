//! Versioned, local-only export of the retained transcript. Sequence numbers
//! order writes across agents, even when timestamps tie or the clock moves.

use anyhow::{Context, Result, ensure};
use rusqlite::{Connection, params};
use serde_json::{Value, json};

use crate::proto::HistoryExportReq;

use super::store::Store;

const PAGE_ROWS: usize = 100;
const PAGE_BODY_BYTES: usize = 1 << 20;
pub(super) const LOCAL_ONLY: &str = "history export requires the local Unix socket";
pub(super) const OUTSIDE_PANES: &str =
    "history export is refused inside a perch pane; run perch history export from outside perch";

pub(super) fn migrate(db: &mut Connection) -> Result<()> {
    let tx = db.transaction()?;
    tx.execute_batch(
        "CREATE TABLE IF NOT EXISTS history_identity (id TEXT NOT NULL);
         INSERT INTO history_identity SELECT lower(hex(randomblob(16)))
         WHERE NOT EXISTS (SELECT 1 FROM history_identity);
         CREATE TABLE IF NOT EXISTS history_feed (
             seq INTEGER PRIMARY KEY AUTOINCREMENT,
             agent TEXT NOT NULL,
             event INTEGER,
             ts INTEGER NOT NULL,
             provider TEXT,
             model TEXT
         );
         CREATE UNIQUE INDEX IF NOT EXISTS history_by_event ON history_feed (agent, event);
         CREATE INDEX IF NOT EXISTS history_by_agent ON history_feed (agent, seq);

         INSERT INTO history_feed (agent, event, ts, provider, model)
         SELECT e.agent, e.id, e.ts,
              COALESCE(CASE WHEN json_valid(e.body) THEN json_extract(e.body, '$.provider') END,
                       CASE a.provider WHEN 'claude-profile' THEN 'claude' ELSE a.provider END),
              CASE WHEN json_valid(e.body) THEN
                   CASE WHEN json_type(e.body, '$.model') = 'text' THEN e.body ->> '$.model'
                        WHEN e.body ->> '$.provider' IS NULL OR e.body ->> '$.provider' =
                        CASE a.provider WHEN 'claude-profile' THEN 'claude' ELSE a.provider END
                        THEN a.model END
              END
         FROM events e JOIN agents a ON a.id = e.agent
         WHERE NOT EXISTS (
             SELECT 1 FROM history_feed f WHERE f.agent = e.agent AND f.event = e.id
         )
         ORDER BY e.agent, e.id;

         CREATE TRIGGER IF NOT EXISTS history_insert AFTER INSERT ON events BEGIN
             INSERT INTO history_feed (agent, event, ts, provider, model)
             SELECT new.agent, new.id, new.ts,
                 COALESCE(CASE WHEN json_valid(new.body)
                               THEN json_extract(new.body, '$.provider') END,
                          CASE provider WHEN 'claude-profile' THEN 'claude' ELSE provider END),
                 COALESCE(CASE WHEN json_valid(new.body) THEN
                              CASE WHEN json_type(new.body, '$.model') = 'text'
                                   THEN json_extract(new.body, '$.model') END
                          END, model)
             FROM agents WHERE id = new.agent;
         END;
         CREATE TRIGGER IF NOT EXISTS history_remove AFTER DELETE ON events BEGIN
             DELETE FROM history_feed WHERE agent = old.agent AND event = old.id;
         END;
         PRAGMA user_version = 11;",
    )?;
    tx.commit()?;
    Ok(())
}

pub(super) fn record_deletion(
    db: &Connection,
    agent: Option<&str>,
    ts: i64,
) -> rusqlite::Result<()> {
    db.execute(
        "INSERT INTO history_feed (agent, ts)
         SELECT id, ?2 FROM agents WHERE ?1 IS NULL OR id = ?1",
        params![agent, ts],
    )?;
    Ok(())
}

/// On the actor's store connection, so a page's high-water mark, event
/// bodies and deletion records are ordered with respect to writes and purges.
pub(super) fn page(store: &Store, req: HistoryExportReq) -> Result<Value> {
    ensure!(
        req.agent
            .as_ref()
            .is_none_or(|agent| !agent.is_empty() && agent.len() <= 256),
        "invalid history agent ID"
    );
    ensure!(
        req.cursor.is_none() || req.since_ms.is_none(),
        "use a history cursor or a date, not both"
    );
    let since = i64::try_from(req.since_ms.unwrap_or(0)).context("invalid history date")?;
    let db = &store.db;
    let identity: String = db.query_row("SELECT id FROM history_identity", [], |row| row.get(0))?;
    let last: i64 = db.query_row(
        "SELECT COALESCE((SELECT seq FROM sqlite_sequence WHERE name = 'history_feed'), 0)",
        [],
        |row| row.get(0),
    )?;
    let filter = req.agent.as_deref().unwrap_or("");
    let (after, through, since) = match req.cursor {
        None => (0, last, since),
        Some(cursor) => {
            ensure!(cursor.len() <= 400, "invalid history cursor");
            let mut fields = cursor.splitn(6, ':');
            ensure!(fields.next() == Some("v1"), "invalid history cursor");
            ensure!(
                fields.next() == Some(identity.as_str()),
                "history cursor belongs to a different store"
            );
            let mut number = || {
                fields
                    .next()
                    .and_then(|field| field.parse::<i64>().ok())
                    .filter(|value| *value >= 0)
                    .context("invalid history cursor")
            };
            let after = number()?;
            let through = number()?;
            let since = number()?;
            ensure!(
                fields.next() == Some(filter),
                "use the same agent filter as the cursor"
            );
            ensure!(
                after <= last && (through == 0 || (after <= through && through <= last)),
                "history cursor is beyond the available history"
            );
            (after, if through == 0 { last } else { through }, since)
        }
    };
    let condition = if req.agent.is_some() {
        "f.agent = ?4"
    } else {
        "?4 IS NULL"
    };
    let mut statement = db.prepare_cached(&format!(
        "SELECT f.seq, f.agent, f.event, f.ts, f.provider, f.model, a.cwd, e.kind, e.body
         FROM history_feed f
         LEFT JOIN events e ON e.agent = f.agent AND e.id = f.event
         LEFT JOIN agents a ON a.id = f.agent
         WHERE f.seq > ?1 AND f.seq <= ?2 AND f.ts >= ?3 AND {condition}
         ORDER BY f.seq LIMIT ?5"
    ))?;
    let mut rows = statement.query(params![
        after,
        through,
        since,
        req.agent,
        (PAGE_ROWS + 1) as i64
    ])?;
    let mut records = Vec::new();
    let mut bytes = 0;
    let mut next = after;
    let mut more = false;
    while let Some(row) = rows.next()? {
        let body = row.get_ref(8)?.as_str_or_null()?.unwrap_or("");
        if records.len() == PAGE_ROWS
            || (!records.is_empty() && bytes + body.len() > PAGE_BODY_BYTES)
        {
            more = true;
            break;
        }
        let agent: &str = row.get_ref(1)?.as_str()?;
        let ts: i64 = row.get(3)?;
        let record = if let Some(event_id) = row.get::<_, Option<i64>>(2)? {
            let kind: &str = row.get_ref(7)?.as_str()?;
            // Pre-release stores can contain a malformed body. Keep its
            // position and metadata so the rest of the feed is still readable.
            let event: Value = serde_json::from_str(body).unwrap_or_default();
            let role = match kind {
                "user" | "room_user" => "user",
                "text" | "reasoning" | "tool_use" | "turn_end" => "assistant",
                "tool_result" => "tool",
                _ => "system",
            };
            let tool_call = kind == "tool_use";
            json!({
                "version": 1, "type": "event", "thread_id": agent, "event_id": event_id,
                "provider": row.get::<_, Option<String>>(4)?,
                "model": row.get::<_, Option<String>>(5)?,
                "folder": row.get::<_, Option<String>>(6)?,
                "timestamp_ms": ts, "role": role, "kind": kind, "text": event["text"],
                "tool_use_id": event["tool_use_id"],
                "tool_name": if tool_call { &event["name"] } else { &Value::Null },
                "tool_input": if tool_call { &event["input"] } else { &Value::Null },
                "tool_output": if kind == "tool_result" { &event["text"] } else { &Value::Null },
            })
        } else {
            json!({"version": 1, "type": "delete", "thread_id": agent, "timestamp_ms": ts})
        };
        records.push(record);
        bytes += body.len();
        next = row.get(0)?;
    }
    // A completed poll advances through rows skipped by either filter. After
    // the initial date scan, newly committed writes count even after a clock step.
    let cursor = if more {
        format!("v1:{identity}:{next}:{through}:{since}:{filter}")
    } else {
        format!("v1:{identity}:{through}:0:0:{filter}")
    };
    Ok(json!({"ok": true, "version": 1, "records": records, "cursor": cursor, "more": more}))
}

#[cfg(test)]
mod tests {
    use serde_json::Value;

    use super::*;
    use crate::server::{agent::AgentSpec, store::Row};

    fn add(store: &mut Store, agent: &str, provider: &str) {
        store.add_agent(
            agent,
            provider,
            &AgentSpec {
                provider: provider.into(),
                program: vec![provider.into()],
                cwd: Some("/workspace".into()),
                model: Some("example".into()),
                effort: None,
                env: vec![("PRIVATE_ENV".into(), "never export this".into())],
                permission_mode: "default".into(),
                chosen_mode: false,
                project_settings: false,
            },
            1,
        );
    }

    fn append(store: &mut Store, agent: &str, id: u64, ts: u64, event: Value) {
        store.append(
            agent,
            &[Row {
                id,
                ts,
                kind: event["kind"].as_str().unwrap(),
                body: &event.to_string(),
            }],
            &[],
            &[],
        );
    }

    fn next(req: &mut HistoryExportReq, reply: &Value) {
        req.cursor = Some(reply["cursor"].as_str().unwrap().into());
        req.since_ms = None;
    }

    #[test]
    fn history_export_pages_three_providers_and_survives_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let path = Store::path(dir.path(), "export");
        let mut store = Store::open(&path).unwrap();
        for provider in ["claude", "codex", "acp"] {
            add(&mut store, provider, provider);
            append(
                &mut store,
                provider,
                1,
                100,
                json!({"kind": "tool_use", "name": "Read", "input": {"path": "notes"}, "tool_use_id": "read"}),
            );
            append(
                &mut store,
                provider,
                2,
                100,
                json!({"kind": "tool_result", "text": "words\nmore words", "tool_use_id": "read"}),
            );
        }
        for id in 3..=100 {
            append(
                &mut store,
                "claude",
                id,
                100,
                json!({"kind": "text", "text": "reply"}),
            );
        }
        store.set_model("claude", Some("new model"));
        let mut req = HistoryExportReq {
            since_ms: Some(100),
            ..Default::default()
        };
        let first = page(&store, req.clone()).unwrap();
        let records = first["records"].as_array().unwrap();
        assert_eq!(first["more"], true);
        assert_eq!(records.len(), 100);
        let (tool_events, _) = records[..6].as_chunks::<2>();
        for (pair, provider) in tool_events.iter().zip(["claude", "codex", "acp"]) {
            let call = &pair[0];
            assert_eq!(call["provider"], provider);
            assert_eq!(call["folder"], "/workspace");
            assert_eq!(call["model"], "example");
            assert_eq!(call["role"], "assistant");
            assert_eq!(call["tool_name"], "Read");
            assert_eq!(call["tool_input"], json!({"path": "notes"}));
            assert_eq!(pair[1]["tool_output"], "words\nmore words");
            assert_eq!(pair[1]["tool_use_id"], call["tool_use_id"]);
            assert_eq!(pair[1]["role"], "tool");
        }
        assert!(!first.to_string().contains("never export this"));
        next(&mut req, &first);

        // A later commit is for the next poll, even with a timestamp before
        // earlier commits. The date cutoff still applies to the first scan.
        append(
            &mut store,
            "codex",
            3,
            90,
            json!({"kind": "user", "text": "next"}),
        );
        drop(store);
        let store = Store::open(&path).unwrap();
        let second = page(&store, req.clone()).unwrap();
        assert_eq!(second["more"], false);
        assert_eq!(second["records"].as_array().unwrap().len(), 4);
        next(&mut req, &second);
        let third = page(&store, req.clone()).unwrap();
        assert_eq!(third["records"][0]["timestamp_ms"], 90);
        assert_eq!(third["records"][0]["text"], "next");
        next(&mut req, &third);
        assert_eq!(page(&store, req).unwrap()["records"], json!([]));
    }

    #[test]
    fn history_export_reports_purge_and_retention_without_the_removed_content() {
        let dir = tempfile::tempdir().unwrap();
        let path = Store::path(dir.path(), "delete");
        let mut store = Store::open(&path).unwrap();
        add(&mut store, "a1", "codex");
        add(&mut store, "a2", "acp");
        for agent in ["a1", "a2"] {
            append(
                &mut store,
                agent,
                1,
                100,
                json!({"kind": "text", "text": "delete me"}),
            );
        }
        let mut req = HistoryExportReq {
            agent: Some("a1".into()),
            ..Default::default()
        };
        let first = page(&store, req.clone()).unwrap();
        next(&mut req, &first);
        store.purge(Some("a1")).unwrap();
        append(
            &mut store,
            "a1",
            2,
            200,
            json!({"kind": "user", "text": "new prompt"}),
        );
        let result = page(&store, req.clone()).unwrap();
        assert_eq!(result["records"][0]["type"], "delete");
        assert_eq!(result["records"][0]["thread_id"], "a1");
        assert_eq!(result["records"][1]["text"], "new prompt");
        assert!(!result.to_string().contains("delete me"));
        next(&mut req, &result);
        let wrong_agent = HistoryExportReq {
            agent: None,
            ..req.clone()
        };
        assert!(page(&store, wrong_agent).is_err());

        store.close_agent("a1", 1);
        drop(store);
        let mut store = Store::open(&path).unwrap();
        let expired = page(&store, req).unwrap();
        assert_eq!(expired["records"].as_array().unwrap().len(), 1);
        assert_eq!(expired["records"][0]["type"], "delete");

        store.purge(None).unwrap();
        let all = page(&store, HistoryExportReq::default()).unwrap();
        let records = all["records"].as_array().unwrap();
        assert_eq!(records.len(), 3);
        assert!(records.iter().all(|record| record["type"] == "delete"));
        assert_eq!(records[2]["thread_id"], "a2");
        assert!(!all.to_string().contains("delete me"));
    }

    #[test]
    fn history_export_omits_permission_payloads_and_uses_reported_model() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::open(&Store::path(dir.path(), "model")).unwrap();
        add(&mut store, "a1", "claude");
        append(
            &mut store,
            "a1",
            1,
            100,
            json!({
                "kind": "permission", "tool_name": "Write", "input": {"content": "private draft"}
            }),
        );
        append(
            &mut store,
            "a1",
            2,
            101,
            json!({
                "kind": "text", "model": "reported", "text": "finished"
            }),
        );
        let view = page(&store, HistoryExportReq::default()).unwrap();
        assert_eq!(view["records"][0]["tool_name"], Value::Null);
        assert_eq!(view["records"][0]["tool_input"], Value::Null);
        assert!(!view.to_string().contains("private draft"));
        assert_eq!(view["records"][1]["model"], "reported");
    }

    #[test]
    fn history_export_migrates_existing_events_with_a_stable_position() {
        let dir = tempfile::tempdir().unwrap();
        let path = Store::path(dir.path(), "old");
        let mut store = Store::open(&path).unwrap();
        add(&mut store, "a1", "codex");
        store
            .db
            .execute_batch(
                "DROP TRIGGER history_insert; DROP TRIGGER history_remove;
             DROP TABLE history_identity; DROP TABLE history_feed;
             PRAGMA user_version = 10;",
            )
            .unwrap();
        store.db.execute(
            "INSERT INTO events VALUES ('a1', 1, 101, 'user', '{\"text\":\"old prompt\",\"provider\":\"claude\"}'),
                                       ('a1', 2, 100, 'text', 'invalid json')", [],
        ).unwrap();
        drop(store);

        let store = Store::open(&path).unwrap();
        let mut req = HistoryExportReq::default();
        let all = page(&store, req.clone()).unwrap();
        assert_eq!(all["records"].as_array().unwrap().len(), 2);
        assert_eq!(all["records"][0]["provider"], "claude");
        assert_eq!(all["records"][0]["model"], Value::Null);
        assert_eq!(all["records"][0]["text"], "old prompt");
        assert_eq!(all["records"][1]["event_id"], 2);
        next(&mut req, &all);
        // An older migration can reset the marker. It must not change
        // the cursor or append copies of events already in the feed.
        store.db.pragma_update(None, "user_version", 10).unwrap();
        drop(store);
        let store = Store::open(&path).unwrap();
        assert_eq!(page(&store, req).unwrap()["records"], json!([]));
    }
}
