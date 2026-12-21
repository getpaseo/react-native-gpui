//! A drag that starts on a component renderer's node, delivered to its
//! `on_drag` hook.
//!
//! A left press on a node whose `InputSpec` asks for `drag` is remembered. Once
//! the pointer has moved `THRESHOLD` points the drag starts, so a click on a
//! link or a button inside the component never becomes one. The moves after that
//! are listened for on the whole surface in the capture phase, as a `Text`
//! selection is, because the node's own listeners only hear a pointer that is
//! over it. Without `capture_pointer` the component is told about the moves that
//! are inside its box, which is what `capture_pointer` is the opt-out of.
//!
//! A component holding the pointer owns its moves, so they stop at the surface
//! and do not reach the nodes under the pointer.
//!
//! The release ends the drag wherever it happens, so a drag never waits for a
//! pointer that will not come back. A drag whose button was released out of
//! sight, or whose window lost the pointer, is cancelled.

use crate::drag_drop::THRESHOLD;
use crate::events::Button;
use crate::extensions::input::DragPhase;
use crate::node_view::{run_component_hook, ComponentHook};
use crate::store::store_from;
use gpui::{
    App, DispatchPhase, Modifiers, MouseButton, MouseMoveEvent, MouseUpEvent, Pixels, Point, Window,
};

#[derive(Clone)]
struct Session {
    tag: i32,
    origin: Point<Pixels>,
    /// Where the pointer was last, for a cancel that has no event of its own.
    last: Point<Pixels>,
    modifiers: Modifiers,
    started: bool,
    captured: bool,
}

/// The drag in progress, if any. One pointer, so one at a time.
#[derive(Default)]
struct ActiveDrag(Option<Session>);

impl gpui::Global for ActiveDrag {}

/// A left press landed on the component with `tag`. `captured` is whether its
/// `on_mouse_down` already asked to hold the pointer.
pub(crate) fn press(
    window: &mut Window,
    cx: &mut App,
    tag: i32,
    position: Point<Pixels>,
    captured: bool,
) {
    // A press that arrives while another is held means the earlier release was
    // lost.
    cancel(window, cx);
    cx.set_global(ActiveDrag(Some(Session {
        tag,
        origin: position,
        last: position,
        modifiers: Modifiers::default(),
        started: false,
        captured,
    })));
}

/// Follows the pointer for the drag in progress, wherever it goes.
pub(crate) fn follow(window: &mut Window) {
    window.on_mouse_event(|event: &MouseMoveEvent, phase, window, cx| {
        if phase == DispatchPhase::Capture {
            moved(event, window, cx);
        }
    });
    window.on_mouse_event(|event: &MouseUpEvent, phase, window, cx| {
        if phase == DispatchPhase::Capture && event.button == MouseButton::Left {
            released(event, window, cx);
        }
    });
}

/// Ends the drag in progress as cancelled, for a window that lost the pointer.
pub(crate) fn cancel(window: &mut Window, cx: &mut App) {
    let Some(session) = take(cx) else {
        return;
    };
    if session.started {
        deliver(window, cx, &session, DragPhase::Cancel, session.last);
    }
}

fn take(cx: &mut App) -> Option<Session> {
    cx.try_global::<ActiveDrag>()?;
    cx.global_mut::<ActiveDrag>().0.take()
}

fn current(cx: &App) -> Option<Session> {
    cx.try_global::<ActiveDrag>()?.0.clone()
}

fn moved(event: &MouseMoveEvent, window: &mut Window, cx: &mut App) {
    let Some(mut session) = current(cx) else {
        return;
    };
    let Some(store) = store_from(cx) else {
        take(cx);
        return;
    };
    let (exists, contains) = {
        let tree = store.read(cx).tree.borrow();
        match tree.nodes.get(&session.tag) {
            Some(node) => (true, node.contains_window_point(event.position)),
            None => (false, false),
        }
    };
    if !exists {
        // The component was unmounted mid-drag; its state went with it.
        take(cx);
        return;
    }
    session.last = event.position;
    session.modifiers = event.modifiers;
    if event.pressed_button != Some(MouseButton::Left) {
        cx.set_global(ActiveDrag(Some(session)));
        cancel(window, cx);
        return;
    }
    let phase = if session.started {
        if !session.captured && !contains {
            cx.set_global(ActiveDrag(Some(session)));
            return;
        }
        DragPhase::Move
    } else {
        let dx = f32::from(event.position.x - session.origin.x);
        let dy = f32::from(event.position.y - session.origin.y);
        if (dx * dx + dy * dy).sqrt() < THRESHOLD {
            cx.set_global(ActiveDrag(Some(session)));
            return;
        }
        session.started = true;
        DragPhase::Start
    };
    cx.set_global(ActiveDrag(Some(session.clone())));
    let captured = deliver(window, cx, &session, phase, event.position);
    if captured {
        // A component holding the pointer owns its moves: nodes under the
        // pointer must not hover or take them as a touch.
        cx.stop_propagation();
    }
    // A hook that ended the drag some other way leaves nothing to update.
    if let Some(Session { tag, .. }) = current(cx) {
        if tag == session.tag {
            cx.global_mut::<ActiveDrag>()
                .0
                .as_mut()
                .expect("current")
                .captured = captured;
        }
    }
}

fn released(event: &MouseUpEvent, window: &mut Window, cx: &mut App) {
    let Some(mut session) = take(cx) else {
        return;
    };
    session.last = event.position;
    session.modifiers = event.modifiers;
    if session.started {
        deliver(window, cx, &session, DragPhase::End, event.position);
    }
}

/// Runs `on_drag` and returns whether the component holds the pointer after it.
fn deliver(
    window: &mut Window,
    cx: &mut App,
    session: &Session,
    phase: DragPhase,
    position: Point<Pixels>,
) -> bool {
    let Some(store) = store_from(cx) else {
        return session.captured;
    };
    let hosted = {
        let tree = store.read(cx).tree.borrow();
        tree.nodes.get(&session.tag).and_then(|node| {
            crate::extensions::component_renderer(&node.component)
                .and_then(|renderer| tree.renderer_node(session.tag, &*renderer))
        })
    };
    let Some(component) = hosted else {
        return session.captured;
    };
    run_component_hook(
        session.tag,
        &component,
        window,
        cx,
        position,
        Button::Left,
        1,
        session.modifiers,
        ComponentHook::Drag {
            phase,
            captured: session.captured,
        },
    )
}

#[cfg(test)]
mod mounted_tests {
    use crate::events::Button;
    use crate::extensions::input::{
        ButtonSet, DragPhase, InputContext, InputSpec, MouseEvent, Propagation,
    };
    use crate::extensions::{ComponentNode, ComponentRenderer};
    use crate::mount_harness::{apply_ops, op, store_with_root, Mouse};
    use crate::store::ViewStore;
    use gpui::TestAppContext;
    use rn_gpui_sys::ffi::{MountKind, MountOp, RectF, TextFragmentFlat};
    use std::sync::{Arc, Mutex};

    const WIDGET: i32 = 4;
    const NEIGHBOUR: i32 = 5;
    const TEXT_TAG: i32 = 3;

    #[derive(Clone, Copy, PartialEq)]
    enum Capture {
        Never,
        OnDown,
        OnStart,
    }

    /// What a test's component does with the input it is given.
    #[derive(Clone, Copy)]
    struct Behavior {
        drag: bool,
        hear_press: bool,
        stop_on_down: bool,
        capture: Capture,
        claim_selection_on_start: bool,
        hover: bool,
    }

    impl Behavior {
        const DRAGGABLE: Behavior = Behavior {
            drag: true,
            hear_press: true,
            stop_on_down: false,
            capture: Capture::Never,
            claim_selection_on_start: false,
            hover: false,
        };
    }

    struct DragWidget {
        behavior: Behavior,
        log: Arc<Mutex<Vec<String>>>,
    }

    impl DragWidget {
        fn note(&self, entry: String) {
            self.log.lock().unwrap().push(entry);
        }
    }

    impl ComponentRenderer for DragWidget {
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
                mouse_buttons: if self.behavior.hear_press {
                    ButtonSet::one(Button::Left)
                } else {
                    ButtonSet::NONE
                },
                drag: self.behavior.drag,
                hover: self.behavior.hover,
                ..InputSpec::default()
            }
        }

        fn claims_press(&self, _node: &ComponentNode) -> bool {
            true
        }

        fn on_mouse_down(
            &self,
            node: &ComponentNode,
            _event: &MouseEvent,
            cx: &mut InputContext<'_>,
        ) -> Propagation {
            self.note(format!("{} down", node.tag));
            if self.behavior.capture == Capture::OnDown {
                cx.capture_pointer();
            }
            if self.behavior.stop_on_down {
                Propagation::Stop
            } else {
                Propagation::Continue
            }
        }

        fn on_mouse_up(
            &self,
            node: &ComponentNode,
            _event: &MouseEvent,
            _cx: &mut InputContext<'_>,
        ) -> Propagation {
            self.note(format!("{} up", node.tag));
            Propagation::Continue
        }

        fn on_hover(&self, node: &ComponentNode, hovered: bool, _cx: &mut InputContext<'_>) {
            self.note(format!("{} hover {hovered}", node.tag));
        }

        fn on_drag(
            &self,
            node: &ComponentNode,
            phase: DragPhase,
            event: &MouseEvent,
            cx: &mut InputContext<'_>,
        ) -> Propagation {
            self.note(format!(
                "{} {phase:?} ({:.0},{:.0})",
                node.tag,
                f32::from(event.local.x),
                f32::from(event.local.y)
            ));
            if phase == DragPhase::Start {
                if self.behavior.capture == Capture::OnStart {
                    cx.capture_pointer();
                }
                if self.behavior.claim_selection_on_start {
                    cx.claim_selection();
                    cx.request_frame();
                }
            }
            Propagation::Continue
        }

        fn clear_selection(&self, node: &ComponentNode, _cx: &mut gpui::App) {
            self.note(format!("{} cleared", node.tag));
        }
    }

    fn widget_ops(component: &'static str, tag: i32, x: f32, w: f32) -> Vec<MountOp> {
        let mut create = op(MountKind::Create, tag, -1, component);
        create.frame = RectF {
            x,
            y: 60.0,
            w,
            h: 30.0,
        };
        vec![create, op(MountKind::Insert, tag, 1, component)]
    }

    fn text_ops() -> Vec<MountOp> {
        let mut create = op(MountKind::Create, TEXT_TAG, -1, "Paragraph");
        create.frame = RectF {
            x: 10.0,
            y: 10.0,
            w: 150.0,
            h: 40.0,
        };
        create.has_paragraph = true;
        create.paragraph.selectable = true;
        create.paragraph.fragments = vec![TextFragmentFlat {
            text: "hello big world of selectable text".into(),
            font_size: 16.0,
            font_weight: 400,
            ..Default::default()
        }];
        vec![create, op(MountKind::Insert, TEXT_TAG, 1, "Paragraph")]
    }

    /// A text, a draggable widget at (10, 60) 120 wide and 30 tall, and a
    /// neighbour that listens for hover, under a 200 by 100 surface.
    fn mount(
        cx: &mut TestAppContext,
        component: &'static str,
        behavior: Behavior,
    ) -> (gpui::Entity<ViewStore>, Mouse, Arc<Mutex<Vec<String>>>) {
        let log = Arc::new(Mutex::new(Vec::new()));
        crate::extensions::register_component_renderer(
            component,
            Arc::new(DragWidget {
                behavior,
                log: log.clone(),
            }),
        );
        let neighbour: &'static str = Box::leak(format!("{component}Neighbour").into_boxed_str());
        crate::extensions::register_component_renderer(
            neighbour,
            Arc::new(DragWidget {
                behavior: Behavior {
                    drag: false,
                    hear_press: false,
                    hover: true,
                    ..Behavior::DRAGGABLE
                },
                log: log.clone(),
            }),
        );
        let store = store_with_root(cx);
        // Window coordinates are the content's, as the positions below assume.
        crate::desktop::gpui_menu::set_menu_bar_visible(crate::store::APP_SURFACE_ID as u32, false);
        let mut root = op(MountKind::Create, 1, -1, "View");
        root.frame = RectF {
            x: 0.0,
            y: 0.0,
            w: 200.0,
            h: 100.0,
        };
        let mut ops = vec![root, op(MountKind::Insert, 1, -1, "View")];
        ops.extend(text_ops());
        ops.extend(widget_ops(component, WIDGET, 10.0, 120.0));
        ops.extend(widget_ops(neighbour, NEIGHBOUR, 140.0, 40.0));
        apply_ops(cx, &store, ops);
        let mouse = Mouse::new(cx, &store);
        (store, mouse, log)
    }

    fn log_of(log: &Arc<Mutex<Vec<String>>>) -> Vec<String> {
        log.lock().unwrap().clone()
    }

    fn drags(log: &Arc<Mutex<Vec<String>>>) -> Vec<String> {
        log_of(log)
            .into_iter()
            .filter(|entry| {
                ["Start", "Move", "End", "Cancel"]
                    .iter()
                    .any(|phase| entry.contains(phase))
            })
            .collect()
    }

    #[gpui::test]
    fn a_click_is_not_a_drag(cx: &mut TestAppContext) {
        let (_store, mouse, log) = mount(cx, "ClickWidget", Behavior::DRAGGABLE);
        mouse.press(cx, 20.0, 70.0);
        // Within the threshold, as a hand's jitter is.
        mouse.drag_to(cx, 22.0, 71.0);
        mouse.release(cx, 22.0, 71.0);
        assert_eq!(log_of(&log), vec!["4 down", "4 up"]);
    }

    #[gpui::test]
    fn a_drag_starts_past_the_threshold_and_reports_where_the_pointer_is(cx: &mut TestAppContext) {
        let (_store, mouse, log) = mount(cx, "InsideWidget", Behavior::DRAGGABLE);
        mouse.press(cx, 20.0, 70.0);
        mouse.drag_to(cx, 22.0, 71.0);
        // Start carries where the pointer is now, not where it was pressed.
        mouse.drag_to(cx, 40.0, 75.0);
        mouse.drag_to(cx, 60.0, 80.0);
        mouse.release(cx, 65.0, 82.0);
        assert_eq!(
            drags(&log),
            vec!["4 Start (30,15)", "4 Move (50,20)", "4 End (55,22)"]
        );
    }

    #[gpui::test]
    fn a_drag_only_hears_moves_inside_its_box_without_the_pointer_captured(
        cx: &mut TestAppContext,
    ) {
        let (_store, mouse, log) = mount(cx, "UncapturedWidget", Behavior::DRAGGABLE);
        mouse.press(cx, 20.0, 70.0);
        mouse.drag_to(cx, 40.0, 75.0);
        // Past the widget's right edge, still inside the window.
        mouse.drag_to(cx, 170.0, 75.0);
        mouse.drag_to(cx, 60.0, 75.0);
        mouse.release(cx, 190.0, 95.0);
        assert_eq!(
            drags(&log),
            vec!["4 Start (30,15)", "4 Move (50,15)", "4 End (180,35)"],
            "the drag still ends when the release is outside"
        );
    }

    #[gpui::test]
    fn a_captured_pointer_keeps_reporting_outside_the_box(cx: &mut TestAppContext) {
        for (component, capture) in [
            ("CapturedOnStartWidget", Capture::OnStart),
            ("CapturedOnDownWidget", Capture::OnDown),
        ] {
            let (_store, mouse, log) = mount(
                cx,
                component,
                Behavior {
                    capture,
                    ..Behavior::DRAGGABLE
                },
            );
            mouse.press(cx, 20.0, 70.0);
            mouse.drag_to(cx, 40.0, 75.0);
            mouse.drag_to(cx, 190.0, 95.0);
            mouse.drag_to(cx, 5.0, 50.0);
            mouse.release(cx, 190.0, 10.0);
            assert_eq!(
                drags(&log),
                vec![
                    "4 Start (30,15)",
                    "4 Move (180,35)",
                    "4 Move (-5,-10)",
                    "4 End (180,-50)"
                ],
                "{component}"
            );
        }
    }

    #[gpui::test]
    fn a_press_the_component_stops_still_becomes_a_drag(cx: &mut TestAppContext) {
        // The Markdown renderer stops a press on a link, and a drag that starts
        // on a link must still select.
        let (_store, mouse, log) = mount(
            cx,
            "StoppingWidget",
            Behavior {
                stop_on_down: true,
                ..Behavior::DRAGGABLE
            },
        );
        mouse.press(cx, 20.0, 70.0);
        mouse.drag_to(cx, 40.0, 75.0);
        mouse.drag_to(cx, 60.0, 80.0);
        mouse.release(cx, 60.0, 80.0);
        assert_eq!(
            drags(&log),
            vec!["4 Start (30,15)", "4 Move (50,20)", "4 End (50,20)"]
        );
        assert_eq!(log_of(&log)[0], "4 down");
    }

    #[gpui::test]
    fn a_component_that_does_not_ask_for_drag_is_not_told_of_one(cx: &mut TestAppContext) {
        let (_store, mouse, log) = mount(
            cx,
            "NoDragWidget",
            Behavior {
                drag: false,
                ..Behavior::DRAGGABLE
            },
        );
        mouse.press(cx, 20.0, 70.0);
        mouse.drag_to(cx, 60.0, 80.0);
        mouse.release(cx, 60.0, 80.0);
        assert!(drags(&log).is_empty(), "{:?}", log_of(&log));
    }

    #[gpui::test]
    fn a_component_can_drag_without_hearing_the_press(cx: &mut TestAppContext) {
        let (_store, mouse, log) = mount(
            cx,
            "DragOnlyWidget",
            Behavior {
                hear_press: false,
                ..Behavior::DRAGGABLE
            },
        );
        mouse.press(cx, 20.0, 70.0);
        mouse.drag_to(cx, 40.0, 75.0);
        mouse.release(cx, 40.0, 75.0);
        assert_eq!(drags(&log), vec!["4 Start (30,15)", "4 End (30,15)"]);
    }

    #[gpui::test]
    fn a_hook_can_take_the_selection_and_repaint_during_a_drag(cx: &mut TestAppContext) {
        let (store, mouse, _log) = mount(
            cx,
            "SelectingWidget",
            Behavior {
                claim_selection_on_start: true,
                ..Behavior::DRAGGABLE
            },
        );
        // The text holds the selection first.
        mouse.press(cx, 11.0, 20.0);
        mouse.drag_to(cx, 90.0, 20.0);
        mouse.release(cx, 90.0, 20.0);
        let held = |cx: &mut TestAppContext| {
            cx.update(|app| {
                app.try_global::<crate::builtins::text_select::ActiveSelection>()
                    .and_then(|active| active.0)
            })
        };
        assert_eq!(held(cx), Some(TEXT_TAG));

        mouse.press(cx, 20.0, 70.0);
        mouse.drag_to(cx, 40.0, 75.0);
        cx.run_until_parked();
        mouse.release(cx, 40.0, 75.0);
        assert_eq!(held(cx), Some(WIDGET));
        let text_selection = cx.update(|app| {
            store
                .read(app)
                .tree
                .borrow()
                .nodes
                .get(&TEXT_TAG)
                .unwrap()
                .text_selection
                .clone()
        });
        assert_eq!(text_selection, 0..0, "the text lost the selection");
    }

    #[gpui::test]
    fn a_text_still_selects_by_dragging_beside_a_draggable_component(cx: &mut TestAppContext) {
        let (store, mouse, log) = mount(cx, "BesideWidget", Behavior::DRAGGABLE);
        mouse.press(cx, 11.0, 20.0);
        for x in [20.0, 35.0, 60.0, 90.0] {
            mouse.drag_to(cx, x, 20.0);
        }
        // Over the widget on the way out: it did not take this press.
        mouse.drag_to(cx, 60.0, 75.0);
        mouse.release(cx, 60.0, 75.0);
        let selected = cx.update(|app| {
            store
                .read(app)
                .tree
                .borrow()
                .nodes
                .get(&TEXT_TAG)
                .unwrap()
                .text_selection
                .clone()
        });
        assert!(selected.end > 3, "got {selected:?}");
        assert!(drags(&log).is_empty(), "{:?}", log_of(&log));
    }

    #[gpui::test]
    fn a_captured_drag_does_not_hover_the_nodes_it_crosses(cx: &mut TestAppContext) {
        let (_store, mouse, log) = mount(
            cx,
            "IsolatingWidget",
            Behavior {
                capture: Capture::OnStart,
                ..Behavior::DRAGGABLE
            },
        );
        mouse.press(cx, 20.0, 70.0);
        mouse.drag_to(cx, 40.0, 75.0);
        // Over the neighbour, which listens for hover.
        mouse.drag_to(cx, 160.0, 75.0);
        mouse.release(cx, 160.0, 75.0);
        assert!(
            !log_of(&log).iter().any(|entry| entry.contains("hover")),
            "{:?}",
            log_of(&log)
        );
        assert!(drags(&log).contains(&"4 Move (150,15)".to_string()));
    }

    #[gpui::test]
    fn a_drag_the_window_lets_go_of_is_cancelled(cx: &mut TestAppContext) {
        let (store, mouse, log) = mount(cx, "CancelledWidget", Behavior::DRAGGABLE);
        let window = store.read_with(cx, |store, _| store.window);
        mouse.press(cx, 20.0, 70.0);
        mouse.drag_to(cx, 40.0, 75.0);
        // The window went inactive: the pointer is not the app's any more.
        window
            .update(cx, |_, window, app| {
                crate::events::cancel_presses(window, app)
            })
            .unwrap();
        mouse.drag_to(cx, 60.0, 75.0);
        mouse.release(cx, 60.0, 75.0);
        assert_eq!(drags(&log), vec!["4 Start (30,15)", "4 Cancel (30,15)"]);
    }

    #[gpui::test]
    fn a_release_nobody_saw_cancels_the_drag(cx: &mut TestAppContext) {
        let (_store, mouse, log) = mount(cx, "LostReleaseWidget", Behavior::DRAGGABLE);
        mouse.press(cx, 20.0, 70.0);
        mouse.drag_to(cx, 40.0, 75.0);
        // The button came up outside the window, so the next move says none is
        // held.
        mouse.hover_to(cx, 60.0, 75.0);
        mouse.drag_to(cx, 70.0, 75.0);
        assert_eq!(drags(&log), vec!["4 Start (30,15)", "4 Cancel (50,15)"]);
    }

    #[gpui::test]
    fn a_component_unmounted_mid_drag_is_not_called_again(cx: &mut TestAppContext) {
        let (store, mouse, log) = mount(cx, "UnmountedWidget", Behavior::DRAGGABLE);
        mouse.press(cx, 20.0, 70.0);
        mouse.drag_to(cx, 40.0, 75.0);
        apply_ops(
            cx,
            &store,
            vec![
                op(MountKind::Remove, WIDGET, 1, "UnmountedWidget"),
                op(MountKind::Delete, WIDGET, -1, "UnmountedWidget"),
            ],
        );
        mouse.drag_to(cx, 60.0, 75.0);
        mouse.release(cx, 60.0, 75.0);
        assert_eq!(drags(&log), vec!["4 Start (30,15)"]);
        // A later press elsewhere starts clean.
        mouse.press(cx, 11.0, 20.0);
        mouse.drag_to(cx, 60.0, 20.0);
        mouse.release(cx, 60.0, 20.0);
        assert_eq!(drags(&log), vec!["4 Start (30,15)"]);
    }
}
