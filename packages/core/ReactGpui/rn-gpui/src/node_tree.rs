//! Plain Fabric node arena (`NodeTree`), coarse boundary routing, bottom-up
//! `subtree_bounds` for recursive Yoga viewport culling, and zero-render
//! `FocusRegistry`.
//!
//! `RNBoundaryView::render` and `SurfaceRootView::render` read `NodeTree`
//! directly through `Rc<RefCell<NodeTree>>` and never call `store.read(cx)`,
//! so mutating `ViewStore` or one boundary never invalidates sibling
//! boundaries.

use crate::boundary_view::RNBoundaryView;
use crate::frame::FrameHook;
use crate::host::Host;
use crate::node_view::RNNode;
use crate::store::SurfaceRootView;
use gpui::{
    point, px, App, Context, Entity, EntityId, FocusHandle, Subscription, WeakEntity, Window,
};
use rn_gpui_sys::ffi::RectF;
use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::rc::Rc;

/// Per-subtree culling opt-out flags maintained bottom-up alongside
/// `subtree_bounds`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct SubtreeFlags(u8);

impl SubtreeFlags {
    pub(crate) const EMPTY: Self = Self(0);
    pub(crate) const HAS_TRANSITION: Self = Self(1 << 0);
    pub(crate) const HAS_NATIVE_ROOT: Self = Self(1 << 1);

    pub(crate) const fn intersects(self, other: Self) -> bool {
        (self.0 & other.0) != 0
    }

    pub(crate) const fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }
}

/// Zero-render entity owning `Window` focus/blur subscriptions for plain and
/// boundary Fabric nodes. Never read inside any `render()` method.
pub(crate) struct FocusRegistry {
    tree: Rc<RefCell<NodeTree>>,
    host: Host,
    frame_hook: FrameHook,
    focused_tag: Rc<Cell<Option<i32>>>,
}

impl FocusRegistry {
    pub(crate) fn new(
        tree: Rc<RefCell<NodeTree>>,
        host: Host,
        frame_hook: FrameHook,
        focused_tag: Rc<Cell<Option<i32>>>,
    ) -> Self {
        Self {
            tree,
            host,
            frame_hook,
            focused_tag,
        }
    }

    pub(crate) fn register_focus(
        &mut self,
        tag: i32,
        handle: &FocusHandle,
        instance_id: u64,
        is_text_input: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Vec<Subscription> {
        crate::focus_modality::ensure_installed(cx);
        let mut subscriptions = Vec::with_capacity(2);
        let handle_for_focus = handle.clone();
        subscriptions.push(cx.on_focus(handle, window, move |this, window, cx| {
            this.focused_tag.set(Some(tag));
            let focus_visible =
                crate::focus_modality::resolve_on_focus(window, Some(&handle_for_focus), cx);
            let (
                select_on_focus,
                boundary_for_input,
                focus_handle,
                takes_focus,
                around,
                has_text_color_style,
            ) = {
                let mut tree = this.tree.borrow_mut();
                let mut has_text_color_style = false;
                let mut takes_focus = false;
                let select_on_focus = if let Some(node) = tree.nodes.get_mut(&tag) {
                    node.focused.set(true);
                    node.focus_visible.set(focus_visible);
                    takes_focus = node.takes_focus();
                    has_text_color_style = node.has_text_color_style();
                    if is_text_input && node.input().select_on_focus {
                        node.input_mut().select_all_until =
                            Some(std::time::Instant::now() + std::time::Duration::from_millis(300));
                        true
                    } else {
                        false
                    }
                } else {
                    false
                };
                if tree
                    .nodes
                    .get(&tag)
                    .is_some_and(|node| node.has_state_transform())
                {
                    tree.recompute_subtree_bounds_for_tag(tag);
                }
                let boundary = if is_text_input {
                    tree.boundaries.get(&tag).cloned()
                } else {
                    None
                };
                let focus_handle = tree
                    .nodes
                    .get(&tag)
                    .and_then(|node| node.focus_handle.clone());
                let around = if takes_focus {
                    tree.focusable_ancestors(tag)
                } else {
                    Vec::new()
                };
                (
                    select_on_focus,
                    boundary,
                    focus_handle,
                    takes_focus,
                    around,
                    has_text_color_style,
                )
            };

            if let Some(boundary) = boundary_for_input {
                boundary.update(cx, |boundary, cx| boundary.start_caret_blink(cx));
                if select_on_focus {
                    let tree = this.tree.clone();
                    let boundary_weak = boundary.downgrade();
                    window.defer(cx, move |window, cx| {
                        let changed = {
                            let mut tree = tree.borrow_mut();
                            tree.nodes.get_mut(&tag).is_some_and(|node| {
                                crate::builtins::textinput::input::select_all_node(node, window, cx)
                            })
                        };
                        if changed {
                            let _ = boundary_weak.update(cx, |_, cx| cx.notify());
                        }
                    });
                }
            }

            let window_id = window.window_handle().window_id();
            if takes_focus {
                if let Some(handle) = focus_handle {
                    crate::focus_restore::note_focused(window, &handle, focus_visible, around, cx);
                }
                crate::focus_restore::record_focused(
                    window_id,
                    tag,
                    instance_id,
                    focus_visible,
                    cx,
                );
            } else {
                crate::focus_restore::clear_focused_window(window_id, cx);
            }

            notify_tag(&this.tree, tag, cx);
            if has_text_color_style {
                crate::interaction::refresh_text_colors(cx);
            }

            this.host.dispatch_event(
                tag,
                if is_text_input { "topFocus" } else { "focus" },
                &serde_json::json!({
                    "focusVisible": focus_visible,
                }),
            );
            this.frame_hook.arm(window);
        }));

        subscriptions.push(cx.on_blur(handle, window, move |this, window, cx| {
            crate::focus_restore::clear_focused_if(window.window_handle().window_id(), tag, cx);
            if this.focused_tag.get() == Some(tag) {
                this.focused_tag.set(None);
            }
            let (end_editing_payload, boundary_for_input, has_text_color_style) = {
                let mut tree = this.tree.borrow_mut();
                let mut has_text_color_style = false;
                let payload = if let Some(node) = tree.nodes.get_mut(&tag) {
                    node.focused.set(false);
                    node.focus_visible.set(false);
                    has_text_color_style = node.has_text_color_style();
                    if is_text_input {
                        node.input_mut().on_blur();
                        Some((node.input().text.clone(), node.input().event_count))
                    } else {
                        None
                    }
                } else {
                    None
                };
                if tree
                    .nodes
                    .get(&tag)
                    .is_some_and(|node| node.has_state_transform())
                {
                    tree.recompute_subtree_bounds_for_tag(tag);
                }
                let boundary = if is_text_input {
                    tree.boundaries.get(&tag).cloned()
                } else {
                    None
                };
                (payload, boundary, has_text_color_style)
            };

            if let Some(boundary) = boundary_for_input {
                boundary.update(cx, |boundary, cx| {
                    boundary.stop_caret_blink();
                    cx.notify();
                });
            } else {
                notify_tag(&this.tree, tag, cx);
            }
            if has_text_color_style {
                crate::interaction::refresh_text_colors(cx);
            }

            if let Some((text, event_count)) = end_editing_payload {
                this.host.dispatch_event(
                    tag,
                    "topEndEditing",
                    &serde_json::json!({
                        "text": text,
                        "eventCount": event_count,
                    }),
                );
            }
            this.host.dispatch_event(
                tag,
                if is_text_input { "topBlur" } else { "blur" },
                &serde_json::json!({}),
            );
            this.frame_hook.arm(window);
        }));

        subscriptions
    }
}

/// Plain, non-Entity node arena shared between `ViewStore`, `SurfaceRootView`,
/// and every `RNBoundaryView`. Mutating nodes here touches zero GPUI entity
/// generations.
pub(crate) struct NodeTree {
    pub(crate) nodes: HashMap<i32, Box<RNNode>>,
    /// Coarse GPUI boundary entities, keyed by the Fabric tag at the boundary root.
    pub(crate) boundaries: HashMap<i32, Entity<RNBoundaryView>>,
    /// Per-surface root tags (ordered).
    pub(crate) root_tags: HashMap<i32, Vec<i32>>,
    /// Tags currently spliced into `OverlayHost` as visible portals.
    pub(crate) portal_tags: HashSet<i32>,
    /// Surface IDs hosted inside `OverlayHost` as overlay surfaces.
    pub(crate) overlay_surfaces: HashSet<i32>,
    /// Mounted `DesktopScrollBar` node tags, synced to their nearest ancestor
    /// `ScrollView` after each mount batch regardless of insertion order or
    /// viewport culling.
    pub(crate) scrollbars: HashSet<i32>,
    /// Mounted `ScrollView` node tags that have `pinToEnd` enabled, kept in a
    /// side set so batches without pinned scrollers pay zero node scans.
    pub(crate) pinned_scrolls: HashSet<i32>,
    /// Cached per-node enclosing boundary tag (`Some(boundary_tag)` for the
    /// nearest strict ancestor boundary, or `None` => `SurfaceRootView`).
    pub(crate) enclosing_boundary: HashMap<i32, Option<i32>>,
    /// Weak handles to each surface's root view so notifications never read `ViewStore`.
    pub(crate) roots: HashMap<i32, WeakEntity<SurfaceRootView>>,
    /// Currently focused tag, updated in O(1) by `FocusRegistry`.
    pub(crate) focused_tag: Rc<Cell<Option<i32>>>,
    /// Shared host and frame hook so `render()` never needs `store.read(cx)`.
    pub(crate) host: Host,
    pub(crate) frame_hook: FrameHook,
}

/// Minimum table capacity before shrinking is considered, avoiding churn on
/// small steady-state trees.
const SHRINK_MIN_CAPACITY: usize = 256;

/// Releases excess backing table capacity once a map falls below a 25% load
/// ratio, keeping 2x headroom above `len` (or 0 when empty) to avoid rehashing
/// on small oscillations.
pub(crate) fn shrink_hash_map_if_oversized<K, V, S>(map: &mut HashMap<K, V, S>)
where
    K: Eq + std::hash::Hash,
    S: std::hash::BuildHasher,
{
    let cap = map.capacity();
    let len = map.len();
    if cap > SHRINK_MIN_CAPACITY && len.saturating_mul(4) < cap {
        map.shrink_to(len.saturating_mul(2));
    }
}

pub(crate) fn shrink_hash_set_if_oversized<T, S>(set: &mut HashSet<T, S>)
where
    T: Eq + std::hash::Hash,
    S: std::hash::BuildHasher,
{
    let cap = set.capacity();
    let len = set.len();
    if cap > SHRINK_MIN_CAPACITY && len.saturating_mul(4) < cap {
        set.shrink_to(len.saturating_mul(2));
    }
}

impl NodeTree {
    pub(crate) fn new(host: Host, frame_hook: FrameHook) -> Self {
        Self {
            nodes: HashMap::new(),
            boundaries: HashMap::new(),
            root_tags: HashMap::new(),
            portal_tags: HashSet::new(),
            overlay_surfaces: HashSet::new(),
            scrollbars: HashSet::new(),
            pinned_scrolls: HashSet::new(),
            enclosing_boundary: HashMap::new(),
            roots: HashMap::new(),
            focused_tag: Rc::new(Cell::new(None)),
            host,
            frame_hook,
        }
    }

    /// Shrinks backing hash tables that grew far beyond their live entry count.
    pub(crate) fn shrink_maps_if_oversized(&mut self) {
        shrink_hash_map_if_oversized(&mut self.nodes);
        shrink_hash_map_if_oversized(&mut self.enclosing_boundary);
        shrink_hash_map_if_oversized(&mut self.boundaries);
        shrink_hash_set_if_oversized(&mut self.portal_tags);
        shrink_hash_set_if_oversized(&mut self.scrollbars);
        shrink_hash_set_if_oversized(&mut self.pinned_scrolls);
    }

    /// Coarse GPUI `Entity<RNBoundaryView>` boundary predicate.
    pub(crate) fn needs_boundary(node: &RNNode, is_visible_portal: bool) -> bool {
        is_visible_portal
            || node.scroll.as_ref().is_some_and(|s| s.enabled)
            || node.component == "TextInput"
            || node.component == crate::builtins::activity_indicator::COMPONENT
            || node.component == crate::builtins::native_root::COMPONENT
            || node.component == crate::builtins::native_slot::COMPONENT
            || node.renders_native_surface
    }

    pub(crate) fn is_boundary(&self, tag: i32) -> bool {
        self.boundaries.contains_key(&tag)
    }

    /// The boundary entity that repaints changes *inside* `tag`: `tag` itself
    /// if `tag` is a boundary, otherwise its nearest ancestor boundary (`None`
    /// means the surface root).
    pub(crate) fn target_boundary_of(&self, tag: i32) -> Option<i32> {
        if self.boundaries.contains_key(&tag) {
            return Some(tag);
        }
        self.enclosing_boundary.get(&tag).copied().flatten()
    }

    /// The nearest *strict ancestor* boundary of `tag` (`None` means the
    /// surface root). Used when `tag` is itself a boundary whose outer box
    /// (`frame`, `display_none`, `parent_scale`, mount/unmount) changed.
    pub(crate) fn parent_boundary_of(&self, tag: i32) -> Option<i32> {
        self.enclosing_boundary.get(&tag).copied().flatten()
    }

    /// Recomputes `enclosing_boundary` for `start_tag` and every descendant.
    pub(crate) fn recompute_enclosing_boundaries(&mut self, start_tag: i32) {
        let start_enclosing = self.walk_enclosing_boundary(start_tag);
        let mut stack = vec![(start_tag, start_enclosing)];
        while let Some((tag, enclosing)) = stack.pop() {
            self.enclosing_boundary.insert(tag, enclosing);
            let child_enclosing = if self.boundaries.contains_key(&tag) {
                Some(tag)
            } else {
                enclosing
            };
            if let Some(node) = self.nodes.get(&tag) {
                for &child in &node.children {
                    stack.push((child, child_enclosing));
                }
            }
        }
    }

    fn walk_enclosing_boundary(&self, tag: i32) -> Option<i32> {
        let mut parent = self.nodes.get(&tag)?.parent;
        while let Some(p) = parent {
            if self.boundaries.contains_key(&p) {
                return Some(p);
            }
            parent = self.nodes.get(&p).and_then(|n| n.parent);
        }
        None
    }

    /// Boundary entity count and maximum nesting depth (counting coarse
    /// boundary ancestors; `SurfaceRootView` is depth 0, a direct child
    /// boundary is depth 1).
    pub(crate) fn boundary_stats(&self) -> (usize, usize) {
        let mut max_depth = 0usize;
        for &btag in self.boundaries.keys() {
            let mut depth = 1usize;
            let mut cursor = self.parent_boundary_of(btag);
            while let Some(ancestor) = cursor {
                depth += 1;
                cursor = self.parent_boundary_of(ancestor);
            }
            max_depth = max_depth.max(depth);
        }
        (self.boundaries.len(), max_depth)
    }

    /// Returns the tags from the currently focused node up to (and excluding)
    /// `boundary_tag` so recursive Yoga culling never skips a focused path.
    pub(crate) fn collect_focused_path(&self, boundary_tag: i32, window: &Window) -> Vec<i32> {
        let mut focused = self.focused_tag.get().filter(|tag| {
            self.nodes
                .get(tag)
                .and_then(|n| n.focus_handle.as_ref())
                .is_some_and(|h| h.is_focused(window))
        });
        // Fallback if focus was set programmatically before `on_focus` fired.
        if focused.is_none() {
            focused = self.nodes.iter().find_map(|(&tag, node)| {
                node.focus_handle
                    .as_ref()
                    .is_some_and(|h| h.is_focused(window))
                    .then_some(tag)
            });
            if focused.is_some() {
                self.focused_tag.set(focused);
            }
        }
        let Some(start) = focused else {
            return Vec::new();
        };
        let mut path = Vec::new();
        let mut cursor = Some(start);
        let mut reached_boundary = false;
        while let Some(tag) = cursor {
            if tag == boundary_tag {
                reached_boundary = true;
                break;
            }
            path.push(tag);
            cursor = self.nodes.get(&tag).and_then(|n| n.parent);
        }
        if reached_boundary {
            path
        } else {
            Vec::new()
        }
    }

    /// Bottom-up post-order pass computing `subtree_bounds` and `subtree_flags`
    /// for `root_tag` and all its descendants.
    pub(crate) fn compute_subtree_bounds_postorder(&mut self, root_tag: i32) {
        let mut order = Vec::new();
        let mut stack = vec![root_tag];
        while let Some(tag) = stack.pop() {
            order.push(tag);
            if let Some(node) = self.nodes.get(&tag) {
                for &child in &node.children {
                    stack.push(child);
                }
            }
        }
        for &tag in order.iter().rev() {
            self.recompute_single_node_subtree_bounds(tag);
        }
    }

    /// O(depth) ancestor update after `AnimatedProps` or local node mutation.
    pub(crate) fn recompute_subtree_bounds_for_tag(&mut self, tag: i32) {
        let mut current = Some(tag);
        while let Some(t) = current {
            let Some((parent, flags_changed)) = self.recompute_single_node_subtree_bounds(t) else {
                break;
            };
            let Some(p) = parent else {
                break;
            };
            // A clipping ancestor's own bounds already cap its children's
            // visual extent, so stop at a clipping parent unless `subtree_flags`
            // (e.g. `HAS_TRANSITION`) changed and must continue propagating up.
            if !flags_changed && self.nodes.get(&p).is_some_and(|node| clips_children(node)) {
                break;
            }
            current = Some(p);
        }
    }

    fn recompute_single_node_subtree_bounds(&mut self, tag: i32) -> Option<(Option<i32>, bool)> {
        let (parent, clips, children_snapshot, own_frame, own_flags, own_extent, transform) = {
            let node = self.nodes.get(&tag)?;
            let frame = node.own_layout_frame_cached();
            let own_extent = own_visual_extent(node, frame);
            let mut flags = SubtreeFlags::EMPTY;
            if node.transition.is_some() {
                flags = flags.union(SubtreeFlags::HAS_TRANSITION);
            }
            if node.component == crate::builtins::native_root::COMPONENT {
                flags = flags.union(SubtreeFlags::HAS_NATIVE_ROOT);
            }
            let transform = node.gpui_transform((1.0, 1.0));
            (
                node.parent,
                clips_children(node),
                node.children.clone(),
                frame,
                flags,
                own_extent,
                transform,
            )
        };

        let mut flags = own_flags;
        let mut bounds: Option<RectF> = non_empty_rect(own_extent);

        for child_tag in children_snapshot {
            let Some(child) = self.nodes.get(&child_tag) else {
                continue;
            };
            flags = flags.union(child.subtree_flags);
            if clips || child.view.display_none {
                continue;
            }
            if let Some(child_rect) = non_empty_rect(child.subtree_bounds) {
                let child_frame = child.own_layout_frame_cached();
                let shifted = RectF {
                    x: child_rect.x + child_frame.x,
                    y: child_rect.y + child_frame.y,
                    w: child_rect.w,
                    h: child_rect.h,
                };
                bounds = Some(match bounds {
                    Some(acc) => union_rect(acc, shifted),
                    None => shifted,
                });
            }
        }

        let mut final_bounds = bounds.unwrap_or(RectF {
            x: 0.0,
            y: 0.0,
            w: own_frame.w.max(0.0),
            h: own_frame.h.max(0.0),
        });

        if let Some(matrix) = transform {
            final_bounds = transform_rect_aabb(final_bounds, matrix);
        }

        let mut flags_changed = false;
        if let Some(node) = self.nodes.get_mut(&tag) {
            flags_changed = node.subtree_flags != flags;
            node.subtree_bounds = final_bounds;
            node.subtree_flags = flags;
        }
        Some((parent, flags_changed))
    }

    pub(crate) fn focusable_ancestors(&self, tag: i32) -> Vec<i32> {
        let mut ancestors = Vec::new();
        let mut parent = self.nodes.get(&tag).and_then(|n| n.parent);
        while let Some(p) = parent {
            let Some(node) = self.nodes.get(&p) else {
                break;
            };
            if node.takes_focus() {
                ancestors.push(p);
            }
            // Do not let unmount focus restoration escape out of a modal
            // container into background ancestors.
            let is_modal = node.view.accessibility_modal
                || crate::extensions::component_portal(&node.component, &node.extension_props)
                    .is_some_and(|portal| portal.visible);
            if is_modal {
                break;
            }
            parent = node.parent;
        }
        ancestors
    }

    pub(crate) fn mounted_focus_handle(&self, tag: i32) -> Option<FocusHandle> {
        let mut current = tag;
        let mut parent = self.nodes.get(&current)?.parent;
        while let Some(p) = parent {
            let node = self.nodes.get(&p)?;
            if !node.children.contains(&current) {
                return None;
            }
            current = p;
            parent = node.parent;
        }
        self.nodes.get(&tag)?.focus_handle.clone()
    }

    /// Returns `true` when `tag` and every ancestor above it are visible
    /// (neither `display: none`, `accessibilityElementsHidden`,
    /// `importantForAccessibility="no-hide-descendants"`, nor an invisible
    /// portal such as `<Modal visible={false}>`).
    pub(crate) fn is_node_visible_in_tree(&self, tag: i32) -> bool {
        let mut current = Some(tag);
        while let Some(id) = current {
            let Some(node) = self.nodes.get(&id) else {
                return false;
            };
            if node.view.display_none
                || node.view.accessibility_hidden
                || node.view.accessibility_important == 3
                || crate::extensions::component_portal(&node.component, &node.extension_props)
                    .is_some_and(|portal| !portal.visible)
            {
                return false;
            }
            current = node.parent;
        }
        true
    }

    /// Returns `tag`'s `FocusHandle` only when the view is still attached to a
    /// live mounted chain, focusable, enabled, and neither itself nor any
    /// ancestor is hidden (`display: none`, `accessibilityElementsHidden`, or
    /// `importantForAccessibility="no-hide-descendants"`).
    pub(crate) fn restorable_focus_handle(&self, tag: i32) -> Option<FocusHandle> {
        let handle = self.mounted_focus_handle(tag)?;
        let node = self.nodes.get(&tag)?;
        if !node.takes_focus()
            || node.view.accessibility_disabled
            || node.inherited.hidden_by_hidden_ancestor
            || node.inherited.hidden_by_hiding_ancestor
            || !self.is_node_visible_in_tree(tag)
        {
            return None;
        }
        Some(handle)
    }

    pub(crate) fn nearest_focus_handle(&self, tag: i32) -> Option<FocusHandle> {
        self.nearest_focus_handle_where(tag, true)
            .or_else(|| self.nearest_focus_handle_where(tag, false))
    }

    pub(crate) fn nearest_focus_handle_where(
        &self,
        tag: i32,
        focusable_only: bool,
    ) -> Option<FocusHandle> {
        let mut current = Some(tag);
        while let Some(t) = current {
            let node = self.nodes.get(&t)?;
            if let Some(handle) = node
                .focus_handle
                .as_ref()
                .filter(|_| !focusable_only || node.takes_focus())
            {
                return Some(handle.clone());
            }
            current = node.parent;
        }
        None
    }

    pub(crate) fn component_node(&self, tag: i32) -> Option<crate::extensions::ComponentNode> {
        let node = self.nodes.get(&tag)?;
        Some(crate::extensions::ComponentNode {
            component: node.component.to_string(),
            tag: node.tag,
            frame: node.frame,
            scale: (node.inherited.scale.0.abs(), node.inherited.scale.1.abs()),
            props: node.extension_props.clone(),
            parent: node.parent,
            children: node
                .children
                .iter()
                .filter_map(|&child| self.component_node(child))
                .collect(),
        })
    }

    pub(crate) fn renderer_node(
        &self,
        tag: i32,
        renderer: &dyn crate::extensions::ComponentRenderer,
    ) -> Option<crate::extensions::ComponentNode> {
        if renderer.reads_children() {
            self.component_node(tag)
        } else {
            self.nodes
                .get(&tag)
                .map(|node| node.component_node_shallow())
        }
    }

    pub(crate) fn surface_after(&self, tag: i32) -> Option<gpui::CompositionSurfaceId> {
        let node = self.nodes.get(&tag)?;
        if let Some(surface) = &node.native_surface {
            return Some(surface.above());
        }
        if node.native_surface_descendants == 0 {
            return None;
        }
        node.children
            .iter()
            .rev()
            .find_map(|&child| self.surface_after(child))
    }

    pub(crate) fn in_transparent_subtree(&self, tag: i32) -> bool {
        let mut current = Some(tag);
        while let Some(t) = current {
            let Some(node) = self.nodes.get(&t) else {
                break;
            };
            if node.is_transparent() {
                return true;
            }
            current = node.parent;
        }
        false
    }

    pub(crate) fn in_host_container(&self, tag: i32) -> bool {
        let mut parent = self.nodes.get(&tag).and_then(|n| n.parent);
        while let Some(p) = parent {
            let Some(node) = self.nodes.get(&p) else {
                return false;
            };
            if node.host_container && node.host_component.is_some() {
                return true;
            }
            parent = node.parent;
        }
        false
    }

    pub(crate) fn shares_pointer_with_native(&self, tag: i32) -> bool {
        let Some(node) = self.nodes.get(&tag) else {
            return false;
        };
        node.component == crate::builtins::native_root::COMPONENT || self.in_host_container(tag)
    }

    pub(crate) fn is_mask(&self, tag: i32) -> bool {
        self.nodes
            .get(&tag)
            .and_then(|n| n.parent)
            .and_then(|p| self.nodes.get(&p))
            .is_some_and(|parent| parent.mask_children && parent.children.first() == Some(&tag))
    }

    #[cfg(debug_assertions)]
    pub(crate) fn absolute_origin_walked(&self, tag: i32, cx: &App) -> gpui::Point<gpui::Pixels> {
        let Some(start) = self.nodes.get(&tag) else {
            return point(px(0.0), px(0.0));
        };
        let mut chain = Vec::new();
        let mut cursor = Some(tag);
        while let Some(cur) = cursor {
            let Some(node) = self.nodes.get(&cur) else {
                break;
            };
            let frame = node.own_layout_frame(cx);
            let scroll = node.scroll_offset();
            chain.push(crate::node_view::OriginStep {
                frame: (frame.x, frame.y),
                transform: node.local_transform(),
                scroll: (scroll.x, scroll.y),
                is_scroll: node.scroll.is_some(),
            });
            cursor = node.parent;
        }
        chain.reverse();
        let (x, y) = crate::node_view::accumulate_origin(&chain);
        let origin_delta = start.absolute_origin();
        let _ = origin_delta;
        point(px(x), px(y))
    }

    pub(crate) fn transform_inverses(&self, tag: i32) -> Vec<gpui::TransformationMatrix> {
        let mut inverses = Vec::new();
        let mut current = Some(tag);
        while let Some(t) = current {
            let Some(node) = self.nodes.get(&t) else {
                break;
            };
            if let Some(matrix) = node.gpui_transform(node.inherited.parent_scale) {
                let origin = node.absolute_origin();
                let about = gpui::TransformationMatrix::about(
                    f32::from(origin.x),
                    f32::from(origin.y),
                    matrix,
                );
                if let Some(inverse) = about.inverse() {
                    inverses.push(inverse);
                }
            }
            current = node.parent;
        }
        inverses.reverse();
        inverses
    }

    pub(crate) fn transformed_bounds(
        &self,
        tag: i32,
        rect: (f32, f32, f32, f32),
    ) -> (f32, f32, f32, f32) {
        let inverses = self.transform_inverses(tag);
        if inverses.is_empty() {
            return rect;
        }
        let forwards: Vec<_> = inverses
            .iter()
            .rev()
            .filter_map(|inverse| inverse.inverse())
            .collect();
        let (x, y, w, h) = rect;
        let corners = [(x, y), (x + w, y), (x, y + h), (x + w, y + h)].map(|(cx_, cy)| {
            forwards
                .iter()
                .fold(point(px(cx_), px(cy)), |p, m| m.transform_logical_point(p))
        });
        let xs = corners.map(|p| f32::from(p.x));
        let ys = corners.map(|p| f32::from(p.y));
        let (min_x, max_x) = xs
            .iter()
            .fold((f32::MAX, f32::MIN), |(lo, hi), v| (lo.min(*v), hi.max(*v)));
        let (min_y, max_y) = ys
            .iter()
            .fold((f32::MAX, f32::MIN), |(lo, hi), v| (lo.min(*v), hi.max(*v)));
        (min_x, min_y, max_x - min_x, max_y - min_y)
    }

    pub(crate) fn accessibility_escape_target(&self, tag: i32) -> Option<i32> {
        let mut current = Some(tag);
        while let Some(t) = current {
            let node = self.nodes.get(&t)?;
            if node.view.accessibility_has_escape_listener {
                return Some(node.tag);
            }
            current = node.parent;
        }
        None
    }

    pub(crate) fn accessible_group_text(&self, tag: i32) -> String {
        fn collect(tag: i32, active_tag: i32, tree: &NodeTree, output: &mut String) {
            if tag == active_tag {
                return;
            }
            let Some(view) = tree.nodes.get(&tag) else {
                return;
            };
            if view.component == "Paragraph" {
                if view.view.accessibility_hidden || view.view.accessibility_important == 3 {
                    return;
                }
                if let Some(paragraph) = &view.paragraph {
                    let text = crate::text::paragraph_plain_text(paragraph);
                    if !text.is_empty() {
                        if !output.is_empty() {
                            output.push(' ');
                        }
                        output.push_str(&text);
                    }
                }
                for &child_tag in &view.children {
                    collect(child_tag, active_tag, tree, output);
                }
                return;
            }
            if view.view.accessible || view.focusable {
                return;
            }
            for &child_tag in &view.children {
                collect(child_tag, active_tag, tree, output);
            }
        }
        let mut text = String::new();
        if let Some(node) = self.nodes.get(&tag) {
            for &child_tag in &node.children {
                collect(child_tag, tag, self, &mut text);
            }
        }
        text
    }

    pub(crate) fn accessibility_labelled_by_text(&self, tag: i32) -> String {
        let Some(node) = self.nodes.get(&tag) else {
            return String::new();
        };
        if node.view.accessibility_labelled_by.is_empty() {
            return String::new();
        }
        fn collect(tag: i32, active_tag: i32, tree: &NodeTree, output: &mut String) {
            if tag == active_tag {
                return;
            }
            let Some(view) = tree.nodes.get(&tag) else {
                return;
            };
            if !view.view.accessibility_label.is_empty() {
                output.push_str(&view.view.accessibility_label);
                return;
            }
            if view.component == "Paragraph" {
                if let Some(paragraph) = &view.paragraph {
                    let text = crate::text::paragraph_plain_text(paragraph);
                    if !text.is_empty() {
                        if !output.is_empty() {
                            output.push(' ');
                        }
                        output.push_str(&text);
                    }
                }
                for &child_tag in &view.children {
                    collect(child_tag, active_tag, tree, output);
                }
                return;
            }
            for &child_tag in &view.children {
                collect(child_tag, active_tag, tree, output);
            }
        }
        let mut labels = Vec::new();
        for native_id in &node.view.accessibility_labelled_by {
            let Some(found_tag) = self.nodes.iter().find_map(|(&other_tag, other)| {
                if other_tag == tag {
                    return None;
                }
                (other.view.accessibility_native_id == *native_id).then_some(other_tag)
            }) else {
                continue;
            };
            let mut label = String::new();
            collect(found_tag, tag, self, &mut label);
            if !label.is_empty() {
                labels.push(label);
            }
        }
        labels.join(" ")
    }

    pub(crate) fn virtual_view_geometry(
        &self,
        tag: i32,
    ) -> Option<(crate::virtual_view::Rect, crate::virtual_view::Rect, bool)> {
        let self_node = self.nodes.get(&tag)?;
        let mut parent = self_node.parent;
        while let Some(p) = parent {
            let node = self.nodes.get(&p)?;
            if let Some(scroll) = &node.scroll {
                let offset = node.scroll_offset();
                let (x, y) = (
                    self_node.inherited.origin_unscrolled.0 - node.inherited.origin_unscrolled.0,
                    self_node.inherited.origin_unscrolled.1 - node.inherited.origin_unscrolled.1,
                );
                return Some((
                    crate::virtual_view::Rect {
                        x,
                        y,
                        w: self_node.frame.w,
                        h: self_node.frame.h,
                    },
                    crate::virtual_view::Rect {
                        x: offset.x,
                        y: offset.y,
                        w: node.frame.w,
                        h: node.frame.h,
                    },
                    scroll.horizontal,
                ));
            }
            parent = node.parent;
        }
        None
    }

    pub(crate) fn visible_anchor(&self, scroll_tag: i32, min_index: usize) -> Option<(i32, f32)> {
        let scroll_node = self.nodes.get(&scroll_tag)?;
        let horizontal = scroll_node.scroll.as_ref()?.horizontal;
        let offset = scroll_node.scroll_offset();
        let start = if horizontal { offset.x } else { offset.y };
        let &content_tag = scroll_node.children.first()?;
        let content = self.nodes.get(&content_tag)?;
        content
            .children
            .iter()
            .skip(min_index)
            .find_map(|&child_tag| {
                let frame = self.nodes.get(&child_tag)?.frame;
                let (from, length) = if horizontal {
                    (frame.x, frame.w)
                } else {
                    (frame.y, frame.h)
                };
                (from + length > start).then_some((child_tag, from))
            })
    }

    pub(crate) fn item_start(&self, scroll_tag: i32, anchor_tag: i32) -> Option<f32> {
        let scroll_node = self.nodes.get(&scroll_tag)?;
        let horizontal = scroll_node.scroll.as_ref()?.horizontal;
        let &content_tag = scroll_node.children.first()?;
        let content = self.nodes.get(&content_tag)?;
        if !content.children.contains(&anchor_tag) {
            return None;
        }
        let frame = self.nodes.get(&anchor_tag)?.frame;
        Some(if horizontal { frame.x } else { frame.y })
    }

    /// Collects the GPUI entity to notify for `tag` (`Boundary` or `SurfaceRoot`).
    pub(crate) fn notification_target(&self, tag: i32) -> Option<NotifyTarget> {
        if let Some(boundary_tag) = self.target_boundary_of(tag) {
            if let Some(entity) = self.boundaries.get(&boundary_tag) {
                return Some(NotifyTarget::Boundary(entity.clone()));
            }
        }
        let surface_id = self.nodes.get(&tag)?.surface_id;
        let root = self.roots.get(&surface_id)?.upgrade()?;
        Some(NotifyTarget::Root(root))
    }

    /// Collects the *parent* boundary (or surface root) for `tag`, used when
    /// `tag` is itself a boundary whose outer placement changed.
    pub(crate) fn parent_notification_target(&self, tag: i32) -> Option<NotifyTarget> {
        if let Some(parent_btag) = self.parent_boundary_of(tag) {
            if let Some(entity) = self.boundaries.get(&parent_btag) {
                return Some(NotifyTarget::Boundary(entity.clone()));
            }
        }
        let surface_id = self.nodes.get(&tag)?.surface_id;
        let root = self.roots.get(&surface_id)?.upgrade()?;
        Some(NotifyTarget::Root(root))
    }
}

#[derive(Clone)]
pub(crate) enum NotifyTarget {
    Boundary(Entity<RNBoundaryView>),
    Root(Entity<SurfaceRootView>),
}

impl NotifyTarget {
    pub(crate) fn entity_id(&self) -> EntityId {
        match self {
            NotifyTarget::Boundary(entity) => entity.entity_id(),
            NotifyTarget::Root(entity) => entity.entity_id(),
        }
    }

    pub(crate) fn notify(self, cx: &mut App) {
        match self {
            NotifyTarget::Boundary(entity) => {
                entity.update(cx, |_, cx| cx.notify());
            }
            NotifyTarget::Root(entity) => {
                entity.update(cx, |_, cx| cx.notify());
            }
        }
    }
}

/// Deduplicated batch of boundaries/roots to notify after `NodeTree` mutations.
#[derive(Default)]
pub(crate) struct DirtyBoundaries {
    seen: HashSet<EntityId>,
    targets: Vec<NotifyTarget>,
}

impl DirtyBoundaries {
    pub(crate) fn push(&mut self, target: Option<NotifyTarget>) {
        if let Some(target) = target {
            if self.seen.insert(target.entity_id()) {
                self.targets.push(target);
            }
        }
    }

    pub(crate) fn mark_tag(&mut self, tree: &NodeTree, tag: i32) {
        self.push(tree.notification_target(tag));
    }

    pub(crate) fn mark_parent_of(&mut self, tree: &NodeTree, tag: i32) {
        self.push(tree.parent_notification_target(tag));
    }

    pub(crate) fn mark_boundary(&mut self, entity: Entity<RNBoundaryView>) {
        self.push(Some(NotifyTarget::Boundary(entity)));
    }

    /// Marks every coarse boundary nested strictly beneath `root_tag`. Used
    /// when an ancestor's transparency flips so hidden child boundaries (such
    /// as `ActivityIndicatorView`) wake up or stop requesting frames.
    pub(crate) fn mark_descendant_boundaries(&mut self, tree: &NodeTree, root_tag: i32) {
        let mut stack: Vec<i32> = tree
            .nodes
            .get(&root_tag)
            .map(|n| n.children.clone())
            .unwrap_or_default();
        while let Some(tag) = stack.pop() {
            if let Some(boundary) = tree.boundaries.get(&tag) {
                self.mark_boundary(boundary.clone());
            }
            if let Some(node) = tree.nodes.get(&tag) {
                stack.extend_from_slice(&node.children);
            }
        }
    }

    pub(crate) fn flush(self, cx: &mut App) {
        for target in self.targets {
            target.notify(cx);
        }
    }
}

/// Notifies the enclosing coarse boundary (or surface root) of `tag` without
/// holding any borrow of `tree`.
pub(crate) fn notify_tag(tree: &Rc<RefCell<NodeTree>>, tag: i32, cx: &mut App) {
    let target = tree.borrow().notification_target(tag);
    if let Some(target) = target {
        target.notify(cx);
    }
}

/// Deduplicates and notifies the enclosing coarse boundaries for all `tags`.
pub(crate) fn notify_tags(
    tree: &Rc<RefCell<NodeTree>>,
    tags: impl IntoIterator<Item = i32>,
    cx: &mut App,
) {
    let dirty = {
        let tree = tree.borrow();
        let mut dirty = DirtyBoundaries::default();
        for tag in tags {
            dirty.mark_tag(&tree, tag);
        }
        dirty
    };
    dirty.flush(cx);
}

/// Notifies both `tag`'s boundary and its parent boundary (for outer placement
/// changes).
pub(crate) fn notify_boundary_and_parent(tree: &Rc<RefCell<NodeTree>>, tag: i32, cx: &mut App) {
    let dirty = {
        let tree = tree.borrow();
        let mut dirty = DirtyBoundaries::default();
        dirty.mark_tag(&tree, tag);
        dirty.mark_parent_of(&tree, tag);
        dirty
    };
    dirty.flush(cx);
}

/// Ensures `tag` has a `FocusHandle` and `FocusRegistry` subscriptions. Drops
/// `tree` borrow before touching `FocusRegistry` or external hooks.
pub(crate) fn ensure_focus_handle(
    tree: &Rc<RefCell<NodeTree>>,
    focus_registry: &WeakEntity<FocusRegistry>,
    tag: i32,
    window: &mut Window,
    cx: &mut App,
) -> Option<FocusHandle> {
    let (existing, existing_is_external, interactive, takes_tab_stop, is_text_input) = {
        let tree = tree.borrow();
        let node = tree.nodes.get(&tag)?;
        (
            node.focus_handle.clone(),
            node.focus_handle_is_external,
            node.interactive.clone(),
            node.takes_focus() && node.allows_tab_stop(),
            node.component == "TextInput",
        )
    };
    let external = interactive.and_then(|component| component.focus_handle(cx));
    let (handle, is_external) = match external {
        Some(ext) => {
            if existing.as_ref() == Some(&ext) && existing_is_external {
                return Some(ext);
            }
            (ext, true)
        }
        None => {
            if let Some(handle) = existing.filter(|_| !existing_is_external) {
                return Some(handle);
            }
            (cx.focus_handle().tab_stop(takes_tab_stop), false)
        }
    };
    // Drop previous FocusRegistry subscriptions before registering on the
    // replacement handle so old handles never leak or fire duplicate events.
    let instance_id = crate::focus_restore::next_focus_instance_id();
    if let Some(node) = tree.borrow_mut().nodes.get_mut(&tag) {
        node.focus_subscriptions.clear();
    }
    let subscriptions = focus_registry
        .upgrade()
        .map(|registry| {
            registry.update(cx, |registry, cx| {
                registry.register_focus(tag, &handle, instance_id, is_text_input, window, cx)
            })
        })
        .unwrap_or_default();
    let is_focused = handle.is_focused(window);
    let mut adopted_focus_visible = false;
    {
        let mut tree = tree.borrow_mut();
        if let Some(node) = tree.nodes.get_mut(&tag) {
            node.focus_handle = Some(handle.clone());
            node.focus_subscriptions = subscriptions;
            node.focus_handle_is_external = is_external;
            node.focus_instance_id = instance_id;
            node.focused.set(is_focused);
            if is_focused {
                adopted_focus_visible = node.focus_visible.get();
                tree.focused_tag.set(Some(tag));
            } else {
                node.focus_visible.set(false);
                if tree.focused_tag.get() == Some(tag) {
                    tree.focused_tag.set(None);
                }
            }
        }
    }
    if is_focused {
        crate::focus_restore::record_focused(
            window.window_handle().window_id(),
            tag,
            instance_id,
            adopted_focus_visible,
            cx,
        );
    }
    Some(handle)
}

/// The focus handle a press on `tag` focuses, creating a deferred accessibility
/// handle on `tag` if no focusable ancestor exists.
pub(crate) fn press_focus_handle(
    tree: &Rc<RefCell<NodeTree>>,
    focus_registry: &WeakEntity<FocusRegistry>,
    tag: i32,
    window: &mut Window,
    cx: &mut App,
) -> Option<FocusHandle> {
    let (focusable, defers, fallback) = {
        let tree = tree.borrow();
        let node = tree.nodes.get(&tag)?;
        (
            tree.nearest_focus_handle_where(tag, true),
            node.focus_handle.is_none()
                && node.defers_focus_handle()
                && node.has_accessibility_focus_target(),
            tree.nearest_focus_handle(tag),
        )
    };
    if focusable.is_some() {
        return focusable;
    }
    if defers {
        let handle = ensure_focus_handle(tree, focus_registry, tag, window, cx);
        notify_tag(tree, tag, cx);
        return handle;
    }
    fallback
}

/// Whether `node` clips its descendants to its own `(0, 0, w, h)` box.
pub(crate) fn clips_children(node: &RNNode) -> bool {
    node.view.overflow_hidden
        || node.renderer_decoration.is_some_and(|d| d.clip)
        || node.scroll.is_some()
}

fn non_empty_rect(r: RectF) -> Option<RectF> {
    (r.w > 0.0 || r.h > 0.0).then_some(r)
}

pub(crate) fn union_rect(a: RectF, b: RectF) -> RectF {
    let min_x = a.x.min(b.x);
    let min_y = a.y.min(b.y);
    let max_x = (a.x + a.w).max(b.x + b.w);
    let max_y = (a.y + a.h).max(b.y + b.h);
    RectF {
        x: min_x,
        y: min_y,
        w: (max_x - min_x).max(0.0),
        h: (max_y - min_y).max(0.0),
    }
}

pub(crate) fn rects_intersect(a: RectF, b: RectF) -> bool {
    a.x < b.x + b.w && a.x + a.w > b.x && a.y < b.y + b.h && a.y + a.h > b.y
}

pub(crate) fn intersect_rect(a: RectF, b: RectF) -> RectF {
    let min_x = a.x.max(b.x);
    let min_y = a.y.max(b.y);
    let max_x = (a.x + a.w).min(b.x + b.w);
    let max_y = (a.y + a.h).min(b.y + b.h);
    RectF {
        x: min_x,
        y: min_y,
        w: (max_x - min_x).max(0.0),
        h: (max_y - min_y).max(0.0),
    }
}

fn own_visual_extent(node: &RNNode, frame: RectF) -> RectF {
    let w = frame.w.max(0.0);
    let h = frame.h.max(0.0);
    let slop = node.view.hit_slop;
    let outline = (node.view.outline_offset + node.view.outline_width).max(0.0)
        + if node.focusable { 2.0 } else { 0.0 };

    let mut min_x = -slop[0].max(0.0) - outline;
    let mut min_y = -slop[1].max(0.0) - outline;
    let mut max_x = w + slop[2].max(0.0) + outline;
    let mut max_y = h + slop[3].max(0.0) + outline;

    for shadow in &node.view.shadows {
        if shadow.inset {
            continue;
        }
        let pad = shadow.blur.max(0.0) * 3.0 + shadow.spread.max(0.0);
        min_x = min_x.min(shadow.dx - pad);
        min_y = min_y.min(shadow.dy - pad);
        max_x = max_x.max(w + shadow.dx + pad);
        max_y = max_y.max(h + shadow.dy + pad);
    }

    if !node.view.filter_json.is_empty() {
        for step in crate::filter::parse(&node.view.filter_json) {
            match step {
                crate::filter::Step::Blur(sigma) => {
                    let pad = sigma.max(0.0) * 3.0;
                    min_x = min_x.min(-pad);
                    min_y = min_y.min(-pad);
                    max_x = max_x.max(w + pad);
                    max_y = max_y.max(h + pad);
                }
                crate::filter::Step::DropShadow { dx, dy, sigma, .. } => {
                    let pad = sigma.max(0.0) * 3.0;
                    min_x = min_x.min(dx - pad);
                    min_y = min_y.min(dy - pad);
                    max_x = max_x.max(w + dx + pad);
                    max_y = max_y.max(h + dy + pad);
                }
                crate::filter::Step::Color(_) => {}
            }
        }
    }

    RectF {
        x: min_x,
        y: min_y,
        w: (max_x - min_x).max(0.0),
        h: (max_y - min_y).max(0.0),
    }
}

fn transform_rect_aabb(rect: RectF, matrix: gpui::TransformationMatrix) -> RectF {
    let corners = [
        (rect.x, rect.y),
        (rect.x + rect.w, rect.y),
        (rect.x, rect.y + rect.h),
        (rect.x + rect.w, rect.y + rect.h),
    ]
    .map(|(x, y)| matrix.transform_logical_point(point(px(x), px(y))));
    let mut min_x = f32::MAX;
    let mut min_y = f32::MAX;
    let mut max_x = f32::MIN;
    let mut max_y = f32::MIN;
    for c in corners {
        let x = f32::from(c.x);
        let y = f32::from(c.y);
        min_x = min_x.min(x);
        min_y = min_y.min(y);
        max_x = max_x.max(x);
        max_y = max_y.max(y);
    }
    RectF {
        x: min_x,
        y: min_y,
        w: (max_x - min_x).max(0.0),
        h: (max_y - min_y).max(0.0),
    }
}
