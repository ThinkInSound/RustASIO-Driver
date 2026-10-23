# SPDX-License-Identifier: GPL-3.0-or-later
"""Leak soak: hosts call createBuffers/start/stop/disposeBuffers on every
reset, sample-rate change and device switch. Run that cycle N times on one
driver instance and watch the process's handle count and private bytes.
A leak per cycle shows up as a steady climb; a stable driver plateaus after
the first few cycles (allocator warm-up).

Works with or without an audio device (without one, each start() fails -
that exercises the failure-path cleanup instead).

usage: python tests/soak_cycles.py [cycles=60] [path\\to\\rustasio.dll]
"""
import ctypes as C
import os
import sys
import time

CYCLES = int(sys.argv[1]) if len(sys.argv) > 1 else 60
DLL = sys.argv[2] if len(sys.argv) > 2 else os.path.join(
    os.path.dirname(__file__), "..", "target", "release", "rustasio.dll")
CLSID = "{8B85C19A-3E4F-4D2B-9C71-52A1E4D0F3AB}"
IID_ICLASSFACTORY = "{00000001-0000-0000-C000-000000000046}"
WARMUP = 8
MAX_HANDLE_GROWTH = 24
MAX_PRIVATE_GROWTH_MB = 16.0


class GUID(C.Structure):
    _fields_ = [("D1", C.c_uint32), ("D2", C.c_uint16), ("D3", C.c_uint16), ("D4", C.c_ubyte * 8)]


def guid(s):
    g = GUID()
    assert C.windll.ole32.CLSIDFromString(C.c_wchar_p(s), C.byref(g)) == 0
    return g


class BufferInfo(C.Structure):
    _fields_ = [("isInput", C.c_int32), ("channelNum", C.c_int32), ("buffers", C.c_void_p * 2)]


class PMC_EX(C.Structure):
    _fields_ = [("cb", C.c_uint32), ("PageFaultCount", C.c_uint32), ("PeakWorkingSetSize", C.c_size_t),
                ("WorkingSetSize", C.c_size_t), ("QuotaPeakPagedPoolUsage", C.c_size_t),
                ("QuotaPagedPoolUsage", C.c_size_t), ("QuotaPeakNonPagedPoolUsage", C.c_size_t),
                ("QuotaNonPagedPoolUsage", C.c_size_t), ("PagefileUsage", C.c_size_t),
                ("PeakPagefileUsage", C.c_size_t), ("PrivateUsage", C.c_size_t)]


k32 = C.windll.kernel32
psapi = C.windll.psapi
# GetCurrentProcess returns the pseudo-handle -1; without a pointer-sized
# restype ctypes truncates it to 32 bits and every query fails silently.
k32.GetCurrentProcess.restype = C.c_void_p
k32.GetProcessHandleCount.argtypes = [C.c_void_p, C.POINTER(C.c_uint32)]
psapi.GetProcessMemoryInfo.argtypes = [C.c_void_p, C.POINTER(PMC_EX), C.c_uint32]


def sample():
    me = k32.GetCurrentProcess()
    h = C.c_uint32()
    assert k32.GetProcessHandleCount(me, C.byref(h)), "GetProcessHandleCount"
    m = PMC_EX()
    m.cb = C.sizeof(m)
    assert psapi.GetProcessMemoryInfo(me, C.byref(m), m.cb), "GetProcessMemoryInfo"
    return h.value, m.PrivateUsage / 1048576.0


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
get_buffer_size = fn(11, C.c_int32, *(C.POINTER(C.c_int32),) * 4)
get_error_message = fn(6, None, C.c_char_p)
create_buffers = fn(19, C.c_int32, C.c_void_p, C.c_int32, C.c_int32, C.c_void_p)
dispose_buffers = fn(20, C.c_int32)
release = fn(2, C.c_uint32)

have_device = init(drv, None) == 1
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
print(f"device={'yes' if have_device else 'NO'} buffer={pref.value} inputs={n_in} cycles={CYCLES}")

started = failed_start = 0
base = None
for c in range(1, CYCLES + 1):
    if create_buffers(drv, C.cast(infos, C.c_void_p), 2 + n_in, pref.value, C.byref(cb)) == 0:
        hr = start(drv)
        if hr == 0:
            started += 1
            time.sleep(0.15)
        else:
            failed_start += 1
            err = C.create_string_buffer(256)
            get_error_message(drv, err)
            print(f"  cycle {c:4d}: start failed ({hr}) {err.value.decode(errors='replace')}")
        stop(drv)
        dispose_buffers(drv)
    time.sleep(0.05)
    if c == WARMUP:
        base = sample()
        print(f"  after warm-up ({WARMUP}): handles {base[0]}  private {base[1]:.1f} MB")
    elif c % 20 == 0 or c == CYCLES:
        h, m = sample()
        print(f"  cycle {c:4d}: handles {h}  private {m:.1f} MB")

time.sleep(0.5)  # let detached engine/watcher threads wind down
end = sample()
release(drv)
dh, dm = end[0] - base[0], end[1] - base[1]
print(f"started {started}, start failed {failed_start}")
print(f"growth over {CYCLES - WARMUP} cycles: handles {dh:+d}, private {dm:+.1f} MB")
if dh > MAX_HANDLE_GROWTH or dm > MAX_PRIVATE_GROWTH_MB:
    print("SOAK FAIL: resources grow with cycles")
    sys.exit(1)
if have_device and failed_start:
    print("SOAK FAIL: start() failed with a device present (reopen race?)")
    sys.exit(1)
print("SOAK PASS")
