# Android 正式包签名与升级

## 覆盖安装

旧版 GitHub 安装包（包括 3.9.30）使用临时调试签名。首次换用固定签名包，先保存服务器地址、房间、连接密钥等配置，再卸载旧版。此后请保持包名 `com.uulite.remote`、正式证书不变，每次发布递增版本号。开发调试包与正式包使用不同证书。

用 Android SDK Build Tools 的 `apksigner verify --verbose --print-certs <文件名.apk>` 检查签名。唯一签名人的 SHA-256 指纹必须与 [release-cert.sha256](../android/release-cert.sha256) 一致。不要把这个文件改成每次构建时临时生成的值。

## GitHub Actions

1. 修改根目录 `Cargo.toml` 的版本号，格式为主版本.次版本.修订号，后两段各为 0 到 99。版本码使用主版本 × 10000 + 次版本 × 100 + 修订号。保留现有包名。
2. 在 `main` 手动运行 Release 工作流。Gradle 生成未签名 APK。另一个运行器在 `android-release` 环境中签名、校验证书并检查包名及版本。手动运行还会在 Android 14 模拟器上执行安装和覆盖安装，不发布 Release。
3. 正式发布时推送与版本号对应的 `v主版本.次版本.修订号` 标签。只分发 `android-arm64-apk` 中的签名包。缺少密钥、签名不符或版本号与标签不匹配会阻止发布。

`android-release` 环境仅允许 `main` 分支和 `v*` 标签。维护者应限制这些引用的写入权限，尤其要审查工作流变更。以下两项存储在该环境的 Secrets 中，不能写入源码、日志或工作流产物。

- `UULITE_ANDROID_KEYSTORE_B64` 保存加密的 PKCS#12 文件的 Base64 内容，密钥别名为 `uulite`。
- `UULITE_ANDROID_PASSWORD` 保存密钥库和私钥共用的口令。

## 本机与备份

Windows 正式构建使用当前用户的 `%LOCALAPPDATA%\UULite\Signing\release.p12`，并在 Gradle 退出后读取同目录的 `release.password.dpapi`。口令受当前 Windows 用户的 DPAPI 保护。缺少凭据时脚本会停止。普通开发使用 `tools\build-android.ps1 -DebugApk`，产物带 `-debug.apk` 后缀。

**重装系统或更换电脑前应另存可恢复的离线备份。** 不能只复制 DPAPI 文件到新电脑。可在原 Windows 用户下用以下 PowerShell 命令导出一份用独立口令保护的 PKCS#12。运行时指定仓库外的离线备份路径，在 keytool 的交互提示中输入新口令并妥善保存。原始文件不变。

```powershell
$root = Join-Path $env:LOCALAPPDATA 'UULite\Signing'
$dest = Read-Host '输入新的离线备份文件完整路径（.p12）'
if (Test-Path -LiteralPath $dest) { throw '请使用新文件名' }
try {
    $secret = Get-Content "$root\release.password.dpapi" | ConvertTo-SecureString
    $env:UU_BACKUP_SOURCE_PASS = [Net.NetworkCredential]::new('', $secret).Password
    & 'C:\UULiteBuild\android-tools\jdk17\bin\keytool.exe' -importkeystore `
        -srckeystore "$root\release.p12" -srcstoretype PKCS12 -srcalias uulite `
        -srcstorepass:env UU_BACKUP_SOURCE_PASS -destkeystore $dest -deststoretype PKCS12
    if ($LASTEXITCODE) { throw '备份失败' }
} finally {
    Remove-Item Env:UU_BACKUP_SOURCE_PASS -ErrorAction SilentlyContinue
}
```

恢复时先用 `keytool -list -keystore <备份文件> -alias uulite` 核对证书指纹（忽略冒号和大小写）。仅在新机器上创建仅当前用户可读的签名目录，将核验通过的文件复制为 `release.p12`。在该用户下执行以下命令，输入备份时使用的口令，再构建并验证 APK。

```powershell
$root = Join-Path $env:LOCALAPPDATA 'UULite\Signing'
Read-Host '备份口令' -AsSecureString | ConvertFrom-SecureString |
    Set-Content "$root\release.password.dpapi" -Encoding ASCII
```

若需恢复 GitHub 环境，同时更新密钥库与口令两项 Secrets。不要生成新密钥替代旧密钥。有关签名和版本的规则见 [Android 应用签名文档](https://developer.android.com/studio/publish/app-signing)。
