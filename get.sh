#!/bin/sh
# Install or update amux:
#
#   curl -fsSL https://raw.githubusercontent.com/elyesghazel/amux/main/get.sh | sh
#
# Downloads the static amux from the latest GitHub release into ~/.local/bin
# (x86_64 and aarch64 Linux), or builds it with cargo when there's no build for
# this machine. Run it again to update.
#
#   … | sh -s -- --uninstall      remove amux (your config stays)
#   … | sh -s -- --source         build from source instead of downloading
set -eu

REPO="elyesghazel/amux"
ROOT="${AMUX_ROOT:-$HOME/.local}"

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

bin="$ROOT/bin/amux"

if [ "$action" = uninstall ]; then
    rm -f "$bin"
    say "amux removed. Your config is still in ${XDG_CONFIG_HOME:-$HOME/.config}/amux"
    exit 0
fi

[ "$(uname -s)" = Linux ] || die "amux is for Linux (macOS: build it with cargo, untested)"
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
    say "downloading amux ($arch)"
    url="${AMUX_URL:-https://github.com/$REPO/releases/latest/download/amux-$arch-linux.tar.gz}"
    if curl -fsSL "$url" -o "$tmp/amux.tar.gz" && curl -fsSL "$url.sha256" -o "$tmp/amux.tar.gz.sha256"; then
        (cd "$tmp" && sed 's/ .*/  amux.tar.gz/' amux.tar.gz.sha256 | sha256sum -c --quiet) || die "the download is damaged; try again"
        tar xzf "$tmp/amux.tar.gz" -C "$tmp"
        if "$tmp/amux-$arch-linux/amux" --version >/dev/null 2>&1; then
            install -m 755 "$tmp/amux-$arch-linux/amux" "$bin.new" && mv "$bin.new" "$bin"
            got=yes
        fi
    else
        say "no ready-built amux to download, building it instead"
    fi
fi

if [ "$got" = no ]; then
    has cargo || die "building amux needs Rust: https://rustup.rs, then run this again"
    has git || die "building amux needs git"
    say "building amux with cargo (takes a minute)"
    git clone -q --depth 1 "https://github.com/$REPO" "$tmp/src"
    (cd "$tmp/src" && cargo build --release --locked)
    install -m 755 "$tmp/src/target/release/amux" "$bin.new" && mv "$bin.new" "$bin"
fi

say "installed $("$bin" --version) to $bin"
case ":$PATH:" in
    *":$ROOT/bin:"*) ;;
    *) say "add $ROOT/bin to your PATH, e.g. echo 'export PATH=\"$ROOT/bin:\$PATH\"' >> ~/.bashrc" ;;
esac
say "start it with: amux   (or: amux claude)"
