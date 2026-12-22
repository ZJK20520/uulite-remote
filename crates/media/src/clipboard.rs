use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::Result;
use uu_proto::MAX_CLIP_BYTES;

/// Maximum combined payload size (24 MB) for bidirectional `CF_HDROP` clipboard file copy-paste.
pub const MAX_CLIP_FILES_BYTES: usize = 24 * 1024 * 1024;
/// Maximum number of files synced in a single Ctrl+C batch.
pub const MAX_CLIP_FILES_COUNT: usize = 16;

/// Fast FNV-1a 64-bit hash for arbitrary byte slices (clipboard text & image deduplication).
pub fn bytes_hash(data: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in data {
        h ^= b as u64;
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h
}

/// Fast FNV-1a 64-bit hash for clipboard deduplication & echo suppression.
pub fn text_hash(s: &str) -> u64 {
    bytes_hash(s.as_bytes())
}

/// Returns the current Windows clipboard sequence number (0 on non-Windows).
pub fn sequence() -> u32 {
    #[cfg(windows)]
    unsafe {
        windows::Win32::System::DataExchange::GetClipboardSequenceNumber()
    }
    #[cfg(not(windows))]
    {
        0
    }
}

// Track writes at the clipboard boundary, before a drop/paste handler sleeps
// or another thread starts processing a later clipboard event.
static OWN_WRITE: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

pub fn is_own_write(seq: u32) -> bool {
    seq != 0 && OWN_WRITE.load(std::sync::atomic::Ordering::Acquire) == seq
}

pub enum Change {
    Files(Vec<PathBuf>),
    Text(String),
    Image(Vec<u8>),
}

pub struct Watch {
    seen: u32,
    pending: u32,
    attempts: u8,
}

impl Watch {
    pub fn start() -> Self {
        Self { seen: sequence(), pending: 0, attempts: 0 }
    }

    pub fn changed(&self) -> bool {
        let seq = sequence();
        seq != 0 && seq != self.seen
    }

    fn begin(&mut self, seq: u32, own: u32, enabled: bool) -> bool {
        if seq == 0 || seq == self.seen { return false; }
        if !enabled || seq == own {
            self.seen = seq;
            return false;
        }
        if self.pending != seq {
            self.pending = seq;
            self.attempts = 0;
        }
        // A busy clipboard is indistinguishable from an unsupported format
        // at this boundary. Bound retries, and always prefer a newer copy.
        if self.attempts >= 6 {
            self.seen = seq;
            return false;
        }
        self.attempts += 1;
        true
    }

    pub fn poll(&mut self, enabled: bool, text_only: bool) -> Option<(u32, Change)> {
        use std::sync::atomic::Ordering;
        let seq = sequence();
        if !self.begin(seq, OWN_WRITE.load(Ordering::Acquire), enabled) {
            return None;
        }
        let change = if text_only {
            Change::Text(read_text()?)
        } else if let Some(paths) = read_file_paths() {
            Change::Files(paths)
        } else if has_bitmap() {
            Change::Image(read_image_jpeg()?)
        } else {
            Change::Text(read_text()?)
        };
        if sequence() != seq || is_own_write(seq) { return None; }
        self.seen = seq;
        if matches!(&change, Change::Text(t) if t.is_empty()) { return None; }
        Some((seq, change))
    }
}

#[test]
fn clipboard_watch_retries_and_skips_only_own_sequence() {
    let mut w = Watch { seen: 8, pending: 0, attempts: 0 };
    assert!(!w.begin(9, 9, true));
    assert!(w.begin(10, 9, true));
    assert!(w.begin(10, 9, true)); // delayed rendering
    assert!(w.begin(11, 9, true)); // newer copy wins
    for _ in 0..5 { assert!(w.begin(11, 9, true)); }
    assert!(!w.begin(11, 9, true));
    assert!(!w.begin(12, 9, false));
    assert!(!w.begin(12, 9, true)); // no replay on leaving view-only
    assert!(w.begin(13, 9, true));
}

/// Reads UTF-8 text from the Windows clipboard (CF_UNICODETEXT) with 5x retry.
/// Returns `None` if clipboard is empty, non-text, or exceeds `MAX_CLIP_BYTES`.
pub fn read_text() -> Option<String> {
    #[cfg(windows)]
    unsafe {
        use std::time::Duration;
        use windows::Win32::Foundation::HGLOBAL;
        use windows::Win32::System::DataExchange::{
            CloseClipboard, GetClipboardData, IsClipboardFormatAvailable, OpenClipboard,
        };
        use windows::Win32::System::Memory::{GlobalLock, GlobalSize, GlobalUnlock};
        use windows::Win32::System::Ole::CF_UNICODETEXT;

        if IsClipboardFormatAvailable(CF_UNICODETEXT.0 as u32).is_err() {
            return None;
        }
        let mut opened = false;
        for _ in 0..5 {
            if OpenClipboard(None).is_ok() {
                opened = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        if !opened {
            return None;
        }

        let res = (|| -> Option<String> {
            let h = GetClipboardData(CF_UNICODETEXT.0 as u32).ok()?;
            let hg = HGLOBAL(h.0);
            let byte_len = GlobalSize(hg);
            if byte_len < 2 || byte_len > MAX_CLIP_BYTES * 2 + 2 {
                return None;
            }
            let ptr = GlobalLock(hg) as *const u16;
            if ptr.is_null() {
                return None;
            }
            let max_u16 = byte_len / 2;
            let slice = std::slice::from_raw_parts(ptr, max_u16);
            let nul_pos = slice.iter().position(|&c| c == 0).unwrap_or(slice.len());
            let text = String::from_utf16_lossy(&slice[..nul_pos]);
            let _ = GlobalUnlock(hg);
            if text.len() > MAX_CLIP_BYTES {
                return None;
            }
            Some(text)
        })();

        let _ = CloseClipboard();
        res
    }
    #[cfg(not(windows))]
    {
        None
    }
}

/// Writes UTF-8 text to the Windows clipboard (CF_UNICODETEXT) with 5x retry.
pub fn write_text(text: &str) -> Result<()> {
    if text.len() > MAX_CLIP_BYTES {
        anyhow::bail!("clipboard text exceeds MAX_CLIP_BYTES ({})", MAX_CLIP_BYTES);
    }
    #[cfg(windows)]
    unsafe {
        use std::time::Duration;
        use windows::Win32::Foundation::{GlobalFree, HANDLE};
        use windows::Win32::System::DataExchange::{
            CloseClipboard, EmptyClipboard, OpenClipboard, SetClipboardData,
        };
        use windows::Win32::System::Memory::{
            GlobalAlloc, GlobalLock, GlobalUnlock, GMEM_MOVEABLE,
        };
        use windows::Win32::System::Ole::CF_UNICODETEXT;

        let wide: Vec<u16> = text.encode_utf16().chain(std::iter::once(0)).collect();
        let byte_len = wide.len() * 2;

        let mut opened = false;
        for _ in 0..5 {
            if OpenClipboard(None).is_ok() {
                opened = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        if !opened {
            anyhow::bail!("OpenClipboard failed after 5 retries");
        }

        let res = (|| -> Result<()> {
            EmptyClipboard()?;
            let hg = GlobalAlloc(GMEM_MOVEABLE, byte_len)?;
            let ptr = GlobalLock(hg) as *mut u16;
            if ptr.is_null() {
                let _ = GlobalFree(hg);
                anyhow::bail!("GlobalLock failed");
            }
            std::ptr::copy_nonoverlapping(wide.as_ptr(), ptr, wide.len());
            let _ = GlobalUnlock(hg);
            if SetClipboardData(CF_UNICODETEXT.0 as u32, HANDLE(hg.0)).is_err() {
                let _ = GlobalFree(hg);
                anyhow::bail!("SetClipboardData failed");
            }
            Ok(())
        })();

        let _ = CloseClipboard();
        if res.is_ok() {
            OWN_WRITE.store(sequence(), std::sync::atomic::Ordering::Release);
        }
        res
    }
    #[cfg(not(windows))]
    {
        let _ = text;
        Ok(())
    }
}

/// Converts a raw Windows `CF_DIB` payload (`BITMAPINFOHEADER` + uncompressed 24/32-bit pixels)
/// into a JPEG buffer for clipboard image transfer.
pub fn dib_bytes_to_jpeg(dib: &[u8]) -> Option<Vec<u8>> {
    if dib.len() < 40 {
        return None;
    }
    let header_size = u32::from_le_bytes([dib[0], dib[1], dib[2], dib[3]]) as usize;
    if header_size < 40 || header_size > dib.len() {
        return None;
    }
    let width = i32::from_le_bytes([dib[4], dib[5], dib[6], dib[7]]);
    let raw_height = i32::from_le_bytes([dib[8], dib[9], dib[10], dib[11]]);
    let bpp = u16::from_le_bytes([dib[14], dib[15]]);
    let compression = u32::from_le_bytes([dib[16], dib[17], dib[18], dib[19]]);
    if width <= 0 || raw_height == 0 || width > 4096 || raw_height.unsigned_abs() > 4096 {
        return None;
    }
    let w = width as usize;
    let h = raw_height.unsigned_abs() as usize;
    let top_down = raw_height < 0;
    // BI_RGB = 0, BI_BITFIELDS = 3
    if compression != 0 && compression != 3 {
        return None;
    }
    if bpp != 24 && bpp != 32 {
        return None;
    }
    let mask_extra = if compression == 3 && header_size == 40 { 12 } else { 0 };
    let px_off = header_size + mask_extra;
    let row_stride = ((w * (bpp as usize) + 31) / 32) * 4;
    if px_off + row_stride * h > dib.len() {
        return None;
    }

    let mut rgb = vec![0u8; w * h * 3];
    for y in 0..h {
        let src_row = if top_down { y } else { h - 1 - y };
        let src = &dib[px_off + src_row * row_stride..px_off + (src_row + 1) * row_stride];
        let dst = &mut rgb[y * w * 3..(y + 1) * w * 3];
        if bpp == 32 {
            for x in 0..w {
                dst[x * 3] = src[x * 4 + 2];
                dst[x * 3 + 1] = src[x * 4 + 1];
                dst[x * 3 + 2] = src[x * 4];
            }
        } else {
            for x in 0..w {
                dst[x * 3] = src[x * 3 + 2];
                dst[x * 3 + 1] = src[x * 3 + 1];
                dst[x * 3 + 2] = src[x * 3];
            }
        }
    }

    let mut out = Vec::with_capacity((w * h / 6).max(4096));
    let enc = jpeg_encoder::Encoder::new(&mut out, 88);
    enc.encode(&rgb, w as u16, h as u16, jpeg_encoder::ColorType::Rgb)
        .ok()?;
    if out.len() > MAX_CLIP_BYTES {
        return None;
    }
    Some(out)
}

/// Decodes a JPEG image into a standard 32-bit bottom-up Windows `CF_DIB` buffer.
pub fn jpeg_to_dib_bytes(jpeg: &[u8]) -> Result<Vec<u8>> {
    use zune_jpeg::zune_core::colorspace::ColorSpace;
    use zune_jpeg::zune_core::options::DecoderOptions;
    use zune_jpeg::JpegDecoder;

    let opts = DecoderOptions::default().jpeg_set_out_colorspace(ColorSpace::BGRA);
    let mut dec = JpegDecoder::new_with_options(jpeg, opts);
    let bgra = dec
        .decode()
        .map_err(|e| anyhow::anyhow!("clipboard jpeg decode: {e:?}"))?;
    let info = dec
        .info()
        .ok_or_else(|| anyhow::anyhow!("clipboard jpeg missing info"))?;
    let w = info.width as usize;
    let h = info.height as usize;
    if w == 0 || h == 0 || bgra.len() < w * h * 4 {
        anyhow::bail!("invalid decoded clipboard image");
    }

    let img_bytes = w * h * 4;
    let mut dib = Vec::with_capacity(40 + img_bytes);
    dib.extend_from_slice(&40u32.to_le_bytes()); // biSize
    dib.extend_from_slice(&(w as i32).to_le_bytes()); // biWidth
    dib.extend_from_slice(&(h as i32).to_le_bytes()); // biHeight (positive = bottom-up)
    dib.extend_from_slice(&1u16.to_le_bytes()); // biPlanes
    dib.extend_from_slice(&32u16.to_le_bytes()); // biBitCount
    dib.extend_from_slice(&0u32.to_le_bytes()); // BI_RGB
    dib.extend_from_slice(&(img_bytes as u32).to_le_bytes()); // biSizeImage
    dib.extend_from_slice(&0i32.to_le_bytes()); // XPelsPerMeter
    dib.extend_from_slice(&0i32.to_le_bytes()); // YPelsPerMeter
    dib.extend_from_slice(&0u32.to_le_bytes()); // biClrUsed
    dib.extend_from_slice(&0u32.to_le_bytes()); // biClrImportant
    for y in (0..h).rev() {
        dib.extend_from_slice(&bgra[y * w * 4..(y + 1) * w * 4]);
    }
    Ok(dib)
}

/// Reads a bitmap image (`CF_DIB`) from the Windows clipboard and encodes it as JPEG.
pub fn read_image_jpeg() -> Option<Vec<u8>> {
    #[cfg(windows)]
    unsafe {
        use std::time::Duration;
        use windows::Win32::Foundation::HGLOBAL;
        use windows::Win32::System::DataExchange::{
            CloseClipboard, GetClipboardData, IsClipboardFormatAvailable, OpenClipboard,
        };
        use windows::Win32::System::Memory::{GlobalLock, GlobalSize, GlobalUnlock};
        use windows::Win32::System::Ole::CF_DIB;

        if IsClipboardFormatAvailable(CF_DIB.0 as u32).is_err() {
            return None;
        }
        let mut opened = false;
        for _ in 0..5 {
            if OpenClipboard(None).is_ok() {
                opened = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        if !opened {
            return None;
        }

        let dib_copy = (|| -> Option<Vec<u8>> {
            let h = GetClipboardData(CF_DIB.0 as u32).ok()?;
            let hg = HGLOBAL(h.0);
            let byte_len = GlobalSize(hg);
            if byte_len < 40 || byte_len > 64 * 1024 * 1024 {
                return None;
            }
            let ptr = GlobalLock(hg) as *const u8;
            if ptr.is_null() {
                return None;
            }
            let slice = std::slice::from_raw_parts(ptr, byte_len);
            let out = slice.to_vec();
            let _ = GlobalUnlock(hg);
            Some(out)
        })();
        let _ = CloseClipboard();

        dib_bytes_to_jpeg(&dib_copy?)
    }
    #[cfg(not(windows))]
    {
        None
    }
}

/// Writes a JPEG image onto the Windows clipboard as a standard `CF_DIB` bitmap.
pub fn write_image_jpeg(jpeg: &[u8]) -> Result<()> {
    if jpeg.len() > MAX_CLIP_BYTES {
        anyhow::bail!("clipboard image exceeds MAX_CLIP_BYTES");
    }
    write_dib(&jpeg_to_dib_bytes(jpeg)?)
}

pub fn has_bitmap() -> bool {
    #[cfg(windows)]
    unsafe {
        use windows::Win32::System::{DataExchange::IsClipboardFormatAvailable, Ole::{CF_DIB, CF_HDROP}};
        IsClipboardFormatAvailable(CF_DIB.0 as u32).is_ok()
            && IsClipboardFormatAvailable(CF_HDROP.0 as u32).is_err()
    }
    #[cfg(not(windows))]
    { false }
}

/// Decode locally with Windows codecs. Only the original file travels over QUIC.
#[cfg(windows)]
pub fn image_file_dib(path: &std::path::Path) -> Result<Vec<u8>> {
    use windows::{core::HSTRING, Win32::{Foundation::GENERIC_READ, Graphics::Imaging::*, System::Com::*}};
    struct Com;
    impl Drop for Com {
        fn drop(&mut self) { unsafe { CoUninitialize() } }
    }
    unsafe {
        CoInitializeEx(None, COINIT_MULTITHREADED).ok()?;
        let _com = Com;
        let factory: IWICImagingFactory = CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER)?;
        let decoder = factory.CreateDecoderFromFilename(&HSTRING::from(path.as_os_str()), None,
            GENERIC_READ, WICDecodeMetadataCacheOnDemand)?;
        let frame = decoder.GetFrame(0)?;
        let (mut w, mut h) = (0, 0);
        frame.GetSize(&mut w, &mut h)?;
        anyhow::ensure!((1..=4096).contains(&w) && (1..=4096).contains(&h), "图片尺寸超限");
        let bitmap = WICConvertBitmapSource(&GUID_WICPixelFormat32bppBGR, &frame)?;
        let size = w * h * 4;
        let mut dib = vec![0u8; 40 + size as usize];
        dib[..4].copy_from_slice(&40u32.to_le_bytes());
        dib[4..8].copy_from_slice(&w.to_le_bytes());
        dib[8..12].copy_from_slice(&(-(h as i32)).to_le_bytes());
        dib[12] = 1;
        dib[14] = 32;
        dib[20..24].copy_from_slice(&size.to_le_bytes());
        bitmap.CopyPixels(std::ptr::null(), w * 4, &mut dib[40..])?;
        Ok(dib)
    }
}

pub fn write_dib(dib: &[u8]) -> Result<()> {
    #[cfg(windows)]
    unsafe {
        use std::time::Duration;
        use windows::Win32::Foundation::{GlobalFree, HANDLE};
        use windows::Win32::System::DataExchange::{
            CloseClipboard, EmptyClipboard, OpenClipboard, SetClipboardData,
        };
        use windows::Win32::System::Memory::{
            GlobalAlloc, GlobalLock, GlobalUnlock, GMEM_MOVEABLE,
        };
        use windows::Win32::System::Ole::CF_DIB;

        let mut opened = false;
        for _ in 0..5 {
            if OpenClipboard(None).is_ok() {
                opened = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        if !opened {
            anyhow::bail!("OpenClipboard failed for image write");
        }
        let res = (|| -> Result<()> {
            EmptyClipboard()?;
            let hg = GlobalAlloc(GMEM_MOVEABLE, dib.len())?;
            let ptr = GlobalLock(hg) as *mut u8;
            if ptr.is_null() {
                let _ = GlobalFree(hg);
                anyhow::bail!("GlobalLock failed");
            }
            std::ptr::copy_nonoverlapping(dib.as_ptr(), ptr, dib.len());
            let _ = GlobalUnlock(hg);
            if SetClipboardData(CF_DIB.0 as u32, HANDLE(hg.0)).is_err() {
                let _ = GlobalFree(hg);
                anyhow::bail!("SetClipboardData(CF_DIB) failed");
            }
            Ok(())
        })();
        let _ = CloseClipboard();
        if res.is_ok() {
            OWN_WRITE.store(sequence(), std::sync::atomic::Ordering::Release);
        }
        res
    }
    #[cfg(not(windows))]
    {
        let _ = dib;
        Ok(())
    }
}

/// Sanitizes an untrusted filename into a safe single path component (rejects traversal & reserved names).
pub fn sanitize_file_name(raw: &str) -> Option<String> {
    let base = Path::new(raw).file_name()?.to_str()?.trim();
    if base.is_empty() || base == "." || base == ".." || base.len() > 200 {
        return None;
    }
    let cleaned: String = base
        .chars()
        .map(|c| {
            if matches!(c, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*') || c.is_control() {
                '_'
            } else {
                c
            }
        })
        .collect();
    let trimmed = cleaned.trim().trim_end_matches('.');
    if trimmed.is_empty() {
        return None;
    }
    let stem = trimmed.split('.').next().unwrap_or(trimmed).to_ascii_uppercase();
    if matches!(
        stem.as_str(),
        "CON"
            | "PRN"
            | "AUX"
            | "NUL"
            | "COM1"
            | "COM2"
            | "COM3"
            | "COM4"
            | "COM5"
            | "COM6"
            | "COM7"
            | "COM8"
            | "COM9"
            | "LPT1"
            | "LPT2"
            | "LPT3"
            | "LPT4"
            | "LPT5"
            | "LPT6"
            | "LPT7"
            | "LPT8"
            | "LPT9"
    ) {
        return None;
    }
    Some(trimmed.to_string())
}

/// Builds a standard Win32 `CF_HDROP` (`DROPFILES` struct + UTF-16 double-NUL file list) buffer.
pub fn build_dropfiles_bytes(paths: &[PathBuf]) -> Vec<u8> {
    let mut out = Vec::with_capacity(20 + paths.len() * 64);
    // DROPFILES header (20 bytes):
    //   pFiles: u32 = 20
    //   pt.x: i32 = 0, pt.y: i32 = 0
    //   fNC: i32 = 0
    //   fWide: i32 = 1 (UTF-16LE)
    out.extend_from_slice(&20u32.to_le_bytes());
    out.extend_from_slice(&0i32.to_le_bytes());
    out.extend_from_slice(&0i32.to_le_bytes());
    out.extend_from_slice(&0i32.to_le_bytes());
    out.extend_from_slice(&1i32.to_le_bytes());
    for p in paths {
        let s = p.to_string_lossy();
        for u in s.encode_utf16() {
            out.extend_from_slice(&u.to_le_bytes());
        }
        out.extend_from_slice(&0u16.to_le_bytes());
    }
    // Final terminating NUL (double-NUL list terminator)
    out.extend_from_slice(&0u16.to_le_bytes());
    out
}

/// Parses a Win32 `CF_HDROP` (`DROPFILES`) buffer into a list of `PathBuf`s.
pub fn parse_dropfiles_bytes(buf: &[u8]) -> Option<Vec<PathBuf>> {
    if buf.len() < 22 {
        return None;
    }
    let p_files = u32::from_le_bytes([buf[0], buf[1], buf[2], buf[3]]) as usize;
    let f_wide = i32::from_le_bytes([buf[16], buf[17], buf[18], buf[19]]) != 0;
    if p_files < 20 || p_files >= buf.len() {
        return None;
    }
    let body = &buf[p_files..];
    let mut out = Vec::new();
    if f_wide {
        let mut units = Vec::with_capacity(body.len() / 2);
        for chunk in body.chunks_exact(2) {
            units.push(u16::from_le_bytes([chunk[0], chunk[1]]));
        }
        let mut start = 0usize;
        while start < units.len() {
            if units[start] == 0 {
                break;
            }
            let end = units[start..]
                .iter()
                .position(|&c| c == 0)
                .map(|off| start + off)
                .unwrap_or(units.len());
            if end > start {
                let s = String::from_utf16_lossy(&units[start..end]);
                if !s.is_empty() {
                    out.push(PathBuf::from(s));
                }
            }
            start = end + 1;
            if out.len() >= MAX_CLIP_FILES_COUNT {
                break;
            }
        }
    } else {
        let mut start = 0usize;
        while start < body.len() {
            if body[start] == 0 {
                break;
            }
            let end = body[start..]
                .iter()
                .position(|&b| b == 0)
                .map(|off| start + off)
                .unwrap_or(body.len());
            if end > start {
                let s = String::from_utf8_lossy(&body[start..end]).into_owned();
                if !s.is_empty() {
                    out.push(PathBuf::from(s));
                }
            }
            start = end + 1;
            if out.len() >= MAX_CLIP_FILES_COUNT {
                break;
            }
        }
    }
    if out.is_empty() { None } else { Some(out) }
}

/// Computes a stable hash of clipboard file paths + sizes + mtimes for echo suppression.
pub fn file_paths_hash(paths: &[PathBuf]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    let mut feed = |bytes: &[u8]| {
        for &b in bytes {
            h ^= b as u64;
            h = h.wrapping_mul(0x0000_0100_0000_01b3);
        }
    };
    for p in paths {
        feed(p.to_string_lossy().as_bytes());
        feed(&[0xFF]);
        if let Ok(meta) = std::fs::metadata(p) {
            feed(&meta.len().to_le_bytes());
            if let Ok(mt) = meta.modified() {
                if let Ok(dur) = mt.duration_since(UNIX_EPOCH) {
                    feed(&dur.as_secs().to_le_bytes());
                }
            }
        }
    }
    h
}

/// Reads Explorer-copied file paths (`CF_HDROP`) from the Windows clipboard.
pub fn read_file_paths() -> Option<Vec<PathBuf>> {
    #[cfg(windows)]
    unsafe {
        use windows::Win32::Foundation::HGLOBAL;
        use windows::Win32::System::DataExchange::{
            CloseClipboard, GetClipboardData, IsClipboardFormatAvailable, OpenClipboard,
        };
        use windows::Win32::System::Memory::{GlobalLock, GlobalSize, GlobalUnlock};
        use windows::Win32::System::Ole::CF_HDROP;

        if IsClipboardFormatAvailable(CF_HDROP.0 as u32).is_err() {
            return None;
        }
        let mut opened = false;
        for _ in 0..5 {
            if OpenClipboard(None).is_ok() {
                opened = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        if !opened {
            return None;
        }
        let raw = (|| -> Option<Vec<u8>> {
            let h = GetClipboardData(CF_HDROP.0 as u32).ok()?;
            let hg = HGLOBAL(h.0);
            let byte_len = GlobalSize(hg);
            if !(22..=2 * 1024 * 1024).contains(&byte_len) {
                return None;
            }
            let ptr = GlobalLock(hg) as *const u8;
            if ptr.is_null() {
                return None;
            }
            let slice = std::slice::from_raw_parts(ptr, byte_len);
            let out = slice.to_vec();
            let _ = GlobalUnlock(hg);
            Some(out)
        })();
        let _ = CloseClipboard();
        let paths = parse_dropfiles_bytes(&raw?)?;
        let regular: Vec<PathBuf> = paths
            .into_iter()
            .filter(|p| {
                std::fs::symlink_metadata(p)
                    .map(|m| m.is_file() && !m.file_type().is_symlink())
                    .unwrap_or(false)
            })
            .take(MAX_CLIP_FILES_COUNT)
            .collect();
        if regular.is_empty() { None } else { Some(regular) }
    }
    #[cfg(not(windows))]
    {
        None
    }
}

/// Writes absolute local file paths onto the Windows clipboard as `CF_HDROP` so the user can
/// immediately press `Ctrl+V` in Explorer, Desktop, WeChat, QQ, or browsers!
pub fn write_file_paths(paths: &[PathBuf]) -> Result<()> {
    if paths.is_empty() {
        anyhow::bail!("no file paths to write to clipboard");
    }
    let payload = build_dropfiles_bytes(paths);
    #[cfg(windows)]
    unsafe {
        use windows::Win32::Foundation::{GlobalFree, HANDLE};
        use windows::Win32::System::DataExchange::{
            CloseClipboard, EmptyClipboard, OpenClipboard, SetClipboardData,
        };
        use windows::Win32::System::Memory::{
            GlobalAlloc, GlobalLock, GlobalUnlock, GMEM_MOVEABLE,
        };
        use windows::Win32::System::Ole::CF_HDROP;

        let mut opened = false;
        for _ in 0..5 {
            if OpenClipboard(None).is_ok() {
                opened = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        if !opened {
            anyhow::bail!("OpenClipboard failed for CF_HDROP write");
        }
        let res = (|| -> Result<()> {
            EmptyClipboard()?;
            let hg = GlobalAlloc(GMEM_MOVEABLE, payload.len())?;
            let ptr = GlobalLock(hg) as *mut u8;
            if ptr.is_null() {
                let _ = GlobalFree(hg);
                anyhow::bail!("GlobalLock failed");
            }
            std::ptr::copy_nonoverlapping(payload.as_ptr(), ptr, payload.len());
            let _ = GlobalUnlock(hg);
            if SetClipboardData(CF_HDROP.0 as u32, HANDLE(hg.0)).is_err() {
                let _ = GlobalFree(hg);
                anyhow::bail!("SetClipboardData(CF_HDROP) failed");
            }
            Ok(())
        })();
        let _ = CloseClipboard();
        if res.is_ok() {
            OWN_WRITE.store(sequence(), std::sync::atomic::Ordering::Release);
        }
        res
    }
    #[cfg(not(windows))]
    {
        let _ = payload;
        Ok(())
    }
}

/// Reads regular files from `paths` up to `max_total_bytes` total for clipboard transfer.
pub fn collect_clipboard_files(
    paths: &[PathBuf],
    max_total_bytes: usize,
) -> Option<Vec<(String, Vec<u8>)>> {
    let mut total = 0usize;
    let mut out = Vec::new();
    for p in paths.iter().take(MAX_CLIP_FILES_COUNT) {
        let Ok(meta) = std::fs::symlink_metadata(p) else {
            continue;
        };
        if !meta.is_file() || meta.file_type().is_symlink() {
            continue;
        }
        let sz = meta.len() as usize;
        if sz == 0 || total.saturating_add(sz) > max_total_bytes {
            continue;
        }
        let Some(name) = p.file_name().and_then(|s| s.to_str()).and_then(sanitize_file_name) else {
            continue;
        };
        if let Ok(data) = std::fs::read(p) {
            if total.saturating_add(data.len()) <= max_total_bytes {
                total += data.len();
                out.push((name, data));
            }
        }
    }
    if out.is_empty() { None } else { Some(out) }
}

/// Stages received clipboard files into `%TEMP%\UULiteClip\b_<ms>\` (auto-pruning batches >2h old)
/// and returns the staged absolute file paths ready for `write_file_paths`.
pub fn stage_clipboard_files(files: &[(String, Vec<u8>)]) -> Result<Vec<PathBuf>> {
    let base = std::env::temp_dir().join("UULiteClip");
    std::fs::create_dir_all(&base)?;

    // Prune stale staging folders older than 2 hours so %TEMP% never accumulates unboundedly.
    if let Ok(rd) = std::fs::read_dir(&base) {
        let now = SystemTime::now();
        for ent in rd.flatten() {
            let p = ent.path();
            if p.is_dir() {
                if let Ok(m) = ent.metadata() {
                    if let Ok(mt) = m.modified() {
                        if now.duration_since(mt).unwrap_or_default() > Duration::from_secs(7200) {
                            let _ = std::fs::remove_dir_all(&p);
                        }
                    }
                }
            }
        }
    }

    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis();
    let batch_dir = base.join(format!("b_{ts}_{}", std::process::id()));
    std::fs::create_dir_all(&batch_dir)?;

    let mut total = 0usize;
    let mut staged = Vec::new();
    for (raw_name, data) in files.iter().take(MAX_CLIP_FILES_COUNT) {
        if total.saturating_add(data.len()) > MAX_CLIP_FILES_BYTES {
            break;
        }
        let Some(clean) = sanitize_file_name(raw_name) else {
            continue;
        };
        use std::io::Write;
        let dst = crate::file_save::write_unique(&batch_dir, &clean, |out| out.write_all(data))?;
        total += data.len();
        staged.push(dst);
    }
    if staged.is_empty() {
        anyhow::bail!("no valid clipboard files to stage");
    }
    Ok(staged)
}

#[cfg(windows)]
pub fn position_desktop_item(path: &std::path::Path, x: i32, y: i32) -> Result<()> {
    use windows::{core::{HSTRING, Interface, VARIANT}, Win32::{
        Foundation::POINT, Graphics::Gdi::ScreenToClient, System::Com::*, UI::Shell::*}};
    struct Com;
    impl Drop for Com {
        fn drop(&mut self) { unsafe { CoUninitialize() } }
    }
    unsafe {
        CoInitializeEx(None, COINIT_APARTMENTTHREADED).ok()?;
        let _com = Com;
        let shell: IShellWindows = CoCreateInstance(&ShellWindows, None, CLSCTX_LOCAL_SERVER)?;
        let empty = VARIANT::default();
        let mut hwnd = 0;
        let desktop = shell.FindWindowSW(&empty, &empty, SWC_DESKTOP, &mut hwnd, SWFO_NEEDDISPATCH)?;
        let provider: IServiceProvider = desktop.cast()?;
        let browser: IShellBrowser = provider.QueryService(&SID_STopLevelBrowser)?;
        let active = browser.QueryActiveShellView()?;
        let view: IFolderView = active.cast()?;
        let mut pt = POINT { x, y };
        ScreenToClient(active.GetWindow()?, &mut pt).ok()?;
        let mut pidl = std::ptr::null_mut();
        SHParseDisplayName(&HSTRING::from(path.as_os_str()), None, &mut pidl, 0, None)?;
        let item = ILFindLastID(pidl) as *const _;
        let res = view.SelectAndPositionItems(1, &item, Some(&pt), SVSI_POSITIONITEM.0 as u32);
        CoTaskMemFree(Some(pidl.cast()));
        res?;
    }
    Ok(())
}

fn user_desktop() -> Option<PathBuf> {
    #[cfg(windows)]
    unsafe {
        use windows::Win32::{System::Com::CoTaskMemFree, UI::Shell::*};
        if let Ok(ptr) = SHGetKnownFolderPath(&FOLDERID_Desktop, KF_FLAG_DEFAULT, None) {
            let path = ptr.to_string().ok().map(PathBuf::from);
            CoTaskMemFree(Some(ptr.0.cast()));
            if path.as_ref().is_some_and(|p| p.is_dir()) { return path; }
        }
    }
    let desktop = PathBuf::from(std::env::var_os("USERPROFILE")?).join("Desktop");
    desktop.is_dir().then_some(desktop)
}

/// Saves a drag-and-dropped file onto the interactive user's Desktop without overwriting existing files.
pub fn save_file_to_user_desktop(raw_name: &str, data: &[u8]) -> Option<PathBuf> {
    use std::io::Write;
    let clean = sanitize_file_name(raw_name)?;
    crate::file_save::write_unique(&user_desktop()?, &clean, |out| out.write_all(data)).ok()
}

/// Copies an already-saved file onto the desktop without sending its bytes over the input pipe.
pub fn copy_file_to_user_desktop(src: &Path) -> Option<PathBuf> {
    let clean = sanitize_file_name(src.file_name()?.to_str()?)?;
    let mut src = std::fs::File::open(src).ok()?;
    crate::file_save::write_unique(&user_desktop()?, &clean,
        |out| std::io::copy(&mut src, out).map(|_| ())).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(windows)]
    #[test]
    fn dropped_png_decodes_to_dib_without_touching_the_system_clipboard() {
        // A 1x1 PNG with a grayscale alpha channel.
        let data = [
            137,80,78,71,13,10,26,10,0,0,0,13,73,72,68,82,0,0,0,1,0,0,0,1,
            8,4,0,0,0,181,28,12,2,0,0,0,11,73,68,65,84,120,218,99,100,248,
            15,0,1,5,1,1,39,24,227,102,0,0,0,0,73,69,78,68,174,66,96,130
        ];
        let file = std::env::temp_dir().join(format!("截图-{}.png", std::process::id()));
        std::fs::write(&file, &data).unwrap();
        let decoded = image_file_dib(&file);
        let _ = std::fs::remove_file(file);
        let dib = decoded.unwrap();
        assert_eq!(dib.len(), 44);
        assert_eq!(&dib[8..12], &(-1i32).to_le_bytes());
        assert!(dib_bytes_to_jpeg(&dib).is_some());
    }

    #[test]
    fn test_dib_jpeg_clipboard_roundtrip() {
        let mut rgb = vec![0u8; 16 * 16 * 3];
        for y in 0..16 {
            for x in 0..16 {
                let off = (y * 16 + x) * 3;
                rgb[off] = (x * 16) as u8;
                rgb[off + 1] = (y * 16) as u8;
                rgb[off + 2] = 180;
            }
        }
        let mut jpg = Vec::new();
        jpeg_encoder::Encoder::new(&mut jpg, 90)
            .encode(&rgb, 16, 16, jpeg_encoder::ColorType::Rgb)
            .unwrap();
        let dib = jpeg_to_dib_bytes(&jpg).unwrap();
        assert_eq!(dib.len(), 40 + 16 * 16 * 4);
        let jpg2 = dib_bytes_to_jpeg(&dib).unwrap();
        assert!(jpg2.len() > 20 && jpg2[0] == 0xFF && jpg2[1] == 0xD8);
        assert_ne!(bytes_hash(&jpg2), 0);
    }

    #[test]
    fn test_dropfiles_hdrop_roundtrip_and_sanitize() {
        let paths = vec![
            PathBuf::from(r"C:\Users\Demo\Desktop\测试文件.txt"),
            PathBuf::from(r"D:\data\photo 2026.png"),
        ];
        let raw = build_dropfiles_bytes(&paths);
        let parsed = parse_dropfiles_bytes(&raw).expect("parse DROPFILES");
        assert_eq!(parsed, paths);

        assert_eq!(sanitize_file_name("../../hello.txt").as_deref(), Some("hello.txt"));
        assert!(sanitize_file_name("CON.txt").is_none());
        assert!(sanitize_file_name("nul").is_none());
        assert!(sanitize_file_name("..").is_none());
    }
}
