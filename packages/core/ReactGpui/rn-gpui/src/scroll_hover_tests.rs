//! Real wheel and pointer input over mounted nodes: whether a scroll view keeps
//! its scroll layer, and what hover JS is told while nothing it is over changes.

use crate::events::POINTER_EVENTS_NONE;
use crate::extensions::{
    register_component_renderer, register_store_observer, store_handle, ComponentNode,
    ComponentRenderer, Decoration, StoreHandle, StoreObserver, TreeView,
};
use crate::mount_harness::{apply_ops, op, store_with_root, Mouse};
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

fn wheel(cx: &mut TestAppContext, store: &Entity<ViewStore>, x: f32, y: f32, by: f32) {
    let window = store.read_with(cx, |store, _| store.window);
    cx.update_window(window, |_, window, cx| {
        window.dispatch_event(
            PlatformInput::Scroll(ScrollEvent {
                position: point(px(x), px(y)),
                delta: ScrollDelta::Pixels(point(px(0.0), px(-by))),
                modifiers: Default::default(),
                touch_phase: gpui::TouchPhase::Moved,
                source: gpui::ScrollSource::Pointer,
            }),
            cx,
        );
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

    // Past the first row and on, a frame apart, without settling in between.
    for _ in 0..6 {
        wheel(cx, &store, 20.0, 20.0, 20.0);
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
        // The flick speed is read off the real clock.
        std::thread::sleep(Duration::from_millis(15));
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

    cx.update_window(window, |_, window, cx| {
        for _ in 0..4 {
            std::thread::sleep(Duration::from_millis(15));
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
        // The flick speed is read off the real clock.
        std::thread::sleep(Duration::from_millis(15));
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
