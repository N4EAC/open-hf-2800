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

    // Periodic § 97.119 CW ID fires when timer is overdue
    engine.force_periodic_id_due();
    engine.run_tick(Duration::from_millis(5));
    assert_eq!(rig.cw_tx_count(), 1);
    assert_eq!(engine.get_status().cw_id_tx_count, 1);

    // ABORT clears connecting session + queue cleanly
    engine.connect("KH6/W1ABC", None, None).unwrap();
    assert_eq!(engine.link_state(), LinkState::Connecting);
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
