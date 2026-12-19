# `si5351_ohfd_beacon` — Standalone OHFD30 / OHFD60 / OHFD120 Transmitter

Arduino sketch pairing the [Etherkit Si5351Arduino](https://github.com/NT7S/Si5351) library (v2.x) with the MIT C99 reference TX encoder (`ohf_deep_encode.{h,c}`) to transmit **OHFD30**, **OHFD60**, and **OHFD120** test beacons and telemetry.

## Setup

1. **Copy the reference encoder files** into this sketch directory (kept in one place in git so they never drift):

   ```sh
   cp ../../ohf_deep_encode.h ../../ohf_deep_encode.c .
   ```

2. **Install `Etherkit Si5351`** (v2.x) via the Arduino Library Manager or `arduino-cli lib install "Etherkit Si5351"`.

3. **AVR (Uno / Nano / Pro Mini, 2 KB SRAM) optional flash-table tweak:**
   `OHFD_LDPC_G_CIRC[18][36]` is 648 bytes. It fits in SRAM, or add these three lines at the top of the copied `ohf_deep_encode.h` to keep it in Flash:

   ```c
   #include <avr/pgmspace.h>
   #define OHFD_PROGMEM PROGMEM
   #define OHFD_READ_U8(p) pgm_read_byte(p)
   ```

4. **Edit Section 1 of `si5351_ohfd_beacon.ino`:**
   - `MY_CALLSIGN`, `MY_SSID`, `MY_GRID6`, `TX_POWER_DBM`
   - `DIAL_FREQ_HZ` (default `14145000ULL`, 20m US-FCC USB-DATA calling frequency)
   - `XTAL_CORR_PPB` (after calibrating with command `c`)
   - `RANDOMIZE_SUBBAND_OFFSET` (`0` for fixed bench testing, `1` for on-air spreading)
   - `CYCLE_DELAY_MS` (`15000UL` for bench testing; raise to `120000UL`+ on the air)

## Receiving Locally with `open-hf-2800`

1. Tune your receiver to **USB / USB-DATA** at `DIAL_FREQ_HZ` (e.g. `14.145000 MHz`).
2. The OHFD sub-band sits at **2500–2700 Hz** (center `2600 Hz`, clear of the 4 narrow 500 Hz slots).
3. Open the **`Deep-SNR (OHFD)`** tab in `ohf-gui` (or **`7:OHFD`** in `ohf-tui`).
4. Send **`c`** over the `115200` baud serial console to emit a 10 s steady carrier at `DIAL_FREQ_HZ + 2600 Hz`, confirm it lands near the center line on the zoomed waterfall, and adjust `XTAL_CORR_PPB` if needed.
   - Decoder capture range: **±110 Hz** around `2600 Hz` (`search_bw_hz = 220 Hz`).
   - Decoder drift tolerance: **±4.0 Hz/min**.
   - An uncalibrated 25 MHz crystal (±20 ppm) at 14 MHz can be off by ±280 Hz — calibrate first!

## Timing & Tone Accuracy

The sketch locks `PLLA` to `700 MHz` (28 × 25 MHz) via `si5351.set_freq_manual()` so tone hops only update Multisynth divider registers (zero PLL resets), uses drift-free `micros()` scheduling (`next_us += sym_us`), and computes exact integer `0.01 Hz` offsets:

| Tier | `T_sym` | Exact `df` | `0.01 Hz` step formula | Duration | BW | Test schema |
| :--- | :--- | :--- | :--- | :--- | :--- | :--- |
| `OHFD30` | `160 ms` | `6.2500 Hz` | `tone * 625` | `27.52 s` | `50.0 Hz` | Schema 0 (Beacon, `"TEST3"`) |
| `OHFD60` | `320 ms` | `3.1250 Hz` | `(tone * 625 + 1) / 2` | `55.04 s` | `25.0 Hz` | Schema 4 (Text, `"D60 OK"`) |
| `OHFD120` | `640 ms` | `1.5625 Hz` | `(tone * 625 + 2) / 4` | `110.08 s` | `12.5 Hz` | Schema 0 (Beacon, `"D120!"`) |

## Serial Console (`115200` baud)

- `3` / `6` / `1` — transmit one `OHFD30` / `OHFD60` / `OHFD120` burst immediately
- `c` — 10 s steady calibration carrier at `DIAL_FREQ_HZ + 2600 Hz`
- `a` — toggle automatic `D30 → D60 → D120` cycle (ON by default)
- `s` — print status and frequencies
- `x` — abort the active transmission immediately
- `h` — show help

## RF Safety

The Si5351 outputs a square wave (~+10 dBm at `SI5351_DRIVE_8MA`, ~+3 dBm at `SI5351_DRIVE_2MA`) containing strong odd harmonics.

- **Bench:** connect through a dummy load or attenuator.
- **On air:** a band-appropriate **low-pass filter (LPF)** is mandatory to meet spurious-emission limits (FCC §97.307).
