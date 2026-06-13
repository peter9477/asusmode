# Elevated, self-diagnosing helper: find the asusmode window by class via EnumWindows
# (robust to MainWindowHandle quirks) and drive its Turbo button through WM_COMMAND.
# Writes a log we can read back from the unelevated shell.
$log = Join-Path $env:TEMP 'asusmode_inject.log'
Add-Type @"
using System;
using System.Text;
using System.Collections.Generic;
using System.Runtime.InteropServices;
public class Enumer {
  public delegate bool EnumProc(IntPtr h, IntPtr l);
  [DllImport("user32.dll")] public static extern bool EnumWindows(EnumProc cb, IntPtr l);
  [DllImport("user32.dll")] public static extern uint GetWindowThreadProcessId(IntPtr h, out uint pid);
  [DllImport("user32.dll", CharSet=CharSet.Unicode)] public static extern int GetClassName(IntPtr h, StringBuilder s, int n);
  [DllImport("user32.dll")] public static extern IntPtr SendMessage(IntPtr h, uint m, IntPtr w, IntPtr l);
  [DllImport("user32.dll")] public static extern IntPtr GetThreadDesktop(uint t);
  [DllImport("kernel32.dll")] public static extern uint GetCurrentThreadId();
  [DllImport("user32.dll", CharSet=CharSet.Unicode)] public static extern bool GetUserObjectInformation(IntPtr h, int i, StringBuilder p, int n, out int need);
  public static List<string> Log = new List<string>();
  public static IntPtr Found = IntPtr.Zero;
  static bool Cb(IntPtr h, IntPtr l) {
    var sb = new StringBuilder(128); GetClassName(h, sb, 128);
    if (sb.ToString() == "asusmodeWindow") {
      uint pid; GetWindowThreadProcessId(h, out pid);
      Found = h; Log.Add("found asusmodeWindow hwnd=" + h + " pid=" + pid);
    }
    return true;
  }
  public static void Run() {
    var d = new StringBuilder(128); int need;
    GetUserObjectInformation(GetThreadDesktop(GetCurrentThreadId()), 2, d, 128, out need);
    Log.Add("elevated desktop = " + d.ToString());
    EnumWindows(Cb, IntPtr.Zero);
    if (Found != IntPtr.Zero) {
      IntPtr r = SendMessage(Found, 0x0111, (IntPtr)2, IntPtr.Zero); // WM_COMMAND, Turbo id=2
      Log.Add("sent WM_COMMAND id=2 -> " + Found + " (ret=" + r + ")");
    } else {
      Log.Add("asusmodeWindow NOT found on this desktop");
    }
  }
}
"@
[Enumer]::Run()
[Enumer]::Log | Set-Content -Encoding utf8 $log
