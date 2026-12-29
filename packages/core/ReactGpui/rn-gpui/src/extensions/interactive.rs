//! A custom component that takes keyboard and text input on its node's focus
//! handle: a canvas, a code editor, a terminal.
//!
//! A `ComponentRenderer` returns one from `interactive`, and a host component
//! reports one with `HostContext::set_interactive`. The node is then focusable,
//! and the hooks below run while it, not a descendant, has focus. When the
//! component embeds a GPUI view that owns its own `FocusHandle`, returning it
//! from [`InteractiveComponent::focus_handle`] adopts that handle on the node
//! so focus tracking, Edit commands, and unclaimed key bubbling stay wired to
//! it.

use std::rc::Rc;

use gpui::{
    canvas, App, Bounds, FocusHandle, Global, IntoElement, KeyDownEvent, KeyUpEvent, Keystroke,
    Pixels, Styled, Window,
};

use super::input::EditCommand;

pub trait InteractiveComponent: 'static {
    /// If this component embeds a GPUI view that owns and tracks its own
    /// `FocusHandle`, return it here so core binds focus state, click-to-focus,
    /// `FocusRegistry`, Edit-menu dispatch, key bubbling, focus restore, and
    /// `test_driver` to that handle instead of allocating a separate one.
    ///
    /// When this returns `Some`, core skips `track_focus` and `handle_input` on
    /// the outer node wrapper because the embedded view owns both.
    fn focus_handle(&self, _cx: &App) -> Option<FocusHandle> {
        None
    }

    /// Whether this key press belongs to the component. A claimed press reaches
    /// `on_key_down` and nothing else: not a menu accelerator, a shortcut, back
    /// and forward navigation or JS. An unclaimed press behaves as on any other
    /// focused node. Asked several times per press, so it must have no effects.
    fn claims_keystroke(&self, _keystroke: &Keystroke, _cx: &App) -> bool {
        false
    }

    /// Whether the component is taking typed text. While true the node counts
    /// as a text input: a shortcut fires there only if it sets
    /// `allowInTextInput`, and Space and Enter are not turned into an
    /// accessibility click. Asked when the node is built and when a key is
    /// pressed.
    fn takes_text(&self, _cx: &App) -> bool {
        false
    }

    /// Whether the default keyboard focus ring should be painted around this
    /// component. Defaults to `false` because interactive components (such as
    /// terminals and editors) draw their own cursor or focus indicator.
    fn shows_default_focus_ring(&self) -> bool {
        false
    }

    /// A claimed key went down.
    fn on_key_down(&self, _event: &KeyDownEvent, _window: &mut Window, _cx: &mut App) {}

    /// A key came up, claimed or not: modifiers may have changed since the
    /// press. Returning true keeps `topKeyUp` from JS.
    fn on_key_up(&self, _event: &KeyUpEvent, _window: &mut Window, _cx: &mut App) -> bool {
        false
    }

    /// An Edit command from the menu or its accelerator. Returning false leaves
    /// it to the text input or text selection, as if the node were not there.
    fn on_edit_command(&self, _command: EditCommand, _window: &mut Window, _cx: &mut App) -> bool {
        false
    }

    /// Called during every paint of the node. A component that takes typed or
    /// composed text registers its handler here with `Window::handle_input`,
    /// which ignores it unless `focus` is focused.
    fn handle_input(
        &self,
        _bounds: Bounds<Pixels>,
        _focus: &FocusHandle,
        _window: &mut Window,
        _cx: &mut App,
    ) {
    }
}

/// The interactive node that has focus in `window`.
pub(crate) fn focused(window: &Window, cx: &App) -> Option<(i32, Rc<dyn InteractiveComponent>)> {
    let focused = window.focused(cx)?;
    let store = crate::store::store_from(cx)?;
    let tree = store.read(cx).tree.borrow();
    tree.nodes.iter().find_map(|(&tag, node)| {
        let component = node.interactive.as_ref()?;
        (node.focus_handle.as_ref() == Some(&focused)).then(|| (tag, component.clone()))
    })
}

/// Whether the focused node is an interactive one taking typed text.
pub(crate) fn focused_takes_text(window: &Window, cx: &App) -> bool {
    focused(window, cx).is_some_and(|(_, component)| component.takes_text(cx))
}

/// Paints over the node to register the component's input handler.
pub(crate) fn input_surface(
    component: Rc<dyn InteractiveComponent>,
    focus: FocusHandle,
) -> impl IntoElement {
    canvas(
        |_, _, _| (),
        move |bounds, _, window, cx| component.handle_input(bounds, &focus, window, cx),
    )
    .absolute()
    .top_0()
    .left_0()
    .size_full()
}

struct ClaimedPress(bool);

impl Global for ClaimedPress {}

/// Whether the focused component claims `keystroke`. A keystroke interceptor
/// asks this and leaves a claimed press alone. The answer is also kept until
/// the press is dispatched, for `claimed_press`.
pub(crate) fn claims(window: &Window, keystroke: &Keystroke, cx: &mut App) -> bool {
    let claimed =
        focused(window, cx).is_some_and(|(_, component)| component.claims_keystroke(keystroke, cx));
    cx.set_global(ClaimedPress(claimed));
    if claimed {
        cx.defer(|cx| cx.set_global(ClaimedPress(false)));
    }
    claimed
}

/// Whether the press being dispatched is claimed. GPUI runs key bindings before
/// key listeners, so an action handler must propagate a claimed press to let it
/// reach the component.
pub(crate) fn claimed_press(cx: &App) -> bool {
    cx.try_global::<ClaimedPress>()
        .is_some_and(|claimed| claimed.0)
}

/// Gives an Edit command to the focused interactive node in `window`, returning
/// whether it took it.
pub(crate) fn edit_focused_in_window(
    command: EditCommand,
    window: &mut Window,
    cx: &mut App,
) -> bool {
    let Some((tag, component)) = focused(window, cx) else {
        return false;
    };
    let handled = component.on_edit_command(command, window, cx);
    if handled {
        repaint(tag, cx);
    }
    handled
}

/// Builds and paints a node again after its component handled input.
pub(crate) fn repaint(tag: i32, cx: &mut App) {
    if let Some(store) = crate::store::store_from(cx) {
        let tree = store.read(cx).tree.clone();
        crate::node_tree::notify_tag(&tree, tag, cx);
    }
}

#[cfg(test)]
mod tests;
