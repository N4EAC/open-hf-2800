# Notes for Gemini — v0.5.0 native core (`ohf-phy` M1, `ohf-l2` M2, `ohf-rig`/`ohf-modemd` M3, packaging M4, link quality, GUI coaching)

Last updated 2026-12-15, merging PRs #68, #73, #74, and #75 for `v0.5.2-beta.4`.

Branches stack in order: `feat/v0.5-ohf-phy` (M1) → `feat/v0.5-ohf-l2` (M2) → `feat/v0.5-ohf-rig-modemd` (M3) → `feat/v0.5-packaging` (M4), all on `main` at v0.4.0-beta.10 (`f05b4ae`). Do new work on `feat/v0.5-packaging`.

## How to build and test

- **Native (Rust):** don't build on this laptop (ghostwheel); it has no cargo. Use the sync-and-build script, which rsyncs `native/` to `random` and runs cargo there:
  - `native/build_on_random.sh test --workspace --release`
  - `native/build_on_random.sh clippy --workspace --all-targets -- -D warnings`
- **`Cargo.lock` after dependency changes:** the sync is one-way, so when you add or change a dependency the lockfile updates on `random` only. Copy it back (`scp random:builds/open-hf-2800/native/Cargo.lock native/`) and check with `native/build_on_random.sh metadata --locked --format-version 1`. CI builds with `--locked` and fails on a stale lockfile.
- **Python:** most tests are plain scripts with an `if __name__ == "__main__":` runner; run them with the project venv, e.g. `.venv/bin/python modem/tests/test_m3_review_hardening.py`. Some files are pytest-style (`import pytest`, fixtures such as `monkeypatch`) and pytest isn't in the venv. Run those the way CI does, in a throwaway environment:
  `PYTHONPATH=modem:bench:sim uv run --no-project --python 3.12 --with numpy==2.5.5 --with pyserial==3.5 --with "zstandard>=0.22" --with "pytest>=8" python -m pytest -q modem/tests/<file>.py`
  That environment also exercises the PyPI `zstandard` fallback, which the venv (Python 3.15, stdlib zstd) never uses. Python tests can't run on `random`, because `build_on_random.sh` syncs only `native/`.
- **Golden vectors** (rerun an exporter only when the Python side changes on purpose):
  - `native/scripts/export_golden_vectors.py` → `native/test_vectors/golden_l1_l2_v2.json` and `rx_fixtures/*.cf32` (L1/L2 wire).
  - `native/scripts/export_busy_golden.py` → `native/test_vectors/busy_replay_golden.json` (BUSY detector). Its signal generator is mirrored line by line in `busy_golden_samples()` in `ohf-modemd/tests/modemd_integration_tests.rs`; change both together.
- **Arch package build on `random`** (it runs Omarchy, with cargo from rustup rather than pacman): copy the tracked files over (`git ls-files > /tmp/f && rsync -a --files-from=/tmp/f ./ random:builds/<dir>/`, then `git init && git add -A && git commit` there), run `packaging/arch/build_arch.py`, and if makepkg stops at "Missing dependencies: cargo", rerun `makepkg -f -d` in the work dir with `PATH="$HOME/.cargo/bin:$PATH"`. `random` has no `dpkg-deb`, so `.deb` builds are only checked in CI and by the layout unit test.
- **Proving a regression test works:** temporarily undo the fix, confirm the new test fails for the expected reason, then restore. Every fix below was checked this way.

## M1 (`ohf-phy`) — done

- The decoder crash on CRC-valid but inconsistent headers is fixed in Rust (`HarqPhyModem::expected_payload_blocks` + check in `decode_harq_baseband`) and in both Python decoders. Tests: `modem::tests::inconsistent_header_is_rejected_without_panic`, `modem/tests/test_header_consistency.py`.
- The six M1 review follow-ups were closed in `621ceaa`.

## M2 (`ohf-l2`) — done

- `3c8e532`: the engine now decodes with Python's settings (250 Hz CFO, 3 turbo passes).
- `a7ba7d4` (Gemini) closed the five review items: bounded decompression, flag-based stale-DISCONNECT interrogation reply (#39), 36 `ohf-l2` tests, workspace clippy clean, `AutoFileReceiver`/heard/out-of-order hardening. Claude re-reviewed and verified each one.
- `9af2aca` closed the re-review follow-ups:
  - senders refuse files over 16 MiB (`MAX_FILE_SIZE_BYTES`, now in `ohf-proto`), and receivers report an oversized header with a `start` + `error` event instead of stalling;
  - truncated zstd frames are rejected on both Python backends;
  - out-of-order chunks dropped by the 1 MiB cap are traced (queued while the lock is held, emitted after).

## M3 (`ohf-rig`, `ohf-modemd`) — review results

**Verified correct:**
- **BUSY detector (`busy.rs`):** matches Python bit for bit. On a 4-minute mixed recording, all 11,250 hops matched on every CSV value, at default settings and with `--sensitivity low --offset 1.5 --band "40m|narrow"`. This is now a committed test (below).
- **PTT watchdog:** same logic and 25 s default as Python, and wraps every soundcard backend.
- **Transmit path:** never keys while aborted, inhibited or closed; always unkeys; playback has a hard deadline.
- **rigctld PTT:** retries PTT-off 3 times; connections have read and write timeouts.
- **API:** all 29 commands match Python, including the unattended and TX Hold guards on `PTT_TEST` / `CALIBRATE_TX`.
- **KISS:** frame size is bounded.
- **Engine additions:** read-only accessors.

**Fixed (Rust and Python where both were affected), with tests:**

1. **SIGTERM left the radio keyed (important).** `ctrlc` was built without its `termination` feature, so on Unix SIGTERM (`kill`, systemd, OS shutdown) killed the daemon immediately: no engine stop, no PTT off, and the watchdog died with the process.
   - The feature is now enabled; SIGTERM, SIGHUP and SIGINT all take the clean shutdown path.
   - The handler is installed before `OHF_READY`, and a failure to install it is logged.
   - Under `nohup`, SIGHUP stays ignored: `ctrlc` replaces every disposition, so `main.rs` restores SIG_IGN when it was set at startup (uses `libc`).
   - Tests: `modemd_sigterm_and_sighup_take_the_clean_shutdown_path`, `modemd_under_nohup_ignores_sighup_but_stops_cleanly_on_sigterm`.
2. **Lenient boolean API fields.** Rust read any non-boolean as the default (`true` for `SET_IGNORE_BUSY`, which turned the busy override on); Python's `bool("false")` is `True`.
   - Both now use one rule: missing/null → default; `true`/`false` or `0`/`1` accepted; anything else is an error. Rust: `parse_opt_bool` + `req_bool!`/`req_opt_bool!`; Python: `_req_bool`.
   - Tests: `api_rejects_non_boolean_flags_instead_of_defaulting` (Rust), `test_m3_review_hardening.py` (Python).
   - Numeric fields are still lenient in Rust (wrong type → default, where Python raises). Nothing found is unsafe today, but new fields should parse strictly.
3. **PTT watchdog robustness (Rust).**
   - `PttWatchdog::new` returns `Result` and fails if its thread can't start, instead of running with no TOT.
   - The timeout callback and the forced unkey run under `catch_unwind`, and the watchdog's locks tolerate poisoning, matching Python's `try/except`.
   - Test: `ptt_watchdog_survives_panicking_callback_and_driver`.
4. **Unbounded line buffers.**
   - API lines are capped at `MAX_API_LINE_BYTES` = 32 MiB (a whole 16 MiB file is sent as one base64 `STREAM_DATA` line, ~22.4 MB).
   - Winlink control lines are capped at `MAX_TNC_CTRL_LINE_BYTES` = 4096.
   - Over the cap: error / `WRONG`, then disconnect.
   - Found while testing and fixed:
     - both API servers rescanned the whole buffer on every read, which made a large file line quadratic (over a minute in Rust); they now scan only new bytes, with 64 KiB reads;
     - Rust Winlink clients were never removed from the broadcast lists on disconnect, which left sockets open (`forget_client`).
   - Tests: `api_and_winlink_ctrl_line_buffers_are_capped` (Rust), `test_m3_review_hardening.py` (Python).
5. **Test coverage.** M3 had 11 tests for ~10,000 lines. Added: the BUSY golden parity test `busy_replay_matches_python_golden` (293 rows, exercising the tonal/peak/wideband branches; a 0.5 dB threshold shift causes 589 mismatches) and the tests listed above.

6. **Strict numeric API parsing in Rust (`api_srv.rs`).**
   - Added `parse_opt_u64`, `parse_opt_u16`, `parse_opt_u8`, `parse_opt_f64` and `req_*!` macros covering every numeric command field (`CONNECT`, `STREAM_OPEN`, `STREAM_DATA`, `STREAM_RESUME`, `DGRAM_TX`, `TX_CANCEL`, `SET_BUSY_SETTINGS`, `SET_TX_EXPIRE`, `GET_HEARD`, `BEACON_TX`, `BEACON_CONFIG`, `SET_FREQ`/`QSY`, `SET_WATERFALL_FPS`, `PTT_TEST`, `SET_TX_GAIN`, `CALIBRATE_TX`).
   - Also prevented a latent bug where `{"cmd":"SET_FREQ","freq_hz":"bad"}` silently cleared the manual dial frequency (`source: "cleared"`, `ok: true`) instead of returning an error, and kept numeric `"freq"` accepted like Python's `parse_freq_input_hz(str(raw_txt))`.
   - Tests: `parse_opt_numeric_helpers_enforce_types_and_ranges`, `handle_cmd_rejects_non_numeric_fields_and_preserves_state` (unit), `api_rejects_non_numeric_fields_instead_of_defaulting` (integration). Verified the test fails when `parse_opt_f64` is reverted to lenient parsing.
7. **Unit tests inside `ohf-rig/src` and `ohf-modemd/src` (+ `SincResampler` phase-drift fix).**
   - Added 8 unit tests in `ohf-modemd/src` (`api_srv.rs`, `kiss.rs`, `winlink.rs`) and 5 unit tests in `ohf-rig/src` (`ptt.rs`, `audio.rs`, `lib.rs`) covering `kiss_decode_stream` edge cases (split chunks, `FESC` at boundaries, `KISS_CMD_RETURN`, oversized frames & incomplete buffer cap), Winlink `exec_cmd` (all commands + narrow-locked `BW2300`/`BW2750` refusal), `parse_rigctld_caps`, CI-V BCD and Kenwood `FA` round-trips, `parse_freq_input_hz`, and `SincResampler`.
   - The new `SincResampler` streaming test caught floating-point phase drift (`2.2e-4` discrepancy between chunked and single-shot resampling across integer-sample boundaries) plus an asymmetric `+ht` endpoint tap; fixed in `ohf-rig/src/audio.rs` with exact integer rational phase tracking (`hist_idx` + `phase_num / fs_out`) and `-ht..=(ht + 1)` window bounds, making streaming bit-identical to single-shot with zero long-session drift.

**Status:** all 169 workspace Rust tests pass on `random` (`--release --locked`); workspace clippy is clean (`--all-targets --locked -- -D warnings`); `Cargo.lock` passes `--locked`. Python: all 7 local suites (`test_phase3.py`, `test_wave1_safety_compliance.py`, `test_wave2_l2_reliability.py`, `test_wave4_l2_v2.py`, `test_header_consistency.py`, `test_m2_review_hardening.py`, `test_m3_review_hardening.py`) pass in the venv.

## M4 (Packaging, Bundling & Cross-Platform Release Pipeline) — done on `feat/v0.5-packaging`

- **Version bump:** `native/Cargo.toml` (`0.5.0-beta.1`), `pyproject.toml` (`0.5.0b1`), `packaging/windows/open-hf-2800.iss`, and synced `native/Cargo.lock` (verified with `--locked`).
- **Runtime packaging hardening:**
  - `ohf-rig/src/rigctld.rs`: added Windows Job Object (`JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`) and Linux `PR_SET_PDEATHSIG(SIGTERM)` so hard-killing `ohf-modemd` automatically reaps managed `rigctld`.
  - `ohf-modemd/src/main.rs`: reads sibling `BUILD-VERSION.txt` (falling back to `CARGO_PKG_VERSION`) and logs `version` + `daemon_core: "native-rust"` in startup events.
  - `ohf-app/src/supervisor.rs` + `diagnostics.rs`: records `daemon_core` (`native-rust (ohf-modemd)` vs `python (ohf-daemon)`) in `ohf-report-*.zip`.
  - `ohf-modemd/src/telemetry_srv.rs` + `modem/tests/test_resource_budget.py`: fixed 6-byte `<HI` `ClientHello` typo in `test_resource_budget.py` (`<HH`) and aligned Rust `sub_reader_loop` with Python's tolerant handling of `MalformedPayload`/`UnknownMsgType` (`telemetry_server_tolerates_non_4b_client_hello_like_python`). Live resource check on compiled `ohf-modemd`: **0.4% avg CPU, 6.9 MiB RSS, 0.0 MiB growth, 181 OHFT frames**.
- **Windows packaging (`packaging/windows/`):** pure-Rust `ohf-gui.exe` + `ohf-modemd.exe` (`+crt-static` verified on both binaries via `dumpbin`) + Hamlib 4.7.2. Dropped PyInstaller, Python runtime, `build_portaudio.py`, `ohf-daemon.spec`, and `ohf_daemon_entry.py`. `[InstallDelete]` in `open-hf-2800.iss` cleans up legacy v0.4.x `ohf-daemon.exe` and `_internal\`. License audit verified 554 external crates with 0 copyleft-only crates (`option-ext` and `serialport` MPL-2.0 sources auto-bundled by `stage_licenses.py`).
- **Linux, Arch/Omarchy, ARM64 & macOS packaging:**
  - `packaging/linux/build_linux.py` + `ohf-modemd.service` + `modemd.env.example` (`.tar.gz`, `.deb`, `.AppImage` on x86_64; `.tar.gz`, `.deb` on ARM64 Pi 4/5).
  - `packaging/arch/PKGBUILD` + `packaging/arch/build_arch.py` (native `.pkg.tar.zst` with `SupplementaryGroups=audio uucp`, `vercmp`-clean `pkgver=0.5.0beta1`).
  - `packaging/macos/build_macos.py` (ad-hoc signed `open-hf-2800.app`, `.dmg`, `.tar.gz`).
- **CI & release workflows:** updated `.github/workflows/ci.yml` (added `libasound2-dev`/`libudev-dev`/`pkg-config`, workspace clippy, `--release` tests, native `ohf-modemd` resource-budget check, and live `modem/tests/test_rust_python_interop.py` UDP interop gate) and replaced `windows-release.yml` with unified 5-target `.github/workflows/release.yml` (`windows-x64`, `linux-x86_64`, `arch-x86_64`, `linux-arm64`, `macos-arm64`).
- **Status at `a161b09` (Gemini):** 170/170 workspace Rust tests pass on `random` (`--release --locked`), clippy clean, 15/15 packaging unit tests pass, live Rust ↔ Python UDP interop passes, live `ohf-modemd` resource budget passes, and all 7 Python suites pass locally.
- **Status after the review fixes:** 171/171 Rust tests and workspace clippy pass on `random`; 17/17 packaging unit tests; the 7 venv suites; the API/Winlink/packaging pytest set on Python 3.12 (118 passed, 1 skipped, 6 runs in a row); Rust ↔ Python interop against the packaged daemon; full Arch `makepkg` on `random`.

### M4 review (Claude, `a161b09`) — results

**Verified correct:** strict numeric API parsing in Rust; the `SincResampler` integer-phase fix (the `ht+1` tap is cut off by the window and every index stays in range); rigctld clean-up on Linux (`PR_SET_PDEATHSIG` fires when the spawning *thread* exits, and both spawning threads live until shutdown) and Windows (job handle not inherited); the Windows bundle (no PyInstaller/PortAudio/`ohf-daemon` left); GUI daemon discovery on every platform; every flag in the systemd unit. 170/170 Rust tests, clippy clean, CI green on all five platforms.

**Fixed (with tests where code changed):**
1. **Windows and GUI docs still told users to run `ohf-daemon`**, which no longer exists in the Windows bundle (the Start Menu "Windows Setup Guide" opens `WINDOWS.md`). `WINDOWS.md`, `docs/16-gui-operator-guide.md` and the README headless section now use `ohf-modemd`; the guide's from-source steps build both binaries, with the Python daemon as an option.
2. **Unconfigured service ran as N0CALL.** `modemd.env` now ships `CALLSIGN=` empty. systemd passes `${CALLSIGN}` as exactly one (empty) argument (checked with `systemd-run --expand-environment`), the daemon exits 2 ("--callsign is required"), and the unit has `RestartPreventExitStatus=2` so it doesn't restart-loop. CI installs each package and checks the empty `CALLSIGN` and exit status 2.
3. **Headless audio.** The service runs as a `DynamicUser` outside the desktop session, so it can't use PipeWire/PulseAudio or `default`; it needs an `hw:`/`plughw:` device that no desktop audio server holds. Documented in `modemd.env` and the README.
4. **`BUILD-VERSION.txt` not found in system packages.** `ohf-modemd` now also reads `<exe dir>/../share/open-hf-2800/BUILD-VERSION.txt`; the `.deb` and Arch packages install it there. Test: `build_version_reads_sibling_then_usr_share_then_falls_back`; also checked on a real Arch package.
5. **Release tag not checked against `native/Cargo.toml`.** Every job's version step now fails a tag build on a mismatch.
6. **Windows static-runtime check passed silently** when `vswhere`/`dumpbin` was missing; it now fails, and checks dumpbin's exit status.
7. **Arch source tarball packed untracked files** (a local run would have included operator data such as `ohf_qso_log.adi`). `build_arch.py` now packs `git ls-files` only (with `safe.directory` for the CI `builder` user). The PKGBUILD builds from `git+…#tag=v<ver>` (VCS sources use `SKIP` by convention, with `git` in `makedepends`); `_srcdir` lets `build_arch.py` swap in its local tarball and real sha256. Tests: `test_source_tarball_contains_tracked_files_only`, render test. A full `makepkg` (including `check()`) passed on `random`.
8. **`.deb` details.** Unit moved to `/usr/lib/systemd/system`; `postinst` reloads systemd and `try-restart`s on upgrade (never enables or starts on a fresh install); `prerm` stops it on removal; `postrm` reloads, and on purge removes the enable symlink; `Depends` adds `libegl1`. Test: `test_deb_tree_layout_and_maintainer_scripts` (stubs `dpkg-deb`).
9. **Python accepted what Rust rejects** (`"30"`, `1.0` for whole-number fields, out-of-range `pwr_dbm`). Python now uses `_req_uint` / `_req_float` / `_req_opt_str` with the same rules and messages as Rust, including that a bad `SET_FREQ` never clears the dial frequency. Test: `test_m3_review_hardening.py` (the same table as the Rust unit test).
10. **Interop test could hang** once a daemon logged ~64 KiB after `OHF_READY`. It now drains both daemons' output and prints the last lines on failure.
11. **Flaky `test_qso_beacon_aprs.py` monitor check** (found while verifying, about 1 run in 3 under load). The engine emits `SPOT_RX` before applying the monitor filter, so a late delivery of the earlier private message after `set_monitor_dgrams(True)` is legitimate. The test now waits for the message it sent.

**Not fixed:** on macOS there is no parent-death signal, so a hard-killed `ohf-modemd` leaves `rigctld` running; the next start reuses it as an external rigctld, so it recovers on its own.

### Open items for M4

1. **On-air and Raspberry Pi checks before tagging** (Jason): one two-rig contact between v0.5 and v0.4 through real soundcards (the cpal + resampler path has never been on air), and one run of the ARM64 `.deb` on a real Pi, including the headless service with an `hw:` device.

## Link quality (`ohf-bench`, ACM, CW notcher, `preview-*` tags) — review results

Reviewed `e05c51f..f11e0e0` (Claude, 2026-12-11): the `ohf-bench` virtual-time harness and scorecard, the `Clock`/`MonoTime` abstraction, ACM changes (hysteresis hold, survival-floor escape, fast QSB EWMA, multipath EVM margin, Doppler cap), robust SACK retry on peer NACK and duplicate DATA, the `G0` hold on narrow delay spread, the CW/carrier notcher, channel telemetry fields, the field-trial capture helper, `preview-*` release tags, and the test-port fix.

**Verified correct:** ACM and engine logic match between Rust and Python line for line; the SACK retry fires at most once per SACK (`retried`); intermediate HARQ NACKs now hold the gear (`rv_used=1`). The `G0` hold on narrow `tau_rms >= 2.25 ms` does not false-trigger: on narrow bursts from 0 to 30 dB, clean channels read 0 ms and a strong 2 ms echo reads about 1.1 ms. The `preview-*` workflow version checks match across jobs, and the updater skips preview tags. The `ohf-bench` crate was then reviewed separately (next section).

**Fixed (with tests):**
1. **The CW notcher broke low-entropy payloads at G3 and above (important).** There is no TX scrambler, so long runs of identical payload bytes put a spectral line in the symbol stream; `suppress_narrowband_qrm` took it for CW and notched the wanted signal. All-`0x00`/`0xFF` payloads, or 600 bytes with the first half zero, failed at G3–G7 even noiseless, while G2 and random data were unaffected; the threshold for a 600-byte G7 burst was 30–40% fixed bytes. Every RV failed the same way (LDPC parity of zero data is zero), so only an ACM drop to G2 recovered; a datagram without an ACK request was lost silently. Stream data is usually compressed first, but datagrams and `compressible=False` streams go on air raw. Fix (Rust `decode_harq_baseband`, Python `HARQPhyModem.decode_harq_baseband`): when the notcher fired, also prepare the un-notched stream. The fast path tries notched then un-notched; the soft-combining path combines each candidate into a copy of the HARQ entry, keeps the first that passes CRC, and otherwise keeps the candidate with the better post-EQ EVM. When the notcher doesn't fire, behaviour is unchanged. Tests: Rust `low_entropy_payloads_decode_despite_cw_notcher_false_trigger` (G3/G4/G7 fast path, plus G7 RV0+RV1 soft path) and `cw_notcher_still_rescues_random_payload_under_strong_carrier`; Python `test_cw_notcher_low_entropy_payload_fallback`. Both regression tests fail with the fallback disabled.
2. **Stale notcher doc comment** described a 256-point FFT, a ±4..±12 collar and a 6.5× threshold; it now matches the code (128 points, ±2..3, 4×) and records the low-entropy caveat (Rust and Python).
3. **`h_profile_db` logged with f32 noise in Rust** (`-1.2000000476837158` vs Python `-1.2`): serde_json stores f32 as `f as f64`. Values are now widened and rounded to 0.1 in f64. Test: `rx_channel_fields_log_h_profile_without_f32_noise`.
4. **Preview packages sorted above the release they preview.** `preview-0.5.0-beta.1-2` mapped to `.deb` `0.5.0~beta.1-2` (Debian revision `2`, above `0.5.0~beta.1`) and Arch `0.5.0.beta.1.2` (above `0.5.0beta1`), so package managers would never upgrade a tester to the real release. Now `0.5.0~beta.1~2` and `0.5.0beta1pre2`; dev-build mapping is unchanged. Tests in `test_packaging_helpers.py`, including real `vercmp`/`dpkg --compare-versions` checks when those tools exist (`vercmp` checked on `random`; `dpkg` runs in CI on Ubuntu).

**Not changed:**
- The header decode also runs through the notcher but has no un-notched retry, because `decode_header_with_combining` mutates the header soft buffer. Header content is high-entropy, and no false trigger was seen in testing.
- The updater compares against `CARGO_PKG_VERSION`, so a preview build reports the same version as the release and is not offered it, exactly like dev builds.
- Python and Rust compute the fast-path `est_noise_var` differently (telemetry only; nothing reads it yet).
- The ACM hysteresis hold ignores a one-gear-lower peer recommendation that comes from the EVM or Doppler caps while the sender's SNR is in band. This is harmless because it only holds on clean RV0 ACKs.

## `ohf-bench` (simulator, capacity rungs, on-air scorecard) — review results

Reviewed the `ohf-bench` crate from `e05c51f..f11e0e0` (Claude, 2026-12-11).

**Verified correct:** Shannon fading capacity, the PPV complex-AWGN formula, Eb/N0, the PRNG, Watterson normalisation and continuous phase, and duplex timing (turnaround, air time, propagation delay). `exact_burst_duration_sec` matches real `encode_harq_burst` durations exactly (G0/N1/G1/G2/G4/G7, 32–1000 B, RV0/RV1). The session-log parser reads the same keys the Rust and Python loggers write. Running one scenario on four threads at once with the same seed does not collide on the temp directory.

**Fixed (with tests; each fails without its fix):**
1. **Header-only bursts counted as decodes.** The engine also fires `on_burst_telemetry` for `HDR_ONLY` bursts (payload CRC failed), and the runner recorded any burst with a header. That inflated `rx_ok_fwd`/`rx_ok_rev` and the RV/gear histograms, and lowered `failed_fwd` and `harq_retry_air_sec`. A new helper, `decoded_burst_rec`, records only bursts whose payload passed CRC. Test: `hdr_only_bursts_are_not_counted_as_decodes`.
2. **`sack_wire_bytes()` was 36 B; a real compact SACK is 32 B** (24-byte header + 8-byte body). The extra 4 bytes spilled into a second codeword, adding 0.16 s per SACK on G2 and 1.2 s on N1 and pushing the Genie-L2 ceiling too low. Test: `sack_wire_bytes_matches_real_compact_sack` (packs a real SACK with `pack_l2_frame` and checks the airtime against the encoder). Adds `ciborium` as a dev-dependency, which needed one new line in `Cargo.lock`.
3. **Grading a single sender log scored the partner's SACKs as the transfer** (3 G4 bursts graded as 11 bps, G2, `completed=true`). `grade_on_air_qso` and `run_digital_twin` now return `Result`. They refuse a receiving-side log that has decoded SACKs but no decoded data (that is, the sender's log, or two logs passed in the wrong order), and a log with no received data at all. Only `DATA`, `DATA_BURST`, `DATA_BURST_PARTIAL`, `DGRAM` and header-only bursts are graded; control frames never are. The CLI prints the reason and exits 2. Doc 18's one-ended section now says to pass the receiving station's bundle. Test: `single_log_grading_refuses_sender_log_and_grades_receiver_log`.
4. **The VOACAP input file always said June 2026.** `PropagationQuery` gains `utc_year_month` (`serde(default)`), filled from the first log timestamp (`ParsedSessionLog.start_utc_year_month`), else the current month. 00 UTC now maps to VOACAP hour 24 instead of 1. Each run gets its own temp directory. Test: `voacap_deck_uses_qso_month_and_midnight_hour`.
5. **Zip entries were read with no size limit.** Bundle entries are now read through `read_text_capped`, which allows 256 MiB for the session log and 4 MiB for `report.json`, so a hostile or corrupt bundle cannot exhaust memory. Test: `oversized_bundle_session_log_is_refused_not_read_whole`.

**Not changed (design choices / nits):**
- On-air grading marks `completed`/`sha256_ok` once any burst decodes, and assumes all target bytes were delivered.
- Magic constants: `loss_acm × 0.65`, `shannon_pep = rx × 1.15`, and the twin's narrow PEP offset `(snr − 7.8) + 6`.
- PPV is averaged per frequency bin, which is debatable for SC-FDE.
- The Watterson tail is truncated before padding.
- Fast-forwarding past busy windows looks only at A's windows.
- `timeout_count` counts long idle gaps as timeouts.
- `max_ticks = 4000` ends a run without saying so.
- The `normal_inv_cdf` doc comment says Acklam, but the code uses Newton iterations.

## GUI coaching (`feat/v0.5-gui-coaching`) — review results

Reviewed `0eaf26f` (sounder header-CRC gate, low-SNR CIR denoising, debiased Doppler coherence, kiwirecorder `--ncomp`) and `03b08ad` (coaching pills, H(f) sparkline, channel-health strip, post-QSO efficiency summary) on top of `main` (Claude, 2026-12-11).

**Verified correct:**
- The debiased coherence is identical in Rust `measure_uw_channel_metrics` and Python `BenchModem`.
- The capacity math moved into `ohf-proto::capacity` byte for byte.
- `rx_channel_seq` and `peer_report_seq` are bumped at the same points in Rust and Python.
- The capture-script changes are sound.
- **TX DRIVE HOT** behaves well on simulated rigs (Rapp PA presets, G3/G5/G7, 14–35 dB). It never fires on a clean linear, Class AB or DPD rig, where the SNR–EVM gap stays at +1 to +2.5 dB, or more only where EVM is already better than −26 dB. It does fire on `OverdrivenAlc` from about 22–26 dB SNR.

**Fixed (with tests; each fails without its fix):**
1. **NARROW IF FILTER fired on ordinary multipath and missed real narrow filters (important).** The old check latched after three bursts in a row with a ≥6 dB edge drop.
   - *False alarms:* a 0.5 ms two-path echo with no filter (close to the ITU "quiet" channel) latched it in every seed. Any echo at a fractional-symbol delay rolls off the band edges of the symbol-rate H(f) whenever it adds in phase with the main path, and those bursts also read as near-zero delay spread.
   - *Misses:* the bench IF model's 2.4/2.2 kHz filters only drop the edge bins 1.5–3 dB, so only 1.8 kHz was caught.
   - *New `IfFilterDetector` (`ohf-app::coaching`), which requires all of the following over a 30-burst window (24 minimum):*
     - the window's *median* delay spread is ≤ 0.05 ms (bursts are not gated one by one, which would keep exactly the filter-like bursts);
     - the linear-power-averaged profile has a flat center (≤ 1.5 dB spread) and monotonic edge roll-off: one edge ≥ 2.0 dB, or both ≥ 1.2 dB;
     - each edge counted rolls off (≥ 0.8 dB) on ≥ 75 % of the window's bursts individually;
     - it clears when both edges slope < 0.9 dB, and resets on a QSY of 500 Hz or more.
   - *Validation (bench, G4, 10/15/25 dB):* it fires for 2.6, 2.4, 2.2 and 1.8 kHz and for 2.4 kHz shifted 200 Hz. It is silent with no filter, 3.0 kHz, 2.8 kHz and 2.8 kHz shifted 300 Hz (one borderline seed at 15 dB), and across 54 two-path runs of 90 bursts (0.1–1 ms, 0.05–1 Hz). Known miss: a 2.4 kHz filter combined with a 0.5 ms echo.
   - *Tests:* `ohf-bench/tests/coaching_detector_tests.rs`, end to end through the real decoder (`ohf-app` is now an `ohf-bench` dev-dependency, one new `Cargo.lock` line). They fail with the old-style settings. Also the `ohf-app` unit tests `narrow_if_filter_latches_on_window_average_and_resets_on_qsy` and `narrow_if_filter_ignores_intermittent_multipath_bowls`.
2. **G0 width parity.** *Corrected 2026-12-12:* this item was wrong as first committed. Rust `GearId::is_wide()` treats G0 as **narrow** (400-baud waveform), so the original Python G1–G7 list was right. `link_engine.gear_is_wide` now returns True for G1–G7 only. Test: `test_coaching_status_fields_match_rust`.
3. **Python `_status_change_key` ignored the coaching counters**, so new readings waited up to 2 s for the periodic resend. It now includes `rx_channel_seq` and `peer_report_seq` (same test).
4. **Health strip said "Fast Doppler (gear capped)" from 2.0 Hz**, but ACM only caps when coherence < 0.935 (about 2.2 Hz), in wide mode, at SNR ≥ 8 dB. It now says "(gear capped)" only under those conditions, and plain "Fast Doppler" otherwise. The narrow sparkline tooltip now says 400 Hz. Test: `channel_health_explains_acm_hold_reasons`.
5. **Session efficiency summary:**
   - it was seeded with the last SNR heard before the session; now it uses only readings that are new in a snapshot;
   - `completed` was true for any ended session; now there are `ended`, `completed` (false for `timeout`/`aborted`) and `end_reason`, and a lost link reads "(link lost)";
   - the GUI's Last/Live label uses `ended`.
   - Test: `session_summary_ignores_pre_session_snr_and_flags_link_loss`.

**Not changed:** the session's elapsed time includes any period the GUI lost contact with the daemon (the QSO was still running). The TX-drive check excludes G0, as before.

## Skywave ACM fixes (`9b8c724`, `feat/v0.5-skywave-acm-fixes`) — review results

Reviewed by Claude on 2026-12-12: the N1 bridge on the wide ladder, the asymmetric SACK gear upgrade, the DATA post-SACK yield, and caller/responder retry separation.

**Verified:**
- Rust and Python match.
- On the new `asymmetric_skywave_qrp_to_beam` scenario, the parent engine reaches 17 bps and does not finish; `9b8c724` reaches 23 bps and passes; with the fixes below it reaches 26 bps.
- The core and stress scorecards are bit-identical before and after. Note that they never reach G0/N1 or several losses in a row, so they don't test these paths.

**Fixed (with tests):**
1. **Loss cascade.** Inserting N1 into the ladder made one lost burst at G2 drop to narrow N1, because the cascade counted ladder positions. The cascade (`AcmController::loss_rungs` / `ACMController._loss_rungs`) now skips N1 on the wide ladder, so it is exactly as before N1 was added (G2→G1→G0, G4→G2→G1→G0). A loss at N1 drops to G0, and N1 is entered only on SNR or the peer's recommendation. Tests: the `acm.rs` ladder test and `test_loss_cascade_skips_n1_bridge`.
2. **Asymmetric SACK upgrade on stale data.** The upgrade now requires an outbound SNR report from the peer within `SACK_UPGRADE_MAX_REPORT_AGE_SEC` (120 s). After a duplicate shows a faster SACK was lost, it stays off until a newer report arrives. Before, every new frame tried G1 again. Tests: the engine skywave test and the Python test, sections 2c.
3. **SACK feedback that matched no in-flight frame skipped the 7.8 dB correction.** A report on one of our G0/N1 SACKs now goes onto the wide ACM scale, and it also counts as an outbound report. Tests: Rust skywave test, and Python 2d (fails without the fix).
4. **N1 thresholds on the wide ladder** are now the narrow ladder's N1 values minus 7.8 dB: min −2.8, upshift −1.3 (were −3.5 / −2.0).
5. **Mixed versions.** An older peer ignores a wide-session `rec_gear` of N1 and holds its gear. Stations now set `FLAG_WIDE_N1_BRIDGE` on CONNECT and CONN_ACK. This reuses the FIN bit, which nothing reads on those frames, because a meta entry would push both frames into a longer G1 burst (+0.3 s each). Peers that don't set it get G0 instead of N1. Tests: the `l2_engine_tests` handshake, the Rust and Python rec-gear checks, and `test_connect_handshake_advertises_wide_n1_bridge`.
6. `test_skywave_acm_fixes.py` now runs in CI.

**Not changed:** with the default 4 s ACK timeout, the responder retries 1.2–2.0 s after the caller. That is shorter than a G0 (7.9 s) or N1 (2.7 s) burst, so collision avoidance still depends on the busy detector catching the caller's retry.

## v0.5.1 cross-platform updater (`feat/v0.5.1-cross-platform-updater`) — review results

Reviewed `0e73c14` (one-click updater for Linux AppImage/.deb/Arch/tarball and macOS `.app`) and `c2bc44c` (right-edge clipping fix) against `main` (Claude, 2026-12-12). Fixes are in `7675172`.

**Fixed (with tests where the code allows):**
1. **.deb/Arch upgrades closed the app and never reopened it (important).** The relaunch path came from `std::env::current_exe()` *after* `pkexec apt-get/pacman` had run. On Linux that reads `/proc/self/exe`, which becomes `/usr/bin/ohf-gui (deleted)` once the package manager replaces the file, so the spawn failed, `let _ = cmd.spawn()` hid the error, and `Relaunching` still closed the window. The path is now resolved before `before_replace()`, passed through `strip_deleted_exe_suffix`, and a failed relaunch is returned as an error. Test: `strips_deleted_suffix_from_replaced_exe_path`.
2. **Verified packages were staged in shared `/tmp` before a root install (important, security).** `temp_dir()/open-hf-2800-update` is shared on Linux, so another local user could pre-create it and swap the `.deb`/`.pkg.tar.zst` between the SHA-256 check and `pkexec`. New `default_update_stage_root()`: `$XDG_CACHE_HOME/open-hf-2800/updates` (falling back to `~/.cache`), `~/Library/Caches/open-hf-2800/updates` on macOS, `%TEMP%` on Windows (already per-user). On Unix both levels must be plain directories (not symlinks) and are chmodded to 0700; chmod fails for a non-owner, which doubles as the ownership check.
3. **`detect_install_kind()` spawned `pacman` and `dpkg-query` every frame (important).** It is called from the Setup tab and the update modal on every repaint, and for binaries under `/usr` or `/opt` it now probes the package managers; `dpkg-query -S` scans every package's file list. The result is now cached in a `OnceLock` (`detect_install_kind_uncached` holds the old body). Don't call it from a hot path without that cache.
4. **A canceled or failed apply left the modem stopped (important).** `before_replace()` (save config + `stop_or_disconnect`) runs before `pkexec`, so dismissing the polkit prompt took the station off air with no notice. `install_available_update` now records whether the modem was connected or connecting when `before_replace` ran, and calls `start_or_connect()` again on any result other than `Relaunching`. Also, `replace_dir_tree_atomic` was not atomic: it renamed files one at a time, so a failure partway left a mix of versions. It now stages every file first and renames only when all staged cleanly; a staging failure removes the temp files and leaves the install unchanged. Test: `tree_replace_leaves_install_unchanged_when_staging_fails`.
5. **Linux relaunch raced the old process (important).** AppImage, tarball and package installs spawned the new `ohf-gui` immediately, while the old one was still running and about to save config on close and release audio/serial/PTT handles. Windows (Inno `/relaunch`) and macOS (helper waits on the pid) already waited. Linux now uses `spawn_relaunch_after_exit`, which runs `RELAUNCH_AFTER_EXIT_SCRIPT` under `/bin/sh`: it polls `kill -0 <pid>` for up to 30 s, then `exec`s the new binary with the forwarded `--profile` args. Test: `relaunch_helper_waits_for_parent_then_execs_program` (it reaps its stand-in process on a thread, because an unreaped zombie still answers `kill -0`).
6. **macOS relaunch dropped `--profile`.** `MACOS_SWAP_HELPER_SCRIPT` now does `shift 4` and passes any remaining args with `open -a "$target_app" --args "$@"`; the Rust side appends `forward_profile_args()`.

7. **Misleading `pkexec` exit-127 message.** `describe_pkexec_failure` now distinguishes exit `126` (administrator authorization canceled) from `127` (no polkit authentication agent running, e.g. Hyprland/Omarchy without `hyprpolkitagent`). Test: `pkexec_failure_distinguishes_cancel_from_missing_agent`.
8. **Fallback checksum filenames ignored `arch`.** `InstallKind::fallback_checksums_filename()` now derives `SHA256SUMS-arch-aarch64.txt` / `SHA256SUMS-arch-x86_64.txt` for `LinuxArchPkg` and `SHA256SUMS-macos-arm64.txt` / `SHA256SUMS-macos-x86_64.txt` for `MacOsAppBundle`. Test: `fallback_checksums_filename_tracks_architecture`.
9. **macOS CI timing flake in `ptt_watchdog_survives_panicking_callback_and_driver`.** Replaced fixed `400 ms` / `450 ms` sleeps in `ohf-rig/tests/rig_and_busy_tests.rs` with bounded polling (`wait_for_watchdog_trip`, 20 ms interval, 3 s deadline).

**Status after the fixes:** workspace clippy clean on `random` (`--all-targets --locked -- -D warnings`); all workspace tests pass on `random` (`--release --locked`). Both shell helpers were also run by hand with `sh` (the macOS one with `OHF_UPDATER_SKIP_RELAUNCH=1`). No updater flow has been exercised end to end on a real install yet.

**Not fixed (open items):**
1. **End-to-end checks before tagging v0.5.1** (Jason): one real update on each install kind — AppImage, `.deb` (x86_64 and a Pi), Arch package, Linux tarball, macOS `.app` — from the previous beta, confirming the app relaunches on the same profile and the modem comes back.

**Patterns to keep for future updater work:**
- Never trust `current_exe()` after something may have replaced the binary; resolve paths first.
- Anything a root process will read must come from a directory only the user can write.
- Any apply step that runs after `before_replace()` must either relaunch or put the modem back.
- Relaunch only after the old process has exited.

## `ohf-tui` terminal UI (PR #51, `feat/v0.5.1-ohf-tui`) — review results

Reviewed `238aa65` (Claude, 2026-12-13) against Gemini's focus list: terminal and signal lifecycle, config and CLI semantics, slash commands and keyboard UX, and the parity contract plus 5-platform packaging. Fixes are in `5039588` (blocking) and `dea5720` (minor).

**Verified correct:**
- `TerminalGuard` restores raw mode and the alternate screen on normal exit and on early `?` returns. SIGTERM/SIGHUP (via `ctrlc`'s `termination` feature) stop the loop cleanly, and Ctrl+C arrives as a key in raw mode and quits.
- Command-line editing is UTF-8 safe (`prev_char_boundary` / `next_char_boundary`); `/file`, `/qsy`, `/cq` and `/diag` slice only after ASCII command names.
- `/qsy` absolute, band and `+/-` offset parsing; `parse_qsy_input_hz` moved into `ohf-app` unchanged.
- Packaging: AppImage `AppRun --tui`, the Inno shortcut (`ohf-tui.exe --local`), macOS `codesign --deep` (covers the extra binary in `Contents/MacOS`), and .deb/Arch contents with CI `--help` checks.
- The heard list (`BTreeMap`) iterates in the same order in `ui.rs` and `app.rs`, so the selected row is the station Enter connects to.

**Fixed — blocking (`5039588`, with tests):**
1. **Quitting the TUI shut down the remote daemon (important).** `AppController::drop` → `stop_or_disconnect()` sent `ControlCmd::Shutdown` on any connection. `ohf-modemd` honours SHUTDOWN in every mode, and the systemd unit only restarts on failure, so pressing `q` in an SSH session to a headless Pi took the station off air. Setup save/reconnect and in-app updates did the same. `stop_or_disconnect` now sends SHUTDOWN only when this client supervises the daemon; a remote attach just closes the connection. This also changes `ohf-gui` in Remote mode. Test: `remote_attach_never_sends_shutdown_on_reconnect_or_exit`.
2. **CLI attach overrides were written into the shared profile (important).** Without `--local`, `apply_to_config` forces Remote and the default host/ports, and Setup save wrote that to the `client.toml` that `ohf-gui` shares, so the GUI next started in Remote mode against 127.0.0.1. `main` now records `ConnSettings` as loaded from disk; Setup save writes those back unless the operator changed that field on the Setup tab (`ConnEdits`), then restores the live session values for the reconnect. Test: `save_keeps_profile_attach_settings_unless_edited_in_setup`.
3. **Updating from the TUI relaunched the GUI, or a TUI that could not get the terminal back (important).** The relaunch paths were GUI-only (AppImage without `--tui`, `app_dir/ohf-gui`, `open -a`, Inno `/relaunch=1` → `ohf-gui.exe`), and on .deb/Arch the detached helper started `ohf-tui` as a background job after the shell had taken the terminal back. New `AppController::set_update_relaunch(bool)` (default `true`) is passed to `apply_verified_update(.., relaunch, ..)`. With `false` the update applies, nothing restarts (no relaunch helper, no `/relaunch=1`, `OHF_UPDATER_SKIP_RELAUNCH=1` for the macOS swap helper), and the detail says to start the program again. `ohf-tui` turns it off, exits on `update_restart_requested`, and prints the detail after restoring the terminal. Tests: `tarball_update_without_relaunch_applies_and_asks_user_to_restart`, `inno_args_add_relaunch_only_when_requested`.
4. **Newest chat/log lines hidden when earlier lines wrapped (important).** Scroll limits counted logical lines while the paragraphs wrap. `scroll_top_for_bottom_offset` now uses `Paragraph::line_count` (ratatui feature `unstable-rendered-line-info`; no `Cargo.lock` change). Test: `newest_chat_message_stays_visible_when_long_messages_wrap`.

**Fixed — minor (`dea5720`, with tests):**
5. **One keystroke could key PTT, install an update or drop a link.** On the Setup tab, `t` and `u` (when an update is available) now need a second press within 3 s (`CONFIRM_WINDOW`), and so does `s` / Ctrl+S while a link is up. Any other key cancels. Test: `radio_affecting_setup_keys_need_a_second_press`.
6. **Diagnostics export held the `AppState` and daemon-log locks during the zip write.** `ohf-app` now splits it into `capture_diagnostics_snapshot` (under the locks) and `write_diagnostics_bundle` (no locks); `export_diagnostics_bundle_to` combines the two, so `ohf-gui` behaves as before. The TUI uses `commands::export_diagnostics_unlocked`. The write still runs on the TUI's input thread, but telemetry threads no longer stall behind it. Covered by the existing `diagnostics_bundle_packs_json_logs_and_wavs`.
7. **A background-thread panic left the TUI drawing into a restored terminal.** The panic hook now restores the terminal only for a panic on the main (UI) thread. No automated test.
8. **Input line.** The cursor uses display width (emoji/CJK count 2 columns), the line scrolls horizontally to keep the cursor visible (`input_view`), and unbound Ctrl/Alt chords (Ctrl+W, Ctrl+U) no longer type their letter in Command or Setup-edit mode. Tests: `input_view_tracks_display_width_and_scrolls_to_the_cursor`, `unbound_ctrl_and_alt_chords_do_not_type_letters`.
9. **CQ without a callsign.** `/cq`, `/autocq start` and the Rapid QSO `c`/`a` keys refuse to transmit while the callsign is blank or the `N0CALL` placeholder. The `c`/`a` keys previously dropped error outcomes; they now show them. Test: `cq_and_autocq_refuse_to_transmit_without_a_callsign`.
10. **Flaky test found while verifying.** In `tui_attaches_remotely_receives_status_and_ohft_and_dispatches_commands` (from `238aa65`), the fake daemon stopped reading at ABORT. `set_freq_hz` and `abort_link` send from different threads, so ABORT sometimes arrived first and SET_FREQ was never read (about 1 run in 8). The fake now reads until it has seen both; 25 runs in a row passed.

**Status after the fixes:** workspace clippy clean on `random` (`--all-targets --locked -- -D warnings`); 251/251 workspace tests pass on `random` (`--release --locked`). Fixes 1, 4, 5, 8 (Ctrl chords) and 9 were each checked by undoing the fix and confirming the test fails. Only Linux was built; the Windows and macOS parts of fix 3 are checked by CI only.

**Open items:**
1. **Update relaunch on Windows from the TUI:** with `/relaunch=1` dropped, the installer runs silently after the TUI exits. Check on a real install that `/CLOSEAPPLICATIONS` doesn't stall on a console window, and that the printed message appears before the terminal closes when launched from the Start Menu shortcut.
2. **`render()` still holds the state and daemon-log locks for each draw.** That is short, but with large chat histories, consider snapshotting the few fields each tab needs.
3. **End-to-end checks before tagging** (Jason): `ohf-tui` over SSH against the Pi's systemd service (attach, chat, `/qsy`, quit; the service must keep running), and `ohf-tui --local` on Windows from the Start Menu shortcut.

**Patterns to keep for future frontend work:**
- A client may only shut down a daemon it spawned.
- Session-only CLI overrides must never reach a saved profile.
- Anything that restarts the program must know which frontend it is restarting, and a terminal program can't be relaunched by a detached helper.
- Scroll limits must count rendered (wrapped) rows.
- Single keys that transmit, install or drop a link need a confirmation.

## v0.5.1 telemetry & docs (PR #55, `feat/v0.5.1-telemetry-and-docs`) — review results

Reviewed `efafe70` (Claude, 2026-12-13) against Gemini's focus list: FLRIG `rig.get_xcvr` probing, the telemetry schema and Python parity, the diagnostics `cat_rig_name` fallback, and the v0.5.1 / v0.5.2 docs split. All fixes are in `0248756`.

**Verified correct:** `tx_check_report` only logs valid wide-gear reports, with the same bounds as `TxQualityMonitor::record`; the `f64` rounding of `best_evm_db` (via `f32`) gives one decimal; the scorecard `rig_model` fallback; the roadmap's v0.5.1 / v0.5.2 split.

**Fixed:**
1. **TUI docs listed commands that don't exist (important).** `docs/16` and `docs/08` documented `/qsl`, `/report`, `/gear`, `/slot` and `/override`; README/WINDOWS said `/update install`. The list now matches `ohf-tui/src/commands.rs` (`/update-install`, `/diag`, `/busy`, `/ignore-busy`, `/tx-gain`, `/tx-expire`, `/cancel`, `/clear-heard`, `/ptt-test`, ...). When you change slash commands, update docs/16 §5a from the `match` arms.
2. **Setup `u` was documented as "Calibrate TX".** It installs an available update. The text now also says `s` asks for confirmation only while a link is up.
3. **CI-V map.** 0x8E is the IC-7850/7851 and 0x96 the IC-R8600 (was 0x96 → IC-7850/7851). Please re-check the rest of the table against Icom's or Hamlib's defaults if you have a better source.
4. **Rig identity reported with CAT down.** CI-V and Kenwood names come from settings, so a radio that was off still got labelled (default 0x94 → "IC-7300"), and diagnostics auto-filled `rig_model` with it. `CatPoller::status` (Rust and Python) now returns `cat_rig_*` only while CAT is live, and diagnostics auto-fill only from a live link. Tests: `flrig_rig_name_retries_failed_probes_and_follows_reconnects` (end), `diagnostics_bundle_falls_back_to_cat_rig_name_and_exports_tx_check` (CAT-down half).
5. **`startup` `cat_rig_*` was always null** (logged before the first CAT poll). Removed from `startup`; `tx_check_*` and `shutdown` carry it, and the docs say so.
6. **FLRIG probe.** One failed `get_vfo` cleared the name (logs flapped to null) and a timed-out `get_xcvr` was never retried. Now any answer, even a fault, settles the probe; Err is retried up to `FLRIG_XCVR_MAX_TRIES` (3) per connection; a `get_vfo` failure only re-arms the probe. Tests: `flrig_xcvr_reply_parsing_rejects_faults_numbers_and_non_strings`, `flrig_rig_name_retries_failed_probes_and_follows_reconnects`.
7. **Python parity.** Python now has the FLRIG `get_xcvr` probe, `civ_addr_rig_name` / `CivPtt.rig_info`, `narrow_only` in `startup`, and the shutdown summary fields (`cli.shutdown_summary`). Rust `dial_freq_hz` in `tx_check_*`/`shutdown` is now an integer like Python's. Tests: `test_flrig_rig_name_probe_civ_names_and_cat_gating`, `test_shutdown_summary_matches_modemd_fields`.

**Status:** workspace clippy clean and 258/258 workspace tests on `random`; the seven Python suites from the ground rules plus `test_tx_check.py` pass locally. Fixes 4 and 6 were checked by undoing them and confirming their tests fail.

**Open items:** check the rig names on real hardware (FLRIG with a Yaesu, CI-V IC-7300/IC-705, rigctld) in a beta report; consider a one-time `cat_identified` event if analysis needs the rig before the first `tx_check_report`.

## v0.5.2 bandplan profiles (`feat/v0.5.2-bandplan-profiles`) — review results

Reviewed the uncommitted working tree on `feat/v0.5.2-bandplan-profiles` (base `8854037`; Claude, 2026-12-13). Fixes are in the same working tree. Commit `profiles/`, `ohf-proto/src/bandplan.rs` and `ohf-app/src/profiles_sync.rs` with it: the build reads `profiles/*.toml` at compile time.

**Fixed:**
1. **Image transfers blocked on US data frequencies (important).** `req_mode` sent `StreamId::Image` to `EmissionMode::Image`, and the us-fcc data segments list only `data` (legal), so every image burst at e.g. 14.115 MHz was refused. The old Rust and the Python code never mode-checked image. `segment_allows_mode` now lets a data segment carry image. Test: `us_image_stream_allowed_in_data_segments_like_python`.
2. **API file read (important, security).** `SET_PROFILE {"profile_id": "/any/path"}` went through `resolve_profile_arg`, which loads paths, and the TOML parse error echoed the file's contents back to the client. The API now uses the new `resolve_profile_id`, which accepts only valid slugs through the registry. Paths stay limited to the `--profile` CLI flag. Tests: `api_set_profile_narrow_only_and_enforce_bandplan` (path cases), `three_tier_precedence_and_validation`.
3. **Unattended limits could be lifted at runtime (important, safety).** `set_profile` swapped the profile on an `--unattended` daemon, and `unrestricted` marks every segment `unattended = "wide"` (an inline profile could also set `unattended_vhf_above_hz = 1`). `set_profile` now refuses any profile different from the active one while unattended. Re-pushing the identical startup profile, as the GUI does on connect, still works. Test: `unattended_engine_refuses_live_profile_change`.
4. **Modem failed to start with an unknown saved profile (important).** modemd exits 2 on an unresolvable `--profile`, while the app silently showed us-fcc. `SupervisedDaemon::spawn` now passes the ID the app actually resolves (`with_resolvable_profile`) and logs a note. Test: `daemon_gets_resolvable_profile_when_saved_one_is_missing_or_invalid`.
5. **Offline `/narrow on` became a hard lock (important).** With no modem, `set_narrow_only_live` wrote `config.narrow_only` (Setup's permanent option), which the next start passes as `--narrow-only`, i.e. `narrow_locked`. It also claimed "saved" without saving. Offline, it now changes nothing and says so. Test: `offline_narrow_toggle_does_not_become_setup_narrow_lock`.
6. **Stale verified profile shadowed a newer built-in (important).** `load_tier_dir` now skips a Verified profile whose `revision` is older than the built-in one (with a load warning). Custom still always wins. Test: `three_tier_precedence_and_validation` (stale-copy part).
7. **Profile sync.** It replaced the live registry with one loaded before the sync, so a custom profile saved meanwhile was lost, and it never re-pushed an updated active profile to the daemon. The new `AppState::apply_profile_sync_outcome` reloads the live registry and returns the active profile to push (`push_profile_blocking`). Test: `profile_sync_reloads_live_registry_and_pushes_updated_active_profile`.
8. **Explicit `--id-interval-sec` overwritten by profile switches.** The engine now remembers whether the interval came from the profile (`id_interval_from_profile`, the 540 s default) and only then follows the new profile. Added `OpenHFLinkEngine::id_interval_sec()`. Test: `explicit_id_interval_survives_live_profile_switch`.
9. **Python parity.** The supervisor passes `--profile` to whichever daemon it launches, so the Python daemon would have died on an unknown argument. Python now:
   - accepts `--profile` and `--enforce-bandplan`, and warns that it enforces only us-fcc;
   - reports `profile_id`/`profile_name`/`enforce_bandplan`/`bandplan_advisory` in `get_status`;
   - logs `profile_id`/`profile_revision`/`enforce_bandplan` in `startup`, and `profile_id`/`enforce_bandplan` in `shutdown`.

   Tests: `test_profile_flags_and_fields_match_modemd`, `test_link_status_reports_profile_keys` (in `test_tx_check.py`).

**Deliberate Rust/Python difference (documented):** regional profiles, the profile control commands (`SET_PROFILE`, `SET_ENFORCE_BANDPLAN`, `SET_NARROW_ONLY`), bandplan advisories and `--enforce-bandplan` are Rust-only. The Python reference keeps the hard-coded US Part 97 rules, which match `profiles/us-fcc.toml`, and always reports `us-fcc`.

**Status:** workspace clippy clean; 274/274 workspace tests on `random`. The seven Python suites from the ground rules and `test_tx_check.py` pass locally. Every Rust fix was checked by undoing it and confirming its test fails. `test_rust_python_interop.py` needs a locally built `ohf-modemd`, so it runs in CI only.

**Open items (closed by Gemini):**
- **`suggest_for_callsign` comment:** replaced the misleading "digit after 1-letter prefix" comment with the actual rule (ITU allocates `K`/`N`/`W`, `G`/`M`, `F`, `I` blocks wholesale; longest-prefix match lets 2-letter prefixes outscore them) and added `WA7XYZ`/`GB2RS`/`GM4ABC` checks in `callsign_prefix_suggestions_pick_expected_profiles`.
- **Verified sync SHA-256 scope:** documented in `profiles/README.md`, `profiles_sync.rs`, and the GUI tooltip that SHA-256 against `profiles/manifest.json` from the same `main` branch guards against download corruption/truncation while authenticity relies on GitHub HTTPS + repository write controls rather than an offline detached signature.
- **Custom profile overwrite protection on import:** `ProfileRegistry::import_local_file` and `AppController::import_profile_file` now take `overwrite: bool` and return `BandplanError::AlreadyExists(id)` when `custom/<id>.toml` already exists and `overwrite == false`. `/profile import [--force] <path.toml>` refuses overwrite without `--force` (documented in `docs/16` §5a alongside `/profile` and `/narrow`), and `ohf-gui` pops an explicit Overwrite/Cancel confirmation dialog. Tests in `three_tier_precedence_and_validation` and `profile_and_narrow_slash_commands_drive_regional_qsy`.

## v0.5.2 roundtable, shared-channel MAC & bulletins (`feat/v0.5.2-roundtable-mac`) — review results

Reviewed the uncommitted working tree on `feat/v0.5.2-roundtable-mac` (base `f90ffa5`; Claude, 2026-12-13). Fixes are in the same working tree. Commit the new `ohf-l2/src/mac.rs` and `ohf-l2/src/bulletin.rs` with it.

**Fixed:**
1. **Fills from a third station never completed the bulletin (important).** Receivers filed `hdr`/`blk` frames under the frame's `src`, and blocks carried no author, so a fill rebroadcast by a station holding a completed copy went into a separate, header-less entry under the helper's callsign. `hdr` and `blk` now carry an optional `orig` (the author; validated as a non-broadcast callsign, otherwise ignored), and receivers file them under `orig`, falling back to `src` when it is absent. Test: `fill_rebroadcast_by_third_station_completes_authors_bulletin`.
2. **Bulletin/relay CBOR flooded the Rapid QSO feed; group chat shown twice (important).** `AppState`'s `DgramRx` handler pushed every datagram into `qso_feed` and every Chat datagram into the main chat. Bulletin (13) and Relay (14) frames are now skipped there (they surface through `BULLETIN_RX` / `TALKGROUP_RX`), and Chat sent to a `#` group stays out of the main chat (it is in the Roundtable feed). Test: `bulletin_and_relay_frames_stay_out_of_qso_feed_and_group_chat_is_not_duplicated`.
3. **Rate-limited auto-relays were dropped (important).** A relay maturing within `RELAY_MIN_INTERVAL_SEC` (8 s) of the previous one was discarded silently. It is now re-queued for `last_auto_relay + 8 s` with a trace; another station's relay still cancels it. The backlog is capped at `MAX_PENDING_AUTO_RELAYS` (32, oldest dropped with a trace). Test: `rate_limited_auto_relay_is_deferred_not_dropped` (uses `SimClock` on the relay station).
4. **`--talkgroup` crashed the Python daemon (important).** The supervisor passes `--talkgroup` for `default_talkgroups`. `cli.py` now accepts `--talkgroup` (repeatable) and `--relay`, warns that they are Rust-only, and refuses `--relay --unattended` with exit code 2, like `ohf-modemd`. Test: `test_roundtable_flags_accepted_like_modemd` (`test_tx_check.py`).
5. **Bulletins keyed by the 16-bit bid alone (important).** `bid` is a CRC-16, so this station's own bulletin and a cached copy of someone else's could collide: one overwrote the other, and fill requests (whose `orig` was ignored) could be answered with the wrong blocks. `BulletinManager` now keys both maps by `(orig, bid)`; fill requests match on both. `collect_fills` / `send_bulletin_fills` / `BULLETIN_SEND_FILLS` take an optional `orig`; without it the bid must be unambiguous, otherwise the call fails and names the candidates. The GUI passes the bulletin's `orig`; the TUI's `/bulletin fill` passes it when only one known bulletin has that bid. Test: `same_bid_from_two_originators_is_kept_apart`.
6. **A failed assembly could never be retried (nit).** Decompression, size or SHA failures set `completed = true` permanently. They now discard the received blocks, keep the header, leave the bulletin incomplete, and say so in the `error` event, so Request Fills / Rebroadcast All can deliver a clean set. Test: `failed_assembly_discards_blocks_and_stays_retryable`.
7. **Stream IDs 13/14 missing from Python and undocumented (nit).** Python `StreamID` now has `BULLETIN = 13` and `RELAY = 14` (registered for wire compatibility, marked Rust-only), and `docs/06` marks both rows "Rust `ohf-modemd` only". Test: `test_stream_ids_match_rust_registry` compares the whole Rust `StreamId` enum with Python.
8. **`/bulletin req` sent to a hard-coded `#PNWNET` (nit).** With no DST it now uses the bulletin's own destination (`AppState::bulletin_dst`) and errors if that is unknown, matching the GUI. Test: `bulletin_req_defaults_to_the_bulletins_own_destination`.
9. **Bulletin files read whole before the size check (nit).** The new `read_bulletin_file` checks the file size first and caps the read at 64 KiB + 1, so a large file picked by mistake no longer stalls the UI. Test: `bulletin_file_size_is_checked_before_reading` (Unix).

**Deliberate Rust/Python difference (documented):** `#TALKGROUP` roundtable, 1-hop relay (stream 14), multicast bulletins (stream 13), NAV/CSMA and the related control commands (`JOIN_TALKGROUP`, `LEAVE_TALKGROUP`, `SET_RELAY`, `RELAY_LAST`, `BULLETIN_*`) are Rust-only. The Python reference registers both stream IDs and accepts `--talkgroup`/`--relay` (ignored, with a warning) so the GUI supervisor can launch it.

**Status:** workspace clippy clean (including `ohf-gui`); 294/294 workspace tests on `random`. The seven Python suites from the ground rules and `test_tx_check.py` pass locally. Every fix was checked by undoing it and confirming its test fails. `test_rust_python_interop.py` needs a locally built `ohf-modemd`, so it runs in CI only.

**Open items (notes & follow-ups closed by Gemini):**
- **`orig` on `hdr`/`blk` is a wire change.** Receivers without it still work (they fall back to `src`), but older builds of this branch ignore it. Fine before release; do not drop it later.
- **Anyone can claim any `orig`.** Relay envelopes and bulletin frames are not authenticated, as is normal on amateur radio. The SHA-256 check covers the content, not who sent it.
- **Closed — `default_talkgroups` Setup control (GUI + TUI parity):** added shared `ohf_app::config::parse_default_talkgroups_input` / `format_default_talkgroups` (up to 8 normalized `#GROUP` names, rejecting reserved broadcast calls and invalid chars) and wired **Auto-Join Talkgroups** into both `ohf-gui` Setup and `ohf-tui` Tab 4 (`SetupField::DefaultTalkgroups`). Tests: `default_talkgroups_parse_normalizes_dedups_and_rejects_invalid`, `setup_tab_edits_and_validates_fields`.
- **Closed — Unattended multicast bulletin TX:** `send_bulletin` and `request_bulletin_fills` are now hard-refused in `--unattended` mode (incrementing `regulatory_blocks`), matching `send_bulletin_fills` and 1-hop relay so all multicast bulletin TX is attended-only while passive bulletin RX remains enabled; GUI disables the corresponding buttons when unattended. Tests: `flamp_bulletin_multicast_dropped_block_fill_and_sha256_verify`, `roundtable_and_bulletin_api_commands_enforce_strict_types_and_unattended_guards`.

## v0.5.2 coordinated CAT QSY (`feat/v0.5.2-coordinated-qsy`) — review results

Reviewed `ec604cc` (unattended bulletin guard, Auto-Join Talkgroups) plus the uncommitted `QSY_REQ` `0x0B` / `QSY_ACK` `0x0C` work and the new `ohf-l2/src/qsy.rs`. Nine findings, all fixed, each with a regression test that fails with its fix undone:

1. **A session that ended mid-probe left the rig on the target frequency (important).** `service_qsy_timers` (link not CONNECTED) and `reset_session_state_locked` set `qsy_state = Idle` without retuning, and emitted no event, so a GUI approval prompt also stayed up. Now the interrupted state is parked in `qsy_aborted`; `finish_aborted_qsy` rolls a Probing rig back to `old_freq_hz` and emits `rolled_back` (or `cancelled` for the earlier phases) with reason `session_ended`. The narrow/wide mode is left to the disconnect path. Test: `qsy_session_drop_while_probing_rolls_the_rig_back`.
2. **`TuningAfterAccept` had no timeout (important).** If the responder's accept was dropped (TX hold, `/cancel all`, `clear_tx_queue`, a refused TX), the engine stayed non-idle for the rest of the session and all data TX stopped, because the scheduler is gated on `qsy_state.is_idle()`. The state now carries a `deadline` (`QSY_ACCEPT_TX_TIMEOUT_SEC` = 20 s); on expiry the queued accept is removed and `failed` is emitted. Test: `qsy_accept_that_never_goes_on_air_does_not_freeze_the_session`.
3. **QSY qids collided across directions (important).** Both engines allocate qids from 1, and `handle_qsy_req` deduped against `qsy_state.qid()` and `last_committed_qsy_qid`, which mixed our own qids with the peer's. After A's qid 1 committed, B's first proposal (also qid 1) was silently dropped. Now dedupe uses `QsyState::responder_qid()` and `last_committed_qsy: Option<(QsyRole, u16)>`, so only peer-originated qids count. Test: `qsy_qids_from_each_side_do_not_collide_and_commit_guard_clears`.
4. **The responder could commit while the initiator rolled back (important).** The responder committed on the initiator's first `confirm`; if every reply was lost, the initiator rolled back alone and the stations split. Changes:
   - New `QsyAckStage::Commit` (`"commit"`). The initiator sends it when it commits, and answers a repeated `confirm` for a committed qid with it.
   - After committing on `confirm`, the responder keeps a `QsyCommitGuard`. It re-probes with `confirm` (LBT-gated, up to twice) and clears the guard on `commit` or on session traffic from the initiator.
   - If the guard reaches `fallback_sec` without either, the responder also rolls back, with reason "peer did not confirm commit on target frequency".
   - Residual risk (two-generals): if the initiator commits but every `commit` it sends is lost, the responder still rolls back alone. It now takes three or more consecutive losses rather than one.
   - Test: `qsy_responder_rolls_back_when_initiator_never_hears_its_confirm`. The qid test above also checks that a successful QSY does not roll back after the guard window.
5. **Commit evidence included frames sent regardless of QSY state (important, hardening).** Any peer frame except QSY/DISCONNECT committed a probe, including `ID_FRAME` and `CONNECT`/`CONN_ACK`/`CONN_BUSY`. These are now excluded by `is_qsy_commit_evidence`. The review's buffered-old-frequency-audio scenario turned out not to occur: the responder retunes right after its accept goes out, so nothing it sends after the accept is on the old frequency. Test: `qsy_commit_evidence_excludes_id_and_connect_setup_frames`.
6. **Setup QSY policy changes never reached the running daemon (important).** `AppController::set_qsy_config_live` had no callers. TUI Tab 4 (toggle and auto-bands edit) and GUI Setup (checkbox and auto-bands field, pushed via `pending_qsy_cfg_push` after the state lock is released) now call it. It sends `SET_QSY_CONFIG` when a modem is attached (remote-attach included) and only updates the config when offline, without the "Modem is offline" error. Tests: `qsy_setup_policy_is_pushed_to_an_attached_daemon` (ohf-app) and `setup_tab_edits_and_validates_fields` (ohf-tui). Both use the new `ohf_app::testkit::FakeDaemon` with `AppController::attach_connection_for_test`.
7. **The GUI had no way to confirm an advisory QSY (important, parity).** The confirm modal opened only for cross-band targets, so same-band targets with a bandplan advisory (including the +/-5 kHz buttons) hit a dead-end error. Changes:
   - New `OpenHFLinkEngine::propose_qsy_detailed` returns `QsyProposeError { message, needs_confirm }`. `propose_qsy` still returns `String`.
   - `QSY_PROPOSE` replies include `"needs_confirm"`.
   - `AppController::propose_qsy` turns a confirmable refusal into `AppState::pending_qsy_confirm` (`PendingQsyConfirm`). The GUI shows the confirm modal and resends with the original narrow/fallback and `confirmed = true`; the TUI notice points to `/qsy-peer … --confirm`.
   - Tests: `qsy_propose_reports_which_refusals_only_need_confirmation` (ohf-l2) and `qsy_proposal_needing_confirmation_raises_a_confirm_prompt_not_a_dead_end` (ohf-app).
8. **Cancelling a proposal did not tell the peer (important).** `cancel_qsy` in Proposing/TuningAfterAccept now queues `QSY_ACK(reject, reason="cancelled")`. A responder that receives a reject for its own `responder_qid()` drops its prompt or queued accept (emitting `cancelled`, `peer_cancelled`), or rolls back if it is already probing. Test: `qsy_cancel_by_initiator_clears_the_peers_approval_prompt`.
9. **Two band tables disagreed on 60m (nit).** The engine used 5.0–5.5 MHz and `ohf_app::freq_to_band` used 5.25–5.45 MHz. Both now call `ohf_proto::amateur_band_for_freq_hz`, the ADIF 3.1.4 table (60m 5.06–5.45 MHz, 4m 70–71 MHz). Tests: `adif_band_edges` (ohf-proto), and extended `band_classification_and_auto_bands_validation` and `adif_band_covers_160m_through_6m_including_60m_channels`.
10. **Follow-up (Gemini): `QsyCommitGuard` back-to-back QSY race & GUI modal `reason`.** `propose_qsy_inner` now refuses a new proposal while `qsy_guard` is still armed (preventing an expiring guard from rolling back mid-second-QSY), `handle_qsy_req` clears `qsy_guard` upon receiving a fresh peer `QSY_REQ`, and `ohf-gui`'s confirm modal stores `PendingQsyConfirm` directly so `reason` is preserved on resend. Test: `qsy_commit_guard_blocks_concurrent_propose_and_clears_on_fresh_peer_req`. Operator docs in `docs/16-gui-operator-guide.md` and `README.md` updated for all v0.5.2 features.
11. **Full v0.5.2 independent audit follow-ups (2 Critical, 11 Important, 8 Minor — all fixed with regression tests):**
    - `regulatory.rs`: moved `mode_enforcement = "legal"` check ahead of `max_bw_hz == 0` keep-out `continue` so US 17m/12m phone-only and IBP data-only splits can never be bypassed; set `auto_beacon = false` on `28.1995–28.2005 MHz` in `profiles/us-fcc.toml` (+ refreshed `profiles/manifest.json`); added 256 KiB / cardinality caps in `bandplan.rs` and `--max-filesize` in `updater.rs`. Tests: `keepout_segment_still_enforces_legal_mode_restrictions_and_10m_beacon_floor`, `profile_parser_enforces_size_and_cardinality_bounds`.
    - `ohf-l2` (`engine.rs`, `qsy.rs`): included `"QSY_REQ" | "QSY_ACK"` in `transmit_wire`'s `--unattended` interrogation-reply allowlist; blocked live `SET_QSY_CONFIG` mutations in `--unattended` mode; fixed TOCTOU lock-gap races in `cancel_qsy`, `maybe_complete_qsy_tune_after_accept`, and `TuneInitiator`; evaluated Wide QSY checks at 1500 Hz, reset `session_carrier_hz` when widening, and rechunked `in_flight` when narrowing; added UK `4m` (`70.0–71.0 MHz`) QSY support; capped `pending_auto_relays` on initial RX enqueue and pre-validated `send_bulletin_fills`. Tests: `qsy_unattended_narrow_interrogation_responder_completes_qsy_and_blocks_live_config_mutation`, `qsy_wide_from_narrow_slot_evaluates_1500hz_carrier_and_accepts_uk_4m`.
    - `ohf-app` / `ohf-gui` / `ohf-tui` / docs: cleared stale QSY modals and transient HUD fields on disconnect/cancel/session-drop; kept `#TALKGROUP` chat out of `qso_feed`; removed hardcoded `"#PNWNET"` `Request Fills` fallback; added `Open` button on completed GUI bulletins; sanitized `qsy_auto_bands` on daemon launch; fixed stale `Tab 3` parity strings (`Tab 4`), TUI Help `/profile` & `/narrow`, `/qsy-peer 80m n`, `"+5 kHz"` `.trim()`, same-frame `pending_qsy_cfg_push`, and background profile-import UI wakeup; fixed Stream ID `12` (`KISS`) in `docs/06`, `1–6` tabs & v0.5.2 flags in `docs/08`, exact UI labels in `docs/16`, `WINDOWS.md`, and `modemd.env.example`. Test: `disconnect_and_state_drop_clear_stale_qsy_modals_and_sanitize_auto_bands`.

**Final review pass (Claude, through `dce3430`).** Gemini's QSY guard follow-up, the TOCTOU tune/cancel fixes, the regulatory reordering, the profile bounds, the unattended QSY handling, 4m, the frontend cleanup, the TUI tab renumbering (code and docs) and the UK 60m bandlets (all 11 match Ofcom) checked out. The RSGB 2026 plan was not checked line by line (no source document available). Two findings, both fixed:

12. **A wide QSY rollback moved a narrow session off its audio slot (important).** Item 11 made widening reset `session_carrier_hz` to 1500 Hz (in `apply_qsy_narrow_locked` and in `set_narrow_only(false)`), and nothing restored it. A narrow session on the 600 Hz slot that tried a wide QSY and rolled back came back narrow at 1500 Hz. On UK 60m 5357 kHz that RF is outside Bandlet G, so every TX was legal-blocked; elsewhere it could land on another shared-channel QSO's slot. The `set_narrow_only` reset also changed only the local side. Fix: the resets are removed, so the narrow slot survives a wide excursion. Wide TX already runs at 1500 Hz (`transmit_wire`) and the wide QSY checks already use 1500 Hz (`probe_carrier_hz`). The one wide evaluation that read the stored carrier, the status `bandplan_advisory`, now uses 1500 Hz when not narrow. Test: `wide_qsy_rollback_and_narrow_toggle_keep_the_narrow_carrier_slot`. Note: the responder's `session_carrier_hz` comes from the slot it decoded at CONNECT, so the two sides can differ; the test compares each side with its own pre-QSY value.
13. **`us-fcc.toml` changed without a revision bump (nit).** Item 11 edited the file (28.200 MHz beacon floor) and its manifest SHA but kept revision 2026-12-13, which `main` had already published with different bytes. Sync and the registry compare revisions only, so a station that synced the old copy would keep it. Fix: revision 2026-12-14 in the `.toml` and the manifest. New test `changed_profiles_bump_their_published_revision` (ohf-proto) checks the manifest against `PUBLISHED_PROFILE_REVISIONS`, the revisions already on `main`; add each new revision to that table once it merges. `profiles/README.md` now says to bump the revision when changing a profile.

**Rust-only difference (documented here as the ground rules require):** coordinated QSY (`QSY_REQ`/`QSY_ACK`, including the new `commit` stage) exists only in `ohf-modemd`. Python `FrameType` registers `0x0B`/`0x0C` for wire compatibility, and `cli.py` accepts and warns on `--auto-bands` / `--no-qsy-auto-same-band`. A Python peer ignores QSY frames, so a Rust initiator's proposal simply times out after 12 s.

**Status:**
- Workspace: 322 passed, 0 failed, 1 ignored on `random` after the final pass; clippy clean (`--all-targets -D warnings`, ohf-gui included).
- Python: the seven ground-rule suites and `test_tx_check.py` pass.
- Every fix was checked by undoing it and confirming its test fails.
- Nothing was tested in the real GUI or over RF.

**Open items:**
- The two-generals residual in item 4.
- The new `"commit"` stage is a wire change that older builds of this branch reject as malformed. That is fine before release.

## Issue #62 shared-radio interlock (`fix/v0.5.2-shared-radio-interlock`) — review results

Reviewed Gemini's uncommitted fix for KG9NI's field report (ID sent after the link was down; a peer repeating DATA after an abort). Kept as designed: periodic ID only while CONNECTING/CONNECTED (idle DGRAMs and beacons already count as explicit IDs, so the 10-minute rule still holds); the silent-cycle HARQ cap with a jump to the survival gear; the DISCONNECTING hold until the EOT ID is sent after a peer DISCONNECT; the `CWID ON/OFF` TNC command; ABORT on control-socket hangup. Six findings, five fixed with regression tests (each checked by undoing its fix):

1. **The new Winlink test failed every time (important).** The shim writes `OK` before running the deferred `engine.connect()`, so the test saw `Idle`. The test now waits for the link to leave Idle.
2. **Timeouts skipped the end-of-communication ID (important, § 97.119(a)).** `finish_disconnect_to_idle_locked` clears the ID debt, so a dead-peer timeout never identified after un-ID'd session DATA. New `queue_eot_id_locked` / `end_session_after_eot_locked` (Rust) and `_queue_eot_id_locked` / `_end_session_after_eot_locked` (Python) send the owed CW ID or EOT `ID_FRAME` and hold DISCONNECTING until it goes out, is dropped or expires. The peer-DISCONNECT path now uses the same helper; both watchdogs (HARQ and busy-channel) use it. The CW ID uses the `peer_disconnect` reason so it waits for a clear channel (15 s TTL). Tests: `dead_peer_timeout_caps_retries_and_jumps_to_g0_issue_62` (Rust) and `test_dead_peer_timeout_caps_retries_and_jumps_to_g0` (Python) now also require exactly one EOT ID and a DISCONNECTING phase. `test_wave1_safety_compliance` part 3 now expects DISCONNECTING while the channel stays busy, then IDLE once it clears.
   - **Decided (Jason, 2026-12-14): ABORT stays silent.** ABORT, including the control-socket-hangup ABORT, ends immediately with no EOT ID and clears the ID debt, as KG9NI asked: the host is handing the shared radio to another modem. Do not add an EOT ID to ABORT.
3. **LISTEN OFF silently paused much more than inbound calls (important).** It now also gates auto-beacons, datagram SACKs, auto-relays and stale-session DISCONNECT replies. That stays, as the shared-radio interlock, but: the flag is reset to ON when the last TNC control client disconnects (Rust and Python shims); `LinkStatus.accept_inbound_connects` (serde default `true`) reports it; GUI and TUI headers show a `LISTEN OFF` badge. Tests: steps 5 of `winlink_ctrl_hangup_aborts_session_and_cwid_command_wires_engine_issue_62` and of the Python shim test, and `header_shows_listen_off_while_a_tnc_client_has_paused_the_modem` (ohf-tui). The GUI pill has no automated test.
4. **A Pat hangup could abort a session Pat did not own (nit).** Writing to the data socket no longer marks a session Winlink-owned, and an inbound session counts only if the client had LISTEN on. Test: step 4 of both shim tests.
5. **`--max-link-timeouts 1` dropped without trying the survival gear (nit).** The `at_survival_floor` guard is back (Rust and Python); the final-cycle jump to the floor means it costs at most one extra cycle. Tests: `dead_peer_with_one_link_timeout_still_tries_the_survival_floor` (Rust and Python).
6. **Missing Python tests (withdrawn).** The review missed the untracked `modem/tests/test_issue62_shared_radio.py`. It was extended for items 2, 4 and 5.

**Status:** workspace 329 passed, 0 failed, 1 ignored on `random`; clippy clean; all Python suites pass, including `test_issue62_shared_radio.py`. Not tested on the air or with real Pat/linbpq.

### Second pass (Gemini) and Claude's review of it

Gemini's second pass (uncommitted, no notes left here — please add a short entry for each future pass) kept the design and added, in Rust and Python:
- `purge_session_control_tx_locked` / `_purge_session_control_tx_locked`: every session teardown drops session-bound control frames, `ends_disconnect` frames, periodic `ID_FRAME`s (`is_periodic_id`) and any non-manual CW ID, so nothing keys PTT after IDLE.
- `disconnect()` is a no-op while DISCONNECTING (no duplicate DISCONNECT). A second Disconnect no longer forces IDLE; teardown is bounded by `DISCONNECT_MAX_HOLD_SEC` (30 s) and the CW TTL, and ABORT is the immediate way out.
- `PendingCwId.ends_disconnect` (Python: 5th tuple element) replaces the reason-string checks; a manual CW ID that overwrites a disconnect CW ID inherits it so teardown never wedges.
- The EOT `ID_FRAME` of a remote-originated session is flagged `is_interrogation_reply`, so it may go out under § 97.221(c)(2) in unattended mode.
- Inbound CONNECT: the regulatory check now runs before the DISCONNECTING EOT state is cleared, so a rejected unattended call no longer wipes it.
- `set_accept_inbound_connects` pushes a status update when it changes. **Rust/Python difference:** Rust also clears queued auto-relays on LISTEN OFF; Python has no auto-relay, so there is nothing to clear.
- Winlink shims: CONNECT with an invalid callsign returns `WRONG`; `tnc_action_mu` / `_tnc_action_lock` serialize LISTEN, CONNECT and hangup teardown; `tx_pending` makes a CONNECT timeout emit CANCELPENDING even through DISCONNECTING.
- `next_timer_deadline()` reports `cw.expires` once the CW ID is ready, so the bench runner does not spin on a busy channel.

Claude's review found three issues, all fixed with regression tests (each checked by undoing its fix):
1. **A TNC hangup during DISCONNECTING aborted the teardown (important).** Pat/linbpq sending DISCONNECT and then closing the socket while the DISCONNECT (or EOT ID) waited for a clear channel triggered the hangup ABORT: the peer was never told (it kept repeating DATA, #62 symptom 2) and the station skipped its end-of-communication ID. The hangup ABORT now applies only while CONNECTING/CONNECTED; a disconnect already under way finishes. This is not an exception to the silent-ABORT decision above: it is a DISCONNECT the host asked for. Tests: step 8 of `winlink_ctrl_hangup_aborts_session_and_cwid_command_wires_engine_issue_62` and the matching step in the Python shim test.
2. **`connect()` silently took over a live session (pre-existing).** It never checked the link state, so a Pat CONNECT (or a second GUI/API CONNECT) while CONNECTING/CONNECTED replaced the session with no DISCONNECT to the old peer. `connect()` now returns `EngineError::Busy` (Python raises `LinkBusyError`, a `RuntimeError`) unless IDLE or DISCONNECTING; the API servers return it as `ok: false`. Both Winlink shims answer `WRONG` and only claim session ownership after `connect()` succeeds. Tests: step 6b of the Rust shim test and the matching Python step.
3. **This entry was missing (nit).**

## Issue #63 — Linux PipeWire / WirePlumber device selection & persistent TX stream (`feat/v0.5.2-pipewire-audio`)

Implemented on `feat/v0.5.2-pipewire-audio` off `main` (`45f2692`):
- **Linux PipeWire discovery & direct per-stream routing (`ohf-rig/src/pipewire.rs`, `ohf-rig/src/audio.rs`):**
  - When ALSA exposes `"pipewire"`, `probe_audio_devices()` queries live PipeWire endpoints via `pw-dump` (with `pactl -f json` fallback and bounded timeouts; silently skipped on headless ALSA-only hosts) and prepends `Audio/Source` / `Audio/Source/Virtual` / `Audio/Duplex` inputs and `Audio/Sink` / `Audio/Duplex` outputs with `hostapi: Some("PipeWire")` and `index: None` (avoiding legacy numeric index collisions).
  - Unique WirePlumber `node.description` names get reboot-safe IDs `"<description>, PipeWire"` (resolved dynamically to the current `node.name` at open so identical PCM290x USB codecs whose `.2` suffix swaps across reboots still follow WirePlumber's port-pinned names); duplicate un-renamed descriptions fall back to `"pipewire:<node.name>"` with `[<node.name>]` label disambiguation in `ohf-app/src/audio_select.rs`.
  - Direct per-stream routing uses `alsa = "0.9"` (already in `Cargo.lock`, zero new shared libs or env-var mutation) opening `pipewire:NODE="<escaped node.name>"`. Because `pipewire-alsa` silently falls back to the default sink on an unknown `NODE`, `resolve_pipewire_selector()` validates targets against live PipeWire nodes and returns `DeviceNotFound` when missing or ambiguous.
- **Persistent TX output stream (`ohf-rig/src/audio.rs`):**
  - `SoundcardRigBackend::open()` now keeps a persistent `out_stream_thread` open until `close()` across both `cpal` (Windows, macOS, Linux ALSA) and Linux `alsa` PipeWire targets, driven by `TxOutputShared` (atomic fast-path idle zeros for `f32`/`i16`/`u16`, seamless one-shot bursts, continuous `CALIBRATE_TX` with live gain ramp, instant abort-to-silence, and automatic stream reopen on error). Keeps `ohf-modemd`'s Playback slider persistently visible in `pavucontrol` while idle without triggering VOX.
- **TUI parity (`ohf-tui/src/app.rs`, `ohf-tui/src/ui.rs`):** Setup `AudioIn`/`AudioOut` now display `ohf_app::audio_select::audio_selection_text()` and cycle `Default` + `stable_id_in()` matching `ohf-gui`.
- **Rust-only note:** PipeWire node enumeration and persistent TX output stream apply to native `ohf-rig` / `ohf-modemd`; the Python reference daemon (`sounddevice`) is unchanged.
- **Verification:** workspace tests (`--release --locked`) and clippy (`--all-targets --locked -D warnings`) pass on `random`; live `ohf-modemd` verified on `ghostwheel` (PipeWire + WirePlumber + `pactl`): `--list-audio-json` prepends PipeWire nodes, idle daemon holds persistent Playback (`HDMI1`, non-default sink) + Recording streams in `pactl`, SIGTERM exits cleanly in ~400 ms, and missing PipeWire nodes fail with `DeviceNotFound`.

## Issue #67 — VarAC VARA-HF TNC compatibility (`feat/v0.5.2-varac-tnc-support`)

Implemented in both Rust (`ohf-modemd`, `ohf-app`) and Python (`winlink_shim.py`, `cli.py`) off `main` (`915d574`):
- **Default advertised VARA HF version bumped from `4.8.0` to `4.9.3`** (`DEFAULT_TNC_VARA_VERSION = "4.9.3"`, satisfying VarAC's `>= 4.8.8` gate), with an optional override via `--tnc-vara-version` (CLI) and `tnc_vara_version` (`client.toml`, passed by `supervisor.rs` when `winlink_enabled` and non-empty). `format_vara_version_reply()` strips CR/LF and control characters to prevent TNC line injection.
- **`CQFRAME <Source> [<BW>]` TX & RX wired over `StreamId::RawCq` (`0`):**
  - TX validates `<Source>` (2–15 ASCII callsign chars including VarAC `-B`/`-N`/`/` suffixes) and `<BW>` (`500`/`2300`/`2750`, defaulting to `bw_mode` if omitted), rejects `CQFRAME` while `CONNECTING`/`CONNECTED`, and queues a broadcast `"CQ"` datagram carrying `"CQFRAME <SRC> <BW>"` (inheriting LBT BUSY, regulatory checks, TX Hold, and TOT).
  - RX chains `on_dgram_rx_meta` in `WinlinkTncShim`, validates `"CQFRAME <SRC> <BW>"`, filters self-echo, and emits `SN <snr>` + `CQFRAME <SRC> <BW>` on port `:8300` while `listen_enabled && IDLE` (suppressed on `LISTEN OFF` or while connected).
- **Tests:** `winlink::tests::vara_version_override_and_cqframe_tx_rx_over_air_issue_67`, `supervisor::tests::tnc_vara_version_flag_omitted_when_blank_and_passed_when_set`, and `modem/tests/test_issue67_varac_tnc.py`.

Claude's review (2026-12-15) found one issue, fixed in Rust and Python with regression tests (each checked by undoing its fix):
- **The CQFRAME source callsign was trusted on both ends (important).** TX accepted any valid-looking `<Source>`, so the modem broadcast a CQ in another station's name under its own header; RX reported the callsign written in the payload without comparing it with the frame's sender. A mismatch (VarAC set to `NT7S` while the modem runs as `NT7S-1` is fine, but VarAC set to another call is not) produced CQs nobody could answer. New `cq_base_call()` (Rust and Python) drops `-SSID`/`-B`/`-N` and `/` prefixes or suffixes (`VE3/W1AW/P` -> `W1AW`). TX now answers `WRONG` unless the base call of `<Source>` matches the station's own callsign (`local_callsign()`, which MYCALL sets); RX drops a CQFRAME whose base call differs from the frame's `src`. MYCALL aliases with a different base call are not accepted as CQFRAME sources. Tests: the CQFRAME asserts in the Rust command-table test, the spoofed-CQ step in `vara_version_override_and_cqframe_tx_rx_over_air_issue_67`, and the matching steps in `test_issue67_varac_tnc.py`.


## Issue #69 — Live 4-Slot 500 Hz RX (`SET_NARROW_SLOTS`) & Setup Mode Options (`fix/v0.5.2-live-narrow-slots`)

Implemented on `fix/v0.5.2-live-narrow-slots` off `main` (`915d574`) in both Rust and Python:
- **Live multi-slot RX reconfiguration (`ohf-rig/src/detector.rs`, `ohf-rig/src/audio.rs`, `ohf-l2/src/backend.rs`, `ohf-l2/src/engine.rs`, `modem/open_hf_l2/rig_io.py`, `modem/open_hf_l2/link_engine.py`):**
  - Added `MultiSlotBurstDetector::set_narrow_slots()` (Rust & Python) to rebuild the narrowband slot detectors live (`scan_interval_sec`: `0.25 s` single-carrier, `0.35 s` multi-slot; sanitized to `250..=2800 Hz`, max 8 unique slots) while leaving `ChannelBusyDetector`'s learned adaptive noise floor and sensitivity intact.
  - Added `L2RigBackend::set_narrow_slots_hz()` (`SoundcardRigBackend` and `SimRigBackend` implement it, updating `burst_active_flag` atomically under the detector lock; `UdpAudioBackend` leaves the default `None` because it only demodulates single-carrier 1500 Hz bursts). Aligned `L2RigBackend::get_narrow_slots_hz()` default to `Vec::new()` (matching `SoundcardRigBackend` and Python's `BaseRigBackend`).
  - Python `SoundDeviceBackend` and `PipeWireBackend` now always use `MultiSlotBurstDetector` (even when starting with empty slots) with a `_slots_lock` so live slot switching works symmetrically in Python.
- **Control API (`ohf-proto/src/control.rs`, `ohf-modemd/src/api_srv.rs`, `modem/open_hf_l2/api_server.py`):**
  - Added `ControlCmd::SetNarrowSlots` / `"SET_NARROW_SLOTS"` accepting `enabled: bool` (default 4 slots `[600, 1150, 1700, 2250]` or `[]`) or explicit `slots_hz: [f64]` with strict type/range/conflict validation in both Rust and Python.
  - Added `narrow_slots_hz` to `status_change_fingerprint` (Rust) and `_status_change_key` (Python) and broadcast `LINK_STATUS` immediately on `SET_NARROW_SLOTS` and `SET_MONITOR`.
- **Frontend (`ohf-app/src/state.rs`, `ohf-gui/src/ui.rs`, `ohf-gui/src/rf_deck.rs`, `ohf-tui/src/app.rs`):**
  - Added `AppController::set_narrow_slots_live()`, `set_monitor_dgrams_live()`, `set_cw_id_live()`, and `set_narrow_only_setup()` using the serialized `persist_settings_fields` + `LIVE_SETTINGS_LOCK` pattern (matching `set_busy_settings_live` / `set_tx_expire_live`).
  - GUI Setup Mode Options checkboxes (`4-Slot 500 Hz RX`, `Monitor All QSOs`, `CW ID`, `500 Hz Narrow Only`) and TUI Setup toggles (`NarrowSlotsEnabled`, `CwIdEnabled`, `NarrowOnly`) now apply live to the running daemon and persist to `client.toml`, with mismatch hints if an older daemon or `--narrow-only` lock refuses live updates.
  - Fixed `slots_active` in GUI Rapid QSO and RF Deck to reflect actual `!ls.narrow_slots_hz.is_empty()` (instead of conflating `ls.narrow_only` with 4-slot RX), fixed `rf_deck.rs` `narrow_only` to track live `ls.narrow_only` and draw subtle S1–S4 guides whenever 4-Slot RX is active, and distinguished "off in Setup" (with a 1-click `Enable 4-Slot RX` button) vs "enabled in Setup but inactive on the running modem" on Rapid QSO.
- **Tests:** Rust `set_narrow_slots_rebuilds_detectors_while_preserving_busy_baseline` (`ohf-rig`), `set_narrow_slots_updates_status_fingerprint_and_enforces_strict_types` (`ohf-modemd`), `narrow_slots_and_mode_options_push_live_and_persist_to_profile` (`ohf-app`); Python `test_set_narrow_slots_live_and_strict_validation` (`test_m3_review_hardening.py`).

Claude's review (2026-12-15) found five issues, fixed with regression tests (each checked by undoing its fix):
- **Python `UdpAudioBackend` never started receiving (important).** The new slot methods were pasted into the middle of `__init__`, so `_rx_thread` was created and started inside `set_narrow_slots_hz`, after its `return`. The start is back at the end of `__init__`.
- **Changing slots mid-QSO could make the link deaf (important).** A session on an off-center slot (`session_carrier_hz` such as 600 Hz) is only heard by that slot's detector. `set_narrow_slots_hz` (Rust engine and Python `link_engine.py`) now refuses, while the link is not IDLE, any slot list that drops a session carrier more than 50 Hz off 1500 Hz; the API returns `ok: false` with the error and the GUI/TUI show their "did not apply" notice. A 1500 Hz session is always covered by the single-carrier detector, so disabling slots then is allowed.
- **Python UDP backend claimed live slot support (parity nit).** It accepted `SET_NARROW_SLOTS` but still listened at 1500 Hz only; it now uses the base class (`[]` / `None`), like Rust's `UdpAudioBackend`.
- **Reported slots could disagree with the detector (nit).** `SoundcardRigBackend` wrote its slot copy after releasing the detector lock, so two concurrent `SET_NARROW_SLOTS` could finish out of order. New `apply_narrow_slots()` in `ohf-rig/src/audio.rs` writes the copy while the detector lock is held.
- **Out-of-range `--narrow-slots` entries were dropped silently (nit).** New `parse_narrow_slots_arg()` (Rust `ohf-modemd/src/main.rs`, Python `cli.py`) applies the detector's rules (250..=2800 Hz, duplicates within 1 Hz, at most 8) and prints a warning naming the dropped entries. Python no longer crashes on a non-numeric entry; it warns like Rust.
- **Tests:** Rust `set_narrow_slots_refuses_to_drop_live_session_slot_issue_69` (`ohf-l2`), `apply_narrow_slots_updates_reported_list_under_detector_lock_issue_69` (`ohf-rig`), `narrow_slots_arg_reports_entries_the_detector_would_drop_issue_69` (`ohf-modemd`); Python additions to `test_set_narrow_slots_live_and_strict_validation`.


## Unified Global 20m Wide Calling Frequency (`14.145 MHz` USB, `feat/v0.5.2-20m-calling-14145`)

Implemented on `feat/v0.5.2-20m-calling-14145` off `main` (`915d574`) in response to M9IAN's UK RSGB 2026 feedback:
- **Why `14.145 MHz` USB:** `14.105 MHz` sits inside the UK RSGB / IARU R1 `14.101–14.112 MHz` unattended ACDS segment (and on top of VarAC), while `14.115 MHz` falls inside UK RSGB's `14.112–14.125 MHz` "all modes excluding digimodes" segment. `14.125–14.150 MHz` is the sole band overlap of US FCC § 97.305(c) data (`≤14.1500 MHz`), UK RSGB 2026 all-modes (`14.125–14.350 MHz`), and IARU R1/R2/R3; `14.145 MHz` USB (occupied `14.14525–14.14775 MHz`) clears `14.130` Digital Voice, `14.135` R2 EmComm, and `14.140` TransCanada Net while keeping a 2.8 kHz USB passband cleanly below `14.1500 MHz`.
- **Profiles & manifest (`profiles/*.toml`, `profiles/manifest.json`):**
  - Updated all 6 built-in profiles (`us-fcc`, `uk-rsgb`, `iaru-r1`, `iaru-r2`, `iaru-r3`, `unrestricted`) to use `14145000` Hz for 20m Wide calling (keeping `14095000` Hz for 20m 500 Hz Narrow where present, and adding `20m N` to `unrestricted`).
  - Updated `uk-rsgb.toml`'s `14.112–14.125` advisory note to suggest `14.125–14.350 MHz` (e.g. `14.145 MHz`) or `14.101–14.112 MHz` for unattended ACDS.
  - Bumped `revision = "2026-12-15"` on all 6 profiles and updated `profiles/manifest.json` revisions, `updated_utc`, and SHA-256 digests (`PUBLISHED_PROFILE_REVISIONS` in `ohf-proto` kept intact so every bumped revision is verified newer than published `2026-12-13` / `2026-12-14` revisions).
- **Code defaults, tests & docs:**
  - Updated default 20m preset from `14_115_000.0` to `14_145_000.0` in `ohf-proto/src/bandplan.rs` (`default_dial_hz` fallback), `ohf-rig/src/lib.rs` (`BAND_CALLING_FREQS_HZ`), `ohf-app/src/adif.rs`, `ohf-app/src/config.rs` (`ClientConfig::default`), and Python `modem/open_hf_l2/rig_io.py` (`BAND_CALLING_FREQS_HZ`).
  - Updated GUI/TUI QSY hint text, CLI examples, `README.md`, `docs/08-operator-setup-guide.md`, `docs/15-daemon-ipc-and-telemetry.md`, `docs/16-gui-operator-guide.md` (Playbook G updated to `14.145 -> 14.142 MHz` `-3 kHz` so it stays below `14.150 MHz`), and `docs/17-qsl-templates-and-agent-guide.md`.
  - Added cross-profile regression assertions in `ohf-proto/src/bandplan.rs` verifying all 6 built-in profiles resolve `"20m"` to `14.145 MHz` Wide and allow wide `G2` TX cleanly with zero advisories, plus `14.145 MHz` check in `ohf-l2/tests/l2_engine_tests.rs`.

Claude's review (2026-12-15) found no code bugs; two documentation nits are fixed:
- **Playbook G named a GUI button that doesn't exist.** The Coord QSY strip only has `-5 kHz` / `+5 kHz`. The playbook now has the operator type `-3` in the strip's box and click `QSY Peer`, and warns that `+5 kHz` from `14.145` lands on `14.150 MHz` (refused under `us-fcc`) and `-5 kHz` on the `14.140` TransCanada Net. The box's hint text changed from `+5 / 14.120 / 40m` to `-3 / 14.142 / 40m` (14.120 is in the UK no-digimodes segment).
- **The bug-report template** example frequency is now `14.145 MHz`.
Open design question, not changed: the `±5 kHz` quick buttons are poor choices next to the 14.145 channel; offsets taken from the profile's segment edges would serve every band better.

### Follow-up full bandplan audit & Issue #71 (folded into PR #74)

Audited all 12 bands across all 6 shipped profiles against RSGB 2026 / IARU R1/R2/R3 unattended ACDS segments and FT8/FT4/DV/QRP centres of activity, fixing Issue #71 plus all remaining preset collisions:
- **80m Wide (Issue #71):** moved `uk-rsgb`, `iaru-r1`, `iaru-r3`, and `unrestricted` from `3.605 MHz` (inside `3.600–3.620` unattended ACDS) to **`3.635 MHz`** (above `3.620` ACDS and `3.630` DV CoA, below `3.650+` SSB). Updated `uk-rsgb.toml` 80m advisory notes.
- **160m Narrow:** added `160m N` (`1.838 MHz`, inside `1.838–1.840` ≤500 Hz) to `uk-rsgb` and `iaru-r1` alongside `1.840` Wide (shared w/ FT8).
- **20m Narrow:** moved `uk-rsgb`, `iaru-r1`, `iaru-r3`, and `unrestricted` from `14.095 MHz` (inside `14.089–14.099` ACDS / WSPR) to **`14.085 MHz`** (attended `14.070–14.089`, above FT4).
- **17m Wide & Narrow:** moved `uk-rsgb`, `iaru-r1`, and `iaru-r3` Wide from `18.112 MHz` (inside `18.111–18.120` ACDS) to **`18.122 MHz`** (below `18.130` QRP CoA), and Narrow from `18.105 MHz` (inside `18.105–18.109` ACDS) to **`18.097 MHz`** (`uk-rsgb`/`iaru-r1`) and **`18.102 MHz`** (`iaru-r3`, where R3 narrow starts at `18.100`).
- **15m Wide & Narrow:** unified **all 6 profiles** onto **`21.165 MHz`** Wide (strictly inside US FCC § 97.305(c) `21.000–21.200` data AND RSGB/IARU R1/R2/R3 `21.151–21.450` all-modes, clear of `21.110–21.120` ACDS, `21.150` IBP beacon, and `21.180` DV CoA); moved `uk-rsgb`/`iaru-r1`/`iaru-r3` Narrow from `21.095` (`21.090–21.110` ACDS) to **`21.085 MHz`**.
- **12m Wide & Narrow:** moved `uk-rsgb`, `iaru-r1`, and `iaru-r3` Wide from `24.932 MHz` (`24.931–24.940` ACDS) to **`24.942 MHz`** (below `24.950` QRP CoA) and Narrow from `24.925 MHz` (`24.925–24.929` ACDS) to **`24.923 MHz`**.
- **10m Wide:** moved `uk-rsgb`, `iaru-r1`, and `iaru-r3` Wide from `28.310 MHz` (`28.300–28.320` ACDS) to **`28.322 MHz`** (below `28.330` DV CoA).
- **6m & 4m:** moved all 6 profiles' 6m preset from `50.320 MHz` (edge of FT4/JS8 `50.318` and EME `50.310–50.320`) to **`50.330 MHz`**, and `uk-rsgb` 4m from `70.154 MHz` (4m FT8 calling frequency) to **`70.270 MHz`** (official RSGB 4m MGM CoA).
- **Automated compliance guard (`ohf-l2/tests/l2_engine_tests.rs`):** asserts that **every calling preset in all 6 built-in profiles** passes `evaluate_tx_policy_with_profile(enforce=true)` with zero blocks and zero advisories, AND that **zero HF calling presets in `uk-rsgb`** overlap any unattended ACDS segment (`unattended != None`).
- Updated `profiles/manifest.json` SHA-256s, Rust/Python `BAND_CALLING_FREQS_HZ` (`15m` = `21.165`, `6m` = `50.330`), tests, and `docs/08-operator-setup-guide.md`.



Claude's review of `c74a900` (2026-12-15) found two remaining collisions, fixed on the PR branch:
- **US / R2 / unrestricted 17m and US / unrestricted 12m Wide presets sat in the § 97.221 ACDS subbands (important).** `18.106` and `24.926 MHz` put the signal inside `18.105–18.110` / `24.925–24.930` (the `us-fcc` profile's own `unattended = "wide"` segments). Moved to **`18.095 MHz`** (below `18.100` FT8) and **`24.908 MHz`** (below `24.915` FT8), in the profiles and in the profile-less fallbacks (`ohf-rig` and Python `BAND_CALLING_FREQS_HZ`, `ohf-app/src/adif.rs`). Follow-up (Jason decision, 2026-12-15): moved **`iaru-r2` 12m Wide to `24.942 MHz`** (inside its `24.931–24.990` all-modes data segment, matching `uk-rsgb`/`iaru-r1`/`iaru-r3` and clearing both FT8/FT4 and ACDS).
- **160m Wide sat on FT8 (nit).** `1.840` (uk-rsgb, iaru-r1) and `1.842` (others) overlapped the `1.840–1.843` FT8 slot; all six profiles and the fallbacks now use **`1.845 MHz`**.
- **Tests:** the ACDS-overlap check in `l2_engine_tests.rs` now also covers `us-fcc` (its `wide` segments are the precise § 97.221 subbands; R1/R2/R3/unrestricted mark broad segments, so they are covered by explicit preset asserts). `bandplan.rs` asserts 160m = `1.845` for all six profiles, 17m = `18.095` for us-fcc/iaru-r2/unrestricted and 12m = `24.908` for us-fcc/unrestricted. Profile revisions stay `2026-12-15` (unpublished); manifest digests updated.

## Issues #70 & #72 — Auto-Narrow Gear Sync & GitHub Issue Template URL Mapping (`fix/v0.5.2-auto-narrow-and-issue-url`)

Implemented on `fix/v0.5.2-auto-narrow-and-issue-url` off `main` (`915d574`):
- **Issue #70 (Auto-narrow gear sync in GUI & TUI):**
  - `ohf-gui/src/ui.rs`: added `sync_connect_gear_for_mode()` tracking `last_wide_connect_gear` and `last_narrow_only` against live `ls.narrow_only` (falling back to `config.narrow_only` offline). When `narrow_only` flips `true` (e.g. selecting `40m N` with `Auto-narrow on 500 Hz presets` enabled or clicking `Switch to 500 Hz Narrow`), any wide gear (`G1`–`G7`) in `Chat & Files` immediately snaps to `N1` and the gear dropdown restricts to `G0`/`N1`–`N3`; switching back to Wide restores the previous wide gear (`G2`), while manual narrow picks in Wide mode are preserved.
  - `ohf-gui/src/ui.rs` (`show_rapid_qso_tab`): `qso_gear` now chooses `N2` whenever live `narrow_only` is active, even at `1500 Hz`.
  - `ohf-tui/src/commands.rs`: added `effective_narrow_only()` reading live `ls.narrow_only` (fallback `config.narrow_only`) for `/cq`, `/autocq`, and `/log` ADIF submode so `/qsy 40m n` followed by `/cq` sends `N1` instead of `G2`.
- **Issue #72 (GitHub Issue URL field mapping for all 3 templates):**
  - `ohf-app/src/diagnostics.rs` (`build_github_issue_url`): mapped query parameters per `ReportKind` to match the actual `id:` fields in `.github/ISSUE_TEMPLATE/`:
    - `Bug` → `bug_report.yml`: `version`, `rig`, `band_mode`, `summary`
    - `Enhancement` → `feature_request.yml`: `problem` (transfers the user's entered text)
    - `TrialReport` → `trial_report.yml`: `rig`, `path`, `metrics`, `notes` (also fixed dropped summary/version on Field Trial reports!)
- **Tests & verification:** `github_issue_urls_match_actual_issue_template_field_ids_issue_72` (`ohf-app`, asserts exact query keys for all 3 `ReportKind`s unconditionally and also cross-checks against `.github/ISSUE_TEMPLATE/*.yml` `id:` definitions when running in a full checkout/CI), `sync_connect_gear_switches_between_wide_and_narrow_on_preset_mode_change_issue_70` (`ohf-gui`), and `cq_uses_narrow_gear_when_live_session_narrow_only_is_active_issue_70` (`ohf-tui`). Verified on `random`: `cargo test --workspace --release --locked` **347 passed, 0 failed, 1 ignored**; `cargo clippy --workspace --all-targets --locked -- -D warnings` clean. Rust-only changes (no Python files modified).

### Claude's review of the #70 / #72 fixes (2026-12-15)

Six findings, none blocking; all fixed in the working tree of `fix/v0.5.2-auto-narrow-and-issue-url`:

1. **TUI heard-list log (`l` on Rapid QSO) still used `config.narrow_only`** for the ADIF submode, so after `/qsy 40m n` it logged OHF2800 while `/log` logged OHF500 (`ohf-tui/src/app.rs`). Now uses the live mode. Test: `heard_list_log_key_uses_live_narrow_submode_issue_70`.
2. **A running Auto-CQ kept its start gear** after an auto-narrow preset switch, so every later CQ went out as e.g. G2 in a narrow session. New `AppState::narrow_auto_cq_gear_if_needed()` moves a wide Auto-CQ gear to N1 (with an AUTO-CQ chat line) on each `LinkStatus`, in `set_narrow_only_live`, and before each Auto-CQ fires; narrow gears are left alone when going back to Wide. Test: `running_auto_cq_moves_off_wide_gear_when_session_goes_narrow_issue_70`.
3. **GUI gear round trip:** `sync_connect_gear_for_mode` saved the Wide-mode gear only when it was wide, so a manual N2 in Wide came back as the stale G2 after Wide → Narrow → Wide. It now saves whatever gear was selected on the Wide → Narrow transition. The existing test gained the round-trip cases.
4. **Parity rule:** the "live `narrow_only`, else Setup's" check was in `ohf-tui` and inlined twice in `ohf-gui`. It is now `AppState::effective_narrow_only()` in `ohf-app`, used by `/cq`, `/autocq`, `/log`, the heard-list log, the GUI Chat & Files and Rapid QSO tabs and the GUI Setup tab.
5. **Field Trial URL:** the template's `rig` field is "Transceiver, Power & Antenna", so the report form's band & power text now goes into `rig` as well as `path`. The issue #72 test asserts it.
6. **The template `id:` cross-check never ran on `random`:** `build_on_random.sh` only synced `native/` and `profiles/`, so `tmpl_dir.is_dir()` was false and the check was skipped silently. The script now also syncs `.github/ISSUE_TEMPLATE/`. Verified: renaming `notes` to `session_notes` in `trial_report.yml` makes the test fail with "emits unknown query param 'notes'".

Verified on `random`: workspace tests **349 passed, 0 failed, 1 ignored**; clippy `-D warnings` clean. Undo-check: reverting each of fixes 1, 2, 3 and 5 makes its test fail for the expected reason.


## PR #66 (K5PO / `@krossphire`) — Opt-in, Receiver-Only PSKReporter Spotting (`cursor/upstream-pskreporter`)

Prepared for Claude's full code review on `cursor/upstream-pskreporter` (merged `main` at `v0.5.2-beta.4` / `43c4112` via `3807705`, resolving one adjacent-test conflict in `ohf-app/src/supervisor.rs`):
- **Scope (`git diff main`):** 11 files, +2,714/-1 lines — Rust-only feature (`ohf-modemd/src/pskreporter.rs` + `main.rs`, `ohf-app/src/config.rs`, `parity.rs`, `supervisor.rs`, `ohf-gui/src/ui.rs`, `ohf-tui/src/app.rs` + `parity.rs`, `packaging/linux/modemd.env.example`, `docs/08-operator-setup-guide.md`, `docs/16-gui-operator-guide.md`).
- **Design decisions already confirmed by Jason & implemented by K5PO:**
  - Opt-in (`--pskreporter`, off by default), receiver-only, IPFIX/UDP to `report.pskreporter.info:4739`.
  - Per-spot canonical mode names: `OHF2800` (wide) and `OHF500` (narrow), with `--pskreporter-mode` as an optional override (default empty).
  - Narrowband SNR normalized by subtracting `NARROW_SNR_OFFSET_DB` (7.8 dB) for `OHF500` spots before rounding/clamping to `i8`.
  - Simulated `--backend udp` skips live reporting to `report.pskreporter.info:4739` in both supervisor and `ohf-modemd` (allowing loopback/custom hosts and non-4739 ports like `14739`).
  - `UiFeature::PskReporterSpotting` wired into both GUI and TUI Setup tabs; receiver callsign validated via `is_valid_callsign()` and rejects `N0CALL`; DNS cached with 2 s bounded shutdown wait.
- **Uncommitted fix ready for review (`native/crates/ohf-modemd/src/main.rs`):** replaced the fixed `60 ms` sleep in `tests::pskreporter_callback_chains_existing_on_spot_rx` (which flaked on macOS ARM64 CI) with a 2 s deadline poll loop matching `pskreporter.rs`.
- **Verification on `random`:** `cargo test --workspace --release --locked` **382 passed, 0 failed, 1 ignored**; `cargo clippy --workspace --all-targets --locked -- -D warnings` clean.
- **Note for review:** This branch has `maintainerCanModify: true` on K5PO's fork, so after Claude's review we can commit and push cleanly to PR #66 (keeping all of K5PO's commits and attribution).

### Claude's review of PR #66 (2026-12-15)

Eight findings (three important); all fixed in the working tree of `cursor/upstream-pskreporter`, on top of Gemini's flake fix:

1. **Python daemon crashed with PSKReporter on (important).** `build_daemon_args` passes `--pskreporter*` to whichever daemon the supervisor launches, and the Python `ohf-daemon` (strict `parse_args`) exited with "unrecognized arguments" (the same trap as `--profile` earlier). `open_hf_l2/cli.py` now accepts all eight flags and logs that spotting is ohf-modemd-only. Test: `test_python_daemon_accepts_supervisor_pskreporter_flags` (`tests/test_gui_telemetry_and_cat.py`).
2. **The systemd env example broke the service (important).** The unit expands `$EXTRA_ARGS` unquoted; systemd splits at spaces and keeps `\"` literal, so `--pskreporter-antenna \"EFHW 40-10m\"` reached clap as `"EFHW` + `40-10m"`. The example now uses `--pskreporter-antenna=EFHW-40-10m` and says values cannot contain spaces.
3. **SSIDs went to PSKReporter (important).** Senders were reported as e.g. `NT7S-7` and the receiver as `K5PO-1`; PSKReporter keys on the callsign, so those spots would not show up for NT7S or K5PO. Senders and the receiver are now reported by base call (dedupe already keyed on it). This changes K5PO's original behaviour: the tests that expected `NT7S-7` / `K5PO-1` now expect `NT7S` / `K5PO`.
4. **Pending spots were dropped on stop.** The worker now drains the channel and sends the pending batch once when it stops (Save & Start, restart, SIGTERM), still bounded by the 2 s `stop()` wait. The flush body is now `flush_pending()`. Test: `stop_flushes_pending_spots_instead_of_dropping_them`.
5. **Grids:** `normalize_grid` now accepts 8- and 10-character locators and sends the first 6 (it paused reporting before). The "paused" startup line is on stderr like the other PSKReporter lines.
6. **Setup warnings were GUI-only.** New `ClientConfig::pskreporter_setup_warnings()` (callsign/N0CALL, invalid grid, no CAT and no manual dial frequency, UDP backend skip) is shown by the GUI Setup tab and in the TUI's PSKReporter row; `ClientConfig::uses_cat_dial_freq()` replaces the CAT check that was copied in `supervisor.rs` and the GUI.
7. **IPFIX sequence number** now counts the receiver data record in every datagram too (RFC 7011 §3.1 counts all Data Records). Not compared against WSJT-X; if PSKReporter ever complains, revert to counting sender records only.
8. **Duplicated UDP-backend rule:** `ohf_proto::pskreporter` now holds `DEFAULT_HOST`/`DEFAULT_PORT`, `udp_backend_blocks_live_reporting` and `normalize_grid`; ohf-modemd re-exports them and ohf-app uses them.

Also: `native/build_on_random.sh` now creates the remote `.github/ISSUE_TEMPLATE` only when it syncs it (an empty folder there made the issue #72 test fail for checkouts without `.github/`).

Verified on `random`: workspace tests **385 passed, 0 failed, 1 ignored**; clippy `-D warnings` clean. Python: `test_gui_telemetry_and_cat`, `test_tx_check`, `test_tx_queue_safety` pass. Undo-check: reverting fixes 1, 3, 4, 5, 6 and 7 each makes its test fail for the expected reason.

### Independent audit follow-up fixes on PR #66 (Gemini, 2026-12-15)

Two independent review subagents audited the full `main..HEAD` diff (core IPFIX/UDP backend + UI/supervisor/docs) and found zero blocking bugs plus 10 edge-case/UX items, all fixed uncommitted on `cursor/upstream-pskreporter`:
1. **Shared callsign & metadata sanitization (`ohf-proto/src/pskreporter.rs`):** moved `extract_base_call`, `is_valid_callsign` (now also rejecting placeholder `N0CALL` for both senders and receivers), `normalized_station_callsign`, and `sanitize_text_field` (maps `\r`/`\n`/`\t` → space, strips control/NUL chars) into `ohf-proto` so `ohf-modemd`, `ohf-app`, `ohf-gui`, and `ohf-tui` enforce identical validation.
2. **Bounded `SpotDeduper::pending` + 20-min staleness TTL & no paused-mode thread leak (`ohf-modemd/src/pskreporter.rs`):** added `PENDING_MAX_ENTRIES = 512` (oldest-first eviction) and `PENDING_MAX_AGE = 20 min` pruned on `submit()` and `flush_pending()`; when paused due to invalid callsign or missing grid, `PskReporter::start_with_transport` now logs the paused message and returns `None` without binding a socket or spawning a polling thread.
3. **DNS cache TTL (60 min) & IPv6 support (`ohf-modemd/src/pskreporter.rs`):** `UdpTransport` now refreshes `cached_target` after `DNS_CACHE_TTL` (1 h) so 24/7 headless nodes follow collector IP changes, and lazily binds `[::]:0` for IPv6 targets like `::1` (matching `ohf-proto`). Also added `MIN_RF_FREQ_HZ = 100 kHz`, `rng.next_u32().max(1)` for RFC 7011 Observation Domain ID, case-insensitive `OHF500` check, and shutdown channel drain continuing past `Shutdown`.
4. **Hyphen-safe CLI passing & non-finite/case-insensitive guards (`ohf-app/src/supervisor.rs`, `config.rs`):** `build_daemon_args` now passes `--pskreporter-*=<val>` (preventing `clap`/`argparse` exit 2 on hyphen-leading values like `-3 dB loop`), `uses_cat_dial_freq()` matches `"udp"` case-insensitively, and `manual_freq_hz` checks `is_finite() && > 0.0`.
5. **Remote mode, GUI host label, TUI wrapped warnings & fallbacks (`ohf-app/src/config.rs`, `ohf-gui/src/ui.rs`, `ohf-tui/src/app.rs`, `ohf-tui/src/ui.rs`):** `pskreporter_setup_warnings()` emits a dedicated remote-host notice when `daemon_mode == Remote`; `ohf-tui` keeps the table row compact (`ON (N warnings — see below)`), renders full yellow wrapped warnings in the bottom Setup status box, and displays `(fallback: <val>)` for blank Antenna/Rig rows when QSL/preset fallbacks are active.
6. **Tests & docs (`ohf-modemd/src/main.rs`, `pskreporter.rs`, `test_gui_telemetry_and_cat.py`, `modemd.env.example`, `docs/`):** strengthened `pskreporter_callback_chains_existing_on_spot_rx` to assert `SENDER_TEMPLATE_ID` + `b"NT7S"`; added `pskreporter_include_hdr_only_wires_burst_telemetry_without_double_spotting`, `filter_rejects_n0call_sender_and_sub_lf_freq_and_handles_compound_ssid`, `deduper_prunes_stale_pending_spots_and_caps_pending_queue`, IPv6 loopback + DNS TTL refresh assertions, and hyphen-leading flag tests in Rust + Python; updated `modemd.env.example` (CAT/`--freq-hz` note) and docs (`4-, 6-, 8- or 10-character` grids, TUI `S`, Remote mode).

Verified on `random`: `cargo test --workspace --release --locked` **390 passed, 0 failed, 1 ignored**; `cargo clippy --workspace --all-targets --locked -- -D warnings` clean; Python `test_gui_telemetry_and_cat.py` passed.


## Issue #62 follow-up — Connected-session BUSY semantics & teardown (`fix/v0.5.3-connected-busy-and-eot`)

Gemini's change (KG9NI v0.5.3-beta.1 report): Connected ARQ traffic stops waiting on full-passband BUSY, `dead_peer_busy_timeout` drops straight to IDLE with no delayed EOT ID, clean teardown DISCONNECT / EOT ID is `session_bound` with a 5 s hold cap (`DISCONNECT_MAX_HOLD_SEC`), and an IDLE stale-DISCONNECT reply keeps 30 s (`STALE_DISCONNECT_MAX_HOLD_SEC`).

### Claude's review fixes (2026-12-16)

1. **Session traffic deferred to bursts on *any* slot (important).** `is_burst_active()` is true for any detector (every 500 Hz slot plus Wide), and session-bound control frames (SACK, CONN_ACK, QSY_REQ, teardown) were newly gated on it. A QSO on another slot of the same passband delayed our SACKs, and 36 s of its traffic tripped `dead_peer_busy_timeout` on a healthy link — the #62 failure again. New backend call `is_burst_active_near(carrier_hz, narrow)` (Rust trait default and Python base fall back to `is_burst_active()`); the soundcard backends answer from the detectors' `active_burst_spans()` (`(carrier + CFO, narrow)`), using `burst_overlaps_session` (half widths 250 Hz narrow / 1250 Hz Wide, so adjacent default slots 550 Hz apart never overlap). The engine's session gates (control drain + transmit gate, `service_tx_queue`, peer-disconnect CW ID, watchdog, section 5) use `session_burst_active` on `session_carrier_hz`. Sim backends: `SimRigBackend::set_burst_span` (Rust), `forced_burst_span` (Python).
2. **Wide sessions keep passband LBT.** A Wide session occupies the whole passband, so BUSY there is in-band. `connected_data_held()` / `_connected_data_held()`: narrow session → own-slot burst only; Wide session → `is_tx_held()`. Session width = `narrow_only || control_gear.is_narrow()`. KG9NI's contacts were narrow (N1/N3), so the field case is covered. The "waiting on BUSY" status list shows Connected Wide DATA again.
3. **Skipped EOT ID is now auditable.** When `dead_peer_busy_timeout` ends a session that owed a § 97.119 EOT ID, the engine traces `[ID] EOT station ID skipped: channel occupied N s (dead_peer_busy_timeout)` and the `dead_peer_busy_timeout` log event carries `eot_id_skipped`.
4. **Bench B5 (`lbt_qrm_busy_hold`)** is a Wide scenario, so after fix 2 it measures a real hold again; `docs/benchmark-scenarios.md` row now says so.

Tests: Rust `connected_session_defers_only_to_bursts_on_its_own_slot_issue_62`, `dead_peer_busy_timeout_traces_skipped_eot_id_issue_62` (Gemini's `connected_session_bypasses_passive_busy_…_issue_62` now runs as a narrow session on 1700 Hz); Python equivalents in `test_issue62_shared_radio.py`.

Verified on `random`: workspace tests **393 passed, 0 failed, 1 ignored**; clippy `-D warnings` clean (`cargo fmt --check` did not run: random has no rustfmt component, and CI does not check formatting). Python: the three #62 files plus `test_phase3`, `test_wave2_l2_reliability`, `test_wave4_l2_v2`, `test_header_consistency`, `test_m2_review_hardening`, `test_m3_review_hardening` pass. Undo-check (Rust and Python): reverting fix 1, 2 or 3 each makes its new test fail on the expected assertion.

### Follow-up fix (Gemini, 2026-12-16)

- **EOT slot anchoring:** `end_session_after_eot_locked` no longer resets `session_carrier_hz` to `1500 Hz` while `Disconnecting` still has a pending EOT `ID_FRAME` / CW ID (`finish_disconnect_to_idle_locked` resets it when done), and session-bound `PendingControl` frames check `is_burst_active_near(item.carrier_hz, item.gear_id.is_narrow())` directly in Rust and Python. Regression check added in `connected_session_defers_only_to_bursts_on_its_own_slot_issue_62` and `test_connected_session_defers_only_to_bursts_on_its_own_slot`.

## PR #79 — PSKReporter JSONL, narrow CQ `N1`, narrow Empirical-Bayes CIR (`fix/v0.5.3-pskreporter-cq-and-narrow-cir`)

### Claude's review fixes (2026-12-16)

1. **`ohf-qso` default gear `N2` → `N1`** (`qso_cli.py` `DEFAULT_QSO_GEAR`, `--gear` default and help, `docs/08` example and prompt) to match the GUI/TUI narrow CQ. Test: `test_ohf_qso_defaults_to_rugged_n1` in `test_qso_beacon_aprs.py`.
2. **Gear rule lives in `ohf-app`:** `ohf_app::rapid_qso_gear(narrow_only, active_slot_hz, wide_gear)` (+ `NARROW_QSO_GEAR`) replaces the copies in `ohf-gui` (`rapid_qso_gear` is now a thin wrapper with Wide default `G2`) and in both `ohf-tui` `/cq` and `/autocq` (Wide default `initial_gear`). Test: `rapid_qso_gear_tests` in `ohf-app/src/state.rs`.
3. **Narrow SNR shift vs ACM — checked, no threshold change.** Measured with the Python estimator (40 seeds per point, AWGN), old → new estimate at the narrow upshift points: true 6.5 dB (N1) 7.48 → 6.90; 11.5 dB (N2) 12.12 → 11.93; 15.5 dB (N3) 16.01 → 15.93. The old estimate read high; the new one is closer to the true SNR the ladder thresholds were set from, so upshifts now happen nearer their design points (N1 about 0.6 dB later, N2/N3 effectively unchanged). Revisit only if field logs show narrow links sitting a gear low.
4. **Python narrow EB estimator test:** `test_narrow_eb_lmmse_cir_parity_with_rust` in `bench/tests/test_wave3_l1_v2.py` mirrors the Rust `narrow_eb_lmmse_shrinks_empty_taps_and_preserves_multipath_taps` (unbiased +2 dB SNR, empty taps shrunk, lag-+2 tap kept).
5. **Startup JSONL logs the effective PSKReporter target:** new `pskreporter::effective_target(host, port)` (blank host → `DEFAULT_HOST`, port 0 → `DEFAULT_PORT`) is used by `PskReporterConfig` and by the `startup` / `skipped_udp` events in `main.rs`. Test: `effective_target_matches_what_the_reporter_sends_to`.
6. **Removed the unused `PskReporter::start`** (kept alive by `#[allow(dead_code)]`); `start_with_event_sink` is the one entry point.

Verified on `random`: workspace tests **398 passed, 0 failed, 1 ignored**; clippy `-D warnings` clean (no rustfmt on random, so formatting is unchecked). Python: `test_wave3_l1_v2`, `test_qso_beacon_aprs`, `test_header_consistency`, `test_m3_review_hardening`, `test_phase3` pass. Undo-check: dropping the off-center-slot rule, the blank-host fallback, the `ohf-qso` N1 default, or the Python narrow EB branch each makes its new test fail.

## PR #81 — File-transfer abort, message RF frequency, editable Rapid QSO CQ (`feat/v0.5.3-ux-polish-and-file-abort`)

### Claude's review fixes (2026-12-17)

1. **Abort carries the next epoch.** STREAM_RESUME abort meta is now `{rx_offset: 0, abort: true, side, epoch}`, where `epoch` is the stream epoch the *next* transfer uses. On a peer TX abort the receiver sets `rx_epoch = epoch ^ 1` with `rx_closed = true`, and on a peer RX abort the sender sets `tx_epoch = epoch`. Before this, the sender flipped its epoch without telling the receiver. Two cases then put the next file on the receiver's closed epoch, and every chunk of it was dropped: aborting the 2nd+ file before any data arrived, and aborting twice in a row.
2. **Local RX abort closes the stream** (`rx_closed = true`, epoch kept, peer told `rx_epoch ^ 1`). Late bursts of the aborted file are dropped instead of being spliced into the next one.
3. **Receiver adopts a new epoch on an open stream.** `deliver_stream_data` (Rust) and the Python mirror reopen when `ep != rx_epoch` even if not closed. A sender only flips after a fully ACKed transfer or an abort, so this recovers a lost abort frame.
4. **Mixed bursts:** `purge_stream_tx_locked` / `_purge_stream_tx_locked` drop the aborted stream's subframes from an in-flight DATA_BURST and re-queue the other streams' subframes. Previously only an all-file burst was dropped, so chat+file bursts kept retransmitting stale file bytes.
5. **Older peers:** new CONNECT/CONN_ACK capability `stream_abort` (`CAP_STREAM_ABORT`, always advertised). While connected, an abort toward a peer that lacks it is refused with an error the GUI/TUI shows; older peers read the frame as a resume request and clear the wrong side.
6. **Transfer cards:** STREAM_ABORT marks *every* unfinished card in that direction, because the daemon drops the whole Stream #2 queue. The old handler marked only the newest card, leaving the file on the air "sending" forever.
7. **CQ parity and placeholders:** GUI `cq_input` (main CQ / Auto-CQ) now starts from `format_rapid_qso_cq`, the same text the TUI `/cq` and `/autocq` send. `{CALL}` / `{GRID}` now match in any case.
8. **PSKReporter mismatch:**
   - `LinkStatus.pskreporter_active` now means "daemon started with `--pskreporter`" (paused reporting is not a mismatch, because a restart does not fix it).
   - The shared wording lives in `ClientConfig::pskreporter_running_mismatch_warning`, used by both GUI and TUI.
   - The warning is skipped in Remote mode.

Tests:
- Rust:
  - `stream_abort_gates_on_peer_cap_carries_epoch_and_strips_mixed_burst_pr81` (engine.rs)
  - `file_after_tx_abort_is_delivered_whatever_the_epoch_history_pr81` (l2_engine_tests.rs)
  - `stream_abort_marks_every_queued_card_and_cq_placeholders_ignore_case_pr81` and `pskreporter_mismatch_warning_only_when_restart_helps_pr81` (ohf-app lib.rs)
- Python: `test_stream_abort_epoch_cap_gate_and_mixed_burst_pr81` (two-station, mirrors both Rust engine tests).
- The existing `file_stream_abort_tx_and_rx_keep_session_connected_and_allow_next_file` no longer asserts `true` from B's RX abort. Nothing had arrived, and a stream that is merely closed no longer counts as activity.

Verified on `random`:
- Clippy `-D warnings` is clean.
- Workspace tests: 410 passed, 0 failed, 1 ignored.
- Python ground-rule suites pass; the only other Python failures are the four known local-environment ones.
- Undo-check: reverting the receiver epoch handoff, the mixed-burst strip, the all-cards loop, or the Python equivalents makes the matching new test fail.

**NVIS bench gate is now a multi-seed mean** (`weak_signal_overdriven_pa_and_moderate_fading_acm_regressions`, `qso_efficiency_tests.rs`).
- The old gate was a single seeded run of `nvis_40m_3hz_20db` that had to reach ≥ 2000 bps.
- Adding the `stream_abort` capability makes CONNECT/CONN_ACK 13 bytes longer, which reshuffled that one fading run from 2393 to 1616 bps.
- Seed sweep 1007–1018: before the capability, mean 1774 bps with 1/12 seeds ≥ 2000; after, mean 1732 bps with 2/12 ≥ 2000. Both land on the same discrete rate levels, so the old gate passed on a lucky seed.
- The new gate runs seeds 1007–1014. Every run must complete with a good SHA-256 and stay under the Genie-L2 bound, and the mean must be ≥ 1650 bps (before 1806, after 1853 for those 8 seeds).
- Any change to frame bytes reshuffles single-seed results. Recalibrate this gate from a seed sweep, never from one run.

### Claude's fixes after the independent review of `4c5287a` (2026-12-17)

**Stale `rx_aborted` (Rust + Python).**
- `rx_aborted` is now cleared on session reset and whenever a FIN completes a transfer.
- Before this, a completed file whose FIN SACK was lost had its retransmitted final burst answered with a STREAM_RESUME abort. The sender then showed "Aborted by peer" for a file that had arrived.

**Abort frames are reliable and idempotent.** Control frames are still sent once; aborts now get their own retry layer.
- `unacked_aborts` / `_unacked_aborts`:
  - An abort is re-sent with the same seq after `2 × ack_timeout_sec` (counted from when it leaves the control queue), up to `MAX_ABORT_RETRIES = 3` times.
  - A SACK with that `ack_seq` stops the retries. A newer abort of the same stream side replaces an older one.
  - Session reset or leaving CONNECTED clears the list.
- Duplicates are detected by **seq**, not by epoch: `peer_abort_seqs` / `_peer_abort_seqs` keeps the last 16 applied `(stream_id, seq)`. A re-send is SACKed but never re-applied, and fires no callback.
  - Do not go back to epoch-based duplicate detection. With a 1-bit epoch, "already applied" looks the same as "the receiver has not seen anything of the transfer just queued". The two Rust two-station abort tests depend on that difference.
- On the receiver, a peer TX abort whose `next` epoch we are already receiving on (open on `next`), or that leaves us closed on `next ^ 1`, changes no stream state. The callback still fires. This stops a late abort from killing the peer's next file, and stops a completed file from being re-marked as aborted.
- A peer RX abort that arrives while our own TX abort for that stream is still unacknowledged is stale (it crossed ours). We re-send our abort and keep whatever we queued since.
- `abort_stream("tx")` flips `tx_epoch` only if the current epoch carried a transfer: data queued, sent or in flight, or a completed file. A repeat abort with nothing sent since re-sends the same epoch, so a lost first copy cannot make the second one look like the receiver's "next" epoch.

**The capability is a header bit.**
- `FLAG_STREAM_ABORT_CAP = FLAG_URGENT` (0x10) is set on CONNECT and CONN_ACK. URGENT has no meaning on those frames and neither engine reads it there, as with `FLAG_WIDE_N1_BRIDGE`.
- The `"stream_abort"` string is no longer added to our own `caps`, so CONNECT is back to its old size.
- `peer_caps_with_flags` / `_peer_caps_with_flags` adds `CAP_STREAM_ABORT` to `peer_capabilities` when the bit, or the legacy string, is present.

**Notices.**
- Every `last_notice` write in ohf-app and ohf-gui goes through `AppState::set_last_notice`, which bumps `last_notice_seq`. Do not assign `last_notice` directly.
- The TUI records `last_notice_seq` *before* running a command (`run_command` / `set_command_notice`). A notice raised during the command (for example "Cannot send file" from `/file`) therefore wins over the command's own "Queued …" banner.

**Other fixes.**
- **CQ sync is shared:** `sync_auto_cq_text` moved from ohf-gui to `ohf_app` (re-exported from `lib.rs`), and its test moved with it.
- **NVIS gate:** the 8-seed mean must be ≥ 1700 bps (seeds 1007–1014 measured 1806 now that CONNECT is its old size). Each seed must also reach ≥ 1300 bps (lowest measured: 1384), so a collapse on one or two seeds cannot hide in the mean.

Tests:
- Rust: `abort_flag_cleared_duplicates_ignored_and_lost_aborts_retried_pr81` (engine.rs), `notice_raised_during_command_supersedes_its_banner_pr81` (ohf-tui ui.rs), `sync_auto_cq_text_updates_after_wizard_and_preserves_manual_edits` (moved to ohf-app lib.rs).
- Python: `test_abort_flag_cleared_duplicates_ignored_and_lost_aborts_retried_pr81`.
- `test_stream_abort_epoch_cap_gate_and_mixed_burst_pr81` now also waits for A's aborts to be SACKed, and no longer asserts that our own capabilities contain the string.
- Undo-check: reverting any one of these makes the new Python test fail: FIN clear, reset clear, seq dedupe, the receiver epoch guard, the crossed-abort re-send, the retry, SACK clearing, or the no-flip-on-idle rule.

## v0.5.4 SIMD DSP kernels (`feat/v0.5.4-simd-perf`)

### Claude's review fixes (2026-12-17)

**Results are CPU-dependent, so there is a scalar switch.**
- The AVX2+FMA and NEON kernels round differently from the scalar f64 reference. Before this branch, DSP output was bit-identical on every platform. Now it differs in the last bits between x86 with AVX2, aarch64 and scalar-only CPUs.
- Seeded benches (the NVIS 8-seed gate in `qso_efficiency_tests.rs` and the other goodput floors) draw different numbers on each.
- `ohf_phy::simd::set_force_scalar(bool)` and the `OHF_SIMD=scalar` (or `off` / `0` / `false`) env var force every dispatcher, x86 and aarch64, onto the scalar reference.
- Use the switch for reproducible bench and interop runs. Calibrate gates with SIMD on, because that is what ships.
- Every new SIMD dispatch site must go through `has_avx2_fma()` (x86) or `simd_enabled()` (aarch64), never `is_x86_feature_detected!` directly.

**ARM64 CI.**
- The new `test-linux-arm64-rust` job in `ci.yml` runs clippy and `cargo test --workspace --release` on `ubuntu-24.04-arm` for every PR.
- Before this, the NEON code was first compiled and tested in the release jobs at tag time.
- The argmax kernel test accepts a different index only when it is a genuine tie within rounding, since NEON forms |x|² with FMA.

**Other fixes.**
- **NaN parity:** `c64_real_axpy` and `c64_axpy` no longer skip a zero scale. `0 * Inf` / `0 * NaN` must still poison the output, as in the scalar loops they replaced.
- **Size bound:** `soft_symbols_from_llrs` checks the 128-point limit with a real `assert!`; it was `debug_assert!` before, so a release build would overrun the buffer.
- **Dead code:** the unused `mask0_indices` / `mask1_indices` tables are gone. `build_bit_labels` documents the MSB-first binary ordering that the demapper and soft-symbol code rely on.

Tests (ohf-phy):
- `axpy_zero_scale_keeps_nan_parity` and `force_scalar_is_bit_identical_to_reference` in `simd.rs`.
- `soft_symbols_refuse_more_than_128_points` in `constellations.rs`.

## v0.5.4 C ABI (`libohf` / `ohf.h`, `feat/v0.5.4-c-abi-ffi`)

### Claude's review fixes (2026-12-17)

`FfiRigBackend` (in `ohf-ffi`) is what a third-party host uses to drive a **real radio**, so it must
behave like `SoundcardRigBackend`, not like the zero-latency simulators:

1. **No stale abort latch.** `transmit()` clears `abort_flag` at the start of every burst, and
   `set_tx_inhibit(false)` clears it too. Before, TX Hold ON→OFF (or an Abort) while idle latched the
   flag and silently swallowed the next burst. Test:
   `idle_tx_hold_toggle_or_abort_does_not_swallow_next_burst`.
2. **The host can be told to stop a burst.** `on_tx_audio` is synchronous, so Abort / TX Hold / stop
   fire the new `on_tx_abort` callback (once per burst, from the requesting thread). The host can also
   poll `ohf_engine_tx_abort_requested()`. Hosts must also enforce their own PTT timeout. Test:
   `abort_and_tx_hold_signal_host_to_stop_blocking_playback`.
3. **Real-radio timing by default.** The `ohf_engine_config_t` fields `rx_turnaround_sec` (0.38),
   `post_sack_yield_sec` (1.8) and `ptt_lead_sec` (0.12, abortable) mirror the soundcard backend. Set
   them to 0 only for in-process loopback (`c_smoke.c` and the Rust tests do). Tests:
   `engine_config_applies_real_radio_timing_defaults_and_overrides`,
   `ptt_lead_precedes_audio_and_is_abortable`.
4. **Narrow slots.** The config fields `narrow_slots_hz` / `num_narrow_slots` plus
   `ohf_engine_set_narrow_slots_hz()` and `get/set_narrow_slots_hz` overrides. NULL/0 keeps
   single-carrier mode. Test: `engine_hears_narrow_bursts_on_configured_off_center_slots`.
5. **CI builds `-p ohf-ffi` alone.** It is built without ohf-rig `hardware`, which is the shipped
   configuration. CI asserts `libohf.so` has no `libasound` DT_NEEDED and links the static smoke test
   with rustc's `--print native-static-libs`.
6. **`build_sdk.py` derives the static-link system libraries from rustc.** They feed `ohf.pc`
   `Libs.private` and the README, and are no longer hand-written. The Windows release job now also
   links and runs `c_smoke` against `ohf.lib` with `/DOHF_STATIC /MT`.
7. **Docs and README use `$ORIGIN/lib` / `@executable_path/lib` rpaths**, not the cwd-relative `lib`.

**Rules for this crate:**
- When you add an `ohf_engine_config_t` or `ohf_engine_callbacks_t` field, append it at the end and
  update `ohf.h`, `ohf_engine_config_default`, the `None` callbacks table, and `c_smoke.c` together.
  The struct sizes are checked for equality.
- Any `L2RigBackend` hook that the soundcard backend overrides for real-radio behaviour (timing,
  abort, slots) must be considered for `FfiRigBackend` too.
- SDK archives are named by `build_sdk.sdk_archive_stem()` with `-sdk` **last**
  (`open-hf-2800-<ver>-<target>-sdk.tar.gz`). No release asset other than the runtime package may
  end in a runtime suffix (`-linux-<arch>.tar.gz`, `-macos-<arch>.tar.gz`, ...), because station
  update helpers pick by suffix (issue #84). Test:
  `test_sdk_archive_names_never_match_runtime_asset_suffixes_issue_84`.

## v0.6.0 Deep-SNR `OHFD30/60/120` (`feat/v0.6.0-deep-snr`)

### Claude's review fixes (2026-12-18)

1. **Python daemon accepts `--ohfd` / `--no-ohfd` / `--ohfd-center-hz` / `--ohfd-save-captures`.**
   ohf-gui always passes them, so without parser entries `ohf-daemon` exited at startup. OHFD
   stays ohf-modemd-only and is ignored with a note. Tests:
   `test_python_daemon_accepts_supervisor_ohfd_flags` (Python) and
   `build_daemon_args_ohfd_tokens_match_python_parser` (`ohf-app`, pins the exact tokens).
2. **A refused overlapping TX reports itself.** The soundcard `transmit()` and
   `transmit_long_beacon()` now share `transmit_burst()`, which returns this call's own outcome.
   - An engine `transmit()` refused while a beacon is on air sets `last_tx_keyed = false`,
     `last_tx_aborted = true`, so `account_tx` retries it.
   - The beacon path never writes the shared `last_tx_*` flags.
   - The UDP backend gained `transmit_long_beacon()`, which returns false under TX Hold, instead
     of the `tx_fn` always returning true.
   - Tests: `refused_engine_tx_during_ohfd_beacon_reports_aborted_and_beacon_keeps_status`
     (`ohf-rig`, needs ALSA's `null` PCM and skips without it) and
     `ohfd_beacon_reports_tx_hold_and_keeps_engine_tx_status`.
3. **`OHFD_TX` goes through `OpenHFLinkEngine::check_ohfd_tx_allowed()` and identifies only as this
   station.** The gate checks unattended mode, TX Hold, a transmitter already active, an idle link,
   no busy-held TX, a busy channel, and the bandplan policy for a narrow emission at the beacon
   carrier. The callsign (plus any `ExtendedCall` suffix) must be the local callsign or a
   registered alias (`is_own_base_callsign`). Test:
   `ohfd_tx_identifies_only_as_own_station_and_requires_idle_link` (`ohf-modemd`).
4. **`with_extended_timeout` no longer panics when `--tx-timeout` > 125 s.** It uses
   `min(125).max(max_tx_sec)`. Test: `watchdog_extended_timeout_with_tot_above_125s_keeps_configured_tot`.
5. **SSID callsigns.** `send_ohfd_payload` splits `NT7S-7` into `callsign: "NT7S"`, `ssid: 7`
   (`split_callsign_ssid`). The daemon parses `BASE-SSID` with `CallsignAddress::parse`, and an
   explicit `ssid` field still overrides it. Test: `ohfd_tx_splits_station_ssid_into_native_field`.
6. **`save_captures` works.** Each scan writes a rolling capture to `<log_dir>/ohfd_debug/`, pruned
   to `MAX_DEBUG_CAPTURES`, and shares `write_ohfd_capture()` with `OHFD_DUMP_CAPTURE`. Test:
   `save_captures_writes_rolling_scan_windows`.
7. **Dedup uses a 3 Hz carrier tolerance (`OhfdDedup`)** instead of rounded 2 Hz buckets, which
   re-reported a frame whenever rescan jitter crossed a bucket edge. Test:
   `dedup_suppresses_rescan_jitter_across_bucket_edges_but_keeps_distinct_frames`.
8. **`ohfd_payload_from_json` is strict.** Missing or `null` fields take their defaults, but wrong
   types and out-of-range values are errors; nothing is clamped or masked. Test:
   `ohfd_payload_from_json_rejects_out_of_range_and_mistyped_fields`.

**Rules for OHFD:**
- Anything that keys the transmitter outside the engine's own TX path must pass
  `check_ohfd_tx_allowed` (or an equivalent engine gate) and must identify as this station.
- Never read the shared `last_tx_*` flags for a transmission made on a thread other than the
  engine's. Use the per-call `BurstOutcome`.
- Every new daemon CLI flag that `build_daemon_args` emits needs a matching (possibly ignored)
  entry in `modem/open_hf_l2/cli.py`.

## v0.6.0 iGate fan-out (`ohf-igate`, PR #87, `feat/v0.6.0-igate`)

### Claude's review fixes (2026-12-18)

1. **APRS-IS sources must be APRS-IS-valid.** `aprs_is_callsign` (alphanumerics and `-`, 9
   characters at most) is used for OHFD sources, TNC2 relay sources and the igate's `qAO` call.
   Portable (`NT7S/P-11`) and long calls are skipped instead of being sent, dropped by the server
   and still counted. ExtendedCall status text uses `full_callsign`, which already has the suffix.
   Test: `aprs_sources_aprs_is_would_reject_are_skipped`.
2. **No Mic-E relay.** `StreamId::Aprs` carries only the info field and the relay writes
   `APOHF1` as the destination, so `` ` `` / `'` frames are rejected. Test:
   `mic_e_tnc2_frames_are_not_relayed`.
3. **`TcpAprsIsTransport` drains server lines before each send.** EOF, a read error, or more
   than 90 s of silence drops the connection, so the next packet goes out on a fresh login. Test:
   `tcp_transport_reconnects_after_server_close_without_losing_the_next_packet`.
4. **Fan-out dedup is per sink and includes `seq`.** The key is `(sink, call, schema, seq,
   band)`. Distinct balloon frames inside 120 s are all delivered, and a sink that failed is
   retried even if another sink accepted the frame. Tests:
   `distinct_seq_frames_inside_window_are_all_delivered`,
   `failed_sink_is_retried_even_when_another_sink_accepted`.
5. **Live callsign.** `IgateConfig::callsign_source` (the engine's `local_callsign`) is read per
   message, and a change re-logs APRS-IS (`AprsIsTransport::set_login_callsign`). The OHFD
   reporter callsign is also read per decode. Test: `live_callsign_change_updates_login_and_qao_path`.
6. **SondeHub `datetime` is the frame start.** `ServerEvent::OhfdRx` / `OhfdDecodeEvent` gained
   `frame_start_utc`, estimated from `start_sec` and the scan window end and rounded to the
   second. `time_received` stays the decode time. Tests: `frame_start_utc_backs_off_from_window_end_and_rounds_to_second`
   and the SondeHub payload test.
7. **The passcode status comes from the daemon.** `LinkStatus::igate_aprs_passcode_set` and an
   igate pause notice in `igate_last_error` are set by `L2ApiServer::set_igate_daemon_status`.
   GUI and TUI use `ohf_app::config::aprs_passcode_status`, and `aprs_passcode_env_set`, which read
   the client's environment, is gone. `OHF_APRS_PASSCODE` and the flags are documented in
   `modemd.env.example` and `docs/08-operator-setup-guide.md` (section H). Tests:
   `link_status_reports_daemon_igate_passcode_and_pause_reason`,
   `aprs_passcode_status_uses_daemon_report_not_client_env`.

**Rules for `ohf-igate`:**
- Never count an upload as sent if the destination will reject it. Validate it against that
  network's rules before sending.
- Anything that depends on the station callsign must read it live, because it changes with TNC
  `MYCALL`.
- Secrets live only in the daemon's environment. Clients learn their state from `LINK_STATUS`,
  never from their own environment.

## PR #90 (`fix/v0.6.0-qsy-acm-coaching`): Claude's review fixes (2026-12-19)

1. **Wide control gear G0 is kept.** `reset_wide_acm_locked` maps only `N1`/`N2`/`N3` to G1,
   like Rust startup and Python `set_narrow_only(False)`. `GearId::is_narrow()` also counts G0,
   so don't use it to decide what is valid on the wide ladder. Test:
   `wide_reset_keeps_configured_g0_control_gear_and_maps_n_gears_to_g1`.
2. **A redundant BW500 keeps the narrow ACM position.** The Rust #89 test and the Python test
   now cover a second `set_narrow_only(true)` while already narrow.
3. **`regulatory_abort` sessions are not completed** in `SessionEfficiencySummary`. Test:
   `regulatory_abort_session_is_not_completed`.
4. **Docs.** The QSY `fallback_sec` default is 30 s in `docs/06` and `docs/16`.
5. **Not changed:** the "replaced" end reason. The engine clears `last_disconnect_reason` at
   every new session, so when the monitor misses IDLE between sessions the real reason is
   already gone. "replaced" is the most it can know.

## PR #92 (`fix/v0.6.0-beta3-m9ian-findings`): Claude's review fixes (2026-12-19)

1. **Rail-clip detector rewritten (`ohf-rig/src/rail_clip.rs`, Python `rig_io.detect_upstream_rail_clipping`).**
   The first version false-positived on 426 of 2000 clean 16-bit sines, and on 293 of 400 at 1500 Hz.
   - The new test counts samples within half an LSB of each polarity's peak against an equally
     wide band just below it, `max(5% RMS, 3 LSB)`. The window counts as clipped at 20+ rail
     samples and a ratio of 2.5 or more.
   - Windows with 95% or more of their energy in the 4 strongest spectral peaks are skipped
     (`skipped_tonal`). A quantized tone whose period is a whole number of samples has too few
     distinct values for any histogram test, so a clipped *pure* tone is deliberately not
     reported.
   - Results: 0 false positives on 4,400 clean tones, noise and tone mixes, and 0 misses on 80
     clipped-noise cases from 1 to 3 sigma, at 48 and 44.1 kHz.
   - **Post-review fix (Gemini):** Normalized `near_rail_samples` by `eff_bins = max(width / LSB_16, 1.0)`
     so the 1-LSB rail bin compares apples-to-apples against the 18–21-LSB near-rail band. Without
     normalization, M9IAN's real ~2.3σ WAVs scored 0.47–0.97× (5/5 missed); with it, 5/5 caught
     (9.67–15.23×) and 0/5 GM0DYU false positives (`rail = 2`).
   - The detector moved from `ohf-l2` to `ohf-rig`, where `realfft` already lives, so `Cargo.lock`
     is unchanged. `RxRailClipReport` / `RxAudioProbe` stay in `ohf-l2`.
   - Tests: `clean_tones_and_noise_are_never_reported_as_upstream_clipping`,
     `attenuated_clipped_noise_is_detected_at_48k_and_44k1`,
     `m9ian_level_2p6_sigma_clipped_noise_is_detected`,
     `tone_dominated_windows_are_skipped_not_judged`, `python_parity_vector_counts_match`
     (expects rail 1149 / near-rail 142, `density_ratio > 150.0`, asserted in Python too), and
     Python `test_upstream_rail_clipping_detector_pr92`.
2. **The probe reads raw device samples.** `SoundcardRigBackend` fills the probe buffer from
   `mono_samples` before the `SincResampler`, because resampling rings around flat tops: 20 of 20
   clipped 44.1 kHz captures were missed after resampling. The cpal callback wiring has no
   automated test, since it needs a capture device.
3. **Python parity.** Python has `BaseRigBackend.probe_rx_audio` and `_RxHealthMixin.probe_rx_audio`
   / `_clip_probe_feed`, and `cli.py` reports `clipping_upstream` with the same log fields. Test:
   `test_probe_rx_audio_reports_rail_clip_from_raw_blocks_pr92`.
4. **The QSY retry counts from the end of `QSY_REQ` TX.** `rearm_qsy_proposal_after_req_tx_locked`
   runs when a REQ finishes transmitting (matching `req_qid == qid`). It sets the next retry, and
   a deadline of at least one retry interval, from that point. A due retry is postponed while the
   previous REQ is still queued (`qsy_req_still_queued_locked`), and skipped when `< retry_sec`
   remains before `deadline` so retry #2 isn't abandoned mid-TX. Tests:
   `qsy_retry_waits_for_queued_req_and_rearms_from_req_tx_end`, and the integration test
   `qsy_proposal_on_n1_control_gear_waits_past_wide_deadline`, which covers the engine wiring of
   `qsy_proposal_timing`.
5. **Docs.** `docs/08` section 8 documents the HARD-CLIPPED upstream warning and `rail_check: skipped_tonal`.

## PRs #91–#96, #98 (v0.6.0-beta.3 release batch): Claude's review fixes (2026-12-19)

1. **PR 95: the Windows daemon job no longer kills on close.** With `KILL_ON_JOB_CLOSE`, a crashed
   or force-killed `ohf-gui` closed the job and the daemon's stdin together, so `ohf-modemd` was
   terminated before its stdin-EOF dead-man could drop PTT (a CAT-keyed rig stuck on the air). The
   job now has no limit flags (`daemon_job_limit_flags`). `SupervisedDaemon::stop` calls
   `TerminateJobObject` only after the 4 s graceful stop times out. The daemon's managed `rigctld`
   is still in the daemon's own kill-on-close job. Test:
   `daemon_job_is_not_kill_on_close_so_stdin_deadman_can_unkey` (the Windows calls themselves are
   untested on Linux CI).
2. **PR 93: abort-retry deferral now in Python too.** `_service_abort_retries` skips while
   `_in_flight` is set, like Rust. This cannot starve retries: `run_tick` / `_run_tick` handle the
   SACK (clearing in-flight) before the retry check, and arm the next data frame later in the
   same tick. Test: `test_abort_retries_defer_while_in_flight_is_active_pr93`.
3. **PR 91: Python 30 m calling dial is 10.145 MHz**, matching Rust. Test:
   `test_band_calling_freqs_match_rust_ohf_rig_table_pr91` parses the Rust
   `BAND_CALLING_FREQS_HZ` and compares the whole table. The ohf-bench scenarios still simulate at
   10.133 MHz; that is a valid 30 m frequency, not a calling preset.
4. **PR 93: BUSY guard band.** `sync_busy_ohfd_guard` pushes the exclusion to the backend only
   when it changes (`applied_busy_exclude`). Previously every `emit_status` locked the BUSY
   detector. `effective_busy_exclude_band` also drops the exclusion when a narrow slot's signal
   (±200 Hz) overlaps the guard band, so that slot is never BUSY-blind. The default slots keep the
   guard. Test: `busy_ohfd_guard_is_pushed_only_on_change_and_never_blinds_an_overlapping_slot`.
5. **PR 93: the OHFD pause check is cheap.** `ohf-modemd` polls
   `OpenHFLinkEngine::ohfd_scans_should_pause` (one state lock plus the RX-health snapshot) instead
   of `get_status()` on every audio block. Test:
   `ohfd_scans_should_pause_matches_link_status_predicate`, an equivalence test; the per-block
   saving itself has no test.
6. **PR 93: new `UiFeature::PerBandTxGain`**, wired in `GuiParity` and `TuiParity`.

**Deliberate Rust/Python difference (documented):** the narrow-mode OHFD BUSY exclusion is
Rust-only, because the Python reference has no OHFD receiver. It is commented in
`effective_busy_exclude_band` (ohf-l2) and `ChannelBusyDetector` (`rig_io.py`).

## PR #100 (v0.6.0-beta.4 OHFD drive backoff / payload power / Stop TX): Claude's review fixes (2026-12-19)

1. **OHFD abort is beacon-scoped and never lost before keying.** `OhfdTxFn` now takes the
   beacon's own abort flag (`OhfdService::tx_abort_flag`, reset by `try_begin_tx`). The soundcard
   `transmit_long_beacon(audio, abort)` re-checks it when `transmit_burst` claims the transmitter,
   after publishing `beacon_owns_tx`; `OHFD_ABORT` sets the flag first, then calls
   `SoundcardRigBackend::abort_long_beacon`, which only acts while `beacon_owns_tx` is set (so it
   can never abort an engine L2 frame) and never touches the engine's `last_tx_*` flags. Tests:
   `ohfd_abort_is_scoped_to_the_beacon_and_never_lost_before_keying_pr100` (ohf-rig; skips if the
   ALSA `null` device is missing) and `ohfd_abort_stops_active_tx_and_rejects_when_idle` (modemd).
2. **UDP backend models OHFD air time.** `UdpAudioBackend::transmit_long_beacon` holds `tx_active`
   for the frame's real duration (polling the abort flag, TX Hold and shutdown every 20 ms) and
   delivers the audio only afterwards; an abort drops the frame undelivered. Engine transmits are
   refused as "not keyed, aborted" (retried) while a beacon is on air, as on the soundcard backend.
   Test: `ohfd_beacon_holds_air_time_and_abort_drops_it_pr100`.
3. **Older daemons cannot silently ignore the backoff.** New `LinkStatus.ohfd_tx_backoff_supported`
   (set by `decorate_status` when OHFD is active, serde default `false`). `send_ohfd_payload` refuses
   a non-zero backoff to a daemon that does not advertise it, with a notice (0 dB still goes out).
   Tests in `ohfd_tx_splits_station_ssid_into_native_field` (ohf-app) and
   `ohfd_tx_applies_tx_backoff_db_and_rejects_invalid_values` (modemd).
4. **Python `file_transfer.py` received names match Rust `sanitize_filename`** (split on `/` and
   `\`, reject `.`/`..`), for saved files and FILE_RX events. Test:
   `test_file_rx_sanitizes_windows_paths_like_rust_pr100` (test_m3_review_hardening).
5. **New `UiFeature` variants** `OhfdTxDriveAndPower`, `OhfdTxAbort`, `RigNominalPower`, wired in
   `GuiParity` and `TuiParity` (TUI rig power is the existing Tab 5 TX Power (dBm) field).
6. **Status poll sees OHFD changes.** The poll loop fingerprints the *decorated* status
   (`poll_status_and_key`), and the fingerprint now includes `ohfd_tx_active`, `ohfd_tx_count`,
   `ohfd_rx_count` and `ohfd_last_error`, so TX ACTIVE / Stop TX update within one 1 s poll.

## Ground rules that apply to all of the above

- **GUI ↔ TUI parity contract (`ohf-app/src/parity.rs`):** Keep all protocol, state, formatting, and business logic in `ohf-app` (`AppController` + `AppState`), never in `ohf-gui` or `ohf-tui`. Whenever you add a new operator-facing capability, add a variant to `UiFeature` in `ohf-app/src/parity.rs`: both `ohf-gui` (`GuiParity`) and `ohf-tui` (`TuiParity`) implement `FrontendParity` with exhaustive `match` statements (no `_ =>` wildcard), so the compiler enforces wiring the feature into both frontends (or explicitly opting out as `FeatureSupport::GuiOnly` with rationale for visual-only features like PNG preview / GPU scatter plots).
- Keep Rust and Python behaviour identical unless a difference is deliberate; if it is, comment it in both places and record it here.
- Every fix gets a regression test that fails without the fix.
- Before calling an item done: run `test --workspace` and workspace clippy on `random`; run the Python suites `test_phase3.py`, `test_wave1_safety_compliance.py`, `test_wave2_l2_reliability.py`, `test_wave4_l2_v2.py`, `test_header_consistency.py`, `test_m2_review_hardening.py` and `test_m3_review_hardening.py` locally; and sync `Cargo.lock` if dependencies changed.
