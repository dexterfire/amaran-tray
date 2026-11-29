$p = Get-Process -Name amaran-tray -ErrorAction Stop | Select-Object -First 1
"working_set_mb: " + [math]::Round($p.WorkingSet64/1MB, 2)
"private_mb: " + [math]::Round($p.PrivateMemorySize64/1MB, 2)
"threads: " + $p.Threads.Count
"handles: " + $p.HandleCount
