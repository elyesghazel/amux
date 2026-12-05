# Export agent history

Run on the daemon host, from a shell outside perch.

```sh
perch history export --jsonl
perch -L work history export --since 2026-12-01 --agent a42 --jsonl
perch -L work history export --since "$cursor" --agent a42 --jsonl
```

The export reads perch's retained structured Claude, Codex and ACP events.
Each line is one JSON object. The initial date is inclusive, at midnight in
the daemon host's local time zone. `--agent` takes the stable thread ID
(`thread_id` in the feed), which can outlive a pane number.

Keep the last checkpoint cursor once its preceding records have been applied.
Use the same environment and agent filter when resuming. Each invocation has
a fixed high-water mark, so new writes during an export arrive on the next
poll. An initial date filters the first scan. Later polls follow write order
even if the clock goes backward. Records predating this feature are imported
in thread and event order. Use `timestamp_ms` for display.

## Version 1 records

| `type` | Fields |
| --- | --- |
| `event` | `thread_id`, `event_id`, `provider`, `model`, `folder`, `timestamp_ms`, `role`, `kind`, `text`, `tool_use_id`, `tool_name`, `tool_input`, `tool_output` |
| `delete` | `thread_id`, `timestamp_ms`. Remove indexed records for the thread. A live thread can emit new events under the same ID after a purge. |
| `checkpoint` | `cursor`, an opaque string. The CLI writes one after each page, including empty pages. |

Every record carries `version: 1`. Timestamps are Unix milliseconds. An event
is keyed by `(thread_id, event_id)` within the environment. `role` is one of
`user`, `assistant`, `tool`, or `system`. Fields such as model and folder
are null when unavailable. Older stored events carry the model recorded on
the thread at migration time if the provider still matches. Tool names and
inputs appear on call records. Results carry their output and share the
`tool_use_id` with their call when available. `text` and tool output retain
the clipping used by the daemon's transcript.

Explicit history purges and closed-thread expiration emit deletion records.
Routine trimming of old events in an active thread limits fresh exports.
Existing consumers can apply their own per-event retention policy. The
export can contain sensitive prompts, paths and tool output. Place the
index in a directory you control.

## Local socket and MCP

Send a newline-delimited JSON request over the environment's owner-only Unix
socket, for example `{"op":"history_export","agent":"a42","since_ms":1796083200000}`.
The stdio `perch mcp` tool `history_export` accepts the same arguments
without `op`. A successful page returns `ok`, `version`, `records`,
`cursor` and `more`. Process the records and save the cursor, sending it
back with the same agent filter. Omit `since_ms` on continuation. Stop the
current poll when `more` is false. The MCP response carries the page as a
JSON string in its text content.

The daemon requires Linux peer process verification. It refuses exports over
WebSocket and from processes it identifies as running inside perch panes.

## Example consumer

This example keeps one index per environment. Run it periodically from outside
perch. It commits each page and its checkpoint together.

```python
import json
import sqlite3
import subprocess

with sqlite3.connect("history-index.sqlite") as db:
    db.executescript("""
        CREATE TABLE IF NOT EXISTS events (
            thread TEXT, event INTEGER, body TEXT, PRIMARY KEY (thread, event)
        );
        CREATE TABLE IF NOT EXISTS position (id INTEGER PRIMARY KEY, cursor TEXT);
    """)
    saved = db.execute("SELECT cursor FROM position WHERE id = 1").fetchone()
    command = ["perch", "history", "export", "--jsonl"]
    if saved:
        command += ["--since", saved[0]]
    with subprocess.Popen(command, stdout=subprocess.PIPE, text=True, encoding="utf-8") as export:
        for line in export.stdout:
            record = json.loads(line)
            if record["version"] != 1:
                raise ValueError("unsupported history format")
            match record["type"]:
                case "event":
                    db.execute("INSERT OR REPLACE INTO events VALUES (?, ?, ?)",
                               (record["thread_id"], record["event_id"], line))
                case "delete":
                    db.execute("DELETE FROM events WHERE thread = ?", (record["thread_id"],))
                case "checkpoint":
                    db.execute("INSERT OR REPLACE INTO position VALUES (1, ?)",
                               (record["cursor"],))
                    db.commit()
        if export.wait():
            raise RuntimeError("history export failed")
```
