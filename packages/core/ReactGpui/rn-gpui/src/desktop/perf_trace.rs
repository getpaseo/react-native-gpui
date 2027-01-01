//! On-demand 5-second performance trace recorder.
//!
//! Zero runtime overhead when idle: mount recording is gated behind a single
//! relaxed `AtomicBool`, GPUI's `profiler::set_trace_enabled(true)` is only
//! active for the capture window (and cleared unconditionally on finish, error,
//! reload, or shutdown), and V8's `CpuProfiler` runs only during capture under a
//! unique per-trace title so it never collides with an attached DevTools session.

use crate::desktop::{app_menu, perf_monitor};
use crate::store::store_from;
use futures::channel::oneshot;
use futures::future::{self, Either};
use gpui::App;
#[cfg(feature = "perf-timing")]
use gpui::WindowId;
use serde_json::{json, Value};
use std::collections::HashMap;
#[cfg(not(unix))]
use std::fs::File;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub const DEFAULT_DURATION_MS: u64 = 5_000;
/// Upper bound preventing `Instant::now() + duration` overflow and unbounded
/// in-memory frame/mount ring growth during a trace.
pub const MAX_DURATION_MS: u64 = 300_000;
const DEFAULT_STOP_TIMEOUT: Duration = Duration::from_secs(2);
const CPU_PROFILER_SAMPLING_INTERVAL_US: i32 = 100;
const MAX_RECORDED_MOUNTS: usize = 100_000;
const MAX_RECORDED_TIMINGS: usize = 100_000;
const SLOW_FRAMES_LIMIT: usize = 10;

/// Public result returned to TurboModule callers and emitted in
/// `gpuiDesktop:traceCaptured`.
#[derive(Clone, Debug, PartialEq)]
pub struct PerfTraceResult {
    pub dir: String,
    pub js_profile_path: Option<String>,
    pub native_frames_path: String,
    pub chrome_trace_path: String,
    pub duration_ms: f64,
    pub frame_count: u64,
    pub late_frames: u64,
    pub max_draw_ms: f64,
    pub reloaded: bool,
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct Percentiles {
    pub p50: f64,
    pub p95: f64,
    pub p99: f64,
    pub max: f64,
}

impl Percentiles {
    pub(crate) fn from_samples(samples: &[f64]) -> Self {
        let mut sorted: Vec<f64> = samples.iter().copied().filter(|v| v.is_finite()).collect();
        if sorted.is_empty() {
            return Self::default();
        }
        sorted.sort_by(f64::total_cmp);
        let at = |q: f64| -> f64 {
            let n = sorted.len();
            let idx = ((q * n as f64).ceil() as usize)
                .saturating_sub(1)
                .min(n - 1);
            round3(sorted[idx])
        };
        Self {
            p50: at(0.50),
            p95: at(0.95),
            p99: at(0.99),
            max: round3(*sorted.last().unwrap_or(&0.0)),
        }
    }

    fn to_json(self) -> Value {
        json!({
            "p50": self.p50,
            "p95": self.p95,
            "p99": self.p99,
            "max": self.max,
        })
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct LayoutStatsDelta {
    pub frames: u64,
    pub nodes_created: u64,
    pub nodes_reused: u64,
    pub nodes_freed: u64,
    pub style_compares: u64,
    pub style_writes: u64,
    pub children_writes: u64,
    pub measure_rebinds: u64,
    pub measurements_kept: u64,
    pub measurements_replayed: u64,
    pub measure_calls: u64,
    pub compute_layout_calls: u64,
    pub lines_shaped: u64,
    pub views_built: u64,
    pub views_reused: u64,
    pub layer_frames_composited: u64,
    pub layer_frames_repainted: u64,
    pub tiles_dirtied: u64,
    pub layer_rebuilds_for_input: u64,
    pub layers_demoted: u64,
    pub build_ms: f64,
    pub prepaint_ms: f64,
    pub paint_ms: f64,
    pub measure_ms: Option<f64>,
    pub compute_layout_ms: Option<f64>,
    pub shape_ms: Option<f64>,
}

#[cfg(feature = "perf-timing")]
fn non_zero_duration_ms(duration: Duration) -> Option<f64> {
    if duration.is_zero() {
        None
    } else {
        Some(round3(duration_ms(duration)))
    }
}

#[cfg(feature = "perf-timing")]
fn add_optional_ms(a: Option<f64>, b: Option<f64>) -> Option<f64> {
    match (a, b) {
        (Some(x), Some(y)) => Some(round3(x + y)),
        (Some(x), None) | (None, Some(x)) => Some(x),
        (None, None) => None,
    }
}

impl LayoutStatsDelta {
    #[cfg(feature = "perf-timing")]
    pub(crate) fn diff(start: &gpui::LayoutStats, end: &gpui::LayoutStats) -> Self {
        Self {
            frames: end.frames.saturating_sub(start.frames),
            nodes_created: end.nodes_created.saturating_sub(start.nodes_created),
            nodes_reused: end.nodes_reused.saturating_sub(start.nodes_reused),
            nodes_freed: end.nodes_freed.saturating_sub(start.nodes_freed),
            style_compares: end.style_compares.saturating_sub(start.style_compares),
            style_writes: end.style_writes.saturating_sub(start.style_writes),
            children_writes: end.children_writes.saturating_sub(start.children_writes),
            measure_rebinds: end.measure_rebinds.saturating_sub(start.measure_rebinds),
            measurements_kept: end
                .measurements_kept
                .saturating_sub(start.measurements_kept),
            measurements_replayed: end
                .measurements_replayed
                .saturating_sub(start.measurements_replayed),
            measure_calls: end.measure_calls.saturating_sub(start.measure_calls),
            compute_layout_calls: end
                .compute_layout_calls
                .saturating_sub(start.compute_layout_calls),
            lines_shaped: end.lines_shaped.saturating_sub(start.lines_shaped),
            views_built: end.views_built.saturating_sub(start.views_built),
            views_reused: end.views_reused.saturating_sub(start.views_reused),
            layer_frames_composited: end
                .layer_frames_composited
                .saturating_sub(start.layer_frames_composited),
            layer_frames_repainted: end
                .layer_frames_repainted
                .saturating_sub(start.layer_frames_repainted),
            tiles_dirtied: end.tiles_dirtied.saturating_sub(start.tiles_dirtied),
            layer_rebuilds_for_input: end
                .layer_rebuilds_for_input
                .saturating_sub(start.layer_rebuilds_for_input),
            layers_demoted: end.layers_demoted.saturating_sub(start.layers_demoted),
            build_ms: round3(duration_ms(end.build_time.saturating_sub(start.build_time))),
            prepaint_ms: round3(duration_ms(
                end.prepaint_time.saturating_sub(start.prepaint_time),
            )),
            paint_ms: round3(duration_ms(end.paint_time.saturating_sub(start.paint_time))),
            measure_ms: non_zero_duration_ms(end.measure_time.saturating_sub(start.measure_time)),
            compute_layout_ms: non_zero_duration_ms(
                end.compute_layout_time
                    .saturating_sub(start.compute_layout_time),
            ),
            shape_ms: non_zero_duration_ms(end.shape_time.saturating_sub(start.shape_time)),
        }
    }

    #[cfg(feature = "perf-timing")]
    pub(crate) fn add_assign(&mut self, other: &Self) {
        self.frames = self.frames.saturating_add(other.frames);
        self.nodes_created = self.nodes_created.saturating_add(other.nodes_created);
        self.nodes_reused = self.nodes_reused.saturating_add(other.nodes_reused);
        self.nodes_freed = self.nodes_freed.saturating_add(other.nodes_freed);
        self.style_compares = self.style_compares.saturating_add(other.style_compares);
        self.style_writes = self.style_writes.saturating_add(other.style_writes);
        self.children_writes = self.children_writes.saturating_add(other.children_writes);
        self.measure_rebinds = self.measure_rebinds.saturating_add(other.measure_rebinds);
        self.measurements_kept = self
            .measurements_kept
            .saturating_add(other.measurements_kept);
        self.measurements_replayed = self
            .measurements_replayed
            .saturating_add(other.measurements_replayed);
        self.measure_calls = self.measure_calls.saturating_add(other.measure_calls);
        self.compute_layout_calls = self
            .compute_layout_calls
            .saturating_add(other.compute_layout_calls);
        self.lines_shaped = self.lines_shaped.saturating_add(other.lines_shaped);
        self.views_built = self.views_built.saturating_add(other.views_built);
        self.views_reused = self.views_reused.saturating_add(other.views_reused);
        self.layer_frames_composited = self
            .layer_frames_composited
            .saturating_add(other.layer_frames_composited);
        self.layer_frames_repainted = self
            .layer_frames_repainted
            .saturating_add(other.layer_frames_repainted);
        self.tiles_dirtied = self.tiles_dirtied.saturating_add(other.tiles_dirtied);
        self.layer_rebuilds_for_input = self
            .layer_rebuilds_for_input
            .saturating_add(other.layer_rebuilds_for_input);
        self.layers_demoted = self.layers_demoted.saturating_add(other.layers_demoted);
        self.build_ms = round3(self.build_ms + other.build_ms);
        self.prepaint_ms = round3(self.prepaint_ms + other.prepaint_ms);
        self.paint_ms = round3(self.paint_ms + other.paint_ms);
        self.measure_ms = add_optional_ms(self.measure_ms, other.measure_ms);
        self.compute_layout_ms = add_optional_ms(self.compute_layout_ms, other.compute_layout_ms);
        self.shape_ms = add_optional_ms(self.shape_ms, other.shape_ms);
    }

    fn to_json(&self) -> Value {
        json!({
            "frames": self.frames,
            "nodesCreated": self.nodes_created,
            "nodesReused": self.nodes_reused,
            "nodesFreed": self.nodes_freed,
            "styleCompares": self.style_compares,
            "styleWrites": self.style_writes,
            "childrenWrites": self.children_writes,
            "measureRebinds": self.measure_rebinds,
            "measurementsKept": self.measurements_kept,
            "measurementsReplayed": self.measurements_replayed,
            "measureCalls": self.measure_calls,
            "computeLayoutCalls": self.compute_layout_calls,
            "linesShaped": self.lines_shaped,
            "viewsBuilt": self.views_built,
            "viewsReused": self.views_reused,
            "layerFramesComposited": self.layer_frames_composited,
            "layerFramesRepainted": self.layer_frames_repainted,
            "tilesDirtied": self.tiles_dirtied,
            "layerRebuildsForInput": self.layer_rebuilds_for_input,
            "layersDemoted": self.layers_demoted,
            "buildMs": self.build_ms,
            "prepaintMs": self.prepaint_ms,
            "paintMs": self.paint_ms,
            "measureMs": self.measure_ms,
            "computeLayoutMs": self.compute_layout_ms,
            "shapeMs": self.shape_ms,
        })
    }
}

#[derive(Clone, Debug)]
pub(crate) struct FrameSample {
    pub window_id: u64,
    pub draw_start: Instant,
    pub draw_end: Instant,
    pub dirty_at: Option<Instant>,
    pub signal_at: Option<Instant>,
    pub refresh_interval: Option<Duration>,
    pub invalidations: u64,
    pub request_layout: Duration,
    pub prepaint: Duration,
    pub paint: Duration,
    pub present_start: Option<Instant>,
    pub present_end: Option<Instant>,
    pub late: bool,
    pub missed_refreshes: u64,
}

impl FrameSample {
    fn draw_ms(&self) -> f64 {
        duration_ms(self.draw_end.saturating_duration_since(self.draw_start))
    }

    fn request_layout_ms(&self) -> f64 {
        duration_ms(self.request_layout)
    }

    fn prepaint_ms(&self) -> f64 {
        duration_ms(self.prepaint)
    }

    fn paint_ms(&self) -> f64 {
        duration_ms(self.paint)
    }

    fn present_ms(&self) -> Option<f64> {
        match (self.present_start, self.present_end) {
            (Some(start), Some(end)) => Some(duration_ms(end.saturating_duration_since(start))),
            _ => None,
        }
    }

    fn total_ms(&self) -> f64 {
        self.draw_ms() + self.present_ms().unwrap_or(0.0)
    }

    /// How many display refreshes elapsed while pending dirty changes waited
    /// before the frame signal/draw began (`dirty_at` to `signal_at`, falling
    /// back to `draw_start` when `signal_at` is unavailable), using the same
    /// ceiling rule as `missed_refreshes`. Complementary to `missed_refreshes`,
    /// which measures post-`max(dirty_at, signal_at)` draw/present work.
    pub(crate) fn starved_refreshes(&self) -> u64 {
        let (Some(dirty_at), Some(refresh_interval)) = (self.dirty_at, self.refresh_interval)
        else {
            return 0;
        };
        let interval_ns = refresh_interval.as_nanos();
        if interval_ns == 0 {
            return 0;
        }
        let wait_end = self.signal_at.unwrap_or(self.draw_start);
        let wait = wait_end.saturating_duration_since(dirty_at);
        let refreshes = wait.as_nanos().div_ceil(interval_ns).max(1);
        u64::try_from(refreshes - 1).unwrap_or(u64::MAX)
    }

    fn to_json(&self, t0: Instant) -> Value {
        let t_ms = round3(duration_ms(self.draw_start.saturating_duration_since(t0)));
        let dirty_to_draw_ms = self
            .dirty_at
            .map(|dirty| round3(duration_ms(self.draw_end.saturating_duration_since(dirty))));
        let signal_to_draw_ms = self
            .signal_at
            .map(|sig| round3(duration_ms(self.draw_end.saturating_duration_since(sig))));
        json!({
            "tMs": t_ms,
            "windowId": self.window_id,
            "refreshIntervalMs": self.refresh_interval.map(|d| round3(duration_ms(d))),
            "dirtyToDrawMs": dirty_to_draw_ms,
            "signalToDrawMs": signal_to_draw_ms,
            "drawMs": round3(self.draw_ms()),
            "requestLayoutMs": round3(self.request_layout_ms()),
            "prepaintMs": round3(self.prepaint_ms()),
            "paintMs": round3(self.paint_ms()),
            "presentMs": self.present_ms().map(round3),
            "invalidations": self.invalidations,
            "late": self.late,
            "missedRefreshes": self.missed_refreshes,
            "starvedRefreshes": self.starved_refreshes(),
        })
    }
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct RawMountEvent {
    pub started: Instant,
    pub surface_id: i32,
    pub ops: usize,
    pub apply_ms: f64,
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct RawTimingEvent {
    pub started: Instant,
    pub duration_ms: f64,
}

#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct MemorySnapshot {
    rss_bytes: u64,
    js_heap_bytes: u64,
    mounted_views: usize,
}

/// Engine-side CPU profiler transport.
pub(crate) trait CpuProfilerBackend: Send + Sync + 'static {
    fn is_supported(&self) -> bool;
    fn start(&self, title: &str, sampling_interval_us: i32) -> bool;
    fn stop(&self, request_id: u64, title: &str);
}

struct CxxCpuProfilerBackend;

impl CpuProfilerBackend for CxxCpuProfilerBackend {
    fn is_supported(&self) -> bool {
        #[cfg(test)]
        {
            false
        }
        #[cfg(not(test))]
        {
            rn_gpui_sys::ffi::rn_gpui_cpu_profiler_supported()
        }
    }

    fn start(&self, title: &str, sampling_interval_us: i32) -> bool {
        #[cfg(test)]
        {
            let _ = (title, sampling_interval_us);
            false
        }
        #[cfg(not(test))]
        {
            rn_gpui_sys::ffi::rn_gpui_cpu_profiler_start(title, sampling_interval_us)
        }
    }

    fn stop(&self, request_id: u64, title: &str) {
        #[cfg(test)]
        {
            let _ = title;
            deliver_cpu_profiler_done(request_id, String::new());
        }
        #[cfg(not(test))]
        {
            rn_gpui_sys::ffi::rn_gpui_cpu_profiler_stop(request_id, title);
        }
    }
}

// --- Process-wide low-overhead state ----------------------------------------

/// `0` when idle; otherwise the unique monotonic generation id of the active
/// capture. Tying guard cleanup and cancellation checks to this generation
/// guarantees `shutdown()` and stale tasks can never interfere with a newer
/// capture.
static ACTIVE_CAPTURE_GEN: AtomicU64 = AtomicU64::new(0);
static ACTIVE_CAPTURE_DURATION_MS: AtomicU64 = AtomicU64::new(0);
static TRACE_EVENTS_ACTIVE: AtomicBool = AtomicBool::new(false);
static RELOADED_DURING_CAPTURE: AtomicBool = AtomicBool::new(false);
static TRACE_SEQ: AtomicU64 = AtomicU64::new(1);
static NEXT_PROFILER_REQUEST_ID: AtomicU64 = AtomicU64::new(1);
static ACTIVE_MOUNTS: Mutex<Vec<RawMountEvent>> = Mutex::new(Vec::new());
static ACTIVE_ON_FRAMES: Mutex<Vec<RawTimingEvent>> = Mutex::new(Vec::new());
static ACTIVE_POINTER_EVENTS: Mutex<Vec<RawTimingEvent>> = Mutex::new(Vec::new());
static PENDING_PROFILER_STOPS: OnceLock<Mutex<HashMap<u64, oneshot::Sender<String>>>> =
    OnceLock::new();
static PROFILER_HANDLER_INSTALLED: OnceLock<()> = OnceLock::new();

fn pending_profiler_stops() -> &'static Mutex<HashMap<u64, oneshot::Sender<String>>> {
    PENDING_PROFILER_STOPS.get_or_init(|| Mutex::new(HashMap::new()))
}

fn install_cpu_profiler_handler() {
    PROFILER_HANDLER_INSTALLED.get_or_init(|| {
        let _ = rn_gpui_sys::CPU_PROFILER_DONE_HANDLER.set(Box::new(|request_id, json| {
            deliver_cpu_profiler_done(request_id, json);
        }));
    });
}

pub(crate) fn deliver_cpu_profiler_done(request_id: u64, json: String) {
    let sender = pending_profiler_stops()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .remove(&request_id);
    if let Some(sender) = sender {
        let _ = sender.send(json);
    }
}

fn register_profiler_stop_waiter() -> (u64, oneshot::Receiver<String>) {
    let request_id = NEXT_PROFILER_REQUEST_ID.fetch_add(1, Ordering::Relaxed);
    let (tx, rx) = oneshot::channel();
    pending_profiler_stops()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .insert(request_id, tx);
    (request_id, rx)
}

fn cancel_profiler_stop_waiter(request_id: u64) {
    pending_profiler_stops()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .remove(&request_id);
}

#[inline]
fn is_capture_cancelled(capture_gen: u64) -> bool {
    ACTIVE_CAPTURE_GEN.load(Ordering::Acquire) != capture_gen
}

/// Fast single-atomic check for `bootstrap.rs` mount loop (zero cost when idle).
#[inline]
pub fn is_capturing_events() -> bool {
    TRACE_EVENTS_ACTIVE.load(Ordering::Relaxed)
}

/// Whether a performance trace capture is currently active.
pub fn is_capturing() -> bool {
    ACTIVE_CAPTURE_GEN.load(Ordering::Acquire) != 0
}

/// Configured duration in ms of the currently active trace capture, if any.
pub fn active_duration_ms() -> Option<u64> {
    if !is_capturing() {
        return None;
    }
    let ms = ACTIVE_CAPTURE_DURATION_MS.load(Ordering::Acquire);
    (ms > 0).then_some(ms)
}

/// Records one applied `MountBatch` while a trace capture is active.
pub fn record_mount(started: Instant, surface_id: i32, ops: usize, apply_ms: f64) {
    if !TRACE_EVENTS_ACTIVE.load(Ordering::Relaxed) {
        return;
    }
    let mut mounts = ACTIVE_MOUNTS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if mounts.len() < MAX_RECORDED_MOUNTS {
        mounts.push(RawMountEvent {
            started,
            surface_id,
            ops,
            apply_ms,
        });
    }
}

fn record_timing(buffer: &Mutex<Vec<RawTimingEvent>>, started: Instant, duration_ms: f64) {
    if !TRACE_EVENTS_ACTIVE.load(Ordering::Relaxed) {
        return;
    }
    let mut events = buffer
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if events.len() < MAX_RECORDED_TIMINGS {
        events.push(RawTimingEvent {
            started,
            duration_ms,
        });
    }
}

fn drain_buffer<T>(buffer: &Mutex<Vec<T>>) -> Vec<T> {
    let mut locked = buffer
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    std::mem::take(&mut *locked)
}

/// Records one `Host::on_frame` call duration while a trace capture is active.
pub fn record_on_frame(started: Instant, duration_ms: f64) {
    record_timing(&ACTIVE_ON_FRAMES, started, duration_ms);
}

/// Records one `Host::dispatch_pointer_event` call duration while a trace
/// capture is active.
pub fn record_pointer_event(started: Instant, duration_ms: f64) {
    record_timing(&ACTIVE_POINTER_EVENTS, started, duration_ms);
}

fn clear_active_event_buffers() {
    ACTIVE_MOUNTS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clear();
    ACTIVE_ON_FRAMES
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clear();
    ACTIVE_POINTER_EVENTS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clear();
}

/// Marks the active trace capture (if any) as having experienced a JS reload.
pub fn note_reload() {
    if is_capturing() {
        RELOADED_DURING_CAPTURE.store(true, Ordering::Release);
    }
}

/// Disables tracing flags, invalidates any in-flight capture generation, and
/// cancels pending profiler stop waiters (dropping senders so awaiting tasks
/// abort cleanly without writing partial traces).
pub fn shutdown() {
    ACTIVE_CAPTURE_GEN.store(0, Ordering::Release);
    ACTIVE_CAPTURE_DURATION_MS.store(0, Ordering::Release);
    TRACE_EVENTS_ACTIVE.store(false, Ordering::Release);
    clear_active_event_buffers();
    #[cfg(feature = "perf-timing")]
    gpui::profiler::set_trace_enabled(false);
    // Drop pending senders rather than sending an empty payload so in-flight
    // capture tasks observe `oneshot::Canceled` and exit without writing.
    pending_profiler_stops()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clear();
}

/// RAII guard guaranteeing `gpui::profiler::set_trace_enabled(false)`,
/// `TRACE_EVENTS_ACTIVE = false`, and `ACTIVE_CAPTURE_GEN = 0` are always
/// restored for its own capture generation even on error, reload, panic, or
/// task cancellation, without ever clearing a newer capture's state.
struct CaptureCleanupGuard {
    capture_gen: u64,
    active: bool,
    menu_synced: bool,
}

impl CaptureCleanupGuard {
    fn new(capture_gen: u64) -> Self {
        Self {
            capture_gen,
            active: true,
            menu_synced: false,
        }
    }

    fn mark_menu_restored(&mut self) {
        self.menu_synced = true;
    }

    /// Releases global state only if `self.capture_gen` still owns the active
    /// capture slot. Returns `true` if this guard owned and cleared the slot.
    fn release(&mut self) -> bool {
        if !self.active {
            return false;
        }
        self.active = false;
        if ACTIVE_CAPTURE_GEN
            .compare_exchange(self.capture_gen, 0, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
        {
            ACTIVE_CAPTURE_DURATION_MS.store(0, Ordering::Release);
            TRACE_EVENTS_ACTIVE.store(false, Ordering::Release);
            clear_active_event_buffers();
            #[cfg(feature = "perf-timing")]
            gpui::profiler::set_trace_enabled(false);
            return true;
        }
        false
    }
}

impl Drop for CaptureCleanupGuard {
    fn drop(&mut self) {
        let released_own = self.release();
        if released_own && !self.menu_synced {
            crate::desktop::post_to_main(Box::new(|cx| {
                app_menu::sync_perf_trace_items(cx, None);
            }));
        }
    }
}

// --- OS-native traces directory & atomic `latest` update ---------------------

pub fn traces_dir(cx: &App) -> PathBuf {
    let override_dir = std::env::var_os("RN_GPUI_TRACES_DIR")
        .filter(|dir| !dir.is_empty())
        .map(PathBuf::from);
    let app_name = app_name_from(cx);
    let app_id = crate::desktop::snapshot_app_id();
    traces_dir_for(override_dir, &app_name, &app_id)
}

fn app_name_from(cx: &App) -> String {
    cx.try_global::<app_menu::AppMenuGlobal>()
        .map(|menu| menu.0.app_name.clone())
        .filter(|name| !name.trim().is_empty())
        .unwrap_or_else(|| "React Native GPUI".to_string())
}

pub(crate) fn traces_dir_for(
    override_dir: Option<PathBuf>,
    app_name: &str,
    app_id: &str,
) -> PathBuf {
    if let Some(dir) = override_dir {
        return dir;
    }
    #[cfg(target_os = "macos")]
    {
        let folder = sanitize_display_dir_name(app_name, app_id);
        let base = std::env::var_os("HOME")
            .map(|home| PathBuf::from(home).join("Library/Logs"))
            .unwrap_or_else(std::env::temp_dir);
        base.join(folder).join("traces")
    }
    #[cfg(target_os = "windows")]
    {
        let folder = sanitize_slug_dir_name(app_id, app_name);
        let base = std::env::var_os("LOCALAPPDATA")
            .map(PathBuf::from)
            .unwrap_or_else(std::env::temp_dir);
        base.join(folder).join("traces")
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        let folder = sanitize_slug_dir_name(app_id, app_name);
        let base = std::env::var_os("XDG_STATE_HOME")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .or_else(|| {
                std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".local/state"))
            })
            .unwrap_or_else(std::env::temp_dir);
        base.join(folder).join("traces")
    }
}

#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn sanitize_display_dir_name(app_name: &str, fallback_id: &str) -> String {
    let clean = |raw: &str| -> String {
        let filtered: String = raw
            .trim()
            .chars()
            .filter(|c| !matches!(c, '/' | '\\' | '\0') && !c.is_control())
            .collect();
        if filtered.is_empty() || filtered == "." || filtered == ".." || filtered.contains("..") {
            String::new()
        } else {
            filtered
        }
    };
    let primary = clean(app_name);
    if !primary.is_empty() {
        return primary;
    }
    let secondary = clean(fallback_id);
    if !secondary.is_empty() {
        return secondary;
    }
    "React Native GPUI".to_string()
}

#[cfg_attr(target_os = "macos", allow(dead_code))]
fn sanitize_slug_dir_name(app_id: &str, fallback_name: &str) -> String {
    let clean = |raw: &str| -> String {
        let mapped: String = raw
            .trim()
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.') {
                    c.to_ascii_lowercase()
                } else {
                    '-'
                }
            })
            .collect();
        let trimmed = mapped.trim_matches(|c| c == '.' || c == '-');
        if trimmed.is_empty() || trimmed.contains("..") {
            String::new()
        } else {
            trimmed.to_string()
        }
    };
    let primary = clean(app_id);
    if !primary.is_empty() {
        return primary;
    }
    let secondary = clean(fallback_name);
    if !secondary.is_empty() {
        return secondary;
    }
    "react-native-gpui".to_string()
}

/// Ensures the traces folder exists and opens it in the OS file manager.
pub fn open_traces_folder(cx: &mut App) -> Result<(), String> {
    let dir = traces_dir(cx);
    fs::create_dir_all(&dir)
        .map_err(|err| format!("failed to create traces directory {}: {err}", dir.display()))?;
    cx.open_with_system(&dir);
    Ok(())
}

fn create_private_dir(path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
        fs::DirBuilder::new().mode(0o700).create(path)?;
        fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
        Ok(())
    }
    #[cfg(not(unix))]
    {
        fs::create_dir(path)
    }
}

fn write_private_file(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let mut opts = OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut file = opts.open(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
    }
    file.write_all(bytes)?;
    file.flush()
}

fn create_unique_trace_dir(root: &Path, stamp: &str) -> io::Result<(PathBuf, String)> {
    fs::create_dir_all(root)?;
    let base_name = format!("trace-{stamp}");
    let first = root.join(&base_name);
    match create_private_dir(&first) {
        Ok(()) => return Ok((first, base_name)),
        Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
        Err(err) => return Err(err),
    }
    for suffix in 1..=1000u32 {
        let candidate_name = format!("{base_name}-{suffix}");
        let candidate = root.join(&candidate_name);
        match create_private_dir(&candidate) {
            Ok(()) => return Ok((candidate, candidate_name)),
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(err) => return Err(err),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        format!(
            "could not allocate unique trace directory under {}",
            root.display()
        ),
    ))
}

pub(crate) fn update_latest_pointer(
    root: &Path,
    dir_name: &str,
    trace_dir: &Path,
) -> io::Result<()> {
    let pid = std::process::id();
    let seq = TRACE_SEQ.fetch_add(1, Ordering::Relaxed);
    #[cfg(unix)]
    {
        let _ = trace_dir;
        let tmp_link = root.join(format!(".latest.{pid}.{seq}.tmp"));
        let latest_link = root.join("latest");
        let _ = fs::remove_file(&tmp_link);
        std::os::unix::fs::symlink(dir_name, &tmp_link)?;
        if let Err(err) = fs::rename(&tmp_link, &latest_link) {
            let _ = fs::remove_file(&tmp_link);
            return Err(err);
        }
        Ok(())
    }
    #[cfg(not(unix))]
    {
        let _ = dir_name;
        let tmp_file = root.join(format!(".latest.{pid}.{seq}.tmp"));
        let latest_file = root.join("latest.txt");
        let content = format!("{}\n", trace_dir.display());
        write_atomic_file(&tmp_file, &latest_file, content.as_bytes())
    }
}

#[cfg(not(unix))]
fn write_atomic_file(tmp_path: &Path, final_path: &Path, bytes: &[u8]) -> io::Result<()> {
    let result = (|| -> io::Result<()> {
        let mut file = File::create(tmp_path)?;
        file.write_all(bytes)?;
        file.flush()?;
        drop(file);
        match fs::rename(tmp_path, final_path) {
            Ok(()) => Ok(()),
            #[cfg(windows)]
            Err(_) => {
                let _ = fs::remove_file(final_path);
                fs::rename(tmp_path, final_path)
            }
            #[cfg(not(windows))]
            Err(err) => Err(err),
        }
    })();
    if result.is_err() {
        let _ = fs::remove_file(tmp_path);
    }
    result
}

// --- Frame correlation, summary & Chrome Trace Event Format ------------------

#[cfg(feature = "perf-timing")]
pub(crate) fn correlate_frame_events(events: &[gpui::profiler::FrameEvent]) -> Vec<FrameSample> {
    let mut samples: Vec<FrameSample> = Vec::new();
    let mut pending_draw: HashMap<u64, (usize, gpui::profiler::FrameTiming)> = HashMap::new();

    for event in events {
        match *event {
            gpui::profiler::FrameEvent::Draw(timing) => {
                let window_id = timing.window_id.as_u64();
                let late = timing
                    .is_late(timing.draw_end)
                    .unwrap_or_else(|| timing.draw_duration() > timing.budget());
                let missed_refreshes = timing.missed_refreshes(timing.draw_end).unwrap_or(0);
                let index = samples.len();
                samples.push(FrameSample {
                    window_id,
                    draw_start: timing.draw_start,
                    draw_end: timing.draw_end,
                    dirty_at: timing.dirty_at,
                    signal_at: timing.signal_at,
                    refresh_interval: timing.refresh_interval,
                    invalidations: timing.invalidations,
                    request_layout: timing.phases.request_layout,
                    prepaint: timing.phases.prepaint,
                    paint: timing.phases.paint,
                    present_start: None,
                    present_end: None,
                    late,
                    missed_refreshes,
                });
                pending_draw.insert(window_id, (index, timing));
            }
            gpui::profiler::FrameEvent::Present(present) => {
                let window_id = present.window_id.as_u64();
                if let Some((index, timing)) = pending_draw.remove(&window_id) {
                    let sample = &mut samples[index];
                    sample.present_start = Some(present.present_start);
                    sample.present_end = Some(present.present_end);
                    sample.late = timing
                        .is_late(present.present_start)
                        .unwrap_or_else(|| timing.draw_duration() > timing.budget());
                    sample.missed_refreshes =
                        timing.missed_refreshes(present.present_start).unwrap_or(0);
                }
            }
        }
    }

    samples.sort_by_key(|sample| sample.draw_start);
    samples
}

#[derive(Clone, Debug)]
pub(crate) struct TraceArtifactInput {
    pub app_id: String,
    pub app_name: String,
    pub pid: u32,
    pub started_at: SystemTime,
    pub t0: Instant,
    pub duration_ms: f64,
    pub reloaded: bool,
    pub js_profile_timed_out: bool,
    pub perf_timing_enabled: bool,
    pub memory_start: MemorySnapshot,
    pub memory_end: MemorySnapshot,
    pub layout_stats: Option<LayoutStatsDelta>,
    pub frames: Vec<FrameSample>,
    pub mounts: Vec<RawMountEvent>,
    pub on_frames: Vec<RawTimingEvent>,
    pub pointer_events: Vec<RawTimingEvent>,
    pub js_profile_json: Option<String>,
    pub js_start_offset_us: u64,
}

#[derive(Clone, Debug)]
pub(crate) struct BuiltTraceArtifacts {
    pub gpui_frames_json: Value,
    pub chrome_trace_json: Value,
    pub summary_json: Value,
    pub frame_count: u64,
    pub late_frames: u64,
    pub max_draw_ms: f64,
    pub mount_batches: u64,
}

pub(crate) fn build_trace_artifacts(input: &TraceArtifactInput) -> BuiltTraceArtifacts {
    let draw_ms: Vec<f64> = input.frames.iter().map(FrameSample::draw_ms).collect();
    let request_layout_ms: Vec<f64> = input
        .frames
        .iter()
        .map(FrameSample::request_layout_ms)
        .collect();
    let prepaint_ms: Vec<f64> = input.frames.iter().map(FrameSample::prepaint_ms).collect();
    let paint_ms: Vec<f64> = input.frames.iter().map(FrameSample::paint_ms).collect();
    let present_ms: Vec<f64> = input
        .frames
        .iter()
        .filter_map(FrameSample::present_ms)
        .collect();

    let draw_pct = Percentiles::from_samples(&draw_ms);
    let request_layout_pct = Percentiles::from_samples(&request_layout_ms);
    let prepaint_pct = Percentiles::from_samples(&prepaint_ms);
    let paint_pct = Percentiles::from_samples(&paint_ms);
    let present_pct = Percentiles::from_samples(&present_ms);

    let frame_count = input.frames.len() as u64;
    let late_frames = input.frames.iter().filter(|frame| frame.late).count() as u64;
    let missed_refreshes: u64 = input
        .frames
        .iter()
        .map(|frame| frame.missed_refreshes)
        .sum();
    let starved_refreshes: u64 = input
        .frames
        .iter()
        .map(FrameSample::starved_refreshes)
        .sum();

    let on_frame_durations: Vec<f64> = input.on_frames.iter().map(|e| e.duration_ms).collect();
    let pointer_event_durations: Vec<f64> =
        input.pointer_events.iter().map(|e| e.duration_ms).collect();
    let on_frame_count = input.on_frames.len() as u64;
    let pointer_event_count = input.pointer_events.len() as u64;
    let on_frame_pct = Percentiles::from_samples(&on_frame_durations);
    let pointer_event_pct = Percentiles::from_samples(&pointer_event_durations);

    let mount_batches = input.mounts.len() as u64;
    let mount_ops_total: u64 = input.mounts.iter().map(|m| m.ops as u64).sum();
    let mount_apply_max_ms = round3(
        input
            .mounts
            .iter()
            .map(|m| m.apply_ms)
            .filter(|v| v.is_finite())
            .fold(0.0_f64, f64::max),
    );

    let mut summary = json!({
        "frameCount": frame_count,
        "lateFrames": late_frames,
        "missedRefreshes": missed_refreshes,
        "starvedRefreshes": starved_refreshes,
        "drawMs": draw_pct.to_json(),
        "requestLayoutMs": request_layout_pct.to_json(),
        "prepaintMs": prepaint_pct.to_json(),
        "paintMs": paint_pct.to_json(),
        "presentMs": present_pct.to_json(),
        "onFrameCount": on_frame_count,
        "onFrameMs": on_frame_pct.to_json(),
        "pointerEventCount": pointer_event_count,
        "pointerEventMs": pointer_event_pct.to_json(),
        "mountBatches": mount_batches,
        "mountOpsTotal": mount_ops_total,
        "mountApplyMaxMs": mount_apply_max_ms,
    });
    if let Some(layout_stats) = &input.layout_stats {
        summary["layoutStats"] = layout_stats.to_json();
    } else {
        summary["layoutStats"] = Value::Null;
    }

    let mut slow_indices: Vec<usize> = (0..input.frames.len()).collect();
    slow_indices.sort_by(|&a, &b| {
        input.frames[b]
            .total_ms()
            .total_cmp(&input.frames[a].total_ms())
            .then_with(|| input.frames[a].draw_start.cmp(&input.frames[b].draw_start))
    });
    let slow_frames: Vec<Value> = slow_indices
        .into_iter()
        .take(SLOW_FRAMES_LIMIT)
        .map(|idx| input.frames[idx].to_json(input.t0))
        .collect();

    let frames_json: Vec<Value> = input
        .frames
        .iter()
        .map(|frame| frame.to_json(input.t0))
        .collect();

    let mut sorted_mounts = input.mounts.clone();
    sorted_mounts.sort_by_key(|m| m.started);
    let mounts_json: Vec<Value> = sorted_mounts
        .iter()
        .map(|mount| {
            json!({
                "tMs": round3(duration_ms(mount.started.saturating_duration_since(input.t0))),
                "surfaceId": mount.surface_id,
                "ops": mount.ops,
                "applyMs": round3(mount.apply_ms),
            })
        })
        .collect();

    let mut sorted_on_frames = input.on_frames.clone();
    sorted_on_frames.sort_by_key(|e| e.started);
    let on_frames_json: Vec<Value> = sorted_on_frames
        .iter()
        .map(|event| {
            json!({
                "tMs": round3(duration_ms(event.started.saturating_duration_since(input.t0))),
                "durationMs": round3(event.duration_ms),
            })
        })
        .collect();

    let mut sorted_pointer_events = input.pointer_events.clone();
    sorted_pointer_events.sort_by_key(|e| e.started);
    let pointer_events_json: Vec<Value> = sorted_pointer_events
        .iter()
        .map(|event| {
            json!({
                "tMs": round3(duration_ms(event.started.saturating_duration_since(input.t0))),
                "durationMs": round3(event.duration_ms),
            })
        })
        .collect();

    let started_at_rfc3339 = format_rfc3339_utc(input.started_at);
    let gpui_frames_json = json!({
        "schemaVersion": 1,
        "app": {
            "id": input.app_id,
            "name": input.app_name,
            "pid": input.pid,
            "os": std::env::consts::OS,
            "arch": std::env::consts::ARCH,
        },
        "startedAt": started_at_rfc3339,
        "durationMs": round3(input.duration_ms),
        "reloaded": input.reloaded,
        "jsProfileTimedOut": input.js_profile_timed_out,
        "perfTimingEnabled": input.perf_timing_enabled,
        "memory": {
            "rssBytesStart": input.memory_start.rss_bytes,
            "rssBytesEnd": input.memory_end.rss_bytes,
            "jsHeapBytesStart": input.memory_start.js_heap_bytes,
            "jsHeapBytesEnd": input.memory_end.js_heap_bytes,
            "mountedViewsStart": input.memory_start.mounted_views,
            "mountedViewsEnd": input.memory_end.mounted_views,
        },
        "summary": summary,
        "slowFrames": slow_frames,
        "frames": frames_json,
        "mounts": mounts_json,
        "onFrames": on_frames_json,
        "pointerEvents": pointer_events_json,
    });

    let chrome_trace_json = build_chrome_trace_json(
        input,
        &sorted_mounts,
        &sorted_on_frames,
        &sorted_pointer_events,
        &started_at_rfc3339,
    );

    BuiltTraceArtifacts {
        gpui_frames_json,
        chrome_trace_json,
        summary_json: summary,
        frame_count,
        late_frames,
        max_draw_ms: draw_pct.max,
        mount_batches,
    }
}

fn build_chrome_trace_json(
    input: &TraceArtifactInput,
    sorted_mounts: &[RawMountEvent],
    sorted_on_frames: &[RawTimingEvent],
    sorted_pointer_events: &[RawTimingEvent],
    started_at_rfc3339: &str,
) -> Value {
    let pid = input.pid;
    let main_tid = 1u32;
    let js_tid = 2u32;
    let mut events: Vec<Value> = Vec::with_capacity(
        3 + input.frames.len() * 5
            + sorted_mounts.len()
            + sorted_on_frames.len()
            + sorted_pointer_events.len()
            + 2,
    );

    events.push(json!({
        "name": "process_name",
        "ph": "M",
        "pid": pid,
        "tid": 0,
        "args": { "name": input.app_name },
    }));
    events.push(json!({
        "name": "thread_name",
        "ph": "M",
        "pid": pid,
        "tid": main_tid,
        "args": { "name": "GPUI Main Thread" },
    }));
    events.push(json!({
        "name": "thread_name",
        "ph": "M",
        "pid": pid,
        "tid": js_tid,
        "args": { "name": "V8 JS Thread" },
    }));

    for frame in &input.frames {
        let draw_start_us = duration_us(frame.draw_start.saturating_duration_since(input.t0));
        let draw_dur_us = duration_us(frame.draw_end.saturating_duration_since(frame.draw_start));
        events.push(json!({
            "name": "FrameDraw",
            "cat": "gpui.frame",
            "ph": "X",
            "pid": pid,
            "tid": main_tid,
            "ts": draw_start_us,
            "dur": draw_dur_us,
            "args": {
                "windowId": frame.window_id,
                "invalidations": frame.invalidations,
                "late": frame.late,
                "missedRefreshes": frame.missed_refreshes,
                "starvedRefreshes": frame.starved_refreshes(),
            },
        }));

        let layout_us = duration_us(frame.request_layout);
        let prepaint_us = duration_us(frame.prepaint);
        let paint_us = duration_us(frame.paint);
        let mut cursor = draw_start_us;
        for (name, dur) in [
            ("request_layout", layout_us),
            ("prepaint", prepaint_us),
            ("paint", paint_us),
        ] {
            if dur > 0 {
                events.push(json!({
                    "name": name,
                    "cat": "gpui.phase",
                    "ph": "X",
                    "pid": pid,
                    "tid": main_tid,
                    "ts": cursor,
                    "dur": dur,
                    "args": { "windowId": frame.window_id },
                }));
                cursor = cursor.saturating_add(dur);
            }
        }

        if let (Some(p_start), Some(p_end)) = (frame.present_start, frame.present_end) {
            let present_start_us = duration_us(p_start.saturating_duration_since(input.t0));
            let present_dur_us = duration_us(p_end.saturating_duration_since(p_start));
            events.push(json!({
                "name": "Present",
                "cat": "gpui.present",
                "ph": "X",
                "pid": pid,
                "tid": main_tid,
                "ts": present_start_us,
                "dur": present_dur_us,
                "args": { "windowId": frame.window_id },
            }));
        }
    }

    for mount in sorted_mounts {
        let mount_start_us = duration_us(mount.started.saturating_duration_since(input.t0));
        let mount_dur_us = (mount.apply_ms.max(0.0) * 1_000.0).round() as u64;
        events.push(json!({
            "name": format!("MountBatch ({} ops)", mount.ops),
            "cat": "rn.mount",
            "ph": "X",
            "pid": pid,
            "tid": main_tid,
            "ts": mount_start_us,
            "dur": mount_dur_us,
            "args": {
                "surfaceId": mount.surface_id,
                "ops": mount.ops,
            },
        }));
    }

    for on_frame in sorted_on_frames {
        let start_us = duration_us(on_frame.started.saturating_duration_since(input.t0));
        let dur_us = (on_frame.duration_ms.max(0.0) * 1_000.0).round() as u64;
        events.push(json!({
            "name": "HostOnFrame",
            "cat": "rn.frame",
            "ph": "X",
            "pid": pid,
            "tid": main_tid,
            "ts": start_us,
            "dur": dur_us,
        }));
    }

    for pointer in sorted_pointer_events {
        let start_us = duration_us(pointer.started.saturating_duration_since(input.t0));
        let dur_us = (pointer.duration_ms.max(0.0) * 1_000.0).round() as u64;
        events.push(json!({
            "name": "HostPointerEvent",
            "cat": "rn.pointer",
            "ph": "X",
            "pid": pid,
            "tid": main_tid,
            "ts": start_us,
            "dur": dur_us,
        }));
    }

    if let Some(raw_profile) = input.js_profile_json.as_deref() {
        if let Ok(parsed) = serde_json::from_str::<Value>(raw_profile) {
            if let Some(obj) = parsed.as_object() {
                if let (Some(nodes), Some(samples), Some(time_deltas)) =
                    (obj.get("nodes"), obj.get("samples"), obj.get("timeDeltas"))
                {
                    events.push(json!({
                        "name": "Profile",
                        "cat": "disabled-by-default-v8.cpu_profiler",
                        "ph": "P",
                        "id": "0x1",
                        "pid": pid,
                        "tid": js_tid,
                        "ts": input.js_start_offset_us,
                        "args": {
                            "data": {
                                "startTime": input.js_start_offset_us,
                            }
                        }
                    }));
                    events.push(json!({
                        "name": "ProfileChunk",
                        "cat": "disabled-by-default-v8.cpu_profiler",
                        "ph": "P",
                        "id": "0x1",
                        "pid": pid,
                        "tid": js_tid,
                        "ts": input.js_start_offset_us,
                        "args": {
                            "data": {
                                "cpuProfile": {
                                    "nodes": nodes,
                                    "samples": samples,
                                },
                                "timeDeltas": time_deltas,
                            }
                        }
                    }));
                }
            }
        }
    }

    json!({
        "traceEvents": events,
        "displayTimeUnit": "ms",
        "metadata": {
            "appId": input.app_id,
            "appName": input.app_name,
            "startedAt": started_at_rfc3339,
            "durationMs": round3(input.duration_ms),
            "reloaded": input.reloaded,
            "jsProfileTimedOut": input.js_profile_timed_out,
        }
    })
}

fn write_trace_bundle(
    traces_root: &Path,
    input: &TraceArtifactInput,
) -> Result<(PerfTraceResult, Value, u64), String> {
    let built = build_trace_artifacts(input);
    let stamp = format_dir_stamp_utc(input.started_at);
    let (trace_dir, dir_name) = create_unique_trace_dir(traces_root, &stamp).map_err(|err| {
        format!(
            "failed to create trace directory under {}: {err}",
            traces_root.display()
        )
    })?;

    let native_frames_path = trace_dir.join("gpui-frames.json");
    let frames_bytes = serde_json::to_vec_pretty(&built.gpui_frames_json)
        .map_err(|err| format!("failed to serialize gpui-frames.json: {err}"))?;
    write_private_file(&native_frames_path, &frames_bytes)
        .map_err(|err| format!("failed to write {}: {err}", native_frames_path.display()))?;

    let js_profile_path = if let Some(js_json) = input.js_profile_json.as_deref() {
        let path = trace_dir.join("js.cpuprofile");
        write_private_file(&path, js_json.as_bytes())
            .map_err(|err| format!("failed to write {}: {err}", path.display()))?;
        Some(path.to_string_lossy().into_owned())
    } else {
        None
    };

    let chrome_trace_path = trace_dir.join("trace.json");
    let trace_bytes = serde_json::to_vec(&built.chrome_trace_json)
        .map_err(|err| format!("failed to serialize trace.json: {err}"))?;
    write_private_file(&chrome_trace_path, &trace_bytes)
        .map_err(|err| format!("failed to write {}: {err}", chrome_trace_path.display()))?;

    if let Err(err) = update_latest_pointer(traces_root, &dir_name, &trace_dir) {
        log::warn!(
            "[desktop][perf-trace] failed to update latest pointer in {}: {err}",
            traces_root.display()
        );
    }

    let result = PerfTraceResult {
        dir: trace_dir.to_string_lossy().into_owned(),
        js_profile_path,
        native_frames_path: native_frames_path.to_string_lossy().into_owned(),
        chrome_trace_path: chrome_trace_path.to_string_lossy().into_owned(),
        duration_ms: round3(input.duration_ms),
        frame_count: built.frame_count,
        late_frames: built.late_frames,
        max_draw_ms: built.max_draw_ms,
        reloaded: input.reloaded,
    };

    let event_payload = json!({
        "dir": result.dir,
        "jsProfilePath": result.js_profile_path,
        "nativeFramesPath": result.native_frames_path,
        "chromeTracePath": result.chrome_trace_path,
        "durationMs": result.duration_ms,
        "frameCount": result.frame_count,
        "lateFrames": result.late_frames,
        "maxDrawMs": result.max_draw_ms,
        "reloaded": result.reloaded,
        "summary": built.summary_json,
        "files": {
            "nativeFrames": result.native_frames_path,
            "jsProfile": result.js_profile_path,
            "chromeTrace": result.chrome_trace_path,
        }
    });

    Ok((result, event_payload, built.mount_batches))
}

// --- Live capture orchestration ----------------------------------------------

#[derive(Clone)]
pub(crate) struct CaptureOptions {
    pub duration: Duration,
    pub stop_timeout: Duration,
    pub show_alert: bool,
    pub traces_dir_override: Option<PathBuf>,
}

impl CaptureOptions {
    pub fn for_menu() -> Self {
        Self {
            duration: Duration::from_millis(DEFAULT_DURATION_MS),
            stop_timeout: DEFAULT_STOP_TIMEOUT,
            show_alert: true,
            traces_dir_override: None,
        }
    }

    pub fn for_api(duration_ms: u64) -> Self {
        Self {
            duration: Duration::from_millis(duration_ms),
            stop_timeout: DEFAULT_STOP_TIMEOUT,
            show_alert: false,
            traces_dir_override: None,
        }
    }
}

/// Starts a 5-second trace from the native `Help → Developer` menu.
/// Works even while the JS thread is frozen.
pub fn capture_from_menu(cx: &mut App) {
    if let Err(error) = start_capture_with_backend(
        cx,
        CaptureOptions::for_menu(),
        Arc::new(CxxCpuProfilerBackend),
        None,
    ) {
        log::info!("[desktop][perf-trace] menu capture skipped: {error}");
    }
}

/// Starts a trace for the `DevTools.capturePerfTrace` TurboModule and sends the
/// result on `on_done` when complete.
pub fn capture_for_api(
    cx: &mut App,
    duration_ms: u64,
    on_done: oneshot::Sender<Result<PerfTraceResult, String>>,
) {
    if let Err(error) = start_capture_with_backend(
        cx,
        CaptureOptions::for_api(duration_ms),
        Arc::new(CxxCpuProfilerBackend),
        Some(on_done),
    ) {
        // Error was returned before taking ownership of `on_done`? We pass it
        // inside, so handle via return only when not sent.
        log::warn!("[desktop][perf-trace] API capture could not start: {error}");
    }
}

pub(crate) fn start_capture_with_backend(
    cx: &mut App,
    options: CaptureOptions,
    backend: Arc<dyn CpuProfilerBackend>,
    on_done: Option<oneshot::Sender<Result<PerfTraceResult, String>>>,
) -> Result<(), String> {
    if options.duration.is_zero()
        || options.duration.as_millis() > u128::from(MAX_DURATION_MS)
        || Instant::now().checked_add(options.duration).is_none()
    {
        let err = format!("durationMs must be a positive finite number up to {MAX_DURATION_MS} ms");
        if let Some(tx) = on_done {
            let _ = tx.send(Err(err.clone()));
        }
        return Err(err);
    }

    let capture_gen = TRACE_SEQ.fetch_add(1, Ordering::Relaxed);
    if ACTIVE_CAPTURE_GEN
        .compare_exchange(0, capture_gen, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        let err = "a performance trace capture is already in progress".to_string();
        if let Some(tx) = on_done {
            let _ = tx.send(Err(err.clone()));
        }
        return Err(err);
    }

    let requested_duration_ms = options.duration.as_millis().min(u128::from(u64::MAX)) as u64;
    ACTIVE_CAPTURE_DURATION_MS.store(requested_duration_ms, Ordering::Release);

    let mut guard = CaptureCleanupGuard::new(capture_gen);
    RELOADED_DURING_CAPTURE.store(false, Ordering::Release);
    install_cpu_profiler_handler();

    let profiler_title = format!("rn-gpui-trace-{capture_gen}");
    let app_name = app_name_from(cx);
    let app_id = crate::desktop::snapshot_app_id();
    let traces_root = options
        .traces_dir_override
        .clone()
        .unwrap_or_else(|| traces_dir(cx));
    let memory_start = capture_memory_snapshot(cx);

    #[cfg(feature = "perf-timing")]
    let start_layout_stats = snapshot_window_layout_stats(cx);

    clear_active_event_buffers();
    TRACE_EVENTS_ACTIVE.store(true, Ordering::Release);

    #[cfg(feature = "perf-timing")]
    let mut frame_collector = {
        gpui::profiler::set_trace_enabled(true);
        gpui::profiler::FrameTimingCollector::new()
    };

    let t0 = Instant::now();
    let started_at = SystemTime::now();
    let js_profiler_started =
        backend.is_supported() && backend.start(&profiler_title, CPU_PROFILER_SAMPLING_INTERVAL_US);
    let js_start_offset_us = duration_us(t0.elapsed());

    app_menu::sync_perf_trace_items(cx, Some(requested_duration_ms));

    let duration = options.duration;
    let stop_timeout = options.stop_timeout;
    let show_alert = options.show_alert;

    cx.spawn(async move |cx| {
        cx.background_executor().timer(duration).await;

        if is_capture_cancelled(capture_gen) {
            guard.mark_menu_restored();
            guard.release();
            if let Some(tx) = on_done {
                let _ = tx.send(Err("performance trace capture was cancelled".to_string()));
            }
            return;
        }

        // Kick off JS profiler stop right at the end of the capture window so
        // V8 serializes in parallel while we snapshot native GPUI frames and
        // immediately disable native tracing (so a frozen-JS stop timeout never
        // inflates the native capture duration or keeps tracing enabled).
        let pending_js_stop = if js_profiler_started {
            let (request_id, rx) = register_profiler_stop_waiter();
            backend.stop(request_id, &profiler_title);
            Some((request_id, rx))
        } else {
            None
        };

        let mut artifact_input = cx.update(|cx| {
            #[cfg(feature = "perf-timing")]
            let raw_frames = {
                let events = frame_collector.collect_unseen();
                gpui::profiler::set_trace_enabled(false);
                events
            };

            TRACE_EVENTS_ACTIVE.store(false, Ordering::Release);
            let mounts = drain_buffer(&ACTIVE_MOUNTS);
            let on_frames = drain_buffer(&ACTIVE_ON_FRAMES);
            let pointer_events = drain_buffer(&ACTIVE_POINTER_EVENTS);

            let duration_ms = duration_ms(t0.elapsed());
            let memory_end = capture_memory_snapshot(cx);

            #[cfg(feature = "perf-timing")]
            let layout_stats = Some(diff_window_layout_stats(cx, &start_layout_stats));
            #[cfg(not(feature = "perf-timing"))]
            let layout_stats: Option<LayoutStatsDelta> = None;

            #[cfg(feature = "perf-timing")]
            let frames = correlate_frame_events(&raw_frames);
            #[cfg(not(feature = "perf-timing"))]
            let frames: Vec<FrameSample> = Vec::new();

            TraceArtifactInput {
                app_id,
                app_name,
                pid: std::process::id(),
                started_at,
                t0,
                duration_ms,
                reloaded: RELOADED_DURING_CAPTURE.load(Ordering::Acquire),
                js_profile_timed_out: false,
                perf_timing_enabled: cfg!(feature = "perf-timing"),
                memory_start,
                memory_end,
                layout_stats,
                frames,
                mounts,
                on_frames,
                pointer_events,
                js_profile_json: None,
                js_start_offset_us,
            }
        });

        if let Some((request_id, rx)) = pending_js_stop {
            let timeout = cx.background_executor().timer(stop_timeout);
            futures::pin_mut!(rx);
            futures::pin_mut!(timeout);
            match future::select(rx, timeout).await {
                Either::Left((Ok(json), _)) => {
                    if !json.trim().is_empty() {
                        artifact_input.js_profile_json = Some(json);
                    }
                }
                Either::Left((Err(_), _)) => {
                    // Sender was dropped by `shutdown()`; abort cleanly without
                    // writing a partial trace or displaying an alert.
                    guard.mark_menu_restored();
                    guard.release();
                    if let Some(tx) = on_done {
                        let _ = tx.send(Err("performance trace capture was cancelled".to_string()));
                    }
                    return;
                }
                Either::Right((_, _)) => {
                    cancel_profiler_stop_waiter(request_id);
                    artifact_input.js_profile_timed_out = true;
                    log::warn!(
                        "[desktop][perf-trace] JS CPU profiler stop timed out after {} ms; saving native frames",
                        stop_timeout.as_millis()
                    );
                }
            }
        }

        if is_capture_cancelled(capture_gen) {
            guard.mark_menu_restored();
            guard.release();
            if let Some(tx) = on_done {
                let _ = tx.send(Err("performance trace capture was cancelled".to_string()));
            }
            return;
        }

        // Capture any reload signal observed before writing.
        artifact_input.reloaded = RELOADED_DURING_CAPTURE.load(Ordering::Acquire);

        let write_result = cx
            .background_executor()
            .spawn(async move { write_trace_bundle(&traces_root, &artifact_input) })
            .await;

        if is_capture_cancelled(capture_gen) {
            guard.mark_menu_restored();
            guard.release();
            if let Some(tx) = on_done {
                let _ = tx.send(Err("performance trace capture was cancelled".to_string()));
            }
            return;
        }

        // Release capture lock before invoking completion callbacks/menu sync
        // so callers can immediately start another trace after resolving.
        guard.mark_menu_restored();
        let released = guard.release();

        let _ = cx.update(|cx| {
            if released {
                app_menu::sync_perf_trace_items(cx, None);
            }
            match write_result {
                Ok((result, event_payload, mount_batches)) => {
                    log::info!(
                        "[desktop][perf-trace] saved trace to {} ({} frames, {} late, max draw {:.2} ms, {} mounts, reloaded={})",
                        result.dir,
                        result.frame_count,
                        result.late_frames,
                        result.max_draw_ms,
                        mount_batches,
                        result.reloaded,
                    );
                    if let Some(store) = store_from(cx) {
                        store.read(cx).host.emit_device_event_json(
                            "gpuiDesktop:traceCaptured",
                            &event_payload.to_string(),
                        );
                    }
                    if show_alert {
                        present_completion_alert(cx, &result, mount_batches);
                    }
                    if let Some(tx) = on_done {
                        let _ = tx.send(Ok(result));
                    }
                }
                Err(error) => {
                    log::error!("[desktop][perf-trace] failed to write trace: {error}");
                    if show_alert {
                        present_error_alert(cx, &error);
                    }
                    if let Some(tx) = on_done {
                        let _ = tx.send(Err(error));
                    }
                }
            }
        });
    })
    .detach();

    Ok(())
}

fn capture_memory_snapshot(cx: &App) -> MemorySnapshot {
    let rss_bytes = perf_monitor::resident_memory_bytes();
    let (mounted_views, js_heap_bytes) = store_from(cx)
        .map(|store| {
            let store = store.read(cx);
            (store.tree.borrow().nodes.len(), store.host.js_heap_bytes())
        })
        .unwrap_or((0, 0));
    MemorySnapshot {
        rss_bytes,
        js_heap_bytes,
        mounted_views,
    }
}

#[cfg(feature = "perf-timing")]
fn snapshot_window_layout_stats(cx: &mut App) -> HashMap<WindowId, gpui::LayoutStats> {
    let mut map = HashMap::new();
    for handle in cx.windows() {
        let id = handle.window_id();
        if let Ok(stats) = handle.update(cx, |_root, window, _cx| window.layout_stats()) {
            map.insert(id, stats);
        }
    }
    map
}

#[cfg(feature = "perf-timing")]
fn diff_window_layout_stats(
    cx: &mut App,
    start: &HashMap<WindowId, gpui::LayoutStats>,
) -> LayoutStatsDelta {
    let mut total = LayoutStatsDelta::default();
    let zero = gpui::LayoutStats::default();
    for handle in cx.windows() {
        let id = handle.window_id();
        if let Ok(end_stats) = handle.update(cx, |_root, window, _cx| window.layout_stats()) {
            let baseline = start.get(&id).unwrap_or(&zero);
            let delta = LayoutStatsDelta::diff(baseline, &end_stats);
            total.add_assign(&delta);
        }
    }
    total
}

fn present_completion_alert(cx: &mut App, result: &PerfTraceResult, mount_batches: u64) {
    // Only show a modal alert when a real host window/store is running (keeps
    // headless unit tests non-interactive).
    if store_from(cx).is_none() {
        return;
    }

    let mut summary_line = format!(
        "{} frames ({} late, max draw {:.1} ms) · {} mounts",
        result.frame_count, result.late_frames, result.max_draw_ms, mount_batches
    );
    if result.reloaded {
        summary_line.push_str(" · JS reloaded during capture");
    } else if result.js_profile_path.is_none() {
        summary_line.push_str(" · JS CPU profile unavailable");
    }
    let message = format!("{summary_line}\n\n{}", result.dir);

    #[cfg(target_os = "macos")]
    let reveal_label = "Reveal in Finder";
    #[cfg(not(target_os = "macos"))]
    let reveal_label = "Open Folder";

    let request = crate::builtins::alert::Request {
        title: "Performance Trace Saved".to_string(),
        message: Some(message),
        buttons: vec![
            ("0".to_string(), reveal_label.to_string()),
            ("1".to_string(), "Copy Path".to_string()),
            ("2".to_string(), "Done".to_string()),
        ],
        cancel: Some(2),
        destructive: None,
        preferred: Some(0),
        cancelable: true,
        input: crate::builtins::alert::Input::None,
        default_value: String::new(),
        dark: None,
    };

    let dir_for_action = result.dir.clone();
    crate::builtins::alert::present_native(
        cx,
        request,
        Box::new(move |outcome| {
            let crate::builtins::alert::Outcome::Button { position, .. } = outcome else {
                return;
            };
            match position {
                0 => {
                    let path = PathBuf::from(dir_for_action);
                    crate::desktop::post_to_main(Box::new(move |cx| {
                        #[cfg(any(target_os = "macos", target_os = "windows"))]
                        cx.reveal_path(&path);
                        #[cfg(not(any(target_os = "macos", target_os = "windows")))]
                        cx.open_with_system(&path);
                    }));
                }
                1 => {
                    let text = dir_for_action;
                    crate::desktop::post_to_main(Box::new(move |cx| {
                        cx.write_to_clipboard(gpui::ClipboardItem::new_string(text));
                    }));
                }
                _ => {}
            }
        }),
    );
}

fn present_error_alert(cx: &mut App, error: &str) {
    if store_from(cx).is_none() {
        return;
    }
    let request = crate::builtins::alert::Request {
        title: "Performance Trace Failed".to_string(),
        message: Some(error.to_string()),
        buttons: vec![("0".to_string(), "OK".to_string())],
        cancel: Some(0),
        destructive: None,
        preferred: Some(0),
        cancelable: true,
        input: crate::builtins::alert::Input::None,
        default_value: String::new(),
        dark: None,
    };
    crate::builtins::alert::present_native(cx, request, Box::new(|_| {}));
}

// --- Formatting & numeric utilities -----------------------------------------

fn duration_ms(duration: Duration) -> f64 {
    duration.as_secs_f64() * 1_000.0
}

fn duration_us(duration: Duration) -> u64 {
    u64::try_from(duration.as_micros()).unwrap_or(u64::MAX)
}

fn round3(value: f64) -> f64 {
    if !value.is_finite() {
        return 0.0;
    }
    (value * 1_000.0).round() / 1_000.0
}

fn utc_components(time: SystemTime) -> (i64, u64, u64, u64, u64, u64, u32) {
    let since_epoch = time.duration_since(UNIX_EPOCH).unwrap_or_default();
    let secs = since_epoch.as_secs();
    let millis = since_epoch.subsec_millis();
    let days = (secs / 86_400) as i64;
    let rem = secs % 86_400;
    let hour = rem / 3_600;
    let minute = (rem % 3_600) / 60;
    let second = rem % 60;

    // Howard Hinnant's civil-from-days algorithm (exact UTC Gregorian date).
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + i64::from(month <= 2);

    (year, month, day, hour, minute, second, millis)
}

fn format_rfc3339_utc(time: SystemTime) -> String {
    let (year, month, day, hour, minute, second, millis) = utc_components(time);
    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}.{millis:03}Z")
}

fn format_dir_stamp_utc(time: SystemTime) -> String {
    let (year, month, day, hour, minute, second, _) = utc_components(time);
    format!("{year:04}{month:02}{day:02}-{hour:02}{minute:02}{second:02}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::AppContext as _;
    use std::sync::Mutex as StdMutex;

    /// Serializes tests that touch process-wide capture state (`CAPTURING`).
    static CAPTURE_TEST_LOCK: StdMutex<()> = StdMutex::new(());

    #[derive(Clone)]
    enum FakeStopBehavior {
        Immediate(String),
        Hang,
    }

    struct FakeCpuProfiler {
        supported: bool,
        behavior: FakeStopBehavior,
        started_titles: Mutex<Vec<(String, i32)>>,
        stopped_titles: Mutex<Vec<String>>,
    }

    impl FakeCpuProfiler {
        fn new(behavior: FakeStopBehavior) -> Arc<Self> {
            Arc::new(Self {
                supported: true,
                behavior,
                started_titles: Mutex::new(Vec::new()),
                stopped_titles: Mutex::new(Vec::new()),
            })
        }
    }

    impl CpuProfilerBackend for FakeCpuProfiler {
        fn is_supported(&self) -> bool {
            self.supported
        }

        fn start(&self, title: &str, sampling_interval_us: i32) -> bool {
            if !self.supported {
                return false;
            }
            self.started_titles
                .lock()
                .unwrap()
                .push((title.to_string(), sampling_interval_us));
            true
        }

        fn stop(&self, request_id: u64, title: &str) {
            self.stopped_titles.lock().unwrap().push(title.to_string());
            match &self.behavior {
                FakeStopBehavior::Immediate(payload) => {
                    deliver_cpu_profiler_done(request_id, payload.clone());
                }
                FakeStopBehavior::Hang => {
                    // Simulate a completely wedged JS thread that never responds.
                }
            }
        }
    }

    fn sample_cpu_profile_json() -> String {
        json!({
            "nodes": [
                {
                    "id": 1,
                    "callFrame": {
                        "functionName": "(root)",
                        "scriptId": "0",
                        "url": "",
                        "lineNumber": -1,
                        "columnNumber": -1
                    },
                    "hitCount": 0,
                    "children": [2]
                },
                {
                    "id": 2,
                    "callFrame": {
                        "functionName": "renderTimeline",
                        "scriptId": "7",
                        "url": "paseo.bundle",
                        "lineNumber": 42,
                        "columnNumber": 10
                    },
                    "hitCount": 3,
                }
            ],
            "startTime": 100000,
            "endTime": 100300,
            "samples": [2, 2, 2],
            "timeDeltas": [100, 100, 100]
        })
        .to_string()
    }

    fn temp_traces_root(tag: &str) -> PathBuf {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        std::env::temp_dir().join(format!("rn-gpui-perf-trace-test-{tag}-{unique}"))
    }

    #[test]
    fn percentiles_compute_exact_nearest_rank_and_handle_empty() {
        assert_eq!(Percentiles::from_samples(&[]), Percentiles::default());

        let values: Vec<f64> = (1..=100).map(|n| n as f64).collect();
        let pct = Percentiles::from_samples(&values);
        assert_eq!(pct.p50, 50.0);
        assert_eq!(pct.p95, 95.0);
        assert_eq!(pct.p99, 99.0);
        assert_eq!(pct.max, 100.0);
    }

    #[cfg(feature = "perf-timing")]
    #[test]
    fn layout_stats_delta_subtracts_and_sums_cleanly() {
        let start = gpui::LayoutStats {
            frames: 10,
            nodes_created: 50,
            nodes_reused: 200,
            style_writes: 30,
            lines_shaped: 12,
            layer_frames_composited: 4,
            layer_frames_repainted: 1,
            tiles_dirtied: 2,
            ..Default::default()
        };
        let end = gpui::LayoutStats {
            frames: 25,
            nodes_created: 65,
            nodes_reused: 500,
            style_writes: 44,
            lines_shaped: 19,
            layer_frames_composited: 14,
            layer_frames_repainted: 3,
            tiles_dirtied: 7,
            ..Default::default()
        };
        let mut delta = LayoutStatsDelta::diff(&start, &end);
        assert_eq!(delta.frames, 15);
        assert_eq!(delta.nodes_created, 15);
        assert_eq!(delta.nodes_reused, 300);
        assert_eq!(delta.style_writes, 14);
        assert_eq!(delta.lines_shaped, 7);
        assert_eq!(delta.layer_frames_composited, 10);
        assert_eq!(delta.layer_frames_repainted, 2);
        assert_eq!(delta.tiles_dirtied, 5);
        assert_eq!(delta.measure_ms, None);
        assert_eq!(delta.compute_layout_ms, None);
        assert_eq!(delta.shape_ms, None);
        let serialized = delta.to_json();
        assert!(serialized["measureMs"].is_null());
        assert!(serialized["computeLayoutMs"].is_null());
        assert!(serialized["shapeMs"].is_null());

        delta.add_assign(&LayoutStatsDelta {
            frames: 5,
            nodes_reused: 100,
            tiles_dirtied: 3,
            shape_ms: Some(1.25),
            ..Default::default()
        });
        assert_eq!(delta.frames, 20);
        assert_eq!(delta.nodes_reused, 400);
        assert_eq!(delta.tiles_dirtied, 8);
        assert_eq!(delta.shape_ms, Some(1.25));
        assert_eq!(delta.measure_ms, None);
    }

    #[test]
    fn chrome_trace_and_summary_include_phases_mounts_and_js_profile() {
        let t0 = Instant::now();
        let frames = vec![
            FrameSample {
                window_id: 1,
                draw_start: t0 + Duration::from_millis(10),
                draw_end: t0 + Duration::from_millis(15),
                dirty_at: Some(t0 + Duration::from_millis(8)),
                signal_at: Some(t0 + Duration::from_millis(9)),
                refresh_interval: Some(Duration::from_micros(8_333)),
                invalidations: 2,
                request_layout: Duration::from_millis(1),
                prepaint: Duration::from_millis(2),
                paint: Duration::from_millis(2),
                present_start: Some(t0 + Duration::from_millis(15)),
                present_end: Some(t0 + Duration::from_millis(16)),
                late: false,
                missed_refreshes: 0,
            },
            FrameSample {
                window_id: 1,
                draw_start: t0 + Duration::from_millis(30),
                draw_end: t0 + Duration::from_millis(52),
                dirty_at: Some(t0 + Duration::from_millis(28)),
                signal_at: Some(t0 + Duration::from_millis(29)),
                refresh_interval: Some(Duration::from_micros(8_333)),
                invalidations: 5,
                request_layout: Duration::from_millis(4),
                prepaint: Duration::from_millis(12),
                paint: Duration::from_millis(6),
                present_start: Some(t0 + Duration::from_millis(52)),
                present_end: Some(t0 + Duration::from_millis(55)),
                late: true,
                missed_refreshes: 2,
            },
        ];
        let mounts = vec![RawMountEvent {
            started: t0 + Duration::from_millis(25),
            surface_id: 1,
            ops: 42,
            apply_ms: 3.25,
        }];
        let input = TraceArtifactInput {
            app_id: "sh.paseo.gpui".to_string(),
            app_name: "Paseo GPUI".to_string(),
            pid: 999,
            started_at: UNIX_EPOCH + Duration::from_secs(1_767_109_500),
            t0,
            duration_ms: 100.0,
            reloaded: false,
            js_profile_timed_out: false,
            perf_timing_enabled: true,
            memory_start: MemorySnapshot {
                rss_bytes: 100,
                js_heap_bytes: 50,
                mounted_views: 10,
            },
            memory_end: MemorySnapshot {
                rss_bytes: 120,
                js_heap_bytes: 60,
                mounted_views: 12,
            },
            layout_stats: Some(LayoutStatsDelta {
                frames: 2,
                nodes_reused: 99,
                ..Default::default()
            }),
            frames,
            mounts,
            on_frames: Vec::new(),
            pointer_events: Vec::new(),
            js_profile_json: Some(sample_cpu_profile_json()),
            js_start_offset_us: 250,
        };

        let built = build_trace_artifacts(&input);
        assert_eq!(built.frame_count, 2);
        assert_eq!(built.late_frames, 1);
        assert_eq!(built.max_draw_ms, 22.0);
        assert_eq!(built.gpui_frames_json["summary"]["missedRefreshes"], 2);
        // Both frames signaled 1 ms after dirty_at; slow draw on frame 1 is
        // counted in missedRefreshes, not starvedRefreshes.
        assert_eq!(built.gpui_frames_json["summary"]["starvedRefreshes"], 0);
        assert_eq!(built.gpui_frames_json["frames"][0]["starvedRefreshes"], 0);
        assert_eq!(built.gpui_frames_json["frames"][1]["starvedRefreshes"], 0);
        assert_eq!(built.gpui_frames_json["summary"]["mountBatches"], 1);
        assert_eq!(built.gpui_frames_json["summary"]["mountOpsTotal"], 42);
        assert_eq!(
            built.gpui_frames_json["summary"]["layoutStats"]["nodesReused"],
            99
        );
        // Slowest frame is first in slowFrames.
        assert_eq!(built.gpui_frames_json["slowFrames"][0]["drawMs"], 22.0);
        assert_eq!(built.gpui_frames_json["slowFrames"][1]["drawMs"], 5.0);

        let events = built.chrome_trace_json["traceEvents"]
            .as_array()
            .expect("traceEvents array");
        assert!(events.iter().any(|e| e["name"] == "FrameDraw"));
        assert!(events.iter().any(|e| e["name"] == "request_layout"));
        assert!(events.iter().any(|e| e["name"] == "prepaint"));
        assert!(events.iter().any(|e| e["name"] == "paint"));
        assert!(events.iter().any(|e| e["name"] == "Present"));
        assert!(events.iter().any(|e| e["name"] == "MountBatch (42 ops)"));
        assert!(events
            .iter()
            .any(|e| e["name"] == "Profile" && e["ph"] == "P"));
        let chunk = events
            .iter()
            .find(|e| e["name"] == "ProfileChunk" && e["ph"] == "P")
            .expect("ProfileChunk event");
        assert_eq!(
            chunk["args"]["data"]["cpuProfile"]["samples"]
                .as_array()
                .unwrap()
                .len(),
            3
        );
    }

    #[cfg(feature = "perf-timing")]
    #[test]
    fn correlate_frame_events_pairs_draws_and_presents_per_window() {
        let t0 = Instant::now();
        let refresh = Duration::from_millis(16);
        let events = vec![
            gpui::profiler::FrameEvent::Draw(gpui::profiler::FrameTiming {
                window_id: WindowId::from(1),
                dirty_at: Some(t0),
                invalidations: 3,
                draw_start: t0 + Duration::from_millis(1),
                draw_end: t0 + Duration::from_millis(5),
                refresh_interval: Some(refresh),
                signal_at: Some(t0),
                phases: gpui::profiler::DrawPhases {
                    request_layout: Duration::from_millis(1),
                    prepaint: Duration::from_millis(2),
                    paint: Duration::from_millis(1),
                },
            }),
            gpui::profiler::FrameEvent::Draw(gpui::profiler::FrameTiming {
                window_id: WindowId::from(2),
                dirty_at: Some(t0 + Duration::from_millis(2)),
                invalidations: 1,
                draw_start: t0 + Duration::from_millis(3),
                draw_end: t0 + Duration::from_millis(24),
                refresh_interval: Some(refresh),
                signal_at: Some(t0 + Duration::from_millis(2)),
                phases: gpui::profiler::DrawPhases {
                    request_layout: Duration::from_millis(5),
                    prepaint: Duration::from_millis(10),
                    paint: Duration::from_millis(6),
                },
            }),
            gpui::profiler::FrameEvent::Present(gpui::profiler::PresentTiming {
                window_id: WindowId::from(1),
                present_start: t0 + Duration::from_millis(5),
                present_end: t0 + Duration::from_millis(6),
                animation_interval: None,
            }),
            gpui::profiler::FrameEvent::Present(gpui::profiler::PresentTiming {
                window_id: WindowId::from(2),
                present_start: t0 + Duration::from_millis(24),
                present_end: t0 + Duration::from_millis(26),
                animation_interval: None,
            }),
        ];

        let samples = correlate_frame_events(&events);
        assert_eq!(samples.len(), 2);
        assert_eq!(samples[0].window_id, WindowId::from(1).as_u64());
        assert!(!samples[0].late);
        assert_eq!(samples[0].missed_refreshes, 0);
        assert_eq!(samples[0].present_ms().map(round3), Some(1.0));

        assert_eq!(samples[1].window_id, WindowId::from(2).as_u64());
        assert!(samples[1].late);
        assert_eq!(samples[1].missed_refreshes, 1);
        assert_eq!(samples[1].present_ms().map(round3), Some(2.0));
    }

    #[test]
    fn traces_dir_honors_override_and_sanitizes_names() {
        let overridden = traces_dir_for(
            Some(PathBuf::from("/custom/traces")),
            "Paseo GPUI",
            "sh.paseo.gpui",
        );
        assert_eq!(overridden, PathBuf::from("/custom/traces"));

        assert_eq!(
            sanitize_display_dir_name("../evil", "sh.paseo.gpui"),
            "sh.paseo.gpui"
        );
        assert_eq!(
            sanitize_display_dir_name("Paseo GPUI", "sh.paseo.gpui"),
            "Paseo GPUI"
        );
        assert_eq!(
            sanitize_slug_dir_name("sh.paseo.gpui", "Paseo GPUI"),
            "sh.paseo.gpui"
        );
        assert_eq!(sanitize_slug_dir_name("..", "Paseo GPUI"), "paseo-gpui");
    }

    #[test]
    fn latest_pointer_updates_atomically_and_handles_same_second_collisions() {
        let root = temp_traces_root("latest");
        let (dir1, name1) = create_unique_trace_dir(&root, "20261230-154500").unwrap();
        let (dir2, name2) = create_unique_trace_dir(&root, "20261230-154500").unwrap();
        assert_eq!(name1, "trace-20261230-154500");
        assert_eq!(name2, "trace-20261230-154500-1");
        assert!(dir1.is_dir());
        assert!(dir2.is_dir());

        update_latest_pointer(&root, &name1, &dir1).unwrap();
        #[cfg(unix)]
        assert_eq!(
            fs::read_link(root.join("latest")).unwrap(),
            PathBuf::from(&name1)
        );

        update_latest_pointer(&root, &name2, &dir2).unwrap();
        #[cfg(unix)]
        assert_eq!(
            fs::read_link(root.join("latest")).unwrap(),
            PathBuf::from(&name2)
        );

        let _ = fs::remove_dir_all(&root);
    }

    #[gpui::test]
    fn capture_writes_all_files_updates_menu_and_rejects_concurrent_capture(
        cx: &mut gpui::TestAppContext,
    ) {
        let _guard = CAPTURE_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let root = temp_traces_root("happy");
        let profiler = FakeCpuProfiler::new(FakeStopBehavior::Immediate(sample_cpu_profile_json()));

        let (tx1, mut rx1) = oneshot::channel();
        let (tx2, mut rx2) = oneshot::channel();

        let (store, _root_view) = crate::store::test_support::store_with_root(cx);
        let host = cx.read_entity(&store, |store, _| store.host.clone());

        cx.update(|cx| {
            app_menu::install(cx, "Paseo GPUI", true);
            let menu = json!([
                {
                    "type": "submenu",
                    "label": "Help",
                    "items": [
                        { "id": "dev:captureTrace", "label": "Capture 5s Performance Trace" },
                        { "id": "dev:openTracesFolder", "label": "Open Traces Folder" }
                    ]
                }
            ]);
            app_menu::set_application_menu(cx, Some(&menu)).unwrap();

            start_capture_with_backend(
                cx,
                CaptureOptions {
                    duration: Duration::from_millis(30),
                    stop_timeout: Duration::from_millis(500),
                    show_alert: false,
                    traces_dir_override: Some(root.clone()),
                },
                profiler.clone(),
                Some(tx1),
            )
            .expect("first capture should start");

            assert!(is_capturing());
            assert!(is_capturing_events());
            #[cfg(feature = "perf-timing")]
            assert!(gpui::profiler::trace_enabled());

            // Menu item disabled with capturing label matching requested duration.
            let model = app_menu::current_model(cx);
            let item = model
                .find(crate::desktop::dev_menu::CAPTURE_TRACE)
                .expect("captureTrace item");
            assert!(!item.enabled);
            assert_eq!(item.label, "Capturing Performance Trace (30ms)…");

            // Record a mount batch while capturing.
            record_mount(Instant::now(), 1, 17, 2.5);

            // Second concurrent capture must reject immediately.
            let err = start_capture_with_backend(
                cx,
                CaptureOptions {
                    duration: Duration::from_millis(30),
                    stop_timeout: Duration::from_millis(500),
                    show_alert: false,
                    traces_dir_override: Some(root.clone()),
                },
                profiler.clone(),
                Some(tx2),
            )
            .expect_err("concurrent capture must fail");
            assert!(err.contains("already in progress"), "unexpected err: {err}");
        });

        // Wait for timer + background file write to settle.
        cx.background_executor
            .advance_clock(Duration::from_millis(50));
        cx.run_until_parked();

        let second_result = rx2
            .try_recv()
            .expect("second channel")
            .expect("second result");
        assert!(second_result.is_err());

        let result = rx1
            .try_recv()
            .expect("first channel")
            .expect("first result")
            .expect("trace capture ok");

        assert!(!result.reloaded);
        assert!(Path::new(&result.native_frames_path).is_file());
        assert!(Path::new(&result.chrome_trace_path).is_file());
        let js_path = result
            .js_profile_path
            .as_ref()
            .expect("js.cpuprofile written");
        assert!(Path::new(js_path).is_file());

        let frames_doc: Value =
            serde_json::from_str(&fs::read_to_string(&result.native_frames_path).unwrap()).unwrap();
        assert_eq!(frames_doc["schemaVersion"], 1);
        assert_eq!(frames_doc["reloaded"], false);
        assert_eq!(frames_doc["summary"]["mountBatches"], 1);
        assert_eq!(frames_doc["summary"]["mountOpsTotal"], 17);
        assert_eq!(frames_doc["mounts"][0]["ops"], 17);
        #[cfg(feature = "perf-timing")]
        {
            let layout_stats = frames_doc["summary"]["layoutStats"]
                .as_object()
                .expect("layoutStats object");
            for key in [
                "frames",
                "nodesCreated",
                "nodesReused",
                "styleWrites",
                "linesShaped",
                "layerFramesComposited",
                "layerFramesRepainted",
                "tilesDirtied",
            ] {
                assert!(
                    layout_stats.contains_key(key),
                    "missing layoutStats key: {key}"
                );
            }
        }

        let emitted = host.take_device_json_events();
        let trace_event = emitted
            .iter()
            .find(|(name, _)| name == "gpuiDesktop:traceCaptured")
            .expect("gpuiDesktop:traceCaptured device event");
        assert_eq!(trace_event.1["dir"], result.dir);
        assert_eq!(trace_event.1["reloaded"], false);
        assert_eq!(
            trace_event.1["files"]["nativeFrames"],
            result.native_frames_path
        );
        assert_eq!(
            trace_event.1["files"]["chromeTrace"],
            result.chrome_trace_path
        );

        let chrome_doc: Value =
            serde_json::from_str(&fs::read_to_string(&result.chrome_trace_path).unwrap()).unwrap();
        assert!(chrome_doc["traceEvents"]
            .as_array()
            .unwrap()
            .iter()
            .any(|e| e["name"] == "ProfileChunk"));

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let dir_mode = fs::metadata(&result.dir).unwrap().permissions().mode() & 0o777;
            assert_eq!(dir_mode, 0o700);
            for path in [
                &result.native_frames_path,
                js_path,
                &result.chrome_trace_path,
            ] {
                let file_mode = fs::metadata(path).unwrap().permissions().mode() & 0o777;
                assert_eq!(file_mode, 0o600, "unexpected mode for {path}");
            }
            let target = fs::read_link(root.join("latest")).expect("latest symlink");
            assert_eq!(
                Path::new(&result.dir).file_name().unwrap(),
                target.as_os_str()
            );
        }

        // Idle flags and menu restored.
        assert!(!is_capturing());
        assert!(!is_capturing_events());
        #[cfg(feature = "perf-timing")]
        assert!(!gpui::profiler::trace_enabled());

        cx.update(|cx| {
            let model = app_menu::current_model(cx);
            let item = model
                .find(crate::desktop::dev_menu::CAPTURE_TRACE)
                .expect("captureTrace item");
            assert!(item.enabled);
            assert_eq!(item.label, "Capture 5s Performance Trace");
        });

        // Unique profiler title and 100us sampling interval verified.
        let started = profiler.started_titles.lock().unwrap().clone();
        assert_eq!(started.len(), 1);
        assert!(started[0].0.starts_with("rn-gpui-trace-"));
        assert_eq!(started[0].1, 100);

        let _ = fs::remove_dir_all(&root);
    }

    #[gpui::test]
    fn reload_during_capture_saves_native_frames_with_reloaded_true(cx: &mut gpui::TestAppContext) {
        let _guard = CAPTURE_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let root = temp_traces_root("reload");
        // V8 returns empty string on stop after isolate reload.
        let profiler = FakeCpuProfiler::new(FakeStopBehavior::Immediate(String::new()));
        let (tx, mut rx) = oneshot::channel();

        cx.update(|cx| {
            app_menu::install(cx, "Paseo GPUI", true);
            start_capture_with_backend(
                cx,
                CaptureOptions {
                    duration: Duration::from_millis(20),
                    stop_timeout: Duration::from_millis(200),
                    show_alert: false,
                    traces_dir_override: Some(root.clone()),
                },
                profiler.clone(),
                Some(tx),
            )
            .expect("capture starts");
            note_reload();
        });

        cx.background_executor
            .advance_clock(Duration::from_millis(30));
        cx.run_until_parked();

        let result = rx
            .try_recv()
            .expect("channel")
            .expect("value")
            .expect("capture ok");
        assert!(result.reloaded);
        assert!(result.js_profile_path.is_none());
        assert!(Path::new(&result.native_frames_path).is_file());
        assert!(Path::new(&result.chrome_trace_path).is_file());
        assert!(!Path::new(&result.dir).join("js.cpuprofile").exists());

        let doc: Value =
            serde_json::from_str(&fs::read_to_string(&result.native_frames_path).unwrap()).unwrap();
        assert_eq!(doc["reloaded"], true);
        assert!(!is_capturing());
        assert!(!is_capturing_events());
        #[cfg(feature = "perf-timing")]
        assert!(!gpui::profiler::trace_enabled());

        let _ = fs::remove_dir_all(&root);
    }

    #[gpui::test]
    fn frozen_js_timeout_saves_native_frames_without_hanging(cx: &mut gpui::TestAppContext) {
        let _guard = CAPTURE_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let root = temp_traces_root("frozen");
        let profiler = FakeCpuProfiler::new(FakeStopBehavior::Hang);
        let (tx, mut rx) = oneshot::channel();

        cx.update(|cx| {
            app_menu::install(cx, "Paseo GPUI", true);
            start_capture_with_backend(
                cx,
                CaptureOptions {
                    duration: Duration::from_millis(20),
                    stop_timeout: Duration::from_millis(40),
                    show_alert: false,
                    traces_dir_override: Some(root.clone()),
                },
                profiler.clone(),
                Some(tx),
            )
            .expect("capture starts");
            record_mount(Instant::now(), 1, 5, 1.0);
        });

        // Advance past capture duration: native tracing must stop immediately,
        // before `stop_timeout` expires, and mounts during timeout must not be
        // recorded.
        cx.background_executor
            .advance_clock(Duration::from_millis(25));
        cx.run_until_parked();

        assert!(!is_capturing_events());
        #[cfg(feature = "perf-timing")]
        assert!(!gpui::profiler::trace_enabled());
        // Still waiting for JS profiler stop timeout.
        assert!(is_capturing());
        record_mount(Instant::now(), 1, 99, 9.0);

        cx.background_executor
            .advance_clock(Duration::from_millis(50));
        cx.run_until_parked();

        let result = rx
            .try_recv()
            .expect("channel")
            .expect("value")
            .expect("capture ok despite frozen JS");
        assert!(!result.reloaded);
        assert!(result.js_profile_path.is_none());
        assert!(Path::new(&result.native_frames_path).is_file());
        assert!(Path::new(&result.chrome_trace_path).is_file());

        let doc: Value =
            serde_json::from_str(&fs::read_to_string(&result.native_frames_path).unwrap()).unwrap();
        assert_eq!(doc["jsProfileTimedOut"], true);
        // Only the mount recorded before capture duration ended is included.
        assert_eq!(doc["summary"]["mountBatches"], 1);
        assert_eq!(doc["summary"]["mountOpsTotal"], 5);
        assert!(!is_capturing());
        assert!(!is_capturing_events());
        #[cfg(feature = "perf-timing")]
        assert!(!gpui::profiler::trace_enabled());

        let _ = fs::remove_dir_all(&root);
    }

    #[gpui::test]
    fn empty_js_profile_without_reload_keeps_reloaded_false(cx: &mut gpui::TestAppContext) {
        let _guard = CAPTURE_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let root = temp_traces_root("empty-no-reload");
        let profiler = FakeCpuProfiler::new(FakeStopBehavior::Immediate(String::new()));
        let (tx, mut rx) = oneshot::channel();

        cx.update(|cx| {
            app_menu::install(cx, "Paseo GPUI", true);
            start_capture_with_backend(
                cx,
                CaptureOptions {
                    duration: Duration::from_millis(15),
                    stop_timeout: Duration::from_millis(100),
                    show_alert: false,
                    traces_dir_override: Some(root.clone()),
                },
                profiler.clone(),
                Some(tx),
            )
            .expect("capture starts");
        });

        cx.background_executor
            .advance_clock(Duration::from_millis(25));
        cx.run_until_parked();

        let result = rx
            .try_recv()
            .expect("channel")
            .expect("value")
            .expect("capture ok");
        assert!(!result.reloaded);
        assert!(result.js_profile_path.is_none());
        assert!(Path::new(&result.native_frames_path).is_file());

        let _ = fs::remove_dir_all(&root);
    }

    #[gpui::test]
    fn shutdown_cancels_in_flight_capture_without_writing_or_corrupting_next_capture(
        cx: &mut gpui::TestAppContext,
    ) {
        let _guard = CAPTURE_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let root1 = temp_traces_root("shutdown-1");
        let root2 = temp_traces_root("shutdown-2");
        let hanging_profiler = FakeCpuProfiler::new(FakeStopBehavior::Hang);
        let good_profiler =
            FakeCpuProfiler::new(FakeStopBehavior::Immediate(sample_cpu_profile_json()));
        let (tx1, mut rx1) = oneshot::channel();
        let (tx2, mut rx2) = oneshot::channel();

        cx.update(|cx| {
            app_menu::install(cx, "Paseo GPUI", true);
            start_capture_with_backend(
                cx,
                CaptureOptions {
                    duration: Duration::from_millis(20),
                    stop_timeout: Duration::from_millis(500),
                    show_alert: false,
                    traces_dir_override: Some(root1.clone()),
                },
                hanging_profiler.clone(),
                Some(tx1),
            )
            .expect("first capture starts");
        });

        // Advance past capture duration so task 1 is awaiting `rx` vs `stop_timeout`.
        cx.background_executor
            .advance_clock(Duration::from_millis(25));
        cx.run_until_parked();

        // Shutdown cancels capture 1 cleanly and drops its stop waiter.
        shutdown();
        assert!(!is_capturing());

        // Start a brand-new capture right away; task 1's exit must not disturb it.
        cx.update(|cx| {
            start_capture_with_backend(
                cx,
                CaptureOptions {
                    duration: Duration::from_millis(20),
                    stop_timeout: Duration::from_millis(100),
                    show_alert: false,
                    traces_dir_override: Some(root2.clone()),
                },
                good_profiler.clone(),
                Some(tx2),
            )
            .expect("second capture starts cleanly after shutdown");
        });

        cx.run_until_parked();
        // Capture 1 cancelled with error and wrote nothing to `root1`.
        let first_res = rx1.try_recv().expect("rx1").expect("res1");
        assert!(first_res.is_err());
        assert!(!root1.exists());
        // Capture 2 is still alive and capturing.
        assert!(is_capturing());
        assert!(is_capturing_events());

        cx.background_executor
            .advance_clock(Duration::from_millis(30));
        cx.run_until_parked();

        let second_res = rx2
            .try_recv()
            .expect("rx2")
            .expect("res2")
            .expect("second capture ok");
        assert!(Path::new(&second_res.native_frames_path).is_file());
        assert!(second_res.js_profile_path.is_some());
        assert!(!is_capturing());

        let _ = fs::remove_dir_all(&root1);
        let _ = fs::remove_dir_all(&root2);
    }

    #[gpui::test]
    fn start_capture_rejects_excessive_duration(cx: &mut gpui::TestAppContext) {
        let _guard = CAPTURE_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let profiler = FakeCpuProfiler::new(FakeStopBehavior::Immediate(sample_cpu_profile_json()));
        let (tx, mut rx) = oneshot::channel();
        cx.update(|cx| {
            let err = start_capture_with_backend(
                cx,
                CaptureOptions {
                    duration: Duration::from_millis(MAX_DURATION_MS + 1),
                    stop_timeout: Duration::from_millis(100),
                    show_alert: false,
                    traces_dir_override: None,
                },
                profiler.clone(),
                Some(tx),
            )
            .expect_err("excessive duration must be rejected");
            assert!(err.contains("durationMs"));
        });
        assert!(rx.try_recv().unwrap().unwrap().is_err());
        assert!(!is_capturing());
    }

    #[gpui::test]
    fn consecutive_captures_use_distinct_profiler_titles(cx: &mut gpui::TestAppContext) {
        let _guard = CAPTURE_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let root = temp_traces_root("unique-titles");
        let profiler = FakeCpuProfiler::new(FakeStopBehavior::Immediate(sample_cpu_profile_json()));

        for _ in 0..2 {
            let (tx, mut rx) = oneshot::channel();
            cx.update(|cx| {
                app_menu::install(cx, "Paseo GPUI", true);
                start_capture_with_backend(
                    cx,
                    CaptureOptions {
                        duration: Duration::from_millis(10),
                        stop_timeout: Duration::from_millis(100),
                        show_alert: false,
                        traces_dir_override: Some(root.clone()),
                    },
                    profiler.clone(),
                    Some(tx),
                )
                .expect("capture starts");
            });
            cx.background_executor
                .advance_clock(Duration::from_millis(20));
            cx.run_until_parked();
            let _ = rx.try_recv().unwrap().unwrap().unwrap();
        }

        let titles: Vec<String> = profiler
            .started_titles
            .lock()
            .unwrap()
            .iter()
            .map(|(t, _)| t.clone())
            .collect();
        assert_eq!(titles.len(), 2);
        assert_ne!(titles[0], titles[1]);

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn starved_refreshes_counts_waited_refreshes_from_dirty_at_and_refresh_interval() {
        let t0 = Instant::now();
        let refresh_120hz = Duration::from_nanos(8_333_333);
        let sample = |dirty_us: Option<u64>,
                      signal_us: Option<u64>,
                      draw_start_us: u64,
                      draw_end_us: u64,
                      refresh_interval: Option<Duration>,
                      missed_refreshes: u64| FrameSample {
            window_id: 1,
            draw_start: t0 + Duration::from_micros(draw_start_us),
            draw_end: t0 + Duration::from_micros(draw_end_us),
            dirty_at: dirty_us.map(|us| t0 + Duration::from_micros(us)),
            signal_at: signal_us.map(|us| t0 + Duration::from_micros(us)),
            refresh_interval,
            invalidations: 1,
            request_layout: Duration::from_millis(1),
            prepaint: Duration::from_millis(1),
            paint: Duration::ZERO,
            present_start: None,
            present_end: None,
            late: missed_refreshes > 0,
            missed_refreshes,
        };

        // Healthy mid-interval async invalidation at 120Hz: dirty at 0.5ms,
        // vsync signal on time at 8.33ms, draw 8.4ms..11.0ms (2.6ms draw).
        // Wait before signal is 7.83ms <= 8.333ms => 0 starved (must NOT
        // false-positive on draw_duration).
        let healthy_mid_interval = sample(
            Some(500),
            Some(8_330),
            8_400,
            11_000,
            Some(refresh_120hz),
            0,
        );
        assert_eq!(healthy_mid_interval.starved_refreshes(), 0);

        // Slow draw with on-time signal (dirty 28ms, signal 29ms, draw 30..52ms):
        // missed_refreshes=2, starved_refreshes=0 (no double-counting).
        let slow_draw_no_starvation = sample(
            Some(28_000),
            Some(29_000),
            30_000,
            52_000,
            Some(refresh_120hz),
            2,
        );
        assert_eq!(slow_draw_no_starvation.starved_refreshes(), 0);

        // Exact 1 refresh interval pre-signal wait => 0 starved
        let exact_one = FrameSample {
            dirty_at: Some(t0),
            signal_at: Some(t0 + refresh_120hz),
            draw_start: t0 + refresh_120hz + Duration::from_micros(100),
            draw_end: t0 + refresh_120hz + Duration::from_millis(2),
            ..healthy_mid_interval.clone()
        };
        assert_eq!(exact_one.starved_refreshes(), 0);

        // Sync mount drain dirtied after signal (signal_at < dirty_at) => 0 starved
        assert_eq!(
            sample(
                Some(10_000),
                Some(9_000),
                10_100,
                12_000,
                Some(refresh_120hz),
                0,
            )
            .starved_refreshes(),
            0
        );

        // 24ms pre-signal wait at 120Hz (2.88 refreshes) with on-time draw => 2 starved
        let mid_stall = sample(
            Some(0),
            Some(24_000),
            24_100,
            26_000,
            Some(refresh_120hz),
            0,
        );
        assert_eq!(mid_stall.starved_refreshes(), 2);

        // 25ms pre-signal wait at 120Hz (25_000_000 / 8_333_333 = 3.00000012 refreshes) => 3 starved
        assert_eq!(
            sample(
                Some(0),
                Some(25_000),
                25_100,
                27_000,
                Some(refresh_120hz),
                0,
            )
            .starved_refreshes(),
            3
        );

        // 145ms pre-signal wait at 120Hz (17.4 refreshes) with 2ms draw => 17 starved
        let big_stall = sample(
            Some(0),
            Some(145_000),
            146_000,
            148_000,
            Some(refresh_120hz),
            0,
        );
        assert_eq!(big_stall.starved_refreshes(), 17);

        // Without signal_at, falls back to draw_start - dirty_at (24ms => 2 starved)
        assert_eq!(
            sample(Some(0), None, 24_000, 26_000, Some(refresh_120hz), 0).starved_refreshes(),
            2
        );

        // Missing dirty_at / refresh_interval / zero interval => 0 (no panic)
        assert_eq!(
            sample(None, Some(98_000), 99_000, 100_000, Some(refresh_120hz), 0).starved_refreshes(),
            0
        );
        assert_eq!(
            sample(Some(0), Some(98_000), 99_000, 100_000, None, 0).starved_refreshes(),
            0
        );
        assert_eq!(
            sample(
                Some(0),
                Some(98_000),
                99_000,
                100_000,
                Some(Duration::ZERO),
                0,
            )
            .starved_refreshes(),
            0
        );

        let input = TraceArtifactInput {
            app_id: "sh.paseo.gpui".to_string(),
            app_name: "Paseo GPUI".to_string(),
            pid: 999,
            started_at: UNIX_EPOCH + Duration::from_secs(1_767_109_500),
            t0,
            duration_ms: 200.0,
            reloaded: false,
            js_profile_timed_out: false,
            perf_timing_enabled: true,
            memory_start: MemorySnapshot::default(),
            memory_end: MemorySnapshot::default(),
            layout_stats: None,
            frames: vec![healthy_mid_interval, exact_one, mid_stall, big_stall],
            mounts: Vec::new(),
            on_frames: vec![
                RawTimingEvent {
                    started: t0 + Duration::from_millis(20),
                    duration_ms: 6.75,
                },
                RawTimingEvent {
                    started: t0 + Duration::from_millis(30),
                    duration_ms: 2.25,
                },
            ],
            pointer_events: vec![RawTimingEvent {
                started: t0 + Duration::from_millis(18),
                duration_ms: 0.45,
            }],
            js_profile_json: None,
            js_start_offset_us: 0,
        };

        let built = build_trace_artifacts(&input);
        assert_eq!(built.gpui_frames_json["summary"]["missedRefreshes"], 0);
        assert_eq!(built.gpui_frames_json["summary"]["starvedRefreshes"], 19);
        assert_eq!(built.gpui_frames_json["frames"][0]["starvedRefreshes"], 0);
        assert_eq!(built.gpui_frames_json["frames"][1]["starvedRefreshes"], 0);
        assert_eq!(built.gpui_frames_json["frames"][2]["starvedRefreshes"], 2);
        assert_eq!(built.gpui_frames_json["frames"][3]["starvedRefreshes"], 17);

        assert_eq!(built.gpui_frames_json["summary"]["onFrameCount"], 2);
        assert_eq!(built.gpui_frames_json["summary"]["onFrameMs"]["max"], 6.75);
        assert_eq!(built.gpui_frames_json["onFrames"][0]["durationMs"], 6.75);
        assert_eq!(built.gpui_frames_json["onFrames"][1]["durationMs"], 2.25);

        assert_eq!(built.gpui_frames_json["summary"]["pointerEventCount"], 1);
        assert_eq!(
            built.gpui_frames_json["summary"]["pointerEventMs"]["max"],
            0.45
        );
        assert_eq!(
            built.gpui_frames_json["pointerEvents"][0]["durationMs"],
            0.45
        );

        let events = built.chrome_trace_json["traceEvents"]
            .as_array()
            .expect("traceEvents array");
        assert!(events
            .iter()
            .any(|e| e["name"] == "FrameDraw" && e["args"]["starvedRefreshes"] == 17));
        assert!(events
            .iter()
            .any(|e| e["name"] == "HostOnFrame" && e["cat"] == "rn.frame" && e["ph"] == "X"));
        assert!(events.iter().any(|e| e["name"] == "HostPointerEvent"
            && e["cat"] == "rn.pointer"
            && e["ph"] == "X"));
    }

    #[gpui::test]
    fn capture_records_host_on_frame_and_pointer_event_timings_only_while_active(
        cx: &mut gpui::TestAppContext,
    ) {
        let _guard = CAPTURE_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let root = temp_traces_root("host-timings");
        let profiler = FakeCpuProfiler::new(FakeStopBehavior::Immediate(String::new()));
        let (store, _root_view) = crate::store::test_support::store_with_root(cx);
        let host = cx.read_entity(&store, |store, _| store.host.clone());

        // Calls outside an active capture must be ignored.
        host.on_frame(1.0);
        host.dispatch_pointer_event(&[1], 10.0, 20.0, 1, 1.0);

        let (tx, mut rx) = oneshot::channel();
        cx.update(|cx| {
            app_menu::install(cx, "Paseo GPUI", true);
            start_capture_with_backend(
                cx,
                CaptureOptions {
                    duration: Duration::from_millis(20),
                    stop_timeout: Duration::from_millis(100),
                    show_alert: false,
                    traces_dir_override: Some(root.clone()),
                },
                profiler.clone(),
                Some(tx),
            )
            .expect("capture starts");

            host.on_frame(16.0);
            host.on_frame(32.0);
            host.dispatch_pointer_event(&[1], 12.0, 20.0, 1, 16.0);
            host.dispatch_pointer_event(&[1], 14.0, 20.0, 1, 24.0);
            host.dispatch_pointer_event(&[1], 16.0, 20.0, 2, 32.0);
        });

        cx.background_executor
            .advance_clock(Duration::from_millis(30));
        cx.run_until_parked();

        // Post-capture calls must also be ignored.
        host.on_frame(48.0);
        host.dispatch_pointer_event(&[1], 18.0, 20.0, 1, 48.0);

        let result = rx
            .try_recv()
            .expect("channel")
            .expect("value")
            .expect("capture ok");
        let frames_doc: Value =
            serde_json::from_str(&fs::read_to_string(&result.native_frames_path).unwrap()).unwrap();
        assert_eq!(frames_doc["summary"]["onFrameCount"], 2);
        assert_eq!(frames_doc["onFrames"].as_array().unwrap().len(), 2);
        assert!(frames_doc["summary"]["onFrameMs"]["max"].as_f64().is_some());
        assert_eq!(frames_doc["summary"]["pointerEventCount"], 3);
        assert_eq!(frames_doc["pointerEvents"].as_array().unwrap().len(), 3);
        assert!(frames_doc["summary"]["pointerEventMs"]["max"]
            .as_f64()
            .is_some());

        let chrome_doc: Value =
            serde_json::from_str(&fs::read_to_string(&result.chrome_trace_path).unwrap()).unwrap();
        let events = chrome_doc["traceEvents"].as_array().unwrap();
        assert_eq!(
            events.iter().filter(|e| e["name"] == "HostOnFrame").count(),
            2
        );
        assert_eq!(
            events
                .iter()
                .filter(|e| e["name"] == "HostPointerEvent")
                .count(),
            3
        );

        let _ = fs::remove_dir_all(&root);
    }
}
