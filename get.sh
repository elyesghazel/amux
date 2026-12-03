#!/bin/sh
# Install or update perch:
#
#   curl -fsSL https://raw.githubusercontent.com/elyesghazel/perch/main/get.sh | sh
#
# Downloads the static perch from the latest GitHub release into ~/.local/bin
# (x86_64 and aarch64 Linux), or builds it with cargo when there's no build for
# this machine. Run it again to update.
#
#   … | sh -s -- --uninstall      remove perch (your config stays)
#   … | sh -s -- --source         build from source instead of downloading
set -eu

REPO="elyesghazel/perch"
ROOT="${PERCH_ROOT:-$HOME/.local}"

say() { printf '\033[1;38;2;137;180;250m❯\033[0m %s\n' "$*"; }
die() { printf '\033[38;2;243;139;168m✗\033[0m %s\n' "$*" >&2; exit 1; }
has() { command -v "$1" >/dev/null 2>&1; }

action=install
source=no
for arg in "$@"; do
    case "$arg" in
        --uninstall) action=uninstall ;;
        --source) source=yes ;;
        *) die "unknown option $arg" ;;
    esac
done

bin="$ROOT/bin/perch"

if [ "$action" = uninstall ]; then
    rm -f "$bin"
    say "perch removed. Your config is still in ${XDG_CONFIG_HOME:-$HOME/.config}/perch"
    exit 0
fi

[ "$(uname -s)" = Linux ] || die "perch is for Linux (macOS: build it with cargo, untested)"
mkdir -p "$ROOT/bin"
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT

got=no
arch=$(uname -m)
case "$arch" in
    x86_64 | amd64) arch=x86_64 ;;
    aarch64 | arm64) arch=aarch64 ;;
    *) arch="" ;;
esac

if [ "$source" = no ] && [ -n "$arch" ] && has curl; then
    say "downloading perch ($arch)"
    url="${PERCH_URL:-https://github.com/$REPO/releases/latest/download/perch-$arch-linux.tar.gz}"
    if curl -fsSL "$url" -o "$tmp/perch.tar.gz" && curl -fsSL "$url.sha256" -o "$tmp/perch.tar.gz.sha256"; then
        (cd "$tmp" && sed 's/ .*/  perch.tar.gz/' perch.tar.gz.sha256 | sha256sum -c --quiet) || die "the download is damaged; try again"
        tar xzf "$tmp/perch.tar.gz" -C "$tmp"
        if "$tmp/perch-$arch-linux/perch" --version >/dev/null 2>&1; then
            install -m 755 "$tmp/perch-$arch-linux/perch" "$bin.new" && mv "$bin.new" "$bin"
            got=yes
        fi
    else
        say "no ready-built perch to download, building it instead"
    fi
fi

if [ "$got" = no ]; then
    has cargo || die "building perch needs Rust: https://rustup.rs, then run this again"
    has git || die "building perch needs git"
    say "building perch with cargo (takes a minute)"
    git clone -q --depth 1 "https://github.com/$REPO" "$tmp/src"
    (cd "$tmp/src" && cargo build --release --locked)
    install -m 755 "$tmp/src/target/release/perch" "$bin.new" && mv "$bin.new" "$bin"
fi

say "installed $("$bin" --version) to $bin"
case ":$PATH:" in
    *":$ROOT/bin:"*) ;;
    *) say "add $ROOT/bin to your PATH, e.g. echo 'export PATH=\"$ROOT/bin:\$PATH\"' >> ~/.bashrc" ;;
esac
if [ -e "$ROOT/bin/amux" ]; then say "amux is now perch; the old amux binary can be removed"; fi
say "start it with: perch   (or: perch claude)"
