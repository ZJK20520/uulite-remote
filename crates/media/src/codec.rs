use anyhow::{bail, Result};
use jpeg_encoder::{ColorType, Encoder as JpegEnc, SamplingFactor};
use uu_proto::{EncoderBackend, TileFrame, TileRect, VideoCodec};
use zune_jpeg::zune_core::colorspace::ColorSpace;
use zune_jpeg::zune_core::options::DecoderOptions;
use zune_jpeg::JpegDecoder;

const TILE_SIZE: usize = 64;
const MAX_MACRO_TILES_W: usize = 4; // up to 256px wide: eliminates >92% headers while exposing 6-12 parallel jobs
const MAX_MACRO_TILES_H: usize = 4; // up to 256px tall per macro-rect

/// Encodes a full BGRA frame as a high-quality 4:4:4 JPEG for instant 1-click viewer screenshots.
pub fn encode_bgra_screenshot_jpg(width: u32, height: u32, bgra: &[u8]) -> Result<Vec<u8>> {
    let need = (width as usize).saturating_mul(height as usize).saturating_mul(4);
    if width == 0 || height == 0 || bgra.len() < need {
        bail!("invalid screenshot frame buffer");
    }
    let mut out = Vec::with_capacity((need / 12).max(16_384));
    let mut enc = JpegEnc::new(&mut out, 94);
    enc.set_sampling_factor(SamplingFactor::F_1_1);
    enc.encode(&bgra[..need], width as u16, height as u16, ColorType::Bgra)
        .map_err(|e| anyhow::anyhow!("screenshot jpeg encode: {e}"))?;
    Ok(out)
}

/// Probes available GPU hardware video encoders on this machine via Windows
/// Media Foundation MFT enumeration (detects NVIDIA NVENC, AMD AMF, Intel QSV,
/// and built-in software fallbacks).
pub fn detect_hw_encoders() -> Vec<EncoderBackend> {
    #[cfg(windows)]
    {
        win_mft::probe_hardware_encoders()
    }
    #[cfg(not(windows))]
    {
        vec![EncoderBackend::Lz4Fallback]
    }
}

pub trait VideoEncoder: Send {
    fn codec(&self) -> VideoCodec;
    fn backend(&self) -> EncoderBackend;
    /// Encodes a BGRA frame. Returns `Ok(None)` when no tiles changed since the
    /// previous frame (saving 100% bandwidth on idle desktops!).
    fn encode_bgra(&mut self, width: u32, height: u32, bgra: &[u8]) -> Result<Option<(Vec<u8>, bool)>>;
    fn encode_bgra_dirty(
        &mut self,
        width: u32,
        height: u32,
        bgra: &[u8],
        _dirty_rects: Option<&[(usize, usize, usize, usize)]>,
    ) -> Result<Option<(Vec<u8>, bool)>> {
        self.encode_bgra(width, height, bgra)
    }
    fn force_keyframe(&mut self) {}
    /// Dynamically updates target CBR bitrate in bits/sec when supported (NVENC/AMF/QSV/SW MFT).
    fn set_bitrate(&mut self, _bitrate_bps: u32) {}
    /// Dynamic quality preset (`0=auto, 1=smooth, 2=balanced, 3=ultra, 4=truecolor 4:4:4`).
    fn set_quality_mode(&mut self, _mode: u8) {}
    /// Returns `(jpeg_q, chroma_444, macro_rects)` from the most recently encoded frame.
    fn last_encode_meta(&self) -> (u8, bool, u16) {
        (0, false, 0)
    }
}

pub trait VideoDecoder: Send {
    fn decode_to_bgra(&mut self, width: u32, height: u32, data: &[u8]) -> Result<Vec<u8>>;
    /// Zero-allocation decode into a caller-owned reusable BGRA buffer (avoids
    /// per-frame 14.7MB VirtualAlloc/page-fault overhead at 2560x1440@60fps).
    fn decode_into_bgra(
        &mut self,
        width: u32,
        height: u32,
        data: &[u8],
        out: &mut Vec<u8>,
    ) -> Result<()> {
        let v = self.decode_to_bgra(width, height, data)?;
        if out.len() != v.len() {
            out.resize(v.len(), 0);
        }
        out.copy_from_slice(&v);
        Ok(())
    }
}

/// High-speed dirty-tile SIMD JPEG encoder.
/// Splits the desktop into 64x64 tiles, hashes each tile (FNV-1a), and ONLY
/// JPEG-encodes tiles whose pixels changed since the previous frame.
/// Typical idle/typing frame: 2–15 KB (100x–500x smaller than raw/LZ4 BGRA!).
pub struct TileJpegEncoder {
    width: u32,
    height: u32,
    prev_hashes: Vec<u64>,
    tile_buf: Vec<u8>,
    touched: Vec<bool>,
    dirty_mask: Vec<bool>,
    motion_streak: u32,
    quality_mode: u8,
    last_q: u8,
    last_chroma_444: bool,
    last_macro_rects: u16,
}

impl TileJpegEncoder {
    pub fn new() -> Self {
        Self {
            width: 0,
            height: 0,
            prev_hashes: Vec::new(),
            tile_buf: Vec::with_capacity(TILE_SIZE * TILE_SIZE * 4),
            touched: Vec::new(),
            dirty_mask: Vec::new(),
            motion_streak: 0,
            quality_mode: 0,
            last_q: 72,
            last_chroma_444: false,
            last_macro_rects: 0,
        }
    }
}

/// Greedily coalesces contiguous dirty 64x64 tiles into macro-rectangles (up to
/// 512x256) so playing video/scrolling emits 6-12 JPEGs instead of 150+ tiny
/// fragments, eliminating ~90 KB/frame of duplicated JPEG headers.
fn coalesce_dirty_tiles(
    dirty: &mut [bool],
    cols: usize,
    rows: usize,
    w: usize,
    h: usize,
) -> Vec<(usize, usize, usize, usize)> {
    let mut rects = Vec::new();
    for ty in 0..rows {
        let row_base = ty * cols;
        for tx in 0..cols {
            if !dirty[row_base + tx] {
                continue;
            }
            let mut tx1 = tx + 1;
            let max_x = (tx + MAX_MACRO_TILES_W).min(cols);
            while tx1 < max_x && dirty[row_base + tx1] {
                tx1 += 1;
            }
            let mut ty1 = ty + 1;
            let max_y = (ty + MAX_MACRO_TILES_H).min(rows);
            'vert: while ty1 < max_y {
                let rb = ty1 * cols;
                for x in tx..tx1 {
                    if !dirty[rb + x] {
                        break 'vert;
                    }
                }
                ty1 += 1;
            }
            for y in ty..ty1 {
                let rb = y * cols;
                for x in tx..tx1 {
                    dirty[rb + x] = false;
                }
            }
            let x0 = tx * TILE_SIZE;
            let y0 = ty * TILE_SIZE;
            let rw = ((tx1 - tx) * TILE_SIZE).min(w - x0);
            let rh = ((ty1 - ty) * TILE_SIZE).min(h - y0);
            rects.push((x0, y0, rw, rh));
        }
    }
    rects
}

#[inline]
fn pick_adaptive_jpeg(
    dirty_tiles: usize,
    total_tiles: usize,
    motion_streak: u32,
    quality_mode: u8,
) -> (u8, SamplingFactor) {
    let pct = (dirty_tiles * 100) / total_tiles.max(1);
    match quality_mode {
        // 1 = 流畅模式（优先高帧率与低带宽）
        1 => {
            if dirty_tiles <= 10 {
                (64, SamplingFactor::F_2_2)
            } else if pct > 25 {
                (38, SamplingFactor::F_2_2)
            } else {
                (44, SamplingFactor::F_2_2)
            }
        }
        // 2 = 均衡模式
        2 => {
            if dirty_tiles <= 12 {
                (72, SamplingFactor::F_1_1)
            } else if pct > 25 {
                (48, SamplingFactor::F_2_2)
            } else {
                (58, SamplingFactor::F_2_2)
            }
        }
        // 3 = 超清模式
        3 => {
            if dirty_tiles <= 24 {
                (82, SamplingFactor::F_1_1)
            } else {
                (74, SamplingFactor::F_2_2)
            }
        }
        // 4 = 原画 4:4:4（真彩无色度压缩，适合文字/代码/设计）
        4 => {
            // Preserve thin strokes on full refreshes and small text edits.
            // Keep the old motion budget while scrolling or playing video.
            let q = if motion_streak == 0 { 94 } else { 84 };
            (q, SamplingFactor::F_1_1)
        }
        // 0 = 智能自适应（默认）
        _ => {
            if dirty_tiles <= 12 {
                // Tiny text/UI edits stay ultra-crisp 4:4:4.
                (76, SamplingFactor::F_1_1)
            } else if pct > 25 {
                // Fullscreen motion / fast dragging: compact 4:2:0 keeps RTT rock-solid.
                (44, SamplingFactor::F_2_2)
            } else if motion_streak >= 3 && dirty_tiles > 24 {
                // Sustained video/canvas playback: halve frame size to unlock 35-50+ FPS on 8-10 Mbps links.
                (50, SamplingFactor::F_2_2)
            } else if pct <= 8 {
                (68, SamplingFactor::F_2_2)
            } else {
                (54, SamplingFactor::F_2_2)
            }
        }
    }
}

fn encode_macro_rect(
    bgra: &[u8],
    w: usize,
    x0: usize,
    y0: usize,
    rw: usize,
    rh: usize,
    quality: u8,
    sampling: SamplingFactor,
    scratch: &mut Vec<u8>,
) -> Result<TileRect> {
    scratch.clear();
    let need = rw * rh * 4;
    if scratch.capacity() < need {
        scratch.reserve(need - scratch.capacity());
    }
    for row in 0..rh {
        let start = ((y0 + row) * w + x0) * 4;
        scratch.extend_from_slice(&bgra[start..start + rw * 4]);
    }
    let mut jpeg_out = Vec::with_capacity((need / 16).max(1024));
    let mut enc = JpegEnc::new(&mut jpeg_out, quality);
    enc.set_sampling_factor(sampling);
    enc.set_optimized_huffman_tables(false);
    enc.encode(scratch, rw as u16, rh as u16, ColorType::Bgra)
        .map_err(|e| anyhow::anyhow!("jpeg encode tile: {e}"))?;
    Ok(TileRect {
        x: x0 as u16,
        y: y0 as u16,
        w: rw as u16,
        h: rh as u16,
        jpeg: jpeg_out,
    })
}

fn encode_rects_parallel(
    bgra: &[u8],
    w: usize,
    rects: &[(usize, usize, usize, usize)],
    quality: u8,
    sampling: SamplingFactor,
    scratch: &mut Vec<u8>,
) -> Result<Vec<TileRect>> {
    if rects.is_empty() {
        return Ok(Vec::new());
    }
    if rects.len() == 1 {
        let (x0, y0, rw, rh) = rects[0];
        return Ok(vec![encode_macro_rect(
            bgra, w, x0, y0, rw, rh, quality, sampling, scratch,
        )?]);
    }
    let workers = std::thread::available_parallelism()
        .map(|n| n.get().clamp(2, 8))
        .unwrap_or(4)
        .min(rects.len());
    let chunk_size = (rects.len() + workers - 1) / workers;
    let mut tiles = Vec::with_capacity(rects.len());
    let mut first_err: Option<anyhow::Error> = None;

    std::thread::scope(|scope| {
        let mut handles = Vec::with_capacity(workers);
        for chunk in rects.chunks(chunk_size) {
            handles.push(scope.spawn(move || -> Result<Vec<TileRect>> {
                let mut local = Vec::with_capacity(chunk.len());
                let mut buf = Vec::with_capacity(256 * 128 * 4);
                for &(x0, y0, rw, rh) in chunk {
                    local.push(encode_macro_rect(
                        bgra, w, x0, y0, rw, rh, quality, sampling, &mut buf,
                    )?);
                }
                Ok(local)
            }));
        }
        for h_thread in handles {
            match h_thread.join() {
                Ok(Ok(mut part)) => tiles.append(&mut part),
                Ok(Err(e)) => {
                    if first_err.is_none() {
                        first_err = Some(e);
                    }
                }
                Err(_) => {
                    if first_err.is_none() {
                        first_err = Some(anyhow::anyhow!("tile jpeg worker panicked"));
                    }
                }
            }
        }
    });
    if let Some(e) = first_err {
        return Err(e);
    }
    Ok(tiles)
}

#[inline]
fn hash_tile_bgra(bgra: &[u8], w: usize, x0: usize, y0: usize, tw: usize, th: usize) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for row in 0..th {
        let start = ((y0 + row) * w + x0) * 4;
        let slice = &bgra[start..start + tw * 4];
        for chunk in slice.chunks_exact(8) {
            let v = u64::from_ne_bytes(chunk.try_into().unwrap());
            hash ^= v;
            hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
        }
        for &b in slice.chunks_exact(8).remainder() {
            hash ^= b as u64;
            hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
        }
    }
    hash
}

impl VideoEncoder for TileJpegEncoder {
    fn codec(&self) -> VideoCodec {
        VideoCodec::TileJpeg
    }

    fn backend(&self) -> EncoderBackend {
        EncoderBackend::Lz4Fallback
    }

    fn force_keyframe(&mut self) {
        self.prev_hashes.clear();
    }

    fn set_quality_mode(&mut self, mode: u8) {
        let mode = mode.min(4);
        if self.quality_mode != mode {
            self.quality_mode = mode;
            self.force_keyframe();
        }
    }

    fn last_encode_meta(&self) -> (u8, bool, u16) {
        (self.last_q, self.last_chroma_444, self.last_macro_rects)
    }

    fn encode_bgra_dirty(
        &mut self,
        width: u32,
        height: u32,
        bgra: &[u8],
        dirty_rects: Option<&[(usize, usize, usize, usize)]>,
    ) -> Result<Option<(Vec<u8>, bool)>> {
        let Some(rects) = dirty_rects else {
            return self.encode_bgra(width, height, bgra);
        };
        let w = width as usize;
        let h = height as usize;
        if bgra.len() < w * h * 4 {
            bail!("short bgra buffer");
        }
        let cols = (w + TILE_SIZE - 1) / TILE_SIZE;
        let rows = (h + TILE_SIZE - 1) / TILE_SIZE;
        let total = cols * rows;
        if self.width != width || self.height != height || self.prev_hashes.len() != total || rects.is_empty() {
            return self.encode_bgra(width, height, bgra);
        }

        // Collect unique candidate tile indices intersecting DXGI dirty rects.
        if self.touched.len() != total {
            self.touched.resize(total, false);
        } else {
            self.touched.fill(false);
        }
        let mut cand_indices = Vec::new();
        for &(x0, y0, x1, y1) in rects {
            if x1 <= x0 || y1 <= y0 {
                continue;
            }
            let tx0 = (x0 / TILE_SIZE).min(cols.saturating_sub(1));
            let tx1 = ((x1 - 1) / TILE_SIZE).min(cols.saturating_sub(1));
            let ty0 = (y0 / TILE_SIZE).min(rows.saturating_sub(1));
            let ty1 = ((y1 - 1) / TILE_SIZE).min(rows.saturating_sub(1));
            for ty in ty0..=ty1 {
                let base = ty * cols;
                for tx in tx0..=tx1 {
                    let idx = base + tx;
                    if !self.touched[idx] {
                        self.touched[idx] = true;
                        cand_indices.push(idx);
                    }
                }
            }
        }
        if cand_indices.is_empty() {
            return Ok(None);
        }
        if cand_indices.len() * 2 >= total {
            return self.encode_bgra(width, height, bgra);
        }

        if self.dirty_mask.len() != total {
            self.dirty_mask.resize(total, false);
        } else {
            self.dirty_mask.fill(false);
        }
        let mut dirty_count = 0usize;
        for &idx in &cand_indices {
            let ty = idx / cols;
            let tx = idx % cols;
            let x0 = tx * TILE_SIZE;
            let y0 = ty * TILE_SIZE;
            let tw = (w - x0).min(TILE_SIZE);
            let th = (h - y0).min(TILE_SIZE);
            let hash = hash_tile_bgra(bgra, w, x0, y0, tw, th);
            if self.prev_hashes[idx] == hash {
                continue;
            }
            self.prev_hashes[idx] = hash;
            self.dirty_mask[idx] = true;
            dirty_count += 1;
        }
        if dirty_count == 0 {
            self.motion_streak = 0;
            return Ok(None);
        }
        if dirty_count > 24 {
            self.motion_streak = self.motion_streak.saturating_add(1);
        } else {
            self.motion_streak = 0;
        }
        let macro_rects = coalesce_dirty_tiles(&mut self.dirty_mask, cols, rows, w, h);
        let (q, samp) = pick_adaptive_jpeg(dirty_count, total, self.motion_streak, self.quality_mode);
        self.last_q = q;
        self.last_chroma_444 = matches!(samp, SamplingFactor::F_1_1);
        self.last_macro_rects = macro_rects.len().min(u16::MAX as usize) as u16;
        let tiles = encode_rects_parallel(bgra, w, &macro_rects, q, samp, &mut self.tile_buf)?;
        if tiles.is_empty() {
            return Ok(None);
        }
        let payload = bincode::serialize(&TileFrame { tiles })?;
        Ok(Some((payload, false)))
    }

    fn encode_bgra(
        &mut self,
        width: u32,
        height: u32,
        bgra: &[u8],
    ) -> Result<Option<(Vec<u8>, bool)>> {
        let w = width as usize;
        let h = height as usize;
        if bgra.len() < w * h * 4 {
            bail!("short bgra buffer");
        }

        let cols = (w + TILE_SIZE - 1) / TILE_SIZE;
        let rows = (h + TILE_SIZE - 1) / TILE_SIZE;
        let total = cols * rows;
        let force_all = self.width != width || self.height != height || self.prev_hashes.len() != total;
        if force_all {
            self.width = width;
            self.height = height;
            self.prev_hashes = vec![0u64; total];
        }
        if self.dirty_mask.len() != total {
            self.dirty_mask.resize(total, false);
        } else {
            self.dirty_mask.fill(false);
        }

        // Phase 1: Parallel tile FNV-1a dirty detection across CPU bands.
        let workers = std::thread::available_parallelism()
            .map(|n| n.get().clamp(2, 8))
            .unwrap_or(4)
            .min(rows.max(1));
        let rows_per_band = (rows + workers - 1) / workers;
        let mut dirty_count = 0usize;

        std::thread::scope(|scope| {
            let mut handles = Vec::with_capacity(workers);
            let mut hash_rem = self.prev_hashes.as_mut_slice();
            let mut mask_rem = self.dirty_mask.as_mut_slice();
            let mut start_ty = 0usize;
            while start_ty < rows {
                let end_ty = (start_ty + rows_per_band).min(rows);
                let band_tiles = (end_ty - start_ty) * cols;
                let (band_hashes, next_hashes) = hash_rem.split_at_mut(band_tiles);
                let (band_mask, next_mask) = mask_rem.split_at_mut(band_tiles);
                hash_rem = next_hashes;
                mask_rem = next_mask;

                handles.push(scope.spawn(move || -> usize {
                    let mut local_dirty = 0usize;
                    for ty in start_ty..end_ty {
                        let y0 = ty * TILE_SIZE;
                        let th = (h - y0).min(TILE_SIZE);
                        for tx in 0..cols {
                            let x0 = tx * TILE_SIZE;
                            let tw = (w - x0).min(TILE_SIZE);
                            let li = (ty - start_ty) * cols + tx;
                            let hash = hash_tile_bgra(bgra, w, x0, y0, tw, th);
                            if !force_all && band_hashes[li] == hash {
                                continue;
                            }
                            band_hashes[li] = hash;
                            band_mask[li] = true;
                            local_dirty += 1;
                        }
                    }
                    local_dirty
                }));
                start_ty = end_ty;
            }
            for h_thread in handles {
                if let Ok(n) = h_thread.join() {
                    dirty_count += n;
                }
            }
        });

        if dirty_count == 0 {
            self.motion_streak = 0;
            return Ok(None);
        }
        if force_all {
            self.motion_streak = 0;
        } else if dirty_count > 24 {
            self.motion_streak = self.motion_streak.saturating_add(1);
        } else {
            self.motion_streak = 0;
        }

        // Phase 2: Coalesce dirty 64x64 tiles into macro-rects & parallel JPEG encode.
        let macro_rects = coalesce_dirty_tiles(&mut self.dirty_mask, cols, rows, w, h);
        let (q, samp) = pick_adaptive_jpeg(dirty_count, total, self.motion_streak, self.quality_mode);
        self.last_q = q;
        self.last_chroma_444 = matches!(samp, SamplingFactor::F_1_1);
        self.last_macro_rects = macro_rects.len().min(u16::MAX as usize) as u16;
        let tiles = encode_rects_parallel(bgra, w, &macro_rects, q, samp, &mut self.tile_buf)?;
        if tiles.is_empty() {
            return Ok(None);
        }

        let payload = bincode::serialize(&TileFrame { tiles })?;
        Ok(Some((payload, force_all)))
    }
}

/// Stateful dirty-tile SIMD JPEG decoder maintaining the persistent desktop BGRA buffer.
pub struct TileJpegDecoder {
    width: u32,
    height: u32,
    bgra: Vec<u8>,
}

impl TileJpegDecoder {
    pub fn new() -> Self {
        Self {
            width: 0,
            height: 0,
            bgra: Vec::new(),
        }
    }
}

impl TileJpegDecoder {
    fn apply_tiles(&mut self, width: u32, height: u32, data: &[u8]) -> Result<()> {
        let w = width as usize;
        let h = height as usize;
        let expected = w * h * 4;
        if self.width != width || self.height != height || self.bgra.len() != expected {
            self.width = width;
            self.height = height;
            self.bgra.resize(expected, 0);
        }

        let frame: TileFrame = bincode::deserialize(data)?;
        let opts = DecoderOptions::default().jpeg_set_out_colorspace(ColorSpace::BGRA);
        if frame.tiles.len() <= 2 {
            for tile in frame.tiles {
                let mut dec = JpegDecoder::new_with_options(tile.jpeg.as_slice(), opts);
                let pixels = dec
                    .decode()
                    .map_err(|e| anyhow::anyhow!("jpeg decode tile: {e:?}"))?;
                let tw = tile.w as usize;
                let th = tile.h as usize;
                let x0 = tile.x as usize;
                let y0 = tile.y as usize;
                if pixels.len() < tw * th * 4 || x0 + tw > w || y0 + th > h {
                    continue;
                }
                for row in 0..th {
                    let src = &pixels[row * tw * 4..(row + 1) * tw * 4];
                    let dst_start = ((y0 + row) * w + x0) * 4;
                    self.bgra[dst_start..dst_start + tw * 4].copy_from_slice(src);
                }
            }
            return Ok(());
        }

        // Parallelize JPEG decode across CPU cores so multi-tile motion frames decode in ~2-3ms.
        let workers = std::thread::available_parallelism()
            .map(|n| n.get().clamp(2, 6))
            .unwrap_or(4)
            .min(frame.tiles.len());
        let chunk_size = (frame.tiles.len() + workers - 1) / workers;
        let mut decoded: Vec<(usize, usize, usize, usize, Vec<u8>)> =
            Vec::with_capacity(frame.tiles.len());
        let mut first_err: Option<anyhow::Error> = None;

        std::thread::scope(|scope| {
            let mut handles = Vec::with_capacity(workers);
            for chunk in frame.tiles.chunks(chunk_size) {
                handles.push(scope.spawn(move || -> Result<Vec<(usize, usize, usize, usize, Vec<u8>)>> {
                    let mut out = Vec::with_capacity(chunk.len());
                    for tile in chunk {
                        let mut dec = JpegDecoder::new_with_options(tile.jpeg.as_slice(), opts);
                        let pixels = dec
                            .decode()
                            .map_err(|e| anyhow::anyhow!("jpeg decode tile: {e:?}"))?;
                        out.push((
                            tile.x as usize,
                            tile.y as usize,
                            tile.w as usize,
                            tile.h as usize,
                            pixels,
                        ));
                    }
                    Ok(out)
                }));
            }
            for h_thread in handles {
                match h_thread.join() {
                    Ok(Ok(mut part)) => decoded.append(&mut part),
                    Ok(Err(e)) => {
                        if first_err.is_none() {
                            first_err = Some(e);
                        }
                    }
                    Err(_) => {
                        if first_err.is_none() {
                            first_err = Some(anyhow::anyhow!("tile jpeg decode worker panicked"));
                        }
                    }
                }
            }
        });
        if let Some(e) = first_err {
            return Err(e);
        }
        for (x0, y0, tw, th, pixels) in decoded {
            if pixels.len() < tw * th * 4 || x0 + tw > w || y0 + th > h {
                continue;
            }
            for row in 0..th {
                let src = &pixels[row * tw * 4..(row + 1) * tw * 4];
                let dst_start = ((y0 + row) * w + x0) * 4;
                self.bgra[dst_start..dst_start + tw * 4].copy_from_slice(src);
            }
        }
        Ok(())
    }
}

impl VideoDecoder for TileJpegDecoder {
    fn decode_to_bgra(&mut self, width: u32, height: u32, data: &[u8]) -> Result<Vec<u8>> {
        self.apply_tiles(width, height, data)?;
        Ok(self.bgra.clone())
    }

    fn decode_into_bgra(
        &mut self,
        width: u32,
        height: u32,
        data: &[u8],
        out: &mut Vec<u8>,
    ) -> Result<()> {
        self.apply_tiles(width, height, data)?;
        if out.len() != self.bgra.len() {
            out.resize(self.bgra.len(), 0);
        }
        out.copy_from_slice(&self.bgra);
        Ok(())
    }
}

/// Legacy LZ4-compressed BGRA codec kept for backwards compatibility.
pub struct Lz4BgraCodec;

impl VideoEncoder for Lz4BgraCodec {
    fn codec(&self) -> VideoCodec {
        VideoCodec::Lz4Bgra
    }

    fn backend(&self) -> EncoderBackend {
        EncoderBackend::Lz4Fallback
    }

    fn encode_bgra(
        &mut self,
        _width: u32,
        _height: u32,
        bgra: &[u8],
    ) -> Result<Option<(Vec<u8>, bool)>> {
        Ok(Some((lz4_flex::compress_prepend_size(bgra), true)))
    }
}

impl VideoDecoder for Lz4BgraCodec {
    fn decode_to_bgra(&mut self, width: u32, height: u32, data: &[u8]) -> Result<Vec<u8>> {
        let out = lz4_flex::decompress_size_prepended(data)
            .map_err(|e| anyhow::anyhow!("lz4 decode: {e}"))?;
        let expected = (width as usize) * (height as usize) * 4;
        if out.len() != expected {
            bail!("decoded frame size {} != expected {}", out.len(), expected);
        }
        Ok(out)
    }
}

pub fn create_encoder_with_config(
    prefer: VideoCodec,
    fps: u32,
    bitrate_bps: u32,
) -> Box<dyn VideoEncoder> {
    match prefer {
        VideoCodec::H264 => {
            match crate::mf_codec::MfH264Encoder::new_probed(fps, bitrate_bps) {
                Ok(enc) => return Box::new(enc),
                Err(e) => {
                    tracing::warn!(
                        "codec: eager H.264 MFT probe failed ({e}), falling back to TileJpeg"
                    );
                }
            }
            Box::new(TileJpegEncoder::new())
        }
        VideoCodec::Lz4Bgra => Box::new(Lz4BgraCodec),
        _ => Box::new(TileJpegEncoder::new()),
    }
}

pub fn create_encoder(prefer: VideoCodec) -> Box<dyn VideoEncoder> {
    create_encoder_with_config(prefer, 60, 25_000_000)
}

pub fn create_decoder(codec: VideoCodec) -> Result<Box<dyn VideoDecoder>> {
    match codec {
        VideoCodec::H264 => Ok(Box::new(crate::mf_codec::MfH264Decoder::new_for_codec(
            VideoCodec::H264,
        )?)),
        VideoCodec::Hevc => Ok(Box::new(crate::mf_codec::MfH264Decoder::new_for_codec(
            VideoCodec::Hevc,
        )?)),
        VideoCodec::TileJpeg => Ok(Box::new(TileJpegDecoder::new())),
        VideoCodec::Lz4Bgra => Ok(Box::new(Lz4BgraCodec)),
        other => bail!("decoder for {other:?} not yet active"),
    }
}

#[cfg(windows)]
mod win_mft {
    use crate::mf_codec::win_mf::{classify_backend, read_friendly_name, MftActivateList};
    use uu_proto::EncoderBackend;
    use windows::Win32::Media::MediaFoundation::{
        IMFActivate, MFMediaType_Video, MFStartup, MFTEnumEx, MFVideoFormat_H264,
        MFVideoFormat_HEVC, MFT_CATEGORY_VIDEO_ENCODER, MFT_ENUM_FLAG_ASYNCMFT,
        MFT_ENUM_FLAG_HARDWARE, MFT_ENUM_FLAG_SORTANDFILTER, MFT_REGISTER_TYPE_INFO, MF_VERSION,
    };
    use windows::Win32::System::Com::{CoInitializeEx, COINIT_MULTITHREADED};

    pub fn probe_hardware_encoders() -> Vec<EncoderBackend> {
        let mut found = Vec::new();
        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            if MFStartup(MF_VERSION, 0).is_err() {
                found.push(EncoderBackend::Lz4Fallback);
                return found;
            }

            // Query BOTH H.264 and HEVC async hardware encoder MFTs (NVENC / AMD AMF / Intel QSV/Arc).
            let flags =
                MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_ASYNCMFT | MFT_ENUM_FLAG_SORTANDFILTER;
            let subtypes = [MFVideoFormat_H264, MFVideoFormat_HEVC];
            for subtype in subtypes {
                let out_info = MFT_REGISTER_TYPE_INFO {
                    guidMajorType: MFMediaType_Video,
                    guidSubtype: subtype,
                };
                let mut activates: *mut Option<IMFActivate> = std::ptr::null_mut();
                let mut count: u32 = 0;
                if MFTEnumEx(
                    MFT_CATEGORY_VIDEO_ENCODER,
                    flags,
                    None,
                    Some(&out_info),
                    &mut activates,
                    &mut count,
                )
                .is_ok()
                    && !activates.is_null()
                    && count > 0
                {
                    let list = MftActivateList::from_raw(activates, count);
                    for act in list.as_slice().iter().flatten() {
                        let name = read_friendly_name(act);
                        let be = classify_backend(&name);
                        if matches!(
                            be,
                            EncoderBackend::Nvenc | EncoderBackend::Amf | EncoderBackend::QuickSync
                        ) && !found.contains(&be)
                        {
                            found.push(be);
                        }
                    }
                }
            }
        }
        found.push(EncoderBackend::MfSoftwareH264);
        found.push(EncoderBackend::Lz4Fallback);
        found
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_tile_jpeg_dirty_skip_and_roundtrip() {
        let mut enc = TileJpegEncoder::new();
        let mut dec = TileJpegDecoder::new();
        let mut frame = vec![0x80u8; 128 * 128 * 4];

        // 1st frame: full keyframe.
        let (pkt1, kf1) = enc.encode_bgra(128, 128, &frame).unwrap().unwrap();
        assert!(kf1);
        let out1 = dec.decode_to_bgra(128, 128, &pkt1).unwrap();
        assert_eq!(out1.len(), frame.len());

        // 2nd identical frame: 0 dirty tiles -> None (0 bytes sent!).
        assert!(enc.encode_bgra(128, 128, &frame).unwrap().is_none());

        // Modify 1 pixel -> only 1 tile re-encoded!
        frame[0] = 0xFF;
        let (pkt2, kf2) = enc.encode_bgra(128, 128, &frame).unwrap().unwrap();
        assert!(!kf2);
        assert!(pkt2.len() < pkt1.len());
        let out2 = dec.decode_to_bgra(128, 128, &pkt2).unwrap();
        assert_eq!(out2.len(), frame.len());
    }

    #[test]
    fn test_tile_jpeg_dirty_rects_parallel_and_zero_alloc_decode() {
        let w = 640u32;
        let h = 384u32;
        let mut enc = TileJpegEncoder::new();
        let mut dec = TileJpegDecoder::new();
        let mut frame = vec![0x40u8; (w * h * 4) as usize];
        let mut out = Vec::new();

        let (pkt1, kf1) = enc.encode_bgra_dirty(w, h, &frame, None).unwrap().unwrap();
        assert!(kf1);
        dec.decode_into_bgra(w, h, &pkt1, &mut out).unwrap();
        assert_eq!(out.len(), frame.len());

        // Modify a region spanning 20 tiles (hits parallel dirty path, <50% of 60 total tiles).
        for y in 0..256usize {
            for x in 0..320usize {
                let off = (y * w as usize + x) * 4;
                frame[off] = 0xE0;
                frame[off + 1] = 0x90;
                frame[off + 2] = 0x30;
            }
        }
        let dirty = [(0usize, 0usize, 320usize, 256usize)];
        let (pkt2, kf2) = enc
            .encode_bgra_dirty(w, h, &frame, Some(&dirty))
            .unwrap()
            .unwrap();
        assert!(!kf2);
        dec.decode_into_bgra(w, h, &pkt2, &mut out).unwrap();
        assert_eq!(out.len(), frame.len());

        // Same dirty rect with no further pixel change -> None.
        assert!(enc
            .encode_bgra_dirty(w, h, &frame, Some(&dirty))
            .unwrap()
            .is_none());
    }

    #[test]
    fn test_coalesce_dirty_tiles_merges_block() {
        // 10x6 tile grid with a solid 4x3 dirty block at (2..6, 1..4) plus 1 isolated tile at (9, 5).
        let cols = 10usize;
        let rows = 6usize;
        let mut mask = vec![false; cols * rows];
        for ty in 1..4 {
            for tx in 2..6 {
                mask[ty * cols + tx] = true;
            }
        }
        mask[5 * cols + 9] = true;

        let rects = coalesce_dirty_tiles(&mut mask, cols, rows, 640, 384);
        assert_eq!(rects.len(), 2);
        assert_eq!(rects[0], (128, 64, 256, 192));
        assert_eq!(rects[1], (576, 320, 64, 64));
    }

    #[test]
    fn test_tile_jpeg_quality_modes_and_meta() {
        let mut enc = TileJpegEncoder::new();
        let frame = vec![0x60u8; 256 * 256 * 4];
        enc.set_quality_mode(4); // Truecolor 4:4:4
        let _ = enc.encode_bgra(256, 256, &frame).unwrap().unwrap();
        let (q, c444, rects) = enc.last_encode_meta();
        assert_eq!(q, 94);
        assert_eq!(pick_adaptive_jpeg(90, 100, 5, 4).0, 84);
        assert!(c444);
        assert!(rects >= 1);

        // Changing quality must refresh unchanged tiles too.
        enc.set_quality_mode(1); // Smooth 4:2:0
        let _ = enc.encode_bgra(256, 256, &frame).unwrap().unwrap();
        let (q2, c444_2, _) = enc.last_encode_meta();
        assert!(q2 <= 50);
        assert!(!c444_2);
    }
}
