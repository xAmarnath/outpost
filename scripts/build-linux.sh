#!/usr/bin/env bash
set -euo pipefail
root=$(cd "$(dirname "$0")/.." && pwd)
cd "$root"
export PATH="$HOME/.cargo/bin:$PATH"
export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-${XDG_CACHE_HOME:-$HOME/.cache}/outpost/target}"
if [[ $(uname -s) != Linux || $(uname -m) != x86_64 ]]; then
    echo 'These release filenames require Linux x86_64.' >&2
    exit 1
fi
mkdir -p dist
case "${1:-all}" in
    server) cargo build --locked --release -p outpost-server ;;
    relay) cargo build --locked --release -p outpost-transport --bin outpost-relay ;;
    all) cargo build --locked --release -p outpost-server -p outpost-transport --bins ;;
    *) echo 'Usage: build-linux.sh [server|relay|all]' >&2; exit 1 ;;
esac
if [[ ${1:-all} != relay ]]; then cp "$CARGO_TARGET_DIR/release/outpost-server" dist/outpost-server-linux-amd64; fi
if [[ ${1:-all} != server ]]; then cp "$CARGO_TARGET_DIR/release/outpost-relay" dist/outpost-relay; fi
