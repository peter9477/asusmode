# CLAUDE.md

This file provides guidance to Claude Code (claude.ai/code) when working with code in this repository.

## What this is

`asusmode` is a small Windows CLI that switches the operating mode (fan/thermal policy)
on ASUS laptops — the same "Silent / Performance / Turbo" tiers exposed by Armoury Crate.
It talks directly to the ASUS ATK ACPI driver, so it only runs on Windows and only on
hardware with that driver present.

## Build / run / install

See **README.md** for build, CLI usage, the HTTP API, the desktop widget, installing the
logon task, WSL2 access, and firewall setup. This file covers what you need to work on the
code, not how to use it.

There are no automated tests: setting a mode and reading sensors need the real ATK ACPI
device, so verify by running on the machine.

This shell is **medium integrity** while the installed widget runs **elevated** — see
[[testing-elevated-gui-uipi]]. You can *read* the window but not *drive* it with injected
messages (UIPI); use an elevated `EnumWindows` helper (`scripts/click-turbo.ps1`) or ask the
user to click. The registry sync likewise needs elevation (`Access is denied` otherwise; the
hardware change still happens regardless).

Debug subcommands for probing the driver (capture their stdout with
`Start-Process -RedirectStandardOutput`, since the binary is a GUI-subsystem app):
- `asusmode raw <hexid>` — one DSTS read.
- `asusmode sweep <hexstart> <count>` — scan a range, printing ids that respond.

### The window (`serve` / `run_window`, raw windows-sys FFI — no GUI crate)

- `#![windows_subsystem = "windows"]` so the task never flashes a console; `attach_console()`
  reattaches CLI invocations to the launching terminal (guarded so pipes/redirects survive).
- Push-like checkbox buttons (`BS_PUSHLIKE | BS_CHECKBOX`) post `WM_COMMAND` with control id
  `mode + 1`; they call the same `set_mode()` as the HTTP path, and the active mode's button
  is shown checked. A 1 s `WM_TIMER` (`refresh_ui`) updates the mode label and the Temps/Fans
  readouts so hotkey/GUI/curl changes show up.
- Per-mode background tint via `WM_ERASEBKGND` + `WM_CTLCOLORSTATIC` (brushes cached in a
  thread-local, keyed by ACPI mode); `refresh_ui` retints on change with `RedrawWindow`.
- Position persists in `%LOCALAPPDATA%\asusmode\window.pos` (saved on `WM_EXITSIZEMOVE`/
  `WM_DESTROY`, restored and clamped to the virtual desktop).
- Closing the window exits the process (server included).

## Architecture

Everything lives in `src/main.rs`. The whole program is a thin wrapper over one Windows
device: `\\.\ATKACPI`, opened via `CreateFileW` and driven with `DeviceIoControl`.

The protocol (reverse-engineered from ASUS's `AsusACPI.cs`, mirrored in code comments):
- One control code, `ATK_CTRL` (`0x0022240C`), for both reads and writes. The ACPI
  method is chosen by the magic at the head of the input buffer, NOT by a second IOCTL.
- Input buffer layout is `[method_magic][args_len][args...]`, all little-endian. The
  `args_len` field is mandatory — omitting it makes `DeviceIoControl` fail with
  `ERROR_INSUFFICIENT_BUFFER` (122). args = `[device_id]` for DSTS, `[device_id][value]`
  for DEVS.
- The magic is 4 ASCII bytes read as a `u32`. Because `to_le_bytes` emits the LSB first,
  the literal must spell the string reversed: `"DSTS"` = `0x5354_5344`, `"DEVS"` =
  `0x5356_4544`. (`DSTS` was originally mistyped as `0x5453_5344` = `"DSST"`.)
- The output buffer must be oversized (16 bytes here, not 8) or the driver returns
  error 122. Only the first 4 bytes (an `i32`) are meaningful.
- On a read, bit `0x10000` means "this device ID is supported on this model"; the low
  bits *may* hold the state. `main` checks this flag and warns (does not abort) when a
  device reports unsupported, because the device ID can differ per model.

### Thermal policy is write-only in firmware; the registry is the readable mirror

On the dev machine, DSTS for `DEV_THERMAL_POLICY` always returns a constant `0x00010003`
regardless of the mode last written, so the current mode **cannot** be read back from the
firmware. Writes (DEVS) succeed and return `1`. Don't reintroduce a readback-after-write
check against DSTS — it will never reflect the live mode.

Instead, the *current* mode is read from — and mirrored back to — the registry that
Armoury Crate and the keyboard hotkey both share (verified: GUI and hotkey write the same
keys):

- `HKLM\SOFTWARE\ASUS\Armoury Crate Service\ThrottlePlugin\External\SelectedMode` —
  a one-bit bitmask, `1 << ordinal`.
- `HKLM\...\ThrottlePlugin\ROG ATKStatus\ThrottleModeOnAC` / `...OnDC` — the `ordinal`
  itself, one per power source. Only the active source's value is written (chosen via
  `GetSystemPowerStatus`), matching what the hotkey does.

Armoury uses a **third** numbering, its "ordinal", distinct from both the ACPI values and
the bitmask: `0=Windows, 1=Silent, 2=Performance, 3=Turbo, 4=Manual`. So three encodings
coexist — keep `armoury_ordinal()` and `mode_name_from_selected()` as the single
translation points. Verified mapping:

| Mode | ACPI value (DEVS) | Armoury ordinal | `SelectedMode` |
|------|-------------------|-----------------|----------------|
| Silent | 2 | 1 | 2 |
| Performance | 0 | 2 | 4 |
| Turbo | 1 | 3 | 8 |

The ACPI write is the real actuator (works with Armoury's service stopped); the registry
write is bookkeeping so a later bare read stays accurate. NOTE: Armoury **writes** these
keys but does not **read** them back (it holds the live mode in its service's memory), so
writing them does **not** update Armoury's GUI/OSD or the hotkey cycle — verified. Their
only value is that, since hotkey + GUI + this tool all write `SelectedMode`, reading it
reports whoever set the mode last. The write needs elevation and degrades gracefully when
denied.

`AsusAcpi` (RAII over the HANDLE, closed in `Drop`) exposes the generic `device_get` /
`device_set` plus `set_operating_mode` built on `DEV_THERMAL_POLICY` (`0x00120075`). The
registry/power helpers are free functions alongside it.

### One naming gotcha that will bite you

The thermal-policy values do **not** match the labels intuitively:
- `MODE_PERFORMANCE = 0` — Armoury Crate's *middle* "Performance" tier. Older ASUS docs
  and code call this same value "Balanced". They are identical; don't add a separate
  Balanced constant.
- `MODE_TURBO = 1`
- `MODE_SILENT = 2`

When extending to other devices (e.g. CPU fan curves, GPU mode), add a new `DEV_*`
constant and reuse `device_get`/`device_set` rather than adding new IOCTL plumbing.

### Sensors

Fan speeds and CPU temperature come from ASUS DSTS `device_get` (found by `sweep`, verified
against Armoury Crate). **Fan RPM = returned low word × 100; CPU temp is degrees C directly
(low byte).**

| Sensor | device id | encoding |
|--------|-----------|----------|
| CPU temp | `0x00120094` | °C |
| CPU fan | `0x00110013` | rpm = value × 100 |
| GPU fan | `0x00110014` | rpm = value × 100 |
| System fan | `0x00110031` | rpm = value × 100 |

**GPU temperature is NOT in the ASUS ACPI** (swept `0x0010`–`0x0014`; nothing matched the
known value, and `MSAcpi_ThermalZoneTemperature` only reports an ambient zone ~28 °C, not
the package temp). It comes from NVIDIA instead — the `nvml` module lazily `LoadLibrary`s
`nvml.dll` and calls `nvmlDeviceGetTemperature`. Keeping NVML initialized can hold the dGPU
awake; acceptable here (desktop-replacement RTX 4090, always on AC). If it ever matters,
gate the read on the GPU fan spinning.

### Planned / not yet built

- Thermometer gauge for the CPU/GPU temps (currently numeric readouts).
