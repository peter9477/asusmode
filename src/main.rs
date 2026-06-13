// GUI subsystem: no console of our own, so the windowed `serve` mode never flashes a
// console window. CLI invocations reattach to the launching terminal (see attach_console).
#![windows_subsystem = "windows"]

use std::io::{self, BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::ptr;
use std::thread;
use std::time::Duration;
use windows_sys::Win32::Foundation::{
    CloseHandle, GENERIC_READ, GENERIC_WRITE, INVALID_HANDLE_VALUE,
};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
};
use windows_sys::Win32::System::IO::DeviceIoControl;
use windows_sys::Win32::System::Power::{GetSystemPowerStatus, SYSTEM_POWER_STATUS};
use windows_sys::Win32::System::Registry::{
    HKEY, HKEY_LOCAL_MACHINE, KEY_READ, KEY_SET_VALUE, KEY_WOW64_64KEY, REG_DWORD, RegCloseKey,
    RegOpenKeyExW, RegQueryValueExW, RegSetValueExW,
};
use std::path::PathBuf;
use windows_sys::Win32::Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows_sys::Win32::Graphics::Gdi::{
    CreateFontW, CreateSolidBrush, FillRect, HBRUSH, HDC, RedrawWindow, SetBkColor,
};
use windows_sys::Win32::System::Console::{
    ATTACH_PARENT_PROCESS, AttachConsole, GetConsoleProcessList, GetConsoleWindow, GetStdHandle,
    STD_ERROR_HANDLE, STD_HANDLE, STD_OUTPUT_HANDLE, SetStdHandle,
};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CW_USEDEFAULT, CreateWindowExW, DefWindowProcW, DispatchMessageW, GetClientRect, GetDlgItem,
    GetMessageW, GetSystemMetrics, GetWindowRect, IDC_ARROW, LoadCursorW, MSG, PostQuitMessage,
    RegisterClassW, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN,
    SM_YVIRTUALSCREEN, SW_HIDE, SendMessageW, SetTimer, SetWindowTextW, ShowWindow, TranslateMessage,
    WM_COMMAND, WM_CREATE, WM_CTLCOLORSTATIC, WM_DESTROY, WM_ERASEBKGND, WM_EXITSIZEMOVE,
    WM_SETFONT, WM_TIMER, WNDCLASSW, WS_CAPTION, WS_CHILD, WS_MINIMIZEBOX, WS_SYSMENU, WS_TABSTOP,
    WS_VISIBLE,
};

// Single ATK ACPI control code (from AsusACPI.cs). The ACPI method to invoke
// is selected by the magic at the head of the input buffer, not by the IOCTL.
const ATK_CTRL: u32 = 0x0022_240C;

// ACPI method magics, 4 ASCII bytes little-endian.
const DSTS_MAGIC: u32 = 0x5354_5344; // "DSTS"
const DEVS_MAGIC: u32 = 0x5356_4544; // "DEVS"

// Device IDs
const DEV_THERMAL_POLICY: u32 = 0x0012_0075; // Operating Mode

// Sensor device ids (read via DSTS). Found by `sweep`, verified against ground truth.
const DEV_CPU_TEMP: u32 = 0x0012_0094; // CPU temperature, value = degrees C
const DEV_CPU_FAN: u32 = 0x0011_0013; // fan rpm = value * 100
const DEV_GPU_FAN: u32 = 0x0011_0014;
const DEV_SYS_FAN: u32 = 0x0011_0031;

// Throttle-thermal-policy values as exposed by ASUS ATK ACPI.
// NOTE: the UI label "Performance" corresponds to ACPI value 0,
// which older code/docs call "Balanced". They are the same value.
pub const MODE_PERFORMANCE: u32 = 0; // Armoury Crate "Performance" (middle tier)
pub const MODE_TURBO: u32 = 1; // Armoury Crate "Turbo"
pub const MODE_SILENT: u32 = 2; // Armoury Crate "Silent"

// Armoury Crate's own state, shared by both the GUI and the keyboard hotkey.
// The firmware's DSTS read is write-only on this hardware, so these registry
// values are the only readable source of the current mode. Armoury uses a
// DIFFERENT numbering than the ACPI values above (its "ordinal"):
// 0=Windows, 1=Silent, 2=Performance, 3=Turbo, 4=Manual.
//   External\SelectedMode      = 1 << ordinal  (a one-bit bitmask)
//   ROG ATKStatus\ThrottleModeOn{AC,DC} = ordinal  (per power source)
const REG_THROTTLE_EXTERNAL: &str = r"SOFTWARE\ASUS\Armoury Crate Service\ThrottlePlugin\External";
const REG_THROTTLE_ATK: &str =
    r"SOFTWARE\ASUS\Armoury Crate Service\ThrottlePlugin\ROG ATKStatus";

/// Map an ACPI mode value to Armoury Crate's ordinal numbering.
fn armoury_ordinal(mode: u32) -> u32 {
    match mode {
        MODE_SILENT => 1,
        MODE_PERFORMANCE => 2,
        MODE_TURBO => 3,
        _ => 2,
    }
}

/// Name a mode from Armoury's `SelectedMode` bitmask (its set bit is the ordinal).
fn mode_name_from_selected(selected: u32) -> &'static str {
    match selected.trailing_zeros() {
        0 => "windows",
        1 => "silent",
        2 => "performance",
        3 => "turbo",
        4 => "manual",
        _ => "unknown",
    }
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

pub struct AsusAcpi {
    handle: windows_sys::Win32::Foundation::HANDLE,
}

impl AsusAcpi {
    pub fn open() -> io::Result<Self> {
        let path = wide(r"\\.\ATKACPI");
        let handle = unsafe {
            CreateFileW(
                path.as_ptr(),
                GENERIC_READ | GENERIC_WRITE,
                FILE_SHARE_READ | FILE_SHARE_WRITE,
                ptr::null(),
                OPEN_EXISTING,
                0,
                ptr::null_mut(),
            )
        };
        if handle == INVALID_HANDLE_VALUE {
            return Err(io::Error::last_os_error());
        }
        Ok(Self { handle })
    }

    /// Invoke an ACPI method. The driver expects the input buffer laid out as
    /// `[method_magic][args_len][args...]`, and writes a status structure back
    /// into the (deliberately oversized) output buffer; the first 4 bytes are
    /// the meaningful i32 result.
    fn call_method(&self, method: u32, args: &[u8]) -> io::Result<[u8; 16]> {
        let mut buf = Vec::with_capacity(8 + args.len());
        buf.extend_from_slice(&method.to_le_bytes());
        buf.extend_from_slice(&(args.len() as u32).to_le_bytes());
        buf.extend_from_slice(args);

        let mut out = [0u8; 16];
        let mut returned: u32 = 0;
        let ok = unsafe {
            DeviceIoControl(
                self.handle,
                ATK_CTRL,
                buf.as_ptr() as *const _,
                buf.len() as u32,
                out.as_mut_ptr() as *mut _,
                out.len() as u32,
                &mut returned,
                ptr::null_mut(),
            )
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(out)
    }

    /// DEVS: set device status. args = [device_id][value].
    pub fn device_set(&self, device_id: u32, value: u32) -> io::Result<i32> {
        let mut args = [0u8; 8];
        args[0..4].copy_from_slice(&device_id.to_le_bytes());
        args[4..8].copy_from_slice(&value.to_le_bytes());
        let out = self.call_method(DEVS_MAGIC, &args)?;
        Ok(i32::from_le_bytes(out[0..4].try_into().unwrap()))
    }

    /// DSTS: get device status. args = [device_id].
    /// Returned value has bit 0x10000 (65536) set when supported; low bits hold state.
    pub fn device_get(&self, device_id: u32) -> io::Result<i32> {
        let out = self.call_method(DSTS_MAGIC, &device_id.to_le_bytes())?;
        Ok(i32::from_le_bytes(out[0..4].try_into().unwrap()))
    }

    pub fn set_operating_mode(&self, mode: u32) -> io::Result<i32> {
        self.device_set(DEV_THERMAL_POLICY, mode)
    }
}

/// Read a REG_DWORD from HKLM. Forces the 64-bit view so a 32-bit build would
/// still hit the same keys a 64-bit Armoury wrote.
fn reg_read_dword(subkey: &str, value: &str) -> io::Result<u32> {
    let sub = wide(subkey);
    let val = wide(value);
    let mut hkey: HKEY = ptr::null_mut();
    let rc = unsafe {
        RegOpenKeyExW(
            HKEY_LOCAL_MACHINE,
            sub.as_ptr(),
            0,
            KEY_READ | KEY_WOW64_64KEY,
            &mut hkey,
        )
    };
    if rc != 0 {
        return Err(io::Error::from_raw_os_error(rc as i32));
    }
    let mut data: u32 = 0;
    let mut size: u32 = 4;
    let mut kind: u32 = 0;
    let rc = unsafe {
        RegQueryValueExW(
            hkey,
            val.as_ptr(),
            ptr::null(),
            &mut kind,
            &mut data as *mut u32 as *mut u8,
            &mut size,
        )
    };
    unsafe { RegCloseKey(hkey) };
    if rc != 0 {
        return Err(io::Error::from_raw_os_error(rc as i32));
    }
    Ok(data)
}

/// Write a REG_DWORD to HKLM. Requires elevation (the ASUS keys are under HKLM).
fn reg_write_dword(subkey: &str, value: &str, data: u32) -> io::Result<()> {
    let sub = wide(subkey);
    let val = wide(value);
    let mut hkey: HKEY = ptr::null_mut();
    let rc = unsafe {
        RegOpenKeyExW(
            HKEY_LOCAL_MACHINE,
            sub.as_ptr(),
            0,
            KEY_SET_VALUE | KEY_WOW64_64KEY,
            &mut hkey,
        )
    };
    if rc != 0 {
        return Err(io::Error::from_raw_os_error(rc as i32));
    }
    let rc = unsafe {
        RegSetValueExW(
            hkey,
            val.as_ptr(),
            0,
            REG_DWORD,
            &data as *const u32 as *const u8,
            4,
        )
    };
    unsafe { RegCloseKey(hkey) };
    if rc != 0 {
        return Err(io::Error::from_raw_os_error(rc as i32));
    }
    Ok(())
}

/// True on AC (or if the status can't be read); false only when definitely on battery.
/// ACLineStatus: 0 = battery, 1 = AC, 255 = unknown.
fn on_ac_power() -> bool {
    let mut status: SYSTEM_POWER_STATUS = unsafe { std::mem::zeroed() };
    let ok = unsafe { GetSystemPowerStatus(&mut status) };
    !(ok != 0 && status.ACLineStatus == 0)
}

/// Record a mode change in the registry that Armoury Crate and the hotkey also
/// write. NOTE: Armoury does not *read* these back — it keeps the live mode in
/// its service's memory — so this does NOT update the GUI/OSD. The point is only
/// to keep `SelectedMode` an accurate shared log: because the hotkey, the GUI,
/// and this tool all write it, a later bare read reports whoever set the mode last.
fn sync_armoury_registry(mode: u32) -> io::Result<()> {
    let ord = armoury_ordinal(mode);
    reg_write_dword(REG_THROTTLE_EXTERNAL, "SelectedMode", 1u32 << ord)?;
    let power_value = if on_ac_power() {
        "ThrottleModeOnAC"
    } else {
        "ThrottleModeOnDC"
    };
    reg_write_dword(REG_THROTTLE_ATK, power_value, ord)
}

impl Drop for AsusAcpi {
    fn drop(&mut self) {
        unsafe { CloseHandle(self.handle) };
    }
}

fn parse_mode(arg: &str) -> Option<u32> {
    match arg.to_ascii_lowercase().as_str() {
        "silent" | "quiet" => Some(MODE_SILENT),
        "performance" | "perf" => Some(MODE_PERFORMANCE),
        "turbo" => Some(MODE_TURBO),
        _ => None,
    }
}

fn mode_name(mode: i32) -> &'static str {
    match mode as u32 {
        MODE_PERFORMANCE => "performance",
        MODE_TURBO => "turbo",
        MODE_SILENT => "silent",
        _ => "unknown",
    }
}

/// Apply a mode: actuate the hardware (DEVS, the real effect — works even with
/// Armoury's service stopped), then best-effort record it in the Armoury registry
/// log. The hardware result is the `io::Result`; the registry-sync error (if any,
/// e.g. unelevated `Access denied`) is returned separately so callers can decide
/// how loudly to complain.
fn set_mode(mode: u32) -> io::Result<Option<io::Error>> {
    let acpi = AsusAcpi::open()?;
    let raw = acpi.device_get(DEV_THERMAL_POLICY)?;
    if raw & 0x10000 == 0 {
        eprintln!(
            "warning: thermal-policy device 0x{DEV_THERMAL_POLICY:08X} did not report supported \
             (raw=0x{raw:X}); device ID may differ on this model"
        );
    }
    acpi.set_operating_mode(mode)?;
    Ok(sync_armoury_registry(mode).err())
}

/// Current mode from Armoury's shared registry log (the firmware DSTS read is
/// write-only on this hardware, so this is the only readable source).
fn current_mode() -> &'static str {
    reg_read_dword(REG_THROTTLE_EXTERNAL, "SelectedMode")
        .map(mode_name_from_selected)
        .unwrap_or("unknown")
}

const DEFAULT_ADDR: &str = "0.0.0.0:8787";

/// Run the HTTP control server (background threads) and show the native status/control
/// window on the main thread. Bind `0.0.0.0` so WSL2 (NAT networking) can reach it via
/// the Windows host's gateway address.
fn serve(addr: &str) -> io::Result<()> {
    let listener = TcpListener::bind(addr)?;
    eprintln!("asusmode serving on http://{addr} (GET /mode, GET /mode/<name>)");
    thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            thread::spawn(move || handle_connection(stream));
        }
    });

    // Hide our console only if we own it (Task Scheduler gives us a fresh one); never
    // hide a shell we were launched from interactively.
    hide_own_console();
    if let Err(e) = run_window() {
        // Headless/no window station: fall back to the in-place console status line.
        eprintln!("window unavailable ({e}); showing console status instead");
        status_loop();
    }
    Ok(())
}

/// Repaint a single status line in place — the fallback display when no window can be
/// created (e.g. a headless session).
fn status_loop() -> ! {
    loop {
        print!("\r  current mode: {:<12}", current_mode());
        let _ = io::stdout().flush();
        thread::sleep(Duration::from_secs(1));
    }
}

/// As a GUI-subsystem app we have no console, so CLI output would go nowhere. Reattach to
/// the launching terminal's console (if any) and point stdout/stderr at it. No-op when
/// there's no parent console (e.g. double-clicked), which is fine — there's nothing to
/// print to.
fn attach_console() {
    unsafe {
        if AttachConsole(ATTACH_PARENT_PROCESS) == 0 {
            return;
        }
        point_at_console(STD_OUTPUT_HANDLE);
        point_at_console(STD_ERROR_HANDLE);
    }
}

/// Point a std handle at the attached console, but only if it isn't already a valid
/// handle — so an existing pipe/file redirection (`asusmode | foo`) is left intact.
unsafe fn point_at_console(which: STD_HANDLE) {
    unsafe {
        let current = GetStdHandle(which);
        if !current.is_null() && current != INVALID_HANDLE_VALUE {
            return;
        }
        let conout = CreateFileW(
            wide("CONOUT$").as_ptr(),
            GENERIC_WRITE,
            FILE_SHARE_WRITE,
            ptr::null(),
            OPEN_EXISTING,
            0,
            ptr::null_mut(),
        );
        if conout != INVALID_HANDLE_VALUE {
            SetStdHandle(which, conout);
        }
    }
}

/// Hide the console window, but only when this process is the sole owner of it (i.e.
/// Task Scheduler allocated it for us). If a shell is also attached, leave it alone.
fn hide_own_console() {
    unsafe {
        let mut list = [0u32; 2];
        if GetConsoleProcessList(list.as_mut_ptr(), list.len() as u32) == 1 {
            let console = GetConsoleWindow();
            if !console.is_null() {
                ShowWindow(console, SW_HIDE);
            }
        }
    }
}

/// Read a DSTS sensor: the low word when the device reports supported, else None.
fn read_sensor(acpi: &AsusAcpi, id: u32) -> Option<i32> {
    acpi.device_get(id)
        .ok()
        .filter(|v| v & 0x10000 != 0)
        .map(|v| v & 0xFFFF)
}

/// Capitalize the first letter for display ("turbo" -> "Turbo").
fn title_case(s: &str) -> String {
    let mut chars = s.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
        None => String::new(),
    }
}

/// GPU temperature via NVIDIA NVML (the ASUS ACPI doesn't expose it). NVML is loaded
/// lazily and the result cached, so a missing/failed NVML isn't retried every refresh.
mod nvml {
    use core::ffi::c_void;
    use std::cell::RefCell;
    use std::mem::transmute;
    use windows_sys::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};

    type GetTempFn = unsafe extern "C" fn(*mut c_void, u32, *mut u32) -> i32;

    struct Nvml {
        get_temp: GetTempFn,
        device: *mut c_void,
    }

    impl Nvml {
        fn load() -> Option<Nvml> {
            unsafe {
                let lib = LoadLibraryW(super::wide("nvml.dll").as_ptr());
                if lib.is_null() {
                    return None;
                }
                let init: unsafe extern "C" fn() -> i32 =
                    transmute(GetProcAddress(lib, c"nvmlInit_v2".as_ptr().cast())?);
                let get_handle: unsafe extern "C" fn(u32, *mut *mut c_void) -> i32 =
                    transmute(GetProcAddress(lib, c"nvmlDeviceGetHandleByIndex_v2".as_ptr().cast())?);
                let get_temp: GetTempFn =
                    transmute(GetProcAddress(lib, c"nvmlDeviceGetTemperature".as_ptr().cast())?);
                if init() != 0 {
                    return None;
                }
                let mut device: *mut c_void = core::ptr::null_mut();
                if get_handle(0, &mut device) != 0 {
                    return None;
                }
                Some(Nvml { get_temp, device })
            }
        }

        fn temp(&self) -> Option<i32> {
            unsafe {
                let mut t = 0u32;
                // sensor type NVML_TEMPERATURE_GPU = 0
                if (self.get_temp)(self.device, 0, &mut t) == 0 {
                    Some(t as i32)
                } else {
                    None
                }
            }
        }
    }

    thread_local! {
        static NVML: RefCell<Option<Option<Nvml>>> = const { RefCell::new(None) };
    }

    /// GPU temperature in °C, or None (no NVIDIA GPU, NVML missing, or the dGPU is off).
    pub fn gpu_temp() -> Option<i32> {
        NVML.with(|cell| {
            let mut slot = cell.borrow_mut();
            if slot.is_none() {
                *slot = Some(Nvml::load());
            }
            slot.as_ref().unwrap().as_ref().and_then(Nvml::temp)
        })
    }
}

// ---- native window ----------------------------------------------------------------

const WIN_W: i32 = 300;
const WIN_H: i32 = 260;
const SS_CENTER: u32 = 0x0000_0001; // not re-exported by windows-sys
const SS_ETCHEDVERT: u32 = 0x0000_0011; // etched vertical divider line
const ID_LABEL: i32 = 100;
const ID_TEMP: i32 = 101;
const ID_TEMP_GPU: i32 = 115;
const ID_TEMPS_HDR: i32 = 110;
const ID_FANS_HDR: i32 = 111;
const ID_FAN_CPU: i32 = 112;
const ID_FAN_GPU: i32 = 113;
const ID_FAN_SYS: i32 = 114;

// Pass 2: push-like mode buttons (active one stays "pressed") + per-mode background tint.
const BS_CHECKBOX: u32 = 0x0000_0002;
const BS_PUSHLIKE: u32 = 0x0000_1000;
const BM_SETCHECK: u32 = 0x00F1;
const RDW_INVALIDATE: u32 = 0x0001;
const RDW_ERASE: u32 = 0x0004;
const RDW_ALLCHILDREN: u32 = 0x0080;

const fn rgb(r: u32, g: u32, b: u32) -> u32 {
    r | (g << 8) | (b << 16)
}
// Subtle tints, indexed by ACPI mode value: 0 = Performance, 1 = Turbo, 2 = Silent.
const TINTS: [u32; 3] = [
    rgb(0xE8, 0xF2, 0xE8), // performance: faint green
    rgb(0xFA, 0xE7, 0xE4), // turbo: faint warm red
    rgb(0xE8, 0xEF, 0xFA), // silent: faint cool blue
];
const TINT_NEUTRAL: u32 = rgb(0xF0, 0xF0, 0xF0);

thread_local! {
    static CUR_MODE: std::cell::Cell<i32> = const { std::cell::Cell::new(-2) };
    static BRUSHES: std::cell::RefCell<Option<[isize; 4]>> = const { std::cell::RefCell::new(None) };
}

/// The shown mode as an ACPI value, or None for windows/manual/unknown.
fn current_mode_value() -> Option<u32> {
    match current_mode() {
        "silent" => Some(MODE_SILENT),
        "performance" => Some(MODE_PERFORMANCE),
        "turbo" => Some(MODE_TURBO),
        _ => None,
    }
}

/// The mode last recorded by `refresh_ui`, used by the paint handlers.
fn cached_mode() -> Option<u32> {
    let v = CUR_MODE.with(|c| c.get());
    (v >= 0).then_some(v as u32)
}

fn tint_color(mode: Option<u32>) -> u32 {
    match mode {
        Some(m) if (m as usize) < TINTS.len() => TINTS[m as usize],
        _ => TINT_NEUTRAL,
    }
}

fn tint_brush(mode: Option<u32>) -> HBRUSH {
    BRUSHES.with(|c| {
        let mut b = c.borrow_mut();
        if b.is_none() {
            unsafe {
                *b = Some([
                    CreateSolidBrush(TINTS[0]) as isize,
                    CreateSolidBrush(TINTS[1]) as isize,
                    CreateSolidBrush(TINTS[2]) as isize,
                    CreateSolidBrush(TINT_NEUTRAL) as isize,
                ]);
            }
        }
        let idx = match mode {
            Some(m) if (m as usize) < 3 => m as usize,
            _ => 3,
        };
        b.unwrap()[idx] as HBRUSH
    })
}
// Button control IDs double as the mode (+1, so none is 0).
const ID_SILENT: i32 = MODE_SILENT as i32 + 1;
const ID_PERFORMANCE: i32 = MODE_PERFORMANCE as i32 + 1;
const ID_TURBO: i32 = MODE_TURBO as i32 + 1;

fn pos_file() -> Option<PathBuf> {
    std::env::var_os("LOCALAPPDATA").map(|d| PathBuf::from(d).join("asusmode").join("window.pos"))
}

fn load_pos() -> Option<(i32, i32)> {
    let text = std::fs::read_to_string(pos_file()?).ok()?;
    let mut it = text.split_whitespace();
    let x = it.next()?.parse().ok()?;
    let y = it.next()?.parse().ok()?;
    Some((x, y))
}

fn save_pos(x: i32, y: i32) {
    if let Some(path) = pos_file() {
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let _ = std::fs::write(path, format!("{x} {y}"));
    }
}

/// Clamp a top-left so the whole window sits within the virtual desktop (the union of
/// all monitors), bringing a now-offscreen saved position back into view.
fn clamp_onscreen(x: i32, y: i32) -> (i32, i32) {
    unsafe {
        let vx = GetSystemMetrics(SM_XVIRTUALSCREEN);
        let vy = GetSystemMetrics(SM_YVIRTUALSCREEN);
        let vw = GetSystemMetrics(SM_CXVIRTUALSCREEN);
        let vh = GetSystemMetrics(SM_CYVIRTUALSCREEN);
        let nx = x.clamp(vx, (vx + vw - WIN_W).max(vx));
        let ny = y.clamp(vy, (vy + vh - WIN_H).max(vy));
        (nx, ny)
    }
}

unsafe fn make_font(height: i32, weight: i32) -> windows_sys::Win32::Graphics::Gdi::HFONT {
    let face = wide("Segoe UI");
    // charset=DEFAULT_CHARSET(1), quality=CLEARTYPE_QUALITY(5); rest defaulted.
    unsafe { CreateFontW(height, 0, 0, 0, weight, 0, 0, 0, 1, 0, 0, 5, 0, face.as_ptr()) }
}

unsafe fn make_child(
    parent: HWND,
    class: &str,
    text: &str,
    style: u32,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    id: i32,
    font: windows_sys::Win32::Graphics::Gdi::HFONT,
) {
    let class_w = wide(class);
    let text_w = wide(text);
    unsafe {
        let hwnd = CreateWindowExW(
            0,
            class_w.as_ptr(),
            text_w.as_ptr(),
            WS_CHILD | WS_VISIBLE | style,
            x,
            y,
            w,
            h,
            parent,
            id as usize as _,
            GetModuleHandleW(ptr::null()),
            ptr::null(),
        );
        SendMessageW(hwnd, WM_SETFONT, font as usize, 1);
    }
}

unsafe fn set_text(hwnd: HWND, id: i32, s: &str) {
    unsafe {
        let w = wide(s);
        SetWindowTextW(GetDlgItem(hwnd, id), w.as_ptr());
    }
}

unsafe fn refresh_ui(hwnd: HWND) {
    unsafe {
        set_text(hwnd, ID_LABEL, &title_case(current_mode()));

        let acpi = AsusAcpi::open().ok();
        let read = |id: u32| acpi.as_ref().and_then(|a| read_sensor(a, id));

        let temp = |name: &str, o: Option<i32>| match o {
            Some(t) => format!("{name} {t}\u{00B0}C"),
            None => format!("{name} --\u{00B0}C"),
        };
        set_text(hwnd, ID_TEMP, &temp("CPU", read(DEV_CPU_TEMP)));
        set_text(hwnd, ID_TEMP_GPU, &temp("GPU", nvml::gpu_temp()));

        let fan = |name: &str, o: Option<i32>| match o {
            Some(v) => format!("{name} {}", v * 100),
            None => format!("{name} --"),
        };
        set_text(hwnd, ID_FAN_CPU, &fan("CPU", read(DEV_CPU_FAN)));
        set_text(hwnd, ID_FAN_GPU, &fan("GPU", read(DEV_GPU_FAN)));
        set_text(hwnd, ID_FAN_SYS, &fan("SYS", read(DEV_SYS_FAN)));

        // Highlight the active mode's button and, on a change, retint the background.
        let mv = current_mode_value();
        for &(id, mode) in &[
            (ID_SILENT, MODE_SILENT),
            (ID_PERFORMANCE, MODE_PERFORMANCE),
            (ID_TURBO, MODE_TURBO),
        ] {
            let checked = (mv == Some(mode)) as usize;
            SendMessageW(GetDlgItem(hwnd, id), BM_SETCHECK, checked, 0);
        }
        let mvi = mv.map(|m| m as i32).unwrap_or(-1);
        let changed = CUR_MODE.with(|c| c.replace(mvi) != mvi);
        if changed {
            RedrawWindow(
                hwnd,
                ptr::null(),
                ptr::null_mut(),
                RDW_INVALIDATE | RDW_ERASE | RDW_ALLCHILDREN,
            );
        }
    }
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    unsafe {
        match msg {
            WM_CREATE => {
                let title = make_font(-40, 600);
                let btn = make_font(-18, 500);
                let hdr = make_font(-13, 600);
                let temp_font = make_font(-21, 600);
                let fan_font = make_font(-19, 500);
                make_child(
                    hwnd, "STATIC", "", SS_CENTER, 12, 14, WIN_W - 36, 48, ID_LABEL, title,
                );
                let bstyle = WS_TABSTOP | BS_PUSHLIKE | BS_CHECKBOX;
                make_child(
                    hwnd, "BUTTON", "Silent", bstyle, 10, 68, 84, 42, ID_SILENT, btn,
                );
                make_child(
                    hwnd, "BUTTON", "Perf.", bstyle, 102, 68, 84, 42, ID_PERFORMANCE, btn,
                );
                make_child(
                    hwnd, "BUTTON", "Turbo", bstyle, 194, 68, 84, 42, ID_TURBO, btn,
                );
                // Bottom: Temps (left) | Fans (right), split by an etched divider.
                make_child(
                    hwnd, "STATIC", "Temps", SS_CENTER, 8, 120, 132, 18, ID_TEMPS_HDR, hdr,
                );
                make_child(
                    hwnd, "STATIC", "Fans (rpm)", SS_CENTER, 148, 120, 132, 18, ID_FANS_HDR, hdr,
                );
                make_child(
                    hwnd, "STATIC", "", SS_ETCHEDVERT, 144, 122, 2, 96, 119, hdr,
                );
                make_child(
                    hwnd, "STATIC", "", SS_CENTER, 8, 140, 132, 26, ID_TEMP, temp_font,
                );
                make_child(
                    hwnd, "STATIC", "", SS_CENTER, 8, 166, 132, 26, ID_TEMP_GPU, temp_font,
                );
                make_child(
                    hwnd, "STATIC", "", SS_CENTER, 148, 140, 132, 26, ID_FAN_CPU, fan_font,
                );
                make_child(
                    hwnd, "STATIC", "", SS_CENTER, 148, 166, 132, 26, ID_FAN_GPU, fan_font,
                );
                make_child(
                    hwnd, "STATIC", "", SS_CENTER, 148, 192, 132, 26, ID_FAN_SYS, fan_font,
                );
                SetTimer(hwnd, 1, 1000, None);
                refresh_ui(hwnd);
                0
            }
            WM_COMMAND => {
                let id = (wparam & 0xFFFF) as i32;
                let mode = match id {
                    ID_SILENT => Some(MODE_SILENT),
                    ID_PERFORMANCE => Some(MODE_PERFORMANCE),
                    ID_TURBO => Some(MODE_TURBO),
                    _ => None,
                };
                if let Some(m) = mode {
                    let _ = set_mode(m);
                    refresh_ui(hwnd);
                }
                0
            }
            WM_TIMER => {
                refresh_ui(hwnd);
                0
            }
            WM_ERASEBKGND => {
                let hdc = wparam as HDC;
                let mut r: RECT = std::mem::zeroed();
                GetClientRect(hwnd, &mut r);
                FillRect(hdc, &r, tint_brush(cached_mode()));
                1
            }
            WM_CTLCOLORSTATIC => {
                // Blend the static labels into the tinted background.
                let hdc = wparam as HDC;
                let mode = cached_mode();
                SetBkColor(hdc, tint_color(mode));
                tint_brush(mode) as LRESULT
            }
            WM_EXITSIZEMOVE | WM_DESTROY => {
                let mut r: RECT = std::mem::zeroed();
                if GetWindowRect(hwnd, &mut r) != 0 {
                    save_pos(r.left, r.top);
                }
                if msg == WM_DESTROY {
                    PostQuitMessage(0);
                }
                0
            }
            _ => DefWindowProcW(hwnd, msg, wparam, lparam),
        }
    }
}

fn run_window() -> io::Result<()> {
    unsafe {
        let hinstance: HINSTANCE = GetModuleHandleW(ptr::null());
        let class_name = wide("asusmodeWindow");
        let wc = WNDCLASSW {
            style: 0,
            lpfnWndProc: Some(wndproc),
            cbClsExtra: 0,
            cbWndExtra: 0,
            hInstance: hinstance,
            hIcon: ptr::null_mut(),
            hCursor: LoadCursorW(ptr::null_mut(), IDC_ARROW),
            hbrBackground: 16 as *mut core::ffi::c_void, // COLOR_BTNFACE + 1
            lpszMenuName: ptr::null(),
            lpszClassName: class_name.as_ptr(),
        };
        if RegisterClassW(&wc) == 0 {
            return Err(io::Error::last_os_error());
        }

        let (x, y) = match load_pos() {
            Some((sx, sy)) => clamp_onscreen(sx, sy),
            None => (CW_USEDEFAULT, CW_USEDEFAULT),
        };
        let title = wide("asusmode");
        // Fixed-size widget: caption + sysmenu + minimize, but no resize/maximize.
        let hwnd = CreateWindowExW(
            0,
            class_name.as_ptr(),
            title.as_ptr(),
            WS_CAPTION | WS_SYSMENU | WS_MINIMIZEBOX | WS_VISIBLE,
            x,
            y,
            WIN_W,
            WIN_H,
            ptr::null_mut(),
            ptr::null_mut(),
            hinstance,
            ptr::null(),
        );
        if hwnd.is_null() {
            return Err(io::Error::last_os_error());
        }

        let mut msg: MSG = std::mem::zeroed();
        while GetMessageW(&mut msg, ptr::null_mut(), 0, 0) > 0 {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
    Ok(())
}

fn handle_connection(stream: TcpStream) {
    // We route purely on the request line; read it, then drain the headers.
    let request_line = {
        let mut reader = BufReader::new(&stream);
        let mut line = String::new();
        if reader.read_line(&mut line).is_err() {
            return;
        }
        let mut header = String::new();
        loop {
            header.clear();
            match reader.read_line(&mut header) {
                Ok(0) => break,
                Ok(_) if header == "\r\n" || header == "\n" => break,
                Ok(_) => {}
                Err(_) => return,
            }
        }
        line
    };

    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or("");
    let path = parts.next().unwrap_or("");
    let (status, body) = route(method, path);

    let response = format!(
        "HTTP/1.1 {status}\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let mut w = &stream;
    let _ = w.write_all(response.as_bytes());
}

/// Route on method + path. Both GET and POST may set, so `curl host/mode/turbo`
/// works with no flags. Request bodies are ignored.
fn route(method: &str, path: &str) -> (&'static str, String) {
    let path = path.trim_end_matches('/');
    if matches!(method, "GET" | "POST") && (path.is_empty() || path == "/mode") {
        return ("200 OK", format!("{}\n", current_mode()));
    }
    if let Some(name) = path.strip_prefix("/mode/") {
        return match parse_mode(name) {
            Some(mode) => match set_mode(mode) {
                Ok(sync_err) => {
                    if let Some(e) = sync_err {
                        eprintln!("\nregistry sync failed: {e}");
                    }
                    ("200 OK", format!("{}\n", mode_name(mode as i32)))
                }
                Err(e) => ("500 Internal Server Error", format!("error: {e}\n")),
            },
            None => (
                "400 Bad Request",
                format!("unknown mode '{name}'; use silent|performance|turbo\n"),
            ),
        };
    }
    ("404 Not Found", "not found\n".to_string())
}

fn main() -> io::Result<()> {
    let mut args = std::env::args().skip(1);
    let first = args.next();
    // CLI paths need a console for their output; `serve` is purely windowed.
    if first.as_deref() != Some("serve") {
        attach_console();
    }
    match first.as_deref() {
        Some("serve") => {
            let addr = args.next().unwrap_or_else(|| DEFAULT_ADDR.to_string());
            serve(&addr)
        }
        Some("raw") => {
            // Debug: read an arbitrary DSTS device id, for probing sensors.
            let id = args
                .next()
                .and_then(|s| u32::from_str_radix(s.trim_start_matches("0x"), 16).ok());
            let Some(id) = id else {
                eprintln!("usage: asusmode raw <hexid>");
                std::process::exit(2);
            };
            let v = AsusAcpi::open()?.device_get(id)?;
            println!("0x{id:08X} -> {v} (0x{v:08X})  low8={}  low16={}", v & 0xFF, v & 0xFFFF);
            Ok(())
        }
        Some("sweep") => {
            // Debug: scan a range of DSTS device ids, printing those that respond.
            let start = args
                .next()
                .and_then(|s| u32::from_str_radix(s.trim_start_matches("0x"), 16).ok())
                .unwrap_or(0x0011_0000);
            let count = args.next().and_then(|s| s.parse::<u32>().ok()).unwrap_or(64);
            let acpi = AsusAcpi::open()?;
            for i in 0..count {
                let id = start + i;
                if let Ok(v) = acpi.device_get(id) {
                    println!(
                        "0x{id:08X} -> {v} (0x{v:08X})  low16={}  supported={}",
                        v & 0xFFFF,
                        v & 0x10000 != 0
                    );
                }
            }
            Ok(())
        }
        Some(a) => {
            let Some(mode) = parse_mode(a) else {
                eprintln!("usage: asusmode [silent|performance|turbo] | serve [addr]");
                std::process::exit(2);
            };
            match set_mode(mode)? {
                None => println!("mode set to {}", mode_name(mode as i32)),
                Some(e) => println!(
                    "mode set to {} (hardware changed, but registry sync failed: {e}; run elevated)",
                    mode_name(mode as i32)
                ),
            }
            Ok(())
        }
        None => {
            println!("current mode = {}", current_mode());
            Ok(())
        }
    }
}
