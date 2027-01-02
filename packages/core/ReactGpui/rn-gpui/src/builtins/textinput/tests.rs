//! A mounted multiline `TextInput` driven the way a user drives it: key presses,
//! mouse events and the input-method handler, read back through the events JS
//! receives and the handler the OS reads.

use super::input::{content_height, input_line_height, set_text_and_selection_by_tag};
use super::layout::InputLayout;
use crate::boundary_view::RNBoundaryView;
use crate::store::test_support::{
    activate, apply, create, draw, focus_node, insert, op, store_with_root,
};
use crate::store::ViewStore;
use gpui::{
    point, px, AnyWindowHandle, AppContext, Bounds, Entity, EntityInputHandler, Modifiers,
    MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, PlatformInput, TestAppContext,
};
use rn_gpui_sys::ffi::{MountKind, ParagraphFlat, TextFragmentFlat};
use std::ops::Range;

const MAC: bool = cfg!(target_os = "macos");
const HOST_OS: gpui::OperatingSystem = if MAC {
    gpui::OperatingSystem::Mac
} else {
    gpui::OperatingSystem::Linux
};

/// The key that moves by a word on this platform, as `Keystroke::parse` spells it.
fn word_modifier() -> &'static str {
    if MAC {
        "alt"
    } else {
        "ctrl"
    }
}

struct Spec {
    text: &'static str,
    width: f32,
    height: f32,
}

struct Input {
    store: Entity<ViewStore>,
    window: AnyWindowHandle,
    node: Entity<RNBoundaryView>,
}

fn paragraph(text: &str, font_family: &str, font_size: f32, line_height: f32) -> ParagraphFlat {
    ParagraphFlat {
        fragments: vec![TextFragmentFlat {
            text: text.to_string(),
            font_family: font_family.into(),
            font_size,
            line_height,
            font_weight: 400,
            color: 0xff000000,
            ..Default::default()
        }],
        ..Default::default()
    }
}

fn mount_with(
    cx: &mut TestAppContext,
    spec: Spec,
    font_family: &str,
    font_size: f32,
    line_height: f32,
) -> Input {
    cx.update(crate::text::install_measure_handler);
    let (store, _root) = store_with_root(cx);
    let window = cx.read_entity(&store, |store, _| store.window);
    activate(cx, window);
    let mut input = create(1, "TextInput");
    input.frame = rn_gpui_sys::ffi::RectF {
        x: 0.0,
        y: 0.0,
        w: spec.width,
        h: spec.height,
    };
    input.extension_props_json =
        serde_json::json!({"text": spec.text, "multiline": true, "eventCount": 0}).to_string();
    input.has_paragraph = true;
    input.paragraph = paragraph(spec.text, font_family, font_size, line_height);
    apply(cx, &store, vec![input, insert(1, -1)]);
    draw(cx, window);
    focus_node(cx, &store, window, 1);
    let node = cx.read_entity(&store, |store, _| {
        store.tree.borrow().boundaries[&1].clone()
    });
    let input = Input {
        store,
        window,
        node,
    };
    input.select(spec.text.len()..spec.text.len(), cx);
    input.take_events(cx);
    input
}

fn mount(cx: &mut TestAppContext, spec: Spec) -> Input {
    mount_with(cx, spec, "monospace", 14.0, 20.0)
}

impl Input {
    fn line_height(&self, cx: &mut TestAppContext) -> f32 {
        cx.read_entity(&self.store, |store, _| {
            input_line_height(&store.tree.borrow().nodes[&1])
        })
    }

    fn text(&self, cx: &mut TestAppContext) -> String {
        cx.read_entity(&self.store, |store, _| {
            store.tree.borrow().nodes[&1].input().text.clone()
        })
    }

    /// The selection in UTF-16 units and whether its focus is at the start.
    fn selection(&self, cx: &mut TestAppContext) -> (Range<usize>, bool) {
        cx.update_window(self.window, |_, window, app| {
            self.node.update(app, |node, cx| {
                let selection = node
                    .selected_text_range(false, window, cx)
                    .expect("a text input has a selection");
                (selection.range, selection.reversed)
            })
        })
        .unwrap()
    }

    fn selected_text(&self, cx: &mut TestAppContext) -> String {
        let text = self.text(cx);
        let (range, _) = self.selection(cx);
        let units: Vec<u16> = text.encode_utf16().collect();
        String::from_utf16(&units[range]).unwrap()
    }

    fn caret(&self, cx: &mut TestAppContext) -> usize {
        let (range, reversed) = self.selection(cx);
        if reversed {
            range.start
        } else {
            range.end
        }
    }

    fn select(&self, range: Range<usize>, cx: &mut TestAppContext) {
        cx.update_window(self.window, |_, window, app| {
            self.node.update(app, |node, cx| {
                node.set_selected_text_range(range, window, cx);
            });
        })
        .unwrap();
    }

    fn press(&self, cx: &mut TestAppContext, keys: &str) {
        let keystroke = gpui::Keystroke::parse_with_os(keys, HOST_OS).unwrap();
        cx.update_window(self.window, |_, window, app| {
            window.dispatch_keystroke(keystroke, app);
        })
        .unwrap();
        draw(cx, self.window);
    }

    fn type_text(&self, cx: &mut TestAppContext, text: &str) {
        cx.update_window(self.window, |_, window, app| {
            self.node.update(app, |node, cx| {
                node.replace_text_in_range(None, text, window, cx);
            });
        })
        .unwrap();
        draw(cx, self.window);
    }

    fn mouse_down(&self, cx: &mut TestAppContext, x: f32, y: f32, click_count: usize) {
        self.dispatch(
            cx,
            PlatformInput::MouseDown(MouseDownEvent {
                button: MouseButton::Left,
                position: point(px(x), px(y)),
                modifiers: Modifiers::default(),
                click_count,
                first_mouse: false,
            }),
        );
    }

    fn mouse_drag_to(&self, cx: &mut TestAppContext, x: f32, y: f32) {
        self.dispatch(
            cx,
            PlatformInput::MouseMove(MouseMoveEvent {
                position: point(px(x), px(y)),
                pressed_button: Some(MouseButton::Left),
                modifiers: Modifiers::default(),
            }),
        );
    }

    fn mouse_up(&self, cx: &mut TestAppContext, x: f32, y: f32) {
        self.dispatch(
            cx,
            PlatformInput::MouseUp(MouseUpEvent {
                button: MouseButton::Left,
                position: point(px(x), px(y)),
                modifiers: Modifiers::default(),
                click_count: 1,
            }),
        );
    }

    fn mouse_hover(&self, cx: &mut TestAppContext, x: f32, y: f32) {
        self.dispatch(
            cx,
            PlatformInput::MouseMove(MouseMoveEvent {
                position: point(px(x), px(y)),
                pressed_button: None,
                modifiers: Modifiers::default(),
            }),
        );
    }

    fn dispatch(&self, cx: &mut TestAppContext, event: PlatformInput) {
        cx.update_window(self.window, |_, window, app| {
            window.dispatch_event(event, app);
        })
        .unwrap();
        draw(cx, self.window);
    }

    /// The pixel position of the middle of visual row `row`, `x` from the left.
    fn row_point(&self, cx: &mut TestAppContext, x: f32, row: usize) -> (f32, f32) {
        (x, (row as f32 + 0.5) * self.line_height(cx))
    }

    fn take_events(&self, cx: &mut TestAppContext) -> Vec<(String, serde_json::Value)> {
        cx.read_entity(&self.store, |store, _| store.host.take_dispatched_events())
            .into_iter()
            .map(|(_, name, payload)| (name, payload))
            .collect()
    }

    fn scroll_y(&self, cx: &mut TestAppContext) -> f32 {
        cx.read_entity(&self.store, |store, _| {
            store.tree.borrow().nodes[&1].input().scroll_y
        })
    }

    fn caret_rect(&self, cx: &mut TestAppContext) -> rn_gpui_sys::ffi::RectF {
        cx.read_entity(&self.store, |store, _| {
            let tree = store.tree.borrow();
            let node = &tree.nodes[&1];
            InputLayout::of(node)
                .expect("a text input has a layout")
                .caret(node.input().caret_place())
        })
    }

    fn content_height(&self, cx: &mut TestAppContext) -> f32 {
        cx.read_entity(&self.store, |store, _| {
            content_height(&store.tree.borrow().nodes[&1])
        })
    }

    /// React laying the input out at another height, as it does once the text
    /// it committed needs more or fewer rows.
    fn resize(&self, cx: &mut TestAppContext, height: f32) {
        let frame = cx.read_entity(&self.store, |store, _| store.tree.borrow().nodes[&1].frame);
        let mut update = op(MountKind::Update);
        update.tag = 1;
        update.component = "TextInput".into();
        update.props_changed = false;
        update.frame = rn_gpui_sys::ffi::RectF { h: height, ..frame };
        apply(cx, &self.store, vec![update]);
        draw(cx, self.window);
    }

    fn content_heights(&self, cx: &mut TestAppContext) -> Vec<f64> {
        self.take_events(cx)
            .into_iter()
            .filter(|(name, _)| name == "topContentSizeChange")
            .filter_map(|(_, payload)| payload["contentSize"]["height"].as_f64())
            .collect()
    }

    fn element_bounds(&self, cx: &mut TestAppContext) -> Bounds<gpui::Pixels> {
        cx.read_entity(&self.store, |store, _| {
            let frame = store.tree.borrow().nodes[&1].frame;
            Bounds::new(
                point(px(0.0), px(0.0)),
                gpui::size(px(frame.w), px(frame.h)),
            )
        })
    }

    fn marked_range(&self, cx: &mut TestAppContext) -> Option<Range<usize>> {
        cx.update_window(self.window, |_, window, app| {
            self.node
                .update(app, |node, cx| node.marked_text_range(window, cx))
        })
        .unwrap()
    }

    fn compose(&self, cx: &mut TestAppContext, preedit: &str) {
        cx.update_window(self.window, |_, window, app| {
            self.node.update(app, |node, cx| {
                node.replace_and_mark_text_in_range(None, preedit, None, window, cx);
            });
        })
        .unwrap();
        draw(cx, self.window);
    }

    fn bounds_for_range(
        &self,
        cx: &mut TestAppContext,
        range: Range<usize>,
    ) -> Bounds<gpui::Pixels> {
        let element = self.element_bounds(cx);
        cx.update_window(self.window, |_, window, app| {
            self.node.update(app, |node, cx| {
                node.bounds_for_range(range, element, window, cx)
                    .expect("a text input reports bounds")
            })
        })
        .unwrap()
    }
}

/// 60 characters with no break opportunity, which wrap on character
/// boundaries into several visual rows of a 120-pixel-wide input.
const WRAPPED: &str = "abcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefgh";

fn wrapped(cx: &mut TestAppContext) -> Input {
    mount(
        cx,
        Spec {
            text: WRAPPED,
            width: 120.0,
            height: 80.0,
        },
    )
}

#[gpui::test]
fn clicking_a_wrapped_row_places_the_caret_in_that_row(cx: &mut TestAppContext) {
    let input = wrapped(cx);
    let (x, y) = input.row_point(cx, 1.0, 1);
    input.mouse_down(cx, x, y, 1);
    let caret = input.caret(cx);
    assert!(
        caret > 0 && caret < WRAPPED.len() / 2,
        "a click on the second row lands near its start, got {caret} of {}",
        WRAPPED.len()
    );
}

#[gpui::test]
fn up_and_down_move_between_wrapped_rows(cx: &mut TestAppContext) {
    let input = wrapped(cx);
    input.select(0..0, cx);
    input.press(cx, "down");
    let one_row_down = input.caret(cx);
    assert!(one_row_down > 0, "down leaves the first row");
    input.press(cx, "down");
    let two_rows_down = input.caret(cx);
    assert_eq!(
        two_rows_down,
        one_row_down * 2,
        "every row holds the same columns"
    );
    input.press(cx, "up");
    assert_eq!(input.caret(cx), one_row_down);
    input.press(cx, "up");
    assert_eq!(input.caret(cx), 0);
}

#[gpui::test]
fn content_size_counts_wrapped_rows(cx: &mut TestAppContext) {
    let input = mount(
        cx,
        Spec {
            text: "",
            width: 120.0,
            height: 80.0,
        },
    );
    let line = input.line_height(cx) as f64;
    input.type_text(cx, "a");
    let one_row = input.content_heights(cx);
    assert_eq!(one_row.last().copied(), Some(line));
    input.type_text(cx, &WRAPPED[1..]);
    let heights = input.content_heights(cx);
    let wrapped_height = *heights.last().expect("the content grew");
    assert!(
        wrapped_height >= line * 3.0,
        "60 characters wrap into several rows, got {wrapped_height} for lines of {line}"
    );
    input.press(cx, "backspace");
    input.select(0..WRAPPED.len() - 1, cx);
    input.press(cx, "backspace");
    let heights = input.content_heights(cx);
    assert_eq!(
        heights.last().copied(),
        Some(line),
        "deleting the text shrinks it"
    );
}

#[gpui::test]
fn ime_bounds_follow_the_requested_range(cx: &mut TestAppContext) {
    let input = wrapped(cx);
    let element = input.element_bounds(cx);
    let first_row = input.bounds_for_range(cx, 2..2);
    let later_in_row = input.bounds_for_range(cx, 4..4);
    let second_row = input.bounds_for_range(cx, 20..20);
    assert_ne!(first_row, element, "the candidate window sits at the caret");
    assert!(first_row.size.width < element.size.width);
    assert!(later_in_row.origin.x > first_row.origin.x);
    assert!(second_row.origin.y > first_row.origin.y);
}

#[gpui::test]
fn dragging_beyond_the_view_keeps_extending_the_selection(cx: &mut TestAppContext) {
    let input = wrapped(cx);
    let (x, y) = input.row_point(cx, 1.0, 0);
    input.mouse_down(cx, x, y, 1);
    let (x, y) = input.row_point(cx, 40.0, 1);
    input.mouse_drag_to(cx, x, y);
    let inside = input.selection(cx).0;
    assert!(inside.end > 0 && inside.end < WRAPPED.len());
    input.mouse_drag_to(cx, 400.0, 900.0);
    assert_eq!(
        input.selection(cx).0.end,
        WRAPPED.len(),
        "past the bottom selects to the end"
    );
    input.mouse_drag_to(cx, -400.0, -900.0);
    assert_eq!(
        input.selection(cx).0.start,
        0,
        "past the top selects to the start"
    );
    input.mouse_up(cx, -400.0, -900.0);
    input.mouse_hover(cx, 40.0, 40.0);
    assert_eq!(
        input.selection(cx).0.start,
        0,
        "a released button no longer selects"
    );
}

#[gpui::test]
fn double_click_selects_a_word_and_triple_click_a_paragraph(cx: &mut TestAppContext) {
    let input = mount(
        cx,
        Spec {
            text: "first line\nsecond words here",
            width: 200.0,
            height: 80.0,
        },
    );
    let (x, y) = input.row_point(cx, 1.0, 1);
    input.mouse_down(cx, x, y, 1);
    input.mouse_down(cx, x, y, 2);
    assert_eq!(input.selected_text(cx), "second");
    input.mouse_down(cx, x, y, 3);
    assert_eq!(input.selected_text(cx), "second words here");
}

#[gpui::test]
fn word_navigation_and_deletion_use_the_platform_modifier(cx: &mut TestAppContext) {
    let input = mount(
        cx,
        Spec {
            text: "alpha beta gamma",
            width: 200.0,
            height: 80.0,
        },
    );
    let modifier = word_modifier();
    input.press(cx, &format!("{modifier}-left"));
    assert_eq!(input.caret(cx), 11);
    input.press(cx, &format!("{modifier}-left"));
    assert_eq!(input.caret(cx), 6);
    input.press(cx, &format!("{modifier}-right"));
    assert_eq!(input.caret(cx), 10);
    input.press(cx, &format!("{modifier}-backspace"));
    assert_eq!(input.text(cx), "alpha  gamma");
    input.press(cx, &format!("{modifier}-delete"));
    assert_eq!(input.text(cx), "alpha ");
}

#[gpui::test]
fn shift_extends_from_a_fixed_anchor_in_either_direction(cx: &mut TestAppContext) {
    let input = mount(
        cx,
        Spec {
            text: "abcdef",
            width: 200.0,
            height: 80.0,
        },
    );
    input.select(3..3, cx);
    input.press(cx, "shift-right");
    input.press(cx, "shift-right");
    assert_eq!(input.selection(cx), (3..5, false));
    for _ in 0..3 {
        input.press(cx, "shift-left");
    }
    assert_eq!(input.selection(cx), (2..3, true));
    input.press(cx, "shift-left");
    assert_eq!(input.selection(cx), (1..3, true));
    input.press(cx, "shift-right");
    input.press(cx, "shift-right");
    input.press(cx, "shift-right");
    assert_eq!(input.selection(cx), (3..4, false));
}

#[gpui::test]
fn arrows_move_over_whole_graphemes(cx: &mut TestAppContext) {
    let input = mount(
        cx,
        Spec {
            text: "a👨‍👩‍👧e\u{301}b",
            width: 200.0,
            height: 80.0,
        },
    );
    input.select(0..0, cx);
    let mut stops = vec![];
    for _ in 0..4 {
        input.press(cx, "right");
        stops.push(input.caret(cx));
    }
    assert_eq!(stops, vec![1, 9, 11, 12], "stops in UTF-16 units");
    input.press(cx, "shift-left");
    assert_eq!(input.selected_text(cx), "b");
    input.press(cx, "left");
    input.press(cx, "backspace");
    assert_eq!(input.text(cx), "a👨‍👩‍👧b");
}

#[gpui::test]
fn enter_and_shift_enter_insert_a_newline_in_a_multiline_input(cx: &mut TestAppContext) {
    let input = mount(
        cx,
        Spec {
            text: "ab",
            width: 200.0,
            height: 80.0,
        },
    );
    input.press(cx, "enter");
    input.type_text(cx, "c");
    input.press(cx, "shift-enter");
    assert_eq!(input.text(cx), "ab\nc\n");
}

#[gpui::test]
fn line_and_document_navigation(cx: &mut TestAppContext) {
    let input = mount(
        cx,
        Spec {
            text: "one two\nthree four five",
            width: 200.0,
            height: 80.0,
        },
    );
    let (line_start, line_end, doc_start, doc_end) = if MAC {
        ("cmd-left", "cmd-right", "cmd-up", "cmd-down")
    } else {
        ("home", "end", "ctrl-home", "ctrl-end")
    };
    input.select(12..12, cx);
    input.press(cx, line_start);
    assert_eq!(input.caret(cx), 8);
    input.press(cx, line_end);
    assert_eq!(input.caret(cx), 23);
    input.press(cx, doc_start);
    assert_eq!(input.caret(cx), 0);
    input.press(cx, doc_end);
    assert_eq!(input.caret(cx), 23);
    input.press(cx, &format!("shift-{doc_start}"));
    assert_eq!(input.selection(cx), (0..23, true));
}

#[cfg(target_os = "macos")]
#[gpui::test]
fn command_backspace_deletes_to_the_start_of_the_visual_row(cx: &mut TestAppContext) {
    let input = wrapped(cx);
    input.select(0..0, cx);
    input.press(cx, "down");
    let row_start = input.caret(cx);
    input.select(row_start + 3..row_start + 3, cx);
    input.press(cx, "cmd-backspace");
    assert_eq!(input.text(cx).len(), WRAPPED.len() - 3);
    assert_eq!(input.caret(cx), row_start);
}

#[gpui::test]
fn shift_with_the_word_key_keeps_the_end_that_stays_put(cx: &mut TestAppContext) {
    let input = mount(
        cx,
        Spec {
            text: "alpha beta gamma",
            width: 200.0,
            height: 80.0,
        },
    );
    let modifier = word_modifier();
    input.select(6..6, cx);
    input.press(cx, &format!("shift-{modifier}-left"));
    assert_eq!(input.selection(cx), (0..6, true));
    input.press(cx, &format!("shift-{modifier}-right"));
    assert_eq!(input.selection(cx), (5..6, true));
    input.press(cx, &format!("shift-{modifier}-right"));
    assert_eq!(input.selection(cx), (6..10, false));
}

#[gpui::test]
fn composition_underlines_its_text_and_places_the_candidate_window_at_it(cx: &mut TestAppContext) {
    let input = mount(
        cx,
        Spec {
            text: "ab",
            width: 200.0,
            height: 80.0,
        },
    );
    input.compose(cx, "ni");
    assert_eq!(input.marked_range(cx), Some(2..4));
    assert_eq!(input.text(cx), "abni");
    let candidate = input.bounds_for_range(cx, 2..4);
    let before = input.bounds_for_range(cx, 0..2);
    assert_eq!(candidate.origin.y, before.origin.y);
    assert!(candidate.origin.x > before.origin.x);
    assert!(candidate.size.width > px(1.0));
    input.type_text(cx, "你");
    assert_eq!(input.marked_range(cx), None);
    assert_eq!(input.text(cx), "ab你");
}

#[gpui::test]
fn end_keeps_the_caret_on_the_row_it_was_pressed_on(cx: &mut TestAppContext) {
    let input = wrapped(cx);
    input.select(0..0, cx);
    input.press(cx, if MAC { "cmd-right" } else { "end" });
    let row_end = input.caret(cx);
    assert!(row_end > 0 && row_end < WRAPPED.len());
    let first_row = input.bounds_for_range(cx, 0..0);
    let at_end = input.bounds_for_range(cx, row_end..row_end);
    assert_eq!(
        at_end.origin.y, first_row.origin.y,
        "the end of a wrapped row is drawn on that row, not at the start of the next"
    );
    input.press(cx, "right");
    let next_row = input.bounds_for_range(cx, row_end + 1..row_end + 1);
    assert!(next_row.origin.y > first_row.origin.y);
}

#[gpui::test]
fn deleting_the_last_wrapped_row_shrinks_the_content(cx: &mut TestAppContext) {
    let input = wrapped(cx);
    let line = input.line_height(cx) as f64;
    input.content_heights(cx);
    input.select(0..0, cx);
    input.press(cx, "down");
    input.press(cx, "down");
    input.press(cx, "shift-down");
    input.press(cx, "shift-down");
    input.press(cx, "shift-down");
    input.press(cx, "backspace");
    let heights = input.content_heights(cx);
    let after = *heights.last().expect("the content shrank");
    assert!(after >= line && after < line * 4.0, "got {after}");
}

#[gpui::test]
fn an_input_that_grows_to_fit_its_text_shows_the_first_row_again(cx: &mut TestAppContext) {
    let input = mount(
        cx,
        Spec {
            text: "one",
            width: 200.0,
            height: 20.0,
        },
    );
    let line = input.line_height(cx);
    input.press(cx, "enter");
    assert!(
        input.scroll_y(cx) > 0.0,
        "while the box is one row tall the new row is scrolled into view"
    );
    input.resize(cx, line * 2.0);
    assert_eq!(
        input.scroll_y(cx),
        0.0,
        "once the box fits both rows nothing is scrolled out of sight"
    );
}

#[gpui::test]
fn multiline_input_without_line_height_keeps_caret_and_row_height_across_empty_lines(
    cx: &mut TestAppContext,
) {
    let input = mount_with(
        cx,
        Spec {
            text: "",
            width: 240.0,
            height: 120.0,
        },
        "",
        15.0,
        0.0,
    );
    let empty_caret = input.caret_rect(cx);
    let empty_content = input.content_height(cx);
    let empty_bounds = input.bounds_for_range(cx, 0..0);

    input.type_text(cx, "a");
    let one_row = input.content_height(cx);
    assert!(one_row > 1.0, "expected natural line height, got {one_row}");
    assert_eq!(input.caret_rect(cx).h, one_row);
    assert_eq!(empty_caret.h, one_row, "empty input caret collapsed");
    assert_eq!(
        empty_content, one_row,
        "empty input content_height collapsed"
    );
    assert_eq!(f32::from(empty_bounds.size.height), one_row);

    input.press(cx, "enter");
    assert_eq!(input.text(cx), "a\n");
    assert_eq!(input.caret_rect(cx).h, one_row);
    assert_eq!(input.caret_rect(cx).y, one_row);
    assert_eq!(input.content_height(cx), one_row * 2.0);

    input.press(cx, "enter");
    assert_eq!(input.text(cx), "a\n\n");
    assert_eq!(input.caret_rect(cx).h, one_row);
    assert_eq!(input.caret_rect(cx).y, one_row * 2.0);
    assert_eq!(input.content_height(cx), one_row * 3.0);

    input.type_text(cx, "t");
    assert_eq!(input.text(cx), "a\n\nt");
    assert_eq!(input.caret_rect(cx).h, one_row);
    assert_eq!(input.caret_rect(cx).y, one_row * 2.0);
    assert_eq!(input.content_height(cx), one_row * 3.0);
}

impl Input {
    fn write(
        &self,
        cx: &mut TestAppContext,
        most_recent_event_count: i32,
        value: Option<&str>,
        selection: Option<Range<usize>>,
    ) {
        let tree = cx.read_entity(&self.store, |store, _| store.tree.clone());
        cx.update_window(self.window, |_, window, app| {
            set_text_and_selection_by_tag(
                &tree,
                1,
                most_recent_event_count,
                value,
                selection,
                window,
                app,
            );
        })
        .unwrap();
        draw(cx, self.window);
    }

    /// React committing the input again with these props.
    fn commit(&self, cx: &mut TestAppContext, props: serde_json::Value) {
        let mut update = op(MountKind::Update);
        update.tag = 1;
        update.component = "TextInput".into();
        update.frame = cx.read_entity(&self.store, |store, _| store.tree.borrow().nodes[&1].frame);
        update.extension_props_json = props.to_string();
        apply(cx, &self.store, vec![update]);
        draw(cx, self.window);
    }

    fn event_count(&self, cx: &mut TestAppContext) -> i32 {
        cx.read_entity(&self.store, |store, _| {
            store.tree.borrow().nodes[&1].input().event_count
        })
    }
}

fn empty(cx: &mut TestAppContext) -> Input {
    mount(
        cx,
        Spec {
            text: "",
            width: 400.0,
            height: 80.0,
        },
    )
}

#[gpui::test]
fn a_written_selection_moves_the_caret_once(cx: &mut TestAppContext) {
    let input = empty(cx);
    input.type_text(cx, "hello ");
    let count = input.event_count(cx);
    input.write(cx, count, None, Some(2..2));
    input.type_text(cx, "X");
    // What React commits after a keystroke while it still holds that selection.
    let count = input.event_count(cx);
    input.commit(
        cx,
        serde_json::json!({
            "text": "heXllo ", "multiline": true, "eventCount": count,
            "selectionSet": true, "selectionStart": 2, "selectionEnd": 2,
        }),
    );
    input.type_text(cx, "Y");

    assert_eq!(input.text(cx), "heXYllo ");
}

#[gpui::test]
fn a_written_value_replaces_text_that_was_typed_and_composed(cx: &mut TestAppContext) {
    let input = empty(cx);
    input.type_text(cx, "check @f");
    input.compose(cx, "e");
    assert!(input.marked_range(cx).is_some());

    let count = input.event_count(cx);
    input.write(cx, count, Some("check @src/app.ts "), Some(18..18));
    assert_eq!(input.marked_range(cx), None);
    input.type_text(cx, "now");

    assert_eq!(input.text(cx), "check @src/app.ts now");
}

#[gpui::test]
fn a_write_older_than_the_last_native_edit_is_dropped(cx: &mut TestAppContext) {
    let input = empty(cx);
    input.type_text(cx, "a");
    let seen = input.event_count(cx);
    input.type_text(cx, "b");

    input.write(cx, seen, Some("stale"), Some(0..0));
    input.write(cx, -1, Some("unset"), Some(0..0));

    assert_eq!(input.text(cx), "ab");
    assert_eq!(input.caret(cx), 2);
}

#[gpui::test]
fn written_offsets_are_utf16_and_stay_between_characters(cx: &mut TestAppContext) {
    let input = empty(cx);
    input.type_text(cx, "a😀b");
    let count = input.event_count(cx);

    // Between the two halves of the surrogate pair.
    input.write(cx, count, None, Some(2..2));
    assert_eq!(input.caret(cx), 1);
    input.write(cx, count, None, Some(1..3));
    assert_eq!(input.selected_text(cx), "😀");
    input.write(cx, count, None, Some(99..99));
    assert_eq!(input.caret(cx), 4);
}

#[gpui::test]
fn a_written_value_keeps_the_caret_as_far_from_the_end(cx: &mut TestAppContext) {
    let input = empty(cx);
    input.type_text(cx, "abc");
    let count = input.event_count(cx);

    input.write(cx, count, Some("replaced"), None);
    assert_eq!(input.caret(cx), 8);
    input.write(cx, count, None, Some(6..6));
    input.write(cx, count, Some("is 😀ed"), None);
    assert_eq!(input.caret(cx), 5);
}

#[gpui::test]
fn a_commit_applies_a_text_only_when_it_changes(cx: &mut TestAppContext) {
    let input = empty(cx);
    input.type_text(cx, "a");
    let count = input.event_count(cx);
    let props =
        |text: &str| serde_json::json!({"text": text, "multiline": true, "eventCount": count});
    input.commit(cx, props("a"));
    input.write(cx, count, Some("written"), None);

    // The same `text` again, as after a style change.
    input.commit(cx, props("a"));
    assert_eq!(input.text(cx), "written");

    input.commit(cx, props("next"));
    assert_eq!(input.text(cx), "next");
    assert_eq!(input.caret(cx), 4);
}

fn next_frame(cx: &mut TestAppContext, window: AnyWindowHandle) {
    cx.update_window(window, |_, window, app| {
        window.simulate_next_frame(app);
    })
    .unwrap();
}

fn make_text_input(tag: i32, text: &str) -> rn_gpui_sys::ffi::MountOp {
    let mut input = create(tag, "TextInput");
    input.frame = rn_gpui_sys::ffi::RectF {
        x: 0.0,
        y: 0.0,
        w: 200.0,
        h: 32.0,
    };
    input.extension_props_json = serde_json::json!({
        "text": text,
        "multiline": false,
        "eventCount": 0,
    })
    .to_string();
    input.has_paragraph = true;
    input.paragraph = paragraph(text, "monospace", 14.0, 20.0);
    input
}

#[gpui::test]
fn autofocus_before_first_render_fires_focus_event_and_shows_caret(cx: &mut TestAppContext) {
    cx.update(crate::text::install_measure_handler);
    let (store, _root) = store_with_root(cx);
    let window = cx.read_entity(&store, |store, _| store.window);
    activate(cx, window);

    let (tree, focus_registry) = cx.read_entity(&store, |store, _| {
        (store.tree.clone(), store.focus_registry.downgrade())
    });
    let store_clone = store.clone();
    cx.update_window(window, |_, window, app| {
        store_clone.update(app, |store, cx| {
            store.apply_batch(
                rn_gpui_sys::ffi::MountBatch {
                    surface_id: 1,
                    ops: vec![make_text_input(1, ""), insert(1, -1)],
                    ..Default::default()
                },
                cx,
            );
        });
        crate::node_view::apply_text_input_focus_command_by_tag(
            &tree,
            &focus_registry,
            1,
            true,
            window,
            app,
        );
        let t = tree.borrow();
        assert!(t.nodes[&1].focus_handle.is_none());
        assert_eq!(t.nodes[&1].pending_text_input_focus, Some(true));
    })
    .unwrap();

    draw(cx, window);
    draw(cx, window);

    let (focused, caret_visible, events) = cx.read_entity(&store, |store, _| {
        let tree = store.tree.borrow();
        let node = &tree.nodes[&1];
        (
            node.focused.get(),
            node.input().caret_visible,
            store.host.take_dispatched_events(),
        )
    });
    assert_eq!(
        crate::store::test_support::focused_tag(cx, &store, window),
        Some(1)
    );
    assert!(focused, "node.focused should be true after autoFocus");
    assert!(
        caret_visible,
        "caret_visible should be true after autoFocus"
    );
    assert!(
        events
            .iter()
            .any(|(tag, name, _)| *tag == 1 && name == "topFocus"),
        "expected topFocus event for tag 1, got {events:?}"
    );
}

#[gpui::test]
fn modal_autofocus_input_keeps_focus_over_backdrop_and_restores_pre_modal_focus(
    cx: &mut TestAppContext,
) {
    cx.update(crate::text::install_measure_handler);
    let (store, _root) = store_with_root(cx);
    let window = cx.read_entity(&store, |store, _| store.window);
    activate(cx, window);

    let mut trigger = create(1, "View");
    trigger.view.focusable = true;
    apply(cx, &store, vec![trigger, insert(1, -1)]);
    draw(cx, window);
    focus_node(cx, &store, window, 1);

    let mut modal = create(10, "View");
    modal.view.accessibility_modal = true;
    let mut backdrop = create(11, "View");
    backdrop.view.focusable = true;
    backdrop.view.accessible = true;
    backdrop.view.accessibility_responds_to_interaction = true;
    let mut input = make_text_input(12, "");
    input.view.accessible = true;
    input.view.accessibility_responds_to_interaction = true;

    let (tree, focus_registry) = cx.read_entity(&store, |store, _| {
        (store.tree.clone(), store.focus_registry.downgrade())
    });
    let store_clone = store.clone();
    cx.update_window(window, |_, window, app| {
        store_clone.update(app, |store, cx| {
            store.apply_batch(
                rn_gpui_sys::ffi::MountBatch {
                    surface_id: 1,
                    ops: vec![
                        modal,
                        backdrop,
                        input,
                        insert(10, -1),
                        insert(11, 10),
                        insert(12, 10),
                    ],
                    ..Default::default()
                },
                cx,
            );
        });
        crate::node_view::apply_text_input_focus_command_by_tag(
            &tree,
            &focus_registry,
            12,
            true,
            window,
            app,
        );
        // Simulate real-platform next-frame callback firing before Frame 1 draws.
        window.simulate_next_frame(app);
    })
    .unwrap();

    for _ in 0..3 {
        next_frame(cx, window);
        draw(cx, window);
    }

    let (focused, caret_visible, events, boundary) = cx.read_entity(&store, |store, _| {
        let tree = store.tree.borrow();
        let node = &tree.nodes[&12];
        (
            node.focused.get(),
            node.input().caret_visible,
            store.host.take_dispatched_events(),
            tree.boundaries[&12].clone(),
        )
    });
    assert_eq!(
        crate::store::test_support::focused_tag(cx, &store, window),
        Some(12),
        "modal backdrop must not steal focus from autoFocus TextInput"
    );
    assert!(focused, "modal TextInput node.focused should be true");
    assert!(
        caret_visible,
        "modal TextInput caret_visible should be true"
    );
    assert!(
        events
            .iter()
            .any(|(tag, name, _)| *tag == 12 && name == "topFocus"),
        "expected topFocus event for tag 12, got {events:?}"
    );

    cx.update_window(window, |_, window, app| {
        boundary.update(app, |node, cx| {
            node.replace_text_in_range(None, "hello", window, cx);
        });
    })
    .unwrap();
    draw(cx, window);
    let text = cx.read_entity(&store, |store, _| {
        store.tree.borrow().nodes[&12].input().text.clone()
    });
    assert_eq!(text, "hello");

    let mut remove_12 = op(MountKind::Remove);
    remove_12.tag = 12;
    remove_12.parent_tag = 10;
    let mut delete_12 = op(MountKind::Delete);
    delete_12.tag = 12;
    let mut remove_11 = op(MountKind::Remove);
    remove_11.tag = 11;
    remove_11.parent_tag = 10;
    let mut delete_11 = op(MountKind::Delete);
    delete_11.tag = 11;
    let mut remove_10 = op(MountKind::Remove);
    remove_10.tag = 10;
    remove_10.parent_tag = -1;
    let mut delete_10 = op(MountKind::Delete);
    delete_10.tag = 10;
    apply(
        cx,
        &store,
        vec![
            remove_12, delete_12, remove_11, delete_11, remove_10, delete_10,
        ],
    );
    next_frame(cx, window);
    draw(cx, window);

    assert_eq!(
        crate::store::test_support::focused_tag(cx, &store, window),
        Some(1),
        "closing modal should restore focus to pre-modal trigger"
    );
}

#[gpui::test]
fn blur_before_deferred_focus_cancels_autofocus(cx: &mut TestAppContext) {
    cx.update(crate::text::install_measure_handler);
    let (store, _root) = store_with_root(cx);
    let window = cx.read_entity(&store, |store, _| store.window);
    activate(cx, window);

    let (tree, focus_registry) = cx.read_entity(&store, |store, _| {
        (store.tree.clone(), store.focus_registry.downgrade())
    });
    let store_clone = store.clone();
    cx.update_window(window, |_, window, app| {
        store_clone.update(app, |store, cx| {
            store.apply_batch(
                rn_gpui_sys::ffi::MountBatch {
                    surface_id: 1,
                    ops: vec![
                        make_text_input(1, ""),
                        make_text_input(2, ""),
                        insert(1, -1),
                        insert(2, -1),
                    ],
                    ..Default::default()
                },
                cx,
            );
        });
        // Cancel before the first render creates a focus handle.
        crate::node_view::apply_text_input_focus_command_by_tag(
            &tree,
            &focus_registry,
            1,
            true,
            window,
            app,
        );
        crate::node_view::apply_text_input_focus_command_by_tag(
            &tree,
            &focus_registry,
            1,
            false,
            window,
            app,
        );
        // Cancel after the first render creates a focus handle, before flush_effects runs.
        crate::node_view::apply_text_input_focus_command_by_tag(
            &tree,
            &focus_registry,
            2,
            true,
            window,
            app,
        );
        window.draw(app).clear(app);
        crate::node_view::apply_text_input_focus_command_by_tag(
            &tree,
            &focus_registry,
            2,
            false,
            window,
            app,
        );
    })
    .unwrap();
    draw(cx, window);

    let (focused_1, caret_1, focused_2, caret_2, events) = cx.read_entity(&store, |store, _| {
        let tree = store.tree.borrow();
        let n1 = &tree.nodes[&1];
        let n2 = &tree.nodes[&2];
        (
            n1.focused.get(),
            n1.input().caret_visible,
            n2.focused.get(),
            n2.input().caret_visible,
            store.host.take_dispatched_events(),
        )
    });
    assert_eq!(
        crate::store::test_support::focused_tag(cx, &store, window),
        None
    );
    assert!(!focused_1 && !caret_1, "tag 1 focus should be cancelled");
    assert!(!focused_2 && !caret_2, "tag 2 focus should be cancelled");
    assert!(
        !events.iter().any(|(_, name, _)| name == "topFocus"),
        "cancelled focus must not emit topFocus, got {events:?}"
    );
}

#[gpui::test]
fn modal_sync_skips_restore_when_focus_is_already_in_modal(cx: &mut TestAppContext) {
    cx.update(crate::text::install_measure_handler);
    let (store, _root) = store_with_root(cx);
    let window = cx.read_entity(&store, |store, _| store.window);
    activate(cx, window);

    let mut modal = create(10, "View");
    modal.view.accessibility_modal = true;
    let mut backdrop = create(11, "View");
    backdrop.view.focusable = true;
    backdrop.view.accessible = true;
    backdrop.view.accessibility_responds_to_interaction = true;
    let mut input = make_text_input(12, "");
    input.view.accessible = true;
    input.view.accessibility_responds_to_interaction = true;

    apply(
        cx,
        &store,
        vec![
            modal,
            backdrop,
            input,
            insert(10, -1),
            insert(11, 10),
            insert(12, 10),
        ],
    );
    // Draw before sync_modal_focus so handles exist, then focus inside the modal.
    draw(cx, window);
    focus_node(cx, &store, window, 12);

    next_frame(cx, window);
    draw(cx, window);
    assert_eq!(
        crate::store::test_support::focused_tag(cx, &store, window),
        Some(12),
        "sync_modal_focus must not steal focus already inside the modal"
    );

    // Move focus to the backdrop, then close the modal flag while keeping both nodes mounted.
    focus_node(cx, &store, window, 11);
    let mut close = op(MountKind::Update);
    close.tag = 10;
    close.component = "View";
    close.view.accessibility_modal = false;
    close.view.opacity = 1.0;
    apply(cx, &store, vec![close]);
    next_frame(cx, window);
    draw(cx, window);

    assert_eq!(
        crate::store::test_support::focused_tag(cx, &store, window),
        Some(11),
        "closing modal must not restore focus to the modal's own descendant"
    );
}

fn encode_test_image(width: u32, height: u32, format: image::ImageFormat) -> Vec<u8> {
    let img = image::RgbaImage::from_fn(width, height, |x, y| {
        image::Rgba([
            (x * 40) as u8,
            (y * 60) as u8,
            200,
            if format == image::ImageFormat::Jpeg {
                255
            } else {
                180
            },
        ])
    });
    let dyn_img = if format == image::ImageFormat::Jpeg {
        image::DynamicImage::ImageRgb8(image::DynamicImage::ImageRgba8(img).to_rgb8())
    } else {
        image::DynamicImage::ImageRgba8(img)
    };
    let mut bytes = Vec::new();
    dyn_img
        .write_to(&mut std::io::Cursor::new(&mut bytes), format)
        .expect("encode test image");
    bytes
}

fn clipboard_image_item(bytes: Vec<u8>, format: gpui::ImageFormat) -> gpui::ClipboardItem {
    let id = gpui::hash(&bytes);
    gpui::ClipboardItem::new_image(&gpui::Image { format, bytes, id })
}

fn file_uri_to_path(uri: &str) -> std::path::PathBuf {
    let stripped = uri
        .strip_prefix("file://")
        .expect("pasted URI must use file:// scheme");
    #[cfg(target_os = "windows")]
    let stripped = stripped.strip_prefix('/').unwrap_or(stripped);
    std::path::PathBuf::from(stripped)
}

#[gpui::test]
fn cmd_or_ctrl_v_pastes_text_even_without_app_menu(cx: &mut TestAppContext) {
    let input = mount(
        cx,
        Spec {
            text: "hi ",
            width: 240.0,
            height: 80.0,
        },
    );
    cx.write_to_clipboard(gpui::ClipboardItem::new_string("world".to_string()));
    input.press(cx, "secondary-v");
    assert_eq!(input.text(cx), "hi world");
    let events = input.take_events(cx);
    assert!(
        events
            .iter()
            .any(|(name, payload)| name == "topChange" && payload["text"] == "hi world"),
        "expected topChange with pasted text, got {events:?}"
    );
}

#[gpui::test]
fn cmd_or_ctrl_v_with_image_clipboard_emits_top_paste_file(cx: &mut TestAppContext) {
    let input = mount(
        cx,
        Spec {
            text: "hello",
            width: 240.0,
            height: 80.0,
        },
    );
    let png = encode_test_image(4, 3, image::ImageFormat::Png);
    cx.write_to_clipboard(clipboard_image_item(png.clone(), gpui::ImageFormat::Png));
    input.press(cx, "secondary-v");

    assert_eq!(input.text(cx), "hello");
    let events = input.take_events(cx);
    assert!(
        !events.iter().any(|(name, _)| name == "topChange"),
        "image paste must not emit topChange, got {events:?}"
    );
    let (_, payload) = events
        .iter()
        .find(|(name, _)| name == "topPaste")
        .expect("expected topPaste event for clipboard image");
    let files = payload["files"]
        .as_array()
        .expect("topPaste payload must include files array");
    assert_eq!(files.len(), 1);
    let file = &files[0];
    assert_eq!(file["type"], "image/png");
    assert_eq!(file["fileSize"], png.len());
    assert_eq!(file["width"], 4);
    assert_eq!(file["height"], 3);
    let uri = file["uri"].as_str().expect("file uri must be string");
    let path = file_uri_to_path(uri);
    let disk_bytes = std::fs::read(&path).expect("pasted file must exist on disk");
    assert_eq!(disk_bytes, png);
    let _ = std::fs::remove_file(path);
}

#[gpui::test]
fn paste_clipboard_with_tiff_image_transcodes_to_png(cx: &mut TestAppContext) {
    let input = mount(
        cx,
        Spec {
            text: "",
            width: 240.0,
            height: 80.0,
        },
    );
    let tiff = encode_test_image(5, 2, image::ImageFormat::Tiff);
    cx.write_to_clipboard(clipboard_image_item(tiff, gpui::ImageFormat::Tiff));
    input.press(cx, "secondary-v");

    let events = input.take_events(cx);
    let (_, payload) = events
        .iter()
        .find(|(name, _)| name == "topPaste")
        .expect("expected topPaste event for TIFF clipboard image");
    let file = &payload["files"][0];
    assert_eq!(file["type"], "image/png");
    assert_eq!(file["width"], 5);
    assert_eq!(file["height"], 2);
    let path = file_uri_to_path(file["uri"].as_str().unwrap());
    let disk_bytes = std::fs::read(&path).expect("transcoded PNG must exist on disk");
    assert_eq!(
        image::guess_format(&disk_bytes).expect("valid PNG bytes"),
        image::ImageFormat::Png
    );
    let _ = std::fs::remove_file(path);
}

#[gpui::test]
fn paste_clipboard_prefers_non_empty_text_over_image_and_falls_back_when_text_is_empty(
    cx: &mut TestAppContext,
) {
    let input = mount(
        cx,
        Spec {
            text: "",
            width: 240.0,
            height: 80.0,
        },
    );
    let png = encode_test_image(2, 2, image::ImageFormat::Png);
    let image_entry = gpui::ClipboardEntry::Image(gpui::Image {
        format: gpui::ImageFormat::Png,
        id: gpui::hash(&png),
        bytes: png.clone(),
    });

    // Non-empty text + image: paste text.
    cx.write_to_clipboard(gpui::ClipboardItem {
        entries: vec![
            gpui::ClipboardEntry::String(gpui::ClipboardString::new("caption".to_string())),
            image_entry.clone(),
        ],
    });
    input.press(cx, "secondary-v");
    assert_eq!(input.text(cx), "caption");
    let events = input.take_events(cx);
    assert!(!events.iter().any(|(name, _)| name == "topPaste"));

    // Empty text + image: paste image.
    cx.write_to_clipboard(gpui::ClipboardItem {
        entries: vec![
            gpui::ClipboardEntry::String(gpui::ClipboardString::new(String::new())),
            image_entry,
        ],
    });
    input.press(cx, "secondary-v");
    assert_eq!(input.text(cx), "caption");
    let events = input.take_events(cx);
    let (_, payload) = events
        .iter()
        .find(|(name, _)| name == "topPaste")
        .expect("empty text entry must fall back to pasting clipboard image");
    let path = file_uri_to_path(payload["files"][0]["uri"].as_str().unwrap());
    let _ = std::fs::remove_file(path);
}

#[gpui::test]
fn show_text_menu_enables_paste_for_image_only_clipboard(cx: &mut TestAppContext) {
    let input = mount(
        cx,
        Spec {
            text: "",
            width: 240.0,
            height: 80.0,
        },
    );
    let fake = std::rc::Rc::new(crate::desktop::context_menu::FakeContextMenu::new());
    cx.update(|app| {
        app.set_global(crate::desktop::context_menu::FakeContextMenuGlobal(
            fake.clone(),
        ));
        app.set_global(crate::desktop::context_menu::ContextMenuPresenterGlobal(
            fake.clone(),
        ));
    });

    // Empty clipboard -> Paste disabled.
    cx.write_to_clipboard(gpui::ClipboardItem { entries: vec![] });
    cx.update_window(input.window, |_, window, app| {
        assert!(super::input::show_text_menu(
            1,
            point(px(10.0), px(10.0)),
            window,
            app
        ));
    })
    .unwrap();
    let empty_model = cx.update(|app| crate::desktop::context_menu::fake_model(app).unwrap());
    let paste_disabled = empty_model["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["id"] == "paste")
        .unwrap()["enabled"]
        .as_bool()
        .unwrap();
    assert!(!paste_disabled, "Paste must be disabled on empty clipboard");

    // Image-only clipboard -> Paste enabled.
    let png = encode_test_image(2, 2, image::ImageFormat::Png);
    cx.write_to_clipboard(clipboard_image_item(png, gpui::ImageFormat::Png));
    cx.update_window(input.window, |_, window, app| {
        assert!(super::input::show_text_menu(
            1,
            point(px(10.0), px(10.0)),
            window,
            app
        ));
    })
    .unwrap();
    let image_model = cx.update(|app| crate::desktop::context_menu::fake_model(app).unwrap());
    let paste_enabled = image_model["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["id"] == "paste")
        .unwrap()["enabled"]
        .as_bool()
        .unwrap();
    assert!(
        paste_enabled,
        "Paste must be enabled when clipboard contains an image"
    );
}

#[gpui::test]
fn cmd_or_ctrl_v_with_app_menu_pastes_text_and_image_once(cx: &mut TestAppContext) {
    cx.update(|app| crate::desktop::app_menu::install(app, "Tester", false));
    let input = mount(
        cx,
        Spec {
            text: "a",
            width: 240.0,
            height: 80.0,
        },
    );

    // Text paste through app_menu must insert once (no double paste).
    cx.write_to_clipboard(gpui::ClipboardItem::new_string("bc".to_string()));
    input.press(cx, "secondary-v");
    cx.run_until_parked();
    assert_eq!(input.text(cx), "abc");
    let text_events = input.take_events(cx);
    assert_eq!(
        text_events
            .iter()
            .filter(|(name, _)| name == "topChange")
            .count(),
        1,
        "text paste with app_menu must emit exactly one topChange, got {text_events:?}"
    );

    // Image paste through app_menu must emit exactly one topPaste.
    let png = encode_test_image(3, 3, image::ImageFormat::Png);
    cx.write_to_clipboard(clipboard_image_item(png, gpui::ImageFormat::Png));
    input.press(cx, "secondary-v");
    cx.run_until_parked();
    assert_eq!(input.text(cx), "abc");
    let img_events = input.take_events(cx);
    let paste_events: Vec<_> = img_events
        .iter()
        .filter(|(name, _)| name == "topPaste")
        .collect();
    assert_eq!(
        paste_events.len(),
        1,
        "image paste with app_menu must emit exactly one topPaste, got {img_events:?}"
    );
    let path = file_uri_to_path(paste_events[0].1["files"][0]["uri"].as_str().unwrap());
    let _ = std::fs::remove_file(path);
}

#[gpui::test]
fn read_only_text_input_ignores_text_and_image_paste(cx: &mut TestAppContext) {
    let input = mount(
        cx,
        Spec {
            text: "locked",
            width: 240.0,
            height: 80.0,
        },
    );
    let mut update = op(MountKind::Update);
    update.tag = 1;
    update.component = "TextInput";
    update.extension_props_json = serde_json::json!({
        "text": "locked",
        "multiline": true,
        "editable": false,
        "eventCount": 0,
    })
    .to_string();
    apply(cx, &input.store, vec![update]);
    input.take_events(cx);

    cx.write_to_clipboard(gpui::ClipboardItem::new_string("nope".to_string()));
    input.press(cx, "secondary-v");
    assert_eq!(input.text(cx), "locked");
    let text_events = input.take_events(cx);
    assert!(
        !text_events
            .iter()
            .any(|(name, _)| name == "topChange" || name == "topPaste"),
        "non-editable TextInput must not emit topChange or topPaste, got {text_events:?}"
    );

    let png = encode_test_image(2, 2, image::ImageFormat::Png);
    cx.write_to_clipboard(clipboard_image_item(png, gpui::ImageFormat::Png));
    input.press(cx, "secondary-v");
    assert_eq!(input.text(cx), "locked");
    assert!(
        !input
            .take_events(cx)
            .iter()
            .any(|(name, _)| name == "topPaste"),
        "non-editable TextInput must not emit topPaste"
    );
}

fn percent_decode_uri_path(uri: &str) -> std::path::PathBuf {
    let stripped = uri
        .strip_prefix("file://")
        .expect("pasted URI must use file:// scheme");
    #[cfg(target_os = "windows")]
    let stripped = stripped.strip_prefix('/').unwrap_or(stripped);
    let bytes = stripped.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(hex) = std::str::from_utf8(&bytes[i + 1..i + 3]) {
                if let Ok(val) = u8::from_str_radix(hex, 16) {
                    out.push(val);
                    i += 3;
                    continue;
                }
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    std::path::PathBuf::from(String::from_utf8(out).expect("valid utf-8 decoded path"))
}

fn make_paste_temp_dir(label: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "rn-gpui-textinput-ext-{label}-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn enable_on_paste(input: &Input, cx: &mut TestAppContext, text: &str) {
    let event_count = input.event_count(cx);
    input.commit(
        cx,
        serde_json::json!({
            "text": text,
            "multiline": true,
            "onPaste": true,
            "eventCount": event_count,
        }),
    );
    input.take_events(cx);
}

#[gpui::test]
fn finder_external_paths_with_filename_text_emits_top_paste_when_on_paste_is_set(
    cx: &mut TestAppContext,
) {
    let input = mount(
        cx,
        Spec {
            text: "draft",
            width: 240.0,
            height: 80.0,
        },
    );
    enable_on_paste(&input, cx, "draft");

    let dir = make_paste_temp_dir("finder-png");
    let png = encode_test_image(4, 3, image::ImageFormat::Png);
    let png_path = dir.join("Screenshot 2026-12-22 at 19.32.24.png");
    std::fs::write(&png_path, &png).unwrap();

    cx.write_to_clipboard(gpui::ClipboardItem {
        entries: vec![
            gpui::ClipboardEntry::ExternalPaths(gpui::ExternalPaths(vec![png_path.clone()].into())),
            gpui::ClipboardEntry::String(gpui::ClipboardString::new(
                "Screenshot 2026-12-22 at 19.32.24".to_string(),
            )),
        ],
    });
    input.press(cx, "secondary-v");

    assert_eq!(
        input.text(cx),
        "draft",
        "filename text must not be inserted when onPaste handles ExternalPaths"
    );
    let events = input.take_events(cx);
    assert!(
        !events.iter().any(|(name, _)| name == "topChange"),
        "ExternalPaths paste must not emit topChange, got {events:?}"
    );
    let (_, payload) = events
        .iter()
        .find(|(name, _)| name == "topPaste")
        .expect("expected topPaste event for Finder ExternalPaths clipboard");
    let files = payload["files"].as_array().expect("files array");
    assert_eq!(files.len(), 1);
    let file = &files[0];
    let uri = file["uri"].as_str().expect("uri string");
    assert!(
        uri.starts_with("file://"),
        "expected file:// URI, got {uri}"
    );
    assert!(
        uri.contains("Screenshot%202026-12-22%20at%2019.32.24.png"),
        "spaces in URI must be percent-encoded, got {uri}"
    );
    assert_eq!(percent_decode_uri_path(uri), png_path);
    assert_eq!(file["fileName"], "Screenshot 2026-12-22 at 19.32.24.png");
    assert_eq!(file["type"], "image/png");
    assert_eq!(file["fileSize"], png.len());
    assert_eq!(file["width"], 4);
    assert_eq!(file["height"], 3);

    let _ = std::fs::remove_dir_all(&dir);
}

#[gpui::test]
fn finder_external_paths_falls_back_to_filename_text_without_on_paste(cx: &mut TestAppContext) {
    let input = mount(
        cx,
        Spec {
            text: "",
            width: 240.0,
            height: 80.0,
        },
    );

    let dir = make_paste_temp_dir("plain-input");
    let png = encode_test_image(4, 3, image::ImageFormat::Png);
    let png_path = dir.join("Screenshot 2026-12-22 at 19.32.24.png");
    std::fs::write(&png_path, &png).unwrap();

    cx.write_to_clipboard(gpui::ClipboardItem {
        entries: vec![
            gpui::ClipboardEntry::ExternalPaths(gpui::ExternalPaths(vec![png_path.clone()].into())),
            gpui::ClipboardEntry::String(gpui::ClipboardString::new(
                "Screenshot 2026-12-22 at 19.32.24".to_string(),
            )),
        ],
    });
    input.press(cx, "secondary-v");

    assert_eq!(input.text(cx), "Screenshot 2026-12-22 at 19.32.24");
    let events = input.take_events(cx);
    assert!(
        events.iter().any(|(name, _)| name == "topChange"),
        "plain TextInput without onPaste must insert companion filename text"
    );
    assert!(
        !events.iter().any(|(name, _)| name == "topPaste"),
        "plain TextInput without onPaste must not emit topPaste"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[gpui::test]
fn finder_external_paths_tiff_transcodes_to_png(cx: &mut TestAppContext) {
    let input = mount(
        cx,
        Spec {
            text: "",
            width: 240.0,
            height: 80.0,
        },
    );
    enable_on_paste(&input, cx, "");

    let dir = make_paste_temp_dir("finder-tiff");
    let tiff = encode_test_image(5, 2, image::ImageFormat::Tiff);
    let tiff_path = dir.join("Capture 1.tiff");
    std::fs::write(&tiff_path, &tiff).unwrap();

    cx.write_to_clipboard(gpui::ClipboardItem {
        entries: vec![
            gpui::ClipboardEntry::ExternalPaths(gpui::ExternalPaths(
                vec![tiff_path.clone()].into(),
            )),
            gpui::ClipboardEntry::String(gpui::ClipboardString::new("Capture 1.tiff".to_string())),
        ],
    });
    input.press(cx, "secondary-v");

    assert_eq!(input.text(cx), "");
    let events = input.take_events(cx);
    let (_, payload) = events
        .iter()
        .find(|(name, _)| name == "topPaste")
        .expect("expected topPaste for Finder TIFF file");
    let file = &payload["files"][0];
    assert_eq!(file["type"], "image/png");
    assert_eq!(file["fileName"], "Capture 1.png");
    assert_eq!(file["width"], 5);
    assert_eq!(file["height"], 2);
    let disk_path = percent_decode_uri_path(file["uri"].as_str().unwrap());
    let disk_bytes = std::fs::read(&disk_path).expect("transcoded PNG must exist on disk");
    assert_eq!(
        image::guess_format(&disk_bytes).expect("valid PNG"),
        image::ImageFormat::Png
    );
    let _ = std::fs::remove_file(disk_path);
    let _ = std::fs::remove_dir_all(&dir);
}

#[gpui::test]
fn finder_external_paths_delivers_multiple_files_and_skips_directories(cx: &mut TestAppContext) {
    let input = mount(
        cx,
        Spec {
            text: "",
            width: 240.0,
            height: 80.0,
        },
    );
    enable_on_paste(&input, cx, "");

    let dir = make_paste_temp_dir("finder-multi");
    let sub_dir = dir.join("folder");
    std::fs::create_dir_all(&sub_dir).unwrap();
    let png = encode_test_image(3, 2, image::ImageFormat::Png);
    let png_path = dir.join("one.png");
    let pdf_path = dir.join("report 2.pdf");
    let missing_path = dir.join("missing.png");
    std::fs::write(&png_path, &png).unwrap();
    std::fs::write(&pdf_path, b"%PDF-1.4\nhello").unwrap();

    cx.write_to_clipboard(gpui::ClipboardItem {
        entries: vec![
            gpui::ClipboardEntry::ExternalPaths(gpui::ExternalPaths(
                vec![
                    png_path.clone(),
                    sub_dir.clone(),
                    missing_path,
                    pdf_path.clone(),
                ]
                .into(),
            )),
            gpui::ClipboardEntry::String(gpui::ClipboardString::new(
                "one.png\nfolder\nreport 2.pdf".to_string(),
            )),
        ],
    });
    input.press(cx, "secondary-v");

    assert_eq!(input.text(cx), "");
    let events = input.take_events(cx);
    let (_, payload) = events
        .iter()
        .find(|(name, _)| name == "topPaste")
        .expect("expected topPaste for multi-file Finder paste");
    let files = payload["files"].as_array().expect("files array");
    assert_eq!(
        files.len(),
        2,
        "directories and missing files must be skipped, got {files:?}"
    );
    assert_eq!(files[0]["fileName"], "one.png");
    assert_eq!(files[0]["type"], "image/png");
    assert_eq!(files[0]["width"], 3);
    assert_eq!(files[0]["height"], 2);
    assert_eq!(files[1]["fileName"], "report 2.pdf");
    assert_eq!(files[1]["type"], "application/pdf");
    assert_eq!(files[1]["fileSize"], b"%PDF-1.4\nhello".len());
    assert!(files[1]["uri"].as_str().unwrap().contains("report%202.pdf"));
    assert!(files[1].get("width").is_none());

    let _ = std::fs::remove_dir_all(&dir);
}

#[gpui::test]
fn show_text_menu_enables_paste_for_external_paths_only_clipboard(cx: &mut TestAppContext) {
    let input = mount(
        cx,
        Spec {
            text: "",
            width: 240.0,
            height: 80.0,
        },
    );
    let fake = std::rc::Rc::new(crate::desktop::context_menu::FakeContextMenu::new());
    cx.update(|app| {
        app.set_global(crate::desktop::context_menu::FakeContextMenuGlobal(
            fake.clone(),
        ));
        app.set_global(crate::desktop::context_menu::ContextMenuPresenterGlobal(
            fake.clone(),
        ));
    });

    let dir = make_paste_temp_dir("menu-ext");
    let png = encode_test_image(2, 2, image::ImageFormat::Png);
    let png_path = dir.join("clip.png");
    std::fs::write(&png_path, &png).unwrap();

    // Empty ExternalPaths -> Paste disabled.
    cx.write_to_clipboard(gpui::ClipboardItem {
        entries: vec![gpui::ClipboardEntry::ExternalPaths(gpui::ExternalPaths(
            Vec::new().into(),
        ))],
    });
    cx.update_window(input.window, |_, window, app| {
        assert!(super::input::show_text_menu(
            1,
            point(px(10.0), px(10.0)),
            window,
            app
        ));
    })
    .unwrap();
    let empty_ext_model = cx.update(|app| crate::desktop::context_menu::fake_model(app).unwrap());
    let paste_for_empty_ext = empty_ext_model["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["id"] == "paste")
        .unwrap()["enabled"]
        .as_bool()
        .unwrap();
    assert!(
        !paste_for_empty_ext,
        "Paste must be disabled when ExternalPaths is empty"
    );

    // Regular file ExternalPaths-only -> Paste enabled.
    cx.write_to_clipboard(gpui::ClipboardItem {
        entries: vec![gpui::ClipboardEntry::ExternalPaths(gpui::ExternalPaths(
            vec![png_path].into(),
        ))],
    });
    cx.update_window(input.window, |_, window, app| {
        assert!(super::input::show_text_menu(
            1,
            point(px(10.0), px(10.0)),
            window,
            app
        ));
    })
    .unwrap();
    let file_model = cx.update(|app| crate::desktop::context_menu::fake_model(app).unwrap());
    let paste_for_file = file_model["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["id"] == "paste")
        .unwrap()["enabled"]
        .as_bool()
        .unwrap();
    assert!(
        paste_for_file,
        "Paste must be enabled when clipboard contains ExternalPaths with a regular file"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[gpui::test]
fn finder_external_paths_directory_only_skips_top_paste_and_falls_back_to_text(
    cx: &mut TestAppContext,
) {
    let input = mount(
        cx,
        Spec {
            text: "",
            width: 240.0,
            height: 80.0,
        },
    );
    enable_on_paste(&input, cx, "");

    let dir = make_paste_temp_dir("finder-dir-only");
    cx.write_to_clipboard(gpui::ClipboardItem {
        entries: vec![
            gpui::ClipboardEntry::ExternalPaths(gpui::ExternalPaths(vec![dir.clone()].into())),
            gpui::ClipboardEntry::String(gpui::ClipboardString::new("Desktop".to_string())),
        ],
    });
    input.press(cx, "secondary-v");

    assert_eq!(input.text(cx), "Desktop");
    let events = input.take_events(cx);
    assert!(
        !events.iter().any(|(name, _)| name == "topPaste"),
        "directory-only ExternalPaths must not emit topPaste"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

fn update_input_props(input: &Input, cx: &mut TestAppContext, props: serde_json::Value) {
    let mut update = op(MountKind::Update);
    update.tag = 1;
    update.component = "TextInput".into();
    update.props_changed = true;
    update.frame = rn_gpui_sys::ffi::RectF {
        x: 0.0,
        y: 0.0,
        w: 240.0,
        h: 80.0,
    };
    update.extension_props_json = props.to_string();
    apply(cx, &input.store, vec![update]);
    draw(cx, input.window);
}

fn event_count(input: &Input, cx: &mut TestAppContext) -> i32 {
    cx.read_entity(&input.store, |store, _| {
        store.tree.borrow().nodes[&1].input().event_count
    })
}

fn type_chars(input: &Input, cx: &mut TestAppContext, text: &str) {
    for ch in text.chars() {
        let mut buf = [0u8; 4];
        input.type_text(cx, ch.encode_utf8(&mut buf));
    }
}

#[gpui::test]
fn undo_and_redo_typing_with_word_and_time_boundaries(cx: &mut TestAppContext) {
    let input = mount(
        cx,
        Spec {
            text: "",
            width: 240.0,
            height: 80.0,
        },
    );

    type_chars(&input, cx, "hello ");
    type_chars(&input, cx, "world");
    assert_eq!(input.text(cx), "hello world");
    let before_undo_ec = event_count(&input, cx);
    input.take_events(cx);

    // Fallback shortcut in boundary_view (no AppMenu installed): word boundary
    // splits "hello " from "world".
    input.press(cx, "secondary-z");
    assert_eq!(input.text(cx), "hello ");
    assert_eq!(input.caret(cx), 6);
    let events = input.take_events(cx);
    let change = events
        .iter()
        .find(|(name, _)| name == "topChange")
        .expect("undo must emit topChange");
    assert_eq!(change.1["text"], "hello ");
    assert_eq!(change.1["eventCount"], before_undo_ec + 1);
    assert!(
        events.iter().any(|(name, _)| name == "topSelectionChange"),
        "undo must emit topSelectionChange"
    );

    input.press(cx, "secondary-z");
    assert_eq!(input.text(cx), "");
    assert_eq!(input.caret(cx), 0);

    // Redo restores step by step.
    input.press(cx, "secondary-shift-z");
    assert_eq!(input.text(cx), "hello ");
    assert_eq!(input.caret(cx), 6);

    input.press(cx, "secondary-shift-z");
    assert_eq!(input.text(cx), "hello world");
    assert_eq!(input.caret(cx), 11);

    // Pausing beyond the coalesce window starts a fresh typing group.
    cx.executor()
        .advance_clock(std::time::Duration::from_millis(1500));
    type_chars(&input, cx, "!");
    assert_eq!(input.text(cx), "hello world!");
    input.press(cx, "secondary-z");
    assert_eq!(input.text(cx), "hello world");
}

#[gpui::test]
fn undo_and_redo_deleting_paste_cut_newline_and_selection_replace(cx: &mut TestAppContext) {
    let input = mount(
        cx,
        Spec {
            text: "abcdef",
            width: 240.0,
            height: 80.0,
        },
    );

    // Contiguous backspace burst coalesces into one undo step.
    input.press(cx, "backspace");
    input.press(cx, "backspace");
    assert_eq!(input.text(cx), "abcd");
    input.press(cx, "secondary-z");
    assert_eq!(input.text(cx), "abcdef");
    assert_eq!(input.caret(cx), 6);

    // Contiguous forward-delete burst coalesces into one undo step.
    input.select(1..1, cx);
    input.press(cx, "delete");
    input.press(cx, "delete");
    assert_eq!(input.text(cx), "adef");
    input.press(cx, "secondary-z");
    assert_eq!(input.text(cx), "abcdef");
    assert_eq!(input.caret(cx), 1);

    // Paste is a standalone step.
    input.select(6..6, cx);
    cx.write_to_clipboard(gpui::ClipboardItem::new_string(" XYZ".to_string()));
    input.press(cx, "secondary-v");
    assert_eq!(input.text(cx), "abcdef XYZ");
    input.press(cx, "secondary-z");
    assert_eq!(input.text(cx), "abcdef");

    // Cut is a standalone step.
    input.select(2..5, cx);
    input.press(cx, "secondary-x");
    assert_eq!(input.text(cx), "abf");
    input.press(cx, "secondary-z");
    assert_eq!(input.text(cx), "abcdef");
    assert_eq!(input.selection(cx).0, 2..5);

    // Selection-replace is a standalone step.
    input.type_text(cx, "Z");
    assert_eq!(input.text(cx), "abZf");
    input.press(cx, "secondary-z");
    assert_eq!(input.text(cx), "abcdef");
    assert_eq!(input.selection(cx).0, 2..5);

    // Newline insert is a standalone step, and new edits clear redo.
    input.select(6..6, cx);
    input.press(cx, "enter");
    assert_eq!(input.text(cx), "abcdef\n");
    input.press(cx, "secondary-z");
    assert_eq!(input.text(cx), "abcdef");
    // Typing clears redo stack.
    input.type_text(cx, "!");
    assert_eq!(input.text(cx), "abcdef!");
    input.press(cx, "secondary-shift-z");
    assert_eq!(
        input.text(cx),
        "abcdef!",
        "redo stack must clear after a new edit"
    );
}

#[gpui::test]
fn undo_and_redo_with_app_menu_installed_and_non_macos_ctrl_y(cx: &mut TestAppContext) {
    cx.update(|app| crate::desktop::app_menu::install(app, "Tester", false));
    let input = mount(
        cx,
        Spec {
            text: "",
            width: 240.0,
            height: 80.0,
        },
    );

    type_chars(&input, cx, "alpha");
    cx.write_to_clipboard(gpui::ClipboardItem::new_string(" beta".to_string()));
    input.press(cx, "secondary-v");
    cx.run_until_parked();
    assert_eq!(input.text(cx), "alpha beta");

    let ec_before = event_count(&input, cx);
    input.take_events(cx);

    input.press(cx, "secondary-z");
    cx.run_until_parked();
    assert_eq!(input.text(cx), "alpha");
    let events = input.take_events(cx);
    assert!(events.iter().any(|(n, p)| n == "topChange"
        && p["text"] == "alpha"
        && p["eventCount"] == ec_before + 1));

    input.press(cx, "secondary-shift-z");
    cx.run_until_parked();
    assert_eq!(input.text(cx), "alpha beta");

    // Menu bar role dispatch (Edit -> Undo / Edit -> Redo).
    cx.update(|app| {
        crate::desktop::app_menu::perform_role(app, "undo").unwrap();
    });
    cx.run_until_parked();
    assert_eq!(input.text(cx), "alpha");

    if !MAC {
        input.press(cx, "ctrl-y");
        cx.run_until_parked();
        assert_eq!(input.text(cx), "alpha beta");
    } else {
        cx.update(|app| {
            crate::desktop::app_menu::perform_role(app, "redo").unwrap();
        });
        cx.run_until_parked();
        assert_eq!(input.text(cx), "alpha beta");
    }
}

#[gpui::test]
fn controlled_echo_preserves_redo_and_controlled_transform_does_not_loop(cx: &mut TestAppContext) {
    let input = mount(
        cx,
        Spec {
            text: "",
            width: 240.0,
            height: 80.0,
        },
    );

    // 1. Controlled unchanged echo preserves redo stack.
    type_chars(&input, cx, "hello");
    let ec = event_count(&input, cx);
    update_input_props(
        &input,
        cx,
        serde_json::json!({"text": "hello", "multiline": true, "eventCount": ec}),
    );
    input.press(cx, "secondary-z");
    assert_eq!(input.text(cx), "");
    let ec_undo = event_count(&input, cx);
    update_input_props(
        &input,
        cx,
        serde_json::json!({"text": "", "multiline": true, "eventCount": ec_undo}),
    );
    input.press(cx, "secondary-shift-z");
    assert_eq!(
        input.text(cx),
        "hello",
        "unchanged controlled echo must preserve redo stack"
    );

    // 2. Controlled .toUpperCase() transform does not get stuck in an undo loop.
    let upper = mount(
        cx,
        Spec {
            text: "",
            width: 240.0,
            height: 80.0,
        },
    );
    for (typed, transformed) in [("a", "A"), ("b", "AB")] {
        upper.type_text(cx, typed);
        let ec = event_count(&upper, cx);
        let tree = upper.store.read_with(cx, |s, _| s.tree.clone());
        cx.update_window(upper.window, |_, window, app| {
            set_text_and_selection_by_tag(&tree, 1, ec, Some(transformed), None, window, app);
        })
        .unwrap();
        update_input_props(
            &upper,
            cx,
            serde_json::json!({"text": transformed, "multiline": true, "eventCount": ec}),
        );
    }
    assert_eq!(upper.text(cx), "AB");

    // Undo once: must go straight to "" (never bounce back to "a" or "Ab"!).
    upper.press(cx, "secondary-z");
    assert_eq!(upper.text(cx), "");
    // Simulate controlled onChangeText("") -> "".toUpperCase() == "" echo.
    let ec = event_count(&upper, cx);
    update_input_props(
        &upper,
        cx,
        serde_json::json!({"text": "", "multiline": true, "eventCount": ec}),
    );
    // Redo restores canonical "AB".
    upper.press(cx, "secondary-shift-z");
    assert_eq!(upper.text(cx), "AB");

    // 3. Controlled rejecting transform (stripping invalid char after a pause)
    // does not leave a no-op undo entry.
    cx.executor()
        .advance_clock(std::time::Duration::from_millis(1500));
    upper.type_text(cx, "1");
    let ec = event_count(&upper, cx);
    let tree = upper.store.read_with(cx, |s, _| s.tree.clone());
    cx.update_window(upper.window, |_, window, app| {
        set_text_and_selection_by_tag(&tree, 1, ec, Some("AB"), None, window, app);
    })
    .unwrap();
    assert_eq!(upper.text(cx), "AB");
    upper.press(cx, "secondary-z");
    assert_eq!(
        upper.text(cx),
        "",
        "rejected keystroke must not leave a duplicate snapshot on top of undo stack"
    );
}

#[gpui::test]
fn imperative_set_text_and_clear_are_undoable_in_one_step(cx: &mut TestAppContext) {
    let input = mount(
        cx,
        Spec {
            text: "",
            width: 240.0,
            height: 80.0,
        },
    );

    // @file insertion via set_text_and_selection_by_tag with selection.
    type_chars(&input, cx, "check @f");
    let ec = event_count(&input, cx);
    update_input_props(
        &input,
        cx,
        serde_json::json!({"text": "check @f", "multiline": true, "eventCount": ec}),
    );
    let tree = input.store.read_with(cx, |s, _| s.tree.clone());
    cx.update_window(input.window, |_, window, app| {
        set_text_and_selection_by_tag(
            &tree,
            1,
            ec,
            Some("check @src/app.ts "),
            Some(18..18),
            window,
            app,
        );
    })
    .unwrap();
    assert_eq!(input.text(cx), "check @src/app.ts ");
    input.press(cx, "secondary-z");
    assert_eq!(input.text(cx), "check @f");
    assert_eq!(input.caret(cx), 8);

    // Up-arrow recall (settled input, selection None).
    let ec = event_count(&input, cx);
    update_input_props(
        &input,
        cx,
        serde_json::json!({"text": "check @f", "multiline": true, "eventCount": ec}),
    );
    cx.update_window(input.window, |_, window, app| {
        set_text_and_selection_by_tag(&tree, 1, ec, Some("recalled prompt"), None, window, app);
    })
    .unwrap();
    assert_eq!(input.text(cx), "recalled prompt");
    input.press(cx, "secondary-z");
    assert_eq!(input.text(cx), "check @f");

    // clear_text_input_by_tag is undoable in one step.
    cx.update_window(input.window, |_, window, app| {
        super::input::clear_text_input_by_tag(&tree, 1, window, app);
    })
    .unwrap();
    assert_eq!(input.text(cx), "");
    input.press(cx, "secondary-z");
    assert_eq!(input.text(cx), "check @f");
}

#[gpui::test]
fn ime_composition_commits_one_step_and_cancel_leaves_history_clean(cx: &mut TestAppContext) {
    let input = mount(
        cx,
        Spec {
            text: "Hi ",
            width: 240.0,
            height: 80.0,
        },
    );

    // Multi-step IME composition -> single undo step upon commit.
    cx.update_window(input.window, |_, window, app| {
        input.node.update(app, |node, cx| {
            node.replace_and_mark_text_in_range(None, "k", None, window, cx);
            node.replace_and_mark_text_in_range(None, "か", None, window, cx);
            node.replace_text_in_range(None, "漢", window, cx);
        });
    })
    .unwrap();
    draw(cx, input.window);
    assert_eq!(input.text(cx), "Hi 漢");

    input.press(cx, "secondary-z");
    assert_eq!(
        input.text(cx),
        "Hi ",
        "undo must revert committed IME composition in one step without stopping at intermediate marked text"
    );

    // Cancelled IME composition must preserve existing redo stack and push nothing.
    cx.update_window(input.window, |_, window, app| {
        input.node.update(app, |node, cx| {
            node.replace_and_mark_text_in_range(None, "n", None, window, cx);
            node.replace_text_in_range(None, "", window, cx);
        });
    })
    .unwrap();
    draw(cx, input.window);
    assert_eq!(input.text(cx), "Hi ");

    input.press(cx, "secondary-shift-z");
    assert_eq!(
        input.text(cx),
        "Hi 漢",
        "cancelling IME composition back to identical text must keep redo intact"
    );

    // Committing via unmark_text also records one standalone step.
    cx.update_window(input.window, |_, window, app| {
        input.node.update(app, |node, cx| {
            node.replace_and_mark_text_in_range(None, "字", None, window, cx);
            node.unmark_text(window, cx);
        });
    })
    .unwrap();
    draw(cx, input.window);
    assert_eq!(input.text(cx), "Hi 漢字");
    input.press(cx, "secondary-z");
    assert_eq!(input.text(cx), "Hi 漢");
}

#[gpui::test]
fn secure_text_and_readonly_guards(cx: &mut TestAppContext) {
    let input = mount(
        cx,
        Spec {
            text: "",
            width: 240.0,
            height: 80.0,
        },
    );

    // Typing while non-secure records history; toggling secure: true wipes it.
    type_chars(&input, cx, "secret");
    assert_eq!(input.text(cx), "secret");
    let ec = event_count(&input, cx);
    update_input_props(
        &input,
        cx,
        serde_json::json!({"text": "secret", "multiline": true, "secure": true, "eventCount": ec}),
    );
    input.press(cx, "secondary-z");
    assert_eq!(
        input.text(cx),
        "secret",
        "toggling secure=true must clear existing undo history"
    );
    // Further typing while secure records no history.
    type_chars(&input, cx, "2");
    assert_eq!(input.text(cx), "secret2");
    input.press(cx, "secondary-z");
    assert_eq!(
        input.text(cx),
        "secret2",
        "secure input must not record undo history"
    );

    // Non-editable input ignores undo/redo.
    let readonly = mount(
        cx,
        Spec {
            text: "",
            width: 240.0,
            height: 80.0,
        },
    );
    type_chars(&readonly, cx, "draft");
    let ec = event_count(&readonly, cx);
    update_input_props(
        &readonly,
        cx,
        serde_json::json!({"text": "draft", "multiline": true, "editable": false, "eventCount": ec}),
    );
    readonly.press(cx, "secondary-z");
    assert_eq!(
        readonly.text(cx),
        "draft",
        "read-only input must ignore undo"
    );
}

#[gpui::test]
fn ime_composition_settles_on_navigation_edits_and_blur(cx: &mut TestAppContext) {
    // 1. Compose -> Left -> Cmd+Z undoes the composed text cleanly.
    let input = mount(
        cx,
        Spec {
            text: "Hi ",
            width: 240.0,
            height: 80.0,
        },
    );
    input.compose(cx, "か");
    assert!(input.marked_range(cx).is_some());
    input.press(cx, "left");
    assert_eq!(input.marked_range(cx), None);
    assert_eq!(input.text(cx), "Hi か");
    input.press(cx, "secondary-z");
    assert_eq!(input.text(cx), "Hi ");

    // 2. Compose -> Left -> type "x" -> two clean undo steps ("Hi xか" -> "Hi か" -> "Hi ").
    input.select(3..3, cx);
    input.compose(cx, "か");
    input.press(cx, "left");
    input.type_text(cx, "x");
    assert_eq!(input.text(cx), "Hi xか");
    input.press(cx, "secondary-z");
    assert_eq!(input.text(cx), "Hi か");
    input.press(cx, "secondary-z");
    assert_eq!(input.text(cx), "Hi ");

    // 3. Compose -> Left -> second compose + commit -> two distinct undo steps.
    input.select(3..3, cx);
    input.compose(cx, "か");
    input.press(cx, "left");
    input.compose(cx, "k");
    input.type_text(cx, "漢");
    assert_eq!(input.text(cx), "Hi 漢か");
    input.press(cx, "secondary-z");
    assert_eq!(input.text(cx), "Hi か");
    input.press(cx, "secondary-z");
    assert_eq!(input.text(cx), "Hi ");

    // 4. Compose -> Enter / paste / cut / delete / clear settle composition without drift.
    input.select(3..3, cx);
    input.compose(cx, "か");
    input.press(cx, "enter");
    assert_eq!(input.marked_range(cx), None);
    assert_eq!(input.text(cx), "Hi か\n");
    input.press(cx, "secondary-z");
    assert_eq!(input.text(cx), "Hi か");
    input.press(cx, "secondary-z");
    assert_eq!(input.text(cx), "Hi ");

    input.select(3..3, cx);
    input.compose(cx, "か");
    cx.write_to_clipboard(gpui::ClipboardItem::new_string("!".to_string()));
    input.press(cx, "secondary-v");
    assert_eq!(input.marked_range(cx), None);
    assert_eq!(input.text(cx), "Hi か!");
    input.press(cx, "secondary-z");
    assert_eq!(input.text(cx), "Hi か");

    input.select(3..6, cx);
    input.compose(cx, "漢");
    input.select(3..6, cx);
    input.press(cx, "secondary-x");
    assert_eq!(input.marked_range(cx), None);
    assert_eq!(input.text(cx), "Hi ");
    input.press(cx, "secondary-z");
    assert_eq!(input.text(cx), "Hi 漢");

    input.select(6..6, cx);
    input.compose(cx, "字");
    input.press(cx, "backspace");
    assert_eq!(input.marked_range(cx), None);
    assert_eq!(input.text(cx), "Hi 漢");
    input.press(cx, "secondary-z");
    assert_eq!(input.text(cx), "Hi 漢字");

    input.compose(cx, "!");
    let tree = input.store.read_with(cx, |s, _| s.tree.clone());
    cx.update_window(input.window, |_, window, app| {
        super::input::clear_text_input_by_tag(&tree, 1, window, app);
    })
    .unwrap();
    assert_eq!(input.marked_range(cx), None);
    assert_eq!(input.text(cx), "");
    input.press(cx, "secondary-z");
    assert_eq!(input.text(cx), "Hi 漢字!");

    // 5. Blur settles composition and breaks typing coalescing even within 1s.
    let blur_input = mount(
        cx,
        Spec {
            text: "",
            width: 240.0,
            height: 80.0,
        },
    );
    type_chars(&blur_input, cx, "ab");
    cx.update_window(blur_input.window, |_, window, app| {
        window.blur(app);
    })
    .unwrap();
    cx.run_until_parked();
    focus_node(cx, &blur_input.store, blur_input.window, 1);
    type_chars(&blur_input, cx, "cd");
    assert_eq!(blur_input.text(cx), "abcd");
    blur_input.press(cx, "secondary-z");
    assert_eq!(
        blur_input.text(cx),
        "ab",
        "blurring within 1s must break typing coalescence"
    );
    blur_input.press(cx, "secondary-z");
    assert_eq!(blur_input.text(cx), "");

    // Blur mid-composition settles the composed text onto undo history.
    blur_input.compose(cx, "漢");
    assert!(blur_input.marked_range(cx).is_some());
    cx.update_window(blur_input.window, |_, window, app| {
        window.blur(app);
    })
    .unwrap();
    cx.run_until_parked();
    assert_eq!(blur_input.marked_range(cx), None);
    focus_node(cx, &blur_input.store, blur_input.window, 1);
    blur_input.press(cx, "secondary-z");
    assert_eq!(blur_input.text(cx), "");
}

#[gpui::test]
fn single_line_text_input_enter_blur_keeps_shortcuts_and_escape_alive(cx: &mut TestAppContext) {
    crate::builtins::modal::register();
    cx.update(crate::text::install_measure_handler);

    // 1. Outside a modal: single-line Enter submits and blurs to None, yet shortcuts & Tab stay alive.
    let (store, _root) = store_with_root(cx);
    let window = cx.read_entity(&store, |s, _| s.window);
    activate(cx, window);

    let mut root_view = create(1, "View");
    root_view.view.accessibility_responds_to_interaction = true;
    let mut single_line = create(2, "TextInput");
    single_line.frame = rn_gpui_sys::ffi::RectF {
        x: 0.0,
        y: 0.0,
        w: 200.0,
        h: 32.0,
    };
    single_line.view.accessibility_responds_to_interaction = true;
    single_line.extension_props_json =
        serde_json::json!({"text": "hello", "multiline": false, "editable": true}).to_string();
    single_line.has_paragraph = true;
    single_line.paragraph = paragraph("hello", "monospace", 14.0, 20.0);
    apply(
        cx,
        &store,
        vec![root_view, insert(1, -1), single_line, insert(2, 1)],
    );
    draw(cx, window);
    focus_node(cx, &store, window, 2);
    let _ = cx.read_entity(&store, |s, _| s.host.take_dispatched_events());

    cx.update_window(window, |_, window, app| {
        window.dispatch_keystroke(
            gpui::Keystroke::parse_with_os("enter", HOST_OS).unwrap(),
            app,
        );
    })
    .unwrap();
    draw(cx, window);
    draw(cx, window);

    let focused = cx
        .update_window(window, |_, window, app| {
            let handle = window.focused(app)?;
            let store = store.read(app);
            let tree = store.tree.borrow();
            tree.nodes
                .iter()
                .find(|(_, n)| n.focus_handle.as_ref() == Some(&handle))
                .map(|(&tag, _)| tag)
        })
        .unwrap();
    assert_eq!(
        focused, None,
        "single-line TextInput Enter must still blur focus to None"
    );

    let submit_events = cx.read_entity(&store, |s, _| s.host.take_dispatched_events());
    assert!(
        submit_events
            .iter()
            .any(|(tag, ty, _)| *tag == 2 && ty == "topSubmitEditing"),
        "expected topSubmitEditing on Enter, got {submit_events:?}"
    );
    assert_eq!(
        submit_events
            .iter()
            .filter(|(_, ty, _)| ty == "topKeyDown")
            .count(),
        1,
        "Enter on single-line TextInput must dispatch exactly one topKeyDown, got {submit_events:?}"
    );

    cx.update_window(window, |_, window, app| {
        window.dispatch_keystroke(
            gpui::Keystroke::parse_with_os("secondary-k", HOST_OS).unwrap(),
            app,
        );
    })
    .unwrap();
    let after_blur_events = cx.read_entity(&store, |s, _| s.host.take_dispatched_events());
    assert!(
        after_blur_events
            .iter()
            .any(|(tag, ty, _)| *tag == 1 && ty == "topKeyDown"),
        "secondary-k after single-line Enter blur must dispatch topKeyDown to root view, got {after_blur_events:?}"
    );

    // 2. Inside a visible modal portal: single-line Enter blurs to None, yet Escape still sends
    //    topRequestClose and topKeyDown, and secondary-k still reaches the modal.
    let mut portal = create(100, "ModalHostView");
    portal.extension_props_json = r#"{"visible":true}"#.into();
    let mut modal_input = create(101, "TextInput");
    modal_input.frame = rn_gpui_sys::ffi::RectF {
        x: 0.0,
        y: 0.0,
        w: 200.0,
        h: 32.0,
    };
    modal_input.view.accessibility_responds_to_interaction = true;
    modal_input.extension_props_json =
        serde_json::json!({"text": "agent", "multiline": false, "editable": true}).to_string();
    modal_input.has_paragraph = true;
    modal_input.paragraph = paragraph("agent", "monospace", 14.0, 20.0);
    let mut modal_idx = insert(100, -1);
    modal_idx.index = 1;
    apply(
        cx,
        &store,
        vec![portal, modal_idx, modal_input, insert(101, 100)],
    );
    draw(cx, window);
    cx.update_window(window, |_, window, app| {
        crate::accessibility::sync_modal_focus(window, app);
    })
    .unwrap();
    draw(cx, window);
    focus_node(cx, &store, window, 101);
    let _ = cx.read_entity(&store, |s, _| s.host.take_dispatched_events());

    cx.update_window(window, |_, window, app| {
        window.dispatch_keystroke(
            gpui::Keystroke::parse_with_os("enter", HOST_OS).unwrap(),
            app,
        );
    })
    .unwrap();
    draw(cx, window);
    draw(cx, window);
    let _ = cx.read_entity(&store, |s, _| s.host.take_dispatched_events());

    cx.update_window(window, |_, window, app| {
        window.dispatch_keystroke(
            gpui::Keystroke::parse_with_os("secondary-k", HOST_OS).unwrap(),
            app,
        );
        window.dispatch_keystroke(
            gpui::Keystroke::parse_with_os("escape", HOST_OS).unwrap(),
            app,
        );
    })
    .unwrap();
    let modal_events = cx.read_entity(&store, |s, _| s.host.take_dispatched_events());
    assert!(
        modal_events
            .iter()
            .any(|(tag, ty, p)| *tag == 100 && ty == "topKeyDown" && p["key"] == "k"),
        "secondary-k after modal TextInput Enter blur must reach active modal tag, got {modal_events:?}"
    );
    assert!(
        modal_events
            .iter()
            .any(|(tag, ty, _)| *tag == 100 && ty == "topRequestClose"),
        "Escape after modal TextInput Enter blur must dispatch topRequestClose to active modal, got {modal_events:?}"
    );
}

#[gpui::test]
fn controlled_input_rejecting_undone_value_does_not_loop_or_wipe_redo(cx: &mut TestAppContext) {
    let input = mount(
        cx,
        Spec {
            text: "",
            width: 240.0,
            height: 80.0,
        },
    );

    // Type "a", settle, pause >1s, type "b", settle.
    type_chars(&input, cx, "a");
    let ec = event_count(&input, cx);
    update_input_props(
        &input,
        cx,
        serde_json::json!({"text": "a", "multiline": true, "eventCount": ec}),
    );
    cx.executor()
        .advance_clock(std::time::Duration::from_millis(1500));
    type_chars(&input, cx, "b");
    let ec = event_count(&input, cx);
    update_input_props(
        &input,
        cx,
        serde_json::json!({"text": "ab", "multiline": true, "eventCount": ec}),
    );

    // First undo: "ab" -> "a" (accepted by controlled input).
    input.press(cx, "secondary-z");
    assert_eq!(input.text(cx), "a");
    let ec = event_count(&input, cx);
    update_input_props(
        &input,
        cx,
        serde_json::json!({"text": "a", "multiline": true, "eventCount": ec}),
    );

    // Second undo: "a" -> "" (controlled input rejects empty text and bounces back to "a").
    input.press(cx, "secondary-z");
    assert_eq!(input.text(cx), "");
    let ec = event_count(&input, cx);
    let tree = input.store.read_with(cx, |s, _| s.tree.clone());
    cx.update_window(input.window, |_, window, app| {
        set_text_and_selection_by_tag(&tree, 1, ec, Some("a"), None, window, app);
    })
    .unwrap();
    assert_eq!(input.text(cx), "a");

    // Pressing undo again must be a clean no-op (not loop back to ""), and redo
    // must still restore "ab".
    input.take_events(cx);
    input.press(cx, "secondary-z");
    assert_eq!(input.text(cx), "a");
    assert!(
        !input
            .take_events(cx)
            .iter()
            .any(|(name, _)| name == "topChange"),
        "rejected undo must not re-push an undo step or loop"
    );

    input.press(cx, "secondary-shift-z");
    assert_eq!(
        input.text(cx),
        "ab",
        "rejected undo must preserve the prior redo stack"
    );
}

fn mount_single_line(cx: &mut TestAppContext, text: &'static str) -> Input {
    cx.update(crate::text::install_measure_handler);
    let (store, _root) = store_with_root(cx);
    let window = cx.read_entity(&store, |store, _| store.window);
    activate(cx, window);
    apply(cx, &store, vec![make_text_input(1, text), insert(1, -1)]);
    draw(cx, window);
    focus_node(cx, &store, window, 1);
    let node = cx.read_entity(&store, |store, _| {
        store.tree.borrow().boundaries[&1].clone()
    });
    let input = Input {
        store,
        window,
        node,
    };
    let end = text.encode_utf16().count();
    input.select(end..end, cx);
    input.take_events(cx);
    input
}

impl Input {
    fn press_mac(&self, cx: &mut TestAppContext, keys: &str) -> bool {
        let keystroke = gpui::Keystroke::parse_with_os(keys, gpui::OperatingSystem::Mac).unwrap();
        let tree = self.store.read_with(cx, |s, _| s.tree.clone());
        let handled = cx
            .update_window(self.window, |_, window, app| {
                super::input::handle_key_by_tag_for_platform(
                    &tree,
                    1,
                    &keystroke.key,
                    keystroke.modifiers,
                    super::keymap::Platform::Mac,
                    window,
                    app,
                )
            })
            .unwrap();
        draw(cx, self.window);
        handled
    }

    fn undo_via_menu(&self, cx: &mut TestAppContext) {
        let tree = self.store.read_with(cx, |s, _| s.tree.clone());
        cx.update_window(self.window, |_, window, app| {
            super::input::undo_by_tag(&tree, 1, window, app);
        })
        .unwrap();
        draw(cx, self.window);
    }
}

#[gpui::test]
fn mac_ctrl_a_and_e_move_and_select_within_logical_paragraph_across_soft_wraps(
    cx: &mut TestAppContext,
) {
    let input = mount(
        cx,
        Spec {
            text: "one two three four five six\nsecond line",
            width: 80.0,
            height: 200.0,
        },
    );
    let first_end = "one two three four five six".len();
    let row_of = |cx: &TestAppContext, offset: usize| {
        cx.read_entity(&input.store, |store, _| {
            let tree = store.tree.borrow();
            let layout = InputLayout::of(&tree.nodes[&1]).unwrap();
            let rect = layout.caret(crate::text::CaretPlace {
                offset,
                upstream: false,
            });
            (rect.y / rect.h).round() as usize
        })
    };
    assert!(
        row_of(cx, first_end) > row_of(cx, 0),
        "first paragraph must soft-wrap across multiple visual rows"
    );

    // Mid-paragraph on a wrapped row: Ctrl+A jumps to logical paragraph start (0),
    // not just the start of the wrapped visual row, and stays at 0 when pressed again.
    let mid = 15;
    assert!(row_of(cx, mid) > 0);
    input.select(mid..mid, cx);
    assert!(input.press_mac(cx, "ctrl-a"));
    assert_eq!(input.caret(cx), 0);
    assert!(input.press_mac(cx, "ctrl-a"));
    assert_eq!(input.caret(cx), 0);

    // Ctrl+E from start of a wrapped paragraph jumps to logical paragraph end (before \n),
    // and stays put when pressed again (unlike Option+Down).
    assert!(input.press_mac(cx, "ctrl-e"));
    assert_eq!(input.caret(cx), first_end);
    assert!(input.press_mac(cx, "ctrl-e"));
    assert_eq!(input.caret(cx), first_end);

    // Ctrl+Shift+A / Ctrl+Shift+E extend selection to paragraph edges.
    input.select(mid..mid, cx);
    assert!(input.press_mac(cx, "ctrl-shift-a"));
    assert_eq!(input.selection(cx), (0..mid, true));

    input.select(mid..mid, cx);
    assert!(input.press_mac(cx, "ctrl-shift-e"));
    assert_eq!(input.selection(cx), (mid..first_end, false));

    // Ctrl+P / Ctrl+N move up/down by visual row in multiline inputs.
    input.select(mid..mid, cx);
    let mid_row = row_of(cx, mid);
    assert!(input.press_mac(cx, "ctrl-p"));
    let caret = input.caret(cx);
    assert_eq!(row_of(cx, caret), mid_row - 1);
    assert!(input.press_mac(cx, "ctrl-n"));
    let caret = input.caret(cx);
    assert_eq!(row_of(cx, caret), mid_row);
    assert!(input.press_mac(cx, "ctrl-shift-n"));
    let caret = input.caret(cx);
    assert_eq!(row_of(cx, caret), mid_row + 1);
    assert!(!input.selected_text(cx).is_empty());

    // Second paragraph stays inside second paragraph for Ctrl+A / Ctrl+E.
    let second_start = first_end + 1;
    input.select(second_start + 3..second_start + 3, cx);
    assert!(input.press_mac(cx, "ctrl-a"));
    assert_eq!(input.caret(cx), second_start);
    assert!(input.press_mac(cx, "ctrl-e"));
    assert_eq!(input.caret(cx), input.text(cx).len());
}

#[gpui::test]
fn mac_ctrl_shortcuts_on_single_line_input(cx: &mut TestAppContext) {
    let input = mount_single_line(cx, "hello world");

    assert!(input.press_mac(cx, "ctrl-a"));
    assert_eq!(input.caret(cx), 0);

    assert!(input.press_mac(cx, "ctrl-f"));
    assert_eq!(input.caret(cx), 1);

    assert!(input.press_mac(cx, "ctrl-e"));
    assert_eq!(input.caret(cx), 11);

    assert!(input.press_mac(cx, "ctrl-b"));
    assert_eq!(input.caret(cx), 10);

    // Multiline-only chords remain unhandled on single-line inputs.
    assert!(!input.press_mac(cx, "ctrl-p"));
    assert!(!input.press_mac(cx, "ctrl-n"));
    assert!(!input.press_mac(cx, "ctrl-o"));
    assert_eq!(input.caret(cx), 10);
    assert_eq!(input.text(cx), "hello world");

    // Ctrl+H deletes backward, Ctrl+D deletes forward, Ctrl+K deletes to end.
    assert!(input.press_mac(cx, "ctrl-h"));
    assert_eq!(input.text(cx), "hello word");
    assert_eq!(input.caret(cx), 9);

    assert!(input.press_mac(cx, "ctrl-d"));
    assert_eq!(input.text(cx), "hello wor");
    assert_eq!(input.caret(cx), 9);

    input.select(5..5, cx);
    assert!(input.press_mac(cx, "ctrl-k"));
    assert_eq!(input.text(cx), "hello");
    assert_eq!(input.caret(cx), 5);

    // Ctrl+U and Ctrl+W stay unbound.
    assert!(!input.press_mac(cx, "ctrl-u"));
    assert!(!input.press_mac(cx, "ctrl-w"));
    assert_eq!(input.text(cx), "hello");
}

#[gpui::test]
fn mac_ctrl_k_kills_to_paragraph_end_joins_lines_and_undoes(cx: &mut TestAppContext) {
    let input = mount(
        cx,
        Spec {
            text: "alpha beta\ngamma",
            width: 240.0,
            height: 80.0,
        },
    );

    // Mid-line kills to end of first paragraph without taking the newline.
    input.select(5..5, cx);
    assert!(input.press_mac(cx, "ctrl-k"));
    assert_eq!(input.text(cx), "alpha\ngamma");
    assert_eq!(input.caret(cx), 5);

    // At paragraph end kills the trailing newline, joining the next line.
    assert!(input.press_mac(cx, "ctrl-k"));
    assert_eq!(input.text(cx), "alphagamma");
    assert_eq!(input.caret(cx), 5);

    // Both consecutive forward deletions at the same caret coalesce into one undo step.
    input.undo_via_menu(cx);
    assert_eq!(input.text(cx), "alpha beta\ngamma");

    // Non-empty selection: Ctrl+K deletes selection and undoes cleanly.
    input.select(0..6, cx);
    assert!(input.press_mac(cx, "ctrl-k"));
    assert_eq!(input.text(cx), "beta\ngamma");
    input.undo_via_menu(cx);
    assert_eq!(input.text(cx), "alpha beta\ngamma");

    // At end of document: no-op, no topChange emitted.
    let end = input.text(cx).len();
    input.select(end..end, cx);
    input.take_events(cx);
    assert!(input.press_mac(cx, "ctrl-k"));
    assert_eq!(input.text(cx), "alpha beta\ngamma");
    assert!(!input
        .take_events(cx)
        .iter()
        .any(|(name, _)| name == "topChange"));
}

#[gpui::test]
fn mac_ctrl_o_opens_line_without_advancing_caret_and_undoes(cx: &mut TestAppContext) {
    let input = mount(
        cx,
        Spec {
            text: "abcd",
            width: 240.0,
            height: 80.0,
        },
    );

    input.select(2..2, cx);
    assert!(input.press_mac(cx, "ctrl-o"));
    assert_eq!(input.text(cx), "ab\ncd");
    assert_eq!(input.caret(cx), 2);

    input.undo_via_menu(cx);
    assert_eq!(input.text(cx), "abcd");
    assert_eq!(input.caret(cx), 2);
}

#[gpui::test]
fn mac_ctrl_t_transposes_graphemes_mid_word_and_eol_and_undoes(cx: &mut TestAppContext) {
    let input = mount(
        cx,
        Spec {
            text: "abc\nde",
            width: 240.0,
            height: 80.0,
        },
    );

    // Mid-word: swaps grapheme before and after caret, advances caret past pair.
    input.select(1..1, cx);
    assert!(input.press_mac(cx, "ctrl-t"));
    assert_eq!(input.text(cx), "bac\nde");
    assert_eq!(input.caret(cx), 2);
    input.undo_via_menu(cx);
    assert_eq!(input.text(cx), "abc\nde");
    assert_eq!(input.caret(cx), 1);

    // End of first line (before \n): swaps last two graphemes of line, keeps caret at EOL.
    input.select(3..3, cx);
    assert!(input.press_mac(cx, "ctrl-t"));
    assert_eq!(input.text(cx), "acb\nde");
    assert_eq!(input.caret(cx), 3);

    // End of text: swaps last two graphemes, keeps caret at end.
    let end = input.text(cx).encode_utf16().count();
    input.select(end..end, cx);
    assert!(input.press_mac(cx, "ctrl-t"));
    assert_eq!(input.text(cx), "acb\ned");
    assert_eq!(input.caret(cx), end);

    // Non-empty selection: handled cleanly, no-op.
    input.select(0..2, cx);
    input.take_events(cx);
    assert!(input.press_mac(cx, "ctrl-t"));
    assert_eq!(input.text(cx), "acb\ned");
    assert!(!input
        .take_events(cx)
        .iter()
        .any(|(name, _)| name == "topChange"));

    // Start of line / < 2 graphemes: handled cleanly, no-op.
    input.select(0..0, cx);
    assert!(input.press_mac(cx, "ctrl-t"));
    assert_eq!(input.text(cx), "acb\ned");

    input.select(4..4, cx);
    assert!(input.press_mac(cx, "ctrl-t"));
    assert_eq!(input.text(cx), "acb\ned");

    // Multi-byte / emoji grapheme clusters never split.
    let emoji = mount(
        cx,
        Spec {
            text: "a👍🏽b",
            width: 240.0,
            height: 80.0,
        },
    );
    let after_a = 1;
    let after_emoji = "a👍🏽".encode_utf16().count();
    emoji.select(after_a..after_a, cx);
    assert!(emoji.press_mac(cx, "ctrl-t"));
    assert_eq!(emoji.text(cx), "👍🏽ab");
    assert_eq!(emoji.caret(cx), after_emoji);
    emoji.undo_via_menu(cx);
    assert_eq!(emoji.text(cx), "a👍🏽b");
    assert_eq!(emoji.caret(cx), after_a);

    // Combining mark grapheme cluster at end of line.
    let combining = mount(
        cx,
        Spec {
            text: "ae\u{301}",
            width: 240.0,
            height: 80.0,
        },
    );
    let c_end = "ae\u{301}".encode_utf16().count();
    combining.select(c_end..c_end, cx);
    assert!(combining.press_mac(cx, "ctrl-t"));
    assert_eq!(combining.text(cx), "e\u{301}a");
    assert_eq!(combining.caret(cx), c_end);

    // Single grapheme line: no-op.
    let single = mount(
        cx,
        Spec {
            text: "x",
            width: 240.0,
            height: 80.0,
        },
    );
    single.select(1..1, cx);
    assert!(single.press_mac(cx, "ctrl-t"));
    assert_eq!(single.text(cx), "x");
}

#[gpui::test]
fn mac_ctrl_readonly_allows_movement_and_blocks_mutations(cx: &mut TestAppContext) {
    let input = mount(
        cx,
        Spec {
            text: "alpha\nbeta",
            width: 240.0,
            height: 80.0,
        },
    );
    update_input_props(
        &input,
        cx,
        serde_json::json!({
            "text": "alpha\nbeta",
            "multiline": true,
            "editable": false,
            "eventCount": 0,
        }),
    );

    input.select(3..3, cx);
    assert!(input.press_mac(cx, "ctrl-a"));
    assert_eq!(input.caret(cx), 0);
    assert!(input.press_mac(cx, "ctrl-e"));
    assert_eq!(input.caret(cx), 5);
    assert!(input.press_mac(cx, "ctrl-b"));
    assert_eq!(input.caret(cx), 4);
    assert!(input.press_mac(cx, "ctrl-f"));
    assert_eq!(input.caret(cx), 5);
    assert!(input.press_mac(cx, "ctrl-n"));
    assert!(input.caret(cx) >= 6);
    assert!(input.press_mac(cx, "ctrl-p"));
    assert!(input.caret(cx) <= 5);

    input.select(2..2, cx);
    for chord in ["ctrl-h", "ctrl-d", "ctrl-k", "ctrl-o", "ctrl-t"] {
        assert!(
            !input.press_mac(cx, chord),
            "{chord} must be blocked when editable=false"
        );
        assert_eq!(input.text(cx), "alpha\nbeta");
    }
}
