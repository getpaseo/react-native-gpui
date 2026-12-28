use std::collections::VecDeque;
use std::ops::Range;
use std::time::{Duration, Instant};

pub(crate) const MAX_UNDO_ENTRIES: usize = 200;
pub(crate) const MAX_UNDO_BYTES: usize = 4 * 1024 * 1024;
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
pub(crate) enum HistoryDirection {
    Undo,
    Redo,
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
enum PendingAckKind {
    UserEdit,
    HistoryStep {
        direction: HistoryDirection,
        pushed_to_opposite: Snapshot,
    },
}

#[derive(Clone, Debug)]
struct PendingAck {
    event_count: i32,
    kind: PendingAckKind,
}

#[derive(Clone, Debug)]
pub(crate) struct UndoHistory {
    undo: VecDeque<Snapshot>,
    undo_bytes: usize,
    redo: VecDeque<Snapshot>,
    redo_bytes: usize,
    active_group: Option<ActiveGroup>,
    pending_composition: Option<Snapshot>,
    pending_native_ack: Option<PendingAck>,
    max_entries: usize,
    max_bytes: usize,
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
        undo_bytes: 0,
        redo: VecDeque::new(),
        redo_bytes: 0,
        active_group: None,
        pending_composition: None,
        pending_native_ack: None,
        max_entries: MAX_UNDO_ENTRIES,
        max_bytes: MAX_UNDO_BYTES,
        coalesce_window: COALESCE_WINDOW,
    };

    #[cfg(test)]
    fn with_limits(max_entries: usize, max_bytes: usize, coalesce_window: Duration) -> Self {
        Self {
            max_entries: max_entries.max(1),
            max_bytes,
            coalesce_window,
            ..Self::EMPTY
        }
    }

    pub(crate) fn clear(&mut self) {
        self.undo.clear();
        self.undo_bytes = 0;
        self.redo.clear();
        self.redo_bytes = 0;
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
            .as_ref()
            .is_some_and(|pending| event_count >= pending.event_count)
        {
            self.pending_native_ack = None;
        }
    }

    pub(crate) fn mark_native_edit(&mut self, event_count: i32) {
        self.pending_native_ack = Some(PendingAck {
            event_count,
            kind: PendingAckKind::UserEdit,
        });
    }

    pub(crate) fn mark_history_step(
        &mut self,
        event_count: i32,
        direction: HistoryDirection,
        pushed_to_opposite: Snapshot,
    ) {
        self.pending_native_ack = Some(PendingAck {
            event_count,
            kind: PendingAckKind::HistoryStep {
                direction,
                pushed_to_opposite,
            },
        });
    }

    pub(crate) fn can_fold_controlled_transform(&self, event_count: i32) -> bool {
        self.pending_native_ack
            .as_ref()
            .is_some_and(|pending| pending.event_count == event_count)
    }

    /// Reconciles history when a controlled input immediately normalizes or
    /// rejects a just-emitted native edit or undo/redo step (e.g. `.toUpperCase()`,
    /// stripping invalid characters, or rejecting empty text), preventing undo
    /// loops, redundant no-op entries, and accidental redo wipes.
    pub(crate) fn fold_controlled_transform(
        &mut self,
        new_text: &str,
        new_selection: Range<usize>,
    ) {
        let Some(pending) = self.pending_native_ack.take() else {
            return;
        };
        let clamped = clamp_selection(new_text, new_selection);
        match pending.kind {
            PendingAckKind::UserEdit => {
                if self.undo.back().is_some_and(|top| top.text == new_text) {
                    self.pop_undo();
                    self.active_group = None;
                    return;
                }
                if let Some(group) = self.active_group.as_mut() {
                    group.caret = clamped.end;
                    if let GroupKind::Typing {
                        ended_with_whitespace,
                    } = &mut group.kind
                    {
                        let prefix = &new_text[..group.caret];
                        *ended_with_whitespace =
                            prefix.chars().last().is_some_and(char::is_whitespace);
                    }
                }
            }
            PendingAckKind::HistoryStep {
                direction,
                pushed_to_opposite,
            } => {
                if new_text == pushed_to_opposite.text {
                    match direction {
                        HistoryDirection::Undo => {
                            if self
                                .redo
                                .back()
                                .is_some_and(|top| top.text == pushed_to_opposite.text)
                            {
                                self.pop_redo();
                            }
                        }
                        HistoryDirection::Redo => {
                            if self
                                .undo
                                .back()
                                .is_some_and(|top| top.text == pushed_to_opposite.text)
                            {
                                self.pop_undo();
                            }
                        }
                    }
                } else if self.undo.back().is_some_and(|top| top.text == new_text) {
                    self.pop_undo();
                }
                self.active_group = None;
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
        self.clear_redo();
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
        self.clear_redo();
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
        self.clear_redo();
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

    pub(crate) fn discard_composition(&mut self) {
        self.pending_composition = None;
    }

    /// Applies an undo step, returning `(restored_snapshot, pushed_to_redo)`.
    /// When cancelling an in-flight IME composition, `pushed_to_redo` is `None`.
    pub(crate) fn undo(&mut self, current: Snapshot) -> Option<(Snapshot, Option<Snapshot>)> {
        if self
            .pending_composition
            .as_ref()
            .is_some_and(|pre_comp| pre_comp.text != current.text)
        {
            self.active_group = None;
            self.pending_native_ack = None;
            return self
                .pending_composition
                .take()
                .map(|pre_comp| (pre_comp, None));
        }
        let prev = self.pop_undo()?;
        self.active_group = None;
        self.pending_composition = None;
        self.pending_native_ack = None;
        self.push_redo(current.clone());
        Some((prev, Some(current)))
    }

    /// Applies a redo step, returning `(restored_snapshot, pushed_to_undo)`.
    pub(crate) fn redo(&mut self, current: Snapshot) -> Option<(Snapshot, Snapshot)> {
        let next = self.pop_redo()?;
        self.active_group = None;
        self.pending_composition = None;
        self.pending_native_ack = None;
        self.push_undo(current.clone());
        Some((next, current))
    }

    fn clear_redo(&mut self) {
        self.redo.clear();
        self.redo_bytes = 0;
    }

    fn push_undo(&mut self, snapshot: Snapshot) {
        self.undo_bytes = self.undo_bytes.saturating_add(snapshot.text.len());
        self.undo.push_back(snapshot);
        while self.undo.len() > 1
            && (self.undo.len() > self.max_entries || self.undo_bytes > self.max_bytes)
        {
            if let Some(evicted) = self.undo.pop_front() {
                self.undo_bytes = self.undo_bytes.saturating_sub(evicted.text.len());
            }
        }
    }

    fn pop_undo(&mut self) -> Option<Snapshot> {
        let popped = self.undo.pop_back()?;
        self.undo_bytes = self.undo_bytes.saturating_sub(popped.text.len());
        Some(popped)
    }

    fn push_redo(&mut self, snapshot: Snapshot) {
        self.redo_bytes = self.redo_bytes.saturating_add(snapshot.text.len());
        self.redo.push_back(snapshot);
        while self.redo.len() > 1
            && (self.redo.len() > self.max_entries || self.redo_bytes > self.max_bytes)
        {
            if let Some(evicted) = self.redo.pop_front() {
                self.redo_bytes = self.redo_bytes.saturating_sub(evicted.text.len());
            }
        }
    }

    fn pop_redo(&mut self) -> Option<Snapshot> {
        let popped = self.redo.pop_back()?;
        self.redo_bytes = self.redo_bytes.saturating_sub(popped.text.len());
        Some(popped)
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
        history.record_typing(
            snap("hello", 5..5),
            5,
            " ",
            6,
            t0 + Duration::from_millis(250),
        );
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

        let t_later = t0 + Duration::from_millis(1500);
        history.record_typing(snap("hello wo", 8..8), 8, "!", 9, t_later);

        history.record_typing(
            snap("hello wo!", 0..0),
            0,
            ">",
            1,
            t_later + Duration::from_millis(50),
        );

        assert_eq!(
            history.undo(snap(">hello wo!", 1..1)).map(|(s, _)| s),
            Some(snap("hello wo!", 0..0))
        );
        assert_eq!(
            history.undo(snap("hello wo!", 0..0)).map(|(s, _)| s),
            Some(snap("hello wo", 8..8))
        );
        assert_eq!(
            history.undo(snap("hello wo", 8..8)).map(|(s, _)| s),
            Some(snap("hello ", 6..6))
        );
        assert_eq!(
            history.undo(snap("hello ", 6..6)).map(|(s, _)| s),
            Some(snap("", 0..0))
        );
        assert_eq!(history.undo(snap("", 0..0)), None);
    }

    #[test]
    fn deleting_coalesces_contiguously_and_breaks_on_jump_or_timeout() {
        let mut history = UndoHistory::EMPTY;
        let t0 = Instant::now();

        history.record_deleting(snap("abcde", 5..5), 4..5, 4, t0);
        history.record_deleting(snap("abcd", 4..4), 3..4, 3, t0 + Duration::from_millis(80));

        history.record_deleting(snap("abc", 0..0), 0..1, 0, t0 + Duration::from_millis(120));
        history.record_deleting(snap("bc", 0..0), 0..1, 0, t0 + Duration::from_millis(160));

        history.record_deleting(snap("c", 0..0), 0..1, 0, t0 + Duration::from_millis(1500));

        assert_eq!(
            history.undo(snap("", 0..0)).map(|(s, _)| s),
            Some(snap("c", 0..0))
        );
        assert_eq!(
            history.undo(snap("c", 0..0)).map(|(s, _)| s),
            Some(snap("abc", 0..0))
        );
        assert_eq!(
            history.undo(snap("abc", 0..0)).map(|(s, _)| s),
            Some(snap("abcde", 5..5))
        );
        assert_eq!(history.undo(snap("abcde", 5..5)), None);
    }

    #[test]
    fn standalone_edits_push_boundaries_and_clear_redo() {
        let mut history = UndoHistory::EMPTY;
        let t0 = Instant::now();

        history.record_typing(snap("", 0..0), 0, "a", 1, t0);
        history.record_standalone(snap("a", 1..1));
        assert_eq!(
            history.undo(snap("a pasted", 8..8)).map(|(s, _)| s),
            Some(snap("a", 1..1))
        );

        history.record_standalone(snap("a", 1..1));
        assert_eq!(history.redo(snap("a cut", 5..5)), None);
        assert_eq!(
            history.undo(snap("a cut", 5..5)).map(|(s, _)| s),
            Some(snap("a", 1..1))
        );
        assert_eq!(
            history.redo(snap("a", 1..1)).map(|(s, _)| s),
            Some(snap("a cut", 5..5))
        );
    }

    #[test]
    fn stack_depth_cap_evicts_oldest_entries() {
        let mut history = UndoHistory::with_limits(3, MAX_UNDO_BYTES, COALESCE_WINDOW);
        history.record_standalone(snap("0", 1..1));
        history.record_standalone(snap("1", 1..1));
        history.record_standalone(snap("2", 1..1));
        history.record_standalone(snap("3", 1..1));

        assert_eq!(
            history.undo(snap("4", 1..1)).map(|(s, _)| s),
            Some(snap("3", 1..1))
        );
        assert_eq!(
            history.undo(snap("3", 1..1)).map(|(s, _)| s),
            Some(snap("2", 1..1))
        );
        assert_eq!(
            history.undo(snap("2", 1..1)).map(|(s, _)| s),
            Some(snap("1", 1..1))
        );
        assert_eq!(history.undo(snap("1", 1..1)), None);
    }

    #[test]
    fn byte_cap_evicts_oldest_entries_but_always_keeps_latest_snapshot() {
        let mut history = UndoHistory::with_limits(200, 10, COALESCE_WINDOW);
        history.record_standalone(snap("12345", 5..5));
        history.record_standalone(snap("67890", 5..5));
        history.record_standalone(snap("abcde", 5..5));

        // 15 bytes > 10 byte budget -> "12345" evicted, keeping "67890" and "abcde".
        assert_eq!(
            history.undo(snap("final", 5..5)).map(|(s, _)| s),
            Some(snap("abcde", 5..5))
        );
        assert_eq!(
            history.undo(snap("abcde", 5..5)).map(|(s, _)| s),
            Some(snap("67890", 5..5))
        );
        assert_eq!(history.undo(snap("67890", 5..5)), None);

        // A single entry larger than max_bytes is still retained so the latest edit is undoable.
        let large = "x".repeat(32);
        history.record_standalone(snap(&large, 32..32));
        assert_eq!(
            history.undo(snap("after", 5..5)).map(|(s, _)| s),
            Some(snap(&large, 32..32))
        );
    }

    #[test]
    fn ime_composition_commits_single_entry_and_cancel_preserves_redo() {
        let mut history = UndoHistory::EMPTY;
        history.record_standalone(snap("", 0..0));
        assert_eq!(
            history.undo(snap("old", 3..3)).map(|(s, _)| s),
            Some(snap("", 0..0))
        );

        history.begin_composition(snap("", 0..0));
        history.begin_composition(snap("k", 1..1));
        assert!(!history.commit_composition(""));
        assert_eq!(
            history.redo(snap("", 0..0)).map(|(s, _)| s),
            Some(snap("old", 3..3))
        );

        history.begin_composition(snap("old", 3..3));
        assert!(history.commit_composition("old漢"));
        assert_eq!(
            history.undo(snap("old漢", 6..6)).map(|(s, _)| s),
            Some(snap("old", 3..3))
        );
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
    fn controlled_transform_folding_avoids_duplicate_entries_and_clamps_utf8() {
        let mut history = UndoHistory::EMPTY;
        let t0 = Instant::now();

        history.record_typing(snap("", 0..0), 0, "a", 1, t0);
        history.mark_native_edit(1);
        assert!(history.can_fold_controlled_transform(1));
        // Non-char-boundary selection offset must clamp safely without panicking.
        history.fold_controlled_transform("😀", 0..2);
        assert!(!history.can_fold_controlled_transform(1));

        history.record_typing(snap("😀", 0..0), 0, "b", 1, t0 + Duration::from_millis(50));
        history.mark_native_edit(2);
        history.fold_controlled_transform("AB", 2..2);

        history.record_typing(
            snap("AB", 2..2),
            2,
            "1",
            3,
            t0 + Duration::from_millis(1500),
        );
        history.mark_native_edit(3);
        history.fold_controlled_transform("AB", 2..2);

        assert_eq!(
            history.undo(snap("AB", 2..2)).map(|(s, _)| s),
            Some(snap("", 0..0))
        );
        assert_eq!(history.undo(snap("", 0..0)), None);
    }

    #[test]
    fn rejected_undo_restores_redo_without_looping() {
        let mut history = UndoHistory::EMPTY;
        history.record_standalone(snap("", 0..0));
        history.record_standalone(snap("a", 1..1));

        // First undo: "ab" -> "a" (accepted by JS).
        let (restored, pushed) = history.undo(snap("ab", 2..2)).unwrap();
        assert_eq!(restored, snap("a", 1..1));
        history.mark_history_step(1, HistoryDirection::Undo, pushed.unwrap());
        history.acknowledge_native_event(1);

        // Second undo: "a" -> "" (rejected by JS back to "a").
        let (restored, pushed) = history.undo(snap("a", 1..1)).unwrap();
        assert_eq!(restored, snap("", 0..0));
        history.mark_history_step(2, HistoryDirection::Undo, pushed.unwrap());
        assert!(history.can_fold_controlled_transform(2));
        history.fold_controlled_transform("a", 1..1);

        // No more undo entries (zero loop), and redo still points cleanly to "ab".
        assert_eq!(history.undo(snap("a", 1..1)), None);
        assert_eq!(
            history.redo(snap("a", 1..1)).map(|(s, _)| s),
            Some(snap("ab", 2..2))
        );
    }

    #[test]
    fn empty_stack_undo_preserves_pending_composition_when_text_is_unchanged() {
        let mut history = UndoHistory::EMPTY;
        history.begin_composition(snap("same", 4..4));

        // Undo with empty stack and unchanged text returns None without
        // discarding pending_composition.
        assert_eq!(history.undo(snap("same", 4..4)), None);
        assert!(
            history.commit_composition("same漢"),
            "pending_composition must remain intact so later commit records one undo step"
        );
        assert_eq!(
            history.undo(snap("same漢", 7..7)).map(|(s, _)| s),
            Some(snap("same", 4..4))
        );
    }

    #[test]
    fn clamp_selection_never_splits_multibyte_chars() {
        let text = "a😀b";
        assert_eq!(clamp_selection(text, 2..4), 1..1);
        assert_eq!(clamp_selection(text, 2..5), 1..5);
        assert_eq!(clamp_selection(text, 99..120), 6..6);
    }
}
