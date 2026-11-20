"""Hermetic Bazel rule to build libghostty-vt static library via rules_zig."""

load("@rules_cc//cc/common:cc_common.bzl", "cc_common")
load("@rules_cc//cc/common:cc_info.bzl", "CcInfo")

def _target_spec(ctx):
    is_windows = ctx.target_platform_has_constraint(ctx.attr._os_windows[platform_common.ConstraintValueInfo])
    is_macos = ctx.target_platform_has_constraint(ctx.attr._os_macos[platform_common.ConstraintValueInfo])
    is_arm64 = ctx.target_platform_has_constraint(ctx.attr._cpu_arm64[platform_common.ConstraintValueInfo])
    arch = "aarch64" if is_arm64 else "x86_64"

    if is_windows:
        return "{}-windows-gnu".format(arch), "ghostty-vt-static.lib", True
    if is_macos:
        return "{}-macos-none".format(arch), "libghostty-vt.a", False
    return "{}-linux-gnu.2.28".format(arch), "libghostty-vt.a", False

def _ghostty_vt_lib_impl(ctx):
    toolchain = ctx.toolchains["@rules_zig//zig:toolchain_type"]
    zig_info = getattr(toolchain, "zigtoolchaininfo", None) or getattr(toolchain, "zig_toolchain_info", None)
    if zig_info == None:
        fail("Unexpected Zig toolchain fields: {}".format(dir(toolchain)))

    zig_exe = zig_info.zig_exe.file if type(zig_info.zig_exe) == "struct" else zig_info.zig_exe
    zig_lib = zig_info.zig_lib.file if type(zig_info.zig_lib) == "struct" else zig_info.zig_lib

    zig_inputs = [zig_exe]
    if zig_lib != None:
        zig_inputs.append(zig_lib)

    zig_target, lib_filename, strip_compiler_rt = _target_spec(ctx)
    out_lib = ctx.actions.declare_file(ctx.label.name + "/" + lib_filename)
    out_include_dir = ctx.actions.declare_directory(ctx.label.name + "/include")

    ghostty_srcs = ctx.files.ghostty_srcs
    zig_system_srcs = ctx.files.zig_system_srcs
    if not ghostty_srcs or not zig_system_srcs:
        fail("ghostty_srcs and zig_system_srcs must not be empty")

    ghostty_root = None
    for f in ghostty_srcs:
        if f.basename == "build.zig" and f.dirname.endswith(f.owner.workspace_root):
            ghostty_root = f.dirname
            break
    if ghostty_root == None:
        ghostty_root = ghostty_srcs[0].owner.workspace_root

    sys_dir = None
    for f in zig_system_srcs:
        if f.basename == ".marker":
            sys_dir = f.dirname
            break
    if sys_dir == None:
        fail("Missing .marker in zig_system_srcs")

    optimize = "Debug" if ctx.var.get("COMPILATION_MODE", "fastbuild") == "dbg" else "ReleaseFast"

    strip_step = ""
    if strip_compiler_rt:
        strip_step = """
for member in $("$ZIG_BIN" ar t "$PREFIX/lib/{lib_filename}" | grep 'compiler_rt\\.obj$' || true); do
  "$ZIG_BIN" ar d "$PREFIX/lib/{lib_filename}" "$member"
done
""".format(lib_filename = lib_filename)

    script = """
set -euo pipefail
WORK="$(mktemp -d)"
trap 'rm -rf "$WORK"' EXIT

ZIG_BIN="$PWD/{zig_exe}"
OUT_LIB="$PWD/{out_lib}"
OUT_INC="$PWD/{out_inc}"
{zig_lib_env}

# Dereference Bazel sandbox symlinks so Zig's InstallDir header walker sees real files.
cp -rL "$PWD/{ghostty_root}" "$WORK/ghostty"
cp -rL "$PWD/{sys_dir}" "$WORK/sys"

PREFIX="$WORK/install"
CACHE="$WORK/zig-cache"
GCACHE="$WORK/zig-global-cache"
mkdir -p "$PREFIX" "$CACHE" "$GCACHE"

cd "$WORK/ghostty"
HOME="$WORK/home" "$ZIG_BIN" build \\
  -Demit-lib-vt=true \\
  -Dtarget={zig_target} \\
  -Doptimize={optimize} \\
  -Dcpu=baseline \\
  -Demit-xcframework=false \\
  -Dapp-runtime=none \\
  --prefix "$PREFIX" \\
  --cache-dir "$CACHE" \\
  --global-cache-dir "$GCACHE" \\
  --system "$WORK/sys"
{strip_step}
mkdir -p "$(dirname "$OUT_LIB")" "$OUT_INC"
cp "$PREFIX/lib/{lib_filename}" "$OUT_LIB"
cp -R "$PREFIX/include/." "$OUT_INC/"
""".format(
        zig_exe = zig_exe.path,
        zig_lib_env = 'export ZIG_LIB_DIR="$PWD/{}"'.format(zig_lib.path) if zig_lib != None else "",
        ghostty_root = ghostty_root,
        sys_dir = sys_dir,
        out_lib = out_lib.path,
        out_inc = out_include_dir.path,
        zig_target = zig_target,
        optimize = optimize,
        lib_filename = lib_filename,
        strip_step = strip_step,
    )

    ctx.actions.run_shell(
        inputs = depset(direct = ghostty_srcs + zig_system_srcs + zig_inputs),
        outputs = [out_lib, out_include_dir],
        command = script,
        mnemonic = "ZigBuildGhosttyVt",
        progress_message = "Building libghostty-vt ({}) via hermetic zig".format(zig_target),
    )

    linking_context = cc_common.create_linking_context(
        linker_inputs = depset([
            cc_common.create_linker_input(
                owner = ctx.label,
                additional_inputs = depset([out_lib]),
                user_link_flags = [out_lib.path],
            ),
        ]),
    )
    compilation_context = cc_common.create_compilation_context(
        includes = depset([out_include_dir.path]),
    )

    return [
        DefaultInfo(files = depset([out_lib, out_include_dir])),
        CcInfo(
            compilation_context = compilation_context,
            linking_context = linking_context,
        ),
    ]

ghostty_vt_lib = rule(
    implementation = _ghostty_vt_lib_impl,
    attrs = {
        "ghostty_srcs": attr.label_list(allow_files = True, mandatory = True),
        "zig_system_srcs": attr.label_list(allow_files = True, mandatory = True),
        "_os_windows": attr.label(default = "@platforms//os:windows"),
        "_os_macos": attr.label(default = "@platforms//os:macos"),
        "_cpu_arm64": attr.label(default = "@platforms//cpu:aarch64"),
    },
    toolchains = [
        "@rules_zig//zig:toolchain_type",
    ],
)
