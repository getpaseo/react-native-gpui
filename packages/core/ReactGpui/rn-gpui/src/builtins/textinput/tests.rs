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
