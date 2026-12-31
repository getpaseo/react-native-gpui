//! Per-window keyboard focus-navigation modality, Tab traversal suppression,
//! and default focus-ring color.
//!
//! GPUI flips `window.last_input_was_keyboard()` on every `KeyDown`, including
//! shortcuts (`Cmd+J`, `Cmd+K`, `Ctrl+Tab`), `Escape`, and typing. Tracking
//! explicit keyboard focus-navigation state here keeps `:focus-visible` and
//! default focus rings coherent: rings appear for keyboard focus traversal
//! (`Tab`, `Shift+Tab`, semantic sibling arrows, `DesktopWindow.focusNext()` /
//! `focusPrevious()`) and never flash on shortcuts, pointer clicks, or modal /
//! unmount focus restoration from non-ringed states.

use gpui::{
    App, FocusHandle, Global, KeyDownEvent, Subscription, WeakFocusHandle, Window, WindowId,
};
use std::collections::HashMap;

pub(crate) const DEFAULT_FOCUS_RING_COLOR: u32 = 0xff60a5fa;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct KeySuppression {
    pub tab: bool,
    pub shift_tab: bool,
    pub enter_activation: bool,
    pub space_activation: bool,
}

#[derive(Default)]
struct WindowFocusState {
    keyboard_navigation: bool,
    suppressions: HashMap<u64, KeySuppression>,
    focus_ring_color: Option<u32>,
    pending_override: Option<(WeakFocusHandle, bool)>,
}

#[derive(Default)]
struct FocusModalityState(HashMap<WindowId, WindowFocusState>);
impl Global for FocusModalityState {}

struct FocusModalityInterceptor {
    _subscription: Subscription,
}
impl Global for FocusModalityInterceptor {}

/// Installs the app-wide keystroke observer once per `App` so shortcut chords,
/// `Escape`, suppressed `Tab`, and non-navigation keys clear keyboard-navigation
/// mode before key bindings, menu accelerators, or JS key handlers run.
pub(crate) fn ensure_installed(cx: &mut App) {
    if cx.has_global::<FocusModalityInterceptor>() {
        return;
    }
    let subscription = cx.intercept_keystrokes(|event, window, cx| {
        let keystroke = &event.keystroke;
        if keystroke.is_modifier_key() {
            return;
        }
        let m = keystroke.modifiers;
        if m.control || m.platform || m.alt {
            clear_keyboard_navigation(window, cx);
            return;
        }
        let key = keystroke.key.as_str();
        if key == "tab" {
            if is_tab_navigation_suppressed(window, m.shift, cx) {
                clear_keyboard_navigation(window, cx);
            }
            return;
        }
        if matches!(key, "enter" | "space") && !m.shift && !focused_is_text_input(window, cx) {
            // Preserve existing keyboard-navigation mode when activating a
            // control via keyboard (e.g. Tab -> Enter opening a modal) without
            // entering keyboard-navigation mode if it was false.
            return;
        }
        clear_keyboard_navigation(window, cx);
    });
    cx.set_global(FocusModalityInterceptor {
        _subscription: subscription,
    });
}

fn focused_is_text_input(window: &Window, cx: &App) -> bool {
    let Some(focused) = window.focused(cx) else {
        return false;
    };
    let Some(store) = crate::store::store_from(cx) else {
        return false;
    };
    let tree = store.read(cx).tree.borrow();
    let is_text = |node: &crate::node_view::RNNode| {
        node.component == "TextInput"
            || node
                .interactive
                .as_ref()
                .is_some_and(|component| component.takes_text(cx))
    };
    if let Some(tag) = tree.focused_tag.get() {
        if let Some(node) = tree.nodes.get(&tag) {
            if node.focus_handle.as_ref() == Some(&focused) {
                return is_text(node);
            }
        }
    }
    tree.nodes
        .values()
        .find(|node| node.focus_handle.as_ref() == Some(&focused))
        .is_some_and(|node| is_text(node))
}

fn state_for<'a>(cx: &'a mut App, window_id: WindowId) -> &'a mut WindowFocusState {
    cx.default_global::<FocusModalityState>()
        .0
        .entry(window_id)
        .or_default()
}

pub(crate) fn mark_keyboard_navigation(window: &Window, cx: &mut App) {
    let state = state_for(cx, window.window_handle().window_id());
    state.keyboard_navigation = true;
    state.pending_override = None;
}

pub(crate) fn clear_keyboard_navigation(window: &Window, cx: &mut App) {
    if !cx.has_global::<FocusModalityState>() {
        return;
    }
    let window_id = window.window_handle().window_id();
    if let Some(state) = cx.global_mut::<FocusModalityState>().0.get_mut(&window_id) {
        state.keyboard_navigation = false;
    }
}

#[cfg(test)]
pub(crate) fn is_keyboard_navigation(window: &Window, cx: &App) -> bool {
    let window_id = window.window_handle().window_id();
    cx.try_global::<FocusModalityState>()
        .and_then(|map| map.0.get(&window_id))
        .is_some_and(|state| state.keyboard_navigation)
}

/// Focuses `handle` so its `on_focus` listener latches `focus_visible` exactly
/// instead of reading the window's live keyboard-navigation modality.
pub(crate) fn focus_with_visibility(
    window: &mut Window,
    handle: &FocusHandle,
    focus_visible: bool,
    cx: &mut App,
) {
    if handle.is_focused(window) {
        return;
    }
    let state = state_for(cx, window.window_handle().window_id());
    state.pending_override = Some((handle.downgrade(), focus_visible));
    handle.focus(window, cx);
}

/// Resolves `focus_visible` when `on_focus` fires for `handle` in `window`.
pub(crate) fn resolve_on_focus(
    window: &Window,
    handle: Option<&FocusHandle>,
    cx: &mut App,
) -> bool {
    if !cx.has_global::<FocusModalityState>() {
        return false;
    }
    let window_id = window.window_handle().window_id();
    let Some(state) = cx.global_mut::<FocusModalityState>().0.get_mut(&window_id) else {
        return false;
    };
    if let Some((expected, visible)) = state.pending_override.take() {
        if let (Some(expected), Some(actual)) = (expected.upgrade(), handle) {
            if expected == *actual {
                if visible {
                    state.keyboard_navigation = true;
                }
                return visible;
            }
        }
    }
    state.keyboard_navigation
}

pub(crate) fn add_key_suppression(
    window_id: WindowId,
    token: u64,
    suppression: KeySuppression,
    cx: &mut App,
) {
    let state = state_for(cx, window_id);
    state.suppressions.insert(token, suppression);
}

pub(crate) fn remove_key_suppression(window_id: WindowId, token: u64, cx: &mut App) {
    if !cx.has_global::<FocusModalityState>() {
        return;
    }
    if let Some(state) = cx.global_mut::<FocusModalityState>().0.get_mut(&window_id) {
        state.suppressions.remove(&token);
    }
}

pub(crate) fn is_key_activation_suppressed(window: &Window, key: &str, cx: &App) -> bool {
    let window_id = window.window_handle().window_id();
    cx.try_global::<FocusModalityState>()
        .and_then(|map| map.0.get(&window_id))
        .is_some_and(|state| {
            state.suppressions.values().any(|s| match key {
                "enter" => s.enter_activation,
                "space" => s.space_activation,
                _ => false,
            })
        })
}

pub(crate) fn is_tab_navigation_suppressed(window: &Window, shift: bool, cx: &App) -> bool {
    let window_id = window.window_handle().window_id();
    cx.try_global::<FocusModalityState>()
        .and_then(|map| map.0.get(&window_id))
        .is_some_and(|state| {
            state
                .suppressions
                .values()
                .any(|s| if shift { s.shift_tab } else { s.tab })
        })
}

/// Advances focus on unmodified, unsuppressed `Tab` / `Shift+Tab`. Returns
/// `true` when focus traversal was performed and the caller should stop
/// propagation.
pub(crate) fn handle_tab_navigation(
    event: &KeyDownEvent,
    window: &mut Window,
    cx: &mut App,
) -> bool {
    let m = event.keystroke.modifiers;
    if event.keystroke.key != "tab" || m.control || m.platform || m.alt {
        return false;
    }
    if is_tab_navigation_suppressed(window, m.shift, cx) {
        clear_keyboard_navigation(window, cx);
        return false;
    }
    mark_keyboard_navigation(window, cx);
    if m.shift {
        window.focus_prev(cx);
    } else {
        window.focus_next(cx);
    }
    true
}

pub(crate) fn set_focus_ring_color(window_id: WindowId, color: Option<u32>, cx: &mut App) {
    let state = state_for(cx, window_id);
    state.focus_ring_color = color;
}

pub(crate) fn focus_ring_color(window: &Window, cx: &App) -> u32 {
    let window_id = window.window_handle().window_id();
    cx.try_global::<FocusModalityState>()
        .and_then(|map| map.0.get(&window_id))
        .and_then(|state| state.focus_ring_color)
        .unwrap_or(DEFAULT_FOCUS_RING_COLOR)
}

pub(crate) fn forget_window(window_id: WindowId, cx: &mut App) {
    if cx.has_global::<FocusModalityState>() {
        cx.global_mut::<FocusModalityState>().0.remove(&window_id);
    }
}
