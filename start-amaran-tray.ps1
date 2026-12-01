#requires -version 5
<#
.SYNOPSIS
    One-click start of an already provisioned Amaran Tray + amaran-bridge.

.DESCRIPTION
    Starts amaran-bridge.exe in a hidden window (Telink brightness-only mode,
    source 0x0001, ws://127.0.0.1:12345), waits until that exact process owns the
    port, then starts amaran-tray.exe. Amaran Desktop must be closed: Desktop and
    the bridge cannot share the lamp or the port.

    Refuses (exit 1) instead of guessing: missing binaries or credentials,
    Desktop running, port already taken, an existing bridge or tray. Nothing is
    ever killed by this script unless this same run started it; -Stop only
    touches processes whose executable lives in this launcher's own folder.

    Paths are resolved from this file, never from the current directory, so the
    launcher works from any cwd and from a portable folder next to the exes.

.PARAMETER DryRun
    Run every check, print the plan, start nothing. Exit 2 when checks pass.

.PARAMETER Stop
    Stop amaran-tray / amaran-bridge started from this folder (path-matched),
    which frees the port for Amaran Desktop.

.NOTES
    Exit codes: 0 = started (or nothing left to stop), 1 = refused / failed,
    2 = -DryRun checks passed.
#>
[CmdletBinding()]
param(
    [switch]$DryRun,
    [switch]$Stop
)

$ErrorActionPreference = 'Stop'

# Fixed contract with the tray and with docs/adr/0006-autonomous-backend.md.
$Port = 12345
$ReadyTimeoutSeconds = 10

function Write-Step([string]$Text) { Write-Host "==> $Text" }
function Write-Ok([string]$Text) { Write-Host "OK: $Text" -ForegroundColor Green }
function Write-Warn([string]$Text) { Write-Host "ВНИМАНИЕ: $Text" -ForegroundColor Yellow }
function Fail([string]$Text) {
    Write-Host "ОШИБКА: $Text" -ForegroundColor Red
    exit 1
}

# Both supported layouts live next to this script: the repository root
# (target\release\<exe>) and a portable folder holding the exes directly.
$LauncherDir = $PSScriptRoot
if (-not $LauncherDir) { $LauncherDir = Split-Path -Parent $MyInvocation.MyCommand.Path }
$CandidateDirs = @(
    (Join-Path $LauncherDir 'target\release'),
    $LauncherDir
) | Select-Object -Unique

function Test-BinDir([string]$Dir) {
    return ((Test-Path -LiteralPath $Dir -PathType Container) -and
        (Test-Path -LiteralPath (Join-Path $Dir 'amaran-tray.exe') -PathType Leaf) -and
        (Test-Path -LiteralPath (Join-Path $Dir 'amaran-bridge.exe') -PathType Leaf))
}

function Resolve-BinDir {
    foreach ($dir in $CandidateDirs) {
        if (Test-BinDir $dir) { return $dir }
    }
    return $null
}

# Listening sockets on our loopback port. The cmdlet is preferred; netstat is
# parsed where it is absent. Only owning PIDs are returned, so the caller can
# tell our own bridge from a foreign backend.
function Get-PortListeners([int]$PortNumber) {
    $pids = New-Object System.Collections.Generic.List[int]
    if (Get-Command Get-NetTCPConnection -ErrorAction SilentlyContinue) {
        foreach ($row in @(Get-NetTCPConnection -LocalPort $PortNumber -State Listen -ErrorAction SilentlyContinue)) {
            $pids.Add([int]$row.OwningProcess)
        }
        return $pids.ToArray()
    }
    foreach ($line in @(netstat -ano -p TCP 2>$null)) {
        if ($line -match ('^\s*TCP\s+\S+:' + $PortNumber + '\s+\S+\s+LISTENING\s+(\d+)')) {
            $pids.Add([int]$matches[1])
        }
    }
    return $pids.ToArray()
}

function Format-ProcessLabel([int]$ProcessId) {
    $process = Get-Process -Id $ProcessId -ErrorAction SilentlyContinue
    if ($process) { return ('{0} (PID {1})' -f $process.ProcessName, $ProcessId) }
    return ('PID {0}' -f $ProcessId)
}

# Windows PowerShell leaves ExitCode empty on Start-Process objects that were
# started with output redirection, so the code is reported only when it exists.
function Format-Exit([object]$Process) {
    try {
        $code = $Process.ExitCode
        if ($null -ne $code) { return " (код $code)" }
    } catch { }
    return ''
}

# Executables of this folder only, matched by full path: a foreign amaran-bridge
# from another checkout is reported and left alone.
function Get-OwnProcesses {
    # A plain array, not List[object]: Windows PowerShell 5.1 throws
    # "argument type mismatch" when an empty List[object] is flattened with @().
    $found = @()
    foreach ($name in @('amaran-bridge', 'amaran-tray')) {
        foreach ($process in @(Get-Process -Name $name -ErrorAction SilentlyContinue)) {
            $path = $null
            try { $path = $process.Path } catch { $path = $null }
            if (-not $path) { continue }
            $parent = (Split-Path -Parent $path).TrimEnd('\')
            foreach ($dir in $CandidateDirs) {
                if ($parent -ieq $dir.TrimEnd('\')) {
                    $found += $process
                    break
                }
            }
        }
    }
    return $found
}

try {
    if ($Stop) {
        $targets = @(Get-OwnProcesses | Sort-Object -Property @{ Expression = { if ($_.ProcessName -eq 'amaran-tray') { 0 } else { 1 } } })
        $stopped = 0
        foreach ($process in $targets) {
            Write-Step ('останавливаю {0} (PID {1})' -f $process.ProcessName, $process.Id)
            try {
                Stop-Process -Id $process.Id -Force -ErrorAction Stop
                $stopped++
            } catch {
                Write-Warn ('не удалось остановить PID {0}: {1}' -f $process.Id, $_.Exception.Message)
            }
        }
        if ($stopped -eq 0) {
            Write-Ok 'останавливать нечего: процессов из этой папки не запущено'
            exit 0
        }
        # The bridge closes its listener on exit; give it a moment before claiming.
        for ($i = 0; $i -lt 20 -and (@(Get-PortListeners $Port)).Count -gt 0; $i++) {
            Start-Sleep -Milliseconds 150
        }
        $left = @(Get-PortListeners $Port)
        if ($left.Count -gt 0) {
            $names = @($left | ForEach-Object { Format-ProcessLabel $_ }) -join ', '
            Write-Warn ('процессы остановлены, но порт {0} всё ещё слушает {1} - это не наша программа' -f $Port, $names)
            exit 1
        }
        Write-Ok ('остановлено процессов: {0}; порт {1} свободен, можно запускать Amaran Desktop' -f $stopped, $Port)
        exit 0
    }

    $BinDir = Resolve-BinDir
    if (-not $BinDir) {
        Fail ("не найдены amaran-tray.exe и amaran-bridge.exe. Искал:`n  " +
            ($CandidateDirs -join "`n  ") +
            "`nСоберите их (cargo build --release) или положите лаунчер рядом с готовыми exe.")
    }

    $TrayExe = Join-Path $BinDir 'amaran-tray.exe'
    $BridgeExe = Join-Path $BinDir 'amaran-bridge.exe'
    $CredsPath = Join-Path $BinDir 'bridge.json'
    $TrayConfigPath = Join-Path $BinDir 'config.json'

    Write-Step ("папка с программами: $BinDir")

    # --- credentials: existence and key names only, values are never read out --
    if (-not (Test-Path -LiteralPath $CredsPath -PathType Leaf)) {
        Fail ("нет bridge.json рядом с amaran-bridge.exe ($CredsPath)." +
            "`nОдин раз выполните при закрытом Desktop:`n  `"$BridgeExe`" --import-keys")
    }
    if ((Get-Item -LiteralPath $CredsPath).Length -eq 0) {
        Fail ("bridge.json пустой ($CredsPath) - повторите: `"$BridgeExe`" --import-keys")
    }
    foreach ($key in @('net_key', 'app_key', 'device_key')) {
        if (-not (Select-String -LiteralPath $CredsPath -SimpleMatch -Pattern ('"' + $key + '"') -Quiet)) {
            Fail ("bridge.json не содержит поле $key ($CredsPath) - повторите: `"$BridgeExe`" --import-keys")
        }
    }
    Write-Host "    bridge.json на месте, поля ключей найдены (значения не читаются)"

    # --- Amaran Desktop: it owns the lamp and the port while it runs -----------
    $desktop = @(Get-Process -ErrorAction SilentlyContinue | Where-Object { $_.ProcessName -like 'amaran*Desktop*' })
    if ($desktop.Count -gt 0) {
        $names = @($desktop | ForEach-Object { Format-ProcessLabel $_.Id }) -join ', '
        Fail ("Amaran Desktop запущен: $names." +
            "`nDesktop и мост не могут держать лампу и порт $Port одновременно. Закройте Desktop и повторите.")
    }

    # --- the port, with its owner: never fight a foreign backend ---------------
    $listeners = @(Get-PortListeners $Port)
    if ($listeners.Count -gt 0) {
        $names = @($listeners | ForEach-Object { Format-ProcessLabel $_ }) -join ', '
        Fail ("порт 127.0.0.1:$Port уже занят: $names." +
            "`nЭто Amaran Desktop, уже запущенный мост или другой сервер. Лаунчер чужие процессы не завершает:" +
            "`nзакройте занявший процесс и повторите (свой мост/трей - start-amaran-tray.cmd -Stop).")
    }

    # --- existing bridge / tray, including a bridge that has not bound yet -----
    if (@(Get-Process -Name 'amaran-bridge' -ErrorAction SilentlyContinue).Count -gt 0) {
        $names = @(Get-Process -Name 'amaran-bridge' -ErrorAction SilentlyContinue | ForEach-Object { Format-ProcessLabel $_.Id }) -join ', '
        Fail ("amaran-bridge.exe уже запущен: $names. Перезапуск не нужен." +
            "`nЕсли это ваш мост из этой папки - start-amaran-tray.cmd -Stop, затем запустите снова.")
    }
    if (@(Get-Process -Name 'amaran-tray' -ErrorAction SilentlyContinue).Count -gt 0) {
        $names = @(Get-Process -Name 'amaran-tray' -ErrorAction SilentlyContinue | ForEach-Object { Format-ProcessLabel $_.Id }) -join ', '
        Fail ("Amaran Tray уже запущен: $names. Второй экземпляр не нужен." +
            "`nИконка в трее: если она не отвечает, закройте её через меню (Выход) или start-amaran-tray.cmd -Stop.")
    }

    # --- the tray must talk to the same loopback endpoint ---------------------
    if (Test-Path -LiteralPath $TrayConfigPath -PathType Leaf) {
        try {
            $trayConfig = Get-Content -LiteralPath $TrayConfigPath -Raw | ConvertFrom-Json
            $wsUrl = $trayConfig.ws_url
            if ($wsUrl -and ($wsUrl -ine "ws://127.0.0.1:$Port")) {
                Write-Warn ("config.json трея указывает на $wsUrl, а мост слушает ws://127.0.0.1:$Port - трей не увидит мост, пока адрес не совпадёт")
            }
        } catch {
            Write-Warn 'config.json трея не читается как JSON - трей возьмёт адрес по умолчанию (ws://127.0.0.1:12345)'
        }
    }

    if ($DryRun) {
        Write-Ok 'все проверки пройдены; запуск не выполнялся (-DryRun)'
        Write-Host ("    будет запущено:`n      $BridgeExe (скрыто)`n      $TrayExe")
        exit 2
    }

    # --- launch scope only: never setx, nothing user-wide ---------------------
    # Telink brightness-only mode and its measured prerequisite (source 0x0001).
    # The experimental QA switches are cleared for this launch only, so a stale
    # variable in the parent shell cannot mix channels into the working mode.
    [Environment]::SetEnvironmentVariable('AMARAN_BRIDGE_SRC', '1', 'Process')
    [Environment]::SetEnvironmentVariable('AMARAN_BRIDGE_TELINK_BRIGHTNESS', '1', 'Process')
    foreach ($name in @(
            'AMARAN_BRIDGE_VENDOR',
            'AMARAN_BRIDGE_TELINK',
            'AMARAN_BRIDGE_LIGHTNESS',
            'AMARAN_BRIDGE_BIND_VENDOR',
            'AMARAN_BRIDGE_VENDOR_BODY',
            'AMARAN_BRIDGE_VENDOR_SEL',
            'AMARAN_BRIDGE_TELINK_ENCAP',
            'AMARAN_BRIDGE_PROBE_VENDOR',
            'AMARAN_BRIDGE_PORT'
        )) {
        [Environment]::SetEnvironmentVariable($name, $null, 'Process')
    }

    # Bridge diagnostics land here; the file is also the live log of the hidden
    # process after a successful start.
    $BridgeErrLog = Join-Path $env:TEMP 'amaran-tray-bridge.err.log'
    $BridgeOutLog = Join-Path $env:TEMP 'amaran-tray-bridge.out.log'
    foreach ($logPath in @($BridgeErrLog, $BridgeOutLog)) {
        Remove-Item -LiteralPath $logPath -Force -ErrorAction SilentlyContinue
    }

    Write-Step "запускаю мост (скрытое окно, Telink brightness only, source 0x0001)"
    try {
        $bridge = Start-Process -FilePath $BridgeExe -WorkingDirectory $BinDir -WindowStyle Hidden -PassThru `
            -RedirectStandardError $BridgeErrLog -RedirectStandardOutput $BridgeOutLog
    } catch {
        # A previous bridge may still hold the log file; a console-less start is
        # still a valid start, only the diagnostics are lost.
        Write-Warn ("не удалось перенаправить вывод моста в $BridgeErrLog ($($_.Exception.Message)); запускаю без лога")
        $bridge = Start-Process -FilePath $BridgeExe -WorkingDirectory $BinDir -WindowStyle Hidden -PassThru
    }

    # Ready means: this very process owns 127.0.0.1:12345. A listener of a
    # foreign PID is not readiness, it is a failed start.
    $deadline = (Get-Date).AddSeconds($ReadyTimeoutSeconds)
    $ready = $false
    $foreign = @()
    while ((Get-Date) -lt $deadline) {
        $bridge.Refresh()
        if ($bridge.HasExited) { break }
        $listeners = @(Get-PortListeners $Port)
        if ($listeners -contains $bridge.Id) { $ready = $true; break }
        if ($listeners.Count -gt 0) { $foreign = $listeners }
        Start-Sleep -Milliseconds 200
    }

    if (-not $ready) {
        $bridge.Refresh()
        if ($bridge.HasExited) {
            # ExitCode is only populated after the process handle is waited on.
            $bridge.WaitForExit()
            $reason = "мост завершился сразу" + (Format-Exit $bridge)
        } elseif ($foreign.Count -gt 0) {
            $names = @($foreign | ForEach-Object { Format-ProcessLabel $_ }) -join ', '
            $reason = "порт 127.0.0.1:$Port занял чужой процесс: $names"
        } else {
            $reason = "мост не открыл 127.0.0.1:$Port за $ReadyTimeoutSeconds с"
        }
        $detail = ''
        if (Test-Path -LiteralPath $BridgeErrLog -PathType Leaf) {
            $tail = @(Get-Content -LiteralPath $BridgeErrLog -Tail 6 -ErrorAction SilentlyContinue)
            if ($tail.Count -gt 0) { $detail = "`nВывод моста ($BridgeErrLog):`n  " + ($tail -join "`n  ") }
        }
        # Only the process this run started is removed; the tray never started.
        if (-not $bridge.HasExited) {
            Stop-Process -Id $bridge.Id -Force -ErrorAction SilentlyContinue
        }
        Fail ("$reason.$detail`nТрей не запускался; чужие процессы не тронуты.")
    }

    Write-Step 'порт слушает наш мост - запускаю трей'
    $tray = Start-Process -FilePath $TrayExe -WorkingDirectory $BinDir -PassThru
    Start-Sleep -Milliseconds 1200
    $tray.Refresh()
    if ($tray.HasExited) {
        $tray.WaitForExit()
        Write-Warn ("трей завершился сразу" + (Format-Exit $tray) + ". Вероятная причина - уже запущенный экземпляр." +
            " Мост оставлен работать (PID $($bridge.Id)); закройте трей через его меню и запустите снова.")
        exit 1
    }

    Write-Ok "мост работает скрыто (PID $($bridge.Id)), трей запущен (PID $($tray.Id))"
    Write-Host "    endpoint: ws://127.0.0.1:$Port | режим: Telink brightness only | source: 0x0001"
    if (Test-Path -LiteralPath $BridgeErrLog -PathType Leaf) {
        Write-Host "    лог моста: $BridgeErrLog"
    }
    Write-Host ''
    Write-Host 'Вернуться к Amaran Desktop:'
    Write-Host '  1) start-amaran-tray.cmd -Stop   - остановит трей и мост из этой папки, освободит порт 12345'
    Write-Host '  2) запустите Amaran Desktop'
    exit 0
} catch {
    Fail $_.Exception.Message
}
