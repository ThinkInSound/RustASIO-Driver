//! Minimal hand-rolled WASAPI layer (shared mode via IAudioClient3).
//!
//! windows-sys deliberately ships no COM interface vtables, so the four
//! interfaces used here are declared manually — same discipline as the
//! IASIO vtable in lib.rs: slot order is ABI, do not touch.

#![allow(non_snake_case)]

use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU64, Ordering};
use std::sync::Arc;

use windows_sys::core::GUID;
use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, WAIT_OBJECT_0, WAIT_TIMEOUT};
use windows_sys::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, COINIT_MULTITHREADED,
};
use windows_sys::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};
use windows_sys::Win32::System::Threading::{
    CreateEventW, GetCurrentThread, SetThreadPriority, WaitForSingleObject,
    THREAD_PRIORITY_TIME_CRITICAL,
};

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
const KSDATAFORMAT_SUBTYPE_IEEE_FLOAT: GUID = GUID {
    data1: 0x00000003,
    data2: 0x0000,
    data3: 0x0010,
    data4: [0x80, 0x00, 0x00, 0xAA, 0x00, 0x38, 0x9B, 0x71],
};

const E_DRIVER: HRESULT = 0x80004005u32 as i32; // generic failure marker
const CLSCTX_ALL: u32 = 0x17;
const E_RENDER: i32 = 0; // eRender
const E_CONSOLE: i32 = 0; // eConsole role
const AUDCLNT_STREAMFLAGS_EVENTCALLBACK: u32 = 0x0004_0000;
const WAVE_FORMAT_IEEE_FLOAT: u16 = 3;
const WAVE_FORMAT_EXTENSIBLE: u16 = 0xFFFE;

#[repr(C)]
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
    QueryInterface: unsafe extern "system" fn(*mut c_void, *const GUID, *mut *mut c_void) -> HRESULT,
    AddRef: unsafe extern "system" fn(*mut c_void) -> u32,
    Release: unsafe extern "system" fn(*mut c_void) -> u32,
}

#[repr(C)]
struct IMMDeviceEnumeratorVtbl {
    iunk: IUnknownPrefix,
    EnumAudioEndpoints: Unused,
    GetDefaultAudioEndpoint:
        unsafe extern "system" fn(*mut c_void, i32, i32, *mut *mut c_void) -> HRESULT,
    // remaining slots unused
}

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
    // remaining slots unused
}

#[repr(C)]
struct IAudioClient3Vtbl {
    iunk: IUnknownPrefix,
    Initialize: Unused,
    GetBufferSize: unsafe extern "system" fn(*mut c_void, *mut u32) -> HRESULT,
    GetStreamLatency: Unused,
    GetCurrentPadding: unsafe extern "system" fn(*mut c_void, *mut u32) -> HRESULT,
    IsFormatSupported: Unused,
    GetMixFormat: unsafe extern "system" fn(*mut c_void, *mut *mut WaveFormatEx) -> HRESULT,
    GetDevicePeriod: Unused,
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
    event: HANDLE,
    total_frames: u32,
    period_frames: u32,
    channels: u16,
    rate: u32,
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

/// Open the default render endpoint in shared mode at the device's minimum
/// IAudioClient3 engine period. Returns the failing HRESULT on error.
unsafe fn open_shared(want_period: Option<u32>) -> Result<Session, HRESULT> {
    let mut enumerator: *mut c_void = std::ptr::null_mut();
    let hr = CoCreateInstance(
        &CLSID_MM_DEVICE_ENUMERATOR,
        std::ptr::null_mut(),
        CLSCTX_ALL,
        &IID_IMM_DEVICE_ENUMERATOR,
        &mut enumerator,
    );
    if hr < 0 {
        return Err(hr);
    }

    let mut device: *mut c_void = std::ptr::null_mut();
    let hr = com_call!(enumerator, IMMDeviceEnumeratorVtbl, GetDefaultAudioEndpoint,
        E_RENDER, E_CONSOLE, &mut device);
    release(enumerator);
    if hr < 0 {
        return Err(hr);
    }

    let mut client: *mut c_void = std::ptr::null_mut();
    let hr = com_call!(device, IMMDeviceVtbl, Activate,
        &IID_IAUDIO_CLIENT3, CLSCTX_ALL, std::ptr::null_mut(), &mut client);
    release(device);
    if hr < 0 {
        return Err(hr);
    }

    let mut fmt: *mut WaveFormatEx = std::ptr::null_mut();
    let hr = com_call!(client, IAudioClient3Vtbl, GetMixFormat, &mut fmt);
    if hr < 0 {
        release(client);
        return Err(hr);
    }
    let f = &*fmt;
    let is_float = f.format_tag == WAVE_FORMAT_IEEE_FLOAT
        || (f.format_tag == WAVE_FORMAT_EXTENSIBLE
            && crate::guid_eq(&f.sub_format, &KSDATAFORMAT_SUBTYPE_IEEE_FLOAT)
            && f.bits_per_sample == 32);
    if !is_float || f.channels < 2 {
        CoTaskMemFree(fmt as *const c_void);
        release(client);
        return Err(E_DRIVER); // mix format we don't speak (float32 expected)
    }

    let (mut def, mut fund, mut min, mut max) = (0u32, 0u32, 0u32, 0u32);
    let hr = com_call!(client, IAudioClient3Vtbl, GetSharedModeEnginePeriod,
        fmt as *const WaveFormatEx, &mut def, &mut fund, &mut min, &mut max);
    if hr < 0 {
        CoTaskMemFree(fmt as *const c_void);
        release(client);
        return Err(hr);
    }
    // Honor a caller-pinned period when it is still legal, else the minimum.
    let period = match want_period {
        Some(p) if p >= min && p <= max && fund != 0 && (p - min) % fund == 0 => p,
        _ => min,
    };

    let hr = com_call!(client, IAudioClient3Vtbl, InitializeSharedAudioStream,
        AUDCLNT_STREAMFLAGS_EVENTCALLBACK, period, fmt as *const WaveFormatEx,
        std::ptr::null());
    let channels = f.channels;
    let rate = f.samples_per_sec;
    CoTaskMemFree(fmt as *const c_void);
    if hr < 0 {
        release(client);
        return Err(hr);
    }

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

    let mut total = 0u32;
    let hr = com_call!(client, IAudioClient3Vtbl, GetBufferSize, &mut total);
    if hr < 0 {
        CloseHandle(event);
        release(client);
        return Err(hr);
    }

    let mut render: *mut c_void = std::ptr::null_mut();
    let hr = com_call!(client, IAudioClient3Vtbl, GetService,
        &IID_IAUDIO_RENDER_CLIENT, &mut render);
    if hr < 0 {
        CloseHandle(event);
        release(client);
        return Err(hr);
    }

    Ok(Session {
        client,
        render,
        event,
        total_frames: total,
        period_frames: period,
        channels,
        rate,
    })
}

pub struct DeviceInfo {
    pub rate: u32,
    pub period_frames: u32,
}

/// Cheap discovery for init()/getBufferSize(): what rate and period would a
/// stream get right now? Runs on the host thread; COM may already be up.
pub fn probe() -> Result<DeviceInfo, HRESULT> {
    unsafe {
        let hr = CoInitializeEx(std::ptr::null(), COINIT_MULTITHREADED as u32);
        // S_OK/S_FALSE/RPC_E_CHANGED_MODE all mean COM is usable here.
        let owns_com = hr == 0; // S_OK means we should balance with CoUninitialize
        let result = open_shared(None).map(|s| DeviceInfo {
            rate: s.rate,
            period_frames: s.period_frames,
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
    /// 0 = pending, 1 = ok, negative = failing HRESULT
    pub init_result: Arc<AtomicI32>,
    pub underruns: Arc<AtomicU64>,
    pub buffer_switch: unsafe extern "system" fn(i32, i32),
    /// (left half0, left half1, right half0, right half1) raw ASIO buffers
    pub asio_bufs: [*const f32; 4],
    pub frames: u32,
    /// keeps the ASIO buffer memory alive as long as this thread can run
    pub storage_keepalive: Arc<Vec<Box<[f32]>>>,
}
unsafe impl Send for RenderParams {}

fn enable_pro_audio_scheduling() {
    unsafe {
        // MMCSS lives in avrt.dll; load dynamically and fall back quietly.
        let avrt = LoadLibraryW(crate::wide("avrt.dll").as_ptr());
        if !avrt.is_null() {
            if let Some(f) = GetProcAddress(avrt, c"AvSetMmThreadCharacteristicsW".as_ptr() as _) {
                type AvSet = unsafe extern "system" fn(*const u16, *mut u32) -> HANDLE;
                let av_set: AvSet = std::mem::transmute(f);
                let mut task_index = 0u32;
                if !av_set(crate::wide("Pro Audio").as_ptr(), &mut task_index).is_null() {
                    return;
                }
            }
        }
        SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_TIME_CRITICAL);
    }
}

pub fn run_render(p: RenderParams) {
    unsafe {
        let hr = CoInitializeEx(std::ptr::null(), COINIT_MULTITHREADED as u32);
        let owns_com = hr >= 0;

        let session = match open_shared(Some(p.frames)) {
            Ok(s) => s,
            Err(hr) => {
                p.init_result.store(if hr < 0 { hr } else { E_DRIVER }, Ordering::Release);
                p.thread_alive.store(false, Ordering::Release);
                if owns_com {
                    CoUninitialize();
                }
                return;
            }
        };
        // The device may legally hand us a different period than the ASIO
        // buffer (device changed between probe and start). M3a keeps the
        // bridge 1:1 and refuses the mismatch instead of re-buffering.
        if session.period_frames != p.frames || session.rate == 0 {
            p.init_result.store(E_DRIVER, Ordering::Release);
            p.thread_alive.store(false, Ordering::Release);
            drop(session);
            if owns_com {
                CoUninitialize();
            }
            return;
        }

        enable_pro_audio_scheduling();

        // Pre-fill the whole endpoint buffer with silence so playback never
        // starts on garbage.
        let ch = session.channels as usize;
        let mut data: *mut u8 = std::ptr::null_mut();
        if com_call!(session.render, IAudioRenderClientVtbl, GetBuffer,
            session.total_frames, &mut data) >= 0
        {
            std::ptr::write_bytes(data, 0, session.total_frames as usize * ch * 4);
            com_call!(session.render, IAudioRenderClientVtbl, ReleaseBuffer,
                session.total_frames, 0);
        }

        let hr = com_call!(session.client, IAudioClient3Vtbl, Start);
        if hr < 0 {
            p.init_result.store(hr, Ordering::Release);
            p.thread_alive.store(false, Ordering::Release);
            drop(session);
            if owns_com {
                CoUninitialize();
            }
            return;
        }
        p.init_result.store(1, Ordering::Release);

        let timeout_ms = ((4 * 1000 * p.frames as u64) / session.rate as u64).max(8) as u32;
        let frames = p.frames as usize;
        let mut index: i32 = 0;

        // Real-time loop: no allocation, no logging; anomalies go to atomics.
        while p.running.load(Ordering::Acquire) {
            let wait = WaitForSingleObject(session.event, timeout_ms);
            if wait != WAIT_OBJECT_0 {
                if wait == WAIT_TIMEOUT {
                    p.underruns.fetch_add(1, Ordering::AcqRel);
                    continue; // device stalled; keep listening, stay killable
                }
                break; // wait failed outright — event handle died
            }

            let mut padding = 0u32;
            if com_call!(session.client, IAudioClient3Vtbl, GetCurrentPadding, &mut padding) < 0 {
                break; // device invalidated (unplugged / format change)
            }
            let mut avail = session.total_frames.saturating_sub(padding) as usize;

            while avail >= frames {
                if !p.running.load(Ordering::Acquire) {
                    break;
                }
                // Host fills the ASIO half-buffers during this call.
                (p.buffer_switch)(index, 1);

                let mut data: *mut u8 = std::ptr::null_mut();
                if com_call!(session.render, IAudioRenderClientVtbl, GetBuffer,
                    p.frames, &mut data) < 0
                {
                    avail = 0;
                    break;
                }
                let dst = data as *mut f32;
                let left = p.asio_bufs[index as usize];
                let right = p.asio_bufs[2 + index as usize];
                for i in 0..frames {
                    *dst.add(i * ch) = *left.add(i);
                    *dst.add(i * ch + 1) = *right.add(i);
                    for extra in 2..ch {
                        *dst.add(i * ch + extra) = 0.0;
                    }
                }
                com_call!(session.render, IAudioRenderClientVtbl, ReleaseBuffer, p.frames, 0);

                p.sample_pos.fetch_add(frames as u64, Ordering::AcqRel);
                index ^= 1;
                avail -= frames;
            }
        }

        com_call!(session.client, IAudioClient3Vtbl, Stop);
        drop(session);
        drop(p.storage_keepalive);
        if owns_com {
            CoUninitialize();
        }
        p.thread_alive.store(false, Ordering::Release);
    }
}
