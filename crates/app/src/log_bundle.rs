//! Test-build bidirectional full log exchange over a dedicated low-priority QUIC bi-stream.
//! Negotiated via the `ULG1` datagram probe so older releases never see unexpected stream bytes
//! and `ControlMsg` wire layout stays unchanged.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{ensure, Context, Result};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tracing::{info, warn};

pub const CAP: &[u8; 4] = b"ULG1";
pub const PREFIX: [u8; 2] = [b'U', b'L'];
pub const SUFFIX: [u8; 2] = [b'G', b'1'];

const MAX_HEADER_BYTES: usize = 64 * 1024;
const MAX_FILES: usize = 16;
const MAX_FILE_BYTES: u64 = 12 * 1024 * 1024;
const MAX_DIAG_JSON_BYTES: u64 = 1024 * 1024;
const MAX_TOTAL_BYTES: u64 = 32 * 1024 * 1024;
const IO_TIMEOUT: Duration = Duration::from_secs(30);
const ACK_BYTE: u8 = 0x01;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FileMeta {
    pub name: String,
    pub source_hint: String,
    pub original_bytes: u64,
    pub sent_bytes: u64,
    pub truncated: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BundleHeader {
    pub role: String,
    pub version: String,
    pub build: String,
    pub host_name: String,
    pub utc: String,
    pub os: String,
    pub files: Vec<FileMeta>,
}

#[derive(Debug, Clone)]
pub struct SavedBundle {
    pub dir: PathBuf,
    pub file_count: usize,
    pub total_bytes: u64,
    pub truncated_any: bool,
    pub peer_host: String,
}

struct LocalLogFile {
    meta: FileMeta,
    path: PathBuf,
}

fn utc_compact_now() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let days = (secs / 86_400) as i64;
    let rem = secs % 86_400;
    let hh = rem / 3600;
    let mm = (rem % 3600) / 60;
    let ss = rem % 60;
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    format!("{y:04}{m:02}{d:02}T{hh:02}{mm:02}{ss:02}Z")
}

fn local_computer_name() -> String {
    std::env::var("COMPUTERNAME")
        .or_else(|_| std::env::var("HOSTNAME"))
        .unwrap_or_else(|_| "unknown".into())
}

fn sanitize_segment(raw: &str) -> String {
    let cleaned: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_') {
                c
            } else {
                '_'
            }
        })
        .take(40)
        .collect();
    let trimmed = cleaned.trim_matches('_');
    if trimmed.is_empty() {
        "peer".into()
    } else {
        trimmed.into()
    }
}

fn local_data_base() -> PathBuf {
    std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir)
        .join("UULite")
}

fn collect_local_files() -> Vec<LocalLogFile> {
    let mut candidates: Vec<(String, PathBuf, u64)> = Vec::new();

    let cfg_dir = crate::service::default_config_path()
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."));
    candidates.push(("programdata-uulite.log".into(), cfg_dir.join("uulite.log"), MAX_FILE_BYTES));
    candidates.push((
        "programdata-uulite.log.old".into(),
        cfg_dir.join("uulite.log.old"),
        MAX_FILE_BYTES,
    ));

    let local_base = local_data_base();
    candidates.push((
        "localappdata-uulite-client.log".into(),
        local_base.join("uulite-client.log"),
        MAX_FILE_BYTES,
    ));
    candidates.push((
        "localappdata-uulite-client.log.old".into(),
        local_base.join("uulite-client.log.old"),
        MAX_FILE_BYTES,
    ));

    // Include up to 3 most recent local session telemetry JSON files if present.
    let diag_dir = local_base.join("diagnostics");
    if let Ok(entries) = std::fs::read_dir(&diag_dir) {
        let mut jsons: Vec<(SystemTime, PathBuf)> = entries
            .filter_map(Result::ok)
            .filter_map(|e| {
                let path = e.path();
                if path.extension().and_then(|s| s.to_str()) != Some("json") {
                    return None;
                }
                let meta = e.metadata().ok()?;
                if !meta.is_file() {
                    return None;
                }
                let mtime = meta.modified().unwrap_or(UNIX_EPOCH);
                Some((mtime, path))
            })
            .collect();
        jsons.sort_by(|a, b| b.0.cmp(&a.0));
        for (_, path) in jsons.into_iter().take(3) {
            if let Some(fname) = path.file_name().and_then(|s| s.to_str()) {
                candidates.push((format!("diag-{fname}"), path, MAX_DIAG_JSON_BYTES));
            }
        }
    }

    let mut seen_paths = HashSet::<String>::new();
    let mut out = Vec::new();
    let mut remaining = MAX_TOTAL_BYTES;

    for (name, path, per_file_cap) in candidates {
        if out.len() >= MAX_FILES || remaining == 0 {
            break;
        }
        let Ok(meta) = std::fs::metadata(&path) else {
            continue;
        };
        if !meta.is_file() || meta.len() == 0 {
            continue;
        }
        let dedup_key = std::fs::canonicalize(&path)
            .unwrap_or_else(|_| path.clone())
            .to_string_lossy()
            .to_ascii_lowercase();
        if !seen_paths.insert(dedup_key) {
            continue;
        }
        let safe_name = if crate::transfer::valid_name(&name) {
            name
        } else {
            continue;
        };
        let original_bytes = meta.len();
        let cap = per_file_cap.min(remaining);
        let sent_bytes = original_bytes.min(cap);
        let truncated = sent_bytes < original_bytes;
        remaining = remaining.saturating_sub(sent_bytes);
        out.push(LocalLogFile {
            meta: FileMeta {
                name: safe_name,
                source_hint: path.to_string_lossy().into_owned(),
                original_bytes,
                sent_bytes,
                truncated,
            },
            path,
        });
    }
    out
}

fn read_file_tail_sync(path: &Path, _original_bytes: u64, sent_bytes: u64) -> Result<Vec<u8>> {
    use std::io::{Read, Seek, SeekFrom};
    let mut file = std::fs::File::open(path)?;
    let len = file.metadata()?.len();
    let start = len.saturating_sub(sent_bytes);
    if start > 0 {
        file.seek(SeekFrom::Start(start))?;
    }
    let to_read = len.saturating_sub(start).min(sent_bytes);
    let mut buf = Vec::with_capacity(to_read as usize);
    file.take(to_read).read_to_end(&mut buf)?;
    // If file shrank slightly between metadata() and read, pad/report handled by exact length.
    Ok(buf)
}

async fn send_bundle(tx: &mut quinn::SendStream, role: &str) -> Result<(usize, u64)> {
    let local_files = tokio::task::spawn_blocking(collect_local_files)
        .await
        .context("collect local logs task failed")?;

    // Snapshot file contents up front so header byte counts match payload bytes even while logs grow.
    let role_owned = role.to_owned();
    let (header, payloads) = tokio::task::spawn_blocking(move || {
        let mut metas = Vec::with_capacity(local_files.len());
        let mut blobs = Vec::with_capacity(local_files.len());
        for entry in local_files {
            match read_file_tail_sync(&entry.path, entry.meta.original_bytes, entry.meta.sent_bytes)
            {
                Ok(bytes) => {
                    let sent = bytes.len() as u64;
                    let mut meta = entry.meta;
                    meta.truncated = meta.truncated || sent < meta.original_bytes;
                    meta.sent_bytes = sent;
                    metas.push(meta);
                    blobs.push(bytes);
                }
                Err(e) => {
                    warn!("log_bundle: failed to read {}: {e}", entry.path.display());
                }
            }
        }
        let header = BundleHeader {
            role: role_owned,
            version: crate::APP_VERSION.into(),
            build: crate::APP_BUILD.into(),
            host_name: local_computer_name(),
            utc: utc_compact_now(),
            os: std::env::consts::OS.into(),
            files: metas,
        };
        (header, blobs)
    })
    .await
    .context("read local logs task failed")?;

    let header_json = serde_json::to_vec(&header)?;
    ensure!(header_json.len() <= MAX_HEADER_BYTES, "log bundle header too large");

    let mut total_bytes = 0u64;
    tokio::time::timeout(IO_TIMEOUT, async {
        tx.write_u32_le(header_json.len() as u32).await?;
        tx.write_all(&header_json).await?;
        for blob in &payloads {
            tx.write_all(blob).await?;
            total_bytes += blob.len() as u64;
        }
        Ok::<(), anyhow::Error>(())
    })
    .await
    .context("log bundle send timeout")??;

    Ok((payloads.len(), total_bytes))
}

fn choose_receive_dir(local_role: &str, session_id: Option<u64>, peer_host: &str) -> Result<PathBuf> {
    let ts = utc_compact_now();
    let safe_peer = sanitize_segment(peer_host);
    let folder = match session_id {
        Some(sid) => format!("{ts}-sid{sid}-from-{safe_peer}"),
        None => format!("{ts}-from-{safe_peer}"),
    };

    let primary_base = if local_role == "host" {
        crate::service::default_config_path()
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(local_data_base)
    } else {
        local_data_base()
    };
    let primary = primary_base.join("peer-logs").join(&folder);
    if std::fs::create_dir_all(&primary).is_ok() {
        return Ok(primary);
    }

    let fallback = local_data_base().join("peer-logs").join(&folder);
    std::fs::create_dir_all(&fallback)?;
    Ok(fallback)
}

async fn recv_bundle(
    rx: &mut quinn::RecvStream,
    local_role: &str,
    session_id: Option<u64>,
) -> Result<SavedBundle> {
    let header: BundleHeader = tokio::time::timeout(IO_TIMEOUT, async {
        let len = rx.read_u32_le().await? as usize;
        ensure!((1..=MAX_HEADER_BYTES).contains(&len), "invalid log bundle header size");
        let mut buf = vec![0u8; len];
        rx.read_exact(&mut buf).await?;
        Ok::<_, anyhow::Error>(serde_json::from_slice(&buf)?)
    })
    .await
    .context("log bundle header receive timeout")??;

    ensure!(header.files.len() <= MAX_FILES, "too many log files in bundle");
    let total_expected: u64 = header.files.iter().try_fold(0u64, |acc, f| {
        ensure!(crate::transfer::valid_name(&f.name), "invalid log filename");
        ensure!(f.sent_bytes <= MAX_FILE_BYTES, "log file exceeds limit");
        acc.checked_add(f.sent_bytes)
            .filter(|&sum| sum <= MAX_TOTAL_BYTES)
            .ok_or_else(|| anyhow::anyhow!("log bundle exceeds total limit"))
    })?;

    let dir = choose_receive_dir(local_role, session_id, &header.host_name)?;
    let mut blobs = Vec::with_capacity(header.files.len());
    for meta in &header.files {
        let size = meta.sent_bytes as usize;
        let mut data = vec![0u8; size];
        tokio::time::timeout(IO_TIMEOUT, rx.read_exact(&mut data))
            .await
            .context("log bundle payload receive timeout")??;
        blobs.push((meta.name.clone(), data));
    }

    let dir_write = dir.clone();
    let header_write = header.clone();
    tokio::task::spawn_blocking(move || -> Result<()> {
        for (name, data) in blobs {
            std::fs::write(dir_write.join(name), &data)?;
        }
        let info_json = serde_json::to_vec_pretty(&header_write)?;
        std::fs::write(dir_write.join("bundle-info.json"), info_json)?;
        Ok(())
    })
    .await
    .context("save peer log bundle task failed")??;

    Ok(SavedBundle {
        dir,
        file_count: header.files.len(),
        total_bytes: total_expected,
        truncated_any: header.files.iter().any(|f| f.truncated),
        peer_host: header.host_name,
    })
}

/// Host handler called after the `ULG1` 4-byte stream header has already been consumed.
pub async fn serve_host(
    mut tx: quinn::SendStream,
    mut rx: quinn::RecvStream,
    session_id: u64,
) -> Result<SavedBundle> {
    let _ = tx.set_priority(-20);
    let saved = recv_bundle(&mut rx, "host", Some(session_id)).await?;
    info!(
        "session {} received full peer log bundle from '{}' -> {} (files={}, bytes={}, truncated={})",
        session_id,
        saved.peer_host,
        saved.dir.display(),
        saved.file_count,
        saved.total_bytes,
        saved.truncated_any
    );
    let (sent_files, sent_bytes) = send_bundle(&mut tx, "host").await?;
    info!(
        "session {} sent full host log bundle (files={}, bytes={})",
        session_id, sent_files, sent_bytes
    );
    let mut ack = [0u8; 1];
    let _ = tokio::time::timeout(Duration::from_secs(10), rx.read_exact(&mut ack)).await;
    let _ = tx.finish();
    Ok(saved)
}

/// Viewer exchange executed once per session after host echoes the `ULG1` capability datagram.
pub async fn exchange_viewer(conn: &quinn::Connection) -> Result<SavedBundle> {
    let (mut tx, mut rx) = conn.open_bi().await?;
    let _ = tx.set_priority(-20);
    tx.write_all(CAP).await?;
    let (sent_files, sent_bytes) = send_bundle(&mut tx, "viewer").await?;
    info!(
        "viewer: sent full client log bundle to host (files={}, bytes={})",
        sent_files, sent_bytes
    );
    let saved = recv_bundle(&mut rx, "viewer", None).await?;
    let _ = tx.write_all(&[ACK_BYTE]).await;
    let _ = tx.finish();
    info!(
        "viewer: received full host log bundle from '{}' -> {} (files={}, bytes={}, truncated={})",
        saved.peer_host,
        saved.dir.display(),
        saved.file_count,
        saved.total_bytes,
        saved.truncated_any
    );
    if !matches!(rx.read_to_end(16).await, Ok(_)) {
        // Peer may close immediately after sending; saved files are already flushed.
    }
    Ok(saved)
}

/// Current total size of local log files, used to avoid re-uploading identical logs.
pub fn local_log_size_sum() -> u64 {
    collect_local_files()
        .into_iter()
        .map(|f| f.meta.original_bytes)
        .sum()
}

fn build_bundle_snapshot(role: &str) -> Result<(BundleHeader, Vec<Vec<u8>>)> {
    let local_files = collect_local_files();
    let mut metas = Vec::with_capacity(local_files.len());
    let mut blobs = Vec::with_capacity(local_files.len());
    for entry in local_files {
        match read_file_tail_sync(&entry.path, entry.meta.original_bytes, entry.meta.sent_bytes) {
            Ok(bytes) => {
                let sent = bytes.len() as u64;
                let mut meta = entry.meta;
                meta.truncated = meta.truncated || sent < meta.original_bytes;
                meta.sent_bytes = sent;
                metas.push(meta);
                blobs.push(bytes);
            }
            Err(e) => {
                warn!("log_bundle: failed to read {}: {e}", entry.path.display());
            }
        }
    }
    let header = BundleHeader {
        role: role.to_owned(),
        version: crate::APP_VERSION.into(),
        build: crate::APP_BUILD.into(),
        host_name: local_computer_name(),
        utc: utc_compact_now(),
        os: std::env::consts::OS.into(),
        files: metas,
    };
    Ok((header, blobs))
}

/// Upload full local logs to the configured `uu-relay-server` when the server opts in
/// via `--allow-debug-logs` / `UU_ALLOW_DEBUG_LOGS=1` (`/health` reports `debug_logs: true`).
/// Returns `Ok(Some(bytes_sent))` on upload, `Ok(None)` when disabled or empty.
pub async fn upload_to_server(
    http: &reqwest::Client,
    base_url: &str,
    device_id: &str,
    device_secret: &str,
    role: &str,
) -> Result<Option<u64>> {
    let base = base_url.trim().trim_end_matches('/');
    if base.is_empty() || device_id.is_empty() || device_secret.is_empty() {
        return Ok(None);
    }

    // Check /health first so legacy servers or disabled configs incur zero upload traffic.
    let health = http
        .get(format!("{base}/health"))
        .timeout(Duration::from_secs(6))
        .send()
        .await?;
    if !health.status().is_success() {
        return Ok(None);
    }
    let health_json: serde_json::Value = health.json().await.unwrap_or_default();
    if health_json.get("debug_logs").and_then(|v| v.as_bool()) != Some(true) {
        return Ok(None);
    }

    let role_owned = role.to_owned();
    let encoded = tokio::task::spawn_blocking(move || -> Result<Option<(usize, u64, Vec<u8>)>> {
        let (header, blobs) = build_bundle_snapshot(&role_owned)?;
        if blobs.is_empty() {
            return Ok(None);
        }
        let header_json = serde_json::to_vec(&header)?;
        ensure!(header_json.len() <= MAX_HEADER_BYTES, "log bundle header too large");
        let payload_bytes: u64 = blobs.iter().map(|b| b.len() as u64).sum();
        let mut buf = Vec::with_capacity(4 + header_json.len() + payload_bytes as usize);
        buf.extend_from_slice(&(header_json.len() as u32).to_le_bytes());
        buf.extend_from_slice(&header_json);
        for b in blobs {
            buf.extend_from_slice(&b);
        }
        Ok(Some((header.files.len(), payload_bytes, buf)))
    })
    .await
    .context("encode log bundle task failed")??;

    let Some((file_count, payload_bytes, body)) = encoded else {
        return Ok(None);
    };

    let resp = http
        .post(format!("{base}/api/debug-logs"))
        .header("X-Device", device_id)
        .header("X-Device-Secret", device_secret)
        .header("Content-Type", "application/octet-stream")
        .timeout(Duration::from_secs(45))
        .body(body)
        .send()
        .await?;
    if !resp.status().is_success() {
        warn!("log_bundle: server upload rejected with HTTP {}", resp.status());
        return Ok(None);
    }
    info!(
        "log_bundle: uploaded full logs to server (files={}, bytes={})",
        file_count, payload_bytes
    );
    Ok(Some(payload_bytes))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn magic_prefix_never_collides_with_transfer_header_length() {
        let be_len = u16::from_be_bytes(PREFIX) as usize;
        assert!(be_len > 8192);
        assert_eq!(&[PREFIX[0], PREFIX[1], SUFFIX[0], SUFFIX[1]], CAP);
    }

    #[test]
    fn sanitize_segment_drops_path_chars() {
        assert_eq!(sanitize_segment("PC/1:..\\test"), "PC_1____test");
        assert_eq!(sanitize_segment("..."), "peer");
        assert_eq!(sanitize_segment("SK-Box_01"), "SK-Box_01");
    }

    #[test]
    fn read_file_tail_truncates_from_front() {
        let p = std::env::temp_dir().join(format!("uulite-log-tail-{}.log", std::process::id()));
        std::fs::write(&p, b"0123456789ABCDEF").unwrap();
        let tail = read_file_tail_sync(&p, 16, 6).unwrap();
        let _ = std::fs::remove_file(&p);
        assert_eq!(tail, b"ABCDEF");
    }
}
