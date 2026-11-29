$exe='E:\MyApps\amaran-tray\target\release\amaran-bridge.exe'
$base='E:\MyApps\amaran-tray\target\release\sweepbase.log'
$found=@()
foreach ($sel in 0x00..0x3F) {
  $log = 'E:\MyApps\amaran-tray\target\release\sweep-' + ('{0:x2}' -f $sel) + '.log'
  Remove-Item $log -ErrorAction SilentlyContinue
  $env:AMARAN_BRIDGE_SRC='1'; $env:AMARAN_BRIDGE_VENDOR='1'
  $env:AMARAN_BRIDGE_VENDOR_SEL = ('0x{0:x}' -f $sel)
  $p = Start-Process -FilePath $exe -ArgumentList '--verbose' -RedirectStandardError $log -PassThru -WindowStyle Hidden
  Start-Sleep -Milliseconds 7000
  $null = & node E:\MyApps\amaran-tray\probe\control.mjs set 91 2>&1
  Start-Sleep -Milliseconds 1500
  $txt = (Get-Content $log -ErrorAction SilentlyContinue) -join "`n"
  $vendor = ([regex]::Matches($txt,'vendor write ([0-9a-f]+)') | ForEach-Object { $_.Groups[1].Value }) -join ','
  $nonGeneric = [regex]::Matches($txt,'status 0002 seq \d+: ([0-9a-f]+)') | ForEach-Object { $_.Groups[1].Value } | Where-Object { $_ -notmatch '^(82 04|8204|8208)' }
  if ($nonGeneric) { $found += ("SEL=0x{0:x} NON-GENERIC {1}" -f $sel, ($nonGeneric -join ',')) }
  Write-Host ("sel=0x{0:x} vendor={1} nongeneric={2}" -f $sel, $vendor, (($nonGeneric | Out-String).Trim()))
  Stop-Process -Id $p.Id -Force -ErrorAction SilentlyContinue
  Start-Sleep -Milliseconds 900
}
Write-Host "=== FOUND: $($found.Count) ==="
$found | ForEach-Object { Write-Host $_ }
