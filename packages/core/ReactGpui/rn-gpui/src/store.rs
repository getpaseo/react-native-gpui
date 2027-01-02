use crate::boundary_view::RNBoundaryView;
use crate::frame::FrameHook;
use crate::host::Host;
use crate::node_tree::{notify_tag, DirtyBoundaries, FocusRegistry, NodeTree};
use crate::node_view::{inherit, InheritInput, Inherited, RNNode};
use gpui::{
    div, point, prelude::*, px, AnyWindowHandle, App, Context, Entity, Global, IntoElement,
    MouseButton, NavigationDirection, Pixels, Point, Subscription, WeakEntity, Window,
};
use rn_gpui_sys::ffi::{MountBatch, MountKind, MountOp};
use std::cell::{Cell, RefCell};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::rc::Rc;
use std::sync::OnceLock;
use std::time::Instant;

pub(crate) fn benchmark_mode() -> Option<&'static str> {
    static MODE: OnceLock<Option<String>> = OnceLock::new();
    MODE.get_or_init(|| std::env::var("RN_GPUI_BENCH_MODE").ok())
        .as_deref()
}

pub const APP_SURFACE_ID: i32 = 1;

pub struct StoreGlobal(pub Entity<ViewStore>);
impl Global for StoreGlobal {}

/// Static global holding the shared `NodeTree`, `FocusRegistry`, and weak
/// `ViewStore` handle. Set once when `ViewStore` is constructed and never
/// mutated, so `SurfaceRootView::render()` and `NativeRootRenderer::content()`
/// can read `NodeTree` without ever calling `store.read(cx)`.
pub(crate) struct TreeGlobal {
    pub(crate) tree: Rc<RefCell<NodeTree>>,
    pub(crate) focus_registry: WeakEntity<FocusRegistry>,
    pub(crate) store: WeakEntity<ViewStore>,
}
impl Global for TreeGlobal {}

pub(crate) fn tree_from(cx: &App) -> Option<Rc<RefCell<NodeTree>>> {
    cx.try_global::<TreeGlobal>()
        .map(|global| global.tree.clone())
}

/// How often a surface is sent a new size during a live resize.
const RESIZE_INTERVAL: std::time::Duration = std::time::Duration::from_millis(50);

/// Number of deleted nodes in a single mount batch that triggers `TextService`
/// idle trimming (e.g. switching workspaces or closing a large pane).
const BULK_UNMOUNT_DELETE_THRESHOLD: usize = 64;
/// Smaller deletion count that still triggers trimming when it removes at least
/// 25% of mounted views.
const BULK_UNMOUNT_RATIO_MIN_DELETES: usize = 32;

/// The queue every host component report goes into, and the store's one
/// delivery point for them.
pub(crate) type HostReportQueue = crate::host_component::HostReportQueue;

/// How a surface's root is shown.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SurfaceKind {
    Window,
    Overlay,
    Embedded,
}

/// Which layer dispatches `topLayout` for laid-out nodes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LayoutEventOwner {
    ShadowTree,
    Store,
}

impl LayoutEventOwner {
    pub fn from_loom_flag(loom_renderer: bool) -> Self {
        if loom_renderer {
            Self::Store
        } else {
            Self::ShadowTree
        }
    }
}

pub struct ViewStore {
    pub host: Host,
    layout_event_owner: LayoutEventOwner,
    pub frame_hook: FrameHook,
    pub window: AnyWindowHandle,
    pub windows: HashMap<i32, AnyWindowHandle>,
    /// Plain Fabric node arena + coarse GPUI boundary entities.
    pub(crate) tree: Rc<RefCell<NodeTree>>,
    /// Zero-render entity owning `Window` focus/blur subscriptions.
    pub(crate) focus_registry: Entity<FocusRegistry>,
    pub(crate) accessibility_modal_tags: BTreeSet<i32>,
    pub roots: HashMap<i32, Entity<SurfaceRootView>>,
    pub primary_surface_id: i32,
    pub surface_content_sizes: HashMap<i32, (f32, f32)>,
    surface_size_observers: HashMap<
        i32,
        (
            crate::surface::SurfaceContentSize,
            gpui::WeakEntity<crate::surface::ReactSurface>,
        ),
    >,
    surface_origins: HashMap<i32, crate::surface::SurfaceOrigin>,
    pub overlay_host: Entity<OverlayHost>,
    pub hovered: RefCell<Vec<i32>>,
    pub pointer: Cell<Point<Pixels>>,
    pub pointer_inside: Cell<bool>,
    pub(crate) buttons_held: Cell<i32>,
    pub(crate) button_target: RefCell<Option<crate::events::Target>>,
    pub(crate) hover_retarget_pending: Rc<Cell<bool>>,
    pub(crate) scrolled_at: Rc<Cell<Option<std::time::Instant>>>,
    pub(crate) transitioning: RefCell<std::collections::HashSet<i32>>,
    pub top_inset: f32,
    pub active_touch_target: Option<crate::events::Target>,
    pub(crate) retained_subtrees: HashMap<i32, Vec<i32>>,
    snapshots: HashMap<i32, crate::extensions::NodeSnapshot>,
    log_mount_ops: bool,
    pub window_bounds_subscription: Option<Subscription>,
    pub window_state_subscription: Option<Subscription>,
    pub window_appearance_subscription: Option<Subscription>,
    pub navigation_keyboard_subscription: Option<Subscription>,
    pub(crate) host_reports: HostReportQueue,
    resizes_in_flight: HashMap<i32, std::time::Instant>,
    pending_resizes: HashMap<i32, (f32, f32, f32)>,
    sent_sizes: HashMap<i32, (f32, f32)>,
    #[cfg(test)]
    last_batch_deleted_nodes: usize,
}

impl ViewStore {
    pub fn new(
        host: Host,
        window: impl Into<AnyWindowHandle>,
        frame_hook: FrameHook,
        overlay_host: Entity<OverlayHost>,
        layout_event_owner: LayoutEventOwner,
        cx: &mut Context<Self>,
    ) -> Self {
        let window = window.into();
        note_surface_window(APP_SURFACE_ID, Some(window));
        let tree = Rc::new(RefCell::new(NodeTree::new(
            host.clone(),
            frame_hook.clone(),
        )));
        let focused_tag = tree.borrow().focused_tag.clone();
        let focus_registry = cx.new(|_| {
            FocusRegistry::new(tree.clone(), host.clone(), frame_hook.clone(), focused_tag)
        });
        cx.set_global(TreeGlobal {
            tree: tree.clone(),
            focus_registry: focus_registry.downgrade(),
            store: cx.entity().downgrade(),
        });
        Self {
            host,
            layout_event_owner,
            frame_hook,
            window,
            windows: HashMap::from([(APP_SURFACE_ID, window)]),
            tree,
            focus_registry,
            accessibility_modal_tags: BTreeSet::new(),
            roots: HashMap::new(),
            primary_surface_id: APP_SURFACE_ID,
            surface_content_sizes: HashMap::new(),
            surface_size_observers: HashMap::new(),
            surface_origins: HashMap::new(),
            overlay_host,
            hovered: RefCell::new(Vec::new()),
            pointer: Cell::new(point(px(0.), px(0.))),
            pointer_inside: Cell::new(false),
            buttons_held: Cell::new(0),
            button_target: RefCell::new(None),
            hover_retarget_pending: Rc::default(),
            scrolled_at: Rc::default(),
            transitioning: RefCell::default(),
            top_inset: 0.0,
            active_touch_target: None,
            retained_subtrees: HashMap::new(),
            snapshots: HashMap::new(),
            log_mount_ops: benchmark_mode().is_none(),
            window_bounds_subscription: None,
            window_state_subscription: None,
            window_appearance_subscription: None,
            navigation_keyboard_subscription: None,
            host_reports: std::rc::Rc::new(crate::host_component::HostReports::default()),
            resizes_in_flight: HashMap::new(),
            pending_resizes: HashMap::new(),
            sent_sizes: HashMap::new(),
            #[cfg(test)]
            last_batch_deleted_nodes: 0,
        }
    }

    #[cfg(test)]
    pub(crate) fn boundary_stats(&self, _cx: &App) -> (usize, usize) {
        self.tree.borrow().boundary_stats()
    }

    #[cfg(test)]
    pub(crate) fn node_render_count(&self, tag: i32, _cx: &App) -> u64 {
        self.tree
            .borrow()
            .nodes
            .get(&tag)
            .map_or(0, |node| node.render_count_val())
    }

    #[cfg(test)]
    pub(crate) fn root_render_count(&self, surface_id: i32, cx: &App) -> u64 {
        self.roots
            .get(&surface_id)
            .map_or(0, |root| root.read(cx).render_count.get())
    }

    #[cfg(test)]
    pub(crate) fn node_scroll_offset(&self, tag: i32, _cx: &App) -> Point<f32> {
        self.tree
            .borrow()
            .nodes
            .get(&tag)
            .map_or_else(Point::default, |node| node.scroll_offset())
    }

    #[cfg(test)]
    pub(crate) fn notify_all_boundaries(&self, cx: &mut Context<Self>) {
        let boundaries: Vec<_> = self.tree.borrow().boundaries.values().cloned().collect();
        for boundary in boundaries {
            boundary.update(cx, |_, cx| cx.notify());
        }
        let roots: Vec<_> = self.roots.values().cloned().collect();
        for root in roots {
            root.update(cx, |_, cx| cx.notify());
        }
    }

    pub fn register_root(&mut self, surface_id: i32, root: Entity<SurfaceRootView>) {
        self.tree
            .borrow_mut()
            .roots
            .insert(surface_id, root.downgrade());
        self.roots.insert(surface_id, root);
    }

    pub fn register_window(&mut self, surface_id: i32, window: AnyWindowHandle) {
        self.windows.insert(surface_id, window);
        note_surface_window(surface_id, Some(window));
    }

    pub fn unregister_window(&mut self, surface_id: i32) {
        self.windows.remove(&surface_id);
        self.tree.borrow_mut().overlay_surfaces.remove(&surface_id);
        note_surface_window(surface_id, None);
    }

    pub fn window_for(&self, surface_id: i32) -> Option<AnyWindowHandle> {
        self.windows
            .get(&surface_id)
            .copied()
            .or_else(|| (surface_id == APP_SURFACE_ID).then_some(self.window))
    }

    pub fn surfaces_in_window(&self, window: AnyWindowHandle) -> Vec<i32> {
        self.windows
            .iter()
            .filter(|(_, handle)| **handle == window)
            .map(|(surface, _)| *surface)
            .collect()
    }

    /// All distinct live window handles currently registered with the store,
    /// falling back to the primary window when no surface window is registered.
    pub fn live_windows(&self) -> Vec<AnyWindowHandle> {
        let mut handles = Vec::with_capacity(self.windows.len().max(1));
        for &handle in self.windows.values() {
            if !handles.contains(&handle) {
                handles.push(handle);
            }
        }
        if handles.is_empty() {
            handles.push(self.window);
        }
        handles
    }

    pub fn observe_surface_content_size(
        &mut self,
        surface_id: i32,
        observer: crate::surface::SurfaceContentSize,
        surface: gpui::WeakEntity<crate::surface::ReactSurface>,
    ) {
        if let Some(size) = self.surface_content_sizes.get(&surface_id) {
            observer.set(*size);
        }
        self.surface_size_observers
            .insert(surface_id, (observer, surface));
    }

    pub fn ensure_root(
        &mut self,
        surface_id: i32,
        cx: &mut Context<Self>,
    ) -> Entity<SurfaceRootView> {
        self.root_for(surface_id, cx)
    }

    pub fn ensure_embedded_root(
        &mut self,
        surface_id: i32,
        cx: &mut Context<Self>,
    ) -> Entity<SurfaceRootView> {
        if let Some(root) = self.roots.get(&surface_id) {
            return root.clone();
        }
        let root = cx.new(|_| SurfaceRootView::with_kind(surface_id, SurfaceKind::Embedded));
        self.tree
            .borrow_mut()
            .roots
            .insert(surface_id, root.downgrade());
        self.roots.insert(surface_id, root.clone());
        root
    }

    pub fn use_surface_origin(&mut self, surface_id: i32, origin: crate::surface::SurfaceOrigin) {
        self.surface_origins.insert(surface_id, origin);
    }

    fn origin_for(&mut self, surface_id: i32) -> crate::surface::SurfaceOrigin {
        self.surface_origins.entry(surface_id).or_default().clone()
    }

    fn root_for(&mut self, surface_id: i32, cx: &mut Context<Self>) -> Entity<SurfaceRootView> {
        if let Some(root) = self.roots.get(&surface_id) {
            return root.clone();
        }
        let window = self.window_for(surface_id).unwrap_or(self.window);
        let overlay = surface_id != self.primary_surface_id && window == self.window;
        let kind = if overlay {
            SurfaceKind::Overlay
        } else {
            SurfaceKind::Window
        };
        let root = cx.new(|_| SurfaceRootView::with_kind(surface_id, kind));
        self.tree
            .borrow_mut()
            .roots
            .insert(surface_id, root.downgrade());
        self.roots.insert(surface_id, root.clone());
        if overlay {
            self.tree.borrow_mut().overlay_surfaces.insert(surface_id);
            log::info!("[store] surface {surface_id} registered as an overlay");
            self.overlay_host.update(cx, |host, cx| {
                host.insert(surface_id, root.clone());
                cx.notify();
            });
        }
        root
    }

    fn ensure_boundary_for(
        &self,
        tag: i32,
        _surface_id: i32,
        store: &WeakEntity<ViewStore>,
        cx: &mut Context<Self>,
    ) -> Entity<RNBoundaryView> {
        if let Some(existing) = self.tree.borrow().boundaries.get(&tag).cloned() {
            return existing;
        }
        let tree = self.tree.clone();
        let focus_registry = self.focus_registry.downgrade();
        let store = store.clone();
        let entity = cx.new(|_| RNBoundaryView::new(tag, tree, focus_registry, store));
        self.tree
            .borrow_mut()
            .boundaries
            .insert(tag, entity.clone());
        entity
    }

    fn shrink_maps_if_oversized(&mut self) {
        self.tree.borrow_mut().shrink_maps_if_oversized();
        crate::node_tree::shrink_hash_map_if_oversized(&mut self.snapshots);
        crate::node_tree::shrink_hash_map_if_oversized(&mut self.retained_subtrees);
        crate::node_tree::shrink_hash_set_if_oversized(&mut self.transitioning.borrow_mut());
    }

    pub fn surface_stopped(&mut self, surface_id: i32, cx: &mut Context<Self>) {
        if surface_id == rn_gpui_sys::ALL_SURFACES {
            let removed_nodes: Vec<Box<RNNode>> = {
                let mut tree = self.tree.borrow_mut();
                let removed = tree.nodes.drain().map(|(_, node)| node).collect();
                tree.nodes.shrink_to(0);
                tree.boundaries.clear();
                tree.boundaries.shrink_to(0);
                tree.root_tags.clear();
                tree.portal_tags.clear();
                tree.portal_tags.shrink_to(0);
                tree.scrollbars.clear();
                tree.scrollbars.shrink_to(0);
                tree.pinned_scrolls.clear();
                tree.pinned_scrolls.shrink_to(0);
                tree.enclosing_boundary.clear();
                tree.enclosing_boundary.shrink_to(0);
                tree.focused_tag.set(None);
                removed
            };
            let count = removed_nodes.len();
            log::info!(
                "[store] React instance going away: dropping {count} nodes and every root child"
            );
            for mut node in removed_nodes {
                if let Some(image) = node.take_gradient_image() {
                    cx.drop_image(image, None);
                }
            }
            crate::builtins::image::on_all_nodes_removed(cx);
            if count > 0 {
                crate::text::trim_caches();
            }
            self.snapshots.clear();
            self.snapshots.shrink_to(0);
            self.accessibility_modal_tags.clear();
            crate::focus_restore::clear_all_focused(cx);
            self.hovered.borrow_mut().clear();
            self.active_touch_target = None;
            crate::pointer_drag::clear(&self.frame_hook);
            crate::interaction::clear();
            let roots: Vec<Entity<SurfaceRootView>> = self.roots.values().cloned().collect();
            for root in roots {
                root.update(cx, |root, cx| {
                    root.clear_children();
                    cx.notify();
                });
            }
            self.overlay_host.update(cx, |host, cx| {
                host.clear();
                cx.notify();
            });
            cx.notify();
            return;
        }

        let stale: Vec<i32> = self
            .tree
            .borrow()
            .nodes
            .iter()
            .filter(|(_, node)| node.surface_id == surface_id)
            .map(|(tag, _)| *tag)
            .collect();
        let dropped = stale.len();
        crate::pointer_drag::on_surface_stopped(surface_id, &self.host, &self.frame_hook);
        if self
            .active_touch_target
            .as_ref()
            .is_some_and(|target| stale.contains(&target.tag))
        {
            self.active_touch_target = None;
            crate::interaction::clear();
        }
        let mut dropped_gradients = Vec::new();
        {
            let mut tree = self.tree.borrow_mut();
            for &tag in &stale {
                if let Some(mut node) = tree.nodes.remove(&tag) {
                    if let Some(image) = node.take_gradient_image() {
                        dropped_gradients.push(image);
                    }
                }
                tree.boundaries.remove(&tag);
                tree.enclosing_boundary.remove(&tag);
                tree.portal_tags.remove(&tag);
                tree.scrollbars.remove(&tag);
                tree.pinned_scrolls.remove(&tag);
                if tree.focused_tag.get() == Some(tag) {
                    tree.focused_tag.set(None);
                }
            }
            tree.root_tags.remove(&surface_id);
            tree.roots.remove(&surface_id);
        }
        for image in dropped_gradients {
            cx.drop_image(image, None);
        }
        crate::focus_restore::clear_focused_tags(&stale, cx);
        for &tag in &stale {
            crate::builtins::image::on_node_removed(tag, cx);
            crate::live_scroll::remove(tag);
            self.snapshots.remove(&tag);
            self.accessibility_modal_tags.remove(&tag);
            self.overlay_host.update(cx, |host, cx| {
                host.remove_portal(tag);
                cx.notify();
            });
        }
        if dropped > 0 {
            self.shrink_maps_if_oversized();
            crate::text::trim_caches();
        }
        let live: HashSet<i32> = self.tree.borrow().nodes.keys().copied().collect();
        self.hovered.borrow_mut().retain(|tag| live.contains(tag));
        if let Some(root) = self.roots.remove(&surface_id) {
            self.overlay_host.update(cx, |host, cx| {
                host.remove(surface_id);
                cx.notify();
            });
            root.update(cx, |root, cx| {
                root.clear_children();
                cx.notify();
            });
        }
        self.windows.remove(&surface_id);
        log::info!("[store] surface {surface_id} stopped: dropped {dropped} nodes");
        cx.notify();
    }

    pub fn notify_window_roots(&mut self, window: AnyWindowHandle, cx: &mut Context<Self>) {
        for surface_id in self.surfaces_in_window(window) {
            let root = self.root_for(surface_id, cx);
            root.update(cx, |_, cx| cx.notify());
        }
    }

    pub fn resize_window(
        &mut self,
        window: AnyWindowHandle,
        width: f32,
        height: f32,
        scale: f32,
        cx: &mut Context<Self>,
    ) {
        for surface_id in self.surfaces_in_window(window) {
            let frame = crate::desktop::window_frame::insets_of(surface_id);
            let zoom = crate::desktop::zoom::get(surface_id);
            let width = ((width - frame.horizontal()) / zoom).max(1.0);
            let height = ((height
                - frame.vertical()
                - crate::desktop::gpui_menu::menu_bar_inset_for_window_id(surface_id as u32))
                / zoom)
                .max(1.0);
            let scale = scale * zoom;
            let busy = self
                .resizes_in_flight
                .get(&surface_id)
                .is_some_and(|sent| sent.elapsed() < RESIZE_INTERVAL);
            if busy {
                let waiting = self
                    .pending_resizes
                    .insert(surface_id, (width, height, scale))
                    .is_some();
                if !waiting {
                    self.flush_resize_later(surface_id, cx);
                }
                continue;
            }
            self.send_surface_size(surface_id, width, height, scale);
        }
    }

    pub fn has_pending_resize(&self) -> bool {
        !self.pending_resizes.is_empty()
    }

    pub fn window_layout_matches_size(&self, window: AnyWindowHandle, cx: &gpui::App) -> bool {
        let tree = self.tree.borrow();
        self.surfaces_in_window(window)
            .into_iter()
            .all(|surface_id| {
                if self.pending_resizes.contains_key(&surface_id) {
                    return false;
                }
                let (Some(&(width, height)), Some(root)) = (
                    self.sent_sizes.get(&surface_id),
                    self.roots.get(&surface_id),
                ) else {
                    return true;
                };
                let root_tags = &root.read(cx).root_tags;
                root_tags.is_empty()
                    || root_tags.iter().any(|tag| {
                        tree.nodes.get(tag).is_some_and(|node| {
                            (node.frame.w - width).abs() <= 0.5
                                && (node.frame.h - height).abs() <= 0.5
                        })
                    })
            })
    }

    fn send_surface_size(&mut self, surface_id: i32, width: f32, height: f32, scale: f32) {
        log::info!(
            "[store] surface {surface_id} resized to {width}x{height}@{scale}x (window-scoped)"
        );
        self.pending_resizes.remove(&surface_id);
        self.sent_sizes.insert(surface_id, (width, height));
        self.resizes_in_flight
            .insert(surface_id, std::time::Instant::now());
        self.host.set_surface_size(surface_id, width, height, scale);
    }

    fn flush_resize(&mut self, surface_id: i32) {
        self.resizes_in_flight.remove(&surface_id);
        if let Some((width, height, scale)) = self.pending_resizes.remove(&surface_id) {
            self.send_surface_size(surface_id, width, height, scale);
        }
    }

    fn flush_resize_later(&mut self, surface_id: i32, cx: &mut Context<Self>) {
        cx.spawn(async move |store, cx| {
            cx.background_executor().timer(RESIZE_INTERVAL).await;
            let _ = store.update(cx, |store, cx| {
                let expired = store
                    .resizes_in_flight
                    .get(&surface_id)
                    .is_none_or(|sent| sent.elapsed() >= RESIZE_INTERVAL);
                if expired {
                    store.flush_resize(surface_id);
                } else if store.pending_resizes.contains_key(&surface_id) {
                    store.flush_resize_later(surface_id, cx);
                }
            });
        })
        .detach();
    }

    fn carry_child_effect_group_change(
        &mut self,
        surface_id: i32,
        parent_tag: i32,
        effects: i64,
        dirty: &mut DirtyBoundaries,
        cx: &mut Context<Self>,
    ) {
        let (counted, grandparent) = {
            let tree = self.tree.borrow();
            tree.nodes.get(&parent_tag).map_or((false, None), |parent| {
                (parent.native_surface_counted, parent.parent)
            })
        };
        if counted {
            self.carry_native_surface_delta(surface_id, grandparent, 0, effects, dirty, cx);
        }
    }

    fn carry_native_surface_delta(
        &mut self,
        surface_id: i32,
        parent_tag: Option<i32>,
        native: i64,
        effects: i64,
        dirty: &mut DirtyBoundaries,
        cx: &mut Context<Self>,
    ) {
        if native == 0 && effects == 0 {
            return;
        }
        {
            let mut tree = self.tree.borrow_mut();
            let mut parent = parent_tag;
            let mut crossed_tags = Vec::new();
            while let Some(tag) = parent {
                let Some(node) = tree.nodes.get_mut(&tag) else {
                    break;
                };
                crate::counters::bump(crate::counters::Counter::NativeSurfaceWalkNodes);
                let next = node.parent;
                let mut crossed = false;
                if native > 0 {
                    crossed |= node.add_native_surface_descendants(native as u32);
                } else if native < 0 {
                    crossed |= node.sub_native_surface_descendants((-native) as u32);
                }
                if effects > 0 {
                    crossed |= node.add_effect_group_descendants(effects as u32);
                } else if effects < 0 {
                    crossed |= node.sub_effect_group_descendants((-effects) as u32);
                }
                if crossed {
                    crossed_tags.push(tag);
                }
                parent = next;
            }
            for tag in crossed_tags {
                dirty.mark_tag(&tree, tag);
            }
        }
        if native == 0 {
            return;
        }
        if let Some(root) = self.roots.get(&surface_id).cloned() {
            root.update(cx, |root, cx| {
                let crossed = if native > 0 {
                    root.add_native_surfaces(native as u32)
                } else {
                    root.sub_native_surfaces((-native) as u32)
                };
                if crossed {
                    cx.notify();
                }
            });
        }
    }

    fn claim_native_surface_contribution(&mut self, tag: i32) -> (u32, u32) {
        let mut tree = self.tree.borrow_mut();
        let Some(node) = tree.nodes.get_mut(&tag) else {
            return (0, 0);
        };
        if !node.native_surface_counted {
            return (0, 0);
        }
        let effects = node.effect_group_descendants;
        let native = node.take_native_surface_contribution();
        (native, effects)
    }

    fn add_native_surface_to_ancestors(
        &mut self,
        surface_id: i32,
        tag: i32,
        parent_tag: Option<i32>,
        dirty: &mut DirtyBoundaries,
        cx: &mut Context<Self>,
    ) {
        let contribution = {
            let mut tree = self.tree.borrow_mut();
            let Some(node) = tree.nodes.get_mut(&tag) else {
                return;
            };
            if node.native_surface_counted {
                return;
            }
            node.mark_native_surface_counted();
            (
                node.native_surface_descendants,
                node.effect_group_descendants,
            )
        };
        self.carry_native_surface_delta(
            surface_id,
            parent_tag,
            i64::from(contribution.0),
            i64::from(contribution.1),
            dirty,
            cx,
        );
    }

    fn remove_native_surface_from_ancestors(
        &mut self,
        surface_id: i32,
        tag: i32,
        parent_tag: Option<i32>,
        dirty: &mut DirtyBoundaries,
        cx: &mut Context<Self>,
    ) {
        let (native, effects) = self.claim_native_surface_contribution(tag);
        self.carry_native_surface_delta(
            surface_id,
            parent_tag,
            -i64::from(native),
            -i64::from(effects),
            dirty,
            cx,
        );
    }

    /// Takes `tag` out of its surface's root children, if it is one.
    fn detach_root_child(&mut self, surface_id: i32, tag: i32, cx: &mut Context<Self>) {
        if let Some(list) = self.tree.borrow_mut().root_tags.get_mut(&surface_id) {
            list.retain(|child| *child != tag);
        }
        let Some(root) = self.roots.get(&surface_id) else {
            return;
        };
        if root.read(cx).root_tags.contains(&tag) {
            root.update(cx, |root, cx| {
                root.remove_child(tag);
                cx.notify();
            });
        }
    }

    /// Syncs a `DesktopScrollBar` child's spec to its nearest ancestor `ScrollView`.
    fn sync_scrollbar_for_tag(tree: &mut NodeTree, bar_tag: i32, dirty: &mut DirtyBoundaries) {
        let (spec, mut cursor) = match tree.nodes.get(&bar_tag) {
            Some(node) if node.component == crate::builtins::desktop_scroll_bar::COMPONENT => (
                crate::scroll_indicator::ScrollbarSpec::from_props(&node.extension_props),
                node.parent,
            ),
            _ => return,
        };
        while let Some(ancestor_tag) = cursor {
            let is_scroll = tree
                .nodes
                .get(&ancestor_tag)
                .is_some_and(|n| n.scroll.is_some());
            if is_scroll {
                let changed = {
                    let node = tree.nodes.get_mut(&ancestor_tag).unwrap();
                    let parts = node.parts_mut();
                    if parts.scrollbar != spec || parts.scrollbar_tag != Some(bar_tag) {
                        parts.scrollbar = spec;
                        parts.scrollbar_tag = Some(bar_tag);
                        true
                    } else {
                        false
                    }
                };
                if changed {
                    dirty.mark_tag(tree, ancestor_tag);
                }
                return;
            }
            cursor = tree.nodes.get(&ancestor_tag).and_then(|n| n.parent);
        }
    }

    /// Clears a removed/deleted `DesktopScrollBar` from its ancestor `ScrollView`.
    fn clear_scrollbar_for_tag(tree: &mut NodeTree, bar_tag: i32, dirty: &mut DirtyBoundaries) {
        let mut cursor = match tree.nodes.get(&bar_tag) {
            Some(node) if node.component == crate::builtins::desktop_scroll_bar::COMPONENT => {
                node.parent
            }
            _ => return,
        };
        while let Some(ancestor_tag) = cursor {
            let matches = tree.nodes.get(&ancestor_tag).is_some_and(|n| {
                n.scroll_parts
                    .as_ref()
                    .is_some_and(|parts| parts.scrollbar_tag == Some(bar_tag))
            });
            if matches {
                if let Some(node) = tree.nodes.get_mut(&ancestor_tag) {
                    if let Some(parts) = node.scroll_parts.as_deref_mut() {
                        parts.scrollbar = Default::default();
                        parts.scrollbar_tag = None;
                    }
                }
                dirty.mark_tag(tree, ancestor_tag);
                return;
            }
            cursor = tree.nodes.get(&ancestor_tag).and_then(|n| n.parent);
        }
    }

    pub(crate) fn schedule_hover_retarget(&self, cx: &mut Context<Self>) {
        if !self.pointer_inside.get()
            || self.active_touch_target.is_some()
            || self.hover_retarget_pending.replace(true)
        {
            return;
        }
        let window = self.window;
        cx.defer(move |cx| {
            let _ = cx.update_window(window, move |_, window, _| {
                window.on_next_frame(move |window, cx| {
                    window.defer(cx, crate::events::flush_hover_retarget);
                });
            });
        });
    }

    fn is_scroll_echo(&self, batch: &MountBatch) -> bool {
        let resizes = batch.has_content_size
            && self.surface_content_sizes.get(&batch.surface_id)
                != Some(&(batch.content_width, batch.content_height));
        let tree = self.tree.borrow();
        !resizes
            && !batch.ops.is_empty()
            && batch.ops.iter().all(|op| {
                op.kind == MountKind::Update
                    && tree
                        .nodes
                        .get(&op.tag)
                        .is_some_and(|node| node.is_scroll_echo(op))
            })
    }

    pub fn apply_batch(&mut self, batch: MountBatch, cx: &mut Context<Self>) {
        self.apply_batch_with_window(batch, None, cx);
    }

    pub(crate) fn apply_batch_with_window(
        &mut self,
        batch: MountBatch,
        current_window: Option<&mut Window>,
        cx: &mut Context<Self>,
    ) {
        self.install_report_waker(cx);
        let surface_id = batch.surface_id;
        if batch.has_content_size {
            let size = (batch.content_width, batch.content_height);
            log::debug!(
                "[store] surface {surface_id} content size {}x{}",
                size.0,
                size.1
            );
            self.surface_content_sizes.insert(surface_id, size);
            if let Some((observer, surface)) = self.surface_size_observers.get(&surface_id) {
                if observer.set(size) {
                    let _ = surface.update(cx, |_, cx| cx.notify());
                }
            }
        }
        log::debug!("[store] surface {}: {} ops", surface_id, batch.ops.len());
        let store = cx.entity().downgrade();
        let commands: std::sync::Arc<std::sync::Mutex<Vec<crate::extensions::Command>>> =
            Default::default();
        let handle = crate::extensions::StoreHandle::queued(store.clone(), commands.clone());
        let host_reports = self.host_reports.clone();
        let observers = crate::extensions::observers_reading(&batch);
        if !observers.is_empty() {
            let batch_view = crate::extensions::BatchView {
                surface_id,
                ops: batch
                    .ops
                    .iter()
                    .map(|op| crate::extensions::BatchOp {
                        kind: match op.kind {
                            MountKind::Create => crate::extensions::BatchOpKind::Create,
                            MountKind::Delete => crate::extensions::BatchOpKind::Delete,
                            MountKind::Insert => crate::extensions::BatchOpKind::Insert,
                            MountKind::Remove => crate::extensions::BatchOpKind::Remove,
                            MountKind::Update => crate::extensions::BatchOpKind::Update,
                            _ => crate::extensions::BatchOpKind::Update,
                        },
                        tag: op.tag,
                        parent_tag: op.parent_tag,
                        index: op.index,
                        component: op.component.to_owned(),
                        props: std::sync::Arc::new(crate::extensions::parse_extension_props(
                            &op.extension_props_json,
                        )),
                        props_changed: op.props_changed,
                    })
                    .collect(),
            };
            for observer in &observers {
                let tree = self.tree_view(cx);
                observer.before_batch(&batch_view, &tree, &handle, cx);
                self.apply_commands(&commands, cx);
            }
            let pending: Vec<i32> =
                PENDING_RETAIN.with(|pending| pending.borrow_mut().drain().collect());
            for tag in pending {
                self.retain_subtree(tag);
            }
        }
        let anchors = self.capture_scroll_anchors();
        let mut dirty = DirtyBoundaries::default();
        let nodes_before = self.tree.borrow().nodes.len();
        let mut deleted_count = 0usize;

        for op in batch.ops.iter() {
            let portal_spec = crate::extensions::component_portal(
                &op.component,
                &crate::extensions::parse_extension_props(&op.extension_props_json),
            );
            let is_visible_portal = portal_spec.as_ref().is_some_and(|portal| portal.visible);
            match op.kind {
                MountKind::Create | MountKind::Update => {
                    if op.view.accessibility_modal || is_visible_portal {
                        self.accessibility_modal_tags.insert(op.tag);
                    } else {
                        self.accessibility_modal_tags.remove(&op.tag);
                    }
                }
                MountKind::Delete | MountKind::Remove => {
                    self.accessibility_modal_tags.remove(&op.tag);
                }
                _ => {}
            }
            if self.log_mount_ops {
                log_mount_op(op);
            }
            match op.kind {
                MountKind::Create => {
                    let host_reports = host_reports.clone();
                    let origin = self.origin_for(surface_id);
                    let node = RNNode::from_op(op, surface_id, host_reports, Some(&mut **cx))
                        .with_surface_origin(origin);
                    let wants_boundary = NodeTree::needs_boundary(&node, is_visible_portal);
                    let is_scrollbar =
                        node.component == crate::builtins::desktop_scroll_bar::COMPONENT;
                    let is_pinned_scroll = node.scroll.as_ref().is_some_and(|s| s.pin_to_end);
                    let component_node =
                        (!observers.is_empty()).then(|| node.component_node_shallow());
                    {
                        let mut tree = self.tree.borrow_mut();
                        tree.nodes.insert(op.tag, Box::new(node));
                        if is_scrollbar {
                            tree.scrollbars.insert(op.tag);
                        }
                        if is_pinned_scroll {
                            tree.pinned_scrolls.insert(op.tag);
                        }
                    }
                    if wants_boundary {
                        let _ = self.ensure_boundary_for(op.tag, surface_id, &store, cx);
                    }
                    self.record_subtree_nodes(&[op.tag]);
                    for observer in &observers {
                        let component_node = component_node.as_ref().expect("observers");
                        observer.on_mount(component_node, &handle, cx);
                        self.apply_commands(&commands, cx);
                    }
                }
                MountKind::Delete => {
                    {
                        let mut tree = self.tree.borrow_mut();
                        tree.scrollbars.remove(&op.tag);
                        tree.pinned_scrolls.remove(&op.tag);
                        Self::clear_scrollbar_for_tag(&mut tree, op.tag, &mut dirty);
                    }
                    if portal_spec.is_some() {
                        self.tree.borrow_mut().portal_tags.remove(&op.tag);
                        self.overlay_host.update(cx, |host, cx| {
                            host.remove_portal(op.tag);
                            cx.notify();
                        });
                    }
                    let parent_tag = self
                        .tree
                        .borrow()
                        .nodes
                        .get(&op.tag)
                        .and_then(|node| node.parent);
                    if self.tree.borrow().nodes.contains_key(&op.tag) {
                        let (native, effects) = self.claim_native_surface_contribution(op.tag);
                        self.carry_native_surface_delta(
                            surface_id,
                            parent_tag,
                            -i64::from(native),
                            -i64::from(effects),
                            &mut dirty,
                            cx,
                        );
                        if native + effects > 0 {
                            if let Some(ptag) = parent_tag {
                                let child_effects = {
                                    let mut tree = self.tree.borrow_mut();
                                    let eff = tree
                                        .nodes
                                        .get_mut(&ptag)
                                        .map_or(0, |p| p.remove_child(op.tag));
                                    dirty.mark_tag(&tree, ptag);
                                    eff
                                };
                                self.carry_child_effect_group_change(
                                    surface_id,
                                    ptag,
                                    child_effects,
                                    &mut dirty,
                                    cx,
                                );
                            }
                        } else if let Some(ptag) = parent_tag {
                            let tree = self.tree.borrow();
                            dirty.mark_tag(&tree, ptag);
                        }
                    }
                    let removed_node = {
                        let mut tree = self.tree.borrow_mut();
                        let removed_node = tree.nodes.remove(&op.tag);
                        tree.boundaries.remove(&op.tag);
                        tree.enclosing_boundary.remove(&op.tag);
                        tree.portal_tags.remove(&op.tag);
                        if tree.focused_tag.get() == Some(op.tag) {
                            tree.focused_tag.set(None);
                        }
                        removed_node
                    };
                    crate::focus_restore::clear_focused_tag(op.tag, cx);
                    if let Some(mut node) = removed_node {
                        deleted_count += 1;
                        if let Some(image) = node.take_gradient_image() {
                            cx.drop_image(image, None);
                        }
                    }
                    // A stale root entry would draw the next view given this tag.
                    self.detach_root_child(surface_id, op.tag, cx);
                    crate::builtins::image::on_node_removed(op.tag, cx);
                    crate::live_scroll::remove(op.tag);
                    self.drop_snapshot(op.tag);
                    for observer in &observers {
                        observer.on_remove(op.tag, &handle, cx);
                        self.apply_commands(&commands, cx);
                    }
                }
                MountKind::Insert => {
                    if !self.tree.borrow().nodes.contains_key(&op.tag) {
                        log::warn!("[store] insert of unknown tag {}", op.tag);
                        continue;
                    }
                    {
                        let mut tree = self.tree.borrow_mut();
                        let child = tree.nodes.get_mut(&op.tag).unwrap();
                        if op.layout_changed || op.layout_patch != 0 {
                            child.apply_insert_layout(op);
                        }
                        if child.view.accessibility_modal || is_visible_portal {
                            self.accessibility_modal_tags.insert(op.tag);
                        }
                    }
                    let portal_for_insert = {
                        let tree = self.tree.borrow();
                        tree.nodes.get(&op.tag).and_then(|node| {
                            crate::extensions::component_portal(
                                &node.component,
                                &node.extension_props,
                            )
                        })
                    };
                    if let Some(portal) = portal_for_insert {
                        if portal.visible {
                            self.accessibility_modal_tags.insert(op.tag);
                        }
                        {
                            let mut tree = self.tree.borrow_mut();
                            if let Some(child) = tree.nodes.get_mut(&op.tag) {
                                child.set_parent(None);
                            }
                            if portal.visible {
                                tree.portal_tags.insert(op.tag);
                            }
                        }
                        if portal.visible {
                            let boundary = self.ensure_boundary_for(op.tag, surface_id, &store, cx);
                            self.tree
                                .borrow_mut()
                                .recompute_enclosing_boundaries(op.tag);
                            self.overlay_host.update(cx, |host, cx| {
                                host.insert_portal(op.tag, boundary);
                                cx.notify();
                            });
                        }
                        continue;
                    }
                    let index = op.index.max(0) as usize;
                    let has_parent = self.tree.borrow().nodes.contains_key(&op.parent_tag);
                    if has_parent {
                        self.add_native_surface_to_ancestors(
                            surface_id,
                            op.tag,
                            Some(op.parent_tag),
                            &mut dirty,
                            cx,
                        );
                        let (previous_children, effects, inserted) = {
                            let mut tree = self.tree.borrow_mut();
                            let previous_children =
                                tree.nodes.get(&op.parent_tag).unwrap().child_tags();
                            let effects = tree
                                .nodes
                                .get_mut(&op.parent_tag)
                                .unwrap()
                                .insert_child(index, op.tag);
                            tree.nodes
                                .get_mut(&op.tag)
                                .unwrap()
                                .set_parent(Some(op.parent_tag));
                            tree.recompute_enclosing_boundaries(op.tag);
                            Self::sync_scrollbar_for_tag(&mut tree, op.tag, &mut dirty);
                            dirty.mark_tag(&tree, op.parent_tag);
                            if tree.is_boundary(op.tag) {
                                dirty.mark_tag(&tree, op.tag);
                            }
                            let inserted = (!observers.is_empty())
                                .then(|| tree.nodes.get(&op.tag).unwrap().component_node_shallow());
                            (previous_children, effects, inserted)
                        };
                        self.carry_child_effect_group_change(
                            surface_id,
                            op.parent_tag,
                            effects,
                            &mut dirty,
                            cx,
                        );
                        self.record_subtree_nodes(&[op.parent_tag, op.tag]);
                        if let Some(inserted) = inserted {
                            for observer in &observers {
                                let tree = self.tree_view(cx);
                                observer.on_insert(
                                    &inserted,
                                    op.parent_tag,
                                    &previous_children,
                                    &tree,
                                    &handle,
                                    cx,
                                );
                                self.apply_commands(&commands, cx);
                            }
                        }
                    } else {
                        if op.parent_tag != surface_id {
                            log::error!(
                                "[store] surface {surface_id}: insert of tag={} ({}) under unknown parent {}; attached to the surface root",
                                op.tag,
                                op.component,
                                op.parent_tag
                            );
                        }
                        let root = self.root_for(surface_id, cx);
                        let (root_surface, before) = {
                            let root_ref = root.read(cx);
                            (root_ref.surface_id, root_ref.root_tags.len())
                        };
                        log::info!(
                            "[store-debug] root child tag={} batch_surface={} root_surface={} children={}",
                            op.tag,
                            surface_id,
                            root_surface,
                            before
                        );
                        root.update(cx, |root, cx| {
                            root.insert_child(index, op.tag);
                            cx.notify();
                        });
                        {
                            let mut tree = self.tree.borrow_mut();
                            let list = tree.root_tags.entry(surface_id).or_default();
                            let idx = index.min(list.len());
                            list.insert(idx, op.tag);
                            if let Some(child) = tree.nodes.get_mut(&op.tag) {
                                child.set_parent(None);
                            }
                            tree.recompute_enclosing_boundaries(op.tag);
                        }
                        self.add_native_surface_to_ancestors(
                            surface_id, op.tag, None, &mut dirty, cx,
                        );
                    }
                }
                MountKind::Remove => {
                    if portal_spec.is_some() {
                        self.tree.borrow_mut().portal_tags.remove(&op.tag);
                        self.overlay_host.update(cx, |host, cx| {
                            host.remove_portal(op.tag);
                            cx.notify();
                        });
                        continue;
                    }
                    for observer in &observers {
                        let tree = self.tree_view(cx);
                        observer.on_remove_child(
                            op.tag,
                            op.parent_tag,
                            self.retained_subtrees.contains_key(&op.tag),
                            &tree,
                            &handle,
                            cx,
                        );
                        self.apply_commands(&commands, cx);
                    }
                    {
                        let mut tree = self.tree.borrow_mut();
                        Self::clear_scrollbar_for_tag(&mut tree, op.tag, &mut dirty);
                    }
                    let has_parent = self.tree.borrow().nodes.contains_key(&op.parent_tag);
                    if has_parent {
                        self.remove_native_surface_from_ancestors(
                            surface_id,
                            op.tag,
                            Some(op.parent_tag),
                            &mut dirty,
                            cx,
                        );
                        let effects = {
                            let mut tree = self.tree.borrow_mut();
                            let eff = tree
                                .nodes
                                .get_mut(&op.parent_tag)
                                .unwrap()
                                .remove_child(op.tag);
                            dirty.mark_tag(&tree, op.parent_tag);
                            eff
                        };
                        self.carry_child_effect_group_change(
                            surface_id,
                            op.parent_tag,
                            effects,
                            &mut dirty,
                            cx,
                        );
                        self.record_subtree_nodes(&[op.parent_tag]);
                    } else if let Some(root) = self.roots.get(&surface_id).cloned() {
                        self.remove_native_surface_from_ancestors(
                            surface_id, op.tag, None, &mut dirty, cx,
                        );
                        log::warn!(
                            "[store] surface {surface_id} root child tag={} ({}) removed; {} child(ren) were mounted",
                            op.tag,
                            op.component,
                            root.read(cx).root_tags.len()
                        );
                        self.detach_root_child(surface_id, op.tag, cx);
                    }
                }
                MountKind::Update => {
                    let existing = {
                        let tree = self.tree.borrow();
                        tree.nodes.get(&op.tag).map(|node| {
                            let unchanged = !op.props_changed
                                && !op.has_paragraph
                                && !op.layout_changed
                                && op.layout_patch == 0
                                && op.host_changed == 0
                                && op.host_changed_more.iter().all(|word| *word == 0)
                                && op.host_props_handle == 0
                                && node.frame == op.frame
                                && node.has_extension_props_json(&op.extension_props_json);
                            (
                                (!observers.is_empty()).then(|| node.component_node_shallow()),
                                node.native_surface_counted,
                                node.native_surface_descendants,
                                node.effect_group_descendants,
                                node.frame,
                                node.view.display_none,
                                node.is_transparent(),
                                tree.is_boundary(op.tag),
                                unchanged,
                            )
                        })
                    };
                    if let Some((
                        previous_node,
                        counted,
                        before,
                        effects_before,
                        old_frame,
                        old_display_none,
                        old_transparent,
                        old_boundary,
                        unchanged,
                    )) = existing
                    {
                        let (pending_host, dropped_gradient, lost_focusable) = if !unchanged {
                            let mut tree = self.tree.borrow_mut();
                            let was_focusable =
                                tree.nodes.get(&op.tag).is_some_and(|node| node.focusable);
                            let node = tree.nodes.get_mut(&op.tag).unwrap();
                            let pending = node.update_from_op_without_host(op);
                            let lost_focusable = was_focusable && !node.focusable;
                            let dropped = node.take_stale_gradient_image();
                            if lost_focusable && tree.focused_tag.get() == Some(op.tag) {
                                tree.focused_tag.set(None);
                            }
                            (pending, dropped, lost_focusable)
                        } else {
                            (None, None, false)
                        };
                        if lost_focusable {
                            crate::focus_restore::clear_focused_tag(op.tag, cx);
                        }
                        if let Some(image) = dropped_gradient {
                            cx.drop_image(image, None);
                        }
                        if let Some(pending) = pending_host {
                            let result = crate::node_view::RNNode::run_pending_host_update(
                                pending,
                                op,
                                Some(&mut **cx),
                            );
                            if let Some(node) = self.tree.borrow_mut().nodes.get_mut(&op.tag) {
                                node.finish_host_update(result);
                            }
                        }
                        let (
                            new_frame,
                            new_display_none,
                            new_transparent,
                            new_boundary,
                            after,
                            effects_after,
                            parent_tag,
                            updated_node,
                            is_native_slot,
                        ) = {
                            let mut tree = self.tree.borrow_mut();
                            let node = tree.nodes.get_mut(&op.tag).unwrap();
                            if !unchanged {
                                node.sync_effect_group();
                            }
                            let new_frame = node.frame;
                            let new_display_none = node.view.display_none;
                            let new_transparent = node.is_transparent();
                            let new_boundary = NodeTree::needs_boundary(node, is_visible_portal);
                            let after = node.native_surface_descendants;
                            let effects_after = node.effect_group_descendants;
                            let parent_tag = node.parent;
                            let is_native_slot =
                                node.component == crate::builtins::native_slot::COMPONENT;
                            let updated_node = previous_node
                                .as_ref()
                                .map(|_| node.component_node_shallow());
                            if !unchanged {
                                let is_pinned_scroll =
                                    node.scroll.as_ref().is_some_and(|s| s.pin_to_end);
                                if is_pinned_scroll {
                                    tree.pinned_scrolls.insert(op.tag);
                                } else {
                                    tree.pinned_scrolls.remove(&op.tag);
                                }
                                Self::sync_scrollbar_for_tag(&mut tree, op.tag, &mut dirty);
                            }
                            (
                                new_frame,
                                new_display_none,
                                new_transparent,
                                new_boundary,
                                after,
                                effects_after,
                                parent_tag,
                                updated_node,
                                is_native_slot,
                            )
                        };

                        if old_boundary != new_boundary {
                            if new_boundary {
                                let _ = self.ensure_boundary_for(op.tag, surface_id, &store, cx);
                            } else {
                                self.tree.borrow_mut().boundaries.remove(&op.tag);
                            }
                            self.tree
                                .borrow_mut()
                                .recompute_enclosing_boundaries(op.tag);
                        }

                        if !unchanged || old_boundary != new_boundary {
                            let tree = self.tree.borrow();
                            dirty.mark_tag(&tree, op.tag);
                            if old_transparent != new_transparent {
                                dirty.mark_descendant_boundaries(&tree, op.tag);
                            }
                            if is_native_slot {
                                if let Some(ptag) = parent_tag {
                                    dirty.mark_tag(&tree, ptag);
                                }
                            }
                            if (new_boundary || old_boundary)
                                && (old_frame != new_frame
                                    || old_display_none != new_display_none
                                    || old_boundary != new_boundary)
                            {
                                dirty.mark_parent_of(&tree, op.tag);
                            }
                        }

                        if counted && (after != before || effects_after != effects_before) {
                            self.carry_native_surface_delta(
                                surface_id,
                                parent_tag,
                                i64::from(after) - i64::from(before),
                                i64::from(effects_after) - i64::from(effects_before),
                                &mut dirty,
                                cx,
                            );
                        }
                        self.record_subtree_nodes(&[op.tag]);
                        if let (Some(updated_node), Some(previous_node)) =
                            (&updated_node, &previous_node)
                        {
                            for observer in &observers {
                                observer.on_update(updated_node, previous_node, &handle, cx);
                                self.apply_commands(&commands, cx);
                            }
                        }
                        if let Some(portal) = portal_spec {
                            if portal.visible {
                                let boundary =
                                    self.ensure_boundary_for(op.tag, surface_id, &store, cx);
                                self.tree.borrow_mut().portal_tags.insert(op.tag);
                                self.tree
                                    .borrow_mut()
                                    .recompute_enclosing_boundaries(op.tag);
                                self.overlay_host.update(cx, |host, cx| {
                                    host.insert_portal(op.tag, boundary);
                                    cx.notify();
                                });
                            } else {
                                self.tree.borrow_mut().portal_tags.remove(&op.tag);
                                self.overlay_host.update(cx, |host, cx| {
                                    host.remove_portal(op.tag);
                                    cx.notify();
                                });
                            }
                        }
                    }
                }
                _ => log::warn!("[store] unknown mount kind {}", op.kind.repr),
            }
            if self.layout_event_owner == LayoutEventOwner::Store
                && op.layout_changed
                && !matches!(op.kind, MountKind::Delete | MountKind::Remove)
            {
                let wants_layout = self
                    .tree
                    .borrow()
                    .nodes
                    .get(&op.tag)
                    .is_some_and(|node| node.view.on_layout);
                if wants_layout {
                    self.host.dispatch_event(
                        op.tag,
                        "topLayout",
                        &serde_json::json!({
                            "layout": {
                                "x": op.frame.x,
                                "y": op.frame.y,
                                "width": op.frame.w,
                                "height": op.frame.h
                            }
                        }),
                    );
                }
            }
        }

        self.restore_scroll_anchors(anchors, cx);
        self.apply_scroll_end_pins(&mut dirty, cx);
        {
            let mut tree = self.tree.borrow_mut();
            let scrollbars: Vec<i32> = tree.scrollbars.iter().copied().collect();
            for bar_tag in scrollbars {
                Self::sync_scrollbar_for_tag(&mut tree, bar_tag, &mut dirty);
            }
        }
        for observer in &observers {
            let tree = self.tree_view(cx);
            observer.after_batch(&tree, &handle, cx);
            self.apply_commands(&commands, cx);
        }
        self.refresh_inherited_into(surface_id, &mut dirty, cx);
        dirty.flush(cx);

        self.deliver_own_host_reports(cx);
        if deleted_count > 0 {
            self.shrink_maps_if_oversized();
        }
        if deleted_count >= BULK_UNMOUNT_DELETE_THRESHOLD
            || (deleted_count >= BULK_UNMOUNT_RATIO_MIN_DELETES
                && deleted_count.saturating_mul(4) >= nodes_before)
        {
            crate::text::trim_caches();
        }
        self.host.on_render();
        cx.defer(crate::virtual_view::update);
        let hook = self.frame_hook.clone();
        let target = self.window_for(surface_id).unwrap_or(self.window);
        if let Some(window) = current_window.filter(|window| window.window_handle() == target) {
            hook.arm(window);
            window.on_next_frame(crate::accessibility::sync_modal_focus);
        } else {
            let _ = cx.update_window(target, |_root, window, _cx| {
                hook.arm(window);
                window.on_next_frame(crate::accessibility::sync_modal_focus);
            });
        }
        if crate::accessibility::has_pending_js_restore(target.window_id(), cx) {
            cx.defer(move |cx| {
                let _ = target.update(cx, |_root, window, cx| {
                    crate::accessibility::sync_modal_focus(window, cx);
                });
            });
        }
        self.schedule_hover_retarget(cx);
        crate::builtins::native_root::draw_settling_now(target, cx);
        #[cfg(test)]
        {
            self.last_batch_deleted_nodes = deleted_count;
        }
        let _ = crate::desktop::memory_pressure::maybe_relieve_malloc_after_unmount(
            deleted_count,
            cx.background_executor(),
        );
    }

    fn capture_scroll_anchors(&self) -> Vec<ScrollAnchor> {
        let tree = self.tree.borrow();
        tree.nodes
            .iter()
            .filter_map(|(&tag, node)| {
                if node.is_end_pin_active() {
                    return None;
                }
                let (min_index, threshold) = node.maintain_visible()?;
                let (anchor, start) = tree.visible_anchor(tag, min_index)?;
                Some(ScrollAnchor {
                    scroll: tag,
                    anchor,
                    start,
                    threshold,
                })
            })
            .collect()
    }

    fn restore_scroll_anchors(&mut self, anchors: Vec<ScrollAnchor>, cx: &mut Context<Self>) {
        let host = self.host.clone();
        let tree = self.tree.clone();
        for anchor in anchors {
            if tree
                .borrow()
                .nodes
                .get(&anchor.scroll)
                .is_some_and(|node| node.is_end_pin_active())
            {
                continue;
            }
            crate::node_view::keep_anchor_by_tag(
                &tree,
                anchor.scroll,
                anchor.anchor,
                anchor.start,
                anchor.threshold,
                &host,
                cx,
            );
        }
    }

    fn apply_scroll_end_pins(&mut self, dirty: &mut DirtyBoundaries, cx: &mut Context<Self>) {
        let candidates: Vec<(i32, Point<f32>)> = {
            let tree = self.tree.borrow();
            if tree.pinned_scrolls.is_empty() {
                return;
            }
            tree.pinned_scrolls
                .iter()
                .filter_map(|&tag| {
                    let node = tree.nodes.get(&tag)?;
                    let target = node.end_pin_target()?;
                    Some((tag, target))
                })
                .collect()
        };
        if candidates.is_empty() {
            return;
        }
        let host = self.host.clone();
        for (tag, target) in candidates {
            if crate::node_view::pin_scroll_to_end_by_tag(&self.tree, tag, target, &host, cx) {
                let tree = self.tree.borrow();
                dirty.mark_tag(&tree, tag);
            }
        }
    }

    fn deliver_own_host_reports(&self, _cx: &mut App) {
        deliver_host_reports(&self.host_reports, &self.tree);
    }

    fn install_report_waker(&self, cx: &mut Context<Self>) {
        let queue = std::rc::Rc::downgrade(&self.host_reports);
        let app = cx.to_async();
        self.host_reports.install_waker(move || {
            let (queue, app) = (queue.clone(), app.clone());
            app.foreground_executor()
                .clone()
                .spawn(async move {
                    app.update(|cx| {
                        let Some(queue) = queue.upgrade() else { return };
                        queue.release_flush();
                        if let Some(store) = store_from(cx) {
                            flush_host_reports(&store, cx);
                            store.read(cx).host.on_render();
                        }
                    });
                })
                .detach();
        });
    }

    fn apply_commands(
        &mut self,
        commands: &std::sync::Arc<std::sync::Mutex<Vec<crate::extensions::Command>>>,
        cx: &mut Context<Self>,
    ) {
        let queued: Vec<crate::extensions::Command> = {
            let mut queue = commands.lock().expect("command queue poisoned");
            queue.drain(..).collect()
        };
        for command in queued {
            match command {
                crate::extensions::Command::Transition { tag, transition } => {
                    start_component_transition_here(self, tag, transition, cx);
                }
                crate::extensions::Command::ClearTransition { tag } => {
                    let existed = {
                        let mut tree = self.tree.borrow_mut();
                        if let Some(node) = tree.nodes.get_mut(&tag) {
                            node.transition = None;
                            tree.recompute_subtree_bounds_for_tag(tag);
                            true
                        } else {
                            false
                        }
                    };
                    if existed {
                        notify_tag(&self.tree, tag, cx);
                        self.record_subtree_nodes(&[tag]);
                    }
                }
                crate::extensions::Command::Dispatch { tag, name, payload } => {
                    self.host.dispatch_event(tag, &name, &payload);
                }
                crate::extensions::Command::Wake => self.host.on_render(),
                crate::extensions::Command::ReleaseRetained { tag } => {
                    release_retained_subtree_here(self, tag, cx);
                }
                crate::extensions::Command::After { duration, run } => {
                    cx.spawn(async move |_store, cx| {
                        cx.background_executor().timer(duration).await;
                        if let Some(run) = run.lock().ok().and_then(|mut slot| slot.take()) {
                            let _ = cx.update(|cx| run(cx));
                        }
                    })
                    .detach();
                }
            }
        }
    }

    pub(crate) fn retain_subtree(&mut self, tag: i32) {
        let tree = self.tree.borrow();
        let mut descendants = Vec::new();
        let mut stack: Vec<i32> = tree
            .nodes
            .get(&tag)
            .map(|node| node.child_tags())
            .unwrap_or_default();
        let mut seen = HashSet::new();
        while let Some(child) = stack.pop() {
            if !seen.insert(child) {
                continue;
            }
            descendants.push(child);
            if let Some(node) = tree.nodes.get(&child) {
                stack.extend(node.child_tags());
            }
        }
        self.retained_subtrees.insert(tag, descendants);
    }

    pub(crate) fn tree_view<'a>(&'a self, cx: &App) -> crate::extensions::TreeView<'a> {
        self.tree_view_at(None, cx)
    }

    fn record_subtree_nodes(&mut self, tags: &[i32]) {
        let tree = self.tree.borrow();
        for tag in tags {
            if let Some(node) = tree.nodes.get(tag) {
                crate::counters::bump(crate::counters::Counter::SnapshotsCopied);
                let snapshot = node.snapshot();
                self.snapshots.insert(*tag, snapshot);
            }
        }
    }

    fn drop_snapshot(&mut self, tag: i32) {
        self.snapshots.remove(&tag);
    }

    fn rebuild_snapshots(&mut self) {
        self.snapshots.clear();
        let tree = self.tree.borrow();
        crate::counters::add(
            crate::counters::Counter::SnapshotsCopied,
            tree.nodes.len() as u64,
        );
        for (&tag, node) in &tree.nodes {
            self.snapshots.insert(tag, node.snapshot());
        }
    }

    pub(crate) fn tree_view_at<'a>(
        &'a self,
        current: Option<(i32, &'a RNNode)>,
        cx: &App,
    ) -> crate::extensions::TreeView<'a> {
        let root_tags = self
            .roots
            .values()
            .flat_map(|root| root.read(cx).root_tags.iter().copied())
            .collect();
        crate::extensions::TreeView {
            nodes: std::borrow::Cow::Borrowed(&self.snapshots),
            root_tags,
            top_inset: self.top_inset,
            animations_enabled: !cx.reduce_motion()
                && !crate::animation_policy::animations_disabled(),
            current: current.map(|(tag, node)| (tag, node.snapshot())),
            retained: &self.retained_subtrees,
        }
    }

    pub(crate) fn animations_enabled(&self, cx: &App) -> bool {
        !cx.reduce_motion() && !crate::animation_policy::animations_disabled()
    }

    /// Top-down `Inherited` pass + bottom-up `subtree_bounds` pass, flushing
    /// dirty boundaries once at the end.
    pub(crate) fn refresh_inherited(&mut self, surface_id: i32, cx: &mut Context<Self>) {
        let mut dirty = DirtyBoundaries::default();
        self.refresh_inherited_into(surface_id, &mut dirty, cx);
        dirty.flush(cx);
    }

    fn refresh_inherited_into(
        &mut self,
        surface_id: i32,
        dirty: &mut DirtyBoundaries,
        cx: &mut Context<Self>,
    ) {
        let mut roots: Vec<i32> = Vec::new();
        if let Some(root) = self.roots.get(&surface_id) {
            roots.extend(root.read(cx).root_tags.iter().copied());
        }
        {
            let tree = self.tree.borrow();
            for &portal_tag in &tree.portal_tags {
                if let Some(node) = tree.nodes.get(&portal_tag) {
                    if node.surface_id == surface_id && node.parent.is_none() {
                        roots.push(portal_tag);
                    }
                }
            }
        }
        let top_inset = self.top_inset;
        let root_tags: Vec<i32> = self
            .roots
            .values()
            .flat_map(|root| root.read(cx).root_tags.iter().copied())
            .collect();
        let animations_enabled =
            !cx.reduce_motion() && !crate::animation_policy::animations_disabled();
        self.rebuild_snapshots();
        let tree_view = crate::extensions::TreeView {
            nodes: std::borrow::Cow::Borrowed(&self.snapshots),
            root_tags,
            top_inset,
            animations_enabled,
            current: None,
            retained: &self.retained_subtrees,
        };

        let mut tree = self.tree.borrow_mut();
        for &root_tag in &roots {
            refresh_inherited_subtree(&mut tree, root_tag, top_inset, &tree_view, dirty);
            tree.compute_subtree_bounds_postorder(root_tag);
        }
    }
}

fn refresh_inherited_subtree(
    tree: &mut NodeTree,
    root_tag: i32,
    top_inset: f32,
    tree_view: &crate::extensions::TreeView,
    dirty: &mut DirtyBoundaries,
) {
    let mut pending: Vec<(i32, Option<(Inherited, InheritInput)>)> = vec![(root_tag, None)];

    while let Some((tag, parent)) = pending.pop() {
        crate::counters::bump(crate::counters::Counter::InheritedNodesWalked);
        let Some(node) = tree.nodes.get(&tag) else {
            continue;
        };
        let is_portal = tree.portal_tags.contains(&tag);
        let own = node.inherit_input(tree_view);
        let mut inherited = inherit(parent.as_ref().map(|(p, i)| (p, i)), &own);
        if is_portal {
            inherited.window_control_area = None;
        }
        let children = node.children.clone();
        let modal_count = children
            .iter()
            .filter(|child_tag| {
                tree.nodes
                    .get(child_tag)
                    .is_some_and(|child| child.view.accessibility_modal)
            })
            .count();
        let renderer = crate::extensions::component_renderer(&node.component);
        let drawn_from_elsewhere = renderer
            .as_ref()
            .is_some_and(|r| !r.draws_from_node_alone());
        let renderer_frame = renderer
            .as_ref()
            .and_then(|r| r.layout_frame(&node.component_node_shallow(), tree_view));
        let renderer_decoration = renderer
            .as_ref()
            .map(|r| r.decorate(&node.component_node_shallow(), tree_view));
        let renderer_changed = node.renderer_frame != renderer_frame
            || node.renderer_decoration != renderer_decoration;
        let old_parent_scale = node.inherited.parent_scale;
        let old_renderer_frame = node.renderer_frame;
        let changed = !node.inherited.same(&inherited);
        let render_affecting = !node.inherited.same_render_affecting(&inherited);

        for child_tag in children {
            let mut input = own.clone();
            let child_is_modal = tree
                .nodes
                .get(&child_tag)
                .is_some_and(|child| child.view.accessibility_modal);
            input.other_modal_child = modal_count > usize::from(child_is_modal);
            pending.push((child_tag, Some((inherited.clone(), input))));
        }

        let is_boundary = tree.is_boundary(tag);
        if changed || render_affecting || renderer_changed || drawn_from_elsewhere {
            if let Some(node_mut) = tree.nodes.get_mut(&tag) {
                node_mut.renderer_frame = renderer_frame;
                node_mut.renderer_decoration = renderer_decoration;
                if changed {
                    node_mut.inherited = inherited.clone();
                    node_mut.inherited.window_top_inset = top_inset;
                    node_mut.inherited.hides_subtree_self = own.hides_subtree;
                }
            }
            if render_affecting || renderer_changed || drawn_from_elsewhere {
                dirty.mark_tag(tree, tag);
            }
            if is_boundary
                && (old_parent_scale != inherited.parent_scale
                    || old_renderer_frame != renderer_frame)
            {
                dirty.mark_parent_of(tree, tag);
            }
        }
    }
}

/// Applies every host component report queued so far, in order.
pub(crate) fn flush_host_reports(store: &Entity<ViewStore>, cx: &mut App) {
    let (queue, tree) = {
        let s = store.read(cx);
        (s.host_reports.clone(), s.tree.clone())
    };
    deliver_host_reports(&queue, &tree);
}

fn deliver_host_reports(queue: &HostReportQueue, tree: &Rc<RefCell<NodeTree>>) {
    if !crate::host_component::any_host_components() {
        return;
    }
    queue.release_flush();
    let reports = queue.take();
    let mut delivered = 0;
    for report in reports {
        if let crate::host_component::HostReport::Event { tag, .. } = &report {
            if !tree.borrow().nodes.contains_key(tag) {
                continue;
            }
        }
        delivered += 1;
        match report {
            crate::host_component::HostReport::Size { tag, width, height } => {
                crate::host_component::apply_size(tag, width, height);
                if let Some(node) = tree.borrow_mut().nodes.get_mut(&tag) {
                    node.set_intrinsic_size(width, height);
                }
            }
            crate::host_component::HostReport::Insets {
                tag,
                top,
                right,
                bottom,
                left,
            } => crate::host_component::apply_insets(tag, top, right, bottom, left),
            crate::host_component::HostReport::Interactive { tag, component } => {
                if let Some(node) = tree.borrow_mut().nodes.get_mut(&tag) {
                    node.set_interactive(component);
                }
            }
            crate::host_component::HostReport::Event { send, .. } => send(),
        }
    }
    crate::counters::add(crate::counters::Counter::HostReportsDelivered, delivered);
}

pub(crate) fn start_component_transition(
    store: &Entity<ViewStore>,
    tag: i32,
    transition: crate::extensions::Transition,
    cx: &mut App,
) {
    store.update(cx, |store, cx| {
        start_component_transition_here(store, tag, transition, cx);
    });
}

fn start_component_transition_here(
    store: &mut ViewStore,
    tag: i32,
    transition: crate::extensions::Transition,
    cx: &mut Context<ViewStore>,
) {
    let updated = {
        let mut tree = store.tree.borrow_mut();
        if let Some(node) = tree.nodes.get_mut(&tag) {
            let forward = transition.to.opacity >= transition.from.opacity;
            node.transition = Some(Box::new((transition, Instant::now())));
            node.transition_forward = forward;
            tree.recompute_subtree_bounds_for_tag(tag);
            true
        } else {
            false
        }
    };
    if updated {
        notify_tag(&store.tree, tag, cx);
        store.transitioning.borrow_mut().insert(tag);
        store.record_subtree_nodes(&[tag]);
    }
}

pub(crate) fn clear_node_transition(store: &Entity<ViewStore>, tag: i32, cx: &mut App) {
    store.update(cx, |store, cx| {
        let updated = {
            let mut tree = store.tree.borrow_mut();
            if let Some(node) = tree.nodes.get_mut(&tag) {
                node.transition = None;
                tree.recompute_subtree_bounds_for_tag(tag);
                true
            } else {
                false
            }
        };
        if updated {
            notify_tag(&store.tree, tag, cx);
            store.record_subtree_nodes(&[tag]);
        }
    });
}

pub(crate) fn request_retain_subtree(tag: i32) {
    PENDING_RETAIN.with(|pending| pending.borrow_mut().insert(tag));
}

thread_local! {
    static PENDING_RETAIN: std::cell::RefCell<std::collections::HashSet<i32>> =
        std::cell::RefCell::new(std::collections::HashSet::new());
}

pub(crate) fn release_retained_subtree(store: &Entity<ViewStore>, tag: i32, cx: &mut App) {
    store.update(cx, |store, cx| {
        release_retained_subtree_here(store, tag, cx)
    });
}

fn release_retained_subtree_here(store: &mut ViewStore, tag: i32, cx: &mut Context<ViewStore>) {
    let Some(_descendants) = store.retained_subtrees.remove(&tag) else {
        return;
    };
    let (parent_tag, surface_id) = {
        let tree = store.tree.borrow();
        match tree.nodes.get(&tag) {
            Some(node) => (node.parent, node.surface_id),
            None => (None, rn_gpui_sys::ALL_SURFACES),
        }
    };
    let mut dirty = DirtyBoundaries::default();
    store.remove_native_surface_from_ancestors(surface_id, tag, parent_tag, &mut dirty, cx);
    if let Some(ptag) = parent_tag {
        let effects = {
            let mut tree = store.tree.borrow_mut();
            let eff = tree.nodes.get_mut(&ptag).map_or(0, |p| p.remove_child(tag));
            dirty.mark_tag(&tree, ptag);
            eff
        };
        store.carry_child_effect_group_change(surface_id, ptag, effects, &mut dirty, cx);
    }
    log::info!("[extensions] retained subtree released tag={tag}");
    store.refresh_inherited_into(surface_id, &mut dirty, cx);
    dirty.flush(cx);
}

/// Applies a batch Fabric mounted, unless it would change nothing on screen.
pub(crate) fn apply_mount_batch(store: &Entity<ViewStore>, batch: MountBatch, cx: &mut App) {
    if store.read(cx).is_scroll_echo(&batch) {
        return;
    }
    store.update(cx, |store, cx| store.apply_batch(batch, cx));
}

/// Applies a batch Fabric mounted from inside `window`'s `on_next_frame`
/// callback, reusing the already-borrowed `&mut Window` when the target surface
/// belongs to `window`.
pub(crate) fn apply_mount_batch_in_window(
    store: &Entity<ViewStore>,
    batch: MountBatch,
    window: &mut Window,
    cx: &mut App,
) {
    if store.read(cx).is_scroll_echo(&batch) {
        return;
    }
    store.update(cx, |store, cx| {
        store.apply_batch_with_window(batch, Some(window), cx)
    });
}

/// Writes the props a native animation produced straight to their node in
/// `NodeTree`, without touching `Entity<ViewStore>` and notifying only the
/// node's enclosing coarse boundary.
pub(crate) fn apply_animated_props(
    store: &Entity<ViewStore>,
    props: &rn_gpui_sys::ffi::AnimatedPropsFlat,
    cx: &mut App,
) {
    if !(props.has_opacity
        || props.has_transform
        || props.reset_transform
        || props.has_background_color
        || props.has_text_color)
    {
        return;
    }
    let tree = store.read(cx).tree.clone();
    let dirty = {
        let mut tree_mut = tree.borrow_mut();
        let Some(node) = tree_mut.nodes.get_mut(&props.tag) else {
            return;
        };
        if !node.animated_props_differ(props) {
            return;
        }
        crate::counters::bump(crate::counters::Counter::AnimatedPropsApplied);
        let was_transparent = node.is_transparent();
        let was_backface_hidden = node.backface_hidden();
        if props.has_opacity {
            node.set_animated_opacity(props.opacity);
        }
        if props.has_background_color {
            node.set_animated_background_color(props.background_color);
        }
        if props.has_text_color {
            node.set_animated_text_color(props.text_color);
        }
        if props.has_transform {
            node.set_animated_transform(Some(props.transform));
        } else if props.reset_transform {
            node.set_animated_transform(None);
        }
        let now_transparent = node.is_transparent();
        let now_backface_hidden = node.backface_hidden();
        if props.has_transform || props.reset_transform {
            tree_mut.recompute_subtree_bounds_for_tag(props.tag);
        }
        let mut dirty = DirtyBoundaries::default();
        dirty.mark_tag(&tree_mut, props.tag);
        if was_backface_hidden != now_backface_hidden {
            dirty.mark_parent_of(&tree_mut, props.tag);
        }
        if was_transparent != now_transparent {
            dirty.mark_descendant_boundaries(&tree_mut, props.tag);
        }
        dirty
    };
    dirty.flush(cx);
}

fn log_mount_op(op: &MountOp) {
    log::debug!(
        "[store]   {:<6} tag={} parent={} index={} {:<30} frame=({:.1},{:.1} {:.1}x{:.1}) props_changed={} props={}",
        kind_name(op.kind),
        op.tag,
        op.parent_tag,
        op.index,
        op.component,
        op.frame.x,
        op.frame.y,
        op.frame.w,
        op.frame.h,
        op.props_changed,
        op.extension_props_json,
    );
}

fn kind_name(kind: MountKind) -> &'static str {
    match kind {
        MountKind::Create => "Create",
        MountKind::Delete => "Delete",
        MountKind::Insert => "Insert",
        MountKind::Remove => "Remove",
        MountKind::Update => "Update",
        _ => "Unknown",
    }
}

pub struct OverlayHost {
    overlays: Vec<(i32, Entity<SurfaceRootView>)>,
    portals: Vec<(i32, Entity<RNBoundaryView>)>,
}

impl OverlayHost {
    pub fn new() -> Self {
        Self {
            overlays: Vec::new(),
            portals: Vec::new(),
        }
    }

    #[cfg(test)]
    pub(crate) fn overlay_count(&self) -> usize {
        self.overlays.len()
    }

    pub fn insert(&mut self, surface_id: i32, overlay: Entity<SurfaceRootView>) {
        if !self.overlays.iter().any(|(id, _)| *id == surface_id) {
            self.overlays.push((surface_id, overlay));
        }
    }

    pub fn remove(&mut self, surface_id: i32) {
        self.overlays.retain(|(id, _)| *id != surface_id);
    }

    pub fn clear(&mut self) {
        self.overlays.clear();
        self.portals.clear();
    }

    pub fn insert_portal(&mut self, tag: i32, portal: Entity<RNBoundaryView>) {
        if !self.portals.iter().any(|(existing, _)| *existing == tag) {
            self.portals.push((tag, portal));
        }
    }

    pub fn remove_portal(&mut self, tag: i32) {
        self.portals.retain(|(existing, _)| *existing != tag);
    }

    pub(crate) fn overlay_surfaces(&self) -> impl DoubleEndedIterator<Item = i32> + '_ {
        self.overlays.iter().map(|(surface_id, _)| *surface_id)
    }

    pub(crate) fn portal_tags(&self) -> impl DoubleEndedIterator<Item = i32> + '_ {
        self.portals.iter().map(|(tag, _)| *tag)
    }
}

impl Render for OverlayHost {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        let host = div().absolute().top_0().left_0();
        if self.overlays.is_empty() && self.portals.is_empty() {
            host.into_any_element()
        } else {
            let content = host
                .size_full()
                .children(self.portals.iter().map(|(_, portal)| portal.clone()))
                .children(self.overlays.iter().map(|(_, overlay)| overlay.clone()));
            crate::boundary_view::DeferredTransformed::new(content, 100, false).into_any_element()
        }
    }
}

pub struct SurfaceRootView {
    surface_id: i32,
    pub(crate) kind: SurfaceKind,
    pub(crate) render_count: Cell<u64>,
    pub root_tags: Vec<i32>,
    native_surfaces: u32,
    background_color: Option<u32>,
    app_content: Option<gpui::AnyView>,
    pub overlay_host: Option<Entity<OverlayHost>>,
    pub perf_monitor: Option<Entity<crate::desktop::perf_monitor::PerfMonitor>>,
    pub menu_bar: Option<Entity<crate::desktop::gpui_menu::MenuBar>>,
    pub menu_bar_activation_subscription: Option<Subscription>,
    focus_restore: Option<Subscription>,
    window_focus: Option<gpui::FocusHandle>,
    image_cache_release: Option<Subscription>,
    #[cfg(all(target_os = "macos", feature = "visual-capture"))]
    native_view_probe: Option<Entity<crate::native_view_probe::NativeViewCompositionProbeView>>,
}

impl SurfaceRootView {
    pub fn new(surface_id: i32) -> Self {
        Self::with_kind(surface_id, SurfaceKind::Window)
    }

    pub fn with_kind(surface_id: i32, kind: SurfaceKind) -> Self {
        Self {
            surface_id,
            kind,
            render_count: Cell::new(0),
            root_tags: Vec::new(),
            native_surfaces: 0,
            background_color: None,
            app_content: None,
            overlay_host: None,
            perf_monitor: None,
            menu_bar: None,
            menu_bar_activation_subscription: None,
            focus_restore: None,
            window_focus: None,
            image_cache_release: None,
            #[cfg(all(target_os = "macos", feature = "visual-capture"))]
            native_view_probe: None,
        }
    }

    pub fn set_app_content(&mut self, view: gpui::AnyView) {
        self.app_content = Some(view);
    }

    pub fn with_overlay_host(mut self, overlay_host: Entity<OverlayHost>) -> Self {
        self.overlay_host = Some(overlay_host);
        self
    }

    pub fn with_background_color(mut self, argb: Option<u32>) -> Self {
        self.background_color = argb;
        self
    }

    pub fn set_background_color(&mut self, argb: Option<u32>) -> bool {
        if self.background_color == argb {
            return false;
        }
        self.background_color = argb;
        true
    }

    #[cfg(all(target_os = "macos", feature = "visual-capture"))]
    pub fn with_native_view_probe(
        mut self,
        native_view_probe: Entity<crate::native_view_probe::NativeViewCompositionProbeView>,
    ) -> Self {
        self.native_view_probe = Some(native_view_probe);
        self
    }

    pub fn insert_child(&mut self, index: usize, tag: i32) {
        let index = index.min(self.root_tags.len());
        self.root_tags.insert(index, tag);
    }

    pub fn remove_child(&mut self, tag: i32) {
        self.root_tags.retain(|child_tag| *child_tag != tag);
    }

    pub fn clear_children(&mut self) {
        self.root_tags.clear();
        self.native_surfaces = 0;
    }

    pub(crate) fn add_native_surfaces(&mut self, delta: u32) -> bool {
        let before = self.native_surfaces;
        self.native_surfaces = before.saturating_add(delta);
        before == 0 && self.native_surfaces != 0
    }

    pub(crate) fn sub_native_surfaces(&mut self, delta: u32) -> bool {
        let before = self.native_surfaces;
        self.native_surfaces = before.saturating_sub(delta);
        before != 0 && self.native_surfaces == 0
    }

    pub(crate) fn has_native_surface(&self) -> bool {
        self.native_surfaces > 0
    }

    fn render_root_children(&self, window: &mut Window, cx: &mut App) -> Vec<gpui::AnyElement> {
        let Some((tree, focus_registry, store)) = cx
            .try_global::<TreeGlobal>()
            .map(|g| (g.tree.clone(), g.focus_registry.clone(), g.store.clone()))
        else {
            return Vec::new();
        };
        let has_native = self.has_native_surface();
        let mut above = None;
        let mut elements = Vec::with_capacity(self.root_tags.len());
        for &tag in &self.root_tags {
            let mut element = crate::boundary_view::render_node(
                &tree,
                &focus_registry,
                &store,
                None,
                tag,
                None,
                &[],
                false,
                window,
                cx,
            );
            if let Some(surface) = above {
                element =
                    crate::native_surface::OnSurface::new(element, surface).into_any_element();
            }
            if has_native {
                above = tree.borrow().surface_after(tag).or(above);
            }
            elements.push(element);
        }
        elements
    }

    fn zoomed(root: gpui::Div, surface_id: i32, window: &Window) -> gpui::AnyElement {
        let zoom = crate::desktop::zoom::get(surface_id);
        if (zoom - 1.0).abs() < f32::EPSILON {
            return root.into_any_element();
        }
        let viewport = window.viewport_size();
        let frame = crate::desktop::window_frame::insets_of(surface_id);
        let width = f32::from(viewport.width) - frame.horizontal();
        let height = f32::from(viewport.height)
            - frame.vertical()
            - crate::desktop::gpui_menu::menu_bar_inset_for_window_id(surface_id as u32);
        let matrix = gpui::TransformationMatrix {
            rotation_scale: [[zoom, 0.0], [0.0, zoom]],
            translation: [0.0, 0.0],
        };
        div()
            .size_full()
            .overflow_hidden()
            .child(crate::transform::Transformed::new(
                root.w(px((width / zoom).max(1.0)))
                    .h(px((height / zoom).max(1.0)))
                    .into_any_element(),
                matrix,
            ))
            .into_any_element()
    }
}

#[cfg(target_os = "linux")]
fn resize_border(window: &mut Window) -> Option<gpui::AnyElement> {
    if !matches!(
        window.window_decorations(),
        gpui::Decorations::Client { .. }
    ) {
        return None;
    }
    if !window.is_resizable() {
        return None;
    }
    let size = window.viewport_size();
    let (width, height) = (f32::from(size.width), f32::from(size.height));
    let mut border = div().absolute().inset_0().size_full();
    for edge in crate::desktop::client_frame::EDGES {
        let bounds = crate::desktop::client_frame::border_bounds(edge, width, height);
        border = border.child(
            div()
                .absolute()
                .left(bounds.origin.x)
                .top(bounds.origin.y)
                .w(bounds.size.width)
                .h(bounds.size.height)
                .cursor(crate::desktop::client_frame::edge_cursor(edge))
                .on_mouse_down(
                    gpui::MouseButton::Left,
                    move |event: &gpui::MouseDownEvent, window, cx| {
                        if event.click_count > 1 {
                            return;
                        }
                        window.start_window_resize(edge);
                        cx.stop_propagation();
                    },
                ),
        );
    }
    Some(border.into_any_element())
}

#[cfg(target_os = "linux")]
fn framed(
    content: gpui::Div,
    tiling: gpui::Tiling,
    surface_id: i32,
    window: &mut Window,
) -> gpui::AnyElement {
    use crate::desktop::window_frame;

    let frame = window_frame::frame();
    let insets = window_frame::insets_of(surface_id);
    let placement = window_frame::placement_of(surface_id);
    let tiling = if placement.is_some() {
        gpui::Tiling::default()
    } else {
        tiling
    };
    let bare = placement.is_some_and(|placement| placement.bare);
    let radius = px(if bare { 0.0 } else { frame.radius });
    let round = |element: gpui::Div| {
        element
            .when(!(tiling.top || tiling.left), |element| {
                element.rounded_tl(radius)
            })
            .when(!(tiling.top || tiling.right), |element| {
                element.rounded_tr(radius)
            })
            .when(!(tiling.bottom || tiling.left), |element| {
                element.rounded_bl(radius)
            })
            .when(!(tiling.bottom || tiling.right), |element| {
                element.rounded_br(radius)
            })
    };
    let mut body = round(
        div()
            .size_full()
            .relative()
            .overflow_hidden()
            .overflow_clips_corners(),
    )
    .when(
        !bare && !tiling.is_tiled() && frame.shadow_alpha > 0.0,
        |element| {
            element.shadow(vec![gpui::BoxShadow::new(
                px(0.0),
                px(frame.shadow_dy),
                gpui::hsla(0.0, 0.0, 0.0, frame.shadow_alpha),
            )
            .blur_radius(px(frame.shadow_blur))
            .spread_radius(px(frame.shadow_spread))])
        },
    )
    .child(content);
    if !bare && !tiling.is_tiled() {
        body = body.child(
            round(div().absolute().inset_0())
                .border_1()
                .border_color(gpui::rgba(frame.border)),
        );
    }
    let mut shell = div()
        .size_full()
        .relative()
        .pl(px(insets.left))
        .pt(px(insets.top))
        .pr(px(insets.right))
        .pb(px(insets.bottom));
    if let Some(placement) = placement {
        window.set_input_region(Some(&[gpui::Bounds {
            origin: gpui::point(px(insets.left), px(insets.top)),
            size: gpui::size(px(placement.size.0), px(placement.size.1)),
        }]));
    }
    shell = shell.child(body);
    if let Some(border) = resize_border(window) {
        shell = shell.child(border);
    }
    shell.into_any_element()
}

struct UnfocusedKeyTarget {
    tag: i32,
    escape_target: Option<i32>,
    close_request: Option<(i32, String)>,
    host: crate::host::Host,
    frame_hook: FrameHook,
}

fn is_modal_container(node: &crate::node_view::RNNode) -> bool {
    node.view.accessibility_modal
        || crate::extensions::component_portal(&node.component, &node.extension_props)
            .is_some_and(|portal| portal.visible)
}

fn find_passive_focusable_root(tree: &crate::node_tree::NodeTree, root_tag: i32) -> Option<i32> {
    let mut queue = std::collections::VecDeque::from([root_tag]);
    while let Some(tag) = queue.pop_front() {
        let Some(node) = tree.nodes.get(&tag) else {
            continue;
        };
        if node.view.display_none
            || node.view.accessibility_hidden
            || node.view.accessibility_important == 3
            || is_modal_container(node)
        {
            continue;
        }
        if node.focusable && !node.view.accessibility_responds_to_interaction {
            return Some(tag);
        }
        queue.extend(node.children.iter().copied());
    }
    None
}

fn unfocused_key_target(
    window_focus: Option<&gpui::FocusHandle>,
    window: &Window,
    root_tags: &[i32],
    cx: &App,
) -> Option<UnfocusedKeyTarget> {
    let window_focus = window_focus?;
    if window
        .focused(cx)
        .is_some_and(|focused| focused != *window_focus)
    {
        return None;
    }

    let store = store_from(cx)?;
    let window_id = window.window_handle().window_id();
    let store_ref = store.read(cx);
    let tree = store_ref.tree.borrow();
    let node_in_window = |node: &crate::node_view::RNNode| {
        store_ref
            .window_for(node.surface_id)
            .unwrap_or(store_ref.window)
            .window_id()
            == window_id
    };

    if let Some(modal_tag) = crate::accessibility::active_modal_tag(window_id, cx) {
        if tree
            .nodes
            .get(&modal_tag)
            .is_some_and(|node| node_in_window(node) && tree.is_node_visible_in_tree(modal_tag))
        {
            let mut close_request = None;
            let mut current = Some(modal_tag);
            while let Some(tag) = current {
                let Some(node) = tree.nodes.get(&tag) else {
                    break;
                };
                if let Some(event) =
                    crate::extensions::component_portal(&node.component, &node.extension_props)
                        .filter(|portal| portal.visible)
                        .and_then(|portal| portal.close_request_event)
                {
                    close_request = Some((tag, event));
                    break;
                }
                current = node.parent;
            }
            return Some(UnfocusedKeyTarget {
                tag: modal_tag,
                escape_target: tree.accessibility_escape_target(modal_tag),
                close_request,
                host: tree.host.clone(),
                frame_hook: tree.frame_hook.clone(),
            });
        }
    }

    let root_tag = root_tags.iter().copied().find(|tag| {
        tree.nodes.get(tag).is_some_and(|node| {
            node_in_window(node)
                && tree.is_node_visible_in_tree(*tag)
                && crate::extensions::component_portal(&node.component, &node.extension_props)
                    .is_none_or(|portal| portal.visible)
        })
    })?;
    let target_tag = find_passive_focusable_root(&tree, root_tag).unwrap_or(root_tag);
    Some(UnfocusedKeyTarget {
        tag: target_tag,
        escape_target: tree.accessibility_escape_target(target_tag),
        close_request: None,
        host: tree.host.clone(),
        frame_hook: tree.frame_hook.clone(),
    })
}

impl Render for SurfaceRootView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        crate::focus_modality::ensure_installed(cx);
        self.render_count.set(self.render_count.get() + 1);
        let root_id = cx.entity_id();
        if self.image_cache_release.is_none() {
            self.image_cache_release = Some(cx.on_release(move |_, cx| {
                crate::builtins::image::release_view(root_id, cx);
            }));
        }
        crate::builtins::image::begin_view_render(root_id, cx);
        if self.kind == SurfaceKind::Window && self.focus_restore.is_none() {
            let handle = self
                .window_focus
                .get_or_insert_with(|| cx.focus_handle().tab_stop(false))
                .clone();
            let window_id = window.window_handle().window_id();
            crate::focus_restore::set_window_fallback_focus(window_id, &handle, cx);
            if window.focused(cx).is_none() {
                handle.focus(window, cx);
            }
            self.focus_restore = Some(crate::focus_restore::restore_on_focus_lost(window, cx));
        }
        let child_elements = self.render_root_children(window, &mut **cx);
        if self.kind == SurfaceKind::Embedded {
            let embedded = div()
                .size_full()
                .relative()
                .capture_any_mouse_down(|_, window, cx| {
                    crate::focus_modality::clear_keyboard_navigation(window, cx);
                    crate::events::begin_press()
                })
                .capture_any_mouse_up(|_, _, _| crate::events::begin_press_dispatch())
                .children(child_elements)
                .into_any_element();
            return crate::builtins::image::scope(root_id, embedded, cx);
        }
        let mut root = div()
            .size_full()
            .relative()
            .capture_any_mouse_down(|_, window, cx| {
                crate::focus_modality::clear_keyboard_navigation(window, cx);
                crate::tooltip::dismiss(window, cx);
                crate::events::begin_press()
            })
            .capture_any_mouse_up(|_, _, _| crate::events::begin_press_dispatch())
            .on_mouse_exit(cx.listener(|_this, _event, window, cx| {
                crate::events::leave_root(window, cx);
            }))
            .capture_key_down(|event, window, cx| {
                if event.keystroke.key == "escape" && crate::drag_drop::cancel(window, cx) {
                    cx.stop_propagation();
                }
            })
            .on_drag_move::<gpui::ExternalPaths>(crate::file_drop::moved)
            .on_mouse_move(|event, window, cx| {
                if crate::drag_drop::tracking() {
                    crate::drag_drop::moved(
                        window,
                        cx,
                        None,
                        event.position,
                        event.pressed_button.is_some(),
                    );
                    return;
                }
                if crate::file_drop::live(window, cx) {
                    crate::file_drop::left_unanswered(window, cx, event.position);
                    return;
                }
                if event.pressed_button.is_none() {
                    crate::events::hover(window, cx, None, event.position);
                    return;
                }
                if crate::events::press_belongs_to_window() {
                    return;
                }
                crate::events::move_pressed(
                    window,
                    cx,
                    None,
                    event.position,
                    crate::node_view::modifier_state(event.modifiers),
                );
            })
            .on_mouse_up(gpui::MouseButton::Left, |event, window, cx| {
                if crate::drag_drop::tracking() {
                    if crate::drag_drop::released(window, cx, None, event.position) {
                        return;
                    }
                }
                if crate::events::press_belongs_to_window() {
                    return;
                }
                if let Some(target) = crate::events::active_touch_target(cx) {
                    crate::events::send(
                        window,
                        cx,
                        &target,
                        event.position,
                        crate::events::Phase::End,
                        Some(crate::events::Button::Left),
                        crate::node_view::modifier_state(event.modifiers),
                    );
                }
            })
            .child(crate::events::outside_window_pointer())
            .children(self.app_content.clone())
            .children(child_elements);
        #[cfg(all(target_os = "macos", feature = "visual-capture"))]
        if let Some(native_view_probe) = &self.native_view_probe {
            root = root.child(native_view_probe.clone());
        }
        if let Some(overlay_host) = &self.overlay_host {
            root = root.child(overlay_host.clone());
        }
        if let Some(monitor) = self.perf_monitor.clone() {
            root = root.child(monitor);
        }
        if crate::node_view::is_a11y_active(window) {
            if let Some(announcement) = crate::accessibility::current_announcement() {
                root = root.child(crate::accessibility::announcement_element(announcement));
            }
        }
        let content = div()
            .id("surface-content")
            .flex_1()
            .min_h_0()
            .capture_any_mouse_down(cx.listener(|_this, _event, _window, cx| {
                let _ = crate::desktop::gpui_menu::MenuPopup::dismiss(cx);
            }))
            .child(Self::zoomed(root, self.surface_id, window));
        let app_context =
            gpui::KeyContext::parse(crate::desktop::keymap::APP_CONTEXT).unwrap_or_default();
        let window_id = self.surface_id as u32;
        let menu_bar = self
            .menu_bar
            .clone()
            .filter(|_| crate::desktop::gpui_menu::menu_bar_in_window(window_id));
        let mut window_root = div()
            .size_full()
            .flex()
            .flex_col()
            .relative()
            .key_context(app_context)
            .on_key_down(cx.listener(|this, event: &gpui::KeyDownEvent, window, cx| {
                if let Some(target) =
                    unfocused_key_target(this.window_focus.as_ref(), window, &this.root_tags, cx)
                {
                    crate::node_view::dispatch_key(
                        target.tag,
                        "topKeyDown",
                        &event.keystroke,
                        event.is_held,
                        window,
                        cx,
                    );
                    if event.keystroke.key == "escape" {
                        if let Some(escape_tag) = target.escape_target {
                            crate::node_view::dispatch_accessibility_event(
                                escape_tag,
                                "accessibilityEscape",
                                &serde_json::json!({}),
                                window,
                                cx,
                            );
                            target.frame_hook.arm(window);
                            cx.stop_propagation();
                            return;
                        }
                        if let Some((portal_tag, close_event)) = target.close_request {
                            target.host.dispatch_event(
                                portal_tag,
                                &close_event,
                                &serde_json::json!({}),
                            );
                            target.frame_hook.arm(window);
                            cx.stop_propagation();
                            return;
                        }
                    }
                    target.frame_hook.arm(window);
                }
                if crate::focus_modality::handle_tab_navigation(event, window, cx) {
                    cx.stop_propagation();
                    return;
                }
                if crate::desktop::app_menu::consume_unhandled_edit_press(cx) {
                    cx.stop_propagation();
                }
            }))
            .on_key_up(cx.listener(|this, event: &gpui::KeyUpEvent, window, cx| {
                if let Some(target) =
                    unfocused_key_target(this.window_focus.as_ref(), window, &this.root_tags, cx)
                {
                    crate::node_view::dispatch_key(
                        target.tag,
                        "topKeyUp",
                        &event.keystroke,
                        false,
                        window,
                        cx,
                    );
                    target.frame_hook.arm(window);
                }
            }))
            .on_modifiers_changed(cx.listener(
                |this, event: &gpui::ModifiersChangedEvent, window, cx| {
                    let Some(target) = unfocused_key_target(
                        this.window_focus.as_ref(),
                        window,
                        &this.root_tags,
                        cx,
                    ) else {
                        return;
                    };
                    for change in crate::modifier_keys::changes(window, &event.modifiers, cx) {
                        crate::node_view::dispatch_modifier(
                            target.tag,
                            change,
                            &event.modifiers,
                            cx,
                        );
                    }
                    crate::modifier_keys::record(window, event.modifiers, cx);
                    target.frame_hook.arm(window);
                },
            ));
        if let Some(window_focus) = &self.window_focus {
            window_root = window_root.track_focus(window_focus);
        }
        if let Some(argb) = self.background_color {
            window_root = window_root.bg(crate::style::color(argb));
        }
        if let Some(tooltip) = crate::tooltip::drawn_element(window) {
            window_root = window_root.child(tooltip);
        }
        window_root = match (
            menu_bar,
            crate::desktop::gpui_menu::menu_bar_slot(window_id),
        ) {
            (Some(menu_bar), None) => window_root.child(menu_bar).child(content),
            (Some(menu_bar), Some(slot)) => window_root.child(content).child(
                div()
                    .absolute()
                    .left(px(slot.x))
                    .top(px(slot.y))
                    .w(px(slot.width))
                    .h(px(slot.height))
                    .child(menu_bar),
            ),
            (None, _) => window_root.child(content),
        };
        if self.surface_id == APP_SURFACE_ID {
            for (button, event_name) in [
                (
                    MouseButton::Navigate(NavigationDirection::Back),
                    "hardwareBackPress",
                ),
                (
                    MouseButton::Navigate(NavigationDirection::Forward),
                    "hardwareForwardPress",
                ),
            ] {
                window_root = window_root.on_mouse_down(
                    button,
                    cx.listener(move |_this, _event, window, cx| {
                        if let Some(store) = cx.try_global::<StoreGlobal>() {
                            let store = store.0.read(cx);
                            store.host.emit_device_event(event_name);
                            store.frame_hook.arm(window);
                            log::info!("[navigation] emitted {event_name} from mouse button");
                        }
                        cx.stop_propagation();
                    }),
                );
            }
        }
        #[cfg(target_os = "linux")]
        if crate::desktop::window_frame::is_framed(self.surface_id) {
            if let gpui::Decorations::Client { tiling } = window.window_decorations() {
                let framed_root = framed(window_root, tiling, self.surface_id, window);
                return crate::builtins::image::scope(root_id, framed_root, cx);
            }
        }
        #[cfg(target_os = "linux")]
        if let Some(border) = resize_border(window) {
            window_root = window_root.child(border);
        }
        crate::builtins::image::scope(root_id, window_root.into_any_element(), cx)
    }
}

struct ScrollAnchor {
    scroll: i32,
    anchor: i32,
    start: f32,
    threshold: Option<f32>,
}

thread_local! {
    static SURFACE_WINDOWS: std::cell::RefCell<HashMap<i32, AnyWindowHandle>> =
        std::cell::RefCell::new(HashMap::new());
}

pub(crate) fn note_surface_window(surface_id: i32, window: Option<AnyWindowHandle>) {
    SURFACE_WINDOWS.with(|windows| {
        let mut windows = windows.borrow_mut();
        match window {
            Some(window) => windows.insert(surface_id, window),
            None => windows.remove(&surface_id),
        };
    });
}

pub(crate) fn window_of_surface(surface_id: i32) -> Option<AnyWindowHandle> {
    SURFACE_WINDOWS.with(|windows| windows.borrow().get(&surface_id).copied())
}

pub fn store_from(cx: &App) -> Option<Entity<ViewStore>> {
    cx.try_global::<StoreGlobal>()
        .map(|global| global.0.clone())
}

#[cfg(test)]
pub(crate) fn test_store_handle(cx: &mut gpui::TestAppContext) -> crate::extensions::StoreHandle {
    let overlay_host = cx.new(|_| OverlayHost::new());
    let window = cx.open_window(gpui::size(gpui::px(120.0), gpui::px(100.0)), {
        let overlay_host = overlay_host.clone();
        move |_, _| SurfaceRootView::new(1).with_overlay_host(overlay_host)
    });
    let root = window.root(cx).unwrap();
    let any_window: gpui::AnyWindowHandle = window.into();
    let host = crate::host::Host::test_stub();
    let frame_hook = FrameHook::new(host.clone());
    let store = cx.new(|cx| {
        ViewStore::new(
            host,
            any_window,
            frame_hook,
            overlay_host,
            LayoutEventOwner::ShadowTree,
            cx,
        )
    });
    cx.update(|cx| cx.set_global(StoreGlobal(store.clone())));
    let _ = root;
    crate::extensions::StoreHandle::new(store.downgrade())
}

#[cfg(test)]
pub(crate) mod test_support {
    use super::{LayoutEventOwner, OverlayHost, StoreGlobal, SurfaceRootView, ViewStore};
    use crate::{frame::FrameHook, host::Host};
    use gpui::{px, AppContext, TestAppContext};
    use rn_gpui_sys::ffi::{MountBatch, MountKind, MountOp, ParagraphFlat, RectF, ViewPropsFlat};

    pub(crate) fn op(kind: MountKind) -> MountOp {
        MountOp {
            kind,
            tag: 101,
            parent_tag: -1,
            index: 0,
            component: "View".into(),
            frame: RectF {
                x: 10.0,
                y: 12.0,
                w: 40.0,
                h: 30.0,
            },
            props_changed: true,
            view: ViewPropsFlat {
                opacity: 1.0,
                ..Default::default()
            },
            extension_props_json: String::new(),
            host_index: -1,
            host_props_handle: 0,
            host_emitter_handle: 0,
            host_changed: 0,
            host_changed_more: Vec::new(),
            has_paragraph: false,
            paragraph: ParagraphFlat::default(),
            layout_changed: false,
            layout_patch: 0,
        }
    }

    pub(crate) fn native_indices(
    ) -> &'static std::sync::Mutex<std::collections::HashMap<String, i32>> {
        static INDICES: std::sync::OnceLock<
            std::sync::Mutex<std::collections::HashMap<String, i32>>,
        > = std::sync::OnceLock::new();
        INDICES.get_or_init(Default::default)
    }

    pub(crate) fn create(tag: i32, component: &'static str) -> MountOp {
        let mut create = op(MountKind::Create);
        create.tag = tag;
        create.component = component.into();
        if let Some(index) = native_indices().lock().unwrap().get(component) {
            create.host_index = *index;
        }
        create
    }

    pub(crate) fn insert(tag: i32, parent: i32) -> MountOp {
        let mut insert = op(MountKind::Insert);
        insert.tag = tag;
        insert.parent_tag = parent;
        insert
    }

    pub(crate) fn store_with_layout_owner(
        cx: &mut TestAppContext,
        layout_event_owner: LayoutEventOwner,
    ) -> (gpui::Entity<ViewStore>, gpui::Entity<SurfaceRootView>) {
        let overlay_host = cx.new(|_| OverlayHost::new());
        let window = cx.open_window(gpui::size(px(120.0), px(100.0)), {
            let overlay_host = overlay_host.clone();
            move |_, _| SurfaceRootView::new(1).with_overlay_host(overlay_host)
        });
        let root = window.root(cx).expect("surface root exists");
        let any_window: gpui::AnyWindowHandle = window.into();
        let host = Host::test_stub();
        let frame_hook = FrameHook::new(host.clone());
        let store = cx.new(|cx| {
            ViewStore::new(
                host,
                any_window,
                frame_hook,
                overlay_host,
                layout_event_owner,
                cx,
            )
        });
        cx.update(|cx| cx.set_global(StoreGlobal(store.clone())));
        store.update(cx, |store, _| store.register_root(1, root.clone()));
        (store, root)
    }

    pub(crate) fn store_with_root(
        cx: &mut TestAppContext,
    ) -> (gpui::Entity<ViewStore>, gpui::Entity<SurfaceRootView>) {
        store_with_layout_owner(cx, LayoutEventOwner::ShadowTree)
    }

    pub(crate) fn apply(
        cx: &mut TestAppContext,
        store: &gpui::Entity<ViewStore>,
        ops: Vec<MountOp>,
    ) {
        store.update(cx, |store, cx| {
            store.apply_batch(
                MountBatch {
                    surface_id: 1,
                    ops,
                    ..Default::default()
                },
                cx,
            );
        });
    }

    pub(crate) fn draw(cx: &mut TestAppContext, window: gpui::AnyWindowHandle) {
        cx.update_window(window, |_, window, app| window.draw(app).clear(app))
            .unwrap();
    }

    pub(crate) fn activate(cx: &mut TestAppContext, window: gpui::AnyWindowHandle) {
        cx.update_window(window, |_, window, _| window.activate_window())
            .unwrap();
        cx.run_until_parked();
    }

    pub(crate) fn focus_node(
        cx: &mut TestAppContext,
        store: &gpui::Entity<ViewStore>,
        window: gpui::AnyWindowHandle,
        tag: i32,
    ) {
        let handle = cx.read_entity(store, |store, _| {
            store
                .tree
                .borrow()
                .nodes
                .get(&tag)
                .and_then(|n| n.focus_handle.clone())
                .expect("node has a handle")
        });
        cx.update_window(window, |_, window, app| {
            window.focus(&handle, app);
        })
        .unwrap();
        draw(cx, window);
        assert_eq!(focused_tag(cx, store, window), Some(tag));
    }

    pub(crate) fn focused_tag(
        cx: &mut TestAppContext,
        store: &gpui::Entity<ViewStore>,
        window: gpui::AnyWindowHandle,
    ) -> Option<i32> {
        let store = store.clone();
        cx.update_window(window, |_, window, app| {
            let focused = window.focused(app)?;
            store
                .read(app)
                .tree
                .borrow()
                .nodes
                .iter()
                .find(|(_, node)| node.focus_handle.as_ref() == Some(&focused))
                .map(|(tag, _)| *tag)
        })
        .unwrap()
    }
}

#[cfg(test)]
mod test_app_context_tests {
    use super::test_support::{
        activate, apply, create, draw, focus_node, focused_tag, insert, native_indices, op,
        store_with_layout_owner, store_with_root,
    };
    use super::{
        flush_host_reports, LayoutEventOwner, OverlayHost, StoreGlobal, SurfaceKind,
        SurfaceRootView, ViewStore,
    };
    use crate::{frame::FrameHook, host::Host};
    use gpui::{px, AppContext, TestAppContext};
    use rn_gpui_sys::ffi::{MountBatch, MountKind, MountOp, RectF};

    fn register_native_component(name: &str) {
        let mut indices = native_indices().lock().unwrap();
        if indices.contains_key(name) {
            return;
        }
        let index = 1000 + indices.len() as u32;
        crate::host_component::declare_host_component(
            index,
            name,
            crate::host_component::HostComponentOptions {
                native_surface: true,
                ..Default::default()
            },
        );
        indices.insert(name.to_string(), index as i32);
    }

    fn remove(tag: i32, parent: i32) -> MountOp {
        let mut remove = op(MountKind::Remove);
        remove.tag = tag;
        remove.parent_tag = parent;
        remove
    }

    fn delete(tag: i32) -> MountOp {
        let mut delete = op(MountKind::Delete);
        delete.tag = tag;
        delete
    }

    fn count_of(cx: &mut TestAppContext, store: &gpui::Entity<ViewStore>, tag: i32) -> Option<u32> {
        cx.read_entity(store, |store, _| {
            store
                .tree
                .borrow()
                .nodes
                .get(&tag)
                .map(|node| node.native_surface_descendants)
        })
    }

    #[gpui::test]
    fn an_embedded_root_is_not_an_overlay(cx: &mut TestAppContext) {
        let (store, _root) = store_with_root(cx);
        let (embedded, overlay_count) = store.update(cx, |store, cx| {
            let root = store.ensure_embedded_root(5, cx);
            (root, store.overlay_host.read(cx).overlay_count())
        });
        assert_eq!(overlay_count, 0, "an embedded surface is not an overlay");
        assert_eq!(
            embedded.read_with(cx, |root, _| root.kind),
            SurfaceKind::Embedded
        );

        let (logbox, overlay_count) = store.update(cx, |store, cx| {
            let root = store.ensure_root(2, cx);
            (root, store.overlay_host.read(cx).overlay_count())
        });
        assert_eq!(overlay_count, 1);
        assert_eq!(
            logbox.read_with(cx, |root, _| root.kind),
            SurfaceKind::Overlay
        );
    }

    fn root_count(cx: &mut TestAppContext, root: &gpui::Entity<SurfaceRootView>) -> u32 {
        root.read_with(cx, |root, _| root.native_surfaces)
    }

    fn effect_count_of(
        cx: &mut TestAppContext,
        store: &gpui::Entity<ViewStore>,
        tag: i32,
    ) -> Option<u32> {
        cx.read_entity(store, |store, _| {
            store
                .tree
                .borrow()
                .nodes
                .get(&tag)
                .map(|node| node.effect_group_descendants)
        })
    }

    fn translucent(mut create: MountOp) -> MountOp {
        create.view.opacity = 0.5;
        create
    }

    #[gpui::test]
    fn a_translucent_node_is_counted_up_the_parent_chain_and_off_again(cx: &mut TestAppContext) {
        let (store, _root) = store_with_root(cx);
        apply(
            cx,
            &store,
            vec![
                create(1, "View"),
                insert(1, -1),
                create(2, "View"),
                insert(2, 1),
                translucent(create(3, "View")),
                insert(3, 2),
                create(4, "View"),
                insert(4, 3),
            ],
        );
        assert_eq!(effect_count_of(cx, &store, 3), Some(1), "its own");
        assert_eq!(effect_count_of(cx, &store, 2), Some(1));
        assert_eq!(effect_count_of(cx, &store, 1), Some(1));

        apply(cx, &store, vec![remove(3, 2)]);
        assert_eq!(effect_count_of(cx, &store, 2), Some(0));
        assert_eq!(effect_count_of(cx, &store, 1), Some(0));
    }

    #[gpui::test]
    fn a_translucent_leaf_counts_only_while_it_has_children(cx: &mut TestAppContext) {
        let (store, _root) = store_with_root(cx);
        apply(
            cx,
            &store,
            vec![
                create(1, "View"),
                insert(1, -1),
                translucent(create(2, "View")),
                insert(2, 1),
            ],
        );
        assert_eq!(effect_count_of(cx, &store, 2), Some(0));
        assert_eq!(effect_count_of(cx, &store, 1), Some(0));

        apply(cx, &store, vec![create(3, "View"), insert(3, 2)]);
        assert_eq!(effect_count_of(cx, &store, 2), Some(1));
        assert_eq!(effect_count_of(cx, &store, 1), Some(1));

        apply(cx, &store, vec![remove(3, 2)]);
        assert_eq!(effect_count_of(cx, &store, 2), Some(0));
        assert_eq!(effect_count_of(cx, &store, 1), Some(0));
    }

    #[gpui::test]
    fn a_node_that_becomes_opaque_gives_its_count_back(cx: &mut TestAppContext) {
        let (store, _root) = store_with_root(cx);
        apply(
            cx,
            &store,
            vec![
                create(1, "View"),
                insert(1, -1),
                translucent(create(2, "View")),
                insert(2, 1),
                create(3, "View"),
                insert(3, 2),
            ],
        );
        assert_eq!(effect_count_of(cx, &store, 1), Some(1));

        let mut opaque = op(MountKind::Update);
        opaque.tag = 2;
        opaque.view.opacity = 1.0;
        apply(cx, &store, vec![opaque]);
        assert_eq!(effect_count_of(cx, &store, 2), Some(0));
        assert_eq!(effect_count_of(cx, &store, 1), Some(0));

        let mut faded = op(MountKind::Update);
        faded.tag = 2;
        faded.view.opacity = 0.25;
        apply(cx, &store, vec![faded]);
        assert_eq!(effect_count_of(cx, &store, 1), Some(1));
    }

    #[gpui::test]
    fn a_native_surface_is_counted_up_the_parent_chain(cx: &mut TestAppContext) {
        register_native_component("CounterNative");
        let (store, root) = store_with_root(cx);

        apply(
            cx,
            &store,
            vec![
                create(1, "View"),
                insert(1, -1),
                create(2, "View"),
                insert(2, 1),
                create(3, "View"),
                insert(3, 2),
                create(4, "Text"),
                insert(4, 2),
                create(5, "CounterNative"),
                insert(5, 3),
            ],
        );

        assert_eq!(count_of(cx, &store, 5), Some(1));
        assert_eq!(count_of(cx, &store, 4), Some(0));
        assert_eq!(count_of(cx, &store, 3), Some(1));
        assert_eq!(count_of(cx, &store, 2), Some(1));
        assert_eq!(count_of(cx, &store, 1), Some(1));
        assert_eq!(root_count(cx, &root), 1);
    }

    #[gpui::test]
    fn two_native_surfaces_under_one_ancestor_both_count(cx: &mut TestAppContext) {
        register_native_component("CounterNativeTwo");
        let (store, root) = store_with_root(cx);

        apply(
            cx,
            &store,
            vec![
                create(1, "View"),
                insert(1, -1),
                create(2, "CounterNativeTwo"),
                insert(2, 1),
                create(3, "CounterNativeTwo"),
                insert(3, 1),
            ],
        );

        assert_eq!(count_of(cx, &store, 1), Some(2));
        assert_eq!(root_count(cx, &root), 2);
    }

    #[gpui::test]
    fn the_counter_reports_a_crossing_only_at_zero(cx: &mut TestAppContext) {
        register_native_component("CrossingNative");
        let (store, root) = store_with_root(cx);
        apply(
            cx,
            &store,
            vec![
                create(1, "View"),
                create(2, "View"),
                insert(1, -1),
                insert(2, 1),
                create(3, "CrossingNative"),
                insert(3, 2),
            ],
        );
        let tree = store.read_with(cx, |store, _| store.tree.clone());
        let mut t = tree.borrow_mut();
        let node = t.nodes.get_mut(&1).unwrap();

        assert!(!node.add_native_surface_descendants(1));
        assert!(!node.sub_native_surface_descendants(1));
        assert!(node.sub_native_surface_descendants(1));
        assert!(node.add_native_surface_descendants(1));
        let _ = (&store, &root);
    }

    #[gpui::test]
    fn removing_a_native_surface_takes_it_off_every_ancestor(cx: &mut TestAppContext) {
        register_native_component("CounterNativeRemove");
        let (store, root) = store_with_root(cx);

        apply(
            cx,
            &store,
            vec![
                create(1, "View"),
                insert(1, -1),
                create(2, "View"),
                insert(2, 1),
                create(3, "CounterNativeRemove"),
                insert(3, 2),
            ],
        );
        assert_eq!(count_of(cx, &store, 1), Some(1));
        assert_eq!(root_count(cx, &root), 1);

        apply(cx, &store, vec![remove(3, 2)]);

        assert_eq!(count_of(cx, &store, 2), Some(0));
        assert_eq!(count_of(cx, &store, 1), Some(0));
        assert_eq!(root_count(cx, &root), 0);

        apply(cx, &store, vec![delete(3)]);
        assert_eq!(count_of(cx, &store, 1), Some(0));
    }

    #[gpui::test]
    fn deleting_without_a_remove_still_takes_the_surface_off(cx: &mut TestAppContext) {
        register_native_component("CounterNativeDelete");
        let (store, root) = store_with_root(cx);

        apply(
            cx,
            &store,
            vec![
                create(1, "View"),
                insert(1, -1),
                create(2, "CounterNativeDelete"),
                insert(2, 1),
            ],
        );
        assert_eq!(root_count(cx, &root), 1);

        apply(cx, &store, vec![delete(2)]);

        assert_eq!(count_of(cx, &store, 1), Some(0));
        assert_eq!(root_count(cx, &root), 0);
    }

    #[gpui::test]
    fn reparenting_a_native_surface_does_not_double_count(cx: &mut TestAppContext) {
        register_native_component("CounterNativeMove");
        let (store, root) = store_with_root(cx);

        apply(
            cx,
            &store,
            vec![
                create(1, "View"),
                insert(1, -1),
                create(2, "View"),
                insert(2, 1),
                create(3, "View"),
                insert(3, 1),
                create(4, "CounterNativeMove"),
                insert(4, 2),
            ],
        );
        assert_eq!(count_of(cx, &store, 2), Some(1));
        assert_eq!(count_of(cx, &store, 3), Some(0));
        assert_eq!(root_count(cx, &root), 1);

        apply(cx, &store, vec![remove(4, 2), insert(4, 3)]);

        assert_eq!(count_of(cx, &store, 2), Some(0));
        assert_eq!(count_of(cx, &store, 3), Some(1));
        assert_eq!(count_of(cx, &store, 1), Some(1));
        assert_eq!(root_count(cx, &root), 1);
    }

    #[gpui::test]
    fn an_event_sent_after_its_node_unmounted_is_dropped(cx: &mut TestAppContext) {
        let (store, _root) = store_with_root(cx);
        register_native_component("EventSenderProbe");
        apply(cx, &store, vec![create(1, "View"), insert(1, -1)]);

        let delivered = std::rc::Rc::new(std::cell::Cell::new(0));
        let (sender, queue) = store.read_with(cx, |store, _| {
            let context = crate::host_component::HostContext::queued(1, store.host_reports.clone());
            (context.event_sender(), store.host_reports.clone())
        });
        for _ in 0..2 {
            let delivered = delivered.clone();
            sender.send(move || delivered.set(delivered.get() + 1));
        }
        cx.update(|cx| flush_host_reports(&store, cx));
        assert_eq!(delivered.get(), 2, "the node is mounted");

        apply(cx, &store, vec![remove(1, -1), delete(1)]);
        let late = delivered.clone();
        sender.send(move || late.set(late.get() + 1));
        cx.update(|cx| flush_host_reports(&store, cx));
        assert_eq!(delivered.get(), 2, "the node is gone");
        assert!(queue.is_empty());
    }

    #[gpui::test]
    fn a_tree_with_no_native_surface_counts_nothing(cx: &mut TestAppContext) {
        let (store, root) = store_with_root(cx);

        apply(
            cx,
            &store,
            vec![
                create(1, "View"),
                insert(1, -1),
                create(2, "View"),
                insert(2, 1),
                create(3, "Text"),
                insert(3, 2),
            ],
        );

        for tag in [1, 2, 3] {
            assert_eq!(count_of(cx, &store, tag), Some(0));
        }
        assert_eq!(root_count(cx, &root), 0);
        assert!(!store.read_with(cx, |store, _| store
            .tree
            .borrow()
            .nodes
            .get(&1)
            .expect("mounted")
            .subtree_renders_native_surface()));
    }

    #[gpui::test]
    fn test_app_context_mounts_a_view_and_resolves_its_pointer_target(cx: &mut TestAppContext) {
        let overlay_host = cx.new(|_| OverlayHost::new());
        let window = cx.open_window(gpui::size(px(120.0), px(100.0)), {
            let overlay_host = overlay_host.clone();
            move |_, _| SurfaceRootView::new(1).with_overlay_host(overlay_host)
        });
        let root = window.root(cx).unwrap();
        let any_window: gpui::AnyWindowHandle = window.into();
        let host = Host::test_stub();
        let frame_hook = FrameHook::new(host.clone());
        let store = cx.new(|cx| {
            ViewStore::new(
                host,
                any_window,
                frame_hook,
                overlay_host,
                LayoutEventOwner::ShadowTree,
                cx,
            )
        });
        cx.update(|cx| cx.set_global(StoreGlobal(store.clone())));
        store.update(cx, |store, _| store.register_root(1, root));

        cx.update_entity(&store, |store, cx| {
            store.apply_batch(
                MountBatch {
                    surface_id: 1,
                    ops: vec![op(MountKind::Create), op(MountKind::Insert)],
                    ..Default::default()
                },
                cx,
            );
        });

        cx.update_window(any_window, |_, window, app| {
            let needs_clear = window.draw(app);
            needs_clear.clear(app);
            window.dispatch_event(
                gpui::PlatformInput::MouseMove(gpui::MouseMoveEvent {
                    position: gpui::point(px(20.0), px(20.0)),
                    pressed_button: None,
                    ..Default::default()
                }),
                app,
            );
        })
        .unwrap();
        let hit = cx.read_entity(&store, |store, _| store.hovered.borrow().first().copied());
        assert_eq!(hit, Some(101));
    }

    #[gpui::test]
    fn refresh_stores_a_decoration_that_changed_alone(cx: &mut TestAppContext) {
        use std::sync::atomic::{AtomicU32, Ordering};
        use std::sync::Arc;

        static COLOUR: AtomicU32 = AtomicU32::new(0);

        struct Probe;
        impl crate::extensions::ComponentRenderer for Probe {
            fn render(
                &self,
                _node: &crate::extensions::ComponentNode,
                _window: &mut gpui::Window,
                _cx: &mut gpui::App,
            ) -> Option<gpui::AnyElement> {
                None
            }

            fn decorate(
                &self,
                _node: &crate::extensions::ComponentNode,
                _tree: &crate::extensions::TreeView,
            ) -> crate::extensions::Decoration {
                crate::extensions::Decoration {
                    background: Some(COLOUR.load(Ordering::SeqCst)),
                    ..Default::default()
                }
            }
        }

        let overlay_host = cx.new(|_| OverlayHost::new());
        let window = cx.open_window(gpui::size(px(120.0), px(100.0)), {
            let overlay_host = overlay_host.clone();
            move |_, _| SurfaceRootView::new(1).with_overlay_host(overlay_host)
        });
        let root = window.root(cx).unwrap();
        let any_window: gpui::AnyWindowHandle = window.into();
        let host = Host::test_stub();
        let frame_hook = FrameHook::new(host.clone());
        let store = cx.new(|cx| {
            ViewStore::new(
                host,
                any_window,
                frame_hook,
                overlay_host,
                LayoutEventOwner::ShadowTree,
                cx,
            )
        });
        cx.update(|cx| cx.set_global(StoreGlobal(store.clone())));
        store.update(cx, |store, _| store.register_root(1, root));

        crate::extensions::register_component_renderer("DecorationProbe", Arc::new(Probe));
        let mut create = op(MountKind::Create);
        create.component = "DecorationProbe".into();
        cx.update_entity(&store, |store, cx| {
            store.apply_batch(
                MountBatch {
                    surface_id: 1,
                    ops: vec![create, op(MountKind::Insert)],
                    ..Default::default()
                },
                cx,
            );
        });

        let read = |cx: &mut TestAppContext| {
            cx.read_entity(&store, |store, _| {
                store
                    .tree
                    .borrow()
                    .nodes
                    .get(&101)
                    .and_then(|node| node.renderer_decoration)
            })
        };
        assert_eq!(read(cx).and_then(|d| d.background), Some(0));

        COLOUR.store(0xff00ff00, Ordering::SeqCst);
        cx.update_entity(&store, |store, cx| {
            store.refresh_inherited(super::APP_SURFACE_ID, cx);
        });
        assert_eq!(
            read(cx).and_then(|d| d.background),
            Some(0xff00ff00),
            "a decoration that changed alone must be stored"
        );
    }

    #[gpui::test]
    fn test_driver_frames_follow_transforms_and_visibility_clips(cx: &mut TestAppContext) {
        let overlay_host = cx.new(|_| OverlayHost::new());
        let window = cx.open_window(gpui::size(px(120.0), px(100.0)), {
            let overlay_host = overlay_host.clone();
            move |_, _| SurfaceRootView::new(1).with_overlay_host(overlay_host)
        });
        let root = window.root(cx).expect("surface root exists");
        let any_window: gpui::AnyWindowHandle = window.into();
        let host = Host::test_stub();
        let frame_hook = FrameHook::new(host.clone());
        let store = cx.new(|cx| {
            ViewStore::new(
                host,
                any_window,
                frame_hook,
                overlay_host,
                LayoutEventOwner::ShadowTree,
                cx,
            )
        });
        cx.update(|cx| cx.set_global(StoreGlobal(store.clone())));
        store.update(cx, |store, _| store.register_root(1, root));

        let mut create = op(MountKind::Create);
        create.view.has_transform = true;
        create.view.transform = [
            2.0, 0.0, 0.0, 0.0, 0.0, 0.5, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 8.0, 6.0, 0.0, 1.0,
        ];
        let mut insert = op(MountKind::Insert);
        insert.view = create.view.clone();
        cx.update_entity(&store, |store, cx| {
            store.apply_batch(
                MountBatch {
                    surface_id: 1,
                    ops: vec![create, insert],
                    ..Default::default()
                },
                cx,
            );
        });

        let transformed = cx.read_entity(&store, |store, app| {
            crate::test_driver::node_frame(store, 101, app).expect("mounted frame")
        });
        assert_eq!((transformed.x, transformed.y), (-2.0, 25.5));
        assert_eq!((transformed.w, transformed.h), (80.0, 15.0));

        let clipped = cx.read_entity(&store, |store, app| {
            crate::test_driver::node_visible_frame(
                store,
                101,
                RectF {
                    x: 0.0,
                    y: 0.0,
                    w: 40.0,
                    h: 30.0,
                },
                app,
            )
        });
        let clipped = clipped.expect("transformed frame intersects viewport");
        assert_eq!((clipped.x, clipped.y), (0.0, 25.5));
        assert_eq!((clipped.w, clipped.h), (40.0, 4.5));

        let outside = cx.read_entity(&store, |store, app| {
            crate::test_driver::node_visible_frame(
                store,
                101,
                RectF {
                    x: 100.0,
                    y: 80.0,
                    w: 20.0,
                    h: 20.0,
                },
                app,
            )
        });
        assert!(outside.is_none(), "off-window view must be invisible");

        let mut hidden = op(MountKind::Update);
        hidden.view.display_none = true;
        cx.update_entity(&store, |store, cx| {
            store.apply_batch(
                MountBatch {
                    surface_id: 1,
                    ops: vec![hidden],
                    ..Default::default()
                },
                cx,
            );
        });
        let hidden_frame = cx.read_entity(&store, |store, app| {
            crate::test_driver::node_visible_frame(
                store,
                101,
                RectF {
                    x: 0.0,
                    y: 0.0,
                    w: 120.0,
                    h: 100.0,
                },
                app,
            )
        });
        assert!(
            hidden_frame.is_none(),
            "display:none view must be invisible"
        );
    }

    #[gpui::test]
    fn opening_a_tree_view_copies_no_nodes(cx: &mut TestAppContext) {
        let overlay_host = cx.new(|_| OverlayHost::new());
        let window = cx.open_window(gpui::size(px(120.0), px(100.0)), {
            let overlay_host = overlay_host.clone();
            move |_, _| SurfaceRootView::new(1).with_overlay_host(overlay_host)
        });
        let root = window.root(cx).unwrap();
        let any_window: gpui::AnyWindowHandle = window.into();
        let host = Host::test_stub();
        let frame_hook = FrameHook::new(host.clone());
        let store = cx.new(|cx| {
            ViewStore::new(
                host,
                any_window,
                frame_hook,
                overlay_host,
                LayoutEventOwner::ShadowTree,
                cx,
            )
        });
        cx.update(|cx| cx.set_global(StoreGlobal(store.clone())));
        store.update(cx, |store, _| store.register_root(1, root));

        let mut ops = Vec::new();
        let mut parent = op(MountKind::Create);
        parent.tag = 1;
        ops.push(parent);
        let mut parent_insert = op(MountKind::Insert);
        parent_insert.tag = 1;
        ops.push(parent_insert);
        for row in 0..200i32 {
            let tag = 1000 + row;
            let mut create = op(MountKind::Create);
            create.tag = tag;
            create.component = "Text".into();
            create.parent_tag = 1;
            ops.push(create);
            let mut insert = op(MountKind::Insert);
            insert.tag = tag;
            insert.component = "Text".into();
            insert.parent_tag = 1;
            insert.index = row;
            ops.push(insert);
        }
        cx.update_entity(&store, |store, cx| {
            store.apply_batch(
                MountBatch {
                    surface_id: 1,
                    ops,
                    ..Default::default()
                },
                cx,
            );
        });

        let copied = cx.read_entity(&store, |store, app| {
            crate::node_view::reset_snapshot_count();
            let tree = store.tree_view(app);
            let children = tree.children(1).len();
            assert_eq!(children, 200);
            crate::node_view::snapshot_count()
        });
        assert_eq!(copied, 0);

        let copied = cx.read_entity(&store, |store, app| {
            let tree_ref = store.tree.borrow();
            let borrowed = tree_ref.nodes.get(&1005).expect("row is mounted");
            crate::node_view::reset_snapshot_count();
            let tree = store.tree_view_at(Some((1005, borrowed)), app);
            assert!(tree.node(1005).is_some());
            crate::node_view::snapshot_count()
        });
        assert_eq!(copied, 1);
    }

    #[gpui::test]
    fn the_snapshot_map_follows_each_operation(cx: &mut TestAppContext) {
        use crate::extensions::{ComponentNode, StoreHandle, StoreObserver, TreeView};
        use std::sync::{Arc, Mutex};

        let _exclusive = crate::extensions::exclusive_observers();

        #[derive(Default)]
        struct Seen {
            inserts: Vec<String>,
            batches: Vec<String>,
            remove: Option<String>,
            delete: Option<String>,
        }

        struct Probe(Arc<Mutex<Seen>>);

        fn describe(tree: &TreeView, tag: i32, parent: i32) -> String {
            format!(
                "parent={:?} children={:?} frame={}x{}",
                tree.children(parent),
                tree.children(tag),
                tree.node(tag).map(|n| n.frame.w).unwrap_or(-1.0),
                tree.node(tag).map(|n| n.frame.h).unwrap_or(-1.0)
            )
        }

        impl StoreObserver for Probe {
            fn on_mount(&self, _node: &ComponentNode, _h: &StoreHandle, _cx: &mut gpui::App) {}
            fn on_update(
                &self,
                _node: &ComponentNode,
                _previous: &ComponentNode,
                _h: &StoreHandle,
                _cx: &mut gpui::App,
            ) {
            }
            fn after_batch(&self, tree: &TreeView, _h: &StoreHandle, _cx: &mut gpui::App) {
                if tree.node(7202).is_none() && tree.node(7101).is_none() {
                    return;
                }
                self.0
                    .lock()
                    .unwrap()
                    .batches
                    .push(describe(tree, 7202, 7101));
            }
            fn on_remove(&self, tag: i32, _h: &StoreHandle, _cx: &mut gpui::App) {
                if tag == 7202 {
                    self.0.lock().unwrap().delete = Some("deleted".into());
                }
            }
            fn on_insert(
                &self,
                child: &ComponentNode,
                parent: i32,
                _previous_children: &[i32],
                tree: &TreeView,
                _h: &StoreHandle,
                _cx: &mut gpui::App,
            ) {
                if parent != 7101 {
                    return;
                }
                self.0
                    .lock()
                    .unwrap()
                    .inserts
                    .push(describe(tree, child.tag, parent));
            }
            fn on_remove_child(
                &self,
                child: i32,
                parent: i32,
                _retained: bool,
                tree: &TreeView,
                _h: &StoreHandle,
                _cx: &mut gpui::App,
            ) {
                if child == 7202 {
                    self.0.lock().unwrap().remove = Some(describe(tree, child, parent));
                }
            }
        }

        let seen = Arc::new(Mutex::new(Seen::default()));
        crate::extensions::register_store_observer(Arc::new(Probe(seen.clone())));

        let overlay_host = cx.new(|_| OverlayHost::new());
        let window = cx.open_window(gpui::size(px(120.0), px(100.0)), {
            let overlay_host = overlay_host.clone();
            move |_, _| SurfaceRootView::new(1).with_overlay_host(overlay_host)
        });
        let root = window.root(cx).unwrap();
        let any_window: gpui::AnyWindowHandle = window.into();
        let host = Host::test_stub();
        let frame_hook = FrameHook::new(host.clone());
        let store = cx.new(|cx| {
            ViewStore::new(
                host,
                any_window,
                frame_hook,
                overlay_host,
                LayoutEventOwner::ShadowTree,
                cx,
            )
        });
        cx.update(|cx| cx.set_global(StoreGlobal(store.clone())));
        store.update(cx, |store, _| store.register_root(1, root));

        let mut create_parent = op(MountKind::Create);
        create_parent.tag = 7101;
        let mut insert_parent = op(MountKind::Insert);
        insert_parent.tag = 7101;
        let mut create_child = op(MountKind::Create);
        create_child.tag = 7202;
        create_child.component = "Text".into();
        create_child.parent_tag = 7101;
        create_child.frame = RectF {
            x: 4.0,
            y: 6.0,
            w: 20.0,
            h: 10.0,
        };
        let mut insert_child = op(MountKind::Insert);
        insert_child.tag = 7202;
        insert_child.parent_tag = 7101;
        insert_child.component = "Text".into();
        cx.update_entity(&store, |store, cx| {
            store.apply_batch(
                MountBatch {
                    surface_id: 1,
                    ops: vec![create_parent, insert_parent, create_child, insert_child],
                    ..Default::default()
                },
                cx,
            );
        });

        let inserted = seen.lock().unwrap().inserts.clone();
        assert_eq!(
            inserted.last().map(String::as_str),
            Some("parent=[7202] children=[] frame=20x10"),
        );

        let mut move_child = op(MountKind::Update);
        move_child.tag = 7202;
        move_child.component = "Text".into();
        move_child.parent_tag = 7101;
        move_child.frame = RectF {
            x: 0.0,
            y: 0.0,
            w: 55.0,
            h: 66.0,
        };
        cx.update_entity(&store, |store, cx| {
            store.apply_batch(
                MountBatch {
                    surface_id: 1,
                    ops: vec![move_child],
                    ..Default::default()
                },
                cx,
            );
        });
        assert_eq!(
            seen.lock().unwrap().batches.last().map(String::as_str),
            Some("parent=[7202] children=[] frame=55x66"),
        );

        let mut remove_child = op(MountKind::Remove);
        remove_child.tag = 7202;
        remove_child.component = "Text".into();
        remove_child.parent_tag = 7101;
        cx.update_entity(&store, |store, cx| {
            store.apply_batch(
                MountBatch {
                    surface_id: 1,
                    ops: vec![remove_child],
                    ..Default::default()
                },
                cx,
            );
        });
        assert_eq!(
            seen.lock().unwrap().remove.as_deref(),
            Some("parent=[7202] children=[] frame=55x66"),
        );

        let mut delete_child = op(MountKind::Delete);
        delete_child.tag = 7202;
        delete_child.component = "Text".into();
        delete_child.parent_tag = -1;
        cx.update_entity(&store, |store, cx| {
            store.apply_batch(
                MountBatch {
                    surface_id: 1,
                    ops: vec![delete_child],
                    ..Default::default()
                },
                cx,
            );
        });
        assert_eq!(seen.lock().unwrap().delete.as_deref(), Some("deleted"));
        assert!(!cx.read_entity(&store, |store, _| store.snapshots.contains_key(&7202)));
        assert!(cx.read_entity(&store, |store, _| store.snapshots.contains_key(&7101)));
    }

    #[gpui::test]
    fn top_layout_dispatches_for_any_component_with_on_layout_and_skips_non_listeners(
        cx: &mut TestAppContext,
    ) {
        let (store, _root) = store_with_layout_owner(cx, LayoutEventOwner::from_loom_flag(true));
        let with_on_layout = |tag: i32, component: &'static str, on_layout: bool| {
            let mut node = create(tag, component);
            node.layout_changed = true;
            node.view.on_layout = on_layout;
            node
        };
        apply(
            cx,
            &store,
            vec![
                with_on_layout(101, "View", true),
                with_on_layout(102, "Paragraph", true),
                with_on_layout(103, "TextInput", true),
                with_on_layout(104, "Image", true),
                with_on_layout(105, "ScrollView", true),
                with_on_layout(106, "View", false),
                with_on_layout(107, "Paragraph", false),
            ],
        );

        let events = cx.read_entity(&store, |store, _| store.host.take_dispatched_events());
        let tags: Vec<i32> = events
            .iter()
            .filter(|(_, ty, _)| ty == "topLayout")
            .map(|(tag, _, _)| *tag)
            .collect();
        assert_eq!(tags, vec![101, 102, 103, 104, 105]);
        assert_eq!(
            events[1].2,
            serde_json::json!({
                "layout": {
                    "x": 10.0,
                    "y": 12.0,
                    "width": 40.0,
                    "height": 30.0
                }
            })
        );
    }

    #[gpui::test]
    fn top_layout_tracks_on_layout_across_layout_only_updates_and_inserts(cx: &mut TestAppContext) {
        let (store, _root) = store_with_layout_owner(cx, LayoutEventOwner::from_loom_flag(true));

        let mut p_create = create(201, "Paragraph");
        p_create.layout_changed = true;
        p_create.view.on_layout = true;
        p_create.frame = RectF {
            x: 0.0,
            y: 0.0,
            w: 50.0,
            h: 20.0,
        };
        apply(cx, &store, vec![p_create]);
        assert_eq!(
            cx.read_entity(&store, |store, _| store.host.take_dispatched_events())
                .len(),
            1
        );

        let mut p_layout_only = op(MountKind::Update);
        p_layout_only.tag = 201;
        p_layout_only.component = "Paragraph".into();
        p_layout_only.props_changed = false;
        p_layout_only.layout_changed = true;
        p_layout_only.frame = RectF {
            x: 1.0,
            y: 2.0,
            w: 80.0,
            h: 25.0,
        };
        apply(cx, &store, vec![p_layout_only]);
        let events = cx.read_entity(&store, |store, _| store.host.take_dispatched_events());
        assert_eq!(events.len(), 1);
        assert_eq!(
            events[0].2,
            serde_json::json!({
                "layout": {
                    "x": 1.0,
                    "y": 2.0,
                    "width": 80.0,
                    "height": 25.0
                }
            })
        );

        let mut p_remove_prop = op(MountKind::Update);
        p_remove_prop.tag = 201;
        p_remove_prop.component = "Paragraph".into();
        p_remove_prop.props_changed = true;
        p_remove_prop.view.on_layout = false;
        p_remove_prop.layout_changed = true;
        p_remove_prop.frame = RectF {
            x: 1.0,
            y: 2.0,
            w: 90.0,
            h: 25.0,
        };
        apply(cx, &store, vec![p_remove_prop]);
        assert!(cx
            .read_entity(&store, |store, _| store.host.take_dispatched_events())
            .is_empty());

        let mut v_create = create(202, "Paragraph");
        v_create.layout_changed = false;
        v_create.view.on_layout = true;
        let mut v_insert = insert(202, -1);
        v_insert.component = "Paragraph".into();
        v_insert.props_changed = false;
        v_insert.layout_changed = true;
        v_insert.frame = RectF {
            x: 3.0,
            y: 4.0,
            w: 60.0,
            h: 18.0,
        };
        apply(cx, &store, vec![v_create, v_insert]);
        let insert_events = cx.read_entity(&store, |store, _| store.host.take_dispatched_events());
        assert_eq!(insert_events.len(), 1);
        assert_eq!(insert_events[0].0, 202);
    }

    #[gpui::test]
    fn top_layout_does_not_dispatch_when_shadow_tree_owns_layout_events(cx: &mut TestAppContext) {
        let (store, _root) = store_with_layout_owner(cx, LayoutEventOwner::from_loom_flag(false));

        let with_on_layout = |tag: i32, component: &'static str| {
            let mut node = create(tag, component);
            node.layout_changed = true;
            node.view.on_layout = true;
            node
        };
        let mut insert_view = insert(306, -1);
        insert_view.component = "View".into();
        insert_view.props_changed = false;
        insert_view.layout_changed = true;

        let mut c306 = create(306, "View");
        c306.layout_changed = false;
        c306.view.on_layout = true;

        apply(
            cx,
            &store,
            vec![
                with_on_layout(301, "View"),
                with_on_layout(302, "Paragraph"),
                with_on_layout(303, "TextInput"),
                with_on_layout(304, "Image"),
                with_on_layout(305, "ScrollView"),
                c306,
                insert_view,
            ],
        );

        let mut update = op(MountKind::Update);
        update.tag = 301;
        update.component = "View".into();
        update.props_changed = false;
        update.layout_changed = true;
        apply(cx, &store, vec![update]);

        assert!(cx
            .read_entity(&store, |store, _| store.host.take_dispatched_events())
            .is_empty());
    }

    fn focusable(mut node: MountOp) -> MountOp {
        node.view.focusable = true;
        node.view.accessibility_responds_to_interaction = true;
        node
    }

    fn focused_inner(cx: &mut TestAppContext) -> (gpui::Entity<ViewStore>, gpui::AnyWindowHandle) {
        let (store, _root) = store_with_root(cx);
        let window = cx.read_entity(&store, |store, _| store.window);
        activate(cx, window);
        apply(
            cx,
            &store,
            vec![
                focusable_button(create(1, "View")),
                insert(1, -1),
                focusable_button(create(2, "View")),
                insert(2, 1),
            ],
        );
        draw(cx, window);
        focus_node(cx, &store, window, 2);
        (store, window)
    }

    fn press_key(cx: &mut TestAppContext, window: gpui::AnyWindowHandle, key: &'static str) {
        cx.update_window(window, |_, window, app| {
            window.dispatch_keystroke(gpui::Keystroke::parse(key).unwrap(), app);
        })
        .unwrap();
    }

    fn key_down_targets(cx: &mut TestAppContext, store: &gpui::Entity<ViewStore>) -> Vec<i32> {
        cx.read_entity(store, |store, _| store.host.take_dispatched_events())
            .into_iter()
            .filter(|(_, ty, _)| ty == "topKeyDown")
            .map(|(tag, _, _)| tag)
            .collect()
    }

    fn insert_at(tag: i32, parent: i32, index: i32) -> MountOp {
        let mut insert = insert(tag, parent);
        insert.index = index;
        insert
    }

    fn move_mouse(cx: &mut TestAppContext, window: gpui::AnyWindowHandle) {
        cx.update_window(window, |_, window, app| {
            window.dispatch_event(
                gpui::PlatformInput::MouseMove(gpui::MouseMoveEvent {
                    position: gpui::point(px(5.0), px(5.0)),
                    pressed_button: None,
                    modifiers: gpui::Modifiers::default(),
                }),
                app,
            );
        })
        .unwrap();
    }

    fn focus_ring_shown(
        cx: &mut TestAppContext,
        store: &gpui::Entity<ViewStore>,
        window: gpui::AnyWindowHandle,
        tag: i32,
    ) -> bool {
        let tree = cx.read_entity(store, |store, _| store.tree.clone());
        cx.update_window(window, |_, window, _| {
            let tree = tree.borrow();
            let node = &tree.nodes[&tag];
            let resolved = node.resolved_state();
            node.shows_focus_ring(
                window,
                node.view.outline_color,
                node.view.outline_width,
                resolved.as_ref(),
            )
        })
        .unwrap()
    }

    fn focus_events(cx: &mut TestAppContext, store: &gpui::Entity<ViewStore>) -> Vec<(i32, bool)> {
        cx.read_entity(store, |store, _| store.host.take_dispatched_events())
            .into_iter()
            .filter(|(_, ty, _)| ty == "focus")
            .map(|(tag, _, payload)| (tag, payload["focusVisible"] == true))
            .collect()
    }

    fn tab_order(
        cx: &mut TestAppContext,
        store: &gpui::Entity<ViewStore>,
        window: gpui::AnyWindowHandle,
        backwards: bool,
        stops: usize,
    ) -> Vec<i32> {
        cx.update_window(window, |_, window, app| window.blur(app))
            .unwrap();
        draw(cx, window);
        let mut visited = Vec::new();
        for step in 0..stops {
            if step == 0 {
                cx.update_window(window, |_, window, app| {
                    if backwards {
                        window.focus_prev(app);
                    } else {
                        window.focus_next(app);
                    }
                })
                .unwrap();
            } else {
                press_key(cx, window, if backwards { "shift-tab" } else { "tab" });
            }
            draw(cx, window);
            visited.extend(focused_tag(cx, store, window));
        }
        visited
    }

    #[gpui::test]
    fn a_control_focused_by_the_mouse_shows_no_ring_after_a_key_press(cx: &mut TestAppContext) {
        let (store, _root) = store_with_root(cx);
        let window = cx.read_entity(&store, |store, _| store.window);
        activate(cx, window);
        apply(
            cx,
            &store,
            vec![focusable_button(create(1, "View")), insert(1, -1)],
        );
        draw(cx, window);

        move_mouse(cx, window);
        focus_node(cx, &store, window, 1);
        press_key(cx, window, "escape");
        draw(cx, window);

        assert!(!focus_ring_shown(cx, &store, window, 1));
        assert_eq!(focus_events(cx, &store), vec![(1, false)]);
    }

    #[gpui::test]
    fn a_control_focused_with_tab_shows_the_ring(cx: &mut TestAppContext) {
        let (store, window) = focused_inner(cx);
        let _ = focus_events(cx, &store);

        press_key(cx, window, "shift-tab");
        draw(cx, window);

        assert_eq!(focused_tag(cx, &store, window), Some(1));
        assert!(focus_ring_shown(cx, &store, window, 1));
        assert!(!focus_ring_shown(cx, &store, window, 2));
        assert_eq!(focus_events(cx, &store), vec![(1, true)]);
    }

    #[gpui::test]
    fn moving_the_mouse_does_not_take_the_ring_off_a_tabbed_control(cx: &mut TestAppContext) {
        let (store, window) = focused_inner(cx);

        press_key(cx, window, "shift-tab");
        move_mouse(cx, window);
        draw(cx, window);

        assert!(focus_ring_shown(cx, &store, window, 1));
    }

    #[gpui::test]
    fn a_view_that_states_an_outline_width_of_zero_gets_no_ring(cx: &mut TestAppContext) {
        let (store, _root) = store_with_root(cx);
        let window = cx.read_entity(&store, |store, _| store.window);
        activate(cx, window);
        let mut owns_outline = focusable_button(create(1, "View"));
        owns_outline.view.outline_set = true;
        apply(
            cx,
            &store,
            vec![
                owns_outline,
                insert(1, -1),
                focusable_button(create(2, "View")),
                insert(2, -1),
            ],
        );
        draw(cx, window);

        focus_node(cx, &store, window, 2);
        press_key(cx, window, "shift-tab");
        draw(cx, window);
        assert_eq!(focused_tag(cx, &store, window), Some(1));
        assert!(!focus_ring_shown(cx, &store, window, 1));

        press_key(cx, window, "tab");
        draw(cx, window);
        assert_eq!(focused_tag(cx, &store, window), Some(2));
        assert!(focus_ring_shown(cx, &store, window, 2));
    }

    fn focusable_button(mut node: MountOp) -> MountOp {
        node = focusable(node);
        node.view.accessibility_role = "button".into();
        node
    }

    struct DummyInteractive;
    impl crate::extensions::InteractiveComponent for DummyInteractive {}

    #[gpui::test]
    fn coherent_focus_modified_tab_does_not_move_focus_or_enable_focus_visible(
        cx: &mut TestAppContext,
    ) {
        let (store, _root) = store_with_root(cx);
        let window = cx.read_entity(&store, |store, _| store.window);
        activate(cx, window);
        apply(
            cx,
            &store,
            vec![
                focusable_button(create(1, "View")),
                insert(1, -1),
                focusable_button(create(2, "View")),
                insert_at(2, -1, 1),
            ],
        );
        draw(cx, window);
        focus_node(cx, &store, window, 1);
        let _ = focus_events(cx, &store);

        for chord in ["ctrl-tab", "cmd-tab", "alt-tab", "ctrl-shift-tab"] {
            press_key(cx, window, chord);
            draw(cx, window);
            assert_eq!(
                focused_tag(cx, &store, window),
                Some(1),
                "{chord} must not move focus"
            );
            assert!(
                !focus_ring_shown(cx, &store, window, 1),
                "{chord} must not show focus ring"
            );
        }
        assert!(focus_events(cx, &store).is_empty());
    }

    #[gpui::test]
    fn coherent_focus_modified_arrow_does_not_move_semantic_tab_focus(cx: &mut TestAppContext) {
        let (store, _root) = store_with_root(cx);
        let window = cx.read_entity(&store, |store, _| store.window);
        activate(cx, window);
        let tab = |tag: i32| {
            let mut node = focusable(create(tag, "View"));
            node.view.accessibility_role = "tab".into();
            node
        };
        apply(
            cx,
            &store,
            vec![
                create(10, "View"),
                insert(10, -1),
                tab(1),
                insert_at(1, 10, 0),
                tab(2),
                insert_at(2, 10, 1),
            ],
        );
        draw(cx, window);
        focus_node(cx, &store, window, 1);

        for chord in ["cmd-right", "ctrl-right", "alt-right"] {
            press_key(cx, window, chord);
            cx.update_window(window, |_, window, app| {
                window.simulate_next_frame(app);
            })
            .unwrap();
            draw(cx, window);
            assert_eq!(
                focused_tag(cx, &store, window),
                Some(1),
                "{chord} must not move semantic tab focus"
            );
        }
    }

    #[gpui::test]
    fn coherent_focus_shortcut_chord_then_programmatic_focus_has_no_ring(cx: &mut TestAppContext) {
        let (store, _root) = store_with_root(cx);
        let window = cx.read_entity(&store, |store, _| store.window);
        activate(cx, window);
        apply(
            cx,
            &store,
            vec![
                focusable_button(create(1, "View")),
                insert(1, -1),
                focusable_button(create(2, "View")),
                insert_at(2, -1, 1),
            ],
        );
        draw(cx, window);
        focus_node(cx, &store, window, 1);
        let _ = focus_events(cx, &store);

        press_key(cx, window, "cmd-j");
        focus_node(cx, &store, window, 2);
        draw(cx, window);

        assert_eq!(focused_tag(cx, &store, window), Some(2));
        assert!(!focus_ring_shown(cx, &store, window, 2));
        assert_eq!(focus_events(cx, &store), vec![(2, false)]);
    }

    #[gpui::test]
    fn coherent_focus_interactive_component_gets_no_default_focus_ring(cx: &mut TestAppContext) {
        let (store, _root) = store_with_root(cx);
        let window = cx.read_entity(&store, |store, _| store.window);
        activate(cx, window);
        apply(
            cx,
            &store,
            vec![
                focusable_button(create(1, "View")),
                insert(1, -1),
                focusable(create(2, "View")),
                insert_at(2, -1, 1),
            ],
        );
        cx.read_entity(&store, |store, _| {
            let mut tree = store.tree.borrow_mut();
            tree.nodes
                .get_mut(&2)
                .unwrap()
                .set_interactive(std::rc::Rc::new(DummyInteractive));
        });
        draw(cx, window);
        focus_node(cx, &store, window, 1);

        press_key(cx, window, "tab");
        draw(cx, window);

        assert_eq!(focused_tag(cx, &store, window), Some(2));
        assert!(!focus_ring_shown(cx, &store, window, 2));
    }

    #[gpui::test]
    fn coherent_focus_non_control_container_gets_no_default_focus_ring(cx: &mut TestAppContext) {
        let (store, _root) = store_with_root(cx);
        let window = cx.read_entity(&store, |store, _| store.window);
        activate(cx, window);
        let mut dialog = focusable(create(3, "View"));
        dialog.view.accessibility_role = "dialog".into();
        apply(
            cx,
            &store,
            vec![
                focusable_button(create(1, "View")),
                insert(1, -1),
                focusable(create(2, "View")),
                insert_at(2, -1, 1),
                dialog,
                insert_at(3, -1, 2),
            ],
        );
        draw(cx, window);
        focus_node(cx, &store, window, 1);

        press_key(cx, window, "tab");
        draw(cx, window);
        assert_eq!(focused_tag(cx, &store, window), Some(2));
        assert!(
            !focus_ring_shown(cx, &store, window, 2),
            "plain focusable View without a control role must not paint a default focus ring"
        );

        press_key(cx, window, "tab");
        draw(cx, window);
        assert_eq!(focused_tag(cx, &store, window), Some(3));
        assert!(
            !focus_ring_shown(cx, &store, window, 3),
            "dialog container must not paint a default focus ring"
        );
    }

    #[gpui::test]
    fn coherent_focus_modal_escape_and_unmount_preserve_focus_visible_false(
        cx: &mut TestAppContext,
    ) {
        let (store, _root) = store_with_root(cx);
        let window = cx.read_entity(&store, |store, _| store.window);
        activate(cx, window);
        apply(
            cx,
            &store,
            vec![
                focusable_button(create(1, "View")),
                insert(1, -1),
                focusable_button(create(2, "View")),
                insert(2, 1),
            ],
        );
        draw(cx, window);

        // Click/non-keyboard focus on button 1 (focus_visible == false).
        focus_node(cx, &store, window, 1);
        assert!(!focus_ring_shown(cx, &store, window, 1));

        // Open a modal while pressing a shortcut (not keyboard Tab nav).
        press_key(cx, window, "cmd-k");
        let mut modal = create(10, "View");
        modal.view.accessibility_modal = true;
        apply(
            cx,
            &store,
            vec![
                modal,
                insert_at(10, -1, 1),
                focusable_button(create(11, "View")),
                insert(11, 10),
            ],
        );
        draw(cx, window);
        cx.update_window(window, |_, window, app| {
            crate::accessibility::sync_modal_focus(window, app);
        })
        .unwrap();
        draw(cx, window);
        assert_eq!(focused_tag(cx, &store, window), Some(11));
        assert!(
            !focus_ring_shown(cx, &store, window, 11),
            "modal opened via shortcut must not auto-focus with a focus ring"
        );

        // Close modal after pressing Escape: button 1 must restore with focus_visible == false.
        press_key(cx, window, "escape");
        apply(cx, &store, vec![remove(10, -1), delete(11), delete(10)]);
        draw(cx, window);
        cx.update_window(window, |_, window, app| {
            crate::accessibility::sync_modal_focus(window, app);
        })
        .unwrap();
        draw(cx, window);
        assert_eq!(focused_tag(cx, &store, window), Some(1));
        assert!(
            !focus_ring_shown(cx, &store, window, 1),
            "closing modal via Escape must preserve prior focus_visible == false"
        );

        // Focus child 2 non-keyboard, press a key, then unmount child 2:
        // focus_restore moves focus to ancestor 1 with focus_visible == false.
        focus_node(cx, &store, window, 2);
        press_key(cx, window, "escape");
        apply(cx, &store, vec![remove(2, 1), delete(2)]);
        draw(cx, window);
        draw(cx, window);
        assert_eq!(focused_tag(cx, &store, window), Some(1));
        assert!(
            !focus_ring_shown(cx, &store, window, 1),
            "unmount focus restore must preserve prior focus_visible == false"
        );
    }

    #[cfg(not(target_os = "windows"))]
    #[gpui::test]
    fn coherent_focus_ring_honors_outline_offset_paints_on_top_and_escapes_non_scroll_clip(
        cx: &mut TestAppContext,
    ) {
        cx.enable_rendering(gpui_platform::cpu_test_rendering());
        let (store, _root) = store_with_root(cx);
        let window = cx.read_entity(&store, |store, _| store.window);
        activate(cx, window);
        cx.update_window(window, |_, window, _| {
            window.resize(gpui::size(px(220.0), px(120.0)));
        })
        .unwrap();

        let mut bg = create(1, "View");
        bg.frame = rn_gpui_sys::ffi::RectF {
            x: 0.0,
            y: 0.0,
            w: 220.0,
            h: 120.0,
        };
        bg.view.background_color = 0xffffffff;

        // Non-scroll overflow:hidden wrapper matching the button's exact height.
        let mut toolbar = create(2, "View");
        toolbar.frame = rn_gpui_sys::ffi::RectF {
            x: 20.0,
            y: 20.0,
            w: 180.0,
            h: 40.0,
        };
        toolbar.view.overflow_hidden = true;

        // Button 3 (outset ring, inside overflow:hidden toolbar, followed by sibling 4).
        let mut btn_outset = focusable_button(create(3, "View"));
        btn_outset.frame = rn_gpui_sys::ffi::RectF {
            x: 10.0,
            y: 0.0,
            w: 60.0,
            h: 40.0,
        };
        btn_outset.view.background_color = 0xffdddddd;

        // Later sibling 4 immediately touching button 3's right edge (x = 70..130).
        let mut sibling = create(4, "View");
        sibling.frame = rn_gpui_sys::ffi::RectF {
            x: 70.0,
            y: 0.0,
            w: 60.0,
            h: 40.0,
        };
        sibling.view.background_color = 0xff222222;

        // Button 5 with outlineOffset: -2 (inset inside button bounds).
        let mut btn_inset = focusable_button(create(5, "View"));
        btn_inset.frame = rn_gpui_sys::ffi::RectF {
            x: 10.0,
            y: 70.0,
            w: 60.0,
            h: 30.0,
        };
        btn_inset.view.background_color = 0xffdddddd;
        btn_inset.view.outline_offset = -2.0;

        apply(
            cx,
            &store,
            vec![
                bg,
                insert(1, -1),
                toolbar,
                insert(2, 1),
                btn_outset,
                insert_at(3, 2, 0),
                sibling,
                insert_at(4, 2, 1),
                btn_inset,
                insert_at(5, 1, 1),
            ],
        );
        draw(cx, window);

        // Focus button 5 first, then Shift+Tab to button 3 so button 3 has focus_visible.
        focus_node(cx, &store, window, 5);
        press_key(cx, window, "shift-tab");
        draw(cx, window);
        assert_eq!(focused_tag(cx, &store, window), Some(3));

        let img = cx
            .update_window(window, |_, window, cx| {
                window.draw(cx).clear(cx);
                window.render_to_image()
            })
            .unwrap()
            .expect("render_to_image");
        let scale = img.width() as f32 / 220.0;
        let is_blue = |x: f32, y: f32| {
            let p = img.get_pixel((x * scale).round() as u32, (y * scale).round() as u32);
            p[0] < 140 && p[1] > 140 && p[2] > 220
        };
        // Top edge of button 3 is at window y = 20, so outset ring is at y = 19 (outside toolbar's overflow:hidden!).
        assert!(
            is_blue(60.0, 19.0),
            "default focus ring must not be clipped by non-scroll overflow:hidden toolbar"
        );
        // Right edge of button 3 is at window x = 90; sibling 4 occupies x = 90..150.
        // Outset ring at x = 91 must paint ON TOP of sibling 4.
        assert!(
            is_blue(91.0, 40.0),
            "default focus ring must paint on top of later siblings"
        );

        // Tab to button 5 (frame x = 10..70, y = 70..100, outlineOffset = -2).
        press_key(cx, window, "tab");
        draw(cx, window);
        assert_eq!(focused_tag(cx, &store, window), Some(5));

        let img2 = cx
            .update_window(window, |_, window, cx| {
                window.draw(cx).clear(cx);
                window.render_to_image()
            })
            .unwrap()
            .expect("render_to_image");
        let is_blue2 = |x: f32, y: f32| {
            let p = img2.get_pixel((x * scale).round() as u32, (y * scale).round() as u32);
            p[0] < 140 && p[1] > 140 && p[2] > 220
        };
        // Inset ring sits inside y = 70..72, NOT outside at y = 69.
        assert!(
            is_blue2(40.0, 71.0),
            "outlineOffset: -2 must inset default focus ring inside control"
        );
        assert!(
            !is_blue2(40.0, 69.0),
            "outlineOffset: -2 must not paint outset ring outside control"
        );
    }

    #[gpui::test]
    fn coherent_focus_suppressed_tab_and_shift_tab_dispatch_to_js_without_moving_focus(
        cx: &mut TestAppContext,
    ) {
        let (store, _root) = store_with_root(cx);
        let window = cx.read_entity(&store, |store, _| store.window);
        activate(cx, window);
        apply(
            cx,
            &store,
            vec![
                focusable_button(create(1, "View")),
                insert(1, -1),
                focusable_button(create(2, "View")),
                insert_at(2, -1, 1),
            ],
        );
        draw(cx, window);
        focus_node(cx, &store, window, 1);

        // Suppress plain Tab only: Tab dispatches topKeyDown to JS without moving focus.
        cx.update_window(window, |_, window, app| {
            crate::focus_modality::add_key_suppression(
                window.window_handle().window_id(),
                1,
                crate::focus_modality::KeySuppression {
                    tab: true,
                    ..Default::default()
                },
                app,
            );
        })
        .unwrap();
        let _ = key_events(cx, &store);
        press_key(cx, window, "tab");
        draw(cx, window);

        assert_eq!(focused_tag(cx, &store, window), Some(1));
        assert!(!focus_ring_shown(cx, &store, window, 1));
        assert!(key_events(cx, &store)
            .iter()
            .any(|(tag, ty, key, _)| *tag == 1 && ty == "topKeyDown" && key == "Tab"));

        // Shift+Tab is not suppressed: it still moves focus and shows the ring.
        press_key(cx, window, "shift-tab");
        draw(cx, window);
        assert_eq!(focused_tag(cx, &store, window), Some(2));
        assert!(focus_ring_shown(cx, &store, window, 2));

        // Now suppress Shift+Tab only: Shift+Tab dispatches to JS without moving focus
        // and clears keyboard navigation so a subsequent programmatic focus has no ring.
        cx.update_window(window, |_, window, app| {
            let wid = window.window_handle().window_id();
            crate::focus_modality::remove_key_suppression(wid, 1, app);
            crate::focus_modality::add_key_suppression(
                wid,
                2,
                crate::focus_modality::KeySuppression {
                    shift_tab: true,
                    ..Default::default()
                },
                app,
            );
        })
        .unwrap();
        let _ = key_events(cx, &store);
        press_key(cx, window, "shift-tab");
        draw(cx, window);

        assert_eq!(focused_tag(cx, &store, window), Some(2));
        assert!(key_events(cx, &store)
            .iter()
            .any(|(tag, ty, key, _)| *tag == 2 && ty == "topKeyDown" && key == "Tab"));
        focus_node(cx, &store, window, 1);
        assert!(!focus_ring_shown(cx, &store, window, 1));

        // Plain Tab is unsuppressed again: moves focus to 2 and shows the ring.
        press_key(cx, window, "tab");
        draw(cx, window);
        assert_eq!(focused_tag(cx, &store, window), Some(2));
        assert!(focus_ring_shown(cx, &store, window, 2));
    }

    #[gpui::test]
    fn coherent_focus_text_input_typing_clears_keyboard_navigation_modality(
        cx: &mut TestAppContext,
    ) {
        let (store, _root) = store_with_root(cx);
        let window = cx.read_entity(&store, |store, _| store.window);
        activate(cx, window);
        let mut input = create(2, "TextInput");
        input.view.accessibility_responds_to_interaction = true;
        input.extension_props_json = r#"{"editable":true}"#.into();
        apply(
            cx,
            &store,
            vec![
                focusable_button(create(1, "View")),
                insert(1, -1),
                input,
                insert_at(2, -1, 1),
                focusable_button(create(3, "View")),
                insert_at(3, -1, 2),
            ],
        );
        draw(cx, window);
        focus_node(cx, &store, window, 1);

        // Tab into TextInput: keyboard navigation is active.
        press_key(cx, window, "tab");
        draw(cx, window);
        assert_eq!(focused_tag(cx, &store, window), Some(2));
        assert!(cx
            .update_window(window, |_, window, app| {
                crate::focus_modality::is_keyboard_navigation(window, app)
            })
            .unwrap());

        // Typing a character clears keyboard navigation so programmatic focus gets no ring.
        press_key(cx, window, "a");
        draw(cx, window);
        focus_node(cx, &store, window, 3);
        assert_eq!(focused_tag(cx, &store, window), Some(3));
        assert!(!focus_ring_shown(cx, &store, window, 3));
    }

    #[gpui::test]
    fn coherent_focus_modal_opened_via_tab_enter_and_restored_preserves_true(
        cx: &mut TestAppContext,
    ) {
        let (store, _root) = store_with_root(cx);
        let window = cx.read_entity(&store, |store, _| store.window);
        activate(cx, window);
        apply(
            cx,
            &store,
            vec![
                focusable_button(create(1, "View")),
                insert(1, -1),
                focusable_button(create(2, "View")),
                insert_at(2, -1, 1),
            ],
        );
        draw(cx, window);
        focus_node(cx, &store, window, 1);

        // Tab to button 2 (focus_visible == true), then press Enter to open modal.
        press_key(cx, window, "tab");
        draw(cx, window);
        assert_eq!(focused_tag(cx, &store, window), Some(2));
        assert!(focus_ring_shown(cx, &store, window, 2));

        press_key(cx, window, "enter");
        let mut modal = create(10, "View");
        modal.view.accessibility_modal = true;
        apply(
            cx,
            &store,
            vec![
                modal,
                insert_at(10, -1, 2),
                focusable_button(create(11, "View")),
                insert(11, 10),
            ],
        );
        draw(cx, window);
        cx.update_window(window, |_, window, app| {
            crate::accessibility::sync_modal_focus(window, app);
        })
        .unwrap();
        draw(cx, window);
        assert_eq!(focused_tag(cx, &store, window), Some(11));
        assert!(
            focus_ring_shown(cx, &store, window, 11),
            "modal opened via Tab + Enter must keep focus ring active"
        );

        // Close modal with Escape: button 2 had focus_visible == true before modal,
        // so restoring focus preserves focus_visible == true.
        press_key(cx, window, "escape");
        apply(cx, &store, vec![remove(10, -1), delete(11), delete(10)]);
        draw(cx, window);
        cx.update_window(window, |_, window, app| {
            crate::accessibility::sync_modal_focus(window, app);
        })
        .unwrap();
        draw(cx, window);
        assert_eq!(focused_tag(cx, &store, window), Some(2));
        assert!(
            focus_ring_shown(cx, &store, window, 2),
            "closing modal must restore button 2's prior focus_visible == true"
        );
    }

    #[cfg(not(target_os = "windows"))]
    #[gpui::test]
    fn coherent_focus_ring_uses_custom_color_and_clips_to_enclosing_scroll_view(
        cx: &mut TestAppContext,
    ) {
        crate::builtins::scrollview::register();
        cx.enable_rendering(gpui_platform::cpu_test_rendering());
        let (store, _root) = store_with_root(cx);
        let window = cx.read_entity(&store, |store, _| store.window);
        activate(cx, window);
        cx.update_window(window, |_, window, _| {
            window.resize(gpui::size(px(220.0), px(160.0)));
        })
        .unwrap();

        let mut bg = create(1, "View");
        bg.frame = rn_gpui_sys::ffi::RectF {
            x: 0.0,
            y: 0.0,
            w: 220.0,
            h: 160.0,
        };
        bg.view.background_color = 0xffffffff;

        // Enabled ScrollView viewport at y = 30..100 (height = 70).
        let mut scroller = create(2, "ScrollView");
        scroller.frame = rn_gpui_sys::ffi::RectF {
            x: 20.0,
            y: 30.0,
            w: 160.0,
            h: 70.0,
        };
        scroller.view.overflow_hidden = true;
        scroller.extension_props_json =
            r#"{"contentWidth":160,"contentHeight":200,"enabled":true,"indicator":false}"#.into();

        // Button 3 sits at y = 0 inside ScrollView content (top edge aligned with ScrollView top y = 30).
        let mut btn = focusable_button(create(3, "View"));
        btn.frame = rn_gpui_sys::ffi::RectF {
            x: 20.0,
            y: 0.0,
            w: 80.0,
            h: 36.0,
        };
        btn.view.background_color = 0xffdddddd;

        let mut other = focusable_button(create(4, "View"));
        other.frame = rn_gpui_sys::ffi::RectF {
            x: 20.0,
            y: 115.0,
            w: 60.0,
            h: 24.0,
        };
        other.view.background_color = 0xffdddddd;

        apply(
            cx,
            &store,
            vec![
                bg,
                insert(1, -1),
                scroller,
                insert(2, 1),
                btn,
                insert(3, 2),
                other,
                insert_at(4, 1, 1),
            ],
        );
        draw(cx, window);

        // Configure custom green focus ring color (#20744a) for this window.
        cx.update_window(window, |_, window, app| {
            crate::focus_modality::set_focus_ring_color(
                window.window_handle().window_id(),
                Some(0xff20744a),
                app,
            );
        })
        .unwrap();

        focus_node(cx, &store, window, 4);
        press_key(cx, window, "shift-tab");
        draw(cx, window);
        assert_eq!(focused_tag(cx, &store, window), Some(3));

        let img = cx
            .update_window(window, |_, window, cx| {
                window.draw(cx).clear(cx);
                window.render_to_image()
            })
            .unwrap()
            .expect("render_to_image");
        let scale = img.width() as f32 / 220.0;
        let is_green = |x: f32, y: f32| {
            let p = img.get_pixel((x * scale).round() as u32, (y * scale).round() as u32);
            (p[0] as i32 - 0x20).abs() <= 8
                && (p[1] as i32 - 0x74).abs() <= 8
                && (p[2] as i32 - 0x4a).abs() <= 8
        };
        // Bottom outset edge of button 3 is at window y = 30 + 36 + 1 = 67 (inside ScrollView y=30..100): green!
        assert!(
            is_green(80.0, 67.0),
            "configured setFocusRingColor (#20744a) must paint inside the ScrollView viewport"
        );
        // Top outset edge of button 3 is at window y = 29 (ABOVE ScrollView top y = 30): must stay clipped!
        assert!(
            !is_green(80.0, 29.0),
            "default focus ring must stay clipped to enclosing ScrollView viewport"
        );

        // Reset focus ring color back to default blue (None -> 0xff60a5fa).
        cx.update_window(window, |_, window, app| {
            crate::focus_modality::set_focus_ring_color(
                window.window_handle().window_id(),
                None,
                app,
            );
        })
        .unwrap();
        let tree = cx.read_entity(&store, |store, _| store.tree.clone());
        cx.update(|app| crate::node_tree::notify_tag(&tree, 3, app));
        let img_default = cx
            .update_window(window, |_, window, cx| {
                window.draw(cx).clear(cx);
                window.render_to_image()
            })
            .unwrap()
            .expect("render_to_image");
        let p = img_default.get_pixel((80.0 * scale).round() as u32, (67.0 * scale).round() as u32);
        assert!(
            p[0] < 140 && p[1] > 140 && p[2] > 220,
            "resetting focus ring color to None must restore default blue (got {:?})",
            p
        );
    }

    #[cfg(not(target_os = "windows"))]
    #[gpui::test]
    fn coherent_focus_ring_aligns_inside_scrolled_container_and_css_transform(
        cx: &mut TestAppContext,
    ) {
        crate::builtins::scrollview::register();
        cx.enable_rendering(gpui_platform::cpu_test_rendering());
        let (store, _root) = store_with_root(cx);
        let window = cx.read_entity(&store, |store, _| store.window);
        activate(cx, window);
        cx.update_window(window, |_, window, _| {
            window.resize(gpui::size(px(240.0), px(160.0)));
        })
        .unwrap();

        let mut bg = create(1, "View");
        bg.frame = rn_gpui_sys::ffi::RectF {
            x: 0.0,
            y: 0.0,
            w: 240.0,
            h: 160.0,
        };
        bg.view.background_color = 0xffffffff;

        // Enabled ScrollView at y = 20..120 (height = 100), scrolled down by 20px.
        let mut scroller = create(2, "ScrollView");
        scroller.frame = rn_gpui_sys::ffi::RectF {
            x: 10.0,
            y: 20.0,
            w: 200.0,
            h: 100.0,
        };
        scroller.view.overflow_hidden = true;
        scroller.extension_props_json = r#"{"contentWidth":200,"contentHeight":300,"enabled":true,"indicator":false,"offsetY":20}"#.into();

        // Button 3 at content (20, 50) size (60, 30), plus CSS translate(10, 5):
        // Screen position = ScrollView(10, 20) - scroll(0, 20) + frame(20, 50) + translate(10, 5)
        //                 = (40, 55) .. (100, 85).
        let mut btn = focusable_button(create(3, "View"));
        btn.frame = rn_gpui_sys::ffi::RectF {
            x: 20.0,
            y: 50.0,
            w: 60.0,
            h: 30.0,
        };
        btn.view.background_color = 0xffdddddd;
        btn.view.has_transform = true;
        let mut mat = [0.0f32; 16];
        mat[0] = 1.0;
        mat[5] = 1.0;
        mat[10] = 1.0;
        mat[15] = 1.0;
        mat[12] = 10.0;
        mat[13] = 5.0;
        btn.view.transform = mat;

        let mut other = focusable_button(create(4, "View"));
        other.frame = rn_gpui_sys::ffi::RectF {
            x: 10.0,
            y: 130.0,
            w: 40.0,
            h: 20.0,
        };

        apply(
            cx,
            &store,
            vec![
                bg,
                insert(1, -1),
                scroller,
                insert(2, 1),
                btn,
                insert(3, 2),
                other,
                insert_at(4, 1, 1),
            ],
        );
        draw(cx, window);

        focus_node(cx, &store, window, 4);
        press_key(cx, window, "shift-tab");
        draw(cx, window);
        assert_eq!(focused_tag(cx, &store, window), Some(3));

        let img = cx
            .update_window(window, |_, window, cx| {
                window.draw(cx).clear(cx);
                window.render_to_image()
            })
            .unwrap()
            .expect("render_to_image");
        let scale = img.width() as f32 / 240.0;
        let is_blue = |x: f32, y: f32| {
            let p = img.get_pixel((x * scale).round() as u32, (y * scale).round() as u32);
            p[0] < 140 && p[1] > 140 && p[2] > 220
        };
        // Top outset ring at (70, 54) and bottom outset ring at (70, 86).
        assert!(
            is_blue(70.0, 54.0),
            "deferred ring top edge must align with scrolled + transformed control"
        );
        assert!(
            is_blue(70.0, 86.0),
            "deferred ring bottom edge must align with scrolled + transformed control"
        );
        // Untransformed/unscrolled top edge would have been at y = 69; must NOT be blue there.
        assert!(!is_blue(30.0, 69.0));
    }

    #[gpui::test]
    fn coherent_focus_outline_style_none_in_state_style_suppresses_default_ring(
        cx: &mut TestAppContext,
    ) {
        let (store, _root) = store_with_root(cx);
        let window = cx.read_entity(&store, |store, _| store.window);
        activate(cx, window);
        let mut suppressed = focusable_button(create(1, "View"));
        suppressed.view.focus_visible_style = r#"{"outlineStyle":"none"}"#.into();
        apply(
            cx,
            &store,
            vec![
                suppressed,
                insert(1, -1),
                focusable_button(create(2, "View")),
                insert_at(2, -1, 1),
            ],
        );
        draw(cx, window);
        focus_node(cx, &store, window, 2);
        press_key(cx, window, "shift-tab");
        draw(cx, window);

        assert_eq!(focused_tag(cx, &store, window), Some(1));
        assert!(
            !focus_ring_shown(cx, &store, window, 1),
            "outlineStyle: none in focusVisibleStyle must suppress the default focus ring"
        );
    }

    #[cfg(not(target_os = "windows"))]
    #[gpui::test]
    fn coherent_focus_portal_opened_after_mount_covers_background_ring_and_portal_ring_paints_above(
        cx: &mut TestAppContext,
    ) {
        crate::builtins::modal::register();
        cx.enable_rendering(gpui_platform::cpu_test_rendering());
        let (store, _root) = store_with_root(cx);
        let window = cx.read_entity(&store, |store, _| store.window);
        activate(cx, window);
        cx.update_window(window, |_, window, _| {
            window.resize(gpui::size(px(220.0), px(160.0)));
        })
        .unwrap();

        let mut bg = create(1, "View");
        bg.frame = rn_gpui_sys::ffi::RectF {
            x: 0.0,
            y: 0.0,
            w: 220.0,
            h: 160.0,
        };
        bg.view.background_color = 0xffffffff;

        let mut bg_btn = focusable_button(create(2, "View"));
        bg_btn.frame = rn_gpui_sys::ffi::RectF {
            x: 20.0,
            y: 20.0,
            w: 80.0,
            h: 40.0,
        };
        bg_btn.view.background_color = 0xffdddddd;

        let mut other_btn = focusable_button(create(3, "View"));
        other_btn.frame = rn_gpui_sys::ffi::RectF {
            x: 120.0,
            y: 20.0,
            w: 60.0,
            h: 40.0,
        };
        other_btn.view.background_color = 0xffdddddd;

        // Initial mount with empty OverlayHost (no portal yet).
        apply(
            cx,
            &store,
            vec![
                bg,
                insert(1, -1),
                bg_btn,
                insert(2, 1),
                other_btn,
                insert_at(3, 1, 1),
            ],
        );
        draw(cx, window);

        // Focus background button 2 via keyboard so its deferred ring (priority 50) paints.
        focus_node(cx, &store, window, 3);
        press_key(cx, window, "shift-tab");
        draw(cx, window);
        assert_eq!(focused_tag(cx, &store, window), Some(2));

        let img_before = cx
            .update_window(window, |_, window, cx| {
                window.draw(cx).clear(cx);
                window.render_to_image()
            })
            .unwrap()
            .expect("render_to_image");
        let scale = img_before.width() as f32 / 220.0;
        let is_blue = |img: &image::RgbaImage, x: f32, y: f32| {
            let p = img.get_pixel((x * scale).round() as u32, (y * scale).round() as u32);
            p[0] < 140 && p[1] > 140 && p[2] > 220
        };
        assert!(
            is_blue(&img_before, 60.0, 19.0),
            "background button focus ring must be visible before portal opens"
        );

        // Open a visible portal AFTER initial mount covering the whole window with dark backdrop
        // (priority 100) and containing a focusable portal button (ring priority 101).
        let mut portal = create(10, "ModalHostView");
        portal.frame = rn_gpui_sys::ffi::RectF {
            x: 0.0,
            y: 0.0,
            w: 220.0,
            h: 160.0,
        };
        portal.view.background_color = 0xff222222;
        portal.extension_props_json = r#"{"visible":true}"#.into();

        let mut portal_btn = focusable_button(create(11, "View"));
        portal_btn.frame = rn_gpui_sys::ffi::RectF {
            x: 60.0,
            y: 80.0,
            w: 80.0,
            h: 40.0,
        };
        portal_btn.view.background_color = 0xffcccccc;

        apply(
            cx,
            &store,
            vec![portal, insert_at(10, 1, 2), portal_btn, insert(11, 10)],
        );
        draw(cx, window);

        // Background button 2 is still focused, but the newly opened portal (priority 100)
        // must cover its priority-50 deferred focus ring.
        let img_covered = cx
            .update_window(window, |_, window, cx| {
                window.draw(cx).clear(cx);
                window.render_to_image()
            })
            .unwrap()
            .expect("render_to_image");
        assert!(
            !is_blue(&img_covered, 60.0, 19.0),
            "portal opened after initial mount must cover background deferred focus ring"
        );

        // Now keyboard-focus button 11 inside the portal: its priority-101 ring must paint ABOVE the portal.
        press_key(cx, window, "tab");
        draw(cx, window);
        if focused_tag(cx, &store, window) != Some(11) {
            press_key(cx, window, "tab");
            draw(cx, window);
        }
        assert_eq!(focused_tag(cx, &store, window), Some(11));
        let img_portal_ring = cx
            .update_window(window, |_, window, cx| {
                window.draw(cx).clear(cx);
                window.render_to_image()
            })
            .unwrap()
            .expect("render_to_image");
        assert!(
            is_blue(&img_portal_ring, 100.0, 79.0),
            "focused control inside portal (priority 101) must paint its focus ring above the portal backdrop"
        );
    }

    #[cfg(not(target_os = "windows"))]
    #[gpui::test]
    fn coherent_focus_nested_scrollview_live_clip_mask_updates_when_outer_scrolls(
        cx: &mut TestAppContext,
    ) {
        crate::builtins::scrollview::register();
        cx.enable_rendering(gpui_platform::cpu_test_rendering());
        // Open directly at 220x200 on surface_id 3 (no Linux main-window menu bar inset).
        let overlay_host = cx.new(|_| OverlayHost::new());
        let win_handle = cx.open_window(gpui::size(px(220.0), px(200.0)), {
            let overlay_host = overlay_host.clone();
            move |_, _| SurfaceRootView::new(3).with_overlay_host(overlay_host)
        });
        let root = win_handle.root(cx).unwrap();
        let window: gpui::AnyWindowHandle = win_handle.into();
        let host = Host::test_stub();
        let frame_hook = FrameHook::new(host.clone());
        let store = cx.new(|cx| {
            ViewStore::new(
                host,
                window,
                frame_hook,
                overlay_host,
                LayoutEventOwner::ShadowTree,
                cx,
            )
        });
        cx.update(|cx| cx.set_global(StoreGlobal(store.clone())));
        store.update(cx, |store, _| store.register_root(3, root));
        activate(cx, window);

        let mut bg = create(1, "View");
        bg.frame = rn_gpui_sys::ffi::RectF {
            x: 0.0,
            y: 0.0,
            w: 220.0,
            h: 200.0,
        };
        bg.view.background_color = 0xffffffff;

        // Outer ScrollView viewport: y = 30..150 (height 120), content height 300.
        let mut outer = create(10, "ScrollView");
        outer.frame = rn_gpui_sys::ffi::RectF {
            x: 10.0,
            y: 30.0,
            w: 180.0,
            h: 120.0,
        };
        outer.view.overflow_hidden = true;
        outer.extension_props_json =
            r#"{"contentWidth":180,"contentHeight":300,"enabled":true,"indicator":false}"#.into();

        // Inner cached ScrollView at y = 50 inside Outer -> initial window y = 80..180.
        let mut inner = create(20, "ScrollView");
        inner.frame = rn_gpui_sys::ffi::RectF {
            x: 10.0,
            y: 50.0,
            w: 160.0,
            h: 100.0,
        };
        inner.view.overflow_hidden = true;
        inner.extension_props_json =
            r#"{"contentWidth":160,"contentHeight":200,"enabled":true,"indicator":false}"#.into();

        // Button at y = 10 inside Inner -> initial window y = 90..120 (x = 30..110).
        let mut btn = focusable_button(create(30, "View"));
        btn.frame = rn_gpui_sys::ffi::RectF {
            x: 10.0,
            y: 10.0,
            w: 80.0,
            h: 30.0,
        };
        btn.view.background_color = 0xffdddddd;

        let mut other = focusable_button(create(40, "View"));
        other.frame = rn_gpui_sys::ffi::RectF {
            x: 10.0,
            y: 165.0,
            w: 60.0,
            h: 24.0,
        };
        other.view.background_color = 0xffdddddd;

        store.update(cx, |store, cx| {
            store.apply_batch(
                MountBatch {
                    surface_id: 3,
                    ops: vec![
                        bg,
                        insert(1, -1),
                        outer,
                        insert(10, 1),
                        inner,
                        insert(20, 10),
                        btn,
                        insert(30, 20),
                        other,
                        insert_at(40, 1, 1),
                    ],
                    ..Default::default()
                },
                cx,
            );
        });
        draw(cx, window);

        // Focus button 30 inside inner cached ScrollView via Shift+Tab.
        focus_node(cx, &store, window, 40);
        press_key(cx, window, "shift-tab");
        draw(cx, window);
        assert_eq!(focused_tag(cx, &store, window), Some(30));

        let render_img = |cx: &mut TestAppContext| {
            cx.update_window(window, |_, window, cx| {
                window.draw(cx).clear(cx);
                window.render_to_image()
            })
            .unwrap()
            .expect("render_to_image")
        };
        let img0 = render_img(cx);
        let scale = img0.width() as f32 / 220.0;
        let is_blue = |img: &image::RgbaImage, x: f32, y: f32| {
            let p = img.get_pixel((x * scale).round() as u32, (y * scale).round() as u32);
            p[0] < 140 && p[1] > 140 && p[2] > 220
        };
        assert!(
            is_blue(&img0, 70.0, 89.0) && is_blue(&img0, 70.0, 121.0),
            "ring must paint at initial window y=89 and y=121 before outer scroll"
        );

        let (tree, host) = cx.read_entity(&store, |s, _| (s.tree.clone(), s.host.clone()));
        // Scroll Outer to y = 50: Inner moves to window y = 30..130, Button to y = 40..70
        // (completely above the old baked Inner top y = 80!).
        cx.update(|app| {
            crate::node_view::set_scroll_offset_by_tag(
                &tree,
                10,
                gpui::point(0.0, 50.0),
                &host,
                app,
            );
        });
        let img1 = render_img(cx);
        assert!(
            is_blue(&img1, 70.0, 39.0) && is_blue(&img1, 70.0, 71.0),
            "ring must follow scrolled button and use live scroll clip (not stale baked y=80 clip)"
        );

        // Scroll Outer to y = 60: Button moves to window y = 30..60, so top outset ring at y = 29
        // is above Outer's viewport top (y = 30) and must clip, while bottom ring at y = 61 stays visible.
        cx.update(|app| {
            crate::node_view::set_scroll_offset_by_tag(
                &tree,
                10,
                gpui::point(0.0, 60.0),
                &host,
                app,
            );
        });
        let img2 = render_img(cx);
        assert!(
            !is_blue(&img2, 70.0, 29.0),
            "top ring edge at y=29 must stay clipped by outer ScrollView top edge y=30"
        );
        assert!(
            is_blue(&img2, 70.0, 61.0),
            "bottom ring edge at y=61 must remain visible inside moved viewport"
        );
    }

    #[gpui::test]
    fn coherent_focus_with_visibility_noop_and_pending_override_resync(cx: &mut TestAppContext) {
        let (store, _root) = store_with_root(cx);
        let window = cx.read_entity(&store, |store, _| store.window);
        activate(cx, window);
        apply(
            cx,
            &store,
            vec![
                focusable_button(create(1, "View")),
                insert(1, -1),
                focusable_button(create(2, "View")),
                insert_at(2, -1, 1),
            ],
        );
        draw(cx, window);

        // 1) Guard: focus_with_visibility on an already-focused handle must be a no-op
        // and never leave a stale pending_override behind.
        focus_node(cx, &store, window, 1);
        let h1 = cx.read_entity(&store, |store, _| {
            let tree = store.tree.borrow();
            tree.nodes[&1].focus_handle.clone().unwrap()
        });
        cx.update_window(window, |_, window, app| {
            crate::focus_modality::focus_with_visibility(window, &h1, true, app);
        })
        .unwrap();
        draw(cx, window);
        assert!(!focus_ring_shown(cx, &store, window, 1));
        // Now focus node 2 without keyboard nav -> must stay focus_visible == false.
        focus_node(cx, &store, window, 2);
        assert!(!focus_ring_shown(cx, &store, window, 2));

        // 2) pending_override survives an intervening clear_keyboard_navigation before draw(),
        // and restoring visible == true re-syncs keyboard_navigation = true.
        cx.update_window(window, |_, window, app| {
            crate::focus_modality::focus_with_visibility(window, &h1, true, app);
            crate::focus_modality::clear_keyboard_navigation(window, app);
        })
        .unwrap();
        draw(cx, window);
        assert_eq!(focused_tag(cx, &store, window), Some(1));
        assert!(
            focus_ring_shown(cx, &store, window, 1),
            "pending_override(true) must survive clear_keyboard_navigation before draw()"
        );
        let kb_after_restore = cx
            .update_window(window, |_, window, app| {
                crate::focus_modality::is_keyboard_navigation(window, app)
            })
            .unwrap();
        assert!(
            kb_after_restore,
            "restoring focus_visible == true must re-sync keyboard_navigation = true"
        );

        // 3) Tab -> Enter (open modal) -> Escape (close modal) -> Enter (re-open modal) stays coherent.
        let open_modal = |cx: &mut TestAppContext, modal_tag: i32, btn_tag: i32| {
            let mut modal = create(modal_tag, "View");
            modal.view.accessibility_modal = true;
            apply(
                cx,
                &store,
                vec![
                    modal,
                    insert_at(modal_tag, -1, 2),
                    focusable_button(create(btn_tag, "View")),
                    insert(btn_tag, modal_tag),
                ],
            );
            draw(cx, window);
            cx.update_window(window, |_, window, app| {
                crate::accessibility::sync_modal_focus(window, app);
            })
            .unwrap();
            draw(cx, window);
        };
        let close_modal = |cx: &mut TestAppContext, modal_tag: i32, btn_tag: i32| {
            press_key(cx, window, "escape");
            apply(
                cx,
                &store,
                vec![remove(modal_tag, -1), delete(btn_tag), delete(modal_tag)],
            );
            draw(cx, window);
            cx.update_window(window, |_, window, app| {
                crate::accessibility::sync_modal_focus(window, app);
            })
            .unwrap();
            draw(cx, window);
        };

        press_key(cx, window, "tab");
        draw(cx, window);
        assert_eq!(focused_tag(cx, &store, window), Some(2));
        assert!(focus_ring_shown(cx, &store, window, 2));

        press_key(cx, window, "enter");
        open_modal(cx, 10, 11);
        assert_eq!(focused_tag(cx, &store, window), Some(11));
        assert!(focus_ring_shown(cx, &store, window, 11));

        close_modal(cx, 10, 11);
        assert_eq!(focused_tag(cx, &store, window), Some(2));
        assert!(focus_ring_shown(cx, &store, window, 2));

        // Pressing Enter again to re-open a modal must STILL show the focus ring in the modal!
        press_key(cx, window, "enter");
        open_modal(cx, 20, 21);
        assert_eq!(focused_tag(cx, &store, window), Some(21));
        assert!(
            focus_ring_shown(cx, &store, window, 21),
            "Tab -> Enter -> Escape -> Enter must keep keyboard navigation coherent on modal re-open"
        );
    }

    #[cfg(not(target_os = "windows"))]
    #[gpui::test]
    fn coherent_focus_multi_window_set_focus_ring_color_updates_target_window(
        cx: &mut TestAppContext,
    ) {
        crate::builtins::scrollview::register();
        cx.enable_rendering(gpui_platform::cpu_test_rendering());
        let overlay1 = cx.new(|_| OverlayHost::new());
        let win1_handle = cx.open_window(gpui::size(px(200.0), px(120.0)), {
            let overlay1 = overlay1.clone();
            move |_, _| SurfaceRootView::new(3).with_overlay_host(overlay1)
        });
        let root1 = win1_handle.root(cx).unwrap();
        let win1: gpui::AnyWindowHandle = win1_handle.into();
        let host = Host::test_stub();
        let frame_hook = FrameHook::new(host.clone());
        let store = cx.new(|cx| {
            ViewStore::new(
                host,
                win1,
                frame_hook,
                overlay1,
                LayoutEventOwner::ShadowTree,
                cx,
            )
        });
        cx.update(|cx| cx.set_global(StoreGlobal(store.clone())));
        store.update(cx, |store, _| store.register_root(3, root1));

        let overlay2 = cx.new(|_| OverlayHost::new());
        let win2_handle = cx.open_window(gpui::size(px(200.0), px(120.0)), {
            let overlay2 = overlay2.clone();
            move |_, _| SurfaceRootView::new(5).with_overlay_host(overlay2)
        });
        let root2 = win2_handle.root(cx).unwrap();
        let win2: gpui::AnyWindowHandle = win2_handle.into();
        store.update(cx, |store, _| store.register_root(5, root2));
        cx.update(|app| {
            let mut windows = crate::desktop::windows::DesktopWindows::new();
            windows.adopt(
                1,
                win1,
                3,
                "Win1".into(),
                serde_json::json!({}),
                crate::desktop::windows::WindowRole::Main,
            );
            windows.adopt(
                2,
                win2,
                5,
                "Win2".into(),
                serde_json::json!({}),
                crate::desktop::windows::WindowRole::Secondary,
            );
            app.set_global(crate::desktop::windows::DesktopWindowsGlobal(windows));
        });

        // Mount a button inside a cached ScrollView boundary on Window 1 (surface 3).
        let mut bg1 = create(1, "View");
        bg1.frame = rn_gpui_sys::ffi::RectF {
            x: 0.0,
            y: 0.0,
            w: 200.0,
            h: 120.0,
        };
        bg1.view.background_color = 0xffffffff;
        let mut scroll1 = create(2, "ScrollView");
        scroll1.frame = rn_gpui_sys::ffi::RectF {
            x: 10.0,
            y: 10.0,
            w: 180.0,
            h: 100.0,
        };
        scroll1.view.overflow_hidden = true;
        scroll1.extension_props_json =
            r#"{"contentWidth":180,"contentHeight":200,"enabled":true,"indicator":false}"#.into();
        let mut btn1 = focusable_button(create(3, "View"));
        btn1.frame = rn_gpui_sys::ffi::RectF {
            x: 20.0,
            y: 20.0,
            w: 80.0,
            h: 36.0,
        };
        btn1.view.background_color = 0xffdddddd;
        let mut other1 = focusable_button(create(4, "View"));
        other1.frame = rn_gpui_sys::ffi::RectF {
            x: 20.0,
            y: 65.0,
            w: 80.0,
            h: 24.0,
        };
        cx.update_entity(&store, |store, cx| {
            store.apply_batch(
                MountBatch {
                    surface_id: 3,
                    ops: vec![
                        bg1,
                        insert(1, -1),
                        scroll1,
                        insert(2, 1),
                        btn1,
                        insert(3, 2),
                        other1,
                        insert_at(4, 2, 1),
                    ],
                    ..Default::default()
                },
                cx,
            );
        });

        // Mount a button on Window 2 (surface 5).
        let mut btn2 = focusable_button(create(20, "View"));
        btn2.frame = rn_gpui_sys::ffi::RectF {
            x: 10.0,
            y: 10.0,
            w: 80.0,
            h: 36.0,
        };
        cx.update_entity(&store, |store, cx| {
            store.apply_batch(
                MountBatch {
                    surface_id: 5,
                    ops: vec![btn2, insert(20, -1)],
                    ..Default::default()
                },
                cx,
            );
        });

        // Keyboard-focus btn1 on Window 1 and draw so its cached ScrollView boundary paints default blue.
        activate(cx, win1);
        draw(cx, win1);
        focus_node(cx, &store, win1, 4);
        press_key(cx, win1, "shift-tab");
        draw(cx, win1);
        assert_eq!(focused_tag(cx, &store, win1), Some(3));

        // 1) Activate Window 2 and focus btn2 so global tree.focused_tag switches to 20.
        activate(cx, win2);
        draw(cx, win2);
        focus_node(cx, &store, win2, 20);
        assert_eq!(
            cx.read_entity(&store, |s, _| s.tree.borrow().focused_tag.get()),
            Some(20)
        );
        let scroll1_renders_before =
            cx.read_entity(&store, |s, _| s.tree.borrow().nodes[&2].render_count);

        // Update Window 1's focus ring color while Window 2 owns global focused_tag:
        // must resolve Window 1's focused handle (tag 3) and notify Window 1's cached ScrollView boundary.
        cx.update(|app| {
            crate::desktop::windows::set_focus_ring_color(app, 1, Some(0xff20744a))
                .expect("set_focus_ring_color on window 1");
        });
        draw(cx, win1);
        let scroll1_renders_after =
            cx.read_entity(&store, |s, _| s.tree.borrow().nodes[&2].render_count);
        assert!(
            scroll1_renders_after > scroll1_renders_before,
            "set_focus_ring_color on Window 1 must notify Window 1's focused ScrollView boundary even when Window 2 owns global focused_tag"
        );

        // 2) Reactivate Window 1 -> btn1 repaints with the new green ring color #20744a,
        // and changing color again while global focused_tag is overwritten repaints pixels immediately.
        activate(cx, win1);
        draw(cx, win1);
        let img = cx
            .update_window(win1, |_, window, cx| {
                window.draw(cx).clear(cx);
                window.render_to_image()
            })
            .unwrap()
            .expect("render_to_image");
        let scale = img.width() as f32 / 200.0;
        let p = img.get_pixel((70.0 * scale).round() as u32, (29.0 * scale).round() as u32);
        assert!(
            (p[0] as i32 - 0x20).abs() <= 10
                && (p[1] as i32 - 0x74).abs() <= 10
                && (p[2] as i32 - 0x4a).abs() <= 10,
            "Window 1's cached ScrollView button must paint green ring color #20744a (got {:?})",
            p
        );

        // Overwrite global focused_tag to Window 2's tag while Window 1 is active and cached:
        // resetting Window 1's ring color back to default blue must still repaint Window 1's pixels!
        cx.read_entity(&store, |s, _| s.tree.borrow().focused_tag.set(Some(20)));
        cx.update(|app| {
            crate::desktop::windows::set_focus_ring_color(app, 1, None)
                .expect("reset focus_ring_color on window 1");
        });
        let img2 = cx
            .update_window(win1, |_, window, cx| {
                window.draw(cx).clear(cx);
                window.render_to_image()
            })
            .unwrap()
            .expect("render_to_image");
        let p2 = img2.get_pixel((70.0 * scale).round() as u32, (29.0 * scale).round() as u32);
        assert!(
            p2[0] < 140 && p2[1] > 140 && p2[2] > 220,
            "Window 1's cached ScrollView button must immediately repaint default blue even when global focused_tag points to Window 2 (got {:?})",
            p2
        );
    }

    #[cfg(not(target_os = "windows"))]
    #[gpui::test]
    fn coherent_focus_outline_style_none_skips_explicit_outline_and_focus_visible_overrides_none(
        cx: &mut TestAppContext,
    ) {
        cx.enable_rendering(gpui_platform::cpu_test_rendering());
        let (store, _root) = store_with_root(cx);
        let window = cx.read_entity(&store, |store, _| store.window);
        activate(cx, window);
        cx.update_window(window, |_, window, _| {
            window.resize(gpui::size(px(200.0), px(120.0)));
        })
        .unwrap();

        let mut bg = create(1, "View");
        bg.frame = rn_gpui_sys::ffi::RectF {
            x: 0.0,
            y: 0.0,
            w: 200.0,
            h: 120.0,
        };
        bg.view.background_color = 0xffffffff;

        // Button 2 has an explicit red base outline, suppressed via focusStyle: outlineStyle='none'.
        let mut hide_outline = focusable_button(create(2, "View"));
        hide_outline.frame = rn_gpui_sys::ffi::RectF {
            x: 20.0,
            y: 20.0,
            w: 60.0,
            h: 40.0,
        };
        hide_outline.view.background_color = 0xffdddddd;
        hide_outline.view.outline_color = 0xffff0000;
        hide_outline.view.outline_width = 4.0;
        hide_outline.view.outline_set = true;
        hide_outline.view.focus_style = r#"{"outlineStyle":"none"}"#.into();

        // Button 3 suppresses default ring in focusStyle but restores solid in focusVisibleStyle.
        let mut override_none = focusable_button(create(3, "View"));
        override_none.frame = rn_gpui_sys::ffi::RectF {
            x: 100.0,
            y: 20.0,
            w: 60.0,
            h: 40.0,
        };
        override_none.view.background_color = 0xffdddddd;
        override_none.view.focus_style = r#"{"outlineStyle":"none"}"#.into();
        override_none.view.focus_visible_style = r#"{"outlineStyle":"solid"}"#.into();

        apply(
            cx,
            &store,
            vec![
                bg,
                insert(1, -1),
                hide_outline,
                insert(2, 1),
                override_none,
                insert_at(3, 1, 1),
            ],
        );
        draw(cx, window);

        // Focus button 2: focusStyle { outlineStyle: 'none' } must skip painting the red base outline.
        focus_node(cx, &store, window, 2);
        let img = cx
            .update_window(window, |_, window, cx| {
                window.draw(cx).clear(cx);
                window.render_to_image()
            })
            .unwrap()
            .expect("render_to_image");
        let scale = img.width() as f32 / 200.0;
        let p = img.get_pixel((50.0 * scale).round() as u32, (18.0 * scale).round() as u32);
        assert!(
            p[0] > 230 && p[1] > 230 && p[2] > 230,
            "focusStyle outlineStyle: 'none' must skip painting base red outline (got {:?})",
            p
        );

        // Tab to button 3: focusVisibleStyle { outlineStyle: 'solid' } overrides focusStyle { outlineStyle: 'none' },
        // so the default focus ring renders cleanly.
        press_key(cx, window, "tab");
        draw(cx, window);
        assert_eq!(focused_tag(cx, &store, window), Some(3));
        assert!(
            focus_ring_shown(cx, &store, window, 3),
            "focusVisibleStyle outlineStyle: 'solid' must override focusStyle outlineStyle: 'none'"
        );
    }

    #[gpui::test]
    fn coherent_focus_interactive_component_claiming_tab_clears_keyboard_navigation(
        cx: &mut TestAppContext,
    ) {
        struct TabClaimingInteractive;
        impl crate::extensions::InteractiveComponent for TabClaimingInteractive {
            fn claims_keystroke(&self, keystroke: &gpui::Keystroke, _cx: &gpui::App) -> bool {
                keystroke.key == "tab"
            }
        }

        let (store, _root) = store_with_root(cx);
        let window = cx.read_entity(&store, |store, _| store.window);
        activate(cx, window);
        apply(
            cx,
            &store,
            vec![
                focusable_button(create(1, "View")),
                insert(1, -1),
                focusable(create(2, "View")),
                insert_at(2, -1, 1),
                focusable_button(create(3, "View")),
                insert_at(3, -1, 2),
            ],
        );
        cx.read_entity(&store, |store, _| {
            let mut tree = store.tree.borrow_mut();
            tree.nodes
                .get_mut(&2)
                .unwrap()
                .set_interactive(std::rc::Rc::new(TabClaimingInteractive));
        });
        draw(cx, window);
        focus_node(cx, &store, window, 1);

        // Tab onto the interactive component -> keyboard_navigation becomes true.
        press_key(cx, window, "tab");
        draw(cx, window);
        assert_eq!(focused_tag(cx, &store, window), Some(2));
        assert!(cx
            .update_window(window, |_, window, app| {
                crate::focus_modality::is_keyboard_navigation(window, app)
            })
            .unwrap());

        // Press Tab again: InteractiveComponent claims Tab (e.g. terminal autocomplete),
        // keeping focus on node 2 and clearing keyboard_navigation.
        press_key(cx, window, "tab");
        draw(cx, window);
        assert_eq!(focused_tag(cx, &store, window), Some(2));
        assert!(
            !cx.update_window(window, |_, window, app| {
                crate::focus_modality::is_keyboard_navigation(window, app)
            })
            .unwrap(),
            "InteractiveComponent claiming Tab must clear keyboard_navigation"
        );
    }

    #[gpui::test]
    fn tab_visits_nested_controls_in_tree_order_not_tag_order(cx: &mut TestAppContext) {
        let (store, _root) = store_with_root(cx);
        let window = cx.read_entity(&store, |store, _| store.window);
        activate(cx, window);
        apply(
            cx,
            &store,
            vec![
                focusable(create(5, "View")),
                focusable(create(4, "View")),
                focusable(create(6, "View")),
                focusable(create(7, "View")),
                insert(6, -1),
                insert_at(7, -1, 1),
                insert_at(5, 6, 0),
                insert_at(4, 6, 1),
            ],
        );
        draw(cx, window);

        assert_eq!(tab_order(cx, &store, window, false, 4), vec![6, 5, 4, 7]);
        assert_eq!(tab_order(cx, &store, window, true, 4), vec![7, 4, 5, 6]);
    }

    #[gpui::test]
    fn tab_follows_a_sibling_inserted_and_moved_after_mount(cx: &mut TestAppContext) {
        let (store, _root) = store_with_root(cx);
        let window = cx.read_entity(&store, |store, _| store.window);
        activate(cx, window);
        apply(
            cx,
            &store,
            vec![
                focusable(create(1, "View")),
                focusable(create(2, "View")),
                insert(1, -1),
                insert_at(2, -1, 1),
            ],
        );
        draw(cx, window);
        assert_eq!(tab_order(cx, &store, window, false, 2), vec![1, 2]);

        apply(
            cx,
            &store,
            vec![focusable(create(9, "View")), insert_at(9, -1, 1)],
        );
        draw(cx, window);
        assert_eq!(tab_order(cx, &store, window, false, 3), vec![1, 9, 2]);

        apply(cx, &store, vec![remove(1, -1), insert_at(1, -1, 2)]);
        draw(cx, window);
        assert_eq!(tab_order(cx, &store, window, false, 3), vec![9, 2, 1]);
    }

    #[gpui::test]
    fn unmounting_the_focused_node_moves_focus_to_its_focusable_ancestor(cx: &mut TestAppContext) {
        let (store, window) = focused_inner(cx);

        apply(cx, &store, vec![remove(2, 1), delete(2)]);
        draw(cx, window);
        draw(cx, window);

        assert_eq!(focused_tag(cx, &store, window), Some(1));
        let _ = key_down_targets(cx, &store);
        press_key(cx, window, "a");
        assert_eq!(key_down_targets(cx, &store), vec![1]);
    }

    #[gpui::test]
    fn a_deliberate_blur_is_not_undone(cx: &mut TestAppContext) {
        let (store, window) = focused_inner(cx);
        let (tree, focus_registry) = cx.read_entity(&store, |store, _| {
            (store.tree.clone(), store.focus_registry.downgrade())
        });

        cx.update_window(window, |_, window, app| {
            crate::node_view::apply_text_input_focus_command_by_tag(
                &tree,
                &focus_registry,
                2,
                false,
                window,
                app,
            );
        })
        .unwrap();
        draw(cx, window);
        draw(cx, window);

        assert_eq!(focused_tag(cx, &store, window), None);
    }

    #[gpui::test]
    fn unmounting_after_a_deliberate_blur_and_refocus_still_restores_focus(
        cx: &mut TestAppContext,
    ) {
        let (store, window) = focused_inner(cx);
        let (tree, focus_registry) = cx.read_entity(&store, |store, _| {
            (store.tree.clone(), store.focus_registry.downgrade())
        });
        cx.update_window(window, |_, window, app| {
            crate::node_view::apply_text_input_focus_command_by_tag(
                &tree,
                &focus_registry,
                2,
                false,
                window,
                app,
            );
            crate::node_view::apply_text_input_focus_command_by_tag(
                &tree,
                &focus_registry,
                2,
                true,
                window,
                app,
            );
        })
        .unwrap();
        draw(cx, window);

        apply(cx, &store, vec![remove(2, 1), delete(2)]);
        draw(cx, window);
        draw(cx, window);

        assert_eq!(focused_tag(cx, &store, window), Some(1));
    }

    #[gpui::test]
    fn unmounting_a_focused_subtree_skips_ancestors_that_unmount_with_it(cx: &mut TestAppContext) {
        let (store, _root) = store_with_root(cx);
        let window = cx.read_entity(&store, |store, _| store.window);
        activate(cx, window);
        apply(
            cx,
            &store,
            vec![
                focusable(create(1, "View")),
                insert(1, -1),
                focusable(create(3, "View")),
                insert(3, 1),
                focusable(create(2, "View")),
                insert(2, 3),
            ],
        );
        draw(cx, window);
        focus_node(cx, &store, window, 2);

        apply(cx, &store, vec![remove(3, 1), delete(3), delete(2)]);
        draw(cx, window);
        draw(cx, window);

        assert_eq!(focused_tag(cx, &store, window), Some(1));
    }

    fn modifiers(control: bool, alt: bool, shift: bool, platform: bool) -> gpui::Modifiers {
        gpui::Modifiers {
            control,
            alt,
            shift,
            platform,
            function: false,
        }
    }

    fn modifiers_changed(
        cx: &mut TestAppContext,
        window: gpui::AnyWindowHandle,
        modifiers: gpui::Modifiers,
    ) {
        cx.update_window(window, |_, window, app| {
            window.dispatch_event(
                gpui::PlatformInput::ModifiersChanged(gpui::ModifiersChangedEvent {
                    modifiers,
                    capslock: Default::default(),
                }),
                app,
            );
        })
        .unwrap();
    }

    fn key_events(
        cx: &mut TestAppContext,
        store: &gpui::Entity<ViewStore>,
    ) -> Vec<(i32, String, String, bool)> {
        cx.read_entity(store, |store, _| store.host.take_dispatched_events())
            .into_iter()
            .filter(|(_, ty, _)| ty == "topKeyDown" || ty == "topKeyUp")
            .map(|(tag, ty, payload)| {
                (
                    tag,
                    ty,
                    payload["key"].as_str().unwrap_or_default().to_owned(),
                    payload["ctrlKey"].as_bool().unwrap_or_default(),
                )
            })
            .collect()
    }

    fn event(tag: i32, ty: &str, key: &str, ctrl: bool) -> (i32, String, String, bool) {
        (tag, ty.to_owned(), key.to_owned(), ctrl)
    }

    #[gpui::test]
    fn pressing_and_releasing_control_sends_control_key_down_then_up(cx: &mut TestAppContext) {
        let (store, window) = focused_inner(cx);
        let _ = key_events(cx, &store);

        modifiers_changed(cx, window, modifiers(true, false, false, false));
        modifiers_changed(cx, window, modifiers(false, false, false, false));

        assert_eq!(
            key_events(cx, &store),
            vec![
                event(2, "topKeyDown", "Control", true),
                event(2, "topKeyUp", "Control", false),
            ]
        );
    }

    #[gpui::test]
    fn a_modifier_report_that_changes_nothing_sends_nothing(cx: &mut TestAppContext) {
        let (store, window) = focused_inner(cx);
        let _ = key_events(cx, &store);

        modifiers_changed(cx, window, modifiers(true, false, false, false));
        let _ = key_events(cx, &store);
        modifiers_changed(cx, window, modifiers(true, false, false, false));

        assert_eq!(key_events(cx, &store), vec![]);
    }

    #[gpui::test]
    fn adding_control_to_shift_sends_only_control_key_down(cx: &mut TestAppContext) {
        let (store, window) = focused_inner(cx);
        let _ = key_events(cx, &store);

        modifiers_changed(cx, window, modifiers(false, false, true, false));
        let _ = key_events(cx, &store);
        modifiers_changed(cx, window, modifiers(true, false, true, false));

        assert_eq!(
            key_events(cx, &store),
            vec![event(2, "topKeyDown", "Control", true)]
        );
    }

    #[gpui::test]
    fn each_modifier_is_named_as_the_dom_names_it(cx: &mut TestAppContext) {
        let (store, window) = focused_inner(cx);
        let _ = key_events(cx, &store);

        modifiers_changed(cx, window, modifiers(false, true, false, false));
        modifiers_changed(cx, window, modifiers(false, false, true, false));
        modifiers_changed(cx, window, modifiers(false, false, false, true));

        let keys: Vec<String> = key_events(cx, &store)
            .into_iter()
            .map(|(_, ty, key, _)| format!("{ty} {key}"))
            .collect();
        assert_eq!(
            keys,
            vec![
                "topKeyDown Alt",
                "topKeyUp Alt",
                "topKeyDown Shift",
                "topKeyUp Shift",
                "topKeyDown Meta",
            ]
        );
    }

    #[gpui::test]
    fn a_modifier_released_in_the_background_is_reported_when_the_window_returns(
        cx: &mut TestAppContext,
    ) {
        let (store, window) = focused_inner(cx);
        modifiers_changed(cx, window, modifiers(true, false, false, false));
        let _ = key_events(cx, &store);

        let other = cx.open_window(gpui::size(px(50.0), px(50.0)), |_, _| gpui::EmptyView);
        activate(cx, other.into());
        activate(cx, window);
        modifiers_changed(cx, window, modifiers(false, false, false, false));

        assert_eq!(
            key_events(cx, &store),
            vec![event(2, "topKeyUp", "Control", false)]
        );
    }

    #[gpui::test]
    fn a_modifier_pressed_with_nothing_focused_is_reported_without_duplicate_on_focus(
        cx: &mut TestAppContext,
    ) {
        let (store, _root) = store_with_root(cx);
        let window = cx.read_entity(&store, |store, _| store.window);
        activate(cx, window);
        apply(
            cx,
            &store,
            vec![focusable(create(1, "View")), insert(1, -1)],
        );
        draw(cx, window);

        modifiers_changed(cx, window, modifiers(true, false, false, false));
        assert_eq!(
            key_events(cx, &store),
            vec![event(1, "topKeyDown", "Control", true)]
        );
        focus_node(cx, &store, window, 1);
        modifiers_changed(cx, window, modifiers(true, false, true, false));

        assert_eq!(
            key_events(cx, &store),
            vec![event(1, "topKeyDown", "Shift", true)]
        );
    }

    #[gpui::test]
    fn a_focused_text_input_gets_modifier_key_events(cx: &mut TestAppContext) {
        let (store, _root) = store_with_root(cx);
        let window = cx.read_entity(&store, |store, _| store.window);
        activate(cx, window);
        apply(
            cx,
            &store,
            vec![
                focusable(create(1, "View")),
                insert(1, -1),
                create(2, "TextInput"),
                insert(2, 1),
            ],
        );
        draw(cx, window);
        focus_node(cx, &store, window, 2);
        let _ = key_events(cx, &store);

        modifiers_changed(cx, window, modifiers(true, false, false, false));
        modifiers_changed(cx, window, modifiers(false, false, false, false));

        assert_eq!(
            key_events(cx, &store),
            vec![
                event(2, "topKeyDown", "Control", true),
                event(2, "topKeyUp", "Control", false),
            ]
        );
    }

    #[cfg(feature = "visual-capture")]
    #[gpui::test]
    fn gradient_cache_drops_atlas_entry_on_resize_and_delete(cx: &mut TestAppContext) {
        let (store, _root) = store_with_root(cx);
        let window = cx.read_entity(&store, |store, _| store.window);
        let gradient_json = serde_json::json!({
            "layers": [{
                "kind": "linear",
                "angle": 90.0,
                "stops": [
                    {"color": 0xffff0000u32, "position": null},
                    {"color": 0xff0000ffu32, "position": null}
                ]
            }]
        })
        .to_string();

        let mut node_op = create(1, "View");
        node_op.frame = RectF {
            x: 0.0,
            y: 0.0,
            w: 100.0,
            h: 40.0,
        };
        node_op.view.background_json = gradient_json.clone();
        apply(cx, &store, vec![node_op, insert(1, -1)]);
        draw(cx, window);

        let first_id = cx
            .read_entity(&store, |store, _| {
                store
                    .tree
                    .borrow()
                    .nodes
                    .get(&1)
                    .and_then(|node| node.gradient_image_id())
            })
            .expect("gradient image cached after draw");
        let mut first_probe =
            gpui::RenderImage::new(vec![image::Frame::new(image::RgbaImage::new(1, 1))]);
        first_probe.id = first_id;
        let first_in_atlas = window
            .update(cx, |_, window, _| {
                window.has_image_atlas_entry(&first_probe)
            })
            .unwrap();
        assert!(
            first_in_atlas,
            "initial gradient should be uploaded to atlas"
        );

        // Resize the node so GradientCache regenerates its RenderImage.
        let mut resize_op = op(MountKind::Update);
        resize_op.tag = 1;
        resize_op.component = "View";
        resize_op.frame = RectF {
            x: 0.0,
            y: 0.0,
            w: 140.0,
            h: 60.0,
        };
        resize_op.layout_changed = true;
        resize_op.props_changed = false;
        apply(cx, &store, vec![resize_op]);
        draw(cx, window);

        let second_id = cx
            .read_entity(&store, |store, _| {
                store
                    .tree
                    .borrow()
                    .nodes
                    .get(&1)
                    .and_then(|node| node.gradient_image_id())
            })
            .expect("new gradient image cached after resize");
        assert_ne!(
            first_id, second_id,
            "resize must produce a new gradient image"
        );

        let mut second_probe =
            gpui::RenderImage::new(vec![image::Frame::new(image::RgbaImage::new(1, 1))]);
        second_probe.id = second_id;
        let (first_after_resize, second_after_resize) = window
            .update(cx, |_, window, _| {
                (
                    window.has_image_atlas_entry(&first_probe),
                    window.has_image_atlas_entry(&second_probe),
                )
            })
            .unwrap();
        assert!(
            !first_after_resize,
            "replaced gradient image must be dropped from sprite atlas on resize"
        );
        assert!(second_after_resize, "new gradient image should be in atlas");

        // Delete the node and ensure its cached gradient is dropped from the atlas.
        apply(cx, &store, vec![remove(1, -1), delete(1)]);
        let second_after_delete = window
            .update(cx, |_, window, _| {
                window.has_image_atlas_entry(&second_probe)
            })
            .unwrap();
        assert!(
            !second_after_delete,
            "unmounted gradient image must be dropped from sprite atlas on MountKind::Delete"
        );
    }

    #[gpui::test]
    fn bulk_unmount_trims_text_service_to_idle_budget(cx: &mut TestAppContext) {
        cx.update(crate::text::install_measure_handler);
        let (store, _root) = store_with_root(cx);
        let base = "The quick brown fox jumps over the lazy dog while switching workspaces. ";
        for i in 0..700 {
            let body = format!("bulk-unmount-msg #{i}: {}", base.repeat(8));
            let paragraph = rn_gpui_sys::ffi::ParagraphFlat {
                fragments: vec![rn_gpui_sys::ffi::TextFragmentFlat {
                    text: body,
                    font_size: 14.0,
                    font_weight: 400,
                    color: 0xFF00_0000,
                    ..Default::default()
                }],
                ..Default::default()
            };
            crate::text::test_shape_for_store(&paragraph, 280.0);
        }
        assert!(
            crate::text::test_total_cached_bytes() > (4 << 20),
            "expected text cache > 4 MiB before bulk unmount, got {}",
            crate::text::test_total_cached_bytes()
        );

        let (trims_before, _) = crate::text::test_trim_stats();
        let mut mount_ops = vec![create(1, "View"), insert(1, -1)];
        for tag in 2..=81 {
            mount_ops.push(create(tag, "View"));
            mount_ops.push(insert(tag, 1));
        }
        apply(cx, &store, mount_ops);

        let mut delete_ops = Vec::new();
        for tag in 2..=81 {
            delete_ops.push(remove(tag, 1));
            delete_ops.push(delete(tag));
        }
        apply(cx, &store, delete_ops);

        let (trims_after, post_trim_bytes) = crate::text::test_trim_stats();
        assert!(
            trims_after > trims_before,
            "bulk unmount should invoke text::trim_caches() (before={trims_before}, after={trims_after})"
        );
        assert!(
            post_trim_bytes <= (4 << 20),
            "bulk unmount should trim TextService to <= 4 MiB, got {post_trim_bytes}"
        );
    }

    #[gpui::test]
    fn bulk_unmount_counts_only_mounted_deletes_and_handles_relief_threshold(
        cx: &mut TestAppContext,
    ) {
        let (store, _root) = store_with_root(cx);
        let threshold = crate::desktop::memory_pressure::BULK_UNMOUNT_DELETE_THRESHOLD as i32;

        // Mount `threshold - 1` nodes under root tag 1, then delete them plus one nonexistent tag.
        let mut mount_below = vec![create(1, "View"), insert(1, -1)];
        let mut delete_below = Vec::new();
        for i in 0..(threshold - 1) {
            let tag = 10 + i;
            mount_below.push(create(tag, "View"));
            mount_below.push(insert(tag, 1));
            delete_below.push(delete(tag));
        }
        // Nonexistent tag must not inflate the deleted node count.
        delete_below.push(delete(999_999));
        apply(cx, &store, mount_below);
        apply(cx, &store, delete_below);
        let below_count = cx.read_entity(&store, |store, _| store.last_batch_deleted_nodes);
        assert_eq!(
            below_count,
            crate::desktop::memory_pressure::BULK_UNMOUNT_DELETE_THRESHOLD - 1
        );

        // Now mount and delete exactly `threshold` nodes in a single batch.
        let mut mount_at = Vec::new();
        let mut delete_at = Vec::new();
        for i in 0..threshold {
            let tag = 10_000 + i;
            mount_at.push(create(tag, "View"));
            mount_at.push(insert(tag, 1));
            delete_at.push(delete(tag));
        }
        apply(cx, &store, mount_at);
        apply(cx, &store, delete_at);
        cx.run_until_parked();
        let at_count = cx.read_entity(&store, |store, _| store.last_batch_deleted_nodes);
        assert_eq!(
            at_count,
            crate::desktop::memory_pressure::BULK_UNMOUNT_DELETE_THRESHOLD
        );
    }

    #[gpui::test]
    fn node_tree_bucket_entry_size_stays_compact(cx: &mut TestAppContext) {
        fn entry_size_of<K, V>(_: &std::collections::HashMap<K, V>) -> usize {
            std::mem::size_of::<(K, V)>()
        }

        let (store, _root) = store_with_root(cx);
        let entry_size =
            cx.read_entity(&store, |store, _| entry_size_of(&store.tree.borrow().nodes));
        let rn_node_size = std::mem::size_of::<crate::node_view::RNNode>();
        assert!(
            entry_size <= 32,
            "NodeTree::nodes entry size should be <= 32B (boxed RNNode), got {entry_size}B (RNNode={rn_node_size}B)"
        );
    }

    #[gpui::test]
    fn bulk_unmount_and_surface_stopped_shrink_oversized_maps(cx: &mut TestAppContext) {
        let (store, _root) = store_with_root(cx);

        let mut mount_ops = vec![create(1, "View"), insert(1, -1)];
        for tag in 2..=2000 {
            mount_ops.push(create(tag, "View"));
            mount_ops.push(insert(tag, 1));
        }
        apply(cx, &store, mount_ops);

        let (nodes_cap_peak, enclosing_cap_peak, snapshots_cap_peak) =
            cx.read_entity(&store, |store, _| {
                let tree = store.tree.borrow();
                (
                    tree.nodes.capacity(),
                    tree.enclosing_boundary.capacity(),
                    store.snapshots.capacity(),
                )
            });
        assert!(nodes_cap_peak >= 2000);
        assert!(enclosing_cap_peak >= 2000);
        assert!(snapshots_cap_peak >= 2000);

        // Unmount 1,900 nodes, leaving 100 live nodes (root + 99 children).
        let mut delete_ops = Vec::new();
        for tag in 101..=2000 {
            delete_ops.push(remove(tag, 1));
            delete_ops.push(delete(tag));
        }
        apply(cx, &store, delete_ops);

        let (nodes_len, nodes_cap, enclosing_cap, snapshots_cap) =
            cx.read_entity(&store, |store, _| {
                let tree = store.tree.borrow();
                (
                    tree.nodes.len(),
                    tree.nodes.capacity(),
                    tree.enclosing_boundary.capacity(),
                    store.snapshots.capacity(),
                )
            });
        assert_eq!(nodes_len, 100);
        assert!(
            nodes_cap <= 512,
            "expected tree.nodes.capacity() to shrink from {nodes_cap_peak} after bulk unmount, got {nodes_cap}"
        );
        assert!(
            enclosing_cap <= 512,
            "expected enclosing_boundary.capacity() to shrink from {enclosing_cap_peak} after bulk unmount, got {enclosing_cap}"
        );
        assert!(
            snapshots_cap <= 512,
            "expected snapshots.capacity() to shrink from {snapshots_cap_peak} after bulk unmount, got {snapshots_cap}"
        );

        // Mount another 2,000 nodes on surface 2 and stop surface 2.
        let mut s2_mount = vec![create(10_000, "View"), insert(10_000, -1)];
        for tag in 10_001..12_000 {
            s2_mount.push(create(tag, "View"));
            s2_mount.push(insert(tag, 10_000));
        }
        store.update(cx, |store, cx| {
            store.apply_batch(
                MountBatch {
                    surface_id: 2,
                    ops: s2_mount,
                    ..Default::default()
                },
                cx,
            );
        });
        cx.run_until_parked();
        store.update(cx, |store, cx| {
            store.surface_stopped(2, cx);
        });
        let (nodes_cap_s2, enclosing_cap_s2, snapshots_cap_s2) =
            cx.read_entity(&store, |store, _| {
                let tree = store.tree.borrow();
                (
                    tree.nodes.capacity(),
                    tree.enclosing_boundary.capacity(),
                    store.snapshots.capacity(),
                )
            });
        assert!(
            nodes_cap_s2 <= 512,
            "expected tree.nodes.capacity() to shrink after surface_stopped(2), got {nodes_cap_s2}"
        );
        assert!(
            enclosing_cap_s2 <= 512,
            "expected enclosing_boundary.capacity() to shrink after surface_stopped(2), got {enclosing_cap_s2}"
        );
        assert!(
            snapshots_cap_s2 <= 512,
            "expected snapshots.capacity() to shrink after surface_stopped(2), got {snapshots_cap_s2}"
        );

        // Full teardown releases table capacity completely.
        store.update(cx, |store, cx| {
            store.surface_stopped(rn_gpui_sys::ALL_SURFACES, cx);
        });
        let (nodes_cap_all, enclosing_cap_all, snapshots_cap_all) =
            cx.read_entity(&store, |store, _| {
                let tree = store.tree.borrow();
                (
                    tree.nodes.capacity(),
                    tree.enclosing_boundary.capacity(),
                    store.snapshots.capacity(),
                )
            });
        assert_eq!(nodes_cap_all, 0);
        assert_eq!(enclosing_cap_all, 0);
        assert_eq!(snapshots_cap_all, 0);

        // Hysteresis: maps below SHRINK_MIN_CAPACITY or >= 25% full keep their capacity.
        let mut small_map: std::collections::HashMap<i32, i32> =
            std::collections::HashMap::with_capacity(200);
        small_map.insert(1, 1);
        let small_cap = small_map.capacity();
        crate::node_tree::shrink_hash_map_if_oversized(&mut small_map);
        assert_eq!(small_map.capacity(), small_cap);

        let mut warm_map: std::collections::HashMap<i32, i32> =
            std::collections::HashMap::with_capacity(1000);
        let warm_cap = warm_map.capacity();
        for i in 0..(warm_cap / 4) as i32 {
            warm_map.insert(i, i);
        }
        crate::node_tree::shrink_hash_map_if_oversized(&mut warm_map);
        assert_eq!(warm_map.capacity(), warm_cap);
    }

    #[gpui::test]
    fn a_deleted_tag_does_not_stay_a_surface_root_child(cx: &mut TestAppContext) {
        let (store, root) = store_with_root(cx);
        // The child arrives before its parent exists, so the surface root takes it.
        apply(cx, &store, vec![create(2, "View"), insert(2, 77)]);
        apply(
            cx,
            &store,
            vec![create(77, "View"), insert(77, 1), remove(2, 77), delete(2)],
        );
        // The tag is reused, now under a parent the store knows.
        apply(cx, &store, vec![create(2, "View"), insert(2, 77)]);

        let drawn = root.read_with(cx, |root, _| root.root_tags.clone());
        let hit_tested = store.read_with(cx, |store, _| store.tree.borrow().root_tags[&1].clone());
        assert_eq!(drawn, vec![77]);
        assert_eq!(hit_tested, vec![77]);
    }

    fn key_payloads(
        cx: &mut TestAppContext,
        store: &gpui::Entity<ViewStore>,
        event_type: &str,
    ) -> Vec<serde_json::Value> {
        cx.read_entity(store, |store, _| store.host.take_dispatched_events())
            .into_iter()
            .filter(|(_, ty, _)| ty == event_type)
            .map(|(_, _, payload)| payload)
            .collect()
    }

    fn key_up(cx: &mut TestAppContext, window: gpui::AnyWindowHandle, keystroke: gpui::Keystroke) {
        cx.update_window(window, |_, window, app| {
            window.dispatch_event(
                gpui::PlatformInput::KeyUp(gpui::KeyUpEvent { keystroke }),
                app,
            );
        })
        .unwrap();
    }

    fn key_down(
        cx: &mut TestAppContext,
        window: gpui::AnyWindowHandle,
        keystroke: gpui::Keystroke,
    ) {
        cx.update_window(window, |_, window, app| {
            window.dispatch_event(
                gpui::PlatformInput::KeyDown(gpui::KeyDownEvent {
                    keystroke,
                    is_held: false,
                    prefer_character_input: false,
                }),
                app,
            );
        })
        .unwrap();
    }

    #[gpui::test]
    fn unshifted_symbols_without_window_shift_emit_shift_false(cx: &mut TestAppContext) {
        let (store, window) = focused_inner(cx);
        modifiers_changed(cx, window, modifiers(false, false, false, false));
        let _ = key_payloads(cx, &store, "topKeyDown");

        for (symbol, expected_code, expected_key_code) in [
            ("+", "Equal", 61),
            (":", "Semicolon", 59),
            ("{", "BracketLeft", 91),
            ("~", "Backquote", 96),
        ] {
            key_down(
                cx,
                window,
                gpui::Keystroke {
                    key: symbol.to_string(),
                    key_char: None,
                    modifiers: gpui::Modifiers::default(),
                },
            );
            let payloads = key_payloads(cx, &store, "topKeyDown");
            assert_eq!(payloads.len(), 1, "{symbol}: {payloads:?}");
            let event = &payloads[0];
            assert_eq!(event["key"], symbol, "{symbol}: {event}");
            assert_eq!(event["code"], expected_code, "{symbol}: {event}");
            assert_eq!(event["keyCode"], expected_key_code, "{symbol}: {event}");
            assert_eq!(event["shiftKey"], false, "{symbol}: {event}");
        }
    }

    #[gpui::test]
    fn ctrl_tilde_emits_backquote_and_shift_key_with_preceding_modifiers_changed(
        cx: &mut TestAppContext,
    ) {
        let (store, window) = focused_inner(cx);
        modifiers_changed(cx, window, modifiers(true, false, true, false));
        let _ = key_payloads(cx, &store, "topKeyDown");

        press_key(cx, window, "ctrl-~");

        let payloads = key_payloads(cx, &store, "topKeyDown");
        assert_eq!(payloads.len(), 1, "{payloads:?}");
        let event = &payloads[0];
        assert_eq!(event["key"], "~");
        assert_eq!(event["code"], "Backquote");
        assert_eq!(event["keyCode"], 96);
        assert_eq!(event["ctrlKey"], true);
        assert_eq!(event["shiftKey"], true);
    }

    #[gpui::test]
    fn sibling_shifted_punctuation_shortcuts_emit_dom_code_and_shift_key(cx: &mut TestAppContext) {
        let (store, window) = focused_inner(cx);
        modifiers_changed(cx, window, modifiers(false, false, true, true));
        let _ = key_payloads(cx, &store, "topKeyDown");

        for (spec, expected_key, expected_code, expected_meta) in [
            ("cmd-{", "{", "BracketLeft", true),
            ("cmd-}", "}", "BracketRight", true),
            ("cmd-|", "|", "Backslash", true),
            ("?", "?", "Slash", false),
            ("cmd-?", "?", "Slash", true),
        ] {
            press_key(cx, window, spec);
            let payloads = key_payloads(cx, &store, "topKeyDown");
            assert_eq!(payloads.len(), 1, "{spec}: {payloads:?}");
            let event = &payloads[0];
            assert_eq!(event["key"], expected_key, "{spec}: {event}");
            assert_eq!(event["code"], expected_code, "{spec}: {event}");
            assert_eq!(event["shiftKey"], true, "{spec}: {event}");
            assert_eq!(event["metaKey"], expected_meta, "{spec}: {event}");
        }
    }

    #[gpui::test]
    fn non_us_shifted_punctuation_falls_back_to_window_shift_while_letters_do_not(
        cx: &mut TestAppContext,
    ) {
        let (store, window) = focused_inner(cx);
        modifiers_changed(cx, window, modifiers(false, false, true, false));
        let _ = key_payloads(cx, &store, "topKeyDown");

        key_down(
            cx,
            window,
            gpui::Keystroke {
                key: "/".to_string(),
                key_char: None,
                modifiers: gpui::Modifiers::default(),
            },
        );
        let slash = key_payloads(cx, &store, "topKeyDown");
        assert_eq!(slash.len(), 1, "{slash:?}");
        assert_eq!(slash[0]["key"], "/");
        assert_eq!(slash[0]["code"], "Slash");
        assert_eq!(slash[0]["shiftKey"], true);

        key_down(
            cx,
            window,
            gpui::Keystroke {
                key: "a".to_string(),
                key_char: None,
                modifiers: gpui::Modifiers::default(),
            },
        );
        let letter = key_payloads(cx, &store, "topKeyDown");
        assert_eq!(letter.len(), 1, "{letter:?}");
        assert_eq!(letter[0]["key"], "a");
        assert_eq!(letter[0]["code"], "KeyA");
        assert_eq!(letter[0]["shiftKey"], false);
    }

    fn focused_text_input(
        cx: &mut TestAppContext,
    ) -> (gpui::Entity<ViewStore>, gpui::AnyWindowHandle) {
        let (store, _root) = store_with_root(cx);
        let window = cx.read_entity(&store, |store, _| store.window);
        activate(cx, window);
        apply(
            cx,
            &store,
            vec![
                focusable(create(1, "View")),
                insert(1, -1),
                create(2, "TextInput"),
                insert(2, 1),
            ],
        );
        draw(cx, window);
        focus_node(cx, &store, window, 2);
        let _ = key_payloads(cx, &store, "topKeyDown");
        (store, window)
    }

    #[gpui::test]
    fn text_input_ctrl_tilde_reports_shift_and_backquote_on_down_press_and_up(
        cx: &mut TestAppContext,
    ) {
        let (store, window) = focused_text_input(cx);
        modifiers_changed(cx, window, modifiers(true, false, true, false));
        press_key(cx, window, "ctrl-~");
        key_up(cx, window, gpui::Keystroke::parse("ctrl-~").unwrap());

        let events = cx.read_entity(&store, |store, _| store.host.take_dispatched_events());
        let key_down_event = events
            .iter()
            .find(|(_, ty, p)| ty == "topKeyDown" && p["key"] == "~")
            .expect("expected topKeyDown for ~");
        let key_press_event = events
            .iter()
            .find(|(_, ty, p)| ty == "topKeyPress" && p["key"] == "~")
            .expect("expected topKeyPress for ~");
        let key_up_event = events
            .iter()
            .find(|(_, ty, p)| ty == "topKeyUp" && p["key"] == "~")
            .expect("expected topKeyUp for ~");

        for (_, ty, payload) in [key_down_event, key_press_event, key_up_event] {
            assert_eq!(payload["code"], "Backquote", "{ty}: {payload}");
            assert_eq!(payload["keyCode"], 96, "{ty}: {payload}");
            assert_eq!(payload["ctrlKey"], true, "{ty}: {payload}");
            assert_eq!(payload["shiftKey"], true, "{ty}: {payload}");
        }
    }

    #[gpui::test]
    fn backquote_key_up_after_shift_release_reports_shift_false(cx: &mut TestAppContext) {
        let (store, window) = focused_text_input(cx);
        modifiers_changed(cx, window, modifiers(true, false, true, false));
        modifiers_changed(cx, window, modifiers(true, false, false, false));
        let _ = key_payloads(cx, &store, "topKeyUp");

        key_up(cx, window, gpui::Keystroke::parse("ctrl-`").unwrap());
        let up_after_shift = key_payloads(cx, &store, "topKeyUp");
        assert_eq!(up_after_shift.len(), 1, "{up_after_shift:?}");
        assert_eq!(up_after_shift[0]["key"], "`");
        assert_eq!(up_after_shift[0]["code"], "Backquote");
        assert_eq!(up_after_shift[0]["ctrlKey"], true);
        assert_eq!(up_after_shift[0]["shiftKey"], false);
    }

    #[gpui::test]
    fn letter_key_up_ignores_held_window_shift(cx: &mut TestAppContext) {
        let (store, window) = focused_text_input(cx);
        modifiers_changed(cx, window, modifiers(false, false, true, false));
        let _ = key_payloads(cx, &store, "topKeyUp");

        key_up(
            cx,
            window,
            gpui::Keystroke {
                key: "a".to_string(),
                key_char: None,
                modifiers: gpui::Modifiers::default(),
            },
        );
        let letter_up = key_payloads(cx, &store, "topKeyUp");
        assert_eq!(letter_up.len(), 1, "{letter_up:?}");
        assert_eq!(letter_up[0]["key"], "a");
        assert_eq!(letter_up[0]["code"], "KeyA");
        assert_eq!(letter_up[0]["shiftKey"], false);
    }

    #[gpui::test]
    fn unshifted_backquote_and_shifted_letter_stay_unchanged(cx: &mut TestAppContext) {
        let (store, window) = focused_inner(cx);
        let _ = key_payloads(cx, &store, "topKeyDown");

        press_key(cx, window, "ctrl-`");
        let backquote = key_payloads(cx, &store, "topKeyDown");
        assert_eq!(backquote.len(), 1, "{backquote:?}");
        assert_eq!(backquote[0]["key"], "`");
        assert_eq!(backquote[0]["code"], "Backquote");
        assert_eq!(backquote[0]["ctrlKey"], true);
        assert_eq!(backquote[0]["shiftKey"], false);

        press_key(cx, window, "cmd-shift-w");
        let letter = key_payloads(cx, &store, "topKeyDown");
        assert_eq!(letter.len(), 1, "{letter:?}");
        assert_eq!(letter[0]["key"], "W");
        assert_eq!(letter[0]["code"], "KeyW");
        assert_eq!(letter[0]["metaKey"], true);
        assert_eq!(letter[0]["shiftKey"], true);
    }

    #[cfg(not(target_os = "windows"))]
    #[gpui::test]
    fn surface_root_view_paints_initial_background_color_on_frame_zero(cx: &mut TestAppContext) {
        cx.enable_rendering(gpui_platform::cpu_test_rendering());
        let overlay_host = cx.new(|_| OverlayHost::new());
        let window = cx.open_window(gpui::size(px(120.0), px(100.0)), {
            let overlay_host = overlay_host.clone();
            move |_, _| {
                SurfaceRootView::new(1)
                    .with_overlay_host(overlay_host)
                    .with_background_color(Some(0xFF1F_1F1E))
            }
        });
        let root = window.root(cx).expect("surface root exists");
        let any_window: gpui::AnyWindowHandle = window.into();

        assert!(
            cx.read_entity(&root, |root, _| root.root_tags.is_empty()),
            "root_tags must be empty before React's first commit"
        );

        let image = cx
            .update_window(any_window, |_, window, cx| {
                window.draw(cx).clear(cx);
                window.render_to_image()
            })
            .unwrap()
            .expect("render_to_image");
        let check_rgb = |image: &image::RgbaImage, expected: [u8; 3], label: &str| {
            for (x, y) in [(10, 10), (image.width() / 2, image.height() / 2)] {
                let pixel = image.get_pixel(x, y);
                for channel in 0..3 {
                    assert!(
                        pixel[channel].abs_diff(expected[channel]) <= 1,
                        "{label}: pixel ({x},{y}) got {:?}, expected {expected:?}",
                        pixel.0
                    );
                }
            }
        };
        check_rgb(&image, [0x1F, 0x1F, 0x1E], "frame 0 Claude theme");

        let changed = root.update(cx, |root, cx| {
            let changed = root.set_background_color(Some(0xFFFF_FFFF));
            cx.notify();
            changed
        });
        assert!(changed);
        assert!(
            !root.update(cx, |root, _| root.set_background_color(Some(0xFFFF_FFFF))),
            "setting the same background color must report no change"
        );

        let light = cx
            .update_window(any_window, |_, window, cx| {
                window.draw(cx).clear(cx);
                window.render_to_image()
            })
            .unwrap()
            .expect("render_to_image");
        check_rgb(&light, [0xFF, 0xFF, 0xFF], "updated Light theme");
    }

    #[gpui::test]
    fn visible_modal_portal_blurs_focused_background_input_even_without_modal_targets(
        cx: &mut TestAppContext,
    ) {
        crate::builtins::modal::register();
        let (store, _root) = store_with_root(cx);
        let window = cx.read_entity(&store, |store, _| store.window);
        activate(cx, window);

        let mut input = create(1, "TextInput");
        input.view.accessibility_responds_to_interaction = true;
        input.extension_props_json = r#"{"editable":true}"#.into();
        apply(cx, &store, vec![input, insert(1, -1)]);
        draw(cx, window);
        focus_node(cx, &store, window, 1);
        assert_eq!(focused_tag(cx, &store, window), Some(1));
        let _ = cx.read_entity(&store, |s, _| s.host.take_dispatched_events());

        // Mount a visible modal portal with only non-focusable content.
        let mut portal = create(100, "ModalHostView");
        portal.extension_props_json = r#"{"visible":true}"#.into();
        let content = create(101, "View");
        apply(
            cx,
            &store,
            vec![portal, insert_at(100, -1, 1), content, insert(101, 100)],
        );
        draw(cx, window);
        cx.update_window(window, |_, window, app| {
            crate::accessibility::sync_modal_focus(window, app);
        })
        .unwrap();
        draw(cx, window);

        assert_eq!(
            focused_tag(cx, &store, window),
            Some(100),
            "mounting a visible modal portal with no focusable children must move focus onto the modal fallback handle rather than leaving background input focused or dropping focus to None"
        );
        let blur_events = cx.read_entity(&store, |s, _| s.host.take_dispatched_events());
        assert!(
            blur_events
                .iter()
                .any(|(tag, ty, _)| *tag == 1 && ty == "topBlur"),
            "expected topBlur on background TextInput, got {blur_events:?}"
        );

        // A subsequent ModalHostView state/props update (e.g. ModalHostViewState resize)
        // must NOT wipe the portal's fallback FocusHandle or drop Escape delivery.
        let mut portal_update = create(100, "ModalHostView");
        portal_update.kind = MountKind::Update;
        portal_update.props_changed = true;
        portal_update.extension_props_json = r#"{"visible":true}"#.into();
        apply(cx, &store, vec![portal_update]);
        draw(cx, window);
        assert_eq!(
            focused_tag(cx, &store, window),
            Some(100),
            "ModalHostView props/state update must preserve its fallback focus handle"
        );

        // Keystrokes while the modal is open must not reach the blurred background input,
        // yet Escape must still reach ModalHostView's topRequestClose and topKeyDown must
        // stay alive (not dropped because window focus became None).
        press_key(cx, window, "a");
        draw(cx, window);
        let key_targets = key_down_targets(cx, &store);
        assert!(
            !key_targets.contains(&1),
            "blurred background input must not receive keystrokes behind visible modal, got {key_targets:?}"
        );
        assert!(
            !key_targets.is_empty(),
            "topKeyDown must still fire inside modal so KeyboardRoot stays alive"
        );
        let _ = cx.read_entity(&store, |s, _| s.host.take_dispatched_events());
        press_key(cx, window, "escape");
        draw(cx, window);
        let esc_events = cx.read_entity(&store, |s, _| s.host.take_dispatched_events());
        assert!(
            esc_events
                .iter()
                .any(|(tag, ty, _)| *tag == 100 && ty == "topRequestClose"),
            "Escape inside a visible modal portal with no tab-stoppable children must still dispatch topRequestClose, got {esc_events:?}"
        );
        assert!(
            esc_events.iter().any(|(_, ty, _)| ty == "topKeyDown"),
            "Escape inside a visible modal portal must still dispatch topKeyDown, got {esc_events:?}"
        );

        // Closing the modal restores focus to the background input.
        apply(cx, &store, vec![remove(100, -1), delete(101), delete(100)]);
        draw(cx, window);
        cx.update_window(window, |_, window, app| {
            crate::accessibility::sync_modal_focus(window, app);
        })
        .unwrap();
        draw(cx, window);
        assert_eq!(
            focused_tag(cx, &store, window),
            Some(1),
            "closing modal must restore focus to background TextInput"
        );

        // A modal portal whose only focusable descendant has tabIndex={-1} prefers that
        // programmatic container over the portal fallback while keeping Escape working.
        let mut portal2 = create(200, "ModalHostView");
        portal2.extension_props_json = r#"{"visible":true}"#.into();
        let mut panel = create(201, "View");
        panel.view.accessibility_responds_to_interaction = true;
        panel.view.has_tab_index = true;
        panel.view.tab_index = -1;
        apply(
            cx,
            &store,
            vec![portal2, insert_at(200, -1, 1), panel, insert(201, 200)],
        );
        draw(cx, window);
        cx.update_window(window, |_, window, app| {
            crate::accessibility::sync_modal_focus(window, app);
        })
        .unwrap();
        draw(cx, window);
        assert_eq!(
            focused_tag(cx, &store, window),
            Some(201),
            "modal with a tabIndex={{-1}} descendant must focus that descendant"
        );
        let _ = cx.read_entity(&store, |s, _| s.host.take_dispatched_events());
        press_key(cx, window, "escape");
        draw(cx, window);
        let esc_events2 = cx.read_entity(&store, |s, _| s.host.take_dispatched_events());
        assert!(
            esc_events2
                .iter()
                .any(|(tag, ty, _)| *tag == 200 && ty == "topRequestClose"),
            "Escape from tabIndex={{-1}} modal child must bubble to ModalHostView topRequestClose, got {esc_events2:?}"
        );
        apply(cx, &store, vec![remove(200, -1), delete(201), delete(200)]);
        draw(cx, window);
        cx.update_window(window, |_, window, app| {
            crate::accessibility::sync_modal_focus(window, app);
        })
        .unwrap();
        draw(cx, window);
        // A modal whose fallback handle was focused while a focusable child had not
        // yet initialized must upgrade to that child on the next sync_modal_focus retry.
        let mut portal3 = create(300, "ModalHostView");
        portal3.extension_props_json = r#"{"visible":true}"#.into();
        apply(cx, &store, vec![portal3, insert_at(300, -1, 1)]);
        draw(cx, window);
        // Add an uninitialized focusable child BEFORE syncing modal focus, so Frame 1
        // focuses the portal fallback while scheduling a retry for the child.
        apply(
            cx,
            &store,
            vec![focusable_button(create(301, "View")), insert(301, 300)],
        );
        cx.update_window(window, |_, window, app| {
            crate::accessibility::sync_modal_focus(window, app);
        })
        .unwrap();
        draw(cx, window);
        // Now 301 has rendered its FocusHandle; retry must upgrade focus from 300 to 301.
        cx.update_window(window, |_, window, app| {
            crate::accessibility::sync_modal_focus(window, app);
        })
        .unwrap();
        draw(cx, window);
        assert_eq!(
            focused_tag(cx, &store, window),
            Some(301),
            "modal fallback handle must yield to a newly initialized focusable modal child"
        );
        apply(cx, &store, vec![remove(300, -1), delete(301), delete(300)]);
        draw(cx, window);
        cx.update_window(window, |_, window, app| {
            crate::accessibility::sync_modal_focus(window, app);
        })
        .unwrap();
        draw(cx, window);
        assert_eq!(focused_tag(cx, &store, window), Some(1));
    }

    #[gpui::test]
    fn tab_index_controls_programmatic_focus_and_tab_traversal(cx: &mut TestAppContext) {
        let (store, _root) = store_with_root(cx);
        let window = cx.read_entity(&store, |store, _| store.window);
        activate(cx, window);

        // Node 1: plain View with tabIndex={0} (focusable prop false) -> focusable & Tab stop.
        let mut tab_zero = create(1, "View");
        tab_zero.view.accessibility_responds_to_interaction = true;
        tab_zero.view.has_tab_index = true;
        tab_zero.view.tab_index = 0;

        // Node 2: button with tabIndex={-1} -> programmatically focusable, excluded from Tab.
        let mut tab_neg = focusable_button(create(2, "View"));
        tab_neg.view.has_tab_index = true;
        tab_neg.view.tab_index = -1;

        // Node 3: TextInput with tabIndex={-1} -> programmatically focusable, excluded from Tab.
        let mut input_neg = create(3, "TextInput");
        input_neg.view.accessibility_responds_to_interaction = true;
        input_neg.view.has_tab_index = true;
        input_neg.view.tab_index = -1;
        input_neg.extension_props_json = r#"{"editable":true}"#.into();

        // Node 4: normal focusable button (tabIndex unset) -> Tab stop.
        let btn_default = focusable_button(create(4, "View"));

        apply(
            cx,
            &store,
            vec![
                tab_zero,
                insert(1, -1),
                tab_neg,
                insert_at(2, -1, 1),
                input_neg,
                insert_at(3, -1, 2),
                btn_default,
                insert_at(4, -1, 3),
            ],
        );
        draw(cx, window);

        // Tab traversal must visit only nodes 1 and 4 (skipping tabIndex={-1} nodes 2 and 3).
        assert_eq!(tab_order(cx, &store, window, false, 3), vec![1, 4, 1]);
        assert_eq!(tab_order(cx, &store, window, true, 3), vec![4, 1, 4]);

        // Programmatic focus still works on tabIndex={-1} views and TextInputs.
        let _ = key_down_targets(cx, &store);
        focus_node(cx, &store, window, 2);
        assert_eq!(focused_tag(cx, &store, window), Some(2));
        press_key(cx, window, "a");
        assert_eq!(key_down_targets(cx, &store), vec![2]);

        focus_node(cx, &store, window, 3);
        assert_eq!(focused_tag(cx, &store, window), Some(3));

        // Dynamically changing node 2 from tabIndex={-1} to tabIndex={0} adds it to Tab order.
        let mut promote = focusable_button(create(2, "View"));
        promote.kind = MountKind::Update;
        promote.view.has_tab_index = true;
        promote.view.tab_index = 0;
        apply(cx, &store, vec![promote]);
        draw(cx, window);
        assert_eq!(tab_order(cx, &store, window, false, 3), vec![1, 2, 4]);
    }

    #[gpui::test]
    fn focus_events_report_focus_visible_for_keyboard_and_pointer_across_views_and_inputs(
        cx: &mut TestAppContext,
    ) {
        let (store, _root) = store_with_root(cx);
        let window = cx.read_entity(&store, |store, _| store.window);
        activate(cx, window);

        let mut btn = focusable_button(create(1, "View"));
        btn.frame = rn_gpui_sys::ffi::RectF {
            x: 0.0,
            y: 0.0,
            w: 100.0,
            h: 40.0,
        };
        let mut input = create(2, "TextInput");
        input.frame = rn_gpui_sys::ffi::RectF {
            x: 0.0,
            y: 50.0,
            w: 100.0,
            h: 40.0,
        };
        input.view.accessibility_responds_to_interaction = true;
        input.extension_props_json = r#"{"editable":true}"#.into();
        apply(
            cx,
            &store,
            vec![btn, insert(1, -1), input, insert_at(2, -1, 1)],
        );
        draw(cx, window);
        focus_node(cx, &store, window, 1);
        let _ = cx.read_entity(&store, |s, _| s.host.take_dispatched_events());

        // Keyboard Tab into TextInput 2 -> topFocus { focusVisible: true }.
        press_key(cx, window, "tab");
        draw(cx, window);
        assert_eq!(focused_tag(cx, &store, window), Some(2));
        let ev2 = cx.read_entity(&store, |s, _| s.host.take_dispatched_events());
        assert!(
            ev2.iter().any(|(tag, ty, payload)| *tag == 2
                && ty == "topFocus"
                && payload["focusVisible"] == true),
            "Tab to TextInput must emit topFocus with focusVisible: true, got {ev2:?}"
        );

        // Keyboard Tab into button 1 -> focus { focusVisible: true }.
        press_key(cx, window, "tab");
        draw(cx, window);
        assert_eq!(focused_tag(cx, &store, window), Some(1));
        let ev1 = cx.read_entity(&store, |s, _| s.host.take_dispatched_events());
        assert!(
            ev1.iter().any(|(tag, ty, payload)| *tag == 1
                && ty == "focus"
                && payload["focusVisible"] == true),
            "Tab to View must emit focusVisible: true, got {ev1:?}"
        );

        // Pointer click on TextInput 2 -> topFocus { focusVisible: false }.
        cx.update_window(window, |_, window, app| {
            window.dispatch_event(
                gpui::PlatformInput::MouseDown(gpui::MouseDownEvent {
                    button: gpui::MouseButton::Left,
                    position: gpui::point(px(20.0), px(70.0)),
                    click_count: 1,
                    ..Default::default()
                }),
                app,
            );
        })
        .unwrap();
        draw(cx, window);
        assert_eq!(focused_tag(cx, &store, window), Some(2));
        let ev4 = cx.read_entity(&store, |s, _| s.host.take_dispatched_events());
        assert!(
            ev4.iter().any(|(tag, ty, payload)| *tag == 2
                && ty == "topFocus"
                && payload["focusVisible"] == false),
            "Pointer click on TextInput must emit topFocus with focusVisible: false, got {ev4:?}"
        );

        // Pointer click on button 1 -> focus { focusVisible: false }.
        cx.update_window(window, |_, window, app| {
            window.dispatch_event(
                gpui::PlatformInput::MouseDown(gpui::MouseDownEvent {
                    button: gpui::MouseButton::Left,
                    position: gpui::point(px(20.0), px(20.0)),
                    click_count: 1,
                    ..Default::default()
                }),
                app,
            );
        })
        .unwrap();
        draw(cx, window);
        assert_eq!(focused_tag(cx, &store, window), Some(1));
        let ev3 = cx.read_entity(&store, |s, _| s.host.take_dispatched_events());
        assert!(
            ev3.iter().any(|(tag, ty, payload)| *tag == 1
                && ty == "focus"
                && payload["focusVisible"] == false),
            "Pointer click on View must emit focusVisible: false, got {ev3:?}"
        );
    }

    #[gpui::test]
    fn focus_mirror_key_path_restore_guards_cleanup_and_multi_window_isolation(
        cx: &mut TestAppContext,
    ) {
        let (store, _root) = store_with_root(cx);
        let window = cx.read_entity(&store, |store, _| store.window);
        activate(cx, window);

        cx.update(|app| {
            let mut windows = crate::desktop::windows::DesktopWindows::new();
            windows.adopt(
                crate::desktop::windows::MAIN_WINDOW_KEY,
                window,
                1,
                "App".into(),
                serde_json::json!({}),
                crate::desktop::windows::WindowRole::Main,
            );
            app.set_global(crate::desktop::windows::DesktopWindowsGlobal(windows));
            crate::focus_restore::register_window(
                crate::desktop::windows::MAIN_WINDOW_KEY,
                window.window_id(),
                app,
            );
        });

        apply(
            cx,
            &store,
            vec![
                create(50, "View"),
                insert(50, -1),
                focusable_button(create(1, "View")),
                insert(1, 50),
                focusable_button(create(2, "View")),
                insert_at(2, -1, 1),
            ],
        );
        draw(cx, window);

        // Tab from button 2 to button 1 (focus_visible == true) and capture via window key.
        focus_node(cx, &store, window, 2);
        press_key(cx, window, "tab");
        draw(cx, window);
        assert_eq!(focused_tag(cx, &store, window), Some(1));
        assert!(focus_ring_shown(cx, &store, window, 1));
        let saved_keyboard = cx
            .update(|app| {
                crate::focus_restore::save_focus_for_key_in(
                    app,
                    crate::desktop::windows::MAIN_WINDOW_KEY,
                    false,
                )
            })
            .snapshot
            .expect("focused button 1 must be captured via FocusMirror key path");
        assert_eq!(saved_keyboard.tag, 1);
        assert!(saved_keyboard.focus_visible);

        // Move focus away to button 2 (pointer modality -> focus_visible == false).
        move_mouse(cx, window);
        cx.update_window(window, |_, window, app| {
            crate::focus_modality::clear_keyboard_navigation(window, app);
        })
        .unwrap();
        focus_node(cx, &store, window, 2);
        assert!(!focus_ring_shown(cx, &store, window, 2));
        let saved_pointer = cx
            .update(|app| {
                crate::focus_restore::save_focus_for_key_in(
                    app,
                    crate::desktop::windows::MAIN_WINDOW_KEY,
                    false,
                )
            })
            .snapshot
            .expect("focused button 2 must be captured");
        assert_eq!(saved_pointer.tag, 2);
        assert!(!saved_pointer.focus_visible);

        // Restoring button 1 preserves focus_visible == true.
        let restored = cx
            .update_window(window, |_, window, app| {
                crate::focus_restore::restore_focus_in_window(window, saved_keyboard, app)
            })
            .unwrap();
        draw(cx, window);
        assert!(restored);
        assert_eq!(focused_tag(cx, &store, window), Some(1));
        assert!(focus_ring_shown(cx, &store, window, 1));

        // Restoring button 2 preserves focus_visible == false.
        let restored_pointer = cx
            .update_window(window, |_, window, app| {
                crate::focus_restore::restore_focus_in_window(window, saved_pointer, app)
            })
            .unwrap();
        draw(cx, window);
        assert!(restored_pointer);
        assert_eq!(focused_tag(cx, &store, window), Some(2));
        assert!(!focus_ring_shown(cx, &store, window, 2));

        // Clearing focusable on the focused node clears its FocusMirror snapshot immediately.
        let mut unfocusable = create(2, "View");
        unfocusable.kind = MountKind::Update;
        unfocusable.view.focusable = false;
        apply(cx, &store, vec![unfocusable]);
        assert_eq!(
            cx.update(|app| {
                crate::focus_restore::save_focus_for_key_in(
                    app,
                    crate::desktop::windows::MAIN_WINDOW_KEY,
                    false,
                )
            })
            .snapshot,
            None,
            "turning focusable off must clear stale snapshot from FocusMirror"
        );
        // Re-enable button 2, focus it, then MountKind::Delete must clear FocusMirror even before draw.
        let mut refocusable = focusable_button(create(2, "View"));
        refocusable.kind = MountKind::Update;
        apply(cx, &store, vec![refocusable]);
        draw(cx, window);
        focus_node(cx, &store, window, 2);
        let saved_before_delete = cx
            .update(|app| {
                crate::focus_restore::save_focus_for_key_in(
                    app,
                    crate::desktop::windows::MAIN_WINDOW_KEY,
                    false,
                )
            })
            .snapshot
            .expect("focused button 2 snapshot before delete");
        apply(cx, &store, vec![remove(2, -1), delete(2)]);
        assert_eq!(
            cx.update(|app| {
                crate::focus_restore::save_focus_for_key_in(
                    app,
                    crate::desktop::windows::MAIN_WINDOW_KEY,
                    false,
                )
            })
            .snapshot,
            None,
            "MountKind::Delete must clear stale snapshot from FocusMirror"
        );

        // Recreating a brand new view reusing tag 2 has a different focus_instance_id and must reject restore.
        apply(
            cx,
            &store,
            vec![focusable_button(create(2, "View")), insert_at(2, -1, 1)],
        );
        draw(cx, window);
        let restored_reused_tag = cx
            .update_window(window, |_, window, app| {
                crate::focus_restore::restore_focus_in_window(window, saved_before_delete, app)
            })
            .unwrap();
        assert!(
            !restored_reused_tag,
            "reused tag with a new focus_instance_id must not match old SavedFocusSnapshot"
        );

        // Hiding ancestor 50 (display: none) must reject restoring descendant button 1.
        let mut hide_parent = create(50, "View");
        hide_parent.kind = MountKind::Update;
        hide_parent.view.display_none = true;
        apply(cx, &store, vec![hide_parent]);
        draw(cx, window);
        let restored_hidden_ancestor = cx
            .update_window(window, |_, window, app| {
                crate::focus_restore::restore_focus_in_window(window, saved_keyboard, app)
            })
            .unwrap();
        assert!(
            !restored_hidden_ancestor,
            "node inside a display:none ancestor must not be restorable"
        );
        let mut show_parent = create(50, "View");
        show_parent.kind = MountKind::Update;
        show_parent.view.display_none = false;
        apply(cx, &store, vec![show_parent]);
        draw(cx, window);

        // Active modal in this window blocks restoring background button 1.
        let mut modal = create(100, "View");
        modal.view.accessibility_modal = true;
        apply(
            cx,
            &store,
            vec![
                modal,
                insert_at(100, -1, 2),
                focusable_button(create(101, "View")),
                insert(101, 100),
            ],
        );
        draw(cx, window);
        cx.update_window(window, |_, window, app| {
            crate::accessibility::sync_modal_focus(window, app);
        })
        .unwrap();
        draw(cx, window);
        let restored_behind_modal = cx
            .update_window(window, |_, window, app| {
                crate::focus_restore::restore_focus_in_window(window, saved_keyboard, app)
            })
            .unwrap();
        assert!(
            !restored_behind_modal,
            "restore_focus_in_window must reject targets behind an active modal in the same window"
        );
        apply(cx, &store, vec![remove(100, -1), delete(101), delete(100)]);
        draw(cx, window);
        cx.update_window(window, |_, window, app| {
            crate::accessibility::sync_modal_focus(window, app);
        })
        .unwrap();
        draw(cx, window);

        // Open a second window (surface 3) with its own modal and button:
        // (1) Window B's modal must NOT block restore in Window A;
        // (2) Window A must reject restoring a snapshot whose node belongs to Window B;
        // (3) surface_stopped(3) must clear Window B's focus snapshot without touching Window A.
        let window_b: gpui::AnyWindowHandle = cx
            .open_window(gpui::size(px(200.0), px(100.0)), |_, _| {
                SurfaceRootView::new(3)
            })
            .into();
        let root_b = window_b
            .downcast::<SurfaceRootView>()
            .unwrap()
            .root(cx)
            .expect("surface 3 root");
        store.update(cx, |s, _| {
            s.register_window(3, window_b);
            s.register_root(3, root_b);
        });
        cx.update(|app| {
            app.global_mut::<crate::desktop::windows::DesktopWindowsGlobal>()
                .0
                .adopt(
                    2,
                    window_b,
                    3,
                    "Secondary".into(),
                    serde_json::json!({}),
                    crate::desktop::windows::WindowRole::Secondary,
                );
            crate::focus_restore::register_window(2, window_b.window_id(), app);
        });
        activate(cx, window_b);
        let mut modal_b = create(302, "View");
        modal_b.view.accessibility_modal = true;
        store.update(cx, |s, cx| {
            s.apply_batch(
                MountBatch {
                    surface_id: 3,
                    content_width: 0.0,
                    content_height: 0.0,
                    has_content_size: false,
                    ops: vec![
                        create(300, "View"),
                        insert(300, -1),
                        focusable_button(create(301, "View")),
                        insert(301, 300),
                        modal_b,
                        insert_at(302, 300, 1),
                        focusable_button(create(303, "View")),
                        insert(303, 302),
                    ],
                },
                cx,
            );
        });
        draw(cx, window_b);
        cx.update_window(window_b, |_, window, app| {
            crate::accessibility::sync_modal_focus(window, app);
        })
        .unwrap();
        draw(cx, window_b);
        let saved_b = cx
            .update(|app| crate::focus_restore::save_focus_for_key_in(app, 2, false))
            .snapshot
            .expect("focused button 303 in window B must be captured");
        assert_eq!(saved_b.tag, 303);

        // Window A must still restore its own button 1 even while Window B has an active modal.
        activate(cx, window);
        let restored_a_during_b_modal = cx
            .update_window(window, |_, window, app| {
                crate::focus_restore::restore_focus_in_window(window, saved_keyboard, app)
            })
            .unwrap();
        draw(cx, window);
        assert!(
            restored_a_during_b_modal,
            "an active modal in Window B must not block focus restore in Window A"
        );
        // Window A must reject restoring Window B's snapshot.
        let restored_cross_window = cx
            .update_window(window, |_, window, app| {
                crate::focus_restore::restore_focus_in_window(window, saved_b, app)
            })
            .unwrap();
        assert!(
            !restored_cross_window,
            "restore_focus_in_window must reject a node owned by another window"
        );

        // Stopping surface 3 clears Window B's mirror entry while preserving Window A's.
        store.update(cx, |s, cx| s.surface_stopped(3, cx));
        assert_eq!(
            cx.update(|app| crate::focus_restore::save_focus_for_key_in(app, 2, false))
                .snapshot,
            None,
            "stop_surface must clear focus snapshots for stopped surface nodes"
        );
        assert_eq!(
            cx.update(|app| {
                crate::focus_restore::save_focus_for_key_in(
                    app,
                    crate::desktop::windows::MAIN_WINDOW_KEY,
                    false,
                )
            })
            .snapshot
            .map(|s| s.tag),
            Some(1),
            "stop_surface(3) must not clear Window A's focus snapshot"
        );
    }

    #[gpui::test]
    fn modal_focus_stack_nested_modals_js_claim_and_guards(cx: &mut TestAppContext) {
        let (store, _root) = store_with_root(cx);
        let window = cx.read_entity(&store, |store, _| store.window);
        activate(cx, window);

        cx.update(|app| {
            let mut windows = crate::desktop::windows::DesktopWindows::new();
            windows.adopt(
                crate::desktop::windows::MAIN_WINDOW_KEY,
                window,
                1,
                "App".into(),
                serde_json::json!({}),
                crate::desktop::windows::WindowRole::Main,
            );
            app.set_global(crate::desktop::windows::DesktopWindowsGlobal(windows));
            crate::focus_restore::register_window(
                crate::desktop::windows::MAIN_WINDOW_KEY,
                window.window_id(),
                app,
            );
        });

        apply(
            cx,
            &store,
            vec![
                focusable_button(create(1, "View")),
                insert(1, -1),
                focusable_button(create(2, "View")),
                insert_at(2, -1, 1),
            ],
        );
        draw(cx, window);
        focus_node(cx, &store, window, 1);

        let open_modal = |cx: &mut TestAppContext, modal_tag: i32, btn_tag: i32, idx: i32| {
            let mut modal = create(modal_tag, "View");
            modal.view.accessibility_modal = true;
            apply(
                cx,
                &store,
                vec![
                    modal,
                    insert_at(modal_tag, -1, idx),
                    focusable_button(create(btn_tag, "View")),
                    insert(btn_tag, modal_tag),
                ],
            );
            draw(cx, window);
            cx.update_window(window, |_, window, app| {
                crate::accessibility::sync_modal_focus(window, app);
            })
            .unwrap();
            draw(cx, window);
        };
        let close_modal = |cx: &mut TestAppContext, modal_tag: i32, btn_tag: i32| {
            apply(
                cx,
                &store,
                vec![remove(modal_tag, -1), delete(btn_tag), delete(modal_tag)],
            );
            draw(cx, window);
            cx.update_window(window, |_, window, app| {
                crate::accessibility::sync_modal_focus(window, app);
            })
            .unwrap();
            draw(cx, window);
        };

        // 1. Nested plain modals restore in LIFO order: 1 -> 11 -> 21 -> 11 -> 1.
        open_modal(cx, 10, 11, 2);
        assert_eq!(focused_tag(cx, &store, window), Some(11));
        open_modal(cx, 20, 21, 3);
        assert_eq!(focused_tag(cx, &store, window), Some(21));
        close_modal(cx, 20, 21);
        assert_eq!(
            focused_tag(cx, &store, window),
            Some(11),
            "closing inner modal must restore focus to outer modal's focused view"
        );
        close_modal(cx, 10, 11);
        assert_eq!(
            focused_tag(cx, &store, window),
            Some(1),
            "closing outer modal must restore focus to the pre-modal opener"
        );

        // 2. If focus moves outside the modal before close, closing must NOT overwrite it.
        open_modal(cx, 10, 11, 2);
        assert_eq!(focused_tag(cx, &store, window), Some(11));
        focus_node(cx, &store, window, 2);
        assert_eq!(focused_tag(cx, &store, window), Some(2));
        close_modal(cx, 10, 11);
        assert_eq!(
            focused_tag(cx, &store, window),
            Some(2),
            "closing a modal after focus already moved outside must not clobber the new focus target"
        );

        // 3. JS saveFocus({ takeModalRestore: true }) claims restoration for the next modal
        //    without blocking a nested plain modal from restoring to the outer modal.
        focus_node(cx, &store, window, 1);
        let capture = cx.update(|app| {
            crate::focus_restore::save_focus_for_key_in(
                app,
                crate::desktop::windows::MAIN_WINDOW_KEY,
                true,
            )
        });
        let saved = capture.snapshot.expect("opener 1 captured");
        assert!(capture.claim_id.is_some());

        open_modal(cx, 10, 11, 2);
        assert_eq!(focused_tag(cx, &store, window), Some(11));

        // Nested plain modal B inside JS-claimed modal A still auto-restores 11 on close!
        open_modal(cx, 20, 21, 3);
        assert_eq!(focused_tag(cx, &store, window), Some(21));
        close_modal(cx, 20, 21);
        assert_eq!(focused_tag(cx, &store, window), Some(11));

        // Closing JS-claimed modal A must NOT auto-restore button 1 (JS owns restoration).
        close_modal(cx, 10, 11);
        assert_ne!(
            focused_tag(cx, &store, window),
            Some(1),
            "JS-claimed modal close must not auto-restore behind JS's back"
        );
        // JS calling restore_focus_in_window restores button 1 cleanly.
        let restored = cx
            .update_window(window, |_, window, app| {
                crate::focus_restore::restore_focus_in_window(window, saved, app)
            })
            .unwrap();
        draw(cx, window);
        assert!(restored);
        assert_eq!(focused_tag(cx, &store, window), Some(1));

        // 4. Same-commit JS modal-close restore: unmounting a JS-claimed modal and
        //    calling desktop::windows::restore_focus BEFORE on_next_frame(sync_modal_focus)
        //    must flush modal focus state and restore immediately rather than returning false.
        let same_commit = cx.update(|app| {
            crate::focus_restore::save_focus_for_key_in(
                app,
                crate::desktop::windows::MAIN_WINDOW_KEY,
                true,
            )
        });
        let saved_same_commit = same_commit.snapshot.expect("opener 1 captured");
        open_modal(cx, 10, 11, 2);
        assert_eq!(focused_tag(cx, &store, window), Some(11));
        // Unmount modal WITHOUT calling sync_modal_focus first (simulates useLayoutEffect cleanup).
        apply(cx, &store, vec![remove(10, -1), delete(11), delete(10)]);
        let restored_same_commit = cx.update(|app| {
            crate::desktop::windows::restore_focus(
                app,
                crate::desktop::windows::MAIN_WINDOW_KEY,
                saved_same_commit,
            )
        });
        draw(cx, window);
        assert!(
            restored_same_commit,
            "desktop::windows::restore_focus on the same commit as modal unmount must flush modal focus state and succeed"
        );
        assert_eq!(focused_tag(cx, &store, window), Some(1));

        // 4b. React useLayoutEffect cleanup ordering: windowRestoreFocus arrives on main
        //     BEFORE Fabric's completeRoot sends the modal-unmount MountBatch.
        //     restore_focus_with_claim parks on the claimed ModalEntry and resolves true
        //     as soon as the unmount batch arrives.
        let layout_capture = cx.update(|app| {
            crate::focus_restore::save_focus_for_key_in(
                app,
                crate::desktop::windows::MAIN_WINDOW_KEY,
                true,
            )
        });
        let saved_layout = layout_capture.snapshot.expect("opener 1 captured");
        let layout_claim = layout_capture.claim_id;
        open_modal(cx, 10, 11, 2);
        assert_eq!(focused_tag(cx, &store, window), Some(11));
        let (tx, mut rx) = futures::channel::oneshot::channel();
        cx.update(|app| {
            crate::desktop::windows::restore_focus_with_claim(
                app,
                crate::desktop::windows::MAIN_WINDOW_KEY,
                saved_layout,
                layout_claim,
                tx,
            );
        });
        assert_eq!(
            rx.try_recv().unwrap(),
            None,
            "restore must wait while claimed modal is still mounted"
        );
        apply(cx, &store, vec![remove(10, -1), delete(11), delete(10)]);
        cx.run_until_parked();
        draw(cx, window);
        assert_eq!(
            rx.try_recv().unwrap(),
            Some(true),
            "claimed modal unmount must resolve parked restore_focus_with_claim with true"
        );
        assert_eq!(focused_tag(cx, &store, window), Some(1));

        // 5. Discarding a claim before mounting a plain modal leaves plain modal auto-restore intact.
        let discarded = cx.update(|app| {
            crate::focus_restore::save_focus_for_key_in(
                app,
                crate::desktop::windows::MAIN_WINDOW_KEY,
                true,
            )
        });
        cx.update(|app| {
            crate::focus_restore::discard_saved_focus_in(
                app,
                crate::desktop::windows::MAIN_WINDOW_KEY,
                discarded.claim_id.unwrap(),
            );
        });
        open_modal(cx, 10, 11, 2);
        assert_eq!(focused_tag(cx, &store, window), Some(11));
        close_modal(cx, 10, 11);
        assert_eq!(
            focused_tag(cx, &store, window),
            Some(1),
            "discarding a claim before modal mount must leave plain modal auto-restore intact"
        );
    }

    #[gpui::test]
    fn key_activation_narrows_composite_roles_and_rust_suppression_tokens_compose_and_clean_up(
        cx: &mut TestAppContext,
    ) {
        let (store, _root) = store_with_root(cx);
        let window = cx.read_entity(&store, |store, _| store.window);
        let window_id = window.window_id();
        activate(cx, window);

        let mut plain_accessible = create(1, "View");
        plain_accessible.view.focusable = true;
        plain_accessible.view.accessible = true;
        plain_accessible.view.accessibility_responds_to_interaction = true;

        let mut button = focusable_button(create(2, "View"));
        button.view.accessibility_role = "button".into();

        let mut menu_item = create(3, "View");
        menu_item.view.focusable = true;
        menu_item.view.accessible = true;
        menu_item.view.accessibility_role = "menuitem".into();
        menu_item.view.accessibility_responds_to_interaction = true;

        let mut listbox_option = create(4, "View");
        listbox_option.view.focusable = true;
        listbox_option.view.accessible = true;
        listbox_option.view.accessibility_role = "option".into();
        listbox_option.view.accessibility_responds_to_interaction = true;

        apply(
            cx,
            &store,
            vec![
                plain_accessible,
                insert(1, -1),
                button,
                insert_at(2, -1, 1),
                menu_item,
                insert_at(3, -1, 2),
                listbox_option,
                insert_at(4, -1, 3),
            ],
        );
        draw(cx, window);

        let take_counts = |cx: &mut TestAppContext, target: i32| {
            let events = cx.read_entity(&store, |s, _| s.host.take_dispatched_events());
            let clicks = events
                .iter()
                .filter(|(tag, ty, _)| *tag == target && ty == "click")
                .count();
            let keydowns = events
                .iter()
                .filter(|(tag, ty, _)| *tag == target && ty == "topKeyDown")
                .count();
            (clicks, keydowns)
        };

        // Plain accessible View (no role) and explicit role="button" synthesize click on Enter/Space.
        focus_node(cx, &store, window, 1);
        let _ = cx.read_entity(&store, |s, _| s.host.take_dispatched_events());
        press_key(cx, window, "enter");
        assert_eq!(take_counts(cx, 1), (1, 1));
        press_key(cx, window, "space");
        assert_eq!(take_counts(cx, 1), (1, 1));

        // Composite roles (menuitem, option) must NOT synthesize click on Enter/Space even with accessible=true.
        focus_node(cx, &store, window, 3);
        let _ = cx.read_entity(&store, |s, _| s.host.take_dispatched_events());
        press_key(cx, window, "enter");
        assert_eq!(take_counts(cx, 3), (0, 1));
        press_key(cx, window, "space");
        assert_eq!(take_counts(cx, 3), (0, 1));

        focus_node(cx, &store, window, 4);
        let _ = cx.read_entity(&store, |s, _| s.host.take_dispatched_events());
        press_key(cx, window, "enter");
        assert_eq!(take_counts(cx, 4), (0, 1));
        press_key(cx, window, "space");
        assert_eq!(take_counts(cx, 4), (0, 1));

        // Overlapping Rust-owned suppression tokens compose independently on button 2 and clean up on forget_window.
        focus_node(cx, &store, window, 2);
        let _ = cx.read_entity(&store, |s, _| s.host.take_dispatched_events());
        press_key(cx, window, "enter");
        assert_eq!(take_counts(cx, 2), (1, 1));

        cx.update_window(window, |_, _, app| {
            crate::focus_modality::add_key_suppression(
                window_id,
                10,
                crate::focus_modality::KeySuppression {
                    enter_activation: true,
                    ..Default::default()
                },
                app,
            );
            crate::focus_modality::add_key_suppression(
                window_id,
                11,
                crate::focus_modality::KeySuppression {
                    enter_activation: true,
                    space_activation: true,
                    ..Default::default()
                },
                app,
            );
        })
        .unwrap();
        press_key(cx, window, "enter");
        assert_eq!(take_counts(cx, 2), (0, 1));
        press_key(cx, window, "space");
        assert_eq!(take_counts(cx, 2), (0, 1));

        // Removing token 10 leaves token 11 suppressing both Enter and Space.
        cx.update_window(window, |_, _, app| {
            crate::focus_modality::remove_key_suppression(window_id, 10, app);
        })
        .unwrap();
        press_key(cx, window, "enter");
        assert_eq!(take_counts(cx, 2), (0, 1));
        press_key(cx, window, "space");
        assert_eq!(take_counts(cx, 2), (0, 1));

        // forget_window clears all remaining tokens cleanly.
        cx.update_window(window, |_, _, app| {
            crate::focus_modality::forget_window(window_id, app);
        })
        .unwrap();
        press_key(cx, window, "enter");
        assert_eq!(take_counts(cx, 2), (1, 1));
        press_key(cx, window, "space");
        assert_eq!(take_counts(cx, 2), (1, 1));
    }

    #[gpui::test]
    fn deliberate_blur_still_delivers_top_key_down_and_tab_to_window(cx: &mut TestAppContext) {
        let shortcut = if cfg!(target_os = "macos") {
            "cmd-k"
        } else {
            "ctrl-k"
        };
        let (store, window) = focused_inner(cx);
        let (tree, focus_registry) = cx.read_entity(&store, |store, _| {
            (store.tree.clone(), store.focus_registry.downgrade())
        });
        let window_id = window.window_id();

        cx.update_window(window, |_, window, app| {
            crate::node_view::apply_text_input_focus_command_by_tag(
                &tree,
                &focus_registry,
                2,
                false,
                window,
                app,
            );
        })
        .unwrap();
        draw(cx, window);
        draw(cx, window);
        assert_eq!(focused_tag(cx, &store, window), None);
        let _ = cx.read_entity(&store, |s, _| s.host.take_dispatched_events());

        press_key(cx, window, shortcut);
        assert_eq!(
            key_down_targets(cx, &store),
            vec![1],
            "shortcut while unfocused after deliberate blur must dispatch topKeyDown to root RN child"
        );
        assert_eq!(
            focused_tag(cx, &store, window),
            None,
            "dispatching an unfocused shortcut must not restore or steal focus"
        );

        cx.update_window(window, |_, window, app| {
            window.dispatch_event(
                gpui::PlatformInput::KeyUp(gpui::KeyUpEvent {
                    keystroke: gpui::Keystroke::parse(shortcut).unwrap(),
                }),
                app,
            );
        })
        .unwrap();
        let up_targets: Vec<i32> = cx
            .read_entity(&store, |s, _| s.host.take_dispatched_events())
            .into_iter()
            .filter(|(_, ty, _)| ty == "topKeyUp")
            .map(|(tag, _, _)| tag)
            .collect();
        assert_eq!(
            up_targets,
            vec![1],
            "key up while unfocused must dispatch topKeyUp to root RN child"
        );

        // Suppressed Tab does not advance focus even when unfocused.
        cx.update_window(window, |_, _, app| {
            crate::focus_modality::add_key_suppression(
                window_id,
                42,
                crate::focus_modality::KeySuppression {
                    tab: true,
                    ..Default::default()
                },
                app,
            );
        })
        .unwrap();
        press_key(cx, window, "tab");
        draw(cx, window);
        assert_eq!(
            focused_tag(cx, &store, window),
            None,
            "suppressTabNavigation must still suppress Tab when unfocused"
        );
        assert_eq!(
            key_down_targets(cx, &store),
            vec![1],
            "suppressed Tab while unfocused must still deliver topKeyDown to root RN child"
        );

        cx.update_window(window, |_, _, app| {
            crate::focus_modality::remove_key_suppression(window_id, 42, app);
        })
        .unwrap();
        press_key(cx, window, "tab");
        draw(cx, window);
        assert_eq!(
            focused_tag(cx, &store, window),
            Some(1),
            "unsuppressed Tab while unfocused must enter the window tab order"
        );
    }

    #[gpui::test]
    fn modal_close_with_unmounted_restore_target_keeps_shortcuts_and_tab_alive(
        cx: &mut TestAppContext,
    ) {
        let shortcut = if cfg!(target_os = "macos") {
            "cmd-k"
        } else {
            "ctrl-k"
        };
        let (store, _root) = store_with_root(cx);
        let window = cx.read_entity(&store, |store, _| store.window);
        activate(cx, window);

        cx.update(|app| {
            let mut windows = crate::desktop::windows::DesktopWindows::new();
            windows.adopt(
                crate::desktop::windows::MAIN_WINDOW_KEY,
                window,
                1,
                "App".into(),
                serde_json::json!({}),
                crate::desktop::windows::WindowRole::Main,
            );
            app.set_global(crate::desktop::windows::DesktopWindowsGlobal(windows));
            crate::focus_restore::register_window(
                crate::desktop::windows::MAIN_WINDOW_KEY,
                window.window_id(),
                app,
            );
        });

        apply(
            cx,
            &store,
            vec![
                focusable_button(create(1, "View")),
                insert(1, -1),
                focusable_button(create(2, "View")),
                insert(2, 1),
            ],
        );
        draw(cx, window);

        // 1. Plain modal: opener 2 unmounts while modal 10 is open -> close leaves focus None,
        //    yet shortcuts and Tab keep working.
        focus_node(cx, &store, window, 2);
        let mut modal = create(10, "View");
        modal.view.accessibility_modal = true;
        apply(
            cx,
            &store,
            vec![
                modal,
                insert_at(10, -1, 1),
                focusable_button(create(11, "View")),
                insert(11, 10),
            ],
        );
        draw(cx, window);
        cx.update_window(window, |_, window, app| {
            crate::accessibility::sync_modal_focus(window, app);
        })
        .unwrap();
        draw(cx, window);
        assert_eq!(focused_tag(cx, &store, window), Some(11));

        apply(cx, &store, vec![remove(2, 1), delete(2)]);
        apply(cx, &store, vec![remove(10, -1), delete(11), delete(10)]);
        draw(cx, window);
        cx.update_window(window, |_, window, app| {
            crate::accessibility::sync_modal_focus(window, app);
        })
        .unwrap();
        draw(cx, window);
        assert_eq!(focused_tag(cx, &store, window), None);

        let _ = cx.read_entity(&store, |s, _| s.host.take_dispatched_events());
        press_key(cx, window, shortcut);
        assert_eq!(
            key_down_targets(cx, &store),
            vec![1],
            "shortcut after modal close with unmounted restore target must dispatch to root"
        );
        press_key(cx, window, "tab");
        draw(cx, window);
        assert_eq!(
            focused_tag(cx, &store, window),
            Some(1),
            "Tab after modal close with unmounted restore target must enter tab order"
        );

        // 2. JS takeModalRestore: true returning false when opener unmounts keeps shortcuts & Tab alive.
        apply(
            cx,
            &store,
            vec![focusable_button(create(3, "View")), insert(3, 1)],
        );
        draw(cx, window);
        focus_node(cx, &store, window, 3);
        let capture = cx.update(|app| {
            crate::focus_restore::save_focus_for_key_in(
                app,
                crate::desktop::windows::MAIN_WINDOW_KEY,
                true,
            )
        });
        let saved = capture.snapshot.expect("opener 3 captured");
        let mut modal2 = create(20, "View");
        modal2.view.accessibility_modal = true;
        apply(
            cx,
            &store,
            vec![
                modal2,
                insert_at(20, -1, 1),
                focusable_button(create(21, "View")),
                insert(21, 20),
            ],
        );
        draw(cx, window);
        cx.update_window(window, |_, window, app| {
            crate::accessibility::sync_modal_focus(window, app);
        })
        .unwrap();
        draw(cx, window);
        assert_eq!(focused_tag(cx, &store, window), Some(21));

        apply(cx, &store, vec![remove(3, 1), delete(3)]);
        let (tx, mut rx) = futures::channel::oneshot::channel();
        cx.update(|app| {
            crate::desktop::windows::restore_focus_with_claim(
                app,
                crate::desktop::windows::MAIN_WINDOW_KEY,
                saved,
                capture.claim_id,
                tx,
            );
        });
        apply(cx, &store, vec![remove(20, -1), delete(21), delete(20)]);
        cx.run_until_parked();
        draw(cx, window);
        assert_eq!(rx.try_recv().unwrap(), Some(false));
        assert_eq!(focused_tag(cx, &store, window), None);

        let _ = cx.read_entity(&store, |s, _| s.host.take_dispatched_events());
        press_key(cx, window, shortcut);
        assert_eq!(
            key_down_targets(cx, &store),
            vec![1],
            "shortcut after failed JS modal restore must dispatch to root"
        );
        press_key(cx, window, "tab");
        draw(cx, window);
        assert_eq!(
            focused_tag(cx, &store, window),
            Some(1),
            "Tab after failed JS modal restore must enter tab order"
        );

        // 3. Nested modal close fallback: when outer modal opener unmounts and JS claim returns false,
        //    focus must fall back into the outer modal so background isolation remains intact.
        let mut outer = create(30, "View");
        outer.view.accessibility_modal = true;
        apply(
            cx,
            &store,
            vec![
                outer,
                insert_at(30, -1, 1),
                focusable_button(create(31, "View")),
                insert(31, 30),
                focusable_button(create(32, "View")),
                insert_at(32, 30, 1),
            ],
        );
        draw(cx, window);
        cx.update_window(window, |_, window, app| {
            crate::accessibility::sync_modal_focus(window, app);
        })
        .unwrap();
        draw(cx, window);
        assert_eq!(focused_tag(cx, &store, window), Some(31));

        let inner_capture = cx.update(|app| {
            crate::focus_restore::save_focus_for_key_in(
                app,
                crate::desktop::windows::MAIN_WINDOW_KEY,
                true,
            )
        });
        let inner_saved = inner_capture.snapshot.expect("outer opener 31 captured");
        let mut inner = create(40, "View");
        inner.view.accessibility_modal = true;
        apply(
            cx,
            &store,
            vec![
                inner,
                insert_at(40, -1, 2),
                focusable_button(create(41, "View")),
                insert(41, 40),
            ],
        );
        draw(cx, window);
        cx.update_window(window, |_, window, app| {
            crate::accessibility::sync_modal_focus(window, app);
        })
        .unwrap();
        draw(cx, window);
        assert_eq!(focused_tag(cx, &store, window), Some(41));

        apply(cx, &store, vec![remove(31, 30), delete(31)]);
        let (inner_tx, mut inner_rx) = futures::channel::oneshot::channel();
        cx.update(|app| {
            crate::desktop::windows::restore_focus_with_claim(
                app,
                crate::desktop::windows::MAIN_WINDOW_KEY,
                inner_saved,
                inner_capture.claim_id,
                inner_tx,
            );
        });
        apply(cx, &store, vec![remove(40, -1), delete(41), delete(40)]);
        cx.run_until_parked();
        draw(cx, window);
        assert_eq!(inner_rx.try_recv().unwrap(), Some(false));
        assert_eq!(
            focused_tag(cx, &store, window),
            Some(32),
            "nested modal close with failed JS restore must move focus into outer modal's remaining target"
        );
        assert!(
            cx.read_entity(&store, |_, app| {
                crate::accessibility::hidden_by_active_modal(window.window_id(), 1, app)
            }),
            "background view 1 must remain hidden behind outer modal 30"
        );
    }

    #[gpui::test]
    fn focused_node_does_not_double_dispatch_key_events(cx: &mut TestAppContext) {
        let shortcut = if cfg!(target_os = "macos") {
            "cmd-k"
        } else {
            "ctrl-k"
        };
        struct ClaimingInteractive;
        impl crate::extensions::InteractiveComponent for ClaimingInteractive {
            fn claims_keystroke(&self, keystroke: &gpui::Keystroke, _cx: &gpui::App) -> bool {
                let primary = if cfg!(target_os = "macos") {
                    keystroke.modifiers.platform
                } else {
                    keystroke.modifiers.control
                };
                keystroke.key == "k" && primary
            }

            fn on_key_up(
                &self,
                event: &gpui::KeyUpEvent,
                _window: &mut gpui::Window,
                _cx: &mut gpui::App,
            ) -> bool {
                event.keystroke.key == "k"
            }
        }

        let (store, window) = focused_inner(cx);
        let _ = cx.read_entity(&store, |s, _| s.host.take_dispatched_events());

        press_key(cx, window, shortcut);
        cx.update_window(window, |_, window, app| {
            window.dispatch_event(
                gpui::PlatformInput::KeyUp(gpui::KeyUpEvent {
                    keystroke: gpui::Keystroke::parse(shortcut).unwrap(),
                }),
                app,
            );
        })
        .unwrap();
        let events: Vec<(i32, String)> = cx
            .read_entity(&store, |s, _| s.host.take_dispatched_events())
            .into_iter()
            .filter(|(_, ty, _)| ty == "topKeyDown" || ty == "topKeyUp")
            .map(|(tag, ty, _)| (tag, ty))
            .collect();
        assert_eq!(
            events,
            vec![(2, "topKeyDown".into()), (2, "topKeyUp".into())],
            "focused node must receive exactly one topKeyDown and one topKeyUp"
        );

        // Interactive component claiming the keystroke and stopping propagation stays silent.
        let tree = cx.read_entity(&store, |s, _| s.tree.clone());
        if let Some(node) = tree.borrow_mut().nodes.get_mut(&2) {
            node.interactive = Some(std::rc::Rc::new(ClaimingInteractive));
        }
        draw(cx, window);
        let _ = cx.read_entity(&store, |s, _| s.host.take_dispatched_events());

        press_key(cx, window, shortcut);
        cx.update_window(window, |_, window, app| {
            window.dispatch_event(
                gpui::PlatformInput::KeyUp(gpui::KeyUpEvent {
                    keystroke: gpui::Keystroke::parse(shortcut).unwrap(),
                }),
                app,
            );
        })
        .unwrap();
        let interactive_events: Vec<(i32, String)> = cx
            .read_entity(&store, |s, _| s.host.take_dispatched_events())
            .into_iter()
            .filter(|(_, ty, _)| ty == "topKeyDown" || ty == "topKeyUp")
            .map(|(tag, ty, _)| (tag, ty))
            .collect();
        assert!(
            interactive_events.is_empty(),
            "claimed interactive keystroke must not dispatch from window_root, got {interactive_events:?}"
        );
    }

    #[gpui::test]
    fn hidden_focused_node_and_hidden_modal_park_on_window_fallback(cx: &mut TestAppContext) {
        crate::builtins::modal::register();
        let shortcut = if cfg!(target_os = "macos") {
            "cmd-k"
        } else {
            "ctrl-k"
        };
        let (store, _root) = store_with_root(cx);
        let window = cx.read_entity(&store, |store, _| store.window);
        activate(cx, window);

        // 1. Focused node inside a screen hidden with display: none parks on window_focus.
        apply(
            cx,
            &store,
            vec![
                create(1, "View"),
                insert(1, -1),
                create(2, "View"),
                insert(2, 1),
                focusable_button(create(3, "View")),
                insert(3, 2),
                focusable_button(create(4, "View")),
                insert_at(4, 1, 1),
            ],
        );
        draw(cx, window);
        focus_node(cx, &store, window, 3);
        assert_eq!(focused_tag(cx, &store, window), Some(3));

        let mut hide_screen = create(2, "View");
        hide_screen.kind = MountKind::Update;
        hide_screen.view.display_none = true;
        apply(cx, &store, vec![hide_screen]);
        draw(cx, window);
        draw(cx, window);

        assert_eq!(focused_tag(cx, &store, window), None);
        let _ = cx.read_entity(&store, |s, _| s.host.take_dispatched_events());
        press_key(cx, window, shortcut);
        assert_eq!(
            key_down_targets(cx, &store),
            vec![1],
            "shortcut after hiding focused screen via display:none must dispatch to root"
        );
        press_key(cx, window, "tab");
        draw(cx, window);
        assert_eq!(
            focused_tag(cx, &store, window),
            Some(4),
            "Tab after hiding focused screen must focus remaining visible stop"
        );

        // 2. Focused node inside still-mounted <ModalHostView visible={false}> with no restorable
        //    opener parks on window_focus (even when the child's own display_none is false).
        let (tree, focus_registry) = cx.read_entity(&store, |s, _| {
            (s.tree.clone(), s.focus_registry.downgrade())
        });
        cx.update_window(window, |_, window, app| {
            crate::node_view::apply_text_input_focus_command_by_tag(
                &tree,
                &focus_registry,
                4,
                false,
                window,
                app,
            );
        })
        .unwrap();
        draw(cx, window);
        let mut portal = create(100, "ModalHostView");
        portal.extension_props_json = r#"{"visible":true}"#.into();
        apply(
            cx,
            &store,
            vec![
                portal,
                insert_at(100, -1, 1),
                focusable_button(create(101, "View")),
                insert(101, 100),
            ],
        );
        draw(cx, window);
        cx.update_window(window, |_, window, app| {
            crate::accessibility::sync_modal_focus(window, app);
        })
        .unwrap();
        draw(cx, window);
        assert_eq!(focused_tag(cx, &store, window), Some(101));

        let mut hide_portal = create(100, "ModalHostView");
        hide_portal.kind = MountKind::Update;
        hide_portal.props_changed = true;
        hide_portal.extension_props_json = r#"{"visible":false}"#.into();
        apply(cx, &store, vec![hide_portal]);
        cx.update_window(window, |_, window, app| {
            crate::accessibility::sync_modal_focus(window, app);
        })
        .unwrap();
        draw(cx, window);
        assert_eq!(focused_tag(cx, &store, window), None);

        let _ = cx.read_entity(&store, |s, _| s.host.take_dispatched_events());
        press_key(cx, window, shortcut);
        assert_eq!(
            key_down_targets(cx, &store),
            vec![1],
            "shortcut after <ModalHostView visible={{false}}> must dispatch to root"
        );
        press_key(cx, window, "tab");
        draw(cx, window);
        assert_eq!(
            focused_tag(cx, &store, window),
            Some(4),
            "Tab after <ModalHostView visible={{false}}> must enter window tab order"
        );
    }

    #[gpui::test]
    fn unfocused_modifiers_dispatch_to_root_without_double_dispatch(cx: &mut TestAppContext) {
        let (store, _root) = store_with_root(cx);
        let window = cx.read_entity(&store, |store, _| store.window);
        activate(cx, window);
        apply(
            cx,
            &store,
            vec![focusable(create(1, "View")), insert(1, -1)],
        );
        draw(cx, window);
        assert_eq!(focused_tag(cx, &store, window), None);
        let _ = key_events(cx, &store);

        modifiers_changed(cx, window, modifiers(true, false, false, false));
        modifiers_changed(cx, window, modifiers(false, false, false, false));
        modifiers_changed(cx, window, modifiers(false, true, false, false));
        modifiers_changed(cx, window, modifiers(false, false, false, false));
        modifiers_changed(cx, window, modifiers(false, false, false, true));
        modifiers_changed(cx, window, modifiers(false, false, false, false));

        let keys: Vec<(i32, String, String)> = key_events(cx, &store)
            .into_iter()
            .map(|(tag, ty, key, _)| (tag, ty, key))
            .collect();
        assert_eq!(
            keys,
            vec![
                (1, "topKeyDown".into(), "Control".into()),
                (1, "topKeyUp".into(), "Control".into()),
                (1, "topKeyDown".into(), "Alt".into()),
                (1, "topKeyUp".into(), "Alt".into()),
                (1, "topKeyDown".into(), "Meta".into()),
                (1, "topKeyUp".into(), "Meta".into()),
            ],
            "unfocused modifier press/release must dispatch to root RN child"
        );

        focus_node(cx, &store, window, 1);
        let _ = key_events(cx, &store);
        modifiers_changed(cx, window, modifiers(true, false, false, false));
        assert_eq!(
            key_events(cx, &store),
            vec![event(1, "topKeyDown", "Control", true)],
            "focused node must receive exactly one modifier event with no window_root duplicate"
        );
    }

    #[gpui::test]
    fn aria_modal_inside_display_none_ancestor_is_excluded_from_visible_modals(
        cx: &mut TestAppContext,
    ) {
        let (store, _root) = store_with_root(cx);
        let window = cx.read_entity(&store, |store, _| store.window);
        activate(cx, window);

        let mut visible_modal = create(10, "View");
        visible_modal.view.accessibility_modal = true;
        let mut hidden_wrapper = create(19, "View");
        hidden_wrapper.view.display_none = true;
        let mut inert_modal = create(20, "View");
        inert_modal.view.accessibility_modal = true;

        apply(
            cx,
            &store,
            vec![
                focusable_button(create(1, "View")),
                insert(1, -1),
                visible_modal,
                insert_at(10, -1, 1),
                focusable_button(create(11, "View")),
                insert(11, 10),
                hidden_wrapper,
                insert_at(19, -1, 2),
                inert_modal,
                insert(20, 19),
                focusable_button(create(21, "View")),
                insert(21, 20),
            ],
        );
        draw(cx, window);
        cx.update_window(window, |_, window, app| {
            crate::accessibility::sync_modal_focus(window, app);
        })
        .unwrap();
        draw(cx, window);

        assert_eq!(
            focused_tag(cx, &store, window),
            Some(11),
            "inert aria-modal under display:none ancestor must not shadow visible modal 10"
        );
        let active = cx.read_entity(&store, |_, app| {
            crate::accessibility::active_modal_tag(window.window_id(), app)
        });
        assert_eq!(active, Some(10));
        assert!(
            cx.read_entity(&store, |_, app| {
                crate::accessibility::hidden_by_active_modal(window.window_id(), 1, app)
            }),
            "background view 1 must stay hidden behind visible modal 10"
        );
        assert!(
            !cx.read_entity(&store, |_, app| {
                crate::accessibility::hidden_by_active_modal(window.window_id(), 11, app)
            }),
            "visible modal 10 button 11 must stay visible"
        );
    }

    #[gpui::test]
    fn non_rn_gpui_focus_handle_does_not_trigger_window_root_key_dispatch(cx: &mut TestAppContext) {
        crate::builtins::modal::register();
        struct NativeFocusChild(gpui::FocusHandle);
        impl gpui::Render for NativeFocusChild {
            fn render(
                &mut self,
                _window: &mut gpui::Window,
                _cx: &mut gpui::Context<Self>,
            ) -> impl gpui::IntoElement {
                use gpui::{InteractiveElement as _, Styled as _};
                gpui::div().track_focus(&self.0).size(px(10.0))
            }
        }

        let shortcut = if cfg!(target_os = "macos") {
            "cmd-k"
        } else {
            "ctrl-k"
        };
        let (store, root) = store_with_root(cx);
        let window = cx.read_entity(&store, |store, _| store.window);
        activate(cx, window);

        let native_handle = cx.update(|app| app.focus_handle());
        let native_view = cx.new(|_| NativeFocusChild(native_handle.clone()));
        root.update(cx, |root, cx| {
            root.set_app_content(native_view.into());
            cx.notify();
        });

        let mut portal = create(100, "ModalHostView");
        portal.extension_props_json = r#"{"visible":true}"#.into();
        apply(
            cx,
            &store,
            vec![
                create(1, "View"),
                insert(1, -1),
                portal,
                insert_at(100, -1, 1),
            ],
        );
        draw(cx, window);
        cx.update_window(window, |_, window, app| {
            native_handle.focus(window, app);
        })
        .unwrap();
        draw(cx, window);
        let _ = cx.read_entity(&store, |s, _| s.host.take_dispatched_events());

        press_key(cx, window, shortcut);
        press_key(cx, window, "escape");
        cx.update_window(window, |_, window, app| {
            window.dispatch_event(
                gpui::PlatformInput::KeyUp(gpui::KeyUpEvent {
                    keystroke: gpui::Keystroke::parse(shortcut).unwrap(),
                }),
                app,
            );
        })
        .unwrap();
        modifiers_changed(cx, window, modifiers(true, false, false, false));

        let dispatched: Vec<(i32, String)> = cx
            .read_entity(&store, |s, _| s.host.take_dispatched_events())
            .into_iter()
            .filter(|(_, ty, _)| {
                matches!(ty.as_str(), "topKeyDown" | "topKeyUp" | "topRequestClose")
            })
            .map(|(tag, ty, _)| (tag, ty))
            .collect();
        assert!(
            dispatched.is_empty(),
            "window_root must not dispatch RN key events while a non-RN GPUI FocusHandle is focused, got {dispatched:?}"
        );
    }

    #[gpui::test]
    fn wrapped_passive_focusable_root_receives_unfocused_shortcuts(cx: &mut TestAppContext) {
        let shortcut = if cfg!(target_os = "macos") {
            "cmd-k"
        } else {
            "ctrl-k"
        };
        let (store, _root) = store_with_root(cx);
        let window = cx.read_entity(&store, |store, _| store.window);
        activate(cx, window);

        let mut keyboard_root = create(2, "View");
        keyboard_root.view.focusable = true;
        keyboard_root.view.accessibility_responds_to_interaction = false;
        apply(
            cx,
            &store,
            vec![
                create(1, "View"),
                insert(1, -1),
                keyboard_root,
                insert(2, 1),
                focusable_button(create(3, "View")),
                insert(3, 2),
            ],
        );
        draw(cx, window);
        let _ = cx.read_entity(&store, |s, _| s.host.take_dispatched_events());

        press_key(cx, window, shortcut);
        assert_eq!(
            key_down_targets(cx, &store),
            vec![2],
            "unfocused shortcut must target passive focusable KeyboardRoot child instead of non-flattened wrapper View"
        );
    }

    #[gpui::test]
    fn deliberate_blur_clears_anchor_and_keeps_shortcuts_alive_immediately(
        cx: &mut TestAppContext,
    ) {
        let shortcut = if cfg!(target_os = "macos") {
            "cmd-k"
        } else {
            "ctrl-k"
        };
        let (store, window) = focused_inner(cx);
        let (tree, focus_registry) = cx.read_entity(&store, |store, _| {
            (store.tree.clone(), store.focus_registry.downgrade())
        });

        // Deliberate blur must keep shortcuts working immediately without intermediate draws.
        cx.update_window(window, |_, window, app| {
            crate::node_view::apply_text_input_focus_command_by_tag(
                &tree,
                &focus_registry,
                2,
                false,
                window,
                app,
            );
        })
        .unwrap();
        let _ = cx.read_entity(&store, |s, _| s.host.take_dispatched_events());
        press_key(cx, window, shortcut);
        assert_eq!(
            key_down_targets(cx, &store),
            vec![1],
            "shortcut immediately after deliberate blur must dispatch without waiting for two draws"
        );
        assert_eq!(focused_tag(cx, &store, window), None);

        // Unmounting the deliberately blurred node and calling window.blur(cx) again must NOT
        // resurrect the stale anchor onto ancestor 1.
        apply(cx, &store, vec![remove(2, 1), delete(2)]);
        cx.update_window(window, |_, window, app| {
            window.blur(app);
        })
        .unwrap();
        draw(cx, window);
        draw(cx, window);
        assert_eq!(
            focused_tag(cx, &store, window),
            None,
            "stale anchor from before deliberate blur must not hijack focus onto ancestor 1"
        );
        press_key(cx, window, shortcut);
        assert_eq!(
            key_down_targets(cx, &store),
            vec![1],
            "shortcut must keep dispatching after repeated window.blur"
        );
    }
}
