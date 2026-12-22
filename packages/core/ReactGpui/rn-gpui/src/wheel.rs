use crate::events::{
    self, ModifierState, Target, POINTER_EVENTS_BOX_NONE, POINTER_EVENTS_BOX_ONLY,
    POINTER_EVENTS_NONE,
};
use crate::node_tree::NodeTree;
use crate::node_view::RNNode;
use crate::store::store_from;
use gpui::{
    point, px, AnyWindowHandle, App, AppContext as _, AsyncApp, DispatchPhase, PinchEvent,
    PlatformInput, Point, ScrollDelta, ScrollEvent, TouchPhase, Window,
};
use serde_json::{json, Value};
use std::{
    cell::RefCell,
    collections::VecDeque,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

const REPLY_TIMEOUT: Duration = Duration::from_millis(250);
const PINCH_DELTA_SCALE: f32 = 100.0;

#[derive(Clone)]
enum Wheel {
    Scroll(ScrollEvent),
    Pinch(PinchEvent),
}

impl Wheel {
    fn position(&self) -> Point<gpui::Pixels> {
        match self {
            Wheel::Scroll(event) => event.position,
            Wheel::Pinch(event) => event.position,
        }
    }
}

struct Queued {
    wheel: Wheel,
    momentum: bool,
    received: f64,
}

struct InFlight {
    id: u64,
    queued: Queued,
}

#[derive(Default)]
struct State {
    next_id: u64,
    in_flight: Option<InFlight>,
    queue: VecDeque<Queued>,
    replaying: bool,
    after_lift: bool,
    window: Option<AnyWindowHandle>,
    scroll_dispatch: Option<(AnyWindowHandle, Option<Vec<i32>>)>,
}

thread_local! {
    static STATE: RefCell<State> = RefCell::new(State::default());
}

fn epoch_ms() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0.0, |elapsed| elapsed.as_secs_f64() * 1000.0)
}

/// Whether an event is waiting for its handlers, which the test driver counts as work.
pub(crate) fn pending() -> bool {
    STATE.with_borrow(|state| state.in_flight.is_some() || !state.queue.is_empty())
}

/// Listens, before the views below it scroll, for the wheel and the pinch.
static LAST_SCROLL_MS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Whether a scroll event arrived within `within`, so a window is being
/// scrolled, momentum included.
pub(crate) fn scrolled_within(within: Duration) -> bool {
    let last = LAST_SCROLL_MS.load(std::sync::atomic::Ordering::Relaxed);
    last != 0 && epoch_ms() - (last as f64) < within.as_secs_f64() * 1000.0
}

pub(crate) fn install(window: &mut Window) {
    window.on_mouse_event(|event: &ScrollEvent, phase, window, cx| {
        if phase == DispatchPhase::Capture {
            LAST_SCROLL_MS.store(epoch_ms() as u64, std::sync::atomic::Ordering::Relaxed);
            note_scroll_delta(event, window.scale_factor());
            STATE.with_borrow_mut(|state| {
                state.scroll_dispatch = Some((window.window_handle(), None));
            });
            if intercept(Wheel::Scroll(event.clone()), window, cx) {
                cx.stop_propagation();
            }
        } else {
            STATE.with_borrow_mut(|state| {
                state.scroll_dispatch = None;
            });
        }
    });
    window.on_mouse_event(|event: &PinchEvent, phase, window, cx| {
        if phase == DispatchPhase::Capture && intercept(Wheel::Pinch(event.clone()), window, cx) {
            cx.stop_propagation();
        }
    });
}

fn intercept(wheel: Wheel, window: &mut Window, cx: &mut App) -> bool {
    if STATE.with_borrow(|state| state.replaying) {
        return false;
    }
    let busy = pending();
    if !busy && !any_handler(cx) {
        return false;
    }
    let momentum = STATE.with_borrow_mut(|state| {
        state.window = Some(window.window_handle());
        match &wheel {
            Wheel::Scroll(event) if is_precise(event) => match event.touch_phase {
                TouchPhase::Started => {
                    state.after_lift = false;
                    false
                }
                TouchPhase::Ended | TouchPhase::Cancelled => {
                    state.after_lift = true;
                    false
                }
                TouchPhase::Moved => state.after_lift,
            },
            _ => false,
        }
    });
    let queued = Queued {
        wheel,
        momentum,
        received: epoch_ms(),
    };
    if busy {
        STATE.with_borrow_mut(|state| state.queue.push_back(queued));
        return true;
    }
    match target_with_handler(window, cx, queued.wheel.position()) {
        Some(target) => {
            send(queued, target, window, cx);
            true
        }
        None => false,
    }
}

fn is_precise(event: &ScrollEvent) -> bool {
    matches!(event.delta, ScrollDelta::Pixels(_))
}

fn any_handler(cx: &App) -> bool {
    let Some(store) = store_from(cx) else {
        return false;
    };
    let store = store.read(cx);
    let tree = store.tree.borrow();
    tree.nodes.values().any(|node| node.view.on_wheel)
}

fn contains(node: &RNNode, page: Point<gpui::Pixels>) -> bool {
    let origin = node.absolute_origin();
    let frame = node.own_layout_frame_cached();
    let (scale_x, scale_y) = node.cumulative_scale();
    page.x >= origin.x
        && page.y >= origin.y
        && page.x < origin.x + px(frame.w * scale_x)
        && page.y < origin.y + px(frame.h * scale_y)
}

fn page_point_for(
    store: &crate::store::ViewStore,
    node: &RNNode,
    position: Point<gpui::Pixels>,
    cx: &App,
) -> Point<gpui::Pixels> {
    let zoom = crate::desktop::zoom::get(node.surface_id);
    if node.surface_is_placed() {
        return point(position.x / zoom, position.y / zoom);
    }
    let insets = crate::desktop::window_frame::insets_of(node.surface_id);
    let offset_x = insets.left;
    let has_menu_bar = store
        .roots
        .get(&node.surface_id)
        .is_some_and(|root| root.read(cx).menu_bar.is_some());
    let menu_bar = if has_menu_bar {
        crate::desktop::gpui_menu::menu_bar_inset_for_window_id(node.surface_id as u32)
    } else {
        0.0
    };
    let offset_y = menu_bar + insets.top;
    point(
        (position.x - px(offset_x)) / zoom,
        (position.y - px(offset_y)) / zoom,
    )
}

/// Top-down reverse-paint-order hit-test within a subtree, respecting
/// visibility, `pointerEvents`, clipping, and node transforms.
fn hit_test_node(tree: &NodeTree, tag: i32, page: Point<gpui::Pixels>) -> Option<i32> {
    let node = tree.nodes.get(&tag)?;
    if node.view.display_none || node.backface_hidden() {
        return None;
    }
    let pointer_events = node.view.pointer_events;
    if pointer_events == POINTER_EVENTS_NONE {
        return None;
    }
    let page = match node.gpui_transform(node.cumulative_scale()) {
        Some(matrix) => {
            let origin = node.absolute_origin();
            let about =
                gpui::TransformationMatrix::about(f32::from(origin.x), f32::from(origin.y), matrix);
            let inverse = about.inverse()?;
            inverse.transform_logical_point(page)
        }
        None => page,
    };
    let in_box = contains(node, page);
    if (node.view.overflow_hidden || node.scroll.is_some()) && !in_box {
        return None;
    }
    if pointer_events != POINTER_EVENTS_BOX_ONLY {
        for &child in node.children.iter().rev() {
            if let Some(hit) = hit_test_node(tree, child, page) {
                return Some(hit);
            }
        }
    }
    if pointer_events != POINTER_EVENTS_BOX_NONE && in_box {
        Some(tag)
    } else {
        None
    }
}

fn hit_test_roots(
    store: &crate::store::ViewStore,
    tree: &NodeTree,
    roots: &[i32],
    position: Point<gpui::Pixels>,
    cx: &App,
) -> Option<i32> {
    for &root_tag in roots.iter().rev() {
        let Some(node) = tree.nodes.get(&root_tag) else {
            continue;
        };
        let page = page_point_for(store, node, position, cx);
        if let Some(hit) = hit_test_node(tree, root_tag, page) {
            return Some(hit);
        }
    }
    None
}

static SCROLL_EVENTS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static SCROLL_EVENTS_WHOLE_PIXEL: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);

fn note_scroll_delta(event: &ScrollEvent, scale: f32) {
    use std::sync::atomic::Ordering::Relaxed;
    let ScrollDelta::Pixels(delta) = event.delta else {
        return;
    };
    SCROLL_EVENTS.fetch_add(1, Relaxed);
    let whole = |value: f32| ((value * scale) - (value * scale).round()).abs() < 0.001;
    if whole(f32::from(delta.x)) && whole(f32::from(delta.y)) {
        SCROLL_EVENTS_WHOLE_PIXEL.fetch_add(1, Relaxed);
    }
}

/// The precise scroll events seen since the last reset, and how many moved by a
/// whole number of device pixels on both axes.
pub(crate) fn scroll_delta_stats(reset: bool) -> (u64, u64) {
    use std::sync::atomic::Ordering::Relaxed;
    if reset {
        (
            SCROLL_EVENTS.swap(0, Relaxed),
            SCROLL_EVENTS_WHOLE_PIXEL.swap(0, Relaxed),
        )
    } else {
        (
            SCROLL_EVENTS.load(Relaxed),
            SCROLL_EVENTS_WHOLE_PIXEL.load(Relaxed),
        )
    }
}

static TARGET_AT_CALLS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static TARGET_AT_NANOS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// The calls to `target_at` and the time they took, in milliseconds, since the
/// last reset.
pub(crate) fn target_at_stats(reset: bool) -> (u64, f64) {
    use std::sync::atomic::Ordering::Relaxed;
    let (calls, nanos) = if reset {
        (
            TARGET_AT_CALLS.swap(0, Relaxed),
            TARGET_AT_NANOS.swap(0, Relaxed),
        )
    } else {
        (TARGET_AT_CALLS.load(Relaxed), TARGET_AT_NANOS.load(Relaxed))
    };
    (calls, nanos as f64 / 1_000_000.0)
}

/// The target under a window position, found from the nodes' frames, their
/// scroll offsets and the clips of their ancestors.
pub(crate) fn target_at(cx: &App, position: Point<gpui::Pixels>) -> Option<Target> {
    use std::sync::atomic::Ordering::Relaxed;
    let started = std::time::Instant::now();
    let target = find_target_in_window(None, cx, position);
    TARGET_AT_CALLS.fetch_add(1, Relaxed);
    TARGET_AT_NANOS.fetch_add(started.elapsed().as_nanos() as u64, Relaxed);
    target
}

/// Whether `tag` lies in the active pointer layer's ancestor chain for the
/// current wheel event at `position`. Prevents scrolling a background or
/// sibling container behind a modal/portal or floating overlay.
pub(crate) fn scroll_layer_contains(
    tag: i32,
    position: Point<gpui::Pixels>,
    window: &Window,
    cx: &App,
) -> bool {
    if store_from(cx).is_none() {
        return true;
    }
    let handle = window.window_handle();
    if let Some(contains) = STATE.with_borrow(|state| {
        let (active_window, cached) = state.scroll_dispatch.as_ref()?;
        if *active_window != handle {
            return None;
        }
        cached.as_ref().map(|chain| chain.contains(&tag))
    }) {
        return contains;
    }
    let chain = find_target_in_window(Some(handle), cx, position)
        .map(|target| target.chain)
        .unwrap_or_default();
    let contains = chain.contains(&tag);
    STATE.with_borrow_mut(|state| {
        if let Some((active_window, cached)) = state.scroll_dispatch.as_mut() {
            if *active_window == handle {
                *cached = Some(chain);
            }
        }
    });
    contains
}

fn find_target_in_window(
    window: Option<AnyWindowHandle>,
    cx: &App,
    position: Point<gpui::Pixels>,
) -> Option<Target> {
    let store = store_from(cx)?;
    let store = store.read(cx);
    let tree = store.tree.borrow();
    let overlay_host = store.overlay_host.read(cx);
    let check_overlay_host = window.is_none_or(|w| w == store.window);
    let mut checked_overlays = Vec::new();
    if check_overlay_host {
        // OverlayHost paints portals first and overlay surfaces on top.
        for surface_id in overlay_host.overlay_surfaces().rev() {
            checked_overlays.push(surface_id);
            if let Some(roots) = tree.root_tags.get(&surface_id) {
                if let Some(hit) = hit_test_roots(store, &tree, roots, position, cx) {
                    return events::target(&tree, hit);
                }
            }
        }
        for portal_tag in overlay_host.portal_tags().rev() {
            let Some(node) = tree.nodes.get(&portal_tag) else {
                continue;
            };
            let page = page_point_for(store, node, position, cx);
            if let Some(hit) = hit_test_node(&tree, portal_tag, page) {
                return events::target(&tree, hit);
            }
        }
    }
    let primary_surface_id = store.primary_surface_id;
    for (&surface_id, roots) in &tree.root_tags {
        if surface_id == primary_surface_id || checked_overlays.contains(&surface_id) {
            continue;
        }
        if window.is_some_and(|w| store.window_for(surface_id).is_some_and(|sw| sw != w)) {
            continue;
        }
        if let Some(hit) = hit_test_roots(store, &tree, roots, position, cx) {
            return events::target(&tree, hit);
        }
    }
    if !checked_overlays.contains(&primary_surface_id)
        && !window.is_some_and(|w| {
            store
                .window_for(primary_surface_id)
                .is_some_and(|sw| sw != w)
        })
    {
        if let Some(roots) = tree.root_tags.get(&primary_surface_id) {
            if let Some(hit) = hit_test_roots(store, &tree, roots, position, cx) {
                return events::target(&tree, hit);
            }
        }
    }
    None
}

fn target_with_handler(window: &Window, cx: &App, position: Point<gpui::Pixels>) -> Option<Target> {
    let store = store_from(cx)?;
    let target = find_target_in_window(Some(window.window_handle()), cx, position)?;
    let store = store.read(cx);
    let tree = store.tree.borrow();
    let wants = target
        .chain
        .iter()
        .any(|tag| tree.nodes.get(tag).is_some_and(|node| node.view.on_wheel));
    wants.then_some(target)
}

fn payload(queued: &Queued, target: &Target) -> Value {
    let position = target.page(queued.wheel.position());
    let location = target.local_position(position);
    let (x, y) = (f32::from(position.x), f32::from(position.y));
    let (modifiers, delta_x, delta_y, mode, trackpad, phase, momentum, pinch) = match &queued.wheel
    {
        Wheel::Scroll(event) => {
            let modifiers = ModifierState::from_gpui(&event.modifiers);
            let (mut delta_x, mut delta_y, mode, trackpad) = match event.delta {
                ScrollDelta::Pixels(delta) => (-f32::from(delta.x), -f32::from(delta.y), 0, true),
                ScrollDelta::Lines(delta) => (-delta.x, -delta.y, 1, false),
            };
            if !trackpad && modifiers.shift && delta_x == 0.0 {
                delta_x = delta_y;
                delta_y = 0.0;
            }
            let phase = if !trackpad {
                "none"
            } else if queued.momentum {
                "changed"
            } else {
                match event.touch_phase {
                    TouchPhase::Started => "began",
                    TouchPhase::Moved => "changed",
                    TouchPhase::Ended => "ended",
                    TouchPhase::Cancelled => "cancelled",
                }
            };
            (
                modifiers,
                delta_x,
                delta_y,
                mode,
                trackpad,
                phase,
                queued.momentum,
                false,
            )
        }
        Wheel::Pinch(event) => {
            let mut modifiers = ModifierState::from_gpui(&event.modifiers);
            modifiers.ctrl = true;
            let phase = match event.phase {
                TouchPhase::Started => "began",
                TouchPhase::Moved => "changed",
                TouchPhase::Ended => "ended",
                TouchPhase::Cancelled => "cancelled",
            };
            (
                modifiers,
                0.0,
                -event.delta * PINCH_DELTA_SCALE,
                0,
                true,
                phase,
                false,
                true,
            )
        }
    };
    json!({
        "target": target.tag,
        "deltaX": delta_x,
        "deltaY": delta_y,
        "deltaZ": 0.0,
        "deltaMode": mode,
        "isTrackpad": trackpad,
        "phase": phase,
        "momentum": momentum,
        "isPinch": pinch,
        "ctrlKey": modifiers.ctrl,
        "shiftKey": modifiers.shift,
        "altKey": modifiers.alt,
        "metaKey": modifiers.meta,
        "clientX": x,
        "clientY": y,
        "x": x,
        "y": y,
        "pageX": x,
        "pageY": y,
        "screenX": x,
        "screenY": y,
        "offsetX": f32::from(location.x),
        "offsetY": f32::from(location.y),
        "timestamp": queued.received,
    })
}

fn send(queued: Queued, target: Target, window: &mut Window, cx: &mut App) {
    let Some(store) = store_from(cx) else {
        replay(queued, window, cx);
        return;
    };
    let host = store.read(cx).host.clone();
    let body = payload(&queued, &target);
    let id = STATE.with_borrow_mut(|state| {
        state.next_id += 1;
        let id = state.next_id;
        state.in_flight = Some(InFlight { id, queued });
        id
    });
    host.dispatch_wheel(target.tag, id, &body);
    let handle = window.window_handle();
    cx.spawn(async move |cx| {
        cx.background_executor().timer(REPLY_TIMEOUT).await;
        let _ = cx.update_window(handle, |_, window, cx| finish(id, false, window, cx));
    })
    .detach();
}

/// The handlers of the wheel event `id` have run.
pub(crate) fn done(id: u64, prevented: bool, cx: &mut AsyncApp) {
    let Some(handle) = STATE.with_borrow(|state| state.window) else {
        return;
    };
    let _ = cx.update_window(handle, |_, window, cx| finish(id, prevented, window, cx));
}

fn finish(id: u64, prevented: bool, window: &mut Window, cx: &mut App) {
    let current = STATE.with_borrow_mut(|state| {
        if state
            .in_flight
            .as_ref()
            .is_some_and(|flight| flight.id == id)
        {
            state.in_flight.take()
        } else {
            None
        }
    });
    let Some(flight) = current else {
        return;
    };
    if !prevented {
        replay(flight.queued, window, cx);
    }
    loop {
        let Some(next) = STATE.with_borrow_mut(|state| state.queue.pop_front()) else {
            break;
        };
        match target_with_handler(window, cx, next.wheel.position()) {
            Some(target) => {
                send(next, target, window, cx);
                break;
            }
            None => replay(next, window, cx),
        }
    }
}

fn replay(queued: Queued, window: &mut Window, cx: &mut App) {
    let Wheel::Scroll(event) = queued.wheel else {
        return;
    };
    STATE.with_borrow_mut(|state| state.replaying = true);
    window.dispatch_event(PlatformInput::Scroll(event), cx);
    STATE.with_borrow_mut(|state| state.replaying = false);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::frame::FrameHook;
    use crate::host::Host;
    use crate::mount_harness::{apply_ops, op};
    use crate::store::{
        LayoutEventOwner, OverlayHost, StoreGlobal, SurfaceRootView, ViewStore, APP_SURFACE_ID,
    };
    use gpui::{point, size, Entity, TestAppContext};
    use rn_gpui_sys::ffi::{MountKind, MountOp, RectF};

    fn make_node(
        tag: i32,
        parent: i32,
        index: i32,
        component: &'static str,
        [x, y, w, h]: [f32; 4],
        change: impl FnOnce(&mut MountOp),
    ) -> [MountOp; 2] {
        let mut create = op(MountKind::Create, tag, -1, component);
        create.frame = RectF { x, y, w, h };
        change(&mut create);
        let mut insert = op(MountKind::Insert, tag, parent, component);
        insert.index = index;
        [create, insert]
    }

    fn mount_window(cx: &mut TestAppContext, ops: Vec<[MountOp; 2]>) -> (Entity<ViewStore>, Host) {
        crate::builtins::modal::register();
        let overlay_host = cx.new(|_| OverlayHost::new());
        let window = cx.open_window(size(px(500.0), px(400.0)), {
            let overlay_host = overlay_host.clone();
            move |_, _| SurfaceRootView::new(APP_SURFACE_ID).with_overlay_host(overlay_host)
        });
        let root = window.root(cx).expect("surface root exists");
        let host = Host::test_stub();
        let frame_hook = FrameHook::new(host.clone());
        let store = cx.new(|cx| {
            ViewStore::new(
                host.clone(),
                window,
                frame_hook,
                overlay_host,
                LayoutEventOwner::ShadowTree,
                cx,
            )
        });
        cx.update(|cx| cx.set_global(StoreGlobal(store.clone())));
        store.update(cx, |store, _| store.register_root(APP_SURFACE_ID, root));
        let flat: Vec<MountOp> = ops.into_iter().flatten().collect();
        apply_ops(cx, &store, flat);
        cx.update(|cx| {
            let _ = window.update(cx, |_, window, cx| window.draw(cx));
        });
        (store, host)
    }

    fn dispatch_wheel_at(
        cx: &mut TestAppContext,
        store: &Entity<ViewStore>,
        host: &Host,
        x: f32,
        y: f32,
    ) -> i32 {
        let window = store.read_with(cx, |store, _| store.window);
        cx.update(|cx| {
            let _ = window.update(cx, |_, window, cx| {
                window.dispatch_event(
                    PlatformInput::Scroll(ScrollEvent {
                        position: point(px(x), px(y)),
                        delta: ScrollDelta::Pixels(point(px(0.0), px(-10.0))),
                        modifiers: Default::default(),
                        touch_phase: TouchPhase::Moved,
                        source: gpui::ScrollSource::Pointer,
                    }),
                    cx,
                );
            });
        });
        STATE.with_borrow_mut(|state| {
            state.in_flight = None;
            state.queue.clear();
            state.after_lift = false;
            state.replaying = false;
        });
        let wheels = host.take_dispatched_wheels();
        assert_eq!(wheels.len(), 1, "expected one dispatched wheel event");
        wheels[0].0
    }

    #[gpui::test]
    fn visible_portal_wheel_beats_higher_sibling_background(cx: &mut TestAppContext) {
        let mut ops = vec![make_node(
            1,
            -1,
            0,
            "View",
            [0.0, 0.0, 500.0, 400.0],
            |_| {},
        )];
        for i in 0..10 {
            ops.push(make_node(
                100 + i,
                1,
                i,
                "View",
                [0.0, 0.0, 10.0, 10.0],
                |_| {},
            ));
        }
        ops.push(make_node(
            110,
            1,
            10,
            "View",
            [0.0, 0.0, 500.0, 400.0],
            |op| {
                op.view.on_wheel = true;
            },
        ));
        ops.push(make_node(
            200,
            1,
            0,
            "ModalHostView",
            [0.0, 0.0, 500.0, 400.0],
            |op| {
                op.extension_props_json = r#"{"visible":true}"#.into();
            },
        ));
        ops.push(make_node(
            201,
            200,
            0,
            "View",
            [0.0, 0.0, 500.0, 400.0],
            |op| {
                op.view.on_wheel = true;
            },
        ));

        let (store, host) = mount_window(cx, ops);
        let hit = dispatch_wheel_at(cx, &store, &host, 200.0, 150.0);
        assert_eq!(
            hit, 201,
            "visible portal canvas must win wheel hit-test over background sibling 10"
        );
    }

    #[gpui::test]
    fn stacked_portals_rank_topmost_first_and_preserve_sibling_order(cx: &mut TestAppContext) {
        let ops = vec![
            make_node(1, -1, 0, "View", [0.0, 0.0, 500.0, 400.0], |_| {}),
            make_node(10, 1, 0, "View", [0.0, 0.0, 500.0, 400.0], |op| {
                op.view.on_wheel = true;
            }),
            make_node(11, 1, 1, "View", [0.0, 0.0, 500.0, 400.0], |op| {
                op.view.on_wheel = true;
            }),
            make_node(200, 1, 0, "ModalHostView", [0.0, 0.0, 500.0, 400.0], |op| {
                op.extension_props_json = r#"{"visible":true}"#.into();
            }),
            make_node(201, 200, 0, "View", [0.0, 0.0, 500.0, 400.0], |op| {
                op.view.on_wheel = true;
            }),
            make_node(202, 200, 1, "View", [0.0, 0.0, 500.0, 400.0], |op| {
                op.view.on_wheel = true;
            }),
            make_node(300, 1, 0, "ModalHostView", [0.0, 0.0, 500.0, 400.0], |op| {
                op.extension_props_json = r#"{"visible":true}"#.into();
            }),
            make_node(301, 300, 0, "View", [0.0, 0.0, 500.0, 400.0], |op| {
                op.view.on_wheel = true;
            }),
        ];

        let (store, host) = mount_window(cx, ops);
        // Top-most portal (300) wins over lower portal (200) even though 200 has sibling 1.
        assert_eq!(dispatch_wheel_at(cx, &store, &host, 200.0, 150.0), 301);

        // Hiding top-most portal drops hit to lower portal's later sibling (202 > 201).
        let mut hide_top = op(MountKind::Update, 300, -1, "ModalHostView");
        hide_top.frame = RectF {
            x: 0.0,
            y: 0.0,
            w: 500.0,
            h: 400.0,
        };
        hide_top.extension_props_json = r#"{"visible":false}"#.into();
        apply_ops(cx, &store, vec![hide_top]);
        assert_eq!(dispatch_wheel_at(cx, &store, &host, 200.0, 150.0), 202);

        // Hiding lower portal drops hit to main surface's later sibling (11 > 10).
        let mut hide_bottom = op(MountKind::Update, 200, -1, "ModalHostView");
        hide_bottom.frame = RectF {
            x: 0.0,
            y: 0.0,
            w: 500.0,
            h: 400.0,
        };
        hide_bottom.extension_props_json = r#"{"visible":false}"#.into();
        apply_ops(cx, &store, vec![hide_bottom]);
        assert_eq!(dispatch_wheel_at(cx, &store, &host, 200.0, 150.0), 11);
    }

    #[gpui::test]
    fn wheel_hit_test_skips_pointer_events_none_and_box_none_overlays(cx: &mut TestAppContext) {
        let ops = vec![
            make_node(1, -1, 0, "View", [0.0, 0.0, 500.0, 400.0], |_| {}),
            make_node(10, 1, 0, "View", [0.0, 0.0, 500.0, 400.0], |op| {
                op.view.on_wheel = true;
            }),
            make_node(20, 1, 1, "View", [0.0, 0.0, 500.0, 400.0], |op| {
                op.view.pointer_events = crate::events::POINTER_EVENTS_BOX_NONE;
            }),
            make_node(21, 20, 0, "View", [0.0, 0.0, 200.0, 200.0], |op| {
                op.view.pointer_events = crate::events::POINTER_EVENTS_NONE;
            }),
            make_node(22, 20, 1, "View", [250.0, 0.0, 200.0, 200.0], |op| {
                op.view.on_wheel = true;
            }),
        ];

        let (store, host) = mount_window(cx, ops);
        assert_eq!(
            dispatch_wheel_at(cx, &store, &host, 100.0, 100.0),
            10,
            "pointerEvents=none overlay must not block wheel hit-test"
        );
        assert_eq!(
            dispatch_wheel_at(cx, &store, &host, 220.0, 300.0),
            10,
            "empty pointerEvents=box-none overlay must fall through to background"
        );
        assert_eq!(
            dispatch_wheel_at(cx, &store, &host, 300.0, 100.0),
            22,
            "interactive child inside box-none overlay must win wheel hit-test"
        );
    }
}
