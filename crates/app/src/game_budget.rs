//! Per capture pipeline. Only explicit recent local activity can lower FPS.
//! No input details, process names or window titles are retained.
use std::sync::{Arc, atomic::{AtomicU64, Ordering}};
use std::time::{Duration, Instant};
use uu_proto::ControlMsg;

const REMOTE_GRACE_MS: u64 = 15_000;
const STALE_MS: u64 = 4_000;

#[derive(Default)]
struct Detector {
    pid: u32,
    hits: u8,
    cap: u32,
}

#[derive(Default, Clone, Copy)]
struct Sample {
    pid: u32,
    gpu: f64,
    exclusive: bool,
    local: bool,
}

impl Detector {
    fn sample(&mut self, s: Sample, remote: bool) -> u32 {
        if self.pid != s.pid || remote || !s.local || s.pid == 0 {
            *self = Self { pid: s.pid, ..Self::default() };
        }
        if remote || !s.local || s.pid == 0 { return 0; }
        if !s.exclusive && s.gpu < if self.cap == 0 { 20. } else { 12. } {
            self.hits = 0;
            self.cap = 0;
            return 0;
        }
        self.hits = self.hits.saturating_add(1);
        if self.hits < 2 { return 0; }
        // Do not oscillate when a busy game hovers near a threshold.
        self.cap = if s.gpu >= 96. || (self.cap == 15 && s.gpu >= 90.) {
            15
        } else if s.gpu >= 85. || ((1..=24).contains(&self.cap) && s.gpu >= 77.) {
            24
        } else { 30 };
        self.cap
    }
}

pub struct Activity {
    start: Instant,
    last_remote: AtomicU64,
    // Timestamp (ms) and fps in one atomic snapshot. Zero means uncapped.
    limit: AtomicU64,
    #[cfg(windows)]
    event: Option<win::Handle>,
}

impl Activity {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            start: Instant::now(),
            last_remote: AtomicU64::new(0),
            limit: AtomicU64::new(0),
            #[cfg(windows)]
            event: win::event(),
        })
    }

    fn now(&self) -> u64 { self.start.elapsed().as_millis() as u64 + 1 }

    fn remote_at(&self, now: u64) -> bool {
        let last = self.last_remote.load(Ordering::Acquire);
        last != 0 && now.saturating_sub(last) < REMOTE_GRACE_MS
    }

    pub fn input(&self, msg: &ControlMsg) {
        let active = match msg {
            ControlMsg::MouseMove { .. } | ControlMsg::MouseButton { .. }
            | ControlMsg::MouseWheel { .. } | ControlMsg::KeyEvent { .. }
            | ControlMsg::PasteImage { .. } => true,
            ControlMsg::MouseRelative { dx, dy } => *dx != 0 || *dy != 0,
            ControlMsg::GamepadInput(p) => p.buttons != 0 || p.lt > 12 || p.rt > 12 ||
                [p.lx, p.ly, p.rx, p.ry].iter().any(|v| v.unsigned_abs() > 4096),
            _ => false,
        };
        if active { self.mark(); }
    }

    pub fn mark(&self) {
        self.last_remote.store(self.now(), Ordering::Release);
        if self.limit.load(Ordering::Acquire) != 0 {
            self.set_cap(0);
        }
    }

    fn set_cap(&self, fps: u32) {
        let packed = if fps == 0 { 0 } else { (self.now() << 8) | fps as u64 };
        let prev = self.limit.swap(packed, Ordering::AcqRel) & 255;
        if prev != 0 && (fps == 0 || fps as u64 > prev) {
            #[cfg(windows)]
            if let Some(e) = &self.event { win::wake(e); }
        }
    }

    fn cap(&self) -> u32 {
        let x = self.limit.load(Ordering::Acquire);
        let now = self.now();
        if x == 0 || self.remote_at(now) || now.saturating_sub(x >> 8) >= STALE_MS { 0 }
        else { (x & 255) as u32 }
    }
}

pub struct Governor {
    activity: Arc<Activity>,
    deadline: Instant,
    last_fps: u32,
    local: bool,
    #[cfg(windows)]
    guard_us: u64,
    #[cfg(windows)]
    timer: Option<win::Handle>,
    #[cfg(windows)]
    priority: i32,
}

impl Governor {
    pub fn new(activity: Arc<Activity>) -> Self {
        #[cfg(windows)]
        win::watch(Arc::downgrade(&activity));
        Self {
            activity, deadline: Instant::now(), last_fps: 0, local: false,
            #[cfg(windows)]
            timer: win::timer(),
            #[cfg(windows)]
            guard_us: 400,
            #[cfg(windows)]
            priority: win::priority(),
        }
    }

    pub fn effective(&self, fps: u32) -> u32 {
        match self.activity.cap() { 0 => fps, cap => fps.min(cap) }
    }

    // Called only after an actual captured frame, never when draining queued packets.
    pub fn pace(&mut self, started: Instant, requested: u32) {
        let cap = self.activity.cap();
        let local = cap != 0;
        if self.local != local {
            #[cfg(windows)]
            win::set_priority(if local { self.priority.min(-1) } else { self.priority });
            self.local = local;
        }
        let fps = if local { requested.min(cap) } else { requested }.max(1);
        let interval = Duration::from_micros(1_000_000 / fps as u64);
        if self.last_fps != fps || started.saturating_duration_since(self.deadline) > interval {
            self.deadline = started;
        }
        self.last_fps = fps;
        self.deadline += interval;
        if self.deadline <= Instant::now() { return; }
        if local && self.activity.cap() == 0 { self.last_fps = 0; return; }
        #[cfg(windows)]
        if let Some(timer) = &self.timer {
            let event = if local { self.activity.event.as_ref() } else { None };
            let guard = if local { 100 } else { self.guard_us };
            if win::wait(timer, event, self.deadline, guard) {
                // First controller input wakes a local-mode wait immediately.
                if self.activity.cap() == 0 {
                    win::set_priority(self.priority);
                    self.local = false;
                }
                self.last_fps = 0;
                return;
            }
            if !local {
                // Adapt to occasional scheduler overshoot without reverting to
                // constant polling. Decay slowly after a late wake-up.
                if Instant::now() > self.deadline + Duration::from_micros(80) {
                    self.guard_us = (self.guard_us + 150).min(1_100);
                } else {
                    self.guard_us = self.guard_us.saturating_sub(2).max(300);
                }
            }
        }
        while Instant::now() < self.deadline {
            let left = self.deadline.saturating_duration_since(Instant::now());
            if left > Duration::from_micros(1500) {
                if local && self.activity.cap() == 0 { self.last_fps = 0; return; }
                std::thread::sleep(Duration::from_millis(1));
            } else {
                std::thread::yield_now();
            }
        }
    }
}

impl Drop for Governor {
    fn drop(&mut self) {
        #[cfg(windows)]
        if self.local { win::set_priority(self.priority); }
    }
}

#[cfg(windows)]
mod win {
    use super::*;
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
    use std::ptr::{null, null_mut};
    use windows_sys::Win32::{
        Foundation::{RECT, WAIT_OBJECT_0},
        Graphics::Gdi::{GetMonitorInfoW, MonitorFromWindow, MONITORINFO, MONITOR_DEFAULTTONEAREST},
        System::{Performance::*, SystemInformation::GetTickCount64, Threading::*},
        UI::{Input::KeyboardAndMouse::{GetLastInputInfo, LASTINPUTINFO},
            Shell::{SHQueryUserNotificationState, QUNS_RUNNING_D3D_FULL_SCREEN},
            WindowsAndMessaging::{GetForegroundWindow, GetWindowRect, GetWindowThreadProcessId}},
    };

    pub type Handle = OwnedHandle;

    pub fn event() -> Option<Handle> {
        unsafe {
            let h = CreateEventW(null(), 0, 0, null());
            (!h.is_null()).then(|| OwnedHandle::from_raw_handle(h))
        }
    }
    pub fn wake(e: &Handle) { unsafe { SetEvent(e.as_raw_handle()); } }
    pub fn timer() -> Option<Handle> {
        unsafe {
            let h = CreateWaitableTimerExW(null(), null(), CREATE_WAITABLE_TIMER_HIGH_RESOLUTION, TIMER_ALL_ACCESS);
            (!h.is_null()).then(|| OwnedHandle::from_raw_handle(h))
        }
    }
    pub fn priority() -> i32 { unsafe { GetThreadPriority(GetCurrentThread()) } }
    pub fn set_priority(value: i32) { unsafe { SetThreadPriority(GetCurrentThread(), value); } }

    pub fn wait(timer: &Handle, event: Option<&Handle>, deadline: Instant, guard_us: u64) -> bool {
        let left = deadline.saturating_duration_since(Instant::now());
        // Reserve a short tail for scheduling jitter instead of polling for up to 2 ms.
        let ticks = left.saturating_sub(Duration::from_micros(guard_us)).as_nanos() / 100;
        if ticks == 0 { return false; }
        unsafe {
            let t = timer.as_raw_handle();
            let due = -(ticks as i64);
            if SetWaitableTimer(t, &due, 0, None, null(), 0) == 0 { return false; }
            let handles = [t, event.map_or(null_mut(), |e| e.as_raw_handle())];
            WaitForMultipleObjects(1 + event.is_some() as u32, handles.as_ptr(), 0,
                (left.as_millis() as u32) + 2) == WAIT_OBJECT_0 + 1
        }
    }

    struct Gpu {
        query: isize,
        counter: isize,
        storage: Vec<PDH_FMT_COUNTERVALUE_ITEM_W>,
    }
    impl Drop for Gpu {
        fn drop(&mut self) { unsafe { PdhCloseQuery(self.query); } }
    }
    impl Gpu {
        fn open() -> Option<Self> {
            unsafe {
                let mut query = 0;
                if PdhOpenQueryW(null(), 0, &mut query) != 0 { return None; }
                let mut gpu = Self {query, counter: 0, storage: Vec::new()};
                let path: Vec<u16> = r"\GPU Engine(*)\Utilization Percentage".encode_utf16().chain([0]).collect();
                if PdhAddEnglishCounterW(query, path.as_ptr(), 0, &mut gpu.counter) != 0 { return None; }
                PdhCollectQueryData(query);
                Some(gpu)
            }
        }

        fn load(&mut self, pid: u32) -> f64 {
            unsafe {
                if PdhCollectQueryData(self.query) != 0 { return 0.; }
                let (mut bytes, mut count) = (0, 0);
                if PdhGetFormattedCounterArrayW(self.counter, PDH_FMT_DOUBLE, &mut bytes, &mut count, null_mut()) != PDH_MORE_DATA
                    || bytes == 0 || bytes > 16 * 1024 * 1024 { return 0.; }
                // PDH writes an array followed by its UTF-16 instance names.
                let n = (bytes as usize).div_ceil(std::mem::size_of::<PDH_FMT_COUNTERVALUE_ITEM_W>());
                self.storage.resize_with(n, || std::mem::zeroed());
                if PdhGetFormattedCounterArrayW(self.counter, PDH_FMT_DOUBLE, &mut bytes, &mut count,
                    self.storage.as_mut_ptr()) != 0 || count as usize > n { return 0.; }
                let prefix: Vec<u16> = format!("pid_{pid}_").encode_utf16().collect();
                if bytes as usize > std::mem::size_of_val(self.storage.as_slice()) { return 0.; }
                let mut busy = 0f64;
                for item in &self.storage[..count as usize] {
                    if item.FmtValue.CStatus > 1 || item.szName.is_null() { continue; }
                    let name = item.szName as *const u16;
                    let start = self.storage.as_ptr() as usize;
                    let Some(offset) = (name as usize).checked_sub(start) else { continue };
                    if offset >= bytes as usize || offset % 2 != 0 { continue; }
                    let units = std::slice::from_raw_parts(name, (bytes as usize - offset) / 2);
                    let Some(len) = units.iter().position(|&x| x == 0) else { continue };
                    let text = &units[..len];
                    if text.starts_with(&prefix) && String::from_utf16_lossy(text).contains("_engtype_3D") {
                        busy = busy.max(item.FmtValue.Anonymous.doubleValue);
                    }
                }
                busy
            }
        }
    }

    fn sample(gpu: &mut Option<Gpu>) -> Sample {
        unsafe {
            let mut last = LASTINPUTINFO { cbSize: std::mem::size_of::<LASTINPUTINFO>() as u32, dwTime: 0 };
            if GetLastInputInfo(&mut last) == 0 || (GetTickCount64() as u32).wrapping_sub(last.dwTime) > 6_000 {
                return Sample::default();
            }
            let w = GetForegroundWindow();
            let mut pid = 0;
            let mut r: RECT = std::mem::zeroed();
            let mut mon: MONITORINFO = std::mem::zeroed();
            mon.cbSize = std::mem::size_of::<MONITORINFO>() as u32;
            if w.is_null() || GetWindowThreadProcessId(w, &mut pid) == 0 || pid == std::process::id()
                || GetWindowRect(w, &mut r) == 0 ||
                GetMonitorInfoW(MonitorFromWindow(w, MONITOR_DEFAULTTONEAREST), &mut mon) == 0 {
                return Sample::default();
            }
            let screen = mon.rcMonitor;
            if (r.right-r.left)*2 < screen.right-screen.left || (r.bottom-r.top)*2 < screen.bottom-screen.top {
                return Sample::default();
            }
            let mut state = 0;
            let exclusive = SHQueryUserNotificationState(&mut state) >= 0 && state == QUNS_RUNNING_D3D_FULL_SCREEN;
            let gpu = gpu.as_mut().map_or(0., |q| q.load(pid));
            Sample { pid, gpu, exclusive, local: true }
        }
    }

    pub fn watch(activity: std::sync::Weak<Activity>) {
        let _ = std::thread::Builder::new().name("game-budget".into()).spawn(move || {
            let mut gpu = None;
            let mut detector = Detector::default();
            let mut gpu_retry = Instant::now();
            while let Some(active) = activity.upgrade() {
                // Do not treat the Windows last-input tick from a remote injection
                // as a local player. No PDH queries during active remote control.
                let remote = active.remote_at(active.now());
                let s = if remote { Sample::default() } else { sample(&mut gpu) };
                if !remote && s.pid != 0 && gpu.is_none() && Instant::now() >= gpu_retry {
                    gpu = Gpu::open();
                    gpu_retry = Instant::now() + Duration::from_secs(30);
                }
                let cap = detector.sample(s, remote || active.remote_at(active.now()));
                let old = active.cap();
                active.set_cap(cap);
                if old != cap { tracing::info!("capture local game cap={cap} fps, foreground 3D={:.0}%", s.gpu); }
                drop(active);
                std::thread::sleep(Duration::from_secs(1));
            }
        });
    }
}


#[cfg(test)]
mod tests {
    use super::*;

    fn local(gpu: f64) -> Sample {
        Sample { pid: 100, gpu, exclusive: false, local: true }
    }

    #[test]
    fn local_requires_two_consistent_samples_and_recovers_with_hysteresis() {
        let mut d = Detector::default();
        assert_eq!(d.sample(local(70.), false), 0);
        assert_eq!(d.sample(local(70.), false), 30);
        assert_eq!(d.sample(local(86.), false), 24);
        assert_eq!(d.sample(local(83.), false), 24);
        assert_eq!(d.sample(local(98.), false), 15);
        assert_eq!(d.sample(local(93.), false), 15);
        assert_eq!(d.sample(local(88.), false), 24);
        assert_eq!(d.sample(local(71.), false), 30);
        assert_eq!(d.sample(local(4.), false), 0);
        assert_eq!(d.sample(local(99.), false), 0);
        assert_eq!(d.sample(Sample { pid: 202, ..local(99.) }, false), 0);
    }

    #[test]
    fn remote_or_uncertain_never_caps_even_when_gpu_saturated() {
        let mut d = Detector::default();
        for _ in 0..10 {
            assert_eq!(d.sample(local(100.), true), 0);
            assert_eq!(d.sample(Sample {local:false, ..local(100.)}, false), 0);
        }
        let full = Sample {exclusive:true, ..local(0.)};
        assert_eq!(d.sample(full,false), 0);
        assert_eq!(d.sample(full,false), 30);
        assert_eq!(d.sample(full,true), 0);
    }

    #[test]
    fn controller_overrides_local_even_if_detector_publishes_late() {
        let a = Activity::new();
        a.set_cap(15);
        a.input(&ControlMsg::FrameAck { seq: 3 });
        a.input(&ControlMsg::GamepadInput(Default::default()));
        assert_eq!(a.cap(), 15);
        a.input(&ControlMsg::MouseRelative { dx: 3, dy: 0 });
        assert_eq!(a.cap(), 0);
        a.set_cap(15);
        assert_eq!(a.cap(), 0);
        let then = a.last_remote.load(Ordering::Acquire);
        assert!(a.remote_at(then + 14_999));
        assert!(!a.remote_at(then + 15_000));
    }

    #[test]
    fn gamepad_button_and_keys_exit_local_immediately() {
        for event in [
            ControlMsg::GamepadInput(uu_proto::GamepadState { buttons:1, ..Default::default() }),
            ControlMsg::KeyEvent {vk:65, scan:30, down:true},
            ControlMsg::MouseButton {button:0, down:true},
        ] {
            let a = Activity::new();
            a.set_cap(15);
            a.input(&event);
            assert_eq!(a.cap(), 0);
        }
    }

    #[cfg(windows)]
    #[test]
    fn first_remote_event_breaks_the_local_timer() {
        let a = Activity::new();
        let (Some(timer), Some(event)) = (win::timer(), a.event.as_ref()) else { return; };
        a.set_cap(15);
        let other = a.clone();
        let sender = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(5));
            other.mark();
        });
        let deadline = Instant::now() + Duration::from_millis(250);
        assert!(win::wait(&timer, Some(event), deadline, 100));
        sender.join().unwrap();
        assert_eq!(a.cap(), 0);
    }

    #[test]
    fn stale_local_sample_never_throttles() {
        let mut a = Activity::new();
        let original = Arc::get_mut(&mut a).unwrap();
        original.start -= Duration::from_secs(10);
        original.limit.store((1 << 8) | 15, Ordering::Release);
        assert_eq!(a.cap(), 0);
    }

}
