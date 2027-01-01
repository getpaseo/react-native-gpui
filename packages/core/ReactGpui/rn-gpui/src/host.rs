use rn_gpui_sys::ffi;
use std::sync::{Arc, Mutex};

#[cfg(not(test))]
unsafe extern "C" {
    fn rn_gpui_native_animations_active() -> u64;
    fn rn_gpui_frame_demand() -> u64;
    fn rn_gpui_pending_work() -> u64;
}

/// The live host, for the paths that must reach C++ without an `App`.
static LIVE_HOST: Mutex<Option<Host>> = Mutex::new(None);

/// Stops a surface by id, for code that has no `App`.
pub(crate) fn stop_surface_without_app(id: i32) {
    let host = LIVE_HOST
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone();
    if let Some(host) = host {
        host.stop_surface(id);
    }
}

// Unit tests build a Rust-only GPUI TestAppContext without the consuming app's
// generated C++ component registry. Keep the host seam inert in that target;
// the app-level e2e tests exercise the real C++/Fabric boundary.
#[derive(Clone)]
#[cfg_attr(test, allow(dead_code))]
pub struct Host {
    inner: Arc<Mutex<cxx::UniquePtr<ffi::GpuiHost>>>,
    #[cfg(test)]
    dispatched_events: Arc<Mutex<Vec<(i32, String, serde_json::Value)>>>,
    #[cfg(test)]
    dispatched_wheels: Arc<Mutex<Vec<(i32, u64, serde_json::Value)>>>,
    #[cfg(test)]
    frames: Arc<std::sync::atomic::AtomicUsize>,
    #[cfg(test)]
    pointer_frames: Arc<std::sync::atomic::AtomicUsize>,
    #[cfg(test)]
    frame_demand: Arc<std::sync::atomic::AtomicBool>,
    #[cfg(test)]
    on_frame_hook: Arc<Mutex<Option<Box<dyn Fn(f64) + Send + Sync>>>>,
    #[cfg(test)]
    device_events: Arc<Mutex<Vec<String>>>,
    #[cfg(test)]
    device_json_events: Arc<Mutex<Vec<(String, serde_json::Value)>>>,
    #[cfg(test)]
    shutdowns: Arc<std::sync::atomic::AtomicUsize>,
}

impl Host {
    pub fn new(
        app_id: &str,
        dev_host: &str,
        port: u32,
        js_engine: &str,
        js_thread: &str,
        dev_mode: bool,
        code_cache_dir: &str,
    ) -> Self {
        #[cfg(test)]
        {
            let _ = (
                app_id,
                dev_host,
                port,
                js_engine,
                js_thread,
                dev_mode,
                code_cache_dir,
            );
            return Self::test_stub();
        }
        #[cfg(not(test))]
        {
            crate::host_component::freeze();
            let host = Self {
                inner: Arc::new(Mutex::new(ffi::new_gpui_host(
                    app_id,
                    dev_host,
                    port,
                    js_engine,
                    js_thread,
                    dev_mode,
                    code_cache_dir,
                ))),
            };
            *LIVE_HOST
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(host.clone());
            host
        }
    }

    /// Stops all surfaces and tears down the underlying C++ `GpuiHost` (and
    /// its JS thread) cleanly. Idempotent; any subsequent call on cloned
    /// `Host` handles becomes a no-op.
    pub fn shutdown(&self) {
        #[cfg(test)]
        {
            self.shutdowns
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
        #[cfg(not(test))]
        {
            crate::desktop::perf_trace::shutdown();
            crate::desktop::local_inspector::shutdown();
            {
                let mut live = LIVE_HOST
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if live
                    .as_ref()
                    .is_some_and(|existing| Arc::ptr_eq(&existing.inner, &self.inner))
                {
                    *live = None;
                }
            }
            let mut guard = self.lock();
            if !guard.is_null() {
                *guard = cxx::UniquePtr::null();
            }
        }
    }

    #[cfg(test)]
    pub(crate) fn shutdown_count(&self) -> usize {
        self.shutdowns.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// The C++ host. A panic in another thread while it held the lock leaves
    /// only a raw handle behind, so a poisoned lock is still usable.
    #[cfg(not(test))]
    fn lock(&self) -> std::sync::MutexGuard<'_, cxx::UniquePtr<ffi::GpuiHost>> {
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    #[cfg(not(test))]
    fn with_host_mut<R>(
        &self,
        default: R,
        f: impl FnOnce(std::pin::Pin<&mut ffi::GpuiHost>) -> R,
    ) -> R {
        let mut guard = self.lock();
        if guard.is_null() {
            return default;
        }
        f(guard.pin_mut())
    }

    #[cfg(not(test))]
    fn with_host<R>(&self, default: R, f: impl FnOnce(&ffi::GpuiHost) -> R) -> R {
        let guard = self.lock();
        if let Some(host) = guard.as_ref() {
            f(host)
        } else {
            default
        }
    }

    #[cfg(test)]
    pub(crate) fn test_stub() -> Self {
        Self {
            inner: Arc::new(Mutex::new(cxx::UniquePtr::null())),
            dispatched_events: Arc::new(Mutex::new(Vec::new())),
            dispatched_wheels: Arc::new(Mutex::new(Vec::new())),
            frames: Arc::default(),
            pointer_frames: Arc::default(),
            frame_demand: Arc::default(),
            on_frame_hook: Arc::default(),
            device_events: Arc::default(),
            device_json_events: Arc::default(),
            shutdowns: Arc::default(),
        }
    }

    /// How many animation frames JavaScript has been asked to run.
    #[cfg(test)]
    pub(crate) fn frames_run(&self) -> usize {
        self.frames.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// How many pointer-only gesture frames have run.
    #[cfg(test)]
    pub(crate) fn pointer_frames_run(&self) -> usize {
        self.pointer_frames
            .load(std::sync::atomic::Ordering::SeqCst)
    }

    #[cfg(test)]
    pub(crate) fn set_frame_demand(&self, demanded: bool) {
        self.frame_demand
            .store(demanded, std::sync::atomic::Ordering::SeqCst);
    }

    #[cfg(test)]
    pub(crate) fn set_on_frame_hook(&self, hook: impl Fn(f64) + Send + Sync + 'static) {
        *self.on_frame_hook.lock().unwrap() = Some(Box::new(hook));
    }

    /// Whether C++ modules (such as worklets/Reanimated or NativeAnimated)
    /// currently have an armed frame request or pending work waiting for
    /// `on_frame`.
    pub fn has_frame_demand(&self) -> bool {
        #[cfg(test)]
        {
            self.frame_demand.load(std::sync::atomic::Ordering::SeqCst)
        }
        #[cfg(not(test))]
        {
            // SAFETY: these C++ probes take no pointers and read atomic/mutex-guarded state.
            unsafe {
                rn_gpui_frame_demand() > 0
                    || rn_gpui_native_animations_active() > 0
                    || rn_gpui_pending_work() > 0
            }
        }
    }

    #[cfg(test)]
    pub(crate) fn take_dispatched_events(&self) -> Vec<(i32, String, serde_json::Value)> {
        std::mem::take(&mut self.dispatched_events.lock().unwrap())
    }

    #[cfg(test)]
    pub(crate) fn take_device_events(&self) -> Vec<String> {
        std::mem::take(&mut self.device_events.lock().unwrap())
    }

    #[cfg(test)]
    pub(crate) fn take_device_json_events(&self) -> Vec<(String, serde_json::Value)> {
        std::mem::take(&mut self.device_json_events.lock().unwrap())
    }

    #[cfg(test)]
    pub(crate) fn take_dispatched_wheels(&self) -> Vec<(i32, u64, serde_json::Value)> {
        std::mem::take(&mut self.dispatched_wheels.lock().unwrap())
    }

    pub fn load_script(&self, bundle: &str, url: &str) -> bool {
        #[cfg(test)]
        {
            let _ = (self, bundle, url);
            false
        }
        #[cfg(not(test))]
        self.with_host_mut(false, |host| host.load_script(bundle, url))
    }

    pub fn start_surface(&self, id: i32, module: &str, w: f32, h: f32, scale: f32) {
        crate::text::set_device_scale(scale);
        #[cfg(test)]
        let _ = (self, id, module, w, h, scale);
        #[cfg(not(test))]
        self.with_host_mut((), |host| host.start_surface(id, module, w, h, scale))
    }

    pub fn start_surface_with_props(
        &self,
        id: i32,
        module: &str,
        props_json: &str,
        w: f32,
        h: f32,
        scale: f32,
    ) {
        crate::text::set_device_scale(scale);
        #[cfg(test)]
        let _ = (self, id, module, props_json, w, h, scale);
        #[cfg(not(test))]
        self.with_host_mut((), |host| {
            host.start_surface_with_props(id, module, props_json, w, h, scale)
        })
    }

    pub fn set_surface_size(&self, id: i32, w: f32, h: f32, scale: f32) {
        crate::text::set_device_scale(scale);
        #[cfg(test)]
        let _ = (self, id, w, h, scale);
        #[cfg(not(test))]
        self.with_host_mut((), |host| host.set_surface_size(id, w, h, scale))
    }

    /// Starts a surface whose size is a range, not a point.
    #[allow(clippy::too_many_arguments)]
    pub fn start_surface_with_constraints(
        &self,
        id: i32,
        module: &str,
        props_json: &str,
        min_width: f32,
        min_height: f32,
        max_width: f32,
        max_height: f32,
        scale: f32,
    ) {
        #[cfg(test)]
        let _ = (
            self, id, module, props_json, min_width, min_height, max_width, max_height, scale,
        );
        #[cfg(not(test))]
        self.with_host_mut((), |host| {
            host.start_surface_with_constraints(
                id, module, props_json, min_width, min_height, max_width, max_height, scale,
            )
        })
    }

    /// Changes a running surface's constraints, which resizes an embedded
    /// surface when the taffy box around it changes.
    #[allow(clippy::too_many_arguments)]
    pub fn set_surface_constraints(
        &self,
        id: i32,
        min_width: f32,
        min_height: f32,
        max_width: f32,
        max_height: f32,
        scale: f32,
    ) {
        #[cfg(test)]
        let _ = (
            self, id, min_width, min_height, max_width, max_height, scale,
        );
        #[cfg(not(test))]
        self.with_host_mut((), |host| {
            host.set_surface_constraints(id, min_width, min_height, max_width, max_height, scale)
        })
    }

    pub fn stop_surface(&self, id: i32) {
        #[cfg(test)]
        let _ = (self, id);
        #[cfg(not(test))]
        self.with_host_mut((), |host| host.stop_surface(id))
    }

    pub fn set_window_top_inset(&self, top: f32) {
        #[cfg(test)]
        let _ = (self, top);
        #[cfg(not(test))]
        self.with_host_mut((), |host| host.set_window_top_inset(top))
    }

    pub fn set_window_metrics(&self, w: f32, h: f32, scale: f32) {
        crate::text::set_device_scale(scale);
        #[cfg(test)]
        let _ = (self, w, h, scale);
        #[cfg(not(test))]
        self.with_host_mut((), |host| host.set_window_metrics(w, h, scale))
    }

    pub fn set_display_metrics(&self, screen_width: f32, screen_height: f32, font_scale: f32) {
        #[cfg(test)]
        let _ = (self, screen_width, screen_height, font_scale);
        #[cfg(not(test))]
        self.with_host_mut((), |host| {
            host.set_display_metrics(screen_width, screen_height, font_scale)
        })
    }

    pub fn set_app_state(&self, state: &str) {
        #[cfg(test)]
        let _ = (self, state);
        #[cfg(not(test))]
        self.with_host_mut((), |host| host.set_app_state(state))
    }

    /// Starts OS accessibility-setting observers once the application run loop
    /// is live (after `applicationDidFinishLaunching:` on macOS).
    pub fn start_accessibility_observing(&self) {
        #[cfg(test)]
        let _ = self;
        #[cfg(not(test))]
        self.with_host((), |host| host.start_accessibility_observing())
    }

    pub fn emit_memory_warning(&self) {
        #[cfg(test)]
        let _ = self;
        #[cfg(not(test))]
        self.with_host((), |host| host.emit_memory_warning())
    }

    pub fn request_reload(&self) {
        crate::desktop::perf_trace::note_reload();
        #[cfg(test)]
        let _ = self;
        #[cfg(not(test))]
        self.with_host_mut((), |host| host.request_reload())
    }

    pub fn set_dev_server(&self, host: &str, port: u32) -> bool {
        #[cfg(test)]
        {
            let _ = (self, host, port);
            false
        }
        #[cfg(not(test))]
        self.with_host_mut(false, |inner| inner.set_dev_server(host, port))
    }

    pub fn dev_server_address(&self) -> String {
        #[cfg(test)]
        {
            let _ = self;
            String::new()
        }
        #[cfg(not(test))]
        self.with_host(String::new(), |host| host.dev_server_address())
    }

    pub fn open_debugger(&self) {
        #[cfg(test)]
        let _ = self;
        #[cfg(not(test))]
        self.with_host((), |host| host.open_debugger())
    }

    pub fn js_frame_probe(&self) -> u64 {
        #[cfg(test)]
        {
            let _ = self;
            0
        }
        #[cfg(not(test))]
        self.with_host(0, |host| host.js_frame_probe())
    }

    pub fn js_heap_bytes(&self) -> u64 {
        #[cfg(test)]
        {
            let _ = self;
            0
        }
        #[cfg(not(test))]
        self.with_host(0, |host| host.js_heap_bytes())
    }

    pub fn set_system_appearance(&self, appearance: &str) {
        #[cfg(test)]
        let _ = (self, appearance);
        #[cfg(not(test))]
        self.with_host_mut((), |host| host.set_system_appearance(appearance))
    }

    pub fn on_render(&self) {
        #[cfg(not(test))]
        if let Err(error) = self.with_host(Ok(()), |host| host.on_render()) {
            log::error!("[event-beat] {error}");
        }
    }

    pub fn on_frame(&self, timestamp: f64) {
        let started =
            crate::desktop::perf_trace::is_capturing_mounts().then(std::time::Instant::now);
        #[cfg(test)]
        {
            self.frames
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if let Some(hook) = self.on_frame_hook.lock().unwrap().as_ref() {
                hook(timestamp);
            }
        }
        #[cfg(not(test))]
        if let Err(error) = self.with_host(Ok(()), |host| host.on_frame(timestamp)) {
            log::error!("[animation-frame] {error}");
        }
        if let Some(started) = started {
            crate::desktop::perf_trace::record_on_frame(
                started,
                started.elapsed().as_secs_f64() * 1_000.0,
            );
        }
    }

    pub fn on_pointer_frame(&self, timestamp: f64) {
        #[cfg(test)]
        {
            let _ = timestamp;
            self.pointer_frames
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
        #[cfg(not(test))]
        if let Err(error) = self.with_host(Ok(()), |host| host.on_pointer_frame(timestamp)) {
            log::error!("[gesture-frame] {error}");
        }
    }

    pub fn dispatch_event(&self, tag: i32, ty: &str, payload: &serde_json::Value) {
        #[cfg(test)]
        self.dispatched_events
            .lock()
            .unwrap()
            .push((tag, ty.to_string(), payload.clone()));
        #[cfg(not(test))]
        self.with_host((), |host| {
            host.dispatch_event(tag, ty, &payload.to_string())
        });
        // React Native holds events until its next event beat, and nothing
        // else may be about to tick it.
        self.on_render();
    }

    pub fn dispatch_wheel(&self, tag: i32, id: u64, payload: &serde_json::Value) {
        #[cfg(test)]
        self.dispatched_wheels
            .lock()
            .unwrap()
            .push((tag, id, payload.clone()));
        #[cfg(not(test))]
        self.with_host((), |host| {
            host.dispatch_wheel(tag, id, &payload.to_string())
        });
        self.on_render();
    }

    pub fn emit_device_event(&self, event_name: &str) {
        #[cfg(test)]
        self.device_events
            .lock()
            .unwrap()
            .push(event_name.to_string());
        #[cfg(not(test))]
        self.with_host((), |host| host.emit_device_event(event_name))
    }

    pub fn emit_device_event_bool(&self, event_name: &str, value: bool) {
        #[cfg(test)]
        let _ = (self, event_name, value);
        #[cfg(not(test))]
        self.with_host((), |host| host.emit_device_event_bool(event_name, value))
    }

    /// Device event with a JSON object payload. The string
    /// must be a JSON object; the native side drops a malformed payload with a
    /// warning rather than throwing on the main thread.
    pub fn emit_device_event_json(&self, event_name: &str, payload_json: &str) {
        #[cfg(test)]
        {
            let value = serde_json::from_str(payload_json).unwrap_or(serde_json::Value::Null);
            self.device_json_events
                .lock()
                .unwrap()
                .push((event_name.to_string(), value));
        }
        #[cfg(not(test))]
        self.with_host((), |host| {
            host.emit_device_event_json(event_name, payload_json)
        })
    }

    pub fn dispatch_pointer_event(
        &self,
        target_chain: &[i32],
        x: f32,
        y: f32,
        phase: i32,
        timestamp: f64,
    ) {
        let started =
            crate::desktop::perf_trace::is_capturing_mounts().then(std::time::Instant::now);
        #[cfg(test)]
        let _ = (self, target_chain, x, y, phase, timestamp);
        #[cfg(not(test))]
        {
            let target_chain = serde_json::to_string(target_chain).unwrap_or_default();
            self.with_host((), |host| {
                host.dispatch_pointer_event(&target_chain, x, y, phase, timestamp)
            });
        }
        self.on_render();
        if let Some(started) = started {
            crate::desktop::perf_trace::record_pointer_event(
                started,
                started.elapsed().as_secs_f64() * 1_000.0,
            );
        }
    }

    pub fn set_scroll_offset(&self, tag: i32, x: f32, y: f32) {
        #[cfg(test)]
        let _ = (self, tag, x, y);
        #[cfg(not(test))]
        self.with_host((), |host| host.set_scroll_offset(tag, x, y))
    }
}
