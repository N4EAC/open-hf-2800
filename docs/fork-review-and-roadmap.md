# N4EAC fork review and improvement roadmap

Reviewed local commit `3b08883` (beta.4 cleanup commit), 2026-12-20. This is a source review and design proposal, not a measured performance comparison or a hardware diagnosis. No modem behavior was changed. Rust and Cargo are unavailable in this session, so builds and native tests were not run. The GitHub fork page could not be retrieved; findings refer to the local checkout. Treat repository documentation's performance figures as project claims until reproduced.

## Recommendation

Keep the Rust daemon, shared application layer, egui GUI, and ratatui TUI. Improve station setup and observable reliability first, then compare modem changes using the existing simulation and recorded-channel tools. A web UI rewrite would add scope without addressing audio discovery, receiver sensitivity, or radio integration.

The existing separation is useful: `ohf-phy` implements waveform processing; `ohf-l2` implements sessions, adaptation, and transfers; `ohf-rig` handles audio and CAT/PTT; `ohf-modemd` hosts the modem; `ohf-app` serves both interfaces. Preserve that boundary and over-the-air compatibility for the first improvements.

## Findings and priorities

| Priority | Finding | Evidence | Recommended action |
|---|---|---|---|
| P0 | Fork updates still use upstream releases | `native/crates/ohf-app/src/updater.rs` constants specify NT7S repository, release API, release page, and allowed download prefixes | Configure all update endpoints and allowlists together for N4EAC; update tests and packaging metadata. Verify fork prerelease selection before shipping. |
| P1 | Audio discovery equates default configuration success with direction capability | `ohf-rig/src/audio.rs::probe_audio_devices` discards default-config errors using `.ok()` | Preserve diagnostic errors and inspect supported configurations before declaring a direction unavailable. Do not add input-only devices to TX by name. |
| P1 | Stream opening also requires a default configuration before inspecting supported ranges | `audio.rs::pick_stream_config` returns on a default-config error | Allow valid supported ranges to supply the configuration; retain default as fallback. Coordinate this with discovery so a newly visible device can actually open. |
| P1 | No native TCI implementation found | Source search across `native`, `modem`, and `docs`; existing drivers are in `ohf-rig/src/ptt.rs` | Add a radio transport design and compatibility tests before exposing a TCI option. |
| P1 | Setup mixes essential audio routing with advanced operating policy | `ohf-gui/src/ui.rs::show_setup_tab`; supplied screenshot | Group station connection, audio, calibration, and advanced settings. Add actionable per-direction diagnostics. |
| P2 | Core files concentrate many responsibilities | GUI `ui.rs` has 6,759 lines; audio module 3,023; L2 `engine.rs` 13,823 | Extract focused panels and transport/state components as touched. Avoid a simultaneous engine rewrite. |
| P2 | Useful weak-channel infrastructure already exists | `ohf-l2/src/acm.rs`, `ohf-phy`, `ohf-bench/src/channel` and `harness/scenarios.rs` | Establish reproducible baselines, then optimize the dominant source of failed delivery. |

## Missing macOS DAX TX device

The screenshot shows **AetherSDR DAX 1** as an RX input and no AetherSDR output in the open TX picker. This confirms the displayed lists differ; it does not establish that this particular DAX endpoint is supposed to be duplex, that a separate TX endpoint is active, or that the GUI filtered it incorrectly.

The native probe enumerates CPAL devices and asks each for default input/output configurations. An output enters the list only if `default_output_config()` succeeds. Query errors disappear. Consequently, a genuinely input-only device and a driver/configuration query failure look the same to the operator. A duplex device also currently reports one rate selected from input first for both direction listings; the UI should not present that as verified TX capability.

Diagnosis sequence:

1. With the SDR application and its DAX routing enabled, inspect Audio MIDI Setup for a separate AetherSDR TX/output endpoint, its output channels, and active sample rate. Record SDR application and DAX driver versions.
2. Compare that inventory with `ohf-modemd --list-audio` from the same release as the GUI. If both omit the output, investigate the native audio/driver path before the picker.
3. Add an audio diagnostic report containing device name, direction, default-query result/error, supported configurations, and selected stream format/rate/channel count. Keep RX and TX independent.
4. Exercise startup, refresh after SDR startup, daemon restart, device disappearance/reappearance, and opening the selected output. Check both 48 kHz and any supported alternative rate.

Do not assume typing the RX name into TX creates an output. BlackHole is a possible routing component only when the SDR application actually consumes its output; it is not evidence that direct DAX support works.

Acceptance: an available output is discoverable and opens; input-only endpoints stay out of TX; failures explain the affected direction; a disappearing named TX device does not silently redirect RF audio to speakers. That last behavior must be verified rather than assumed from this review.

## TCI integration

Treat TCI as a station connection type, with control and audio capabilities represented separately. A CAT/PTT-only integration would not by itself provide TCI audio.

Before implementation, identify the intended SDR application's TCI protocol version and supported audio format/rates. Build a compatibility matrix from its protocol documentation and a real endpoint. Proposed components:

- A connection/session component that negotiates capabilities and selected receiver/transmitter.
- A control adapter for frequency, mode, and PTT using existing radio abstractions where appropriate.
- An audio transport feeding the existing modem sample path with bounded buffering, rate conversion, and explicit underrun/overrun counters.
- Shared station config and connection status in `ohf-app`, used by GUI, TUI, and daemon.

Acceptance includes reconnects, malformed messages, unavailable receiver, sample-rate changes, jitter, and connection loss during TX. Prevent stale queued audio from transmitting after reconnect; preserve watchdog and abort behavior. Validate against a mock server and the target SDR. Exact protocol details remain an implementation prerequisite, not a conclusion of this review.

## Proposed GUI

Use a small set of primary destinations: **Operate**, **Beacons**, **Station**, **Diagnostics**. Keep secondary workflows such as files, Winlink, roundtable, and logging within the appropriate workspace. Preserve their availability.

```text
Station: Flex home   Radio connected   RX active   TX ready
14.085 MHz   Narrow   Peer: ...   Link: listening    [Hold] [Abort]

Operate | Beacons | Station | Diagnostics

Compact spectrum / waterfall                  Link health
                                               SNR + reference bandwidth
Conversation / active transfer                 Gear / useful throughput
                                               Retries / delivery status
Message composer                  [Send]        Suggested action, if any
```

Keep Hold and Abort visible regardless of workspace. Explain why TX is blocked in the same place the user attempts to send. Put raw PHY telemetry, constellation, and detailed equalizer views in an expandable diagnostics area. Distinguish measured values from estimates, especially estimated RF power.

Station setup should follow the operator's task:

1. **Station:** callsign, location, rig profile.
2. **Connection:** soundcard + CAT/PTT, or TCI once implemented; test control separately from audio.
3. **Audio:** independent RX/TX pickers, refresh, explicit missing/error status, input meter, negotiated format. Put manual name entry under Advanced.
4. **Calibration:** guided receive-level and explicitly initiated TX checks; visible abort and clear completion status.
5. **Advanced:** busy sensitivity, pending-TX expiry, per-band drive, integrations, and policy settings.

Persist settings separately from starting the modem and show which changes require restart. Audit current behavior before implementing that distinction. Use responsive layouts at laptop widths, meaningful labels, keyboard navigation, and status text in addition to color.

## Preserve and improve ohf-tui

Keep terminal operation as a first-class interface for SSH and headless stations. Share connection health, device diagnostics, validation, and configuration operations through `ohf-app`. Extend the existing `FrontendParity` feature contract and its tests. The parity declarations do not substitute for behavior tests.

Prioritize a concise station summary, searchable help/commands, actionable setup errors, and clear attached-versus-local daemon ownership. Preserve existing remote attachment and local supervision behavior. Make audio refresh and diagnostics accessible without requiring the GUI; choose command names during implementation rather than documenting proposed commands as available.

## Weak signals and poor conditions

The modem already includes asymmetric adaptive-gear hysteresis, HARQ feedback, G0/narrow fallback, equalization, QRN blanking, and hum cancellation. Adding those concepts again is not an improvement. OHFD deep-SNR beacons are a separate low-payload mode; their advertised sensitivity must not be presented as interactive chat/file sensitivity.

First measure where delivery fails: acquisition, header decode, payload decode, ACK return path, adaptation, or audio discontinuity. Compare the same payload, channel seeds, RF power convention, bandwidth, and timeout budget. Label SNR bandwidth explicitly; narrow and wide SNR figures cannot be compared directly without normalization.

Use existing `ohf-scorecard` fast/core/stress/extended suites as the starting baseline, then add multi-seed sweeps and confidence intervals around the weak-signal transition. Include asymmetric paths, fading, impulse noise, frequency offset/drift, sample-clock mismatch, interference, and recorded off-air material with permission to redistribute. The current harness already models many of these conditions; inspect coverage before adding duplicates.

Rank candidates by evidence:

- **Audio continuity:** expose stream failures, clipping, queue shedding, and resampler load. Separate lost samples from RF decode failure.
- **Acquisition:** measure detection probability and false alarms jointly; evaluate frequency-search and synchronization changes without spending the false-alarm budget blindly.
- **Adaptation:** compare delivered goodput and completion probability when varying burst size, upshift dwell, and recovery after fades. Existing hysteresis and HARQ must remain the baseline.
- **Decoder/equalizer robustness:** use residual error and channel diagnostics to justify changes to noise estimates, soft metrics, or iteration budgets. Check CPU and real-time deadlines alongside decoding gains.
- **Noise processing:** compare blanker/hum processing enabled and disabled under both target interference and clean weak signals to catch signal damage.

Report completion rate, time to connect/deliver, useful bytes per second, retry airtime, false detections, CPU, and memory. Retain a high-SNR regression gate and old/new peer interoperability checks. No sensitivity gain in dB is claimed by this review.

## Delivery sequence

1. Establish build/test environment, record beta.4 baseline, and correct fork release/update identity before distribution.
2. Diagnose DAX with direction-aware reports; fix discovery and stream negotiation together if the evidence confirms the failure path.
3. Extract Station panels and shared validation; implement the streamlined setup in GUI and corresponding TUI operations.
4. Implement TCI after confirming the target endpoint and protocol capabilities.
5. Run measured weak-channel experiments, landing one attributable change at a time.

Each stage should produce a reviewable change with targeted tests and hardware evidence where needed. The initial review added only this document; subsequent implementation is recorded below.

## Implementation progress

The first implementation changes point the updater API, release page, asset allowlist, and fixtures to N4EAC. A regression test checks that upstream assets are filtered out. Audio discovery and selector resolution now use the same supported-configuration fallback as stream opening; a failed default query no longer excludes a usable direction. RX/TX rates are reported independently. Added configuration-selection regression tests and a DAX setup hint in the GUI.

Rust/Cargo 1.100.1 were subsequently installed using Homebrew. The GUI, TUI, and daemon build successfully. The application suite (132 tests), radio suite (39 unit + 13 integration tests), GUI suite (21 tests), and TUI suite (30 passed, one existing ignored) pass. Clippy passes for all five changed packages and all their targets with warnings denied. The debug daemon suite exposes a timing-sensitive Winlink test failure; that isolated test passes in the release configuration used by CI. The full release daemon suite subsequently passed (65 unit + 9 integration tests). Across these package suites, 309 tests pass and one existing TUI capture test is ignored. No changes were made to Winlink to hide that debug failure.

Initial TCI CAT/PTT control is now wired through the daemon, shared config, GUI, and TUI. Four mock-server tests cover receiver filtering, frequency/PTT operations, missing acknowledgements, disconnection, and close-time unkeying. See [TCI setup](22-tci-station-setup.md). TCI audio streaming remains pending and is explicitly distinguished in the driver label and setup guide.

The audio setup keeps device pickers and Digital TX Gain visible, moves manual device-name entry into individual expandable controls, and groups BUSY sensitivity and pending-TX expiry under Advanced channel access. The GUI demo screenshot mode runs successfully on the local Metal adapter.

A local rebuilt-daemon `--list-audio` probe sees AetherSDR DAX 1–8 as inputs at 24 kHz but no AetherSDR outputs. Thus the fallback fix does not resolve the observed missing TX endpoint on this machine. Further driver/SDR routing diagnosis or TCI audio is required; do not describe DAX TX as fixed. No audio streams were opened for this check and no radio transmission was requested.

Broader UI restructuring and measured weak-signal work remain pending. The updater change takes effect in a newly built application; it does not modify an installed upstream binary.


## TCI audio implementation

The combined **AetherSDR TCI audio + control** mode now streams 48 kHz float32 RX and server-paced TX over one WebSocket. It bypasses OS audio-device resolution, uses the same session for PTT and audio, and reuses the modem's existing detector, gain, calibration, and abort paths. Both GUI and TUI expose host/port/receiver settings and show that soundcard devices are unused. The previous separate-audio TCI control driver remains available.

Six streaming tests cover AetherSDR framing and bounds, negotiation and RX conversion, encoded-burst detection/decoding, TX gain and completion, abort-to-silence, malformed streams, stalled pacing, and disconnect during TX. The release suites passed across the five touched packages (317 passed, one existing ignored). Clippy passes with warnings denied. Real AetherSDR and RF interoperability remain unverified; no live-radio keying was performed. See [the updated setup guide](22-tci-station-setup.md).
