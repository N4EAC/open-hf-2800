//! End-to-end closed-loop two-station virtual-time QSO efficiency tests, on-air JSONL grading,
//! Digital Twin replay, and passive ZC-UW WAV channel sounder + empirical replay tests.

use ohf_bench::channel::{ChannelPreset, PaPreset, PathProfile, Rng64, WattersonPath};
use ohf_bench::harness::{fast_smoke_scenarios, run_qso_scenario, scenario_by_name};
use ohf_bench::prop::SpaceWeatherSnapshot;
use ohf_bench::scorecard::{
    default_usb_carrier_hz, extract_empirical_trace_from_wav, format_terminal_table,
    grade_on_air_qso, load_session_input, parse_session_jsonl_str, render_html_report,
    run_digital_twin, synthesize_metadata_from_hints, QsoMetadata,
};
use ohf_l2::write_wav_mono_16bit;
use ohf_phy::filters::baseband_to_usb_audio;
use ohf_phy::HarqPhyModem;
use ohf_proto::{GearId, AUDIO_FS_HZ, BASEBAND_FS_HZ};

#[test]
fn closed_loop_fast_smoke_scenarios_complete_and_obey_shannon_bounds() {
    let scenarios = fast_smoke_scenarios();
    let mut cards = Vec::new();
    for sc in &scenarios {
        let res = run_qso_scenario(sc);
        let c = &res.scorecard;
        assert!(c.connected, "{}: failed to connect", c.scenario_name);
        assert!(
            c.completed && c.sha256_ok,
            "{}: incomplete transfer ({}/{} B, sha_ok={})",
            c.scenario_name,
            c.bytes_delivered,
            c.bytes_target,
            c.sha256_ok
        );
        assert!(c.actual_goodput_bps > 0.0);
        assert!(
            c.actual_goodput_bps <= c.shannon_rx_bps * 1.02,
            "{}: actual {:.0} exceeded Shannon RX {:.0}",
            c.scenario_name,
            c.actual_goodput_bps,
            c.shannon_rx_bps
        );
        // Sanity check that L2 achieves solid efficiency on clean/moderate paths
        if c.scenario_name == "awgn_high_28db" {
            assert!(
                c.eta_genie_l2 >= 0.40,
                "awgn_high_28db eta_genie_l2 too low: {:.1}% (actual {:.0} vs Genie-L2 {:.0})",
                c.eta_genie_l2 * 100.0,
                c.actual_goodput_bps,
                c.genie_l2_bps
            );
        }
        cards.push(res.scorecard);
    }

    let tbl = format_terminal_table(&cards);
    assert!(tbl.contains("awgn_high_28db"));
    let html = render_html_report("Smoke Test Report", &cards);
    assert!(html.contains("<svg") && html.contains("awgn_high_28db"));
}

#[test]
fn virtual_time_qso_harness_is_bit_for_bit_deterministic() {
    let mut sc = scenario_by_name("awgn_mid_18db").unwrap();
    sc.payload_bytes = 3_000;
    let r1 = run_qso_scenario(&sc);
    let r2 = run_qso_scenario(&sc);
    assert!(r1.scorecard.completed && r1.scorecard.sha256_ok);
    assert_eq!(r1.burst_truths.len(), r2.burst_truths.len());
    assert!(
        (r1.scorecard.actual_goodput_bps - r2.scorecard.actual_goodput_bps).abs() < 1e-6,
        "non-deterministic run: {} vs {}",
        r1.scorecard.actual_goodput_bps,
        r2.scorecard.actual_goodput_bps
    );
}

#[test]
fn on_air_jsonl_scorecard_and_digital_twin_work_end_to_end() {
    // Realistic paired JSONL logs with P0 channel profile fields
    let log_a_txt = r#"
{"ts_utc":"2026-12-10T18:00:00.000Z","kind":"startup","callsign":"NT7S","narrow_only":false,"dial_freq_hz":14105000.0}
{"ts_utc":"2026-12-10T18:00:02.000Z","kind":"tx","ftype":"DATA_BURST","seq":10,"gear":"G3","rv":0,"wire_bytes":1840,"dur_sec":4.4}
{"ts_utc":"2026-12-10T18:00:08.000Z","kind":"tx","ftype":"DATA_BURST","seq":11,"gear":"G4","rv":0,"wire_bytes":3240,"dur_sec":5.0}
{"ts_utc":"2026-12-10T18:00:14.500Z","kind":"tx","ftype":"DATA_BURST","seq":12,"gear":"G4","rv":0,"wire_bytes":3240,"dur_sec":5.0}
"#;
    let log_b_txt = r#"
{"ts_utc":"2026-12-10T18:00:00.000Z","kind":"startup","callsign":"W7AW","narrow_only":false,"dial_freq_hz":14105000.0}
{"ts_utc":"2026-12-10T18:00:06.500Z","kind":"rx","detected":true,"hdr_ok":true,"pay_ok":true,"ftype":"DATA_BURST","src":"NT7S","dst":"W7AW","gear":"G3","seq":10,"rv":0,"harq_rvs":1,"payload_bytes":1840,"snr_db":15.2,"evm_db":-22.5,"delay_spread_ms":0.6,"coherence":0.992,"doppler_hz":0.35,"blanked_frac":0.0,"h_profile_db":[-1.2,-0.5,0.2,0.8,1.0,0.4,-0.3,-1.1,-0.9,-0.2,0.5,0.9,0.6,0.0,-0.6,-1.0]}
{"ts_utc":"2026-12-10T18:00:13.100Z","kind":"rx","detected":true,"hdr_ok":true,"pay_ok":true,"ftype":"DATA_BURST","src":"NT7S","dst":"W7AW","gear":"G4","seq":11,"rv":0,"harq_rvs":1,"payload_bytes":3240,"snr_db":16.1,"evm_db":-23.0,"delay_spread_ms":0.5,"coherence":0.994,"doppler_hz":0.30,"blanked_frac":0.0,"h_profile_db":[-0.8,-0.2,0.4,0.7,0.6,0.2,-0.1,-0.5,-0.4,0.0,0.4,0.6,0.3,-0.1,-0.4,-0.7]}
{"ts_utc":"2026-12-10T18:00:19.600Z","kind":"rx","detected":true,"hdr_ok":true,"pay_ok":true,"ftype":"DATA_BURST","src":"NT7S","dst":"W7AW","gear":"G4","seq":12,"rv":0,"harq_rvs":1,"payload_bytes":3240,"snr_db":15.8,"evm_db":-22.8,"delay_spread_ms":0.55,"coherence":0.993,"doppler_hz":0.32,"blanked_frac":0.0,"h_profile_db":[-0.6,-0.1,0.3,0.5,0.5,0.1,-0.2,-0.4,-0.3,0.0,0.3,0.5,0.2,-0.1,-0.3,-0.5]}
"#;
    let la = parse_session_jsonl_str(log_a_txt).unwrap();
    let lb = parse_session_jsonl_str(log_b_txt).unwrap();
    let meta = QsoMetadata {
        grid_a: "CN85".to_owned(),
        grid_b: "CN87".to_owned(),
        freq_mhz: 14.105,
        tx_power_a_w: 100.0,
        tx_power_b_w: 100.0,
        ant_gain_a_dbi: 2.0,
        ant_gain_b_dbi: 2.0,
        rx_noise_env: "rural".to_owned(),
        utc_hour: Some(18.0),
        ptt_turnaround_sec: Some(0.30),
        payload_bytes: Some(8_000),
    };
    let sw = SpaceWeatherSnapshot {
        sfi: 155.0,
        ssn: 110.0,
        kp: 2.3,
        dst_nt: Some(-12.0),
        ts_utc: "2026-12-10T18:00:00Z".to_owned(),
        source: "test".to_owned(),
    };

    let rep = grade_on_air_qso("test_on_air", &la, Some(&lb), Some(&meta), Some(&sw), false).unwrap();
    assert!(rep.scorecard.actual_goodput_bps > 2500.0);
    assert!(rep.scorecard.shannon_rx_bps > rep.scorecard.genie_l2_bps);
    assert!(rep.propagation.is_some());
    assert!(rep.snr_vs_prop_median_db.is_some());

    let twin = run_digital_twin("test_on_air", &la, Some(&lb), Some(&meta), 4242).unwrap();
    assert!(twin.digital_twin.completed && twin.digital_twin.sha256_ok);
    assert!(twin.on_air_to_twin_ratio > 0.3 && twin.on_air_to_twin_ratio < 3.0);
    assert!(!twin.diagnosis.is_empty());
}

#[test]
fn passive_wav_sounder_extracts_cir_and_replays_in_two_station_qso() {
    // 1. Synthesize a realistic 48 kHz mono USB-DATA WAV of a G3 burst through Moderate multipath
    let modem = HarqPhyModem::default();
    let tx = modem
        .encode_harq_burst(&[0x5Au8; 400], GearId::G3, "NT7S", 1, 0, default_usb_carrier_hz(), -1.5)
        .unwrap();
    let mut rng = Rng64::from_seed(12345);
    let path = WattersonPath::new(ChannelPreset::Moderate.config(), &mut rng);
    let w_out = path.apply(&tx.baseband_iq, BASEBAND_FS_HZ as f64, 0.0, 2400.0, 32);

    // Add 0.4 s off-burst noise before and after + AWGN at ~+18 dB SNR
    let pad = (0.4 * BASEBAND_FS_HZ as f64) as usize;
    let sigma2 = 0.015;
    let mut rx_bb: Vec<_> = (0..(w_out.y.len() + 2 * pad))
        .map(|_| rng.complex_normal(sigma2))
        .collect();
    for (i, &s) in w_out.y.iter().enumerate() {
        rx_bb[pad + i] += s;
    }
    let usb_wav = baseband_to_usb_audio(&rx_bb, default_usb_carrier_hz(), -3.0);

    let wav_path = std::env::temp_dir().join(format!("ohf_sounder_test_{}.wav", std::process::id()));
    write_wav_mono_16bit(&wav_path, &usb_wav, AUDIO_FS_HZ).unwrap();

    // 2. Run passive ZC-UW channel sounder on the WAV
    let trace = extract_empirical_trace_from_wav(&wav_path, false, default_usb_carrier_hz(), 100.0)
        .expect("extract empirical trace");
    let _ = std::fs::remove_file(&wav_path);

    assert!(trace.snapshots.len() >= 10, "expected >=10 CIR snapshots, got {}", trace.snapshots.len());
    assert!(trace.noise_pool.len() >= 5000, "expected off-burst noise pool");
    assert!(trace.median_snr_db > 5.0);

    // 3. Replay a two-station QSO directly through the extracted EmpiricalChannelTrace!
    let mut sc = scenario_by_name("awgn_mid_18db").unwrap();
    sc.name = "empirical_replay_test".to_owned();
    sc.payload_bytes = 2_500;
    sc.a_to_b = PathProfile::new(20.0, ChannelPreset::Awgn, PaPreset::Tier1ClassAb);
    sc.b_to_a = PathProfile::new(20.0, ChannelPreset::Awgn, PaPreset::Tier1ClassAb);
    sc.empirical_a_to_b = Some(trace.clone());
    sc.empirical_b_to_a = Some(trace);

    let res = run_qso_scenario(&sc);
    assert!(
        res.scorecard.connected && res.scorecard.completed && res.scorecard.sha256_ok,
        "empirical replay QSO failed: {:?}",
        res.scorecard
    );
}

#[test]
fn weak_signal_overdriven_pa_and_moderate_fading_acm_regressions() {
    // 1. Weak signal (+5 dB PEP AWGN) must downshift from unproven G2 -> G1 on CONN_ACK and finish cleanly
    let sc_weak = scenario_by_name("awgn_weak_5db").unwrap();
    let r_weak = run_qso_scenario(&sc_weak);
    assert!(
        r_weak.scorecard.connected && r_weak.scorecard.completed && r_weak.scorecard.sha256_ok,
        "awgn_weak_5db failed: {:?}",
        r_weak.scorecard
    );
    assert!(
        r_weak.scorecard.actual_goodput_bps >= 220.0,
        "awgn_weak_5db too slow: {:.0} bps",
        r_weak.scorecard.actual_goodput_bps
    );

    // 2. ITU-R Moderate (+20 dB PEP) must not get pinned in G2 by multipath post-EQ EVM
    let mut sc_mod = scenario_by_name("itur_moderate_20db").unwrap();
    sc_mod.payload_bytes = 6_000;
    let r_mod = run_qso_scenario(&sc_mod);
    assert!(r_mod.scorecard.completed && r_mod.scorecard.sha256_ok);
    assert!(
        r_mod.scorecard.actual_goodput_bps >= 1_650.0,
        "itur_moderate_20db regressed: {:.0} bps (gears={:?})",
        r_mod.scorecard.actual_goodput_bps,
        r_mod.scorecard.gear_hist
    );

    // 3. Overdriven ALC PA (+28 dB PEP AWGN) must still complete cleanly and stay capped below G7
    let mut sc_ov = scenario_by_name("awgn_high_28db").unwrap();
    sc_ov.name = "overdriven_alc_pa_28db".to_owned();
    sc_ov.payload_bytes = 8_000;
    sc_ov.a_to_b = PathProfile::new(28.0, ChannelPreset::Awgn, PaPreset::OverdrivenAlc);
    sc_ov.b_to_a = PathProfile::new(28.0, ChannelPreset::Awgn, PaPreset::OverdrivenAlc);
    let r_ov = run_qso_scenario(&sc_ov);
    assert!(
        r_ov.scorecard.completed && r_ov.scorecard.sha256_ok,
        "overdriven_alc_pa_28db failed: {:?}",
        r_ov.scorecard
    );
    assert!(
        !r_ov.scorecard.gear_hist.contains_key("G7"),
        "overdriven PA should not climb to G7: {:?}",
        r_ov.scorecard.gear_hist
    );

    // 4. QSB deep-fade survival, asymmetric ERP, and 3 Hz NVIS tightening regressions
    let r_qsb = run_qso_scenario(&scenario_by_name("qsb_deep_fade_survival").unwrap());
    assert!(r_qsb.scorecard.completed && r_qsb.scorecard.sha256_ok);
    assert!(
        r_qsb.scorecard.actual_goodput_bps >= 1_450.0,
        "qsb_deep_fade_survival regressed: {:.0} bps",
        r_qsb.scorecard.actual_goodput_bps
    );
    assert!(
        r_qsb.scorecard.eta_genie_l2 <= 1.02,
        "Genie-L2 bound exceeded on QSB: {:.1}%",
        r_qsb.scorecard.eta_genie_l2 * 100.0
    );

    let r_asym = run_qso_scenario(&scenario_by_name("asymmetric_100w_vs_qrp").unwrap());
    assert!(r_asym.scorecard.completed && r_asym.scorecard.sha256_ok);
    assert!(
        r_asym.scorecard.actual_goodput_bps >= 1_350.0,
        "asymmetric_100w_vs_qrp regressed: {:.0} bps",
        r_asym.scorecard.actual_goodput_bps
    );

    // Fast-Doppler NVIS goodput swings between a few discrete rate levels (~1.4 to ~2.4 kbps)
    // from one channel realization to the next, and any change to frame bytes (e.g. a new
    // CONNECT capability) reshuffles the draw. A single seeded run therefore passed or failed on
    // luck, so gate on the mean over 8 seeds instead (seeds 1007-1014 measured 1806 bps, every
    // seed >= 1384 bps). Every run must still complete with a good SHA, stay under the Genie-L2
    // bound and clear a per-seed floor, so a collapse on one or two seeds cannot hide in the mean.
    let nvis_base = scenario_by_name("nvis_40m_3hz_20db").unwrap();
    let mut nvis_bps = Vec::new();
    for seed in nvis_base.seed..nvis_base.seed + 8 {
        let mut sc = nvis_base.clone();
        sc.seed = seed;
        let r = run_qso_scenario(&sc);
        assert!(
            r.scorecard.completed && r.scorecard.sha256_ok,
            "nvis_40m_3hz_20db seed {seed} did not complete with a good SHA-256"
        );
        assert!(
            r.scorecard.eta_genie_l2 <= 1.02,
            "Genie-L2 bound exceeded on NVIS seed {seed}: {:.1}%",
            r.scorecard.eta_genie_l2 * 100.0
        );
        assert!(
            r.scorecard.actual_goodput_bps >= 1_300.0,
            "nvis_40m_3hz_20db seed {seed} collapsed: {:.0} bps",
            r.scorecard.actual_goodput_bps
        );
        nvis_bps.push(r.scorecard.actual_goodput_bps);
    }
    let nvis_mean = nvis_bps.iter().sum::<f64>() / nvis_bps.len() as f64;
    assert!(
        nvis_mean >= 1_700.0,
        "nvis_40m_3hz_20db regressed: mean {nvis_mean:.0} bps over 8 seeds ({nvis_bps:.0?})"
    );

    // 5. In-band CW QRM notcher regression: >= 900 bps PASS through 18 WPM CW interferer
    let r_cw = run_qso_scenario(&scenario_by_name("inband_cw_qrm").unwrap());
    assert!(r_cw.scorecard.completed && r_cw.scorecard.sha256_ok);
    assert!(
        r_cw.scorecard.actual_goodput_bps >= 900.0,
        "inband_cw_qrm regressed: {:.0} bps",
        r_cw.scorecard.actual_goodput_bps
    );

    // 6. Peak G6/G7 AWGN (+34 dB PEP) must reach G6 or G7 and exceed 5,000 bps raw incompressible
    let r_g7 = run_qso_scenario(&scenario_by_name("awgn_g7_34db").unwrap());
    assert!(r_g7.scorecard.completed && r_g7.scorecard.sha256_ok);
    assert!(
        r_g7.scorecard.gear_hist.contains_key("G6") || r_g7.scorecard.gear_hist.contains_key("G7"),
        "awgn_g7_34db failed to climb into G6/G7: {:?}",
        r_g7.scorecard.gear_hist
    );
    assert!(
        r_g7.scorecard.actual_goodput_bps >= 5_000.0,
        "awgn_g7_34db too slow: {:.0} bps (gears={:?})",
        r_g7.scorecard.actual_goodput_bps,
        r_g7.scorecard.gear_hist
    );
}

#[test]
fn scorecard_loads_and_grades_ohf_report_zip_bundles_directly() {
    use std::io::Write;
    use zip::write::SimpleFileOptions;
    use zip::{CompressionMethod, ZipWriter};

    let make_zip = |fname: &str, report_json: &str, jsonl_name: &str, jsonl_body: &str| {
        let p = std::env::temp_dir().join(format!("ohf_zip_test_{}_{fname}", std::process::id()));
        let f = std::fs::File::create(&p).unwrap();
        let mut zw = ZipWriter::new(f);
        let opts = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
        zw.start_file("report.json", opts).unwrap();
        zw.write_all(report_json.as_bytes()).unwrap();
        zw.start_file(format!("logs/{jsonl_name}"), opts).unwrap();
        zw.write_all(jsonl_body.as_bytes()).unwrap();
        zw.finish().unwrap();
        p
    };

    let zip_a = make_zip(
        "nt7s.zip",
        r#"{"rig_model":"IC-7300","band_power":"20m 100W","station":{"callsign":"NT7S","grid":"CN85ic","narrow_only":false}}"#,
        "ohf_session_20261210_180000Z.jsonl",
        "{\"ts_utc\":\"2026-12-10T18:00:00.000Z\",\"kind\":\"startup\",\"callsign\":\"NT7S\",\"narrow_only\":false,\"dial_freq_hz\":14105000.0}\n\
{\"ts_utc\":\"2026-12-10T18:00:02.000Z\",\"kind\":\"tx\",\"ftype\":\"DATA_BURST\",\"seq\":10,\"gear\":\"G4\",\"rv\":0,\"wire_bytes\":3240,\"dur_sec\":5.0}\n",
    );
    let zip_b = make_zip(
        "w7aw.zip",
        r#"{"rig_model":"","cat_rig_name":"Yaesu FT-710","band_power":"20m 10W","station":{"callsign":"W7AW","grid":"CN87uq","narrow_only":false}}"#,
        "ohf_session_20261210_180000Z.jsonl",
        "{\"ts_utc\":\"2026-12-10T18:00:00.000Z\",\"kind\":\"startup\",\"callsign\":\"W7AW\",\"narrow_only\":false,\"dial_freq_hz\":14105000.0}\n\
{\"ts_utc\":\"2026-12-10T18:00:07.500Z\",\"kind\":\"rx\",\"detected\":true,\"hdr_ok\":true,\"pay_ok\":true,\"ftype\":\"DATA_BURST\",\"src\":\"NT7S\",\"dst\":\"W7AW\",\"gear\":\"G4\",\"seq\":10,\"rv\":0,\"harq_rvs\":1,\"payload_bytes\":3240,\"snr_db\":16.0,\"evm_db\":-22.0,\"delay_spread_ms\":0.5,\"coherence\":0.992,\"doppler_hz\":0.3,\"blanked_frac\":0.0,\"h_profile_db\":[0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0]}\n",
    );

    let (la, ha) = load_session_input(&zip_a).expect("load zip_a");
    let (lb, hb) = load_session_input(&zip_b).expect("load zip_b");
    let _ = std::fs::remove_file(&zip_a);
    let _ = std::fs::remove_file(&zip_b);

    assert_eq!(la.callsign, "NT7S");
    assert_eq!(lb.callsign, "W7AW");
    assert_eq!(ha.as_ref().and_then(|h| h.grid.as_deref()), Some("CN85ic"));
    assert_eq!(hb.as_ref().and_then(|h| h.grid.as_deref()), Some("CN87uq"));
    assert_eq!(ha.as_ref().and_then(|h| h.rig_model.as_deref()), Some("IC-7300"));
    assert_eq!(hb.as_ref().and_then(|h| h.rig_model.as_deref()), Some("Yaesu FT-710"));

    let auto_meta = synthesize_metadata_from_hints(&la, ha.as_ref(), Some(&lb), hb.as_ref())
        .expect("auto-synthesized QsoMetadata from report.json grids");
    assert!((auto_meta.freq_mhz - 14.105).abs() < 1e-4);

    let rep = grade_on_air_qso("zip_qso", &la, Some(&lb), Some(&auto_meta), None, false).unwrap();
    assert!(rep.scorecard.actual_goodput_bps > 1500.0);
    assert!(rep.propagation.is_some(), "expected auto propagation envelope from zip grids");
}

#[test]
fn single_log_grading_refuses_sender_log_and_grades_receiver_log() {
    // Sender's own log: its RX events are only the peer's SACKs.
    let sender = r#"
{"ts_utc":"2026-12-10T18:00:00.000Z","kind":"startup","callsign":"NT7S","narrow_only":false}
{"ts_utc":"2026-12-10T18:00:02.000Z","kind":"tx","ftype":"DATA_BURST","seq":10,"gear":"G4","rv":0,"wire_bytes":3240,"dur_sec":5.0}
{"ts_utc":"2026-12-10T18:00:07.600Z","kind":"rx","detected":true,"hdr_ok":true,"pay_ok":true,"ftype":"SACK","src":"W7AW","dst":"NT7S","gear":"G2","seq":500,"rv":0,"harq_rvs":1,"payload_bytes":32,"snr_db":14.0,"evm_db":-20.0,"delay_spread_ms":0.5,"coherence":0.99}
{"ts_utc":"2026-12-10T18:00:08.000Z","kind":"tx","ftype":"DATA_BURST","seq":11,"gear":"G4","rv":0,"wire_bytes":3240,"dur_sec":5.0}
{"ts_utc":"2026-12-10T18:00:13.100Z","kind":"rx","detected":true,"hdr_ok":true,"pay_ok":false,"src":"W7AW","gear":"G2","seq":501,"rv":0,"snr_db":3.0,"evm_db":-8.0,"delay_spread_ms":0.5,"coherence":0.99}
{"ts_utc":"2026-12-10T18:00:13.600Z","kind":"rx","detected":true,"hdr_ok":true,"pay_ok":true,"ftype":"SACK","src":"W7AW","dst":"NT7S","gear":"G2","seq":502,"rv":0,"harq_rvs":1,"payload_bytes":32,"snr_db":14.0,"evm_db":-20.0,"delay_spread_ms":0.5,"coherence":0.99}
"#;
    let la = parse_session_jsonl_str(sender).unwrap();
    let err = grade_on_air_qso("sender_only", &la, None, None, None, false).unwrap_err();
    assert!(err.contains("sending station"), "{err}");
    assert!(run_digital_twin("sender_only", &la, None, None, 1).is_err());

    // Receiver's own log on its own grades the forward data bursts it decoded.
    let receiver = r#"
{"ts_utc":"2026-12-10T18:00:00.000Z","kind":"startup","callsign":"W7AW","narrow_only":false}
{"ts_utc":"2026-12-10T18:00:07.000Z","kind":"rx","detected":true,"hdr_ok":true,"pay_ok":true,"ftype":"DATA_BURST","src":"NT7S","dst":"W7AW","gear":"G4","seq":10,"rv":0,"harq_rvs":1,"payload_bytes":3240,"snr_db":16.0,"evm_db":-23.0,"delay_spread_ms":0.5,"coherence":0.99}
{"ts_utc":"2026-12-10T18:00:07.300Z","kind":"tx","ftype":"SACK","seq":500,"gear":"G2","rv":0,"wire_bytes":32,"dur_sec":0.61}
{"ts_utc":"2026-12-10T18:00:13.000Z","kind":"rx","detected":true,"hdr_ok":true,"pay_ok":true,"ftype":"DATA_BURST","src":"NT7S","dst":"W7AW","gear":"G4","seq":11,"rv":0,"harq_rvs":1,"payload_bytes":3240,"snr_db":16.0,"evm_db":-23.0,"delay_spread_ms":0.5,"coherence":0.99}
"#;
    let lb = parse_session_jsonl_str(receiver).unwrap();
    let rep = grade_on_air_qso("receiver_only", &lb, None, None, None, false).unwrap();
    assert_eq!(rep.scorecard.rx_ok_fwd, 2);
    assert_eq!(rep.scorecard.gear_hist.get("G4"), Some(&2));
    assert!(!rep.scorecard.gear_hist.contains_key("G2"), "SACKs must not be graded as data");

    // Swapped two-log order (receiver as A, sender as B) is refused too.
    assert!(grade_on_air_qso("swapped", &lb, Some(&la), None, None, false).is_err());

    // A log with no received data bursts at all is refused rather than scored as zero.
    let idle = parse_session_jsonl_str(
        r#"{"ts_utc":"2026-12-10T18:00:00.000Z","kind":"startup","callsign":"W7AW"}"#,
    )
    .unwrap();
    assert!(grade_on_air_qso("idle", &idle, None, None, None, false).is_err());
}

#[test]
fn sounder_rejects_pure_noise_wav_without_false_cir_snapshots() {
    // 14 s of pure Gaussian noise (no open-hf-2800 bursts) must NOT produce false CIR snapshots.
    let mut rng = Rng64::from_seed(999111);
    let n_samples = 14 * (AUDIO_FS_HZ as usize);
    let mut noise = Vec::with_capacity(n_samples);
    for _ in 0..n_samples {
        noise.push(rng.complex_normal(0.02).re.clamp(-0.95, 0.95));
    }
    let wav_path = std::env::temp_dir().join(format!(
        "ohf_sounder_pure_noise_{}.wav",
        std::process::id()
    ));
    write_wav_mono_16bit(&wav_path, &noise, AUDIO_FS_HZ).unwrap();

    let res = extract_empirical_trace_from_wav(&wav_path, false, default_usb_carrier_hz(), 250.0);
    let _ = std::fs::remove_file(&wav_path);
    assert!(
        res.is_err(),
        "pure noise WAV must be rejected (header_ok gate), got {} snapshots",
        res.map(|t| t.snapshots.len()).unwrap_or(0)
    );
}

#[test]
fn debiased_doppler_coherence_avoids_low_snr_thermal_inflation() {
    let mut modem = HarqPhyModem::default();
    let tx = modem
        .encode_harq_burst(&[0x3Cu8; 220], GearId::G1, "NT7S", 7, 0, default_usb_carrier_hz(), -1.5)
        .unwrap();
    let mut rng = Rng64::from_seed(20261212);
    // Target ~+3.5 dB SNR in 2500 Hz BW (signal RMS ~1.0 in baseband)
    let sig_p = tx.baseband_iq.iter().map(|c| c.norm_sqr()).sum::<f64>()
        / (tx.baseband_iq.len() as f64);
    let snr_lin = 10.0_f64.powf(3.5 / 10.0);
    let noise_var = (sig_p / snr_lin) * (BASEBAND_FS_HZ as f64 / 2500.0);

    let pad = (0.2 * BASEBAND_FS_HZ as f64) as usize;
    let mut rx_bb: Vec<_> = (0..(tx.baseband_iq.len() + 2 * pad))
        .map(|_| rng.complex_normal(noise_var))
        .collect();
    for (i, &s) in tx.baseband_iq.iter().enumerate() {
        rx_bb[pad + i] += s;
    }

    let rx = modem.decode_harq_baseband(
        &rx_bb,
        ohf_phy::DecodeMode::Wide,
        250.0,
        None,
        1,
        default_usb_carrier_hz(),
    );
    assert!(rx.header_ok && rx.payload_ok, "G1 +3.5 dB static burst should decode");
    assert!(
        rx.est_doppler_hz < 2.0,
        "debiased static +3.5 dB G1 Doppler should be < 2.0 Hz (got {:.2} Hz, coh={:.3})",
        rx.est_doppler_hz,
        rx.doppler_coherence
    );
}
