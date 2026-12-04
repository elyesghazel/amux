#!/usr/bin/env python3
# A stand-in for `gh` in watcher tests. Tests link it into their own folder:
# `api` answers from api.json there ({"path": reply}), every call and its
# stdin is appended to gh.log.
import json, os, sys

here = os.path.dirname(os.path.abspath(sys.argv[0]))
args = sys.argv[1:]
body = sys.stdin.read() if "--body-file" in args else None
with open(os.path.join(here, "gh.log"), "a") as f:
    f.write(json.dumps({"args": args, "stdin": body}) + "\n")
if args[0] == "api":
    path = args[3]
    with open(os.path.join(here, "api.json")) as f:
        replies = json.load(f)
    if path not in replies:
        sys.exit(f"gh: Not Found ({path})")
    print(json.dumps(replies[path]))
elif args[:2] == ["pr", "create"]:
    print("https://github.com/octo/demo/pull/9")
elif args[:2] == ["issue", "comment"]:
    print("https://github.com/octo/demo/issues/7#issuecomment-1")
else:
    sys.exit("gh: unknown command")
