# Embedding `open-hf-2800` via the C ABI (`libohf` + `ohf.h`)

`ohf-ffi` compiles the native Rust `open-hf-2800` core into a self-contained C99/C++11 shared library (`libohf.so` / `libohf.dylib` / `ohf.dll`) and static archive (`libohf.a` / `ohf.lib`) with a single header: [`ohf.h`](../native/crates/ohf-ffi/include/ohf.h).

Zero Python runtime, zero external shared-library dependencies on Windows (`+crt-static`), and runtime-dispatched SIMD (`avx2+fma` on x86_64, `neon` on ARM64, portable scalar fallback).

## Three Embedding Tiers

| Tier | Handles | Use Case |
| :--- | :--- | :--- |
| **1. L1 PHY** | `ohf_phy_t` | One-shot burst encode/decode (`G0`–`G7`, `N1`–`N3`, IR-HARQ `RV0`–`RV3`), Header-Only Micro-Beacons, and 47 CFR § 97.119(b)(1) raised-cosine CW ID audio. |
| **2. Streaming RX & BUSY** | `ohf_detector_t`, `ohf_busy_t` | Continuous 48 kHz multi-slot ZC preamble burst framing + `fix11` adaptive HF channel-busy detection. |
| **3. Layer 2 ARQ Engine** | `ohf_engine_t` | Complete half-duplex Wire v2 (`0x32`) ARQ / IR-HARQ / ACM / multiplexed stream & datagram link engine driven by caller audio, PTT, and event callbacks. |

## Building from Source

```sh
cd native
cargo build --release --locked -p ohf-ffi
```

Artifacts appear in `native/target/release/`:
- **Linux:** `libohf.so`, `libohf.a`
- **macOS:** `libohf.dylib`, `libohf.a`
- **Windows:** `ohf.dll`, `ohf.dll.lib`, `ohf.lib`

Pre-built platform SDK archives (`open-hf-2800-<version>-sdk-<target>.tar.gz` / `.zip`) are published on each GitHub Release with `include/ohf.h`, `lib/`, `lib/pkgconfig/ohf.pc`, and `examples/c_smoke.c`.

## Compiling & Linking

### Linux / macOS

```sh
# Shared library
cc -std=c99 -D_POSIX_C_SOURCE=200809L -pthread -Iinclude examples/c_smoke.c \
  -Llib -Wl,-rpath,lib -lohf -o c_smoke
./c_smoke

# Static library (Linux; omit -ldl on macOS)
cc -std=c99 -D_POSIX_C_SOURCE=200809L -pthread -Iinclude examples/c_smoke.c \
  lib/libohf.a -lpthread -ldl -lm -o c_smoke_static
./c_smoke_static
```

### Windows (MSVC)

```bat
cl /Iinclude examples\c_smoke.c /Fe:c_smoke.exe /link lib\ohf.dll.lib
copy bin\ohf.dll .
c_smoke.exe
```

To link statically against `ohf.lib` on Windows, define `OHF_STATIC` before including `ohf.h` and link `ws2_32.lib bcrypt.lib userenv.lib ntdll.lib`.

## Safety, Memory Ownership & Threading Rules

1. **ABI check:** Verify `ohf_abi_version() == OHF_ABI_VERSION` at startup.
2. **Error reporting:** Every fallible function returns an `ohf_status_t` (`OHF_OK == 0`, negative on error) and records a thread-local diagnostic retrieved with `ohf_last_error()`. All `extern "C"` boundaries catch Rust panics (`OHF_ERR_PANIC`) so unwinding never crosses FFI.
3. **Struct sizing:** Initialize `ohf_engine_config_t` with `ohf_engine_config_default(callsign)` and set `cbs.struct_size = sizeof(ohf_engine_callbacks_t)`.
4. **Ownership:**
   - Free handles with `ohf_phy_free`, `ohf_busy_free`, `ohf_detector_free`, `ohf_engine_free` (all `NULL`-safe).
   - Free returned payloads/buffers with `ohf_tx_burst_free`, `ohf_rx_result_free`, `ohf_free_f32`, or `ohf_free_string`.
   - Never free library-owned strings (`ohf_version_string`, `ohf_simd_backend`, `ohf_last_error`).
5. **Threading:**
   - `ohf_phy_t`, `ohf_busy_t`, and `ohf_detector_t` require external synchronization if shared across threads.
   - `ohf_engine_t` is internally thread-safe; callbacks fire on its internal worker thread(s), so `user_data` must remain valid until `ohf_engine_stop()` or `ohf_engine_free()` returns.

## Reference Example

See [`c_smoke.c`](../native/crates/ohf-ffi/examples/c_smoke.c) for a complete, self-contained C99 program exercising PHY encode/decode, beacons, CW ID, BUSY, streaming detection, and a full two-station L2 ARQ QSO (`DGRAM` + `CONNECT` + `STREAM_DATA` + `STATUS_JSON`).
