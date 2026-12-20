# Run in a separate PowerShell process. This only builds the Windows sidecar.
param(
    [string]$Work = 'C:\UULiteBuild\et-264-uu',
    [string]$Destination = (Join-Path $PSScriptRoot '..\..\dist-v3'),
    [switch]$Test
)
$ErrorActionPreference = 'Stop'
$version = '2.6.4'
$patch = Join-Path $PSScriptRoot 'nat3-windows.patch'
$patchId = (Get-FileHash -LiteralPath $patch).Hash.Substring(0,16)
$source = Join-Path $Work "source-$patchId"
$Destination = [IO.Path]::GetFullPath($Destination)
New-Item -ItemType Directory -Force -Path $Work,$Destination | Out-Null
$packet = Join-Path $Destination 'Packet.dll'
if (-not (Test-Path -LiteralPath $packet)) { throw "Place EasyTier 2.6.4 companion files in $Destination first (missing Packet.dll)" }

function Get-VerifiedArchive([string]$File, [string]$Url, [string]$Sha256) {
    if (-not (Test-Path -LiteralPath $File)) {
        & "$env:SystemRoot\System32\curl.exe" -fsSL --retry 3 --max-time 180 $Url -o "$File.download"
        if ($LASTEXITCODE -or (Get-FileHash -LiteralPath "$File.download").Hash -ne $Sha256) {
            throw "Failed to download and verify $Url"
        }
        Move-Item -LiteralPath "$File.download" -Destination $File
    }
    if ((Get-FileHash -LiteralPath $File).Hash -ne $Sha256) { throw "Unexpected SHA256 for $File" }
}

$env:PATH = "$env:USERPROFILE\.cargo\bin;$env:PATH;C:\UULiteBuild\msys64\ucrt64\bin;C:\UULiteBuild\w64devkit\bin"
$env:CARGO_HOME = "$Work\cargo"
$env:CARGO_TARGET_DIR = "$Work\target"
$env:CARGO_NET_GIT_FETCH_WITH_CLI = 'true'
$env:CARGO_PROFILE_RELEASE_LTO = 'false'
$env:CARGO_PROFILE_RELEASE_CODEGEN_UNITS = '16'
$env:CARGO_PROFILE_RELEASE_OPT_LEVEL = '2'
$env:CARGO_PROFILE_TEST_DEBUG = '0'
foreach ($tool in 'git.exe','cargo.exe','gcc.exe','dlltool.exe') {
    if (-not (Get-Command $tool -ErrorAction SilentlyContinue)) { throw "Missing build tool $tool" }
}
Get-VerifiedArchive "$Work\et.tar.gz" "https://codeload.github.com/EasyTier/EasyTier/tar.gz/refs/tags/v$version" '352C0866DA709415A837405A6CE4F51B8DFAE27E5D5C1DA1FB4D8F7338E46795'
Get-VerifiedArchive "$Work\protoc.zip" 'https://github.com/protocolbuffers/protobuf/releases/download/v26.0-rc1/protoc-26.0-rc-1-win64.zip' '61D80FDD57B9EA1072625085CBAD085DD00310652EA494B8E38C6B76C9EE0516'
Get-VerifiedArchive "$Work\libclang.zip" 'https://files.pythonhosted.org/packages/0b/2d/3f480b1e1d31eb3d6de5e3ef641954e5c67430d5ac93b7fa7e07589576c7/libclang-18.1.1-py2.py3-none-win_amd64.whl' '4DD2D3B82FAB35E2BF9CA717D7B63AC990A3519C7E312F19FA8E86DCC712F7FB'
$env:LIBCLANG_PATH = "$Work\llvm\libclang-18.1.1.data\platlib\clang\native"
if (-not (Test-Path "$env:LIBCLANG_PATH\libclang.dll")) { Expand-Archive "$Work\libclang.zip" "$Work\llvm" -Force }
if (-not (Test-Path "$Work\protoc\bin\protoc.exe")) { Expand-Archive "$Work\protoc.zip" "$Work\protoc" -Force }
$env:PATH = "$Work\protoc\bin;$env:PATH"
# EasyTier pins Rust 1.95 without a host triple. On Windows runners rustup
# otherwise defaults to MSVC even when the parent build targets MinGW.
$env:RUSTUP_TOOLCHAIN = '1.95-x86_64-pc-windows-gnu'
$hostInfo = & rustc.exe -vV
if ($LASTEXITCODE -or $hostInfo -notcontains 'host: x86_64-pc-windows-gnu') {
    throw "Install the GNU host with rustup toolchain install $env:RUSTUP_TOOLCHAIN --profile minimal"
}
if ((gcc -dumpmachine) -ne 'x86_64-w64-mingw32') { throw 'Expected x64 MinGW GCC' }
$headers = (gcc -print-file-name=include).Trim() -replace '\\','/'
$ucrt = (Split-Path (Split-Path (Get-Command gcc.exe).Source)) -replace '\\','/'
# Do not let bindgen append the runner's LLVM resource headers after GCC's
# stddef.h. Both declare max_align_t. MinGW distributions use two CRT layouts.
$crt = @("$ucrt/include", "$ucrt/x86_64-w64-mingw32/include") |
    Where-Object { Test-Path "$_/stdio.h" } | Select-Object -First 1
if (-not $crt -or -not (Test-Path "$headers/stddef.h")) { throw "Missing MinGW headers under $ucrt" }
$env:BINDGEN_EXTRA_CLANG_ARGS = "--target=x86_64-pc-windows-gnu -nostdinc -isystem `"$headers`" -isystem `"$crt`""
Write-Host "EasyTier: $env:RUSTUP_TOOLCHAIN, GCC headers $headers, CRT $crt"

if (-not (Test-Path -LiteralPath $source)) {
    $temp = Join-Path $Work ("unpack-" + [guid]::NewGuid().ToString('N'))
    New-Item -ItemType Directory -Path $temp | Out-Null
    # Archive symlinks cannot be created by ordinary Windows accounts.
    $links = @('easytier/LICENSE','easytier/README.md','easytier/README_CN.md','easytier/assets','easytier-rpc-build/LICENSE')
    $excludes = $links | ForEach-Object { "--exclude=EasyTier-$version/$_" }
    & "$env:SystemRoot\System32\tar.exe" @excludes --strip-components 1 -xzf "$Work\et.tar.gz" -C $temp
    if ($LASTEXITCODE) { throw 'Could not unpack EasyTier' }
    foreach ($link in $links) {
        Copy-Item -LiteralPath (Join-Path $temp (Split-Path $link -Leaf)) -Destination (Join-Path $temp $link) -Recurse
    }
    Push-Location $temp
    try {
        git apply --whitespace=error $patch
        if ($LASTEXITCODE) { throw 'EasyTier patch did not apply' }
    } finally { Pop-Location }
    Move-Item -LiteralPath $temp -Destination $source
}

Push-Location $source
try {
    git apply --reverse --check $patch
    if ($LASTEXITCODE) { throw 'Patched source verification failed' }
    if ($Test) {
        $testDeps = Join-Path $env:CARGO_TARGET_DIR 'debug\deps'
        New-Item -ItemType Directory -Force -Path $testDeps | Out-Null
        Copy-Item -LiteralPath $packet -Destination $testDeps -Force
        cargo test --locked -p easytier --lib --features mimalloc -- 'connector::udp_hole_punch::common::tests::' 'connector::udp_hole_punch::cone::tests::' uulite_startup_schedule_is_bounded --test-threads 1
        if ($LASTEXITCODE) { throw 'UDP regression test failed' }
    }
    cargo build --locked --release -p easytier --bin easytier-core --features mimalloc
    if ($LASTEXITCODE) { throw 'EasyTier core build failed' }
    $exe = Join-Path $env:CARGO_TARGET_DIR 'release\easytier-core.exe'
    Copy-Item -LiteralPath $packet -Destination (Split-Path $exe) -Force
    $built = & $exe --version
    if ($LASTEXITCODE -or $built -notmatch 'uulite-nat3\.2$') { throw "Unexpected binary version $built" }
    Copy-Item -LiteralPath $exe -Destination (Join-Path $Destination 'easytier-core.exe') -Force
    Copy-Item -LiteralPath 'LICENSE' -Destination (Join-Path $Destination 'EasyTier-LICENSE.txt') -Force
    Write-Host "$built SHA256 $((Get-FileHash $exe).Hash)"
} finally { Pop-Location }
