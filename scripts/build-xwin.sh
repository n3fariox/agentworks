#!/bin/sh
# Cross-build selected Cargo packages for Windows MSVC with the pinned toolchain.
# Usage: scripts/build-xwin.sh [-p PACKAGE] [cargo xwin build options...]
# XWIN_SUBCOMMAND=check (or clippy/test) selects another cargo-xwin command.
# Requires cargo-xwin, clang-cl, lld-link, LLVM tools, CMake and Ninja.
# cargo-xwin downloads Microsoft's CRT/SDK under its license on first use.
set -eu

ROOT=$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd)
cd "$ROOT"
cargo="$ROOT/scripts/mise-cargo.sh"
target=x86_64-pc-windows-msvc

# Keep intermediate artifacts isolated even if the host config shares build-dir.
export CARGO_BUILD_BUILD_DIR="${CARGO_BUILD_BUILD_DIR:-$ROOT/.cache/rust-build}"
export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$ROOT/target}"

# Query, rather than assume, the SDK location so XWIN_CACHE_DIR is respected.
# Do not eval the output: only the CRT include path is needed by Zig.
xwin_env=$("$cargo" xwin env --target "$target")
crt_include=$(printf '%s\n' "$xwin_env" | sed -n "s|^export BINDGEN_EXTRA_CLANG_ARGS_x86_64_pc_windows_msvc='-I\([^ ']*\).*|\1|p")
xwin_dir=${crt_include%/crt/include}
if [ -z "$crt_include" ] || [ "$xwin_dir" = "$crt_include" ]; then
  echo 'build-xwin: cannot locate cargo-xwin SDK; install cargo-xwin (cargo install --locked cargo-xwin) and use its clang-cl backend with a cache path without spaces' >&2
  exit 1
fi
for dir in sdk/include/ucrt crt/include sdk/lib/ucrt/x86_64 crt/lib/x86_64 sdk/lib/um/x86_64; do
  if [ ! -d "$xwin_dir/$dir" ]; then
    echo "build-xwin: missing SDK directory: $xwin_dir/$dir" >&2
    exit 1
  fi
done

# Ghostty runs its own Zig build, outside cargo-xwin's clang-cl integration.
# Preserve upstream's pinned source fetch and GHOSTTY_SOURCE_DIR / system cache
# overrides; only hand Zig the same SDK used by cargo-xwin.
mkdir -p "$ROOT/target"
libc_file="$ROOT/target/xwin-zig-libc-x86_64.txt"
cat > "$libc_file" <<LIBC
include_dir=$xwin_dir/sdk/include/ucrt
sys_include_dir=$xwin_dir/crt/include
crt_dir=$xwin_dir/sdk/lib/ucrt/x86_64
msvc_lib_dir=$xwin_dir/crt/lib/x86_64
kernel32_lib_dir=$xwin_dir/sdk/lib/um/x86_64
gcc_dir=
LIBC
export ZIG_LIBC="$libc_file"
exec "$cargo" xwin "${XWIN_SUBCOMMAND:-build}" --locked --target "$target" "$@"
