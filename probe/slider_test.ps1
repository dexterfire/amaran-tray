param([int]$TargetPid, [int]$Percent)
Add-Type @"
using System;
using System.Text;
using System.Runtime.InteropServices;
public class SliderTest {
  public delegate bool EnumProc(IntPtr h, IntPtr l);
  [DllImport("user32.dll")] public static extern bool EnumWindows(EnumProc cb, IntPtr l);
  [DllImport("user32.dll")] public static extern bool EnumChildWindows(IntPtr p, EnumProc cb, IntPtr l);
  [DllImport("user32.dll")] public static extern uint GetWindowThreadProcessId(IntPtr h, out uint pid);
  [DllImport("user32.dll", CharSet=CharSet.Unicode)] public static extern int GetWindowTextW(IntPtr h, StringBuilder s, int n);
  [DllImport("user32.dll", CharSet=CharSet.Unicode)] public static extern int GetClassNameW(IntPtr h, StringBuilder s, int n);
  [DllImport("user32.dll")] public static extern bool ShowWindow(IntPtr h, int c);
  [DllImport("user32.dll")] public static extern bool SetWindowPos(IntPtr h, IntPtr a, int x, int y, int cx, int cy, uint f);
  [DllImport("user32.dll")] public static extern IntPtr SendMessageW(IntPtr h, uint m, IntPtr w, IntPtr l);
}
"@
$popup = [IntPtr]::Zero
$cb = [SliderTest+EnumProc]{ param($h,$l)
  $p = 0
  [SliderTest]::GetWindowThreadProcessId($h,[ref]$p) | Out-Null
  if ($p -eq $TargetPid) {
    $t = New-Object System.Text.StringBuilder 256
    [SliderTest]::GetWindowTextW($h,$t,256) | Out-Null
    if ($t.ToString() -eq 'Amaran') { $script:popup = $h }
  }
  return $true
}
[SliderTest]::EnumWindows($cb,[IntPtr]::Zero) | Out-Null
if ($popup -eq [IntPtr]::Zero) { "popup-not-found"; exit 1 }
[SliderTest]::ShowWindow($popup,5) | Out-Null
[SliderTest]::SetWindowPos($popup,[IntPtr]::Zero,300,300,260,76,0x0040) | Out-Null
Start-Sleep -Milliseconds 300
$track = [IntPtr]::Zero
$ccb = [SliderTest+EnumProc]{ param($h,$l)
  $c = New-Object System.Text.StringBuilder 128
  [SliderTest]::GetClassNameW($h,$c,128) | Out-Null
  if ($c.ToString() -eq 'msctls_trackbar32') { $script:track = $h }
  return $true
}
[SliderTest]::EnumChildWindows($popup,$ccb,[IntPtr]::Zero) | Out-Null
if ($track -eq [IntPtr]::Zero) { "track-not-found"; exit 1 }
[SliderTest]::SendMessageW($track,1058,[IntPtr]1,[IntPtr]$Percent) | Out-Null
"popup=$popup track=$track percent=$Percent"
