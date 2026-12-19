//! Where the caret goes on the text alone: grapheme, word and paragraph
//! boundaries, with no layout involved.
//!
//! The word rules follow gpui-kit's input state (Apache-2.0): a word is a
//! UAX #29 segment, and whitespace, newlines included, is never a stop.

use std::ops::Range;
use unicode_segmentation::{GraphemeCursor, UnicodeSegmentation};

fn clamp_to_boundary(text: &str, offset: usize) -> usize {
    let mut offset = offset.min(text.len());
    while !text.is_char_boundary(offset) {
        offset -= 1;
    }
    offset
}

/// `offset`, moved back to the start of the grapheme cluster it is inside.
pub(crate) fn snap_to_grapheme(text: &str, offset: usize) -> usize {
    let offset = clamp_to_boundary(text, offset);
    if offset >= text.len() {
        return text.len();
    }
    previous_grapheme(text, next_grapheme(text, offset))
}

/// The start of the grapheme cluster that ends at `offset`, or that `offset` is inside.
pub(crate) fn previous_grapheme(text: &str, offset: usize) -> usize {
    let offset = clamp_to_boundary(text, offset);
    if offset == 0 {
        return 0;
    }
    GraphemeCursor::new(offset, text.len(), true)
        .prev_boundary(text, 0)
        .ok()
        .flatten()
        .unwrap_or(0)
}

/// The end of the grapheme cluster that starts at `offset`, or that `offset` is inside.
pub(crate) fn next_grapheme(text: &str, offset: usize) -> usize {
    let offset = clamp_to_boundary(text, offset);
    if offset >= text.len() {
        return text.len();
    }
    GraphemeCursor::new(offset, text.len(), true)
        .next_boundary(text, 0)
        .ok()
        .flatten()
        .unwrap_or(text.len())
}

fn is_blank(segment: &str) -> bool {
    segment.trim().is_empty()
}

/// The start of the word before `offset`, skipping any whitespace in between.
pub(crate) fn previous_word_start(text: &str, offset: usize) -> usize {
    let offset = clamp_to_boundary(text, offset);
    text.split_word_bound_indices()
        .take_while(|(start, _)| *start < offset)
        .filter(|(_, segment)| !is_blank(segment))
        .last()
        .map_or(0, |(start, _)| start)
}

/// The end of the word after `offset`, skipping any whitespace in between.
pub(crate) fn next_word_end(text: &str, offset: usize) -> usize {
    let offset = clamp_to_boundary(text, offset);
    text.split_word_bound_indices()
        .find(|(start, segment)| start + segment.len() > offset && !is_blank(segment))
        .map_or(text.len(), |(start, segment)| start + segment.len())
}

/// The word, or run of whitespace, under `offset`: what a double click selects.
pub(crate) fn word_range_at(text: &str, offset: usize) -> Range<usize> {
    let offset = clamp_to_boundary(text, offset);
    let mut segments = text.split_word_bound_indices();
    let (start, segment) = segments
        .clone()
        .find(|(start, segment)| offset < start + segment.len())
        .or_else(|| segments.next_back())
        .unwrap_or((0, ""));
    start..start + segment.len()
}

/// The hard line around `offset`, without its newline: what a triple click selects.
pub(crate) fn paragraph_range_at(text: &str, offset: usize) -> Range<usize> {
    let offset = clamp_to_boundary(text, offset);
    let start = text[..offset].rfind('\n').map_or(0, |at| at + 1);
    let end = text[offset..]
        .find('\n')
        .map_or(text.len(), |at| offset + at);
    start..end
}

/// The start of the paragraph, or of the one before it when already at the start.
pub(crate) fn previous_paragraph_start(text: &str, offset: usize) -> usize {
    let offset = clamp_to_boundary(text, offset);
    let start = paragraph_range_at(text, offset).start;
    if start < offset || start == 0 {
        return start;
    }
    paragraph_range_at(text, start - 1).start
}

/// The end of the paragraph, or of the one after it when already at the end.
pub(crate) fn next_paragraph_end(text: &str, offset: usize) -> usize {
    let offset = clamp_to_boundary(text, offset);
    let end = paragraph_range_at(text, offset).end;
    if end > offset || end == text.len() {
        return end;
    }
    paragraph_range_at(text, end + 1).end
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn graphemes_are_never_split() {
        let graphemes = ["a", "\u{267B}\u{FE0F}", "👍🏽", "👨‍👩‍👧", "🇸🇪", "e\u{301}", "b"];
        let text = graphemes.concat();
        let mut ends = vec![0];
        for grapheme in graphemes {
            ends.push(ends.last().unwrap() + grapheme.len());
        }
        for pair in ends.windows(2) {
            assert_eq!(next_grapheme(&text, pair[0]), pair[1]);
            assert_eq!(previous_grapheme(&text, pair[1]), pair[0]);
        }
        assert_eq!(previous_grapheme(&text, 0), 0);
        assert_eq!(next_grapheme(&text, text.len()), text.len());
    }

    #[test]
    fn a_crlf_is_one_grapheme() {
        assert_eq!(next_grapheme("a\r\nb", 1), 3);
        assert_eq!(previous_grapheme("a\r\nb", 3), 1);
    }

    #[test]
    fn words_skip_whitespace_and_newlines() {
        let text = "hello  world\nnext line";
        assert_eq!(next_word_end(text, 0), 5);
        assert_eq!(next_word_end(text, 5), 12);
        assert_eq!(next_word_end(text, 12), 17);
        assert_eq!(next_word_end(text, text.len()), text.len());
        assert_eq!(previous_word_start(text, text.len()), 18);
        assert_eq!(previous_word_start(text, 18), 13);
        assert_eq!(previous_word_start(text, 13), 7);
        assert_eq!(previous_word_start(text, 3), 0);
        assert_eq!(previous_word_start(text, 0), 0);
    }

    #[test]
    fn punctuation_is_a_word_of_its_own() {
        assert_eq!(next_word_end("foo-bar", 0), 3);
        assert_eq!(next_word_end("foo-bar", 3), 4);
        assert_eq!(previous_word_start("foo-bar", 7), 4);
    }

    #[test]
    fn double_click_takes_the_word_under_the_pointer() {
        let text = "one two";
        assert_eq!(word_range_at(text, 5), 4..7);
        assert_eq!(word_range_at(text, 3), 3..4);
        // Past the last character, as when double-clicking in the empty space
        // after the text, a native textarea takes the last word.
        assert_eq!(word_range_at(text, 7), 4..7);
        assert_eq!(word_range_at("", 0), 0..0);
    }

    #[test]
    fn paragraphs_end_at_the_newline() {
        let text = "ab\ncd\n\nef";
        assert_eq!(paragraph_range_at(text, 4), 3..5);
        assert_eq!(paragraph_range_at(text, 6), 6..6);
        assert_eq!(previous_paragraph_start(text, 4), 3);
        assert_eq!(previous_paragraph_start(text, 3), 0);
        assert_eq!(next_paragraph_end(text, 3), 5);
        assert_eq!(next_paragraph_end(text, 5), 6);
        assert_eq!(next_paragraph_end(text, text.len()), text.len());
    }
}
