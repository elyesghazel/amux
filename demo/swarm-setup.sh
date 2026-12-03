#!/usr/bin/env bash
# Throwaway HOME for the swarm demo: a small project with three buggy files and
# an perch config whose claude preset uses $CLAUDE_CONFIG_DIR (if set).
# Usage: demo/swarm-setup.sh /tmp/perchdemo
set -e
H=${1:?demohome}
rm -rf "$H"; mkdir -p "$H/.config/perch" "$H/projects/shop/src"
cd "$H/projects/shop"
cat > src/cart.js <<'JS'
export function total(items, discount = 0) {
  const sum = items.reduce((s, i) => s + i.price * i.qty, 0);
  // discount is a percentage, e.g. 15 for 15%
  return sum - sum * discount / 10;
}
JS
cat > src/auth.js <<'JS'
export function checkToken(token) {
  if (!token) throw new Error("no token");
  if (Date.now() < token.expires) throw new Error("token expired");
  return token.user;
}

export function login(user, password) {
  return user.password == password;
}
JS
cat > src/search.js <<'JS'
export function page(results, n, size = 20) {
  const start = n * size;
  return results.slice(start, start + size - 1);
}
JS
git init -q -b main
git -c user.name=demo -c user.email=demo@example.com add -A
git -c user.name=demo -c user.email=demo@example.com commit -qm "shop"
{
  echo 'default_preset = "claude"'
  echo '[agents]'
  echo 'ask_before_spawn = false'
  echo '[[presets]]'
  echo 'name = "shell"'
  echo 'command = []'
  echo '[[presets]]'
  echo 'name = "claude"'
  echo 'command = ["claude"]'
  echo 'claude_hooks = true'
  [ -n "${CLAUDE_CONFIG_DIR:-}" ] && echo "env = { CLAUDE_CONFIG_DIR = \"$CLAUDE_CONFIG_DIR\" }"
} > "$H/.config/perch/config.toml"
printf 'PS1="\\[\\e[2m\\]\\w\\[\\e[0m\\] \\$ "\n' > "$H/.bashrc"
