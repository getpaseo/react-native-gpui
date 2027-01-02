//! Plain Fabric node data (`RNNode`), inherited layout/accessibility metadata,
//! pointer handlers, and unified direct-offset `DirectScroller`.

use crate::boundary_view::RNBoundaryView;
use crate::node_tree::{notify_tag, FocusRegistry, NodeTree, SubtreeFlags};
use crate::pointer_area::{Node, PointerHandlers};
use crate::style;
use crate::view_props::ViewProps;
use gpui::{
    div, point, prelude::*, px, AnyElement, App, Entity, FocusHandle, IntoElement, MouseDownEvent,
    MouseMoveEvent, MouseUpEvent, Pixels, Point, Role, Subscription, WeakEntity, Window,
};
use rn_gpui_sys::ffi::{MountOp, ParagraphFlat, RectF};
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;
#[cfg(all(target_os = "macos", feature = "visual-capture"))]
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

static ACCESSIBILITY_ACTIVE: AtomicBool = AtomicBool::new(false);
static ACCESSIBILITY_ACTIVE_INITIALIZED: AtomicBool = AtomicBool::new(false);

#[cfg(test)]
thread_local! {
    static FORCE_A11Y_ACTIVE: Cell<bool> = const { Cell::new(false) };
}

#[cfg(test)]
pub(crate) struct ForceA11yActiveGuard(bool);

#[cfg(test)]
impl ForceA11yActiveGuard {
    pub(crate) fn enable() -> Self {
        let prev = FORCE_A11Y_ACTIVE.with(|flag| flag.replace(true));
        Self(prev)
    }
}

#[cfg(test)]
impl Drop for ForceA11yActiveGuard {
    fn drop(&mut self) {
        FORCE_A11Y_ACTIVE.with(|flag| flag.set(self.0));
    }
}

pub(crate) fn is_a11y_active(window: &Window) -> bool {
    #[cfg(test)]
    if FORCE_A11Y_ACTIVE.with(Cell::get) {
        return true;
    }
    window.is_a11y_active()
}

#[no_mangle]
pub extern "C" fn rn_gpui_accessibility_active() -> bool {
    ACCESSIBILITY_ACTIVE.load(Ordering::Relaxed)
}

pub(crate) fn sync_accessibility_active(
    accessibility_active: bool,
    host: &crate::host::Host,
    window: &mut Window,
) {
    let was_initialized = ACCESSIBILITY_ACTIVE_INITIALIZED.swap(true, Ordering::Relaxed);
    let previous_accessibility_active =
        ACCESSIBILITY_ACTIVE.swap(accessibility_active, Ordering::Relaxed);
    if cfg!(not(target_os = "macos"))
        && was_initialized
        && previous_accessibility_active != accessibility_active
    {
        host.emit_device_event_bool("screenReaderChanged", accessibility_active);
    }
    if crate::accessibility::debug_a11y_tree_enabled()
        && !A11Y_TREE_DUMP_COMPLETE.load(Ordering::Relaxed)
        && A11Y_TREE_DUMP_SCHEDULED
            .compare_exchange(false, true, Ordering::Relaxed, Ordering::Relaxed)
            .is_ok()
    {
        window.on_next_frame(|window, _cx| {
            #[cfg(all(target_os = "macos", feature = "visual-capture"))]
            let attempts = A11Y_TREE_DUMP_ATTEMPTS.fetch_add(1, Ordering::Relaxed);
            if let Some(tree) = window.debug_a11y_tree_json() {
                log::info!("[a11y-tree] {tree}");
                A11Y_TREE_DUMP_COMPLETE.store(true, Ordering::Relaxed);
            } else {
                #[cfg(all(target_os = "macos", feature = "visual-capture"))]
                {
                    if attempts >= 10 {
                        log::error!("[a11y-tree] provider did not activate after 10 frames");
                        A11Y_TREE_DUMP_COMPLETE.store(true, Ordering::Relaxed);
                        return;
                    }
                    crate::native_view::activate_accessibility_probe(window);
                    A11Y_TREE_DUMP_SCHEDULED.store(false, Ordering::Relaxed);
                    window.refresh();
                }
                #[cfg(not(all(target_os = "macos", feature = "visual-capture")))]
                {
                    log::info!("[a11y-tree] unavailable (no active AccessKit client)");
                    A11Y_TREE_DUMP_COMPLETE.store(true, Ordering::Relaxed);
                }
            }
        });
    }
}

fn debug_render_counts_enabled() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| std::env::var_os("RN_GPUI_DEBUG_RENDER_COUNTS").is_some())
}

fn elapsed_since_first_render_ms() -> u128 {
    static START: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
    START
        .get_or_init(std::time::Instant::now)
        .elapsed()
        .as_millis()
}

pub struct RNNode {
    pub tag: i32,
    pub(crate) render_count: u64,
    /// Whether the pointer was over this node at the last hover sample.
    pub(crate) hovered: bool,
    /// The pointer listeners built for this node and what they were built from.
    pointer_handlers: Option<(PointerHandlersKey, Rc<PointerHandlers>)>,
    pub surface_id: i32,
    pub component: gpui::SharedString,
    /// Whether this node's own content is composited by the OS rather than
    /// painted by GPUI. Decided once, when the node is created, from its
    /// registry entry.
    pub(crate) renders_native_surface: bool,
    /// How many nodes in this subtree render a native surface, this node
    /// included.
    pub(crate) native_surface_descendants: u32,
    /// Whether this node's contribution has been added to its ancestors.
    pub(crate) native_surface_counted: bool,
    /// How many nodes in this subtree are painted as a group of their own
    /// (see `forms_effect_group`), this node included.
    pub(crate) effect_group_descendants: u32,
    /// Whether this node counts itself in `effect_group_descendants`.
    forms_effect_group: bool,
    pub(crate) extension_props: std::sync::Arc<serde_json::Value>,
    /// The hash of the JSON `extension_props` was parsed from.
    extension_props_hash: u64,
    /// A native slot's content is painted where its placeholder is, not where
    /// layout put it; this is the difference, kept up to date by the placeholder.
    pub(crate) slot_shift: Option<Rc<Cell<Point<f32>>>>,
    /// The composition surface hosting the OS view of a `nativeSurface`
    /// component, created when the node is first painted.
    pub(crate) native_surface: Option<std::rc::Rc<crate::native_surface::NativeSurface>>,
    /// The host component rendering this node, when its op carried a registry
    /// index.
    pub(crate) host_component: Option<Box<dyn crate::host_component::HostObject>>,
    /// The registry index the host component was created from.
    pub(crate) host_index: i32,
    /// Whether the host component is a container: core paints its React children
    /// between its chrome and its overlay.
    pub(crate) host_container: bool,
    /// Whether the first child masks the others (`maskChildren`).
    pub(crate) mask_children: bool,
    /// The intrinsic size this node's host component last reported.
    intrinsic_size: Option<(f32, f32)>,
    /// The store's report queue, shared by every node.
    host_reports: crate::store::HostReportQueue,
    /// Where this node's surface is in its window.
    surface_origin: crate::surface::SurfaceOrigin,
    pub frame: RectF,
    /// Bottom-up visual and hit-test bounding box of this node's subtree in
    /// local coordinates (origin at this node's own top-left).
    pub(crate) subtree_bounds: RectF,
    /// Bottom-up flags marking subtrees that must not be culled.
    pub(crate) subtree_flags: SubtreeFlags,
    pub view: ViewProps,
    pub(crate) animated_transform: Option<Box<[f32; 16]>>,
    pub(crate) animated_background_color: Option<u32>,
    gradient_cache: Option<Box<GradientCache>>,
    pub(crate) animated_text_color: Option<u32>,
    pub(crate) animated_opacity: bool,
    pub(crate) focused: Cell<bool>,
    pub(crate) focus_visible: Cell<bool>,
    /// The text color a state style gives this node's text: its own, or the
    /// nearest ancestor's.
    pub(crate) state_text_color: Option<u32>,
    own_state_color: Option<u32>,
    pub(crate) state_styles: Option<Rc<style::StateStyles>>,
    pub paragraph: Option<Box<ParagraphFlat>>,
    /// A `TextInput`'s own state; other nodes have none.
    text_input: Option<Box<crate::builtins::textinput::input::TextInputState>>,
    /// The paragraph shaped off the main thread, valid while the paragraph is
    /// the one it was shaped from.
    pub(crate) prepared_paragraph: Option<Box<crate::text::PreparedParagraph>>,
    pub(crate) text_selection: std::ops::Range<usize>,
    pub(crate) text_selection_anchor: Option<usize>,
    pub(crate) transition: Option<Box<(crate::extensions::Transition, Instant)>>,
    pub(crate) transition_forward: bool,
    pub(crate) transition_progress_sent: Option<(Instant, f32)>,
    pub(crate) transition_end_refreshed: Option<Instant>,
    pub(crate) scroll: Option<Box<crate::extensions::ScrollSpec>>,
    /// The state of a scroll view, which other nodes go without.
    pub(crate) scroll_parts: Option<Box<ScrollParts>>,
    /// The mode `onModeChange` last reported, for a `VirtualView`.
    pub(crate) virtual_view_mode: Cell<Option<i32>>,
    pub focusable: bool,
    pub(crate) pending_text_input_focus: Option<bool>,
    pub children: Vec<i32>,
    pub parent: Option<i32>,
    pub(crate) renderer_frame: Option<RectF>,
    pub(crate) renderer_decoration: Option<crate::extensions::Decoration>,
    pub(crate) inherited: Inherited,
    pub(crate) focus_handle: Option<FocusHandle>,
    pub(crate) focus_handle_is_external: bool,
    pub(crate) focus_instance_id: u64,
    pub(crate) focus_subscriptions: Vec<Subscription>,
    pub(crate) interactive: Option<std::rc::Rc<dyn crate::extensions::InteractiveComponent>>,
}

static A11Y_TREE_DUMP_SCHEDULED: AtomicBool = AtomicBool::new(false);
static A11Y_TREE_DUMP_COMPLETE: AtomicBool = AtomicBool::new(false);
#[cfg(all(target_os = "macos", feature = "visual-capture"))]
static A11Y_TREE_DUMP_ATTEMPTS: AtomicUsize = AtomicUsize::new(0);

/// The DOM view of the modifiers held during an event.
pub(crate) fn modifier_state(modifiers: gpui::Modifiers) -> crate::events::ModifierState {
    crate::events::ModifierState::from_gpui(&modifiers)
}

/// Which `ComponentRenderer` hook to run for a pointer event.
#[derive(Clone, Copy)]
pub(crate) enum ComponentHook {
    Down,
    Up,
    /// A drag the component accepted. `captured` is whether it holds the
    /// pointer already, so `release_pointer` has something to release.
    Drag {
        phase: crate::extensions::input::DragPhase,
        captured: bool,
    },
}

/// Runs a component renderer's mouse hook for one event and returns whether the
/// component holds the pointer afterwards (`capture_pointer`).
#[allow(clippy::too_many_arguments)]
pub(crate) fn run_component_hook(
    tag: i32,
    captured: &crate::extensions::ComponentNode,
    window: &mut gpui::Window,
    cx: &mut gpui::App,
    position: gpui::Point<gpui::Pixels>,
    button: crate::events::Button,
    click_count: usize,
    modifiers: gpui::Modifiers,
    hook: ComponentHook,
) -> bool {
    let holds_pointer = matches!(hook, ComponentHook::Drag { captured: true, .. });
    let Some(store) = crate::store::store_from(cx) else {
        return holds_pointer;
    };
    let resolved = {
        let tree = store.read(cx).tree.borrow();
        tree.nodes.get(&tag).and_then(|node| {
            let renderer = crate::extensions::component_renderer(&node.component)?;
            let local = node.window_to_local(position);
            let fresh = tree
                .renderer_node(tag, &*renderer)
                .unwrap_or_else(|| captured.clone());
            Some((renderer, local, fresh))
        })
    };
    let Some((renderer, local, fresh_node)) = resolved else {
        return holds_pointer;
    };
    let event = crate::extensions::input::MouseEvent {
        position,
        local,
        button,
        buttons: button.mask(),
        click_count,
        modifiers: modifier_state(modifiers),
    };
    let mut context = crate::extensions::input::InputContext {
        node: &fresh_node,
        window,
        cx,
        captured: holds_pointer,
    };
    let propagation = match hook {
        ComponentHook::Down => renderer.on_mouse_down(&fresh_node, &event, &mut context),
        ComponentHook::Up => renderer.on_mouse_up(&fresh_node, &event, &mut context),
        ComponentHook::Drag { phase, .. } => {
            renderer.on_drag(&fresh_node, phase, &event, &mut context)
        }
    };
    let captured = context.captured;
    if propagation == crate::extensions::input::Propagation::Stop {
        context.cx.stop_propagation();
    }
    captured
}

/// Handles a right press: reports the pointer event, then opens the nearest
/// context menu.
fn dispatch_right_press(
    tag: &Node,
    event: &MouseDownEvent,
    window: &mut gpui::Window,
    cx: &mut gpui::App,
) {
    let tag = *tag;
    let Some(store) = crate::store::store_from(cx) else {
        return;
    };
    let (owner, target, in_ext) = {
        let tree = store.read(cx).tree.borrow();
        if !tree.nodes.contains_key(&tag) {
            return;
        }
        (
            crate::events::context_menu_owner(&tree, tag),
            crate::events::target(&tree, tag),
            inside_extension_component(&tree, tag),
        )
    };
    if owner.is_none() && target.is_none() {
        return;
    }
    if right_press_seen(event) {
        return;
    }
    if let Some(target) = target.as_ref() {
        crate::events::send_pointer(
            window,
            cx,
            target,
            event.position,
            crate::events::Phase::Start,
            Some(crate::events::Button::Right),
            crate::events::Button::Right.mask(),
            modifier_state(event.modifiers),
        );
    }
    let modifiers = modifier_state(event.modifiers);
    let claimed = owner.is_some();
    if crate::events::mouse_context_menu_trigger(
        crate::events::Button::Right,
        modifiers,
        std::env::consts::OS,
    )
    .is_some()
    {
        let shown =
            crate::builtins::textinput::input::show_text_menu(tag, event.position, window, cx)
                || crate::builtins::text_select::show_menu(tag, event.position, window, cx);
        if shown {
            cx.stop_propagation();
            return;
        }
        if let Some(owner) = owner {
            open_context_menu(
                owner,
                event.position,
                crate::events::Button::Right,
                modifiers,
                window,
                cx,
            );
        }
    }
    if !claimed && in_ext {
        return;
    }
    cx.stop_propagation();
}

thread_local! {
    static LAST_RIGHT_PRESS: std::cell::Cell<Option<(gpui::Point<gpui::Pixels>, std::time::Instant)>> =
        const { std::cell::Cell::new(None) };
}

fn right_press_seen(event: &MouseDownEvent) -> bool {
    let now = std::time::Instant::now();
    LAST_RIGHT_PRESS.with(|last| {
        let seen = last.get().is_some_and(|(position, at)| {
            position == event.position
                && now.duration_since(at) < std::time::Duration::from_millis(5)
        });
        if !seen {
            last.set(Some((event.position, now)));
        }
        seen
    })
}

fn inside_extension_component(tree: &NodeTree, tag: i32) -> bool {
    let mut parent = tree.nodes.get(&tag).and_then(|node| node.parent);
    while let Some(parent_tag) = parent {
        let Some(node) = tree.nodes.get(&parent_tag) else {
            break;
        };
        if node.host_index >= 0 || crate::extensions::component_renderer(&node.component).is_some()
        {
            return true;
        }
        parent = node.parent;
    }
    false
}

/// Opens the menu a press asks for, starting at `owner`, the nearest node that
/// asked for one.
fn open_context_menu(
    owner: crate::events::ContextMenuOwner,
    position: gpui::Point<gpui::Pixels>,
    button: crate::events::Button,
    modifiers: crate::events::ModifierState,
    window: &mut gpui::Window,
    cx: &mut gpui::App,
) {
    let Some(store) = crate::store::store_from(cx) else {
        return;
    };
    let mut next = Some(owner);
    while let Some(owner) = next {
        if component_takes_context_menu(&store, owner.tag, position, modifiers, window, cx) {
            return;
        }
        let (has_on_context_menu, above) = {
            let tree = store.read(cx).tree.borrow();
            let Some(node) = tree.nodes.get(&owner.tag) else {
                return;
            };
            (
                node.view.on_context_menu,
                crate::events::context_menu_owner_above(&tree, owner.tag),
            )
        };
        if has_on_context_menu {
            dispatch_context_menu(owner.tag, position, button, modifiers, "mouse", window, cx);
            return;
        }
        next = above;
    }
}

/// Runs the node's `on_context_menu` hook if it is a component that asked for
/// context menus, and returns whether the hook stopped the press there.
fn component_takes_context_menu(
    store: &Entity<crate::store::ViewStore>,
    tag: i32,
    position: gpui::Point<gpui::Pixels>,
    modifiers: crate::events::ModifierState,
    window: &mut gpui::Window,
    cx: &mut gpui::App,
) -> bool {
    let prepared = {
        let tree = store.read(cx).tree.borrow();
        let Some(node) = tree.nodes.get(&tag) else {
            return false;
        };
        let Some(renderer) = crate::extensions::component_renderer(&node.component) else {
            return false;
        };
        let Some(component_node) = tree.renderer_node(tag, &*renderer) else {
            return false;
        };
        if !renderer.input(&component_node).context_menu {
            return false;
        }
        let local = node.window_to_local(position);
        Some((renderer, component_node, local))
    };
    let Some((renderer, component_node, local)) = prepared else {
        return false;
    };
    let trigger = crate::extensions::input::ContextMenuTrigger {
        source: crate::events::ContextMenuTriggerSource::Mouse,
        position,
        local,
        button: crate::events::Button::Right,
        modifiers,
    };
    let mut context = crate::extensions::input::InputContext {
        node: &component_node,
        window,
        cx,
        captured: false,
    };
    renderer.on_context_menu(&component_node, &trigger, &mut context)
        == crate::extensions::input::Propagation::Stop
}

fn ctrl_click_context_menu(
    tag: &Node,
    event: &MouseDownEvent,
    os_owns_press: bool,
    window: &mut Window,
    cx: &mut App,
) -> bool {
    if os_owns_press || crate::events::press_belongs_to_window() {
        return false;
    }
    let modifiers = modifier_state(event.modifiers);
    if crate::events::mouse_context_menu_trigger(
        crate::events::Button::Left,
        modifiers,
        std::env::consts::OS,
    )
    .is_none()
    {
        return false;
    }
    let Some(store) = crate::store::store_from(cx) else {
        return false;
    };
    let owner = {
        let tree = store.read(cx).tree.borrow();
        crate::events::context_menu_owner(&tree, *tag)
    };
    let Some(owner) = owner else {
        return false;
    };
    open_context_menu(
        owner,
        event.position,
        crate::events::Button::Left,
        modifiers,
        window,
        cx,
    );
    cx.stop_propagation();
    true
}

fn dispatch_pointer_button(
    tag: &Node,
    event: &MouseDownEvent,
    button: crate::events::Button,
    window: &mut gpui::Window,
    cx: &mut gpui::App,
) {
    let Some(store) = crate::store::store_from(cx) else {
        return;
    };
    let target = {
        let tree = store.read(cx).tree.borrow();
        crate::events::target(&tree, *tag)
    };
    let Some(target) = target else {
        return;
    };
    crate::events::send_pointer(
        window,
        cx,
        &target,
        event.position,
        crate::events::Phase::Start,
        Some(button),
        button.mask(),
        modifier_state(event.modifiers),
    );
    cx.stop_propagation();
}

fn dispatch_pointer_release(
    tag: &Node,
    event: &MouseUpEvent,
    button: crate::events::Button,
    window: &mut gpui::Window,
    cx: &mut gpui::App,
) {
    let Some(store) = crate::store::store_from(cx) else {
        return;
    };
    let pressed = store.read(cx).button_target.borrow().clone();
    let held = store.read(cx).buttons_held.get() & button.mask() != 0;
    if !held {
        return;
    }
    let target = pressed.or_else(|| {
        let tree = store.read(cx).tree.borrow();
        crate::events::target(&tree, *tag)
    });
    let Some(target) = target else {
        return;
    };
    crate::events::send_pointer(
        window,
        cx,
        &target,
        event.position,
        crate::events::Phase::End,
        Some(button),
        button.mask(),
        modifier_state(event.modifiers),
    );
    cx.stop_propagation();
}

fn dispatch_context_menu(
    tag: i32,
    position: gpui::Point<gpui::Pixels>,
    button: crate::events::Button,
    modifiers: crate::events::ModifierState,
    trigger: &str,
    window: &mut gpui::Window,
    cx: &mut gpui::App,
) {
    let x = f32::from(position.x);
    let y = f32::from(position.y);
    let window_id = crate::desktop::windows::window_key_for_handle(cx, window.window_handle())
        .unwrap_or(crate::desktop::windows::MAIN_WINDOW_KEY);
    if let Some(store) = cx.try_global::<crate::store::StoreGlobal>() {
        let store = store.0.read(cx);
        store.host.dispatch_event(
            tag,
            "topContextMenu",
            &serde_json::json!({
                "x": x,
                "y": y,
                "pageX": x,
                "pageY": y,
                "windowId": window_id,
                "button": button.number(),
                "ctrlKey": modifiers.ctrl,
                "shiftKey": modifiers.shift,
                "altKey": modifiers.alt,
                "metaKey": modifiers.meta,
                "trigger": trigger,
            }),
        );
        store.frame_hook.arm(window);
    }
}

/// Whether a newly created node's own content is composited by the OS.
fn renders_native_surface_for_op(op: &MountOp) -> bool {
    if op.host_index >= 0 && crate::host_component::renders_native_surface(op.host_index as u32) {
        return true;
    }
    crate::extensions::any_component_renderers()
        && crate::extensions::component_renders_native_surface(&op.component)
}

static NO_TEXT_INPUT: crate::builtins::textinput::input::TextInputState =
    crate::builtins::textinput::input::TextInputState::EMPTY;

fn paragraph_of(op: &MountOp) -> ParagraphFlat {
    let mut paragraph = op.paragraph.clone();
    paragraph.prepared = 0;
    paragraph
}

/// `ref.focus()` and `ref.blur()` on a text input or a focusable view.
pub(crate) fn apply_text_input_focus_command_by_tag(
    tree: &Rc<RefCell<NodeTree>>,
    _focus_registry: &WeakEntity<FocusRegistry>,
    tag: i32,
    focus: bool,
    window: &mut Window,
    cx: &mut App,
) {
    let (handle, wait_for_deferred_focus) = {
        let mut tree_mut = tree.borrow_mut();
        let Some(node) = tree_mut.nodes.get_mut(&tag) else {
            return;
        };
        if node.component != "TextInput" && !node.takes_focus() {
            return;
        }
        match node.focus_handle.clone() {
            Some(handle) => {
                if focus {
                    // A deferred focus is already queued for this newly created handle.
                    let waiting = node.pending_text_input_focus == Some(true);
                    (Some(handle), waiting)
                } else {
                    // Cancel any deferred focus queued before flush_effects runs.
                    node.pending_text_input_focus = None;
                    (Some(handle), false)
                }
            }
            None => {
                node.pending_text_input_focus = Some(focus);
                (None, false)
            }
        }
    };
    let Some(handle) = handle else {
        notify_tag(tree, tag, cx);
        return;
    };
    if focus {
        if !wait_for_deferred_focus {
            handle.focus(window, cx);
        }
    } else if handle.is_focused(window) {
        crate::focus_restore::blur_to_window_fallback(window, cx);
    }
}

pub(crate) fn focus_for_accessibility_by_tag(
    tree: &Rc<RefCell<NodeTree>>,
    _focus_registry: &WeakEntity<FocusRegistry>,
    tag: i32,
    window: &mut Window,
    cx: &mut App,
) {
    let handle = tree
        .borrow()
        .nodes
        .get(&tag)
        .and_then(|node| node.focus_handle.clone());
    if let Some(handle) = handle {
        handle.focus(window, cx);
        log::info!("[accessibility] focused tag {} from native request", tag);
    } else {
        log::warn!(
            "[accessibility] cannot focus tag {} because it has no focus handle",
            tag
        );
    }
}

/// Runs a Fabric command on a node's host component without holding any
/// `NodeTree` borrow across the external callback.
pub(crate) fn dispatch_host_command_by_tag(
    tree: &Rc<RefCell<NodeTree>>,
    tag: i32,
    command: u32,
    args: &[crate::host_component::HostArg],
    window: Option<&mut Window>,
    cx: &mut App,
) {
    let taken = {
        let mut tree_mut = tree.borrow_mut();
        let Some(node) = tree_mut.nodes.get_mut(&tag) else {
            return;
        };
        let Some(component) = node.host_component.take() else {
            log::debug!("[host-component] command {command} for tag {tag} with no component");
            return;
        };
        (component, node.surface_id, node.host_reports.clone())
    };
    let (mut component, surface_id, host_reports) = taken;
    let handle = crate::store::store_from(cx)
        .map(|store| crate::extensions::StoreHandle::new(store.downgrade()));
    let host_cx = match handle {
        Some(handle) => crate::host_component::HostContext::queued_with_handle(
            tag,
            host_reports.clone(),
            handle,
        )
        .on_surface(surface_id),
        None => crate::host_component::HostContext::queued(tag, host_reports.clone())
            .on_surface(surface_id),
    };
    {
        let (host_cx, _scope) = host_cx.enter(&mut *cx);
        let (host_cx, _window_scope) = match window {
            Some(window) => {
                let (host_cx, scope) = host_cx.enter_window(window);
                (host_cx, Some(scope))
            }
            None => (host_cx, None),
        };
        component.command(command, args, host_cx);
    }
    if let Some(node) = tree.borrow_mut().nodes.get_mut(&tag) {
        if node.host_component.is_none() {
            node.host_component = Some(component);
        }
    }
    if !host_reports.is_empty() {
        if let Some(store) = crate::store::store_from(cx) {
            cx.defer(move |cx| crate::store::flush_host_reports(&store, cx));
        }
    }
}

/// Runs `scrollTo`, `scrollToEnd` and `flashScrollIndicators`.
pub(crate) fn scroll_command_by_tag(
    tree: &Rc<RefCell<NodeTree>>,
    tag: i32,
    name: &str,
    args: &serde_json::Value,
    cx: &mut App,
) -> bool {
    enum Action {
        Flash(Option<Entity<crate::scroll_indicator::ScrollIndicator>>),
        ScrollTo(Point<f32>, bool),
    }

    let action = {
        let mut tree_mut = tree.borrow_mut();
        let Some(node) = tree_mut.nodes.get_mut(&tag) else {
            return false;
        };
        let Some(scroll) = node.scroll.as_ref() else {
            return false;
        };
        let number = |index: usize| args.get(index).and_then(serde_json::Value::as_f64);
        let flag = |index: usize| {
            args.get(index)
                .and_then(serde_json::Value::as_bool)
                .unwrap_or(true)
        };
        let current = node.scroll_offset();
        let max = node.max_scroll();
        match name {
            "scrollTo" => {
                let target = point(
                    number(0).map_or(current.x, |x| x as f32).clamp(0.0, max.0),
                    number(1).map_or(current.y, |y| y as f32).clamp(0.0, max.1),
                );
                node.parts_mut().pin_to_end_active.set(false);
                Action::ScrollTo(target, flag(2))
            }
            "scrollToEnd" => {
                let target = if scroll.horizontal {
                    point(max.0, current.y)
                } else {
                    point(current.x, max.1)
                };
                Action::ScrollTo(
                    point(target.x.clamp(0.0, max.0), target.y.clamp(0.0, max.1)),
                    flag(0),
                )
            }
            "flashScrollIndicators" => Action::Flash(node.parts_mut().indicator.clone()),
            _ => return false,
        }
    };

    match action {
        Action::Flash(indicator) => {
            if let Some(indicator) = indicator {
                indicator.update(cx, |indicator, cx| indicator.flash(cx));
            }
            true
        }
        Action::ScrollTo(target, animated) => {
            let Some(host) = crate::store::store_from(cx).map(|store| store.read(cx).host.clone())
            else {
                return false;
            };
            scroll_to_by_tag(tree, tag, target, animated, host, cx);
            true
        }
    }
}

/// Moves the scroll offset the way `scrollTo` does: reported through
/// `onScroll`, and handed to Fabric once it settles.
pub(crate) fn scroll_to_by_tag(
    tree: &Rc<RefCell<NodeTree>>,
    tag: i32,
    target: Point<f32>,
    animated: bool,
    host: crate::host::Host,
    cx: &mut App,
) {
    const STEPS: u32 = 10;
    let setup = {
        let mut tree_mut = tree.borrow_mut();
        let Some(node) = tree_mut.nodes.get_mut(&tag) else {
            return;
        };
        let parts = node.parts_mut();
        let generation = {
            let mut gesture = parts.gesture.borrow_mut();
            gesture.generation += 1;
            gesture.generation
        };
        let from = parts.position.get();
        let programmatic = parts.programmatic.clone();
        let gesture = parts.gesture.clone();
        (generation, from, programmatic, gesture)
    };
    let (generation, from, programmatic, gesture) = setup;
    if !animated || (from.x - target.x).abs() + (from.y - target.y).abs() < 0.5 {
        programmatic.set(true);
        set_scroll_offset_by_tag(tree, tag, target, &host, cx);
        return;
    }
    let tree = tree.clone();
    cx.spawn(async move |cx| {
        for step in 1..=STEPS {
            cx.background_executor()
                .timer(std::time::Duration::from_millis(15))
                .await;
            if gesture.borrow().generation != generation {
                return;
            }
            let t = step as f32 / STEPS as f32;
            let eased = 1.0 - (1.0 - t) * (1.0 - t);
            let next = point(
                from.x + (target.x - from.x) * eased,
                from.y + (target.y - from.y) * eased,
            );
            programmatic.set(true);
            let alive = cx.update(|cx| set_scroll_offset_by_tag(&tree, tag, next, &host, cx));
            if !alive {
                return;
            }
        }
    })
    .detach();
}

pub(crate) fn set_scroll_offset_by_tag(
    tree: &Rc<RefCell<NodeTree>>,
    tag: i32,
    offset: Point<f32>,
    host: &crate::host::Host,
    cx: &mut App,
) -> bool {
    let info = {
        let mut tree_mut = tree.borrow_mut();
        let Some(node) = tree_mut.nodes.get_mut(&tag) else {
            return false;
        };
        let (content, viewport) = node.scroll_sizes().unwrap_or_default();
        let event = node.scroll.as_ref().and_then(|s| s.event.clone());
        let parts = node.parts_mut();
        parts.position.set(offset);
        crate::live_scroll::publish(tag, offset.x, offset.y);
        parts.handle_stale = true;
        let generation = parts.sync_generation.get() + 1;
        parts.sync_generation.set(generation);
        parts.sync_pending.set(true);
        (
            content,
            event,
            viewport,
            generation,
            parts.position.clone(),
            parts.sync_generation.clone(),
            parts.sync_pending.clone(),
        )
    };
    let (content, event, viewport, generation, position, sync_generation, pending) = info;
    notify_tag(tree, tag, cx);
    notify_focused_ring_descendant_on_scroll(tree, tag, cx);
    if let Some(event_name) = &event {
        host.dispatch_event(
            tag,
            event_name,
            &serde_json::json!({
                "contentOffset": {"x": offset.x, "y": offset.y},
                "contentSize": {"width": content.0, "height": content.1},
                "layoutMeasurement": {"width": viewport.0, "height": viewport.1},
                "zoomScale": 1
            }),
        );
    }
    let host = host.clone();
    if let Some(event_name) = event {
        let host_rest = host.clone();
        report_rest(
            cx,
            sync_generation.clone(),
            position.clone(),
            move |offset| {
                host_rest.dispatch_event(
                    tag,
                    &event_name,
                    &scroll_payload(offset, content, viewport),
                )
            },
        );
    }
    cx.spawn(async move |cx| {
        cx.background_executor()
            .timer(SCROLL_STATE_SYNC_DELAY)
            .await;
        if sync_generation.get() == generation && pending.replace(false) {
            let offset = position.get();
            host.set_scroll_offset(tag, offset.x, offset.y);
        }
    })
    .detach();
    true
}

/// Snaps a `pinToEnd` scroll view synchronously during mount batch application
/// before Frame 1 paints, without triggering a redundant notification or
/// flashing the scroll indicator.
pub(crate) fn pin_scroll_to_end_by_tag(
    tree: &Rc<RefCell<NodeTree>>,
    tag: i32,
    offset: Point<f32>,
    host: &crate::host::Host,
    cx: &mut App,
) -> bool {
    let info = {
        let mut tree_mut = tree.borrow_mut();
        let Some(node) = tree_mut.nodes.get_mut(&tag) else {
            return false;
        };
        let (content, viewport) = node.scroll_sizes().unwrap_or_default();
        let event = node.scroll.as_ref().and_then(|s| s.event.clone());
        let parts = node.parts_mut();
        parts.gesture.borrow_mut().generation += 1;
        parts.programmatic.set(true);
        parts.position.set(offset);
        crate::live_scroll::publish(tag, offset.x, offset.y);
        parts.handle_stale = true;
        let generation = parts.sync_generation.get() + 1;
        parts.sync_generation.set(generation);
        parts.sync_pending.set(true);
        (
            content,
            event,
            viewport,
            generation,
            parts.position.clone(),
            parts.sync_generation.clone(),
            parts.sync_pending.clone(),
        )
    };
    let (content, event, viewport, generation, position, sync_generation, pending) = info;
    if let Some(event_name) = &event {
        host.dispatch_event(tag, event_name, &scroll_payload(offset, content, viewport));
    }
    let host = host.clone();
    cx.spawn(async move |cx| {
        cx.background_executor()
            .timer(SCROLL_STATE_SYNC_DELAY)
            .await;
        if sync_generation.get() == generation && pending.replace(false) {
            let offset = position.get();
            host.set_scroll_offset(tag, offset.x, offset.y);
        }
    })
    .detach();
    true
}

/// Moves the offset by what an item above the viewport's start moved.
pub(crate) fn keep_anchor_by_tag(
    tree: &Rc<RefCell<NodeTree>>,
    scroll_tag: i32,
    anchor: i32,
    before: f32,
    threshold: Option<f32>,
    host: &crate::host::Host,
    cx: &mut App,
) {
    let target = {
        let tree_ref = tree.borrow();
        let Some(node) = tree_ref.nodes.get(&scroll_tag) else {
            return;
        };
        let Some(after) = tree_ref.item_start(scroll_tag, anchor) else {
            return;
        };
        let delta = after - before;
        if delta.abs() < 0.5 {
            return;
        }
        let horizontal = node.scroll.as_ref().is_some_and(|scroll| scroll.horizontal);
        let current = node.scroll_offset();
        let along = if horizontal { current.x } else { current.y };
        let max = node.max_scroll();
        let max = if horizontal { max.0 } else { max.1 };
        let next = if delta > 0.0 && threshold.is_some_and(|limit| along <= limit) {
            0.0
        } else {
            (along + delta).clamp(0.0, max)
        };
        if horizontal {
            point(next, current.y)
        } else {
            point(current.x, next)
        }
    };
    set_scroll_offset_by_tag(tree, scroll_tag, target, host, cx);
}

impl RNNode {
    pub(crate) fn bump_render_count(&mut self) {
        self.render_count += 1;
        if debug_render_counts_enabled() {
            log::info!(
                "[retention] RNNode::render elapsed_ms={} tag={} component={} count={}",
                elapsed_since_first_render_ms(),
                self.tag,
                self.component,
                self.render_count
            );
        }
    }

    pub(crate) fn clear_caret_visible(&mut self) {
        if let Some(input) = self.text_input.as_deref_mut() {
            input.caret_visible = false;
        }
    }

    /// The node's text input state: its own for a `TextInput`, an empty one
    /// for every other node.
    pub(crate) fn input(&self) -> &crate::builtins::textinput::input::TextInputState {
        self.text_input.as_deref().unwrap_or(&NO_TEXT_INPUT)
    }

    /// The node's text input state, made for a node that has none.
    pub(crate) fn input_mut(&mut self) -> &mut crate::builtins::textinput::input::TextInputState {
        self.text_input.get_or_insert_with(|| {
            Box::new(crate::builtins::textinput::input::TextInputState::EMPTY)
        })
    }

    pub(crate) fn accessibility_focus_handle(&self) -> Option<FocusHandle> {
        self.focus_handle.clone()
    }

    pub(crate) fn allows_tab_stop(&self) -> bool {
        !self.view.has_tab_index || self.view.tab_index >= 0
    }

    pub(crate) fn set_accessibility_tab_stop_allowed(&mut self, allowed: bool) {
        if let Some(handle) = self.focus_handle.take() {
            self.focus_handle = Some(handle.tab_stop(
                allowed
                    && (self.focusable || self.view.accessibility_has_escape_listener)
                    && self.allows_tab_stop()
                    && !self.view.accessibility_disabled
                    && self.view.accessibility_responds_to_interaction
                    && !self.view.accessibility_hidden
                    && self.view.accessibility_important != 3
                    && !self.view.display_none,
            ));
        }
    }

    pub fn set_animated_opacity(&mut self, opacity: f32) {
        self.animated_opacity = true;
        self.view.opacity = opacity.clamp(0.0, 1.0);
    }

    /// What this view's state styles amount to right now, the later layer
    /// winning a property.
    pub(crate) fn resolved_state(&self) -> Option<style::StateStyle> {
        let mut resolved: Option<style::StateStyle> = None;
        for (_, layer, applies) in self.state_layers() {
            if let (Some(layer), true) = (layer, applies) {
                resolved.get_or_insert_with(Default::default).merge(layer);
            }
        }
        resolved
    }

    #[cfg(feature = "test-driver")]
    pub(crate) fn active_state_names(&self) -> Vec<&'static str> {
        self.state_layers()
            .into_iter()
            .filter(|(_, layer, applies)| layer.is_some() && *applies)
            .map(|(name, _, _)| name)
            .collect()
    }

    fn state_layers(&self) -> [(&'static str, Option<&style::StateStyle>, bool); 7] {
        let none = [("", None, false); 7];
        let Some(styles) = self.state_styles.as_ref() else {
            return none;
        };
        let targeted = !matches!(self.view.pointer_events, 1 | 2);
        let tag = self.tag;
        let focused = self.focused.get();
        [
            ("focus", styles.focus.as_ref(), focused),
            (
                "focusVisible",
                styles.focus_visible.as_ref(),
                focused && self.focus_visible.get(),
            ),
            (
                "groupHover",
                styles.group_hover.as_ref().map(|grouped| &grouped.style),
                crate::interaction::group_hovered(tag),
            ),
            (
                "hover",
                styles.hover.as_ref(),
                targeted && crate::interaction::node_hovered(tag),
            ),
            (
                "dragOver",
                styles.drag_over.as_ref(),
                crate::interaction::node_dragged_over(tag),
            ),
            (
                "groupActive",
                styles.group_active.as_ref().map(|grouped| &grouped.style),
                crate::interaction::group_pressed(tag),
            ),
            (
                "active",
                styles.active.as_ref(),
                targeted && crate::interaction::node_pressed(tag),
            ),
        ]
    }

    /// The matrix a state style asks for, unless an animation owns it.
    pub(crate) fn effective_transform(&self) -> Option<[f32; 16]> {
        if let Some(animated) = self.animated_transform.as_deref() {
            return Some(*animated);
        }
        if let Some(state) = self.resolved_state().and_then(|state| state.transform()) {
            return Some(state);
        }
        self.view.has_transform.then_some(self.view.transform)
    }

    pub(crate) fn own_text_color(&self) -> Option<u32> {
        self.resolved_state()?.text_color()
    }

    pub(crate) fn has_text_color_style(&self) -> bool {
        self.state_styles
            .as_ref()
            .is_some_and(|styles| styles.sets_color())
    }

    pub(crate) fn has_state_transform(&self) -> bool {
        self.state_styles
            .as_ref()
            .is_some_and(|styles| styles.sets_transform())
    }

    pub(crate) fn set_state_text_color(
        &mut self,
        own: Option<u32>,
        inherited: Option<u32>,
    ) -> bool {
        let before = self.state_text_color;
        self.own_state_color = own;
        self.state_text_color = own.or(inherited);
        before != self.state_text_color
    }

    pub(crate) fn state_text_color(&self) -> Option<u32> {
        self.state_text_color
    }

    pub(crate) fn own_state_color(&self) -> Option<u32> {
        self.own_state_color
    }

    /// Reads whether the node has focus, returning true if focus changed and
    /// `state_text_color` needs a deferred refresh.
    pub(crate) fn sync_focus_state(&self, window: &Window) -> bool {
        let Some(handle) = &self.focus_handle else {
            return false;
        };
        let focused = handle.is_focused(window);
        if self.focused.replace(focused) == focused {
            return false;
        }
        self.has_text_color_style()
    }

    pub(crate) fn is_focus_ring_control(&self) -> bool {
        if self.component == "TextInput" {
            return false;
        }
        if let Some(interactive) = &self.interactive {
            return interactive.shows_default_focus_ring();
        }
        if self.view.accessibility_disabled || !self.view.accessibility_responds_to_interaction {
            return false;
        }
        self.component == "Switch"
            || matches!(
                self.accessibility_role(),
                Some(
                    Role::Button
                        | Role::DefaultButton
                        | Role::Link
                        | Role::Tab
                        | Role::CheckBox
                        | Role::RadioButton
                        | Role::Switch
                        | Role::ComboBox
                        | Role::Slider
                        | Role::SpinButton
                )
            )
    }

    pub(crate) fn shows_focus_ring(
        &self,
        window: &Window,
        outline_color: u32,
        outline_width: f32,
        resolved: Option<&style::StateStyle>,
    ) -> bool {
        let own_outline = self.view.outline_set
            || (outline_color != 0 && outline_width > 0.0)
            || resolved.is_some_and(style::StateStyle::sets_outline);
        self.is_focus_ring_control()
            && !own_outline
            && self.focus_visible.get()
            && self
                .focus_handle
                .as_ref()
                .is_some_and(|focus| focus.is_focused(window))
    }

    pub(crate) fn group_name(&self) -> Option<gpui::SharedString> {
        self.state_styles.as_ref()?.group.clone()
    }

    pub(crate) fn has_pointer_style(&self, kind: crate::interaction::Kind) -> bool {
        use crate::interaction::Kind;
        self.state_styles.as_ref().is_some_and(|styles| match kind {
            Kind::Press => styles.active.is_some() || styles.group_active.is_some(),
            Kind::Hover => styles.hover.is_some() || styles.group_hover.is_some(),
            Kind::Drag => styles.drag_over.is_some(),
        })
    }

    pub(crate) fn pointer_style_group(
        &self,
        kind: crate::interaction::Kind,
    ) -> Option<gpui::SharedString> {
        use crate::interaction::Kind;
        let styles = self.state_styles.as_ref()?;
        let grouped = match kind {
            Kind::Press => styles.group_active.as_ref(),
            Kind::Hover => styles.group_hover.as_ref(),
            Kind::Drag => None,
        };
        Some(grouped?.group.clone())
    }

    pub(crate) fn accepts_files(&self) -> bool {
        self.view.accepts_files
    }

    pub(crate) fn tooltip(&self) -> &str {
        &self.view.tooltip
    }

    pub(crate) fn draggable(&self) -> bool {
        self.view.draggable
    }

    pub(crate) fn droppable(&self) -> bool {
        self.view.droppable
    }

    #[cfg(test)]
    pub(crate) fn animated_transform(&self) -> Option<[f32; 16]> {
        self.animated_transform.as_deref().copied()
    }

    pub fn set_animated_transform(&mut self, transform: Option<[f32; 16]>) {
        self.animated_transform = transform.map(Box::new);
    }

    pub(crate) fn animated_props_differ(
        &self,
        props: &rn_gpui_sys::ffi::AnimatedPropsFlat,
    ) -> bool {
        let opacity = props.has_opacity
            && (!self.animated_opacity || self.view.opacity != props.opacity.clamp(0.0, 1.0));
        let transform = if props.has_transform {
            self.animated_transform.as_deref() != Some(&props.transform)
        } else {
            props.reset_transform && self.animated_transform.is_some()
        };
        let background = props.has_background_color
            && self.animated_background_color != Some(props.background_color);
        let text = props.has_text_color && self.animated_text_color != Some(props.text_color);
        opacity || transform || background || text
    }

    pub fn set_animated_background_color(&mut self, color: u32) {
        self.animated_background_color = Some(color);
    }

    pub fn set_animated_text_color(&mut self, color: u32) {
        self.animated_text_color = Some(color);
    }

    pub(crate) fn accessibility_role(&self) -> Option<Role> {
        if self.view.accessibility_important == 2 {
            return None;
        }
        if self.component == "Paragraph" && self.view.accessibility_role.is_empty() {
            return Some(Role::Label);
        }
        if self.component == "Image" && self.view.accessibility_role.is_empty() {
            return if self.view.accessible || !self.view.accessibility_label.is_empty() {
                Some(Role::Image)
            } else {
                None
            };
        }
        if self.component == "TextInput" && self.view.accessibility_role.is_empty() {
            return Some(if self.input().secure_text {
                Role::PasswordInput
            } else if self.input().multiline {
                Role::MultilineTextInput
            } else {
                Role::TextInput
            });
        }
        if self.view.accessibility_role.is_empty() {
            let traits = self.view.accessibility_traits;
            let trait_role = if traits & (1 << 0) != 0 {
                Some(Role::Button)
            } else if traits & (1 << 1) != 0 {
                Some(Role::Link)
            } else if traits & (1 << 2) != 0 {
                Some(Role::Image)
            } else if traits & (1 << 5) != 0 {
                Some(Role::Keyboard)
            } else if traits & (1 << 6) != 0 {
                Some(Role::Label)
            } else if traits & (1 << 7) != 0 {
                Some(Role::Note)
            } else if traits & (1 << 9) != 0 {
                Some(Role::Search)
            } else if traits & (1 << 12) != 0 {
                Some(Role::Slider)
            } else if traits & (1 << 15) != 0 {
                Some(Role::Heading)
            } else if traits & (1 << 16) != 0 {
                Some(Role::Switch)
            } else {
                None
            };
            if trait_role.is_some() {
                return trait_role;
            }
        }
        role_for_accessibility_role(&self.view.accessibility_role, self.view.accessible)
    }

    #[cfg(feature = "test-driver")]
    pub(crate) fn test_render_count(&self) -> u64 {
        self.render_count
    }

    #[cfg(test)]
    pub(crate) fn render_count_val(&self) -> u64 {
        self.render_count
    }

    pub(crate) fn defers_focus_handle(&self) -> bool {
        !self.takes_focus() && self.children.is_empty()
    }

    pub(crate) fn has_accessibility_focus_target(&self) -> bool {
        self.view.accessible || self.accessibility_role().is_some()
    }

    pub(crate) fn takes_focus(&self) -> bool {
        self.focusable || self.view.accessibility_has_escape_listener
    }

    pub(crate) fn from_op(
        op: &MountOp,
        surface_id: i32,
        host_reports: crate::store::HostReportQueue,
        mut app: Option<&mut gpui::App>,
    ) -> Self {
        let renders_native_surface = renders_native_surface_for_op(op);
        let text_input =
            crate::builtins::textinput::input::TextInputProps::from_json(&op.extension_props_json);
        let extension_props = crate::extensions::parse_extension_props(&op.extension_props_json);
        let scroll = crate::extensions::component_scroll(&op.component, &extension_props);
        let scroll_parts = scroll.as_ref().map(|scroll| {
            let parts = ScrollParts::at(point(scroll.offset.0, scroll.offset.1));
            parts.pin_to_end_active.set(scroll.pin_to_end);
            Box::new(parts)
        });
        let (host_component, host_container, mask_children) =
            Self::create_host_component(op, &host_reports, surface_id, app.as_deref_mut());
        let frame =
            if crate::extensions::component_portal(&op.component, &extension_props).is_some() {
                rn_gpui_sys::ffi::RectF {
                    x: 0.0,
                    y: 0.0,
                    ..op.frame
                }
            } else {
                op.frame
            };
        let mut view = Self {
            tag: op.tag,
            render_count: 0,
            hovered: false,
            pointer_handlers: None,
            surface_id,
            component: intern_component(&op.component),
            slot_shift: (op.component == crate::builtins::native_slot::COMPONENT).then(|| {
                crate::builtins::native_slot::register_host(&extension_props, op.tag);
                Rc::new(Cell::new(point(0.0, 0.0)))
            }),
            extension_props_hash: json_hash(&op.extension_props_json),
            native_surface: None,
            renders_native_surface,
            native_surface_descendants: u32::from(renders_native_surface),
            native_surface_counted: false,
            effect_group_descendants: 0,
            forms_effect_group: false,
            host_component,
            host_index: op.host_index,
            host_container,
            mask_children,
            intrinsic_size: None,
            host_reports,
            surface_origin: crate::surface::SurfaceOrigin::default(),
            frame,
            subtree_bounds: RectF {
                x: 0.0,
                y: 0.0,
                w: frame.w,
                h: frame.h,
            },
            subtree_flags: SubtreeFlags::EMPTY,
            view: ViewProps::from(&op.view),
            animated_transform: None,
            animated_background_color: None,
            gradient_cache: None,
            animated_text_color: None,
            animated_opacity: false,
            focused: Cell::new(false),
            focus_visible: Cell::new(false),
            state_text_color: None,
            own_state_color: None,
            state_styles: None,
            paragraph: op.has_paragraph.then(|| Box::new(paragraph_of(op))),
            prepared_paragraph: op
                .has_paragraph
                .then(|| {
                    crate::text::take_prepared(op.paragraph.prepared, op.paragraph.prepared_width)
                })
                .flatten()
                .map(Box::new),
            text_input: (op.component == "TextInput").then(|| {
                Box::new(crate::builtins::textinput::input::TextInputState {
                    text: text_input.text.clone(),
                    prop_text: text_input.text.clone(),
                    placeholder: text_input.placeholder.clone(),
                    placeholder_mode: text_input.text.is_empty(),
                    selection_color: text_input.selection_color,
                    text_color: op
                        .paragraph
                        .fragments
                        .first()
                        .map(|fragment| fragment.color)
                        .filter(|color| *color != 0)
                        .unwrap_or(0xff000000),
                    multiline: text_input.multiline,
                    editable: text_input.editable,
                    placeholder_color: crate::builtins::textinput::input::placeholder_color(
                        text_input.placeholder_color,
                    ),
                    caret_hidden: text_input.caret_hidden,
                    select_on_focus: text_input.select_on_focus,
                    submit_behavior: text_input.submit_behavior,
                    max_length: text_input.max_length,
                    context_menu_hidden: text_input.context_menu_hidden,
                    has_on_paste: text_input.on_paste,
                    secure_text: text_input.secure,
                    ..crate::builtins::textinput::input::TextInputState::EMPTY
                })
            }),
            text_selection: 0..0,
            text_selection_anchor: None,
            transition: None,
            transition_forward: false,
            transition_progress_sent: None,
            transition_end_refreshed: None,
            scroll: scroll.map(Box::new),
            virtual_view_mode: Cell::new(None),
            scroll_parts,
            focusable: Self::focusable_from_op(&op.component, &op.view, false),
            pending_text_input_focus: None,
            children: Vec::new(),
            parent: None,
            renderer_frame: None,
            renderer_decoration: None,
            inherited: Inherited::default(),
            focus_handle: None,
            focus_handle_is_external: false,
            focus_instance_id: 0,
            focus_subscriptions: Vec::new(),
            interactive: None,
            extension_props: shared_extension_props(extension_props),
        };
        if view.component == "TextInput" {
            view.input_mut().selection = crate::builtins::textinput::input::initial_selection(
                &view.input().text,
                text_input.selection,
            );
            view.sync_input_paragraph();
        }
        view.apply_switch_state();
        view.state_styles = style::StateStyles::from_flat(&view.view);
        view.sync_effect_group();
        if let (Some(renderer), Some(app)) =
            (crate::extensions::component_renderer(&view.component), app)
        {
            if let Some(component) = renderer.interactive(&view.component_node_shallow(), app) {
                view.set_interactive(component);
            }
        }
        view
    }

    pub(crate) fn set_interactive(
        &mut self,
        component: std::rc::Rc<dyn crate::extensions::InteractiveComponent>,
    ) {
        self.interactive = Some(component);
        self.focusable = true;
    }

    pub(crate) fn take_gradient_image(&mut self) -> Option<std::sync::Arc<gpui::RenderImage>> {
        self.gradient_cache.take().and_then(|cache| cache.image)
    }

    pub(crate) fn take_stale_gradient_image(
        &mut self,
    ) -> Option<std::sync::Arc<gpui::RenderImage>> {
        let is_stale = self.gradient_cache.as_ref().is_some_and(|cache| {
            self.view.background_json.is_empty() || cache.json != self.view.background_json
        });
        if is_stale {
            self.take_gradient_image()
        } else {
            None
        }
    }

    pub(crate) fn gradient_element(
        &mut self,
        frame: RectF,
        scale: (f32, f32),
    ) -> (
        Option<AnyElement>,
        Option<std::sync::Arc<gpui::RenderImage>>,
    ) {
        let json = &self.view.background_json;
        if json.is_empty() {
            return (None, self.take_gradient_image());
        }
        let size = (
            (frame.w * 10.0).round() as u32,
            (frame.h * 10.0).round() as u32,
        );
        let stale = self
            .gradient_cache
            .as_ref()
            .is_none_or(|cache| cache.json != *json || cache.size != size);
        let dropped = if stale {
            let old = self.gradient_cache.take().and_then(|cache| cache.image);
            let image = crate::gradient::Background::parse(json).map(|background| {
                let (width, height, mut bytes) =
                    background.render(frame.w, frame.h, GRADIENT_RASTER_LIMIT);
                for pixel in bytes.chunks_exact_mut(4) {
                    pixel.swap(0, 2);
                }
                let buffer = image::RgbaImage::from_raw(width, height, bytes);
                buffer.map(|buffer| {
                    std::sync::Arc::new(gpui::RenderImage::new(vec![image::Frame::new(buffer)]))
                })
            });
            self.gradient_cache = Some(Box::new(GradientCache {
                json: json.clone(),
                size,
                image: image.flatten(),
            }));
            old
        } else {
            None
        };
        let Some(image) = self
            .gradient_cache
            .as_ref()
            .and_then(|cache| cache.image.clone())
        else {
            return (None, dropped);
        };
        let radii = self.view.border_radii;
        let corners = gpui::Corners {
            top_left: px(radii.tl * scale.0),
            top_right: px(radii.tr * scale.0),
            bottom_right: px(radii.br * scale.0),
            bottom_left: px(radii.bl * scale.0),
        };
        (
            Some(
                gpui::canvas(
                    |_, _, _| (),
                    move |bounds, (), window, _cx| {
                        let _ =
                            window.paint_image(bounds, bounds, corners, image.clone(), 0, false);
                    },
                )
                .absolute()
                .top_0()
                .left_0()
                .size_full()
                .into_any_element(),
            ),
            dropped,
        )
    }

    #[cfg(test)]
    pub(crate) fn gradient_image_id(&self) -> Option<gpui::ImageId> {
        self.gradient_cache
            .as_ref()
            .and_then(|cache| cache.image.as_ref())
            .map(|image| image.id)
    }

    fn apply_switch_state(&mut self) {
        if self.component != "Switch" {
            return;
        }
        let on = self
            .extension_props
            .get("value")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false);
        self.view.accessibility_checked = if on { 2 } else { 1 };
    }

    fn patch_layout_view(&mut self, op: &MountOp) {
        let patch = op.layout_patch;
        if patch & 1 != 0 {
            self.view.content_insets = op.view.content_insets;
            self.view.display_none = op.view.display_none;
        }
        if patch & 2 != 0 {
            self.view.border_widths = op.view.border_widths;
        }
        if patch & 4 != 0 {
            self.view.border_radii = op.view.border_radii;
        }
        if patch & 8 != 0 {
            self.view.transform = op.view.transform;
            self.view.has_transform = op.view.has_transform;
            self.view.transform_origin_set = op.view.transform_origin_set;
        }
    }

    pub fn apply_insert_layout(&mut self, op: &MountOp) {
        self.frame = op.frame;
        if op.layout_patch & 15 != 0 {
            self.patch_layout_view(op);
        }
    }

    fn focusable_from_op(
        component: &str,
        view: &rn_gpui_sys::ffi::ViewPropsFlat,
        has_interactive: bool,
    ) -> bool {
        view.focusable
            || view.has_tab_index
            || component == "TextInput"
            || crate::extensions::component_renderer(component)
                .is_some_and(|renderer| renderer.focusable_by_default())
            || has_interactive
    }

    pub(crate) fn update_from_op_without_host(
        &mut self,
        op: &MountOp,
    ) -> Option<PendingHostUpdate> {
        let extension_props = crate::extensions::parse_extension_props(&op.extension_props_json);
        let previous_size = (self.frame.w, self.frame.h);
        self.frame =
            if crate::extensions::component_portal(&op.component, &extension_props).is_some() {
                rn_gpui_sys::ffi::RectF {
                    x: 0.0,
                    y: 0.0,
                    ..op.frame
                }
            } else {
                op.frame
            };
        if op.props_changed {
            let was_focusable = self.focusable;
            self.view = ViewProps::from(&op.view);
            self.focusable =
                Self::focusable_from_op(&self.component, &op.view, self.interactive.is_some());
            let is_modal_container = self.view.accessibility_modal
                || crate::extensions::component_portal(&self.component, &extension_props)
                    .is_some_and(|portal| portal.visible);
            if was_focusable
                && !self.focusable
                && !self.view.accessibility_has_escape_listener
                && !is_modal_container
            {
                self.focus_handle = None;
                self.focus_handle_is_external = false;
                self.focus_instance_id = 0;
                self.focus_subscriptions.clear();
            }
            self.state_styles = style::StateStyles::from_flat(&self.view);
            self.animated_opacity = false;
            if self.component == "TextInput" {
                crate::builtins::textinput::input::apply_update(self, op);
            }
        }
        if !op.props_changed && op.layout_patch & 15 != 0 {
            self.patch_layout_view(op);
        }
        if self.component == "TextInput" && previous_size != (self.frame.w, self.frame.h) {
            crate::builtins::textinput::input::keep_caret_visible(self);
        }
        if op.layout_patch & 16 != 0 {
            if let Some(paragraph) = self.paragraph.as_mut() {
                paragraph.selectable = op.paragraph.selectable;
            }
        }
        if op.layout_patch & 32 != 0 && !op.props_changed {
            self.extension_props_hash = json_hash(&op.extension_props_json);
            self.extension_props = shared_extension_props(extension_props.clone());
            if self.component == "TextInput" {
                crate::builtins::textinput::input::apply_update(self, op);
            }
        }
        if op.has_paragraph {
            self.prepared_paragraph =
                crate::text::take_prepared(op.paragraph.prepared, op.paragraph.prepared_width)
                    .map(Box::new);
            self.paragraph = Some(Box::new(paragraph_of(op)));
            if let (Some(fragment), Some(input)) = (
                op.paragraph.fragments.first(),
                self.text_input.as_deref_mut(),
            ) {
                if fragment.color != 0 && !input.placeholder_mode {
                    input.text_color = fragment.color;
                }
            }
        }
        if self.component == "TextInput" {
            self.sync_input_paragraph();
        }
        if let Some(next) = crate::extensions::component_scroll(&op.component, &extension_props) {
            let was_pinned = self.scroll.as_ref().is_some_and(|prev| prev.pin_to_end);
            let now_pinned = next.pin_to_end;
            if let Some(previous) = &mut self.scroll {
                previous.content_size = next.content_size;
                previous.horizontal = next.horizontal;
                previous.enabled = next.enabled;
                previous.indicator = next.indicator;
                previous.event = next.event;
                previous.snap = next.snap;
                previous.deceleration = next.deceleration;
                previous.event_throttle_ms = next.event_throttle_ms;
                previous.pin_to_end = next.pin_to_end;
            } else {
                self.scroll = Some(Box::new(next));
            }
            let parts = self.parts_mut();
            parts.handle_stale = true;
            if !now_pinned {
                parts.pin_to_end_active.set(false);
            } else if !was_pinned {
                parts.pin_to_end_active.set(true);
            }
        }
        let pending_host = self.prepare_host_update(op);
        if op.props_changed {
            self.extension_props = shared_extension_props(extension_props);
            self.extension_props_hash = json_hash(&op.extension_props_json);
        }
        self.apply_switch_state();
        pending_host
    }

    #[cfg(test)]
    pub(crate) fn update_from_op(&mut self, op: &MountOp, app: Option<&mut gpui::App>) {
        if let Some(pending) = self.update_from_op_without_host(op) {
            let result = Self::run_pending_host_update(pending, op, app);
            self.finish_host_update(result);
        }
    }

    fn prepare_host_update(&mut self, op: &MountOp) -> Option<PendingHostUpdate> {
        if self.host_component.is_none() && op.host_emitter_handle != 0 {
            Some(PendingHostUpdate::Create {
                host_reports: self.host_reports.clone(),
                surface_id: self.surface_id,
            })
        } else if op.host_props_handle != 0 && self.host_component.is_some() {
            let component = self.host_component.take()?;
            Some(PendingHostUpdate::Update {
                component,
                native_surface: self.native_surface.clone(),
                host_context: self.host_context(),
                view_context: self.host_context(),
            })
        } else {
            None
        }
    }

    pub(crate) fn run_pending_host_update(
        pending: PendingHostUpdate,
        op: &MountOp,
        mut app: Option<&mut gpui::App>,
    ) -> HostUpdateResult {
        match pending {
            PendingHostUpdate::Create {
                host_reports,
                surface_id,
            } => {
                let (component, container, mask_children) =
                    Self::create_host_component(op, &host_reports, surface_id, app);
                HostUpdateResult::Created {
                    component,
                    container,
                    mask_children,
                }
            }
            PendingHostUpdate::Update {
                mut component,
                native_surface,
                host_context,
                view_context,
            } => {
                // SAFETY: an `Update` op's props handle is owned by this call.
                let props =
                    unsafe { crate::host_component::PropsHandle::from_raw(op.host_props_handle) };
                let mut changed = Vec::with_capacity(1 + op.host_changed_more.len());
                changed.push(op.host_changed);
                changed.extend_from_slice(&op.host_changed_more);
                crate::counters::bump(crate::counters::Counter::HostUpdateCalls);
                {
                    let (cx, _scope) = host_context.enter_with(app.as_deref_mut());
                    component.update(props, &changed, cx);
                }
                if let Some(surface) = &native_surface {
                    let (cx, _scope) = view_context.enter_with(app);
                    component.update_view(surface.view(), &changed, cx);
                }
                HostUpdateResult::Updated(component)
            }
        }
    }

    pub(crate) fn finish_host_update(&mut self, result: HostUpdateResult) {
        match result {
            HostUpdateResult::Created {
                component,
                container,
                mask_children,
            } => {
                self.host_component = component;
                self.host_container = container;
                self.mask_children = mask_children;
            }
            HostUpdateResult::Updated(component) => {
                self.host_component = Some(component);
            }
        }
    }

    fn create_host_component(
        op: &MountOp,
        host_reports: &crate::store::HostReportQueue,
        surface_id: i32,
        app: Option<&mut gpui::App>,
    ) -> (
        Option<Box<dyn crate::host_component::HostObject>>,
        bool,
        bool,
    ) {
        // SAFETY: C++ made these handles for this op and gave them to Rust.
        let (props, emitter) = unsafe { Self::claim_host_handles(op) };
        let Some(entry) = (op.host_index >= 0)
            .then(|| crate::host_component::entry(op.host_index as u32))
            .flatten()
        else {
            return (None, false, false);
        };
        let missing_props = props.is_none();
        let (Some(props), Some(emitter)) = (props, emitter) else {
            if missing_props && entry.is_registered() {
                log::error!(
                    "[host-component] {} (tag {}) was created without its props or emitter",
                    entry.name,
                    op.tag
                );
            }
            return (None, entry.options.container, entry.options.mask_children);
        };
        let cx = crate::host_component::HostContext::queued(op.tag, host_reports.clone())
            .on_surface(surface_id);
        let (cx, _scope) = cx.enter_with(app);
        let object = entry.create(props, emitter, cx);
        if object.is_none() && !entry.options.mask_children {
            log::error!(
                "[host-component] {} is declared but no package registered it; the node renders nothing",
                entry.name
            );
        }
        (object, entry.options.container, entry.options.mask_children)
    }

    unsafe fn claim_host_handles(
        op: &MountOp,
    ) -> (
        Option<crate::host_component::PropsHandle>,
        Option<crate::host_component::EmitterHandle>,
    ) {
        let props = (op.host_props_handle != 0)
            .then(|| crate::host_component::PropsHandle::from_raw(op.host_props_handle));
        let emitter = (op.host_emitter_handle != 0)
            .then(|| crate::host_component::EmitterHandle::from_raw(op.host_emitter_handle));
        (props, emitter)
    }

    pub(crate) fn set_parent(&mut self, parent: Option<i32>) {
        self.parent = parent;
    }

    pub fn insert_child(&mut self, index: usize, tag: i32) -> i64 {
        let index = index.min(self.children.len());
        self.children.insert(index, tag);
        self.sync_effect_group()
    }

    pub fn remove_child(&mut self, tag: i32) -> i64 {
        self.children.retain(|child_tag| *child_tag != tag);
        self.sync_effect_group()
    }

    #[cfg(feature = "test-driver")]
    pub(crate) fn native_surface(&self) -> Option<&crate::native_surface::NativeSurface> {
        self.native_surface.as_deref()
    }

    pub(crate) fn subtree_forms_effect_group(&self) -> bool {
        self.effect_group_descendants > 0
    }

    fn props_form_effect_group(&self) -> bool {
        (is_translucent(self.view.opacity) && !self.children.is_empty())
            || self.view.mix_blend_mode != 0
            || self.view.isolate
            || self.mask_children
            || self.view.filter_json.contains("\"blur\"")
            || self.view.filter_json.contains("\"dropShadow\"")
    }

    pub(crate) fn sync_effect_group(&mut self) -> i64 {
        let forms = self.props_form_effect_group();
        if forms == self.forms_effect_group {
            return 0;
        }
        self.forms_effect_group = forms;
        if forms {
            self.effect_group_descendants += 1;
            1
        } else {
            self.effect_group_descendants = self.effect_group_descendants.saturating_sub(1);
            -1
        }
    }

    pub(crate) fn add_effect_group_descendants(&mut self, delta: u32) -> bool {
        let before = self.effect_group_descendants;
        self.effect_group_descendants = before.saturating_add(delta);
        before == 0 && self.effect_group_descendants != 0
    }

    pub(crate) fn sub_effect_group_descendants(&mut self, delta: u32) -> bool {
        let before = self.effect_group_descendants;
        self.effect_group_descendants = before.saturating_sub(delta);
        before != 0 && self.effect_group_descendants == 0
    }

    pub(crate) fn flush_scroll_state(&self, host: &crate::host::Host) {
        let Some(parts) = &self.scroll_parts else {
            return;
        };
        if parts.sync_pending.replace(false) {
            let offset = parts.position.get();
            host.set_scroll_offset(self.tag, offset.x, offset.y);
        }
    }

    pub(crate) fn subtree_renders_native_surface(&self) -> bool {
        self.native_surface_descendants > 0
    }

    pub(crate) fn take_native_surface_contribution(&mut self) -> u32 {
        if !self.native_surface_counted {
            return 0;
        }
        self.native_surface_counted = false;
        self.native_surface_descendants
    }

    pub(crate) fn mark_native_surface_counted(&mut self) {
        self.native_surface_counted = true;
    }

    pub(crate) fn add_native_surface_descendants(&mut self, delta: u32) -> bool {
        let before = self.native_surface_descendants;
        self.native_surface_descendants = before.saturating_add(delta);
        before == 0 && self.native_surface_descendants != 0
    }

    pub(crate) fn sub_native_surface_descendants(&mut self, delta: u32) -> bool {
        let before = self.native_surface_descendants;
        self.native_surface_descendants = before.saturating_sub(delta);
        before != 0 && self.native_surface_descendants == 0
    }

    pub(crate) fn local_transform(&self) -> (f32, f32, f32, f32) {
        if self.effective_transform().is_none() {
            return (1.0, 1.0, 0.0, 0.0);
        }
        (1.0, 1.0, 0.0, 0.0)
    }

    pub(crate) fn is_transparent(&self) -> bool {
        let state_opacity = self
            .resolved_state()
            .and_then(|state| state.opacity())
            .filter(|_| !self.animated_opacity);
        state_opacity.unwrap_or(self.view.opacity) <= 0.0
    }

    pub(crate) fn backface_hidden(&self) -> bool {
        self.view.backface_hidden
            && self
                .effective_transform()
                .is_some_and(|matrix| crate::transform::faces_away(&matrix))
    }

    pub(crate) fn gpui_transform(&self, scale: (f32, f32)) -> Option<gpui::TransformationMatrix> {
        let m = self.effective_transform()?;
        if crate::transform::is_three_dimensional(&m) {
            log::debug!(
                "[transform] tag={} has perspective or a turn about x or y; drawn flat",
                self.tag
            );
        }
        let mut matrix = crate::transform::affine(&m)?;
        matrix.translation[0] *= scale.0;
        matrix.translation[1] *= scale.1;
        if !self.view.transform_origin_set {
            matrix = gpui::TransformationMatrix::about(
                self.frame.w * scale.0 / 2.0,
                self.frame.h * scale.1 / 2.0,
                matrix,
            );
        }
        Some(matrix)
    }

    pub(crate) fn stable_paint_tree<'a>(&'a self, cx: &'a App) -> crate::extensions::TreeView<'a> {
        static NO_NODES: std::sync::OnceLock<HashMap<i32, crate::extensions::NodeSnapshot>> =
            std::sync::OnceLock::new();
        static NO_RETAINED: std::sync::OnceLock<HashMap<i32, Vec<i32>>> =
            std::sync::OnceLock::new();
        crate::extensions::TreeView {
            nodes: std::borrow::Cow::Borrowed(NO_NODES.get_or_init(HashMap::new)),
            root_tags: Vec::new(),
            top_inset: self.inherited.window_top_inset,
            animations_enabled: !cx.reduce_motion()
                && !crate::animation_policy::animations_disabled(),
            current: Some((self.tag, self.snapshot())),
            retained: NO_RETAINED.get_or_init(HashMap::new),
        }
    }

    pub(crate) fn own_layout_frame(&self, cx: &App) -> RectF {
        match self.renderer_frame {
            Some(frame) => frame,
            None if crate::extensions::component_renderer(&self.component).is_some() => {
                self.layout_frame(&self.stable_paint_tree(cx))
            }
            None => self.frame,
        }
    }

    pub(crate) fn own_layout_frame_cached(&self) -> RectF {
        self.renderer_frame.unwrap_or(self.frame)
    }

    pub(crate) fn transition_state(&self) -> Option<crate::extensions::TransitionState> {
        let (transition, started_at) = *self.transition.as_deref()?;
        Some(crate::extensions::TransitionState {
            transition,
            started_at,
            progress: transition.progress_now(started_at),
        })
    }

    pub(crate) fn transition_active(&self, cx: &App) -> bool {
        if cx.reduce_motion() || crate::animation_policy::animations_disabled() {
            return false;
        }
        self.transition
            .as_deref()
            .is_some_and(|(transition, started_at)| transition.progress_now(*started_at) < 1.0)
    }

    pub(crate) fn decoration(&self, cx: &App) -> crate::extensions::Decoration {
        if let Some(decoration) = self.renderer_decoration {
            return decoration;
        }
        let Some(renderer) = crate::extensions::component_renderer(&self.component) else {
            return crate::extensions::Decoration::default();
        };
        let nodes = HashMap::default();
        let retained = HashMap::default();
        let tree = crate::extensions::TreeView {
            nodes: std::borrow::Cow::Borrowed(&nodes),
            root_tags: Vec::new(),
            top_inset: self.inherited.window_top_inset,
            animations_enabled: !cx.reduce_motion()
                && !crate::animation_policy::animations_disabled(),
            current: Some((self.tag, self.snapshot())),
            retained: &retained,
        };
        renderer.decorate(&self.component_node_shallow(), &tree)
    }

    pub(crate) fn layout_frame(&self, tree: &crate::extensions::TreeView) -> RectF {
        if let Some(frame) = self.renderer_frame {
            return frame;
        }
        crate::extensions::component_renderer(&self.component)
            .and_then(|renderer| renderer.layout_frame(&self.component_node_shallow(), tree))
            .unwrap_or(self.frame)
    }

    fn is_mask_in(&self, tree: &crate::extensions::TreeView) -> bool {
        self.parent.is_some_and(|parent| {
            tree.nodes.get(&parent).is_some_and(|parent| {
                parent.mask_children && parent.children.first() == Some(&self.tag)
            })
        })
    }

    pub(crate) fn hides_subtree(&self, tree: &crate::extensions::TreeView) -> bool {
        crate::extensions::component_renderer(&self.component)
            .is_some_and(|renderer| renderer.hides_subtree(&self.component_node_shallow(), tree))
    }

    pub(crate) fn origin_frame_with_tree(&self, tree: &crate::extensions::TreeView) -> (f32, f32) {
        let frame = self.layout_frame(tree);
        (frame.x, frame.y)
    }

    pub(crate) fn inherit_input(&self, tree: &crate::extensions::TreeView) -> InheritInput {
        InheritInput {
            origin_frame: self.origin_frame_with_tree(tree),
            transform: self.local_transform(),
            scroll: self
                .scroll
                .as_ref()
                .and(self.scroll_parts.as_ref())
                .map(|parts| parts.position.clone()),
            slot_shift: self.slot_shift.clone(),
            accessible: self.view.accessible,
            hides_descendants: self.view.accessibility_hidden
                || self.view.accessibility_important == 3
                || self.view.display_none
                || self.is_mask_in(tree),
            hides_subtree: self.hides_subtree(tree),
            other_modal_child: false,
            focusable_or_accessible: self.focusable || self.view.accessible,
            window_control: self.window_control_role(),
            ignores_pointer: self.view.pointer_events == crate::events::POINTER_EVENTS_NONE,
        }
    }

    pub(crate) fn window_offset(&self) -> (f32, f32) {
        if self.surface_is_placed() {
            return (0.0, 0.0);
        }
        let insets = crate::desktop::window_frame::insets_of(self.surface_id);
        (
            insets.left,
            crate::desktop::gpui_menu::menu_bar_inset_for_window_id(self.surface_id as u32)
                + insets.top,
        )
    }

    pub fn absolute_origin(&self) -> Point<Pixels> {
        let (mut x, mut y) = self.inherited.origin_unscrolled;
        for link in self.inherited.scrollers.iter() {
            let offset = link.position.get();
            x -= link.scale.0 * offset.x;
            y -= link.scale.1 * offset.y;
        }
        let (surface_x, surface_y) = self.surface_origin.get();
        point(px(x + surface_x), px(y + surface_y))
    }

    pub(crate) fn window_to_local(&self, position: Point<Pixels>) -> Point<Pixels> {
        let origin = self.absolute_origin();
        let (offset_x, offset_y) = self.window_offset();
        point(
            position.x - origin.x - px(offset_x),
            position.y - origin.y - px(offset_y),
        )
    }

    pub(crate) fn contains_window_point(&self, position: Point<Pixels>) -> bool {
        let local = self.window_to_local(position);
        let width = px(self.frame.w * self.inherited.scale.0.abs());
        let height = px(self.frame.h * self.inherited.scale.1.abs());
        local.x >= px(0.0) && local.y >= px(0.0) && local.x < width && local.y < height
    }

    pub(crate) fn surface_is_placed(&self) -> bool {
        self.surface_origin.is_placed()
    }

    pub(crate) fn with_surface_origin(mut self, origin: crate::surface::SurfaceOrigin) -> Self {
        self.surface_origin = origin;
        self
    }

    pub(crate) fn cumulative_scale(&self) -> (f32, f32) {
        (self.inherited.scale.0.abs(), self.inherited.scale.1.abs())
    }

    #[cfg(debug_assertions)]
    pub(crate) fn verify_inherited(&self, tree: &NodeTree, cx: &App) {
        let walked = tree.absolute_origin_walked(self.tag, cx);
        let cached = self.absolute_origin();
        for (field, walked, cached) in [
            ("origin.x", f32::from(walked.x), f32::from(cached.x)),
            ("origin.y", f32::from(walked.y), f32::from(cached.y)),
        ] {
            if (walked - cached).abs() > 0.01 {
                log::error!(
                    "[inherited] mismatch tag={} field={field} cached={cached} walked={walked}",
                    self.tag
                );
            }
        }
    }

    pub(crate) fn sync_input_paragraph(&mut self) {
        let Some(input) = self.text_input.as_deref_mut() else {
            return;
        };
        let show_placeholder = input.text.is_empty();
        let visible = if show_placeholder {
            &input.placeholder
        } else {
            &input.text
        };
        let Some(paragraph) = self.paragraph.as_mut() else {
            return;
        };
        if paragraph.fragments.is_empty() {
            if visible.is_empty() {
                return;
            }
            paragraph
                .fragments
                .push(rn_gpui_sys::ffi::TextFragmentFlat {
                    text: visible.clone(),
                    font_family: String::new(),
                    font_size: 14.0,
                    font_weight: 400,
                    italic: false,
                    color: if show_placeholder {
                        input.placeholder_color
                    } else {
                        input.text_color
                    },
                    line_height: 0.0,
                    letter_spacing: 0.0,
                    underline: false,
                    strikethrough: false,
                    text_transform: 0,
                    font_variant: 0,
                    background_color: 0,
                    ..Default::default()
                });
        } else {
            paragraph.fragments[0].text.clone_from(visible);
            if show_placeholder && !input.placeholder_mode {
                input.text_color = paragraph.fragments[0].color;
            }
            paragraph.fragments[0].color = if show_placeholder {
                input.placeholder_color
            } else if input.placeholder_mode {
                input.text_color
            } else {
                paragraph.fragments[0].color
            };
            paragraph.fragments.truncate(1);
        }
        input.placeholder_mode = show_placeholder;
    }

    pub(crate) fn pointer_handlers(
        &mut self,
        control_area: Option<gpui::WindowControlArea>,
        os_owns_press: bool,
    ) -> Rc<PointerHandlers> {
        if self.inherited.ignores_pointer {
            return Rc::default();
        }
        let cacheable = crate::extensions::component_renderer(&self.component).is_none();
        let key = PointerHandlersKey {
            role: self.window_control_role(),
            inherited_area: self.inherited.window_control_area,
            pointer_events: self.view.pointer_events,
            drags: control_area == Some(gpui::WindowControlArea::Drag),
            os_owns_press,
        };
        if let Some((cached, handlers)) = &self.pointer_handlers {
            if cacheable && *cached == key {
                return handlers.clone();
            }
        }
        if cacheable {
            let shared = SHARED_POINTER_HANDLERS.with_borrow(|shared| {
                shared
                    .iter()
                    .find(|(shared_key, _)| *shared_key == key)
                    .map(|(_, handlers)| handlers.clone())
            });
            if let Some(handlers) = shared {
                self.pointer_handlers = Some((key, handlers.clone()));
                return handlers;
            }
        }
        let mut handlers = PointerHandlers::default();
        let input_spec = crate::extensions::component_renderer(&self.component).map(|renderer| {
            let node = self.component_node_shallow();
            let spec = renderer.input(&node);
            (spec, node)
        });
        let claims_press = input_spec.is_some()
            && crate::extensions::component_renderer(&self.component)
                .is_some_and(|renderer| renderer.claims_press(&self.component_node_shallow()));
        let mut late_left_down: Vec<crate::pointer_area::PointerHandler<MouseDownEvent>> =
            Vec::new();
        let mut late_left_up: Vec<crate::pointer_area::PointerHandler<MouseUpEvent>> = Vec::new();
        if let Some((spec, node)) = input_spec {
            let node_tag = self.tag;
            for button in [
                crate::events::Button::Left,
                crate::events::Button::Middle,
                crate::events::Button::Right,
                crate::events::Button::Back,
                crate::events::Button::Forward,
            ] {
                let wants_hook = spec.mouse_buttons.contains(button);
                let begins_drag = spec.drag && button == crate::events::Button::Left;
                if !wants_hook && !begins_drag {
                    continue;
                }
                let down_component = node.clone();
                let handler: crate::pointer_area::PointerHandler<MouseDownEvent> =
                    Rc::new(move |_: &Node, event: &MouseDownEvent, window, cx| {
                        let captured = wants_hook
                            && run_component_hook(
                                node_tag,
                                &down_component,
                                window,
                                cx,
                                event.position,
                                button,
                                event.click_count,
                                event.modifiers,
                                ComponentHook::Down,
                            );
                        if begins_drag {
                            crate::component_drag::press(
                                window,
                                cx,
                                node_tag,
                                event.position,
                                captured,
                            );
                        }
                    });
                match button {
                    crate::events::Button::Left if claims_press => late_left_down.push(handler),
                    crate::events::Button::Left => handlers.left_down.push(handler),
                    crate::events::Button::Middle => handlers.middle_down.push(handler),
                    crate::events::Button::Right => handlers.right_down.push(handler),
                    crate::events::Button::Back => handlers.back_down.push(handler),
                    crate::events::Button::Forward => handlers.forward_down.push(handler),
                }
                if !wants_hook {
                    continue;
                }
                let up_component = node.clone();
                let handler: crate::pointer_area::PointerHandler<MouseUpEvent> =
                    Rc::new(move |_: &Node, event: &MouseUpEvent, window, cx| {
                        run_component_hook(
                            node_tag,
                            &up_component,
                            window,
                            cx,
                            event.position,
                            button,
                            event.click_count,
                            event.modifiers,
                            ComponentHook::Up,
                        );
                    });
                match button {
                    crate::events::Button::Left if claims_press => late_left_up.push(handler),
                    crate::events::Button::Left => handlers.left_up.push(handler),
                    crate::events::Button::Middle => handlers.middle_up.push(handler),
                    crate::events::Button::Right => handlers.right_up.push(handler),
                    crate::events::Button::Back => handlers.back_up.push(handler),
                    crate::events::Button::Forward => handlers.forward_up.push(handler),
                }
            }
            if spec.hover {
                let hover_component = node;
                handlers
                    .hover
                    .push(Rc::new(move |_: &Node, hovered: bool, window, cx| {
                        let Some(store) = crate::store::store_from(cx) else {
                            return;
                        };
                        let resolved = {
                            let mut tree = store.read(cx).tree.borrow_mut();
                            let Some(node) = tree.nodes.get_mut(&node_tag) else {
                                return;
                            };
                            if node.hovered == hovered {
                                return;
                            }
                            node.hovered = hovered;
                            let component = node.component.clone();
                            crate::extensions::component_renderer(&component).map(|renderer| {
                                let fresh = tree
                                    .renderer_node(node_tag, &*renderer)
                                    .unwrap_or_else(|| hover_component.clone());
                                (renderer, fresh)
                            })
                        };
                        let Some((renderer, fresh)) = resolved else {
                            return;
                        };
                        let mut context = crate::extensions::input::InputContext {
                            node: &fresh,
                            window,
                            cx,
                            captured: false,
                        };
                        renderer.on_hover(&fresh, hovered, &mut context);
                    }));
            }
        }
        let inside_caption_button = !cfg!(target_os = "windows")
            && matches!(self.window_control_role(), WindowControlRole::Passive)
            && matches!(
                self.inherited.window_control_area,
                Some(
                    gpui::WindowControlArea::Min
                        | gpui::WindowControlArea::Max
                        | gpui::WindowControlArea::Close
                )
            );
        if !inside_caption_button
            && !matches!(
                self.view.pointer_events,
                crate::events::POINTER_EVENTS_NONE | crate::events::POINTER_EVENTS_BOX_NONE
            )
        {
            handlers.left_down.push(Rc::new(
                move |down_tag: &Node, event: &MouseDownEvent, window, cx| {
                    if ctrl_click_context_menu(down_tag, event, os_owns_press, window, cx) {
                        return;
                    }
                    if os_owns_press {
                        crate::events::hand_press_to_window();
                        return;
                    }
                    if crate::events::press_belongs_to_window() || crate::events::press_claimed() {
                        return;
                    }
                    let tag = *down_tag;
                    let Some(store) = crate::store::store_from(cx) else {
                        return;
                    };
                    let (tree, focus_registry) = {
                        let s = store.read(cx);
                        (s.tree.clone(), s.focus_registry.downgrade())
                    };
                    let (shares_native, target, is_text_input, selectable_text) = {
                        let tree_ref = tree.borrow();
                        let Some(this) = tree_ref.nodes.get(&tag) else {
                            return;
                        };
                        (
                            tree_ref.shares_pointer_with_native(tag),
                            crate::events::target(&tree_ref, tag),
                            this.component == "TextInput",
                            crate::builtins::text_select::is_selectable(this),
                        )
                    };
                    if shares_native {
                        crate::events::mark_native_press();
                    }
                    if selectable_text {
                        crate::builtins::text_select::begin(
                            tag,
                            event.position,
                            event.click_count,
                            cx,
                        );
                    } else {
                        crate::builtins::text_select::clear_for_press_on(tag, cx);
                    }
                    let Some(target) = target else {
                        return;
                    };
                    if let Some(handle) = crate::node_tree::press_focus_handle(
                        &tree,
                        &focus_registry,
                        tag,
                        window,
                        cx,
                    ) {
                        window.focus(&handle, cx);
                    }
                    if is_text_input {
                        match event.click_count {
                            0 | 1 => crate::builtins::textinput::input::begin_selection_by_tag(
                                &tree,
                                tag,
                                event.position,
                                window,
                                cx,
                            ),
                            2 => crate::builtins::textinput::input::select_word_at_point_by_tag(
                                &tree,
                                tag,
                                event.position,
                                window,
                                cx,
                            ),
                            _ => {
                                crate::builtins::textinput::input::select_paragraph_at_point_by_tag(
                                    &tree,
                                    tag,
                                    event.position,
                                    window,
                                    cx,
                                )
                            }
                        }
                    }
                    crate::events::send(
                        window,
                        cx,
                        &target,
                        event.position,
                        crate::events::Phase::Start,
                        Some(crate::events::Button::Left),
                        modifier_state(event.modifiers),
                    );
                    crate::drag_drop::press(window, cx, &target, event.position);
                    let shares_native = tree.borrow().shares_pointer_with_native(tag);
                    if shares_native {
                        crate::events::claim_press();
                    } else if !crate::events::native_press() {
                        cx.stop_propagation();
                    }
                },
            ));
            handlers.middle_down.push(Rc::new(
                move |middle_tag: &Node, event: &MouseDownEvent, window, cx| {
                    dispatch_pointer_button(
                        middle_tag,
                        event,
                        crate::events::Button::Middle,
                        window,
                        cx,
                    );
                },
            ));
            handlers.middle_up.push(Rc::new(
                move |middle_up_tag: &Node, event: &MouseUpEvent, window, cx| {
                    dispatch_pointer_release(
                        middle_up_tag,
                        event,
                        crate::events::Button::Middle,
                        window,
                        cx,
                    );
                },
            ));
            handlers.right_up.push(Rc::new(
                move |right_up_tag: &Node, event: &MouseUpEvent, window, cx| {
                    dispatch_pointer_release(
                        right_up_tag,
                        event,
                        crate::events::Button::Right,
                        window,
                        cx,
                    );
                },
            ));
            handlers.right_down.push(Rc::new(
                move |right_tag: &Node, event: &MouseDownEvent, window, cx| {
                    dispatch_right_press(right_tag, event, window, cx);
                },
            ));
            handlers.mouse_move.push(Rc::new(
                move |move_tag: &Node, event: &MouseMoveEvent, window, cx| {
                    let Some(store) = crate::store::store_from(cx) else {
                        return;
                    };
                    let hit_target = {
                        let tree = store.read(cx).tree.borrow();
                        if !tree.nodes.contains_key(move_tag) {
                            return;
                        }
                        crate::events::target(&tree, *move_tag)
                    };
                    if crate::drag_drop::tracking() {
                        crate::drag_drop::moved(
                            window,
                            cx,
                            hit_target.as_ref(),
                            event.position,
                            event.pressed_button.is_some(),
                        );
                        cx.stop_propagation();
                        return;
                    }
                    if crate::file_drop::live(window, cx) {
                        crate::file_drop::over(window, cx, hit_target.as_ref(), event.position);
                        cx.stop_propagation();
                        return;
                    }
                    if event.pressed_button.is_some() {
                        crate::events::move_pressed(
                            window,
                            cx,
                            hit_target.as_ref(),
                            event.position,
                            modifier_state(event.modifiers),
                        );
                    } else {
                        crate::events::hover(window, cx, hit_target.as_ref(), event.position);
                        crate::events::move_hovered(
                            window,
                            cx,
                            hit_target.as_ref(),
                            event.position,
                            modifier_state(event.modifiers),
                        );
                    }
                    let active_target = crate::events::active_touch_target(cx);
                    let native_press = crate::events::native_press()
                        || active_target.as_ref().is_some_and(|target| {
                            store
                                .read(cx)
                                .tree
                                .borrow()
                                .shares_pointer_with_native(target.tag)
                        });
                    if (hit_target.is_some() || active_target.is_some())
                        && !(native_press && event.pressed_button.is_some())
                    {
                        cx.stop_propagation();
                    }
                },
            ));
            handlers.left_up.push(Rc::new(
                move |up_tag: &Node, event: &MouseUpEvent, window, cx| {
                    if os_owns_press {
                        crate::events::hand_press_to_window();
                        return;
                    }
                    if crate::events::press_belongs_to_window() || crate::events::press_claimed() {
                        return;
                    }
                    let Some(store) = crate::store::store_from(cx) else {
                        return;
                    };
                    let (target, in_host) = {
                        let tree = store.read(cx).tree.borrow();
                        if !tree.nodes.contains_key(up_tag) {
                            return;
                        }
                        (
                            crate::events::target(&tree, *up_tag),
                            tree.in_host_container(*up_tag),
                        )
                    };
                    if crate::drag_drop::tracking() {
                        if crate::drag_drop::released(window, cx, target.as_ref(), event.position) {
                            return;
                        }
                    }
                    if crate::file_drop::live(window, cx) {
                        crate::file_drop::landing(target, event.position);
                        return;
                    }
                    let active_target = crate::events::active_touch_target(cx);
                    if let Some(target) = active_target.as_ref() {
                        crate::events::send(
                            window,
                            cx,
                            target,
                            event.position,
                            crate::events::Phase::End,
                            Some(crate::events::Button::Left),
                            modifier_state(event.modifiers),
                        );
                    }
                    if active_target.is_some() || target.is_some() {
                        if in_host {
                            crate::events::claim_press();
                        } else if !crate::events::native_press() {
                            cx.stop_propagation();
                        }
                    }
                },
            ));
        }
        if control_area == Some(gpui::WindowControlArea::Drag) && !os_owns_press {
            handlers.left_down.push(Rc::new(
                move |_: &Node, event: &MouseDownEvent, window, cx| {
                    handle_drag_region_press(window, event.click_count, cfg!(target_os = "linux"));
                    cx.stop_propagation();
                },
            ));
        }
        handlers.left_down.extend(late_left_down);
        handlers.left_up.extend(late_left_up);
        if os_owns_press {
            handlers.left_down = handlers
                .left_down
                .into_iter()
                .map(
                    |handler| -> crate::pointer_area::PointerHandler<MouseDownEvent> {
                        Rc::new(move |node: &Node, event: &MouseDownEvent, window, cx| {
                            handler(node, event, window, cx);
                            cx.propagate();
                        })
                    },
                )
                .collect();
            handlers.left_up = handlers
                .left_up
                .into_iter()
                .map(
                    |handler| -> crate::pointer_area::PointerHandler<MouseUpEvent> {
                        Rc::new(move |node: &Node, event: &MouseUpEvent, window, cx| {
                            handler(node, event, window, cx);
                            cx.propagate();
                        })
                    },
                )
                .collect();
        }
        let handlers = Rc::new(handlers);
        if cacheable {
            SHARED_POINTER_HANDLERS.with_borrow_mut(|shared| shared.push((key, handlers.clone())));
            self.pointer_handlers = Some((key, handlers.clone()));
        }
        handlers
    }

    pub fn intrinsic_size(&self) -> Option<(f32, f32)> {
        self.intrinsic_size
    }

    pub(crate) fn set_intrinsic_size(&mut self, width: f32, height: f32) {
        self.intrinsic_size = Some((width, height));
    }

    pub(crate) fn host_reports(&self) -> crate::store::HostReportQueue {
        self.host_reports.clone()
    }

    pub(crate) fn host_context(&self) -> crate::host_component::HostContext {
        crate::host_component::HostContext::queued(self.tag, self.host_reports.clone())
            .on_surface(self.surface_id)
    }

    pub fn scroll_offset(&self) -> Point<f32> {
        self.scroll_parts
            .as_ref()
            .map_or_else(Point::default, |parts| parts.position.get())
    }

    pub(crate) fn maintain_visible(&self) -> Option<(usize, Option<f32>)> {
        self.scroll.as_ref()?;
        let min = self.extension_props.get("maintainMinIndex")?.as_i64()?;
        let threshold = self
            .extension_props
            .get("maintainAutoscrollThreshold")
            .and_then(serde_json::Value::as_f64)
            .map(|value| value as f32);
        Some((min.max(0) as usize, threshold))
    }

    /// The content and viewport sizes, of a scroll view only.
    pub(crate) fn scroll_sizes(&self) -> Option<((f32, f32), (f32, f32))> {
        let scroll = self.scroll.as_ref()?;
        Some((scroll.content_size, (self.frame.w, self.frame.h)))
    }

    pub(crate) fn max_scroll(&self) -> (f32, f32) {
        let (content, viewport) = self.scroll_sizes().unwrap_or_default();
        (
            (content.0 - viewport.0).max(0.0),
            (content.1 - viewport.1).max(0.0),
        )
    }

    pub(crate) fn is_end_pin_active(&self) -> bool {
        self.scroll.as_ref().is_some_and(|s| s.pin_to_end)
            && self.scroll_parts.as_ref().is_some_and(|parts| {
                parts.pin_to_end_active.get() && !parts.gesture.borrow().is_dragging()
            })
    }

    pub(crate) fn end_pin_target(&self) -> Option<Point<f32>> {
        if !self.is_end_pin_active() {
            return None;
        }
        let scroll = self.scroll.as_ref()?;
        let current = self.scroll_offset();
        let max = self.max_scroll();
        let target = if scroll.horizontal {
            point(max.0, current.y)
        } else {
            point(current.x, max.1)
        };
        if (target.x - current.x).abs() < 0.01 && (target.y - current.y).abs() < 0.01 {
            return None;
        }
        Some(target)
    }

    pub(crate) fn scroll_indicator_shown(&self, cx: &App) -> bool {
        self.scroll_parts
            .as_ref()
            .and_then(|parts| parts.indicator.as_ref())
            .is_some_and(|indicator| indicator.read(cx).shown(cx))
    }

    pub(crate) fn scroll_strategy_name(&self) -> Option<&'static str> {
        self.scroll.as_ref()?;
        Some(
            match crate::scroll_layers::scroll_strategy(
                self.subtree_renders_native_surface() || self.subtree_forms_effect_group(),
            ) {
                crate::scroll_layers::ScrollStrategy::GpuiLayer => "GpuiLayer",
                crate::scroll_layers::ScrollStrategy::ManualOffset => "ManualOffset",
            },
        )
    }

    pub(crate) fn extension_props(&self) -> &serde_json::Value {
        &self.extension_props
    }

    pub(crate) fn has_extension_props_json(&self, json: &str) -> bool {
        self.extension_props_hash == json_hash(json)
    }

    pub(crate) fn is_scroll_echo(&self, op: &MountOp) -> bool {
        let without_offset = |props: &serde_json::Value| {
            let mut props = props.clone();
            if let Some(props) = props.as_object_mut() {
                props.remove("offsetX");
                props.remove("offsetY");
            }
            props
        };
        self.scroll.is_some()
            && !op.has_paragraph
            && !op.layout_changed
            && op.layout_patch == 0
            && op.host_changed == 0
            && op.host_changed_more.iter().all(|word| *word == 0)
            && op.host_props_handle == 0
            && op.host_emitter_handle == 0
            && self.frame == op.frame
            && format!("{:?}", self.view) == format!("{:?}", ViewProps::from(&op.view))
            && without_offset(&self.extension_props)
                == without_offset(&crate::extensions::parse_extension_props(
                    &op.extension_props_json,
                ))
    }

    /// Returns the explicit `style.cursor` when set, otherwise `IBeam` for
    /// editable `TextInput` and selectable `Text` nodes that take pointer events.
    pub(crate) fn cursor_style(&self) -> Option<gpui::CursorStyle> {
        crate::style::cursor_style(self.view.cursor).or_else(|| {
            if self.inherited.ignores_pointer
                || matches!(
                    self.view.pointer_events,
                    crate::events::POINTER_EVENTS_NONE | crate::events::POINTER_EVENTS_BOX_NONE
                )
            {
                return None;
            }
            let is_editable_input = self.component == "TextInput" && self.input().editable;
            if is_editable_input || crate::builtins::text_select::is_selectable(self) {
                Some(gpui::CursorStyle::IBeam)
            } else {
                None
            }
        })
    }

    pub(crate) fn window_control_area(&self) -> Option<gpui::WindowControlArea> {
        if self.inherited.ignores_pointer
            || self.view.pointer_events == crate::events::POINTER_EVENTS_BOX_NONE
        {
            return None;
        }
        match self.window_control_role() {
            WindowControlRole::Claims(area) => Some(area),
            WindowControlRole::TakesPress => None,
            WindowControlRole::Passive => self.inherited.window_control_area,
        }
    }

    pub(crate) fn window_control_role(&self) -> WindowControlRole {
        if let Some(area) = self.own_window_control_area() {
            WindowControlRole::Claims(area)
        } else if self.takes_own_press() {
            WindowControlRole::TakesPress
        } else {
            WindowControlRole::Passive
        }
    }

    fn takes_own_press(&self) -> bool {
        if matches!(
            self.view.pointer_events,
            crate::events::POINTER_EVENTS_BOX_NONE | crate::events::POINTER_EVENTS_NONE
        ) {
            return false;
        }
        if self.focusable
            || self.view.accessibility_has_tap_listener
            || self.view.on_context_menu
            || self.scroll.as_ref().is_some_and(|s| s.enabled)
        {
            return true;
        }
        crate::extensions::component_renderer(&self.component).is_some_and(|renderer| {
            let spec = renderer.input(&self.component_node_shallow());
            spec.hover
                || spec.drag
                || spec.mouse_buttons != crate::extensions::input::ButtonSet::NONE
        })
    }

    fn own_window_control_area(&self) -> Option<gpui::WindowControlArea> {
        let claimed = crate::extensions::component_renderer(&self.component)
            .and_then(|renderer| renderer.window_control(&self.component_node_shallow()));
        match claimed {
            Some(crate::extensions::input::WindowControl::Minimize) => {
                Some(gpui::WindowControlArea::Min)
            }
            Some(crate::extensions::input::WindowControl::Maximize) => {
                Some(gpui::WindowControlArea::Max)
            }
            Some(crate::extensions::input::WindowControl::Close) => {
                Some(gpui::WindowControlArea::Close)
            }
            Some(crate::extensions::input::WindowControl::Drag) => {
                Some(gpui::WindowControlArea::Drag)
            }
            None if self.view.desktop_drag_region => Some(gpui::WindowControlArea::Drag),
            None => None,
        }
    }

    pub(crate) fn component_node_shallow(&self) -> crate::extensions::ComponentNode {
        crate::extensions::ComponentNode {
            component: self.component.to_string(),
            tag: self.tag,
            frame: self.frame,
            scale: (self.inherited.scale.0.abs(), self.inherited.scale.1.abs()),
            props: self.extension_props.clone(),
            parent: self.parent,
            children: Vec::new(),
        }
    }

    pub(crate) fn child_tags(&self) -> Vec<i32> {
        self.children.clone()
    }

    pub(crate) fn snapshot(&self) -> crate::extensions::NodeSnapshot {
        #[cfg(test)]
        SNAPSHOT_COUNT.with(|count| count.set(count.get() + 1));
        self.snapshot_inner()
    }

    fn snapshot_inner(&self) -> crate::extensions::NodeSnapshot {
        crate::extensions::NodeSnapshot {
            component: self.component.clone(),
            tag: self.tag,
            frame: self.frame,
            scale: (self.inherited.scale.0.abs(), self.inherited.scale.1.abs()),
            props: self.extension_props.clone(),
            parent: self.parent,
            children: self.children.clone(),
            mask_children: self.mask_children,
            surface_id: self.surface_id,
            transition: self.transition_state(),
        }
    }

    pub(crate) fn parts_mut(&mut self) -> &mut ScrollParts {
        self.scroll_parts
            .get_or_insert_with(|| Box::new(ScrollParts::at(Point::default())))
    }

    #[cfg(test)]
    pub(crate) fn dispatch_host_command_direct(
        &mut self,
        command: u32,
        args: &[crate::host_component::HostArg],
        window: Option<&mut Window>,
        cx: &mut gpui::App,
    ) {
        let host = self.host_context();
        if let Some(component) = self.host_component.as_mut() {
            let (host, _scope) = host.enter(&mut *cx);
            let (host, _window_scope) = match window {
                Some(window) => {
                    let (host, scope) = host.enter_window(window);
                    (host, Some(scope))
                }
                None => (host, None),
            };
            component.command(command, args, host);
        }
    }
}

#[cfg(debug_assertions)]
pub(crate) fn verify_inherited_enabled() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| std::env::var_os("RN_GPUI_VERIFY_INHERITED").is_some())
}

pub(crate) fn role_for_accessibility_role(role: &str, accessible: bool) -> Option<Role> {
    Some(match role {
        "none" | "presentation" => return None,
        "button" | "imagebutton" | "togglebutton" => Role::Button,
        "image" | "img" => Role::Image,
        "link" => Role::Link,
        "header" | "heading" => Role::Heading,
        "adjustable" => Role::Slider,
        "dropdownlist" | "combobox" => Role::ComboBox,
        "keyboardkey" => Role::Keyboard,
        "checkbox" => Role::CheckBox,
        "radio" => Role::RadioButton,
        "radiogroup" => Role::RadioGroup,
        "switch" => Role::Switch,
        "search" => Role::SearchInput,
        "text" => Role::Label,
        "summary" => Role::Note,
        "toolbar" => Role::Toolbar,
        "menu" | "iconmenu" => Role::Menu,
        "menubar" => Role::MenuBar,
        "menuitem" => Role::MenuItem,
        "progressbar" => Role::ProgressIndicator,
        "scrollbar" => Role::ScrollBar,
        "tab" => Role::Tab,
        "tabbar" => Role::TabPanel,
        "tablist" => Role::TabList,
        "timer" => Role::Timer,
        "alert" => Role::Alert,
        "dialog" => Role::Dialog,
        "alertdialog" => Role::AlertDialog,
        "application" => Role::Application,
        "article" => Role::Article,
        "banner" => Role::Banner,
        "complementary" => Role::Complementary,
        "contentinfo" => Role::ContentInfo,
        "definition" => Role::Definition,
        "directory" => Role::List,
        "feed" => Role::Feed,
        "figure" => Role::Figure,
        "form" => Role::Form,
        "log" => Role::Log,
        "main" => Role::Main,
        "marquee" => Role::Marquee,
        "math" => Role::Math,
        "meter" => Role::Meter,
        "navigation" => Role::Navigation,
        "option" => Role::ListBoxOption,
        "region" => Role::Region,
        "rowgroup" => Role::RowGroup,
        "rowheader" => Role::RowHeader,
        "columnheader" => Role::ColumnHeader,
        "searchbox" => Role::SearchInput,
        "separator" => Role::Splitter,
        "status" => Role::Status,
        "tabpanel" => Role::TabPanel,
        "term" => Role::Term,
        "tooltip" => Role::Tooltip,
        "tree" => Role::Tree,
        "treegrid" => Role::TreeGrid,
        "treeitem" => Role::TreeItem,
        "textbox" => Role::TextInput,
        "generic" | "group" => Role::Group,
        "list" => Role::List,
        "listitem" => Role::ListItem,
        "grid" => Role::Grid,
        "row" => Role::Row,
        "cell" => Role::Cell,
        "table" => Role::Table,
        "paragraph" => Role::Paragraph,
        "label" => Role::Label,
        "pager" | "scrollview" | "horizontalscrollview" => Role::ScrollView,
        "viewgroup" | "slidingdrawer" => Role::Group,
        "drawerlayout" => Role::Pane,
        "webview" => Role::WebView,
        "spinbutton" => Role::SpinButton,
        _ if !role.is_empty() || accessible => Role::Group,
        _ => return None,
    })
}

pub(crate) fn accessibility_action_for_name(name: &str) -> Option<gpui::AccessibleAction> {
    Some(match name {
        "activate" => gpui::AccessibleAction::Click,
        "increment" => gpui::AccessibleAction::Increment,
        "decrement" => gpui::AccessibleAction::Decrement,
        "longpress" => gpui::AccessibleAction::ShowContextMenu,
        "expand" => gpui::AccessibleAction::Expand,
        "collapse" => gpui::AccessibleAction::Collapse,
        _ => return None,
    })
}

pub(crate) fn dispatch_accessibility_event(
    tag: i32,
    event: &str,
    payload: &serde_json::Value,
    window: &mut Window,
    cx: &mut App,
) {
    let Some(store) = cx.try_global::<crate::store::StoreGlobal>() else {
        return;
    };
    let (host, frame_hook) = {
        let store = store.0.read(cx);
        (store.host.clone(), store.frame_hook.clone())
    };
    host.dispatch_event(tag, event, payload);
    frame_hook.arm(window);
}

pub(crate) fn focus_adjacent_semantic_sibling(
    tree: &Rc<RefCell<NodeTree>>,
    tag: i32,
    key: &str,
    window: &mut Window,
    _cx: &mut App,
) -> bool {
    let direction = match key {
        "left" | "up" => -1,
        "right" | "down" => 1,
        _ => return false,
    };
    let target = {
        let tree_ref = tree.borrow();
        let Some(view) = tree_ref.nodes.get(&tag) else {
            return false;
        };
        let Some(role @ (Role::RadioButton | Role::Tab)) = view.accessibility_role() else {
            return false;
        };
        let Some(parent_tag) = view.parent else {
            return false;
        };
        let Some(parent) = tree_ref.nodes.get(&parent_tag) else {
            return false;
        };
        let mut siblings = Vec::new();
        for &child_tag in &parent.children {
            if child_tag == tag {
                if let Some(focus) = view.focus_handle.clone() {
                    siblings.push((child_tag, focus));
                }
                continue;
            }
            if let Some(sibling) = tree_ref.nodes.get(&child_tag) {
                if sibling.accessibility_role() == Some(role)
                    && sibling.focusable
                    && sibling.view.accessibility_responds_to_interaction
                    && !sibling.view.accessibility_disabled
                    && !sibling.view.accessibility_hidden
                    && !sibling.view.display_none
                {
                    if let Some(focus) = sibling.focus_handle.clone() {
                        siblings.push((child_tag, focus));
                    }
                }
            }
        }
        let Some(current_index) = siblings.iter().position(|(t, _)| *t == tag) else {
            return false;
        };
        if siblings.len() < 2 {
            return false;
        }
        let next_index = if direction > 0 {
            (current_index + 1) % siblings.len()
        } else {
            (current_index + siblings.len() - 1) % siblings.len()
        };
        siblings[next_index].clone()
    };
    let (next_tag, focus_handle) = target;
    window.on_next_frame(move |window, cx| {
        crate::focus_modality::mark_keyboard_navigation(window, cx);
        focus_handle.focus(window, cx);
        dispatch_accessibility_event(next_tag, "click", &serde_json::json!({}), window, cx);
    });
    true
}

#[derive(Clone)]
pub(crate) struct ScrollLink {
    pub(crate) position: Rc<Cell<Point<f32>>>,
    pub(crate) scale: (f32, f32),
}

fn json_hash(json: &str) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    json.hash(&mut hasher);
    hasher.finish()
}

fn intern_component(name: &str) -> gpui::SharedString {
    thread_local! {
        static NAMES: std::cell::RefCell<std::collections::HashSet<gpui::SharedString>> =
            std::cell::RefCell::default();
    }
    NAMES.with_borrow_mut(|names| {
        if let Some(name) = names.get(name) {
            return name.clone();
        }
        let name = gpui::SharedString::from(name.to_string());
        names.insert(name.clone());
        name
    })
}

fn shared_extension_props(props: serde_json::Value) -> std::sync::Arc<serde_json::Value> {
    static NULL: std::sync::LazyLock<std::sync::Arc<serde_json::Value>> =
        std::sync::LazyLock::new(|| std::sync::Arc::new(serde_json::Value::Null));
    if props.is_null() {
        NULL.clone()
    } else {
        std::sync::Arc::new(props)
    }
}

thread_local! {
    static SHARED_POINTER_HANDLERS: std::cell::RefCell<Vec<(PointerHandlersKey, Rc<PointerHandlers>)>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

#[derive(Clone, Copy, PartialEq)]
struct PointerHandlersKey {
    role: WindowControlRole,
    inherited_area: Option<gpui::WindowControlArea>,
    pointer_events: u8,
    drags: bool,
    os_owns_press: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum WindowControlRole {
    Claims(gpui::WindowControlArea),
    TakesPress,
    Passive,
}

#[derive(Clone)]
pub(crate) struct Inherited {
    pub(crate) window_control_area: Option<gpui::WindowControlArea>,
    pub(crate) ignores_pointer: bool,
    pub(crate) window_top_inset: f32,
    pub(crate) hides_subtree_self: bool,
    pub(crate) parent_scale: (f32, f32),
    pub(crate) scale: (f32, f32),
    pub(crate) origin_unscrolled: (f32, f32),
    pub(crate) scrollers: Rc<[ScrollLink]>,
    pub(crate) accessible_ancestor: bool,
    pub(crate) hidden_by_accessible_ancestor: bool,
    pub(crate) hidden_by_hidden_ancestor: bool,
    pub(crate) hidden_by_modal_sibling: bool,
    pub(crate) hidden_by_hiding_ancestor: bool,
}

impl Default for Inherited {
    fn default() -> Self {
        Self {
            window_control_area: None,
            ignores_pointer: false,
            window_top_inset: 0.0,
            parent_scale: (1.0, 1.0),
            scale: (1.0, 1.0),
            origin_unscrolled: (0.0, 0.0),
            scrollers: Rc::from(Vec::new()),
            accessible_ancestor: false,
            hidden_by_accessible_ancestor: false,
            hidden_by_hidden_ancestor: false,
            hidden_by_modal_sibling: false,
            hidden_by_hiding_ancestor: false,
            hides_subtree_self: false,
        }
    }
}

impl Inherited {
    pub(crate) fn same(&self, other: &Inherited) -> bool {
        self.same_render_affecting(other)
            && self.origin_unscrolled == other.origin_unscrolled
            && self.scrollers.len() == other.scrollers.len()
            && self
                .scrollers
                .iter()
                .zip(other.scrollers.iter())
                .all(|(left, right)| {
                    Rc::ptr_eq(&left.position, &right.position) && left.scale == right.scale
                })
    }

    pub(crate) fn same_render_affecting(&self, other: &Inherited) -> bool {
        self.window_control_area == other.window_control_area
            && self.ignores_pointer == other.ignores_pointer
            && self.parent_scale == other.parent_scale
            && self.scale == other.scale
            && self.accessible_ancestor == other.accessible_ancestor
            && self.hidden_by_accessible_ancestor == other.hidden_by_accessible_ancestor
            && self.hidden_by_hidden_ancestor == other.hidden_by_hidden_ancestor
            && self.hidden_by_modal_sibling == other.hidden_by_modal_sibling
            && self.hidden_by_hiding_ancestor == other.hidden_by_hiding_ancestor
    }
}

#[derive(Clone)]
pub(crate) struct InheritInput {
    pub(crate) origin_frame: (f32, f32),
    pub(crate) transform: (f32, f32, f32, f32),
    pub(crate) scroll: Option<Rc<Cell<Point<f32>>>>,
    pub(crate) slot_shift: Option<Rc<Cell<Point<f32>>>>,
    pub(crate) accessible: bool,
    pub(crate) hides_descendants: bool,
    pub(crate) hides_subtree: bool,
    pub(crate) other_modal_child: bool,
    pub(crate) focusable_or_accessible: bool,
    pub(crate) window_control: WindowControlRole,
    pub(crate) ignores_pointer: bool,
}

pub(crate) fn inherit(
    parent: Option<(&Inherited, &InheritInput)>,
    own: &InheritInput,
) -> Inherited {
    let mut inherited = Inherited {
        parent_scale: parent.map_or((1.0, 1.0), |(parent, _)| parent.scale),
        ignores_pointer: own.ignores_pointer
            || parent.is_some_and(|(parent, _)| parent.ignores_pointer),
        ..Inherited::default()
    };
    match parent {
        Some((parent, input)) => {
            inherited.origin_unscrolled = (
                parent.origin_unscrolled.0
                    + inherited.parent_scale.0 * (own.origin_frame.0 + own.transform.2),
                parent.origin_unscrolled.1
                    + inherited.parent_scale.1 * (own.origin_frame.1 + own.transform.3),
            );
            inherited.scrollers = match &input.scroll {
                Some(position) => {
                    let mut links = parent.scrollers.to_vec();
                    links.push(ScrollLink {
                        position: position.clone(),
                        scale: inherited.parent_scale,
                    });
                    Rc::from(links)
                }
                None => parent.scrollers.clone(),
            };
            if let Some(shift) = &own.slot_shift {
                let mut links = inherited.scrollers.to_vec();
                links.push(ScrollLink {
                    position: shift.clone(),
                    scale: inherited.parent_scale,
                });
                inherited.scrollers = Rc::from(links);
            }
            inherited.accessible_ancestor = parent.accessible_ancestor || input.accessible;
            inherited.hidden_by_hidden_ancestor =
                parent.hidden_by_hidden_ancestor || input.hides_descendants;
            inherited.hidden_by_modal_sibling =
                parent.hidden_by_modal_sibling || input.other_modal_child;
            inherited.hidden_by_hiding_ancestor =
                parent.hidden_by_hiding_ancestor || input.hides_subtree;
            inherited.window_control_area = match input.window_control {
                WindowControlRole::Claims(area) => Some(area),
                WindowControlRole::TakesPress => None,
                WindowControlRole::Passive => parent.window_control_area,
            };
        }
        None => {
            inherited.origin_unscrolled = (
                own.origin_frame.0 + own.transform.2,
                own.origin_frame.1 + own.transform.3,
            );
        }
    }
    inherited.scale = (
        inherited.parent_scale.0 * own.transform.0,
        inherited.parent_scale.1 * own.transform.1,
    );
    inherited.hidden_by_accessible_ancestor =
        !own.focusable_or_accessible && inherited.accessible_ancestor;
    inherited
}

#[derive(Clone, Copy)]
pub(crate) struct OriginStep {
    pub(crate) frame: (f32, f32),
    pub(crate) transform: (f32, f32, f32, f32),
    pub(crate) scroll: (f32, f32),
    pub(crate) is_scroll: bool,
}

pub(crate) fn accumulate_origin(chain: &[OriginStep]) -> (f32, f32) {
    let (mut x, mut y, mut scale_x, mut scale_y) = (0.0f32, 0.0f32, 1.0f32, 1.0f32);
    let mut parent_scroll = (0.0f32, 0.0f32);
    for step in chain {
        let (local_scale_x, local_scale_y, translate_x, translate_y) = step.transform;
        x += scale_x * (step.frame.0 - parent_scroll.0 + translate_x);
        y += scale_y * (step.frame.1 - parent_scroll.1 + translate_y);
        scale_x *= local_scale_x;
        scale_y *= local_scale_y;
        parent_scroll = if step.is_scroll {
            step.scroll
        } else {
            (0.0, 0.0)
        };
    }
    (x, y)
}

thread_local! {
    #[cfg(test)]
    static SNAPSHOT_COUNT: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
pub(crate) fn reset_snapshot_count() {
    SNAPSHOT_COUNT.with(|count| count.set(0));
}

#[cfg(test)]
pub(crate) fn snapshot_count() -> usize {
    SNAPSHOT_COUNT.with(|count| count.get())
}

pub(crate) fn dispatch_key(
    tag: i32,
    event_type: &str,
    key: &gpui::Keystroke,
    repeat: bool,
    window: &Window,
    cx: &App,
) {
    let web = crate::desktop::keymap::web_key_event(key, window.modifiers());
    let modifiers = gpui::Modifiers {
        shift: web.shift,
        ..key.modifiers
    };
    report_key(
        tag,
        event_type,
        &KeyName {
            key: web.key,
            gpui_key: key.key.as_str(),
            code: web.code,
            key_code: web.key_code,
        },
        repeat,
        &modifiers,
        cx,
    );
}

pub(crate) fn dispatch_modifier(
    tag: i32,
    change: crate::modifier_keys::Change,
    modifiers: &gpui::Modifiers,
    cx: &App,
) {
    let key = change.key;
    report_key(
        tag,
        if change.pressed {
            "topKeyDown"
        } else {
            "topKeyUp"
        },
        &KeyName {
            key: key.key().to_owned(),
            gpui_key: key.gpui_key(),
            code: key.code().to_owned(),
            key_code: key.key_code(),
        },
        false,
        modifiers,
        cx,
    );
}

struct KeyName<'a> {
    key: String,
    gpui_key: &'a str,
    code: String,
    key_code: u32,
}

fn report_key(
    tag: i32,
    event_type: &str,
    name: &KeyName,
    repeat: bool,
    modifiers: &gpui::Modifiers,
    cx: &App,
) {
    let Some(store) = cx.try_global::<crate::store::StoreGlobal>() else {
        return;
    };
    let host = store.0.read(cx).host.clone();
    host.dispatch_event(
        tag,
        event_type,
        &serde_json::json!({
            "key": name.key,
            "gpuiKey": name.gpui_key,
            "code": name.code,
            "keyCode": name.key_code,
            "repeat": repeat,
            "shiftKey": modifiers.shift,
            "ctrlKey": modifiers.control,
            "altKey": modifiers.alt,
            "metaKey": modifiers.platform,
        }),
    );
}

pub(crate) static RENDER_COUNT: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);

/// Queues one delivery of the host reports made during this frame's renders.
pub(crate) fn schedule_frame_host_report_flush(
    reports: &crate::store::HostReportQueue,
    window: &mut Window,
    cx: &mut App,
) {
    if reports.is_empty() || reports.claim_flush() {
        return;
    }
    let reports = reports.clone();
    window.defer(cx, move |_window, cx| {
        reports.release_flush();
        match crate::store::store_from(cx) {
            Some(store) => crate::store::flush_host_reports(&store, cx),
            None => {
                let _ = reports.take();
            }
        }
    });
}

pub(crate) fn rounded_ring(
    width: f32,
    height: f32,
    offset: f32,
    ring: f32,
    argb: u32,
    radii: [f32; 4],
    scale: f32,
) -> gpui::Div {
    let reach = (offset + ring) * scale;
    let mut element = div()
        .absolute()
        .left(px(-reach))
        .top(px(-reach))
        .w(px((width + 2.0 * reach).max(0.0)))
        .h(px((height + 2.0 * reach).max(0.0)))
        .border(px(ring * scale))
        .border_color(style::color(argb));
    let corners = &mut element.style().corner_radii;
    let outer = |radius: f32| {
        if radius > 0.0 {
            px(((radius + offset).max(0.0) + ring) * scale).into()
        } else {
            px(0.0).into()
        }
    };
    corners.top_left = Some(outer(radii[0]));
    corners.top_right = Some(outer(radii[1]));
    corners.bottom_right = Some(outer(radii[2]));
    corners.bottom_left = Some(outer(radii[3]));
    element
}

pub(crate) fn rule_segments(
    x: f32,
    y: f32,
    length: f32,
    thickness: f32,
    horizontal: bool,
    argb: u32,
    style: u8,
) -> Vec<gpui::Div> {
    let mut rules = Vec::new();
    for (offset, painted) in rule_segment_spans(length, thickness, style) {
        let (left, top, width, height) = if horizontal {
            (x + offset, y, painted, thickness)
        } else {
            (x, y + offset, thickness, painted)
        };
        rules.push(
            div()
                .absolute()
                .left(px(left))
                .top(px(top))
                .w(px(width))
                .h(px(height))
                .bg(style::color(argb)),
        );
    }
    rules
}

fn rule_segment_spans(length: f32, thickness: f32, style: u8) -> Vec<(f32, f32)> {
    if !length.is_finite() || !thickness.is_finite() || length <= 0.0 || thickness <= 0.0 {
        return Vec::new();
    }
    let (segment, gap) = match style {
        1 => (thickness, thickness),
        2 => (thickness * 3.0, thickness * 2.0),
        _ => (length, 0.0),
    };
    let mut spans = Vec::new();
    let mut offset = 0.0;
    while offset < length {
        let painted = segment.min(length - offset);
        spans.push((offset, painted));
        offset += painted + gap;
    }
    spans
}

struct GradientCache {
    json: String,
    size: (u32, u32),
    image: Option<std::sync::Arc<gpui::RenderImage>>,
}

const GRADIENT_RASTER_LIMIT: u32 = 512;

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct IndicatorConfigKey {
    pub(crate) bar_spec: crate::scroll_indicator::ScrollbarSpec,
    pub(crate) bar_tag: Option<i32>,
    pub(crate) content_size: (f32, f32),
    pub(crate) viewport_size: (f32, f32),
    pub(crate) scale: (f32, f32),
    pub(crate) event: Option<String>,
    pub(crate) event_throttle_bits: u32,
    pub(crate) snap: Option<crate::scroll_snap::SnapSpec>,
}

pub(crate) enum PendingHostUpdate {
    Create {
        host_reports: crate::store::HostReportQueue,
        surface_id: i32,
    },
    Update {
        component: Box<dyn crate::host_component::HostObject>,
        native_surface: Option<Rc<crate::native_surface::NativeSurface>>,
        host_context: crate::host_component::HostContext,
        view_context: crate::host_component::HostContext,
    },
}

pub(crate) enum HostUpdateResult {
    Created {
        component: Option<Box<dyn crate::host_component::HostObject>>,
        container: bool,
        mask_children: bool,
    },
    Updated(Box<dyn crate::host_component::HostObject>),
}

/// What a scroll view keeps besides its spec.
pub(crate) struct ScrollParts {
    pub(crate) position: Rc<Cell<Point<f32>>>,
    pub(crate) indicator: Option<Entity<crate::scroll_indicator::ScrollIndicator>>,
    pub(crate) indicator_horizontal: bool,
    pub(crate) indicator_config_key: Option<IndicatorConfigKey>,
    pub(crate) programmatic: Rc<Cell<bool>>,
    pub(crate) scrollbar: crate::scroll_indicator::ScrollbarSpec,
    pub(crate) scrollbar_tag: Option<i32>,
    pub(crate) sync_generation: Rc<Cell<u64>>,
    pub(crate) sync_pending: Rc<Cell<bool>>,
    pub(crate) emit: Rc<ScrollEmit>,
    pub(crate) handle: gpui::ScrollHandle,
    pub(crate) handle_stale: bool,
    pub(crate) gesture: Rc<std::cell::RefCell<ScrollGesture>>,
    pub(crate) pin_to_end_active: Rc<Cell<bool>>,
}

impl ScrollParts {
    pub(crate) fn at(position: Point<f32>) -> Self {
        Self {
            position: Rc::new(Cell::new(position)),
            indicator: None,
            indicator_horizontal: false,
            indicator_config_key: None,
            programmatic: Rc::new(Cell::new(false)),
            scrollbar: crate::scroll_indicator::ScrollbarSpec::default(),
            scrollbar_tag: None,
            sync_generation: Rc::new(Cell::new(0)),
            sync_pending: Rc::new(Cell::new(false)),
            emit: Rc::default(),
            handle: gpui::ScrollHandle::new(),
            handle_stale: true,
            gesture: Rc::default(),
            pin_to_end_active: Rc::new(Cell::new(false)),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DragKind {
    Phased,
    Wheel,
    ScrollBar,
}

#[derive(Default)]
pub(crate) struct ScrollGesture {
    drag: Option<DragKind>,
    after_drag: bool,
    momentum: bool,
    wheel: bool,
    /// Advanced by whatever takes over the offset, which cancels the motion in
    /// progress.
    generation: u64,
    /// Advanced by the user's input and by the start of a flick, which make
    /// earlier waits for the scroll to end stale. A scroll by code does not
    /// advance it, so the end that is due still arrives.
    turn: u64,
    drag_start: Option<f32>,
    samples: Vec<(std::time::Instant, f32)>,
    axis_lock: AxisLock,
}

impl ScrollGesture {
    pub(crate) fn is_dragging(&self) -> bool {
        self.drag.is_some()
    }
}

/// Minimum accumulated travel in pixels before a diagonal or phased trackpad
/// gesture latches to a scroll axis.
const AXIS_LOCK_SLOP: f32 = 4.0;
/// Horizontal travel must exceed this multiple of vertical travel for a
/// diagonal gesture to latch horizontally.
const AXIS_DOMINANCE_RATIO: f32 = 1.5;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
enum GestureAxis {
    #[default]
    Undecided,
    Horizontal,
    Vertical,
}

#[derive(Default)]
struct AxisLock {
    axis: GestureAxis,
    acc_x: f32,
    acc_y: f32,
    saw_started: bool,
    ended: bool,
    last_at: Option<std::time::Instant>,
}

impl AxisLock {
    fn allows(
        &mut self,
        event: &gpui::ScrollEvent,
        horizontal: bool,
        at: std::time::Instant,
    ) -> bool {
        let delta = event.delta.pixel_delta(px(20.));
        let dx = f32::from(delta.x);
        let dy = f32::from(delta.y);

        // Shift + vertical wheel maps vertical delta to horizontal scroll.
        if horizontal && event.modifiers.shift && dx == 0.0 && dy != 0.0 {
            if !matches!(event.delta, gpui::ScrollDelta::Pixels(_)) {
                *self = Self::default();
            } else {
                if event.touch_phase == gpui::TouchPhase::Started {
                    *self = Self::default();
                }
                self.axis = GestureAxis::Horizontal;
                self.last_at = Some(at);
            }
            return true;
        }

        let target = if horizontal {
            GestureAxis::Horizontal
        } else {
            GestureAxis::Vertical
        };

        if !matches!(event.delta, gpui::ScrollDelta::Pixels(_)) {
            *self = Self::default();
            return classify_axis(dx, dy) == Some(target);
        }

        let idle_expired = self
            .last_at
            .is_some_and(|last| at.saturating_duration_since(last) >= SCROLL_IDLE);
        let restart = event.touch_phase == gpui::TouchPhase::Started
            || idle_expired
            || (self.ended
                && (event.touch_phase != gpui::TouchPhase::Moved
                    || self.axis == GestureAxis::Undecided));
        if restart {
            *self = Self::default();
        }
        self.last_at = Some(at);

        if event.touch_phase == gpui::TouchPhase::Started {
            self.saw_started = true;
        }

        if matches!(
            event.touch_phase,
            gpui::TouchPhase::Ended | gpui::TouchPhase::Cancelled
        ) {
            self.ended = true;
            return self.axis == target;
        }

        if self.axis == GestureAxis::Undecided {
            self.acc_x += dx;
            self.acc_y += dy;
            let travel = self.acc_x.hypot(self.acc_y);
            let single_axis = self.acc_x == 0.0 || self.acc_y == 0.0;
            if travel >= AXIS_LOCK_SLOP || (single_axis && !self.saw_started) {
                if let Some(axis) = classify_axis(self.acc_x, self.acc_y) {
                    self.axis = axis;
                }
            }
        }

        self.axis == target
    }
}

fn classify_axis(dx: f32, dy: f32) -> Option<GestureAxis> {
    if dx == 0.0 && dy == 0.0 {
        return None;
    }
    if dx == 0.0 {
        return Some(GestureAxis::Vertical);
    }
    if dy == 0.0 {
        return Some(GestureAxis::Horizontal);
    }
    if dx.abs() > AXIS_DOMINANCE_RATIO * dy.abs() {
        Some(GestureAxis::Horizontal)
    } else {
        Some(GestureAxis::Vertical)
    }
}

pub(crate) fn is_translucent(opacity: f32) -> bool {
    opacity > 0.0 && opacity < 1.0
}

#[derive(Default)]
pub(crate) struct ScrollEmit {
    last: Cell<Option<std::time::Instant>>,
    waiting: Cell<bool>,
    frame: Cell<u64>,
    sent_this_frame: Cell<bool>,
    held: Cell<bool>,
}

const FRAME: std::time::Duration = std::time::Duration::from_millis(17);
const NO_FRAME: std::time::Duration = std::time::Duration::from_millis(34);
const SCROLL_STATE_SYNC_DELAY: std::time::Duration = std::time::Duration::from_millis(100);
const SCROLL_REST_REPORT_DELAY: Duration = Duration::from_millis(150);
pub(crate) const SCROLL_IDLE: std::time::Duration = std::time::Duration::from_millis(120);
#[cfg(not(target_os = "macos"))]
const FLICK_IDLE: std::time::Duration = std::time::Duration::from_millis(40);

fn scroll_payload(
    offset: Point<f32>,
    content: (f32, f32),
    viewport: (f32, f32),
) -> serde_json::Value {
    serde_json::json!({
        "contentOffset": {"x": offset.x, "y": offset.y},
        "contentSize": {"width": content.0, "height": content.1},
        "layoutMeasurement": {"width": viewport.0, "height": viewport.1},
        "zoomScale": 1
    })
}

/// The scroll view `tag` whose offset is `position`. `None` once it has left
/// the tree, even if another view has the tag by now.
fn mounted_scroll_view<'a>(
    tree: &'a NodeTree,
    tag: i32,
    position: &Rc<Cell<Point<f32>>>,
) -> Option<&'a RNNode> {
    tree.nodes.get(&tag).map(Box::as_ref).filter(|node| {
        node.scroll_parts
            .as_ref()
            .is_some_and(|parts| Rc::ptr_eq(&parts.position, position))
    })
}

/// The sizes of a mounted scroll view. Input reads them when it is applied: a
/// commit can change them before the scroll view is painted again.
fn scroll_sizes(
    tree: &Rc<RefCell<NodeTree>>,
    tag: i32,
    position: &Rc<Cell<Point<f32>>>,
) -> Option<((f32, f32), (f32, f32))> {
    mounted_scroll_view(&tree.borrow(), tag, position)?.scroll_sizes()
}

fn report_rest(
    cx: &App,
    generation: Rc<Cell<u64>>,
    position: Rc<Cell<Point<f32>>>,
    send: impl FnOnce(Point<f32>) + 'static,
) {
    let expected = generation.get();
    let executor = cx.background_executor().clone();
    cx.foreground_executor()
        .spawn(async move {
            executor.timer(SCROLL_REST_REPORT_DELAY).await;
            if generation.get() == expected {
                send(position.get());
            }
        })
        .detach();
}

fn send_once_a_frame(emit: &Rc<ScrollEmit>, send: Rc<dyn Fn()>, window: &mut Window, cx: &mut App) {
    if emit.sent_this_frame.replace(true) {
        emit.held.set(true);
        return;
    }
    send();
    let frame = emit.frame.get() + 1;
    emit.frame.set(frame);
    let end = {
        let emit = emit.clone();
        Rc::new(move |window: &mut Window, cx: &mut App| {
            if emit.frame.get() != frame || !emit.sent_this_frame.replace(false) {
                return;
            }
            if emit.held.replace(false) {
                send_once_a_frame(&emit, send.clone(), window, cx);
            }
        })
    };
    let on_frame = end.clone();
    window.on_next_frame(move |window, cx| on_frame(window, cx));
    window
        .spawn(cx, async move |cx| {
            cx.background_executor().timer(NO_FRAME).await;
            let _ = cx.update(|window, cx| end(window, cx));
        })
        .detach();
}

/// Invalidates a focused descendant's boundary when an ancestor `ScrollView`
/// scrolls while a keyboard focus ring is visible, so a cached inner boundary
/// re-prepaints with the moved offset and live scroll clip mask.
fn notify_focused_ring_descendant_on_scroll(
    tree: &Rc<RefCell<NodeTree>>,
    scroll_tag: i32,
    cx: &mut App,
) {
    let target = {
        let tree_ref = tree.borrow();
        let Some(scroll_surface) = tree_ref.nodes.get(&scroll_tag).map(|n| n.surface_id) else {
            return;
        };
        let focused_tag = match tree_ref.focused_tag.get() {
            None => return,
            Some(tag) => match tree_ref.nodes.get(&tag) {
                Some(node) if node.surface_id == scroll_surface => {
                    if !node.focus_visible.get() {
                        return;
                    }
                    tag
                }
                _ => {
                    let Some(tag) = tree_ref
                        .nodes
                        .values()
                        .find(|n| n.surface_id == scroll_surface && n.focus_visible.get())
                        .map(|n| n.tag)
                    else {
                        return;
                    };
                    tag
                }
            },
        };
        let mut cursor = tree_ref.nodes.get(&focused_tag).and_then(|n| n.parent);
        let mut is_descendant = false;
        while let Some(ancestor) = cursor {
            if ancestor == scroll_tag {
                is_descendant = true;
                break;
            }
            cursor = tree_ref.nodes.get(&ancestor).and_then(|n| n.parent);
        }
        if !is_descendant {
            return;
        }
        tree_ref.notification_target(focused_tag)
    };
    if let Some(target) = target {
        target.notify(cx);
    }
}

fn follow_user_scroll(tree: &Rc<RefCell<NodeTree>>, tag: i32, offset: Point<f32>, cx: &mut App) {
    if tree.borrow().nodes.contains_key(&tag) {
        crate::live_scroll::publish(tag, offset.x, offset.y);
        notify_focused_ring_descendant_on_scroll(tree, tag, cx);
    }
    crate::events::retarget_hover_after_scroll(cx);
}

/// Unified direct-offset scroller: computes bounds from Yoga content/viewport
/// dimensions, chains unhandled wheel events at edges, and notifies only its
/// owning `RNBoundaryView`.
pub(crate) struct DirectScroller {
    tag: i32,
    position: Rc<Cell<Point<f32>>>,
    handle: gpui::ScrollHandle,
    sync_generation: Rc<Cell<u64>>,
    sync_pending: Rc<Cell<bool>>,
    emit: Rc<ScrollEmit>,
    event_throttle: std::time::Duration,
    scale: (f32, f32),
    event: Option<String>,
    horizontal: bool,
    snap: Option<crate::scroll_snap::SnapSpec>,
    gesture: Rc<std::cell::RefCell<ScrollGesture>>,
    pin_to_end_active: Rc<Cell<bool>>,
    #[cfg_attr(target_os = "macos", allow(dead_code))]
    deceleration: f32,
    redraws: Option<WeakEntity<RNBoundaryView>>,
    tree: Rc<RefCell<NodeTree>>,
}

impl DirectScroller {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        tag: i32,
        position: Rc<Cell<Point<f32>>>,
        handle: gpui::ScrollHandle,
        sync_generation: Rc<Cell<u64>>,
        sync_pending: Rc<Cell<bool>>,
        emit: Rc<ScrollEmit>,
        event_throttle: std::time::Duration,
        scale: (f32, f32),
        event: Option<String>,
        horizontal: bool,
        snap: Option<crate::scroll_snap::SnapSpec>,
        gesture: Rc<std::cell::RefCell<ScrollGesture>>,
        pin_to_end_active: Rc<Cell<bool>>,
        deceleration: f32,
        redraws: Option<WeakEntity<RNBoundaryView>>,
        tree: Rc<RefCell<NodeTree>>,
    ) -> Self {
        Self {
            tag,
            position,
            handle,
            sync_generation,
            sync_pending,
            emit,
            event_throttle,
            scale,
            event,
            horizontal,
            snap,
            gesture,
            pin_to_end_active,
            deceleration,
            redraws,
            tree,
        }
    }

    /// `None` once the scroll view has left the tree.
    fn max_scroll(&self) -> Option<(f32, f32)> {
        mounted_scroll_view(&self.tree.borrow(), self.tag, &self.position).map(RNNode::max_scroll)
    }

    fn payload(&self) -> Option<serde_json::Value> {
        let (content, viewport) = scroll_sizes(&self.tree, self.tag, &self.position)?;
        let mut payload = scroll_payload(self.position.get(), content, viewport);
        payload["velocity"] = serde_json::json!({"x": 0, "y": 0});
        Some(payload)
    }

    fn emit(&self, event: &str, window: &mut Window, cx: &App) {
        let Some(payload) = self.payload() else {
            return;
        };
        if let Some(store) = cx.try_global::<crate::store::StoreGlobal>() {
            let store = store.0.read(cx);
            store.host.dispatch_event(self.tag, event, &payload);
            store.frame_hook.arm(window);
        }
    }

    fn wheel_along(&self, event: &gpui::ScrollEvent) -> f32 {
        let delta = event.delta.pixel_delta(px(20.));
        if !self.horizontal {
            f32::from(delta.y)
        } else if f32::from(delta.x) == 0.0 && event.modifiers.shift {
            f32::from(delta.y)
        } else {
            f32::from(delta.x)
        }
    }

    fn main_offset(&self) -> f32 {
        let offset = self.position.get();
        if self.horizontal {
            offset.x
        } else {
            offset.y
        }
    }

    /// Handles a wheel/trackpad event directly against Yoga content/viewport
    /// extents. Only stops propagation when this scroll view actually moved or
    /// is actively tracking a drag gesture, allowing nested scroll views to
    /// chain at edges.
    pub(crate) fn handle_wheel_event(
        self: &Rc<Self>,
        event: &gpui::ScrollEvent,
        window: &mut Window,
        cx: &mut App,
    ) {
        if !crate::wheel::scroll_layer_contains(self.tag, event.position, window, cx) {
            return;
        }
        let now = cx.background_executor().now();
        let (closing_drag, axis_allowed) = {
            let mut gesture = self.gesture.borrow_mut();
            if !matches!(event.delta, gpui::ScrollDelta::Pixels(_)) {
                gesture.samples.clear();
            }
            let closing_drag = gesture.drag == Some(DragKind::Phased)
                && matches!(
                    event.touch_phase,
                    gpui::TouchPhase::Ended | gpui::TouchPhase::Cancelled
                );
            let axis_allowed = gesture.axis_lock.allows(event, self.horizontal, now);
            (closing_drag, axis_allowed)
        };
        if !axis_allowed {
            if closing_drag {
                self.on_wheel(event, false, window, cx);
            }
            return;
        }
        let along_px = self.wheel_along(event);
        let Some(max) = self.max_scroll() else {
            return;
        };
        let old = self.position.get();
        let next = if self.horizontal {
            point(
                (old.x - along_px / self.scale.0.max(f32::EPSILON)).clamp(0.0, max.0),
                old.y,
            )
        } else {
            point(
                old.x,
                (old.y - along_px / self.scale.1.max(f32::EPSILON)).clamp(0.0, max.1),
            )
        };
        let moved = (next.x - old.x).abs() >= 0.01 || (next.y - old.y).abs() >= 0.01;
        let is_gesture_active = {
            let g = self.gesture.borrow();
            g.drag == Some(DragKind::Phased) || g.after_drag || g.momentum
        };

        if moved {
            self.pin_to_end_active.set(false);
            self.position.set(next);
            self.handle.set_offset(point(
                px(-next.x * self.scale.0),
                px(-next.y * self.scale.1),
            ));
            self.on_wheel(event, true, window, cx);
            self.sample_flick(event, now, true);
            self.sync_direct(next, window, cx);
            cx.stop_propagation();
        } else {
            if event.touch_phase != gpui::TouchPhase::Moved || is_gesture_active {
                self.on_wheel(event, false, window, cx);
            }
            self.sample_flick(event, now, false);
            if self.gesture.borrow().drag == Some(DragKind::Phased) {
                cx.stop_propagation();
            }
        }
    }

    /// Applies an offset chosen by `ScrollIndicator` thumb drag or track page.
    /// Opens a scrollbar drag, which the indicator closes with `end_scrollbar_drag`.
    pub(crate) fn scroll_by_scrollbar(
        &self,
        offset: Point<Pixels>,
        window: &mut Window,
        cx: &mut App,
    ) {
        let Some(max) = self.max_scroll() else {
            return;
        };
        let next = point(
            (-f32::from(offset.x) / self.scale.0.max(f32::EPSILON)).clamp(0.0, max.0),
            (-f32::from(offset.y) / self.scale.1.max(f32::EPSILON)).clamp(0.0, max.1),
        );
        let old = self.position.get();
        if (next.x - old.x).abs() < 0.01 && (next.y - old.y).abs() < 0.01 {
            return;
        }
        self.pin_to_end_active.set(false);
        self.position.set(next);
        self.handle.set_offset(point(
            px(-next.x * self.scale.0),
            px(-next.y * self.scale.1),
        ));
        self.take_over_by_scroll_bar(window, cx);
        self.sync_direct(next, window, cx);
    }

    /// Stops the motion in progress, and the idle wait of a wheel that would
    /// end the drag while the thumb is held.
    fn take_over_by_scroll_bar(&self, window: &mut Window, cx: &App) {
        let (momentum, emit_begin) = {
            let mut gesture = self.gesture.borrow_mut();
            gesture.turn += 1;
            gesture.generation += 1;
            if gesture.drag == Some(DragKind::Phased) {
                return;
            }
            gesture.after_drag = false;
            gesture.wheel = false;
            let momentum = std::mem::take(&mut gesture.momentum);
            let prev = gesture.drag.replace(DragKind::ScrollBar);
            (momentum, prev.is_none())
        };
        if momentum {
            self.emit("topMomentumScrollEnd", window, cx);
        }
        if emit_begin {
            self.emit("topScrollBeginDrag", window, cx);
        }
    }

    fn begin_wheel_drag(&self, window: &mut Window, cx: &App) {
        let mut gesture = self.gesture.borrow_mut();
        if gesture.drag.is_none() {
            gesture.drag = Some(DragKind::Wheel);
            drop(gesture);
            self.emit("topScrollBeginDrag", window, cx);
        }
    }

    fn end_wheel_drag(&self, window: &mut Window, cx: &App) {
        let mut gesture = self.gesture.borrow_mut();
        if gesture.drag == Some(DragKind::Wheel) {
            gesture.drag = None;
            drop(gesture);
            self.emit("topScrollEndDrag", window, cx);
        }
    }

    pub(crate) fn end_scrollbar_drag(&self, window: &mut Window, cx: &App) {
        let mut gesture = self.gesture.borrow_mut();
        if gesture.drag == Some(DragKind::ScrollBar) {
            gesture.drag = None;
            gesture.wheel = false;
            gesture.samples.clear();
            gesture.turn += 1;
            gesture.generation += 1;
            drop(gesture);
            self.emit("topScrollEndDrag", window, cx);
        }
    }

    fn sample_flick(&self, event: &gpui::ScrollEvent, at: std::time::Instant, moved: bool) {
        let mut gesture = self.gesture.borrow_mut();
        if !gesture.wheel || event.touch_phase != gpui::TouchPhase::Moved {
            return;
        }
        if matches!(event.delta, gpui::ScrollDelta::Pixels(_)) && moved {
            crate::scroll_momentum::push_sample(&mut gesture.samples, at, self.wheel_along(event));
        } else {
            gesture.samples.clear();
        }
    }

    fn end_momentum(&self, gesture: &mut ScrollGesture, window: &mut Window, cx: &App) {
        if std::mem::take(&mut gesture.momentum) {
            self.emit("topMomentumScrollEnd", window, cx);
        }
    }

    fn on_wheel(
        self: &Rc<Self>,
        event: &gpui::ScrollEvent,
        moved: bool,
        window: &mut Window,
        cx: &mut App,
    ) {
        if event.touch_phase == gpui::TouchPhase::Started {
            let ended_previous = {
                let mut gesture = self.gesture.borrow_mut();
                if matches!(gesture.drag, Some(DragKind::Wheel | DragKind::ScrollBar)) {
                    gesture.drag = None;
                    true
                } else {
                    false
                }
            };
            if ended_previous {
                self.emit("topScrollEndDrag", window, cx);
            }
        }
        let (turn, generation, phaseless) = {
            let mut gesture = self.gesture.borrow_mut();
            gesture.turn += 1;
            gesture.generation += 1;
            // Input stops a flick. The system's momentum, which follows a drag,
            // arrives as input and goes on until the next gesture starts.
            if !gesture.after_drag || event.touch_phase == gpui::TouchPhase::Started {
                self.end_momentum(&mut gesture, window, cx);
            }
            match event.touch_phase {
                gpui::TouchPhase::Started => {
                    gesture.drag = Some(DragKind::Phased);
                    gesture.after_drag = false;
                    gesture.wheel = false;
                    gesture.drag_start = Some(self.main_offset());
                    self.emit("topScrollBeginDrag", window, cx);
                }
                gpui::TouchPhase::Moved => {
                    if gesture.drag == Some(DragKind::Phased) {
                    } else if gesture.after_drag {
                        if !gesture.momentum {
                            gesture.momentum = true;
                            self.emit("topMomentumScrollBegin", window, cx);
                        }
                    } else {
                        gesture.wheel = true;
                    }
                }
                _ => {
                    if gesture.drag == Some(DragKind::Phased) {
                        gesture.drag = None;
                        gesture.after_drag = true;
                        self.emit("topScrollEndDrag", window, cx);
                    }
                }
            }
            let phaseless = gesture.wheel && !gesture.axis_lock.saw_started;
            (gesture.turn, gesture.generation, phaseless)
        };
        if moved && phaseless {
            self.begin_wheel_drag(window, cx);
        }
        let handle = window.window_handle();
        #[cfg(not(target_os = "macos"))]
        {
            let scroller = self.clone();
            cx.spawn(async move |cx| {
                cx.background_executor().timer(FLICK_IDLE).await;
                let _ = cx.update_window(handle, |_, window, cx| {
                    scroller.carry_on(generation, window, cx)
                });
            })
            .detach();
        }
        let scroller = self.clone();
        cx.spawn(async move |cx| {
            cx.background_executor().timer(SCROLL_IDLE).await;
            let _ = cx.update_window(handle, |_, window, cx| {
                scroller.settle(turn, generation, window, cx)
            });
        })
        .detach();
    }

    #[cfg(not(target_os = "macos"))]
    fn carry_on(self: &Rc<Self>, generation: u64, window: &mut Window, cx: &mut App) {
        if self.max_scroll().is_none() {
            return;
        }
        let (speed, turn) = {
            let mut gesture = self.gesture.borrow_mut();
            if gesture.generation != generation
                || matches!(gesture.drag, Some(DragKind::Phased | DragKind::ScrollBar))
                || !gesture.wheel
            {
                return;
            }
            let samples = std::mem::take(&mut gesture.samples);
            let Some(speed) = crate::scroll_momentum::flick_speed(&samples) else {
                return;
            };
            gesture.turn += 1;
            gesture.momentum = true;
            (speed, gesture.turn)
        };
        self.end_wheel_drag(window, cx);
        self.emit("topMomentumScrollBegin", window, cx);
        let handle = window.window_handle();
        let scroller = self.clone();
        let mut stepped_at = cx.background_executor().now();
        cx.spawn(async move |cx| {
            const TICK: std::time::Duration = std::time::Duration::from_millis(16);
            let mut speed = speed;
            loop {
                cx.background_executor().timer(TICK).await;
                // A timer can wake late, so the flick decays by the time that
                // passed, not by the time asked for.
                let now = cx.background_executor().now();
                let elapsed = now.saturating_duration_since(stepped_at);
                stepped_at = now;
                let (distance, next) = crate::scroll_momentum::step(
                    speed,
                    scroller.deceleration,
                    elapsed.as_secs_f32() * 1000.0,
                );
                speed = next;
                let carried = cx
                    .update_window(handle, |_, window, cx| {
                        if scroller.gesture.borrow().generation != generation {
                            return false;
                        }
                        if let Some(next_offset) = scroller.shift_by(distance) {
                            scroller.sync_direct(next_offset, window, cx);
                            !crate::scroll_momentum::stopped(speed)
                        } else {
                            false
                        }
                    })
                    .unwrap_or(false);
                if !carried {
                    break;
                }
            }
            let _ = cx.update_window(handle, |_, window, cx| {
                scroller.settle(turn, generation, window, cx)
            });
        })
        .detach();
    }

    #[cfg(not(target_os = "macos"))]
    fn shift_by(&self, distance: f32) -> Option<Point<f32>> {
        let old = self.position.get();
        let max = self.max_scroll()?;
        let next = if self.horizontal {
            point(
                (old.x - distance / self.scale.0.max(f32::EPSILON)).clamp(0.0, max.0),
                old.y,
            )
        } else {
            point(
                old.x,
                (old.y - distance / self.scale.1.max(f32::EPSILON)).clamp(0.0, max.1),
            )
        };
        if (next.x - old.x).abs() < 0.01 && (next.y - old.y).abs() < 0.01 {
            return None;
        }
        self.position.set(next);
        self.handle.set_offset(point(
            px(-next.x * self.scale.0),
            px(-next.y * self.scale.1),
        ));
        Some(next)
    }

    /// Ends the scroll that `turn` waited out, and snaps it unless code has
    /// taken over the offset since `generation`.
    fn settle(self: &Rc<Self>, turn: u64, generation: u64, window: &mut Window, cx: &mut App) {
        let drag_start = {
            let mut gesture = self.gesture.borrow_mut();
            if gesture.turn != turn
                || matches!(gesture.drag, Some(DragKind::Phased | DragKind::ScrollBar))
            {
                return;
            }
            if gesture.momentum {
                self.end_momentum(&mut gesture, window, cx);
            }
            gesture.after_drag = false;
            gesture.wheel = false;
            gesture.axis_lock = AxisLock::default();
            gesture.drag_start.take()
        };
        self.end_wheel_drag(window, cx);
        if self.gesture.borrow().generation != generation {
            return;
        }
        let Some(snap) = self.snap.as_ref() else {
            return;
        };
        let Some((content, viewport)) = scroll_sizes(&self.tree, self.tag, &self.position) else {
            return;
        };
        let (content, viewport) = if self.horizontal {
            (content.0, viewport.0)
        } else {
            (content.1, viewport.1)
        };
        let from = self.main_offset();
        let target = snap.target(from, drag_start, viewport, content);
        if (target - from).abs() < 0.5 {
            return;
        }
        self.animate_to(from, target, window, cx);
    }

    fn animate_to(self: &Rc<Self>, from: f32, to: f32, window: &mut Window, cx: &mut App) {
        const STEPS: u32 = 10;
        let handle = window.window_handle();
        let scroller = self.clone();
        let generation = self.gesture.borrow().generation;
        cx.spawn(async move |cx| {
            for step in 1..=STEPS {
                cx.background_executor()
                    .timer(std::time::Duration::from_millis(15))
                    .await;
                if scroller.gesture.borrow().generation != generation {
                    return;
                }
                let t = step as f32 / STEPS as f32;
                let eased = 1.0 - (1.0 - t) * (1.0 - t);
                let value = from + (to - from) * eased;
                let mounted = cx.update_window(handle, |_, window, cx| {
                    let old = scroller.position.get();
                    let Some(max) = scroller.max_scroll() else {
                        return false;
                    };
                    let next = if scroller.horizontal {
                        point(value.clamp(0.0, max.0), old.y)
                    } else {
                        point(old.x, value.clamp(0.0, max.1))
                    };
                    if (next.x - old.x).abs() < 0.01 && (next.y - old.y).abs() < 0.01 {
                        return true;
                    }
                    scroller.position.set(next);
                    scroller.handle.set_offset(point(
                        px(-next.x * scroller.scale.0),
                        px(-next.y * scroller.scale.1),
                    ));
                    scroller.sync_direct(next, window, cx);
                    true
                });
                if !mounted.unwrap_or(false) {
                    return;
                }
            }
        })
        .detach();
    }

    fn sync_direct(&self, offset: Point<f32>, window: &mut Window, cx: &mut App) {
        if let Some(view) = &self.redraws {
            let _ = view.update(cx, |_, cx| cx.notify());
        }
        follow_user_scroll(&self.tree, self.tag, offset, cx);
        let Some(store) = cx.try_global::<crate::store::StoreGlobal>() else {
            return;
        };
        let (host, frame_hook) = {
            let store = store.0.read(cx);
            (store.host.clone(), store.frame_hook.clone())
        };
        if let Some(event) = &self.event {
            let send: Rc<dyn Fn()> = {
                let (position, host, event, tag) =
                    (self.position.clone(), host.clone(), event.clone(), self.tag);
                let tree = self.tree.clone();
                Rc::new(move || {
                    let Some((content, viewport)) = scroll_sizes(&tree, tag, &position) else {
                        return;
                    };
                    let payload = scroll_payload(position.get(), content, viewport);
                    host.dispatch_event(tag, &event, &payload);
                })
            };
            let since = self.emit.last.get().map(|at| at.elapsed());
            match since {
                _ if self.event_throttle.is_zero() => send(),
                _ if self.event_throttle <= FRAME => {
                    send_once_a_frame(&self.emit, send, window, cx)
                }
                Some(since) if since < self.event_throttle => {
                    if !self.emit.waiting.replace(true) {
                        let emit = self.emit.clone();
                        let wait = self.event_throttle - since;
                        let sent_before = self.emit.last.get();
                        cx.spawn(async move |cx| {
                            cx.background_executor().timer(wait).await;
                            emit.waiting.set(false);
                            if emit.last.get() != sent_before {
                                return;
                            }
                            emit.last.set(Some(std::time::Instant::now()));
                            send();
                        })
                        .detach();
                    }
                }
                _ => {
                    self.emit.last.set(Some(std::time::Instant::now()));
                    send();
                }
            }
        }
        crate::virtual_view::update(cx);
        frame_hook.arm(window);
        let generation = self.sync_generation.get() + 1;
        self.sync_generation.set(generation);
        self.sync_pending.set(true);
        if let Some(event) = self.event.clone() {
            let (host, tree, tag) = (host.clone(), self.tree.clone(), self.tag);
            let position = self.position.clone();
            report_rest(
                cx,
                self.sync_generation.clone(),
                self.position.clone(),
                move |offset| {
                    let Some((content, viewport)) = scroll_sizes(&tree, tag, &position) else {
                        return;
                    };
                    host.dispatch_event(tag, &event, &scroll_payload(offset, content, viewport))
                },
            );
        }
        let (tag, position, sync_generation, pending) = (
            self.tag,
            self.position.clone(),
            self.sync_generation.clone(),
            self.sync_pending.clone(),
        );
        cx.spawn(async move |cx| {
            cx.background_executor()
                .timer(SCROLL_STATE_SYNC_DELAY)
                .await;
            if sync_generation.get() == generation && pending.replace(false) {
                let offset = position.get();
                host.set_scroll_offset(tag, offset.x, offset.y);
            }
        })
        .detach();
    }
}

pub(crate) fn decode_data_image(data: &str) -> Option<gpui::Image> {
    use base64::Engine;
    let (metadata, payload) = data.split_once(',')?;
    if !metadata.ends_with(";base64") {
        return None;
    }
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(payload)
        .ok()?;
    let mime = metadata.strip_prefix("image/")?.trim_end_matches(";base64");
    let format = match mime {
        "png" => gpui::ImageFormat::Png,
        "jpeg" | "jpg" => gpui::ImageFormat::Jpeg,
        "webp" => gpui::ImageFormat::Webp,
        "gif" => gpui::ImageFormat::Gif,
        "svg+xml" | "svg" => gpui::ImageFormat::Svg,
        "bmp" => gpui::ImageFormat::Bmp,
        "tiff" | "tif" => gpui::ImageFormat::Tiff,
        "ico" => gpui::ImageFormat::Ico,
        _ => return None,
    };
    Some(gpui::Image::from_bytes(format, bytes))
}

pub(crate) fn scaled_font_size(font_size: f32, scale: f32) -> f32 {
    if scale == 1.0 {
        return font_size;
    }
    (font_size * scale * 4.0).round() / 4.0
}

trait DragRegionWindow {
    fn is_resizable(&self) -> bool;
    fn start_window_move(&self);
    fn titlebar_double_click(&self);
    fn zoom_window(&self);
}

impl DragRegionWindow for Window {
    fn is_resizable(&self) -> bool {
        Window::is_resizable(self)
    }

    fn start_window_move(&self) {
        Window::start_window_move(self);
    }

    fn titlebar_double_click(&self) {
        Window::titlebar_double_click(self);
    }

    fn zoom_window(&self) {
        Window::zoom_window(self);
    }
}

fn handle_drag_region_press(window: &impl DragRegionWindow, click_count: usize, is_linux: bool) {
    if click_count >= 2 {
        if is_linux {
            if window.is_resizable() {
                window.zoom_window();
            }
        } else {
            window.titlebar_double_click();
        }
    } else {
        window.start_window_move();
    }
}

#[cfg(test)]
mod accessibility_role_tests {
    use super::role_for_accessibility_role;
    use gpui::Role;

    #[test]
    fn maps_react_native_087_roles_to_accesskit_roles() {
        for (rn_role, expected) in [
            ("button", Role::Button),
            ("dropdownlist", Role::ComboBox),
            ("togglebutton", Role::Button),
            ("link", Role::Link),
            ("search", Role::SearchInput),
            ("image", Role::Image),
            ("keyboardkey", Role::Keyboard),
            ("text", Role::Label),
            ("adjustable", Role::Slider),
            ("imagebutton", Role::Button),
            ("header", Role::Heading),
            ("summary", Role::Note),
            ("alert", Role::Alert),
            ("checkbox", Role::CheckBox),
            ("combobox", Role::ComboBox),
            ("menu", Role::Menu),
            ("menubar", Role::MenuBar),
            ("menuitem", Role::MenuItem),
            ("progressbar", Role::ProgressIndicator),
            ("radio", Role::RadioButton),
            ("radiogroup", Role::RadioGroup),
            ("scrollbar", Role::ScrollBar),
            ("spinbutton", Role::SpinButton),
            ("switch", Role::Switch),
            ("tab", Role::Tab),
            ("tabbar", Role::TabPanel),
            ("tablist", Role::TabList),
            ("timer", Role::Timer),
            ("list", Role::List),
            ("toolbar", Role::Toolbar),
            ("grid", Role::Grid),
            ("pager", Role::ScrollView),
            ("scrollview", Role::ScrollView),
            ("horizontalscrollview", Role::ScrollView),
            ("viewgroup", Role::Group),
            ("webview", Role::WebView),
            ("drawerlayout", Role::Pane),
            ("slidingdrawer", Role::Group),
            ("iconmenu", Role::Menu),
            ("listitem", Role::ListItem),
            ("row", Role::Row),
            ("cell", Role::Cell),
            ("table", Role::Table),
            ("paragraph", Role::Paragraph),
            ("label", Role::Label),
        ] {
            assert_eq!(
                role_for_accessibility_role(rn_role, false),
                Some(expected),
                "{rn_role}"
            );
        }
    }

    #[test]
    fn presentation_and_unknown_roles_keep_their_accessibility_semantics() {
        assert_eq!(role_for_accessibility_role("none", true), None);
        assert_eq!(role_for_accessibility_role("presentation", true), None);
        assert_eq!(
            role_for_accessibility_role("unknown", false),
            Some(Role::Group)
        );
        assert_eq!(
            role_for_accessibility_role("unknown", true),
            Some(Role::Group)
        );
    }
}

#[cfg(test)]
mod transform_matrix_tests {
    use super::{accumulate_origin, OriginStep};

    #[test]
    fn nested_scaled_origins_apply_parent_scroll_and_translation() {
        let chain = [
            OriginStep {
                frame: (10.0, 20.0),
                transform: (2.0, 2.0, 3.0, 4.0),
                scroll: (5.0, 6.0),
                is_scroll: true,
            },
            OriginStep {
                frame: (30.0, 40.0),
                transform: (0.5, 0.5, 1.0, 2.0),
                scroll: (0.0, 0.0),
                is_scroll: false,
            },
        ];

        assert_eq!(accumulate_origin(&chain), (65.0, 96.0));
    }
}

#[cfg(test)]
mod inherited_tests {
    use super::{
        accumulate_origin, inherit, InheritInput, Inherited, OriginStep, WindowControlRole,
    };
    use gpui::point;
    use std::cell::Cell;
    use std::rc::Rc;

    fn node(origin_frame: (f32, f32), transform: (f32, f32, f32, f32)) -> InheritInput {
        InheritInput {
            origin_frame,
            transform,
            scroll: None,
            slot_shift: None,
            accessible: false,
            hides_descendants: false,
            hides_subtree: false,
            other_modal_child: false,
            focusable_or_accessible: false,
            window_control: WindowControlRole::Passive,
            ignores_pointer: false,
        }
    }

    fn with_role(role: WindowControlRole) -> InheritInput {
        InheritInput {
            window_control: role,
            ..plain()
        }
    }

    #[test]
    fn a_passive_node_falls_inside_the_drag_region_around_it() {
        let inherited = inherited(&[
            with_role(WindowControlRole::Claims(gpui::WindowControlArea::Drag)),
            plain(),
            plain(),
        ]);
        assert_eq!(
            inherited.window_control_area,
            Some(gpui::WindowControlArea::Drag)
        );
    }

    #[test]
    fn a_node_inside_a_button_belongs_to_the_button() {
        let inherited = inherited(&[
            with_role(WindowControlRole::Claims(gpui::WindowControlArea::Drag)),
            with_role(WindowControlRole::TakesPress),
            plain(),
        ]);
        assert_eq!(inherited.window_control_area, None);
    }

    #[test]
    fn a_caption_buttons_glyph_falls_inside_the_caption_button() {
        let inherited = inherited(&[
            with_role(WindowControlRole::Claims(gpui::WindowControlArea::Drag)),
            with_role(WindowControlRole::Claims(gpui::WindowControlArea::Close)),
            plain(),
        ]);
        assert_eq!(
            inherited.window_control_area,
            Some(gpui::WindowControlArea::Close)
        );
    }

    fn plain() -> InheritInput {
        node((0.0, 0.0), (1.0, 1.0, 0.0, 0.0))
    }

    fn scrolling(
        origin_frame: (f32, f32),
        transform: (f32, f32, f32, f32),
        offset: (f32, f32),
    ) -> InheritInput {
        InheritInput {
            scroll: Some(Rc::new(Cell::new(point(offset.0, offset.1)))),
            ..node(origin_frame, transform)
        }
    }

    fn inherited(chain: &[InheritInput]) -> Inherited {
        let mut parent: Option<(Inherited, InheritInput)> = None;
        let mut last = Inherited::default();
        for own in chain {
            last = inherit(
                parent.as_ref().map(|(inherited, input)| (inherited, input)),
                own,
            );
            parent = Some((last.clone(), own.clone()));
        }
        last
    }

    fn cached_origin(chain: &[InheritInput]) -> (f32, f32) {
        let inherited = inherited(chain);
        let (mut x, mut y) = inherited.origin_unscrolled;
        for link in inherited.scrollers.iter() {
            let offset = link.position.get();
            x -= link.scale.0 * offset.x;
            y -= link.scale.1 * offset.y;
        }
        (x, y)
    }

    fn walked_origin(chain: &[InheritInput]) -> (f32, f32) {
        let steps: Vec<OriginStep> = chain
            .iter()
            .map(|input| OriginStep {
                frame: input.origin_frame,
                transform: input.transform,
                scroll: input
                    .scroll
                    .as_ref()
                    .map(|position| (position.get().x, position.get().y))
                    .unwrap_or_default(),
                is_scroll: input.scroll.is_some(),
            })
            .collect();
        accumulate_origin(&steps)
    }

    fn assert_same_origin(chain: &[InheritInput]) {
        let cached = cached_origin(chain);
        let walked = walked_origin(chain);
        assert!(
            (cached.0 - walked.0).abs() < 0.01 && (cached.1 - walked.1).abs() < 0.01,
            "cached {cached:?} != walked {walked:?}"
        );
    }

    #[test]
    fn plain_nesting_accumulates_origins() {
        let chain = [
            node((10.0, 20.0), (1.0, 1.0, 0.0, 0.0)),
            node((5.0, 7.0), (1.0, 1.0, 0.0, 0.0)),
        ];
        assert_same_origin(&chain);
        assert_eq!(inherited(&chain).origin_unscrolled, (15.0, 27.0));
        assert_eq!(inherited(&chain).scale, (1.0, 1.0));
    }

    #[test]
    fn a_scaled_parent_scales_its_children() {
        let chain = [
            node((100.0, 0.0), (2.0, 2.0, 0.0, 0.0)),
            node((10.0, 20.0), (1.0, 1.0, 3.0, 4.0)),
        ];
        assert_same_origin(&chain);
        assert_eq!(inherited(&chain).origin_unscrolled, (126.0, 48.0));
        assert_eq!(inherited(&chain).scale, (2.0, 2.0));
    }

    #[test]
    fn a_scrollview_offset_moves_only_its_descendants() {
        let chain = [
            scrolling((0.0, 0.0), (1.0, 1.0, 0.0, 0.0), (0.0, 100.0)),
            node((10.0, 20.0), (1.0, 1.0, 0.0, 0.0)),
        ];
        assert_same_origin(&chain);
        assert_eq!(cached_origin(&chain), (10.0, -80.0));
        assert_eq!(inherited(&chain[..1]).origin_unscrolled, (0.0, 0.0));
    }

    #[test]
    fn a_scrollview_inside_a_scaled_parent_scrolls_at_that_scale() {
        let chain = [
            node((0.0, 0.0), (2.0, 2.0, 0.0, 0.0)),
            scrolling((0.0, 0.0), (1.0, 1.0, 0.0, 0.0), (0.0, 50.0)),
            node((0.0, 10.0), (1.0, 1.0, 0.0, 0.0)),
        ];
        assert_same_origin(&chain);
        let inherited = inherited(&chain);
        assert_eq!(inherited.scrollers.len(), 1);
        assert_eq!(inherited.scrollers[0].scale, (2.0, 2.0));
        assert_eq!(cached_origin(&chain), (0.0, -80.0));
    }

    #[test]
    fn nested_scrollviews_keep_both_offsets_outermost_first() {
        let chain = [
            scrolling((0.0, 0.0), (1.0, 1.0, 0.0, 0.0), (0.0, 10.0)),
            node((0.0, 0.0), (2.0, 2.0, 0.0, 0.0)),
            scrolling((0.0, 0.0), (1.0, 1.0, 0.0, 0.0), (0.0, 20.0)),
            node((0.0, 5.0), (1.0, 1.0, 0.0, 0.0)),
        ];
        assert_same_origin(&chain);
        let inherited = inherited(&chain);
        assert_eq!(inherited.scrollers.len(), 2);
        assert_eq!(inherited.scrollers[0].scale, (1.0, 1.0));
        assert_eq!(inherited.scrollers[1].scale, (2.0, 2.0));
        assert_eq!(cached_origin(&chain), (0.0, -40.0));
    }

    #[test]
    fn a_scroll_offset_never_changes_the_cached_value() {
        let position = Rc::new(Cell::new(point(0.0, 0.0)));
        let mut root = plain();
        root.scroll = Some(position.clone());
        let child = plain();
        let before = inherited(&[root.clone(), child.clone()]);
        assert_eq!(cached_origin(&[root.clone(), child.clone()]), (0.0, 0.0));
        position.set(point(0.0, 40.0));
        let after = inherited(&[root.clone(), child.clone()]);
        assert!(before.same(&after));
        assert_eq!(cached_origin(&[root, child]), (0.0, -40.0));
    }

    #[test]
    fn hidden_by_hidden_ancestor_follows_the_running_flag() {
        let mut root = plain();
        root.hides_descendants = true;
        let chain = [root.clone(), plain(), plain()];
        assert!(inherited(&chain).hidden_by_hidden_ancestor);
        assert!(!inherited(&[root]).hidden_by_hidden_ancestor);
        assert!(!inherited(&[plain(), plain()]).hidden_by_hidden_ancestor);
    }

    #[test]
    fn hidden_by_hiding_ancestor_follows_the_running_flag() {
        let mut root = plain();
        root.hides_subtree = true;
        assert!(inherited(&[root.clone(), plain()]).hidden_by_hiding_ancestor);
        assert!(!inherited(&[root]).hidden_by_hiding_ancestor);
        assert!(!inherited(&[plain(), plain()]).hidden_by_hiding_ancestor);
    }

    #[test]
    fn hidden_by_modal_sibling_is_set_by_the_parent_for_each_child() {
        let mut root = plain();
        root.other_modal_child = true;
        assert!(inherited(&[root.clone(), plain()]).hidden_by_modal_sibling);
        assert!(!inherited(&[root]).hidden_by_modal_sibling);
        assert!(!inherited(&[plain(), plain()]).hidden_by_modal_sibling);
    }

    #[test]
    fn hidden_by_accessible_ancestor_spares_focusable_and_accessible_nodes() {
        let mut root = plain();
        root.accessible = true;
        let child = plain();
        assert!(inherited(&[root.clone(), child.clone()]).hidden_by_accessible_ancestor);

        let mut focusable = plain();
        focusable.focusable_or_accessible = true;
        assert!(!inherited(&[root.clone(), focusable]).hidden_by_accessible_ancestor);

        let mut accessible = plain();
        accessible.accessible = true;
        accessible.focusable_or_accessible = true;
        assert!(!inherited(&[root, accessible]).hidden_by_accessible_ancestor);

        assert!(!inherited(&[child.clone(), child]).hidden_by_accessible_ancestor);
    }
}

#[cfg(test)]
mod host_component_node_tests {
    use super::*;
    use crate::host_component::{
        declare_host_component, register_component, EmitterHandle, HostArg, HostComponentOptions,
        HostComponentSpec, HostContext, HostObject, PropsHandle, TEST_HANDLE,
    };
    use rn_gpui_sys::ffi::{MountKind, ParagraphFlat};
    use std::cell::RefCell;

    thread_local! {
        static LOG: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) };
    }

    fn log() -> Vec<String> {
        LOG.with(|log| log.borrow().clone())
    }

    struct Fake;

    impl HostObject for Fake {
        fn update(&mut self, _props: PropsHandle, changed: &[u64], _cx: HostContext) {
            LOG.with(|log| log.borrow_mut().push(format!("update {changed:?}")));
        }

        fn render(&mut self, _window: &mut Window, _cx: HostContext) -> AnyElement {
            gpui::IntoElement::into_any_element(gpui::div())
        }

        fn render_overlay(&mut self, _window: &mut Window, _cx: HostContext) -> Option<AnyElement> {
            None
        }

        fn command(&mut self, index: u32, args: &[HostArg], _cx: HostContext) {
            LOG.with(|log| log.borrow_mut().push(format!("command {index} {args:?}")));
        }
    }

    struct FakeSpec;

    impl HostComponentSpec for FakeSpec {
        const NAME: &'static str = "NodeTestFake";

        fn create(
            _props: PropsHandle,
            _emitter: EmitterHandle,
            mut cx: HostContext,
        ) -> Box<dyn HostObject> {
            LOG.with(|log| log.borrow_mut().push("create".to_string()));
            cx.set_intrinsic_size(7.0, 9.0);
            Box::new(Fake)
        }
    }

    const REGISTERED: u32 = 960;
    const UNREGISTERED: u32 = 961;

    fn declare() {
        declare_host_component(
            REGISTERED,
            FakeSpec::NAME,
            HostComponentOptions {
                container: true,
                ..Default::default()
            },
        );
        register_component(FakeSpec);
        declare_host_component(
            UNREGISTERED,
            "NodeTestUnregistered",
            HostComponentOptions::default(),
        );
    }

    fn op(kind: MountKind, index: i32) -> MountOp {
        MountOp {
            kind,
            tag: 42,
            parent_tag: -1,
            index: 0,
            component: "NodeTestFake".into(),
            frame: RectF {
                x: 0.0,
                y: 0.0,
                w: 10.0,
                h: 10.0,
            },
            props_changed: true,
            view: rn_gpui_sys::ffi::ViewPropsFlat::default(),
            extension_props_json: String::new(),
            host_index: index,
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

    fn queue() -> crate::store::HostReportQueue {
        std::rc::Rc::new(crate::host_component::HostReports::default())
    }

    #[test]
    fn a_node_creates_its_component_from_the_index_on_its_op() {
        declare();
        LOG.with(|log| log.borrow_mut().clear());
        let mut create = op(MountKind::Create, REGISTERED as i32);
        create.host_props_handle = TEST_HANDLE;
        create.host_emitter_handle = TEST_HANDLE;
        let reports = queue();
        let node = RNNode::from_op(&create, 1, reports.clone(), None);
        assert!(node.host_component.is_some());
        assert!(
            node.host_container,
            "the declaration says it is a container"
        );
        assert_eq!(log(), vec!["create".to_string()]);
        assert_eq!(reports.take().len(), 1);
    }

    #[test]
    fn an_op_without_a_host_index_never_touches_the_registry() {
        declare();
        let node = RNNode::from_op(&op(MountKind::Create, -1), 1, queue(), None);
        assert!(node.host_component.is_none());
        assert!(!node.host_container);
    }

    #[test]
    fn a_declaration_nobody_registered_leaves_the_node_empty() {
        declare();
        let mut create = op(MountKind::Create, UNREGISTERED as i32);
        create.host_props_handle = TEST_HANDLE;
        create.host_emitter_handle = TEST_HANDLE;
        let node = RNNode::from_op(&create, 1, queue(), None);
        assert!(node.host_component.is_none());
    }

    #[test]
    fn an_update_reaches_the_component_only_when_c_plus_plus_sent_props() {
        declare();
        LOG.with(|log| log.borrow_mut().clear());
        let mut create = op(MountKind::Create, REGISTERED as i32);
        create.host_props_handle = TEST_HANDLE;
        create.host_emitter_handle = TEST_HANDLE;
        let mut node = RNNode::from_op(&create, 1, queue(), None);

        node.update_from_op(&op(MountKind::Update, REGISTERED as i32), None);
        assert_eq!(log(), vec!["create".to_string()]);

        let mut update = op(MountKind::Update, REGISTERED as i32);
        update.host_props_handle = TEST_HANDLE;
        update.host_changed = 0b101;
        update.host_changed_more = vec![0b1];
        node.update_from_op(&update, None);
        assert_eq!(
            log(),
            vec!["create".to_string(), "update [5, 1]".to_string()]
        );
    }

    struct AppProbe {
        counter: Option<gpui::Entity<u32>>,
    }

    impl HostObject for AppProbe {
        fn update(&mut self, _props: PropsHandle, _changed: &[u64], mut cx: HostContext) {
            LOG.with(|log| {
                log.borrow_mut()
                    .push(format!("update app {}", cx.app().is_some()))
            });
        }

        fn render(&mut self, _window: &mut Window, _cx: HostContext) -> AnyElement {
            gpui::IntoElement::into_any_element(gpui::div())
        }

        fn render_overlay(&mut self, _window: &mut Window, _cx: HostContext) -> Option<AnyElement> {
            None
        }

        fn command(&mut self, _index: u32, _args: &[HostArg], mut cx: HostContext) {
            if cx.app().is_none() {
                LOG.with(|log| log.borrow_mut().push("command without app".to_string()));
                return;
            }
            let counter = self.counter.clone().expect("created with an app");
            let with_window = cx.window().is_some();
            let Some(app) = cx.app() else {
                return;
            };
            LOG.with(|log| {
                log.borrow_mut()
                    .push(format!("command window {with_window}"))
            });
            counter.update(app, |value, _| *value += 1);
            let value = *counter.read(app);
            LOG.with(|log| log.borrow_mut().push(format!("counter {value}")));
        }
    }

    struct AppProbeSpec;

    impl HostComponentSpec for AppProbeSpec {
        const NAME: &'static str = "NodeTestAppProbe";

        fn create(
            _props: PropsHandle,
            _emitter: EmitterHandle,
            mut cx: HostContext,
        ) -> Box<dyn HostObject> {
            let counter = cx.app().map(|app| app.new(|_| 41u32));
            let window = cx.with_window(|_, _| ()).is_some();
            LOG.with(|log| {
                log.borrow_mut()
                    .push(format!("create app {} window {window}", counter.is_some()))
            });
            Box::new(AppProbe { counter })
        }
    }

    const APP_PROBE: u32 = 962;

    #[gpui::test]
    fn a_component_gets_the_app_to_create_an_entity_and_use_it_later(
        cx: &mut gpui::TestAppContext,
    ) {
        declare_host_component(
            APP_PROBE,
            AppProbeSpec::NAME,
            HostComponentOptions::default(),
        );
        register_component(AppProbeSpec);
        LOG.with(|log| log.borrow_mut().clear());
        let mut create = op(MountKind::Create, APP_PROBE as i32);
        create.host_props_handle = TEST_HANDLE;
        create.host_emitter_handle = TEST_HANDLE;
        let node = cx.update(|app| {
            let mut node = RNNode::from_op(&create, 1, queue(), Some(app));
            let mut update = op(MountKind::Update, APP_PROBE as i32);
            update.host_props_handle = TEST_HANDLE;
            update.host_changed = 1;
            node.update_from_op(&update, Some(app));
            node.dispatch_host_command_direct(0, &[], None, app);
            node.dispatch_host_command_direct(0, &[], None, app);
            node
        });
        assert_eq!(
            log(),
            vec![
                "create app true window false".to_string(),
                "update app true".to_string(),
                "command window false".to_string(),
                "counter 42".to_string(),
                "command window false".to_string(),
                "counter 43".to_string(),
            ]
        );
        drop(node);
    }

    #[gpui::test]
    fn a_component_reaches_the_window_of_its_surface_and_the_window_of_a_command(
        cx: &mut gpui::TestAppContext,
    ) {
        declare_host_component(
            APP_PROBE,
            AppProbeSpec::NAME,
            HostComponentOptions::default(),
        );
        register_component(AppProbeSpec);
        let window = cx.add_window(|_, _| gpui::Empty);
        crate::store::note_surface_window(1, Some(window.into()));
        LOG.with(|log| log.borrow_mut().clear());
        let mut create = op(MountKind::Create, APP_PROBE as i32);
        create.host_props_handle = TEST_HANDLE;
        create.host_emitter_handle = TEST_HANDLE;
        let mut node = cx.update(|app| RNNode::from_op(&create, 1, queue(), Some(app)));
        cx.update(|app| {
            window
                .update(app, |_, window, app| {
                    node.dispatch_host_command_direct(0, &[], Some(window), app);
                })
                .unwrap();
        });
        crate::store::note_surface_window(1, None);
        assert_eq!(
            log(),
            vec![
                "create app true window true".to_string(),
                "command window true".to_string(),
                "counter 42".to_string(),
            ]
        );
    }

    #[test]
    fn without_an_app_the_component_gets_none() {
        declare_host_component(
            APP_PROBE,
            AppProbeSpec::NAME,
            HostComponentOptions::default(),
        );
        register_component(AppProbeSpec);
        LOG.with(|log| log.borrow_mut().clear());
        let mut create = op(MountKind::Create, APP_PROBE as i32);
        create.host_props_handle = TEST_HANDLE;
        create.host_emitter_handle = TEST_HANDLE;
        let _node = RNNode::from_op(&create, 1, queue(), None);
        assert_eq!(log(), vec!["create app false window false".to_string()]);
    }
}

#[cfg(test)]
mod border_segment_tests {
    use super::rule_segment_spans;

    #[test]
    fn solid_rule_is_one_segment() {
        assert_eq!(rule_segment_spans(25.0, 3.0, 0), vec![(0.0, 25.0)]);
    }

    #[test]
    fn dotted_and_dashed_rules_clamp_the_last_segment() {
        assert_eq!(
            rule_segment_spans(10.0, 3.0, 1),
            vec![(0.0, 3.0), (6.0, 3.0)]
        );
        assert_eq!(
            rule_segment_spans(20.0, 3.0, 2),
            vec![(0.0, 9.0), (15.0, 5.0)]
        );
    }

    #[test]
    fn nonpositive_or_nonfinite_geometry_is_empty() {
        assert!(rule_segment_spans(0.0, 2.0, 2).is_empty());
        assert!(rule_segment_spans(2.0, 0.0, 2).is_empty());
        assert!(rule_segment_spans(f32::INFINITY, 2.0, 2).is_empty());
    }
}

#[cfg(test)]
mod scaled_font_size_tests {
    use super::scaled_font_size;

    #[test]
    fn unscaled_text_keeps_its_size() {
        assert_eq!(scaled_font_size(13.3, 1.0), 13.3);
    }

    #[test]
    fn a_scale_animation_draws_a_bounded_set_of_sizes() {
        let sizes: std::collections::BTreeSet<u32> = (0..10_000)
            .map(|step| 0.7 + 0.7 * step as f32 / 10_000.0)
            .map(|scale| (scaled_font_size(14.0, scale) * 4.0) as u32)
            .collect();
        assert!(sizes.len() <= 40, "{} sizes", sizes.len());
    }
}

#[cfg(test)]
mod drag_region_tests {
    use super::{handle_drag_region_press, DragRegionWindow, WindowControlRole};
    use crate::mount_harness::{apply_ops, op, store_with_root};
    use crate::store::ViewStore;
    use gpui::TestAppContext;
    use rn_gpui_sys::ffi::MountKind;
    use std::cell::RefCell;

    struct FakeDragWindow {
        resizable: bool,
        calls: RefCell<Vec<&'static str>>,
    }

    impl FakeDragWindow {
        fn new(resizable: bool) -> Self {
            Self {
                resizable,
                calls: RefCell::new(Vec::new()),
            }
        }

        fn calls(&self) -> Vec<&'static str> {
            self.calls.borrow().clone()
        }
    }

    impl DragRegionWindow for FakeDragWindow {
        fn is_resizable(&self) -> bool {
            self.resizable
        }

        fn start_window_move(&self) {
            self.calls.borrow_mut().push("move");
        }

        fn titlebar_double_click(&self) {
            self.calls.borrow_mut().push("titlebar_double_click");
        }

        fn zoom_window(&self) {
            self.calls.borrow_mut().push("zoom");
        }
    }

    #[test]
    fn drag_region_press_dispatches_per_platform_and_resizability() {
        let single_linux = FakeDragWindow::new(true);
        handle_drag_region_press(&single_linux, 1, true);
        assert_eq!(single_linux.calls(), vec!["move"]);

        let single_other = FakeDragWindow::new(true);
        handle_drag_region_press(&single_other, 1, false);
        assert_eq!(single_other.calls(), vec!["move"]);

        let double_macos = FakeDragWindow::new(true);
        handle_drag_region_press(&double_macos, 2, false);
        assert_eq!(double_macos.calls(), vec!["titlebar_double_click"]);

        let double_linux_resizable = FakeDragWindow::new(true);
        handle_drag_region_press(&double_linux_resizable, 2, true);
        assert_eq!(double_linux_resizable.calls(), vec!["zoom"]);

        let triple_linux_resizable = FakeDragWindow::new(true);
        handle_drag_region_press(&triple_linux_resizable, 3, true);
        assert_eq!(triple_linux_resizable.calls(), vec!["zoom"]);

        let double_linux_fixed = FakeDragWindow::new(false);
        handle_drag_region_press(&double_linux_fixed, 2, true);
        assert!(double_linux_fixed.calls().is_empty());
    }

    fn area_of(
        cx: &mut TestAppContext,
        store: &gpui::Entity<ViewStore>,
        tag: i32,
    ) -> (WindowControlRole, Option<gpui::WindowControlArea>) {
        cx.update(|app| {
            let tree = store.read(app).tree.borrow();
            let view = tree.nodes.get(&tag).expect("node exists");
            (view.window_control_role(), view.window_control_area())
        })
    }

    #[gpui::test]
    fn non_scrolling_scroll_view_inside_drag_region_inherits_drag_and_toggles(
        cx: &mut TestAppContext,
    ) {
        let store = store_with_root(cx);

        let mut drag_root = op(MountKind::Create, 1, -1, "View");
        drag_root.view.desktop_drag_region = true;

        let mut disabled_scroll = op(MountKind::Create, 2, -1, "ScrollView");
        disabled_scroll.extension_props_json = r#"{"enabled":false}"#.into();

        let passive_in_disabled = op(MountKind::Create, 3, -1, "View");

        let mut enabled_scroll = op(MountKind::Create, 4, -1, "ScrollView");
        enabled_scroll.extension_props_json = r#"{"enabled":true}"#.into();

        let passive_in_enabled = op(MountKind::Create, 5, -1, "View");

        let mut focusable_disabled_scroll = op(MountKind::Create, 6, -1, "ScrollView");
        focusable_disabled_scroll.view.focusable = true;
        focusable_disabled_scroll.extension_props_json = r#"{"enabled":false}"#.into();

        apply_ops(
            cx,
            &store,
            vec![
                drag_root,
                op(MountKind::Insert, 1, -1, "View"),
                disabled_scroll,
                op(MountKind::Insert, 2, 1, "ScrollView"),
                passive_in_disabled,
                op(MountKind::Insert, 3, 2, "View"),
                enabled_scroll,
                op(MountKind::Insert, 4, 1, "ScrollView"),
                passive_in_enabled,
                op(MountKind::Insert, 5, 4, "View"),
                focusable_disabled_scroll,
                op(MountKind::Insert, 6, 1, "ScrollView"),
            ],
        );

        assert_eq!(
            area_of(cx, &store, 2),
            (
                WindowControlRole::Passive,
                Some(gpui::WindowControlArea::Drag)
            ),
            "scrollEnabled={{false}} ScrollView must not steal drag presses"
        );
        assert_eq!(
            area_of(cx, &store, 3),
            (
                WindowControlRole::Passive,
                Some(gpui::WindowControlArea::Drag)
            ),
            "passive child inside disabled ScrollView inherits drag"
        );
        assert_eq!(
            area_of(cx, &store, 4),
            (WindowControlRole::TakesPress, None),
            "scrollEnabled={{true}} ScrollView keeps taking its own press"
        );
        assert_eq!(
            area_of(cx, &store, 5),
            (WindowControlRole::Passive, None),
            "passive child inside enabled ScrollView does not drag"
        );
        assert_eq!(
            area_of(cx, &store, 6),
            (WindowControlRole::TakesPress, None),
            "focusable disabled ScrollView still takes its own press"
        );

        let disabled_handler_count = cx.update(|app| {
            let mut tree = store.read(app).tree.borrow_mut();
            let view = tree.nodes.get_mut(&2).unwrap();
            let area = view.window_control_area();
            view.pointer_handlers(area, false).left_down.len()
        });

        let mut enable_scroll = op(MountKind::Update, 2, -1, "ScrollView");
        enable_scroll.extension_props_json = r#"{"enabled":true}"#.into();
        apply_ops(cx, &store, vec![enable_scroll]);

        assert_eq!(
            area_of(cx, &store, 2),
            (WindowControlRole::TakesPress, None)
        );
        assert_eq!(area_of(cx, &store, 3), (WindowControlRole::Passive, None));

        let enabled_handler_count = cx.update(|app| {
            let mut tree = store.read(app).tree.borrow_mut();
            let view = tree.nodes.get_mut(&2).unwrap();
            let area = view.window_control_area();
            view.pointer_handlers(area, false).left_down.len()
        });
        assert_eq!(
            disabled_handler_count,
            enabled_handler_count + 1,
            "drag left_down handler is registered only while disabled ScrollView inherits Drag"
        );

        let mut disable_scroll = op(MountKind::Update, 2, -1, "ScrollView");
        disable_scroll.extension_props_json = r#"{"enabled":false}"#.into();
        apply_ops(cx, &store, vec![disable_scroll]);

        assert_eq!(
            area_of(cx, &store, 2),
            (
                WindowControlRole::Passive,
                Some(gpui::WindowControlArea::Drag)
            )
        );
        assert_eq!(
            area_of(cx, &store, 3),
            (
                WindowControlRole::Passive,
                Some(gpui::WindowControlArea::Drag)
            )
        );
    }
}
