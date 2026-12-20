# Build script for UU Lite Android Controller APK (arm64-v8a Rust QUIC JNI + Kotlin MediaCodec)
param(
    [string]$ToolsRoot = "C:\UULiteBuild\android-tools"
)

$ErrorActionPreference = "Stop"
$RepoRoot = Split-Path -Parent $PSScriptRoot
$BuildRoot = Join-Path "C:\UULiteBuild" ("android-stage-" + [guid]::NewGuid().ToString("N"))
$JdkDir = Join-Path $ToolsRoot "jdk17"
$SdkDir = Join-Path $ToolsRoot "sdk"
$GradleDir = Join-Path $ToolsRoot "gradle"
$NdkDir = Get-ChildItem (Join-Path $SdkDir "ndk") -Directory -ErrorAction SilentlyContinue | Sort-Object Name -Descending | Select-Object -First 1 -ExpandProperty FullName

if (-not (Test-Path "$JdkDir\bin\java.exe")) { throw "JDK 17 not found at $JdkDir" }
if (-not $NdkDir) { throw "Android NDK not found under $SdkDir\ndk" }
if (-not (Test-Path "$GradleDir\bin\gradle.bat")) { throw "Gradle not found at $GradleDir" }

# Mirror workspace to ASCII path C:\UULiteBuild\uu-lite-v3 so NDK clang & Gradle never choke on CJK paths.
New-Item -ItemType Directory -Force -Path $BuildRoot | Out-Null
# Stage sources only. Never mirror over an existing development checkout.
foreach ($part in @("android", "crates")) {
    robocopy (Join-Path $RepoRoot $part) (Join-Path $BuildRoot $part) /E /XD target .gradle build /XF *.exe *.apk | Out-Null
    if ($LASTEXITCODE -ge 8) { throw "robocopy failed ($LASTEXITCODE)" }
}
Copy-Item (Join-Path $RepoRoot 'Cargo.toml') $BuildRoot
Write-Host "Android stage: $BuildRoot"

$env:JAVA_HOME = $JdkDir
$env:ANDROID_HOME = $SdkDir
$env:ANDROID_SDK_ROOT = $SdkDir
$CargoBin = Join-Path $env:USERPROFILE ".cargo\bin"
$NdkBin = Join-Path $NdkDir "toolchains\llvm\prebuilt\windows-x86_64\bin"
$HostMinGw = @(
    'C:\UULiteBuild\w64devkit\bin',
    'C:\UULiteBuild\msys64\ucrt64\bin',
    'C:\UULiteBuild\msys64\mingw64\bin',
    'C:\msys64\ucrt64\bin',
    'C:\msys64\mingw64\bin'
) | Where-Object { Test-Path $_ }
$HostPathPrefix = (@($CargoBin, $JdkDir + '\bin', $GradleDir + '\bin', $NdkBin) + $HostMinGw) -join ';'
$env:PATH = "$HostPathPrefix;$env:PATH"

# Configure Rust -> Android arm64-v8a cross-compilation (API 26)
$env:CC_aarch64_linux_android = (Join-Path $NdkBin "aarch64-linux-android26-clang.cmd")
$env:CXX_aarch64_linux_android = (Join-Path $NdkBin "aarch64-linux-android26-clang++.cmd")
$env:AR_aarch64_linux_android = (Join-Path $NdkBin "llvm-ar.exe")
$env:CARGO_TARGET_AARCH64_LINUX_ANDROID_LINKER = (Join-Path $NdkBin "aarch64-linux-android26-clang.cmd")

Write-Host "==> [1/2] Compiling Rust JNI core (libuulite_android.so, aarch64-linux-android)..."
Push-Location (Join-Path $BuildRoot "crates\android-core")
$prevEap = $ErrorActionPreference
$ErrorActionPreference = "Continue"
try {
    & cargo build --release --target aarch64-linux-android
    if ($LASTEXITCODE -ne 0) { throw "cargo build android-core failed ($LASTEXITCODE)" }
} finally {
    $ErrorActionPreference = $prevEap
    Pop-Location
}

$SoSrc = Join-Path $BuildRoot "crates\android-core\target\aarch64-linux-android\release\libuulite_android.so"
if (-not (Test-Path $SoSrc)) { throw "Missing compiled $SoSrc" }

$JniOut = Join-Path $BuildRoot "android\app\src\main\jniLibs\arm64-v8a"
New-Item -ItemType Directory -Force -Path $JniOut | Out-Null
Copy-Item -Force $SoSrc (Join-Path $JniOut "libuulite_android.so")
Write-Host ("Copied libuulite_android.so ({0:N0} bytes)" -f (Get-Item $SoSrc).Length)

# Bundle unpacked static EasyTier arm64 sidecar binaries (zero dynamic linker, zero UPX execmem)
$EtUnpacked = Join-Path $ToolsRoot "easytier-unpacked"
foreach ($etName in @("libeasytier_core.so", "libeasytier_cli.so")) {
    $etSrc = Join-Path $EtUnpacked $etName
    if (-not (Test-Path $etSrc)) { throw "Missing unpacked EasyTier binary at $etSrc" }
    Copy-Item -Force $etSrc (Join-Path $JniOut $etName)
    Write-Host ("Bundled {0} ({1:N0} bytes)" -f $etName, (Get-Item $etSrc).Length)
}

# Copy UU Lite app icon into mipmap-xxxhdpi
$IconDstDir = Join-Path $BuildRoot "android\app\src\main\res\mipmap-xxxhdpi"
New-Item -ItemType Directory -Force -Path $IconDstDir | Out-Null
$IconSrc = Join-Path $BuildRoot "crates\app\assets\uulite-icon-256.png"
if (-not (Test-Path $IconSrc)) { throw "Missing icon at $IconSrc" }
Copy-Item -Force $IconSrc (Join-Path $IconDstDir "ic_launcher.png")
Copy-Item -Force $IconSrc (Join-Path $IconDstDir "ic_launcher_round.png")

# Write local.properties for Gradle
$SdkEsc = $SdkDir.Replace('\', '\\')
Set-Content -Encoding ASCII -Path (Join-Path $BuildRoot "android\local.properties") -Value "sdk.dir=$SdkEsc"

Write-Host "==> [2/2] Building Android APK with Gradle..."
Push-Location (Join-Path $BuildRoot "android")
$prevEap = $ErrorActionPreference
$ErrorActionPreference = "Continue"
try {
    & "$GradleDir\bin\gradle.bat" assembleRelease --no-daemon
    if ($LASTEXITCODE -ne 0) { throw "gradle assembleRelease failed ($LASTEXITCODE)" }
} finally {
    $ErrorActionPreference = $prevEap
    Pop-Location
}

$ApkSrc = Join-Path $BuildRoot "android\app\build\outputs\apk\release\app-release.apk"
if (-not (Test-Path $ApkSrc)) { throw "APK not produced at $ApkSrc" }

$Ver = (Select-String -Path (Join-Path $RepoRoot "Cargo.toml") -Pattern '^version\s*=\s*"([^"]+)"').Matches[0].Groups[1].Value
$OutDir = Join-Path $RepoRoot "out"
New-Item -ItemType Directory -Force -Path $OutDir | Out-Null
$ApkDst = Join-Path $OutDir "UULite-v$Ver-Android.apk"
Copy-Item -Force $ApkSrc $ApkDst
$Hash = (Get-FileHash $ApkDst -Algorithm SHA256).Hash
Write-Host ("build-android: OK -> {0} ({1:N0} bytes, SHA256={2})" -f $ApkDst, (Get-Item $ApkDst).Length, $Hash)
