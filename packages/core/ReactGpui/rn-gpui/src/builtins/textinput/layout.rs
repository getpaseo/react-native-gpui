//! Where the text of a `TextInput` sits on screen, in the input's own units
//! (not yet scaled by its transform) and measured from the top left of its
//! content box before any scrolling.
//!
//! The caret, the selection, the composition underline, a click, a vertical
//! arrow and the content size all read this one layout, so they agree about
//! where a wrapped line breaks.

use super::input::input_line_height;
use super::text_nav::snap_to_grapheme;
use crate::node_view::RNNode;
use crate::text::{CaretPlace, TextGeometry};
use rn_gpui_sys::ffi::RectF;
use std::ops::Range;

pub(crate) struct InputLayout {
    geometry: TextGeometry,
}

impl InputLayout {
    /// The layout of the input's current text. A multiline input wraps at the
    /// width of its content box; a single-line input does not wrap.
    pub(crate) fn of(node: &RNNode) -> Option<Self> {
        let input = node.input();
        let mut paragraph = node.paragraph.as_deref().cloned()?;
        paragraph.fragments.truncate(1);
        paragraph.max_lines = 0;
        paragraph.ellipsize = 0;
        let fragment = paragraph.fragments.first_mut()?;
        fragment.text.clone_from(&input.text);
        let insets = node.view.content_insets;
        let width = if input.multiline {
            (node.frame.w - insets.left - insets.right).max(0.0)
        } else {
            0.0
        };
        let geometry = TextGeometry::shape(&paragraph, width, input_line_height(node))?;
        Some(Self { geometry })
    }

    pub(crate) fn height(&self) -> f32 {
        self.geometry.height()
    }

    /// The width of the widest row.
    pub(crate) fn natural_width(&self) -> f32 {
        self.geometry
            .rows()
            .iter()
            .enumerate()
            .map(|(index, row)| self.geometry.x_in_row(index, row.end))
            .fold(0.0, f32::max)
    }

    /// The caret at `place`: zero wide, as tall as its row.
    pub(crate) fn caret(&self, place: CaretPlace) -> RectF {
        let index = self.geometry.row_of(place);
        let row = self.geometry.rows()[index];
        RectF {
            x: self.geometry.x_in_row(index, place.offset),
            y: row.top,
            w: 0.0,
            h: row.height,
        }
    }

    /// The rectangles `range` covers, one per row. A range that runs past the
    /// end of a line covers its newline too, out to `line_end_x`.
    pub(crate) fn range_rects(&self, range: &Range<usize>, line_end_x: f32) -> Vec<RectF> {
        let mut rects = Vec::new();
        for (index, row) in self.geometry.rows().iter().enumerate() {
            if range.start > row.end || range.end < row.start {
                continue;
            }
            let start = range.start.max(row.start);
            let end = range.end.min(row.end);
            let covers_newline = row.ends_line && range.end > row.end;
            if start >= end && !covers_newline {
                continue;
            }
            let x0 = self.geometry.x_in_row(index, start);
            let mut x1 = self.geometry.x_in_row(index, end);
            if covers_newline {
                x1 = x1.max(line_end_x);
            }
            rects.push(RectF {
                x: x0,
                y: row.top,
                w: (x1 - x0).max(1.0),
                h: row.height,
            });
        }
        rects
    }

    /// The place under a point of the content box; past an edge is that edge.
    pub(crate) fn place_at(&self, text: &str, x: f32, y: f32) -> CaretPlace {
        let row = self.geometry.row_at_y(y);
        let place = self.geometry.place_at_x(row, x);
        let offset = snap_to_grapheme(text, place.offset);
        CaretPlace {
            offset,
            upstream: place.upstream && offset == place.offset,
        }
    }

    /// The start of the row holding `place`.
    pub(crate) fn row_start(&self, place: CaretPlace) -> CaretPlace {
        let row = self.geometry.rows()[self.geometry.row_of(place)];
        CaretPlace {
            offset: row.start,
            upstream: false,
        }
    }

    /// The end of the row holding `place`. At a soft wrap that is the end of the
    /// row, not the start of the next.
    pub(crate) fn row_end(&self, place: CaretPlace) -> CaretPlace {
        let row = self.geometry.rows()[self.geometry.row_of(place)];
        CaretPlace {
            offset: row.end,
            upstream: !row.ends_line,
        }
    }

    /// The place one row above or below `place`, in column `goal_x`. Above the
    /// first row is the start of the text, below the last the end.
    pub(crate) fn row_step(
        &self,
        place: CaretPlace,
        goal_x: f32,
        forward: bool,
        text_len: usize,
    ) -> CaretPlace {
        let row = self.geometry.row_of(place);
        let target = if forward {
            row + 1
        } else {
            match row.checked_sub(1) {
                Some(target) => target,
                None => return CaretPlace::default(),
            }
        };
        if target >= self.geometry.rows().len() {
            return CaretPlace {
                offset: text_len,
                upstream: false,
            };
        }
        self.geometry.place_at_x(target, goal_x)
    }
}
