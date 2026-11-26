#!/usr/bin/env bash
# Builds a throwaway HOME for the demo recording: two git repos, a fake agent
# and an amux config. Usage: demo/setup.sh /path/to/demohome
set -e
H=${1:?demohome}
here=$(cd "$(dirname "$0")" && pwd)
rm -rf "$H"; mkdir -p "$H/bin" "$H/.config/amux"
cp "$here/fake-agent" "$H/bin/claude"
for p in api:main web:feat/navbar; do
  d="$H/projects/${p%%:*}"; mkdir -p "$d"
  git -C "$d" init -q -b "${p#*:}"
done
cat > "$H/.bashrc" <<RC
export PATH="$H/bin:\$PATH"
PS1="\\[\\e[2m\\]\\w\\[\\e[0m\\] \\$ "
RC
cat > "$H/.config/amux/config.toml" <<CFG
default_preset = "shell"
[rings]
on_idle = false
[[presets]]
name = "shell"
command = []
[[presets]]
name = "claude"
command = ["claude"]
claude_hooks = true
CFG
