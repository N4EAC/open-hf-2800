"""Build Linux x86_64 and ARM64 release artifacts (.tar.gz, .deb, optional .AppImage) for open-hf-2800."""

from __future__ import annotations

import argparse
import hashlib
import json
import os
from pathlib import Path
import platform
import re
import shutil
import signal
import stat
import subprocess
import sys
import tarfile
import tempfile
import time

REPO_ROOT = Path(__file__).resolve().parents[2]
LINUX_DIR = Path(__file__).resolve().parent
WIN_PACKAGING_DIR = REPO_ROOT / "packaging" / "windows"
if str(WIN_PACKAGING_DIR) not in sys.path:
    sys.path.insert(0, str(WIN_PACKAGING_DIR))

from stage_licenses import stage_rust_licenses  # noqa: E402


def normalize_linux_arch(raw: str = "") -> tuple[str, str]:
    """Return `(artifact_arch, deb_arch)` e.g. `('x86_64', 'amd64')` or `('arm64', 'arm64')`."""
    tok = (raw or platform.machine()).strip().lower()
    if tok in {"x86_64", "amd64"}:
        return "x86_64", "amd64"
    if tok in {"aarch64", "arm64"}:
        return "arm64", "arm64"
    raise ValueError(f"Unsupported Linux architecture: {tok!r}")


def deb_version(version: str) -> str:
    """Convert SemVer `0.5.0-beta.1` to Debian `0.5.0~beta.1` so pre-releases sort below `0.5.0`.

    Every further hyphen becomes `~` as well: a `preview-0.5.0-beta.1-2` build maps to
    `0.5.0~beta.1~2`, which sorts *below* the real `0.5.0~beta.1` (a leftover hyphen would be read
    as Debian revision `2` and sort above it, so apt would never upgrade a tester to the release).
    """
    clean = version.strip().lstrip("vV")
    if "-" in clean:
        base, pre = clean.split("-", 1)
        pre = re.sub(r"[^0-9A-Za-z.+~]", "~", pre)
        return f"{base}~{pre}"
    return clean


def appimage_filename(version: str, artifact_arch: str) -> str:
    """Return the catalog-compliant AppImage filename (no redundant 'linux', GUI-cased name)."""
    clean = version.strip().lstrip("vV")
    return f"Open-HF-2800-{clean}-{artifact_arch}.AppImage"


# Non-system X11/keyboard libraries dlopen()'d at runtime by ohf-gui (winit / xkbcommon-dl).
# Core system / GPU / audio / libc libraries (libc, libGL, libEGL, libvulkan, libX11, libxcb,
# libasound, libudev, libfontconfig) are intentionally excluded per the AppImage excludelist.
APPIMAGE_REQUIRED_DLOPEN_LIBS: tuple[tuple[str, str | None], ...] = (
    ("libxkbcommon.so.0", "libxkbcommon.so"),
    ("libxkbcommon-x11.so.0", "libxkbcommon-x11.so"),
    ("libxcb-xkb.so.1", None),
)
APPIMAGE_OPTIONAL_DLOPEN_LIBS: tuple[tuple[str, str | None], ...] = (
    ("libXcursor.so.1", "libXcursor.so"),
    ("libXi.so.6", "libXi.so"),
    ("libXrender.so.1", None),
    ("libXfixes.so.3", None),
    ("libXext.so.6", None),
    ("libX11-xcb.so.1", "libX11-xcb.so"),
    ("libXrandr.so.2", None),
)


def _ldconfig_library_map(artifact_arch: str) -> dict[str, Path]:
    """Return `{soname: path}` from `ldconfig -p` filtered to `artifact_arch`."""
    ldconfig = shutil.which("ldconfig") or ("/sbin/ldconfig" if Path("/sbin/ldconfig").is_file() else None)
    if not ldconfig:
        return {}
    arch_tag = "x86-64" if artifact_arch == "x86_64" else "AArch64"
    res = subprocess.run([ldconfig, "-p"], capture_output=True, text=True, check=False)
    if res.returncode != 0:
        return {}
    found: dict[str, Path] = {}
    for line in res.stdout.splitlines():
        if "=>" not in line or arch_tag not in line:
            continue
        left, right = line.split("=>", 1)
        soname = left.strip().split(" ", 1)[0]
        target = Path(right.strip())
        if soname and soname not in found and target.is_file():
            found[soname] = target
    return found


def _default_lib_dirs(artifact_arch: str) -> list[Path]:
    if artifact_arch == "x86_64":
        return [
            Path("/usr/lib/x86_64-linux-gnu"),
            Path("/lib/x86_64-linux-gnu"),
            Path("/usr/lib64"),
            Path("/usr/lib"),
        ]
    return [
        Path("/usr/lib/aarch64-linux-gnu"),
        Path("/lib/aarch64-linux-gnu"),
        Path("/usr/lib"),
    ]


def bundle_appimage_runtime_libs(
    appdir: Path,
    artifact_arch: str,
    lib_search_dirs: list[Path] | None = None,
) -> list[str]:
    """Bundle non-system dlopen() runtime shared libraries into `AppDir/usr/lib`."""
    usr_lib = appdir / "usr" / "lib"
    usr_lib.mkdir(parents=True, exist_ok=True)

    ld_map = {} if lib_search_dirs is not None else _ldconfig_library_map(artifact_arch)
    search_dirs = lib_search_dirs if lib_search_dirs is not None else _default_lib_dirs(artifact_arch)

    def locate(soname: str) -> Path | None:
        if soname in ld_map and ld_map[soname].is_file():
            return ld_map[soname]
        for d in search_dirs:
            cand = d / soname
            if cand.is_file():
                return cand
        return None

    bundled: list[str] = []
    missing_required: list[str] = []
    for required, entries in ((True, APPIMAGE_REQUIRED_DLOPEN_LIBS), (False, APPIMAGE_OPTIONAL_DLOPEN_LIBS)):
        for soname, alias in entries:
            src = locate(soname)
            if src is None:
                if required:
                    missing_required.append(soname)
                continue
            dst = usr_lib / soname
            shutil.copy2(src.resolve(), dst)
            os.chmod(dst, 0o644)
            bundled.append(soname)
            if alias and alias != soname:
                link_path = usr_lib / alias
                if link_path.exists() or link_path.is_symlink():
                    link_path.unlink()
                link_path.symlink_to(soname)
    if missing_required:
        raise FileNotFoundError(
            "Required AppImage runtime libraries not found on build host: "
            + ", ".join(missing_required)
        )
    return bundled


def read_workspace_version() -> str:
    text = (REPO_ROOT / "native" / "Cargo.toml").read_text(encoding="utf-8")
    m = re.search(r'(?m)^version\s*=\s*"([^"]+)"', text)
    if not m:
        raise RuntimeError("Could not parse workspace version from native/Cargo.toml")
    return m.group(1)


def sha256_file(path: Path) -> str:
    h = hashlib.sha256()
    with path.open("rb") as f:
        for chunk in iter(lambda: f.read(1024 * 1024), b""):
            h.update(chunk)
    return h.hexdigest()


def run(cmd: list[str], cwd: Path | None = None, env: dict[str, str] | None = None) -> None:
    print(f"+ {' '.join(cmd)}", flush=True)
    subprocess.run(cmd, cwd=cwd, env=env, check=True)


def build_native_binaries() -> tuple[Path, Path, Path]:
    run(
        ["cargo", "build", "--locked", "--release", "-p", "ohf-gui", "-p", "ohf-tui", "-p", "ohf-modemd"],
        cwd=REPO_ROOT / "native",
    )
    rel = REPO_ROOT / "native" / "target" / "release"
    gui = rel / "ohf-gui"
    tui = rel / "ohf-tui"
    daemon = rel / "ohf-modemd"
    if not gui.is_file():
        raise FileNotFoundError(gui)
    if not tui.is_file():
        raise FileNotFoundError(tui)
    if not daemon.is_file():
        raise FileNotFoundError(daemon)
    return gui, tui, daemon


def stage_tarball_tree(
    stage_dir: Path,
    gui_bin: Path,
    daemon_bin: Path,
    version: str,
    include_rust_licenses: bool = True,
    tui_bin: Path | None = None,
) -> None:
    if stage_dir.exists():
        shutil.rmtree(stage_dir)
    stage_dir.mkdir(parents=True, exist_ok=True)
    shutil.copy2(gui_bin, stage_dir / "ohf-gui")
    shutil.copy2(daemon_bin, stage_dir / "ohf-modemd")
    os.chmod(stage_dir / "ohf-gui", 0o755)
    os.chmod(stage_dir / "ohf-modemd", 0o755)
    if tui_bin is not None:
        shutil.copy2(tui_bin, stage_dir / "ohf-tui")
        os.chmod(stage_dir / "ohf-tui", 0o755)

    shutil.copy2(REPO_ROOT / "LICENSE", stage_dir / "LICENSE")
    shutil.copy2(REPO_ROOT / "README.md", stage_dir / "README.md")
    (stage_dir / "BUILD-VERSION.txt").write_text(version + "\n", encoding="utf-8")

    desktop_dir = stage_dir / "share" / "applications"
    icon_dir = stage_dir / "share" / "icons" / "hicolor" / "256x256" / "apps"
    systemd_dir = stage_dir / "systemd"
    desktop_dir.mkdir(parents=True, exist_ok=True)
    icon_dir.mkdir(parents=True, exist_ok=True)
    systemd_dir.mkdir(parents=True, exist_ok=True)

    shutil.copy2(LINUX_DIR / "open-hf-2800.desktop", desktop_dir / "open-hf-2800.desktop")
    shutil.copy2(
        REPO_ROOT / "native" / "crates" / "ohf-gui" / "assets" / "open-hf-2800-256.png",
        icon_dir / "open-hf-2800.png",
    )
    shutil.copy2(LINUX_DIR / "ohf-modemd.service", systemd_dir / "ohf-modemd.service")
    shutil.copy2(LINUX_DIR / "modemd.env.example", systemd_dir / "modemd.env.example")

    if include_rust_licenses:
        stage_rust_licenses(stage_dir / "licenses")


def create_tar_gz(stage_dir: Path, folder_name: str, out_tar: Path) -> None:
    out_tar.parent.mkdir(parents=True, exist_ok=True)
    if out_tar.exists():
        out_tar.unlink()
    with tarfile.open(out_tar, "w:gz", compresslevel=9) as tf:
        for path in sorted(stage_dir.rglob("*")):
            arcname = f"{folder_name}/{path.relative_to(stage_dir).as_posix()}"
            tf.add(path, arcname=arcname, recursive=False)


# The service is never enabled or started on install (the operator must set CALLSIGN and audio
# devices first). Upgrades reload systemd and restart the service only if it was already running.
DEB_MAINTAINER_SCRIPTS = {
    "postinst": """#!/bin/sh
set -e
if [ "$1" = "configure" ] && [ -d /run/systemd/system ]; then
    systemctl daemon-reload >/dev/null 2>&1 || true
    if [ -n "$2" ]; then
        systemctl try-restart ohf-modemd.service >/dev/null 2>&1 || true
    fi
fi
exit 0
""",
    "prerm": """#!/bin/sh
set -e
if [ "$1" = "remove" ] && [ -d /run/systemd/system ]; then
    systemctl stop ohf-modemd.service >/dev/null 2>&1 || true
fi
exit 0
""",
    "postrm": """#!/bin/sh
set -e
if [ "$1" = "purge" ]; then
    rm -f /etc/systemd/system/multi-user.target.wants/ohf-modemd.service
fi
if [ "$1" = "remove" ] || [ "$1" = "purge" ]; then
    if [ -d /run/systemd/system ]; then
        systemctl daemon-reload >/dev/null 2>&1 || true
    fi
fi
exit 0
""",
}


def build_deb_package(
    stage_dir: Path,
    work_dir: Path,
    version: str,
    deb_arch: str,
    out_deb: Path,
) -> Path:
    pkg_root = work_dir / f"deb-root-{deb_arch}"
    if pkg_root.exists():
        shutil.rmtree(pkg_root)

    usr_bin = pkg_root / "usr" / "bin"
    usr_apps = pkg_root / "usr" / "share" / "applications"
    usr_icons = pkg_root / "usr" / "share" / "icons" / "hicolor" / "256x256" / "apps"
    usr_meta = pkg_root / "usr" / "share" / "metainfo"
    usr_doc = pkg_root / "usr" / "share" / "doc" / "open-hf-2800"
    usr_share_app = pkg_root / "usr" / "share" / "open-hf-2800"
    # /usr/lib (not /lib): merged-/usr Debian (trixie+) and Ubuntu expect packaged units there.
    systemd_unit = pkg_root / "usr" / "lib" / "systemd" / "system"
    etc_dir = pkg_root / "etc" / "open-hf-2800"
    debian_dir = pkg_root / "DEBIAN"

    for d in (usr_bin, usr_apps, usr_icons, usr_meta, usr_doc, usr_share_app, systemd_unit, etc_dir, debian_dir):
        d.mkdir(parents=True, exist_ok=True)

    shutil.copy2(stage_dir / "ohf-gui", usr_bin / "ohf-gui")
    shutil.copy2(stage_dir / "ohf-tui", usr_bin / "ohf-tui")
    shutil.copy2(stage_dir / "ohf-modemd", usr_bin / "ohf-modemd")
    os.chmod(usr_bin / "ohf-gui", 0o755)
    os.chmod(usr_bin / "ohf-tui", 0o755)
    os.chmod(usr_bin / "ohf-modemd", 0o755)

    shutil.copy2(LINUX_DIR / "open-hf-2800.desktop", usr_apps / "open-hf-2800.desktop")
    shutil.copy2(LINUX_DIR / "open-hf-2800.appdata.xml", usr_meta / "open-hf-2800.appdata.xml")
    shutil.copy2(
        REPO_ROOT / "native" / "crates" / "ohf-gui" / "assets" / "open-hf-2800-256.png",
        usr_icons / "open-hf-2800.png",
    )
    shutil.copy2(LINUX_DIR / "ohf-modemd.service", systemd_unit / "ohf-modemd.service")
    shutil.copy2(LINUX_DIR / "modemd.env.example", etc_dir / "modemd.env")
    shutil.copy2(REPO_ROOT / "LICENSE", usr_doc / "copyright")
    # ohf-modemd reads <exe dir>/../share/open-hf-2800/BUILD-VERSION.txt for its startup log.
    shutil.copy2(stage_dir / "BUILD-VERSION.txt", usr_share_app / "BUILD-VERSION.txt")
    if (stage_dir / "licenses").is_dir():
        shutil.copytree(stage_dir / "licenses", usr_doc / "licenses", dirs_exist_ok=True)

    installed_kb = sum(p.stat().st_size for p in pkg_root.rglob("*") if p.is_file()) // 1024
    control = "\n".join(
        [
            "Package: open-hf-2800",
            f"Version: {deb_version(version)}",
            "Section: hamradio",
            "Priority: optional",
            f"Architecture: {deb_arch}",
            f"Installed-Size: {installed_kb}",
            "Maintainer: Jason Milldrum <milldrum@gmail.com>",
            "Homepage: https://github.com/NT7S/open-hf-2800",
            "Depends: libc6, libasound2t64 | libasound2, libudev1, libxkbcommon0, libxkbcommon-x11-0, libfontconfig1, libgl1, libegl1",
            "Recommends: libhamlib-utils",
            "Description: Open-source 2.8 kHz high-throughput HF digital modem",
            " Native Rust Layer 1/Layer 2 UW-SC-FDE + APSK + QC-LDPC + IR-HARQ HF data",
            " modem daemon (ohf-modemd), desktop GUI (ohf-gui), and terminal UI (ohf-tui)",
            " with live waterfall, Winlink/Pat VARA-compatible TNC bridge, KISS-over-TCP,",
            " and FCC Part 97 compliance controls.",
            "",
        ]
    )
    (debian_dir / "control").write_text(control, encoding="utf-8")
    (debian_dir / "conffiles").write_text("/etc/open-hf-2800/modemd.env\n", encoding="utf-8")
    for name, body in DEB_MAINTAINER_SCRIPTS.items():
        script = debian_dir / name
        script.write_text(body, encoding="utf-8")
        os.chmod(script, 0o755)

    out_deb.parent.mkdir(parents=True, exist_ok=True)
    run(["dpkg-deb", "--root-owner-group", "--build", str(pkg_root), str(out_deb)])
    return out_deb


def build_appimage(
    stage_dir: Path,
    work_dir: Path,
    artifact_arch: str,
    out_appimage: Path,
    lib_search_dirs: list[Path] | None = None,
) -> Path:
    tool = shutil.which("appimagetool") or shutil.which("appimagetool-x86_64.AppImage")
    if not tool:
        raise FileNotFoundError("appimagetool not found on PATH")

    appdir = work_dir / f"open-hf-2800-{artifact_arch}.AppDir"
    if appdir.exists():
        shutil.rmtree(appdir)
    usr_bin = appdir / "usr" / "bin"
    usr_meta = appdir / "usr" / "share" / "metainfo"
    usr_bin.mkdir(parents=True, exist_ok=True)
    usr_meta.mkdir(parents=True, exist_ok=True)

    shutil.copy2(stage_dir / "ohf-gui", usr_bin / "ohf-gui")
    shutil.copy2(stage_dir / "ohf-tui", usr_bin / "ohf-tui")
    shutil.copy2(stage_dir / "ohf-modemd", usr_bin / "ohf-modemd")
    shutil.copy2(stage_dir / "BUILD-VERSION.txt", usr_bin / "BUILD-VERSION.txt")
    shutil.copy2(stage_dir / "LICENSE", appdir / "LICENSE")
    if (stage_dir / "licenses").is_dir():
        shutil.copytree(stage_dir / "licenses", appdir / "usr" / "share" / "licenses", dirs_exist_ok=True)

    shutil.copy2(LINUX_DIR / "open-hf-2800.desktop", appdir / "open-hf-2800.desktop")
    shutil.copy2(LINUX_DIR / "open-hf-2800.appdata.xml", usr_meta / "open-hf-2800.appdata.xml")
    shutil.copy2(
        REPO_ROOT / "native" / "crates" / "ohf-gui" / "assets" / "open-hf-2800-256.png",
        appdir / "open-hf-2800.png",
    )

    bundled_libs = bundle_appimage_runtime_libs(appdir, artifact_arch, lib_search_dirs=lib_search_dirs)
    print(f"Bundled {len(bundled_libs)} AppImage runtime libraries: {', '.join(bundled_libs)}", flush=True)

    apprun = appdir / "AppRun"
    apprun.write_text(
        "#!/bin/sh\n"
        'HERE="$(dirname "$(readlink -f "$0")")"\n'
        'export PATH="$HERE/usr/bin:$PATH"\n'
        'export LD_LIBRARY_PATH="$HERE/usr/lib${LD_LIBRARY_PATH:+:$LD_LIBRARY_PATH}"\n'
        'if [ "${1:-}" = "--tui" ]; then\n'
        '  shift\n'
        '  exec "$HERE/usr/bin/ohf-tui" "$@"\n'
        'fi\n'
        'exec "$HERE/usr/bin/ohf-gui" "$@"\n',
        encoding="utf-8",
    )
    os.chmod(apprun, 0o755)
    os.chmod(usr_bin / "ohf-gui", 0o755)
    os.chmod(usr_bin / "ohf-tui", 0o755)
    os.chmod(usr_bin / "ohf-modemd", 0o755)

    env = os.environ.copy()
    env["ARCH"] = "x86_64" if artifact_arch == "x86_64" else "aarch64"
    env.setdefault("APPIMAGE_EXTRACT_AND_RUN", "1")
    out_appimage.parent.mkdir(parents=True, exist_ok=True)
    run([tool, str(appdir), str(out_appimage)], env=env)
    os.chmod(out_appimage, stat.S_IRWXU | stat.S_IRGRP | stat.S_IXGRP | stat.S_IROTH | stat.S_IXOTH)
    return out_appimage


def smoke_test_bundle(bundle_dir: Path) -> None:
    daemon = bundle_dir / "ohf-modemd"
    tui = bundle_dir / "ohf-tui"
    if not daemon.is_file():
        raise FileNotFoundError(daemon)
    if not (bundle_dir / "ohf-gui").is_file():
        raise FileNotFoundError(bundle_dir / "ohf-gui")
    if not tui.is_file():
        raise FileNotFoundError(tui)

    print("=== ohf-tui --help ===", flush=True)
    tui_help = subprocess.run([str(tui), "--help"], capture_output=True, text=True, check=True)
    if "--local" not in tui_help.stdout or "--host" not in tui_help.stdout:
        raise RuntimeError("ohf-tui --help missing --local / --host")

    print("=== ohf-modemd --help ===", flush=True)
    help_res = subprocess.run([str(daemon), "--help"], capture_output=True, text=True, check=True)
    if "--list-audio" not in help_res.stdout:
        raise RuntimeError("ohf-modemd --help missing --list-audio")

    for flag in ("--list-serial-json", "--list-audio-json"):
        print(f"=== ohf-modemd {flag} ===", flush=True)
        res = subprocess.run([str(daemon), flag], capture_output=True, text=True, check=True)
        parsed = json.loads(res.stdout)
        for key in ("inputs", "outputs", "ports"):
            if key not in parsed or not isinstance(parsed[key], list):
                raise RuntimeError(f"Unexpected {flag} schema: {parsed}")

    print("=== ohf-modemd --supervised + SIGTERM clean shutdown ===", flush=True)
    proc = subprocess.Popen(
        [
            str(daemon),
            "--supervised",
            "--callsign",
            "N0CALL",
            "--backend",
            "udp",
            "--api-port",
            "0",
            "--telemetry-port",
            "0",
            "--tnc-ctrl-port",
            "0",
            "--rx-dir",
            "",
        ],
        cwd=bundle_dir,
        stdin=subprocess.PIPE,
        stdout=subprocess.PIPE,
        stderr=subprocess.STDOUT,
        text=True,
    )
    assert proc.stdout is not None
    ready = None
    deadline = time.monotonic() + 20.0
    while time.monotonic() < deadline:
        line = proc.stdout.readline()
        if not line:
            break
        if line.startswith("OHF_READY "):
            ready = json.loads(line.split(" ", 1)[1])
            break
    proc.send_signal(signal.SIGTERM)
    rc = proc.wait(timeout=15)
    if not ready or ready.get("api_port", 0) <= 0:
        raise RuntimeError(f"ohf-modemd did not emit valid OHF_READY: {ready}")
    if rc != 0:
        raise RuntimeError(f"ohf-modemd did not exit cleanly on SIGTERM: rc={rc}")
    print(f"Linux bundle smoke test passed: {ready}", flush=True)


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description="Build Linux release packages for open-hf-2800")
    parser.add_argument("--version", default="", help="Release version string (default: native/Cargo.toml)")
    parser.add_argument("--arch", default="", help="Target arch: x86_64 or arm64 (default: host arch)")
    parser.add_argument("--out-dir", default="dist/linux", help="Output directory")
    parser.add_argument("--skip-build", action="store_true", help="Reuse already-built native/target/release binaries")
    parser.add_argument("--deb", action="store_true", help="Build .deb package via dpkg-deb")
    parser.add_argument("--appimage", action="store_true", help="Build .AppImage via appimagetool")
    parser.add_argument("--smoke-test", action="store_true", help="Extract and smoke-test the built tarball")
    args = parser.parse_args(argv)

    version = args.version.strip().lstrip("vV") or read_workspace_version()
    artifact_arch, deb_arch = normalize_linux_arch(args.arch)

    out_root = (REPO_ROOT / args.out_dir).resolve()
    work_dir = out_root / "work"
    stage_dir = out_root / f"stage-{artifact_arch}"
    release_dir = out_root / "release"
    release_dir.mkdir(parents=True, exist_ok=True)

    if args.skip_build:
        rel = REPO_ROOT / "native" / "target" / "release"
        gui_bin, tui_bin, daemon_bin = rel / "ohf-gui", rel / "ohf-tui", rel / "ohf-modemd"
    else:
        gui_bin, tui_bin, daemon_bin = build_native_binaries()

    stage_tarball_tree(stage_dir, gui_bin, daemon_bin, version, tui_bin=tui_bin)

    stem = f"open-hf-2800-{version}-linux-{artifact_arch}"
    tar_path = release_dir / f"{stem}.tar.gz"
    create_tar_gz(stage_dir, stem, tar_path)
    artifacts = [tar_path]

    if args.deb:
        deb_path = release_dir / f"{stem}.deb"
        build_deb_package(stage_dir, work_dir, version, deb_arch, deb_path)
        artifacts.append(deb_path)

    if args.appimage:
        appimage_path = release_dir / appimage_filename(version, artifact_arch)
        build_appimage(stage_dir, work_dir, artifact_arch, appimage_path)
        artifacts.append(appimage_path)

    checksums = release_dir / f"SHA256SUMS-linux-{artifact_arch}.txt"
    lines = [f"{sha256_file(p)}  {p.name}" for p in artifacts]
    checksums.write_text("\n".join(lines) + "\n", encoding="utf-8")

    if args.smoke_test:
        with tempfile.TemporaryDirectory(prefix="ohf-linux-smoke-") as tmp:
            with tarfile.open(tar_path, "r:gz") as tf:
                tf.extractall(tmp)
            smoke_test_bundle(Path(tmp) / stem)

    print(f"\nBuilt Linux ({artifact_arch}) release artifacts:", flush=True)
    for line in lines:
        print(f"  {line}", flush=True)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
