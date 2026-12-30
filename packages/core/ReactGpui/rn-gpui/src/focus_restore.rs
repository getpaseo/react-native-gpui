//! Keeps a window's keyboard focus inside the app when the focused node goes
//! away.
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

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};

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

static NEXT_FOCUS_INSTANCE_ID: AtomicU64 = AtomicU64::new(1);

pub(crate) fn next_focus_instance_id() -> u64 {
    NEXT_FOCUS_INSTANCE_ID.fetch_add(1, Ordering::Relaxed)
}

#[derive(Default)]
struct WindowFocusSnapshots(HashMap<WindowId, SavedFocusSnapshot>);
impl Global for WindowFocusSnapshots {}

fn js_mirror() -> &'static Mutex<HashMap<u32, SavedFocusSnapshot>> {
    static MIRROR: OnceLock<Mutex<HashMap<u32, SavedFocusSnapshot>>> = OnceLock::new();
    MIRROR.get_or_init(|| Mutex::new(HashMap::new()))
}

fn desktop_window_key(window_id: WindowId, cx: &App) -> Option<u32> {
    cx.try_global::<crate::desktop::windows::DesktopWindowsGlobal>()
        .and_then(|global| global.0.key_for_window_id(window_id))
}

pub(crate) fn unregister_window(key: u32, window_id: WindowId, cx: &mut App) {
    js_mirror()
        .lock()
        .expect("focus mirror poisoned")
        .remove(&key);
    if cx.has_global::<WindowFocusSnapshots>() {
        cx.global_mut::<WindowFocusSnapshots>().0.remove(&window_id);
    }
}

pub(crate) fn record_focused(
    window_id: WindowId,
    tag: i32,
    instance_id: u64,
    focus_visible: bool,
    cx: &mut App,
) {
    let snapshot = SavedFocusSnapshot {
        tag,
        instance_id,
        focus_visible,
    };
    cx.default_global::<WindowFocusSnapshots>()
        .0
        .insert(window_id, snapshot);
    if let Some(key) = desktop_window_key(window_id, cx) {
        js_mirror()
            .lock()
            .expect("focus mirror poisoned")
            .insert(key, snapshot);
    }
}

pub(crate) fn clear_focused_if(window_id: WindowId, tag: i32, cx: &mut App) {
    if cx.has_global::<WindowFocusSnapshots>() {
        let map = &mut cx.global_mut::<WindowFocusSnapshots>().0;
        if map
            .get(&window_id)
            .is_some_and(|snapshot| snapshot.tag == tag)
        {
            map.remove(&window_id);
        }
    }
    if let Some(key) = desktop_window_key(window_id, cx) {
        let mut mirror = js_mirror().lock().expect("focus mirror poisoned");
        if mirror.get(&key).is_some_and(|snapshot| snapshot.tag == tag) {
            mirror.remove(&key);
        }
    }
}

#[cfg(test)]
pub(crate) fn save_focus_for_window(window_id: WindowId, cx: &App) -> Option<SavedFocusSnapshot> {
    cx.try_global::<WindowFocusSnapshots>()
        .and_then(|map| map.0.get(&window_id).copied())
}

pub(crate) fn save_focus_for_key(key: u32) -> Option<SavedFocusSnapshot> {
    js_mirror()
        .lock()
        .expect("focus mirror poisoned")
        .get(&key)
        .copied()
}

/// Restores focus to a previously saved snapshot if the same mounted view
/// instance is still alive, focusable, visible, and not hidden behind an active
/// modal. Preserves the snapshot's `focus_visible` modality.
pub(crate) fn restore_focus_in_window(
    window: &mut Window,
    snapshot: SavedFocusSnapshot,
    cx: &mut App,
) -> bool {
    if crate::accessibility::hidden_by_active_modal(snapshot.tag, cx) {
        return false;
    }
    let handle = crate::store::store_from(cx).and_then(|store| {
        let tree = store.read(cx).tree.borrow();
        let node = tree.nodes.get(&snapshot.tag)?;
        if node.focus_instance_id != snapshot.instance_id
            || !node.takes_focus()
            || node.view.display_none
            || node.view.accessibility_disabled
            || node.view.accessibility_hidden
        {
            return None;
        }
        node.focus_handle.clone()
    });
    let Some(handle) = handle else {
        return false;
    };
    crate::focus_modality::focus_with_visibility(window, &handle, snapshot.focus_visible, cx);
    true
}

/// Clears keyboard focus in `window` without moving focus to another view.
pub(crate) fn blur_focus_in_window(window: &mut Window, cx: &mut App) {
    window.blur(cx);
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
    let Some(anchor) = cx
        .try_global::<Anchors>()
        .and_then(|anchors| anchors.0.get(&window.window_handle().window_id()))
        .cloned()
    else {
        return;
    };
    // The node that had focus is still mounted and focus is nowhere: it was
    // blurred on purpose. An unmounted node's handle either is gone or is
    // still focused, until the window drops it.
    if anchor.focused.upgrade().is_some() && window.focused(cx).is_none() {
        return;
    }
    let target = crate::store::store_from(cx).and_then(|store| {
        let tree = store.read(cx).tree.borrow();
        anchor.around.iter().find_map(|&tag| {
            if crate::accessibility::hidden_by_active_modal(tag, cx) {
                return None;
            }
            tree.mounted_focus_handle(tag)
        })
    });
    if let Some(target) = target {
        crate::focus_modality::focus_with_visibility(window, &target, anchor.focus_visible, cx);
    }
}
