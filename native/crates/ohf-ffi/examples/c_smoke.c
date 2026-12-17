/*
 * Portable C99 integration smoke test for `libohf` (`include/ohf.h`).
 *
 * Exercises all three C ABI tiers against the compiled shared or static library:
 *   1. Version / ABI / SIMD introspection & NULL error handling
 *   2. L1 PHY burst encode/decode (G4 wide & N2 narrow), Micro-Beacon, and CW ID
 *   3. Standalone fix11 BUSY detector & streaming MultiSlotBurstDetector
 *   4. Two-station Layer 2 ARQ QSO (`N0ALPHA` <-> `N0BRAVO`): DGRAM + CONNECT + STREAM + STATUS
 */

#include "ohf.h"

#include <stdio.h>
#include <stdlib.h>
#include <string.h>

#ifdef _WIN32
#  define WIN32_LEAN_AND_MEAN
#  include <windows.h>
typedef CRITICAL_SECTION ohf_mutex_t;
static void mu_init(ohf_mutex_t *m)    { InitializeCriticalSection(m); }
static void mu_destroy(ohf_mutex_t *m) { DeleteCriticalSection(m); }
static void mu_lock(ohf_mutex_t *m)    { EnterCriticalSection(m); }
static void mu_unlock(ohf_mutex_t *m)  { LeaveCriticalSection(m); }
static void sleep_ms(unsigned ms)      { Sleep(ms); }
#else
#  include <pthread.h>
#  include <time.h>
typedef pthread_mutex_t ohf_mutex_t;
static void mu_init(ohf_mutex_t *m)    { (void)pthread_mutex_init(m, NULL); }
static void mu_destroy(ohf_mutex_t *m) { (void)pthread_mutex_destroy(m); }
static void mu_lock(ohf_mutex_t *m)    { (void)pthread_mutex_lock(m); }
static void mu_unlock(ohf_mutex_t *m)  { (void)pthread_mutex_unlock(m); }
static void sleep_ms(unsigned ms) {
    struct timespec ts;
    ts.tv_sec = (time_t)(ms / 1000u);
    ts.tv_nsec = (long)((ms % 1000u) * 1000000u);
    nanosleep(&ts, NULL);
}
#endif

#define CHECK(cond, msg)                                                       \
    do {                                                                       \
        if (!(cond)) {                                                         \
            const char *err__ = ohf_last_error();                              \
            fprintf(stderr, "FAIL (%s:%d): %s [last_error=%s]\n",              \
                    __FILE__, __LINE__, (msg), err__ ? err__ : "(none)");      \
            return 1;                                                          \
        }                                                                      \
    } while (0)

#define CHECK_QSO(cond, msg)                                                   \
    do {                                                                       \
        if (!(cond)) {                                                         \
            const char *err__ = ohf_last_error();                              \
            fprintf(stderr, "FAIL (%s:%d): %s [last_error=%s]\n",              \
                    __FILE__, __LINE__, (msg), err__ ? err__ : "(none)");      \
            rc = 1;                                                            \
            goto cleanup_engines;                                              \
        }                                                                      \
    } while (0)

static void on_detected_burst(
    const float *audio,
    size_t audio_len,
    double sample_rate_hz,
    double carrier_hz,
    ohf_decode_mode_t mode_hint,
    void *user_data
) {
    int *hits = (int *)user_data;
    (void)audio;
    (void)sample_rate_hz;
    (void)carrier_hz;
    (void)mode_hint;
    if (audio_len > 0) {
        *hits += 1;
    }
}

typedef struct station_ctx {
    ohf_mutex_t mu;
    ohf_engine_t *peer;
    int connected;
    int ptt_events;
    int stream_done;
    int dgram_done;
    char stream_buf[256];
    size_t stream_len;
    char dgram_buf[256];
    size_t dgram_len;
} station_ctx_t;

static void on_tx_audio(
    const float *samples,
    size_t len,
    uint32_t sample_rate_hz,
    void *user_data
) {
    station_ctx_t *ctx = (station_ctx_t *)user_data;
    mu_lock(&ctx->mu);
    ohf_engine_t *peer = ctx->peer;
    mu_unlock(&ctx->mu);
    if (peer != NULL && samples != NULL && len > 0) {
        (void)ohf_engine_inject_burst_f32(
            peer, samples, len, (double)sample_rate_hz, 1500.0, OHF_MODE_AUTO
        );
    }
}

static void on_ptt(int32_t keyed, void *user_data) {
    station_ctx_t *ctx = (station_ctx_t *)user_data;
    (void)keyed;
    mu_lock(&ctx->mu);
    ctx->ptt_events += 1;
    mu_unlock(&ctx->mu);
}

static void on_state_change(const char *state, const char *peer, void *user_data) {
    station_ctx_t *ctx = (station_ctx_t *)user_data;
    (void)peer;
    if (state != NULL && strcmp(state, "CONNECTED") == 0) {
        mu_lock(&ctx->mu);
        ctx->connected = 1;
        mu_unlock(&ctx->mu);
    }
}

static void on_stream_data(
    uint8_t stream_id,
    uint64_t offset,
    const uint8_t *data,
    size_t len,
    int32_t fin,
    void *user_data
) {
    station_ctx_t *ctx = (station_ctx_t *)user_data;
    (void)stream_id;
    (void)offset;
    mu_lock(&ctx->mu);
    if (data != NULL && len > 0 && ctx->stream_len + len < sizeof(ctx->stream_buf)) {
        memcpy(ctx->stream_buf + ctx->stream_len, data, len);
        ctx->stream_len += len;
        ctx->stream_buf[ctx->stream_len] = '\0';
    }
    if (fin) {
        ctx->stream_done = 1;
    }
    mu_unlock(&ctx->mu);
}

static void on_dgram_rx(
    const char *src_callsign,
    uint8_t stream_id,
    const uint8_t *data,
    size_t len,
    double snr_db,
    void *user_data
) {
    station_ctx_t *ctx = (station_ctx_t *)user_data;
    (void)src_callsign;
    (void)stream_id;
    (void)snr_db;
    mu_lock(&ctx->mu);
    if (data != NULL && len > 0 && len < sizeof(ctx->dgram_buf)) {
        memcpy(ctx->dgram_buf, data, len);
        ctx->dgram_len = len;
        ctx->dgram_buf[len] = '\0';
        ctx->dgram_done = 1;
    }
    mu_unlock(&ctx->mu);
}

int main(void) {
    printf("libohf ABI=%u version=%s simd=%s\n",
           ohf_abi_version(), ohf_version_string(), ohf_simd_backend());
    CHECK(ohf_abi_version() == OHF_ABI_VERSION, "ABI version mismatch");
    CHECK(ohf_version_string() != NULL && strlen(ohf_version_string()) > 0, "version string empty");
    CHECK(ohf_simd_backend() != NULL, "simd backend NULL");

    /* Null-guard & last_error check */
    CHECK(ohf_phy_clear_harq(NULL) == OHF_ERR_NULL_PTR, "NULL phy should fail");
    CHECK(ohf_last_error() != NULL, "ohf_last_error() should be set after error");

    /* --- Tier 1: PHY encode/decode (G4 wide + N2 narrow + beacon + CW ID) --- */
    ohf_phy_t *phy = ohf_phy_new(0);
    CHECK(phy != NULL, "ohf_phy_new failed");

    const char *msg_w = "C99 LIBOHF WIDE G4 ROUNDTRIP";
    ohf_tx_burst_t burst;
    ohf_rx_result_t rx;
    CHECK(ohf_phy_encode_burst(
              phy, (const uint8_t *)msg_w, strlen(msg_w),
              OHF_GEAR_G4, "NT7S", 11, 0, 1500.0, -1.5, &burst) == OHF_OK,
          "encode G4 failed");
    CHECK(burst.audio != NULL && burst.audio_len > 10000, "G4 audio buffer empty");

    CHECK(ohf_phy_decode_audio_f32(
              phy, burst.audio, burst.audio_len,
              48000.0, 1500.0, OHF_MODE_WIDE, 250.0, 3, &rx) == OHF_OK,
          "decode G4 failed");
    CHECK(rx.detected == 1 && rx.header_ok == 1 && rx.payload_ok == 1, "G4 decode not OK");
    CHECK(rx.gear_id == OHF_GEAR_G4 && rx.seq_num == 11, "G4 metadata mismatch");
    CHECK(strcmp(rx.src_callsign, "NT7S") == 0, "G4 callsign mismatch");
    CHECK(rx.payload_len == strlen(msg_w) && memcmp(rx.payload, msg_w, rx.payload_len) == 0,
          "G4 payload mismatch");
    ohf_rx_result_free(&rx);
    ohf_tx_burst_free(&burst);

    const char *msg_n = "C99 NARROW N2";
    CHECK(ohf_phy_encode_burst(
              phy, (const uint8_t *)msg_n, strlen(msg_n),
              OHF_GEAR_N2, "K5PO", 22, 0, 1500.0, -1.5, &burst) == OHF_OK,
          "encode N2 failed");
    CHECK(ohf_phy_decode_audio_f32(
              phy, burst.audio, burst.audio_len,
              48000.0, 1500.0, OHF_MODE_NARROW, 250.0, 3, &rx) == OHF_OK,
          "decode N2 failed");
    CHECK(rx.payload_ok == 1 && rx.narrow_mode == 1 && rx.gear_id == OHF_GEAR_N2,
          "N2 decode mismatch");
    CHECK(rx.payload_len == strlen(msg_n) && memcmp(rx.payload, msg_n, rx.payload_len) == 0,
          "N2 payload mismatch");
    ohf_rx_result_free(&rx);
    ohf_tx_burst_free(&burst);

    CHECK(ohf_phy_encode_beacon(
              phy, "NT7S", "CN85", 37, 1, 5, 1, 1500.0, -1.5, &burst) == OHF_OK,
          "encode beacon failed");
    CHECK(ohf_phy_decode_audio_f32(
              phy, burst.audio, burst.audio_len,
              48000.0, 1500.0, OHF_MODE_NARROW, 250.0, 3, &rx) == OHF_OK,
          "decode beacon failed");
    CHECK(rx.header_ok == 1 && rx.is_beacon == 1 && strcmp(rx.beacon_grid, "CN85") == 0,
          "beacon decode mismatch");
    ohf_rx_result_free(&rx);
    ohf_tx_burst_free(&burst);

    float *cw_wav = NULL;
    size_t cw_len = 0;
    CHECK(ohf_phy_generate_cw_id("DE NT7S", 0, 0.0, 0.0, 0.0, &cw_wav, &cw_len) == OHF_OK,
          "CW ID failed");
    CHECK(cw_wav != NULL && cw_len > 10000, "CW ID audio empty");
    ohf_free_f32(cw_wav, cw_len);

    /* --- Tier 2: BUSY + Streaming Detector --- */
    ohf_busy_t *busy = ohf_busy_new(48000.0, 0.0, 0, 0);
    CHECK(busy != NULL, "ohf_busy_new failed");
    float zeros[2400];
    memset(zeros, 0, sizeof(zeros));
    int32_t busy_flag = -1;
    CHECK(ohf_busy_push_f32(busy, zeros, 2400, &busy_flag) == OHF_OK, "busy push failed");
    CHECK(busy_flag == 0 && ohf_busy_is_busy(busy) == 0, "silence should not be busy");
    ohf_busy_free(busy);

    ohf_detector_t *det = ohf_detector_new(48000.0, 1500.0, NULL, 0, 1, 0.25);
    CHECK(det != NULL, "ohf_detector_new failed");
    CHECK(ohf_phy_encode_burst(
              phy, (const uint8_t *)"DET", 3,
              OHF_GEAR_G1, "NT7S", 1, 0, 1500.0, -1.5, &burst) == OHF_OK,
          "encode G1 for detector failed");
    int det_hits = 0;
    for (int i = 0; i < 10; ++i) {
        CHECK(ohf_detector_push_f32(det, zeros, 2400, 0, on_detected_burst, &det_hits) == OHF_OK,
              "det pad pre failed");
    }
    for (size_t off = 0; off < burst.audio_len; off += 2400) {
        size_t n = burst.audio_len - off;
        if (n > 2400) n = 2400;
        CHECK(ohf_detector_push_f32(det, burst.audio + off, n, 0, on_detected_burst, &det_hits) == OHF_OK,
              "det burst push failed");
    }
    for (int i = 0; i < 10; ++i) {
        CHECK(ohf_detector_push_f32(det, zeros, 2400, 0, on_detected_burst, &det_hits) == OHF_OK,
              "det pad post failed");
    }
    CHECK(det_hits >= 1, "detector did not emit burst");
    ohf_detector_free(det);
    ohf_tx_burst_free(&burst);
    ohf_phy_free(phy);

    /* --- Tier 3: Full Two-Station L2 ARQ QSO (mutex-synchronized, clean teardown) --- */
    int rc = 0;
    ohf_engine_t *eng_a = NULL;
    ohf_engine_t *eng_b = NULL;
    char *status_json = NULL;
    station_ctx_t ctx_a;
    station_ctx_t ctx_b;
    memset(&ctx_a, 0, sizeof(ctx_a));
    memset(&ctx_b, 0, sizeof(ctx_b));
    mu_init(&ctx_a.mu);
    mu_init(&ctx_b.mu);

    ohf_engine_config_t cfg_a = ohf_engine_config_default("N0ALPHA");
    cfg_a.bandplan_profile = "unrestricted";
    cfg_a.ignore_busy = 1;
    cfg_a.cw_id_enabled = 0;
    /* In-process loopback: no radio PTT tail or relay, so skip the real-radio guards. */
    cfg_a.rx_turnaround_sec = 0.0;
    cfg_a.post_sack_yield_sec = 0.0;
    cfg_a.ptt_lead_sec = 0.0;

    ohf_engine_config_t cfg_b = ohf_engine_config_default("N0BRAVO");
    cfg_b.bandplan_profile = "unrestricted";
    cfg_b.ignore_busy = 1;
    cfg_b.cw_id_enabled = 0;
    /* In-process loopback: no radio PTT tail or relay, so skip the real-radio guards. */
    cfg_b.rx_turnaround_sec = 0.0;
    cfg_b.post_sack_yield_sec = 0.0;
    cfg_b.ptt_lead_sec = 0.0;

    ohf_engine_callbacks_t cbs;
    memset(&cbs, 0, sizeof(cbs));
    cbs.struct_size = (uint32_t)sizeof(ohf_engine_callbacks_t);
    cbs.on_tx_audio = on_tx_audio;
    cbs.on_ptt = on_ptt;
    cbs.on_state_change = on_state_change;
    cbs.on_stream_data = on_stream_data;
    cbs.on_dgram_rx = on_dgram_rx;

    eng_a = ohf_engine_new(&cfg_a, &cbs, &ctx_a);
    eng_b = ohf_engine_new(&cfg_b, &cbs, &ctx_b);
    CHECK_QSO(eng_a != NULL && eng_b != NULL, "ohf_engine_new failed");

    mu_lock(&ctx_a.mu);
    ctx_a.peer = eng_b;
    mu_unlock(&ctx_a.mu);
    mu_lock(&ctx_b.mu);
    ctx_b.peer = eng_a;
    mu_unlock(&ctx_b.mu);

    CHECK_QSO(ohf_engine_start(eng_a) == OHF_OK, "start A failed");
    CHECK_QSO(ohf_engine_start(eng_b) == OHF_OK, "start B failed");

    const char *dgram_text = "CQ C99 DGRAM";
    uint16_t dg_seq = 0;
    CHECK_QSO(ohf_engine_send_dgram(
                  eng_a, "N0BRAVO", 1,
                  (const uint8_t *)dgram_text, strlen(dgram_text),
                  OHF_GEAR_G1, 0, &dg_seq) == OHF_OK,
              "send_dgram failed");

    CHECK_QSO(ohf_engine_connect(eng_a, "N0BRAVO", OHF_GEAR_G2, 1500.0) == OHF_OK,
              "connect A->B failed");

    const char *stream_text = "Hello from C99 over open-hf-2800 L2 ARQ!";
    CHECK_QSO(ohf_engine_send_stream(
                  eng_a, 1,
                  (const uint8_t *)stream_text, strlen(stream_text),
                  1, 1, 1) == OHF_OK,
              "send_stream failed");

    for (int iter = 0; iter < 400; ++iter) {
        int done_a = 0;
        int done_b = 0;
        mu_lock(&ctx_a.mu);
        done_a = ctx_a.connected;
        mu_unlock(&ctx_a.mu);
        mu_lock(&ctx_b.mu);
        done_b = ctx_b.dgram_done && ctx_b.stream_done;
        mu_unlock(&ctx_b.mu);
        if (done_a && done_b) {
            break;
        }
        sleep_ms(25);
    }

    CHECK_QSO(ohf_engine_get_status_json(eng_a, &status_json) == OHF_OK, "get_status_json failed");
    CHECK_QSO(status_json != NULL && strstr(status_json, "\"CONNECTED\"") != NULL,
              "A status JSON should show CONNECTED");

cleanup_engines:
    if (status_json != NULL) {
        ohf_free_string(status_json);
    }
    /* Clear cross-references under locks, then stop BOTH worker threads before freeing either engine. */
    mu_lock(&ctx_a.mu);
    ctx_a.peer = NULL;
    mu_unlock(&ctx_a.mu);
    mu_lock(&ctx_b.mu);
    ctx_b.peer = NULL;
    mu_unlock(&ctx_b.mu);

    if (eng_a != NULL) {
        (void)ohf_engine_stop(eng_a);
    }
    if (eng_b != NULL) {
        (void)ohf_engine_stop(eng_b);
    }
    ohf_engine_free(eng_a);
    ohf_engine_free(eng_b);

    if (rc == 0) {
        if (ctx_a.connected != 1) {
            fprintf(stderr, "FAIL: A did not reach CONNECTED\n");
            rc = 1;
        } else if (ctx_a.ptt_events < 2) {
            fprintf(stderr, "FAIL: PTT callback did not fire\n");
            rc = 1;
        } else if (ctx_b.dgram_done != 1 || strcmp(ctx_b.dgram_buf, dgram_text) != 0) {
            fprintf(stderr, "FAIL: B did not receive exact datagram\n");
            rc = 1;
        } else if (ctx_b.stream_done != 1 || strcmp(ctx_b.stream_buf, stream_text) != 0) {
            fprintf(stderr, "FAIL: B did not receive exact stream payload\n");
            rc = 1;
        }
    }

    mu_destroy(&ctx_a.mu);
    mu_destroy(&ctx_b.mu);

    if (rc == 0) {
        printf("PASS: all libohf C ABI tiers verified (PHY + Detector/BUSY + L2 ARQ QSO)\n");
    }
    return rc;
}
