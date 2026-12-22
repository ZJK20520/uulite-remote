<#
.SYNOPSIS
    Batch SSH uploader and silent overwrite installer for UU Lite on Windows hosts.
.DESCRIPTION
    Copies the local installer and tools/install-silent.ps1 to each Windows target
    over OpenSSH (scp/ssh), verifies SHA256 on the target, runs unattended overwrite
    install (preserving existing dir & config.json), cleans up temporary files, and
    prints a summary table.
.EXAMPLE
    # Single host
    powershell -NoProfile -ExecutionPolicy Bypass -File .\tools\ssh-deploy.ps1 -Targets "Administrator@192.168.1.20"
.EXAMPLE
    # Multiple hosts (supports optional :port) with key auth and -AllowBg
    powershell -NoProfile -ExecutionPolicy Bypass -File .\tools\ssh-deploy.ps1 -Targets "admin@host1","admin@host2:2222" -IdentityFile ~\.ssh\id_ed25519 -AllowBg
.EXAMPLE
    # Load targets from a text file (one user@host[:port] per line, # comments allowed)
    powershell -NoProfile -ExecutionPolicy Bypass -File .\tools\ssh-deploy.ps1 -TargetFile .\hosts.txt -Headless
#>
[CmdletBinding()]
param(
    [string[]]$Targets,
    [string]$TargetFile,
    [string]$InstallerPath,
    [string]$IdentityFile,
    [switch]$Headless,
    [switch]$AllowBg,
    [switch]$AutoStart,
    [string]$Dir,
    [switch]$KeepRemote,
    [switch]$DryRun
)

$ErrorActionPreference = 'Stop'
$repo = Split-Path -Parent $PSScriptRoot
$silentScript = Join-Path $PSScriptRoot 'install-silent.ps1'

if (-not (Test-Path -LiteralPath $silentScript)) {
    throw "Missing companion script: $silentScript"
}

foreach ($cmd in @('ssh.exe', 'scp.exe')) {
    if (-not (Get-Command $cmd -ErrorAction SilentlyContinue)) {
        throw "OpenSSH client not found: $cmd"
    }
}

# Resolve target list (split on commas/semicolons/whitespace so `-File` and array calls both work)
$targetList = New-Object 'System.Collections.Generic.List[string]'
if ($Targets) {
    foreach ($t in $Targets) {
        foreach ($part in ($t -split '[,;\s]+')) {
            $v = $part.Trim()
            if ($v) { $targetList.Add($v) }
        }
    }
}
if ($TargetFile) {
    foreach ($line in (Get-Content -LiteralPath $TargetFile -Encoding UTF8)) {
        $v = ($line -replace '#.*$', '').Trim()
        if ($v) { $targetList.Add($v) }
    }
}
if ($targetList.Count -eq 0) {
    throw 'No targets specified. Pass -Targets "user@host" or -TargetFile hosts.txt.'
}

# Resolve installer package
if (-not $InstallerPath) {
    $cand = @(
        (Join-Path $repo 'out\full-log-20261222\UU-Lite-FullLog-Test-Setup.exe'),
        (Join-Path $repo 'out\UULite-v3.9.31-Setup.exe')
    )
    foreach ($c in $cand) {
        if (Test-Path -LiteralPath $c) { $InstallerPath = $c; break }
    }
    if (-not $InstallerPath) {
        $latest = Get-ChildItem -Path (Join-Path $repo 'out') -Recurse -Filter '*Setup.exe' -File -ErrorAction SilentlyContinue |
            Sort-Object LastWriteTimeUtc -Descending |
            Select-Object -First 1
        if ($latest) { $InstallerPath = $latest.FullName }
    }
}
if (-not $InstallerPath -or -not (Test-Path -LiteralPath $InstallerPath)) {
    throw "Installer not found. Pass -InstallerPath <path\to\setup.exe>."
}
$InstallerPath = (Resolve-Path -LiteralPath $InstallerPath).Path
$setupName = Split-Path -Leaf $InstallerPath
$sha256 = (Get-FileHash -LiteralPath $InstallerPath -Algorithm SHA256).Hash.ToLowerInvariant()

# Windows OpenSSH scp.exe fails on non-ASCII local paths under PowerShell 5.1; stage into ASCII %TEMP% when needed.
$scpInstallerPath = $InstallerPath
$scpScriptPath = $silentScript
$stagedTempDir = $null
if ($InstallerPath -match '[^\x00-\x7F]' -or $silentScript -match '[^\x00-\x7F]') {
    $stagedTempDir = Join-Path $env:TEMP ("uulite-scp-" + [Guid]::NewGuid().ToString('N').Substring(0, 8))
    New-Item -ItemType Directory -Force -Path $stagedTempDir | Out-Null
    $scpInstallerPath = Join-Path $stagedTempDir $setupName
    $scpScriptPath = Join-Path $stagedTempDir 'install-silent.ps1'
    Copy-Item -LiteralPath $InstallerPath -Destination $scpInstallerPath -Force
    Copy-Item -LiteralPath $silentScript -Destination $scpScriptPath -Force
}

Write-Host ("==> Installer : {0}" -f $InstallerPath)
Write-Host ("==> SHA256    : {0}" -f $sha256)
Write-Host ("==> Targets   : {0}" -f ($targetList -join ', '))

function Parse-Target([string]$raw) {
    $clean = $raw -replace '^ssh://', ''
    # Supports user@host, host, user@host:port, user@[ipv6]:port, ssh://user@host:port
    if ($clean -match '^(.+@)?\[([^\]]+)\]:(\d+)$') {
        return [pscustomobject]@{
            Spec = ('{0}[{1}]' -f $Matches[1], $Matches[2])
            Host = $Matches[2]
            Port = $Matches[3]
            Display = $raw
        }
    }
    if ($clean -match '^(.+@)?\[([^\]]+)\]$') {
        return [pscustomobject]@{
            Spec = ('{0}[{1}]' -f $Matches[1], $Matches[2])
            Host = $Matches[2]
            Port = $null
            Display = $raw
        }
    }
    if ($clean -match '^([^:]+):(\d+)$') {
        return [pscustomobject]@{
            Spec = $Matches[1]
            Host = $Matches[1]
            Port = $Matches[2]
            Display = $raw
        }
    }
    return [pscustomobject]@{
        Spec = $clean
        Host = $clean
        Port = $null
        Display = $raw
    }
}

$extraFlags = New-Object 'System.Collections.Generic.List[string]'
if ($Headless)  { $extraFlags.Add('-Headless') }
if ($AllowBg)   { $extraFlags.Add('-AllowBg') }
if ($AutoStart) { $extraFlags.Add('-AutoStart') }
if ($Dir) {
    if ($Dir -match '["'']') { throw 'Invalid characters in -Dir' }
    $extraFlags.Add(('-Dir "{0}"' -f $Dir.TrimEnd('\')))
}

$remoteDirWin = 'C:\ProgramData\uulite-deploy'
$remoteDirScp = 'C:/ProgramData/uulite-deploy'
$remoteSetupWin = "$remoteDirWin\$setupName"
$remoteScriptWin = "$remoteDirWin\install-silent.ps1"

$results = New-Object 'System.Collections.Generic.List[object]'

foreach ($rawTarget in $targetList) {
    $t = Parse-Target $rawTarget
    Write-Host ""
    Write-Host ("=== [{0}] ===" -f $t.Display)

    $commonOpts = @('-o', 'ConnectTimeout=10', '-o', 'ServerAliveInterval=15', '-o', 'ServerAliveCountMax=3')
    if ($IdentityFile) {
        $commonOpts += @('-i', (Resolve-Path -LiteralPath $IdentityFile).Path)
    }
    $sshOpts = $commonOpts + $(if ($t.Port) { @('-p', $t.Port) } else { @() })
    $scpOpts = $commonOpts + $(if ($t.Port) { @('-P', $t.Port) } else { @() })

    $mkdirCmd = "powershell.exe -NoProfile -Command `"New-Item -ItemType Directory -Force -Path '$remoteDirWin' | Out-Null`""
    $installCmd = "powershell.exe -NoProfile -ExecutionPolicy Bypass -File `"$remoteScriptWin`" -InstallerPath `"$remoteSetupWin`" -Sha256 $sha256 $($extraFlags -join ' ')"
    $cleanupCmd = "powershell.exe -NoProfile -Command `"Remove-Item -LiteralPath '$remoteDirWin' -Recurse -Force -ErrorAction SilentlyContinue`""

    if ($DryRun) {
        Write-Host ("[DryRun] ssh {0} {1} {2}" -f ($sshOpts -join ' '), $t.Spec, $mkdirCmd)
        Write-Host ("[DryRun] scp {0} `"{1}`" `"{2}`" {3}:{4}/" -f ($scpOpts -join ' '), $scpInstallerPath, $scpScriptPath, $t.Spec, $remoteDirScp)
        Write-Host ("[DryRun] ssh {0} {1} {2}" -f ($sshOpts -join ' '), $t.Spec, $installCmd)
        if (-not $KeepRemote) {
            Write-Host ("[DryRun] ssh {0} {1} {2}" -f ($sshOpts -join ' '), $t.Spec, $cleanupCmd)
        }
        $results.Add([pscustomobject]@{ Target = $t.Display; OK = $true; ExitCode = 0; Version = 'dry-run'; Service = 'dry-run'; Note = '' })
        continue
    }

    $remoteDirCreated = $false
    try {
        & ssh.exe @sshOpts $t.Spec $mkdirCmd
        if ($LASTEXITCODE -ne 0) { throw "mkdir failed (exit $LASTEXITCODE)" }
        $remoteDirCreated = $true

        & scp.exe @scpOpts $scpInstallerPath $scpScriptPath ("{0}:{1}/" -f $t.Spec, $remoteDirScp)
        if ($LASTEXITCODE -ne 0) { throw "scp upload failed (exit $LASTEXITCODE)" }

        $out = & ssh.exe @sshOpts $t.Spec $installCmd 2>&1
        $rc = $LASTEXITCODE
        $out | ForEach-Object { Write-Host $_ }

        $ver = ''
        $svc = ''
        foreach ($line in $out) {
            $s = "$line".Trim()
            if ($s.StartsWith('{') -and $s.EndsWith('}')) {
                try {
                    $j = $s | ConvertFrom-Json
                    if ($j.product_version) { $ver = $j.product_version }
                    if ($j.service_status) { $svc = $j.service_status }
                } catch {}
            }
        }

        $ok = ($rc -eq 0 -or $rc -eq 3010)
        $note = if ($rc -eq 3010) { 'reboot required' } elseif (-not $ok) { 'install failed' } else { '' }
        $results.Add([pscustomobject]@{ Target = $t.Display; OK = $ok; ExitCode = $rc; Version = $ver; Service = $svc; Note = $note })
    } catch {
        Write-Warning ("[{0}] {1}" -f $t.Display, $_.Exception.Message)
        $results.Add([pscustomobject]@{ Target = $t.Display; OK = $false; ExitCode = -1; Version = ''; Service = ''; Note = $_.Exception.Message })
    } finally {
        if ($remoteDirCreated -and -not $KeepRemote) {
            & ssh.exe @sshOpts $t.Spec $cleanupCmd 2>$null | Out-Null
        }
    }
}

if ($stagedTempDir -and (Test-Path -LiteralPath $stagedTempDir)) {
    Remove-Item -LiteralPath $stagedTempDir -Recurse -Force -ErrorAction SilentlyContinue
}

Write-Host ""
Write-Host "=== Summary ==="
$results | Format-Table -AutoSize
$failed = @($results | Where-Object { -not $_.OK })
if ($failed.Count -gt 0) {
    exit 1
}
exit 0
