# SPDX-License-Identifier: GPL-3.0-or-later
"""Print RustASIO's control-panel status text without a DAW: load the DLL
raw, init, optionally run the engine for a moment, open the panel in-process
and scrape its status control. Shows the resolved device/mode (and why
exclusive was refused, if it was), latency geometry and the live counters.

usage: python tests/panel_status.py [seconds_to_run=0] [path\\to\\rustasio.dll]
"""
import ctypes as C
import os
import sys
import time

RUN = float(sys.argv[1]) if len(sys.argv) > 1 else 0.0
DLL = sys.argv[2] if len(sys.argv) > 2 else os.path.join(
    os.path.dirname(__file__), "..", "target", "release", "rustasio.dll")
CLSID = "{8B85C19A-3E4F-4D2B-9C71-52A1E4D0F3AB}"
IID_ICLASSFACTORY = "{00000001-0000-0000-C000-000000000046}"


class GUID(C.Structure):
    _fields_ = [("D1", C.c_uint32), ("D2", C.c_uint16), ("D3", C.c_uint16), ("D4", C.c_ubyte * 8)]


def guid(s):
    g = GUID()
    assert C.windll.ole32.CLSIDFromString(C.c_wchar_p(s), C.byref(g)) == 0
    return g


class BufferInfo(C.Structure):
    _fields_ = [("isInput", C.c_int32), ("channelNum", C.c_int32), ("buffers", C.c_void_p * 2)]


BufferSwitchFn = C.WINFUNCTYPE(None, C.c_int32, C.c_int32)
SampleRateFn = C.WINFUNCTYPE(None, C.c_double)
AsioMessageFn = C.WINFUNCTYPE(C.c_int32, C.c_int32, C.c_int32, C.c_void_p, C.c_void_p)


class Callbacks(C.Structure):
    _fields_ = [("bufferSwitch", BufferSwitchFn), ("sampleRateDidChange", SampleRateFn),
                ("asioMessage", AsioMessageFn), ("bufferSwitchTimeInfo", C.c_void_p)]


cb = Callbacks()
cb.bufferSwitch = BufferSwitchFn(lambda i, d: None)
cb.sampleRateDidChange = SampleRateFn(lambda r: None)
cb.asioMessage = AsioMessageFn(lambda s, v, m, o: 0)
cb.bufferSwitchTimeInfo = None

C.windll.ole32.CoInitializeEx(None, 0)
dll = C.WinDLL(os.path.abspath(DLL))
dll.DllGetClassObject.restype = C.c_int32
dll.DllGetClassObject.argtypes = [C.POINTER(GUID), C.POINTER(GUID), C.POINTER(C.c_void_p)]
clsid = guid(CLSID)
fac = C.c_void_p()
assert dll.DllGetClassObject(C.byref(clsid), C.byref(guid(IID_ICLASSFACTORY)), C.byref(fac)) == 0
fvt = C.cast(C.cast(fac, C.POINTER(C.c_void_p)).contents.value, C.POINTER(C.c_void_p * 5)).contents
create = C.WINFUNCTYPE(C.c_int32, C.c_void_p, C.c_void_p, C.POINTER(GUID), C.POINTER(C.c_void_p))(fvt[3])
drv = C.c_void_p()
assert create(fac, None, C.byref(clsid), C.byref(drv)) == 0
vt = C.cast(C.cast(drv, C.POINTER(C.c_void_p)).contents.value, C.POINTER(C.c_void_p * 24)).contents


def fn(i, rt, *at):
    return C.WINFUNCTYPE(rt, C.c_void_p, *at)(vt[i])


init = fn(3, C.c_int32, C.c_void_p)
start = fn(7, C.c_int32)
stop = fn(8, C.c_int32)
get_channels = fn(9, C.c_int32, C.POINTER(C.c_int32), C.POINTER(C.c_int32))
get_latencies = fn(10, C.c_int32, C.POINTER(C.c_int32), C.POINTER(C.c_int32))
get_buffer_size = fn(11, C.c_int32, *(C.POINTER(C.c_int32),) * 4)
create_buffers = fn(19, C.c_int32, C.c_void_p, C.c_int32, C.c_int32, C.c_void_p)
dispose_buffers = fn(20, C.c_int32)
control_panel = fn(21, C.c_int32)
release = fn(2, C.c_uint32)

print("init ->", init(drv, None))
running = False
if RUN > 0:
    mn, mx, pref, gran = (C.c_int32() for _ in range(4))
    get_buffer_size(drv, C.byref(mn), C.byref(mx), C.byref(pref), C.byref(gran))
    ni, no = C.c_int32(), C.c_int32()
    get_channels(drv, C.byref(ni), C.byref(no))
    n_in = min(2, ni.value)
    infos = (BufferInfo * (2 + n_in))()
    for i in range(2):
        infos[i].isInput, infos[i].channelNum = 0, i
    for i in range(n_in):
        infos[2 + i].isInput, infos[2 + i].channelNum = 1, i
    if create_buffers(drv, C.cast(infos, C.c_void_p), 2 + n_in, pref.value, C.byref(cb)) == 0:
        running = start(drv) == 0
        print("start ->", "ok" if running else "FAILED")
        lin, lout = C.c_int32(), C.c_int32()
        get_latencies(drv, C.byref(lin), C.byref(lout))
        print(f"getLatencies: in {lin.value} out {lout.value}")
        time.sleep(RUN)

control_panel(drv)
time.sleep(2.5)  # the panel refreshes its status at 1 Hz
u32 = C.windll.user32
hwnd = u32.FindWindowW(None, "RustASIO by ThinkInSound")
texts = []
EnumChildProc = C.WINFUNCTYPE(C.c_int, C.c_void_p, C.c_void_p)


def each(h, _):
    cls = C.create_unicode_buffer(64)
    u32.GetClassNameW(h, cls, 64)
    if cls.value.lower() == "static":
        buf = C.create_unicode_buffer(4096)
        u32.GetWindowTextW(h, buf, 4096)
        texts.append(buf.value)
    return 1


if hwnd:
    u32.EnumChildWindows(hwnd, EnumChildProc(each), 0)
    u32.PostMessageW(hwnd, 0x0010, 0, 0)  # WM_CLOSE
    time.sleep(0.3)
print("--- panel ---")
print(texts[0] if texts else "(panel not found)")
if running:
    stop(drv)
    dispose_buffers(drv)
release(drv)
