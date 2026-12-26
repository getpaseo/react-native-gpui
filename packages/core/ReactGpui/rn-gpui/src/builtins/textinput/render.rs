// core-private: these functions read `RNNodeView` state (`input_selection`,

use gpui::{div, prelude::*, px, Div, Entity, ParentElement, Window};
use rn_gpui_sys::ffi::{ParagraphFlat, RectF};

use super::layout::InputLayout;
use crate::boundary_view::RNBoundaryView;
use crate::node_view::RNNode;

/// How far a single-line input's text sits below the top of its content box:
/// it is centred vertically, as on iOS and Android. A multiline input starts at
/// the top.
pub(crate) fn single_line_offset(
    node: &RNNode,
    paragraph: &ParagraphFlat,
    viewport_height: f32,
    fallback_height: f32,
) -> f32 {
    if node.input().multiline {
        return 0.0;
    }
    let measured = crate::text::single_line_height(paragraph);
    let height = if measured > 0.0 {
        measured
    } else {
        fallback_height
    };
    ((viewport_height - height) / 2.0).max(0.0)
}

pub(crate) fn paragraph_content(
    node: &RNNode,
    mut element: Div,
    paragraph: &ParagraphFlat,
    scale: (f32, f32),
    frame: RectF,
) -> Div {
    let (scale_x, scale_y) = scale;
    let left = node.view.content_insets.left * scale_x;
    let top = node.view.content_insets.top * scale_y;
    let right = node.view.content_insets.right * scale_x;
    let bottom = node.view.content_insets.bottom * scale_y;
    let viewport_width = (frame.w * scale_x - left - right).max(0.0);
    let viewport_height = (frame.h * scale_y - top - bottom).max(0.0);
    if !node.input().multiline {
        let mut paragraph = paragraph.clone();
        paragraph.max_lines = 0;
        paragraph.ellipsize = 0;
        let natural_width = crate::builtins::textinput::input::natural_width(node) * scale_x;
        let text_width = viewport_width.max(natural_width + 2.0);
        let fallback = crate::builtins::textinput::input::input_line_height(node) * scale_y;
        let offset = single_line_offset(node, &paragraph, viewport_height, fallback);
        element = element.child(
            div()
                .absolute()
                .left(px(left))
                .top(px(top))
                .w(px(viewport_width))
                .h(px(viewport_height))
                .overflow_hidden()
                .child(
                    div()
                        .absolute()
                        .left(px(-node.input().scroll_x * scale_x))
                        .top(px(offset))
                        .w(px(text_width))
                        .h(px(viewport_height))
                        .child(crate::text::paragraph_element(
                            &paragraph,
                            text_width,
                            viewport_height,
                            None,
                        )),
                ),
        );
    } else {
        let content_height =
            viewport_height.max(crate::builtins::textinput::input::content_height(node) * scale_y);
        element = element.child(
            div()
                .absolute()
                .left(px(left))
                .top(px(top))
                .w(px(viewport_width))
                .h(px(viewport_height))
                .overflow_hidden()
                .child(
                    div()
                        .absolute()
                        .left_0()
                        .top(px(-node.input().scroll_y * scale_y))
                        .w(px(viewport_width))
                        .h(px(content_height))
                        .child(crate::text::paragraph_element(
                            paragraph,
                            viewport_width,
                            content_height,
                            None,
                        )),
                ),
        );
    }
    element
}

/// Fabric measured the text inside the padding and border, so it is laid out
/// and painted in that content box, not across the whole frame.
/// With `overlay`, the text is not a child of `element` but returned for the
/// caller to paint over it with [`crate::text::ParagraphOverlay`].
pub(crate) fn plain_paragraph(
    node: &RNNode,
    element: Div,
    paragraph: &ParagraphFlat,
    scale: (f32, f32),
    frame: RectF,
    overlay: bool,
    prepared: Option<&crate::text::PreparedParagraph>,
) -> (Div, Option<crate::text::ParagraphOverlayParts>) {
    let (scale_x, scale_y) = scale;
    let insets = node.view.content_insets;
    let left = insets.left * scale_x;
    let top = insets.top * scale_y;
    let width = (frame.w * scale_x - left - insets.right * scale_x).max(0.0);
    let height = (frame.h * scale_y - top - insets.bottom * scale_y).max(0.0);
    let highlights: Vec<_> =
        if crate::builtins::text_select::is_selectable(node) && !node.text_selection.is_empty() {
            let unscaled_width = (frame.w - insets.left - insets.right).max(0.0);
            let mut unscaled = paragraph.clone();
            for fragment in &mut unscaled.fragments {
                fragment.font_size /= scale_y.max(0.0001);
                fragment.line_height /= scale_y.max(0.0001);
                fragment.letter_spacing /= scale_x.max(0.0001);
                if fragment.is_attachment {
                    fragment.attachment_width /= scale_x.max(0.0001);
                    fragment.attachment_height /= scale_y.max(0.0001);
                }
            }
            crate::text::text_range_rects(&unscaled, unscaled_width, node.text_selection.clone())
        } else {
            Vec::new()
        };
    let element = element.children(highlights.into_iter().map(|(x, y, w, h)| {
        div()
            .absolute()
            .left(px(left + x * scale_x))
            .top(px(top + y * scale_y))
            .w(px(w * scale_x))
            .h(px(h * scale_y))
            .bg(gpui::rgba(0x3875d788))
    }));
    if overlay {
        let painter = crate::text::ParagraphPainter::new(paragraph, width, height, prepared);
        let parts = (
            painter,
            gpui::point(px(left), px(top)),
            gpui::size(px(width), px(height)),
        );
        return (element, Some(parts));
    }
    (
        element.child(
            crate::text::paragraph_element(paragraph, width, height, prepared)
                .absolute()
                .left(px(left))
                .top(px(top)),
        ),
        None,
    )
}

/// Paints the selection, the composition underline and the caret over the
/// text, and wires the input method and the drag selection to the element.
///
/// Every rectangle comes from [`InputLayout`], the layout the clicks and the
/// arrows read, so what is painted is where the next key press acts.
pub(crate) fn caret_canvas(
    node: &RNNode,
    element: Div,
    input: Entity<RNBoundaryView>,
    scale: (f32, f32),
) -> Div {
    let (scale_x, scale_y) = scale;
    let state = node.input();
    let focus = node.focus_handle.clone();
    let insets = node.view.content_insets;
    let content_width = (node.frame.w - insets.left - insets.right).max(0.0);
    let layout = InputLayout::of(node);
    let selection_rects = layout
        .as_ref()
        .filter(|_| !state.selection.is_empty())
        .map(|layout| layout.range_rects(&state.selection, content_width))
        .unwrap_or_default();
    let marked_rects = layout
        .as_ref()
        .zip(state.marked.as_ref())
        .map(|(layout, marked)| layout.range_rects(marked, 0.0))
        .unwrap_or_default();
    let caret = layout
        .as_ref()
        .filter(|_| state.caret_visible && !state.caret_hidden && state.editable)
        .map(|layout| layout.caret(state.caret_place()));
    let caret_color = if state.selection_color == 0 {
        state.text_color
    } else {
        state.selection_color
    };
    let text_color = state.text_color;
    let editable = state.editable;
    let dragging = state.dragging;
    let (text_x, text_y) = crate::builtins::textinput::input::text_origin(node);
    let at = move |bounds: gpui::Bounds<gpui::Pixels>, rect: RectF| gpui::Bounds {
        origin: bounds.origin
            + gpui::point(
                px((text_x + rect.x) * scale_x),
                px((text_y + rect.y) * scale_y),
            ),
        size: gpui::size(px(rect.w * scale_x), px(rect.h * scale_y)),
    };
    element.child(
        div().absolute().top_0().left_0().size_full().child(
            gpui::canvas(
                |_bounds, _window, _cx| (),
                move |bounds, _state, window, cx| {
                    let content_box = gpui::Bounds {
                        origin: bounds.origin
                            + gpui::point(px(insets.left * scale_x), px(insets.top * scale_y)),
                        size: gpui::size(
                            (bounds.size.width - px((insets.left + insets.right) * scale_x))
                                .max(px(0.0)),
                            (bounds.size.height - px((insets.top + insets.bottom) * scale_y))
                                .max(px(0.0)),
                        ),
                    };
                    window.with_content_mask(
                        Some(gpui::ContentMask {
                            bounds: content_box,
                        }),
                        |window| {
                            if !focus.as_ref().is_some_and(|f| f.is_focused(window)) {
                                return;
                            }
                            for rect in &selection_rects {
                                window.paint_quad(gpui::fill(
                                    at(bounds, *rect),
                                    gpui::rgba(0x3875d788),
                                ));
                            }
                            for rect in &marked_rects {
                                let row = at(bounds, *rect);
                                let thickness = px(scale_y.max(1.0));
                                window.paint_quad(gpui::fill(
                                    gpui::Bounds {
                                        origin: row.origin
                                            + gpui::point(px(0.0), row.size.height - thickness),
                                        size: gpui::size(row.size.width, thickness),
                                    },
                                    crate::style::color(text_color),
                                ));
                            }
                            if let Some(caret) = caret {
                                let rect = RectF {
                                    w: scale_x.max(1.0) / scale_x,
                                    ..caret
                                };
                                window.paint_quad(gpui::fill(
                                    at(bounds, rect),
                                    crate::style::color(caret_color),
                                ));
                            }
                        },
                    );
                    if editable {
                        if let Some(focus) = focus.as_ref() {
                            window.handle_input(
                                focus,
                                gpui::ElementInputHandler::new(bounds, input.clone()),
                                cx,
                            );
                        }
                    }
                    if dragging {
                        follow_drag(window, input.clone());
                    }
                },
            )
            .size_full(),
        ),
    )
}

/// While a press that began in the text is held, the pointer drives the
/// selection wherever it goes: the hover-gated listeners of the view never see
/// it once it leaves.
fn follow_drag(window: &mut Window, input: Entity<RNBoundaryView>) {
    let moved = input.clone();
    window.on_mouse_event(move |event: &gpui::MouseMoveEvent, phase, window, cx| {
        if phase != gpui::DispatchPhase::Capture {
            return;
        }
        let (tree, tag) = {
            let b = moved.read(cx);
            (b.tree.clone(), b.tag)
        };
        if event.pressed_button == Some(gpui::MouseButton::Left) {
            crate::builtins::textinput::input::extend_selection_by_tag(
                &tree,
                tag,
                event.position,
                window,
                cx,
            );
        } else if let Some(node) = tree.borrow_mut().nodes.get_mut(&tag) {
            crate::builtins::textinput::input::end_selection(node);
        }
    });
    window.on_mouse_event(move |event: &gpui::MouseUpEvent, phase, _window, cx| {
        if phase == gpui::DispatchPhase::Capture && event.button == gpui::MouseButton::Left {
            let (tree, tag) = {
                let b = input.read(cx);
                (b.tree.clone(), b.tag)
            };
            if let Some(node) = tree.borrow_mut().nodes.get_mut(&tag) {
                crate::builtins::textinput::input::end_selection(node);
            };
        }
    });
}
