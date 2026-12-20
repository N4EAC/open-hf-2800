//! Profile 1 Resumable File Transfer Protocol + Always-On Auto-Receive Inbox (`StreamId::File = 2`).
//!
//! Direct port of `modem/open_hf_l2/file_transfer.py`.

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

use ciborium::Value as CborValue;
use ohf_proto::StreamId;
use sha2::{Digest, Sha256};
use thiserror::Error;

use crate::cbor::{cbor_as_str, cbor_as_u64, cbor_dumps, cbor_kv, cbor_loads, cbor_map_get};

pub const FILE_STREAM_ID: u8 = StreamId::File as u8;
pub const MAX_FILE_META_BYTES: usize = 16_384;
pub use ohf_proto::MAX_FILE_SIZE_BYTES;

#[derive(Debug, Error)]
pub enum FileTransferError {
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("invalid file stream header or metadata")]
    InvalidHeader,
    #[error("file is {size} bytes, over the {limit}-byte file transfer limit")]
    TooLarge { size: u64, limit: usize },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileHeader {
    pub name: String,
    pub size: usize,
    pub sha256: String,
    pub header_total_bytes: usize,
}

#[derive(Debug, Clone, PartialEq)]
pub struct FileRxEvent {
    pub phase: String,
    pub name: String,
    pub size: Option<u64>,
    pub sha256: Option<String>,
    pub bytes_rx: Option<u64>,
    pub pct: Option<f32>,
    pub path: Option<String>,
    pub sha_ok: Option<bool>,
    pub snr_db: Option<f32>,
    pub peer: Option<String>,
    /// Set on `phase == "error"` events (e.g. a header declaring a file over `MAX_FILE_SIZE_BYTES`).
    pub error: Option<String>,
}

fn sha256_hex(data: &[u8]) -> String {
    let digest = Sha256::digest(data);
    let mut s = String::with_capacity(64);
    for b in digest {
        use std::fmt::Write;
        let _ = write!(&mut s, "{b:02x}");
    }
    s
}

/// Pack raw bytes + filename into `[4B meta_len][CBOR {name, size, sha256}][raw bytes]`.
pub fn pack_file_bytes_payload(file_name: &str, raw: &[u8]) -> (Vec<u8>, String) {
    let digest = sha256_hex(raw);
    let meta = cbor_dumps(&CborValue::Map(vec![
        cbor_kv("name", CborValue::Text(file_name.to_owned())),
        cbor_kv("size", CborValue::Integer((raw.len() as u64).into())),
        cbor_kv("sha256", CborValue::Text(digest.clone())),
    ]))
    .expect("file header CBOR encoding cannot fail");
    let mut out = Vec::with_capacity(4 + meta.len() + raw.len());
    out.extend_from_slice(&(meta.len() as u32).to_be_bytes());
    out.extend_from_slice(&meta);
    out.extend_from_slice(raw);
    (out, digest)
}

/// Pack a file on disk into `[4B meta_len][CBOR {name, size, sha256}][raw bytes]`.
pub fn pack_file_stream_payload(file_path: &Path) -> Result<(Vec<u8>, String), FileTransferError> {
    let size = fs::metadata(file_path)?.len();
    if size > MAX_FILE_SIZE_BYTES as u64 {
        return Err(FileTransferError::TooLarge {
            size,
            limit: MAX_FILE_SIZE_BYTES,
        });
    }
    let raw = fs::read(file_path)?;
    let name = file_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("file.bin");
    Ok(pack_file_bytes_payload(name, &raw))
}

/// If enough leading bytes have arrived, parse `FileHeader`.
pub fn peek_file_header(buf: &[u8]) -> Option<FileHeader> {
    let (name, size, sha256, header_total_bytes) = parse_header_fields(buf)?;
    if size > MAX_FILE_SIZE_BYTES as u64 {
        return None;
    }
    Some(FileHeader {
        name,
        size: size as usize,
        sha256,
        header_total_bytes,
    })
}

/// Parse `(name, declared_size, sha256, header_total_bytes)` without applying `MAX_FILE_SIZE_BYTES`.
fn parse_header_fields(buf: &[u8]) -> Option<(String, u64, String, usize)> {
    if buf.len() < 4 {
        return None;
    }
    let meta_len = u32::from_be_bytes([buf[0], buf[1], buf[2], buf[3]]) as usize;
    if meta_len == 0 || meta_len > MAX_FILE_META_BYTES || buf.len() < 4 + meta_len {
        return None;
    }
    let val = cbor_loads(&buf[4..4 + meta_len]).ok()?;
    let CborValue::Map(entries) = val else {
        return None;
    };
    let name = cbor_map_get(&entries, "name").and_then(cbor_as_str)?;
    let size = cbor_map_get(&entries, "size").and_then(cbor_as_u64)?;
    let sha256 = cbor_map_get(&entries, "sha256").and_then(cbor_as_str)?;
    Some((name.to_owned(), size, sha256.to_owned(), 4 + meta_len))
}

/// Unpack completed file stream and verify SHA-256 integrity.
pub fn unpack_file_stream_payload(
    stream_bytes: &[u8],
) -> Result<(String, usize, String, Vec<u8>, bool), FileTransferError> {
    let hdr = peek_file_header(stream_bytes).ok_or(FileTransferError::InvalidHeader)?;
    let end = (hdr.header_total_bytes + hdr.size).min(stream_bytes.len());
    let body = stream_bytes[hdr.header_total_bytes..end].to_vec();
    let calc = sha256_hex(&body);
    let sha_ok = calc == hdr.sha256;
    Ok((hdr.name, hdr.size, hdr.sha256, body, sha_ok))
}

fn sanitize_filename(name: &str) -> String {
    // Split on both POSIX '/' and Windows '\' separators, and strip any leading Windows drive
    // prefix (e.g. `C:foo.txt` or `C:\`) so Linux/macOS receivers behave identically to Windows.
    let mut base = name
        .rsplit(['/', '\\'])
        .find(|seg| !seg.is_empty())
        .unwrap_or("");
    let bytes = base.as_bytes();
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        base = &base[2..];
    }
    Path::new(base)
        .file_name()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty() && *s != "." && *s != "..")
        .unwrap_or("received_file.bin")
        .to_owned()
}

fn unique_dest_path(out_dir: &Path, safe_name: &str) -> PathBuf {
    let first = out_dir.join(safe_name);
    if !first.exists() {
        return first;
    }
    let p = Path::new(safe_name);
    let stem = p
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or(safe_name);
    let ext = p.extension().and_then(|s| s.to_str());
    for n in 1u32.. {
        let candidate_name = match ext {
            Some(e) if !e.is_empty() => format!("{stem}_{n}.{e}"),
            _ => format!("{stem}_{n}"),
        };
        let candidate = out_dir.join(candidate_name);
        if !candidate.exists() {
            return candidate;
        }
    }
    first
}

fn append_part_bytes(path: &Path, bytes: &[u8]) {
    if bytes.is_empty() {
        return;
    }
    if let Ok(mut fp) = OpenOptions::new().create(true).append(true).open(path) {
        let _ = fp.write_all(bytes);
    }
}

/// Stateful Stream #2 file receiver with chunk-#1 header parsing, `.part` resume, and back-to-back support.
pub struct AutoFileReceiver {
    pub out_dir: PathBuf,
    pub part_path: PathBuf,
    pub part_peer_path: PathBuf,
    buf: Vec<u8>,
    hdr: Option<FileHeader>,
    announced_start: bool,
    /// True after a header declared a file over `MAX_FILE_SIZE_BYTES`: the rest of that transfer is ignored.
    rejected: bool,
    pub partial_peer: Option<String>,
    pub completed_files: Vec<FileRxEvent>,
}

impl AutoFileReceiver {
    pub fn new(out_dir: impl AsRef<Path>) -> Result<Self, FileTransferError> {
        let out_dir = out_dir.as_ref().to_path_buf();
        fs::create_dir_all(&out_dir)?;
        let part_path = out_dir.join(".ohf_incoming.part");
        let part_peer_path = out_dir.join(".ohf_incoming.peer");

        let mut buf = if part_path.exists() {
            fs::read(&part_path).unwrap_or_default()
        } else {
            Vec::new()
        };
        let hdr = if !buf.is_empty() {
            peek_file_header(&buf)
        } else {
            None
        };
        if !buf.is_empty() && hdr.is_none() && buf.len() >= 256 {
            buf.clear();
            let _ = fs::remove_file(&part_path);
        }
        let partial_peer = if !buf.is_empty() && part_peer_path.exists() {
            fs::read_to_string(&part_peer_path)
                .ok()
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty())
        } else {
            None
        };

        Ok(Self {
            out_dir,
            part_path,
            part_peer_path,
            buf,
            hdr,
            announced_start: false,
            rejected: false,
            partial_peer,
            completed_files: Vec::new(),
        })
    }

    pub fn partial_bytes(&self) -> usize {
        self.buf.len()
    }

    pub fn can_resume_from(&self, peer: Option<&str>) -> bool {
        self.partial_bytes() > 0
            && peer.is_some()
            && self.partial_peer.as_deref() == peer
    }

    /// Abort any in-progress incoming file transfer, discarding buffered bytes and `.part` files.
    /// Returns a `phase == "aborted"` event when an incoming transfer was active.
    pub fn abort(&mut self, reason: &str, peer: Option<&str>) -> Option<FileRxEvent> {
        let had_active = self.hdr.is_some() || !self.buf.is_empty() || self.announced_start;
        let (name, size, sha256, bytes_rx, pct) = if let Some(h) = self.hdr.take() {
            let body_rx = self
                .buf
                .len()
                .saturating_sub(h.header_total_bytes)
                .min(h.size) as u64;
            let total = h.size as u64;
            let pct = if total > 0 {
                ((body_rx as f64 / total as f64) * 1000.0).round() as f32 / 10.0
            } else {
                0.0
            };
            (sanitize_filename(&h.name), Some(total), Some(h.sha256), Some(body_rx), Some(pct))
        } else {
            (
                "incoming".to_owned(),
                None,
                None,
                Some(self.buf.len() as u64),
                None,
            )
        };
        let eff_peer = peer
            .map(ToOwned::to_owned)
            .or_else(|| self.partial_peer.clone());
        self.buf.clear();
        self.announced_start = false;
        self.rejected = false;
        self.set_partial_peer(None);
        let _ = fs::remove_file(&self.part_path);
        if !had_active {
            return None;
        }
        Some(FileRxEvent {
            phase: "aborted".to_owned(),
            name,
            size,
            sha256,
            bytes_rx,
            pct,
            path: None,
            sha_ok: None,
            snr_db: None,
            peer: eff_peer,
            error: Some(reason.to_owned()),
        })
    }

    fn set_partial_peer(&mut self, peer: Option<&str>) {
        if self.partial_peer.as_deref() == peer {
            return;
        }
        self.partial_peer = peer.map(ToOwned::to_owned);
        if let Some(p) = peer {
            let _ = fs::write(&self.part_peer_path, p);
        } else {
            let _ = fs::remove_file(&self.part_peer_path);
        }
    }

    /// Announce and reject a transfer whose header declares more than `MAX_FILE_SIZE_BYTES`, discarding
    /// what was buffered. Emits `start` then `error`, so clients that track transfers by `start` show it.
    fn reject_oversized(
        &mut self,
        name: &str,
        size: u64,
        sha256: &str,
        fin: bool,
        snr_db: Option<f32>,
        peer: Option<&str>,
    ) -> Vec<FileRxEvent> {
        let safe_name = sanitize_filename(name);
        let msg = format!(
            "'{safe_name}' declares {size} bytes, over the {MAX_FILE_SIZE_BYTES}-byte file transfer limit; transfer ignored"
        );
        self.buf.clear();
        self.hdr = None;
        self.announced_start = false;
        self.set_partial_peer(None);
        let _ = fs::remove_file(&self.part_path);
        self.rejected = !fin;
        let base = FileRxEvent {
            phase: "start".to_owned(),
            name: safe_name,
            size: Some(size),
            sha256: Some(sha256.to_owned()),
            bytes_rx: Some(0),
            pct: Some(0.0),
            path: None,
            sha_ok: None,
            snr_db,
            peer: peer.map(ToOwned::to_owned),
            error: None,
        };
        let err = FileRxEvent {
            phase: "error".to_owned(),
            pct: None,
            error: Some(msg),
            ..base.clone()
        };
        vec![base, err]
    }

    /// Feed an in-order Stream #2 chunk; returns `(emitted_events, optional_completion)`.
    pub fn feed_chunk(
        &mut self,
        offset: usize,
        chunk: &[u8],
        fin: bool,
        snr_db: Option<f32>,
        peer: Option<&str>,
    ) -> (Vec<FileRxEvent>, Option<FileRxEvent>) {
        let mut events = Vec::new();

        if offset == 0 && (!self.buf.is_empty() || self.hdr.is_some() || self.announced_start) {
            if let Some(ab) = self.abort("Replaced by new transfer", peer) {
                events.push(ab);
            }
        }
        if offset == 0 {
            self.rejected = false;
        }
        if self.rejected {
            // Oversized transfer already rejected: drop its remaining chunks until the next one starts.
            if fin {
                self.rejected = false;
            }
            return (events, None);
        }
        if let Some(p) = peer {
            self.set_partial_peer(Some(p));
        }

        let new_slice: &[u8] = if offset == self.buf.len() {
            chunk
        } else if offset < self.buf.len() && offset + chunk.len() > self.buf.len() {
            let overlap = self.buf.len() - offset;
            &chunk[overlap..]
        } else if offset > self.buf.len() {
            return (events, None);
        } else {
            &[]
        };

        if !new_slice.is_empty() {
            let prev_len = self.buf.len();
            // Cap against declared hdr.size once header is known (or max header size before it is parsed)
            let cap_total = match &self.hdr {
                Some(h) => h.header_total_bytes.saturating_add(h.size),
                None => (4 + MAX_FILE_META_BYTES).saturating_add(MAX_FILE_SIZE_BYTES),
            };
            let allow = cap_total.saturating_sub(prev_len);
            let mut to_take = new_slice.len().min(allow);
            if to_take > 0 {
                self.buf.extend_from_slice(&new_slice[..to_take]);
                if self.hdr.is_none() {
                    if let Some((name, size, sha256, _)) = parse_header_fields(&self.buf) {
                        if size > MAX_FILE_SIZE_BYTES as u64 {
                            return (self.reject_oversized(&name, size, &sha256, fin, snr_db, peer), None);
                        }
                    }
                    self.hdr = peek_file_header(&self.buf);
                    if let Some(h) = &self.hdr {
                        let max_total = h.header_total_bytes.saturating_add(h.size);
                        if self.buf.len() > max_total {
                            self.buf.truncate(max_total);
                            to_take = self.buf.len().saturating_sub(prev_len);
                        }
                    } else if self.buf.len() > 4 + MAX_FILE_META_BYTES {
                        // Oversize or corrupt header before any valid CBOR metadata
                        self.buf.truncate(prev_len);
                        to_take = 0;
                    }
                }
                if to_take > 0 {
                    append_part_bytes(&self.part_path, &self.buf[prev_len..prev_len + to_take]);
                }
            }
        }

        if self.hdr.is_none() {
            self.hdr = peek_file_header(&self.buf);
        }

        if let Some(hdr) = &self.hdr {
            let safe_name = sanitize_filename(&hdr.name);
            let body_rx = self
                .buf
                .len()
                .saturating_sub(hdr.header_total_bytes)
                .min(hdr.size);
            let pct = if hdr.size == 0 {
                100.0f32
            } else {
                ((100.0 * (body_rx as f64) / (hdr.size as f64)).min(100.0) * 10.0).round() as f32
                    / 10.0
            };
            if !self.announced_start {
                self.announced_start = true;
                events.push(FileRxEvent {
                    phase: "start".to_owned(),
                    name: safe_name.clone(),
                    size: Some(hdr.size as u64),
                    sha256: Some(hdr.sha256.clone()),
                    bytes_rx: Some(0),
                    pct: Some(0.0),
                    path: None,
                    sha_ok: None,
                    snr_db,
                    peer: peer.map(ToOwned::to_owned),
                    error: None,
                });
            }
            events.push(FileRxEvent {
                phase: "progress".to_owned(),
                name: safe_name,
                size: Some(hdr.size as u64),
                sha256: Some(hdr.sha256.clone()),
                bytes_rx: Some(body_rx as u64),
                pct: Some(pct),
                path: None,
                sha_ok: None,
                snr_db,
                peer: peer.map(ToOwned::to_owned),
                error: None,
            });
        } else {
            events.push(FileRxEvent {
                phase: "progress".to_owned(),
                name: "(header)".to_owned(),
                size: Some(0),
                sha256: None,
                bytes_rx: Some(self.buf.len() as u64),
                pct: Some(0.0),
                path: None,
                sha_ok: None,
                snr_db,
                peer: peer.map(ToOwned::to_owned),
                error: None,
            });
        }

        if !fin {
            return (events, None);
        }

        let completion = match unpack_file_stream_payload(&self.buf) {
            Ok((name, size, sha, body, sha_ok)) => {
                let safe_name = sanitize_filename(&name);
                let target_name = if sha_ok {
                    safe_name.clone()
                } else {
                    format!("{safe_name}.corrupt")
                };
                let dest = unique_dest_path(&self.out_dir, &target_name);
                let final_name = dest
                    .file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or(&target_name)
                    .to_owned();
                let _ = fs::write(&dest, &body);
                let _ = fs::remove_file(&self.part_path);
                let rec = FileRxEvent {
                    phase: "complete".to_owned(),
                    name: final_name,
                    size: Some(size as u64),
                    sha256: Some(sha),
                    bytes_rx: Some(size as u64),
                    pct: Some(100.0),
                    path: Some(dest.to_string_lossy().into_owned()),
                    sha_ok: Some(sha_ok),
                    snr_db,
                    peer: peer.map(ToOwned::to_owned),
                    error: None,
                };
                self.completed_files.push(rec.clone());
                events.push(rec.clone());
                Some(rec)
            }
            Err(_) => None,
        };

        self.buf.clear();
        self.hdr = None;
        self.announced_start = false;
        self.set_partial_peer(None);
        (events, completion)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn auto_file_receiver_caps_size_avoids_overwrite_and_marks_corrupt_hash() {
        let dir = std::env::temp_dir().join(format!("ohf_ft_hardening_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let mut rx = AutoFileReceiver::new(&dir).unwrap();

        let body1 = b"first payload bytes";
        let (mut framed1, _) = pack_file_bytes_payload("note.txt", body1);
        // Append extra garbage beyond hdr.size — must be capped, not stored unboundedly!
        framed1.extend_from_slice(&[b'X'; 4096]);
        let (_, done1) = rx.feed_chunk(0, &framed1, true, Some(18.0), Some("NT7S"));
        let d1 = done1.expect("first completion");
        assert_eq!(d1.sha_ok, Some(true));
        assert_eq!(d1.name, "note.txt");
        assert_eq!(fs::read(d1.path.as_deref().unwrap()).unwrap(), body1);

        // Second file with same filename must NOT overwrite note.txt; gets note_1.txt
        let body2 = b"second payload bytes";
        let (framed2, _) = pack_file_bytes_payload("note.txt", body2);
        let (_, done2) = rx.feed_chunk(0, &framed2, true, Some(18.0), Some("NT7S"));
        let d2 = done2.expect("second completion");
        assert_eq!(d2.sha_ok, Some(true));
        assert_eq!(d2.name, "note_1.txt");
        assert_eq!(fs::read(dir.join("note.txt")).unwrap(), body1);
        assert_eq!(fs::read(dir.join("note_1.txt")).unwrap(), body2);

        // Corrupt SHA-256 must be saved under a distinct .corrupt name
        let (mut framed_bad, _) = pack_file_bytes_payload("bad.bin", b"good body");
        let last = framed_bad.len() - 1;
        framed_bad[last] ^= 0xFF;
        let (_, done_bad) = rx.feed_chunk(0, &framed_bad, true, Some(12.0), Some("NT7S"));
        let db = done_bad.expect("bad completion");
        assert_eq!(db.sha_ok, Some(false));
        assert_eq!(db.name, "bad.bin.corrupt");
        assert!(!dir.join("bad.bin").exists());
        assert!(dir.join("bad.bin.corrupt").exists());

        // Partial file only resumes from its original sender
        let (framed_part, _) = pack_file_bytes_payload("resume.bin", b"0123456789abcdef");
        rx.feed_chunk(0, &framed_part[..12], false, Some(15.0), Some("W1AAA"));
        assert!(rx.partial_bytes() > 0);
        let rx_reloaded = AutoFileReceiver::new(&dir).unwrap();
        assert!(rx_reloaded.can_resume_from(Some("W1AAA")));
        assert!(!rx_reloaded.can_resume_from(Some("K2BBB")));
        assert!(!rx_reloaded.can_resume_from(None));

        let _ = fs::remove_dir_all(&dir);
    }

    /// Header frame declaring `declared_size` bytes, followed by `body` (the body may be shorter).
    fn framed_with_declared_size(name: &str, declared_size: u64, body: &[u8]) -> Vec<u8> {
        let meta = cbor_dumps(&CborValue::Map(vec![
            cbor_kv("name", CborValue::Text(name.to_owned())),
            cbor_kv("size", CborValue::Integer(declared_size.into())),
            cbor_kv("sha256", CborValue::Text("00".repeat(32))),
        ]))
        .unwrap();
        let mut out = (meta.len() as u32).to_be_bytes().to_vec();
        out.extend_from_slice(&meta);
        out.extend_from_slice(body);
        out
    }

    #[test]
    fn oversized_declared_file_is_rejected_with_error_event_and_receiver_recovers() {
        let dir = std::env::temp_dir().join(format!("ohf_ft_oversize_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let mut rx = AutoFileReceiver::new(&dir).unwrap();

        let declared = MAX_FILE_SIZE_BYTES as u64 + 1;
        let first = framed_with_declared_size("huge.iso", declared, &[0xAB; 200]);
        let (events, done) = rx.feed_chunk(0, &first, false, Some(10.0), Some("NT7S"));
        assert!(done.is_none());
        let phases: Vec<&str> = events.iter().map(|e| e.phase.as_str()).collect();
        assert_eq!(phases, ["start", "error"]);
        assert_eq!(events[0].name, "huge.iso");
        assert_eq!(events[0].size, Some(declared));
        let msg = events[1].error.as_deref().unwrap();
        assert!(msg.contains("huge.iso") && msg.contains("limit"), "{msg}");
        assert_eq!(rx.partial_bytes(), 0);
        assert!(!rx.part_path.exists(), "rejected transfer must not leave a .part file");

        // Later chunks of the rejected transfer are ignored silently, including its FIN
        let (ev2, _) = rx.feed_chunk(first.len(), &[0xCD; 500], false, Some(10.0), Some("NT7S"));
        assert!(ev2.is_empty());
        let (ev3, done3) = rx.feed_chunk(first.len() + 500, &[0xEF; 10], true, Some(10.0), Some("NT7S"));
        assert!(ev3.is_empty() && done3.is_none());
        assert_eq!(rx.partial_bytes(), 0);

        // The next transfer is received normally
        let (ok_framed, _) = pack_file_bytes_payload("small.txt", b"fits fine");
        let (_, done_ok) = rx.feed_chunk(0, &ok_framed, true, Some(10.0), Some("NT7S"));
        let d = done_ok.expect("small file completes after a rejected one");
        assert_eq!(d.sha_ok, Some(true));
        assert_eq!(fs::read(dir.join("small.txt")).unwrap(), b"fits fine");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn pack_file_stream_payload_refuses_files_over_limit_before_reading() {
        let dir = std::env::temp_dir().join(format!("ohf_ft_pack_limit_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let big = dir.join("big.bin");
        // Sparse file: reports MAX + 1 bytes without writing them
        fs::File::create(&big)
            .unwrap()
            .set_len(MAX_FILE_SIZE_BYTES as u64 + 1)
            .unwrap();
        assert!(matches!(
            pack_file_stream_payload(&big),
            Err(FileTransferError::TooLarge { size, limit: MAX_FILE_SIZE_BYTES })
                if size == MAX_FILE_SIZE_BYTES as u64 + 1
        ));
        let ok = dir.join("ok.bin");
        fs::File::create(&ok).unwrap().set_len(1024).unwrap();
        assert!(pack_file_stream_payload(&ok).is_ok());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn abort_clears_partial_transfer_and_allows_next_file() {
        let dir = std::env::temp_dir().join(format!("ohf_ft_abort_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let mut rx = AutoFileReceiver::new(&dir).unwrap();

        // Idle abort is a no-op
        assert!(rx.abort("no active transfer", Some("K5PO")).is_none());

        // Partial transfer starts and writes .part
        let (framed, _) = pack_file_bytes_payload("report.txt", &[b'A'; 4096]);
        let half = framed.len() / 2;
        let (evs, done) = rx.feed_chunk(0, &framed[..half], false, Some(12.0), Some("K5PO"));
        assert!(done.is_none());
        assert_eq!(evs[0].phase, "start");
        assert!(rx.partial_bytes() > 0);
        assert!(rx.part_path.exists());

        // Abort clears state, removes .part, and emits an "aborted" event with the filename
        let aborted = rx
            .abort("Aborted by operator", Some("K5PO"))
            .expect("active transfer should emit aborted event");
        assert_eq!(aborted.phase, "aborted");
        assert_eq!(aborted.name, "report.txt");
        assert_eq!(aborted.peer.as_deref(), Some("K5PO"));
        assert_eq!(aborted.error.as_deref(), Some("Aborted by operator"));
        assert_eq!(rx.partial_bytes(), 0);
        assert!(!rx.part_path.exists());

        // Second abort is a no-op
        assert!(rx.abort("already aborted", Some("K5PO")).is_none());

        // Subsequent file receives cleanly with SHA-256 verified
        let (framed2, _) = pack_file_bytes_payload("next.txt", b"clean second file");
        let (_, done2) = rx.feed_chunk(0, &framed2, true, Some(15.0), Some("K5PO"));
        let d2 = done2.expect("subsequent file should complete cleanly");
        assert_eq!(d2.sha_ok, Some(true));
        assert_eq!(fs::read(dir.join("next.txt")).unwrap(), b"clean second file");

        // Finding #7: offset-0 replacement of an active partial transfer emits "aborted" first
        let (part_a, _) = pack_file_bytes_payload("lost_abort.bin", &[b'Z'; 4096]);
        let (evs_a, _) = rx.feed_chunk(0, &part_a[..part_a.len() / 2], false, Some(14.0), Some("K5PO"));
        assert_eq!(evs_a[0].phase, "start");
        let (part_b, _) = pack_file_bytes_payload("replacement.txt", b"brand new file");
        let (evs_b, done_b) = rx.feed_chunk(0, &part_b, true, Some(15.0), Some("K5PO"));
        assert!(
            evs_b.iter().any(|e| e.phase == "aborted" && e.name == "lost_abort.bin"),
            "offset-0 replacement must emit aborted event for replaced file: {evs_b:?}"
        );
        assert_eq!(done_b.expect("replacement file completes").sha_ok, Some(true));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn sanitize_filename_strips_both_posix_and_windows_paths() {
        assert_eq!(sanitize_filename("qsl_card.png"), "qsl_card.png");
        assert_eq!(sanitize_filename("/tmp/dir/sub/qsl_card.png"), "qsl_card.png");
        assert_eq!(
            sanitize_filename(r"C:\Users\op\workspace\artifacts\qsl\k5po_qsl.png"),
            "k5po_qsl.png"
        );
        assert_eq!(
            sanitize_filename(r"workspace\artifacts\qsl\k5po_qsl.png"),
            "k5po_qsl.png"
        );
        assert_eq!(sanitize_filename(r"..\secret.txt"), "secret.txt");
        assert_eq!(sanitize_filename("C:foo.txt"), "foo.txt");
        assert_eq!(sanitize_filename("C:.."), "received_file.bin");
        assert_eq!(sanitize_filename(r"C:\"), "received_file.bin");
        assert_eq!(sanitize_filename("C:"), "received_file.bin");
        assert_eq!(sanitize_filename(".."), "received_file.bin");
        assert_eq!(sanitize_filename("///"), "received_file.bin");
        assert_eq!(sanitize_filename(""), "received_file.bin");
    }
}
