# SPDX-License-Identifier: GPL-3.0-or-later
"""Driver smoke test: loads rustasio.dll raw (no registration, no admin, no
DAW) and walks the COM + ASIO surface the way a host does.

Passes on a machine WITH an audio device (full create/start/stop/dispose,
twice, with real audio flowing) and on one WITHOUT (CI runners): there the
driver must refuse cleanly - init() false, a readable error message, no
crash on the calls hosts make anyway.

usage: python tests/smoke.py [path\\to\\rustasio.dll]
"""
import ctypes as C
import os
import sys
import time

DLL = sys.argv[1] if len(sys.argv) > 1 else os.path.join(
    os.path.dirname(__file__), "..", "target", "release", "rustasio.dll")
CLSID = "{8B85C19A-3E4F-4D2B-9C71-52A1E4D0F3AB}"
IID_IUNKNOWN = "{00000000-0000-0000-C000-000000000046}"
IID_ICLASSFACTORY = "{00000001-0000-0000-C000-000000000046}"
ASE_OK = 0


class GUID(C.Structure):
    _fields_ = [("D1", C.c_uint32), ("D2", C.c_uint16), ("D3", C.c_uint16), ("D4", C.c_ubyte * 8)]


def guid(s):
    g = GUID()
    assert C.windll.ole32.CLSIDFromString(C.c_wchar_p(s), C.byref(g)) == 0
    return g


class BufferInfo(C.Structure):
    _fields_ = [("isInput", C.c_int32), ("channelNum", C.c_int32), ("buffers", C.c_void_p * 2)]


class ChannelInfo(C.Structure):
    _fields_ = [("channel", C.c_int32), ("isInput", C.c_int32), ("isActive", C.c_int32),
                ("group", C.c_int32), ("type", C.c_int32), ("name", C.c_char * 32)]


class Samples(C.Structure):
    _fields_ = [("hi", C.c_uint32), ("lo", C.c_uint32)]


BufferSwitchFn = C.WINFUNCTYPE(None, C.c_int32, C.c_int32)
SampleRateFn = C.WINFUNCTYPE(None, C.c_double)
AsioMessageFn = C.WINFUNCTYPE(C.c_int32, C.c_int32, C.c_int32, C.c_void_p, C.c_void_p)


class Callbacks(C.Structure):
    _fields_ = [("bufferSwitch", BufferSwitchFn), ("sampleRateDidChange", SampleRateFn),
                ("asioMessage", AsioMessageFn), ("bufferSwitchTimeInfo", C.c_void_p)]


failures = []


def check(cond, what):
    print(("  ok   " if cond else "  FAIL ") + what)
    if not cond:
        failures.append(what)


switches = [0]
cb = Callbacks()
cb.bufferSwitch = BufferSwitchFn(lambda i, d: switches.__setitem__(0, switches[0] + 1))
cb.sampleRateDidChange = SampleRateFn(lambda r: None)
cb.asioMessage = AsioMessageFn(lambda s, v, m, o: 0)
cb.bufferSwitchTimeInfo = None

C.windll.ole32.CoInitializeEx(None, 0)
dll = C.WinDLL(os.path.abspath(DLL))
print(f"loaded {os.path.abspath(DLL)}")
dll.DllGetClassObject.restype = C.c_int32
dll.DllGetClassObject.argtypes = [C.POINTER(GUID), C.POINTER(GUID), C.POINTER(C.c_void_p)]
dll.DllCanUnloadNow.restype = C.c_int32

clsid = guid(CLSID)
# Class factory: must answer IClassFactory and IUnknown, refuse anything else.
fac = C.c_void_p()
check(dll.DllGetClassObject(C.byref(clsid), C.byref(guid(IID_ICLASSFACTORY)), C.byref(fac)) == 0,
      "DllGetClassObject(IClassFactory)")
bogus = C.c_void_p()
check(dll.DllGetClassObject(C.byref(guid(IID_IUNKNOWN)), C.byref(clsid), C.byref(bogus)) != 0,
      "DllGetClassObject(wrong CLSID) refused")
fvt = C.cast(C.cast(fac, C.POINTER(C.c_void_p)).contents.value, C.POINTER(C.c_void_p * 5)).contents
create = C.WINFUNCTYPE(C.c_int32, C.c_void_p, C.c_void_p, C.POINTER(GUID), C.POINTER(C.c_void_p))(fvt[3])
drv = C.c_void_p()
check(create(fac, None, C.byref(clsid), C.byref(drv)) == 0 and drv.value, "CreateInstance(CLSID as IID)")
vt = C.cast(C.cast(drv, C.POINTER(C.c_void_p)).contents.value, C.POINTER(C.c_void_p * 24)).contents


def fn(i, rt, *at):
    return C.WINFUNCTYPE(rt, C.c_void_p, *at)(vt[i])


query_interface = fn(0, C.c_int32, C.POINTER(GUID), C.POINTER(C.c_void_p))
add_ref = fn(1, C.c_uint32)
release = fn(2, C.c_uint32)
init = fn(3, C.c_int32, C.c_void_p)
get_driver_name = fn(4, None, C.c_char_p)
get_driver_version = fn(5, C.c_int32)
get_error_message = fn(6, None, C.c_char_p)
start = fn(7, C.c_int32)
stop = fn(8, C.c_int32)
get_channels = fn(9, C.c_int32, C.POINTER(C.c_int32), C.POINTER(C.c_int32))
get_latencies = fn(10, C.c_int32, C.POINTER(C.c_int32), C.POINTER(C.c_int32))
get_buffer_size = fn(11, C.c_int32, *(C.POINTER(C.c_int32),) * 4)
can_sample_rate = fn(12, C.c_int32, C.c_double)
get_sample_rate = fn(13, C.c_int32, C.POINTER(C.c_double))
get_sample_position = fn(17, C.c_int32, C.POINTER(Samples), C.POINTER(Samples))
get_channel_info = fn(18, C.c_int32, C.POINTER(ChannelInfo))
create_buffers = fn(19, C.c_int32, C.c_void_p, C.c_int32, C.c_int32, C.c_void_p)
dispose_buffers = fn(20, C.c_int32)
future = fn(22, C.c_int32, C.c_int32, C.c_void_p)
output_ready = fn(23, C.c_int32)

# IUnknown: QI by own CLSID (ASIO hosts do this) and by IUnknown; refcount balance.
p = C.c_void_p()
check(query_interface(drv, C.byref(clsid), C.byref(p)) == 0 and p.value == drv.value, "QueryInterface(CLSID)")
release(drv)
check(query_interface(drv, C.byref(guid(IID_IUNKNOWN)), C.byref(p)) == 0, "QueryInterface(IUnknown)")
release(drv)
check(query_interface(drv, C.byref(guid(IID_ICLASSFACTORY)), C.byref(p)) != 0, "QueryInterface(bogus) refused")

name = C.create_string_buffer(64)
get_driver_name(drv, name)
check(0 < len(name.value) < 32, f"getDriverName = {name.value!r}")
check(get_driver_version(drv) >= 1, "getDriverVersion")
check(future(drv, 0x1234, None) != ASE_OK, "future(unknown selector) refused")

ok = init(drv, None)
err = C.create_string_buffer(256)
get_error_message(drv, err)
check(len(err.value) < 124, f"getErrorMessage fits 124 bytes: {err.value!r}")

mn, mx, pref, gran = (C.c_int32() for _ in range(4))
check(get_buffer_size(drv, C.byref(mn), C.byref(mx), C.byref(pref), C.byref(gran)) == ASE_OK, "getBufferSize")
check(0 < mn.value <= pref.value <= mx.value, f"buffer geometry min {mn.value} pref {pref.value} max {mx.value}")
rate = C.c_double()
check(get_sample_rate(drv, C.byref(rate)) == ASE_OK and rate.value > 0, f"getSampleRate = {rate.value:.0f}")
check(can_sample_rate(drv, 12345.0) != ASE_OK, "canSampleRate(12345) refused")
check(can_sample_rate(drv, float("nan")) != ASE_OK, "canSampleRate(NaN) refused")
ni, no = C.c_int32(), C.c_int32()
check(get_channels(drv, C.byref(ni), C.byref(no)) == ASE_OK and no.value == 2, f"getChannels in {ni.value} out {no.value}")
ci = ChannelInfo(0, 0)
check(get_channel_info(drv, C.byref(ci)) == ASE_OK and ci.name.startswith(b"Out"), "getChannelInfo(out 0)")
ci = ChannelInfo(99, 0)
check(get_channel_info(drv, C.byref(ci)) != ASE_OK, "getChannelInfo(out 99) refused")
check(start(drv) != ASE_OK, "start() before createBuffers refused")

n_in = min(2, ni.value)
infos = (BufferInfo * (2 + n_in))()
for i in range(2):
    infos[i].isInput, infos[i].channelNum = 0, i
for i in range(n_in):
    infos[2 + i].isInput, infos[2 + i].channelNum = 1, i

# Hostile host inputs must be refused, never crash.
check(create_buffers(drv, None, 2, pref.value, C.byref(cb)) != ASE_OK, "createBuffers(null infos) refused")
check(create_buffers(drv, C.cast(infos, C.c_void_p), 2, pref.value + 1, C.byref(cb)) != ASE_OK,
      "createBuffers(illegal size) refused")
check(create_buffers(drv, C.cast(infos, C.c_void_p), 0, pref.value, C.byref(cb)) != ASE_OK,
      "createBuffers(0 channels) refused")
bad = (BufferInfo * 1)()
bad[0].isInput, bad[0].channelNum = 0, 7
check(create_buffers(drv, C.cast(bad, C.c_void_p), 1, pref.value, C.byref(cb)) != ASE_OK,
      "createBuffers(out channel 7) refused")

if ok == 1:
    print("audio device present: full engine cycle x2")
    for cycle in (1, 2):
        hr = create_buffers(drv, C.cast(infos, C.c_void_p), 2 + n_in, pref.value, C.byref(cb))
        check(hr == ASE_OK, f"[{cycle}] createBuffers({pref.value})")
        lin, lout = C.c_int32(), C.c_int32()
        check(get_latencies(drv, C.byref(lin), C.byref(lout)) == ASE_OK and lin.value >= 0 and lout.value > 0,
              f"[{cycle}] getLatencies in {lin.value} out {lout.value}")
        switches[0] = 0
        check(start(drv) == ASE_OK, f"[{cycle}] start")
        check(output_ready(drv) == ASE_OK, f"[{cycle}] outputReady")
        time.sleep(1.0)
        pos, ts = Samples(), Samples()
        check(get_sample_position(drv, C.byref(pos), C.byref(ts)) == ASE_OK and (pos.lo or pos.hi),
              f"[{cycle}] getSamplePosition advancing ({pos.lo} after 1 s)")
        expect = rate.value / pref.value
        check(0.5 * expect <= switches[0] <= 1.5 * expect, f"[{cycle}] {switches[0]} bufferSwitch/s (~{expect:.0f})")
        check(stop(drv) == ASE_OK, f"[{cycle}] stop")
        check(dispose_buffers(drv) == ASE_OK, f"[{cycle}] disposeBuffers")
else:
    print("no usable audio device: graceful-refusal path")
    check(len(err.value) > 0 and err.value.startswith(b"RustASIO"), "error message names the driver")
    # Hosts that ignore init()'s answer still call these; they must not crash.
    hr = create_buffers(drv, C.cast(infos, C.c_void_p), 2 + n_in, pref.value, C.byref(cb))
    print(f"  info createBuffers without device -> {hr}")
    if hr == ASE_OK:
        check(start(drv) != ASE_OK, "start() without device returns an error")
        stop(drv)
    check(dispose_buffers(drv) == ASE_OK, "disposeBuffers")

check(release(drv) == 0, "Release -> refcount 0")
C.WINFUNCTYPE(C.c_uint32, C.c_void_p)(fvt[2])(fac)
check(dll.DllCanUnloadNow() == 0, "DllCanUnloadNow == S_OK with nothing alive")

if failures:
    print(f"SMOKE FAIL ({len(failures)}): " + "; ".join(failures))
    sys.exit(1)
print("SMOKE PASS")
