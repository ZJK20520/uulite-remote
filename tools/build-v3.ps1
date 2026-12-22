# Build UU Lite v3 native pure-Rust workspace (clean-room bootstrap for Cargo, MinGW, WebView2, EasyTier).
$ErrorActionPreference = 'Stop'

$repo = Split-Path -Parent $PSScriptRoot
$work = if ($env:UULITE_BUILD_DIR) { $env:UULITE_BUILD_DIR } else { 'C:\UULiteBuild\uu-lite-v3' }
$dist = Join-Path $repo 'dist-v3'
$targetTriple = 'x86_64-pc-windows-gnu'
$etVersion = 'v2.6.4'

# Clear dead proxy env vars so downloads/cargo never hang.
foreach ($v in @('HTTP_PROXY', 'HTTPS_PROXY', 'ALL_PROXY', 'http_proxy', 'https_proxy', 'all_proxy')) {
    Remove-Item "Env:$v" -ErrorAction SilentlyContinue
}

# Auto-discover Cargo and MinGW (dlltool.exe / gcc.exe) even in clean shells.
$extraPaths = @(
    (Join-Path $env:USERPROFILE '.cargo\bin'),
    'C:\UULiteBuild\cargo\bin',
    'C:\UULiteBuild\w64devkit\bin',
    'C:\UULiteBuild\msys64\ucrt64\bin',
    'C:\UULiteBuild\msys64\mingw64\bin',
    'C:\msys64\ucrt64\bin',
    'C:\msys64\mingw64\bin'
)
foreach ($p in $extraPaths) {
    if ((Test-Path $p) -and ($env:PATH -notlike "*$p*")) {
        $env:PATH = "$p;$env:PATH"
    }
}

# Bootstrap Rust toolchain (stable-x86_64-pc-windows-gnu) if missing on a clean machine.
if (-not (Get-Command cargo.exe -ErrorAction SilentlyContinue)) {
    Write-Host "==> cargo.exe not found; bootstrapping rustup ($targetTriple)..."
    $rustupInit = Join-Path $env:TEMP 'rustup-init.exe'
    $env:RUSTUP_DIST_SERVER = 'https://rsproxy.cn'
    $env:RUSTUP_UPDATE_ROOT = 'https://rsproxy.cn/rustup'
    try {
        Invoke-WebRequest -UseBasicParsing -Uri 'https://rsproxy.cn/rustup/dist/x86_64-pc-windows-msvc/rustup-init.exe' -OutFile $rustupInit -TimeoutSec 60
    } catch {
        Invoke-WebRequest -UseBasicParsing -Uri 'https://win.rustup.rs/x86_64' -OutFile $rustupInit -TimeoutSec 60
    }
    & $rustupInit -y --default-toolchain "stable-$targetTriple" --profile minimal
    if ($LASTEXITCODE -ne 0) { throw "rustup-init failed (exit $LASTEXITCODE)" }
    $cargoBin = Join-Path $env:USERPROFILE '.cargo\bin'
    $env:PATH = "$cargoBin;$env:PATH"
}

if (Get-Command rustup.exe -ErrorAction SilentlyContinue) {
    $targets = & rustup target list --installed 2>&1
    if ($targets -notcontains $targetTriple) {
        Write-Host "==> Adding Rust target $targetTriple..."
        & rustup target add $targetTriple
        if ($LASTEXITCODE -ne 0) { throw "rustup target add $targetTriple failed" }
    }
}

# Bootstrap portable w64devkit (gcc + dlltool) if missing on a clean machine.
if (-not (Get-Command dlltool.exe -ErrorAction SilentlyContinue)) {
    $w64Dir = 'C:\UULiteBuild\w64devkit'
    if (-not (Test-Path "$w64Dir\bin\dlltool.exe")) {
        Write-Host "==> MinGW dlltool.exe not found; bootstrapping portable w64devkit..."
        $zip = Join-Path $env:TEMP 'w64devkit.zip'
        Invoke-WebRequest -UseBasicParsing -Uri 'https://github.com/skeeto/w64devkit/releases/download/v2.0.0/w64devkit-x64-2.0.0.zip' -OutFile $zip -TimeoutSec 120
        New-Item -ItemType Directory -Force 'C:\UULiteBuild' | Out-Null
        Expand-Archive -Path $zip -DestinationPath 'C:\UULiteBuild' -Force
    }
    if (Test-Path "$w64Dir\bin\dlltool.exe") {
        $env:PATH = "$w64Dir\bin;$env:PATH"
    }
}

New-Item -ItemType Directory -Force $work | Out-Null
New-Item -ItemType Directory -Force $dist | Out-Null

Copy-Item (Join-Path $repo 'Cargo.toml') (Join-Path $work 'Cargo.toml') -Force
if (Test-Path (Join-Path $repo 'Cargo.lock')) {
    Copy-Item (Join-Path $repo 'Cargo.lock') (Join-Path $work 'Cargo.lock') -Force
}
robocopy (Join-Path $repo 'crates') (Join-Path $work 'crates') /MIR /XD target /NFL /NDL /NJH /NJS | Out-Null
if ($LASTEXITCODE -ge 8) { throw "robocopy crates failed (exit $LASTEXITCODE)" }

Push-Location $work
try {
    cargo test --workspace --target $targetTriple
    if ($LASTEXITCODE -ne 0) { throw "cargo test failed" }
    cargo build --release --workspace --target $targetTriple
    if ($LASTEXITCODE -ne 0) { throw "cargo build failed" }
} finally {
    Pop-Location
}

$target = Join-Path $work "target\$targetTriple\release"
foreach ($exe in @('uulite.exe', 'uu-relay-server.exe')) {
    $src = Join-Path $target $exe
    $dst = Join-Path $dist $exe
    Copy-Item $src $dst -Force
    $bytes = [IO.File]::ReadAllBytes($dst)
    $peOff = [BitConverter]::ToInt32($bytes, 0x3C)
    $machine = [BitConverter]::ToUInt16($bytes, $peOff + 4)
    if ($machine -ne 0x8664) {
        throw "$exe is not x64 PE32+ (machine=0x$($machine.ToString('X4')))"
    }
    if ($exe -eq 'uulite.exe' -and (Get-Command objdump.exe -ErrorAction SilentlyContinue)) {
        $imports = (& objdump.exe -p $src | Select-String 'DLL Name:') -join "`n"
        foreach ($badDll in @('libgcc_s_seh-1.dll', 'libwinpthread-1.dll', 'libstdc++-6.dll')) {
            if ($imports -match [regex]::Escape($badDll)) {
                throw "uulite.exe unexpectedly imports dynamic MinGW DLL: $badDll"
            }
        }
    }
    "{0,-28} {1,12:N0} bytes  (PE32+ x64 OK)" -f $exe, (Get-Item $dst).Length
}

# The GNU build imports this DLL even for --version and --snapshot-wallpaper.
# Cargo emits all three architectures in subdirectories outside the DLL search path.
$wv2 = Get-ChildItem (Join-Path $target 'build') -Recurse -Filter 'WebView2Loader.dll' -ErrorAction SilentlyContinue |
    Where-Object { $_.Directory.Name -eq 'x64' } |
    Sort-Object LastWriteTimeUtc -Descending |
    Select-Object -First 1
if (-not $wv2 -and (Test-Path (Join-Path $repo 'dist\WebView2Loader.dll'))) {
    $wv2 = Get-Item (Join-Path $repo 'dist\WebView2Loader.dll')
}
if (-not $wv2) {
    throw "x64 WebView2Loader.dll not found in cargo build output or dist\"
}
$loaderBytes = [IO.File]::ReadAllBytes($wv2.FullName)
$loaderPE = [BitConverter]::ToInt32($loaderBytes, 0x3C)
if ([BitConverter]::ToUInt32($loaderBytes, $loaderPE) -ne 0x4550 -or
    [BitConverter]::ToUInt16($loaderBytes, $loaderPE + 4) -ne 0x8664) {
    throw "Expected x64 WebView2Loader.dll at $($wv2.FullName)"
}
foreach ($dir in @($target, $dist)) {
    Copy-Item -LiteralPath $wv2.FullName -Destination (Join-Path $dir 'WebView2Loader.dll') -Force
}
"{0,-28} {1,12:N0} bytes" -f 'WebView2Loader.dll', (Get-Item (Join-Path $dist 'WebView2Loader.dll')).Length

# Bundle MicrosoftEdgeWebview2Setup.exe (for silent WebView2 Runtime install on clean machines).
$wv2SetupDst = Join-Path $dist 'MicrosoftEdgeWebview2Setup.exe'
$wv2SetupSrc = Join-Path $repo 'dist\MicrosoftEdgeWebview2Setup.exe'
if (Test-Path $wv2SetupSrc) {
    Copy-Item $wv2SetupSrc $wv2SetupDst -Force
} elseif (-not (Test-Path $wv2SetupDst)) {
    Write-Host "==> Downloading MicrosoftEdgeWebview2Setup.exe..."
    Invoke-WebRequest -UseBasicParsing -Uri 'https://go.microsoft.com/fwlink/p/?LinkId=2124703' -OutFile $wv2SetupDst -TimeoutSec 90
}
$sig = Get-AuthenticodeSignature $wv2SetupDst
if ($sig.Status -ne 'Valid' -or $sig.SignerCertificate.Subject -notmatch 'Microsoft') {
    throw "MicrosoftEdgeWebview2Setup.exe Authenticode verification failed ($($sig.Status))"
}
"{0,-28} {1,12:N0} bytes  (Microsoft Signed OK)" -f 'MicrosoftEdgeWebview2Setup.exe', (Get-Item $wv2SetupDst).Length

# Keep upstream companion files. Always build the patched core separately so
# a stock core from dist\ or the release archive cannot undo the Windows fix.
$etFiles = @('easytier-cli.exe', 'Packet.dll', 'wintun.dll')
$missingEt = $etFiles | Where-Object { -not (Test-Path (Join-Path $repo "dist\$_")) -and -not (Test-Path (Join-Path $dist $_)) }
if ($missingEt.Count -gt 0) {
    Write-Host "==> Auto-downloading EasyTier $etVersion (x86_64) into staging..."
    $etZip = Join-Path $env:TEMP "easytier-$etVersion.zip"
    $etTmp = Join-Path $env:TEMP "easytier-$etVersion-extract"
    Invoke-WebRequest -UseBasicParsing -Uri "https://github.com/EasyTier/EasyTier/releases/download/$etVersion/easytier-windows-x86_64-$etVersion.zip" -OutFile $etZip -TimeoutSec 120
    if (Test-Path $etTmp) { Remove-Item $etTmp -Recurse -Force }
    Expand-Archive -Path $etZip -DestinationPath $etTmp -Force
    foreach ($f in $etFiles) {
        $found = Get-ChildItem $etTmp -Recurse -Filter $f | Select-Object -First 1
        if (-not $found) { throw "Downloaded EasyTier archive missing $f" }
        Copy-Item $found.FullName (Join-Path $dist $f) -Force
    }
}
foreach ($etFile in $etFiles) {
    $repoSrc = Join-Path $repo "dist\$etFile"
    $dst = Join-Path $dist $etFile
    if (Test-Path $repoSrc) {
        Copy-Item $repoSrc $dst -Force
    }
    if (-not (Test-Path $dst)) { throw "Missing required EasyTier asset: $etFile" }
    $h = (Get-FileHash $dst -Algorithm SHA256).Hash.Substring(0, 12)
    "{0,-28} {1,12:N0} bytes  (sha256:{2}...)" -f $etFile, (Get-Item $dst).Length, $h
}

& powershell.exe -NoProfile -ExecutionPolicy Bypass -File (Join-Path $PSScriptRoot 'easytier\build-core.ps1') -Destination $dist
if ($LASTEXITCODE -ne 0) { throw "Failed to build patched EasyTier" }

"build-v3: OK (uulite.exe x64 + WebView2Loader.dll + WebView2Setup + EasyTier + uu-relay-server.exe)"
