//! Line-clamping and ellipsis truncation for uniform-size paragraphs.
//!
//! Operates directly on the shaped `WrappedLine`s so hard `\n` breaks,
//! soft wraps, unconstrained widths, multi-run styles, and all four
//! `ellipsizeMode` values (`tail`, `head`, `middle`, `clip`) honor
//! `numberOfLines` without delegating to GPUI's newline-blind line wrapper.

use super::{cache::ShaperPool, count_decoration_runs, hash_cut, line::wrapped_line_bytes};
use gpui::{px, SharedString, TextRun, WrappedLine};
use std::ops::Range;

const ELLIPSIS: &str = "…";

pub(super) struct ClampedLines {
    pub lines: Vec<WrappedLine>,
    pub decoration_runs: usize,
    pub fills_width: bool,
}

struct TargetRow<'a> {
    /// Byte offset in the full paragraph text where this hard line starts.
    line_start: usize,
    /// Byte offset within `line.text` where visual row `max_lines` starts.
    row_local_start: usize,
    line: &'a WrappedLine,
    /// Whether any kept row up through `max_lines` wrapped horizontally.
    has_soft_wrap: bool,
}

/// Clamps `text` (whose already-shaped `whole` layout exceeds `max_lines` rows)
/// to at most `max_lines` visual rows according to `ellipsize`.
#[allow(clippy::too_many_arguments)]
pub(super) fn clamp_wrapped_lines(
    text_system: &gpui::TextSystem,
    pool: &mut ShaperPool,
    text: &str,
    runs: &[TextRun],
    whole: &[WrappedLine],
    wrap_width: Option<f32>,
    max_lines: usize,
    ellipsize: u8,
    font_size: f32,
) -> ClampedLines {
    let target = find_target_row(whole, max_lines, wrap_width);
    let line_text: &str = &target.line.text;
    let row_local_start = target.row_local_start;
    let row_global_start = target.line_start + row_local_start;
    let hard_line_end = target.line_start + line_text.len();
    let row_text = &line_text[row_local_start..];
    let layout = &target.line.unwrapped_layout;
    let origin_x = f32::from(layout.x_for_index(row_local_start));
    let row_full_width = (f32::from(layout.width) - origin_x).max(0.0);
    let x_in_row = |local_offset: usize| -> f32 {
        (f32::from(layout.x_for_index(local_offset)) - origin_x).max(0.0)
    };

    let (lines, decoration_runs, trimmed_for_width) = match ellipsize {
        1 => clamp_head(
            text_system,
            pool,
            text,
            runs,
            row_global_start,
            hard_line_end,
            row_local_start,
            row_text,
            row_full_width,
            x_in_row,
            wrap_width,
            max_lines,
            font_size,
        ),
        2 => clamp_middle(
            text_system,
            pool,
            text,
            runs,
            row_global_start,
            hard_line_end,
            row_local_start,
            row_text,
            row_full_width,
            x_in_row,
            wrap_width,
            max_lines,
            font_size,
        ),
        _ => {
            let affix = if ellipsize == 3 { "" } else { ELLIPSIS };
            clamp_tail_or_clip(
                text_system,
                pool,
                text,
                runs,
                row_global_start,
                hard_line_end,
                row_local_start,
                row_text,
                x_in_row,
                wrap_width,
                max_lines,
                font_size,
                affix,
            )
        }
    };

    ClampedLines {
        lines,
        decoration_runs,
        fills_width: wrap_width.is_some() && (target.has_soft_wrap || trimmed_for_width),
    }
}

#[allow(clippy::too_many_arguments)]
fn clamp_tail_or_clip(
    text_system: &gpui::TextSystem,
    pool: &mut ShaperPool,
    text: &str,
    runs: &[TextRun],
    row_global_start: usize,
    hard_line_end: usize,
    row_local_start: usize,
    row_text: &str,
    x_in_row: impl Fn(usize) -> f32,
    wrap_width: Option<f32>,
    max_lines: usize,
    font_size: f32,
    affix: &str,
) -> (Vec<WrappedLine>, usize, bool) {
    let full_len = if affix.is_empty() {
        row_text.trim_end_matches('\r').len()
    } else {
        row_text.trim_end_matches([' ', '\r']).len()
    };

    let (initial_len, trimmed_for_width) = match wrap_width {
        None => (full_len, false),
        Some(limit) => {
            let anchor = if full_len > 0 {
                row_global_start + full_len - 1
            } else {
                row_global_start.min(hard_line_end)
            };
            let affix_w = measure_affix_width(text_system, runs, anchor, font_size, affix);
            if x_in_row(row_local_start + full_len) + affix_w <= limit {
                (full_len, false)
            } else {
                let budget = (limit - affix_w).max(0.0);
                let mut best = 0usize;
                for (rel, ch) in row_text.char_indices() {
                    let next = rel + ch.len_utf8();
                    if x_in_row(row_local_start + next) <= budget {
                        best = next;
                    } else {
                        break;
                    }
                }
                if !affix.is_empty() {
                    best = row_text[..best].trim_end_matches([' ', '\r']).len();
                }
                (best, true)
            }
        }
    };

    let make = |len: usize| build_tail_or_clip(text, runs, row_global_start, row_text, len, affix);
    let (cut, cut_runs) = make(initial_len);
    let (lines, decs) =
        shape_candidate(pool, cut, &cut_runs, wrap_width, max_lines, font_size, None);
    if total_rows(&lines) <= max_lines || wrap_width.is_none() {
        return (lines, decs, trimmed_for_width);
    }

    // Fallback when shaped width exceeds the single-pass estimate (e.g. RTL runs,
    // kerning against the ellipsis, or CJK punctuation rules).
    let boundaries = char_boundaries(&row_text[..initial_len]);
    let (lines, decs) =
        fit_monotone_descending(pool, &boundaries, make, wrap_width, max_lines, font_size);
    (lines, decs, true)
}

#[allow(clippy::too_many_arguments)]
fn clamp_head(
    text_system: &gpui::TextSystem,
    pool: &mut ShaperPool,
    text: &str,
    runs: &[TextRun],
    row_global_start: usize,
    hard_line_end: usize,
    row_local_start: usize,
    row_text: &str,
    row_full_width: f32,
    x_in_row: impl Fn(usize) -> f32,
    wrap_width: Option<f32>,
    max_lines: usize,
    font_size: f32,
) -> (Vec<WrappedLine>, usize, bool) {
    let (initial_start, trimmed_for_width) = match wrap_width {
        None => (0usize, false),
        Some(limit) => {
            let affix_w =
                measure_affix_width(text_system, runs, row_global_start, font_size, ELLIPSIS);
            if row_full_width + affix_w <= limit {
                (0usize, false)
            } else {
                let budget = (limit - affix_w).max(0.0);
                let mut suffix_start = row_text.len();
                for (rel, _) in row_text.char_indices().rev() {
                    let suffix_w = (row_full_width - x_in_row(row_local_start + rel)).max(0.0);
                    if suffix_w <= budget {
                        suffix_start = rel;
                    } else {
                        break;
                    }
                }
                (suffix_start, true)
            }
        }
    };

    let make =
        |suffix_start: usize| build_head(text, runs, row_global_start, hard_line_end, suffix_start);
    let (cut, cut_runs) = make(initial_start);
    let (lines, decs) =
        shape_candidate(pool, cut, &cut_runs, wrap_width, max_lines, font_size, None);
    if total_rows(&lines) <= max_lines || wrap_width.is_none() {
        return (lines, decs, trimmed_for_width);
    }

    // Back off by advancing suffix_start (fewer kept trailing chars).
    let mut suffix_starts: Vec<usize> = row_text[initial_start..]
        .char_indices()
        .map(|(rel, _)| initial_start + rel)
        .chain([row_text.len()])
        .collect();
    // Reverse so index 0 is the shortest candidate (row_text.len()) and last is initial_start.
    suffix_starts.reverse();
    let (lines, decs) =
        fit_monotone_descending(pool, &suffix_starts, make, wrap_width, max_lines, font_size);
    (lines, decs, true)
}

#[allow(clippy::too_many_arguments)]
fn clamp_middle(
    text_system: &gpui::TextSystem,
    pool: &mut ShaperPool,
    text: &str,
    runs: &[TextRun],
    row_global_start: usize,
    hard_line_end: usize,
    row_local_start: usize,
    row_text: &str,
    row_full_width: f32,
    x_in_row: impl Fn(usize) -> f32,
    wrap_width: Option<f32>,
    max_lines: usize,
    font_size: f32,
) -> (Vec<WrappedLine>, usize, bool) {
    let full_trimmed = row_text.trim_end_matches(' ').len();
    let (initial_left, initial_right, trimmed_for_width) = match wrap_width {
        None => (full_trimmed, row_text.len(), false),
        Some(limit) => {
            let anchor = if full_trimmed > 0 {
                row_global_start + full_trimmed - 1
            } else {
                row_global_start.min(hard_line_end)
            };
            let affix_w = measure_affix_width(text_system, runs, anchor, font_size, ELLIPSIS);
            if x_in_row(row_local_start + full_trimmed) + affix_w <= limit {
                (full_trimmed, row_text.len(), false)
            } else {
                let budget = (limit - affix_w).max(0.0);
                let half = budget * 0.5;
                let mut left_end = 0usize;
                for (rel, ch) in row_text.char_indices() {
                    let next = rel + ch.len_utf8();
                    if x_in_row(row_local_start + next) <= half {
                        left_end = next;
                    } else {
                        break;
                    }
                }
                let left_w = x_in_row(row_local_start + left_end);
                let right_budget = (budget - left_w).max(0.0);
                let mut right_start = row_text.len();
                for (rel, _) in row_text[left_end..].char_indices().rev() {
                    let abs_rel = left_end + rel;
                    let right_w = (row_full_width - x_in_row(row_local_start + abs_rel)).max(0.0);
                    if right_w <= right_budget {
                        right_start = abs_rel;
                    } else {
                        break;
                    }
                }
                let right_w = (row_full_width - x_in_row(row_local_start + right_start)).max(0.0);
                let left_base = left_end;
                for (rel, ch) in row_text[left_base..right_start].char_indices() {
                    let next = left_base + rel + ch.len_utf8();
                    if x_in_row(row_local_start + next) + right_w <= budget {
                        left_end = next;
                    } else {
                        break;
                    }
                }
                (left_end, right_start, true)
            }
        }
    };

    let (cut, cut_runs) = build_middle(
        text,
        runs,
        row_global_start,
        hard_line_end,
        row_text,
        initial_left,
        initial_right,
    );
    let (lines, decs) =
        shape_candidate(pool, cut, &cut_runs, wrap_width, max_lines, font_size, None);
    if total_rows(&lines) <= max_lines || wrap_width.is_none() {
        return (lines, decs, trimmed_for_width);
    }

    let boundaries = char_boundaries(row_text);
    let total_chars = boundaries.len().saturating_sub(1);
    let kept_chars =
        row_text[..initial_left].chars().count() + row_text[initial_right..].chars().count();
    let counts: Vec<usize> = (0..=kept_chars.min(total_chars)).collect();
    let make = |count: usize| {
        let left_chars = count.div_ceil(2);
        let right_chars = count / 2;
        let left_end = boundaries[left_chars.min(total_chars)];
        let right_start = boundaries[total_chars.saturating_sub(right_chars)];
        build_middle(
            text,
            runs,
            row_global_start,
            hard_line_end,
            row_text,
            left_end.min(right_start),
            right_start,
        )
    };
    let (lines, decs) =
        fit_monotone_descending(pool, &counts, make, wrap_width, max_lines, font_size);
    (lines, decs, true)
}

/// Finds the largest index in `candidates` (ordered from shortest to longest,
/// where the last entry already failed to fit) whose shaped layout has at most
/// `max_lines` rows. Tries one step back first for off-by-one rounding, then
/// binary-searches the remaining range.
fn fit_monotone_descending<T: Copy>(
    pool: &mut ShaperPool,
    candidates: &[T],
    make: impl Fn(T) -> (SharedString, Vec<TextRun>),
    wrap_width: Option<f32>,
    max_lines: usize,
    font_size: f32,
) -> (Vec<WrappedLine>, usize) {
    if candidates.len() <= 1 {
        let (cut, cut_runs) = make(candidates[0]);
        return shape_candidate(
            pool,
            cut,
            &cut_runs,
            wrap_width,
            max_lines,
            font_size,
            Some(max_lines),
        );
    }

    // Fast path for off-by-one rounding or kerning against the ellipsis.
    let one_back = candidates.len() - 2;
    let (cut, cut_runs) = make(candidates[one_back]);
    let (lines, decs) =
        shape_candidate(pool, cut, &cut_runs, wrap_width, max_lines, font_size, None);
    if total_rows(&lines) <= max_lines {
        return (lines, decs);
    }

    let mut lo = 0usize;
    let mut hi = one_back;
    let mut best: Option<(Vec<WrappedLine>, usize)> = None;
    while lo + 1 < hi {
        let mid = lo + (hi - lo) / 2;
        let (cut, cut_runs) = make(candidates[mid]);
        let (lines, decs) =
            shape_candidate(pool, cut, &cut_runs, wrap_width, max_lines, font_size, None);
        if total_rows(&lines) <= max_lines {
            lo = mid;
            best = Some((lines, decs));
        } else {
            hi = mid;
        }
    }
    if let Some(found) = best {
        return found;
    }

    let (cut, cut_runs) = make(candidates[0]);
    let (lines, decs) =
        shape_candidate(pool, cut, &cut_runs, wrap_width, max_lines, font_size, None);
    if total_rows(&lines) <= max_lines {
        (lines, decs)
    } else {
        let (cut, cut_runs) = make(candidates[0]);
        shape_candidate(
            pool,
            cut,
            &cut_runs,
            wrap_width,
            max_lines,
            font_size,
            Some(max_lines),
        )
    }
}

fn shape_candidate(
    pool: &mut ShaperPool,
    cut: SharedString,
    cut_runs: &[TextRun],
    wrap_width: Option<f32>,
    max_lines: usize,
    font_size: f32,
    line_clamp: Option<usize>,
) -> (Vec<WrappedLine>, usize) {
    let cut_decorations = count_decoration_runs(cut_runs);
    let cut_hash = hash_cut(&cut, font_size, cut_runs);
    let lines = pool.with_clamped(max_lines, cut_hash, |window| {
        let lines = window
            .shape_text(cut, px(font_size), cut_runs, wrap_width.map(px), line_clamp)
            .unwrap_or_default();
        let bytes: usize = lines
            .iter()
            .map(|line| wrapped_line_bytes(line, cut_decorations))
            .sum();
        let wraps: usize = lines.iter().map(|line| line.wrap_boundaries.len()).sum();
        (lines, bytes, wraps)
    });
    (lines.into_vec(), cut_decorations)
}

fn find_target_row<'a>(
    whole: &'a [WrappedLine],
    max_lines: usize,
    wrap_width: Option<f32>,
) -> TargetRow<'a> {
    let mut line_start = 0usize;
    let mut rows_seen = 0usize;
    let mut has_soft_wrap = false;
    for line in whole {
        let n_rows = line.wrap_boundaries.len() + 1;
        if rows_seen + n_rows >= max_lines {
            let row_in_line = max_lines - 1 - rows_seen;
            if row_in_line > 0
                || !line.wrap_boundaries.is_empty()
                || wrap_width.is_some_and(|limit| f32::from(line.unwrapped_layout.width) > limit)
            {
                has_soft_wrap = true;
            }
            let row_local_start = if row_in_line == 0 {
                0
            } else {
                let boundary = line.wrap_boundaries[row_in_line - 1];
                let raw = line
                    .unwrapped_layout
                    .runs
                    .get(boundary.run_ix)
                    .and_then(|run| run.glyphs.get(boundary.glyph_ix))
                    .map(|glyph| glyph.index)
                    .unwrap_or(line.len());
                floor_char_boundary(&line.text, raw)
            };
            return TargetRow {
                line_start,
                row_local_start,
                line,
                has_soft_wrap,
            };
        }
        if !line.wrap_boundaries.is_empty() {
            has_soft_wrap = true;
        }
        rows_seen += n_rows;
        line_start += line.len() + 1;
    }

    let last = whole.last().expect("clamped text has at least one line");
    TargetRow {
        line_start: line_start.saturating_sub(last.len() + 1),
        row_local_start: 0,
        line: last,
        has_soft_wrap,
    }
}

fn build_tail_or_clip(
    text: &str,
    runs: &[TextRun],
    row_global_start: usize,
    row_text: &str,
    kept_len: usize,
    affix: &str,
) -> (SharedString, Vec<TextRun>) {
    let effective_len = if affix.is_empty() {
        row_text[..kept_len].trim_end_matches('\r').len()
    } else {
        row_text[..kept_len].trim_end_matches([' ', '\r']).len()
    };
    let keep_end = row_global_start + effective_len;
    let mut cut = String::with_capacity(keep_end + affix.len());
    cut.push_str(&text[..keep_end]);
    cut.push_str(affix);
    let mut cut_runs = slice_runs(runs, 0..keep_end);
    if !affix.is_empty() {
        let anchor = if effective_len > 0 {
            keep_end - 1
        } else {
            row_global_start
        };
        if let Some(mut run) = run_at_offset(runs, anchor) {
            run.len = affix.len();
            append_run(&mut cut_runs, run);
        }
    }
    (SharedString::from(cut), cut_runs)
}

fn build_head(
    text: &str,
    runs: &[TextRun],
    row_global_start: usize,
    hard_line_end: usize,
    suffix_start: usize,
) -> (SharedString, Vec<TextRun>) {
    let suffix_global_start = row_global_start + suffix_start;
    let mut cut = String::with_capacity(
        row_global_start + ELLIPSIS.len() + (hard_line_end - suffix_global_start),
    );
    cut.push_str(&text[..row_global_start]);
    cut.push_str(ELLIPSIS);
    cut.push_str(&text[suffix_global_start..hard_line_end]);

    let mut cut_runs = slice_runs(runs, 0..row_global_start);
    let anchor = if suffix_global_start < hard_line_end {
        suffix_global_start
    } else {
        row_global_start
    };
    if let Some(mut run) = run_at_offset(runs, anchor) {
        run.len = ELLIPSIS.len();
        append_run(&mut cut_runs, run);
    }
    for run in slice_runs(runs, suffix_global_start..hard_line_end) {
        append_run(&mut cut_runs, run);
    }
    (SharedString::from(cut), cut_runs)
}

fn build_middle(
    text: &str,
    runs: &[TextRun],
    row_global_start: usize,
    hard_line_end: usize,
    row_text: &str,
    left_end: usize,
    right_start: usize,
) -> (SharedString, Vec<TextRun>) {
    let left_trimmed = row_text[..left_end].trim_end_matches(' ').len();
    let right_trimmed = if right_start < row_text.len() {
        right_start
            + (row_text[right_start..].len()
                - row_text[right_start..].trim_start_matches(' ').len())
    } else {
        row_text.len()
    };
    let left_global_end = row_global_start + left_trimmed;
    let right_global_start = row_global_start + right_trimmed.max(left_trimmed);

    let mut cut = String::with_capacity(
        left_global_end + ELLIPSIS.len() + (hard_line_end - right_global_start),
    );
    cut.push_str(&text[..left_global_end]);
    cut.push_str(ELLIPSIS);
    cut.push_str(&text[right_global_start..hard_line_end]);

    let mut cut_runs = slice_runs(runs, 0..left_global_end);
    let anchor = if left_trimmed > 0 {
        left_global_end - 1
    } else if right_global_start < hard_line_end {
        right_global_start
    } else {
        row_global_start
    };
    if let Some(mut run) = run_at_offset(runs, anchor) {
        run.len = ELLIPSIS.len();
        append_run(&mut cut_runs, run);
    }
    for run in slice_runs(runs, right_global_start..hard_line_end) {
        append_run(&mut cut_runs, run);
    }
    (SharedString::from(cut), cut_runs)
}

fn measure_affix_width(
    text_system: &gpui::TextSystem,
    runs: &[TextRun],
    anchor: usize,
    font_size: f32,
    affix: &str,
) -> f32 {
    if affix.is_empty() {
        return 0.0;
    }
    let font = run_at_offset(runs, anchor)
        .map(|run| run.font)
        .unwrap_or_default();
    let font_id = text_system.resolve_font(&font);
    affix
        .chars()
        .map(|ch| f32::from(text_system.layout_width(font_id, px(font_size), ch)))
        .sum()
}

fn slice_runs(runs: &[TextRun], range: Range<usize>) -> Vec<TextRun> {
    if range.is_empty() {
        return Vec::new();
    }
    let mut out = Vec::new();
    let mut offset = 0usize;
    for run in runs {
        let run_end = offset + run.len;
        let start = range.start.max(offset);
        let end = range.end.min(run_end);
        if start < end {
            let mut sliced = run.clone();
            sliced.len = end - start;
            append_run(&mut out, sliced);
        }
        offset = run_end;
        if offset >= range.end {
            break;
        }
    }
    out
}

fn run_at_offset(runs: &[TextRun], offset: usize) -> Option<TextRun> {
    let mut cursor = 0usize;
    for run in runs {
        let end = cursor + run.len;
        if offset < end {
            return Some(run.clone());
        }
        cursor = end;
    }
    runs.last().cloned()
}

fn same_run_style(a: &TextRun, b: &TextRun) -> bool {
    a.font == b.font
        && a.color == b.color
        && a.background_color == b.background_color
        && a.underline == b.underline
        && a.strikethrough == b.strikethrough
}

fn append_run(out: &mut Vec<TextRun>, run: TextRun) {
    if run.len == 0 {
        return;
    }
    if let Some(last) = out.last_mut() {
        if same_run_style(last, &run) {
            last.len += run.len;
            return;
        }
    }
    out.push(run);
}

fn char_boundaries(text: &str) -> Vec<usize> {
    text.char_indices()
        .map(|(ix, _)| ix)
        .chain([text.len()])
        .collect()
}

fn floor_char_boundary(text: &str, index: usize) -> usize {
    let mut ix = index.min(text.len());
    while ix > 0 && !text.is_char_boundary(ix) {
        ix -= 1;
    }
    ix
}

pub(super) fn total_rows(lines: &[WrappedLine]) -> usize {
    lines
        .iter()
        .map(|line| line.wrap_boundaries.len() + 1)
        .sum()
}
