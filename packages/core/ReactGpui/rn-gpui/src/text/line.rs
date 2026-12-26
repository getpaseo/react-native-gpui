//! The hard lines of a shaped paragraph, whatever laid them out.
//!
//! A paragraph whose runs share a font size is shaped and wrapped by GPUI as
//! `WrappedLine`s. One with several sizes is laid out by `flow`. Both answer the
//! same questions, so the paragraph never asks which it holds.

use super::{device_scale, flow::FlowLine};
use gpui::{point, px, App, Bounds, Pixels, ShapedRun, TextAlign, WrappedLine};
use rn_gpui_sys::ffi::AttachmentFlat;
use std::ops::Range;

/// A visual row of a hard line, as `onTextLayout` reports it.
pub(super) struct Row {
    pub text: String,
    pub x: f32,
    /// From the top of the hard line.
    pub y: f32,
    pub width: f32,
    pub height: f32,
    pub ascent: f32,
    pub descent: f32,
}

/// A visual row of a hard line as a text input reads it: its bytes, and where
/// it sits from the top of the line.
pub(super) struct RowSpan {
    pub range: Range<usize>,
    pub top: f32,
    pub height: f32,
}

/// The unrounded `(ascent, descent)` of `font` at `font_size`.
pub(super) fn font_extent(
    fonts: &gpui::TextSystem,
    font: &gpui::Font,
    font_size: f32,
) -> (f32, f32) {
    let id = fonts.resolve_font(font);
    let size = px(font_size);
    (
        f32::from(fonts.ascent(id, size)),
        f32::from(fonts.descent(id, size)).abs(),
    )
}

/// The ascent and descent of the tallest font a shaped line uses, fallback
/// fonts included and emoji left out, unrounded. Both are positive: a text
/// system may report a line's descent below zero.
pub(super) fn content_extent(
    fonts: &gpui::TextSystem,
    ascent: Pixels,
    descent: Pixels,
    runs: &[ShapedRun],
    font_size: f32,
) -> (f32, f32) {
    let (mut ascent, mut descent) = (f32::from(ascent), f32::from(descent).abs());
    for run in runs {
        if run.glyphs.iter().all(|glyph| glyph.is_emoji) {
            continue;
        }
        let size = px(font_size);
        ascent = ascent.max(f32::from(fonts.ascent(run.font_id, size)));
        descent = descent.max(f32::from(fonts.descent(run.font_id, size)).abs());
    }
    (ascent, descent)
}

/// Where a browser puts the baseline in a line box of `height`: the ascent and
/// descent each rounded to whole device pixels and the half leading rounded
/// down to one, added above the ascent.
pub(super) fn browser_baseline(height: f32, ascent: f32, descent: f32) -> f32 {
    let scale = device_scale();
    let (ascent, descent) = ((ascent * scale).round(), (descent * scale).round());
    (ascent + ((height * scale - ascent - descent) / 2.0).floor()) / scale
}

/// The height of a line with no `lineHeight`: its font's ascent and descent
/// each rounded to whole device pixels.
pub(super) fn natural_line_height(ascent: f32, descent: f32) -> f32 {
    let scale = device_scale();
    (((ascent * scale).round() + (descent * scale).round()) / scale).max(1.0)
}

pub(super) enum ParagraphLine {
    Wrapped(WrappedRows),
    Flow(FlowLine),
}

impl ParagraphLine {
    /// Length of the line's text in bytes.
    pub(super) fn len(&self) -> usize {
        match self {
            Self::Wrapped(line) => line.line.len(),
            Self::Flow(line) => line.len(),
        }
    }

    pub(super) fn row_count(&self) -> usize {
        match self {
            Self::Wrapped(line) => line.line.wrap_boundaries.len() + 1,
            Self::Flow(line) => line.row_count(),
        }
    }

    pub(super) fn height(&self) -> f32 {
        match self {
            Self::Wrapped(line) => line.line_height * self.row_count() as f32,
            Self::Flow(line) => line.height(),
        }
    }

    pub(super) fn width(&self) -> f32 {
        match self {
            Self::Wrapped(line) => f32::from(line.line.width()),
            Self::Flow(line) => line.width(),
        }
    }

    /// Approximate heap and inline bytes kept by this shaped line.
    pub(super) fn approx_bytes(&self) -> usize {
        match self {
            Self::Wrapped(line) => line.approx_bytes(),
            Self::Flow(line) => line.approx_bytes(),
        }
    }

    pub(super) fn rows(&self) -> Vec<Row> {
        match self {
            Self::Wrapped(line) => line.rows(),
            Self::Flow(line) => line.rows(),
        }
    }

    /// The visual rows, as byte ranges of the line.
    pub(super) fn row_spans(&self) -> Vec<RowSpan> {
        match self {
            Self::Wrapped(line) => line.row_spans(),
            Self::Flow(line) => line.row_spans(),
        }
    }

    /// How far right of the left edge of `row` byte `offset` of the line sits;
    /// an offset outside the row is held to its ends.
    pub(super) fn x_in_row(&self, row: usize, offset: usize) -> f32 {
        match self {
            Self::Wrapped(line) => line.x_in_row(row, offset),
            Self::Flow(line) => line.x_in_row(row, offset),
        }
    }

    /// The byte offset of the line closest to `x`, measured from the left edge of `row`.
    pub(super) fn closest_in_row(&self, row: usize, x: f32) -> usize {
        match self {
            Self::Wrapped(line) => line.closest_in_row(row, x),
            Self::Flow(line) => line.closest_in_row(row, x),
        }
    }

    /// The byte offset closest to `(x, y)`, measured from the line's top-left corner.
    pub(super) fn closest_index(&self, x: f32, y: f32) -> usize {
        match self {
            Self::Wrapped(line) => line.closest_index(x, y),
            Self::Flow(line) => line.closest_index(x, y),
        }
    }

    /// The rectangles `(x, y, width, height)` bytes `from..to` cover, from the
    /// line's top, row by row. `newline` is whether the selection runs on past
    /// the line's end, and `paragraph_width` how far a row that continues reaches.
    pub(super) fn range_rects(
        &self,
        from: usize,
        to: usize,
        newline: bool,
        paragraph_width: f32,
    ) -> Vec<(f32, f32, f32, f32)> {
        match self {
            Self::Wrapped(line) => line.range_rects(from, to, newline, paragraph_width),
            Self::Flow(line) => line.range_rects(from, to, newline, paragraph_width),
        }
    }

    /// Collects visible inline attachment frames on this line.
    pub(super) fn collect_attachments(
        &self,
        line_top: f32,
        align: TextAlign,
        container_width: f32,
        out: &mut [AttachmentFlat],
    ) {
        if let Self::Flow(line) = self {
            line.collect_attachments(line_top, align, container_width, out);
        }
    }

    /// Paints the line with its top-left corner at `origin`, aligned within `bounds`.
    pub(super) fn paint(
        &self,
        origin: gpui::Point<Pixels>,
        align: TextAlign,
        bounds: Bounds<Pixels>,
        window: &mut gpui::Window,
        cx: &mut App,
    ) {
        match self {
            Self::Wrapped(line) => line.paint(origin, align, bounds, window, cx),
            Self::Flow(line) => line.paint(origin, align, bounds, window, cx),
        }
    }
}

/// Approximate heap and inline bytes retained by a single GPUI `WrappedLine`.
pub(super) fn wrapped_line_bytes(line: &WrappedLine, decoration_runs: usize) -> usize {
    let layout = &line.unwrapped_layout;
    let glyphs: usize = layout.runs.iter().map(|run| run.glyphs.len()).sum();
    let wrap_heap = if line.wrap_boundaries.len() > 1 {
        line.wrap_boundaries.len() * std::mem::size_of::<gpui::WrapBoundary>()
    } else {
        0
    };
    std::mem::size_of::<WrappedLine>()
        + line.text.len()
        + std::mem::size_of::<gpui::WrappedLineLayout>()
        + std::mem::size_of::<gpui::LineLayout>()
        + layout.runs.len() * std::mem::size_of::<gpui::ShapedRun>()
        + glyphs * std::mem::size_of::<gpui::ShapedGlyph>()
        + wrap_heap
        + decoration_runs * std::mem::size_of::<gpui::DecorationRun>()
}

/// A hard line GPUI shaped and wrapped at one font size.
pub(super) struct WrappedRows {
    pub line: WrappedLine,
    pub line_height: f32,
    /// The ascent and descent of the tallest font the line uses, unrounded.
    pub extent: (f32, f32),
    pub decoration_runs: usize,
}

impl WrappedRows {
    pub(super) fn approx_bytes(&self) -> usize {
        std::mem::size_of::<Self>().saturating_sub(std::mem::size_of::<WrappedLine>())
            + wrapped_line_bytes(&self.line, self.decoration_runs)
    }

    fn rows(&self) -> Vec<Row> {
        let line = &self.line;
        let lh = px(self.line_height);
        let count = line.wrap_boundaries.len() + 1;
        let starts: Vec<usize> = (0..count)
            .map(|row| {
                if row == 0 {
                    return 0;
                }
                let probe = point(px(0.0), lh * row as f32 + lh * 0.5);
                line.closest_index_for_position(probe, lh)
                    .unwrap_or_else(|nearest| nearest)
                    .min(line.len())
            })
            .collect();
        let (ascent, descent) = if line.runs().is_empty() {
            self.extent
        } else {
            (f32::from(line.ascent()), f32::from(line.descent()).abs())
        };
        starts
            .iter()
            .enumerate()
            .map(|(row, start)| {
                let end = starts.get(row + 1).copied().unwrap_or_else(|| line.len());
                let from = f32::from(line.position_for_index(*start, lh).unwrap_or_default().x);
                let to = f32::from(line.position_for_index(end, lh).unwrap_or_default().x);
                Row {
                    text: line.text.get(*start..end).unwrap_or_default().to_string(),
                    x: from,
                    y: row as f32 * self.line_height,
                    width: if row + 1 == count {
                        f32::from(line.width()) - from
                    } else {
                        (to - from).max(0.0)
                    },
                    height: self.line_height,
                    ascent,
                    descent,
                }
            })
            .collect()
    }

    /// Where each visual row starts, as a byte offset of the line.
    fn row_starts(&self) -> Vec<usize> {
        let layout = &self.line.unwrapped_layout;
        std::iter::once(0)
            .chain(
                self.line
                    .wrap_boundaries
                    .iter()
                    .map(|boundary| layout.runs[boundary.run_ix].glyphs[boundary.glyph_ix].index),
            )
            .collect()
    }

    fn row_range(&self, row: usize) -> Range<usize> {
        let starts = self.row_starts();
        let start = starts[row];
        start..starts.get(row + 1).copied().unwrap_or(self.line.len())
    }

    fn row_spans(&self) -> Vec<RowSpan> {
        (0..self.line.wrap_boundaries.len() + 1)
            .map(|row| RowSpan {
                range: self.row_range(row),
                top: row as f32 * self.line_height,
                height: self.line_height,
            })
            .collect()
    }

    fn x_in_row(&self, row: usize, offset: usize) -> f32 {
        let range = self.row_range(row);
        let layout = &self.line.unwrapped_layout;
        f32::from(
            layout.x_for_index(offset.clamp(range.start, range.end))
                - layout.x_for_index(range.start),
        )
    }

    fn closest_in_row(&self, row: usize, x: f32) -> usize {
        let layout = &self.line.unwrapped_layout;
        let origin = layout.x_for_index(self.row_range(row).start);
        layout.closest_index_for_x(origin + px(x.max(0.0)))
    }

    fn closest_index(&self, x: f32, y: f32) -> usize {
        // A point past the last row has no closest glyph; the end of the line
        // is the answer, so keep it inside the last row.
        let height = self.line_height * (self.line.wrap_boundaries.len() + 1) as f32;
        let y = y.clamp(0.0, height - 0.01);
        self.line
            .closest_index_for_position(point(px(x), px(y)), px(self.line_height))
            .unwrap_or_else(|nearest| nearest)
            .min(self.line.len())
    }

    fn range_rects(
        &self,
        from: usize,
        to: usize,
        newline: bool,
        paragraph_width: f32,
    ) -> Vec<(f32, f32, f32, f32)> {
        let line = &self.line;
        let line_height = self.line_height;
        let rows = line.wrap_boundaries.len() + 1;
        let lh = px(line_height);
        let a = line.position_for_index(from, lh).unwrap_or_default();
        let b = line.position_for_index(to, lh).unwrap_or_default();
        let row_a = (f32::from(a.y) / line_height).floor() as usize;
        let row_b = (f32::from(b.y) / line_height).floor() as usize;
        let mut rects = Vec::new();
        for row in row_a..=row_b.min(rows - 1) {
            let x0 = if row == row_a { f32::from(a.x) } else { 0.0 };
            let x1 = if row == row_b && !newline {
                f32::from(b.x)
            } else if row == row_b {
                f32::from(b.x).max(paragraph_width) + 4.0
            } else {
                paragraph_width.max(f32::from(a.x))
            };
            if x1 > x0 {
                rects.push((x0, row as f32 * line_height, x1 - x0, line_height));
            }
        }
        rects
    }

    /// How far to move the line so its baseline sits where a browser puts it.
    /// gpui centres the unrounded metrics instead.
    fn baseline_correction(&self) -> f32 {
        let (own_ascent, own_descent) = (
            f32::from(self.line.ascent()),
            f32::from(self.line.descent()),
        );
        let gpui = (self.line_height - own_ascent - own_descent) / 2.0 + own_ascent;
        browser_baseline(self.line_height, self.extent.0, self.extent.1) - gpui
    }

    /// Where a highlight behind a run starts, relative to the top of its line: a
    /// browser paints it over the font's content area, which the line's leading
    /// centres in the line box. A line that wraps keeps GPUI's whole-line-tall
    /// rectangle, which steps with the line height.
    fn background_top(&self) -> f32 {
        if !self.line.wrap_boundaries.is_empty() {
            return 0.0;
        }
        let scale = device_scale();
        let content = (self.extent.0 * scale).round() + (self.extent.1 * scale).round();
        ((self.line_height * scale - content) / 2.0).floor() / scale
    }

    fn background_height(&self) -> f32 {
        if !self.line.wrap_boundaries.is_empty() {
            return self.line_height;
        }
        let scale = device_scale();
        ((self.extent.0 * scale).round() + (self.extent.1 * scale).round()) / scale
    }

    fn paint(
        &self,
        origin: gpui::Point<Pixels>,
        align: TextAlign,
        bounds: Bounds<Pixels>,
        window: &mut gpui::Window,
        cx: &mut App,
    ) {
        let baseline = point(origin.x, origin.y + px(self.baseline_correction()));
        let _ = self.line.paint_background(
            point(origin.x, origin.y + px(self.background_top())),
            px(self.background_height()),
            align,
            Some(bounds),
            window,
            cx,
        );
        if self
            .line
            .paint(
                baseline,
                px(self.line_height),
                align,
                Some(bounds),
                window,
                cx,
            )
            .is_err()
        {
            log::error!("failed to paint a shaped React Native text line");
        }
    }
}
