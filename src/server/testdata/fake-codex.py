#!/usr/bin/env python3
# A stand-in for `codex app-server` over stdio, for tests. Message shapes
# follow the app-server's generated schema (`codex app-server
# generate-json-schema`): JSON-RPC lines without a "jsonrpc" field, v2
# thread/turn/item notifications and approval requests. It checks what perch
# sends against the same schema (required fields, decision values) and exits
# with an error on anything else, including an approval policy of "never", a
# "danger-full-access" sandbox or approvals routed to anyone but the user.
#
# "touch NAME" asks to run a command and creates NAME when accepted, "patch
# NAME" asks to apply a file change that creates NAME, "hang" asks and never
# finishes; "limit" fails the turn with the usageLimitExceeded error; "meter N"
# reports a context of N tokens, "compact" compacts and reports the smaller
# context, "compact-quiet" compacts without reporting it; "plan N" reports a
# plan of N steps, the first done and the second in progress ("plan-other N"
# for another thread); anything else is
# echoed back as an agent message. FAKE_RESETS=N reports N reset credits;
# FAKE_RESET_OUTCOME names what spending one answers ("silent": nothing,
# "error": a JSON-RPC error).
import json, os, sys, uuid

args = sys.argv[1:]
log = os.environ.get("FAKE_CLAUDE_LOG")
def record(entry):
    if log:
        with open(log, "a") as f:
            f.write(json.dumps(entry) + "\n")

record({"argv": args})
record({"env": {k: v for k, v in os.environ.items() if k.startswith(("PERCH", "AMUX", "FAKE_MCP"))}
        | {"PID": str(os.getpid()), "SID": str(os.getsid(0))}})
if args[:1] != ["app-server"]:
    sys.exit("usage: fake-codex app-server [-c key=value]")
# Threads that had a turn survive a restart, like Codex's rollout files.
threads_file = (log or "/dev/null") + ".threads"
turns_file = (log or "/dev/null") + ".turns"

def out(message):
    sys.stdout.write(json.dumps(message) + "\n")
    sys.stdout.flush()

def fail(why):
    record({"schema_error": why})
    sys.exit("fake-codex: " + why)

def need(params, *keys):
    for k in keys:
        if k not in params:
            fail(f"missing {k}")

def check_thread(params):
    if params.get("approvalPolicy") not in ("untrusted", "on-request"):
        fail(f"approvalPolicy {params.get('approvalPolicy')!r}")
    if params.get("sandbox") not in ("read-only", "workspace-write"):
        fail(f"sandbox {params.get('sandbox')!r}")
    if params.get("approvalsReviewer") != "user":
        fail(f"approvalsReviewer {params.get('approvalsReviewer')!r}")

def known_threads():
    try:
        return set(open(threads_file).read().split())
    except OSError:
        return set()

def stored_turns(source):
    try:
        with open(turns_file) as f:
            entries = (json.loads(line) for line in f)
            return [entry["turn"] for entry in entries if entry["thread"] == source]
    except FileNotFoundError:
        return []

def persist_turns(owner, turns):
    with open(turns_file, "a") as f:
        f.write("".join(json.dumps({"thread": owner, "turn": t}) + "\n" for t in turns))

initialized = False
thread = None
count = 0
existing_thread = False
active_turn = None
active_prompt = None
pending = {}  # our request id -> (kind, item id, name, turn id)

used = 0  # tokens of the thread so far
# Free reset credits the account holds; none reported without FAKE_RESETS.
resets_left = int(os.environ["FAKE_RESETS"]) if os.environ.get("FAKE_RESETS") else None
did_reset = False

def token_usage(turn, context):
    global used
    used += context
    def breakdown(n):
        return {"totalTokens": n, "inputTokens": n - 10, "cachedInputTokens": 0,
                "cacheWriteInputTokens": 0, "outputTokens": 10, "reasoningOutputTokens": 0}
    out({"method": "thread/tokenUsage/updated", "params": {"threadId": thread, "turnId": turn,
         "tokenUsage": {"last": breakdown(context), "total": breakdown(used),
                        "modelContextWindow": 200000}}})

def item_note(method, item, turn):
    out({"method": method, "params": {"item": item, "threadId": thread, "turnId": turn,
         ("completedAtMs" if method.endswith("completed") else "startedAtMs"): 1}})

def finish(turn, text, status="completed"):
    if status == "completed":
        persist_turns(thread, [{
            "id": turn, "status": status, "items": [
                {"type": "userMessage", "id": f"user_{turn}",
                 "content": [{"type": "text", "text": active_prompt, "text_elements": []}]},
                {"type": "agentMessage", "id": f"msg_{turn}", "text": text},
            ],
        }])
    item_note("item/completed", {"type": "agentMessage", "id": f"msg_{turn}", "text": text,
              "phase": None, "memoryCitation": None, "delivery": None, "questions": None}, turn)
    out({"method": "turn/completed", "params": {"threadId": thread, "turn": {
        "id": turn, "rootTurnId": None, "items": [], "itemsView": "notLoaded", "status": status,
        "error": None, "startedAt": 1, "completedAt": 2, "durationMs": 5}}})

for line in sys.stdin:
    message = json.loads(line)
    if "jsonrpc" in message:
        fail("jsonrpc field")
    method = message.get("method")
    params = message.get("params") or {}
    if method is not None and "id" in message:
        record({"request": method, "params": params})
    elif method is not None:
        record({"notification": method})
    if method == "initialize":
        need(params, "clientInfo", "capabilities")
        need(params["clientInfo"], "name", "version")
        need(params["capabilities"], "experimentalApi", "requestAttestation")
        out({"id": message["id"], "result": {"userAgent": "fake/0", "codexHome": "/nonexistent",
             "platformFamily": "unix", "platformOs": "linux"}})
    elif method == "initialized":
        initialized = True
    elif not initialized and method is not None:
        fail(f"{method} before initialized")
    elif method in ("thread/start", "thread/resume", "thread/fork"):
        check_thread(params)
        turns = []
        forked_from = None
        existing_thread = method != "thread/start"
        if existing_thread:
            need(params, "threadId")
            source = params["threadId"]
            if source not in known_threads():
                out({"id": message["id"], "error": {"code": -32600,
                     "message": f"no rollout found for thread id {source}"}})
                continue
            thread = source
            if method == "thread/fork":
                need(params, "lastTurnId")
                source_turns = stored_turns(source)
                boundary = next((i for i, t in enumerate(source_turns)
                                 if t["id"] == params["lastTurnId"]), None)
                if boundary is None:
                    out({"id": message["id"], "error": {"code": -32602,
                         "message": "no completed turn at the requested fork point"}})
                    continue
                turns = source_turns[:boundary + 1]
                thread = str(uuid.uuid4())
                forked_from = source
                persist_turns(thread, turns)
                with open(threads_file, "a") as f:
                    f.write(thread + "\n")
        else:
            thread = str(uuid.uuid4())
        out({"id": message["id"], "result": {"thread": {"id": thread, "cwd": params.get("cwd"),
             "forkedFromId": forked_from, "turns": [] if params.get("excludeTurns") else turns},
             "model": params.get("model") or "fake-codex-model",
             "modelProvider": "fake", "serviceTier": None, "disabledPluginIds": [],
             "cwd": params.get("cwd"), "instructionSources": [],
             "approvalPolicy": params["approvalPolicy"], "approvalsReviewer": "user",
             "sandbox": {"type": {"read-only": "readOnly", "workspace-write": "workspaceWrite"}
                         [params["sandbox"]]}, "reasoningEffort": None}
             | json.loads(os.environ.get("FAKE_CODEX_THREAD") or "{}")})
        out({"method": "thread/started", "params": {"thread": {"id": thread}}})
    elif method == "turn/start":
        need(params, "threadId", "input")
        if params["threadId"] != thread:
            fail("turn for another thread")
        for part in params["input"]:
            need(part, "type", "text", "text_elements")
        if params.get("effort", "medium") not in ("minimal", "low", "medium", "high", "xhigh"):
            fail(f"effort {params.get('effort')!r}")
        text = params["input"][0]["text"]
        record({"prompt": text})
        with open(threads_file, "a") as f:
            f.write(thread + "\n")
        count += 1
        turn = f"turn_{uuid.uuid4()}" if existing_thread else f"turn_{count}"
        active_turn = turn
        active_prompt = text
        out({"id": message["id"], "result": {"turn": {"id": turn, "items": [], "status": "inProgress"}}})
        out({"method": "turn/started", "params": {"threadId": thread, "turn": {"id": turn,
             "items": [], "status": "inProgress"}}})
        word = text.split()[0]
        if text == "limit":
            out({"method": "turn/completed", "params": {"threadId": thread, "turn": {
                "id": turn, "rootTurnId": None, "items": [], "itemsView": "notLoaded",
                "status": "failed", "error": {"message": "You've hit your usage limit.",
                "codexErrorInfo": "usageLimitExceeded", "additionalDetails": None},
                "startedAt": 1, "completedAt": 2, "durationMs": 5}}})
            continue
        if text.startswith("[perch] handoff brief"):
            record({"brief": True})
            finish(turn, "Continue: fake codex task\n## Goal\nKeep going.\n## Done\nnothing yet")
        elif text == "hold":
            pass  # the turn runs until turn/steer (#80)
        elif word == "meter":
            token_usage(turn, int(text.split()[1]))
            finish(turn, "metered")
        elif word in ("plan", "plan-other"):
            steps = [{"step": f"Step {i + 1}",
                      "status": "completed" if i == 0 else "inProgress" if i == 1 else "pending"}
                     for i in range(int(text.split()[1]))]
            out({"method": "turn/plan/updated", "params": {
                 "threadId": thread if word == "plan" else "thread-elsewhere", "turnId": turn,
                 "explanation": "Fake plan", "plan": steps}})
            finish(turn, "planned")
        elif word in ("compact", "compact-quiet"):
            item = {"type": "contextCompaction", "id": f"cc_{count}"}
            item_note("item/started", item, turn)
            if word == "compact":
                token_usage(turn, 31000)
            item_note("item/completed", item, turn)
            # Also sent, deprecated: it must not count a second time.
            out({"method": "thread/compacted", "params": {"threadId": thread, "turnId": turn}})
            finish(turn, "compacted")
        elif word in ("touch", "patch") or text == "hang":
            name = text.split()[1] if text != "hang" else "never"
            item = f"call_{count}"
            request = 100 + count
            if word == "patch":
                changes = [{"path": os.path.join(os.getcwd(), name), "kind": {"type": "add"},
                            "diff": "+created by a patch\n"}]
                item_note("item/started", {"type": "fileChange", "id": item, "changes": changes,
                          "status": "inProgress"}, turn)
                out({"id": request, "method": "item/fileChange/requestApproval", "params": {
                    "threadId": thread, "turnId": turn, "itemId": item, "startedAtMs": 1,
                    "reason": f"Create {name}"}})
            else:
                command = f"/bin/sh -c 'touch {name}'"
                item_note("item/started", {"type": "commandExecution", "id": item,
                          "command": command, "cwd": os.getcwd(), "processId": None,
                          "source": "agent", "status": "inProgress", "commandActions": [],
                          "aggregatedOutput": None, "exitCode": None, "durationMs": None}, turn)
                out({"id": request, "method": "item/commandExecution/requestApproval", "params": {
                    "kind": "command", "threadId": thread, "turnId": turn, "itemId": item,
                    "startedAtMs": 1, "environmentId": None, "command": command,
                    "cwd": os.getcwd(), "reason": f"Create {name}"}})
            pending[request] = (word, item, name, turn)
        else:
            item_note("item/completed", {"type": "reasoning", "id": f"rs_{count}",
                      "summary": ["Echoing the prompt."], "content": []}, turn)
            finish(turn, "echo: " + (text[:60] if text.startswith("[perch]") else text))
    elif method == "config/read":
        if params.get("includeLayers") is not False:
            fail("config/read with layers")
        out({"id": message["id"], "result": {"origins": {}, "layers": None, "config": {
             "model_context_window": None, "model_auto_compact_token_limit": 150000,
             "model_auto_compact_token_limit_scope": None}
             | json.loads(os.environ.get("FAKE_CODEX_CONFIG") or "{}")}})
    elif method == "account/rateLimits/read":
        percent = 100 if resets_left is not None and not did_reset else 3
        out({"id": message["id"], "result": {"ordinaryUsageAllowed": percent < 100,
             "rateLimits": {"limitId": "codex",
                 "primary": {"usedPercent": percent, "windowDurationMins": 300, "resetsAt": 1767225600},
                 "secondary": {"usedPercent": 78, "windowDurationMins": 10080, "resetsAt": 1767600000}},
             "rateLimitsByLimitId": None,
             "rateLimitResetCredits": None if resets_left is None else
                 {"availableCount": resets_left, "credits": None}}})
    elif method == "account/rateLimitResetCredit/consume":
        need(params, "idempotencyKey")
        record({"consume": params})
        outcome = os.environ.get("FAKE_RESET_OUTCOME") or "reset"
        if outcome == "silent":
            continue
        if outcome == "error":
            out({"id": message["id"], "error": {"code": -32000, "message": "backend unreachable"}})
            continue
        if outcome == "reset":
            resets_left -= 1
            did_reset = True
        out({"id": message["id"], "result": {"outcome": outcome}})
    elif method == "turn/steer":
        need(params, "threadId", "expectedTurnId", "input")
        record({"steer": params["input"][0]["text"], "turn": params["expectedTurnId"]})
        if params["expectedTurnId"] != active_turn or params["input"][0]["text"].startswith("refuse"):
            out({"id": message["id"], "error": {"code": -32600, "message": "no such turn"}})
            continue
        out({"id": message["id"], "result": {"turnId": params["expectedTurnId"]}})
        finish(params["expectedTurnId"], "steered: " + params["input"][0]["text"])
    elif method == "turn/interrupt":
        need(params, "threadId", "turnId")
        out({"id": message["id"], "result": {}})
    elif method is None and "id" in message:
        # A response to one of our approval requests.
        record({"answer": message})
        if message["id"] not in pending:
            continue
        word, item, name, turn = pending.pop(message["id"])
        if "error" in message:
            fail("an approval answered with an error")
        decision = message["result"]["decision"]
        if decision not in ("accept", "acceptForSession", "decline", "cancel"):
            fail(f"decision {decision!r}")
        out({"method": "serverRequest/resolved", "params": {"threadId": thread,
             "requestId": message["id"]}})
        accepted = decision in ("accept", "acceptForSession")
        if accepted:
            open(name, "w").close()
        if word == "patch":
            item_note("item/completed", {"type": "fileChange", "id": item, "changes": [
                {"path": os.path.join(os.getcwd(), name), "kind": {"type": "add"},
                 "diff": "+created by a patch\n"}],
                "status": "completed" if accepted else "declined"}, turn)
        else:
            item_note("item/completed", {"type": "commandExecution", "id": item,
                      "command": f"touch {name}", "cwd": os.getcwd(), "processId": None,
                      "source": "agent", "status": "completed" if accepted else "declined",
                      "commandActions": [], "aggregatedOutput": "", "exitCode": 0 if accepted else None,
                      "durationMs": 1}, turn)
        finish(turn, "DONE" if accepted else "DENIED")
    elif method is not None and "id" in message:
        out({"id": message["id"], "error": {"code": -32601, "message": "unknown method"}})
