//! Real presses through overlapping nodes: what `pointerEvents` lets through,
//! inside a drag region and out of it, and where a context menu goes.

use crate::desktop::context_menu::{
    fake_model, ContextMenuPresenterGlobal, FakeContextMenu, FakeContextMenuGlobal,
};
use crate::events::{POINTER_EVENTS_BOX_NONE, POINTER_EVENTS_NONE};
use crate::extensions::input::{ContextMenuTrigger, InputContext, InputSpec, Propagation};
use crate::extensions::{ComponentNode, ComponentRenderer};
use crate::mount_harness::{apply_ops, op, store_with_root, Mouse};
use crate::store::{ViewStore, APP_SURFACE_ID};
use gpui::{point, px, AppContext as _, PlatformInput, ScrollDelta, ScrollEvent, TestAppContext};
use rn_gpui_sys::ffi::{MountKind, MountOp, RectF, TextFragmentFlat};
use std::sync::{Arc, Mutex};

/// A component that asks for context menus, notes where each was asked for and
/// answers with `propagation`.
struct MenuComponent {
    asked: Arc<Mutex<Vec<(f32, f32)>>>,
    propagation: Propagation,
}

impl ComponentRenderer for MenuComponent {
    fn render(
        &self,
        _node: &ComponentNode,
        _window: &mut gpui::Window,
        _cx: &mut gpui::App,
    ) -> Option<gpui::AnyElement> {
        None
    }

    fn input(&self, _node: &ComponentNode) -> InputSpec {
        InputSpec {
            context_menu: true,
            ..InputSpec::default()
        }
    }

    fn on_context_menu(
        &self,
        _node: &ComponentNode,
        event: &ContextMenuTrigger,
        _cx: &mut InputContext<'_>,
    ) -> Propagation {
        self.asked
            .lock()
            .unwrap()
            .push((f32::from(event.local.x), f32::from(event.local.y)));
        self.propagation
    }
}

fn menu_component(
    component: &'static str,
    propagation: Propagation,
) -> Arc<Mutex<Vec<(f32, f32)>>> {
    let asked = Arc::new(Mutex::new(Vec::new()));
    crate::extensions::register_component_renderer(
        component,
        Arc::new(MenuComponent {
            asked: asked.clone(),
            propagation,
        }),
    );
    asked
}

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

fn mount(cx: &mut TestAppContext, nodes: Vec<[MountOp; 2]>) -> gpui::Entity<ViewStore> {
    let store = store_with_root(cx);
    apply_ops(cx, &store, nodes.into_iter().flatten().collect());
    cx.update(|app| {
        let fake = std::rc::Rc::new(FakeContextMenu::new());
        app.set_global(FakeContextMenuGlobal(fake.clone()));
        app.set_global(ContextMenuPresenterGlobal(fake));
    });
    store
}

/// The events sent to JS since the last call, as `(tag, name)`.
fn events(cx: &mut TestAppContext, store: &gpui::Entity<ViewStore>) -> Vec<(i32, String)> {
    cx.run_until_parked();
    cx.read_entity(store, |store, _| store.host.take_dispatched_events())
        .into_iter()
        .map(|(tag, name, _)| (tag, name))
        .collect()
}

fn sent(events: &[(i32, String)], tag: i32, name: &str) -> bool {
    events.iter().any(|(t, n)| *t == tag && n == name)
}

fn menus_shown(cx: &mut TestAppContext) -> u64 {
    cx.run_until_parked();
    cx.update(|app| fake_model(app).unwrap())["shown"]
        .as_u64()
        .unwrap()
}

fn click(cx: &mut TestAppContext, mouse: &Mouse, x: f32, y: f32) {
    mouse.press(cx, x, y);
    mouse.release(cx, x, y);
}

/// A `pointerEvents="none"` view over the whole window, with an ordinary child,
/// painted in front of everything inserted before `index`.
fn overlay(index: i32) -> Vec<[MountOp; 2]> {
    vec![
        node(90, 1, index, "View", [0.0, 0.0, 200.0, 100.0], |op| {
            op.view.pointer_events = POINTER_EVENTS_NONE
        }),
        node(91, 90, 0, "View", [0.0, 0.0, 200.0, 100.0], |_| {}),
    ]
}

#[gpui::test]
fn a_right_press_passes_through_a_pointer_events_none_overlay(cx: &mut TestAppContext) {
    let mut nodes = vec![
        node(1, -1, 0, "View", [0.0, 0.0, 200.0, 100.0], |_| {}),
        node(2, 1, 0, "View", [0.0, 0.0, 100.0, 100.0], |op| {
            op.view.on_context_menu = true
        }),
    ];
    nodes.extend(overlay(1));
    let store = mount(cx, nodes);
    let mouse = Mouse::new(cx, &store);
    events(cx, &store);

    mouse.right_press(cx, 20.0, 20.0);

    let sent_events = events(cx, &store);
    assert!(sent(&sent_events, 2, "topPointerDown"), "{sent_events:?}");
    assert!(sent(&sent_events, 2, "topContextMenu"), "{sent_events:?}");
}

#[gpui::test]
fn a_right_press_under_an_overlay_reaches_text_inputs_text_and_components(cx: &mut TestAppContext) {
    let asked = menu_component("PressTestMenuUnderOverlay", Propagation::Stop);
    let text = |op: &mut MountOp| {
        op.has_paragraph = true;
        op.paragraph.fragments = vec![TextFragmentFlat {
            text: "text".into(),
            font_size: 14.0,
            font_weight: 400,
            ..Default::default()
        }];
    };
    let mut nodes = vec![
        node(1, -1, 0, "View", [0.0, 0.0, 200.0, 100.0], |_| {}),
        node(2, 1, 0, "TextInput", [0.0, 0.0, 60.0, 40.0], |op| {
            text(op);
            op.extension_props_json = r#"{"text":"text","eventCount":0}"#.into();
        }),
        node(3, 1, 1, "Paragraph", [70.0, 0.0, 60.0, 40.0], |op| {
            text(op);
            op.paragraph.selectable = true;
        }),
        node(
            4,
            1,
            2,
            "PressTestMenuUnderOverlay",
            [140.0, 0.0, 60.0, 40.0],
            |_| {},
        ),
    ];
    nodes.extend(overlay(3));
    let store = mount(cx, nodes);
    cx.update(crate::text::install_measure_handler);
    let mouse = Mouse::new(cx, &store);

    mouse.right_press(cx, 10.0, 10.0);
    assert_eq!(menus_shown(cx), 1, "the text input's menu");
    mouse.right_press(cx, 75.0, 8.0);
    assert_eq!(menus_shown(cx), 2, "the selectable text's menu");
    mouse.right_press(cx, 150.0, 10.0);
    cx.run_until_parked();
    assert_eq!(asked.lock().unwrap().len(), 1, "the component's hook");
}

/// A title bar holding a row laid out as a pressable highlight with its content
/// as a sibling in front of it.
fn title_bar_row(content_events: u8) -> Vec<[MountOp; 2]> {
    vec![
        node(1, -1, 0, "View", [0.0, 0.0, 200.0, 100.0], |op| {
            op.view.desktop_drag_region = true
        }),
        node(2, 1, 0, "View", [0.0, 0.0, 200.0, 36.0], |_| {}),
        node(3, 2, 0, "View", [0.0, 0.0, 200.0, 36.0], |op| {
            op.view.focusable = true
        }),
        node(4, 2, 1, "View", [0.0, 0.0, 200.0, 36.0], move |op| {
            op.view.pointer_events = content_events
        }),
    ]
}

fn area(
    cx: &mut TestAppContext,
    store: &gpui::Entity<ViewStore>,
    tag: i32,
) -> Option<gpui::WindowControlArea> {
    cx.update(|app| store.read(app).tree.borrow().nodes[&tag].window_control_area())
}

#[gpui::test]
fn pointer_events_none_content_in_a_drag_region_lets_a_press_reach_the_button_behind_it(
    cx: &mut TestAppContext,
) {
    let mut nodes = title_bar_row(POINTER_EVENTS_NONE);
    nodes.push(node(5, 4, 0, "View", [10.0, 8.0, 50.0, 20.0], |_| {}));
    let store = mount(cx, nodes);
    let mouse = Mouse::new(cx, &store);
    events(cx, &store);

    click(cx, &mouse, 20.0, 18.0);

    let sent_events = events(cx, &store);
    assert!(sent(&sent_events, 3, "topTouchStart"), "{sent_events:?}");
    assert!(sent(&sent_events, 3, "topTouchEnd"), "{sent_events:?}");
    assert_eq!(area(cx, &store, 4), None);
    assert_eq!(area(cx, &store, 5), None);
}

#[gpui::test]
fn a_pointer_events_none_subtree_is_no_part_of_a_drag_region(cx: &mut TestAppContext) {
    let store = mount(
        cx,
        vec![
            node(1, -1, 0, "View", [0.0, 0.0, 200.0, 100.0], |op| {
                op.view.desktop_drag_region = true
            }),
            node(2, 1, 0, "View", [0.0, 0.0, 200.0, 36.0], |op| {
                op.view.pointer_events = POINTER_EVENTS_NONE
            }),
            node(3, 2, 0, "View", [0.0, 0.0, 50.0, 36.0], |_| {}),
            node(4, 3, 0, "View", [0.0, 0.0, 20.0, 36.0], |op| {
                op.view.desktop_drag_region = true
            }),
        ],
    );

    assert_eq!(area(cx, &store, 1), Some(gpui::WindowControlArea::Drag));
    for tag in [2, 3, 4] {
        assert_eq!(area(cx, &store, tag), None, "node {tag}");
    }

    apply_ops(cx, &store, {
        let mut shown = op(MountKind::Update, 2, -1, "View");
        shown.frame = RectF {
            x: 0.0,
            y: 0.0,
            w: 200.0,
            h: 36.0,
        };
        vec![shown]
    });
    for tag in [2, 3, 4] {
        assert_eq!(
            area(cx, &store, tag),
            Some(gpui::WindowControlArea::Drag),
            "node {tag} drags again once the view takes pointer events"
        );
    }
}

#[gpui::test]
fn a_box_none_view_in_a_drag_region_passes_presses_and_keeps_its_children(cx: &mut TestAppContext) {
    let mut nodes = title_bar_row(POINTER_EVENTS_BOX_NONE);
    nodes.push(node(5, 4, 0, "View", [150.0, 0.0, 50.0, 36.0], |op| {
        op.view.focusable = true
    }));
    nodes.push(node(6, 4, 1, "View", [100.0, 0.0, 20.0, 36.0], |_| {}));
    let store = mount(cx, nodes);
    let mouse = Mouse::new(cx, &store);
    events(cx, &store);

    click(cx, &mouse, 20.0, 18.0);
    let beside = events(cx, &store);
    assert!(sent(&beside, 3, "topTouchStart"), "{beside:?}");

    click(cx, &mouse, 160.0, 18.0);
    let on_child = events(cx, &store);
    assert!(sent(&on_child, 5, "topTouchStart"), "{on_child:?}");

    assert_eq!(area(cx, &store, 4), None);
    assert_eq!(area(cx, &store, 6), Some(gpui::WindowControlArea::Drag));
}

#[gpui::test]
fn a_component_that_continues_hands_the_menu_to_the_view_around_it(cx: &mut TestAppContext) {
    // Two presses at one spot within a few milliseconds read as one press, so
    // each case presses its own.
    for (component, propagation, reaches_parent, x) in [
        ("PressTestMenuContinues", Propagation::Continue, true, 20.0),
        ("PressTestMenuStops", Propagation::Stop, false, 30.0),
    ] {
        let asked = menu_component(component, propagation);
        let store = mount(
            cx,
            vec![
                node(1, -1, 0, "View", [0.0, 0.0, 200.0, 100.0], |op| {
                    op.view.on_context_menu = true
                }),
                node(2, 1, 0, component, [10.0, 10.0, 80.0, 40.0], |_| {}),
            ],
        );
        let mouse = Mouse::new(cx, &store);
        events(cx, &store);

        mouse.right_press(cx, x, 20.0);

        let sent_events = events(cx, &store);
        assert_eq!(asked.lock().unwrap().len(), 1);
        assert_eq!(
            sent(&sent_events, 1, "topContextMenu"),
            reaches_parent,
            "{component}: {sent_events:?}"
        );
    }
}

#[gpui::test]
fn a_context_menu_position_is_local_to_a_nested_component_after_scrolling(cx: &mut TestAppContext) {
    let asked = menu_component("PressTestMenuInScroll", Propagation::Stop);
    let store = mount(
        cx,
        vec![
            node(1, -1, 0, "ScrollView", [0.0, 0.0, 200.0, 100.0], |op| {
                op.view.background_color = 0xff20_2020;
                op.extension_props_json = r#"{"contentWidth":200,"contentHeight":400}"#.into();
            }),
            node(2, 1, 0, "View", [0.0, 40.0, 200.0, 100.0], |_| {}),
            node(
                3,
                2,
                0,
                "PressTestMenuInScroll",
                [10.0, 20.0, 80.0, 40.0],
                |_| {},
            ),
        ],
    );
    let mouse = Mouse::new(cx, &store);
    // The harness draws no in-window menu bar, so none may be reserved.
    crate::desktop::gpui_menu::set_menu_bar_visible(APP_SURFACE_ID as u32, false);
    let window = store.read_with(cx, |store, _| store.window);
    window
        .update(cx, |_, window, _| window.set_scroll_layers(true))
        .unwrap();
    mouse.hover_to(cx, 100.0, 50.0);
    mouse.send(
        cx,
        PlatformInput::Scroll(ScrollEvent {
            position: point(px(100.0), px(50.0)),
            delta: ScrollDelta::Pixels(point(px(0.0), px(-30.0))),
            ..Default::default()
        }),
    );
    cx.run_until_parked();

    // The component's top left corner is now at (10, 40 + 20 - 30).
    mouse.right_press(cx, 15.0, 35.0);
    cx.run_until_parked();

    assert_eq!(*asked.lock().unwrap(), vec![(5.0, 5.0)]);
}

struct DynamicPortal {
    is_portal: Arc<std::sync::atomic::AtomicBool>,
}

impl ComponentRenderer for DynamicPortal {
    fn render(
        &self,
        _node: &ComponentNode,
        _window: &mut gpui::Window,
        _cx: &mut gpui::App,
    ) -> Option<gpui::AnyElement> {
        None
    }

    fn portal(&self, _props: &serde_json::Value) -> Option<crate::extensions::Portal> {
        if self.is_portal.load(std::sync::atomic::Ordering::Relaxed) {
            Some(crate::extensions::Portal {
                visible: true,
                close_request_event: None,
            })
        } else {
            None
        }
    }
}

fn node_cursor(
    cx: &mut TestAppContext,
    store: &gpui::Entity<ViewStore>,
    tag: i32,
) -> Option<gpui::CursorStyle> {
    cx.update(|app| store.read(app).tree.borrow().nodes[&tag].cursor_style())
}

#[gpui::test]
fn editable_inputs_and_selectable_text_default_to_ibeam_cursor(cx: &mut TestAppContext) {
    let selectable_text = |op: &mut MountOp, selectable: bool, cursor: u8| {
        op.view.cursor = cursor;
        op.has_paragraph = true;
        op.paragraph.selectable = selectable;
        op.paragraph.fragments.push(TextFragmentFlat {
            text: "hello".into(),
            font_size: 14.0,
            color: 0xffff_ffff,
            ..Default::default()
        });
    };
    let store = mount(
        cx,
        vec![
            node(1, -1, 0, "View", [0.0, 0.0, 400.0, 300.0], |_| {}),
            node(2, 1, 0, "TextInput", [0.0, 0.0, 120.0, 32.0], |op| {
                op.extension_props_json = r#"{"text":"abc","editable":true}"#.into();
            }),
            node(3, 1, 1, "TextInput", [0.0, 40.0, 120.0, 32.0], |op| {
                op.view.cursor = 24; // Pointer
                op.extension_props_json = r#"{"text":"abc","editable":true}"#.into();
            }),
            node(4, 1, 2, "TextInput", [0.0, 80.0, 120.0, 32.0], |op| {
                op.view.cursor = 8; // Default (Arrow)
                op.extension_props_json = r#"{"text":"abc","editable":true}"#.into();
            }),
            node(5, 1, 3, "TextInput", [0.0, 120.0, 120.0, 32.0], |op| {
                op.extension_props_json = r#"{"text":"abc","editable":false}"#.into();
            }),
            node(6, 1, 4, "Text", [0.0, 160.0, 120.0, 20.0], |op| {
                selectable_text(op, true, 0);
            }),
            node(7, 1, 5, "Text", [0.0, 185.0, 120.0, 20.0], |op| {
                selectable_text(op, true, 24);
            }),
            node(8, 1, 6, "Text", [0.0, 210.0, 120.0, 20.0], |op| {
                selectable_text(op, true, 8);
            }),
            node(9, 1, 7, "Text", [0.0, 235.0, 120.0, 20.0], |op| {
                selectable_text(op, false, 0);
            }),
            node(10, 1, 8, "View", [0.0, 260.0, 120.0, 30.0], |op| {
                op.view.focusable = true;
            }),
            node(11, 1, 9, "Text", [140.0, 160.0, 120.0, 20.0], |op| {
                selectable_text(op, true, 0);
                op.view.pointer_events = POINTER_EVENTS_NONE;
            }),
            node(12, 1, 10, "TextInput", [140.0, 0.0, 120.0, 32.0], |op| {
                op.extension_props_json = r#"{"text":"abc","editable":true}"#.into();
                op.view.pointer_events = POINTER_EVENTS_NONE;
            }),
        ],
    );

    assert_eq!(node_cursor(cx, &store, 2), Some(gpui::CursorStyle::IBeam));
    assert_eq!(
        node_cursor(cx, &store, 3),
        Some(gpui::CursorStyle::PointingHand)
    );
    assert_eq!(node_cursor(cx, &store, 4), Some(gpui::CursorStyle::Arrow));
    assert_eq!(node_cursor(cx, &store, 5), None);
    assert_eq!(node_cursor(cx, &store, 6), Some(gpui::CursorStyle::IBeam));
    assert_eq!(
        node_cursor(cx, &store, 7),
        Some(gpui::CursorStyle::PointingHand)
    );
    assert_eq!(node_cursor(cx, &store, 8), Some(gpui::CursorStyle::Arrow));
    assert_eq!(node_cursor(cx, &store, 9), None);
    assert_eq!(node_cursor(cx, &store, 10), None);
    assert_eq!(node_cursor(cx, &store, 11), None);
    assert_eq!(node_cursor(cx, &store, 12), None);
}

#[gpui::test]
fn portal_inside_a_drag_region_clears_inherited_window_control_area(cx: &mut TestAppContext) {
    crate::builtins::modal::register();
    let is_portal = Arc::new(std::sync::atomic::AtomicBool::new(false));
    crate::extensions::register_component_renderer(
        "PressTestDynamicPortal",
        Arc::new(DynamicPortal {
            is_portal: is_portal.clone(),
        }),
    );

    let store = mount(
        cx,
        vec![
            node(1, -1, 0, "View", [0.0, 0.0, 300.0, 200.0], |op| {
                op.view.desktop_drag_region = true
            }),
            node(2, 1, 0, "ModalHostView", [10.0, 10.0, 200.0, 120.0], |op| {
                op.extension_props_json = r#"{"visible":true}"#.into();
            }),
            node(3, 2, 0, "View", [0.0, 0.0, 200.0, 120.0], |_| {}),
            node(
                4,
                1,
                1,
                "PressTestDynamicPortal",
                [10.0, 10.0, 200.0, 120.0],
                |_| {},
            ),
            node(5, 4, 0, "View", [0.0, 0.0, 200.0, 120.0], |_| {}),
            node(6, 5, 0, "View", [0.0, 0.0, 100.0, 30.0], |op| {
                op.view.desktop_drag_region = true
            }),
            node(7, 6, 0, "View", [0.0, 0.0, 100.0, 30.0], |_| {}),
        ],
    );

    // Standard ModalHostView is detached on insert and never inherits Drag.
    assert_eq!(area(cx, &store, 1), Some(gpui::WindowControlArea::Drag));
    assert_eq!(area(cx, &store, 2), None);
    assert_eq!(area(cx, &store, 3), None);

    // Before becoming a portal, node 4 is attached under the drag region and inherits Drag.
    assert_eq!(area(cx, &store, 4), Some(gpui::WindowControlArea::Drag));
    assert_eq!(area(cx, &store, 5), Some(gpui::WindowControlArea::Drag));

    // Once node 4 enters portal_tags while still in node 1's children, inheritance resets.
    is_portal.store(true, std::sync::atomic::Ordering::Relaxed);
    let mut update = op(MountKind::Update, 4, 1, "PressTestDynamicPortal");
    update.frame = RectF {
        x: 10.0,
        y: 10.0,
        w: 200.0,
        h: 120.0,
    };
    apply_ops(cx, &store, vec![update]);

    assert_eq!(area(cx, &store, 1), Some(gpui::WindowControlArea::Drag));
    assert_eq!(area(cx, &store, 4), None);
    assert_eq!(area(cx, &store, 5), None);
    assert_eq!(area(cx, &store, 6), Some(gpui::WindowControlArea::Drag));
    assert_eq!(area(cx, &store, 7), Some(gpui::WindowControlArea::Drag));

    let mouse = Mouse::new(cx, &store);
    click(cx, &mouse, 150.0, 80.0);
    let inherited = cx.update(|app| {
        store.read(app).tree.borrow().nodes[&5]
            .inherited
            .window_control_area
    });
    assert_eq!(inherited, None);
}

#[gpui::test]
fn moving_pointer_onto_bare_root_or_box_none_clears_hover(cx: &mut TestAppContext) {
    // The headless test window is 200x100: tag 1 covers [0..150, 0..100] with
    // `box-none`, tag 2 sits inside it at [10..70, 10..50], and [150..200, 0..100]
    // is bare surface root outside all React views.
    let store = mount(
        cx,
        vec![
            node(1, -1, 0, "View", [0.0, 0.0, 150.0, 100.0], |op| {
                op.view.pointer_events = POINTER_EVENTS_BOX_NONE;
            }),
            node(2, 1, 0, "View", [10.0, 10.0, 60.0, 40.0], |_| {}),
        ],
    );
    let mouse = Mouse::new(cx, &store);
    let _ = events(cx, &store);

    // Move onto the control inside the box-none container.
    mouse.hover_to(cx, 30.0, 30.0);
    let entered = events(cx, &store);
    assert!(
        entered
            .iter()
            .any(|(tag, name)| *tag == 2 && name == "topPointerEnter"),
        "expected pointer enter on tag 2, got {entered:?}"
    );
    assert_eq!(
        cx.read_entity(&store, |s, _| s.hovered.borrow().clone()),
        vec![2, 1]
    );

    // Move off the control onto the box-none container's empty region.
    mouse.hover_to(cx, 120.0, 70.0);
    let left_to_box_none = events(cx, &store);
    assert!(
        left_to_box_none
            .iter()
            .any(|(tag, name)| *tag == 2 && name == "topPointerLeave"),
        "moving onto box-none must dispatch topPointerLeave on tag 2, got {left_to_box_none:?}"
    );
    assert!(
        cx.read_entity(&store, |s, _| s.hovered.borrow().is_empty()),
        "hover chain must be empty over box-none area"
    );

    // Re-enter the control, then move outside all React views onto bare root.
    mouse.hover_to(cx, 30.0, 30.0);
    let _ = events(cx, &store);
    assert_eq!(
        cx.read_entity(&store, |s, _| s.hovered.borrow().clone()),
        vec![2, 1]
    );

    mouse.hover_to(cx, 180.0, 50.0);
    let left_to_root = events(cx, &store);
    assert!(
        left_to_root
            .iter()
            .any(|(tag, name)| *tag == 2 && name == "topPointerLeave"),
        "moving onto bare root must dispatch topPointerLeave on tag 2, got {left_to_root:?}"
    );
    assert!(
        cx.read_entity(&store, |s, _| s.hovered.borrow().is_empty()),
        "hover chain must be empty over bare root"
    );
}
