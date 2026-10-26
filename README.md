<div align="center">

# RustASIO

### Low-latency audio for Windows — with the interface you already own.

*A free ASIO driver that talks straight to Windows audio, written in Rust.*

<br>

[![Download for Windows](https://img.shields.io/badge/Download_for-Windows-5ea8ff?style=for-the-badge&logo=windows&logoColor=white)](https://github.com/ThinkInSound/RustASIO-Driver/releases/tag/v0.1.3)

![Windows 10/11, x64 and ARM](https://img.shields.io/badge/Windows-10_%2F_11,_x64_%26_ARM-0078d4?style=flat-square)
![Tested in Ableton Live 12](https://img.shields.io/badge/Tested_in-Ableton_Live_12-000000?style=flat-square)
![13 ms round trip](https://img.shields.io/badge/Round_trip-as_low_as_13_ms-3fc8a0?style=flat-square)

</div>

<br>

<p align="center"><img src="docs/screenshot-panel.png" alt="The RustASIO settings panel" width="500"></p>

<br>

## What is RustASIO?

When you play a note on a MIDI keyboard or sing into a mic, there's a short delay before you hear it back through your speakers. That delay is **latency** — and if it's too long, playing in time feels like wading through mud.

Music software on Windows gets low latency through **ASIO drivers**. Big-name audio interfaces ship their own. But if you're using **built-in laptop audio, a class-compliant USB interface, a mixer with a USB port, or a device whose maker never wrote an ASIO driver**, you've been stuck with workarounds like ASIO4ALL or FlexASIO.

**RustASIO is a replacement for those workarounds.** It connects your DAW directly to Windows' own low-latency audio path, cutting out the extra buffering the other options add along the way.

What that means in practice:

- 🎹 **Play software instruments live** without the lag that throws your timing off
- 🎙️ **Monitor yourself through effects** while you record
- 🔌 **Works with the interface you already have** — no driver from the manufacturer needed
- 🎛️ **A simple settings panel** — pick your device, pick a buffer size, done. Changes apply instantly, no DAW restart

---

## Get started

1. **[Download `RustASIO-Setup.exe`](https://github.com/ThinkInSound/RustASIO-Driver/releases/tag/v0.1.3)**
2. Run it and click **Yes** when Windows asks for permission — installing a driver needs administrator rights
3. **Restart your DAW**, then pick RustASIO as your audio driver (below)

> **"Windows protected your PC"?** That's expected. RustASIO is free and isn't signed with a paid code-signing certificate, so SmartScreen doesn't recognise it yet. Click **More info → Run anyway**. You only need to do this once.

### In Ableton Live

1. **Preferences → Audio**
2. **Driver Type:** `ASIO`
3. **Audio Device:** `RustASIO`
4. Click **Hardware Setup** to open the RustASIO panel — that's where you set your buffer size (Live hands buffer size over to the driver)

### In other DAWs

Any program with an ASIO option should list **RustASIO** — look in its audio or device preferences. The settings panel opens from your DAW's "ASIO control panel" / "Hardware setup" / "Driver settings" button.

---

## The settings panel

| Setting | What it does |
|---|---|
| **Output device** | Where your sound goes. `(Windows default)` follows whatever Windows is using. |
| **Input device** | Your mic or line input. Every channel shows up in your DAW as its own input (`In 1`, `In 2`, …). Choose `(disabled)` if you only need playback. |
| **Mode** | How RustASIO shares the device with other apps — see below. |
| **Buffer size** | Smaller = less delay, more work for your computer. Start at the smallest; if you hear crackles, step up one. |

Hit **Apply** and your DAW picks up the change within about a second — no restart.

### Which mode should I use?

- **Auto** *(recommended)* — tries Exclusive, quietly falls back to Shared if your device won't allow it.
- **Exclusive** — RustASIO takes the device all to itself for the **lowest possible latency**. Other apps (YouTube, Spotify, notification sounds) go quiet on that device while your DAW is running.
- **Shared** — plays nicely alongside other apps through the normal Windows mixer. More latency, and the sample rate follows whatever Windows is set to — but nothing else gets interrupted.

> 💡 Exclusive mode only silences other apps if the device you picked in RustASIO is **the same one Windows is using** as its default output (Settings → System → Sound → Output). If they differ, both will play at once.

### Reading the status lines

The top of the panel shows what's actually running — device, mode, sample rate and buffer size — plus four counters. **All four should sit at or near zero**:

| Counter | If it's climbing… |
|---|---|
| **Underruns** | Audio stalled and dropped out. Try a bigger buffer. |
| **Late** | Your project couldn't finish processing in time. Bigger buffer, or freeze some heavy tracks. |
| **Slips** | Tiny invisible corrections keeping a separate input device in sync with your output. A slow trickle is normal when input and output are different devices. |
| **Dry** | The input briefly ran out of audio. Usually means input and output are on different devices — try picking both on the same interface. |

---

## How low does it go?

### Head to head with ASIO4ALL

Same laptop, same built-in Realtek audio, Ableton Live 12 at 48 kHz, full duplex. Latency as shown in Live's Audio preferences:

| Driver | Buffer | Input | Output | Round trip |
|---|---|---|---|---|
| **RustASIO** (Exclusive) | 256 | 11.3 ms | 5.3 ms | **16.6 ms** |
| **RustASIO** (Exclusive) | 512 | 16.7 ms | 10.7 ms | 27.4 ms |
| ASIO4ALL | 512 | 11.9 ms | 12.6 ms | 24.5 ms |

RustASIO runs stably at **half the buffer size** ASIO4ALL was tested at, for about a third less round-trip delay. At the same buffer size, Live's CPU meter reads the same for both drivers. The meter scales with buffer size, so smaller buffers always read higher, whichever driver you use.

At 512, ASIO4ALL is slightly faster on input: RustASIO keeps a few extra milliseconds of input in reserve so recordings never drop out when Windows is busy.

> **About built-in laptop audio:** a loopback test (play a click, record it back) on our test laptop found its built-in mic and speakers add around 60 ms of their own, in hardware, beyond what any driver reports. That's noise-suppression and speaker-protection processing no driver can switch off. Fine for producing and listening back; for recording yourself through effects in real time, use an audio interface.

### Other interfaces

| Device | Round trip |
|---|---|
| PreSonus AudioBox USB iTwo | **13 ms** |
| MOTU M4 | **20 ms** at 144 (measured with a cable, see below) |
| Focusrite Scarlett (class-compliant mode) | 48 ms ¹ |

¹ *Some USB interfaces advertise a faster speed than they can actually sustain. RustASIO checks this when it starts and automatically steps up to the smallest buffer the device really keeps up with, instead of crackling.*

### Measured, not just reported

The figures above are what drivers *tell* the DAW. We also measured the truth with a cable from an output into an input (`tests/loopback.py`, works with any ASIO driver), on a MOTU M4:

| Driver | Buffer | Reported | Measured |
|---|---|---|---|
| MOTU's own ASIO driver | 128 (fixed) | 10.8 ms | 10.2 ms |
| **RustASIO** (Exclusive) | 144 | 15.0 ms | **19.9 ms** |
| **RustASIO** (Exclusive) | 288 | 18.0 ms | 25.5 ms |
| RustASIO (Shared) | 480 | 40.0 ms | 90.9 ms |

RustASIO's reported figure is honest about everything it controls; the ~7 ms it can't see is the M4's own converter and USB delay, which only the manufacturer's driver knows. The Shared row is why Exclusive is the default: the Windows mixer hides about 50 ms. A manufacturer's driver, where one exists and works well, will still beat a generic one on its own hardware — RustASIO is for everything else.

---

## Troubleshooting

**RustASIO isn't in my DAW's device list**
Restart the DAW after installing. If it's still missing, run the installer again — if it showed an error about registration, reboot first (an open DAW can hold the old driver file).

**Crackles, pops or dropouts**
Open the panel and pick the next buffer size up. Watch the **Underruns** and **Late** counters — if they stop climbing, you've found your setting.

**Other apps are still playing in Exclusive mode**
The device picked in RustASIO isn't the one Windows is using as its default output. Make them match, or pick `(Windows default)` in the panel.

**No sound from my mic**
Check **Input device** in the panel. Then check Windows isn't blocking it: Settings → Privacy & security → Microphone → *Let desktop apps access your microphone* must be **on**.

**Bluetooth headphones**
They work, but Bluetooth can't do Exclusive mode and adds a lot of delay on its own. Fine for listening back — use wired headphones or speakers for playing and recording.

**Changing sample rate**
Do it from your DAW. In Exclusive mode RustASIO supports 44.1 kHz up to 192 kHz where your hardware does. In Shared mode the rate follows Windows' sound settings.

### Uninstalling

Settings → Apps → **RustASIO** → Uninstall. Your panel settings (`%USERPROFILE%\RustASIO.toml`) are left behind in case you reinstall — delete that file if you want a completely clean slate.

---

## Under the hood

*For developers and the curious.*

RustASIO is an in-process COM driver (`cdylib`) written in Rust against raw `windows-sys` bindings. Instead of going ASIO → PortAudio → WASAPI like FlexASIO, it goes ASIO → WASAPI directly: the WASAPI event thread calls the host's `bufferSwitch` itself and copies between the ASIO double-buffers and the endpoint buffer, with no intermediate ring buffer on the output path.

- **WASAPI exclusive and shared** (IAudioClient3), event-driven, allocation-free render loop; exclusive negotiates F32 → 24-in-32 → 16-bit
- **Throughput probation** after start: devices whose event pacing can't sustain their advertised minimum period are escalated (period doubled) until stable, and the floor is cached
- **Buffer aggregation**: ASIO buffer = 1×/2×/4× the device period; k>1 pipelines the host one buffer ahead so it gets the full buffer duration to render
- **Full duplex** with per-channel inputs and watermark drift compensation for cross-device clocks
- **Live reconfiguration**: a config watcher plus an `IMMNotificationClient` default-device listener both trigger `kAsioResetRequest`
- **Honest `getLatencies`** computed from the real session geometry

### Building

```
cargo build --release                         # dev build (panel shows git stamp + DLL path)
cargo build --release --no-default-features   # official build
```

Output: `target\release\rustasio.dll`. The C runtime is linked statically, so no VC++ redistributable is needed.

### Installer

```
cargo build --release --no-default-features
ISCC setup.iss                                # → installer\RustASIO-Setup.exe
```

Requires [Inno Setup 6](https://jrsoftware.org/isinfo.php). Always build the installer from the `--no-default-features` DLL — the dev build shows its local path in the panel.

### Dev loop

```
register.bat      # self-elevates, regsvr32 against target\release
unregister.bat    # removes it again
```

`install-dev.reg` / `install-dev-uninstall.reg` write the registry keys directly (bypassing `DllRegisterServer`) — edit the DLL path inside first. Note that running the installer re-points registration at Program Files; re-run `register.bat` to go back to your dev build.

### Config file

`%USERPROFILE%\RustASIO.toml` — written by the panel, safe to edit by hand:

```toml
mode = "auto"            # auto | exclusive | shared
buffer = 144             # frames; snapped to 1×/2×/4× the device period
device = "Speakers"      # case-insensitive substring of the output name; omit for Windows default
input_device = "none"    # substring of the input name, "none" to disable; omit for default
```

### Status

Core driver is feature-complete and in daily use. Next up: multichannel (>2 ch) output, and a license review before any public release.

---

## Credits & license

Built by **[ThinkInSound](https://github.com/ThinkInSound)**.

RustASIO is free software, licensed under the **[GNU General Public License, version 3 or later](LICENSE)**. You can use, study, share and modify it; if you distribute a modified version, you must share its source under the same license. Source: [github.com/ThinkInSound/RustASIO-Driver](https://github.com/ThinkInSound/RustASIO-Driver).

The driver includes code from Microsoft's `windows-sys` crates and the Rust standard library, under MIT / Apache-2.0 — see [THIRD-PARTY-NOTICES.txt](THIRD-PARTY-NOTICES.txt). Both files are also installed alongside the driver.

The ASIO interface is implemented from documented protocol behaviour rather than the Steinberg ASIO SDK headers; the ASIO SDK itself is available under GPLv3. *ASIO is a trademark and software of Steinberg Media Technologies GmbH.*

<div align="center">
<br>
<sub>Made for people who'd rather play in time than wait for their audio to catch up.</sub>
</div>
