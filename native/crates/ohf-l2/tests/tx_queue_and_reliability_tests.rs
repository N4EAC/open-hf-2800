//! Focused engine tests ported from Python's `test_tx_queue_safety.py`,
//! `test_wave1_safety_compliance.py`, `test_wave2_l2_reliability.py`, and datagram dedup.
//!
//! Each test targets one specific behaviour so failures point directly at the cause.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use ohf_l2::{
    CallsignAddress, EngineCallbacks, EngineConfig, FrameFlags, FrameType, L2Frame, L2RigBackend,
    LinkState, OpenHFLinkEngine, RxBurstPacket, SimChannelHub,
};
use ohf_phy::{DecodeMode, HarqPhyModem};
use ohf_proto::{GearId, StreamId};

fn wait_until<F: Fn() -> bool>(timeout: Duration, cond: F) -> bool {
    let start = Instant::now();
    while start.elapsed() < timeout {
        if cond() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    cond()
}

fn make_single(
    callsign: &str,
    dial_hz: Option<f64>,
    live_cat: bool,
) -> (OpenHFLinkEngine, Arc<ohf_l2::SimRigBackend>) {
    let hub = SimChannelHub::new();
    let rig = hub.attach(callsign);
    rig.set_cat_freq(dial_hz, live_cat);
    let mut cfg = EngineConfig::new(callsign);
    cfg.cw_id_enabled = false;
    let eng = OpenHFLinkEngine::new(cfg, rig.clone(), None, None).unwrap();
    (eng, rig)
}

// ---------------------------------------------------------------------------
// TX Queue Safety (ported from modem/tests/test_tx_queue_safety.py)
// ---------------------------------------------------------------------------

#[test]
fn dropped_item_is_traced_exactly_once() {
    let (eng, rig) = make_single("NT7S", Some(14_105_000.0), true);
    let traces = Arc::new(Mutex::new(Vec::<String>::new()));
    let tr_c = Arc::clone(&traces);
    eng.set_callbacks(EngineCallbacks {
        on_trace: Some(Arc::new(move |s| tr_c.lock().unwrap().push(s))),
        ..Default::default()
    });
    rig.set_busy(true);
    let seq = eng
        .send_datagram("CQ", b"DROP ME", Some(GearId::G4), StreamId::Chat as u8, None, 0, false, None, 0.0)
        .unwrap();
    eng.run_tick(Duration::from_millis(5));
    assert_eq!(eng.cancel_pending_tx(Some(seq), None), 1);

    let matches: Vec<_> = traces
        .lock()
        .unwrap()
        .iter()
        .filter(|t| t.contains("[TX QUEUE] CANCELED:") && t.contains(&format!("seq={seq}")))
        .cloned()
        .collect();
    assert_eq!(matches.len(), 1, "expected exactly 1 drop trace, got {matches:?}");
}

#[test]
fn default_zero_expiry_never_expires_held_item_but_preserves_stale_guards() {
    let (eng, rig) = make_single("NT7S", Some(14_105_000.0), true);
    assert_eq!(eng.get_status().tx_expire_sec, None);
    rig.set_busy(true);
    eng.send_datagram("CQ", b"STAY", Some(GearId::G4), StreamId::Chat as u8, None, 0, false, None, 0.0)
        .unwrap();
    eng.run_tick(Duration::from_millis(5));
    let st = eng.get_status();
    assert_eq!(st.pending_dgrams, 1);
    assert_eq!(st.tx_pending[0].expires_in_sec, None);

    // Mode change (wide -> narrow) still cancels the held item even when expiry is disabled
    assert!(eng.set_narrow_only(true));
    eng.run_tick(Duration::from_millis(5));
    assert_eq!(eng.get_status().pending_dgrams, 0);
    assert!(eng
        .get_status()
        .tx_history
        .iter()
        .any(|h| h.state == "canceled" && h.reason.contains("mode changed")));
}

#[test]
fn cancel_one_by_seq_and_kind_and_cancel_all() {
    let (eng, rig) = make_single("NT7S", Some(14_105_000.0), true);
    rig.set_busy(true);
    let s1 = eng
        .send_datagram("CQ", b"ONE", Some(GearId::G4), StreamId::Chat as u8, None, 0, false, None, 0.0)
        .unwrap();
    let s2 = eng
        .send_datagram("CQ", b"TWO", Some(GearId::G4), StreamId::Chat as u8, None, 0, false, None, 0.0)
        .unwrap();
    let bseq = eng.send_beacon_now(Some("CN85"), Some(37), Some(0), Some(false), None);
    eng.run_tick(Duration::from_millis(5));
    assert_eq!(eng.get_status().tx_pending.len(), 3);

    // Cancel beacon explicitly by kind
    assert_eq!(eng.cancel_pending_tx(Some(bseq), Some("BEACON")), 1);
    assert_eq!(eng.get_status().pending_beacons, 0);
    assert_eq!(eng.get_status().pending_dgrams, 2);

    // Cancel only s1 by seq
    assert_eq!(eng.cancel_pending_tx(Some(s1), None), 1);
    assert_eq!(eng.get_status().pending_dgrams, 1);
    assert_eq!(eng.get_status().tx_pending[0].seq, s2);

    // Cancel all remaining
    assert_eq!(eng.cancel_pending_tx(None, None), 1);
    assert_eq!(eng.get_status().tx_pending.len(), 0);
}

#[test]
fn override_off_drops_held_items_queued_under_override() {
    let (eng, rig) = make_single("NT7S", Some(14_105_000.0), true);
    assert!(eng.set_ignore_busy(true));
    rig.set_burst_active(true); // even with ignore_busy ON, active burst capture holds TX
    eng.send_datagram("CQ", b"OVERRIDE", Some(GearId::G4), StreamId::Chat as u8, None, 0, false, None, 0.0)
        .unwrap();
    eng.run_tick(Duration::from_millis(5));
    assert_eq!(eng.get_status().pending_dgrams, 1);

    // Turning BUSY override OFF must cancel items queued while override was ON
    assert!(eng.set_ignore_busy(false));
    eng.run_tick(Duration::from_millis(5));
    assert_eq!(eng.get_status().pending_dgrams, 0);
    assert!(eng
        .get_status()
        .tx_history
        .iter()
        .any(|h| h.state == "canceled" && h.reason.contains("BUSY override turned off")));
}

#[test]
fn tx_hold_aborts_in_progress_burst_and_blocks_calibrate_and_control() {
    let (eng, rig) = make_single("NT7S", Some(14_105_000.0), true);
    rig.set_tx_delay(Duration::from_millis(400));

    eng.start();
    eng.send_datagram("CQ", b"ABORT ME", Some(GearId::G4), StreamId::Chat as u8, None, 0, false, None, 0.0)
        .unwrap();
    assert!(wait_until(Duration::from_secs(3), || rig.is_tx_active()));

    // Turning TX Hold ON mid-burst must abort TX and drop PTT without counting it as sent
    assert!(eng.set_tx_hold(true));
    assert!(wait_until(Duration::from_secs(3), || !rig.is_tx_active()));
    assert_eq!(rig.tx_burst_count(), 0);
    assert!(wait_until(Duration::from_secs(2), || {
        eng.get_status()
            .tx_history
            .iter()
            .any(|h| h.state == "canceled")
    }));

    // Calibration TX is refused while TX Hold is ON
    let cal_err = eng.start_calibrate_tx("tone", Some(2.0), None).unwrap_err();
    assert!(cal_err.contains("TX Hold"));

    // Control frames queued while TX Hold is ON do not transmit
    eng.send_station_id("DE NT7S");
    std::thread::sleep(Duration::from_millis(120));
    assert_eq!(rig.tx_burst_count(), 0);

    eng.stop();
}

#[test]
fn stop_clears_queue_and_start_lifts_stop_latch_for_in_process_restart() {
    let (eng, rig) = make_single("NT7S", Some(14_105_000.0), true);
    rig.set_busy(true);
    eng.send_datagram("CQ", b"STALE", Some(GearId::G4), StreamId::Chat as u8, None, 0, false, None, 0.0)
        .unwrap();
    eng.run_tick(Duration::from_millis(5));
    assert_eq!(eng.get_status().pending_dgrams, 1);

    eng.stop();
    assert_eq!(eng.get_status().pending_dgrams, 0);

    // Restarting in-process lifts the stop latch so new bursts transmit cleanly
    rig.set_busy(false);
    eng.start();
    eng.send_datagram("CQ", b"FRESH", Some(GearId::G4), StreamId::Chat as u8, None, 0, false, None, 0.0)
        .unwrap();
    assert!(wait_until(Duration::from_secs(5), || rig.tx_burst_count() == 1));
    eng.stop();
}

#[test]
fn per_item_tx_history_states_logged_in_order() {
    let (eng, rig) = make_single("NT7S", Some(14_105_000.0), true);
    rig.set_busy(true);
    let seq = eng
        .send_datagram("CQ", b"STATES", Some(GearId::G4), StreamId::Chat as u8, None, 0, false, None, 0.0)
        .unwrap();
    eng.run_tick(Duration::from_millis(5));
    rig.set_busy(false);
    // Allow post-BUSY CSMA/CA contention backoff (DIFS + random slot) to complete.
    assert!(wait_until(Duration::from_secs(2), || {
        eng.run_tick(Duration::from_millis(10));
        rig.tx_burst_count() == 1
    }));

    let states: Vec<String> = eng
        .get_status()
        .tx_history
        .into_iter()
        .filter(|h| h.seq == seq)
        .map(|h| h.state)
        .collect();
    assert_eq!(states, vec!["queued", "waiting", "sending", "sent"]);
}

#[test]
fn operator_busy_override_refused_in_unattended_and_releases_when_attended() {
    let hub = SimChannelHub::new();
    let rig_u = hub.attach("W7AW-10");
    rig_u.set_cat_freq(Some(14_105_000.0), true);
    let mut cfg_u = EngineConfig::new("W7AW-10");
    cfg_u.unattended = true;
    cfg_u.ignore_busy = true; // constructor must also force false in unattended mode
    let eng_u = OpenHFLinkEngine::new(cfg_u, rig_u, None, None).unwrap();
    assert!(!eng_u.get_status().ignore_busy);
    assert!(!eng_u.set_ignore_busy(true));

    let (eng_a, rig_a) = make_single("NT7S", Some(14_105_000.0), true);
    rig_a.set_busy(true);
    assert!(eng_a.is_tx_held());
    assert!(eng_a.set_ignore_busy(true));
    assert!(!eng_a.is_tx_held());
    eng_a
        .send_datagram("CQ", b"OVERRIDE OK", Some(GearId::G4), StreamId::Chat as u8, None, 0, false, None, 0.0)
        .unwrap();
    eng_a.run_tick(Duration::from_millis(5));
    assert_eq!(rig_a.tx_burst_count(), 1);
}

// ---------------------------------------------------------------------------
// Datagram Dedup & Promiscuous Monitor Mode
// ---------------------------------------------------------------------------

#[test]
fn datagram_dedup_ignores_duplicate_seq_and_monitor_mode_overhears_others() {
    let (eng, rig) = make_single("W7AW", Some(14_105_000.0), true);
    let rx_items = Arc::new(Mutex::new(Vec::<(String, String, Vec<u8>)>::new()));
    let rx_c = Arc::clone(&rx_items);
    eng.set_callbacks(EngineCallbacks {
        on_dgram_rx_meta: Some(Arc::new(move |m| {
            rx_c.lock().unwrap().push((m.src, m.dst, m.payload));
        })),
        ..Default::default()
    });

    let phy = HarqPhyModem::default();
    let inject_dgram = |src: &str, dst: &str, seq: u16, body: &[u8]| {
        let mut f = L2Frame::new(
            FrameType::Dgram,
            CallsignAddress::parse(src).unwrap(),
            CallsignAddress::parse(dst).unwrap(),
        );
        f.seq = seq;
        f.stream_id = StreamId::Chat as u8;
        f.flags = FrameFlags {
            eot_id: true,
            ..Default::default()
        }
        .to_u8();
        f.payload = body.to_vec();
        let wire = ohf_l2::pack_l2_frame(&f).unwrap();
        let tx = phy
            .encode_harq_burst_default(&wire, GearId::G4, src, seq, 0)
            .unwrap();
        rig.inject_rx(RxBurstPacket::from_baseband(
            tx.baseband_iq,
            1500.0,
            DecodeMode::Auto,
        ));
        eng.run_tick(Duration::from_millis(5));
    };

    // 1. Addressed to us: delivered once, duplicate seq ignored, new seq delivered
    inject_dgram("NT7S", "W7AW", 100, b"FIRST");
    inject_dgram("NT7S", "W7AW", 100, b"FIRST");
    inject_dgram("NT7S", "W7AW", 101, b"SECOND");
    assert_eq!(rx_items.lock().unwrap().len(), 2);

    // 2. Addressed to a third station: ignored when monitor_dgrams=false, delivered when true
    inject_dgram("NT7S", "K7POTA", 200, b"OVERHEARD_OFF");
    assert_eq!(rx_items.lock().unwrap().len(), 2);
    eng.set_monitor_dgrams(true);
    inject_dgram("NT7S", "K7POTA", 201, b"OVERHEARD_ON");
    assert_eq!(rx_items.lock().unwrap().len(), 3);
    assert_eq!(rx_items.lock().unwrap()[2].1, "K7POTA");
}

// ---------------------------------------------------------------------------
// L2 Reliability (ported from modem/tests/test_wave2_l2_reliability.py)
// ---------------------------------------------------------------------------

#[test]
fn back_to_back_transfers_on_same_stream_flip_epoch_and_reset_offsets() {
    let hub = SimChannelHub::new();
    let rig_a = hub.attach("NT7S");
    let rig_b = hub.attach("W7AW");

    let mut cfg_a = EngineConfig::new("NT7S");
    cfg_a.cw_id_enabled = false;
    cfg_a.ack_timeout_sec = 2.0;
    let mut cfg_b = EngineConfig::new("W7AW");
    cfg_b.cw_id_enabled = false;
    cfg_b.ack_timeout_sec = 2.0;

    let eng_a = OpenHFLinkEngine::new(cfg_a, rig_a, None, None).unwrap();
    let eng_b = OpenHFLinkEngine::new(cfg_b, rig_b, None, None).unwrap();

    let completed = Arc::new(Mutex::new(Vec::<Vec<u8>>::new()));
    let cur_buf = Arc::new(Mutex::new(Vec::<u8>::new()));
    let comp_c = Arc::clone(&completed);
    let cur_c = Arc::clone(&cur_buf);
    eng_b.set_callbacks(EngineCallbacks {
        on_stream_data: Some(Arc::new(move |sid, off, chunk, fin| {
            if sid == StreamId::File as u8 {
                let mut cur = cur_c.lock().unwrap();
                if off == 0 {
                    cur.clear();
                }
                cur.extend_from_slice(&chunk);
                if fin {
                    comp_c.lock().unwrap().push(std::mem::take(&mut *cur));
                }
            }
        })),
        ..Default::default()
    });

    eng_a.start();
    eng_b.start();
    eng_a.connect("W7AW", None, None).unwrap();
    assert!(wait_until(Duration::from_secs(10), || {
        eng_a.link_state() == LinkState::Connected && eng_b.link_state() == LinkState::Connected
    }));

    // Transfer 1 with FIN
    eng_a
        .send_stream_data(StreamId::File as u8, b"TRANSFER_ONE_BODY", true, Some(false), Some(false))
        .unwrap();
    assert!(wait_until(Duration::from_secs(10), || {
        completed.lock().unwrap().len() == 1 && eng_a.stream_tx_unacked_bytes(StreamId::File as u8) == 0
    }));

    // Transfer 2 on same stream_id flips tx_epoch and delivers cleanly from offset 0
    eng_a
        .send_stream_data(StreamId::File as u8, b"TRANSFER_TWO_BODY", true, Some(false), Some(false))
        .unwrap();
    assert!(wait_until(Duration::from_secs(10), || {
        completed.lock().unwrap().len() == 2
    }));

    let got = completed.lock().unwrap();
    assert_eq!(got[0], b"TRANSFER_ONE_BODY");
    assert_eq!(got[1], b"TRANSFER_TWO_BODY");

    eng_a.stop();
    eng_b.stop();
}

#[test]
fn third_station_disconnect_is_ignored_without_dropping_active_session() {
    let hub = SimChannelHub::new();
    let rig_a = hub.attach("NT7S");
    let rig_b = hub.attach("W7AW");
    let mut cfg_a = EngineConfig::new("NT7S");
    cfg_a.cw_id_enabled = false;
    let mut cfg_b = EngineConfig::new("W7AW");
    cfg_b.cw_id_enabled = false;

    let eng_a = OpenHFLinkEngine::new(cfg_a, rig_a, None, None).unwrap();
    let eng_b = OpenHFLinkEngine::new(cfg_b, rig_b.clone(), None, None).unwrap();

    eng_a.start();
    eng_b.start();
    eng_a.connect("W7AW", None, None).unwrap();
    assert!(wait_until(Duration::from_secs(10), || {
        eng_a.link_state() == LinkState::Connected && eng_b.link_state() == LinkState::Connected
    }));

    let active_sid = eng_b.get_status().session_id;
    let mut spoof = L2Frame::new(
        FrameType::Disconnect,
        CallsignAddress::parse("K7EVIL").unwrap(),
        CallsignAddress::parse("W7AW").unwrap(),
    );
    spoof.seq = 42;
    spoof.session_id = active_sid;
    let wire = ohf_l2::pack_l2_frame(&spoof).unwrap();
    let tx = HarqPhyModem::default()
        .encode_harq_burst_default(&wire, GearId::G1, "K7EVIL", 42, 0)
        .unwrap();
    rig_b.inject_rx(RxBurstPacket::from_baseband(
        tx.baseband_iq,
        1500.0,
        DecodeMode::Auto,
    ));
    std::thread::sleep(Duration::from_millis(200));
    assert_eq!(eng_b.link_state(), LinkState::Connected);
    assert_eq!(eng_b.get_status().peer.as_deref(), Some("NT7S"));

    eng_a.stop();
    eng_b.stop();
}

#[test]
fn lost_sacks_trigger_downshift_rechunk_without_losing_stream_bytes() {
    let hub = SimChannelHub::new();
    let rig_a = hub.attach("NT7S");
    let rig_b = hub.attach("W7AW");

    let mut cfg_a = EngineConfig::new("NT7S");
    cfg_a.initial_gear = GearId::G4;
    cfg_a.max_gear = GearId::G4;
    cfg_a.ack_timeout_sec = 0.25;
    cfg_a.max_harq_attempts = 2;
    cfg_a.max_link_timeouts = 6;
    cfg_a.cw_id_enabled = false;

    let mut cfg_b = EngineConfig::new("W7AW");
    cfg_b.initial_gear = GearId::G4;
    cfg_b.max_gear = GearId::G4;
    cfg_b.ack_timeout_sec = 0.25;
    cfg_b.cw_id_enabled = false;

    let eng_a = OpenHFLinkEngine::new(cfg_a, rig_a, None, None).unwrap();
    let eng_b = OpenHFLinkEngine::new(cfg_b, rig_b, None, None).unwrap();

    let rx_buf = Arc::new(Mutex::new(Vec::<u8>::new()));
    let rx_fin = Arc::new(AtomicBool::new(false));
    let rx_c = Arc::clone(&rx_buf);
    let fin_c = Arc::clone(&rx_fin);
    eng_b.set_callbacks(EngineCallbacks {
        on_stream_data: Some(Arc::new(move |_sid, _off, chunk, fin| {
            rx_c.lock().unwrap().extend_from_slice(&chunk);
            if fin {
                fin_c.store(true, Ordering::SeqCst);
            }
        })),
        ..Default::default()
    });

    eng_a.start();
    eng_b.start();
    eng_a.connect("W7AW", Some(GearId::G4), None).unwrap();
    assert!(wait_until(Duration::from_secs(10), || {
        eng_a.link_state() == LinkState::Connected && eng_b.link_state() == LinkState::Connected
    }));

    // Drop the first 2 SACKs from W7AW -> NT7S so NT7S exhausts HARQ attempts on G4, steps down ACM,
    // re-chunks at exact offsets, and finishes cleanly!
    let dropped = Arc::new(AtomicUsize::new(0));
    let drop_c = Arc::clone(&dropped);
    hub.set_impairment(Some(Arc::new(move |src, _dst, iq| {
        if src == "W7AW" && drop_c.fetch_add(1, Ordering::SeqCst) < 2 {
            None
        } else {
            Some(iq.to_vec())
        }
    })));

    let body: Vec<u8> = (0..500).map(|i| ((i * 19 + 7) & 0xFF) as u8).collect();
    eng_a
        .send_stream_data(StreamId::File as u8, &body, true, Some(false), Some(false))
        .unwrap();

    assert!(
        wait_until(Duration::from_secs(15), || rx_fin.load(Ordering::SeqCst)),
        "re-chunked transfer after lost SACKs must complete cleanly"
    );
    assert_eq!(*rx_buf.lock().unwrap(), body);

    eng_a.stop();
    eng_b.stop();
}
