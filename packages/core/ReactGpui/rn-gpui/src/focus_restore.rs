//! Keeps a window's keyboard focus inside the app when the focused node goes
//! away, and mirrors per-window focus snapshots for synchronous JS capture and
//! validated focus restoration.
//!
//! Only the focused node sends `topKeyDown` to JS, which then bubbles it to
//! `KeyboardRoot`. When the focused node unmounts (Retry on an error card, a
//! closed sheet), GPUI drops its handle and the window is left with no focus:
//! keys stop reaching JS until the user clicks something.
//!
//! GPUI reports this through `Window::on_focus_lost`, and offers
//! `focus_lost_restore_target` to pick where focus goes. That target is the
//! nearest ancestor on the *GPUI focus path*, and a node tracks focus on a
//! zero-size child of its element, so an ancestor node's handle is usually not
//! on the path. The target is the nearest focusable ancestor in the React
//! tree instead, and the node is already gone by the time the loss is
//! reported, so its ancestors are remembered when it takes focus.
//!
//! A blur the app asked for (`ref.blur()`, a submitted single-line input)
//! reaches the same listener. It is told apart from an unmount by the blurred
//! node still being alive: nothing is restored, and nobody gets a `focus`
//! event they did not ask for.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use gpui::{App, Context, FocusHandle, Global, Subscription, WeakFocusHandle, Window, WindowId};

/// A lightweight snapshot of the focused view in a window that can be captured
/// synchronously from the JS thread and restored later if the same mounted view
/// instance is still alive.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SavedFocusSnapshot {
    pub tag: i32,
    pub instance_id: u64,
    pub focus_visible: bool,
}

/// Result of a synchronous `saveFocus()` call from JS: the captured target (if
/// a focusable view held focus) plus an optional modal-restore ownership claim
/// id when JS asked to own restoration for an upcoming `<Modal>`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SavedFocusCapture {
    pub snapshot: Option<SavedFocusSnapshot>,
    pub claim_id: Option<u64>,
}

static NEXT_FOCUS_INSTANCE_ID: AtomicU64 = AtomicU64::new(1);
static NEXT_MODAL_CLAIM_ID: AtomicU64 = AtomicU64::new(1);

pub(crate) fn next_focus_instance_id() -> u64 {
    NEXT_FOCUS_INSTANCE_ID.fetch_add(1, Ordering::Relaxed)
}

#[derive(Default)]
struct FocusMirrorInner {
    window_by_key: HashMap<u32, WindowId>,
    key_by_window: HashMap<WindowId, u32>,
    focused: HashMap<WindowId, SavedFocusSnapshot>,
    pending_modal_claims: HashMap<WindowId, Vec<u64>>,
    pending_modal_claims_by_key: HashMap<u32, Vec<u64>>,
}

/// Single window-scoped focus mirror owned per GPUI `App` (so parallel
/// `TestAppContext`s stay isolated) and shared via `Arc<Mutex<_>>` with
/// `WindowsModule` for synchronous JS-thread reads in production.
#[derive(Clone, Default)]
pub(crate) struct FocusMirror(Arc<Mutex<FocusMirrorInner>>);

#[derive(Default)]
struct FocusMirrorGlobal(FocusMirror);
impl Global for FocusMirrorGlobal {}

/// Production `App`'s `FocusMirror` handle for JS-thread TurboModule methods
/// that run without `&App`. Tests use their own `App`'s `FocusMirrorGlobal`
/// directly and never touch this static.
static ACTIVE_FOCUS_MIRROR: Mutex<Option<FocusMirror>> = Mutex::new(None);

impl FocusMirror {
    pub(crate) fn register_window(&self, key: u32, window_id: WindowId) {
        let mut inner = self.0.lock().expect("focus mirror poisoned");
        inner.window_by_key.insert(key, window_id);
        inner.key_by_window.insert(window_id, key);
        if let Some(claims) = inner.pending_modal_claims_by_key.remove(&key) {
            inner
                .pending_modal_claims
                .entry(window_id)
                .or_default()
                .extend(claims);
        }
    }

    pub(crate) fn unregister_window(&self, key: u32, window_id: WindowId) {
        let mut inner = self.0.lock().expect("focus mirror poisoned");
        inner.window_by_key.remove(&key);
        inner.key_by_window.remove(&window_id);
        inner.focused.remove(&window_id);
        inner.pending_modal_claims.remove(&window_id);
        inner.pending_modal_claims_by_key.remove(&key);
    }

    pub(crate) fn record_focused(
        &self,
        window_id: WindowId,
        key: Option<u32>,
        snapshot: SavedFocusSnapshot,
    ) {
        let mut inner = self.0.lock().expect("focus mirror poisoned");
        if let Some(key) = key {
            inner.window_by_key.insert(key, window_id);
            inner.key_by_window.insert(window_id, key);
            if let Some(claims) = inner.pending_modal_claims_by_key.remove(&key) {
                inner
                    .pending_modal_claims
                    .entry(window_id)
                    .or_default()
                    .extend(claims);
            }
        }
        inner.focused.insert(window_id, snapshot);
    }

    pub(crate) fn clear_focused_if(&self, window_id: WindowId, tag: i32) {
        let mut inner = self.0.lock().expect("focus mirror poisoned");
        if inner
            .focused
            .get(&window_id)
            .is_some_and(|snapshot| snapshot.tag == tag)
        {
            inner.focused.remove(&window_id);
        }
    }

    pub(crate) fn clear_focused_window(&self, window_id: WindowId) {
        self.0
            .lock()
            .expect("focus mirror poisoned")
            .focused
            .remove(&window_id);
    }

    pub(crate) fn clear_focused_tag(&self, tag: i32) {
        self.0
            .lock()
            .expect("focus mirror poisoned")
            .focused
            .retain(|_, snapshot| snapshot.tag != tag);
    }

    pub(crate) fn clear_focused_tags(&self, tags: &[i32]) {
        if tags.is_empty() {
            return;
        }
        let removed: HashSet<i32> = tags.iter().copied().collect();
        self.0
            .lock()
            .expect("focus mirror poisoned")
            .focused
            .retain(|_, snapshot| !removed.contains(&snapshot.tag));
    }

    pub(crate) fn clear_all_focused(&self) {
        self.0
            .lock()
            .expect("focus mirror poisoned")
            .focused
            .clear();
    }

    pub(crate) fn save_focus_for_key(
        &self,
        key: u32,
        take_modal_restore: bool,
    ) -> SavedFocusCapture {
        let mut inner = self.0.lock().expect("focus mirror poisoned");
        let window_id = inner.window_by_key.get(&key).copied();
        let snapshot = window_id.and_then(|id| inner.focused.get(&id).copied());
        let claim_id = if take_modal_restore {
            let id = NEXT_MODAL_CLAIM_ID.fetch_add(1, Ordering::Relaxed);
            if let Some(window_id) = window_id {
                inner
                    .pending_modal_claims
                    .entry(window_id)
                    .or_default()
                    .push(id);
            } else {
                inner
                    .pending_modal_claims_by_key
                    .entry(key)
                    .or_default()
                    .push(id);
            }
            Some(id)
        } else {
            None
        };
        SavedFocusCapture { snapshot, claim_id }
    }

    pub(crate) fn discard_modal_claim(&self, key: u32, claim_id: u64) {
        let mut inner = self.0.lock().expect("focus mirror poisoned");
        if let Some(window_id) = inner.window_by_key.get(&key).copied() {
            if let Some(claims) = inner.pending_modal_claims.get_mut(&window_id) {
                claims.retain(|&id| id != claim_id);
                if claims.is_empty() {
                    inner.pending_modal_claims.remove(&window_id);
                }
            }
        }
        if let Some(claims) = inner.pending_modal_claims_by_key.get_mut(&key) {
            claims.retain(|&id| id != claim_id);
            if claims.is_empty() {
                inner.pending_modal_claims_by_key.remove(&key);
            }
        }
    }

    pub(crate) fn take_modal_restore_claim(
        &self,
        window_id: WindowId,
        key: Option<u32>,
    ) -> Option<u64> {
        let mut inner = self.0.lock().expect("focus mirror poisoned");
        if let Some(key) = key {
            inner.window_by_key.insert(key, window_id);
            inner.key_by_window.insert(window_id, key);
            if let Some(claims) = inner.pending_modal_claims_by_key.remove(&key) {
                inner
                    .pending_modal_claims
                    .entry(window_id)
                    .or_default()
                    .extend(claims);
            }
        }
        if let Some(claims) = inner.pending_modal_claims.get_mut(&window_id) {
            if !claims.is_empty() {
                let claim_id = claims.remove(0);
                if claims.is_empty() {
                    inner.pending_modal_claims.remove(&window_id);
                }
                return Some(claim_id);
            }
        }
        None
    }
}

fn mirror_for(cx: &mut App) -> FocusMirror {
    cx.default_global::<FocusMirrorGlobal>().0.clone()
}

fn desktop_window_key(window_id: WindowId, cx: &App) -> Option<u32> {
    cx.try_global::<crate::desktop::windows::DesktopWindowsGlobal>()
        .and_then(|global| global.0.key_for_window_id(window_id))
}

/// Publishes `cx`'s `FocusMirror` as the active production mirror for
/// synchronous JS-thread `GpuiWindows` calls.
pub(crate) fn install_active_mirror(cx: &mut App) {
    let mirror = mirror_for(cx);
    *ACTIVE_FOCUS_MIRROR
        .lock()
        .expect("active focus mirror poisoned") = Some(mirror);
}

pub(crate) fn register_window(key: u32, window_id: WindowId, cx: &mut App) {
    mirror_for(cx).register_window(key, window_id);
}

pub(crate) fn unregister_window(key: u32, window_id: WindowId, cx: &mut App) {
    if let Some(mirror) = cx.try_global::<FocusMirrorGlobal>().map(|g| g.0.clone()) {
        mirror.unregister_window(key, window_id);
    }
    if cx.has_global::<Anchors>() {
        cx.global_mut::<Anchors>().0.remove(&window_id);
    }
    if cx.has_global::<FallbackFocus>() {
        cx.global_mut::<FallbackFocus>().0.remove(&window_id);
    }
}

pub(crate) fn record_focused(
    window_id: WindowId,
    tag: i32,
    instance_id: u64,
    focus_visible: bool,
    cx: &mut App,
) {
    let key = desktop_window_key(window_id, cx);
    let snapshot = SavedFocusSnapshot {
        tag,
        instance_id,
        focus_visible,
    };
    mirror_for(cx).record_focused(window_id, key, snapshot);
}

pub(crate) fn clear_focused_if(window_id: WindowId, tag: i32, cx: &mut App) {
    if let Some(mirror) = cx.try_global::<FocusMirrorGlobal>().map(|g| g.0.clone()) {
        mirror.clear_focused_if(window_id, tag);
    }
}

pub(crate) fn clear_focused_window(window_id: WindowId, cx: &mut App) {
    if let Some(mirror) = cx.try_global::<FocusMirrorGlobal>().map(|g| g.0.clone()) {
        mirror.clear_focused_window(window_id);
    }
}

pub(crate) fn clear_focused_tag(tag: i32, cx: &mut App) {
    if let Some(mirror) = cx.try_global::<FocusMirrorGlobal>().map(|g| g.0.clone()) {
        mirror.clear_focused_tag(tag);
    }
}

pub(crate) fn clear_focused_tags(tags: &[i32], cx: &mut App) {
    if let Some(mirror) = cx.try_global::<FocusMirrorGlobal>().map(|g| g.0.clone()) {
        mirror.clear_focused_tags(tags);
    }
}

pub(crate) fn clear_all_focused(cx: &mut App) {
    if let Some(mirror) = cx.try_global::<FocusMirrorGlobal>().map(|g| g.0.clone()) {
        mirror.clear_all_focused();
    }
}

pub(crate) fn take_js_modal_restore_claim(window_id: WindowId, cx: &mut App) -> Option<u64> {
    let key = desktop_window_key(window_id, cx);
    let mirror = cx.try_global::<FocusMirrorGlobal>().map(|g| g.0.clone())?;
    mirror.take_modal_restore_claim(window_id, key)
}

#[cfg(test)]
pub(crate) fn save_focus_for_key_in(
    cx: &mut App,
    key: u32,
    take_modal_restore: bool,
) -> SavedFocusCapture {
    mirror_for(cx).save_focus_for_key(key, take_modal_restore)
}

#[cfg(test)]
pub(crate) fn discard_saved_focus_in(cx: &mut App, key: u32, claim_id: u64) {
    mirror_for(cx).discard_modal_claim(key, claim_id);
}

pub(crate) fn save_focus_for_key(key: u32, take_modal_restore: bool) -> SavedFocusCapture {
    let mirror = ACTIVE_FOCUS_MIRROR
        .lock()
        .expect("active focus mirror poisoned")
        .clone();
    mirror
        .map(|m| m.save_focus_for_key(key, take_modal_restore))
        .unwrap_or_default()
}

pub(crate) fn discard_saved_focus(key: u32, claim_id: u64) {
    let mirror = ACTIVE_FOCUS_MIRROR
        .lock()
        .expect("active focus mirror poisoned")
        .clone();
    if let Some(mirror) = mirror {
        mirror.discard_modal_claim(key, claim_id);
    }
}

/// Restores focus to a previously saved snapshot if the same mounted view
/// instance is still alive in `window`, focusable, visible, enabled, and not
/// hidden behind an active modal in `window`. Preserves the snapshot's
/// `focus_visible` modality.
pub(crate) fn restore_focus_in_window(
    window: &mut Window,
    snapshot: SavedFocusSnapshot,
    cx: &mut App,
) -> bool {
    let window_id = window.window_handle().window_id();
    if crate::accessibility::hidden_by_active_modal(window_id, snapshot.tag, cx) {
        return false;
    }
    let handle = crate::store::store_from(cx).and_then(|store| {
        let store_ref = store.read(cx);
        let tree = store_ref.tree.borrow();
        let node = tree.nodes.get(&snapshot.tag)?;
        if node.focus_instance_id != snapshot.instance_id {
            return None;
        }
        let owner_window = store_ref
            .window_for(node.surface_id)
            .unwrap_or(store_ref.window);
        if owner_window.window_id() != window_id {
            return None;
        }
        tree.restorable_focus_handle(snapshot.tag)
    });
    let Some(handle) = handle else {
        return false;
    };
    crate::focus_modality::focus_with_visibility(window, &handle, snapshot.focus_visible, cx);
    true
}

/// What was focused last in a window, and where focus goes if it goes away.
#[derive(Clone)]
struct Anchor {
    focused: WeakFocusHandle,
    focus_visible: bool,
    /// The focused node's focusable ancestor tags, nearest first.
    around: Vec<i32>,
}

#[derive(Default)]
struct Anchors(HashMap<WindowId, Anchor>);

impl Global for Anchors {}

#[derive(Default)]
struct FallbackFocus(HashMap<WindowId, WeakFocusHandle>);

impl Global for FallbackFocus {}

/// Registers the window root's non-RN fallback focus handle so deliberate blurs
/// and dead-target unmounts keep `window_root` on GPUI's key dispatch path
/// without leaving focus on any React Native node.
pub(crate) fn set_window_fallback_focus(window_id: WindowId, handle: &FocusHandle, cx: &mut App) {
    cx.default_global::<FallbackFocus>()
        .0
        .insert(window_id, handle.downgrade());
}

/// Moves GPUI focus to the window root's non-RN fallback handle when no handle
/// is currently focused.
pub(crate) fn focus_window_fallback(window: &mut Window, cx: &mut App) {
    if window.focused(cx).is_some() {
        return;
    }
    let window_id = window.window_handle().window_id();
    let fallback = cx
        .try_global::<FallbackFocus>()
        .and_then(|map| map.0.get(&window_id))
        .and_then(WeakFocusHandle::upgrade);
    if let Some(fallback) = fallback {
        fallback.focus(window, cx);
    }
}

/// Records that `focused` took focus in `window`, with its `focus_visible`
/// state and the focusable nodes around it, nearest first.
pub(crate) fn note_focused(
    window: &Window,
    focused: &FocusHandle,
    focus_visible: bool,
    around: Vec<i32>,
    cx: &mut App,
) {
    cx.default_global::<Anchors>().0.insert(
        window.window_handle().window_id(),
        Anchor {
            focused: focused.downgrade(),
            focus_visible,
            around,
        },
    );
}

/// Restores focus in `window` for as long as the subscription lives.
pub(crate) fn restore_on_focus_lost<T: 'static>(
    window: &mut Window,
    cx: &mut Context<T>,
) -> Subscription {
    cx.on_focus_lost(window, |_, window, cx| restore(window, cx))
}

fn restore(window: &mut Window, cx: &mut App) {
    let window_id = window.window_handle().window_id();
    let Some(anchor) = cx
        .try_global::<Anchors>()
        .and_then(|anchors| anchors.0.get(&window_id))
        .cloned()
    else {
        focus_window_fallback(window, cx);
        return;
    };
    // The node that had focus is still mounted and focus is nowhere: it was
    // blurred on purpose. Keep RN focus at None (no node receives onFocus or a
    // focus ring), and park GPUI focus on window_root so shortcuts and Tab stay
    // on the dispatch path.
    if anchor.focused.upgrade().is_some() && window.focused(cx).is_none() {
        focus_window_fallback(window, cx);
        return;
    }
    let target = crate::store::store_from(cx).and_then(|store| {
        let store_ref = store.read(cx);
        let tree = store_ref.tree.borrow();
        anchor.around.iter().find_map(|&tag| {
            if crate::accessibility::hidden_by_active_modal(window_id, tag, cx) {
                return None;
            }
            let node = tree.nodes.get(&tag)?;
            let owner_window = store_ref
                .window_for(node.surface_id)
                .unwrap_or(store_ref.window);
            if owner_window.window_id() != window_id {
                return None;
            }
            tree.restorable_focus_handle(tag)
        })
    });
    if let Some(target) = target {
        crate::focus_modality::focus_with_visibility(window, &target, anchor.focus_visible, cx);
    } else {
        focus_window_fallback(window, cx);
    }
}
