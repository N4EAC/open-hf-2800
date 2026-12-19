//! Comprehensive Layer 2 engine, Part 97 regulatory, TX safety, CW ID, and end-to-end
//! two-station UW-SC-FDE RF loopback integration tests.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use ohf_l2::{
    build_calibration_waveform, evaluate_tx_policy, pack_file_bytes_payload, AutoFileReceiver,
    EngineCallbacks, EngineConfig, LinkState, OpenHFLinkEngine, SimChannelHub, TxPolicyInput,
};
use ohf_proto::{GearId, StreamId};

fn wait_until<F: Fn() -> bool>(timeout: Duration, cond: F) -> bool {
    let start = Instant::now();
    while start.elapsed() < timeout {
        if cond() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(15));
    }
    cond()
}

// ---------------------------------------------------------------------------
// 1. US FCC Part 97 Regulatory Policy (Wave 1 + beta.9)
// ---------------------------------------------------------------------------

#[test]
fn regulatory_part97_60m_6m_phone_data_and_unattended() {
    let check = |unattended, dial_hz, gear, tx_kind, stream_id, is_reply| {
        evaluate_tx_policy(TxPolicyInput {
            unattended,
            narrow_locked: false,
            dial_hz: Some(dial_hz),
            has_live_cat: true,
            gear,
            carrier_hz: 1500.0,
            tx_kind,
            stream_id,
            is_interrogation_reply: is_reply,
        })
    };

    // US 60m Channel 1 (USB dial 5330.5 kHz + 1500 Hz = 5332.0 kHz center -> 5330.6..5333.4)
    let ok_ch1 = check(false, 5_330_500.0, GearId::G4, "data", Some(StreamId::Chat as u8), false);
    assert!(ok_ch1.allowed, "60m Ch1 should allow attended G4: {}", ok_ch1.reason);

    // US 60m between channels (5340.0 kHz) must be blocked
    assert!(!check(false, 5_340_000.0, GearId::G4, "data", Some(StreamId::Chat as u8), false).allowed);

    // US 60m unattended must be blocked
    assert!(!check(true, 5_330_500.0, GearId::N1, "conn_ack", None, true).allowed);

    // US 6m CW-only segment (50.000..50.100 MHz) blocks digital data
    assert!(!check(false, 50_050_000.0, GearId::G4, "data", Some(StreamId::Chat as u8), false).allowed);
    assert!(check(false, 50_200_000.0, GearId::G4, "data", Some(StreamId::Chat as u8), false).allowed);

    // Phone-only segment (14.200 MHz) blocks Chat/File data, allows Voice
    assert!(!check(false, 14_200_000.0, GearId::G4, "data", Some(StreamId::Chat as u8), false).allowed);
    assert!(check(false, 14_200_000.0, GearId::G4, "data", Some(StreamId::Voice as u8), false).allowed);

    // Data-only segment (14.105 MHz) blocks Voice
    assert!(!check(false, 14_105_000.0, GearId::G4, "data", Some(StreamId::Voice as u8), false).allowed);

    // Unattended outside ACDS wide (14.070 MHz): wide blocked, narrow interrogation reply allowed
    assert!(!check(true, 14_070_000.0, GearId::G2, "conn_ack", None, true).allowed);
    assert!(check(true, 14_070_000.0, GearId::N1, "conn_ack", None, true).allowed);

    // Unattended automatic beacon allowed on 10m 28.200..28.300, blocked on 20m
    assert!(check(true, 28_250_000.0, GearId::G0, "beacon", None, false).allowed);
    assert!(!check(true, 14_105_000.0, GearId::G0, "beacon", None, false).allowed);
}

// ---------------------------------------------------------------------------
// 2. TX Hold, Auto-Expire, QSY Stale Drop, ABORT, Calibration & CW ID
// ---------------------------------------------------------------------------

#[test]
fn tx_hold_qsy_drop_expire_abort_and_cw_id() {
    let hub = SimChannelHub::new();
    let rig = hub.attach("NT7S");
    rig.set_cat_freq(Some(14_105_000.0), true);

    let mut cfg = EngineConfig::new("NT7S");
    cfg.tx_expire_sec = 0.0;
    cfg.cw_id_enabled = true;
    let engine = OpenHFLinkEngine::new(cfg, rig.clone(), None, None).unwrap();

    // Narrow-locked refuses widening
    let mut cfg_n = EngineConfig::new("NT7S");
    cfg_n.narrow_only = true;
    let eng_n = OpenHFLinkEngine::new(cfg_n, rig.clone(), None, None).unwrap();
    assert!(!eng_n.set_narrow_only(false));
    assert!(eng_n.get_status().regulatory_blocks >= 1);

    // TX Hold prevents keying
    engine.set_tx_hold(true);
    let seq = engine
        .send_datagram("CQ", b"HOLD TEST", Some(GearId::G4), StreamId::Chat as u8, None, 0, false, None, 0.0)
        .unwrap();
    engine.run_tick(Duration::from_millis(5));
    assert_eq!(rig.tx_burst_count(), 0);
    let st = engine.get_status();
    assert!(st.tx_hold);
    assert_eq!(st.pending_dgrams, 1);
    assert_eq!(st.tx_pending[0].seq, seq);
    assert_eq!(st.tx_pending[0].state, "waiting");

    // QSY >= 100 Hz drops stale held datagram and resets busy baseline
    let (qsy_ok, detail, actual) = engine.set_dial_freq_hz(7_102_000.0);
    assert!(qsy_ok);
    assert_eq!(detail, "cat");
    assert_eq!(actual, Some(7_102_000.0));
    assert_eq!(engine.get_status().pending_dgrams, 0);
    assert!(rig.busy_resets() >= 1);

    // Release TX Hold -> new datagram transmits cleanly
    engine.set_tx_hold(false);
    engine
        .send_datagram("CQ", b"GO NOW", Some(GearId::G4), StreamId::Chat as u8, None, 0, false, None, 0.0)
        .unwrap();
    engine.run_tick(Duration::from_millis(5));
    assert_eq!(rig.tx_burst_count(), 1);

    // Auto-expire while channel is busy (minimum 1.0 s)
    rig.set_busy(true);
    engine.set_tx_expire_sec(1.0);
    engine
        .send_datagram("CQ", b"EXPIRE ME", Some(GearId::G4), StreamId::Chat as u8, None, 0, false, None, 0.0)
        .unwrap();
    engine.run_tick(Duration::from_millis(5));
    assert_eq!(engine.get_status().pending_dgrams, 1);
    std::thread::sleep(Duration::from_millis(1050));
    engine.run_tick(Duration::from_millis(5));
    assert_eq!(engine.get_status().pending_dgrams, 0);
    assert!(engine
        .get_status()
        .tx_history
        .iter()
        .any(|h| h.state == "expired"));
    rig.set_busy(false);

    // Periodic § 97.119 CW ID must NOT fire while IDLE (issue #62), and DOES fire during an active link
    engine.force_periodic_id_due();
    engine.run_tick(Duration::from_millis(5));
    assert_eq!(rig.cw_tx_count(), 0);
    assert_eq!(engine.get_status().cw_id_tx_count, 0);

    // Active link + overdue periodic ID triggers CW ID; ABORT clears session + queue cleanly
    engine.connect("KH6/W1ABC", None, None).unwrap();
    assert_eq!(engine.link_state(), LinkState::Connecting);
    engine.force_periodic_id_due();
    engine.run_tick(Duration::from_millis(5));
    assert_eq!(rig.cw_tx_count(), 1);
    assert_eq!(engine.get_status().cw_id_tx_count, 1);
    engine.abort();
    assert_eq!(engine.link_state(), LinkState::Idle);
    assert_eq!(
        engine.get_status().last_disconnect_reason.as_deref(),
        Some("aborted")
    );

    // Calibration waveform builders (tone + burst_g4)
    let (tone, g_t) = build_calibration_waveform("tone", "NT7S", false, None).unwrap();
    assert_eq!(tone.len(), 48_000);
    assert_eq!(g_t, GearId::G4);
    let (ofdm, g_b) = build_calibration_waveform("burst_g4", "NT7S", false, None).unwrap();
    assert!(!ofdm.is_empty());
    assert_eq!(g_b, GearId::G4);
}

// ---------------------------------------------------------------------------
// 3. Full End-to-End Two-Station + Third-Station Over-the-PHY RF Loopback QSO
// ---------------------------------------------------------------------------

#[test]
fn end_to_end_two_station_rf_qso_file_urgent_chat_conn_busy_beacon_and_dgram_ack() {
    let hub = SimChannelHub::new();
    let rig_a = hub.attach("NT7S-1");
    let rig_b = hub.attach("KH6/W1ABC-2");
    let rig_c = hub.attach("K7POTA");

    let mut cfg_a = EngineConfig::new("NT7S-1");
    cfg_a.ack_timeout_sec = 2.0;
    cfg_a.cw_id_enabled = true;
    let mut cfg_b = EngineConfig::new("KH6/W1ABC-2");
    cfg_b.ack_timeout_sec = 2.0;
    cfg_b.cw_id_enabled = true;
    let mut cfg_c = EngineConfig::new("K7POTA");
    cfg_c.ack_timeout_sec = 2.0;
    cfg_c.cw_id_enabled = false;

    let eng_a = OpenHFLinkEngine::new(cfg_a, rig_a.clone(), None, None).unwrap();
    let eng_b = OpenHFLinkEngine::new(cfg_b, rig_b.clone(), None, None).unwrap();
    let eng_c = OpenHFLinkEngine::new(cfg_c, rig_c.clone(), None, None).unwrap();

    let b_chat_rx: Arc<Mutex<Vec<u8>>> = Arc::new(Mutex::new(Vec::new()));
    let b_chat_order: Arc<Mutex<Vec<&'static str>>> = Arc::new(Mutex::new(Vec::new()));
    let b_file_done = Arc::new(AtomicBool::new(false));
    let b_file_sha_ok = Arc::new(AtomicBool::new(false));
    let tmp_dir = std::env::temp_dir().join(format!("ohf_l2_e2e_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp_dir);
    let auto_rx = Arc::new(Mutex::new(AutoFileReceiver::new(&tmp_dir).unwrap()));

    let b_chat_c = Arc::clone(&b_chat_rx);
    let b_ord_c = Arc::clone(&b_chat_order);
    let b_auto_c = Arc::clone(&auto_rx);
    let b_done_c = Arc::clone(&b_file_done);
    let b_sha_c = Arc::clone(&b_file_sha_ok);

    let b_beacon_count = Arc::new(AtomicUsize::new(0));
    let b_bcn_c = Arc::clone(&b_beacon_count);
    let a_dgram_acked = Arc::new(AtomicBool::new(false));
    let a_dack_c = Arc::clone(&a_dgram_acked);
    let b_dgram_rx_count = Arc::new(AtomicUsize::new(0));
    let b_drx_c = Arc::clone(&b_dgram_rx_count);
    let a_resume_off = Arc::new(Mutex::new(None::<u64>));
    let a_res_c = Arc::clone(&a_resume_off);

    eng_b.set_callbacks(EngineCallbacks {
        on_stream_data: Some(Arc::new(move |sid, off, chunk, fin| {
            if sid == StreamId::Chat as u8 {
                b_chat_c.lock().unwrap().extend_from_slice(&chunk);
                b_ord_c.lock().unwrap().push("chat");
            } else if sid == StreamId::File as u8 {
                b_ord_c.lock().unwrap().push("file");
                let (_, completion) = b_auto_c.lock().unwrap().feed_chunk(
                    off as usize,
                    &chunk,
                    fin,
                    Some(25.0),
                    Some("NT7S-1"),
                );
                if let Some(done) = completion {
                    b_sha_c.store(done.sha_ok == Some(true), Ordering::SeqCst);
                    b_done_c.store(true, Ordering::SeqCst);
                }
            }
        })),
        on_beacon_rx: Some(Arc::new(move |info| {
            if info.spot["tx_grid"].as_str() == Some("CN85") {
                b_bcn_c.fetch_add(1, Ordering::SeqCst);
            }
        })),
        on_dgram_rx: Some(Arc::new(move |_src, _sid, _payload, _snr| {
            b_drx_c.fetch_add(1, Ordering::SeqCst);
        })),
        ..Default::default()
    });

    eng_a.set_callbacks(EngineCallbacks {
        on_dgram_ack: Some(Arc::new(move |ack| {
            if ack.ok && ack.src == "KH6/W1ABC-2" {
                a_dack_c.store(true, Ordering::SeqCst);
            }
        })),
        on_stream_resume_req: Some(Arc::new(move |sid, rx_off| {
            if sid == StreamId::File as u8 {
                *a_res_c.lock().unwrap() = Some(rx_off);
            }
        })),
        ..Default::default()
    });

    eng_a.start();
    eng_b.start();
    eng_c.start();

    // 1. Header-Only Micro-Beacon (Wide G1) + Heard List
    eng_a.send_beacon_now(Some("CN85"), Some(37), Some(0x03), Some(false), None);
    assert!(
        wait_until(Duration::from_secs(10), || b_beacon_count.load(Ordering::SeqCst) >= 1),
        "B should receive A's micro-beacon"
    );
    assert!(!eng_b.get_heard(None).is_empty());

    // 2. Connectionless DGRAM with ack_req=true + dedup on duplicate seq
    let dg_seq = eng_a
        .send_datagram(
            "KH6/W1ABC-2",
            b"POTA SPOT 14.105",
            Some(GearId::G4),
            StreamId::Aprs as u8,
            None,
            0,
            true,
            None,
            0.0,
        )
        .unwrap();
    assert!(
        wait_until(Duration::from_secs(10), || a_dgram_acked.load(Ordering::SeqCst)),
        "A should receive 1-shot DGRAM SACK from B"
    );
    assert_eq!(b_dgram_rx_count.load(Ordering::SeqCst), 1);
    eng_a
        .send_datagram(
            "KH6/W1ABC-2",
            b"POTA SPOT 14.105",
            Some(GearId::G4),
            StreamId::Aprs as u8,
            Some(dg_seq),
            3,
            false,
            None,
            0.0,
        )
        .unwrap();
    assert!(wait_until(Duration::from_secs(5), || eng_a.is_tx_idle()));
    std::thread::sleep(Duration::from_millis(150));
    assert_eq!(b_dgram_rx_count.load(Ordering::SeqCst), 1);

    // 3. 1-RTT CONNECT handshake (with 11-char compound callsign + SSID)
    eng_a.connect("KH6/W1ABC-2", None, None).unwrap();
    assert!(
        wait_until(Duration::from_secs(10), || {
            eng_a.link_state() == LinkState::Connected && eng_b.link_state() == LinkState::Connected
        }),
        "A and B should reach CONNECTED"
    );
    assert!(eng_a.current_tx_gear() as u8 >= GearId::G4 as u8);
    // Both ends advertise the wide-ladder N1 bridge in CONNECT / CONN_ACK.
    assert!(eng_a.peer_supports_wide_n1() && eng_b.peer_supports_wide_n1());

    // 4. Third station K7POTA calls B -> B rejects with CONN_BUSY
    eng_c.connect("KH6/W1ABC-2", None, None).unwrap();
    assert!(
        wait_until(Duration::from_secs(10), || {
            eng_c.link_state() == LinkState::Idle
                && eng_c.get_status().last_disconnect_reason.as_deref() == Some("busy")
        }),
        "K7POTA should receive CONN_BUSY and return to IDLE"
    );
    assert_eq!(eng_b.link_state(), LinkState::Connected);

    // 5. Concurrent bulk File (Stream #2) + URGENT Chat (Stream #1) preemption
    let file_bytes: Vec<u8> = (0..4096).map(|i| ((i * 37 + 13) & 0xFF) as u8).collect();
    let (framed_file, _) = pack_file_bytes_payload("telemetry.bin", &file_bytes);
    eng_a.open_stream(StreamId::File as u8, "file", true, false, 0);
    eng_a.open_stream(StreamId::Chat as u8, "chat", true, true, 0);
    eng_a
        .send_stream_data(StreamId::File as u8, &framed_file, true, Some(false), Some(true))
        .unwrap();
    eng_a
        .send_stream_data(StreamId::Chat as u8, b"URGENT HELLO 73!", false, Some(true), Some(true))
        .unwrap();

    assert!(
        wait_until(Duration::from_secs(15), || {
            b_file_done.load(Ordering::SeqCst)
                && *b_chat_rx.lock().unwrap() == b"URGENT HELLO 73!"
        }),
        "File and URGENT chat should both arrive cleanly"
    );
    assert!(b_file_sha_ok.load(Ordering::SeqCst), "Received file SHA-256 must pass");
    assert_eq!(
        b_chat_order.lock().unwrap().first().copied(),
        Some("chat"),
        "URGENT Stream #1 chat must preempt Stream #2 bulk file"
    );

    // 6. STREAM_RESUME handshake
    eng_b.request_stream_resume(StreamId::File as u8, 1024);
    assert!(
        wait_until(Duration::from_secs(10), || *a_resume_off.lock().unwrap() == Some(1024)),
        "A should receive STREAM_RESUME offset=1024"
    );

    // 7. Graceful DISCONNECT + EOT CW ID on both sides
    eng_a.disconnect();
    assert!(
        wait_until(Duration::from_secs(10), || {
            eng_a.link_state() == LinkState::Idle
                && eng_b.link_state() == LinkState::Idle
                && rig_a.cw_tx_count() >= 1
                && rig_b.cw_tx_count() >= 1
        }),
        "Both stations should return to IDLE and send EOT CW ID"
    );

    eng_a.stop();
    eng_b.stop();
    eng_c.stop();
    let _ = std::fs::remove_dir_all(&tmp_dir);
}

// ---------------------------------------------------------------------------
// 4. Type-II IR-HARQ RV0 -> NACK(next_rv=1) -> RV1 Soft-Combining Repair
// ---------------------------------------------------------------------------

#[test]
fn type2_ir_harq_rv0_to_rv1_repair_over_impaired_channel() {
    let hub = SimChannelHub::new();
    let rig_a = hub.attach("NT7S");
    let rig_b = hub.attach("W7AW");

    let mut cfg_a = EngineConfig::new("NT7S");
    cfg_a.initial_gear = GearId::G4;
    cfg_a.max_gear = GearId::G4;
    cfg_a.ack_timeout_sec = 2.0;
    cfg_a.cw_id_enabled = false;
    let mut cfg_b = EngineConfig::new("W7AW");
    cfg_b.initial_gear = GearId::G4;
    cfg_b.max_gear = GearId::G4;
    cfg_b.ack_timeout_sec = 2.0;
    cfg_b.cw_id_enabled = false;

    let eng_a = OpenHFLinkEngine::new(cfg_a, rig_a.clone(), None, None).unwrap();
    let eng_b = OpenHFLinkEngine::new(cfg_b, rig_b.clone(), None, None).unwrap();

    let rx_data: Arc<Mutex<Vec<u8>>> = Arc::new(Mutex::new(Vec::new()));
    let rx_c = Arc::clone(&rx_data);
    eng_b.set_callbacks(EngineCallbacks {
        on_stream_data: Some(Arc::new(move |_sid, _off, chunk, _fin| {
            rx_c.lock().unwrap().extend_from_slice(&chunk);
        })),
        ..Default::default()
    });

    eng_a.start();
    eng_b.start();

    eng_a.connect("W7AW", Some(GearId::G4), None).unwrap();
    assert!(wait_until(Duration::from_secs(10), || {
        eng_a.link_state() == LinkState::Connected && eng_b.link_state() == LinkState::Connected
    }));

    // Corrupt tail 12% of the FIRST data burst from NT7S -> W7AW so header passes
    // (Pi/2-BPSK R1/4) while G4 16-APSK R3/4 RV0 payload fails CRC-32, triggering RV1 repair!
    let impaired_once = Arc::new(AtomicBool::new(false));
    let imp_flag = Arc::clone(&impaired_once);
    hub.set_impairment(Some(Arc::new(move |src, _dst, iq| {
        if src == "NT7S" && !imp_flag.swap(true, Ordering::SeqCst) {
            let mut out = iq.to_vec();
            let start = (out.len() * 88) / 100;
            for (k, s) in out[start..].iter_mut().enumerate() {
                let sign = if k % 2 == 0 { 1.0 } else { -1.0 };
                *s = num_complex::Complex64::new(sign * 1.8, -sign * 1.8);
            }
            Some(out)
        } else {
            Some(iq.to_vec())
        }
    })));

    let payload = b"IR-HARQ Type-II RV0+RV1 soft-combining verification payload! ".repeat(5);
    eng_a
        .send_stream_data(StreamId::Chat as u8, &payload, true, Some(true), Some(false))
        .unwrap();

    assert!(
        wait_until(Duration::from_secs(15), || *rx_data.lock().unwrap() == payload),
        "IR-HARQ RV0+RV1 should repair corrupted payload and deliver exact bytes"
    );
    assert!(
        eng_a.get_status().harq_repairs_tx >= 1,
        "Sender should have transmitted at least one HARQ RV>0 repair burst"
    );
    assert!(
        eng_b.get_status().harq_repairs_rx >= 1,
        "Receiver should have soft-combined RV0+RV1 successfully"
    );

    eng_a.stop();
    eng_b.stop();
}

// ---------------------------------------------------------------------------
// 5. Unattended § 97.221(c)(2) Narrow-Forced Session & Restore + Session Fencing (#3, #39)
// ---------------------------------------------------------------------------

#[test]
fn unattended_narrow_forced_session_and_session_id_fencing_and_lost_disconnect() {
    let hub = SimChannelHub::new();
    let rig_gw = hub.attach("W7AW-10");
    let rig_cli = hub.attach("NT7S");

    // 14.070 MHz is in HF RTTY/data (narrow ACDS ok) but OUTSIDE § 97.221(b) wide ACDS!
    rig_gw.set_cat_freq(Some(14_070_000.0), true);
    rig_cli.set_cat_freq(Some(14_070_000.0), true);

    let mut cfg_gw = EngineConfig::new("W7AW-10");
    cfg_gw.unattended = true;
    cfg_gw.narrow_only = false;
    cfg_gw.ack_timeout_sec = 2.0;
    cfg_gw.cw_id_enabled = false;

    let mut cfg_cli = EngineConfig::new("NT7S");
    cfg_cli.ack_timeout_sec = 2.0;
    cfg_cli.cw_id_enabled = false;

    let gw = OpenHFLinkEngine::new(cfg_gw, rig_gw.clone(), None, None).unwrap();
    let cli = OpenHFLinkEngine::new(cfg_cli, rig_cli.clone(), None, None).unwrap();

    // Unattended station refuses ignore_busy override
    assert!(!gw.set_ignore_busy(true));

    gw.start();
    cli.start();

    // Client initiates wide CONNECT -> unattended gateway forces 500 Hz narrow for this session
    cli.connect("W7AW-10", None, None).unwrap();
    assert!(
        wait_until(Duration::from_secs(12), || {
            gw.link_state() == LinkState::Connected && cli.link_state() == LinkState::Connected
        }),
        "Gateway and client should connect in narrow-forced session"
    );
    assert!(gw.get_status().narrow_only, "Gateway must force narrow outside § 97.221(b)");
    assert!(cli.get_status().narrow_only, "Client must follow CONN_ACK FLAG_NARROW");

    let active_sid = gw.get_status().session_id;
    assert_ne!(active_sid, 0);

    // Inject a forged DISCONNECT from a wrong session_id -> must be IGNORED (#3)
    let wrong_sid = if active_sid == 0x5555 { 0x5556 } else { 0x5555 };
    let mut bad_disc = ohf_l2::L2Frame::new(
        ohf_l2::FrameType::Disconnect,
        ohf_l2::CallsignAddress::parse("NT7S").unwrap(),
        ohf_l2::CallsignAddress::parse("W7AW-10").unwrap(),
    );
    bad_disc.seq = 999;
    bad_disc.session_id = wrong_sid;
    let wire_bad = ohf_l2::pack_l2_frame(&bad_disc).unwrap();
    let tx_bad = ohf_phy::HarqPhyModem::default()
        .encode_harq_burst_default(&wire_bad, GearId::N1, "NT7S", 999, 0)
        .unwrap();
    rig_gw.inject_rx(ohf_l2::RxBurstPacket::from_baseband(
        tx_bad.baseband_iq,
        1500.0,
        ohf_phy::DecodeMode::Auto,
    ));
    std::thread::sleep(Duration::from_millis(250));
    assert_eq!(
        gw.link_state(),
        LinkState::Connected,
        "DISCONNECT with wrong session_id must be ignored"
    );

    // Now drop gateway's first DISCONNECT on the wire so client thinks it is still CONNECTED (#39)
    let drop_disc_once = Arc::new(AtomicBool::new(false));
    let drop_flag = Arc::clone(&drop_disc_once);
    hub.set_impairment(Some(Arc::new(move |src, _dst, iq| {
        if src == "W7AW-10" && !drop_flag.swap(true, Ordering::SeqCst) {
            None // simulate lost DISCONNECT in half-duplex collision
        } else {
            Some(iq.to_vec())
        }
    })));

    gw.disconnect();
    assert!(
        wait_until(Duration::from_secs(10), || gw.link_state() == LinkState::Idle),
        "Gateway should transition to IDLE"
    );
    // Gateway must restore its base wide mode after leaving the narrow-forced session!
    assert!(
        !gw.get_status().narrow_only,
        "Gateway should restore base wide mode after narrow-forced session ends"
    );
    assert_eq!(cli.link_state(), LinkState::Connected, "Client missed lost DISCONNECT");

    // Client sends stale DATA -> gateway detects stale (peer, sid) and re-sends DISCONNECT (#39)!
    cli.send_stream_data(StreamId::Chat as u8, b"ARE YOU STILL THERE?", false, Some(true), Some(false))
        .unwrap();
    assert!(
        wait_until(Duration::from_secs(12), || cli.link_state() == LinkState::Idle),
        "Gateway should re-send DISCONNECT on stale DATA so client returns to IDLE"
    );

    gw.stop();
    cli.stop();
}

// ---------------------------------------------------------------------------
// 6. v0.4.0-beta.10 (PR #42 / fix10+fix11): Live BUSY Settings, Band Memory Context & held_sec
// ---------------------------------------------------------------------------

#[test]
fn beta10_live_busy_settings_band_context_dial_changed_and_held_sec_excludes_air_time() {
    let hub = SimChannelHub::new();
    let rig = hub.attach("NT7S");
    rig.set_cat_freq(None, false);

    let tmp_log = std::env::temp_dir().join(format!("ohf_l2_beta10_log_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp_log);
    let logger = Arc::new(ohf_l2::FieldTrialLogger::new(&tmp_log, "NT7S", false, 0).unwrap());

    let engine = OpenHFLinkEngine::new(
        EngineConfig::new("NT7S"),
        rig.clone(),
        None,
        Some(logger.clone()),
    )
    .unwrap();

    // 1. Default LinkStatus reports fix11 busy settings
    let st0 = engine.get_status();
    assert_eq!(st0.busy_sensitivity.as_deref(), Some("normal"));
    assert_eq!(st0.busy_threshold_offset_db, Some(0.0));

    // 2. Live set_busy_settings validates, clamps (-6..=12), updates status & detector
    assert!(engine.set_busy_settings(Some("bogus"), None, "test").is_err());
    assert!(engine.set_busy_settings(None, Some(f64::NAN), "test").is_err());
    assert!(engine.set_busy_settings(None, Some(f64::INFINITY), "test").is_err());

    let (p, off) = engine.set_busy_settings(Some("low"), Some(20.0), "setup").unwrap();
    assert_eq!(p, "low");
    assert_eq!(off, 12.0); // clamped to +12 dB
    // low preset (+3 dB, 7/9) + 12 dB extra = +15 dB, 7-of-9 hops
    assert_eq!(rig.applied_busy_sensitivity(), Some((15.0, 7, 9)));
    let st1 = engine.get_status();
    assert_eq!(st1.busy_sensitivity.as_deref(), Some("low"));
    assert_eq!(st1.busy_threshold_offset_db, Some(12.0));

    // 3. Live set_tx_expire updates status & logs
    assert_eq!(engine.set_tx_expire(Some(45.0), "setup"), Some(45.0));
    assert_eq!(engine.get_status().tx_expire_sec, Some(45.0));
    assert_eq!(engine.set_tx_expire(None, "setup"), None);
    assert_eq!(engine.get_status().tx_expire_sec, None);

    // 4. Initial tick with unknown dial -> delayed CAT reports 80m 3.581 MHz -> request_busy_band_context("80m", true)
    engine.run_tick(Duration::from_millis(5));
    assert!(rig.band_contexts().is_empty());
    rig.set_cat_freq(Some(3_581_000.0), true);
    engine.run_tick(Duration::from_millis(5));
    assert_eq!(rig.band_contexts(), vec![("80m".to_owned(), true)]);
    assert_eq!(rig.busy_resets(), 0); // initial band context does NOT reset learning

    // 5. QSY to 20m -> resets baseline with band="20m" and logs dial_changed
    rig.set_cat_freq(Some(14_105_000.0), true);
    engine.run_tick(Duration::from_millis(5));
    assert_eq!(rig.busy_resets(), 1);
    assert_eq!(rig.last_reset_band().as_deref(), Some("20m"));
    assert_eq!(ohf_l2::busy_band_key(Some(5_330_500.0), false).as_deref(), Some("60m"));
    assert_eq!(ohf_l2::busy_band_key(Some(14_105_000.0), true).as_deref(), Some("20m|narrow"));

    // 6. fix10: held_sec ends at gated TX start (does NOT include blocking TX air time!)
    rig.set_busy(true);
    engine
        .send_datagram(
            "CQ",
            b"HOLD AIR TIME TEST",
            Some(GearId::G4),
            StreamId::Chat as u8,
            None,
            0,
            false,
            None,
            0.0,
        )
        .unwrap();
    engine.run_tick(Duration::from_millis(5));
    assert!(engine.get_status().tx_waiting_busy);

    // Channel clears; give TX a 350 ms simulated on-air duration
    rig.set_busy(false);
    rig.set_tx_delay(Duration::from_millis(350));
    engine.run_tick(Duration::from_millis(5));
    assert!(!engine.get_status().tx_waiting_busy);

    let log_text = std::fs::read_to_string(&logger.log_path).unwrap();
    assert!(log_text.contains("\"kind\":\"busy_settings_changed\""));
    assert!(log_text.contains("\"kind\":\"tx_expire_changed\""));
    assert!(log_text.contains("\"kind\":\"dial_changed\""));
    assert!(log_text.contains("\"new_band\":\"20m\""));
    // Check that TX hold ended logged held_sec < 0.25s (well below the 0.35s TX air time)
    let hold_end_line = log_text
        .lines()
        .find(|l| l.contains("TX hold ended"))
        .expect("TX hold ended log line");
    let hold_ev: serde_json::Value = serde_json::from_str(hold_end_line).unwrap();
    let held_sec = hold_ev["held_sec"].as_f64().unwrap();
    assert!(
        held_sec < 0.25,
        "held_sec ({held_sec}) should exclude 0.35s blocking TX air time"
    );

    let _ = std::fs::remove_dir_all(&tmp_log);
}



// ---------------------------------------------------------------------------
// 7. RX decode CFO range matches Python (max_cfo_hz=250): a burst 180 Hz off still decodes
// ---------------------------------------------------------------------------

#[test]
fn engine_decodes_burst_with_180hz_frequency_offset() {
    let hub = SimChannelHub::new();
    let rig_a = hub.attach("NT7S");
    let rig_b = hub.attach("W7AW");

    let mut cfg_a = EngineConfig::new("NT7S");
    cfg_a.cw_id_enabled = false;
    let mut cfg_b = EngineConfig::new("W7AW");
    cfg_b.cw_id_enabled = false;
    let eng_a = OpenHFLinkEngine::new(cfg_a, rig_a.clone(), None, None).unwrap();
    let eng_b = OpenHFLinkEngine::new(cfg_b, rig_b.clone(), None, None).unwrap();

    let rx_payloads: Arc<Mutex<Vec<Vec<u8>>>> = Arc::new(Mutex::new(Vec::new()));
    let rx_c = Arc::clone(&rx_payloads);
    eng_b.set_callbacks(EngineCallbacks {
        on_dgram_rx: Some(Arc::new(move |_src, _sid, payload, _snr| {
            rx_c.lock().unwrap().push(payload.to_vec());
        })),
        ..Default::default()
    });

    // +180 Hz carrier offset: outside the old 120 Hz search range, inside Python's 250 Hz.
    const CFO_HZ: f64 = 180.0;
    let fs = ohf_proto::BASEBAND_FS_HZ as f64;
    hub.set_impairment(Some(Arc::new(move |_src, _dst, iq| {
        let w = 2.0 * std::f64::consts::PI * CFO_HZ / fs;
        Some(
            iq.iter()
                .enumerate()
                .map(|(n, &s)| s * num_complex::Complex64::from_polar(1.0, w * n as f64))
                .collect(),
        )
    })));

    eng_a.start();
    eng_b.start();

    let payload = b"CFO 180 HZ OFFSET DECODE CHECK DE NT7S";
    eng_a
        .send_datagram("W7AW", payload, Some(GearId::G4), StreamId::Chat as u8, None, 0, false, None, 0.0)
        .unwrap();
    assert!(
        wait_until(Duration::from_secs(10), || rx_payloads
            .lock()
            .unwrap()
            .iter()
            .any(|p| p.as_slice() == payload)),
        "datagram sent with a +180 Hz offset should decode (engine max_cfo_hz must be 250 like Python)"
    );

    eng_a.stop();
    eng_b.stop();
}

#[test]
fn tx_check_logs_include_cat_rig_metadata_and_dial_freq() {
    let hub = SimChannelHub::new();
    let rig_a = hub.attach("NT7S");
    let rig_b = hub.attach("W7AW");
    rig_a.set_cat_freq(Some(14_115_000.0), true);
    rig_b.set_cat_freq(Some(14_115_000.0), true);

    let tmp_log = std::env::temp_dir().join(format!("ohf_l2_txchk_log_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp_log);
    let logger_a = Arc::new(ohf_l2::FieldTrialLogger::new(&tmp_log, "NT7S", false, 0).unwrap());

    let mut cfg_a = EngineConfig::new("NT7S");
    cfg_a.initial_gear = GearId::G4;
    cfg_a.cw_id_enabled = false;
    let mut cfg_b = EngineConfig::new("W7AW");
    cfg_b.initial_gear = GearId::G4;
    cfg_b.cw_id_enabled = false;

    let eng_a = OpenHFLinkEngine::new(cfg_a, rig_a, None, Some(logger_a.clone())).unwrap();
    let eng_b = OpenHFLinkEngine::new(cfg_b, rig_b, None, None).unwrap();
    eng_a.start();
    eng_b.start();

    eng_a.connect("W7AW", Some(GearId::G4), None).unwrap();
    assert!(
        wait_until(Duration::from_secs(10), || {
            eng_a.get_status().state == "CONNECTED" && eng_b.get_status().state == "CONNECTED"
        }),
        "stations should connect"
    );
    eng_a
        .send_stream_data(
            StreamId::Chat as u8,
            b"Multi-radio EVM telemetry test",
            true,
            Some(false),
            Some(false),
        )
        .unwrap();
    assert!(
        wait_until(Duration::from_secs(10), || {
            eng_a.get_status().tx_check.state == "confirmed"
        }),
        "clean baseband link should confirm tx_check"
    );

    eng_a.stop();
    eng_b.stop();
    logger_a.close();

    let raw = std::fs::read_to_string(&logger_a.log_path).unwrap();
    let events: Vec<serde_json::Value> = raw
        .lines()
        .filter_map(|l| serde_json::from_str(l).ok())
        .collect();
    let reports: Vec<&serde_json::Value> = events
        .iter()
        .filter(|e| e.get("kind").and_then(|v| v.as_str()) == Some("tx_check_report"))
        .collect();
    let confirmed: Vec<&serde_json::Value> = events
        .iter()
        .filter(|e| e.get("kind").and_then(|v| v.as_str()) == Some("tx_check_confirmed"))
        .collect();
    assert!(!reports.is_empty(), "expected at least one tx_check_report event");
    assert_eq!(confirmed.len(), 1, "expected exactly one tx_check_confirmed event");
    for ev in [reports[0], confirmed[0]] {
        assert_eq!(ev.get("peer").and_then(|v| v.as_str()), Some("W7AW"));
        assert_eq!(ev.get("cat_rig_model").and_then(|v| v.as_i64()), Some(1));
        assert_eq!(ev.get("cat_rig_name").and_then(|v| v.as_str()), Some("SimRig"));
        // Whole hertz, encoded as an integer to match the Python core.
        assert_eq!(ev.get("dial_freq_hz").and_then(|v| v.as_i64()), Some(14_115_000));
        assert!(ev.get("evm_db").and_then(|v| v.as_f64()).is_some());
        assert!(ev.get("reports").and_then(|v| v.as_u64()).unwrap_or(0) >= 1);
    }
    let _ = std::fs::remove_dir_all(&tmp_log);
}

#[test]
fn regional_bandplan_profiles_uk_rsgb_and_unrestricted() {
    use ohf_l2::evaluate_tx_policy_with_profile;
    use ohf_proto::{builtin_profile, AdvisoryKind};

    let uk = builtin_profile("uk-rsgb").unwrap();
    let check_uk = |enforce_bandplan, dial_hz, gear| {
        evaluate_tx_policy_with_profile(
            &uk,
            enforce_bandplan,
            TxPolicyInput {
                unattended: false,
                narrow_locked: false,
                dial_hz: Some(dial_hz),
                has_live_cat: true,
                gear,
                carrier_hz: 1500.0,
                tx_kind: "dgram",
                stream_id: Some(StreamId::Chat as u8),
                is_interrogation_reply: false,
            },
        )
    };

    // UK RSGB 80m wide digimode calling (3.605 MHz): allowed (would be blocked by US FCC!)
    let wide_3605 = check_uk(false, 3_605_000.0, GearId::G2);
    assert!(wide_3605.allowed, "UK 3.605 wide must be allowed: {}", wide_3605.reason);
    assert!(wide_3605.advisory.is_none());

    // UK RSGB 80m 3.581 MHz (500 Hz bandplan segment):
    // - default (enforce_bandplan=false): allowed with SuggestNarrow advisory
    // - strict  (enforce_bandplan=true):  hard-blocked with force_narrow=true
    // - narrow  (N1):                     cleanly allowed with zero advisory
    let wide_3581_warn = check_uk(false, 3_581_000.0, GearId::G2);
    assert!(wide_3581_warn.allowed);
    let adv = wide_3581_warn.advisory.expect("expected SuggestNarrow advisory at 3.581 wide");
    assert_eq!(adv.kind, AdvisoryKind::SuggestNarrow);
    assert_eq!(adv.max_bw_hz, 500);

    let wide_3581_strict = check_uk(true, 3_581_000.0, GearId::G2);
    assert!(!wide_3581_strict.allowed);
    assert!(wide_3581_strict.force_narrow);

    let narrow_3581 = check_uk(true, 3_581_000.0, GearId::N1);
    assert!(narrow_3581.allowed, "UK 3.581 N1 must be allowed: {}", narrow_3581.reason);
    assert!(narrow_3581.advisory.is_none());

    // UK 60m Ofcom bandlets: 5.366 MHz allowed; gap 5.345 MHz legally blocked
    assert!(check_uk(false, 5_366_000.0, GearId::G2).allowed);
    assert!(!check_uk(false, 5_345_000.0, GearId::G2).allowed);

    // Unrestricted allows 3.605 wide without block, still emits IBP keep-out warning at 14.0985 wide
    let unr = builtin_profile("unrestricted").unwrap();
    let unr_3605 = evaluate_tx_policy_with_profile(
        &unr,
        false,
        TxPolicyInput {
            unattended: false,
            narrow_locked: false,
            dial_hz: Some(3_605_000.0),
            has_live_cat: true,
            gear: GearId::G4,
            carrier_hz: 1500.0,
            tx_kind: "dgram",
            stream_id: Some(StreamId::Chat as u8),
            is_interrogation_reply: false,
        },
    );
    assert!(unr_3605.allowed);
    assert!(unr_3605.advisory.is_none());

    let unr_ibp = evaluate_tx_policy_with_profile(
        &unr,
        false,
        TxPolicyInput {
            unattended: false,
            narrow_locked: false,
            dial_hz: Some(14_098_500.0),
            has_live_cat: true,
            gear: GearId::G2,
            carrier_hz: 1500.0,
            tx_kind: "dgram",
            stream_id: Some(StreamId::Chat as u8),
            is_interrogation_reply: false,
        },
    );
    assert!(unr_ibp.allowed);
    assert_eq!(unr_ibp.advisory.unwrap().kind, AdvisoryKind::Keepout);
}

#[test]
fn engine_live_profile_switch_updates_id_interval_and_advisory() {
    use ohf_proto::{builtin_profile, AdvisoryKind};

    let hub = SimChannelHub::new();
    let rig = hub.attach("M9IAN");
    rig.set_cat_freq(Some(3_581_000.0), true);

    let cfg = EngineConfig::new("M9IAN");
    let engine = OpenHFLinkEngine::new(cfg, rig.clone(), None, None).unwrap();
    let st0 = engine.get_status();
    assert_eq!(st0.profile_id, "us-fcc");
    assert!((st0.id_due_in_sec - 540.0).abs() < 1.0);
    assert!(st0.bandplan_advisory.is_none());

    // Switch live to uk-rsgb: ID interval updates to 840s (15 min - 60s), and 3.581 wide emits SuggestNarrow
    engine
        .set_profile(builtin_profile("uk-rsgb").unwrap(), Some(false))
        .unwrap();
    let st1 = engine.get_status();
    assert_eq!(st1.profile_id, "uk-rsgb");
    assert!((st1.id_due_in_sec - 840.0).abs() < 1.0);
    assert_eq!(
        st1.bandplan_advisory.as_ref().map(|a| a.kind),
        Some(AdvisoryKind::SuggestNarrow)
    );

    // Switching to 500 Hz Narrow clears the advisory immediately
    assert!(engine.set_narrow_only(true));
    let st2 = engine.get_status();
    assert!(st2.narrow_only);
    assert!(st2.bandplan_advisory.is_none());
}

#[test]
fn us_image_stream_allowed_in_data_segments_like_python() {
    // Image streams go out as ordinary modem data frames. The pre-profile US rules (and Python's
    // regulatory.py) never mode-checked StreamID.IMAGE, so an image at the 14.115 calling
    // frequency must still be allowed under us-fcc, both via the legacy entry point and the
    // profile-driven evaluator with strict bandplan enforcement.
    use ohf_l2::evaluate_tx_policy_with_profile;
    use ohf_proto::builtin_profile;

    let us = builtin_profile("us-fcc").unwrap();
    for dial in [14_115_000.0, 7_088_000.0, 3_581_000.0, 14_200_000.0] {
        let inp = TxPolicyInput {
            unattended: false,
            narrow_locked: false,
            dial_hz: Some(dial),
            has_live_cat: true,
            gear: GearId::G4,
            carrier_hz: 1500.0,
            tx_kind: "data",
            stream_id: Some(StreamId::Image as u8),
            is_interrogation_reply: false,
        };
        let legacy = evaluate_tx_policy(inp);
        assert!(legacy.allowed, "image at {dial} blocked: {}", legacy.reason);
        let strict = evaluate_tx_policy_with_profile(&us, true, inp);
        assert!(strict.allowed, "image at {dial} blocked (strict): {}", strict.reason);
    }
    // Voice stays blocked in the data segment.
    let voice = evaluate_tx_policy(TxPolicyInput {
        unattended: false,
        narrow_locked: false,
        dial_hz: Some(14_115_000.0),
        has_live_cat: true,
        gear: GearId::G4,
        carrier_hz: 1500.0,
        tx_kind: "data",
        stream_id: Some(StreamId::Voice as u8),
        is_interrogation_reply: false,
    });
    assert!(!voice.allowed);
}

#[test]
fn unattended_engine_refuses_live_profile_change() {
    use ohf_proto::{builtin_profile, default_profile};

    let hub = SimChannelHub::new();
    let rig = hub.attach("NT7S-1");
    rig.set_cat_freq(Some(7_088_000.0), true);
    let mut cfg = EngineConfig::new("NT7S-1");
    cfg.unattended = true;
    let engine = OpenHFLinkEngine::new(cfg, rig.clone(), None, None).unwrap();

    // `unrestricted` marks every segment unattended = "wide": it must not be swappable in.
    let err = engine
        .set_profile(builtin_profile("unrestricted").unwrap(), Some(false))
        .unwrap_err();
    assert!(err.contains("--unattended"), "unexpected error: {err}");
    assert_eq!(engine.active_profile().id, "us-fcc");

    // A doctored copy of the same ID is refused too.
    let mut doctored = default_profile();
    doctored.rules.unattended_vhf_above_hz = Some(1);
    assert!(engine.set_profile(doctored, None).is_err());
    assert_eq!(engine.active_profile().rules.unattended_vhf_above_hz, Some(50_100_000));

    // Re-pushing the identical startup profile (what the GUI does on connect) is fine.
    engine.set_profile(default_profile(), Some(true)).unwrap();
    assert!(engine.is_enforce_bandplan());
}

#[test]
fn explicit_id_interval_survives_live_profile_switch() {
    use ohf_proto::builtin_profile;

    let hub = SimChannelHub::new();
    let rig = hub.attach("NT7S-1");
    let mut cfg = EngineConfig::new("NT7S-1");
    cfg.id_interval_sec = 300.0;
    let engine = OpenHFLinkEngine::new(cfg, rig.clone(), None, None).unwrap();
    assert!((engine.id_interval_sec() - 300.0).abs() < 1e-6);
    engine
        .set_profile(builtin_profile("uk-rsgb").unwrap(), None)
        .unwrap();
    assert!(
        (engine.id_interval_sec() - 300.0).abs() < 1e-6,
        "operator's --id-interval-sec was overwritten: {}",
        engine.id_interval_sec()
    );

    // Without an explicit interval, the profile still drives it (UK 15 min - 60 s).
    let cfg2 = EngineConfig::new("NT7S-2");
    let rig2 = hub.attach("NT7S-2");
    let engine2 = OpenHFLinkEngine::new(cfg2, rig2, None, None).unwrap();
    engine2
        .set_profile(builtin_profile("uk-rsgb").unwrap(), None)
        .unwrap();
    assert!((engine2.id_interval_sec() - 840.0).abs() < 1e-6);
}

// ---------------------------------------------------------------------------
// 7. v0.5.2 Shared-Channel NAV/CSMA, #TALKGROUP 1-Hop Relay & FLAMP Bulletins
// ---------------------------------------------------------------------------

#[test]
fn nav_defers_shared_channel_dgram_and_qsy_or_override_clears() {
    let hub = SimChannelHub::new();
    let rig_a = hub.attach("NT7S");
    let rig_b = hub.attach("W7PEER");
    let rig_c = hub.attach("K7LIST");
    let rig_u = hub.attach("W7AUTO");

    rig_a.set_cat_freq(Some(14_105_000.0), true);
    rig_b.set_cat_freq(Some(14_105_000.0), true);
    rig_c.set_cat_freq(Some(14_105_000.0), true);
    rig_u.set_cat_freq(Some(14_105_000.0), true);

    let eng_a = OpenHFLinkEngine::new(EngineConfig::new("NT7S"), rig_a.clone(), None, None).unwrap();
    let _eng_b = OpenHFLinkEngine::new(EngineConfig::new("W7PEER"), rig_b.clone(), None, None).unwrap();
    let eng_c = OpenHFLinkEngine::new(EngineConfig::new("K7LIST"), rig_c.clone(), None, None).unwrap();
    let mut cfg_u = EngineConfig::new("W7AUTO");
    cfg_u.unattended = true;
    let eng_u = OpenHFLinkEngine::new(cfg_u, rig_u.clone(), None, None).unwrap();

    // A sends a CONNECT to B; third-party stations C and U overhear it and set NAV.
    eng_a.connect("W7PEER", None, None).unwrap();
    eng_a.run_tick(Duration::from_millis(5));
    assert_eq!(rig_a.tx_burst_count(), 1);

    eng_c.run_tick(Duration::from_millis(5));
    eng_u.run_tick(Duration::from_millis(5));

    let st_c = eng_c.get_status();
    assert!(
        st_c.nav_remaining_sec > 0.5,
        "expected third-party NAV > 0.5s, got {}",
        st_c.nav_remaining_sec
    );
    assert!(
        st_c.nav_source.as_deref().unwrap_or("").contains("NT7S"),
        "expected nav_source to reference NT7S, got {:?}",
        st_c.nav_source
    );

    // While NAV is active, C's queued shared-channel datagram must defer.
    eng_c
        .send_datagram("#PNWNET", b"HELLO", Some(GearId::G2), StreamId::Chat as u8, None, 0, false, None, 0.0)
        .unwrap();
    eng_c.run_tick(Duration::from_millis(5));
    assert_eq!(rig_c.tx_burst_count(), 0, "NAV should defer shared-channel TX");

    // Unattended station U also sets NAV and cannot override BUSY/NAV.
    assert!(eng_u.get_status().nav_remaining_sec > 0.5);
    assert!(!eng_u.set_ignore_busy(true));

    // QSY >= 100 Hz on C clears NAV and drops stale queued datagram cleanly.
    let (ok, _, _) = eng_c.set_dial_freq_hz(7_088_000.0);
    assert!(ok);
    let st_c_after_qsy = eng_c.get_status();
    assert_eq!(st_c_after_qsy.nav_remaining_sec, 0.0);
    assert!(st_c_after_qsy.nav_source.is_none());
    assert_eq!(st_c_after_qsy.pending_dgrams, 0);

    // Attended override bypasses NAV.
    eng_a.abort();
    eng_a.set_dial_freq_hz(7_088_000.0);
    eng_a.connect("W7PEER", None, None).unwrap();
    eng_a.run_tick(Duration::from_millis(5));
    eng_c.run_tick(Duration::from_millis(5));
    assert!(eng_c.get_status().nav_remaining_sec > 0.5);
    assert!(eng_c.set_ignore_busy(true));
    eng_c
        .send_datagram("#PNWNET", b"URGENT", Some(GearId::G2), StreamId::Chat as u8, None, 0, false, None, 0.0)
        .unwrap();
    eng_c.run_tick(Duration::from_millis(5));
    assert_eq!(rig_c.tx_burst_count(), 1, "attended override should bypass NAV");
}

#[test]
fn roundtable_talkgroup_1hop_skip_zone_relay_dedup_and_unattended_refusal() {
    use ohf_l2::TalkgroupRxEvent;

    let hub = SimChannelHub::new();
    // Skip-zone topology:
    //   NT7S (A) cannot reach K7SKIP (C) directly, nor vice-versa.
    //   W7REL (B) hears A and reaches C.
    //   N7BOTH (D) hears both A and B (must receive message only once — deduped).
    hub.set_impairment(Some(Arc::new(|sender, dst, iq| {
        if (sender == "NT7S" && dst == "K7SKIP") || (sender == "K7SKIP" && dst == "NT7S") {
            None
        } else {
            Some(iq.to_vec())
        }
    })));

    let rig_a = hub.attach("NT7S");
    let rig_b = hub.attach("W7REL");
    let rig_c = hub.attach("K7SKIP");
    let rig_d = hub.attach("N7BOTH");
    let rig_u = hub.attach("W7AUTO");

    let rx_b: Arc<Mutex<Vec<TalkgroupRxEvent>>> = Arc::new(Mutex::new(Vec::new()));
    let rx_c: Arc<Mutex<Vec<TalkgroupRxEvent>>> = Arc::new(Mutex::new(Vec::new()));
    let rx_d: Arc<Mutex<Vec<TalkgroupRxEvent>>> = Arc::new(Mutex::new(Vec::new()));

    let mk_cb = |sink: Arc<Mutex<Vec<TalkgroupRxEvent>>>| EngineCallbacks {
        on_talkgroup_rx: Some(Arc::new(move |ev| {
            sink.lock().unwrap().push(ev);
        })),
        ..Default::default()
    };

    let eng_a = OpenHFLinkEngine::new(EngineConfig::new("NT7S"), rig_a.clone(), None, None).unwrap();
    let eng_b = OpenHFLinkEngine::new(EngineConfig::new("W7REL"), rig_b.clone(), None, None).unwrap();
    let eng_c = OpenHFLinkEngine::new(EngineConfig::new("K7SKIP"), rig_c.clone(), None, None).unwrap();
    let eng_d = OpenHFLinkEngine::new(EngineConfig::new("N7BOTH"), rig_d.clone(), None, None).unwrap();
    eng_b.set_callbacks(mk_cb(rx_b.clone()));
    eng_c.set_callbacks(mk_cb(rx_c.clone()));
    eng_d.set_callbacks(mk_cb(rx_d.clone()));

    let mut cfg_u = EngineConfig::new("W7AUTO");
    cfg_u.unattended = true;
    let eng_u = OpenHFLinkEngine::new(cfg_u, rig_u.clone(), None, None).unwrap();

    // Unattended station hard-refuses auto-relay and manual relay.
    assert!(eng_u.set_relay_enabled(true).is_err());
    assert!(eng_u.relay_last_talkgroup(None).is_err());

    // All attended stations join #PNWNET; B & C enable attended 1-hop relay.
    assert_eq!(eng_a.join_talkgroup("pnwnet").unwrap(), "#PNWNET");
    assert_eq!(eng_b.join_talkgroup("#PNWNET").unwrap(), "#PNWNET");
    assert_eq!(eng_c.join_talkgroup("#PNWNET").unwrap(), "#PNWNET");
    assert_eq!(eng_d.join_talkgroup("#PNWNET").unwrap(), "#PNWNET");
    assert!(eng_b.set_relay_enabled(true).unwrap());
    assert!(eng_c.set_relay_enabled(true).unwrap());

    // A transmits a direct #PNWNET message.
    eng_a
        .send_datagram("#PNWNET", b"CQ PNWNET DE NT7S", Some(GearId::G2), StreamId::Chat as u8, None, 0, false, None, 0.0)
        .unwrap();

    let delivered = wait_until(Duration::from_secs(5), || {
        eng_a.run_tick(Duration::from_millis(10));
        eng_b.run_tick(Duration::from_millis(10));
        eng_c.run_tick(Duration::from_millis(10));
        eng_d.run_tick(Duration::from_millis(10));
        !rx_c.lock().unwrap().is_empty()
    });
    assert!(delivered, "K7SKIP should receive NT7S message via W7REL 1-hop relay");

    // Pump extra ticks to verify C never re-relays hop=1 and D never sees duplicates.
    for _ in 0..25 {
        eng_b.run_tick(Duration::from_millis(10));
        eng_c.run_tick(Duration::from_millis(10));
        eng_d.run_tick(Duration::from_millis(10));
        std::thread::sleep(Duration::from_millis(10));
    }

    let b_evs = rx_b.lock().unwrap().clone();
    let c_evs = rx_c.lock().unwrap().clone();
    let d_evs = rx_d.lock().unwrap().clone();

    assert_eq!(b_evs.len(), 1);
    assert_eq!(b_evs[0].orig, "NT7S");
    assert_eq!(b_evs[0].via, None);
    assert_eq!(b_evs[0].hop, 0);
    assert_eq!(b_evs[0].text, "CQ PNWNET DE NT7S");

    assert_eq!(c_evs.len(), 1, "skip-zone station should receive exactly 1 relayed copy");
    assert_eq!(c_evs[0].group, "#PNWNET");
    assert_eq!(c_evs[0].orig, "NT7S");
    assert_eq!(c_evs[0].via.as_deref(), Some("W7REL"));
    assert_eq!(c_evs[0].hop, 1);
    assert_eq!(c_evs[0].text, "CQ PNWNET DE NT7S");

    assert_eq!(d_evs.len(), 1, "station hearing both direct and relay must dedup");
    assert_eq!(d_evs[0].via, None);

    assert_eq!(eng_b.get_status().relay_tx_count, 1);
    assert_eq!(rig_c.tx_burst_count(), 0, "hop=1 relay must never be re-relayed");
}

#[test]
fn flamp_bulletin_multicast_dropped_block_fill_and_sha256_verify() {
    use base64::Engine as _;
    use ohf_l2::BulletinEvent;

    let hub = SimChannelHub::new();
    let a_burst_num = Arc::new(AtomicUsize::new(0));
    let drop_counter = Arc::clone(&a_burst_num);
    // Drop burst #2 from NT7S -> W7RX (0=header, 1=block 0, 2=block 1 -> drop block 1).
    hub.set_impairment(Some(Arc::new(move |sender, dst, iq| {
        if sender == "NT7S" && dst == "W7RX" {
            let n = drop_counter.fetch_add(1, Ordering::SeqCst);
            if n == 2 {
                return None;
            }
        }
        Some(iq.to_vec())
    })));

    let rig_a = hub.attach("NT7S");
    let rig_b = hub.attach("W7RX");
    let rig_u = hub.attach("W7AUTO");

    let evs_a: Arc<Mutex<Vec<BulletinEvent>>> = Arc::new(Mutex::new(Vec::new()));
    let evs_b: Arc<Mutex<Vec<BulletinEvent>>> = Arc::new(Mutex::new(Vec::new()));
    let cb_a = EngineCallbacks {
        on_bulletin_rx: Some(Arc::new({
            let s = Arc::clone(&evs_a);
            move |ev| s.lock().unwrap().push(ev)
        })),
        ..Default::default()
    };
    let cb_b = EngineCallbacks {
        on_bulletin_rx: Some(Arc::new({
            let s = Arc::clone(&evs_b);
            move |ev| s.lock().unwrap().push(ev)
        })),
        ..Default::default()
    };

    let eng_a = OpenHFLinkEngine::new(EngineConfig::new("NT7S"), rig_a.clone(), None, None).unwrap();
    let eng_b = OpenHFLinkEngine::new(EngineConfig::new("W7RX"), rig_b.clone(), None, None).unwrap();
    eng_a.set_callbacks(cb_a);
    eng_b.set_callbacks(cb_b);
    let mut cfg_u = EngineConfig::new("W7AUTO");
    cfg_u.unattended = true;
    let eng_u = OpenHFLinkEngine::new(cfg_u, rig_u.clone(), None, None).unwrap();

    // Unattended station refuses all multicast bulletin TX (origination, fill requests, and fill rebroadcasts).
    let err_orig = eng_u
        .send_bulletin("#PNWNET", "auto.txt", b"unattended test", Some(GearId::G2), None, false)
        .unwrap_err();
    assert!(err_orig.contains("--unattended"), "unexpected error: {err_orig}");
    let err_req = eng_u
        .request_bulletin_fills("NT7S", 1, "#PNWNET", Some(GearId::G2), None)
        .unwrap_err();
    assert!(err_req.contains("--unattended"), "unexpected error: {err_req}");
    let err_fill = eng_u
        .send_bulletin_fills(1, None, None, &[0], false, None, None)
        .unwrap_err();
    assert!(err_fill.contains("--unattended"), "unexpected error: {err_fill}");
    assert_eq!(eng_u.get_status().regulatory_blocks, 3);

    // Build a deterministic incompressible-ish 900-byte payload so at G2 (240B blocks) it needs >= 4 blocks.
    let mut payload = Vec::with_capacity(900);
    let mut x: u32 = 0x1234_5678;
    for _ in 0..900 {
        x = x.wrapping_mul(1664525).wrapping_add(1013904223);
        payload.push((x >> 24) as u8);
    }

    let (bid, total_blocks) = eng_a
        .send_bulletin("#PNWNET", "wx-report.bin", &payload, Some(GearId::G2), None, false)
        .unwrap();
    assert!(total_blocks >= 3, "expected >= 3 blocks, got {total_blocks}");

    // Pump until A drains its initial bulletin queue and B has received header + all non-dropped blocks.
    let initial_done = wait_until(Duration::from_secs(6), || {
        eng_a.run_tick(Duration::from_millis(10));
        eng_b.run_tick(Duration::from_millis(10));
        eng_a.get_status().pending_dgrams == 0
            && evs_b
                .lock()
                .unwrap()
                .iter()
                .any(|e| e.bid == bid && e.received_blocks == total_blocks - 1 && e.missing_blocks == vec![1])
    });
    assert!(initial_done, "B should be missing exactly block [1] after drop");

    // B transmits a compact FLAMP fill request for block [1].
    eng_b
        .request_bulletin_fills("NT7S", bid, "#PNWNET", Some(GearId::G2), None)
        .unwrap();

    let got_req = wait_until(Duration::from_secs(4), || {
        eng_b.run_tick(Duration::from_millis(10));
        eng_a.run_tick(Duration::from_millis(10));
        evs_a
            .lock()
            .unwrap()
            .iter()
            .any(|e| e.phase == "fill_req" && e.bid == bid && e.missing_blocks == vec![1])
    });
    assert!(got_req, "A should receive fill_req for missing block [1]");

    // A (attended) sends the requested fill block(s).
    let fill_count = eng_a
        .send_bulletin_fills(bid, None, None, &[], false, Some(GearId::G2), None)
        .unwrap();
    assert_eq!(fill_count, 1);

    let completed = wait_until(Duration::from_secs(4), || {
        eng_a.run_tick(Duration::from_millis(10));
        eng_b.run_tick(Duration::from_millis(10));
        evs_b
            .lock()
            .unwrap()
            .iter()
            .any(|e| e.phase == "complete" && e.bid == bid)
    });
    assert!(completed, "B should complete bulletin after receiving fill block");

    let done_ev = evs_b
        .lock()
        .unwrap()
        .iter()
        .find(|e| e.phase == "complete" && e.bid == bid)
        .cloned()
        .unwrap();
    assert_eq!(done_ev.sha_ok, Some(true));
    assert_eq!(done_ev.total_bytes as usize, payload.len());
    let decoded = base64::engine::general_purpose::STANDARD
        .decode(done_ev.data_b64.as_deref().unwrap())
        .unwrap();
    assert_eq!(decoded, payload);
}

#[test]
fn rate_limited_auto_relay_is_deferred_not_dropped() {
    use ohf_l2::{SimClock, TalkgroupRxEvent};

    let hub = SimChannelHub::new();
    let rig_a = hub.attach("NT7S");
    let rig_b = hub.attach("W7REL");

    let rx_b: Arc<Mutex<Vec<TalkgroupRxEvent>>> = Arc::new(Mutex::new(Vec::new()));
    let eng_a = OpenHFLinkEngine::new(EngineConfig::new("NT7S"), rig_a.clone(), None, None).unwrap();
    // The relay station runs on a simulated clock so the 8 s relay spacing can be stepped over.
    let clock_b = Arc::new(SimClock::new());
    let eng_b = OpenHFLinkEngine::new_with_clock(
        EngineConfig::new("W7REL"),
        rig_b.clone(),
        None,
        None,
        clock_b.clone(),
    )
    .unwrap();
    eng_b.set_callbacks(EngineCallbacks {
        on_talkgroup_rx: Some(Arc::new({
            let s = Arc::clone(&rx_b);
            move |ev| s.lock().unwrap().push(ev)
        })),
        ..Default::default()
    });
    eng_b.join_talkgroup("#PNWNET").unwrap();
    assert!(eng_b.set_relay_enabled(true).unwrap());

    // Two roundtable messages back to back: both mature inside one 8 s relay window.
    for text in [&b"FIRST CHECK-IN"[..], &b"SECOND CHECK-IN"[..]] {
        eng_a
            .send_datagram("#PNWNET", text, Some(GearId::G2), StreamId::Chat as u8, None, 0, false, None, 0.0)
            .unwrap();
    }
    let heard_both = wait_until(Duration::from_secs(6), || {
        eng_a.run_tick(Duration::from_millis(10));
        eng_b.run_tick(Duration::from_millis(10));
        rx_b.lock().unwrap().len() == 2
    });
    assert!(heard_both, "relay station should hear both direct messages");

    let pump_b = |secs: f64| {
        let steps = (secs / 0.25).ceil() as usize;
        for _ in 0..steps {
            clock_b.advance(Duration::from_millis(250));
            eng_b.run_tick(Duration::from_millis(5));
        }
    };

    // Both relays mature; the first goes out, the second hits the rate limit.
    pump_b(4.0);
    assert_eq!(eng_b.get_status().relay_tx_count, 1);

    // After the 8 s spacing the deferred relay must still go out.
    pump_b(10.0);
    assert_eq!(
        eng_b.get_status().relay_tx_count,
        2,
        "rate-limited relay must be deferred, not dropped"
    );
    assert_eq!(rig_b.tx_burst_count(), 2);
}

// ---------------------------------------------------------------------------
// 8. v0.5.2 Fail-Safe Coordinated CAT QSY (`QSY_REQ` / `QSY_ACK`) & Rollback
// ---------------------------------------------------------------------------

#[test]
fn coordinated_qsy_same_band_commits_and_continues_session_on_new_freq() {
    use ohf_l2::{QsyPhaseEvent, SimClock};

    let hub = SimChannelHub::new();
    hub.set_freq_selective(true);
    let rig_a = hub.attach("NT7S");
    let rig_b = hub.attach("W7PEER");
    rig_a.set_cat_freq(Some(14_115_000.0), true);
    rig_b.set_cat_freq(Some(14_115_000.0), true);

    let clock = Arc::new(SimClock::new());
    let eng_a = OpenHFLinkEngine::new_with_clock(
        EngineConfig::new("NT7S"),
        rig_a.clone(),
        None,
        None,
        clock.clone(),
    )
    .unwrap();
    let eng_b = OpenHFLinkEngine::new_with_clock(
        EngineConfig::new("W7PEER"),
        rig_b.clone(),
        None,
        None,
        clock.clone(),
    )
    .unwrap();

    let evs_a: Arc<Mutex<Vec<QsyPhaseEvent>>> = Arc::new(Mutex::new(Vec::new()));
    let evs_b: Arc<Mutex<Vec<QsyPhaseEvent>>> = Arc::new(Mutex::new(Vec::new()));
    let rx_chat_b: Arc<Mutex<Vec<u8>>> = Arc::new(Mutex::new(Vec::new()));

    eng_a.set_callbacks(EngineCallbacks {
        on_qsy_event: Some(Arc::new({
            let s = Arc::clone(&evs_a);
            move |ev| s.lock().unwrap().push(ev)
        })),
        ..Default::default()
    });
    eng_b.set_callbacks(EngineCallbacks {
        on_qsy_event: Some(Arc::new({
            let s = Arc::clone(&evs_b);
            move |ev| s.lock().unwrap().push(ev)
        })),
        on_stream_data: Some(Arc::new({
            let s = Arc::clone(&rx_chat_b);
            move |sid, _off, data, _fin| {
                if sid == StreamId::Chat as u8 {
                    s.lock().unwrap().extend_from_slice(&data);
                }
            }
        })),
        ..Default::default()
    });

    let pump_pair = |steps: usize| {
        for _ in 0..steps {
            clock.advance(Duration::from_millis(200));
            eng_a.run_tick(Duration::from_millis(2));
            eng_b.run_tick(Duration::from_millis(2));
        }
    };

    // Establish 1-to-1 session on 14.115 MHz calling channel.
    eng_a.connect("W7PEER", None, None).unwrap();
    pump_pair(15);
    assert_eq!(eng_a.link_state(), LinkState::Connected);
    assert_eq!(eng_b.link_state(), LinkState::Connected);

    // Propose clean same-band +5 kHz QSY to 14.120 MHz.
    let qid = eng_a
        .propose_qsy(14_120_000.0, Some(8), None, Some("off-calling"), false)
        .unwrap();
    assert_eq!(qid, 1);

    pump_pair(25);

    assert_eq!(eng_a.get_status().dial_freq_hz, Some(14_120_000.0));
    assert_eq!(eng_b.get_status().dial_freq_hz, Some(14_120_000.0));
    assert_eq!(eng_a.get_status().qsy_state, "idle");
    assert_eq!(eng_b.get_status().qsy_state, "idle");
    assert!(evs_a.lock().unwrap().iter().any(|e| e.phase == "committed" && e.qid == qid));
    assert!(evs_b.lock().unwrap().iter().any(|e| e.phase == "committed" && e.qid == qid));

    // Verify the active session continues cleanly on 14.120 MHz (frequency-selective!).
    eng_a
        .send_stream_data(StreamId::Chat as u8, b"QSY 14.120 OK!", false, Some(true), Some(true))
        .unwrap();
    pump_pair(20);
    assert_eq!(rx_chat_b.lock().unwrap().as_slice(), b"QSY 14.120 OK!");
}

#[test]
fn coordinated_qsy_atomically_rolls_back_when_target_slot_is_dead_or_busy() {
    use ohf_l2::{L2RigBackend, QsyPhaseEvent, SimClock};

    let hub = SimChannelHub::new();
    hub.set_freq_selective(true);
    let rig_a = hub.attach("NT7S");
    let rig_b = hub.attach("W7PEER");
    rig_a.set_cat_freq(Some(14_115_000.0), true);
    rig_b.set_cat_freq(Some(14_115_000.0), true);

    // Drop every burst sent once either station tunes away from 14.115 MHz (simulating QRM/dead slot).
    let rig_a_imp = rig_a.clone();
    hub.set_impairment(Some(Arc::new(move |_sender, _dst, iq| {
        if rig_a_imp.get_dial_freq_hz() == Some(14_120_000.0) {
            None
        } else {
            Some(iq.to_vec())
        }
    })));

    let clock = Arc::new(SimClock::new());
    let eng_a = OpenHFLinkEngine::new_with_clock(
        EngineConfig::new("NT7S"),
        rig_a.clone(),
        None,
        None,
        clock.clone(),
    )
    .unwrap();
    let eng_b = OpenHFLinkEngine::new_with_clock(
        EngineConfig::new("W7PEER"),
        rig_b.clone(),
        None,
        None,
        clock.clone(),
    )
    .unwrap();

    let evs_a: Arc<Mutex<Vec<QsyPhaseEvent>>> = Arc::new(Mutex::new(Vec::new()));
    let evs_b: Arc<Mutex<Vec<QsyPhaseEvent>>> = Arc::new(Mutex::new(Vec::new()));
    let rx_chat_b: Arc<Mutex<Vec<u8>>> = Arc::new(Mutex::new(Vec::new()));

    eng_a.set_callbacks(EngineCallbacks {
        on_qsy_event: Some(Arc::new({
            let s = Arc::clone(&evs_a);
            move |ev| s.lock().unwrap().push(ev)
        })),
        ..Default::default()
    });
    eng_b.set_callbacks(EngineCallbacks {
        on_qsy_event: Some(Arc::new({
            let s = Arc::clone(&evs_b);
            move |ev| s.lock().unwrap().push(ev)
        })),
        on_stream_data: Some(Arc::new({
            let s = Arc::clone(&rx_chat_b);
            move |sid, _off, data, _fin| {
                if sid == StreamId::Chat as u8 {
                    s.lock().unwrap().extend_from_slice(&data);
                }
            }
        })),
        ..Default::default()
    });

    let pump_pair = |steps: usize| {
        for _ in 0..steps {
            clock.advance(Duration::from_millis(250));
            eng_a.run_tick(Duration::from_millis(2));
            eng_b.run_tick(Duration::from_millis(2));
        }
    };

    eng_a.connect("W7PEER", None, None).unwrap();
    pump_pair(12);
    assert_eq!(eng_a.link_state(), LinkState::Connected);
    assert_eq!(eng_b.link_state(), LinkState::Connected);

    // Propose QSY to 14.120 MHz with 6 s fallback timer.
    let qid = eng_a
        .propose_qsy(14_120_000.0, Some(6), None, Some("qrm"), false)
        .unwrap();

    // Pump enough for both sides to enter probing on 14.120 MHz.
    pump_pair(8);
    assert_eq!(eng_a.get_status().qsy_state, "probing");
    assert_eq!(eng_b.get_status().qsy_state, "probing");
    assert_eq!(eng_a.get_status().dial_freq_hz, Some(14_120_000.0));
    assert_eq!(eng_b.get_status().dial_freq_hz, Some(14_120_000.0));

    // Advance past the 6 s fallback window -> both atomically roll back to 14.115 MHz!
    pump_pair(32);
    assert_eq!(eng_a.get_status().dial_freq_hz, Some(14_115_000.0));
    assert_eq!(eng_b.get_status().dial_freq_hz, Some(14_115_000.0));
    assert_eq!(eng_a.get_status().qsy_state, "idle");
    assert_eq!(eng_b.get_status().qsy_state, "idle");
    assert_eq!(eng_a.link_state(), LinkState::Connected);
    assert_eq!(eng_b.link_state(), LinkState::Connected);
    assert!(evs_a.lock().unwrap().iter().any(|e| e.phase == "rolled_back" && e.qid == qid));
    assert!(evs_b.lock().unwrap().iter().any(|e| e.phase == "rolled_back" && e.qid == qid));

    // Session must still pass data cleanly back on 14.115 MHz!
    eng_a
        .send_stream_data(StreamId::Chat as u8, b"BACK ON 14.115!", false, Some(true), Some(true))
        .unwrap();
    pump_pair(16);
    assert_eq!(rx_chat_b.lock().unwrap().as_slice(), b"BACK ON 14.115!");
}

#[test]
fn coordinated_qsy_cross_band_confirmation_auto_bands_and_bandplan_guards() {
    use ohf_l2::{QsyPhaseEvent, SimClock};
    use ohf_proto::builtin_profile;

    let hub = SimChannelHub::new();
    hub.set_freq_selective(true);
    let rig_a = hub.attach("NT7S");
    let rig_b = hub.attach("M9IAN");
    rig_a.set_cat_freq(Some(14_115_000.0), true);
    rig_b.set_cat_freq(Some(14_115_000.0), true);

    let clock = Arc::new(SimClock::new());
    let eng_a = OpenHFLinkEngine::new_with_clock(
        EngineConfig::new("NT7S"),
        rig_a.clone(),
        None,
        None,
        clock.clone(),
    )
    .unwrap();
    let mut cfg_b = EngineConfig::new("M9IAN");
    cfg_b.bandplan_profile = builtin_profile("uk-rsgb").unwrap();
    let eng_b = OpenHFLinkEngine::new_with_clock(
        cfg_b,
        rig_b.clone(),
        None,
        None,
        clock.clone(),
    )
    .unwrap();

    let evs_a: Arc<Mutex<Vec<QsyPhaseEvent>>> = Arc::new(Mutex::new(Vec::new()));
    let evs_b: Arc<Mutex<Vec<QsyPhaseEvent>>> = Arc::new(Mutex::new(Vec::new()));
    eng_a.set_callbacks(EngineCallbacks {
        on_qsy_event: Some(Arc::new({
            let s = Arc::clone(&evs_a);
            move |ev| s.lock().unwrap().push(ev)
        })),
        ..Default::default()
    });
    eng_b.set_callbacks(EngineCallbacks {
        on_qsy_event: Some(Arc::new({
            let s = Arc::clone(&evs_b);
            move |ev| s.lock().unwrap().push(ev)
        })),
        ..Default::default()
    });

    let pump_pair = |steps: usize| {
        for _ in 0..steps {
            clock.advance(Duration::from_millis(200));
            eng_a.run_tick(Duration::from_millis(2));
            eng_b.run_tick(Duration::from_millis(2));
        }
    };

    eng_a.connect("M9IAN", None, None).unwrap();
    pump_pair(12);
    assert_eq!(eng_a.link_state(), LinkState::Connected);
    assert_eq!(eng_b.link_state(), LinkState::Connected);

    // 1. Legally blocked phone segment (14.250 MHz under us-fcc) is refused at initiator.
    let err_phone = eng_a
        .propose_qsy(14_250_000.0, Some(8), Some(false), None, true)
        .unwrap_err();
    assert!(err_phone.contains("blocked"), "unexpected error: {err_phone}");

    // 2. Cross-band 20m -> 40m without confirmed=true and empty auto_bands is refused at initiator.
    let err_xb = eng_a
        .propose_qsy(7_088_000.0, Some(8), Some(false), Some("band-change"), false)
        .unwrap_err();
    assert!(err_xb.contains("Cross-band"), "unexpected error: {err_xb}");

    // 3. Initiator confirms cross-band -> Responder (empty auto_bands) must NOT auto-tune; enters awaiting_approval.
    let qid1 = eng_a
        .propose_qsy(7_088_000.0, Some(8), Some(false), Some("band-change"), true)
        .unwrap();
    pump_pair(8);
    assert_eq!(eng_b.get_status().qsy_state, "awaiting_approval");
    assert_eq!(eng_b.get_status().dial_freq_hz, Some(14_115_000.0));
    assert!(evs_b
        .lock()
        .unwrap()
        .iter()
        .any(|e| e.phase == "incoming_request" && e.requires_confirm && e.is_cross_band));

    // Responder declines -> initiator receives rejection and stays on 14.115 MHz.
    eng_b.respond_qsy(false, Some(qid1)).unwrap();
    pump_pair(10);
    assert_eq!(eng_a.get_status().qsy_state, "idle");
    assert_eq!(eng_b.get_status().qsy_state, "idle");
    assert_eq!(eng_a.get_status().dial_freq_hz, Some(14_115_000.0));
    assert!(evs_a
        .lock()
        .unwrap()
        .iter()
        .any(|e| e.phase == "rejected" && e.qid == qid1));

    // 4. Responder whitelists "80m" in auto_bands, BUT UK/RSGB 3.581 MHz wide triggers a bandplan advisory,
    //    so Responder MUST STILL require operator confirmation instead of auto-accepting wide!
    eng_b.set_qsy_config(None, Some(vec!["80m".into(), "40m".into()])).unwrap();
    let qid2 = eng_a
        .propose_qsy(3_581_000.0, Some(8), Some(false), Some("80m-wide"), true)
        .unwrap();
    pump_pair(8);
    assert_eq!(
        eng_b.get_status().qsy_state,
        "awaiting_approval",
        "UK RSGB 80m 500 Hz bandplan advisory must block silent auto-accept for wide QSY"
    );
    assert!(eng_b.get_status().qsy_advisory.is_some());
    eng_b.respond_qsy(false, Some(qid2)).unwrap();
    pump_pair(10);

    // 5. Now propose clean 40m (in Responder's auto_bands, zero bandplan advisory) -> auto-accepts & commits!
    let qid3 = eng_a
        .propose_qsy(7_088_000.0, Some(8), Some(false), Some("40m-clean"), true)
        .unwrap();
    pump_pair(25);
    assert_eq!(eng_a.get_status().dial_freq_hz, Some(7_088_000.0));
    assert_eq!(eng_b.get_status().dial_freq_hz, Some(7_088_000.0));
    assert!(evs_a
        .lock()
        .unwrap()
        .iter()
        .any(|e| e.phase == "committed" && e.qid == qid3));
    assert!(evs_b
        .lock()
        .unwrap()
        .iter()
        .any(|e| e.phase == "committed" && e.qid == qid3));
}

// ---------------------------------------------------------------------------
// 8b. Coordinated QSY review fixes (session drop, stuck accept, qid namespaces,
//     post-commit guard, peer cancel)
// ---------------------------------------------------------------------------

type QsyEvents = Arc<Mutex<Vec<ohf_l2::QsyPhaseEvent>>>;

struct QsyPair {
    hub: SimChannelHub,
    rig_a: Arc<ohf_l2::SimRigBackend>,
    rig_b: Arc<ohf_l2::SimRigBackend>,
    clock: Arc<ohf_l2::SimClock>,
    eng_a: OpenHFLinkEngine,
    eng_b: OpenHFLinkEngine,
    evs_a: QsyEvents,
    evs_b: QsyEvents,
}

impl QsyPair {
    fn connected() -> Self {
        Self::connected_with(None, None)
    }

    fn connected_with(gear: Option<GearId>, carrier_hz: Option<f64>) -> Self {
        let hub = SimChannelHub::new();
        hub.set_freq_selective(true);
        let rig_a = hub.attach("NT7S");
        let rig_b = hub.attach("W7PEER");
        rig_a.set_cat_freq(Some(14_115_000.0), true);
        rig_b.set_cat_freq(Some(14_115_000.0), true);
        let clock = Arc::new(ohf_l2::SimClock::new());
        let mk = |call: &str, rig: &Arc<ohf_l2::SimRigBackend>, evs: &QsyEvents| {
            let eng = OpenHFLinkEngine::new_with_clock(
                EngineConfig::new(call),
                rig.clone(),
                None,
                None,
                clock.clone(),
            )
            .unwrap();
            let s = Arc::clone(evs);
            eng.set_callbacks(EngineCallbacks {
                on_qsy_event: Some(Arc::new(move |ev| s.lock().unwrap().push(ev))),
                ..Default::default()
            });
            eng
        };
        let evs_a: QsyEvents = Arc::new(Mutex::new(Vec::new()));
        let evs_b: QsyEvents = Arc::new(Mutex::new(Vec::new()));
        let eng_a = mk("NT7S", &rig_a, &evs_a);
        let eng_b = mk("W7PEER", &rig_b, &evs_b);
        let p = Self {
            hub,
            rig_a,
            rig_b,
            clock,
            eng_a,
            eng_b,
            evs_a,
            evs_b,
        };
        p.eng_a.connect("W7PEER", gear, carrier_hz).unwrap();
        p.pump(15);
        assert_eq!(p.eng_a.link_state(), LinkState::Connected);
        assert_eq!(p.eng_b.link_state(), LinkState::Connected);
        p
    }

    fn pump(&self, steps: usize) {
        for _ in 0..steps {
            self.clock.advance(Duration::from_millis(200));
            self.eng_a.run_tick(Duration::from_millis(2));
            self.eng_b.run_tick(Duration::from_millis(2));
        }
    }

    fn has(evs: &QsyEvents, phase: &str, qid: u16) -> bool {
        evs.lock().unwrap().iter().any(|e| e.phase == phase && e.qid == qid)
    }
}

/// PR #92 review: on an N1 control gear the initiator must keep waiting for `QSY_ACK` well past
/// the wide 12 s deadline (M9IAN qid=2 gave up 8.3 s before GM0DYU's ACK arrived), then still
/// fail cleanly when no answer ever comes.
#[test]
fn qsy_proposal_on_n1_control_gear_waits_past_wide_deadline() {
    let p = QsyPair::connected_with(None, Some(1000.0));
    assert!(p.eng_a.get_status().narrow_only, "off-centre carrier forces a narrow N1 session");
    // B hears nothing more from A, so no QSY_ACK ever comes back.
    p.hub.set_impairment(Some(Arc::new(|_s, _d, _iq| None)));
    let qid = p.eng_a.propose_qsy(14_120_000.0, Some(30), None, None, false).unwrap();
    p.pump(100); // 20 s
    assert_eq!(
        p.eng_a.get_status().qsy_state,
        "proposing",
        "an N1 proposal must still be waiting at 20 s"
    );
    p.pump(120); // 44 s
    assert_eq!(p.eng_a.get_status().qsy_state, "idle");
    assert!(QsyPair::has(&p.evs_a, "failed", qid));
}

#[test]
fn qsy_session_drop_while_probing_rolls_the_rig_back() {
    use ohf_l2::L2RigBackend;
    let p = QsyPair::connected();
    // Nothing is heard on 14.120, so both sides sit in "probing" there.
    let rig_a = p.rig_a.clone();
    p.hub.set_impairment(Some(Arc::new(move |_s, _d, iq| {
        (rig_a.get_dial_freq_hz() != Some(14_120_000.0)).then(|| iq.to_vec())
    })));
    let qid = p.eng_a.propose_qsy(14_120_000.0, Some(30), None, None, false).unwrap();
    p.pump(12);
    assert_eq!(p.eng_a.get_status().qsy_state, "probing");
    assert_eq!(p.rig_a.get_dial_freq_hz(), Some(14_120_000.0));

    // Operator hangs up mid-probe, long before the 30 s fallback.
    p.eng_a.disconnect();
    p.pump(3);
    assert_eq!(
        p.rig_a.get_dial_freq_hz(),
        Some(14_115_000.0),
        "a session that ends while probing must put the rig back on the original frequency"
    );
    assert_eq!(p.eng_a.get_status().qsy_state, "idle");
    assert!(p
        .evs_a
        .lock()
        .unwrap()
        .iter()
        .any(|e| e.phase == "rolled_back" && e.qid == qid && e.reason.as_deref() == Some("session_ended")));
}

#[test]
fn qsy_accept_that_never_goes_on_air_does_not_freeze_the_session() {
    use ohf_l2::L2RigBackend;
    let p = QsyPair::connected();
    // B holds TX: its auto-accept stays queued and is never transmitted.
    p.eng_b.set_tx_hold(true);
    p.eng_a.propose_qsy(14_120_000.0, Some(8), None, None, false).unwrap();
    p.pump(6);
    assert_eq!(p.eng_b.get_status().qsy_state, "tuning");

    // Well past QSY_ACCEPT_TX_TIMEOUT_SEC (20 s): B gives up instead of blocking data forever.
    p.pump(120);
    assert_eq!(
        p.eng_b.get_status().qsy_state,
        "idle",
        "a responder whose accept never went out must not stay in 'tuning'"
    );
    assert!(p.evs_b.lock().unwrap().iter().any(|e| e.phase == "failed"));
    p.eng_b.set_tx_hold(false);
    p.pump(10);
    assert_eq!(p.rig_b.get_dial_freq_hz(), Some(14_115_000.0), "the stale accept must not retune B");
}

#[test]
fn qsy_qids_from_each_side_do_not_collide_and_commit_guard_clears() {
    use ohf_l2::L2RigBackend;
    let p = QsyPair::connected();
    let qa = p.eng_a.propose_qsy(14_120_000.0, Some(8), None, None, false).unwrap();
    p.pump(25);
    assert!(QsyPair::has(&p.evs_a, "committed", qa) && QsyPair::has(&p.evs_b, "committed", qa));

    // Long past fallback_sec: the responder's post-commit guard was cleared by A's commit
    // notice, so B must NOT roll back on its own.
    p.pump(60);
    assert_eq!(p.rig_b.get_dial_freq_hz(), Some(14_120_000.0));
    assert!(!QsyPair::has(&p.evs_b, "rolled_back", qa));

    // B now proposes its own first QSY; B's qid counter also starts at 1.
    let qb = p.eng_b.propose_qsy(14_125_000.0, Some(8), None, None, false).unwrap();
    assert_eq!(qb, qa, "both sides allocate qid 1 first");
    p.pump(25);
    assert!(
        QsyPair::has(&p.evs_b, "committed", qb),
        "A must not drop B's QSY_REQ as a duplicate of its own committed qid"
    );
    assert_eq!(p.rig_a.get_dial_freq_hz(), Some(14_125_000.0));
    assert_eq!(p.rig_b.get_dial_freq_hz(), Some(14_125_000.0));
}

#[test]
fn qsy_responder_rolls_back_when_initiator_never_hears_its_confirm() {
    use ohf_l2::L2RigBackend;
    let p = QsyPair::connected();
    // On 14.120 only A -> B gets through: B hears A's probe and commits, A never hears B.
    let rig_b = p.rig_b.clone();
    p.hub.set_impairment(Some(Arc::new(move |sender, _d, iq| {
        let b_on_target = rig_b.get_dial_freq_hz() == Some(14_120_000.0);
        (!(sender == "W7PEER" && b_on_target)).then(|| iq.to_vec())
    })));
    let qid = p.eng_a.propose_qsy(14_120_000.0, Some(8), None, None, false).unwrap();
    p.pump(80);
    assert!(QsyPair::has(&p.evs_b, "committed", qid), "B heard A's probe on target");
    assert!(QsyPair::has(&p.evs_a, "rolled_back", qid), "A never heard B on target");
    assert_eq!(p.rig_a.get_dial_freq_hz(), Some(14_115_000.0));
    assert_eq!(
        p.rig_b.get_dial_freq_hz(),
        Some(14_115_000.0),
        "B must follow A back instead of staying alone on the target"
    );
    assert!(QsyPair::has(&p.evs_b, "rolled_back", qid));
}

#[test]
fn qsy_cancel_by_initiator_clears_the_peers_approval_prompt() {
    let p = QsyPair::connected();
    // Cross-band, confirmed by A: B (empty auto_bands) must ask its operator.
    let qid = p.eng_a.propose_qsy(7_088_000.0, Some(8), Some(false), None, true).unwrap();
    p.pump(6);
    assert_eq!(p.eng_b.get_status().qsy_state, "awaiting_approval");
    p.eng_a.cancel_qsy().unwrap();
    p.pump(6);
    assert_eq!(
        p.eng_b.get_status().qsy_state,
        "idle",
        "the initiator's cancel must reach the responder"
    );
    assert!(p
        .evs_b
        .lock()
        .unwrap()
        .iter()
        .any(|e| e.phase == "cancelled" && e.qid == qid && e.reason.as_deref() == Some("peer_cancelled")));
    assert!(p.eng_b.respond_qsy(true, Some(qid)).is_err(), "nothing left to accept");
}

#[test]
fn qsy_propose_reports_which_refusals_only_need_confirmation() {
    let p = QsyPair::connected();
    let xb = p
        .eng_a
        .propose_qsy_detailed(7_088_000.0, Some(8), Some(false), None, false)
        .unwrap_err();
    assert!(xb.needs_confirm, "cross-band refusal is confirmable: {}", xb.message);
    let blocked = p
        .eng_a
        .propose_qsy_detailed(14_250_000.0, Some(8), Some(false), None, true)
        .unwrap_err();
    assert!(!blocked.needs_confirm, "a legal block is not confirmable: {}", blocked.message);
}

#[test]
fn qsy_commit_guard_blocks_concurrent_propose_and_clears_on_fresh_peer_req() {
    use ohf_l2::L2RigBackend;
    let p = QsyPair::connected();

    // Let A -> B confirm and B -> A confirm pass, then drop A's follow-up commit notice so
    // both sides have committed on 14.120 MHz while B's post-commit guard stays armed.
    let drop_a_commit = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let drop_flag = Arc::clone(&drop_a_commit);
    let evs_b = Arc::clone(&p.evs_b);
    p.hub.set_impairment(Some(Arc::new(move |sender, _d, iq| {
        if sender == "NT7S"
            && drop_flag.load(std::sync::atomic::Ordering::SeqCst)
            && evs_b.lock().unwrap().iter().any(|e| e.phase == "committed" && e.qid == 1)
        {
            return None;
        }
        Some(iq.to_vec())
    })));
    drop_a_commit.store(true, std::sync::atomic::Ordering::SeqCst);

    let q1 = p.eng_a.propose_qsy(14_120_000.0, Some(10), None, None, false).unwrap();
    p.pump(18);
    assert!(QsyPair::has(&p.evs_a, "committed", q1));
    assert!(QsyPair::has(&p.evs_b, "committed", q1));
    assert_eq!(p.rig_a.get_dial_freq_hz(), Some(14_120_000.0));
    assert_eq!(p.rig_b.get_dial_freq_hz(), Some(14_120_000.0));

    // While B's commit guard is armed, B must refuse to start a new QSY of its own so an
    // expiring guard cannot roll the rig back to 14.115 MHz mid-proposal.
    let err = p
        .eng_b
        .propose_qsy_detailed(14_125_000.0, Some(8), None, None, false)
        .unwrap_err();
    assert!(!err.needs_confirm, "guard refusal is temporary, not confirmable: {}", err.message);
    assert!(err.message.contains("confirm previous QSY"), "unexpected error: {}", err.message);

    // Lift the impairment and have A immediately propose a fresh QSY (qid=2) from 14.120 MHz.
    // B's handle_qsy_req must clear its stale guard from q1 and cleanly complete q2 without
    // ever rolling back to 14.115 MHz.
    drop_a_commit.store(false, std::sync::atomic::Ordering::SeqCst);
    let q2 = p.eng_a.propose_qsy(14_125_000.0, Some(8), None, None, false).unwrap();
    assert_eq!(q2, 2);
    p.pump(60);
    assert!(QsyPair::has(&p.evs_a, "committed", q2));
    assert!(QsyPair::has(&p.evs_b, "committed", q2));
    assert_eq!(p.rig_a.get_dial_freq_hz(), Some(14_125_000.0));
    assert_eq!(p.rig_b.get_dial_freq_hz(), Some(14_125_000.0));
    assert!(!QsyPair::has(&p.evs_b, "rolled_back", q1));
}

#[test]
fn qsy_unattended_narrow_interrogation_responder_completes_qsy_and_blocks_live_config_mutation() {
    use ohf_l2::L2RigBackend;

    let hub = ohf_l2::SimChannelHub::new();
    hub.set_freq_selective(true);
    let rig_a = hub.attach("NT7S");
    let rig_b = hub.attach("W7AUTO");
    // 14.115 MHz is outside US § 97.221(b) wide ACDS subbands (narrow interrogation-only).
    rig_a.set_cat_freq(Some(14_115_000.0), true);
    rig_b.set_cat_freq(Some(14_115_000.0), true);
    let clock = Arc::new(ohf_l2::SimClock::new());

    let mut cfg_a = EngineConfig::new("NT7S");
    cfg_a.narrow_only = true;
    let mut cfg_b = EngineConfig::new("W7AUTO");
    cfg_b.unattended = true;
    cfg_b.narrow_only = true;

    let evs_a: QsyEvents = Arc::new(Mutex::new(Vec::new()));
    let evs_b: QsyEvents = Arc::new(Mutex::new(Vec::new()));
    let eng_a = OpenHFLinkEngine::new_with_clock(cfg_a, rig_a.clone(), None, None, clock.clone()).unwrap();
    let eng_b = OpenHFLinkEngine::new_with_clock(cfg_b, rig_b.clone(), None, None, clock.clone()).unwrap();
    {
        let ea = Arc::clone(&evs_a);
        eng_a.set_callbacks(EngineCallbacks {
            on_qsy_event: Some(Arc::new(move |ev| ea.lock().unwrap().push(ev))),
            ..Default::default()
        });
        let eb = Arc::clone(&evs_b);
        eng_b.set_callbacks(EngineCallbacks {
            on_qsy_event: Some(Arc::new(move |ev| eb.lock().unwrap().push(ev))),
            ..Default::default()
        });
    }

    // Live SET_QSY_CONFIG mutation must be refused in --unattended mode (identical no-op allowed).
    assert!(eng_b.set_qsy_config(Some(true), Some(vec![])).is_ok());
    assert!(eng_b.set_qsy_config(None, Some(vec!["40m".into()])).is_err());

    let p = QsyPair {
        hub,
        rig_a,
        rig_b,
        clock,
        eng_a,
        eng_b,
        evs_a,
        evs_b,
    };
    p.eng_a.connect("W7AUTO", Some(GearId::N1), Some(1500.0)).unwrap();
    p.pump(25);
    assert_eq!(p.eng_a.link_state(), LinkState::Connected);
    assert_eq!(p.eng_b.link_state(), LinkState::Connected);

    // Same-band narrow QSY initiated by caller: unattended responder must be allowed to transmit
    // QSY_ACK(accept) and QSY_ACK(confirm) as interrogation replies and commit cleanly.
    let qid = p.eng_a.propose_qsy(14_120_000.0, Some(10), Some(true), None, false).unwrap();
    p.pump(40);
    assert!(QsyPair::has(&p.evs_a, "committed", qid), "A must commit on 14.120 MHz");
    assert!(QsyPair::has(&p.evs_b, "committed", qid), "unattended B must commit on 14.120 MHz");
    assert_eq!(p.rig_a.get_dial_freq_hz(), Some(14_120_000.0));
    assert_eq!(p.rig_b.get_dial_freq_hz(), Some(14_120_000.0));
}

#[test]
fn qsy_wide_from_narrow_slot_evaluates_1500hz_carrier_and_accepts_uk_4m() {
    use ohf_l2::L2RigBackend;

    // 1. Wide QSY from a 600 Hz narrow slot to 14.1480 MHz spills into US 20m phone-only
    //    (real wide RF 14.1481-14.1509 MHz > 14.150 MHz) and MUST be hard-blocked.
    let hub = ohf_l2::SimChannelHub::new();
    hub.set_freq_selective(true);
    let rig_a = hub.attach("NT7S");
    let rig_b = hub.attach("W7PEER");
    rig_a.set_cat_freq(Some(14_115_000.0), true);
    rig_b.set_cat_freq(Some(14_115_000.0), true);
    let clock = Arc::new(ohf_l2::SimClock::new());
    let cfg_a = EngineConfig::new("NT7S");
    let cfg_b = EngineConfig::new("W7PEER");
    let evs_a: QsyEvents = Arc::new(Mutex::new(Vec::new()));
    let evs_b: QsyEvents = Arc::new(Mutex::new(Vec::new()));
    let eng_a = OpenHFLinkEngine::new_with_clock(cfg_a, rig_a.clone(), None, None, clock.clone()).unwrap();
    let eng_b = OpenHFLinkEngine::new_with_clock(cfg_b, rig_b.clone(), None, None, clock.clone()).unwrap();
    let p = QsyPair {
        hub,
        rig_a,
        rig_b,
        clock,
        eng_a,
        eng_b,
        evs_a,
        evs_b,
    };
    p.eng_a.connect("W7PEER", Some(GearId::N1), Some(600.0)).unwrap();
    p.pump(25);
    assert_eq!(p.eng_a.link_state(), LinkState::Connected);
    let err = p
        .eng_a
        .propose_qsy_detailed(14_148_000.0, Some(8), Some(false), None, true)
        .unwrap_err();
    assert!(!err.needs_confirm, "14.148 MHz Wide spills into phone-only and must be legal-blocked: {}", err.message);

    // 2. UK 4m (70.0-70.5 MHz) is supported in auto_bands and coordinated QSY.
    let uk = ohf_proto::builtin_profile("uk-rsgb").unwrap();
    p.eng_a.set_profile(uk.clone(), None).unwrap();
    p.eng_b.set_profile(uk, None).unwrap();
    let cfg = p.eng_a.set_qsy_config(None, Some(vec!["4m".into()])).unwrap();
    assert_eq!(cfg.auto_bands, vec!["4m".to_owned()]);
    p.rig_a.set_dial_freq_hz(70_150_000.0);
    p.rig_b.set_dial_freq_hz(70_150_000.0);
    let qid = p.eng_a.propose_qsy(70_155_000.0, Some(8), Some(false), None, true).unwrap();
    p.pump(30);
    assert_eq!(p.rig_a.get_dial_freq_hz(), Some(70_155_000.0));
    assert_eq!(p.rig_b.get_dial_freq_hz(), Some(70_155_000.0));
    assert!(qid >= 1);
}

#[test]
fn uk_rsgb_2026_bandplan_and_60m_bandlet_traps() {
    use ohf_l2::{evaluate_tx_policy_with_profile, TxPolicyInput};
    use ohf_proto::{builtin_profile, AdvisoryKind, GearId, StreamId};

    let uk = builtin_profile("uk-rsgb").unwrap();
    let eval = |dial_hz: f64, gear: GearId, carrier_hz: f64, unattended: bool, enforce: bool| {
        evaluate_tx_policy_with_profile(
            &uk,
            enforce,
            TxPolicyInput {
                unattended,
                narrow_locked: false,
                dial_hz: Some(dial_hz),
                has_live_cat: true,
                gear,
                carrier_hz,
                tx_kind: "data",
                stream_id: Some(StreamId::Chat as u8),
                is_interrogation_reply: true,
            },
        )
    };

    // 1. UK 60m 5357 kHz FT8 trap: Bandlet G ends legally at 5358.0 kHz.
    //    Dial 5357.0 kHz at 1500 Hz carrier (even 500 Hz narrow -> 5358.25-5358.75 kHz) MUST hard-block!
    assert!(!eval(5_357_000.0, GearId::G2, 1500.0, false, false).allowed);
    assert!(!eval(5_357_000.0, GearId::N1, 1500.0, false, false).allowed);
    //    Dial 5357.0 kHz on Slot 1 (600 Hz -> 5357.35-5357.85 kHz) fits inside 5354-5358 kHz!
    assert!(eval(5_357_000.0, GearId::N1, 600.0, false, false).allowed);
    //    All three UK 60m calling presets (5354 N, 5367 Wide above WRC-15, 5403.5 US/UK Ch5) are clean.
    assert!(eval(5_354_000.0, GearId::N1, 1500.0, false, true).allowed);
    assert!(eval(5_367_000.0, GearId::G2, 1500.0, false, true).allowed);
    assert!(eval(5_403_500.0, GearId::G2, 1500.0, false, true).allowed);

    // 2. UK 80m: 3570-3580 is <=200 Hz, 3580-3600 is <=500 Hz, 3600-3620 is 2.7 kHz unattended.
    let n_3575 = eval(3_575_000.0, GearId::N1, 1500.0, false, false);
    assert!(n_3575.allowed && n_3575.advisory.is_some(), "500 Hz N1 in 3570-3580 (200 Hz) must warn");
    assert!(eval(3_605_000.0, GearId::G2, 1500.0, true, true).allowed, "3600-3620 allows unattended wide");

    // 3. UK 20m: 14.112-14.125 excludes digimodes -> 14.115 warns under uk-rsgb, while 14.105 (ACDS)
    //    and the unified global calling channel 14.145 (14.125-14.350 all modes) are clean.
    let us_20m = eval(14_115_000.0, GearId::G2, 1500.0, false, false);
    assert!(us_20m.allowed);
    assert_eq!(us_20m.advisory.as_ref().map(|a| a.kind), Some(AdvisoryKind::ModeOrChannel));
    let uk_20m = eval(14_105_000.0, GearId::G2, 1500.0, true, true);
    assert!(uk_20m.allowed && uk_20m.advisory.is_none());
    let global_20m = eval(14_145_000.0, GearId::G2, 1500.0, false, true);
    assert!(global_20m.allowed && global_20m.advisory.is_none());
    for pid in ["us-fcc", "uk-rsgb", "iaru-r1", "iaru-r2", "iaru-r3", "unrestricted"] {
        let prof = builtin_profile(pid).unwrap();
        for band in &prof.bands {
            for preset in &band.calling {
                let gear = if preset.mode.is_narrow() {
                    GearId::N1
                } else {
                    GearId::G2
                };
                let d = evaluate_tx_policy_with_profile(
                    &prof,
                    true,
                    TxPolicyInput {
                        unattended: false,
                        narrow_locked: false,
                        dial_hz: Some(preset.dial_hz as f64),
                        has_live_cat: true,
                        gear,
                        carrier_hz: 1500.0,
                        tx_kind: "data",
                        stream_id: Some(StreamId::Chat as u8),
                        is_interrogation_reply: false,
                    },
                );
                assert!(
                    d.allowed && d.advisory.is_none(),
                    "{pid} preset '{}' ({} Hz, {:?}) must pass strict evaluation cleanly, got: {d:?}",
                    preset.label,
                    preset.dial_hz,
                    preset.mode
                );
                // No HF (160m..10m) attended wide calling preset may land in an unattended ACDS
                // segment (2.5 kHz wide would cover multiple 500 Hz automated channels): in UK RSGB
                // 2026 any segment with an unattended rule; in US FCC the § 97.221(b) wide ACDS subbands
                // (its `narrow_interrogation` rule covers whole data segments, so only `wide` marks ACDS).
                // Attended 500 Hz Narrow+OHFD presets legally share those segments (e.g. 30m 10.1450,
                // 17m 18.1062, 12m 24.9260, 80m 3.5850) to stay clear of FT8/JS8/WSPR/VARA/IBP/Wide.
                // R1/R2/R3 and unrestricted mark broad segments, so they are checked by explicit presets instead.
                let acds = |rule: ohf_proto::UnattendedRule| match pid {
                    "uk-rsgb" => rule != ohf_proto::UnattendedRule::None,
                    "us-fcc" => rule == ohf_proto::UnattendedRule::Wide,
                    _ => false,
                };
                if !matches!(band.band.as_str(), "6m" | "4m") && !preset.mode.is_narrow() {
                    let center = preset.dial_hz + 1500;
                    let half = 1250;
                    let lo = center - half;
                    let hi = center + half;
                    for seg in &band.segments {
                        if seg.lo_hz < hi && lo < seg.hi_hz {
                            assert!(
                                !acds(seg.unattended),
                                "{pid} HF preset '{}' ({} Hz) overlaps unattended ACDS segment {}..{} Hz ({})",
                                preset.label,
                                preset.dial_hz,
                                seg.lo_hz,
                                seg.hi_hz,
                                seg.note
                            );
                        }
                    }
                }
            }
        }
    }

    // 4. UK 30m: RSGB says unattended stations should avoid 10 MHz.
    assert!(!eval(10_133_000.0, GearId::N1, 1500.0, true, false).allowed);

    // 5. UK 6m: 50.400-50.500 is Propagation Beacons Only keep-out.
    let bcn_6m = eval(50_450_000.0, GearId::N1, 1500.0, false, false);
    assert_eq!(bcn_6m.advisory.as_ref().map(|a| a.kind), Some(AdvisoryKind::Keepout));
}

#[test]
fn wide_qsy_rollback_and_narrow_toggle_keep_the_narrow_carrier_slot() {
    use ohf_l2::L2RigBackend;
    // Narrow session on the 600 Hz slot (the slot that keeps e.g. UK 60m 5357 kHz legal).
    let p = QsyPair::connected_with(Some(GearId::N1), Some(600.0));
    assert_eq!(p.eng_a.get_status().session_carrier_hz, 600.0);
    let b_carrier = p.eng_b.get_status().session_carrier_hz;

    // Wide QSY to 14.120 MHz where nothing is heard: both sides widen, probe, then roll back.
    let rig_a = p.rig_a.clone();
    p.hub.set_impairment(Some(Arc::new(move |_s, _d, iq| {
        (rig_a.get_dial_freq_hz() != Some(14_120_000.0)).then(|| iq.to_vec())
    })));
    let qid = p
        .eng_a
        .propose_qsy(14_120_000.0, Some(8), Some(false), None, true)
        .unwrap();
    p.pump(12);
    assert_eq!(p.eng_a.get_status().qsy_state, "probing");
    assert!(!p.eng_a.get_status().narrow_only, "the wide probe must actually widen");
    p.pump(80);
    assert!(QsyPair::has(&p.evs_a, "rolled_back", qid));
    for (who, eng, rig, before) in [
        ("A", &p.eng_a, &p.rig_a, 600.0),
        ("B", &p.eng_b, &p.rig_b, b_carrier),
    ] {
        let st = eng.get_status();
        assert_eq!(rig.get_dial_freq_hz(), Some(14_115_000.0), "{who} back on the old dial");
        assert!(st.narrow_only, "{who} back to narrow");
        assert_eq!(
            st.session_carrier_hz, before,
            "{who}: a wide QSY rollback must restore the session's narrow slot, not move it to 1500 Hz"
        );
    }

    // Turning narrow off and on locally (the peer is not told) must not move the slot either.
    assert!(p.eng_a.set_narrow_only(false));
    // While wide, the status advisory must use the real wide carrier (1500 Hz): at dial
    // 14.1475 MHz a 2.7 kHz signal there spills past 14.150 into US phone-only, while the
    // same signal centred on the kept 600 Hz slot would not.
    p.rig_a.set_dial_freq_hz(14_147_500.0);
    assert!(
        p.eng_a.get_status().bandplan_advisory.is_some(),
        "wide status advisory must be evaluated at 1500 Hz, not the kept narrow slot"
    );
    p.rig_a.set_dial_freq_hz(14_115_000.0);
    assert!(p.eng_a.set_narrow_only(true));
    assert_eq!(p.eng_a.get_status().session_carrier_hz, 600.0);
}

/// PR #81 review: a TX abort used to flip the sender's epoch without telling the receiver, so
/// (a) aborting the 2nd file before any of it arrived, or (b) aborting twice in a row, put the
/// sender back on the receiver's closed `rx_epoch` and every chunk of the next file was dropped.
#[test]
fn file_after_tx_abort_is_delivered_whatever_the_epoch_history_pr81() {
    let hub = SimChannelHub::new();
    let rig_a = hub.attach("NT7S-1");
    let rig_b = hub.attach("K5PO");
    rig_a.set_cat_freq(Some(14_145_000.0), true);
    rig_b.set_cat_freq(Some(14_145_000.0), true);

    let rx_dir_b = std::env::temp_dir().join(format!("ohf_l2_abort_epoch_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&rx_dir_b);
    let file_rx_b = Arc::new(Mutex::new(AutoFileReceiver::new(&rx_dir_b).unwrap()));
    let done_b: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let peer_aborts_b = Arc::new(Mutex::new(0usize));
    let mut cb_b = EngineCallbacks::default();
    {
        let rx_b = file_rx_b.clone();
        let done = done_b.clone();
        cb_b.on_stream_data = Some(Arc::new(move |sid, offset, data, fin| {
            if sid == StreamId::File as u8 {
                let (_, comp) = rx_b
                    .lock()
                    .unwrap()
                    .feed_chunk(offset as usize, &data, fin, Some(20.0), Some("NT7S-1"));
                if let Some(ev) = comp {
                    done.lock().unwrap().push(ev.name);
                }
            }
        }));
        let rx_b = file_rx_b.clone();
        let n = peer_aborts_b.clone();
        cb_b.on_stream_abort = Some(Arc::new(move |sid, side, _by| {
            if sid == StreamId::File as u8 && side == "rx" {
                let _ = rx_b.lock().unwrap().abort("aborted", Some("NT7S-1"));
                *n.lock().unwrap() += 1;
            }
        }));
    }

    let mut cfg_a = EngineConfig::new("NT7S-1");
    cfg_a.cw_id_enabled = false;
    cfg_a.initial_gear = GearId::G4;
    let mut cfg_b = EngineConfig::new("K5PO");
    cfg_b.cw_id_enabled = false;
    cfg_b.initial_gear = GearId::G4;
    let eng_a = OpenHFLinkEngine::new(cfg_a, rig_a, None, None).unwrap();
    let eng_b = OpenHFLinkEngine::new(cfg_b, rig_b, None, None).unwrap();
    eng_b.set_callbacks(cb_b);
    eng_a.start();
    eng_b.start();
    eng_a.connect("K5PO", Some(GearId::G4), None).unwrap();
    assert!(
        wait_until(Duration::from_secs(6), || {
            eng_a.get_status().state == "CONNECTED" && eng_b.get_status().state == "CONNECTED"
        }),
        "A and B should connect"
    );

    let send = |name: &str, body: &[u8]| {
        let (framed, _) = pack_file_bytes_payload(name, body);
        eng_a
            .send_stream_data(StreamId::File as u8, &framed, true, Some(false), Some(true))
            .unwrap();
    };
    let delivered = |name: &str| {
        let n = name.to_owned();
        wait_until(Duration::from_secs(8), || done_b.lock().unwrap().contains(&n))
    };
    let wait_peer_aborts = |want: usize| {
        wait_until(Duration::from_secs(4), || *peer_aborts_b.lock().unwrap() >= want)
    };

    // File 1 completes: B's Stream #2 is closed on epoch 0.
    send("one.txt", b"first file");
    assert!(delivered("one.txt"));

    // (a) File 2 is queued on epoch 1 and aborted before a single byte leaves A.
    eng_a.set_tx_hold(true);
    send("two.txt", &[0x22; 6_000]);
    assert!(eng_a.abort_stream(StreamId::File as u8, "tx").unwrap());
    eng_a.set_tx_hold(false);
    assert!(wait_peer_aborts(1), "B must see the abort");
    send("three.txt", b"third file after an abort before any data");
    assert!(
        delivered("three.txt"),
        "file after an abort-before-data must not be dropped as a stale retransmit"
    );

    // (b) Two aborts in a row with nothing queued (double-click / /fileabort twice).
    eng_a.abort_stream(StreamId::File as u8, "tx").unwrap();
    eng_a.abort_stream(StreamId::File as u8, "tx").unwrap();
    assert!(wait_peer_aborts(3), "B must see both aborts");
    send("four.txt", b"fourth file after a double abort");
    assert!(delivered("four.txt"), "file after a double abort must be delivered");
    assert_eq!(std::fs::read(rx_dir_b.join("four.txt")).unwrap(), b"fourth file after a double abort");
    assert!(!done_b.lock().unwrap().iter().any(|d| d == "two.txt"));

    eng_a.stop();
    eng_b.stop();
    let _ = std::fs::remove_dir_all(&rx_dir_b);
}

#[test]
fn file_stream_abort_tx_and_rx_keep_session_connected_and_allow_next_file() {
    let hub = SimChannelHub::new();
    let rig_a = hub.attach("NT7S-1");
    let rig_b = hub.attach("K5PO");
    rig_a.set_cat_freq(Some(14_145_000.0), true);
    rig_b.set_cat_freq(Some(14_145_000.0), true);

    let aborts_a: Arc<Mutex<Vec<(u8, String, String)>>> = Arc::new(Mutex::new(Vec::new()));
    let aborts_b: Arc<Mutex<Vec<(u8, String, String)>>> = Arc::new(Mutex::new(Vec::new()));
    let rx_dir_b = std::env::temp_dir().join(format!("ohf_l2_abort_rx_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&rx_dir_b);
    let file_rx_b = Arc::new(Mutex::new(AutoFileReceiver::new(&rx_dir_b).unwrap()));
    let completed_files_b: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));

    let mut cb_a = EngineCallbacks::default();
    {
        let log = aborts_a.clone();
        cb_a.on_stream_abort = Some(Arc::new(move |sid, side, by| {
            log.lock().unwrap().push((sid, side, by));
        }));
    }
    let mut cb_b = EngineCallbacks::default();
    {
        let log = aborts_b.clone();
        let rx_b = file_rx_b.clone();
        cb_b.on_stream_abort = Some(Arc::new(move |sid, side, by| {
            log.lock().unwrap().push((sid, side.clone(), by.clone()));
            if sid == StreamId::File as u8 && side == "rx" {
                let _ = rx_b.lock().unwrap().abort("aborted", Some("NT7S-1"));
            }
        }));
    }
    {
        let rx_b = file_rx_b.clone();
        let done_b = completed_files_b.clone();
        cb_b.on_stream_data = Some(Arc::new(move |sid, offset, data, fin| {
            if sid == StreamId::File as u8 {
                let (_, comp) = rx_b
                    .lock()
                    .unwrap()
                    .feed_chunk(offset as usize, &data, fin, Some(20.0), Some("NT7S-1"));
                if let Some(ev) = comp {
                    done_b.lock().unwrap().push(ev.name);
                }
            }
        }));
    }

    let mut cfg_a = EngineConfig::new("NT7S-1");
    cfg_a.cw_id_enabled = false;
    cfg_a.initial_gear = GearId::G4;
    let mut cfg_b = EngineConfig::new("K5PO");
    cfg_b.cw_id_enabled = false;
    cfg_b.initial_gear = GearId::G4;

    let eng_a = OpenHFLinkEngine::new(cfg_a, rig_a, None, None).unwrap();
    let eng_b = OpenHFLinkEngine::new(cfg_b, rig_b, None, None).unwrap();
    eng_a.set_callbacks(cb_a);
    eng_b.set_callbacks(cb_b);
    eng_a.start();
    eng_b.start();

    eng_a.connect("K5PO", Some(GearId::G4), None).unwrap();
    assert!(
        wait_until(Duration::from_secs(6), || {
            eng_a.get_status().state == "CONNECTED" && eng_b.get_status().state == "CONNECTED"
        }),
        "A and B should connect"
    );

    // 1. Sender queues a multi-burst file and immediately aborts TX side
    let (big_framed, _) = pack_file_bytes_payload("cancel_me_tx.bin", &[0x42; 12_000]);
    eng_a
        .send_stream_data(StreamId::File as u8, &big_framed, true, Some(false), Some(false))
        .unwrap();
    assert!(eng_a.get_status().tx_queue_bytes > 0);

    let aborted = eng_a.abort_stream(StreamId::File as u8, "tx").unwrap();
    assert!(aborted);
    assert_eq!(eng_a.get_status().tx_queue_bytes, 0, "TX abort must clear pending Stream #2 bytes");

    assert!(
        wait_until(Duration::from_secs(4), || {
            aborts_b.lock().unwrap().iter().any(|(s, side, by)| *s == 2 && side == "rx" && by == "peer")
        }),
        "peer B must observe incoming (RX) abort notification when sender A aborts TX"
    );
    assert_eq!(eng_a.get_status().state, "CONNECTED", "TX abort must not drop QSO");
    assert_eq!(eng_b.get_status().state, "CONNECTED", "TX abort must not drop peer QSO");
    assert!(completed_files_b.lock().unwrap().is_empty());

    // 2. Sender queues another file while TX-held; receiver aborts RX side -> sender clears TX queue
    eng_a.set_tx_hold(true);
    let (big2, _) = pack_file_bytes_payload("cancel_me_rx.bin", &[0x77; 12_000]);
    eng_a
        .send_stream_data(StreamId::File as u8, &big2, true, Some(false), Some(false))
        .unwrap();
    assert!(eng_a.get_status().tx_queue_bytes > 0);

    // Nothing of the held file has reached B yet, so B reports no local activity (`false`); the
    // abort still makes A drop its queued file.
    eng_b.abort_stream(StreamId::File as u8, "rx").unwrap();
    assert!(
        wait_until(Duration::from_secs(4), || {
            aborts_a.lock().unwrap().iter().any(|(s, side, by)| *s == 2 && side == "tx" && by == "peer")
        }),
        "sender A must observe outgoing (TX) abort notification when receiver B aborts RX"
    );
    assert_eq!(eng_a.get_status().tx_queue_bytes, 0, "peer RX abort must clear sender Stream #2 queue");
    eng_a.set_tx_hold(false);

    // 3. Subsequent file transfers cleanly over the same still-CONNECTED QSO!
    let (good, _) = pack_file_bytes_payload("after_abort.txt", b"hello after file abort");
    eng_a
        .send_stream_data(StreamId::File as u8, &good, true, Some(false), Some(true))
        .unwrap();
    assert!(
        wait_until(Duration::from_secs(6), || {
            completed_files_b.lock().unwrap().iter().any(|n| n == "after_abort.txt")
        }),
        "next file after abort must complete cleanly on the same session"
    );
    assert_eq!(
        std::fs::read(rx_dir_b.join("after_abort.txt")).unwrap(),
        b"hello after file abort"
    );

    eng_a.stop();
    eng_b.stop();
    let _ = std::fs::remove_dir_all(&rx_dir_b);
}
