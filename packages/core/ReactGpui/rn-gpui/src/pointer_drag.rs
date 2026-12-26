//! Native pointer-drag capture for JS-driven drag and drop.
//!
//! Gives JavaScript parity with DOM `setPointerCapture`: once JS promotes a
//! press into a drag and starts capture, the active touch responder is
//! cancelled, hover updates on crossed views are suppressed, and window-space
//! pointer move/up/cancel events are emitted on a dedicated
//! `gpuiDesktop:pointerDrag*` device-event channel until release, Escape,
//! window blur, lost button state, or an explicit stop.

use crate::events::{Button, ModifierState};
use crate::node_view::modifier_state;
use crate::store::{store_from, APP_SURFACE_ID};
use gpui::{
    AnyWindowHandle, App, DispatchPhase, MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent,
    Pixels, Point, Subscription, Window,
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

struct Session {
    session_id: u64,
    tag: Option<i32>,
    window: AnyWindowHandle,
    surface_id: i32,
    surface_is_placed: bool,
    last_position: Point<Pixels>,
    _escape_subscription: Option<Subscription>,
}

static NEXT_SESSION_ID: AtomicU64 = AtomicU64::new(1);

thread_local! {
    static SESSION: RefCell<Option<Session>> = const { RefCell::new(None) };
}

pub(crate) fn next_session_id() -> u64 {
    NEXT_SESSION_ID.fetch_add(1, Ordering::Relaxed)
}

pub(crate) fn active() -> bool {
    SESSION.with_borrow(Option::is_some)
}

fn owns(window: &Window) -> bool {
    let id = window.window_handle().window_id();
    SESSION.with_borrow(|slot| {
        slot.as_ref()
            .is_some_and(|session| session.window.window_id() == id)
    })
}

/// Captures pointer move, release, and lost-release events for an active
/// pointer-drag session anywhere in or outside the window.
pub(crate) fn follow(window: &mut Window) {
    window.on_mouse_event(|event: &MouseMoveEvent, phase, window, cx| {
        if phase != DispatchPhase::Capture || !owns(window) {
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
        let info = SESSION.with_borrow_mut(|slot| {
            let session = slot.as_mut()?;
            session.last_position = event.position;
            Some((
                session.session_id,
                session.tag,
                session.surface_id,
                session.surface_is_placed,
            ))
        });
        if let Some((session_id, tag, surface_id, surface_is_placed)) = info {
            if let Some(store) = store_from(cx) {
                store.read(cx).pointer.set(event.position);
            }
            emit_event(
                cx,
                Some(window),
                EVENT_MOVE,
                session_id,
                tag,
                surface_id,
                surface_is_placed,
                event.position,
                modifier_state(event.modifiers),
                None,
            );
            cx.stop_propagation();
        }
    });

    window.on_mouse_event(|event: &MouseUpEvent, phase, window, cx| {
        if phase != DispatchPhase::Capture || event.button != MouseButton::Left || !owns(window) {
            return;
        }
        let Some(session) = SESSION.with_borrow_mut(Option::take) else {
            return;
        };
        if let Some(store) = store_from(cx) {
            let store_ref = store.read(cx);
            store_ref.pointer.set(event.position);
            let held = store_ref.buttons_held.get() & !Button::Left.mask();
            store_ref.buttons_held.set(held);
            if held == 0 {
                *store_ref.button_target.borrow_mut() = None;
            }
            store_ref.frame_hook.set_gesture_active(false, window);
        }
        emit_event(
            cx,
            Some(window),
            EVENT_UP,
            session.session_id,
            session.tag,
            session.surface_id,
            session.surface_is_placed,
            event.position,
            modifier_state(event.modifiers),
            None,
        );
        cx.stop_propagation();
    });

    window.on_mouse_event(|event: &MouseDownEvent, phase, window, cx| {
        if phase != DispatchPhase::Capture || event.button != MouseButton::Left || !owns(window) {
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
pub(crate) fn start(window: &mut Window, cx: &mut App, session_id: u64, tag: Option<i32>) -> bool {
    let tag = tag.filter(|t| *t >= 0);
    let Some(store) = store_from(cx) else {
        return false;
    };

    let had_previous = if let Some(previous) = SESSION.with_borrow_mut(Option::take) {
        if let Some(store) = store_from(cx) {
            store.read(cx).frame_hook.set_gesture_active(false, window);
        }
        let modifiers = ModifierState::from_gpui(&window.modifiers());
        emit_event(
            cx,
            Some(window),
            EVENT_CANCEL,
            previous.session_id,
            previous.tag,
            previous.surface_id,
            previous.surface_is_placed,
            previous.last_position,
            modifiers,
            Some(CancelReason::Replaced),
        );
        true
    } else {
        false
    };

    let (surface_id, surface_is_placed, pointer, left_held) = {
        let store_ref = store.read(cx);
        let tree = store_ref.tree.borrow();
        let node_tag = tag.or_else(|| store_ref.active_touch_target.as_ref().map(|t| t.tag));
        let (surface_id, placed) = node_tag
            .and_then(|t| tree.nodes.get(&t))
            .map(|node| (node.surface_id, node.surface_is_placed()))
            .unwrap_or((APP_SURFACE_ID, false));
        let left_held = had_previous
            || (store_ref.buttons_held.get() & Button::Left.mask()) != 0
            || store_ref.active_touch_target.is_some();
        (surface_id, placed, store_ref.pointer.get(), left_held)
    };

    if !left_held {
        let modifiers = ModifierState::from_gpui(&window.modifiers());
        emit_event(
            cx,
            Some(window),
            EVENT_CANCEL,
            session_id,
            tag,
            surface_id,
            surface_is_placed,
            pointer,
            modifiers,
            Some(CancelReason::Lost),
        );
        return false;
    }

    crate::events::cancel_active_touch(window, cx, pointer);
    crate::component_drag::cancel(window, cx);
    crate::drag_drop::cancel(window, cx);
    crate::tooltip::dismiss(window, cx);

    let frame_hook = store.read(cx).frame_hook.clone();
    frame_hook.set_gesture_active(true, window);

    let escape_subscription = cx.intercept_keystrokes(|event, window, cx| {
        if event.keystroke.key == "escape" && cancel_with_reason(window, cx, CancelReason::Escape) {
            cx.stop_propagation();
        }
    });

    SESSION.with_borrow_mut(|slot| {
        *slot = Some(Session {
            session_id,
            tag,
            window: window.window_handle(),
            surface_id,
            surface_is_placed,
            last_position: pointer,
            _escape_subscription: Some(escape_subscription),
        });
    });

    true
}

/// Entry point for TurboModule calls running on the GPUI main thread without a
/// window borrow in scope.
pub(crate) fn start_from_app(cx: &mut App, session_id: u64, tag: Option<i32>) {
    let tag = tag.filter(|t| *t >= 0);
    let Some(store) = store_from(cx) else {
        return;
    };
    let (surface_id, surface_is_placed, window_handle, pointer) = {
        let store_ref = store.read(cx);
        let tree = store_ref.tree.borrow();
        let node_tag = tag.or_else(|| store_ref.active_touch_target.as_ref().map(|t| t.tag));
        let (surface_id, placed) = node_tag
            .and_then(|t| tree.nodes.get(&t))
            .map(|node| (node.surface_id, node.surface_is_placed()))
            .unwrap_or((APP_SURFACE_ID, false));
        let window_handle = store_ref.window_for(surface_id).unwrap_or(store_ref.window);
        (surface_id, placed, window_handle, store_ref.pointer.get())
    };
    if window_handle
        .update(cx, |_, window, cx| start(window, cx, session_id, tag))
        .is_err()
    {
        emit_event(
            cx,
            None,
            EVENT_CANCEL,
            session_id,
            tag,
            surface_id,
            surface_is_placed,
            pointer,
            ModifierState::none(),
            Some(CancelReason::Lost),
        );
    }
}

/// Ends capture without emitting an up or cancel event. When `session_id` is
/// supplied, ignores the request if a different session is active.
pub(crate) fn stop(cx: &mut App, session_id: Option<u64>) {
    let session = SESSION.with_borrow_mut(|slot| {
        let matches = slot
            .as_ref()
            .is_some_and(|current| session_id.is_none_or(|id| current.session_id == id));
        if matches {
            slot.take()
        } else {
            None
        }
    });
    if let Some(session) = session {
        let _ = session.window.update(cx, |_, window, cx| {
            if let Some(store) = store_from(cx) {
                store.read(cx).frame_hook.set_gesture_active(false, window);
            }
        });
    }
}

/// Cancels an active capture belonging to `window` when the window blurs.
pub(crate) fn cancel(window: &mut Window, cx: &mut App) -> bool {
    cancel_with_reason(window, cx, CancelReason::Blur)
}

fn cancel_with_reason(window: &mut Window, cx: &mut App, reason: CancelReason) -> bool {
    if !owns(window) {
        return false;
    }
    let Some(session) = SESSION.with_borrow_mut(Option::take) else {
        return false;
    };
    if let Some(store) = store_from(cx) {
        store.read(cx).frame_hook.set_gesture_active(false, window);
    }
    let modifiers = ModifierState::from_gpui(&window.modifiers());
    emit_event(
        cx,
        Some(window),
        EVENT_CANCEL,
        session.session_id,
        session.tag,
        session.surface_id,
        session.surface_is_placed,
        session.last_position,
        modifiers,
        Some(reason),
    );
    true
}

/// Drops any active session without emitting events, used when tearing down the
/// React instance.
pub(crate) fn clear() {
    SESSION.with_borrow_mut(Option::take);
}

#[allow(clippy::too_many_arguments)]
fn emit_event(
    cx: &App,
    window: Option<&mut Window>,
    event_name: &str,
    session_id: u64,
    tag: Option<i32>,
    surface_id: i32,
    surface_is_placed: bool,
    position: Point<Pixels>,
    modifiers: ModifierState,
    reason: Option<CancelReason>,
) {
    let Some(store) = store_from(cx) else {
        return;
    };
    let page = crate::events::window_to_page(surface_id, surface_is_placed, position);
    let mut payload = json!({
        "sessionId": session_id,
        "tag": tag,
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
    let store_ref = store.read(cx);
    store_ref
        .host
        .emit_device_event_json(event_name, &payload.to_string());
    if let Some(window) = window {
        store_ref.frame_hook.arm(window);
    }
}

#[cfg(test)]
mod tests {
    use crate::mount_harness::{apply_ops, op, store_with_root, Mouse};
    use crate::store::{ViewStore, APP_SURFACE_ID};
    use gpui::{AppContext as _, Entity, Keystroke, TestAppContext};
    use rn_gpui_sys::ffi::{MountKind, MountOp, RectF};

    fn view(
        tag: i32,
        parent: i32,
        index: i32,
        [x, y, w, h]: [f32; 4],
        change: impl FnOnce(&mut MountOp),
    ) -> [MountOp; 2] {
        let mut create = op(MountKind::Create, tag, -1, "View");
        create.frame = RectF { x, y, w, h };
        change(&mut create);
        let mut insert = op(MountKind::Insert, tag, parent, "View");
        insert.index = index;
        [create, insert]
    }

    fn mount(cx: &mut TestAppContext) -> (Entity<ViewStore>, Mouse, gpui::AnyWindowHandle) {
        let store = store_with_root(cx);
        crate::desktop::gpui_menu::set_menu_bar_visible(APP_SURFACE_ID as u32, false);
        apply_ops(
            cx,
            &store,
            vec![
                view(1, -1, 0, [0.0, 0.0, 200.0, 100.0], |_| {}),
                view(2, 1, 0, [10.0, 10.0, 50.0, 40.0], |_| {}),
                view(3, 1, 1, [70.0, 10.0, 50.0, 40.0], |_| {}),
                view(4, 1, 2, [130.0, 10.0, 60.0, 80.0], |op| {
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

    fn take_events(
        cx: &mut TestAppContext,
        store: &Entity<ViewStore>,
    ) -> Vec<(i32, String, serde_json::Value)> {
        cx.run_until_parked();
        cx.read_entity(store, |store, _| store.host.take_dispatched_events())
    }

    fn take_device_events(
        cx: &mut TestAppContext,
        store: &Entity<ViewStore>,
    ) -> Vec<(String, serde_json::Value)> {
        cx.run_until_parked();
        cx.read_entity(store, |store, _| store.host.take_device_json_events())
    }

    fn start_capture(
        cx: &mut TestAppContext,
        window: gpui::AnyWindowHandle,
        tag: Option<i32>,
    ) -> u64 {
        let id = super::next_session_id();
        window
            .update(cx, |_, window, app| super::start(window, app, id, tag))
            .unwrap();
        id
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
        take_device_events(cx, &store);

        let id = start_capture(cx, window, Some(2));
        assert!(super::active());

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
        // Release back over the source view (2).
        mouse.release(cx, 25.0, 25.0);

        assert!(!super::active());
        let view_events = take_events(cx, &store);
        assert!(
            !view_events.iter().any(|(_, name, _)| matches!(
                name.as_str(),
                "topTouchEnd"
                    | "topPointerUp"
                    | "topPointerEnter"
                    | "topPointerLeave"
                    | "topPointerOver"
                    | "topPointerOut"
                    | "topDragEnter"
                    | "topDragOver"
                    | "topDragLeave"
                    | "topDrop"
            )),
            "captured drag must not leak press, hover, or file-drop events: {view_events:?}"
        );

        let device_events = take_device_events(cx, &store);
        assert_eq!(device_events.len(), 3, "{device_events:?}");
        assert_eq!(device_events[0].0, "gpuiDesktop:pointerDragMove");
        assert_eq!(device_events[0].1["sessionId"], id);
        assert_eq!(device_events[0].1["tag"], 2);
        assert_eq!(device_events[0].1["x"], 90.0);
        assert_eq!(device_events[0].1["y"], 25.0);
        assert_eq!(device_events[1].0, "gpuiDesktop:pointerDragMove");
        assert_eq!(device_events[1].1["x"], 150.0);
        assert_eq!(device_events[1].1["y"], 40.0);
        assert_eq!(device_events[2].0, "gpuiDesktop:pointerDragUp");
        assert_eq!(device_events[2].1["sessionId"], id);
        assert_eq!(device_events[2].1["tag"], 2);
        assert_eq!(device_events[2].1["x"], 25.0);
        assert_eq!(device_events[2].1["y"], 25.0);
    }

    #[gpui::test]
    fn move_and_release_outside_window_bounds_still_deliver_and_end_capture(
        cx: &mut TestAppContext,
    ) {
        let (store, mouse, window) = mount(cx);

        mouse.press(cx, 20.0, 20.0);
        let id = start_capture(cx, window, Some(2));
        take_device_events(cx, &store);

        // Window size is 200 x 100.
        mouse.drag_to(cx, -25.0, 140.0);
        mouse.release(cx, 260.0, -10.0);

        assert!(!super::active());
        let device_events = take_device_events(cx, &store);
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
        assert!(take_device_events(cx, &store).is_empty());
    }

    #[gpui::test]
    fn window_blur_cancels_active_pointer_drag_capture(cx: &mut TestAppContext) {
        let (store, mouse, window) = mount(cx);

        mouse.press(cx, 20.0, 20.0);
        let id = start_capture(cx, window, Some(2));
        mouse.drag_to(cx, 90.0, 40.0);
        take_device_events(cx, &store);

        window
            .update(cx, |_, window, app| {
                crate::events::cancel_presses(window, app)
            })
            .unwrap();

        assert!(!super::active());
        let device_events = take_device_events(cx, &store);
        assert_eq!(device_events.len(), 1, "{device_events:?}");
        assert_eq!(device_events[0].0, "gpuiDesktop:pointerDragCancel");
        assert_eq!(device_events[0].1["sessionId"], id);
        assert_eq!(device_events[0].1["tag"], 2);
        assert_eq!(device_events[0].1["x"], 90.0);
        assert_eq!(device_events[0].1["y"], 40.0);
        assert_eq!(device_events[0].1["reason"], "blur");

        mouse.drag_to(cx, 110.0, 45.0);
        mouse.release(cx, 110.0, 45.0);
        assert!(take_device_events(cx, &store).is_empty());
    }

    #[gpui::test]
    fn escape_cancels_active_pointer_drag_capture(cx: &mut TestAppContext) {
        let (store, mouse, window) = mount(cx);

        mouse.press(cx, 20.0, 20.0);
        let id = start_capture(cx, window, Some(2));
        mouse.drag_to(cx, 75.0, 35.0);
        take_device_events(cx, &store);

        window
            .update(cx, |_, window, app| {
                window.dispatch_keystroke(Keystroke::parse("escape").unwrap(), app);
            })
            .unwrap();

        assert!(!super::active());
        let device_events = take_device_events(cx, &store);
        assert_eq!(device_events.len(), 1, "{device_events:?}");
        assert_eq!(device_events[0].0, "gpuiDesktop:pointerDragCancel");
        assert_eq!(device_events[0].1["sessionId"], id);
        assert_eq!(device_events[0].1["tag"], 2);
        assert_eq!(device_events[0].1["x"], 75.0);
        assert_eq!(device_events[0].1["y"], 35.0);
        assert_eq!(device_events[0].1["reason"], "escape");

        mouse.drag_to(cx, 100.0, 45.0);
        mouse.release(cx, 100.0, 45.0);
        assert!(take_device_events(cx, &store).is_empty());
    }

    #[gpui::test]
    fn lost_button_state_cancels_capture_cleanly(cx: &mut TestAppContext) {
        let (store, mouse, window) = mount(cx);

        // Starting when no primary button is held immediately cancels with reason "lost".
        let stale_id = start_capture(cx, window, Some(2));
        assert!(!super::active());
        let stale_events = take_device_events(cx, &store);
        assert_eq!(stale_events.len(), 1, "{stale_events:?}");
        assert_eq!(stale_events[0].0, "gpuiDesktop:pointerDragCancel");
        assert_eq!(stale_events[0].1["sessionId"], stale_id);
        assert_eq!(stale_events[0].1["reason"], "lost");

        // Button released out of sight -> next move with pressed_button == None cancels.
        mouse.press(cx, 20.0, 20.0);
        let id = start_capture(cx, window, Some(2));
        take_device_events(cx, &store);

        mouse.hover_to(cx, 80.0, 40.0);
        assert!(!super::active());
        let lost_events = take_device_events(cx, &store);
        assert_eq!(lost_events.len(), 1, "{lost_events:?}");
        assert_eq!(lost_events[0].0, "gpuiDesktop:pointerDragCancel");
        assert_eq!(lost_events[0].1["sessionId"], id);
        assert_eq!(lost_events[0].1["x"], 80.0);
        assert_eq!(lost_events[0].1["y"], 40.0);
        assert_eq!(lost_events[0].1["reason"], "lost");
    }

    #[gpui::test]
    fn stop_ends_matching_session_silently_without_emitting_cancel_or_up(cx: &mut TestAppContext) {
        let (store, mouse, window) = mount(cx);

        mouse.press(cx, 20.0, 20.0);
        let id = start_capture(cx, window, Some(2));
        take_device_events(cx, &store);

        // Mismatched session ID leaves capture active.
        cx.update(|app| super::stop(app, Some(id + 99)));
        assert!(super::active());

        // Matching session ID stops capture silently.
        cx.update(|app| super::stop(app, Some(id)));
        assert!(!super::active());
        assert!(take_device_events(cx, &store).is_empty());

        mouse.drag_to(cx, 90.0, 40.0);
        mouse.release(cx, 90.0, 40.0);
        assert!(take_device_events(cx, &store).is_empty());
    }
}
