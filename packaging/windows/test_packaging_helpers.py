"""Pure unit checks for Windows, Linux, and Arch packaging helpers. Safe to run on any OS."""

from __future__ import annotations

import hashlib
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tarfile
import tempfile
import unittest
import zipfile

PACKAGING_ROOT = Path(__file__).resolve().parents[1]
for sub in ("windows", "linux", "arch", "sdk"):
    p = str(PACKAGING_ROOT / sub)
    if p not in sys.path:
        sys.path.insert(0, p)

from build_arch import arch_pkgver, create_source_tarball, render_pkgbuild_for_local_tarball  # noqa: E402
from build_sdk import (  # noqa: E402
    archive_sdk,
    msvc_link_split,
    parse_native_static_libs,
    pc_libs_private,
    sdk_archive_stem,
)
import build_linux  # noqa: E402
from build_linux import (  # noqa: E402
    appimage_filename,
    bundle_appimage_runtime_libs,
    create_tar_gz,
    deb_version,
    normalize_linux_arch,
    stage_tarball_tree,
)
from build_windows import create_portable_zip, read_workspace_version, to_numeric_version  # noqa: E402
from smoke_test import LineReader, check_required_files  # noqa: E402
from stage_licenses import (  # noqa: E402
    VENDORED_DIR,
    VENDORED_SHA256,
    license_is_mpl_only,
    license_requires_copyleft,
    normalize_newlines,
    sha256_text_file,
)


class VersionTests(unittest.TestCase):
    def test_windows_numeric_version_mapping(self) -> None:
        self.assertEqual(to_numeric_version("0.5.0"), "0.5.0.0")
        self.assertEqual(to_numeric_version("0.5.0-beta"), "0.5.0.0")
        self.assertEqual(to_numeric_version("0.5.0-dev.abc1234"), "0.5.0.0")
        self.assertEqual(to_numeric_version("0.5.0-beta.1"), "0.5.0.1")
        self.assertEqual(to_numeric_version("0.5.0b1"), "0.5.0.1")
        self.assertEqual(to_numeric_version("0.5.0-rc.2"), "0.5.0.2")

    def test_workspace_version_is_readable(self) -> None:
        ver = read_workspace_version()
        self.assertRegex(ver, r"^\d+\.\d+\.\d+")

    def test_debian_and_arch_version_mapping(self) -> None:
        self.assertEqual(deb_version("0.5.0-beta.1"), "0.5.0~beta.1")
        self.assertEqual(deb_version("v0.5.0"), "0.5.0")
        self.assertEqual(arch_pkgver("0.5.0-beta.1"), "0.5.0beta1")
        self.assertEqual(arch_pkgver("0.5.0-rc.2"), "0.5.0rc2")
        self.assertEqual(arch_pkgver("0.5.0"), "0.5.0")
        self.assertNotIn("-", arch_pkgver("0.5.0-dev.abc1234"))

    def test_linux_arch_normalization(self) -> None:
        self.assertEqual(normalize_linux_arch("x86_64"), ("x86_64", "amd64"))
        self.assertEqual(normalize_linux_arch("amd64"), ("x86_64", "amd64"))
        self.assertEqual(normalize_linux_arch("aarch64"), ("arm64", "arm64"))
        self.assertEqual(normalize_linux_arch("arm64"), ("arm64", "arm64"))
        with self.assertRaises(ValueError):
            normalize_linux_arch("riscv64")


class PortableArchiveTests(unittest.TestCase):
    def test_pre_1980_crate_timestamp_is_clamped(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            stage = Path(tmp) / "stage" / "licenses"
            stage.mkdir(parents=True)
            src = stage / "LICENSE"
            src.write_bytes(b"mit\n")
            os.utime(src, (1, 1))
            out = Path(tmp) / "out.zip"
            create_portable_zip(stage.parent, "bundle", out)
            with zipfile.ZipFile(out) as zf:
                self.assertEqual(zf.read("bundle/licenses/LICENSE"), b"mit\n")
                self.assertGreaterEqual(zf.getinfo("bundle/licenses/LICENSE").date_time[0], 1980)

    def test_linux_stage_and_tarball_contains_expected_layout(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            t = Path(tmp)
            fake_gui = t / "ohf-gui"
            fake_tui = t / "ohf-tui"
            fake_daemon = t / "ohf-modemd"
            fake_gui.write_bytes(b"ELF-gui")
            fake_tui.write_bytes(b"ELF-tui")
            fake_daemon.write_bytes(b"ELF-modemd")
            stage = t / "stage"
            stage_tarball_tree(
                stage,
                fake_gui,
                fake_daemon,
                "0.5.0-beta.1",
                include_rust_licenses=False,
                tui_bin=fake_tui,
            )
            out_tar = t / "bundle.tar.gz"
            create_tar_gz(stage, "open-hf-2800-0.5.0-beta.1-linux-x86_64", out_tar)
            with tarfile.open(out_tar, "r:gz") as tf:
                names = set(tf.getnames())
            stem = "open-hf-2800-0.5.0-beta.1-linux-x86_64"
            for rel in (
                f"{stem}/ohf-gui",
                f"{stem}/ohf-tui",
                f"{stem}/ohf-modemd",
                f"{stem}/BUILD-VERSION.txt",
                f"{stem}/LICENSE",
                f"{stem}/share/applications/open-hf-2800.desktop",
                f"{stem}/share/icons/hicolor/256x256/apps/open-hf-2800.png",
                f"{stem}/systemd/ohf-modemd.service",
                f"{stem}/systemd/modemd.env.example",
            ):
                self.assertIn(rel, names)


    def test_deb_tree_layout_and_maintainer_scripts(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            t = Path(tmp)
            (t / "ohf-gui").write_bytes(b"ELF-gui")
            (t / "ohf-tui").write_bytes(b"ELF-tui")
            (t / "ohf-modemd").write_bytes(b"ELF-modemd")
            stage = t / "stage"
            stage_tarball_tree(
                stage,
                t / "ohf-gui",
                t / "ohf-modemd",
                "0.5.0-beta.1",
                include_rust_licenses=False,
                tui_bin=t / "ohf-tui",
            )
            calls: list[list[str]] = []
            orig_run = build_linux.run
            build_linux.run = lambda cmd, cwd=None, env=None: calls.append(cmd)  # no dpkg-deb needed
            try:
                build_linux.build_deb_package(stage, t / "work", "0.5.0-beta.1", "amd64", t / "out.deb")
            finally:
                build_linux.run = orig_run
            root = t / "work" / "deb-root-amd64"
            self.assertEqual(calls[0][:3], ["dpkg-deb", "--root-owner-group", "--build"])
            self.assertTrue((root / "usr/bin/ohf-gui").is_file())
            self.assertTrue((root / "usr/bin/ohf-tui").is_file())
            self.assertTrue((root / "usr/bin/ohf-modemd").is_file())
            # Unit under /usr/lib (merged-/usr Debian); version label where ohf-modemd looks for it.
            self.assertTrue((root / "usr/lib/systemd/system/ohf-modemd.service").is_file())
            self.assertFalse((root / "lib").exists())
            self.assertEqual(
                (root / "usr/share/open-hf-2800/BUILD-VERSION.txt").read_text(encoding="utf-8").strip(),
                "0.5.0-beta.1",
            )
            env_text = (root / "etc/open-hf-2800/modemd.env").read_text(encoding="utf-8")
            self.assertIn("\nCALLSIGN=\n", env_text)  # unconfigured service must refuse to start
            control = (root / "DEBIAN/control").read_text(encoding="utf-8")
            self.assertIn("Version: 0.5.0~beta.1", control)
            self.assertIn("libegl1", control)
            self.assertIn("libxkbcommon-x11-0", control)
            self.assertTrue((root / "usr/share/metainfo/open-hf-2800.appdata.xml").is_file())
            for name in ("postinst", "prerm", "postrm"):
                script = root / "DEBIAN" / name
                self.assertTrue(script.read_text(encoding="utf-8").startswith("#!/bin/sh\n"))
                if os.name == "posix":
                    self.assertTrue(os.access(script, os.X_OK), name)
            postinst = (root / "DEBIAN/postinst").read_text(encoding="utf-8")
            self.assertIn("try-restart ohf-modemd.service", postinst)
            self.assertNotIn("enable", postinst)  # never enabled or started on a fresh install


    def test_deb_version_handles_preview_suffix(self) -> None:
        # A preview must sort *below* the release it previews (dpkg: `~` < end; vercmp: glued
        # `pre` segment < end), or package managers never upgrade testers to the real release.
        self.assertEqual(deb_version("0.5.0-beta.1-2"), "0.5.0~beta.1~2")
        self.assertEqual(deb_version("0.5.0-beta.1-rc1"), "0.5.0~beta.1~rc1")
        self.assertEqual(deb_version("0.5.0-2"), "0.5.0~2")
        self.assertNotIn("-", deb_version("0.5.0-beta.1-2"))  # no Debian revision
        self.assertEqual(arch_pkgver("0.5.0-beta.1-2"), "0.5.0beta1pre2")
        self.assertEqual(arch_pkgver("0.5.0-beta.1-rc.1"), "0.5.0beta1prerc1")
        self.assertEqual(arch_pkgver("0.5.0-2"), "0.5.0pre2")
        self.assertEqual(arch_pkgver("0.5.0-dev.abc1234"), "0.5.0.dev.abc1234")  # dev builds unchanged
        vercmp = shutil.which("vercmp")
        if vercmp:
            for pre, rel in (("0.5.0-beta.1-2", "0.5.0-beta.1"), ("0.5.0-2", "0.5.0")):
                out = subprocess.run([vercmp, arch_pkgver(pre), arch_pkgver(rel)], capture_output=True, text=True, check=True)
                self.assertEqual(out.stdout.strip(), "-1", f"{pre} must sort below {rel}")
        dpkg = shutil.which("dpkg")
        if dpkg:
            for pre, rel in (("0.5.0-beta.1-2", "0.5.0-beta.1"), ("0.5.0-2", "0.5.0")):
                rc = subprocess.run([dpkg, "--compare-versions", deb_version(pre), "lt", deb_version(rel)]).returncode
                self.assertEqual(rc, 0, f"{pre} must sort below {rel}")

    def test_release_workflow_supports_preview_tags(self) -> None:
        wf = (PACKAGING_ROOT.parent / ".github" / "workflows" / "release.yml").read_text(encoding="utf-8")
        self.assertIn('- "preview-*"', wf)
        self.assertIn("startsWith(github.ref, 'refs/tags/preview-')", wf)
        self.assertIn('VER="${TAG#preview-}"', wf)
        # Linux x86_64 release builds against Ubuntu 22.04 LTS (glibc 2.35) and catalog-named AppImage.
        self.assertIn("runs-on: ubuntu-22.04", wf)
        self.assertIn("dist/linux/release/Open-HF-2800-*-x86_64.AppImage", wf)
        self.assertIn("xvfb-run", wf)

    def test_appimage_filename_and_runtime_lib_bundling(self) -> None:
        name = appimage_filename("v0.5.0-beta.2", "x86_64")
        self.assertEqual(name, "Open-HF-2800-0.5.0-beta.2-x86_64.AppImage")
        self.assertNotIn("linux", name.lower())

        with tempfile.TemporaryDirectory() as tmp:
            t = Path(tmp)
            (t / "ohf-gui").write_bytes(b"ELF-gui")
            (t / "ohf-tui").write_bytes(b"ELF-tui")
            (t / "ohf-modemd").write_bytes(b"ELF-modemd")
            stage = t / "stage"
            stage_tarball_tree(
                stage,
                t / "ohf-gui",
                t / "ohf-modemd",
                "0.5.0-beta.2",
                include_rust_licenses=False,
                tui_bin=t / "ohf-tui",
            )

            # Missing required runtime libraries must fail loudly instead of shipping a broken AppImage.
            empty_libs = t / "empty_libs"
            empty_libs.mkdir()
            with self.assertRaises(FileNotFoundError):
                bundle_appimage_runtime_libs(t / "bad.AppDir", "x86_64", lib_search_dirs=[empty_libs])

            fake_libs = t / "libs"
            fake_libs.mkdir()
            for soname in (
                "libxkbcommon.so.0",
                "libxkbcommon-x11.so.0",
                "libxcb-xkb.so.1",
                "libXcursor.so.1",
                "libXi.so.6",
            ):
                (fake_libs / soname).write_bytes(b"ELF-so")

            calls: list[list[str]] = []
            orig_run = build_linux.run
            orig_which = build_linux.shutil.which
            out_appimage = t / name

            def fake_run(cmd: list[str], cwd=None, env=None) -> None:
                calls.append(cmd)
                out_appimage.write_bytes(b"FAKE-APPIMAGE")

            build_linux.run = fake_run
            build_linux.shutil.which = lambda exe: "/usr/local/bin/appimagetool" if "appimagetool" in exe else orig_which(exe)
            try:
                build_linux.build_appimage(stage, t / "work", "x86_64", out_appimage, lib_search_dirs=[fake_libs])
            finally:
                build_linux.run = orig_run
                build_linux.shutil.which = orig_which

            appdir = t / "work" / "open-hf-2800-x86_64.AppDir"
            self.assertTrue((appdir / "usr/lib/libxkbcommon-x11.so.0").is_file())
            self.assertTrue((appdir / "usr/lib/libxkbcommon-x11.so").is_symlink())
            self.assertEqual(os.readlink(appdir / "usr/lib/libxkbcommon-x11.so"), "libxkbcommon-x11.so.0")
            self.assertTrue((appdir / "usr/lib/libxkbcommon.so.0").is_file())
            self.assertTrue((appdir / "usr/lib/libxcb-xkb.so.1").is_file())
            self.assertTrue((appdir / "usr/share/metainfo/open-hf-2800.appdata.xml").is_file())
            apprun = (appdir / "AppRun").read_text(encoding="utf-8")
            self.assertIn('LD_LIBRARY_PATH="$HERE/usr/lib', apprun)
            self.assertEqual(calls[0][0], "/usr/local/bin/appimagetool")


class ArchPkgbuildTests(unittest.TestCase):
    def test_render_pkgbuild_updates_version_and_local_source(self) -> None:
        template = (PACKAGING_ROOT / "arch" / "PKGBUILD").read_text(encoding="utf-8")
        rendered = render_pkgbuild_for_local_tarball(
            template, "0.5.0-beta.2", "open-hf-2800-0.5.0-beta.2.tar.gz", "a" * 64
        )
        self.assertIn("_tagver=0.5.0-beta.2", rendered)
        self.assertIn("pkgver=0.5.0beta2", rendered)
        self.assertIn('source=("open-hf-2800-0.5.0-beta.2.tar.gz")', rendered)
        self.assertIn(f"sha256sums=('{'a' * 64}')", rendered)
        # The local tarball unpacks to open-hf-2800-<tagver>/, which every PKGBUILD step must cd into.
        self.assertIn("_srcdir=open-hf-2800-0.5.0-beta.2", rendered)
        self.assertNotIn("git+", rendered)
        self.assertIn('/usr/share/${pkgname}/BUILD-VERSION.txt', rendered)
        # Ensure Arch package uses uucp (not Debian's dialout) for serial ports
        self.assertIn("SupplementaryGroups=audio uucp", rendered)


    @unittest.skipUnless(shutil.which("git"), "git not on PATH")
    def test_source_tarball_contains_tracked_files_only(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            repo = Path(tmp) / "repo"
            (repo / "native").mkdir(parents=True)
            (repo / "native" / "Cargo.toml").write_text("[workspace]\n", encoding="utf-8")
            (repo / "LICENSE").write_text("MIT\n", encoding="utf-8")
            (repo / "gone.txt").write_text("x\n", encoding="utf-8")
            git = ["git", "-c", "user.name=t", "-c", "user.email=t@example.invalid"]
            subprocess.run(git + ["init", "-q"], cwd=repo, check=True)
            subprocess.run(git + ["add", "."], cwd=repo, check=True)
            subprocess.run(git + ["commit", "-q", "-m", "init"], cwd=repo, check=True)
            # Local operator data that must never be packed, plus an uncommitted edit and deletion.
            (repo / "ohf_qso_log.adi").write_text("private\n", encoding="utf-8")
            (repo / "inbox_7300").mkdir()
            (repo / "inbox_7300" / "msg.txt").write_text("private\n", encoding="utf-8")
            (repo / "LICENSE").write_bytes(b"MIT edited\n")  # bytes: no CRLF translation on Windows
            (repo / "gone.txt").unlink()

            out = Path(tmp) / "src.tar.gz"
            create_source_tarball(repo, "0.5.0-beta.2", out)
            with tarfile.open(out, "r:gz") as tf:
                names = sorted(tf.getnames())
                license_text = tf.extractfile("open-hf-2800-0.5.0-beta.2/LICENSE").read()
        self.assertEqual(
            names,
            ["open-hf-2800-0.5.0-beta.2/LICENSE", "open-hf-2800-0.5.0-beta.2/native/Cargo.toml"],
        )
        self.assertEqual(license_text, b"MIT edited\n")


class SmokeTestHelperTests(unittest.TestCase):
    def test_deadline_is_respected_when_child_writes_no_newline(self) -> None:
        import time

        r_fd, w_fd = os.pipe()
        reader_stream = os.fdopen(r_fd, "r")
        writer = os.fdopen(w_fd, "w")
        lr = LineReader(reader_stream)
        try:
            writer.write("first\npartial-without-newline")
            writer.flush()
            start = time.monotonic()
            got = list(lr.lines_until(start + 1.0))
            self.assertEqual(got, ["first\n"])
            self.assertLess(time.monotonic() - start, 3.0)
        finally:
            writer.close()
            lr._thread.join(timeout=2.0)
            reader_stream.close()

    def test_windows_bundle_rejects_legacy_pyinstaller_artifacts(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            app = Path(tmp)
            for rel in (
                "ohf-gui.exe",
                "ohf-tui.exe",
                "ohf-modemd.exe",
                "hamlib/rigctld.exe",
                "hamlib/rigctl.exe",
                "hamlib/libhamlib-4.dll",
                "LICENSE",
                "THIRD_PARTY_NOTICES.txt",
                "WINDOWS.md",
                "BUILD-VERSION.txt",
                "hamlib/start-rigctld-flex.bat",
                "licenses/hamlib/COPYING.txt",
                "licenses/hamlib/COPYING.LIB.txt",
                "licenses/hamlib/LICENSE.txt",
                "licenses/gcc-runtime/COPYING.RUNTIME",
                "licenses/winpthreads/COPYING",
                "licenses/libusb/COPYING",
                "licenses/rust/CRATES.txt",
            ):
                p = app / rel
                p.parent.mkdir(parents=True, exist_ok=True)
                p.write_bytes(b"ok")
            check_required_files(app)
            # Adding a legacy PyInstaller artifact must fail the check
            (app / "_internal").mkdir()
            with self.assertRaises(RuntimeError):
                check_required_files(app)


class LicenseExpressionTests(unittest.TestCase):
    def test_dual_mit_apache_is_accepted(self) -> None:
        self.assertFalse(license_requires_copyleft("MIT OR Apache-2.0"))
        self.assertFalse(license_requires_copyleft("Apache-2.0 OR MIT"))
        self.assertFalse(license_requires_copyleft("MIT/Apache-2.0"))

    def test_mit_or_gpl_is_accepted(self) -> None:
        self.assertFalse(license_requires_copyleft("MIT OR GPL-3.0-only"))

    def test_gpl_only_is_rejected(self) -> None:
        self.assertTrue(license_requires_copyleft("GPL-2.0-or-later"))
        self.assertTrue(license_requires_copyleft("LGPL-2.1-or-later"))
        self.assertTrue(license_requires_copyleft("MIT AND GPL-3.0-only"))
        self.assertTrue(license_requires_copyleft(""))

    def test_font_and_expression_is_accepted(self) -> None:
        spdx = "(MIT OR Apache-2.0) AND OFL-1.1 AND Ubuntu-font-1.0"
        self.assertFalse(license_requires_copyleft(spdx))

    def test_mpl_only(self) -> None:
        self.assertTrue(license_is_mpl_only("MPL-2.0"))
        self.assertFalse(license_is_mpl_only("MIT OR MPL-2.0"))
        self.assertFalse(license_requires_copyleft("MPL-2.0"))

    def test_crlf_checkout_matches_lf_license_hash(self) -> None:
        for rel, expected in VENDORED_SHA256.items():
            path = VENDORED_DIR / rel
            self.assertEqual(sha256_text_file(path), expected)
            crlf = path.read_bytes().replace(b"\n", b"\r\n")
            self.assertEqual(hashlib.sha256(normalize_newlines(crlf)).hexdigest(), expected)


class SdkHelperTests(unittest.TestCase):
    def test_parse_native_static_libs_strips_ansi_color_escapes(self) -> None:
        linux_out = (
            "\x1b[1m\x1b[32mnote\x1b[0m: link against the following native artifacts\n"
            "\x1b[1m\x1b[32mnote\x1b[0m\x1b[1m: native-static-libs: -lgcc_s -lutil -lrt -lpthread -lm -ldl -lc\x1b[0m\n"
        )
        self.assertEqual(
            parse_native_static_libs(linux_out),
            ["-lgcc_s", "-lutil", "-lrt", "-lpthread", "-lm", "-ldl", "-lc"],
        )

        macos_out = "\x1b[1mnote: native-static-libs: -framework CoreFoundation -lSystem -lc -lm\x1b[0m\n"
        macos_libs = parse_native_static_libs(macos_out)
        self.assertEqual(macos_libs, ["-framework", "CoreFoundation", "-lSystem", "-lc", "-lm"])
        self.assertEqual(pc_libs_private(macos_libs), "-framework CoreFoundation -lSystem -lc -lm")

        win_out = (
            "\x1b[1mnote: native-static-libs: kernel32.lib ntdll.lib userenv.lib ws2_32.lib "
            "dbghelp.lib synchronization.lib /defaultlib:libcmt\x1b[0m\n"
        )
        win_libs = parse_native_static_libs(win_out)
        self.assertEqual(
            win_libs,
            [
                "kernel32.lib",
                "ntdll.lib",
                "userenv.lib",
                "ws2_32.lib",
                "dbghelp.lib",
                "synchronization.lib",
                "/defaultlib:libcmt",
            ],
        )
        self.assertEqual(
            msvc_link_split(win_libs),
            (
                ["kernel32.lib", "ntdll.lib", "userenv.lib", "ws2_32.lib", "dbghelp.lib", "synchronization.lib"],
                ["/defaultlib:libcmt"],
            ),
        )
        self.assertEqual(
            pc_libs_private(win_libs),
            "-lkernel32 -lntdll -luserenv -lws2_32 -ldbghelp -lsynchronization",
        )

    def test_sdk_archive_names_never_match_runtime_asset_suffixes_issue_84(self) -> None:
        # Suffixes the in-app updater (ohf-app `ReleaseInfo::asset_for`) and simple station update
        # helpers use to pick the runtime package from a GitHub Release.
        runtime_suffixes = [
            "-linux-x86_64.tar.gz",
            "-linux-arm64.tar.gz",
            "-macos-arm64.tar.gz",
            "-macos-x86_64.tar.gz",
            "-linux-x86_64.deb",
            "-linux-arm64.deb",
            "-windows-x64-setup.exe",
            "-windows-x64-portable.zip",
            "-windows-x64.zip",
        ]
        for version in ("0.5.4", "0.5.4-beta.2"):
            for target in ("linux-x86_64", "linux-arm64", "macos-arm64", "windows-x64"):
                ext = ".zip" if target.startswith("windows") else ".tar.gz"
                stem = sdk_archive_stem(version, target)
                name = f"{stem}{ext}"
                with self.subTest(name=name):
                    self.assertEqual(stem, f"open-hf-2800-{version}-{target}-sdk")
                    self.assertTrue(name.endswith(f"-sdk{ext}"), name)
                    for suffix in runtime_suffixes:
                        self.assertFalse(name.lower().endswith(suffix), f"{name} matches {suffix}")
                    # The runtime archive for the same target must still be told apart.
                    self.assertFalse(name.endswith(f"-{target}{ext}"), name)

    def test_archive_sdk_zip_handles_pre_1980_crate_timestamps(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            stage = root / "stage"
            lic = stage / "licenses" / "rust" / "LICENSE-MIT"
            lic.parent.mkdir(parents=True)
            lic.write_text("MIT\n", encoding="utf-8")
            # crates.io epoch-era timestamp (1973-11-29)
            os.utime(lic, (123456789, 123456789))
            out_dir = root / "out"
            zpath = archive_sdk(stage, out_dir, "open-hf-2800-0.5.4-windows-x64-sdk", is_zip=True)
            with zipfile.ZipFile(zpath, "r") as zf:
                names = zf.namelist()
            self.assertEqual(names, ["open-hf-2800-0.5.4-windows-x64-sdk/licenses/rust/LICENSE-MIT"])


if __name__ == "__main__":
    unittest.main()
