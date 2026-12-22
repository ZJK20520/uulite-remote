<#
.SYNOPSIS
    Unattended silent overwrite installer for UU Lite (suitable for SSH batch deployment).
.DESCRIPTION
    Preserves existing installation directory and config.json (forces !resetconfig),
    stops/replaces UULiteService cleanly without interactive UI prompts, verifies
    the installed version and service status, and emits a concise summary.
.EXAMPLE
    # Install a local installer overwriting the existing directory & config
    powershell -NoProfile -ExecutionPolicy Bypass -File .\tools\install-silent.ps1 -InstallerPath C:\Temp\UU-Lite-FullLog-Test-Setup.exe
.EXAMPLE
    # Download, verify SHA256, and overwrite-install with unattended background control
    powershell -NoProfile -ExecutionPolicy Bypass -File .\tools\install-silent.ps1 -InstallerUrl https://example/setup.exe -Sha256 <hex> -AllowBg
#>
[CmdletBinding()]
param(
    [string]$InstallerPath,
    [string]$InstallerUrl,
    [string]$Sha256,
    [string]$Dir,
    [switch]$Headless,
    [switch]$AllowBg,
    [switch]$AutoStart,
    [string]$LogPath = (Join-Path $env:ProgramData 'UULite\silent-install.log'),
    [switch]$KeepInstaller,
    [switch]$DryRun
)

$ErrorActionPreference = 'Stop'
$UninstKey = 'SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall\{8D6E4A21-9B12-4F53-A1C9-3E7B5F902D11}_is1'

function Get-InstalledInfo {
    foreach ($root in @('HKLM:\', 'HKLM:\SOFTWARE\WOW6432Node\')) {
        $path = if ($root -like '*WOW6432Node*') {
            'HKLM:\SOFTWARE\WOW6432Node\Microsoft\Windows\CurrentVersion\Uninstall\{8D6E4A21-9B12-4F53-A1C9-3E7B5F902D11}_is1'
        } else {
            "HKLM:\$UninstKey"
        }
        $prop = Get-ItemProperty -LiteralPath $path -ErrorAction SilentlyContinue
        if ($prop -and $prop.InstallLocation) {
            return [pscustomobject]@{
                Dir     = $prop.InstallLocation.TrimEnd('\')
                Version = $prop.DisplayVersion
            }
        }
    }
    $fallback = Join-Path $env:ProgramFiles 'UULite'
    if (Test-Path -LiteralPath (Join-Path $fallback 'uulite.exe')) {
        return [pscustomobject]@{ Dir = $fallback; Version = 'unknown' }
    }
    return $null
}

function Test-IsAdmin {
    $id = [Security.Principal.WindowsIdentity]::GetCurrent()
    $p = New-Object Security.Principal.WindowsPrincipal($id)
    return $p.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)
}

function Resolve-LocalInstaller {
    if ($InstallerPath) {
        return (Resolve-Path -LiteralPath $InstallerPath).Path
    }
    foreach ($base in @($PSScriptRoot, (Split-Path -Parent $PSScriptRoot), (Get-Location).Path)) {
        if (-not $base) { continue }
        foreach ($pattern in @('UU-Lite-FullLog-Test-Setup.exe', 'UULite-*-Setup.exe', 'UU-Lite-*-Setup.exe')) {
            $hit = Get-ChildItem -Path $base -Filter $pattern -File -ErrorAction SilentlyContinue |
                Sort-Object LastWriteTimeUtc -Descending |
                Select-Object -First 1
            if ($hit) { return $hit.FullName }
        }
    }
    return $null
}

if (-not $DryRun -and -not (Test-IsAdmin)) {
    Write-Error 'Administrator privileges are required for silent install.'
    exit 5
}

$downloaded = $false
$setupExe = $null
try {
    if ($InstallerUrl) {
        if ($DryRun) {
            $setupExe = Join-Path $env:TEMP 'uulite-silent-download.exe'
            Write-Host "[DryRun] Would download: $InstallerUrl -> $setupExe"
        } else {
            $setupExe = Join-Path $env:TEMP ("uulite-silent-{0}.exe" -f ([Guid]::NewGuid().ToString('N')))
            Write-Host "==> Downloading installer..."
            [Net.ServicePointManager]::SecurityProtocol = [Net.SecurityProtocolType]::Tls12
            Invoke-WebRequest -UseBasicParsing -Uri $InstallerUrl -OutFile $setupExe -TimeoutSec 180
            $downloaded = $true
        }
    } else {
        $setupExe = Resolve-LocalInstaller
        if (-not $setupExe) {
            throw 'Installer not found. Pass -InstallerPath <file.exe> or -InstallerUrl <url>.'
        }
    }

    if ($Sha256 -and -not $DryRun) {
        $actual = (Get-FileHash -LiteralPath $setupExe -Algorithm SHA256).Hash.ToLowerInvariant()
        $expected = $Sha256.Trim().ToLowerInvariant()
        if ($actual -ne $expected) {
            throw "SHA256 mismatch: expected=$expected actual=$actual"
        }
        Write-Host "==> SHA256 OK: $actual"
    }

    $before = Get-InstalledInfo
    if ($before) {
        Write-Host ("==> Existing install: {0} (v{1})" -f $before.Dir, $before.Version)
    } else {
        Write-Host '==> Existing install: none (fresh install)'
    }

    $mergeTasks = New-Object 'System.Collections.Generic.List[string]'
    if ($AutoStart) { $mergeTasks.Add('autostart') }
    if ($AllowBg) { $mergeTasks.Add('allowbg') }
    if ($Headless) { $mergeTasks.Add('headless') }
    $mergeTasks.Add('!resetconfig')

    $argList = New-Object 'System.Collections.Generic.List[string]'
    $argList.Add('/VERYSILENT')
    $argList.Add('/SUPPRESSMSGBOXES')
    $argList.Add('/NORESTART')
    $argList.Add('/SP-')
    $argList.Add(('/LOG="{0}"' -f $LogPath))
    $argList.Add(('/MERGETASKS="{0}"' -f ($mergeTasks -join ',')))
    if ($Dir) {
        $argList.Add(('/DIR="{0}"' -f $Dir.TrimEnd('\')))
    }

    $logDir = Split-Path -Parent $LogPath
    if (-not $DryRun -and $logDir -and -not (Test-Path -LiteralPath $logDir)) {
        New-Item -ItemType Directory -Force -Path $logDir | Out-Null
    }

    Write-Host ("==> Setup: {0}" -f $setupExe)
    Write-Host ("==> Args : {0}" -f ($argList -join ' '))

    if ($DryRun) {
        Write-Host '[DryRun] No changes made.'
        exit 0
    }

    $proc = Start-Process -FilePath $setupExe -ArgumentList ($argList -join ' ') -Wait -PassThru
    $rc = $proc.ExitCode
    Write-Host ("==> Installer exit code: {0}" -f $rc)

    if ($rc -ne 0 -and $rc -ne 3010) {
        if (Test-Path -LiteralPath $LogPath) {
            Write-Host '--- Last 40 lines of installer log ---'
            Get-Content -LiteralPath $LogPath -Tail 40 -ErrorAction SilentlyContinue
        }
        exit $rc
    }

    $after = Get-InstalledInfo
    $exePath = if ($after) { Join-Path $after.Dir 'uulite.exe' } else { $null }
    $productVer = 'unknown'
    if ($exePath -and (Test-Path -LiteralPath $exePath)) {
        try { $productVer = (Get-Item -LiteralPath $exePath).VersionInfo.ProductVersion } catch {}
    } else {
        throw "Installed binary missing after setup: $exePath"
    }

    $svcStatus = 'missing'
    for ($i = 0; $i -lt 16; $i++) {
        $svc = Get-Service -Name 'UULiteService' -ErrorAction SilentlyContinue
        if ($svc) {
            $svcStatus = $svc.Status.ToString()
            if ($svc.Status -eq 'Running') { break }
        }
        Start-Sleep -Milliseconds 500
    }

    $summary = [ordered]@{
        ok              = ($svcStatus -eq 'Running')
        exit_code       = $rc
        reboot_required = ($rc -eq 3010)
        host            = $env:COMPUTERNAME
        install_dir     = $after.Dir
        product_version = $productVer
        service_status  = $svcStatus
        log_path        = $LogPath
    }
    Write-Host ($summary | ConvertTo-Json -Compress)

    if ($svcStatus -ne 'Running') {
        exit 2
    }
    exit $rc
} finally {
    if ($downloaded -and -not $KeepInstaller -and $setupExe -and (Test-Path -LiteralPath $setupExe)) {
        Remove-Item -LiteralPath $setupExe -Force -ErrorAction SilentlyContinue
    }
}
