//! Which nodes the pointer is over and which a held press is on, for the
//! pointer state styles (`hoverStyle`, `activeStyle`, `groupHoverStyle`,
//! `groupActiveStyle`).
//!
//! Both come from the hit path React Native already tracks, the target and its
//! ancestors, not from gpui's hitboxes. gpui resolves a hover or press from
//! listeners that sit on the styled element, and those never run for a press the
//! topmost node stopped, and read a group that is not there when a view is drawn
//! apart from its parent.
//!
//! A group style follows the nearest ancestor that names its group, so the
//! nodes whose group is hovered or pressed are worked out here when the path
//! changes, not looked up by name.

use crate::node_tree::{notify_tags, NodeTree};
use crate::store::StoreGlobal;
use gpui::App;
use std::cell::RefCell;

#[derive(Clone, Copy)]
pub(crate) enum Kind {
    Hover,
    Press,
    Drag,
}

#[derive(Default)]
struct Track {
    /// The path: the target and its ancestors.
    tags: Vec<i32>,
    /// The nodes with a group style whose group is on the path.
    grouped: Vec<i32>,
}

#[derive(Default)]
struct State {
    hover: Track,
    press: Track,
    drag: Track,
}

impl State {
    fn track(&self, kind: Kind) -> &Track {
        match kind {
            Kind::Hover => &self.hover,
            Kind::Press => &self.press,
            Kind::Drag => &self.drag,
        }
    }

    fn track_mut(&mut self, kind: Kind) -> &mut Track {
        match kind {
            Kind::Hover => &mut self.hover,
            Kind::Press => &mut self.press,
            Kind::Drag => &mut self.drag,
        }
    }
}

thread_local! {
    static STATE: RefCell<State> = RefCell::new(State::default());
}

/// Whether the pointer is over this node or one of its descendants.
pub(crate) fn node_hovered(tag: i32) -> bool {
    STATE.with_borrow(|state| state.hover.tags.contains(&tag))
}

/// Whether the pointer is over the group this node's hover style follows.
pub(crate) fn group_hovered(tag: i32) -> bool {
    STATE.with_borrow(|state| state.hover.grouped.contains(&tag))
}

/// Whether files are being dragged over this node, the one that takes them.
pub(crate) fn node_dragged_over(tag: i32) -> bool {
    STATE.with_borrow(|state| state.drag.tags.contains(&tag))
}

/// Whether a press is held on this node or one of its descendants.
pub(crate) fn node_pressed(tag: i32) -> bool {
    STATE.with_borrow(|state| state.press.tags.contains(&tag))
}

/// Whether a press is held on the group this node's press style follows.
pub(crate) fn group_pressed(tag: i32) -> bool {
    STATE.with_borrow(|state| state.press.grouped.contains(&tag))
}

/// The pointer is now over `chain`, the target and its ancestors.
pub(crate) fn set_hover(chain: &[i32], cx: &mut App) {
    set(Kind::Hover, chain, cx);
}

/// Files are now being dragged over `target`, or over nothing.
pub(crate) fn set_drag(target: Option<i32>, cx: &mut App) {
    let chain: Vec<i32> = target.into_iter().collect();
    set(Kind::Drag, &chain, cx);
}

/// A press is now held on `chain`, the target and its ancestors.
pub(crate) fn begin_press(chain: &[i32], cx: &mut App) {
    set(Kind::Press, chain, cx);
}

/// The press ended.
pub(crate) fn end_press(cx: &mut App) {
    set(Kind::Press, &[], cx);
}

/// Forgets everything without repainting, for when the nodes are gone.
pub(crate) fn clear() {
    STATE.take();
}

/// Works the groups out again for the tree as it is now, for a view that
/// mounted or moved under a pointer that did not.
pub(crate) fn refresh(cx: &mut App) {
    for kind in [Kind::Hover, Kind::Press] {
        let chain = STATE.with_borrow(|state| state.track(kind).tags.clone());
        update(kind, &chain, true, cx);
    }
}

fn set(kind: Kind, chain: &[i32], cx: &mut App) {
    update(kind, chain, false, cx);
}

fn update(kind: Kind, chain: &[i32], force: bool, cx: &mut App) {
    let Some(store) = cx.try_global::<StoreGlobal>().map(|store| store.0.clone()) else {
        return;
    };
    let unchanged = STATE.with_borrow(|state| state.track(kind).tags == chain);
    if unchanged && !force {
        return;
    }
    let tree_rc = store.read(cx).tree.clone();
    let grouped = {
        let tree = tree_rc.borrow();
        tree.nodes
            .values()
            .filter(|node| node.pointer_style_group(kind).is_some())
            .filter(|node| group_on_path(&tree, node.tag, kind, chain))
            .map(|node| node.tag)
            .collect()
    };
    let previous = STATE.with_borrow_mut(|state| {
        std::mem::replace(
            state.track_mut(kind),
            Track {
                tags: chain.to_vec(),
                grouped,
            },
        )
    });
    let dirty_tags: Vec<i32> = {
        let mut tree = tree_rc.borrow_mut();
        let dirty: Vec<i32> = tree
            .nodes
            .values()
            .filter(|node| node.has_pointer_style(kind))
            .filter_map(|node| {
                let tag = node.tag;
                let in_track =
                    |track: &Track| track.tags.contains(&tag) || track.grouped.contains(&tag);
                let was = in_track(&previous);
                let is = STATE.with_borrow(|state| in_track(state.track(kind)));
                (was != is).then_some(tag)
            })
            .collect();
        for &tag in &dirty {
            if tree
                .nodes
                .get(&tag)
                .is_some_and(crate::node_view::RNNode::has_state_transform)
            {
                tree.recompute_subtree_bounds_for_tag(tag);
            }
        }
        dirty
    };
    notify_tags(&tree_rc, dirty_tags, cx);
    refresh_text_colors(cx);
}

/// Hands the text color a state style gives a node down to the text inside it,
/// for the nodes whose color changed. A node's own color wins over an
/// ancestor's.
pub(crate) fn refresh_text_colors(cx: &mut App) {
    let Some(store) = cx.try_global::<StoreGlobal>().map(|store| store.0.clone()) else {
        return;
    };
    let tree_rc = store.read(cx).tree.clone();
    let mut dirty = Vec::new();
    {
        let mut tree = tree_rc.borrow_mut();
        let changed: Vec<i32> = tree
            .nodes
            .values()
            .filter(|node| {
                node.has_text_color_style() && node.own_text_color() != node.own_state_color()
            })
            .map(|node| node.tag)
            .collect();
        for tag in changed {
            let parent_color = tree
                .nodes
                .get(&tag)
                .and_then(|node| node.parent)
                .and_then(|p| tree.nodes.get(&p))
                .and_then(|parent| parent.state_text_color());
            propagate_text_color(&mut tree, tag, parent_color, &mut dirty);
        }
    }
    notify_tags(&tree_rc, dirty, cx);
}

fn propagate_text_color(
    tree: &mut NodeTree,
    tag: i32,
    inherited: Option<u32>,
    dirty: &mut Vec<i32>,
) {
    let Some((effective, children)) = tree.nodes.get_mut(&tag).map(|node| {
        let own = node.own_text_color();
        if node.set_state_text_color(own, inherited) {
            dirty.push(tag);
        }
        (node.state_text_color(), node.children.clone())
    }) else {
        return;
    };
    for child in children {
        propagate_text_color(tree, child, effective, dirty);
    }
}

/// Whether the nearest ancestor of `tag` that names its group is on `chain`.
fn group_on_path(tree: &NodeTree, tag: i32, kind: Kind, chain: &[i32]) -> bool {
    let Some(node) = tree.nodes.get(&tag) else {
        return false;
    };
    let Some(group) = node.pointer_style_group(kind) else {
        return false;
    };
    let mut ancestor = node.parent;
    while let Some(p) = ancestor {
        let Some(entity) = tree.nodes.get(&p) else {
            break;
        };
        if entity.group_name().as_ref() == Some(&group) {
            return chain.contains(&entity.tag);
        }
        ancestor = entity.parent;
    }
    false
}
