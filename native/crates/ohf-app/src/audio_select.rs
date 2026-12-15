//! Resolving saved audio device settings to a picker entry.
//!
//! Settings store the stable `"<name>, <host API>"` form (the daemon's device `id`).
//! Older settings may hold a PortAudio index such as `"66"`; those are mapped to the
//! matching device here so the user always sees the device's name.

use ohf_proto::AudioDeviceInfo;

/// What the picker should show for a saved `audio_in` / `audio_out` value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AudioSelection {
    /// Empty setting: the system default device.
    Default,
    /// Matches a listed device. `id` is what to store; `label` is what to show.
    Found { id: String, label: String },
    /// Not in the current list. `text` is the saved value marked "(not found)".
    Missing { text: String },
}

pub fn is_numeric(value: &str) -> bool {
    let v = value.trim();
    !v.is_empty() && v.chars().all(|c| c.is_ascii_digit())
}

fn hostapi_of(d: &AudioDeviceInfo) -> &str {
    d.hostapi.as_deref().unwrap_or("").trim()
}

fn candidate_id(d: &AudioDeviceInfo) -> String {
    let api = hostapi_of(d);
    let name = if d.name.trim().is_empty() { "" } else { d.name.as_str() };
    if !api.is_empty() && name.trim() != api {
        format!("{name}, {api}")
    } else {
        name.trim().to_string()
    }
}

fn candidate_is_unique(d: &AudioDeviceInfo, devices: &[AudioDeviceInfo]) -> bool {
    let cand = candidate_id(d);
    !cand.is_empty() && devices.iter().filter(|other| candidate_id(other) == cand).count() == 1
}

/// The stable value to store for a device: its `id` when the daemon made it stable,
/// otherwise `"<name>, <host API>"` built from the reported fields.
pub fn stable_id(d: &AudioDeviceInfo) -> String {
    if !is_numeric(&d.id) && !d.id.trim().is_empty() {
        return d.id.clone();
    }
    candidate_id(d)
}

/// Stable value to store for `d` within `devices`: preserves the numeric PortAudio index
/// when two devices in the same direction share both `name` and `hostapi`.
pub fn stable_id_in(d: &AudioDeviceInfo, devices: &[AudioDeviceInfo]) -> String {
    if !is_numeric(&d.id) && !d.id.trim().is_empty() {
        return d.id.clone();
    }
    if candidate_is_unique(d, devices) {
        candidate_id(d)
    } else if !d.id.trim().is_empty() {
        d.id.trim().to_string()
    } else if let Some(idx) = d.index {
        idx.to_string()
    } else {
        candidate_id(d)
    }
}

/// Human-readable picker text: device name and host API.
pub fn device_label(d: &AudioDeviceInfo) -> String {
    let api = hostapi_of(d);
    if api.is_empty() {
        d.name.trim().to_string()
    } else {
        format!("{} — {}", d.name.trim(), api)
    }
}

/// Human-readable picker text, disambiguated with `(#index)` (PortAudio/ALSA) or
/// `[<pipewire node>]` when two devices share `(name, hostapi)`.
pub fn device_label_in(d: &AudioDeviceInfo, devices: &[AudioDeviceInfo]) -> String {
    let base = device_label(d);
    if !candidate_is_unique(d, devices) {
        if let Some(idx) = d.index {
            return format!("{base} (#{idx})");
        }
        if let Some(pw_node) = d.id.strip_prefix("pipewire:") {
            return format!("{base} [{pw_node}]");
        }
    }
    base
}

fn find_device<'a>(saved: &str, devices: &'a [AudioDeviceInfo]) -> Option<&'a AudioDeviceInfo> {
    let v = saved.trim();
    if v.is_empty() {
        return None;
    }
    if let Some(d) = devices.iter().find(|d| d.id == saved || d.id.trim() == v) {
        return Some(d);
    }
    if is_numeric(v) {
        let idx: u32 = v.parse().ok()?;
        return devices.iter().find(|d| d.index == Some(idx));
    }
    if let Some(d) = devices.iter().find(|d| {
        let sid = stable_id_in(d, devices);
        sid == saved || sid.trim() == v
    }) {
        return Some(d);
    }
    // Bare name (substring configs from older docs): only if exactly one device has it.
    let mut same_name = devices.iter().filter(|d| d.name.trim() == v);
    match (same_name.next(), same_name.next()) {
        (Some(d), None) => Some(d),
        _ => None,
    }
}

/// Devices whose `"<name>, <host API>"` contains every whitespace-separated word of `query`,
/// ignoring case. This mirrors python-sounddevice's own string matching, which is what the
/// daemon uses to open a device from a typed name.
pub fn substring_matches<'a>(query: &str, devices: &'a [AudioDeviceInfo]) -> Vec<&'a AudioDeviceInfo> {
    let words: Vec<String> = query.split_whitespace().map(|w| w.to_lowercase()).collect();
    if words.is_empty() {
        return Vec::new();
    }
    devices
        .iter()
        .filter(|d| {
            let hay = format!("{}, {}", d.name, hostapi_of(d)).to_lowercase();
            words.iter().all(|w| hay.contains(w.as_str()))
        })
        .collect()
}

pub fn resolve_audio_selection(saved: &str, devices: &[AudioDeviceInfo]) -> AudioSelection {
    let v = saved.trim();
    if v.is_empty() {
        return AudioSelection::Default;
    }
    if let Some(d) = find_device(saved, devices) {
        return AudioSelection::Found {
            id: stable_id_in(d, devices),
            label: device_label_in(d, devices),
        };
    }
    if !is_numeric(v) {
        // Typed name or substring (e.g. "USB Audio CODEC" on Linux ALSA, where the "(hw:2,0)" part of
        // the full name changes on replug/reboot). Keep what the user typed as the stored value.
        let hits = substring_matches(v, devices);
        match hits.len() {
            1 => {
                return AudioSelection::Found {
                    id: v.to_string(),
                    label: format!("{} (matches \"{v}\")", device_label_in(hits[0], devices)),
                }
            }
            n if n > 1 => {
                return AudioSelection::Missing {
                    text: format!("\"{v}\" matches {n} devices; be more specific"),
                }
            }
            _ => {}
        }
    }
    let text = if is_numeric(v) {
        format!("Device #{v} (not found)")
    } else {
        format!("{v} (not found)")
    };
    AudioSelection::Missing { text }
}

/// One-line hint shown under the picker when the saved value doesn't resolve to a device.
/// A typed name that matches several devices needs a more specific name; it is not "missing".
pub fn missing_hint(saved: &str, devices: &[AudioDeviceInfo]) -> &'static str {
    let v = saved.trim();
    if !v.is_empty() && !is_numeric(v) && find_device(saved, devices).is_none() && substring_matches(v, devices).len() > 1 {
        "Add more of the name so only one device matches, or pick one above."
    } else {
        "Not in the device list. Pick one above, fix the name, or click Refresh Devices."
    }
}

/// Text for the closed picker.
pub fn audio_selection_text(saved: &str, devices: &[AudioDeviceInfo]) -> String {
    match resolve_audio_selection(saved, devices) {
        AudioSelection::Default => "Default device".to_string(),
        AudioSelection::Found { label, .. } => label,
        AudioSelection::Missing { text } => text,
    }
}

/// If `saved` is an old numeric index (or other alias) of a listed device, return its
/// stable id. `None` when nothing should change (already stable, default, or not found).
pub fn migrate_audio_setting(saved: &str, devices: &[AudioDeviceInfo]) -> Option<String> {
    match resolve_audio_selection(saved, devices) {
        AudioSelection::Found { id, .. } if id != saved.trim() && !is_numeric(&id) => Some(id),
        _ => None,
    }
}

/// True if `audio_in` or `audio_out` holds an old PortAudio index (e.g. `"66"`) that should be
/// resolved to a device name before the daemon opens audio.
pub fn has_legacy_numeric_audio(audio_in: &str, audio_out: &str) -> bool {
    is_numeric(audio_in) || is_numeric(audio_out)
}

/// Resolve old numeric `audio_in` / `audio_out` values against probed device lists, in place.
/// Returns true if anything changed (the caller saves the config).
pub fn migrate_legacy_audio(
    audio_in: &mut String,
    audio_out: &mut String,
    inputs: &[AudioDeviceInfo],
    outputs: &[AudioDeviceInfo],
) -> bool {
    let mut changed = false;
    if is_numeric(audio_in) {
        if let Some(id) = migrate_audio_setting(audio_in, inputs) {
            *audio_in = id;
            changed = true;
        }
    }
    if is_numeric(audio_out) {
        if let Some(id) = migrate_audio_setting(audio_out, outputs) {
            *audio_out = id;
            changed = true;
        }
    }
    changed
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dev(index: u32, name: &str, api: &str) -> AudioDeviceInfo {
        AudioDeviceInfo {
            id: format!("{name}, {api}"),
            name: name.into(),
            is_default: false,
            sample_rates: vec![48000],
            hostapi: Some(api.into()),
            index: Some(index),
        }
    }

    fn dax_devices() -> Vec<AudioDeviceInfo> {
        vec![
            dev(13, "DAX Audio RX 1 (FlexRadio DAX)", "MME"),
            dev(30, "DAX Audio RX 1 (FlexRadio DAX)", "Windows DirectSound"),
            dev(66, "DAX Audio RX 1 (FlexRadio DAX)", "Windows WASAPI"),
            dev(67, "DAX Audio TX (FlexRadio DAX)", "Windows WASAPI"),
        ]
    }

    #[test]
    fn legacy_numeric_setting_maps_to_name_and_host_api() {
        let devs = dax_devices();
        assert_eq!(
            migrate_audio_setting("66", &devs).as_deref(),
            Some("DAX Audio RX 1 (FlexRadio DAX), Windows WASAPI")
        );
        assert_eq!(
            audio_selection_text("66", &devs),
            "DAX Audio RX 1 (FlexRadio DAX) — Windows WASAPI"
        );
    }

    #[test]
    fn legacy_numbers_are_resolved_before_launch_and_names_are_left_alone() {
        let ins = dax_devices();
        let outs = vec![dev(47, "DAX Audio TX (FlexRadio DAX)", "Windows DirectSound")];
        assert!(has_legacy_numeric_audio("66", "DAX Audio TX (FlexRadio DAX), MME"));
        assert!(has_legacy_numeric_audio("", "47"));
        assert!(!has_legacy_numeric_audio("DAX Audio RX 1 (FlexRadio DAX), MME", ""));
        let (mut a_in, mut a_out) = ("66".to_string(), "47".to_string());
        assert!(migrate_legacy_audio(&mut a_in, &mut a_out, &ins, &outs));
        assert_eq!(a_in, "DAX Audio RX 1 (FlexRadio DAX), Windows WASAPI");
        assert_eq!(a_out, "DAX Audio TX (FlexRadio DAX), Windows DirectSound");
        // Already names: nothing to do. Unknown index: left as is (the daemon reports it).
        assert!(!migrate_legacy_audio(&mut a_in, &mut a_out, &ins, &outs));
        let (mut u_in, mut u_out) = ("99".to_string(), String::new());
        assert!(!migrate_legacy_audio(&mut u_in, &mut u_out, &ins, &outs));
        assert_eq!(u_in, "99");
    }

    #[test]
    fn stable_setting_is_left_alone_and_shown_as_text() {
        let devs = dax_devices();
        let saved = "DAX Audio RX 1 (FlexRadio DAX), MME";
        assert_eq!(migrate_audio_setting(saved, &devs), None);
        assert_eq!(audio_selection_text(saved, &devs), "DAX Audio RX 1 (FlexRadio DAX) — MME");
    }

    #[test]
    fn old_daemon_listing_with_numeric_ids_still_yields_stable_id() {
        // A daemon from before fix2: id is the index, but name/hostapi/index are present.
        let mut devs = dax_devices();
        for d in &mut devs {
            d.id = d.index.unwrap().to_string();
        }
        assert_eq!(
            migrate_audio_setting("67", &devs).as_deref(),
            Some("DAX Audio TX (FlexRadio DAX), Windows WASAPI")
        );
    }

    #[test]
    fn missing_device_is_marked_not_found_without_bare_number() {
        let devs = dax_devices();
        assert_eq!(audio_selection_text("99", &devs), "Device #99 (not found)");
        assert_eq!(
            audio_selection_text("Old USB Codec, MME", &devs),
            "Old USB Codec, MME (not found)"
        );
        assert_eq!(migrate_audio_setting("99", &devs), None);
        assert_eq!(audio_selection_text("", &devs), "Default device");
    }

    #[test]
    fn duplicate_usb_codecs_preserve_distinct_indices_and_labels() {
        let devs = vec![
            AudioDeviceInfo {
                id: "5".into(),
                name: "Microphone (USB Audio CODEC)".into(),
                is_default: false,
                sample_rates: vec![48000],
                hostapi: Some("MME".into()),
                index: Some(5),
            },
            AudioDeviceInfo {
                id: "12".into(),
                name: "Microphone (USB Audio CODEC)".into(),
                is_default: false,
                sample_rates: vec![48000],
                hostapi: Some("MME".into()),
                index: Some(12),
            },
        ];
        assert_eq!(stable_id_in(&devs[0], &devs), "5");
        assert_eq!(stable_id_in(&devs[1], &devs), "12");
        assert_eq!(migrate_audio_setting("5", &devs), None);
        assert_eq!(
            resolve_audio_selection("12", &devs),
            AudioSelection::Found {
                id: "12".into(),
                label: "Microphone (USB Audio CODEC) — MME (#12)".into(),
            }
        );
    }

    #[test]
    fn mme_trailing_space_in_truncated_name_is_preserved() {
        let d = AudioDeviceInfo {
            id: "10".into(),
            name: "DAX Audio RX 1 (FlexRadio DAX  ".into(),
            is_default: false,
            sample_rates: vec![48000],
            hostapi: Some("MME".into()),
            index: Some(10),
        };
        let devs = vec![d];
        assert_eq!(
            migrate_audio_setting("10", &devs).as_deref(),
            Some("DAX Audio RX 1 (FlexRadio DAX  , MME")
        );
    }
}

#[cfg(test)]
mod save_tests {
    use std::path::Path;

    use super::*;
    use crate::config::ClientConfig;

    fn dev(index: u32, name: &str, api: &str) -> AudioDeviceInfo {
        AudioDeviceInfo {
            id: format!("{name}, {api}"),
            name: name.into(),
            is_default: false,
            sample_rates: vec![48000],
            hostapi: Some(api.into()),
            index: Some(index),
        }
    }

    /// What the GUI does on save: migrate against the listed devices, then write client.toml.
    fn save_like_gui(cfg: &mut ClientConfig, inputs: &[AudioDeviceInfo], outputs: &[AudioDeviceInfo], path: &Path) {
        if let Some(id) = migrate_audio_setting(&cfg.audio_in, inputs) {
            cfg.audio_in = id;
        }
        if let Some(id) = migrate_audio_setting(&cfg.audio_out, outputs) {
            cfg.audio_out = id;
        }
        std::fs::write(path, toml::to_string_pretty(cfg).unwrap()).unwrap();
    }

    #[test]
    fn gui_save_round_trip_writes_device_names_not_indices() {
        let inputs = vec![
            dev(13, "DAX Audio RX 1 (FlexRadio DAX A", "MME"),
            dev(66, "DAX Audio RX 1 (FlexRadio DAX Audio)", "Windows WASAPI"),
        ];
        let outputs = vec![
            dev(47, "DAX Audio TX (FlexRadio DAX Audio)", "Windows DirectSound"),
            dev(67, "DAX Audio TX (FlexRadio DAX Audio)", "Windows WASAPI"),
        ];
        let dir = std::env::temp_dir().join(format!("ohf-audio-save-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("client.toml");

        // Legacy numeric config as Andrew had after fix2.
        let mut cfg: ClientConfig = toml::from_str("audio_in = \"66\"\naudio_out = \"47\"\n").unwrap();
        save_like_gui(&mut cfg, &inputs, &outputs, &path);
        let raw = std::fs::read_to_string(&path).unwrap();
        assert!(raw.contains("audio_in = \"DAX Audio RX 1 (FlexRadio DAX Audio), Windows WASAPI\""), "{raw}");
        assert!(raw.contains("audio_out = \"DAX Audio TX (FlexRadio DAX Audio), Windows DirectSound\""), "{raw}");
        assert!(!raw.contains("audio_in = \"66\""), "{raw}");

        // Picking from the list stores the stable id directly.
        let mut cfg = ClientConfig {
            audio_in: stable_id(&inputs[0]),
            audio_out: stable_id(&outputs[1]),
            ..Default::default()
        };
        save_like_gui(&mut cfg, &inputs, &outputs, &path);
        let back: ClientConfig = toml::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(back.audio_in, "DAX Audio RX 1 (FlexRadio DAX A, MME");
        assert_eq!(back.audio_out, "DAX Audio TX (FlexRadio DAX Audio), Windows WASAPI");
        assert_eq!(audio_selection_text(&back.audio_in, &inputs), "DAX Audio RX 1 (FlexRadio DAX A — MME");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn linux_alsa_substring_setting_is_found_and_kept_as_typed() {
        let devs = vec![
            dev(2, "USB Audio CODEC: Audio (hw:2,0)", "ALSA"),
            dev(3, "HDA Intel PCH: ALC892 Analog (hw:0,0)", "ALSA"),
        ];
        match resolve_audio_selection("USB Audio CODEC", &devs) {
            AudioSelection::Found { id, label } => {
                assert_eq!(id, "USB Audio CODEC");
                assert!(label.starts_with("USB Audio CODEC: Audio (hw:2,0) — ALSA"), "{label}");
            }
            other => panic!("expected Found, got {other:?}"),
        }
        // Case-insensitive, all words must match (python-sounddevice semantics).
        assert!(matches!(resolve_audio_selection("usb codec", &devs), AudioSelection::Found { .. }));
        // Never rewritten to the full name, whose (hw:N,M) part changes on replug.
        assert_eq!(migrate_audio_setting("USB Audio CODEC", &devs), None);
    }

    #[test]
    fn ambiguous_substring_is_flagged() {
        let devs = vec![dev(2, "USB Audio CODEC: Audio (hw:2,0)", "ALSA"), dev(4, "USB Audio CODEC: Audio (hw:3,0)", "ALSA")];
        match resolve_audio_selection("USB Audio CODEC", &devs) {
            AudioSelection::Missing { text } => assert!(text.contains("matches 2 devices"), "{text}"),
            other => panic!("expected Missing, got {other:?}"),
        }
    }

    #[test]
    fn multi_match_hint_does_not_claim_the_device_is_missing() {
        let devs = vec![dev(2, "USB Audio CODEC: Audio (hw:2,0)", "ALSA"), dev(4, "USB Audio CODEC: Audio (hw:3,0)", "ALSA")];
        let multi = missing_hint("USB Audio CODEC", &devs);
        assert!(!multi.contains("Not in the device list"), "{multi}");
        assert!(multi.contains("more of the name"), "{multi}");
        // Truly missing names (and stale numeric ids) keep the "not in the list" hint.
        assert!(missing_hint("Nonexistent Radio", &devs).starts_with("Not in the device list"));
        assert!(missing_hint("7", &devs).starts_with("Not in the device list"));
    }

    #[test]
    fn pipewire_renamed_and_duplicate_nodes_resolve_and_disambiguate_cleanly() {
        let renamed = vec![
            AudioDeviceInfo {
                id: "FTdx10, PipeWire".into(),
                name: "FTdx10".into(),
                is_default: true,
                sample_rates: vec![48000],
                hostapi: Some("PipeWire".into()),
                index: None,
            },
            AudioDeviceInfo {
                id: "SignaLink, PipeWire".into(),
                name: "SignaLink".into(),
                is_default: false,
                sample_rates: vec![48000],
                hostapi: Some("PipeWire".into()),
                index: None,
            },
        ];
        assert_eq!(
            resolve_audio_selection("FTdx10, PipeWire", &renamed),
            AudioSelection::Found {
                id: "FTdx10, PipeWire".into(),
                label: "FTdx10 — PipeWire".into(),
            }
        );
        // Typing a WirePlumber friendly name matches uniquely and preserves what was typed.
        match resolve_audio_selection("signalink", &renamed) {
            AudioSelection::Found { id, label } => {
                assert_eq!(id, "signalink");
                assert!(label.starts_with("SignaLink — PipeWire"), "{label}");
            }
            other => panic!("expected Found, got {other:?}"),
        }

        // Duplicate un-renamed USB codecs under PipeWire use distinct `pipewire:<node>` IDs
        // and show the node name in brackets for disambiguation.
        let dupes = vec![
            AudioDeviceInfo {
                id: "pipewire:alsa_output.usb-CODEC-00.analog-stereo".into(),
                name: "USB Audio CODEC".into(),
                is_default: false,
                sample_rates: vec![48000],
                hostapi: Some("PipeWire".into()),
                index: None,
            },
            AudioDeviceInfo {
                id: "pipewire:alsa_output.usb-CODEC-00.analog-stereo.2".into(),
                name: "USB Audio CODEC".into(),
                is_default: false,
                sample_rates: vec![48000],
                hostapi: Some("PipeWire".into()),
                index: None,
            },
        ];
        assert_eq!(
            stable_id_in(&dupes[1], &dupes),
            "pipewire:alsa_output.usb-CODEC-00.analog-stereo.2"
        );
        assert_eq!(
            device_label_in(&dupes[1], &dupes),
            "USB Audio CODEC — PipeWire [alsa_output.usb-CODEC-00.analog-stereo.2]"
        );
        assert_eq!(
            resolve_audio_selection("pipewire:alsa_output.usb-CODEC-00.analog-stereo.2", &dupes),
            AudioSelection::Found {
                id: "pipewire:alsa_output.usb-CODEC-00.analog-stereo.2".into(),
                label: "USB Audio CODEC — PipeWire [alsa_output.usb-CODEC-00.analog-stereo.2]"
                    .into(),
            }
        );
    }
}
