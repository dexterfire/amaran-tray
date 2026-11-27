$ErrorActionPreference = 'Stop'
Add-Type @"
using System;
using System.Text;
using System.Runtime.InteropServices;
public class LiveK {
  [DllImport("user32.dll")] public static extern void keybd_event(byte bVk, byte bScan, uint dwFlags, UIntPtr dwExtraInfo);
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

$exe = 'E:\MyApps\amaran-tray\target\release\amaran-tray.exe'
$proc = Get-Process -Name amaran-tray -ErrorAction SilentlyContinue | Select-Object -First 1
if (-not $proc) {
    $proc = Start-Process -FilePath $exe -PassThru
    Start-Sleep -Seconds 4
}
$pidTarget = $proc.Id

function GetLampState {
    node probe\control.mjs get | ConvertFrom-Json
}

function TapKeys([int[]]$keys) {
    foreach ($k in $keys) { [LiveK]::keybd_event([byte]$k, 0, 0, [UIntPtr]::Zero) }
    Start-Sleep -Milliseconds 60
    for ($i = $keys.Count - 1; $i -ge 0; $i--) { [LiveK]::keybd_event([byte]$keys[$i], 0, 2, [UIntPtr]::Zero) }
}

$before = GetLampState
$currentPercent = [int][math]::Round($before.intensity / 10)
$direction = if ($currentPercent -le 90) { 1 } else { -1 }
$stepKeys = if ($direction -eq 1) { @(0x11, 0x12, 0x26) } else { @(0x11, 0x12, 0x28) }
$reverseKeys = if ($direction -eq 1) { @(0x11, 0x12, 0x28) } else { @(0x11, 0x12, 0x26) }

TapKeys $stepKeys
Start-Sleep -Seconds 1
$afterStep = GetLampState

TapKeys $reverseKeys
Start-Sleep -Seconds 1
$afterReverse = GetLampState

$popup = [IntPtr]::Zero
$cb = [LiveK+EnumProc]{ param($h,$l)
    $p = 0
    [LiveK]::GetWindowThreadProcessId($h, [ref]$p) | Out-Null
    if ($p -eq $pidTarget) {
        $t = New-Object System.Text.StringBuilder 256
        [LiveK]::GetWindowTextW($h, $t, 256) | Out-Null
        if ($t.ToString() -eq 'Amaran') { $script:popup = $h }
    }
    return $true
}
[LiveK]::EnumWindows($cb, [IntPtr]::Zero) | Out-Null

$track = [IntPtr]::Zero
if ($popup -ne [IntPtr]::Zero) {
    [LiveK]::ShowWindow($popup, 5) | Out-Null
    [LiveK]::SetWindowPos($popup, [IntPtr]::Zero, 300, 300, 260, 76, 0x0040) | Out-Null
    Start-Sleep -Milliseconds 300
    $ccb = [LiveK+EnumProc]{ param($h,$l)
        $c = New-Object System.Text.StringBuilder 128
        [LiveK]::GetClassNameW($h, $c, 128) | Out-Null
        if ($c.ToString() -eq 'msctls_trackbar32') { $script:track = $h }
        return $true
    }
    [LiveK]::EnumChildWindows($popup, $ccb, [IntPtr]::Zero) | Out-Null
}

$sliderTarget = [int][math]::Min(100, [int]$currentPercent + 5)
$afterSlider = $null
if ($track -ne [IntPtr]::Zero) {
    [LiveK]::SendMessageW($track, 1058, [IntPtr]1, [IntPtr][int]$sliderTarget) | Out-Null
    Start-Sleep -Seconds 1
    $afterSlider = GetLampState
    [LiveK]::SendMessageW($track, 1058, [IntPtr]1, [IntPtr][int]$currentPercent) | Out-Null
    Start-Sleep -Seconds 1
}
$restored = GetLampState

[ordered]@{
    pid = $pidTarget
    before = $before
    stepDirection = $direction
    afterStep = $afterStep
    afterReverse = $afterReverse
    sliderTarget = $sliderTarget
    afterSlider = $afterSlider
    restored = $restored
    popup = $popup
    track = $track
} | ConvertTo-Json -Depth 6 -Compress
