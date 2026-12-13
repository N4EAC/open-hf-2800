"""Build macOS ARM64 .app bundle, .dmg, and .tar.gz for open-hf-2800."""

from __future__ import annotations

import argparse
import hashlib
import json
import os
from pathlib import Path
import plistlib
import re
import shutil
import signal
import subprocess
import sys
import tarfile
import time

REPO_ROOT = Path(__file__).resolve().parents[2]
WIN_PACKAGING_DIR = REPO_ROOT / "packaging" / "windows"
if str(WIN_PACKAGING_DIR) not in sys.path:
    sys.path.insert(0, str(WIN_PACKAGING_DIR))

from stage_licenses import stage_rust_licenses  # noqa: E402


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


def run(cmd: list[str], cwd: Path | None = None) -> None:
    print(f"+ {' '.join(cmd)}", flush=True)
    subprocess.run(cmd, cwd=cwd, check=True)


def build_native_binaries() -> tuple[Path, Path, Path]:
    run(
        ["cargo", "build", "--locked", "--release", "-p", "ohf-gui", "-p", "ohf-tui", "-p", "ohf-modemd"],
        cwd=REPO_ROOT / "native",
    )
    rel = REPO_ROOT / "native" / "target" / "release"
    return rel / "ohf-gui", rel / "ohf-tui", rel / "ohf-modemd"


def generate_icns(png_path: Path, work_dir: Path, out_icns: Path) -> None:
    iconset = work_dir / "open-hf-2800.iconset"
    if iconset.exists():
        shutil.rmtree(iconset)
    iconset.mkdir(parents=True, exist_ok=True)
    sizes = (16, 32, 64, 128, 256, 512)
    for sz in sizes:
        run(["sips", "-z", str(sz), str(sz), str(png_path), "--out", str(iconset / f"icon_{sz}x{sz}.png")])
        sz2 = sz * 2
        run(["sips", "-z", str(sz2), str(sz2), str(png_path), "--out", str(iconset / f"icon_{sz}x{sz}@2x.png")])
    run(["iconutil", "-c", "icns", str(iconset), "-o", str(out_icns)])


def build_app_bundle(
    gui_bin: Path,
    tui_bin: Path,
    daemon_bin: Path,
    version: str,
    work_dir: Path,
    app_path: Path,
) -> Path:
    if app_path.exists():
        shutil.rmtree(app_path)
    macos_dir = app_path / "Contents" / "MacOS"
    res_dir = app_path / "Contents" / "Resources"
    macos_dir.mkdir(parents=True, exist_ok=True)
    res_dir.mkdir(parents=True, exist_ok=True)

    shutil.copy2(gui_bin, macos_dir / "ohf-gui")
    shutil.copy2(tui_bin, macos_dir / "ohf-tui")
    shutil.copy2(daemon_bin, macos_dir / "ohf-modemd")
    os.chmod(macos_dir / "ohf-gui", 0o755)
    os.chmod(macos_dir / "ohf-tui", 0o755)
    os.chmod(macos_dir / "ohf-modemd", 0o755)

    (macos_dir / "BUILD-VERSION.txt").write_text(version + "\n", encoding="utf-8")
    shutil.copy2(REPO_ROOT / "LICENSE", res_dir / "LICENSE")
    shutil.copy2(REPO_ROOT / "README.md", res_dir / "README.md")
    stage_rust_licenses(res_dir / "licenses")

    src_png = REPO_ROOT / "native" / "crates" / "ohf-gui" / "assets" / "open-hf-2800.png"
    generate_icns(src_png, work_dir, res_dir / "open-hf-2800.icns")

    short_ver = re.match(r"^(\d+\.\d+\.\d+)", version)
    short_str = short_ver.group(1) if short_ver else version
    plist = {
        "CFBundleName": "open-hf-2800",
        "CFBundleDisplayName": "open-hf-2800",
        "CFBundleIdentifier": "org.open-hf-2800.open-hf-2800",
        "CFBundleVersion": version,
        "CFBundleShortVersionString": short_str,
        "CFBundlePackageType": "APPL",
        "CFBundleExecutable": "ohf-gui",
        "CFBundleIconFile": "open-hf-2800.icns",
        "LSMinimumSystemVersion": "13.0",
        "NSHighResolutionCapable": True,
        "NSMicrophoneUsageDescription": "open-hf-2800 needs audio input access to receive HF radio audio from your transceiver interface.",
    }
    with (app_path / "Contents" / "Info.plist").open("wb") as f:
        plistlib.dump(plist, f)

    # Ad-hoc sign so Apple Silicon macOS allows local execution cleanly after Gatekeeper approval.
    run(["codesign", "--force", "--deep", "--sign", "-", str(app_path)])
    return app_path


def create_dmg(app_path: Path, work_dir: Path, out_dmg: Path) -> Path:
    dmg_src = work_dir / "dmg-root"
    if dmg_src.exists():
        shutil.rmtree(dmg_src)
    dmg_src.mkdir(parents=True, exist_ok=True)
    shutil.copytree(app_path, dmg_src / app_path.name, symlinks=True)
    os.symlink("/Applications", dmg_src / "Applications")
    out_dmg.parent.mkdir(parents=True, exist_ok=True)
    if out_dmg.exists():
        out_dmg.unlink()
    run(
        [
            "hdiutil",
            "create",
            "-volname",
            "open-hf-2800",
            "-srcfolder",
            str(dmg_src),
            "-ov",
            "-format",
            "UDZO",
            str(out_dmg),
        ]
    )
    return out_dmg


def create_tar_gz(app_path: Path, out_tar: Path) -> Path:
    out_tar.parent.mkdir(parents=True, exist_ok=True)
    if out_tar.exists():
        out_tar.unlink()
    with tarfile.open(out_tar, "w:gz", compresslevel=9) as tf:
        tf.add(app_path, arcname=app_path.name)
    return out_tar


def smoke_test_app(app_path: Path) -> None:
    daemon = app_path / "Contents" / "MacOS" / "ohf-modemd"
    tui = app_path / "Contents" / "MacOS" / "ohf-tui"
    print("=== macOS bundle ohf-tui --help ===", flush=True)
    tui_res = subprocess.run([str(tui), "--help"], capture_output=True, text=True, check=True)
    if "--local" not in tui_res.stdout or "--host" not in tui_res.stdout:
        raise RuntimeError("ohf-tui --help missing --local / --host")

    print("=== macOS bundle ohf-modemd --help ===", flush=True)
    res = subprocess.run([str(daemon), "--help"], capture_output=True, text=True, check=True)
    if "--list-audio" not in res.stdout:
        raise RuntimeError("ohf-modemd --help missing --list-audio")

    print("=== macOS bundle ohf-modemd --list-devices-json ===", flush=True)
    dev_res = subprocess.run([str(daemon), "--list-devices-json"], capture_output=True, text=True, check=True)
    parsed = json.loads(dev_res.stdout)
    for key in ("inputs", "outputs", "ports"):
        if key not in parsed or not isinstance(parsed[key], list):
            raise RuntimeError(f"Unexpected --list-devices-json schema: {parsed}")

    print("=== macOS bundle ohf-modemd --supervised + SIGTERM ===", flush=True)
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
        raise RuntimeError(f"macOS ohf-modemd did not emit OHF_READY: {ready}")
    if rc != 0:
        raise RuntimeError(f"macOS ohf-modemd exited with {rc}")
    print(f"macOS bundle smoke test passed: {ready}", flush=True)


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description="Build macOS ARM64 release packages for open-hf-2800")
    parser.add_argument("--version", default="", help="Release version string (default: native/Cargo.toml)")
    parser.add_argument("--out-dir", default="dist/macos", help="Output directory")
    parser.add_argument("--skip-build", action="store_true", help="Reuse already-built native/target/release binaries")
    parser.add_argument("--smoke-test", action="store_true", help="Smoke-test built .app bundle")
    args = parser.parse_args(argv)

    version = args.version.strip().lstrip("vV") or read_workspace_version()
    out_root = (REPO_ROOT / args.out_dir).resolve()
    work_dir = out_root / "work"
    release_dir = out_root / "release"
    work_dir.mkdir(parents=True, exist_ok=True)
    release_dir.mkdir(parents=True, exist_ok=True)

    if args.skip_build:
        rel = REPO_ROOT / "native" / "target" / "release"
        gui_bin, tui_bin, daemon_bin = rel / "ohf-gui", rel / "ohf-tui", rel / "ohf-modemd"
    else:
        gui_bin, tui_bin, daemon_bin = build_native_binaries()

    app_path = build_app_bundle(gui_bin, tui_bin, daemon_bin, version, work_dir, work_dir / "open-hf-2800.app")
    stem = f"open-hf-2800-{version}-macos-arm64"
    dmg_path = create_dmg(app_path, work_dir, release_dir / f"{stem}.dmg")
    tar_path = create_tar_gz(app_path, release_dir / f"{stem}.tar.gz")

    checksums = release_dir / "SHA256SUMS-macos-arm64.txt"
    lines = [f"{sha256_file(p)}  {p.name}" for p in (dmg_path, tar_path)]
    checksums.write_text("\n".join(lines) + "\n", encoding="utf-8")

    if args.smoke_test:
        smoke_test_app(app_path)

    print("\nBuilt macOS ARM64 release artifacts:", flush=True)
    for line in lines:
        print(f"  {line}", flush=True)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
