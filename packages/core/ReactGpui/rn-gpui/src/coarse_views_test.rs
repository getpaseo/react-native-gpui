//! Failing-first architectural, culling, and regression tests for coarse GPUI
//! view boundaries and recursive Yoga viewport culling.

use crate::extensions::input::{ContextMenuTrigger, InputContext, InputSpec, Propagation};
use crate::extensions::{
    register_component_renderer, rendering_node, ComponentNode, ComponentRenderer, NodeHandle,
};
use crate::mount_harness::{apply_ops, drag_events, op, Mouse};
use crate::node_view::SCROLL_IDLE;
use crate::store::{apply_animated_props, ViewStore, APP_SURFACE_ID};
use gpui::{
    div, point, prelude::*, px, size, AnyElement, App, Entity, PlatformInput, ScrollDelta,
    ScrollEvent, TestAppContext, Window,
};
use rn_gpui_sys::ffi::{
    AnimatedPropsFlat, MountBatch, MountKind, MountOp, ParagraphFlat, RectF, TextFragmentFlat,
};
use std::collections::HashSet;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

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

fn mount_sized(
    cx: &mut TestAppContext,
    width: f32,
    height: f32,
    nodes: Vec<[MountOp; 2]>,
) -> Entity<ViewStore> {
    crate::builtins::scrollview::register();
    let overlay_host = cx.new(|_| crate::store::OverlayHost::new());
    let window = cx.open_window(size(px(width), px(height)), {
        let overlay_host = overlay_host.clone();
        move |_, _| {
            crate::store::SurfaceRootView::new(APP_SURFACE_ID).with_overlay_host(overlay_host)
        }
    });
    let root = window.root(cx).expect("surface root exists");
    let host = crate::host::Host::test_stub();
    let frame_hook = crate::frame::FrameHook::new(host.clone());
    let store = cx.new(|cx| {
        ViewStore::new(
            host,
            window,
            frame_hook,
            overlay_host,
            crate::store::LayoutEventOwner::ShadowTree,
            cx,
        )
    });
    cx.update(|cx| {
        cx.set_global(crate::store::StoreGlobal(store.clone()));
        crate::desktop::gpui_menu::set_menu_bar_visible(APP_SURFACE_ID as u32, false);
    });
    store.update(cx, |store, _| store.register_root(APP_SURFACE_ID, root));
    apply_ops(cx, &store, nodes.into_iter().flatten().collect());
    draw_frame(cx, &store);
    store
}

fn draw_frame(cx: &mut TestAppContext, store: &Entity<ViewStore>) {
    cx.run_until_parked();
    let window = store.read_with(cx, |store, _| store.window);
    cx.update_window(window, |_, window, cx| {
        window.draw(cx).clear(cx);
    })
    .unwrap();
    cx.run_until_parked();
}

fn wheel_at(cx: &mut TestAppContext, store: &Entity<ViewStore>, x: f32, y: f32, dy: f32) {
    let window = store.read_with(cx, |store, _| store.window);
    cx.update_window(window, |_, window, cx| {
        window.dispatch_event(
            PlatformInput::Scroll(ScrollEvent {
                position: point(px(x), px(y)),
                delta: ScrollDelta::Pixels(point(px(0.0), px(-dy))),
                modifiers: Default::default(),
                touch_phase: gpui::TouchPhase::Moved,
                source: gpui::ScrollSource::Pointer,
            }),
            cx,
        );
    })
    .unwrap();
}

fn animated_rotation(tag: i32, step: usize) -> AnimatedPropsFlat {
    let (sin, cos) = (step as f32 * 0.3).sin_cos();
    let mut transform = [0.0; 16];
    [transform[0], transform[1], transform[4], transform[5]] = [cos, sin, -sin, cos];
    [transform[10], transform[15]] = [1.0, 1.0];
    AnimatedPropsFlat {
        tag,
        opacity: 1.0,
        has_opacity: false,
        transform,
        has_transform: true,
        reset_transform: false,
        background_color: 0,
        has_background_color: false,
        text_color: 0,
        has_text_color: false,
    }
}

fn animated_translate_y(tag: i32, ty: f32) -> AnimatedPropsFlat {
    let mut transform = [0.0; 16];
    transform[0] = 1.0;
    transform[5] = 1.0;
    transform[10] = 1.0;
    transform[13] = ty;
    transform[15] = 1.0;
    AnimatedPropsFlat {
        tag,
        opacity: 1.0,
        has_opacity: false,
        transform,
        has_transform: true,
        reset_transform: false,
        background_color: 0,
        has_background_color: false,
        text_color: 0,
        has_text_color: false,
    }
}

struct DeepAppFixture {
    ops: Vec<[MountOp; 2]>,
    sidebar_scroll: i32,
    chat_scroll: i32,
    text_input: i32,
    rings: [i32; 3],
    total_nodes: usize,
}

/// Builds a 2,000+ node, 45-deep Fabric tree matching the desktop workspace
/// layout:
/// - Sidebar `ScrollView` (320x682, enabled) -> wrappers -> nested
///   `ScrollView` (enabled=false) -> 45 project sections x 10 rows + 3
///   animated ring leaves
/// - Chat `ScrollView` (960x600, enabled) nested 45 levels deep -> 25 turns
/// - 1 `TextInput` composer
fn build_deep_2000_node_fixture() -> DeepAppFixture {
    let mut ops = Vec::with_capacity(2200);
    let mut next_tag = 10i32;
    let mut alloc = || {
        let t = next_tag;
        next_tag += 1;
        t
    };

    let root = alloc();
    ops.push(make_node(
        root,
        -1,
        0,
        "View",
        [0.0, 0.0, 1280.0, 720.0],
        |_| {},
    ));

    // Sidebar chain (~20 deep) -> Sidebar ScrollView (320x682)
    let mut parent = root;
    for _ in 0..18 {
        let wrap = alloc();
        ops.push(make_node(
            wrap,
            parent,
            0,
            "View",
            [0.0, 0.0, 320.0, 682.0],
            |_| {},
        ));
        parent = wrap;
    }
    let sidebar_scroll = alloc();
    let sidebar_content_h = 45.0 * 180.0;
    ops.push(make_node(
        sidebar_scroll,
        parent,
        0,
        "ScrollView",
        [0.0, 0.0, 320.0, 682.0],
        |op| {
            op.extension_props_json = format!(
                r#"{{"contentWidth":320,"contentHeight":{sidebar_content_h},"enabled":true,"scrollEventThrottle":16}}"#
            );
            op.view.background_color = 0xff18_1818;
        },
    ));
    let sidebar_content = alloc();
    ops.push(make_node(
        sidebar_content,
        sidebar_scroll,
        0,
        "View",
        [0.0, 0.0, 320.0, sidebar_content_h],
        |_| {},
    ));
    let nested_disabled_scroll = alloc();
    ops.push(make_node(
        nested_disabled_scroll,
        sidebar_content,
        0,
        "ScrollView",
        [8.0, 0.0, 304.0, sidebar_content_h],
        |op| {
            op.extension_props_json = format!(
                r#"{{"contentWidth":304,"contentHeight":{sidebar_content_h},"enabled":false}}"#
            );
        },
    ));
    let nested_content = alloc();
    ops.push(make_node(
        nested_content,
        nested_disabled_scroll,
        0,
        "View",
        [0.0, 0.0, 304.0, sidebar_content_h],
        |_| {},
    ));

    let mut rings = [0i32; 3];
    for section in 0..45i32 {
        let sec_tag = alloc();
        ops.push(make_node(
            sec_tag,
            nested_content,
            section,
            "View",
            [0.0, section as f32 * 180.0, 304.0, 180.0],
            |op| op.view.background_color = 0xff22_2222,
        ));
        for row in 0..10i32 {
            let row_tag = alloc();
            ops.push(make_node(
                row_tag,
                sec_tag,
                row,
                "View",
                [0.0, row as f32 * 18.0, 304.0, 18.0],
                |op| op.view.background_color = 0xff2a_2a2a,
            ));
            let icon_tag = alloc();
            ops.push(make_node(
                icon_tag,
                row_tag,
                0,
                "View",
                [4.0, 2.0, 14.0, 14.0],
                |op| op.view.background_color = 0xff44_88ff,
            ));
            if section < 3 && row == 0 {
                rings[section as usize] = icon_tag;
            }
            let label_wrap = alloc();
            ops.push(make_node(
                label_wrap,
                row_tag,
                1,
                "View",
                [24.0, 2.0, 260.0, 14.0],
                |_| {},
            ));
            let badge = alloc();
            ops.push(make_node(
                badge,
                label_wrap,
                0,
                "View",
                [220.0, 0.0, 36.0, 14.0],
                |op| op.view.background_color = 0xff33_3333,
            ));
        }
    }

    // Chat chain (45 deep!) -> Chat ScrollView (960x600)
    let mut chat_parent = root;
    for depth in 0..43 {
        let wrap = alloc();
        let x = if depth == 0 { 320.0 } else { 0.0 };
        let index = if depth == 0 { 1 } else { 0 };
        ops.push(make_node(
            wrap,
            chat_parent,
            index,
            "View",
            [x, 0.0, 960.0, 600.0],
            |_| {},
        ));
        chat_parent = wrap;
    }
    let chat_scroll = alloc();
    ops.push(make_node(
        chat_scroll,
        chat_parent,
        0,
        "ScrollView",
        [0.0, 0.0, 960.0, 600.0],
        |op| {
            op.extension_props_json =
                r#"{"contentWidth":960,"contentHeight":5000,"enabled":true,"scrollEventThrottle":16}"#
                    .into();
            op.view.background_color = 0xff14_1414;
        },
    ));
    let chat_content = alloc();
    ops.push(make_node(
        chat_content,
        chat_scroll,
        0,
        "View",
        [0.0, 0.0, 960.0, 5000.0],
        |_| {},
    ));
    for turn in 0..25i32 {
        let turn_tag = alloc();
        ops.push(make_node(
            turn_tag,
            chat_content,
            turn,
            "View",
            [0.0, turn as f32 * 200.0, 960.0, 190.0],
            |op| op.view.background_color = 0xff1c_1c1c,
        ));
        for child in 0..6i32 {
            let item = alloc();
            ops.push(make_node(
                item,
                turn_tag,
                child,
                "View",
                [12.0, child as f32 * 28.0, 936.0, 24.0],
                |op| op.view.background_color = 0xff28_2828,
            ));
        }
    }

    // Composer TextInput
    let text_input = alloc();
    ops.push(make_node(
        text_input,
        root,
        2,
        "TextInput",
        [320.0, 620.0, 960.0, 80.0],
        |op| {
            op.extension_props_json = r#"{"text":"","placeholder":"Message..."}"#.into();
        },
    ));

    let total_nodes = ops.len();
    assert!(
        total_nodes >= 2000,
        "fixture must have at least 2,000 nodes, got {total_nodes}"
    );
    DeepAppFixture {
        ops,
        sidebar_scroll,
        chat_scroll,
        text_input,
        rings,
        total_nodes,
    }
}

#[gpui::test]
fn deep_tree_entity_count_and_depth_are_bounded(cx: &mut TestAppContext) {
    let fixture = build_deep_2000_node_fixture();
    let store = mount_sized(cx, 1280.0, 720.0, fixture.ops);
    let (boundary_entities, max_depth) =
        cx.read_entity(&store, |store, cx| store.boundary_stats(cx));
    assert!(
        boundary_entities <= 10,
        "expected <= 10 boundary entities for {}-node tree, got {boundary_entities}",
        fixture.total_nodes
    );
    assert!(
        max_depth <= 3,
        "expected max boundary depth <= 3 for 45-deep tree, got {max_depth}"
    );
}

#[gpui::test]
fn animated_sidebar_ring_does_not_rerender_chat_or_outer_chrome(cx: &mut TestAppContext) {
    let fixture = build_deep_2000_node_fixture();
    let store = mount_sized(cx, 1280.0, 720.0, fixture.ops);

    let before_chat = cx.read_entity(&store, |s, cx| s.node_render_count(fixture.chat_scroll, cx));
    let before_input = cx.read_entity(&store, |s, cx| s.node_render_count(fixture.text_input, cx));
    let before_root = cx.read_entity(&store, |s, cx| s.root_render_count(APP_SURFACE_ID, cx));
    let before_sidebar = cx.read_entity(&store, |s, cx| {
        s.node_render_count(fixture.sidebar_scroll, cx)
    });

    cx.update(|cx| {
        for (idx, ring) in fixture.rings.iter().enumerate() {
            apply_animated_props(&store, &animated_rotation(*ring, idx + 1), cx);
        }
    });
    draw_frame(cx, &store);

    let after_chat = cx.read_entity(&store, |s, cx| s.node_render_count(fixture.chat_scroll, cx));
    let after_input = cx.read_entity(&store, |s, cx| s.node_render_count(fixture.text_input, cx));
    let after_root = cx.read_entity(&store, |s, cx| s.root_render_count(APP_SURFACE_ID, cx));
    let after_sidebar = cx.read_entity(&store, |s, cx| {
        s.node_render_count(fixture.sidebar_scroll, cx)
    });

    assert_eq!(after_chat, before_chat, "chat ScrollView must not rerender");
    assert_eq!(after_input, before_input, "TextInput must not rerender");
    assert_eq!(
        after_root, before_root,
        "SurfaceRootView must not rerender (cached boundary splice)"
    );
    assert_eq!(
        after_sidebar,
        before_sidebar + 1,
        "Sidebar ScrollView boundary must repaint once for its animated rings"
    );
}

#[gpui::test]
fn microbenchmark_2000_node_scroll_and_3_rings(cx: &mut TestAppContext) {
    let fixture = build_deep_2000_node_fixture();
    let store = mount_sized(cx, 1280.0, 720.0, fixture.ops);
    let (boundary_entities, max_depth) =
        cx.read_entity(&store, |store, cx| store.boundary_stats(cx));

    let window = store.read_with(cx, |store, _| store.window);
    let step_frame = |cx: &mut TestAppContext, step: usize| {
        cx.update(|cx| {
            for ring in fixture.rings {
                apply_animated_props(&store, &animated_rotation(ring, step), cx);
            }
            cx.update_window(window, |_, window, cx| {
                window.dispatch_event(
                    PlatformInput::Scroll(ScrollEvent {
                        position: point(px(100.0), px(200.0)),
                        delta: ScrollDelta::Pixels(point(px(0.0), px(-8.0))),
                        modifiers: Default::default(),
                        touch_phase: gpui::TouchPhase::Moved,
                        source: gpui::ScrollSource::Pointer,
                    }),
                    cx,
                );
            })
            .unwrap();
        });
        cx.run_until_parked();
        cx.update_window(window, |_, window, cx| {
            window.simulate_next_frame(cx);
        })
        .unwrap();
        cx.run_until_parked();
    };

    // Warm up 2 frames.
    for step in 1..=2 {
        step_frame(cx, step);
    }

    const FRAMES: usize = 60;
    let root_before = cx.read_entity(&store, |s, cx| s.root_render_count(APP_SURFACE_ID, cx));
    let sidebar_before = cx.read_entity(&store, |s, cx| {
        s.node_render_count(fixture.sidebar_scroll, cx)
    });
    let chat_before = cx.read_entity(&store, |s, cx| s.node_render_count(fixture.chat_scroll, cx));
    let input_before = cx.read_entity(&store, |s, cx| s.node_render_count(fixture.text_input, cx));
    crate::node_view::RENDER_COUNT.store(0, Ordering::Relaxed);
    let started = Instant::now();
    for step in 3..(3 + FRAMES) {
        step_frame(cx, step);
    }
    let elapsed_ms = started.elapsed().as_secs_f64() * 1000.0;
    let total_drawn = crate::node_view::RENDER_COUNT.load(Ordering::Relaxed);
    let drawn_per_frame = total_drawn as f64 / FRAMES as f64;
    let ms_per_frame = elapsed_ms / FRAMES as f64;

    let root_delta =
        cx.read_entity(&store, |s, cx| s.root_render_count(APP_SURFACE_ID, cx)) - root_before;
    let sidebar_delta = cx.read_entity(&store, |s, cx| {
        s.node_render_count(fixture.sidebar_scroll, cx)
    }) - sidebar_before;
    let chat_delta =
        cx.read_entity(&store, |s, cx| s.node_render_count(fixture.chat_scroll, cx)) - chat_before;
    let input_delta =
        cx.read_entity(&store, |s, cx| s.node_render_count(fixture.text_input, cx)) - input_before;
    let scrolled_y = cx.read_entity(&store, |s, cx| {
        s.node_scroll_offset(fixture.sidebar_scroll, cx).y
    });
    eprintln!(
        "[bench-2000] nodes={} entities={} max_depth={} scrolled_y={:.1} drawn_per_frame={:.1} ms_per_frame={:.3} total_ms={:.1} renders(root={} sidebar={} chat={} input={})",
        fixture.total_nodes, boundary_entities, max_depth, scrolled_y, drawn_per_frame, ms_per_frame, elapsed_ms, root_delta, sidebar_delta, chat_delta, input_delta
    );

    assert!(
        scrolled_y >= 400.0,
        "sidebar ScrollView must actually scroll during benchmark, got y={scrolled_y}"
    );
    assert!(
        drawn_per_frame <= 350.0,
        "expected <= 350 drawn nodes/frame with recursive Yoga culling, got {drawn_per_frame:.1} (entities={boundary_entities}, max_depth={max_depth}, ms/f={ms_per_frame:.3})"
    );
}

struct RenderedTagRecorder(Arc<Mutex<HashSet<i32>>>);

impl ComponentRenderer for RenderedTagRecorder {
    fn render(&self, _: &ComponentNode, _: &mut Window, _: &mut App) -> Option<AnyElement> {
        None
    }

    fn content(&self, node: &ComponentNode, _: &mut Window, _: &mut App) -> Option<AnyElement> {
        self.0.lock().unwrap().insert(node.tag);
        None
    }
}

#[gpui::test]
fn culls_offscreen_sections_through_overflow_visible_and_disabled_nested_scrollview(
    cx: &mut TestAppContext,
) {
    let seen = Arc::new(Mutex::new(HashSet::new()));
    register_component_renderer(
        "SectionCullProbe",
        Arc::new(RenderedTagRecorder(seen.clone())),
    );

    let total_h = 45.0 * 180.0;
    let mut ops = vec![
        make_node(1, -1, 0, "View", [0.0, 0.0, 320.0, 600.0], |_| {}),
        make_node(2, 1, 0, "ScrollView", [0.0, 0.0, 320.0, 600.0], |op| {
            op.extension_props_json =
                format!(r#"{{"contentWidth":320,"contentHeight":{total_h},"enabled":true}}"#);
        }),
        make_node(3, 2, 0, "View", [0.0, 0.0, 320.0, total_h], |_| {}),
        make_node(4, 3, 0, "ScrollView", [8.0, 0.0, 304.0, total_h], |op| {
            op.extension_props_json =
                format!(r#"{{"contentWidth":304,"contentHeight":{total_h},"enabled":false}}"#);
        }),
        make_node(5, 4, 0, "View", [0.0, 0.0, 304.0, total_h], |_| {}),
    ];
    for idx in 0..45i32 {
        ops.push(make_node(
            100 + idx,
            5,
            idx,
            "SectionCullProbe",
            [0.0, idx as f32 * 180.0, 304.0, 180.0],
            |_| {},
        ));
    }

    let store = mount_sized(cx, 320.0, 600.0, ops);
    let initial: HashSet<i32> = seen.lock().unwrap().drain().collect();
    assert!(
        initial.len() <= 8,
        "expected <= 8 visible sections drawn on frame 1, got {} ({initial:?})",
        initial.len()
    );
    assert!(initial.contains(&100), "first section must render");
    assert!(
        !initial.contains(&120),
        "far offscreen section must be culled"
    );

    // Scroll down 1,800 px -> section 10..13 should now render.
    for _ in 0..18 {
        wheel_at(cx, &store, 100.0, 200.0, 100.0);
        draw_frame(cx, &store);
    }
    let after_scroll: HashSet<i32> = seen.lock().unwrap().drain().collect();
    assert!(
        after_scroll.contains(&110),
        "scrolled-into-view section 110 must render: {after_scroll:?}"
    );
}

#[gpui::test]
fn does_not_cull_overflow_visible_child_extending_into_viewport(cx: &mut TestAppContext) {
    let seen = Arc::new(Mutex::new(HashSet::new()));
    register_component_renderer(
        "OverflowVisibleProbe",
        Arc::new(RenderedTagRecorder(seen.clone())),
    );

    let ops = vec![
        make_node(1, -1, 0, "View", [0.0, 0.0, 320.0, 600.0], |_| {}),
        make_node(2, 1, 0, "ScrollView", [0.0, 0.0, 320.0, 600.0], |op| {
            op.extension_props_json =
                r#"{"contentWidth":320,"contentHeight":2000,"enabled":true}"#.into();
        }),
        make_node(3, 2, 0, "View", [0.0, 0.0, 320.0, 2000.0], |_| {}),
        // Offscreen parent above viewport (y = -100, h = 40, overflow: visible)
        make_node(10, 3, 0, "View", [0.0, -100.0, 200.0, 40.0], |op| {
            op.view.overflow_hidden = false;
        }),
        // Child extending from y = -100 + 90 = -10 down to +30 (inside [0, 600])
        make_node(
            11,
            10,
            0,
            "OverflowVisibleProbe",
            [10.0, 90.0, 120.0, 40.0],
            |op| op.view.background_color = 0xffff_0000,
        ),
    ];

    let store = mount_sized(cx, 320.0, 600.0, ops);
    assert!(
        seen.lock().unwrap().contains(&11),
        "overflow:visible child extending into viewport must not be culled"
    );

    let mouse = Mouse::new(cx, &store);
    let _ = cx.read_entity(&store, |s, _| s.host.take_dispatched_events());
    mouse.press(cx, 50.0, 15.0);
    let events = cx.read_entity(&store, |s, _| s.host.take_dispatched_events());
    assert!(
        events.iter().any(|(tag, _, _)| *tag == 11),
        "overflow:visible child must remain hit-testable, got {events:?}"
    );
}

#[gpui::test]
fn does_not_cull_animated_sticky_header_translated_into_viewport(cx: &mut TestAppContext) {
    let seen = Arc::new(Mutex::new(HashSet::new()));
    register_component_renderer(
        "StickyHeaderProbe",
        Arc::new(RenderedTagRecorder(seen.clone())),
    );

    let ops = vec![
        make_node(1, -1, 0, "View", [0.0, 0.0, 320.0, 600.0], |_| {}),
        make_node(2, 1, 0, "ScrollView", [0.0, 0.0, 320.0, 600.0], |op| {
            op.extension_props_json =
                r#"{"contentWidth":320,"contentHeight":2000,"enabled":true}"#.into();
        }),
        make_node(3, 2, 0, "View", [0.0, 0.0, 320.0, 2000.0], |_| {}),
        // Starts far above viewport (y = -200, h = 40)
        make_node(
            20,
            3,
            0,
            "StickyHeaderProbe",
            [0.0, -200.0, 320.0, 40.0],
            |op| op.view.background_color = 0xff00_ff00,
        ),
    ];

    let store = mount_sized(cx, 320.0, 600.0, ops);
    assert!(
        !seen.lock().unwrap().contains(&20),
        "untranslated node at y=-200 should be culled initially"
    );

    cx.update(|cx| {
        apply_animated_props(&store, &animated_translate_y(20, 220.0), cx);
    });
    draw_frame(cx, &store);

    assert!(
        seen.lock().unwrap().contains(&20),
        "animated sticky header translated into viewport (+220) must render"
    );
}

#[gpui::test]
fn does_not_cull_focused_text_input_when_scrolled_offscreen(cx: &mut TestAppContext) {
    cx.update(crate::text::install_measure_handler);
    let ops = vec![
        make_node(1, -1, 0, "View", [0.0, 0.0, 320.0, 300.0], |_| {}),
        make_node(2, 1, 0, "ScrollView", [0.0, 0.0, 320.0, 300.0], |op| {
            op.extension_props_json =
                r#"{"contentWidth":320,"contentHeight":4000,"enabled":true}"#.into();
        }),
        make_node(3, 2, 0, "View", [0.0, 0.0, 320.0, 4000.0], |_| {}),
        make_node(10, 3, 0, "TextInput", [10.0, 10.0, 200.0, 36.0], |op| {
            op.extension_props_json = r#"{"text":"hi","editable":true}"#.into();
        }),
    ];
    let store = mount_sized(cx, 320.0, 300.0, ops);
    let window = store.read_with(cx, |s, _| s.window);
    cx.update_window(window, |_, window, _| window.activate_window())
        .unwrap();
    cx.run_until_parked();

    // Click to focus TextInput at (30, 25).
    let mouse = Mouse::new(cx, &store);
    mouse.press(cx, 30.0, 25.0);
    mouse.release(cx, 30.0, 25.0);
    draw_frame(cx, &store);

    // Scroll 2,000 px down so the focused TextInput is far offscreen.
    for _ in 0..20 {
        wheel_at(cx, &store, 100.0, 150.0, 100.0);
        draw_frame(cx, &store);
    }
    let _ = cx.read_entity(&store, |s, _| s.host.take_dispatched_events());

    // Type a character via platform keystroke / IME.
    cx.update_window(window, |_, window, cx| {
        window.simulate_committed_text("!", cx);
    })
    .unwrap();
    draw_frame(cx, &store);

    let events = cx.read_entity(&store, |s, _| s.host.take_dispatched_events());
    assert!(
        events.iter().any(|(tag, name, payload)| *tag == 10
            && name == "topChange"
            && payload["text"] == "hi!"),
        "offscreen focused TextInput must still receive IME/text input, got {events:?}"
    );
}

#[gpui::test]
fn a11y_active_disables_culling_and_exposes_full_tree(cx: &mut TestAppContext) {
    let seen = Arc::new(Mutex::new(HashSet::new()));
    register_component_renderer("A11yCullProbe", Arc::new(RenderedTagRecorder(seen.clone())));

    let total_h = 20.0 * 180.0;
    let mut ops = vec![
        make_node(1, -1, 0, "View", [0.0, 0.0, 320.0, 400.0], |_| {}),
        make_node(2, 1, 0, "ScrollView", [0.0, 0.0, 320.0, 400.0], |op| {
            op.extension_props_json =
                format!(r#"{{"contentWidth":320,"contentHeight":{total_h},"enabled":true}}"#);
        }),
        make_node(3, 2, 0, "View", [0.0, 0.0, 320.0, total_h], |_| {}),
    ];
    for idx in 0..20i32 {
        ops.push(make_node(
            200 + idx,
            3,
            idx,
            "A11yCullProbe",
            [0.0, idx as f32 * 180.0, 304.0, 180.0],
            |op| {
                op.view.accessible = true;
                op.view.accessibility_label = format!("Item {idx}");
            },
        ));
    }

    let store = mount_sized(cx, 320.0, 400.0, ops);
    let culled_count = seen.lock().unwrap().len();
    assert!(
        culled_count < 10,
        "without a11y, offscreen items must be culled (saw {culled_count})"
    );

    // Enable a11y override and redraw -> all 20 items must be rendered.
    seen.lock().unwrap().clear();
    let _guard = crate::node_view::ForceA11yActiveGuard::enable();
    cx.update(|cx| store.update(cx, |s, cx| s.notify_all_boundaries(cx)));
    draw_frame(cx, &store);

    let a11y_count = seen.lock().unwrap().len();
    assert_eq!(
        a11y_count, 20,
        "with a11y active, culling must disable so all 20 items render"
    );
}

struct AsyncRasterProbe {
    renders: Arc<AtomicUsize>,
    handle: Arc<Mutex<Option<NodeHandle>>>,
}

impl ComponentRenderer for AsyncRasterProbe {
    fn render(&self, _: &ComponentNode, _: &mut Window, _: &mut App) -> Option<AnyElement> {
        self.renders.fetch_add(1, Ordering::Relaxed);
        *self.handle.lock().unwrap() = rendering_node();
        None
    }
}

#[gpui::test]
fn async_raster_node_handle_notify_repaints_enclosing_boundary(cx: &mut TestAppContext) {
    let renders = Arc::new(AtomicUsize::new(0));
    let handle = Arc::new(Mutex::new(None));
    register_component_renderer(
        "AsyncRasterProbe",
        Arc::new(AsyncRasterProbe {
            renders: renders.clone(),
            handle: handle.clone(),
        }),
    );

    let ops = vec![
        make_node(1, -1, 0, "View", [0.0, 0.0, 320.0, 400.0], |_| {}),
        make_node(2, 1, 0, "ScrollView", [0.0, 0.0, 320.0, 400.0], |op| {
            op.extension_props_json =
                r#"{"contentWidth":320,"contentHeight":1000,"enabled":true}"#.into();
        }),
        make_node(3, 2, 0, "View", [0.0, 0.0, 320.0, 1000.0], |_| {}),
        make_node(
            10,
            3,
            0,
            "AsyncRasterProbe",
            [10.0, 10.0, 40.0, 40.0],
            |_| {},
        ),
    ];
    let store = mount_sized(cx, 320.0, 400.0, ops);
    assert_eq!(renders.load(Ordering::Relaxed), 1);

    let captured = handle
        .lock()
        .unwrap()
        .clone()
        .expect("rendering_node() must return Some(NodeHandle)");
    cx.update(|cx| captured.notify(cx));
    draw_frame(cx, &store);

    assert_eq!(
        renders.load(Ordering::Relaxed),
        2,
        "NodeHandle::notify must repaint the enclosing boundary"
    );
}

struct ContextMenuProbe(Arc<Mutex<Option<(f32, f32)>>>);

impl ComponentRenderer for ContextMenuProbe {
    fn render(&self, _: &ComponentNode, _: &mut Window, _: &mut App) -> Option<AnyElement> {
        None
    }

    fn input(&self, _: &ComponentNode) -> InputSpec {
        InputSpec {
            context_menu: true,
            ..Default::default()
        }
    }

    fn on_context_menu(
        &self,
        _: &ComponentNode,
        trigger: &ContextMenuTrigger,
        _: &mut InputContext<'_>,
    ) -> Propagation {
        *self.0.lock().unwrap() = Some((f32::from(trigger.local.x), f32::from(trigger.local.y)));
        Propagation::Stop
    }
}

#[gpui::test]
fn right_click_context_menu_local_coords_after_scroll(cx: &mut TestAppContext) {
    let local_hit = Arc::new(Mutex::new(None));
    register_component_renderer(
        "ContextMenuLocalProbe",
        Arc::new(ContextMenuProbe(local_hit.clone())),
    );

    let ops = vec![
        make_node(1, -1, 0, "View", [0.0, 0.0, 400.0, 400.0], |_| {}),
        make_node(2, 1, 0, "ScrollView", [0.0, 0.0, 400.0, 400.0], |op| {
            op.extension_props_json =
                r#"{"contentWidth":400,"contentHeight":2000,"enabled":true}"#.into();
        }),
        make_node(3, 2, 0, "View", [0.0, 0.0, 400.0, 2000.0], |_| {}),
        // Row at y = 450..530; after scrolling 400 px, it sits at window y = 50..130.
        make_node(
            10,
            3,
            0,
            "ContextMenuLocalProbe",
            [20.0, 450.0, 300.0, 80.0],
            |_| {},
        ),
        make_node(11, 10, 0, "Paragraph", [0.0, 0.0, 300.0, 80.0], |op| {
            op.has_paragraph = true;
            op.paragraph = ParagraphFlat {
                fragments: vec![TextFragmentFlat {
                    text: "Right click me".into(),
                    font_size: 14.0,
                    line_height: 20.0,
                    color: 0xff00_0000,
                    ..Default::default()
                }],
                ..Default::default()
            };
        }),
    ];

    let store = mount_sized(cx, 400.0, 400.0, ops);
    for _ in 0..4 {
        wheel_at(cx, &store, 100.0, 100.0, 100.0);
        draw_frame(cx, &store);
    }

    // Window point (70, 90) hits tag 10 at local (70 - 20, 90 - 50) = (50, 40).
    let mouse = Mouse::new(cx, &store);
    mouse.right_press(cx, 70.0, 90.0);
    let hit = local_hit
        .lock()
        .unwrap()
        .expect("context menu hook must fire after scroll");
    assert!(
        (hit.0 - 50.0).abs() < 1.0 && (hit.1 - 40.0).abs() < 1.0,
        "expected ContextMenuTrigger.local ~(50, 40), got {hit:?}"
    );
}

#[gpui::test]
fn hover_and_group_hover_styles_inside_plain_subtree(cx: &mut TestAppContext) {
    let ops = vec![
        make_node(1, -1, 0, "View", [0.0, 0.0, 640.0, 400.0], |_| {}),
        make_node(2, 1, 0, "ScrollView", [0.0, 0.0, 320.0, 400.0], |op| {
            op.extension_props_json =
                r#"{"contentWidth":320,"contentHeight":1000,"enabled":true}"#.into();
        }),
        make_node(3, 2, 0, "View", [0.0, 0.0, 320.0, 1000.0], |_| {}),
        make_node(10, 3, 0, "View", [10.0, 10.0, 200.0, 40.0], |op| {
            op.view.group = "row".into();
            op.view.hover_style = r#"{"backgroundColor":4278255360}"#.into();
        }),
        make_node(11, 10, 0, "View", [150.0, 5.0, 30.0, 30.0], |op| {
            op.view.group_hover_style = r#"{"group":"row","style":{"opacity":0.5}}"#.into();
        }),
        // Sibling ScrollView (Chat) that must stay untouched.
        make_node(20, 1, 1, "ScrollView", [320.0, 0.0, 320.0, 400.0], |op| {
            op.extension_props_json =
                r#"{"contentWidth":320,"contentHeight":1000,"enabled":true}"#.into();
        }),
    ];

    let store = mount_sized(cx, 640.0, 400.0, ops);
    let chat_before = cx.read_entity(&store, |s, cx| s.node_render_count(20, cx));

    let mouse = Mouse::new(cx, &store);
    mouse.hover_to(cx, 50.0, 25.0);
    draw_frame(cx, &store);

    assert!(crate::interaction::node_hovered(10));
    assert!(crate::interaction::group_hovered(11));
    let chat_after = cx.read_entity(&store, |s, cx| s.node_render_count(20, cx));
    assert_eq!(
        chat_after, chat_before,
        "hovering in sidebar must not rerender sibling ScrollView"
    );

    mouse.hover_to(cx, 50.0, 200.0);
    draw_frame(cx, &store);
    assert!(!crate::interaction::node_hovered(10));
    assert!(!crate::interaction::group_hovered(11));
}

#[gpui::test]
fn nested_scrollview_wheel_chains_to_parent_at_edge(cx: &mut TestAppContext) {
    let ops = vec![
        make_node(1, -1, 0, "View", [0.0, 0.0, 300.0, 200.0], |_| {}),
        make_node(2, 1, 0, "ScrollView", [0.0, 0.0, 300.0, 200.0], |op| {
            op.extension_props_json =
                r#"{"contentWidth":300,"contentHeight":2000,"enabled":true}"#.into();
        }),
        make_node(3, 2, 0, "View", [0.0, 0.0, 300.0, 2000.0], |_| {}),
        make_node(10, 3, 0, "ScrollView", [0.0, 0.0, 300.0, 100.0], |op| {
            op.extension_props_json =
                r#"{"contentWidth":300,"contentHeight":160,"enabled":true}"#.into();
        }),
        make_node(11, 10, 0, "View", [0.0, 0.0, 300.0, 160.0], |_| {}),
    ];
    let store = mount_sized(cx, 300.0, 200.0, ops);

    // 1) Inner can scroll 60 px total. First wheel of 40 scrolls inner to 40, outer stays 0.
    wheel_at(cx, &store, 50.0, 50.0, 40.0);
    draw_frame(cx, &store);
    let (outer1, inner1) = cx.read_entity(&store, |s, cx| {
        (
            s.node_scroll_offset(2, cx).y,
            s.node_scroll_offset(10, cx).y,
        )
    });
    assert!((inner1 - 40.0).abs() < 1.0, "inner={inner1}");
    assert!(outer1.abs() < 1.0, "outer={outer1}");

    // 2) Second wheel of 40 clamps inner at 60, outer stays 0 because inner moved.
    wheel_at(cx, &store, 50.0, 50.0, 40.0);
    draw_frame(cx, &store);
    let (outer2, inner2) = cx.read_entity(&store, |s, cx| {
        (
            s.node_scroll_offset(2, cx).y,
            s.node_scroll_offset(10, cx).y,
        )
    });
    assert!((inner2 - 60.0).abs() < 1.0, "inner={inner2}");
    assert!(outer2.abs() < 1.0, "outer={outer2}");

    // 3) Third wheel of 40 while inner is at bottom edge chains to outer!
    wheel_at(cx, &store, 50.0, 50.0, 40.0);
    draw_frame(cx, &store);
    let (outer3, inner3) = cx.read_entity(&store, |s, cx| {
        (
            s.node_scroll_offset(2, cx).y,
            s.node_scroll_offset(10, cx).y,
        )
    });
    assert!((inner3 - 60.0).abs() < 1.0, "inner={inner3}");
    assert!(
        (outer3 - 40.0).abs() < 1.0,
        "wheel at inner bottom edge must chain to outer ScrollView, got outer={outer3}"
    );
}

#[gpui::test]
fn boundary_resize_updates_cached_parent_placement(cx: &mut TestAppContext) {
    let ops = vec![
        make_node(1, -1, 0, "View", [0.0, 0.0, 500.0, 700.0], |_| {}),
        make_node(2, 1, 0, "ScrollView", [0.0, 0.0, 320.0, 682.0], |op| {
            op.extension_props_json =
                r#"{"contentWidth":400,"contentHeight":1000,"enabled":true}"#.into();
        }),
        make_node(3, 2, 0, "View", [0.0, 0.0, 400.0, 1000.0], |_| {}),
        make_node(10, 3, 0, "View", [340.0, 20.0, 50.0, 50.0], |op| {
            op.view.background_color = 0xff00_88ff;
        }),
    ];
    let store = mount_sized(cx, 500.0, 700.0, ops);
    let root_before = cx.read_entity(&store, |s, cx| s.root_render_count(APP_SURFACE_ID, cx));

    // Resize ScrollView from 320x682 to 400x682.
    let mut update = op(MountKind::Update, 2, 1, "ScrollView");
    update.frame = RectF {
        x: 0.0,
        y: 0.0,
        w: 400.0,
        h: 682.0,
    };
    update.layout_changed = true;
    update.extension_props_json =
        r#"{"contentWidth":400,"contentHeight":1000,"enabled":true}"#.into();
    cx.update(|cx| {
        crate::store::apply_mount_batch(
            &store,
            MountBatch {
                surface_id: APP_SURFACE_ID,
                ops: vec![update],
                ..Default::default()
            },
            cx,
        );
    });
    draw_frame(cx, &store);

    let root_after = cx.read_entity(&store, |s, cx| s.root_render_count(APP_SURFACE_ID, cx));
    assert!(
        root_after > root_before,
        "resizing a child boundary must notify its parent boundary to update cached placement"
    );

    // Clicking at (360, 40) inside the newly expanded region must hit tag 10.
    let mouse = Mouse::new(cx, &store);
    let _ = cx.read_entity(&store, |s, _| s.host.take_dispatched_events());
    mouse.press(cx, 360.0, 40.0);
    let events = cx.read_entity(&store, |s, _| s.host.take_dispatched_events());
    assert!(
        events.iter().any(|(tag, _, _)| *tag == 10),
        "child in newly expanded ScrollView width must be hit-testable, got {events:?}"
    );
}

#[gpui::test]
fn host_object_update_drops_node_tree_borrow_before_calling_host(cx: &mut TestAppContext) {
    use crate::host_component::{
        declare_host_component, register_component, EmitterHandle, HostArg, HostComponentOptions,
        HostComponentSpec, HostContext, HostObject, PropsHandle, TEST_HANDLE,
    };

    static SAW_TREE_LEN: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    SAW_TREE_LEN.store(0, std::sync::atomic::Ordering::SeqCst);

    struct ReentrantHost;

    impl HostObject for ReentrantHost {
        fn update(&mut self, _props: PropsHandle, _changed: &[u64], mut cx: HostContext) {
            // Must be able to borrow `NodeTree` without panicking on a held RefCell borrow!
            if let Some(app) = cx.app() {
                if let Some(tree) = crate::store::tree_from(app) {
                    SAW_TREE_LEN.store(
                        tree.borrow().nodes.len(),
                        std::sync::atomic::Ordering::SeqCst,
                    );
                }
            }
        }

        fn render(&mut self, _window: &mut Window, _cx: HostContext) -> AnyElement {
            div().size_full().into_any_element()
        }

        fn render_overlay(&mut self, _window: &mut Window, _cx: HostContext) -> Option<AnyElement> {
            None
        }

        fn command(&mut self, _index: u32, _args: &[HostArg], _cx: HostContext) {}
    }

    struct ReentrantSpec;
    impl HostComponentSpec for ReentrantSpec {
        const NAME: &'static str = "ReentrantHostProbe";
        fn create(
            _props: PropsHandle,
            _emitter: EmitterHandle,
            _cx: HostContext,
        ) -> Box<dyn HostObject> {
            Box::new(ReentrantHost)
        }
    }

    const REENTRANT_INDEX: u32 = 975;
    declare_host_component(
        REENTRANT_INDEX,
        "ReentrantHostProbe",
        HostComponentOptions::default(),
    );
    register_component(ReentrantSpec);

    let ops = vec![
        make_node(1, -1, 0, "View", [0.0, 0.0, 300.0, 200.0], |_| {}),
        make_node(
            2,
            1,
            0,
            "ReentrantHostProbe",
            [0.0, 0.0, 100.0, 100.0],
            |op| {
                op.host_index = REENTRANT_INDEX as i32;
                op.host_props_handle = TEST_HANDLE;
                op.host_emitter_handle = TEST_HANDLE;
            },
        ),
    ];
    let store = mount_sized(cx, 300.0, 200.0, ops);

    let mut update = op(MountKind::Update, 2, 1, "ReentrantHostProbe");
    update.frame = RectF {
        x: 0.0,
        y: 0.0,
        w: 120.0,
        h: 100.0,
    };
    update.host_index = REENTRANT_INDEX as i32;
    update.host_props_handle = TEST_HANDLE;
    update.host_changed = 1;
    update.props_changed = true;

    cx.update(|cx| {
        crate::store::apply_mount_batch(
            &store,
            MountBatch {
                surface_id: APP_SURFACE_ID,
                ops: vec![update],
                ..Default::default()
            },
            cx,
        );
    });

    assert_eq!(
        SAW_TREE_LEN.load(std::sync::atomic::Ordering::SeqCst),
        2,
        "HostObject::update must run with NodeTree RefCell borrow dropped"
    );
}

#[gpui::test]
fn transition_flag_propagates_past_clipping_ancestor_on_recompute(cx: &mut TestAppContext) {
    let ops = vec![
        make_node(1, -1, 0, "View", [0.0, 0.0, 300.0, 200.0], |_| {}),
        make_node(2, 1, 0, "ScrollView", [0.0, 0.0, 300.0, 200.0], |op| {
            op.extension_props_json =
                r#"{"contentWidth":300,"contentHeight":2000,"enabled":true}"#.into();
        }),
        make_node(3, 2, 0, "View", [0.0, 0.0, 300.0, 2000.0], |_| {}),
        make_node(10, 3, 0, "View", [0.0, 600.0, 300.0, 200.0], |op| {
            op.view.overflow_hidden = true;
        }),
        make_node(11, 10, 0, "View", [0.0, 0.0, 100.0, 100.0], |_| {}),
    ];
    let store = mount_sized(cx, 300.0, 200.0, ops);

    // Activate a transition on tag 11 inside clipping container tag 10, then
    // call `recompute_subtree_bounds_for_tag(11)` (same path `set_transition` uses).
    cx.update(|cx| {
        let tree = store.read(cx).tree.clone();
        let mut tree_mut = tree.borrow_mut();
        tree_mut.nodes.get_mut(&11).unwrap().transition = Some(Box::new((
            crate::extensions::Transition {
                from: crate::extensions::Pose {
                    offset_x: 1.0,
                    opacity: 1.0,
                },
                to: crate::extensions::Pose {
                    offset_x: 0.0,
                    opacity: 1.0,
                },
                duration: std::time::Duration::from_millis(300),
            },
            std::time::Instant::now(),
        )));
        tree_mut.recompute_subtree_bounds_for_tag(11);
    });

    let (clip_flags, content_flags, scroll_flags) = cx.read_entity(&store, |s, _| {
        let tree = s.tree.borrow();
        (
            tree.nodes[&10].subtree_flags,
            tree.nodes[&3].subtree_flags,
            tree.nodes[&2].subtree_flags,
        )
    });
    assert!(
        clip_flags.intersects(crate::node_tree::SubtreeFlags::HAS_TRANSITION),
        "clipping container must receive HAS_TRANSITION"
    );
    assert!(
        content_flags.intersects(crate::node_tree::SubtreeFlags::HAS_TRANSITION),
        "ancestor above clipping container must receive HAS_TRANSITION"
    );
    assert!(
        scroll_flags.intersects(crate::node_tree::SubtreeFlags::HAS_TRANSITION),
        "enclosing ScrollView must receive HAS_TRANSITION"
    );
}

#[gpui::test]
fn focus_style_text_color_propagates_to_descendant_text(cx: &mut TestAppContext) {
    let ops = vec![
        make_node(1, -1, 0, "View", [0.0, 0.0, 300.0, 200.0], |_| {}),
        make_node(10, 1, 0, "View", [0.0, 0.0, 200.0, 40.0], |op| {
            op.view.focusable = true;
            op.view.focus_style = r#"{"color":4294901760}"#.into();
        }),
        make_node(11, 10, 0, "Paragraph", [0.0, 0.0, 100.0, 20.0], |op| {
            op.has_paragraph = true;
            op.paragraph = ParagraphFlat {
                fragments: vec![rn_gpui_sys::ffi::TextFragmentFlat {
                    text: "Focus me".into(),
                    font_size: 14.0,
                    color: 0xff11_1111,
                    ..Default::default()
                }],
                ..Default::default()
            };
        }),
    ];
    let store = mount_sized(cx, 300.0, 200.0, ops);
    let window = cx.read_entity(&store, |s, _| s.window);
    cx.update_window(window, |_, window, cx| {
        window.activate_window();
        let tree = store.read(cx).tree.clone();
        let handle = tree.borrow().nodes[&10]
            .focus_handle
            .clone()
            .expect("focus handle");
        window.focus(&handle, cx);
    })
    .unwrap();
    draw_frame(cx, &store);
    draw_frame(cx, &store);

    let focused_color =
        cx.read_entity(&store, |s, _| s.tree.borrow().nodes[&11].state_text_color());
    assert_eq!(
        focused_color,
        Some(0xffff_0000),
        "focusStyle color must propagate to descendant Paragraph"
    );

    cx.update_window(window, |_, window, cx| window.blur(cx))
        .unwrap();
    draw_frame(cx, &store);
    draw_frame(cx, &store);

    let blurred_color =
        cx.read_entity(&store, |s, _| s.tree.borrow().nodes[&11].state_text_color());
    assert_eq!(
        blurred_color, None,
        "blurring must clear focusStyle color from descendant Paragraph"
    );
}

#[gpui::test]
fn portal_boundary_preserves_frame_origin_and_transition_offset(cx: &mut TestAppContext) {
    struct BoundsCapture(Arc<std::sync::Mutex<Option<gpui::Bounds<gpui::Pixels>>>>);

    impl ComponentRenderer for BoundsCapture {
        fn render(
            &self,
            _node: &ComponentNode,
            _window: &mut Window,
            _cx: &mut App,
        ) -> Option<AnyElement> {
            None
        }

        fn portal(&self, props: &serde_json::Value) -> Option<crate::extensions::Portal> {
            Some(crate::extensions::Portal {
                visible: props.get("visible").and_then(|v| v.as_bool()) == Some(true),
                close_request_event: None,
            })
        }

        fn content(
            &self,
            _node: &ComponentNode,
            _window: &mut Window,
            _cx: &mut App,
        ) -> Option<AnyElement> {
            let slot = self.0.clone();
            Some(
                gpui::canvas(
                    move |bounds, _, _| {
                        *slot.lock().unwrap() = Some(bounds);
                    },
                    |_, _, _, _| {},
                )
                .size_full()
                .into_any_element(),
            )
        }
    }

    let captured = Arc::new(std::sync::Mutex::new(None));
    register_component_renderer(
        "PortalOffsetProbe",
        Arc::new(BoundsCapture(captured.clone())),
    );

    let ops = vec![
        make_node(1, -1, 0, "View", [0.0, 0.0, 500.0, 400.0], |_| {}),
        make_node(
            10,
            1,
            0,
            "PortalOffsetProbe",
            [0.0, 0.0, 200.0, 150.0],
            |op| {
                op.extension_props_json = r#"{"visible":true}"#.into();
            },
        ),
    ];
    let store = mount_sized(cx, 500.0, 400.0, ops);
    // Give the portal both a non-zero frame origin (e.g. sheet/popover placement)
    // and an active horizontal transition offset (offset_x = 0.5 * 200 = +100).
    cx.update(|cx| {
        let tree = store.read(cx).tree.clone();
        {
            let mut tree_mut = tree.borrow_mut();
            let node = tree_mut.nodes.get_mut(&10).unwrap();
            node.frame = RectF {
                x: 120.0,
                y: 80.0,
                w: 200.0,
                h: 150.0,
            };
            node.transition = Some(Box::new((
                crate::extensions::Transition {
                    from: crate::extensions::Pose {
                        offset_x: 0.5,
                        opacity: 1.0,
                    },
                    to: crate::extensions::Pose {
                        offset_x: 0.5,
                        opacity: 1.0,
                    },
                    duration: std::time::Duration::from_secs(10),
                },
                std::time::Instant::now(),
            )));
        }
        crate::node_tree::notify_tag(&tree, 10, cx);
    });
    draw_frame(cx, &store);

    let bounds = captured
        .lock()
        .unwrap()
        .expect("portal canvas must have been prepainted in OverlayHost");
    assert!(
        (f32::from(bounds.origin.x) - 220.0).abs() < 1.0
            && (f32::from(bounds.origin.y) - 80.0).abs() < 1.0,
        "portal boundary in OverlayHost must preserve (frame.x=120 + transition_offset_x=100 = 220, frame.y=80), got {:?}",
        bounds.origin
    );
}

#[gpui::test]
fn animated_backface_hidden_flip_notifies_parent_boundary(cx: &mut TestAppContext) {
    let ops = vec![
        make_node(1, -1, 0, "View", [0.0, 0.0, 400.0, 300.0], |_| {}),
        make_node(2, 1, 0, "ScrollView", [0.0, 0.0, 200.0, 200.0], |op| {
            op.view.backface_hidden = true;
            op.extension_props_json =
                r#"{"contentWidth":200,"contentHeight":400,"enabled":true}"#.into();
        }),
        make_node(3, 2, 0, "View", [0.0, 0.0, 200.0, 400.0], |_| {}),
    ];
    let store = mount_sized(cx, 400.0, 300.0, ops);
    let root_before = cx.read_entity(&store, |s, cx| s.root_render_count(APP_SURFACE_ID, cx));

    // Rotate boundary tag 2 by 180° about Y so backface_hidden() flips false -> true.
    let mut flip = AnimatedPropsFlat {
        tag: 2,
        has_transform: true,
        transform: [
            -1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, -1.0, 0.0, 0.0, 0.0, 0.0, 1.0,
        ],
        ..Default::default()
    };
    cx.update(|cx| crate::store::apply_animated_props(&store, &flip, cx));
    draw_frame(cx, &store);

    let root_after = cx.read_entity(&store, |s, cx| s.root_render_count(APP_SURFACE_ID, cx));
    assert!(
        root_after > root_before,
        "flipping backface_hidden on a boundary via AnimatedProps must notify parent boundary"
    );

    // Flip back to 0° (visible) -> parent must also be notified again.
    flip.transform = [
        1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0,
    ];
    let root_mid = root_after;
    cx.update(|cx| crate::store::apply_animated_props(&store, &flip, cx));
    draw_frame(cx, &store);
    let root_back = cx.read_entity(&store, |s, cx| s.root_render_count(APP_SURFACE_ID, cx));
    assert!(
        root_back > root_mid,
        "flipping backface_hidden back to visible must notify parent boundary"
    );
}

#[gpui::test]
fn state_style_transform_recomputes_subtree_bounds(cx: &mut TestAppContext) {
    let ops = vec![
        make_node(1, -1, 0, "View", [0.0, 0.0, 300.0, 200.0], |_| {}),
        make_node(2, 1, 0, "ScrollView", [0.0, 0.0, 300.0, 200.0], |op| {
            op.extension_props_json =
                r#"{"contentWidth":300,"contentHeight":1000,"enabled":true}"#.into();
        }),
        make_node(3, 2, 0, "View", [0.0, 0.0, 300.0, 1000.0], |_| {}),
        make_node(10, 3, 0, "View", [0.0, 100.0, 100.0, 40.0], |op| {
            op.view.hover_style = r#"{"transform":[1,0,0,0,0,1,0,0,0,0,1,0,0,200,0,1]}"#.into();
        }),
    ];
    let store = mount_sized(cx, 300.0, 200.0, ops);

    let before = cx.read_entity(&store, |s, _| s.tree.borrow().nodes[&10].subtree_bounds);
    cx.update(|cx| crate::interaction::set_hover(&[10, 3, 2, 1], cx));
    let after = cx.read_entity(&store, |s, _| s.tree.borrow().nodes[&10].subtree_bounds);
    assert!(
        (after.y - (before.y + 200.0)).abs() < 1.0,
        "hoverStyle transform must recompute subtree_bounds: before={before:?}, after={after:?}"
    );
    cx.update(|cx| crate::interaction::set_hover(&[], cx));
}

#[gpui::test]
fn component_renderer_render_override_always_scopes_id_when_a11y_inactive(cx: &mut TestAppContext) {
    struct StaticIdRenderer(Arc<std::sync::Mutex<Vec<(i32, bool)>>>);

    impl ComponentRenderer for StaticIdRenderer {
        fn render(
            &self,
            node: &ComponentNode,
            _window: &mut Window,
            _cx: &mut App,
        ) -> Option<AnyElement> {
            let tag = node.tag;
            let log = self.0.clone();
            Some(
                div()
                    .id("shared-static-renderer-id")
                    .size_full()
                    .on_hover(move |hovered, _, _| {
                        log.lock().unwrap().push((tag, *hovered));
                    })
                    .into_any_element(),
            )
        }
    }

    let log = Arc::new(std::sync::Mutex::new(Vec::new()));
    register_component_renderer(
        "StaticIdRenderProbe",
        Arc::new(StaticIdRenderer(log.clone())),
    );

    let ops = vec![
        make_node(1, -1, 0, "View", [0.0, 0.0, 300.0, 200.0], |_| {}),
        make_node(
            10,
            1,
            0,
            "StaticIdRenderProbe",
            [0.0, 0.0, 100.0, 100.0],
            |_| {},
        ),
        make_node(
            11,
            1,
            1,
            "StaticIdRenderProbe",
            [120.0, 0.0, 100.0, 100.0],
            |_| {},
        ),
    ];
    let store = mount_sized(cx, 300.0, 200.0, ops);
    let mouse = Mouse::new(cx, &store);
    mouse.hover_to(cx, 50.0, 50.0);
    draw_frame(cx, &store);
    // A second frame at the same point must NOT re-fire hover-in due to
    // sibling GlobalElementId collision.
    log.lock().unwrap().clear();
    draw_frame(cx, &store);
    let extra = log.lock().unwrap().clone();
    assert!(
        extra.is_empty(),
        "sibling ComponentRenderer::render with static .id() must not collide when a11y is off, got {extra:?}"
    );
}

fn dispatch_scroll(
    cx: &mut TestAppContext,
    store: &Entity<ViewStore>,
    x: f32,
    y: f32,
    delta: ScrollDelta,
    touch_phase: gpui::TouchPhase,
    modifiers: gpui::Modifiers,
) {
    let window = store.read_with(cx, |store, _| store.window);
    cx.update_window(window, |_, window, cx| {
        window.dispatch_event(
            PlatformInput::Scroll(ScrollEvent {
                position: point(px(x), px(y)),
                delta,
                modifiers,
                touch_phase,
                source: gpui::ScrollSource::Pointer,
            }),
            cx,
        );
    })
    .unwrap();
}

fn mount_nested_horizontal_in_vertical(cx: &mut TestAppContext) -> Entity<ViewStore> {
    let ops = vec![
        make_node(1, -1, 0, "View", [0.0, 0.0, 400.0, 300.0], |_| {}),
        make_node(2, 1, 0, "ScrollView", [0.0, 0.0, 400.0, 300.0], |op| {
            op.extension_props_json =
                r#"{"contentWidth":400,"contentHeight":1200,"horizontal":false,"enabled":true}"#
                    .into();
        }),
        make_node(3, 2, 0, "View", [0.0, 0.0, 400.0, 1200.0], |_| {}),
        make_node(4, 3, 0, "ScrollView", [0.0, 0.0, 400.0, 200.0], |op| {
            op.extension_props_json =
                r#"{"contentWidth":1200,"contentHeight":200,"horizontal":true,"enabled":true}"#
                    .into();
        }),
        make_node(5, 4, 0, "View", [0.0, 0.0, 1200.0, 200.0], |_| {}),
    ];
    mount_sized(cx, 400.0, 300.0, ops)
}

#[gpui::test]
fn nested_horizontal_scrollview_ignores_vertical_swipe_with_jitter_and_drift(
    cx: &mut TestAppContext,
) {
    // Part 1: Phased trackpad gesture with slight horizontal initial jitter
    // followed by vertical movement with continued sideways drift.
    let store = mount_nested_horizontal_in_vertical(cx);
    dispatch_scroll(
        cx,
        &store,
        100.0,
        100.0,
        ScrollDelta::Pixels(point(px(1.0), px(-0.5))),
        gpui::TouchPhase::Started,
        Default::default(),
    );
    for _ in 0..5 {
        dispatch_scroll(
            cx,
            &store,
            100.0,
            100.0,
            ScrollDelta::Pixels(point(px(1.5), px(-12.0))),
            gpui::TouchPhase::Moved,
            Default::default(),
        );
    }
    // Even a late sideways swing during the same vertical gesture stays ignored.
    dispatch_scroll(
        cx,
        &store,
        100.0,
        100.0,
        ScrollDelta::Pixels(point(px(-20.0), px(-2.0))),
        gpui::TouchPhase::Moved,
        Default::default(),
    );
    dispatch_scroll(
        cx,
        &store,
        100.0,
        100.0,
        ScrollDelta::Pixels(point(px(0.0), px(0.0))),
        gpui::TouchPhase::Ended,
        Default::default(),
    );
    draw_frame(cx, &store);

    let outer = cx.read_entity(&store, |s, cx| s.node_scroll_offset(2, cx));
    let inner = cx.read_entity(&store, |s, cx| s.node_scroll_offset(4, cx));
    assert_eq!(
        inner.x, 0.0,
        "horizontal ScrollView must not scroll on vertical swipe with sideways jitter/drift, got x={}",
        inner.x
    );
    assert!(
        outer.y >= 60.0,
        "outer vertical ScrollView must receive every frame after latching vertical, got y={}",
        outer.y
    );

    // Part 2: Steady diagonal vertical swipe without a preceding Started event.
    let store2 = mount_nested_horizontal_in_vertical(cx);
    for _ in 0..6 {
        dispatch_scroll(
            cx,
            &store2,
            100.0,
            100.0,
            ScrollDelta::Pixels(point(px(2.0), px(-10.0))),
            gpui::TouchPhase::Moved,
            Default::default(),
        );
    }
    draw_frame(cx, &store2);

    let outer2 = cx.read_entity(&store2, |s, cx| s.node_scroll_offset(2, cx));
    let inner2 = cx.read_entity(&store2, |s, cx| s.node_scroll_offset(4, cx));
    assert_eq!(
        inner2.x, 0.0,
        "horizontal ScrollView must not scroll on steady diagonal vertical swipe, got x={}",
        inner2.x
    );
    assert!(
        outer2.y >= 60.0,
        "outer vertical ScrollView must scroll smoothly on steady diagonal vertical swipe, got y={}",
        outer2.y
    );
}

#[gpui::test]
fn nested_horizontal_scrollview_latches_deliberate_horizontal_swipe(cx: &mut TestAppContext) {
    let store = mount_nested_horizontal_in_vertical(cx);
    dispatch_scroll(
        cx,
        &store,
        100.0,
        100.0,
        ScrollDelta::Pixels(point(px(-8.0), px(1.0))),
        gpui::TouchPhase::Started,
        Default::default(),
    );
    dispatch_scroll(
        cx,
        &store,
        100.0,
        100.0,
        ScrollDelta::Pixels(point(px(-10.0), px(4.0))),
        gpui::TouchPhase::Moved,
        Default::default(),
    );
    dispatch_scroll(
        cx,
        &store,
        100.0,
        100.0,
        ScrollDelta::Pixels(point(px(-6.0), px(15.0))),
        gpui::TouchPhase::Moved,
        Default::default(),
    );
    dispatch_scroll(
        cx,
        &store,
        100.0,
        100.0,
        ScrollDelta::Pixels(point(px(0.0), px(0.0))),
        gpui::TouchPhase::Ended,
        Default::default(),
    );
    // Momentum immediately following Ended stays latched horizontal.
    dispatch_scroll(
        cx,
        &store,
        100.0,
        100.0,
        ScrollDelta::Pixels(point(px(-4.0), px(12.0))),
        gpui::TouchPhase::Moved,
        Default::default(),
    );
    draw_frame(cx, &store);

    let outer = cx.read_entity(&store, |s, cx| s.node_scroll_offset(2, cx));
    let inner = cx.read_entity(&store, |s, cx| s.node_scroll_offset(4, cx));
    assert!(
        (inner.x - 28.0).abs() < 0.1,
        "horizontal ScrollView must stay latched and scroll cleanly, got x={}",
        inner.x
    );
    assert_eq!(
        outer.y, 0.0,
        "outer vertical ScrollView must stay at 0.0 during a latched horizontal swipe, got y={}",
        outer.y
    );
}

#[gpui::test]
fn shift_vertical_wheel_scrolls_horizontal_scrollview(cx: &mut TestAppContext) {
    let store = mount_nested_horizontal_in_vertical(cx);
    let shift = gpui::Modifiers {
        shift: true,
        ..Default::default()
    };

    dispatch_scroll(
        cx,
        &store,
        100.0,
        100.0,
        ScrollDelta::Lines(point(0.0, -1.0)),
        gpui::TouchPhase::Moved,
        shift,
    );
    dispatch_scroll(
        cx,
        &store,
        100.0,
        100.0,
        ScrollDelta::Pixels(point(px(0.0), px(-25.0))),
        gpui::TouchPhase::Moved,
        shift,
    );
    draw_frame(cx, &store);

    let outer = cx.read_entity(&store, |s, cx| s.node_scroll_offset(2, cx));
    let inner = cx.read_entity(&store, |s, cx| s.node_scroll_offset(4, cx));
    assert!(
        (inner.x - 45.0).abs() < 0.1,
        "shift + vertical wheel must scroll horizontal ScrollView, got x={}",
        inner.x
    );
    assert_eq!(
        outer.y, 0.0,
        "outer vertical ScrollView must not scroll when shift+wheel is handled horizontally, got y={}",
        outer.y
    );
}

#[gpui::test]
fn nested_vertical_scrollviews_chain_at_edges(cx: &mut TestAppContext) {
    let ops = vec![
        make_node(1, -1, 0, "View", [0.0, 0.0, 400.0, 300.0], |_| {}),
        make_node(2, 1, 0, "ScrollView", [0.0, 0.0, 400.0, 300.0], |op| {
            op.extension_props_json =
                r#"{"contentWidth":400,"contentHeight":1200,"horizontal":false,"enabled":true}"#
                    .into();
        }),
        make_node(3, 2, 0, "View", [0.0, 0.0, 400.0, 1200.0], |_| {}),
        make_node(4, 3, 0, "ScrollView", [0.0, 0.0, 400.0, 200.0], |op| {
            op.extension_props_json =
                r#"{"contentWidth":400,"contentHeight":300,"horizontal":false,"enabled":true}"#
                    .into();
        }),
        make_node(5, 4, 0, "View", [0.0, 0.0, 400.0, 300.0], |_| {}),
    ];
    let store = mount_sized(cx, 400.0, 300.0, ops);

    // Inner has max scroll 100. Scroll down 100 -> inner takes it.
    dispatch_scroll(
        cx,
        &store,
        100.0,
        100.0,
        ScrollDelta::Pixels(point(px(0.0), px(-100.0))),
        gpui::TouchPhase::Moved,
        Default::default(),
    );
    draw_frame(cx, &store);
    assert!(
        (cx.read_entity(&store, |s, cx| s.node_scroll_offset(4, cx))
            .y
            - 100.0)
            .abs()
            < 0.1
    );
    assert_eq!(
        cx.read_entity(&store, |s, cx| s.node_scroll_offset(2, cx))
            .y,
        0.0
    );

    // Inner is now at bottom edge; next downward scroll must chain to outer.
    dispatch_scroll(
        cx,
        &store,
        100.0,
        100.0,
        ScrollDelta::Pixels(point(px(0.0), px(-50.0))),
        gpui::TouchPhase::Moved,
        Default::default(),
    );
    draw_frame(cx, &store);
    assert!(
        (cx.read_entity(&store, |s, cx| s.node_scroll_offset(4, cx))
            .y
            - 100.0)
            .abs()
            < 0.1
    );
    assert!(
        (cx.read_entity(&store, |s, cx| s.node_scroll_offset(2, cx))
            .y
            - 50.0)
            .abs()
            < 0.1,
        "outer vertical ScrollView must receive scroll when inner is at bottom edge"
    );
}

#[gpui::test]
fn pure_single_axis_pixel_scroll_responds_without_lag(cx: &mut TestAppContext) {
    let store = mount_nested_horizontal_in_vertical(cx);
    dispatch_scroll(
        cx,
        &store,
        100.0,
        100.0,
        ScrollDelta::Pixels(point(px(0.0), px(-1.5))),
        gpui::TouchPhase::Moved,
        Default::default(),
    );
    draw_frame(cx, &store);
    assert!(
        (cx.read_entity(&store, |s, cx| s.node_scroll_offset(2, cx))
            .y
            - 1.5)
            .abs()
            < 0.1,
        "pure vertical pixel delta must move immediately with zero lag"
    );
    assert_eq!(
        cx.read_entity(&store, |s, cx| s.node_scroll_offset(4, cx))
            .x,
        0.0
    );

    // Advance past gesture idle gap and verify pure horizontal also moves immediately.
    cx.executor()
        .advance_clock(std::time::Duration::from_millis(200));
    dispatch_scroll(
        cx,
        &store,
        100.0,
        100.0,
        ScrollDelta::Pixels(point(px(-1.5), px(0.0))),
        gpui::TouchPhase::Moved,
        Default::default(),
    );
    draw_frame(cx, &store);
    assert!(
        (cx.read_entity(&store, |s, cx| s.node_scroll_offset(4, cx))
            .x
            - 1.5)
            .abs()
            < 0.1,
        "pure horizontal pixel delta must move immediately with zero lag"
    );
}

#[gpui::test]
fn new_gesture_after_ended_resets_axis_lock(cx: &mut TestAppContext) {
    let store = mount_nested_horizontal_in_vertical(cx);
    // First gesture latches vertical.
    dispatch_scroll(
        cx,
        &store,
        100.0,
        100.0,
        ScrollDelta::Pixels(point(px(1.5), px(-12.0))),
        gpui::TouchPhase::Started,
        Default::default(),
    );
    dispatch_scroll(
        cx,
        &store,
        100.0,
        100.0,
        ScrollDelta::Pixels(point(px(0.0), px(0.0))),
        gpui::TouchPhase::Ended,
        Default::default(),
    );
    // Immediately start a new deliberate horizontal gesture.
    dispatch_scroll(
        cx,
        &store,
        100.0,
        100.0,
        ScrollDelta::Pixels(point(px(-10.0), px(1.0))),
        gpui::TouchPhase::Started,
        Default::default(),
    );
    dispatch_scroll(
        cx,
        &store,
        100.0,
        100.0,
        ScrollDelta::Pixels(point(px(0.0), px(0.0))),
        gpui::TouchPhase::Ended,
        Default::default(),
    );
    draw_frame(cx, &store);

    let outer = cx.read_entity(&store, |s, cx| s.node_scroll_offset(2, cx));
    let inner = cx.read_entity(&store, |s, cx| s.node_scroll_offset(4, cx));
    assert!((outer.y - 12.0).abs() < 0.1, "outer={outer:?}");
    assert!((inner.x - 10.0).abs() < 0.1, "inner={inner:?}");
}

#[gpui::test]
fn nested_vertical_rest_over_120ms_before_lifting_ends_drag(cx: &mut TestAppContext) {
    let store = mount_nested_horizontal_in_vertical(cx);
    drag_events(cx, &store);

    dispatch_scroll(
        cx,
        &store,
        100.0,
        100.0,
        ScrollDelta::Pixels(point(px(1.0), px(-12.0))),
        gpui::TouchPhase::Started,
        Default::default(),
    );
    cx.executor()
        .advance_clock(SCROLL_IDLE + std::time::Duration::from_millis(80));
    draw_frame(cx, &store);
    dispatch_scroll(
        cx,
        &store,
        100.0,
        100.0,
        ScrollDelta::Pixels(point(px(0.0), px(0.0))),
        gpui::TouchPhase::Ended,
        Default::default(),
    );
    draw_frame(cx, &store);

    assert_eq!(
        drag_events(cx, &store),
        vec![
            (2, "topScrollBeginDrag".into()),
            (2, "topScrollEndDrag".into()),
        ]
    );
    let inner = cx.read_entity(&store, |s, cx| s.node_scroll_offset(4, cx));
    assert_eq!(inner.x, 0.0, "inner={inner:?}");
}

#[gpui::test]
fn shift_horizontal_rest_over_120ms_before_lifting_ends_drag(cx: &mut TestAppContext) {
    let store = mount_nested_horizontal_in_vertical(cx);
    drag_events(cx, &store);
    let shift = gpui::Modifiers {
        shift: true,
        ..Default::default()
    };

    dispatch_scroll(
        cx,
        &store,
        100.0,
        100.0,
        ScrollDelta::Pixels(point(px(0.0), px(-20.0))),
        gpui::TouchPhase::Started,
        shift,
    );
    cx.executor()
        .advance_clock(SCROLL_IDLE + std::time::Duration::from_millis(80));
    draw_frame(cx, &store);
    dispatch_scroll(
        cx,
        &store,
        100.0,
        100.0,
        ScrollDelta::Pixels(point(px(0.0), px(0.0))),
        gpui::TouchPhase::Ended,
        shift,
    );
    draw_frame(cx, &store);

    assert_eq!(
        drag_events(cx, &store),
        vec![
            (4, "topScrollBeginDrag".into()),
            (4, "topScrollEndDrag".into()),
        ]
    );
    let outer = cx.read_entity(&store, |s, cx| s.node_scroll_offset(2, cx));
    let inner = cx.read_entity(&store, |s, cx| s.node_scroll_offset(4, cx));
    assert!((inner.x - 20.0).abs() < 0.1, "inner={inner:?}");
    assert_eq!(outer.y, 0.0, "outer={outer:?}");
}

#[gpui::test]
fn nested_zero_lift_after_rest_and_axis_switch_closes_both_drags(cx: &mut TestAppContext) {
    let store = mount_nested_horizontal_in_vertical(cx);
    drag_events(cx, &store);

    dispatch_scroll(
        cx,
        &store,
        100.0,
        100.0,
        ScrollDelta::Pixels(point(px(-12.0), px(0.0))),
        gpui::TouchPhase::Started,
        Default::default(),
    );
    cx.executor()
        .advance_clock(SCROLL_IDLE + std::time::Duration::from_millis(80));
    draw_frame(cx, &store);
    dispatch_scroll(
        cx,
        &store,
        100.0,
        100.0,
        ScrollDelta::Pixels(point(px(0.0), px(-12.0))),
        gpui::TouchPhase::Started,
        Default::default(),
    );
    dispatch_scroll(
        cx,
        &store,
        100.0,
        100.0,
        ScrollDelta::Pixels(point(px(0.0), px(0.0))),
        gpui::TouchPhase::Ended,
        Default::default(),
    );
    draw_frame(cx, &store);

    let outer = cx.read_entity(&store, |s, cx| s.node_scroll_offset(2, cx));
    let inner = cx.read_entity(&store, |s, cx| s.node_scroll_offset(4, cx));
    assert!((inner.x - 12.0).abs() < 0.1, "inner={inner:?}");
    assert!((outer.y - 12.0).abs() < 0.1, "outer={outer:?}");
    assert_eq!(
        drag_events(cx, &store),
        vec![
            (4, "topScrollBeginDrag".into()),
            (2, "topScrollBeginDrag".into()),
            (4, "topScrollEndDrag".into()),
            (2, "topScrollEndDrag".into()),
        ]
    );
}

#[gpui::test]
fn nested_diagonal_lift_after_rest_and_axis_switch_keeps_outer_drag_end(cx: &mut TestAppContext) {
    let store = mount_nested_horizontal_in_vertical(cx);
    drag_events(cx, &store);

    dispatch_scroll(
        cx,
        &store,
        100.0,
        100.0,
        ScrollDelta::Pixels(point(px(-12.0), px(0.0))),
        gpui::TouchPhase::Started,
        Default::default(),
    );
    cx.executor()
        .advance_clock(SCROLL_IDLE + std::time::Duration::from_millis(80));
    draw_frame(cx, &store);
    dispatch_scroll(
        cx,
        &store,
        100.0,
        100.0,
        ScrollDelta::Pixels(point(px(0.0), px(-12.0))),
        gpui::TouchPhase::Started,
        Default::default(),
    );
    dispatch_scroll(
        cx,
        &store,
        100.0,
        100.0,
        ScrollDelta::Pixels(point(px(-5.0), px(-12.0))),
        gpui::TouchPhase::Ended,
        Default::default(),
    );
    draw_frame(cx, &store);
    cx.run_until_parked();

    let outer = cx.read_entity(&store, |s, cx| s.node_scroll_offset(2, cx));
    let inner = cx.read_entity(&store, |s, cx| s.node_scroll_offset(4, cx));
    let events: Vec<(i32, String)> = cx
        .read_entity(&store, |s, _| s.host.take_dispatched_events())
        .into_iter()
        .map(|(tag, name, _)| (tag, name))
        .collect();
    assert!((inner.x - 12.0).abs() < 0.1, "inner={inner:?}");
    assert!((outer.y - 24.0).abs() < 0.1, "outer={outer:?}");
    assert_eq!(
        events,
        vec![
            (4, "topScrollBeginDrag".into()),
            (4, "topScroll".into()),
            (4, "topScroll".into()),
            (2, "topScrollBeginDrag".into()),
            (2, "topScroll".into()),
            (4, "topScrollEndDrag".into()),
            (2, "topScrollEndDrag".into()),
            (2, "topScroll".into()),
        ]
    );
}

#[gpui::test]
fn cancel_as_zero_move_on_nested_horizontal_does_not_wedge_outer_scroll(cx: &mut TestAppContext) {
    let store = mount_nested_horizontal_in_vertical(cx);
    drag_events(cx, &store);

    dispatch_scroll(
        cx,
        &store,
        100.0,
        100.0,
        ScrollDelta::Pixels(point(px(-12.0), px(0.0))),
        gpui::TouchPhase::Started,
        Default::default(),
    );
    // macOS maps NSEventPhase::Cancelled to TouchPhase::Moved with zero delta.
    dispatch_scroll(
        cx,
        &store,
        100.0,
        100.0,
        ScrollDelta::Pixels(point(px(0.0), px(0.0))),
        gpui::TouchPhase::Moved,
        Default::default(),
    );
    cx.executor().advance_clock(SCROLL_IDLE * 2);
    draw_frame(cx, &store);
    dispatch_scroll(
        cx,
        &store,
        100.0,
        100.0,
        ScrollDelta::Pixels(point(px(0.0), px(-30.0))),
        gpui::TouchPhase::Moved,
        Default::default(),
    );
    draw_frame(cx, &store);

    let outer = cx.read_entity(&store, |s, cx| s.node_scroll_offset(2, cx));
    assert_eq!(
        drag_events(cx, &store),
        vec![
            (4, "topScrollBeginDrag".into()),
            (2, "topScrollBeginDrag".into())
        ]
    );
    assert!(
        (outer.y - 30.0).abs() < 0.1,
        "later vertical input must still scroll outer view, got outer={outer:?}"
    );
}

#[gpui::test]
fn nested_horizontal_disabled_mid_drag_does_not_wedge_outer_scroll(cx: &mut TestAppContext) {
    let store = mount_nested_horizontal_in_vertical(cx);
    drag_events(cx, &store);

    dispatch_scroll(
        cx,
        &store,
        100.0,
        100.0,
        ScrollDelta::Pixels(point(px(-12.0), px(0.0))),
        gpui::TouchPhase::Started,
        Default::default(),
    );
    let set_inner_enabled = |cx: &mut TestAppContext, enabled: bool| {
        let mut update = op(MountKind::Update, 4, 3, "ScrollView");
        update.frame = RectF {
            x: 0.0,
            y: 0.0,
            w: 400.0,
            h: 200.0,
        };
        update.extension_props_json = format!(
            r#"{{"contentWidth":1200,"contentHeight":200,"horizontal":true,"enabled":{enabled}}}"#
        );
        update.props_changed = true;
        apply_ops(cx, &store, vec![update]);
        draw_frame(cx, &store);
    };
    set_inner_enabled(cx, false);
    // Lift lands inside the disabled inner view (400x200).
    dispatch_scroll(
        cx,
        &store,
        100.0,
        100.0,
        ScrollDelta::Pixels(point(px(0.0), px(0.0))),
        gpui::TouchPhase::Ended,
        Default::default(),
    );
    set_inner_enabled(cx, true);
    cx.executor().advance_clock(SCROLL_IDLE * 2);
    draw_frame(cx, &store);
    dispatch_scroll(
        cx,
        &store,
        100.0,
        100.0,
        ScrollDelta::Pixels(point(px(0.0), px(-30.0))),
        gpui::TouchPhase::Moved,
        Default::default(),
    );
    draw_frame(cx, &store);

    let outer = cx.read_entity(&store, |s, cx| s.node_scroll_offset(2, cx));
    assert_eq!(
        drag_events(cx, &store),
        vec![
            (4, "topScrollBeginDrag".into()),
            (2, "topScrollBeginDrag".into())
        ]
    );
    assert!(
        (outer.y - 30.0).abs() < 0.1,
        "later vertical input must still scroll outer view, got outer={outer:?}"
    );
}

#[gpui::test]
fn portal_scrollview_does_not_chain_wheel_to_background_scrollview_at_boundaries(
    cx: &mut TestAppContext,
) {
    crate::builtins::modal::register();
    let ops = vec![
        make_node(1, -1, 0, "View", [0.0, 0.0, 400.0, 300.0], |_| {}),
        make_node(2, 1, 0, "ScrollView", [0.0, 0.0, 400.0, 300.0], |op| {
            op.extension_props_json =
                r#"{"contentWidth":400,"contentHeight":1200,"horizontal":false,"enabled":true}"#
                    .into();
        }),
        make_node(3, 2, 0, "View", [0.0, 0.0, 400.0, 1200.0], |_| {}),
        make_node(200, 1, 1, "ModalHostView", [0.0, 0.0, 400.0, 300.0], |op| {
            op.extension_props_json = r#"{"visible":true}"#.into();
        }),
        make_node(201, 200, 0, "View", [0.0, 0.0, 400.0, 300.0], |_| {}),
        make_node(202, 200, 1, "View", [0.0, 0.0, 400.0, 300.0], |op| {
            op.view.pointer_events = crate::events::POINTER_EVENTS_BOX_NONE;
        }),
        make_node(203, 202, 0, "View", [40.0, 40.0, 220.0, 200.0], |_| {}),
        make_node(204, 203, 0, "View", [0.0, 0.0, 220.0, 40.0], |_| {}),
        make_node(205, 203, 1, "ScrollView", [0.0, 40.0, 220.0, 160.0], |op| {
            op.extension_props_json =
                r#"{"contentWidth":220,"contentHeight":320,"horizontal":false,"enabled":true}"#
                    .into();
        }),
        make_node(206, 205, 0, "View", [0.0, 0.0, 220.0, 320.0], |_| {}),
    ];
    let store = mount_sized(cx, 400.0, 300.0, ops);

    // Scroll popover to bottom (max_scroll = 160).
    dispatch_scroll(
        cx,
        &store,
        100.0,
        140.0,
        ScrollDelta::Pixels(point(px(0.0), px(-160.0))),
        gpui::TouchPhase::Moved,
        Default::default(),
    );
    draw_frame(cx, &store);
    assert!(
        (cx.read_entity(&store, |s, cx| s.node_scroll_offset(205, cx))
            .y
            - 160.0)
            .abs()
            < 0.1
    );
    assert_eq!(
        cx.read_entity(&store, |s, cx| s.node_scroll_offset(2, cx))
            .y,
        0.0
    );

    // Keep scrolling past bottom boundary (wheel + momentum tail): background must NOT scroll.
    for _ in 0..3 {
        dispatch_scroll(
            cx,
            &store,
            100.0,
            140.0,
            ScrollDelta::Pixels(point(px(0.0), px(-60.0))),
            gpui::TouchPhase::Moved,
            Default::default(),
        );
    }
    draw_frame(cx, &store);
    assert!(
        (cx.read_entity(&store, |s, cx| s.node_scroll_offset(205, cx))
            .y
            - 160.0)
            .abs()
            < 0.1
    );
    assert_eq!(
        cx.read_entity(&store, |s, cx| s.node_scroll_offset(2, cx))
            .y,
        0.0,
        "scrolling past bottom boundary of portal ScrollView must not scroll background ScrollView"
    );

    // Scroll over non-scrolling popover header and modal backdrop: background must NOT scroll.
    dispatch_scroll(
        cx,
        &store,
        100.0,
        55.0,
        ScrollDelta::Pixels(point(px(0.0), px(-50.0))),
        gpui::TouchPhase::Moved,
        Default::default(),
    );
    dispatch_scroll(
        cx,
        &store,
        350.0,
        250.0,
        ScrollDelta::Pixels(point(px(0.0), px(-50.0))),
        gpui::TouchPhase::Moved,
        Default::default(),
    );
    draw_frame(cx, &store);
    assert_eq!(
        cx.read_entity(&store, |s, cx| s.node_scroll_offset(2, cx))
            .y,
        0.0,
        "scrolling over portal header or backdrop must not scroll background ScrollView"
    );

    // Scroll back up past top boundary: background must still stay at 0.0.
    dispatch_scroll(
        cx,
        &store,
        100.0,
        140.0,
        ScrollDelta::Pixels(point(px(0.0), px(240.0))),
        gpui::TouchPhase::Moved,
        Default::default(),
    );
    draw_frame(cx, &store);
    assert_eq!(
        cx.read_entity(&store, |s, cx| s.node_scroll_offset(205, cx))
            .y,
        0.0
    );
    assert_eq!(
        cx.read_entity(&store, |s, cx| s.node_scroll_offset(2, cx))
            .y,
        0.0
    );

    // Hiding the modal restores normal background scrolling.
    let mut hide = op(MountKind::Update, 200, -1, "ModalHostView");
    hide.frame = RectF {
        x: 0.0,
        y: 0.0,
        w: 400.0,
        h: 300.0,
    };
    hide.extension_props_json = r#"{"visible":false}"#.into();
    apply_ops(cx, &store, vec![hide]);
    draw_frame(cx, &store);

    dispatch_scroll(
        cx,
        &store,
        100.0,
        140.0,
        ScrollDelta::Pixels(point(px(0.0), px(-40.0))),
        gpui::TouchPhase::Moved,
        Default::default(),
    );
    draw_frame(cx, &store);
    assert!(
        (cx.read_entity(&store, |s, cx| s.node_scroll_offset(2, cx))
            .y
            - 40.0)
            .abs()
            < 0.1,
        "hiding modal must allow background ScrollView to scroll again"
    );
}

#[gpui::test]
fn floating_sibling_overlay_isolates_wheel_from_background_scrollview(cx: &mut TestAppContext) {
    let ops = vec![
        make_node(1, -1, 0, "View", [0.0, 0.0, 400.0, 300.0], |_| {}),
        make_node(2, 1, 0, "ScrollView", [0.0, 0.0, 400.0, 300.0], |op| {
            op.extension_props_json =
                r#"{"contentWidth":400,"contentHeight":1200,"horizontal":false,"enabled":true}"#
                    .into();
        }),
        make_node(3, 2, 0, "View", [0.0, 0.0, 400.0, 1200.0], |_| {}),
        // Floating sibling popover card over background ScrollView.
        make_node(10, 1, 1, "View", [40.0, 40.0, 200.0, 160.0], |_| {}),
        make_node(11, 10, 0, "ScrollView", [0.0, 0.0, 200.0, 160.0], |op| {
            op.extension_props_json =
                r#"{"contentWidth":200,"contentHeight":240,"horizontal":false,"enabled":true}"#
                    .into();
        }),
        make_node(12, 11, 0, "View", [0.0, 0.0, 200.0, 240.0], |_| {}),
        // Non-overflowing sibling card (like an unscrollable popover).
        make_node(20, 1, 2, "View", [260.0, 40.0, 120.0, 120.0], |_| {}),
        make_node(21, 20, 0, "ScrollView", [0.0, 0.0, 120.0, 120.0], |op| {
            op.extension_props_json =
                r#"{"contentWidth":120,"contentHeight":120,"horizontal":false,"enabled":true}"#
                    .into();
        }),
        make_node(22, 21, 0, "View", [0.0, 0.0, 120.0, 120.0], |_| {}),
    ];
    let store = mount_sized(cx, 400.0, 300.0, ops);

    // Scroll sibling popover to its bottom (max_scroll = 80), then past it.
    dispatch_scroll(
        cx,
        &store,
        100.0,
        100.0,
        ScrollDelta::Pixels(point(px(0.0), px(-80.0))),
        gpui::TouchPhase::Moved,
        Default::default(),
    );
    dispatch_scroll(
        cx,
        &store,
        100.0,
        100.0,
        ScrollDelta::Pixels(point(px(0.0), px(-60.0))),
        gpui::TouchPhase::Moved,
        Default::default(),
    );
    draw_frame(cx, &store);
    assert!(
        (cx.read_entity(&store, |s, cx| s.node_scroll_offset(11, cx))
            .y
            - 80.0)
            .abs()
            < 0.1
    );
    assert_eq!(
        cx.read_entity(&store, |s, cx| s.node_scroll_offset(2, cx))
            .y,
        0.0,
        "floating sibling popover at boundary must not scroll background ScrollView"
    );

    // Wheel over non-overflowing sibling card must not scroll background ScrollView.
    dispatch_scroll(
        cx,
        &store,
        300.0,
        100.0,
        ScrollDelta::Pixels(point(px(0.0), px(-60.0))),
        gpui::TouchPhase::Moved,
        Default::default(),
    );
    draw_frame(cx, &store);
    assert_eq!(
        cx.read_entity(&store, |s, cx| s.node_scroll_offset(2, cx))
            .y,
        0.0,
        "wheel over non-overflowing floating sibling card must not scroll background ScrollView"
    );

    // Wheel outside both overlays scrolls the background ScrollView.
    dispatch_scroll(
        cx,
        &store,
        10.0,
        10.0,
        ScrollDelta::Pixels(point(px(0.0), px(-45.0))),
        gpui::TouchPhase::Moved,
        Default::default(),
    );
    draw_frame(cx, &store);
    assert!(
        (cx.read_entity(&store, |s, cx| s.node_scroll_offset(2, cx))
            .y
            - 45.0)
            .abs()
            < 0.1,
        "wheel outside floating overlays must scroll background ScrollView"
    );
}

#[gpui::test]
fn pointer_events_none_and_box_none_overlays_still_allow_background_scroll(
    cx: &mut TestAppContext,
) {
    let ops = vec![
        make_node(1, -1, 0, "View", [0.0, 0.0, 400.0, 300.0], |_| {}),
        make_node(2, 1, 0, "ScrollView", [0.0, 0.0, 400.0, 300.0], |op| {
            op.extension_props_json =
                r#"{"contentWidth":400,"contentHeight":1200,"horizontal":false,"enabled":true}"#
                    .into();
        }),
        make_node(3, 2, 0, "View", [0.0, 0.0, 400.0, 1200.0], |_| {}),
        make_node(10, 1, 1, "View", [0.0, 0.0, 400.0, 300.0], |op| {
            op.view.pointer_events = crate::events::POINTER_EVENTS_BOX_NONE;
        }),
        make_node(11, 10, 0, "View", [40.0, 40.0, 120.0, 120.0], |_| {}),
        make_node(12, 10, 1, "View", [200.0, 0.0, 200.0, 300.0], |op| {
            op.view.pointer_events = crate::events::POINTER_EVENTS_NONE;
        }),
    ];
    let store = mount_sized(cx, 400.0, 300.0, ops);

    // Interactive card inside box-none overlay blocks background scroll.
    dispatch_scroll(
        cx,
        &store,
        80.0,
        80.0,
        ScrollDelta::Pixels(point(px(0.0), px(-50.0))),
        gpui::TouchPhase::Moved,
        Default::default(),
    );
    draw_frame(cx, &store);
    assert_eq!(
        cx.read_entity(&store, |s, cx| s.node_scroll_offset(2, cx))
            .y,
        0.0
    );

    // Empty box-none region falls through to background ScrollView.
    dispatch_scroll(
        cx,
        &store,
        10.0,
        10.0,
        ScrollDelta::Pixels(point(px(0.0), px(-30.0))),
        gpui::TouchPhase::Moved,
        Default::default(),
    );
    draw_frame(cx, &store);
    assert!(
        (cx.read_entity(&store, |s, cx| s.node_scroll_offset(2, cx))
            .y
            - 30.0)
            .abs()
            < 0.1
    );

    // pointerEvents="none" shade falls through to background ScrollView.
    dispatch_scroll(
        cx,
        &store,
        250.0,
        100.0,
        ScrollDelta::Pixels(point(px(0.0), px(-25.0))),
        gpui::TouchPhase::Moved,
        Default::default(),
    );
    draw_frame(cx, &store);
    assert!(
        (cx.read_entity(&store, |s, cx| s.node_scroll_offset(2, cx))
            .y
            - 55.0)
            .abs()
            < 0.1
    );
}

#[gpui::test]
fn nested_scrollviews_inside_portal_still_chain_without_escaping_portal(cx: &mut TestAppContext) {
    crate::builtins::modal::register();
    let ops = vec![
        make_node(1, -1, 0, "View", [0.0, 0.0, 400.0, 300.0], |_| {}),
        make_node(2, 1, 0, "ScrollView", [0.0, 0.0, 400.0, 300.0], |op| {
            op.extension_props_json =
                r#"{"contentWidth":400,"contentHeight":1200,"horizontal":false,"enabled":true}"#
                    .into();
        }),
        make_node(3, 2, 0, "View", [0.0, 0.0, 400.0, 1200.0], |_| {}),
        make_node(200, 1, 1, "ModalHostView", [0.0, 0.0, 400.0, 300.0], |op| {
            op.extension_props_json = r#"{"visible":true}"#.into();
        }),
        make_node(
            201,
            200,
            0,
            "ScrollView",
            [20.0, 20.0, 300.0, 200.0],
            |op| {
                op.extension_props_json =
                    r#"{"contentWidth":300,"contentHeight":400,"horizontal":false,"enabled":true}"#
                        .into();
            },
        ),
        make_node(202, 201, 0, "View", [0.0, 0.0, 300.0, 400.0], |_| {}),
        make_node(203, 202, 0, "ScrollView", [0.0, 0.0, 300.0, 120.0], |op| {
            op.extension_props_json =
                r#"{"contentWidth":800,"contentHeight":120,"horizontal":true,"enabled":true}"#
                    .into();
        }),
        make_node(204, 203, 0, "View", [0.0, 0.0, 800.0, 120.0], |_| {}),
    ];
    let store = mount_sized(cx, 400.0, 300.0, ops);

    // Vertical scroll over inner horizontal ScrollView chains to outer portal vertical ScrollView
    // all the way to its bottom (max_scroll = 200), then stops without leaking to background.
    dispatch_scroll(
        cx,
        &store,
        100.0,
        80.0,
        ScrollDelta::Pixels(point(px(0.0), px(-200.0))),
        gpui::TouchPhase::Moved,
        Default::default(),
    );
    dispatch_scroll(
        cx,
        &store,
        100.0,
        80.0,
        ScrollDelta::Pixels(point(px(0.0), px(-80.0))),
        gpui::TouchPhase::Moved,
        Default::default(),
    );
    draw_frame(cx, &store);

    assert!(
        (cx.read_entity(&store, |s, cx| s.node_scroll_offset(201, cx))
            .y
            - 200.0)
            .abs()
            < 0.1,
        "vertical wheel over inner horizontal ScrollView must chain to outer portal vertical ScrollView"
    );
    assert_eq!(
        cx.read_entity(&store, |s, cx| s.node_scroll_offset(203, cx))
            .x,
        0.0
    );
    assert_eq!(
        cx.read_entity(&store, |s, cx| s.node_scroll_offset(2, cx))
            .y,
        0.0,
        "portal nested scroll must never escape portal into background ScrollView"
    );
}

#[gpui::test]
fn portal_does_not_block_root_capture_press_reset_after_host_claimed_press(
    cx: &mut TestAppContext,
) {
    crate::builtins::modal::register();
    let ops = vec![
        make_node(1, -1, 0, "View", [0.0, 0.0, 400.0, 300.0], |_| {}),
        make_node(200, 1, 0, "ModalHostView", [0.0, 0.0, 400.0, 300.0], |op| {
            op.extension_props_json = r#"{"visible":true}"#.into();
        }),
        make_node(201, 200, 0, "View", [40.0, 40.0, 120.0, 40.0], |_| {}),
    ];
    let store = mount_sized(cx, 400.0, 300.0, ops);

    // Simulate a previous press inside a host container leaving PRESS_CLAIMED set.
    crate::events::claim_press();
    let window = store.read_with(cx, |s, _| s.window);
    cx.update_window(window, |_, window, cx| {
        window.dispatch_event(
            PlatformInput::MouseDown(gpui::MouseDownEvent {
                button: gpui::MouseButton::Left,
                position: point(px(80.0), px(60.0)),
                click_count: 1,
                ..Default::default()
            }),
            cx,
        );
        window.dispatch_event(
            PlatformInput::MouseUp(gpui::MouseUpEvent {
                button: gpui::MouseButton::Left,
                position: point(px(80.0), px(60.0)),
                click_count: 1,
                ..Default::default()
            }),
            cx,
        );
    })
    .unwrap();
    cx.run_until_parked();

    let dispatched: Vec<(i32, String)> = cx
        .read_entity(&store, |s, _| s.host.take_dispatched_events())
        .into_iter()
        .map(|(tag, name, _)| (tag, name))
        .collect();
    assert!(
        dispatched.contains(&(201, "topTouchStart".into()))
            && dispatched.contains(&(201, "topTouchEnd".into())),
        "press inside visible portal must still reset root capture press state, got {dispatched:?}"
    );
}
