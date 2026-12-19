#Requires -Version 5.1
<#
.SYNOPSIS
    victus-ctl yerel Windows Hizmetini durdurur ve sistemden kaldirir.
#>

[CmdletBinding()]
param(
    [string]$InstallDir = 'C:\Program Files\victus-ctl',
    [switch]$PurgeFiles
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

$identity = [Security.Principal.WindowsIdentity]::GetCurrent()
$principal = New-Object Security.Principal.WindowsPrincipal($identity)
if (-not $principal.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)) {
    Write-Error "Bu script Yonetici (Admin) PowerShell oturumunda calistirilmalidir."
    exit 1
}

$ServiceName = 'victus-ctl'
$svc = Get-Service -Name $ServiceName -ErrorAction SilentlyContinue
if ($null -ne $svc) {
    if ($svc.Status -ne 'Stopped') {
        Write-Host "'$ServiceName' durduruluyor (guvenli fan parki + BIOS Auto devri)..." -ForegroundColor Cyan
        Stop-Service -Name $ServiceName -Force
        $svc.WaitForStatus('Stopped', [TimeSpan]::FromSeconds(15))
    }
    Write-Host "'$ServiceName' hizmeti siliniyor..." -ForegroundColor Cyan
    & sc.exe delete $ServiceName
    if ($LASTEXITCODE -ne 0) {
        throw "sc.exe delete basarisiz (exit=$LASTEXITCODE)"
    }
    $deleteDeadline = (Get-Date).AddSeconds(10)
    while ($null -ne (Get-Service -Name $ServiceName -ErrorAction SilentlyContinue)) {
        if ((Get-Date) -ge $deleteDeadline) {
            Write-Warning "'$ServiceName' silinmek uzere isaretlendi ancak SCM henuz kaldirmadi (yeniden kurulum oncesi birkac saniye bekleyin)."
            break
        }
        Start-Sleep -Milliseconds 300
    }
    Write-Host "[OK] '$ServiceName' hizmeti kaldirildi." -ForegroundColor Green
} else {
    Write-Host "'$ServiceName' hizmeti zaten kurulu degil." -ForegroundColor Yellow
}

if ($PurgeFiles -and (Test-Path -LiteralPath $InstallDir)) {
    Write-Host "Kurulum dizini siliniyor: $InstallDir"
    Remove-Item -LiteralPath $InstallDir -Recurse -Force
    Write-Host "[OK] Dizin temizlendi." -ForegroundColor Green
} else {
    Write-Host "Not: config.toml ve state.json korundu ($InstallDir). Tamamen silmek icin -PurgeFiles kullanin."
}
exit 0
