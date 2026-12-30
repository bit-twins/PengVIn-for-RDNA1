//! The realtime callback never blocks, never locks and never calls out: PCM comes from a lock-free
//! SPSC ring and the sink list is an atomic snapshot protected by a hazard pointer.
//! `SPA_PARAM_EnumFormat` = 3: a fixed `SPA_PARAM_Format` pod stalls the stream in PAUSED.

use std::ffi::{CStr, CString, c_char, c_int, c_uint, c_void};
use std::ops::Deref;
use std::ptr::null_mut;
use std::sync::atomic::{AtomicBool, AtomicPtr, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock, Weak};
use pengvin_probe::{Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

use pengvin_linux::{clock, futex};

use super::{AudioSpec, SharedState, SpatialPass, apply_volume_and_mute, mix_add_f32};

const PW_DIRECTION_OUTPUT: c_int = 1;
const PW_ID_ANY: u32 = 0xffff_ffff;
const PW_STREAM_FLAGS: c_uint = (1 << 0) | (1 << 2) | (1 << 4);
const PW_STREAM_STATE_ERROR: c_int = -1;
const PW_STREAM_STATE_STREAMING: c_int = 3;
const SPA_TYPE_OBJECT: u32 = 15;
const SPA_TYPE_OBJECT_FORMAT: u32 = 0x40003;
const SPA_PARAM_ENUM_FORMAT: u32 = 3;
pub(super) const SCRATCH_FRAMES: usize = 8192;
const STREAMING_TIMEOUT: Duration = Duration::from_secs(2);

static ACTIVE: AtomicBool = AtomicBool::new(false);
static FAILED: AtomicBool = AtomicBool::new(false);
static QUANTUM: AtomicU32 = AtomicU32::new(0);
static STREAM_STATE: (Mutex<c_int>, Condvar) = (Mutex::new(0), Condvar::new());

struct SinksSnapshot {
    sinks: Vec<Arc<SharedState>>,
}

struct WriterState {
    sinks: Vec<Arc<SharedState>>,
    retired: Vec<usize>,
}

/// The sink list published to the realtime thread as an immutable snapshot behind an atomic
/// pointer. Only attach/detach mutate it, under `writer`; the realtime reader takes a hazard
/// pointer so retirement never frees a snapshot it is still walking.
struct SinkRegistry {
    head: AtomicPtr<SinksSnapshot>,
    hazard: AtomicPtr<SinksSnapshot>,
    writer: Mutex<WriterState>,
}

impl SinkRegistry {
    fn new() -> Self {
        let head = Box::into_raw(Box::new(SinksSnapshot { sinks: Vec::new() }));
        Self {
            head: AtomicPtr::new(head),
            hazard: AtomicPtr::new(null_mut()),
            writer: Mutex::new(WriterState {
                sinks: Vec::new(),
                retired: Vec::new(),
            }),
        }
    }

    fn attach(&self, shared: Arc<SharedState>) -> usize {
        let mut writer = self.writer.lock().unwrap_or_else(|e| e.into_inner());
        writer.sinks.push(shared);
        let count = writer.sinks.len();
        self.publish(&mut writer);
        count
    }

    fn detach(&self, id: u64) {
        let mut writer = self.writer.lock().unwrap_or_else(|e| e.into_inner());
        writer.sinks.retain(|s| s.id != id);
        self.publish(&mut writer);
    }

    fn snapshot(&self) -> Vec<Arc<SharedState>> {
        self.writer.lock().unwrap_or_else(|e| e.into_inner()).sinks.clone()
    }

    fn publish(&self, writer: &mut WriterState) {
        let snapshot = Box::into_raw(Box::new(SinksSnapshot { sinks: writer.sinks.clone() }));
        let old = self.head.swap(snapshot, Ordering::SeqCst);
        if !old.is_null() {
            writer.retired.push(old as usize);
        }
        self.collect(writer);
    }

    fn collect(&self, writer: &mut WriterState) {
        let hazard = self.hazard.load(Ordering::SeqCst) as usize;
        let mut i = 0;
        while i < writer.retired.len() {
            if writer.retired[i] == hazard {
                i += 1;
            } else {
                let addr = writer.retired.swap_remove(i);
                // SAFETY: retired snapshots are unlinked and the hazard pointer is the only reader
                // that can still hold this address; it is not this one.
                unsafe { drop(Box::from_raw(addr as *mut SinksSnapshot)) };
            }
        }
    }

    /// Lock-free realtime read side: publishes the snapshot pointer in the hazard slot and
    /// validates it is still current before returning a guard. Bounded to a handful of attempts so
    /// a realtime callback cannot spin against a burst of attaches.
    fn protect(&self) -> Option<SnapshotGuard<'_>> {
        for _ in 0..4 {
            let head = self.head.load(Ordering::Acquire);
            if head.is_null() {
                return None;
            }
            self.hazard.store(head, Ordering::SeqCst);
            if self.head.load(Ordering::SeqCst) == head {
                return Some(SnapshotGuard { registry: self, ptr: head });
            }
        }
        self.hazard.store(null_mut(), Ordering::Release);
        None
    }
}

impl Drop for SinkRegistry {
    fn drop(&mut self) {
        let head = *self.head.get_mut();
        if !head.is_null() {
            // SAFETY: the registry is being dropped, so no reader or writer holds these snapshots.
            unsafe { drop(Box::from_raw(head)) };
        }
        let writer = self.writer.get_mut().unwrap_or_else(|e| e.into_inner());
        for addr in writer.retired.drain(..) {
            // SAFETY: as above, the registry is gone and no reader can reach the retired snapshots.
            unsafe { drop(Box::from_raw(addr as *mut SinksSnapshot)) };
        }
    }
}

struct SnapshotGuard<'a> {
    registry: &'a SinkRegistry,
    ptr: *const SinksSnapshot,
}

impl Deref for SnapshotGuard<'_> {
    type Target = [Arc<SharedState>];

    fn deref(&self) -> &Self::Target {
        // SAFETY: the guard announced `ptr` in the hazard slot and validated it was still the
        // published head; the writer keeps any snapshot named by the hazard alive.
        unsafe { &(*self.ptr).sinks }
    }
}

impl Drop for SnapshotGuard<'_> {
    fn drop(&mut self) {
        self.registry.hazard.store(null_mut(), Ordering::Release);
    }
}

struct HubEntry {
    rate: u32,
    channel_mask: u32,
    sinks: Arc<SinkRegistry>,
    stream: Weak<StreamGuard>,
}

static HUB: Mutex<Option<HubEntry>> = Mutex::new(None);

pub(crate) fn native_active() -> bool {
    ACTIVE.load(Ordering::Relaxed)
}

pub(crate) fn native_failed() -> bool {
    FAILED.load(Ordering::Relaxed)
}

fn wait_for_quantum(ms: u32) -> bool {
    if !ACTIVE.load(Ordering::Relaxed) {
        return false;
    }
    let start = QUANTUM.load(Ordering::Acquire);
    let until = clock::monotonic().saturating_add(Duration::from_millis(u64::from(ms.clamp(1, 20))));
    futex::wait(&QUANTUM, start, clock::Deadline::Monotonic(until));
    true
}

fn tick_quantum() {
    QUANTUM.fetch_add(1, Ordering::Release);
    // The title's pump waits on `QUANTUM`; wake every waiter.
    futex::wake(&QUANTUM, u32::MAX);
}

pub(super) struct Pacer {
    period_frames: u64,
    period: Duration,
    next: Duration,
    retry_deadline: Duration,
    notified: u64,
    last_request: (u64, u64, SpatialPass),
}

impl Pacer {
    pub(super) fn new(spec: AudioSpec) -> Self {
        Self {
            period_frames: u64::from(spec.period_frames),
            period: spec.period_duration(),
            next: Duration::ZERO,
            retry_deadline: Duration::ZERO,
            notified: 0,
            last_request: (0, 0, SpatialPass::Quiet),
        }
    }

    fn request(&mut self, shared: &SharedState, now: Duration) -> bool {
        if !shared.wakes() || now < self.next {
            return false;
        }
        let ring = &shared.rt_ring;
        let drained = shared.pw_drained_frames.load(Ordering::Acquire);
        let cycle = u64::from(shared.pw_last_cycle_frames.load(Ordering::Acquire));
        let pass = ring.spatial_pass();
        let progress = (drained, ring.frames_written(), pass);
        let padding = ring.queued_frames() as u64;
        let capacity = ring.queue_limit() as u64;
        let reserve = ring.effective_reserve() as u64;
        let refill = reserve > 0 && padding < reserve + cycle.saturating_sub(self.period_frames);
        if progress == self.last_request {
            return false;
        }
        if capacity.saturating_sub(padding) < self.period_frames {
            self.notified = drained;
            return false;
        }
        if pass == SpatialPass::PendingSilence && now < self.retry_deadline && cycle > 0 {
            let available = padding + drained.saturating_sub(self.last_request.0);
            let through_retry = (self.period_frames * 3 / 2).div_ceil(cycle) * cycle;
            let through_next = (self.period_frames * 5 / 2).div_ceil(cycle) * cycle;
            if available >= through_retry && available + self.period_frames >= through_next {
                self.next = self.retry_deadline;
                return false;
            }
        }
        if drained.saturating_sub(self.notified) >= self.period_frames {
            self.notified =
                (self.notified + self.period_frames).max(drained.saturating_sub(capacity));
        } else if refill || (cycle > self.period_frames && padding < cycle) {
            self.notified = drained;
        } else {
            return false;
        }
        self.last_request = progress;
        self.retry_deadline = now + self.period * 3 / 2;
        let earliest = now + self.period * 9 / 10;
        self.next = if refill { earliest } else { (self.next + self.period).max(earliest) };
        true
    }
}

fn notify_loop(sinks: Arc<SinkRegistry>, stop: Arc<AtomicBool>) {
    pengvin_linux::thread::prefer_latency();
    let mut seen_quantum = QUANTUM.load(Ordering::Acquire);
    let mut deadline = clock::Deadline::Never;
    while !stop.load(Ordering::Acquire) {
        futex::wait(&QUANTUM, seen_quantum, deadline);
        let now_quantum = QUANTUM.load(Ordering::Acquire);
        if stop.load(Ordering::Acquire) || native_failed() {
            break;
        }
        if now_quantum != seen_quantum {
            seen_quantum = now_quantum;
        }
        let snapshot = sinks.snapshot();
        let mut until = None::<Duration>;
        for shared in snapshot {
            let mut pacer = shared.pw_pacer.lock().unwrap_or_else(|e| e.into_inner());
            let now = clock::monotonic();
            let wake = pacer.request(&shared, now);
            if pacer.next > now {
                until = Some(until.map_or(pacer.next, |at| at.min(pacer.next)));
            }
            drop(pacer);
            if !wake {
                continue;
            }
            let cb = shared
                .period_callback
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone();
            if let Some(cb) = cb
                && shared.wakes()
            {
                cb();
            }
        }
        deadline = until.map_or(clock::Deadline::Never, clock::Deadline::Monotonic);
    }
}

fn wait_streaming(timeout: Duration) -> bool {
    let (lock, cv) = &STREAM_STATE;
    let guard = lock.lock().unwrap_or_else(|e| e.into_inner());
    let (state, _) = match cv.wait_timeout_while(guard, timeout, |s| {
        *s != PW_STREAM_STATE_STREAMING && *s != PW_STREAM_STATE_ERROR
    }) {
        Ok(pair) => pair,
        Err(e) => e.into_inner(),
    };
    *state == PW_STREAM_STATE_STREAMING
}

type PwInit = unsafe extern "C" fn(*mut c_int, *mut *mut *mut c_char);
type PwThreadLoopNew = unsafe extern "C" fn(*const c_char, *const c_void) -> *mut c_void;
type PtrToPtr = unsafe extern "C" fn(*mut c_void) -> *mut c_void;
type PtrToInt = unsafe extern "C" fn(*mut c_void) -> c_int;
type PtrToVoid = unsafe extern "C" fn(*mut c_void);
type PropsNewString = unsafe extern "C" fn(*const c_char) -> *mut c_void;
type GetVersion = unsafe extern "C" fn() -> *const c_char;
type StreamNewSimple = unsafe extern "C" fn(
    *mut c_void,
    *const c_char,
    *mut c_void,
    *const StreamEvents,
    *mut c_void,
) -> *mut c_void;
type StreamConnect =
    unsafe extern "C" fn(*mut c_void, c_int, u32, c_uint, *mut *const c_void, u32) -> c_int;
type StreamDequeue = unsafe extern "C" fn(*mut c_void) -> *mut PwBuffer;
type StreamQueue = unsafe extern "C" fn(*mut c_void, *mut PwBuffer) -> c_int;
type StreamSetActive = unsafe extern "C" fn(*mut c_void, bool) -> c_int;

#[repr(C)]
struct StreamEvents {
    version: u32,
    destroy: *const c_void,
    state_changed: Option<unsafe extern "C" fn(*mut c_void, c_int, c_int, *const c_char)>,
    control_info: *const c_void,
    io_changed: *const c_void,
    param_changed: *const c_void,
    add_buffer: *const c_void,
    remove_buffer: *const c_void,
    process: Option<unsafe extern "C" fn(*mut c_void)>,
    drained: *const c_void,
    command: *const c_void,
    trigger_done: *const c_void,
}

struct EventsTable(StreamEvents);
// SAFETY: the table holds only function pointers and null pointers, never mutated.
unsafe impl Sync for EventsTable {}

static EVENTS: EventsTable = EventsTable(StreamEvents {
    version: 2,
    destroy: std::ptr::null(),
    state_changed: Some(on_state),
    control_info: std::ptr::null(),
    io_changed: std::ptr::null(),
    param_changed: std::ptr::null(),
    add_buffer: std::ptr::null(),
    remove_buffer: std::ptr::null(),
    process: Some(on_process),
    drained: std::ptr::null(),
    command: std::ptr::null(),
    trigger_done: std::ptr::null(),
});

/// `struct pw_buffer` (stream.h); `requested` exists from PipeWire 0.3.49 and is read only on newer libraries.
#[repr(C)]
struct PwBuffer {
    buffer: *mut SpaBuffer,
    user_data: *mut c_void,
    size: u64,
    requested: u64,
}

#[repr(C)]
struct SpaBuffer {
    n_metas: u32,
    n_datas: u32,
    metas: *mut c_void,
    datas: *mut SpaData,
}

#[repr(C)]
struct SpaData {
    type_: u32,
    flags: u32,
    fd: i64,
    mapoffset: u32,
    maxsize: u32,
    data: *mut c_void,
    chunk: *mut SpaChunk,
}

#[repr(C)]
struct SpaChunk {
    offset: u32,
    size: u32,
    stride: i32,
    flags: i32,
}

#[derive(Clone, Copy)]
struct Funcs {
    dequeue: StreamDequeue,
    queue: StreamQueue,
}

static FUNCS: OnceLock<Funcs> = OnceLock::new();

/// State the process callback reads. Owned by the stream guard, freed after the stream is destroyed.
struct State {
    sinks: Arc<SinkRegistry>,
    stream: *mut c_void,
    channels: usize,
    quantum: usize,
    use_requested: bool,
    scratch: Vec<f32>,
    mix: Vec<f32>,
    callbacks: u64,
    latency_asked: bool,
}

struct StreamGuard {
    loop_: *mut c_void,
    stream: *mut c_void,
    state: *mut State,
    disconnect: PtrToInt,
    destroy_stream: PtrToVoid,
    stop_loop: PtrToVoid,
    destroy_loop: PtrToVoid,
    lock: PtrToVoid,
    unlock: PtrToVoid,
    notifier: Option<(Arc<AtomicBool>, JoinHandle<()>)>,
}

// SAFETY: `StreamGuard` is only mutated on its `Drop` after the last sink handle releases it,
// and PipeWire's own calls are serialised by the thread loop lock taken in `Drop`.
unsafe impl Send for StreamGuard {}
// SAFETY: `StreamGuard` offers no shared `&self` mutation; only `Drop` cleans up after refcount 0.
unsafe impl Sync for StreamGuard {}

pub(super) struct Handle {
    sink_id: u64,
    sinks: Arc<SinkRegistry>,
    _stream: Arc<StreamGuard>,
}

impl Drop for Handle {
    fn drop(&mut self) {
        self.sinks.detach(self.sink_id);
        let remaining = self.sinks.snapshot().len();
        tracing::debug!(id = self.sink_id, remaining, "audio pw-native: detached sink");
    }
}

unsafe extern "C" fn on_state(_data: *mut c_void, old: c_int, state: c_int, error: *const c_char) {
    let msg = if error.is_null() {
        String::new()
    } else {
        // SAFETY: PipeWire passes a NUL-terminated string or null.
        unsafe { CStr::from_ptr(error) }.to_string_lossy().into_owned()
    };
    tracing::debug!(old, state, error = %msg, "audio pw-native: stream state");
    {
        let (lock, cv) = &STREAM_STATE;
        *lock.lock().unwrap_or_else(|e| e.into_inner()) = state;
        cv.notify_all();
    }
    if state == PW_STREAM_STATE_ERROR {
        tracing::warn!(error = %msg, "audio pw-native: stream error; the worker backend takes over");
        ACTIVE.store(false, Ordering::Relaxed);
        FAILED.store(true, Ordering::Relaxed);
    }
}

unsafe extern "C" fn on_process(data: *mut c_void) {
    // SAFETY: `data` is the `State` boxed in `open_stream`, alive until the stream is destroyed.
    let st = unsafe { &mut *(data as *mut State) };
    if !st.latency_asked {
        st.latency_asked = true;
        pengvin_linux::thread::prefer_latency();
    }
    let Some(f) = FUNCS.get().copied() else {
        return;
    };
    // SAFETY: the stream pointer is valid while the stream exists.
    let buf = unsafe { (f.dequeue)(st.stream) };
    if buf.is_null() {
        return;
    }
    // SAFETY: PipeWire hands a valid buffer between dequeue and queue.
    unsafe { fill(st, buf) };
    // SAFETY: the buffer is still ours; queue it back to PipeWire.
    unsafe { (f.queue)(st.stream, buf) };
}

/// # Safety
/// `sb` must be a valid spa buffer for the current callback.
unsafe fn empty_chunks(sb: *mut SpaBuffer) {
    // SAFETY: caller contract; `datas` holds `n_datas` entries.
    let (n, datas) = unsafe { ((*sb).n_datas as usize, (*sb).datas) };
    if datas.is_null() {
        return;
    }
    for i in 0..n {
        // SAFETY: `i < n_datas`, so the entry exists.
        let d = unsafe { &*datas.add(i) };
        if !d.chunk.is_null() {
            // SAFETY: the chunk belongs to the buffer for this callback.
            unsafe { (*d.chunk).size = 0 };
        }
    }
}

fn mix_sinks(sinks: &[Arc<SharedState>], frames: usize, ch: usize, scratch: &mut [f32], mix: &mut [f32]) {
    let samples = frames * ch;
    mix[..samples].fill(0.0);
    for sink in sinks {
        if !sink.running.load(Ordering::Acquire) {
            continue;
        }
        let ring = &sink.rt_ring;
        let priming = sink.source == "spatial"
            && !ring.primed()
            && frames < ring.period_frames
            && ring.queued_frames() < ring.reserve_frames + ring.period_frames;
        let read = if priming { 0 } else { ring.read_frames(&mut scratch[..samples], ring.period_frames) };
        sink.pw_last_cycle_frames
            .store(frames as u32, Ordering::Release);
        // Advance the PipeWire quantum clock by `frames` so Pacer wakes priming/starved streams;
        // `frames_played` below tracks only actual PCM frames consumed (`read`).
        sink.pw_drained_frames.fetch_add(frames as u64, Ordering::Release);
        scratch[read * ch..samples].fill(0.0);
        sink.frames_played.fetch_add(read as u64, Ordering::Relaxed);
        let volume = f32::from_bits(sink.volume_bits.load(Ordering::Relaxed));
        let muted = sink.muted.load(Ordering::Relaxed);
        apply_volume_and_mute(&mut scratch[..samples], volume, muted);
        mix_add_f32(&mut mix[..samples], &scratch[..samples], 1.0);
    }
    for s in &mut mix[..samples] {
        *s = if s.is_finite() { s.clamp(-1.0, 1.0) } else { 0.0 };
    }
}

/// Fills one dequeued buffer by mixing all active sinks. Never blocks and never calls out:
/// contended locks give silence for this quantum.
/// # Safety
/// `buf` must be a buffer dequeued from `st.stream` and not yet queued.
unsafe fn fill(st: &mut State, buf: *mut PwBuffer) {
    // SAFETY: caller contract; the spa buffer is valid for the quantum.
    let sb = unsafe { (*buf).buffer };
    if sb.is_null() {
        return;
    }
    // SAFETY: caller contract; `n_datas` and `datas` describe the buffer.
    let n_datas = unsafe { (*sb).n_datas } as usize;
    if n_datas != st.channels || unsafe { (*sb).datas.is_null() } {
        // SAFETY: as above.
        unsafe { empty_chunks(sb) };
        return;
    }
    let ch = st.channels;
    // SAFETY: `n_datas == ch` entries were checked above.
    let datas = unsafe { std::slice::from_raw_parts_mut((*sb).datas, ch) };

    // SAFETY: `requested` is only read when the library is new enough to define it.
    let want = if st.use_requested && unsafe { (*buf).requested } > 0 {
        unsafe { (*buf).requested as usize }
    } else {
        st.quantum
    };
    let max_frames = datas
        .iter()
        .map(|d| d.maxsize as usize / 4)
        .min()
        .unwrap_or(0);
    let frames = max_frames.min(want).min(SCRATCH_FRAMES);
    let samples = frames * ch;
    st.callbacks += 1;

    if let Some(snapshot) = st.sinks.protect() {
        mix_sinks(&snapshot, frames, ch, &mut st.scratch, &mut st.mix);
    } else {
        st.mix[..samples].fill(0.0);
    }

    for (c, d) in datas.iter_mut().enumerate() {
        if !d.data.is_null() {
            // SAFETY: PipeWire maps `maxsize` bytes per planar data; `frames * 4 <= maxsize`.
            let out = unsafe { std::slice::from_raw_parts_mut(d.data as *mut f32, frames) };
            for (i, sample) in out.iter_mut().enumerate() {
                *sample = st.mix[i * ch + c];
            }
        }
        if !d.chunk.is_null() {
            // SAFETY: the chunk belongs to this buffer for this callback.
            let chunk = unsafe { &mut *d.chunk };
            chunk.offset = 0;
            chunk.stride = 4;
            chunk.size = (frames * 4) as u32;
        }
    }
    // Tick only after the mix: the notifier and the title's pump wake on it and take the sink
    // list and ring locks, which would otherwise collide with this quantum's `try_lock`s.
    tick_quantum();
}

/// Built as little-endian words: pod header, object header, then five properties of 6 words each,
/// and for more than two channels the speaker of each (`SPA_FORMAT_AUDIO_position`, an array of
/// ids), in the Windows order the title mixes in ([`super::super::speakers::spa_positions`]).
fn format_pod(rate: u32, channel_mask: u32) -> Vec<u32> {
    let mut body: Vec<u32> = vec![
        SPA_TYPE_OBJECT_FORMAT,
        SPA_PARAM_ENUM_FORMAT,
        1, 0, 4, 3, 1, 0,
        2, 0, 4, 3, 1, 0,
        0x10001, 0, 4, 3, 0x206, 0,
        0x10003, 0, 4, 4, rate, 0,
        0x10004, 0, 4, 4, channel_mask.count_ones(), 0,
    ];
    if let Some(positions) = super::super::speakers::spa_positions(channel_mask) {
        // Key, flags, then an Array pod (type 13) of Id children (size 4, type 3), padded to 8 bytes.
        body.extend([0x10005, 0, (8 + 4 * positions.len()) as u32, 13, 4, 3]);
        body.extend(&positions);
        if positions.len() % 2 == 1 {
            body.push(0);
        }
    }
    let mut pod = vec![(body.len() * 4) as u32, SPA_TYPE_OBJECT];
    pod.extend(body);
    pod
}

fn parse_version(s: &str) -> Option<(u32, u32, u32)> {
    let mut parts = s.split('.').map(|p| {
        p.chars()
            .take_while(|c| c.is_ascii_digit())
            .collect::<String>()
            .parse::<u32>()
            .ok()
    });
    Some((parts.next()??, parts.next()??, parts.next().unwrap_or(Some(0))?))
}

fn version_has_requested(v: (u32, u32, u32)) -> bool {
    v >= (0, 3, 49)
}

fn dl_sym<F: Copy>(lib: *mut c_void, name: &str) -> Option<F> {
    let cname = CString::new(name).ok()?;
    // SAFETY: live dlopen handle and NUL-terminated name; caller names the exact C type.
    let ptr = unsafe { libc::dlsym(lib, cname.as_ptr()) };
    if ptr.is_null() {
        return None;
    }
    // SAFETY: the pointer is a function of type F per the PipeWire ABI listed above.
    Some(unsafe { std::mem::transmute_copy(&ptr) })
}

fn sym<F: Copy>(lib: *mut c_void, name: &str) -> Result<F, String> {
    dl_sym(lib, name).ok_or_else(|| format!("symbol {name} missing from libpipewire"))
}

fn format_matches(stream_rate: u32, stream_mask: u32, spec: AudioSpec) -> Result<(), String> {
    if stream_rate == spec.sample_rate && stream_mask == spec.channel_mask {
        Ok(())
    } else {
        Err(format!(
            "shared native stream is {stream_rate} Hz mask {stream_mask:#x}; sink wants {} Hz mask {:#x}",
            spec.sample_rate, spec.channel_mask
        ))
    }
}

pub(super) fn open(spec: AudioSpec, shared: Arc<SharedState>) -> Result<Handle, String> {
    if !(1..=8).contains(&spec.channels) {
        return Err(format!("{} channels: up to 8 are native", spec.channels));
    }
    let mut hub = HUB.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(entry) = hub.as_ref()
        && let Some(stream) = entry.stream.upgrade()
        && !native_failed()
    {
        format_matches(entry.rate, entry.channel_mask, spec)?;
        let sink_id = shared.id;
        let count = entry.sinks.attach(shared);
        tracing::info!(
            id = sink_id,
            rate = spec.sample_rate,
            channels = spec.channels,
            sinks = count,
            "audio pw-native: attached sink to shared stream"
        );
        return Ok(Handle {
            sink_id,
            sinks: Arc::clone(&entry.sinks),
            _stream: stream,
        });
    }

    *hub = None;
    let sink_id = shared.id;
    let sinks = Arc::new(SinkRegistry::new());
    sinks.attach(shared);
    let stream = Arc::new(open_stream(spec, Arc::clone(&sinks))?);
    *hub = Some(HubEntry {
        rate: spec.sample_rate,
        channel_mask: spec.channel_mask,
        sinks: Arc::clone(&sinks),
        stream: Arc::downgrade(&stream),
    });
    Ok(Handle {
        sink_id,
        sinks,
        _stream: stream,
    })
}

fn open_stream(spec: AudioSpec, sinks: Arc<SinkRegistry>) -> Result<StreamGuard, String> {
    let name = CString::new("libpipewire-0.3.so.0").map_err(|e| e.to_string())?;
    // SAFETY: NUL-terminated library name.
    let lib = unsafe { libc::dlopen(name.as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL) };
    if lib.is_null() {
        return Err("libpipewire-0.3.so.0 not found".into());
    }
    let init: PwInit = sym(lib, "pw_init")?;
    let loop_new: PwThreadLoopNew = sym(lib, "pw_thread_loop_new")?;
    let loop_get: PtrToPtr = sym(lib, "pw_thread_loop_get_loop")?;
    let loop_start: PtrToInt = sym(lib, "pw_thread_loop_start")?;
    let loop_stop: PtrToVoid = sym(lib, "pw_thread_loop_stop")?;
    let loop_destroy: PtrToVoid = sym(lib, "pw_thread_loop_destroy")?;
    let lock: PtrToVoid = sym(lib, "pw_thread_loop_lock")?;
    let unlock: PtrToVoid = sym(lib, "pw_thread_loop_unlock")?;
    let props_new: PropsNewString = sym(lib, "pw_properties_new_string")?;
    let stream_new: StreamNewSimple = sym(lib, "pw_stream_new_simple")?;
    let connect: StreamConnect = sym(lib, "pw_stream_connect")?;
    let disconnect: PtrToInt = sym(lib, "pw_stream_disconnect")?;
    let destroy_stream: PtrToVoid = sym(lib, "pw_stream_destroy")?;
    let dequeue: StreamDequeue = sym(lib, "pw_stream_dequeue_buffer")?;
    let queue: StreamQueue = sym(lib, "pw_stream_queue_buffer")?;
    let set_active: StreamSetActive = sym(lib, "pw_stream_set_active")?;
    let use_requested = dl_sym::<GetVersion>(lib, "pw_get_library_version")
        .and_then(|version| {
            // SAFETY: the library returns a static NUL-terminated version string.
            let text = unsafe { CStr::from_ptr(version()) }.to_str().ok()?;
            parse_version(text)
        })
        .is_some_and(version_has_requested);
    FUNCS.get_or_init(|| Funcs { dequeue, queue });

    static INIT: std::sync::Once = std::sync::Once::new();
    // SAFETY: pw_init accepts null argc/argv.
    INIT.call_once(|| unsafe { init(std::ptr::null_mut(), std::ptr::null_mut()) });

    let channels = spec.channels as usize;
    let cycle_frames = spec.period_frames.next_power_of_two();
    let loop_name = CString::new("pengvin-audio").map_err(|e| e.to_string())?;
    let props_str = CString::new(format!(
        "media.type=Audio media.category=Playback media.role=Game node.name=pengvin-audio node.latency={}/{}",
        cycle_frames, spec.sample_rate
    ))
    .map_err(|e| e.to_string())?;
    let stream_name = CString::new("pengvin audio").map_err(|e| e.to_string())?;

    // SAFETY: valid NUL-terminated name and null props.
    let thread_loop = unsafe { loop_new(loop_name.as_ptr(), std::ptr::null()) };
    if thread_loop.is_null() {
        return Err("pw_thread_loop_new returned null".into());
    }
    let state = Box::into_raw(Box::new(State {
        sinks: Arc::clone(&sinks),
        stream: std::ptr::null_mut(),
        channels,
        quantum: cycle_frames as usize,
        use_requested,
        scratch: vec![0.0; SCRATCH_FRAMES * channels],
        mix: vec![0.0; SCRATCH_FRAMES * channels],
        callbacks: 0,
        latency_asked: false,
    }));
    FAILED.store(false, Ordering::Relaxed);
    *STREAM_STATE.0.lock().unwrap_or_else(|e| e.into_inner()) = 0;

    // SAFETY: the thread loop was created above and is not running yet; on any failure below what
    // was made is destroyed and the state reclaimed.
    let ready = unsafe {
        let inner = loop_get(thread_loop);
        let props = props_new(props_str.as_ptr());
        let stream = stream_new(inner, stream_name.as_ptr(), props, &EVENTS.0, state.cast());
        (*state).stream = stream;
        if stream.is_null() {
            Err("pw_stream_new_simple returned null".to_string())
        } else {
            let pod = format_pod(spec.sample_rate, spec.channel_mask);
            let mut params: [*const c_void; 1] = [pod.as_ptr().cast()];
            let rc = connect(stream, PW_DIRECTION_OUTPUT, PW_ID_ANY, PW_STREAM_FLAGS, params.as_mut_ptr(), 1);
            if rc < 0 {
                destroy_stream(stream);
                Err(format!("pw_stream_connect returned {rc}"))
            } else {
                set_active(stream, true);
                let started = loop_start(thread_loop);
                if started < 0 {
                    disconnect(stream);
                    destroy_stream(stream);
                    Err(format!("pw_thread_loop_start returned {started}"))
                } else {
                    Ok(())
                }
            }
        }
    };
    if let Err(reason) = ready {
        // SAFETY: the loop is not running and nothing references the state any more.
        unsafe {
            loop_destroy(thread_loop);
            drop(Box::from_raw(state));
        }
        return Err(reason);
    }

    // SAFETY: `state` is alive; it is owned by the stream guard from here on.
    let stream = unsafe { (*state).stream };
    let mut guard = StreamGuard {
        loop_: thread_loop,
        stream,
        state,
        disconnect,
        destroy_stream,
        stop_loop: loop_stop,
        destroy_loop: loop_destroy,
        lock,
        unlock,
        notifier: None,
    };
    if !wait_streaming(STREAMING_TIMEOUT) {
        return Err(format!(
            "stream did not reach STREAMING within {} ms",
            STREAMING_TIMEOUT.as_millis()
        ));
    }

    let stop = Arc::new(AtomicBool::new(false));
    let notifier = {
        let stop = Arc::clone(&stop);
        let notify_sinks = Arc::clone(&sinks);
        std::thread::Builder::new()
            .name("pengvin audio notify".into())
            .spawn(move || notify_loop(notify_sinks, stop))
            .map_err(|e| format!("notifier thread: {e}"))?
    };
    guard.notifier = Some((stop, notifier));

    ACTIVE.store(true, Ordering::Relaxed);
    pengvin_win32::time::set_pump_wait(wait_for_quantum);
    tracing::info!(channels, rate = spec.sample_rate, "audio pw-native: stream opened");
    Ok(guard)
}

impl Drop for StreamGuard {
    fn drop(&mut self) {
        ACTIVE.store(false, Ordering::Relaxed);
        if let Some((stop, notifier)) = self.notifier.take() {
            stop.store(true, Ordering::Release);
            tick_quantum();
            let _ = notifier.join();
        }
        // SAFETY: the loop and stream are live until this drop; PipeWire requires the lock for
        // disconnect/destroy and the stop to run without it.
        unsafe {
            (self.lock)(self.loop_);
            (self.disconnect)(self.stream);
            (self.destroy_stream)(self.stream);
            (self.unlock)(self.loop_);
            (self.stop_loop)(self.loop_);
            (self.destroy_loop)(self.loop_);
            let state = Box::from_raw(self.state);
            tracing::info!(callbacks = state.callbacks, "audio pw-native: stream closed");
            drop(state);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use super::super::{CtrlState, PcmRing, SinkBackend};
    use std::time::Instant;

    fn test_shared(spec: AudioSpec, ring: PcmRing, source: &'static str, running: bool) -> Arc<SharedState> {
        let rt_ring = ring.shared();
        Arc::new(SharedState {
            id: 1,
            source,
            opened_at: Instant::now(),
            ring: Mutex::new(ring),
            rt_ring,
            ctrl_lock: Mutex::new(CtrlState {
                running,
                shutdown: false,
            }),
            ctrl_cv: Condvar::new(),
            running: AtomicBool::new(running),
            volume_bits: AtomicU32::new(1.0_f32.to_bits()),
            muted: AtomicBool::new(false),
            frames_played: AtomicU64::new(0),
            backend_kind: Mutex::new(SinkBackend::Null),
            period_callback: Mutex::new(None),
            pw_pacer: Mutex::new(Pacer::new(spec)),
            pw_drained_frames: AtomicU64::new(0),
            pw_last_cycle_frames: AtomicU32::new(0),
        })
    }

    #[test]
    fn format_pod_declares_planar_f32_with_rate_and_channels() {
        let pod = format_pod(48_000, 0x3);
        // Header size is the object body in bytes: object type and param id, then the properties.
        assert_eq!(pod[0] as usize, (pod.len() - 2) * 4);
        assert_eq!(pod[1], SPA_TYPE_OBJECT);
        assert_eq!(pod[2], SPA_TYPE_OBJECT_FORMAT);
        assert_eq!(pod[3], SPA_PARAM_ENUM_FORMAT);
        // Property key, value type word and value for: F32P format, rate, channels.
        assert_eq!(pod[16], 0x10001);
        assert_eq!(pod[20], 0x206);
        assert_eq!(pod[22], 0x10003);
        assert_eq!(pod[26], 48_000);
        assert_eq!(pod[28], 0x10004);
        assert_eq!(pod[32], 2);
    }

    /// `SPA_FORMAT_AUDIO_position`: an Array pod of Id children naming each channel's speaker in the Windows
    /// order (FL FR FC LFE, then the back pair, then the side pair), with no position for stereo.
    #[test]
    fn format_pod_names_each_surround_channel() {
        // SPA ids: FL 3, FR 4, FC 5, LFE 6, SL 7, SR 8, RL 12, RR 13.
        let cases: [(u32, &[u32]); 3] = [
            (0x3, &[]),
            (0x3f, &[3, 4, 5, 6, 12, 13]),
            (0x63f, &[3, 4, 5, 6, 12, 13, 7, 8]),
        ];
        for (mask, want) in cases {
            let channels = mask.count_ones();
            let pod = format_pod(48_000, mask);
            assert_eq!(pod[0] as usize, (pod.len() - 2) * 4, "{channels} channels: object size");
            let position = &pod[34..];
            if want.is_empty() {
                assert!(position.is_empty(), "{channels} channels: no position");
                continue;
            }
            let n = want.len();
            assert_eq!(&position[..6], [0x10005, 0, 8 + 4 * n as u32, 13, 4, 3], "{channels} channels: array header");
            assert_eq!(&position[6..6 + n], want, "{channels} channels: positions");
            assert_eq!(pod.len() % 2, 0, "{channels} channels: 8-byte aligned");
        }
    }

    #[test]
    fn paced_requests_keep_up_across_cycles_shorter_and_longer_than_period() {
        let cases = [
            ("256_below_period", 256usize, 500usize),
            ("512_above_period", 512, 469),
            ("1024_above_period", 1024, 235),
        ];
        const PERIOD: usize = 480;
        const CH: usize = 2;
        const BUF_FRAMES: usize = 1920;

        for (name, cycle, cycles) in cases {
            let ring = PcmRing::new(BUF_FRAMES, CH);
            let rt_ring = ring.shared();
            let shared = Arc::new(SharedState {
                id: 1,
                source: "test",
                opened_at: Instant::now(),
                ring: Mutex::new(ring),
                rt_ring,
                ctrl_lock: Mutex::new(CtrlState {
                    running: true,
                    shutdown: false,
                }),
                ctrl_cv: Condvar::new(),
                running: AtomicBool::new(true),
                volume_bits: AtomicU32::new(1.0_f32.to_bits()),
                muted: AtomicBool::new(false),
                frames_played: AtomicU64::new(0),
                backend_kind: Mutex::new(SinkBackend::Null),
                period_callback: Mutex::new(None),
                pw_pacer: Mutex::new(Pacer::new(AudioSpec::default())),
                pw_drained_frames: AtomicU64::new(0),
                pw_last_cycle_frames: AtomicU32::new(0),
            });

            let period_pcm = vec![0.25_f32; PERIOD * CH];
            // Title pre-fills two 480-frame periods (matching WASAPI's initial cushion) before start.
            shared.ring.lock().unwrap().write_frames(&period_pcm);
            shared.ring.lock().unwrap().write_frames(&period_pcm);
            let mut scratch = vec![0.0_f32; cycle * CH];
            let mut mix = vec![0.0_f32; cycle * CH];
            let sinks = [Arc::clone(&shared)];

            let mut total_written = (2 * PERIOD) as u64;
            let mut total_played = 0u64;
            let mut steady_underruns = 0u64;

            let at = |n: usize| {
                let frames = (n * cycle) as u64;
                Duration::from_secs(1) + Duration::from_nanos(frames * 1_000_000_000 / 48_000)
            };
            let mut last = Duration::ZERO;
            for step in 0..cycles {
                let before_underruns = shared.ring.lock().unwrap().underruns();
                mix_sinks(&sinks, cycle, CH, &mut scratch, &mut mix);
                total_played += cycle as u64;
                if step > 0 || cycle <= 2 * PERIOD {
                    steady_underruns += shared.ring.lock().unwrap().underruns() - before_underruns;
                }

                let mut now = at(step);
                let mut pacer = shared.pw_pacer.lock().unwrap();
                while now < at(step + 1) {
                    if pacer.request(&shared, now) {
                        assert!(now >= last + Duration::from_millis(9), "case {name}: burst");
                        last = now;
                        let next = pacer.next;
                        assert!(
                            !pacer.request(&shared, next),
                            "case {name}: unanswered wake"
                        );
                        let w = shared.ring.lock().unwrap().write_frames(&period_pcm);
                        assert_eq!(w, PERIOD, "case {name}: ring must accept a full period");
                        total_written += w as u64;
                    }
                    if pacer.next <= now {
                        break;
                    }
                    now = pacer.next;
                }
            }

            assert_eq!(steady_underruns, 0, "case {name}: steady-state underruns");
            assert!(
                total_written >= total_played,
                "case {name}: frames_written ({total_written}) fell behind frames_played ({total_played})"
            );
            assert!(
                total_written - total_played <= BUF_FRAMES as u64,
                "case {name}: frames_written ({total_written}) ran too far ahead of frames_played ({total_played})"
            );
        }
    }

    #[test]
    fn mix_sinks_accounts_only_frames_actually_consumed() {
        const CH: usize = 2;
        let spec = AudioSpec {
            sample_rate: 48_000,
            channels: 2,
            channel_mask: 0x3,
            period_frames: 480,
            buffer_frames: 1920,
            reserve_frames: 0,
            ..AudioSpec::default()
        };
        let shared = test_shared(spec, PcmRing::new(1920, CH), "test", true);
        let sinks = [Arc::clone(&shared)];
        let mut scratch = vec![0.0_f32; 480 * CH];
        let mut mix = vec![0.0_f32; 480 * CH];

        let mut partial = Vec::with_capacity(100 * CH);
        for _ in 0..100 {
            partial.push(0.5_f32);
            partial.push(-0.25_f32);
        }
        assert_eq!(shared.ring.lock().unwrap().write_frames(&partial), 100);

        mix_sinks(&sinks, 480, CH, &mut scratch, &mut mix);
        assert_eq!(shared.pw_drained_frames.load(Ordering::Acquire), 480);
        assert_eq!(shared.frames_played.load(Ordering::Relaxed), 100);
        assert_eq!(&mix[..4], &[0.5, -0.25, 0.5, -0.25]);
        assert_eq!(&mix[100 * CH..], vec![0.0; 380 * CH].as_slice());

        // A zero read advances the PipeWire quantum clock (so Pacer wakes the producer),
        // does not advance `frames_played`, and counts one underrun.
        let before = shared.ring.lock().unwrap().underruns();
        mix_sinks(&sinks, 480, CH, &mut scratch, &mut mix);
        assert_eq!(shared.pw_drained_frames.load(Ordering::Acquire), 960);
        assert_eq!(shared.frames_played.load(Ordering::Relaxed), 100);
        assert_eq!(shared.ring.lock().unwrap().underruns(), before + 1);
        assert!(mix.iter().all(|&sample| sample == 0.0));

        // A short write is accounted in `frames_played` by exactly the frames it held.
        let mut partial = Vec::with_capacity(300 * CH);
        for _ in 0..300 {
            partial.push(0.125_f32);
            partial.push(0.25_f32);
        }
        assert_eq!(shared.ring.lock().unwrap().write_frames(&partial), 300);
        mix_sinks(&sinks, 480, CH, &mut scratch, &mut mix);
        assert_eq!(shared.pw_drained_frames.load(Ordering::Acquire), 1440);
        assert_eq!(shared.frames_played.load(Ordering::Relaxed), 400);
    }

    #[test]
    fn mix_sinks_does_not_account_priming_silence_as_played() {
        const CH: usize = 2;
        let spec = AudioSpec {
            sample_rate: 48_000,
            channels: 2,
            channel_mask: 0x3,
            period_frames: 480,
            buffer_frames: 1920,
            reserve_frames: 1920,
            ..AudioSpec::default()
        };
        let ring = PcmRing::for_sink(spec, true);
        let shared = test_shared(spec, ring, "spatial", true);
        let sinks = [Arc::clone(&shared)];
        let mut scratch = vec![0.0_f32; 256 * CH];
        let mut mix = vec![0.0_f32; 256 * CH];
        let mut pcm = vec![0.5_f32; 100 * CH];
        pcm[1] = -0.5;
        assert_eq!(shared.ring.lock().unwrap().write_frames(&pcm), 100);
        mix_sinks(&sinks, 256, CH, &mut scratch, &mut mix);
        assert_eq!(shared.pw_drained_frames.load(Ordering::Acquire), 256);
        assert_eq!(shared.frames_played.load(Ordering::Relaxed), 0);
        assert_eq!(shared.ring.lock().unwrap().underruns(), 0);
        assert!(mix.iter().all(|&sample| sample == 0.0));
    }

    #[test]
    fn pacer_wakes_empty_priming_stream_on_first_quantum() {
        const CH: usize = 2;
        let spec = AudioSpec {
            sample_rate: 48_000,
            channels: 2,
            channel_mask: 0x3,
            period_frames: 480,
            buffer_frames: 1920,
            reserve_frames: 1920,
            ..AudioSpec::default()
        };
        let shared = test_shared(spec, PcmRing::for_sink(spec, true), "spatial", true);
        let sinks = [Arc::clone(&shared)];
        let mut scratch = vec![0.0_f32; 512 * CH];
        let mut mix = vec![0.0_f32; 512 * CH];

        // Even with 0 frames written (freshly opened spatial stream), the first quantum must
        // advance `pw_drained_frames` so `Pacer::request` wakes the producer to fill the reserve.
        mix_sinks(&sinks, 512, CH, &mut scratch, &mut mix);
        assert_eq!(shared.frames_played.load(Ordering::Relaxed), 0);
        let mut pacer = shared.pw_pacer.lock().unwrap();
        assert!(
            pacer.request(&shared, Duration::from_millis(10)),
            "pacer must wake an empty priming spatial stream instead of deadlocking at (0, 0)"
        );
    }

    #[test]
    fn sink_registry_snapshot_survives_detach_while_rt_guard_is_held() {
        let spec = AudioSpec {
            sample_rate: 48_000,
            channels: 2,
            channel_mask: 0x3,
            period_frames: 480,
            buffer_frames: 1920,
            reserve_frames: 0,
            ..AudioSpec::default()
        };
        let shared = test_shared(spec, PcmRing::new(1920, 2), "test", true);
        let registry = SinkRegistry::new();
        assert_eq!(registry.attach(Arc::clone(&shared)), 1);
        let guard = registry.protect().expect("snapshot guard");
        assert_eq!(guard.len(), 1);
        registry.detach(shared.id);
        // The reader's hazard keeps the older snapshot alive until the guard drops.
        assert_eq!(guard.len(), 1);
        drop(guard);
        assert!(registry.protect().expect("snapshot guard").is_empty());
    }

}
