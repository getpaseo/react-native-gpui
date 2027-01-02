//! Coarse GPUI view boundary (`RNBoundaryView`), recursive Yoga-culled node
//! rendering, and unified direct-offset `ScrollView`.
//!
//! `RNBoundaryView::render` reads `NodeTree` directly via `Rc<RefCell<NodeTree>>`
//! and never calls `store.read(cx)`. Every external hook (`ComponentRenderer`,
//! `HostObject`, `FocusRegistry`, `cx.new`) runs only after dropping any borrow
//! of `NodeTree`.

use crate::node_tree::{
    clips_children, ensure_focus_handle, intersect_rect, notify_boundary_and_parent, notify_tag,
    rects_intersect, FocusRegistry, NodeTree, SubtreeFlags,
};
use crate::node_view::{
    accessibility_action_for_name, dispatch_accessibility_event, dispatch_key, dispatch_modifier,
    focus_adjacent_semantic_sibling, is_a11y_active, is_translucent, rounded_ring, rule_segments,
    scaled_font_size, schedule_frame_host_report_flush, DirectScroller, RNNode, RENDER_COUNT,
};
use crate::pointer_area::{PointerArea, PointerHandlers};
use crate::store::ViewStore;
use crate::style;
use gpui::{
    div, point, prelude::*, px, AnyElement, App, Bounds, ClipMask, Context, Display, Element,
    ElementId, Entity, EntityInputHandler, Fill, GlobalElementId, InspectorElementId, IntoElement,
    KeyDownEvent, KeyUpEvent, LayoutId, MouseButton, Pixels, Point, Position, Refineable, Role,
    StyleRefinement, Task, TextInputConfiguration, TransformationMatrix, UTF16Selection,
    WeakEntity, Window,
};
use rn_gpui_sys::ffi::RectF;
use std::cell::{Cell, RefCell};
use std::ops::Range;
use std::rc::Rc;
use std::sync::atomic::Ordering;
use std::time::Duration;

/// Buffer in Yoga points around a `ScrollView` viewport when culling offscreen
/// subtrees. Small enough to avoid overscan repaint spikes while preventing
/// edge pop-in during fast wheel ticks.
const CULL_MARGIN_PX: f32 = 64.0;

pub struct RNBoundaryView {
    pub(crate) tag: i32,
    pub(crate) tree: Rc<RefCell<NodeTree>>,
    pub(crate) focus_registry: WeakEntity<FocusRegistry>,
    pub(crate) store: WeakEntity<ViewStore>,
    pub(crate) caret_blink_task: Task<()>,
    pub(crate) render_count: Cell<u64>,
    image_cache_release: Option<gpui::Subscription>,
}

impl RNBoundaryView {
    pub(crate) fn new(
        tag: i32,
        tree: Rc<RefCell<NodeTree>>,
        focus_registry: WeakEntity<FocusRegistry>,
        store: WeakEntity<ViewStore>,
    ) -> Self {
        Self {
            tag,
            tree,
            focus_registry,
            store,
            caret_blink_task: Task::ready(()),
            render_count: Cell::new(0),
            image_cache_release: None,
        }
    }

    pub(crate) fn start_caret_blink(&mut self, cx: &mut Context<Self>) {
        let is_text_input = {
            let mut tree = self.tree.borrow_mut();
            if let Some(node) = tree.nodes.get_mut(&self.tag) {
                if node.component == "TextInput" {
                    node.input_mut().caret_visible = true;
                    true
                } else {
                    false
                }
            } else {
                false
            }
        };
        if !is_text_input {
            return;
        }
        let tag = self.tag;
        let tree = self.tree.clone();
        self.caret_blink_task = cx.spawn(async move |this, cx| loop {
            cx.background_executor()
                .timer(Duration::from_millis(530))
                .await;
            let toggled = {
                let mut tree = tree.borrow_mut();
                if let Some(node) = tree.nodes.get_mut(&tag) {
                    if node.component == "TextInput" {
                        node.input_mut().caret_visible = !node.input().caret_visible;
                        true
                    } else {
                        false
                    }
                } else {
                    false
                }
            };
            if !toggled {
                break;
            }
            if this.update(cx, |_, cx| cx.notify()).is_err() {
                break;
            }
        });
    }

    pub(crate) fn stop_caret_blink(&mut self) {
        if let Some(node) = self.tree.borrow_mut().nodes.get_mut(&self.tag) {
            node.clear_caret_visible();
        }
        self.caret_blink_task = Task::ready(());
    }

    pub(crate) fn reset_text_input_caret(&mut self, cx: &mut Context<Self>) {
        self.start_caret_blink(cx);
    }
}

impl Render for RNBoundaryView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.render_count.set(self.render_count.get() + 1);
        let view_id = cx.entity_id();
        if self.image_cache_release.is_none() {
            self.image_cache_release = Some(cx.on_release(move |_, cx| {
                crate::builtins::image::release_view(view_id, cx);
            }));
        }
        crate::builtins::image::begin_view_render(view_id, cx);
        let self_entity = cx.entity();
        let content = render_node(
            &self.tree,
            &self.focus_registry,
            &self.store,
            Some(&self_entity),
            self.tag,
            None,
            &[],
            true,
            window,
            cx,
        );
        crate::builtins::image::scope(view_id, content, cx)
    }
}

impl EntityInputHandler for RNBoundaryView {
    fn text_for_range(
        &mut self,
        range_utf16: Range<usize>,
        actual_range: &mut Option<Range<usize>>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<String> {
        let tree = self.tree.borrow();
        let node = tree.nodes.get(&self.tag)?;
        crate::builtins::textinput::input::ime_text_for_range(node, range_utf16, actual_range)
    }

    fn selected_text_range(
        &mut self,
        _ignore_disabled_input: bool,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<UTF16Selection> {
        let tree = self.tree.borrow();
        let node = tree.nodes.get(&self.tag)?;
        crate::builtins::textinput::input::ime_selected_text_range(node)
    }

    fn marked_text_range(
        &self,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<Range<usize>> {
        let tree = self.tree.borrow();
        let node = tree.nodes.get(&self.tag)?;
        crate::builtins::textinput::input::ime_marked_text_range(node)
    }

    fn unmark_text(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        let changed = {
            let mut tree = self.tree.borrow_mut();
            if let Some(node) = tree.nodes.get_mut(&self.tag) {
                crate::builtins::textinput::input::ime_unmark_text(node);
                true
            } else {
                false
            }
        };
        if changed {
            cx.notify();
        }
    }

    fn replace_text_in_range(
        &mut self,
        range_utf16: Option<Range<usize>>,
        text: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        crate::focus_modality::clear_keyboard_navigation(window, cx);
        let now = cx.background_executor().now();
        let action = {
            let mut tree = self.tree.borrow_mut();
            let Some(node) = tree.nodes.get_mut(&self.tag) else {
                return;
            };
            crate::builtins::textinput::input::ime_replace_text_in_range(
                node,
                range_utf16,
                text,
                now,
            )
        };
        crate::builtins::textinput::input::finish_ime_action(self, action, window, cx);
    }

    fn replace_and_mark_text_in_range(
        &mut self,
        range_utf16: Option<Range<usize>>,
        new_text: &str,
        new_selected_range_utf16: Option<Range<usize>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        crate::focus_modality::clear_keyboard_navigation(window, cx);
        let action = {
            let mut tree = self.tree.borrow_mut();
            let Some(node) = tree.nodes.get_mut(&self.tag) else {
                return;
            };
            crate::builtins::textinput::input::ime_replace_and_mark_text_in_range(
                node,
                range_utf16,
                new_text,
                new_selected_range_utf16,
            )
        };
        crate::builtins::textinput::input::finish_ime_action(self, action, window, cx);
    }

    fn bounds_for_range(
        &mut self,
        range_utf16: Range<usize>,
        element_bounds: Bounds<Pixels>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<Bounds<Pixels>> {
        let tree = self.tree.borrow();
        let node = tree.nodes.get(&self.tag)?;
        crate::builtins::textinput::input::ime_bounds_for_range(node, range_utf16, element_bounds)
    }

    fn character_index_for_point(
        &mut self,
        point: Point<Pixels>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<usize> {
        let tree = self.tree.borrow();
        let node = tree.nodes.get(&self.tag)?;
        crate::builtins::textinput::input::ime_character_index_for_point(node, point)
    }

    fn set_selected_text_range(
        &mut self,
        range_utf16: Range<usize>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let payload = {
            let mut tree = self.tree.borrow_mut();
            let Some(node) = tree.nodes.get_mut(&self.tag) else {
                return;
            };
            crate::builtins::textinput::input::ime_set_selected_text_range(node, range_utf16)
        };
        if let Some(payload) = payload {
            self.reset_text_input_caret(cx);
            cx.notify();
            let (host, frame_hook) = {
                let tree = self.tree.borrow();
                (tree.host.clone(), tree.frame_hook.clone())
            };
            host.dispatch_event(self.tag, "topSelectionChange", &payload);
            frame_hook.arm(window);
        }
    }

    fn text_length_utf16(
        &mut self,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<usize> {
        let tree = self.tree.borrow();
        let node = tree.nodes.get(&self.tag)?;
        Some(node.input().text.encode_utf16().count())
    }

    fn accepts_text_input(&self, _window: &mut Window, _cx: &mut Context<Self>) -> bool {
        let tree = self.tree.borrow();
        tree.nodes
            .get(&self.tag)
            .is_some_and(|node| node.input().editable)
    }

    fn text_input_configuration(
        &mut self,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> TextInputConfiguration {
        TextInputConfiguration::default()
    }
}

/// Renders `tag` from `tree` either as a cached child `RNBoundaryView` (when
/// `!is_boundary_root` and `tag` has a boundary entity) or directly as a GPUI
/// element.
struct PreparedNode {
    tag: i32,
    is_boundary_root: bool,
    is_portal: bool,
    accessibility_active: bool,
    component: gpui::SharedString,
    frame: RectF,
    scale_x: f32,
    scale_y: f32,
    base_left: f32,
    base_top: f32,
    transition: Option<(crate::extensions::Transition, std::time::Instant)>,
    transition_progress: Option<f32>,
    scroll: Option<Box<crate::extensions::ScrollSpec>>,
    scroll_offset: Point<f32>,
    ordered_children: Vec<i32>,
    has_native: bool,
    has_host_component: bool,
    host_container: bool,
    mask_children: bool,
    child_cull: Option<RectF>,
    owned_focused_path: Option<Vec<i32>>,
}

enum NodePrepare {
    Done(AnyElement),
    Recurse(Box<PreparedNode>),
}

/// Renders one Fabric node (boundary root or plain descendant) recursively.
///
/// Split into `#[inline(never)]` `prepare_node_render` and `finish_node_render`
/// around `render_children` so deep trees (depth 40–100+) keep tiny stack
/// frames during recursion even in unoptimized debug builds.
#[allow(clippy::too_many_arguments)]
pub(crate) fn render_node(
    tree: &Rc<RefCell<NodeTree>>,
    focus_registry: &WeakEntity<FocusRegistry>,
    store: &WeakEntity<ViewStore>,
    current_boundary: Option<&Entity<RNBoundaryView>>,
    tag: i32,
    cull_rect: Option<RectF>,
    focused_path: &[i32],
    is_boundary_root: bool,
    window: &mut Window,
    cx: &mut App,
) -> AnyElement {
    let prepared = match prepare_node_render(
        tree,
        store,
        tag,
        cull_rect,
        focused_path,
        is_boundary_root,
        window,
        cx,
    ) {
        NodePrepare::Done(element) => return element,
        NodePrepare::Recurse(prepared) => prepared,
    };

    let child_elements = if prepared.ordered_children.is_empty() {
        Vec::new()
    } else {
        let active_path: &[i32] = match &prepared.owned_focused_path {
            Some(path) => path.as_slice(),
            None => focused_path,
        };
        render_children(
            tree,
            focus_registry,
            store,
            &prepared.ordered_children,
            prepared.has_native,
            prepared.child_cull,
            active_path,
            window,
            cx,
        )
    };

    finish_node_render(
        tree,
        focus_registry,
        store,
        current_boundary,
        prepared,
        child_elements,
        window,
        cx,
    )
}

#[inline(never)]
#[allow(clippy::too_many_arguments)]
fn prepare_node_render(
    tree: &Rc<RefCell<NodeTree>>,
    store: &WeakEntity<ViewStore>,
    tag: i32,
    cull_rect: Option<RectF>,
    focused_path: &[i32],
    is_boundary_root: bool,
    window: &mut Window,
    cx: &mut App,
) -> NodePrepare {
    let accessibility_active = is_a11y_active(window);

    // If this node owns a coarse boundary entity and we are being rendered from
    // an enclosing parent (`SurfaceRootView` or outer `RNBoundaryView`), embed
    // it via `Entity::cached(yoga_box_style)` so the parent's Taffy tree stays
    // completely isolated from interior churn.
    if !is_boundary_root {
        let boundary_embed = {
            let tree_ref = tree.borrow();
            let boundary = tree_ref.boundaries.get(&tag).cloned();
            boundary.and_then(|entity| {
                let node = tree_ref.nodes.get(&tag)?;
                let hidden_portal =
                    crate::extensions::component_portal(&node.component, &node.extension_props)
                        .is_some_and(|portal| !portal.visible);
                let hidden = node.view.display_none || hidden_portal || node.backface_hidden();
                if hidden {
                    return Some((entity, None));
                }
                let frame = node.own_layout_frame(cx);
                let (scale_x, scale_y) = node.cumulative_scale();
                let (parent_scale_x, parent_scale_y) = node.inherited.parent_scale;
                let (_, _, translate_x, translate_y) = node.local_transform();
                let transition_offset_x = active_transition_offset_x(node, frame.w, cx);
                let base_left = parent_scale_x * (frame.x + translate_x) + transition_offset_x;
                let base_top = parent_scale_y * (frame.y + translate_y);
                let mut box_style = StyleRefinement {
                    position: Some(Position::Absolute),
                    ..Default::default()
                };
                box_style.inset.left = Some(px(base_left).into());
                box_style.inset.top = Some(px(base_top).into());
                box_style.size.width = Some(px(frame.w * scale_x).into());
                box_style.size.height = Some(px(frame.h * scale_y).into());
                Some((entity, Some(box_style)))
            })
        };
        if let Some((entity, box_style)) = boundary_embed {
            return NodePrepare::Done(match box_style {
                Some(style) => entity.cached(style).into_any_element(),
                None => {
                    show_native_surface_for_tag(tree, tag, false, window, cx);
                    if accessibility_active {
                        div().id(tag).size_0().into_any_element()
                    } else {
                        div().size_0().into_any_element()
                    }
                }
            });
        }
    }

    RENDER_COUNT.fetch_add(1, Ordering::Relaxed);

    let (component, surface_id, hidden, renders_native_surface, host_for_a11y) = {
        let mut tree_mut = tree.borrow_mut();
        let Some(node) = tree_mut.nodes.get_mut(&tag) else {
            return NodePrepare::Done(div().size_0().into_any_element());
        };
        node.bump_render_count();
        let component = node.component.clone();
        let surface_id = node.surface_id;
        let hidden_portal =
            crate::extensions::component_portal(&node.component, &node.extension_props)
                .is_some_and(|portal| !portal.visible);
        let hidden = node.view.display_none || hidden_portal || node.backface_hidden();
        let renders_native_surface = node.renders_native_surface;
        let host = tree_mut.host.clone();
        (component, surface_id, hidden, renders_native_surface, host)
    };

    if component == crate::builtins::desktop_scroll_bar::COMPONENT {
        hand_scrollbar_to_scroll_view(tree, tag, cx);
    }

    crate::node_view::sync_accessibility_active(accessibility_active, &host_for_a11y, window);

    if renders_native_surface {
        show_native_surface_for_tag(tree, tag, !hidden, window, cx);
    }
    if hidden {
        return NodePrepare::Done(if accessibility_active {
            div().id(tag).size_0().into_any_element()
        } else {
            div().size_0().into_any_element()
        });
    }

    let (
        is_portal,
        frame,
        scale_x,
        scale_y,
        base_left,
        base_top,
        transition,
        transition_started_at,
        transition_progress,
        scroll,
        ordered_children,
        has_native,
        has_host_component,
        host_container,
        mask_children,
    ) = {
        let tree_ref = tree.borrow();
        let Some(node) = tree_ref.nodes.get(&tag) else {
            return NodePrepare::Done(div().size_0().into_any_element());
        };
        let is_portal = tree_ref.portal_tags.contains(&tag);
        let frame = node.own_layout_frame(cx);
        let (scale_x, scale_y) = node.cumulative_scale();
        let (parent_scale_x, parent_scale_y) = node.inherited.parent_scale;
        let (_, _, translate_x, translate_y) = node.local_transform();
        let placed_by_parent_cache = is_boundary_root && !is_portal;
        let base_left = if placed_by_parent_cache {
            0.0
        } else {
            parent_scale_x * (frame.x + translate_x)
        };
        let base_top = if placed_by_parent_cache {
            0.0
        } else {
            parent_scale_y * (frame.y + translate_y)
        };
        #[cfg(debug_assertions)]
        if crate::node_view::verify_inherited_enabled() {
            node.verify_inherited(&tree_ref, cx);
        }
        let transition = if cx.reduce_motion() || crate::animation_policy::animations_disabled() {
            None
        } else {
            node.transition.as_deref().copied()
        };
        let transition_started_at = transition.map(|(_, started_at)| started_at);
        let transition_progress = transition.map(|(t, started_at)| t.progress_now(started_at));
        (
            is_portal,
            frame,
            scale_x,
            scale_y,
            base_left,
            base_top,
            transition,
            transition_started_at,
            transition_progress,
            node.scroll.clone(),
            node.children.clone(),
            node.native_surface_descendants > 0,
            node.host_component.is_some(),
            node.host_container,
            node.mask_children,
        )
    };

    if let (Some((_t, started_at)), Some(progress)) = (transition, transition_progress) {
        let should_send = {
            let mut tree_mut = tree.borrow_mut();
            tree_mut.nodes.get_mut(&tag).is_some_and(|node| {
                let sample = (started_at, progress);
                if node.transition_progress_sent != Some(sample) {
                    node.transition_progress_sent = Some(sample);
                    true
                } else {
                    false
                }
            })
        };
        if should_send {
            let handle = crate::extensions::StoreHandle::new(store.clone());
            for observer in crate::extensions::store_observers() {
                observer.on_transition_frame(tag, progress, &handle, cx);
            }
        }
    }
    if transition_progress.is_some_and(|progress| progress < 1.0) {
        let tree_next = tree.clone();
        window.on_next_frame(move |_, cx| {
            if is_boundary_root && !is_portal {
                notify_boundary_and_parent(&tree_next, tag, cx);
            } else {
                notify_tag(&tree_next, tag, cx);
            }
        });
        window.request_animation_frame();
    } else if let Some(started) = transition_started_at {
        let should_refresh = {
            let mut tree_mut = tree.borrow_mut();
            tree_mut.nodes.get_mut(&tag).is_some_and(|node| {
                if node.transition_end_refreshed != Some(started) {
                    node.transition_end_refreshed = Some(started);
                    true
                } else {
                    false
                }
            })
        };
        if should_refresh {
            let store_weak = store.clone();
            cx.defer(move |cx| {
                if let Some(store) = store_weak.upgrade() {
                    store.update(cx, |store, cx| {
                        store.refresh_inherited(surface_id, cx);
                    });
                }
            });
        }
    }

    // ComponentRenderer::render override (drop NodeTree borrow before calling hook!).
    if let Some(renderer) = crate::extensions::component_renderer(&component) {
        let renderer_node = tree.borrow().renderer_node(tag, &*renderer);
        if let Some(cnode) = renderer_node {
            let handle = crate::extensions::NodeHandle::new(store.clone(), tag);
            let painted =
                crate::extensions::render_with_node(handle, || renderer.render(&cnode, window, cx));
            if let Some(painted) = painted {
                let style_ref = {
                    let tree_ref = tree.borrow();
                    let Some(node) = tree_ref.nodes.get(&tag) else {
                        return NodePrepare::Done(div().size_0().into_any_element());
                    };
                    let mut style = style::to_refinement(&node.view);
                    style.position = Some(Position::Absolute);
                    style.inset.left = Some(px(base_left).into());
                    style.inset.top = Some(px(base_top).into());
                    style.size.width = Some(px(frame.w * scale_x).into());
                    style.size.height = Some(px(frame.h * scale_y).into());
                    style
                };
                let mut placed = div().id(tag);
                *placed.style() = style_ref;
                return NodePrepare::Done(placed.child(painted).into_any_element());
            }
        }
    }

    let mut scroll_offset = Point::default();
    let mut owned_focused_path = None;
    let child_cull = if let Some(scroll_spec) = scroll.as_ref() {
        let offset = {
            let mut tree_mut = tree.borrow_mut();
            let node = tree_mut.nodes.get_mut(&tag).expect("scroll node exists");
            let offset = node.scroll_offset();
            if std::mem::take(&mut node.parts_mut().handle_stale) {
                node.parts_mut()
                    .handle
                    .set_offset(point(px(-offset.x * scale_x), px(-offset.y * scale_y)));
            }
            offset
        };
        scroll_offset = offset;
        if scroll_spec.enabled {
            owned_focused_path = Some(tree.borrow().collect_focused_path(tag, window));
        }
        if accessibility_active {
            None
        } else if scroll_spec.enabled {
            Some(RectF {
                x: offset.x - CULL_MARGIN_PX,
                y: offset.y - CULL_MARGIN_PX,
                w: frame.w + 2.0 * CULL_MARGIN_PX,
                h: frame.h + 2.0 * CULL_MARGIN_PX,
            })
        } else {
            cull_rect.map(|rect| {
                let clipped = intersect_rect(
                    rect,
                    RectF {
                        x: 0.0,
                        y: 0.0,
                        w: frame.w.max(0.0),
                        h: frame.h.max(0.0),
                    },
                );
                RectF {
                    x: clipped.x + offset.x,
                    y: clipped.y + offset.y,
                    w: clipped.w,
                    h: clipped.h,
                }
            })
        }
    } else {
        let _ = focused_path;
        project_cull_rect_for_node(tree, tag, frame, cull_rect)
    };

    NodePrepare::Recurse(Box::new(PreparedNode {
        tag,
        is_boundary_root,
        is_portal,
        accessibility_active,
        component,
        frame,
        scale_x,
        scale_y,
        base_left,
        base_top,
        transition,
        transition_progress,
        scroll,
        scroll_offset,
        ordered_children,
        has_native,
        has_host_component,
        host_container,
        mask_children,
        child_cull,
        owned_focused_path,
    }))
}

#[inline(never)]
#[allow(clippy::too_many_arguments)]
fn finish_node_render(
    tree: &Rc<RefCell<NodeTree>>,
    focus_registry: &WeakEntity<FocusRegistry>,
    store: &WeakEntity<ViewStore>,
    current_boundary: Option<&Entity<RNBoundaryView>>,
    prepared: Box<PreparedNode>,
    child_elements: Vec<AnyElement>,
    window: &mut Window,
    cx: &mut App,
) -> AnyElement {
    let PreparedNode {
        tag,
        is_boundary_root,
        is_portal,
        accessibility_active,
        component,
        frame,
        scale_x,
        scale_y,
        base_left,
        base_top,
        transition,
        transition_progress,
        scroll,
        scroll_offset,
        ordered_children: _,
        has_native: _,
        has_host_component,
        host_container,
        mask_children,
        child_cull: _,
        owned_focused_path: _,
    } = *prepared;

    let is_scroll = scroll.is_some();
    let is_enabled_scroll = scroll.as_ref().is_some_and(|s| s.enabled);
    let is_text_input = component == "TextInput";

    // Build custom host / renderer content before key context and focus setup so
    // an interactive component that constructs its embedded GPUI view lazily on
    // frame 1 (when `&mut Window` is first available) supplies its external
    // `FocusHandle` and `takes_text` state immediately on frame 1.
    let mut host_elements = None;
    let mut renderer_content = None;
    if !is_scroll && has_host_component {
        // Temporarily `.take()` the `Box<dyn HostObject>` out of `RNNode` so
        // `NodeTree` borrow is dropped before calling external host hooks.
        let (taken, chrome_cx, overlay_cx, reports) = {
            let mut tree_mut = tree.borrow_mut();
            let Some(node) = tree_mut.nodes.get_mut(&tag) else {
                return div().size_0().into_any_element();
            };
            (
                node.host_component.take(),
                node.host_context(),
                node.host_context(),
                node.host_reports(),
            )
        };
        let (chrome, overlay, returned) = match taken {
            Some(mut component) => {
                let chrome = {
                    let (chrome_cx, _scope) = chrome_cx.enter(cx);
                    component.render(window, chrome_cx)
                };
                let overlay = if host_container {
                    let (overlay_cx, _scope) = overlay_cx.enter(cx);
                    component.render_overlay(window, overlay_cx)
                } else {
                    None
                };
                (Some(chrome), overlay, Some(component))
            }
            None => (None, None, None),
        };
        if let Some(component) = returned {
            if let Some(node) = tree.borrow_mut().nodes.get_mut(&tag) {
                node.host_component = Some(component);
            }
        }
        schedule_frame_host_report_flush(&reports, window, cx);
        host_elements = Some((chrome, overlay));
    } else if !is_scroll {
        let renderer_and_node = crate::extensions::component_renderer(&component).and_then(|r| {
            let node = tree.borrow().renderer_node(tag, &*r)?;
            Some((r, node))
        });
        let content = renderer_and_node
            .as_ref()
            .and_then(|(renderer, cnode)| renderer.content(cnode, window, cx));
        renderer_content = Some((renderer_and_node, content));
    }

    let mut element = div();

    // Key context (ShortcutScope / renderer / text input marker).
    let key_context = {
        let mut context = gpui::KeyContext::default();
        let mut claimed = false;
        if let Some(renderer) = crate::extensions::component_renderer(&component) {
            if let Some(cnode) = tree
                .borrow()
                .nodes
                .get(&tag)
                .map(|node| node.component_node_shallow())
            {
                if let Some(declared) = renderer.key_context(&cnode) {
                    match gpui::KeyContext::parse(&declared) {
                        Ok(parsed) => {
                            context.extend(&parsed);
                            claimed = true;
                        }
                        Err(error) => {
                            log::warn!(
                                "[shortcut] {} has an invalid key context {declared:?}: {error}",
                                component
                            );
                        }
                    }
                }
            }
        }
        let interactive = tree
            .borrow()
            .nodes
            .get(&tag)
            .and_then(|node| node.interactive.clone());
        if is_text_input || interactive.is_some_and(|component| component.takes_text(cx)) {
            if let Ok(marker) = gpui::KeyContext::parse(crate::desktop::keymap::TEXT_INPUT_CONTEXT)
            {
                context.extend(&marker);
                claimed = true;
            }
        }
        claimed.then_some(context)
    };
    if let Some(context) = key_context {
        element = element.key_context(context);
    }

    if component == crate::builtins::shortcut_scope::COMPONENT {
        if let Some(cnode) = tree
            .borrow()
            .nodes
            .get(&tag)
            .map(|node| node.component_node_shallow())
        {
            let scope = crate::builtins::shortcut_scope::scope_name(&cnode);
            element = element.on_action(
                move |action: &crate::desktop::keymap::ShortcutAction, window, cx| {
                    if crate::extensions::interactive::claimed_press(cx)
                        || !crate::desktop::keymap::scope_owns(cx, &scope, &action.id)
                    {
                        cx.propagate();
                        return;
                    }
                    crate::desktop::keymap::dispatch_to(cx, tag, &action.id, Some(window));
                },
            );
        }
    }

    let (
        decoration,
        control_area,
        is_modal_container,
        needs_focus_setup,
        hidden_by_active_modal,
        pending_focus,
        interactive,
    ) = {
        let tree_ref = tree.borrow();
        let Some(node) = tree_ref.nodes.get(&tag) else {
            return div().size_0().into_any_element();
        };
        let decoration = node.decoration(cx);
        let control_area = node.window_control_area();
        let has_accessibility_focus_target = node.has_accessibility_focus_target();
        let is_modal_container = node.view.accessibility_modal
            || crate::extensions::component_portal(&node.component, &node.extension_props)
                .is_some_and(|portal| portal.visible);
        let deferred_focus = node.focus_handle.is_none()
            && !accessibility_active
            && !is_modal_container
            && node.defers_focus_handle();
        let needs_focus_setup = (node.focusable
            || node.view.accessibility_has_escape_listener
            || has_accessibility_focus_target
            || is_modal_container)
            && !deferred_focus;
        let hidden_by_active_modal = crate::accessibility::hidden_by_active_modal(
            window.window_handle().window_id(),
            tag,
            cx,
        );
        let pending_focus = node.pending_text_input_focus;
        (
            decoration,
            control_area,
            is_modal_container,
            needs_focus_setup,
            hidden_by_active_modal,
            pending_focus,
            node.interactive.clone(),
        )
    };

    if decoration.clip {
        element = element.overflow_hidden().overflow_clips_corners();
    }
    if let Some(background) = decoration.background {
        element = element.bg(gpui::rgb(background));
    }
    if let Some(area) = control_area {
        element = element.window_control_area(area);
    }

    // Focus tracking and keyboard event listeners.
    let mut focus_child = None;
    if needs_focus_setup {
        let previous_focus_handle = tree
            .borrow()
            .nodes
            .get(&tag)
            .and_then(|node| node.focus_handle.clone());
        let handle = ensure_focus_handle(tree, focus_registry, tag, window, cx);
        let is_new_focus_handle = previous_focus_handle.as_ref() != handle.as_ref();
        let uses_external_focus = {
            let mut tree_mut = tree.borrow_mut();
            if let Some(node) = tree_mut.nodes.get_mut(&tag) {
                let tab_allowed = !hidden_by_active_modal
                    && !node.inherited.hidden_by_modal_sibling
                    && !node.inherited.hidden_by_hiding_ancestor
                    && !node.inherited.hidden_by_hidden_ancestor
                    && !node.inherited.hidden_by_accessible_ancestor;
                node.set_accessibility_tab_stop_allowed(tab_allowed);
                if pending_focus != Some(true) {
                    node.pending_text_input_focus = None;
                }
                node.focus_handle_is_external
            } else {
                false
            }
        };
        if let Some(handle) = handle {
            // An input handler's node must track focus itself: GPUI gives a
            // typed character's key listeners to the focused element alone.
            // When an interactive component supplies an external `FocusHandle`,
            // its embedded GPUI view owns `track_focus` and `handle_input`.
            if !uses_external_focus {
                if accessibility_active
                    || is_scroll
                    || is_text_input
                    || interactive.is_some()
                    || is_modal_container
                {
                    element = element.track_focus(&handle);
                    if let Some(component) = interactive {
                        element = element.child(crate::extensions::interactive::input_surface(
                            component,
                            handle.clone(),
                        ));
                    }
                } else {
                    focus_child = Some(div().absolute().size_0().track_focus(&handle));
                }
            }
            if let Some(focus) = pending_focus {
                if focus {
                    // Defer focus on a newly created or adopted handle until after
                    // flush_effects activates its on_focus listener; otherwise
                    // DrawPhase::Focus runs while the listener is still pending and
                    // never fires topFocus.
                    if is_new_focus_handle {
                        let tree_focus = tree.clone();
                        let expected_handle = handle.clone();
                        window.defer(cx, move |window, cx| {
                            let should_focus = {
                                let mut tree = tree_focus.borrow_mut();
                                match tree.nodes.get_mut(&tag) {
                                    Some(node)
                                        if node.pending_text_input_focus == Some(true)
                                            && node.focus_handle.as_ref()
                                                == Some(&expected_handle) =>
                                    {
                                        node.pending_text_input_focus = None;
                                        true
                                    }
                                    _ => false,
                                }
                            };
                            if should_focus {
                                expected_handle.focus(window, cx);
                            }
                        });
                    }
                } else if handle.is_focused(window) {
                    crate::focus_restore::blur_to_window_fallback(window, cx);
                }
            }
        }
        let tree_kd = tree.clone();
        let store_kd = store.clone();
        element = element.on_key_down(move |event: &KeyDownEvent, window, cx| {
            handle_node_key_down(&tree_kd, &store_kd, tag, event, window, cx);
        });
        let tree_ku = tree.clone();
        element = element.on_key_up(move |event: &KeyUpEvent, window, cx| {
            let (is_target, interactive, frame_hook) = {
                let tree = tree_ku.borrow();
                let node = tree.nodes.get(&tag);
                let is_target = node
                    .and_then(|n| n.focus_handle.as_ref())
                    .is_some_and(|h| h.is_focused(window));
                (
                    is_target,
                    node.and_then(|n| n.interactive.clone()),
                    tree.frame_hook.clone(),
                )
            };
            if is_target {
                let consumed =
                    interactive.is_some_and(|component| component.on_key_up(event, window, cx));
                if consumed {
                    crate::extensions::interactive::repaint(tag, cx);
                    cx.stop_propagation();
                } else {
                    dispatch_key(tag, "topKeyUp", &event.keystroke, false, window, cx);
                }
            }
            frame_hook.arm(window);
        });
        let tree_mod = tree.clone();
        element =
            element.on_modifiers_changed(move |event: &gpui::ModifiersChangedEvent, window, cx| {
                let (is_target, frame_hook) = {
                    let tree = tree_mod.borrow();
                    let is_target = tree
                        .nodes
                        .get(&tag)
                        .and_then(|n| n.focus_handle.as_ref())
                        .is_some_and(|h| h.is_focused(window));
                    (is_target, tree.frame_hook.clone())
                };
                if !is_target {
                    return;
                }
                for change in crate::modifier_keys::changes(window, &event.modifiers, cx) {
                    dispatch_modifier(tag, change, &event.modifiers, cx);
                }
                crate::modifier_keys::record(window, event.modifiers, cx);
                frame_hook.arm(window);
            });
    }

    // Visible portal Escape key listener.
    let portal_close_event = {
        let tree_ref = tree.borrow();
        tree_ref.nodes.get(&tag).and_then(|node| {
            crate::extensions::component_portal(&node.component, &node.extension_props)
                .filter(|portal| portal.visible)
                .and_then(|portal| portal.close_request_event)
        })
    };
    if let Some(close_event) = portal_close_event {
        let tree_esc = tree.clone();
        element = element.on_key_down(move |event: &KeyDownEvent, window, cx| {
            if event.keystroke.key != "escape" {
                return;
            }
            let (host, frame_hook) = {
                let tree = tree_esc.borrow();
                (tree.host.clone(), tree.frame_hook.clone())
            };
            host.dispatch_event(tag, &close_event, &serde_json::json!({}));
            frame_hook.arm(window);
            cx.stop_propagation();
        });
    }

    // ComponentRenderer `handles_keys` listener.
    let renderer_handles_keys =
        crate::extensions::component_renderer(&component).is_some_and(|renderer| {
            tree.borrow()
                .nodes
                .get(&tag)
                .is_some_and(|node| renderer.handles_keys(&node.component_node_shallow()))
        });
    if renderer_handles_keys {
        let comp_name = component.clone();
        let store_keys = store.clone();
        element = element.on_key_down(move |event: &KeyDownEvent, window, cx| {
            let Some(renderer) = crate::extensions::component_renderer(&comp_name) else {
                return;
            };
            let Some(store_entity) = store_keys.upgrade() else {
                return;
            };
            let handle = crate::extensions::StoreHandle::new(store_entity.downgrade());
            let (node_shallow, top_inset, animations_enabled, nodes, root_tags, retained) = {
                let store = store_entity.read(cx);
                let tree_ref = store.tree.borrow();
                let Some(node) = tree_ref.nodes.get(&tag) else {
                    return;
                };
                let nodes: std::collections::HashMap<i32, crate::extensions::NodeSnapshot> =
                    tree_ref
                        .nodes
                        .iter()
                        .map(|(&t, n)| (t, n.snapshot()))
                        .collect();
                let root_tags: Vec<i32> = tree_ref
                    .root_tags
                    .values()
                    .flat_map(|tags| tags.iter().copied())
                    .collect();
                (
                    node.component_node_shallow(),
                    store.top_inset,
                    !cx.reduce_motion() && !crate::animation_policy::animations_disabled(),
                    nodes,
                    root_tags,
                    store.retained_subtrees.clone(),
                )
            };
            let tree_view = crate::extensions::TreeView {
                nodes: std::borrow::Cow::Owned(nodes),
                root_tags,
                top_inset,
                animations_enabled,
                current: None,
                retained: &retained,
            };
            let handled = renderer.on_key_down(
                &node_shallow,
                &event.keystroke.key,
                &tree_view,
                &handle,
                window,
                cx,
            );
            if handled {
                cx.stop_propagation();
            }
        });
    }

    // Compute element style, state styles, pointer handlers, native surface,
    // gradient, and paragraph.
    let mut group_opacity = None;
    let (
        blend,
        isolated,
        resolved,
        handlers,
        os_owns_press,
        native_surface,
        gradient,
        dropped_gradient,
        mut text_overlay,
        hit_slop,
        cursor_style,
        gpui_transform,
        filter_json,
        needs_focus_notify,
        isolate_portal_wheel,
    ) = {
        let mut tree_mut = tree.borrow_mut();
        let Some(node) = tree_mut.nodes.get_mut(&tag) else {
            return div().size_0().into_any_element();
        };
        let cursor_style = node.cursor_style();
        let mut style_ref = style::to_refinement(&node.view);
        style_ref.mouse_cursor = cursor_style;
        if let Some(color) = node.animated_background_color {
            style_ref.background = Some(Fill::from(style::color(color)));
        }
        let radius_scale = scale_x.min(scale_y);
        style_ref.corner_radii.top_left = Some(px(node.view.border_radii.tl * radius_scale).into());
        style_ref.corner_radii.top_right =
            Some(px(node.view.border_radii.tr * radius_scale).into());
        style_ref.corner_radii.bottom_right =
            Some(px(node.view.border_radii.br * radius_scale).into());
        style_ref.corner_radii.bottom_left =
            Some(px(node.view.border_radii.bl * radius_scale).into());
        if let Some(shadows) = style_ref.box_shadow.as_mut() {
            for shadow in shadows {
                shadow.offset.x = px(f32::from(shadow.offset.x) * scale_x);
                shadow.offset.y = px(f32::from(shadow.offset.y) * scale_y);
                shadow.blur_radius = px(f32::from(shadow.blur_radius) * radius_scale);
                shadow.spread_radius = px(f32::from(shadow.spread_radius) * radius_scale);
            }
        }
        style_ref.position = Some(Position::Absolute);
        if decoration.display == Some(false) {
            style_ref.display = Some(Display::None);
        }
        let mut transition_offset_x = 0.0;
        if let (Some((t, _)), Some(progress)) = (transition, transition_progress) {
            let pose = t.pose_at(progress);
            if !is_boundary_root || is_portal {
                transition_offset_x = pose.offset_x * frame.w;
            }
            style_ref.opacity = Some(style_ref.opacity.unwrap_or(1.0) * pose.opacity);
        }
        style_ref.inset.left = Some(px(base_left + transition_offset_x).into());
        style_ref.inset.top = Some(px(base_top).into());
        style_ref.size.width = Some(px(frame.w * scale_x).into());
        style_ref.size.height = Some(px(frame.h * scale_y).into());
        if !node.children.is_empty() && style_ref.opacity.is_some_and(is_translucent) {
            group_opacity = style_ref.opacity.take();
        }
        let blend = crate::filter::blend_mode(node.view.mix_blend_mode);
        let isolated = node.view.isolate;
        *element.style() = style_ref;

        let needs_focus_notify = if node.state_styles.is_some() {
            node.sync_focus_state(window)
        } else {
            false
        };
        let resolved = node.resolved_state();
        if let Some(state) = &resolved {
            let animating = style::Animating {
                background: node.animated_background_color.is_some(),
                opacity: node.animated_opacity,
            };
            element
                .style()
                .refine(&state.refinement((scale_x, scale_y), animating));
        }

        let os_owns_press = cfg!(target_os = "windows") && control_area.is_some();
        let handlers = node.pointer_handlers(control_area, os_owns_press);
        let native_surface = node.native_surface.clone();
        let (gradient, dropped_gradient) = node.gradient_element(frame, (scale_x, scale_y));
        let hit_slop = node.view.hit_slop;
        let gpui_transform = node.gpui_transform((scale_x, scale_y));
        let filter_json = node.view.filter_json.clone();
        let isolate_portal_wheel = is_portal
            && !node.inherited.ignores_pointer
            && !matches!(
                node.view.pointer_events,
                crate::events::POINTER_EVENTS_NONE | crate::events::POINTER_EVENTS_BOX_NONE
            );

        let mut text_overlay = None;
        if let Some(paragraph) = node.paragraph.as_deref().cloned() {
            let mut scaled_paragraph = paragraph;
            scaled_paragraph.shadow_dx *= scale_x;
            scaled_paragraph.shadow_dy *= scale_y;
            scaled_paragraph.shadow_radius *= scale_x;
            for fragment in &mut scaled_paragraph.fragments {
                fragment.font_size = scaled_font_size(fragment.font_size, scale_y);
                fragment.line_height *= scale_y;
                fragment.letter_spacing *= scale_x;
                if fragment.is_attachment {
                    fragment.attachment_width *= scale_x;
                    fragment.attachment_height *= scale_y;
                }
                if let Some(color) = node.animated_text_color.or(node.state_text_color) {
                    fragment.color = color;
                }
            }
            if is_text_input {
                element = crate::builtins::textinput::render::paragraph_content(
                    node,
                    element,
                    &scaled_paragraph,
                    (scale_x, scale_y),
                    frame,
                );
            } else {
                let prepared = node.prepared_paragraph.as_deref().filter(|_| {
                    scale_x == 1.0
                        && scale_y == 1.0
                        && node.animated_text_color.or(node.state_text_color).is_none()
                });
                let radii = node.view.border_radii;
                let clip = decoration.clip || node.view.overflow_hidden;
                let overlay = node.children.is_empty()
                    && (!clip
                        || (radii.tl <= 0.0
                            && radii.tr <= 0.0
                            && radii.br <= 0.0
                            && radii.bl <= 0.0))
                    && element.style().display != Some(Display::None)
                    && element.style().opacity.is_none_or(|opacity| opacity >= 1.0);
                let (with_text, overlay) = crate::builtins::textinput::render::plain_paragraph(
                    node,
                    element,
                    &scaled_paragraph,
                    (scale_x, scale_y),
                    frame,
                    overlay,
                    prepared,
                );
                element = with_text;
                text_overlay = overlay.map(|parts| (parts, clip));
            }
        }
        if is_text_input {
            if let Some(boundary) = current_boundary {
                element = crate::builtins::textinput::render::caret_canvas(
                    node,
                    element,
                    boundary.clone(),
                    (scale_x, scale_y),
                );
            }
        }
        (
            blend,
            isolated,
            resolved,
            handlers,
            os_owns_press,
            native_surface,
            gradient,
            dropped_gradient,
            text_overlay,
            hit_slop,
            cursor_style,
            gpui_transform,
            filter_json,
            needs_focus_notify,
            isolate_portal_wheel,
        )
    };
    let _ = os_owns_press;
    if let Some(dropped_gradient) = dropped_gradient {
        cx.drop_image(dropped_gradient, Some(window));
    }
    if needs_focus_notify {
        cx.defer(crate::interaction::refresh_text_colors);
    }

    // Wire direct pointer listeners on `ScrollView` / window-control nodes, or
    // defer to `PointerArea<i32>` wrapper for ordinary nodes.
    let claims_area = control_area.is_some();
    let mut hover_on_stateful = Vec::new();
    if is_scroll || claims_area {
        for (button, down, up) in [
            (
                MouseButton::Right,
                handlers.right_down.clone(),
                handlers.right_up.clone(),
            ),
            (
                MouseButton::Left,
                handlers.left_down.clone(),
                handlers.left_up.clone(),
            ),
            (
                MouseButton::Middle,
                handlers.middle_down.clone(),
                handlers.middle_up.clone(),
            ),
        ] {
            for handler in down {
                element = element.on_mouse_down(button, move |event, window, cx| {
                    handler(&tag, event, window, cx)
                });
            }
            for handler in up {
                element = element.on_mouse_up(button, move |event, window, cx| {
                    handler(&tag, event, window, cx)
                });
            }
        }
        for handler in handlers.mouse_move.iter().cloned() {
            element =
                element.on_mouse_move(move |event, window, cx| handler(&tag, event, window, cx));
        }
        if !handlers.hover.is_empty() {
            hover_on_stateful = handlers.hover.clone();
        }
    }
    let pointer_area = (!is_scroll && !claims_area && !handlers.is_empty()).then_some(handlers);

    if !is_scroll {
        if let Some(focus_child) = focus_child {
            element = element.child(focus_child);
        }
    }
    if let Some(surface) = native_surface {
        element = element.child(crate::native_surface::NativeSurfaceElement { surface });
    }
    if let Some(gradient) = gradient {
        element = element.child(gradient);
    }

    // Children / unified direct Yoga-culled ScrollView / HostObject / ComponentRenderer.
    if let Some(scroll) = scroll {
        let (content_width, content_height) = scroll.content_size;
        let offset = scroll_offset;

        let sf = window.scale_factor().max(1.0);
        let snap = |v: f32| (v * sf).round() / sf;
        let content = div()
            .relative()
            .flex_none()
            .w(px(content_width.max(frame.w) * scale_x))
            .h(px(content_height.max(frame.h) * scale_y))
            .left(px(snap(-offset.x * scale_x)))
            .top(px(snap(-offset.y * scale_y)))
            .children(child_elements);

        element = element.overflow_hidden().overflow_clips_corners();

        if scroll.enabled {
            let (
                scroller,
                existing_indicator,
                existing_horizontal,
                existing_config_key,
                bar_tag,
                bar_spec,
                handle_clone,
                programmatic_clone,
                position_clone,
            ) = {
                let mut tree_mut = tree.borrow_mut();
                let node = tree_mut.nodes.get_mut(&tag).expect("scroll node exists");
                let parts = node.parts_mut();
                let scroller = Rc::new(DirectScroller::new(
                    tag,
                    parts.position.clone(),
                    parts.handle.clone(),
                    parts.sync_generation.clone(),
                    parts.sync_pending.clone(),
                    parts.emit.clone(),
                    Duration::from_secs_f32(scroll.event_throttle_ms.max(0.0) / 1000.0),
                    (scale_x, scale_y),
                    scroll.event.clone(),
                    scroll.horizontal,
                    scroll.snap.clone(),
                    parts.gesture.clone(),
                    parts.pin_to_end_active.clone(),
                    scroll.deceleration,
                    current_boundary.map(Entity::downgrade),
                    tree.clone(),
                ));
                (
                    scroller,
                    parts.indicator.clone(),
                    parts.indicator_horizontal,
                    parts.indicator_config_key.clone(),
                    parts.scrollbar_tag,
                    parts.scrollbar.clone(),
                    parts.handle.clone(),
                    parts.programmatic.clone(),
                    parts.position.clone(),
                )
            };

            let bar_scroller = scroller.clone();

            let mut wheel_handlers = PointerHandlers::<Rc<DirectScroller>>::default();
            wheel_handlers.wheel.push(Rc::new(
                |scroller: &Rc<DirectScroller>, event: &gpui::ScrollEvent, window, cx| {
                    scroller.handle_wheel_event(event, window, cx);
                },
            ));

            let viewport_box = div()
                .absolute()
                .top_0()
                .left_0()
                .size_full()
                .overflow_hidden()
                .child(content);
            element = element.child(PointerArea::new(
                viewport_box,
                scroller,
                Rc::new(wheel_handlers),
                [0.0; 4],
                None,
            ));

            if scroll.indicator {
                let horizontal = scroll.horizontal;
                let needs_new = existing_indicator.is_none() || existing_horizontal != horizontal;
                let config_key = crate::node_view::IndicatorConfigKey {
                    bar_spec: bar_spec.clone(),
                    bar_tag,
                    content_size: scroll.content_size,
                    viewport_size: (frame.w, frame.h),
                    scale: (scale_x, scale_y),
                    event: scroll.event.clone(),
                    event_throttle_bits: scroll.event_throttle_ms.to_bits(),
                    snap: scroll.snap.clone(),
                };
                let needs_update = needs_new || existing_config_key.as_ref() != Some(&config_key);
                let indicator = if needs_new {
                    if let Some(old) = existing_indicator {
                        old.update(cx, |indicator, cx| {
                            indicator.cancel_drag(window, cx);
                        });
                    }
                    let created = cx.new(|_| {
                        crate::scroll_indicator::ScrollIndicator::new(
                            handle_clone,
                            horizontal,
                            programmatic_clone,
                        )
                    });
                    if let Some(node) = tree.borrow_mut().nodes.get_mut(&tag) {
                        let parts = node.parts_mut();
                        parts.indicator = Some(created.clone());
                        parts.indicator_horizontal = horizontal;
                    }
                    created
                } else {
                    existing_indicator.unwrap()
                };

                if needs_update {
                    let (host, frame_hook) = {
                        let tree_ref = tree.borrow();
                        (tree_ref.host.clone(), tree_ref.frame_hook.clone())
                    };
                    let emit: crate::scroll_indicator::EmitEvent =
                        Rc::new(move |event, window, _cx| {
                            let offset = position_clone.get();
                            let payload = serde_json::json!({
                                "contentOffset": {"x": offset.x, "y": offset.y},
                            });
                            host.dispatch_event(tag, event, &payload);
                            if let Some(bar_tag) = bar_tag {
                                let thumb = event.replacen("topScrollBar", "topScrollBarThumb", 1);
                                host.dispatch_event(bar_tag, &thumb, &payload);
                            }
                            frame_hook.arm(window);
                        });
                    let (viewport_main, max_offset_main) = if horizontal {
                        (
                            frame.w * scale_x,
                            (content_width - frame.w).max(0.0) * scale_x,
                        )
                    } else {
                        (
                            frame.h * scale_y,
                            (content_height - frame.h).max(0.0) * scale_y,
                        )
                    };
                    indicator.update(cx, |indicator, cx| {
                        indicator.configure(bar_spec, bar_scroller, emit, window, cx);
                        indicator.set_extents(viewport_main, max_offset_main);
                    });
                    if let Some(node) = tree.borrow_mut().nodes.get_mut(&tag) {
                        node.parts_mut().indicator_config_key = Some(config_key);
                    }
                }
                element = element.child(indicator);
            } else {
                if let Some(indicator) = existing_indicator {
                    indicator.update(cx, |indicator, cx| {
                        indicator.cancel_drag(window, cx);
                    });
                }
                if let Some(node) = tree.borrow_mut().nodes.get_mut(&tag) {
                    let parts = node.parts_mut();
                    parts.indicator = None;
                    parts.indicator_config_key = None;
                }
            }
        } else {
            let existing_indicator = tree
                .borrow_mut()
                .nodes
                .get_mut(&tag)
                .and_then(|node| node.scroll_parts.as_mut())
                .and_then(|parts| {
                    parts.indicator_config_key = None;
                    parts.indicator.take()
                });
            if let Some(indicator) = existing_indicator {
                indicator.update(cx, |indicator, cx| {
                    indicator.cancel_drag(window, cx);
                });
            }
            // Disabled ScrollView: plain clipped container.
            element = element.child(
                div()
                    .absolute()
                    .top_0()
                    .left_0()
                    .size_full()
                    .overflow_hidden()
                    .child(content),
            );
        }
    } else if let Some((chrome, overlay)) = host_elements {
        element = element
            .children(chrome)
            .children(child_elements)
            .children(overlay);
    } else if let Some((renderer_and_node, content)) = renderer_content {
        // Preserve PR #17 hidden/transparent ActivityIndicatorView RAF suppression.
        if component == crate::builtins::activity_indicator::COMPONENT {
            let spins_visible = {
                let tree_ref = tree.borrow();
                tree_ref.nodes.get(&tag).is_some_and(|node| {
                    crate::builtins::activity_indicator::spins(&node.extension_props, cx)
                        && !tree_ref.in_transparent_subtree(tag)
                })
            };
            if spins_visible {
                window.request_animation_frame();
            }
        }

        let painted: Vec<AnyElement> = content.into_iter().chain(child_elements).collect();
        let painted = match &renderer_and_node {
            Some((renderer, cnode)) => renderer.children(cnode, painted, window, cx),
            None => painted,
        };
        if mask_children && !painted.is_empty() {
            let mut painted = painted.into_iter();
            let mask = painted.next().expect("a mask child");
            element = element.child(crate::filter::Masked::new(mask, painted.collect()));
        } else {
            element = element.children(painted);
        }

        // Multiline / single-line TextInput wheel scroll.
        if is_text_input {
            let multiline = tree
                .borrow()
                .nodes
                .get(&tag)
                .is_some_and(|n| n.input().multiline);
            let tree_ti = tree.clone();
            if multiline {
                element = element.on_scroll(move |event: &gpui::ScrollEvent, window, cx| {
                    if !crate::wheel::scroll_layer_contains(tag, event.position, window, cx) {
                        return;
                    }
                    let delta = match &event.delta {
                        gpui::ScrollDelta::Pixels(delta) => f32::from(delta.y),
                        gpui::ScrollDelta::Lines(lines) => lines.y * 40.0,
                    };
                    let (moved, payload, host, frame_hook) = {
                        let mut tree = tree_ti.borrow_mut();
                        let host = tree.host.clone();
                        let frame_hook = tree.frame_hook.clone();
                        if let Some(node) = tree.nodes.get_mut(&tag) {
                            let before = node.input().scroll_y;
                            let payload = crate::builtins::textinput::input::scroll_input_to_node(
                                node,
                                before - delta,
                            );
                            (node.input().scroll_y != before, payload, host, frame_hook)
                        } else {
                            (false, None, host, frame_hook)
                        }
                    };
                    if let Some(payload) = payload {
                        host.dispatch_event(tag, "topScroll", &payload);
                        frame_hook.arm(window);
                    }
                    if moved {
                        notify_tag(&tree_ti, tag, cx);
                        cx.stop_propagation();
                    }
                });
            } else {
                element = element.on_scroll(move |event: &gpui::ScrollEvent, window, cx| {
                    if !crate::wheel::scroll_layer_contains(tag, event.position, window, cx) {
                        return;
                    }
                    let delta = match &event.delta {
                        gpui::ScrollDelta::Pixels(delta) => {
                            let x = f32::from(delta.x);
                            if x.abs() > 0.0 {
                                x
                            } else {
                                f32::from(delta.y)
                            }
                        }
                        gpui::ScrollDelta::Lines(lines) => {
                            if lines.x.abs() > 0.0 {
                                lines.x * 40.0
                            } else {
                                lines.y * 40.0
                            }
                        }
                    };
                    let moved = {
                        let mut tree = tree_ti.borrow_mut();
                        if let Some(node) = tree.nodes.get_mut(&tag) {
                            let viewport = (node.frame.w
                                - node.view.content_insets.left
                                - node.view.content_insets.right)
                                .max(0.0);
                            let natural_width =
                                crate::builtins::textinput::input::natural_width(node);
                            let max_offset = (natural_width - viewport).max(0.0);
                            let next = (node.input().scroll_x - delta).clamp(0.0, max_offset);
                            if (next - node.input().scroll_x).abs() > f32::EPSILON {
                                node.input_mut().scroll_x = next;
                                true
                            } else {
                                false
                            }
                        } else {
                            false
                        }
                    };
                    if moved {
                        notify_tag(&tree_ti, tag, cx);
                        cx.stop_propagation();
                    }
                });
            }
        }
    }

    // Borders, outlines, and keyboard focus ring.
    {
        let tree_ref = tree.borrow();
        if let Some(node) = tree_ref.nodes.get(&tag) {
            element = append_borders_and_outlines(
                tree,
                &tree_ref,
                node,
                element,
                frame,
                (scale_x, scale_y),
                resolved.as_ref(),
                window,
                cx,
            );
        }
    }

    if isolate_portal_wheel {
        element = element.on_scroll(|_event: &gpui::ScrollEvent, _window, cx| {
            cx.stop_propagation();
        });
    }

    // Gate `.id(tag)` and `a11y` attributes on `accessibility_active`,
    // stateful hover listeners, or host/extension components whose inner GPUI
    // elements may reuse static string element IDs across sibling instances.
    let has_component_renderer = crate::extensions::component_renderer(&component).is_some();
    let needs_stateful_id = accessibility_active
        || !hover_on_stateful.is_empty()
        || has_host_component
        || has_component_renderer;
    let element_any = if needs_stateful_id {
        let mut stateful = element.id(tag);
        if !hover_on_stateful.is_empty() {
            stateful = stateful.on_hover(move |hovered: &bool, window, cx| {
                for handler in &hover_on_stateful {
                    handler(&tag, *hovered, window, cx);
                }
            });
        }
        if accessibility_active {
            let tree_ref = tree.borrow();
            if let Some(node) = tree_ref.nodes.get(&tag) {
                stateful = apply_accessibility_attributes(
                    &tree_ref,
                    node,
                    stateful,
                    decoration,
                    hidden_by_active_modal,
                    is_enabled_scroll,
                );
            }
        }
        match text_overlay.take() {
            Some(((painter, offset, size), clip)) => {
                crate::text::ParagraphOverlay::new(stateful, painter, offset, size, clip)
                    .into_any_element()
            }
            None => stateful.into_any_element(),
        }
    } else {
        match text_overlay.take() {
            Some(((painter, offset, size), clip)) => {
                crate::text::ParagraphOverlay::new(element, painter, offset, size, clip)
                    .into_any_element()
            }
            None => element.into_any_element(),
        }
    };

    let element_any = match pointer_area {
        Some(handlers) => {
            PointerArea::new(element_any, tag, handlers, hit_slop, cursor_style).into_any_element()
        }
        None => element_any,
    };
    let element_any = match gpui_transform {
        Some(matrix) => crate::transform::Transformed::new(element_any, matrix).into_any_element(),
        None => element_any,
    };
    let element_any = crate::filter::parse(&filter_json).into_iter().fold(
        element_any,
        |element, step| match step {
            crate::filter::Step::Color(filter) => {
                crate::filter::Filtered::new(element, filter).into_any_element()
            }
            step => crate::filter::Grouped::with_step(element, step).into_any_element(),
        },
    );
    if group_opacity.is_some() || blend != gpui::BlendMode::Normal || isolated {
        crate::filter::Grouped::blended(element_any, group_opacity.unwrap_or(1.0), blend, isolated)
            .into_any_element()
    } else {
        element_any
    }
}

/// Renders `children` of a node, applying recursive Yoga viewport culling when
/// `cull_rect` is `Some` and preserving `focused_path`, `native_surface`,
/// `HAS_TRANSITION`, and `HAS_NATIVE_ROOT`.
#[allow(clippy::too_many_arguments)]
fn render_children(
    tree: &Rc<RefCell<NodeTree>>,
    focus_registry: &WeakEntity<FocusRegistry>,
    store: &WeakEntity<ViewStore>,
    children: &[i32],
    has_native: bool,
    cull_rect: Option<RectF>,
    focused_path: &[i32],
    window: &mut Window,
    cx: &mut App,
) -> Vec<AnyElement> {
    let mut above = None;
    let mut out = Vec::with_capacity(children.len());
    for &child_tag in children {
        let (is_slot, should_cull, child_cull_rect, surface_after) = {
            let tree_ref = tree.borrow();
            let Some(child) = tree_ref.nodes.get(&child_tag) else {
                continue;
            };
            if child.component == crate::builtins::native_slot::COMPONENT {
                (true, false, None, None)
            } else {
                let child_frame = child.own_layout_frame_cached();
                let mut cull = false;
                if let Some(rect) = cull_rect {
                    let never_cull = focused_path.contains(&child_tag)
                        || child.native_surface_descendants > 0
                        || child.subtree_flags.intersects(
                            SubtreeFlags::HAS_TRANSITION.union(SubtreeFlags::HAS_NATIVE_ROOT),
                        );
                    if !never_cull {
                        let bounds_in_parent = RectF {
                            x: child.subtree_bounds.x + child_frame.x,
                            y: child.subtree_bounds.y + child_frame.y,
                            w: child.subtree_bounds.w,
                            h: child.subtree_bounds.h,
                        };
                        if !rects_intersect(bounds_in_parent, rect) {
                            cull = true;
                        }
                    }
                }
                let next_cull = if cull {
                    None
                } else {
                    cull_rect.and_then(|rect| {
                        // Conservative: if child has a transform, disable
                        // culling inside its descendants (the child itself was
                        // already AABB-culled above).
                        if child.gpui_transform((1.0, 1.0)).is_some() {
                            None
                        } else {
                            Some(RectF {
                                x: rect.x - child_frame.x,
                                y: rect.y - child_frame.y,
                                w: rect.w,
                                h: rect.h,
                            })
                        }
                    })
                };
                let surface = if has_native {
                    tree_ref.surface_after(child_tag)
                } else {
                    None
                };
                (false, cull, next_cull, surface)
            }
        };
        if is_slot || should_cull {
            continue;
        }
        let element = render_node(
            tree,
            focus_registry,
            store,
            None,
            child_tag,
            child_cull_rect,
            focused_path,
            false,
            window,
            cx,
        );
        let element = match above {
            Some(surface) => {
                crate::native_surface::OnSurface::new(element, surface).into_any_element()
            }
            None => element,
        };
        if has_native {
            above = surface_after.or(above);
        }
        out.push(element);
    }
    out
}

/// Projects `cull_rect` (already in `tag`'s local space) through `tag`'s own
/// clipping box if `tag` clips its children.
fn project_cull_rect_for_node(
    tree: &Rc<RefCell<NodeTree>>,
    tag: i32,
    frame: RectF,
    cull_rect: Option<RectF>,
) -> Option<RectF> {
    let rect = cull_rect?;
    let tree_ref = tree.borrow();
    let node = tree_ref.nodes.get(&tag)?;
    if node.gpui_transform((1.0, 1.0)).is_some() {
        return None;
    }
    if clips_children(node) {
        Some(intersect_rect(
            rect,
            RectF {
                x: 0.0,
                y: 0.0,
                w: frame.w.max(0.0),
                h: frame.h.max(0.0),
            },
        ))
    } else {
        Some(rect)
    }
}

fn active_transition_offset_x(node: &RNNode, frame_w: f32, cx: &App) -> f32 {
    if cx.reduce_motion() || crate::animation_policy::animations_disabled() {
        return 0.0;
    }
    let Some((transition, started_at)) = node.transition.as_deref().copied() else {
        return 0.0;
    };
    let progress = transition.progress_now(started_at);
    transition.pose_at(progress).offset_x * frame_w
}

/// Creates or toggles the OS native surface for `tag`, dropping `NodeTree`
/// borrows before invoking `NativeSurface::new` / `component.create_view`.
fn show_native_surface_for_tag(
    tree: &Rc<RefCell<NodeTree>>,
    tag: i32,
    visible: bool,
    window: &mut Window,
    cx: &mut App,
) {
    let (needs_create, existing, host_cx, component_name) = {
        let tree_ref = tree.borrow();
        let Some(node) = tree_ref.nodes.get(&tag) else {
            return;
        };
        if !node.renders_native_surface {
            return;
        }
        (
            node.native_surface.is_none() && visible,
            node.native_surface.clone(),
            node.host_context(),
            node.component.clone(),
        )
    };
    let surface = if needs_create {
        let taken = {
            let mut tree_mut = tree.borrow_mut();
            tree_mut
                .nodes
                .get_mut(&tag)
                .and_then(|node| node.host_component.take())
        };
        let Some(mut component) = taken else {
            return;
        };
        let created = crate::native_surface::NativeSurface::new(window, cx).and_then(|surface| {
            let (host_cx, _scope) = host_cx.enter(cx);
            let view = component.create_view(&surface.parent(), window, host_cx)?;
            surface.attach(view)?;
            Ok(surface)
        });
        let stored = match created {
            Ok(surface) => {
                let surface = Rc::new(surface);
                if let Some(node) = tree.borrow_mut().nodes.get_mut(&tag) {
                    node.host_component = Some(component);
                    node.native_surface = Some(surface.clone());
                }
                // Ancestor boundaries need to repaint so siblings painted after
                // this native view move onto the composition surface above it.
                notify_ancestor_boundaries(tree, tag, cx);
                Some(surface)
            }
            Err(error) => {
                if let Some(node) = tree.borrow_mut().nodes.get_mut(&tag) {
                    node.host_component = Some(component);
                }
                log::error!(
                    "[native-view] tag {} ({}) initialization failed: {error:#}",
                    tag,
                    component_name
                );
                None
            }
        };
        stored
    } else {
        existing
    };
    if let Some(surface) = surface {
        if let Err(error) = surface.set_visible(visible) {
            log::error!("[native-view] tag {} visibility: {error:#}", tag);
        }
    }
}

fn notify_ancestor_boundaries(tree: &Rc<RefCell<NodeTree>>, tag: i32, cx: &mut App) {
    let mut dirty = crate::node_tree::DirtyBoundaries::default();
    {
        let tree_ref = tree.borrow();
        let mut cursor = tree_ref.nodes.get(&tag).and_then(|n| n.parent);
        while let Some(p) = cursor {
            dirty.mark_tag(&tree_ref, p);
            cursor = tree_ref.nodes.get(&p).and_then(|n| n.parent);
        }
    }
    dirty.flush(cx);
}

/// Transfers `DesktopScrollBar` props directly onto its nearest ancestor
/// `ScrollView` in `NodeTree`.
fn hand_scrollbar_to_scroll_view(tree: &Rc<RefCell<NodeTree>>, tag: i32, cx: &mut App) {
    let changed_scroll_tag = {
        let mut tree_mut = tree.borrow_mut();
        let Some(spec) = tree_mut
            .nodes
            .get(&tag)
            .map(|n| crate::scroll_indicator::ScrollbarSpec::from_props(&n.extension_props))
        else {
            return;
        };
        let mut ancestor = tree_mut.nodes.get(&tag).and_then(|n| n.parent);
        let mut scroll_tag = None;
        while let Some(p) = ancestor {
            if let Some(node) = tree_mut.nodes.get(&p) {
                if node.scroll.is_some() {
                    scroll_tag = Some(p);
                    break;
                }
                ancestor = node.parent;
            } else {
                break;
            }
        }
        let Some(scroll_tag) = scroll_tag else {
            return;
        };
        let scroll_node = tree_mut.nodes.get_mut(&scroll_tag).unwrap();
        let parts = scroll_node.parts_mut();
        if parts.scrollbar != spec || parts.scrollbar_tag != Some(tag) {
            parts.scrollbar = spec;
            parts.scrollbar_tag = Some(tag);
            Some(scroll_tag)
        } else {
            None
        }
    };
    if let Some(scroll_tag) = changed_scroll_tag {
        let tree_notify = tree.clone();
        cx.defer(move |cx| notify_tag(&tree_notify, scroll_tag, cx));
    }
}

fn handle_node_key_down(
    tree: &Rc<RefCell<NodeTree>>,
    store: &WeakEntity<ViewStore>,
    tag: i32,
    event: &KeyDownEvent,
    window: &mut Window,
    cx: &mut App,
) {
    let (
        is_target,
        component,
        accessible,
        has_explicit_role,
        role,
        shallow,
        escape_target,
        frame_hook,
        interactive,
    ) = {
        let tree_ref = tree.borrow();
        let Some(node) = tree_ref.nodes.get(&tag) else {
            return;
        };
        let is_target = node
            .focus_handle
            .as_ref()
            .is_some_and(|handle| handle.is_focused(window));
        (
            is_target,
            node.component.clone(),
            node.view.accessible,
            !node.view.accessibility_role.is_empty(),
            node.accessibility_role(),
            node.component_node_shallow(),
            tree_ref.accessibility_escape_target(tag),
            tree_ref.frame_hook.clone(),
            node.interactive.clone(),
        )
    };

    if is_target {
        let claimant =
            interactive.filter(|component| component.claims_keystroke(&event.keystroke, cx));
        if let Some(component) = claimant {
            crate::focus_modality::clear_keyboard_navigation(window, cx);
            component.on_key_down(event, window, cx);
            crate::extensions::interactive::repaint(tag, cx);
            frame_hook.arm(window);
            cx.stop_propagation();
            return;
        }
        dispatch_key(
            tag,
            "topKeyDown",
            &event.keystroke,
            event.is_held,
            window,
            cx,
        );
        if component == "TextInput" {
            let m = event.keystroke.modifiers;
            if event.keystroke.key_char.is_none() || m.control || m.platform || m.alt {
                crate::builtins::textinput::input::settle_native_event_by_tag(tree, tag);
            }
            dispatch_key(
                tag,
                "topKeyPress",
                &event.keystroke,
                event.is_held,
                window,
                cx,
            );
        }
    }
    let nav_modifiers = event.keystroke.modifiers;
    if !event.is_held
        && !nav_modifiers.control
        && !nav_modifiers.platform
        && !nav_modifiers.alt
        && !nav_modifiers.shift
        && focus_adjacent_semantic_sibling(tree, tag, &event.keystroke.key, window, cx)
    {
        cx.stop_propagation();
    }
    if !event.is_held
        && !nav_modifiers.control
        && !nav_modifiers.platform
        && !nav_modifiers.alt
        && !nav_modifiers.shift
        && matches!(event.keystroke.key.as_str(), "enter" | "space")
        && !crate::focus_modality::is_key_activation_suppressed(
            window,
            event.keystroke.key.as_str(),
            cx,
        )
        && component != "TextInput"
        && !crate::extensions::interactive::focused_takes_text(window, cx)
        && match role {
            Some(
                Role::Button
                | Role::DefaultButton
                | Role::CheckBox
                | Role::RadioButton
                | Role::Switch
                | Role::Link
                | Role::Tab,
            ) => true,
            _ => accessible && !has_explicit_role,
        }
    {
        let activated = crate::extensions::component_renderer(&component).is_some_and(|renderer| {
            let handle = crate::extensions::StoreHandle::new(store.clone());
            renderer.activate(&shallow, &handle, window, cx)
        });
        if !activated {
            dispatch_accessibility_event(tag, "click", &serde_json::json!({}), window, cx);
        }
        cx.stop_propagation();
    }
    if event.keystroke.key == "escape" {
        if let Some(escape_tag) = escape_target {
            dispatch_accessibility_event(
                escape_tag,
                "accessibilityEscape",
                &serde_json::json!({}),
                window,
                cx,
            );
            cx.stop_propagation();
        }
    }
    let primary_modifier = if cfg!(target_os = "macos") {
        event.keystroke.modifiers.platform
            && !event.keystroke.modifiers.control
            && !event.keystroke.modifiers.alt
    } else {
        event.keystroke.modifiers.control
            && !event.keystroke.modifiers.platform
            && !event.keystroke.modifiers.alt
    };
    if component == "TextInput" && primary_modifier {
        let shift = event.keystroke.modifiers.shift;
        match event.keystroke.key.as_str() {
            "a" if !shift => {
                crate::builtins::textinput::input::select_all_by_tag(tree, tag, window, cx);
                cx.stop_propagation();
            }
            "c" if !shift => {
                crate::builtins::textinput::input::copy_selection_by_tag(tree, tag, cx);
                cx.stop_propagation();
            }
            "x" if !shift => {
                crate::builtins::textinput::input::cut_selection_by_tag(tree, tag, window, cx);
                cx.stop_propagation();
            }
            "v" => {
                crate::builtins::textinput::input::paste_clipboard_by_tag(tree, tag, window, cx);
                cx.stop_propagation();
            }
            "z" if !shift => {
                if crate::builtins::textinput::input::is_editable_by_tag(tree, tag) {
                    crate::builtins::textinput::input::undo_by_tag(tree, tag, window, cx);
                    cx.stop_propagation();
                }
            }
            "z" if shift => {
                if crate::builtins::textinput::input::is_editable_by_tag(tree, tag) {
                    crate::builtins::textinput::input::redo_by_tag(tree, tag, window, cx);
                    cx.stop_propagation();
                }
            }
            "y" if !shift && !cfg!(target_os = "macos") => {
                if crate::builtins::textinput::input::is_editable_by_tag(tree, tag) {
                    crate::builtins::textinput::input::redo_by_tag(tree, tag, window, cx);
                    cx.stop_propagation();
                }
            }
            _ => {}
        }
    }
    if component == "TextInput"
        && crate::builtins::textinput::input::handle_key_by_tag(
            tree,
            tag,
            &event.keystroke.key,
            event.keystroke.modifiers,
            window,
            cx,
        )
    {
        cx.stop_propagation();
    }
    frame_hook.arm(window);
    if is_target && crate::focus_modality::handle_tab_navigation(event, window, cx) {
        cx.stop_propagation();
    }
}

/// Applies the `TransformationMatrix` captured during prepaint so a deferred
/// element paints in the exact transformed coordinate space of its source node.
struct DynamicTransform {
    child: AnyElement,
    transform: Rc<Cell<TransformationMatrix>>,
    suppress_hitboxes: bool,
}

impl IntoElement for DynamicTransform {
    type Element = Self;

    fn into_element(self) -> Self::Element {
        self
    }
}

impl Element for DynamicTransform {
    type RequestLayoutState = ();
    type PrepaintState = ();

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static core::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, Self::RequestLayoutState) {
        (self.child.request_layout(window, cx), ())
    }

    fn prepaint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        _bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        window: &mut Window,
        cx: &mut App,
    ) {
        let matrix = self.transform.get();
        let child = &mut self.child;
        let mut run = |window: &mut Window| {
            window.with_transformation(matrix, |window| {
                child.prepaint(window, cx);
            });
        };
        if self.suppress_hitboxes {
            window.without_hitboxes(run);
        } else {
            run(window);
        }
    }

    fn paint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        _bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        _prepaint: &mut Self::PrepaintState,
        window: &mut Window,
        cx: &mut App,
    ) {
        let matrix = self.transform.get();
        let child = &mut self.child;
        window.with_transformation(matrix, |window| {
            child.paint(window, cx);
        });
    }
}

enum DeferredMask {
    None,
    LiveFocusRing {
        tree: Rc<RefCell<NodeTree>>,
        tag: i32,
    },
}

/// Defers drawing of an element at `priority` while preserving the active
/// `TransformationMatrix` and optional live scroll `ClipMask`.
pub(crate) struct DeferredTransformed {
    child: Option<AnyElement>,
    transform: Rc<Cell<TransformationMatrix>>,
    priority: usize,
    mask: DeferredMask,
}

impl DeferredTransformed {
    pub(crate) fn new(child: impl IntoElement, priority: usize, suppress_hitboxes: bool) -> Self {
        Self::with_mask(child, priority, DeferredMask::None, suppress_hitboxes)
    }

    fn for_focus_ring(
        child: impl IntoElement,
        priority: usize,
        tree: Rc<RefCell<NodeTree>>,
        tag: i32,
    ) -> Self {
        Self::with_mask(
            child,
            priority,
            DeferredMask::LiveFocusRing { tree, tag },
            true,
        )
    }

    fn with_mask(
        child: impl IntoElement,
        priority: usize,
        mask: DeferredMask,
        suppress_hitboxes: bool,
    ) -> Self {
        let transform = Rc::new(Cell::new(TransformationMatrix::unit()));
        let wrapped = DynamicTransform {
            child: child.into_any_element(),
            transform: transform.clone(),
            suppress_hitboxes,
        };
        Self {
            child: Some(wrapped.into_any_element()),
            transform,
            priority,
            mask,
        }
    }
}

impl IntoElement for DeferredTransformed {
    type Element = Self;

    fn into_element(self) -> Self::Element {
        self
    }
}

impl Element for DeferredTransformed {
    type RequestLayoutState = ();
    type PrepaintState = ();

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static core::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, Self::RequestLayoutState) {
        let layout_id = self
            .child
            .as_mut()
            .expect("deferred element exists during layout")
            .request_layout(window, cx);
        (layout_id, ())
    }

    fn prepaint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        _bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        window: &mut Window,
        _cx: &mut App,
    ) {
        self.transform.set(window.transformation());
        let child = self
            .child
            .take()
            .expect("deferred element exists during prepaint");
        let offset = window.element_offset();
        let content_mask = match &self.mask {
            DeferredMask::None => None,
            DeferredMask::LiveFocusRing { tree, tag } => {
                let tree_ref = tree.borrow();
                tree_ref
                    .nodes
                    .get(tag)
                    .and_then(|node| focus_ring_scroll_clip(&tree_ref, node))
            }
        };
        window.defer_draw(child, offset, self.priority, content_mask);
    }

    fn paint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        _bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        _prepaint: &mut Self::PrepaintState,
        _window: &mut Window,
        _cx: &mut App,
    ) {
    }
}

/// Computes the deferred draw priority for `node`'s default focus ring
/// (`101` inside portals/overlays, `50` in normal window content).
fn focus_ring_priority(tree: &NodeTree, node: &RNNode) -> usize {
    if tree.portal_tags.contains(&node.tag) || tree.overlay_surfaces.contains(&node.surface_id) {
        return 101;
    }
    let mut cursor = node.parent;
    while let Some(ancestor_tag) = cursor {
        if tree.portal_tags.contains(&ancestor_tag) {
            return 101;
        }
        cursor = tree.nodes.get(&ancestor_tag).and_then(|n| n.parent);
    }
    50
}

/// Computes the live intersected window-space clip mask of any enclosing
/// enabled `ScrollView`s up to the nearest portal boundary.
fn focus_ring_scroll_clip(tree: &NodeTree, node: &RNNode) -> Option<ClipMask<Pixels>> {
    let mut scroll_clip: Option<Bounds<Pixels>> = None;
    let mut cursor = node.parent;
    while let Some(ancestor_tag) = cursor {
        let Some(ancestor) = tree.nodes.get(&ancestor_tag) else {
            break;
        };
        if ancestor.scroll.as_ref().is_some_and(|s| s.enabled) {
            let origin = ancestor.absolute_origin();
            let (sx, sy) = ancestor.cumulative_scale();
            let rect = (
                f32::from(origin.x),
                f32::from(origin.y),
                ancestor.frame.w * sx,
                ancestor.frame.h * sy,
            );
            let (tx, ty, tw, th) = tree.transformed_bounds(ancestor_tag, rect);
            let zoom = crate::desktop::zoom::get(ancestor.surface_id);
            let (offset_x, offset_y) = ancestor.window_offset();
            let bounds = Bounds {
                origin: point(px(tx * zoom + offset_x), px(ty * zoom + offset_y)),
                size: gpui::size(px((tw * zoom).max(0.0)), px((th * zoom).max(0.0))),
            };
            scroll_clip = Some(match scroll_clip {
                Some(existing) => existing.intersect(&bounds),
                None => bounds,
            });
        }
        if tree.portal_tags.contains(&ancestor_tag) {
            break;
        }
        cursor = ancestor.parent;
    }
    scroll_clip.map(ClipMask::new)
}

fn outline_edge_rules(
    width: f32,
    height: f32,
    outline_offset: f32,
    outline_width: f32,
    scale: (f32, f32),
    color: u32,
    style: u8,
) -> Vec<gpui::Div> {
    let (scale_x, scale_y) = scale;
    let owx = outline_width * scale_x;
    let owy = outline_width * scale_y;
    let ox = outline_offset * scale_x;
    let oy = outline_offset * scale_y;
    let x = -ox - owx;
    let y = -oy - owy;
    let mut rules = Vec::new();
    rules.extend(rule_segments(
        x,
        y,
        width + 2.0 * (ox + owx),
        owy,
        true,
        color,
        style,
    ));
    rules.extend(rule_segments(
        x,
        height + oy,
        width + 2.0 * (ox + owx),
        owy,
        true,
        color,
        style,
    ));
    rules.extend(rule_segments(
        x,
        y + owy,
        height + 2.0 * oy,
        owx,
        false,
        color,
        style,
    ));
    rules.extend(rule_segments(
        width + ox,
        y + owy,
        height + 2.0 * oy,
        owx,
        false,
        color,
        style,
    ));
    rules
}

#[allow(clippy::too_many_arguments)]
fn append_borders_and_outlines(
    tree_rc: &Rc<RefCell<NodeTree>>,
    tree: &NodeTree,
    node: &RNNode,
    mut element: gpui::Div,
    frame: RectF,
    scale: (f32, f32),
    resolved: Option<&style::StateStyle>,
    window: &Window,
    cx: &App,
) -> gpui::Div {
    let (scale_x, scale_y) = scale;
    let width = frame.w * scale_x;
    let height = frame.h * scale_y;
    let edges = [
        (
            0,
            0.0,
            0.0,
            height,
            node.view.border_widths.left * scale_x,
            false,
        ),
        (
            1,
            0.0,
            0.0,
            width,
            node.view.border_widths.top * scale_y,
            true,
        ),
        (
            2,
            width - node.view.border_widths.right * scale_x,
            0.0,
            height,
            node.view.border_widths.right * scale_x,
            false,
        ),
        (
            3,
            0.0,
            height - node.view.border_widths.bottom * scale_y,
            width,
            node.view.border_widths.bottom * scale_y,
            true,
        ),
    ];
    let border_colors = resolved.map_or(node.view.border_colors, |state| {
        state.border_colors(node.view.border_colors)
    });
    let radii = node.view.border_radii;
    let rounded = radii.tl > 0.0 || radii.tr > 0.0 || radii.br > 0.0 || radii.bl > 0.0;
    let uniform_border = rounded
        && border_colors[0] != 0
        && border_colors.iter().all(|c| *c == border_colors[0])
        && node.view.border_styles.iter().all(|s| *s == 0)
        && node.view.border_widths.left > 0.0
        && node.view.border_widths.left == node.view.border_widths.top
        && node.view.border_widths.left == node.view.border_widths.right
        && node.view.border_widths.left == node.view.border_widths.bottom;
    let radius_scale = scale_x.min(scale_y);
    let side_widths = crate::border_sides::Widths {
        left: node.view.border_widths.left * scale_x,
        top: node.view.border_widths.top * scale_y,
        right: node.view.border_widths.right * scale_x,
        bottom: node.view.border_widths.bottom * scale_y,
    };
    let side_radii = crate::border_sides::Radii {
        tl: radii.tl * radius_scale,
        tr: radii.tr * radius_scale,
        br: radii.br * radius_scale,
        bl: radii.bl * radius_scale,
    };
    let paints_sides = crate::border_sides::paints_sides(
        border_colors,
        side_widths,
        side_radii,
        node.view.border_styles.iter().all(|s| *s == 0),
    );
    let mut border_rules = Vec::new();
    for (edge, x, y, length, thickness, horizontal) in edges {
        if uniform_border || paints_sides {
            break;
        }
        let color = border_colors[edge];
        if color != 0 && thickness > 0.0 {
            border_rules.extend(rule_segments(
                x,
                y,
                length,
                thickness,
                horizontal,
                color,
                node.view.border_styles[edge],
            ));
        }
    }
    if uniform_border {
        let mut ring = div()
            .absolute()
            .top_0()
            .left_0()
            .size_full()
            .border(px(node.view.border_widths.left * radius_scale))
            .border_color(style::color(border_colors[0]));
        let ring_radii = &mut ring.style().corner_radii;
        ring_radii.top_left = Some(px(radii.tl * radius_scale).into());
        ring_radii.top_right = Some(px(radii.tr * radius_scale).into());
        ring_radii.bottom_right = Some(px(radii.br * radius_scale).into());
        ring_radii.bottom_left = Some(px(radii.bl * radius_scale).into());
        element = element.child(ring);
    }
    if paints_sides {
        element = element.child(
            gpui::canvas(
                |_, _, _| (),
                move |bounds, _, window, _| {
                    for (path, color) in crate::border_sides::side_paths(
                        bounds,
                        side_widths,
                        side_radii,
                        border_colors,
                    ) {
                        window.paint_path(path, style::color(color));
                    }
                },
            )
            .absolute()
            .top_0()
            .left_0()
            .size_full(),
        );
    }
    if !border_rules.is_empty() {
        let mut border_clip = div()
            .absolute()
            .top_0()
            .left_0()
            .size_full()
            .overflow_hidden();
        {
            let clip_radii = &mut border_clip.style().corner_radii;
            clip_radii.top_left = Some(px(radii.tl * radius_scale).into());
            clip_radii.top_right = Some(px(radii.tr * radius_scale).into());
            clip_radii.bottom_right = Some(px(radii.br * radius_scale).into());
            clip_radii.bottom_left = Some(px(radii.bl * radius_scale).into());
        }
        element = element.child(border_clip.children(border_rules));
    }

    let (outline_color, outline_width, outline_offset) = resolved.map_or(
        (
            node.view.outline_color,
            node.view.outline_width,
            node.view.outline_offset,
        ),
        |state| {
            state.outline((
                node.view.outline_color,
                node.view.outline_width,
                node.view.outline_offset,
            ))
        },
    );
    let outline_rule_style = match resolved.and_then(style::StateStyle::outline_style) {
        Some(style) => style.as_rule_style(),
        None => Some(node.view.outline_style),
    };
    let mut outline_rules = Vec::new();
    let outline_radii = [radii.tl, radii.tr, radii.br, radii.bl];
    if let Some(rule_style) = outline_rule_style {
        let rounded_outline = rule_style == 0
            && outline_color != 0
            && outline_width > 0.0
            && outline_radii.iter().any(|r| *r > 0.0);
        if rounded_outline {
            outline_rules.push(rounded_ring(
                width,
                height,
                outline_offset,
                outline_width,
                outline_color,
                outline_radii,
                radius_scale,
            ));
        } else if outline_color != 0 && outline_width > 0.0 {
            outline_rules.extend(outline_edge_rules(
                width,
                height,
                outline_offset,
                outline_width,
                scale,
                outline_color,
                rule_style,
            ));
        }
    }
    element = element.children(outline_rules);
    if node.shows_focus_ring(window, outline_color, outline_width, resolved) {
        let focus_color = crate::focus_modality::focus_ring_color(window, cx);
        let ring = 2.0;
        let mut ring_container = div().absolute().top_0().left_0().w(px(width)).h(px(height));
        if outline_radii.iter().any(|r| *r > 0.0) {
            ring_container = ring_container.child(rounded_ring(
                width,
                height,
                outline_offset,
                ring,
                focus_color,
                outline_radii,
                radius_scale,
            ));
        } else {
            ring_container = ring_container.children(outline_edge_rules(
                width,
                height,
                outline_offset,
                ring,
                scale,
                focus_color,
                0,
            ));
        }
        let priority = focus_ring_priority(tree, node);
        element = element.child(DeferredTransformed::for_focus_ring(
            ring_container,
            priority,
            tree_rc.clone(),
            node.tag,
        ));
    }
    element
}

fn apply_accessibility_attributes(
    tree: &NodeTree,
    node: &RNNode,
    mut element: gpui::Stateful<gpui::Div>,
    decoration: crate::extensions::Decoration,
    hidden_by_active_modal: bool,
    is_enabled_scroll: bool,
) -> gpui::Stateful<gpui::Div> {
    let accessibility_id = if node.view.accessibility_native_id.is_empty() {
        &node.view.test_id
    } else {
        &node.view.accessibility_native_id
    };
    if !accessibility_id.is_empty() {
        element = element.accessibility_id(accessibility_id.clone());
    }
    if !node.view.accessibility_label.is_empty() {
        element = element.aria_label(node.view.accessibility_label.clone());
    }
    if node.view.accessibility_hint.is_empty() && !node.view.tooltip.is_empty() {
        element = element.aria_description(node.view.tooltip.clone());
    } else if !node.view.accessibility_hint.is_empty() {
        element = element.aria_description(node.view.accessibility_hint.clone());
    }
    if node.view.accessibility_label.is_empty() {
        let labelled_by = tree.accessibility_labelled_by_text(node.tag);
        let label = if !labelled_by.is_empty() {
            labelled_by
        } else if node.view.accessible {
            tree.accessible_group_text(node.tag)
        } else {
            String::new()
        };
        if !label.is_empty() {
            element = element.aria_label(label);
        }
    }
    if node.component == "Paragraph" && node.view.accessibility_label.is_empty() {
        if let Some(paragraph) = &node.paragraph {
            let text = crate::text::paragraph_plain_text(paragraph);
            if !text.is_empty() {
                element = element.aria_value(text);
            }
        }
    }
    if !node.view.accessibility_value_text.is_empty() {
        element = element.aria_value(node.view.accessibility_value_text.clone());
    }
    if node.view.accessibility_has_value_min {
        element = element.aria_min_numeric_value(f64::from(node.view.accessibility_value_min));
    }
    if node.view.accessibility_has_value_max {
        element = element.aria_max_numeric_value(f64::from(node.view.accessibility_value_max));
    }
    if node.view.accessibility_has_value_now {
        element = element.aria_numeric_value(f64::from(node.view.accessibility_value_now));
    }
    if node.component == "TextInput" {
        if !node.input().placeholder.is_empty() {
            element = element.aria_placeholder(node.input().placeholder.clone());
        }
        if !node.input().secure_text && !node.input().text.is_empty() {
            element = element.aria_value(node.input().text.clone());
        }
    }
    if let Some(role) = node.accessibility_role() {
        element = element.role(role);
    } else if is_enabled_scroll {
        element = element.role(Role::ScrollView);
    } else if !node.view.tooltip.is_empty() {
        element = element.role(Role::Group);
    }
    if node.accessibility_role() == Some(Role::ListItem) {
        if let Some(parent) = node.parent.and_then(|p| tree.nodes.get(&p)) {
            let mut position = None;
            let mut size = 0;
            for &sibling_tag in &parent.children {
                let is_item = sibling_tag == node.tag
                    || tree
                        .nodes
                        .get(&sibling_tag)
                        .is_some_and(|s| s.accessibility_role() == Some(Role::ListItem));
                if is_item {
                    size += 1;
                    if sibling_tag == node.tag {
                        position = Some(size);
                    }
                }
            }
            if let Some(position) = position {
                element = element
                    .aria_position_in_set(position)
                    .aria_size_of_set(size);
            }
        }
    }

    let hidden_image = node.component == "Image"
        && node.view.accessibility_label.is_empty()
        && node.view.accessibility_role.is_empty()
        && !node.view.accessible;
    let hidden_by_accessible_ancestor = node.inherited.hidden_by_accessible_ancestor;
    let hidden_by_hidden_ancestor = node.inherited.hidden_by_hidden_ancestor;
    let hidden_by_modal_sibling = node.inherited.hidden_by_modal_sibling;
    let hidden_by_hiding_ancestor = node.inherited.hidden_by_hiding_ancestor;
    let hidden_by_decoration = decoration.a11y_hidden || tree.is_mask(node.tag);
    let hidden_display_none = node.view.display_none;
    let accessibility = node.view.clone();
    #[cfg(feature = "visual-capture")]
    let accessibility_tag = node.tag;
    let is_text_input = node.component == "TextInput";
    let input_editable = node.input().editable;
    let input_secure_text = node.input().secure_text;
    let input_text = node.input().text.clone();
    let input_placeholder = node.input().placeholder.clone();

    element = element.a11y_synthetic_children(move |builder| {
        let a11y_node = builder.parent_node();
        if accessibility.accessibility_important == 3
            || accessibility.accessibility_hidden
            || hidden_image
            || hidden_by_accessible_ancestor
            || hidden_by_hidden_ancestor
            || hidden_by_modal_sibling
            || hidden_by_active_modal
            || hidden_by_hiding_ancestor
            || hidden_by_decoration
            || hidden_display_none
        {
            a11y_node.set_hidden();
        }
        if accessibility.accessibility_modal {
            a11y_node.set_modal();
        }
        if accessibility.accessibility_busy {
            a11y_node.set_busy();
        }
        if accessibility.accessibility_disabled
            || !accessibility.accessibility_responds_to_interaction
        {
            a11y_node.set_disabled();
        }
        if accessibility.accessibility_selected {
            a11y_node.set_selected(true);
        }
        if accessibility.accessibility_expanded >= 0 {
            a11y_node.set_expanded(accessibility.accessibility_expanded != 0);
        }
        match accessibility.accessibility_checked {
            1 => a11y_node.set_toggled(gpui::Toggled::False),
            2 => a11y_node.set_toggled(gpui::Toggled::True),
            3 => a11y_node.set_toggled(gpui::Toggled::Mixed),
            _ => {}
        }
        if !accessibility.accessibility_language.is_empty() {
            a11y_node.set_language(accessibility.accessibility_language.clone());
        }
        match accessibility.accessibility_live_region {
            1 => a11y_node.set_live(gpui::accesskit::Live::Polite),
            2 => a11y_node.set_live(gpui::accesskit::Live::Assertive),
            _ => {}
        }
        if accessibility.accessibility_has_value_min {
            a11y_node.set_min_numeric_value(f64::from(accessibility.accessibility_value_min));
        }
        if accessibility.accessibility_has_value_max {
            a11y_node.set_max_numeric_value(f64::from(accessibility.accessibility_value_max));
        }
        if accessibility.accessibility_has_value_now {
            a11y_node.set_numeric_value(f64::from(accessibility.accessibility_value_now));
        }
        let value = if is_text_input {
            if input_secure_text || input_text.is_empty() {
                None
            } else {
                Some(input_text.as_str())
            }
        } else if !accessibility.accessibility_value_text.is_empty() {
            Some(accessibility.accessibility_value_text.as_str())
        } else {
            None
        };
        if let Some(value) = value {
            a11y_node.set_value(value);
        }
        if is_text_input && !input_placeholder.is_empty() {
            a11y_node.set_placeholder(input_placeholder);
        }
        if is_text_input {
            if !input_editable {
                a11y_node.set_read_only();
            }
            if input_secure_text {
                a11y_node.set_value("");
            }
        }
        a11y_node.set_custom_actions(
            accessibility
                .accessibility_actions
                .iter()
                .filter(|action| accessibility_action_for_name(&action.name).is_none())
                .enumerate()
                .map(|(index, action)| gpui::accesskit::CustomAction {
                    id: index as i32,
                    description: if action.label.is_empty() {
                        action.name.clone().into_boxed_str()
                    } else {
                        action.label.clone().into_boxed_str()
                    },
                })
                .collect::<Vec<_>>(),
        );
        #[cfg(feature = "visual-capture")]
        if crate::accessibility::debug_a11y_tree_enabled() {
            let snapshot = serde_json::json!({
                "tag": accessibility_tag,
                "id": accessibility.test_id,
                "role": format!("{:?}", a11y_node.role()),
                "label": a11y_node.label(),
                "value": a11y_node.value(),
                "hidden": a11y_node.is_hidden(),
                "disabled": a11y_node.is_disabled(),
                "modal": a11y_node.is_modal(),
                "escapeListener": accessibility.accessibility_has_escape_listener,
                "language": a11y_node.language(),
                "live": a11y_node.live().map(|v| format!("{v:?}")),
                "position": a11y_node.position_in_set(),
                "size": a11y_node.size_of_set(),
                "customActions": a11y_node.custom_actions().iter().map(|a| a.description.as_ref()).collect::<Vec<_>>(),
            })
            .to_string();
            static SNAPSHOTS: std::sync::OnceLock<std::sync::Mutex<std::collections::HashMap<i32, String>>> =
                std::sync::OnceLock::new();
            let mut snapshots = SNAPSHOTS.get_or_init(Default::default).lock().unwrap();
            if snapshots.get(&accessibility_tag) != Some(&snapshot) {
                log::info!("[a11y-node] {snapshot}");
                snapshots.insert(accessibility_tag, snapshot);
            }
        }
    });

    if node.view.accessibility_responds_to_interaction && !node.view.accessibility_disabled {
        let tag = node.tag;
        let actions = node.view.accessibility_actions.clone();
        let has_activate_action = actions.iter().any(|action| action.name == "activate");
        if !has_activate_action
            && (node.focusable
                || node.view.accessibility_has_tap_listener
                || matches!(
                    node.accessibility_role(),
                    Some(
                        Role::Button
                            | Role::DefaultButton
                            | Role::CheckBox
                            | Role::RadioButton
                            | Role::Switch
                            | Role::Link
                            | Role::Tab
                            | Role::MenuItem
                    )
                ))
        {
            let has_tap_listener = node.view.accessibility_has_tap_listener;
            element =
                element.on_a11y_action(gpui::AccessibleAction::Click, move |_data, window, cx| {
                    dispatch_accessibility_event(tag, "click", &serde_json::json!({}), window, cx);
                    if has_tap_listener {
                        dispatch_accessibility_event(
                            tag,
                            "accessibilityTap",
                            &serde_json::json!({}),
                            window,
                            cx,
                        );
                    }
                });
        }
        for (native_action, name) in actions.iter().filter_map(|action| {
            accessibility_action_for_name(&action.name)
                .map(|native_action| (native_action, action.name.clone()))
        }) {
            let dispatch = node.view.accessibility_has_action_listener;
            let tap = name == "activate" && node.view.accessibility_has_tap_listener;
            element = element.on_a11y_action(native_action, move |_data, window, cx| {
                if name == "activate" {
                    dispatch_accessibility_event(tag, "click", &serde_json::json!({}), window, cx);
                }
                if dispatch {
                    dispatch_accessibility_event(
                        tag,
                        "accessibilityAction",
                        &serde_json::json!({"actionName": name}),
                        window,
                        cx,
                    );
                }
                if tap {
                    dispatch_accessibility_event(
                        tag,
                        "accessibilityTap",
                        &serde_json::json!({}),
                        window,
                        cx,
                    );
                }
            });
        }
        let custom_actions = actions
            .into_iter()
            .filter(|action| accessibility_action_for_name(&action.name).is_none())
            .collect::<Vec<_>>();
        if !custom_actions.is_empty() && node.view.accessibility_has_action_listener {
            element = element.on_a11y_action(
                gpui::AccessibleAction::CustomAction,
                move |data, window, cx| {
                    let Some(gpui::accesskit::ActionData::CustomAction(id)) = data else {
                        return;
                    };
                    let Some(action) = custom_actions.get(*id as usize) else {
                        return;
                    };
                    dispatch_accessibility_event(
                        tag,
                        "accessibilityAction",
                        &serde_json::json!({"actionName": action.name}),
                        window,
                        cx,
                    );
                },
            );
        }
    }

    element
}
