//! `ohf-proto` — Shared wire & IPC protocol definitions for `open-hf-2800`.

pub mod bandplan;
pub mod capacity;
pub mod constants;
pub mod pskreporter;
pub mod control;
pub mod telemetry;

pub use bandplan::*;
pub use constants::*;
pub use control::*;
pub use telemetry::*;

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn telemetry_fft_row_roundtrip_and_quantization() {
        let bins: Vec<u8> = (0..308).map(|i| dbfs_to_u8(-110.0 + (i as f32) * 0.3)).collect();
        assert!((u8_to_dbfs(dbfs_to_u8(-73.5)) - (-73.5)).abs() < 1e-6);
        assert_eq!(dbfs_to_u8(-200.0), 0);
        assert_eq!(dbfs_to_u8(50.0), 255);

        let frame = TelemetryFrame::FftRow(FftRow {
            ts_us: 1_234_567_890,
            fs_hz: AUDIO_FS_HZ,
            fft_size: 4096,
            bin_start: 0,
            state_flags: state_flags::BUSY | state_flags::RX_SYNC,
            rx_rms_dbfs: -42.5,
            rx_peak_dbfs: -18.25,
            tx_rms_dbfs: -120.0,
            bins: bins.clone(),
        });
        let raw = frame.encode(42, 0).expect("encode fft row");
        assert_eq!(raw.len(), OHFT_HEADER_BYTES + 32 + 308);
        let mut cur = Cursor::new(raw);
        let (seq, flags, dec) = TelemetryFrame::read_from(&mut cur).expect("decode fft row");
        assert_eq!(seq, 42);
        assert_eq!(flags, 0);
        assert_eq!(dec, frame);
    }

    #[test]
    fn telemetry_constellation_tag_meter_hello_roundtrip() {
        let frames = [
            TelemetryFrame::ClientHello(ClientHello {
                requested_fps: 144,
                subscribe_mask: subscribe_mask::ALL,
            }),
            TelemetryFrame::Constellation(ConstellationFrame {
                ts_us: 99_001,
                gear_idx: GearId::G4 as u8,
                rv: 0,
                carrier_hz: 1500.0,
                snr_db: 18.5,
                evm_db: -26.5,
                pts: vec![
                    (f32_to_q12(0.707), f32_to_q12(-0.707)),
                    (f32_to_q12(-1.25), f32_to_q12(0.5)),
                ],
            }),
            TelemetryFrame::WaterfallTag(WaterfallTag {
                t_start_us: 1000,
                t_end_us: 4500,
                carrier_hz: 1150.0,
                bw_hz: 450.0,
                snr_db: 14.2,
                gear_idx: GearId::N2 as u8,
                tag_flags: tag_flags::BEACON | tag_flags::CRC_OK | tag_flags::NARROW,
                callsign: "NT7S-7".to_owned(),
                label: "CN85kc 📻".to_owned(),
            }),
            TelemetryFrame::AudioMeter(AudioMeter {
                ts_us: 55_555,
                rx_rms_dbfs: -38.0,
                rx_peak_dbfs: -12.0,
                tx_rms_dbfs: -120.0,
                tx_peak_dbfs: -120.0,
                state_flags: state_flags::NARROW_ONLY,
            }),
        ];

        let mut buf = Vec::new();
        for (idx, f) in frames.iter().enumerate() {
            f.write_to(&mut buf, idx as u32 + 1, 0).expect("write");
        }
        let mut cur = Cursor::new(buf);
        for (idx, expected) in frames.iter().enumerate() {
            let (seq, _, got) = TelemetryFrame::read_from(&mut cur).expect("read");
            assert_eq!(seq, idx as u32 + 1);
            assert_eq!(&got, expected);
        }
    }

    #[test]
    fn telemetry_rejects_bad_magic_version_and_oversize() {
        let mut bad = TelemetryFrame::AudioMeter(AudioMeter {
            ts_us: 1,
            rx_rms_dbfs: -50.0,
            rx_peak_dbfs: -40.0,
            tx_rms_dbfs: -120.0,
            tx_peak_dbfs: -120.0,
            state_flags: 0,
        })
        .encode(1, 0)
        .unwrap();

        let mut bad_magic = bad.clone();
        bad_magic[0] = b'X';
        assert!(matches!(
            TelemetryFrame::read_from(&mut Cursor::new(bad_magic)),
            Err(TelemetryError::InvalidMagic(_))
        ));

        let mut bad_ver = bad.clone();
        bad_ver[4] = 99;
        assert!(matches!(
            TelemetryFrame::read_from(&mut Cursor::new(bad_ver)),
            Err(TelemetryError::UnsupportedVersion(99))
        ));

        // Oversized payload_len
        bad[12..16].copy_from_slice(&(100_000u32).to_le_bytes());
        assert!(matches!(
            TelemetryFrame::read_from(&mut Cursor::new(bad)),
            Err(TelemetryError::PayloadTooLarge(100_000))
        ));
    }

    #[test]
    fn control_cmd_matches_phase3_json_shape() {
        let cmd = ControlCmd::Connect {
            peer: "NT7S-2".into(),
            gear: Some("G4".into()),
            carrier_hz: Some(1500.0),
        };
        let js = serde_json::to_string(&cmd).unwrap();
        assert!(js.contains(r#""cmd":"CONNECT""#));
        assert!(js.contains(r#""peer":"NT7S-2""#));
        let back: ControlCmd = serde_json::from_str(&js).unwrap();
        assert_eq!(back, cmd);

        let cal = ControlCmd::CalibrateTx {
            mode: CalibrateMode::BurstG4,
            duration_sec: Some(15.0),
            gain: Some(0.45),
        };
        let cal_js = serde_json::to_string(&cal).unwrap();
        assert_eq!(serde_json::from_str::<ControlCmd>(&cal_js).unwrap(), cal);

        let set_gain = ControlCmd::SetTxGain { gain: 0.42 };
        let gain_js = serde_json::to_string(&set_gain).unwrap();
        assert!(gain_js.contains(r#""cmd":"SET_TX_GAIN""#));
        assert_eq!(serde_json::from_str::<ControlCmd>(&gain_js).unwrap(), set_gain);

        let cancel_bcn = ControlCmd::TxCancel {
            seq: Some(3),
            kind: Some("BEACON".into()),
        };
        let cancel_js = serde_json::to_string(&cancel_bcn).unwrap();
        assert!(cancel_js.contains(r#""cmd":"TX_CANCEL""#));
        assert!(cancel_js.contains(r#""kind":"BEACON""#));
        assert_eq!(serde_json::from_str::<ControlCmd>(&cancel_js).unwrap(), cancel_bcn);

        let ab = ControlCmd::Abort;
        let ab_js = serde_json::to_string(&ab).unwrap();
        assert!(ab_js.contains(r#""cmd":"ABORT""#));
        assert_eq!(serde_json::from_str::<ControlCmd>(&ab_js).unwrap(), ab);

        let cwid = ControlCmd::SetCwId { enabled: true };
        let cwid_js = serde_json::to_string(&cwid).unwrap();
        assert!(cwid_js.contains(r#""cmd":"SET_CW_ID""#));
        assert_eq!(serde_json::from_str::<ControlCmd>(&cwid_js).unwrap(), cwid);

        let id_now = ControlCmd::IdNow {
            text: String::new(),
            cw: true,
        };
        let id_js = serde_json::to_string(&id_now).unwrap();
        assert!(id_js.contains(r#""cmd":"ID_NOW""#));
        assert!(id_js.contains(r#""cw":true"#));
        assert_eq!(serde_json::from_str::<ControlCmd>(&id_js).unwrap(), id_now);
    }

    #[test]
    fn ready_handshake_roundtrip() {
        let h = ReadyHandshake {
            api_port: 7350,
            telemetry_port: 7351,
            winlink_ctrl_port: Some(8300),
            winlink_data_port: Some(8301),
            pid: 4242,
            version: "0.4.0-alpha.1".into(),
        };
        let line = h.format_line().unwrap();
        assert!(line.starts_with(READY_PREFIX));
        let parsed = ReadyHandshake::parse_line(&line).unwrap().unwrap();
        assert_eq!(parsed, h);
    }

    #[test]
    fn real_daemon_link_status_and_state_events_deserialize() {
        let state_js = r#"{"event":"STATE","state":"IDLE","peer":null}"#;
        let ev_s: ServerEvent = serde_json::from_str(state_js).expect("parse STATE");
        assert!(matches!(ev_s, ServerEvent::State { ref state, peer: None } if state == "IDLE"));

        let ls_js = r#"{"event":"LINK_STATUS","callsign":"NT7S-2","state":"IDLE","peer":null,"session_id":0,"last_disconnect_reason":"peer_disconnect","tx_gear":"G4","tx_bps":5400,"narrow_only":false,"narrow_locked":false,"unattended":false,"regulatory_blocks":0,"channel_busy":false,"ignore_busy":false,"session_carrier_hz":1500.0,"narrow_slots_hz":[600.0,1150.0,1700.0,2250.0],"monitor_dgrams":true,"dial_freq_hz":14115000.0,"rx_snr_db":25.24,"rx_evm_db":-20.8,"tx_check":{"state":"not_confirmed","reports":1,"best_evm_db":-19.5,"best_peer":"NT7S-1","best_gear":"G4","best_utc":"2026-12-07T06:11:41Z","hint":"test"},"rx_cfo_hz":-10.96,"hum_freq_hz":0.0,"delay_spread_ms":0.356,"doppler_coherence":1.0,"tx_queue_bytes":0,"pending_dgrams":0,"pending_beacons":0,"heard_count":1,"in_flight_seq":null,"in_flight_rv":null,"frames_tx":5,"frames_rx":6,"harq_repairs_tx":0,"harq_repairs_rx":0,"bytes_tx_app":26,"bytes_rx_app":4,"bytes_tx_wire":250,"stream_tx_acked":{"1":0},"stream_tx_queued":{"1":0},"stream_tx_unacked":{"1":0},"capabilities":["chat","file","qso"],"peer_capabilities":[],"beacon_enabled":false,"beacon_grid":"CN85ab","beacon_interval_sec":0.0,"id_count":3,"id_due_in_sec":540.0}"#;
        let ev_ls: ServerEvent = serde_json::from_str(ls_js).expect("parse real LINK_STATUS");
        match ev_ls {
            ServerEvent::LinkStatus(st) => {
                assert_eq!(st.callsign, "NT7S-2");
                assert_eq!(st.state, "IDLE");
                assert_eq!(st.peer, None);
                assert_eq!(st.last_disconnect_reason.as_deref(), Some("peer_disconnect"));
            }
            other => panic!("expected LinkStatus, got {other:?}"),
        }
        let bcn_js = r#"{"event":"BEACON_RX","src":"NT7S","dst":"BEACON","ftype":"BEACON","gear":"G1","mode":"OHF2800","carrier_hz":1500.0,"snr_db":24.98,"evm_db":-20.92,"tx_grid":"CN84kb","tx_pwr_dbm":40,"caps":64,"caps_names":["WIDE"],"beacon_seq":1}"#;
        let ev_b: ServerEvent = serde_json::from_str(bcn_js).expect("parse real BEACON_RX");
        match ev_b {
            ServerEvent::BeaconRx { src, grid, pwr_dbm, beacon_seq, .. } => {
                assert_eq!(src, "NT7S");
                assert_eq!(grid, "CN84kb");
                assert_eq!(pwr_dbm, Some(40));
                assert_eq!(beacon_seq, 1);
            }
            other => panic!("expected BeaconRx, got {other:?}"),
        }

        let ack_js = r#"{"event":"DGRAM_ACK","src":"NT7S-1","ack_seq":55,"ok":true,"snr_db":18.5,"evm_db":-24.0,"rec_gear":"G4"}"#;
        let ev_a: ServerEvent = serde_json::from_str(ack_js).expect("parse real DGRAM_ACK");
        assert!(matches!(ev_a, ServerEvent::DgramAck { seq: 55, .. }));

        // Python ohf-daemon FILE_RX progress uses `received` / `total`; Rust ohf-modemd uses `bytes_rx` / `size`.
        let py_file_prog = r#"{"event":"FILE_RX","phase":"progress","name":"card.png","received":6144,"total":14848,"pct":41.4,"snr_db":17.5}"#;
        let ev_fp: ServerEvent = serde_json::from_str(py_file_prog).expect("parse Python FILE_RX progress");
        assert!(matches!(
            ev_fp,
            ServerEvent::FileRx {
                bytes_rx: Some(6144),
                size: Some(14848),
                ..
            }
        ));
        let rs_file_prog = r#"{"event":"FILE_RX","phase":"progress","name":"card.png","bytes_rx":9216,"size":14848,"pct":62.1,"snr_db":18.0}"#;
        let ev_fr: ServerEvent = serde_json::from_str(rs_file_prog).expect("parse Rust FILE_RX progress");
        assert!(matches!(
            ev_fr,
            ServerEvent::FileRx {
                bytes_rx: Some(9216),
                size: Some(14848),
                ..
            }
        ));
    }

    #[test]
    fn golden_vectors_file_loads_and_matches_schema() {
        let path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../test_vectors/golden_l1_l2_v2.json"
        );
        let raw = std::fs::read_to_string(path).expect("read golden_l1_l2_v2.json");
        let v: serde_json::Value = serde_json::from_str(&raw).expect("parse json");
        assert_eq!(v["l1_wire_version"], 2);
        assert_eq!(v["l1_header_bytes"], 18);
        assert_eq!(v["l2_magic_ver"], 0x32);
        assert_eq!(v["l2_header_bytes"], 24);
        assert_eq!(v["bursts"].as_object().unwrap().len(), 22);
        assert_eq!(v["l2_frames"].as_object().unwrap().len(), 9);
    }

    #[test]
    fn ohfd_power_table_quantization_watts_and_control_cmds() {
        assert_eq!(quantize_ohfd_power_dbm(50), 50);
        assert_eq!(quantize_ohfd_power_dbm(49), 50);
        assert_eq!(quantize_ohfd_power_dbm(38), 37);
        assert_eq!(quantize_ohfd_power_dbm(-30), -30);
        assert_eq!(quantize_ohfd_power_dbm(60), 60);

        assert_eq!(format_ohfd_power_dbm(60), "60 dBm (1 kW)");
        assert_eq!(format_ohfd_power_dbm(50), "50 dBm (100 W)");
        assert_eq!(format_ohfd_power_dbm(47), "47 dBm (50 W)");
        assert_eq!(format_ohfd_power_dbm(40), "40 dBm (10 W)");
        assert_eq!(format_ohfd_power_dbm(37), "37 dBm (5 W)");
        assert_eq!(format_ohfd_power_dbm(33), "33 dBm (2 W)");
        assert_eq!(format_ohfd_power_dbm(30), "30 dBm (1 W)");
        assert_eq!(format_ohfd_power_dbm(27), "27 dBm (500 mW)");
        assert_eq!(format_ohfd_power_dbm(0), "0 dBm (1 mW)");
        assert_eq!(format_ohfd_power_dbm(-30), "-30 dBm (1 µW)");
        assert_eq!(format_power_watts(2.5), "2.5 W");
        assert_eq!(format_ohfd_drive_db(0.0), "0 dB");
        assert_eq!(format_ohfd_drive_db(-0.0), "0 dB");
        assert_eq!(format_ohfd_drive_db(10.0), "-10 dB");
        assert_eq!(format_ohfd_drive_db(6.5), "-6.5 dB");
        assert_eq!(format_ohfd_drive_db(0.4), "-0.4 dB");

        let tx_json = serde_json::to_value(ControlCmd::OhfdTx {
            tier: "OHFD30".into(),
            callsign: Some("NT7S".into()),
            ssid: 0,
            grid: Some("CN85".into()),
            power_dbm: Some(37),
            seq: None,
            schema: 0,
            payload: serde_json::json!({"kind": "beacon"}),
            offset_hz: None,
            tx_backoff_db: Some(10.0),
        })
        .unwrap();
        assert_eq!(tx_json["cmd"], "OHFD_TX");
        assert_eq!(tx_json["tx_backoff_db"], 10.0);
        assert_eq!(tx_json["power_dbm"], 37);

        let abort_json = serde_json::to_value(ControlCmd::OhfdAbort).unwrap();
        assert_eq!(abort_json["cmd"], "OHFD_ABORT");
    }
}
