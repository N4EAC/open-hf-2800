# Embedding `open-hf-2800` via the C ABI (`libohf` + `ohf.h`)

`ohf-ffi` compiles the native Rust `open-hf-2800` core into a self-contained **C99 / C++11** shared library (`libohf.so` / `libohf.dylib` / `ohf.dll`) and static archive (`libohf.a` / `ohf.lib`) behind a single header: **[`native/crates/ohf-ffi/include/ohf.h`](../native/crates/ohf-ffi/include/ohf.h)**.

- **Zero Python, zero ALSA/cpal/PortAudio dependencies** — `libohf` is pure DSP + Layer 2 protocol; your host owns audio I/O and CAT/PTT (on Linux, `libohf.so` depends only on `libc`, `libm`, and `libgcc_s`; on Windows, `+crt-static` eliminates VC++ redistributable DLLs).
- **Runtime-dispatched SIMD** — selects `avx2+fma` on x86_64, `neon` on ARM64, or a portable `scalar` fallback automatically. Set `OHF_SIMD=scalar` before load for bit-identical scalar math across CPUs, and inspect the active backend with `ohf_simd_backend()`.
- **Panic-safe C ABI** — every `extern "C"` entry point catches Rust panics (`OHF_ERR_PANIC = -8`) so unwinding never crosses FFI.

---

## 1. Choosing an Integration Path & Tier

### `libohf` C ABI vs. `ohf-modemd` TCP IPC

| If you want… | Use |
| :--- | :--- |
| An **in-process library** embedded directly inside your C, C++, Go, Python, Swift, or SDR app (your app owns the soundcard/I-Q stream and rig CAT/PTT) | **`libohf` C ABI** (this guide) |
| An **out-of-process modem daemon** that already handles soundcards, CAT/PTT (`flrig`/`rigctld`/CI-V/Kenwood/RTS/DTR), waterfall telemetry, and Winlink/KISS bridges | **`ohf-modemd`** over TCP `:7350` JSON-lines / `:8300` VARA-HF / `:8100` KISS ([docs/15](15-daemon-ipc-and-telemetry.md)) |

### Three Composable C ABI Tiers

Start at the highest tier that fits your architecture — you do not need to call Tier 1 or Tier 2 manually when using Tier 3.

| Tier | Opaque Handles | Use Case |
| :--- | :--- | :--- |
| **1. L1 PHY** | `ohf_phy_t` | One-shot burst encode/decode (`G0`–`G7`, `N1`–`N3`, Type-II IR-HARQ `RV0`–`RV3`), Header-Only Micro-Beacons, and 47 CFR § 97.119(b)(1) raised-cosine CW ID audio. Ideal for offline WAV tools, SDR demodulators, or custom protocols. |
| **2. Streaming RX & BUSY** | `ohf_detector_t`, `ohf_busy_t` | Continuous 48 kHz multi-slot Zadoff-Chu preamble burst framing (wide + up to 8 narrow 500 Hz slots) and standalone `fix11` adaptive HF channel-busy detection. Ideal for passive skimmers, spotters, or custom MAC layers. |
| **3. Layer 2 ARQ Engine** | `ohf_engine_t` | Complete half-duplex Wire v2 (`0x32`) ARQ / IR-HARQ / ACM / multiplexed streams (`CHAT`, `FILE`, `WINLINK`, etc.) + connectionless datagrams + beacons + Part 97 compliance, driven by host audio, PTT, and event callbacks. Ideal for full ham apps, SDR clients, and embedded transceivers. |

---

## 2. Getting `libohf` & SDK Archive Layout

### Option A — Prebuilt Platform SDKs (Recommended)

Every [GitHub Release](https://github.com/NT7S/open-hf-2800/releases) publishes four ready-to-link SDK archives (verified in CI with dynamic + static C99 smoke binaries and C++17 `-Wall -Wextra -Werror` header checks):

- `open-hf-2800-<version>-linux-x86_64-sdk.tar.gz`
- `open-hf-2800-<version>-linux-arm64-sdk.tar.gz` (Raspberry Pi 4/5 & ARM64 Linux)
- `open-hf-2800-<version>-macos-arm64-sdk.tar.gz` (Apple Silicon, ad-hoc signed `@rpath/libohf.dylib`)
- `open-hf-2800-<version>-windows-x64-sdk.zip` (`ohf.dll`, `ohf.dll.lib`, static `/MT` `ohf.lib`)

Archive layout:

```text
open-hf-2800-<version>-<target>-sdk/
├── BUILD-VERSION.txt
├── LICENSE
├── README.md                  # Target-specific compile/link commands with exact static-link libs
├── include/
│   └── ohf.h                  # Single self-contained C99 / C++11 header
├── bin/                       # Windows only: ohf.dll
├── lib/
│   ├── libohf.so / .dylib     # Shared library (Windows: ohf.dll.lib import lib)
│   ├── libohf.a / ohf.lib     # Static archive
│   └── pkgconfig/
│       └── ohf.pc             # pkg-config metadata (with exact rustc Libs.private)
├── examples/
│   └── c_smoke.c              # Complete 3-tier C99 reference program
└── licenses/                  # Full Rust crate & third-party license bundle
```

### Option B — Building from Source

> **Important:** Always build `-p ohf-ffi` in its **own** `cargo build` invocation (do not combine it with `-p ohf-modemd` or `-p ohf-gui` in the same command), so Cargo does not unify `ohf-rig`'s `hardware` feature (`cpal` / ALSA / `serialport`) into `libohf`.

```sh
cd native
cargo build --release --locked -p ohf-ffi
```

Artifacts appear in `native/target/release/`:
- **Linux:** `libohf.so`, `libohf.a`
- **macOS:** `libohf.dylib`, `libohf.a`
- **Windows:** `ohf.dll`, `ohf.dll.lib`, `ohf.lib` (set `RUSTFLAGS="-C target-feature=+crt-static"` to match release builds)

To package and smoke-test a full SDK archive locally:

```sh
python3 packaging/sdk/build_sdk.py --version 0.5.4 --target linux-x86_64 --out-dir dist/sdk --smoke-test
```

---

## 3. Compiling, Linking & Build-System Recipes

### Linux / macOS (`cc` / `gcc` / `clang`)

```sh
# Shared library (Linux: '$ORIGIN/lib'; macOS: @executable_path/lib)
cc -std=c99 -D_POSIX_C_SOURCE=200809L -pthread -Iinclude examples/c_smoke.c \
  -Llib -Wl,-rpath,'$ORIGIN/lib' -lohf -o c_smoke
./c_smoke

# Static library: pull exact system libraries from Libs.private in lib/pkgconfig/ohf.pc
# (generated from `rustc --print native-static-libs`; the SDK README lists them too)
cc -std=c99 -D_POSIX_C_SOURCE=200809L -pthread -Iinclude examples/c_smoke.c \
  lib/libohf.a $(PKG_CONFIG_PATH=lib/pkgconfig pkg-config --static --libs-only-l --libs-only-other ohf | sed 's/-lohf//') \
  -o c_smoke_static
./c_smoke_static
```

> A relative rpath such as `-Wl,-rpath,lib` resolves against the *current working directory*, not the executable location. Prefer `$ORIGIN/lib` (Linux) or `@executable_path/lib` (macOS), or install into a standard system library directory.

### Windows (MSVC Developer Command Prompt)

```bat
:: Shared DLL (recommended for most Windows hosts)
cl /Iinclude examples\c_smoke.c /Fe:c_smoke.exe /link lib\ohf.dll.lib
copy bin\ohf.dll .
c_smoke.exe

:: Static library (define OHF_STATIC, match /MT static CRT, and link libs listed in SDK README.md)
cl /DOHF_STATIC /MT /Iinclude examples\c_smoke.c /Fe:c_smoke_static.exe /link lib\ohf.lib kernel32.lib ntdll.lib userenv.lib ws2_32.lib dbghelp.lib synchronization.lib /defaultlib:libcmt
c_smoke_static.exe
```

### CMake Drop-In (`CMakeLists.txt`)

Works across Linux, macOS, and Windows by pointing `-DOHF_SDK_DIR=/path/to/open-hf-2800-...-<target>-sdk`:

```cmake
cmake_minimum_required(VERSION 3.16)
project(my_hf_app C CXX)

set(OHF_SDK_DIR "" CACHE PATH "Path to unpacked open-hf-2800 SDK directory")

add_executable(my_hf_app main.c)
target_include_directories(my_hf_app PRIVATE "${OHF_SDK_DIR}/include")

if(WIN32)
  target_link_libraries(my_hf_app PRIVATE "${OHF_SDK_DIR}/lib/ohf.dll.lib")
  add_custom_command(TARGET my_hf_app POST_BUILD
    COMMAND ${CMAKE_COMMAND} -E copy_if_different
      "${OHF_SDK_DIR}/bin/ohf.dll" "$<TARGET_FILE_DIR:my_hf_app>/ohf.dll")
elseif(APPLE)
  target_link_libraries(my_hf_app PRIVATE "${OHF_SDK_DIR}/lib/libohf.dylib")
  set_target_properties(my_hf_app PROPERTIES
    BUILD_RPATH "${OHF_SDK_DIR}/lib"
    INSTALL_RPATH "@executable_path/lib")
else()
  find_package(Threads REQUIRED)
  target_link_libraries(my_hf_app PRIVATE "${OHF_SDK_DIR}/lib/libohf.so" Threads::Threads)
  set_target_properties(my_hf_app PROPERTIES
    BUILD_RPATH "${OHF_SDK_DIR}/lib"
    INSTALL_RPATH "\$ORIGIN/lib")
endif()
```

*(On Linux/macOS with `ohf.pc` installed, you can also use `find_package(PkgConfig REQUIRED)` + `pkg_check_modules(OHF REQUIRED IMPORTED_TARGET ohf)` and link `PkgConfig::OHF`.)*

---

## 4. Quick-Start Patterns (Copy-Paste Recipes)

### Tier 1 (C99): Encode & Decode a Single PHY Burst

```c
#include "ohf.h"
#include <stdio.h>
#include <string.h>

int main(void) {
    if (ohf_abi_version() != OHF_ABI_VERSION) {
        fprintf(stderr, "ABI mismatch: library=%u header=%u\n",
                ohf_abi_version(), OHF_ABI_VERSION);
        return 1;
    }
    printf("libohf %s (simd=%s)\n", ohf_version_string(), ohf_simd_backend());

    ohf_phy_t *phy = ohf_phy_new(0); /* 0 = default 64 IR-HARQ slots */
    if (!phy) {
        fprintf(stderr, "ohf_phy_new failed: %s\n", ohf_last_error());
        return 1;
    }

    const char *msg = "CQ DE NT7S CN85";
    ohf_tx_burst_t tx; /* pure out-param; no need to zero before first use */
    ohf_status_t st = ohf_phy_encode_burst(
        phy, (const uint8_t *)msg, strlen(msg),
        OHF_GEAR_G4, "NT7S", /*seq=*/1, /*rv=*/0,
        /*carrier_hz=*/0.0, /*peak_dbfs=*/0.0, &tx);
    if (st != OHF_OK) {
        fprintf(stderr, "encode failed (%d): %s\n", st, ohf_last_error());
        ohf_phy_free(phy);
        return 1;
    }

    ohf_rx_result_t rx;
    st = ohf_phy_decode_audio_f32(
        phy, tx.audio, tx.audio_len,
        /*sample_rate_hz=*/0.0, /*carrier_hz=*/0.0,
        OHF_MODE_WIDE, /*max_cfo_hz=*/0.0, /*turbo_passes=*/0, &rx);
    if (st == OHF_OK && rx.payload_ok) {
        printf("Decoded %zu bytes from %s (gear=%d, SNR=%.1f dB, EVM=%.1f dB): %.*s\n",
               rx.payload_len, rx.src_callsign, rx.gear_id,
               rx.snr_db, rx.evm_db, (int)rx.payload_len, (const char *)rx.payload);
    }

    ohf_rx_result_free(&rx);
    ohf_tx_burst_free(&tx);
    ohf_phy_free(phy);
    return 0;
}
```

### Tier 2 (C99): Passive Multi-Slot RX Skimmer & Channel BUSY

```c
static void on_burst(
    const float *audio, size_t len, double fs_hz, double carrier_hz,
    ohf_decode_mode_t mode_hint, void *user_data
) {
    ohf_phy_t *phy = (ohf_phy_t *)user_data;
    ohf_rx_result_t rx;
    if (ohf_phy_decode_audio_f32(phy, audio, len, fs_hz, carrier_hz,
                                 mode_hint, 250.0, 3, &rx) == OHF_OK) {
        if (rx.is_beacon && rx.header_ok) {
            printf("BEACON %s grid=%s %.0f Hz SNR=%.1f dB\n",
                   rx.src_callsign, rx.beacon_grid, rx.carrier_hz, rx.snr_db);
        } else if (rx.payload_ok) {
            printf("BURST  %s gear=%d %.0f Hz %zu B SNR=%.1f dB\n",
                   rx.src_callsign, rx.gear_id, rx.carrier_hz, rx.payload_len, rx.snr_db);
        }
        ohf_rx_result_free(&rx);
    }
}

/* Setup: wide 1500 Hz + standard 4x500 Hz narrow monitor slots */
const double slots[4] = { 600.0, 1150.0, 1700.0, 2250.0 };
ohf_phy_t *phy = ohf_phy_new(64);
ohf_detector_t *det = ohf_detector_new(48000.0, 1500.0, slots, 4, /*enable_wide=*/1, 0.0);

/* In your 48 kHz audio capture loop (e.g., 2400-sample / 50 ms blocks): */
/* ohf_detector_push_f32(det, rx_chunk, 2400, 0, on_burst, phy); */
/* int busy = ohf_detector_is_busy(det); */
```

### Tier 3 (C11): Driving a Real Radio with `ohf_engine_t`

The engine handles ARQ, IR-HARQ, ACM, LBT, and § 97.119 CW ID automatically. Your host supplies **RX audio** (`ohf_engine_feed_audio_f32`), **TX playback** (`on_tx_audio`), **PTT control** (`on_ptt`), and an **interruptible abort path** (`on_tx_abort` + `ohf_engine_tx_abort_requested()`):

```c
#include "ohf.h"
#include <stdatomic.h>
#include <stdio.h>
#include <string.h>

typedef struct {
    ohf_engine_t *eng;
    atomic_int    abort_tx;
    /* your soundcard / CAT handles here */
} radio_host_t;

static void host_on_ptt(int32_t keyed, void *ud) {
    (void)ud;
    /* Key or unkey your transceiver via CAT / RTS / DTR / GPIO. */
    /* Always enforce an independent hardware/software PTT watchdog (~25 s). */
    printf("[PTT] %s\n", keyed ? "ON" : "OFF");
}

static void host_on_tx_abort(void *ud) {
    /* Runs concurrently on the thread calling Abort / TX Hold / Stop. */
    radio_host_t *h = (radio_host_t *)ud;
    atomic_store(&h->abort_tx, 1);
    /* Also wake/flush your blocking audio output device if supported. */
}

static void host_on_tx_audio(
    const float *samples, size_t len, uint32_t fs_hz, void *ud
) {
    radio_host_t *h = (radio_host_t *)ud;
    atomic_store(&h->abort_tx, 0);

    /* Stream in short chunks (e.g., 20 ms = 960 samples @ 48 kHz) so Abort /
     * TX Hold / stop cuts PTT promptly, and cap total playback at 25 s. */
    const size_t chunk = (size_t)(fs_hz / 50u);
    const size_t max_samples = (size_t)fs_hz * 25u;
    size_t pos = 0;
    while (pos < len && pos < max_samples) {
        if (atomic_load(&h->abort_tx) || ohf_engine_tx_abort_requested(h->eng)) {
            break; /* Stop playback immediately; engine drops PTT on return. */
        }
        size_t n = (len - pos < chunk) ? (len - pos) : chunk;
        /* write_audio_device(h, samples + pos, n); */
        pos += n;
    }
}

static void host_on_stream_data(
    uint8_t stream_id, uint64_t offset, const uint8_t *data, size_t len,
    int32_t fin, void *ud
) {
    (void)offset; (void)ud;
    printf("[RX stream %u, %zu B, fin=%d] %.*s\n",
           stream_id, len, fin, (int)len, (const char *)data);
}

static void host_on_event_json(const char *ev_type, const char *json, void *ud) {
    (void)ud;
    /* Copy strings if you need them after this callback returns. */
    if (strcmp(ev_type, "spot_rx") == 0 || strcmp(ev_type, "qsy") == 0) {
        printf("[EVENT %s] %s\n", ev_type, json);
    }
}

/* Initialization */
static int start_radio(radio_host_t *host) {
    static const double narrow_slots[4] = { 600.0, 1150.0, 1700.0, 2250.0 };

    ohf_engine_config_t cfg = ohf_engine_config_default("NT7S");
    cfg.bandplan_profile = "us-fcc";
    cfg.dial_freq_hz     = 14145000.0; /* 20 m calling frequency */
    cfg.narrow_slots_hz  = narrow_slots;
    cfg.num_narrow_slots = 4;
    /* Keep real-radio timing defaults:
     *   cfg.rx_turnaround_sec   == 0.38
     *   cfg.post_sack_yield_sec == 1.80
     *   cfg.ptt_lead_sec        == 0.12
     * Set these to 0.0 ONLY for in-process loopback tests. */

    ohf_engine_callbacks_t cbs;
    memset(&cbs, 0, sizeof(cbs));
    cbs.struct_size    = (uint32_t)sizeof(cbs);
    cbs.on_tx_audio    = host_on_tx_audio;
    cbs.on_ptt         = host_on_ptt;
    cbs.on_tx_abort    = host_on_tx_abort;
    cbs.on_stream_data = host_on_stream_data;
    cbs.on_event_json  = host_on_event_json;

    host->eng = ohf_engine_new(&cfg, &cbs, host);
    if (!host->eng) {
        fprintf(stderr, "ohf_engine_new: %s\n", ohf_last_error());
        return -1;
    }
    if (ohf_engine_start(host->eng) != OHF_OK) {
        fprintf(stderr, "ohf_engine_start: %s\n", ohf_last_error());
        ohf_engine_free(host->eng);
        host->eng = NULL;
        return -1;
    }
    return 0;
}

/* Clean shutdown (MUST run outside any engine callback) */
static void stop_radio(radio_host_t *host) {
    if (host->eng) {
        ohf_engine_stop(host->eng);
        ohf_engine_free(host->eng);
        host->eng = NULL;
    }
}
```

### C++17 RAII Wrappers

```cpp
#include "ohf.h"
#include <memory>

struct OhfDeleter {
    void operator()(ohf_phy_t *p) const noexcept      { ohf_phy_free(p); }
    void operator()(ohf_busy_t *p) const noexcept     { ohf_busy_free(p); }
    void operator()(ohf_detector_t *p) const noexcept { ohf_detector_free(p); }
    void operator()(ohf_engine_t *p) const noexcept   { ohf_engine_free(p); }
    void operator()(char *s) const noexcept           { ohf_free_string(s); }
};

using OhfPhyPtr      = std::unique_ptr<ohf_phy_t, OhfDeleter>;
using OhfBusyPtr     = std::unique_ptr<ohf_busy_t, OhfDeleter>;
using OhfDetectorPtr = std::unique_ptr<ohf_detector_t, OhfDeleter>;
using OhfEnginePtr   = std::unique_ptr<ohf_engine_t, OhfDeleter>;
using OhfStringPtr   = std::unique_ptr<char, OhfDeleter>;
```

### Python (`ctypes`) Zero-Dependency Starter

```python
import ctypes as C
import platform

LIB_NAME = {
    "Windows": "ohf.dll",
    "Darwin":  "libohf.dylib",
}.get(platform.system(), "libohf.so")

lib = C.CDLL(LIB_NAME)

class OhfTxBurst(C.Structure):
    _fields_ = [
        ("audio", C.POINTER(C.c_float)),
        ("audio_len", C.c_size_t),
        ("sample_rate_hz", C.c_uint32),
        ("duration_sec", C.c_double),
    ]

class OhfRxResult(C.Structure):
    _fields_ = [
        ("detected", C.c_int32), ("header_ok", C.c_int32), ("payload_ok", C.c_int32),
        ("is_beacon", C.c_int32), ("narrow_mode", C.c_int32), ("harq_combined", C.c_int32),
        ("gear_id", C.c_int32), ("seq_num", C.c_uint16),
        ("rv", C.c_uint8), ("next_rv_needed", C.c_uint8),
        ("snr_db", C.c_double), ("evm_db", C.c_double), ("cfo_hz", C.c_double),
        ("sro_ppm", C.c_double), ("carrier_hz", C.c_double),
        ("delay_spread_ms", C.c_double), ("doppler_coherence", C.c_double),
        ("src_callsign", C.c_char * 16), ("beacon_grid", C.c_char * 12),
        ("beacon_pwr_dbm", C.c_uint8), ("beacon_caps", C.c_uint8),
        ("payload", C.POINTER(C.c_uint8)), ("payload_len", C.c_size_t),
    ]

lib.ohf_abi_version.restype  = C.c_uint32
lib.ohf_version_string.restype = C.c_char_p
lib.ohf_simd_backend.restype = C.c_char_p
lib.ohf_phy_new.argtypes     = [C.c_size_t]
lib.ohf_phy_new.restype      = C.c_void_p
lib.ohf_phy_free.argtypes    = [C.c_void_p]
lib.ohf_tx_burst_free.argtypes  = [C.POINTER(OhfTxBurst)]
lib.ohf_rx_result_free.argtypes = [C.POINTER(OhfRxResult)]
lib.ohf_phy_encode_burst.argtypes = [
    C.c_void_p, C.c_char_p, C.c_size_t, C.c_int32, C.c_char_p,
    C.c_uint16, C.c_uint8, C.c_double, C.c_double, C.POINTER(OhfTxBurst),
]
lib.ohf_phy_encode_burst.restype = C.c_int32
lib.ohf_phy_decode_audio_f32.argtypes = [
    C.c_void_p, C.POINTER(C.c_float), C.c_size_t, C.c_double, C.c_double,
    C.c_int32, C.c_double, C.c_size_t, C.POINTER(OhfRxResult),
]
lib.ohf_phy_decode_audio_f32.restype = C.c_int32

assert lib.ohf_abi_version() == 1
print("Loaded libohf", lib.ohf_version_string().decode(), "simd=", lib.ohf_simd_backend().decode())

phy = lib.ohf_phy_new(0)
tx, rx = OhfTxBurst(), OhfRxResult()
try:
    msg = b"Hello via Python ctypes!"
    assert lib.ohf_phy_encode_burst(phy, msg, len(msg), 4, b"NT7S", 1, 0, 0.0, 0.0, C.byref(tx)) == 0
    assert lib.ohf_phy_decode_audio_f32(phy, tx.audio, tx.audio_len, 0.0, 0.0, 1, 0.0, 0, C.byref(rx)) == 0
    assert rx.payload_ok == 1
    decoded = C.string_at(rx.payload, rx.payload_len)
    print(f"Decoded from {rx.src_callsign.decode()} (SNR={rx.snr_db:.1f} dB): {decoded!r}")
finally:
    lib.ohf_rx_result_free(C.byref(rx))
    lib.ohf_tx_burst_free(C.byref(tx))
    lib.ohf_phy_free(phy)
```

### Go (`cgo`) Starter

```go
package main

/*
#cgo pkg-config: ohf
#include "ohf.h"
*/
import "C"
import "fmt"

func main() {
    if C.ohf_abi_version() != C.OHF_ABI_VERSION {
        panic("libohf ABI version mismatch")
    }
    fmt.Printf("libohf %s (simd=%s)\n",
        C.GoString(C.ohf_version_string()),
        C.GoString(C.ohf_simd_backend()))
}
```

Run with `PKG_CONFIG_PATH=/path/to/sdk/lib/pkgconfig LD_LIBRARY_PATH=/path/to/sdk/lib go run .` (macOS: `DYLD_LIBRARY_PATH`).

---

## 5. Audio, RF & Protocol Reference Tables

### Audio & RF Format Contract

| Parameter | Requirement |
| :--- | :--- |
| **TX audio (`on_tx_audio` / `ohf_tx_burst_t`)** | Always mono `float32` at **`48000` Hz** (`OHF_AUDIO_FS_HZ`), normalized to `[-1.0, +1.0]`. Drive the transceiver in **USB-DATA** with **zero ALC**. |
| **RX audio (`ohf_engine_feed_audio_f32` / `ohf_phy_decode_audio_f32`)** | Mono `float32` (or `float64` for PHY/BUSY) in `[-1.0, +1.0]`. Native rate is `48000` Hz; non-48 kHz rates (e.g. `44100` Hz) are resampled internally via the polyphase `SincResampler`. |
| **Wide carrier center** | `1500.0` Hz (`OHF_DEFAULT_CARRIER_HZ`) inside a `2.8–3.0 kHz` USB passband. |
| **4-slot narrow centers** | `{600.0, 1150.0, 1700.0, 2250.0}` Hz (500 Hz each; pass via `cfg.narrow_slots_hz` or `ohf_engine_set_narrow_slots_hz()`). |

### Status Codes (`ohf_status_t` = `int32_t`)

| Value | Symbol | Meaning |
| ---: | :--- | :--- |
| `0` | `OHF_OK` | Success |
| `-1` | `OHF_ERR_INVALID_ARG` | Out-of-range value, bad UTF-8, wrong `struct_size`, or misaligned pointer |
| `-2` | `OHF_ERR_NULL_PTR` | Required pointer argument was `NULL` |
| `-3` | `OHF_ERR_PHY` | L1 PHY encode/decode failure (inspect `ohf_last_error()`) |
| `-4` | `OHF_ERR_ENGINE` | L2 engine state error (e.g., not connected, removing active narrow slot) |
| `-5` | `OHF_ERR_BUSY` | Operation rejected because channel or engine is busy |
| `-6` | `OHF_ERR_REGULATORY` | Blocked by regional bandplan or Part 97 / `--unattended` guard |
| `-7` | `OHF_ERR_INTERNAL` | Unexpected internal error |
| `-8` | `OHF_ERR_PANIC` | Rust panic caught safely at the FFI boundary (inspect `ohf_last_error()`) |

### Modulation & Coding Gears (`ohf_gear_t` = `int32_t`)

| Value | Symbol | Bandwidth | Baud & Modulation | Code Rate | Use Case |
| ---: | :--- | :---: | :--- | :---: | :--- |
| `0` | `OHF_GEAR_G0` | 500 Hz | 400 Bd π/2-BPSK | `R1/3` | Deep weak-signal survival & narrow micro-beacons |
| `1` | `OHF_GEAR_G1` | 2.8 kHz | 2400 Bd π/2-BPSK | `R1/3` | Rugged wide control / poor SNR |
| `2` | `OHF_GEAR_G2` | 2.8 kHz | 2400 Bd QPSK | `R1/2` | Default wide `CONNECT` / compact `SACK` |
| `3` | `OHF_GEAR_G3` | 2.8 kHz | 2400 Bd 8-PSK | `R2/3` | Moderate wide HF |
| `4` | `OHF_GEAR_G4` | 2.8 kHz | 2400 Bd 16-APSK | `R3/4` | Good HF skywave (~5.4 kbps PHY) |
| `5` | `OHF_GEAR_G5` | 2.8 kHz | 2400 Bd 32-APSK | `R3/4` | Strong HF |
| `6` | `OHF_GEAR_G6` | 2.8 kHz | 2400 Bd 64-APSK | `R5/6` | Very strong clean HF (~9.0 kbps PHY) |
| `7` | `OHF_GEAR_G7` | 2.8 kHz | 2400 Bd 128-APSK | `R5/6` | Peak clean HF (~10.5 kbps PHY) |
| `8` | `OHF_GEAR_N1` | 500 Hz | 400 Bd QPSK | `R1/2` | Default narrow CQ / 30 m / crowded bands |
| `9` | `OHF_GEAR_N2` | 500 Hz | 400 Bd 8-PSK | `R2/3` | Medium-SNR 500 Hz narrow |
| `10` | `OHF_GEAR_N3` | 500 Hz | 400 Bd 16-APSK | `R3/4` | High-SNR 500 Hz narrow |

### Well-Known `stream_id` Registry (`uint8_t`)

| `stream_id` | Name | Typical Use |
| ---: | :--- | :--- |
| `0` | `RawCq` | Unstructured CQ datagrams |
| `1` | `Chat` | Interactive UTF-8 chat (pass `urgent = 1` to preempt bulk files) |
| `2` | `File` | Chunked resumable file transfer (`urgent = 0`) |
| `3` | `Bbs` | BBS / mail / door apps |
| `4` | `Image` | Compressed image payloads |
| `5` | `Winlink` | Winlink / Pat B2F session stream |
| `7` | `Telemetry` | Sensor / station telemetry |
| `8` | `IpGateway` | Phase 5 Split-TCP IP gateway |
| `9` | `Dtn` | Phase 5 Bundle Protocol v7 DTN |
| `10` | `Qso` | Rapid QSO / POTA / SOTA / Contest exchanges |
| `11` | `Aprs` | APRS / iGate datagrams |
| `12` | `Kiss` | KISS-over-TCP raw frames |
| `13` | `Bulletin` | FLAMP-style multicast bulletins (≤ 64 KiB) |
| `14` | `Relay` | Attended-only 1-hop skip-zone relay |
| `255` | `Extended` | Application-defined extension |

### Micro-Beacon Capability Bitmask (`caps`, `uint8_t`)

`0x01` `QRP` · `0x02` `POTA` · `0x04` `SOTA` · `0x08` `IGATE` · `0x10` `BBS` · `0x20` `WINLINK` · `0x40` `WIDE` · `0x80` `SPOTTER`

### Structured JSON Events (`on_event_json`)

All JSON payloads are UTF-8 NUL-terminated strings valid **only for the duration of the callback** (copy if storing):

| `event_type` | JSON Fields |
| :--- | :--- |
| `"spot_rx"` | `ts_utc`, `rx_call`, `src`, `dst`, `ftype`, `stream_id`, `gear`, `mode` (`"OHF2800"`\|`"OHF500"`), `rf_freq_hz`, `dial_freq_hz`, `carrier_hz`, `cfo_hz`, `snr_db`, `evm_db`, `delay_spread_ms`, `coherence`, `tx_grid`, `tx_pwr_dbm`, `caps` |
| `"beacon_rx"` | `spot` (same object as `spot_rx`), `beacon_seq`, `caps_names` (array of strings) |
| `"dgram_ack"` | `src`, `ack_seq`, `ok`, `snr_db`, `evm_db`, `rec_gear` |
| `"talkgroup_rx"` | `group`, `orig`, `via`, `hop`, `seq`, `gear`, `snr_db`, `carrier_hz`, `rf_freq_hz`, `text` |
| `"bulletin_rx"` | `phase`, `bid`, `orig`, `dst`, `title`, `total_blocks`, `received_blocks`, `missing_blocks`, `want_header`, `total_bytes`, `sha256_hex`, `sha_ok`, `data_b64`, `requester`, `snr_db`, `error` |
| `"qsy"` | `phase`, `qid`, `peer`, `from_hz`, `to_hz`, `from_band`, `to_band`, `is_cross_band`, `narrow`, `fallback_sec`, `requires_confirm`, `advisory`, `reason` |
| `"status"` | Full `LinkStatus` snapshot (same schema as `ohf_engine_get_status_json()`; see `LINK_STATUS` in [docs/15](15-daemon-ipc-and-telemetry.md#33-asynchronous-server-events-7350)) |
| `"trace"` | `line` (diagnostic log string) |

---

## 6. Safety, Memory Ownership & Common Pitfalls

### Ownership Matrix

| Returned By | Free With | Notes |
| :--- | :--- | :--- |
| `ohf_phy_new` / `ohf_busy_new` / `ohf_detector_new` / `ohf_engine_new` | `ohf_phy_free` / `ohf_busy_free` / `ohf_detector_free` / `ohf_engine_free` | All `*_free` calls are `NULL`-safe. |
| `ohf_phy_encode_burst`, `ohf_phy_encode_beacon` | `ohf_tx_burst_free(&burst)` | Call before reusing the same struct. |
| `ohf_phy_decode_audio_f32`, `ohf_phy_decode_audio_f64` | `ohf_rx_result_free(&res)` | Call before reusing the same struct. |
| `ohf_phy_generate_cw_id` | `ohf_free_f32(samples, len)` | Pass the exact `len` returned. |
| `ohf_engine_get_status_json`, `ohf_engine_get_heard_json` | `ohf_free_string(json)` | Do not pass to C `free()`. |
| `ohf_version_string`, `ohf_simd_backend`, `ohf_last_error` | **DO NOT FREE** | Library-owned static or thread-local strings. |
| Strings/buffers passed into callbacks (`on_stream_data`, `on_event_json`, etc.) | **DO NOT FREE** | Borrowed only during the callback; copy if needed later. |

### Threading & Real-Radio Rules (Top Footguns to Avoid)

1. **Never call `ohf_engine_stop()` or `ohf_engine_free()` from inside an engine callback.** Callbacks execute on the engine's worker thread(s), so stopping/freeing inside a callback attempts to join the current thread. Signal your main/control thread instead.
2. **Keep `user_data` alive until `ohf_engine_stop()` or `ohf_engine_free()` returns.** If you bridge two engines in-process (like `c_smoke.c`), null out cross-references under a mutex and stop *both* engines before freeing either context.
3. **Never zero out `rx_turnaround_sec`, `post_sack_yield_sec`, or `ptt_lead_sec` on a real radio.** Defaults (`0.38 s`, `1.8 s`, `0.12 s`) protect against peer PTT tails, RX mute blanking, and relay settle time. Use `0.0` only in virtual loopback tests.
4. **Always wire `on_tx_abort` (or poll `ohf_engine_tx_abort_requested()`) AND add a host PTT watchdog.** `on_tx_audio` is synchronous — if your audio write blocks without checking abort, `ohf_engine_abort()`, `ohf_engine_set_tx_hold(eng, 1)`, and `ohf_engine_stop()` cannot cut PTT mid-burst.
5. **External locking for Tiers 1–2:** `ohf_engine_t` is internally thread-safe (`ohf_engine_feed_audio_f32`, `ohf_engine_send_*`, `ohf_engine_abort`, etc. may be called concurrently from any thread). `ohf_phy_t`, `ohf_busy_t`, and `ohf_detector_t` are **not** internally locked; synchronize them if shared across threads.
6. **Check `ohf_abi_version()` and set `struct_size`:** Always initialize `ohf_engine_config_t` via `ohf_engine_config_default(callsign)` and set `cbs.struct_size = (uint32_t)sizeof(ohf_engine_callbacks_t)`.

---

## 7. Quick-Start Checklist for AI Coding Agents

If you are an AI coding agent integrating `libohf` into a host project or generating language bindings:

1. **Read the canonical sources first:** [`native/crates/ohf-ffi/include/ohf.h`](../native/crates/ohf-ffi/include/ohf.h) (complete API surface) and [`native/crates/ohf-ffi/examples/c_smoke.c`](../native/crates/ohf-ffi/examples/c_smoke.c) (working end-to-end C99 test).
2. **Pick the lowest-friction tier:** Use `ohf_engine_t` (Tier 3) for full ARQ/chat/files/beacons; use `ohf_detector_t` + `ohf_phy_t` (Tiers 1–2) for receive-only skimmers or custom protocols.
3. **Check `ohf.pc` for static links:** Never guess system linker flags — read `Libs.private` from `lib/pkgconfig/ohf.pc` (or run `cargo rustc --color never --release --locked -p ohf-ffi --lib --crate-type staticlib -- --print native-static-libs`).
4. **Enforce the 6 non-negotiable invariants in generated code:**
   - Assert `ohf_abi_version() == OHF_ABI_VERSION`.
   - Set `cbs.struct_size = sizeof(ohf_engine_callbacks_t)` and initialize `cfg` with `ohf_engine_config_default(...)`.
   - Use fixed-width `int32_t` for `ohf_status_t`, `ohf_gear_t`, and `ohf_decode_mode_t` in FFI bindings (never platform-dependent C `enum` width).
   - Pair every allocation with its exact `ohf_*_free` function (never C `free()`), and never free static/callback-borrowed pointers.
   - Make `on_tx_audio` interruptible via `on_tx_abort` / `ohf_engine_tx_abort_requested()` with a ≤ 25 s host PTT timeout.
   - Never call `ohf_engine_stop()` or `ohf_engine_free()` inside a callback.
5. **Verify your integration immediately:** Compile and run `examples/c_smoke.c` against your unpacked SDK (or built `libohf`) before writing host glue, and check `ohf_last_error()` on every non-`OHF_OK` status.
