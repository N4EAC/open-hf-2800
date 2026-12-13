"""Smoke-test built Windows x64 portable ZIP and Inno Setup installer in isolation."""

from __future__ import annotations

import argparse
import json
import os
from pathlib import Path
import queue
import shutil
import socket
import subprocess
import sys
import tempfile
import textwrap
import threading
import time
import zipfile


class LineReader:
    """Read a child's text pipe on a daemon thread so callers can wait with a real deadline.

    `for line in proc.stdout` blocks until a newline or EOF, so a hung daemon would defeat
    any deadline check placed inside such a loop.
    """

    def __init__(self, stream) -> None:
        self._q: queue.Queue = queue.Queue()
        self._eof = False
        self._thread = threading.Thread(target=self._pump, args=(stream,), daemon=True)
        self._thread.start()

    def _pump(self, stream) -> None:
        try:
            for line in stream:
                self._q.put(line)
        finally:
            self._q.put(None)

    def lines_until(self, deadline: float):
        """Yield lines until EOF or until `deadline` (time.monotonic()) passes."""
        while not self._eof:
            remaining = deadline - time.monotonic()
            if remaining <= 0:
                return
            try:
                line = self._q.get(timeout=min(remaining, 0.5))
            except queue.Empty:
                continue
            if line is None:
                self._eof = True
                return
            yield line


def run_checked(cmd: list[str], cwd: Path | None = None) -> subprocess.CompletedProcess[str]:
    print(f"+ {' '.join(cmd)}", flush=True)
    proc = subprocess.run(
        cmd,
        cwd=cwd,
        capture_output=True,
        text=True,
        encoding="utf-8",
        errors="replace",
    )
    if proc.stdout:
        print(proc.stdout, end="" if proc.stdout.endswith("\n") else "\n", flush=True)
    if proc.stderr:
        print(proc.stderr, file=sys.stderr, end="" if proc.stderr.endswith("\n") else "\n", flush=True)
    if proc.returncode != 0:
        raise RuntimeError(f"Command failed with exit code {proc.returncode}: {' '.join(cmd)}")
    return proc


def check_required_files(app_dir: Path, extra: tuple[str, ...] = ()) -> None:
    required = (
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
    ) + extra
    for rel in required:
        p = app_dir / rel
        if not p.is_file():
            raise FileNotFoundError(f"Missing expected file in bundle: {p}")

    # v0.5.0 native bundle must not drag along legacy PyInstaller / PortAudio artifacts.
    for forbidden in ("_internal", "ohf-daemon.exe"):
        if (app_dir / forbidden).exists():
            raise RuntimeError(f"Unexpected legacy Python bundle artifact present: {app_dir / forbidden}")
    portaudio_hits = [p.name for p in app_dir.rglob("*portaudio*")]
    if portaudio_hits:
        raise RuntimeError(f"Unexpected PortAudio artifact in native Rust bundle: {portaudio_hits}")


def smoke_test_daemon_and_hamlib(app_dir: Path, run_supervised: bool = True) -> None:
    daemon = app_dir / "ohf-modemd.exe"
    rigctld = app_dir / "hamlib" / "rigctld.exe"

    print("=== ohf-modemd.exe --help ===", flush=True)
    help_res = run_checked([str(daemon), "--help"], cwd=app_dir)
    if "--list-audio" not in help_res.stdout:
        raise RuntimeError("ohf-modemd --help output missing expected options")

    tui = app_dir / "ohf-tui.exe"
    print("=== ohf-tui.exe --help ===", flush=True)
    tui_help = run_checked([str(tui), "--help"], cwd=app_dir)
    if "--local" not in tui_help.stdout or "--host" not in tui_help.stdout:
        raise RuntimeError("ohf-tui --help output missing expected options")

    print("=== ohf-modemd.exe --list-audio ===", flush=True)
    run_checked([str(daemon), "--list-audio"], cwd=app_dir)

    for flag in ("--list-devices-json", "--list-audio-json", "--list-serial-json"):
        print(f"=== ohf-modemd.exe {flag} ===", flush=True)
        dev_res = run_checked([str(daemon), flag], cwd=app_dir)
        parsed = json.loads(dev_res.stdout)
        for key in ("inputs", "outputs", "ports"):
            if key not in parsed or not isinstance(parsed[key], list):
                raise RuntimeError(f"Unexpected {flag} schema: {parsed}")
        print(
            f"Device probe {flag} OK: inputs={len(parsed['inputs'])} "
            f"outputs={len(parsed['outputs'])} ports={len(parsed['ports'])}",
            flush=True,
        )

    print("=== LIST_AUDIO over the daemon API (stable device ids) ===", flush=True)
    check_list_audio_api_stable_ids(app_dir)

    print("=== hamlib/rigctld.exe --version ===", flush=True)
    ver_res = run_checked([str(rigctld), "--version"], cwd=app_dir)
    if "Hamlib 4.7.2" not in ver_res.stdout:
        raise RuntimeError(f"Unexpected rigctld --version output: {ver_res.stdout!r}")

    if run_supervised:
        with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as probe_sock:
            probe_sock.bind(("127.0.0.1", 0))
            kiss_test_port = probe_sock.getsockname()[1]

        print("=== ohf-modemd.exe --supervised handshake (UDP loopback + KISS, no RF) ===", flush=True)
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
                "--kiss-port",
                str(kiss_test_port),
                "--rx-dir",
                "",
            ],
            cwd=app_dir,
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            encoding="utf-8",
            errors="replace",
        )
        assert proc.stdin is not None and proc.stdout is not None and proc.stderr is not None
        ready_line = None
        deadline = time.monotonic() + 20.0
        for line in LineReader(proc.stdout).lines_until(deadline):
            print(line, end="", flush=True)
            if line.startswith("OHF_READY "):
                ready_line = line
                break
        proc.stdin.close()
        rc = proc.wait(timeout=15)
        stderr_out = proc.stderr.read()
        if stderr_out:
            print(stderr_out, file=sys.stderr, flush=True)
        if not ready_line:
            raise RuntimeError("ohf-modemd --supervised did not emit OHF_READY")
        ready = json.loads(ready_line.split(" ", 1)[1])
        if not (
            ready.get("api_port", 0) > 0
            and ready.get("telemetry_port", 0) > 0
            and ready.get("kiss_port") == kiss_test_port
        ):
            raise RuntimeError(f"Unexpected OHF_READY payload: {ready}")
        if rc != 0:
            raise RuntimeError(f"ohf-modemd --supervised exited with non-zero code {rc}")
        print(f"Supervised handshake and stdin-EOF shutdown verified: {ready}", flush=True)


def assert_license_texts(app_dir: Path) -> None:
    crates = (app_dir / "licenses" / "rust" / "CRATES.txt").read_text(encoding="utf-8", errors="replace")
    for mpl_crate in ("option-ext", "serialport"):
        if mpl_crate not in crates or "MPL-2.0" not in crates:
            raise RuntimeError(f"Rust license inventory is missing MPL-2.0 crate {mpl_crate}")
        crate_dirs = list((app_dir / "licenses" / "rust").glob(f"{mpl_crate}-*"))
        if len(crate_dirs) != 1 or not any((crate_dirs[0] / "src").rglob("*.rs")):
            raise RuntimeError(f"Missing MPL-2.0 source redistribution for {mpl_crate}: {crate_dirs}")
    font_dirs = list((app_dir / "licenses" / "rust").glob("epaint_default_fonts-*"))
    if len(font_dirs) != 1:
        raise RuntimeError(f"expected one epaint font license directory, found {font_dirs}")
    for name in ("OFL.txt", "UFL.txt", "Hack-Regular.txt", "emoji-icon-font-mit-license.txt"):
        if not (font_dirs[0] / "fonts" / name).is_file():
            raise RuntimeError(f"missing egui font license {name}")


def _daemon_image_running() -> bool:
    proc = subprocess.run(
        ["tasklist", "/FI", "IMAGENAME eq ohf-modemd.exe", "/FO", "CSV", "/NH"],
        capture_output=True,
        text=True,
        encoding="utf-8",
        errors="replace",
    )
    return "ohf-modemd.exe" in proc.stdout.lower()


def assert_no_daemon_process() -> None:
    deadline = time.monotonic() + 10.0
    while time.monotonic() < deadline:
        if not _daemon_image_running():
            return
        time.sleep(0.25)
    raise RuntimeError("ohf-modemd.exe is still running after the parent exited")


def smoke_test_parent_kill_reaps_daemon(app_dir: Path) -> None:
    """Killing the parent must close the daemon stdin pipe so the modem unkeys and exits.

    Uses the UDP loopback backend and does not open a sound device or PTT port.
    """
    helper = textwrap.dedent(
        r"""
        import subprocess
        import sys
        import threading

        daemon, app = sys.argv[1], sys.argv[2]
        proc = subprocess.Popen(
            [
                daemon,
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
            cwd=app,
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.STDOUT,
        )
        ready = threading.Event()

        def drain() -> None:
            assert proc.stdout is not None
            for line in proc.stdout:
                if line.startswith(b"OHF_READY "):
                    ready.set()

        threading.Thread(target=drain, daemon=True).start()
        if not ready.wait(30):
            proc.kill()
            sys.exit(2)
        print(proc.pid, flush=True)
        threading.Event().wait()
        """
    ).strip()
    proc = subprocess.Popen(
        [sys.executable, "-c", helper, str(app_dir / "ohf-modemd.exe"), str(app_dir)],
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
        encoding="utf-8",
        errors="replace",
    )
    assert proc.stdout is not None
    line = ""
    deadline = time.monotonic() + 40.0
    while time.monotonic() < deadline and not line:
        if proc.poll() is not None:
            err = proc.stderr.read() if proc.stderr is not None else ""
            raise RuntimeError(f"parent-kill helper exited early ({proc.returncode}): {err}")
        chunk = proc.stdout.readline()
        if chunk:
            line = chunk.strip()
            break
        time.sleep(0.05)
    if not line.isdigit():
        proc.kill()
        raise RuntimeError(f"parent-kill helper did not report a daemon pid: {line!r}")
    daemon_pid = int(line)
    proc.kill()
    proc.wait(timeout=10)
    deadline = time.monotonic() + 15.0
    while time.monotonic() < deadline:
        probe = subprocess.run(
            ["tasklist", "/FI", f"PID eq {daemon_pid}", "/FO", "CSV", "/NH"],
            capture_output=True,
            text=True,
            encoding="utf-8",
            errors="replace",
        )
        if str(daemon_pid) not in probe.stdout:
            print(f"Daemon pid {daemon_pid} exited after its parent was killed.", flush=True)
            return
        time.sleep(0.25)
    subprocess.run(["taskkill", "/F", "/PID", str(daemon_pid)], check=False)
    raise RuntimeError(f"ohf-modemd pid {daemon_pid} kept running after its parent was killed")


def _free_tcp_port() -> int:
    with socket.socket() as s:
        s.bind(("127.0.0.1", 0))
        return int(s.getsockname()[1])


def _rigctld_answers(port: int) -> str | None:
    try:
        with socket.create_connection(("127.0.0.1", port), timeout=2.0) as s:
            s.sendall(b"f\n")
            return s.recv(256).decode("ascii", "replace").strip() or None
    except OSError:
        return None


def smoke_test_managed_rigctld(app_dir: Path) -> None:
    """--rigctld-managed starts the bundled rigctld and it dies with the daemon, even on a hard kill.

    Uses Hamlib's Dummy rig (model 1) on a free loopback port and the UDP backend: no radio, sound device or COM port.
    """
    print("=== ohf-modemd.exe --rigctld-managed (Hamlib Dummy rig, loopback) ===", flush=True)
    port = _free_tcp_port()
    proc = subprocess.Popen(
        [
            str(app_dir / "ohf-modemd.exe"),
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
            "--ptt",
            "rigctld",
            "--rigctld-managed",
            "--rigctld-model",
            "1",
            "--rigctld-port",
            str(port),
        ],
        cwd=app_dir,
        stdin=subprocess.PIPE,
        stdout=subprocess.PIPE,
        stderr=subprocess.STDOUT,
        text=True,
        encoding="utf-8",
        errors="replace",
    )
    assert proc.stdout is not None
    try:
        deadline = time.monotonic() + 30.0
        for line in LineReader(proc.stdout).lines_until(deadline):
            print(line, end="", flush=True)
            if line.startswith("OHF_READY "):
                break
        answer = _rigctld_answers(port)
        if not answer or not answer.split()[0].isdigit():
            raise RuntimeError(f"managed rigctld on port {port} did not answer a frequency read: {answer!r}")
        print(f"Managed rigctld answered on port {port}: f -> {answer.split()[0]}", flush=True)
    finally:
        # Hard kill: no stdin EOF, no cleanup code. The Job Object must take rigctld down with the daemon.
        subprocess.run(["taskkill", "/F", "/PID", str(proc.pid)], check=False, capture_output=True)
        proc.wait(timeout=15)
    deadline = time.monotonic() + 15.0
    while time.monotonic() < deadline:
        if _rigctld_answers(port) is None:
            print("Managed rigctld exited with the daemon after a hard kill.", flush=True)
            return
        time.sleep(0.25)
    subprocess.run(["taskkill", "/F", "/IM", "rigctld.exe"], check=False)
    raise RuntimeError(f"managed rigctld on port {port} kept running after ohf-modemd was killed")


def _assert_stable_audio_ids(entries: list, source: str) -> None:
    for e in entries:
        api = e.get("hostapi")
        if api and e.get("id") != f"{e.get('name')}, {api}":
            # Allowed only when two devices share name and host API.
            dupes = [x for x in entries if x.get("name") == e.get("name") and x.get("hostapi") == api]
            if len(dupes) < 2 or not str(e.get("id", "")).isdigit():
                raise RuntimeError(f"{source}: device id is not '<name>, <host API>': {e}")


def check_list_audio_api_stable_ids(app_dir: Path) -> None:
    """The GUI's Refresh Devices asks the running daemon's LIST_AUDIO; it must return stable ids too.

    UDP loopback backend: no sound device is opened for streaming, no PTT, no COM port.
    """
    proc = subprocess.Popen(
        [
            str(app_dir / "ohf-modemd.exe"),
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
        cwd=app_dir,
        stdin=subprocess.PIPE,
        stdout=subprocess.PIPE,
        stderr=subprocess.STDOUT,
        text=True,
        encoding="utf-8",
        errors="replace",
    )
    assert proc.stdin is not None and proc.stdout is not None
    try:
        ready = None
        deadline = time.monotonic() + 30.0
        for line in LineReader(proc.stdout).lines_until(deadline):
            if line.startswith("OHF_READY "):
                ready = json.loads(line.split(" ", 1)[1])
                break
        if not ready:
            raise RuntimeError("ohf-modemd did not emit OHF_READY for the LIST_AUDIO check")
        with socket.create_connection(("127.0.0.1", int(ready["api_port"])), timeout=5.0) as sock:
            sock.sendall(b'{"cmd":"LIST_AUDIO"}\n')
            sock.settimeout(10.0)
            buf = b""
            resp = None
            while resp is None:
                chunk = sock.recv(65536)
                if not chunk:
                    break
                buf += chunk
                while b"\n" in buf:
                    raw, buf = buf.split(b"\n", 1)
                    if not raw.strip():
                        continue
                    msg = json.loads(raw)
                    if "inputs" in msg:
                        resp = msg
                        break
        if not resp or not resp.get("ok"):
            raise RuntimeError(f"LIST_AUDIO failed: {resp}")
        _assert_stable_audio_ids(resp.get("inputs", []), "LIST_AUDIO inputs")
        _assert_stable_audio_ids(resp.get("outputs", []), "LIST_AUDIO outputs")
        dev_res = run_checked([str(app_dir / "ohf-modemd.exe"), "--list-devices-json"], cwd=app_dir)
        parsed = json.loads(dev_res.stdout)
        _assert_stable_audio_ids(parsed.get("inputs", []), "--list-devices-json inputs")
        _assert_stable_audio_ids(parsed.get("outputs", []), "--list-devices-json outputs")
        sample = [e.get("id") for e in resp.get("inputs", [])[:3]]
        print(f"LIST_AUDIO and --list-devices-json return stable ids. Sample inputs: {sample}", flush=True)
    finally:
        proc.stdin.close()
        try:
            proc.wait(timeout=15)
        except subprocess.TimeoutExpired:
            proc.kill()


def smoke_test_gui_launch(app_dir: Path) -> None:
    gui = app_dir / "ohf-gui.exe"
    print("=== ohf-gui.exe launch-without-crash & DX12-default check ===", flush=True)
    env = dict(os.environ)
    env.pop("WGPU_BACKEND", None)
    proc = subprocess.Popen(
        [str(gui)],
        cwd=app_dir,
        env=env,
        stdout=subprocess.DEVNULL,
        stderr=subprocess.PIPE,
        text=True,
        encoding="utf-8",
        errors="replace",
    )
    stderr_lines: list[str] = []
    adapter_lines: list[str] = []
    adapter_ready = threading.Event()

    def _drain_stderr() -> None:
        assert proc.stderr is not None
        for line in proc.stderr:
            clean = line.rstrip("\r\n")
            stderr_lines.append(clean)
            if "[ohf-gui] graphics adapter:" in clean:
                adapter_lines.append(clean)
                adapter_ready.set()

    drain = threading.Thread(target=_drain_stderr, daemon=True)
    drain.start()
    try:
        adapter_ready.wait(timeout=10.0)
        time.sleep(2.0)
        rc = proc.poll()
        if rc is None:
            print(f"ohf-gui.exe launched and remained running for 3s (PID={proc.pid}); terminating cleanly.", flush=True)
            proc.terminate()
            try:
                proc.wait(timeout=5)
            except subprocess.TimeoutExpired:
                proc.kill()
                proc.wait(timeout=5)
        else:
            unsigned = rc & 0xFFFFFFFF
            print(f"ohf-gui.exe exited early with code {rc} (0x{unsigned:08X})", flush=True)
            if rc != 0:
                raise RuntimeError(f"ohf-gui.exe exited early with error code {rc} (0x{unsigned:08X})")
    finally:
        if proc.poll() is None:
            proc.kill()
            proc.wait(timeout=5)
        drain.join(timeout=2.0)

    if not adapter_lines:
        tail = "\n".join(stderr_lines[-20:])
        raise RuntimeError(f"ohf-gui.exe did not log a graphics adapter line.\nStderr:\n{tail}")
    print(f"  {adapter_lines[0]}", flush=True)
    if "(Dx12" not in adapter_lines[0]:
        raise RuntimeError(
            f"Expected Windows ohf-gui.exe to default to DX12 (#47), got: {adapter_lines[0]}"
        )


def smoke_test_resource_budgets(app_dir: Path) -> None:
    """Verify bundled ohf-modemd.exe and ohf-gui.exe stay within steady-state CPU and RAM budgets."""
    script = Path(__file__).resolve().parents[2] / "modem" / "tests" / "test_resource_budget.py"
    if not script.is_file():
        raise FileNotFoundError(f"Resource budget test script not found: {script}")
    print("=== CPU & RAM resource-budget check (ohf-modemd.exe + ohf-gui.exe idle & 60 Hz live) ===", flush=True)
    run_checked(
        [
            sys.executable,
            str(script),
            "--mode",
            "all",
            "--daemon-exe",
            str(app_dir / "ohf-modemd.exe"),
            "--gui-exe",
            str(app_dir / "ohf-gui.exe"),
        ],
        cwd=app_dir,
    )


def test_portable_zip(zip_path: Path, bundle_stem: str) -> None:
    temp_root = Path(tempfile.mkdtemp(prefix="ohf-portable-smoke-"))
    try:
        print(f"Extracting {zip_path} -> {temp_root}", flush=True)
        with zipfile.ZipFile(zip_path) as zf:
            zf.extractall(temp_root)
        app_dir = temp_root / bundle_stem
        check_required_files(app_dir)
        assert_license_texts(app_dir)
        spaced = temp_root / "path with spaces"
        shutil.copytree(app_dir, spaced)
        smoke_test_daemon_and_hamlib(spaced, run_supervised=True)
        smoke_test_parent_kill_reaps_daemon(spaced)
        smoke_test_managed_rigctld(spaced)
        smoke_test_gui_launch(spaced)
        smoke_test_resource_budgets(spaced)
        assert_no_daemon_process()
    finally:
        shutil.rmtree(temp_root, ignore_errors=True)


test_portable_zip.__test__ = False  # type: ignore[attr-defined]


def test_installer(setup_exe: Path) -> None:
    install_root = Path(tempfile.mkdtemp(prefix="ohf-install-smoke-"))
    install_dir = install_root / "Program Files"
    try:
        print(f"Running silent per-user install -> {install_dir}", flush=True)
        run_checked(
            [
                str(setup_exe),
                "/VERYSILENT",
                "/SUPPRESSMSGBOXES",
                "/NORESTART",
                f"/DIR={install_dir}",
            ]
        )
        check_required_files(install_dir, extra=("unins000.exe",))
        smoke_test_daemon_and_hamlib(install_dir, run_supervised=False)

        print("Running silent uninstaller...", flush=True)
        run_checked(
            [
                str(install_dir / "unins000.exe"),
                "/VERYSILENT",
                "/SUPPRESSMSGBOXES",
                "/NORESTART",
            ]
        )
        time.sleep(2.0)
        for leftover in ("ohf-gui.exe", "ohf-modemd.exe", "hamlib/rigctld.exe"):
            if (install_dir / leftover).exists():
                raise RuntimeError(f"{leftover} still present after uninstall")
        assert_no_daemon_process()
        print("Silent per-user install, smoke check, and uninstall passed.", flush=True)
    finally:
        shutil.rmtree(install_root, ignore_errors=True)


test_installer.__test__ = False  # type: ignore[attr-defined]


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description="Smoke-test built Windows release artifacts")
    parser.add_argument("--version", required=True, help="Built release version string")
    parser.add_argument("--release-dir", default="dist/windows/release", help="Directory containing release artifacts")
    args = parser.parse_args(argv)

    version = args.version.strip().lstrip("v")
    release_dir = Path(args.release_dir).resolve()
    bundle_stem = f"open-hf-2800-{version}-windows-x64"
    zip_path = release_dir / f"{bundle_stem}-portable.zip"
    setup_exe = release_dir / f"{bundle_stem}-setup.exe"

    if not zip_path.is_file():
        raise FileNotFoundError(f"Portable zip not found: {zip_path}")
    if not setup_exe.is_file():
        raise FileNotFoundError(f"Setup installer not found: {setup_exe}")

    test_portable_zip(zip_path, bundle_stem)
    test_installer(setup_exe)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
