//! Negotiated desktop file transfer. Each transfer has its own low-priority
//! bidirectional QUIC stream; control and video streams never carry its payload.
use anyhow::{bail, ensure, Result};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};
use tokio::fs::{self, File};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncSeekExt, AsyncWrite, AsyncWriteExt};

pub const CAP: &[u8; 4] = b"UFX1";
pub const DROP_CAP: &[u8; 4] = b"UFX2";
pub const RESERVED: &str = ".uulite-part-";
const BLOCK: usize = 256 * 1024;
const IDLE: Duration = Duration::from_secs(45);
static SERIAL: AtomicU64 = AtomicU64::new(0);

#[derive(Debug)]
pub enum Job {
    Upload(PathBuf),
    Drop(PathBuf, [f32; 2]),
    Download(String),
}

#[derive(Serialize, Deserialize)]
pub enum Request {
    Upload,
    Drop([f32; 2]),
    Download(String),
}

#[derive(Serialize, Deserialize)]
struct Offer {
    name: String,
    size: u64,
}

pub fn read_legacy(path: &Path) -> Result<Vec<u8>> {
    use std::io::Read;
    let file = std::fs::File::open(path)?;
    let meta = file.metadata()?;
    ensure!(meta.is_file(), "请选择普通文件");
    let max = uu_proto::MAX_FILE_TRANSFER_BYTES;
    ensure!(meta.len() <= max, "旧版对端单文件限 {} MiB，请升级两端", max / 1_048_576);
    let mut data = Vec::with_capacity(meta.len() as usize);
    file.take(max + 1).read_to_end(&mut data)?;
    ensure!(data.len() as u64 <= max, "文件大小已超限");
    Ok(data)
}

pub fn save_legacy(dir: &Path, name: &str, data: &[u8]) -> Result<PathBuf> {
    use std::io::Write;
    ensure!(valid_name(name), "无效的文件名");
    std::fs::create_dir_all(dir)?;
    Ok(uu_media::file_save::write_unique(dir, name, |file| file.write_all(data))?)
}

pub fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && !name.to_ascii_lowercase().starts_with(RESERVED)
        && !name.ends_with([' ', '.'])
        && !name.contains(['/', '\\', ':', '<', '>', '?', '*', '"', '|'])
        && !name.chars().any(char::is_control)
        && !crate::host::is_windows_reserved_name(name)
}

async fn header<W: AsyncWrite + Unpin, T: Serialize>(tx: &mut W, value: &T) -> Result<()> {
    let data = serde_json::to_vec(value)?;
    ensure!(data.len() <= 8192, "文件名或路径过长");
    tx.write_u16(data.len() as u16).await?;
    tx.write_all(&data).await?;
    Ok(())
}

async fn read_header_with_prefix<R: AsyncRead + Unpin, T: serde::de::DeserializeOwned>(
    rx: &mut R,
    prefix: [u8; 2],
) -> Result<T> {
    tokio::time::timeout(IDLE, async {
        let len = u16::from_be_bytes(prefix) as usize;
        ensure!((1..=8192).contains(&len), "无效的文件信息");
        let mut data = vec![0; len];
        rx.read_exact(&mut data).await?;
        Ok(serde_json::from_slice(&data)?)
    }).await?
}

async fn read_header<R: AsyncRead + Unpin, T: serde::de::DeserializeOwned>(rx: &mut R) -> Result<T> {
    let mut prefix = [0u8; 2];
    tokio::time::timeout(IDLE, rx.read_exact(&mut prefix)).await??;
    read_header_with_prefix(rx, prefix).await
}

// Never open an old partial for writing. A resumed transfer copies the verified
// prefix into a newly created file in the same directory as its destination.
struct Pending {
    path: PathBuf,
    resume: PathBuf,
    keep: bool,
}

impl Drop for Pending {
    fn drop(&mut self) {
        if self.keep {
            if std::fs::rename(&self.path, &self.resume).is_ok() {
                return;
            }
        }
        let _ = std::fs::remove_file(&self.path);
    }
}

async fn prefix(
    src: &mut File, mut dst: Option<&mut File>, mut remaining: u64, buf: &mut [u8],
) -> Result<Sha256> {
    let mut hash = Sha256::new();
    while remaining > 0 {
        let n = remaining.min(buf.len() as u64) as usize;
        src.read_exact(&mut buf[..n]).await?;
        hash.update(&buf[..n]);
        if let Some(ref mut out) = dst {
            out.write_all(&buf[..n]).await?;
        }
        remaining -= n as u64;
    }
    Ok(hash)
}

async fn send_file<R: AsyncRead + Unpin, W: AsyncWrite + Unpin>(
    path: &Path, rx: &mut R, tx: &mut W, conn: Option<&quinn::Connection>, notify: &mut impl FnMut(u64, u64),
) -> Result<()> {
    let mut src = File::open(path).await?;
    let meta = src.metadata().await?;
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or_default();
    ensure!(meta.is_file() && valid_name(name), "请选择有效的普通文件");
    let size = meta.len();
    header(tx, &Offer { name: name.to_string(), size }).await?;
    let (offset, expected): (u64, [u8; 32]) = read_header(rx).await?;
    ensure!(offset <= size, "无效的续传位置");
    let mut buf = vec![0; BLOCK];
    let mut hash = prefix(&mut src, None, offset, &mut buf).await?;
    let mut done = if hash.clone().finalize()[..] == expected {
        offset
    } else {
        src.rewind().await?;
        hash = Sha256::new();
        0
    };
    tx.write_u64(done).await?;
    let mut pacer = conn.map(Pacer::new);
    notify(done, size);
    while done < size {
        let n = (size - done).min(BLOCK as u64) as usize;
        src.read_exact(&mut buf[..n]).await?;
        hash.update(&buf[..n]);
        if let (Some(pacer), Some(conn)) = (&mut pacer, conn) {
            for part in buf[..n].chunks(64 * 1024) {
                pacer.before_write(conn, part.len()).await;
                tokio::time::timeout(IDLE, tx.write_all(part)).await??;
            }
        } else {
            tokio::time::timeout(IDLE, tx.write_all(&buf[..n])).await??;
        }
        done += n as u64;
        notify(done, size);
    }
    ensure!(src.metadata().await?.len() == size, "文件大小已变化，请重试");
    tx.write_all(&hash.finalize()).await?;
    ensure!(tokio::time::timeout(IDLE, rx.read_u8()).await?? == 1, "接收方未确认保存");
    Ok(())
}

async fn receive_file<R: AsyncRead + Unpin, W: AsyncWrite + Unpin>(
    dir: &Path, rx: &mut R, tx: &mut W, permitted: &AtomicBool, notify: &mut impl FnMut(u64, u64),
) -> Result<PathBuf> {
    let Offer { name, size } = read_header(rx).await?;
    ensure!(valid_name(&name) && permitted.load(Ordering::Acquire), "拒绝保存文件");
    fs::create_dir_all(dir).await?;
    let key = hex::encode(Sha256::digest(format!("{size}:{name}").as_bytes()));
    let resume = dir.join(format!("{RESERVED}{key}"));
    let path = dir.join(format!("{RESERVED}{}-{}.tmp", std::process::id(), SERIAL.fetch_add(1, Ordering::Relaxed)));
    let created = fs::OpenOptions::new().write(true).create_new(true).open(&path).await?;
    let mut pending = Pending { path, resume, keep: false };
    let mut out = created;
    let mut buf = vec![0; BLOCK];
    let mut hash = Sha256::new();
    let mut offset = 0;
    if let Ok(meta) = fs::symlink_metadata(&pending.resume).await {
        ensure!(meta.is_file() && !meta.is_symlink(), "无效的续传文件");
        if meta.len() <= size {
            let mut previous = File::open(&pending.resume).await?;
            offset = meta.len();
            hash = prefix(&mut previous, Some(&mut out), offset, &mut buf).await?;
        }
    }
    let digest: [u8; 32] = hash.clone().finalize().into();
    header(tx, &(offset, digest)).await?;
    let mut done = tokio::time::timeout(IDLE, rx.read_u64()).await??;
    ensure!(done == 0 || done == offset, "续传位置不匹配");
    if done != offset {
        out.set_len(0).await?;
        out.rewind().await?;
        hash = Sha256::new();
    }
    pending.keep = true;
    notify(done, size);
    while done < size {
        let n = (size - done).min(BLOCK as u64) as usize;
        tokio::time::timeout(IDLE, rx.read_exact(&mut buf[..n])).await??;
        ensure!(permitted.load(Ordering::Acquire), "控制权限已变更");
        out.write_all(&buf[..n]).await?;
        hash.update(&buf[..n]);
        done += n as u64;
        notify(done, size);
    }
    let mut expected = [0; 32];
    tokio::time::timeout(IDLE, rx.read_exact(&mut expected)).await??;
    if hash.finalize()[..] != expected {
        pending.keep = false;
        bail!("文件校验失败");
    }
    out.sync_all().await?;
    drop(out);
    ensure!(permitted.load(Ordering::Acquire), "控制权限已变更");
    let dir = dir.to_path_buf();
    let (pending, dest) = tokio::task::spawn_blocking(move || -> Result<_> {
        let dest = uu_media::file_save::publish_unique(&pending.path, &dir, &name)?;
        pending.keep = false;
        Ok((pending, dest))
    }).await??;
    let _ = fs::remove_file(&pending.resume).await;
    tx.write_u8(1).await?;
    Ok(dest)
}

// Pace low-priority data independently of input/video. Do not accumulate
// burst credit during disk or transport backpressure. QUIC still controls cwnd.
struct Pacer {
    next: tokio::time::Instant,
    sampled: Instant,
    base_ms: u64,
    loss: u64,
    sent: u64,
    rate: u64,
}

fn next_rate(rate: u64, base_ms: u64, ms: u64, lost: u64, sent: u64) -> u64 {
    let congested = ms > base_ms + (base_ms / 4).max(8)
        || (lost >= 3 && lost.saturating_mul(100) >= sent.max(1));
    if congested {
        return if rate == 0 { 2_500_000 } else { (rate * 7 / 10).max(256_000) };
    }
    if lost == 0 && ms <= base_ms + (base_ms / 8).max(4) {
        if ms < 15 && (rate == 0 || rate >= 10_000_000) { return 0; }
        return (rate.max(2_000_000) * 5 / 4).min(64_000_000);
    }
    rate
}

impl Pacer {
    fn new(conn: &quinn::Connection) -> Self {
        let stats = conn.stats().path;
        let base_ms = conn.rtt().as_millis() as u64;
        Self { next: tokio::time::Instant::now(), sampled: Instant::now(), base_ms,
            loss: stats.lost_packets, sent: stats.sent_packets,
            rate: if base_ms < 15 { 0 } else { 2_500_000 } }
    }

    async fn before_write(&mut self, conn: &quinn::Connection, len: usize) {
        if self.sampled.elapsed() >= Duration::from_millis(400) {
            let stats = conn.stats().path;
            let ms = conn.rtt().as_millis() as u64;
            self.base_ms = self.base_ms.min(ms);
            self.rate = next_rate(self.rate, self.base_ms, ms,
                stats.lost_packets.saturating_sub(self.loss), stats.sent_packets.saturating_sub(self.sent));
            self.loss = stats.lost_packets;
            self.sent = stats.sent_packets;
            self.sampled = Instant::now();
        }
        if self.rate != 0 {
            let now = tokio::time::Instant::now();
            if self.next > now { tokio::time::sleep_until(self.next).await; }
            self.next = self.next.max(now) + Duration::from_micros(len as u64 * 1_000_000 / self.rate);
        }
    }
}

#[test]
fn pace_rises_only_with_headroom_and_yields_to_congestion() {
    assert_eq!(next_rate(0, 1, 2, 0, 600), 0);
    assert!(next_rate(2_500_000, 35, 36, 0, 600) > 2_500_000);
    assert!(next_rate(2_500_000, 35, 56, 0, 600) < 2_500_000);
    assert!(next_rate(2_500_000, 35, 35, 10, 600) < 2_500_000);
}


// A dropped Quinn SendStream normally finishes and sends its buffered data.
// A stopped job instead resets the outgoing half and stops the incoming half.
struct ClientStream {
    tx: quinn::SendStream,
    rx: quinn::RecvStream,
    finished: bool,
}

impl Drop for ClientStream {
    fn drop(&mut self) {
        if !self.finished {
            let canceled = quinn::VarInt::from_u32(1);
            let _ = self.tx.reset(canceled);
            let _ = self.rx.stop(canceled);
        }
    }
}

pub async fn client(
    conn: &quinn::Connection, job: &Job, downloads: &Path, mut status: impl FnMut(String),
) -> Result<Option<PathBuf>> {
    let (tx, rx) = conn.open_bi().await?;
    let mut stream = ClientStream { tx, rx, finished: false };
    stream.tx.set_priority(-10)?;
    let mut last = Instant::now();
    let mut previous = None;
    let action = if !matches!(job, Job::Download(_)) { "上传" } else { "下载" };
    let mut progress = |done: u64, total: u64| {
        // The first progress sample can include a verified resume prefix.
        let Some(start) = previous else {
            previous = Some(done);
            last = Instant::now();
            return;
        };
        let elapsed = last.elapsed();
        if elapsed >= Duration::from_millis(750) && total > 0 {
            let speed = done.saturating_sub(start) as f64 / 1_048_576.0 / elapsed.as_secs_f64();
            status(format!("{action}中 {:.1}% · {:.1} MiB · {speed:.1} MiB/s",
                100.0 * done as f64 / total as f64, done as f64 / 1_048_576.0));
            previous = Some(done);
            last = Instant::now();
        }
    };
    let saved = match job {
        Job::Upload(path) | Job::Drop(path, _) => {
            let request = match job {
                Job::Drop(_, point) => Request::Drop(*point),
                _ => Request::Upload,
            };
            header(&mut stream.tx, &request).await?;
            send_file(path, &mut stream.rx, &mut stream.tx, Some(conn), &mut progress).await?;
            None
        }
        Job::Download(rel) => {
            header(&mut stream.tx, &Request::Download(rel.clone())).await?;
            Some(receive_file(downloads, &mut stream.rx, &mut stream.tx, &AtomicBool::new(true), &mut progress).await?)
        }
    };
    stream.tx.finish()?;
    stream.finished = true;
    Ok(saved)
}

pub async fn serve_with_prefix(
    mut tx: quinn::SendStream, mut rx: quinn::RecvStream, prefix: [u8; 2], root: &Path,
    controller: &AtomicBool, conn: &quinn::Connection, prepare: impl FnOnce([f32; 2]),
) -> Result<Option<(PathBuf, bool)>> {
    tx.set_priority(-10)?;
    let saved = match read_header_with_prefix(&mut rx, prefix).await? {
        req @ (Request::Upload | Request::Drop(_)) => {
            ensure!(controller.load(Ordering::Acquire), "观看模式不可上传");
            let drop_at = if let Request::Drop(point) = req {
                ensure!(point.iter().all(|v| (0.0..=1.0).contains(v)), "无效拖放位置");
                prepare(point);
                true
            } else { false };
            Some((receive_file(root, &mut rx, &mut tx, controller, &mut |_, _| {}).await?, drop_at))
        }
        Request::Download(rel) => {
            let path = crate::host::resolve_within_shared(root, &rel)
                .ok_or_else(|| anyhow::anyhow!("文件不在共享目录内"))?;
            send_file(&path, &mut rx, &mut tx, Some(conn), &mut |_, _| {}).await?;
            None
        }
    };
    tx.finish()?;
    Ok(saved)
}

#[cfg(test)]
pub async fn serve(
    tx: quinn::SendStream, mut rx: quinn::RecvStream, root: &Path,
    controller: &AtomicBool, conn: &quinn::Connection, prepare: impl FnOnce([f32; 2]),
) -> Result<Option<(PathBuf, bool)>> {
    let mut prefix = [0u8; 2];
    tokio::time::timeout(IDLE, rx.read_exact(&mut prefix)).await??;
    serve_with_prefix(tx, rx, prefix, root, controller, conn, prepare).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filenames_must_be_regular_leaf_names() {
        for bad in ["", "a/b", "../x", r"..\escape", "NUL.txt", "a:b", ".uulite-part-x", "a."] {
            assert!(!valid_name(bad), "{bad}");
        }
        assert!(valid_name("项目文件 1.zip"));
    }

    #[tokio::test]
    async fn streaming_resume_and_changed_source() {
        let root = std::env::temp_dir().join(format!("uufile-{}-{:?}", std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()));
        let dst = root.join("out");
        fs::create_dir_all(&dst).await.unwrap();
        let src = root.join("demo.bin");
        for (size, valid_prefix) in [(0, true), (BLOCK * 3 + 7, true), (BLOCK * 3 + 7, false)] {
            let content = vec![23u8; size];
            fs::write(&src, &content).await.unwrap();
            let id = hex::encode(Sha256::digest(format!("{size}:demo.bin").as_bytes()));
            if size > 0 {
                fs::write(dst.join(format!("{RESERVED}{id}")),
                    vec![if valid_prefix {23u8} else {9}; BLOCK]).await.unwrap();
            }
            let (a, b) = tokio::io::duplex(8192);
            let (mut ar, mut aw) = tokio::io::split(a);
            let (mut br, mut bw) = tokio::io::split(b);
            let allowed = AtomicBool::new(true);
            let mut first = None;
            let mut report = |n, _| { first.get_or_insert(n); };
            let mut quiet = |_, _| {};
            let (sent, saved) = tokio::join!(
                send_file(&src, &mut ar, &mut aw, None, &mut report),
                receive_file(&dst, &mut br, &mut bw, &allowed, &mut quiet)
            );
            sent.unwrap();
            assert_eq!(first, Some(if size > 0 && valid_prefix { BLOCK as u64 } else { 0 }));
            assert_eq!(fs::read(saved.unwrap()).await.unwrap(), content);
        }
        fs::remove_dir_all(root).await.unwrap();
    }

    #[tokio::test]
    async fn interrupted_transfer_never_publishes_partial_data() -> Result<()> {
        let dir = std::env::temp_dir().join(format!("uu-cancel-{}-{}",
            std::process::id(), std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)?.as_nanos()));
        fs::create_dir_all(&dir).await?;
        let dest = dir.join("existing.bin");
        fs::write(&dest, b"previous contents").await?;
        let (a, b) = tokio::io::duplex(4096);
        let (mut ar, mut aw) = tokio::io::split(a);
        let (mut br, mut bw) = tokio::io::split(b);
        let size = 2 * BLOCK as u64;
        let partial = async {
            header(&mut aw, &Offer { name: "existing.bin".into(), size }).await?;
            let _: (u64, [u8; 32]) = read_header(&mut ar).await?;
            aw.write_u64(0).await?;
            aw.write_all(&vec![33; BLOCK]).await?;
            aw.shutdown().await?;
            Ok::<_, anyhow::Error>(())
        };
        let allowed = AtomicBool::new(true);
        let mut quiet = |_, _| {};
        let (sent, received) = tokio::join!(partial, receive_file(&dir, &mut br, &mut bw, &allowed, &mut quiet));
        sent?;
        assert!(received.is_err());
        assert_eq!(fs::read(dest).await?, b"previous contents");
        let key = hex::encode(Sha256::digest(format!("{size}:existing.bin").as_bytes()));
        let resume = dir.join(format!("{RESERVED}{key}"));
        assert_eq!(fs::metadata(resume).await?.len(), BLOCK as u64);
        fs::remove_dir_all(dir).await?;
        Ok(())
    }

    #[tokio::test]
    async fn stopping_client_resets_stream_instead_of_sending_eof() -> Result<()> {
        let (host, _) = uu_net::create_quic_endpoint(0)?;
        let (viewer, _) = uu_net::create_quic_endpoint(0)?;
        let addr = format!("127.0.0.1:{}", host.local_addr()?.port()).parse()?;
        let connecting = viewer.connect(uu_net::normalize_connect_addr(&viewer, addr), "uulite-v3.local")?;
        let (client, server) = tokio::try_join!(connecting, async { host.accept().await.unwrap().await })?;
        let (tx, rx) = client.open_bi().await?;
        let mut stream = ClientStream { tx, rx, finished: false };
        stream.tx.write_all(b"x").await?;
        let (_, mut incoming) = server.accept_bi().await?;
        assert_eq!(incoming.read_u8().await?, b'x');
        drop(stream);
        let mut byte = [0];
        let read = tokio::time::timeout(Duration::from_secs(3), incoming.read(&mut byte)).await?;
        assert!(matches!(read, Err(quinn::ReadError::Reset(code)) if code == quinn::VarInt::from_u32(1)));
        Ok(())
    }

    #[tokio::test]
    async fn quic_transfer_is_direct_and_rechecks_control() -> Result<()> {
        let (host, _) = uu_net::create_quic_endpoint(0)?;
        let (viewer, _) = uu_net::create_quic_endpoint(0)?;
        let addr = format!("127.0.0.1:{}", host.local_addr()?.port()).parse()?;
        let connecting = viewer.connect(uu_net::normalize_connect_addr(&viewer, addr), "uulite-v3.local")?;
        let (controller, receiver) = tokio::try_join!(connecting, async {
            host.accept().await.unwrap().await
        })?;
        let base = std::env::temp_dir().join(format!("uu-stream-{}-{}",
            std::process::id(), std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)?.as_nanos()));
        let shared = base.join("shared");
        let downloads = base.join("downloads");
        fs::create_dir_all(&shared).await?;
        let src = base.join("direct.bin");
        let data = vec![37; 25 * 1024 * 1024 + 3];
        fs::write(&src, &data).await?;
        assert!(read_legacy(&src).is_err());
        let allowed = AtomicBool::new(false);
        let serve_next = || async {
            let (tx, rx) = receiver.accept_bi().await?;
            serve(tx, rx, &shared, &allowed, &receiver, |p| assert_eq!(p, [0.25, 0.75])).await
        };
        let upload = Job::Upload(src.clone());
        let (denied, refused) = tokio::join!(
            client(&controller, &upload, &downloads, |_| {}), serve_next()
        );
        assert!(denied.is_err() && refused.is_err());
        assert!(!shared.join("direct.bin").exists());
        allowed.store(true, Ordering::Release);
        let invalid = Job::Drop(src.clone(), [1.1, -0.1]);
        let (sent, received) = tokio::join!(
            client(&controller, &invalid, &downloads, |_| {}), serve_next()
        );
        assert!(sent.is_err() && received.is_err());
        assert!(!shared.join("direct.bin").exists());
        let (uploaded, accepted) = tokio::join!(
            client(&controller, &upload, &downloads, |_| {}), serve_next()
        );
        uploaded?;
        assert_eq!(accepted?, Some((shared.join("direct.bin"), false)));
        let upload = Job::Drop(src.clone(), [0.25, 0.75]);
        let (uploaded, accepted) = tokio::join!(
            client(&controller, &upload, &downloads, |_| {}), serve_next()
        );
        assert!(uploaded?.is_none());
        assert_eq!(accepted?, Some((shared.join("direct (1).bin"), true)));
        assert_eq!(fs::read(shared.join("direct (1).bin")).await?, data);
        fs::create_dir_all(&downloads).await?;
        fs::write(downloads.join("direct.bin"), b"keep original").await?;
        let download = Job::Download("direct.bin".into());
        let (downloaded, sent) = tokio::join!(
            client(&controller, &download, &downloads, |_| {}), serve_next()
        );
        assert_eq!(downloaded?, Some(downloads.join("direct (1).bin")));
        assert!(sent?.is_none());
        assert_eq!(fs::read(downloads.join("direct.bin")).await?, b"keep original");
        assert_eq!(fs::read(downloads.join("direct (1).bin")).await?, data);
        let outside = Job::Download("../direct.bin".into());
        let (denied, refused) = tokio::join!(
            client(&controller, &outside, &downloads, |_| {}), serve_next()
        );
        assert!(denied.is_err() && refused.is_err());
        fs::remove_dir_all(base).await?;
        Ok(())
    }
}
