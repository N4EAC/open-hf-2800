"""Build and package standalone Windows x64 installer and portable zip for open-hf-2800.

Ships pure-Rust `ohf-gui.exe` + `ohf-modemd.exe` (statically linked against the MSVC CRT)
alongside official Hamlib 4.7.2 (`rigctld.exe` / `rigctl.exe`) — no Python, PyInstaller,
NumPy, or PortAudio DLL required.
"""

from __future__ import annotations

import argparse
import hashlib
import os
from pathlib import Path
import re
import shutil
import subprocess
import urllib.request
import zipfile

from stage_licenses import stage_all_licenses

REPO_ROOT = Path(__file__).resolve().parents[2]
PACKAGING_DIR = Path(__file__).resolve().parent

HAMLIB_VERSION = "4.7.2"
HAMLIB_ZIP_NAME = f"hamlib-w64-{HAMLIB_VERSION}.zip"
HAMLIB_URL = f"https://github.com/Hamlib/Hamlib/releases/download/{HAMLIB_VERSION}/{HAMLIB_ZIP_NAME}"
HAMLIB_SHA256 = "8553bc6c5c6032e8debf99c017e98f58fed7e07e7c25d04815dc3e8bbe3304c7"

HAMLIB_BIN_FILES = (
    "rigctld.exe",
    "rigctl.exe",
    "libhamlib-4.dll",
    "libusb-1.0.dll",
    "libgcc_s_seh-1.dll",
    "libwinpthread-1.dll",
)

HAMLIB_LICENSE_FILES = (
    "AUTHORS.txt",
    "COPYING.LIB.txt",
    "COPYING.txt",
    "LICENSE.txt",
    "README.w64-bin.txt",
)


def read_workspace_version() -> str:
    text = (REPO_ROOT / "native" / "Cargo.toml").read_text(encoding="utf-8")
    m = re.search(r'(?m)^version\s*=\s*"([^"]+)"', text)
    if not m:
        raise RuntimeError("Could not parse workspace version from native/Cargo.toml")
    return m.group(1)


def to_numeric_version(version: str) -> str:
    """Map a release string to a four-part Windows file version.

    `0.5.0`, `0.5.0-beta` and `0.5.0-dev.abc1234` become `0.5.0.0`, while
    numbered pre-releases like `0.5.0-beta.1` or `0.5.0b1` become `0.5.0.1`
    so Windows/Inno Setup compares subsequent betas cleanly as upgrades.
    """
    m_base = re.match(r"^\s*v?(\d+(?:\.\d+)*)", version)
    nums = [int(tok) for tok in m_base.group(1).split(".")] if m_base else []
    while len(nums) < 3:
        nums.append(0)
    tail = version[m_base.end() :] if m_base else ""
    m_rev = re.search(r"(?i)(?:beta|rc|alpha|pre|win)\.?(\d+)|^[ab](\d+)", tail)
    rev = int(m_rev.group(1) or m_rev.group(2)) if m_rev else 0
    if rev > 65535:
        raise RuntimeError(f"Windows file-version revision is too large: {rev}")
    return ".".join(str(n) for n in (*nums[:3], rev))


def sha256_file(path: Path) -> str:
    h = hashlib.sha256()
    with path.open("rb") as f:
        for chunk in iter(lambda: f.read(1024 * 1024), b""):
            h.update(chunk)
    return h.hexdigest()


def run(cmd: list[str], cwd: Path | None = None, env: dict[str, str] | None = None) -> None:
    print(f"+ {' '.join(cmd)}", flush=True)
    subprocess.run(cmd, cwd=cwd, env=env, check=True)


def build_native_binaries(crt_static: bool = True) -> tuple[Path, Path, Path]:
    env = os.environ.copy()
    if crt_static:
        existing = env.get("RUSTFLAGS", "").strip()
        flag = "-C target-feature=+crt-static"
        if flag not in existing:
            env["RUSTFLAGS"] = f"{existing} {flag}".strip() if existing else flag
    run(
        ["cargo", "build", "--locked", "--release", "-p", "ohf-gui", "-p", "ohf-tui", "-p", "ohf-modemd"],
        cwd=REPO_ROOT / "native",
        env=env,
    )
    release_dir = REPO_ROOT / "native" / "target" / "release"
    gui_exe = release_dir / "ohf-gui.exe"
    tui_exe = release_dir / "ohf-tui.exe"
    daemon_exe = release_dir / "ohf-modemd.exe"
    if not gui_exe.is_file():
        raise FileNotFoundError(f"Expected built GUI executable at {gui_exe}")
    if not tui_exe.is_file():
        raise FileNotFoundError(f"Expected built TUI executable at {tui_exe}")
    if not daemon_exe.is_file():
        raise FileNotFoundError(f"Expected built modem daemon executable at {daemon_exe}")
    return gui_exe, tui_exe, daemon_exe


def download_hamlib(cache_dir: Path) -> Path:
    cache_dir.mkdir(parents=True, exist_ok=True)
    zip_path = cache_dir / HAMLIB_ZIP_NAME
    if zip_path.is_file() and sha256_file(zip_path) == HAMLIB_SHA256:
        print(f"Using cached {zip_path}", flush=True)
        return zip_path

    print(f"Downloading {HAMLIB_URL}...", flush=True)
    tmp_path = zip_path.with_suffix(".zip.part")
    urllib.request.urlretrieve(HAMLIB_URL, tmp_path)
    digest = sha256_file(tmp_path)
    if digest != HAMLIB_SHA256:
        tmp_path.unlink(missing_ok=True)
        raise RuntimeError(
            f"Hamlib SHA-256 mismatch for {HAMLIB_ZIP_NAME}: expected {HAMLIB_SHA256}, got {digest}"
        )
    tmp_path.replace(zip_path)
    return zip_path


def stage_hamlib(zip_path: Path, stage_dir: Path) -> None:
    prefix = f"hamlib-w64-{HAMLIB_VERSION}/"
    hamlib_dir = stage_dir / "hamlib"
    licenses_dir = stage_dir / "licenses" / "hamlib"
    hamlib_dir.mkdir(parents=True, exist_ok=True)
    licenses_dir.mkdir(parents=True, exist_ok=True)

    with zipfile.ZipFile(zip_path) as zf:
        for name in HAMLIB_BIN_FILES:
            member = f"{prefix}bin/{name}"
            (hamlib_dir / name).write_bytes(zf.read(member))
        for name in HAMLIB_LICENSE_FILES:
            member = f"{prefix}{name}"
            (licenses_dir / name).write_bytes(zf.read(member))


def write_inno_script(
    work_dir: Path,
    version: str,
    numeric_version: str,
    stage_dir: Path,
    release_dir: Path,
    output_base: str,
) -> Path:
    """Compile via a generated script so paths with spaces survive ISCC's parser."""
    if re.search(r'["\r\n]', version) or re.search(r'["\r\n]', output_base):
        raise RuntimeError("version contains characters that are unsafe in the installer script")

    def iss_path(path: Path) -> str:
        return str(path.resolve()).replace("\\", "/")

    script = work_dir / "compile.iss"
    include = iss_path(PACKAGING_DIR / "open-hf-2800.iss")
    setup_ico = REPO_ROOT / "native" / "crates" / "ohf-gui" / "assets" / "open-hf-2800.ico"
    lines = [
        f'#define AppVersion "{version}"',
        f'#define NumericVersion "{numeric_version}"',
        f'#define StageDir "{iss_path(stage_dir)}"',
        f'#define OutputDir "{iss_path(release_dir)}"',
        f'#define OutputBaseFilename "{output_base}"',
    ]
    if setup_ico.is_file():
        lines.append(f'#define SetupIcon "{iss_path(setup_ico)}"')
    lines.extend([f'#include "{include}"', ""])
    script.write_text("\n".join(lines), encoding="utf-8")
    return script


def find_iscc() -> Path:
    found = shutil.which("iscc") or shutil.which("ISCC")
    if found:
        return Path(found)
    candidates = [
        Path(os.environ.get("ProgramFiles(x86)", r"C:\Program Files (x86)")) / "Inno Setup 6" / "ISCC.exe",
        Path(os.environ.get("ProgramFiles", r"C:\Program Files")) / "Inno Setup 6" / "ISCC.exe",
        Path(os.environ.get("LOCALAPPDATA", "")) / "Programs" / "Inno Setup 6" / "ISCC.exe",
    ]
    for cand in candidates:
        if cand.is_file():
            return cand
    raise FileNotFoundError("Inno Setup compiler (ISCC.exe) not found on PATH or standard install locations")


def create_portable_zip(stage_dir: Path, folder_name: str, out_zip: Path) -> None:
    out_zip.parent.mkdir(parents=True, exist_ok=True)
    if out_zip.exists():
        out_zip.unlink()
    # crates.io stamps many license files at 1973-11-29. strict_timestamps=False
    # clamps those to 1980-01-01 instead of rejecting the portable zip.
    with zipfile.ZipFile(
        out_zip, "w", compression=zipfile.ZIP_DEFLATED, compresslevel=9, strict_timestamps=False
    ) as zf:
        for path in sorted(stage_dir.rglob("*")):
            if path.is_file():
                arcname = Path(folder_name) / path.relative_to(stage_dir)
                zf.write(path, arcname.as_posix())


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description="Build standalone Windows x64 packages for open-hf-2800")
    parser.add_argument("--version", default="", help="Release version string (default: native/Cargo.toml version)")
    parser.add_argument("--out-dir", default="dist/windows", help="Build and release output directory")
    parser.add_argument("--skip-installer", action="store_true", help="Build stage and portable zip only")
    parser.add_argument("--no-crt-static", action="store_true", help="Do not pass -C target-feature=+crt-static to cargo")
    args = parser.parse_args(argv)

    version = args.version.strip().lstrip("v") or read_workspace_version()
    numeric_version = to_numeric_version(version)

    out_root = (REPO_ROOT / args.out_dir).resolve()
    work_dir = out_root / "work"
    stage_dir = out_root / "stage"
    release_dir = out_root / "release"
    cache_dir = out_root / "cache"

    if stage_dir.exists():
        shutil.rmtree(stage_dir)
    stage_dir.mkdir(parents=True, exist_ok=True)
    release_dir.mkdir(parents=True, exist_ok=True)

    gui_exe, tui_exe, daemon_exe = build_native_binaries(crt_static=not args.no_crt_static)
    hamlib_zip = download_hamlib(cache_dir)

    # Stage standalone native app directory
    shutil.copy2(gui_exe, stage_dir / "ohf-gui.exe")
    shutil.copy2(tui_exe, stage_dir / "ohf-tui.exe")
    shutil.copy2(daemon_exe, stage_dir / "ohf-modemd.exe")
    stage_hamlib(hamlib_zip, stage_dir)

    shutil.copy2(REPO_ROOT / "LICENSE", stage_dir / "LICENSE")
    # ohf-modemd logs this label in its session-log startup event.
    (stage_dir / "BUILD-VERSION.txt").write_text(version + "\n", encoding="utf-8")
    shutil.copy2(PACKAGING_DIR / "THIRD_PARTY_NOTICES.txt", stage_dir / "THIRD_PARTY_NOTICES.txt")
    shutil.copy2(REPO_ROOT / "WINDOWS.md", stage_dir / "WINDOWS.md")
    shutil.copy2(PACKAGING_DIR / "start-rigctld-flex.bat", stage_dir / "hamlib" / "start-rigctld-flex.bat")
    stage_all_licenses(stage_dir)

    bundle_stem = f"open-hf-2800-{version}-windows-x64"
    portable_zip = release_dir / f"{bundle_stem}-portable.zip"
    create_portable_zip(stage_dir, bundle_stem, portable_zip)

    artifacts = [portable_zip]

    if not args.skip_installer:
        iscc = find_iscc()
        setup_base = f"{bundle_stem}-setup"
        work_dir.mkdir(parents=True, exist_ok=True)
        compile_script = write_inno_script(
            work_dir,
            version,
            numeric_version,
            stage_dir,
            release_dir,
            setup_base,
        )
        run([str(iscc), str(compile_script)], cwd=REPO_ROOT)
        setup_exe = release_dir / f"{setup_base}.exe"
        if not setup_exe.is_file():
            raise FileNotFoundError(f"Expected Inno Setup output at {setup_exe}")
        artifacts.insert(0, setup_exe)

    checksums_path = release_dir / "SHA256SUMS-windows-x64.txt"
    lines = [f"{sha256_file(p)}  {p.name}" for p in artifacts]
    checksums_path.write_text("\n".join(lines) + "\n", encoding="utf-8")

    print("\nBuilt Windows release artifacts:", flush=True)
    for line in lines:
        print(f"  {line}", flush=True)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
