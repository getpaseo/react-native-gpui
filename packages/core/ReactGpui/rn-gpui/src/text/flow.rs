//! Lines whose runs are set at different font sizes.
//!
//! GPUI shapes and wraps a line at one font size. A paragraph with an inline
//! run at another size (code in a paragraph, a nested `<Text style={{ fontSize }}>`)
//! is laid out here instead: each stretch of one size is shaped on its own,
//! rows are broken across the stretches, and the pieces of a row sit on one
//! baseline.

use super::{
    device_scale,
    line::{browser_baseline, content_extent, font_extent, natural_line_height, Row, RowSpan},
    ROUNDING_SLACK,
};
use gpui::{point, px, Bounds, Pixels, ShapedLine, SharedString, TextAlign, TextRun};
use rn_gpui_sys::ffi::AttachmentFlat;
use std::ops::Range;

/// Measured dimensions of an inline attachment (e.g. a `<View>` inside `<Text>`).
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct AttachmentBox {
    pub index: usize,
    pub width: f32,
    pub height: f32,
}

/// What a run asks for besides its font: the size it is shaped at, the line
/// height it wants (zero for none), and optional inline attachment geometry.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct RunBox {
    pub size: f32,
    pub line_height: f32,
    pub attachment: Option<AttachmentBox>,
}

/// Whether the runs need `FlowLine` layout (inline attachments or mixed font sizes).
pub(super) fn needs_flow(boxes: &[RunBox]) -> bool {
    boxes.iter().any(|b| b.attachment.is_some())
        || boxes.first().is_some_and(|first| {
            boxes
                .iter()
                .any(|b| b.size.to_bits() != first.size.to_bits())
        })
}

/// One hard line of a paragraph, laid out as rows of pieces.
pub(super) struct FlowLine {
    text: SharedString,
    rows: Vec<FlowRow>,
    width: f32,
}

struct FlowRow {
    /// Byte range of the hard line the row shows.
    range: Range<usize>,
    top: f32,
    height: f32,
    /// Distance from the row's top to the baseline its pieces share.
    baseline: f32,
    ascent: f32,
    descent: f32,
    /// The width of what is drawn, trailing spaces left out.
    visible_width: f32,
    pieces: Vec<Piece>,
}

struct Piece {
    /// Byte offset of the piece in the hard line.
    start: usize,
    x: f32,
    kind: PieceKind,
}

enum PieceKind {
    Text {
        line: ShapedLine,
        ascent: f32,
        descent: f32,
    },
    Attachment {
        index: usize,
        byte_len: usize,
        width: f32,
        height: f32,
    },
}

impl Piece {
    fn x_for_offset(&self, local: usize) -> f32 {
        match &self.kind {
            PieceKind::Text { line, .. } => f32::from(line.x_for_index(local)),
            PieceKind::Attachment { width, .. } => {
                if local == 0 {
                    0.0
                } else {
                    *width
                }
            }
        }
    }

    /// The character boundary, in bytes from the piece's start, nearest to `x`.
    /// GPUI's own search never offers the end of the last glyph's left half.
    fn closest_boundary(&self, x: f32) -> usize {
        match &self.kind {
            PieceKind::Text { line, .. } => {
                let text: &str = &line.text;
                text.char_indices()
                    .map(|(ix, _)| ix)
                    .chain([text.len()])
                    .min_by(|a, b| {
                        let (a, b) = (
                            (f32::from(line.x_for_index(*a)) - x).abs(),
                            (f32::from(line.x_for_index(*b)) - x).abs(),
                        );
                        a.total_cmp(&b)
                    })
                    .unwrap_or(0)
            }
            PieceKind::Attachment {
                byte_len, width, ..
            } => {
                if x < *width * 0.5 {
                    0
                } else {
                    *byte_len
                }
            }
        }
    }
}

/// A stretch of runs set at one size (shaped as a whole) or an inline attachment box.
enum Stretch {
    Text {
        range: Range<usize>,
        line: ShapedLine,
        ascent: f32,
        descent: f32,
        line_height: f32,
    },
    Attachment {
        range: Range<usize>,
        index: usize,
        width: f32,
        height: f32,
        line_height: f32,
    },
}

/// What laying out a paragraph needs from the text system.
pub(super) struct Shaper<'a> {
    pub window_text: &'a gpui::WindowTextSystem,
    pub fonts: &'a gpui::TextSystem,
    /// The line height every run without its own takes, if the paragraph has one.
    pub inherited_line_height: Option<f32>,
}

impl Shaper<'_> {
    /// The paragraph laid out at `width`, and whether horizontal truncation
    /// should fill `width`. A cut paragraph ends in an ellipsis when `ellipsis` is set.
    pub(super) fn paragraph(
        &self,
        text: &str,
        runs: &[TextRun],
        boxes: &[RunBox],
        width: Option<f32>,
        max_lines: usize,
        ellipsis: bool,
    ) -> (Vec<FlowLine>, bool) {
        if max_lines == 0 || text.is_empty() {
            return (self.lines(text, runs, boxes, width), false);
        }
        let roomy = self.lines(text, runs, boxes, width.map(|w| w + ROUNDING_SLACK));
        if row_total(&roomy) <= max_lines {
            return (roomy, false);
        }
        let tight = width.map(|w| self.lines(text, runs, boxes, Some(w)));
        let reference = tight.as_deref().unwrap_or(&roomy);
        let has_soft_wrap = reference.iter().any(|line| line.row_count() > 1);
        let mut end = row_end(reference, max_lines);
        let mut trimmed_for_width = false;
        loop {
            let (kept_text, kept_runs, kept_boxes) = cut(text, runs, boxes, end, ellipsis);
            let lines = self.lines(&kept_text, &kept_runs, &kept_boxes, width);
            if row_total(&lines) <= max_lines || end == 0 {
                let fills_width = width.is_some() && (has_soft_wrap || trimmed_for_width);
                return (lines, fills_width);
            }
            trimmed_for_width = true;
            end = text[..end]
                .char_indices()
                .next_back()
                .map_or(0, |(ix, _)| ix);
        }
    }

    /// `text` laid out as one `FlowLine` per hard line, rows broken at `wrap_width`.
    fn lines(
        &self,
        text: &str,
        runs: &[TextRun],
        boxes: &[RunBox],
        wrap_width: Option<f32>,
    ) -> Vec<FlowLine> {
        let mut lines = Vec::new();
        let mut run_ix = 0;
        let mut left_in_run = runs.first().map_or(0, |run| run.len);
        for line_text in text.split('\n') {
            let mut spans: Vec<(TextRun, RunBox)> = Vec::new();
            let mut need = line_text.len();
            while need > 0 {
                while left_in_run == 0 && run_ix + 1 < runs.len() {
                    run_ix += 1;
                    left_in_run = runs[run_ix].len;
                }
                let take = need.min(left_in_run);
                if take == 0 {
                    break;
                }
                let mut run = runs[run_ix].clone();
                run.len = take;
                spans.push((run, boxes[run_ix]));
                left_in_run -= take;
                need -= take;
            }
            let blank = boxes
                .get(run_ix)
                .zip(runs.get(run_ix))
                .map(|(b, run)| (*b, run.font.clone()));
            lines.push(self.line(line_text, &spans, blank, wrap_width));
            // The newline between two hard lines belongs to the run it is in.
            while left_in_run == 0 && run_ix + 1 < runs.len() {
                run_ix += 1;
                left_in_run = runs[run_ix].len;
            }
            left_in_run = left_in_run.saturating_sub(1);
        }
        lines
    }

    fn line(
        &self,
        text: &str,
        spans: &[(TextRun, RunBox)],
        blank: Option<(RunBox, gpui::Font)>,
        wrap_width: Option<f32>,
    ) -> FlowLine {
        let stretches = self.stretches(text, spans);
        let units = measure_units(text, &stretches);
        let mut rows = Vec::new();
        let mut top = 0.0f32;
        let mut total = 0.0f32;
        for unit_range in break_rows(&units, wrap_width) {
            let start = units.get(unit_range.start).map_or(text.len(), |u| u.byte);
            let end = units.get(unit_range.end).map_or(text.len(), |u| u.byte);
            let trailing: f32 = units[unit_range.clone()]
                .iter()
                .rev()
                .take_while(|unit| unit.space)
                .map(|unit| unit.advance)
                .sum();
            let mut row = self.row(&stretches, start..end, top, blank.as_ref());
            row.visible_width = (row.visible_width - trailing).max(0.0);
            top += row.height;
            total += units[unit_range]
                .iter()
                .map(|unit| unit.advance)
                .sum::<f32>();
            rows.push(row);
        }
        FlowLine {
            text: SharedString::from(text.to_owned()),
            rows,
            width: wrap_width.map_or(total, |limit| limit.min(total)),
        }
    }

    /// The maximal stretches of `spans` set at one size (shaped whole), interleaved
    /// with atomic inline attachment boxes.
    fn stretches(&self, text: &str, spans: &[(TextRun, RunBox)]) -> Vec<Stretch> {
        enum Pending {
            Text {
                range: Range<usize>,
                size: f32,
                line_height: f32,
                runs: Vec<TextRun>,
            },
            Attachment {
                range: Range<usize>,
                attachment: AttachmentBox,
                line_height: f32,
            },
        }
        let mut stretches: Vec<Pending> = Vec::new();
        let mut offset = 0;
        for (run, run_box) in spans {
            if let Some(attachment) = run_box.attachment {
                stretches.push(Pending::Attachment {
                    range: offset..offset + run.len,
                    attachment,
                    line_height: run_box.line_height,
                });
            } else {
                match stretches.last_mut() {
                    Some(Pending::Text {
                        range,
                        size,
                        line_height,
                        runs,
                    }) if size.to_bits() == run_box.size.to_bits() => {
                        range.end += run.len;
                        *line_height = line_height.max(run_box.line_height);
                        runs.push(run.clone());
                    }
                    _ => stretches.push(Pending::Text {
                        range: offset..offset + run.len,
                        size: run_box.size,
                        line_height: run_box.line_height,
                        runs: vec![run.clone()],
                    }),
                }
            }
            offset += run.len;
        }
        stretches
            .into_iter()
            .map(|pending| match pending {
                Pending::Text {
                    range,
                    size,
                    line_height,
                    runs,
                } => {
                    let line = self.window_text.shape_line(
                        SharedString::from(text[range.clone()].to_owned()),
                        px(size),
                        &runs,
                        None,
                    );
                    let (ascent, descent) =
                        content_extent(self.fonts, line.ascent, line.descent, &line.runs, size);
                    Stretch::Text {
                        range,
                        line,
                        ascent,
                        descent,
                        line_height,
                    }
                }
                Pending::Attachment {
                    range,
                    attachment,
                    line_height,
                } => Stretch::Attachment {
                    range,
                    index: attachment.index,
                    width: attachment.width,
                    height: attachment.height,
                    line_height,
                },
            })
            .collect()
    }

    fn row(
        &self,
        stretches: &[Stretch],
        range: Range<usize>,
        top: f32,
        blank: Option<&(RunBox, gpui::Font)>,
    ) -> FlowRow {
        let mut pieces = Vec::new();
        let mut x = 0.0f32;
        let mut has_text = false;
        let mut has_attachment = false;
        let mut has_explicit_line_height = false;
        let (mut text_ascent, mut text_descent) = (0.0f32, 0.0f32);
        let mut max_attachment_height = 0.0f32;
        let mut line_height = 0.0f32;
        for stretch in stretches {
            match stretch {
                Stretch::Text {
                    range: stretch_range,
                    line: stretch_line,
                    ascent: stretch_ascent,
                    descent: stretch_descent,
                    line_height: stretch_lh,
                } => {
                    let start = range.start.max(stretch_range.start);
                    let end = range.end.min(stretch_range.end);
                    if start >= end {
                        continue;
                    }
                    let mut line = stretch_line.clone();
                    if end < stretch_range.end {
                        line = line.split_at(end - stretch_range.start).0;
                    }
                    if start > stretch_range.start {
                        line = line.split_at(start - stretch_range.start).1;
                    }
                    let width = f32::from(line.width());
                    has_text = true;
                    text_ascent = text_ascent.max(*stretch_ascent);
                    text_descent = text_descent.max(*stretch_descent);
                    let explicit = self.explicit_line_height(*stretch_lh);
                    if explicit.is_some() {
                        has_explicit_line_height = true;
                    }
                    line_height =
                        line_height.max(explicit.unwrap_or_else(|| {
                            natural_line_height(*stretch_ascent, *stretch_descent)
                        }));
                    pieces.push(Piece {
                        start,
                        x,
                        kind: PieceKind::Text {
                            line,
                            ascent: *stretch_ascent,
                            descent: *stretch_descent,
                        },
                    });
                    x += width;
                }
                Stretch::Attachment {
                    range: stretch_range,
                    index,
                    width,
                    height,
                    line_height: stretch_lh,
                } => {
                    let start = range.start.max(stretch_range.start);
                    let end = range.end.min(stretch_range.end);
                    if start >= end {
                        continue;
                    }
                    has_attachment = true;
                    max_attachment_height = max_attachment_height.max(*height);
                    if let Some(explicit) = self.explicit_line_height(*stretch_lh) {
                        has_explicit_line_height = true;
                        line_height = line_height.max(explicit);
                    }
                    pieces.push(Piece {
                        start,
                        x,
                        kind: PieceKind::Attachment {
                            index: *index,
                            byte_len: end - start,
                            width: *width,
                            height: *height,
                        },
                    });
                    x += *width;
                }
            }
        }
        let (ascent, descent) = if has_text || has_attachment {
            let ascent = text_ascent.max(max_attachment_height);
            let descent = if has_text { text_descent } else { 0.0 };
            if has_attachment {
                let attachment_needed = max_attachment_height + descent;
                let needed = if has_explicit_line_height {
                    if max_attachment_height > line_height {
                        attachment_needed
                    } else {
                        line_height
                    }
                } else {
                    natural_line_height(ascent, descent).max(attachment_needed)
                };
                line_height = line_height.max(needed);
            }
            (ascent, descent)
        } else if let Some((run_box, font)) = blank {
            let (ascent, descent) = font_extent(self.fonts, font, run_box.size);
            line_height = self.line_height_with(run_box.line_height, ascent, descent);
            (ascent, descent)
        } else {
            (0.0, 0.0)
        };
        let height = line_height.max(1.0);
        let baseline = browser_baseline(height, ascent, descent).max(max_attachment_height);
        FlowRow {
            range,
            top,
            height,
            baseline,
            ascent,
            descent,
            visible_width: x,
            pieces,
        }
    }

    fn explicit_line_height(&self, own: f32) -> Option<f32> {
        [Some(own), self.inherited_line_height]
            .into_iter()
            .flatten()
            .find(|height| height.is_finite() && *height > 0.0)
    }

    fn line_height_with(&self, own: f32, ascent: f32, descent: f32) -> f32 {
        self.explicit_line_height(own)
            .unwrap_or_else(|| natural_line_height(ascent, descent))
    }
}

fn row_total(lines: &[FlowLine]) -> usize {
    lines.iter().map(|line| line.rows.len()).sum()
}

/// The byte offset in the paragraph's text where its `count`-th row ends.
fn row_end(lines: &[FlowLine], count: usize) -> usize {
    let mut base = 0;
    let mut left = count;
    for line in lines {
        if left <= line.rows.len() {
            return base + line.rows[left.saturating_sub(1)].range.end;
        }
        left -= line.rows.len();
        base += line.len() + 1;
    }
    base.saturating_sub(1)
}

/// The text up to `end`, spaces at its end dropped, with the runs that cover it
/// and an ellipsis in the last of them when `ellipsis` is set.
fn cut(
    text: &str,
    runs: &[TextRun],
    boxes: &[RunBox],
    end: usize,
    ellipsis: bool,
) -> (String, Vec<TextRun>, Vec<RunBox>) {
    let mut kept = text[..end].trim_end_matches(' ').to_owned();
    let mut left = kept.len();
    let mut kept_runs = Vec::new();
    let mut kept_boxes = Vec::new();
    for (run, run_box) in runs.iter().zip(boxes) {
        if left == 0 {
            break;
        }
        let take = run.len.min(left);
        if take == 0 {
            continue;
        }
        let mut run = run.clone();
        run.len = take;
        left -= take;
        kept_runs.push(run);
        kept_boxes.push(*run_box);
    }
    if ellipsis {
        kept.push('…');
        let ellipsis_len = '…'.len_utf8();
        if let (Some(last_run), Some(last_box)) = (kept_runs.last_mut(), kept_boxes.last()) {
            if last_box.attachment.is_none() {
                last_run.len += ellipsis_len;
                return (kept, kept_runs, kept_boxes);
            }
        }
        if let Some((template_run, template_box)) = kept_runs
            .last()
            .zip(kept_boxes.last())
            .or_else(|| runs.first().zip(boxes.first()))
        {
            let mut run = template_run.clone();
            run.len = ellipsis_len;
            let mut run_box = *template_box;
            run_box.attachment = None;
            kept_runs.push(run);
            kept_boxes.push(run_box);
        }
    } else if kept_runs.is_empty() {
        if let Some((template_run, template_box)) = runs.first().zip(boxes.first()) {
            let mut run = template_run.clone();
            run.len = 0;
            let mut run_box = *template_box;
            run_box.attachment = None;
            kept_runs.push(run);
            kept_boxes.push(run_box);
        }
    }
    (kept, kept_runs, kept_boxes)
}

/// A character of the line with its advance, measured in the stretch that holds it.
struct MeasuredUnit {
    byte: usize,
    advance: f32,
    space: bool,
    /// Whether a row may begin at this character.
    break_before: bool,
}

fn measure_units(text: &str, stretches: &[Stretch]) -> Vec<MeasuredUnit> {
    let mut units = Vec::with_capacity(text.len());
    let mut prev: Option<char> = None;
    for stretch in stretches {
        match stretch {
            Stretch::Text { range, line, .. } => {
                for (local, ch) in text[range.clone()].char_indices() {
                    let from = line.x_for_index(local);
                    let to = line.x_for_index(local + ch.len_utf8());
                    units.push(MeasuredUnit {
                        byte: range.start + local,
                        advance: f32::from(to - from).max(0.0),
                        space: ch == ' ',
                        break_before: allows_break(prev, ch),
                    });
                    prev = Some(ch);
                }
            }
            Stretch::Attachment { range, width, .. } => {
                units.push(MeasuredUnit {
                    byte: range.start,
                    advance: width.max(0.0),
                    space: false,
                    break_before: allows_break(prev, '\u{FFFC}'),
                });
                prev = Some('\u{FFFC}');
            }
        }
    }
    units
}

/// Whether a row may begin at `ch`: after a space, around an attachment, or inside CJK text.
fn allows_break(prev: Option<char>, ch: char) -> bool {
    let Some(prev) = prev else {
        return false;
    };
    if ch == ' ' {
        return false;
    }
    if prev == ' ' {
        return true;
    }
    if ch == '\u{FFFC}' {
        return !is_opening_punctuation(prev);
    }
    if prev == '\u{FFFC}' {
        return !is_closing_punctuation(ch);
    }
    (is_cjk(prev) || is_cjk(ch)) && !is_closing_punctuation(ch) && !is_opening_punctuation(prev)
}

fn is_cjk(ch: char) -> bool {
    matches!(ch,
        '\u{2E80}'..='\u{9FFF}' | '\u{AC00}'..='\u{D7AF}' | '\u{F900}'..='\u{FAFF}'
        | '\u{FF00}'..='\u{FFEF}' | '\u{20000}'..='\u{2FA1F}')
}

fn is_closing_punctuation(ch: char) -> bool {
    "、。，．：；！？）］｝〉》」』】〕”’ー".contains(ch) || ")]}!?,.:;".contains(ch)
}

fn is_opening_punctuation(ch: char) -> bool {
    "（［｛〈《「『【〔“‘".contains(ch) || "([{".contains(ch)
}

/// The rows a line breaks into at `wrap_width`, as ranges of unit indices.
///
/// A row breaks where the next character would pass the width: at the last
/// place a row may begin if the rest then fits, else before the character that
/// overflows. Spaces hang past the width.
fn break_rows(units: &[MeasuredUnit], wrap_width: Option<f32>) -> Vec<Range<usize>> {
    let Some(limit) = wrap_width else {
        return std::iter::once(0..units.len()).collect();
    };
    let mut rows = Vec::new();
    let mut start = 0;
    let mut width = 0.0f32;
    let mut candidate: Option<(usize, f32)> = None;
    for (ix, unit) in units.iter().enumerate() {
        if unit.break_before && ix > start {
            candidate = Some((ix, width));
        }
        width += unit.advance;
        if !unit.space && width > limit && ix > start {
            let (cut, carried) = match candidate {
                Some((cut, at)) if width - at <= limit => (cut, width - at),
                _ => (ix, unit.advance),
            };
            rows.push(start..cut);
            start = cut;
            width = carried;
            candidate = None;
        }
    }
    rows.push(start..units.len());
    rows
}

impl FlowLine {
    pub(super) fn len(&self) -> usize {
        self.text.len()
    }

    pub(super) fn row_count(&self) -> usize {
        self.rows.len()
    }

    pub(super) fn height(&self) -> f32 {
        self.rows.last().map_or(0.0, |row| row.top + row.height)
    }

    pub(super) fn width(&self) -> f32 {
        self.width
    }

    pub(super) fn approx_bytes(&self) -> usize {
        let rows_bytes: usize = self
            .rows
            .iter()
            .map(|row| {
                let pieces_bytes: usize = row
                    .pieces
                    .iter()
                    .map(|piece| match &piece.kind {
                        PieceKind::Text { line, .. } => {
                            let glyphs: usize = line.runs.iter().map(|run| run.glyphs.len()).sum();
                            std::mem::size_of::<Piece>()
                                + line.text.len()
                                + std::mem::size_of::<gpui::LineLayout>()
                                + line.runs.len() * std::mem::size_of::<gpui::ShapedRun>()
                                + glyphs * std::mem::size_of::<gpui::ShapedGlyph>()
                        }
                        PieceKind::Attachment { .. } => std::mem::size_of::<Piece>(),
                    })
                    .sum();
                std::mem::size_of::<FlowRow>() + pieces_bytes
            })
            .sum();
        std::mem::size_of::<Self>() + self.text.len() + rows_bytes
    }

    pub(super) fn rows(&self) -> Vec<Row> {
        self.rows
            .iter()
            .map(|row| Row {
                text: self.text[row.range.clone()].to_owned(),
                x: 0.0,
                y: row.top,
                width: row.visible_width,
                height: row.height,
                ascent: row.ascent,
                descent: row.descent,
            })
            .collect()
    }

    pub(super) fn row_spans(&self) -> Vec<RowSpan> {
        self.rows
            .iter()
            .map(|row| RowSpan {
                range: row.range.clone(),
                top: row.top,
                height: row.height,
            })
            .collect()
    }

    pub(super) fn x_in_row(&self, row: usize, offset: usize) -> f32 {
        let row = &self.rows[row];
        Self::x_at(row, offset.clamp(row.range.start, row.range.end))
    }

    pub(super) fn closest_in_row(&self, row: usize, x: f32) -> usize {
        Self::closest_in(&self.rows[row], x)
    }

    /// The byte offset closest to a point in the line's box.
    pub(super) fn closest_index(&self, x: f32, y: f32) -> usize {
        let Some(row) = self
            .rows
            .iter()
            .find(|row| y < row.top + row.height)
            .or(self.rows.last())
        else {
            return 0;
        };
        Self::closest_in(row, x)
    }

    fn closest_in(row: &FlowRow, x: f32) -> usize {
        let piece = row
            .pieces
            .iter()
            .rev()
            .find(|piece| piece.x <= x)
            .or(row.pieces.first());
        let Some(piece) = piece else {
            return row.range.start;
        };
        (piece.start + piece.closest_boundary(x - piece.x)).clamp(row.range.start, row.range.end)
    }

    /// Where byte offset `index` falls in `row`, from the row's left edge.
    fn x_at(row: &FlowRow, index: usize) -> f32 {
        row.pieces
            .iter()
            .rev()
            .find(|piece| piece.start <= index)
            .map_or(0.0, |piece| {
                piece.x + piece.x_for_offset(index - piece.start)
            })
    }

    /// The rectangles `(x, y, width, height)`, from the line's top, that bytes
    /// `from..to` cover. `newline` is whether the selection runs on past the
    /// line's end, and `paragraph_width` how far a row that continues reaches.
    pub(super) fn range_rects(
        &self,
        from: usize,
        to: usize,
        newline: bool,
        paragraph_width: f32,
    ) -> Vec<(f32, f32, f32, f32)> {
        let Some(last) = self.rows.len().checked_sub(1) else {
            return Vec::new();
        };
        let row_a = self
            .rows
            .iter()
            .rposition(|row| row.range.start <= from)
            .unwrap_or(0);
        let row_b = self
            .rows
            .iter()
            .position(|row| row.range.end >= to)
            .unwrap_or(last)
            .max(row_a);
        let mut rects = Vec::new();
        for (ix, row) in self.rows.iter().enumerate().take(row_b + 1).skip(row_a) {
            let x0 = if ix == row_a {
                Self::x_at(row, from)
            } else {
                0.0
            };
            let x1 = if ix == row_b && !newline {
                Self::x_at(row, to)
            } else if ix == row_b {
                Self::x_at(row, to).max(paragraph_width) + 4.0
            } else {
                paragraph_width.max(x0)
            };
            if x1 > x0 {
                rects.push((x0, row.top, x1 - x0, row.height));
            }
        }
        rects
    }

    /// Writes the laid-out frame of each visible inline attachment on this line.
    pub(super) fn collect_attachments(
        &self,
        line_top: f32,
        align: TextAlign,
        container_width: f32,
        out: &mut [AttachmentFlat],
    ) {
        for row in &self.rows {
            let spare = (container_width - row.visible_width).max(0.0);
            let shift = match align {
                TextAlign::Left => 0.0,
                TextAlign::Center => spare / 2.0,
                TextAlign::Right => spare,
            };
            for piece in &row.pieces {
                if let PieceKind::Attachment {
                    index,
                    width,
                    height,
                    ..
                } = piece.kind
                {
                    if let Some(slot) = out.get_mut(index) {
                        let y =
                            (line_top + row.top + row.baseline - height).max(line_top + row.top);
                        *slot = AttachmentFlat {
                            x: shift + piece.x,
                            y,
                            width,
                            height,
                            clipped: false,
                        };
                    }
                }
            }
        }
    }

    /// Paints the line with its top-left corner at `origin`; `bounds` is the
    /// box the paragraph aligns within.
    pub(super) fn paint(
        &self,
        origin: gpui::Point<Pixels>,
        align: TextAlign,
        bounds: Bounds<Pixels>,
        window: &mut gpui::Window,
        cx: &mut gpui::App,
    ) {
        let scale = device_scale();
        for row in &self.rows {
            let spare = (f32::from(bounds.size.width) - row.visible_width).max(0.0);
            let shift = match align {
                TextAlign::Left => 0.0,
                TextAlign::Center => spare / 2.0,
                TextAlign::Right => spare,
            };
            let baseline = origin.y + px(row.top + row.baseline);
            for piece in &row.pieces {
                let PieceKind::Text {
                    line,
                    ascent,
                    descent,
                } = &piece.kind
                else {
                    continue;
                };
                let left = origin.x + px(shift + piece.x);
                let content = ((ascent * scale).round() + (descent * scale).round()) / scale;
                let _ = line.paint_background(
                    point(left, baseline - px((ascent * scale).round() / scale)),
                    px(content),
                    TextAlign::Left,
                    None,
                    window,
                    cx,
                );
            }
            for piece in &row.pieces {
                let PieceKind::Text { line, .. } = &piece.kind else {
                    continue;
                };
                let left = origin.x + px(shift + piece.x);
                let (own_ascent, own_descent) = (line.ascent, line.descent);
                if line
                    .paint(
                        point(left, baseline - own_ascent),
                        own_ascent + own_descent,
                        TextAlign::Left,
                        None,
                        window,
                        cx,
                    )
                    .is_err()
                {
                    log::error!("failed to paint a shaped React Native text piece");
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{allows_break, break_rows, MeasuredUnit};

    fn units(text: &str, advance: f32) -> Vec<MeasuredUnit> {
        let mut prev = None;
        text.char_indices()
            .map(|(byte, ch)| {
                let unit = MeasuredUnit {
                    byte,
                    advance,
                    space: ch == ' ',
                    break_before: allows_break(prev, ch),
                };
                prev = Some(ch);
                unit
            })
            .collect()
    }

    #[test]
    fn rows_break_after_the_last_space_that_lets_the_rest_fit() {
        let text = "aaa bbb ccc";
        assert_eq!(break_rows(&units(text, 1.0), Some(8.0)), vec![0..8, 8..11]);
        assert_eq!(
            break_rows(&units(text, 1.0), Some(6.0)),
            vec![0..4, 4..8, 8..11]
        );
    }

    #[test]
    fn a_span_without_spaces_breaks_where_it_overflows() {
        assert_eq!(
            break_rows(&units("abcdefghij", 1.0), Some(4.0)),
            vec![0..4, 4..8, 8..10]
        );
    }

    #[test]
    fn spaces_hang_past_the_width() {
        assert_eq!(
            break_rows(&units("ab  cd", 1.0), Some(2.0)),
            vec![0..4, 4..6]
        );
    }

    #[test]
    fn no_width_is_one_row() {
        assert_eq!(break_rows(&units("abc def", 1.0), None), vec![0..7]);
        assert_eq!(break_rows(&[], Some(3.0)), vec![0..0]);
    }

    #[test]
    fn cjk_text_breaks_between_characters_but_not_before_closing_punctuation() {
        assert_eq!(
            break_rows(&units("你好世界。你好", 2.0), Some(8.0)),
            vec![0..3, 3..7]
        );
    }
}
