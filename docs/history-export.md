# Export agent history

Run on the daemon host, from a shell outside perch.

```sh
perch history export --jsonl
perch -L work history export --since 2026-12-01 --agent a42 --jsonl
perch -L work history export --since "$cursor" --agent a42 --jsonl
```

The export reads perch's retained structured Claude, Codex and ACP events.
Each line is one JSON object. The initial date is inclusive, at midnight in
the CLI's local time zone. `--agent` takes the stable thread ID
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
are null when unavailable. New events include the model the agent reports, with the configured model as
a fallback. Older events may use the model saved on the thread at migration
time if the provider still matches. Tool names and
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
WebSocket and from processes it identifies as running inside perch panes,
including other local environments. Daemons mark their process on startup,
including when the binary has been renamed. Older daemons identify themselves
by the standard `perch serve` or `amux serve` invocation.

## Example consumer

This example keeps one index per environment. Run it periodically from outside
perch. It keeps the index private, serializes overlapping runs and commits
each page with its checkpoint.

```python
import fcntl
import json
import os
from pathlib import Path
import sqlite3
import stat
import subprocess

os.umask(0o077)
directory = Path.home() / ".perch-history-index"
directory.mkdir(mode=0o700, exist_ok=True)
info = directory.lstat()
if (not stat.S_ISDIR(info.st_mode) or info.st_uid != os.getuid()
        or stat.S_IMODE(info.st_mode) != 0o700):
    raise PermissionError(f"expected a user-owned 0700 directory at {directory}")


def private_file(path):
    fd = os.open(path, os.O_CREAT | os.O_RDWR | os.O_NOFOLLOW | os.O_NONBLOCK, 0o600)
    info = os.fstat(fd)
    if (not stat.S_ISREG(info.st_mode) or info.st_uid != os.getuid()
            or info.st_nlink != 1 or stat.S_IMODE(info.st_mode) != 0o600):
        os.close(fd)
        raise PermissionError(f"expected a user-owned 0600 file at {path}")
    return fd


def sync(db):
    db.executescript("""
        PRAGMA secure_delete = ON;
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


with os.fdopen(private_file(directory / "lock"), "rb") as lock:
    fcntl.flock(lock, fcntl.LOCK_EX)
    path = directory / "history.sqlite"
    os.close(private_file(path))
    with sqlite3.connect(path) as db:
        sync(db)
```
