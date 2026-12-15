//! Lightweight Windows desktop wallpaper reader & thumbnail encoder.
//!
//! Capture priority:
//! 1. If Wallpaper Engine (`wallpaper64.exe` / `wallpaper32.exe` / `webwallpaper32.exe`)
//!    is currently running:
//!    a) Try capturing its live rendered desktop window via `PrintWindow(PW_RENDERFULLCONTENT)`
//!       (Session 1 interactive mode, gives real-time 16:9 frame).
//!    b) Fall back to reading `<wallpaper_engine_dir>\config.json` -> active monitor wallpaper
//!       -> `project.json` preview (`preview.jpg` / `preview.png` / `preview.gif`) or direct
//!       image file (works identically in Session 0 Windows Service AND Session 1!).
//! 2. Otherwise (or if Wallpaper Engine capture fails), fall back to the native Windows
//!    desktop wallpaper (`TranscodedWallpaper` / Windows built-in wallpapers).
//!
//! Produces a crisp, aspect-preserving JPEG thumbnail (~25-45 KB) for device cards.

use std::path::{Path, PathBuf};
use std::time::SystemTime;

use jpeg_encoder::{ColorType, Encoder as JpegEnc};
use serde_json::Value;
use zune_jpeg::zune_core::colorspace::ColorSpace;
use zune_jpeg::zune_core::options::DecoderOptions;
use zune_jpeg::JpegDecoder;

const MAX_WALLPAPER_FILE_BYTES: u64 = 24 * 1024 * 1024;
const MAX_WE_PKG_BYTES: u64 = 1024 * 1024 * 1024;
const MAX_WE_PKG_ENTRY_BYTES: usize = 64 * 1024 * 1024;
const THUMB_JPEG_QUALITY: u8 = 92;

/// Shared path where Session-1 live wallpaper snapshots are cached for Session-0 service reads.
/// v2 invalidates stale pre-v3.9.6 caches that could contain Win11 desktop icons or DPI crops.
pub fn default_wallpaper_cache_path() -> PathBuf {
    if cfg!(windows) {
        PathBuf::from(r"C:\ProgramData\UULite\wallpaper_cache_v2.jpg")
    } else {
        std::env::temp_dir().join("uulite_wallpaper_cache_v2.jpg")
    }
}

/// Returns `true` when Wallpaper Engine (`wallpaper64/32.exe`) is actively running.
pub fn is_wallpaper_engine_running() -> bool {
    #[cfg(windows)]
    {
        win_wallpaper::detect_running_wallpaper_engine().is_some()
    }
    #[cfg(not(windows))]
    {
        false
    }
}

/// Reads a fresh JPEG snapshot from `path` if it exists, is valid JPEG, is newer than `max_age`,
/// and has valid dimensions (>= 180px) so corrupt/empty caches auto-refresh.
pub fn read_cached_wallpaper_jpeg(path: &Path, max_age: std::time::Duration) -> Option<Vec<u8>> {
    let meta = std::fs::metadata(path).ok()?;
    if !meta.is_file() || meta.len() < 256 || meta.len() > MAX_WALLPAPER_FILE_BYTES {
        return None;
    }
    let modified = meta.modified().ok()?;
    if SystemTime::now().duration_since(modified).ok()? > max_age {
        return None;
    }
    let bytes = std::fs::read(path).ok()?;
    if bytes.len() < 4 || bytes[0] != 0xFF || bytes[1] != 0xD8 {
        return None;
    }
    let mut dec = JpegDecoder::new(bytes.as_slice());
    if dec.decode_headers().is_ok() {
        if let Some(info) = dec.info() {
            if info.width < 180 || info.height < 120 {
                return None;
            }
        }
    }
    Some(bytes)
}

/// Captures the active desktop wallpaper (preferring live Session-1 Wallpaper Engine window)
/// and atomically writes the resulting JPEG to `out_path`.
pub fn write_wallpaper_snapshot(out_path: &Path, max_w: u32, max_h: u32) -> bool {
    let Some(jpeg) = read_desktop_wallpaper_jpeg(max_w, max_h) else {
        return false;
    };
    if let Some(parent) = out_path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let tmp = out_path.with_extension("jpg.tmp");
    if std::fs::write(&tmp, &jpeg).is_err() {
        return false;
    }
    if std::fs::rename(&tmp, out_path).is_err() {
        let ok = std::fs::copy(&tmp, out_path).is_ok();
        let _ = std::fs::remove_file(&tmp);
        return ok;
    }
    true
}

/// Discovers candidate native Windows wallpaper files ordered by freshness.
fn candidate_wallpaper_paths() -> Vec<PathBuf> {
    let mut user_hits: Vec<(SystemTime, PathBuf)> = Vec::new();

    // 1. Current process APPDATA (works in interactive user mode).
    if let Ok(appdata) = std::env::var("APPDATA") {
        let p = PathBuf::from(appdata)
            .join("Microsoft")
            .join("Windows")
            .join("Themes")
            .join("TranscodedWallpaper");
        if let Ok(meta) = std::fs::metadata(&p) {
            if meta.is_file() && meta.len() > 0 && meta.len() <= MAX_WALLPAPER_FILE_BYTES {
                let mt = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
                user_hits.push((mt, p));
            }
        }
    }

    // 2. Scan C:\Users\*\AppData\Roaming\...\TranscodedWallpaper (works from Session-0 LocalSystem).
    if let Ok(entries) = std::fs::read_dir(r"C:\Users") {
        for ent in entries.flatten() {
            let name = ent.file_name().to_string_lossy().to_ascii_lowercase();
            if matches!(
                name.as_str(),
                "public" | "default" | "default user" | "all users" | "defaultapppool"
            ) {
                continue;
            }
            let p = ent
                .path()
                .join("AppData")
                .join("Roaming")
                .join("Microsoft")
                .join("Windows")
                .join("Themes")
                .join("TranscodedWallpaper");
            if let Ok(meta) = std::fs::metadata(&p) {
                if meta.is_file() && meta.len() > 0 && meta.len() <= MAX_WALLPAPER_FILE_BYTES {
                    let mt = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
                    if !user_hits.iter().any(|(_, existing)| existing == &p) {
                        user_hits.push((mt, p));
                    }
                }
            }
        }
    }

    // Prefer the most recently modified user wallpaper first.
    user_hits.sort_by(|a, b| b.0.cmp(&a.0));
    let mut out: Vec<PathBuf> = user_hits.into_iter().map(|(_, p)| p).collect();

    // 3. Fallback to standard Windows built-in wallpapers.
    for fallback in [
        r"C:\Windows\Web\Wallpaper\Windows\img0.jpg",
        r"C:\Windows\Web\Wallpaper\Windows\img19.jpg",
        r"C:\Windows\Web\Wallpaper\Theme1\img1.jpg",
        r"C:\Windows\Web\Wallpaper\ThemeA\img20.jpg",
    ] {
        let p = PathBuf::from(fallback);
        if p.is_file() {
            out.push(p);
        }
    }

    out
}

/// Bilinearly downscales an RGB888 buffer to fit inside `max_w x max_h`
/// while preserving aspect ratio, and encodes it as a compact JPEG.
pub fn resize_rgb_to_jpeg(
    rgb: &[u8],
    sw: usize,
    sh: usize,
    max_w: u32,
    max_h: u32,
) -> Option<Vec<u8>> {
    if sw == 0 || sh == 0 || rgb.len() < sw.saturating_mul(sh).saturating_mul(3) {
        return None;
    }

    let mw = max_w.max(16) as usize;
    let mh = max_h.max(16) as usize;
    let (dw, dh) = if sw <= mw && sh <= mh {
        (sw, sh)
    } else {
        let scale_w = mw as f64 / sw as f64;
        let scale_h = mh as f64 / sh as f64;
        let s = scale_w.min(scale_h);
        (
            ((sw as f64 * s).round() as usize).clamp(1, mw),
            ((sh as f64 * s).round() as usize).clamp(1, mh),
        )
    };

    let dst_rgb: Vec<u8> = if dw == sw && dh == sh {
        rgb[..sw * sh * 3].to_vec()
    } else {
        let mut out = vec![0u8; dw * dh * 3];
        let x_ratio = (sw as f64) / (dw as f64);
        let y_ratio = (sh as f64) / (dh as f64);
        for y in 0..dh {
            let fy = ((y as f64 + 0.5) * y_ratio - 0.5).clamp(0.0, (sh - 1) as f64);
            let y0 = fy.floor() as usize;
            let y1 = (y0 + 1).min(sh - 1);
            let wy = fy - y0 as f64;
            let wy0 = 1.0 - wy;
            let row0 = y0 * sw * 3;
            let row1 = y1 * sw * 3;
            let dst_row = y * dw * 3;
            for x in 0..dw {
                let fx = ((x as f64 + 0.5) * x_ratio - 0.5).clamp(0.0, (sw - 1) as f64);
                let x0 = fx.floor() as usize;
                let x1 = (x0 + 1).min(sw - 1);
                let wx = fx - x0 as f64;
                let wx0 = 1.0 - wx;
                let i00 = row0 + x0 * 3;
                let i01 = row0 + x1 * 3;
                let i10 = row1 + x0 * 3;
                let i11 = row1 + x1 * 3;
                let d = dst_row + x * 3;
                for c in 0..3 {
                    let top = rgb[i00 + c] as f64 * wx0 + rgb[i01 + c] as f64 * wx;
                    let bot = rgb[i10 + c] as f64 * wx0 + rgb[i11 + c] as f64 * wx;
                    out[d + c] = (top * wy0 + bot * wy).round().clamp(0.0, 255.0) as u8;
                }
            }
        }
        out
    };

    let mut jpeg_out = Vec::with_capacity(32 * 1024);
    let enc = JpegEnc::new(&mut jpeg_out, THUMB_JPEG_QUALITY);
    enc.encode(&dst_rgb, dw as u16, dh as u16, ColorType::Rgb)
        .ok()?;
    Some(jpeg_out)
}

/// Decodes a JPEG image, bilinearly downscales it to fit inside `max_w x max_h`
/// while preserving aspect ratio, and re-encodes as a compact RGB JPEG.
pub fn resize_jpeg_bytes(raw: &[u8], max_w: u32, max_h: u32) -> Option<Vec<u8>> {
    if raw.len() < 4 || raw[0] != 0xFF || raw[1] != 0xD8 {
        return None;
    }
    let opts = DecoderOptions::default().jpeg_set_out_colorspace(ColorSpace::RGB);
    let mut dec = JpegDecoder::new_with_options(raw, opts);
    let rgb = dec.decode().ok()?;
    let info = dec.info()?;
    resize_rgb_to_jpeg(&rgb, info.width as usize, info.height as usize, max_w, max_h)
}

fn is_image_ext(path: &Path) -> bool {
    let ext = path
        .extension()
        .and_then(|s| s.to_str())
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_default();
    matches!(
        ext.as_str(),
        "jpg" | "jpeg" | "png" | "gif" | "bmp" | "webp" | "tif" | "tiff"
    )
}

fn is_video_ext(path: &Path) -> bool {
    let ext = path
        .extension()
        .and_then(|s| s.to_str())
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_default();
    matches!(
        ext.as_str(),
        "mp4" | "m4v" | "mov" | "mkv" | "wmv" | "avi" | "webm"
    )
}

/// Extracts active wallpaper file paths from Wallpaper Engine's `config.json`.
/// Orders the preferred Windows user first (if given), then sorts monitors with `Monitor0` first.
pub fn extract_we_wallpaper_paths_from_config_json(
    cfg_json: &str,
    preferred_user: Option<&str>,
) -> Vec<String> {
    let root: Value = match serde_json::from_str(cfg_json) {
        Ok(v) => v,
        Err(_) => return Vec::new(),
    };
    let Some(obj) = root.as_object() else {
        return Vec::new();
    };

    // Collect top-level user sections (skip metadata keys starting with '?').
    let mut user_entries: Vec<(u8, SystemTime, &str, &Value)> = Vec::new();
    let pref_lower = preferred_user
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty() && s != "system" && !s.ends_with('$'));

    for (key, val) in obj {
        if key.starts_with('?') || !val.is_object() {
            continue;
        }
        let is_pref = pref_lower
            .as_deref()
            .map(|p| key.eq_ignore_ascii_case(p))
            .unwrap_or(false);
        let prio = if is_pref { 0u8 } else { 1u8 };
        // From Session 0, prefer whichever Windows user profile was most recently active.
        let user_mtime = std::fs::metadata(
            PathBuf::from(r"C:\Users")
                .join(key)
                .join("AppData")
                .join("Local"),
        )
        .and_then(|m| m.modified())
        .unwrap_or(SystemTime::UNIX_EPOCH);
        user_entries.push((prio, user_mtime, key.as_str(), val));
    }

    user_entries.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| b.1.cmp(&a.1)).then_with(|| a.2.cmp(b.2)));

    let mut files: Vec<String> = Vec::new();
    for (_, _, _, user_val) in user_entries {
        let wp_cfg = user_val
            .get("general")
            .and_then(|g| g.get("wallpaperconfig"))
            .or_else(|| user_val.get("wallpaperconfig"));
        let Some(selected) = wp_cfg
            .and_then(|w| w.get("selectedwallpapers"))
            .and_then(|s| s.as_object())
        else {
            continue;
        };

        let mut monitors: Vec<(&str, &Value)> = selected
            .iter()
            .map(|(k, v)| (k.as_str(), v))
            .collect();
        monitors.sort_by(|a, b| {
            fn monitor_rank(k: &str) -> u8 {
                if k.eq_ignore_ascii_case("Monitor0") {
                    0
                } else if k.to_ascii_lowercase().starts_with("monitor") {
                    1
                } else {
                    2
                }
            }
            monitor_rank(a.0)
                .cmp(&monitor_rank(b.0))
                .then_with(|| a.0.cmp(b.0))
        });

        for (_, mon_val) in monitors {
            if let Some(f) = mon_val.get("file").and_then(|v| v.as_str()) {
                let trimmed = f.trim();
                if !trimmed.is_empty() && !files.iter().any(|x| x.eq_ignore_ascii_case(trimmed)) {
                    files.push(trimmed.to_string());
                }
            }
            if let Some(items) = mon_val
                .get("playlist")
                .and_then(|p| p.get("items"))
                .and_then(|i| i.as_array())
            {
                for it in items {
                    if let Some(f) = it.as_str() {
                        let trimmed = f.trim();
                        if !trimmed.is_empty()
                            && !files.iter().any(|x| x.eq_ignore_ascii_case(trimmed))
                        {
                            files.push(trimmed.to_string());
                        }
                    }
                }
            }
        }
    }

    files
}

/// Resolves ordered candidate image paths (preview.jpg / preview.png / preview.gif or direct image)
/// for a Wallpaper Engine wallpaper file entry from `config.json`.
fn resolve_we_preview_candidates(raw_wp_path: &str, we_install_dir: &Path) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = Vec::new();
    let mut push_unique = |p: PathBuf| {
        if !out.iter().any(|existing| existing == &p) {
            out.push(p);
        }
    };

    let p = {
        let candidate = PathBuf::from(raw_wp_path);
        if candidate.is_absolute() {
            candidate
        } else {
            we_install_dir.join(candidate)
        }
    };

    if p.is_file() && is_image_ext(&p) {
        push_unique(p.clone());
    }

    let wp_dir = if p.is_dir() {
        Some(p.as_path())
    } else {
        p.parent()
    };

    if let Some(dir) = wp_dir {
        let project_json = dir.join("project.json");
        let mut preview_cand: Option<PathBuf> = None;
        if let Ok(txt) = std::fs::read_to_string(&project_json) {
            if let Ok(v) = serde_json::from_str::<Value>(&txt) {
                // Prefer full-resolution image `file` BEFORE tiny 483x483 Workshop `preview.jpg`!
                if let Some(file) = v.get("file").and_then(|x| x.as_str()) {
                    let file = file.trim();
                    if !file.is_empty() {
                        let cand = dir.join(file);
                        if cand.is_file() && is_image_ext(&cand) {
                            push_unique(cand);
                        }
                    }
                }
                if let Some(prev) = v.get("preview").and_then(|x| x.as_str()) {
                    let prev = prev.trim();
                    if !prev.is_empty() {
                        let cand = dir.join(prev);
                        if cand.is_file() {
                            preview_cand = Some(cand);
                        }
                    }
                }
            }
        }

        // Scan Workshop directory for high-resolution image assets (larger than typical small preview.jpg).
        if let Ok(entries) = std::fs::read_dir(dir) {
            let mut large_imgs: Vec<(u64, PathBuf)> = Vec::new();
            for ent in entries.flatten() {
                let path = ent.path();
                if !path.is_file() || !is_image_ext(&path) {
                    continue;
                }
                let fname = path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("")
                    .to_ascii_lowercase();
                if fname.starts_with("preview.") {
                    continue;
                }
                if let Ok(meta) = ent.metadata() {
                    if meta.len() >= 120 * 1024 && meta.len() <= MAX_WALLPAPER_FILE_BYTES {
                        large_imgs.push((meta.len(), path));
                    }
                }
            }
            large_imgs.sort_by(|a, b| b.0.cmp(&a.0));
            for (_, p) in large_imgs.into_iter().take(2) {
                push_unique(p);
            }
        }

        if let Some(prev) = preview_cand {
            push_unique(prev);
        }

        for name in [
            "preview.jpg",
            "preview.jpeg",
            "preview.png",
            "preview.gif",
            "preview.bmp",
        ] {
            let cand = dir.join(name);
            if cand.is_file() {
                push_unique(cand);
            }
        }
    }

    out
}

fn read_u32_le(buf: &[u8], off: &mut usize) -> Option<u32> {
    if *off + 4 > buf.len() {
        return None;
    }
    let v = u32::from_le_bytes([buf[*off], buf[*off + 1], buf[*off + 2], buf[*off + 3]]);
    *off += 4;
    Some(v)
}

fn read_cstr_tag<'a>(buf: &'a [u8], off: &mut usize) -> Option<&'a [u8]> {
    let rest = buf.get(*off..)?;
    let nul = rest.iter().position(|&b| b == 0)?;
    if nul > 32 {
        return None;
    }
    let tag = &rest[..nul];
    *off += nul + 1;
    Some(tag)
}

/// Parses an unencrypted Wallpaper Engine `PKGVxxxx` archive into `(path, data)` entry slices.
pub fn parse_we_pkg_entries(pkg: &[u8]) -> Vec<(&str, &[u8])> {
    let mut off = 0usize;
    let Some(magic_len) = read_u32_le(pkg, &mut off).map(|v| v as usize) else {
        return Vec::new();
    };
    if magic_len < 4 || magic_len > 32 || off + magic_len > pkg.len() {
        return Vec::new();
    }
    if !pkg[off..off + magic_len].starts_with(b"PKGV") {
        return Vec::new();
    }
    off += magic_len;
    let Some(count) = read_u32_le(pkg, &mut off).map(|v| v as usize) else {
        return Vec::new();
    };
    if count == 0 || count > 4096 {
        return Vec::new();
    }
    let mut meta: Vec<(&str, usize, usize)> = Vec::with_capacity(count.min(256));
    for _ in 0..count {
        let Some(name_len) = read_u32_le(pkg, &mut off).map(|v| v as usize) else {
            return Vec::new();
        };
        if name_len > 1024 || off + name_len > pkg.len() {
            return Vec::new();
        }
        let Ok(name) = std::str::from_utf8(&pkg[off..off + name_len]) else {
            return Vec::new();
        };
        off += name_len;
        let Some(e_off) = read_u32_le(pkg, &mut off).map(|v| v as usize) else {
            return Vec::new();
        };
        let Some(e_len) = read_u32_le(pkg, &mut off).map(|v| v as usize) else {
            return Vec::new();
        };
        meta.push((name, e_off, e_len));
    }
    let data_start = off;
    let mut out = Vec::with_capacity(meta.len());
    for (name, e_off, e_len) in meta {
        let Some(s) = data_start.checked_add(e_off) else {
            continue;
        };
        let Some(e) = s.checked_add(e_len) else {
            continue;
        };
        if e <= pkg.len() {
            out.push((name, &pkg[s..e]));
        }
    }
    out
}

#[inline]
fn rgb565_to_rgb888(c: u16) -> [u8; 3] {
    let r = (((c >> 11) & 0x1F) as u32 * 255 + 15) / 31;
    let g = (((c >> 5) & 0x3F) as u32 * 255 + 31) / 63;
    let b = ((c & 0x1F) as u32 * 255 + 15) / 31;
    [r as u8, g as u8, b as u8]
}

/// Decodes a BC1 (DXT1, 8 B/block) or BC3 (DXT5, 16 B/block) texture into cropped RGB888.
/// When `require_opaque` is `true`, rejects sprite sheets / puppet atlases that contain >3%
/// transparent pixels/blocks so multi-layer cutout atlases are never returned as wallpapers.
fn decode_dxt_to_rgb(
    data: &[u8],
    tex_w: usize,
    tex_h: usize,
    crop_w: usize,
    crop_h: usize,
    dxt5: bool,
    require_opaque: bool,
) -> Option<(Vec<u8>, usize, usize)> {
    let block_size = if dxt5 { 16usize } else { 8usize };
    let bx_cnt = tex_w.div_ceil(4);
    let by_cnt = tex_h.div_ceil(4);
    if data.len() < bx_cnt.saturating_mul(by_cnt).saturating_mul(block_size) {
        return None;
    }
    let ow = crop_w.min(tex_w);
    let oh = crop_h.min(tex_h);
    if ow == 0 || oh == 0 {
        return None;
    }
    let mut rgb = vec![0u8; ow * oh * 3];
    let mut transp_blocks = 0usize;
    let mut total_blocks = 0usize;
    let mut transp_pixels = 0usize;
    let total_pixels = ow * oh;
    for by in 0..by_cnt {
        if by * 4 >= oh {
            break;
        }
        for bx in 0..bx_cnt {
            if bx * 4 >= ow {
                break;
            }
            let raw_off = (by * bx_cnt + bx) * block_size;
            total_blocks += 1;
            if dxt5 && require_opaque {
                // In BC3/DXT5, bytes 0..2 are the alpha endpoints (alpha0, alpha1).
                // Any fully opaque wallpaper block keeps alpha0 >= 240 && alpha1 >= 240.
                let a0 = data[raw_off];
                let a1 = data[raw_off + 1];
                if a0 < 240 || a1 < 240 {
                    transp_blocks += 1;
                }
            }
            let boff = raw_off + if dxt5 { 8 } else { 0 };
            let c0 = u16::from_le_bytes([data[boff], data[boff + 1]]);
            let c1 = u16::from_le_bytes([data[boff + 2], data[boff + 3]]);
            let p0 = rgb565_to_rgb888(c0);
            let p1 = rgb565_to_rgb888(c1);
            let pal = if c0 > c1 || dxt5 {
                [
                    p0,
                    p1,
                    [
                        ((2 * p0[0] as u16 + p1[0] as u16) / 3) as u8,
                        ((2 * p0[1] as u16 + p1[1] as u16) / 3) as u8,
                        ((2 * p0[2] as u16 + p1[2] as u16) / 3) as u8,
                    ],
                    [
                        ((p0[0] as u16 + 2 * p1[0] as u16) / 3) as u8,
                        ((p0[1] as u16 + 2 * p1[1] as u16) / 3) as u8,
                        ((p0[2] as u16 + 2 * p1[2] as u16) / 3) as u8,
                    ],
                ]
            } else {
                [
                    p0,
                    p1,
                    [
                        ((p0[0] as u16 + p1[0] as u16) / 2) as u8,
                        ((p0[1] as u16 + p1[1] as u16) / 2) as u8,
                        ((p0[2] as u16 + p1[2] as u16) / 2) as u8,
                    ],
                    [0, 0, 0],
                ]
            };
            let bits = u32::from_le_bytes([
                data[boff + 4],
                data[boff + 5],
                data[boff + 6],
                data[boff + 7],
            ]);
            for py in 0..4 {
                let y = by * 4 + py;
                if y >= oh {
                    break;
                }
                for px in 0..4 {
                    let x = bx * 4 + px;
                    if x >= ow {
                        break;
                    }
                    let idx = ((bits >> (2 * (py * 4 + px))) & 3) as usize;
                    if !dxt5 && c0 <= c1 && idx == 3 {
                        transp_pixels += 1;
                    }
                    let d = (y * ow + x) * 3;
                    rgb[d..d + 3].copy_from_slice(&pal[idx]);
                }
            }
        }
    }
    if require_opaque {
        if dxt5 && total_blocks > 0 && transp_blocks * 100 > total_blocks * 3 {
            return None;
        }
        if !dxt5 && total_pixels > 0 && transp_pixels * 100 > total_pixels * 3 {
            return None;
        }
    }
    Some((rgb, ow, oh))
}

fn is_encoded_image_magic(b: &[u8]) -> bool {
    b.len() >= 8
        && (b.starts_with(&[0xFF, 0xD8, 0xFF])
            || b.starts_with(&[0x89, 0x50, 0x4E, 0x47])
            || b.starts_with(b"BM")
            || b.starts_with(b"GIF8")
            || (b.starts_with(b"RIFF") && b.len() >= 12 && &b[8..12] == b"WEBP"))
}

struct ParsedWeTex {
    img_w: usize,
    img_h: usize,
    mip_w: usize,
    mip_h: usize,
    format: u32,
    payload: Vec<u8>,
}

/// Parses a Wallpaper Engine `.tex` (`TEXV`/`TEXI`/`TEXB0001..0004`) mipmap 0 header & payload.
fn parse_we_tex_mip0(tex: &[u8]) -> Option<ParsedWeTex> {
    let mut off = 0usize;
    let texv = read_cstr_tag(tex, &mut off)?;
    if !texv.starts_with(b"TEXV") {
        return None;
    }
    let texi = read_cstr_tag(tex, &mut off)?;
    if !texi.starts_with(b"TEXI") {
        return None;
    }
    let format = read_u32_le(tex, &mut off)?;
    let _flags = read_u32_le(tex, &mut off)?;
    let _tex_w = read_u32_le(tex, &mut off)? as usize;
    let _tex_h = read_u32_le(tex, &mut off)? as usize;
    let img_w = read_u32_le(tex, &mut off)? as usize;
    let img_h = read_u32_le(tex, &mut off)? as usize;
    let _unk = read_u32_le(tex, &mut off)?;
    if img_w == 0 || img_h == 0 || img_w > 16384 || img_h > 16384 {
        return None;
    }

    let texb = read_cstr_tag(tex, &mut off)?;
    if !texb.starts_with(b"TEXB") {
        return None;
    }
    let texb_ver: u32 = std::str::from_utf8(&texb[4..])
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    let image_count = read_u32_le(tex, &mut off)?;
    if image_count == 0 {
        return None;
    }
    if texb_ver >= 3 {
        let _free_image_fmt = read_u32_le(tex, &mut off)?;
    }
    if texb_ver >= 4 {
        let is_video_mp4 = read_u32_le(tex, &mut off)?;
        if is_video_mp4 == 1 {
            return None;
        }
    }
    let mipmap_count = read_u32_le(tex, &mut off)?;
    if mipmap_count == 0 {
        return None;
    }
    let mip_w = read_u32_le(tex, &mut off)? as usize;
    let mip_h = read_u32_le(tex, &mut off)? as usize;
    let (lz4_compressed, decompressed_size) = if texb_ver >= 2 {
        (read_u32_le(tex, &mut off)?, read_u32_le(tex, &mut off)? as usize)
    } else {
        (0, 0)
    };
    let byte_size = read_u32_le(tex, &mut off)? as usize;
    if byte_size == 0 || byte_size > MAX_WE_PKG_ENTRY_BYTES || off + byte_size > tex.len() {
        return None;
    }
    let raw = &tex[off..off + byte_size];
    let payload = if lz4_compressed == 1 {
        if decompressed_size == 0 || decompressed_size > 64 * 1024 * 1024 {
            return None;
        }
        lz4_flex::block::decompress(raw, decompressed_size).ok()?
    } else {
        raw.to_vec()
    };
    Some(ParsedWeTex {
        img_w,
        img_h,
        mip_w: mip_w.max(img_w),
        mip_h: mip_h.max(img_h),
        format,
        payload,
    })
}

fn decode_image_bytes_rgb(bytes: &[u8], require_opaque: bool) -> Option<(Vec<u8>, usize, usize)> {
    if bytes.len() >= 4 && bytes[0] == 0xFF && bytes[1] == 0xD8 {
        let opts = DecoderOptions::default().jpeg_set_out_colorspace(ColorSpace::RGB);
        let mut dec = JpegDecoder::new_with_options(bytes, opts);
        if let Ok(rgb) = dec.decode() {
            if let Some(info) = dec.info() {
                let w = info.width as usize;
                let h = info.height as usize;
                if w > 0 && h > 0 && rgb.len() >= w * h * 3 {
                    return Some((rgb, w, h));
                }
            }
        }
    }
    #[cfg(windows)]
    {
        if let Some(decoded) = win_wallpaper::decode_image_bytes_gdiplus(bytes, require_opaque) {
            return Some(decoded);
        }
    }
    let _ = require_opaque;
    None
}

fn decode_we_tex_to_rgb(tex: &[u8], require_opaque: bool) -> Option<(Vec<u8>, usize, usize)> {
    let parsed = parse_we_tex_mip0(tex)?;
    if is_encoded_image_magic(&parsed.payload) {
        return decode_image_bytes_rgb(&parsed.payload, require_opaque);
    }
    match parsed.format {
        0 => {
            // Uncompressed RGBA8888
            let needed = parsed.mip_w.checked_mul(parsed.mip_h)?.checked_mul(4)?;
            if parsed.payload.len() < needed {
                return None;
            }
            let ow = parsed.img_w.min(parsed.mip_w);
            let oh = parsed.img_h.min(parsed.mip_h);
            let mut rgb = vec![0u8; ow * oh * 3];
            let mut transp = 0usize;
            let total = ow * oh;
            for y in 0..oh {
                let srow = y * parsed.mip_w * 4;
                let drow = y * ow * 3;
                for x in 0..ow {
                    let s = srow + x * 4;
                    let d = drow + x * 3;
                    if parsed.payload[s + 3] < 245 {
                        transp += 1;
                    }
                    rgb[d] = parsed.payload[s];
                    rgb[d + 1] = parsed.payload[s + 1];
                    rgb[d + 2] = parsed.payload[s + 2];
                }
            }
            if require_opaque && total > 0 && transp * 100 > total * 3 {
                return None;
            }
            Some((rgb, ow, oh))
        }
        4 => decode_dxt_to_rgb(
            &parsed.payload,
            parsed.mip_w,
            parsed.mip_h,
            parsed.img_w,
            parsed.img_h,
            true,
            require_opaque,
        ),
        7 => decode_dxt_to_rgb(
            &parsed.payload,
            parsed.mip_w,
            parsed.mip_h,
            parsed.img_w,
            parsed.img_h,
            false,
            require_opaque,
        ),
        _ => None,
    }
}

fn is_aux_tex_path(lower: &str) -> bool {
    lower.contains("/masks/")
        || lower.contains("\\masks\\")
        || lower.contains("mask_")
        || lower.contains("/particles/")
        || lower.contains("particle")
        || lower.contains("/presets/")
        || lower.contains("noise")
        || lower.contains("normal")
        || lower.contains("flowmap")
        || lower.contains("lightmap")
        || lower.contains("opacity")
}

/// Checks whether a Wallpaper Engine `scene.json` uses puppet/skeletal animation or multi-layer
/// compositing (in which case raw `.tex` extraction would yield a disassembled sprite sheet
/// instead of the composited wallpaper!).
/// Returns `(is_composite_or_puppet, primary_model_path)`.
fn analyze_scene_json(scene_json_bytes: &[u8]) -> (bool, Option<String>) {
    let Ok(raw_txt) = std::str::from_utf8(scene_json_bytes) else {
        return (false, None);
    };
    let txt = raw_txt.trim_start_matches('\u{feff}');
    let lower = txt.to_ascii_lowercase();
    if lower.contains("\"puppet\"")
        || lower.contains("\"bones\"")
        || lower.contains("\"animationlayers\"")
        || lower.contains("\"skeleton\"")
        || lower.contains("\"spine\"")
    {
        return (true, None);
    }
    if let Ok(v) = serde_json::from_str::<Value>(txt) {
        if let Some(objs) = v.get("objects").and_then(|x| x.as_array()) {
            let mut img_layers = 0usize;
            let mut primary_model: Option<String> = None;
            for obj in objs {
                if obj.get("puppet").is_some() || obj.get("bones").is_some() {
                    return (true, None);
                }
                if let Some(img) = obj.get("image").and_then(|x| x.as_str()) {
                    let il = img.replace('\\', "/").to_ascii_lowercase();
                    if il.contains("presets/")
                        || il.contains("particles/")
                        || il.contains("effects/")
                        || il.contains("models/util/")
                        || il.starts_with("util/")
                    {
                        continue;
                    }
                    img_layers += 1;
                    if primary_model.is_none() {
                        primary_model = Some(img.replace('\\', "/"));
                    }
                }
            }
            if img_layers >= 2 {
                return (true, None);
            }
            return (false, primary_model);
        }
    }
    (false, None)
}

#[cfg(test)]
fn scene_json_is_composite_or_puppet(scene_json_bytes: &[u8]) -> bool {
    analyze_scene_json(scene_json_bytes).0
}

fn resolve_primary_tex_from_model_lookup<'a, F>(
    primary_model: &str,
    mut read_entry: F,
) -> Option<String>
where
    F: FnMut(&str) -> Option<Vec<u8>>,
{
    let model_bytes = read_entry(primary_model)?;
    let model_txt = std::str::from_utf8(&model_bytes)
        .ok()?
        .trim_start_matches('\u{feff}');
    let model_val: Value = serde_json::from_str(model_txt).ok()?;
    let mat_path = model_val
        .get("material")
        .and_then(|v| v.as_str())?
        .replace('\\', "/");
    let mat_bytes = read_entry(&mat_path)?;
    let mat_txt = std::str::from_utf8(&mat_bytes)
        .ok()?
        .trim_start_matches('\u{feff}');
    let mat_val: Value = serde_json::from_str(mat_txt).ok()?;
    let passes = mat_val.get("passes").and_then(|v| v.as_array())?;
    for pass in passes {
        if let Some(textures) = pass.get("textures").and_then(|v| v.as_array()) {
            for t in textures {
                if let Some(ts) = t.as_str() {
                    let clean = ts.trim().replace('\\', "/");
                    if clean.is_empty() {
                        continue;
                    }
                    let mut cand = if clean.to_ascii_lowercase().starts_with("materials/") {
                        clean
                    } else {
                        format!("materials/{clean}")
                    };
                    if !cand.to_ascii_lowercase().ends_with(".tex") {
                        cand.push_str(".tex");
                    }
                    return Some(cand);
                }
            }
        }
    }
    None
}

/// Extracts a single-layer opaque full-resolution background texture from `scene.pkg` bytes.
/// Returns `None` for puppet/Live2D/multi-layer scenes so they cleanly fall through to live
/// composited desktop window capture!
pub(crate) fn extract_single_opaque_we_pkg_rgb(pkg: &[u8]) -> Option<(Vec<u8>, usize, usize)> {
    let entries = parse_we_pkg_entries(pkg);
    if entries.is_empty() {
        return None;
    }

    let mut primary_model: Option<String> = None;
    for (name, data) in &entries {
        if name.eq_ignore_ascii_case("scene.json") {
            let (is_comp, model) = analyze_scene_json(data);
            if is_comp {
                tracing::debug!("wallpaper: scene.pkg is multi-layer/puppet composite, skipping raw .tex extraction");
                return None;
            }
            primary_model = model;
            break;
        }
    }

    // If scene.json points to a single active model, follow model -> material -> exact .tex!
    // This cleanly handles day/night multi-variant .pkg archives without guessing.
    if let Some(ref model_path) = primary_model {
        let target_tex = resolve_primary_tex_from_model_lookup(model_path, |want| {
            let want_norm = want.replace('\\', "/");
            entries
                .iter()
                .find(|(n, _)| n.replace('\\', "/").eq_ignore_ascii_case(&want_norm))
                .map(|(_, d)| d.to_vec())
        });
        if let Some(tex_path) = target_tex {
            if let Some((name, data)) = entries
                .iter()
                .find(|(n, _)| n.replace('\\', "/").eq_ignore_ascii_case(&tex_path))
            {
                if let Some((rgb, sw, sh)) = decode_we_tex_to_rgb(data, true) {
                    if sw >= 640 && sh >= 360 {
                        tracing::debug!(
                            tex = *name,
                            width = sw,
                            height = sh,
                            "wallpaper: extracted exact scene.json primary texture from scene.pkg"
                        );
                        return Some((rgb, sw, sh));
                    }
                }
            }
        }
    }

    let mut large_tex_count = 0usize;
    let mut cands: Vec<(u64, &str, &[u8])> = Vec::new();
    for (name, data) in entries {
        let lower = name.to_ascii_lowercase();
        if !lower.ends_with(".tex") || is_aux_tex_path(&lower) {
            continue;
        }
        if let Some(hdr) = parse_we_tex_mip0(data) {
            if hdr.img_w >= 512 && hdr.img_h >= 288 {
                large_tex_count += 1;
            }
            if hdr.img_w < 640 || hdr.img_h < 360 {
                continue;
            }
            let area = (hdr.img_w as u64) * (hdr.img_h as u64);
            let wide_bonus = if hdr.img_w * 10 >= hdr.img_h * 13 { 2u64 } else { 1u64 };
            cands.push((area.saturating_mul(wide_bonus), name, data));
        }
    }
    // Multiple large non-mask textures indicate a multi-layer / sprite-atlas scene -> use live capture!
    if large_tex_count >= 2 {
        tracing::debug!(
            large_tex_count,
            "wallpaper: scene.pkg has multiple large textures (multi-layer), skipping raw .tex extraction"
        );
        return None;
    }
    cands.sort_by(|a, b| b.0.cmp(&a.0));

    for (_, name, data) in cands.into_iter().take(2) {
        if let Some((rgb, sw, sh)) = decode_we_tex_to_rgb(data, true) {
            tracing::debug!(
                tex = name,
                width = sw,
                height = sh,
                "wallpaper: extracted opaque single-layer texture from Wallpaper Engine scene.pkg"
            );
            return Some((rgb, sw, sh));
        }
    }
    None
}

struct StreamPkgEntry {
    name: String,
    offset: u64,
    len: usize,
}

fn read_u32_le_reader<R: std::io::Read>(r: &mut R) -> Option<u32> {
    let mut b = [0u8; 4];
    r.read_exact(&mut b).ok()?;
    Some(u32::from_le_bytes(b))
}

/// Stream-reads ONLY the PKGV directory table, `scene.json`, model/material JSON, and the single
/// target `.tex` from disk — supports huge (>64MB, up to 1GB) `.pkg` files with minimal RAM!
fn extract_single_opaque_we_pkg_file_rgb(pkg_path: &Path) -> Option<(Vec<u8>, usize, usize)> {
    use std::io::{Read, Seek, SeekFrom};

    let meta = std::fs::metadata(pkg_path).ok()?;
    let file_len = meta.len();
    if !meta.is_file() || file_len < 64 || file_len > MAX_WE_PKG_BYTES {
        return None;
    }
    // Small archives (<16MB) are fast to read in one shot and share the exact slice path.
    if file_len <= 16 * 1024 * 1024 {
        let pkg = std::fs::read(pkg_path).ok()?;
        return extract_single_opaque_we_pkg_rgb(&pkg);
    }

    let mut f = std::fs::File::open(pkg_path).ok()?;
    let magic_len = read_u32_le_reader(&mut f)? as usize;
    if !(4..=32).contains(&magic_len) {
        return None;
    }
    let mut magic = vec![0u8; magic_len];
    f.read_exact(&mut magic).ok()?;
    if !magic.starts_with(b"PKGV") {
        return None;
    }
    let count = read_u32_le_reader(&mut f)? as usize;
    if count == 0 || count > 4096 {
        return None;
    }
    let mut raw_entries: Vec<(String, u64, usize)> = Vec::with_capacity(count.min(256));
    for _ in 0..count {
        let name_len = read_u32_le_reader(&mut f)? as usize;
        if name_len > 1024 {
            return None;
        }
        let mut nb = vec![0u8; name_len];
        f.read_exact(&mut nb).ok()?;
        let name = String::from_utf8(nb).ok()?;
        let e_off = read_u32_le_reader(&mut f)? as u64;
        let e_len = read_u32_le_reader(&mut f)? as usize;
        raw_entries.push((name, e_off, e_len));
    }
    let data_start = f.stream_position().ok()?;
    let mut entries: Vec<StreamPkgEntry> = Vec::with_capacity(raw_entries.len());
    for (name, e_off, e_len) in raw_entries {
        let Some(abs_off) = data_start.checked_add(e_off) else {
            continue;
        };
        if abs_off.saturating_add(e_len as u64) <= file_len {
            entries.push(StreamPkgEntry {
                name,
                offset: abs_off,
                len: e_len,
            });
        }
    }

    let read_entry = |file: &mut std::fs::File, ent: &StreamPkgEntry, max_bytes: usize| -> Option<Vec<u8>> {
        if ent.len == 0 || ent.len > max_bytes {
            return None;
        }
        file.seek(SeekFrom::Start(ent.offset)).ok()?;
        let mut buf = vec![0u8; ent.len];
        file.read_exact(&mut buf).ok()?;
        Some(buf)
    };

    let mut primary_model: Option<String> = None;
    if let Some(sj) = entries.iter().find(|e| e.name.eq_ignore_ascii_case("scene.json")) {
        if let Some(sj_bytes) = read_entry(&mut f, sj, 4 * 1024 * 1024) {
            let (is_comp, model) = analyze_scene_json(&sj_bytes);
            if is_comp {
                tracing::debug!("wallpaper: large scene.pkg is multi-layer/puppet composite, skipping raw .tex extraction");
                return None;
            }
            primary_model = model;
        }
    }

    if let Some(ref model_path) = primary_model {
        let target_tex = resolve_primary_tex_from_model_lookup(model_path, |want| {
            let want_norm = want.replace('\\', "/");
            let ent = entries
                .iter()
                .find(|e| e.name.replace('\\', "/").eq_ignore_ascii_case(&want_norm))?;
            read_entry(&mut f, ent, 2 * 1024 * 1024)
        });
        if let Some(tex_path) = target_tex {
            if let Some(ent) = entries
                .iter()
                .find(|e| e.name.replace('\\', "/").eq_ignore_ascii_case(&tex_path))
            {
                if let Some(tex_bytes) = read_entry(&mut f, ent, MAX_WE_PKG_ENTRY_BYTES) {
                    if let Some((rgb, sw, sh)) = decode_we_tex_to_rgb(&tex_bytes, true) {
                        if sw >= 640 && sh >= 360 {
                            tracing::debug!(
                                tex = %ent.name,
                                width = sw,
                                height = sh,
                                "wallpaper: stream-extracted exact scene.json primary texture from large scene.pkg"
                            );
                            return Some((rgb, sw, sh));
                        }
                    }
                }
            }
        }
    }

    // Fallback when scene.json didn't point to a material: inspect small TEX headers only.
    let mut large_tex_count = 0usize;
    let mut cands: Vec<(u64, usize)> = Vec::new();
    for (idx, ent) in entries.iter().enumerate() {
        let lower = ent.name.to_ascii_lowercase();
        if !lower.ends_with(".tex") || is_aux_tex_path(&lower) || ent.len > MAX_WE_PKG_ENTRY_BYTES {
            continue;
        }
        if f.seek(SeekFrom::Start(ent.offset)).is_err() {
            continue;
        }
        let mut hdr = [0u8; 64];
        let n = ent.len.min(hdr.len());
        if f.read_exact(&mut hdr[..n]).is_err() {
            continue;
        }
        let mut off = 0usize;
        let Some(texv) = read_cstr_tag(&hdr[..n], &mut off) else { continue; };
        if !texv.starts_with(b"TEXV") { continue; }
        let Some(texi) = read_cstr_tag(&hdr[..n], &mut off) else { continue; };
        if !texi.starts_with(b"TEXI") { continue; }
        let _fmt = read_u32_le(&hdr[..n], &mut off);
        let _flags = read_u32_le(&hdr[..n], &mut off);
        let _tw = read_u32_le(&hdr[..n], &mut off);
        let _th = read_u32_le(&hdr[..n], &mut off);
        let Some(iw) = read_u32_le(&hdr[..n], &mut off).map(|v| v as usize) else { continue; };
        let Some(ih) = read_u32_le(&hdr[..n], &mut off).map(|v| v as usize) else { continue; };
        if iw >= 512 && ih >= 288 {
            large_tex_count += 1;
        }
        if iw < 640 || ih < 360 || iw > 16384 || ih > 16384 {
            continue;
        }
        let area = (iw as u64) * (ih as u64);
        let wide_bonus = if iw * 10 >= ih * 13 { 2u64 } else { 1u64 };
        cands.push((area.saturating_mul(wide_bonus), idx));
    }
    if large_tex_count >= 2 {
        return None;
    }
    cands.sort_by(|a, b| b.0.cmp(&a.0));
    for (_, idx) in cands.into_iter().take(2) {
        let ent = &entries[idx];
        if let Some(tex_bytes) = read_entry(&mut f, ent, MAX_WE_PKG_ENTRY_BYTES) {
            if let Some((rgb, sw, sh)) = decode_we_tex_to_rgb(&tex_bytes, true) {
                return Some((rgb, sw, sh));
            }
        }
    }
    None
}

/// Extracts the highest-resolution opaque single-layer background texture from a Wallpaper Engine
/// `scene.pkg` into a crisp aspect-preserving JPEG (icon-free, works in Session 0 & Session 1).
/// Automatically returns `None` for Live2D/Puppet/multi-layer scenes so live capture is used instead!
pub fn extract_best_we_pkg_jpeg(pkg_path: &Path, max_w: u32, max_h: u32) -> Option<Vec<u8>> {
    let (rgb, sw, sh) = extract_single_opaque_we_pkg_file_rgb(pkg_path)?;
    resize_rgb_to_jpeg(&rgb, sw, sh, max_w, max_h)
}

/// Checks that a captured BGRA frame is neither pitch-black nor a flat uniform color.
fn is_non_blank_bgra_frame(bgra: &[u8], width: usize, height: usize) -> bool {
    if width < 16 || height < 16 || bgra.len() < width * height * 4 {
        return false;
    }
    let cols = 16usize;
    let rows = 9usize;
    let mut min_luma = 255u8;
    let mut max_luma = 0u8;
    let mut bright_hits = 0usize;
    let mut sum_rgb = [0u64; 3];
    let mut count = 0u64;

    for r in 0..rows {
        let y = ((r * 2 + 1) * height) / (rows * 2);
        for c in 0..cols {
            let x = ((c * 2 + 1) * width) / (cols * 2);
            let idx = (y * width + x) * 4;
            let b = bgra[idx];
            let g = bgra[idx + 1];
            let red = bgra[idx + 2];
            let luma = ((red as u32 * 77 + g as u32 * 150 + b as u32 * 29) >> 8) as u8;
            if luma < min_luma {
                min_luma = luma;
            }
            if luma > max_luma {
                max_luma = luma;
            }
            if luma >= 10 {
                bright_hits += 1;
            }
            sum_rgb[0] += red as u64;
            sum_rgb[1] += g as u64;
            sum_rgb[2] += b as u64;
            count += 1;
        }
    }

    if count == 0 || bright_hits < 4 {
        return false;
    }
    // Reject pure solid-color frames (e.g. blank GDI surface or solid black/grey backdrop).
    if max_luma.saturating_sub(min_luma) >= 8 {
        return true;
    }
    // Even a low-contrast scene with noticeable color channel difference is acceptable if non-dark.
    let avg_r = (sum_rgb[0] / count) as i32;
    let avg_g = (sum_rgb[1] / count) as i32;
    let avg_b = (sum_rgb[2] / count) as i32;
    (avg_r - avg_g).abs() >= 10 || (avg_g - avg_b).abs() >= 10 || (avg_r - avg_b).abs() >= 10
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct RectI32 {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

/// Computes the `(cx, cy, cw, ch)` crop rectangle within `parent_rc` that extracts
/// the Wallpaper Engine window `we_rc`, automatically clamping to `primary_mon_rc`
/// when Wallpaper Engine is in multi-monitor "Stretch" mode and correctly translating
/// negative virtual-desktop coordinates (`SM_XVIRTUALSCREEN < 0` / `SM_YVIRTUALSCREEN < 0`).
pub(crate) fn compute_monitor_crop_rect(
    parent_rc: RectI32,
    we_rc: RectI32,
    primary_mon_rc: Option<RectI32>,
) -> Option<(usize, usize, usize, usize)> {
    let pw = parent_rc.right.checked_sub(parent_rc.left)?;
    let ph = parent_rc.bottom.checked_sub(parent_rc.top)?;
    if pw <= 0 || ph <= 0 || pw > 16384 || ph > 16384 {
        return None;
    }

    let mut target = we_rc;
    if let Some(mon) = primary_mon_rc {
        let mon_w = mon.right - mon.left;
        let mon_h = mon.bottom - mon.top;
        let we_w = we_rc.right - we_rc.left;
        let we_h = we_rc.bottom - we_rc.top;
        if mon_w >= 320
            && mon_h >= 240
            && (we_w > mon_w.saturating_mul(11) / 10 || we_h > mon_h.saturating_mul(11) / 10)
        {
            let il = we_rc.left.max(mon.left);
            let it = we_rc.top.max(mon.top);
            let ir = we_rc.right.min(mon.right);
            let ib = we_rc.bottom.min(mon.bottom);
            if ir - il >= mon_w / 2 && ib - it >= mon_h / 2 {
                target = RectI32 {
                    left: il,
                    top: it,
                    right: ir,
                    bottom: ib,
                };
            }
        }
    }

    let cl = target.left.max(parent_rc.left);
    let ct = target.top.max(parent_rc.top);
    let cr = target.right.min(parent_rc.right);
    let cb = target.bottom.min(parent_rc.bottom);
    let cw = cr - cl;
    let ch = cb - ct;
    if cw < 64 || ch < 64 {
        return None;
    }
    let cx = (cl - parent_rc.left) as usize;
    let cy = (ct - parent_rc.top) as usize;
    Some((cx, cy, cw as usize, ch as usize))
}

#[cfg(windows)]
mod win_wallpaper {
    use super::*;
    use std::ffi::c_void;
    use std::os::windows::ffi::OsStrExt;
    use std::sync::{Mutex, OnceLock};

    use windows::core::{GUID, PCSTR, PCWSTR, PROPVARIANT, PWSTR};
    use windows::Win32::Foundation::{BOOL, CloseHandle, HANDLE, HWND, LPARAM, POINT, RECT, WPARAM};
    use windows::Win32::Graphics::Gdi::{
        BI_RGB, BITMAPINFO, BITMAPINFOHEADER, CreateCompatibleDC, CreateDIBSection, DeleteDC,
        DeleteObject, DIB_RGB_COLORS, GetDC, GetMonitorInfoW, HGDIOBJ, MonitorFromPoint,
        ReleaseDC, SelectObject, MONITORINFO, MONITOR_DEFAULTTOPRIMARY,
    };
    use windows::Win32::Media::MediaFoundation::{
        IMFAttributes, IMFSourceReader, MFCreateAttributes, MFCreateMediaType,
        MFCreateSourceReaderFromURL, MFMediaType_Video, MFStartup, MFVideoFormat_RGB32,
        MF_MT_DEFAULT_STRIDE, MF_MT_FRAME_SIZE, MF_MT_MAJOR_TYPE, MF_MT_SUBTYPE,
        MF_SOURCE_READER_ENABLE_VIDEO_PROCESSING, MF_SOURCE_READER_FIRST_VIDEO_STREAM, MF_VERSION,
    };
    use windows::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_MULTITHREADED};
    use windows::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W,
        TH32CS_SNAPPROCESS,
    };
    use windows::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress, LoadLibraryW};
    use windows::Win32::System::Threading::{
        OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_WIN32,
        PROCESS_QUERY_LIMITED_INFORMATION,
    };
    use windows::Win32::UI::HiDpi::{
        SetProcessDpiAwarenessContext, SetThreadDpiAwarenessContext, DPI_AWARENESS_CONTEXT,
        DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        EnumChildWindows, EnumWindows, GetClassNameW, GetWindowRect, GetWindowThreadProcessId,
        IsWindowVisible, SendMessageTimeoutW, SMTO_ABORTIFHUNG,
    };

    /// Temporarily switches the calling thread to `PER_MONITOR_AWARE_V2` so `GetWindowRect`,
    /// `GetMonitorInfoW`, and `PrintWindow` operate in exact 1:1 physical pixels on any DPI
    /// scaling (125% / 150% / 175% / 200% / mixed multi-monitor), preventing top-left cropping!
    struct PerMonitorDpiScope {
        prev: DPI_AWARENESS_CONTEXT,
    }

    impl PerMonitorDpiScope {
        fn enter() -> Self {
            unsafe {
                let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
                let prev = SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
                Self { prev }
            }
        }
    }

    impl Drop for PerMonitorDpiScope {
        fn drop(&mut self) {
            if !self.prev.is_invalid() {
                unsafe {
                    let _ = SetThreadDpiAwarenessContext(self.prev);
                }
            }
        }
    }

    fn primary_monitor_rect() -> Option<RectI32> {
        unsafe {
            let hmon = MonitorFromPoint(POINT { x: 0, y: 0 }, MONITOR_DEFAULTTOPRIMARY);
            if hmon.is_invalid() {
                return None;
            }
            let mut mi = MONITORINFO {
                cbSize: std::mem::size_of::<MONITORINFO>() as u32,
                ..Default::default()
            };
            if GetMonitorInfoW(hmon, &mut mi).as_bool() {
                Some(RectI32 {
                    left: mi.rcMonitor.left,
                    top: mi.rcMonitor.top,
                    right: mi.rcMonitor.right,
                    bottom: mi.rcMonitor.bottom,
                })
            } else {
                None
            }
        }
    }

    #[derive(Default)]
    struct IconProbe {
        def_view_visible: bool,
        list_view: HWND,
    }

    unsafe extern "system" fn enum_icon_probe_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
        let probe = &mut *(lparam.0 as *mut IconProbe);
        let mut cls = [0u16; 64];
        let n = GetClassNameW(hwnd, &mut cls);
        if n > 0 {
            let name = String::from_utf16_lossy(&cls[..n as usize]);
            if name == "SHELLDLL_DefView" {
                if IsWindowVisible(hwnd).as_bool() {
                    probe.def_view_visible = true;
                }
            } else if name == "SysListView32" && probe.list_view.0.is_null() {
                probe.list_view = hwnd;
            }
        }
        BOOL(1)
    }

    /// Returns `true` when `parent` (e.g. Win11 24H2/25H2 `Progman`) hosts a visible
    /// `SHELLDLL_DefView` with >= 1 desktop icon — meaning `PrintWindow(parent)` would bake
    /// desktop icons on top of the wallpaper.
    /// Returns `false` on Win10 / Win11 <= 23H2 separate `WorkerW`, or whenever desktop icons
    /// are hidden or empty!
    fn parent_has_visible_desktop_icons(parent: HWND) -> bool {
        if parent.0.is_null() {
            return false;
        }
        let mut probe = IconProbe::default();
        unsafe {
            let _ = EnumChildWindows(
                parent,
                Some(enum_icon_probe_proc),
                LPARAM((&mut probe as *mut IconProbe) as isize),
            );
            if !probe.def_view_visible {
                return false;
            }
            if probe.list_view.0.is_null() || !IsWindowVisible(probe.list_view).as_bool() {
                return false;
            }
            const LVM_GETITEMCOUNT: u32 = 0x1004;
            let mut count: usize = 0;
            let ok = SendMessageTimeoutW(
                probe.list_view,
                LVM_GETITEMCOUNT,
                WPARAM(0),
                LPARAM(0),
                SMTO_ABORTIFHUNG,
                300,
                Some(&mut count),
            );
            // If Explorer timed out while SHELLDLL_DefView is visible, err on the side of
            // avoiding desktop icons.
            ok.0 == 0 || count > 0
        }
    }

    static MF_INIT: OnceLock<bool> = OnceLock::new();

    /// Decodes a clean, full-resolution, icon-free frame from a Wallpaper Engine video file
    /// (`.mp4` / `.m4v` / `.mov` / `.mkv` / `.wmv` / `.avi` / `.webm`) using built-in Windows
    /// Media Foundation (`MFCreateSourceReaderFromURL` -> `MFVideoFormat_RGB32`).
    /// Works identically in Session 0 Windows Service and Session 1 interactive mode!
    pub fn decode_video_frame_rgb_mf(path: &Path) -> Option<(Vec<u8>, usize, usize)> {
        let meta = std::fs::metadata(path).ok()?;
        if !meta.is_file() || meta.len() < 512 {
            return None;
        }
        unsafe {
            let co_hr = CoInitializeEx(None, COINIT_MULTITHREADED);
            let need_co_uninit = co_hr.is_ok();
            struct CoGuard(bool);
            impl Drop for CoGuard {
                fn drop(&mut self) {
                    if self.0 {
                        unsafe { CoUninitialize() };
                    }
                }
            }
            let _co_guard = CoGuard(need_co_uninit);

            let mf_ok = *MF_INIT.get_or_init(|| MFStartup(MF_VERSION, 0).is_ok());
            if !mf_ok {
                return None;
            }

            let mut attrs_opt: Option<IMFAttributes> = None;
            MFCreateAttributes(&mut attrs_opt, 1).ok()?;
            let attrs = attrs_opt?;
            let _ = attrs.SetUINT32(&MF_SOURCE_READER_ENABLE_VIDEO_PROCESSING, 1);

            let wide = path_wide_null(path);
            let reader: IMFSourceReader =
                MFCreateSourceReaderFromURL(PCWSTR(wide.as_ptr()), &attrs).ok()?;

            let out_mt = MFCreateMediaType().ok()?;
            out_mt.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video).ok()?;
            out_mt.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_RGB32).ok()?;
            reader
                .SetCurrentMediaType(MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32, None, &out_mt)
                .ok()?;

            let cur_mt = reader
                .GetCurrentMediaType(MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32)
                .ok()?;
            let frame_size = cur_mt.GetUINT64(&MF_MT_FRAME_SIZE).ok()?;
            let w = (frame_size >> 32) as usize;
            let h = (frame_size & 0xFFFF_FFFF) as usize;
            if w < 64 || h < 64 || w > 8192 || h > 8192 {
                return None;
            }
            let default_stride = cur_mt
                .GetUINT32(&MF_MT_DEFAULT_STRIDE)
                .map(|s| s as i32)
                .unwrap_or((w * 4) as i32);

            // Try seeking to 1.0s to skip black fade-in intros; ignore failure for short loops.
            let seek_pos = PROPVARIANT::from(10_000_000i64);
            let _ = reader.SetCurrentPosition(&GUID::zeroed(), &seek_pos);

            let mut first_rgb: Option<Vec<u8>> = None;
            for _ in 0..10 {
                let mut stream_flags = 0u32;
                let mut sample_opt = None;
                if reader
                    .ReadSample(
                        MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32,
                        0,
                        None,
                        Some(&mut stream_flags),
                        None,
                        Some(&mut sample_opt),
                    )
                    .is_err()
                {
                    break;
                }
                let Some(sample) = sample_opt else {
                    if (stream_flags & 2) != 0 {
                        // MF_SOURCE_READERF_ENDOFSTREAM
                        break;
                    }
                    continue;
                };
                let Ok(buf) = sample.ConvertToContiguousBuffer() else {
                    continue;
                };
                let mut data_ptr: *mut u8 = std::ptr::null_mut();
                let mut cur_len: u32 = 0;
                if buf.Lock(&mut data_ptr, None, Some(&mut cur_len)).is_err() || data_ptr.is_null() {
                    continue;
                }
                let raw_stride = default_stride.unsigned_abs() as usize;
                let row_stride = raw_stride.max(w * 4);
                let needed = row_stride.saturating_mul(h);
                let mut bgra = None;
                if (cur_len as usize) >= needed {
                    let src = std::slice::from_raw_parts(data_ptr as *const u8, cur_len as usize);
                    let mut out_bgra = vec![0u8; w * h * 4];
                    let bottom_up = default_stride < 0;
                    for y in 0..h {
                        let sy = if bottom_up { h - 1 - y } else { y };
                        let s_off = sy * row_stride;
                        let d_off = y * w * 4;
                        out_bgra[d_off..d_off + w * 4]
                            .copy_from_slice(&src[s_off..s_off + w * 4]);
                    }
                    bgra = Some(out_bgra);
                }
                let _ = buf.Unlock();

                if let Some(frame_bgra) = bgra {
                    let non_blank = is_non_blank_bgra_frame(&frame_bgra, w, h);
                    let mut rgb = vec![0u8; w * h * 3];
                    for i in 0..(w * h) {
                        let s = i * 4;
                        let d = i * 3;
                        rgb[d] = frame_bgra[s + 2];
                        rgb[d + 1] = frame_bgra[s + 1];
                        rgb[d + 2] = frame_bgra[s];
                    }
                    if non_blank {
                        return Some((rgb, w, h));
                    }
                    if first_rgb.is_none() {
                        first_rgb = Some(rgb);
                    }
                }
            }
            first_rgb.map(|rgb| (rgb, w, h))
        }
    }

    pub struct WallpaperEngineProcInfo {
        pub pids: Vec<u32>,
        pub install_dirs: Vec<PathBuf>,
    }

    fn wide_null(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    fn path_wide_null(p: &Path) -> Vec<u16> {
        p.as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect()
    }

    fn query_process_exe_path(pid: u32) -> Option<PathBuf> {
        unsafe {
            let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
            let mut buf = vec![0u16; 1024];
            let mut len = buf.len() as u32;
            let ok = QueryFullProcessImageNameW(
                h,
                PROCESS_NAME_WIN32,
                PWSTR(buf.as_mut_ptr()),
                &mut len,
            )
            .is_ok();
            let _ = CloseHandle(h);
            if !ok || len == 0 {
                return None;
            }
            let s = String::from_utf16_lossy(&buf[..len as usize]);
            Some(PathBuf::from(s))
        }
    }

    /// Detects whether Wallpaper Engine is currently running and collects its PIDs and install dirs.
    pub fn detect_running_wallpaper_engine() -> Option<WallpaperEngineProcInfo> {
        let mut pids = Vec::new();
        let mut install_dirs: Vec<PathBuf> = Vec::new();

        unsafe {
            let snap = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0).ok()?;
            let mut pe = PROCESSENTRY32W {
                dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32,
                ..Default::default()
            };
            let mut has_entry = Process32FirstW(snap, &mut pe).is_ok();
            while has_entry {
                let nul = pe
                    .szExeFile
                    .iter()
                    .position(|&c| c == 0)
                    .unwrap_or(pe.szExeFile.len());
                let exe = String::from_utf16_lossy(&pe.szExeFile[..nul]).to_ascii_lowercase();
                if matches!(
                    exe.as_str(),
                    "wallpaper64.exe" | "wallpaper32.exe" | "webwallpaper32.exe"
                ) {
                    let pid = pe.th32ProcessID;
                    if pid != 0 && !pids.contains(&pid) {
                        pids.push(pid);
                        if let Some(exe_path) = query_process_exe_path(pid) {
                            if let Some(parent) = exe_path.parent() {
                                let p_buf = parent.to_path_buf();
                                if !install_dirs.iter().any(|d| d == &p_buf) {
                                    install_dirs.push(p_buf);
                                }
                                // webwallpaper32.exe lives under `<we_dir>\bin\`.
                                if parent
                                    .file_name()
                                    .and_then(|n| n.to_str())
                                    .map(|n| n.eq_ignore_ascii_case("bin"))
                                    .unwrap_or(false)
                                {
                                    if let Some(grand) = parent.parent() {
                                        let g_buf = grand.to_path_buf();
                                        if !install_dirs.iter().any(|d| d == &g_buf) {
                                            install_dirs.push(g_buf);
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
                has_entry = Process32NextW(snap, &mut pe).is_ok();
            }
            let _ = CloseHandle(snap);
        }

        if pids.is_empty() {
            None
        } else {
            Some(WallpaperEngineProcInfo { pids, install_dirs })
        }
    }

    struct WeWindowSearch<'a> {
        pids: &'a [u32],
        best: Option<(HWND, HWND, RECT, bool, u64)>,
    }

    fn record_if_we_window(hwnd: HWND, parent: HWND, ctx: &mut WeWindowSearch<'_>) {
        unsafe {
            let mut pid = 0u32;
            GetWindowThreadProcessId(hwnd, Some(&mut pid));
            if pid == 0 || !ctx.pids.contains(&pid) {
                return;
            }
            if !IsWindowVisible(hwnd).as_bool() {
                return;
            }
            let mut rc = RECT::default();
            if GetWindowRect(hwnd, &mut rc).is_err() {
                return;
            }
            let w = rc.right - rc.left;
            let h = rc.bottom - rc.top;
            if w < 400 || h < 300 || w > 16384 || h > 16384 {
                return;
            }
            let covers_primary = rc.left <= 0 && rc.right > 0 && rc.top <= 0 && rc.bottom > 0;
            let area = (w as u64) * (h as u64);
            let replace = match ctx.best {
                None => true,
                Some((_, _, _, best_primary, best_area)) => {
                    (covers_primary && !best_primary)
                        || (covers_primary == best_primary && area > best_area)
                }
            };
            if replace {
                ctx.best = Some((hwnd, parent, rc, covers_primary, area));
            }
        }
    }

    struct ChildEnumCtx<'a, 'b> {
        parent: HWND,
        search: &'a mut WeWindowSearch<'b>,
    }

    unsafe extern "system" fn enum_child_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
        let c = &mut *(lparam.0 as *mut ChildEnumCtx<'_, '_>);
        record_if_we_window(hwnd, c.parent, c.search);
        BOOL(1)
    }

    unsafe extern "system" fn enum_top_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
        let ctx = &mut *(lparam.0 as *mut WeWindowSearch<'_>);
        record_if_we_window(hwnd, HWND::default(), ctx);
        let mut cls = [0u16; 64];
        let n = GetClassNameW(hwnd, &mut cls);
        if n > 0 {
            let name = String::from_utf16_lossy(&cls[..n as usize]);
            if name == "Progman" || name == "WorkerW" {
                let mut child_ctx = ChildEnumCtx {
                    parent: hwnd,
                    search: ctx,
                };
                let _ = EnumChildWindows(
                    hwnd,
                    Some(enum_child_proc),
                    LPARAM((&mut child_ctx as *mut ChildEnumCtx<'_, '_>) as isize),
                );
            }
        }
        BOOL(1)
    }

    type PrintWindowFn =
        unsafe extern "system" fn(hwnd: *mut c_void, hdc_blt: *mut c_void, n_flags: u32) -> i32;

    fn resolve_print_window() -> Option<PrintWindowFn> {
        unsafe {
            let u32_w = wide_null("user32.dll");
            let hmod = GetModuleHandleW(PCWSTR(u32_w.as_ptr())).ok()?;
            let proc = GetProcAddress(hmod, PCSTR(b"PrintWindow\0".as_ptr()))?;
            Some(std::mem::transmute::<_, PrintWindowFn>(proc))
        }
    }

    unsafe fn capture_hwnd_bgra(
        print_window: PrintWindowFn,
        hwnd: HWND,
        w: i32,
        h: i32,
    ) -> Option<Vec<u8>> {
        let uw = w as usize;
        let uh = h as usize;
        let screen_dc = GetDC(HWND::default());
        if screen_dc.0.is_null() {
            return None;
        }
        let mem_dc = CreateCompatibleDC(screen_dc);
        if mem_dc.0.is_null() {
            let _ = ReleaseDC(HWND::default(), screen_dc);
            return None;
        }

        let bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: w,
                biHeight: -h,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };

        let mut bits: *mut c_void = std::ptr::null_mut();
        let hbmp = match CreateDIBSection(
            mem_dc,
            &bmi,
            DIB_RGB_COLORS,
            &mut bits,
            HANDLE::default(),
            0,
        ) {
            Ok(b) if !b.0.is_null() && !bits.is_null() => b,
            _ => {
                let _ = DeleteDC(mem_dc);
                let _ = ReleaseDC(HWND::default(), screen_dc);
                return None;
            }
        };

        let old = SelectObject(mem_dc, HGDIOBJ(hbmp.0));
        const PW_RENDERFULLCONTENT: u32 = 2;
        let mut ok = print_window(hwnd.0, mem_dc.0, PW_RENDERFULLCONTENT) != 0;
        let byte_len = uw.saturating_mul(uh).saturating_mul(4);
        let slice = std::slice::from_raw_parts(bits as *const u8, byte_len);
        if !ok || !is_non_blank_bgra_frame(slice, uw, uh) {
            ok = print_window(hwnd.0, mem_dc.0, 0) != 0 && is_non_blank_bgra_frame(slice, uw, uh);
        }
        let out = if ok { Some(slice.to_vec()) } else { None };
        let _ = SelectObject(mem_dc, old);
        let _ = DeleteObject(HGDIOBJ(hbmp.0));
        let _ = DeleteDC(mem_dc);
        let _ = ReleaseDC(HWND::default(), screen_dc);
        out
    }

    fn bgra_crop_to_rgb(
        bgra: &[u8],
        src_w: usize,
        src_h: usize,
        cx: usize,
        cy: usize,
        cw: usize,
        ch: usize,
    ) -> Option<Vec<u8>> {
        if cw == 0 || ch == 0 || cx + cw > src_w || cy + ch > src_h {
            return None;
        }
        let mut cropped_bgra = vec![0u8; cw * ch * 4];
        for y in 0..ch {
            let s = ((cy + y) * src_w + cx) * 4;
            let d = y * cw * 4;
            cropped_bgra[d..d + cw * 4].copy_from_slice(&bgra[s..s + cw * 4]);
        }
        if !is_non_blank_bgra_frame(&cropped_bgra, cw, ch) {
            return None;
        }
        let mut rgb = vec![0u8; cw * ch * 3];
        for i in 0..(cw * ch) {
            let s = i * 4;
            let d = i * 3;
            rgb[d] = cropped_bgra[s + 2];
            rgb[d + 1] = cropped_bgra[s + 1];
            rgb[d + 2] = cropped_bgra[s];
        }
        Some(rgb)
    }

    /// Captures the live rendered Wallpaper Engine window (Session 1 interactive) using
    /// `PER_MONITOR_AWARE_V2` physical coordinates so high-DPI displays (125%/150%/175%/200%)
    /// are NEVER clipped to the top-left corner.
    ///
    /// When `allow_icons` is `false`, refuses to capture a `Progman` parent that contains a
    /// visible `SHELLDLL_DefView` with desktop icons (Win11 24H2/25H2 `26100`/`26300`), so
    /// callers cleanly fall back to icon-free Workshop previews instead of baking desktop icons
    /// onto the wallpaper card. On Win10 / Win11 <= 23H2 (separate `WorkerW`) or when desktop
    /// icons are hidden/empty, captures the full-res live composited frame icon-free!
    pub fn try_capture_we_live_window(
        pids: &[u32],
        max_w: u32,
        max_h: u32,
        allow_icons: bool,
    ) -> Option<Vec<u8>> {
        let _dpi_scope = PerMonitorDpiScope::enter();
        let print_window = resolve_print_window()?;
        let mut ctx = WeWindowSearch { pids, best: None };
        unsafe {
            let _ = EnumWindows(
                Some(enum_top_proc),
                LPARAM((&mut ctx as *mut WeWindowSearch<'_>) as isize),
            );
        }
        let (hwnd, parent, we_rc, _, _) = ctx.best?;
        let w = we_rc.right - we_rc.left;
        let h = we_rc.bottom - we_rc.top;
        let uw = w as usize;
        let uh = h as usize;
        let primary_mon = primary_monitor_rect();
        let we_rect_i32 = RectI32 {
            left: we_rc.left,
            top: we_rc.top,
            right: we_rc.right,
            bottom: we_rc.bottom,
        };

        unsafe {
            // 1. Direct PrintWindow on the Wallpaper Engine window (icon-free for Web/GDI/CEF)
            if let Some(bgra) = capture_hwnd_bgra(print_window, hwnd, w, h) {
                let (cx, cy, cw, ch) =
                    compute_monitor_crop_rect(we_rect_i32, we_rect_i32, primary_mon)
                        .unwrap_or((0, 0, uw, uh));
                if let Some(rgb) = bgra_crop_to_rgb(&bgra, uw, uh, cx, cy, cw, ch) {
                    return resize_rgb_to_jpeg(&rgb, cw, ch, max_w, max_h);
                }
            }

            // 2. DX11 flip-model child (`WPEDesktopDX11Window`) returns black via PrintWindow,
            //    whereas its top-level parent `WorkerW` (Win10/Win11<=23H2, icon-free) or
            //    `Progman` (Win11 24H2+, may include SHELLDLL_DefView icons) renders the live DX11 desktop!
            if !parent.0.is_null() {
                if !allow_icons && parent_has_visible_desktop_icons(parent) {
                    tracing::debug!(
                        "wallpaper: skipping Progman PrintWindow because visible SHELLDLL_DefView icons would pollute wallpaper"
                    );
                    return None;
                }
                let mut prc = RECT::default();
                if GetWindowRect(parent, &mut prc).is_ok() {
                    let pw = prc.right - prc.left;
                    let ph = prc.bottom - prc.top;
                    let parent_rect_i32 = RectI32 {
                        left: prc.left,
                        top: prc.top,
                        right: prc.right,
                        bottom: prc.bottom,
                    };
                    if let Some((cx, cy, cw, ch)) =
                        compute_monitor_crop_rect(parent_rect_i32, we_rect_i32, primary_mon)
                    {
                        if let Some(p_bgra) = capture_hwnd_bgra(print_window, parent, pw, ph) {
                            if let Some(rgb) =
                                bgra_crop_to_rgb(&p_bgra, pw as usize, ph as usize, cx, cy, cw, ch)
                            {
                                return resize_rgb_to_jpeg(&rgb, cw, ch, max_w, max_h);
                            }
                        }
                    }
                }
            }
        }
        None
    }

    // ---- Dynamic GDI+ image decoder (PNG / GIF frame 0 / BMP / TIFF / JPEG) ----
    #[repr(C)]
    struct GdiplusStartupInput {
        gdiplus_version: u32,
        debug_event_callback: *mut c_void,
        suppress_background_thread: i32,
        suppress_external_codecs: i32,
    }

    #[repr(C)]
    struct GpRect {
        x: i32,
        y: i32,
        width: i32,
        height: i32,
    }

    #[repr(C)]
    struct BitmapData {
        width: u32,
        height: u32,
        stride: i32,
        pixel_format: i32,
        scan0: *mut u8,
        reserved: usize,
    }

    type GdiplusStartupFn = unsafe extern "system" fn(
        token: *mut usize,
        input: *const GdiplusStartupInput,
        output: *mut c_void,
    ) -> i32;
    type GdipCreateBitmapFromFileFn =
        unsafe extern "system" fn(filename: *const u16, bitmap: *mut *mut c_void) -> i32;
    type GdipCreateBitmapFromStreamFn =
        unsafe extern "system" fn(stream: *mut c_void, bitmap: *mut *mut c_void) -> i32;
    type ShCreateMemStreamFn =
        unsafe extern "system" fn(p_init: *const u8, cb_init: u32) -> *mut c_void;
    type GdipGetImageDimFn =
        unsafe extern "system" fn(image: *mut c_void, dim: *mut u32) -> i32;
    type GdipBitmapLockBitsFn = unsafe extern "system" fn(
        bitmap: *mut c_void,
        rect: *const GpRect,
        flags: u32,
        format: i32,
        locked_data: *mut BitmapData,
    ) -> i32;
    type GdipBitmapUnlockBitsFn =
        unsafe extern "system" fn(bitmap: *mut c_void, locked_data: *mut BitmapData) -> i32;
    type GdipDisposeImageFn = unsafe extern "system" fn(image: *mut c_void) -> i32;

    struct GdiplusApi {
        create_bitmap_from_file: GdipCreateBitmapFromFileFn,
        create_bitmap_from_stream: Option<GdipCreateBitmapFromStreamFn>,
        sh_create_mem_stream: Option<ShCreateMemStreamFn>,
        get_width: GdipGetImageDimFn,
        get_height: GdipGetImageDimFn,
        lock_bits: GdipBitmapLockBitsFn,
        unlock_bits: GdipBitmapUnlockBitsFn,
        dispose_image: GdipDisposeImageFn,
    }

    static GDIPLUS: OnceLock<Option<GdiplusApi>> = OnceLock::new();
    static GDIPLUS_LOCK: Mutex<()> = Mutex::new(());

    fn gdiplus_api() -> Option<&'static GdiplusApi> {
        GDIPLUS
            .get_or_init(|| unsafe {
                let dll = wide_null("gdiplus.dll");
                let hmod = LoadLibraryW(PCWSTR(dll.as_ptr())).ok()?;
                let startup: GdiplusStartupFn =
                    std::mem::transmute(GetProcAddress(hmod, PCSTR(b"GdiplusStartup\0".as_ptr()))?);
                let create_bitmap_from_file: GdipCreateBitmapFromFileFn = std::mem::transmute(
                    GetProcAddress(hmod, PCSTR(b"GdipCreateBitmapFromFile\0".as_ptr()))?,
                );
                let create_bitmap_from_stream: Option<GdipCreateBitmapFromStreamFn> =
                    GetProcAddress(hmod, PCSTR(b"GdipCreateBitmapFromStream\0".as_ptr()))
                        .map(|p| std::mem::transmute(p));
                let sh_create_mem_stream: Option<ShCreateMemStreamFn> = {
                    let shlw = wide_null("shlwapi.dll");
                    LoadLibraryW(PCWSTR(shlw.as_ptr())).ok().and_then(|hm| {
                        GetProcAddress(hm, PCSTR(b"SHCreateMemStream\0".as_ptr()))
                            .map(|p| std::mem::transmute(p))
                    })
                };
                let get_width: GdipGetImageDimFn = std::mem::transmute(GetProcAddress(
                    hmod,
                    PCSTR(b"GdipGetImageWidth\0".as_ptr()),
                )?);
                let get_height: GdipGetImageDimFn = std::mem::transmute(GetProcAddress(
                    hmod,
                    PCSTR(b"GdipGetImageHeight\0".as_ptr()),
                )?);
                let lock_bits: GdipBitmapLockBitsFn = std::mem::transmute(GetProcAddress(
                    hmod,
                    PCSTR(b"GdipBitmapLockBits\0".as_ptr()),
                )?);
                let unlock_bits: GdipBitmapUnlockBitsFn = std::mem::transmute(GetProcAddress(
                    hmod,
                    PCSTR(b"GdipBitmapUnlockBits\0".as_ptr()),
                )?);
                let dispose_image: GdipDisposeImageFn = std::mem::transmute(GetProcAddress(
                    hmod,
                    PCSTR(b"GdipDisposeImage\0".as_ptr()),
                )?);

                let mut token: usize = 0;
                let input = GdiplusStartupInput {
                    gdiplus_version: 1,
                    debug_event_callback: std::ptr::null_mut(),
                    suppress_background_thread: 0,
                    suppress_external_codecs: 0,
                };
                if startup(&mut token, &input, std::ptr::null_mut()) != 0 {
                    return None;
                }
                Some(GdiplusApi {
                    create_bitmap_from_file,
                    create_bitmap_from_stream,
                    sh_create_mem_stream,
                    get_width,
                    get_height,
                    lock_bits,
                    unlock_bits,
                    dispose_image,
                })
            })
            .as_ref()
    }

    unsafe fn lock_gdiplus_bitmap_rgb(
        api: &GdiplusApi,
        bmp: *mut c_void,
        require_opaque: bool,
    ) -> Option<(Vec<u8>, usize, usize)> {
        let mut w = 0u32;
        let mut h = 0u32;
        if (api.get_width)(bmp, &mut w) != 0
            || (api.get_height)(bmp, &mut h) != 0
            || w == 0
            || h == 0
            || w > 16384
            || h > 16384
        {
            return None;
        }

        let rect = GpRect {
            x: 0,
            y: 0,
            width: w as i32,
            height: h as i32,
        };
        const IMAGE_LOCK_MODE_READ: u32 = 1;
        const PIXEL_FORMAT_32BPP_ARGB: i32 = 0x0026_200A;
        let mut data = BitmapData {
            width: 0,
            height: 0,
            stride: 0,
            pixel_format: 0,
            scan0: std::ptr::null_mut(),
            reserved: 0,
        };

        let status =
            (api.lock_bits)(bmp, &rect, IMAGE_LOCK_MODE_READ, PIXEL_FORMAT_32BPP_ARGB, &mut data);
        if status != 0 || data.scan0.is_null() {
            return None;
        }

        let uw = w as usize;
        let uh = h as usize;
        let mut rgb = vec![0u8; uw * uh * 3];
        let mut transp = 0usize;
        let total = uw * uh;
        let stride = data.stride as isize;
        for y in 0..uh {
            let row_ptr = data.scan0.offset((y as isize) * stride);
            let dst_row = y * uw * 3;
            for x in 0..uw {
                let px = row_ptr.add(x * 4);
                let d = dst_row + x * 3;
                if *px.add(3) < 245 {
                    transp += 1;
                }
                rgb[d] = *px.add(2);
                rgb[d + 1] = *px.add(1);
                rgb[d + 2] = *px;
            }
        }
        let _ = (api.unlock_bits)(bmp, &mut data);
        if require_opaque && total > 0 && transp * 100 > total * 3 {
            return None;
        }
        Some((rgb, uw, uh))
    }

    /// Decodes PNG, GIF, BMP, TIFF, or JPEG bytes purely in memory via `SHCreateMemStream` + `gdiplus.dll`.
    pub fn decode_image_bytes_gdiplus(
        bytes: &[u8],
        require_opaque: bool,
    ) -> Option<(Vec<u8>, usize, usize)> {
        if bytes.is_empty() || bytes.len() > MAX_WE_PKG_ENTRY_BYTES {
            return None;
        }
        let api = gdiplus_api()?;
        let create_from_stream = api.create_bitmap_from_stream?;
        let create_mem_stream = api.sh_create_mem_stream?;
        let _guard = GDIPLUS_LOCK.lock().ok()?;
        unsafe {
            let stream = create_mem_stream(bytes.as_ptr(), bytes.len() as u32);
            if stream.is_null() {
                return None;
            }
            let mut bmp: *mut c_void = std::ptr::null_mut();
            let status = create_from_stream(stream, &mut bmp);
            let res = if status == 0 && !bmp.is_null() {
                let r = lock_gdiplus_bitmap_rgb(api, bmp, require_opaque);
                let _ = (api.dispose_image)(bmp);
                r
            } else {
                None
            };
            // Release COM IStream (vtable slot 2: IUnknown::Release)
            let vtbl = *(stream as *const *const *const c_void);
            if !vtbl.is_null() {
                let release: unsafe extern "system" fn(*mut c_void) -> u32 =
                    std::mem::transmute(*vtbl.add(2));
                let _ = release(stream);
            }
            res
        }
    }

    /// Decodes PNG, GIF (frame 0), BMP, TIFF, or JPEG files via Windows `gdiplus.dll` into RGB888.
    pub fn decode_image_file_gdiplus(path: &Path) -> Option<(Vec<u8>, usize, usize)> {
        let api = gdiplus_api()?;
        let _guard = GDIPLUS_LOCK.lock().ok()?;
        let wide = path_wide_null(path);

        unsafe {
            let mut bmp: *mut c_void = std::ptr::null_mut();
            if (api.create_bitmap_from_file)(wide.as_ptr(), &mut bmp) != 0 || bmp.is_null() {
                return None;
            }
            let res = lock_gdiplus_bitmap_rgb(api, bmp, false);
            let _ = (api.dispose_image)(bmp);
            res
        }
    }
}

/// Decodes any supported image file (JPEG via `zune-jpeg`, or PNG/GIF/BMP/TIFF/WEBP via
/// Windows GDI+) into packed RGB888 `(rgb_bytes, width, height)`.
pub fn decode_image_file_rgb(path: &Path) -> Option<(Vec<u8>, usize, usize)> {
    let meta = std::fs::metadata(path).ok()?;
    if !meta.is_file() || meta.len() == 0 || meta.len() > MAX_WALLPAPER_FILE_BYTES {
        return None;
    }
    if let Ok(raw) = std::fs::read(path) {
        if raw.len() >= 4 && raw[0] == 0xFF && raw[1] == 0xD8 {
            let opts = DecoderOptions::default().jpeg_set_out_colorspace(ColorSpace::RGB);
            let mut dec = JpegDecoder::new_with_options(raw.as_slice(), opts);
            if let Ok(rgb) = dec.decode() {
                if let Some(info) = dec.info() {
                    let w = info.width as usize;
                    let h = info.height as usize;
                    if w > 0 && h > 0 && rgb.len() >= w * h * 3 {
                        return Some((rgb, w, h));
                    }
                }
            }
        }
    }
    #[cfg(windows)]
    {
        if let Some(decoded) = win_wallpaper::decode_image_file_gdiplus(path) {
            return Some(decoded);
        }
    }
    None
}

/// Loads any supported image file (JPEG via pure-Rust `zune-jpeg`, or PNG/GIF/BMP/TIFF via
/// Windows GDI+) and encodes a downscaled JPEG thumbnail.
fn load_and_resize(path: &Path, max_w: u32, max_h: u32) -> Option<Vec<u8>> {
    let meta = std::fs::metadata(path).ok()?;
    if !meta.is_file() || meta.len() == 0 || meta.len() > MAX_WALLPAPER_FILE_BYTES {
        return None;
    }
    let raw = std::fs::read(path).ok()?;
    if let Some(thumb) = resize_jpeg_bytes(&raw, max_w, max_h) {
        return Some(thumb);
    }
    #[cfg(windows)]
    {
        if let Some((rgb, sw, sh)) = win_wallpaper::decode_image_file_gdiplus(path) {
            return resize_rgb_to_jpeg(&rgb, sw, sh, max_w, max_h);
        }
    }
    None
}

/// Attempts to extract a crisp, icon-free, native-resolution image directly from the active
/// Wallpaper Engine wallpaper asset (`scene.pkg` `.tex` texture or direct full-res image file).
/// Works identically in both Session 0 Windows Service and Session 1 interactive mode!
pub fn read_wallpaper_engine_highres_asset_jpeg(max_w: u32, max_h: u32) -> Option<Vec<u8>> {
    #[cfg(windows)]
    {
        let we = win_wallpaper::detect_running_wallpaper_engine()?;
        read_wallpaper_engine_highres_from_dirs(&we.install_dirs, max_w, max_h)
    }
    #[cfg(not(windows))]
    {
        let _ = (max_w, max_h);
        None
    }
}

#[cfg(windows)]
fn load_video_frame_jpeg(path: &Path, max_w: u32, max_h: u32) -> Option<Vec<u8>> {
    let (rgb, sw, sh) = win_wallpaper::decode_video_frame_rgb_mf(path)?;
    tracing::debug!(
        path = %path.display(),
        width = sw,
        height = sh,
        "wallpaper: decoded icon-free Wallpaper Engine video frame via Media Foundation"
    );
    resize_rgb_to_jpeg(&rgb, sw, sh, max_w, max_h)
}

#[cfg(windows)]
fn read_wallpaper_engine_highres_from_dirs(
    install_dirs: &[PathBuf],
    max_w: u32,
    max_h: u32,
) -> Option<Vec<u8>> {
    let pref_user = std::env::var("USERNAME").ok();
    for dir in install_dirs {
        let cfg_path = dir.join("config.json");
        let Ok(cfg_str) = std::fs::read_to_string(&cfg_path) else {
            continue;
        };
        let wp_files =
            extract_we_wallpaper_paths_from_config_json(&cfg_str, pref_user.as_deref());
        for wp_file in wp_files {
            let p = {
                let c = PathBuf::from(&wp_file);
                if c.is_absolute() {
                    c
                } else {
                    dir.join(c)
                }
            };
            // 1. Direct full-res image wallpaper
            if p.is_file() && is_image_ext(&p) {
                if let Some(thumb) = load_and_resize(&p, max_w, max_h) {
                    return Some(thumb);
                }
            }
            // 2. Direct Video wallpaper (.mp4 / .mov / .mkv / .wmv / .avi / .webm) -> Media Foundation!
            if p.is_file() && is_video_ext(&p) {
                if let Some(thumb) = load_video_frame_jpeg(&p, max_w, max_h) {
                    return Some(thumb);
                }
            }
            // 3. Scene `.pkg` -> stream-extract native full-res background `.tex` texture (icon-free!)
            if p.is_file()
                && p.extension()
                    .and_then(|e| e.to_str())
                    .map(|e| e.eq_ignore_ascii_case("pkg"))
                    .unwrap_or(false)
            {
                if let Some(thumb) = extract_best_we_pkg_jpeg(&p, max_w, max_h) {
                    return Some(thumb);
                }
            }
            let wp_dir = if p.is_dir() { Some(p.as_path()) } else { p.parent() };
            if let Some(d) = wp_dir {
                let scene_pkg = d.join("scene.pkg");
                if scene_pkg.is_file() {
                    if let Some(thumb) = extract_best_we_pkg_jpeg(&scene_pkg, max_w, max_h) {
                        return Some(thumb);
                    }
                }
                // Check project.json `file` if it points directly to a full-res image or video
                let mut is_video_project = false;
                if let Ok(raw_txt) = std::fs::read_to_string(d.join("project.json")) {
                    let txt = raw_txt.trim_start_matches('\u{feff}');
                    if let Ok(v) = serde_json::from_str::<Value>(txt) {
                        is_video_project = v
                            .get("type")
                            .and_then(|x| x.as_str())
                            .map(|s| s.eq_ignore_ascii_case("video"))
                            .unwrap_or(false);
                        if let Some(file) = v.get("file").and_then(|x| x.as_str()) {
                            let cand = d.join(file.trim());
                            if cand.is_file() && is_image_ext(&cand) {
                                if let Some(thumb) = load_and_resize(&cand, max_w, max_h) {
                                    return Some(thumb);
                                }
                            }
                            if cand.is_file() && is_video_ext(&cand) {
                                if let Some(thumb) = load_video_frame_jpeg(&cand, max_w, max_h) {
                                    return Some(thumb);
                                }
                            }
                        }
                    }
                }
                // If project.json had non-standard JSON or omitted file, scan dir for a video asset
                if is_video_project || !scene_pkg.is_file() {
                    if let Ok(entries) = std::fs::read_dir(d) {
                        let mut vids: Vec<(u64, PathBuf)> = Vec::new();
                        for ent in entries.flatten() {
                            let vp = ent.path();
                            if vp.is_file() && is_video_ext(&vp) {
                                if let Ok(m) = ent.metadata() {
                                    vids.push((m.len(), vp));
                                }
                            }
                        }
                        vids.sort_by(|a, b| b.0.cmp(&a.0));
                        if let Some((_, vp)) = vids.first() {
                            if let Some(thumb) = load_video_frame_jpeg(vp, max_w, max_h) {
                                return Some(thumb);
                            }
                        }
                    }
                }
            }
        }
    }
    None
}

/// Attempts to capture the active Wallpaper Engine wallpaper when Wallpaper Engine is running.
/// Priority (100% icon-free across Tiers 1–3!):
/// 1. Crisp native full-res asset (`scene.pkg` `.tex`, Video frame via Media Foundation, or full-res image — Session 0/1)
/// 2. Live rendered Wallpaper Engine desktop window via Per-Monitor DPI V2 (`allow_icons = false`:
///    Win10/Win11<=23H2 separate `WorkerW`, Web/CEF direct child, or Win11 with hidden/empty desktop icons)
/// 3. Workshop directory icon-free preview (`preview.jpg` / `preview.png` / `preview.gif`)
/// 4. Last resort (only if zero Workshop assets/previews exist): live capture with icons allowed
#[cfg(windows)]
fn read_wallpaper_engine_jpeg(max_w: u32, max_h: u32) -> Option<Vec<u8>> {
    let we = win_wallpaper::detect_running_wallpaper_engine()?;

    // Tier 1: Native full-res asset (`scene.pkg` `.tex`, Media Foundation video frame, or image) — zero icons, crystal clear!
    if let Some(asset_thumb) =
        read_wallpaper_engine_highres_from_dirs(&we.install_dirs, max_w, max_h)
    {
        return Some(asset_thumb);
    }

    // Tier 2: Icon-free live rendered desktop window capture (Session 1 interactive; handles Puppet/Web/Shader on Win10 & hidden-icon Win11).
    if let Some(live_thumb) =
        win_wallpaper::try_capture_we_live_window(&we.pids, max_w, max_h, false)
    {
        tracing::debug!("wallpaper: captured icon-free live Wallpaper Engine frame");
        return Some(live_thumb);
    }

    // Tier 3: Wallpaper Engine project preview fallback (`preview.jpg` / `preview.png` / `preview.gif` — icon-free!).
    let pref_user = std::env::var("USERNAME").ok();
    for dir in &we.install_dirs {
        let cfg_path = dir.join("config.json");
        let Ok(cfg_str) = std::fs::read_to_string(&cfg_path) else {
            continue;
        };
        let wp_files =
            extract_we_wallpaper_paths_from_config_json(&cfg_str, pref_user.as_deref());
        for wp_file in wp_files {
            for candidate in resolve_we_preview_candidates(&wp_file, dir) {
                if let Some(thumb) = load_and_resize(&candidate, max_w, max_h) {
                    tracing::debug!(
                        path = %candidate.display(),
                        "wallpaper: captured icon-free Wallpaper Engine project preview"
                    );
                    return Some(thumb);
                }
            }
        }
    }

    // Tier 4: Absolute last resort (e.g. custom local URL web wallpaper with no preview file).
    win_wallpaper::try_capture_we_live_window(&we.pids, max_w, max_h, true)
}

/// Reads the host's active desktop wallpaper and returns a compact JPEG thumbnail.
/// Prioritizes Wallpaper Engine when running, otherwise falls back to native Windows wallpaper.
pub fn read_desktop_wallpaper_jpeg(max_w: u32, max_h: u32) -> Option<Vec<u8>> {
    #[cfg(windows)]
    {
        if let Some(we_thumb) = read_wallpaper_engine_jpeg(max_w, max_h) {
            return Some(we_thumb);
        }
    }
    for path in candidate_wallpaper_paths() {
        if let Some(thumb) = load_and_resize(&path, max_w, max_h) {
            return Some(thumb);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_resize_jpeg_bytes_downscales_cleanly() {
        let sw = 128u16;
        let sh = 64u16;
        let mut rgb = vec![0u8; (sw as usize) * (sh as usize) * 3];
        for y in 0..sh as usize {
            for x in 0..sw as usize {
                let o = (y * sw as usize + x) * 3;
                rgb[o] = (x * 2) as u8;
                rgb[o + 1] = (y * 4) as u8;
                rgb[o + 2] = 180;
            }
        }
        let mut src_jpg = Vec::new();
        JpegEnc::new(&mut src_jpg, 90)
            .encode(&rgb, sw, sh, ColorType::Rgb)
            .unwrap();

        let thumb = resize_jpeg_bytes(&src_jpg, 64, 64).expect("thumb");
        assert!(thumb.len() > 100);
        assert_eq!(&thumb[..2], &[0xFF, 0xD8]);

        let mut dec = JpegDecoder::new(thumb.as_slice());
        dec.decode_headers().unwrap();
        let info = dec.info().unwrap();
        assert_eq!(info.width, 64);
        assert_eq!(info.height, 32);
    }

    #[test]
    fn test_extract_we_wallpaper_paths_orders_monitor0_and_preferred_user() {
        let sample = r#"{
            "?installdirectory": "C:/Program Files (x86)/Steam/steamapps/common/wallpaper_engine",
            "OtherUser": {
                "general": {
                    "wallpaperconfig": {
                        "selectedwallpapers": {
                            "Monitor0": { "file": "D:/wp/other/scene.pkg" }
                        }
                    }
                }
            },
            "Alice": {
                "general": {
                    "wallpaperconfig": {
                        "selectedwallpapers": {
                            "Monitor1": { "file": "C:/wp/mon1/scene.pkg" },
                            "Monitor0": { "file": "C:/wp/mon0/scene.pkg" }
                        }
                    }
                }
            }
        }"#;

        let paths = extract_we_wallpaper_paths_from_config_json(sample, Some("alice"));
        assert_eq!(
            paths,
            vec![
                "C:/wp/mon0/scene.pkg",
                "C:/wp/mon1/scene.pkg",
                "D:/wp/other/scene.pkg"
            ]
        );
    }

    #[test]
    fn test_is_non_blank_bgra_frame_rejects_black_accepts_gradient() {
        let black = vec![0u8; 64 * 36 * 4];
        assert!(!is_non_blank_bgra_frame(&black, 64, 36));

        let mut grad = vec![0u8; 64 * 36 * 4];
        for y in 0..36 {
            for x in 0..64 {
                let i = (y * 64 + x) * 4;
                grad[i] = (x * 4) as u8;
                grad[i + 1] = (y * 7) as u8;
                grad[i + 2] = 120;
                grad[i + 3] = 255;
            }
        }
        assert!(is_non_blank_bgra_frame(&grad, 64, 36));
    }

    #[test]
    fn test_we_pkg_and_tex_rgba_and_dxt_decoding() {
        // Build a synthetic PKGV0014 containing a 640x360 uncompressed RGBA8888 TEXB0003 texture.
        let mut tex = Vec::new();
        tex.extend_from_slice(b"TEXV0005\0");
        tex.extend_from_slice(b"TEXI0001\0");
        tex.extend_from_slice(&0u32.to_le_bytes()); // format = RGBA8888
        tex.extend_from_slice(&0u32.to_le_bytes()); // flags
        tex.extend_from_slice(&640u32.to_le_bytes());
        tex.extend_from_slice(&360u32.to_le_bytes());
        tex.extend_from_slice(&640u32.to_le_bytes());
        tex.extend_from_slice(&360u32.to_le_bytes());
        tex.extend_from_slice(&0u32.to_le_bytes());
        tex.extend_from_slice(b"TEXB0003\0");
        tex.extend_from_slice(&1u32.to_le_bytes()); // image_count
        tex.extend_from_slice(&u32::MAX.to_le_bytes()); // free_image_fmt = -1 (raw)
        tex.extend_from_slice(&1u32.to_le_bytes()); // mipmap_count
        tex.extend_from_slice(&640u32.to_le_bytes());
        tex.extend_from_slice(&360u32.to_le_bytes());
        tex.extend_from_slice(&0u32.to_le_bytes()); // lz4 = 0
        tex.extend_from_slice(&0u32.to_le_bytes()); // decomp = 0
        let rgba = vec![255u8; 640 * 360 * 4];
        tex.extend_from_slice(&(rgba.len() as u32).to_le_bytes());
        tex.extend_from_slice(&rgba);

        let name = b"materials/bg.tex";
        let mut pkg = Vec::new();
        pkg.extend_from_slice(&8u32.to_le_bytes());
        pkg.extend_from_slice(b"PKGV0014");
        pkg.extend_from_slice(&1u32.to_le_bytes());
        pkg.extend_from_slice(&(name.len() as u32).to_le_bytes());
        pkg.extend_from_slice(name);
        pkg.extend_from_slice(&0u32.to_le_bytes());
        pkg.extend_from_slice(&(tex.len() as u32).to_le_bytes());
        pkg.extend_from_slice(&tex);

        let entries = parse_we_pkg_entries(&pkg);
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].0, "materials/bg.tex");
        let (rgb, w, h) = decode_we_tex_to_rgb(entries[0].1, true).expect("decode opaque rgba tex");
        assert_eq!((w, h), (640, 360));
        assert_eq!(rgb.len(), 640 * 360 * 3);
        assert_eq!(&rgb[0..3], &[255, 255, 255]);
        assert!(extract_single_opaque_we_pkg_rgb(&pkg).is_some());

        // Transparent sprite sheet (alpha == 0) MUST be rejected when require_opaque = true!
        let mut transp_tex = tex.clone();
        let data_start = transp_tex.len() - rgba.len();
        for px in transp_tex[data_start..].chunks_exact_mut(4) {
            px[3] = 0;
        }
        assert!(decode_we_tex_to_rgb(&transp_tex, true).is_none());

        // Puppet scene.json MUST be rejected so live rendered capture is used instead!
        assert!(scene_json_is_composite_or_puppet(br#"{"objects":[{"image":"models/ch.json","puppet":{}}]}"#));
        assert!(scene_json_is_composite_or_puppet(br#"{"objects":[{"image":"models/bg.json"},{"image":"models/fg.json"}]}"#));
        assert!(!scene_json_is_composite_or_puppet(br#"{"objects":[{"image":"models/bg.json"}]}"#));
        // Utility layers (models/util/fullscreenlayer.json, solidlayer.json) MUST NOT trigger multi-layer rejection!
        assert!(!scene_json_is_composite_or_puppet(
            br#"{"objects":[{"image":"models/Night 4K.json"},{"image":"models/util/fullscreenlayer.json"}]}"#
        ));

        // DXT1 opaque passes; DXT5 transparent sprite block (alpha0 = 0) rejected!
        let mut dxt1 = [0u8; 8];
        dxt1[0..2].copy_from_slice(&0xF800u16.to_le_bytes()); // pure red
        dxt1[2..4].copy_from_slice(&0x001Fu16.to_le_bytes()); // pure blue
        let (drgb, dw, dh) = decode_dxt_to_rgb(&dxt1, 4, 4, 4, 4, false, true).expect("dxt1");
        assert_eq!((dw, dh), (4, 4));
        assert_eq!(&drgb[0..3], &[255, 0, 0]);

        let mut dxt5_transp = [0u8; 16];
        dxt5_transp[0] = 0; // transparent alpha0
        dxt5_transp[1] = 255;
        assert!(decode_dxt_to_rgb(&dxt5_transp, 4, 4, 4, 4, true, true).is_none());
    }

    #[test]
    fn test_compute_monitor_crop_rect_handles_negative_offsets_and_stretch_mode() {
        // 1. Secondary monitor stacked ABOVE primary (e.g., Progman y=-1080..1440, Mon0 y=0..1440)
        let parent = RectI32 { left: 0, top: -1080, right: 2560, bottom: 1440 };
        let we_mon0 = RectI32 { left: 0, top: 0, right: 2560, bottom: 1440 };
        let mon0 = RectI32 { left: 0, top: 0, right: 2560, bottom: 1440 };
        assert_eq!(
            compute_monitor_crop_rect(parent, we_mon0, Some(mon0)),
            Some((0, 1080, 2560, 1440))
        );

        // 2. Secondary monitor to the LEFT of primary (negative X)
        let parent_left = RectI32 { left: -1920, top: 0, right: 1920, bottom: 1080 };
        let we_right = RectI32 { left: 0, top: 0, right: 1920, bottom: 1080 };
        let mon_right = RectI32 { left: 0, top: 0, right: 1920, bottom: 1080 };
        assert_eq!(
            compute_monitor_crop_rect(parent_left, we_right, Some(mon_right)),
            Some((1920, 0, 1920, 1080))
        );

        // 3. Stretched single Wallpaper Engine window spanning BOTH monitors -> clamped cleanly to Mon0!
        let we_stretched = RectI32 { left: -1920, top: 0, right: 1920, bottom: 1080 };
        assert_eq!(
            compute_monitor_crop_rect(parent_left, we_stretched, Some(mon_right)),
            Some((1920, 0, 1920, 1080))
        );

        // 4. Standard single-monitor 2560x1440 (no cropping)
        assert_eq!(
            compute_monitor_crop_rect(mon0, mon0, Some(mon0)),
            Some((0, 0, 2560, 1440))
        );
    }

    #[cfg(windows)]
    #[test]
    fn test_live_wallpaper_capture_returns_valid_jpeg() {
        let jpg = match read_desktop_wallpaper_jpeg(1920, 1080) {
            Some(j) => j,
            None if std::env::var_os("CI").is_some() => {
                eprintln!("[WALLPAPER-TEST] skipped on headless CI runner (no desktop wallpaper)");
                return;
            }
            None => panic!("desktop wallpaper jpeg unavailable"),
        };
        assert!(jpg.len() > 1000, "unexpectedly tiny jpeg: {}", jpg.len());
        assert_eq!(&jpg[..2], &[0xFF, 0xD8]);
        let mut dec = JpegDecoder::new(jpg.as_slice());
        dec.decode_headers().unwrap();
        let info = dec.info().unwrap();
        assert!(info.width >= 400 && info.width <= 1920, "expected crisp wallpaper width, got {}x{}", info.width, info.height);
        assert!(info.height >= 240 && info.height <= 1080);
        // Verify Wallpaper Engine detection works cleanly when wallpaper64/32 is active.
        if let Some(we) = win_wallpaper::detect_running_wallpaper_engine() {
            assert!(!we.pids.is_empty());
            assert!(!we.install_dirs.is_empty());
            let we_jpg = read_wallpaper_engine_jpeg(1920, 1080)
                .expect("Wallpaper Engine is running, WE wallpaper capture must succeed");
            assert!(we_jpg.len() > 1000);
            assert_eq!(&we_jpg[..2], &[0xFF, 0xD8]);
            let mut wdec = JpegDecoder::new(we_jpg.as_slice());
            wdec.decode_headers().unwrap();
            let winfo = wdec.info().unwrap();
            assert!(winfo.width >= 400, "WE wallpaper must be crisp, got {}x{}", winfo.width, winfo.height);
        }
    }
}
