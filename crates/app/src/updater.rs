//! In-app updates never accept an executable path, hash or URL from WebView IPC.
use anyhow::{bail, ensure, Context, Result};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio::io::AsyncWriteExt;

use crate::service::{compare_semver, DEFAULT_UPDATE_REPO};

struct Asset {
    name: String,
    url: String,
    bytes: u64,
    digest: String,
}

pub(crate) const TEST_TAG: &str = "test-latest";
pub(crate) const TEST_ASSET_NAME: &str = "UULite-test-Setup.exe";

pub(crate) fn normalize_channel(raw: &str) -> &'static str {
    if raw.trim().eq_ignore_ascii_case("main") || raw.trim().eq_ignore_ascii_case("stable") {
        "main"
    } else {
        "test"
    }
}

pub(crate) fn parse_build_tag(body: &str) -> Option<String> {
    for line in body.lines() {
        if let Some(rest) = line.trim().strip_prefix("build=") {
            let tag = rest.trim();
            if tag.len() == 13
                && tag.as_bytes()[8] == b'-'
                && tag.bytes().enumerate().all(|(i, b)| i == 8 || b.is_ascii_digit())
            {
                return Some(tag.to_string());
            }
        }
    }
    None
}

fn validate_asset(data: &Value, tag: &str, name: &str) -> Option<Asset> {
    let url = format!("https://github.com/{DEFAULT_UPDATE_REPO}/releases/download/{tag}/{name}");
    let a = data["assets"].as_array()?.iter().find(|a| a["name"] == name)?;
    let bytes = a["size"].as_u64()?;
    let digest = a["digest"].as_str()?.strip_prefix("sha256:")?;
    if a["state"] != "uploaded" || a["browser_download_url"] != url
        || !(1..=256 * 1024 * 1024).contains(&bytes)
        || digest.len() != 64 || !digest.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    Some(Asset { name: name.to_string(), url, bytes, digest: digest.to_ascii_lowercase() })
}

fn installer(data: &Value, requested: &str, current: &str) -> Option<Asset> {
    let version = requested.strip_prefix('v')?;
    let parts = version.split('.').collect::<Vec<_>>();
    if parts.len() != 3 || parts.iter().any(|n| n.parse::<u32>().ok().map(|x| x.to_string()).as_deref() != Some(*n))
        || !compare_semver(current, version) || data["tag_name"].as_str()? != requested
        || data["draft"].as_bool()? || data["prerelease"].as_bool()? {
        return None;
    }
    let name = format!("UULite-{requested}-Setup.exe");
    validate_asset(data, requested, &name)
}

fn test_installer(data: &Value, current_build: &str) -> Option<Asset> {
    if data["tag_name"].as_str()? != TEST_TAG
        || data["draft"].as_bool()?
        || !data["prerelease"].as_bool()?
    {
        return None;
    }
    let remote_build = parse_build_tag(data["body"].as_str().unwrap_or(""))?;
    if remote_build.as_str() <= current_build {
        return None;
    }
    validate_asset(data, TEST_TAG, TEST_ASSET_NAME)
}

pub(crate) fn available(data: &Value) -> bool {
    installer(data, data["tag_name"].as_str().unwrap_or(""), crate::APP_VERSION).is_some()
}

pub(crate) fn test_available(data: &Value) -> bool {
    test_installer(data, crate::APP_BUILD).is_some()
}

async fn download(asset: &Asset, out: &Path, progress: &impl Fn(u8)) -> Result<()> {
    let mut builder = reqwest::Client::builder()
        .https_only(true)
        .connect_timeout(Duration::from_secs(15))
        .timeout(Duration::from_secs(600))
        .user_agent(concat!("UULite/", env!("CARGO_PKG_VERSION")))
        .redirect(reqwest::redirect::Policy::custom(|r| {
            let url = r.url();
            if r.previous().len() < 5 && url.scheme() == "https" && url.port().is_none()
                && matches!(url.host_str(), Some("release-assets.githubusercontent.com" | "objects.githubusercontent.com")) {
                r.follow()
            } else {
                r.stop()
            }
        }));
    if let Some(proxy) = crate::service::read_windows_http_proxy().and_then(|p| reqwest::Proxy::all(p).ok()) {
        builder = builder.proxy(proxy);
    }
    let mut response = builder.build()?.get(&asset.url).send().await.context("无法连接安装包下载地址")?;
    ensure!(response.status() == reqwest::StatusCode::OK, "下载失败，HTTP {}", response.status());
    let mut file = tokio::fs::OpenOptions::new().write(true).create_new(true).open(out).await?;
    let mut hasher = Sha256::new();
    let mut received = 0;
    let mut percent = 0;
    while let Some(chunk) = response.chunk().await.context("下载中断，请重试")? {
        received += chunk.len() as u64;
        ensure!(received <= asset.bytes, "安装包大小异常");
        hasher.update(&chunk);
        file.write_all(&chunk).await?;
        let next = (received * 100 / asset.bytes) as u8;
        if next > percent {
            percent = next;
            progress(percent);
        }
    }
    file.flush().await?;
    ensure!(asset.matches(received, &hex::encode(hasher.finalize())), "安装包校验失败，已取消更新");
    Ok(())
}

impl Asset {
    fn matches(&self, size: u64, sha256: &str) -> bool {
        size == self.bytes && sha256 == self.digest
    }
}

#[cfg(windows)]
fn confirm_and_launch(path: &Path, label: &str, asset: &Asset, silent: bool) -> Result<bool> {
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::fs::OpenOptionsExt;
    use windows_sys::Win32::UI::Shell::ShellExecuteW;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        MessageBoxW, IDYES, MB_DEFBUTTON2, MB_ICONQUESTION, MB_SETFOREGROUND, MB_YESNO, SW_SHOWNORMAL,
    };
    let mode_hint = if silent { "将静默覆盖安装并保留现有配置。" } else { "现在打开安装程序？" };
    let prompt = format!("UU Lite {label} 已下载并通过 SHA-256 校验。\n\n{mode_hint}升级会中断正在进行的远控和文件传输，请先保存工作。\0");
    let wide = |s: &str| s.encode_utf16().collect::<Vec<_>>();
    let yes = unsafe {
        MessageBoxW(std::ptr::null_mut(), wide(&prompt).as_ptr(), wide("UU Lite · 软件更新\0").as_ptr(),
            MB_YESNO | MB_DEFBUTTON2 | MB_ICONQUESTION | MB_SETFOREGROUND)
    };
    if yes != IDYES { return Ok(false); }
    // Hold a read-only sharing lock from the final disk verification through launch.
    let mut file = std::fs::OpenOptions::new().read(true).share_mode(1).open(path)?;
    let mut hasher = Sha256::new();
    let size = std::io::copy(&mut file, &mut hasher)?;
    ensure!(asset.matches(size, &hex::encode(hasher.finalize())), "安装包已更改，更新已停止");
    let exe: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
    let params_wide = wide("/VERYSILENT /SUPPRESSMSGBOXES /NORESTART /SP- /MERGETASKS=\"!resetconfig\"\0");
    let params_ptr = if silent { params_wide.as_ptr() } else { std::ptr::null() };
    let result = unsafe {
        ShellExecuteW(std::ptr::null_mut(), wide("open\0").as_ptr(), exe.as_ptr(),
            params_ptr, std::ptr::null(), SW_SHOWNORMAL)
    };
    if result as isize <= 32 { bail!("安装未启动或已取消，请重试"); }
    Ok(true)
}

#[cfg(windows)]
fn spawn_silent_installer(path: &Path, log_path: &Path) -> Result<()> {
    use std::os::windows::process::CommandExt;
    const DETACHED_PROCESS: u32 = 0x0000_0008;
    const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
    const CREATE_BREAKAWAY_FROM_JOB: u32 = 0x0100_0000;
    let args = [
        "/VERYSILENT".to_string(),
        "/SUPPRESSMSGBOXES".to_string(),
        "/NORESTART".to_string(),
        "/SP-".to_string(),
        "/MERGETASKS=\"!resetconfig\"".to_string(),
        format!("/LOG=\"{}\"", log_path.display()),
    ];
    let mut cmd = std::process::Command::new(path);
    cmd.raw_arg(args.join(" "))
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP | CREATE_BREAKAWAY_FROM_JOB);
    if cmd.spawn().is_ok() {
        return Ok(());
    }
    let mut fallback = std::process::Command::new(path);
    fallback
        .raw_arg(args.join(" "))
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP);
    fallback.spawn().context("无法启动静默覆盖安装进程")?;
    Ok(())
}

/// Checks GitHub `test-latest` pre-release and, when a newer build is verified by SHA-256,
/// immediately spawns a detached silent overwrite installer (preserving config.json).
/// Returns `Ok(Some(build_tag))` when an installer was launched, `Ok(None)` otherwise.
pub(crate) async fn check_and_run_silent_test_update() -> Result<Option<String>> {
    let api = format!("https://api.github.com/repos/{DEFAULT_UPDATE_REPO}/releases/tags/{TEST_TAG}");
    let data = crate::service::fetch_github_release_json(&api, "UU-Lite-Test-AutoUpdater")
        .await
        .map_err(anyhow::Error::msg)?;
    let Some(remote_build) = parse_build_tag(data["body"].as_str().unwrap_or("")) else {
        return Ok(None);
    };
    let Some(asset) = test_installer(&data, crate::APP_BUILD) else {
        return Ok(None);
    };

    let state_dir = crate::service::default_config_path()
        .parent()
        .map(Path::to_path_buf)
        .or_else(|| std::env::var_os("LOCALAPPDATA").map(|b| PathBuf::from(b).join("UULite")))
        .unwrap_or_else(std::env::temp_dir);
    let marker = state_dir.join("last_auto_update_build.txt");
    if let Ok(prev) = std::fs::read_to_string(&marker) {
        if prev.trim() == remote_build {
            return Ok(None);
        }
    }

    let base = state_dir.join("updates");
    std::fs::create_dir_all(&base)?;
    let dir = base.join(format!("{:032x}", rand::random::<u128>()));
    std::fs::create_dir(&dir)?;
    let path = dir.join(&asset.name);
    let dl_res = download(&asset, &path, &|_| {}).await;
    if let Err(err) = dl_res {
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_dir(&dir);
        return Err(err);
    }

    // Re-verify on disk before executing silently.
    {
        let mut file = std::fs::File::open(&path)?;
        let mut hasher = Sha256::new();
        let size = std::io::copy(&mut file, &mut hasher)?;
        if !asset.matches(size, &hex::encode(hasher.finalize())) {
            let _ = std::fs::remove_file(&path);
            let _ = std::fs::remove_dir(&dir);
            bail!("自动更新安装包校验失败，已取消");
        }
    }

    let _ = std::fs::write(&marker, &remote_build);
    #[cfg(windows)]
    {
        let log_path = state_dir.join("auto-update.log");
        if let Err(err) = spawn_silent_installer(&path, &log_path) {
            let _ = std::fs::remove_file(&marker);
            let _ = std::fs::remove_file(&path);
            let _ = std::fs::remove_dir(&dir);
            return Err(err);
        }
        Ok(Some(remote_build))
    }
    #[cfg(not(windows))]
    {
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_dir(&dir);
        Ok(None)
    }
}

pub(crate) async fn run(tag: &str, channel: &str, progress: impl Fn(u8)) -> Result<bool> {
    let ch = normalize_channel(channel);
    let api = if ch == "test" {
        format!("https://api.github.com/repos/{DEFAULT_UPDATE_REPO}/releases/tags/{TEST_TAG}")
    } else {
        format!("https://api.github.com/repos/{DEFAULT_UPDATE_REPO}/releases/latest")
    };
    let data = crate::service::fetch_github_release_json(&api, "UU-Lite-Updater")
        .await.map_err(anyhow::Error::msg)?;
    let (asset, label, silent) = if ch == "test" {
        let build = parse_build_tag(data["body"].as_str().unwrap_or("")).unwrap_or_default();
        (test_installer(&data, crate::APP_BUILD).context("测试版更新信息已变更或缺少校验值，请重新检测")?,
         format!("测试版 ({build})"), true)
    } else {
        (installer(&data, tag, crate::APP_VERSION).context("更新信息已变更或缺少官方校验值，请重新检测")?,
         tag.to_string(), false)
    };
    let base = PathBuf::from(std::env::var_os("LOCALAPPDATA").context("无法定位本地应用目录")?)
        .join("UULite").join("Updates");
    std::fs::create_dir_all(&base)?;
    let dir = base.join(format!("{:032x}", rand::random::<u128>()));
    std::fs::create_dir(&dir)?;
    let path = dir.join(&asset.name);
    let result = download(&asset, &path, &progress).await.and_then(|_| {
        #[cfg(windows)]
        { confirm_and_launch(&path, &label, &asset, silent) }
        #[cfg(not(windows))]
        { bail!("仅 Windows 支持安装此更新") }
    });
    if !matches!(result, Ok(true)) {
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_dir(dir);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn only_a_matching_new_official_installer_can_run() {
        let tag = "v3.10.0";
        let digest = "a".repeat(64);
        let release = json!({"tag_name":tag,"draft":false,"prerelease":false,"assets":[{
            "name":"UULite-v3.10.0-Setup.exe","state":"uploaded","size":12,
            "browser_download_url":format!("https://github.com/{DEFAULT_UPDATE_REPO}/releases/download/{tag}/UULite-v3.10.0-Setup.exe"),
            "digest":format!("sha256:{digest}")
        }]});
        let a = installer(&release, tag, "3.9.30").unwrap();
        assert!(a.matches(12, &digest));
        assert!(!a.matches(11, &digest) && !a.matches(12, &"f".repeat(64)));
        assert!(installer(&release, tag, "3.10.0").is_none());
        assert!(installer(&release, "v3.9.31", "3.9.30").is_none());
        for (key, value) in [("digest", json!(null)), ("size", json!(0)), ("name", json!("Setup.exe")),
            ("browser_download_url",json!("https://example.org/Setup.exe"))] {
            let mut bad = release.clone();
            bad["assets"][0][key] = value;
            assert!(installer(&bad, tag, "3.9.30").is_none());
        }
    }

    #[test]
    fn test_channel_compares_build_tags_strictly() {
        let digest = "b".repeat(64);
        let release = json!({
            "tag_name": TEST_TAG,
            "draft": false,
            "prerelease": true,
            "body": "build=20261222-2100\ncommit=abcdef1",
            "assets": [{
                "name": TEST_ASSET_NAME,
                "state": "uploaded",
                "size": 100,
                "browser_download_url": format!("https://github.com/{DEFAULT_UPDATE_REPO}/releases/download/{TEST_TAG}/{TEST_ASSET_NAME}"),
                "digest": format!("sha256:{digest}")
            }]
        });
        assert!(test_installer(&release, "20261222-2000").is_some());
        assert!(test_installer(&release, "20261222-2100").is_none());
        assert!(test_installer(&release, "20261222-2200").is_none());
        assert_eq!(parse_build_tag("build=bad"), None);
        assert_eq!(parse_build_tag("note\nbuild=20261222-2100\n"), Some("20261222-2100".into()));
    }

    #[tokio::test]
    #[ignore = "downloads the public GitHub release without executing it"]
    async fn verify_public_download_only() {
        let api = format!("https://api.github.com/repos/{DEFAULT_UPDATE_REPO}/releases/latest");
        let data = crate::service::fetch_github_release_json(&api, "UU-Lite-Update-Test").await.unwrap();
        let asset = installer(&data, data["tag_name"].as_str().unwrap(), "0.0.0").unwrap();
        let temp = std::env::temp_dir().join(format!("uu-test-{:032x}.part", rand::random::<u128>()));
        let result = download(&asset, &temp, &|_| {}).await;
        let _ = std::fs::remove_file(temp);
        result.unwrap();
    }
}
