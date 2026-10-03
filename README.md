# RustASIO

A from-scratch x64 ASIO driver for Windows, written in Rust. It replaces the
usual ASIO → PortAudio → WASAPI bridge (what [FlexASIO](https://github.com/dechamps/FlexASIO)
does) with a direct ASIO → WASAPI path: no intermediate ring buffers, the
WASAPI event thread calls the host's `bufferSwitch` directly.

Built for [Ableton Live](https://www.ableton.com/) 12, but speaks the plain
ASIO protocol so any ASIO host should work.

**Why**: shave latency off FlexASIO's tuned floor (~15–20 ms round-trip) by
cutting out PortAudio's buffering entirely. Validated on real hardware: an
AudioBox USB iTwo sustains its 144-frame minimum for **~13 ms RT** in
exclusive mode.

## Features

- **WASAPI shared and exclusive** modes, auto-negotiated with fallback
  (exclusive → shared if the endpoint refuses, e.g. Bluetooth devices)
- **Full duplex** — every capture channel exposed as its own ASIO input,
  clock-drift compensated against the render clock
- **Configurable ASIO buffer size** — 1×/2×/4× the device's native period,
  software-aggregated so the WASAPI side always runs at its happiest period
- **Sample rate switching**, live, from the panel or host
- **Device picker** for both output and input, independent of each other
- **Native control panel** (no Steinberg SDK UI dependencies) — device,
  mode, and buffer size, with live status: underruns, clock slips, dry reads
- **Live reconfiguration** — a config-file watcher and a Windows
  default-device-change listener both trigger a clean host-driven reopen,
  no DAW restart needed
- Windows installer (Inno Setup) for a proper Program Files install

## Screenshots

![Control panel](docs/screenshot-panel.png)

The native control panel (no Electron, no webview — plain Win32): device
and mode pickers, buffer size, and live status (underruns, late switches,
clock slips, dry reads).

## Status

Core driver (COM shell, WASAPI shared + exclusive, full duplex, rate
switching, buffer sizing, device picker, native panel, installer) is
feature-complete and in daily use. See `CLAUDE.md` for the detailed
milestone log if you have it locally (it's gitignored — project-internal).

Next up: multichannel (>2ch) output, WASAPI notification callbacks in more
places, and a license review before any public/signed release.

## Building

```
cargo build --release
```

Output: `target\release\rustasio.dll`.

## Installing (dev loop)

```
register.bat      # self-elevates, runs regsvr32 against the release DLL
unregister.bat     # tears it back out
```

Or, for a direct registry edit that bypasses `DllRegisterServer` entirely,
`install-dev.reg` / `install-dev-uninstall.reg` (double-click, accept UAC).

Configuration lives at `%USERPROFILE%\RustASIO.toml`, editable by hand or
through the driver's own control panel (Ableton: Preferences → Audio →
Hardware Setup). Changes apply live — no DAW restart required.

## License / status note

This project transcribes the ASIO protocol as a set of hand-verified facts
(vtable layout, error codes, registration requirements) rather than building
against the Steinberg ASIO SDK headers. It's currently for private/local
use; any public release would need a license review first.
