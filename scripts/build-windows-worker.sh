#!/bin/sh
# Cross-build the Windows worker and place it beside the server binary as
# agentworks-worker.exe, where host enrollment looks for it. Uses cargo-xwin
# and the MSVC SDK (see build-xwin.sh). Pass --release for the release profile.
set -eu

ROOT=$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd)
export CARGO_TARGET_DIR="$ROOT/target"
profile=debug
for arg; do [ "$arg" = --release ] && profile=release; done
XWIN_SUBCOMMAND=build "$ROOT/scripts/build-xwin.sh" -p agentworks-worker "$@"
mkdir -p "$ROOT/target/$profile"
cp "$ROOT/target/x86_64-pc-windows-msvc/$profile/agentworks-worker.exe" "$ROOT/target/$profile/agentworks-worker.exe"
# The bundle layout, which enrollment prefers (see scripts/build-bundle.sh).
mkdir -p "$ROOT/target/$profile/workers/windows-x86_64"
cp "$ROOT/target/x86_64-pc-windows-msvc/$profile/agentworks-worker.exe" "$ROOT/target/$profile/workers/windows-x86_64/"
echo "Windows worker: target/$profile/workers/windows-x86_64/agentworks-worker.exe"
