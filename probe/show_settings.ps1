param([int]$TargetPid, [string]$Out = "E:\MyApps\amaran-tray\probe\settings.png")
Add-Type -AssemblyName System.Drawing
Add-Type @"
using System;
using System.Text;
using System.Runtime.InteropServices;
public class WShots {
  public delegate bool EnumProc(IntPtr h, IntPtr l);
  [DllImport("user32.dll")] public static extern bool EnumWindows(EnumProc cb, IntPtr l);
  [DllImport("user32.dll")] public static extern uint GetWindowThreadProcessId(IntPtr h, out uint pid);
  [DllImport("user32.dll", CharSet=CharSet.Unicode)] public static extern int GetWindowTextW(IntPtr h, StringBuilder s, int n);
  [DllImport("user32.dll")] public static extern bool ShowWindow(IntPtr h, int c);
  [DllImport("user32.dll")] public static extern bool SetWindowPos(IntPtr h, IntPtr a, int x, int y, int cx, int cy, uint f);
  [DllImport("user32.dll")] public static extern bool PrintWindow(IntPtr h, IntPtr hdc, uint flags);
  [DllImport("user32.dll")] public static extern bool GetWindowRect(IntPtr h, out RECT r);
  public struct RECT { public int Left, Top, Right, Bottom; }
}
"@
$settings = [IntPtr]::Zero
$cb = [WShots+EnumProc]{ param($h,$l)
  $p = 0
  [WShots]::GetWindowThreadProcessId($h,[ref]$p) | Out-Null
  if ($p -eq $TargetPid) {
    $t = New-Object System.Text.StringBuilder 512
    [WShots]::GetWindowTextW($h,$t,512) | Out-Null
    if ($t.ToString() -like '*Tray*') { $script:settings = $h }
  }
  return $true
}
[WShots]::EnumWindows($cb,[IntPtr]::Zero) | Out-Null
if ($settings -eq [IntPtr]::Zero) { "settings-window-not-found"; exit 1 }
[WShots]::ShowWindow($settings,5) | Out-Null
[WShots]::SetWindowPos($settings,[IntPtr]::Zero,300,200,440,300,0x0040) | Out-Null
Start-Sleep -Milliseconds 700
$r = New-Object WShots+RECT
[WShots]::GetWindowRect($settings,[ref]$r) | Out-Null
$w = [math]::Max(1,$r.Right-$r.Left); $h = [math]::Max(1,$r.Bottom-$r.Top)
$bmp = New-Object System.Drawing.Bitmap $w,$h
$g = [System.Drawing.Graphics]::FromImage($bmp)
$hdc = $g.GetHdc()
[WShots]::PrintWindow($settings,$hdc,2) | Out-Null
$g.ReleaseHdc($hdc)
$bmp.Save($Out,[System.Drawing.Imaging.ImageFormat]::Png)
"settings=$settings size=${w}x${h} out=$Out"
