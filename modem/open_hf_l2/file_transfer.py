"""Profile 1 Resumable File Transfer Protocol + Always-On Auto-Receive Inbox for open-hf-2800.

Wire format inside L2 Reliable Stream #2:
  [4-byte big-endian meta_len] + [CBOR {name, size, sha256}] + [raw file bytes ...]

AutoFileReceiver parses the CBOR header as soon as chunk #1 arrives, persists partial
bytes to `<out_dir>/.ohf_incoming.part` for seamless STREAM_RESUME across fades, verifies
SHA-256 on completion, and resets cleanly for unlimited back-to-back files.
"""

from __future__ import annotations

import hashlib
from pathlib import Path
import struct
from typing import Any, Callable

from .cbor_codec import cbor_dumps, cbor_loads
from .frames import StreamID


FILE_STREAM_ID = int(StreamID.FILE)
MAX_FILE_META_BYTES = 16_384
MAX_FILE_SIZE_BYTES = 16 * 1024 * 1024


def _sanitize_filename(name: str) -> str:
    """Bare filename from a peer-supplied name (mirrors Rust `ohf-l2` `sanitize_filename`).

    Splits on both POSIX `/` and Windows `\\` separators on every platform, strips any leading
    Windows drive prefix (`C:foo.txt`, `C:\\`), and rejects `.`/`..`.
    """
    base = next((seg for seg in reversed(name.replace("\\", "/").split("/")) if seg), "")
    if len(base) >= 2 and base[0].isascii() and base[0].isalpha() and base[1] == ":":
        base = base[2:]
    base = Path(base).name
    if not base or base in (".", ".."):
        return "received_file.bin"
    return base


def _unique_dest_path(out_dir: Path, safe_name: str) -> Path:
    """Return a non-colliding destination path inside `out_dir`, appending `_1`, `_2`, ... if needed."""
    first = out_dir / safe_name
    if not first.exists():
        return first
    p = Path(safe_name)
    stem = p.stem
    suffix = p.suffix
    n = 1
    while True:
        candidate = out_dir / (f"{stem}_{n}{suffix}" if suffix else f"{stem}_{n}")
        if not candidate.exists():
            return candidate
        n += 1


def _append_part_bytes(part_path: Path, data: bytes | bytearray | memoryview) -> None:
    if not data:
        return
    with part_path.open("ab") as fp:
        fp.write(data)


class FileTooLargeError(ValueError):
    """File is over `MAX_FILE_SIZE_BYTES`; receivers would reject its header and the transfer would stall."""


def check_file_size_limit(size: int) -> None:
    if size > MAX_FILE_SIZE_BYTES:
        raise FileTooLargeError(
            f"file is {size:,} bytes, over the {MAX_FILE_SIZE_BYTES // (1024 * 1024)} MiB file transfer limit"
        )


def pack_file_stream_payload(file_path: Path) -> tuple[bytes, str]:
    """Pack file into [4B meta_len][CBOR {name, size, sha256}][raw bytes] -> (stream_bytes, sha256_hex).

    Raises `FileTooLargeError` (checked before reading) for files over `MAX_FILE_SIZE_BYTES`.
    """
    check_file_size_limit(file_path.stat().st_size)
    raw = file_path.read_bytes()
    digest = hashlib.sha256(raw).hexdigest()
    meta = cbor_dumps({"name": file_path.name, "size": len(raw), "sha256": digest})
    return struct.pack(">I", len(meta)) + meta + raw, digest


def peek_file_header(buf: bytes | bytearray) -> tuple[str, int, str, int] | None:
    """If enough leading bytes have arrived, parse (name, body_size, sha256, header_total_bytes)."""
    fields = _parse_header_fields(buf)
    if fields is None or fields[1] > MAX_FILE_SIZE_BYTES:
        return None
    return fields


def _parse_header_fields(buf: bytes | bytearray) -> tuple[str, int, str, int] | None:
    """Parse (name, declared_size, sha256, header_total_bytes) without applying `MAX_FILE_SIZE_BYTES`."""
    if len(buf) < 4:
        return None
    meta_len = struct.unpack_from(">I", buf, 0)[0]
    if meta_len <= 0 or meta_len > MAX_FILE_META_BYTES:
        return None
    if len(buf) < 4 + meta_len:
        return None
    try:
        meta = cbor_loads(bytes(buf[4 : 4 + meta_len]))
    except Exception:
        return None
    if not isinstance(meta, dict) or "name" not in meta or "size" not in meta or "sha256" not in meta:
        return None
    size = int(meta["size"])
    if size < 0:
        return None
    return str(meta["name"]), size, str(meta["sha256"]), 4 + meta_len


def unpack_file_stream_payload(stream_bytes: bytes) -> tuple[str, int, str, bytes, bool]:
    """Unpack completed file stream and verify SHA-256 integrity."""
    hdr = peek_file_header(stream_bytes)
    if hdr is None:
        raise ValueError("Stream too short or invalid file metadata header")
    name, size, sha, hdr_bytes = hdr
    body = stream_bytes[hdr_bytes : hdr_bytes + size]
    calc = hashlib.sha256(body).hexdigest()
    return name, size, sha, body, (calc == sha)


class AutoFileReceiver:
    """Stateful Stream #2 file receiver with chunk-#1 header parsing, `.part` resume, and back-to-back support."""

    def __init__(
        self,
        out_dir: Path,
        on_event: Callable[[dict[str, Any]], None] | None = None,
    ) -> None:
        self.out_dir = Path(out_dir)
        self.out_dir.mkdir(parents=True, exist_ok=True)
        self.part_path = self.out_dir / ".ohf_incoming.part"
        self.part_peer_path = self.out_dir / ".ohf_incoming.peer"  # who sent it, so a restart cannot resume from someone else
        self.on_event = on_event

        self._buf = bytearray(self.part_path.read_bytes()) if self.part_path.exists() else bytearray()
        self._hdr: tuple[str, int, str, int] | None = peek_file_header(self._buf) if self._buf else None
        if self._buf and self._hdr is None and len(self._buf) >= 256:
            # Discard corrupt/incompatible stale `.part` file instead of poisoning future transfers!
            self._buf.clear()
            self.part_path.unlink(missing_ok=True)
        self._announced_start: bool = False
        # True after a header declared a file over MAX_FILE_SIZE_BYTES: the rest of that transfer is ignored.
        self._rejected: bool = False
        self.partial_peer: str | None = None
        if self._buf and self.part_peer_path.exists():
            self.partial_peer = self.part_peer_path.read_text(encoding="utf-8").strip() or None
        self.completed_files: list[dict[str, Any]] = []

    @property
    def partial_bytes(self) -> int:
        return len(self._buf)

    def can_resume_from(self, peer: str | None) -> bool:
        """True if the partial file on disk came from `peer`. An unknown sender is never resumed."""
        return self.partial_bytes > 0 and peer is not None and self.partial_peer == peer

    def abort(self, reason: str = "Aborted by operator", peer: str | None = None) -> dict[str, Any] | None:
        """Abort any in-progress incoming file transfer, discarding buffered bytes and `.part` files."""
        had_active = self._hdr is not None or len(self._buf) > 0 or self._announced_start
        if self._hdr is not None:
            name, size, sha, hdr_len = self._hdr
            safe_name = _sanitize_filename(name)
            body_rx = min(size, max(0, len(self._buf) - hdr_len))
            pct = round(100.0 * body_rx / max(1, size), 1)
        else:
            safe_name = "incoming"
            size = None
            sha = None
            body_rx = len(self._buf)
            pct = None
        eff_peer = peer or self.partial_peer
        self._buf.clear()
        self._hdr = None
        self._announced_start = False
        self._rejected = False
        self._set_partial_peer(None)
        self.part_path.unlink(missing_ok=True)
        if not had_active:
            return None
        ev: dict[str, Any] = {
            "event": "FILE_RX",
            "phase": "aborted",
            "name": safe_name,
            "size": size,
            "sha256": sha,
            "bytes_rx": body_rx,
            "pct": pct,
            "peer": eff_peer,
            "error": reason,
        }
        self._emit(ev)
        return ev

    def _set_partial_peer(self, peer: str | None) -> None:
        if peer == self.partial_peer:
            return
        self.partial_peer = peer
        if peer:
            self.part_peer_path.write_text(peer, encoding="utf-8")
        else:
            self.part_peer_path.unlink(missing_ok=True)

    def _emit(self, ev: dict[str, Any]) -> None:
        if self.on_event is not None:
            self.on_event(ev)

    def _reject_oversized(self, fields: tuple[str, int, str, int], fin: bool, snr_db: float | None) -> None:
        """Announce and reject a transfer declaring more than MAX_FILE_SIZE_BYTES, discarding what was buffered.

        Emits `start` then `error`, so clients that track transfers by `start` show it.
        """
        name, size, sha, _ = fields
        safe_name = _sanitize_filename(name)
        self._buf.clear()
        self._hdr = None
        self._announced_start = False
        self._set_partial_peer(None)
        self.part_path.unlink(missing_ok=True)
        self._rejected = not fin
        self._emit({"event": "FILE_RX", "phase": "start", "name": safe_name, "size": size, "sha256": sha, "snr_db": snr_db})
        self._emit(
            {
                "event": "FILE_RX",
                "phase": "error",
                "name": safe_name,
                "size": size,
                "error": (
                    f"'{safe_name}' declares {size:,} bytes, over the {MAX_FILE_SIZE_BYTES:,}-byte "
                    "file transfer limit; transfer ignored"
                ),
                "snr_db": snr_db,
            }
        )

    def feed_chunk(
        self,
        offset: int,
        chunk: bytes,
        fin: bool,
        snr_db: float | None = None,
        peer: str | None = None,
    ) -> dict[str, Any] | None:
        """Feed an in-order Stream #2 chunk; returns completion record when `fin=True`."""
        # If a brand-new transfer starts at offset 0 while stale partial bytes existed (e.g. a lost
        # peer TX-abort frame), emit an aborted event for the replaced transfer before starting fresh.
        if offset == 0 and (len(self._buf) > 0 or self._hdr is not None or self._announced_start):
            self.abort("Replaced by new transfer", peer=peer)
        if offset == 0:
            self._rejected = False
        if self._rejected:
            # Oversized transfer already rejected: drop its remaining chunks until the next one starts.
            if fin:
                self._rejected = False
            return None
        if peer:
            self._set_partial_peer(peer)

        if offset == len(self._buf):
            new_slice = chunk
        elif offset < len(self._buf) and offset + len(chunk) > len(self._buf):
            overlap = len(self._buf) - offset
            new_slice = chunk[overlap:]
        elif offset > len(self._buf):
            return None
        else:
            new_slice = b""

        if new_slice:
            prev_len = len(self._buf)
            cap_total = (
                self._hdr[3] + self._hdr[1]
                if self._hdr is not None
                else (4 + MAX_FILE_META_BYTES + MAX_FILE_SIZE_BYTES)
            )
            allow = max(0, cap_total - prev_len)
            to_take = min(len(new_slice), allow)
            if to_take > 0:
                self._buf.extend(new_slice[:to_take])
                if self._hdr is None:
                    fields = _parse_header_fields(self._buf)
                    if fields is not None and fields[1] > MAX_FILE_SIZE_BYTES:
                        self._reject_oversized(fields, fin, snr_db)
                        return None
                    self._hdr = peek_file_header(self._buf)
                    if self._hdr is not None:
                        max_total = self._hdr[3] + self._hdr[1]
                        if len(self._buf) > max_total:
                            del self._buf[max_total:]
                            to_take = max(0, len(self._buf) - prev_len)
                    elif len(self._buf) > 4 + MAX_FILE_META_BYTES:
                        del self._buf[prev_len:]
                        to_take = 0
                if to_take > 0:
                    _append_part_bytes(self.part_path, memoryview(self._buf)[prev_len : prev_len + to_take])

        if self._hdr is None:
            self._hdr = peek_file_header(self._buf)

        if self._hdr is not None:
            name, size, sha, hdr_bytes = self._hdr
            body_rx = max(0, min(size, len(self._buf) - hdr_bytes))
            pct = 100.0 if size == 0 else min(100.0, 100.0 * body_rx / float(size))
            if not self._announced_start:
                self._announced_start = True
                self._emit(
                    {
                        "event": "FILE_RX",
                        "phase": "start",
                        "name": _sanitize_filename(name),
                        "size": size,
                        "sha256": sha,
                        "snr_db": snr_db,
                    }
                )
            self._emit(
                {
                    "event": "FILE_RX",
                    "phase": "progress",
                    "name": _sanitize_filename(name),
                    "received": body_rx,
                    "total": size,
                    "pct": round(pct, 1),
                    "snr_db": snr_db,
                }
            )
        else:
            self._emit(
                {
                    "event": "FILE_RX",
                    "phase": "progress",
                    "name": "(header)",
                    "received": len(self._buf),
                    "total": 0,
                    "pct": 0.0,
                    "snr_db": snr_db,
                }
            )

        if not fin:
            return None

        # Transfer finished: verify SHA-256, save file, clear `.part`, reset for next file!
        try:
            name, size, sha, body, sha_ok = unpack_file_stream_payload(bytes(self._buf))
            safe_name = _sanitize_filename(name)
            target_name = safe_name if sha_ok else f"{safe_name}.corrupt"
            dest = _unique_dest_path(self.out_dir, target_name)
            dest.write_bytes(body)
            self.part_path.unlink(missing_ok=True)
            rec = {
                "event": "FILE_RX",
                "phase": "complete",
                "name": dest.name,
                "path": str(dest),
                "size": size,
                "sha256": sha,
                "sha_ok": sha_ok,
                "snr_db": snr_db,
            }
            self.completed_files.append(rec)
            self._emit(rec)
            return rec
        finally:
            self._buf.clear()
            self._hdr = None
            self._announced_start = False
            self._set_partial_peer(None)
