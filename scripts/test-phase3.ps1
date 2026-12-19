#Requires -Version 5.1
<#
.SYNOPSIS
    victus-ctl Asama 3 — 5 dakikalik daemon kararlik, keep-alive (0x10) ve <10 MB RAM testi (geri almali).
.DESCRIPTION
    HP Victus 16-r1049nt (8C99, BIOS F.15, Thermal Policy V1) uzerinde:
      - OGH UI/BG sureclerini ve yalnizca HPOmenCap servisini gecici durdurur
      - XTU3SERVICE ve diger HP servislerine (HPAppHelperCap, HPDiagsCap, HPNetworkCap, HPSysInfoCap) DOKUNMAZ
      - `victus-ctl run` daemon'ini varsayilan 300 sn calistirir ve her 10 sn'de RAM (WorkingSet / Private) olcer
      - Bitis veya hata/Ctrl+C durumunda `finally` blogunda restore-auto + HPOmenCap + OGH geri yukler
        (OmenCommandCenterBackground surecinin acilmasi icin 8 sn'ye kadar bekler)
#>

[CmdletBinding()]
param(
    [int]$DurationSecs = 300,
    [int]$StatusIntervalSecs = 10
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

# --- Admin Yetkisi Kontrolu ---
$identity = [Security.Principal.WindowsIdentity]::GetCurrent()
$principal = New-Object Security.Principal.WindowsPrincipal($identity)
if (-not $principal.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)) {
    Write-Error "Bu script Yonetici (Admin) PowerShell oturumunda calistirilmalidir."
    exit 1
}

$RepoRoot = Split-Path -Parent $PSScriptRoot
$Exe = Join-Path $RepoRoot 'target\release\victus-ctl.exe'
$ConfigPath = Join-Path $RepoRoot 'config.toml'
$StatePath = Join-Path $RepoRoot 'state.json'
$LogDir = Join-Path $RepoRoot 'logs'

if (-not (Test-Path -LiteralPath $Exe)) {
    Write-Error "Derlenmis ikili bulunamadi: $Exe"
    exit 1
}
if (-not (Test-Path -LiteralPath $ConfigPath)) {
    Write-Error "Yapilandirma dosyasi bulunamadi: $ConfigPath"
    exit 1
}
if (-not (Test-Path -LiteralPath $LogDir)) {
    New-Item -ItemType Directory -Path $LogDir | Out-Null
}

$Stamp = Get-Date -Format 'yyyyMMdd_HHmmss'
$TranscriptFile = Join-Path $LogDir "phase3_test_$Stamp.log"
$DaemonOutLog = Join-Path $LogDir "phase3_daemon_$Stamp.log"
$DaemonErrLog = Join-Path $LogDir "phase3_daemon_$Stamp.err.log"
$TranscriptStarted = $false

$OghAppId = 'shell:AppsFolder\AD2F1837.OMENCommandCenter_v10z8vjag6ke6!AD2F1837.OMENCommandCenter'
$OmenCapWasRunning = $false
$OghBgWasRunning = $false
$OghUiWasRunning = $false
$DaemonProc = $null
$TestFailed = $false

try {
    Start-Transcript -Path $TranscriptFile -Force | Out-Null
    $TranscriptStarted = $true

    Write-Host "========================================================================" -ForegroundColor Yellow
    Write-Host " victus-ctl Asama 3 — Daemon Kararlilik & RAM Testi ($DurationSecs sn)" -ForegroundColor Yellow
    Write-Host " Transcript : $TranscriptFile" -ForegroundColor Yellow
    Write-Host " Daemon Log : $DaemonOutLog" -ForegroundColor Yellow
    Write-Host "========================================================================" -ForegroundColor Yellow

    # --- Baslangic Durumunu Kaydet ---
    $omenSvc = Get-Service -Name 'HPOmenCap' -ErrorAction SilentlyContinue
    if ($null -ne $omenSvc -and $omenSvc.Status -eq 'Running') {
        $OmenCapWasRunning = $true
    }
    $OghBgWasRunning = $null -ne (Get-Process -Name 'OmenCommandCenterBackground' -ErrorAction SilentlyContinue)
    $OghUiWasRunning = $null -ne (Get-Process -Name 'HP.Omen.OmenCommandCenter' -ErrorAction SilentlyContinue)

    Write-Host "Baslangic durumu: HPOmenCap=$(if ($null -ne $omenSvc) { $omenSvc.Status } else { 'YOK' }) | OGH_BG=$OghBgWasRunning | OGH_UI=$OghUiWasRunning"
    Write-Host "Dokunulmayan servisler: XTU3SERVICE, HPAppHelperCap, HPDiagsCap, HPNetworkCap, HPSysInfoCap"

    # --- OGH ve HPOmenCap Gecici Durdur ---
    if ($OghUiWasRunning) {
        Write-Host "`nOGH UI kapatiliyor..."
        Stop-Process -Name 'HP.Omen.OmenCommandCenter' -Force -ErrorAction SilentlyContinue
    }
    if ($OghBgWasRunning) {
        Write-Host "OmenCommandCenterBackground gecici durduruluyor..."
        Stop-Process -Name 'OmenCommandCenterBackground' -Force -ErrorAction SilentlyContinue
    }
    if ($OmenCapWasRunning) {
        Write-Host "HPOmenCap servisi gecici durduruluyor..."
        Stop-Service -Name 'HPOmenCap' -Force
    }
    Start-Sleep -Seconds 2

    # --- Daemon'i Baslat ---
    $argsList = @(
        'run',
        '--config', "`"$ConfigPath`"",
        '--state', "`"$StatePath`"",
        '--duration-secs', "$DurationSecs",
        '--status-interval-s', "$StatusIntervalSecs"
    )
    Write-Host "`n>>> Daemon baslatiliyor: victus-ctl.exe $($argsList -join ' ')" -ForegroundColor Cyan
    $DaemonProc = Start-Process -FilePath $Exe `
        -ArgumentList $argsList `
        -RedirectStandardOutput $DaemonOutLog `
        -RedirectStandardError $DaemonErrLog `
        -NoNewWindow `
        -PassThru
    # PowerShell 5.1 caches ExitCode reliably only if Handle is accessed before the process exits.
    $null = $DaemonProc.Handle

    $wsSamples = New-Object System.Collections.Generic.List[double]
    $privSamples = New-Object System.Collections.Generic.List[double]
    $lastPrintedLine = ''

    while (-not $DaemonProc.HasExited) {
        Start-Sleep -Seconds 10
        $DaemonProc.Refresh()
        if ($DaemonProc.HasExited) {
            break
        }
        $wsMb = [Math]::Round($DaemonProc.WorkingSet64 / 1MB, 2)
        $privMb = [Math]::Round($DaemonProc.PrivateMemorySize64 / 1MB, 2)
        $wsSamples.Add($wsMb) | Out-Null
        $privSamples.Add($privMb) | Out-Null

        if (Test-Path -LiteralPath $DaemonOutLog) {
            $tail = Get-Content -LiteralPath $DaemonOutLog -Tail 1 -ErrorAction SilentlyContinue
            if ($null -ne $tail -and "$tail" -ne $lastPrintedLine) {
                $lastPrintedLine = "$tail"
                Write-Host "  [RAM WS=${wsMb}MB PRIV=${privMb}MB] $lastPrintedLine"
            } else {
                Write-Host "  [RAM WS=${wsMb}MB PRIV=${privMb}MB] (calisiyor...)"
            }
        }
    }

    $DaemonProc.WaitForExit()
    $exitCode = $DaemonProc.ExitCode
    Write-Host "`n>>> Daemon sonlandi (ExitCode=$exitCode)" -ForegroundColor Cyan

    # --- Daemon Log Ozeti ---
    if (Test-Path -LiteralPath $DaemonOutLog) {
        Write-Host "`n--- Daemon stdout (son 30 satir) ---" -ForegroundColor DarkCyan
        Get-Content -LiteralPath $DaemonOutLog -Tail 30
    }
    if (Test-Path -LiteralPath $DaemonErrLog) {
        $errContent = Get-Content -LiteralPath $DaemonErrLog -ErrorAction SilentlyContinue
        if ($null -ne $errContent -and $errContent.Count -gt 0) {
            Write-Host "`n--- Daemon stderr ---" -ForegroundColor Red
            $errContent
        }
    }

    # --- RAM Istatistikleri ---
    if ($wsSamples.Count -gt 0) {
        $minWs = ($wsSamples | Measure-Object -Minimum).Minimum
        $avgWs = [Math]::Round(($wsSamples | Measure-Object -Average).Average, 2)
        $maxWs = ($wsSamples | Measure-Object -Maximum).Maximum
        $maxPriv = ($privSamples | Measure-Object -Maximum).Maximum
        $ramStatus = if ($maxWs -lt 10.0) { 'BASARILI (<10 MB)' } else { 'UYARI (>=10 MB)' }
        Write-Host "`n--- RAM Olcumu ($($wsSamples.Count) ornek) ---" -ForegroundColor Green
        Write-Host "  WorkingSet MB : Min=$minWs | Avg=$avgWs | Max=$maxWs  --> $ramStatus"
        Write-Host "  Private MB    : Max=$maxPriv"
    }

    # --- state.json Kontrolu ---
    if (Test-Path -LiteralPath $StatePath) {
        Write-Host "`n--- state.json ---" -ForegroundColor Green
        Get-Content -LiteralPath $StatePath
    } else {
        Write-Host "`n[UYARI] state.json olusmadi!" -ForegroundColor Yellow
    }

    if ($exitCode -ne 0) {
        throw "Daemon hata koduyla sonlandi: ExitCode=$exitCode"
    }

    # --- Son Salt Okunur Probe (Undervolt -165 mV teyidi) ---
    Write-Host "`n>>> Son Probe (Undervolt -165 mV dokunulmamislik teyidi)" -ForegroundColor Cyan
    & $Exe probe --config $ConfigPath --state $StatePath
    if ($LASTEXITCODE -ne 0) {
        throw "Son probe basarisiz (exit=$LASTEXITCODE)"
    }

    Write-Host ""
    Write-Host "========================================================================" -ForegroundColor Green
    Write-Host " ASAMA 3 KARARLILIK TESTI TAMAMLANDI" -ForegroundColor Green
    Write-Host "========================================================================" -ForegroundColor Green
}
catch {
    $TestFailed = $true
    Write-Host ""
    Write-Host "TEST HATASI: $($_.Exception.Message)" -ForegroundColor Red
}
finally {
    Write-Host ""
    Write-Host "--- [ROLLBACK] Sistem ve OGH servisleri eski haline donduruluyor ---" -ForegroundColor Yellow

    if ($null -ne $DaemonProc) {
        try {
            $DaemonProc.Refresh()
            if (-not $DaemonProc.HasExited) {
                Write-Host "[ROLLBACK] Calisan daemon durduruluyor..."
                Stop-Process -Id $DaemonProc.Id -Force -ErrorAction SilentlyContinue
                Start-Sleep -Seconds 1
                & $Exe restore-auto --mode performance --wait-ms 1000 --config $ConfigPath
            }
        }
        catch {
            Write-Host "[ROLLBACK UYARI] Daemon durdurma/restore-auto hatasi: $($_.Exception.Message)" -ForegroundColor Red
        }
    }

    if ($OmenCapWasRunning) {
        try {
            Start-Service -Name 'HPOmenCap'
            $svc = Get-Service -Name 'HPOmenCap'
            $svc.WaitForStatus('Running', [TimeSpan]::FromSeconds(10))
            Write-Host "[ROLLBACK] HPOmenCap yeniden baslatildi (Status=$($svc.Status))." -ForegroundColor Green
        }
        catch {
            Write-Host "[ROLLBACK UYARI] HPOmenCap baslatilamadi: $($_.Exception.Message)" -ForegroundColor Red
        }
    }

    if ($OghBgWasRunning) {
        Start-Sleep -Seconds 2
        $bgNow = Get-Process -Name 'OmenCommandCenterBackground' -ErrorAction SilentlyContinue
        if ($null -eq $bgNow) {
            Write-Host "[ROLLBACK] OGH yeniden baslatiliyor (8 sn'ye kadar bekleniyor)..."
            try {
                Start-Process -FilePath 'explorer.exe' -ArgumentList $OghAppId
                for ($i = 0; $i -lt 8; $i++) {
                    Start-Sleep -Seconds 1
                    $bgNow = Get-Process -Name 'OmenCommandCenterBackground' -ErrorAction SilentlyContinue
                    if ($null -ne $bgNow) {
                        break
                    }
                }
            }
            catch {
                Write-Host "[ROLLBACK UYARI] OGH otomatik baslatilamadi: $($_.Exception.Message)" -ForegroundColor Red
            }
        }
    }

    $finalCap = Get-Service -Name 'HPOmenCap' -ErrorAction SilentlyContinue
    $finalXtu = Get-Service -Name 'XTU3SERVICE' -ErrorAction SilentlyContinue
    $finalBg = Get-Process -Name 'OmenCommandCenterBackground' -ErrorAction SilentlyContinue
    Write-Host ""
    Write-Host "Son Durum:" -ForegroundColor Cyan
    Write-Host "  HPOmenCap                   : $(if ($null -ne $finalCap) { $finalCap.Status } else { 'YOK' })"
    Write-Host "  OmenCommandCenterBackground : $(if ($null -ne $finalBg) { 'Running (PID ' + (($finalBg.Id) -join ',') + ')' } else { 'Stopped' })"
    Write-Host "  XTU3SERVICE                 : $(if ($null -ne $finalXtu) { $finalXtu.Status } else { 'YOK' })"
    Write-Host "  Transcript Log              : $TranscriptFile"
    Write-Host "  Daemon Stdout Log           : $DaemonOutLog"

    if ($TranscriptStarted) {
        try {
            Stop-Transcript | Out-Null
        }
        catch {
            # yoksay
        }
    }
}

if ($TestFailed) {
    exit 1
}
exit 0
