# CLAUDE.md

This file provides guidance to Claude Code (claude.ai/code) when working with code in this repository.

## What this is

`asusmode` is a small Windows CLI that switches the operating mode (fan/thermal policy)
on ASUS laptops — the same "Silent / Performance / Turbo" tiers exposed by Armoury Crate.
It talks directly to the ASUS ATK ACPI driver, so it only runs on Windows and only on
hardware with that driver present.

## Commands

```
cargo build --release          # build (this env redirects target/ into %TEMP%)
cargo run -- <mode>            # set mode: silent | performance | turbo (also: quiet, perf)
cargo run                      # no arg: print current mode
cargo run -- serve [addr]      # run the HTTP control server (default 0.0.0.0:8787)
cargo clippy
cargo fmt
```

There are no tests; setting a mode requires the real ATK ACPI device, so behavior is
verified by running the binary on a supported ASUS machine. Setting a mode also writes
HKLM (see registry sync below), so **run elevated** to exercise the full path —
unelevated, the hardware still changes but the registry sync reports `Access is denied`.

### HTTP control server + autostart (for WSL2 / curl control)

`asusmode serve` runs a tiny dependency-free HTTP server (hand-rolled on `std::net`, in a
background thread) and shows a small native Win32 window (`run_window`, all raw windows-sys
FFI — no GUI crate) with the live mode plus Silent/Perf/Turbo buttons. API (GET *or* POST
sets, so no curl flags are needed):

```
GET /mode          -> current mode (plain text, e.g. "turbo")
GET /mode/<name>   -> set mode, returns the new mode   (silent|performance|turbo)
```

Window notes:
- Buttons post `WM_COMMAND`; the control id is `mode + 1` (so no id is 0). They call the
  same `set_mode()` as the HTTP path. A 1 s `WM_TIMER` refreshes the label, so hotkey/GUI/
  curl changes show up too.
- Position is remembered in `%LOCALAPPDATA%\asusmode\window.pos` (saved on `WM_EXITSIZEMOVE`
  and `WM_DESTROY`), restored on launch and clamped to the virtual desktop so an offscreen
  saved spot is pulled back into view.
- The console is hidden **only if we own it** (`GetConsoleProcessList() == 1`, true under
  Task Scheduler) so running `asusmode serve` from a shell never hides that shell. If no
  window can be created (headless), it falls back to the in-place console status line.
- Closing the window exits the whole process (server included). Restart via the task.

It's installed as a **logon scheduled task** (`scripts/install-task.ps1`) running elevated
(`RunLevel Highest`, so registry sync works and there's no UAC prompt) and interactively
(so the window is visible). The binary is copied out of the temp build dir to
`%LOCALAPPDATA%\asusmode\asusmode.exe` — rebuilds must be re-copied there and the task
restarted (`Stop-ScheduledTask`/`Start-ScheduledTask asusmode`).

WSL2 here uses **NAT** networking (not mirrored), so the server binds `0.0.0.0` and WSL
reaches the Windows host at the default-gateway IP:

```bash
WINHOST=$(ip route show default | awk '{print $3}')   # not a fixed IP; changes across reboots
curl -s http://$WINHOST:8787/mode/turbo
```

Inbound 8787 is opened by `scripts/firewall.ps1` on **two** layers — the standard Defender
Firewall *and* the WSL Hyper-V firewall (`New-NetFirewallHyperVRule`, VM-creator id
`{40E0AC32-...}`); the adapter name `vEthernet (WSL (Hyper-V firewall))` is the tell that
the Hyper-V layer is active and needs its own rule.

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
