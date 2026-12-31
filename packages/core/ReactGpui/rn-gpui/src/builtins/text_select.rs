//! Selecting the text of a `Text` with `selectable`: a drag, a double click for
//! a word, a triple click for a line, Copy from the menu or the context menu.
//!
//! One node holds the selection at a time. Starting a selection elsewhere, or
//! pressing anything that is not selectable text, clears the previous one.

use std::ops::Range;

use gpui::{DispatchPhase, MouseButton, MouseMoveEvent, MouseUpEvent, Pixels, Point, Window};

use crate::node_tree::notify_tag;
use crate::node_view::RNNode;
use crate::store::store_from;

/// The tag of the node that holds the selection, if any.
#[derive(Default)]
pub(crate) struct ActiveSelection(pub Option<i32>);

impl gpui::Global for ActiveSelection {}

pub(crate) fn is_selectable(node: &RNNode) -> bool {
    node.component != "TextInput" && node.paragraph.as_ref().is_some_and(|p| p.selectable)
}

fn content_width(node: &RNNode) -> f32 {
    (node.frame.w - node.view.content_insets.left - node.view.content_insets.right).max(0.0)
}

fn index_at(node: &RNNode, point: Point<Pixels>) -> Option<usize> {
    let paragraph = node.paragraph.as_ref()?;
    let origin = node.absolute_origin();
    let (scale_x, scale_y) = node.cumulative_scale();
    let x = f32::from(point.x - origin.x) / scale_x.max(0.0001) - node.view.content_insets.left;
    let y = f32::from(point.y - origin.y) / scale_y.max(0.0001) - node.view.content_insets.top;
    crate::text::text_index_at(paragraph, content_width(node), x.max(0.0), y.max(0.0))
}

fn class(ch: char) -> u8 {
    if ch.is_alphanumeric() || ch == '_' {
        0
    } else if ch.is_whitespace() {
        1
    } else {
        2
    }
}

/// The run of same-class characters around `index`.
fn word_range(text: &str, index: usize) -> Range<usize> {
    let index = index.min(text.len());
    let before = text[..index].chars().next_back();
    let after = text[index..].chars().next();
    let Some(anchor) = after.or(before) else {
        return index..index;
    };
    let kind = class(anchor);
    let start = text[..index]
        .char_indices()
        .rev()
        .take_while(|(_, ch)| class(*ch) == kind)
        .last()
        .map_or(index, |(at, _)| at);
    let end = text[index..]
        .char_indices()
        .find(|(_, ch)| class(*ch) != kind)
        .map_or(text.len(), |(at, _)| index + at);
    start..end
}

/// The hard line around `index`, without its newline.
fn line_range(text: &str, index: usize) -> Range<usize> {
    let index = index.min(text.len());
    let start = text[..index].rfind('\n').map_or(0, |at| at + 1);
    let end = text[index..].find('\n').map_or(text.len(), |at| index + at);
    start..end
}

/// Empties what the node holds selected and repaints it. A component renderer
/// is told first, outside the node's own update, so it can reach the node.
fn drop_selection(tag: i32, cx: &mut gpui::App) {
    let Some(store) = store_from(cx) else {
        return;
    };
    let tree = store.read(cx).tree.clone();
    let hosted = {
        let tree_ref = tree.borrow();
        let Some(node) = tree_ref.nodes.get(&tag) else {
            return;
        };
        crate::extensions::component_renderer(&node.component)
            .and_then(|renderer| Some((tree_ref.renderer_node(tag, &*renderer)?, renderer)))
    };
    if let Some((component, renderer)) = hosted {
        renderer.clear_selection(&component, cx);
    }
    if let Some(node) = tree.borrow_mut().nodes.get_mut(&tag) {
        node.text_selection = 0..0;
        node.text_selection_anchor = None;
    }
    notify_tag(&tree, tag, cx);
}

/// Gives the selection to `tag`, dropping whatever held it before.
pub(crate) fn claim_tag(tag: i32, cx: &mut gpui::App) {
    let previous = cx
        .try_global::<ActiveSelection>()
        .and_then(|active| active.0);
    if previous == Some(tag) {
        return;
    }
    cx.set_global(ActiveSelection(Some(tag)));
    if let Some(previous) = previous {
        drop_selection(previous, cx);
    }
}

/// Drops the selection claim if `tag` currently holds it.
pub(crate) fn release(tag: i32, cx: &mut gpui::App) {
    let held = cx
        .try_global::<ActiveSelection>()
        .is_some_and(|active| active.0 == Some(tag));
    if held {
        cx.set_global(ActiveSelection(None));
    }
}

/// Cancels an in-progress text-selection drag (one with an active anchor) when
/// pointer capture takes over the press, clearing the anchor and selection.
pub(crate) fn cancel_drag(cx: &mut gpui::App) {
    let Some(tag) = active_tag(cx) else {
        return;
    };
    let Some(store) = store_from(cx) else {
        return;
    };
    let tree = store.read(cx).tree.clone();
    let cleared = {
        let mut tree_mut = tree.borrow_mut();
        let Some(node) = tree_mut.nodes.get_mut(&tag) else {
            return;
        };
        if node.text_selection_anchor.take().is_some() {
            node.text_selection = 0..0;
            true
        } else {
            false
        }
    };
    if cleared {
        release(tag, cx);
        notify_tag(&tree, tag, cx);
    }
}

/// A press on selectable text: a caret for one click, a word for two, a line
/// for three.
pub(crate) fn begin(tag: i32, point: Point<Pixels>, click_count: usize, cx: &mut gpui::App) {
    let Some(store) = store_from(cx) else {
        return;
    };
    let tree = store.read(cx).tree.clone();
    let changed = {
        let mut tree_mut = tree.borrow_mut();
        let Some(node) = tree_mut.nodes.get_mut(&tag) else {
            return;
        };
        let Some(paragraph) = node.paragraph.as_ref() else {
            return;
        };
        let text = crate::text::paragraph_text(paragraph);
        let index = index_at(node, point).unwrap_or(text.len()).min(text.len());
        match click_count {
            0 | 1 => {
                node.text_selection = index..index;
                node.text_selection_anchor = Some(index);
            }
            2 => {
                node.text_selection = word_range(&text, index);
                node.text_selection_anchor = None;
            }
            _ => {
                node.text_selection = line_range(&text, index);
                node.text_selection_anchor = None;
            }
        }
        true
    };
    if changed {
        claim_tag(tag, cx);
        notify_tag(&tree, tag, cx);
    }
}

/// Follows a drag that began on selectable text. It listens for the whole
/// surface in the capture phase, so the selection keeps following the pointer
/// when it leaves the text, crosses other nodes or goes past the window's edge.
pub(crate) fn follow_drag(window: &mut Window) {
    window.on_mouse_event(|event: &MouseMoveEvent, phase, _window, cx| {
        if phase == DispatchPhase::Capture && event.pressed_button == Some(MouseButton::Left) {
            if let Some(tag) = active_tag(cx) {
                extend(tag, event.position, cx);
            }
        }
    });
    window.on_mouse_event(|event: &MouseUpEvent, phase, _window, cx| {
        if phase == DispatchPhase::Capture && event.button == MouseButton::Left {
            if let Some(tag) = active_tag(cx) {
                if let Some(store) = store_from(cx) {
                    let tree = store.read(cx).tree.clone();
                    if let Some(node) = tree.borrow_mut().nodes.get_mut(&tag) {
                        node.text_selection_anchor = None;
                    };
                }
            }
        }
    });
}

fn extend(tag: i32, point: Point<Pixels>, cx: &mut gpui::App) {
    let Some(store) = store_from(cx) else {
        return;
    };
    let tree = store.read(cx).tree.clone();
    let changed = {
        let mut tree_mut = tree.borrow_mut();
        let Some(node) = tree_mut.nodes.get_mut(&tag) else {
            return;
        };
        let Some(anchor) = node.text_selection_anchor else {
            return;
        };
        let Some(index) = index_at(node, point) else {
            return;
        };
        node.text_selection = anchor.min(index)..anchor.max(index);
        true
    };
    if changed {
        notify_tag(&tree, tag, cx);
    }
}

pub(crate) fn select_all(tag: i32, cx: &mut gpui::App) {
    let Some(store) = store_from(cx) else {
        return;
    };
    let tree = store.read(cx).tree.clone();
    let changed = {
        let mut tree_mut = tree.borrow_mut();
        let Some(node) = tree_mut.nodes.get_mut(&tag) else {
            return;
        };
        let Some(paragraph) = node.paragraph.as_ref() else {
            return;
        };
        let length = crate::text::paragraph_text(paragraph).len();
        node.text_selection = 0..length;
        node.text_selection_anchor = None;
        true
    };
    if changed {
        claim_tag(tag, cx);
        notify_tag(&tree, tag, cx);
    }
}

pub(crate) fn selected_text(node: &RNNode) -> Option<String> {
    let paragraph = node.paragraph.as_ref()?;
    let range = node.text_selection.clone();
    (!range.is_empty())
        .then(|| crate::text::selected_paragraph_text(paragraph, range))
        .flatten()
}

pub(crate) fn copy(tag: i32, cx: &mut gpui::App) -> bool {
    let Some(store) = store_from(cx) else {
        return false;
    };
    let text = {
        let tree = store.read(cx).tree.borrow();
        tree.nodes
            .get(&tag)
            .map(Box::as_ref)
            .and_then(selected_text)
    };
    match text {
        Some(text) => {
            cx.write_to_clipboard(gpui::ClipboardItem::new_string(text));
            true
        }
        None => false,
    }
}

/// Copies what the node holding the selection has selected.
pub(crate) fn copy_active(cx: &mut gpui::App) -> bool {
    let Some(tag) = active_tag(cx) else {
        return false;
    };
    copy(tag, cx)
}

/// Drops the selection of whichever node holds it.
pub(crate) fn clear_active(cx: &mut gpui::App) {
    let Some(tag) = cx
        .try_global::<ActiveSelection>()
        .and_then(|active| active.0)
    else {
        return;
    };
    cx.set_global(ActiveSelection(None));
    drop_selection(tag, cx);
}

/// A press on a node that is not selectable text drops the selection, unless
/// the node holds it: that press is the holder's own to handle.
pub(crate) fn clear_for_press_on(tag: i32, cx: &mut gpui::App) {
    let held_by_pressed = cx
        .try_global::<ActiveSelection>()
        .is_some_and(|active| active.0 == Some(tag));
    if !held_by_pressed {
        clear_active(cx);
    }
}

/// Runs an Edit command on the node holding the selection, returning whether
/// there is one. A component renderer takes any command; a `Text` takes Copy and
/// Select All.
pub(crate) fn edit_active(
    command: crate::extensions::input::EditCommand,
    cx: &mut gpui::App,
) -> bool {
    use crate::extensions::input::EditCommand;
    let Some(tag) = active_tag(cx) else {
        return false;
    };
    let Some(store) = store_from(cx) else {
        return false;
    };
    let tree = store.read(cx).tree.clone();
    let hosted = {
        let tree_ref = tree.borrow();
        let Some(node) = tree_ref.nodes.get(&tag) else {
            return false;
        };
        crate::extensions::component_renderer(&node.component)
            .and_then(|renderer| Some((tree_ref.renderer_node(tag, &*renderer)?, renderer)))
    };
    if let Some((component, renderer)) = hosted {
        let repainted = renderer.on_edit_command(&component, command, cx);
        if repainted {
            notify_tag(&tree, tag, cx);
        }
        return repainted || !matches!(command, EditCommand::Undo | EditCommand::Redo);
    }
    match command {
        EditCommand::Copy => {
            copy_active(cx);
            true
        }
        EditCommand::SelectAll => {
            select_all(tag, cx);
            true
        }
        _ => false,
    }
}

/// The tag holding the selection, for the menu's Copy and Select All.
pub(crate) fn active_tag(cx: &gpui::App) -> Option<i32> {
    let tag = cx.try_global::<ActiveSelection>()?.0?;
    let store = store_from(cx)?;
    store
        .read(cx)
        .tree
        .borrow()
        .nodes
        .contains_key(&tag)
        .then_some(tag)
}

const MENU_COPY: &str = "copy";
const MENU_SELECT_ALL: &str = "selectAll";

/// Opens a Copy and Select All menu over selectable text.
pub(crate) fn show_menu(
    tag: i32,
    position: Point<Pixels>,
    window: &mut Window,
    cx: &mut gpui::App,
) -> bool {
    use crate::desktop::menu_model::{MenuItemDef, MenuModel, MenuNode};
    let Some(store) = store_from(cx) else {
        return false;
    };
    let (selectable, has_selection) = {
        let tree = store.read(cx).tree.borrow();
        let Some(node) = tree.nodes.get(&tag) else {
            return false;
        };
        (is_selectable(node), selected_text(node).is_some())
    };
    if !selectable {
        return false;
    }
    let item = |id: &str, label: &str, enabled: bool| {
        MenuNode::Item(MenuItemDef {
            id: id.to_string(),
            label: label.to_string(),
            accelerator: None,
            enabled,
            checked: false,
            role: None,
            icon: None,
        })
    };
    let model = MenuModel {
        items: vec![
            item(MENU_COPY, "Copy", has_selection),
            MenuNode::Separator,
            item(MENU_SELECT_ALL, "Select All", true),
        ],
    };
    let handle = window.window_handle();
    let responder = crate::desktop::context_menu::Responder::callback(Box::new(move |choice| {
        let Some(choice) = choice else {
            return;
        };
        crate::desktop::post_to_main(Box::new(move |cx: &mut gpui::App| {
            let _ = handle.update(cx, |_root, _window, cx| match choice.as_str() {
                MENU_COPY => {
                    copy(tag, cx);
                }
                MENU_SELECT_ALL => select_all(tag, cx),
                _ => {}
            });
        }));
    }));
    crate::desktop::context_menu::present(
        cx,
        model,
        handle,
        (f32::from(position.x), f32::from(position.y)),
        responder,
    );
    true
}

#[cfg(test)]
mod tests {
    use super::{line_range, word_range};

    #[test]
    fn a_word_is_the_run_of_its_own_kind_around_the_index() {
        assert_eq!(word_range("hello big world", 7), 6..9);
        assert_eq!(word_range("hello, world", 5), 5..6);
        assert_eq!(word_range("hello  world", 6), 5..7);
        assert_eq!(word_range("", 0), 0..0);
    }

    #[test]
    fn a_line_stops_at_the_newlines() {
        assert_eq!(line_range("one\ntwo\nthree", 5), 4..7);
        assert_eq!(line_range("one\ntwo", 0), 0..3);
        assert_eq!(line_range("one\ntwo", 7), 4..7);
    }
}

#[cfg(test)]
mod mounted_tests {
    use crate::mount_harness::{apply_ops, op, store_with_root, Mouse};
    use crate::store::ViewStore;
    use gpui::TestAppContext;
    use rn_gpui_sys::ffi::{MountKind, MountOp, RectF, TextFragmentFlat};

    const TEXT: &str = "hello big world of selectable text";
    const TEXT_TAG: i32 = 3;

    fn paragraph(tag: i32, parent: i32) -> Vec<MountOp> {
        let mut create = op(MountKind::Create, tag, -1, "Paragraph");
        create.frame = RectF {
            x: 10.0,
            y: 10.0,
            w: 150.0,
            h: 40.0,
        };
        create.has_paragraph = true;
        create.paragraph.selectable = true;
        create.paragraph.fragments = vec![TextFragmentFlat {
            text: TEXT.into(),
            font_size: 16.0,
            font_weight: 400,
            ..Default::default()
        }];
        vec![create, op(MountKind::Insert, tag, parent, "Paragraph")]
    }

    fn container(tag: i32, parent: i32, component: &'static str) -> Vec<MountOp> {
        let mut create = op(MountKind::Create, tag, -1, component);
        create.frame = RectF {
            x: 0.0,
            y: 0.0,
            w: 200.0,
            h: 100.0,
        };
        vec![create, op(MountKind::Insert, tag, parent, component)]
    }

    /// The paragraph directly under the surface root.
    fn bare(cx: &mut TestAppContext) -> gpui::Entity<ViewStore> {
        let store = store_with_root(cx);
        let mut ops = container(1, -1, "View");
        ops.extend(paragraph(TEXT_TAG, 1));
        apply_ops(cx, &store, ops);
        store
    }

    /// The paragraph inside `ScrollView > View`, as a chat bubble sits in a list.
    fn in_scroll_view(cx: &mut TestAppContext) -> gpui::Entity<ViewStore> {
        let store = store_with_root(cx);
        let mut ops = container(1, -1, "ScrollView");
        ops.extend(container(2, 1, "View"));
        ops.extend(paragraph(TEXT_TAG, 2));
        apply_ops(cx, &store, ops);
        store
    }

    fn selection(
        cx: &mut TestAppContext,
        store: &gpui::Entity<ViewStore>,
    ) -> std::ops::Range<usize> {
        cx.update(|app| {
            store
                .read(app)
                .tree
                .borrow()
                .nodes
                .get(&TEXT_TAG)
                .expect("text node")
                .text_selection
                .clone()
        })
    }

    #[gpui::test]
    fn dragging_across_a_bare_text_selects_what_it_crossed(cx: &mut TestAppContext) {
        let store = bare(cx);
        let mouse = Mouse::new(cx, &store);
        mouse.press(cx, 11.0, 20.0);
        for x in [20.0, 35.0, 60.0, 90.0] {
            mouse.drag_to(cx, x, 20.0);
        }
        mouse.release(cx, 90.0, 20.0);
        let selected = selection(cx, &store);
        assert!(selected.start == 0 && selected.end > 3, "got {selected:?}");
    }

    #[gpui::test]
    fn dragging_across_a_text_in_a_scroll_view_selects_what_it_crossed(cx: &mut TestAppContext) {
        let store = in_scroll_view(cx);
        let mouse = Mouse::new(cx, &store);
        mouse.press(cx, 11.0, 20.0);
        for x in [20.0, 35.0, 60.0, 90.0] {
            mouse.drag_to(cx, x, 20.0);
        }
        mouse.release(cx, 90.0, 20.0);
        let selected = selection(cx, &store);
        assert!(selected.start == 0 && selected.end > 3, "got {selected:?}");
    }

    #[gpui::test]
    fn the_selection_follows_the_pointer_out_of_the_text(cx: &mut TestAppContext) {
        let store = in_scroll_view(cx);
        let mouse = Mouse::new(cx, &store);
        mouse.press(cx, 11.0, 20.0);
        mouse.drag_to(cx, 60.0, 20.0);
        let inside = selection(cx, &store);
        // Past the paragraph's box, still inside the window.
        mouse.drag_to(cx, 190.0, 80.0);
        let outside = selection(cx, &store);
        assert_eq!(outside, 0..TEXT.len(), "was {inside:?} inside the text");
        mouse.release(cx, 190.0, 80.0);
    }

    #[gpui::test]
    fn moving_after_the_release_does_not_change_the_selection(cx: &mut TestAppContext) {
        let store = in_scroll_view(cx);
        let mouse = Mouse::new(cx, &store);
        mouse.press(cx, 11.0, 20.0);
        mouse.drag_to(cx, 60.0, 20.0);
        mouse.release(cx, 60.0, 20.0);
        let released = selection(cx, &store);
        mouse.hover_to(cx, 120.0, 20.0);
        assert_eq!(selection(cx, &store), released);
    }
    use crate::desktop::context_menu::{
        fake_dismiss, fake_select, ContextMenuPresenterGlobal, FakeContextMenu,
        FakeContextMenuGlobal,
    };
    use crate::events::Button;
    use crate::extensions::input::{
        ButtonSet, ContextMenuItem, ContextMenuTrigger, EditCommand, InputContext, InputSpec,
        MouseEvent, Propagation,
    };
    use crate::extensions::{ComponentNode, ComponentRenderer};
    use std::sync::{Arc, Mutex};

    const WIDGET_TAG: i32 = 4;
    const OTHER_WIDGET_TAG: i32 = 5;
    const WIDGET_TEXT: &str = "text of the widget";

    /// A component that holds the selection when pressed, and records what the
    /// window asks of it.
    struct SelectableWidget {
        log: Arc<Mutex<Vec<String>>>,
    }

    impl ComponentRenderer for SelectableWidget {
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
                mouse_buttons: ButtonSet::one(Button::Left),
                context_menu: true,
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
            self.log.lock().unwrap().push(format!("down {}", node.tag));
            cx.claim_selection();
            Propagation::Continue
        }

        fn on_context_menu(
            &self,
            _node: &ComponentNode,
            event: &ContextMenuTrigger,
            cx: &mut InputContext<'_>,
        ) -> Propagation {
            let log = self.log.clone();
            cx.show_menu(
                vec![
                    ContextMenuItem::new("copy", "Copy"),
                    ContextMenuItem::new("all", "Select All").disabled(),
                ],
                event.position,
                move |id, _cx| log.lock().unwrap().push(format!("chose {id}")),
            );
            Propagation::Stop
        }

        fn clear_selection(&self, node: &ComponentNode, _cx: &mut gpui::App) {
            self.log
                .lock()
                .unwrap()
                .push(format!("cleared {}", node.tag));
        }

        fn on_edit_command(
            &self,
            node: &ComponentNode,
            command: EditCommand,
            cx: &mut gpui::App,
        ) -> bool {
            self.log
                .lock()
                .unwrap()
                .push(format!("{command:?} {}", node.tag));
            match command {
                EditCommand::Copy => {
                    cx.write_to_clipboard(gpui::ClipboardItem::new_string(WIDGET_TEXT.into()));
                    false
                }
                EditCommand::SelectAll => true,
                _ => false,
            }
        }
    }

    /// The paragraph and two widgets under the surface root, with the fake menu
    /// presenter installed.
    fn with_widgets(
        cx: &mut TestAppContext,
        component: &'static str,
    ) -> (gpui::Entity<ViewStore>, Arc<Mutex<Vec<String>>>) {
        let log = Arc::new(Mutex::new(Vec::new()));
        crate::extensions::register_component_renderer(
            component,
            Arc::new(SelectableWidget { log: log.clone() }),
        );
        let store = store_with_root(cx);
        let widget = |tag: i32, x: f32, w: f32| {
            let mut create = op(MountKind::Create, tag, -1, component);
            create.frame = RectF {
                x,
                y: 60.0,
                w,
                h: 30.0,
            };
            vec![create, op(MountKind::Insert, tag, 1, component)]
        };
        let mut ops = container(1, -1, "View");
        ops.extend(paragraph(TEXT_TAG, 1));
        ops.extend(widget(WIDGET_TAG, 10.0, 120.0));
        ops.extend(widget(OTHER_WIDGET_TAG, 140.0, 40.0));
        apply_ops(cx, &store, ops);
        cx.update(|app| {
            let fake = std::rc::Rc::new(FakeContextMenu::new());
            app.set_global(FakeContextMenuGlobal(fake.clone()));
            app.set_global(ContextMenuPresenterGlobal(fake));
        });
        (store, log)
    }

    fn log_of(log: &Arc<Mutex<Vec<String>>>) -> Vec<String> {
        log.lock().unwrap().clone()
    }

    fn holder(cx: &mut TestAppContext) -> Option<i32> {
        cx.update(|app| app.try_global::<super::ActiveSelection>().and_then(|a| a.0))
    }

    #[gpui::test]
    fn a_component_claiming_the_selection_clears_the_text_that_held_it(cx: &mut TestAppContext) {
        let (store, log) = with_widgets(cx, "ClaimingWidget");
        let mouse = Mouse::new(cx, &store);
        mouse.press(cx, 11.0, 20.0);
        mouse.drag_to(cx, 90.0, 20.0);
        mouse.release(cx, 90.0, 20.0);
        assert!(!selection(cx, &store).is_empty());

        mouse.press(cx, 20.0, 70.0);
        cx.run_until_parked();
        assert_eq!(selection(cx, &store), 0..0);
        assert_eq!(holder(cx), Some(WIDGET_TAG));
        assert_eq!(log_of(&log), vec![format!("down {WIDGET_TAG}")]);
    }

    #[gpui::test]
    fn a_press_elsewhere_clears_the_selection_a_component_holds(cx: &mut TestAppContext) {
        let (store, log) = with_widgets(cx, "ClearedWidget");
        let mouse = Mouse::new(cx, &store);

        // A press on the holder is its own to handle.
        mouse.press(cx, 20.0, 70.0);
        mouse.release(cx, 20.0, 70.0);
        mouse.press(cx, 25.0, 70.0);
        cx.run_until_parked();
        assert_eq!(holder(cx), Some(WIDGET_TAG));
        assert!(!log_of(&log)
            .iter()
            .any(|entry| entry.starts_with("cleared")));

        // Selectable text takes the selection.
        mouse.press(cx, 11.0, 20.0);
        cx.run_until_parked();
        assert_eq!(holder(cx), Some(TEXT_TAG));
        assert_eq!(
            log_of(&log).last().unwrap(),
            &format!("cleared {WIDGET_TAG}")
        );

        // Another component takes it from the first, which is told.
        mouse.press(cx, 20.0, 70.0);
        mouse.press(cx, 150.0, 70.0);
        cx.run_until_parked();
        assert_eq!(holder(cx), Some(OTHER_WIDGET_TAG));
        assert_eq!(
            log_of(&log).last().unwrap(),
            &format!("cleared {WIDGET_TAG}")
        );

        // A view that is not selectable text drops it.
        mouse.press(cx, 190.0, 95.0);
        cx.run_until_parked();
        assert_eq!(holder(cx), None);
        assert_eq!(
            log_of(&log).last().unwrap(),
            &format!("cleared {OTHER_WIDGET_TAG}")
        );
    }

    #[gpui::test]
    fn the_edit_menu_reaches_the_component_holding_the_selection(cx: &mut TestAppContext) {
        let (store, log) = with_widgets(cx, "EditedWidget");
        let mouse = Mouse::new(cx, &store);
        let window = store.read_with(cx, |store, _| store.window);
        mouse.press(cx, 20.0, 70.0);

        cx.update(|app| crate::desktop::app_menu::perform_edit(app, "copy", Some(window)));
        assert_eq!(
            cx.read_from_clipboard().and_then(|item| item.text()),
            Some(WIDGET_TEXT.to_string())
        );
        cx.update(|app| crate::desktop::app_menu::perform_edit(app, "selectAll", Some(window)));
        assert_eq!(
            log_of(&log),
            vec![
                format!("down {WIDGET_TAG}"),
                format!("Copy {WIDGET_TAG}"),
                format!("SelectAll {WIDGET_TAG}"),
            ]
        );
    }

    #[gpui::test]
    fn a_menu_a_component_shows_answers_with_the_chosen_item(cx: &mut TestAppContext) {
        let (store, log) = with_widgets(cx, "MenuWidget");
        let mouse = Mouse::new(cx, &store);

        mouse.right_press(cx, 30.0, 70.0);
        cx.run_until_parked();
        let shown = cx.update(|app| crate::desktop::context_menu::fake_model(app).unwrap());
        assert_eq!(shown["x"], 30.0);
        assert_eq!(shown["y"], 70.0);
        assert_eq!(shown["items"][0]["id"], "copy");
        assert_eq!(shown["items"][1]["enabled"], false);
        assert!(log_of(&log).is_empty());

        assert!(cx.update(|app| fake_select(app, "copy")));
        cx.run_until_parked();
        assert_eq!(log_of(&log), vec!["chose copy".to_string()]);

        mouse.right_press(cx, 40.0, 70.0);
        cx.run_until_parked();
        assert!(cx.update(|app| fake_dismiss(app)));
        cx.run_until_parked();
        assert_eq!(log_of(&log), vec!["chose copy".to_string()]);
    }
}
