# SPDX-License-Identifier: GPL-3.0-or-later
"""How evenly does an ASIO driver call bufferSwitch, and what does the
driver itself cost? Works with any installed ASIO driver.

A DAW's CPU meter is (time spent in the callback) / (buffer duration). A
driver that delivers callbacks unevenly - two close together, then a gap -
squeezes the host's processing window and inflates that meter even when the
host does the same work. This records the time between callbacks and the
process CPU time with a near-empty callback (so it is the driver's own
cost, plus a constant few microseconds of Python per call).

usage: python tests/callback_timing.py "<driver name>" [buffer|pref] [inputs=2] [seconds=10]
Set ASIO_DLL=<path> to load a dev build instead of the installed driver.
"""
import ctypes as C
import os
import sys
import time
import winreg

name = sys.argv[1]
want_buf = sys.argv[2] if len(sys.argv) > 2 else "pref"
N_IN = int(sys.argv[3]) if len(sys.argv) > 3 else 2
SECONDS = float(sys.argv[4]) if len(sys.argv) > 4 else 10.0

with winreg.OpenKey(winreg.HKEY_LOCAL_MACHINE, rf"SOFTWARE\ASIO\{name}") as k:
    clsid_s = winreg.QueryValueEx(k, "CLSID")[0]

ole32 = C.windll.ole32
ole32.CoInitializeEx(None, 2)


class GUID(C.Structure):
    _fields_ = [("D1", C.c_uint32), ("D2", C.c_uint16), ("D3", C.c_uint16), ("D4", C.c_ubyte * 8)]


clsid = GUID()
ole32.CLSIDFromString(C.c_wchar_p(clsid_s), C.byref(clsid))
drv = C.c_void_p()
raw_dll = os.environ.get("ASIO_DLL")
if raw_dll:
    dll = C.WinDLL(os.path.abspath(raw_dll))
    dll.DllGetClassObject.restype = C.c_int32
    dll.DllGetClassObject.argtypes = [C.POINTER(GUID), C.POINTER(GUID), C.POINTER(C.c_void_p)]
    iid_fac = GUID()
    ole32.CLSIDFromString(C.c_wchar_p("{00000001-0000-0000-C000-000000000046}"), C.byref(iid_fac))
    fac = C.c_void_p()
    assert dll.DllGetClassObject(C.byref(clsid), C.byref(iid_fac), C.byref(fac)) == 0
    fvt = C.cast(C.cast(fac, C.POINTER(C.c_void_p)).contents.value, C.POINTER(C.c_void_p * 5)).contents
    assert C.WINFUNCTYPE(C.c_int32, C.c_void_p, C.c_void_p, C.POINTER(GUID), C.POINTER(C.c_void_p))(fvt[3])(
        fac, None, C.byref(clsid), C.byref(drv)) == 0
else:
    hr = ole32.CoCreateInstance(C.byref(clsid), None, 1, C.byref(clsid), C.byref(drv))
    assert hr == 0, f"CoCreateInstance {hr & 0xFFFFFFFF:#x}"
vt = C.cast(C.cast(drv, C.POINTER(C.c_void_p)).contents.value, C.POINTER(C.c_void_p * 24)).contents


def fn(i, rt, *at):
    return C.WINFUNCTYPE(rt, C.c_void_p, *at)(vt[i])


class BufferInfo(C.Structure):
    _fields_ = [("isInput", C.c_int32), ("channelNum", C.c_int32), ("buffers", C.c_void_p * 2)]


BufferSwitchFn = C.WINFUNCTYPE(None, C.c_int32, C.c_int32)
SampleRateFn = C.WINFUNCTYPE(None, C.c_double)
AsioMessageFn = C.WINFUNCTYPE(C.c_int32, C.c_int32, C.c_int32, C.c_void_p, C.c_void_p)
TimeInfoFn = C.WINFUNCTYPE(C.c_void_p, C.c_void_p, C.c_int32, C.c_int32)


class Callbacks(C.Structure):
    _fields_ = [("bufferSwitch", BufferSwitchFn), ("sampleRateDidChange", SampleRateFn),
                ("asioMessage", AsioMessageFn), ("bufferSwitchTimeInfo", TimeInfoFn)]


init = fn(3, C.c_int32, C.c_void_p)
get_error_message = fn(6, None, C.c_char_p)
start = fn(7, C.c_int32)
stop = fn(8, C.c_int32)
get_channels = fn(9, C.c_int32, C.POINTER(C.c_int32), C.POINTER(C.c_int32))
get_buffer_size = fn(11, C.c_int32, *(C.POINTER(C.c_int32),) * 4)
get_sample_rate = fn(13, C.c_int32, C.POINTER(C.c_double))
create_buffers = fn(19, C.c_int32, C.c_void_p, C.c_int32, C.c_int32, C.c_void_p)
dispose_buffers = fn(20, C.c_int32)
release = fn(2, C.c_uint32)

if init(drv, C.windll.user32.GetDesktopWindow()) != 1:
    err = C.create_string_buffer(256)
    get_error_message(drv, err)
    sys.exit(f"init failed: {err.value.decode(errors='replace')}")
ni, no = C.c_int32(), C.c_int32()
get_channels(drv, C.byref(ni), C.byref(no))
mn, mx, pref, gran = (C.c_int32() for _ in range(4))
get_buffer_size(drv, C.byref(mn), C.byref(mx), C.byref(pref), C.byref(gran))
rate_d = C.c_double()
get_sample_rate(drv, C.byref(rate_d))
rate = rate_d.value
buf = pref.value if want_buf == "pref" else int(want_buf)
n_in = min(N_IN, ni.value)

infos = (BufferInfo * (2 + n_in))()
for i in range(2):
    infos[i].isInput, infos[i].channelNum = 0, i
for i in range(n_in):
    infos[2 + i].isInput, infos[2 + i].channelNum = 1, i

k32 = C.windll.kernel32
freq = C.c_int64()
k32.QueryPerformanceFrequency(C.byref(freq))
cap = int(SECONDS * rate / buf * 1.5) + 100
stamps = (C.c_int64 * cap)()
count = [0]


def switch(index, direct):
    n = count[0]
    if n < cap:
        k32.QueryPerformanceCounter(C.byref(stamps, n * 8))
        count[0] = n + 1


def switch_ti(params, index, direct):
    switch(index, direct)
    return params


def message(sel, val, msg, opt):
    if sel == 1:
        return 1 if val in (1, 2, 3, 6, 7) else 0
    if sel == 2:
        return 2
    return 0


cb = Callbacks()
cb.bufferSwitch = BufferSwitchFn(switch)
cb.sampleRateDidChange = SampleRateFn(lambda r: None)
cb.asioMessage = AsioMessageFn(message)
cb.bufferSwitchTimeInfo = TimeInfoFn(switch_ti)
hr = create_buffers(drv, C.cast(infos, C.c_void_p), 2 + n_in, buf, C.byref(cb))
assert hr == 0, f"createBuffers {hr}"
assert start(drv) == 0, "start failed"
time.sleep(1.0)  # settle (escalation probation, ring pinning)
first = count[0]
cpu0, t0 = time.process_time(), time.perf_counter()
time.sleep(SECONDS)
cpu, wall = time.process_time() - cpu0, time.perf_counter() - t0
last = count[0]
stop(drv)
dispose_buffers(drv)
release(drv)

ms = [(stamps[i + 1] - stamps[i]) * 1000.0 / freq.value for i in range(first, min(last, cap) - 1)]
ms.sort()
nominal = buf / rate * 1000.0


def pct(p):
    return ms[min(len(ms) - 1, int(p / 100 * len(ms)))]


early = sum(1 for x in ms if x < 0.5 * nominal)
late = sum(1 for x in ms if x > 1.5 * nominal)
print(f"{name}: {rate:.0f} Hz, buffer {buf} ({nominal:.2f} ms), {n_in} in / 2 out")
print(f"  callbacks/s {len(ms) / wall:.1f} (expect {rate / buf:.1f})")
print(f"  interval ms: min {ms[0]:.2f}  p1 {pct(1):.2f}  median {pct(50):.2f}  p99 {pct(99):.2f}  max {ms[-1]:.2f}")
print(f"  bunched (<50% of buffer): {early}   gaps (>150%): {late}   of {len(ms)}")
print(f"  driver CPU: {cpu / wall * 100:.2f}% of one core")
