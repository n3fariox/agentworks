#!/usr/bin/env bash
# Runs scripts/remote-runtime/test-launch-cmd.ps1 against this checkout's
# launch.cmd on a Windows host, in a scratch folder under the remote user's
# AppData\Local\Temp, which is removed afterwards. Nothing is installed.
#
#   scripts/windows-launch-test.sh [ssh options...] user@windows-host
#
# The launcher is sent with CRLF line endings, as enrollment bundles it.
# LAUNCH_CMD=<file> tests another launcher, e.g. an older release's.
set -euo pipefail
if [ $# -lt 1 ]; then
  echo "usage: $0 [ssh options...] user@windows-host" >&2
  exit 2
fi
here=$(cd "$(dirname "$0")" && pwd)
dest=${!#}
opts=("${@:1:$#-1}")
dir="AppData/Local/Temp/agentworks-launch-test-$(od -An -N8 -tx1 /dev/urandom | tr -d ' \n')"
win=${dir//\//\\}
stage=$(mktemp -d)
cleanup_local() { rm -rf "$stage"; }
trap cleanup_local EXIT
sed 's/\r$//; s/$/\r/' "${LAUNCH_CMD:-$here/remote-runtime/launch.cmd}" >"$stage/launch.cmd"
cp "$here/remote-runtime/test-launch-cmd.ps1" "$stage/"

remote() { ssh -T -o BatchMode=yes "${opts[@]}" -- "$dest" "$1"; }
remote "mkdir \"%USERPROFILE%\\$win\""
trap 'remote "rmdir /s /q \"%USERPROFILE%\\$win\"" || true; cleanup_local' EXIT
scp -q -o BatchMode=yes "${opts[@]}" -- "$stage/launch.cmd" "$stage/test-launch-cmd.ps1" "$dest:$dir/"
remote "powershell.exe -NoProfile -NonInteractive -ExecutionPolicy Bypass -File \"%USERPROFILE%\\$win\\test-launch-cmd.ps1\" -Launch \"%USERPROFILE%\\$win\\launch.cmd\""
