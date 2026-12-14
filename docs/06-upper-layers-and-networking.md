# Upper Layers & Networking Architecture (L2 Link API, IP, and DTN)

Designing a fast, Part 97–compliant HF physical layer (`UW-SC-FDE + APSK + QC-LDPC + IR-HARQ`) is only half the problem. Many capable RF modems lose 40–70% of their real-world throughput above Layer 1 because upper-layer protocols assume a full-duplex, low-latency, fixed-bandwidth Ethernet pipe.

This document defines the **Layer 2 Link API** boundary for `open-hf-2800` and specifies how **native ham applications**, **TCP/IP (AMPRNet / `tun0`)**, and **Delay-Tolerant Networking (DTN)** sit cleanly on top without fighting the radio.

---

## 1. Why Naive TCP/IP Fails on HF

Connecting a standard OS network stack (`tun0` / KISS-IP) directly to an HF modem runs into five compounding failure modes:

1. **ARQ-over-ARQ Fighting (Double Retransmission):**
   `open-hf-2800` already operates **Type-II IR-HARQ** at Layer 2 so frames arrive reliably even through deep QSB fades — at the cost of variable delivery latency (0.5–6 seconds during parity repair). Standard TCP interprets sudden latency spikes as *network congestion*, collapses its congestion window (`cwnd`), and injects spurious TCP retransmissions into an L2 queue that is already repairing the original frame.
2. **Half-Duplex T/R Ping-Pong:**
   TCP’s 3-way handshake (`SYN` → `SYN-ACK` → `ACK`) plus frequent pure-ACK packets trigger repeated TX/RX turnarounds. On a Tier 1 SSB transceiver (150–250 ms mechanical relay + USB soundcard latency), chatty ACK traffic can easily waste 30–50% of total airtime.
3. **Header Bloat & OS Background Chatter:**
   A standard IPv4/TCP header consumes **40 bytes** (IPv6/TCP consumes **60 bytes**). At 10 kbps that overhead is merely wasteful; when the gearbox drops to 200 bps during a fade, a single empty TCP ACK consumes ~1.6 seconds of air time. Worse, an unfirewalled OS interface immediately attempts to send ARP, mDNS, SSDP, IPv6 neighbor discovery, NTP, and background OS telemetry out your transmitter.
4. **200× Dynamic Rate Swings:**
   `open-hf-2800` shifts seamlessly from **10,000+ bps** down to **50 bps** within a single contact. Standard TCP congestion controllers (`CUBIC`, `Reno`, `BBR`) and retransmission timers (`RTO`) thrash poorly when link capacity swings by two orders of magnitude over a half-duplex channel.
5. **The Part 97 Encryption Trap (TLS / QUIC / WireGuard / Stock Reticulum):**
   Under **47 CFR § 97.113(a)(4)**, amateur transmissions may not obscure the meaning of messages. Modern internet protocols increasingly make encryption mandatory inside the transport layer itself:
   - **QUIC (RFC 9000/9001 / HTTP/3)** mandates TLS 1.3 encryption of payload and transport metadata (cannot be disabled).
   - **HTTPS, SSH, and WireGuard** obscure payload traffic.
   - **Stock Reticulum (RNS)** enforces end-to-end encryption by default and intentionally omits a cleartext amateur mode.
   
   Any Part 97–legal HF networking layer must remain **100% cleartext** (while optionally supporting **digital signatures / authentication**, which verify sender identity without obscuring message content).

---

## 2. The Core Architectural Boundary: `open-hf-2800` Layer 2 Link API

Rather than hard-wiring `open-hf-2800` to one upper-layer protocol (either IP-only or Winlink-only), the modem core stops cleanly at a well-defined **Layer 2 Link Convergence Layer** — borrowing the best architectural lesson of NATO **STANAG 5066** (clean separation between the HF modem/ARQ engine and client subnetwork adapters) while replacing 1990s ARQ with modern **IR-HARQ**, **CBOR**, and **open `zstd`**.

### Layered Architecture

```text
┌─────────────────────────────────────────────────────────────────────────┐
│                    Pluggable Upper-Layer Profiles                       │
├──────────────────────┬──────────────────────────┬───────────────────────┤
│ Profile 1 (Day 1)    │ Profile 2 (Optional IP)  │ Profile 3 (Phase 5)   │
│ Native HF Streams &  │ HF-Tuned IP Gateway      │ Cleartext Amateur DTN │
│ Ham TNC Shim         │ (tun0 + Split-TCP PEP +  │ (BPv7-style Store &   │
│ (Pat/Winlink B2F,    │  ROHC/SCHC + Part 97     │  Forward / Multi-Hop  │
│  Chat, Resumable     │  Outbound Firewall)      │  Cross-Band Custody)  │
│  Files, CBOR+zstd)   │  AMPRNet / HTTP / MQTT   │                       │
└──────────┬───────────┴────────────┬─────────────┴───────────┬───────────┘
           │                        │                         │
           ▼                        ▼                         ▼
┌─────────────────────────────────────────────────────────────────────────┐
│             open-hf-2800 Layer 2 Link API (Local TCP / IPC)             │
│  • Multiplexed Reliable Streams (0/1-RTT, Resumable Offsets, IR-HARQ)   │
│  • Best-Effort / FEC-Only Datagrams (CQ, Beacons, Telemetry, Codec2)    │
│  • Live Link Telemetry Push (Gear, SNR, Est. bps, TX Queue, T/R Budget) │
│  • Native Callsign Addressing & Mandatory § 97.119 Station ID Framing   │
└────────────────────────────────────┬────────────────────────────────────┘
                                     ▼
┌─────────────────────────────────────────────────────────────────────────┐
│          Layer 1 PHY: UW-SC-FDE (APSK) + QC-LDPC + Turbo-FDE            │
│    2.76 kHz Wide / 500 Hz Narrow ACDS · Tier 1 SSB ↔ Tier 2 SDR/MIMO    │
└─────────────────────────────────────────────────────────────────────────┘
```

### Three Primitives Exposed by the Layer 2 API

1. **Multiplexed Reliable Streams (`STREAM_OPEN / DATA / RESUME / CLOSE`):**
   - Conceptually borrows **QUIC’s best transport ideas** (multiplexed logical streams over a single session, zero head-of-line blocking between streams, fast 0-RTT/1-RTT setup) **strictly in cleartext** on top of Layer 2 IR-HARQ.
   - **Resumable Byte Offsets:** Every stream tracks persistent transfer IDs and byte offsets. If 40m propagation collapses at 78% of a 100 KB weather chart, the session resumes cleanly at byte 78,000 when the band reopens.
   - **Optional Per-Stream Open `zstd` Compression:** Applications flag compressible payloads (text, email, JSON, HTML) vs. pre-compressed payloads (JPEG/WebP/Codec2) so the modem never wastes CPU or bytes double-compressing.
2. **Best-Effort / FEC-Only Datagrams (`DGRAM_TX / DGRAM_RX`):**
   - Single-shot LDPC-protected datagrams with **zero ARQ turnaround**.
   - Built for CQ calls, station beacons, APRS/telemetry bursts, broadcast weather bulletins, and low-latency digital voice (e.g., Codec2/FreeDV payloads).
3. **Live Link Telemetry & Backpressure (`LINK_STATUS`):**
   - Pushes real-time **current gear, measured SNR/EVM, estimated net bps, TX buffer occupancy, and active T/R burst budget** to upper-layer clients.
   - Upper layers adapt immediately (e.g., deferring bulk file transfers during a 100 bps fade while letting interactive keyboard text or ACKs fly immediately) without guessing link state from timeouts.

### Built-In Amateur Addressing, Session Isolation & § 97.119 Identification
- **L2 Wire v2 (`0x32`) 24-byte fixed header:** `ver (1B = 0x32) | ftype (1B) | flags (1B) | stream_id (1B) | seq (2B) | session_id (2B) | src (8B) | dst (8B)`. `DGRAM` frames leave out `session_id` (22 bytes).
- Layer 2 headers carry compact **8-byte compressed callsign + SSID addressing** (58-bit base-38 encoding up to **11 characters** such as `VP2E/W1AB/P-15` + 4-bit SSID + 2 flag bits, matching the L1 v2 `BurstHeader`).
- **16-bit `session_id` & `CONN_BUSY` (`0x09`):** Every connected session negotiates a non-zero 16-bit `session_id` that isolates `DATA`, `DATA_BURST`, `SACK`, `STREAM_RESUME`, and `DISCONNECT` from stale or same-callsign remnants; third-station calls to a busy station receive a rate-limited explicit `CONN_BUSY` (after checking silent-peer liveness) so callers return to `IDLE` immediately.
- **Multi-Subframe `DATA_BURST` (`0x0A`) & 32-Byte Selective-Bitmap `SACK`:** Bulk reliable transfers aggregate 2–6 independently CRC-32-checked subframes (protected by a CRC-16 directory) per ~3.5–5.5 s over while `URGENT` chat preempts immediately as single `DATA` frames. Even if a mid-burst QSB notch fails outer PHY CRC-32, intact subframes are salvaged immediately and acknowledged via a **16-bit selective ACK bitmap** inside the **32-byte** binary `SACK` (exact 1 single `G2`/`N1` codeword), lifting sustained bulk goodput to ~60–75% of PHY burst rate. A 1-bit `FLAG_TX_EPOCH` toggle on `DATA`/subframes distinguishes re-chunked lost-SACK retries from back-to-back transfers on the same `stream_id`.
- **Fail-Safe Coordinated CAT QSY (`QSY_REQ` `0x0B` / `QSY_ACK` `0x0C`, Rust `ohf-modemd` only):** Session-isolated (`session_id`) 2-phase frequency-change handshake (`accept` on old frequency → CAT retune → LBT-gated `confirm` probe on target frequency → initiator `commit` notice; the responder keeps a rollback guard until it hears the initiator has committed) with automatic rollback to the original dial frequency and narrow/wide mode if bidirectional contact is not verified within `fallback_sec` (6–60 s, default 15 s). Regional bandplan checks apply on both sides; cross-band moves require explicit operator confirmation unless the target band is listed in the station's `auto_bands` antenna/ATU whitelist.
- **§ 97.119 Station ID** is enforced centrally at Layer 2 (periodic cleartext ASCII/CW ID frame every ≤10 minutes and at end of transmission), guaranteeing regulatory compliance regardless of which upper-layer profile is running.

### Canonical 1-Byte `stream_id` Well-Known Application Registry (`0..255`)
Every Layer 2 frame carries a **1-byte `stream_id`** (`0..255`), functioning like TCP/UDP port numbers over a single HF link without wasting header bytes on every packet. Stations also advertise their active service personae via `"caps"` in `CONNECT` / `CONN_ACK`.

| `stream_id` | Constant (`StreamID`) | Application / Persona | Transport Mode |
| :---: | :--- | :--- | :--- |
| `0` | `RAW_CQ` | Raw unformatted CQ / general broadcast `DGRAM` | Broadcast FEC |
| `1` | `CHAT` | Interactive 1-to-1 DM (`URGENT` `DATA`) or Group/IRC talkgroup (`DGRAM`) | Urgent Reliable / Broadcast |
| `2` | `FILE` | Resumable chunked file transfer (CBOR header + SHA-256) | Bulk Reliable |
| `3` | `BBS` | Remote BBS / file-request RPC (`LIST`, `GET`, `MAILBOX`) | Reliable CBOR |
| `4` | `IMAGE` | Adaptive progressive images (binary file transfer as data, or Digital SSTV *only* in phone/image subbands or ≤ 500 Hz per § 97.3(c)(2)-(3)) | Bulk Reliable / Broadcast |
| `5` | `WINLINK` | Pat / Winlink B2F TNC compatibility bridge (`WinlinkTncShim`) | Bulk Reliable |
| `6` | `VOICE` | Reserved: Digital Voice frames (Codec2 / FreeDV — **phone emission**, blocked on HF RTTY/data segments per § 97.305(c)) | Low-Latency `DGRAM` |
| `7` | `TELEMETRY` | Compact CBOR heartbeats, sensor telemetry, Maidenhead grid & SNR beacons | Broadcast `DGRAM` |
| `8` | `IP_GATEWAY` | Profile 2 Split-TCP PEP + ROHC/SCHC IP gateway (`ohf-ipd`) | Reliable / `DGRAM` |
| `9` | `DTN` | Profile 3 Cleartext Amateur DTN (BPv7 store-and-forward bundles) | Bulk Reliable |
| `10` | `QSO` | Structured rapid QSO / POTA / SOTA / Contest exchanges (compact CBOR, `TUNEXT` pipelining) | Connectionless `DGRAM` |
| `11` | `APRS` | Verbatim APRS TNC2 info payloads (zero CBOR tax for HF iGates & KISS bridges) | Connectionless / 1-Shot ACK `DGRAM` |
| `12` | `KISS` | KISS-over-TCP (`:8100`) AX.25 / APRS / BPQ32 UI frames (FEC-only, automatic § 97.119 ID & LBT) | Connectionless `DGRAM` |
| `13` | `BULLETIN` | FLAMP-style multicast bulletins (compact CBOR `hdr`/`blk`/`req`, ≤ 64 KiB, optional `zstd`, SHA-256 verification, attended-only fills). **Rust `ohf-modemd` only**; the Python reference registers the ID but does not implement it | Broadcast `DGRAM` |
| `14` | `RELAY` | Attended-only 1-hop `#TALKGROUP` skip-zone relay (`RelayEnvelope`, `hop=1`, relayer identifies with own callsign per § 97.119). **Rust `ohf-modemd` only** | Broadcast `DGRAM` |
| `15 – 127` | *(Reserved)* | Future standard `open-hf-2800` profiles | — |
| `128 – 254` | *(Experimental)* | Open user-defined / experimental application sandbox | Any |
| `255` | `EXTENDED` | Reserved escape for future sub-protocol / extended service dispatch | Any |

### Connectionless Primitives for Rapid QSOs, Propagation Beacons & HF APRS iGates

Beyond 1-to-1 connected sessions, Layer 2 exposes five zero-bloat primitives tailored to POTA/SOTA activations, HF contesting, propagation spotting, and HF APRS/telemetry gateways:

1. **Promiscuous Monitor Mode & Rich `DGRAM_RX` Metadata (`SET_MONITOR`):**
   - Forwards overheard `DGRAM`s addressed to other stations with `dst`, `addressed_to_us`, `gear`, `seq`, `cfo_hz`, `carrier_hz`, `rf_freq_hz`, `delay_spread_ms`, and `coherence`, allowing S&P operators and hunters to follow an activator's QSOs and time tail-end calls cleanly.
2. **Listen-Before-Talk (LBT), Contention Jitter & `DGRAM_CANCEL`:**
   - All `DGRAM` and micro-beacon transmissions hold off while `is_rx_active()` is true, support optional randomized `backoff_ms` pileup jitter, and can be instantly aborted (`DGRAM_CANCEL`) before PTT keys.
3. **Connectionless Chase HARQ (`rv=3`) & Passive Heard List (`GET_HEARD`):**
   - Because `HARQPhyModem._soft_buf` keys on `(callsign, seq_num, gear_id, payload_len)` independently of L2 connection state, repeating a `DGRAM` with the same `seq` and **`rv=3` (self-decodable Chase refresh)** gives any receiver that caught a noisy first burst an automatic **+3 dB soft-combining boost** while remaining 100% decodable by fresh listeners.
   - Every decoded burst updates a passive **Heard List** (`snr_db`, `evm_db`, recommended Wide & 500 Hz Narrow gear, `carrier_hz`, `delay_spread_ms`, `grid`).
4. **Stateless 1-Shot Datagram ACK (`FLAG_ACK_REQ`), Named Anycast & Dedup:**
   - Named broadcast/anycast targets (`CQ`, `APRS`, `IGATE`, `BEACON`, `ALL`, `#TALKGROUP`) reuse the existing `broadcast` bit in the 8-byte `CallsignAddress`.
   - Setting `FLAG_ACK_REQ` (`0x04`) on a `DGRAM` (e.g., an APRS `:SOTA` or `:SMSGTE` message addressed to `IGATE`) requests a single compact **32-byte `SACK`** (exact 1 `G2`/`N1` codeword, `DGRAM_ACK` event) without establishing an L2 session; a 120 s `(src, seq)` deduplication cache prevents duplicate APRS-IS gating on Chase retries.
5. **Unified Propagation Spotting (`SPOT_RX`) & Header-Only Micro-Beacons (`BEACON_TX` / `BEACON_RX`):**
   - Every decoded burst (beacons, CQs, QSOs, APRS, DATA) emits a UTC `SPOT_RX` event containing CAT/configured `rf_freq_hz`, `snr_db`, `evm_db`, UW `delay_spread_ms`, `coherence`, and optional `tx_grid`/`tx_pwr_dbm`, cleanly feeding external PSKReporter IPFIX or self-hosted propagation maps without embedding internet dependencies in the modem core.
   - All text payloads (`StreamID.RAW_CQ`, `CHAT`, `QSO`, `APRS`) are **8-bit clean UTF-8** (full international Unicode & emoji support; stream clients use incremental UTF-8 decoding across chunk boundaries).

---

## 3. The Three Upper-Layer Profiles

### Profile 1 — Native HF Streams & Ham TNC Shim *(Day-1 Priority)*

**Best for:** Maximum real-world speed (~95–98% of raw PHY goodput), immediate ham adoption, zero header tax from 15 kbps down to 50 bps.

- **Lightweight Native Session Framing:** Uses compact **CBOR** control messages + optional **open `zstd`** dictionary framing directly over L2 Reliable Streams.
- **Built-In Ham Primitives:**
  - Interactive keyboard-to-keyboard chat (low-latency high-priority stream multiplexed alongside file transfers).
  - Resumable chunked file/email transfer with SHA-256 integrity checks.
  - **TNC Compatibility Shim (`WinlinkTncShim`, `StreamID.WINLINK = 5`):** Exposes a VARA-HF-compatible dual-port TCP interface (`8300` control / `8301` raw B2F data) with full `MYCALL`/`VERSION`/`COMPRESSION`/`LISTEN`/`BW500` (`G0`–`N3`)/`BW2750`/`CONNECT`/`DISCONNECT`/`ABORT`/`PTT`/`BUSY`/unacked `BUFFER` semantics so **Pat** (and Winlink Express P2P or private `linbpq` BBS gateways) can pass 1-to-1 P2P emails and EmComm forms over HF without modifying Pat. *(Official listing on the public `winlink.org` CMS network remains governed by ARSFI / Winlink Dev Team.)*

---

### Profile 2 — HF-Tuned IP Gateway (`tun0` Split-TCP PEP + Header Compression) *(Optional IP Layer)*

**Best for:** **AMPRNet (`44.0.0.0/9`)**, plain HTTP, Gemini/Gopher, MQTT telemetry, plain-text Git/rsync, BBS/telnet, RSS/weather APIs, and standard Unix/Linux networking tools.

Instead of letting raw TCP/IP collide with the HF channel, the IP profile runs a lightweight user-space daemon (`ohf-ipd`) on both ends implementing three proven satellite/tactical-HF techniques:

1. **Split-TCP Performance Enhancing Proxy (PEP):**
   - Your local application opens a completely standard TCP socket through `tun0`.
   - `ohf-ipd` **terminates TCP locally** on your machine (instantly generating local `SYN-ACK` and local TCP ACKs with <1 ms latency so the OS TCP stack stays happy and never throttles).
   - The raw application byte stream is piped over an `open-hf-2800` **L2 Reliable Stream** (zero TCP handshakes, zero TCP headers, zero TCP ACKs, and zero ARQ-over-ARQ over the air!).
   - The far-end `ohf-ipd` re-originates a clean local TCP connection to the target host/service.
   - **Result:** Standard IP applications achieve **~90–95% of native stream throughput** instead of ~30–40% under naive TCP-over-HF.
2. **ROHC / SCHC Header Compression for UDP & ICMP:**
   - Connectionless IP packets (UDP telemetry, DNS, ping/ICMP) cannot be Split-TCP proxied.
   - Applying **ROHC (RFC 3095 / 5225)** or **SCHC (RFC 8724)** compresses 28-byte IPv4/UDP (or 48-byte IPv6/UDP) headers down to **2–5 bytes** over the air, mapping directly onto L2 Best-Effort Datagrams (or Reliable Streams when requested).
3. **Strict Part 97 Outbound Firewall & Traffic Shaper (Mandatory):**
   - Automatically drops OS background noise (`mDNS`, `ARP`, `SSDP`, `NetBIOS`, IPv6 multicast, OS telemetry) before it ever reaches the modem queue.
   - Default-blocks encrypted/obscured transport ports (`443/HTTPS`, `22/SSH`, `51820/WireGuard`, QUIC) on amateur allocations to prevent accidental **§ 97.113(a)(4)** violations.
   - Prioritizes small interactive packets (DNS, telnet, chat) ahead of bulk transfers using live L2 telemetry.

---

### Profile 3 — Cleartext Amateur Delay-Tolerant Networking (DTN) *(Phase 5 Off-Grid Mesh)*

**Best for:** Multi-hop off-grid messaging, EmComm forms, cross-band routing (e.g., 20m afternoon skywave → 40m evening NVIS), and intermittent stations without simultaneous end-to-end connectivity.

- **Architecture:** A lightweight **Bundle Protocol v7 (RFC 9171 / NASA DTN)** convergence layer (e.g., integrating with open implementations like `µD3TN` or a compact CBOR amateur bundle format) riding directly over `open-hf-2800` L2 Reliable Streams.
- **Why DTN Fits HF Better Than End-to-End Routing:**
  - **Store-and-Forward Custody Transfer:** Station A transmits a bundle to Relay B on 20m and receives cryptographic/CRC custody confirmation. Even if Station C is unreachable for the next 4 hours, Relay B holds the bundle and forwards it automatically when 40m opens.
  - **Zero End-to-End RTT Sensitivity:** Multi-hop links never stall waiting for live round-trip handshakes across multiple half-duplex HF hops.
  - **Cleartext + Signed (Part 97 Compliant):** Bundles travel in **cleartext** (complying with § 97.113(a)(4)) with optional **Ed25519 digital signatures** (authenticating origin callsign and preventing tampering without obscuring content).

---

## 4. Profile Comparison & Phased Implementation Roadmap

| Profile | Air Efficiency | Works at 50–300 bps? | Works at 10+ kbps? | Part 97 Compliance Notes | Target Phase |
| :--- | :--- | :--- | :--- | :--- | :--- |
| **L2 Link API** (Streams + Datagrams + Telemetry) | **~60–75% of PHY burst rate** *(L2 Wire v2 `DATA_BURST` multi-subframe aggregation + 32B bitmap SACK)* | Yes | Yes | Enforces § 97.119 ID centrally; enforces § 97.221 / § 97.203 / § 97.305(c) in `--unattended` / CAT-aware mode and hard-locks `--narrow-only` | **Phase 2 / 3** |
| **Profile 1: Native Streams & Pat/Winlink Shim** | **~95–98%** | Excellent | Excellent | Open CBOR + optional public `zstd` (§ 97.309(a)(4)) | **Phase 3 (Day 1 On-Air)** |
| **Profile 2: Split-TCP PEP + ROHC/SCHC IP (`tun0`)** | **~90–95%** | Good (with PEP & firewall) | Excellent | Must block TLS/SSH/QUIC/OS chatter (§ 97.113(a)(4)) | **Phase 5** |
| **Profile 3: Cleartext Amateur DTN (BPv7)** | **~92–96%** | Excellent (async) | Excellent | Cleartext payload + optional signatures only (no encryption) | **Phase 5** |

### Key Design Takeaway

**Do not bake IP into Layer 1/2, and do not lock IP out.** By making Layer 2 expose **multiplexed cleartext reliable streams + FEC datagrams + live link telemetry**, `open-hf-2800` gets Day-1 maximum-efficiency native ham messaging *and* supports near-wire-speed **Split-TCP / AMPRNet IP** and **multi-hop cleartext DTN** cleanly without ever changing the over-the-air waveform.
