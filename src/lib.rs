// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 ThinkInSound

// HRESULT is the Windows type's name; CI runs clippy with -D warnings.
#![allow(clippy::upper_case_acronyms)]

//! RustASIO — Milestone 1: a registerable x64 ASIO driver shell.
//!
//! Goal: appear in Ableton Live's ASIO driver list, survive instantiation
//! and buffer-size negotiation with stubbed answers, crash nothing. There
//! is no audio engine yet: `createBuffers`/`start` politely refuse, so a
//! host that tries to run audio gets a clean driver error, not a hang.
//!
//! ASIO protocol constants and struct layouts are transcribed as interface
//! facts (sizes, orders, numeric values), not copied SDK text.

#![allow(non_snake_case, clippy::missing_safety_doc)]

mod panel;
mod wasapi;

use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use windows_sys::core::GUID;
use windows_sys::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_SUCCESS, HMODULE, WIN32_ERROR};
use windows_sys::Win32::System::LibraryLoader::{
    GetModuleFileNameW, GetModuleHandleExW, GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS,
    GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT,
};
use windows_sys::Win32::System::Registry::{
    RegCloseKey, RegCreateKeyExW, RegDeleteTreeW, RegSetValueExW, HKEY, HKEY_LOCAL_MACHINE,
    KEY_WRITE, REG_OPTION_NON_VOLATILE, REG_SZ,
};

// ── identity ──────────────────────────────────────────────────────────────────

// {8B85C19A-3E4F-4D2B-9C71-52A1E4D0F3AB} — RustASIO's CLSID. ASIO quirk:
// hosts also pass this same GUID as the IID in QueryInterface.
const CLSID_RUSTASIO: GUID = GUID {
    data1: 0x8B85C19A,
    data2: 0x3E4F,
    data3: 0x4D2B,
    data4: [0x9C, 0x71, 0x52, 0xA1, 0xE4, 0xD0, 0xF3, 0xAB],
};
const CLSID_STR: &str = "{8B85C19A-3E4F-4D2B-9C71-52A1E4D0F3AB}";
const DRIVER_NAME: &str = "RustASIO";

const IID_IUNKNOWN: GUID = GUID {
    data1: 0x00000000,
    data2: 0x0000,
    data3: 0x0000,
    data4: [0xC0, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x46],
};
const IID_ICLASSFACTORY: GUID = GUID {
    data1: 0x00000001,
    data2: 0x0000,
    data3: 0x0000,
    data4: [0xC0, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x46],
};

pub(crate) fn guid_eq(a: &GUID, b: &GUID) -> bool {
    a.data1 == b.data1 && a.data2 == b.data2 && a.data3 == b.data3 && a.data4 == b.data4
}

// ── HRESULTs ──────────────────────────────────────────────────────────────────

type HRESULT = i32;
const S_OK: HRESULT = 0;
const S_FALSE: HRESULT = 1;
const E_UNEXPECTED: HRESULT = 0x8000FFFFu32 as i32;
const E_POINTER: HRESULT = 0x80004003u32 as i32;
const E_NOINTERFACE: HRESULT = 0x80004002u32 as i32;
const CLASS_E_NOAGGREGATION: HRESULT = 0x80040110u32 as i32;
const CLASS_E_CLASSNOTAVAILABLE: HRESULT = 0x80040111u32 as i32;

// ── ASIO protocol facts ───────────────────────────────────────────────────────

type AsioBool = i32; // ASIOTrue = 1, ASIOFalse = 0
type AsioError = i32;

const ASIO_TRUE: AsioBool = 1;
const ASE_OK: AsioError = 0;
const ASE_NOT_PRESENT: AsioError = -1000;
const ASE_HW_MALFUNCTION: AsioError = -999;
const ASE_INVALID_PARAMETER: AsioError = -998;
const ASE_INVALID_MODE: AsioError = -997;
const ASE_NO_CLOCK: AsioError = -995;

const ASIOST_FLOAT32_LSB: i32 = 19;

#[repr(C)]
struct AsioSamples {
    hi: u32,
    lo: u32,
}

#[repr(C)]
struct AsioChannelInfo {
    channel: i32,
    is_input: AsioBool,
    is_active: AsioBool,
    channel_group: i32,
    sample_type: i32,
    name: [u8; 32],
}

#[repr(C)]
struct AsioBufferInfo {
    is_input: AsioBool,
    channel_num: i32,
    buffers: [*mut c_void; 2],
}

// Host-side callback table passed to createBuffers. Only bufferSwitch is
// used by the M2 silent engine.
#[repr(C)]
struct AsioCallbacks {
    buffer_switch: unsafe extern "system" fn(i32, AsioBool),
    sample_rate_did_change: unsafe extern "system" fn(f64),
    asio_message: unsafe extern "system" fn(i32, i32, *mut c_void, *mut f64) -> i32,
    buffer_switch_time_info: *mut c_void,
}

#[repr(C)]
struct AsioClockSource {
    index: i32,
    associated_channel: i32,
    associated_group: i32,
    is_current_source: AsioBool,
    name: [u8; 32],
}

// ── IASIO vtable: 3 IUnknown + 21 ASIO slots, exact SDK order ─────────────────

#[repr(C)]
struct IASIOVtbl {
    // IUnknown
    query_interface:
        unsafe extern "system" fn(*mut Driver, *const GUID, *mut *mut c_void) -> HRESULT,
    add_ref: unsafe extern "system" fn(*mut Driver) -> u32,
    release: unsafe extern "system" fn(*mut Driver) -> u32,
    // IASIO — reorder anything here and the host jumps into garbage
    init: unsafe extern "system" fn(*mut Driver, *mut c_void) -> AsioBool,
    get_driver_name: unsafe extern "system" fn(*mut Driver, *mut u8),
    get_driver_version: unsafe extern "system" fn(*mut Driver) -> i32,
    get_error_message: unsafe extern "system" fn(*mut Driver, *mut u8),
    start: unsafe extern "system" fn(*mut Driver) -> AsioError,
    stop: unsafe extern "system" fn(*mut Driver) -> AsioError,
    get_channels: unsafe extern "system" fn(*mut Driver, *mut i32, *mut i32) -> AsioError,
    get_latencies: unsafe extern "system" fn(*mut Driver, *mut i32, *mut i32) -> AsioError,
    get_buffer_size:
        unsafe extern "system" fn(*mut Driver, *mut i32, *mut i32, *mut i32, *mut i32) -> AsioError,
    can_sample_rate: unsafe extern "system" fn(*mut Driver, f64) -> AsioError,
    get_sample_rate: unsafe extern "system" fn(*mut Driver, *mut f64) -> AsioError,
    set_sample_rate: unsafe extern "system" fn(*mut Driver, f64) -> AsioError,
    get_clock_sources:
        unsafe extern "system" fn(*mut Driver, *mut AsioClockSource, *mut i32) -> AsioError,
    set_clock_source: unsafe extern "system" fn(*mut Driver, i32) -> AsioError,
    get_sample_position:
        unsafe extern "system" fn(*mut Driver, *mut AsioSamples, *mut AsioSamples) -> AsioError,
    get_channel_info: unsafe extern "system" fn(*mut Driver, *mut AsioChannelInfo) -> AsioError,
    create_buffers:
        unsafe extern "system" fn(*mut Driver, *mut c_void, i32, i32, *mut c_void) -> AsioError,
    dispose_buffers: unsafe extern "system" fn(*mut Driver) -> AsioError,
    control_panel: unsafe extern "system" fn(*mut Driver) -> AsioError,
    future: unsafe extern "system" fn(*mut Driver, i32, *mut c_void) -> AsioError,
    output_ready: unsafe extern "system" fn(*mut Driver) -> AsioError,
}

static VTBL: IASIOVtbl = IASIOVtbl {
    query_interface: drv_query_interface,
    add_ref: drv_add_ref,
    release: drv_release,
    init: drv_init,
    get_driver_name: drv_get_driver_name,
    get_driver_version: drv_get_driver_version,
    get_error_message: drv_get_error_message,
    start: drv_start,
    stop: drv_stop,
    get_channels: drv_get_channels,
    get_latencies: drv_get_latencies,
    get_buffer_size: drv_get_buffer_size,
    can_sample_rate: drv_can_sample_rate,
    get_sample_rate: drv_get_sample_rate,
    set_sample_rate: drv_set_sample_rate,
    get_clock_sources: drv_get_clock_sources,
    set_clock_source: drv_set_clock_source,
    get_sample_position: drv_get_sample_position,
    get_channel_info: drv_get_channel_info,
    create_buffers: drv_create_buffers,
    dispose_buffers: drv_dispose_buffers,
    control_panel: drv_control_panel,
    future: drv_future,
    output_ready: drv_output_ready,
};

// ── silent engine (M2) ────────────────────────────────────────────────────────

/// Host bufferSwitch pointer, made Send so the engine thread can own a copy.
/// Calling it from our thread is the ASIO contract, not a hack.
#[derive(Clone, Copy)]
struct SendFnPtr(unsafe extern "system" fn(i32, AsioBool));
unsafe impl Send for SendFnPtr {}

/// Host asioMessage callback, carried by the config watcher thread.
#[derive(Clone, Copy)]
struct SendMsgPtr(unsafe extern "system" fn(i32, i32, *mut c_void, *mut f64) -> i32);
unsafe impl Send for SendMsgPtr {}

/// asioMessage selector: ask the host to stop, dispose, and reopen us —
/// the only way live config changes (mode, buffer size) can apply.
const K_ASIO_RESET_REQUEST: i32 = 3;

/// M2 engine: owns the ASIO double-buffers and a detached thread that fires
/// the host's bufferSwitch on a wall-clock schedule. No device, no sound —
/// just enough for a host to open, run, and show its transport moving.
///
/// Teardown rule (learned from a live Ableton deadlock): NEVER join the
/// engine thread from a host call. The host calls stop() while holding its
/// audio lock; if our thread is inside bufferSwitch waiting on that same
/// lock, a join deadlocks the DAW. Instead: signal, wait bounded, walk away.
/// The thread co-owns the buffer storage (Arc), so even an abandoned
/// in-flight callback can never touch freed memory.
struct Engine {
    storage: Arc<Vec<Box<[f32]>>>, // shared with the thread — see rule above
    /// [L half0, L half1, R half0, R half1] pointers into `storage`
    asio_bufs: [*const f32; 4],
    /// host-opened input channels, each mapped to its device channel
    asio_in_maps: Arc<Vec<wasapi::InputMap>>,
    with_input: bool,
    input_state: Arc<AtomicI32>,
    ring_drops: Arc<AtomicU64>,
    ring_dry: Arc<AtomicU64>,
    buffer_size: i32,
    buffer_switch: SendFnPtr,
    asio_message: SendMsgPtr,
    running: Arc<AtomicBool>,
    thread_alive: Arc<AtomicBool>,
    sample_pos: Arc<AtomicU64>,
    /// QPC nanoseconds latched when sample_pos last advanced
    sample_qpc: Arc<AtomicU64>,
    underruns: Arc<AtomicU64>,
    /// k>1 pipeline: periods played silent because the host missed its half
    late_switches: Arc<AtomicU64>,
    /// stops the config watcher thread (detached; signal only, never join)
    watcher_stop: Arc<AtomicBool>,
}
unsafe impl Send for Engine {}

impl Engine {
    /// Ask the thread to exit and give it up to ~250 ms to actually leave
    /// the callback loop. On timeout the thread is abandoned; it exits on
    /// its own once the host unblocks it, and the Arc keeps its memory valid.
    fn signal_stop_and_wait(&self) {
        self.running.store(false, Ordering::Release);
        for _ in 0..250 {
            if !self.thread_alive.load(Ordering::Acquire) {
                return;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
    }
}

impl Drop for Engine {
    fn drop(&mut self) {
        // Signal only — waiting here could run inside host teardown paths.
        self.running.store(false, Ordering::Release);
        self.watcher_stop.store(true, Ordering::Release);
        wasapi::clear_reset_notifier();
    }
}

// ── driver object ─────────────────────────────────────────────────────────────

#[repr(C)]
struct Driver {
    vtbl: *const IASIOVtbl, // must stay the first field
    refs: AtomicU32,
    engine: Mutex<Option<Engine>>,
}

/// Poison-proof lock: a panic on another thread must not turn into an
/// unwind across the COM boundary (that aborts the host DAW).
fn engine_of(d: &Driver) -> std::sync::MutexGuard<'_, Option<Engine>> {
    d.engine.lock().unwrap_or_else(PoisonError::into_inner)
}

static OBJECT_COUNT: AtomicU32 = AtomicU32::new(0);
static LOCK_COUNT: AtomicU32 = AtomicU32::new(0);
// Device facts discovered by init()'s probe; defaults until then.
static SAMPLE_RATE_BITS: AtomicU64 = AtomicU64::new(0x40E7700000000000); // 48000.0
static PERIOD_FRAMES: AtomicU32 = AtomicU32::new(128);
static LAST_HR: AtomicI32 = AtomicI32::new(0);
static MODE_RESOLVED: AtomicU32 = AtomicU32::new(wasapi::MODE_SHARED as u32);
// HRESULT of the exclusive attempt the last probe fell back from (0 = none).
static EXCLUSIVE_REFUSED_HR: AtomicI32 = AtomicI32::new(0);
// 0 = no input, 1 = mic usable at the render rate, negative = probe HRESULT
static INPUT_AVAILABLE: AtomicI32 = AtomicI32::new(0);
// Channel count of the capture endpoint the probe opened (0 = none). Every
// device channel is exposed as its own ASIO input so hosts pick channels in
// their own UI (Model 12: the mic isn't on channels 1/2).
static INPUT_CHANNELS: AtomicU32 = AtomicU32::new(0);
// The config mode the last successful probe ran with — a differing
// config_mode() means the query surface is stale and needs a re-probe.
static CONFIG_MODE_USED: AtomicU32 = AtomicU32::new(wasapi::MODE_AUTO as u32);
// Host-requested sample rate (f64 bits; 0 = none — follow the device mix
// rate). Set by setSampleRate, consumed by every probe. Exclusive-tier
// feature: shared mode cannot leave the mix rate.
static REQUESTED_RATE_BITS: AtomicU64 = AtomicU64::new(0);
// Same idea for the device keys (output + input).
static CONFIG_DEVICE_USED: std::sync::Mutex<String> = std::sync::Mutex::new(String::new());
static CONFIG_INPUT_USED: std::sync::Mutex<String> = std::sync::Mutex::new(String::new());

/// One value from %USERPROFILE%\RustASIO.toml — line-oriented on purpose,
/// the config is two known keys, not general TOML.
fn config_value(key: &str) -> Option<String> {
    let mut path = std::path::PathBuf::from(std::env::var_os("USERPROFILE")?);
    path.push("RustASIO.toml");
    let text = std::fs::read_to_string(path).ok()?;
    // Editors that save "UTF-8 with BOM" would otherwise hide the first key
    // (write_user_config puts `mode` there) behind U+FEFF, which trim() keeps.
    let text = text.strip_prefix('\u{feff}').unwrap_or(&text);
    for line in text.lines() {
        let line = line.trim();
        if let Some(value) = line.strip_prefix(key) {
            let value = value.trim_start_matches(['=', ' ', '\t', '"']);
            return Some(value.trim_end_matches('"').to_string());
        }
    }
    None
}

/// Mode selection (`mode = "exclusive"` | `"shared"` | `"auto"`). Missing or
/// unreadable means auto: take the low-latency path when the device allows
/// it, degrade gracefully when not.
fn config_mode() -> u8 {
    match config_value("mode").as_deref() {
        Some(v) if v.starts_with("exclusive") => wasapi::MODE_EXCLUSIVE,
        Some(v) if v.starts_with("shared") => wasapi::MODE_SHARED,
        _ => wasapi::MODE_AUTO,
    }
}

/// Output device pick (`device = "<substring>"`), matched case-insensitively
/// against endpoint names (panel lists them). Missing/empty = Windows default.
fn config_device() -> String {
    config_value("device").unwrap_or_default()
}

/// Input device pick (`input_device = "<substring>"`), same semantics.
/// The literal value "none" disables capture entirely (output-only driver).
fn config_input_device() -> String {
    config_value("input_device").unwrap_or_default()
}

fn input_disabled() -> bool {
    config_input_device().eq_ignore_ascii_case("none")
}

/// Rewrite the config with the panel's picks. Known keys are replaced, any
/// other lines preserved; no device means "follow the Windows default".
fn write_user_config(device: Option<&str>, input: Option<&str>, mode: &str, buffer: Option<i32>) {
    let Some(profile) = std::env::var_os("USERPROFILE") else {
        return;
    };
    let mut path = std::path::PathBuf::from(profile);
    path.push("RustASIO.toml");
    let existing = std::fs::read_to_string(&path).unwrap_or_default();
    let existing = existing.strip_prefix('\u{feff}').unwrap_or(&existing);
    let mut lines = vec![format!("mode = \"{mode}\"")];
    if let Some(b) = buffer {
        lines.push(format!("buffer = {b}"));
    }
    if let Some(d) = device {
        lines.push(format!("device = \"{d}\""));
    }
    if let Some(i) = input {
        lines.push(format!("input_device = \"{i}\""));
    }
    for line in existing.lines() {
        let t = line.trim();
        if !t.is_empty()
            && !t.starts_with("mode")
            && !t.starts_with("buffer")
            && !t.starts_with("device")
            && !t.starts_with("input_device")
        {
            lines.push(line.to_string());
        }
    }
    let _ = std::fs::write(&path, lines.join("\r\n") + "\r\n");
}

/// Preferred ASIO buffer (`buffer = <frames>`), snapped to the nearest
/// supported size — 1/2/4 × the device engine period; the period itself when
/// unset. Ableton takes the driver's preferred size as *the* buffer size, so
/// this key is how the user picks until the panel dialog lands.
fn preferred_frames(period: i32) -> i32 {
    let want = config_value("buffer")
        .and_then(|v| {
            v.split_whitespace()
                .next()
                .and_then(|n| n.parse::<i32>().ok())
        })
        .unwrap_or(period);
    let mut best = period;
    for k in [2, 4] {
        if (k * period - want).abs() < (best - want).abs() {
            best = k * period;
        }
    }
    best
}

fn driver_new() -> *mut Driver {
    OBJECT_COUNT.fetch_add(1, Ordering::AcqRel);
    Box::into_raw(Box::new(Driver {
        vtbl: &VTBL,
        refs: AtomicU32::new(1),
        engine: Mutex::new(None),
    }))
}

/// Copy a NUL-terminated string into a caller-owned char buffer.
unsafe fn put_cstr(dst: *mut u8, src: &str, cap: usize) {
    let n = src.len().min(cap - 1);
    std::ptr::copy_nonoverlapping(src.as_ptr(), dst, n);
    *dst.add(n) = 0;
}

unsafe extern "system" fn drv_query_interface(
    this: *mut Driver,
    riid: *const GUID,
    ppv: *mut *mut c_void,
) -> HRESULT {
    if ppv.is_null() {
        return E_POINTER;
    }
    // ASIO hosts ask for the driver's own CLSID as the interface id.
    if guid_eq(&*riid, &IID_IUNKNOWN) || guid_eq(&*riid, &CLSID_RUSTASIO) {
        drv_add_ref(this);
        *ppv = this as *mut c_void;
        S_OK
    } else {
        *ppv = std::ptr::null_mut();
        E_NOINTERFACE
    }
}

unsafe extern "system" fn drv_add_ref(this: *mut Driver) -> u32 {
    (*this).refs.fetch_add(1, Ordering::AcqRel) + 1
}

unsafe extern "system" fn drv_release(this: *mut Driver) -> u32 {
    let left = (*this).refs.fetch_sub(1, Ordering::AcqRel) - 1;
    if left == 0 {
        drop(Box::from_raw(this));
        OBJECT_COUNT.fetch_sub(1, Ordering::AcqRel);
    }
    left
}

unsafe extern "system" fn drv_init(_this: *mut Driver, _sys_handle: *mut c_void) -> AsioBool {
    // Discover what a stream would get right now (opening exclusive briefly
    // when configured — the only way to learn the aligned buffer size); this
    // feeds getBufferSize/getSampleRate before any stream exists.
    match run_probe() {
        Ok(()) => ASIO_TRUE,
        Err(_) => 0, // ASIOFalse — host will show a driver error and ask us why
    }
}

/// Probe the device with the configured mode and publish what the query
/// surface (getBufferSize/getSampleRate/getChannels) reports.
fn run_probe() -> Result<(), i32> {
    let mode = config_mode();
    let device = config_device();
    let input = config_input_device();
    wasapi::set_device_filter(&device);
    wasapi::set_input_filter(&input);
    if let Ok(mut d) = CONFIG_DEVICE_USED.lock() {
        *d = device;
    }
    if let Ok(mut i) = CONFIG_INPUT_USED.lock() {
        *i = input;
    }
    let want_rate = match REQUESTED_RATE_BITS.load(Ordering::Acquire) {
        0 => None,
        bits => Some(f64::from_bits(bits) as u32),
    };
    // Exclusive that the endpoint refuses (Bluetooth, virtual devices) falls
    // back to shared instead of killing the driver in the host — the panel's
    // resolved-mode line shows what actually opened. Validating this at
    // Apply time instead deadlocked/froze the UI (BT endpoints can block
    // capability probes indefinitely, 2026-07-16).
    // Fallback ladder: requested mode+rate, then shared, then both again
    // without the rate. A host-requested rate the current endpoint can't do
    // (shared is mix-locked) must degrade the rate, never kill the driver.
    let attempts: [(u8, Option<u32>); 4] = [
        (mode, want_rate),
        (wasapi::MODE_SHARED, want_rate),
        (mode, None),
        (wasapi::MODE_SHARED, None),
    ];
    let mut probed = Err(-1);
    let mut used_rate = want_rate;
    // Why exclusive was refused, if it was — the panel shows it, so a user
    // who asked for exclusive and got shared learns the reason instead of
    // guessing (in use / no format / blocked in Sound settings / ...).
    let mut excl_refused = 0i32;
    for (m, r) in attempts {
        probed = wasapi::probe(m, r);
        match probed {
            Ok(_) => {
                used_rate = r;
                break;
            }
            Err(hr) if m != wasapi::MODE_SHARED && excl_refused == 0 => excl_refused = hr,
            Err(_) => {}
        }
    }
    if probed.is_ok() && used_rate.is_none() && want_rate.is_some() {
        // The requested rate is unsatisfiable here — forget it, or the
        // refresh path would re-probe forever chasing it.
        REQUESTED_RATE_BITS.store(0, Ordering::Release);
    }
    match probed {
        Ok(info) => {
            SAMPLE_RATE_BITS.store((info.rate as f64).to_bits(), Ordering::Release);
            PERIOD_FRAMES.store(info.period_frames, Ordering::Release);
            MODE_RESOLVED.store(info.resolved_mode as u32, Ordering::Release);
            EXCLUSIVE_REFUSED_HR.store(
                if info.resolved_mode == wasapi::MODE_EXCLUSIVE {
                    0
                } else {
                    excl_refused
                },
                Ordering::Release,
            );
            CONFIG_MODE_USED.store(mode as u32, Ordering::Release);
            INPUT_AVAILABLE.store(
                if input_disabled() {
                    INPUT_CHANNELS.store(0, Ordering::Release);
                    0 // user turned inputs off: hosts see an output-only driver
                } else {
                    match wasapi::probe_input(
                        info.rate,
                        info.resolved_mode == wasapi::MODE_EXCLUSIVE,
                    ) {
                        Ok(ch) => {
                            INPUT_CHANNELS.store(ch as u32, Ordering::Release);
                            1
                        }
                        Err(hr) => {
                            INPUT_CHANNELS.store(0, Ordering::Release);
                            hr.min(-1)
                        }
                    }
                },
                Ordering::Release,
            );
            LAST_HR.store(0, Ordering::Release);
            Ok(())
        }
        Err(hr) => {
            LAST_HR.store(hr, Ordering::Release);
            Err(hr)
        }
    }
}

/// After a reset the host reopens without calling init() again; if the mode
/// key changed meanwhile, the published period/rate belong to the old mode.
/// Only safe with no engine — probing can open the device exclusively.
fn refresh_probe_if_reconfigured(d: &Driver) {
    let device_changed = CONFIG_DEVICE_USED
        .lock()
        .map(|used| *used != config_device())
        .unwrap_or(false)
        || CONFIG_INPUT_USED
            .lock()
            .map(|used| *used != config_input_device())
            .unwrap_or(false);
    let rate_pending = match REQUESTED_RATE_BITS.load(Ordering::Acquire) {
        0 => false,
        bits => bits != SAMPLE_RATE_BITS.load(Ordering::Acquire),
    };
    if engine_of(d).is_none()
        && (config_mode() as u32 != CONFIG_MODE_USED.load(Ordering::Acquire)
            || device_changed
            || rate_pending)
    {
        let _ = run_probe(); // failure keeps the previous published values
    }
}

unsafe extern "system" fn drv_get_driver_name(_this: *mut Driver, name: *mut u8) {
    put_cstr(name, DRIVER_NAME, 32);
}

unsafe extern "system" fn drv_get_driver_version(_this: *mut Driver) -> i32 {
    1
}

unsafe extern "system" fn drv_get_error_message(_this: *mut Driver, text: *mut u8) {
    let hr = LAST_HR.load(Ordering::Acquire);
    let msg = if hr == 0 {
        "RustASIO: no error".to_string()
    } else if hr == 0x80004005u32 as i32 {
        // Our generic marker: format negotiation failed on whatever device
        // was selected (or the fallback default — often a virtual endpoint
        // that refuses exclusive mode).
        "RustASIO: device unusable in this mode - check device & mode in \
         the control panel"
            .to_string()
    } else if hr == 0x8889000Au32 as i32 {
        // AUDCLNT_E_DEVICE_IN_USE
        "RustASIO: device is held exclusively by another application - \
         close it or pick a different device in the control panel"
            .to_string()
    } else if hr == 0x80070490u32 as i32 {
        // HRESULT_FROM_WIN32(ERROR_NOT_FOUND): GetDefaultAudioEndpoint on a
        // machine with no active output device (CI runners, headless boxes).
        "RustASIO: no audio output device found - connect or enable one in \
         Windows Sound settings"
            .to_string()
    } else if hr == 0x88890008u32 as i32 {
        // AUDCLNT_E_UNSUPPORTED_FORMAT
        "RustASIO: the device accepts none of the formats RustASIO offers - \
         try Shared mode or a different device in the control panel"
            .to_string()
    } else {
        format!("RustASIO: WASAPI error HRESULT {:#010X}", hr as u32)
    };
    put_cstr(text, &msg, 124);
}

unsafe extern "system" fn drv_start(this: *mut Driver) -> AsioError {
    let mut eng = engine_of(&*this);
    let Some(e) = eng.as_mut() else {
        return ASE_NOT_PRESENT; // start before createBuffers
    };
    if e.running.load(Ordering::Acquire) {
        return ASE_OK; // already running
    }
    e.sample_pos.store(0, Ordering::Release);
    e.sample_qpc.store(0, Ordering::Release);
    e.running.store(true, Ordering::Release);
    e.thread_alive.store(true, Ordering::Release);

    let init_result = Arc::new(AtomicI32::new(0));
    let params = wasapi::RenderParams {
        running: e.running.clone(),
        thread_alive: e.thread_alive.clone(),
        sample_pos: e.sample_pos.clone(),
        sample_qpc: e.sample_qpc.clone(),
        init_result: init_result.clone(),
        underruns: e.underruns.clone(),
        rate: f64::from_bits(SAMPLE_RATE_BITS.load(Ordering::Acquire)) as u32,
        buffer_switch: e.buffer_switch.0,
        asio_message: e.asio_message.0,
        asio_bufs: e.asio_bufs,
        asio_in_maps: e.asio_in_maps.clone(),
        with_input: e.with_input,
        input_state: e.input_state.clone(),
        ring_drops: e.ring_drops.clone(),
        ring_dry: e.ring_dry.clone(),
        late_switches: e.late_switches.clone(),
        frames: PERIOD_FRAMES.load(Ordering::Acquire),
        asio_frames: e.buffer_size as u32,
        mode: MODE_RESOLVED.load(Ordering::Acquire) as u8,
        storage_keepalive: e.storage.clone(),
    };
    drop(eng); // don't hold the mutex through the handshake below

    // Detached on purpose — see the Engine teardown rule.
    std::thread::spawn(move || wasapi::run_render(params));

    // Handshake: report a real verdict to the host instead of failing later.
    for _ in 0..400 {
        match init_result.load(Ordering::Acquire) {
            0 => std::thread::sleep(Duration::from_millis(5)),
            1 => return ASE_OK,
            hr => {
                LAST_HR.store(hr, Ordering::Release);
                if let Some(e) = engine_of(&*this).as_mut() {
                    e.running.store(false, Ordering::Release);
                }
                return ASE_HW_MALFUNCTION;
            }
        }
    }
    ASE_OK // thread still probing after 2 s; let it come up in the background
}

unsafe extern "system" fn drv_stop(this: *mut Driver) -> AsioError {
    // Clone the flags out, then wait WITHOUT holding the engine mutex —
    // the host may call getSamplePosition from another thread meanwhile.
    let flags = engine_of(&*this)
        .as_ref()
        .map(|e| (e.running.clone(), e.thread_alive.clone()));
    if let Some((running, alive)) = flags {
        running.store(false, Ordering::Release);
        for _ in 0..250 {
            if !alive.load(Ordering::Acquire) {
                break;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
    }
    ASE_OK
}

unsafe extern "system" fn drv_get_channels(
    _this: *mut Driver,
    num_inputs: *mut i32,
    num_outputs: *mut i32,
) -> AsioError {
    *num_inputs = if INPUT_AVAILABLE.load(Ordering::Acquire) == 1 {
        INPUT_CHANNELS.load(Ordering::Acquire) as i32
    } else {
        0
    };
    *num_outputs = 2;
    ASE_OK
}

unsafe extern "system" fn drv_get_latencies(
    this: *mut Driver,
    input: *mut i32,
    output: *mut i32,
) -> AsioError {
    // Output: a host-written sample waits behind the endpoint buffer (the
    // REAL one — shared engines buffer more than one period). At k = 1 that
    // IS the ASIO buffer: the host fills the endpoint's free period inside
    // the callback and it plays after the current one — counting the buffer
    // on top double-reported it (2026-10-07, vs ASIO4ALL). At k > 1 the host
    // renders one ASIO buffer while the other streams, so add one buffer.
    // Input: a mic sample waits up to one capture packet cadence, then
    // behind the ring's steady-state fill (ASIO buffer + ~1.5 cadences, see
    // run_render) — reported as buffer + 2 cadences.
    // Best knowledge wins: running stream, then the discovered floor
    // (survives between streams), then the probe value. Everything here is
    // an atomic load at query time — the render loop is untouched.
    let active = wasapi::ACTIVE_PERIOD.load(Ordering::Acquire) as i32;
    let floor = wasapi::PERIOD_FLOOR.load(Ordering::Acquire) as i32;
    let probe = PERIOD_FRAMES.load(Ordering::Acquire) as i32;
    let period = if active > 0 {
        active
    } else if floor > 0 {
        floor
    } else {
        probe
    };
    let total = match wasapi::ACTIVE_TOTAL.load(Ordering::Acquire) as i32 {
        // No stream yet: what the probe's session actually had (one period
        // for event-driven exclusive, two for timer-driven, the engine
        // buffer for shared).
        0 => (wasapi::PROBE_TOTAL.load(Ordering::Acquire) as i32).max(period),
        t => t,
    };
    let eng = engine_of(&*this);
    let out = eng.as_ref().map_or(total, |e| {
        if active == 0
            && e.buffer_size > period
            && MODE_RESOLVED.load(Ordering::Acquire) as u8 == wasapi::MODE_EXCLUSIVE
        {
            // Before start(): exclusive with a buffer above the period opens
            // the device AT the buffer (direct, no pipeline) — report that,
            // since hosts read this once. run_render sends
            // kAsioLatenciesChanged if the device refuses and it aggregates.
            return e.buffer_size;
        }
        let pipeline = if e.buffer_size > period {
            e.buffer_size
        } else {
            0
        };
        total + pipeline
    });
    let cap_period = wasapi::CAPTURE_PERIOD.load(Ordering::Acquire) as i32;
    let in_lat = eng.as_ref().map_or(out, |e| {
        if cap_period > 0 {
            e.buffer_size + 2 * cap_period
        } else {
            out // no capture running: mirror output, hosts ignore it
        }
    });
    drop(eng);
    *input = if INPUT_AVAILABLE.load(Ordering::Acquire) == 1 {
        in_lat
    } else {
        0
    };
    *output = out;
    ASE_OK
}

unsafe extern "system" fn drv_get_buffer_size(
    this: *mut Driver,
    min: *mut i32,
    max: *mut i32,
    preferred: *mut i32,
    granularity: *mut i32,
) -> AsioError {
    refresh_probe_if_reconfigured(&*this);
    // The device engine period is the floor; the host may also take 2× or 4×
    // (bufferSwitch aggregated over k periods, endpoint still fed per period).
    let period = PERIOD_FRAMES.load(Ordering::Acquire) as i32;
    *min = period;
    *max = 4 * period;
    *preferred = preferred_frames(period);
    *granularity = -1; // powers of two between min and max
    ASE_OK
}

unsafe extern "system" fn drv_can_sample_rate(_this: *mut Driver, rate: f64) -> AsioError {
    if rate == f64::from_bits(SAMPLE_RATE_BITS.load(Ordering::Acquire)) {
        return ASE_OK; // current rate always works
    }
    // Other rates go through the exclusive tier; shared is mix-locked.
    if config_mode() == wasapi::MODE_SHARED {
        return ASE_NO_CLOCK;
    }
    // Standard rates only: some drivers' IsFormatSupported answers yes to
    // anything and then fails at Initialize (Realtek accepted 12345 Hz).
    const RATES: [f64; 6] = [44100.0, 48000.0, 88200.0, 96000.0, 176400.0, 192000.0];
    if RATES.contains(&rate) && wasapi::rate_supported(rate as u32) {
        ASE_OK
    } else {
        ASE_NO_CLOCK
    }
}

unsafe extern "system" fn drv_get_sample_rate(_this: *mut Driver, rate: *mut f64) -> AsioError {
    *rate = f64::from_bits(SAMPLE_RATE_BITS.load(Ordering::Acquire));
    ASE_OK
}

unsafe extern "system" fn drv_set_sample_rate(this: *mut Driver, rate: f64) -> AsioError {
    if rate == f64::from_bits(SAMPLE_RATE_BITS.load(Ordering::Acquire)) {
        return ASE_OK; // already there
    }
    if drv_can_sample_rate(this, rate) != ASE_OK {
        return ASE_NO_CLOCK;
    }
    REQUESTED_RATE_BITS.store(rate.to_bits(), Ordering::Release);
    if engine_of(&*this).is_some() {
        // Live stream: the switch needs a full reopen. Ask the host; the
        // re-probe happens on its way back in (rate_pending in the refresh).
        let msg = engine_of(&*this).as_ref().map(|e| e.asio_message.0);
        if let Some(msg) = msg {
            msg(
                K_ASIO_RESET_REQUEST,
                0,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            );
        }
        return ASE_OK;
    }
    // No stream: re-probe now so the host reads the new rate immediately.
    match run_probe() {
        Ok(()) if SAMPLE_RATE_BITS.load(Ordering::Acquire) == rate.to_bits() => ASE_OK,
        _ => {
            // Device refused after all — forget the request and republish
            // the old truth.
            REQUESTED_RATE_BITS.store(0, Ordering::Release);
            let _ = run_probe();
            ASE_NO_CLOCK
        }
    }
}

unsafe extern "system" fn drv_get_clock_sources(
    _this: *mut Driver,
    clocks: *mut AsioClockSource,
    num: *mut i32,
) -> AsioError {
    if *num >= 1 && !clocks.is_null() {
        let c = &mut *clocks;
        c.index = 0;
        c.associated_channel = -1;
        c.associated_group = -1;
        c.is_current_source = ASIO_TRUE;
        c.name = [0; 32];
        put_cstr(c.name.as_mut_ptr(), "Internal", 32);
    }
    *num = 1;
    ASE_OK
}

unsafe extern "system" fn drv_set_clock_source(_this: *mut Driver, index: i32) -> AsioError {
    if index == 0 {
        ASE_OK
    } else {
        ASE_INVALID_PARAMETER
    }
}

unsafe extern "system" fn drv_get_sample_position(
    this: *mut Driver,
    pos: *mut AsioSamples,
    stamp: *mut AsioSamples,
) -> AsioError {
    let (samples, latched) = engine_of(&*this).as_ref().map_or((0, 0), |e| {
        (
            e.sample_pos.load(Ordering::Acquire),
            e.sample_qpc.load(Ordering::Acquire),
        )
    });
    // Real wall-clock time: hosts feed this stamp to their clock PLL, so a
    // sample-derived value (perfect line, no jitter) starves the PLL of the
    // actual device rate. Before the first render round, "now" is the best
    // truth available.
    let nanos = if latched != 0 {
        latched
    } else {
        wasapi::qpc_nanos()
    };
    (*pos).hi = (samples >> 32) as u32;
    (*pos).lo = samples as u32;
    (*stamp).hi = (nanos >> 32) as u32;
    (*stamp).lo = nanos as u32;
    ASE_OK
}

unsafe extern "system" fn drv_get_channel_info(
    _this: *mut Driver,
    info: *mut AsioChannelInfo,
) -> AsioError {
    let info = &mut *info;
    if info.is_input != 0 {
        if INPUT_AVAILABLE.load(Ordering::Acquire) != 1
            || info.channel < 0
            || info.channel >= INPUT_CHANNELS.load(Ordering::Acquire) as i32
        {
            return ASE_INVALID_PARAMETER;
        }
    } else if info.channel < 0 || info.channel > 1 {
        return ASE_INVALID_PARAMETER;
    }
    info.is_active = 0;
    info.channel_group = 0;
    info.sample_type = ASIOST_FLOAT32_LSB;
    info.name = [0; 32];
    // Device channel numbers, 1-based, matching how mixers label them.
    let name = if info.is_input != 0 {
        format!("In {}", info.channel + 1)
    } else if info.channel == 0 {
        "Out L".to_string()
    } else {
        "Out R".to_string()
    };
    put_cstr(info.name.as_mut_ptr(), &name, 32);
    ASE_OK
}

unsafe extern "system" fn drv_create_buffers(
    this: *mut Driver,
    buffer_infos: *mut c_void,
    num_channels: i32,
    buffer_size: i32,
    callbacks: *mut c_void,
) -> AsioError {
    if buffer_infos.is_null() || callbacks.is_null() {
        return ASE_INVALID_PARAMETER;
    }
    let in_channels = INPUT_CHANNELS.load(Ordering::Acquire) as i32;
    if num_channels < 1
        || num_channels as i64 > 2 + in_channels as i64
        || !(1..=8192).contains(&buffer_size)
    {
        return ASE_INVALID_PARAMETER;
    }
    refresh_probe_if_reconfigured(&*this); // before taking the engine lock
    let mut eng = engine_of(&*this);
    eng.take(); // drop any previous engine (stops its thread via Drop)

    let period = PERIOD_FRAMES.load(Ordering::Acquire) as i32;
    if buffer_size != period && buffer_size != 2 * period && buffer_size != 4 * period {
        return ASE_INVALID_MODE; // must be 1/2/4 × the device engine period
    }

    let input_ok = INPUT_AVAILABLE.load(Ordering::Acquire) == 1;
    let infos =
        std::slice::from_raw_parts_mut(buffer_infos as *mut AsioBufferInfo, num_channels as usize);
    let mut storage: Vec<Box<[f32]>> = Vec::with_capacity(2 * num_channels as usize + 4);
    let mut asio_bufs: [*const f32; 4] = [std::ptr::null(); 4];
    let mut in_maps: Vec<wasapi::InputMap> = Vec::new();
    for info in infos.iter_mut() {
        if info.is_input != 0 {
            // Any device channel the probe reported is fair game — hosts
            // pick the ones they want (Model 12: the mic isn't on 1/2).
            if !input_ok || info.channel_num < 0 || info.channel_num >= in_channels {
                return ASE_INVALID_PARAMETER;
            }
            let mut halves: [*const f32; 2] = [std::ptr::null(); 2];
            for (half, slot) in info.buffers.iter_mut().enumerate() {
                let mut buf = vec![0f32; buffer_size as usize].into_boxed_slice();
                *slot = buf.as_mut_ptr() as *mut c_void;
                halves[half] = buf.as_ptr();
                storage.push(buf);
            }
            in_maps.push(wasapi::InputMap {
                dev_ch: info.channel_num as usize,
                halves,
            });
        } else {
            if info.channel_num < 0 || info.channel_num > 1 {
                return ASE_INVALID_PARAMETER; // stereo out only (endpoint width)
            }
            for (half, slot) in info.buffers.iter_mut().enumerate() {
                let mut buf = vec![0f32; buffer_size as usize].into_boxed_slice();
                *slot = buf.as_mut_ptr() as *mut c_void;
                asio_bufs[info.channel_num as usize * 2 + half] = buf.as_ptr();
                storage.push(buf);
            }
        }
    }
    let with_input = !in_maps.is_empty();
    // Host may open a single output channel; feed the other side silence.
    // (Missing input channels stay null — the render loop skips them.)
    for pair in [0usize, 2] {
        if asio_bufs[pair].is_null() {
            for half in 0..2 {
                let buf = vec![0f32; buffer_size as usize].into_boxed_slice();
                asio_bufs[pair + half] = buf.as_ptr();
                storage.push(buf);
            }
        }
    }

    let cbs = &*(callbacks as *const AsioCallbacks);
    let watcher_stop = Arc::new(AtomicBool::new(false));
    *eng = Some(Engine {
        storage: Arc::new(storage),
        asio_bufs,
        asio_in_maps: Arc::new(in_maps),
        with_input,
        input_state: Arc::new(AtomicI32::new(0)),
        ring_drops: Arc::new(AtomicU64::new(0)),
        ring_dry: Arc::new(AtomicU64::new(0)),
        buffer_size,
        buffer_switch: SendFnPtr(cbs.buffer_switch),
        asio_message: SendMsgPtr(cbs.asio_message),
        running: Arc::new(AtomicBool::new(false)),
        thread_alive: Arc::new(AtomicBool::new(false)),
        sample_pos: Arc::new(AtomicU64::new(0)),
        sample_qpc: Arc::new(AtomicU64::new(0)),
        underruns: Arc::new(AtomicU64::new(0)),
        late_switches: Arc::new(AtomicU64::new(0)),
        watcher_stop: watcher_stop.clone(),
    });
    if let Some(e) = eng.as_ref() {
        *PANEL_STATS.lock().unwrap_or_else(PoisonError::into_inner) = Some(PanelStats {
            buffer_size: e.buffer_size,
            underruns: e.underruns.clone(),
            late: e.late_switches.clone(),
            drops: e.ring_drops.clone(),
            dry: e.ring_dry.clone(),
            input_state: e.input_state.clone(),
        });
    }
    drop(eng);

    // Config watcher (FlexASIO pattern): a live stream can't change mode or
    // buffer size, so when the config diverges from what this engine opened
    // with, ask the host to tear down and reopen via kAsioResetRequest.
    // Detached + signal-only teardown, same rule as the engine thread.
    let msg = SendMsgPtr(cbs.asio_message);
    let base_mode = config_mode();
    let base_device = config_device();
    let base_input = config_input_device();
    let base_buffer = preferred_frames(PERIOD_FRAMES.load(Ordering::Acquire) as i32);

    // Windows-level counterpart to the config watcher above: if this engine
    // is following "Windows default" (no device override) and the user
    // switches the system default output, the watcher's config-file poll
    // never notices (config_device() is still empty) and the stream would
    // silently keep rendering to the old endpoint. The notification
    // callback catches that the instant Windows reports it.
    wasapi::ensure_default_device_notifications();
    wasapi::set_reset_notifier(cbs.asio_message as usize, base_device.is_empty());

    std::thread::spawn(move || {
        let mut ticks = 0u32;
        loop {
            std::thread::sleep(Duration::from_millis(250));
            if watcher_stop.load(Ordering::Acquire) {
                return;
            }
            ticks += 1;
            if !ticks.is_multiple_of(4) {
                continue; // stay killable at 250 ms, hit the disk only at 1 s
            }
            let period = PERIOD_FRAMES.load(Ordering::Acquire) as i32;
            if config_mode() != base_mode
                || config_device() != base_device
                || config_input_device() != base_input
                || preferred_frames(period) != base_buffer
            {
                if watcher_stop.load(Ordering::Acquire) {
                    return; // engine died while we read the config
                }
                unsafe {
                    (msg.0)(
                        K_ASIO_RESET_REQUEST,
                        0,
                        std::ptr::null_mut(),
                        std::ptr::null_mut(),
                    );
                }
                return; // host reopens; the next engine brings a new watcher
            }
        }
    });
    ASE_OK
}

unsafe extern "system" fn drv_dispose_buffers(this: *mut Driver) -> AsioError {
    // Take the engine out under the lock, then stop it outside the lock.
    // Buffer memory is Arc-shared with the thread, so this is safe even if
    // an abandoned callback is still in flight.
    let engine = engine_of(&*this).take();
    if let Some(e) = engine {
        e.signal_stop_and_wait();
    }
    // Drop the dead engine's counter handles too, or the panel keeps showing
    // a buffer size and "capturing" for a stream that no longer exists.
    *PANEL_STATS.lock().unwrap_or_else(PoisonError::into_inner) = None;
    ASE_OK
}

/// True while the panel MessageBox is up — its owner hwnd is null, so the
/// host's Hardware Setup button stays clickable and would stack boxes.
static PANEL_OPEN: AtomicBool = AtomicBool::new(false);

/// Counter handles of the current engine, published for the panel's live
/// status (its thread has no driver pointer; Arcs stay valid regardless of
/// engine teardown). Replaced wholesale at every createBuffers.
struct PanelStats {
    buffer_size: i32,
    underruns: Arc<AtomicU64>,
    late: Arc<AtomicU64>,
    drops: Arc<AtomicU64>,
    dry: Arc<AtomicU64>,
    input_state: Arc<AtomicI32>,
}
static PANEL_STATS: Mutex<Option<PanelStats>> = Mutex::new(None);

/// The panel's status block, rebuilt from globals only — safe from any
/// thread, refreshed by the panel's 1 Hz timer while it is open.
pub(crate) fn panel_status_text() -> String {
    let rate = f64::from_bits(SAMPLE_RATE_BITS.load(Ordering::Acquire));
    let stats = PANEL_STATS.lock().unwrap_or_else(PoisonError::into_inner);
    let (buffer, underruns, input_live, drift, dry, late) = match stats.as_ref() {
        Some(s) => (
            format!("{} samples", s.buffer_size),
            s.underruns.load(Ordering::Acquire),
            s.input_state.load(Ordering::Acquire),
            s.drops.load(Ordering::Acquire),
            s.dry.load(Ordering::Acquire),
            s.late.load(Ordering::Acquire),
        ),
        None => ("not created".to_string(), 0, 0, 0, 0, 0),
    };
    drop(stats);
    let input = if input_disabled() {
        "disabled".to_string()
    } else {
        match (INPUT_AVAILABLE.load(Ordering::Acquire), input_live) {
            (1, 1) => "capturing".to_string(),
            (1, s) if s < 0 => format!("open failed ({:#010X})", s as u32),
            (1, _) => "ready".to_string(),
            (s, _) if s < 0 => format!("unavailable ({:#010X})", s as u32),
            _ => "unavailable".to_string(),
        }
    };
    let mode = match MODE_RESOLVED.load(Ordering::Acquire) as u8 {
        wasapi::MODE_EXCLUSIVE => "WASAPI exclusive".to_string(),
        _ => match EXCLUSIVE_REFUSED_HR.load(Ordering::Acquire) {
            0 => "WASAPI shared".to_string(),
            hr => {
                let why = match hr as u32 {
                    0x8889000A => "device in use".to_string(),
                    0x88890008 => "no supported format".to_string(),
                    0x8889000E => "blocked in Windows Sound settings".to_string(),
                    0x80070057 => "driver refuses event mode".to_string(),
                    other => format!("HRESULT {other:#010X}"),
                };
                format!("WASAPI shared (exclusive refused: {why})")
            }
        },
    };
    let device = wasapi::device_name();
    #[cfg(feature = "devinfo")]
    let ident = format!(
        "RustASIO {} ({})\n{}\n\n",
        env!("CARGO_PKG_VERSION"),
        env!("BUILD_ID"),
        dll_path().unwrap_or_default()
    );
    #[cfg(not(feature = "devinfo"))]
    let ident = concat!("RustASIO ", env!("CARGO_PKG_VERSION"), "\n\n").to_string();
    #[cfg(feature = "devinfo")]
    let diag = format!(
        "{}Ring: cadence {} · pkt≤{} ×{} · fill at pop {}..{}\n",
        if wasapi::ACTIVE_TIMER_DRIVEN.load(Ordering::Acquire) {
            "Render: exclusive TIMER-driven\n"
        } else {
            ""
        },
        wasapi::CAPTURE_PERIOD.load(Ordering::Acquire),
        wasapi::DIAG_PACKET_MAX.load(Ordering::Acquire),
        wasapi::DIAG_PACKETS.load(Ordering::Acquire),
        match wasapi::DIAG_FILL_MIN.load(Ordering::Acquire) {
            u32::MAX => 0,
            v => v,
        },
        wasapi::DIAG_FILL_MAX.load(Ordering::Acquire),
    );
    #[cfg(not(feature = "devinfo"))]
    let diag = String::new();
    format!(
        "{ident}Device: {device}\n{mode} · {rate} Hz · {buffer}\n\
         Input: {input}\n\
         Underruns {underruns} · Late {late} · Slips {drift} · Dry {dry}\n{diag}\n\
         Changes apply live."
    )
}

unsafe extern "system" fn drv_control_panel(this: *mut Driver) -> AsioError {
    use windows_sys::Win32::UI::WindowsAndMessaging::{FindWindowW, SetForegroundWindow};
    if PANEL_OPEN
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        // Already open — surface the existing window instead of stacking one.
        let hwnd = FindWindowW(std::ptr::null(), wide("RustASIO by ThinkInSound").as_ptr());
        if !hwnd.is_null() {
            SetForegroundWindow(hwnd);
        }
        return ASE_OK;
    }
    let _ = this; // status comes from globals so the panel can refresh itself
    let period = PERIOD_FRAMES.load(Ordering::Acquire) as i32;
    let text = panel_status_text();
    let outputs = wasapi::render_device_names();
    let inputs = wasapi::capture_device_names();
    let cur_device = config_device();
    let cur_input = config_input_device();
    let cur_mode = config_mode();
    let cur_buffer = preferred_frames(period);
    // Own thread: a blocking panel on the host's UI thread freezes the DAW
    // window (seen in Ableton). State was snapshotted above, so the thread
    // carries only owned data — never the driver pointer. DllCanUnloadNow
    // reports busy while PANEL_OPEN so the DLL can't unload beneath it.
    std::thread::spawn(move || {
        panel::show(
            &text,
            outputs,
            inputs,
            period,
            &cur_device,
            &cur_input,
            cur_mode,
            cur_buffer,
        );
        PANEL_OPEN.store(false, Ordering::Release);
    });
    ASE_OK
}

unsafe extern "system" fn drv_future(
    _this: *mut Driver,
    _selector: i32,
    _opt: *mut c_void,
) -> AsioError {
    ASE_NOT_PRESENT
}

unsafe extern "system" fn drv_output_ready(_this: *mut Driver) -> AsioError {
    // Supported and honest: the render path copies host output into the
    // endpoint immediately after bufferSwitch returns — no extra buffer is
    // held back, so hosts that schedule around outputReady (Cubase family)
    // may shave a block from their own compensation. Nothing to do here.
    ASE_OK
}

// ── class factory (static, no allocation) ─────────────────────────────────────

#[repr(C)]
struct ClassFactory {
    vtbl: *const IClassFactoryVtbl,
}

#[repr(C)]
struct IClassFactoryVtbl {
    query_interface:
        unsafe extern "system" fn(*mut ClassFactory, *const GUID, *mut *mut c_void) -> HRESULT,
    add_ref: unsafe extern "system" fn(*mut ClassFactory) -> u32,
    release: unsafe extern "system" fn(*mut ClassFactory) -> u32,
    create_instance: unsafe extern "system" fn(
        *mut ClassFactory,
        *mut c_void,
        *const GUID,
        *mut *mut c_void,
    ) -> HRESULT,
    lock_server: unsafe extern "system" fn(*mut ClassFactory, i32) -> HRESULT,
}

static FACTORY_VTBL: IClassFactoryVtbl = IClassFactoryVtbl {
    query_interface: fac_query_interface,
    add_ref: fac_add_ref,
    release: fac_release,
    create_instance: fac_create_instance,
    lock_server: fac_lock_server,
};

static FACTORY: ClassFactory = ClassFactory {
    vtbl: &FACTORY_VTBL,
};

// The factory is a static with an interior raw pointer; sharing it across
// threads is fine because it is immutable and its methods are thread-safe.
unsafe impl Sync for ClassFactory {}

unsafe extern "system" fn fac_query_interface(
    this: *mut ClassFactory,
    riid: *const GUID,
    ppv: *mut *mut c_void,
) -> HRESULT {
    if ppv.is_null() {
        return E_POINTER;
    }
    if guid_eq(&*riid, &IID_IUNKNOWN) || guid_eq(&*riid, &IID_ICLASSFACTORY) {
        *ppv = this as *mut c_void;
        S_OK
    } else {
        *ppv = std::ptr::null_mut();
        E_NOINTERFACE
    }
}

unsafe extern "system" fn fac_add_ref(_this: *mut ClassFactory) -> u32 {
    1 // static lifetime; refcounting is a no-op
}

unsafe extern "system" fn fac_release(_this: *mut ClassFactory) -> u32 {
    1
}

unsafe extern "system" fn fac_create_instance(
    _this: *mut ClassFactory,
    outer: *mut c_void,
    riid: *const GUID,
    ppv: *mut *mut c_void,
) -> HRESULT {
    if ppv.is_null() {
        return E_POINTER;
    }
    *ppv = std::ptr::null_mut();
    if !outer.is_null() {
        return CLASS_E_NOAGGREGATION;
    }
    let drv = driver_new();
    let hr = drv_query_interface(drv, riid, ppv);
    drv_release(drv); // drop the construction ref; on QI failure this frees
    hr
}

unsafe extern "system" fn fac_lock_server(_this: *mut ClassFactory, lock: i32) -> HRESULT {
    if lock != 0 {
        LOCK_COUNT.fetch_add(1, Ordering::AcqRel);
    } else {
        LOCK_COUNT.fetch_sub(1, Ordering::AcqRel);
    }
    S_OK
}

// ── DLL exports ───────────────────────────────────────────────────────────────

#[no_mangle]
pub unsafe extern "system" fn DllGetClassObject(
    rclsid: *const GUID,
    riid: *const GUID,
    ppv: *mut *mut c_void,
) -> HRESULT {
    if !guid_eq(&*rclsid, &CLSID_RUSTASIO) {
        return CLASS_E_CLASSNOTAVAILABLE;
    }
    fac_query_interface(&FACTORY as *const _ as *mut ClassFactory, riid, ppv)
}

#[no_mangle]
pub unsafe extern "system" fn DllCanUnloadNow() -> HRESULT {
    // PANEL_OPEN: the panel thread runs code in this DLL — unloading while
    // its MessageBox is up would rip the code out from under it.
    if OBJECT_COUNT.load(Ordering::Acquire) == 0
        && LOCK_COUNT.load(Ordering::Acquire) == 0
        && !PANEL_OPEN.load(Ordering::Acquire)
    {
        S_OK
    } else {
        S_FALSE
    }
}

// ── registration ──────────────────────────────────────────────────────────────

pub(crate) fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn dll_path() -> Option<String> {
    unsafe {
        let mut module: HMODULE = std::ptr::null_mut();
        if GetModuleHandleExW(
            GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS | GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT,
            dll_path as *const u16,
            &mut module,
        ) == 0
        {
            return None;
        }
        // Long-path-safe: a custom install dir can exceed MAX_PATH, and a
        // truncated path registered as InProcServer32 would silently point
        // COM at a file that doesn't exist.
        let mut buf = vec![0u16; 32_768];
        let n = GetModuleFileNameW(module, buf.as_mut_ptr(), buf.len() as u32);
        if n == 0 || n as usize >= buf.len() {
            return None;
        }
        Some(String::from_utf16_lossy(&buf[..n as usize]))
    }
}

/// Win32 status → HRESULT, the `HRESULT_FROM_WIN32` mapping. `ERROR_ACCESS_DENIED`
/// (5) becomes 0x80070005, which regsvr32 prints as "Access is denied" — the
/// answer callers actually need instead of a blanket E_FAIL.
fn hresult_from_win32(err: WIN32_ERROR) -> HRESULT {
    if err == ERROR_SUCCESS {
        S_OK
    } else {
        (0x8007_0000 | (err & 0x0000_FFFF)) as i32
    }
}

/// Creates `root\subkey` (non-volatile) and writes one REG_SZ value — the
/// default value when `value_name` is `None`. Returns the Win32 status of the
/// first failing call, or `ERROR_SUCCESS`.
unsafe fn set_reg_value(
    root: HKEY,
    subkey: &str,
    value_name: Option<&str>,
    data: &str,
) -> WIN32_ERROR {
    let mut key: HKEY = std::ptr::null_mut();
    let st = RegCreateKeyExW(
        root,
        wide(subkey).as_ptr(),
        0,
        std::ptr::null(),
        REG_OPTION_NON_VOLATILE,
        KEY_WRITE,
        std::ptr::null(),
        &mut key,
        std::ptr::null_mut(),
    );
    if st != ERROR_SUCCESS {
        return st;
    }
    let name = value_name.map(wide);
    let data_w = wide(data);
    let st = RegSetValueExW(
        key,
        name.as_ref().map_or(std::ptr::null(), |n| n.as_ptr()),
        0,
        REG_SZ,
        data_w.as_ptr() as *const u8,
        (data_w.len() * 2) as u32,
    );
    RegCloseKey(key);
    st
}

#[no_mangle]
pub unsafe extern "system" fn DllRegisterServer() -> HRESULT {
    // A missing module path is a distinct failure from a denied registry write —
    // don't let it masquerade as "not elevated".
    let Some(path) = dll_path() else {
        return E_UNEXPECTED;
    };

    // COM hive: how the loader finds the DLL from the CLSID. Written to
    // HKLM\SOFTWARE\Classes explicitly rather than through the HKCR merged
    // view, which redirects to the per-user hive whenever that user already
    // has the key — a machine-wide driver must never land per-user.
    let clsid_key = format!("SOFTWARE\\Classes\\CLSID\\{CLSID_STR}");
    let inproc_key = format!("SOFTWARE\\Classes\\CLSID\\{CLSID_STR}\\InProcServer32");
    // ASIO hive: how hosts discover the driver exists.
    let asio_key = format!("SOFTWARE\\ASIO\\{DRIVER_NAME}");

    // Sequential so we return the *first* failure (usually ERROR_ACCESS_DENIED
    // on the first HKLM write when regsvr32 wasn't elevated).
    let steps: [(HKEY, &str, Option<&str>, &str); 5] = [
        (HKEY_LOCAL_MACHINE, &clsid_key, None, DRIVER_NAME),
        (HKEY_LOCAL_MACHINE, &inproc_key, None, &path),
        (
            HKEY_LOCAL_MACHINE,
            &inproc_key,
            Some("ThreadingModel"),
            "Both",
        ),
        (HKEY_LOCAL_MACHINE, &asio_key, Some("CLSID"), CLSID_STR),
        (
            HKEY_LOCAL_MACHINE,
            &asio_key,
            Some("Description"),
            DRIVER_NAME,
        ),
    ];
    for (root, key, name, data) in steps {
        let st = set_reg_value(root, key, name, data);
        if st != ERROR_SUCCESS {
            return hresult_from_win32(st);
        }
    }
    S_OK
}

#[no_mangle]
pub unsafe extern "system" fn DllUnregisterServer() -> HRESULT {
    let clsid_key = wide(&format!("SOFTWARE\\Classes\\CLSID\\{CLSID_STR}"));
    let asio_key = wide(&format!("SOFTWARE\\ASIO\\{DRIVER_NAME}"));
    // Already-absent is a success for unregister — running it twice must not error.
    let norm = |st: WIN32_ERROR| {
        if st == ERROR_SUCCESS || st == ERROR_FILE_NOT_FOUND {
            ERROR_SUCCESS
        } else {
            st
        }
    };
    let a = norm(RegDeleteTreeW(HKEY_LOCAL_MACHINE, clsid_key.as_ptr()));
    let b = norm(RegDeleteTreeW(HKEY_LOCAL_MACHINE, asio_key.as_ptr()));
    hresult_from_win32(if a != ERROR_SUCCESS { a } else { b })
}
