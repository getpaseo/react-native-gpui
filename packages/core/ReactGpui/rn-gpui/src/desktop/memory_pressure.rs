//! `AppState`'s `memoryWarning`: the OS saying memory is running low.

use crate::host::Host;
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

/// Minimum deleted nodes in a single mount batch that counts as a bulk unmount
/// (e.g., workspace eviction or route switch) worth relieving allocator zones.
pub(crate) const BULK_UNMOUNT_DELETE_THRESHOLD: usize = 200;

/// Minimum interval between rate-limited allocator pressure relief calls.
pub(crate) const MALLOC_RELIEF_COOLDOWN: Duration = Duration::from_secs(15);

#[derive(Debug)]
pub(crate) struct AllocatorReliefGate {
    cooldown: Duration,
    bulk_delete_threshold: usize,
    last_relief: Option<Instant>,
}

impl AllocatorReliefGate {
    pub(crate) const fn new(cooldown: Duration, bulk_delete_threshold: usize) -> Self {
        Self {
            cooldown,
            bulk_delete_threshold,
            last_relief: None,
        }
    }

    pub(crate) fn should_relieve_after_unmount(
        &mut self,
        deleted_nodes: usize,
        now: Instant,
    ) -> bool {
        if deleted_nodes < self.bulk_delete_threshold {
            return false;
        }
        self.should_relieve_at(now)
    }

    pub(crate) fn should_relieve_at(&mut self, now: Instant) -> bool {
        if let Some(last) = self.last_relief {
            if now.saturating_duration_since(last) < self.cooldown {
                return false;
            }
        }
        self.last_relief = Some(now);
        true
    }

    pub(crate) fn record_relief(&mut self, now: Instant) {
        self.last_relief = Some(now);
    }
}

static MALLOC_RELIEF_GATE: Mutex<AllocatorReliefGate> = Mutex::new(AllocatorReliefGate::new(
    MALLOC_RELIEF_COOLDOWN,
    BULK_UNMOUNT_DELETE_THRESHOLD,
));

#[cfg(target_os = "macos")]
fn release_platform_malloc_zones() {
    extern "C" {
        fn malloc_zone_pressure_relief(zone: *mut std::ffi::c_void, goal: usize) -> usize;
    }
    // SAFETY: Passing NULL asks libmalloc to relieve pressure across all zones;
    // goal = 0 requests maximum purge of idle MADV_FREE magazines.
    unsafe {
        let _ = malloc_zone_pressure_relief(std::ptr::null_mut(), 0);
    }
}

#[cfg(not(target_os = "macos"))]
fn release_platform_malloc_zones() {}

/// Relieves platform allocator magazines immediately (used on OS memory
/// pressure warnings) and updates the rate-limiter cooldown.
pub(crate) fn relieve_malloc_now() {
    MALLOC_RELIEF_GATE
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .record_relief(Instant::now());
    release_platform_malloc_zones();
}

/// Schedules rate-limited allocator relief on `executor` when a mount batch
/// unmounted at least [`BULK_UNMOUNT_DELETE_THRESHOLD`] nodes.
pub(crate) fn maybe_relieve_malloc_after_unmount(
    deleted_nodes: usize,
    executor: &gpui::BackgroundExecutor,
) -> bool {
    if deleted_nodes < BULK_UNMOUNT_DELETE_THRESHOLD {
        return false;
    }
    let permitted = MALLOC_RELIEF_GATE
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .should_relieve_after_unmount(deleted_nodes, Instant::now());
    if permitted {
        executor
            .spawn(async {
                release_platform_malloc_zones();
            })
            .detach();
    }
    permitted
}

/// Schedules rate-limited allocator relief on `executor` after an idle trim,
/// app background transition, or surface close.
pub(crate) fn maybe_relieve_malloc_on_idle(executor: &gpui::BackgroundExecutor) -> bool {
    let permitted = MALLOC_RELIEF_GATE
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .should_relieve_at(Instant::now());
    if permitted {
        executor
            .spawn(async {
                release_platform_malloc_zones();
            })
            .detach();
    }
    permitted
}

static PRESSURE_NOTIFY: Mutex<Option<async_channel::Sender<()>>> = Mutex::new(None);

/// Attaches a foreground listener on `cx` so OS memory pressure callbacks
/// running on background threads can trim `BoundedImageCache` and flush
/// `cx.drop_image(...)` promptly on the GPUI main thread.
pub(crate) fn attach_app(cx: &mut gpui::App) {
    let (tx, rx) = async_channel::bounded::<()>(1);
    *PRESSURE_NOTIFY
        .lock()
        .unwrap_or_else(PoisonError::into_inner) = Some(tx);
    cx.spawn(async move |cx| {
        while rx.recv().await.is_ok() {
            cx.update(|cx| {
                crate::builtins::image::trim_caches(cx);
            });
        }
    })
    .detach();
}

fn on_memory_pressure(host: &Host) {
    crate::text::trim_caches();
    crate::builtins::image::clear_processed_cache();
    crate::image_loader::clear_cache();
    if let Some(tx) = PRESSURE_NOTIFY
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .as_ref()
    {
        let _ = tx.try_send(());
    }
    relieve_malloc_now();
    host.emit_memory_warning();
}

#[cfg(target_os = "macos")]
mod platform {
    use super::Host;
    use std::ffi::c_void;
    use std::sync::Mutex;

    static HOST: Mutex<Option<Host>> = Mutex::new(None);

    // DISPATCH_MEMORYPRESSURE_WARN | DISPATCH_MEMORYPRESSURE_CRITICAL
    const PRESSURE_MASK: usize = 0x2 | 0x4;

    extern "C" {
        static _dispatch_source_type_memorypressure: c_void;
        fn dispatch_source_create(
            source_type: *const c_void,
            handle: usize,
            mask: usize,
            queue: *mut c_void,
        ) -> *mut c_void;
        fn dispatch_source_set_event_handler_f(
            source: *mut c_void,
            handler: extern "C" fn(*mut c_void),
        );
        fn dispatch_get_global_queue(identifier: isize, flags: usize) -> *mut c_void;
        fn dispatch_resume(object: *mut c_void);
    }

    extern "C" fn on_pressure(_context: *mut c_void) {
        if let Some(host) = HOST.lock().expect("memory pressure host poisoned").as_ref() {
            super::on_memory_pressure(host);
        }
    }

    pub fn start(host: Host) {
        *HOST.lock().expect("memory pressure host poisoned") = Some(host);
        // SAFETY: the source is created once, keeps running for the life of the
        // process and is never released; the handler only reads `HOST`.
        unsafe {
            let queue = dispatch_get_global_queue(0, 0);
            let source = dispatch_source_create(
                &_dispatch_source_type_memorypressure,
                0,
                PRESSURE_MASK,
                queue,
            );
            if source.is_null() {
                log::warn!("memory pressure source unavailable");
                return;
            }
            dispatch_source_set_event_handler_f(source, on_pressure);
            dispatch_resume(source);
        }
    }
}

#[cfg(target_os = "linux")]
mod platform {
    use super::Host;
    use std::io::Write;
    use std::os::fd::AsRawFd;

    /// A stall of 150 ms within a 1 s window: the kernel's own definition of
    /// memory pressure worth telling an app about.
    const TRIGGER: &str = "some 150000 1000000\0";

    pub fn start(host: Host) {
        let spawned = std::thread::Builder::new()
            .name("memory-pressure".into())
            .spawn(move || {
                let Ok(mut file) = std::fs::OpenOptions::new()
                    .read(true)
                    .write(true)
                    .open("/proc/pressure/memory")
                else {
                    return;
                };
                if file.write_all(TRIGGER.as_bytes()).is_err() {
                    return;
                }
                loop {
                    let mut descriptor = libc::pollfd {
                        fd: file.as_raw_fd(),
                        events: libc::POLLPRI,
                        revents: 0,
                    };
                    // SAFETY: `descriptor` is one valid pollfd.
                    let ready = unsafe { libc::poll(&mut descriptor, 1, -1) };
                    if ready < 0 {
                        return;
                    }
                    if descriptor.revents & libc::POLLERR != 0 {
                        return;
                    }
                    if descriptor.revents & libc::POLLPRI != 0 {
                        super::on_memory_pressure(&host);
                    }
                }
            });
        if let Err(error) = spawned {
            log::warn!("memory pressure monitor not started: {error}");
        }
    }
}

#[cfg(target_os = "windows")]
mod platform {
    use super::Host;
    use windows_sys::Win32::Foundation::{CloseHandle, WAIT_OBJECT_0};
    use windows_sys::Win32::System::Memory::{
        CreateMemoryResourceNotification, LowMemoryResourceNotification,
    };
    use windows_sys::Win32::System::Threading::WaitForSingleObject;

    pub fn start(host: Host) {
        let spawned = std::thread::Builder::new()
            .name("memory-pressure".into())
            .spawn(move || {
                // SAFETY: the handle is owned by this thread and closed on exit.
                let handle =
                    unsafe { CreateMemoryResourceNotification(LowMemoryResourceNotification) };
                if handle.is_null() {
                    return;
                }
                loop {
                    // SAFETY: `handle` is a valid notification object.
                    let result = unsafe { WaitForSingleObject(handle, u32::MAX) };
                    if result != WAIT_OBJECT_0 {
                        break;
                    }
                    super::on_memory_pressure(&host);
                    // The object stays signalled while memory is low.
                    std::thread::sleep(std::time::Duration::from_secs(30));
                }
                // SAFETY: closes the handle opened above.
                unsafe { CloseHandle(handle) };
            });
        if let Err(error) = spawned {
            log::warn!("memory pressure monitor not started: {error}");
        }
    }
}

#[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
mod platform {
    use super::Host;

    pub fn start(_host: Host) {}
}

/// Starts watching for memory pressure; each warning reaches JS as `memoryWarning`.
pub fn start(host: Host) {
    platform::start(host);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bulk_unmount_threshold_and_cooldown_gate_allocator_relief() {
        let mut gate =
            AllocatorReliefGate::new(MALLOC_RELIEF_COOLDOWN, BULK_UNMOUNT_DELETE_THRESHOLD);
        let t0 = Instant::now();

        // Below threshold must not trigger and must not consume cooldown.
        assert!(!gate.should_relieve_after_unmount(0, t0));
        assert!(!gate.should_relieve_after_unmount(1, t0));
        assert!(!gate.should_relieve_after_unmount(199, t0));

        // Meeting threshold triggers immediately on first bulk unmount.
        assert!(gate.should_relieve_after_unmount(200, t0));

        // Subsequent bulk unmounts within cooldown are suppressed.
        assert!(!gate.should_relieve_after_unmount(500, t0 + Duration::from_secs(14)));
        assert!(!gate.should_relieve_at(t0 + Duration::from_secs(14)));

        // Once cooldown elapses, bulk unmount triggers again.
        assert!(gate.should_relieve_after_unmount(200, t0 + Duration::from_secs(15)));

        // Idle/background relief shares the same cooldown.
        assert!(!gate.should_relieve_at(t0 + Duration::from_secs(29)));
        assert!(gate.should_relieve_at(t0 + Duration::from_secs(30)));

        // Explicit OS memory pressure resets the cooldown window.
        gate.record_relief(t0 + Duration::from_secs(35));
        assert!(!gate.should_relieve_after_unmount(400, t0 + Duration::from_secs(49)));
        assert!(gate.should_relieve_after_unmount(400, t0 + Duration::from_secs(50)));
    }
}
