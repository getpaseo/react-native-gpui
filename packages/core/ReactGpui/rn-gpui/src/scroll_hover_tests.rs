//! Real wheel and pointer input over mounted nodes: whether a scroll view keeps
//! its scroll layer, and what hover JS is told while nothing it is over changes.

use crate::events::POINTER_EVENTS_NONE;
use crate::extensions::{
    register_component_renderer, register_store_observer, store_handle, ComponentNode,
    ComponentRenderer, Decoration, StoreHandle, StoreObserver, TreeView,
};
use crate::mount_harness::{apply_ops, drag_events, op, store_with_root, Mouse};
use crate::node_view::SCROLL_IDLE;
use crate::store::{apply_animated_props, ViewStore, APP_SURFACE_ID};
use gpui::{
    point, px, AnyElement, App, AppContext as _, Entity, LayoutStats, PlatformInput, ScrollDelta,
    ScrollEvent, TestAppContext, Window,
};
use rn_gpui_sys::ffi::{AnimatedPropsFlat, MountBatch, MountKind, MountOp, RectF};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

const ROWS: i32 = 40;
const ROW_HEIGHT: f32 = 50.0;

/// A node and its insertion at `index` under `parent`.
fn node(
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

fn mount(cx: &mut TestAppContext, nodes: Vec<[MountOp; 2]>) -> Entity<ViewStore> {
    let store = store_with_root(cx);
    cx.update(|_| crate::desktop::gpui_menu::set_menu_bar_visible(APP_SURFACE_ID as u32, false));
    let window = store.read_with(cx, |store, _| store.window);
    cx.update_window(window, |_, window, _| window.set_scroll_layers(true))
        .unwrap();
    apply_ops(cx, &store, nodes.into_iter().flatten().collect());
    frame(cx, &store);
    store
}

/// The end of one display frame: what was deferred runs and the next frame's
/// callbacks fire. A test window draws as soon as something dirties it, so
/// drawing here as well would add a frame in which nothing scrolled.
fn frame(cx: &mut TestAppContext, store: &Entity<ViewStore>) {
    cx.run_until_parked();
    let window = store.read_with(cx, |store, _| store.window);
    cx.update_window(window, |_, window, cx| {
        window.simulate_next_frame(cx);
    })
    .unwrap();
    cx.run_until_parked();
}

fn wheel_input(x: f32, y: f32, by: f32) -> PlatformInput {
    PlatformInput::Scroll(ScrollEvent {
        position: point(px(x), px(y)),
        delta: ScrollDelta::Pixels(point(px(0.0), px(-by))),
        modifiers: Default::default(),
        touch_phase: gpui::TouchPhase::Moved,
        source: gpui::ScrollSource::Pointer,
    })
}

fn wheel(cx: &mut TestAppContext, store: &Entity<ViewStore>, x: f32, y: f32, by: f32) {
    let window = store.read_with(cx, |store, _| store.window);
    cx.update_window(window, |_, window, cx| {
        window.dispatch_event(wheel_input(x, y, by), cx);
    })
    .unwrap();
}

/// The events sent to JS since the last call, as `(tag, name)`.
fn events(cx: &mut TestAppContext, store: &Entity<ViewStore>) -> Vec<(i32, String)> {
    cx.run_until_parked();
    cx.read_entity(store, |store, _| store.host.take_dispatched_events())
        .into_iter()
        .map(|(tag, name, _)| (tag, name))
        .collect()
}

fn hover_edges(events: &[(i32, String)]) -> Vec<(i32, String)> {
    events
        .iter()
        .filter(|(_, name)| name == "topPointerEnter" || name == "topPointerLeave")
        .cloned()
        .collect()
}

/// A scroll view over the whole window with a row per 50 points, each holding
/// what `inside_row` adds under it.
fn scroll_view(throttle: f32, inside_row: impl Fn(i32) -> Vec<[MountOp; 2]>) -> Vec<[MountOp; 2]> {
    let content_height = ROWS as f32 * ROW_HEIGHT;
    let mut nodes = vec![
        node(1, -1, 0, "View", [0.0, 0.0, 200.0, 100.0], |_| {}),
        node(2, 1, 0, "ScrollView", [0.0, 0.0, 200.0, 100.0], |op| {
            op.extension_props_json = format!(
                r#"{{"contentWidth":200,"contentHeight":{content_height},"scrollEventThrottle":{throttle}}}"#
            );
            op.view.background_color = 0xff20_2020;
        }),
    ];
    for row in 0..ROWS {
        let tag = 100 + row * 10;
        nodes.push(node(
            tag,
            2,
            row,
            "View",
            [0.0, row as f32 * ROW_HEIGHT, 200.0, ROW_HEIGHT],
            |op| op.view.background_color = 0xff40_4040,
        ));
        nodes.extend(inside_row(tag));
    }
    nodes
}

/// Row actions that only show on hover: there, laid out and fully transparent.
fn hidden_actions(row: i32) -> Vec<[MountOp; 2]> {
    vec![
        node(row + 1, row, 0, "View", [150.0, 10.0, 40.0, 30.0], |op| {
            op.view.opacity = 0.0
        }),
        node(row + 2, row + 1, 0, "View", [0.0, 0.0, 40.0, 30.0], |op| {
            op.view.background_color = 0xffff_0000
        }),
    ]
}

#[gpui::test]
fn a_scroll_view_holding_invisible_containers_keeps_its_scroll_layer(cx: &mut TestAppContext) {
    let store = mount(cx, scroll_view(16.0, hidden_actions));
    for _ in 0..4 {
        wheel(cx, &store, 20.0, 20.0, 3.0);
        frame(cx, &store);
    }
    let root_before = store.read_with(cx, |store, cx| store.root_render_count(APP_SURFACE_ID, cx));
    for _ in 0..60 {
        wheel(cx, &store, 20.0, 20.0, 3.0);
        frame(cx, &store);
    }
    let offset_y = store.read_with(cx, |store, cx| store.node_scroll_offset(2, cx).y);
    let root_after = store.read_with(cx, |store, cx| store.root_render_count(APP_SURFACE_ID, cx));
    assert!((offset_y - 192.0).abs() < 1.0, "got offset_y={offset_y}");
    assert_eq!(
        root_after, root_before,
        "scrolling must not rerender surface root"
    );
}

/// What Fabric mounts after a scroll pauses: the scroll view as it was, carrying
/// the offset it was told.
fn echo_scroll_offset(cx: &mut TestAppContext, store: &Entity<ViewStore>, offset: f32) {
    let [mut update, _] = node(2, 1, 0, "ScrollView", [0.0, 0.0, 200.0, 100.0], |op| {
        op.extension_props_json = format!(
            r#"{{"contentWidth":200,"contentHeight":{},"scrollEventThrottle":16,"offsetX":0,"offsetY":{offset}}}"#,
            ROWS as f32 * ROW_HEIGHT
        );
        op.view.background_color = 0xff20_2020;
    });
    update.kind = MountKind::Update;
    let batch = MountBatch {
        surface_id: APP_SURFACE_ID,
        ops: vec![update],
        ..Default::default()
    };
    cx.update(|cx| crate::store::apply_mount_batch(store, batch, cx));
}

/// Stands in for a module that watches the tree, as navigation does.
struct Watcher;

impl StoreObserver for Watcher {
    fn on_mount(&self, _: &ComponentNode, _: &StoreHandle, _: &mut gpui::App) {}
    fn on_update(&self, _: &ComponentNode, _: &ComponentNode, _: &StoreHandle, _: &mut gpui::App) {}
    fn on_remove(&self, _: i32, _: &StoreHandle, _: &mut gpui::App) {}
}

#[gpui::test]
fn scrolling_again_after_a_pause_keeps_the_scroll_layer(cx: &mut TestAppContext) {
    let _exclusive = crate::extensions::exclusive_observers();
    register_store_observer(std::sync::Arc::new(Watcher));
    let store = mount(cx, scroll_view(16.0, |_| Vec::new()));
    let mut offset = 0.0;
    for _gesture in 0..4 {
        for _ in 0..10 {
            wheel(cx, &store, 20.0, 20.0, 3.0);
            frame(cx, &store);
            offset += 3.0;
        }
        std::thread::sleep(Duration::from_millis(120));
        cx.executor().advance_clock(Duration::from_millis(200));
        frame(cx, &store);
        let root_before =
            store.read_with(cx, |store, cx| store.root_render_count(APP_SURFACE_ID, cx));
        let scroll_before = store.read_with(cx, |store, cx| store.node_render_count(2, cx));
        echo_scroll_offset(cx, &store, offset);
        frame(cx, &store);
        let root_after =
            store.read_with(cx, |store, cx| store.root_render_count(APP_SURFACE_ID, cx));
        let scroll_after = store.read_with(cx, |store, cx| store.node_render_count(2, cx));
        assert_eq!(
            root_after, root_before,
            "scroll echo must not rerender surface root"
        );
        assert_eq!(
            scroll_after, scroll_before,
            "scroll echo must not rerender scroll view"
        );
    }

    let final_offset = store.read_with(cx, |store, cx| store.node_scroll_offset(2, cx).y);
    assert!(
        (final_offset - offset).abs() < 1.0,
        "got {final_offset} vs {offset}"
    );
}

#[gpui::test]
fn pointer_moves_over_a_pointer_events_none_overlay_keep_what_is_under_it_hovered(
    cx: &mut TestAppContext,
) {
    let full = [0.0, 0.0, 200.0, 100.0];
    let store = mount(
        cx,
        vec![
            node(1, -1, 0, "View", full, |_| {}),
            node(2, 1, 0, "View", full, |_| {}),
            node(90, 1, 1, "View", full, |op| {
                op.view.pointer_events = POINTER_EVENTS_NONE
            }),
            node(91, 90, 0, "View", full, |_| {}),
        ],
    );
    let mouse = Mouse::new(cx, &store);
    mouse.hover_to(cx, 20.0, 20.0);
    events(cx, &store);

    for x in 21..25 {
        mouse.hover_to(cx, x as f32, 20.0);
        let window = store.read_with(cx, |store, _| store.window);
        cx.update_window(window, |_, window, cx| {
            crate::events::retarget_hover(window, cx)
        })
        .unwrap();
    }

    let sent = events(cx, &store);
    assert_eq!(hover_edges(&sent), vec![], "{sent:?}");
}

#[gpui::test]
fn hover_follows_a_scroll_only_once_it_settles(cx: &mut TestAppContext) {
    let store = mount(cx, scroll_view(16.0, |_| Vec::new()));
    let mouse = Mouse::new(cx, &store);
    mouse.hover_to(cx, 20.0, 20.0);
    frame(cx, &store);
    assert_eq!(
        cx.read_entity(&store, |store, _| store.hovered.borrow().first().copied()),
        Some(100)
    );
    events(cx, &store);
    let store_changed = std::rc::Rc::new(std::cell::Cell::new(0));
    let _observer = cx.update(|cx| {
        let store_changed = store_changed.clone();
        cx.observe(&store, move |_, _| {
            store_changed.set(store_changed.get() + 1)
        })
    });

    // Past the first row and on, a frame apart, without settling in between,
    // staying below flick speed so the scroll stops where it ended.
    for _ in 0..30 {
        wheel(cx, &store, 20.0, 20.0, 4.0);
        cx.executor().advance_clock(Duration::from_millis(16));
        frame(cx, &store);
    }
    let during = events(cx, &store);
    assert_eq!(hover_edges(&during), vec![], "{during:?}");
    assert_eq!(store_changed.get(), 0, "scrolling updated the view store");

    cx.executor().advance_clock(Duration::from_millis(200));
    frame(cx, &store);
    frame(cx, &store);
    let settled = events(cx, &store);
    assert!(
        settled.contains(&(100, "topPointerLeave".into()))
            && settled.contains(&(120, "topPointerEnter".into())),
        "{settled:?}"
    );
}

#[gpui::test]
fn wheel_ticks_within_one_frame_send_one_scroll_event(cx: &mut TestAppContext) {
    let store = mount(cx, scroll_view(16.0, |_| Vec::new()));
    events(cx, &store);

    for _ in 0..4 {
        wheel(cx, &store, 20.0, 20.0, 5.0);
        cx.run_until_parked();
    }
    let sent = events(cx, &store);
    let scrolls = sent
        .iter()
        .filter(|(tag, name)| *tag == 2 && name == "topScroll")
        .count();
    assert_eq!(scrolls, 1, "{sent:?}");

    // The rest of the movement is reported once the frame is over.
    cx.executor().advance_clock(Duration::from_millis(17));
    frame(cx, &store);
    let later = events(cx, &store);
    assert!(later.contains(&(2, "topScroll".into())), "{later:?}");
}

/// A window that is hidden or offscreen may get no display frames.
#[gpui::test]
fn a_scroll_is_reported_to_its_end_in_a_window_that_gets_no_frames(cx: &mut TestAppContext) {
    let store = mount(cx, scroll_view(16.0, |_| Vec::new()));
    events(cx, &store);

    for _ in 0..4 {
        wheel(cx, &store, 20.0, 20.0, 5.0);
        cx.run_until_parked();
    }
    cx.executor().advance_clock(Duration::from_millis(100));
    cx.run_until_parked();

    let offsets: Vec<f64> = cx
        .read_entity(&store, |store, _| store.host.take_dispatched_events())
        .into_iter()
        .filter(|(tag, name, _)| *tag == 2 && name == "topScroll")
        .filter_map(|(_, _, payload)| payload["contentOffset"]["y"].as_f64())
        .collect();
    assert_eq!(offsets, vec![5.0, 20.0]);
}

/// A faded row with content, which only an offset the node applies itself can
/// scroll.
fn faded_content(row: i32) -> Vec<[MountOp; 2]> {
    vec![
        node(row + 1, row, 0, "View", [0.0, 0.0, 40.0, 30.0], |op| {
            op.view.opacity = 0.5
        }),
        node(row + 2, row + 1, 0, "View", [0.0, 0.0, 40.0, 30.0], |_| {}),
    ]
}

#[gpui::test]
fn a_scroll_view_that_offsets_its_own_content_still_reports_the_scroll(cx: &mut TestAppContext) {
    let store = mount(cx, scroll_view(16.0, faded_content));
    events(cx, &store);

    wheel(cx, &store, 20.0, 20.0, 20.0);
    cx.run_until_parked();

    let offsets: Vec<f64> = cx
        .read_entity(&store, |store, _| store.host.take_dispatched_events())
        .into_iter()
        .filter(|(tag, name, _)| *tag == 2 && name == "topScroll")
        .filter_map(|(_, _, payload)| payload["contentOffset"]["y"].as_f64())
        .collect();
    assert_eq!(offsets, vec![20.0]);
}

/// Flicks a list inside the first row of a scroll view whose rows hold what
/// `inside_row` adds, and asserts the scroll view around it stayed put.
fn flick_a_nested_list(cx: &mut TestAppContext, inside_row: fn(i32) -> Vec<[MountOp; 2]>) {
    let store = mount(
        cx,
        scroll_view(16.0, |row| {
            let mut nodes = inside_row(row);
            if row == 100 {
                let size = [0.0, 0.0, 200.0, ROW_HEIGHT];
                nodes.push(node(500, row, 1, "ScrollView", size, |op| {
                    op.extension_props_json =
                        r#"{"contentWidth":200,"contentHeight":2000,"scrollEventThrottle":16}"#
                            .into();
                }));
                nodes.push(node(501, 500, 0, "View", [0.0, 0.0, 200.0, 2000.0], |_| {}));
            }
            nodes
        }),
    );
    events(cx, &store);

    for _ in 0..4 {
        cx.executor().advance_clock(Duration::from_millis(15));
        wheel(cx, &store, 20.0, 20.0, 40.0);
        frame(cx, &store);
    }
    // Past the pause after which the flick is carried on.
    for _ in 0..10 {
        cx.executor().advance_clock(Duration::from_millis(16));
        frame(cx, &store);
    }

    let scrolled: std::collections::BTreeSet<_> = events(cx, &store)
        .into_iter()
        .filter(|(_, name)| name == "topScroll" || name == "topMomentumScrollBegin")
        .collect();
    // On macOS the system sends the momentum of a flick.
    let carried_on =
        (!cfg!(target_os = "macos")).then(|| (500, "topMomentumScrollBegin".to_owned()));
    assert_eq!(
        scrolled.into_iter().collect::<Vec<_>>(),
        carried_on
            .into_iter()
            .chain([(500, "topScroll".to_owned())])
            .collect::<Vec<_>>()
    );
}

#[gpui::test]
fn a_flick_in_a_nested_list_leaves_the_scroll_view_around_it(cx: &mut TestAppContext) {
    flick_a_nested_list(cx, |_| Vec::new());
}

#[gpui::test]
fn a_flick_in_a_nested_list_leaves_a_manual_offset_view_around_it(cx: &mut TestAppContext) {
    flick_a_nested_list(cx, faded_content);
}

/// The speed of a flick is read from when its events arrived, not from when
/// the scroll view gets to them.
#[cfg(not(target_os = "macos"))]
#[gpui::test]
fn a_flick_delivered_in_one_update_is_still_carried_on(cx: &mut TestAppContext) {
    let store = mount(cx, scroll_view(16.0, |_| Vec::new()));
    let window = store.read_with(cx, |store, _| store.window);
    events(cx, &store);

    let clock = cx.dispatcher.scheduler().clock();
    cx.update_window(window, |_, window, cx| {
        for _ in 0..4 {
            clock.advance(Duration::from_millis(15));
            window.dispatch_event(
                PlatformInput::Scroll(ScrollEvent {
                    position: point(px(20.0), px(20.0)),
                    delta: ScrollDelta::Pixels(point(px(0.0), px(-40.0))),
                    ..Default::default()
                }),
                cx,
            );
        }
    })
    .unwrap();
    cx.executor().advance_clock(Duration::from_millis(200));

    let sent = events(cx, &store);
    assert!(
        sent.contains(&(2, "topMomentumScrollBegin".into())),
        "{sent:?}"
    );
}

/// Flicks a scroll view and wakes what carries it on after each of `wakes` in
/// turn, in milliseconds. Returns how long it kept moving and how far.
#[cfg(not(target_os = "macos"))]
fn flick_woken_after(cx: &mut TestAppContext, wakes: &[u64]) -> (u64, f32) {
    let mut nodes = scroll_view(16.0, |_| Vec::new());
    // Without the rows: every draw counts toward the render benchmark's total,
    // which is shared by the tests running at the same time.
    nodes.truncate(2);
    let store = mount(cx, nodes);
    let offset = |cx: &mut TestAppContext| {
        store.read_with(cx, |store, cx| store.node_scroll_offset(2, cx).y)
    };
    events(cx, &store);

    for _ in 0..4 {
        cx.executor().advance_clock(Duration::from_millis(10));
        wheel(cx, &store, 20.0, 20.0, 20.0);
    }
    let began = (0..100).any(|_| {
        cx.executor().advance_clock(Duration::from_millis(1));
        frame(cx, &store);
        events(cx, &store).contains(&(2, "topMomentumScrollBegin".into()))
    });
    assert!(began, "the flick was not carried on");

    let clock = cx.dispatcher.scheduler().clock();
    let from = offset(cx);
    let (mut at, mut waited, mut moved_at) = (from, 0, 0);
    for &wake in wakes.iter().cycle() {
        // Moves the clock past the timer before anything can run it.
        clock.advance(Duration::from_millis(wake));
        frame(cx, &store);
        waited += wake;
        let now = offset(cx);
        if now != at {
            (at, moved_at) = (now, waited);
        } else if waited - moved_at > 1000 {
            break;
        }
    }
    (moved_at, at - from)
}

/// What carries a flick on can be woken late, by a coarse system timer or a
/// busy machine. The flick still takes as long and goes as far.
#[cfg(not(target_os = "macos"))]
#[gpui::test]
fn a_flick_woken_late_still_ends_on_time(cx: &mut TestAppContext) {
    let (on_time_ms, on_time_went) = flick_woken_after(cx, &[16]);
    // Windows wakes a 16 ms timer after 31, and a loaded machine later still.
    let (late_ms, late_went) = flick_woken_after(cx, &[31, 31, 31, 200]);

    assert!(
        late_ms.abs_diff(on_time_ms) <= 200,
        "moved for {late_ms} ms woken late, {on_time_ms} ms on time"
    );
    assert!(
        (late_went - on_time_went).abs() <= 2.0,
        "went {late_went} points woken late, {on_time_went} on time"
    );
}

/// A mouse-wheel tick is no part of a touchpad flick: what the touchpad moved
/// before and after it does not add up to one.
#[gpui::test]
fn scrolls_parted_by_a_wheel_tick_are_not_carried_on_as_a_flick(cx: &mut TestAppContext) {
    let store = mount(cx, scroll_view(16.0, |_| Vec::new()));
    let window = store.read_with(cx, |store, _| store.window);
    let tick = |cx: &mut TestAppContext| {
        cx.update_window(window, |_, window, cx| {
            window.dispatch_event(
                PlatformInput::Scroll(ScrollEvent {
                    position: point(px(20.0), px(20.0)),
                    delta: ScrollDelta::Lines(point(0.0, 0.0)),
                    ..Default::default()
                }),
                cx,
            );
        })
        .unwrap();
    };
    events(cx, &store);

    for _ in 0..4 {
        cx.executor().advance_clock(Duration::from_millis(15));
        tick(cx);
        wheel(cx, &store, 20.0, 20.0, 40.0);
    }
    cx.executor().advance_clock(Duration::from_millis(200));

    let carried: Vec<_> = events(cx, &store)
        .into_iter()
        .filter(|(_, name)| name == "topMomentumScrollBegin")
        .collect();
    assert_eq!(carried, Vec::<(i32, String)>::new());
}

/// Scrolls 60 frames of a layer already made, with `tick` run in the same frame
/// as each wheel event, and returns what the window did in them.
fn scroll_while(
    cx: &mut TestAppContext,
    store: &Entity<ViewStore>,
    mut tick: impl FnMut(&mut App, usize),
) -> LayoutStats {
    let window = store.read_with(cx, |store, _| store.window);
    for step in 0..64 {
        if step == 4 {
            cx.update_window(window, |_, window, _| window.reset_layout_stats())
                .unwrap();
        }
        cx.update(|cx| {
            tick(cx, step);
            cx.update_window(window, |_, window, cx| {
                window.dispatch_event(
                    PlatformInput::Scroll(ScrollEvent {
                        position: point(px(20.0), px(20.0)),
                        delta: ScrollDelta::Pixels(point(px(0.0), px(-3.0))),
                        modifiers: Default::default(),
                        touch_phase: gpui::TouchPhase::Moved,
                        source: gpui::ScrollSource::Pointer,
                    }),
                    cx,
                );
            })
            .unwrap();
        });
        frame(cx, store);
    }
    cx.update_window(window, |_, window, _| window.layout_stats())
        .unwrap()
}

fn assert_stayed_composited(stats: &LayoutStats) {
    assert_eq!(stats.layers_demoted, 0, "{stats:?}");
}

/// A scroll view with a view beside it that a native animation drives.
fn scroll_view_beside_a_spinner(
    inside_row: impl Fn(i32) -> Vec<[MountOp; 2]>,
) -> Vec<[MountOp; 2]> {
    let mut nodes = scroll_view(16.0, inside_row);
    nodes.extend([
        node(90, 1, 1, "View", [180.0, 80.0, 14.0, 14.0], |_| {}),
        node(91, 90, 0, "View", [0.0, 0.0, 14.0, 14.0], |op| {
            op.view.background_color = 0xff00_00ff
        }),
    ]);
    nodes
}

fn animated(tag: i32) -> AnimatedPropsFlat {
    AnimatedPropsFlat {
        tag,
        opacity: 1.0,
        has_opacity: false,
        transform: [0.0; 16],
        has_transform: false,
        reset_transform: false,
        background_color: 0,
        has_background_color: false,
        text_color: 0,
        has_text_color: false,
    }
}

/// The frame a spinner's native rotation is at on `step`.
fn rotated(tag: i32, step: usize) -> AnimatedPropsFlat {
    let (sin, cos) = (step as f32 * 0.3).sin_cos();
    let mut transform = [0.0; 16];
    [transform[0], transform[1], transform[4], transform[5]] = [cos, sin, -sin, cos];
    [transform[10], transform[15]] = [1.0, 1.0];
    AnimatedPropsFlat {
        transform,
        has_transform: true,
        ..animated(tag)
    }
}

/// The spinner's opacity and transform as its view holds them.
fn spinner(cx: &mut TestAppContext, store: &Entity<ViewStore>) -> (f32, Option<[f32; 16]>) {
    cx.read_entity(store, |store, _| {
        let tree = store.tree.borrow();
        let spinner = &tree.nodes[&90];
        (spinner.view.opacity, spinner.animated_transform())
    })
}

#[gpui::test]
fn an_animated_opacity_beside_a_scroll_view_keeps_its_scroll_layer(cx: &mut TestAppContext) {
    let store = mount(cx, scroll_view_beside_a_spinner(|_| Vec::new()));

    let stats = scroll_while(cx, &store, |cx, step| {
        let props = AnimatedPropsFlat {
            opacity: 0.2 + (step % 6) as f32 / 10.0,
            has_opacity: true,
            ..animated(90)
        };
        apply_animated_props(&store, &props, cx);
    });

    assert_eq!(spinner(cx, &store).0, 0.5, "the last tick applied");
    assert_stayed_composited(&stats);
}

#[gpui::test]
fn an_animated_rotation_beside_a_scroll_view_keeps_its_scroll_layer(cx: &mut TestAppContext) {
    let store = mount(cx, scroll_view_beside_a_spinner(|_| Vec::new()));

    let stats = scroll_while(cx, &store, |cx, step| {
        apply_animated_props(&store, &rotated(90, step), cx);
    });

    assert_eq!(
        spinner(cx, &store).1,
        Some(rotated(90, 63).transform),
        "the last tick applied"
    );
    assert_stayed_composited(&stats);
}

#[gpui::test]
fn a_commit_outside_a_scroll_view_keeps_its_scroll_layer(cx: &mut TestAppContext) {
    crate::builtins::image::register();
    // Built-in components with a renderer, directly in the scrolled content.
    let mut nodes = scroll_view_beside_a_spinner(|_| Vec::new());
    nodes.extend([
        node(80, 2, ROWS, "Image", [0.0, 0.0, 40.0, 30.0], |_| {}),
        node(
            81,
            2,
            ROWS + 1,
            "ScrollView",
            [50.0, 0.0, 40.0, 30.0],
            |_| {},
        ),
    ]);
    let store = mount(cx, nodes);

    let stats = scroll_while(cx, &store, |cx, step| {
        commit_beside_the_scroll_view(cx, &store, step)
    });

    assert_stayed_composited(&stats);
}

/// A React commit that changes only the view beside the scroll view.
fn commit_beside_the_scroll_view(cx: &mut App, store: &Entity<ViewStore>, step: usize) {
    let [mut update, _] = node(90, 1, 1, "View", [180.0, 80.0, 14.0, 14.0], |op| {
        op.view.background_color = 0xff00_0000 + step as u32
    });
    update.kind = MountKind::Update;
    let batch = MountBatch {
        surface_id: APP_SURFACE_ID,
        ops: vec![update],
        ..Default::default()
    };
    crate::store::apply_mount_batch(store, batch, cx);
}

/// A module's component that draws from its own node. Counts how often it is
/// drawn.
struct DrawsItsNode(Arc<AtomicUsize>);

impl ComponentRenderer for DrawsItsNode {
    fn render(&self, _: &ComponentNode, _: &mut Window, _: &mut App) -> Option<AnyElement> {
        None
    }

    fn content(&self, _: &ComponentNode, _: &mut Window, _: &mut App) -> Option<AnyElement> {
        self.0.fetch_add(1, Ordering::Relaxed);
        None
    }
}

#[gpui::test]
fn a_commit_elsewhere_does_not_redraw_module_components_in_a_scroll_view(cx: &mut TestAppContext) {
    let drawn = Arc::new(AtomicUsize::new(0));
    register_component_renderer("DrawsItsNode", Arc::new(DrawsItsNode(drawn.clone())));
    // Under a view in each row, as an icon or a message body sits.
    let rows = |row| {
        vec![
            node(row + 1, row, 0, "View", [0.0, 0.0, 40.0, 30.0], |_| {}),
            node(row + 2, row + 1, 0, "DrawsItsNode", [0.0; 4], |_| {}),
        ]
    };
    // What scrolling alone draws again, once the scroll layer is made.
    let drawn_while_scrolling = |cx: &mut TestAppContext, committing: bool| {
        let store = mount(cx, scroll_view_beside_a_spinner(rows));
        assert!(
            drawn.load(Ordering::Relaxed) > 0,
            "the components were drawn"
        );
        let stats = scroll_while(cx, &store, |cx, step| {
            if step == 4 {
                drawn.store(0, Ordering::Relaxed);
            }
            if committing {
                commit_beside_the_scroll_view(cx, &store, step);
            }
        });
        assert_stayed_composited(&stats);
        drawn.swap(0, Ordering::Relaxed)
    };

    let without_commits = drawn_while_scrolling(cx, false);

    assert_eq!(drawn_while_scrolling(cx, true), without_commits);
}

/// A module's component that draws its descendants itself. Records the width of
/// the shape two levels down.
struct DrawsItsShapes(Arc<AtomicUsize>);

impl ComponentRenderer for DrawsItsShapes {
    fn reads_children(&self) -> bool {
        true
    }

    fn render(&self, _: &ComponentNode, _: &mut Window, _: &mut App) -> Option<AnyElement> {
        None
    }

    fn content(&self, node: &ComponentNode, _: &mut Window, _: &mut App) -> Option<AnyElement> {
        let shape = node
            .children
            .first()
            .and_then(|group| group.children.first());
        if let Some(shape) = shape {
            self.0.store(shape.frame.w as usize, Ordering::Relaxed);
        }
        None
    }
}

#[gpui::test]
fn a_component_redraws_when_a_shape_under_it_changes(cx: &mut TestAppContext) {
    let width = Arc::new(AtomicUsize::new(0));
    register_component_renderer("DrawsItsShapes", Arc::new(DrawsItsShapes(width.clone())));
    let shape = |width| node(102, 101, 0, "View", [0.0, 0.0, width, 10.0], |_| {});
    let rows = |row| {
        if row != 100 {
            return Vec::new();
        }
        vec![
            node(
                1000,
                row,
                0,
                "DrawsItsShapes",
                [0.0, 0.0, 40.0, 30.0],
                |_| {},
            ),
            node(101, 1000, 0, "View", [0.0, 0.0, 40.0, 30.0], |_| {}),
            shape(10.0),
        ]
    };
    let store = mount(cx, scroll_view(16.0, rows));
    assert_eq!(width.load(Ordering::Relaxed), 10);

    let [mut update, _] = shape(20.0);
    update.kind = MountKind::Update;
    apply_ops(cx, &store, vec![update]);
    frame(cx, &store);

    assert_eq!(width.load(Ordering::Relaxed), 20);
}

/// Every way a native animation writes a node, `step` picking the value.
fn animated_writes(tag: i32, step: usize) -> [AnimatedPropsFlat; 4] {
    [
        AnimatedPropsFlat {
            opacity: 0.25 * step as f32,
            has_opacity: true,
            ..animated(tag)
        },
        rotated(tag, step),
        AnimatedPropsFlat {
            background_color: 0xff00_0000 + step as u32,
            has_background_color: true,
            ..animated(tag)
        },
        AnimatedPropsFlat {
            text_color: 0xff00_0000 + step as u32,
            has_text_color: true,
            ..animated(tag)
        },
    ]
}

#[gpui::test]
fn a_native_animation_notifies_a_view_only_when_a_value_changes(cx: &mut TestAppContext) {
    let store = mount(cx, scroll_view_beside_a_spinner(|_| Vec::new()));
    let root = cx.read_entity(&store, |store, _| store.roots[&APP_SURFACE_ID].clone());
    let notified = Arc::new(AtomicUsize::new(0));
    let _subscription = cx.update(|cx| {
        let notified = notified.clone();
        cx.observe(&root, move |_, _| {
            notified.fetch_add(1, Ordering::Relaxed);
        })
    });
    let notifications = |cx: &mut TestAppContext, props: &AnimatedPropsFlat| {
        cx.update(|cx| apply_animated_props(&store, props, cx));
        cx.run_until_parked();
        notified.swap(0, Ordering::Relaxed)
    };

    for (first, next) in animated_writes(90, 1).iter().zip(&animated_writes(90, 2)) {
        assert_eq!(notifications(cx, first), 1, "a first value");
        assert_eq!(notifications(cx, first), 0, "the value it already has");
        assert_eq!(notifications(cx, next), 1, "another value");
    }
    let reset = AnimatedPropsFlat {
        reset_transform: true,
        ..animated(90)
    };
    assert_eq!(notifications(cx, &reset), 1, "the transform is dropped");
    assert_eq!(notifications(cx, &reset), 0, "there is none to drop");
}

#[gpui::test]
fn a_held_animation_step_inside_a_scroll_view_keeps_its_scroll_layer(cx: &mut TestAppContext) {
    let rows = |row| {
        vec![node(
            row + 1,
            row,
            0,
            "View",
            [0.0, 0.0, 14.0, 14.0],
            |_| {},
        )]
    };
    let store = mount(cx, scroll_view(16.0, rows));

    // The driver ticks every frame and the clock holds one position.
    let stats = scroll_while(cx, &store, |cx, _| {
        apply_animated_props(&store, &rotated(101, 1), cx);
    });

    assert_stayed_composited(&stats);
}

/// A module's component that asks the store a question while it draws, which
/// makes its view depend on the store. Counts how often it is drawn.
struct ReadsStoreWhileDrawing(Arc<AtomicUsize>);

impl ComponentRenderer for ReadsStoreWhileDrawing {
    fn render(&self, _: &ComponentNode, _: &mut Window, cx: &mut App) -> Option<AnyElement> {
        self.0.fetch_add(1, Ordering::Relaxed);
        if let Some(handle) = store_handle(cx) {
            handle.animations_enabled(cx);
        }
        None
    }
}

#[gpui::test]
fn an_animation_does_not_redraw_rows_that_read_the_store(cx: &mut TestAppContext) {
    let drawn = Arc::new(AtomicUsize::new(0));
    register_component_renderer(
        "ReadsStoreWhileDrawing",
        Arc::new(ReadsStoreWhileDrawing(drawn.clone())),
    );
    let rows = |row| {
        vec![node(
            row + 1,
            row,
            0,
            "ReadsStoreWhileDrawing",
            [0.0, 0.0, 40.0, 30.0],
            |_| {},
        )]
    };

    let store = mount(cx, scroll_view_beside_a_spinner(rows));
    scroll_while(cx, &store, |_, _| {});
    let drawn_when_nothing_animates = drawn.swap(0, Ordering::Relaxed);
    assert!(drawn_when_nothing_animates > 0, "rows were drawn");

    let store = mount(cx, scroll_view_beside_a_spinner(rows));
    let stats = scroll_while(cx, &store, |cx, step| {
        apply_animated_props(&store, &rotated(90, step), cx);
    });

    assert_eq!(
        spinner(cx, &store).1,
        Some(rotated(90, 63).transform),
        "the last tick applied"
    );
    assert_eq!(
        drawn.load(Ordering::Relaxed),
        drawn_when_nothing_animates,
        "rows redrawn because the spinner beside them animated"
    );
    assert_stayed_composited(&stats);
}

/// A stack header's back button, as a module draws it: `decorate` records that
/// there is a screen to go back to, and `content` draws what was recorded.
#[derive(Default)]
struct BackButton {
    recorded: AtomicBool,
    drawn: AtomicBool,
}

struct StackHeader(Arc<BackButton>);

impl ComponentRenderer for StackHeader {
    // `content` draws what `decorate` recorded about other nodes.
    fn draws_from_node_alone(&self) -> bool {
        false
    }

    fn render(&self, _: &ComponentNode, _: &mut Window, _: &mut App) -> Option<AnyElement> {
        None
    }

    fn content(&self, _: &ComponentNode, _: &mut Window, _: &mut App) -> Option<AnyElement> {
        let recorded = self.0.recorded.load(Ordering::Relaxed);
        self.0.drawn.store(recorded, Ordering::Relaxed);
        None
    }

    fn decorate(&self, node: &ComponentNode, tree: &TreeView) -> Decoration {
        let stack = node
            .parent
            .and_then(|screen| tree.node(screen))
            .and_then(|screen| screen.parent);
        if let Some(stack) = stack {
            let stacked = tree.children(stack).len();
            self.0.recorded.store(stacked > 1, Ordering::Relaxed);
        }
        Decoration::default()
    }
}

#[gpui::test]
fn a_header_redraws_when_the_screen_beneath_it_goes(cx: &mut TestAppContext) {
    let button = Arc::new(BackButton::default());
    register_component_renderer("StackHeader", Arc::new(StackHeader(button.clone())));
    let screen = |tag, index| node(tag, 2, index, "View", [0.0, 0.0, 200.0, 100.0], |_| {});
    let store = mount(
        cx,
        vec![
            node(1, -1, 0, "View", [0.0, 0.0, 200.0, 100.0], |_| {}),
            node(2, 1, 0, "View", [0.0, 0.0, 200.0, 100.0], |_| {}),
            screen(3, 0),
            screen(4, 1),
            node(5, 4, 0, "StackHeader", [0.0, 0.0, 200.0, 40.0], |_| {}),
        ],
    );
    assert!(button.drawn.load(Ordering::Relaxed), "there is a way back");

    apply_ops(
        cx,
        &store,
        vec![
            op(MountKind::Remove, 3, 2, "View"),
            op(MountKind::Delete, 3, 2, "View"),
        ],
    );
    frame(cx, &store);

    assert!(
        !button.drawn.load(Ordering::Relaxed),
        "nothing to go back to"
    );
}

fn pinned_scroll_view(content_height: f32, pin_to_end: Option<bool>) -> Vec<[MountOp; 2]> {
    let pin_field = match pin_to_end {
        Some(value) => format!(r#","pinToEnd":{value}"#),
        None => String::new(),
    };
    let mut nodes = vec![
        node(1, -1, 0, "View", [0.0, 0.0, 200.0, 100.0], |_| {}),
        node(2, 1, 0, "ScrollView", [0.0, 0.0, 200.0, 100.0], |op| {
            op.extension_props_json = format!(
                r#"{{"contentWidth":200,"contentHeight":{content_height},"scrollEventThrottle":16{pin_field}}}"#
            );
            op.view.background_color = 0xff20_2020;
        }),
    ];
    let rows = (content_height / ROW_HEIGHT).ceil() as i32;
    for row in 0..rows {
        let tag = 100 + row * 10;
        nodes.push(node(
            tag,
            2,
            row,
            "View",
            [0.0, row as f32 * ROW_HEIGHT, 200.0, ROW_HEIGHT],
            |op| op.view.background_color = 0xff40_4040,
        ));
    }
    nodes
}

fn update_scroll_view(
    cx: &mut TestAppContext,
    store: &Entity<ViewStore>,
    content_height: f32,
    pin_to_end: Option<bool>,
) {
    let pin_field = match pin_to_end {
        Some(value) => format!(r#","pinToEnd":{value}"#),
        None => String::new(),
    };
    let [mut update, _] = node(2, 1, 0, "ScrollView", [0.0, 0.0, 200.0, 100.0], |op| {
        op.extension_props_json = format!(
            r#"{{"contentWidth":200,"contentHeight":{content_height},"scrollEventThrottle":16{pin_field}}}"#
        );
        op.view.background_color = 0xff20_2020;
        op.props_changed = true;
    });
    update.kind = MountKind::Update;
    apply_ops(cx, store, vec![update]);
    frame(cx, store);
}

fn scroll_events(
    cx: &mut TestAppContext,
    store: &Entity<ViewStore>,
) -> Vec<(i32, serde_json::Value)> {
    cx.run_until_parked();
    cx.read_entity(store, |store, _| store.host.take_dispatched_events())
        .into_iter()
        .filter(|(_, name, _)| name == "topScroll")
        .map(|(tag, _, payload)| (tag, payload))
        .collect()
}

#[gpui::test]
fn pin_to_end_paints_frame_1_at_bottom_without_intermediate_zero_frame(cx: &mut TestAppContext) {
    let content_height = ROWS as f32 * ROW_HEIGHT;
    let max_scroll_y = content_height - 100.0;
    let store = mount(cx, pinned_scroll_view(content_height, Some(true)));

    let offset = store.read_with(cx, |store, cx| store.node_scroll_offset(2, cx));
    assert!(
        (offset.y - max_scroll_y).abs() < 0.5,
        "Frame 1 must paint at max_scroll_y={max_scroll_y}, got y={}",
        offset.y
    );

    let first_row_renders = store.read_with(cx, |store, cx| store.node_render_count(100, cx));
    let last_row_tag = 100 + (ROWS - 1) * 10;
    let last_row_renders =
        store.read_with(cx, |store, cx| store.node_render_count(last_row_tag, cx));
    assert_eq!(
        first_row_renders, 0,
        "top row must be culled on Frame 1 (never painted at y=0)"
    );
    assert!(
        last_row_renders >= 1,
        "bottom row must be painted on Frame 1"
    );

    let dispatched = scroll_events(cx, &store);
    let last_y = dispatched
        .iter()
        .filter(|(tag, _)| *tag == 2)
        .filter_map(|(_, payload)| payload["contentOffset"]["y"].as_f64())
        .last();
    assert_eq!(
        last_y,
        Some(f64::from(max_scroll_y)),
        "onScroll must synchronize pinned offset to JS"
    );
}

#[gpui::test]
fn pin_to_end_follows_content_growth_and_shrink_while_pinned(cx: &mut TestAppContext) {
    let store = mount(cx, pinned_scroll_view(50.0, Some(true)));
    assert_eq!(
        store.read_with(cx, |store, cx| store.node_scroll_offset(2, cx).y),
        0.0
    );

    update_scroll_view(cx, &store, 800.0, Some(true));
    assert!(
        (store.read_with(cx, |store, cx| store.node_scroll_offset(2, cx).y) - 700.0).abs() < 0.5
    );

    update_scroll_view(cx, &store, 1500.0, Some(true));
    assert!(
        (store.read_with(cx, |store, cx| store.node_scroll_offset(2, cx).y) - 1400.0).abs() < 0.5
    );

    update_scroll_view(cx, &store, 900.0, Some(true));
    assert!(
        (store.read_with(cx, |store, cx| store.node_scroll_offset(2, cx).y) - 800.0).abs() < 0.5
    );
}

#[gpui::test]
fn pin_to_end_releases_on_user_wheel_scroll_up_and_does_not_snap_back(cx: &mut TestAppContext) {
    let store = mount(cx, pinned_scroll_view(2000.0, Some(true)));
    assert!(
        (store.read_with(cx, |store, cx| store.node_scroll_offset(2, cx).y) - 1900.0).abs() < 0.5
    );

    // Downward wheel bump while already at bottom must not disarm the pin.
    wheel(cx, &store, 20.0, 20.0, 40.0);
    frame(cx, &store);
    update_scroll_view(cx, &store, 2200.0, Some(true));
    assert!(
        (store.read_with(cx, |store, cx| store.node_scroll_offset(2, cx).y) - 2100.0).abs() < 0.5,
        "downward wheel at bottom must keep pin active"
    );

    // Upward wheel scroll immediately releases the pin.
    wheel(cx, &store, 20.0, 20.0, -60.0);
    frame(cx, &store);
    let after_scroll = store.read_with(cx, |store, cx| store.node_scroll_offset(2, cx).y);
    assert!(
        (after_scroll - 2040.0).abs() < 1.0,
        "expected upward wheel to land at ~2040, got {after_scroll}"
    );

    // Subsequent content growth must NOT snap back to the bottom.
    update_scroll_view(cx, &store, 2600.0, Some(true));
    let after_growth = store.read_with(cx, |store, cx| store.node_scroll_offset(2, cx).y);
    assert!(
        (after_growth - after_scroll).abs() < 1.0,
        "released pin must not snap back on growth: got {after_growth}, expected {after_scroll}"
    );
}

#[gpui::test]
fn pin_to_end_releases_on_explicit_scroll_to_and_rearms_on_false_to_true(cx: &mut TestAppContext) {
    let store = mount(cx, pinned_scroll_view(2000.0, Some(true)));
    assert!(
        (store.read_with(cx, |store, cx| store.node_scroll_offset(2, cx).y) - 1900.0).abs() < 0.5
    );

    // scrollToEnd while pinned keeps pin active.
    let tree = store.read_with(cx, |store, _| store.tree.clone());
    cx.update(|cx| {
        crate::node_view::scroll_command_by_tag(
            &tree,
            2,
            "scrollToEnd",
            &serde_json::json!([false]),
            cx,
        );
    });
    frame(cx, &store);
    update_scroll_view(cx, &store, 2200.0, Some(true));
    assert!(
        (store.read_with(cx, |store, cx| store.node_scroll_offset(2, cx).y) - 2100.0).abs() < 0.5,
        "scrollToEnd must not disarm an active pin"
    );

    // Explicit scrollTo releases the pin immediately.
    cx.update(|cx| {
        crate::node_view::scroll_command_by_tag(
            &tree,
            2,
            "scrollTo",
            &serde_json::json!([0, 300, false]),
            cx,
        );
    });
    frame(cx, &store);
    assert!(
        (store.read_with(cx, |store, cx| store.node_scroll_offset(2, cx).y) - 300.0).abs() < 0.5
    );

    update_scroll_view(cx, &store, 2600.0, Some(true));
    assert!(
        (store.read_with(cx, |store, cx| store.node_scroll_offset(2, cx).y) - 300.0).abs() < 0.5,
        "explicit scrollTo must release pin"
    );

    // Toggling pinToEnd false -> true re-arms and snaps to the new end.
    update_scroll_view(cx, &store, 2600.0, Some(false));
    assert!(
        (store.read_with(cx, |store, cx| store.node_scroll_offset(2, cx).y) - 300.0).abs() < 0.5
    );
    update_scroll_view(cx, &store, 2600.0, Some(true));
    assert!(
        (store.read_with(cx, |store, cx| store.node_scroll_offset(2, cx).y) - 2500.0).abs() < 0.5,
        "false -> true transition must re-arm and snap to end"
    );

    update_scroll_view(cx, &store, 2800.0, Some(true));
    assert!(
        (store.read_with(cx, |store, cx| store.node_scroll_offset(2, cx).y) - 2700.0).abs() < 0.5
    );
}

#[gpui::test]
fn default_scroll_view_without_pin_to_end_starts_at_zero(cx: &mut TestAppContext) {
    let store = mount(cx, pinned_scroll_view(2000.0, None));
    assert_eq!(
        store.read_with(cx, |store, cx| store.node_scroll_offset(2, cx).y),
        0.0
    );
    assert!(store.read_with(cx, |store, cx| store.node_render_count(100, cx)) >= 1);
    assert_eq!(
        store.read_with(cx, |store, cx| store.node_render_count(490, cx)),
        0
    );

    update_scroll_view(cx, &store, 2500.0, None);
    assert_eq!(
        store.read_with(cx, |store, cx| store.node_scroll_offset(2, cx).y),
        0.0
    );
}

#[gpui::test]
fn pin_to_end_works_on_horizontal_scroll_view(cx: &mut TestAppContext) {
    let store = mount(
        cx,
        vec![
            node(1, -1, 0, "View", [0.0, 0.0, 200.0, 100.0], |_| {}),
            node(2, 1, 0, "ScrollView", [0.0, 0.0, 200.0, 100.0], |op| {
                op.extension_props_json = r#"{"horizontal":true,"contentWidth":1000,"contentHeight":100,"pinToEnd":true}"#.to_string();
                op.view.background_color = 0xff20_2020;
            }),
        ],
    );
    let offset = store.read_with(cx, |store, cx| store.node_scroll_offset(2, cx));
    assert!(
        (offset.x - 800.0).abs() < 0.5 && offset.y.abs() < 0.5,
        "expected horizontal pin at (800, 0), got ({}, {})",
        offset.x,
        offset.y
    );
}

#[gpui::test]
fn pin_to_end_follows_viewport_resize_and_defers_while_trackpad_dragging(cx: &mut TestAppContext) {
    let store = mount(cx, pinned_scroll_view(2000.0, Some(true)));
    assert!(
        (store.read_with(cx, |store, cx| store.node_scroll_offset(2, cx).y) - 1900.0).abs() < 0.5
    );

    // Viewport grows taller (e.g. composer collapses): max_scroll shrinks from 1900 to 1800.
    let [mut resize, _] = node(2, 1, 0, "ScrollView", [0.0, 0.0, 200.0, 200.0], |op| {
        op.extension_props_json =
            r#"{"contentWidth":200,"contentHeight":2000,"scrollEventThrottle":16,"pinToEnd":true}"#
                .to_string();
        op.view.background_color = 0xff20_2020;
        op.props_changed = true;
    });
    resize.kind = MountKind::Update;
    apply_ops(cx, &store, vec![resize]);
    frame(cx, &store);
    assert!(
        (store.read_with(cx, |store, cx| store.node_scroll_offset(2, cx).y) - 1800.0).abs() < 0.5,
        "viewport resize while pinned must keep end aligned"
    );

    // Trackpad drag starts at the bottom (downward delta >= AXIS_LOCK_SLOP so the vertical axis
    // latches without moving off the end): content growth mid-drag must not yank the offset while
    // the user's fingers are on the trackpad.
    let window = store.read_with(cx, |store, _| store.window);
    cx.update_window(window, |_, window, cx| {
        window.dispatch_event(
            PlatformInput::Scroll(ScrollEvent {
                position: point(px(20.0), px(20.0)),
                delta: ScrollDelta::Pixels(point(px(0.0), px(-6.0))),
                modifiers: Default::default(),
                touch_phase: gpui::TouchPhase::Started,
                source: gpui::ScrollSource::Pointer,
            }),
            cx,
        );
    })
    .unwrap();
    frame(cx, &store);

    let [mut grow_mid_drag, _] = node(2, 1, 0, "ScrollView", [0.0, 0.0, 200.0, 200.0], |op| {
        op.extension_props_json =
            r#"{"contentWidth":200,"contentHeight":2300,"scrollEventThrottle":16,"pinToEnd":true}"#
                .to_string();
        op.view.background_color = 0xff20_2020;
        op.props_changed = true;
    });
    grow_mid_drag.kind = MountKind::Update;
    apply_ops(cx, &store, vec![grow_mid_drag]);
    frame(cx, &store);
    assert!(
        (store.read_with(cx, |store, cx| store.node_scroll_offset(2, cx).y) - 1800.0).abs() < 0.5,
        "content growth during active trackpad drag must not yank the scroll offset"
    );

    // Ending the gesture without scrolling away from the end lets the next layout re-sync to end.
    cx.update_window(window, |_, window, cx| {
        window.dispatch_event(
            PlatformInput::Scroll(ScrollEvent {
                position: point(px(20.0), px(20.0)),
                delta: ScrollDelta::Pixels(point(px(0.0), px(0.0))),
                modifiers: Default::default(),
                touch_phase: gpui::TouchPhase::Ended,
                source: gpui::ScrollSource::Pointer,
            }),
            cx,
        );
    })
    .unwrap();
    frame(cx, &store);

    let [mut grow_after_drag, _] = node(2, 1, 0, "ScrollView", [0.0, 0.0, 200.0, 200.0], |op| {
        op.extension_props_json =
            r#"{"contentWidth":200,"contentHeight":2400,"scrollEventThrottle":16,"pinToEnd":true}"#
                .to_string();
        op.view.background_color = 0xff20_2020;
        op.props_changed = true;
    });
    grow_after_drag.kind = MountKind::Update;
    apply_ops(cx, &store, vec![grow_after_drag]);
    frame(cx, &store);
    assert!(
        (store.read_with(cx, |store, cx| store.node_scroll_offset(2, cx).y) - 2200.0).abs() < 0.5,
        "ending a non-moving drag at the end must keep pin active"
    );
}

/// Rows a list holds before older ones arrive above them.
const LOADED_ROWS: i32 = 20;

fn list_scroll_view(rows: i32, offset: f32) -> [MountOp; 2] {
    let content_height = rows as f32 * ROW_HEIGHT;
    node(2, 1, 0, "ScrollView", [0.0, 0.0, 200.0, 100.0], |op| {
        op.extension_props_json = format!(
            r#"{{"contentWidth":200,"contentHeight":{content_height},"offsetY":{offset},"scrollEventThrottle":16,"maintainMinIndex":0}}"#
        );
    })
}

fn list_content(rows: i32) -> [MountOp; 2] {
    let size = [0.0, 0.0, 200.0, rows as f32 * ROW_HEIGHT];
    node(3, 2, 0, "View", size, |_| {})
}

fn list_row(tag: i32, index: i32) -> [MountOp; 2] {
    let top = index as f32 * ROW_HEIGHT;
    node(tag, 3, index, "View", [0.0, top, 200.0, ROW_HEIGHT], |_| {})
}

/// A list that keeps the reader's place, as `maintainVisibleContentPosition`
/// has it, scrolled to `offset`.
fn list(offset: f32) -> Vec<[MountOp; 2]> {
    let mut nodes = vec![
        node(1, -1, 0, "View", [0.0, 0.0, 200.0, 100.0], |_| {}),
        list_scroll_view(LOADED_ROWS, offset),
        list_content(LOADED_ROWS),
    ];
    nodes.extend((0..LOADED_ROWS).map(|row| list_row(100 + row, row)));
    nodes
}

/// The commit that puts `older` rows above the ones `list` mounted.
fn older_rows(older: i32) -> MountBatch {
    let update = |[mut op, _]: [MountOp; 2]| {
        op.kind = MountKind::Update;
        op
    };
    let rows = LOADED_ROWS + older;
    let mut ops = vec![
        update(list_scroll_view(rows, 0.0)),
        update(list_content(rows)),
    ];
    ops.extend((0..older).flat_map(|row| list_row(1000 + row, row)));
    ops.extend((0..LOADED_ROWS).map(|row| update(list_row(100 + row, older + row))));
    MountBatch {
        surface_id: APP_SURFACE_ID,
        ops,
        ..Default::default()
    }
}

#[gpui::test]
fn input_before_the_repaint_keeps_the_place_when_content_grows_above(cx: &mut TestAppContext) {
    let store = mount(cx, list(200.0));
    let window = store.read_with(cx, |store, _| store.window);
    scroll_events(cx, &store);

    // One update, so the wheel reaches the scroll view as it was last painted.
    cx.update(|cx| {
        store.update(cx, |store, cx| store.apply_batch(older_rows(60), cx));
        cx.update_window(window, |_, window, cx| {
            window.dispatch_event(wheel_input(20.0, 20.0, -40.0), cx);
        })
        .unwrap();
    });

    let offset = store.read_with(cx, |store, cx| store.node_scroll_offset(2, cx).y);
    let kept = 200.0 + 60.0 * ROW_HEIGHT - 40.0;
    assert_eq!(offset, kept);
    // Keeping the place reports an offset of its own; the wheel's is the last.
    let (tag, reported) = scroll_events(cx, &store).pop().expect("onScroll");
    assert_eq!(tag, 2);
    assert_eq!(reported["contentOffset"]["y"], kept);
    assert_eq!(reported["contentSize"]["height"], 80.0 * ROW_HEIGHT);
}

/// Wheel events close enough together to be a flick.
fn flick_wheel(cx: &mut TestAppContext, store: &Entity<ViewStore>, by: f32) {
    for _ in 0..3 {
        cx.executor().advance_clock(Duration::from_millis(13));
        wheel(cx, store, 20.0, 20.0, by);
    }
}

/// On macOS the system sends the momentum of a flick.
#[cfg(not(target_os = "macos"))]
#[gpui::test]
fn momentum_keeps_the_place_when_content_grows_above(cx: &mut TestAppContext) {
    let store = mount(cx, list(800.0));
    let carry = |cx: &mut TestAppContext| {
        cx.executor().advance_clock(Duration::from_millis(16));
        frame(cx, &store);
    };
    let offset = |cx: &mut TestAppContext| {
        store.read_with(cx, |store, cx| store.node_scroll_offset(2, cx).y)
    };
    flick_wheel(cx, &store, -40.0);
    let lifted = offset(cx);
    for _ in 0..5 {
        carry(cx);
    }
    let before = offset(cx);
    assert!(before < lifted, "no flick was carried on");

    cx.update(|cx| {
        store.update(cx, |store, cx| store.apply_batch(older_rows(60), cx));
    });
    frame(cx, &store);
    carry(cx);
    carry(cx);

    let after = offset(cx);
    let kept = before + 60.0 * ROW_HEIGHT;
    // Two ticks of the flick go less than 100.
    assert!(
        after < kept && after > kept - 100.0,
        "carried on from {before} should be just above {kept}, got {after}"
    );
}

/// What JS hears of a scroll once `ops` have taken away the scroll view while a
/// flick, a throttled report and a resting report are pending.
fn heard_after_unmounting(cx: &mut TestAppContext, ops: Vec<MountOp>) -> Vec<(i32, String)> {
    let store = mount(cx, list(200.0));
    flick_wheel(cx, &store, 40.0);
    events(cx, &store);
    apply_ops(cx, &store, ops);
    for _ in 0..20 {
        cx.executor().advance_clock(Duration::from_millis(16));
        frame(cx, &store);
    }
    let mut heard = events(cx, &store);
    heard.retain(|(_, name)| name.contains("Scroll"));
    heard
}

fn unmount_list() -> Vec<MountOp> {
    vec![
        op(MountKind::Remove, 2, 1, "ScrollView"),
        op(MountKind::Delete, 2, 1, "ScrollView"),
    ]
}

#[gpui::test]
fn an_unmounted_scroll_view_sends_nothing_still_pending(cx: &mut TestAppContext) {
    assert_eq!(heard_after_unmounting(cx, unmount_list()), []);
}

#[gpui::test]
fn a_scroll_view_reusing_a_tag_is_not_scrolled_by_the_one_before(cx: &mut TestAppContext) {
    let mut ops = unmount_list();
    ops.extend(list_scroll_view(LOADED_ROWS, 0.0));
    assert_eq!(heard_after_unmounting(cx, ops), []);
}

fn scroll_phase(
    cx: &mut TestAppContext,
    store: &Entity<ViewStore>,
    delta: ScrollDelta,
    touch_phase: gpui::TouchPhase,
) {
    let window = store.read_with(cx, |store, _| store.window);
    cx.update_window(window, |_, window, cx| {
        window.dispatch_event(
            PlatformInput::Scroll(ScrollEvent {
                position: point(px(20.0), px(20.0)),
                delta,
                modifiers: Default::default(),
                touch_phase,
                source: gpui::ScrollSource::Pointer,
            }),
            cx,
        );
    })
    .unwrap();
}

#[gpui::test]
fn resting_over_120ms_before_lifting_ends_drag(cx: &mut TestAppContext) {
    let store = mount(cx, scroll_view(16.0, |_| Vec::new()));
    events(cx, &store);

    scroll_phase(
        cx,
        &store,
        ScrollDelta::Pixels(point(px(0.0), px(-20.0))),
        gpui::TouchPhase::Started,
    );
    cx.executor()
        .advance_clock(SCROLL_IDLE + Duration::from_millis(80));
    frame(cx, &store);
    scroll_phase(
        cx,
        &store,
        ScrollDelta::Pixels(point(px(0.0), px(0.0))),
        gpui::TouchPhase::Ended,
    );
    frame(cx, &store);

    assert_eq!(
        drag_events(cx, &store),
        vec![
            (2, "topScrollBeginDrag".into()),
            (2, "topScrollEndDrag".into()),
        ]
    );
}

#[gpui::test]
fn cancelled_after_rest_ends_drag(cx: &mut TestAppContext) {
    let store = mount(cx, scroll_view(16.0, |_| Vec::new()));
    events(cx, &store);

    scroll_phase(
        cx,
        &store,
        ScrollDelta::Pixels(point(px(0.0), px(-20.0))),
        gpui::TouchPhase::Started,
    );
    cx.executor()
        .advance_clock(SCROLL_IDLE + Duration::from_millis(80));
    frame(cx, &store);
    scroll_phase(
        cx,
        &store,
        ScrollDelta::Pixels(point(px(0.0), px(0.0))),
        gpui::TouchPhase::Cancelled,
    );
    frame(cx, &store);

    assert_eq!(
        drag_events(cx, &store),
        vec![
            (2, "topScrollBeginDrag".into()),
            (2, "topScrollEndDrag".into()),
        ]
    );
}

#[gpui::test]
fn edge_clamped_rest_over_120ms_before_lifting_ends_drag(cx: &mut TestAppContext) {
    let store = mount(cx, scroll_view(16.0, |_| Vec::new()));
    events(cx, &store);

    // ScrollView starts at y = 0; positive delta clamps against the top edge.
    scroll_phase(
        cx,
        &store,
        ScrollDelta::Pixels(point(px(0.0), px(20.0))),
        gpui::TouchPhase::Started,
    );
    cx.executor()
        .advance_clock(SCROLL_IDLE + Duration::from_millis(80));
    frame(cx, &store);
    scroll_phase(
        cx,
        &store,
        ScrollDelta::Pixels(point(px(0.0), px(0.0))),
        gpui::TouchPhase::Ended,
    );
    frame(cx, &store);

    assert_eq!(
        drag_events(cx, &store),
        vec![
            (2, "topScrollBeginDrag".into()),
            (2, "topScrollEndDrag".into()),
        ]
    );
    assert_eq!(
        store.read_with(cx, |store, cx| store.node_scroll_offset(2, cx).y),
        0.0
    );
}

#[gpui::test]
fn wheel_notch_mid_drag_then_lift_ends_drag(cx: &mut TestAppContext) {
    let store = mount(cx, scroll_view(16.0, |_| Vec::new()));
    events(cx, &store);

    scroll_phase(
        cx,
        &store,
        ScrollDelta::Pixels(point(px(0.0), px(-20.0))),
        gpui::TouchPhase::Started,
    );
    scroll_phase(
        cx,
        &store,
        ScrollDelta::Lines(point(0.0, -1.0)),
        gpui::TouchPhase::Moved,
    );
    scroll_phase(
        cx,
        &store,
        ScrollDelta::Pixels(point(px(0.0), px(0.0))),
        gpui::TouchPhase::Ended,
    );
    frame(cx, &store);

    assert_eq!(
        drag_events(cx, &store),
        vec![
            (2, "topScrollBeginDrag".into()),
            (2, "topScrollEndDrag".into()),
        ]
    );
}

/// The momentum events sent to JS since the last call.
fn momentum_events(cx: &mut TestAppContext, store: &Entity<ViewStore>) -> Vec<&'static str> {
    events(cx, store)
        .into_iter()
        .filter_map(|(_, name)| match name.as_str() {
            "topMomentumScrollBegin" => Some("begin"),
            "topMomentumScrollEnd" => Some("end"),
            _ => None,
        })
        .collect()
}

fn offset_y(cx: &mut TestAppContext, store: &Entity<ViewStore>) -> f32 {
    store.read_with(cx, |store, cx| store.node_scroll_offset(2, cx).y)
}

/// Lets `ms` pass a display frame at a time.
fn pass(cx: &mut TestAppContext, store: &Entity<ViewStore>, ms: u64) {
    for _ in 0..ms.div_ceil(16) {
        cx.executor().advance_clock(Duration::from_millis(16));
        frame(cx, store);
    }
}

fn scroll_to(cx: &mut TestAppContext, store: &Entity<ViewStore>, y: f32) {
    let tree = store.read_with(cx, |store, _| store.tree.clone());
    cx.update(|cx| {
        crate::node_view::scroll_command_by_tag(
            &tree,
            2,
            "scrollTo",
            &serde_json::json!([0, y, false]),
            cx,
        );
    });
    frame(cx, store);
}

/// A scroll view whose flicks are over in about half a second, with `props`
/// added to its own.
#[cfg(not(target_os = "macos"))]
fn flickable_scroll_view(props: &str) -> Vec<[MountOp; 2]> {
    let mut nodes = scroll_view(16.0, |_| Vec::new());
    nodes[1][0].extension_props_json = format!(
        r#"{{"contentWidth":200,"contentHeight":2000,"scrollEventThrottle":16,"decelerationRate":"fast"{props}}}"#
    );
    nodes
}

/// A touchpad flick without gesture phases, as Linux sends it, up to where the
/// scroll view carries it on.
#[cfg(not(target_os = "macos"))]
fn flick(cx: &mut TestAppContext, store: &Entity<ViewStore>) {
    events(cx, store);
    for _ in 0..4 {
        cx.executor().advance_clock(Duration::from_millis(15));
        wheel(cx, store, 20.0, 20.0, 40.0);
        frame(cx, store);
    }
    pass(cx, store, 64);
    assert_eq!(momentum_events(cx, store), ["begin"]);
}

/// Passes frames until momentum end is sent, and returns the offset then.
#[cfg(not(target_os = "macos"))]
fn run_to_momentum_end(cx: &mut TestAppContext, store: &Entity<ViewStore>) -> f32 {
    for _ in 0..600 {
        pass(cx, store, 16);
        if momentum_events(cx, store) == ["end"] {
            return offset_y(cx, store);
        }
    }
    panic!("no momentum end");
}

#[cfg(not(target_os = "macos"))]
#[gpui::test]
fn a_flick_reports_momentum_end_once_it_stops(cx: &mut TestAppContext) {
    let store = mount(cx, flickable_scroll_view(""));
    flick(cx, &store);

    let ended_at = run_to_momentum_end(cx, &store);
    pass(cx, &store, 200);
    assert_eq!(offset_y(cx, &store), ended_at, "moved after momentum end");
    assert!(momentum_events(cx, &store).is_empty());
}

#[cfg(not(target_os = "macos"))]
#[gpui::test]
fn a_paging_flick_snaps_only_after_its_momentum_ends(cx: &mut TestAppContext) {
    let store = mount(cx, flickable_scroll_view(r#","pagingEnabled":true"#));
    flick(cx, &store);

    let ended_at = run_to_momentum_end(cx, &store);
    pass(cx, &store, 200);
    let rest = offset_y(cx, &store);
    let page = (rest / 100.0).round() * 100.0;
    assert!((rest - page).abs() < 0.5, "not on a page: {rest}");
    assert!(
        (rest - ended_at).abs() <= 50.0,
        "momentum ended at {ended_at}, the view went on to {rest}"
    );
    assert!(momentum_events(cx, &store).is_empty());
}

#[cfg(not(target_os = "macos"))]
#[gpui::test]
fn a_scroll_by_the_app_ends_the_momentum_of_a_flick(cx: &mut TestAppContext) {
    let store = mount(cx, flickable_scroll_view(""));
    flick(cx, &store);

    scroll_to(cx, &store, 1000.0);
    pass(cx, &store, 32);
    assert_eq!(momentum_events(cx, &store), ["end"]);
    pass(cx, &store, 200);
    assert_eq!(offset_y(cx, &store), 1000.0);
    assert!(momentum_events(cx, &store).is_empty());
}

#[cfg(not(target_os = "macos"))]
#[gpui::test]
fn scrolling_again_ends_the_momentum_of_a_flick_at_once(cx: &mut TestAppContext) {
    let store = mount(cx, flickable_scroll_view(""));
    flick(cx, &store);
    pass(cx, &store, 96);
    assert!(momentum_events(cx, &store).is_empty(), "still carried on");

    wheel(cx, &store, 20.0, 20.0, 40.0);
    assert_eq!(momentum_events(cx, &store), ["end"]);
    pass(cx, &store, 200);
    assert!(momentum_events(cx, &store).is_empty());
}

#[gpui::test]
fn a_scroll_by_the_app_leaves_the_momentum_of_the_system_to_end(cx: &mut TestAppContext) {
    use gpui::TouchPhase::{Ended, Moved, Started};
    let store = mount(cx, scroll_view(16.0, |_| Vec::new()));
    events(cx, &store);
    for (by, phase) in [
        (30.0, Started),
        (40.0, Moved),
        (0.0, Ended),
        (9.0, Moved),
        (8.0, Moved),
    ] {
        scroll_phase(
            cx,
            &store,
            ScrollDelta::Pixels(point(px(0.0), px(-by))),
            phase,
        );
        frame(cx, &store);
    }
    assert_eq!(momentum_events(cx, &store), ["begin"]);

    scroll_to(cx, &store, 1000.0);
    assert!(momentum_events(cx, &store).is_empty());
    pass(cx, &store, 500);
    assert_eq!(momentum_events(cx, &store), ["end"]);
}

/// A mouse wheel notch: two lines, 40 points down.
fn notch(cx: &mut TestAppContext, store: &Entity<ViewStore>) {
    scroll_phase(
        cx,
        store,
        ScrollDelta::Lines(point(0.0, -2.0)),
        gpui::TouchPhase::Moved,
    );
}

/// The scroll events sent to JS since the last call, with a run of `onScroll`
/// counted once. Any other event sent twice is listed twice.
fn scroll_sequence(cx: &mut TestAppContext, store: &Entity<ViewStore>) -> Vec<(i32, &'static str)> {
    let mut sequence: Vec<_> = events(cx, store)
        .into_iter()
        .filter_map(|(tag, name)| {
            let step = match name.as_str() {
                "topScrollBeginDrag" => "begin",
                "topScroll" => "scroll",
                "topScrollEndDrag" => "end",
                "topMomentumScrollBegin" => "momentum begin",
                "topMomentumScrollEnd" => "momentum end",
                _ => return None,
            };
            Some((tag, step))
        })
        .collect();
    sequence.dedup_by(|a, b| a == b && a.1 == "scroll");
    sequence
}

/// `scroll_sequence` without the `onScroll` reports.
fn scroll_edges(cx: &mut TestAppContext, store: &Entity<ViewStore>) -> Vec<(i32, &'static str)> {
    let mut sequence = scroll_sequence(cx, store);
    sequence.retain(|(_, step)| *step != "scroll");
    sequence
}

/// Lets a scroll view notice that the wheel stopped.
fn go_idle(cx: &mut TestAppContext, store: &Entity<ViewStore>) {
    cx.executor()
        .advance_clock(SCROLL_IDLE + Duration::from_millis(1));
    frame(cx, store);
}

fn assert_a_burst_is_one_drag(
    cx: &mut TestAppContext,
    scroll: fn(&mut TestAppContext, &Entity<ViewStore>),
) {
    let store = mount(cx, scroll_view(16.0, |_| Vec::new()));
    events(cx, &store);

    scroll(cx, &store);
    frame(cx, &store);
    assert_eq!(scroll_sequence(cx, &store), [(2, "begin"), (2, "scroll")]);
    for _ in 0..3 {
        cx.executor().advance_clock(Duration::from_millis(100));
        scroll(cx, &store);
        frame(cx, &store);
    }
    assert_eq!(scroll_edges(cx, &store), []);

    go_idle(cx, &store);
    assert_eq!(scroll_edges(cx, &store), [(2, "end")]);
    pass(cx, &store, 1000);
    assert_eq!(scroll_edges(cx, &store), []);
}

#[gpui::test]
fn a_mouse_wheel_burst_is_one_drag(cx: &mut TestAppContext) {
    assert_a_burst_is_one_drag(cx, notch);
}

#[gpui::test]
fn a_touchpad_burst_without_phases_is_one_drag(cx: &mut TestAppContext) {
    assert_a_burst_is_one_drag(cx, |cx, store| wheel(cx, store, 20.0, 20.0, 40.0));
}

#[gpui::test]
fn a_wheel_that_moves_nothing_is_not_a_drag(cx: &mut TestAppContext) {
    let store = mount(cx, scroll_view(16.0, |_| Vec::new()));
    events(cx, &store);

    wheel(cx, &store, 20.0, 20.0, -40.0);
    go_idle(cx, &store);
    assert_eq!(scroll_edges(cx, &store), []);
}

#[gpui::test]
fn a_scroll_by_the_app_is_not_a_drag(cx: &mut TestAppContext) {
    let store = mount(cx, pinned_scroll_view(2000.0, Some(true)));
    let tree = store.read_with(cx, |store, _| store.tree.clone());
    events(cx, &store);

    scroll_to(cx, &store, 300.0);
    go_idle(cx, &store);
    cx.update(|cx| {
        let to = serde_json::json!([0, 600, true]);
        crate::node_view::scroll_command_by_tag(&tree, 2, "scrollTo", &to, cx);
    });
    pass(cx, &store, 400);
    assert_eq!(offset_y(cx, &store), 600.0);
    update_scroll_view(cx, &store, 2000.0, Some(false));
    update_scroll_view(cx, &store, 2000.0, Some(true));
    update_scroll_view(cx, &store, 2400.0, Some(true));
    go_idle(cx, &store);
    assert_eq!(scroll_edges(cx, &store), []);
}

#[gpui::test]
fn a_scroll_by_the_app_inside_a_wheel_scroll_leaves_the_drag_to_end(cx: &mut TestAppContext) {
    let store = mount(cx, scroll_view(16.0, |_| Vec::new()));
    events(cx, &store);

    for _ in 0..2 {
        notch(cx, &store);
        frame(cx, &store);
        scroll_to(cx, &store, 300.0);
        go_idle(cx, &store);
        assert_eq!(scroll_edges(cx, &store), [(2, "begin"), (2, "end")]);
    }
}

#[cfg(not(target_os = "macos"))]
#[gpui::test]
fn a_flick_ends_its_drag_before_its_momentum(cx: &mut TestAppContext) {
    let store = mount(cx, flickable_scroll_view(""));
    events(cx, &store);

    flick_wheel(cx, &store, 40.0);
    pass(cx, &store, 200);
    assert_eq!(
        scroll_edges(cx, &store),
        [(2, "begin"), (2, "end"), (2, "momentum begin")]
    );
    let ended_at = (0..200).find_map(|_| {
        pass(cx, &store, 16);
        let edges = scroll_edges(cx, &store);
        (!edges.is_empty()).then(|| (edges, offset_y(cx, &store)))
    });
    pass(cx, &store, 500);
    let rest = offset_y(cx, &store);
    assert_eq!(ended_at, Some((vec![(2, "momentum end")], rest)));
    assert_eq!(scroll_edges(cx, &store), []);
}

#[gpui::test]
fn only_the_scroll_view_the_wheel_moves_reports_a_drag(cx: &mut TestAppContext) {
    // A list inside the fourth row, at its own start.
    let store = mount(
        cx,
        scroll_view(16.0, |row| {
            if row != 130 {
                return Vec::new();
            }
            let list = [0.0, 0.0, 200.0, ROW_HEIGHT];
            vec![
                node(500, row, 0, "ScrollView", list, |op| {
                    op.extension_props_json =
                        r#"{"contentWidth":200,"contentHeight":2000,"scrollEventThrottle":16}"#
                            .into();
                }),
                node(501, 500, 0, "View", [0.0, 0.0, 200.0, 2000.0], |_| {}),
            ]
        }),
    );
    scroll_to(cx, &store, 150.0);
    events(cx, &store);

    // Up over the list, which has nowhere to go: the view around it moves.
    wheel(cx, &store, 20.0, 20.0, -20.0);
    go_idle(cx, &store);
    assert_eq!(scroll_edges(cx, &store), [(2, "begin"), (2, "end")]);

    // Down over it, now 20 points lower: the list moves.
    wheel(cx, &store, 20.0, 40.0, 20.0);
    go_idle(cx, &store);
    assert_eq!(scroll_edges(cx, &store), [(500, "begin"), (500, "end")]);
}

/// The default bar of `scroll_view` over 2000 points of content: a 24 point
/// thumb at the top of the right edge.
const BAR_X: f32 = 195.0;

fn point_at_the_bar(cx: &mut TestAppContext, store: &Entity<ViewStore>, y: f32) -> Mouse {
    let mouse = Mouse::new(cx, store);
    mouse.hover_to(cx, BAR_X, y);
    events(cx, store);
    mouse
}

/// Presses the thumb and drags it down by `by`. The first move of a press is
/// what makes it a drag; the next one moves the thumb.
fn drag_thumb(cx: &mut TestAppContext, mouse: &Mouse, y: f32, by: f32) {
    mouse.press(cx, BAR_X, y);
    mouse.drag_to(cx, BAR_X, y + by / 2.0);
    mouse.drag_to(cx, BAR_X, y + by);
}

#[gpui::test]
fn a_thumb_drag_is_one_drag_until_the_release(cx: &mut TestAppContext) {
    let store = mount(cx, scroll_view(16.0, |_| Vec::new()));
    let mouse = point_at_the_bar(cx, &store, 10.0);

    drag_thumb(cx, &mouse, 10.0, 20.0);
    assert_eq!(scroll_sequence(cx, &store), [(2, "begin"), (2, "scroll")]);

    pass(cx, &store, 500);
    mouse.drag_to(cx, BAR_X, 40.0);
    pass(cx, &store, 500);
    assert_eq!(scroll_edges(cx, &store), [], "ended while held");

    mouse.release(cx, BAR_X, 40.0);
    assert_eq!(scroll_edges(cx, &store), [(2, "end")]);
    go_idle(cx, &store);
    assert_eq!(scroll_edges(cx, &store), []);
}

#[gpui::test]
fn a_thumb_held_past_the_auto_hide_delay_can_still_be_dragged_and_released(
    cx: &mut TestAppContext,
) {
    let mut nodes = scroll_view(16.0, |_| Vec::new());
    nodes.push(node(
        3,
        2,
        40,
        crate::builtins::desktop_scroll_bar::COMPONENT,
        [0.0; 4],
        |op| {
            op.extension_props_json = r#"{"visibility":"auto","autoHideDelay":0}"#.into();
        },
    ));
    let store = mount(cx, nodes);
    let mouse = point_at_the_bar(cx, &store, 10.0);

    drag_thumb(cx, &mouse, 10.0, 10.0);
    mouse.drag_to(cx, 100.0, 20.0);
    pass(cx, &store, 200);
    let held_at = offset_y(cx, &store);
    mouse.drag_to(cx, 100.0, 40.0);
    assert!(offset_y(cx, &store) > held_at, "the thumb was let go");
    pass(cx, &store, 200);
    mouse.release(cx, 100.0, 40.0);
    assert_eq!(scroll_edges(cx, &store), [(2, "begin"), (2, "end")]);
}

#[gpui::test]
fn a_thumb_drag_ends_when_the_content_no_longer_scrolls(cx: &mut TestAppContext) {
    let store = mount(cx, scroll_view(16.0, |_| Vec::new()));
    let mouse = point_at_the_bar(cx, &store, 10.0);

    drag_thumb(cx, &mouse, 10.0, 10.0);
    assert_eq!(scroll_edges(cx, &store), [(2, "begin")]);
    update_scroll_view(cx, &store, 50.0, None);
    frame(cx, &store);
    mouse.release(cx, BAR_X, 20.0);
    assert_eq!(scroll_edges(cx, &store), [(2, "end")]);
}

#[gpui::test]
fn a_track_press_is_one_drag(cx: &mut TestAppContext) {
    let store = mount(cx, scroll_view(16.0, |_| Vec::new()));
    let mouse = point_at_the_bar(cx, &store, 80.0);

    mouse.press(cx, BAR_X, 80.0);
    assert_eq!(
        scroll_sequence(cx, &store),
        [(2, "begin"), (2, "scroll"), (2, "end")]
    );
    mouse.release(cx, BAR_X, 80.0);
    go_idle(cx, &store);
    assert_eq!(scroll_edges(cx, &store), []);
}

#[gpui::test]
fn a_thumb_drag_right_after_a_wheel_scroll_carries_its_drag_on(cx: &mut TestAppContext) {
    let store = mount(cx, scroll_view(16.0, |_| Vec::new()));
    let mouse = point_at_the_bar(cx, &store, 10.0);

    notch(cx, &store);
    frame(cx, &store);
    drag_thumb(cx, &mouse, 10.0, 10.0);
    pass(cx, &store, 500);
    assert_eq!(scroll_edges(cx, &store), [(2, "begin")]);
    mouse.release(cx, BAR_X, 20.0);
    assert_eq!(scroll_edges(cx, &store), [(2, "end")]);
}

#[cfg(not(target_os = "macos"))]
#[gpui::test]
fn a_thumb_drag_stops_a_flick(cx: &mut TestAppContext) {
    let store = mount(cx, flickable_scroll_view(""));
    let mouse = point_at_the_bar(cx, &store, 80.0);
    flick(cx, &store);
    events(cx, &store);

    // The flick has brought the thumb to about 20 points down.
    drag_thumb(cx, &mouse, 20.0, 20.0);
    let held_at = offset_y(cx, &store);
    pass(cx, &store, 200);
    assert_eq!(offset_y(cx, &store), held_at, "the flick went on");
    mouse.release(cx, BAR_X, 40.0);
    assert_eq!(
        scroll_edges(cx, &store),
        [(2, "momentum end"), (2, "begin"), (2, "end")]
    );
}

/// Sends the events of a trackpad that has gesture phases, a frame apart.
fn gesture(cx: &mut TestAppContext, store: &Entity<ViewStore>, events: &[(f32, gpui::TouchPhase)]) {
    for &(by, phase) in events {
        let delta = ScrollDelta::Pixels(point(px(0.0), px(-by)));
        scroll_phase(cx, store, delta, phase);
        frame(cx, store);
    }
}

#[gpui::test]
fn a_gesture_with_phases_ends_the_drag_of_a_wheel_and_reports_its_own(cx: &mut TestAppContext) {
    use gpui::TouchPhase::{Ended, Moved, Started};
    let store = mount(cx, scroll_view(16.0, |_| Vec::new()));
    events(cx, &store);

    notch(cx, &store);
    let flick = [
        (30.0, Started),
        (40.0, Moved),
        (0.0, Ended),
        (3.0, Moved),
        (2.0, Moved),
    ];
    gesture(cx, &store, &flick);
    go_idle(cx, &store);
    assert_eq!(
        scroll_edges(cx, &store),
        [
            (2, "begin"),
            (2, "end"),
            (2, "begin"),
            (2, "end"),
            (2, "momentum begin"),
            (2, "momentum end")
        ]
    );
}

#[gpui::test]
fn a_gesture_with_phases_is_never_taken_for_a_wheel(cx: &mut TestAppContext) {
    use gpui::TouchPhase::{Ended, Moved, Started};
    let store = mount(cx, scroll_view(16.0, |_| Vec::new()));
    events(cx, &store);

    // The axis lock drops a first event this small, and the drag with it.
    gesture(cx, &store, &[(0.0, Started), (40.0, Moved), (0.0, Ended)]);
    go_idle(cx, &store);
    assert_eq!(offset_y(cx, &store), 40.0);
    assert_eq!(scroll_edges(cx, &store), []);
}

#[gpui::test]
fn a_press_and_keys_inside_a_wheel_scroll_reach_the_input_and_leave_the_drag_to_end(
    cx: &mut TestAppContext,
) {
    let store = mount(
        cx,
        scroll_view(16.0, |row| {
            if row != 110 {
                return Vec::new();
            }
            vec![node(
                111,
                row,
                0,
                "TextInput",
                [0.0, 0.0, 100.0, 40.0],
                |op| {
                    op.extension_props_json = r#"{"text":"","eventCount":0}"#.into();
                },
            )]
        }),
    );
    let window = store.read_with(cx, |store, _| store.window);
    cx.update_window(window, |_, window, _| window.activate_window())
        .unwrap();
    let mouse = Mouse::new(cx, &store);
    frame(cx, &store);
    events(cx, &store);

    // The tick brings the second row, and the input in it, under the pointer.
    wheel(cx, &store, 20.0, 20.0, 40.0);
    frame(cx, &store);
    mouse.press(cx, 20.0, 20.0);
    mouse.release(cx, 20.0, 20.0);
    frame(cx, &store);
    let focused = crate::store::test_support::focused_tag(cx, &store, window);
    assert_eq!(focused, Some(111), "the press must move focus to the input");
    for key in ["a", "enter"] {
        cx.update_window(window, |_, window, cx| {
            window.dispatch_keystroke(gpui::Keystroke::parse(key).unwrap(), cx);
        })
        .unwrap();
        frame(cx, &store);
    }
    let focused_after_submit = crate::store::test_support::focused_tag(cx, &store, window);

    let inside = events(cx, &store);
    let told = |tag: i32, name: &str| inside.iter().any(|(t, n)| *t == tag && n == name);
    for name in [
        "topTouchStart",
        "topPointerDown",
        "topTouchEnd",
        "topPointerUp",
        "topFocus",
        "topKeyPress",
        "topChange",
        "topSubmitEditing",
        "topBlur",
    ] {
        assert!(told(111, name), "no {name} for the input: {inside:?}");
    }
    assert_eq!(focused_after_submit, None, "submit must blur the input");
    assert!(told(2, "topScrollBeginDrag"), "{inside:?}");
    assert!(
        !told(2, "topScrollEndDrag"),
        "the press and keys were meant to land inside the scroll: {inside:?}"
    );

    go_idle(cx, &store);
    assert_eq!(scroll_edges(cx, &store), vec![(2, "end")]);
    go_idle(cx, &store);
    assert_eq!(scroll_edges(cx, &store), Vec::new());
}

fn disarm_frame_hook(cx: &mut TestAppContext, store: &Entity<ViewStore>) {
    let (hook, host) = store.read_with(cx, |store, _| {
        (store.frame_hook.clone(), store.host.clone())
    });
    hook.expire_activity();
    frame(cx, store);
    let before = host.frames_run();
    frame(cx, store);
    assert_eq!(host.frames_run(), before, "frame hook must be disarmed");
}

fn update_scroll_view_props(cx: &mut TestAppContext, store: &Entity<ViewStore>, json: &str) {
    let [mut update, _] = node(2, 1, 0, "ScrollView", [0.0, 0.0, 200.0, 100.0], |op| {
        op.extension_props_json = json.to_string();
        op.view.background_color = 0xff20_2020;
        op.props_changed = true;
    });
    update.kind = MountKind::Update;
    apply_ops(cx, store, vec![update]);
    frame(cx, store);
}

#[gpui::test]
fn releasing_a_held_thumb_after_frame_hook_disarms_rearms_it(cx: &mut TestAppContext) {
    let store = mount(cx, scroll_view(16.0, |_| Vec::new()));
    let mouse = point_at_the_bar(cx, &store, 10.0);

    drag_thumb(cx, &mouse, 10.0, 20.0);
    assert_eq!(scroll_edges(cx, &store), [(2, "begin")]);
    disarm_frame_hook(cx, &store);

    let host = store.read_with(cx, |store, _| store.host.clone());
    let frames_before = host.frames_run();
    mouse.release(cx, BAR_X, 30.0);
    assert_eq!(scroll_edges(cx, &store), [(2, "end")]);
    frame(cx, &store);
    assert!(
        host.frames_run() > frames_before,
        "releasing a held thumb must arm frame_hook so Fabric flushes topScrollEndDrag"
    );
}

#[gpui::test]
fn settling_a_wheel_drag_after_frame_hook_disarms_rearms_it(cx: &mut TestAppContext) {
    let store = mount(cx, scroll_view(16.0, |_| Vec::new()));
    events(cx, &store);

    notch(cx, &store);
    frame(cx, &store);
    assert_eq!(scroll_edges(cx, &store), [(2, "begin")]);
    disarm_frame_hook(cx, &store);

    let host = store.read_with(cx, |store, _| store.host.clone());
    let frames_before = host.frames_run();
    cx.executor()
        .advance_clock(SCROLL_IDLE + Duration::from_millis(1));
    cx.run_until_parked();
    assert_eq!(scroll_edges(cx, &store), [(2, "end")]);
    frame(cx, &store);
    assert!(
        host.frames_run() > frames_before,
        "settling a wheel drag must arm frame_hook so Fabric flushes topScrollEndDrag"
    );
}

#[gpui::test]
fn pin_to_end_defers_during_wheel_and_thumb_drags(cx: &mut TestAppContext) {
    let store = mount(cx, pinned_scroll_view(2000.0, Some(true)));
    assert!((offset_y(cx, &store) - 1900.0).abs() < 0.5);

    // Wheel scroll up opens a wheel drag and releases pinToEnd.
    wheel(cx, &store, 20.0, 20.0, -40.0);
    frame(cx, &store);
    let wheel_at = offset_y(cx, &store);
    assert!((wheel_at - 1860.0).abs() < 0.5);

    // Re-arming pinToEnd while the wheel drag is open must defer until settle.
    update_scroll_view(cx, &store, 2000.0, Some(false));
    update_scroll_view(cx, &store, 2300.0, Some(true));
    assert!(
        (offset_y(cx, &store) - wheel_at).abs() < 0.5,
        "pinToEnd must defer while a wheel drag is active, got {}",
        offset_y(cx, &store)
    );

    // Once the wheel drag settles, the next growth follows the end again.
    go_idle(cx, &store);
    update_scroll_view(cx, &store, 2400.0, Some(true));
    assert!(
        (offset_y(cx, &store) - 2300.0).abs() < 0.5,
        "pinToEnd must resume after the wheel drag settles, got {}",
        offset_y(cx, &store)
    );

    // Drag the scrollbar thumb up from the bottom while pinned.
    let mouse = point_at_the_bar(cx, &store, 90.0);
    drag_thumb(cx, &mouse, 90.0, -20.0);
    let thumb_at = offset_y(cx, &store);
    assert!(thumb_at < 2300.0);

    // Re-arming pinToEnd while the thumb is still held must defer until release.
    update_scroll_view(cx, &store, 2400.0, Some(false));
    update_scroll_view(cx, &store, 2600.0, Some(true));
    assert!(
        (offset_y(cx, &store) - thumb_at).abs() < 0.5,
        "pinToEnd must defer while a scrollbar drag is active, got {}",
        offset_y(cx, &store)
    );

    mouse.release(cx, BAR_X, 70.0);
    update_scroll_view(cx, &store, 2700.0, Some(true));
    assert!(
        (offset_y(cx, &store) - 2600.0).abs() < 0.5,
        "pinToEnd must resume after the scrollbar drag ends, got {}",
        offset_y(cx, &store)
    );
}

#[gpui::test]
fn a_stray_wheel_tick_while_holding_a_thumb_does_not_end_the_thumb_drag(cx: &mut TestAppContext) {
    let store = mount(cx, scroll_view(16.0, |_| Vec::new()));
    let mouse = point_at_the_bar(cx, &store, 10.0);

    drag_thumb(cx, &mouse, 10.0, 20.0);
    assert_eq!(scroll_edges(cx, &store), [(2, "begin")]);

    notch(cx, &store);
    pass(cx, &store, 500);
    assert_eq!(
        scroll_edges(cx, &store),
        [],
        "a stray wheel tick must not close a held scrollbar drag on idle"
    );

    mouse.release(cx, BAR_X, 30.0);
    assert_eq!(scroll_edges(cx, &store), [(2, "end")]);
    go_idle(cx, &store);
    assert_eq!(scroll_edges(cx, &store), []);
}

#[gpui::test]
fn a_thumb_drag_ends_when_the_indicator_is_hidden_mid_drag(cx: &mut TestAppContext) {
    let store = mount(cx, scroll_view(16.0, |_| Vec::new()));
    let mouse = point_at_the_bar(cx, &store, 10.0);

    drag_thumb(cx, &mouse, 10.0, 20.0);
    assert_eq!(scroll_edges(cx, &store), [(2, "begin")]);

    update_scroll_view_props(
        cx,
        &store,
        r#"{"contentWidth":200,"contentHeight":2000,"scrollEventThrottle":16,"indicator":false}"#,
    );
    assert_eq!(scroll_edges(cx, &store), [(2, "end")]);
    mouse.release(cx, BAR_X, 30.0);
    assert_eq!(scroll_edges(cx, &store), []);
}

#[gpui::test]
fn a_thumb_drag_ends_when_scroll_enabled_turns_false_mid_drag(cx: &mut TestAppContext) {
    let store = mount(cx, scroll_view(16.0, |_| Vec::new()));
    let mouse = point_at_the_bar(cx, &store, 10.0);

    drag_thumb(cx, &mouse, 10.0, 20.0);
    assert_eq!(scroll_edges(cx, &store), [(2, "begin")]);

    update_scroll_view_props(
        cx,
        &store,
        r#"{"contentWidth":200,"contentHeight":2000,"scrollEventThrottle":16,"enabled":false}"#,
    );
    assert_eq!(scroll_edges(cx, &store), [(2, "end")]);
    mouse.release(cx, BAR_X, 30.0);
    assert_eq!(scroll_edges(cx, &store), []);
}

#[gpui::test]
fn a_thumb_drag_ends_when_horizontal_flips_mid_drag(cx: &mut TestAppContext) {
    let store = mount(cx, scroll_view(16.0, |_| Vec::new()));
    let mouse = point_at_the_bar(cx, &store, 10.0);

    drag_thumb(cx, &mouse, 10.0, 20.0);
    assert_eq!(scroll_edges(cx, &store), [(2, "begin")]);

    update_scroll_view_props(
        cx,
        &store,
        r#"{"contentWidth":2000,"contentHeight":100,"scrollEventThrottle":16,"horizontal":true}"#,
    );
    assert_eq!(scroll_edges(cx, &store), [(2, "end")]);
    mouse.release(cx, BAR_X, 30.0);
    assert_eq!(scroll_edges(cx, &store), []);
}

#[gpui::test]
fn a_thumb_drag_ends_when_scrollbar_interactivity_turns_false_mid_drag(cx: &mut TestAppContext) {
    let mut nodes = scroll_view(16.0, |_| Vec::new());
    nodes.push(node(
        3,
        2,
        40,
        crate::builtins::desktop_scroll_bar::COMPONENT,
        [0.0; 4],
        |op| {
            op.extension_props_json = r#"{"visibility":"always","interactive":true}"#.into();
        },
    ));
    let store = mount(cx, nodes);
    let mouse = point_at_the_bar(cx, &store, 10.0);

    drag_thumb(cx, &mouse, 10.0, 20.0);
    assert_eq!(scroll_edges(cx, &store), [(2, "begin")]);

    let [mut update_bar, _] = node(
        3,
        2,
        40,
        crate::builtins::desktop_scroll_bar::COMPONENT,
        [0.0; 4],
        |op| {
            op.extension_props_json = r#"{"visibility":"always","interactive":false}"#.into();
            op.props_changed = true;
        },
    );
    update_bar.kind = MountKind::Update;
    apply_ops(cx, &store, vec![update_bar]);
    frame(cx, &store);
    assert_eq!(scroll_edges(cx, &store), [(2, "end")]);
    mouse.release(cx, BAR_X, 30.0);
    assert_eq!(scroll_edges(cx, &store), []);
}

#[gpui::test]
fn losing_overflow_mid_thumb_drag_does_not_reveal_the_indicator(cx: &mut TestAppContext) {
    let mut nodes = scroll_view(16.0, |_| Vec::new());
    nodes.push(node(
        3,
        2,
        40,
        crate::builtins::desktop_scroll_bar::COMPONENT,
        [0.0; 4],
        |op| {
            op.extension_props_json = r#"{"visibility":"hover","autoHideDelay":500}"#.into();
        },
    ));
    let store = mount(cx, nodes);
    let mouse = point_at_the_bar(cx, &store, 10.0);

    drag_thumb(cx, &mouse, 10.0, 10.0);
    mouse.drag_to(cx, 100.0, 20.0);
    // Let visible_until from drag_to expire while the thumb is held off the strip.
    cx.executor().advance_clock(Duration::from_millis(550));
    frame(cx, &store);
    assert_eq!(scroll_edges(cx, &store), [(2, "begin")]);

    // Shrink content so the thumb disappears mid-drag.
    update_scroll_view(cx, &store, 50.0, None);
    assert_eq!(scroll_edges(cx, &store), [(2, "end")]);

    // Restoring overflow without user input must not show a freshly revealed thumb.
    update_scroll_view(cx, &store, 2000.0, None);
    let shown = store.read_with(cx, |store, cx| {
        store
            .tree
            .borrow()
            .nodes
            .get(&2)
            .is_some_and(|node| node.scroll_indicator_shown(cx))
    });
    assert!(
        !shown,
        "ending a drag from ScrollIndicator::render must not call reveal()"
    );
}

#[gpui::test]
fn a_thumb_drag_ends_when_released_while_the_scroll_view_is_hidden(cx: &mut TestAppContext) {
    let store = mount(cx, pinned_scroll_view(2000.0, Some(true)));
    let mouse = point_at_the_bar(cx, &store, 90.0);

    drag_thumb(cx, &mouse, 90.0, -20.0);
    assert_eq!(scroll_edges(cx, &store), [(2, "begin")]);

    // Hide the enclosing view (display: "none"), removing the scrollbar from the scene.
    let [mut hide, _] = node(1, -1, 0, "View", [0.0, 0.0, 200.0, 100.0], |op| {
        op.view.display_none = true;
        op.props_changed = true;
    });
    hide.kind = MountKind::Update;
    apply_ops(cx, &store, vec![hide]);
    frame(cx, &store);
    disarm_frame_hook(cx, &store);

    let host = store.read_with(cx, |store, _| store.host.clone());
    let frames_before = host.frames_run();
    mouse.release(cx, BAR_X, 70.0);
    assert_eq!(
        scroll_edges(cx, &store),
        [(2, "end")],
        "releasing the button while hidden must still end the scrollbar drag"
    );
    frame(cx, &store);
    assert!(
        host.frames_run() > frames_before,
        "releasing a hidden scrollbar drag must arm frame_hook"
    );

    // Show the enclosing view again and verify wheel, thumb drag, and pinToEnd work normally.
    let [mut show, _] = node(1, -1, 0, "View", [0.0, 0.0, 200.0, 100.0], |op| {
        op.view.display_none = false;
        op.props_changed = true;
    });
    show.kind = MountKind::Update;
    apply_ops(cx, &store, vec![show]);
    frame(cx, &store);
    events(cx, &store);

    // Wheel scroll must report begin and end normally.
    notch(cx, &store);
    go_idle(cx, &store);
    assert_eq!(scroll_edges(cx, &store), [(2, "begin"), (2, "end")]);

    // Re-arming pinToEnd must not be wedged by the ended scrollbar drag.
    update_scroll_view(cx, &store, 2000.0, Some(false));
    update_scroll_view(cx, &store, 2300.0, Some(true));
    assert!(
        (offset_y(cx, &store) - 2200.0).abs() < 0.5,
        "pinToEnd must work again once the hidden drag ended, got {}",
        offset_y(cx, &store)
    );

    // A subsequent thumb drag must also work cleanly.
    let mouse = point_at_the_bar(cx, &store, 90.0);
    drag_thumb(cx, &mouse, 90.0, -20.0);
    mouse.release(cx, BAR_X, 70.0);
    assert_eq!(scroll_edges(cx, &store), [(2, "begin"), (2, "end")]);
}

#[gpui::test]
fn a_thumb_drag_ends_when_the_window_deactivates(cx: &mut TestAppContext) {
    let store = mount(cx, scroll_view(16.0, |_| Vec::new()));
    let mouse = point_at_the_bar(cx, &store, 10.0);

    drag_thumb(cx, &mouse, 10.0, 20.0);
    assert_eq!(scroll_edges(cx, &store), [(2, "begin")]);
    let dragged_at = offset_y(cx, &store);
    disarm_frame_hook(cx, &store);

    let (window, host) = store.read_with(cx, |store, _| (store.window, store.host.clone()));
    let frames_before = host.frames_run();
    window
        .update(cx, |_, window, app| {
            crate::events::cancel_presses(window, app);
        })
        .unwrap();
    assert_eq!(
        scroll_edges(cx, &store),
        [(2, "end")],
        "window deactivation must end an open scrollbar drag"
    );
    frame(cx, &store);
    assert!(
        host.frames_run() > frames_before,
        "ending a scrollbar drag on window deactivation must arm frame_hook"
    );
    assert!(
        !cx.read(|cx| cx.has_active_drag()),
        "window deactivation must clear GPUI's active thumb drag"
    );

    mouse.drag_to(cx, BAR_X, 60.0);
    mouse.release(cx, BAR_X, 60.0);
    assert_eq!(offset_y(cx, &store), dragged_at);
    assert_eq!(scroll_edges(cx, &store), []);
}

#[gpui::test]
fn a_thumb_drag_ends_after_an_unseen_release_outside_the_window(cx: &mut TestAppContext) {
    let store = mount(cx, scroll_view(16.0, |_| Vec::new()));
    let mouse = point_at_the_bar(cx, &store, 10.0);

    drag_thumb(cx, &mouse, 10.0, 20.0);
    assert_eq!(scroll_edges(cx, &store), [(2, "begin")]);
    let dragged_at = offset_y(cx, &store);
    disarm_frame_hook(cx, &store);

    let host = store.read_with(cx, |store, _| store.host.clone());
    let frames_before = host.frames_run();
    // The button came up outside the window, so the next move reports no button held.
    mouse.hover_to(cx, 100.0, 40.0);
    assert_eq!(
        scroll_edges(cx, &store),
        [(2, "end")],
        "a move with no left button held must end an open scrollbar drag"
    );
    frame(cx, &store);
    assert!(
        host.frames_run() > frames_before,
        "ending a scrollbar drag after a missed release must arm frame_hook"
    );
    assert!(
        !cx.read(|cx| cx.has_active_drag()),
        "a missed release must clear GPUI's active thumb drag"
    );

    mouse.drag_to(cx, BAR_X, 60.0);
    mouse.release(cx, BAR_X, 60.0);
    assert_eq!(offset_y(cx, &store), dragged_at);
    assert_eq!(scroll_edges(cx, &store), []);
}
