#!/usr/bin/env bash
# Exercise a release install immediately after a developer build in the same target.
set -euo pipefail
cd "$(dirname "$0")/../.."
scratch=$(mktemp -d)
trap 'rm -rf "$scratch"' EXIT

server=$(python3 scripts/build-bin.py apps/server/Cargo.toml ritornel-server --release --features invent)
"$server" invent --data-dir "$scratch/data" --root "$scratch/root" --albums 1

export RITORNEL_APP_DIR="$scratch/apps" RITORNEL_BIN_DIR="$scratch/bin"
if [[ $(uname -s) == Linux ]]; then
    export MISE_DATA_DIR="${MISE_DATA_DIR:-${XDG_DATA_HOME:-$HOME/.local/share}/mise}"
    export XDG_DATA_HOME="$scratch/share"
fi
scripts/install.sh
if [[ $(uname -s) == Darwin ]]; then
    payload="$RITORNEL_APP_DIR/Ritornel.app/Contents/MacOS"
else
    payload="$RITORNEL_APP_DIR/ritornel"
fi
python3 scripts/check-shipped-server.py "$payload/ritornel-server" --desktop "$payload/ritornel-desktop"
python3 scripts/check-shipped-server.py "$RITORNEL_BIN_DIR/ritornel-server"
