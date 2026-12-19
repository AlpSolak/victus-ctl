#Requires -Version 5.1
<#
.SYNOPSIS
    victus-ctl yerel Windows Hizmeti kurulum scripti (temiz Windows 10/11 / Tiny11 x64 uyumlu).
.DESCRIPTION
    `victus-ctl.exe`, `config.toml` ve lisans dosyasini hedef dizine kopyalar;
    `New-Service` ile `LocalSystem`, `Automatic`, `Winmgmt` bagimliligi ve
    `sc.exe failure` otomatik kurtarma ayarli `victus-ctl` Windows Hizmetini kurup baslatir.
#>

[CmdletBinding()]
param(
    [string]$InstallDir = 'C:\Program Files\victus-ctl',
    [switch]$OverwriteConfig,
    [switch]$Force
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

# --- Admin Kontrolu ---
$identity = [Security.Principal.WindowsIdentity]::GetCurrent()
$principal = New-Object Security.Principal.WindowsPrincipal($identity)
if (-not $principal.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)) {
    Write-Error "Bu script Yonetici (Admin) PowerShell oturumunda calistirilmalidir."
    exit 1
}

$ServiceName = 'victus-ctl'
$SourceDir = $PSScriptRoot

function Resolve-SourceFile {
    param([string[]]$Candidates)
    foreach ($cand in $Candidates) {
        if (-not [string]::IsNullOrWhiteSpace($cand) -and (Test-Path -LiteralPath $cand)) {
            return (Resolve-Path -LiteralPath $cand).Path
        }
    }
    return $Candidates[0]
}

# Support BOTH flat Release ZIP layout (`$PSScriptRoot\victus-ctl.exe`)
# AND git clone layout (`$PSScriptRoot\..\target\release\victus-ctl.exe`).
$SrcExe = Resolve-SourceFile @(
    (Join-Path $SourceDir 'victus-ctl.exe'),
    (Join-Path $SourceDir '..\target\release\victus-ctl.exe'),
    (Join-Path $SourceDir '..\dist\victus-ctl.exe')
)
$SrcCfg = Resolve-SourceFile @(
    (Join-Path $SourceDir 'config.toml'),
    (Join-Path $SourceDir '..\config.toml')
)
$SrcLic = Resolve-SourceFile @(
    (Join-Path $SourceDir 'PAWNIO_MODULES_COPYING'),
    (Join-Path $SourceDir '..\assets\PAWNIO_MODULES_COPYING')
)

if (-not (Test-Path -LiteralPath $SrcExe)) {
    Write-Error "Kaynak dosya bulunamadi: $SrcExe (Release ZIP veya 'cargo build --release' ciktisi gerekli)"
    exit 1
}
if (-not (Test-Path -LiteralPath $SrcCfg)) {
    Write-Error "Kaynak dosya bulunamadi: $SrcCfg"
    exit 1
}

# --- OGH / HPOmenCap Cakisma Kontrolu ---
$omenSvc = Get-Service -Name 'HPOmenCap' -ErrorAction SilentlyContinue
$oghBg = Get-Process -Name 'OmenCommandCenterBackground' -ErrorAction SilentlyContinue
if (($null -ne $omenSvc -and $omenSvc.Status -eq 'Running') -or $null -ne $oghBg) {
    Write-Warning "OMEN Gaming Hub / HPOmenCap bu sistemde calisiyor gorunuyor!"
    Write-Warning "Ayni anda iki aracin BIOS WMI'ye yazmasi onerilmez."
    if (-not $Force) {
        Write-Error "Kurulum cakismayi onlemek icin durduruldu. Temiz Windows'ta calistirin veya bilerek devam etmek icin -Force ekleyin."
        exit 1
    }
}

# --- PawnIO Durum Kontrolu (Opsiyonel ama Onerilir) ---
$pawnKey = 'HKLM:\SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall\PawnIO'
$pawnVer = $null
if (Test-Path $pawnKey) {
    $pawnVer = (Get-ItemProperty -Path $pawnKey -Name 'DisplayVersion' -ErrorAction SilentlyContinue).DisplayVersion
}
if ($null -eq $pawnVer -or [string]::IsNullOrWhiteSpace($pawnVer)) {
    Write-Warning "PawnIO kurulu degil. CPU die sicakligi icin onerilen: winget install --id namazso.PawnIO -e"
    Write-Warning "PawnIO kurulmadan da servis acik CPU Degraded Mode (guvenli fan tabani + NVML GPU / WMI IR egrisi) ile calisir; tam CPU package sicakligi icin PawnIO onerilir."
} else {
    Write-Host "PawnIO algilandi: v$pawnVer" -ForegroundColor Green
    $parsedVer = $null
    if ([version]::TryParse($pawnVer.Trim(), [ref]$parsedVer)) {
        if ($parsedVer -lt [version]'2.1.0') {
            Write-Warning "PawnIO surumu < 2.1.0! Onerilen: winget uninstall --id namazso.PawnIO -e ; winget install --id namazso.PawnIO -e"
        }
    } else {
        Write-Warning "PawnIO surum dizesi ayristirilamadi ('$pawnVer'); gerekirse v2.1.0+ guncelleyin."
    }
}

# --- Mevcut Hizmet Varsa Temizce Durdur ---
$existing = Get-Service -Name $ServiceName -ErrorAction SilentlyContinue
if ($null -ne $existing) {
    Write-Host "Mevcut '$ServiceName' hizmeti durduruluyor ve guncelleniyor..."
    if ($existing.Status -ne 'Stopped') {
        Stop-Service -Name $ServiceName -Force -ErrorAction SilentlyContinue
        $existing.WaitForStatus('Stopped', [TimeSpan]::FromSeconds(15))
    }
    & sc.exe delete $ServiceName | Out-Null
    $deleteDeadline = (Get-Date).AddSeconds(15)
    while ($null -ne (Get-Service -Name $ServiceName -ErrorAction SilentlyContinue)) {
        if ((Get-Date) -ge $deleteDeadline) {
            throw "Eski '$ServiceName' hizmeti 15 sn icinde SCM'den silinemedi (ERROR_SERVICE_MARKED_FOR_DELETE olasigi). Acik services.msc penceresi varsa kapatip tekrar deneyin."
        }
        Start-Sleep -Milliseconds 300
    }
}

# --- Dosyalari Hedef Dizine Kopyala ---
if (-not (Test-Path -LiteralPath $InstallDir)) {
    New-Item -ItemType Directory -Path $InstallDir | Out-Null
}
$DstExe = Join-Path $InstallDir 'victus-ctl.exe'
$DstCfg = Join-Path $InstallDir 'config.toml'
$DstState = Join-Path $InstallDir 'state.json'
$DstLog = Join-Path $InstallDir 'victus-ctl.log'
$DstLic = Join-Path $InstallDir 'PAWNIO_MODULES_COPYING'

Copy-Item -LiteralPath $SrcExe -Destination $DstExe -Force
if (Test-Path -LiteralPath $SrcLic) {
    Copy-Item -LiteralPath $SrcLic -Destination $DstLic -Force
}
if ($OverwriteConfig -or -not (Test-Path -LiteralPath $DstCfg)) {
    Copy-Item -LiteralPath $SrcCfg -Destination $DstCfg -Force
    Write-Host "config.toml kopyalandi -> $DstCfg"
} else {
    Write-Host "Mevcut config.toml korundu -> $DstCfg (-OverwriteConfig ile uzerine yazilabilir)"
}

# --- Yerel Windows Hizmetini Olustur (New-Service ile tirnak guvenli LocalSystem kurulum) ---
$binPath = "`"$DstExe`" service --config `"$DstCfg`" --state `"$DstState`" --log `"$DstLog`""
$description = 'HP Victus 16-r1xxx (8C99) ultra-lightweight headless thermal, fan curve, power mode and BIOS guard service.'
Write-Host "`nHizmet olusturuluyor: $ServiceName" -ForegroundColor Cyan
New-Service -Name $ServiceName `
    -BinaryPathName $binPath `
    -DisplayName 'victus-ctl Thermal & Power Service' `
    -Description $description `
    -StartupType Automatic `
    -DependsOn 'Winmgmt' | Out-Null

& sc.exe failure $ServiceName reset= 86400 actions= restart/5000/restart/15000/restart/30000 | Out-Null
if ($LASTEXITCODE -ne 0) {
    Write-Warning "sc.exe failure ayari uygulanamadi (exit=$LASTEXITCODE)"
}
& sc.exe failureflag $ServiceName 1 | Out-Null

# --- Hizmeti Baslat ve Dogrula ---
Write-Host "Hizmet baslatiliyor..." -ForegroundColor Cyan
Start-Service -Name $ServiceName
$svc = Get-Service -Name $ServiceName
$svc.WaitForStatus('Running', [TimeSpan]::FromSeconds(40))

Start-Sleep -Seconds 2
Write-Host "`n[OK] '$ServiceName' kuruldu ve calisiyor (Status=$($svc.Status))." -ForegroundColor Green
Write-Host "  Dizin : $InstallDir"
Write-Host "  Log   : $DstLog"
if (Test-Path -LiteralPath $DstLog) {
    Write-Host "`n--- Son Log Satirlari ---" -ForegroundColor DarkCyan
    Get-Content -LiteralPath $DstLog -Tail 10
}
exit 0
