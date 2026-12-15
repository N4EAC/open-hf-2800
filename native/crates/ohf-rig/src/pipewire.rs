//! Linux PipeWire / WirePlumber audio node discovery and ALSA `pipewire:NODE=...` routing.
//!
//! On Linux desktops running PipeWire, `cpal`'s ALSA backend only enumerates raw hardware PCMs
//! and a single virtual `"pipewire"` PCM that routes to the PipeWire default device. This module
//! queries PipeWire's live graph via `pw-dump` (with a `pactl -f json` fallback) to expose
//! individual PipeWire sinks and sources — including custom WirePlumber `node.description` names
//! — and formats safe ALSA `pipewire:NODE="<node.name>"` PCM strings for per-stream routing via
//! `alsa-lib`, with zero extra C shared-library dependencies.
//!
//! Parsing, ID generation, and selector resolution are pure Rust and compiled on all platforms so
//! the full unit test suite runs on Linux, macOS, and Windows.

use std::collections::BTreeMap;

use ohf_proto::{AudioDeviceInfo, AUDIO_FS_HZ};
use serde_json::Value as JsonValue;

use crate::audio::AudioError;

/// Host API label reported for PipeWire nodes in [`AudioDeviceInfo::hostapi`].
pub const PIPEWIRE_HOST_API: &str = "PipeWire";

/// Explicit PipeWire node ID prefix (`"pipewire:<node.name>"`).
pub const PIPEWIRE_ID_PREFIX: &str = "pipewire:";

/// Discovered PipeWire audio endpoint (sink, source, virtual source, or duplex node).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PipeWireNode {
    pub id: Option<u32>,
    pub node_name: String,
    pub description: String,
    pub is_input: bool,
    pub is_output: bool,
    pub is_default_input: bool,
    pub is_default_output: bool,
    pub sample_rate: u32,
}

/// Result of resolving an operator audio selector against live PipeWire nodes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PipeWireMatch {
    /// Resolved to one specific live PipeWire node.
    Node(PipeWireNode),
    /// The selector explicitly asked for PipeWire (e.g. `pipewire:<name>` or `..., PipeWire`)
    /// but no matching live node is currently present. Must fail rather than silently falling
    /// back to the system default speaker.
    ExplicitNotFound(String),
    /// The selector matched multiple PipeWire nodes ambiguously.
    Ambiguous(String),
    /// The selector is not a PipeWire target (let ALSA / cpal handle it).
    NotPipeWire,
}

fn non_empty_str(v: Option<&JsonValue>) -> Option<&str> {
    v.and_then(JsonValue::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

fn parse_rate_value(v: Option<&JsonValue>) -> Option<u32> {
    let val = v?;
    let rate = if let Some(n) = val.as_u64() {
        u32::try_from(n).ok()
    } else if let Some(s) = val.as_str() {
        let s = s.trim();
        let num = s.strip_prefix("1/").unwrap_or(s);
        num.parse::<u32>().ok()
    } else {
        None
    }?;
    (8_000..=384_000).contains(&rate).then_some(rate)
}

fn sort_nodes(nodes: &mut [PipeWireNode]) {
    nodes.sort_by(|a, b| {
        let a_def = a.is_default_input || a.is_default_output;
        let b_def = b.is_default_input || b.is_default_output;
        b_def
            .cmp(&a_def)
            .then_with(|| {
                a.description
                    .to_ascii_lowercase()
                    .cmp(&b.description.to_ascii_lowercase())
            })
            .then_with(|| a.node_name.cmp(&b.node_name))
    });
}

/// Parse the JSON array emitted by `pw-dump` (full dump or `pw-dump Node`).
pub fn parse_pw_dump_json(raw: &str) -> Result<Vec<PipeWireNode>, String> {
    let objs: Vec<JsonValue> =
        serde_json::from_str(raw).map_err(|e| format!("invalid pw-dump JSON: {e}"))?;

    let mut default_sink: Option<String> = None;
    let mut default_source: Option<String> = None;

    for obj in &objs {
        if obj.get("type").and_then(JsonValue::as_str) != Some("PipeWire:Interface:Metadata") {
            continue;
        }
        let meta_name = obj
            .get("props")
            .and_then(|p| p.get("metadata.name"))
            .and_then(JsonValue::as_str);
        if meta_name != Some("default") {
            continue;
        }
        let Some(entries) = obj.get("metadata").and_then(JsonValue::as_array) else {
            continue;
        };
        for entry in entries {
            let key = entry.get("key").and_then(JsonValue::as_str).unwrap_or("");
            let name = entry
                .get("value")
                .and_then(|v| {
                    if let Some(s) = v.get("name").and_then(JsonValue::as_str) {
                        Some(s)
                    } else {
                        v.as_str()
                    }
                })
                .map(str::trim)
                .filter(|s| !s.is_empty());
            match (key, name) {
                ("default.audio.sink", Some(n)) => default_sink = Some(n.to_owned()),
                ("default.audio.source", Some(n)) => default_source = Some(n.to_owned()),
                _ => {}
            }
        }
    }

    let mut nodes = Vec::new();
    for obj in &objs {
        if obj.get("type").and_then(JsonValue::as_str) != Some("PipeWire:Interface:Node") {
            continue;
        }
        let Some(props) = obj.get("info").and_then(|i| i.get("props")) else {
            continue;
        };
        let Some(media_class) = non_empty_str(props.get("media.class")) else {
            continue;
        };
        let is_input = matches!(
            media_class,
            "Audio/Source" | "Audio/Source/Virtual" | "Audio/Duplex"
        );
        let is_output = matches!(media_class, "Audio/Sink" | "Audio/Duplex");
        if !is_input && !is_output {
            continue;
        }
        let Some(node_name) = non_empty_str(props.get("node.name")) else {
            continue;
        };
        let description = non_empty_str(props.get("node.description"))
            .or_else(|| non_empty_str(props.get("node.nick")))
            .or_else(|| non_empty_str(props.get("device.description")))
            .unwrap_or(node_name)
            .to_owned();
        let sample_rate = parse_rate_value(props.get("audio.rate"))
            .or_else(|| parse_rate_value(props.get("node.rate")))
            .unwrap_or(AUDIO_FS_HZ);
        let id = obj
            .get("id")
            .and_then(JsonValue::as_u64)
            .and_then(|v| u32::try_from(v).ok());

        nodes.push(PipeWireNode {
            id,
            is_default_input: is_input && default_source.as_deref() == Some(node_name),
            is_default_output: is_output && default_sink.as_deref() == Some(node_name),
            node_name: node_name.to_owned(),
            description,
            is_input,
            is_output,
            sample_rate,
        });
    }

    sort_nodes(&mut nodes);
    Ok(nodes)
}

fn parse_pactl_rate(spec: Option<&str>) -> u32 {
    let Some(s) = spec else {
        return AUDIO_FS_HZ;
    };
    for tok in s.split_whitespace() {
        if let Some(hz) = tok.strip_suffix("Hz").or_else(|| tok.strip_suffix("hz")) {
            if let Ok(r) = hz.parse::<u32>() {
                if (8_000..=384_000).contains(&r) {
                    return r;
                }
            }
        }
    }
    AUDIO_FS_HZ
}

/// Fallback parser for `pactl -f json list sinks` + `pactl -f json list sources`.
pub fn parse_pactl_json(
    sinks_raw: &str,
    sources_raw: &str,
    default_sink: Option<&str>,
    default_source: Option<&str>,
) -> Result<Vec<PipeWireNode>, String> {
    let sinks: Vec<JsonValue> =
        serde_json::from_str(sinks_raw).map_err(|e| format!("invalid pactl sinks JSON: {e}"))?;
    let sources: Vec<JsonValue> = serde_json::from_str(sources_raw)
        .map_err(|e| format!("invalid pactl sources JSON: {e}"))?;

    let mut by_name: BTreeMap<String, PipeWireNode> = BTreeMap::new();

    for sink in &sinks {
        let Some(node_name) = non_empty_str(sink.get("name")) else {
            continue;
        };
        let description = non_empty_str(sink.get("description"))
            .unwrap_or(node_name)
            .to_owned();
        let sample_rate = parse_pactl_rate(non_empty_str(sink.get("sample_specification")));
        let id = sink
            .get("index")
            .and_then(JsonValue::as_u64)
            .and_then(|v| u32::try_from(v).ok());
        by_name.insert(
            node_name.to_owned(),
            PipeWireNode {
                id,
                node_name: node_name.to_owned(),
                description,
                is_input: false,
                is_output: true,
                is_default_input: false,
                is_default_output: default_sink.map(str::trim) == Some(node_name),
                sample_rate,
            },
        );
    }

    for src in &sources {
        let Some(node_name) = non_empty_str(src.get("name")) else {
            continue;
        };
        let is_monitor = node_name.ends_with(".monitor")
            || src
                .get("properties")
                .and_then(|p| p.get("device.class"))
                .and_then(JsonValue::as_str)
                == Some("monitor");
        if is_monitor {
            continue;
        }
        let description = non_empty_str(src.get("description"))
            .unwrap_or(node_name)
            .to_owned();
        let sample_rate = parse_pactl_rate(non_empty_str(src.get("sample_specification")));
        let id = src
            .get("index")
            .and_then(JsonValue::as_u64)
            .and_then(|v| u32::try_from(v).ok());
        let is_def = default_source.map(str::trim) == Some(node_name);
        if let Some(existing) = by_name.get_mut(node_name) {
            existing.is_input = true;
            existing.is_default_input = is_def;
        } else {
            by_name.insert(
                node_name.to_owned(),
                PipeWireNode {
                    id,
                    node_name: node_name.to_owned(),
                    description,
                    is_input: true,
                    is_output: false,
                    is_default_input: is_def,
                    is_default_output: false,
                    sample_rate,
                },
            );
        }
    }

    let mut nodes: Vec<PipeWireNode> = by_name.into_values().collect();
    sort_nodes(&mut nodes);
    Ok(nodes)
}

/// Convert PipeWire nodes into `(inputs, outputs)` [`AudioDeviceInfo`] lists.
///
/// When a node's `description` is unique within its direction (such as a custom WirePlumber
/// rename like `"FTdx10"` or `"SignaLink"`), its stable ID is `"<description>, PipeWire"` so
/// USB enumeration swaps (`.2` suffixes) across reboots still follow WirePlumber's port-pinned
/// description. When two nodes share an identical `description`, each gets an explicit
/// `"pipewire:<node.name>"` ID so both can be selected independently.
///
/// `index` is intentionally `None` so PipeWire object IDs never collide with legacy numeric
/// PortAudio / ALSA device indices in saved configs.
pub fn nodes_to_device_infos(
    nodes: &[PipeWireNode],
) -> (Vec<AudioDeviceInfo>, Vec<AudioDeviceInfo>) {
    let build_dir = |is_input: bool| -> Vec<AudioDeviceInfo> {
        let mut dir_nodes: Vec<&PipeWireNode> = nodes
            .iter()
            .filter(|n| if is_input { n.is_input } else { n.is_output })
            .collect();
        // Keep the direction's own default first, then case-insensitive description.
        dir_nodes.sort_by(|a, b| {
            let a_def = if is_input {
                a.is_default_input
            } else {
                a.is_default_output
            };
            let b_def = if is_input {
                b.is_default_input
            } else {
                b.is_default_output
            };
            b_def
                .cmp(&a_def)
                .then_with(|| {
                    a.description
                        .to_ascii_lowercase()
                        .cmp(&b.description.to_ascii_lowercase())
                })
                .then_with(|| a.node_name.cmp(&b.node_name))
        });

        let mut desc_counts: BTreeMap<String, usize> = BTreeMap::new();
        for n in &dir_nodes {
            *desc_counts
                .entry(n.description.to_ascii_lowercase())
                .or_insert(0) += 1;
        }

        dir_nodes
            .into_iter()
            .map(|n| {
                let unique_desc = desc_counts
                    .get(&n.description.to_ascii_lowercase())
                    .copied()
                    .unwrap_or(0)
                    == 1;
                let id = if unique_desc {
                    format!("{}, {}", n.description, PIPEWIRE_HOST_API)
                } else {
                    format!("{PIPEWIRE_ID_PREFIX}{}", n.node_name)
                };
                AudioDeviceInfo {
                    id,
                    name: n.description.clone(),
                    is_default: if is_input {
                        n.is_default_input
                    } else {
                        n.is_default_output
                    },
                    sample_rates: vec![n.sample_rate],
                    hostapi: Some(PIPEWIRE_HOST_API.to_owned()),
                    index: None,
                }
            })
            .collect()
    };

    (build_dir(true), build_dir(false))
}

/// Format an ALSA PCM name targeting a specific PipeWire node via `pipewire-alsa`:
/// `pipewire:NODE="<escaped node.name>"`.
pub fn format_alsa_pipewire_pcm(node_name: &str) -> Result<String, AudioError> {
    let trimmed = node_name.trim();
    if trimmed.is_empty() {
        return Err(AudioError::Config("empty PipeWire node name".into()));
    }
    if trimmed.chars().any(|c| c.is_control()) {
        return Err(AudioError::Config(format!(
            "invalid control character in PipeWire node name: {trimmed:?}"
        )));
    }
    let escaped = trimmed.replace('\\', "\\\\").replace('"', "\\\"");
    Ok(format!("pipewire:NODE=\"{escaped}\""))
}

fn strip_explicit_pipewire_prefix(query: &str) -> Option<&str> {
    let q = query.trim();
    let rest = if q.len() >= PIPEWIRE_ID_PREFIX.len()
        && q[..PIPEWIRE_ID_PREFIX.len()].eq_ignore_ascii_case(PIPEWIRE_ID_PREFIX)
    {
        &q[PIPEWIRE_ID_PREFIX.len()..]
    } else {
        return None;
    };
    let rest = rest.trim();
    let rest = if rest.len() >= 5 && rest[..5].eq_ignore_ascii_case("node=") {
        &rest[5..]
    } else {
        rest
    };
    let rest = rest.trim();
    let unquoted = if (rest.starts_with('"') && rest.ends_with('"') && rest.len() >= 2)
        || (rest.starts_with('\'') && rest.ends_with('\'') && rest.len() >= 2)
    {
        &rest[1..rest.len() - 1]
    } else {
        rest
    };
    Some(unquoted.trim())
}

fn strip_hostapi_suffix<'a>(query: &'a str, api: &str) -> Option<&'a str> {
    let q = query.trim();
    let (head, tail) = q.rsplit_once(", ")?;
    if tail.trim().eq_ignore_ascii_case(api) {
        Some(head.trim())
    } else {
        None
    }
}

fn is_alsa_only_selector(query: &str) -> bool {
    let q = query.trim();
    if q.is_empty() || q.chars().all(|c| c.is_ascii_digit()) {
        return true;
    }
    if strip_hostapi_suffix(q, "ALSA").is_some() {
        return true;
    }
    let low = q.to_ascii_lowercase();
    if matches!(
        low.as_str(),
        "default" | "pipewire" | "pulse" | "sysdefault" | "null"
    ) {
        return true;
    }
    const ALSA_PREFIXES: &[&str] = &[
        "hw:",
        "plughw:",
        "front:",
        "surround",
        "iec958:",
        "dmix:",
        "dsnoop:",
        "sysdefault:",
        "default:",
        "pulse:",
    ];
    ALSA_PREFIXES.iter().any(|p| low.starts_with(p))
}

/// True if `query` could target a PipeWire node (and therefore warrants querying `pw-dump`).
/// Empty strings, legacy numeric indices, explicit `", ALSA"` names, and ALSA PCM prefixes
/// return `false` so ALSA-only / headless systems incur zero subprocess overhead.
pub fn selector_may_be_pipewire(query: &str) -> bool {
    let q = query.trim();
    if q.is_empty() {
        return false;
    }
    if strip_explicit_pipewire_prefix(q).is_some()
        || strip_hostapi_suffix(q, PIPEWIRE_HOST_API).is_some()
    {
        return true;
    }
    !is_alsa_only_selector(q)
}

/// Resolve an operator selector against live PipeWire nodes for the requested direction.
pub fn resolve_pipewire_selector(
    query: &str,
    nodes: &[PipeWireNode],
    is_input: bool,
) -> PipeWireMatch {
    let q = query.trim();
    if q.is_empty() {
        return PipeWireMatch::NotPipeWire;
    }
    let dir_label = if is_input { "input" } else { "output" };
    let dir_nodes: Vec<&PipeWireNode> = nodes
        .iter()
        .filter(|n| if is_input { n.is_input } else { n.is_output })
        .collect();

    // 1. Explicit `pipewire:<node.name>` or `pipewire:NODE=<node.name>`
    if let Some(target) = strip_explicit_pipewire_prefix(q) {
        if target.is_empty() {
            return PipeWireMatch::ExplicitNotFound(format!(
                "empty PipeWire {dir_label} node name in '{q}'"
            ));
        }
        if let Some(n) = dir_nodes.iter().find(|n| n.node_name == target) {
            return PipeWireMatch::Node((*n).clone());
        }
        return PipeWireMatch::ExplicitNotFound(format!(
            "PipeWire {dir_label} node '{target}' not found (check radio power / USB connection)"
        ));
    }

    // 2. Explicit `"<description>, PipeWire"`
    if let Some(desc) = strip_hostapi_suffix(q, PIPEWIRE_HOST_API) {
        let exact: Vec<&PipeWireNode> = dir_nodes
            .iter()
            .copied()
            .filter(|n| n.description == desc)
            .collect();
        if exact.len() == 1 {
            return PipeWireMatch::Node(exact[0].clone());
        }
        if exact.len() > 1 {
            return PipeWireMatch::Ambiguous(format!(
                "PipeWire {dir_label} '{desc}' matches {} nodes; select by node name or rename uniquely in WirePlumber",
                exact.len()
            ));
        }
        let ci: Vec<&PipeWireNode> = dir_nodes
            .iter()
            .copied()
            .filter(|n| n.description.eq_ignore_ascii_case(desc) || n.node_name == desc)
            .collect();
        if ci.len() == 1 {
            return PipeWireMatch::Node(ci[0].clone());
        }
        if ci.len() > 1 {
            return PipeWireMatch::Ambiguous(format!(
                "PipeWire {dir_label} '{desc}' matches {} nodes; select by node name or rename uniquely in WirePlumber",
                ci.len()
            ));
        }
        return PipeWireMatch::ExplicitNotFound(format!(
            "PipeWire {dir_label} '{desc}' not found (check radio power / USB connection)"
        ));
    }

    // 3. Reserved ALSA names / numeric indices / explicit `", ALSA"` stay on ALSA.
    if is_alsa_only_selector(q) || dir_nodes.is_empty() {
        return PipeWireMatch::NotPipeWire;
    }

    // 4. Bare exact description or node_name match (e.g. `--audio-in "FTdx10"`).
    let exact: Vec<&PipeWireNode> = dir_nodes
        .iter()
        .copied()
        .filter(|n| n.description.eq_ignore_ascii_case(q) || n.node_name == q)
        .collect();
    if exact.len() == 1 {
        return PipeWireMatch::Node(exact[0].clone());
    }
    if exact.len() > 1 {
        return PipeWireMatch::Ambiguous(format!(
            "PipeWire {dir_label} '{q}' matches {} nodes; be more specific or rename uniquely in WirePlumber",
            exact.len()
        ));
    }

    // 5. All-words case-insensitive substring match against `"<description>, PipeWire"`
    //    (matching `ohf-app/src/audio_select.rs::substring_matches` exactly).
    let words: Vec<String> = q
        .split_whitespace()
        .map(|w| w.to_ascii_lowercase())
        .collect();
    if !words.is_empty() {
        let hits: Vec<&PipeWireNode> = dir_nodes
            .iter()
            .copied()
            .filter(|n| {
                let hay = format!("{}, pipewire", n.description).to_ascii_lowercase();
                words.iter().all(|w| hay.contains(w.as_str()))
            })
            .collect();
        if hits.len() == 1 {
            return PipeWireMatch::Node(hits[0].clone());
        }
        if hits.len() > 1 {
            return PipeWireMatch::Ambiguous(format!(
                "PipeWire {dir_label} '{q}' matches {} nodes; be more specific",
                hits.len()
            ));
        }
    }

    PipeWireMatch::NotPipeWire
}

/// Query live PipeWire audio nodes on Linux using `pw-dump` (with `pactl -f json` fallback).
///
/// Returns an empty list if PipeWire is not installed or not running (e.g. headless ALSA-only
/// Raspberry Pi setups). Always enforces a short wall-clock timeout so a hung daemon can never
/// stall device probing or startup.
#[cfg(target_os = "linux")]
pub fn query_pipewire_nodes() -> Vec<PipeWireNode> {
    if let Some(raw) = run_command_with_timeout("pw-dump", &[], std::time::Duration::from_secs(2)) {
        if let Ok(nodes) = parse_pw_dump_json(&raw) {
            return nodes;
        }
    }
    // Fallback for minimal installations with `pactl` (pipewire-pulse) but without `pw-dump`.
    let Some(sinks) = run_command_with_timeout(
        "pactl",
        &["-f", "json", "list", "sinks"],
        std::time::Duration::from_secs(2),
    ) else {
        return Vec::new();
    };
    let Some(sources) = run_command_with_timeout(
        "pactl",
        &["-f", "json", "list", "sources"],
        std::time::Duration::from_secs(2),
    ) else {
        return Vec::new();
    };
    let def_sink = run_command_with_timeout(
        "pactl",
        &["get-default-sink"],
        std::time::Duration::from_secs(1),
    );
    let def_src = run_command_with_timeout(
        "pactl",
        &["get-default-source"],
        std::time::Duration::from_secs(1),
    );
    parse_pactl_json(&sinks, &sources, def_sink.as_deref(), def_src.as_deref()).unwrap_or_default()
}

#[cfg(not(target_os = "linux"))]
pub fn query_pipewire_nodes() -> Vec<PipeWireNode> {
    Vec::new()
}

#[cfg(target_os = "linux")]
fn run_command_with_timeout(
    program: &str,
    args: &[&str],
    timeout: std::time::Duration,
) -> Option<String> {
    use std::io::Read;
    use std::process::{Command, Stdio};
    use std::time::Instant;

    let mut child = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let mut stdout = child.stdout.take()?;

    // Drain stdout on a short-lived reader thread so large `pw-dump` graphs never deadlock on a
    // full pipe buffer while we wait with a bounded deadline.
    let reader = std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = stdout.read_to_end(&mut buf);
        buf
    });

    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(st)) => break Some(st),
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    break None;
                }
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
        }
    };
    let bytes = reader.join().ok()?;
    let st = status?;
    if !st.success() {
        return None;
    }
    String::from_utf8(bytes).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE_PW_DUMP: &str = r#"[
      {
        "id": 36,
        "type": "PipeWire:Interface:Metadata",
        "props": { "metadata.name": "default" },
        "metadata": [
          { "subject": 0, "key": "default.audio.sink", "type": "Spa:String:JSON", "value": { "name": "alsa_output.usb-Burr-Brown_from_TI_USB_Audio_CODEC-00.analog-stereo" } },
          { "subject": 0, "key": "default.audio.source", "type": "Spa:String:JSON", "value": { "name": "alsa_input.usb-Burr-Brown_from_TI_USB_Audio_CODEC-00.analog-stereo" } }
        ]
      },
      {
        "id": 67,
        "type": "PipeWire:Interface:Node",
        "info": {
          "props": {
            "media.class": "Audio/Sink",
            "node.name": "alsa_output.usb-Burr-Brown_from_TI_USB_Audio_CODEC-00.analog-stereo",
            "node.description": "FTdx10",
            "audio.rate": 48000
          }
        }
      },
      {
        "id": 68,
        "type": "PipeWire:Interface:Node",
        "info": {
          "props": {
            "media.class": "Audio/Source",
            "node.name": "alsa_input.usb-Burr-Brown_from_TI_USB_Audio_CODEC-00.analog-stereo",
            "node.description": "FTdx10",
            "audio.rate": 48000
          }
        }
      },
      {
        "id": 69,
        "type": "PipeWire:Interface:Node",
        "info": {
          "props": {
            "media.class": "Audio/Sink",
            "node.name": "alsa_output.usb-Burr-Brown_from_TI_USB_Audio_CODEC-00.analog-stereo.2",
            "node.description": "SignaLink"
          }
        }
      },
      {
        "id": 70,
        "type": "PipeWire:Interface:Node",
        "info": {
          "props": {
            "media.class": "Audio/Source",
            "node.name": "alsa_input.usb-Burr-Brown_from_TI_USB_Audio_CODEC-00.analog-stereo.2",
            "node.description": "SignaLink"
          }
        }
      },
      {
        "id": 71,
        "type": "PipeWire:Interface:Node",
        "info": {
          "props": {
            "media.class": "Audio/Source/Virtual",
            "node.name": "virt_rx_source",
            "node.nick": "Virtual SDR RX"
          }
        }
      },
      {
        "id": 72,
        "type": "PipeWire:Interface:Node",
        "info": {
          "props": {
            "media.class": "Stream/Output/Audio",
            "node.name": "alsa_playback.firefox",
            "node.description": "Firefox"
          }
        }
      }
    ]"#;

    #[test]
    fn parse_pw_dump_extracts_renamed_nodes_defaults_and_ignores_app_streams() {
        let nodes = parse_pw_dump_json(SAMPLE_PW_DUMP).expect("parse pw-dump");
        assert_eq!(nodes.len(), 5, "app streams must be filtered out");

        let (ins, outs) = nodes_to_device_infos(&nodes);
        assert_eq!(ins.len(), 3);
        assert_eq!(outs.len(), 2);

        // Default PipeWire node sorts first, uses reboot-safe "<description>, PipeWire" ID,
        // and leaves `index: None` so it never collides with legacy numeric PortAudio indices.
        assert_eq!(ins[0].id, "FTdx10, PipeWire");
        assert_eq!(ins[0].name, "FTdx10");
        assert!(ins[0].is_default);
        assert_eq!(ins[0].hostapi.as_deref(), Some("PipeWire"));
        assert_eq!(ins[0].index, None);

        assert_eq!(ins[1].id, "SignaLink, PipeWire");
        assert!(!ins[1].is_default);
        assert_eq!(ins[2].id, "Virtual SDR RX, PipeWire");

        assert_eq!(outs[0].id, "FTdx10, PipeWire");
        assert!(outs[0].is_default);
        assert_eq!(outs[1].id, "SignaLink, PipeWire");
    }

    #[test]
    fn duplicate_unrenamed_codecs_get_distinct_pipewire_node_ids() {
        let nodes = vec![
            PipeWireNode {
                id: Some(67),
                node_name: "alsa_output.usb-CODEC-00.analog-stereo".into(),
                description: "USB Audio CODEC".into(),
                is_input: false,
                is_output: true,
                is_default_input: false,
                is_default_output: false,
                sample_rate: 48_000,
            },
            PipeWireNode {
                id: Some(69),
                node_name: "alsa_output.usb-CODEC-00.analog-stereo.2".into(),
                description: "USB Audio CODEC".into(),
                is_input: false,
                is_output: true,
                is_default_input: false,
                is_default_output: false,
                sample_rate: 48_000,
            },
        ];
        let (ins, outs) = nodes_to_device_infos(&nodes);
        assert!(ins.is_empty());
        assert_eq!(outs.len(), 2);
        assert_eq!(outs[0].id, "pipewire:alsa_output.usb-CODEC-00.analog-stereo");
        assert_eq!(outs[1].id, "pipewire:alsa_output.usb-CODEC-00.analog-stereo.2");
    }

    #[test]
    fn resolve_pipewire_selector_handles_renamed_explicit_missing_and_alsa_passthrough() {
        let nodes = parse_pw_dump_json(SAMPLE_PW_DUMP).expect("parse");

        // WirePlumber description + host API resolves to the live node for each direction.
        match resolve_pipewire_selector("FTdx10, PipeWire", &nodes, false) {
            PipeWireMatch::Node(n) => assert_eq!(
                n.node_name,
                "alsa_output.usb-Burr-Brown_from_TI_USB_Audio_CODEC-00.analog-stereo"
            ),
            other => panic!("expected Node, got {other:?}"),
        }
        match resolve_pipewire_selector("SignaLink, PipeWire", &nodes, true) {
            PipeWireMatch::Node(n) => assert_eq!(
                n.node_name,
                "alsa_input.usb-Burr-Brown_from_TI_USB_Audio_CODEC-00.analog-stereo.2"
            ),
            other => panic!("expected Node, got {other:?}"),
        }

        // Explicit pipewire:<node.name> and pipewire:NODE="..." both work.
        match resolve_pipewire_selector(
            "pipewire:alsa_output.usb-Burr-Brown_from_TI_USB_Audio_CODEC-00.analog-stereo.2",
            &nodes,
            false,
        ) {
            PipeWireMatch::Node(n) => assert_eq!(n.description, "SignaLink"),
            other => panic!("expected Node, got {other:?}"),
        }
        match resolve_pipewire_selector(
            "pipewire:NODE=\"alsa_input.usb-Burr-Brown_from_TI_USB_Audio_CODEC-00.analog-stereo\"",
            &nodes,
            true,
        ) {
            PipeWireMatch::Node(n) => assert_eq!(n.description, "FTdx10"),
            other => panic!("expected Node, got {other:?}"),
        }

        // Unplugged / nonexistent PipeWire device MUST return ExplicitNotFound (never silent fallback).
        assert!(matches!(
            resolve_pipewire_selector("IC-7300, PipeWire", &nodes, false),
            PipeWireMatch::ExplicitNotFound(_)
        ));
        assert!(matches!(
            resolve_pipewire_selector("pipewire:nonexistent_rig", &nodes, false),
            PipeWireMatch::ExplicitNotFound(_)
        ));

        // Substring match resolves unique WirePlumber name.
        match resolve_pipewire_selector("signalink", &nodes, false) {
            PipeWireMatch::Node(n) => assert_eq!(n.description, "SignaLink"),
            other => panic!("expected Node, got {other:?}"),
        }

        // Standard ALSA selectors pass through untouched.
        for alsa_sel in [
            "pipewire",
            "pipewire, ALSA",
            "default",
            "default, ALSA",
            "hw:2,0",
            "plughw:CARD=CODEC,DEV=0",
            "USB Audio CODEC, ALSA",
            "5",
        ] {
            assert_eq!(
                resolve_pipewire_selector(alsa_sel, &nodes, false),
                PipeWireMatch::NotPipeWire,
                "selector {alsa_sel:?} should pass through to ALSA"
            );
        }
    }

    #[test]
    fn resolve_pipewire_selector_follows_wireplumber_rename_after_usb_order_swap() {
        // Simulate reboot where .2 swapped from SignaLink to FTdx10 while WirePlumber kept
        // the port-pinned descriptions intact.
        let swapped = vec![
            PipeWireNode {
                id: Some(67),
                node_name: "alsa_output.usb-CODEC-00.analog-stereo".into(),
                description: "SignaLink".into(),
                is_input: false,
                is_output: true,
                is_default_input: false,
                is_default_output: false,
                sample_rate: 48_000,
            },
            PipeWireNode {
                id: Some(69),
                node_name: "alsa_output.usb-CODEC-00.analog-stereo.2".into(),
                description: "FTdx10".into(),
                is_input: false,
                is_output: true,
                is_default_input: false,
                is_default_output: false,
                sample_rate: 48_000,
            },
        ];
        match resolve_pipewire_selector("FTdx10, PipeWire", &swapped, false) {
            PipeWireMatch::Node(n) => {
                assert_eq!(n.node_name, "alsa_output.usb-CODEC-00.analog-stereo.2");
            }
            other => panic!("expected swapped FTdx10 node, got {other:?}"),
        }
    }

    #[test]
    fn parse_pactl_fallback_skips_monitors_and_sets_defaults() {
        let sinks = r#"[
          {"index": 68, "name": "alsa_output.speaker", "description": "Speaker", "sample_specification": "s16le 2ch 48000Hz"}
        ]"#;
        let sources = r#"[
          {"index": 68, "name": "alsa_output.speaker.monitor", "description": "Monitor of Speaker", "sample_specification": "s16le 2ch 48000Hz"},
          {"index": 71, "name": "alsa_input.ftdx10", "description": "FTdx10", "sample_specification": "s16le 1ch 44100Hz"}
        ]"#;
        let nodes =
            parse_pactl_json(sinks, sources, Some("alsa_output.speaker"), Some("alsa_input.ftdx10"))
                .expect("parse pactl");
        assert_eq!(nodes.len(), 2);
        let (ins, outs) = nodes_to_device_infos(&nodes);
        assert_eq!(ins.len(), 1);
        assert_eq!(ins[0].name, "FTdx10");
        assert!(ins[0].is_default);
        assert_eq!(ins[0].sample_rates, vec![44_100]);
        assert_eq!(outs.len(), 1);
        assert_eq!(outs[0].name, "Speaker");
        assert!(outs[0].is_default);
    }

    #[test]
    fn format_alsa_pipewire_pcm_quotes_and_rejects_control_chars() {
        assert_eq!(
            format_alsa_pipewire_pcm("alsa_output.usb-CODEC-00.analog-stereo").unwrap(),
            "pipewire:NODE=\"alsa_output.usb-CODEC-00.analog-stereo\""
        );
        assert_eq!(
            format_alsa_pipewire_pcm(r#"weird"node\name"#).unwrap(),
            r#"pipewire:NODE="weird\"node\\name""#
        );
        assert!(format_alsa_pipewire_pcm("").is_err());
        assert!(format_alsa_pipewire_pcm("bad\nnode").is_err());
    }
}
