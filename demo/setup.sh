#!/usr/bin/env bash
# Builds a throwaway HOME for the demo recording: two git repos, a fake agent
# and an perch config. Usage: demo/setup.sh /path/to/demohome
set -e
H=${1:?demohome}
here=$(cd "$(dirname "$0")" && pwd)
rm -rf "$H"; mkdir -p "$H/bin" "$H/.config/perch"
cp "$here/fake-agent" "$H/bin/claude"
for p in api:main web:feat/navbar; do
  d="$H/projects/${p%%:*}"; mkdir -p "$d"
  git -C "$d" init -q -b "${p#*:}"
  mkdir -p "$d/src"
  case ${p%%:*} in
    api) touch "$d/src/"{server.ts,db.ts} "$d/package.json"; msgs="init api|add login route|hash passwords with argon2" ;;
    web) touch "$d/src/"{App.tsx,main.tsx} "$d/package.json"; msgs="init web|add navbar|dark mode" ;;
  esac
  IFS='|'; for m in $msgs; do
    echo "$m" >> "$d/CHANGES"; git -C "$d" add -A
    git -C "$d" -c user.name=demo -c user.email=demo@example.com commit -qm "$m"
  done; unset IFS
done
cat > "$H/.bashrc" <<RC
export PATH="$H/bin:\$PATH"
PS1="\\[\\e[2m\\]\\w\\[\\e[0m\\] \\$ "
RC
cat > "$H/.config/perch/config.toml" <<CFG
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
