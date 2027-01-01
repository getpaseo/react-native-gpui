//! GPUI's frame hook is one-shot (`Window::on_next_frame`), so the chain
//! re-arms itself from inside the callback, only while React Native has work.
//! Animation therefore advances once per display frame. A platform can stop
//! delivering frames, as for a hidden window, so while NativeAnimated is active
//! a foreground timer stands in once none has arrived for a while.

use crate::host::Host;
use gpui::{AnyWindowHandle, Window, WindowId};
use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::time::{Duration, Instant};

const ACTIVITY_WINDOW: Duration = Duration::from_millis(500);
const FALLBACK_INTERVAL: Duration = Duration::from_millis(16);
/// How many intervals without a display frame before the timer stands in.
const STALLED_INTERVALS: u32 = 6;

/// Whether a synchronous post-frame drain is running inside
/// `Window::on_next_frame` (immediately before GPUI draws this frame) or from
/// the 16 ms fallback animation ticker (outside `on_next_frame`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum DrainPhase {
    InNextFrame,
    FallbackTick,
}

type PostFrameDrain = Rc<dyn Fn(&mut Window, DrainPhase, &mut gpui::App)>;

#[derive(Clone)]
pub struct FrameHook {
    host: Host,
    state: Rc<State>,
}

struct State {
    epoch: Instant,
    active_until_ms: Cell<u64>,
    armed: Cell<bool>,
    /// Identifies the newest scheduled callback. A callback whose generation
    /// was superseded (because `arm` had to re-schedule a stalled chain) stops
    /// instead of re-arming, so at most one chain is ever ticking.
    generation: Cell<u64>,
    animation_active: Cell<bool>,
    /// Identifies the newest spawned fallback animation ticker so window
    /// switches and closes cleanly supersede prior window-bound tickers.
    ticker_generation: Cell<u64>,
    /// Window currently hosting the active fallback animation ticker, if any.
    ticker_window: Cell<Option<WindowId>>,
    /// How many display frames the chain has been given.
    display_frames: Cell<u64>,
    gesture_active: Cell<bool>,
    /// When the outstanding callback was last run, in milliseconds since
    /// `epoch`. Used to detect a chain the platform never delivered a frame
    /// for.
    last_tick_ms: Cell<u64>,
    /// Most recently interacted or animated window, preferred when
    /// `MainEvent::AnimatedActivity(true)` arrives across multiple windows.
    preferred_window: Cell<Option<WindowId>>,
    /// Window currently holding the active `on_next_frame` generation.
    scheduled_window: Cell<Option<WindowId>>,
    /// Optional synchronous drain invoked right after `host.on_frame` so queued
    /// mounts apply before GPUI draws.
    post_frame_drain: RefCell<Option<PostFrameDrain>>,
}

struct TickerGuard {
    state: Rc<State>,
    generation: u64,
}

impl Drop for TickerGuard {
    fn drop(&mut self) {
        if self.state.ticker_generation.get() == self.generation {
            self.state.ticker_window.set(None);
        }
    }
}

fn run_post_frame_drain(state: &State, window: &mut Window, phase: DrainPhase, cx: &mut gpui::App) {
    let drain = state.post_frame_drain.borrow().clone();
    if let Some(drain) = drain {
        drain(window, phase, cx);
    }
}

impl FrameHook {
    pub fn new(host: Host) -> Self {
        Self {
            host,
            state: Rc::new(State {
                epoch: Instant::now(),
                active_until_ms: Cell::new(0),
                armed: Cell::new(false),
                generation: Cell::new(0),
                animation_active: Cell::new(false),
                ticker_generation: Cell::new(0),
                ticker_window: Cell::new(None),
                display_frames: Cell::new(0),
                gesture_active: Cell::new(false),
                last_tick_ms: Cell::new(0),
                preferred_window: Cell::new(None),
                scheduled_window: Cell::new(None),
                post_frame_drain: RefCell::new(None),
            }),
        }
    }

    pub(crate) fn set_post_frame_drain(
        &self,
        drain: impl Fn(&mut Window, DrainPhase, &mut gpui::App) + 'static,
    ) {
        *self.state.post_frame_drain.borrow_mut() = Some(Rc::new(drain));
    }

    #[cfg(test)]
    pub(crate) fn is_animation_active(&self) -> bool {
        self.state.animation_active.get()
    }

    #[cfg(test)]
    pub(crate) fn scheduled_window(&self) -> Option<WindowId> {
        self.state.scheduled_window.get()
    }

    #[cfg(test)]
    pub(crate) fn ticker_window(&self) -> Option<WindowId> {
        self.state.ticker_window.get()
    }

    #[cfg(test)]
    pub(crate) fn is_armed(&self) -> bool {
        self.state.armed.get()
    }

    fn note_activity(&self) {
        self.state
            .active_until_ms
            .set(self.now_ms() + ACTIVITY_WINDOW.as_millis() as u64);
    }

    /// Arms the chain if it is not already running, and notes RN activity.
    ///
    /// `armed` alone is not enough to decide that the chain is running: GPUI
    /// can decline to deliver the frame a callback asked for (observed in this
    /// project's headless capture runs), and then the outstanding callback
    /// would never run, never clear `armed`, and silently block every later
    /// `arm`. If nothing has ticked for a whole activity window, re-schedule;
    /// the superseded callback stops when it eventually runs.
    pub fn arm(&self, window: &mut Window) {
        self.note_activity();
        let stalled = self.now_ms().saturating_sub(self.state.last_tick_ms.get())
            >= ACTIVITY_WINDOW.as_millis() as u64;
        if self.state.armed.get() && !stalled {
            return;
        }
        self.schedule(window);
    }

    pub fn set_animation_active(&self, active: bool, window: &mut Window, cx: &mut gpui::App) {
        let was_active = self.state.animation_active.replace(active);
        if std::env::var_os("RN_GPUI_DEBUG_ANIMATION").is_some() {
            log::info!("[frame] animation_active={active} was_active={was_active}");
        }
        if !active {
            return;
        }
        let window_id = window.window_handle().window_id();
        self.state.preferred_window.set(Some(window_id));
        let switched_window = self.state.scheduled_window.get() != Some(window_id);
        self.note_activity();
        self.start_animation_ticker(window, cx);
        if !was_active || switched_window {
            // NativeAnimated or an extension module may become active while a
            // prior one-shot GPUI frame is still marked armed on a different or
            // stalled window. Force a fresh request on this window so the
            // animation loop runs.
            self.schedule(window);
        } else {
            self.arm(window);
        }
    }

    /// Updates `animation_active` from inside an executing `on_next_frame`
    /// callback without superseding the active frame generation; the end of
    /// `on_next_frame` re-arms cleanly via `is_active()`.
    pub(crate) fn set_animation_active_in_frame(
        &self,
        active: bool,
        window: &mut Window,
        cx: &mut gpui::App,
    ) {
        let was_active = self.state.animation_active.replace(active);
        if std::env::var_os("RN_GPUI_DEBUG_ANIMATION").is_some() {
            log::info!("[frame] animation_active(in_frame)={active} was_active={was_active}");
        }
        if active {
            self.state
                .preferred_window
                .set(Some(window.window_handle().window_id()));
            self.note_activity();
            self.start_animation_ticker(window, cx);
        }
    }

    fn rank_windows(&self, windows: &[AnyWindowHandle], cx: &gpui::App) -> Vec<AnyWindowHandle> {
        let active_id = cx.active_window().map(|handle| handle.window_id());
        let preferred_id = self.state.preferred_window.get();
        let mut ranked: Vec<(u8, AnyWindowHandle)> = windows
            .iter()
            .copied()
            .map(|handle| {
                let id = handle.window_id();
                let visible = crate::desktop::windows::is_window_visible_and_unminimized(cx, id);
                let rank = if Some(id) == active_id && visible {
                    0
                } else if Some(id) == preferred_id && visible {
                    1
                } else if visible {
                    2
                } else if Some(id) == active_id {
                    3
                } else if Some(id) == preferred_id {
                    4
                } else {
                    5
                };
                (rank, handle)
            })
            .collect();
        ranked.sort_by_key(|(rank, _)| *rank);
        ranked.into_iter().map(|(_, handle)| handle).collect()
    }

    /// Applies `AnimatedActivity` across primary and secondary windows: clearing
    /// `animation_active` works even when no window is open, and activating
    /// picks the currently active, preferred, or visible live window so
    /// animations in secondary windows stay on a live display link.
    pub(crate) fn set_animation_active_for_windows(
        &self,
        active: bool,
        windows: &[AnyWindowHandle],
        cx: &mut gpui::App,
    ) -> bool {
        if !active {
            let was_active = self.state.animation_active.replace(false);
            if std::env::var_os("RN_GPUI_DEBUG_ANIMATION").is_some() {
                log::info!("[frame] animation_active=false was_active={was_active}");
            }
            return true;
        }

        for handle in self.rank_windows(windows, cx) {
            if handle
                .update(cx, |_root, window, cx| {
                    self.set_animation_active(true, window, cx);
                })
                .is_ok()
            {
                return true;
            }
        }
        false
    }

    /// Updates scheduling and fallback-ticker ownership when `window_id` closes.
    /// Clears stale references to the closing window and transfers any active
    /// animation, gesture, frame demand, or unexpired activity window onto a
    /// surviving live window.
    pub(crate) fn on_window_closed(
        &self,
        window_id: WindowId,
        remaining_windows: &[AnyWindowHandle],
        cx: &mut gpui::App,
    ) {
        if self.state.preferred_window.get() == Some(window_id) {
            self.state.preferred_window.set(None);
        }
        let owned_schedule = self.state.scheduled_window.get() == Some(window_id);
        if owned_schedule {
            self.state.scheduled_window.set(None);
            self.state.armed.set(false);
            self.state
                .generation
                .set(self.state.generation.get().wrapping_add(1));
        }
        let owned_ticker = self.state.ticker_window.get() == Some(window_id);
        if owned_ticker {
            self.state.ticker_window.set(None);
            self.state
                .ticker_generation
                .set(self.state.ticker_generation.get().wrapping_add(1));
        }
        if self.state.animation_active.get() {
            if owned_schedule || owned_ticker {
                self.set_animation_active_for_windows(true, remaining_windows, cx);
            }
        } else if owned_schedule && self.is_active() {
            for handle in self.rank_windows(remaining_windows, cx) {
                if handle
                    .update(cx, |_root, window, _| self.arm(window))
                    .is_ok()
                {
                    break;
                }
            }
        }
    }

    fn start_animation_ticker(&self, window: &mut Window, cx: &mut gpui::App) {
        let window_id = window.window_handle().window_id();
        if self.state.ticker_window.get() == Some(window_id) {
            return;
        }

        let ticker_generation = self.state.ticker_generation.get().wrapping_add(1);
        self.state.ticker_generation.set(ticker_generation);
        self.state.ticker_window.set(Some(window_id));

        let host = self.host.clone();
        let state = self.state.clone();
        window
            .spawn(cx, async move |cx| {
                let _guard = TickerGuard {
                    state: state.clone(),
                    generation: ticker_generation,
                };
                let mut seen = state.display_frames.get();
                // Until the display has shown it delivers frames, stand in.
                let mut quiet = STALLED_INTERVALS;
                loop {
                    cx.background_executor().timer(FALLBACK_INTERVAL).await;

                    if state.ticker_generation.get() != ticker_generation {
                        break;
                    }

                    if !state.animation_active.get() {
                        let hook = FrameHook {
                            host: host.clone(),
                            state: state.clone(),
                        };
                        let _ = cx.update(|window, _| hook.arm(window));
                        break;
                    }

                    if state.display_frames.get() != seen {
                        seen = state.display_frames.get();
                        quiet = 0;
                        continue;
                    }
                    if quiet < STALLED_INTERVALS {
                        quiet += 1;
                        continue;
                    }
                    // Updating the window also asks the platform again for the
                    // frame the chain is waiting on.
                    if cx
                        .update(|window, app_cx| {
                            host.on_frame(crate::events::now_ms());
                            run_post_frame_drain(&state, window, DrainPhase::FallbackTick, app_cx);
                        })
                        .is_err()
                    {
                        break;
                    }
                }
            })
            .detach();
    }

    pub fn set_gesture_active(&self, active: bool, window: &mut Window) {
        let was_active = self.state.gesture_active.replace(active);
        if active {
            let window_id = window.window_handle().window_id();
            self.state.preferred_window.set(Some(window_id));
            let switched_window = self.state.scheduled_window.get() != Some(window_id);
            if !was_active || switched_window {
                self.note_activity();
                self.schedule(window);
            } else {
                self.arm(window);
            }
        }
    }

    /// Clears `gesture_active` when the gesture ends without a live window
    /// (for example, when a secondary window closes or a surface stops mid-drag).
    pub fn clear_gesture_active(&self) {
        self.state.gesture_active.set(false);
    }

    fn schedule(&self, window: &mut Window) {
        let hook = self.clone();
        let generation = self.state.generation.get().wrapping_add(1);
        self.state.generation.set(generation);
        self.state.armed.set(true);
        self.state
            .scheduled_window
            .set(Some(window.window_handle().window_id()));
        if std::env::var_os("RN_GPUI_DEBUG_ANIMATION").is_some() {
            log::info!(
                "[frame] schedule generation={generation} active={}",
                self.is_active()
            );
        }
        window.on_next_frame(move |window, cx| {
            if hook.state.generation.get() != generation {
                if std::env::var_os("RN_GPUI_DEBUG_ANIMATION").is_some() {
                    log::info!(
                        "[frame] discard generation={generation} current={}",
                        hook.state.generation.get()
                    );
                }
                return;
            }
            hook.state.last_tick_ms.set(hook.now_ms());
            hook.state
                .display_frames
                .set(hook.state.display_frames.get() + 1);
            if std::env::var_os("RN_GPUI_DEBUG_ANIMATION").is_some() {
                log::info!(
                    "[frame] callback generation={generation} active={}",
                    hook.is_active()
                );
            }
            let frame_demanded = hook.state.animation_active.get() || hook.host.has_frame_demand();
            if frame_demanded {
                hook.note_activity();
            }
            let gesture_only_tick = hook.state.gesture_active.get()
                && !frame_demanded
                && hook.now_ms() >= hook.state.active_until_ms.get();
            if gesture_only_tick {
                hook.host.on_pointer_frame(crate::events::now_ms());
            } else {
                hook.host.on_frame(crate::events::now_ms());
            }
            run_post_frame_drain(&hook.state, window, DrainPhase::InNextFrame, cx);
            // If draining migrated frame ownership to another window (for
            // example, an active secondary window), do not re-schedule here.
            if hook.state.generation.get() != generation {
                return;
            }
            if hook.is_active() {
                hook.schedule(window);
            } else {
                hook.state.armed.set(false);
            }
        });
        // on_next_frame requests the platform tick without invalidating every
        // retained RN sibling. Mount notifications dirty the changed views.
    }

    fn is_active(&self) -> bool {
        self.state.animation_active.get()
            || self.state.gesture_active.get()
            || self.host.has_frame_demand()
            || self.now_ms() < self.state.active_until_ms.get()
    }

    pub fn gesture_is_active(&self) -> bool {
        self.state.gesture_active.get()
    }

    #[cfg(test)]
    pub(crate) fn expire_activity(&self) {
        self.state.active_until_ms.set(0);
    }

    fn now_ms(&self) -> u64 {
        self.state.epoch.elapsed().as_millis() as u64
    }
}

#[cfg(test)]
mod tests {
    use crate::mount_harness::store_with_root;
    use gpui::{AppContext as _, TestAppContext};
    use std::time::Duration;

    #[gpui::test]
    fn native_animation_runs_once_per_display_frame(cx: &mut TestAppContext) {
        let store = store_with_root(cx);
        let (window, hook, host) = store.read_with(cx, |store, _| {
            (store.window, store.frame_hook.clone(), store.host.clone())
        });
        cx.run_until_parked();
        cx.update_window(window, |_, window, cx| {
            hook.set_animation_active(true, window, cx)
        })
        .unwrap();
        cx.run_until_parked();
        let display_frame = |cx: &mut TestAppContext| {
            cx.update_window(window, |_, window, cx| window.simulate_next_frame(cx))
                .unwrap();
            cx.run_until_parked();
        };
        let wait = |cx: &mut TestAppContext, ticks: u32| {
            for _ in 0..ticks {
                cx.executor().advance_clock(Duration::from_millis(16));
                cx.run_until_parked();
            }
        };

        // A window never shown gets no display frames, and still has to start.
        let before = host.frames_run();
        wait(cx, 2);
        assert_eq!(host.frames_run() - before, 2);

        // Once the display delivers frames, they alone drive it.
        display_frame(cx);
        wait(cx, 1);
        let before = host.frames_run();
        for frame in 1..=3 {
            display_frame(cx);
            wait(cx, 1);
            assert_eq!(host.frames_run() - before, frame);
        }

        // Hidden later, it gets none again.
        let before = host.frames_run();
        wait(cx, 30);
        assert!(host.frames_run() - before >= 20);
    }

    #[gpui::test]
    fn sync_mount_drain_applies_mounts_inside_on_next_frame_before_draw_and_preserves_held_back_order(
        cx: &mut TestAppContext,
    ) {
        use crate::bootstrap::{install_sync_frame_drain, MainEvent, MainEventQueue, MountApplier};
        use crate::mount_harness::{apply_ops, op, view_op};
        use crate::store::APP_SURFACE_ID;
        use rn_gpui_sys::ffi::{MountBatch, MountKind, RectF};
        use std::cell::RefCell;
        use std::rc::Rc;
        use std::sync::{
            atomic::{AtomicUsize, Ordering},
            Arc,
        };

        let store = store_with_root(cx);
        let [create, insert] = view_op(2, APP_SURFACE_ID, 0, [0.0, 0.0, 200.0, 40.0], |_| {});
        apply_ops(cx, &store, vec![create, insert]);

        let (window, hook, host) = store.read_with(cx, |store, _| {
            (store.window, store.frame_hook.clone(), store.host.clone())
        });
        let (tx, rx) = async_channel::unbounded::<MainEvent>();
        let event_queue = MainEventQueue::new(rx);
        let applied_raw_batches = Arc::new(AtomicUsize::new(0));
        let applied_counter = applied_raw_batches.clone();
        let mount_applier = Rc::new(RefCell::new(MountApplier::with_applied_callback(
            store.clone(),
            false,
            move |count| {
                applied_counter.fetch_add(count, Ordering::SeqCst);
            },
        )));
        install_sync_frame_drain(&hook, &event_queue, &mount_applier, &store);

        let update_width_batch = |width: f32| {
            let mut update = op(MountKind::Update, 2, APP_SURFACE_ID, "View");
            update.frame = RectF {
                x: 0.0,
                y: 0.0,
                w: width,
                h: 40.0,
            };
            update.props_changed = false;
            MountBatch {
                surface_id: APP_SURFACE_ID,
                ops: vec![update],
                ..Default::default()
            }
        };

        // Park an async consumer on `next_event()` before the frame runs to
        // prove synchronous `held_back` insertion wakes it in exact FIFO order.
        let received_async: Rc<RefCell<Vec<&'static str>>> = Rc::new(RefCell::new(Vec::new()));
        let async_log = received_async.clone();
        let async_queue = event_queue.clone();
        cx.spawn(async move |_| {
            for _ in 0..2 {
                match async_queue.next_event().await {
                    Some(MainEvent::MainTask(42)) => async_log.borrow_mut().push("task:42"),
                    Some(MainEvent::Mount(batch)) => {
                        assert_eq!(batch.ops[0].frame.w, 320.0);
                        async_log.borrow_mut().push("mount:320");
                    }
                    other => panic!("unexpected async event: {}", other.is_some()),
                }
            }
        })
        .detach();
        cx.run_until_parked();
        assert!(received_async.borrow().is_empty());

        let tx_for_frame = tx.clone();
        host.set_on_frame_hook(move |_| {
            let _ = tx_for_frame.send_blocking(MainEvent::Mount(update_width_batch(260.0)));
            let _ = tx_for_frame.send_blocking(MainEvent::Mount(update_width_batch(280.0)));
            let _ = tx_for_frame.send_blocking(MainEvent::MainTask(42));
            let _ = tx_for_frame.send_blocking(MainEvent::Mount(update_width_batch(320.0)));
        });

        cx.update_window(window, |_, window, _| hook.arm(window))
            .unwrap();
        // Run ONLY `on_next_frame` (before GPUI draws, before any async task polls).
        cx.update_window(window, |_, window, cx| window.simulate_next_frame(cx))
            .unwrap();

        let width_before_async = store.read_with(cx, |store, _| {
            store.tree.borrow().nodes.get(&2).unwrap().frame.w
        });
        assert_eq!(
            width_before_async, 280.0,
            "leading Mount batches must apply synchronously inside on_next_frame before draw and stop at non-Mount barrier"
        );
        assert_eq!(
            applied_raw_batches.load(Ordering::SeqCst),
            2,
            "every raw drained Mount batch must be acknowledged"
        );

        // Now let the parked async consumer run: it must wake and receive
        // `MainTask(42)` ahead of `Mount(320.0)` with zero lost wakeups.
        cx.run_until_parked();
        assert_eq!(
            received_async.borrow().as_slice(),
            &["task:42", "mount:320"]
        );
    }

    #[gpui::test]
    fn sync_mount_drain_handles_leading_animated_activity_before_mounts(cx: &mut TestAppContext) {
        use crate::bootstrap::{install_sync_frame_drain, MainEvent, MainEventQueue, MountApplier};
        use crate::mount_harness::{apply_ops, op, view_op};
        use crate::store::APP_SURFACE_ID;
        use rn_gpui_sys::ffi::{MountBatch, MountKind, RectF};
        use std::cell::RefCell;
        use std::rc::Rc;

        let store = store_with_root(cx);
        let [create, insert] = view_op(2, APP_SURFACE_ID, 0, [0.0, 0.0, 180.0, 40.0], |_| {});
        apply_ops(cx, &store, vec![create, insert]);

        let (window, hook, host) = store.read_with(cx, |store, _| {
            (store.window, store.frame_hook.clone(), store.host.clone())
        });
        let (tx, rx) = async_channel::unbounded::<MainEvent>();
        let event_queue = MainEventQueue::new(rx);
        let mount_applier = Rc::new(RefCell::new(MountApplier::with_applied_callback(
            store.clone(),
            false,
            |_| {},
        )));
        install_sync_frame_drain(&hook, &event_queue, &mount_applier, &store);

        let mut update = op(MountKind::Update, 2, APP_SURFACE_ID, "View");
        update.frame = RectF {
            x: 0.0,
            y: 0.0,
            w: 300.0,
            h: 40.0,
        };
        update.props_changed = false;
        let batch = MountBatch {
            surface_id: APP_SURFACE_ID,
            ops: vec![update],
            ..Default::default()
        };

        // Simulate a module arming frame demand (`AnimatedActivity(true)`)
        // before `on_frame`, then `on_frame` queuing `Mount` + `AnimatedActivity(false)`.
        tx.send_blocking(MainEvent::AnimatedActivity(true)).unwrap();
        let tx_for_frame = tx.clone();
        host.set_on_frame_hook(move |_| {
            let _ = tx_for_frame.send_blocking(MainEvent::Mount(batch.clone()));
            let _ = tx_for_frame.send_blocking(MainEvent::AnimatedActivity(false));
        });

        cx.update_window(window, |_, window, _| hook.arm(window))
            .unwrap();
        cx.update_window(window, |_, window, cx| window.simulate_next_frame(cx))
            .unwrap();

        let width = store.read_with(cx, |store, _| {
            store.tree.borrow().nodes.get(&2).unwrap().frame.w
        });
        assert_eq!(width, 300.0);
        assert!(
            !hook.is_animation_active(),
            "trailing AnimatedActivity(false) should clear animation_active in the same frame"
        );
    }

    #[gpui::test]
    fn gesture_only_tick_routes_through_on_frame_when_frame_demand_is_active(
        cx: &mut TestAppContext,
    ) {
        let store = store_with_root(cx);
        let (window, hook, host) = store.read_with(cx, |store, _| {
            (store.window, store.frame_hook.clone(), store.host.clone())
        });

        cx.update_window(window, |_, window, _| {
            hook.set_gesture_active(true, window);
            hook.expire_activity();
        })
        .unwrap();

        // With no animation and no C++ frame demand after activity expires,
        // gesture-only ticks run `on_pointer_frame`.
        host.set_frame_demand(false);
        let frames_before = host.frames_run();
        let pointer_before = host.pointer_frames_run();
        cx.update_window(window, |_, window, cx| window.simulate_next_frame(cx))
            .unwrap();
        assert_eq!(host.frames_run(), frames_before);
        assert_eq!(host.pointer_frames_run(), pointer_before + 1);

        // Once an extension module arms frame demand (even before
        // `MainEvent::AnimatedActivity(true)` arrives), ticks route through
        // `on_frame` instead of skipping module frame callbacks.
        host.set_frame_demand(true);
        let frames_before = host.frames_run();
        let pointer_before = host.pointer_frames_run();
        cx.update_window(window, |_, window, cx| window.simulate_next_frame(cx))
            .unwrap();
        assert_eq!(host.frames_run(), frames_before + 1);
        assert_eq!(host.pointer_frames_run(), pointer_before);
    }

    #[gpui::test]
    fn animated_activity_targets_secondary_windows_and_survives_primary_close(
        cx: &mut TestAppContext,
    ) {
        use crate::bootstrap::apply_animated_activity;
        use crate::store::{SurfaceRootView, APP_SURFACE_ID};
        use gpui::{px, size};

        let store = store_with_root(cx);
        let secondary_window =
            cx.open_window(size(px(200.0), px(100.0)), |_, _| SurfaceRootView::new(3));
        let secondary_handle: gpui::AnyWindowHandle = secondary_window.into();
        store.update(cx, |store, _| store.register_window(3, secondary_handle));

        let (primary_window, hook, host) = store.read_with(cx, |store, _| {
            (store.window, store.frame_hook.clone(), store.host.clone())
        });

        // Starting a gesture in the secondary window makes it the preferred
        // window; AnimatedActivity(true) must schedule it rather than stealing
        // the frame chain back to the primary window.
        cx.update_window(secondary_handle, |_, window, _| {
            hook.set_gesture_active(true, window);
        })
        .unwrap();
        cx.update(|cx| apply_animated_activity(&store, true, cx));
        assert_eq!(hook.scheduled_window(), Some(secondary_handle.window_id()));
        let before = host.frames_run();
        cx.update_window(secondary_handle, |_, window, cx| {
            window.simulate_next_frame(cx)
        })
        .unwrap();
        assert_eq!(host.frames_run(), before + 1);

        // Closing the primary window must not break AnimatedActivity for the
        // remaining live secondary window.
        store.update(cx, |store, _| store.unregister_window(APP_SURFACE_ID));
        cx.update_window(primary_window, |_, window, _| window.remove_window())
            .unwrap();
        cx.run_until_parked();

        cx.update(|cx| apply_animated_activity(&store, false, cx));
        assert!(!hook.is_animation_active());
        cx.update(|cx| apply_animated_activity(&store, true, cx));
        assert!(hook.is_animation_active());
        assert_eq!(hook.scheduled_window(), Some(secondary_handle.window_id()));

        let before = host.frames_run();
        cx.update_window(secondary_handle, |_, window, cx| {
            window.simulate_next_frame(cx)
        })
        .unwrap();
        assert_eq!(host.frames_run(), before + 1);

        cx.update(|cx| apply_animated_activity(&store, false, cx));
        assert!(!hook.is_animation_active());
    }

    #[gpui::test]
    fn window_close_transfers_fallback_ticker_and_clears_stale_armed_state(
        cx: &mut TestAppContext,
    ) {
        use crate::store::{SurfaceRootView, APP_SURFACE_ID};
        use gpui::{px, size};

        let store = store_with_root(cx);
        let secondary_window =
            cx.open_window(size(px(200.0), px(100.0)), |_, _| SurfaceRootView::new(3));
        let secondary_handle: gpui::AnyWindowHandle = secondary_window.into();
        store.update(cx, |store, _| store.register_window(3, secondary_handle));

        let (primary_window, hook, host) = store.read_with(cx, |store, _| {
            (store.window, store.frame_hook.clone(), store.host.clone())
        });

        // Start animation on primary window: both display-frame schedule and
        // fallback ticker are owned by primary_window.
        cx.update_window(primary_window, |_, window, cx| {
            hook.set_animation_active(true, window, cx);
        })
        .unwrap();
        assert_eq!(hook.scheduled_window(), Some(primary_window.window_id()));
        assert_eq!(hook.ticker_window(), Some(primary_window.window_id()));

        // Close primary window BEFORE remove_window() (matching finish_close):
        // FrameHook must supersede the old ticker and spawn a fresh one on
        // secondary_handle so closing primary_window cannot orphan the ticker.
        store.update(cx, |store, _| store.unregister_window(APP_SURFACE_ID));
        cx.update(|cx| {
            hook.on_window_closed(primary_window.window_id(), &[secondary_handle], cx);
        });
        cx.update_window(primary_window, |_, window, _| window.remove_window())
            .unwrap();
        cx.run_until_parked();

        assert_eq!(hook.scheduled_window(), Some(secondary_handle.window_id()));
        assert_eq!(hook.ticker_window(), Some(secondary_handle.window_id()));

        // Without display frames, secondary_handle's fallback ticker must advance frames.
        let before = host.frames_run();
        for _ in 0..2 {
            cx.executor().advance_clock(Duration::from_millis(16));
            cx.run_until_parked();
        }
        assert!(
            host.frames_run() >= before + 2,
            "surviving window's fallback ticker must keep running after prior owner closes"
        );

        // Turn off animation, arm a third window, and close it while
        // animation_active == false: surviving window must be re-armed and not
        // blocked behind a dead window's `armed == true`.
        cx.update(|cx| {
            hook.set_animation_active_for_windows(false, &[secondary_handle], cx);
        });
        cx.executor().advance_clock(Duration::from_millis(16));
        cx.run_until_parked();

        let third_window =
            cx.open_window(size(px(200.0), px(100.0)), |_, _| SurfaceRootView::new(5));
        let third_handle: gpui::AnyWindowHandle = third_window.into();
        cx.update_window(third_handle, |_, window, _| {
            hook.set_gesture_active(true, window);
            hook.set_gesture_active(false, window);
        })
        .unwrap();
        assert_eq!(hook.scheduled_window(), Some(third_handle.window_id()));
        assert!(hook.is_armed());

        cx.update(|cx| {
            hook.on_window_closed(third_handle.window_id(), &[secondary_handle], cx);
        });
        cx.update_window(third_handle, |_, window, _| window.remove_window())
            .unwrap();
        cx.run_until_parked();

        assert_eq!(hook.scheduled_window(), Some(secondary_handle.window_id()));
        assert!(hook.is_armed());

        // Closing the final window clears `armed` so a future window can arm
        // immediately without waiting 500ms for stall detection.
        cx.update(|cx| {
            hook.on_window_closed(secondary_handle.window_id(), &[], cx);
        });
        assert!(!hook.is_armed());
        assert_eq!(hook.scheduled_window(), None);
        assert_eq!(hook.ticker_window(), None);
    }

    #[gpui::test]
    fn post_frame_drain_reports_exact_phase_for_next_frame_vs_fallback_ticker(
        cx: &mut TestAppContext,
    ) {
        use super::DrainPhase;
        use std::cell::RefCell;
        use std::rc::Rc;

        let store = store_with_root(cx);
        let (window, hook) =
            store.read_with(cx, |store, _| (store.window, store.frame_hook.clone()));
        let phases: Rc<RefCell<Vec<DrainPhase>>> = Rc::new(RefCell::new(Vec::new()));
        let log = phases.clone();
        hook.set_post_frame_drain(move |_, phase, _| {
            log.borrow_mut().push(phase);
        });

        // 1. Inside window.on_next_frame => DrainPhase::InNextFrame.
        cx.update_window(window, |_, window, _| hook.arm(window))
            .unwrap();
        cx.update_window(window, |_, window, cx| window.simulate_next_frame(cx))
            .unwrap();
        assert_eq!(phases.borrow().as_slice(), &[DrainPhase::InNextFrame]);

        // 2. Inside 16ms fallback animation ticker => DrainPhase::FallbackTick.
        phases.borrow_mut().clear();
        cx.update_window(window, |_, window, cx| {
            hook.set_animation_active(true, window, cx);
        })
        .unwrap();
        cx.executor().advance_clock(Duration::from_millis(16));
        cx.run_until_parked();
        assert_eq!(phases.borrow().as_slice(), &[DrainPhase::FallbackTick]);
    }

    #[gpui::test]
    fn in_frame_animated_activity_hands_off_to_active_secondary_window(cx: &mut TestAppContext) {
        use crate::bootstrap::{install_sync_frame_drain, MainEvent, MainEventQueue, MountApplier};
        use crate::store::SurfaceRootView;
        use gpui::{px, size};
        use std::cell::RefCell;
        use std::rc::Rc;

        let store = store_with_root(cx);
        let secondary_window =
            cx.open_window(size(px(200.0), px(100.0)), |_, _| SurfaceRootView::new(3));
        let secondary_handle: gpui::AnyWindowHandle = secondary_window.into();
        store.update(cx, |store, _| store.register_window(3, secondary_handle));

        let (primary_window, hook) =
            store.read_with(cx, |store, _| (store.window, store.frame_hook.clone()));
        let (tx, rx) = async_channel::unbounded::<MainEvent>();
        let event_queue = MainEventQueue::new(rx);
        let mount_applier = Rc::new(RefCell::new(MountApplier::with_applied_callback(
            store.clone(),
            false,
            |_| {},
        )));
        install_sync_frame_drain(&hook, &event_queue, &mount_applier, &store);

        // Primary window is finishing its 500ms activity tail while secondary
        // window is the active window and receives AnimatedActivity(true).
        cx.update_window(primary_window, |_, window, _| hook.arm(window))
            .unwrap();
        cx.update_window(secondary_handle, |_, window, _| window.activate_window())
            .unwrap();
        tx.send_blocking(MainEvent::AnimatedActivity(true)).unwrap();

        cx.update_window(primary_window, |_, window, cx| {
            window.simulate_next_frame(cx)
        })
        .unwrap();

        assert_eq!(hook.scheduled_window(), Some(secondary_handle.window_id()));
        assert_eq!(hook.ticker_window(), Some(secondary_handle.window_id()));
    }
}
