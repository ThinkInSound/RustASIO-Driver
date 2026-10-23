// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 ThinkInSound

//! Native control panel: output device / mode / buffer pickers that write
//! %USERPROFILE%\RustASIO.toml. The config watcher sees the edit and fires
//! kAsioResetRequest, so Apply takes effect in the host within ~1 s — same
//! pattern as hand-editing the file, one code path for both.
//!
//! Runs on its own thread (a blocking panel froze Ableton's UI thread) with
//! a plain message loop; PANEL_OPEN in lib.rs guarantees a single instance.

#![allow(non_snake_case)]

use std::ffi::c_void;
use std::sync::Mutex;

use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows_sys::Win32::Graphics::Gdi::{GetStockObject, DEFAULT_GUI_FONT};
use windows_sys::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetMessageW,
    IsDialogMessageW, KillTimer, LoadCursorW, PostQuitMessage, RegisterClassW, SendMessageW,
    SetForegroundWindow, SetTimer, SetWindowTextW, ShowWindow, TranslateMessage, CBS_DROPDOWNLIST,
    CB_ADDSTRING, CB_GETCURSEL, CB_SETCURSEL, IDC_ARROW, MSG, SW_SHOW, WM_CLOSE, WM_COMMAND,
    WM_DESTROY, WM_SETFONT, WM_TIMER, WNDCLASSW, WS_CAPTION, WS_CHILD, WS_OVERLAPPED, WS_SYSMENU,
    WS_TABSTOP, WS_VISIBLE, WS_VSCROLL,
};

use crate::wide;

const IDC_OK: usize = 1;
const IDC_CANCEL: usize = 2;
const IDC_APPLY: usize = 3;
const COLOR_BTNFACE: usize = 15;

/// Live panel state (single instance — guarded by PANEL_OPEN in lib.rs).
/// HWNDs stored as usize so the Mutex stays Send.
struct State {
    status: usize,
    device: usize,
    input: usize,
    mode: usize,
    buffer: usize,
    names: Vec<String>,
    input_names: Vec<String>,
    period: i32,
    /// Combo index the Mode dropdown opened with — `period` above was
    /// probed for THIS mode. If the user picks a different mode in the
    /// same panel session, the buffer combo's multiplier (computed from
    /// that now-stale period) no longer names a legal size for the new
    /// mode's real period, so apply_from_controls must not send it.
    opened_mode_idx: usize,
}

const REFRESH_TIMER: usize = 1;
static STATE: Mutex<Option<State>> = Mutex::new(None);

fn apply_from_controls() {
    let st = STATE.lock().ok();
    let Some(Some(s)) = st.as_deref() else { return };
    unsafe {
        let di = SendMessageW(s.device as HWND, CB_GETCURSEL, 0, 0);
        let ii = SendMessageW(s.input as HWND, CB_GETCURSEL, 0, 0);
        let mi = SendMessageW(s.mode as HWND, CB_GETCURSEL, 0, 0).clamp(0, 2) as usize;
        let bi = SendMessageW(s.buffer as HWND, CB_GETCURSEL, 0, 0).clamp(0, 2) as usize;
        // index 0 = "(Windows default)" → drop the key entirely
        let device = if di > 0 {
            s.names.get(di as usize - 1).map(|s| s.as_str())
        } else {
            None
        };
        // input combo: 0 = default (no key), 1 = disabled ("none"), 2.. = endpoints
        let input = match ii {
            1 => Some("none"),
            i if i > 1 => s.input_names.get(i as usize - 2).map(|s| s.as_str()),
            _ => None,
        };
        let mode = ["auto", "exclusive", "shared"][mi];
        // The buffer combo's multiplier was computed against the period
        // this panel probed at open time. Switching mode in the same
        // session makes that period stale — a different mode can (and
        // usually does) run at a different period, so the absolute frame
        // count would no longer be a legal 1x/2x/4x of anything and
        // createBuffers would reject it (symptom: buffer silently stuck
        // at the new mode's 1x default). Omit it instead and let the
        // engine's own default apply; the buffer picker is only trustworthy
        // for the mode the panel was opened with.
        let buffer = if mi == s.opened_mode_idx {
            Some(s.period * [1, 2, 4][bi])
        } else {
            None
        };
        crate::write_user_config(device, input, mode, buffer);
    }
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    match msg {
        WM_COMMAND => {
            match w & 0xFFFF {
                IDC_OK => {
                    apply_from_controls();
                    DestroyWindow(hwnd);
                }
                IDC_APPLY => apply_from_controls(),
                IDC_CANCEL => {
                    DestroyWindow(hwnd);
                }
                _ => {}
            }
            0
        }
        WM_TIMER => {
            // Live status: device info lands ~1 s after an Apply once the
            // host reopens the driver; counters tick while streaming.
            let status = STATE.lock().ok().and_then(|s| s.as_ref().map(|s| s.status));
            if let Some(h) = status {
                let text = crate::panel_status_text();
                SetWindowTextW(h as HWND, wide(&text).as_ptr());
            }
            0
        }
        WM_CLOSE => {
            DestroyWindow(hwnd);
            0
        }
        WM_DESTROY => {
            KillTimer(hwnd, REFRESH_TIMER);
            PostQuitMessage(0);
            0
        }
        _ => DefWindowProcW(hwnd, msg, w, l),
    }
}

/// Build, run, and tear down the panel. Blocks until the window closes —
/// call from the dedicated panel thread only.
#[allow(clippy::too_many_arguments)]
pub fn show(
    status: &str,
    names: Vec<String>,
    input_names: Vec<String>,
    period: i32,
    current_device: &str,
    current_input: &str,
    current_mode: u8,
    current_buffer: i32,
) {
    unsafe {
        // Layout is fixed 96-DPI pixels. Hosts like Ableton are per-monitor
        // DPI aware, and this thread would inherit that — on a 150%/200%
        // display the panel came out tiny. Opting this thread (only) out
        // lets Windows scale the whole window; GDISCALED keeps text crisp.
        // Resolved at run time: SetThreadDpiAwarenessContext only exists on
        // Windows 10 1607+, and a missing static import would stop the whole
        // DLL from loading ("driver not present" in every host) on older
        // builds. GDISCALED (1809+) simply returns 0 where unsupported.
        let user32 = GetModuleHandleW(wide("user32.dll").as_ptr());
        if !user32.is_null() {
            if let Some(f) = GetProcAddress(user32, c"SetThreadDpiAwarenessContext".as_ptr() as _) {
                type SetCtx = unsafe extern "system" fn(isize) -> isize;
                let set_ctx: SetCtx = std::mem::transmute(f);
                set_ctx(-5); // DPI_AWARENESS_CONTEXT_UNAWARE_GDISCALED
            }
        }
        let hinst = GetModuleHandleW(std::ptr::null());
        let class_name = wide("RustASIOPanel");
        let wc = WNDCLASSW {
            style: 0,
            lpfnWndProc: Some(wndproc),
            cbClsExtra: 0,
            cbWndExtra: 0,
            hInstance: hinst,
            hIcon: std::ptr::null_mut(),
            hCursor: LoadCursorW(std::ptr::null_mut(), IDC_ARROW),
            hbrBackground: (COLOR_BTNFACE + 1) as *mut c_void,
            lpszMenuName: std::ptr::null(),
            lpszClassName: class_name.as_ptr(),
        };
        RegisterClassW(&wc); // second registration fails harmlessly

        let hwnd = CreateWindowExW(
            0,
            class_name.as_ptr(),
            wide("RustASIO by ThinkInSound").as_ptr(),
            WS_OVERLAPPED | WS_CAPTION | WS_SYSMENU,
            120,
            120,
            500,
            418,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            hinst,
            std::ptr::null(),
        );
        if hwnd.is_null() {
            return;
        }

        let font = GetStockObject(DEFAULT_GUI_FONT);
        let set_font = |h: HWND| {
            SendMessageW(h, WM_SETFONT, font as usize, 1);
        };
        let mk = |class: &str, text: &str, style: u32, x, y, w, h, id: usize| {
            CreateWindowExW(
                0,
                wide(class).as_ptr(),
                wide(text).as_ptr(),
                WS_CHILD | WS_VISIBLE | style,
                x,
                y,
                w,
                h,
                hwnd,
                id as *mut c_void,
                hinst,
                std::ptr::null(),
            )
        };

        let status_ctl = mk("STATIC", status, 0, 12, 10, 460, 124, 0);
        let l1 = mk("STATIC", "Output device", 0, 12, 144, 120, 20, 0);
        let device = mk(
            "COMBOBOX",
            "",
            WS_TABSTOP | WS_VSCROLL | CBS_DROPDOWNLIST as u32,
            140,
            140,
            330,
            240,
            0,
        );
        let l_in = mk("STATIC", "Input device", 0, 12, 176, 120, 20, 0);
        let input = mk(
            "COMBOBOX",
            "",
            WS_TABSTOP | WS_VSCROLL | CBS_DROPDOWNLIST as u32,
            140,
            172,
            330,
            240,
            0,
        );
        let l2 = mk("STATIC", "Mode", 0, 12, 208, 120, 20, 0);
        let mode = mk(
            "COMBOBOX",
            "",
            WS_TABSTOP | CBS_DROPDOWNLIST as u32,
            140,
            204,
            330,
            140,
            0,
        );
        let l3 = mk("STATIC", "Buffer size", 0, 12, 240, 120, 20, 0);
        let buffer = mk(
            "COMBOBOX",
            "",
            WS_TABSTOP | CBS_DROPDOWNLIST as u32,
            140,
            236,
            330,
            140,
            0,
        );
        let note = mk(
            "STATIC",
            "Exclusive mode only blocks other apps if this device matches \
             Windows' own default output (Settings \u{2192} Sound \u{2192} Output).",
            0,
            12,
            266,
            460,
            30,
            0,
        );
        let b_ok = mk("BUTTON", "OK", WS_TABSTOP, 200, 306, 80, 26, IDC_OK);
        let b_apply = mk("BUTTON", "Apply", WS_TABSTOP, 290, 306, 80, 26, IDC_APPLY);
        let b_cancel = mk("BUTTON", "Cancel", WS_TABSTOP, 380, 306, 80, 26, IDC_CANCEL);
        for h in [
            status_ctl, l1, device, l_in, input, l2, mode, l3, buffer, note, b_ok, b_apply,
            b_cancel,
        ] {
            set_font(h);
        }

        let add = |combo: HWND, text: &str| {
            SendMessageW(combo, CB_ADDSTRING, 0, wide(text).as_ptr() as LPARAM);
        };

        add(device, "(Windows default)");
        let mut dev_sel = 0usize;
        let mut dev_score = 0u8;
        for (i, n) in names.iter().enumerate() {
            add(device, n);
            if !current_device.is_empty() {
                let s = crate::wasapi::match_score(n, current_device);
                if s > dev_score {
                    dev_score = s;
                    dev_sel = i + 1;
                }
            }
        }
        SendMessageW(device, CB_SETCURSEL, dev_sel, 0);

        add(input, "(Windows default)");
        add(input, "(disabled)");
        let mut in_sel = if current_input.eq_ignore_ascii_case("none") {
            1
        } else {
            0
        };
        let mut in_score = 0u8;
        for (i, n) in input_names.iter().enumerate() {
            add(input, n);
            if in_sel != 1 && !current_input.is_empty() {
                let s = crate::wasapi::match_score(n, current_input);
                if s > in_score {
                    in_score = s;
                    in_sel = i + 2;
                }
            }
        }
        SendMessageW(input, CB_SETCURSEL, in_sel, 0);

        for m in ["auto (exclusive, shared fallback)", "exclusive", "shared"] {
            add(mode, m);
        }
        let opened_mode_idx = match current_mode {
            crate::wasapi::MODE_EXCLUSIVE => 1,
            crate::wasapi::MODE_SHARED => 2,
            _ => 0,
        };
        SendMessageW(mode, CB_SETCURSEL, opened_mode_idx, 0);

        let rate =
            f64::from_bits(crate::SAMPLE_RATE_BITS.load(std::sync::atomic::Ordering::Acquire));
        let mut buf_sel = 0usize;
        for (i, k) in [1i32, 2, 4].iter().enumerate() {
            let frames = period * k;
            add(
                buffer,
                &format!(
                    "{} samples ({:.1} ms)",
                    frames,
                    frames as f64 / rate * 1000.0
                ),
            );
            if frames == current_buffer {
                buf_sel = i;
            }
        }
        SendMessageW(buffer, CB_SETCURSEL, buf_sel, 0);

        if let Ok(mut st) = STATE.lock() {
            *st = Some(State {
                status: status_ctl as usize,
                device: device as usize,
                input: input as usize,
                mode: mode as usize,
                buffer: buffer as usize,
                names,
                input_names,
                period,
                opened_mode_idx,
            });
        }

        SetTimer(hwnd, REFRESH_TIMER, 1000, None);
        ShowWindow(hwnd, SW_SHOW);
        SetForegroundWindow(hwnd);

        let mut msg: MSG = std::mem::zeroed();
        while GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) > 0 {
            if IsDialogMessageW(hwnd, &msg) == 0 {
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
        if let Ok(mut st) = STATE.lock() {
            *st = None;
        }
    }
}
