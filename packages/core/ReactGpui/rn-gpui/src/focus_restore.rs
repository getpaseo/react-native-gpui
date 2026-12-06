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

use gpui::{
    App, Context, FocusHandle, Global, Subscription, WeakEntity, WeakFocusHandle, Window, WindowId,
};

use crate::node_view::RNNodeView;

/// What was focused last in a window, and where focus goes if it goes away.
#[derive(Clone)]
struct Anchor {
    focused: WeakFocusHandle,
    /// The focused node's focusable ancestors, nearest first.
    around: Vec<WeakEntity<RNNodeView>>,
}

#[derive(Default)]
struct Anchors(HashMap<WindowId, Anchor>);

impl Global for Anchors {}

/// Records that `focused` took focus in `window`, with the focusable nodes
/// around it, nearest first.
pub(crate) fn note_focused(
    window: &Window,
    focused: &FocusHandle,
    around: Vec<WeakEntity<RNNodeView>>,
    cx: &mut App,
) {
    cx.default_global::<Anchors>().0.insert(
        window.window_handle().window_id(),
        Anchor {
            focused: focused.downgrade(),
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
    let target = anchor
        .around
        .iter()
        .filter_map(WeakEntity::upgrade)
        .find_map(|node| node.read(cx).mounted_focus_handle(cx));
    if let Some(target) = target {
        window.focus(&target, cx);
    }
}
