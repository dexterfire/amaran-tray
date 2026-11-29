$ErrorActionPreference = 'Stop'
Add-Type @"
using System;
using System.Text;
using System.Runtime.InteropServices;
public class K {
  [DllImport("user32.dll")] public static extern void keybd_event(byte bVk, byte bScan, uint dwFlags, UIntPtr dwExtraInfo);
}
"@
function GetLamp {
  $raw = node probe\control.mjs get
  return ($raw | ConvertFrom-Json)
}
function TapKeys([int[]]$keys) {
  foreach ($k in $keys) { [K]::keybd_event([byte]$k, 0, 0, [UIntPtr]::Zero) }
  Start-Sleep -Milliseconds 60
  for ($i = $keys.Count - 1; $i -ge 0; $i--) { [K]::keybd_event([byte]$keys[$i], 0, 2, [UIntPtr]::Zero) }
}
"start: " + ((GetLamp) | ConvertTo-Json -Compress)
TapKeys @(0x11,0x12,0x26)
Start-Sleep -Seconds 2
"after +10: " + ((GetLamp) | ConvertTo-Json -Compress)
TapKeys @(0x11,0x12,0x26)
Start-Sleep -Seconds 2
"after +10 again: " + ((GetLamp) | ConvertTo-Json -Compress)
TapKeys @(0x11,0x12,0x28)
Start-Sleep -Seconds 2
"after -10: " + ((GetLamp) | ConvertTo-Json -Compress)
