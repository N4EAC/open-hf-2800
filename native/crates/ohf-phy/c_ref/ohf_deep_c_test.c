/* Minimal C99 parity harness: prints 172 encoded symbols for 8 schema vectors so Rust tests
 * can compile with gcc -std=c99 -Wall -Wextra -Werror and assert bit-exact parity. */
#include "ohf_deep_encode.h"
#include <stdio.h>

static void emit(const ohfd_frame_t *f, uint8_t tier) {
    uint8_t syms[OHFD_TOTAL_SYMBOLS];
    uint32_t i;
    int rc = ohfd_encode_symbols(f, tier, syms);
    if (rc != OHFD_OK) {
        fprintf(stderr, "encode failed rc=%d\n", rc);
        return;
    }
    for (i = 0; i < OHFD_TOTAL_SYMBOLS; ++i) {
        putchar('0' + syms[i]);
    }
    putchar('\n');
}

int main(void) {
    ohfd_frame_t f;
    uint64_t p38 = 0;
    uint8_t ch[4] = { 12, 128, 255, 0 };

    ohfd_payload_beacon(0x2Bu, "POTA!", &p38);
    f = (ohfd_frame_t){ "NT7S", 0, "CN85kc", 10, 3, 0, p38 };
    emit(&f, OHFD_TIER_30);

    ohfd_payload_balloon(47, 12360, -52, 3420, 85, 1, 1, &p38);
    f = (ohfd_frame_t){ "VK2FABC", 11, "QF56od", -10, 7, 1, p38 };
    emit(&f, OHFD_TIER_60);

    ohfd_payload_weather(128, -12, 1013, 68, 14, 0x05u, &p38);
    f = (ohfd_frame_t){ "4U1UN", 13, NULL, OHFD_POWER_NA, 0, 2, p38 };
    emit(&f, OHFD_TIER_120);

    ohfd_payload_aprs_telem(ch, 0x2Au, &p38);
    f = (ohfd_frame_t){ "W0/AA0NT", 7, "DM79lv", -30, 2, 3, p38 };
    emit(&f, OHFD_TIER_30);

    ohfd_payload_short_text(1u, "US3186", &p38);
    f = (ohfd_frame_t){ "DL0NGCAT", 15, "JO62qm", 60, 5, 4, p38 };
    emit(&f, OHFD_TIER_60);

    ohfd_payload_extended_call("B/P", 0x41u, 0x1234u, &p38);
    f = (ohfd_frame_t){ "VP2E/W1A", 15, "FK88lf", 37, 1, 5, p38 };
    emit(&f, OHFD_TIER_120);

    ohfd_payload_precision_pos(77u, 31u, 45u, 18u, 4140u, 14, &p38);
    f = (ohfd_frame_t){ "GB100BBC", 9, "IO91wm", 23, 4, 6, p38 };
    emit(&f, OHFD_TIER_30);

    f = (ohfd_frame_t){ "K1ABC/P", 1, "FN42gv", 0, 6, 7, 0x2A55AA1234ULL };
    emit(&f, OHFD_TIER_60);
    return 0;
}
