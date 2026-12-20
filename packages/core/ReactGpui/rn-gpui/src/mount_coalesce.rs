//! Folds the mount batches that queued up behind the main thread into fewer
//! batches that leave the same tree.
//!
//! Fabric commits faster than the main thread draws while a prop such as a
//! width is animated, so several batches of layout updates wait for it. Each
//! one rewrites every node's frame; only the last frame of a node is ever
//! painted.

use rn_gpui_sys::ffi::{MountBatch, MountKind, MountOp};
use std::collections::HashMap;

/// Folds each run of consecutive update-only batches of one surface into a
/// single batch. A batch that creates, inserts, removes or deletes a node ends
/// the run and is applied as it came, so structural ops never move relative to
/// the updates around them.
///
/// Folding a run drops every update that a later update to the same node
/// overwrites. What the dropped ops carried is gone from the tree on both paths.
pub(crate) fn coalesce(batches: Vec<MountBatch>) -> Vec<MountBatch> {
    if batches.len() < 2 {
        return batches;
    }
    // A store observer is told about each op, with the node as it was before
    // it, so a batch one reads is applied as it came and ends the run.
    let mut coalesced = Vec::with_capacity(batches.len());
    let mut unread = Vec::new();
    for batch in batches {
        if crate::extensions::observers_reading(&batch).is_empty() {
            unread.push(batch);
        } else {
            coalesced.extend(fold(std::mem::take(&mut unread)));
            coalesced.push(batch);
        }
    }
    coalesced.extend(fold(unread));
    coalesced
}

fn fold(batches: Vec<MountBatch>) -> Vec<MountBatch> {
    let mut folded: Vec<(MountBatch, bool)> = Vec::with_capacity(batches.len());
    for batch in batches {
        match folded.last_mut() {
            Some((run, absorbed)) if continues_run(run, &batch) => {
                run.ops.extend(batch.ops);
                if batch.has_content_size {
                    run.content_width = batch.content_width;
                    run.content_height = batch.content_height;
                    run.has_content_size = true;
                }
                *absorbed = true;
            }
            _ => folded.push((batch, false)),
        }
    }
    folded
        .into_iter()
        .map(|(mut batch, absorbed)| {
            if absorbed {
                batch.ops = drop_overwritten(batch.ops);
            }
            batch
        })
        .collect()
}

fn continues_run(run: &MountBatch, next: &MountBatch) -> bool {
    run.surface_id == next.surface_id && only_updates(run) && only_updates(next)
}

fn only_updates(batch: &MountBatch) -> bool {
    batch.ops.iter().all(|op| op.kind == MountKind::Update)
}

// What an update tells its node, one bit each. The low six are the bits of
// `MountOp::layout_patch`.
const SELECTABLE: u16 = 1 << 4;
const FRAME: u16 = 1 << 8;
const PARAGRAPH: u16 = 1 << 9;
const VIEW: u16 = 1 << 10;
/// The four view groups a patch can carry, and the extension props.
const VIEW_GROUPS: u16 = 0b10_1111;

/// The parts of its node an update replaces. A later update that replaces a
/// part makes an earlier one's copy of it irrelevant.
fn writes(op: &MountOp) -> u16 {
    let mut parts = FRAME | u16::from(op.layout_patch & 0b11_1111);
    if op.props_changed {
        parts |= VIEW | VIEW_GROUPS;
    }
    if op.has_paragraph {
        parts |= PARAGRAPH | SELECTABLE;
    }
    parts
}

/// Whether skipping the op leaves nothing behind but what its parts say. A
/// host component takes its props as a delta against the last it saw, and a
/// text input keeps a caret that follows each size it is laid out at.
fn is_pure_replacement(op: &MountOp) -> bool {
    op.component != "TextInput"
        && op.host_props_handle == 0
        && op.host_emitter_handle == 0
        && op.host_changed == 0
        && op.host_changed_more.iter().all(|word| *word == 0)
}

fn drop_overwritten(ops: Vec<MountOp>) -> Vec<MountOp> {
    let mut overwritten: HashMap<i32, u16> = HashMap::new();
    let mut kept: Vec<MountOp> = Vec::with_capacity(ops.len());
    for op in ops.into_iter().rev() {
        let later = overwritten.entry(op.tag).or_default();
        let parts = writes(&op);
        if is_pure_replacement(&op) && parts & !*later == 0 {
            release(op);
            continue;
        }
        *later |= parts;
        kept.push(op);
    }
    kept.reverse();
    kept
}

/// Lets go of what a skipped op owned: the shaped layout its paragraph carries.
fn release(op: MountOp) {
    drop(rn_gpui_sys::take_prepared(op.paragraph.prepared));
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::extensions::{
        exclusive_observers, register_store_observer, BatchView, ComponentNode, StoreHandle,
        StoreObserver, TreeView,
    };
    use crate::mount_harness::{op, store_with_root};
    use crate::store::APP_SURFACE_ID;
    use rn_gpui_sys::ffi::{ParagraphFlat, RectF, TextFragmentFlat};

    fn frame(x: f32, w: f32) -> RectF {
        RectF {
            x,
            y: 0.0,
            w,
            h: 20.0,
        }
    }

    fn layout(tag: i32, x: f32, w: f32) -> MountOp {
        let mut update = op(MountKind::Update, tag, 1, "View");
        update.props_changed = false;
        update.layout_changed = true;
        update.frame = frame(x, w);
        update
    }

    fn text(tag: i32, x: f32, words: &str) -> MountOp {
        let mut update = layout(tag, x, 100.0);
        update.component = "Paragraph";
        update.has_paragraph = true;
        update.paragraph = ParagraphFlat {
            fragments: vec![TextFragmentFlat {
                text: words.into(),
                font_size: 14.0,
                ..Default::default()
            }],
            ..Default::default()
        };
        update
    }

    fn opacity(tag: i32, x: f32, opacity: f32) -> MountOp {
        let mut update = layout(tag, x, 100.0);
        update.props_changed = true;
        update.view.opacity = opacity;
        update
    }

    fn batch(ops: Vec<MountOp>) -> MountBatch {
        MountBatch {
            surface_id: APP_SURFACE_ID,
            ops,
            ..Default::default()
        }
    }

    fn describe(batch: &MountBatch) -> Vec<(MountKind, i32, f32)> {
        batch
            .ops
            .iter()
            .map(|op| (op.kind, op.tag, op.frame.x))
            .collect()
    }

    #[test]
    fn layout_batches_fold_into_one_that_keeps_each_nodes_last_frame() {
        let mut last = batch(vec![layout(2, 3.0, 50.0), layout(3, 3.0, 50.0)]);
        last.has_content_size = true;
        last.content_width = 300.0;
        let folded = fold(vec![
            batch(vec![layout(2, 1.0, 50.0), layout(3, 1.0, 50.0)]),
            batch(vec![layout(3, 2.0, 50.0)]),
            last,
        ]);

        assert_eq!(folded.len(), 1);
        assert_eq!(
            describe(&folded[0]),
            vec![(MountKind::Update, 2, 3.0), (MountKind::Update, 3, 3.0)]
        );
        assert!(folded[0].has_content_size);
        assert_eq!(folded[0].content_width, 300.0);
    }

    #[test]
    fn an_update_that_carries_more_than_a_frame_is_not_dropped_by_a_frame() {
        let folded = fold(vec![
            batch(vec![opacity(2, 1.0, 0.5), text(3, 1.0, "old")]),
            batch(vec![layout(2, 2.0, 50.0), layout(3, 2.0, 50.0)]),
        ]);

        assert_eq!(
            describe(&folded[0]),
            vec![
                (MountKind::Update, 2, 1.0),
                (MountKind::Update, 3, 1.0),
                (MountKind::Update, 2, 2.0),
                (MountKind::Update, 3, 2.0),
            ]
        );
    }

    #[test]
    fn an_update_is_dropped_by_later_ones_that_carry_all_it_does() {
        let mut inset = layout(2, 1.0, 50.0);
        inset.layout_patch = 1;
        let mut border = layout(2, 2.0, 50.0);
        border.layout_patch = 2;
        let mut both = layout(2, 3.0, 50.0);
        both.layout_patch = 1 | 2;

        let folded = fold(vec![
            batch(vec![inset, opacity(3, 1.0, 0.5)]),
            batch(vec![border, opacity(3, 2.0, 0.25)]),
            batch(vec![both]),
        ]);

        assert_eq!(
            describe(&folded[0]),
            vec![(MountKind::Update, 3, 2.0), (MountKind::Update, 2, 3.0)]
        );
    }

    #[test]
    fn a_paragraph_is_dropped_by_a_later_paragraph_and_its_shaped_layout_released() {
        let layout_alive: rn_gpui_sys::PreparedLayout = std::sync::Arc::new(0u8);
        let watcher = std::sync::Arc::downgrade(&layout_alive);
        let mut shaped = text(2, 1.0, "narrow");
        shaped.paragraph.prepared = Box::into_raw(Box::new(layout_alive)) as u64;

        let folded = fold(vec![
            batch(vec![shaped]),
            batch(vec![text(2, 2.0, "wider")]),
        ]);

        assert_eq!(folded[0].ops.len(), 1);
        assert_eq!(folded[0].ops[0].paragraph.fragments[0].text, "wider");
        assert!(watcher.upgrade().is_none());
    }

    #[test]
    fn a_structural_batch_ends_the_run() {
        let mut insert = op(MountKind::Insert, 4, 1, "View");
        insert.index = 0;
        let folded = fold(vec![
            batch(vec![layout(2, 1.0, 50.0)]),
            batch(vec![layout(2, 2.0, 50.0)]),
            batch(vec![insert, layout(2, 3.0, 50.0)]),
            batch(vec![layout(2, 4.0, 50.0)]),
            batch(vec![layout(2, 5.0, 50.0)]),
        ]);

        assert_eq!(
            folded.iter().map(describe).collect::<Vec<_>>(),
            vec![
                vec![(MountKind::Update, 2, 2.0)],
                vec![(MountKind::Insert, 4, 0.0), (MountKind::Update, 2, 3.0)],
                vec![(MountKind::Update, 2, 5.0)],
            ]
        );
    }

    #[test]
    fn surfaces_are_not_mixed() {
        let mut other = batch(vec![layout(2, 2.0, 50.0)]);
        other.surface_id = APP_SURFACE_ID + 1;
        let folded = fold(vec![
            batch(vec![layout(2, 1.0, 50.0)]),
            other,
            batch(vec![layout(2, 3.0, 50.0)]),
        ]);

        assert_eq!(folded.len(), 3);
    }

    #[test]
    fn text_inputs_and_host_components_keep_every_update() {
        let mut input = layout(2, 1.0, 50.0);
        input.component = "TextInput";
        let mut host = layout(3, 1.0, 50.0);
        host.host_changed = 1;
        let folded = fold(vec![
            batch(vec![input, host]),
            batch(vec![layout(2, 2.0, 50.0), layout(3, 2.0, 50.0)]),
        ]);

        assert_eq!(folded[0].ops.len(), 4);
    }

    /// What a node holds that an update can set.
    type Held = (i32, [f32; 4], Option<String>, f32, f32);

    fn held(
        store: &gpui::Entity<crate::store::ViewStore>,
        cx: &mut gpui::TestAppContext,
    ) -> Vec<Held> {
        store.read_with(cx, |store, cx| {
            let mut nodes: Vec<Held> = store
                .nodes
                .iter()
                .map(|(tag, node)| {
                    let node = node.read(cx);
                    let frame = node.frame;
                    (
                        *tag,
                        [frame.x, frame.y, frame.w, frame.h],
                        node.paragraph.as_ref().map(|paragraph| {
                            paragraph
                                .fragments
                                .iter()
                                .map(|fragment| fragment.text.as_str())
                                .collect()
                        }),
                        node.view.opacity,
                        node.view.content_insets.left,
                    )
                })
                .collect();
            nodes.sort_by_key(|node| node.0);
            nodes
        })
    }

    fn mount(store: &gpui::Entity<crate::store::ViewStore>, cx: &mut gpui::TestAppContext) {
        let mut ops = vec![op(MountKind::Create, 1, -1, "View")];
        for tag in 2..=9 {
            let mut create = op(MountKind::Create, tag, -1, "View");
            if tag % 2 == 0 {
                create.component = "Paragraph";
                create.has_paragraph = true;
            }
            ops.push(create);
        }
        ops.push(op(MountKind::Insert, 1, -1, "View"));
        for tag in 2..=9 {
            ops.push(op(MountKind::Insert, tag, 1, "View"));
        }
        crate::mount_harness::apply_ops(cx, store, ops);
    }

    fn apply(
        store: &gpui::Entity<crate::store::ViewStore>,
        cx: &mut gpui::TestAppContext,
        batches: Vec<MountBatch>,
    ) {
        for batch in batches {
            store.update(cx, |store, cx| store.apply_batch(batch, cx));
        }
    }

    /// Updates of every kind to a handful of nodes, with a structural batch in
    /// the middle: a deterministic stand-in for a drag.
    fn churn() -> Vec<MountBatch> {
        let mut seed = 0x2545_f491u32;
        let mut next = move |range: u32| {
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            (seed >> 8) % range
        };
        let mut batches = Vec::new();
        for round in 0..12 {
            let mut ops = Vec::new();
            for tag in 1..=9 {
                if next(10) < 3 {
                    continue;
                }
                let x = round as f32 * 3.0 + tag as f32;
                let mut update = match (tag % 2 == 0, next(10)) {
                    (true, 0..=2) => text(tag, x, &format!("text {round}")),
                    (_, 3..=4) => opacity(tag, x, 1.0 - round as f32 / 20.0),
                    (_, 5) => {
                        let mut update = layout(tag, x, 40.0 + next(30) as f32);
                        update.layout_patch = 1;
                        update.view.content_insets.left = round as f32;
                        update
                    }
                    _ => layout(tag, x, 40.0 + next(30) as f32),
                };
                update.component = if tag % 2 == 0 { "Paragraph" } else { "View" };
                ops.push(update);
            }
            batches.push(batch(ops));
            if round == 5 {
                let mut removal = op(MountKind::Remove, 9, 1, "View");
                removal.index = 7;
                batches.push(batch(vec![removal]));
            }
        }
        batches
    }

    #[gpui::test]
    fn a_folded_run_leaves_the_tree_the_run_one_batch_at_a_time_leaves(
        cx: &mut gpui::TestAppContext,
    ) {
        let one_by_one = store_with_root(cx);
        mount(&one_by_one, cx);
        apply(&one_by_one, cx, churn());
        let expected = held(&one_by_one, cx);

        let folded_store = store_with_root(cx);
        mount(&folded_store, cx);
        let folded = fold(churn());
        assert!(folded.len() < churn().len());
        apply(&folded_store, cx, folded);

        assert_eq!(held(&folded_store, cx), expected);
    }

    /// The hooks an observer was called through, in order.
    type Calls = std::sync::Arc<std::sync::Mutex<Vec<&'static str>>>;

    struct Recorder {
        components: Option<&'static [&'static str]>,
        calls: Calls,
    }

    impl Recorder {
        fn called(&self, hook: &'static str) {
            self.calls.lock().unwrap().push(hook);
        }
    }

    impl StoreObserver for Recorder {
        fn observed_components(&self) -> Option<&'static [&'static str]> {
            self.components
        }
        fn on_mount(&self, _: &ComponentNode, _: &StoreHandle, _: &mut gpui::App) {
            self.called("on_mount");
        }
        fn on_update(
            &self,
            _: &ComponentNode,
            _: &ComponentNode,
            _: &StoreHandle,
            _: &mut gpui::App,
        ) {
            self.called("on_update");
        }
        fn on_remove(&self, _: i32, _: &StoreHandle, _: &mut gpui::App) {
            self.called("on_remove");
        }
        fn before_batch(&self, _: &BatchView, _: &TreeView, _: &StoreHandle, _: &mut gpui::App) {
            self.called("before_batch");
        }
        fn on_insert(
            &self,
            _: &ComponentNode,
            _: i32,
            _: &[i32],
            _: &TreeView,
            _: &StoreHandle,
            _: &mut gpui::App,
        ) {
            self.called("on_insert");
        }
        fn after_batch(&self, _: &TreeView, _: &StoreHandle, _: &mut gpui::App) {
            self.called("after_batch");
        }
    }

    const SCREENS: &[&str] = &["RNSScreen", "RNSScreenStack"];

    fn record(components: Option<&'static [&'static str]>) -> Calls {
        let calls = Calls::default();
        register_store_observer(std::sync::Arc::new(Recorder {
            components,
            calls: calls.clone(),
        }));
        calls
    }

    /// What a drag queues up: the frames of a view and a paragraph.
    fn drag_step(x: f32) -> MountBatch {
        batch(vec![layout(2, x, 50.0), text(3, x, "words")])
    }

    #[test]
    fn a_filtered_observer_lets_batches_it_does_not_read_fold() {
        let _exclusive = exclusive_observers();
        record(Some(SCREENS));

        let folded = coalesce(vec![drag_step(1.0), drag_step(2.0), drag_step(3.0)]);

        assert_eq!(folded.len(), 1);
    }

    #[gpui::test]
    fn a_filtered_observer_is_not_called_for_batches_it_does_not_read(
        cx: &mut gpui::TestAppContext,
    ) {
        let _exclusive = exclusive_observers();
        let calls = record(Some(SCREENS));
        let store = store_with_root(cx);
        mount(&store, cx);

        apply(&store, cx, coalesce(vec![drag_step(1.0), drag_step(2.0)]));

        let seen = calls.lock().unwrap().clone();
        assert_eq!(seen, Vec::<&str>::new());
    }

    #[gpui::test]
    fn a_batch_a_filtered_observer_reads_is_kept_apart_and_delivered(
        cx: &mut gpui::TestAppContext,
    ) {
        let _exclusive = exclusive_observers();
        let calls = record(Some(SCREENS));
        let store = store_with_root(cx);
        mount(&store, cx);
        let mut screen = op(MountKind::Create, 10, -1, "RNSScreen");
        screen.index = 8;
        crate::mount_harness::apply_ops(
            cx,
            &store,
            vec![screen, op(MountKind::Insert, 10, 1, "RNSScreen")],
        );
        calls.lock().unwrap().clear();
        let mut moved = layout(10, 3.0, 50.0);
        moved.component = "RNSScreen";

        let folded = coalesce(vec![
            drag_step(1.0),
            drag_step(2.0),
            batch(vec![moved]),
            drag_step(4.0),
            drag_step(5.0),
        ]);

        assert_eq!(folded.len(), 3);
        apply(&store, cx, folded);
        let seen = calls.lock().unwrap().clone();
        assert_eq!(seen, vec!["before_batch", "on_update", "after_batch"]);
    }

    #[test]
    fn an_observer_that_reads_everything_keeps_every_batch() {
        let _exclusive = exclusive_observers();
        record(None);

        let folded = coalesce(vec![drag_step(1.0), drag_step(2.0)]);

        assert_eq!(folded.len(), 2);
    }
}
