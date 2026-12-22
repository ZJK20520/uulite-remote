# One-click build & installer packaging for UU Lite v3.
# Modes:
#   -Mode public  (default): builds out\UULite-v<ver>-Setup.exe with ZERO hardcoded server/secret (safe for GitHub Releases).
#   -Mode private          : reads deploy\params.iss and builds out\UULite-v<ver>-Setup-Private.exe for personal pre-configured deploys.

param(
    [ValidateSet('public', 'private')]
    [string]$Mode = 'public',
    [switch]$SkipBuild
)

$ErrorActionPreference = 'Stop'
$repo = Split-Path -Parent $PSScriptRoot

foreach ($v in @('HTTP_PROXY', 'HTTPS_PROXY', 'ALL_PROXY', 'http_proxy', 'https_proxy', 'all_proxy')) {
    Remove-Item "Env:$v" -ErrorAction SilentlyContinue
}

Push-Location $repo
try {
    if (-not $SkipBuild) {
        Write-Host "==> [1/2] Building & testing pure-Rust v3 workspace (x86_64-pc-windows-gnu)..."
        & (Join-Path $PSScriptRoot 'build-v3.ps1')
    }

    $cargoToml = Get-Content (Join-Path $repo 'Cargo.toml') -Raw
    $appVer = if ($cargoToml -match '(?m)^\s*version\s*=\s*"([^"]+)"') { $Matches[1] } else { '3.2.0' }

    # Pin the unmodified upstream driver archive. Packaging never stages a driver on the build machine.
    $vddZip = Join-Path $repo 'installer\vdd\MttVDD-26.12.3-x64.zip'
    if ((Get-FileHash -LiteralPath $vddZip -Algorithm SHA256).Hash -ne '9238068c6288e05445381e7bfb111d71e1a554d44f5f9293d5156d181c83c066') {
        throw 'Virtual display driver archive SHA256 mismatch'
    }
    $vddDir = Join-Path $repo 'dist-v3\vdd'
    Expand-Archive -LiteralPath $vddZip -DestinationPath $vddDir -Force
    if ((Get-AuthenticodeSignature -FilePath (Join-Path $vddDir 'MttVDD.cat')).Status -ne 'Valid') {
        throw 'Virtual display driver catalog signature verification failed'
    }
    $isccArgs = @("/DUU_VER=$appVer")
    $outName = "UULite-v$appVer-Setup.exe"
    if ($Mode -eq 'private') {
        $paramsIss = Join-Path $repo 'deploy\params.iss'
        if (-not (Test-Path $paramsIss)) {
            throw "deploy\params.iss missing! Copy deploy\params.iss.example to deploy\params.iss and set your real UU_SERVER / UU_ROOM / UU_SECRET for -Mode private."
        }
        $paramsContent = Get-Content $paramsIss -Raw
        if ($paramsContent -match 'YOUR-CENTER-HOST|change-me-per-deployment') {
            throw "deploy\params.iss still contains placeholder values. Refusing to package private installer."
        }
        $outName = "UULite-v$appVer-Setup-Private.exe"
        Write-Host "==> [2/2] Packaging PRIVATE installer out\$outName (v$appVer, using deploy\params.iss)..."
    } else {
        $isccArgs += '/DUU_PUBLIC=1'
        Write-Host "==> [2/2] Packaging PUBLIC open-source installer out\$outName (v$appVer, zero hardcoded servers/secrets)..."
    }

    $iscc = $null
    $isccVer = [version]'0.0.0'
    foreach ($regPath in @(
        'HKCU:\SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall\Inno Setup 6_is1',
        'HKLM:\SOFTWARE\WOW6432Node\Microsoft\Windows\CurrentVersion\Uninstall\Inno Setup 6_is1',
        'HKLM:\SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall\Inno Setup 6_is1',
        'HKLM:\SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall\Inno Setup 7_is1'
    )) {
        $prop = Get-ItemProperty $regPath -ErrorAction SilentlyContinue
        if ($prop -and $prop.InstallLocation) {
            $cand = Join-Path $prop.InstallLocation 'ISCC.exe'
            if (Test-Path $cand) {
                $verStr = if ($prop.DisplayVersion -match '(\d+\.\d+(?:\.\d+)?)') { $Matches[1] } else { '6.0.0' }
                $v = [version]$verStr
                if ($v -gt $isccVer) { $isccVer = $v; $iscc = $cand }
            }
        }
    }
    if (-not $iscc) {
        $cmdIscc = Get-Command iscc.exe -ErrorAction SilentlyContinue
        if ($cmdIscc) { $iscc = $cmdIscc.Source }
    }
    if (-not $iscc -or $isccVer -lt [version]'6.7.0') {
        Write-Host "==> Inno Setup 6.7+ not found (detected: $isccVer); downloading & silently installing Inno Setup 6.7.4..."
        $innoSetup = Join-Path $env:TEMP 'innosetup-6.7.4.exe'
        Invoke-WebRequest -UseBasicParsing -Uri 'https://github.com/jrsoftware/issrc/releases/download/is-6_7_4/innosetup-6.7.4.exe' -OutFile $innoSetup -TimeoutSec 120
        $sig = Get-AuthenticodeSignature $innoSetup
        if ($sig.Status -ne 'Valid') { throw "Inno Setup installer signature invalid: $($sig.Status)" }
        & $innoSetup /VERYSILENT /SUPPRESSMSGBOXES /NORESTART /CURRENTUSER
        if ($LASTEXITCODE -ne 0) { throw "Inno Setup silent install failed (exit $LASTEXITCODE)" }
        foreach ($c in @(
            (Join-Path $env:LOCALAPPDATA 'Programs\Inno Setup 6\ISCC.exe'),
            'C:\Program Files (x86)\Inno Setup 6\ISCC.exe',
            'C:\Program Files\Inno Setup 6\ISCC.exe'
        )) {
            if (Test-Path $c) { $iscc = $c; break }
        }
    }
    if (-not $iscc) { throw "ISCC.exe (Inno Setup 6.7+) not found after bootstrap" }

    $isccArgs += (Join-Path $repo 'install-v3.iss')
    & $iscc @isccArgs
    if ($LASTEXITCODE -ne 0) { throw "ISCC failed (exit $LASTEXITCODE)" }

    $outExe = Join-Path $repo ("out\$outName")
    if (Test-Path $outExe) {
        $info = Get-Item $outExe
        $hash = (Get-FileHash $outExe -Algorithm SHA256).Hash
        Write-Host ("package-v3 ({0}): OK -> {1} ({2:N0} bytes, SHA256={3})" -f $Mode, $info.FullName, $info.Length, $hash)
    } else {
        Write-Host "package-v3 ($Mode): OK"
    }
} finally {
    Pop-Location
}
