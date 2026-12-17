#!/usr/bin/env python3
"""Build, package, and smoke-test the open-hf-2800 C ABI SDK (`libohf` + `ohf.h`).

Outputs:
  - Linux / macOS: `<out_dir>/open-hf-2800-<version>-sdk-<target>.tar.gz`
  - Windows:       `<out_dir>/open-hf-2800-<version>-sdk-<target>.zip`

Optionally appends the archive SHA-256 line to `--append-checksums <SHA256SUMS-*.txt>`.
"""

from __future__ import annotations

import argparse
import hashlib
import os
import platform
import shutil
import subprocess
import sys
import tarfile
import tempfile
import zipfile
from pathlib import Path


REPO_ROOT = Path(__file__).resolve().parents[2]
NATIVE_DIR = REPO_ROOT / "native"
FFI_DIR = NATIVE_DIR / "crates" / "ohf-ffi"


def sha256_file(path: Path) -> str:
    h = hashlib.sha256()
    with path.open("rb") as f:
        for chunk in iter(lambda: f.read(1 << 20), b""):
            h.update(chunk)
    return h.hexdigest()


def run(cmd: list[str], cwd: Path | None = None, env: dict[str, str] | None = None) -> None:
    print(f"[sdk] $ {' '.join(cmd)}", flush=True)
    subprocess.run(cmd, cwd=cwd, env=env, check=True)


def render_pc_file(version: str, prefix: str = "/usr/local") -> str:
    tpl = (FFI_DIR / "ohf.pc.in").read_text(encoding="utf-8")
    return tpl.replace("@PREFIX@", prefix).replace("@VERSION@", version)


def sdk_readme(version: str, target: str) -> str:
    return f"""# open-hf-2800 C ABI SDK (`libohf` {version} — {target})

Self-contained C/C++ shared and static library for embedding the native Rust
`open-hf-2800` HF modem stack:

- **L1 PHY (`ohf_phy_t`)**: `UW-SC-FDE`, `APSK`, `N=576` QC-LDPC, Type-II IR-HARQ,
  Header-Only Micro-Beacons, and 47 CFR § 97.119(b)(1) raised-cosine CW ID.
- **Streaming RX & BUSY (`ohf_detector_t`, `ohf_busy_t`)**: continuous 48 kHz
  multi-slot ZC preamble segmenter and `fix11` adaptive HF channel-busy detector.
- **Layer 2 ARQ Engine (`ohf_engine_t`)**: full callback-driven half-duplex Wire v2
  (`0x32`) ARQ / IR-HARQ / ACM / stream & datagram link engine.

## Quick Compile Check

### Linux / macOS
```sh
cc -std=c99 -D_POSIX_C_SOURCE=200809L -Iinclude examples/c_smoke.c \\
  -Llib -Wl,-rpath,lib -lohf -o c_smoke
./c_smoke
```

### Windows (MSVC Developer Prompt)
```bat
cl /Iinclude examples\\c_smoke.c /Fe:c_smoke.exe /link lib\\ohf.dll.lib
copy bin\\ohf.dll .
c_smoke.exe
```

See `include/ohf.h` for full API documentation, memory ownership, and thread-safety rules.
"""


def stage_sdk(version: str, target: str, stage_root: Path, build_dir: Path) -> Path:
    if stage_root.exists():
        shutil.rmtree(stage_root)
    inc_dir = stage_root / "include"
    lib_dir = stage_root / "lib"
    pc_dir = lib_dir / "pkgconfig"
    ex_dir = stage_root / "examples"
    for d in (inc_dir, lib_dir, pc_dir, ex_dir):
        d.mkdir(parents=True, exist_ok=True)

    shutil.copy2(FFI_DIR / "include" / "ohf.h", inc_dir / "ohf.h")
    shutil.copy2(FFI_DIR / "examples" / "c_smoke.c", ex_dir / "c_smoke.c")
    shutil.copy2(REPO_ROOT / "LICENSE", stage_root / "LICENSE")
    (stage_root / "BUILD-VERSION.txt").write_text(f"{version}\n", encoding="utf-8")
    (stage_root / "README.md").write_text(sdk_readme(version, target), encoding="utf-8")
    (pc_dir / "ohf.pc").write_text(render_pc_file(version), encoding="utf-8")

    sysname = platform.system().lower()
    if target.startswith("windows") or sysname == "windows":
        bin_dir = stage_root / "bin"
        bin_dir.mkdir(parents=True, exist_ok=True)
        for src_name, dst_dir in (
            ("ohf.dll", bin_dir),
            ("ohf.dll.lib", lib_dir),
            ("ohf.lib", lib_dir),
        ):
            src = build_dir / src_name
            if not src.exists():
                raise FileNotFoundError(f"Expected Windows FFI artifact missing: {src}")
            shutil.copy2(src, dst_dir / src_name)
    elif target.startswith("macos") or sysname == "darwin":
        for src_name in ("libohf.dylib", "libohf.a"):
            src = build_dir / src_name
            if not src.exists():
                raise FileNotFoundError(f"Expected macOS FFI artifact missing: {src}")
            shutil.copy2(src, lib_dir / src_name)
        dylib = lib_dir / "libohf.dylib"
        if shutil.which("install_name_tool"):
            run(["install_name_tool", "-id", "@rpath/libohf.dylib", str(dylib)])
        if shutil.which("codesign"):
            run(["codesign", "--force", "--sign", "-", str(dylib)])
    else:
        for src_name in ("libohf.so", "libohf.a"):
            src = build_dir / src_name
            if not src.exists():
                raise FileNotFoundError(f"Expected Linux FFI artifact missing: {src}")
            shutil.copy2(src, lib_dir / src_name)

    return stage_root


def smoke_test_sdk(stage_root: Path, target: str) -> None:
    inc = stage_root / "include"
    lib = stage_root / "lib"
    src = stage_root / "examples" / "c_smoke.c"
    sysname = platform.system().lower()

    with tempfile.TemporaryDirectory(prefix="ohf-sdk-smoke-") as td:
        tmp = Path(td)
        if target.startswith("windows") or sysname == "windows":
            cl = shutil.which("cl")
            if not cl:
                raise RuntimeError("MSVC cl.exe not found on PATH for Windows SDK smoke test")
            exe = tmp / "c_smoke.exe"
            shutil.copy2(stage_root / "bin" / "ohf.dll", tmp / "ohf.dll")
            run(
                [
                    cl,
                    "/nologo",
                    "/W4",
                    "/WX",
                    f"/I{inc}",
                    str(src),
                    f"/Fe:{exe}",
                    "/link",
                    str(lib / "ohf.dll.lib"),
                ],
                cwd=tmp,
            )
            run([str(exe)], cwd=tmp)
        else:
            cc = shutil.which("cc") or shutil.which("gcc") or shutil.which("clang")
            if not cc:
                raise RuntimeError("C compiler (cc/gcc/clang) not found for SDK smoke test")
            exe = tmp / "c_smoke"
            run(
                [
                    cc,
                    "-std=c99",
                    "-D_POSIX_C_SOURCE=200809L",
                    "-Wall",
                    "-Wextra",
                    "-Werror",
                    f"-I{inc}",
                    str(src),
                    f"-L{lib}",
                    f"-Wl,-rpath,{lib}",
                    "-lohf",
                    "-o",
                    str(exe),
                ]
            )
            run([str(exe)])

            cxx = shutil.which("c++") or shutil.which("g++") or shutil.which("clang++")
            if cxx:
                run(
                    [
                        cxx,
                        "-std=c++17",
                        "-x",
                        "c++",
                        "-fsyntax-only",
                        "-Wall",
                        "-Wextra",
                        "-Werror",
                        f"-I{inc}",
                        str(inc / "ohf.h"),
                    ]
                )


def archive_sdk(stage_root: Path, out_dir: Path, stem: str, is_zip: bool) -> Path:
    out_dir.mkdir(parents=True, exist_ok=True)
    if is_zip:
        archive = out_dir / f"{stem}.zip"
        with zipfile.ZipFile(archive, "w", compression=zipfile.ZIP_DEFLATED) as zf:
            for p in sorted(stage_root.rglob("*")):
                if p.is_file():
                    zf.write(p, arcname=f"{stem}/{p.relative_to(stage_root).as_posix()}")
        return archive
    archive = out_dir / f"{stem}.tar.gz"
    with tarfile.open(archive, "w:gz") as tf:
        tf.add(stage_root, arcname=stem)
    return archive


def main() -> int:
    ap = argparse.ArgumentParser(description="Build & package open-hf-2800 C ABI SDK (libohf)")
    ap.add_argument("--version", required=True, help="Release version string (e.g. 0.5.4)")
    ap.add_argument(
        "--target",
        required=True,
        help="Target triple label (windows-x64, linux-x86_64, linux-arm64, macos-arm64)",
    )
    ap.add_argument("--out-dir", type=Path, required=True, help="Output directory for SDK archive")
    ap.add_argument(
        "--append-checksums",
        type=Path,
        default=None,
        help="Optional SHA256SUMS-*.txt file to append this archive's checksum to",
    )
    ap.add_argument(
        "--skip-cargo",
        action="store_true",
        help="Skip `cargo build --release --locked -p ohf-ffi` (assume already built)",
    )
    ap.add_argument("--smoke-test", action="store_true", help="Compile and run C99 smoke test")
    args = ap.parse_args()

    if not args.skip_cargo:
        run(["cargo", "build", "--release", "--locked", "-p", "ohf-ffi"], cwd=NATIVE_DIR)

    stem = f"open-hf-2800-{args.version}-sdk-{args.target}"
    stage_root = REPO_ROOT / "dist" / "sdk" / stem
    build_dir = NATIVE_DIR / "target" / "release"
    stage_sdk(args.version, args.target, stage_root, build_dir)

    if args.smoke_test:
        smoke_test_sdk(stage_root, args.target)

    is_zip = args.target.startswith("windows")
    archive = archive_sdk(stage_root, args.out_dir, stem, is_zip=is_zip)
    digest = sha256_file(archive)
    print(f"[sdk] Packaged {archive} (sha256={digest})", flush=True)

    if args.append_checksums is not None:
        args.append_checksums.parent.mkdir(parents=True, exist_ok=True)
        existing = (
            args.append_checksums.read_text(encoding="utf-8")
            if args.append_checksums.exists()
            else ""
        )
        line = f"{digest}  {archive.name}\n"
        if line not in existing:
            with args.append_checksums.open("a", encoding="utf-8") as f:
                if existing and not existing.endswith("\n"):
                    f.write("\n")
                f.write(line)

    return 0


if __name__ == "__main__":
    raise SystemExit(main())
