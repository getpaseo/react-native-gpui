//! Key events for the modifier keys themselves.
//!
//! No platform reports a bare modifier key as a key press. macOS, Windows,
//! Wayland and X11 all report "the modifiers are now exactly these"
//! (`ModifiersChangedEvent`) and nothing says which key changed. The DOM
//! reports `keydown`/`keyup` for `Control`, `Alt`, `Shift` and `Meta`, and
//! shortcuts that act on a modifier's release (a switcher that commits when
//! Control comes up) depend on them, so the key events are derived by
//! comparing each report with the one before it.
//!
//! What a report is compared with is what JS was last sent, per window, and it
//! is never reset: a key that went up while the window was in the background
//! is reported by the first report after it returns (Windows sends one when a
//! window activates), and one that went down is reported then too. When no RN
//! node has focus, `window_root` dispatches the changes to the window's
//! unfocused fallback target and records them so focus changes do not emit
//! duplicates.
//!
//! The report does not say which side of the keyboard the key is on, so `code`
//! is always the left key's (`ControlLeft`). `key` is what shortcuts match on.

use std::collections::HashMap;

use gpui::{App, Global, Modifiers, Window, WindowId};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ModifierKey {
    Control,
    Alt,
    Shift,
    Meta,
}

impl ModifierKey {
    /// The DOM's `KeyboardEvent.key`.
    pub(crate) fn key(self) -> &'static str {
        match self {
            Self::Control => "Control",
            Self::Alt => "Alt",
            Self::Shift => "Shift",
            Self::Meta => "Meta",
        }
    }

    /// The DOM's `KeyboardEvent.code`, of the left key.
    pub(crate) fn code(self) -> &'static str {
        match self {
            Self::Control => "ControlLeft",
            Self::Alt => "AltLeft",
            Self::Shift => "ShiftLeft",
            Self::Meta => "MetaLeft",
        }
    }

    /// GPUI's name for the key.
    pub(crate) fn gpui_key(self) -> &'static str {
        match self {
            Self::Control => "control",
            Self::Alt => "alt",
            Self::Shift => "shift",
            Self::Meta => "platform",
        }
    }

    /// The legacy `keyCode`.
    pub(crate) fn key_code(self) -> u32 {
        match self {
            Self::Control => 17,
            Self::Alt => 18,
            Self::Shift => 16,
            Self::Meta => 91,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Change {
    pub key: ModifierKey,
    /// Whether the key went down, rather than up.
    pub pressed: bool,
}

/// The keys that went down or up between two reports.
pub(crate) fn between(previous: &Modifiers, next: &Modifiers) -> Vec<Change> {
    [
        (ModifierKey::Control, previous.control, next.control),
        (ModifierKey::Alt, previous.alt, next.alt),
        (ModifierKey::Shift, previous.shift, next.shift),
        (ModifierKey::Meta, previous.platform, next.platform),
    ]
    .into_iter()
    .filter(|(_, before, after)| before != after)
    .map(|(key, _, after)| Change {
        key,
        pressed: after,
    })
    .collect()
}

/// The modifiers each window's key events say are held.
#[derive(Default)]
struct Reported(HashMap<WindowId, Modifiers>);

impl Global for Reported {}

/// What `modifiers` changes in `window` since its last report.
pub(crate) fn changes(window: &Window, modifiers: &Modifiers, cx: &App) -> Vec<Change> {
    let previous = cx
        .try_global::<Reported>()
        .and_then(|reported| reported.0.get(&window.window_handle().window_id()))
        .copied()
        .unwrap_or_default();
    between(&previous, modifiers)
}

/// Remembers that `window` has been sent the key events up to `modifiers`.
pub(crate) fn record(window: &Window, modifiers: Modifiers, cx: &mut App) {
    cx.default_global::<Reported>()
        .0
        .insert(window.window_handle().window_id(), modifiers);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn held(control: bool, alt: bool, shift: bool, platform: bool) -> Modifiers {
        Modifiers {
            control,
            alt,
            shift,
            platform,
            function: false,
        }
    }

    #[test]
    fn a_key_going_down_and_up_is_a_change_each_way() {
        let none = held(false, false, false, false);
        let control = held(true, false, false, false);
        assert_eq!(
            between(&none, &control),
            vec![Change {
                key: ModifierKey::Control,
                pressed: true
            }]
        );
        assert_eq!(
            between(&control, &none),
            vec![Change {
                key: ModifierKey::Control,
                pressed: false
            }]
        );
    }

    #[test]
    fn nothing_changes_when_the_report_repeats() {
        let shift = held(false, false, true, false);
        assert_eq!(between(&shift, &shift), vec![]);
    }

    #[test]
    fn only_the_added_key_is_a_change() {
        let shift = held(false, false, true, false);
        let shift_control = held(true, false, true, false);
        assert_eq!(
            between(&shift, &shift_control),
            vec![Change {
                key: ModifierKey::Control,
                pressed: true
            }]
        );
    }

    #[test]
    fn swapping_one_key_for_another_is_a_release_and_a_press() {
        let alt = held(false, true, false, false);
        let meta = held(false, false, false, true);
        assert_eq!(
            between(&alt, &meta),
            vec![
                Change {
                    key: ModifierKey::Alt,
                    pressed: false
                },
                Change {
                    key: ModifierKey::Meta,
                    pressed: true
                },
            ]
        );
    }
}
