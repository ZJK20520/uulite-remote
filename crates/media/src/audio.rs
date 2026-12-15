//! Ultra-low-latency stereo audio pipeline:
//!   - Pure-Rust IMA-ADPCM stereo codec (48 kHz stereo -> ~384 kbps, 0 ms algorithmic lookahead,
//!     silence suppression = 0 KB/s when idle, zero C/CMake dependencies).
//!   - Host: Windows WASAPI Loopback capture (`AUDCLNT_STREAMFLAGS_LOOPBACK`).
//!   - Viewer: Windows WASAPI Playback renderer (`IAudioRenderClient`) with live mute & volume.

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::Arc;

pub const AUDIO_MAGIC: [u8; 2] = [b'U', b'A'];
pub const AUDIO_SAMPLE_RATE: u32 = 48_000;
pub const AUDIO_CHANNELS: u16 = 2;
/// 10 ms stereo chunk = 480 frames * 2 channels = 960 samples (~496 bytes ADPCM packet, fits MTU 1200).
pub const AUDIO_FRAME_SAMPLES: usize = 480;

const IMA_INDEX_TABLE: [i32; 16] = [-1, -1, -1, -1, 2, 4, 6, 8, -1, -1, -1, -1, 2, 4, 6, 8];
const IMA_STEP_TABLE: [i32; 89] = [
    7, 8, 9, 10, 11, 12, 13, 14, 16, 17, 19, 21, 23, 25, 28, 31, 34, 37, 41, 45, 50, 55, 60, 66,
    73, 80, 88, 97, 107, 118, 130, 143, 157, 173, 190, 209, 230, 253, 279, 307, 337, 371, 408,
    449, 494, 544, 598, 658, 724, 796, 876, 963, 1060, 1166, 1282, 1411, 1552, 1707, 1878, 2066,
    2272, 2499, 2749, 3024, 3327, 3660, 4026, 4428, 4871, 5358, 5894, 6484, 7132, 7845, 8630,
    9493, 10442, 11487, 12635, 13899, 15289, 16818, 18500, 20350, 22385, 24623, 27086, 29794,
    32767,
];

#[derive(Clone, Copy, Default)]
struct ImaChan {
    pred: i32,
    index: i32,
}

impl ImaChan {
    #[inline]
    fn encode_sample(&mut self, sample: i16) -> u8 {
        let step = IMA_STEP_TABLE[self.index as usize];
        let mut diff = sample as i32 - self.pred;
        let mut code: u8 = 0;
        if diff < 0 {
            code = 8;
            diff = -diff;
        }
        let mut vpdiff = step >> 3;
        if diff >= step {
            code |= 4;
            diff -= step;
            vpdiff += step;
        }
        if diff >= (step >> 1) {
            code |= 2;
            diff -= step >> 1;
            vpdiff += step >> 1;
        }
        if diff >= (step >> 2) {
            code |= 1;
            vpdiff += step >> 2;
        }
        if (code & 8) != 0 {
            self.pred -= vpdiff;
        } else {
            self.pred += vpdiff;
        }
        self.pred = self.pred.clamp(-32768, 32767);
        self.index = (self.index + IMA_INDEX_TABLE[(code & 15) as usize]).clamp(0, 88);
        code & 0x0F
    }

    #[inline]
    fn decode_nibble(&mut self, code: u8) -> i16 {
        let step = IMA_STEP_TABLE[self.index as usize];
        let mut vpdiff = step >> 3;
        if (code & 4) != 0 {
            vpdiff += step;
        }
        if (code & 2) != 0 {
            vpdiff += step >> 1;
        }
        if (code & 1) != 0 {
            vpdiff += step >> 2;
        }
        if (code & 8) != 0 {
            self.pred -= vpdiff;
        } else {
            self.pred += vpdiff;
        }
        self.pred = self.pred.clamp(-32768, 32767);
        self.index = (self.index + IMA_INDEX_TABLE[(code & 15) as usize]).clamp(0, 88);
        self.pred as i16
    }
}

/// Returns `true` if the interleaved stereo PCM chunk is effectively silent.
pub fn is_pcm_silent(pcm: &[i16]) -> bool {
    for &s in pcm {
        if s.unsigned_abs() > 24 {
            return false;
        }
    }
    true
}

/// Persistent IMA-ADPCM quantizer step indices carried across consecutive 10 ms packets.
/// Each packet remains 100% self-contained on the wire (carrying its starting `pred` & `index`
/// in the 14-byte header) so UDP packet loss never desyncs the decoder, while eliminating the
/// 100 Hz slope-overload metallic screech caused by resetting `index = 0` (`step = 7`) every 10 ms!
#[derive(Clone, Copy, Default)]
pub struct ImaStereoState {
    pub index_l: i32,
    pub index_r: i32,
}

fn estimate_initial_ima_index(pcm_stereo: &[i16], ch_off: usize) -> i32 {
    let frames = pcm_stereo.len() / 2;
    if frames < 2 {
        return 0;
    }
    let mut max_delta = 0i32;
    let probe = frames.min(16);
    for i in 1..probe {
        let d = (pcm_stereo[i * 2 + ch_off] as i32 - pcm_stereo[(i - 1) * 2 + ch_off] as i32).abs();
        if d > max_delta {
            max_delta = d;
        }
    }
    let target_step = (max_delta / 2).max(7);
    for (idx, &step) in IMA_STEP_TABLE.iter().enumerate() {
        if step >= target_step {
            return idx as i32;
        }
    }
    88
}

/// Encodes one interleaved stereo PCM16 frame (`frames * 2` samples) into a self-contained
/// QUIC datagram packet using persistent step-index state across consecutive packets.
pub fn encode_adpcm_packet_stateful(
    seq: u32,
    sample_rate: u32,
    pcm_stereo: &[i16],
    state: &mut ImaStereoState,
) -> Vec<u8> {
    let frames = pcm_stereo.len() / 2;
    if frames == 0 {
        return Vec::new();
    }
    let start_idx_l = if state.index_l == 0 {
        estimate_initial_ima_index(pcm_stereo, 0)
    } else {
        state.index_l.clamp(0, 88)
    };
    let start_idx_r = if state.index_r == 0 {
        estimate_initial_ima_index(pcm_stereo, 1)
    } else {
        state.index_r.clamp(0, 88)
    };
    let mut ch_l = ImaChan {
        pred: pcm_stereo[0] as i32,
        index: start_idx_l,
    };
    let mut ch_r = ImaChan {
        pred: pcm_stereo[1] as i32,
        index: start_idx_r,
    };

    let mut out = Vec::with_capacity(14 + frames);
    out.extend_from_slice(&AUDIO_MAGIC);
    out.extend_from_slice(&seq.to_le_bytes());
    out.extend_from_slice(&(sample_rate as u16).to_le_bytes());
    out.extend_from_slice(&(ch_l.pred as i16).to_le_bytes());
    out.extend_from_slice(&(ch_r.pred as i16).to_le_bytes());
    out.push(ch_l.index as u8);
    out.push(ch_r.index as u8);

    // First stereo sample is carried verbatim in the header predictors; encode remaining frames.
    for i in 1..frames {
        let nl = ch_l.encode_sample(pcm_stereo[i * 2]);
        let nr = ch_r.encode_sample(pcm_stereo[i * 2 + 1]);
        out.push((nl & 0x0F) | ((nr & 0x0F) << 4));
    }
    state.index_l = ch_l.index;
    state.index_r = ch_r.index;
    out
}

/// Encodes one interleaved stereo PCM16 frame (`frames * 2` samples) into a self-contained
/// QUIC datagram packet (header 14 bytes + `frames` bytes of L/R nibble pairs).
/// Automatically estimates optimal initial step index from signal slope so even single packets
/// never suffer `index = 0` slope-overload buzz.
pub fn encode_adpcm_packet(seq: u32, sample_rate: u32, pcm_stereo: &[i16]) -> Vec<u8> {
    let mut st = ImaStereoState::default();
    encode_adpcm_packet_stateful(seq, sample_rate, pcm_stereo, &mut st)
}

/// Decodes a self-contained IMA-ADPCM stereo datagram packet back into `(seq, sample_rate, pcm_stereo)`.
pub fn decode_adpcm_packet(pkt: &[u8]) -> Option<(u32, u32, Vec<i16>)> {
    if pkt.len() < 14 || pkt[0..2] != AUDIO_MAGIC {
        return None;
    }
    let seq = u32::from_le_bytes([pkt[2], pkt[3], pkt[4], pkt[5]]);
    let sample_rate = u16::from_le_bytes([pkt[6], pkt[7]]) as u32;
    if !(8_000..=192_000).contains(&sample_rate) {
        return None;
    }
    let pred_l = i16::from_le_bytes([pkt[8], pkt[9]]);
    let pred_r = i16::from_le_bytes([pkt[10], pkt[11]]);
    let idx_l = (pkt[12] as i32).clamp(0, 88);
    let idx_r = (pkt[13] as i32).clamp(0, 88);

    let mut ch_l = ImaChan {
        pred: pred_l as i32,
        index: idx_l,
    };
    let mut ch_r = ImaChan {
        pred: pred_r as i32,
        index: idx_r,
    };

    let body = &pkt[14..];
    let mut pcm = Vec::with_capacity((body.len() + 1) * 2);
    pcm.push(pred_l);
    pcm.push(pred_r);
    for &b in body {
        pcm.push(ch_l.decode_nibble(b & 0x0F));
        pcm.push(ch_r.decode_nibble((b >> 4) & 0x0F));
    }
    Some((seq, sample_rate, pcm))
}

/// Continuous fractional-phase stereo linear resampler (eliminates 10 ms chunk-boundary clicks
/// when host/viewer sample rates differ, e.g. 44.1 kHz <-> 48 kHz or 96 kHz <-> 48 kHz).
#[derive(Default)]
pub struct StereoResampler {
    in_rate: u32,
    out_rate: u32,
    phase: f64,
    prev_l: f64,
    prev_r: f64,
    has_prev: bool,
}

impl StereoResampler {
    pub fn process(&mut self, src: &[i16], in_rate: u32, out_rate: u32, dst: &mut Vec<i16>) {
        dst.clear();
        let in_frames = src.len() / 2;
        if in_frames == 0 || in_rate == 0 || out_rate == 0 {
            return;
        }
        if in_rate == out_rate {
            dst.extend_from_slice(&src[..in_frames * 2]);
            self.prev_l = src[(in_frames - 1) * 2] as f64;
            self.prev_r = src[(in_frames - 1) * 2 + 1] as f64;
            self.has_prev = true;
            self.phase = 0.0;
            self.in_rate = in_rate;
            self.out_rate = out_rate;
            return;
        }
        if self.in_rate != in_rate || self.out_rate != out_rate {
            self.in_rate = in_rate;
            self.out_rate = out_rate;
            self.phase = 0.0;
            self.has_prev = false;
        }
        let step = (in_rate as f64) / (out_rate as f64);
        let est = ((in_frames as f64) / step).ceil() as usize + 4;
        dst.reserve(est * 2);
        let mut pos = self.phase;
        let max_pos = in_frames as f64;
        while pos < max_pos {
            let (l, r) = if pos < 1.0 && self.has_prev {
                let frac = pos;
                let nl = src[0] as f64;
                let nr = src[1] as f64;
                (
                    self.prev_l * (1.0 - frac) + nl * frac,
                    self.prev_r * (1.0 - frac) + nr * frac,
                )
            } else {
                let shifted = if self.has_prev { pos - 1.0 } else { pos };
                let idx = (shifted.floor() as usize).min(in_frames - 1);
                let next = (idx + 1).min(in_frames - 1);
                let frac = (shifted - idx as f64).clamp(0.0, 1.0);
                (
                    (src[idx * 2] as f64) * (1.0 - frac) + (src[next * 2] as f64) * frac,
                    (src[idx * 2 + 1] as f64) * (1.0 - frac) + (src[next * 2 + 1] as f64) * frac,
                )
            };
            dst.push(l.round().clamp(-32768.0, 32767.0) as i16);
            dst.push(r.round().clamp(-32768.0, 32767.0) as i16);
            pos += step;
        }
        self.phase = (pos - max_pos).max(0.0);
        self.prev_l = src[(in_frames - 1) * 2] as f64;
        self.prev_r = src[(in_frames - 1) * 2 + 1] as f64;
        self.has_prev = true;
    }

    pub fn reset(&mut self) {
        self.phase = 0.0;
        self.has_prev = false;
    }
}

/// Linearly resamples interleaved stereo PCM16 from `in_rate` to `out_rate`.
pub fn resample_stereo_i16(src: &[i16], in_rate: u32, out_rate: u32, dst: &mut Vec<i16>) {
    let mut r = StereoResampler::default();
    r.process(src, in_rate, out_rate, dst);
}

/// Shared audio playback controls updated live by the Viewer UI.
pub struct AudioControl {
    pub enabled: AtomicBool,
    /// Volume percentage `0..=100`.
    pub volume_pct: AtomicU32,
}

impl Default for AudioControl {
    fn default() -> Self {
        Self {
            enabled: AtomicBool::new(true),
            volume_pct: AtomicU32::new(85),
        }
    }
}

/// Checks if a default Windows audio render device is available for WASAPI loopback capture.
pub fn has_system_audio() -> bool {
    #[cfg(windows)]
    unsafe {
        use windows::Win32::Media::Audio::{
            eConsole, eRender, IMMDeviceEnumerator, MMDeviceEnumerator,
        };
        use windows::Win32::System::Com::{
            CoCreateInstance, CoInitializeEx, CLSCTX_ALL, COINIT_MULTITHREADED,
        };
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        let Ok(en) = CoCreateInstance::<_, IMMDeviceEnumerator>(&MMDeviceEnumerator, None, CLSCTX_ALL)
        else {
            return false;
        };
        en.GetDefaultAudioEndpoint(eRender, eConsole).is_ok()
    }
    #[cfg(not(windows))]
    {
        false
    }
}

/// Spawns a background WASAPI Loopback capture thread on the host.
/// Calls `on_packet(adpcm_bytes)` for each non-silent 10 ms stereo packet while `enabled` is true.
pub fn spawn_wasapi_loopback<F>(
    enabled: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
    on_packet: F,
) -> std::thread::JoinHandle<()>
where
    F: Fn(Vec<u8>) + Send + 'static,
{
    std::thread::spawn(move || {
        #[cfg(windows)]
        {
            if let Err(e) = win_wasapi::run_loopback_capture(enabled, stop, on_packet) {
                tracing::info!("audio: WASAPI loopback unavailable ({e})");
            }
        }
        #[cfg(not(windows))]
        {
            let _ = (enabled, stop, on_packet);
        }
    })
}

/// Handle to a background WASAPI audio playback thread on the Viewer.
pub struct WasapiPlayer {
    tx: std::sync::mpsc::SyncSender<Vec<u8>>,
    stop: Arc<AtomicBool>,
    pub ctrl: Arc<AudioControl>,
}

impl WasapiPlayer {
    pub fn spawn() -> Self {
        let (tx, rx) = std::sync::mpsc::sync_channel::<Vec<u8>>(32);
        let stop = Arc::new(AtomicBool::new(false));
        let ctrl = Arc::new(AudioControl::default());
        let stop_bg = stop.clone();
        let ctrl_bg = ctrl.clone();
        std::thread::spawn(move || {
            #[cfg(windows)]
            {
                if let Err(e) = win_wasapi::run_audio_render(rx, stop_bg, ctrl_bg) {
                    tracing::info!("audio: WASAPI playback unavailable ({e})");
                }
            }
            #[cfg(not(windows))]
            {
                let _ = (rx, stop_bg, ctrl_bg);
            }
        });
        Self { tx, stop, ctrl }
    }

    /// Enqueues a received QUIC audio datagram without blocking the network receiver.
    pub fn push_datagram(&self, pkt: Vec<u8>) {
        if !self.ctrl.enabled.load(Ordering::Relaxed) {
            return;
        }
        let _ = self.tx.try_send(pkt);
    }
}

impl Drop for WasapiPlayer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

#[cfg(windows)]
mod win_wasapi {
    use super::*;
    use anyhow::{bail, Result};
    use std::time::Duration;
    use tracing::info;
    use windows::Win32::Media::Audio::{
        eConsole, eRender, IAudioCaptureClient, IAudioClient, IAudioRenderClient,
        IMMDeviceEnumerator, MMDeviceEnumerator, AUDCLNT_BUFFERFLAGS_SILENT,
        AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_LOOPBACK, WAVEFORMATEX,
        WAVEFORMATEXTENSIBLE,
    };
    use windows::Win32::System::Com::{
        CoCreateInstance, CoInitializeEx, CoTaskMemFree, CLSCTX_ALL, COINIT_MULTITHREADED,
    };

    const WAVE_FORMAT_IEEE_FLOAT: u16 = 3;
    const WAVE_FORMAT_EXTENSIBLE: u16 = 0xFFFE;
    // KSDATAFORMAT_SUBTYPE_IEEE_FLOAT = {00000003-0000-0010-8000-00aa00389b71}
    const KSDATAFORMAT_SUBTYPE_IEEE_FLOAT: windows::core::GUID =
        windows::core::GUID::from_u128(0x00000003_0000_0010_8000_00aa00389b71);

    unsafe fn is_float_format(wf: *const WAVEFORMATEX) -> bool {
        let tag = (*wf).wFormatTag;
        if tag == WAVE_FORMAT_IEEE_FLOAT {
            return true;
        }
        if tag == WAVE_FORMAT_EXTENSIBLE && (*wf).cbSize >= 22 {
            let ext = &*(wf as *const WAVEFORMATEXTENSIBLE);
            let sub = std::ptr::addr_of!(ext.SubFormat).read_unaligned();
            return sub == KSDATAFORMAT_SUBTYPE_IEEE_FLOAT;
        }
        false
    }

    pub fn run_loopback_capture<F>(
        enabled: Arc<AtomicBool>,
        stop: Arc<AtomicBool>,
        on_packet: F,
    ) -> Result<()>
    where
        F: Fn(Vec<u8>),
    {
        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            let enumerator: IMMDeviceEnumerator =
                CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
            let device = enumerator.GetDefaultAudioEndpoint(eRender, eConsole)?;
            let client: IAudioClient = device.Activate(CLSCTX_ALL, None)?;
            let mix_ptr = client.GetMixFormat()?;
            if mix_ptr.is_null() {
                bail!("WASAPI GetMixFormat returned null");
            }
            let rate = (*mix_ptr).nSamplesPerSec;
            let channels = (*mix_ptr).nChannels as usize;
            let bits = (*mix_ptr).wBitsPerSample;
            let is_float = is_float_format(mix_ptr);
            let block_align = (*mix_ptr).nBlockAlign as usize;

            // 50ms shared loopback buffer (500_000 in 100ns units).
            let init_res = client.Initialize(
                AUDCLNT_SHAREMODE_SHARED,
                AUDCLNT_STREAMFLAGS_LOOPBACK,
                500_000,
                0,
                mix_ptr,
                None,
            );
            CoTaskMemFree(Some(mix_ptr as *const _));
            init_res?;

            let capture: IAudioCaptureClient = client.GetService()?;
            client.Start()?;
            info!(
                "audio: WASAPI loopback active ({}Hz {}ch {}bit float={})",
                rate, channels, bits, is_float
            );

            let mut stereo_ring: Vec<i16> = Vec::with_capacity(4096);
            let mut raw_stereo: Vec<i16> = Vec::with_capacity(4096);
            let mut resampled: Vec<i16> = Vec::with_capacity(4096);
            let mut cap_resampler = StereoResampler::default();
            let mut ima_state = ImaStereoState::default();
            let mut seq = 0u32;
            let mut silent_streak = 0u32;

            while !stop.load(Ordering::Relaxed) {
                std::thread::sleep(Duration::from_millis(5));
                loop {
                    let next_frames = capture.GetNextPacketSize().unwrap_or(0);
                    if next_frames == 0 {
                        break;
                    }
                    let mut data_ptr: *mut u8 = std::ptr::null_mut();
                    let mut num_frames = 0u32;
                    let mut flags = 0u32;
                    if capture
                        .GetBuffer(&mut data_ptr, &mut num_frames, &mut flags, None, None)
                        .is_err()
                    {
                        break;
                    }
                    let nf = num_frames as usize;
                    if enabled.load(Ordering::Relaxed) && nf > 0 {
                        raw_stereo.clear();
                        if (flags & (AUDCLNT_BUFFERFLAGS_SILENT.0 as u32)) != 0 || data_ptr.is_null() {
                            raw_stereo.resize(nf * 2, 0);
                        } else if is_float && bits == 32 && block_align >= channels * 4 {
                            let bytes = std::slice::from_raw_parts(data_ptr, nf * block_align);
                            for f in 0..nf {
                                let base = f * block_align;
                                let raw_l = f32::from_le_bytes([
                                    bytes[base],
                                    bytes[base + 1],
                                    bytes[base + 2],
                                    bytes[base + 3],
                                ]);
                                let raw_r = if channels >= 2 {
                                    f32::from_le_bytes([
                                        bytes[base + 4],
                                        bytes[base + 5],
                                        bytes[base + 6],
                                        bytes[base + 7],
                                    ])
                                } else {
                                    raw_l
                                };
                                // Soft-limit >0 dBFS peaks & sanitize NaN/Inf so hot mixes never hard-clip harshly.
                                let soft_clip = |v: f32| -> i16 {
                                    if !v.is_finite() {
                                        return 0;
                                    }
                                    let s = if v.abs() > 0.96 {
                                        v.signum() * (0.96 + 0.04 * ((v.abs() - 0.96) * 10.0).tanh())
                                    } else {
                                        v
                                    };
                                    (s.clamp(-1.0, 1.0) * 32767.0).round() as i16
                                };
                                raw_stereo.push(soft_clip(raw_l));
                                raw_stereo.push(soft_clip(raw_r));
                            }
                        } else if !is_float && bits == 32 && block_align >= channels * 4 {
                            let bytes = std::slice::from_raw_parts(data_ptr, nf * block_align);
                            for f in 0..nf {
                                let base = f * block_align;
                                let l = (i32::from_le_bytes([
                                    bytes[base],
                                    bytes[base + 1],
                                    bytes[base + 2],
                                    bytes[base + 3],
                                ]) >> 16) as i16;
                                let r = if channels >= 2 {
                                    (i32::from_le_bytes([
                                        bytes[base + 4],
                                        bytes[base + 5],
                                        bytes[base + 6],
                                        bytes[base + 7],
                                    ]) >> 16) as i16
                                } else {
                                    l
                                };
                                raw_stereo.push(l);
                                raw_stereo.push(r);
                            }
                        } else if bits == 16 && block_align >= channels * 2 {
                            let bytes = std::slice::from_raw_parts(data_ptr, nf * block_align);
                            for f in 0..nf {
                                let base = f * block_align;
                                let l = i16::from_le_bytes([bytes[base], bytes[base + 1]]);
                                let r = if channels >= 2 {
                                    i16::from_le_bytes([bytes[base + 2], bytes[base + 3]])
                                } else {
                                    l
                                };
                                raw_stereo.push(l);
                                raw_stereo.push(r);
                            }
                        }
                        if !raw_stereo.is_empty() {
                            cap_resampler.process(&raw_stereo, rate, AUDIO_SAMPLE_RATE, &mut resampled);
                            stereo_ring.extend_from_slice(&resampled);
                        }
                    }
                    let _ = capture.ReleaseBuffer(num_frames);
                }

                let chunk_samples = AUDIO_FRAME_SAMPLES * 2;
                while stereo_ring.len() >= chunk_samples {
                    let chunk: Vec<i16> = stereo_ring.drain(..chunk_samples).collect();
                    if !enabled.load(Ordering::Relaxed) {
                        ima_state = ImaStereoState::default();
                        continue;
                    }
                    if is_pcm_silent(&chunk) {
                        silent_streak = silent_streak.saturating_add(1);
                        // Send a brief tail of 4 silent frames to fade smoothly, then 0 KB/s.
                        if silent_streak > 4 {
                            ima_state = ImaStereoState::default();
                            continue;
                        }
                    } else {
                        silent_streak = 0;
                    }
                    seq = seq.wrapping_add(1);
                    let pkt = encode_adpcm_packet_stateful(seq, AUDIO_SAMPLE_RATE, &chunk, &mut ima_state);
                    if !pkt.is_empty() {
                        on_packet(pkt);
                    }
                }
            }
            let _ = client.Stop();
            Ok(())
        }
    }

    pub fn run_audio_render(
        rx: std::sync::mpsc::Receiver<Vec<u8>>,
        stop: Arc<AtomicBool>,
        ctrl: Arc<AudioControl>,
    ) -> Result<()> {
        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            let enumerator: IMMDeviceEnumerator =
                CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
            let device = enumerator.GetDefaultAudioEndpoint(eRender, eConsole)?;
            let client: IAudioClient = device.Activate(CLSCTX_ALL, None)?;
            let mix_ptr = client.GetMixFormat()?;
            if mix_ptr.is_null() {
                bail!("WASAPI render GetMixFormat null");
            }
            let out_rate = (*mix_ptr).nSamplesPerSec;
            let out_channels = (*mix_ptr).nChannels as usize;
            let out_bits = (*mix_ptr).wBitsPerSample;
            let out_float = is_float_format(mix_ptr);
            let out_block_align = (*mix_ptr).nBlockAlign as usize;

            let init_res = client.Initialize(
                AUDCLNT_SHAREMODE_SHARED,
                0,
                1_400_000, // 140ms render buffer to absorb high-motion WAN jitter without underrun stutters
                0,
                mix_ptr,
                None,
            );
            CoTaskMemFree(Some(mix_ptr as *const _));
            init_res?;

            let buf_frames = client.GetBufferSize()?;
            let render: IAudioRenderClient = client.GetService()?;
            client.Start()?;
            info!(
                "audio: WASAPI renderer active ({}Hz {}ch {}bit float={}, buf={}f)",
                out_rate, out_channels, out_bits, out_float, buf_frames
            );

            let mut resampled = Vec::with_capacity(2048);
            let mut last_pcm: Vec<i16> = Vec::with_capacity(2048);
            let mut render_resampler = StereoResampler::default();
            // Adaptive jitter prebuffer: starts at 35ms, automatically widens to 55ms on underrun
            // during high-motion WAN jitter spikes, then relaxes back to 35ms after 10s smooth playback.
            let min_prebuf_frames = (out_rate / 1000) * 35;
            let max_prebuf_frames = (out_rate / 1000) * 55;
            let mut target_prebuf_frames = min_prebuf_frames;
            let mut clean_pkts_since_underrun: u32 = 0;
            let max_pad_frames = ((out_rate / 1000) * 115).min(buf_frames.saturating_sub(out_rate / 100));
            let mut staging: std::collections::VecDeque<i16> = std::collections::VecDeque::with_capacity(12288);
            let mut priming = true;
            let mut last_seq: Option<u32> = None;

            let write_pcm_to_wasapi = |samples: &[i16], vol: f32| {
                let want_frames = (samples.len() / 2) as u32;
                if want_frames == 0 {
                    return 0usize;
                }
                let pad = client.GetCurrentPadding().unwrap_or(0);
                let avail = buf_frames.saturating_sub(pad);
                let write_frames = want_frames.min(avail);
                if write_frames == 0 {
                    return 0usize;
                }
                let Ok(dst_ptr) = render.GetBuffer(write_frames) else {
                    return 0usize;
                };
                let wf = write_frames as usize;
                if out_float && out_bits == 32 && out_block_align >= out_channels * 4 {
                    let out_bytes = std::slice::from_raw_parts_mut(dst_ptr, wf * out_block_align);
                    out_bytes.fill(0);
                    for f in 0..wf {
                        let l = (samples[f * 2] as f32 / 32768.0) * vol;
                        let r = (samples[f * 2 + 1] as f32 / 32768.0) * vol;
                        let base = f * out_block_align;
                        out_bytes[base..base + 4].copy_from_slice(&l.to_le_bytes());
                        if out_channels >= 2 {
                            out_bytes[base + 4..base + 8].copy_from_slice(&r.to_le_bytes());
                        }
                    }
                } else if out_bits == 16 && out_block_align >= out_channels * 2 {
                    let out_bytes = std::slice::from_raw_parts_mut(dst_ptr, wf * out_block_align);
                    out_bytes.fill(0);
                    for f in 0..wf {
                        let l = ((samples[f * 2] as f32) * vol).clamp(-32768.0, 32767.0) as i16;
                        let r = ((samples[f * 2 + 1] as f32) * vol).clamp(-32768.0, 32767.0) as i16;
                        let base = f * out_block_align;
                        out_bytes[base..base + 2].copy_from_slice(&l.to_le_bytes());
                        if out_channels >= 2 {
                            out_bytes[base + 2..base + 4].copy_from_slice(&r.to_le_bytes());
                        }
                    }
                }
                let _ = render.ReleaseBuffer(write_frames, 0);
                wf
            };

            while !stop.load(Ordering::Relaxed) {
                match rx.recv_timeout(Duration::from_millis(12)) {
                    Ok(pkt) => {
                        if !ctrl.enabled.load(Ordering::Relaxed) {
                            staging.clear();
                            priming = true;
                            last_seq = None;
                            render_resampler.reset();
                            continue;
                        }
                        let Some((seq, pkt_rate, pcm)) = decode_adpcm_packet(&pkt) else {
                            continue;
                        };
                        let mut had_gap = false;
                        let mut single_pkt_lost = false;
                        if let Some(prev) = last_seq {
                            let delta = seq.wrapping_sub(prev);
                            // Drop stale/out-of-order duplicate packets (also deduplicates WAN redundant copies!).
                            if delta == 0 || delta > 0x8000_0000 {
                                continue;
                            }
                            if delta == 2 {
                                single_pkt_lost = true;
                                had_gap = true;
                            } else if delta > 2 {
                                had_gap = true;
                                render_resampler.reset();
                            }
                        } else {
                            had_gap = true;
                        }
                        last_seq = Some(seq);

                        let vol = (ctrl.volume_pct.load(Ordering::Relaxed).min(100) as f32) / 100.0;
                        if vol <= 0.001 {
                            staging.clear();
                            last_pcm.clear();
                            priming = true;
                            continue;
                        }
                        render_resampler.process(&pcm, pkt_rate, out_rate, &mut resampled);
                        if resampled.is_empty() {
                            continue;
                        }
                        let pad = client.GetCurrentPadding().unwrap_or(0);
                        if pad == 0 && staging.is_empty() {
                            if !priming {
                                // Genuine mid-stream underrun during WAN jitter: widen prebuffer to 55ms.
                                target_prebuf_frames = max_prebuf_frames;
                                clean_pkts_since_underrun = 0;
                            }
                            priming = true;
                            had_gap = true;
                        } else if !had_gap {
                            clean_pkts_since_underrun = clean_pkts_since_underrun.saturating_add(1);
                            if clean_pkts_since_underrun >= 1000 && target_prebuf_frames > min_prebuf_frames {
                                target_prebuf_frames = min_prebuf_frames;
                            }
                        }
                        // Smooth 10ms Packet-Loss Concealment (PLC): when a single 10ms packet is
                        // dropped despite WAN redundancy, insert a gently faded copy of the last
                        // decoded 10ms frame instead of a choppy silence gap.
                        if single_pkt_lost && !last_pcm.is_empty() && pad < max_pad_frames {
                            let n_f = (last_pcm.len() / 2).max(1);
                            for f in 0..n_f {
                                let decay = 0.65 - 0.50 * (f as f32 / n_f as f32);
                                staging.push_back((last_pcm[f * 2] as f32 * decay).round() as i16);
                                staging.push_back((last_pcm[f * 2 + 1] as f32 * decay).round() as i16);
                            }
                        }
                        // Smooth 2ms ramp on resume or after packet-loss gap so transitions never pop/click.
                        if had_gap {
                            let ramp_frames = ((out_rate / 500) as usize).min(resampled.len() / 2).max(1);
                            for f in 0..ramp_frames {
                                let g = (f as f32) / (ramp_frames as f32);
                                resampled[f * 2] = (resampled[f * 2] as f32 * g).round() as i16;
                                resampled[f * 2 + 1] = (resampled[f * 2 + 1] as f32 * g).round() as i16;
                            }
                        }
                        last_pcm.clear();
                        last_pcm.extend_from_slice(&resampled);
                        // Trim excess latency if WASAPI buffer grew beyond 115ms after a network burst.
                        if pad > max_pad_frames {
                            staging.clear();
                            continue;
                        }
                        staging.extend(&resampled);
                        if priming && (staging.len() / 2) as u32 >= target_prebuf_frames {
                            priming = false;
                        }
                        if !priming && !staging.is_empty() {
                            let contig: Vec<i16> = staging.iter().copied().collect();
                            let written = write_pcm_to_wasapi(&contig, vol);
                            if written > 0 {
                                staging.drain(..(written * 2).min(staging.len()));
                            }
                        }
                    }
                    Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                        let pad = client.GetCurrentPadding().unwrap_or(0);
                        if !staging.is_empty() {
                            let vol = (ctrl.volume_pct.load(Ordering::Relaxed).min(100) as f32) / 100.0;
                            if vol > 0.001 && (!priming || pad == 0) {
                                priming = false;
                                let contig: Vec<i16> = staging.iter().copied().collect();
                                let written = write_pcm_to_wasapi(&contig, vol);
                                if written > 0 {
                                    staging.drain(..(written * 2).min(staging.len()));
                                }
                            }
                        } else if pad == 0 {
                            priming = true;
                        }
                    }
                    Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
                }
            }
            let _ = client.Stop();
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_adpcm_stereo_roundtrip_and_silence() {
        let silence = vec![0i16; AUDIO_FRAME_SAMPLES * 2];
        assert!(is_pcm_silent(&silence));

        // 10 ms stereo sine wave (440 Hz L, 880 Hz R)
        let mut pcm = Vec::with_capacity(AUDIO_FRAME_SAMPLES * 2);
        for i in 0..AUDIO_FRAME_SAMPLES {
            let t = i as f32 / AUDIO_SAMPLE_RATE as f32;
            let l = ((t * 440.0 * std::f32::consts::TAU).sin() * 16000.0) as i16;
            let r = ((t * 880.0 * std::f32::consts::TAU).sin() * 12000.0) as i16;
            pcm.push(l);
            pcm.push(r);
        }
        assert!(!is_pcm_silent(&pcm));

        let pkt = encode_adpcm_packet(42, AUDIO_SAMPLE_RATE, &pcm);
        assert!(pkt.len() < 600, "ADPCM packet must fit well inside 1200B MTU");
        let (seq, rate, dec) = decode_adpcm_packet(&pkt).unwrap();
        assert_eq!(seq, 42);
        assert_eq!(rate, AUDIO_SAMPLE_RATE);
        assert_eq!(dec.len(), pcm.len());

        // Check signal-to-noise accuracy (IMA-ADPCM stays well within ~2-3% on clean sine).
        let mut mae = 0.0f64;
        for (a, b) in pcm.iter().zip(dec.iter()) {
            mae += (*a as f64 - *b as f64).abs();
        }
        mae /= pcm.len() as f64;
        assert!(mae < 500.0, "ADPCM MAE too high: {mae}");

        let mut res = Vec::new();
        resample_stereo_i16(&pcm, 48_000, 44_100, &mut res);
        assert!((res.len() / 2) >= 438 && (res.len() / 2) <= 445);

        // Multi-packet high-amplitude high-frequency continuity check:
        // Previously resetting index=0 every 10ms caused >12,000 slope-overload boundary spikes!
        let mut st = ImaStereoState::default();
        let mut max_boundary_err = 0i32;
        for chunk_i in 0..6usize {
            let mut blk = Vec::with_capacity(AUDIO_FRAME_SAMPLES * 2);
            for j in 0..AUDIO_FRAME_SAMPLES {
                let s = (chunk_i * AUDIO_FRAME_SAMPLES + j) as f32 / AUDIO_SAMPLE_RATE as f32;
                let l = ((s * 2400.0 * std::f32::consts::TAU).sin() * 24_000.0) as i16;
                let r = ((s * 3600.0 * std::f32::consts::TAU).cos() * 22_000.0) as i16;
                blk.push(l);
                blk.push(r);
            }
            let p = encode_adpcm_packet_stateful(chunk_i as u32 + 1, AUDIO_SAMPLE_RATE, &blk, &mut st);
            let (_, _, dec_blk) = decode_adpcm_packet(&p).unwrap();
            // Inspect first 20 samples of every packet boundary for slope overload
            for k in 0..40 {
                let err = (blk[k] as i32 - dec_blk[k] as i32).abs();
                if err > max_boundary_err {
                    max_boundary_err = err;
                }
            }
        }
        assert!(
            max_boundary_err < 4_500,
            "ADPCM 10ms boundary slope-overload spike too high: {max_boundary_err}"
        );
    }
}
