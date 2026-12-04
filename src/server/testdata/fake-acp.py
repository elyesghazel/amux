#!/usr/bin/env python3
# A stand-in for an ACP agent (Agent Client Protocol, JSON-RPC 2.0 over
# stdio), for tests. It checks what perch sends (jsonrpc field, protocol
# version, absolute cwd, option ids) and exits with an error on anything else.
#
# Prompts: "write NAME" asks to edit NAME in the folder and writes it through
# fs/write_text_file when allowed; "escape PATH" writes PATH through
# fs/write_text_file without asking; "read NAME" reads NAME through
# fs/read_text_file; "terminal" asks for a terminal; "hang" asks for
# permission and never finishes; "dupe" offers two options with one id; "plan" reports a plan of two steps; anything
# else is echoed back (thought first, the message in two chunks).
# Sessions survive a restart (session/load replays their history).
import json, os, sys, uuid

log = os.environ.get("FAKE_CLAUDE_LOG")
def record(entry):
    if log:
        with open(log, "a") as f:
            f.write(json.dumps(entry) + "\n")

record({"argv": sys.argv[1:]})
sessions_file = (log or "/dev/null") + ".acp-sessions"

def load_sessions():
    try:
        return json.load(open(sessions_file))
    except (OSError, ValueError):
        return {}

def save_sessions(s):
    if log:
        json.dump(s, open(sessions_file, "w"))

def out(message):
    message["jsonrpc"] = "2.0"
    sys.stdout.write(json.dumps(message) + "\n")
    sys.stdout.flush()

def fail(why):
    record({"schema_error": why})
    sys.exit("fake-acp: " + why)

sessions = load_sessions()
session = None
cwd = None
next_id = 0
waiting = {}   # our request id -> callback(message)
prompt_id = None
count = 0

def update(u):
    out({"method": "session/update", "params": {"sessionId": session, "update": u}})

def history(role, text):
    sessions.setdefault(session, []).append([role, text])
    save_sessions(sessions)

def ask(method, params, then):
    global next_id
    next_id += 1
    waiting[next_id] = then
    out({"id": next_id, "method": method, "params": params})

def say(text):
    update({"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": text}})
    history("agent", text)

def finish(reason="end_turn"):
    global prompt_id
    if prompt_id is not None:
        out({"id": prompt_id, "result": {"stopReason": reason, "usage": {"totalTokens": 42}}})
        prompt_id = None

def tool(id, status, **more):
    u = {"sessionUpdate": "tool_call_update", "toolCallId": id, "status": status}
    u.update(more)
    update(u)

def run(text):
    global count
    count += 1
    call = f"call_{count}"
    if text.startswith("write "):
        name = text[6:]
        path = os.path.join(cwd, name)
        update({"sessionUpdate": "tool_call", "toolCallId": call, "title": f"Write {name}",
                "kind": "edit", "status": "pending", "locations": [{"path": path}],
                "content": [{"type": "diff", "path": path, "oldText": None, "newText": "hi\n"}]})
        def answered(m):
            outcome = m.get("result", {}).get("outcome", {})
            if outcome.get("outcome") == "cancelled":
                return finish("cancelled")
            option = outcome.get("optionId")
            if option not in ("once", "always", "reject"):
                fail(f"optionId {option!r}")
            if option == "reject":
                tool(call, "failed", content=[{"type": "content", "content": {"type": "text", "text": "rejected"}}])
                return finish()
            def wrote(w):
                if "error" in w:
                    tool(call, "failed")
                else:
                    tool(call, "completed")
                finish()
            ask("fs/write_text_file", {"sessionId": session, "path": path, "content": "hi\n"}, wrote)
        ask("session/request_permission", {
            "sessionId": session,
            "toolCall": {"toolCallId": call, "title": f"Write {name}", "kind": "edit"},
            "options": [
                {"optionId": "once", "name": "Allow", "kind": "allow_once"},
                {"optionId": "always", "name": "Always allow", "kind": "allow_always"},
                {"optionId": "reject", "name": "Reject", "kind": "reject_once"},
            ]}, answered)
    elif text.startswith("escape "):
        def wrote(w):
            say("refused: " + w.get("error", {}).get("message", "") if "error" in w else "wrote it")
            finish()
        ask("fs/write_text_file", {"sessionId": session, "path": text[7:], "content": "x"}, wrote)
    elif text.startswith("read "):
        def read(r):
            say("read: " + r.get("result", {}).get("content", "") if "result" in r
                else "refused: " + r["error"]["message"])
            finish()
        ask("fs/read_text_file", {"sessionId": session, "path": os.path.join(cwd, text[5:])}, read)
    elif text == "terminal":
        def refused(r):
            say("terminal refused" if "error" in r else "terminal given")
            finish()
        ask("terminal/create", {"sessionId": session, "command": "ls"}, refused)
    elif text == "hang":
        update({"sessionUpdate": "tool_call", "toolCallId": call, "title": "Run make",
                "kind": "execute", "status": "pending", "rawInput": {"command": "make"}})
        ask("session/request_permission", {
            "sessionId": session, "toolCall": {"toolCallId": call},
            "options": [{"optionId": "once", "name": "Allow", "kind": "allow_once"},
                        {"optionId": "reject", "name": "Reject", "kind": "reject_once"}]},
            lambda m: None)
    elif text == "dupe":
        update({"sessionUpdate": "tool_call", "toolCallId": call, "title": "Run rm",
                "kind": "execute", "status": "pending", "rawInput": {"command": "rm -rf x"}})
        def answered(m):
            say("dupe: " + json.dumps(m.get("result", {}).get("outcome")))
            finish()
        ask("session/request_permission", {
            "sessionId": session, "toolCall": {"toolCallId": call},
            "options": [{"optionId": "a", "name": "Reject", "kind": "reject_once"},
                        {"optionId": "a", "name": "Allow", "kind": "allow_once"}]}, answered)
    elif text == "plan":
        update({"sessionUpdate": "plan", "entries": [
            {"content": "Read the code", "priority": "high", "status": "completed"},
            {"content": "Fix the bug", "priority": "high", "status": "in_progress"}]})
        say("planned")
        finish()
    else:
        update({"sessionUpdate": "agent_thought_chunk", "content": {"type": "text", "text": "thinking"}})
        update({"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "echo: "}})
        say(text)
        sessions[session][-1][1] = "echo: " + text
        save_sessions(sessions)
        finish()

for line in sys.stdin:
    m = json.loads(line)
    if m.get("jsonrpc") != "2.0":
        fail("missing jsonrpc 2.0")
    method, id, params = m.get("method"), m.get("id"), m.get("params") or {}
    if method is None:
        record({"answer": m})
        then = waiting.pop(id, None)
        if then:
            then(m)
        continue
    record({"request": method, "params": params} if id is not None else {"notification": method, "params": params})
    if method == "initialize":
        if params.get("protocolVersion") != 1:
            fail(f"protocolVersion {params.get('protocolVersion')!r}")
        version = int(os.environ.get("FAKE_ACP_VERSION", "1"))
        out({"id": id, "result": {"protocolVersion": version,
                                   "agentCapabilities": {"loadSession": True}, "authMethods": []}})
    elif method in ("session/new", "session/load"):
        cwd = params.get("cwd")
        if not cwd or not os.path.isabs(cwd) or params.get("mcpServers") != []:
            fail(f"bad session params {params!r}")
        modes = {"currentModeId": "default",
                 "availableModes": [{"id": "default", "name": "Ask"}, {"id": "acceptEdits", "name": "Edits"}]}
        if method == "session/new":
            session = "ses_" + uuid.uuid4().hex[:12]
            sessions[session] = []
            save_sessions(sessions)
            out({"id": id, "result": {"sessionId": session, "modes": modes,
                                       "models": {"currentModelId": "fake-acp-model", "availableModels": []}}})
        else:
            if params.get("sessionId") not in sessions:
                out({"id": id, "error": {"code": -32002, "message": "session not found"}})
                continue
            session = params["sessionId"]
            for role, text in sessions[session]:
                kind = "user_message_chunk" if role == "user" else "agent_message_chunk"
                update({"sessionUpdate": kind, "content": {"type": "text", "text": text}})
            out({"id": id, "result": {"modes": modes}})
    elif method == "session/set_mode":
        out({"id": id, "result": {}})
    elif method == "session/prompt":
        if params.get("sessionId") != session:
            fail("prompt for another session")
        prompt_id = id
        text = params["prompt"][0]["text"]
        history("user", text)
        run(text)
    elif method == "session/cancel":
        finish("cancelled")
    else:
        out({"id": id, "error": {"code": -32601, "message": "unknown method"}})
