// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 ThinkInSound

//! Minimal hand-rolled WASAPI layer: shared (IAudioClient3) and exclusive
//! (IAudioClient) modes, event-driven, zero intermediate buffering.
//!
//! windows-sys deliberately ships no COM interface vtables, so the four
//! interfaces used here are declared manually — same discipline as the
//! IASIO vtable in lib.rs: slot order is ABI, do not touch.

#![allow(non_snake_case)]

use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;

use windows_sys::core::GUID;
use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, WAIT_OBJECT_0, WAIT_TIMEOUT};
use windows_sys::Win32::System::Com::{
    CoCreateInstance, CoIncrementMTAUsage, CoInitializeEx, CoTaskMemFree, CoUninitialize,
    COINIT_MULTITHREADED, CO_MTA_USAGE_COOKIE,
};
use windows_sys::Win32::System::LibraryLoader::{
    GetModuleHandleExW, GetProcAddress, LoadLibraryW, GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS,
    GET_MODULE_HANDLE_EX_FLAG_PIN,
};
use windows_sys::Win32::System::Performance::{QueryPerformanceCounter, QueryPerformanceFrequency};
use windows_sys::Win32::System::Threading::{
    CreateEventW, CreateWaitableTimerExW, GetCurrentThread, SetEvent, SetThreadPriority,
    SetWaitableTimer, WaitForSingleObject, THREAD_PRIORITY_TIME_CRITICAL,
};

/// Self-pacing for timer-driven exclusive streams: block until the queued
/// audio has drained back to the fill floor. High-resolution waitable timer
/// (0.5 ms, Windows 10 1803+); the plain timer below that.
struct Pacer(HANDLE);

impl Pacer {
    fn new() -> Self {
        unsafe {
            const CREATE_WAITABLE_TIMER_HIGH_RESOLUTION: u32 = 0x2;
            const TIMER_ALL_ACCESS: u32 = 0x1F0003;
            let mut h = CreateWaitableTimerExW(
                std::ptr::null(),
                std::ptr::null(),
                CREATE_WAITABLE_TIMER_HIGH_RESOLUTION,
                TIMER_ALL_ACCESS,
            );
            if h.is_null() {
                h = CreateWaitableTimerExW(std::ptr::null(), std::ptr::null(), 0, TIMER_ALL_ACCESS);
            }
            Pacer(h)
        }
    }

    /// Block for `frames` worth of time at `rate`, never longer than `cap_ms`.
    /// Block until the QPC-nanosecond deadline (no-op if already past),
    /// never longer than `cap_ms`.
    unsafe fn wait_until(&self, deadline_ns: u64, cap_ms: u32) {
        let now = qpc_nanos();
        if deadline_ns <= now {
            return;
        }
        let ns100 = ((deadline_ns - now) / 100).max(1);
        if self.0.is_null() {
            let us = (ns100 / 10).min(cap_ms as u64 * 1000);
            std::thread::sleep(std::time::Duration::from_micros(us));
            return;
        }
        let due = -(ns100 as i64);
        SetWaitableTimer(self.0, &due, 0, None, std::ptr::null(), 0);
        WaitForSingleObject(self.0, cap_ms);
    }
}

impl Drop for Pacer {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe { CloseHandle(self.0) };
        }
    }
}

/// Monotonic nanoseconds for ASIO timestamps — hosts feed these to their
/// clock PLL, so they must be real time, not derived from sample counts.
pub fn qpc_nanos() -> u64 {
    unsafe {
        let (mut freq, mut count) = (0i64, 0i64);
        QueryPerformanceFrequency(&mut freq);
        QueryPerformanceCounter(&mut count);
        if freq <= 0 {
            return 0;
        }
        ((count as u128 * 1_000_000_000) / freq as u128) as u64
    }
}

type HRESULT = i32;

const CLSID_MM_DEVICE_ENUMERATOR: GUID = GUID {
    data1: 0xBCDE0395,
    data2: 0xE52F,
    data3: 0x467C,
    data4: [0x8E, 0x3D, 0xC4, 0x57, 0x92, 0x91, 0x69, 0x2E],
};
const IID_IMM_DEVICE_ENUMERATOR: GUID = GUID {
    data1: 0xA95664D2,
    data2: 0x9614,
    data3: 0x4F35,
    data4: [0xA7, 0x46, 0xDE, 0x8D, 0xB6, 0x36, 0x17, 0xE6],
};
const IID_IAUDIO_CLIENT3: GUID = GUID {
    data1: 0x7ED4EE07,
    data2: 0x8E67,
    data3: 0x4CD4,
    data4: [0x8C, 0x1A, 0x2B, 0x7A, 0x59, 0x87, 0xAD, 0x42],
};
const IID_IAUDIO_RENDER_CLIENT: GUID = GUID {
    data1: 0xF294ACFC,
    data2: 0x3146,
    data3: 0x4483,
    data4: [0xA7, 0xBF, 0xAD, 0xDC, 0xA7, 0xC2, 0x60, 0xE2],
};
const IID_IAUDIO_CAPTURE_CLIENT: GUID = GUID {
    data1: 0xC8ADBD64,
    data2: 0xE71E,
    data3: 0x48A0,
    data4: [0xA4, 0xDE, 0x18, 0x5C, 0x39, 0x5C, 0xD3, 0x17],
};
const IID_IUNKNOWN: GUID = GUID {
    data1: 0x00000000,
    data2: 0x0000,
    data3: 0x0000,
    data4: [0xC0, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x46],
};
const IID_IMM_NOTIFICATION_CLIENT: GUID = GUID {
    data1: 0x7991EEC9,
    data2: 0x7E89,
    data3: 0x4D85,
    data4: [0x83, 0x90, 0x6C, 0x70, 0x3C, 0xEC, 0x60, 0xC0],
};
const KSDATAFORMAT_SUBTYPE_IEEE_FLOAT: GUID = GUID {
    data1: 0x00000003,
    data2: 0x0000,
    data3: 0x0010,
    data4: [0x80, 0x00, 0x00, 0xAA, 0x00, 0x38, 0x9B, 0x71],
};
const KSDATAFORMAT_SUBTYPE_PCM: GUID = GUID {
    data1: 0x00000001,
    data2: 0x0000,
    data3: 0x0010,
    data4: [0x80, 0x00, 0x00, 0xAA, 0x00, 0x38, 0x9B, 0x71],
};

const E_DRIVER: HRESULT = 0x80004005u32 as i32; // generic failure marker
const E_POINTER: HRESULT = 0x80004003u32 as i32;
const E_NOINTERFACE: HRESULT = 0x80004002u32 as i32;
const E_INVALIDARG: HRESULT = 0x80070057u32 as i32;
const CLSCTX_ALL: u32 = 0x17;
const E_RENDER: i32 = 0; // eRender
const E_CAPTURE: i32 = 1; // eCapture
const E_CONSOLE: i32 = 0; // eConsole role
const AUDCLNT_SHAREMODE_SHARED: i32 = 0;
const AUDCLNT_SHAREMODE_EXCLUSIVE: i32 = 1;
const AUDCLNT_STREAMFLAGS_EVENTCALLBACK: u32 = 0x0004_0000;
const AUDCLNT_E_BUFFER_SIZE_NOT_ALIGNED: HRESULT = 0x88890019u32 as i32;
const WAVE_FORMAT_IEEE_FLOAT: u16 = 3;
const WAVE_FORMAT_EXTENSIBLE: u16 = 0xFFFE;

pub const MODE_SHARED: u8 = 0;
pub const MODE_EXCLUSIVE: u8 = 1;
pub const MODE_AUTO: u8 = 2;

/// On-device sample layout the stream was opened with. The ASIO side is
/// always Float32; the render loop converts on the way out.
#[derive(Clone, Copy, PartialEq)]
pub enum SampleFmt {
    F32,
    I24In32, // 24 valid bits, 32-bit container, left-justified
    I16,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct WaveFormatEx {
    format_tag: u16,
    channels: u16,
    samples_per_sec: u32,
    avg_bytes_per_sec: u32,
    block_align: u16,
    bits_per_sample: u16,
    cb_size: u16,
    // WAVEFORMATEXTENSIBLE tail (valid when format_tag == EXTENSIBLE)
    samples: u16,
    channel_mask: u32,
    sub_format: GUID,
}

fn make_format(rate: u32, fmt: SampleFmt) -> WaveFormatEx {
    let (bits, valid, sub) = match fmt {
        SampleFmt::F32 => (32u16, 32u16, KSDATAFORMAT_SUBTYPE_IEEE_FLOAT),
        SampleFmt::I24In32 => (32, 24, KSDATAFORMAT_SUBTYPE_PCM),
        SampleFmt::I16 => (16, 16, KSDATAFORMAT_SUBTYPE_PCM),
    };
    let channels = 2u16;
    let block_align = channels * bits / 8;
    WaveFormatEx {
        format_tag: WAVE_FORMAT_EXTENSIBLE,
        channels,
        samples_per_sec: rate,
        avg_bytes_per_sec: rate * block_align as u32,
        block_align,
        bits_per_sample: bits,
        cb_size: 22,
        samples: valid,
        channel_mask: 0x3, // front left | front right
        sub_format: sub,
    }
}

// ── interface vtables (slot order is ABI) ─────────────────────────────────────

#[repr(C)]
struct ComObj {
    vtbl: *const c_void,
}

macro_rules! com_call {
    ($obj:expr, $vtbl_ty:ty, $method:ident $(, $arg:expr)*) => {{
        let vtbl = (*($obj as *mut ComObj)).vtbl as *const $vtbl_ty;
        ((*vtbl).$method)($obj as *mut c_void $(, $arg)*)
    }};
}

type Unused = unsafe extern "system" fn(*mut c_void) -> HRESULT;

#[repr(C)]
struct IUnknownPrefix {
    QueryInterface:
        unsafe extern "system" fn(*mut c_void, *const GUID, *mut *mut c_void) -> HRESULT,
    AddRef: unsafe extern "system" fn(*mut c_void) -> u32,
    Release: unsafe extern "system" fn(*mut c_void) -> u32,
}

#[repr(C)]
struct IMMDeviceEnumeratorVtbl {
    iunk: IUnknownPrefix,
    EnumAudioEndpoints:
        unsafe extern "system" fn(*mut c_void, i32, u32, *mut *mut c_void) -> HRESULT,
    GetDefaultAudioEndpoint:
        unsafe extern "system" fn(*mut c_void, i32, i32, *mut *mut c_void) -> HRESULT,
    GetDevice: unsafe extern "system" fn(*mut c_void, *const u16, *mut *mut c_void) -> HRESULT,
    RegisterEndpointNotificationCallback:
        unsafe extern "system" fn(*mut c_void, *mut c_void) -> HRESULT,
    UnregisterEndpointNotificationCallback:
        unsafe extern "system" fn(*mut c_void, *mut c_void) -> HRESULT,
}

#[repr(C)]
struct IMMDeviceCollectionVtbl {
    iunk: IUnknownPrefix,
    GetCount: unsafe extern "system" fn(*mut c_void, *mut u32) -> HRESULT,
    Item: unsafe extern "system" fn(*mut c_void, u32, *mut *mut c_void) -> HRESULT,
}

const DEVICE_STATE_ACTIVE: u32 = 1;

#[repr(C)]
struct IMMDeviceVtbl {
    iunk: IUnknownPrefix,
    Activate: unsafe extern "system" fn(
        *mut c_void,
        *const GUID,
        u32,
        *mut c_void,
        *mut *mut c_void,
    ) -> HRESULT,
    OpenPropertyStore: unsafe extern "system" fn(*mut c_void, u32, *mut *mut c_void) -> HRESULT,
    // remaining slots unused
}

#[repr(C)]
struct PropertyKey {
    fmtid: GUID,
    pid: u32,
}

/// PROPVARIANT, truncated to what VT_LPWSTR needs (16-byte data payload).
#[repr(C)]
struct PropVariant {
    vt: u16,
    r1: u16,
    r2: u16,
    r3: u16,
    data: [u64; 2],
}
const VT_LPWSTR: u16 = 31;

const PKEY_DEVICE_FRIENDLY_NAME: PropertyKey = PropertyKey {
    fmtid: GUID {
        data1: 0xA45C254E,
        data2: 0xDF1C,
        data3: 0x4EFD,
        data4: [0x80, 0x20, 0x67, 0xD1, 0x46, 0xA8, 0x50, 0xE0],
    },
    pid: 14,
};

#[repr(C)]
struct IPropertyStoreVtbl {
    iunk: IUnknownPrefix,
    GetCount: unsafe extern "system" fn(*mut c_void, *mut u32) -> HRESULT,
    GetAt: unsafe extern "system" fn(*mut c_void, u32, *mut PropertyKey) -> HRESULT,
    GetValue:
        unsafe extern "system" fn(*mut c_void, *const PropertyKey, *mut PropVariant) -> HRESULT,
    // SetValue/Commit unused
}

// ── default-device-changed notification ───────────────────────────────────────
//
// Windows calls into these, we never call through them — so unlike every
// other vtable in this file, this one does the real work rather than getting
// com_call!'d. Registered once for the DLL's lifetime (see
// ensure_default_device_notifications); engines wire/unwire themselves via
// set_reset_notifier so a callback landing with no live engine is a silent
// no-op instead of a stale fn pointer call.

#[repr(C)]
struct IMMNotificationClientVtbl {
    iunk: IUnknownPrefix,
    OnDeviceStateChanged: unsafe extern "system" fn(*mut c_void, *const u16, u32) -> HRESULT,
    OnDeviceAdded: unsafe extern "system" fn(*mut c_void, *const u16) -> HRESULT,
    OnDeviceRemoved: unsafe extern "system" fn(*mut c_void, *const u16) -> HRESULT,
    OnDefaultDeviceChanged: unsafe extern "system" fn(*mut c_void, i32, i32, *const u16) -> HRESULT,
    OnPropertyValueChanged:
        unsafe extern "system" fn(*mut c_void, *const u16, PropertyKey) -> HRESULT,
}

/// Raw `asio_message` fn pointer of the currently-live engine, or 0 when no
/// engine is running. Set by set_reset_notifier/clear_reset_notifier, read
/// by the notification callback — the only channel between a COM callback
/// thread we don't own and the engine's own asio_message pointer.
static NOTIFY_ASIO_MESSAGE: AtomicUsize = AtomicUsize::new(0);
/// True when the live engine is following "Windows default" rather than a
/// pinned device substring — only then does a default-device change mean
/// anything to us.
static NOTIFY_TRACK_DEFAULT: AtomicBool = AtomicBool::new(false);
static NOTIFY_REGISTERED: AtomicBool = AtomicBool::new(false);

/// Give the notification callback the live engine's asio_message pointer
/// (as a raw usize — it's only ever transmuted back to the exact fn type it
/// came from) and whether this engine is tracking the Windows default.
/// Called from createBuffers, same place the config watcher starts.
pub fn set_reset_notifier(asio_message: usize, track_default: bool) {
    NOTIFY_TRACK_DEFAULT.store(track_default, Ordering::Release);
    NOTIFY_ASIO_MESSAGE.store(asio_message, Ordering::Release);
}

/// Disarm the notifier. Called from stop()/disposeBuffers() and Engine::drop
/// so a callback arriving after teardown never calls into a dead host
/// pointer — same caution as every other asio_message call site here.
pub fn clear_reset_notifier() {
    NOTIFY_ASIO_MESSAGE.store(0, Ordering::Release);
}

unsafe extern "system" fn notify_query_interface(
    this: *mut c_void,
    riid: *const GUID,
    ppv: *mut *mut c_void,
) -> HRESULT {
    if ppv.is_null() {
        return E_POINTER;
    }
    if crate::guid_eq(&*riid, &IID_IUNKNOWN) || crate::guid_eq(&*riid, &IID_IMM_NOTIFICATION_CLIENT)
    {
        *ppv = this;
        0
    } else {
        *ppv = std::ptr::null_mut();
        E_NOINTERFACE
    }
}

// Static object, never destroyed — AddRef/Release are no-ops by design.
unsafe extern "system" fn notify_add_ref(_this: *mut c_void) -> u32 {
    1
}
unsafe extern "system" fn notify_release(_this: *mut c_void) -> u32 {
    1
}
unsafe extern "system" fn notify_on_device_state_changed(
    _this: *mut c_void,
    _id: *const u16,
    _state: u32,
) -> HRESULT {
    0
}
unsafe extern "system" fn notify_on_device_added(_this: *mut c_void, _id: *const u16) -> HRESULT {
    0
}
unsafe extern "system" fn notify_on_device_removed(_this: *mut c_void, _id: *const u16) -> HRESULT {
    0
}
unsafe extern "system" fn notify_on_property_value_changed(
    _this: *mut c_void,
    _id: *const u16,
    _key: PropertyKey,
) -> HRESULT {
    0
}

/// The one callback that matters: Windows' default render endpoint changed
/// while we're following it. Fire the same kAsioResetRequest the render
/// thread uses on device loss, so the host reopens us bound to the new
/// default instead of the stream silently staying on the old device.
unsafe extern "system" fn notify_on_default_device_changed(
    _this: *mut c_void,
    flow: i32,
    role: i32,
    _default_device_id: *const u16,
) -> HRESULT {
    // Windows fires once per role. We follow eConsole only — a user changing
    // just their communications default (headset for calls) must not reset
    // the DAW's stream.
    if flow == E_RENDER && role == E_CONSOLE && NOTIFY_TRACK_DEFAULT.load(Ordering::Acquire) {
        let ptr = NOTIFY_ASIO_MESSAGE.swap(0, Ordering::AcqRel);
        if ptr != 0 {
            let msg: unsafe extern "system" fn(i32, i32, *mut c_void, *mut f64) -> i32 =
                std::mem::transmute(ptr);
            msg(
                K_ASIO_RESET_REQUEST,
                0,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            );
        }
    }
    0
}

static NOTIFY_VTBL: IMMNotificationClientVtbl = IMMNotificationClientVtbl {
    iunk: IUnknownPrefix {
        QueryInterface: notify_query_interface,
        AddRef: notify_add_ref,
        Release: notify_release,
    },
    OnDeviceStateChanged: notify_on_device_state_changed,
    OnDeviceAdded: notify_on_device_added,
    OnDeviceRemoved: notify_on_device_removed,
    OnDefaultDeviceChanged: notify_on_default_device_changed,
    OnPropertyValueChanged: notify_on_property_value_changed,
};
// ComObj's raw vtable pointer isn't Sync by default; this one is genuinely
// immutable (fn pointers only) and never mutated after construction.
struct SyncComObj(ComObj);
unsafe impl Sync for SyncComObj {}
static NOTIFY_OBJ: SyncComObj = SyncComObj(ComObj {
    vtbl: &NOTIFY_VTBL as *const IMMNotificationClientVtbl as *const c_void,
});

/// Registers NOTIFY_OBJ for default-device-changed events, once for the
/// DLL's lifetime. Idempotent; safe to call from every createBuffers.
pub fn ensure_default_device_notifications() {
    if NOTIFY_REGISTERED.swap(true, Ordering::AcqRel) {
        return;
    }
    unsafe {
        let hr = CoInitializeEx(std::ptr::null(), COINIT_MULTITHREADED as u32);
        let owns_com = hr == 0;
        if let Ok(enumerator) = make_enumerator() {
            let hr = com_call!(
                enumerator,
                IMMDeviceEnumeratorVtbl,
                RegisterEndpointNotificationCallback,
                &NOTIFY_OBJ.0 as *const ComObj as *mut c_void
            );
            if hr >= 0 {
                // Windows now holds a pointer into this DLL's code. A host
                // that unloads us (CoFreeUnusedLibraries, or FreeLibrary
                // after switching drivers) would get the next callback
                // delivered into unmapped memory — pin the module for the
                // process lifetime. Same reason the MTA must outlive our
                // CoUninitialize below when the host thread had no COM.
                let mut module: windows_sys::Win32::Foundation::HMODULE = std::ptr::null_mut();
                GetModuleHandleExW(
                    GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS | GET_MODULE_HANDLE_EX_FLAG_PIN,
                    ensure_default_device_notifications as *const u16,
                    &mut module,
                );
                let mut cookie: CO_MTA_USAGE_COOKIE = std::ptr::null_mut();
                CoIncrementMTAUsage(&mut cookie);
            } else {
                release(enumerator);
                NOTIFY_REGISTERED.store(false, Ordering::Release);
            }
            // On success the enumerator is deliberately not released: it must
            // outlive the registration, which lives for the process.
        } else {
            NOTIFY_REGISTERED.store(false, Ordering::Release); // let a later call retry
        }
        if owns_com {
            CoUninitialize();
        }
    }
}

#[repr(C)]
struct IAudioClient3Vtbl {
    iunk: IUnknownPrefix,
    Initialize: unsafe extern "system" fn(
        *mut c_void,
        i32,
        u32,
        i64,
        i64,
        *const WaveFormatEx,
        *const GUID,
    ) -> HRESULT,
    GetBufferSize: unsafe extern "system" fn(*mut c_void, *mut u32) -> HRESULT,
    GetStreamLatency: Unused,
    GetCurrentPadding: unsafe extern "system" fn(*mut c_void, *mut u32) -> HRESULT,
    IsFormatSupported: unsafe extern "system" fn(
        *mut c_void,
        i32,
        *const WaveFormatEx,
        *mut *mut WaveFormatEx,
    ) -> HRESULT,
    GetMixFormat: unsafe extern "system" fn(*mut c_void, *mut *mut WaveFormatEx) -> HRESULT,
    GetDevicePeriod: unsafe extern "system" fn(*mut c_void, *mut i64, *mut i64) -> HRESULT,
    Start: unsafe extern "system" fn(*mut c_void) -> HRESULT,
    Stop: unsafe extern "system" fn(*mut c_void) -> HRESULT,
    Reset: Unused,
    SetEventHandle: unsafe extern "system" fn(*mut c_void, HANDLE) -> HRESULT,
    GetService: unsafe extern "system" fn(*mut c_void, *const GUID, *mut *mut c_void) -> HRESULT,
    IsOffloadCapable: Unused,
    SetClientProperties: Unused,
    GetBufferSizeLimits: Unused,
    GetSharedModeEnginePeriod: unsafe extern "system" fn(
        *mut c_void,
        *const WaveFormatEx,
        *mut u32,
        *mut u32,
        *mut u32,
        *mut u32,
    ) -> HRESULT,
    GetCurrentSharedModeEnginePeriod: Unused,
    InitializeSharedAudioStream: unsafe extern "system" fn(
        *mut c_void,
        u32,
        u32,
        *const WaveFormatEx,
        *const GUID,
    ) -> HRESULT,
}

#[repr(C)]
struct IAudioRenderClientVtbl {
    iunk: IUnknownPrefix,
    GetBuffer: unsafe extern "system" fn(*mut c_void, u32, *mut *mut u8) -> HRESULT,
    ReleaseBuffer: unsafe extern "system" fn(*mut c_void, u32, u32) -> HRESULT,
}

#[repr(C)]
struct IAudioCaptureClientVtbl {
    iunk: IUnknownPrefix,
    GetBuffer: unsafe extern "system" fn(
        *mut c_void,
        *mut *mut u8,
        *mut u32,
        *mut u32,
        *mut u64,
        *mut u64,
    ) -> HRESULT,
    ReleaseBuffer: unsafe extern "system" fn(*mut c_void, u32) -> HRESULT,
    GetNextPacketSize: unsafe extern "system" fn(*mut c_void, *mut u32) -> HRESULT,
}

unsafe fn release(obj: *mut c_void) {
    if !obj.is_null() {
        let vtbl = (*(obj as *mut ComObj)).vtbl as *const IUnknownPrefix;
        ((*vtbl).Release)(obj);
    }
}

// ── device setup ──────────────────────────────────────────────────────────────

struct Session {
    client: *mut c_void,
    render: *mut c_void,
    /// null when `timer_driven`
    event: HANDLE,
    /// frames per GetBuffer/ReleaseBuffer cycle (== ASIO buffer size)
    frames: u32,
    /// endpoint buffer total, for padding math (== frames in event-driven
    /// exclusive; the fill target we keep queued in timer-driven exclusive)
    total_frames: u32,
    channels: u16,
    rate: u32,
    fmt: SampleFmt,
    mode: u8,
    /// Exclusive without events: the device refused event-driven mode (MOTU
    /// M-series answer E_INVALIDARG at every period), so the render loop
    /// paces itself by GetCurrentPadding — which IS valid in this mode.
    timer_driven: bool,
    /// The endpoint's real buffer (frames) — what GetBuffer can actually
    /// accept. Timer-driven streams keep `total_frames` queued but may top up
    /// past it by a fraction of a period, never past this.
    capacity: u32,
}

impl Drop for Session {
    fn drop(&mut self) {
        unsafe {
            release(self.render);
            release(self.client);
            if !self.event.is_null() {
                CloseHandle(self.event);
            }
        }
    }
}

unsafe fn make_enumerator() -> Result<*mut c_void, HRESULT> {
    let mut enumerator: *mut c_void = std::ptr::null_mut();
    let hr = CoCreateInstance(
        &CLSID_MM_DEVICE_ENUMERATOR,
        std::ptr::null_mut(),
        CLSCTX_ALL,
        &IID_IMM_DEVICE_ENUMERATOR,
        &mut enumerator,
    );
    if hr < 0 {
        Err(hr)
    } else {
        Ok(enumerator)
    }
}

unsafe fn default_render_device() -> Result<*mut c_void, HRESULT> {
    let enumerator = make_enumerator()?;
    let mut device: *mut c_void = std::ptr::null_mut();
    let hr = com_call!(
        enumerator,
        IMMDeviceEnumeratorVtbl,
        GetDefaultAudioEndpoint,
        E_RENDER,
        E_CONSOLE,
        &mut device
    );
    release(enumerator);
    if hr < 0 {
        Err(hr)
    } else {
        Ok(device)
    }
}

/// User device choice (`device = "<substring>"` in the config): matched
/// case-insensitively against endpoint friendly names. Empty = follow the
/// Windows default output.
static DEVICE_FILTER: std::sync::Mutex<String> = std::sync::Mutex::new(String::new());

pub fn set_device_filter(filter: &str) {
    if let Ok(mut f) = DEVICE_FILTER.lock() {
        *f = filter.to_string();
    }
}

/// Fold a friendly name: lowercase with "N- " counters stripped. LAST-RESORT
/// tier only — "(2- Model 12)" can be a genuinely distinct endpoint of the
/// same device (Tascam Model 12: main outs vs Bluetooth 9/10), so folding
/// must never override an exact or substring match. Tiering learned the hard
/// way, 2026-07-16: fold-first bound the Bluetooth pair no matter which
/// endpoint the user picked.
pub fn fold_device_name(name: &str) -> String {
    let lower = name.to_lowercase();
    let mut out = String::with_capacity(lower.len());
    let chars: Vec<char> = lower.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        // skip a "N- " run (digits, dash, space)
        if chars[i].is_ascii_digit() {
            let mut j = i;
            while j < chars.len() && chars[j].is_ascii_digit() {
                j += 1;
            }
            if j + 1 < chars.len() && chars[j] == '-' && chars[j + 1] == ' ' {
                i = j + 2;
                continue;
            }
        }
        out.push(chars[i]);
        i += 1;
    }
    out
}

/// Match quality of `name` against the user's filter: exact beats substring
/// beats folded; 0 = no match. Shared by the device pickers and the panel's
/// preselect so they can never disagree.
pub fn match_score(name: &str, filter: &str) -> u8 {
    let raw = filter.to_lowercase();
    let ln = name.to_lowercase();
    if ln == raw {
        3
    } else if ln.contains(&raw) {
        2
    } else if fold_device_name(name).contains(&fold_device_name(filter)) {
        1
    } else {
        0
    }
}

/// Index of the best-matching endpoint in a collection (highest score wins,
/// first wins ties). None = nothing matched at all.
unsafe fn best_match_index(coll: *mut c_void, count: u32, filter: &str) -> Option<u32> {
    let mut best: Option<(u8, u32)> = None;
    for i in 0..count {
        let mut dev: *mut c_void = std::ptr::null_mut();
        if com_call!(coll, IMMDeviceCollectionVtbl, Item, i, &mut dev) < 0 {
            continue;
        }
        let name = device_friendly_name(dev);
        release(dev);
        let Some(name) = name else { continue };
        let score = match_score(&name, filter);
        if score > 0 && best.is_none_or(|(bs, _)| score > bs) {
            best = Some((score, i));
        }
    }
    best.map(|(_, i)| i)
}

/// The render endpoint streams open on: the first ACTIVE endpoint whose name
/// contains the configured filter, or the Windows default when the filter is
/// empty or matches nothing (the panel shows what actually bound).
unsafe fn selected_render_device() -> Result<*mut c_void, HRESULT> {
    let filter = DEVICE_FILTER.lock().map(|s| s.clone()).unwrap_or_default();
    if filter.is_empty() {
        return default_render_device();
    }
    let enumerator = make_enumerator()?;
    let mut coll: *mut c_void = std::ptr::null_mut();
    let hr = com_call!(
        enumerator,
        IMMDeviceEnumeratorVtbl,
        EnumAudioEndpoints,
        E_RENDER,
        DEVICE_STATE_ACTIVE,
        &mut coll
    );
    release(enumerator);
    if hr < 0 {
        return default_render_device();
    }
    let mut count = 0u32;
    com_call!(coll, IMMDeviceCollectionVtbl, GetCount, &mut count);
    if let Some(i) = best_match_index(coll, count, &filter) {
        let mut dev: *mut c_void = std::ptr::null_mut();
        if com_call!(coll, IMMDeviceCollectionVtbl, Item, i, &mut dev) >= 0 {
            release(coll);
            return Ok(dev);
        }
    }
    release(coll);
    default_render_device()
}

/// Friendly names of all active endpoints of one flow — panel display, so
/// the user can see what strings the device config keys can match.
unsafe fn endpoint_names(flow: i32) -> Vec<String> {
    let hr = CoInitializeEx(std::ptr::null(), COINIT_MULTITHREADED as u32);
    let owns_com = hr == 0;
    let mut names = Vec::new();
    if let Ok(enumerator) = make_enumerator() {
        let mut coll: *mut c_void = std::ptr::null_mut();
        let hr = com_call!(
            enumerator,
            IMMDeviceEnumeratorVtbl,
            EnumAudioEndpoints,
            flow,
            DEVICE_STATE_ACTIVE,
            &mut coll
        );
        release(enumerator);
        if hr >= 0 {
            let mut count = 0u32;
            com_call!(coll, IMMDeviceCollectionVtbl, GetCount, &mut count);
            for i in 0..count {
                let mut dev: *mut c_void = std::ptr::null_mut();
                if com_call!(coll, IMMDeviceCollectionVtbl, Item, i, &mut dev) >= 0 {
                    if let Some(n) = device_friendly_name(dev) {
                        names.push(n);
                    }
                    release(dev);
                }
            }
            release(coll);
        }
    }
    if owns_com {
        CoUninitialize();
    }
    names
}

pub fn render_device_names() -> Vec<String> {
    unsafe { endpoint_names(E_RENDER) }
}

unsafe fn activate_client(device: *mut c_void) -> Result<*mut c_void, HRESULT> {
    let mut client: *mut c_void = std::ptr::null_mut();
    let hr = com_call!(
        device,
        IMMDeviceVtbl,
        Activate,
        &IID_IAUDIO_CLIENT3,
        CLSCTX_ALL,
        std::ptr::null_mut(),
        &mut client
    );
    if hr < 0 {
        Err(hr)
    } else {
        Ok(client)
    }
}

/// Attach event + render client and read the endpoint buffer size —
/// common tail for both modes.
unsafe fn finish_session(
    client: *mut c_void,
    frames_hint: Option<u32>,
    channels: u16,
    rate: u32,
    fmt: SampleFmt,
    mode: u8,
    timer_target: Option<u32>,
) -> Result<Session, HRESULT> {
    let timer_driven = timer_target.is_some();
    let event = if timer_driven {
        std::ptr::null_mut()
    } else {
        let event = CreateEventW(std::ptr::null(), 0, 0, std::ptr::null());
        if event.is_null() {
            release(client);
            return Err(E_DRIVER);
        }
        let hr = com_call!(client, IAudioClient3Vtbl, SetEventHandle, event);
        if hr < 0 {
            CloseHandle(event);
            release(client);
            return Err(hr);
        }
        event
    };
    let mut total = 0u32;
    let hr = com_call!(client, IAudioClient3Vtbl, GetBufferSize, &mut total);
    if hr < 0 {
        if !event.is_null() {
            CloseHandle(event);
        }
        release(client);
        return Err(hr);
    }
    // Timer-driven: the driver's buffer is just capacity (MOTU reports
    // 65536 frames); what we keep queued is the latency, so that is `total`.
    let capacity = total;
    let total = match timer_target {
        Some(t) => t.min(total),
        None => total,
    };
    let mut render: *mut c_void = std::ptr::null_mut();
    let hr = com_call!(
        client,
        IAudioClient3Vtbl,
        GetService,
        &IID_IAUDIO_RENDER_CLIENT,
        &mut render
    );
    if hr < 0 {
        if !event.is_null() {
            CloseHandle(event);
        }
        release(client);
        return Err(hr);
    }
    Ok(Session {
        client,
        render,
        event,
        frames: frames_hint.unwrap_or(total),
        total_frames: total,
        channels,
        rate,
        fmt,
        mode,
        timer_driven,
        capacity,
    })
}

/// Shared mode at the IAudioClient3 engine period (pinned when legal).
unsafe fn open_shared(
    want_period: Option<u32>,
    want_rate: Option<u32>,
) -> Result<Session, HRESULT> {
    let device = selected_render_device()?;
    let client = activate_client(device);
    release(device);
    let client = client?;

    let mut fmt: *mut WaveFormatEx = std::ptr::null_mut();
    let hr = com_call!(client, IAudioClient3Vtbl, GetMixFormat, &mut fmt);
    if hr < 0 {
        release(client);
        return Err(hr);
    }
    let f = &*fmt;
    // Shared adopts the engine mix format wholesale — a different requested
    // rate is only reachable through the exclusive tier.
    if want_rate.is_some_and(|r| r != f.samples_per_sec) {
        CoTaskMemFree(fmt as *const c_void);
        release(client);
        return Err(E_DRIVER);
    }
    let is_float = f.format_tag == WAVE_FORMAT_IEEE_FLOAT
        || (f.format_tag == WAVE_FORMAT_EXTENSIBLE
            && crate::guid_eq(&f.sub_format, &KSDATAFORMAT_SUBTYPE_IEEE_FLOAT)
            && f.bits_per_sample == 32);
    if !is_float || f.channels == 0 {
        CoTaskMemFree(fmt as *const c_void);
        release(client);
        return Err(E_DRIVER); // mix format we don't speak (float32 expected)
    }

    let (mut def, mut fund, mut min, mut max) = (0u32, 0u32, 0u32, 0u32);
    let hr = com_call!(
        client,
        IAudioClient3Vtbl,
        GetSharedModeEnginePeriod,
        fmt as *const WaveFormatEx,
        &mut def,
        &mut fund,
        &mut min,
        &mut max
    );
    if hr < 0 {
        CoTaskMemFree(fmt as *const c_void);
        release(client);
        return Err(hr);
    }
    let period = match want_period {
        Some(p) if p >= min && p <= max && fund != 0 && (p - min) % fund == 0 => p,
        _ => min,
    };

    let hr = com_call!(
        client,
        IAudioClient3Vtbl,
        InitializeSharedAudioStream,
        AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
        period,
        fmt as *const WaveFormatEx,
        std::ptr::null()
    );
    let channels = f.channels;
    let rate = f.samples_per_sec;
    CoTaskMemFree(fmt as *const c_void);
    if hr < 0 {
        release(client);
        return Err(hr);
    }
    finish_session(
        client,
        Some(period),
        channels,
        rate,
        SampleFmt::F32,
        MODE_SHARED,
        None,
    )
}

/// Exclusive mode at the device minimum period, event-driven. Handles the
/// BUFFER_SIZE_NOT_ALIGNED dance (fresh IAudioClient, aligned period).
unsafe fn open_exclusive(
    want_period: Option<u32>,
    want_rate: Option<u32>,
) -> Result<Session, HRESULT> {
    let device = selected_render_device()?;
    let result = open_exclusive_on(device, want_period, want_rate);
    release(device);
    result
}

unsafe fn open_exclusive_on(
    device: *mut c_void,
    want_period: Option<u32>,
    want_rate: Option<u32>,
) -> Result<Session, HRESULT> {
    let client = activate_client(device)?;

    // Device rate comes from the mix format; exclusive must match it or the
    // hardware default — mix rate is the safe answer.
    let mut mixfmt: *mut WaveFormatEx = std::ptr::null_mut();
    let hr = com_call!(client, IAudioClient3Vtbl, GetMixFormat, &mut mixfmt);
    if hr < 0 {
        release(client);
        return Err(hr);
    }
    // Exclusive isn't tied to the mix rate: a host-requested rate is tried
    // as-is (rate switching); without one the mix rate is the safe answer.
    let rate = want_rate.unwrap_or((*mixfmt).samples_per_sec);
    CoTaskMemFree(mixfmt as *const c_void);
    if rate == 0 {
        // A broken endpoint reporting a 0 Hz mix format would otherwise
        // divide by zero below — and a panic in the render thread aborts
        // the host.
        release(client);
        return Err(E_DRIVER);
    }

    // First device format the endpoint accepts wins, best quality first.
    let mut chosen: Option<(SampleFmt, WaveFormatEx)> = None;
    for fmt in [SampleFmt::F32, SampleFmt::I24In32, SampleFmt::I16] {
        let wfx = make_format(rate, fmt);
        let hr = com_call!(
            client,
            IAudioClient3Vtbl,
            IsFormatSupported,
            AUDCLNT_SHAREMODE_EXCLUSIVE,
            &wfx as *const WaveFormatEx,
            std::ptr::null_mut()
        );
        if hr == 0 {
            chosen = Some((fmt, wfx));
            break;
        }
    }
    let Some((fmt, wfx)) = chosen else {
        release(client);
        return Err(E_DRIVER); // no format we can produce is accepted
    };

    let (mut def_period, mut min_period) = (0i64, 0i64);
    let hr = com_call!(
        client,
        IAudioClient3Vtbl,
        GetDevicePeriod,
        &mut def_period,
        &mut min_period
    );
    if hr < 0 {
        release(client);
        return Err(hr);
    }

    // Default: the hardware minimum for max efficiency. A caller may ask for
    // a bigger period (throughput escalation on devices whose event pace
    // can't keep up with their advertised minimum) — never smaller than min.
    // 100 ns units → duration recomputed from whole frames so period and
    // buffer agree exactly.
    let min_frames = (min_period as u64 * rate as u64)
        .div_ceil(10_000_000)
        .max(2) as u32;
    let frames = want_period.map_or(min_frames, |w| w.max(min_frames));
    let dur = (frames as u64 * 10_000_000 / rate as u64) as i64;

    // Test switch: RUSTASIO_FORCE_TIMER=1 in the host's environment skips
    // the event-driven attempt, so the timer-driven fallback can be
    // exercised on hardware that never needs it.
    let hr = if std::env::var_os("RUSTASIO_FORCE_TIMER").is_some() {
        E_INVALIDARG
    } else {
        com_call!(
            client,
            IAudioClient3Vtbl,
            Initialize,
            AUDCLNT_SHAREMODE_EXCLUSIVE,
            AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
            dur,
            dur,
            &wfx as *const WaveFormatEx,
            std::ptr::null()
        )
    };

    if hr == AUDCLNT_E_BUFFER_SIZE_NOT_ALIGNED {
        // The client is dead after this error: read the aligned size, then
        // Release and re-Activate a fresh instance (protocol fact).
        let mut aligned = 0u32;
        let hr2 = com_call!(client, IAudioClient3Vtbl, GetBufferSize, &mut aligned);
        release(client);
        if hr2 < 0 || aligned == 0 {
            return Err(hr);
        }
        let dur = (aligned as u64 * 10_000_000 / rate as u64) as i64;
        let client = activate_client(device)?;
        let hr = com_call!(
            client,
            IAudioClient3Vtbl,
            Initialize,
            AUDCLNT_SHAREMODE_EXCLUSIVE,
            AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
            dur,
            dur,
            &wfx as *const WaveFormatEx,
            std::ptr::null()
        );
        if hr < 0 {
            release(client);
            return Err(hr);
        }
        return finish_session(client, None, wfx.channels, rate, fmt, MODE_EXCLUSIVE, None);
    }
    if hr == E_INVALIDARG {
        // Some drivers refuse exclusive EVENT-driven mode outright but take
        // exclusive timer-driven at any period (MOTU M-series: E_INVALIDARG
        // at every period from its 3 ms minimum up, measured 2026-10-23).
        // Reopen without events; the render loop then paces itself by
        // GetCurrentPadding, keeping two periods queued.
        release(client);
        let client = activate_client(device)?;
        let target = 2 * frames;
        // Capacity only — the driver may hand back far more (MOTU: 65536).
        let buf_dur = (target.max(rate / 50) as u64 * 10_000_000 / rate as u64) as i64;
        let hr = com_call!(
            client,
            IAudioClient3Vtbl,
            Initialize,
            AUDCLNT_SHAREMODE_EXCLUSIVE,
            0u32,
            buf_dur,
            dur,
            &wfx as *const WaveFormatEx,
            std::ptr::null()
        );
        if hr < 0 {
            release(client);
            return Err(hr);
        }
        return finish_session(
            client,
            Some(frames),
            wfx.channels,
            rate,
            fmt,
            MODE_EXCLUSIVE,
            Some(target),
        );
    }
    if hr < 0 {
        release(client);
        return Err(hr);
    }
    finish_session(client, None, wfx.channels, rate, fmt, MODE_EXCLUSIVE, None)
}

// ── capture side ──────────────────────────────────────────────────────────────

struct CaptureSession {
    client: *mut c_void,
    capture: *mut c_void,
    channels: u16,
    fmt: SampleFmt,
}

impl Drop for CaptureSession {
    fn drop(&mut self) {
        unsafe {
            com_call!(self.client, IAudioClient3Vtbl, Stop);
            release(self.capture);
            release(self.client);
        }
    }
}

/// Open the default mic at the render rate and start it. Shared mode when
/// the mic's mix rate already matches; otherwise exclusive at the render
/// rate rescues a mismatched Windows setting (e.g. 44.1 kHz mic vs 48 kHz
/// out — the clock-mismatch that sank FlexASIO full duplex). Timer-driven:
/// the render loop drains packets on its own schedule; same codec = same
/// physical clock, so there is no drift to manage.
/// User input-device choice (`input_device = "<substring>"`), same semantics
/// as the output filter: case-insensitive name match, empty = default mic.
static INPUT_FILTER: std::sync::Mutex<String> = std::sync::Mutex::new(String::new());

pub fn set_input_filter(filter: &str) {
    if let Ok(mut f) = INPUT_FILTER.lock() {
        *f = filter.to_string();
    }
}

/// Friendly names of all active capture endpoints — panel display.
pub fn capture_device_names() -> Vec<String> {
    unsafe { endpoint_names(E_CAPTURE) }
}

unsafe fn selected_capture_device() -> Result<*mut c_void, HRESULT> {
    let filter = INPUT_FILTER.lock().map(|s| s.clone()).unwrap_or_default();
    if filter.eq_ignore_ascii_case("none") {
        // Inputs disabled by config. A host that opens inputs anyway gets
        // the silent-input downgrade path, never a stray device.
        return Err(E_DRIVER);
    }
    if !filter.is_empty() {
        if let Ok(enumerator) = make_enumerator() {
            let mut coll: *mut c_void = std::ptr::null_mut();
            let hr = com_call!(
                enumerator,
                IMMDeviceEnumeratorVtbl,
                EnumAudioEndpoints,
                E_CAPTURE,
                DEVICE_STATE_ACTIVE,
                &mut coll
            );
            release(enumerator);
            if hr >= 0 {
                let mut count = 0u32;
                com_call!(coll, IMMDeviceCollectionVtbl, GetCount, &mut count);
                if let Some(i) = best_match_index(coll, count, &filter) {
                    let mut dev: *mut c_void = std::ptr::null_mut();
                    if com_call!(coll, IMMDeviceCollectionVtbl, Item, i, &mut dev) >= 0 {
                        release(coll);
                        return Ok(dev);
                    }
                }
                release(coll);
            }
        }
    }
    // No filter or no match: default capture endpoint.
    let enumerator = make_enumerator()?;
    let mut device: *mut c_void = std::ptr::null_mut();
    let hr = com_call!(
        enumerator,
        IMMDeviceEnumeratorVtbl,
        GetDefaultAudioEndpoint,
        E_CAPTURE,
        E_CONSOLE,
        &mut device
    );
    release(enumerator);
    if hr < 0 {
        Err(hr)
    } else {
        Ok(device)
    }
}

unsafe fn open_capture(render_rate: u32, low_latency: bool) -> Result<CaptureSession, HRESULT> {
    let device = selected_capture_device()?;
    let result = open_capture_on(device, render_rate, low_latency);
    release(device);
    result
}

/// Exclusive pull-mode capture at the device's minimum period. The shared
/// engine hands capture over in default-period packets (10 ms) and the ring
/// must hold two of them — ~20 ms of input latency on top of the ASIO buffer
/// (measured 2026-10-08, Realtek: 25 ms in at 256 vs ASIO4ALL's 11.9 ms at
/// 512). At the minimum period (~3 ms) that overhead shrinks to ~6 ms.
/// Stereo only (make_format is 2ch). None → caller falls back to shared.
unsafe fn try_low_latency_capture(device: *mut c_void, rate: u32) -> Option<CaptureSession> {
    if rate == 0 {
        return None; // the period math below divides by it
    }
    let client = activate_client(device).ok()?;
    let mut chosen: Option<(SampleFmt, WaveFormatEx)> = None;
    for fmt in [SampleFmt::F32, SampleFmt::I24In32, SampleFmt::I16] {
        let wfx = make_format(rate, fmt);
        if com_call!(
            client,
            IAudioClient3Vtbl,
            IsFormatSupported,
            AUDCLNT_SHAREMODE_EXCLUSIVE,
            &wfx as *const WaveFormatEx,
            std::ptr::null_mut()
        ) == 0
        {
            chosen = Some((fmt, wfx));
            break;
        }
    }
    let Some((fmt, wfx)) = chosen else {
        release(client);
        return None;
    };
    let (mut def_period, mut min_period) = (0i64, 0i64);
    if com_call!(
        client,
        IAudioClient3Vtbl,
        GetDevicePeriod,
        &mut def_period,
        &mut min_period
    ) < 0
        || min_period <= 0
    {
        release(client);
        return None;
    }
    // Packets arrive one period at a time; the render loop drains them on
    // its own events, so the endpoint buffer needs room for several periods
    // plus a late render event — 8 periods, at least 20 ms.
    let mut period = (min_period as u64 * rate as u64)
        .div_ceil(10_000_000)
        .max(2) as u32;
    let to_100ns = |frames: u32| (frames as u64 * 10_000_000 / rate as u64) as i64;
    let buf_for = |p: u32| to_100ns((8 * p).max(rate / 50));
    let mut client = client;
    let mut hr = com_call!(
        client,
        IAudioClient3Vtbl,
        Initialize,
        AUDCLNT_SHAREMODE_EXCLUSIVE,
        0u32,
        buf_for(period),
        to_100ns(period),
        &wfx as *const WaveFormatEx,
        std::ptr::null()
    );
    if hr == AUDCLNT_E_BUFFER_SIZE_NOT_ALIGNED {
        // Same dance as render: the client is dead; GetBufferSize names the
        // aligned frame count. Use it as the period and retry once.
        let mut aligned = 0u32;
        let ok = com_call!(client, IAudioClient3Vtbl, GetBufferSize, &mut aligned) >= 0;
        release(client);
        if !ok || aligned == 0 {
            return None;
        }
        period = aligned;
        client = activate_client(device).ok()?;
        hr = com_call!(
            client,
            IAudioClient3Vtbl,
            Initialize,
            AUDCLNT_SHAREMODE_EXCLUSIVE,
            0u32,
            buf_for(period),
            to_100ns(period),
            &wfx as *const WaveFormatEx,
            std::ptr::null()
        );
    }
    if hr < 0 {
        release(client);
        return None;
    }
    let mut capture: *mut c_void = std::ptr::null_mut();
    if com_call!(
        client,
        IAudioClient3Vtbl,
        GetService,
        &IID_IAUDIO_CAPTURE_CLIENT,
        &mut capture
    ) < 0
    {
        release(client);
        return None;
    }
    if com_call!(client, IAudioClient3Vtbl, Start) < 0 {
        release(capture);
        release(client);
        return None;
    }
    CAPTURE_PERIOD.store(period, Ordering::Release);
    Some(CaptureSession {
        client,
        capture,
        channels: wfx.channels,
        fmt,
    })
}

unsafe fn open_capture_on(
    device: *mut c_void,
    render_rate: u32,
    low_latency: bool,
) -> Result<CaptureSession, HRESULT> {
    let client = activate_client(device)?;

    let mut mixfmt: *mut WaveFormatEx = std::ptr::null_mut();
    let hr = com_call!(client, IAudioClient3Vtbl, GetMixFormat, &mut mixfmt);
    if hr < 0 {
        release(client);
        return Err(hr);
    }
    let mix = *mixfmt;
    CoTaskMemFree(mixfmt as *const c_void);

    // Render runs exclusive → take the mic exclusive too, at its minimum
    // period. Only for stereo endpoints, where the channel count matches what
    // getChannels reported from the (shared) probe.
    if low_latency && mix.channels == 2 {
        release(client);
        if let Some(s) = try_low_latency_capture(device, render_rate) {
            return Ok(s);
        }
        return open_capture_on(device, render_rate, false);
    }

    // ~100 ms endpoint buffer: the render loop drains continuously, the
    // slack only absorbs scheduling jitter and adds no steady-state latency.
    const CAP_BUF_100NS: i64 = 1_000_000;

    let (client, channels, fmt) = if mix.samples_per_sec == render_rate {
        // Shared, adopting the mix format (float32 expected).
        let is_float = mix.format_tag == WAVE_FORMAT_IEEE_FLOAT
            || (mix.format_tag == WAVE_FORMAT_EXTENSIBLE
                && crate::guid_eq(&mix.sub_format, &KSDATAFORMAT_SUBTYPE_IEEE_FLOAT)
                && mix.bits_per_sample == 32);
        if !is_float {
            release(client);
            return Err(E_DRIVER);
        }
        let hr = com_call!(
            client,
            IAudioClient3Vtbl,
            Initialize,
            AUDCLNT_SHAREMODE_SHARED,
            0u32,
            CAP_BUF_100NS,
            0i64,
            &mix as *const WaveFormatEx,
            std::ptr::null()
        );
        if hr < 0 {
            release(client);
            return Err(hr);
        }
        (client, mix.channels, SampleFmt::F32)
    } else {
        // Mix rate mismatched — exclusive at the render rate bypasses it.
        let mut chosen: Option<(SampleFmt, WaveFormatEx)> = None;
        for fmt in [SampleFmt::F32, SampleFmt::I24In32, SampleFmt::I16] {
            let wfx = make_format(render_rate, fmt);
            let hr = com_call!(
                client,
                IAudioClient3Vtbl,
                IsFormatSupported,
                AUDCLNT_SHAREMODE_EXCLUSIVE,
                &wfx as *const WaveFormatEx,
                std::ptr::null_mut()
            );
            if hr == 0 {
                chosen = Some((fmt, wfx));
                break;
            }
        }
        let Some((fmt, wfx)) = chosen else {
            release(client);
            return Err(E_DRIVER);
        };
        let hr = com_call!(
            client,
            IAudioClient3Vtbl,
            Initialize,
            AUDCLNT_SHAREMODE_EXCLUSIVE,
            0u32,
            CAP_BUF_100NS,
            0i64,
            &wfx as *const WaveFormatEx,
            std::ptr::null()
        );
        if hr < 0 {
            release(client);
            return Err(hr);
        }
        (client, wfx.channels, fmt)
    };

    let mut capture: *mut c_void = std::ptr::null_mut();
    let hr = com_call!(
        client,
        IAudioClient3Vtbl,
        GetService,
        &IID_IAUDIO_CAPTURE_CLIENT,
        &mut capture
    );
    if hr < 0 {
        release(client);
        return Err(hr);
    }
    let hr = com_call!(client, IAudioClient3Vtbl, Start);
    if hr < 0 {
        release(capture);
        release(client);
        return Err(hr);
    }
    // Capture packets arrive at the device's default period cadence — that
    // wait is real input latency; publish it for getLatencies (query cost
    // only, nothing touches the render loop).
    let (mut def_period, mut min_period) = (0i64, 0i64);
    if com_call!(
        client,
        IAudioClient3Vtbl,
        GetDevicePeriod,
        &mut def_period,
        &mut min_period
    ) >= 0
        && def_period > 0
    {
        CAPTURE_PERIOD.store(
            (def_period as u64 * render_rate as u64 / 10_000_000) as u32,
            Ordering::Release,
        );
    }
    Ok(CaptureSession {
        client,
        capture,
        channels,
        fmt,
    })
}

/// Fixed-size stereo FIFO between capture packets and ASIO buffers.
/// Single-threaded (render loop only) — no locks needed.
/// One host-opened ASIO input channel: which device channel feeds it and
/// the two half-buffer pointers the host reads.
#[derive(Clone, Copy)]
pub struct InputMap {
    pub dev_ch: usize,
    pub halves: [*const f32; 2],
}
// The halves point into Engine.storage, which the render thread co-owns
// through an Arc, so handing the map to that thread is sound.
unsafe impl Send for InputMap {}
unsafe impl Sync for InputMap {}

/// Fixed-size N-channel frame FIFO between capture packets and ASIO buffers.
/// Single-threaded (render loop only) — no locks, no allocation after new().
struct Ring {
    data: Vec<f32>, // cap_frames × ch, interleaved
    last: Vec<f32>, // newest frame, for dup_last slips
    ch: usize,
    cap_frames: usize,
    head: usize, // frame index of the oldest frame
    len: usize,  // frames stored
    /// First real capture packet has landed. Pops before that are the
    /// stream's start-up pre-roll (silence to the host, expected), not dry
    /// reads worth counting.
    delivered: bool,
    /// Fill level has been pinned to target at a pop since `delivered`
    /// (re-priming at pop time makes the operating point independent of
    /// where packets land relative to render events — in shared mode they
    /// land just before, in exclusive anywhere in the period).
    synced: bool,
    /// Slow average of the fill level at pops — what drift compensation
    /// steers by. A single late/bursty delivery swings the instantaneous
    /// fill by whole packets and corrects itself when the next packet lands;
    /// slipping on that just adds hundreds of micro-discontinuities.
    avg: f32,
}

impl Ring {
    fn new(cap_frames: usize, ch: usize) -> Self {
        Ring {
            data: vec![0.0; cap_frames * ch],
            last: vec![0.0; ch],
            ch,
            cap_frames,
            head: 0,
            len: 0,
            delivered: false,
            synced: false,
            avg: 0.0,
        }
    }
    /// Claim the tail frame slot (evicting the oldest when full); returns the
    /// frame's start index into `data`.
    fn claim_tail(&mut self) -> usize {
        if self.len == self.cap_frames {
            self.head = (self.head + 1) % self.cap_frames; // overwrite oldest
            self.len -= 1;
        }
        let tail = (self.head + self.len) % self.cap_frames;
        self.len += 1;
        tail * self.ch
    }
    fn push_silence(&mut self) {
        let s = self.claim_tail();
        self.data[s..s + self.ch].fill(0.0);
    }
    /// Slip one frame upward by repeating the newest frame.
    fn dup_last(&mut self) {
        let s = self.claim_tail();
        for c in 0..self.ch {
            self.data[s + c] = self.last[c];
        }
    }
    /// Pop the oldest frame; returns its start index into `data` (contents
    /// stay valid until the next claim), or None when dry.
    fn pop_start(&mut self) -> Option<usize> {
        if self.len == 0 {
            return None;
        }
        let s = self.head * self.ch;
        self.head = (self.head + 1) % self.cap_frames;
        self.len -= 1;
        Some(s)
    }
    fn pop_drop(&mut self) {
        let _ = self.pop_start();
    }
    /// Append `n` frames in bulk, evicting the oldest on overflow. `fill`
    /// writes each contiguous span (interleaved, `span.len() / ch` frames)
    /// and is told which of the `n` frames the span starts at — at most two
    /// calls (the ring may wrap). Only the newest `cap_frames` survive when
    /// `n` exceeds capacity.
    fn push_frames(&mut self, n: usize, mut fill: impl FnMut(&mut [f32], usize)) {
        let cap = self.cap_frames;
        if n == 0 || cap == 0 {
            return;
        }
        let skip = n.saturating_sub(cap);
        let n = n - skip;
        let overflow = (self.len + n).saturating_sub(cap);
        if overflow > 0 {
            self.head = (self.head + overflow) % cap;
            self.len -= overflow;
        }
        let ch = self.ch;
        let tail = (self.head + self.len) % cap;
        let first = n.min(cap - tail);
        if let Some(span) = self.data.get_mut(tail * ch..(tail + first) * ch) {
            fill(span, skip);
        }
        if first < n {
            if let Some(span) = self.data.get_mut(..(n - first) * ch) {
                fill(span, skip + first);
            }
        }
        self.len += n;
        let newest = (self.head + self.len - 1) % cap;
        if let Some(frame) = self.data.get(newest * ch..newest * ch + ch) {
            self.last.copy_from_slice(frame);
        }
    }
    /// Pop up to `n` frames in bulk; `take` sees each contiguous span and the
    /// index of its first frame among the popped ones. Returns frames popped.
    fn pop_frames(&mut self, n: usize, mut take: impl FnMut(&[f32], usize)) -> usize {
        let k = n.min(self.len);
        if k == 0 {
            return 0;
        }
        let (cap, ch) = (self.cap_frames, self.ch);
        let first = k.min(cap - self.head);
        if let Some(span) = self.data.get(self.head * ch..(self.head + first) * ch) {
            take(span, 0);
        }
        if first < k {
            if let Some(span) = self.data.get(..(k - first) * ch) {
                take(span, first);
            }
        }
        self.head = (self.head + k) % cap;
        self.len -= k;
        k
    }
    /// Set the fill level to `target` in one move: shed the oldest frames,
    /// or extend the FRONT with silence (only ever called when everything in
    /// front of the newest packet is silence or stale anyway). One
    /// discontinuity instead of a frame-per-switch slip that takes seconds.
    fn resync_to(&mut self, target: usize) {
        let target = target.min(self.cap_frames);
        self.avg = target as f32;
        while self.len > target {
            self.pop_drop();
        }
        while self.len < target {
            self.head = (self.head + self.cap_frames - 1) % self.cap_frames;
            self.len += 1;
            let s = self.head * self.ch;
            self.data[s..s + self.ch].fill(0.0);
        }
    }
}

/// Fill-level geometry for the capture ring, in frames (see run_render).
#[derive(Clone, Copy)]
struct RingGeom {
    lo: usize,
    target: usize,
    hi: usize,
    cadence: usize,
}

/// Convert packet frames [start, start + span.len()/rch) from the device
/// layout (`ch` channels, `fmt`) into an interleaved f32 ring span of `rch`
/// channels. Channels the ring has but the packet lacks are zeroed.
unsafe fn convert_capture(
    span: &mut [f32],
    data: *const u8,
    start: usize,
    ch: usize,
    rch: usize,
    fmt: SampleFmt,
) {
    if ch == 0 || rch == 0 {
        span.fill(0.0);
        return;
    }
    let frames = span.len() / rch;
    const I24: f32 = 1.0 / 8_388_607.0;
    const I16: f32 = 1.0 / 32_767.0;
    if ch == rch {
        let off = start * ch;
        let len = frames * ch;
        match fmt {
            SampleFmt::F32 => span.copy_from_slice(std::slice::from_raw_parts(
                (data as *const f32).add(off),
                len,
            )),
            SampleFmt::I24In32 => {
                let src = std::slice::from_raw_parts((data as *const i32).add(off), len);
                for (d, s) in span.iter_mut().zip(src) {
                    *d = (*s >> 8) as f32 * I24;
                }
            }
            SampleFmt::I16 => {
                let src = std::slice::from_raw_parts((data as *const i16).add(off), len);
                for (d, s) in span.iter_mut().zip(src) {
                    *d = *s as f32 * I16;
                }
            }
        }
        return;
    }
    // Channel counts differ (rare): per frame, still one format match.
    let keep = ch.min(rch);
    for (i, frame) in span.chunks_exact_mut(rch).enumerate() {
        let base = (start + i) * ch;
        for (c, d) in frame.iter_mut().enumerate() {
            *d = if c >= keep {
                0.0
            } else {
                match fmt {
                    SampleFmt::F32 => *(data as *const f32).add(base + c),
                    SampleFmt::I24In32 => (*(data as *const i32).add(base + c) >> 8) as f32 * I24,
                    SampleFmt::I16 => *(data as *const i16).add(base + c) as f32 * I16,
                }
            };
        }
    }
}

/// Move every pending capture packet into the ring, converting to f32.
/// Every device channel is kept — the fill stage routes whichever ones the
/// host opened.
unsafe fn drain_capture(cap: &CaptureSession, ring: &mut Ring) {
    let ch = cap.channels as usize;
    // Hard iteration cap: a power-managed device can report a pending packet
    // that GetBuffer never delivers (frames == 0) — without a bound that is
    // an infinite spin on the render thread (seen as 200% CPU on battery).
    for _ in 0..64 {
        let mut packet = 0u32;
        if com_call!(
            cap.capture,
            IAudioCaptureClientVtbl,
            GetNextPacketSize,
            &mut packet
        ) < 0
            || packet == 0
        {
            break;
        }
        let (mut data, mut frames, mut flags) = (std::ptr::null_mut::<u8>(), 0u32, 0u32);
        let (mut dev_pos, mut qpc_pos) = (0u64, 0u64);
        if com_call!(
            cap.capture,
            IAudioCaptureClientVtbl,
            GetBuffer,
            &mut data,
            &mut frames,
            &mut flags,
            &mut dev_pos,
            &mut qpc_pos
        ) < 0
        {
            break;
        }
        if frames == 0 {
            // Packet advertised but nothing delivered — consume and bail so
            // the loop can never live-lock on a parked device.
            com_call!(cap.capture, IAudioCaptureClientVtbl, ReleaseBuffer, 0u32);
            break;
        }
        const AUDCLNT_BUFFERFLAGS_SILENT: u32 = 0x2;
        let silent = flags & AUDCLNT_BUFFERFLAGS_SILENT != 0 || data.is_null();
        ring.delivered = true;
        DIAG_PACKET_MAX.fetch_max(frames, Ordering::AcqRel);
        DIAG_PACKETS.fetch_add(1, Ordering::AcqRel);
        // Bulk conversion: the format is matched once per packet and each
        // contiguous ring span is converted in one tight loop (the per-sample
        // match + per-frame modulo cost ~2% of a core at 144, 2026-10-23).
        let n = frames as usize;
        let rch = ring.ch;
        let fmt = cap.fmt;
        ring.push_frames(n, |span, start| {
            if silent {
                span.fill(0.0);
            } else {
                convert_capture(span, data, start, ch, rch, fmt);
            }
        });
        com_call!(cap.capture, IAudioCaptureClientVtbl, ReleaseBuffer, frames);
    }
}

/// Discovery for getChannels(): can the capture device run at the render
/// rate, and with how many channels? Opens the SAME way start() will
/// (`low_latency` = render resolved exclusive) so CAPTURE_PERIOD — and with
/// it getLatencies, which hosts read once before start() — is already the
/// real cadence (Ableton showed 25 ms in vs 11 ms real, 2026-10-08).
pub fn probe_input(render_rate: u32, low_latency: bool) -> Result<u16, HRESULT> {
    unsafe {
        let hr = CoInitializeEx(std::ptr::null(), COINIT_MULTITHREADED as u32);
        let owns_com = hr == 0;
        let result = open_capture(render_rate, low_latency).map(|c| c.channels);
        if owns_com {
            CoUninitialize();
        }
        result
    }
}

/// Open by requested mode; MODE_AUTO tries exclusive first.
unsafe fn open_mode(
    mode: u8,
    want_period: Option<u32>,
    want_rate: Option<u32>,
) -> Result<Session, HRESULT> {
    match mode {
        MODE_EXCLUSIVE => open_exclusive(want_period, want_rate),
        MODE_SHARED => open_shared(want_period, want_rate),
        _ => {
            open_exclusive(want_period, want_rate).or_else(|_| open_shared(want_period, want_rate))
        }
    }
}

/// Can the render endpoint run exclusively at this rate? Cheap capability
/// question (IsFormatSupported only — no stream is opened), used by
/// canSampleRate/setSampleRate.
pub fn rate_supported(rate: u32) -> bool {
    unsafe {
        let hr = CoInitializeEx(std::ptr::null(), COINIT_MULTITHREADED as u32);
        let owns_com = hr == 0;
        let ok = (|| {
            let device = selected_render_device().ok()?;
            let client = activate_client(device);
            release(device);
            let client = client.ok()?;
            let mut ok = false;
            for fmt in [SampleFmt::F32, SampleFmt::I24In32, SampleFmt::I16] {
                let wfx = make_format(rate, fmt);
                if com_call!(
                    client,
                    IAudioClient3Vtbl,
                    IsFormatSupported,
                    AUDCLNT_SHAREMODE_EXCLUSIVE,
                    &wfx as *const WaveFormatEx,
                    std::ptr::null_mut()
                ) == 0
                {
                    ok = true;
                    break;
                }
            }
            release(client);
            Some(ok)
        })()
        .unwrap_or(false);
        if owns_com {
            CoUninitialize();
        }
        ok
    }
}

pub struct DeviceInfo {
    pub rate: u32,
    pub period_frames: u32,
    pub resolved_mode: u8,
}

/// Smallest device period that actually sustained realtime event pacing,
/// discovered by the escalation ladder in run_render (0 = nothing learned).
/// Lets the next stream open directly at the working period instead of
/// re-suffering the choppy probation ladder. Reset on every probe — the
/// default device may have changed.
pub static PERIOD_FLOOR: AtomicU32 = AtomicU32::new(0);

/// Friendly name of the endpoint the last probe bound — the driver follows
/// the Windows default output, and the panel must SHOW which one that was
/// (generic class devices all enumerate as "USB Audio Device").
static DEVICE_NAME: std::sync::Mutex<String> = std::sync::Mutex::new(String::new());

pub fn device_name() -> String {
    DEVICE_NAME
        .lock()
        .map(|s| {
            if s.is_empty() {
                "(unknown)".to_string()
            } else {
                s.clone()
            }
        })
        .unwrap_or_default()
}

unsafe fn device_friendly_name(device: *mut c_void) -> Option<String> {
    let mut store: *mut c_void = std::ptr::null_mut();
    let hr = com_call!(
        device,
        IMMDeviceVtbl,
        OpenPropertyStore,
        0, /* STGM_READ */
        &mut store
    );
    if hr < 0 {
        return None;
    }
    let mut pv = PropVariant {
        vt: 0,
        r1: 0,
        r2: 0,
        r3: 0,
        data: [0; 2],
    };
    let hr = com_call!(
        store,
        IPropertyStoreVtbl,
        GetValue,
        &PKEY_DEVICE_FRIENDLY_NAME,
        &mut pv
    );
    let name = if hr >= 0 && pv.vt == VT_LPWSTR && pv.data[0] != 0 {
        let pwsz = pv.data[0] as *const u16;
        let mut len = 0usize;
        while *pwsz.add(len) != 0 {
            len += 1;
        }
        let s = String::from_utf16_lossy(std::slice::from_raw_parts(pwsz, len));
        CoTaskMemFree(pwsz as *const c_void);
        Some(s)
    } else {
        None
    };
    release(store);
    name
}

unsafe fn read_selected_render_name() -> Option<String> {
    let device = selected_render_device().ok()?;
    let name = device_friendly_name(device);
    release(device);
    name
}

/// Device period of the currently running stream (0 = no stream yet).
/// getLatencies reports from this — after escalation the probe-time period
/// is a lie.
pub static ACTIVE_PERIOD: AtomicU32 = AtomicU32::new(0);
/// Endpoint buffer of the running stream (frames). Exclusive: == period.
/// Shared: the engine buffer, typically 2×+ the period — the real number a
/// written sample waits behind.
pub static ACTIVE_TOTAL: AtomicU32 = AtomicU32::new(0);
/// Endpoint buffer the PROBE's session had (frames) — what getLatencies
/// reports before start(), when hosts read it. Shared engines buffer 2+
/// periods and timer-driven exclusive at the minimum period queues two, so
/// "one period" under-reported there (M4 loopback, 2026-10-23).
pub static PROBE_TOTAL: AtomicU32 = AtomicU32::new(0);
/// The running stream is exclusive timer-driven (devinfo panel line).
pub static ACTIVE_TIMER_DRIVEN: AtomicBool = AtomicBool::new(false);
/// Capture-side device period (frames at the render rate); 0 = no capture.
/// Input samples wait up to one of these before a packet reaches the ring.
pub static CAPTURE_PERIOD: AtomicU32 = AtomicU32::new(0);
/// Ring diagnostics (devinfo panel line): largest capture packet seen,
/// packet count, and the fill level at pops — the measured truth behind
/// the geometry assumptions above. Reset per stream.
pub static DIAG_PACKET_MAX: AtomicU32 = AtomicU32::new(0);
pub static DIAG_PACKETS: AtomicU64 = AtomicU64::new(0);
pub static DIAG_FILL_MIN: AtomicU32 = AtomicU32::new(u32::MAX);
pub static DIAG_FILL_MAX: AtomicU32 = AtomicU32::new(0);

// Host asioMessage selectors used from the render thread (protocol facts).
const K_ASIO_RESET_REQUEST: i32 = 3;
const K_ASIO_LATENCIES_CHANGED: i32 = 6;

/// Discovery for init()/getBufferSize(): opens a stream the same way start()
/// will (exclusive included — that's the only way to learn the aligned buffer
/// size), then releases everything immediately.
pub fn probe(mode: u8, want_rate: Option<u32>) -> Result<DeviceInfo, HRESULT> {
    PERIOD_FLOOR.store(0, Ordering::Release);
    ACTIVE_PERIOD.store(0, Ordering::Release);
    ACTIVE_TOTAL.store(0, Ordering::Release);
    PROBE_TOTAL.store(0, Ordering::Release);
    CAPTURE_PERIOD.store(0, Ordering::Release);
    unsafe {
        let hr = CoInitializeEx(std::ptr::null(), COINIT_MULTITHREADED as u32);
        let owns_com = hr == 0; // S_OK means we balance with CoUninitialize
        if let Ok(mut n) = DEVICE_NAME.lock() {
            *n = read_selected_render_name().unwrap_or_default();
        }
        let result = open_mode(mode, None, want_rate).map(|s| {
            PROBE_TOTAL.store(s.total_frames, Ordering::Release);
            DeviceInfo {
                rate: s.rate,
                period_frames: s.frames,
                resolved_mode: s.mode,
            }
        });
        if owns_com {
            CoUninitialize();
        }
        result
    }
}

// ── render thread ─────────────────────────────────────────────────────────────

pub struct RenderParams {
    pub running: Arc<AtomicBool>,
    pub thread_alive: Arc<AtomicBool>,
    pub sample_pos: Arc<AtomicU64>,
    /// QPC nanoseconds latched when sample_pos was last advanced
    pub sample_qpc: Arc<AtomicU64>,
    /// 0 = pending, 1 = ok, negative = failing HRESULT
    pub init_result: Arc<AtomicI32>,
    pub underruns: Arc<AtomicU64>,
    /// stream rate (Hz) — the host may have switched it away from the mix rate
    pub rate: u32,
    pub buffer_switch: unsafe extern "system" fn(i32, i32),
    /// host asioMessage — reset request on device loss, latency-changed
    /// after period escalation
    pub asio_message: unsafe extern "system" fn(i32, i32, *mut c_void, *mut f64) -> i32,
    /// (left half0, left half1, right half0, right half1) raw ASIO buffers
    pub asio_bufs: [*const f32; 4],
    /// host-opened ASIO input channels, each mapped to a device channel
    pub asio_in_maps: Arc<Vec<InputMap>>,
    pub with_input: bool,
    /// 0 = off, 1 = capturing, negative = capture open HRESULT
    pub input_state: Arc<AtomicI32>,
    /// drift-compensation frame drops (capture clock fast vs render)
    pub ring_drops: Arc<AtomicU64>,
    /// pops from an empty ring (capture clock slow / packet gap too big)
    pub ring_dry: Arc<AtomicU64>,
    /// aggregated-buffer periods played as silence because the host had not
    /// finished rendering its half in time (k > 1 pipeline only)
    pub late_switches: Arc<AtomicU64>,
    /// WASAPI engine period in frames — the event/stream granularity
    pub frames: u32,
    /// ASIO double-buffer size: 1/2/4 × frames; bufferSwitch fires once per
    /// ASIO buffer while the endpoint is fed every period
    pub asio_frames: u32,
    pub mode: u8,
    /// keeps the ASIO buffer memory alive as long as this thread can run
    pub storage_keepalive: Arc<Vec<Box<[f32]>>>,
}
unsafe impl Send for RenderParams {}

/// Auto-reset event shared by the render and switch threads; the last Arc
/// clone dropped closes the handle, so neither thread can signal a dead one.
struct OwnedEvent(HANDLE);
unsafe impl Send for OwnedEvent {}
unsafe impl Sync for OwnedEvent {}
impl Drop for OwnedEvent {
    fn drop(&mut self) {
        unsafe { CloseHandle(self.0) };
    }
}

/// Drift-adjust the ring and pop one ASIO buffer into every host-opened
/// input channel. Render thread only — the ring is single-owner.
unsafe fn fill_asio_inputs(p: &RenderParams, ring: &mut Ring, index: i32, geom: &RingGeom) {
    // Drift compensation: a fast capture clock creeps the fill level up, a
    // slow one bleeds it down. Slip at most one frame per switch to hold the
    // window. The window must be wider than one packet of arrival jitter or
    // every packet boundary slips (measured 80 slips/s at k=1, 2026-10-07).
    // Steer by the slow average, not the instantaneous fill: an engine
    // hiccup delivers late then bursts, swinging the fill by whole packets
    // both ways and then cancelling itself — only a sustained offset (clock
    // drift, 2–3 frames/s) deserves slips. A fill more than a packet beyond
    // the window is a STEP (render stalled while capture kept landing), not
    // drift: resync in one move — one discontinuity instead of a frame-per-
    // switch bleed that lasts seconds (measured 400+ slips per start-up).
    if ring.delivered && !ring.synced {
        // Capture starts on its own schedule, later than render, and its
        // first drain can hand over everything buffered since Start (up to
        // the 100 ms endpoint buffer in one burst — measured: filled the
        // ring to capacity). Pin the fill to target ONCE, at the first pop
        // that sees real data, so the operating point is exactly target
        // regardless of the start-up race or the packet/event phase.
        ring.resync_to(geom.target);
        ring.synced = true;
    }
    if ring.delivered {
        let len = ring.len as u32;
        DIAG_FILL_MIN.fetch_min(len, Ordering::AcqRel);
        DIAG_FILL_MAX.fetch_max(len, Ordering::AcqRel);
        ring.avg += (len as f32 - ring.avg) / 128.0;
        if ring.len > geom.hi + geom.cadence {
            ring.resync_to(geom.target);
            p.ring_drops.fetch_add(1, Ordering::AcqRel);
        } else if ring.avg > geom.hi as f32 {
            ring.pop_drop();
            p.ring_drops.fetch_add(1, Ordering::AcqRel);
        } else if ring.avg < geom.lo as f32 {
            ring.dup_last();
            p.ring_drops.fetch_add(1, Ordering::AcqRel);
        }
    }
    // Bulk pop: each map's channel is de-interleaved from at most two
    // contiguous ring spans straight into the host's buffer.
    let half = index as usize & 1;
    let n = p.asio_frames as usize;
    let rch = ring.ch.max(1);
    let maps = &p.asio_in_maps;
    let got = ring.pop_frames(n, |span, off| {
        for m in maps.iter() {
            let dst = m.halves[half] as *mut f32;
            if dst.is_null() {
                continue;
            }
            if m.dev_ch < rch {
                for (i, frame) in span.chunks_exact(rch).enumerate() {
                    *dst.add(off + i) = frame[m.dev_ch];
                }
            } else {
                std::ptr::write_bytes(dst.add(off), 0, span.len() / rch);
            }
        }
    });
    if got < n {
        if ring.delivered {
            p.ring_dry.fetch_add(1, Ordering::AcqRel);
            // Ran out: the next packet re-primes to target (one gap) rather
            // than dup-slipping its way back up.
            ring.delivered = false;
            ring.synced = false;
        }
        for m in maps.iter() {
            let dst = m.halves[half] as *mut f32;
            if !dst.is_null() {
                std::ptr::write_bytes(dst.add(got), 0, n - got);
            }
        }
    }
}

type AvRevert = unsafe extern "system" fn(HANDLE) -> i32;

/// MMCSS registration of the current thread; reverted on drop so a thread
/// that exits (engine stop, escalation reopen) hands its slot back instead of
/// leaving it to the kernel's thread-exit cleanup.
struct MmcssGuard(HANDLE, Option<AvRevert>);

impl Drop for MmcssGuard {
    fn drop(&mut self) {
        if let Some(revert) = self.1 {
            if !self.0.is_null() {
                unsafe { revert(self.0) };
            }
        }
    }
}

fn enable_pro_audio_scheduling() -> MmcssGuard {
    unsafe {
        // MMCSS lives in avrt.dll; load dynamically and fall back quietly.
        let avrt = LoadLibraryW(crate::wide("avrt.dll").as_ptr());
        if !avrt.is_null() {
            if let Some(f) = GetProcAddress(avrt, c"AvSetMmThreadCharacteristicsW".as_ptr() as _) {
                type AvSet = unsafe extern "system" fn(*const u16, *mut u32) -> HANDLE;
                let av_set: AvSet = std::mem::transmute(f);
                let mut task_index = 0u32;
                let h = av_set(crate::wide("Pro Audio").as_ptr(), &mut task_index);
                if !h.is_null() {
                    let revert =
                        GetProcAddress(avrt, c"AvRevertMmThreadCharacteristics".as_ptr() as _)
                            .map(|f| std::mem::transmute::<_, AvRevert>(f));
                    return MmcssGuard(h, revert);
                }
            }
        }
        SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_TIME_CRITICAL);
        MmcssGuard(std::ptr::null_mut(), None)
    }
}

/// Interleave + convert one ASIO half-buffer pair into the endpoint buffer.
/// Monomorphic loops, no allocation — real-time safe.
unsafe fn write_frames(
    dst: *mut u8,
    left: *const f32,
    right: *const f32,
    frames: usize,
    ch: usize,
    fmt: SampleFmt,
) {
    if ch == 1 {
        // Mono endpoint (hands-free headsets, some USB speakers): downmix.
        for i in 0..frames {
            let m = ((*left.add(i) + *right.add(i)) * 0.5).clamp(-1.0, 1.0);
            match fmt {
                SampleFmt::F32 => *(dst as *mut f32).add(i) = m,
                SampleFmt::I24In32 => *(dst as *mut i32).add(i) = ((m * 8_388_607.0) as i32) << 8,
                SampleFmt::I16 => *(dst as *mut i16).add(i) = (m * 32_767.0) as i16,
            }
        }
        return;
    }
    match fmt {
        SampleFmt::F32 => {
            let dst = dst as *mut f32;
            for i in 0..frames {
                *dst.add(i * ch) = *left.add(i);
                *dst.add(i * ch + 1) = *right.add(i);
                for extra in 2..ch {
                    *dst.add(i * ch + extra) = 0.0;
                }
            }
        }
        SampleFmt::I24In32 => {
            let dst = dst as *mut i32;
            for i in 0..frames {
                let l = (*left.add(i)).clamp(-1.0, 1.0);
                let r = (*right.add(i)).clamp(-1.0, 1.0);
                *dst.add(i * ch) = ((l * 8_388_607.0) as i32) << 8;
                *dst.add(i * ch + 1) = ((r * 8_388_607.0) as i32) << 8;
                for extra in 2..ch {
                    *dst.add(i * ch + extra) = 0;
                }
            }
        }
        SampleFmt::I16 => {
            let dst = dst as *mut i16;
            for i in 0..frames {
                let l = (*left.add(i)).clamp(-1.0, 1.0);
                let r = (*right.add(i)).clamp(-1.0, 1.0);
                *dst.add(i * ch) = (l * 32_767.0) as i16;
                *dst.add(i * ch + 1) = (r * 32_767.0) as i16;
                for extra in 2..ch {
                    *dst.add(i * ch + extra) = 0;
                }
            }
        }
    }
}

pub fn run_render(p: RenderParams) {
    unsafe {
        let hr = CoInitializeEx(std::ptr::null(), COINIT_MULTITHREADED as u32);
        let owns_com = hr >= 0;
        let fail = |hr: HRESULT, p: &RenderParams, owns_com: bool| {
            p.init_result
                .store(if hr < 0 { hr } else { E_DRIVER }, Ordering::Release);
            p.thread_alive.store(false, Ordering::Release);
            if owns_com {
                CoUninitialize();
            }
        };

        // Start at the learned floor when one exists and still fits the ASIO
        // buffer geometry; otherwise at the probe period.
        let floor = PERIOD_FLOOR.load(Ordering::Acquire);
        let want0 =
            if floor > p.frames && floor <= p.asio_frames && p.asio_frames.is_multiple_of(floor) {
                floor
            } else {
                p.frames
            };
        let want_rate = if p.rate > 0 { Some(p.rate) } else { None };
        // Exclusive with an ASIO buffer bigger than the device minimum: try
        // running the device period AT the buffer first (ASIO4ALL's model) —
        // one event and one bufferSwitch per buffer, no helper thread, and
        // the render thread never preempts the host mid-callback. Measured in
        // Live 2026-10-07: aggregated 576 read 9% on Live's meter vs ~4% for
        // ASIO4ALL at 512, because Live's meter is wall time in the callback.
        // It's also lower latency (endpoint = one buffer, no pipeline). Only
        // taken when the device lands on exactly that period; otherwise fall
        // back to aggregation (shared mode always aggregates — its period is
        // pinned by the engine).
        // Hosts reopen the stream on every reset, and right after an
        // exclusive stream is released the endpoint can still answer
        // AUDCLNT_E_DEVICE_IN_USE for a few ms while the audio service
        // finishes tearing it down (seen 1 in 60 rapid cycles, 2026-10-23).
        // Retry that one error, briefly; anything else fails straight away.
        let open_retrying = |mode: u8, period: Option<u32>| -> Result<Session, HRESULT> {
            const AUDCLNT_E_DEVICE_IN_USE: HRESULT = 0x8889000Au32 as i32;
            let mut last = Err(E_DRIVER);
            for attempt in 0..8 {
                if attempt > 0 {
                    std::thread::sleep(std::time::Duration::from_millis(15));
                }
                last = open_mode(mode, period, want_rate);
                if !matches!(last, Err(AUDCLNT_E_DEVICE_IN_USE)) {
                    break;
                }
            }
            last
        };
        let mut direct = false;
        let mut session = 'open: {
            if p.mode == MODE_EXCLUSIVE && p.asio_frames > p.frames {
                if let Ok(s) = open_retrying(MODE_EXCLUSIVE, Some(p.asio_frames)) {
                    if s.frames == p.asio_frames && s.mode == MODE_EXCLUSIVE {
                        direct = true;
                        break 'open s;
                    }
                }
            }
            match open_retrying(p.mode, Some(want0)) {
                Ok(s) => {
                    if s.mode == MODE_EXCLUSIVE && p.asio_frames > s.frames {
                        // getLatencies promised the direct geometry before
                        // start; aggregation adds a buffer of pipeline.
                        (p.asio_message)(
                            K_ASIO_LATENCIES_CHANGED,
                            0,
                            std::ptr::null_mut(),
                            std::ptr::null_mut(),
                        );
                    }
                    s
                }
                Err(hr) => return fail(hr, &p, owns_com),
            }
        };
        // The device may legally answer with a different frame count than the
        // geometry negotiated at probe time (device or mode changed in
        // between). The bridge slices the ASIO buffer into whole periods —
        // refuse anything that doesn't divide it.
        if session.rate == 0
            || session.frames == 0
            || session.frames > p.asio_frames
            || !p.asio_frames.is_multiple_of(session.frames)
        {
            drop(session);
            return fail(E_DRIVER, &p, owns_com);
        }

        let _mmcss = enable_pro_audio_scheduling();

        // Capture is best-effort: failure downgrades to silent inputs and is
        // reported via input_state, never blocks the output path.
        // Ring geometry scales with the ASIO buffer: inputs are consumed in
        // asio_frames bursts, so priming and watermarks must too.
        let asio_usz = p.asio_frames.max(64) as usize;
        let reported_cadence = CAPTURE_PERIOD.load(Ordering::Acquire);
        let capture = if p.with_input {
            match open_capture(session.rate, session.mode == MODE_EXCLUSIVE) {
                Ok(c) => {
                    p.input_state.store(1, Ordering::Release);
                    Some(c)
                }
                Err(hr) => {
                    p.input_state.store(hr.min(-1), Ordering::Release);
                    None
                }
            }
        } else {
            None
        };
        // The host read getLatencies before start(). If the real capture
        // cadence differs from what the probe saw (exclusive mic refused at
        // start, or vice versa), tell it — it uses input latency to align
        // recordings. Still before IAudioClient::Start, so no deadline.
        if capture.is_some()
            && reported_cadence != 0
            && CAPTURE_PERIOD.load(Ordering::Acquire) != reported_cadence
        {
            (p.asio_message)(
                K_ASIO_LATENCIES_CHANGED,
                0,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            );
        }
        // Ring geometry follows the capture session's real channel count.
        let ring_ch = capture.as_ref().map_or(1, |c| (c.channels as usize).max(1));
        // Fill-level geometry, in frames, keyed to the capture packet cadence
        // (CAPTURE_PERIOD) rather than multiples of the ASIO buffer: inputs
        // are popped `asio` at a time, and the engine occasionally delivers
        // two packets merged (measured: 960-frame packets at a 480 cadence),
        // so the fill at a pop must survive a 2-cadence gap without dropping
        // below asio →
        //   target  = asio + 2 c     (pinned at the first pop; the fill at
        //                             pop then swings naturally over
        //                             [asio, asio + 2c] in exclusive, and
        //                             [target, target + c] in shared, where
        //                             packets land just ahead of the event)
        //   lo / hi = asio + 0.25 c / asio + 3 c   (drift-slip thresholds on
        //                             the slow average, outside both swings)
        // The old 2× / ½× / 4× ASIO-buffer scaling bottomed out and slipped
        // continuously once the buffer was smaller than a packet (k=1 @144
        // vs 480-frame engine packets), and at k=4 held ~2 extra buffers of
        // latency for nothing.
        let cadence = match CAPTURE_PERIOD.load(Ordering::Acquire) as usize {
            0 => session.frames as usize,
            c => c,
        };
        let geom = RingGeom {
            lo: asio_usz + cadence / 4,
            target: asio_usz + 2 * cadence,
            hi: asio_usz + 3 * cadence,
            cadence,
        };
        let ring_target = geom.target;
        let mut ring = Ring::new(8 * asio_usz.max(cadence), ring_ch);
        DIAG_PACKET_MAX.store(0, Ordering::Release);
        DIAG_PACKETS.store(0, Ordering::Release);
        DIAG_FILL_MIN.store(u32::MAX, Ordering::Release);
        DIAG_FILL_MAX.store(0, Ordering::Release);
        if capture.is_some() {
            for _ in 0..ring_target {
                ring.push_silence();
            }
        }
        // Capture and render clocks are never exactly the same rate in
        // practice (learned live: monitoring turned crackly after minutes as
        // the ring walked to a boundary). Keep the fill level in a window by
        // slipping at most one frame per round — inaudible, unlike the
        // boundary grind.

        // Aggregation pipeline primitives outlive device reopens; once the
        // helper exists it is the ONLY thread that calls bufferSwitch, so the
        // host never sees a concurrent callback.
        let fill_request = Arc::new(AtomicI32::new(-1));
        let fill_done = Arc::new(AtomicI32::new(-1));
        let fill_event = Arc::new(OwnedEvent(CreateEventW(
            std::ptr::null(),
            0,
            0,
            std::ptr::null(),
        )));
        // k > 1: a synchronous switch would give the host one period to
        // render k periods of audio (crackled at 1024 on the reference
        // machine). The helper runs bufferSwitch one ASIO buffer ahead:
        // the host fills half B while the device drains A.
        if p.asio_frames > p.frames {
            let running = p.running.clone();
            let request = fill_request.clone();
            let done = fill_done.clone();
            let event = fill_event.clone();
            let switch = p.buffer_switch;
            let keepalive = p.storage_keepalive.clone();
            std::thread::spawn(move || {
                let _mmcss = enable_pro_audio_scheduling();
                loop {
                    WaitForSingleObject(event.0, 250);
                    if !running.load(Ordering::Acquire) {
                        break;
                    }
                    let want = request.swap(-1, Ordering::AcqRel);
                    if want >= 0 {
                        switch(want, 1);
                        done.store(want, Ordering::Release);
                    }
                }
                drop(keepalive); // abandoned-callback safety, same as render
            });
        }

        // Some devices accept a small period at Initialize but cannot signal
        // events that fast (USB stacks batch ~10 ms): the stream then runs at
        // a fraction of realtime — choppy, distorted playback (Focusrite,
        // 2026-07-15). Prove throughput right after Start; while it falls
        // short, reopen at double the period. The ASIO buffer never changes —
        // only how many device periods feed it (k shrinks).
        let mut first_attempt = true;
        'attempts: loop {
            let dev_frames = session.frames;
            let frames = dev_frames as usize;
            let k = (p.asio_frames / dev_frames).max(1) as i32;
            let exclusive = session.mode == MODE_EXCLUSIVE;
            let timeout_ms = ((4 * 1000 * dev_frames as u64) / session.rate as u64).max(8) as u32;
            let pacer = session.timer_driven.then(Pacer::new);
            let ch = session.channels as usize;
            let bytes_per_sample = match session.fmt {
                SampleFmt::I16 => 2,
                _ => 4,
            };
            let mut index: i32 = 0;
            let mut sub: i32 = 0;
            // Deferred helper wake-up: half to request after the current
            // slice lands in the endpoint (-1 = none). See boundary comment.
            let mut kick: i32 = -1;

            // Pre-fill with silence so playback never starts on garbage.
            let mut data: *mut u8 = std::ptr::null_mut();
            if com_call!(
                session.render,
                IAudioRenderClientVtbl,
                GetBuffer,
                session.total_frames,
                &mut data
            ) >= 0
            {
                std::ptr::write_bytes(
                    data,
                    0,
                    session.total_frames as usize * ch * bytes_per_sample,
                );
                com_call!(
                    session.render,
                    IAudioRenderClientVtbl,
                    ReleaseBuffer,
                    session.total_frames,
                    0
                );
            }

            if k > 1 {
                // First half renders before Start(), where it has no deadline:
                // missing the very first period once permanently degraded a
                // device to every-other-period signaling (2026-07-15). Routed
                // through the helper so reopens can't race a live callback.
                if capture.is_some() {
                    fill_asio_inputs(&p, &mut ring, 0, &geom);
                }
                fill_done.store(-1, Ordering::Release);
                fill_request.store(0, Ordering::Release);
                SetEvent(fill_event.0);
                for _ in 0..500 {
                    if fill_done.load(Ordering::Acquire) == 0 {
                        break;
                    }
                    std::thread::sleep(std::time::Duration::from_millis(1));
                }
            }

            let hr = com_call!(session.client, IAudioClient3Vtbl, Start);
            if hr < 0 {
                drop(session);
                if first_attempt {
                    return fail(hr, &p, owns_com);
                }
                break 'attempts; // mid-stream reopen died; counters tell why
            }
            first_attempt = false;
            p.init_result.store(1, Ordering::Release);
            ACTIVE_PERIOD.store(dev_frames, Ordering::Release);
            ACTIVE_TIMER_DRIVEN.store(session.timer_driven, Ordering::Release);
            // Timer-driven keeps two periods queued, but a direct open at the
            // ASIO buffer writes right at the fill floor: measured on the M4
            // (2026-10-23) a sample waits ~one buffer there, ~two periods at
            // the minimum period. Report what was measured.
            ACTIVE_TOTAL.store(
                if direct && session.timer_driven {
                    dev_frames
                } else {
                    session.total_frames
                },
                Ordering::Release,
            );

            // Probation: prove the device sustains realtime at this period.
            let probation_ns =
                (4_000_000_000u64 * p.asio_frames as u64 / session.rate as u64).max(120_000_000);
            let mut probation = true;
            let attempt_t0 = qpc_nanos();
            let mut attempt_frames = 0u64;
            let mut escalate = false;
            let mut dead = false;
            // Timer-driven beat: one device period, in QPC nanoseconds.
            let period_ns = (dev_frames as u64 * 1_000_000_000 / session.rate.max(1) as u64) as i64;
            let mut next_due = qpc_nanos();

            // Real-time loop: no allocation, no logging; anomalies → atomics.
            while p.running.load(Ordering::Acquire) {
                let wait = if let Some(pacer) = &pacer {
                    // Timer-driven: wake on a steady beat (see the phase
                    // lock below), not when the queue happens to drop low —
                    // USB drivers drain it in 1 ms steps, which put the
                    // host's callbacks on a ragged 1 ms grid (1.6–4.1 ms at
                    // a 3 ms buffer on the M4, read by Live's meter as
                    // double CPU, 2026-10-23).
                    pacer.wait_until(next_due, timeout_ms);
                    WAIT_OBJECT_0
                } else {
                    WaitForSingleObject(session.event, timeout_ms)
                };
                if probation {
                    let elapsed = qpc_nanos().saturating_sub(attempt_t0);
                    if elapsed >= probation_ns {
                        // 100 = realtime; under 85 the device can't service
                        // this period. Escalate if a legal bigger one exists.
                        let expected = session.rate as u64 * elapsed / 1_000_000_000;
                        let next = dev_frames * 2;
                        if attempt_frames * 100 < expected * 85 {
                            if exclusive
                                && next <= p.asio_frames
                                && p.asio_frames.is_multiple_of(next)
                            {
                                escalate = true;
                                break;
                            }
                            probation = false; // nothing left to try; counters tell
                        } else {
                            probation = false;
                            // Fire host notices only when the floor is NEWLY
                            // discovered — a reopened stream landing on the
                            // cached floor must not re-fire (reset loop).
                            // A direct open at the buffer size is a choice,
                            // not an escalation: never record it as the floor
                            // (it would fire a latency notice / reset on every
                            // first start).
                            if !direct
                                && dev_frames > p.frames
                                && PERIOD_FLOOR.swap(dev_frames, Ordering::AcqRel) != dev_frames
                            {
                                // Escalation changed real latency. Hosts that
                                // honor kAsioLatenciesChanged (return 1)
                                // re-read getLatencies; for the rest, a reset
                                // reopens instantly at the cached floor and
                                // guarantees a fresh read.
                                let handled = (p.asio_message)(
                                    K_ASIO_LATENCIES_CHANGED,
                                    0,
                                    std::ptr::null_mut(),
                                    std::ptr::null_mut(),
                                );
                                if handled == 0 {
                                    (p.asio_message)(
                                        K_ASIO_RESET_REQUEST,
                                        0,
                                        std::ptr::null_mut(),
                                        std::ptr::null_mut(),
                                    );
                                }
                            }
                        }
                    }
                }
                if wait != WAIT_OBJECT_0 {
                    if wait == WAIT_TIMEOUT {
                        p.underruns.fetch_add(1, Ordering::AcqRel);
                        // A stall can be a yanked cable: probe the client —
                        // it answers AUDCLNT_E_DEVICE_INVALIDATED once the
                        // endpoint is gone. Never spin on a dead device (the
                        // host sees frozen callbacks as a hang).
                        let mut sz = 0u32;
                        if com_call!(session.client, IAudioClient3Vtbl, GetBufferSize, &mut sz) < 0
                        {
                            dead = true;
                            break;
                        }
                        continue; // transient stall; keep listening, stay killable
                    }
                    break; // wait failed outright — event handle died
                }

                // Exclusive event streams hand over exactly one period per event
                // (GetCurrentPadding is meaningless there); shared streams may
                // have room for several.
                let mut rounds = if exclusive && !session.timer_driven {
                    1usize
                } else {
                    let mut padding = 0u32;
                    if com_call!(
                        session.client,
                        IAudioClient3Vtbl,
                        GetCurrentPadding,
                        &mut padding
                    ) < 0
                    {
                        dead = true;
                        break; // device invalidated (unplugged / format change)
                    }
                    if session.timer_driven && padding == 0 {
                        // The queue ran dry before we topped it up: the device
                        // played silence. (Event-driven streams report this
                        // as a missed event instead.)
                        p.underruns.fetch_add(1, Ordering::AcqRel);
                    }
                    if session.timer_driven {
                        // One period per beat, always — the queue may sit a
                        // USB step (1 ms) above target for a moment; skipping
                        // the beat for that put the callbacks back on a
                        // ragged grid. Phase lock: on a perfect beat exactly
                        // one period has drained, so the queue reads
                        // total − period; nudge the beat by 1/16 of the error
                        // per beat — a slow PLL that rides over the 1 ms USB
                        // steps but tracks the device clock.
                        let now = qpc_nanos() as i64;
                        let total = session.total_frames as i64;
                        let pad = padding as i64;
                        let f = frames as i64;
                        let err_frames = pad - (total - dev_frames as i64);
                        let adj = (err_frames * period_ns / dev_frames.max(1) as i64 / 16)
                            .clamp(-period_ns / 4, period_ns / 4);
                        let room = (session.capacity as i64 - pad).max(0) / f.max(1);
                        let want = if pad + f > total + f / 2 {
                            0 // device well behind the beat: let it drain
                        } else if pad < total - 2 * f {
                            2 // we fell behind (preempted): catch up once
                        } else {
                            1
                        };
                        let n = want.min(room);
                        let mut due = next_due as i64;
                        if n == 0 {
                            due = now + period_ns / 4; // re-check soon, no callback
                        } else {
                            due += period_ns + adj;
                            if due < now - 2 * period_ns {
                                due = now + period_ns; // stalled: re-anchor
                            }
                        }
                        next_due = due.max(0) as u64;
                        n as usize
                    } else {
                        (session.total_frames.saturating_sub(padding) as usize) / frames
                    }
                };

                while rounds > 0 {
                    if !p.running.load(Ordering::Acquire) {
                        break;
                    }
                    // Drain every period so device packets never back up, even
                    // though the host only sees them once per ASIO buffer.
                    if let Some(cap) = &capture {
                        drain_capture(cap, &mut ring);
                    }
                    if k == 1 {
                        // Direct path: switch and copy in the same round — the
                        // host's budget is the period, which equals its buffer.
                        if capture.is_some() {
                            fill_asio_inputs(&p, &mut ring, index, &geom);
                        }
                        // Host reads inputs and fills outputs during this call.
                        (p.buffer_switch)(index, 1);
                    } else if sub == 0 {
                        if fill_done.load(Ordering::Acquire) != index {
                            // Host hasn't finished this half: play one period of
                            // silence instead of a torn buffer, retry next event.
                            let mut data: *mut u8 = std::ptr::null_mut();
                            if com_call!(
                                session.render,
                                IAudioRenderClientVtbl,
                                GetBuffer,
                                dev_frames,
                                &mut data
                            ) < 0
                            {
                                dead = true;
                                break;
                            }
                            std::ptr::write_bytes(data, 0, frames * ch * bytes_per_sample);
                            com_call!(
                                session.render,
                                IAudioRenderClientVtbl,
                                ReleaseBuffer,
                                dev_frames,
                                0
                            );
                            p.late_switches.fetch_add(1, Ordering::AcqRel);
                            p.sample_pos.fetch_add(frames as u64, Ordering::AcqRel);
                            p.sample_qpc.store(qpc_nanos(), Ordering::Release);
                            attempt_frames += frames as u64;
                            rounds -= 1;
                            continue;
                        }
                        // This half is ready to stream; hand the other one to the
                        // host — it has the whole ASIO buffer duration to render.
                        // The wake-up is deferred until this round's slice is in
                        // the endpoint: SetEvent immediately hands the core to the
                        // boosted helper, and the device drains dry while the host
                        // renders (measured: halved the event cadence).
                        if capture.is_some() {
                            fill_asio_inputs(&p, &mut ring, index ^ 1, &geom);
                        }
                        kick = index ^ 1;
                    }

                    let mut data: *mut u8 = std::ptr::null_mut();
                    if com_call!(
                        session.render,
                        IAudioRenderClientVtbl,
                        GetBuffer,
                        dev_frames,
                        &mut data
                    ) < 0
                    {
                        dead = true;
                        break;
                    }
                    let off = sub as usize * frames;
                    write_frames(
                        data,
                        p.asio_bufs[index as usize].add(off),
                        p.asio_bufs[2 + index as usize].add(off),
                        frames,
                        ch,
                        session.fmt,
                    );
                    com_call!(
                        session.render,
                        IAudioRenderClientVtbl,
                        ReleaseBuffer,
                        dev_frames,
                        0
                    );

                    if kick >= 0 {
                        fill_request.store(kick, Ordering::Release);
                        SetEvent(fill_event.0);
                        kick = -1;
                    }
                    p.sample_pos.fetch_add(frames as u64, Ordering::AcqRel);
                    p.sample_qpc.store(qpc_nanos(), Ordering::Release);
                    attempt_frames += frames as u64;
                    sub += 1;
                    if sub == k {
                        sub = 0;
                        index ^= 1;
                    }
                    rounds -= 1;
                }
                if dead {
                    break;
                }
            }

            com_call!(session.client, IAudioClient3Vtbl, Stop);
            if dead && p.running.load(Ordering::Acquire) {
                // Device disappeared mid-stream. Ask the host to reopen us —
                // the fresh probe lands on whatever device is default now.
                drop(session);
                (p.asio_message)(
                    K_ASIO_RESET_REQUEST,
                    0,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                );
                break 'attempts;
            }
            if !escalate || !p.running.load(Ordering::Acquire) {
                drop(session);
                break 'attempts;
            }
            // Reopen at double the period; the ASIO contract is untouched.
            let next = dev_frames * 2;
            let same_rate = session.rate;
            drop(session);
            session = match open_mode(p.mode, Some(next), Some(same_rate)) {
                Ok(s)
                    if s.rate == same_rate
                        && s.frames <= p.asio_frames
                        && s.frames > 0
                        && p.asio_frames.is_multiple_of(s.frames) =>
                {
                    s
                }
                Ok(s) => {
                    drop(s);
                    break 'attempts; // geometry no longer bridgeable
                }
                Err(_) => break 'attempts, // device gone mid-stream
            };
        }

        drop(p.storage_keepalive);
        if owns_com {
            CoUninitialize();
        }
        p.thread_alive.store(false, Ordering::Release);
    }
}

#[cfg(test)]
mod tests {
    use super::Ring;

    #[test]
    fn ring_frames_come_back_in_order_per_channel() {
        let mut r = Ring::new(4, 3);
        for f in 0..3 {
            let s = r.claim_tail();
            for c in 0..3 {
                r.data[s + c] = (f * 10 + c) as f32;
            }
            for c in 0..3 {
                r.last[c] = r.data[s + c];
            }
        }
        for f in 0..3 {
            let s = r.pop_start().expect("frame");
            for c in 0..3 {
                assert_eq!(r.data[s + c], (f * 10 + c) as f32);
            }
        }
        assert!(r.pop_start().is_none());
    }

    #[test]
    fn ring_overflow_evicts_oldest_frame() {
        let mut r = Ring::new(2, 2);
        for f in 0..3 {
            let s = r.claim_tail();
            r.data[s] = f as f32;
            r.data[s + 1] = -(f as f32);
        }
        assert_eq!(r.len, 2);
        let s = r.pop_start().unwrap();
        assert_eq!((r.data[s], r.data[s + 1]), (1.0, -1.0)); // frame 0 evicted
    }

    #[test]
    fn ring_dup_last_repeats_newest_frame() {
        let mut r = Ring::new(4, 2);
        let s = r.claim_tail();
        r.data[s] = 7.0;
        r.data[s + 1] = 8.0;
        r.last.copy_from_slice(&[7.0, 8.0]);
        r.dup_last();
        assert_eq!(r.len, 2);
        r.pop_drop();
        let s = r.pop_start().unwrap();
        assert_eq!((r.data[s], r.data[s + 1]), (7.0, 8.0));
    }

    #[test]
    fn bulk_push_pop_wraps_and_keeps_order() {
        let mut r = Ring::new(5, 2);
        // Offset the head so the bulk push wraps.
        for _ in 0..3 {
            r.push_silence();
        }
        for _ in 0..3 {
            r.pop_drop();
        }
        r.push_frames(4, |span, start| {
            for (i, [l, r]) in span.as_chunks_mut::<2>().0.iter_mut().enumerate() {
                *l = (start + i) as f32;
                *r = -((start + i) as f32);
            }
        });
        assert_eq!(r.len, 4);
        assert_eq!(r.last, vec![3.0, -3.0]);
        let mut seen = Vec::new();
        let got = r.pop_frames(4, |span, off| {
            for (i, [l, r]) in span.as_chunks::<2>().0.iter().enumerate() {
                seen.push((off + i, *l, *r));
            }
        });
        assert_eq!(got, 4);
        let want: Vec<_> = (0..4).map(|i| (i, i as f32, -(i as f32))).collect();
        assert_eq!(seen, want);
    }

    #[test]
    fn bulk_push_overflow_keeps_newest() {
        let mut r = Ring::new(3, 1);
        r.push_frames(5, |span, start| {
            for (i, v) in span.iter_mut().enumerate() {
                *v = (start + i) as f32;
            }
        });
        assert_eq!(r.len, 3);
        let mut seen = Vec::new();
        r.pop_frames(3, |span, _| seen.extend_from_slice(span));
        assert_eq!(seen, vec![2.0, 3.0, 4.0]);
        assert_eq!(r.pop_frames(1, |_, _| {}), 0);
    }

    #[test]
    fn ring_silence_zeroes_all_channels() {
        let mut r = Ring::new(2, 4);
        let s = r.claim_tail();
        for c in 0..4 {
            r.data[s + c] = 9.0;
        }
        r.pop_drop();
        r.push_silence();
        let s = r.pop_start().unwrap();
        assert_eq!(&r.data[s..s + 4], &[0.0; 4]);
    }
}
