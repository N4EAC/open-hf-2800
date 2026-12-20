# AetherSDR TCI RX/TX audio and control

Select **AetherSDR TCI audio + control** to carry both receive and transmit audio over one WebSocket connection. No operating-system DAX, BlackHole, microphone, or speaker endpoint is opened in this mode. AetherSDR manages its own radio-side audio connection.

## GUI setup

1. Enable AetherSDR's TCI server and confirm its receiver routing selects the desired slice.
2. Under **Setup & Calibration → Radio connection (CAT / PTT / TCI)**, select **AetherSDR TCI audio + control**.
3. Enter the host (default `127.0.0.1`), port (default `40001`), and receiver (`0` or `1`).
4. Audio Interfaces now displays the TCI endpoint instead of RX/TX device pickers. Saved soundcard selections remain available if you switch back. Digital TX Gain remains active.
5. Save and restart the modem. Initial checks should confirm the displayed frequency, RX meter/waterfall, and reception. Test TX into a dummy load with conservative drive before on-air use.

The older **TCI control (separate audio)** option remains available for stations that want TCI CAT/PTT with local audio devices.

## TUI setup

Cycle the PTT/CAT driver to **AetherSDR TCI audio + control**. Enter `host:port/receiver` in the Rig Path field, for example `127.0.0.1:40001/0`. Save and restart the local modem. Audio Input/Output rows show TCI streaming and do not edit or cycle operating-system devices in this mode. Digital TX Gain still applies.

Remote TUI attachment does not reconfigure an already-running remote daemon's startup transport; select TCI on that daemon or restart it with the options below.

## Daemon options

```text
--backend tci --tci-host 127.0.0.1 --tci-port 40001 --tci-receiver 0
```

`--ptt tci-audio` also selects the combined audio/control path. GUI and TUI supervised launches supply both `--backend tci` and `--ptt tci-audio`. Local audio device flags are ignored by the TCI transport; the supervised launch omits them. Frequency comes from TCI VFO A rather than a manual frequency override in normal GUI/TUI operation.

## Wire format and timing

The client explicitly negotiates 48000 Hz, float32, and two channels, then subscribes using `audio_start:<receiver>`. The implementation follows AetherSDR's 16-word, 64-byte little-endian stream header: receiver, rate, format, codec, CRC, scalar sample count, stream type, channels, eight reserved words (newer servers may use the first as a packet count). Source references: [TciAudioHeader.h](https://github.com/aethersdr/AetherSDR/blob/main/src/core/TciAudioHeader.h), [TciIoWorker.cpp](https://github.com/aethersdr/AetherSDR/blob/main/src/core/TciIoWorker.cpp), and [TCI specification](https://github.com/ExpertSDR3/TCI).

RX type 1 frames are validated and converted from interleaved PCM to mono before entering the existing receive meter, audio taps, bounded queue, busy detector, and burst detector. Valid mono frames are also handled. IQ and Line Out streams are not used. A changed rate, unsupported format, malformed selected-receiver frame, or non-finite audio ends the session rather than interpreting it with the wrong format.

TX uses `trx:<receiver>,true,tci`. Type 3 TX_CHRONO frames pull the requested scalar sample count from the existing TX renderer; the reply uses type 2, matching rate/channels and preserved reserved words, and duplicated mono audio for stereo. AetherSDR's 2048-scalar / 1024-stereo-frame requests are covered by tests. Each frame is generated when requested; there is no transport queue of old TX PCM to replay. Idle/aborted renderer output is silence. Existing gain, calibration, CW/beacon paths, TX Hold, Abort, watchdog, and tail handling are reused.

## Failure behavior and limits

An acknowledgement timeout, disconnect, malformed selected stream, unexpected remote unkey, or stalled TX_CHRONO stream terminates the session. The worker attempts unkey and audio unsubscribe before closing. An active backend transmission is aborted and future transmissions cannot rekey that session. Restart the modem to reconnect; no reconnect automatically replays PTT or audio. Network loss cannot guarantee delivery of the unkey request to the radio.

Supported endpoints are plain `ws://` on a trusted station network, receiver 0 or 1, and VFO A. TLS/authentication, split/VFO B, mode selection, and automatic reconnection are not implemented. The negotiated format must be accepted by the server. This implementation targets the AetherSDR header layout, not undocumented legacy TCI layouts.

## Validation

Streaming mock-server tests cover negotiation, stereo-to-mono RX, TX_CHRONO output, gain, calibration abort and subsequent silence, one-shot completion, malformed/oversized frames, lost pacing, and disconnect during TX. An encoded Open-HF burst travels through TCI RX, the real detector, and the PHY decoder with its payload recovered. Shared-config and TUI tests cover combined transport selection and omission of saved soundcard settings.

These are software interoperability tests against an AetherSDR-shaped mock. Actual AetherSDR/radio TX audio, timing, and RF behavior still require station testing; no live-radio keying was performed during development.


### AetherSDR 26.12.3 compatibility (beta.6)

Beta.5 incorrectly treated the first reserved header word as a required incrementing packet counter. AetherSDR 26.12.3 leaves all eight reserved words zero. Only the first TX_CHRONO was processed (usually startup silence), then the modem falsely declared a stall, closed the session, and reported CAT offline. Beta.6 processes every valid chrono message, regardless of reserved-word values; WebSocket/TCP preserves message order. The mock now emits the released server's identical zero-filled headers, including a calibration regression lasting beyond the two-second stall deadline.

### TX gain range (beta.7)

Digital TX Gain accepts 0.05–5.00 as a linear amplitude multiplier (1.00 = unity). Both GUI sliders and TUI `/tx-gain` use this range, including live calibration and saved per-band settings. The existing output-sample limiter is unchanged.

### Separate-audio DAX output discovery (beta.7)

On macOS, the DAX output is named **AetherSDR TX**, not AetherSDR DAX 1. The latter is an RX-only input. CPAL 0.15.3 incorrectly used an input audio unit to query output configuration; the AetherSDR output-only device failed with Invalid property value and was omitted from the picker. Beta.7 upgrades CPAL to 0.16, whose query uses the correct direction. Live enumeration now lists AetherSDR TX as a 24 kHz output; refresh devices after installing the updated app. This verifies discovery, not RF output. The existing resampler converts modem audio to the device's rate.
