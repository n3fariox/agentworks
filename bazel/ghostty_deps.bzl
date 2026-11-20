"""Repository rule to hermetically pre-fetch Ghostty's Zig package cache."""

_ZIG_DEPS = [
    ("uucode-0.2.0-ZZjBPqZVVABQepOqZHR7vV_NcaN-wats0IB6o-Exj6m9", "https://deps.files.ghostty.org/uucode-0.2.0-ZZjBPqZVVABQepOqZHR7vV_NcaN-wats0IB6o-Exj6m9.tar.gz", "d0abee0f4f8bd6eae3c051777e16e7c42d8964aaaa015591c4e565703f465f95", "uucode-0.2.0"),
    ("libxev-0.0.0-86vtc4IcEwCqEYxEYoN_3KXmc6A9VLcm22aVImfvecYs", "https://deps.files.ghostty.org/libxev-34fa50878aec6e5fa8f532867001ab3c36fae23e.tar.gz", "6003ea6b96e4a518a128f932327d79a11bd30996b13b73baeb29916379487dd7", "libxev-34fa50878aec6e5fa8f532867001ab3c36fae23e"),
    ("vaxis-0.5.1-BWNV_LosCQAGmCCNOLljCIw6j6-yt53tji6n6rwJ2BhS", "https://deps.files.ghostty.org/vaxis-7dbb9fd3122e4ffad262dd7c151d80d863b68558.tar.gz", "2e72332bc89c5b541ec6e6bd48769e1f3fb757c4006f3d1af940b54f9b088ef6", "libvaxis-7dbb9fd3122e4ffad262dd7c151d80d863b68558"),
    ("z2d-0.10.0-j5P_Hu-6FgBsZNgwphIqh17jDnj8_yPtD8yzjO6PpHRQ", "https://deps.files.ghostty.org/z2d-0.10.0-j5P_Hu-6FgBsZNgwphIqh17jDnj8_yPtD8yzjO6PpHRQ.tar.gz", "69f21da2efd5ee0937fe55c4d09e48afc4fb2f91a01ef167c8c275ae046797f7", "z2d-0.10.0"),
    ("zf-0.10.3-OIRy8RuJAACKA3Lohoumrt85nRbHwbpMcUaLES8vxDnh", "https://deps.files.ghostty.org/zf-3c52637b7e937c5ae61fd679717da3e276765b23.tar.gz", "3b015d928af04e9e26272bc15eb4dbb4d9a9d469eb6d290a0ddae673b77c4568", "zf-3c52637b7e937c5ae61fd679717da3e276765b23"),
    ("N-V-__8AAIC5lwAVPJJzxnCAahSvZTIlG-HhtOvnM1uh-66x", "https://deps.files.ghostty.org/JetBrainsMono-2.304.tar.gz", "c57a691e8b82ad098b5963f3959032e4038f391087af7715885ba59046105cc4", ""),
    ("N-V-__8AAMVLTABmYkLqhZPLXnMl-KyN38R8UVYqGrxqO26s", "https://deps.files.ghostty.org/NerdFontsSymbolsOnly-3.4.0.tar.gz", "1164d1b956d4bde248d7b2f0998c43cc94f5202431a1564a793895b1e73b0d04", ""),
    ("N-V-__8AAAYpBACKY0n8sQbPfzY47xFRRtjXiF766UVF5ZyD", "https://deps.files.ghostty.org/ghostty-themes-release-20260629-161812-8c97c3c.tgz", "aae3023ec6d521e2eacc8576a248d10d94cac40e9876451262ec660477f7c4c8", ""),
    ("N-V-__8AANT61wB--nJ95Gj_ctmzAtcjloZ__hRqNw5lC1Kr", "https://deps.files.ghostty.org/DearBindings_v0.17_ImGui_v1.92.5-docking.tar.gz", "8bfec500e00926f679853ee23d67cc392d3c3181733ca4704738651d3f70baa3", ""),
    ("N-V-__8AAEbOfQBnvcFcCX2W5z7tDaN8vaNZGamEQtNOe0UI", "https://github.com/ocornut/imgui/archive/refs/tags/v1.92.5-docking.tar.gz", "c816c20e8c75f3e15ae867350e79925502d1a6a85938bb1a73b8927e5f31f9cb", "imgui-1.92.5-docking"),
    ("N-V-__8AABzkUgISeKGgXAzgtutgJsZc0-kkeqBBscJgMkvy", "https://deps.files.ghostty.org/glslang-12201278a1a05c0ce0b6eb6026c65cd3e9247aa041b1c260324bf29cee559dd23ba1.tar.gz", "14a2edbb509cb3e51a9a53e3f5e435dbf5971604b4b833e63e6076e8c0a997b5", "glslang-14.2.0"),
    ("N-V-__8AANb6pwD7O1WG6L5nvD_rNMvnSc9Cpg1ijSlTYywv", "https://deps.files.ghostty.org/spirv_cross-1220fb3b5586e8be67bc3feb34cbe749cf42a60d628d2953632c2f8141302748c8da.tar.gz", "b52b6fcfc45e7fa69b1f06a1362c155473444e2cc09995556b156c53ba6657e3", "SPIRV-Cross-476f384eb7d9e48613c45179e502a15ab95b6b49"),
    ("N-V-__8AAAzZywE3s51XfsLbP9eyEw57ae9swYB9aGB6fCMs", "https://deps.files.ghostty.org/wuffs-122037b39d577ec2db3fd7b2130e7b69ef6cc1807d68607a7c232c958315d381b5cd.tar.gz", "9e4cd20abe96e6c4c6ede9c3057108860126e7be2e2c3e35515476c250be1c13", "wuffs-0.4.0-alpha.9"),
    ("N-V-__8AADYiAAB_80AWnH1AxXC0tql9thT-R-DYO1gBqTLc", "https://deps.files.ghostty.org/pixels-12207ff340169c7d40c570b4b6a97db614fe47e0d83b5801a932dcd44917424c8806.tar.gz", "55e83b16d091082502bf149bf457f31f42092c5982650e3ffbae7b48871bf11a", "pixels-d843c2714d32e15b48b8d7eeb480295af537f877"),
    ("N-V-__8AAGmZhABbsPJLfbqrh6JTHsXhY6qCaLAQyx25e0XE", "https://deps.files.ghostty.org/highway-66486a10623fa0d72fe91260f96c892e41aceb06.tar.gz", "87d4f8893ef4e08f224973608ffebf94268a81380ba79c12e8841968c80aa212", "highway-66486a10623fa0d72fe91260f96c892e41aceb06"),
    ("zigimg-0.1.0-8_eo2vHnEwCIVW34Q14Ec-xUlzIoVg86-7FU2ypPtxms", "https://github.com/ivanstepanovftw/zigimg/archive/d7b7ab0ba0899643831ef042bd73289510b39906.tar.gz", "2c1ed76ba2b35514544b0c27c9633ecba7c31be9080e37e7a010c93b5a1bc553", "zigimg-d7b7ab0ba0899643831ef042bd73289510b39906"),
    ("uucode-0.1.0-ZZjBPj96QADXyt5sqwBJUnhaDYs_qBeeKijZvlRa0eqM", "https://github.com/jacobsandlund/uucode/archive/5f05f8f83a75caea201f12cc8ea32a2d82ea9732.tar.gz", "40b90ae087e26546a57961c40ae0cae1926d94140502bafd0f551db9de66e62a", "uucode-5f05f8f83a75caea201f12cc8ea32a2d82ea9732"),
]

def _ghostty_zig_system_repo_impl(ctx):
    for pkg_hash, url, sha256, strip_prefix in _ZIG_DEPS:
        ctx.download_and_extract(
            url = url,
            output = "sys/" + pkg_hash,
            sha256 = sha256,
            stripPrefix = strip_prefix,
        )
    # Remove any upstream BUILD/BUILD.bazel files (e.g. in highway) so glob(["sys/**"])
    # captures the entire directory tree as a single Bazel package.
    ctx.execute(["find", "sys", "(", "-name", "BUILD", "-o", "-name", "BUILD.bazel", ")", "-delete"])
    ctx.file("sys/.marker", "")
    ctx.file(
        "BUILD.bazel",
        """package(default_visibility = ["//visibility:public"])
filegroup(
    name = "srcs",
    srcs = glob(["sys/**"]),
)
""",
    )

ghostty_zig_system_repo = repository_rule(
    implementation = _ghostty_zig_system_repo_impl,
)
