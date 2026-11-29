#!/usr/bin/env python3
"""Exercise xwin SDK handoff and worker/bundle staging without downloading SDKs."""
import os
from pathlib import Path
import shutil
import subprocess
import tarfile
import tempfile
import unittest


class WindowsBuildTest(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        self.root = Path(self.tmp.name)
        scripts = self.root / "scripts"
        scripts.mkdir()
        for name in ("mise-cargo.sh", "build-xwin.sh", "build-windows-worker.sh", "build-bundle.sh"):
            shutil.copy2(Path(__file__).parent / name, scripts / name)
        self.bin = self.root / "bin"
        self.bin.mkdir()
        self.sdk = self.root / "custom-sdk"
        for path in ("crt/include", "sdk/include/ucrt", "sdk/lib/ucrt/x86_64", "crt/lib/x86_64", "sdk/lib/um/x86_64"):
            (self.sdk / path).mkdir(parents=True)
        self.write_tool("mise", '#!/bin/sh\n[ "$1" = install ] && exit 0\nshift 2\nexec "$@"\n')
        self.write_tool("rustc", '#!/bin/sh\necho "host: x86_64-unknown-linux-gnu"\n')
        self.write_tool("cargo-xwin", '#!/bin/sh\nexit 0\n')
        self.write_tool("cargo", '''#!/usr/bin/env python3
import os, sys
from pathlib import Path
args = sys.argv[1:]
root = Path.cwd()
if args[:2] == ["xwin", "env"]:
    print("export BINDGEN_EXTRA_CLANG_ARGS_x86_64_pc_windows_msvc='-I" + os.environ["XWIN_CACHE_DIR"] + "/crt/include -Iunused';")
    sys.exit(0)
assert "--locked" in args, args
profile = "release" if "--release" in args else "debug"
out = Path(os.environ["CARGO_TARGET_DIR"])
assert os.environ["CARGO_BUILD_BUILD_DIR"] == str(root / ".cache/rust-build")
if args[0] == "xwin":
    assert args[1] == "build", args
    assert args[args.index("--target") + 1] == "x86_64-pc-windows-msvc"
    libc = Path(os.environ["ZIG_LIBC"]).read_text()
    assert "sys_include_dir=" + os.environ["XWIN_CACHE_DIR"] + "/crt/include\\n" in libc
    assert "kernel32_lib_dir=" + os.environ["XWIN_CACHE_DIR"] + "/sdk/lib/um/x86_64\\n" in libc
    assert os.environ["GHOSTTY_SOURCE_DIR"] == "source-override"
    assert os.environ["GHOSTTY_ZIG_SYSTEM_DIR"] == "system-override"
    if os.environ.get("FAIL_XWIN"):
        sys.exit(17)
    out = out / "x86_64-pc-windows-msvc" / profile
    out.mkdir(parents=True, exist_ok=True)
    (out / "agentworks-worker.exe").write_bytes(b"windows worker")
else:
    out = out / profile
    out.mkdir(parents=True, exist_ok=True)
    (out / "agentworks").write_bytes(b"native server")
    (out / "agentworks-worker").write_bytes(b"native worker")
''')
        self.env = dict(os.environ, PATH=f"{self.bin}:{os.environ['PATH']}",
                        MISE_BIN=str(self.bin / "mise"), XWIN_CACHE_DIR=str(self.sdk),
                        GHOSTTY_SOURCE_DIR="source-override", GHOSTTY_ZIG_SYSTEM_DIR="system-override",
                        XWIN_SUBCOMMAND="check")
        self.env.pop("CARGO_BUILD_BUILD_DIR", None)

    def write_tool(self, name, body):
        path = self.bin / name
        path.write_text(body)
        path.chmod(0o755)

    def run_script(self, name, *args):
        return subprocess.run([str(self.root / "scripts" / name), *args],
                              cwd=self.tmp.name, env=self.env, capture_output=True, text=True)

    def test_worker_stages_identical_msvc_artifact(self):
        result = self.run_script("build-windows-worker.sh", "--release")
        self.assertEqual(result.returncode, 0, result.stderr)
        for path in ("target/release/agentworks-worker.exe",
                     "target/release/workers/windows-x86_64/agentworks-worker.exe"):
            self.assertEqual((self.root / path).read_bytes(), b"windows worker")

    def test_bundle_explicit_and_automatic_windows_target(self):
        for args in (("--target", "x86_64-pc-windows-msvc"), ()):
            with self.subTest(args=args):
                result = self.run_script("build-bundle.sh", *args)
                self.assertEqual(result.returncode, 0, result.stderr)
                archive = self.root / "target/bundle/agentworks-linux-x86_64.tar.gz"
                with tarfile.open(archive) as bundle:
                    prefix = "agentworks-linux-x86_64/"
                    for name, content in (("agentworks", b"native server"),
                                          ("workers/linux-x86_64/agentworks-worker", b"native worker"),
                                          ("workers/windows-x86_64/agentworks-worker.exe", b"windows worker")):
                        self.assertEqual(bundle.extractfile(prefix + name).read(), content)

    def test_missing_sdk_directory_fails_before_build(self):
        (self.sdk / "sdk/lib/um/x86_64").rmdir()
        result = self.run_script("build-windows-worker.sh", "--release")
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("missing SDK directory", result.stderr)
        self.assertFalse((self.root / "target/release").exists())

    def test_failed_cross_build_does_not_stage_worker(self):
        self.env["FAIL_XWIN"] = "1"
        result = self.run_script("build-windows-worker.sh", "--release")
        self.assertEqual(result.returncode, 17, result.stderr)
        self.assertFalse((self.root / "target/release/workers/windows-x86_64").exists())


if __name__ == "__main__":
    unittest.main()
