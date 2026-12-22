use anyhow::Result;

/// Per-frame capture stage timing breakdown (microseconds) for diagnostics.
#[derive(Debug, Clone, Copy, Default)]
pub struct CaptureTimings {
    pub acq_us: u64,
    pub copy_us: u64,
    pub map_us: u64,
    pub dirty_rects: u32,
    pub move_rects: u32,
    pub full_copy: bool,
}

/// One captured BGRA desktop frame.
pub struct CapturedFrame {
    pub width: u32,
    pub height: u32,
    pub bgra: Vec<u8>,
}

/// High-FPS desktop capturer.
/// On Windows:
///   1. Primary: **DXGI Desktop Duplication** (`IDXGIOutputDuplication`) with a
///      2-slot pipelined staging ring (`GetFrameMoveRects` + `GetFrameDirtyRects`
///      + `CopySubresourceRegion` + `Flush` + immediate `ReleaseFrame` before
///      mapping the previous slot) so GPU-less WARP/CVGDOD readback overlaps
///      with capture & encoding instead of stalling the pipeline.
///   2. Fallback: Persistent `CreateDIBSection` GDI capturer for headless VMs
///      where DXGI duplication is unsupported.
pub struct ScreenCapturer {
    #[cfg(windows)]
    inner: win_cap::WinCapturer,
}

impl ScreenCapturer {
    pub fn new() -> Result<Self> {
        Self::new_with_opts(0, false)
    }

    pub fn new_with_opts(monitor_index: u32, force_gdi: bool) -> Result<Self> {
        #[cfg(windows)]
        {
            Ok(Self {
                inner: win_cap::WinCapturer::new_with_opts(monitor_index, force_gdi)?,
            })
        }
        #[cfg(not(windows))]
        {
            let _ = (monitor_index, force_gdi);
            Ok(Self {})
        }
    }

    pub fn is_dxgi(&self) -> bool {
        #[cfg(windows)]
        {
            self.inner.is_dxgi()
        }
        #[cfg(not(windows))]
        {
            false
        }
    }

    pub fn black_screen_guard(&self) -> bool {
        #[cfg(windows)]
        {
            self.inner.black_screen_guard()
        }
        #[cfg(not(windows))]
        {
            false
        }
    }

    pub fn set_force_gdi(&mut self, force: bool) {
        #[cfg(windows)]
        {
            self.inner.set_force_gdi(force);
        }
        #[cfg(not(windows))]
        {
            let _ = force;
        }
    }

    pub fn set_monitor(&mut self, monitor_index: u32) {
        #[cfg(windows)]
        {
            self.inner.set_monitor(monitor_index);
        }
        #[cfg(not(windows))]
        {
            let _ = monitor_index;
        }
    }

    pub fn monitor_rect(&self) -> (i32, i32, u32, u32) {
        #[cfg(windows)]
        {
            self.inner.monitor_rect()
        }
        #[cfg(not(windows))]
        {
            (0, 0, 1920, 1080)
        }
    }

    pub fn last_timings(&self) -> CaptureTimings {
        #[cfg(windows)]
        {
            self.inner.last_timings()
        }
        #[cfg(not(windows))]
        {
            CaptureTimings::default()
        }
    }

    /// Returns clamped `(x0, y0, x1, y1)` dirty rectangles from the last partial
    /// DXGI capture (when no full copy and no move rects occurred), allowing
    /// downstream encoders like `TileJpegEncoder` to skip unchanged tiles.
    pub fn last_dirty_rects(&self) -> Option<&[(usize, usize, usize, usize)]> {
        #[cfg(windows)]
        {
            self.inner.last_dirty_rects()
        }
        #[cfg(not(windows))]
        {
            None
        }
    }

    /// Captures the next desktop frame into `buf`. Returns `Ok(None)` when the
    /// desktop has not changed within the wait window (zero wasted encode/bandwidth).
    pub fn capture_into(&mut self, buf: &mut Vec<u8>) -> Result<Option<(u32, u32)>> {
        #[cfg(windows)]
        {
            self.inner.capture_into(buf)
        }
        #[cfg(not(windows))]
        {
            let (w, h) = (640u32, 360u32);
            buf.resize((w * h * 4) as usize, 0x20u8);
            Ok(Some((w, h)))
        }
    }

    pub fn capture(&mut self) -> Result<Option<CapturedFrame>> {
        let mut bgra = Vec::new();
        match self.capture_into(&mut bgra)? {
            Some((width, height)) => Ok(Some(CapturedFrame { width, height, bgra })),
            None => Ok(None),
        }
    }
}

#[cfg(windows)]
pub(crate) unsafe fn find_dxgi_output_by_index(
    monitor_index: u32,
) -> anyhow::Result<(
    windows::Win32::Graphics::Dxgi::IDXGIAdapter1,
    windows::Win32::Graphics::Dxgi::IDXGIOutput1,
    windows::Win32::Graphics::Dxgi::DXGI_OUTPUT_DESC,
)> {
    use windows::core::Interface;
    use windows::Win32::Graphics::Dxgi::{CreateDXGIFactory1, IDXGIFactory1, IDXGIOutput1};

    let factory: IDXGIFactory1 = CreateDXGIFactory1()?;
    let mut attached = Vec::new();
    for ai in 0..16u32 {
        let Ok(adapter) = factory.EnumAdapters1(ai) else {
            break;
        };
        for oi in 0..16u32 {
            let Ok(output) = adapter.EnumOutputs(oi) else {
                break;
            };
            let Ok(desc) = output.GetDesc() else {
                continue;
            };
            if !desc.AttachedToDesktop.as_bool() {
                continue;
            }
            let r = desc.DesktopCoordinates;
            if r.right <= r.left || r.bottom <= r.top {
                continue;
            }
            let Ok(output1) = output.cast::<IDXGIOutput1>() else {
                continue;
            };
            let primary = r.left <= 0 && r.right > 0 && r.top <= 0 && r.bottom > 0;
            attached.push((!primary, r.left, r.top, adapter.clone(), output1, desc));
        }
    }
    attached.sort_by_key(|t| (t.0, t.1, t.2));
    if !attached.is_empty() {
        let pick = (monitor_index as usize).min(attached.len() - 1);
        let (_, _, _, adapter, output1, desc) = attached.swap_remove(pick);
        return Ok((adapter, output1, desc));
    }
    let adapter = factory.EnumAdapters1(0)?;
    let output = adapter.EnumOutputs(0)?;
    let desc = output.GetDesc()?;
    let output1: IDXGIOutput1 = output.cast()?;
    Ok((adapter, output1, desc))
}

#[cfg(windows)]
pub(crate) unsafe fn duplicate_output_compat(
    output1: &windows::Win32::Graphics::Dxgi::IDXGIOutput1,
    device: &windows::Win32::Graphics::Direct3D11::ID3D11Device,
) -> anyhow::Result<windows::Win32::Graphics::Dxgi::IDXGIOutputDuplication> {
    use windows::core::Interface;
    use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;
    use windows::Win32::Graphics::Dxgi::IDXGIOutput5;

    // Prefer IDXGIOutput5::DuplicateOutput1 requesting BGRA8 so HDR/10-bit/WCG
    // gaming monitors automatically tonemap cleanly instead of failing or returning black.
    if let Ok(output5) = output1.cast::<IDXGIOutput5>() {
        let fmts = [DXGI_FORMAT_B8G8R8A8_UNORM];
        if let Ok(dupl) = output5.DuplicateOutput1(device, 0, &fmts) {
            return Ok(dupl);
        }
    }
    Ok(output1.DuplicateOutput(device)?)
}

#[cfg(windows)]
mod win_cap {
    use super::{duplicate_output_compat, find_dxgi_output_by_index, CaptureTimings};
    use crate::display::{is_frame_all_black, list_displays};
    use anyhow::{bail, Result};
    use std::ffi::c_void;
    use std::time::Instant;
    use tracing::{info, warn};
    use windows::core::Interface;
    use windows::Win32::Foundation::RECT;
    use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_UNKNOWN;
    use windows::Win32::Graphics::Direct3D11::{
        D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D, D3D11_BOX,
        D3D11_CPU_ACCESS_READ, D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_MAPPED_SUBRESOURCE,
        D3D11_MAP_READ, D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC, D3D11_USAGE_STAGING,
    };
    use windows::Win32::Graphics::Dxgi::{
        IDXGIAdapter, IDXGIOutputDuplication, DXGI_ERROR_ACCESS_LOST, DXGI_ERROR_WAIT_TIMEOUT,
        DXGI_OUTDUPL_FRAME_INFO, DXGI_OUTDUPL_MOVE_RECT,
    };
    use windows::Win32::Graphics::Gdi::{
        BitBlt, CreateCompatibleDC, CreateDIBSection, DeleteDC, DeleteObject, GetDC, ReleaseDC,
        SelectObject, BITMAPINFO, BITMAPINFOHEADER, BI_RGB, CAPTUREBLT, DIB_RGB_COLORS, HBITMAP,
        HDC, HGDIOBJ, SRCCOPY,
    };
    use windows::Win32::System::StationsAndDesktops::{
        CloseDesktop, OpenInputDesktop, SetThreadDesktop, DESKTOP_ACCESS_FLAGS,
    };
    use windows::Win32::UI::WindowsAndMessaging::{GetSystemMetrics, SM_CXSCREEN, SM_CYSCREEN};

    struct StagingSlot {
        tex: ID3D11Texture2D,
        width: u32,
        height: u32,
        pending: bool,
        full_copy: bool,
        dirty_rects: Vec<(usize, usize, usize, usize)>,
        move_rects: Vec<DXGI_OUTDUPL_MOVE_RECT>,
        acq_us: u64,
        copy_us: u64,
    }

    struct DxgiState {
        device: ID3D11Device,
        context: ID3D11DeviceContext,
        dupl: IDXGIOutputDuplication,
        slots: [Option<StagingSlot>; 2],
        write_idx: usize,
        width: u32,
        height: u32,
        mon_x: i32,
        mon_y: i32,
        has_full_frame: bool,
        dirty_buf: Vec<RECT>,
        move_buf: Vec<DXGI_OUTDUPL_MOVE_RECT>,
        last_dirty: Vec<(usize, usize, usize, usize)>,
        last_partial_dirty_only: bool,
        move_scratch: Vec<u8>,
        last_timings: CaptureTimings,
    }

    #[inline]
    fn clamp_rect(r: RECT, w: i32, h: i32) -> Option<(usize, usize, usize, usize)> {
        let l = r.left.clamp(0, w);
        let t = r.top.clamp(0, h);
        let ri = r.right.clamp(0, w);
        let b = r.bottom.clamp(0, h);
        if ri > l && b > t {
            Some((l as usize, t as usize, ri as usize, b as usize))
        } else {
            None
        }
    }

    impl DxgiState {
        fn init(monitor_index: u32) -> Result<Self> {
            unsafe {
                let (adapter1, output1, odesc) = find_dxgi_output_by_index(monitor_index)?;
                let adapter: IDXGIAdapter = adapter1.cast()?;
                let mut device: Option<ID3D11Device> = None;
                let mut context: Option<ID3D11DeviceContext> = None;
                D3D11CreateDevice(
                    Some(&adapter),
                    D3D_DRIVER_TYPE_UNKNOWN,
                    None,
                    D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                    None,
                    D3D11_SDK_VERSION,
                    Some(&mut device),
                    None,
                    Some(&mut context),
                )?;
                let device = device.ok_or_else(|| anyhow::anyhow!("D3D11 device is null"))?;
                let context = context.ok_or_else(|| anyhow::anyhow!("D3D11 context is null"))?;
                let dupl = duplicate_output_compat(&output1, &device)?;
                let dupl_desc = dupl.GetDesc();
                let mon_x = odesc.DesktopCoordinates.left;
                let mon_y = odesc.DesktopCoordinates.top;
                info!(
                    "capture: initialized 2-slot pipelined DXGI Desktop Duplication (mon={}, sysmem={}, {}x{} @{},{})",
                    monitor_index,
                    dupl_desc.DesktopImageInSystemMemory.as_bool(),
                    dupl_desc.ModeDesc.Width,
                    dupl_desc.ModeDesc.Height,
                    mon_x,
                    mon_y
                );
                Ok(Self {
                    device,
                    context,
                    dupl,
                    slots: [None, None],
                    write_idx: 0,
                    width: dupl_desc.ModeDesc.Width,
                    height: dupl_desc.ModeDesc.Height,
                    mon_x,
                    mon_y,
                    has_full_frame: false,
                    dirty_buf: Vec::with_capacity(64),
                    move_buf: Vec::with_capacity(16),
                    last_dirty: Vec::with_capacity(64),
                    last_partial_dirty_only: false,
                    move_scratch: Vec::new(),
                    last_timings: CaptureTimings::default(),
                })
            }
        }

        fn ensure_slot(&mut self, idx: usize, desc: &D3D11_TEXTURE2D_DESC) -> Result<()> {
            let need_new = match self.slots[idx] {
                Some(ref s) => s.width != desc.Width || s.height != desc.Height,
                None => true,
            };
            if need_new {
                let mut sdesc = *desc;
                sdesc.Usage = D3D11_USAGE_STAGING;
                sdesc.BindFlags = 0;
                sdesc.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as u32;
                sdesc.MiscFlags = 0;
                let mut tex_opt: Option<ID3D11Texture2D> = None;
                unsafe {
                    self.device.CreateTexture2D(&sdesc, None, Some(&mut tex_opt))?;
                }
                let tex = tex_opt.ok_or_else(|| anyhow::anyhow!("CreateTexture2D staging null"))?;
                self.slots[idx] = Some(StagingSlot {
                    tex,
                    width: desc.Width,
                    height: desc.Height,
                    pending: false,
                    full_copy: false,
                    dirty_rects: Vec::with_capacity(64),
                    move_rects: Vec::with_capacity(16),
                    acq_us: 0,
                    copy_us: 0,
                });
            }
            Ok(())
        }

        fn apply_move_rects_slice(
            move_scratch: &mut Vec<u8>,
            bgra: &mut [u8],
            w: usize,
            h: usize,
            moves: &[DXGI_OUTDUPL_MOVE_RECT],
        ) {
            let row_bytes = w * 4;
            for &m in moves {
                let Some((dx0, dy0, dx1, dy1)) = clamp_rect(m.DestinationRect, w as i32, h as i32) else {
                    continue;
                };
                let rw = dx1 - dx0;
                let rh = dy1 - dy0;
                let sx0 = m.SourcePoint.x;
                let sy0 = m.SourcePoint.y;
                if sx0 < 0 || sy0 < 0 {
                    continue;
                }
                let sx0 = sx0 as usize;
                let sy0 = sy0 as usize;
                if sx0 + rw > w || sy0 + rh > h {
                    continue;
                }
                let span_bytes = rw * 4;
                let need_bytes = span_bytes * rh;
                if move_scratch.len() < need_bytes {
                    move_scratch.resize(need_bytes, 0);
                }
                for row in 0..rh {
                    let src_off = (sy0 + row) * row_bytes + sx0 * 4;
                    let tmp_off = row * span_bytes;
                    move_scratch[tmp_off..tmp_off + span_bytes]
                        .copy_from_slice(&bgra[src_off..src_off + span_bytes]);
                }
                for row in 0..rh {
                    let dst_off = (dy0 + row) * row_bytes + dx0 * 4;
                    let tmp_off = row * span_bytes;
                    bgra[dst_off..dst_off + span_bytes]
                        .copy_from_slice(&move_scratch[tmp_off..tmp_off + span_bytes]);
                }
            }
        }

        unsafe fn drain_slot(
            &mut self,
            idx: usize,
            bgra: &mut Vec<u8>,
        ) -> Result<Option<(u32, u32)>> {
            let Some(slot) = self.slots[idx].as_mut() else {
                return Ok(None);
            };
            if !slot.pending {
                return Ok(None);
            }
            let w = slot.width as usize;
            let h = slot.height as usize;
            let row_bytes = w * 4;
            let total_bytes = row_bytes * h;
            if bgra.len() != total_bytes {
                bgra.resize(total_bytes, 0);
            }

            let t_map = Instant::now();
            if !slot.full_copy && !slot.move_rects.is_empty() {
                Self::apply_move_rects_slice(
                    &mut self.move_scratch,
                    bgra,
                    w,
                    h,
                    &slot.move_rects,
                );
            }

            if slot.full_copy || !slot.dirty_rects.is_empty() {
                let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
                self.context
                    .Map(&slot.tex, 0, D3D11_MAP_READ, 0, Some(&mut mapped))?;
                let pitch = mapped.RowPitch as usize;
                let src_base = mapped.pData as *const u8;
                if slot.full_copy {
                    if pitch == row_bytes {
                        let src = std::slice::from_raw_parts(src_base, total_bytes);
                        bgra.copy_from_slice(src);
                    } else {
                        for y in 0..h {
                            let src =
                                std::slice::from_raw_parts(src_base.add(y * pitch), row_bytes);
                            bgra[y * row_bytes..(y + 1) * row_bytes].copy_from_slice(src);
                        }
                    }
                } else {
                    for &(x0, y0, x1, y1) in &slot.dirty_rects {
                        let span_bytes = (x1 - x0) * 4;
                        for y in y0..y1 {
                            let src = std::slice::from_raw_parts(
                                src_base.add(y * pitch + x0 * 4),
                                span_bytes,
                            );
                            let dst_off = y * row_bytes + x0 * 4;
                            bgra[dst_off..dst_off + span_bytes].copy_from_slice(src);
                        }
                    }
                }
                self.context.Unmap(&slot.tex, 0);
            }
            let map_us = t_map.elapsed().as_micros() as u64;

            let full_copy = slot.full_copy;
            let dirty_len = slot.dirty_rects.len() as u32;
            let move_len = slot.move_rects.len() as u32;
            let acq_us = slot.acq_us;
            let copy_us = slot.copy_us;
            let sw = slot.width;
            let sh = slot.height;
            slot.pending = false;

            self.last_dirty.clear();
            if !full_copy && move_len == 0 && dirty_len > 0 {
                self.last_dirty.extend_from_slice(&slot.dirty_rects);
                self.last_partial_dirty_only = true;
            } else {
                self.last_partial_dirty_only = false;
            }
            self.last_timings = CaptureTimings {
                acq_us,
                copy_us,
                map_us,
                dirty_rects: dirty_len,
                move_rects: move_len,
                full_copy,
            };
            Ok(Some((sw, sh)))
        }

        fn capture_frame_into(&mut self, bgra: &mut Vec<u8>) -> Result<Option<(u32, u32)>> {
            unsafe {
                let prev_idx = 1 - self.write_idx;
                let t_acq = Instant::now();
                let mut frame_info = DXGI_OUTDUPL_FRAME_INFO::default();
                let mut resource = None;
                // Wait 0-2ms when a previous frame is already queued in the ring so we drain promptly,
                // or 4ms when idle.
                let prev_pending = self.slots[prev_idx].as_ref().map(|s| s.pending).unwrap_or(false);
                let wait_ms = if prev_pending { 0 } else { 2 };
                match self.dupl.AcquireNextFrame(wait_ms, &mut frame_info, &mut resource) {
                    Ok(()) => {}
                    Err(e) if e.code() == DXGI_ERROR_WAIT_TIMEOUT => {
                        if prev_pending {
                            return self.drain_slot(prev_idx, bgra);
                        }
                        return Ok(None);
                    }
                    Err(e) if e.code() == DXGI_ERROR_ACCESS_LOST => {
                        bail!("DXGI_ERROR_ACCESS_LOST");
                    }
                    Err(e) => return Err(e.into()),
                }
                let acq_us = t_acq.elapsed().as_micros() as u64;

                if frame_info.LastPresentTime == 0 && frame_info.AccumulatedFrames == 0 {
                    let _ = self.dupl.ReleaseFrame();
                    if prev_pending {
                        return self.drain_slot(prev_idx, bgra);
                    }
                    return Ok(None);
                }

                let mut submitted = false;
                let submit_res = (|| -> Result<()> {
                    let res_obj = resource.ok_or_else(|| anyhow::anyhow!("empty dxgi resource"))?;
                    let tex: ID3D11Texture2D = res_obj.cast()?;
                    let mut desc = D3D11_TEXTURE2D_DESC::default();
                    tex.GetDesc(&mut desc);

                    if self.width != desc.Width || self.height != desc.Height {
                        self.slots = [None, None];
                        self.width = desc.Width;
                        self.height = desc.Height;
                        self.has_full_frame = false;
                    }

                    let w = self.width as usize;
                    let h = self.height as usize;
                    let total_bytes = w * h * 4;
                    let prev_will_init_full = self.slots[prev_idx]
                        .as_ref()
                        .map(|s| {
                            s.pending
                                && s.full_copy
                                && s.width == self.width
                                && s.height == self.height
                        })
                        .unwrap_or(false);
                    let mut need_full_copy = !self.has_full_frame
                        || (!prev_will_init_full && bgra.len() != total_bytes);

                    let cur_idx = self.write_idx;
                    self.ensure_slot(cur_idx, &desc)?;

                    let mut dirty_rects = Vec::new();
                    let mut move_rects = Vec::new();

                    if !need_full_copy {
                        let meta_bytes = frame_info.TotalMetadataBufferSize as usize;
                        if meta_bytes > 0 {
                            let move_elem = std::mem::size_of::<DXGI_OUTDUPL_MOVE_RECT>();
                            let move_cap = (meta_bytes / move_elem) + 1;
                            if self.move_buf.len() < move_cap {
                                self.move_buf.resize(move_cap, DXGI_OUTDUPL_MOVE_RECT::default());
                            }
                            let mut move_req_bytes = 0u32;
                            let move_ok = self
                                .dupl
                                .GetFrameMoveRects(
                                    (self.move_buf.len() * move_elem) as u32,
                                    self.move_buf.as_mut_ptr(),
                                    &mut move_req_bytes,
                                )
                                .is_ok();

                            let rect_elem = std::mem::size_of::<RECT>();
                            let dirty_cap = (meta_bytes / rect_elem) + 1;
                            if self.dirty_buf.len() < dirty_cap {
                                self.dirty_buf.resize(dirty_cap, RECT::default());
                            }
                            let mut dirty_req_bytes = 0u32;
                            let dirty_ok = self
                                .dupl
                                .GetFrameDirtyRects(
                                    (self.dirty_buf.len() * rect_elem) as u32,
                                    self.dirty_buf.as_mut_ptr(),
                                    &mut dirty_req_bytes,
                                )
                                .is_ok();

                            if move_ok && dirty_ok {
                                let move_count = (move_req_bytes as usize) / move_elem;
                                let dirty_count = (dirty_req_bytes as usize) / rect_elem;
                                let mut dirty_area: u64 = 0;
                                dirty_rects.reserve(dirty_count);
                                for i in 0..dirty_count {
                                    if let Some(r) =
                                        clamp_rect(self.dirty_buf[i], w as i32, h as i32)
                                    {
                                        dirty_area += ((r.2 - r.0) * (r.3 - r.1)) as u64;
                                        dirty_rects.push(r);
                                    }
                                }
                                if move_count == 0 && dirty_rects.is_empty() {
                                    return Ok(());
                                }
                                let frame_area = (w * h) as u64;
                                if dirty_area * 100 >= frame_area * 65 {
                                    need_full_copy = true;
                                } else if move_count > 0 {
                                    move_rects.extend_from_slice(&self.move_buf[..move_count]);
                                }
                            } else {
                                need_full_copy = true;
                            }
                        } else if frame_info.AccumulatedFrames == 0 {
                            return Ok(());
                        } else {
                            need_full_copy = true;
                        }
                    }

                    let t_copy = Instant::now();
                    let slot = self.slots[cur_idx].as_mut().unwrap();
                    if need_full_copy {
                        self.context.CopyResource(&slot.tex, &tex);
                        self.has_full_frame = true;
                    } else if !dirty_rects.is_empty() {
                        for &(x0, y0, x1, y1) in &dirty_rects {
                            let src_box = D3D11_BOX {
                                left: x0 as u32,
                                top: y0 as u32,
                                front: 0,
                                right: x1 as u32,
                                bottom: y1 as u32,
                                back: 1,
                            };
                            self.context.CopySubresourceRegion(
                                &slot.tex,
                                0,
                                x0 as u32,
                                y0 as u32,
                                0,
                                &tex,
                                0,
                                Some(&src_box),
                            );
                        }
                    }
                    // Kick WARP/GPU async execution immediately BEFORE ReleaseFrame & previous-slot Map!
                    self.context.Flush();
                    let copy_us = t_copy.elapsed().as_micros() as u64;

                    slot.pending = true;
                    slot.full_copy = need_full_copy;
                    slot.dirty_rects = dirty_rects;
                    slot.move_rects = move_rects;
                    slot.acq_us = acq_us;
                    slot.copy_us = copy_us;
                    submitted = true;
                    Ok(())
                })();

                // Always release DXGI desktop frame IMMEDIATELY before any staging CPU Map!
                let _ = self.dupl.ReleaseFrame();
                submit_res?;

                if submitted {
                    // Drain the JUST-captured slot immediately (0 extra frame delay!) instead of
                    // holding it in a 2-slot ring until the next desktop paint arrives (+45..100ms lag).
                    let cur_idx = self.write_idx;
                    self.write_idx = 1 - cur_idx;
                    return self.drain_slot(cur_idx, bgra);
                }

                if prev_pending {
                    return self.drain_slot(prev_idx, bgra);
                }
                Ok(None)
            }
        }
    }

    pub struct WinCapturer {
        monitor_index: u32,
        force_gdi: bool,
        black_screen_guard: bool,
        dxgi_black_streak: u32,
        mon_x: i32,
        mon_y: i32,
        dxgi: Option<DxgiState>,
        dxgi_next_retry: u64,
        dxgi_retry_backoff: u64,
        dxgi_consec_losses: u32,
        dxgi_last_loss: Option<Instant>,
        dxgi_loss_burst: u32,
        width: u32,
        height: u32,
        mem_dc: HDC,
        bmp: HBITMAP,
        old_obj: HGDIOBJ,
        bits: *const u8,
        frame_count: u64,
        last_gdi_timings: CaptureTimings,
    }

    unsafe impl Send for WinCapturer {}

    impl WinCapturer {
        pub fn new_with_opts(monitor_index: u32, force_gdi: bool) -> Result<Self> {
            Self::sync_input_desktop();
            let dxgi = if force_gdi {
                info!("capture: anti-black-screen GDI compatibility mode active (mon={monitor_index})");
                None
            } else {
                match DxgiState::init(monitor_index) {
                    Ok(d) => Some(d),
                    Err(e) => {
                        warn!("DXGI Desktop Duplication unavailable ({e}), using GDI DIBSection fallback");
                        None
                    }
                }
            };
            let (mon_x, mon_y) = dxgi
                .as_ref()
                .map(|d| (d.mon_x, d.mon_y))
                .unwrap_or((0, 0));
            Ok(Self {
                monitor_index,
                force_gdi,
                black_screen_guard: force_gdi,
                dxgi_black_streak: 0,
                mon_x,
                mon_y,
                dxgi,
                dxgi_next_retry: 60,
                dxgi_retry_backoff: 60,
                dxgi_consec_losses: 0,
                dxgi_last_loss: None,
                dxgi_loss_burst: 0,
                width: 0,
                height: 0,
                mem_dc: HDC::default(),
                bmp: HBITMAP::default(),
                old_obj: HGDIOBJ::default(),
                bits: std::ptr::null(),
                frame_count: 0,
                last_gdi_timings: CaptureTimings::default(),
            })
        }

        pub fn black_screen_guard(&self) -> bool {
            self.black_screen_guard
        }

        pub fn set_force_gdi(&mut self, force: bool) {
            self.force_gdi = force;
            self.black_screen_guard = force;
            self.dxgi_black_streak = 0;
            if force {
                self.dxgi = None;
                info!("capture: switched to anti-black-screen GDI mode");
            } else {
                self.dxgi_next_retry = self.frame_count;
                self.dxgi_retry_backoff = 60;
                self.dxgi_consec_losses = 0;
            }
        }

        pub fn set_monitor(&mut self, monitor_index: u32) {
            if self.monitor_index == monitor_index {
                return;
            }
            self.monitor_index = monitor_index;
            self.dxgi = None;
            self.release_gdi();
            self.dxgi_black_streak = 0;
            self.dxgi_consec_losses = 0;
            self.dxgi_next_retry = self.frame_count;
            if !self.force_gdi {
                Self::sync_input_desktop();
                if let Ok(fresh) = DxgiState::init(monitor_index) {
                    self.mon_x = fresh.mon_x;
                    self.mon_y = fresh.mon_y;
                    self.dxgi = Some(fresh);
                }
            }
            if self.dxgi.is_none() {
                let (mx, my, _, _) = self.monitor_rect();
                self.mon_x = mx;
                self.mon_y = my;
            }
            info!("capture: switched active monitor to index={monitor_index} (origin={},{})", self.mon_x, self.mon_y);
        }

        pub fn monitor_rect(&self) -> (i32, i32, u32, u32) {
            if let Some(ref dx) = self.dxgi {
                if dx.width > 0 && dx.height > 0 {
                    return (dx.mon_x, dx.mon_y, dx.width, dx.height);
                }
            }
            let displays = list_displays();
            if !displays.is_empty() {
                let d = &displays[(self.monitor_index as usize).min(displays.len() - 1)];
                return (d.x, d.y, d.width, d.height);
            }
            unsafe {
                let w = GetSystemMetrics(SM_CXSCREEN).max(1) as u32;
                let h = GetSystemMetrics(SM_CYSCREEN).max(1) as u32;
                (0, 0, w, h)
            }
        }

        fn sync_input_desktop() {
            unsafe {
                if let Ok(desk) =
                    OpenInputDesktop(Default::default(), false, DESKTOP_ACCESS_FLAGS(0x01FF))
                {
                    let _ = SetThreadDesktop(desk);
                    let _ = CloseDesktop(desk);
                }
            }
        }

        pub fn is_dxgi(&self) -> bool {
            self.dxgi.is_some()
        }

        pub fn last_timings(&self) -> CaptureTimings {
            if let Some(ref dx) = self.dxgi {
                dx.last_timings
            } else {
                self.last_gdi_timings
            }
        }

        pub fn last_dirty_rects(&self) -> Option<&[(usize, usize, usize, usize)]> {
            if let Some(ref dx) = self.dxgi {
                if dx.last_partial_dirty_only {
                    return Some(&dx.last_dirty);
                }
            }
            None
        }

        pub fn capture_into(&mut self, buf: &mut Vec<u8>) -> Result<Option<(u32, u32)>> {
            if !self.force_gdi {
                if let Some(ref mut dx) = self.dxgi {
                    match dx.capture_frame_into(buf) {
                        Ok(Some((w, h))) => {
                            self.dxgi_consec_losses = 0;
                            self.dxgi_retry_backoff = 60;
                            if self
                                .dxgi_last_loss
                                .is_some_and(|t| t.elapsed() >= std::time::Duration::from_secs(10))
                            {
                                self.dxgi_loss_burst = 0;
                                self.dxgi_last_loss = None;
                            }
                            self.mon_x = dx.mon_x;
                            self.mon_y = dx.mon_y;
                            if is_frame_all_black(buf, w, h) {
                                self.dxgi_black_streak = self.dxgi_black_streak.saturating_add(1);
                                if self.dxgi_black_streak >= 8 {
                                    // Probe GDI on the same monitor rect: if the physical monitor is
                                    // actually lit (e.g. disabled PnP monitor / fullscreen game),
                                    // GDI returns live pixels while DXGI returned solid black.
                                    let mut probe = Vec::new();
                                    if let Ok((gw, gh)) = self.capture_gdi_into(&mut probe) {
                                        if !is_frame_all_black(&probe, gw, gh) {
                                            warn!(
                                                "capture: DXGI returned 8 consecutive black frames while monitor is lit -> engaging anti-black-screen GDI guard!"
                                            );
                                            self.dxgi = None;
                                            self.black_screen_guard = true;
                                            self.dxgi_retry_backoff = 900;
                                            self.dxgi_next_retry =
                                                self.frame_count.wrapping_add(self.dxgi_retry_backoff);
                                            self.dxgi_black_streak = 0;
                                            *buf = probe;
                                            return Ok(Some((gw, gh)));
                                        }
                                    }
                                    self.dxgi_black_streak = 0;
                                }
                            } else {
                                self.dxgi_black_streak = 0;
                                self.black_screen_guard = false;
                            }
                            return Ok(Some((w, h)));
                        }
                        Ok(None) => return Ok(None),
                        Err(e) => {
                            // CRITICAL: Always drop the dead IDXGIOutputDuplication BEFORE creating a
                            // new one, otherwise WDDM immediately invalidates the fresh duplication
                            // with DXGI_ERROR_ACCESS_LOST in an infinite 0-FPS livelock.
                            self.dxgi = None;
                            self.dxgi_consec_losses = self.dxgi_consec_losses.saturating_add(1);
                            let now = Instant::now();
                            if self
                                .dxgi_last_loss
                                .is_some_and(|t| now.saturating_duration_since(t) <= std::time::Duration::from_secs(10))
                            {
                                self.dxgi_loss_burst = self.dxgi_loss_burst.saturating_add(1);
                            } else {
                                self.dxgi_loss_burst = 1;
                            }
                            self.dxgi_last_loss = Some(now);
                            if self.dxgi_loss_burst >= 4 {
                                // Repeatedly losing DXGI within 10s (e.g. virtual/headless drivers)
                                // causes constant reinit thrash and log spam; stay on GDI longer.
                                self.dxgi_retry_backoff = 900;
                                self.dxgi_next_retry =
                                    self.frame_count.wrapping_add(self.dxgi_retry_backoff);
                                if self.dxgi_loss_burst == 4 || self.dxgi_loss_burst % 20 == 0 {
                                    warn!(
                                        "DXGI capture thrashing ({} losses within 10s: {e}), staying on GDI for {} frames",
                                        self.dxgi_loss_burst, self.dxgi_retry_backoff
                                    );
                                }
                            } else if self.dxgi_consec_losses <= 2 {
                                warn!(
                                    "DXGI capture lost ({e}, attempt {}), reinitializing",
                                    self.dxgi_consec_losses
                                );
                                std::thread::sleep(std::time::Duration::from_millis(60));
                                Self::sync_input_desktop();
                                match DxgiState::init(self.monitor_index) {
                                    Ok(fresh) => {
                                        self.mon_x = fresh.mon_x;
                                        self.mon_y = fresh.mon_y;
                                        self.dxgi = Some(fresh);
                                        return Ok(None);
                                    }
                                    Err(err2) => {
                                        warn!(
                                            "DXGI reinit deferred ({err2}), temporarily falling back to GDI"
                                        );
                                        self.dxgi_retry_backoff = 120;
                                        self.dxgi_next_retry =
                                            self.frame_count.wrapping_add(self.dxgi_retry_backoff);
                                    }
                                }
                            } else {
                                self.dxgi_retry_backoff =
                                    (self.dxgi_retry_backoff.saturating_mul(2)).clamp(120, 600);
                                self.dxgi_next_retry =
                                    self.frame_count.wrapping_add(self.dxgi_retry_backoff);
                                warn!(
                                    "DXGI capture repeatedly lost ({}x: {e}), falling back to GDI for {} frames",
                                    self.dxgi_consec_losses, self.dxgi_retry_backoff
                                );
                            }
                        }
                    }
                } else if self.frame_count >= self.dxgi_next_retry {
                    Self::sync_input_desktop();
                    match DxgiState::init(self.monitor_index) {
                        Ok(fresh) => {
                            info!("capture: recovered DXGI Desktop Duplication");
                            self.mon_x = fresh.mon_x;
                            self.mon_y = fresh.mon_y;
                            self.dxgi = Some(fresh);
                            self.dxgi_consec_losses = 1;
                            self.dxgi_black_streak = 0;
                            return Ok(None);
                        }
                        Err(_) => {
                            self.dxgi_retry_backoff =
                                (self.dxgi_retry_backoff.saturating_mul(2)).clamp(120, 600);
                            self.dxgi_next_retry =
                                self.frame_count.wrapping_add(self.dxgi_retry_backoff);
                        }
                    }
                }
            }

            let (w, h) = self.capture_gdi_into(buf)?;
            Ok(Some((w, h)))
        }

        fn release_gdi(&mut self) {
            unsafe {
                if !self.mem_dc.is_invalid() {
                    if !self.old_obj.is_invalid() {
                        SelectObject(self.mem_dc, self.old_obj);
                        self.old_obj = HGDIOBJ::default();
                    }
                    if !self.bmp.is_invalid() {
                        let _ = DeleteObject(self.bmp);
                        self.bmp = HBITMAP::default();
                    }
                    let _ = DeleteDC(self.mem_dc);
                    self.mem_dc = HDC::default();
                }
                self.bits = std::ptr::null();
                self.width = 0;
                self.height = 0;
            }
        }

        fn ensure_gdi(&mut self, screen_dc: HDC, w: u32, h: u32) -> Result<()> {
            if self.width == w && self.height == h && !self.bits.is_null() {
                return Ok(());
            }
            self.release_gdi();
            unsafe {
                let mem_dc = CreateCompatibleDC(screen_dc);
                if mem_dc.is_invalid() {
                    bail!("CreateCompatibleDC failed");
                }
                let bmi = BITMAPINFO {
                    bmiHeader: BITMAPINFOHEADER {
                        biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                        biWidth: w as i32,
                        biHeight: -(h as i32),
                        biPlanes: 1,
                        biBitCount: 32,
                        biCompression: BI_RGB.0,
                        ..Default::default()
                    },
                    ..Default::default()
                };
                let mut bits_ptr: *mut c_void = std::ptr::null_mut();
                let bmp =
                    CreateDIBSection(screen_dc, &bmi, DIB_RGB_COLORS, &mut bits_ptr, None, 0)?;
                if bmp.is_invalid() || bits_ptr.is_null() {
                    let _ = DeleteDC(mem_dc);
                    bail!("CreateDIBSection failed");
                }
                let old_obj = SelectObject(mem_dc, bmp);
                self.mem_dc = mem_dc;
                self.bmp = bmp;
                self.old_obj = old_obj;
                self.bits = bits_ptr as *const u8;
                self.width = w;
                self.height = h;
                Ok(())
            }
        }

        fn capture_gdi_into(&mut self, buf: &mut Vec<u8>) -> Result<(u32, u32)> {
            if self.frame_count % 30 == 0 {
                Self::sync_input_desktop();
            }
            self.frame_count = self.frame_count.wrapping_add(1);

            unsafe {
                let (mx, my, w, h) = self.monitor_rect();
                self.mon_x = mx;
                self.mon_y = my;
                let screen_dc = GetDC(None);
                if screen_dc.is_invalid() {
                    bail!("GetDC(NULL) failed");
                }
                if let Err(e) = self.ensure_gdi(screen_dc, w, h) {
                    ReleaseDC(None, screen_dc);
                    return Err(e);
                }
                let t_copy = Instant::now();
                let blt_ok = BitBlt(
                    self.mem_dc,
                    0,
                    0,
                    w as i32,
                    h as i32,
                    screen_dc,
                    mx,
                    my,
                    SRCCOPY | CAPTUREBLT,
                )
                .is_ok();
                let copy_us = t_copy.elapsed().as_micros() as u64;
                ReleaseDC(None, screen_dc);
                if !blt_ok {
                    Self::sync_input_desktop();
                    bail!("BitBlt failed");
                }
                let t_map = Instant::now();
                let len = (w as usize) * (h as usize) * 4;
                let slice = std::slice::from_raw_parts(self.bits, len);
                if buf.len() != len {
                    buf.resize(len, 0);
                }
                buf.copy_from_slice(slice);
                let map_us = t_map.elapsed().as_micros() as u64;
                self.last_gdi_timings = CaptureTimings {
                    acq_us: 0,
                    copy_us,
                    map_us,
                    dirty_rects: 0,
                    move_rects: 0,
                    full_copy: true,
                };
                Ok((w, h))
            }
        }
    }

    impl Drop for WinCapturer {
        fn drop(&mut self) {
            self.release_gdi();
        }
    }
}
