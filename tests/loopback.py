# SPDX-License-Identifier: GPL-3.0-or-later
"""True round-trip latency of ANY installed ASIO driver, by loopback.

Cable an output into an input (or let speakers and mic do it acoustically),
then this plays a short chirp every 0.5 s through the driver, records the
input through the same driver, and cross-correlates to find each chirp.
Reports what the driver CLAIMS (getLatencies) against what was MEASURED.

usage: python tests/loopback.py "<driver name as in HKLM\\SOFTWARE\\ASIO>" [buffer|pref] [out_ch] [in_ch]
   e.g. python tests/loopback.py RustASIO 256 0 0
        python tests/loopback.py "MOTU M Series" pref 0 0
Set ASIO_DLL=<path> to load that DLL directly (an uninstalled dev build)
instead of whatever the registry points the driver name at.
"""
import ctypes as C
import os
import sys
import time
import winreg

import numpy as np

name = sys.argv[1]
want_buf = sys.argv[2] if len(sys.argv) > 2 else "pref"
OUT_CH = int(sys.argv[3]) if len(sys.argv) > 3 else 0
IN_CH = int(sys.argv[4]) if len(sys.argv) > 4 else 0
SECONDS = 10.0

with winreg.OpenKey(winreg.HKEY_LOCAL_MACHINE, rf"SOFTWARE\ASIO\{name}") as k:
    clsid_s = winreg.QueryValueEx(k, "CLSID")[0]

ole32 = C.windll.ole32
ole32.CoInitializeEx(None, 2)  # STA, like a DAW's UI thread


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
    hr = dll.DllGetClassObject(C.byref(clsid), C.byref(iid_fac), C.byref(fac))
    assert hr == 0, f"DllGetClassObject {hr & 0xFFFFFFFF:#x}"
    fvt = C.cast(C.cast(fac, C.POINTER(C.c_void_p)).contents.value, C.POINTER(C.c_void_p * 5)).contents
    hr = C.WINFUNCTYPE(C.c_int32, C.c_void_p, C.c_void_p, C.POINTER(GUID), C.POINTER(C.c_void_p))(fvt[3])(
        fac, None, C.byref(clsid), C.byref(drv))
    assert hr == 0, f"CreateInstance {hr & 0xFFFFFFFF:#x}"
    print(f"(loaded {os.path.abspath(raw_dll)} directly)")
else:
    hr = ole32.CoCreateInstance(C.byref(clsid), None, 1, C.byref(clsid), C.byref(drv))
    assert hr == 0, f"CoCreateInstance {hr & 0xFFFFFFFF:#x}"
vt = C.cast(C.cast(drv, C.POINTER(C.c_void_p)).contents.value, C.POINTER(C.c_void_p * 24)).contents


def fn(i, rt, *at):
    return C.WINFUNCTYPE(rt, C.c_void_p, *at)(vt[i])


class ChannelInfo(C.Structure):
    _fields_ = [("channel", C.c_int32), ("isInput", C.c_int32), ("isActive", C.c_int32),
                ("group", C.c_int32), ("type", C.c_int32), ("name", C.c_char * 32)]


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
get_latencies = fn(10, C.c_int32, C.POINTER(C.c_int32), C.POINTER(C.c_int32))
get_buffer_size = fn(11, C.c_int32, *(C.POINTER(C.c_int32),) * 4)
get_sample_rate = fn(13, C.c_int32, C.POINTER(C.c_double))
get_channel_info = fn(18, C.c_int32, C.POINTER(ChannelInfo))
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
rate = int(rate_d.value)
buf = pref.value if want_buf == "pref" else int(want_buf)


def chinfo(ch, is_in):
    ci = ChannelInfo(ch, is_in)
    get_channel_info(drv, C.byref(ci))
    return ci


outs = [chinfo(OUT_CH + i, 0) for i in range(2)]
inp = chinfo(IN_CH, 1)
print(f"driver={name} rate={rate} buffer={buf} (min {mn.value} max {mx.value} pref {pref.value}) "
      f"ch in/out={ni.value}/{no.value}")
print(f"  out: {[o.name.decode(errors='replace') for o in outs]} type {outs[0].type}"
      f"  in: {inp.name.decode(errors='replace')} type {inp.type}")

# ASIOSampleType: 16 Int16LSB, 18 Int32LSB, 19 Float32LSB
DT = {16: (np.int16, 32767.0), 18: (np.int32, 2147483647.0), 19: (np.float32, 1.0)}
assert outs[0].type in DT and inp.type in DT, "unsupported sample type"
odt, oscale = DT[outs[0].type]
idt, iscale = DT[inp.type]

infos = (BufferInfo * 3)()
for i in range(2):
    infos[i].isInput, infos[i].channelNum = 0, OUT_CH + i
infos[2].isInput, infos[2].channelNum = 1, IN_CH

# Test signal: 4 ms Hann-windowed linear chirp 1-6 kHz, every 0.5 s.
n = int(0.004 * rate)
t = np.arange(n) / rate
chirp = np.sin(2 * np.pi * (1000 * t + (5000 / (2 * 0.004)) * t * t)) * np.hanning(n) * 0.5
period_frames = rate // 2
total = int(SECONDS * rate)
out_track = np.zeros(total + 4 * rate, dtype=np.float64)
for s in range(rate, total, period_frames):  # first chirp after 1 s
    out_track[s:s + n] = chirp
out_native = (out_track * oscale).astype(odt)
recorded = np.zeros(total + 4 * rate, dtype=np.float64)
pos = [0]
item = np.dtype(odt).itemsize
iitem = np.dtype(idt).itemsize


def switch(index, direct):
    p = pos[0]
    if p + buf > total:
        for i in range(2):
            C.memset(infos[i].buffers[index], 0, buf * item)
    else:
        src = out_native[p:p + buf].ctypes.data
        for i in range(2):
            C.memmove(infos[i].buffers[index], src, buf * item)
    raw = np.ctypeslib.as_array(C.cast(infos[2].buffers[index], C.POINTER(C.c_byte)), (buf * iitem,))
    recorded[p:p + buf] = np.frombuffer(raw.tobytes(), dtype=idt) / iscale
    pos[0] = p + buf


def switch_ti(params, index, direct):
    switch(index, direct)
    return params


def message(sel, val, msg, opt):
    # kAsioSelectorSupported=1, kAsioEngineVersion=2, kAsioSupportsTimeInfo=7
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
hr = create_buffers(drv, C.cast(infos, C.c_void_p), 3, buf, C.byref(cb))
assert hr == 0, f"createBuffers {hr}"
lin, lout = C.c_int32(), C.c_int32()
get_latencies(drv, C.byref(lin), C.byref(lout))
assert start(drv) == 0, "start failed"
while pos[0] < total + rate:
    time.sleep(0.1)
stop(drv)
dispose_buffers(drv)
release(drv)

lats = []
for s in range(rate, total - period_frames, period_frames):
    seg = recorded[s:s + period_frames]
    corr = np.correlate(seg, chirp, mode="valid")
    k = int(np.argmax(np.abs(corr)))
    peak = abs(corr[k])
    noise = np.median(np.abs(corr)) + 1e-12
    if peak / noise > 8:
        lats.append(k)
claimed = lin.value + lout.value
print(f"  claimed: in {lin.value} + out {lout.value} = {claimed} frames = {claimed / rate * 1000:.2f} ms")
if not lats:
    print("  measured: NO CHIRP DETECTED (cable? input gain? wrong channels?)")
    print(f"  input peak level: {np.max(np.abs(recorded)):.4f}")
    sys.exit(2)
lats = np.array(lats)
med = float(np.median(lats))
n_slots = len(range(rate, total - period_frames, period_frames))
print(f"  measured: {med:.0f} frames = {med / rate * 1000:.2f} ms  "
      f"(detected {len(lats)}/{n_slots}, spread {lats.min()}..{lats.max()})")
print(f"  driver error: {(claimed - med) / rate * 1000:+.2f} ms (positive = over-reports)")
