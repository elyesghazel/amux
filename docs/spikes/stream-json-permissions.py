#!/usr/bin/env python3
"""Drive `claude -p` in stream-json mode and log how permission prompts surface.

usage: spike.py <variant> <workdir> <logfile>
  variant: plain  -> no extra flags
           stdio  -> --permission-prompt-tool stdio
           none   -> --permission-prompts none
"""
import json, subprocess, sys, time, select

variant, workdir, logfile = sys.argv[1], sys.argv[2], sys.argv[3]
cmd = ["claude", "-p", "--model", "haiku", "--safe-mode", "--setting-sources", "",
       "--input-format", "stream-json", "--output-format", "stream-json", "--verbose",
       "--permission-mode", "default"]
if variant == "stdio":
    cmd += ["--permission-prompt-tool", "stdio"]
elif variant == "none":
    cmd += ["--permission-prompts", "none"]

log = open(logfile, "w")
def rec(direction, obj):
    log.write(f"{direction} {json.dumps(obj)}\n"); log.flush()

p = subprocess.Popen(cmd, cwd=workdir, stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                     stderr=subprocess.PIPE, text=True, bufsize=1)
def send(obj):
    rec(">>", obj); p.stdin.write(json.dumps(obj) + "\n"); p.stdin.flush()

send({"type": "control_request", "request_id": "init-1",
      "request": {"subtype": "initialize", "hooks": None}})
send({"type": "user", "message": {"role": "user", "content":
      "Use the Bash tool to run exactly: touch spike-ok.txt  -- then reply DONE."}})

deadline = time.time() + 120
while time.time() < deadline:
    r, _, _ = select.select([p.stdout], [], [], 1)
    if not r:
        if p.poll() is not None: break
        continue
    line = p.stdout.readline()
    if not line: break
    try: msg = json.loads(line)
    except Exception:
        rec("<<raw", line.strip()); continue
    rec("<<", msg)
    if msg.get("type") == "control_request":
        req = msg["request"]
        if req.get("subtype") == "can_use_tool":
            send({"type": "control_response", "response": {
                "subtype": "success", "request_id": msg["request_id"],
                "response": {"behavior": "allow", "updatedInput": req.get("input", {})}}})
    if msg.get("type") == "result":
        break
p.stdin.close()
try: p.wait(10)
except Exception: p.kill()
log.write("STDERR " + p.stderr.read()[:2000] + "\n")
log.close()
