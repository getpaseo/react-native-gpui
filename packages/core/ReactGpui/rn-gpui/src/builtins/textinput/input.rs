use super::history::{clamp_selection, HistoryDirection, Snapshot, UndoHistory};
use super::keymap::{self, Direction, Edit, Motion, Platform};
use super::layout::InputLayout;
use super::text_nav::{
    next_grapheme, next_paragraph_end, next_word_end, paragraph_range_at, previous_grapheme,
    previous_paragraph_start, previous_word_start, word_range_at,
};
use crate::boundary_view::RNBoundaryView;
use crate::node_tree::{notify_tag, NodeTree};
use crate::node_view::RNNode;
use crate::store::store_from;
use crate::text::CaretPlace;
use gpui::{px, App, Bounds, Context, Pixels, Point, UTF16Selection, Window};
use rn_gpui_sys::ffi::RectF;
use std::cell::RefCell;
use std::ops::Range;
use std::rc::Rc;

/// Events and side effects produced by a `TextInput` mutation while holding
/// `&mut RNNode`, delivered after the `NodeTree` borrow is dropped.
pub(crate) struct InputEffect {
    pub(crate) events: Vec<(&'static str, serde_json::Value)>,
    pub(crate) blur: bool,
    pub(crate) reset_caret: bool,
    pub(crate) notify: bool,
}

impl InputEffect {
    fn none() -> Self {
        Self {
            events: Vec::new(),
            blur: false,
            reset_caret: false,
            notify: false,
        }
    }
}

fn finish_input_effect(
    tree: &Rc<RefCell<NodeTree>>,
    tag: i32,
    effect: InputEffect,
    window: &mut Window,
    cx: &mut App,
) {
    if effect.events.is_empty() && !effect.blur && !effect.reset_caret && !effect.notify {
        return;
    }
    let (host, frame_hook, boundary) = {
        let tree_ref = tree.borrow();
        (
            tree_ref.host.clone(),
            tree_ref.frame_hook.clone(),
            tree_ref.boundaries.get(&tag).cloned(),
        )
    };
    for (name, payload) in &effect.events {
        host.dispatch_event(tag, name, payload);
    }
    if !effect.events.is_empty() {
        frame_hook.arm(window);
    }
    if effect.blur {
        crate::focus_restore::blur_to_window_fallback(window, cx);
    }
    if let Some(boundary) = boundary {
        if effect.reset_caret {
            boundary.update(cx, |b, cx| {
                b.reset_text_input_caret(cx);
                if effect.notify {
                    cx.notify();
                }
            });
        } else if effect.notify {
            boundary.update(cx, |_, cx| cx.notify());
        }
    } else if effect.notify {
        notify_tag(tree, tag, cx);
    }
}

pub(crate) fn handle_key_by_tag(
    tree: &Rc<RefCell<NodeTree>>,
    tag: i32,
    key: &str,
    modifiers: gpui::Modifiers,
    window: &mut Window,
    cx: &mut App,
) -> bool {
    handle_key_by_tag_with_platform(tree, tag, key, modifiers, Platform::HOST, window, cx)
}

#[cfg(test)]
pub(super) fn handle_key_by_tag_for_platform(
    tree: &Rc<RefCell<NodeTree>>,
    tag: i32,
    key: &str,
    modifiers: gpui::Modifiers,
    platform: Platform,
    window: &mut Window,
    cx: &mut App,
) -> bool {
    handle_key_by_tag_with_platform(tree, tag, key, modifiers, platform, window, cx)
}

fn handle_key_by_tag_with_platform(
    tree: &Rc<RefCell<NodeTree>>,
    tag: i32,
    key: &str,
    modifiers: gpui::Modifiers,
    platform: Platform,
    window: &mut Window,
    cx: &mut App,
) -> bool {
    let now = cx.background_executor().now();
    let (handled, effect) = {
        let mut tree_mut = tree.borrow_mut();
        let Some(node) = tree_mut.nodes.get_mut(&tag) else {
            return false;
        };
        handle_key_node(node, key, modifiers, platform, now)
    };
    finish_input_effect(tree, tag, effect, window, cx);
    handled
}

fn handle_key_node(
    this: &mut RNNode,
    key: &str,
    modifiers: gpui::Modifiers,
    platform: Platform,
    now: std::time::Instant,
) -> (bool, InputEffect) {
    if key == "enter" {
        if !this.input().editable {
            return (false, InputEffect::none());
        }
        return handle_enter_node(this, modifiers);
    }
    let Some(edit) = keymap::resolve(key, modifiers, platform) else {
        return (false, InputEffect::none());
    };
    match edit {
        Edit::Move { motion, extend } => {
            if !this.input().multiline
                && matches!(motion, Motion::Row(_) | Motion::ParagraphEdge(_))
            {
                return (false, InputEffect::none());
            }
            (true, move_caret_node(this, motion, extend))
        }
        Edit::Delete(motion) => {
            if !this.input().editable {
                return (false, InputEffect::none());
            }
            (true, delete_by_node(this, motion, now))
        }
        Edit::OpenLine => {
            if !this.input().editable || !this.input().multiline {
                return (false, InputEffect::none());
            }
            (true, open_line_node(this))
        }
        Edit::Transpose => {
            if !this.input().editable {
                return (false, InputEffect::none());
            }
            (true, transpose_node(this))
        }
    }
}

fn handle_enter_node(this: &mut RNNode, modifiers: gpui::Modifiers) -> (bool, InputEffect) {
    match resolve_enter_outcome(
        this.input().submit_behavior,
        this.input().multiline,
        modifiers,
    ) {
        EnterOutcome::Ignore => (false, InputEffect::none()),
        EnterOutcome::InsertNewline => {
            let max_length = this.input().max_length;
            this.input_mut().settle_composition();
            let before = Snapshot::new(this.input().text.clone(), selected_range(this));
            let input = this.input_mut();
            replace_plain_text(
                &mut input.text,
                &mut input.selection,
                &mut input.marked,
                None,
                "\n",
                max_length,
            );
            if !input.secure_text && input.text != before.text {
                input.history.record_standalone(before);
            }
            this.sync_input_paragraph();
            (true, build_user_edit_effect(this))
        }
        EnterOutcome::Submit { blur } => {
            let mut effect = InputEffect::none();
            effect.events.push((
                "topSubmitEditing",
                serde_json::json!({
                    "text": this.input().text,
                    "eventCount": this.input().event_count,
                }),
            ));
            effect.blur = blur;
            (true, effect)
        }
    }
}

/// Where `motion` takes a caret that is at `from`. `goal_x` is the column a
/// vertical move aims for.
fn motion_target(
    text: &str,
    layout: Option<&InputLayout>,
    motion: Motion,
    from: CaretPlace,
    goal_x: f32,
) -> CaretPlace {
    let at = |offset| CaretPlace {
        offset,
        upstream: false,
    };
    let offset = from.offset;
    match motion {
        Motion::Grapheme(Direction::Backward) => at(previous_grapheme(text, offset)),
        Motion::Grapheme(Direction::Forward) => at(next_grapheme(text, offset)),
        Motion::Word(Direction::Backward) => at(previous_word_start(text, offset)),
        Motion::Word(Direction::Forward) => at(next_word_end(text, offset)),
        Motion::RowEdge(Direction::Backward) => layout.map_or_else(
            || at(paragraph_range_at(text, offset).start),
            |layout| layout.row_start(from),
        ),
        Motion::RowEdge(Direction::Forward) => layout.map_or_else(
            || at(paragraph_range_at(text, offset).end),
            |layout| layout.row_end(from),
        ),
        Motion::Row(direction) => layout.map_or(from, |layout| {
            layout.row_step(from, goal_x, direction == Direction::Forward, text.len())
        }),
        Motion::LineEdge(Direction::Backward) => at(paragraph_range_at(text, offset).start),
        Motion::LineEdge(Direction::Forward) => at(paragraph_range_at(text, offset).end),
        Motion::ParagraphEdge(Direction::Backward) => at(previous_paragraph_start(text, offset)),
        Motion::ParagraphEdge(Direction::Forward) => at(next_paragraph_end(text, offset)),
        Motion::DocumentEdge(Direction::Backward) => at(0),
        Motion::DocumentEdge(Direction::Forward) => at(text.len()),
    }
}

/// Moves the caret, or with `extend` the end of the selection the caret is at,
/// leaving the other end where it was.
fn move_caret_node(this: &mut RNNode, motion: Motion, extend: bool) -> InputEffect {
    let layout = InputLayout::of(this);
    let input = this.input();
    let from = input.caret_place();
    let goal_x = input
        .goal_x
        .or_else(|| layout.as_ref().map(|layout| layout.caret(from).x))
        .unwrap_or_default();
    let selection = selected_range(this);
    let target = match motion {
        Motion::Grapheme(direction) if !extend && !selection.is_empty() => CaretPlace {
            offset: match direction {
                Direction::Backward => selection.start,
                Direction::Forward => selection.end,
            },
            upstream: false,
        },
        _ => motion_target(&input.text, layout.as_ref(), motion, from, goal_x),
    };
    let input = this.input_mut();
    if extend {
        let anchor = input.anchor();
        input.select_between(anchor, target);
    } else {
        input.select_between(target.offset, target);
    }
    input.goal_x = matches!(motion, Motion::Row(_)).then_some(goal_x);
    input.settle_composition();
    input.history.break_group();
    input.history.settle_native_event();
    build_selection_effect(this)
}

/// Deletes the selection, or what `motion` crosses from the caret.
fn delete_by_node(this: &mut RNNode, motion: Motion, now: std::time::Instant) -> InputEffect {
    this.input_mut().settle_composition();
    let initial_selection = selected_range(this);
    let had_selection = !initial_selection.is_empty();
    let mut range = initial_selection.clone();
    if range.is_empty() {
        let layout = InputLayout::of(this);
        let from = this.input().caret_place();
        let text = &this.input().text;
        let backward = matches!(
            motion,
            Motion::Grapheme(Direction::Backward)
                | Motion::Word(Direction::Backward)
                | Motion::RowEdge(Direction::Backward)
                | Motion::LineEdge(Direction::Backward)
        );
        let mut target = motion_target(text, layout.as_ref(), motion, from, 0.0).offset;
        if target == from.offset {
            let step = if backward {
                Motion::Grapheme(Direction::Backward)
            } else {
                Motion::Grapheme(Direction::Forward)
            };
            target = motion_target(text, None, step, from, 0.0).offset;
        }
        range = target.min(from.offset)..target.max(from.offset);
    }
    if range.is_empty() {
        return InputEffect::none();
    }
    let before = Snapshot::new(this.input().text.clone(), initial_selection);
    let input = this.input_mut();
    input.text.replace_range(range.clone(), "");
    input.selection = range.start..range.start;
    if !input.secure_text {
        if had_selection {
            input.history.record_standalone(before);
        } else {
            input
                .history
                .record_deleting(before, range.clone(), range.start, now);
        }
    }
    this.sync_input_paragraph();
    build_user_edit_effect(this)
}

/// Inserts a newline at the caret (replacing any selection) without advancing
/// the caret past it.
fn open_line_node(this: &mut RNNode) -> InputEffect {
    let max_length = this.input().max_length;
    this.input_mut().settle_composition();
    let initial_selection = selected_range(this);
    let before = Snapshot::new(this.input().text.clone(), initial_selection.clone());
    let input = this.input_mut();
    let inserted = fit_insert(&input.text, &initial_selection, "\n", max_length);
    if inserted.is_empty() && initial_selection.is_empty() {
        return InputEffect::none();
    }
    input
        .text
        .replace_range(initial_selection.clone(), inserted);
    input.selection = initial_selection.start..initial_selection.start;
    if !input.secure_text && input.text != before.text {
        input.history.record_standalone(before);
    }
    this.sync_input_paragraph();
    build_user_edit_effect(this)
}

/// Swaps two adjacent graphemes on the current logical line around the caret.
/// At line/text end it swaps the two preceding graphemes and keeps the caret
/// at the end; otherwise it swaps across the caret and advances past the pair.
fn transpose_node(this: &mut RNNode) -> InputEffect {
    this.input_mut().settle_composition();
    let selection = selected_range(this);
    if !selection.is_empty() {
        return InputEffect::none();
    }
    let offset = selection.start;
    let para = paragraph_range_at(&this.input().text, offset);
    let line = &this.input().text[para.clone()];
    let local = offset - para.start;
    if local == 0 {
        return InputEffect::none();
    }
    let (first_start, split, second_end, new_caret) = if local == line.len() {
        let second_start = previous_grapheme(line, local);
        let first_start = previous_grapheme(line, second_start);
        if first_start == second_start {
            return InputEffect::none();
        }
        (first_start, second_start, local, para.start + local)
    } else {
        let first_start = previous_grapheme(line, local);
        let second_end = next_grapheme(line, local);
        if first_start == local || second_end == local {
            return InputEffect::none();
        }
        (first_start, local, second_end, para.start + second_end)
    };
    let first = &line[first_start..split];
    let second = &line[split..second_end];
    if first == second {
        if new_caret == offset {
            return InputEffect::none();
        }
        let input = this.input_mut();
        input.select_between(
            new_caret,
            CaretPlace {
                offset: new_caret,
                upstream: false,
            },
        );
        input.goal_x = None;
        input.history.break_group();
        input.history.settle_native_event();
        return build_selection_effect(this);
    }
    let swapped = format!("{second}{first}");
    let range = (para.start + first_start)..(para.start + second_end);
    let before = Snapshot::new(this.input().text.clone(), selection);
    let input = this.input_mut();
    input.text.replace_range(range, &swapped);
    input.selection = new_caret..new_caret;
    if !input.secure_text {
        input.history.record_standalone(before);
    }
    this.sync_input_paragraph();
    build_user_edit_effect(this)
}

const MENU_CUT: &str = "cut";
const MENU_COPY: &str = "copy";
const MENU_PASTE: &str = "paste";
const MENU_SELECT_ALL: &str = "selectAll";

fn text_menu_model(this: &RNNode, can_paste: bool) -> crate::desktop::menu_model::MenuModel {
    use crate::desktop::menu_model::{MenuItemDef, MenuModel, MenuNode};
    let has_selection = !selected_range(this).is_empty();
    let editable = this.input().editable;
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
    let mut items = Vec::new();
    if editable {
        items.push(item(MENU_CUT, "Cut", has_selection));
    }
    items.push(item(MENU_COPY, "Copy", has_selection));
    if editable {
        items.push(item(MENU_PASTE, "Paste", can_paste));
    }
    items.push(MenuNode::Separator);
    items.push(item(
        MENU_SELECT_ALL,
        "Select All",
        !this.input().text.is_empty(),
    ));
    MenuModel { items }
}

/// Opens the Cut, Copy, Paste and Select All menu over a text input, unless the
/// input hides it. Returns whether a menu was shown.
pub(crate) fn show_text_menu(
    tag: i32,
    position: Point<Pixels>,
    window: &mut Window,
    cx: &mut gpui::App,
) -> bool {
    let can_paste =
        crate::builtins::clipboard::image::has_pasteable_content(cx.read_from_clipboard().as_ref());
    let Some(store) = store_from(cx) else {
        return false;
    };
    let model = {
        let tree = store.read(cx).tree.borrow();
        let Some(this) = tree.nodes.get(&tag) else {
            return false;
        };
        if this.component != "TextInput" || this.input().context_menu_hidden {
            return false;
        }
        text_menu_model(this, can_paste)
    };
    let handle = window.window_handle();
    let responder = crate::desktop::context_menu::Responder::callback(Box::new(move |choice| {
        let Some(choice) = choice else {
            return;
        };
        crate::desktop::post_to_main(Box::new(move |cx: &mut gpui::App| {
            let Some(store) = store_from(cx) else {
                return;
            };
            let tree = store.read(cx).tree.clone();
            let _ = handle.update(cx, |_root, window, cx| {
                match choice.as_str() {
                    MENU_CUT => {
                        cut_selection_by_tag(&tree, tag, window, cx);
                    }
                    MENU_COPY => {
                        copy_selection_by_tag(&tree, tag, cx);
                    }
                    MENU_PASTE => {
                        paste_clipboard_by_tag(&tree, tag, window, cx);
                    }
                    MENU_SELECT_ALL => {
                        select_all_by_tag(&tree, tag, window, cx);
                    }
                    _ => {}
                }
                notify_tag(&tree, tag, cx);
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

/// Where the text starts inside the element, in the input's own units: past the
/// insets, back by the scroll, and for a single line centred vertically.
pub(crate) fn text_origin(this: &RNNode) -> (f32, f32) {
    let insets = this.view.content_insets;
    if this.input().multiline {
        return (insets.left, insets.top - this.input().scroll_y);
    }
    let offset = this.paragraph.as_ref().map_or(0.0, |paragraph| {
        super::render::single_line_offset(
            this,
            paragraph,
            viewport_height(this),
            input_line_height(this),
        )
    });
    (insets.left - this.input().scroll_x, insets.top + offset)
}

/// The caret place under a window point.
fn place_at_point(this: &RNNode, point: Point<Pixels>) -> Option<CaretPlace> {
    let origin = this.absolute_origin();
    let (scale_x, scale_y) = this.cumulative_scale();
    let (text_x, text_y) = text_origin(this);
    let x = f32::from(point.x - origin.x) / scale_x.max(0.0001) - text_x;
    let y = f32::from(point.y - origin.y) / scale_y.max(0.0001) - text_y;
    let layout = InputLayout::of(this)?;
    Some(layout.place_at(&this.input().text, x, y))
}

fn end_place(this: &RNNode) -> CaretPlace {
    CaretPlace {
        offset: this.input().text.len(),
        upstream: false,
    }
}

pub(crate) fn begin_selection_by_tag(
    tree: &Rc<RefCell<NodeTree>>,
    tag: i32,
    point: Point<Pixels>,
    window: &mut Window,
    cx: &mut App,
) {
    let effect = {
        let mut tree_mut = tree.borrow_mut();
        let Some(this) = tree_mut.nodes.get_mut(&tag) else {
            return;
        };
        if this.component != "TextInput" {
            return;
        }
        let place = place_at_point(this, point).unwrap_or_else(|| end_place(this));
        let focusing_press = this
            .input()
            .select_all_until
            .is_some_and(|until| std::time::Instant::now() < until);
        let input = this.input_mut();
        input.goal_x = None;
        input.settle_composition();
        input.history.break_group();
        input.history.settle_native_event();
        if focusing_press {
            input.selection = 0..input.text.len();
            input.selection_anchor = None;
            input.dragging = false;
        } else {
            input.select_between(place.offset, place);
            input.dragging = true;
        }
        build_selection_effect(this)
    };
    finish_input_effect(tree, tag, effect, window, cx);
}

pub(crate) fn extend_selection_by_tag(
    tree: &Rc<RefCell<NodeTree>>,
    tag: i32,
    point: Point<Pixels>,
    window: &mut Window,
    cx: &mut App,
) {
    let effect = {
        let mut tree_mut = tree.borrow_mut();
        let Some(this) = tree_mut.nodes.get_mut(&tag) else {
            return;
        };
        if !this.input().dragging {
            return;
        }
        let place = place_at_point(this, point).unwrap_or_else(|| end_place(this));
        let input = this.input_mut();
        let anchor = input.anchor();
        input.select_between(anchor, place);
        input.goal_x = None;
        build_selection_effect(this)
    };
    finish_input_effect(tree, tag, effect, window, cx);
}

pub(crate) fn end_selection(this: &mut RNNode) {
    this.input_mut().dragging = false;
}

pub(crate) fn select_word_at_point_by_tag(
    tree: &Rc<RefCell<NodeTree>>,
    tag: i32,
    point: Point<Pixels>,
    window: &mut Window,
    cx: &mut App,
) {
    select_around_point_by_tag(tree, tag, point, word_range_at, window, cx);
}

pub(crate) fn select_paragraph_at_point_by_tag(
    tree: &Rc<RefCell<NodeTree>>,
    tag: i32,
    point: Point<Pixels>,
    window: &mut Window,
    cx: &mut App,
) {
    select_around_point_by_tag(tree, tag, point, paragraph_range_at, window, cx);
}

fn select_around_point_by_tag(
    tree: &Rc<RefCell<NodeTree>>,
    tag: i32,
    point: Point<Pixels>,
    around: fn(&str, usize) -> Range<usize>,
    window: &mut Window,
    cx: &mut App,
) {
    let effect = {
        let mut tree_mut = tree.borrow_mut();
        let Some(this) = tree_mut.nodes.get_mut(&tag) else {
            return;
        };
        if this.component != "TextInput" {
            return;
        }
        let place = place_at_point(this, point).unwrap_or_else(|| end_place(this));
        let input = this.input_mut();
        input.selection = around(&input.text, place.offset);
        input.selection_anchor = None;
        input.caret_upstream = false;
        input.goal_x = None;
        input.dragging = false;
        input.settle_composition();
        input.history.break_group();
        input.history.settle_native_event();
        build_selection_effect(this)
    };
    finish_input_effect(tree, tag, effect, window, cx);
}

pub(crate) fn select_all_node(this: &mut RNNode, window: &mut Window, cx: &mut App) -> bool {
    if this.component != "TextInput" {
        return false;
    }
    let len = this.input().text.len();
    let input = this.input_mut();
    input.selection = 0..len;
    input.selection_anchor = None;
    input.settle_composition();
    input.history.break_group();
    input.history.settle_native_event();
    let effect = build_selection_effect(this);
    let tag = this.tag;
    if let Some(store) = store_from(cx) {
        let (host, frame_hook) = {
            let s = store.read(cx);
            (s.host.clone(), s.frame_hook.clone())
        };
        for (name, payload) in &effect.events {
            host.dispatch_event(tag, name, payload);
        }
        frame_hook.arm(window);
    }
    true
}

pub(crate) fn select_all_by_tag(
    tree: &Rc<RefCell<NodeTree>>,
    tag: i32,
    window: &mut Window,
    cx: &mut App,
) {
    let effect = {
        let mut tree_mut = tree.borrow_mut();
        let Some(this) = tree_mut.nodes.get_mut(&tag) else {
            return;
        };
        if this.component != "TextInput" {
            return;
        }
        let len = this.input().text.len();
        let input = this.input_mut();
        input.selection = 0..len;
        input.selection_anchor = None;
        input.settle_composition();
        input.history.break_group();
        input.history.settle_native_event();
        build_selection_effect(this)
    };
    finish_input_effect(tree, tag, effect, window, cx);
}

pub(crate) fn copy_selection_by_tag(
    tree: &Rc<RefCell<NodeTree>>,
    tag: i32,
    cx: &mut gpui::App,
) -> bool {
    let text = {
        let tree_ref = tree.borrow();
        let Some(this) = tree_ref.nodes.get(&tag) else {
            return false;
        };
        if this.component != "TextInput" {
            return false;
        }
        let range = selected_range(this);
        if range.is_empty() {
            return false;
        }
        this.input().text[range].to_string()
    };
    cx.write_to_clipboard(gpui::ClipboardItem::new_string(text));
    true
}

pub(crate) fn cut_selection_by_tag(
    tree: &Rc<RefCell<NodeTree>>,
    tag: i32,
    window: &mut Window,
    cx: &mut App,
) -> bool {
    let editable = tree
        .borrow()
        .nodes
        .get(&tag)
        .is_some_and(|n| n.input().editable);
    if !editable || !copy_selection_by_tag(tree, tag, cx) {
        return false;
    }
    let effect = {
        let mut tree_mut = tree.borrow_mut();
        let Some(this) = tree_mut.nodes.get_mut(&tag) else {
            return false;
        };
        this.input_mut().settle_composition();
        let range = selected_range(this);
        let before = Snapshot::new(this.input().text.clone(), range.clone());
        let input = this.input_mut();
        input.text.replace_range(range.clone(), "");
        input.selection = range.start..range.start;
        input.selection_anchor = None;
        if !input.secure_text {
            input.history.record_standalone(before);
        }
        this.sync_input_paragraph();
        build_user_edit_effect(this)
    };
    finish_input_effect(tree, tag, effect, window, cx);
    true
}

pub(crate) fn paste_clipboard_by_tag(
    tree: &Rc<RefCell<NodeTree>>,
    tag: i32,
    window: &mut Window,
    cx: &mut App,
) -> bool {
    let Some(has_on_paste) = tree
        .borrow()
        .nodes
        .get(&tag)
        .filter(|node| node.component == "TextInput" && node.input().editable)
        .map(|node| node.input().has_on_paste)
    else {
        return false;
    };
    let Some(item) = cx.read_from_clipboard() else {
        return false;
    };
    // When the input handles pasted files (`onPaste`), OS file-manager copies
    // (`ExternalPaths`) take priority over the companion filename string that
    // macOS Finder writes alongside `NSFilenamesPboardType`.
    if has_on_paste {
        let files = crate::builtins::clipboard::image::materialize_pasted_external_paths(&item);
        if !files.is_empty() {
            return dispatch_pasted_files(tree, tag, files, window, cx);
        }
    }
    if let Some(text) = item.text().filter(|text| !text.is_empty()) {
        return insert_pasted_text(tree, tag, &text, window, cx);
    }
    let Some(image) = crate::builtins::clipboard::image::first_image(&item) else {
        return false;
    };
    let file = match crate::builtins::clipboard::image::materialize_pasted_image(image) {
        Ok(file) => file,
        Err(error) => {
            log::warn!("[textinput] failed to materialize pasted clipboard image: {error}");
            return false;
        }
    };
    dispatch_pasted_files(tree, tag, vec![file], window, cx)
}

fn insert_pasted_text(
    tree: &Rc<RefCell<NodeTree>>,
    tag: i32,
    text: &str,
    window: &mut Window,
    cx: &mut App,
) -> bool {
    let effect = {
        let mut tree_mut = tree.borrow_mut();
        let Some(this) = tree_mut.nodes.get_mut(&tag) else {
            return false;
        };
        if this.component != "TextInput" || !this.input().editable {
            return false;
        }
        let max_length = this.input().max_length;
        this.input_mut().settle_composition();
        let before = Snapshot::new(this.input().text.clone(), selected_range(this));
        let input = this.input_mut();
        replace_plain_text(
            &mut input.text,
            &mut input.selection,
            &mut input.marked,
            None,
            text,
            max_length,
        );
        if !input.secure_text && input.text != before.text {
            input.history.record_standalone(before);
        }
        this.sync_input_paragraph();
        build_user_edit_effect(this)
    };
    finish_input_effect(tree, tag, effect, window, cx);
    true
}

fn dispatch_pasted_files(
    tree: &Rc<RefCell<NodeTree>>,
    tag: i32,
    files: Vec<crate::builtins::clipboard::image::MaterializedClipboardFile>,
    window: &mut Window,
    cx: &mut App,
) -> bool {
    let mut effect = InputEffect::none();
    effect.events.push((
        "topPaste",
        serde_json::json!({
            "files": files
                .iter()
                .map(crate::builtins::clipboard::image::MaterializedClipboardFile::to_json)
                .collect::<Vec<_>>(),
        }),
    ));
    finish_input_effect(tree, tag, effect, window, cx);
    true
}

pub(crate) fn byte_at_utf16(text: &str, offset: usize) -> usize {
    let mut units = 0;
    for (byte, ch) in text.char_indices() {
        if units >= offset {
            return byte;
        }
        let next = units + ch.len_utf16();
        if next > offset {
            return byte;
        }
        units = next;
    }
    text.len()
}

fn utf16_at_byte(text: &str, offset: usize) -> usize {
    let offset = offset.min(text.len());
    text.char_indices()
        .take_while(|(byte, _)| *byte < offset)
        .map(|(_, ch)| ch.len_utf16())
        .sum()
}

fn byte_range(text: &str, range: Range<usize>) -> Range<usize> {
    let start = byte_at_utf16(text, range.start);
    let end = byte_at_utf16(text, range.end.max(range.start));
    start..end.max(start)
}

/// The selection a new input starts with: the `selection` prop, or else the
/// caret at the end of the text.
pub(crate) fn initial_selection(text: &str, prop_utf16: Option<Range<usize>>) -> Range<usize> {
    prop_utf16.map_or_else(
        || text.len()..text.len(),
        |selection| byte_range(text, selection),
    )
}

pub(crate) fn should_apply_text_update(native_event_count: i32, props_event_count: i32) -> bool {
    props_event_count >= native_event_count
}

fn utf16_range(text: &str, range: Range<usize>) -> Range<usize> {
    utf16_at_byte(text, range.start)..utf16_at_byte(text, range.end)
}

fn selected_range(this: &RNNode) -> Range<usize> {
    this.input().selection.start.min(this.input().text.len())
        ..this.input().selection.end.min(this.input().text.len())
}

fn replacement_range(
    text: &str,
    selection: &Range<usize>,
    marked: &mut Option<Range<usize>>,
    range_utf16: Option<Range<usize>>,
) -> Range<usize> {
    range_utf16
        .map(|range| byte_range(text, range))
        .or_else(|| marked.take())
        .unwrap_or_else(|| selection.clone())
}

/// The longest prefix of `inserted` that keeps `text` within `max_length`
/// UTF-16 units once `range` is replaced, never splitting a character.
fn fit_insert<'a>(
    text: &str,
    range: &Range<usize>,
    inserted: &'a str,
    max_length: usize,
) -> &'a str {
    if max_length == usize::MAX {
        return inserted;
    }
    let kept =
        utf16_at_byte(text, range.start) + text[range.end.min(text.len())..].encode_utf16().count();
    let mut room = max_length.saturating_sub(kept);
    for (byte, ch) in inserted.char_indices() {
        if ch.len_utf16() > room {
            return &inserted[..byte];
        }
        room -= ch.len_utf16();
    }
    inserted
}

fn replace_plain_text(
    text: &mut String,
    selection: &mut Range<usize>,
    marked: &mut Option<Range<usize>>,
    range_utf16: Option<Range<usize>>,
    inserted: &str,
    max_length: usize,
) {
    let range = replacement_range(text, selection, marked, range_utf16);
    let inserted = fit_insert(text, &range, inserted, max_length);
    text.replace_range(range.clone(), inserted);
    let cursor = range.start + inserted.len();
    *selection = cursor..cursor;
    *marked = None;
}

fn replace_marked_text(
    text: &mut String,
    selection: &mut Range<usize>,
    marked: &mut Option<Range<usize>>,
    range_utf16: Option<Range<usize>>,
    inserted: &str,
    selected_range_utf16: Option<Range<usize>>,
    max_length: usize,
) {
    let range = replacement_range(text, selection, marked, range_utf16);
    let inserted = fit_insert(text, &range, inserted, max_length);
    text.replace_range(range.clone(), inserted);
    let composing = range.start..range.start + inserted.len();
    *marked = (!inserted.is_empty()).then_some(composing.clone());
    *selection = selected_range_utf16
        .map(|selected| {
            let selected = byte_range(inserted, selected);
            range.start + selected.start..range.start + selected.end
        })
        .unwrap_or(composing.end..composing.end);
}

fn clear_text_state(
    text: &mut String,
    selection: &mut Range<usize>,
    marked: &mut Option<Range<usize>>,
) -> bool {
    if text.is_empty() {
        return false;
    }
    text.clear();
    *selection = 0..0;
    *marked = None;
    true
}

fn build_user_edit_effect(this: &mut RNNode) -> InputEffect {
    let effect = build_change_effect(this);
    let event_count = this.input().event_count;
    let input = this.input_mut();
    if !input.secure_text {
        input.history.mark_native_edit(event_count);
    }
    effect
}

fn build_change_effect(this: &mut RNNode) -> InputEffect {
    let input = this.input_mut();
    input.event_count += 1;
    input.selection_anchor = None;
    input.caret_upstream = false;
    input.goal_x = None;
    let scrolled_from = this.input().scroll_y;
    keep_caret_visible(this);
    let text = this.input().text.clone();
    let selection = utf16_range(&text, selected_range(this));
    let mut effect = InputEffect {
        events: vec![
            (
                "topChange",
                serde_json::json!({
                    "text": text,
                    "eventCount": this.input().event_count,
                }),
            ),
            (
                "topSelectionChange",
                serde_json::json!({"selection": {"start": selection.start, "end": selection.end}}),
            ),
        ],
        blur: false,
        reset_caret: true,
        notify: true,
    };
    if this.input().scroll_y != scrolled_from {
        effect.events.push(("topScroll", scroll_payload(this)));
    }
    if let Some(payload) = update_content_size(this) {
        effect.events.push(("topContentSizeChange", payload));
    }
    effect
}

fn build_selection_effect(this: &mut RNNode) -> InputEffect {
    let scrolled_from = this.input().scroll_y;
    keep_caret_visible(this);
    let selection = utf16_range(&this.input().text, selected_range(this));
    let mut effect = InputEffect {
        events: vec![(
            "topSelectionChange",
            serde_json::json!({"selection": {"start": selection.start, "end": selection.end}}),
        )],
        blur: false,
        reset_caret: true,
        notify: true,
    };
    if this.input().scroll_y != scrolled_from {
        effect.events.push(("topScroll", scroll_payload(this)));
    }
    effect
}

/// The height of one line in the input's own units, as the caret and the
/// selection use it.
pub(crate) fn input_line_height(this: &RNNode) -> f32 {
    let fragment = this
        .paragraph
        .as_ref()
        .and_then(|paragraph| paragraph.fragments.first());
    match fragment {
        Some(fragment) if fragment.line_height > 0.0 => fragment.line_height,
        Some(fragment) => fragment.font_size.max(14.0) * 1.2,
        None => 14.0 * 1.2,
    }
}

fn viewport_height(this: &RNNode) -> f32 {
    (this.frame.h - this.view.content_insets.top - this.view.content_insets.bottom).max(0.0)
}

/// The height of the wrapped text, which is what scrolls.
pub(crate) fn content_height(this: &RNNode) -> f32 {
    InputLayout::of(this).map_or_else(|| input_line_height(this), |layout| layout.height())
}

/// The width of the widest line of a single-line input.
pub(crate) fn natural_width(this: &RNNode) -> f32 {
    InputLayout::of(this).map_or(0.0, |layout| layout.natural_width())
}

pub(crate) fn max_scroll_y(this: &RNNode) -> f32 {
    (content_height(this) - viewport_height(this)).max(0.0)
}

fn scroll_payload(this: &RNNode) -> serde_json::Value {
    let width =
        (this.frame.w - this.view.content_insets.left - this.view.content_insets.right).max(0.0);
    serde_json::json!({
        "contentOffset": {"x": this.input().scroll_x, "y": this.input().scroll_y},
        "contentSize": {"width": width, "height": content_height(this)},
        "layoutMeasurement": {"width": width, "height": viewport_height(this)},
    })
}

/// Sets the vertical offset of a multiline input on `&mut RNNode`.
pub(crate) fn scroll_input_to_node(this: &mut RNNode, y: f32) -> Option<serde_json::Value> {
    let next = y.clamp(0.0, max_scroll_y(this));
    if (next - this.input().scroll_y).abs() <= f32::EPSILON {
        return None;
    }
    this.input_mut().scroll_y = next;
    Some(scroll_payload(this))
}

fn update_content_size(this: &mut RNNode) -> Option<serde_json::Value> {
    let (width, height) = if this.input().multiline {
        let width = (this.frame.w - this.view.content_insets.left - this.view.content_insets.right)
            .max(0.0);
        (width, content_height(this))
    } else {
        (natural_width(this), input_line_height(this))
    };
    if this.input().content_size == (width, height) {
        return None;
    }
    this.input_mut().content_size = (width, height);
    Some(serde_json::json!({"contentSize": {"width": width, "height": height}}))
}

pub(crate) fn keep_caret_visible(this: &mut RNNode) {
    let Some(layout) = InputLayout::of(this) else {
        this.input_mut().scroll_x = 0.0;
        return;
    };
    let caret = layout.caret(this.input().caret_place());
    if this.input().multiline {
        this.input_mut().scroll_x = 0.0;
        let (top, bottom) = (caret.y, caret.y + caret.h);
        let height = viewport_height(this);
        let mut offset = this.input().scroll_y;
        if top < offset {
            offset = top;
        } else if bottom > offset + height {
            offset = bottom - height;
        }
        this.input_mut().scroll_y = offset.clamp(0.0, max_scroll_y(this));
        return;
    }
    let viewport =
        (this.frame.w - this.view.content_insets.left - this.view.content_insets.right).max(0.0);
    this.input_mut().scroll_x = input_scroll_offset(this.input().scroll_x, caret.x, viewport);
}

fn input_scroll_offset(current: f32, caret_x: f32, viewport: f32) -> f32 {
    let current = current.max(0.0);
    let viewport = viewport.max(0.0);
    if caret_x < current {
        caret_x.max(0.0)
    } else if caret_x > current + viewport {
        (caret_x - viewport + 1.0).max(0.0)
    } else {
        current
    }
}

pub(crate) fn is_editable_by_tag(tree: &Rc<RefCell<NodeTree>>, tag: i32) -> bool {
    tree.borrow()
        .nodes
        .get(&tag)
        .is_some_and(|node| node.component == "TextInput" && node.input().editable)
}

pub(crate) fn settle_native_event_by_tag(tree: &Rc<RefCell<NodeTree>>, tag: i32) {
    let mut tree_mut = tree.borrow_mut();
    if let Some(node) = tree_mut.nodes.get_mut(&tag) {
        if node.component == "TextInput" {
            node.input_mut().history.settle_native_event();
        }
    }
}

pub(crate) fn undo_by_tag(
    tree: &Rc<RefCell<NodeTree>>,
    tag: i32,
    window: &mut Window,
    cx: &mut App,
) -> bool {
    apply_history_step_by_tag(tree, tag, HistoryDirection::Undo, window, cx)
}

pub(crate) fn redo_by_tag(
    tree: &Rc<RefCell<NodeTree>>,
    tag: i32,
    window: &mut Window,
    cx: &mut App,
) -> bool {
    apply_history_step_by_tag(tree, tag, HistoryDirection::Redo, window, cx)
}

fn apply_history_step_by_tag(
    tree: &Rc<RefCell<NodeTree>>,
    tag: i32,
    direction: HistoryDirection,
    window: &mut Window,
    cx: &mut App,
) -> bool {
    let effect = {
        let mut tree_mut = tree.borrow_mut();
        let Some(this) = tree_mut.nodes.get_mut(&tag) else {
            return false;
        };
        if this.component != "TextInput" || !this.input().editable || this.input().secure_text {
            return false;
        }
        let current = Snapshot::new(this.input().text.clone(), selected_range(this));
        let restored = match direction {
            HistoryDirection::Undo => this.input_mut().history.undo(current),
            HistoryDirection::Redo => this
                .input_mut()
                .history
                .redo(current)
                .map(|(snapshot, pushed)| (snapshot, Some(pushed))),
        };
        let Some((snapshot, pushed_to_opposite)) = restored else {
            return false;
        };
        let selection = clamp_selection(&snapshot.text, snapshot.selection);
        let input = this.input_mut();
        input.text = snapshot.text;
        input.clear_marked_without_commit();
        input.place_selection(selection);
        this.sync_input_paragraph();
        let effect = build_change_effect(this);
        if let Some(pushed) = pushed_to_opposite {
            let event_count = this.input().event_count;
            this.input_mut()
                .history
                .mark_history_step(event_count, direction, pushed);
        }
        effect
    };
    finish_input_effect(tree, tag, effect, window, cx);
    true
}

pub(crate) fn clear_text_input_by_tag(
    tree: &Rc<RefCell<NodeTree>>,
    tag: i32,
    window: &mut Window,
    cx: &mut App,
) {
    let effect = {
        let mut tree_mut = tree.borrow_mut();
        let Some(this) = tree_mut.nodes.get_mut(&tag) else {
            return;
        };
        if this.component != "TextInput" {
            return;
        }
        this.input_mut().settle_composition();
        let before = Snapshot::new(this.input().text.clone(), selected_range(this));
        let cleared = {
            let input = this.input_mut();
            clear_text_state(&mut input.text, &mut input.selection, &mut input.marked)
        };
        if !cleared {
            return;
        }
        if !this.input().secure_text {
            this.input_mut().history.record_standalone(before);
        }
        this.sync_input_paragraph();
        build_change_effect(this)
    };
    finish_input_effect(tree, tag, effect, window, cx);
}

pub(crate) fn ime_text_for_range(
    node: &RNNode,
    range_utf16: Range<usize>,
    actual_range: &mut Option<Range<usize>>,
) -> Option<String> {
    let range = byte_range(&node.input().text, range_utf16);
    *actual_range = Some(utf16_range(&node.input().text, range.clone()));
    Some(node.input().text[range].to_owned())
}

pub(crate) fn ime_selected_text_range(node: &RNNode) -> Option<UTF16Selection> {
    Some(UTF16Selection {
        range: utf16_range(&node.input().text, selected_range(node)),
        reversed: node.input().is_reversed(),
    })
}

pub(crate) fn ime_marked_text_range(node: &RNNode) -> Option<Range<usize>> {
    node.input()
        .marked
        .as_ref()
        .map(|range| utf16_range(&node.input().text, range.clone()))
}

pub(crate) fn ime_unmark_text(node: &mut RNNode) {
    node.input_mut().settle_composition();
}

pub(crate) fn ime_replace_text_in_range(
    node: &mut RNNode,
    range_utf16: Option<Range<usize>>,
    text: &str,
    now: std::time::Instant,
) -> InputEffect {
    if !node.input().editable {
        return InputEffect::none();
    }
    if !node.input().multiline && (text.contains('\n') || text.contains('\r')) {
        let mut effect = InputEffect::none();
        effect.events.push((
            "topSubmitEditing",
            serde_json::json!({
                "text": node.input().text,
                "eventCount": node.input().event_count,
            }),
        ));
        return effect;
    }
    let max_length = node.input().max_length;
    let was_marked = node.input().marked.is_some();
    let before = Snapshot::new(node.input().text.clone(), selected_range(node));
    let had_selection = !before.selection.is_empty();
    let input = node.input_mut();
    let range = replacement_range(
        &input.text,
        &input.selection,
        &mut input.marked,
        range_utf16,
    );
    let inserted = fit_insert(&input.text, &range, text, max_length).to_owned();
    input.text.replace_range(range.clone(), &inserted);
    let cursor = range.start + inserted.len();
    input.selection = cursor..cursor;

    if was_marked {
        input.settle_composition();
    } else {
        input.clear_marked_without_commit();
        if !input.secure_text && input.text != before.text {
            let is_typing = !had_selection
                && range.is_empty()
                && !inserted.is_empty()
                && !inserted.contains('\n')
                && !inserted.contains('\r');
            if is_typing {
                input
                    .history
                    .record_typing(before, range.start, &inserted, cursor, now);
            } else {
                input.history.record_standalone(before);
            }
        }
    }
    node.sync_input_paragraph();
    build_user_edit_effect(node)
}

pub(crate) fn ime_replace_and_mark_text_in_range(
    node: &mut RNNode,
    range_utf16: Option<Range<usize>>,
    new_text: &str,
    new_selected_range_utf16: Option<Range<usize>>,
) -> InputEffect {
    if !node.input().editable {
        return InputEffect::none();
    }
    let max_length = node.input().max_length;
    if node.input().marked.is_none() && !node.input().secure_text {
        let before = Snapshot::new(node.input().text.clone(), selected_range(node));
        node.input_mut().history.begin_composition(before);
    }
    let input = node.input_mut();
    replace_marked_text(
        &mut input.text,
        &mut input.selection,
        &mut input.marked,
        range_utf16,
        new_text,
        new_selected_range_utf16,
        max_length,
    );
    if input.marked.is_none() {
        input.settle_composition();
    }
    node.sync_input_paragraph();
    build_change_effect(node)
}

pub(crate) fn finish_ime_action(
    boundary: &mut RNBoundaryView,
    effect: InputEffect,
    window: &mut Window,
    cx: &mut Context<RNBoundaryView>,
) {
    if effect.events.is_empty() && !effect.blur && !effect.reset_caret && !effect.notify {
        return;
    }
    let (host, frame_hook) = {
        let tree_ref = boundary.tree.borrow();
        (tree_ref.host.clone(), tree_ref.frame_hook.clone())
    };
    for (name, payload) in &effect.events {
        host.dispatch_event(boundary.tag, name, payload);
    }
    if !effect.events.is_empty() {
        frame_hook.arm(window);
    }
    if effect.blur {
        crate::focus_restore::blur_to_window_fallback(window, cx);
    }
    if effect.reset_caret {
        boundary.reset_text_input_caret(cx);
    }
    if effect.notify {
        cx.notify();
    }
}

pub(crate) fn ime_bounds_for_range(
    node: &RNNode,
    range_utf16: Range<usize>,
    element_bounds: Bounds<Pixels>,
) -> Option<Bounds<Pixels>> {
    let layout = InputLayout::of(node)?;
    let range = byte_range(&node.input().text, range_utf16);
    let rect = layout
        .range_rects(&range, 0.0)
        .into_iter()
        .next()
        .unwrap_or_else(|| {
            let caret = layout.caret(CaretPlace {
                offset: range.start,
                upstream: node.input().caret_upstream && range.start == node.input().focus(),
            });
            RectF { w: 1.0, ..caret }
        });
    let (scale_x, scale_y) = node.cumulative_scale();
    let (text_x, text_y) = text_origin(node);
    Some(Bounds {
        origin: element_bounds.origin
            + gpui::point(
                px((text_x + rect.x) * scale_x),
                px((text_y + rect.y) * scale_y),
            ),
        size: gpui::size(px(rect.w * scale_x), px(rect.h * scale_y)),
    })
}

pub(crate) fn ime_character_index_for_point(node: &RNNode, point: Point<Pixels>) -> Option<usize> {
    let place = place_at_point(node, point)?;
    Some(utf16_at_byte(&node.input().text, place.offset))
}

pub(crate) fn ime_set_selected_text_range(
    node: &mut RNNode,
    range_utf16: Range<usize>,
) -> Option<serde_json::Value> {
    let selection = byte_range(&node.input().text, range_utf16);
    let input = node.input_mut();
    input.selection = selection;
    input.selection_anchor = None;
    input.caret_upstream = false;
    input.goal_x = None;
    input.settle_composition();
    input.history.break_group();
    input.history.settle_native_event();
    keep_caret_visible(node);
    let selection = utf16_range(&node.input().text, selected_range(node));
    Some(serde_json::json!({"selection": {"start": selection.start, "end": selection.end}}))
}

#[cfg(test)]
mod tests {
    use super::{
        byte_at_utf16, clear_text_state, initial_selection, input_scroll_offset,
        replace_marked_text, replace_plain_text, should_apply_text_update, utf16_at_byte,
    };

    #[test]
    fn utf16_offsets_round_trip_as_unicode_scalar_boundaries() {
        let text = "a😀é";
        for offset in [0, 1, 3, 4] {
            let byte = byte_at_utf16(text, offset);
            assert_eq!(utf16_at_byte(text, byte), offset);
        }
        assert_eq!(byte_at_utf16(text, 2), 1);
    }

    #[test]
    fn plain_replacement_handles_a_selected_surrogate_pair() {
        let mut text = "A😀Z".to_owned();
        let mut selection = 1..5;
        let mut marked = None;

        replace_plain_text(
            &mut text,
            &mut selection,
            &mut marked,
            Some(1..3),
            "é",
            usize::MAX,
        );

        assert_eq!(text, "AéZ");
        assert_eq!(selection, 3..3);
        assert_eq!(marked, None);
    }

    #[test]
    fn insertion_stops_at_max_length_without_splitting_a_character() {
        let mut text = "ab".to_owned();
        let mut selection = 2..2;
        let mut marked = None;

        replace_plain_text(&mut text, &mut selection, &mut marked, None, "😀c", 3);
        assert_eq!(text, "ab");

        replace_plain_text(&mut text, &mut selection, &mut marked, None, "cd", 3);
        assert_eq!(text, "abc");
        assert_eq!(selection, 3..3);

        selection = 0..3;
        replace_plain_text(&mut text, &mut selection, &mut marked, None, "wxyz", 3);
        assert_eq!(text, "wxy");
    }

    #[test]
    fn marked_composition_replaces_its_previous_marked_text() {
        let mut text = "Hi ".to_owned();
        let mut selection = 3..3;
        let mut marked = None;

        replace_marked_text(
            &mut text,
            &mut selection,
            &mut marked,
            None,
            "k",
            None,
            usize::MAX,
        );
        assert_eq!(text, "Hi k");
        assert_eq!(marked, Some(3..4));

        replace_marked_text(
            &mut text,
            &mut selection,
            &mut marked,
            None,
            "か",
            Some(1..1),
            usize::MAX,
        );
        assert_eq!(text, "Hi か");
        assert_eq!(marked, Some(3..6));
        assert_eq!(selection, 6..6);

        replace_plain_text(&mut text, &mut selection, &mut marked, None, "", usize::MAX);
        assert_eq!(text, "Hi ");
        assert_eq!(marked, None);
    }

    #[test]
    fn a_new_input_takes_the_selection_prop_or_puts_the_caret_at_the_end() {
        assert_eq!(initial_selection("hello", Some(1..3)), 1..3);
        assert_eq!(initial_selection("hello", None), 5..5);
    }

    #[test]
    fn stale_props_do_not_replace_text_after_a_newer_native_edit() {
        assert!(!should_apply_text_update(3, 2));
        assert!(should_apply_text_update(3, 3));
        assert!(should_apply_text_update(3, 4));
    }

    #[test]
    fn clear_command_resets_text_selection_and_composition() {
        let mut text = "A😀".to_owned();
        let mut selection = 1..5;
        let mut marked = Some(1..5);
        assert!(clear_text_state(&mut text, &mut selection, &mut marked));
        assert_eq!(text, "");
        assert_eq!(selection, 0..0);
        assert_eq!(marked, None);
        assert!(!clear_text_state(&mut text, &mut selection, &mut marked));
    }

    #[test]
    fn horizontal_scroll_keeps_the_caret_inside_the_viewport() {
        assert_eq!(input_scroll_offset(0.0, 180.0, 100.0), 81.0);
        assert_eq!(input_scroll_offset(81.0, 40.0, 100.0), 40.0);
        assert_eq!(input_scroll_offset(40.0, 90.0, 100.0), 40.0);
    }
}

pub(crate) fn desktop_navigation_event(stroke: &gpui::Keystroke) -> Option<&'static str> {
    let modifiers = stroke.modifiers;
    let no_other = !modifiers.alt && !modifiers.platform && !modifiers.shift;
    let chord_enabled = if cfg!(target_os = "macos") {
        modifiers.platform && !modifiers.alt && !modifiers.control && !modifiers.shift
    } else if modifiers.alt && !modifiers.control && !modifiers.platform && !modifiers.shift {
        true
    } else {
        modifiers.control && no_other
    };
    if !chord_enabled {
        return None;
    }
    let (back, forward) = if cfg!(target_os = "macos") || modifiers.control {
        ("[", "]")
    } else {
        ("left", "right")
    };
    if stroke.key == back {
        Some("hardwareBackPress")
    } else if stroke.key == forward {
        Some("hardwareForwardPress")
    } else {
        None
    }
}

/// What a `TextInput` node holds besides what every node does.
#[derive(Clone, Debug)]
pub(crate) struct TextInputState {
    pub(crate) text: String,
    pub(crate) placeholder: String,
    pub(crate) placeholder_mode: bool,
    pub(crate) text_color: u32,
    pub(crate) selection_color: u32,
    pub(crate) multiline: bool,
    pub(crate) editable: bool,
    pub(crate) placeholder_color: u32,
    pub(crate) caret_hidden: bool,
    pub(crate) select_on_focus: bool,
    pub(crate) submit_behavior: SubmitBehavior,
    pub(crate) max_length: usize,
    pub(crate) context_menu_hidden: bool,
    pub(crate) has_on_paste: bool,
    /// Until when a click selects all, because it is the one that focused the input.
    pub(crate) select_all_until: Option<std::time::Instant>,
    pub(crate) secure_text: bool,
    pub(crate) selection: std::ops::Range<usize>,
    pub(crate) scroll_x: f32,
    pub(crate) scroll_y: f32,
    pub(crate) content_size: (f32, f32),
    /// The end of the selection that stays put while the other end moves. Only
    /// set while a selection is being made or extended.
    pub(crate) selection_anchor: Option<usize>,
    /// The caret sits at the end of its row at a soft wrap, not the start of the next.
    pub(crate) caret_upstream: bool,
    /// The column vertical arrows aim for, kept across consecutive moves.
    pub(crate) goal_x: Option<f32>,
    /// The button is held after a press in the text.
    pub(crate) dragging: bool,
    pub(crate) marked: Option<std::ops::Range<usize>>,
    pub(crate) event_count: i32,
    /// The `text` prop React last committed.
    pub(crate) prop_text: String,
    pub(crate) caret_visible: bool,
    pub(crate) history: UndoHistory,
}

impl TextInputState {
    /// Finishes any active IME composition so `marked` and
    /// `history.pending_composition` always transition together.
    pub(crate) fn settle_composition(&mut self) {
        self.marked = None;
        if !self.secure_text {
            let after = self.text.clone();
            self.history.commit_composition(&after);
        } else {
            self.history.discard_composition();
        }
    }

    fn clear_marked_without_commit(&mut self) {
        self.marked = None;
        self.history.discard_composition();
    }

    pub(crate) fn on_blur(&mut self) {
        self.settle_composition();
        self.history.break_group();
        self.history.settle_native_event();
    }

    /// Replaces the whole text on JavaScript's behalf. The caret keeps its
    /// distance from the end, so one at the end stays there.
    fn replace_text(&mut self, text: &str) {
        if text == self.text {
            return;
        }
        let from_end = utf16_at_byte(&self.text, self.text.len())
            - utf16_at_byte(&self.text, self.focus().min(self.text.len()));
        let caret = byte_at_utf16(
            text,
            utf16_at_byte(text, text.len()).saturating_sub(from_end),
        );
        self.text = text.to_owned();
        self.clear_marked_without_commit();
        self.place_selection(caret..caret);
    }

    /// A selection JavaScript chose: it has no direction or column of its own.
    fn place_selection(&mut self, selection: Range<usize>) {
        self.selection = selection;
        self.selection_anchor = None;
        self.caret_upstream = false;
        self.goal_x = None;
    }

    /// The selection runs from `anchor` to `focus`; the focus is the end the
    /// caret is at, and the end that moves when the selection is extended.
    pub(crate) fn select_between(&mut self, anchor: usize, focus: CaretPlace) {
        self.selection = anchor.min(focus.offset)..anchor.max(focus.offset);
        self.selection_anchor = Some(anchor);
        self.caret_upstream = focus.upstream;
    }

    /// The selection's focus is at its start.
    pub(crate) fn is_reversed(&self) -> bool {
        !self.selection.is_empty() && self.selection_anchor == Some(self.selection.end)
    }

    /// The end of the selection that stays put when it is extended.
    pub(crate) fn anchor(&self) -> usize {
        if self.is_reversed() {
            self.selection.end
        } else {
            self.selection.start
        }
    }

    /// The end of the selection the caret is at.
    pub(crate) fn focus(&self) -> usize {
        if self.is_reversed() {
            self.selection.start
        } else {
            self.selection.end
        }
    }

    pub(crate) fn caret_place(&self) -> CaretPlace {
        CaretPlace {
            offset: self.focus().min(self.text.len()),
            upstream: self.caret_upstream,
        }
    }

    /// What a node that is not a `TextInput` reads.
    pub(crate) const EMPTY: Self = Self {
        text: String::new(),
        placeholder: String::new(),
        placeholder_mode: true,
        text_color: 0xff000000,
        selection_color: 0,
        multiline: false,
        editable: true,
        placeholder_color: 0xff8e8e93,
        caret_hidden: false,
        select_on_focus: false,
        submit_behavior: SubmitBehavior::Default,
        max_length: usize::MAX,
        context_menu_hidden: false,
        has_on_paste: false,
        select_all_until: None,
        secure_text: false,
        selection: 0..0,
        scroll_x: 0.0,
        scroll_y: 0.0,
        content_size: (0.0, 0.0),
        selection_anchor: None,
        caret_upstream: false,
        goal_x: None,
        dragging: false,
        marked: None,
        event_count: 0,
        prop_text: String::new(),
        caret_visible: false,
        history: UndoHistory::EMPTY,
    };
}

/// `core-private:` this reads and writes `RNNodeView`'s input fields directly.
/// What Enter does, from `submitBehavior`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub(crate) enum SubmitBehavior {
    /// Not set by JS: a single-line input submits, a multiline one adds a line.
    #[default]
    Default,
    Submit,
    BlurAndSubmit,
    Newline,
}

impl SubmitBehavior {
    pub(crate) fn parse(name: &str) -> Self {
        match name {
            "submit" => Self::Submit,
            "blurAndSubmit" => Self::BlurAndSubmit,
            "newline" => Self::Newline,
            _ => Self::Default,
        }
    }

    /// Whether Enter inserts a newline for an input that is `multiline`.
    pub(crate) fn inserts_newline(self, multiline: bool) -> bool {
        match self {
            Self::Newline => multiline,
            Self::Submit | Self::BlurAndSubmit => false,
            Self::Default => multiline,
        }
    }

    /// Whether Enter blurs the input once it has submitted: a single-line
    /// input does unless `submitBehavior` is `submit`.
    pub(crate) fn blurs(self, multiline: bool) -> bool {
        match self {
            Self::BlurAndSubmit => true,
            Self::Default => !multiline,
            Self::Submit | Self::Newline => false,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum EnterOutcome {
    Ignore,
    InsertNewline,
    Submit { blur: bool },
}

/// Resolves how an `enter` keystroke acts on `TextInput`: non-shift modifiers
/// bypass native text editing so JS shortcut handlers own them, and `Shift+Enter`
/// on a multiline input inserts a newline regardless of `submitBehavior`.
pub(crate) fn resolve_enter_outcome(
    submit_behavior: SubmitBehavior,
    multiline: bool,
    modifiers: gpui::Modifiers,
) -> EnterOutcome {
    if modifiers.control || modifiers.alt || modifiers.platform {
        return EnterOutcome::Ignore;
    }
    if multiline && modifiers.shift {
        return EnterOutcome::InsertNewline;
    }
    if submit_behavior.inserts_newline(multiline) {
        EnterOutcome::InsertNewline
    } else {
        EnterOutcome::Submit {
            blur: submit_behavior.blurs(multiline),
        }
    }
}

/// The placeholder's colour: the one the app asked for, or the platform grey.
pub(crate) fn placeholder_color(requested: u32) -> u32 {
    if requested == 0 {
        0xff8e8e93
    } else {
        requested
    }
}

pub(crate) fn apply_update(this: &mut RNNode, op: &rn_gpui_sys::ffi::MountOp) {
    let next = TextInputProps::from_json(&op.extension_props_json);
    this.input_mut().secure_text = next.secure;
    if next.secure {
        this.input_mut().history.clear();
    }
    // Only a new `text` is applied: an unrelated update must not undo what
    // `setTextAndSelection` wrote since. `selection` is read on creation only;
    // later values arrive through that command.
    if should_apply_text_update(this.input().event_count, next.event_count) {
        if next.text == this.input().text {
            this.input_mut()
                .history
                .acknowledge_native_event(next.event_count);
        } else if next.text != this.input().prop_text {
            let secure = this.input().secure_text;
            if !secure
                && this
                    .input()
                    .history
                    .can_fold_controlled_transform(next.event_count)
            {
                let input = this.input_mut();
                input.replace_text(&next.text);
                let new_text = input.text.clone();
                let new_selection = input.selection.clone();
                input
                    .history
                    .fold_controlled_transform(&new_text, new_selection);
            } else {
                this.input_mut().settle_composition();
                let before = Snapshot::new(this.input().text.clone(), selected_range(this));
                let input = this.input_mut();
                input.replace_text(&next.text);
                if !secure {
                    input.history.record_standalone(before);
                }
            }
        }
    }
    if next.text != this.input().prop_text {
        this.input_mut().prop_text = next.text;
    }
    this.input_mut().placeholder = next.placeholder;
    this.input_mut().selection_color = next.selection_color;
    this.input_mut().multiline = next.multiline;
    this.input_mut().editable = next.editable;
    this.input_mut().placeholder_color = placeholder_color(next.placeholder_color);
    this.input_mut().caret_hidden = next.caret_hidden;
    this.input_mut().select_on_focus = next.select_on_focus;
    this.input_mut().submit_behavior = next.submit_behavior;
    this.input_mut().max_length = next.max_length;
    this.input_mut().context_menu_hidden = next.context_menu_hidden;
    this.input_mut().has_on_paste = next.on_paste;
}

/// The `setTextAndSelection` view command: a one-time write of the text, the
/// selection (UTF-16 offsets) or both. It is dropped when JavaScript had not yet
/// seen the newest native edit.
pub(crate) fn set_text_and_selection_by_tag(
    tree: &Rc<RefCell<NodeTree>>,
    tag: i32,
    most_recent_event_count: i32,
    value: Option<&str>,
    selection: Option<Range<usize>>,
    window: &mut Window,
    cx: &mut App,
) {
    let effect = {
        let mut tree_mut = tree.borrow_mut();
        let Some(this) = tree_mut.nodes.get_mut(&tag) else {
            return;
        };
        if this.component != "TextInput"
            || !should_apply_text_update(this.input().event_count, most_recent_event_count)
        {
            return;
        }
        let scrolled_from = this.input().scroll_y;
        let current_selection = selected_range(this);
        let input = this.input_mut();
        if let Some(value) = value {
            if value == input.text {
                input
                    .history
                    .acknowledge_native_event(most_recent_event_count);
            } else if !input.secure_text
                && selection.is_none()
                && input
                    .history
                    .can_fold_controlled_transform(most_recent_event_count)
            {
                input.replace_text(value);
                let new_text = input.text.clone();
                let new_selection = input.selection.clone();
                input
                    .history
                    .fold_controlled_transform(&new_text, new_selection);
            } else {
                input.settle_composition();
                let before = Snapshot::new(input.text.clone(), current_selection);
                input.replace_text(value);
                if !input.secure_text {
                    input.history.record_standalone(before);
                }
            }
        }
        if let Some(selection) = selection {
            let selection = byte_range(&input.text, selection);
            input.place_selection(selection);
            if value.is_none() {
                input.history.break_group();
            }
        }
        this.sync_input_paragraph();
        keep_caret_visible(this);
        let mut effect = InputEffect {
            events: Vec::new(),
            blur: false,
            reset_caret: true,
            notify: true,
        };
        if this.input().scroll_y != scrolled_from {
            effect.events.push(("topScroll", scroll_payload(this)));
        }
        if let Some(payload) = update_content_size(this) {
            effect.events.push(("topContentSizeChange", payload));
        }
        effect
    };
    finish_input_effect(tree, tag, effect, window, cx);
}

/// `core-private:` the node stores these as its own fields, so the module both
pub(crate) struct TextInputProps {
    pub text: String,
    pub placeholder: String,
    pub selection_color: u32,
    pub multiline: bool,
    pub editable: bool,
    pub secure: bool,
    pub placeholder_color: u32,
    pub caret_hidden: bool,
    pub select_on_focus: bool,
    pub submit_behavior: SubmitBehavior,
    pub max_length: usize,
    pub context_menu_hidden: bool,
    pub on_paste: bool,
    pub event_count: i32,
    pub selection: Option<Range<usize>>,
}

impl TextInputProps {
    pub(crate) fn from_json(json: &str) -> Self {
        let value: serde_json::Value =
            serde_json::from_str(json).unwrap_or(serde_json::Value::Null);
        let string = |key: &str| {
            value
                .get(key)
                .and_then(serde_json::Value::as_str)
                .unwrap_or_default()
                .to_string()
        };
        let flag = |key: &str, default: bool| {
            value
                .get(key)
                .and_then(serde_json::Value::as_bool)
                .unwrap_or(default)
        };
        let number = |key: &str| {
            value
                .get(key)
                .and_then(serde_json::Value::as_i64)
                .unwrap_or_default()
        };
        let selection = flag("selectionSet", false).then(|| {
            number("selectionStart").max(0) as usize..number("selectionEnd").max(0) as usize
        });
        Self {
            text: string("text"),
            placeholder: string("placeholder"),
            selection_color: number("selectionColor") as u32,
            multiline: flag("multiline", false),
            editable: flag("editable", true),
            secure: flag("secure", false),
            placeholder_color: number("placeholderTextColor") as u32,
            caret_hidden: flag("caretHidden", false),
            select_on_focus: flag("selectTextOnFocus", false),
            submit_behavior: SubmitBehavior::parse(
                value
                    .get("submitBehavior")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or_default(),
            ),
            max_length: value
                .get("maxLength")
                .and_then(serde_json::Value::as_u64)
                .map_or(usize::MAX, |length| length as usize),
            context_menu_hidden: flag("contextMenuHidden", false),
            on_paste: flag("onPaste", false),
            event_count: number("eventCount") as i32,
            selection,
        }
    }
}

#[cfg(test)]
mod submit_behavior_tests {
    use super::{resolve_enter_outcome, EnterOutcome, SubmitBehavior};
    use gpui::Modifiers;

    #[test]
    fn enter_follows_the_submit_behavior_and_the_input_kind() {
        assert!(SubmitBehavior::Default.inserts_newline(true));
        assert!(!SubmitBehavior::Default.inserts_newline(false));
        assert!(!SubmitBehavior::Submit.inserts_newline(true));
        assert!(!SubmitBehavior::BlurAndSubmit.inserts_newline(true));
        assert!(SubmitBehavior::Newline.inserts_newline(true));
        assert!(!SubmitBehavior::Newline.inserts_newline(false));
        assert!(SubmitBehavior::BlurAndSubmit.blurs(true));
        assert!(SubmitBehavior::Default.blurs(false));
        assert!(!SubmitBehavior::Default.blurs(true));
        assert!(!SubmitBehavior::Submit.blurs(false));
    }

    #[test]
    fn names_from_the_props_parse() {
        assert_eq!(SubmitBehavior::parse("submit"), SubmitBehavior::Submit);
        assert_eq!(
            SubmitBehavior::parse("blurAndSubmit"),
            SubmitBehavior::BlurAndSubmit
        );
        assert_eq!(SubmitBehavior::parse("newline"), SubmitBehavior::Newline);
        assert_eq!(SubmitBehavior::parse("default"), SubmitBehavior::Default);
    }

    #[test]
    fn modified_enter_leaves_newline_and_submit_to_js() {
        for modifiers in [
            Modifiers {
                platform: true,
                ..Default::default()
            },
            Modifiers {
                control: true,
                ..Default::default()
            },
            Modifiers {
                alt: true,
                ..Default::default()
            },
        ] {
            assert_eq!(
                resolve_enter_outcome(SubmitBehavior::Default, true, modifiers),
                EnterOutcome::Ignore
            );
            assert_eq!(
                resolve_enter_outcome(SubmitBehavior::Submit, true, modifiers),
                EnterOutcome::Ignore
            );
            assert_eq!(
                resolve_enter_outcome(SubmitBehavior::Default, false, modifiers),
                EnterOutcome::Ignore
            );
        }
    }

    #[test]
    fn shift_enter_inserts_newline_on_multiline_submit_inputs() {
        let shift = Modifiers {
            shift: true,
            ..Default::default()
        };
        assert_eq!(
            resolve_enter_outcome(SubmitBehavior::Submit, true, shift),
            EnterOutcome::InsertNewline
        );
        assert_eq!(
            resolve_enter_outcome(SubmitBehavior::BlurAndSubmit, true, shift),
            EnterOutcome::InsertNewline
        );
        assert_eq!(
            resolve_enter_outcome(SubmitBehavior::Submit, true, Modifiers::default()),
            EnterOutcome::Submit { blur: false }
        );
    }
}
