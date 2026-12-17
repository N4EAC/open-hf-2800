//! C ABI shared & static library (`libohf` + `ohf.h`) for embedding `open-hf-2800`.
//!
//! Exposes three tiers behind panic-safe `extern "C"` boundaries:
//! 1. L1 PHY (`ohf_phy_t`): `UW-SC-FDE` / `APSK` / `QC-LDPC` / Type-II IR-HARQ + beacons + CW ID.
//! 2. Streaming RX & Channel BUSY (`ohf_detector_t`, `ohf_busy_t`).
//! 3. Callback-driven Layer 2 ARQ / HARQ / ACM Engine (`ohf_engine_t`).

#![allow(clippy::missing_safety_doc)]

use std::cell::RefCell;
use std::collections::VecDeque;
use std::ffi::{c_char, c_void, CStr, CString};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::ptr;
use std::slice;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use ohf_l2::{
    burst_overlaps_session, EngineCallbacks, EngineConfig, EngineError, L2RigBackend,
    OpenHFLinkEngine, RxBurstPacket,
};
use ohf_phy::simd::{active_backend, SimdBackend};
use ohf_phy::{generate_cw_audio, CwAudioParams, DecodeMode, HarqPhyModem, HarqRxResult};
use ohf_proto::{builtin_profile, default_profile, GearId, AUDIO_FS_HZ, USB_CARRIER_HZ};
use ohf_rig::busy::{BusyDetectorConfig, ChannelBusyDetector};
use ohf_rig::detector::MultiSlotBurstDetector;
use serde_json::json;

/// Current C ABI version (must match `OHF_ABI_VERSION` in `include/ohf.h`).
pub const OHF_ABI_VERSION: u32 = 1;

const VERSION_CSTR: &[u8] = concat!(env!("CARGO_PKG_VERSION"), "\0").as_bytes();
const SIMD_AVX2_CSTR: &[u8] = b"avx2+fma\0";
const SIMD_NEON_CSTR: &[u8] = b"neon\0";
const SIMD_SCALAR_CSTR: &[u8] = b"scalar\0";

#[repr(i32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OhfStatus {
    Ok = 0,
    ErrInvalidArg = -1,
    ErrNullPtr = -2,
    ErrPhy = -3,
    ErrEngine = -4,
    ErrBusy = -5,
    ErrRegulatory = -6,
    ErrInternal = -7,
    ErrPanic = -8,
}

#[repr(i32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OhfGear {
    G0 = 0,
    G1 = 1,
    G2 = 2,
    G3 = 3,
    G4 = 4,
    G5 = 5,
    G6 = 6,
    G7 = 7,
    N1 = 8,
    N2 = 9,
    N3 = 10,
}

impl OhfGear {
    fn from_i32(v: i32) -> Option<GearId> {
        match v {
            0 => Some(GearId::G0),
            1 => Some(GearId::G1),
            2 => Some(GearId::G2),
            3 => Some(GearId::G3),
            4 => Some(GearId::G4),
            5 => Some(GearId::G5),
            6 => Some(GearId::G6),
            7 => Some(GearId::G7),
            8 => Some(GearId::N1),
            9 => Some(GearId::N2),
            10 => Some(GearId::N3),
            _ => None,
        }
    }

    fn to_i32(g: GearId) -> i32 {
        match g {
            GearId::G0 => 0,
            GearId::G1 => 1,
            GearId::G2 => 2,
            GearId::G3 => 3,
            GearId::G4 => 4,
            GearId::G5 => 5,
            GearId::G6 => 6,
            GearId::G7 => 7,
            GearId::N1 => 8,
            GearId::N2 => 9,
            GearId::N3 => 10,
        }
    }
}

#[repr(i32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OhfDecodeMode {
    Auto = 0,
    Wide = 1,
    Narrow = 2,
}

impl OhfDecodeMode {
    fn from_i32(v: i32) -> Option<DecodeMode> {
        match v {
            0 => Some(DecodeMode::Auto),
            1 => Some(DecodeMode::Wide),
            2 => Some(DecodeMode::Narrow),
            _ => None,
        }
    }

    fn from_decode_mode(m: DecodeMode) -> Self {
        match m {
            DecodeMode::Auto => Self::Auto,
            DecodeMode::Wide => Self::Wide,
            DecodeMode::Narrow => Self::Narrow,
        }
    }
}

// ============================================================================
// Thread-local error, pointer-validation & panic barrier helpers
// ============================================================================

thread_local! {
    static LAST_ERROR: RefCell<Option<CString>> = const { RefCell::new(None) };
}

fn clear_last_error() {
    LAST_ERROR.with(|slot| {
        *slot.borrow_mut() = None;
    });
}

fn set_last_error(msg: impl Into<String>) {
    let mut s = msg.into();
    if s.contains('\0') {
        s = s.replace('\0', " ");
    }
    let cs = CString::new(s).unwrap_or_else(|_| CString::new("internal error").unwrap());
    LAST_ERROR.with(|slot| {
        *slot.borrow_mut() = Some(cs);
    });
}

fn panic_message(payload: Box<dyn std::any::Any + Send>) -> String {
    if let Some(s) = payload.downcast_ref::<&str>() {
        format!("panic: {s}")
    } else if let Some(s) = payload.downcast_ref::<String>() {
        format!("panic: {s}")
    } else {
        "panic: unknown payload".to_owned()
    }
}

fn ffi_status<F: FnOnce() -> Result<(), (OhfStatus, String)>>(f: F) -> OhfStatus {
    clear_last_error();
    match catch_unwind(AssertUnwindSafe(f)) {
        Ok(Ok(())) => {
            // Clear again on success so errors set inside re-entrant user callbacks don't leak.
            clear_last_error();
            OhfStatus::Ok
        }
        Ok(Err((code, msg))) => {
            set_last_error(msg);
            code
        }
        Err(p) => {
            set_last_error(panic_message(p));
            OhfStatus::ErrPanic
        }
    }
}

fn ffi_ptr<T, F: FnOnce() -> Result<*mut T, String>>(f: F) -> *mut T {
    clear_last_error();
    match catch_unwind(AssertUnwindSafe(f)) {
        Ok(Ok(p)) => {
            clear_last_error();
            p
        }
        Ok(Err(msg)) => {
            set_last_error(msg);
            ptr::null_mut()
        }
        Err(p) => {
            set_last_error(panic_message(p));
            ptr::null_mut()
        }
    }
}

fn ffi_void<F: FnOnce()>(f: F) {
    let _ = catch_unwind(AssertUnwindSafe(f));
}

/// Validate a non-null, properly aligned C out-parameter pointer without forming `&mut T`
/// (which would be UB if the caller passed uninitialized stack memory).
#[inline]
fn check_out_ptr<T>(p: *mut T, name: &str) -> Result<*mut T, (OhfStatus, String)> {
    if p.is_null() {
        return Err((OhfStatus::ErrNullPtr, format!("{name} is NULL")));
    }
    if !p.is_aligned() {
        return Err((OhfStatus::ErrInvalidArg, format!("{name} is misaligned")));
    }
    Ok(p)
}

/// Validate an optional C out-parameter pointer (`NULL` allowed; if non-NULL must be aligned).
#[inline]
fn check_opt_out_ptr<T>(p: *mut T, name: &str) -> Result<Option<*mut T>, (OhfStatus, String)> {
    if p.is_null() {
        return Ok(None);
    }
    if !p.is_aligned() {
        return Err((OhfStatus::ErrInvalidArg, format!("{name} is misaligned")));
    }
    Ok(Some(p))
}

/// Validate a C input array `(ptr, len)` before calling `slice::from_raw_parts`.
unsafe fn slice_from_ffi<'a, T>(
    ptr: *const T,
    len: usize,
    name: &str,
) -> Result<&'a [T], (OhfStatus, String)> {
    if len == 0 {
        return Ok(&[]);
    }
    if ptr.is_null() {
        return Err((OhfStatus::ErrNullPtr, format!("{name} is NULL with len > 0")));
    }
    if !ptr.is_aligned() {
        return Err((OhfStatus::ErrInvalidArg, format!("{name} is misaligned")));
    }
    let elem_size = std::mem::size_of::<T>().max(1);
    let max_elems = (isize::MAX as usize) / elem_size;
    if len > max_elems {
        return Err((
            OhfStatus::ErrInvalidArg,
            format!("{name} length {len} exceeds maximum addressable slice size"),
        ));
    }
    Ok(slice::from_raw_parts(ptr, len))
}

unsafe fn cstr_required<'a>(p: *const c_char, name: &str) -> Result<&'a str, (OhfStatus, String)> {
    if p.is_null() {
        return Err((OhfStatus::ErrNullPtr, format!("{name} is NULL")));
    }
    CStr::from_ptr(p)
        .to_str()
        .map_err(|_| (OhfStatus::ErrInvalidArg, format!("{name} is not valid UTF-8")))
}

unsafe fn cstr_optional<'a>(
    p: *const c_char,
    name: &str,
) -> Result<Option<&'a str>, (OhfStatus, String)> {
    if p.is_null() {
        return Ok(None);
    }
    CStr::from_ptr(p)
        .to_str()
        .map(Some)
        .map_err(|_| (OhfStatus::ErrInvalidArg, format!("{name} is not valid UTF-8")))
}

fn copy_c_buf(src: &str, dst: &mut [c_char]) {
    dst.fill(0);
    if dst.is_empty() {
        return;
    }
    let bytes = src.as_bytes();
    let n = bytes.len().min(dst.len() - 1);
    for i in 0..n {
        dst[i] = bytes[i] as c_char;
    }
}

fn into_boxed_raw<T>(v: Vec<T>) -> (*mut T, usize) {
    if v.is_empty() {
        return (ptr::null_mut(), 0);
    }
    let boxed: Box<[T]> = v.into_boxed_slice();
    let len = boxed.len();
    let ptr = Box::into_raw(boxed) as *mut T;
    (ptr, len)
}

unsafe fn free_boxed_raw<T>(ptr: *mut T, len: usize) {
    if !ptr.is_null() && len > 0 {
        let slice_ptr = ptr::slice_from_raw_parts_mut(ptr, len);
        let _ = Box::from_raw(slice_ptr);
    }
}

fn string_to_c_heap(s: String) -> Result<*mut c_char, (OhfStatus, String)> {
    let clean = if s.contains('\0') {
        s.replace('\0', " ")
    } else {
        s
    };
    CString::new(clean)
        .map(CString::into_raw)
        .map_err(|e| (OhfStatus::ErrInternal, e.to_string()))
}

fn map_engine_error(e: EngineError) -> (OhfStatus, String) {
    let msg = e.to_string();
    let code = match e {
        EngineError::Callsign(_) | EngineError::InvalidArgument(_) => OhfStatus::ErrInvalidArg,
        EngineError::Regulatory(_) => OhfStatus::ErrRegulatory,
        EngineError::Phy(_) => OhfStatus::ErrPhy,
        EngineError::Busy(_) => OhfStatus::ErrBusy,
    };
    (code, msg)
}

// ============================================================================
// Version, Introspection, Error & Memory Helpers
// ============================================================================

#[no_mangle]
pub extern "C" fn ohf_abi_version() -> u32 {
    OHF_ABI_VERSION
}

#[no_mangle]
pub extern "C" fn ohf_version_string() -> *const c_char {
    VERSION_CSTR.as_ptr() as *const c_char
}

#[no_mangle]
pub extern "C" fn ohf_simd_backend() -> *const c_char {
    match active_backend() {
        SimdBackend::Avx2Fma => SIMD_AVX2_CSTR.as_ptr() as *const c_char,
        SimdBackend::Neon => SIMD_NEON_CSTR.as_ptr() as *const c_char,
        SimdBackend::Scalar => SIMD_SCALAR_CSTR.as_ptr() as *const c_char,
    }
}

#[no_mangle]
pub extern "C" fn ohf_last_error() -> *const c_char {
    catch_unwind(|| {
        LAST_ERROR.with(|slot| {
            slot.borrow()
                .as_ref()
                .map(|c| c.as_ptr())
                .unwrap_or(ptr::null())
        })
    })
    .unwrap_or(ptr::null())
}

#[no_mangle]
pub unsafe extern "C" fn ohf_free_string(s: *mut c_char) {
    ffi_void(|| {
        if !s.is_null() {
            let _ = CString::from_raw(s);
        }
    });
}

#[no_mangle]
pub unsafe extern "C" fn ohf_free_f32(ptr: *mut f32, len: usize) {
    ffi_void(|| {
        free_boxed_raw(ptr, len);
    });
}

// ============================================================================
// Tier 1: L1 PHY (`ohf_phy_t`)
// ============================================================================

pub struct OhfPhy {
    modem: HarqPhyModem,
}

#[repr(C)]
pub struct OhfTxBurst {
    pub audio: *mut f32,
    pub audio_len: usize,
    pub sample_rate_hz: u32,
    pub duration_sec: f64,
}

#[repr(C)]
pub struct OhfRxResult {
    pub detected: i32,
    pub header_ok: i32,
    pub payload_ok: i32,
    pub is_beacon: i32,
    pub narrow_mode: i32,
    pub harq_combined: i32,
    pub gear_id: i32,
    pub seq_num: u16,
    pub rv: u8,
    pub next_rv_needed: u8,
    pub snr_db: f64,
    pub evm_db: f64,
    pub cfo_hz: f64,
    pub sro_ppm: f64,
    pub carrier_hz: f64,
    pub delay_spread_ms: f64,
    pub doppler_coherence: f64,
    pub src_callsign: [c_char; 16],
    pub beacon_grid: [c_char; 12],
    pub beacon_pwr_dbm: u8,
    pub beacon_caps: u8,
    pub payload: *mut u8,
    pub payload_len: usize,
}

impl Default for OhfRxResult {
    fn default() -> Self {
        Self {
            detected: 0,
            header_ok: 0,
            payload_ok: 0,
            is_beacon: 0,
            narrow_mode: 0,
            harq_combined: 0,
            gear_id: -1,
            seq_num: 0,
            rv: 0,
            next_rv_needed: 0,
            snr_db: -30.0,
            evm_db: 0.0,
            cfo_hz: 0.0,
            sro_ppm: 0.0,
            carrier_hz: USB_CARRIER_HZ as f64,
            delay_spread_ms: 0.0,
            doppler_coherence: 0.0,
            src_callsign: [0; 16],
            beacon_grid: [0; 12],
            beacon_pwr_dbm: 0,
            beacon_caps: 0,
            payload: ptr::null_mut(),
            payload_len: 0,
        }
    }
}

fn rx_result_to_c(res: HarqRxResult) -> OhfRxResult {
    let mut out = OhfRxResult {
        detected: i32::from(res.detected),
        header_ok: i32::from(res.header_ok),
        payload_ok: i32::from(res.payload_ok),
        harq_combined: i32::from(res.harq_combined),
        rv: res.rv,
        next_rv_needed: res.next_rv_needed,
        snr_db: res.est_snr_db,
        evm_db: res.evm_db,
        cfo_hz: res.total_cfo_hz,
        sro_ppm: res.sro_ppm,
        carrier_hz: res.carrier_hz,
        delay_spread_ms: res.delay_spread_ms,
        doppler_coherence: res.doppler_coherence,
        ..OhfRxResult::default()
    };
    if let Some(hdr) = res.header {
        out.is_beacon = i32::from(hdr.is_beacon);
        out.narrow_mode = i32::from(hdr.narrow_mode);
        out.gear_id = OhfGear::to_i32(hdr.gear_id);
        out.seq_num = hdr.seq_num;
        copy_c_buf(&hdr.callsign, &mut out.src_callsign);
        if let Some(b) = hdr.beacon {
            copy_c_buf(&b.grid, &mut out.beacon_grid);
            out.beacon_pwr_dbm = b.pwr_dbm;
            out.beacon_caps = b.caps;
        }
    }
    if res.payload_ok && !res.payload.is_empty() {
        let (p, n) = into_boxed_raw(res.payload);
        out.payload = p;
        out.payload_len = n;
    }
    out
}

#[no_mangle]
pub extern "C" fn ohf_phy_new(max_harq_entries: usize) -> *mut OhfPhy {
    ffi_ptr(|| {
        let cap = if max_harq_entries == 0 {
            64
        } else {
            max_harq_entries
        };
        Ok(Box::into_raw(Box::new(OhfPhy {
            modem: HarqPhyModem::new(cap),
        })))
    })
}

#[no_mangle]
pub unsafe extern "C" fn ohf_phy_free(phy: *mut OhfPhy) {
    ffi_void(|| {
        if !phy.is_null() {
            let _ = Box::from_raw(phy);
        }
    });
}

#[no_mangle]
pub unsafe extern "C" fn ohf_phy_clear_harq(phy: *mut OhfPhy) -> OhfStatus {
    ffi_status(|| {
        let Some(p) = phy.as_mut() else {
            return Err((OhfStatus::ErrNullPtr, "phy is NULL".to_owned()));
        };
        p.modem.clear_all_harq();
        Ok(())
    })
}

#[no_mangle]
pub unsafe extern "C" fn ohf_phy_encode_burst(
    phy: *const OhfPhy,
    payload: *const u8,
    payload_len: usize,
    gear: i32,
    callsign: *const c_char,
    seq_num: u16,
    rv: u8,
    carrier_hz: f64,
    peak_dbfs: f64,
    out_burst: *mut OhfTxBurst,
) -> OhfStatus {
    ffi_status(|| {
        let Some(p) = phy.as_ref() else {
            return Err((OhfStatus::ErrNullPtr, "phy is NULL".to_owned()));
        };
        let out_ptr = check_out_ptr(out_burst, "out_burst")?;
        let data = slice_from_ffi(payload, payload_len, "payload")?;
        let Some(gear_id) = OhfGear::from_i32(gear) else {
            return Err((OhfStatus::ErrInvalidArg, format!("invalid gear: {gear}")));
        };
        let call = cstr_required(callsign, "callsign")?;
        let c_hz = if carrier_hz > 0.0 && carrier_hz.is_finite() {
            carrier_hz
        } else {
            USB_CARRIER_HZ as f64
        };
        let dbfs = if peak_dbfs == 0.0 || !peak_dbfs.is_finite() {
            -1.5
        } else {
            peak_dbfs
        };

        let tx = p
            .modem
            .encode_harq_burst(data, gear_id, call, seq_num, rv, c_hz, dbfs)
            .map_err(|e| (OhfStatus::ErrPhy, e.to_string()))?;
        let audio_f32: Vec<f32> = tx.usb_audio.iter().map(|&v| v as f32).collect();
        let (ptr, len) = into_boxed_raw(audio_f32);
        out_ptr.write(OhfTxBurst {
            audio: ptr,
            audio_len: len,
            sample_rate_hz: AUDIO_FS_HZ,
            duration_sec: tx.duration_sec,
        });
        Ok(())
    })
}

#[no_mangle]
pub unsafe extern "C" fn ohf_phy_encode_beacon(
    phy: *const OhfPhy,
    callsign: *const c_char,
    grid: *const c_char,
    pwr_dbm: u8,
    caps: u8,
    seq_num: u16,
    narrow_mode: i32,
    carrier_hz: f64,
    peak_dbfs: f64,
    out_burst: *mut OhfTxBurst,
) -> OhfStatus {
    ffi_status(|| {
        let Some(p) = phy.as_ref() else {
            return Err((OhfStatus::ErrNullPtr, "phy is NULL".to_owned()));
        };
        let out_ptr = check_out_ptr(out_burst, "out_burst")?;
        if pwr_dbm > 63 {
            return Err((
                OhfStatus::ErrInvalidArg,
                format!("pwr_dbm {pwr_dbm} exceeds wire max 63"),
            ));
        }
        let call = cstr_required(callsign, "callsign")?;
        let grid_s = cstr_optional(grid, "grid")?.unwrap_or("");
        let c_hz = if carrier_hz > 0.0 && carrier_hz.is_finite() {
            carrier_hz
        } else {
            USB_CARRIER_HZ as f64
        };
        let dbfs = if peak_dbfs == 0.0 || !peak_dbfs.is_finite() {
            -1.5
        } else {
            peak_dbfs
        };
        let tx = p
            .modem
            .encode_beacon(
                call,
                grid_s,
                pwr_dbm,
                caps,
                seq_num,
                narrow_mode != 0,
                c_hz,
                dbfs,
            )
            .map_err(|e| (OhfStatus::ErrPhy, e.to_string()))?;
        let audio_f32: Vec<f32> = tx.usb_audio.iter().map(|&v| v as f32).collect();
        let (ptr, len) = into_boxed_raw(audio_f32);
        out_ptr.write(OhfTxBurst {
            audio: ptr,
            audio_len: len,
            sample_rate_hz: AUDIO_FS_HZ,
            duration_sec: tx.duration_sec,
        });
        Ok(())
    })
}

#[no_mangle]
pub unsafe extern "C" fn ohf_tx_burst_free(burst: *mut OhfTxBurst) {
    ffi_void(|| {
        if let Some(b) = burst.as_mut() {
            free_boxed_raw(b.audio, b.audio_len);
            b.audio = ptr::null_mut();
            b.audio_len = 0;
            b.sample_rate_hz = 0;
            b.duration_sec = 0.0;
        }
    });
}

#[no_mangle]
pub unsafe extern "C" fn ohf_phy_decode_audio_f32(
    phy: *mut OhfPhy,
    samples: *const f32,
    len: usize,
    sample_rate_hz: f64,
    carrier_hz: f64,
    mode: i32,
    max_cfo_hz: f64,
    turbo_passes: usize,
    out_result: *mut OhfRxResult,
) -> OhfStatus {
    ffi_status(|| {
        let Some(p) = phy.as_mut() else {
            return Err((OhfStatus::ErrNullPtr, "phy is NULL".to_owned()));
        };
        let out_ptr = check_out_ptr(out_result, "out_result")?;
        let raw = slice_from_ffi(samples, len, "samples")?;
        let Some(dec_mode) = OhfDecodeMode::from_i32(mode) else {
            return Err((
                OhfStatus::ErrInvalidArg,
                format!("invalid decode mode: {mode}"),
            ));
        };
        let fs = if sample_rate_hz > 0.0 && sample_rate_hz.is_finite() {
            sample_rate_hz
        } else {
            AUDIO_FS_HZ as f64
        };
        let c_hz = if carrier_hz > 0.0 && carrier_hz.is_finite() {
            carrier_hz
        } else {
            USB_CARRIER_HZ as f64
        };
        let cfo = if max_cfo_hz > 0.0 && max_cfo_hz.is_finite() {
            max_cfo_hz
        } else {
            250.0
        };
        let passes = if turbo_passes == 0 { 3 } else { turbo_passes };
        let audio: Vec<f64> = raw.iter().map(|&v| v as f64).collect();
        let res = p
            .modem
            .decode_harq_usb_audio(&audio, fs, c_hz, dec_mode, cfo, None, passes);
        out_ptr.write(rx_result_to_c(res));
        Ok(())
    })
}

#[no_mangle]
pub unsafe extern "C" fn ohf_phy_decode_audio_f64(
    phy: *mut OhfPhy,
    samples: *const f64,
    len: usize,
    sample_rate_hz: f64,
    carrier_hz: f64,
    mode: i32,
    max_cfo_hz: f64,
    turbo_passes: usize,
    out_result: *mut OhfRxResult,
) -> OhfStatus {
    ffi_status(|| {
        let Some(p) = phy.as_mut() else {
            return Err((OhfStatus::ErrNullPtr, "phy is NULL".to_owned()));
        };
        let out_ptr = check_out_ptr(out_result, "out_result")?;
        let audio = slice_from_ffi(samples, len, "samples")?;
        let Some(dec_mode) = OhfDecodeMode::from_i32(mode) else {
            return Err((
                OhfStatus::ErrInvalidArg,
                format!("invalid decode mode: {mode}"),
            ));
        };
        let fs = if sample_rate_hz > 0.0 && sample_rate_hz.is_finite() {
            sample_rate_hz
        } else {
            AUDIO_FS_HZ as f64
        };
        let c_hz = if carrier_hz > 0.0 && carrier_hz.is_finite() {
            carrier_hz
        } else {
            USB_CARRIER_HZ as f64
        };
        let cfo = if max_cfo_hz > 0.0 && max_cfo_hz.is_finite() {
            max_cfo_hz
        } else {
            250.0
        };
        let passes = if turbo_passes == 0 { 3 } else { turbo_passes };
        let res = p
            .modem
            .decode_harq_usb_audio(audio, fs, c_hz, dec_mode, cfo, None, passes);
        out_ptr.write(rx_result_to_c(res));
        Ok(())
    })
}

#[no_mangle]
pub unsafe extern "C" fn ohf_rx_result_free(res: *mut OhfRxResult) {
    ffi_void(|| {
        if let Some(r) = res.as_mut() {
            free_boxed_raw(r.payload, r.payload_len);
            *r = OhfRxResult::default();
        }
    });
}

#[no_mangle]
pub unsafe extern "C" fn ohf_phy_generate_cw_id(
    text: *const c_char,
    sample_rate_hz: u32,
    tone_hz: f64,
    wpm: f64,
    amplitude: f64,
    out_samples: *mut *mut f32,
    out_len: *mut usize,
) -> OhfStatus {
    ffi_status(|| {
        let os_ptr = check_out_ptr(out_samples, "out_samples")?;
        let ol_ptr = check_out_ptr(out_len, "out_len")?;
        let txt = cstr_required(text, "text")?;
        let mut params = CwAudioParams::default();
        if sample_rate_hz > 0 {
            params.fs_hz = sample_rate_hz as f64;
        }
        if tone_hz > 0.0 && tone_hz.is_finite() {
            params.tone_hz = tone_hz;
        }
        if wpm > 0.0 && wpm.is_finite() {
            params.wpm = wpm;
        }
        if amplitude > 0.0 && amplitude.is_finite() {
            params.amplitude = amplitude;
        }
        let wav =
            generate_cw_audio(txt, params).map_err(|e| (OhfStatus::ErrPhy, e.to_string()))?;
        let f32s: Vec<f32> = wav.iter().map(|&v| v as f32).collect();
        let (ptr, len) = into_boxed_raw(f32s);
        os_ptr.write(ptr);
        ol_ptr.write(len);
        Ok(())
    })
}

// ============================================================================
// Tier 2: Channel BUSY (`ohf_busy_t`) & Streaming Burst Detector (`ohf_detector_t`)
// ============================================================================

pub struct OhfBusy {
    inner: ChannelBusyDetector,
}

#[no_mangle]
pub extern "C" fn ohf_busy_new(
    sample_rate_hz: f64,
    threshold_offset_db: f64,
    votes_needed: usize,
    votes_window: usize,
) -> *mut OhfBusy {
    ffi_ptr(|| {
        let mut cfg = BusyDetectorConfig::default();
        if sample_rate_hz > 0.0 && sample_rate_hz.is_finite() {
            cfg.fs_audio = sample_rate_hz;
        }
        if threshold_offset_db.is_finite() {
            cfg.threshold_offset_db = threshold_offset_db;
        }
        if votes_needed > 0 {
            cfg.votes_needed = votes_needed;
            cfg.votes_window = votes_window.max(votes_needed);
        }
        Ok(Box::into_raw(Box::new(OhfBusy {
            inner: ChannelBusyDetector::new(cfg),
        })))
    })
}

#[no_mangle]
pub unsafe extern "C" fn ohf_busy_free(busy: *mut OhfBusy) {
    ffi_void(|| {
        if !busy.is_null() {
            let _ = Box::from_raw(busy);
        }
    });
}

#[no_mangle]
pub unsafe extern "C" fn ohf_busy_push_f32(
    busy: *mut OhfBusy,
    samples: *const f32,
    len: usize,
    out_is_busy: *mut i32,
) -> OhfStatus {
    ffi_status(|| {
        let Some(b) = busy.as_mut() else {
            return Err((OhfStatus::ErrNullPtr, "busy is NULL".to_owned()));
        };
        let out_opt = check_opt_out_ptr(out_is_busy, "out_is_busy")?;
        let raw = slice_from_ffi(samples, len, "samples")?;
        let buf: Vec<f64> = raw.iter().map(|&v| v as f64).collect();
        let state = b.inner.push(&buf);
        if let Some(o) = out_opt {
            o.write(i32::from(state));
        }
        Ok(())
    })
}

#[no_mangle]
pub unsafe extern "C" fn ohf_busy_push_f64(
    busy: *mut OhfBusy,
    samples: *const f64,
    len: usize,
    out_is_busy: *mut i32,
) -> OhfStatus {
    ffi_status(|| {
        let Some(b) = busy.as_mut() else {
            return Err((OhfStatus::ErrNullPtr, "busy is NULL".to_owned()));
        };
        let out_opt = check_opt_out_ptr(out_is_busy, "out_is_busy")?;
        let buf = slice_from_ffi(samples, len, "samples")?;
        let state = b.inner.push(buf);
        if let Some(o) = out_opt {
            o.write(i32::from(state));
        }
        Ok(())
    })
}

#[no_mangle]
pub unsafe extern "C" fn ohf_busy_is_busy(busy: *const OhfBusy) -> i32 {
    catch_unwind(AssertUnwindSafe(|| {
        busy.as_ref().map(|b| i32::from(b.inner.is_busy())).unwrap_or(0)
    }))
    .unwrap_or_default()
}

#[no_mangle]
pub unsafe extern "C" fn ohf_busy_reset(busy: *mut OhfBusy, band_key: *const c_char) -> OhfStatus {
    ffi_status(|| {
        let Some(b) = busy.as_mut() else {
            return Err((OhfStatus::ErrNullPtr, "busy is NULL".to_owned()));
        };
        let band = cstr_optional(band_key, "band_key")?;
        b.inner.reset();
        if let Some(bk) = band.filter(|s| !s.trim().is_empty()) {
            b.inner.request_band_context(Some(bk), false);
        }
        Ok(())
    })
}

pub struct OhfDetector {
    inner: MultiSlotBurstDetector,
}

pub type OhfDetectedBurstCb = Option<
    unsafe extern "C" fn(
        audio: *const f32,
        audio_len: usize,
        sample_rate_hz: f64,
        carrier_hz: f64,
        mode_hint: i32,
        user_data: *mut c_void,
    ),
>;

#[no_mangle]
pub unsafe extern "C" fn ohf_detector_new(
    sample_rate_hz: f64,
    wide_carrier_hz: f64,
    narrow_slots_hz: *const f64,
    num_narrow_slots: usize,
    enable_wide: i32,
    scan_interval_sec: f64,
) -> *mut OhfDetector {
    ffi_ptr(|| {
        let slots = slice_from_ffi(narrow_slots_hz, num_narrow_slots, "narrow_slots_hz")
            .map_err(|(_, m)| m)?;
        let fs = if sample_rate_hz > 0.0 && sample_rate_hz.is_finite() {
            sample_rate_hz
        } else {
            AUDIO_FS_HZ as f64
        };
        let wc = if wide_carrier_hz > 0.0 && wide_carrier_hz.is_finite() {
            wide_carrier_hz
        } else {
            USB_CARRIER_HZ as f64
        };
        let scan_sec = if scan_interval_sec > 0.0 && scan_interval_sec.is_finite() {
            scan_interval_sec
        } else if slots.is_empty() {
            0.25
        } else {
            0.35
        };
        Ok(Box::into_raw(Box::new(OhfDetector {
            inner: MultiSlotBurstDetector::new(fs, wc, slots, enable_wide != 0, scan_sec, None),
        })))
    })
}

#[no_mangle]
pub unsafe extern "C" fn ohf_detector_free(det: *mut OhfDetector) {
    ffi_void(|| {
        if !det.is_null() {
            let _ = Box::from_raw(det);
        }
    });
}

#[no_mangle]
pub unsafe extern "C" fn ohf_detector_push_f32(
    det: *mut OhfDetector,
    samples: *const f32,
    len: usize,
    skip_idle_scan: i32,
    cb: OhfDetectedBurstCb,
    user_data: *mut c_void,
) -> OhfStatus {
    ffi_status(|| {
        let Some(d) = det.as_mut() else {
            return Err((OhfStatus::ErrNullPtr, "det is NULL".to_owned()));
        };
        let raw = slice_from_ffi(samples, len, "samples")?;
        if raw.is_empty() {
            return Ok(());
        }
        let buf: Vec<f64> = raw.iter().map(|&v| v as f64).collect();
        let bursts = d.inner.push(&buf, skip_idle_scan != 0);
        if let Some(func) = cb {
            for pkt in bursts {
                let f32s: Vec<f32> = pkt.audio.iter().map(|&v| v as f32).collect();
                let ptr = if f32s.is_empty() {
                    ptr::null()
                } else {
                    f32s.as_ptr()
                };
                let mode = OhfDecodeMode::from_decode_mode(pkt.mode_hint) as i32;
                func(ptr, f32s.len(), pkt.fs_hz, pkt.carrier_hz, mode, user_data);
            }
        }
        Ok(())
    })
}

#[no_mangle]
pub unsafe extern "C" fn ohf_detector_is_busy(det: *const OhfDetector) -> i32 {
    catch_unwind(AssertUnwindSafe(|| {
        det.as_ref().map(|d| i32::from(d.inner.is_busy())).unwrap_or(0)
    }))
    .unwrap_or_default()
}

#[no_mangle]
pub unsafe extern "C" fn ohf_detector_is_burst_active(det: *const OhfDetector) -> i32 {
    catch_unwind(AssertUnwindSafe(|| {
        det.as_ref()
            .map(|d| i32::from(d.inner.is_burst_active()))
            .unwrap_or(0)
    }))
    .unwrap_or_default()
}

#[no_mangle]
pub unsafe extern "C" fn ohf_detector_reset(det: *mut OhfDetector) -> OhfStatus {
    ffi_status(|| {
        let Some(d) = det.as_mut() else {
            return Err((OhfStatus::ErrNullPtr, "det is NULL".to_owned()));
        };
        d.inner.reset();
        Ok(())
    })
}

// ============================================================================
// Tier 3: Callback-Driven Layer 2 ARQ / HARQ / ACM Engine (`ohf_engine_t`)
// ============================================================================

#[derive(Clone, Copy)]
struct SendUserData(*mut c_void);
// SAFETY: `ohf.h` explicitly documents that `user_data` must be thread-safe and remain valid until
// `ohf_engine_stop()` or `ohf_engine_free()` returns.
unsafe impl Send for SendUserData {}
unsafe impl Sync for SendUserData {}
impl SendUserData {
    #[inline]
    fn as_ptr(self) -> *mut c_void {
        self.0
    }
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct OhfEngineConfig {
    pub struct_size: u32,
    pub callsign: *const c_char,
    pub bandplan_profile: *const c_char,
    pub sample_rate_hz: f64,
    pub wide_carrier_hz: f64,
    pub dial_freq_hz: f64,
    pub ack_timeout_sec: f64,
    pub narrow_only: i32,
    pub unattended: i32,
    pub ignore_busy: i32,
    pub monitor_dgrams: i32,
    pub cw_id_enabled: i32,
    pub enforce_bandplan: i32,
    /// Half-duplex RX→TX turnaround guard (seconds) after a received burst before keying a reply.
    /// Default 0.38 s (real radio); set 0.0 for in-process loopback. Negative/non-finite = default.
    pub rx_turnaround_sec: f64,
    /// Yield (seconds) after a mid-transfer SACK / HARQ NACK. Default 1.8 s; 0.0 for loopback.
    pub post_sack_yield_sec: f64,
    /// Delay (seconds) between `on_ptt(1)` and `on_tx_audio` so the radio's T/R relay settles.
    /// Default 0.12 s; 0.0 for loopback or when the host adds its own lead.
    pub ptt_lead_sec: f64,
    /// Optional 500 Hz narrow RX monitor slot centers (Hz). NULL/0 = single-carrier mode (narrow
    /// bursts heard only on `wide_carrier_hz`, same as the soundcard backend's default).
    pub narrow_slots_hz: *const f64,
    pub num_narrow_slots: usize,
}

const DEFAULT_RX_TURNAROUND_SEC: f64 = 0.38;
const DEFAULT_POST_SACK_YIELD_SEC: f64 = 1.8;
const DEFAULT_PTT_LEAD_SEC: f64 = 0.12;
/// Longest single guard/yield/lead the C config may request (keeps a typo from stalling the link).
const MAX_TIMING_SEC: f64 = 10.0;

fn timing_or_default(v: f64, default: f64) -> Duration {
    let s = if v.is_finite() && v >= 0.0 {
        v.min(MAX_TIMING_SEC)
    } else {
        default
    };
    Duration::from_secs_f64(s)
}

pub type OhfTxAbortCb = Option<unsafe extern "C" fn(user_data: *mut c_void)>;

pub type OhfTxAudioCb = Option<
    unsafe extern "C" fn(
        samples: *const f32,
        len: usize,
        sample_rate_hz: u32,
        user_data: *mut c_void,
    ),
>;
pub type OhfPttCb = Option<unsafe extern "C" fn(keyed: i32, user_data: *mut c_void)>;
pub type OhfStreamDataCb = Option<
    unsafe extern "C" fn(
        stream_id: u8,
        offset: u64,
        data: *const u8,
        len: usize,
        fin: i32,
        user_data: *mut c_void,
    ),
>;
pub type OhfDgramRxCb = Option<
    unsafe extern "C" fn(
        src_callsign: *const c_char,
        stream_id: u8,
        data: *const u8,
        len: usize,
        snr_db: f64,
        user_data: *mut c_void,
    ),
>;
pub type OhfStateChangeCb = Option<
    unsafe extern "C" fn(
        state: *const c_char,
        peer_callsign: *const c_char,
        user_data: *mut c_void,
    ),
>;
pub type OhfStreamAbortCb = Option<
    unsafe extern "C" fn(
        stream_id: u8,
        side: *const c_char,
        by: *const c_char,
        user_data: *mut c_void,
    ),
>;
pub type OhfEventJsonCb = Option<
    unsafe extern "C" fn(
        event_type: *const c_char,
        json_payload: *const c_char,
        user_data: *mut c_void,
    ),
>;

#[repr(C)]
#[derive(Clone, Copy)]
pub struct OhfEngineCallbacks {
    pub struct_size: u32,
    pub on_tx_audio: OhfTxAudioCb,
    pub on_ptt: OhfPttCb,
    pub on_stream_data: OhfStreamDataCb,
    pub on_dgram_rx: OhfDgramRxCb,
    pub on_state_change: OhfStateChangeCb,
    pub on_stream_abort: OhfStreamAbortCb,
    pub on_event_json: OhfEventJsonCb,
    /// Called (from the thread requesting it) when Abort / TX Hold / stop wants the burst that
    /// `on_tx_audio` is currently playing cut short: the host must stop playback and return.
    pub on_tx_abort: OhfTxAbortCb,
}

struct TxActiveGuard<'a> {
    tx_active: &'a AtomicBool,
    ptt_cb: OhfPttCb,
    user_data: SendUserData,
    keyed: bool,
}

impl Drop for TxActiveGuard<'_> {
    fn drop(&mut self) {
        if self.keyed {
            if let Some(ptt) = self.ptt_cb {
                // SAFETY: caller guarantees `ptt_cb` & `user_data` live until `stop()`/`free()`.
                unsafe { ptt(0, self.user_data.as_ptr()) };
            }
        }
        self.tx_active.store(false, Ordering::Release);
    }
}

/// Half-duplex timing applied by [`FfiRigBackend`] (real-radio defaults; zero for loopback).
#[derive(Clone, Copy, Debug, PartialEq)]
struct FfiTiming {
    rx_turnaround: Duration,
    post_sack_yield: Duration,
    ptt_lead: Duration,
}

impl Default for FfiTiming {
    fn default() -> Self {
        Self {
            rx_turnaround: Duration::from_secs_f64(DEFAULT_RX_TURNAROUND_SEC),
            post_sack_yield: Duration::from_secs_f64(DEFAULT_POST_SACK_YIELD_SEC),
            ptt_lead: Duration::from_secs_f64(DEFAULT_PTT_LEAD_SEC),
        }
    }
}

struct FfiRigBackend {
    detector: Mutex<MultiSlotBurstDetector>,
    narrow_slots_hz: Mutex<Vec<f32>>,
    rx_queue: Mutex<VecDeque<RxBurstPacket>>,
    rx_cv: Condvar,
    tx_audio_cb: OhfTxAudioCb,
    ptt_cb: OhfPttCb,
    tx_abort_cb: OhfTxAbortCb,
    user_data: SendUserData,
    timing: FfiTiming,
    dial_freq_hz: Mutex<Option<f64>>,
    tx_gain: Mutex<f64>,
    tx_inhibit: AtomicBool,
    tx_stop: AtomicBool,
    abort_flag: AtomicBool,
    abort_notified: AtomicBool,
    tx_active: AtomicBool,
    last_tx_aborted: AtomicBool,
    last_tx_keyed: AtomicBool,
}

impl FfiRigBackend {
    #[allow(clippy::too_many_arguments)]
    fn new(
        fs_audio: f64,
        wide_carrier_hz: f64,
        narrow_slots_hz: &[f64],
        initial_dial_hz: Option<f64>,
        timing: FfiTiming,
        cbs: &OhfEngineCallbacks,
        user_data: SendUserData,
    ) -> Self {
        let det = MultiSlotBurstDetector::new(
            fs_audio,
            wide_carrier_hz,
            narrow_slots_hz,
            true,
            if narrow_slots_hz.is_empty() { 0.25 } else { 0.35 },
            None,
        );
        let applied: Vec<f32> = det.narrow_slots_hz.iter().map(|&f| f as f32).collect();
        Self {
            detector: Mutex::new(det),
            narrow_slots_hz: Mutex::new(applied),
            rx_queue: Mutex::new(VecDeque::new()),
            rx_cv: Condvar::new(),
            tx_audio_cb: cbs.on_tx_audio,
            ptt_cb: cbs.on_ptt,
            tx_abort_cb: cbs.on_tx_abort,
            user_data,
            timing,
            dial_freq_hz: Mutex::new(initial_dial_hz),
            tx_gain: Mutex::new(1.0),
            tx_inhibit: AtomicBool::new(false),
            tx_stop: AtomicBool::new(false),
            abort_flag: AtomicBool::new(false),
            abort_notified: AtomicBool::new(false),
            tx_active: AtomicBool::new(false),
            last_tx_aborted: AtomicBool::new(false),
            last_tx_keyed: AtomicBool::new(false),
        }
    }

    fn feed_audio(&self, samples: &[f32]) {
        if samples.is_empty() {
            return;
        }
        let buf: Vec<f64> = samples.iter().map(|&v| v as f64).collect();
        let skip = self.tx_active.load(Ordering::Acquire);
        let bursts = {
            let mut det = self.detector.lock().unwrap();
            det.push(&buf, skip)
        };
        if !bursts.is_empty() {
            let mut q = self.rx_queue.lock().unwrap();
            for pkt in bursts {
                if q.len() >= 128 {
                    q.pop_front();
                }
                q.push_back(pkt);
            }
            self.rx_cv.notify_all();
        }
    }

    fn inject_burst(&self, pkt: RxBurstPacket) {
        let mut q = self.rx_queue.lock().unwrap();
        if q.len() >= 128 {
            q.pop_front();
        }
        q.push_back(pkt);
        self.rx_cv.notify_all();
    }

    /// True while a burst is keyed and Abort / TX Hold / stop has asked for it to be cut short.
    fn tx_abort_requested(&self) -> bool {
        self.tx_active.load(Ordering::Acquire) && self.abort_pending()
    }

    fn abort_pending(&self) -> bool {
        self.abort_flag.load(Ordering::Acquire)
            || self.tx_stop.load(Ordering::Acquire)
            || self.tx_inhibit.load(Ordering::Acquire)
    }

    /// Tell the host (once per burst) to stop the audio `on_tx_audio` is playing right now.
    fn notify_host_abort(&self) {
        if !self.tx_active.load(Ordering::Acquire) {
            return;
        }
        if self.abort_notified.swap(true, Ordering::AcqRel) {
            return;
        }
        if let Some(cb) = self.tx_abort_cb {
            // SAFETY: caller supplied `cb` and valid, thread-safe `user_data` for engine lifetime.
            unsafe { cb(self.user_data.as_ptr()) };
        }
    }

    /// Sleep up to `d`, returning `false` early if the burst is aborted meanwhile.
    fn wait_unless_aborted(&self, d: Duration) -> bool {
        let deadline = std::time::Instant::now() + d;
        loop {
            if self.abort_pending() {
                return false;
            }
            let now = std::time::Instant::now();
            if now >= deadline {
                return true;
            }
            std::thread::sleep((deadline - now).min(Duration::from_millis(5)));
        }
    }
}

impl L2RigBackend for FfiRigBackend {
    fn transmit(&self, _baseband_iq: &[num_complex::Complex64], usb_audio: &[f64]) {
        if self.tx_stop.load(Ordering::Acquire) || self.tx_inhibit.load(Ordering::Acquire) {
            self.last_tx_aborted.store(true, Ordering::Release);
            self.last_tx_keyed.store(false, Ordering::Release);
            return;
        }
        // A new burst starts with no pending abort: an Abort / TX Hold requested while idle must
        // not cancel the first transmission after the hold is lifted (the engine only aborts an
        // in-flight burst via `is_tx_active()`, so nothing real is lost by clearing it here).
        self.abort_flag.store(false, Ordering::Release);
        self.abort_notified.store(false, Ordering::Release);
        self.last_tx_aborted.store(false, Ordering::Release);
        self.last_tx_keyed.store(true, Ordering::Release);
        self.tx_active.store(true, Ordering::Release);

        let mut guard = TxActiveGuard {
            tx_active: &self.tx_active,
            ptt_cb: self.ptt_cb,
            user_data: self.user_data,
            keyed: false,
        };

        let gain = *self.tx_gain.lock().unwrap();
        let f32_audio: Vec<f32> = usb_audio.iter().map(|&s| (s * gain) as f32).collect();

        if self.abort_pending() {
            self.last_tx_aborted.store(true, Ordering::Release);
            self.last_tx_keyed.store(false, Ordering::Release);
            drop(guard);
            return;
        }
        if let Some(ptt) = self.ptt_cb {
            // SAFETY: caller supplied `ptt` and valid `user_data` for engine lifetime.
            unsafe { ptt(1, self.user_data.as_ptr()) };
            guard.keyed = true;
            if !self.timing.ptt_lead.is_zero() && !self.wait_unless_aborted(self.timing.ptt_lead)
            {
                self.last_tx_aborted.store(true, Ordering::Release);
                drop(guard);
                return;
            }
        }
        if let Some(tx_cb) = self.tx_audio_cb {
            if !self.abort_pending() {
                let ptr = if f32_audio.is_empty() {
                    ptr::null()
                } else {
                    f32_audio.as_ptr()
                };
                // SAFETY: caller supplied `tx_cb` and valid `user_data` for engine lifetime.
                unsafe {
                    tx_cb(ptr, f32_audio.len(), AUDIO_FS_HZ, self.user_data.as_ptr());
                }
            }
        }
        if self.abort_pending() {
            self.last_tx_aborted.store(true, Ordering::Release);
        }
        drop(guard);
    }

    fn receive(&self, timeout: Duration) -> Option<RxBurstPacket> {
        let mut q = self.rx_queue.lock().unwrap();
        if let Some(pkt) = q.pop_front() {
            return Some(pkt);
        }
        if timeout.is_zero() || self.tx_stop.load(Ordering::Acquire) {
            return None;
        }
        let (mut q2, _) = self.rx_cv.wait_timeout(q, timeout).unwrap();
        q2.pop_front()
    }

    fn is_channel_busy(&self) -> bool {
        self.detector.lock().unwrap().is_channel_busy()
    }

    fn is_burst_active(&self) -> bool {
        self.detector.lock().unwrap().is_burst_active()
    }

    fn is_burst_active_near(&self, carrier_hz: f64, narrow: bool) -> bool {
        let spans = self.detector.lock().unwrap().active_burst_spans();
        spans
            .into_iter()
            .any(|(b_hz, b_narrow)| burst_overlaps_session(b_hz, b_narrow, carrier_hz, narrow))
    }

    fn is_tx_active(&self) -> bool {
        self.tx_active.load(Ordering::Acquire)
    }

    fn was_tx_aborted(&self) -> bool {
        self.last_tx_aborted.load(Ordering::Acquire)
    }

    fn was_tx_keyed(&self) -> bool {
        self.last_tx_keyed.load(Ordering::Acquire)
    }

    fn rx_turnaround_guard(&self) -> Duration {
        self.timing.rx_turnaround
    }

    fn post_sack_yield(&self) -> Duration {
        self.timing.post_sack_yield
    }

    fn abort_tx(&self) {
        self.abort_flag.store(true, Ordering::Release);
        self.last_tx_aborted.store(true, Ordering::Release);
        self.notify_host_abort();
        let _guard = self.rx_queue.lock().unwrap();
        self.rx_cv.notify_all();
    }

    fn stop_tx(&self) {
        self.tx_stop.store(true, Ordering::Release);
        self.abort_flag.store(true, Ordering::Release);
        self.last_tx_aborted.store(true, Ordering::Release);
        self.notify_host_abort();
        let _guard = self.rx_queue.lock().unwrap();
        self.rx_cv.notify_all();
    }

    fn clear_tx_stop(&self) {
        self.tx_stop.store(false, Ordering::Release);
        self.abort_flag.store(false, Ordering::Release);
    }

    fn set_tx_inhibit(&self, enabled: bool) {
        self.tx_inhibit.store(enabled, Ordering::Release);
        if enabled {
            self.abort_flag.store(true, Ordering::Release);
            self.last_tx_aborted.store(true, Ordering::Release);
            self.notify_host_abort();
        } else {
            self.abort_flag.store(false, Ordering::Release);
        }
    }

    fn get_narrow_slots_hz(&self) -> Vec<f32> {
        self.narrow_slots_hz.lock().unwrap().clone()
    }

    fn set_narrow_slots_hz(&self, slots_hz: &[f64]) -> Option<Vec<f32>> {
        // Update the reported list while still holding the detector lock (#69 ordering).
        let mut det = self.detector.lock().unwrap();
        let applied: Vec<f32> = det
            .set_narrow_slots(slots_hz)
            .into_iter()
            .map(|f| f as f32)
            .collect();
        *self.narrow_slots_hz.lock().unwrap() = applied.clone();
        Some(applied)
    }

    fn notify_peer_frame_decoded(&self) {
        self.detector.lock().unwrap().clear_busy_hang();
    }

    fn get_dial_freq_hz(&self) -> Option<f64> {
        *self.dial_freq_hz.lock().unwrap()
    }

    fn set_dial_freq_hz(&self, freq_hz: f64) -> (bool, String) {
        if !freq_hz.is_finite() || freq_hz <= 0.0 {
            *self.dial_freq_hz.lock().unwrap() = None;
            return (true, "cleared".to_owned());
        }
        *self.dial_freq_hz.lock().unwrap() = Some(freq_hz);
        (true, "manual".to_owned())
    }

    fn get_tx_gain(&self) -> f64 {
        *self.tx_gain.lock().unwrap()
    }

    fn set_tx_gain(&self, gain: f64) -> f64 {
        let clamped = gain.clamp(0.05, 1.0);
        *self.tx_gain.lock().unwrap() = clamped;
        clamped
    }

    fn reset_busy_baseline(&self, band: Option<&str>) {
        let mut det = self.detector.lock().unwrap();
        det.busy_detector.reset();
        if let Some(b) = band {
            det.busy_detector.request_band_context(Some(b), false);
        }
    }

    fn request_busy_band_context(&self, band: &str, initial: bool) {
        self.detector
            .lock()
            .unwrap()
            .busy_detector
            .request_band_context(Some(band), initial);
    }

    fn request_busy_sensitivity(
        &self,
        offset_db: f64,
        votes_needed: usize,
        votes_window: usize,
    ) -> bool {
        self.detector
            .lock()
            .unwrap()
            .busy_detector
            .request_sensitivity(offset_db, votes_needed, votes_window);
        true
    }
}

pub struct OhfEngine {
    engine: OpenHFLinkEngine,
    backend: Arc<FfiRigBackend>,
}

fn emit_json_event(
    cb: OhfEventJsonCb,
    ud: SendUserData,
    kind: &'static str,
    val: &serde_json::Value,
) {
    let Some(func) = cb else { return };
    let Ok(et) = CString::new(kind) else { return };
    let Ok(js) = CString::new(val.to_string()) else {
        return;
    };
    // SAFETY: `func` and `ud` are valid for the lifetime of the engine.
    unsafe { func(et.as_ptr(), js.as_ptr(), ud.as_ptr()) };
}

#[no_mangle]
pub extern "C" fn ohf_engine_config_default(callsign: *const c_char) -> OhfEngineConfig {
    OhfEngineConfig {
        struct_size: std::mem::size_of::<OhfEngineConfig>() as u32,
        callsign,
        bandplan_profile: ptr::null(),
        sample_rate_hz: AUDIO_FS_HZ as f64,
        wide_carrier_hz: USB_CARRIER_HZ as f64,
        dial_freq_hz: 0.0,
        ack_timeout_sec: 4.0,
        narrow_only: 0,
        unattended: 0,
        ignore_busy: 0,
        monitor_dgrams: 0,
        cw_id_enabled: 1,
        enforce_bandplan: 0,
        rx_turnaround_sec: DEFAULT_RX_TURNAROUND_SEC,
        post_sack_yield_sec: DEFAULT_POST_SACK_YIELD_SEC,
        ptt_lead_sec: DEFAULT_PTT_LEAD_SEC,
        narrow_slots_hz: ptr::null(),
        num_narrow_slots: 0,
    }
}

#[no_mangle]
pub unsafe extern "C" fn ohf_engine_new(
    cfg: *const OhfEngineConfig,
    cbs: *const OhfEngineCallbacks,
    user_data: *mut c_void,
) -> *mut OhfEngine {
    ffi_ptr(|| {
        let Some(c) = cfg.as_ref() else {
            return Err("cfg is NULL".to_owned());
        };
        if c.struct_size as usize != std::mem::size_of::<OhfEngineConfig>() {
            return Err(format!(
                "cfg.struct_size mismatch: got {}, expected {}",
                c.struct_size,
                std::mem::size_of::<OhfEngineConfig>()
            ));
        }
        let call = cstr_required(c.callsign, "cfg.callsign").map_err(|(_, m)| m)?;
        let profile = match cstr_optional(c.bandplan_profile, "cfg.bandplan_profile")
            .map_err(|(_, m)| m)?
        {
            Some(id) if !id.trim().is_empty() => builtin_profile(id.trim())
                .ok_or_else(|| format!("unknown bandplan profile: {id}"))?,
            _ => default_profile(),
        };

        let c_cbs = match cbs.as_ref() {
            Some(cb_ref) => {
                if cb_ref.struct_size as usize != std::mem::size_of::<OhfEngineCallbacks>() {
                    return Err(format!(
                        "cbs.struct_size mismatch: got {}, expected {}",
                        cb_ref.struct_size,
                        std::mem::size_of::<OhfEngineCallbacks>()
                    ));
                }
                *cb_ref
            }
            None => OhfEngineCallbacks {
                struct_size: std::mem::size_of::<OhfEngineCallbacks>() as u32,
                on_tx_audio: None,
                on_ptt: None,
                on_stream_data: None,
                on_dgram_rx: None,
                on_state_change: None,
                on_stream_abort: None,
                on_event_json: None,
                on_tx_abort: None,
            },
        };

        let fs = if c.sample_rate_hz > 0.0 && c.sample_rate_hz.is_finite() {
            c.sample_rate_hz
        } else {
            AUDIO_FS_HZ as f64
        };
        let wc = if c.wide_carrier_hz > 0.0 && c.wide_carrier_hz.is_finite() {
            c.wide_carrier_hz
        } else {
            USB_CARRIER_HZ as f64
        };
        let dial = if c.dial_freq_hz > 0.0 && c.dial_freq_hz.is_finite() {
            Some(c.dial_freq_hz)
        } else {
            None
        };

        let ud = SendUserData(user_data);
        let slots = slice_from_ffi(c.narrow_slots_hz, c.num_narrow_slots, "cfg.narrow_slots_hz")
            .map_err(|(_, m)| m)?;
        let timing = FfiTiming {
            rx_turnaround: timing_or_default(c.rx_turnaround_sec, DEFAULT_RX_TURNAROUND_SEC),
            post_sack_yield: timing_or_default(c.post_sack_yield_sec, DEFAULT_POST_SACK_YIELD_SEC),
            ptt_lead: timing_or_default(c.ptt_lead_sec, DEFAULT_PTT_LEAD_SEC),
        };
        let backend = Arc::new(FfiRigBackend::new(fs, wc, slots, dial, timing, &c_cbs, ud));

        let mut ecfg = EngineConfig::new(call);
        ecfg.bandplan_profile = profile;
        ecfg.narrow_only = c.narrow_only != 0;
        ecfg.unattended = c.unattended != 0;
        ecfg.ignore_busy = c.ignore_busy != 0;
        ecfg.monitor_dgrams = c.monitor_dgrams != 0;
        ecfg.cw_id_enabled = c.cw_id_enabled != 0;
        ecfg.enforce_bandplan = c.enforce_bandplan != 0;
        if c.ack_timeout_sec > 0.0 && c.ack_timeout_sec.is_finite() {
            ecfg.ack_timeout_sec = c.ack_timeout_sec;
        }

        let engine = OpenHFLinkEngine::new(
            ecfg,
            Arc::clone(&backend) as Arc<dyn L2RigBackend>,
            None,
            None,
        )
        .map_err(|e| e.to_string())?;

        let mut rust_cbs = EngineCallbacks::default();
        if let Some(fn_sd) = c_cbs.on_stream_data {
            rust_cbs.on_stream_data = Some(Arc::new(move |sid, off, data, fin| {
                let ptr = if data.is_empty() {
                    ptr::null()
                } else {
                    data.as_ptr()
                };
                unsafe { fn_sd(sid, off, ptr, data.len(), i32::from(fin), ud.as_ptr()) };
            }));
        }
        if let Some(fn_dg) = c_cbs.on_dgram_rx {
            rust_cbs.on_dgram_rx = Some(Arc::new(move |src, sid, data, snr| {
                let Ok(cs) = CString::new(src.format_call()) else {
                    return;
                };
                let ptr = if data.is_empty() {
                    ptr::null()
                } else {
                    data.as_ptr()
                };
                unsafe { fn_dg(cs.as_ptr(), sid, ptr, data.len(), snr, ud.as_ptr()) };
            }));
        }
        if let Some(fn_sc) = c_cbs.on_state_change {
            rust_cbs.on_state_change = Some(Arc::new(move |state, peer| {
                let Ok(cs_st) = CString::new(state) else {
                    return;
                };
                let cs_peer = peer.and_then(|p| CString::new(p).ok());
                let peer_ptr = cs_peer.as_ref().map(|p| p.as_ptr()).unwrap_or(ptr::null());
                unsafe { fn_sc(cs_st.as_ptr(), peer_ptr, ud.as_ptr()) };
            }));
        }
        if let Some(fn_sa) = c_cbs.on_stream_abort {
            rust_cbs.on_stream_abort = Some(Arc::new(move |sid, side, by| {
                let Ok(cs_side) = CString::new(side) else {
                    return;
                };
                let Ok(cs_by) = CString::new(by) else {
                    return;
                };
                unsafe { fn_sa(sid, cs_side.as_ptr(), cs_by.as_ptr(), ud.as_ptr()) };
            }));
        }
        if c_cbs.on_event_json.is_some() {
            let ej = c_cbs.on_event_json;
            rust_cbs.on_spot_rx = Some(Arc::new(move |spot| {
                emit_json_event(ej, ud, "spot_rx", &spot);
            }));
            rust_cbs.on_beacon_rx = Some(Arc::new(move |b| {
                let v = json!({
                    "spot": b.spot,
                    "beacon_seq": b.beacon_seq,
                    "caps_names": b.caps_names,
                });
                emit_json_event(ej, ud, "beacon_rx", &v);
            }));
            rust_cbs.on_dgram_ack = Some(Arc::new(move |ack| {
                let v = json!({
                    "src": ack.src,
                    "ack_seq": ack.ack_seq,
                    "ok": ack.ok,
                    "snr_db": ack.snr_db,
                    "evm_db": ack.evm_db,
                    "rec_gear": ack.rec_gear,
                });
                emit_json_event(ej, ud, "dgram_ack", &v);
            }));
            rust_cbs.on_talkgroup_rx = Some(Arc::new(move |tg| {
                let v = json!({
                    "group": tg.group,
                    "orig": tg.orig,
                    "via": tg.via,
                    "hop": tg.hop,
                    "seq": tg.seq,
                    "gear": tg.gear.as_str(),
                    "snr_db": tg.snr_db,
                    "carrier_hz": tg.carrier_hz,
                    "rf_freq_hz": tg.rf_freq_hz,
                    "text": tg.text,
                });
                emit_json_event(ej, ud, "talkgroup_rx", &v);
            }));
            rust_cbs.on_bulletin_rx = Some(Arc::new(move |ev| {
                let v = json!({
                    "phase": ev.phase,
                    "bid": ev.bid,
                    "orig": ev.orig,
                    "dst": ev.dst,
                    "title": ev.title,
                    "total_blocks": ev.total_blocks,
                    "received_blocks": ev.received_blocks,
                    "missing_blocks": ev.missing_blocks,
                    "want_header": ev.want_header,
                    "total_bytes": ev.total_bytes,
                    "sha256_hex": ev.sha256_hex,
                    "sha_ok": ev.sha_ok,
                    "data_b64": ev.data_b64,
                    "requester": ev.requester,
                    "snr_db": ev.snr_db,
                    "error": ev.error,
                });
                emit_json_event(ej, ud, "bulletin_rx", &v);
            }));
            rust_cbs.on_qsy_event = Some(Arc::new(move |ev| {
                let v = json!({
                    "phase": ev.phase,
                    "qid": ev.qid,
                    "peer": ev.peer,
                    "from_hz": ev.from_hz,
                    "to_hz": ev.to_hz,
                    "from_band": ev.from_band,
                    "to_band": ev.to_band,
                    "is_cross_band": ev.is_cross_band,
                    "narrow": ev.narrow,
                    "fallback_sec": ev.fallback_sec,
                    "requires_confirm": ev.requires_confirm,
                    "advisory": ev.advisory,
                    "reason": ev.reason,
                });
                emit_json_event(ej, ud, "qsy", &v);
            }));
            rust_cbs.on_status_update = Some(Arc::new(move |st| {
                if let Ok(v) = serde_json::to_value(&st) {
                    emit_json_event(ej, ud, "status", &v);
                }
            }));
            rust_cbs.on_trace = Some(Arc::new(move |line| {
                emit_json_event(ej, ud, "trace", &json!({ "line": line }));
            }));
        }
        engine.set_callbacks(rust_cbs);

        Ok(Box::into_raw(Box::new(OhfEngine { engine, backend })))
    })
}

#[no_mangle]
pub unsafe extern "C" fn ohf_engine_start(eng: *mut OhfEngine) -> OhfStatus {
    ffi_status(|| {
        let Some(e) = eng.as_ref() else {
            return Err((OhfStatus::ErrNullPtr, "eng is NULL".to_owned()));
        };
        e.engine.start();
        Ok(())
    })
}

#[no_mangle]
pub unsafe extern "C" fn ohf_engine_stop(eng: *mut OhfEngine) -> OhfStatus {
    ffi_status(|| {
        let Some(e) = eng.as_ref() else {
            return Err((OhfStatus::ErrNullPtr, "eng is NULL".to_owned()));
        };
        e.engine.stop();
        Ok(())
    })
}

#[no_mangle]
pub unsafe extern "C" fn ohf_engine_free(eng: *mut OhfEngine) {
    ffi_void(|| {
        if !eng.is_null() {
            let boxed = Box::from_raw(eng);
            boxed.engine.stop();
        }
    });
}

#[no_mangle]
pub unsafe extern "C" fn ohf_engine_feed_audio_f32(
    eng: *mut OhfEngine,
    samples: *const f32,
    len: usize,
) -> OhfStatus {
    ffi_status(|| {
        let Some(e) = eng.as_ref() else {
            return Err((OhfStatus::ErrNullPtr, "eng is NULL".to_owned()));
        };
        let sl = slice_from_ffi(samples, len, "samples")?;
        if !sl.is_empty() {
            e.backend.feed_audio(sl);
        }
        Ok(())
    })
}

#[no_mangle]
pub unsafe extern "C" fn ohf_engine_inject_burst_f32(
    eng: *mut OhfEngine,
    samples: *const f32,
    len: usize,
    sample_rate_hz: f64,
    carrier_hz: f64,
    mode: i32,
) -> OhfStatus {
    ffi_status(|| {
        let Some(e) = eng.as_ref() else {
            return Err((OhfStatus::ErrNullPtr, "eng is NULL".to_owned()));
        };
        let raw = slice_from_ffi(samples, len, "samples")?;
        let Some(dec_mode) = OhfDecodeMode::from_i32(mode) else {
            return Err((
                OhfStatus::ErrInvalidArg,
                format!("invalid decode mode: {mode}"),
            ));
        };
        let fs = if sample_rate_hz > 0.0 && sample_rate_hz.is_finite() {
            sample_rate_hz
        } else {
            AUDIO_FS_HZ as f64
        };
        let c_hz = if carrier_hz > 0.0 && carrier_hz.is_finite() {
            carrier_hz
        } else {
            USB_CARRIER_HZ as f64
        };
        let audio: Vec<f64> = raw.iter().map(|&v| v as f64).collect();
        e.backend
            .inject_burst(RxBurstPacket::from_audio(audio, fs, c_hz, dec_mode));
        Ok(())
    })
}

#[no_mangle]
pub unsafe extern "C" fn ohf_engine_connect(
    eng: *mut OhfEngine,
    remote_callsign: *const c_char,
    initial_gear: i32,
    carrier_hz: f64,
) -> OhfStatus {
    ffi_status(|| {
        let Some(e) = eng.as_ref() else {
            return Err((OhfStatus::ErrNullPtr, "eng is NULL".to_owned()));
        };
        let remote = cstr_required(remote_callsign, "remote_callsign")?;
        let gear = if initial_gear < 0 {
            None
        } else {
            Some(OhfGear::from_i32(initial_gear).ok_or_else(|| {
                (
                    OhfStatus::ErrInvalidArg,
                    format!("invalid initial_gear: {initial_gear}"),
                )
            })?)
        };
        let chz = if carrier_hz > 0.0 && carrier_hz.is_finite() {
            Some(carrier_hz)
        } else {
            None
        };
        e.engine
            .connect(remote, gear, chz)
            .map_err(map_engine_error)
    })
}

#[no_mangle]
pub unsafe extern "C" fn ohf_engine_disconnect(eng: *mut OhfEngine) -> OhfStatus {
    ffi_status(|| {
        let Some(e) = eng.as_ref() else {
            return Err((OhfStatus::ErrNullPtr, "eng is NULL".to_owned()));
        };
        e.engine.disconnect();
        Ok(())
    })
}

#[no_mangle]
pub unsafe extern "C" fn ohf_engine_abort(eng: *mut OhfEngine) -> OhfStatus {
    ffi_status(|| {
        let Some(e) = eng.as_ref() else {
            return Err((OhfStatus::ErrNullPtr, "eng is NULL".to_owned()));
        };
        e.engine.abort();
        Ok(())
    })
}

#[no_mangle]
pub unsafe extern "C" fn ohf_engine_send_stream(
    eng: *mut OhfEngine,
    stream_id: u8,
    data: *const u8,
    len: usize,
    fin: i32,
    urgent: i32,
    compressible: i32,
) -> OhfStatus {
    ffi_status(|| {
        let Some(e) = eng.as_ref() else {
            return Err((OhfStatus::ErrNullPtr, "eng is NULL".to_owned()));
        };
        let bytes = slice_from_ffi(data, len, "data")?;
        e.engine
            .send_stream_data(
                stream_id,
                bytes,
                fin != 0,
                Some(urgent != 0),
                Some(compressible != 0),
            )
            .map(|_| ())
            .map_err(map_engine_error)
    })
}

#[no_mangle]
pub unsafe extern "C" fn ohf_engine_abort_stream(
    eng: *mut OhfEngine,
    stream_id: u8,
    side: *const c_char,
    out_had_activity: *mut i32,
) -> OhfStatus {
    ffi_status(|| {
        let Some(e) = eng.as_ref() else {
            return Err((OhfStatus::ErrNullPtr, "eng is NULL".to_owned()));
        };
        let out_opt = check_opt_out_ptr(out_had_activity, "out_had_activity")?;
        let side_str = cstr_required(side, "side")?;
        let active = e
            .engine
            .abort_stream(stream_id, side_str)
            .map_err(|msg| (OhfStatus::ErrInvalidArg, msg))?;
        if let Some(o) = out_opt {
            o.write(i32::from(active));
        }
        Ok(())
    })
}

#[no_mangle]
pub unsafe extern "C" fn ohf_engine_send_dgram(
    eng: *mut OhfEngine,
    dst_callsign: *const c_char,
    stream_id: u8,
    data: *const u8,
    len: usize,
    gear_id: i32,
    ack_req: i32,
    out_seq: *mut u16,
) -> OhfStatus {
    ffi_status(|| {
        let Some(e) = eng.as_ref() else {
            return Err((OhfStatus::ErrNullPtr, "eng is NULL".to_owned()));
        };
        let out_opt = check_opt_out_ptr(out_seq, "out_seq")?;
        let bytes = slice_from_ffi(data, len, "data")?;
        let dst = cstr_required(dst_callsign, "dst_callsign")?;
        let gear = if gear_id < 0 {
            None
        } else {
            Some(OhfGear::from_i32(gear_id).ok_or_else(|| {
                (
                    OhfStatus::ErrInvalidArg,
                    format!("invalid gear_id: {gear_id}"),
                )
            })?)
        };
        let seq = e
            .engine
            .send_datagram(dst, bytes, gear, stream_id, None, 0, ack_req != 0, None, 0.0)
            .map_err(map_engine_error)?;
        if let Some(o) = out_opt {
            o.write(seq);
        }
        Ok(())
    })
}

#[no_mangle]
pub unsafe extern "C" fn ohf_engine_send_beacon(
    eng: *mut OhfEngine,
    grid: *const c_char,
    pwr_dbm: u8,
    caps: u8,
    narrow_mode: i32,
    out_seq: *mut u16,
) -> OhfStatus {
    ffi_status(|| {
        let Some(e) = eng.as_ref() else {
            return Err((OhfStatus::ErrNullPtr, "eng is NULL".to_owned()));
        };
        let out_opt = check_opt_out_ptr(out_seq, "out_seq")?;
        if pwr_dbm > 63 {
            return Err((
                OhfStatus::ErrInvalidArg,
                format!("pwr_dbm {pwr_dbm} exceeds wire max 63"),
            ));
        }
        let g = cstr_optional(grid, "grid")?;
        let seq = e.engine.send_beacon_now(
            g,
            Some(pwr_dbm),
            Some(caps),
            Some(narrow_mode != 0),
            None,
        );
        if let Some(o) = out_opt {
            o.write(seq);
        }
        Ok(())
    })
}

#[no_mangle]
pub unsafe extern "C" fn ohf_engine_set_dial_freq_hz(
    eng: *mut OhfEngine,
    freq_hz: f64,
) -> OhfStatus {
    ffi_status(|| {
        let Some(e) = eng.as_ref() else {
            return Err((OhfStatus::ErrNullPtr, "eng is NULL".to_owned()));
        };
        if !freq_hz.is_finite() || freq_hz < 0.0 {
            return Err((
                OhfStatus::ErrInvalidArg,
                format!("invalid dial frequency: {freq_hz}"),
            ));
        }
        let (ok, detail, _) = e.engine.set_dial_freq_hz(freq_hz);
        if !ok {
            return Err((OhfStatus::ErrEngine, detail));
        }
        Ok(())
    })
}

#[no_mangle]
pub unsafe extern "C" fn ohf_engine_set_tx_hold(eng: *mut OhfEngine, enabled: i32) -> OhfStatus {
    ffi_status(|| {
        let Some(e) = eng.as_ref() else {
            return Err((OhfStatus::ErrNullPtr, "eng is NULL".to_owned()));
        };
        e.engine.set_tx_hold(enabled != 0);
        Ok(())
    })
}

#[no_mangle]
pub unsafe extern "C" fn ohf_engine_set_ignore_busy(
    eng: *mut OhfEngine,
    enabled: i32,
) -> OhfStatus {
    ffi_status(|| {
        let Some(e) = eng.as_ref() else {
            return Err((OhfStatus::ErrNullPtr, "eng is NULL".to_owned()));
        };
        e.engine.set_ignore_busy(enabled != 0);
        Ok(())
    })
}

/// Poll from inside a blocking `on_tx_audio`: non-zero once Abort / TX Hold / stop wants the
/// burst being played cut short (same condition that fires `on_tx_abort`).
#[no_mangle]
pub unsafe extern "C" fn ohf_engine_tx_abort_requested(eng: *const OhfEngine) -> i32 {
    catch_unwind(AssertUnwindSafe(|| {
        eng.as_ref()
            .map(|e| i32::from(e.backend.tx_abort_requested()))
            .unwrap_or(0)
    }))
    .unwrap_or_default()
}

/// Replace the live 500 Hz narrow RX monitor slots (`NULL`/0 = single-carrier mode).
#[no_mangle]
pub unsafe extern "C" fn ohf_engine_set_narrow_slots_hz(
    eng: *mut OhfEngine,
    slots_hz: *const f64,
    num_slots: usize,
) -> OhfStatus {
    ffi_status(|| {
        let Some(e) = eng.as_ref() else {
            return Err((OhfStatus::ErrNullPtr, "eng is NULL".to_owned()));
        };
        let slots = slice_from_ffi(slots_hz, num_slots, "slots_hz")?;
        e.engine
            .set_narrow_slots_hz(slots)
            .map(|_| ())
            .map_err(|msg| (OhfStatus::ErrEngine, msg))
    })
}

#[no_mangle]
pub unsafe extern "C" fn ohf_engine_get_status_json(
    eng: *mut OhfEngine,
    out_json: *mut *mut c_char,
) -> OhfStatus {
    ffi_status(|| {
        let Some(e) = eng.as_ref() else {
            return Err((OhfStatus::ErrNullPtr, "eng is NULL".to_owned()));
        };
        let out_ptr = check_out_ptr(out_json, "out_json")?;
        let status = e.engine.get_status();
        let js = serde_json::to_string(&status)
            .map_err(|err| (OhfStatus::ErrInternal, err.to_string()))?;
        out_ptr.write(string_to_c_heap(js)?);
        Ok(())
    })
}

#[no_mangle]
pub unsafe extern "C" fn ohf_engine_get_heard_json(
    eng: *mut OhfEngine,
    max_age_sec: f64,
    out_json: *mut *mut c_char,
) -> OhfStatus {
    ffi_status(|| {
        let Some(e) = eng.as_ref() else {
            return Err((OhfStatus::ErrNullPtr, "eng is NULL".to_owned()));
        };
        let out_ptr = check_out_ptr(out_json, "out_json")?;
        let age = if max_age_sec > 0.0 && max_age_sec.is_finite() {
            Some(max_age_sec)
        } else {
            None
        };
        let heard = e.engine.get_heard(age);
        let js = serde_json::to_string(&heard)
            .map_err(|err| (OhfStatus::ErrInternal, err.to_string()))?;
        out_ptr.write(string_to_c_heap(js)?);
        Ok(())
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::mem::MaybeUninit;
    use std::sync::atomic::AtomicUsize;

    #[test]
    fn abi_introspection_and_null_and_bounds_guards_never_panic() {
        assert_eq!(ohf_abi_version(), OHF_ABI_VERSION);
        unsafe {
            let ver = CStr::from_ptr(ohf_version_string()).to_str().unwrap();
            assert!(!ver.is_empty());
            let simd = CStr::from_ptr(ohf_simd_backend()).to_str().unwrap();
            assert!(matches!(simd, "avx2+fma" | "neon" | "scalar"));

            // Null pointers return ErrNullPtr and populate ohf_last_error()
            let st = ohf_phy_clear_harq(ptr::null_mut());
            assert_eq!(st, OhfStatus::ErrNullPtr);
            let err = ohf_last_error();
            assert!(!err.is_null());
            assert!(CStr::from_ptr(err).to_str().unwrap().contains("NULL"));

            // Huge length exceeding isize::MAX is rejected cleanly
            let phy = ohf_phy_new(0);
            let dummy = 0.0_f32;
            let mut rx_uninit = MaybeUninit::<OhfRxResult>::uninit();
            assert_eq!(
                ohf_phy_decode_audio_f32(
                    phy,
                    &dummy,
                    usize::MAX,
                    48_000.0,
                    1500.0,
                    OhfDecodeMode::Wide as i32,
                    250.0,
                    3,
                    rx_uninit.as_mut_ptr()
                ),
                OhfStatus::ErrInvalidArg
            );

            // Beacon pwr_dbm > 63 rejected cleanly
            let call = CString::new("NT7S").unwrap();
            let grid = CString::new("CN85").unwrap();
            let mut tx_uninit = MaybeUninit::<OhfTxBurst>::uninit();
            assert_eq!(
                ohf_phy_encode_beacon(
                    phy,
                    call.as_ptr(),
                    grid.as_ptr(),
                    64,
                    0,
                    1,
                    1,
                    1500.0,
                    0.0,
                    tx_uninit.as_mut_ptr()
                ),
                OhfStatus::ErrInvalidArg
            );
            ohf_phy_free(phy);

            // Freeing NULL is a safe no-op
            ohf_phy_free(ptr::null_mut());
            ohf_busy_free(ptr::null_mut());
            ohf_detector_free(ptr::null_mut());
            ohf_engine_free(ptr::null_mut());
            ohf_free_string(ptr::null_mut());
            ohf_free_f32(ptr::null_mut(), 0);
        }
    }

    #[test]
    fn phy_encode_decode_f32_f64_beacon_and_cw_roundtrip_with_uninit_out_params() {
        unsafe {
            let phy = ohf_phy_new(0);
            assert!(!phy.is_null());

            let call = CString::new("NT7S").unwrap();
            let payload = b"HELLO FROM LIBOHF C ABI";
            let mut tx_slot = MaybeUninit::<OhfTxBurst>::uninit();
            assert_eq!(
                ohf_phy_encode_burst(
                    phy,
                    payload.as_ptr(),
                    payload.len(),
                    OhfGear::G4 as i32,
                    call.as_ptr(),
                    42,
                    0,
                    0.0,
                    0.0,
                    tx_slot.as_mut_ptr(),
                ),
                OhfStatus::Ok
            );
            let mut tx = tx_slot.assume_init();
            assert!(!tx.audio.is_null() && tx.audio_len > 10000);
            assert_eq!(tx.sample_rate_hz, AUDIO_FS_HZ);

            // Decode via f32 into uninitialized OhfRxResult
            let mut rx_slot = MaybeUninit::<OhfRxResult>::uninit();
            assert_eq!(
                ohf_phy_decode_audio_f32(
                    phy,
                    tx.audio,
                    tx.audio_len,
                    0.0,
                    0.0,
                    OhfDecodeMode::Wide as i32,
                    0.0,
                    0,
                    rx_slot.as_mut_ptr(),
                ),
                OhfStatus::Ok
            );
            let mut rx = rx_slot.assume_init();
            assert_eq!(rx.detected, 1);
            assert_eq!(rx.header_ok, 1);
            assert_eq!(rx.payload_ok, 1);
            assert_eq!(rx.seq_num, 42);
            assert_eq!(rx.gear_id, OhfGear::G4 as i32);
            assert_eq!(
                CStr::from_ptr(rx.src_callsign.as_ptr()).to_str().unwrap(),
                "NT7S"
            );
            assert_eq!(slice::from_raw_parts(rx.payload, rx.payload_len), payload);
            ohf_rx_result_free(&mut rx);

            // Decode via f64 path
            let f64_audio: Vec<f64> = slice::from_raw_parts(tx.audio, tx.audio_len)
                .iter()
                .map(|&v| v as f64)
                .collect();
            let mut rx64_slot = MaybeUninit::<OhfRxResult>::uninit();
            assert_eq!(
                ohf_phy_decode_audio_f64(
                    phy,
                    f64_audio.as_ptr(),
                    f64_audio.len(),
                    48_000.0,
                    1500.0,
                    OhfDecodeMode::Wide as i32,
                    250.0,
                    3,
                    rx64_slot.as_mut_ptr(),
                ),
                OhfStatus::Ok
            );
            let mut rx64 = rx64_slot.assume_init();
            assert_eq!(rx64.payload_ok, 1);
            assert_eq!(slice::from_raw_parts(rx64.payload, rx64.payload_len), payload);
            ohf_rx_result_free(&mut rx64);
            ohf_tx_burst_free(&mut tx);

            // Micro-Beacon roundtrip
            let grid = CString::new("CN85").unwrap();
            let mut btx_slot = MaybeUninit::<OhfTxBurst>::uninit();
            assert_eq!(
                ohf_phy_encode_beacon(
                    phy,
                    call.as_ptr(),
                    grid.as_ptr(),
                    37,
                    3,
                    7,
                    1,
                    1500.0,
                    0.0,
                    btx_slot.as_mut_ptr()
                ),
                OhfStatus::Ok
            );
            let mut btx = btx_slot.assume_init();
            let mut brx_slot = MaybeUninit::<OhfRxResult>::uninit();
            assert_eq!(
                ohf_phy_decode_audio_f32(
                    phy,
                    btx.audio,
                    btx.audio_len,
                    0.0,
                    1500.0,
                    OhfDecodeMode::Narrow as i32,
                    0.0,
                    0,
                    brx_slot.as_mut_ptr()
                ),
                OhfStatus::Ok
            );
            let mut brx = brx_slot.assume_init();
            assert_eq!(brx.header_ok, 1);
            assert_eq!(brx.is_beacon, 1);
            assert_eq!(
                CStr::from_ptr(brx.beacon_grid.as_ptr()).to_str().unwrap(),
                "CN85"
            );
            assert_eq!(brx.beacon_pwr_dbm, 37);
            ohf_rx_result_free(&mut brx);
            ohf_tx_burst_free(&mut btx);

            // CW ID generation
            let cw_txt = CString::new("DE NT7S").unwrap();
            let mut cw_ptr = MaybeUninit::<*mut f32>::uninit();
            let mut cw_len = MaybeUninit::<usize>::uninit();
            assert_eq!(
                ohf_phy_generate_cw_id(
                    cw_txt.as_ptr(),
                    0,
                    0.0,
                    0.0,
                    0.0,
                    cw_ptr.as_mut_ptr(),
                    cw_len.as_mut_ptr()
                ),
                OhfStatus::Ok
            );
            let (p, n) = (cw_ptr.assume_init(), cw_len.assume_init());
            assert!(!p.is_null() && n > 10000);
            ohf_free_f32(p, n);

            ohf_phy_free(phy);
        }
    }

    #[test]
    fn busy_f32_f64_and_streaming_detector_work_via_c_abi() {
        unsafe {
            let busy = ohf_busy_new(48_000.0, 0.0, 0, 0);
            assert!(!busy.is_null());
            let silence32 = vec![0.0_f32; 4800];
            let mut flag = MaybeUninit::<i32>::uninit();
            assert_eq!(
                ohf_busy_push_f32(busy, silence32.as_ptr(), silence32.len(), flag.as_mut_ptr()),
                OhfStatus::Ok
            );
            assert_eq!(flag.assume_init(), 0);
            let silence64 = vec![0.0_f64; 4800];
            let mut flag64 = MaybeUninit::<i32>::uninit();
            assert_eq!(
                ohf_busy_push_f64(
                    busy,
                    silence64.as_ptr(),
                    silence64.len(),
                    flag64.as_mut_ptr()
                ),
                OhfStatus::Ok
            );
            assert_eq!(flag64.assume_init(), 0);
            assert_eq!(ohf_busy_is_busy(busy), 0);
            let band = CString::new("20m").unwrap();
            assert_eq!(ohf_busy_reset(busy, band.as_ptr()), OhfStatus::Ok);
            ohf_busy_free(busy);

            // Feed a real encoded G1 burst into ohf_detector_t and verify callback fires.
            let phy = ohf_phy_new(0);
            let call = CString::new("NT7S").unwrap();
            let mut tx_slot = MaybeUninit::<OhfTxBurst>::uninit();
            let msg = b"DETECTOR TEST";
            assert_eq!(
                ohf_phy_encode_burst(
                    phy,
                    msg.as_ptr(),
                    msg.len(),
                    OhfGear::G1 as i32,
                    call.as_ptr(),
                    1,
                    0,
                    1500.0,
                    0.0,
                    tx_slot.as_mut_ptr()
                ),
                OhfStatus::Ok
            );
            let mut tx = tx_slot.assume_init();
            let det = ohf_detector_new(48_000.0, 1500.0, ptr::null(), 0, 1, 0.25);
            assert!(!det.is_null());

            let hits = AtomicUsize::new(0);
            unsafe extern "C" fn on_burst(
                _audio: *const f32,
                audio_len: usize,
                _fs: f64,
                _c_hz: f64,
                _mode: i32,
                ud: *mut c_void,
            ) {
                if audio_len > 0 {
                    // Trigger an error inside callback to verify outer call still clears LAST_ERROR
                    let _ = ohf_phy_clear_harq(ptr::null_mut());
                    (*(ud as *const AtomicUsize)).fetch_add(1, Ordering::SeqCst);
                }
            }

            let pad = vec![0.0_f32; 24_000];
            let mut stream = Vec::new();
            stream.extend_from_slice(&pad);
            stream.extend_from_slice(slice::from_raw_parts(tx.audio, tx.audio_len));
            stream.extend_from_slice(&pad);
            for chunk in stream.chunks(2400) {
                assert_eq!(
                    ohf_detector_push_f32(
                        det,
                        chunk.as_ptr(),
                        chunk.len(),
                        0,
                        Some(on_burst),
                        &hits as *const AtomicUsize as *mut c_void
                    ),
                    OhfStatus::Ok
                );
                assert!(ohf_last_error().is_null());
            }
            assert!(hits.load(Ordering::SeqCst) >= 1, "expected detector to capture burst");
            assert_eq!(ohf_detector_reset(det), OhfStatus::Ok);
            ohf_detector_free(det);
            ohf_tx_burst_free(&mut tx);
            ohf_phy_free(phy);
        }
    }

    /// In-process loopback has no PTT tail or relay: drop the real-radio guards.
    fn set_loopback_timing(cfg: &mut OhfEngineConfig) {
        cfg.rx_turnaround_sec = 0.0;
        cfg.post_sack_yield_sec = 0.0;
        cfg.ptt_lead_sec = 0.0;
    }

    fn no_callbacks() -> OhfEngineCallbacks {
        OhfEngineCallbacks {
            struct_size: std::mem::size_of::<OhfEngineCallbacks>() as u32,
            on_tx_audio: None,
            on_ptt: None,
            on_stream_data: None,
            on_dgram_rx: None,
            on_state_change: None,
            on_stream_abort: None,
            on_event_json: None,
            on_tx_abort: None,
        }
    }

    struct TxCtx {
        tx_calls: AtomicUsize,
        ptt_events: Mutex<Vec<i32>>,
        abort_calls: AtomicUsize,
        aborted: AtomicBool,
        saw_abort_requested: AtomicBool,
        backend: Mutex<Option<Arc<FfiRigBackend>>>,
    }

    impl TxCtx {
        fn new() -> Box<Self> {
            Box::new(Self {
                tx_calls: AtomicUsize::new(0),
                ptt_events: Mutex::new(Vec::new()),
                abort_calls: AtomicUsize::new(0),
                aborted: AtomicBool::new(false),
                saw_abort_requested: AtomicBool::new(false),
                backend: Mutex::new(None),
            })
        }
    }

    unsafe extern "C" fn ctx_on_tx(_s: *const f32, _n: usize, _fs: u32, ud: *mut c_void) {
        (*(ud as *const TxCtx)).tx_calls.fetch_add(1, Ordering::SeqCst);
    }

    /// Plays "forever" like a blocking sound-card write until the engine asks it to stop.
    unsafe extern "C" fn ctx_on_tx_blocking(_s: *const f32, _n: usize, _fs: u32, ud: *mut c_void) {
        let ctx = &*(ud as *const TxCtx);
        ctx.tx_calls.fetch_add(1, Ordering::SeqCst);
        let backend = ctx.backend.lock().unwrap().clone().unwrap();
        let t0 = std::time::Instant::now();
        while !ctx.aborted.load(Ordering::SeqCst) && t0.elapsed() < Duration::from_secs(5) {
            if backend.tx_abort_requested() {
                ctx.saw_abort_requested.store(true, Ordering::SeqCst);
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        if backend.tx_abort_requested() {
            ctx.saw_abort_requested.store(true, Ordering::SeqCst);
        }
    }

    unsafe extern "C" fn ctx_on_ptt(keyed: i32, ud: *mut c_void) {
        (*(ud as *const TxCtx)).ptt_events.lock().unwrap().push(keyed);
    }

    unsafe extern "C" fn ctx_on_abort(ud: *mut c_void) {
        let ctx = &*(ud as *const TxCtx);
        ctx.abort_calls.fetch_add(1, Ordering::SeqCst);
        ctx.aborted.store(true, Ordering::SeqCst);
    }

    fn test_backend(ctx: &TxCtx, cbs: &OhfEngineCallbacks, timing: FfiTiming) -> Arc<FfiRigBackend> {
        let b = Arc::new(FfiRigBackend::new(
            AUDIO_FS_HZ as f64,
            USB_CARRIER_HZ as f64,
            &[],
            None,
            timing,
            cbs,
            SendUserData(ctx as *const TxCtx as *mut c_void),
        ));
        *ctx.backend.lock().unwrap() = Some(Arc::clone(&b));
        b
    }

    /// Test-only view of an engine's backend (the handle stays valid until `ohf_engine_free`).
    unsafe fn backend_of<'a>(eng: *mut OhfEngine) -> &'a FfiRigBackend {
        &(*eng).backend
    }

    fn zero_timing() -> FfiTiming {
        FfiTiming {
            rx_turnaround: Duration::ZERO,
            post_sack_yield: Duration::ZERO,
            ptt_lead: Duration::ZERO,
        }
    }

    #[test]
    fn idle_tx_hold_toggle_or_abort_does_not_swallow_next_burst() {
        let ctx = TxCtx::new();
        let mut cbs = no_callbacks();
        cbs.on_tx_audio = Some(ctx_on_tx);
        let b = test_backend(&ctx, &cbs, zero_timing());
        let audio = vec![0.1_f64; 480];

        // TX Hold ON then OFF while idle: the next burst must still key and play.
        b.set_tx_inhibit(true);
        b.transmit(&[], &audio);
        assert_eq!(ctx.tx_calls.load(Ordering::SeqCst), 0, "held burst must not play");
        assert!(b.was_tx_aborted() && !b.was_tx_keyed());
        b.set_tx_inhibit(false);
        b.transmit(&[], &audio);
        assert_eq!(ctx.tx_calls.load(Ordering::SeqCst), 1, "first burst after TX Hold OFF was lost");
        assert!(!b.was_tx_aborted() && b.was_tx_keyed());

        // An abort requested while nothing is keyed must not cancel the following burst either.
        b.abort_tx();
        b.transmit(&[], &audio);
        assert_eq!(ctx.tx_calls.load(Ordering::SeqCst), 2, "stale idle abort swallowed a burst");
        assert!(!b.was_tx_aborted() && b.was_tx_keyed());
        *ctx.backend.lock().unwrap() = None;
    }

    #[test]
    fn abort_and_tx_hold_signal_host_to_stop_blocking_playback() {
        for how in ["abort", "hold", "stop"] {
            let ctx = TxCtx::new();
            let mut cbs = no_callbacks();
            cbs.on_tx_audio = Some(ctx_on_tx_blocking);
            cbs.on_ptt = Some(ctx_on_ptt);
            cbs.on_tx_abort = Some(ctx_on_abort);
            let b = test_backend(&ctx, &cbs, zero_timing());
            let b2 = Arc::clone(&b);
            let killer = std::thread::spawn(move || {
                while !b2.is_tx_active() {
                    std::thread::sleep(Duration::from_millis(1));
                }
                std::thread::sleep(Duration::from_millis(100));
                match how {
                    "abort" => b2.abort_tx(),
                    "hold" => b2.set_tx_inhibit(true),
                    _ => b2.stop_tx(),
                }
            });
            let t0 = std::time::Instant::now();
            b.transmit(&[], &[0.1_f64; 4800]);
            let took = t0.elapsed();
            killer.join().unwrap();
            assert!(took < Duration::from_secs(2), "{how}: playback not interrupted ({took:?})");
            assert_eq!(ctx.abort_calls.load(Ordering::SeqCst), 1, "{how}: on_tx_abort once");
            assert!(ctx.saw_abort_requested.load(Ordering::SeqCst), "{how}: poll never saw abort");
            assert!(b.was_tx_aborted(), "{how}: burst must be reported aborted");
            assert_eq!(*ctx.ptt_events.lock().unwrap(), vec![1, 0], "{how}: PTT must drop");
            assert!(!b.is_tx_active() && !b.tx_abort_requested());
            *ctx.backend.lock().unwrap() = None;
        }
    }

    #[test]
    fn ptt_lead_precedes_audio_and_is_abortable() {
        let ctx = TxCtx::new();
        let mut cbs = no_callbacks();
        cbs.on_tx_audio = Some(ctx_on_tx);
        cbs.on_ptt = Some(ctx_on_ptt);
        let timing = FfiTiming {
            ptt_lead: Duration::from_millis(150),
            ..zero_timing()
        };
        let b = test_backend(&ctx, &cbs, timing);
        let t0 = std::time::Instant::now();
        b.transmit(&[], &[0.1_f64; 48]);
        assert!(t0.elapsed() >= Duration::from_millis(150), "PTT lead not applied");
        assert_eq!(ctx.tx_calls.load(Ordering::SeqCst), 1);

        let b2 = Arc::clone(&b);
        let killer = std::thread::spawn(move || {
            while !b2.is_tx_active() {
                std::thread::sleep(Duration::from_millis(1));
            }
            b2.abort_tx();
        });
        b.transmit(&[], &[0.1_f64; 48]);
        killer.join().unwrap();
        assert_eq!(ctx.tx_calls.load(Ordering::SeqCst), 1, "aborted during lead: no audio");
        assert!(b.was_tx_aborted() && b.was_tx_keyed());
        assert_eq!(*ctx.ptt_events.lock().unwrap(), vec![1, 0, 1, 0]);
        *ctx.backend.lock().unwrap() = None;
    }

    #[test]
    fn engine_config_applies_real_radio_timing_defaults_and_overrides() {
        unsafe {
            let call = CString::new("NT7S").unwrap();
            let cfg = ohf_engine_config_default(call.as_ptr());
            assert_eq!(cfg.rx_turnaround_sec, 0.38);
            assert_eq!(cfg.post_sack_yield_sec, 1.8);
            assert_eq!(cfg.ptt_lead_sec, 0.12);
            let cbs = no_callbacks();
            let eng = ohf_engine_new(&cfg, &cbs, ptr::null_mut());
            assert!(!eng.is_null());
            let be = backend_of(eng);
            assert_eq!(be.rx_turnaround_guard(), Duration::from_millis(380));
            assert_eq!(be.post_sack_yield(), Duration::from_millis(1800));
            assert_eq!(be.timing.ptt_lead, Duration::from_millis(120));
            ohf_engine_free(eng);

            let mut lo = cfg;
            set_loopback_timing(&mut lo);
            let eng = ohf_engine_new(&lo, &cbs, ptr::null_mut());
            assert_eq!(backend_of(eng).timing, zero_timing());
            ohf_engine_free(eng);

            let mut bad = cfg;
            bad.rx_turnaround_sec = -1.0;
            bad.post_sack_yield_sec = f64::NAN;
            bad.ptt_lead_sec = 1e9;
            let eng = ohf_engine_new(&bad, &cbs, ptr::null_mut());
            let t = backend_of(eng).timing;
            assert_eq!(t.rx_turnaround, Duration::from_millis(380));
            assert_eq!(t.post_sack_yield, Duration::from_millis(1800));
            assert_eq!(t.ptt_lead, Duration::from_secs(10));
            ohf_engine_free(eng);
        }
    }

    #[test]
    fn engine_hears_narrow_bursts_on_configured_off_center_slots() {
        unsafe {
            let phy = ohf_phy_new(0);
            let call = CString::new("NT7S").unwrap();
            let msg = b"NARROW SLOT";
            let mut tx_slot = MaybeUninit::<OhfTxBurst>::uninit();
            assert_eq!(
                ohf_phy_encode_burst(
                    phy,
                    msg.as_ptr(),
                    msg.len(),
                    OhfGear::N1 as i32,
                    call.as_ptr(),
                    7,
                    0,
                    1150.0,
                    0.0,
                    tx_slot.as_mut_ptr()
                ),
                OhfStatus::Ok
            );
            let mut tx = tx_slot.assume_init();
            let mut stream = vec![0.0_f32; 24_000];
            stream.extend_from_slice(slice::from_raw_parts(tx.audio, tx.audio_len));
            stream.extend_from_slice(&[0.0_f32; 24_000]);

            let run = |slots: &[f64]| -> Option<f64> {
                let mut cfg = ohf_engine_config_default(call.as_ptr());
                set_loopback_timing(&mut cfg);
                cfg.narrow_slots_hz = if slots.is_empty() { ptr::null() } else { slots.as_ptr() };
                cfg.num_narrow_slots = slots.len();
                let cbs = no_callbacks();
                let eng = ohf_engine_new(&cfg, &cbs, ptr::null_mut());
                assert!(!eng.is_null());
                let applied = backend_of(eng).get_narrow_slots_hz();
                assert_eq!(applied.len(), slots.len());
                for chunk in stream.chunks(2400) {
                    assert_eq!(
                        ohf_engine_feed_audio_f32(eng, chunk.as_ptr(), chunk.len()),
                        OhfStatus::Ok
                    );
                }
                let got = backend_of(eng).receive(Duration::ZERO).map(|p| p.carrier_hz);
                ohf_engine_free(eng);
                got
            };

            let slots = [600.0, 1150.0, 1700.0, 2250.0];
            let hz = run(&slots).expect("narrow burst on the 1150 Hz slot must be captured");
            assert!((hz - 1150.0).abs() < 60.0, "captured on {hz} Hz");
            assert!(run(&[]).is_none(), "single-carrier mode only hears the wide carrier");

            // Live slot changes go through the engine (idle, so always allowed).
            let cfg = ohf_engine_config_default(call.as_ptr());
            let eng = ohf_engine_new(&cfg, &no_callbacks(), ptr::null_mut());
            assert_eq!(
                ohf_engine_set_narrow_slots_hz(eng, slots.as_ptr(), slots.len()),
                OhfStatus::Ok
            );
            assert_eq!(backend_of(eng).get_narrow_slots_hz(), vec![600.0, 1150.0, 1700.0, 2250.0]);
            assert_eq!(ohf_engine_tx_abort_requested(eng), 0);
            assert_eq!(ohf_engine_tx_abort_requested(ptr::null()), 0);
            ohf_engine_free(eng);

            ohf_tx_burst_free(&mut tx);
            ohf_phy_free(phy);
        }
    }

    #[test]
    fn two_engines_exercise_full_l2_surface_via_c_abi() {
        struct StationCtx {
            peer: Mutex<Option<usize>>,
            connected: AtomicBool,
            json_events: AtomicUsize,
            rx_stream: Mutex<Vec<u8>>,
            rx_dgram: Mutex<Vec<u8>>,
        }

        unsafe extern "C" fn on_tx(samples: *const f32, len: usize, fs: u32, ud: *mut c_void) {
            let ctx = &*(ud as *const StationCtx);
            if let Some(peer_addr) = *ctx.peer.lock().unwrap() {
                let peer_eng = peer_addr as *mut OhfEngine;
                let _ = ohf_engine_inject_burst_f32(
                    peer_eng,
                    samples,
                    len,
                    fs as f64,
                    1500.0,
                    OhfDecodeMode::Auto as i32,
                );
            }
        }

        unsafe extern "C" fn on_state(state: *const c_char, _peer: *const c_char, ud: *mut c_void) {
            let ctx = &*(ud as *const StationCtx);
            if CStr::from_ptr(state).to_str().unwrap_or("") == "CONNECTED" {
                ctx.connected.store(true, Ordering::SeqCst);
            }
        }

        unsafe extern "C" fn on_stream(
            _sid: u8,
            _off: u64,
            data: *const u8,
            len: usize,
            _fin: i32,
            ud: *mut c_void,
        ) {
            let ctx = &*(ud as *const StationCtx);
            if !data.is_null() && len > 0 {
                ctx.rx_stream
                    .lock()
                    .unwrap()
                    .extend_from_slice(slice::from_raw_parts(data, len));
            }
        }

        unsafe extern "C" fn on_dgram(
            _src: *const c_char,
            _sid: u8,
            data: *const u8,
            len: usize,
            _snr: f64,
            ud: *mut c_void,
        ) {
            let ctx = &*(ud as *const StationCtx);
            if !data.is_null() && len > 0 {
                ctx.rx_dgram
                    .lock()
                    .unwrap()
                    .extend_from_slice(slice::from_raw_parts(data, len));
            }
        }

        unsafe extern "C" fn on_json(
            _event_type: *const c_char,
            _json_payload: *const c_char,
            ud: *mut c_void,
        ) {
            let ctx = &*(ud as *const StationCtx);
            ctx.json_events.fetch_add(1, Ordering::SeqCst);
        }

        unsafe {
            let ctx_a = Box::new(StationCtx {
                peer: Mutex::new(None),
                connected: AtomicBool::new(false),
                json_events: AtomicUsize::new(0),
                rx_stream: Mutex::new(Vec::new()),
                rx_dgram: Mutex::new(Vec::new()),
            });
            let ctx_b = Box::new(StationCtx {
                peer: Mutex::new(None),
                connected: AtomicBool::new(false),
                json_events: AtomicUsize::new(0),
                rx_stream: Mutex::new(Vec::new()),
                rx_dgram: Mutex::new(Vec::new()),
            });

            let call_a = CString::new("N0ALPHA").unwrap();
            let call_b = CString::new("N0BRAVO").unwrap();
            let prof = CString::new("unrestricted").unwrap();

            let mut cfg_a = ohf_engine_config_default(call_a.as_ptr());
            cfg_a.bandplan_profile = prof.as_ptr();
            cfg_a.ignore_busy = 1;
            cfg_a.cw_id_enabled = 0;
            set_loopback_timing(&mut cfg_a);

            let mut cfg_b = ohf_engine_config_default(call_b.as_ptr());
            cfg_b.bandplan_profile = prof.as_ptr();
            cfg_b.ignore_busy = 1;
            cfg_b.cw_id_enabled = 0;
            set_loopback_timing(&mut cfg_b);

            let cbs = OhfEngineCallbacks {
                struct_size: std::mem::size_of::<OhfEngineCallbacks>() as u32,
                on_tx_audio: Some(on_tx),
                on_ptt: None,
                on_stream_data: Some(on_stream),
                on_dgram_rx: Some(on_dgram),
                on_state_change: Some(on_state),
                on_stream_abort: None,
                on_event_json: Some(on_json),
                on_tx_abort: None,
            };

            let eng_a = ohf_engine_new(&cfg_a, &cbs, &*ctx_a as *const StationCtx as *mut c_void);
            let eng_b = ohf_engine_new(&cfg_b, &cbs, &*ctx_b as *const StationCtx as *mut c_void);
            assert!(!eng_a.is_null() && !eng_b.is_null());

            *ctx_a.peer.lock().unwrap() = Some(eng_b as usize);
            *ctx_b.peer.lock().unwrap() = Some(eng_a as usize);

            // Control setters & audio feed smoke checks
            assert_eq!(ohf_engine_set_dial_freq_hz(eng_a, 14_145_000.0), OhfStatus::Ok);
            assert_eq!(ohf_engine_set_tx_hold(eng_a, 0), OhfStatus::Ok);
            assert_eq!(ohf_engine_set_ignore_busy(eng_a, 1), OhfStatus::Ok);
            let silence = vec![0.0_f32; 480];
            assert_eq!(
                ohf_engine_feed_audio_f32(eng_b, silence.as_ptr(), silence.len()),
                OhfStatus::Ok
            );

            assert_eq!(ohf_engine_start(eng_a), OhfStatus::Ok);
            assert_eq!(ohf_engine_start(eng_b), OhfStatus::Ok);

            // Beacon + Datagram + Connect + Stream
            let grid = CString::new("CN85").unwrap();
            let mut bseq = MaybeUninit::<u16>::uninit();
            assert_eq!(
                ohf_engine_send_beacon(eng_a, grid.as_ptr(), 37, 1, 1, bseq.as_mut_ptr()),
                OhfStatus::Ok
            );
            let _ = bseq.assume_init();

            let dgram_msg = b"CQ DE N0ALPHA C-ABI DGRAM";
            let mut seq = MaybeUninit::<u16>::uninit();
            assert_eq!(
                ohf_engine_send_dgram(
                    eng_a,
                    call_b.as_ptr(),
                    1,
                    dgram_msg.as_ptr(),
                    dgram_msg.len(),
                    OhfGear::G1 as i32,
                    0,
                    seq.as_mut_ptr()
                ),
                OhfStatus::Ok
            );
            let _ = seq.assume_init();

            assert_eq!(
                ohf_engine_connect(eng_a, call_b.as_ptr(), OhfGear::G2 as i32, 1500.0),
                OhfStatus::Ok
            );
            let stream_msg = b"Reliable ARQ stream over libohf C ABI!";
            assert_eq!(
                ohf_engine_send_stream(
                    eng_a,
                    1,
                    stream_msg.as_ptr(),
                    stream_msg.len(),
                    1,
                    1,
                    1
                ),
                OhfStatus::Ok
            );

            let deadline = std::time::Instant::now() + Duration::from_secs(10);
            while std::time::Instant::now() < deadline {
                let got_stream = *ctx_b.rx_stream.lock().unwrap() == stream_msg;
                let got_dgram = *ctx_b.rx_dgram.lock().unwrap() == dgram_msg;
                if ctx_a.connected.load(Ordering::SeqCst) && got_stream && got_dgram {
                    break;
                }
                std::thread::sleep(Duration::from_millis(25));
            }
            assert!(ctx_a.connected.load(Ordering::SeqCst), "A should reach CONNECTED");
            assert_eq!(*ctx_b.rx_dgram.lock().unwrap(), dgram_msg);
            assert_eq!(*ctx_b.rx_stream.lock().unwrap(), stream_msg);
            assert!(ctx_b.json_events.load(Ordering::SeqCst) >= 1);

            // Stream abort (idle stream returns Ok + had_activity=0)
            let side_tx = CString::new("tx").unwrap();
            let mut had_act = MaybeUninit::<i32>::uninit();
            assert_eq!(
                ohf_engine_abort_stream(eng_a, 2, side_tx.as_ptr(), had_act.as_mut_ptr()),
                OhfStatus::Ok
            );
            assert_eq!(had_act.assume_init(), 0);

            // Status & Heard JSON snapshots
            let mut status_json = MaybeUninit::<*mut c_char>::uninit();
            assert_eq!(
                ohf_engine_get_status_json(eng_a, status_json.as_mut_ptr()),
                OhfStatus::Ok
            );
            let sp = status_json.assume_init();
            let s = CStr::from_ptr(sp).to_str().unwrap();
            assert!(s.contains("\"CONNECTED\"") && s.contains("N0BRAVO"));
            ohf_free_string(sp);

            let mut heard_json = MaybeUninit::<*mut c_char>::uninit();
            assert_eq!(
                ohf_engine_get_heard_json(eng_b, 0.0, heard_json.as_mut_ptr()),
                OhfStatus::Ok
            );
            let hp = heard_json.assume_init();
            let hs = CStr::from_ptr(hp).to_str().unwrap();
            assert!(hs.contains("N0ALPHA"), "heard list should include N0ALPHA: {hs}");
            ohf_free_string(hp);

            // Disconnect & abort exercise cleanly
            assert_eq!(ohf_engine_disconnect(eng_a), OhfStatus::Ok);
            assert_eq!(ohf_engine_abort(eng_b), OhfStatus::Ok);

            *ctx_a.peer.lock().unwrap() = None;
            *ctx_b.peer.lock().unwrap() = None;
            assert_eq!(ohf_engine_stop(eng_a), OhfStatus::Ok);
            assert_eq!(ohf_engine_stop(eng_b), OhfStatus::Ok);
            ohf_engine_free(eng_a);
            ohf_engine_free(eng_b);
        }
    }
}
