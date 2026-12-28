use std::collections::VecDeque;
use std::ops::Range;
use std::time::{Duration, Instant};

pub(crate) const MAX_UNDO_ENTRIES: usize = 200;
pub(crate) const COALESCE_WINDOW: Duration = Duration::from_millis(1000);

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Snapshot {
    pub(crate) text: String,
    pub(crate) selection: Range<usize>,
}

impl Snapshot {
    pub(crate) fn new(text: String, selection: Range<usize>) -> Self {
        let selection = clamp_selection(&text, selection);
        Self { text, selection }
    }
}

pub(crate) fn clamp_selection(text: &str, range: Range<usize>) -> Range<usize> {
    let clamp_offset = |mut offset: usize| {
        offset = offset.min(text.len());
        while offset > 0 && !text.is_char_boundary(offset) {
            offset -= 1;
        }
        offset
    };
    let start = clamp_offset(range.start);
    let end = clamp_offset(range.end).max(start);
    start..end
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum GroupKind {
    Typing { ended_with_whitespace: bool },
    Deleting,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ActiveGroup {
    kind: GroupKind,
    caret: usize,
    at: Instant,
}

#[derive(Clone, Debug)]
pub(crate) struct UndoHistory {
    undo: VecDeque<Snapshot>,
    redo: Vec<Snapshot>,
    active_group: Option<ActiveGroup>,
    pending_composition: Option<Snapshot>,
    pending_native_ack: Option<i32>,
    max_entries: usize,
    coalesce_window: Duration,
}

impl Default for UndoHistory {
    fn default() -> Self {
        Self::EMPTY
    }
}

impl UndoHistory {
    pub(crate) const EMPTY: Self = Self {
        undo: VecDeque::new(),
        redo: Vec::new(),
        active_group: None,
        pending_composition: None,
        pending_native_ack: None,
        max_entries: MAX_UNDO_ENTRIES,
        coalesce_window: COALESCE_WINDOW,
    };

    #[cfg(test)]
    fn with_limits(max_entries: usize, coalesce_window: Duration) -> Self {
        Self {
            max_entries: max_entries.max(1),
            coalesce_window,
            ..Self::EMPTY
        }
    }

    pub(crate) fn clear(&mut self) {
        self.undo.clear();
        self.redo.clear();
        self.active_group = None;
        self.pending_composition = None;
        self.pending_native_ack = None;
    }

    pub(crate) fn break_group(&mut self) {
        self.active_group = None;
    }

    pub(crate) fn settle_native_event(&mut self) {
        self.pending_native_ack = None;
    }

    pub(crate) fn acknowledge_native_event(&mut self, event_count: i32) {
        if self
            .pending_native_ack
            .is_some_and(|pending| event_count >= pending)
        {
            self.pending_native_ack = None;
        }
    }

    pub(crate) fn mark_native_edit(&mut self, event_count: i32) {
        self.pending_native_ack = Some(event_count);
    }

    pub(crate) fn can_fold_controlled_transform(&self, event_count: i32) -> bool {
        self.pending_native_ack == Some(event_count)
    }

    /// Updates history metadata when a controlled input immediately normalizes
    /// or rejects the just-emitted native edit (e.g. `.toUpperCase()` or
    /// stripping invalid characters), preventing undo loops and redundant no-op
    /// entries.
    pub(crate) fn fold_controlled_transform(
        &mut self,
        new_text: &str,
        new_selection: Range<usize>,
    ) {
        self.pending_native_ack = None;
        if self.undo.back().is_some_and(|top| top.text == new_text) {
            self.undo.pop_back();
            self.active_group = None;
            return;
        }
        if let Some(group) = self.active_group.as_mut() {
            group.caret = new_selection.end.min(new_text.len());
            if let GroupKind::Typing {
                ended_with_whitespace,
            } = &mut group.kind
            {
                let prefix = &new_text[..group.caret];
                *ended_with_whitespace = prefix.chars().last().is_some_and(char::is_whitespace);
            }
        }
    }

    pub(crate) fn record_typing(
        &mut self,
        before: Snapshot,
        pre_edit_caret: usize,
        inserted: &str,
        post_edit_caret: usize,
        now: Instant,
    ) {
        self.redo.clear();
        self.pending_composition = None;

        let starts_non_ws = inserted
            .chars()
            .next()
            .is_some_and(|ch| !ch.is_whitespace());
        let ends_ws = inserted.chars().last().is_some_and(char::is_whitespace);

        let coalesces = matches!(
            self.active_group,
            Some(ActiveGroup {
                kind: GroupKind::Typing {
                    ended_with_whitespace
                },
                caret,
                at,
            }) if caret == pre_edit_caret
                && now.saturating_duration_since(at) <= self.coalesce_window
                && !(ended_with_whitespace && starts_non_ws)
        );

        if !coalesces {
            self.push_undo(before);
        }

        self.active_group = Some(ActiveGroup {
            kind: GroupKind::Typing {
                ended_with_whitespace: ends_ws,
            },
            caret: post_edit_caret,
            at: now,
        });
    }

    pub(crate) fn record_deleting(
        &mut self,
        before: Snapshot,
        deleted_range: Range<usize>,
        post_edit_caret: usize,
        now: Instant,
    ) {
        self.redo.clear();
        self.pending_composition = None;

        let coalesces = matches!(
            self.active_group,
            Some(ActiveGroup {
                kind: GroupKind::Deleting,
                caret,
                at,
            }) if (deleted_range.start == caret || deleted_range.end == caret)
                && now.saturating_duration_since(at) <= self.coalesce_window
        );

        if !coalesces {
            self.push_undo(before);
        }

        self.active_group = Some(ActiveGroup {
            kind: GroupKind::Deleting,
            caret: post_edit_caret,
            at: now,
        });
    }

    pub(crate) fn record_standalone(&mut self, before: Snapshot) {
        self.redo.clear();
        self.active_group = None;
        self.pending_composition = None;
        self.pending_native_ack = None;
        self.push_undo(before);
    }

    pub(crate) fn begin_composition(&mut self, before: Snapshot) {
        self.active_group = None;
        self.pending_native_ack = None;
        if self.pending_composition.is_none() {
            self.pending_composition = Some(before);
        }
    }

    pub(crate) fn commit_composition(&mut self, after_text: &str) -> bool {
        let Some(before) = self.pending_composition.take() else {
            return false;
        };
        if before.text == after_text {
            return false;
        }
        self.record_standalone(before);
        true
    }

    pub(crate) fn undo(&mut self, current: Snapshot) -> Option<Snapshot> {
        self.active_group = None;
        self.pending_native_ack = None;
        if let Some(pre_comp) = self.pending_composition.take() {
            if pre_comp.text != current.text {
                return Some(pre_comp);
            }
        }
        let prev = self.undo.pop_back()?;
        self.push_redo(current);
        Some(prev)
    }

    pub(crate) fn redo(&mut self, current: Snapshot) -> Option<Snapshot> {
        let next = self.redo.pop()?;
        self.active_group = None;
        self.pending_composition = None;
        self.pending_native_ack = None;
        self.push_undo(current);
        Some(next)
    }

    fn push_undo(&mut self, snapshot: Snapshot) {
        if self.undo.len() >= self.max_entries {
            self.undo.pop_front();
        }
        self.undo.push_back(snapshot);
    }

    fn push_redo(&mut self, snapshot: Snapshot) {
        if self.redo.len() >= self.max_entries {
            self.redo.remove(0);
        }
        self.redo.push(snapshot);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn snap(text: &str, selection: Range<usize>) -> Snapshot {
        Snapshot::new(text.to_string(), selection)
    }

    #[test]
    fn typing_coalesces_within_window_and_breaks_on_word_time_and_cursor_jump() {
        let mut history = UndoHistory::EMPTY;
        let t0 = Instant::now();

        // "hello" coalesces into a single entry.
        history.record_typing(snap("", 0..0), 0, "h", 1, t0);
        history.record_typing(snap("h", 1..1), 1, "e", 2, t0 + Duration::from_millis(50));
        history.record_typing(snap("he", 2..2), 2, "l", 3, t0 + Duration::from_millis(100));
        history.record_typing(
            snap("hel", 3..3),
            3,
            "l",
            4,
            t0 + Duration::from_millis(150),
        );
        history.record_typing(
            snap("hell", 4..4),
            4,
            "o",
            5,
            t0 + Duration::from_millis(200),
        );
        // Trailing space stays in the same word burst.
        history.record_typing(
            snap("hello", 5..5),
            5,
            " ",
            6,
            t0 + Duration::from_millis(250),
        );
        // Next word starts after whitespace -> word boundary break.
        history.record_typing(
            snap("hello ", 6..6),
            6,
            "w",
            7,
            t0 + Duration::from_millis(300),
        );
        history.record_typing(
            snap("hello w", 7..7),
            7,
            "o",
            8,
            t0 + Duration::from_millis(350),
        );

        // Time gap > COALESCE_WINDOW -> new group.
        let t_later = t0 + Duration::from_millis(1500);
        history.record_typing(snap("hello wo", 8..8), 8, "!", 9, t_later);

        // Cursor jump -> new group.
        history.record_typing(
            snap("hello wo!", 0..0),
            0,
            ">",
            1,
            t_later + Duration::from_millis(50),
        );

        assert_eq!(
            history.undo(snap(">hello wo!", 1..1)),
            Some(snap("hello wo!", 0..0))
        );
        assert_eq!(
            history.undo(snap("hello wo!", 0..0)),
            Some(snap("hello wo", 8..8))
        );
        assert_eq!(
            history.undo(snap("hello wo", 8..8)),
            Some(snap("hello ", 6..6))
        );
        assert_eq!(history.undo(snap("hello ", 6..6)), Some(snap("", 0..0)));
        assert_eq!(history.undo(snap("", 0..0)), None);
    }

    #[test]
    fn deleting_coalesces_contiguously_and_breaks_on_jump_or_timeout() {
        let mut history = UndoHistory::EMPTY;
        let t0 = Instant::now();

        // Contiguous backward deletes from 5 -> 4 -> 3 coalesce.
        history.record_deleting(snap("abcde", 5..5), 4..5, 4, t0);
        history.record_deleting(snap("abcd", 4..4), 3..4, 3, t0 + Duration::from_millis(80));

        // Cursor jump to 0 -> new delete group (forward delete 0..1).
        history.record_deleting(snap("abc", 0..0), 0..1, 0, t0 + Duration::from_millis(120));
        history.record_deleting(snap("bc", 0..0), 0..1, 0, t0 + Duration::from_millis(160));

        // Timeout -> new delete group.
        history.record_deleting(snap("c", 0..0), 0..1, 0, t0 + Duration::from_millis(1500));

        assert_eq!(history.undo(snap("", 0..0)), Some(snap("c", 0..0)));
        assert_eq!(history.undo(snap("c", 0..0)), Some(snap("abc", 0..0)));
        assert_eq!(history.undo(snap("abc", 0..0)), Some(snap("abcde", 5..5)));
        assert_eq!(history.undo(snap("abcde", 5..5)), None);
    }

    #[test]
    fn standalone_edits_push_boundaries_and_clear_redo() {
        let mut history = UndoHistory::EMPTY;
        let t0 = Instant::now();

        history.record_typing(snap("", 0..0), 0, "a", 1, t0);
        history.record_standalone(snap("a", 1..1));
        assert_eq!(history.undo(snap("a pasted", 8..8)), Some(snap("a", 1..1)));

        // New edit clears redo stack.
        history.record_standalone(snap("a", 1..1));
        assert_eq!(history.redo(snap("a cut", 5..5)), None);
        assert_eq!(history.undo(snap("a cut", 5..5)), Some(snap("a", 1..1)));
        assert_eq!(history.redo(snap("a", 1..1)), Some(snap("a cut", 5..5)));
    }

    #[test]
    fn stack_depth_cap_evicts_oldest_entries() {
        let mut history = UndoHistory::with_limits(3, COALESCE_WINDOW);
        history.record_standalone(snap("0", 1..1));
        history.record_standalone(snap("1", 1..1));
        history.record_standalone(snap("2", 1..1));
        history.record_standalone(snap("3", 1..1));

        assert_eq!(history.undo(snap("4", 1..1)), Some(snap("3", 1..1)));
        assert_eq!(history.undo(snap("3", 1..1)), Some(snap("2", 1..1)));
        assert_eq!(history.undo(snap("2", 1..1)), Some(snap("1", 1..1)));
        assert_eq!(history.undo(snap("1", 1..1)), None);
    }

    #[test]
    fn ime_composition_commits_single_entry_and_cancel_preserves_redo() {
        let mut history = UndoHistory::EMPTY;
        history.record_standalone(snap("", 0..0));
        assert_eq!(history.undo(snap("old", 3..3)), Some(snap("", 0..0)));

        // Begin composition, update marked text (ignored by history), then cancel back to "".
        history.begin_composition(snap("", 0..0));
        history.begin_composition(snap("k", 1..1)); // ignored while pending
        assert!(!history.commit_composition(""));
        // Redo from prior undo must still exist!
        assert_eq!(history.redo(snap("", 0..0)), Some(snap("old", 3..3)));

        // Begin composition and commit new text -> one standalone undo step.
        history.begin_composition(snap("old", 3..3));
        assert!(history.commit_composition("old漢"));
        assert_eq!(history.undo(snap("old漢", 6..6)), Some(snap("old", 3..3)));
    }

    #[test]
    fn clear_wipes_undo_redo_and_pending_state() {
        let mut history = UndoHistory::EMPTY;
        history.record_standalone(snap("a", 1..1));
        let _ = history.undo(snap("ab", 2..2));
        history.begin_composition(snap("a", 1..1));
        history.mark_native_edit(7);

        history.clear();
        assert_eq!(history.undo(snap("a", 1..1)), None);
        assert_eq!(history.redo(snap("a", 1..1)), None);
        assert!(!history.can_fold_controlled_transform(7));
        assert!(!history.commit_composition("changed"));
    }

    #[test]
    fn controlled_transform_folding_avoids_duplicate_entries() {
        let mut history = UndoHistory::EMPTY;
        let t0 = Instant::now();

        history.record_typing(snap("", 0..0), 0, "a", 1, t0);
        history.mark_native_edit(1);
        assert!(history.can_fold_controlled_transform(1));
        history.fold_controlled_transform("A", 1..1);
        assert!(!history.can_fold_controlled_transform(1));

        // Continuing to type within the window still coalesces.
        history.record_typing(snap("A", 1..1), 1, "b", 2, t0 + Duration::from_millis(50));
        history.mark_native_edit(2);
        history.fold_controlled_transform("AB", 2..2);

        // After a pause, typing a rejected char pushes "AB", then folding back
        // to "AB" pops the redundant top entry.
        history.record_typing(
            snap("AB", 2..2),
            2,
            "1",
            3,
            t0 + Duration::from_millis(1500),
        );
        history.mark_native_edit(3);
        history.fold_controlled_transform("AB", 2..2);

        assert_eq!(history.undo(snap("AB", 2..2)), Some(snap("", 0..0)));
        assert_eq!(history.undo(snap("", 0..0)), None);
    }

    #[test]
    fn clamp_selection_never_splits_multibyte_chars() {
        let text = "a😀b";
        assert_eq!(clamp_selection(text, 2..4), 1..1);
        assert_eq!(clamp_selection(text, 2..5), 1..5);
        assert_eq!(clamp_selection(text, 99..120), 6..6);
    }
}
