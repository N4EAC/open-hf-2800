/*
 * open-hf-2800 C ABI Header (`ohf.h`)
 *
 * Exposes the native Rust open-hf-2800 stack for third-party C, C++, Python (ctypes/cffi),
 * Go (cgo), Swift, and SDR host applications:
 *   1. L1 PHY (`ohf_phy_t`): UW-SC-FDE / APSK / QC-LDPC / Type-II IR-HARQ burst codec,
 *      Header-Only Micro-Beacons, and 47 CFR § 97.119(b)(1) raised-cosine CW ID audio.
 *   2. Streaming RX & Channel BUSY (`ohf_detector_t`, `ohf_busy_t`): continuous 48 kHz
 *      multi-slot ZC preamble burst segmenter and fix11 adaptive HF BUSY detector.
 *   3. Layer 2 ARQ Engine (`ohf_engine_t`): full half-duplex Wire v2 (0x32) ARQ / IR-HARQ /
 *      ACM / multiplexed stream & datagram link engine driven by host audio/PTT/event callbacks.
 *
 * Ownership & Thread-Safety Rules:
 *   - Every opaque handle (`ohf_phy_t`, `ohf_detector_t`, `ohf_busy_t`, `ohf_engine_t`) must be
 *     released with its matching `ohf_*_free()` function (all free functions are NULL-safe).
 *   - Buffers returned by `ohf_phy_encode_*`, `ohf_phy_decode_*`, `ohf_phy_generate_cw_id`, and
 *     `ohf_engine_get_*_json` must be released with `ohf_tx_burst_free`, `ohf_rx_result_free`,
 *     `ohf_free_f32`, or `ohf_free_string` respectively.
 *   - Static strings returned by `ohf_version_string()` and `ohf_simd_backend()` are library-owned
 *     and must NOT be freed. `ohf_last_error()` returns a thread-local string valid until the next
 *     `ohf_*` call on the same thread and must NOT be freed.
 *   - All `out_*` pointer parameters are pure out-parameters: callers need not pre-zero them before
 *     first use, and must free any prior contents before reusing an `ohf_tx_burst_t` or
 *     `ohf_rx_result_t` struct.
 *   - `ohf_engine_t` invokes callbacks from its internal worker thread(s); the caller's
 *     `user_data` pointer must remain valid until `ohf_engine_stop()` or `ohf_engine_free()`
 *     returns. Do NOT call `ohf_engine_stop()` or `ohf_engine_free()` from inside an engine
 *     callback (doing so would attempt to join the current thread).
 *   - `ohf_phy_t`, `ohf_detector_t`, and `ohf_busy_t` require external synchronization if shared
 *     across threads; `ohf_engine_t` is internally thread-safe.
 *
 * SPDX-License-Identifier: MIT
 */

#ifndef OHF_H
#define OHF_H

#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

#if defined(_WIN32) && !defined(OHF_STATIC)
#  if defined(OHF_BUILDING_DLL)
#    define OHF_API __declspec(dllexport)
#  else
#    define OHF_API __declspec(dllimport)
#  endif
#else
#  define OHF_API
#endif

/** Current C ABI revision. Check `ohf_abi_version() == OHF_ABI_VERSION` at load time. */
#define OHF_ABI_VERSION 1u

/** Native USB-DATA audio sample rate (Hz). */
#define OHF_AUDIO_FS_HZ 48000u

/** Default USB-DATA carrier center frequency (Hz). */
#define OHF_DEFAULT_CARRIER_HZ 1500.0

/** Fixed-width status codes returned by `ohf_*` functions (guaranteed 32-bit signed ABI). */
typedef int32_t ohf_status_t;
enum {
    OHF_OK              =  0,
    OHF_ERR_INVALID_ARG = -1,
    OHF_ERR_NULL_PTR    = -2,
    OHF_ERR_PHY         = -3,
    OHF_ERR_ENGINE      = -4,
    OHF_ERR_BUSY        = -5,
    OHF_ERR_REGULATORY  = -6,
    OHF_ERR_INTERNAL    = -7,
    OHF_ERR_PANIC       = -8
};

/** Operational modulation & coding gears (Wide 2400 Bd: G0..G7; Narrow 400 Bd: G0, N1..N3). */
typedef int32_t ohf_gear_t;
enum {
    OHF_GEAR_G0 = 0,
    OHF_GEAR_G1 = 1,
    OHF_GEAR_G2 = 2,
    OHF_GEAR_G3 = 3,
    OHF_GEAR_G4 = 4,
    OHF_GEAR_G5 = 5,
    OHF_GEAR_G6 = 6,
    OHF_GEAR_G7 = 7,
    OHF_GEAR_N1 = 8,
    OHF_GEAR_N2 = 9,
    OHF_GEAR_N3 = 10
};

/** Receiver decode mode hint. */
typedef int32_t ohf_decode_mode_t;
enum {
    OHF_MODE_AUTO   = 0,
    OHF_MODE_WIDE   = 1,
    OHF_MODE_NARROW = 2
};

/* -------------------------------------------------------------------------
 * Version, Introspection, Error & Memory Helpers
 * ------------------------------------------------------------------------- */

/** Return compiled ABI version (`OHF_ABI_VERSION`). */
OHF_API uint32_t ohf_abi_version(void);

/** Return static NUL-terminated library version string (e.g. `"0.5.4"`). Do not free. */
OHF_API const char *ohf_version_string(void);

/** Return active runtime SIMD backend (`"avx2+fma"`, `"neon"`, or `"scalar"`). Do not free. */
OHF_API const char *ohf_simd_backend(void);

/**
 * Return the last error message recorded on the calling thread, or NULL if the last call
 * succeeded. The returned pointer remains valid until the next `ohf_*` call on the same thread.
 * Do not free.
 */
OHF_API const char *ohf_last_error(void);

/** Free a NUL-terminated UTF-8 string allocated by `ohf_*`. NULL-safe. */
OHF_API void ohf_free_string(char *s);

/** Free a `float` buffer allocated by `ohf_*` (e.g. `ohf_phy_generate_cw_id`). NULL-safe. */
OHF_API void ohf_free_f32(float *ptr, size_t len);

/* -------------------------------------------------------------------------
 * Tier 1: L1 PHY (`ohf_phy_t`)
 * ------------------------------------------------------------------------- */

typedef struct ohf_phy ohf_phy_t;

/** Encoded 48 kHz mono USB-DATA audio burst. Release with `ohf_tx_burst_free()`. */
typedef struct ohf_tx_burst_t {
    float   *audio;
    size_t   audio_len;
    uint32_t sample_rate_hz;
    double   duration_sec;
} ohf_tx_burst_t;

/** Decoded PHY burst & channel telemetry. Release with `ohf_rx_result_free()`. */
typedef struct ohf_rx_result_t {
    int32_t  detected;
    int32_t  header_ok;
    int32_t  payload_ok;
    int32_t  is_beacon;
    int32_t  narrow_mode;
    int32_t  harq_combined;
    int32_t  gear_id;          /**< `ohf_gear_t` value, or -1 if header did not decode. */
    uint16_t seq_num;
    uint8_t  rv;
    uint8_t  next_rv_needed;
    double   snr_db;
    double   evm_db;
    double   cfo_hz;
    double   sro_ppm;
    double   carrier_hz;
    double   delay_spread_ms;
    double   doppler_coherence;
    char     src_callsign[16]; /**< NUL-terminated UTF-8 callsign from decoded header. */
    char     beacon_grid[12];  /**< NUL-terminated Maidenhead grid (when `is_beacon != 0`). */
    uint8_t  beacon_pwr_dbm;
    uint8_t  beacon_caps;
    uint8_t *payload;          /**< Heap-allocated payload bytes (NULL if none/failed). */
    size_t   payload_len;
} ohf_rx_result_t;

/** Create a new L1 PHY modem instance (`max_harq_entries == 0` uses default 64). */
OHF_API ohf_phy_t *ohf_phy_new(size_t max_harq_entries);

/** Destroy an L1 PHY modem instance. NULL-safe. */
OHF_API void ohf_phy_free(ohf_phy_t *phy);

/** Clear all cached IR-HARQ soft-combining buffers on `phy`. */
OHF_API ohf_status_t ohf_phy_clear_harq(ohf_phy_t *phy);

/**
 * Encode a payload byte buffer into a 48 kHz mono USB-DATA audio burst (`rv` in `0..=3`).
 * Pass `carrier_hz <= 0.0` for default `1500.0` Hz and `peak_dbfs == 0.0` for default `-1.5` dBFS.
 */
OHF_API ohf_status_t ohf_phy_encode_burst(
    const ohf_phy_t *phy,
    const uint8_t   *payload,
    size_t           payload_len,
    ohf_gear_t       gear,
    const char      *callsign,
    uint16_t         seq_num,
    uint8_t          rv,
    double           carrier_hz,
    double           peak_dbfs,
    ohf_tx_burst_t  *out_burst
);

/**
 * Encode a Header-Only Micro-Beacon burst (`narrow_mode != 0` uses 500 Hz narrow `G0`).
 * `pwr_dbm` must be in `0..=63` (returns `OHF_ERR_INVALID_ARG` if out of range).
 */
OHF_API ohf_status_t ohf_phy_encode_beacon(
    const ohf_phy_t *phy,
    const char      *callsign,
    const char      *grid,
    uint8_t          pwr_dbm,
    uint8_t          caps,
    uint16_t         seq_num,
    int32_t          narrow_mode,
    double           carrier_hz,
    double           peak_dbfs,
    ohf_tx_burst_t  *out_burst
);

/** Release heap memory inside an `ohf_tx_burst_t` and zero its fields. NULL-safe. */
OHF_API void ohf_tx_burst_free(ohf_tx_burst_t *burst);

/**
 * Blindly acquire, equalize, IR-HARQ soft-combine, and decode a mono `float` USB-DATA audio buffer.
 * Pass `sample_rate_hz <= 0.0` for 48000 Hz, `carrier_hz <= 0.0` for 1500 Hz, `max_cfo_hz <= 0.0`
 * for 250 Hz, and `turbo_passes == 0` for default 3.
 */
OHF_API ohf_status_t ohf_phy_decode_audio_f32(
    ohf_phy_t        *phy,
    const float      *samples,
    size_t            len,
    double            sample_rate_hz,
    double            carrier_hz,
    ohf_decode_mode_t mode,
    double            max_cfo_hz,
    size_t            turbo_passes,
    ohf_rx_result_t  *out_result
);

/** Same as `ohf_phy_decode_audio_f32`, taking lossless `double` audio samples. */
OHF_API ohf_status_t ohf_phy_decode_audio_f64(
    ohf_phy_t        *phy,
    const double     *samples,
    size_t            len,
    double            sample_rate_hz,
    double            carrier_hz,
    ohf_decode_mode_t mode,
    double            max_cfo_hz,
    size_t            turbo_passes,
    ohf_rx_result_t  *out_result
);

/** Release heap memory inside an `ohf_rx_result_t` and reset fields to defaults. NULL-safe. */
OHF_API void ohf_rx_result_free(ohf_rx_result_t *res);

/**
 * Generate a 47 CFR § 97.119(b)(1) raised-cosine CW ID mono `float` audio buffer.
 * Pass 0 for `sample_rate_hz`, `tone_hz`, `wpm`, or `amplitude` to use defaults (48 kHz, 750 Hz,
 * 18 WPM, 0.35 amplitude). Free `*out_samples` with `ohf_free_f32(*out_samples, *out_len)`.
 */
OHF_API ohf_status_t ohf_phy_generate_cw_id(
    const char *text,
    uint32_t    sample_rate_hz,
    double      tone_hz,
    double      wpm,
    double      amplitude,
    float     **out_samples,
    size_t     *out_len
);

/* -------------------------------------------------------------------------
 * Tier 2: Channel BUSY Detector (`ohf_busy_t`) & Streaming Burst Detector (`ohf_detector_t`)
 * ------------------------------------------------------------------------- */

typedef struct ohf_busy     ohf_busy_t;
typedef struct ohf_detector ohf_detector_t;

/**
 * Create a standalone `fix11` adaptive HF channel-busy detector.
 * Pass `sample_rate_hz <= 0.0` for 48000 Hz, `votes_needed == 0` for default (5 of 7).
 */
OHF_API ohf_busy_t *ohf_busy_new(
    double sample_rate_hz,
    double threshold_offset_db,
    size_t votes_needed,
    size_t votes_window
);

/** Destroy a channel-busy detector. NULL-safe. */
OHF_API void ohf_busy_free(ohf_busy_t *busy);

/** Feed mono `float` audio samples into `busy`; optionally writes current busy state (0/1). */
OHF_API ohf_status_t ohf_busy_push_f32(
    ohf_busy_t  *busy,
    const float *samples,
    size_t       len,
    int32_t     *out_is_busy
);

/** Feed mono `double` audio samples into `busy`; optionally writes current busy state (0/1). */
OHF_API ohf_status_t ohf_busy_push_f64(
    ohf_busy_t   *busy,
    const double *samples,
    size_t        len,
    int32_t      *out_is_busy
);

/** Return 1 if `busy` currently reports channel occupied, 0 otherwise. */
OHF_API int32_t ohf_busy_is_busy(const ohf_busy_t *busy);

/** Reset adaptive noise floor baseline (pass optional band key e.g. `"20m"` or NULL). */
OHF_API ohf_status_t ohf_busy_reset(ohf_busy_t *busy, const char *band_key);

/** Callback invoked when `ohf_detector_push_f32` frames a complete received burst. */
typedef void (*ohf_detected_burst_cb)(
    const float      *audio,
    size_t            audio_len,
    double            sample_rate_hz,
    double            carrier_hz,
    ohf_decode_mode_t mode_hint,
    void             *user_data
);

/**
 * Create a continuous multi-slot ZC preamble burst detector (shared Hilbert baseband + BUSY).
 * Pass `narrow_slots_hz == NULL` / `num_narrow_slots == 0` for single-carrier 1500 Hz mode.
 * Pass `scan_interval_sec <= 0.0` for default (0.25 s single-carrier, 0.35 s multi-slot).
 */
OHF_API ohf_detector_t *ohf_detector_new(
    double        sample_rate_hz,
    double        wide_carrier_hz,
    const double *narrow_slots_hz,
    size_t        num_narrow_slots,
    int32_t       enable_wide,
    double        scan_interval_sec
);

/** Destroy a streaming burst detector. NULL-safe. */
OHF_API void ohf_detector_free(ohf_detector_t *det);

/** Feed mono `float` audio chunk into `det`; invokes `cb` synchronously for any completed bursts. */
OHF_API ohf_status_t ohf_detector_push_f32(
    ohf_detector_t       *det,
    const float          *samples,
    size_t                len,
    int32_t               skip_idle_scan,
    ohf_detected_burst_cb cb,
    void                 *user_data
);

/** Return 1 if channel is busy (energy or active burst capture), 0 otherwise. */
OHF_API int32_t ohf_detector_is_busy(const ohf_detector_t *det);

/** Return 1 if an Open-HF burst capture is currently in progress, 0 otherwise. */
OHF_API int32_t ohf_detector_is_burst_active(const ohf_detector_t *det);

/** Reset streaming buffers and transient detector state. */
OHF_API ohf_status_t ohf_detector_reset(ohf_detector_t *det);

/* -------------------------------------------------------------------------
 * Tier 3: Full Callback-Driven Layer 2 ARQ / HARQ / ACM Engine (`ohf_engine_t`)
 * ------------------------------------------------------------------------- */

typedef struct ohf_engine ohf_engine_t;

/** Configuration for `ohf_engine_new()`. Initialize with `ohf_engine_config_default()`. */
typedef struct ohf_engine_config_t {
    uint32_t    struct_size;      /**< Must equal `sizeof(ohf_engine_config_t)`. */
    const char *callsign;         /**< Required station callsign (e.g. `"NT7S"` or `"NT7S-1"`). */
    const char *bandplan_profile; /**< Profile ID (`"us-fcc"`, `"unrestricted"`, etc.), or NULL for default. */
    double      sample_rate_hz;   /**< RX audio input sample rate (default `48000.0`). Note: `on_tx_audio` always outputs `OHF_AUDIO_FS_HZ` (48000 Hz). */
    double      wide_carrier_hz;  /**< Wide USB carrier center Hz (default `1500.0`). */
    double      dial_freq_hz;     /**< Optional initial RF dial frequency in Hz (0.0 = unset). */
    double      ack_timeout_sec;  /**< L2 ACK timeout in seconds (<= 0.0 uses default 4.0 s). */
    int32_t     narrow_only;      /**< Non-zero to restrict transmissions to 500 Hz narrow gears. */
    int32_t     unattended;       /**< Non-zero to enforce unattended ACDS regulatory checks. */
    int32_t     ignore_busy;      /**< Non-zero to override LBT channel-busy holdoff. */
    int32_t     monitor_dgrams;   /**< Non-zero to deliver overheard third-party datagrams. */
    int32_t     cw_id_enabled;    /**< Non-zero to enable automatic § 97.119 CW station ID. */
    int32_t     enforce_bandplan; /**< Non-zero to hard-enforce advisory bandplan limits. */
    /** RX->TX turnaround guard (s) after a received burst before keying a reply. Default 0.38 s
     *  (covers a peer radio's PTT tail + RX mute); use 0.0 only for in-process loopback.
     *  Negative/non-finite = default; capped at 10 s. */
    double        rx_turnaround_sec;
    /** Yield (s) after a mid-transfer SACK / HARQ NACK so the peer's next burst goes first.
     *  Default 1.8 s; 0.0 for loopback. */
    double        post_sack_yield_sec;
    /** Delay (s) between `on_ptt(1)` and `on_tx_audio` for the T/R relay to settle. Default 0.12 s;
     *  0.0 for loopback or if the host adds its own lead. */
    double        ptt_lead_sec;
    /** Optional 500 Hz narrow RX monitor slot centers (Hz, 250..2800, max 8), copied at
     *  `ohf_engine_new`. NULL/0 = single-carrier mode: narrow bursts are heard only on
     *  `wide_carrier_hz`. Set e.g. {600, 1150, 1700, 2250} to hear 4-slot narrow sessions. */
    const double *narrow_slots_hz;
    size_t        num_narrow_slots;
} ohf_engine_config_t;

/** Return a zero-initialized `ohf_engine_config_t` populated with recommended defaults. */
OHF_API ohf_engine_config_t ohf_engine_config_default(const char *callsign);

/**
 * Called by the engine to play/transmit a mono `float` USB-DATA audio burst. Synchronous: return
 * once the burst has been played, PTT drops when it returns. A blocking implementation MUST stop
 * early when `on_tx_abort` fires (or `ohf_engine_tx_abort_requested()` turns non-zero), and the
 * host must enforce its own PTT timeout (the engine's bursts never exceed 25 s).
 */
typedef void (*ohf_tx_audio_cb)(
    const float *samples,
    size_t       len,
    uint32_t     sample_rate_hz,
    void        *user_data
);

/** Called on PTT state transitions (`keyed = 1` before TX audio, `0` after TX completes). */
typedef void (*ohf_ptt_cb)(int32_t keyed, void *user_data);

/** Called when ordered stream payload bytes arrive on `stream_id`. */
typedef void (*ohf_stream_data_cb)(
    uint8_t        stream_id,
    uint64_t       offset,
    const uint8_t *data,
    size_t         len,
    int32_t        fin,
    void          *user_data
);

/** Called when a connectionless datagram payload is received. */
typedef void (*ohf_dgram_rx_cb)(
    const char    *src_callsign,
    uint8_t        stream_id,
    const uint8_t *data,
    size_t         len,
    double         snr_db,
    void          *user_data
);

/** Called on L2 FSM state changes (`"IDLE"`, `"CONNECTING"`, `"CONNECTED"`, `"DISCONNECTING"`). */
typedef void (*ohf_state_change_cb)(
    const char *state,
    const char *peer_callsign,
    void       *user_data
);

/** Called when a stream transfer is aborted (`side`: `"tx"`/`"rx"`, `by`: `"local"`/`"peer"`). */
typedef void (*ohf_stream_abort_cb)(
    uint8_t     stream_id,
    const char *side,
    const char *by,
    void       *user_data
);

/**
 * Called for structured JSON events (`"spot_rx"`, `"beacon_rx"`, `"dgram_ack"`, `"talkgroup_rx"`,
 * `"bulletin_rx"`, `"qsy"`, `"status"`, `"trace"`). Strings are valid only during the callback.
 */
typedef void (*ohf_event_json_cb)(
    const char *event_type,
    const char *json_payload,
    void       *user_data
);

/**
 * Called when Abort / TX Hold / `ohf_engine_stop()` wants the burst currently handed to
 * `on_tx_audio` cut short. Runs on the requesting thread (concurrently with `on_tx_audio`), at most
 * once per burst, possibly during the PTT lead before audio starts. Stop playback and return.
 */
typedef void (*ohf_tx_abort_cb)(void *user_data);

/** Host callback table for `ohf_engine_new()`. Any callback pointer may be NULL. */
typedef struct ohf_engine_callbacks_t {
    uint32_t            struct_size; /**< Must equal `sizeof(ohf_engine_callbacks_t)`. */
    ohf_tx_audio_cb     on_tx_audio;
    ohf_ptt_cb          on_ptt;
    ohf_stream_data_cb  on_stream_data;
    ohf_dgram_rx_cb     on_dgram_rx;
    ohf_state_change_cb on_state_change;
    ohf_stream_abort_cb on_stream_abort;
    ohf_event_json_cb   on_event_json;
    ohf_tx_abort_cb     on_tx_abort;
} ohf_engine_callbacks_t;

/** Create a new callback-driven Layer 2 ARQ engine. Call `ohf_engine_start()` to begin running. */
OHF_API ohf_engine_t *ohf_engine_new(
    const ohf_engine_config_t    *cfg,
    const ohf_engine_callbacks_t *cbs,
    void                         *user_data
);

/** Start the engine's background L2 ARQ loop. */
OHF_API ohf_status_t ohf_engine_start(ohf_engine_t *eng);

/** Stop the engine cleanly, aborting any active TX and joining worker threads. */
OHF_API ohf_status_t ohf_engine_stop(ohf_engine_t *eng);

/** Stop (if running) and destroy the engine. NULL-safe. */
OHF_API void ohf_engine_free(ohf_engine_t *eng);

/** Feed continuous mono `float` RX USB-DATA audio (at configured `sample_rate_hz`) into the engine. */
OHF_API ohf_status_t ohf_engine_feed_audio_f32(
    ohf_engine_t *eng,
    const float  *samples,
    size_t        len
);

/**
 * Inject a pre-framed mono `float` RX audio burst directly into the engine's L2 receive queue,
 * bypassing the continuous preamble scanner (ideal for loopback tests or SDR burst framing).
 */
OHF_API ohf_status_t ohf_engine_inject_burst_f32(
    ohf_engine_t     *eng,
    const float      *samples,
    size_t            len,
    double            sample_rate_hz,
    double            carrier_hz,
    ohf_decode_mode_t mode
);

/** Initiate a 1-RTT L2 ARQ connection to `remote_callsign` (`initial_gear < 0` uses default). */
OHF_API ohf_status_t ohf_engine_connect(
    ohf_engine_t *eng,
    const char   *remote_callsign,
    int32_t       initial_gear,
    double        carrier_hz
);

/** Gracefully disconnect the active session (sends `DISCONNECT` / EOT station ID). */
OHF_API ohf_status_t ohf_engine_disconnect(ohf_engine_t *eng);

/** Immediately abort active TX, clear queues, and return to `IDLE`. */
OHF_API ohf_status_t ohf_engine_abort(ohf_engine_t *eng);

/** Queue ordered payload bytes on `stream_id` (`urgent != 0` preempts bulk streams). */
OHF_API ohf_status_t ohf_engine_send_stream(
    ohf_engine_t  *eng,
    uint8_t        stream_id,
    const uint8_t *data,
    size_t         len,
    int32_t        fin,
    int32_t        urgent,
    int32_t        compressible
);

/**
 * Abort an in-flight stream transfer without dropping the QSO (`side`: `"tx"` or `"rx"`).
 * If `out_had_activity` is non-NULL, sets 1 if there was active transfer state to clear, else 0.
 */
OHF_API ohf_status_t ohf_engine_abort_stream(
    ohf_engine_t *eng,
    uint8_t       stream_id,
    const char   *side,
    int32_t      *out_had_activity
);

/**
 * Queue a connectionless datagram (`gear_id < 0` uses engine control gear).
 * Writes the assigned sequence number to `*out_seq` if non-NULL.
 */
OHF_API ohf_status_t ohf_engine_send_dgram(
    ohf_engine_t  *eng,
    const char    *dst_callsign,
    uint8_t        stream_id,
    const uint8_t *data,
    size_t         len,
    int32_t        gear_id,
    int32_t        ack_req,
    uint16_t      *out_seq
);

/**
 * Queue an immediate Header-Only Micro-Beacon transmission (`out_seq` optional).
 * `pwr_dbm` must be in `0..=63` (returns `OHF_ERR_INVALID_ARG` if out of range).
 */
OHF_API ohf_status_t ohf_engine_send_beacon(
    ohf_engine_t *eng,
    const char   *grid,
    uint8_t       pwr_dbm,
    uint8_t       caps,
    int32_t       narrow_mode,
    uint16_t     *out_seq
);

/** Update the engine's current RF dial frequency in Hz (for Part 97 checks & BUSY band memory). */
OHF_API ohf_status_t ohf_engine_set_dial_freq_hz(ohf_engine_t *eng, double freq_hz);

/** Enable or disable operator TX Hold hardware inhibit (`enabled != 0` inhibits TX). */
OHF_API ohf_status_t ohf_engine_set_tx_hold(ohf_engine_t *eng, int32_t enabled);

/** Enable or disable LBT channel-busy override (`enabled != 0` ignores busy). */
OHF_API ohf_status_t ohf_engine_set_ignore_busy(ohf_engine_t *eng, int32_t enabled);

/**
 * Poll from inside a blocking `on_tx_audio`: non-zero once Abort / TX Hold / stop wants the burst
 * being played cut short (same condition that fires `on_tx_abort`). NULL-safe (returns 0).
 */
OHF_API int32_t ohf_engine_tx_abort_requested(const ohf_engine_t *eng);

/**
 * Replace the live 500 Hz narrow RX monitor slots (Hz). `slots_hz` may be NULL when
 * `num_slots == 0` (single-carrier mode). Fails with `OHF_ERR_ENGINE` if it would remove the slot
 * of an active session.
 */
OHF_API ohf_status_t ohf_engine_set_narrow_slots_hz(
    ohf_engine_t *eng,
    const double *slots_hz,
    size_t        num_slots
);

/** Serialize current `LinkStatus` snapshot to a heap-allocated UTF-8 JSON string (`ohf_free_string`). */
OHF_API ohf_status_t ohf_engine_get_status_json(ohf_engine_t *eng, char **out_json);

/**
 * Serialize passive Heard List entries (`max_age_sec <= 0.0` returns all cached entries) to a
 * heap-allocated UTF-8 JSON array string (`ohf_free_string`).
 */
OHF_API ohf_status_t ohf_engine_get_heard_json(
    ohf_engine_t *eng,
    double        max_age_sec,
    char        **out_json
);

#ifdef __cplusplus
} /* extern "C" */
#endif

#endif /* OHF_H */
