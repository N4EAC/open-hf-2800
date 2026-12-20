# Daemon IPC & High-Refresh Telemetry Protocol (`ohf-proto` v1)

This specification freezes the local and LAN IPC contract between the **`open-hf-2800`** modem daemon (`ohf-modemd`, plus backward compatibility with the Phase 3 Python `ohf-daemon`) and native operator clients (`ohf-gui`, `ohf-tui`, scripts, and external ham tools).

---

## 1. Transport Architecture & Ports

| Channel | Default Bind | Wire Format | Purpose |
| :--- | :--- | :--- | :--- |
| **L2 Control & Events** | `127.0.0.1:7350` | UTF-8 JSON-lines (`\n`) | Session control, streams, datagrams, rig/audio config, link telemetry, file RX events. 100% backward-compatible with Phase 3 clients. |
| **Binary Telemetry (`OHFT`)** | `127.0.0.1:7351` | Framed little-endian binary | High-refresh (30–240 Hz) waterfall FFT rows, RX/TX audio meters, equalized constellations, and decoded waterfall callsign tags. |
| **Winlink / Pat TNC Shim** | `127.0.0.1:8300` / `:8301` | VARA-HF ASCII control + raw B2F TCP | Drop-in Pat / Winlink Express P2P & `linbpq` gateway bridge (`StreamID.WINLINK = 5`). |
| **KISS-over-TCP** *(optional)* | `127.0.0.1:8100` | Standard KISS (`0xC0` framed) | Maps KISS UI frames 1:1 onto FEC-only `StreamID.KISS = 12` datagrams (`--kiss-port 8100`). |

> **Backpressure Isolation:** The binary telemetry socket is strictly **loss-tolerant (drop-oldest per subscriber)**. A slow or minimized GUI client must never block the real-time 48 kHz audio callback, preamble detector, or ARQ state machine.

---

## 2. Supervised Local Daemon Lifecycle (`--supervised`)

When `ohf-gui` launches a local `ohf-modemd` child process:

1. `ohf-gui` spawns `ohf-modemd --supervised --api-port 0 --telemetry-port 0 ...` with an open pipe on `stdin` and `stdout`.
   - Passing port `0` asks the OS to assign an ephemeral free port (preventing conflicts if a second instance or standalone gateway is running).
2. Once sockets are bound and the audio engine is ready, `ohf-modemd` emits exactly one readiness line on `stdout`:
   ```text
   OHF_READY {"api_port":7350,"telemetry_port":7351,"winlink_ctrl_port":8300,"winlink_data_port":8301,"kiss_port":null,"pid":12345,"version":"0.5.0-beta.1"}
   ```
3. **Fail-Safe Dead-Man's Switch:** Under `--supervised`, `ohf-modemd` watches `stdin` for EOF (in addition to `PR_SET_PDEATHSIG(SIGTERM)` on Linux and a Windows `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE` handle). If the GUI exits or crashes, `ohf-modemd` immediately unkeys PTT, flushes logs, and exits within 100 ms. The independent hardware-timeout **`PttWatchdog`** remains active inside `ohf-modemd` at all times.
4. **Remote Mode:** Clients connecting to a remote `ohf-modemd` (e.g., on a headless Raspberry Pi over LAN/Tailscale) skip local spawning and connect directly to `<host>:<api_port>` and `<host>:<telemetry_port>`.

---

## 3. L2 Control & Events (`:7350`, JSON-Lines)

Every message is a single UTF-8 JSON object terminated by `\n`.
- **Command responses** always contain `"ok": true|false` (and `"error": "..."` on failure).
- **Asynchronous server events** always contain `"event": "<NAME>"` and never contain `"ok"`.
- On TCP connect, the daemon immediately pushes one `LINK_STATUS` snapshot.

### 3.1 Phase 3 Core Commands (Preserved Verbatim)

| `cmd` | Key Request Fields | Response Fields |
| :--- | :--- | :--- |
| `STATUS` | *(none)* | `ok`, `event: "LINK_STATUS"`, full status object |
| `CONNECT` | `peer`, optional `gear`, `carrier_hz` | `ok`, `cmd` |
| `DISCONNECT` | *(none)* | `ok`, `cmd` |
| `STREAM_OPEN` | `stream_id`, `name`, `compressible`, `urgent`, `resume_offset` | `ok`, `cmd` |
| `STREAM_DATA` | `stream_id`, `data_b64`, `fin`, optional `urgent`, `compressible` | `ok`, `cmd`, `tx_buf_bytes` |
| `STREAM_RESUME` | `stream_id`, `rx_offset` | `ok`, `cmd` |
| `DGRAM_TX` | `dst`, `data_b64`, optional `gear`, `stream_id`, `seq`, `rv`, `ack_req`, `carrier_hz`, `backoff_ms` | `ok`, `cmd`, `seq` |
| `DGRAM_CANCEL` | *(none)* | `ok`, `cmd`, `cancelled` |
| `SET_MONITOR` | `enabled: bool` | `ok`, `cmd`, `monitor_dgrams` |
| `SET_IGNORE_BUSY` | `enabled: bool` *(rejected in `--unattended`)* | `ok`, `cmd`, `ignore_busy` |
| `GET_HEARD` | optional `max_age_sec` | `ok`, `cmd`, `heard: [...]` |
| `BEACON_TX` | optional `grid`, `pwr_dbm`, `caps`, `narrow`, `carrier_hz` | `ok`, `cmd`, `beacon_seq` |
| `BEACON_CONFIG` | `grid`, `pwr_dbm`, `interval_sec`, `caps`, `narrow`, `carrier_hz` | `ok`, `cmd`, `config` |
| `SET_FREQ` / `QSY` | `freq_hz: float \| null`, `freq_mhz: float`, or `freq: str \| float` (e.g. `"40m"`, `"14.145"`) | `ok`, `cmd`, `freq_hz`, `source` |
| `ID_NOW` | optional `text`, `cw: bool` | `ok`, `cmd` |

### 3.2 Phase 4 / `v0.5.0` Control, Safety & Setup Commands (Additive)

| `cmd` | Key Request Fields | Response / Behavior |
| :--- | :--- | :--- |
| `ABORT` | *(none)* | Immediately cancels active TX, connect attempts, retries, pending queues, and CW ID; returns to `IDLE`. |
| `SET_CW_ID` | `enabled: bool` | Enables or disables raised-cosine audio CW ID (EOT + periodic 10-minute § 97.119). |
| `SET_TX_HOLD` | `enabled: bool` | Pauses all TX (aborting any in-progress burst and holding queued items until released). |
| `TX_CANCEL` | optional `seq`, `kind` | Cancels one queued/held TX item (or all pending items when omitted). |
| `SET_BUSY_SETTINGS` | optional `sensitivity` (`"normal"` \| `"low"`), `extra_offset_db` | Updates live `fix11` BUSY detector preset and dB offset trim. |
| `SET_TX_EXPIRE` | `tx_expire_sec: float \| null` (`0`/null = never) | Sets live auto-expiry timeout for BUSY/TX-Hold-deferred items. |
| `LIST_AUDIO` | *(none)* | `inputs: [{id, name, is_default, sample_rates, hostapi, index}]`, `outputs: [...]` |
| `LIST_SERIAL` | *(none)* | `ports: [{port, description, vid, pid}]` |
| `PTT_TEST` | `duration_ms` (clamped `100..=1000`) | Momentarily keys PTT for hardware verification without audio; rejected if `--unattended`, `TX Hold`, or active TX. |
| `SET_TX_GAIN` | `gain: float` | Live-updates digital TX drive gain (`0.05..=1.0`). |
| `CALIBRATE_TX` | `mode: "tone" \| "burst_g4" \| "stop"`, optional `duration_sec`, `gain` | Generates a controlled 1,500 Hz tone or `G4` test burst for Zero-ALC transmitter calibration; automatically unkeys on expiry or `mode: "stop"`. Rejected in `--unattended` or `TX Hold`. |
| `SET_WATERFALL_FPS` | `fps` (clamped `15..=240`) | Updates the sliding-STFT hop interval on the `:7351` telemetry tap. |
| `STREAM_ABORT` *(v0.5.3)* | `stream_id`, optional `direction: "tx" \| "rx"` (default `"tx"`), optional `reason` | Aborts an active file/stream transfer without dropping the QSO (gated by `FLAG_STREAM_ABORT_CAP` handshake). |
| `SET_NARROW_SLOTS` *(v0.5.2)* | `slots_hz: [float, ...]` | Replaces the active 500 Hz narrow RX monitor slot centers (rejected if removing an active session's slot). |
| `SET_PROFILE` / `SET_ENFORCE_BANDPLAN` *(v0.5.2)* | `profile_id` / `enabled: bool` | Switches the active regional bandplan TOML profile or toggles strict advisory bandplan enforcement. |
| `JOIN_TALKGROUP` / `LEAVE_TALKGROUP` *(v0.5.2)* | `group` (e.g. `"#PNWNET"`) | Subscribes or unsubscribes a named `#TALKGROUP` roundtable channel. |
| `SET_RELAY` / `RELAY_LAST` *(v0.5.2)* | `enabled: bool` / optional `group`, `text` | Controls attended-only 1-hop skip-zone relay (`StreamId::Relay = 14`; hard-blocked in `--unattended`). |
| `BULLETIN_SEND` / `BULLETIN_REQ_FILLS` / `BULLETIN_SEND_FILLS` *(v0.5.2)* | `bulletin_id`, `name`, `data_b64`, `missing_blocks` | Sends or requests missing-block fills for FLAMP-style multicast bulletins (`StreamId::Bulletin = 13`, ≤ 64 KiB). |
| `QSY_PROPOSE` / `QSY_RESPOND` / `QSY_CANCEL` / `SET_QSY_CONFIG` *(v0.5.2)* | `target_freq_hz`, `accept: bool`, `fallback_sec`, `auto_bands` | Orchestrates fail-safe 2-phase coordinated CAT QSY (`QSY_REQ` / `QSY_ACK`) with atomic fallback rollback. |
| `SET_OHFD_CONFIG` *(v0.6.0)* | optional `enabled: bool`, `center_hz: float` (`400..=3200`), `save_captures: bool` | Updates live `OHFD30/60/120` background receiver & narrow-mode BUSY guard band; changing `center_hz` by `> 0.5 Hz` resets the RX ring. See [docs/21](21-ohfd-deep-snr-and-igate-guide.md). |
| `OHFD_TX` *(v0.6.0)* | `tier` (`"OHFD30"`\|`"OHFD60"`\|`"OHFD120"`), optional `callsign`, `ssid`, `grid`, `power_dbm`, `seq`, `schema` (`0..=7`), `payload`, `offset_hz`, `tx_backoff_db` (`0..=30`) | Transmits an asynchronous `OHFD` burst (requires idle link, clear BUSY, attended mode, own base callsign, and bandplan clearance; scales OHFD audio by `10^(-tx_backoff_db/20)` without changing normal `tx_gain`; extends PTT TOT temporarily up to `125 s`). |
| `OHFD_ABORT` *(v0.6.0)* | *(none)* | Immediately aborts an in-progress `OHFD` transmission and unkeys PTT without latching global TX Hold. |
| `OHFD_DUMP_CAPTURE` *(v0.6.0)* | *(none)* | Writes the rolling 800 Hz baseband ring buffer to `<log_dir>/ohfd_debug/ohfd_window_800hz_*.{cf32,json}` (pruned to newest 3). |
| `SHUTDOWN` | *(none)* | Unkeys PTT cleanly, sends § 97.119 EOT ID if required, flushes logs, and exits daemon. |

*Note: All boolean and numeric request fields are strictly typed in both `ohf-modemd` and `ohf-daemon`; lines exceeding `32 MiB` are rejected and disconnected.*

### 3.3 Asynchronous Server Events (`:7350`)

- **`LINK_STATUS`**: Full snapshot matching Phase 3 `OpenHFLinkEngine.get_status()` (`callsign`, `state`, `peer`, `session_id`, `last_disconnect_reason`, `tx_gear`, `tx_bps`, `narrow_only`, `narrow_locked`, `unattended`, `regulatory_blocks`, `channel_busy`, `ignore_busy`, `session_carrier_hz`, `narrow_slots_hz`, `monitor_dgrams`, `dial_freq_hz`, `rx_snr_db`, `rx_evm_db`, `tx_check`, `rx_cfo_hz`, `hum_freq_hz`, `delay_spread_ms`, `doppler_coherence`, `tx_queue_bytes`, `pending_dgrams`, `pending_beacons`, `heard_count`, `in_flight_seq`, `in_flight_rv`, `frames_tx`, `frames_rx`, `harq_repairs_tx`, `harq_repairs_rx`, `bytes_tx_app`, `bytes_rx_app`, `bytes_tx_wire`, `stream_tx_acked`, `stream_tx_queued`, `stream_tx_unacked`, `capabilities`, `peer_capabilities`, `beacon_enabled`, `beacon_grid`, `beacon_interval_sec`, `id_count`, `id_due_in_sec`, plus `v0.6.0` OHFD/iGate status fields `ohfd_enabled`, `ohfd_center_hz`, `ohfd_rx_count`, `ohfd_tx_count`, `ohfd_tx_active`, `ohfd_tx_backoff_supported` (daemon applies `OHFD_TX.tx_backoff_db`; clients refuse a backed-off OHFD TX when it is `false`), `ohfd_last_scan_ms`, `ohfd_last_error`, `ohfd_log_path`, `igate_active`, `igate_aprs_sent`, `igate_sondehub_sent`, `igate_psk_forwarded`, `igate_last_error`, `igate_aprs_passcode_set`).
- **`STATE`**: `{event:"STATE", state, peer}`
- **`STREAM_DATA`**: `{event:"STREAM_DATA", stream_id, offset, data_b64, fin}`
- **`STREAM_RESUME_REQ`**: `{event:"STREAM_RESUME_REQ", stream_id, rx_offset}`
- **`STREAM_ABORT`** *(v0.5.3)*: `{event:"STREAM_ABORT", stream_id, direction, reason, peer}`
- **`DGRAM_RX`**: `{event:"DGRAM_RX", src, dst, addressed_to_us, stream_id, seq, gear, snr_db, evm_db, cfo_hz, carrier_hz, rf_freq_hz, delay_spread_ms, coherence, data_b64}`
- **`DGRAM_ACK`**: `{event:"DGRAM_ACK", src, seq, snr_db, evm_db, rec_gear}`
- **`BEACON_RX`**: `{event:"BEACON_RX", src, grid, pwr_dbm, caps, caps_names, beacon_seq, gear, snr_db, evm_db, carrier_hz, rf_freq_hz, delay_spread_ms, coherence}`
- **`SPOT_RX`**: Unified propagation spot emitted on every valid decoded burst.
- **`FILE_RX`**: `{event:"FILE_RX", phase:"start"|"progress"|"complete"|"aborted"|"error", name, size, sha256, bytes_rx, pct, path, sha_ok, snr_db, peer}`
- **`BULLETIN_RX`** *(v0.5.2)*: `{event:"BULLETIN_RX", phase, bulletin_id, sender, name, blocks_rx, total_blocks, path, sha_ok}`
- **`QSY`** *(v0.5.2)*: `{event:"QSY", phase, target_freq_hz, origin_freq_hz, peer, reason}`
- **`WINLINK_STATUS`** *(Phase 4)*: `{event:"WINLINK_STATUS", enabled, control_port, data_port, client_connected, mycall, bw_hz, buffer_bytes}`
- **`OHFD_RX`** *(v0.6.0)*: `{event:"OHFD_RX", ts_utc, frame_start_utc, tier, src, ssid, full_callsign, grid, power_dbm, seq, schema, payload, carrier_hz, rf_freq_hz, snr_2500_db, drift_hz_per_min, decoder_stage, raw_hex}`
- **`OHFD_WATERFALL_ROW`** *(v0.6.0)*: `{event:"OHFD_WATERFALL_ROW", center_hz, span_hz, row_sec, bins_u8}` (`256` bins covering `200 Hz` at `0.78125 Hz/bin`, emitted at `1 Hz` for zoomed slow waterfalls).
- **`DAEMON_ALERT`** *(Phase 4)*: `{event:"DAEMON_ALERT", level:"info"|"warn"|"error", code, message}` (e.g., audio device disconnect, CAT poll failure, TOT tripped, regulatory band block).

---

## 4. Binary Telemetry Stream (`:7351`, `OHFT` v1)

All multi-byte integers and IEEE-754 floats are **little-endian**.

### 4.1 Common 16-Byte Packet Header

| Offset | Size | Type | Field | Description |
| :---: | :---: | :--- | :--- | :--- |
| `0` | 4 | `[u8; 4]` | `magic` | ASCII `"OHFT"` (`0x4F, 0x48, 0x46, 0x54`) |
| `4` | 1 | `u8` | `version` | Protocol version = `1` |
| `5` | 1 | `u8` | `msg_type` | Message type ID (see table below) |
| `6` | 2 | `u16` | `flags` | Type-specific flags (0 if unused) |
| `8` | 4 | `u32` | `seq` | Monotonic per-connection sequence counter |
| `12` | 4 | `u32` | `payload_len` | Byte length of payload immediately following header (max `65536`) |

### 4.2 Message Payloads

#### `0x10` — `CLIENT_HELLO` (Client → Daemon, optional on connect)
| Offset | Size | Type | Field |
| :---: | :---: | :--- | :--- |
| `0` | 2 | `u16` | `requested_fps` (`0` = keep daemon default, else `15..=240`) |
| `2` | 2 | `u16` | `subscribe_mask` (`bit0=FFT_ROW`, `bit1=CONSTELLATION`, `bit2=WATERFALL_TAG`, `bit3=AUDIO_METER`; default `0x000F`) |

#### `0x01` — `FFT_ROW` (Daemon → Client, 30–240 Hz)
Produced from a 48,000 Hz sliding overlapped **4096-point Blackman-Harris real FFT** (`11.71875 Hz/bin`, default `bin_start = 0`, `n_bins = 308` covering `0..3609 Hz`).

| Offset | Size | Type | Field | Description |
| :---: | :---: | :--- | :--- | :--- |
| `0` | 8 | `u64` | `ts_us` | Monotonic daemon timestamp in microseconds |
| `8` | 4 | `u32` | `fs_hz` | Audio sample rate (`48000`) |
| `12` | 2 | `u16` | `fft_size` | FFT size (`4096`) |
| `14` | 2 | `u16` | `bin_start` | Starting FFT bin index (`0`) |
| `16` | 2 | `u16` | `n_bins` | Number of magnitude bins following (`308`) |
| `18` | 1 | `u8` | `state_flags` | `bit0=PTT`, `bit1=BUSY`, `bit2=RX_SYNC`, `bit3=RX_CLIP`, `bit4=NARROW_ONLY`, `bit5=TX_CALIBRATE` |
| `19` | 1 | `u8` | `reserved` | `0` |
| `20` | 4 | `f32` | `rx_rms_dbfs` | Short-window RX audio RMS level (dBFS) |
| `24` | 4 | `f32` | `rx_peak_dbfs` | Short-window RX audio peak level (dBFS) |
| `28` | 4 | `f32` | `tx_rms_dbfs` | Active TX audio RMS level (`-120.0` while RX) |
| `32` | `n_bins` | `[u8]` | `bins` | Quantized bin magnitude: `dBFS = -120.0 + 0.5 * bin_u8` (`-120.0..+7.5 dBFS`) |

- Total size for 308 bins: `16 (hdr) + 32 + 308 = 356 bytes` → **21.4 KB/s @ 60 Hz**, **42.7 KB/s @ 120 Hz**, **51.3 KB/s @ 144 Hz**.

#### `0x02` — `CONSTELLATION` (Daemon → Client, emitted on burst decode)
| Offset | Size | Type | Field | Description |
| :---: | :---: | :--- | :--- | :--- |
| `0` | 8 | `u64` | `ts_us` | Decode timestamp (µs) |
| `8` | 1 | `u8` | `gear_idx` | Wire gear index (`0..=10`: `G0..G7`, `N1..N3`) |
| `9` | 1 | `u8` | `rv` | HARQ redundancy version (`0..=3`) |
| `10` | 2 | `u16` | `n_pts` | Number of `(I, Q)` pairs following (capped at `512`) |
| `12` | 4 | `f32` | `carrier_hz` | Burst audio carrier frequency (Hz) |
| `16` | 4 | `f32` | `snr_db` | Estimated SNR (dB, 2.5 kHz ref) |
| `20` | 4 | `f32` | `evm_db` | Post-equalizer EVM (dB) |
| `24` | `4*n_pts` | `[(i16,i16)]` | `pts` | Equalized symbols in Q12 fixed-point (`val = q / 4096.0`, range `[-8.0, +8.0)`) |

#### `0x03` — `WATERFALL_TAG` (Daemon → Client, emitted on decoded burst/beacon)
| Offset | Size | Type | Field | Description |
| :---: | :---: | :--- | :--- | :--- |
| `0` | 8 | `u64` | `t_start_us` | Burst start timestamp (µs) |
| `8` | 8 | `u64` | `t_end_us` | Burst end timestamp (µs) |
| `16` | 4 | `f32` | `carrier_hz` | Audio center frequency (Hz) |
| `20` | 4 | `f32` | `bw_hz` | Occupied bandwidth (`2600.0` Wide or `450.0` Narrow) |
| `24` | 4 | `f32` | `snr_db` | Estimated SNR (dB) |
| `28` | 1 | `u8` | `gear_idx` | Wire gear index (`0..=10`) |
| `29` | 1 | `u8` | `tag_flags` | `bit0=BEACON`, `bit1=CRC_OK`, `bit2=NARROW`, `bit3=TO_US` |
| `30` | 1 | `u8` | `callsign_len` | UTF-8 byte length of `callsign` |
| `31` | 1 | `u8` | `label_len` | UTF-8 byte length of short annotation (`label`, e.g. `"CQ CN85"` or `"G4 +18dB"`) |
| `32` | `callsign_len` | `[u8]` | `callsign` | UTF-8 callsign string |
| `32+c` | `label_len` | `[u8]` | `label` | UTF-8 short tag string |

#### `0x04` — `AUDIO_METER` (Daemon → Client, 30 Hz lightweight meter tick)
| Offset | Size | Type | Field | Description |
| :---: | :---: | :--- | :--- | :--- |
| `0` | 8 | `u64` | `ts_us` | Timestamp (µs) |
| `8` | 4 | `f32` | `rx_rms_dbfs` | RX RMS (dBFS) |
| `12` | 4 | `f32` | `rx_peak_dbfs` | RX Peak (dBFS) |
| `16` | 4 | `f32` | `tx_rms_dbfs` | TX RMS (dBFS) |
| `20` | 4 | `f32` | `tx_peak_dbfs` | TX Peak (dBFS) |
| `24` | 1 | `u8` | `state_flags` | Same bitmask as `FFT_ROW.state_flags` |
| `25` | 3 | `[u8; 3]` | `reserved` | Zero-padded |
