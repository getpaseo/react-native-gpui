//! Native pointer-drag capture for JS-driven drag and drop.
//!
//! Gives JavaScript parity with DOM `setPointerCapture`: once JS promotes a
//! press into a drag and starts capture, competing press interactions are
//! cancelled, hover updates on crossed views in the capturing window are
//! suppressed, and window-space pointer move/up/cancel events are emitted on a
//! dedicated `gpuiDesktop:pointerDrag*` device-event channel until release,
//! Escape, window blur, lost button state, surface stop, or an explicit stop.

use crate::desktop::windows::{window_id_for_surface, DesktopWindowsGlobal, MAIN_WINDOW_KEY};
use crate::events::{Button, ModifierState};
use crate::frame::FrameHook;
use crate::host::Host;
use crate::node_view::modifier_state;
use crate::store::{store_from, ViewStore, APP_SURFACE_ID};
use gpui::{
    AnyWindowHandle, App, DispatchPhase, Entity, MouseButton, MouseDownEvent, MouseMoveEvent,
    MouseUpEvent, Pixels, Point, Subscription, Window,
};
use serde_json::json;
use std::cell::RefCell;
use std::sync::atomic::{AtomicU64, Ordering};

const EVENT_MOVE: &str = "gpuiDesktop:pointerDragMove";
const EVENT_UP: &str = "gpuiDesktop:pointerDragUp";
const EVENT_CANCEL: &str = "gpuiDesktop:pointerDragCancel";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CancelReason {
    Escape,
    Blur,
    Lost,
    Replaced,
}

impl CancelReason {
    fn as_str(self) -> &'static str {
        match self {
            Self::Escape => "escape",
            Self::Blur => "blur",
            Self::Lost => "lost",
            Self::Replaced => "replaced",
        }
    }
}

#[derive(Clone, Copy)]
struct SessionMeta {
    session_id: u64,
    tag: Option<i32>,
    surface_id: i32,
    surface_is_placed: bool,
    desktop_window_id: u32,
}

struct Session {
    meta: SessionMeta,
    window: AnyWindowHandle,
    last_position: Point<Pixels>,
    _escape_subscription: Option<Subscription>,
}

struct ResolvedTarget {
    surface_id: i32,
    surface_is_placed: bool,
    window: AnyWindowHandle,
    desktop_window_id: u32,
}

static NEXT_SESSION_ID: AtomicU64 = AtomicU64::new(1);

thread_local! {
    static SESSION: RefCell<Option<Session>> = const { RefCell::new(None) };
}

pub(crate) fn next_session_id() -> u64 {
    NEXT_SESSION_ID.fetch_add(1, Ordering::Relaxed)
}

/// Whether a pointer-drag capture is currently active in `window`.
pub(crate) fn active_in(window: &Window) -> bool {
    let id = window.window_handle().window_id();
    SESSION.with_borrow(|slot| {
        slot.as_ref()
            .is_some_and(|session| session.window.window_id() == id)
    })
}

fn resolve_target(
    cx: &App,
    store: &Entity<ViewStore>,
    tag: Option<i32>,
    window_id: Option<i32>,
) -> ResolvedTarget {
    let store_ref = store.read(cx);
    let tree = store_ref.tree.borrow();

    // 1. Live tag in the mounted tree.
    if let Some(node) = tag.and_then(|t| tree.nodes.get(&t)) {
        let surface_id = node.surface_id;
        return ResolvedTarget {
            surface_id,
            surface_is_placed: node.surface_is_placed(),
            window: store_ref.window_for(surface_id).unwrap_or(store_ref.window),
            desktop_window_id: window_id_for_surface(cx, surface_id).unwrap_or(MAIN_WINDOW_KEY),
        };
    }

    // 2. Explicit desktop windowId (handles a stale/unmounted tag in a secondary window).
    if let Some(key) = window_id.filter(|id| *id >= 1).map(|id| id as u32) {
        if let Some(entry) = cx
            .try_global::<DesktopWindowsGlobal>()
            .and_then(|windows| windows.0.get(key))
        {
            return ResolvedTarget {
                surface_id: entry.surface_id,
                surface_is_placed: false,
                window: entry.handle,
                desktop_window_id: entry.key,
            };
        }
    }

    // 3. Active touch or held button target (also rescues a stale `Some(tag)` in a secondary window).
    let active_tag = store_ref
        .active_touch_target
        .as_ref()
        .map(|target| target.tag)
        .or_else(|| {
            store_ref
                .button_target
                .borrow()
                .as_ref()
                .map(|target| target.tag)
        });
    if let Some(node) = active_tag.and_then(|t| tree.nodes.get(&t)) {
        let surface_id = node.surface_id;
        return ResolvedTarget {
            surface_id,
            surface_is_placed: node.surface_is_placed(),
            window: store_ref.window_for(surface_id).unwrap_or(store_ref.window),
            desktop_window_id: window_id_for_surface(cx, surface_id).unwrap_or(MAIN_WINDOW_KEY),
        };
    }

    // 4. Primary surface/window fallback.
    ResolvedTarget {
        surface_id: APP_SURFACE_ID,
        surface_is_placed: false,
        window: store_ref.window,
        desktop_window_id: window_id_for_surface(cx, APP_SURFACE_ID).unwrap_or(MAIN_WINDOW_KEY),
    }
}

/// Captures pointer move, release, and lost-release events for an active
/// pointer-drag session anywhere in or outside the window.
pub(crate) fn follow(window: &mut Window) {
    window.on_mouse_event(|event: &MouseMoveEvent, phase, window, cx| {
        if phase != DispatchPhase::Capture || !active_in(window) {
            return;
        }
        if event.pressed_button != Some(MouseButton::Left) {
            SESSION.with_borrow_mut(|slot| {
                if let Some(session) = slot.as_mut() {
                    session.last_position = event.position;
                }
            });
            cancel_with_reason(window, cx, CancelReason::Lost);
            return;
        }
        let meta = SESSION.with_borrow_mut(|slot| {
            let session = slot.as_mut()?;
            session.last_position = event.position;
            Some(session.meta)
        });
        if let Some(meta) = meta {
            if let Some(store) = store_from(cx) {
                store.read(cx).pointer.set(event.position);
            }
            emit_event(
                cx,
                Some(window),
                EVENT_MOVE,
                &meta,
                event.position,
                modifier_state(event.modifiers),
                None,
            );
            cx.stop_propagation();
        }
    });

    window.on_mouse_event(|event: &MouseUpEvent, phase, window, cx| {
        if phase != DispatchPhase::Capture
            || event.button != MouseButton::Left
            || !active_in(window)
        {
            return;
        }
        let Some(session) = SESSION.with_borrow_mut(Option::take) else {
            return;
        };
        crate::events::end_pointer_capture(window, cx, event.position, true);
        emit_event(
            cx,
            Some(window),
            EVENT_UP,
            &session.meta,
            event.position,
            modifier_state(event.modifiers),
            None,
        );
        cx.stop_propagation();
    });

    window.on_mouse_event(|event: &MouseDownEvent, phase, window, cx| {
        if phase != DispatchPhase::Capture
            || event.button != MouseButton::Left
            || !active_in(window)
        {
            return;
        }
        SESSION.with_borrow_mut(|slot| {
            if let Some(session) = slot.as_mut() {
                session.last_position = event.position;
            }
        });
        cancel_with_reason(window, cx, CancelReason::Lost);
    });
}

/// Starts capture for an active primary-button press on `window`.
pub(crate) fn start(
    window: &mut Window,
    cx: &mut App,
    session_id: u64,
    tag: Option<i32>,
    window_id: Option<i32>,
) -> bool {
    let tag = tag.filter(|t| *t >= 0);
    let Some(store) = store_from(cx) else {
        return false;
    };

    if let Some(previous) = SESSION.with_borrow_mut(Option::take) {
        let modifiers = ModifierState::from_gpui(&window.modifiers());
        store.read(cx).frame_hook.clear_gesture_active();
        emit_event(
            cx,
            Some(window),
            EVENT_CANCEL,
            &previous.meta,
            previous.last_position,
            modifiers,
            Some(CancelReason::Replaced),
        );
    }

    let resolved = resolve_target(cx, &store, tag, window_id);
    let (surface_id, surface_is_placed, desktop_window_id) = if resolved.window.window_id()
        == window.window_handle().window_id()
    {
        (
            resolved.surface_id,
            resolved.surface_is_placed,
            resolved.desktop_window_id,
        )
    } else {
        let store_ref = store.read(cx);
        let surface_id = store_ref
            .surfaces_in_window(window.window_handle())
            .into_iter()
            .next()
            .unwrap_or(APP_SURFACE_ID);
        let desktop_window_id = window_id_for_surface(cx, surface_id).unwrap_or(MAIN_WINDOW_KEY);
        (surface_id, false, desktop_window_id)
    };
    let meta = SessionMeta {
        session_id,
        tag,
        surface_id,
        surface_is_placed,
        desktop_window_id,
    };

    let (pointer, left_held) = {
        let store_ref = store.read(cx);
        let left_held = (store_ref.buttons_held.get() & Button::Left.mask()) != 0
            || store_ref.active_touch_target.is_some()
            || crate::drag_drop::active_in(window);
        (store_ref.pointer.get(), left_held)
    };

    if !left_held {
        let modifiers = ModifierState::from_gpui(&window.modifiers());
        emit_event(
            cx,
            Some(window),
            EVENT_CANCEL,
            &meta,
            pointer,
            modifiers,
            Some(CancelReason::Lost),
        );
        return false;
    }

    crate::events::begin_pointer_capture_takeover(window, cx, pointer);

    let frame_hook = store.read(cx).frame_hook.clone();
    frame_hook.set_gesture_active(true, window);

    let escape_subscription = cx.intercept_keystrokes(|event, window, cx| {
        if event.keystroke.key == "escape" && cancel_with_reason(window, cx, CancelReason::Escape) {
            cx.stop_propagation();
        }
    });

    SESSION.with_borrow_mut(|slot| {
        *slot = Some(Session {
            meta,
            window: window.window_handle(),
            last_position: pointer,
            _escape_subscription: Some(escape_subscription),
        });
    });

    true
}

/// Entry point for TurboModule calls running on the GPUI main thread without a
/// window borrow in scope.
pub(crate) fn start_from_app(
    cx: &mut App,
    session_id: u64,
    tag: Option<i32>,
    window_id: Option<i32>,
) {
    let tag = tag.filter(|t| *t >= 0);
    let Some(store) = store_from(cx) else {
        return;
    };
    let resolved = resolve_target(cx, &store, tag, window_id);
    let pointer = store.read(cx).pointer.get();
    if resolved
        .window
        .update(cx, |_, window, cx| {
            start(window, cx, session_id, tag, window_id)
        })
        .is_err()
    {
        store.read(cx).frame_hook.clear_gesture_active();
        let meta = SessionMeta {
            session_id,
            tag,
            surface_id: resolved.surface_id,
            surface_is_placed: resolved.surface_is_placed,
            desktop_window_id: resolved.desktop_window_id,
        };
        emit_event(
            cx,
            None,
            EVENT_CANCEL,
            &meta,
            pointer,
            ModifierState::none(),
            Some(CancelReason::Lost),
        );
    }
}

/// Ends capture for `session_id` without emitting an up or cancel event.
/// Ignores the request if a different session is active.
pub(crate) fn stop(cx: &mut App, session_id: u64) {
    let session = SESSION.with_borrow_mut(|slot| {
        let matches = slot
            .as_ref()
            .is_some_and(|current| current.meta.session_id == session_id);
        if matches {
            slot.take()
        } else {
            None
        }
    });
    if let Some(session) = session {
        let updated = session.window.update(cx, |_, window, cx| {
            crate::events::end_pointer_capture(window, cx, session.last_position, false);
        });
        if updated.is_err() {
            if let Some(store) = store_from(cx) {
                store.read(cx).frame_hook.clear_gesture_active();
            }
        }
    }
}

/// Cancels an active capture belonging to `window` when the window blurs.
pub(crate) fn cancel(window: &mut Window, cx: &mut App) -> bool {
    cancel_with_reason(window, cx, CancelReason::Blur)
}

fn cancel_with_reason(window: &mut Window, cx: &mut App, reason: CancelReason) -> bool {
    if !active_in(window) {
        return false;
    }
    let Some(session) = SESSION.with_borrow_mut(Option::take) else {
        return false;
    };
    crate::events::end_pointer_capture(window, cx, session.last_position, true);
    let modifiers = ModifierState::from_gpui(&window.modifiers());
    emit_event(
        cx,
        Some(window),
        EVENT_CANCEL,
        &session.meta,
        session.last_position,
        modifiers,
        Some(reason),
    );
    true
}

/// Cancels an active capture whose surface stopped (e.g. a secondary window
/// closed mid-drag), clearing `FrameHook::gesture_active` without requiring a
/// live window handle.
pub(crate) fn on_surface_stopped(surface_id: i32, host: &Host, frame_hook: &FrameHook) {
    let session = SESSION.with_borrow_mut(|slot| {
        let matches = slot
            .as_ref()
            .is_some_and(|current| current.meta.surface_id == surface_id);
        if matches {
            slot.take()
        } else {
            None
        }
    });
    if let Some(session) = session {
        frame_hook.clear_gesture_active();
        emit_event_on_host(
            host,
            EVENT_CANCEL,
            &session.meta,
            session.last_position,
            ModifierState::none(),
            Some(CancelReason::Lost),
        );
    }
}

/// Drops any active session without emitting events, used when tearing down the
/// React instance.
pub(crate) fn clear(frame_hook: &FrameHook) {
    if SESSION.with_borrow_mut(Option::take).is_some() {
        frame_hook.clear_gesture_active();
    }
}

fn emit_event(
    cx: &App,
    window: Option<&mut Window>,
    event_name: &str,
    meta: &SessionMeta,
    position: Point<Pixels>,
    modifiers: ModifierState,
    reason: Option<CancelReason>,
) {
    let Some(store) = store_from(cx) else {
        return;
    };
    let store_ref = store.read(cx);
    emit_event_on_host(
        &store_ref.host,
        event_name,
        meta,
        position,
        modifiers,
        reason,
    );
    if let Some(window) = window {
        store_ref.frame_hook.arm(window);
    }
}

fn emit_event_on_host(
    host: &Host,
    event_name: &str,
    meta: &SessionMeta,
    position: Point<Pixels>,
    modifiers: ModifierState,
    reason: Option<CancelReason>,
) {
    let page = crate::events::window_to_page(meta.surface_id, meta.surface_is_placed, position);
    let mut payload = json!({
        "sessionId": meta.session_id,
        "windowId": meta.desktop_window_id,
        "tag": meta.tag,
        "x": f32::from(page.x),
        "y": f32::from(page.y),
        "shiftKey": modifiers.shift,
        "ctrlKey": modifiers.ctrl,
        "altKey": modifiers.alt,
        "metaKey": modifiers.meta,
    });
    if let Some(reason) = reason {
        payload["reason"] = json!(reason.as_str());
    }
    host.emit_device_event_json(event_name, &payload.to_string());
}

#[cfg(test)]
mod tests {
    use crate::desktop::windows::{DesktopWindows, DesktopWindowsGlobal, WindowRole};
    use crate::mount_harness::{
        apply_ops, op, store_with_root, take_device_json_events, take_events, view_op, Mouse,
    };
    use crate::store::{SurfaceRootView, ViewStore, APP_SURFACE_ID};
    use gpui::{
        point, px, size, AnyWindowHandle, Entity, Keystroke, MouseButton, MouseDownEvent,
        PlatformInput, TestAppContext,
    };
    use rn_gpui_sys::ffi::{MountBatch, MountKind, RectF, TextFragmentFlat};
    use serde_json::json;

    fn mount(cx: &mut TestAppContext) -> (Entity<ViewStore>, Mouse, AnyWindowHandle) {
        let store = store_with_root(cx);
        crate::desktop::gpui_menu::set_menu_bar_visible(APP_SURFACE_ID as u32, false);
        apply_ops(
            cx,
            &store,
            vec![
                view_op(1, -1, 0, [0.0, 0.0, 200.0, 100.0], |_| {}),
                view_op(2, 1, 0, [10.0, 10.0, 50.0, 40.0], |_| {}),
                view_op(3, 1, 1, [70.0, 10.0, 50.0, 40.0], |_| {}),
                view_op(4, 1, 2, [130.0, 10.0, 60.0, 80.0], |op| {
                    op.view.accepts_files = true;
                    op.view.droppable = true;
                }),
            ]
            .into_iter()
            .flatten()
            .collect(),
        );
        let mouse = Mouse::new(cx, &store);
        let window = store.read_with(cx, |store, _| store.window);
        (store, mouse, window)
    }

    fn is_active_in(cx: &mut TestAppContext, window: AnyWindowHandle) -> bool {
        window
            .update(cx, |_, window, _| super::active_in(window))
            .unwrap()
    }

    fn start_capture(cx: &mut TestAppContext, window: AnyWindowHandle, tag: Option<i32>) -> u64 {
        let id = super::next_session_id();
        window
            .update(cx, |_, window, app| {
                super::start(window, app, id, tag, None)
            })
            .unwrap();
        id
    }

    fn open_secondary_window(
        cx: &mut TestAppContext,
        store: &Entity<ViewStore>,
        surface_id: i32,
        window_key: u32,
        root_tag: i32,
        child_tag: i32,
    ) -> AnyWindowHandle {
        crate::desktop::gpui_menu::set_menu_bar_visible(surface_id as u32, false);
        let second_window = cx.open_window(size(px(200.0), px(100.0)), move |_, _| {
            SurfaceRootView::new(surface_id)
        });
        let second_root = second_window.root(cx).expect("secondary surface root");
        let second_handle: AnyWindowHandle = second_window.into();
        store.update(cx, |store, _| {
            store.register_window(surface_id, second_handle);
            store.register_root(surface_id, second_root);
        });
        cx.update(|app| {
            let mut windows = DesktopWindows::new();
            let main_window = store.read(app).window;
            windows.adopt(
                1,
                main_window,
                APP_SURFACE_ID,
                "App".into(),
                json!({}),
                WindowRole::Main,
            );
            windows.adopt(
                window_key,
                second_handle,
                surface_id,
                "Secondary".into(),
                json!({}),
                WindowRole::Secondary,
            );
            app.set_global(DesktopWindowsGlobal(windows));
        });
        store.update(cx, |store, cx| {
            store.apply_batch(
                MountBatch {
                    surface_id,
                    ops: vec![
                        view_op(root_tag, -1, 0, [0.0, 0.0, 200.0, 100.0], |_| {}),
                        view_op(child_tag, root_tag, 0, [10.0, 10.0, 80.0, 40.0], |_| {}),
                    ]
                    .into_iter()
                    .flatten()
                    .collect(),
                    ..Default::default()
                },
                cx,
            );
        });
        second_handle
    }

    fn send_to_window(cx: &mut TestAppContext, window: AnyWindowHandle, event: PlatformInput) {
        window
            .update(cx, |_, window, app| {
                window.draw(app).clear(app);
                window.dispatch_event(event, app);
            })
            .unwrap();
    }

    #[gpui::test]
    fn starting_capture_cancels_pressable_touch_and_suppresses_hover_and_file_drop_events(
        cx: &mut TestAppContext,
    ) {
        let (store, mouse, window) = mount(cx);

        mouse.hover_to(cx, 20.0, 20.0);
        mouse.press(cx, 20.0, 20.0);
        mouse.drag_to(cx, 28.0, 22.0);
        take_events(cx, &store);
        take_device_json_events(cx, &store);

        let id = start_capture(cx, window, Some(2));
        assert!(is_active_in(cx, window));

        let on_start = take_events(cx, &store);
        assert!(
            on_start
                .iter()
                .any(|(tag, name, _)| *tag == 2 && name == "topTouchCancel"),
            "active Pressable touch must be cancelled on capture start: {on_start:?}"
        );

        // Cross neighbour (3) and acceptsFiles/droppable view (4).
        mouse.drag_to(cx, 90.0, 25.0);
        mouse.drag_to(cx, 150.0, 40.0);
        // Exercise retarget_hover and leave_root directly while captured — both must be suppressed.
        window
            .update(cx, |_, window, app| {
                crate::events::retarget_hover(window, app);
                crate::events::leave_root(window, app);
            })
            .unwrap();

        let during_drag = take_events(cx, &store);
        assert!(
            !during_drag.iter().any(|(_, name, _)| matches!(
                name.as_str(),
                "topPointerEnter"
                    | "topPointerLeave"
                    | "topPointerOver"
                    | "topPointerOut"
                    | "topDragEnter"
                    | "topDragOver"
                    | "topDragLeave"
                    | "topDrop"
            )),
            "captured drag must suppress hover, retarget_hover, leave_root, and file-drop events: {during_drag:?}"
        );

        // Release back over the source view (2).
        mouse.release(cx, 25.0, 25.0);

        assert!(!is_active_in(cx, window));
        let on_release = take_events(cx, &store);
        assert!(
            !on_release
                .iter()
                .any(|(_, name, _)| name == "topTouchEnd" || name == "topPointerUp"),
            "captured release must not leak touch/pointer up to Pressable: {on_release:?}"
        );

        let device_events = take_device_json_events(cx, &store);
        assert_eq!(device_events.len(), 3, "{device_events:?}");
        assert_eq!(device_events[0].0, "gpuiDesktop:pointerDragMove");
        assert_eq!(device_events[0].1["sessionId"], id);
        assert_eq!(device_events[0].1["windowId"], 1);
        assert_eq!(device_events[0].1["tag"], 2);
        assert_eq!(device_events[0].1["x"], 90.0);
        assert_eq!(device_events[0].1["y"], 25.0);
        assert_eq!(device_events[1].0, "gpuiDesktop:pointerDragMove");
        assert_eq!(device_events[1].1["x"], 150.0);
        assert_eq!(device_events[1].1["y"], 40.0);
        assert_eq!(device_events[2].0, "gpuiDesktop:pointerDragUp");
        assert_eq!(device_events[2].1["sessionId"], id);
        assert_eq!(device_events[2].1["windowId"], 1);
        assert_eq!(device_events[2].1["tag"], 2);
        assert_eq!(device_events[2].1["x"], 25.0);
        assert_eq!(device_events[2].1["y"], 25.0);
    }

    #[gpui::test]
    fn hover_reconciles_after_outside_window_and_in_window_release(cx: &mut TestAppContext) {
        let (store, mouse, window) = mount(cx);

        // 1. Outside-window release leaves source unhovered and marks pointer_inside = false.
        mouse.hover_to(cx, 20.0, 20.0);
        mouse.press(cx, 20.0, 20.0);
        start_capture(cx, window, Some(2));
        take_events(cx, &store);

        mouse.drag_to(cx, -25.0, 140.0);
        mouse.release(cx, 260.0, -10.0);

        let after_outside = take_events(cx, &store);
        assert!(
            after_outside
                .iter()
                .any(|(tag, name, _)| *tag == 2 && name == "topPointerLeave"),
            "outside-window release must clear hover on source: {after_outside:?}"
        );
        let (inside, hovered) = store.read_with(cx, |store, _| {
            (store.pointer_inside.get(), store.hovered.borrow().clone())
        });
        assert!(
            !inside,
            "pointer_inside must be false after outside release"
        );
        assert!(hovered.is_empty(), "hovered must be empty: {hovered:?}");

        // 2. In-window release over neighbour (3) retargets hover from source (2) to neighbour (3).
        mouse.hover_to(cx, 20.0, 20.0);
        mouse.press(cx, 20.0, 20.0);
        start_capture(cx, window, Some(2));
        take_events(cx, &store);

        mouse.drag_to(cx, 90.0, 25.0);
        mouse.release(cx, 90.0, 25.0);

        let after_inside = take_events(cx, &store);
        assert!(
            after_inside
                .iter()
                .any(|(tag, name, _)| *tag == 2 && name == "topPointerLeave"),
            "in-window release over neighbour must leave source: {after_inside:?}"
        );
        assert!(
            after_inside
                .iter()
                .any(|(tag, name, _)| *tag == 3 && name == "topPointerEnter"),
            "in-window release over neighbour must enter neighbour: {after_inside:?}"
        );
    }

    #[gpui::test]
    fn move_and_release_outside_window_bounds_still_deliver_and_end_capture(
        cx: &mut TestAppContext,
    ) {
        let (store, mouse, window) = mount(cx);

        mouse.press(cx, 20.0, 20.0);
        let id = start_capture(cx, window, Some(2));
        take_device_json_events(cx, &store);

        // Window size is 200 x 100.
        mouse.drag_to(cx, -25.0, 140.0);
        mouse.release(cx, 260.0, -10.0);

        assert!(!is_active_in(cx, window));
        let device_events = take_device_json_events(cx, &store);
        assert_eq!(device_events.len(), 2, "{device_events:?}");
        assert_eq!(device_events[0].0, "gpuiDesktop:pointerDragMove");
        assert_eq!(device_events[0].1["sessionId"], id);
        assert_eq!(device_events[0].1["x"], -25.0);
        assert_eq!(device_events[0].1["y"], 140.0);
        assert_eq!(device_events[1].0, "gpuiDesktop:pointerDragUp");
        assert_eq!(device_events[1].1["sessionId"], id);
        assert_eq!(device_events[1].1["x"], 260.0);
        assert_eq!(device_events[1].1["y"], -10.0);

        // Subsequent moves produce no more capture events.
        mouse.drag_to(cx, 50.0, 50.0);
        assert!(take_device_json_events(cx, &store).is_empty());
    }

    #[gpui::test]
    fn window_blur_cancels_active_pointer_drag_capture(cx: &mut TestAppContext) {
        let (store, mouse, window) = mount(cx);

        mouse.press(cx, 20.0, 20.0);
        let id = start_capture(cx, window, Some(2));
        mouse.drag_to(cx, 90.0, 40.0);
        take_device_json_events(cx, &store);

        window
            .update(cx, |_, window, app| {
                crate::events::cancel_presses(window, app)
            })
            .unwrap();

        assert!(!is_active_in(cx, window));
        let device_events = take_device_json_events(cx, &store);
        assert_eq!(device_events.len(), 1, "{device_events:?}");
        assert_eq!(device_events[0].0, "gpuiDesktop:pointerDragCancel");
        assert_eq!(device_events[0].1["sessionId"], id);
        assert_eq!(device_events[0].1["tag"], 2);
        assert_eq!(device_events[0].1["x"], 90.0);
        assert_eq!(device_events[0].1["y"], 40.0);
        assert_eq!(device_events[0].1["reason"], "blur");

        mouse.drag_to(cx, 110.0, 45.0);
        mouse.release(cx, 110.0, 45.0);
        assert!(take_device_json_events(cx, &store).is_empty());
    }

    #[gpui::test]
    fn escape_cancels_active_pointer_drag_capture(cx: &mut TestAppContext) {
        let (store, mouse, window) = mount(cx);

        mouse.press(cx, 20.0, 20.0);
        let id = start_capture(cx, window, Some(2));
        mouse.drag_to(cx, 75.0, 35.0);
        take_device_json_events(cx, &store);

        window
            .update(cx, |_, window, app| {
                window.dispatch_keystroke(Keystroke::parse("escape").unwrap(), app);
            })
            .unwrap();

        assert!(!is_active_in(cx, window));
        let device_events = take_device_json_events(cx, &store);
        assert_eq!(device_events.len(), 1, "{device_events:?}");
        assert_eq!(device_events[0].0, "gpuiDesktop:pointerDragCancel");
        assert_eq!(device_events[0].1["sessionId"], id);
        assert_eq!(device_events[0].1["tag"], 2);
        assert_eq!(device_events[0].1["x"], 75.0);
        assert_eq!(device_events[0].1["y"], 35.0);
        assert_eq!(device_events[0].1["reason"], "escape");

        mouse.drag_to(cx, 100.0, 45.0);
        mouse.release(cx, 100.0, 45.0);
        assert!(take_device_json_events(cx, &store).is_empty());
    }

    #[gpui::test]
    fn lost_button_state_and_unexpected_mouse_down_cancel_capture_cleanly(cx: &mut TestAppContext) {
        let (store, mouse, window) = mount(cx);

        // Starting when no primary button is held immediately cancels with reason "lost".
        let stale_id = start_capture(cx, window, Some(2));
        assert!(!is_active_in(cx, window));
        let stale_events = take_device_json_events(cx, &store);
        assert_eq!(stale_events.len(), 1, "{stale_events:?}");
        assert_eq!(stale_events[0].0, "gpuiDesktop:pointerDragCancel");
        assert_eq!(stale_events[0].1["sessionId"], stale_id);
        assert_eq!(stale_events[0].1["reason"], "lost");

        // Button released out of sight -> next move with pressed_button == None cancels.
        mouse.press(cx, 20.0, 20.0);
        let id = start_capture(cx, window, Some(2));
        take_device_json_events(cx, &store);

        mouse.hover_to(cx, 80.0, 40.0);
        assert!(!is_active_in(cx, window));
        let lost_events = take_device_json_events(cx, &store);
        assert_eq!(lost_events.len(), 1, "{lost_events:?}");
        assert_eq!(lost_events[0].0, "gpuiDesktop:pointerDragCancel");
        assert_eq!(lost_events[0].1["sessionId"], id);
        assert_eq!(lost_events[0].1["x"], 80.0);
        assert_eq!(lost_events[0].1["y"], 40.0);
        assert_eq!(lost_events[0].1["reason"], "lost");

        // Unexpected left MouseDown while captured -> cancels with "lost" and lets new press proceed.
        mouse.press(cx, 20.0, 20.0);
        let id2 = start_capture(cx, window, Some(2));
        take_events(cx, &store);
        take_device_json_events(cx, &store);

        mouse.press(cx, 90.0, 25.0);
        assert!(!is_active_in(cx, window));
        let mousedown_cancel = take_device_json_events(cx, &store);
        assert_eq!(mousedown_cancel.len(), 1, "{mousedown_cancel:?}");
        assert_eq!(mousedown_cancel[0].0, "gpuiDesktop:pointerDragCancel");
        assert_eq!(mousedown_cancel[0].1["sessionId"], id2);
        assert_eq!(mousedown_cancel[0].1["reason"], "lost");
        let new_press_events = take_events(cx, &store);
        assert!(
            new_press_events
                .iter()
                .any(|(tag, name, _)| *tag == 3 && name == "topPointerDown"),
            "new press after lost-release cancel must reach view 3: {new_press_events:?}"
        );
    }

    #[gpui::test]
    fn stop_ends_matching_session_silently_and_allows_restarting_during_same_press(
        cx: &mut TestAppContext,
    ) {
        let (store, mouse, window) = mount(cx);

        mouse.press(cx, 20.0, 20.0);
        let id = start_capture(cx, window, Some(2));
        take_device_json_events(cx, &store);

        // Mismatched session ID leaves capture active.
        cx.update(|app| super::stop(app, id + 99));
        assert!(is_active_in(cx, window));

        // Matching session ID stops capture silently while preserving physical held button.
        cx.update(|app| super::stop(app, id));
        assert!(!is_active_in(cx, window));
        assert!(take_device_json_events(cx, &store).is_empty());

        // Starting a new capture during the same held press succeeds cleanly.
        let id2 = start_capture(cx, window, Some(3));
        assert!(is_active_in(cx, window));
        assert!(take_device_json_events(cx, &store).is_empty());

        mouse.drag_to(cx, 95.0, 40.0);
        mouse.release(cx, 95.0, 40.0);
        let events = take_device_json_events(cx, &store);
        assert_eq!(events.len(), 2, "{events:?}");
        assert_eq!(events[0].0, "gpuiDesktop:pointerDragMove");
        assert_eq!(events[0].1["sessionId"], id2);
        assert_eq!(events[1].0, "gpuiDesktop:pointerDragUp");
        assert_eq!(events[1].1["sessionId"], id2);
    }

    #[gpui::test]
    fn starting_a_second_capture_replaces_the_first_cleanly(cx: &mut TestAppContext) {
        let (store, mouse, window) = mount(cx);

        mouse.press(cx, 20.0, 20.0);
        let first = start_capture(cx, window, Some(2));
        mouse.drag_to(cx, 50.0, 30.0);
        take_device_json_events(cx, &store);

        let second = start_capture(cx, window, Some(3));
        assert!(is_active_in(cx, window));
        let replaced = take_device_json_events(cx, &store);
        assert_eq!(replaced.len(), 1, "{replaced:?}");
        assert_eq!(replaced[0].0, "gpuiDesktop:pointerDragCancel");
        assert_eq!(replaced[0].1["sessionId"], first);
        assert_eq!(replaced[0].1["reason"], "replaced");

        mouse.drag_to(cx, 110.0, 45.0);
        mouse.release(cx, 110.0, 45.0);
        let second_events = take_device_json_events(cx, &store);
        assert_eq!(second_events.len(), 2, "{second_events:?}");
        assert_eq!(second_events[0].0, "gpuiDesktop:pointerDragMove");
        assert_eq!(second_events[0].1["sessionId"], second);
        assert_eq!(second_events[1].0, "gpuiDesktop:pointerDragUp");
        assert_eq!(second_events[1].1["sessionId"], second);
    }

    #[gpui::test]
    fn takeover_cancels_active_text_selection_and_draggable_view_drag(cx: &mut TestAppContext) {
        let store = store_with_root(cx);
        crate::desktop::gpui_menu::set_menu_bar_visible(APP_SURFACE_ID as u32, false);
        let mut text = op(MountKind::Create, 3, -1, "Paragraph");
        text.frame = RectF {
            x: 10.0,
            y: 10.0,
            w: 140.0,
            h: 40.0,
        };
        text.has_paragraph = true;
        text.paragraph.selectable = true;
        text.paragraph.fragments = vec![TextFragmentFlat {
            text: "selectable text inside draggable".into(),
            font_size: 14.0,
            font_weight: 400,
            ..Default::default()
        }];
        let mut ops: Vec<_> = vec![
            view_op(1, -1, 0, [0.0, 0.0, 200.0, 100.0], |_| {}),
            view_op(2, 1, 0, [0.0, 0.0, 180.0, 80.0], |op| {
                op.view.draggable = true;
            }),
        ]
        .into_iter()
        .flatten()
        .collect();
        ops.push(text);
        ops.push(op(MountKind::Insert, 3, 2, "Paragraph"));
        apply_ops(cx, &store, ops);

        let mouse = Mouse::new(cx, &store);
        let window = store.read_with(cx, |store, _| store.window);

        mouse.press(cx, 15.0, 20.0);
        assert!(
            store.read_with(cx, |store, _| {
                store.tree.borrow().nodes[&3]
                    .text_selection_anchor
                    .is_some()
            }),
            "pressing selectable text sets text_selection_anchor"
        );
        // Move past THRESHOLD so view drag_drop activates too.
        mouse.drag_to(cx, 40.0, 20.0);
        assert!(crate::drag_drop::tracking());
        take_events(cx, &store);

        let id = start_capture(cx, window, Some(2));
        assert!(is_active_in(cx, window));
        assert!(
            !crate::drag_drop::tracking(),
            "takeover must cancel active drag_drop"
        );
        let (anchor, selection) = store.read_with(cx, |store, _| {
            let tree = store.tree.borrow();
            let node = &tree.nodes[&3];
            (node.text_selection_anchor, node.text_selection.clone())
        });
        assert_eq!(anchor, None, "takeover must clear text_selection_anchor");
        assert_eq!(selection, 0..0, "takeover must clear active text selection");

        let takeover_events = take_events(cx, &store);
        assert!(
            takeover_events.iter().any(|(tag, name, payload)| *tag == 2
                && name == "topDragEnd"
                && payload["dropped"] == false),
            "drag_drop must emit topDragEnd(dropped=false) on takeover: {takeover_events:?}"
        );

        mouse.release(cx, 60.0, 20.0);
        let device_events = take_device_json_events(cx, &store);
        assert!(
            device_events
                .iter()
                .any(|(name, payload)| name == "gpuiDesktop:pointerDragUp"
                    && payload["sessionId"] == id),
            "{device_events:?}"
        );
    }

    #[gpui::test]
    fn multi_window_isolation_stale_tag_routing_and_surface_stopped(cx: &mut TestAppContext) {
        let (store, mouse_main, main_window) = mount(cx);
        let second_surface = 3;
        let second_window = open_secondary_window(cx, &store, second_surface, 2, 100, 101);

        // Press in secondary window, then call start_from_app with a STALE tag (9999) and no windowId.
        send_to_window(
            cx,
            second_window,
            PlatformInput::MouseDown(MouseDownEvent {
                button: MouseButton::Left,
                position: point(px(20.0), px(20.0)),
                click_count: 1,
                ..Default::default()
            }),
        );
        let id = super::next_session_id();
        cx.update(|app| super::start_from_app(app, id, Some(9999), None));

        assert!(
            is_active_in(cx, second_window),
            "stale tag must still resolve to secondary window via active_touch_target"
        );
        assert!(
            !is_active_in(cx, main_window),
            "capture in window 2 must not be active in window 1"
        );

        // Window 1 hover and blur must stay completely isolated from Window 2's capture.
        take_events(cx, &store);
        take_device_json_events(cx, &store);
        mouse_main.hover_to(cx, 90.0, 25.0);
        let main_hover = take_events(cx, &store);
        assert!(
            main_hover
                .iter()
                .any(|(tag, name, _)| *tag == 3 && name == "topPointerEnter"),
            "window 1 hover must not be suppressed by capture in window 2: {main_hover:?}"
        );

        main_window
            .update(cx, |_, window, app| {
                crate::events::cancel_presses(window, app)
            })
            .unwrap();
        assert!(
            is_active_in(cx, second_window),
            "blurring window 1 must not cancel capture in window 2"
        );
        assert!(take_device_json_events(cx, &store).is_empty());

        // Stopping secondary surface emits cancel("lost") and clears FrameHook::gesture_active.
        assert!(store.read_with(cx, |store, _| store.frame_hook.gesture_is_active()));
        store.update(cx, |store, cx| store.surface_stopped(second_surface, cx));
        assert!(!is_active_in(cx, second_window));
        assert!(
            !store.read_with(cx, |store, _| store.frame_hook.gesture_is_active()),
            "surface_stopped must clear FrameHook::gesture_active"
        );
        let stop_events = take_device_json_events(cx, &store);
        assert_eq!(stop_events.len(), 1, "{stop_events:?}");
        assert_eq!(stop_events[0].0, "gpuiDesktop:pointerDragCancel");
        assert_eq!(stop_events[0].1["sessionId"], id);
        assert_eq!(stop_events[0].1["windowId"], 2);
        assert_eq!(stop_events[0].1["reason"], "lost");
    }
}
