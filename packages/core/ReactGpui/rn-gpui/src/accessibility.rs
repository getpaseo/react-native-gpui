use crate::{
    focus_restore::SavedFocusSnapshot,
    node_tree::{notify_tags, NodeTree},
    store::StoreGlobal,
};
use gpui::{App, FocusHandle, Global, Window, WindowId};
use std::collections::{HashMap, HashSet};
use std::sync::OnceLock;

pub(crate) fn debug_a11y_tree_enabled() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| std::env::var_os("RN_GPUI_DEBUG_A11Y_TREE").is_some())
}

struct PendingJsRestore {
    snapshot: SavedFocusSnapshot,
    reply: futures::channel::oneshot::Sender<bool>,
}

struct ModalEntry {
    tag: i32,
    claim_id: Option<u64>,
    restore: Option<SavedFocusSnapshot>,
    pending_js_restore: Option<PendingJsRestore>,
    descendants: HashSet<i32>,
}

#[derive(Default)]
struct WindowModalFocusState {
    stack: Vec<ModalEntry>,
    visible: HashSet<i32>,
    pending_focus: bool,
}

impl WindowModalFocusState {
    fn active(&self) -> Option<i32> {
        self.stack.last().map(|entry| entry.tag)
    }
}

#[derive(Default)]
struct ModalFocusState(HashMap<WindowId, WindowModalFocusState>);
impl Global for ModalFocusState {}

pub(crate) fn hidden_by_active_modal(window_id: WindowId, tag: i32, cx: &App) -> bool {
    cx.try_global::<ModalFocusState>()
        .and_then(|map| map.0.get(&window_id))
        .is_some_and(|state| state.active().is_some() && !state.visible.contains(&tag))
}

pub(crate) fn active_modal_tag(window_id: WindowId, cx: &App) -> Option<i32> {
    cx.try_global::<ModalFocusState>()
        .and_then(|map| map.0.get(&window_id))
        .and_then(WindowModalFocusState::active)
}

pub(crate) fn forget_window(window_id: WindowId, cx: &mut App) {
    if cx.has_global::<ModalFocusState>() {
        cx.global_mut::<ModalFocusState>().0.remove(&window_id);
    }
}

pub(crate) fn has_pending_js_restore(window_id: WindowId, cx: &App) -> bool {
    cx.try_global::<ModalFocusState>()
        .and_then(|map| map.0.get(&window_id))
        .is_some_and(|state| {
            state
                .stack
                .iter()
                .any(|entry| entry.pending_js_restore.is_some())
        })
}

/// If `claim_id` belongs to an active modal in `window_id` that is closing in
/// the same React commit (e.g. `useLayoutEffect` cleanup ran before Fabric's
/// `completeRoot` delivered the unmount batch), parks the restore request on
/// that modal entry so it resolves as soon as the modal closes. A short safety
/// timer guarantees the caller never hangs if the modal stays open.
pub(crate) fn defer_claimed_modal_restore(
    window_id: WindowId,
    claim_id: u64,
    snapshot: SavedFocusSnapshot,
    reply: futures::channel::oneshot::Sender<bool>,
    cx: &mut App,
) -> Result<(), futures::channel::oneshot::Sender<bool>> {
    let attached = cx.try_global::<ModalFocusState>().is_some()
        && cx
            .global_mut::<ModalFocusState>()
            .0
            .get_mut(&window_id)
            .is_some_and(|state| {
                state
                    .stack
                    .iter_mut()
                    .rev()
                    .find(|entry| entry.claim_id == Some(claim_id))
                    .is_some()
            });
    if !attached {
        return Err(reply);
    }
    if let Some(entry) = cx
        .global_mut::<ModalFocusState>()
        .0
        .get_mut(&window_id)
        .and_then(|state| {
            state
                .stack
                .iter_mut()
                .rev()
                .find(|entry| entry.claim_id == Some(claim_id))
        })
    {
        if let Some(prev) = entry
            .pending_js_restore
            .replace(PendingJsRestore { snapshot, reply })
        {
            let _ = prev.reply.send(false);
        }
    }
    cx.spawn(async move |cx| {
        cx.background_executor()
            .timer(std::time::Duration::from_millis(250))
            .await;
        let _ = cx.update(|cx| {
            if let Some(state) = cx
                .try_global::<ModalFocusState>()
                .is_some()
                .then(|| cx.global_mut::<ModalFocusState>().0.get_mut(&window_id))
                .flatten()
            {
                if let Some(entry) = state
                    .stack
                    .iter_mut()
                    .rev()
                    .find(|entry| entry.claim_id == Some(claim_id))
                {
                    if let Some(pending) = entry.pending_js_restore.take() {
                        let _ = pending.reply.send(false);
                    }
                }
            }
        });
    })
    .detach();
    Ok(())
}

fn collect_modal(
    tree: &NodeTree,
    tag: i32,
    tags: &mut HashSet<i32>,
    tab_targets: &mut Vec<FocusHandle>,
    programmatic_targets: &mut Vec<FocusHandle>,
    has_pending_focus: &mut bool,
    has_uninitialized_target: &mut bool,
) {
    let Some(node) = tree.nodes.get(&tag) else {
        return;
    };
    if node.view.display_none
        || node.view.accessibility_hidden
        || node.view.accessibility_important == 3
    {
        return;
    }
    tags.insert(node.tag);
    if node.focusable && !node.view.accessibility_disabled {
        if node.pending_text_input_focus == Some(true) {
            *has_pending_focus = true;
        }
        if node.view.accessibility_responds_to_interaction {
            if let Some(handle) = node.accessibility_focus_handle() {
                if node.allows_tab_stop() {
                    tab_targets.push(handle);
                } else {
                    programmatic_targets.push(handle);
                }
            } else {
                *has_uninitialized_target = true;
            }
        }
    }
    for &child in &node.children {
        collect_modal(
            tree,
            child,
            tags,
            tab_targets,
            programmatic_targets,
            has_pending_focus,
            has_uninitialized_target,
        );
    }
}

/// Called after the mount/render transaction, while no RN entity is leased.
pub(crate) fn sync_modal_focus(window: &mut Window, cx: &mut App) {
    let _ = sync_modal_focus_if_needed(window, cx);
}

/// Runs `sync_modal_focus` and returns `true` when modal visibility or focus
/// changed so forced-draw test harnesses (which do not run compositor
/// `on_next_frame` callbacks) can flush one follow-up frame.
pub(crate) fn sync_modal_focus_if_needed(window: &mut Window, cx: &mut App) -> bool {
    let Some(store) = cx.try_global::<StoreGlobal>().map(|store| store.0.clone()) else {
        return false;
    };
    let window_id = window.window_handle().window_id();
    let tree_rc = store.read(cx).tree.clone();
    let (
        visible_modals,
        active,
        descendants,
        visible,
        tab_targets,
        programmatic_targets,
        fallback,
        focused,
        focused_is_visible,
        has_pending_focus,
        has_uninitialized_target,
    ) = {
        let store_ref = store.read(cx);
        #[cfg(feature = "visual-capture")]
        if debug_a11y_tree_enabled() {
            log::info!(
                "[accessibility] sync modal tags={:?}",
                store_ref.accessibility_modal_tags
            );
        }
        let has_window_state = cx
            .try_global::<ModalFocusState>()
            .and_then(|map| map.0.get(&window_id))
            .is_some_and(|state| state.active().is_some());
        if store_ref.accessibility_modal_tags.is_empty() && !has_window_state {
            return false;
        }
        let tree = tree_rc.borrow();
        let node_in_window = |node: &crate::node_view::RNNode| {
            store_ref
                .window_for(node.surface_id)
                .unwrap_or(store_ref.window)
                .window_id()
                == window_id
        };
        let visible_modals: Vec<i32> = store_ref
            .accessibility_modal_tags
            .iter()
            .filter_map(|tag| {
                tree.nodes
                    .get(tag)
                    .filter(|node| node_in_window(node) && tree.is_node_visible_in_tree(*tag))
                    .map(|_| *tag)
            })
            .collect();
        let active = visible_modals.last().copied();
        let mut descendants = HashSet::new();
        let mut tab_targets = Vec::new();
        let mut programmatic_targets = Vec::new();
        let mut visible = HashSet::new();
        let mut fallback = None;
        let mut has_pending_focus = false;
        let mut has_uninitialized_target = false;
        if let Some(modal_tag) = active {
            collect_modal(
                &tree,
                modal_tag,
                &mut descendants,
                &mut tab_targets,
                &mut programmatic_targets,
                &mut has_pending_focus,
                &mut has_uninitialized_target,
            );
            visible.clone_from(&descendants);
            if let Some(modal) = tree.nodes.get(&modal_tag) {
                fallback = modal.accessibility_focus_handle();
                if fallback.is_none() {
                    has_uninitialized_target = true;
                }
                let mut parent = modal.parent;
                while let Some(p) = parent {
                    let Some(node) = tree.nodes.get(&p) else {
                        break;
                    };
                    visible.insert(node.tag);
                    parent = node.parent;
                }
            }
        }
        let focused = tree.nodes.iter().find_map(|(&tag, node)| {
            if !node_in_window(node) {
                return None;
            }
            node.accessibility_focus_handle()
                .filter(|handle| handle.is_focused(window))
                .map(|_| {
                    let snapshot = node.takes_focus().then_some(SavedFocusSnapshot {
                        tag,
                        instance_id: node.focus_instance_id,
                        focus_visible: node.focus_visible.get(),
                    });
                    (tag, snapshot)
                })
        });
        let focused_is_visible = focused
            .as_ref()
            .is_some_and(|(tag, _)| tree.is_node_visible_in_tree(*tag));
        (
            visible_modals,
            active,
            descendants,
            visible,
            tab_targets,
            programmatic_targets,
            fallback,
            focused,
            focused_is_visible,
            has_pending_focus,
            has_uninitialized_target,
        )
    };

    let visible_modal_set: HashSet<i32> = visible_modals.iter().copied().collect();
    let focused_real_target_in_modal = focused
        .as_ref()
        .is_some_and(|(tag, snapshot)| descendants.contains(tag) && snapshot.is_some());

    let prev_active = cx
        .try_global::<ModalFocusState>()
        .and_then(|map| map.0.get(&window_id))
        .and_then(WindowModalFocusState::active);

    // Check if a new modal is becoming active and JS already claimed its
    // restoration lifecycle via `DesktopWindow.saveFocus({ takeModalRestore: true })`.
    let entering_new_modal = active.is_some_and(|modal_tag| {
        cx.try_global::<ModalFocusState>()
            .and_then(|map| map.0.get(&window_id))
            .is_none_or(|state| !state.stack.iter().any(|entry| entry.tag == modal_tag))
    });
    let js_claim_id = if entering_new_modal {
        crate::focus_restore::take_js_modal_restore_claim(window_id, cx)
    } else {
        None
    };

    let state = cx
        .default_global::<ModalFocusState>()
        .0
        .entry(window_id)
        .or_default();

    let mut popped_restore: Option<SavedFocusSnapshot> = None;
    let mut popped_js_restores: Vec<PendingJsRestore> = Vec::new();
    let mut prev_descendants: HashSet<i32> = HashSet::new();
    let mut remaining = Vec::with_capacity(state.stack.len());
    for entry in state.stack.drain(..) {
        if visible_modal_set.contains(&entry.tag) {
            remaining.push(entry);
        } else {
            prev_descendants.extend(entry.descendants);
            if popped_restore.is_none() {
                popped_restore = entry.restore;
            }
            if let Some(pending) = entry.pending_js_restore {
                popped_js_restores.push(pending);
            }
        }
    }
    state.stack = remaining;

    if let Some(modal_tag) = active {
        if let Some(existing) = state.stack.iter_mut().find(|entry| entry.tag == modal_tag) {
            existing.descendants = descendants.clone();
        } else {
            let restore = if js_claim_id.is_some() {
                None
            } else {
                focused
                    .as_ref()
                    .filter(|(tag, _)| !descendants.contains(tag))
                    .and_then(|(_, snapshot)| *snapshot)
            };
            state.stack.push(ModalEntry {
                tag: modal_tag,
                claim_id: js_claim_id,
                restore,
                pending_js_restore: None,
                descendants: descendants.clone(),
            });
        }
    }

    let changed = prev_active != active;
    let tree_changed = state.visible != visible;
    if changed {
        state.pending_focus = active.is_some();
    }
    let pending_focus = state.pending_focus;
    state.visible = visible;
    // Only restore when a modal that was previously active closed (either back
    // to an outer modal or back to the main document).
    let restore = if changed && !entering_new_modal {
        popped_restore
    } else {
        None
    };
    if state.stack.is_empty() && state.visible.is_empty() && !state.pending_focus {
        cx.global_mut::<ModalFocusState>().0.remove(&window_id);
    }

    if changed || tree_changed {
        let window_tags: Vec<i32> = {
            let store_ref = store.read(cx);
            let mut tree = tree_rc.borrow_mut();
            let mut tags = Vec::new();
            for (&tag, node) in tree.nodes.iter_mut() {
                let owner_window = store_ref
                    .window_for(node.surface_id)
                    .unwrap_or(store_ref.window);
                if owner_window.window_id() != window_id {
                    continue;
                }
                node.set_accessibility_tab_stop_allowed(
                    active.is_none() || descendants.contains(&tag),
                );
                tags.push(tag);
            }
            tags
        };
        notify_tags(&tree_rc, window_tags, cx);
        window.refresh();
    }

    if changed || pending_focus || !popped_js_restores.is_empty() {
        let mut js_restored = false;
        for pending in popped_js_restores {
            let restored =
                crate::focus_restore::restore_focus_in_window(window, pending.snapshot, cx);
            let _ = pending.reply.send(restored);
            js_restored |= restored;
        }
        if js_restored && active.is_some() {
            if let Some(state) = cx.global_mut::<ModalFocusState>().0.get_mut(&window_id) {
                state.pending_focus = false;
            }
            return true;
        }
        let mut restored_any = js_restored;
        if let Some(snapshot) = restore {
            let focus_stayed_in_modal_or_cleared = focused
                .as_ref()
                .is_none_or(|(focused_tag, _)| prev_descendants.contains(focused_tag));
            let restored = focus_stayed_in_modal_or_cleared
                && crate::focus_restore::restore_focus_in_window(window, snapshot, cx);
            restored_any |= restored;
            if active.is_some() {
                if restored {
                    if let Some(state) = cx.global_mut::<ModalFocusState>().0.get_mut(&window_id) {
                        state.pending_focus = false;
                    }
                    return true;
                }
            }
        }
        if active.is_some() {
            if focused_real_target_in_modal {
                if let Some(state) = cx.global_mut::<ModalFocusState>().0.get_mut(&window_id) {
                    state.pending_focus = false;
                }
            } else if has_pending_focus {
                // Move focus to the modal container fallback while waiting for
                // an autoFocus TextInput inside the modal to claim focus, so
                // background inputs blur immediately without dropping Escape /
                // topKeyDown delivery.
                if let Some(fallback_handle) = fallback {
                    if !fallback_handle.is_focused(window) {
                        fallback_handle.focus(window, cx);
                    }
                }
                if let Some(state) = cx.global_mut::<ModalFocusState>().0.get_mut(&window_id) {
                    state.pending_focus = false;
                }
            } else if let Some(target) = tab_targets
                .first()
                .or(programmatic_targets.first())
                .or(fallback.as_ref())
                .cloned()
            {
                let using_fallback_only = tab_targets.is_empty() && programmatic_targets.is_empty();
                if !target.is_focused(window) {
                    target.focus(window, cx);
                }
                if using_fallback_only && has_uninitialized_target {
                    window.on_next_frame(sync_modal_focus);
                    window.refresh();
                } else if let Some(state) = cx.global_mut::<ModalFocusState>().0.get_mut(&window_id)
                {
                    state.pending_focus = false;
                }
            } else if has_uninitialized_target {
                window.on_next_frame(sync_modal_focus);
                window.refresh();
            } else if let Some(state) = cx.global_mut::<ModalFocusState>().0.get_mut(&window_id) {
                state.pending_focus = false;
            }
        } else if !restored_any && !focused_is_visible {
            crate::focus_restore::focus_window_fallback(window, cx);
        }
        log::info!(
            "[accessibility] modal focus active={active:?} restored={}",
            active.is_none()
        );
        return true;
    }
    changed || tree_changed
}

/// What `AccessibilityInfo.announceForAccessibility` asked the screen reader to
/// say, shown as a live region of the window: a change of its label is what
/// Narrator and Orca read out.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Announcement {
    pub label: String,
    pub assertive: bool,
}

static ANNOUNCEMENT: std::sync::Mutex<Option<(u64, String, i32)>> = std::sync::Mutex::new(None);

/// The label a live region carries for announcement number `sequence`. A
/// zero-width space on every other announcement makes a repeated message a
/// change.
fn announcement_label(text: &str, sequence: u64) -> String {
    if sequence % 2 == 1 {
        format!("{text}\u{200b}")
    } else {
        text.to_string()
    }
}

/// Priority 0 is `low`; the rest interrupt.
fn is_assertive(priority: i32) -> bool {
    priority > 0
}

pub(crate) fn current_announcement() -> Option<Announcement> {
    let state = ANNOUNCEMENT.lock().expect("announcement poisoned");
    state
        .as_ref()
        .map(|(sequence, text, priority)| Announcement {
            label: announcement_label(text, *sequence),
            assertive: is_assertive(*priority),
        })
}

fn record_announcement(text: &str, priority: i32) {
    let mut state = ANNOUNCEMENT.lock().expect("announcement poisoned");
    let sequence = state.as_ref().map_or(0, |(sequence, _, _)| sequence + 1);
    *state = Some((sequence, text.to_string(), priority));
}

/// The live region element for the current announcement.
pub(crate) fn announcement_element(announcement: Announcement) -> impl gpui::IntoElement {
    use gpui::{div, prelude::*, px, Role};
    let live = if announcement.assertive {
        gpui::accesskit::Live::Assertive
    } else {
        gpui::accesskit::Live::Polite
    };
    div()
        .id("accessibility-announcement")
        .absolute()
        .top_0()
        .left_0()
        .size(px(1.0))
        .role(Role::Status)
        .aria_label(announcement.label)
        .a11y_synthetic_children(move |builder| {
            let node = builder.parent_node();
            node.set_live(live);
            node.set_live_atomic();
        })
}

#[cfg(not(target_os = "macos"))]
extern "C" {
    fn rn_gpui_set_announce_handler(handler: extern "C" fn(*const std::ffi::c_char, i32));
}

#[cfg(not(target_os = "macos"))]
extern "C" fn on_announce(text: *const std::ffi::c_char, priority: i32) {
    if text.is_null() {
        return;
    }
    // SAFETY: the caller passes a NUL-terminated string that outlives the call.
    let text = unsafe { std::ffi::CStr::from_ptr(text) }.to_string_lossy();
    record_announcement(&text, priority);
    crate::desktop::post_to_main(Box::new(|cx: &mut App| {
        let Some(store) = crate::store::store_from(cx) else {
            return;
        };
        let window = store.read(cx).window;
        if let Some(window) = window.downcast::<crate::store::SurfaceRootView>() {
            let _ = window.update(cx, |_root, _window, cx| cx.notify());
        }
    }));
}

/// Routes the host's announcements to the window. macOS has the system's own.
#[cfg(not(target_os = "macos"))]
pub(crate) fn install_announcer() {
    // SAFETY: the handler is a plain function that lives for the whole process.
    unsafe { rn_gpui_set_announce_handler(on_announce) };
}

#[cfg(test)]
mod announcement_tests {
    use super::*;

    #[test]
    fn a_repeated_message_changes_the_label() {
        assert_eq!(announcement_label("Saved", 0), "Saved");
        assert_eq!(announcement_label("Saved", 1), "Saved\u{200b}");
        assert_eq!(announcement_label("Saved", 2), "Saved");
    }

    #[test]
    fn low_priority_waits_and_the_rest_interrupt() {
        assert!(!is_assertive(0));
        assert!(is_assertive(1));
        assert!(is_assertive(2));
    }

    #[test]
    fn each_announcement_replaces_the_last() {
        record_announcement("one", 1);
        let first = current_announcement().unwrap();
        record_announcement("one", 1);
        let second = current_announcement().unwrap();
        assert_ne!(first.label, second.label);
        record_announcement("two", 0);
        let third = current_announcement().unwrap();
        assert!(third.label.starts_with("two"));
        assert!(!third.assertive);
    }
}
