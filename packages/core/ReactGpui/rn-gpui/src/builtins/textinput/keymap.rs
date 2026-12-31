//! Which edit a key press asks a `TextInput` for, on each desktop platform.
//! It is a pure function of the key and the held modifiers; the input decides
//! what the edit does to its text.

use gpui::Modifiers;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Platform {
    Mac,
    Other,
}

impl Platform {
    pub(crate) const HOST: Self = if cfg!(target_os = "macos") {
        Self::Mac
    } else {
        Self::Other
    };
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Direction {
    Backward,
    Forward,
}

/// Where the caret goes from where it is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Motion {
    Grapheme(Direction),
    Word(Direction),
    /// The start or end of the visual row.
    RowEdge(Direction),
    /// One visual row up or down, keeping the column.
    Row(Direction),
    /// The start or end of the current logical paragraph.
    LineEdge(Direction),
    /// The start or end of the paragraph.
    ParagraphEdge(Direction),
    /// The start or end of the text.
    DocumentEdge(Direction),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Edit {
    /// Moves the caret, or with `extend` the end of the selection that moves.
    Move { motion: Motion, extend: bool },
    /// Deletes what the motion crosses, or the selection.
    Delete(Motion),
    /// Inserts a newline after the caret without advancing it.
    OpenLine,
    /// Swaps two adjacent graphemes around the caret.
    Transpose,
}

pub(crate) fn resolve(key: &str, modifiers: Modifiers, platform: Platform) -> Option<Edit> {
    use Direction::{Backward, Forward};
    let Modifiers {
        control,
        alt,
        shift,
        platform: command,
        ..
    } = modifiers;
    let mac = platform == Platform::Mac;
    if mac && control && !alt && !command {
        match key {
            "a" => {
                return Some(Edit::Move {
                    motion: Motion::LineEdge(Backward),
                    extend: shift,
                });
            }
            "e" => {
                return Some(Edit::Move {
                    motion: Motion::LineEdge(Forward),
                    extend: shift,
                });
            }
            "b" => {
                return Some(Edit::Move {
                    motion: Motion::Grapheme(Backward),
                    extend: shift,
                });
            }
            "f" => {
                return Some(Edit::Move {
                    motion: Motion::Grapheme(Forward),
                    extend: shift,
                });
            }
            "p" => {
                return Some(Edit::Move {
                    motion: Motion::Row(Backward),
                    extend: shift,
                });
            }
            "n" => {
                return Some(Edit::Move {
                    motion: Motion::Row(Forward),
                    extend: shift,
                });
            }
            "h" if !shift => return Some(Edit::Delete(Motion::Grapheme(Backward))),
            "d" if !shift => return Some(Edit::Delete(Motion::Grapheme(Forward))),
            "k" if !shift => return Some(Edit::Delete(Motion::LineEdge(Forward))),
            "o" if !shift => return Some(Edit::OpenLine),
            "t" if !shift => return Some(Edit::Transpose),
            _ => {}
        }
    }
    // Word, row and document keys differ by platform. A held modifier this
    // table does not name leaves the key to the shortcut that owns it.
    let plain = !control && !alt && !command;
    let word = if mac {
        alt && !control && !command
    } else {
        control && !alt && !command
    };
    let row = mac && command && !control && !alt;
    let document_chord = if mac {
        command && !control && !alt
    } else {
        control && !alt && !command
    };
    let motion_of = |direction: Direction| -> Option<Motion> {
        if plain {
            Some(Motion::Grapheme(direction))
        } else if word {
            Some(Motion::Word(direction))
        } else if row {
            Some(Motion::RowEdge(direction))
        } else {
            None
        }
    };
    let direction = |key: &str| match key {
        "left" | "up" | "home" | "backspace" => Backward,
        _ => Forward,
    };
    let motion = match key {
        "left" | "right" => motion_of(direction(key)),
        "up" | "down" => {
            let direction = direction(key);
            if plain {
                Some(Motion::Row(direction))
            } else if mac && command && !control && !alt {
                Some(Motion::DocumentEdge(direction))
            } else if mac && alt && !control && !command {
                Some(Motion::ParagraphEdge(direction))
            } else {
                None
            }
        }
        "home" | "end" => {
            let direction = if key == "home" { Backward } else { Forward };
            match (mac, plain, document_chord) {
                (true, true, _) | (false, _, true) => Some(Motion::DocumentEdge(direction)),
                (false, true, _) => Some(Motion::RowEdge(direction)),
                _ => None,
            }
        }
        "backspace" | "delete" => {
            return motion_of(if key == "backspace" {
                Backward
            } else {
                Forward
            })
            .map(Edit::Delete);
        }
        _ => None,
    }?;
    Some(Edit::Move {
        motion,
        extend: shift,
    })
}

#[cfg(test)]
mod tests {
    use super::Direction::{Backward, Forward};
    use super::Motion::*;
    use super::*;

    fn keys(shift: bool, control: bool, alt: bool, command: bool) -> Modifiers {
        Modifiers {
            shift,
            control,
            alt,
            platform: command,
            function: false,
        }
    }

    fn moves(motion: Motion) -> Option<Edit> {
        Some(Edit::Move {
            motion,
            extend: false,
        })
    }

    #[test]
    fn option_is_the_word_key_on_a_mac_and_control_elsewhere() {
        let none = keys(false, false, false, false);
        let option = keys(false, false, true, false);
        let control = keys(false, true, false, false);
        assert_eq!(
            resolve("left", none, Platform::Mac),
            moves(Grapheme(Backward))
        );
        assert_eq!(
            resolve("left", option, Platform::Mac),
            moves(Word(Backward))
        );
        assert_eq!(resolve("left", control, Platform::Mac), None);
        assert_eq!(
            resolve("right", control, Platform::Other),
            moves(Word(Forward))
        );
        assert_eq!(resolve("right", option, Platform::Other), None);
        assert_eq!(
            resolve("backspace", option, Platform::Mac),
            Some(Edit::Delete(Word(Backward)))
        );
        assert_eq!(
            resolve("delete", control, Platform::Other),
            Some(Edit::Delete(Word(Forward)))
        );
    }

    #[test]
    fn command_moves_by_row_and_document_on_a_mac() {
        let command = keys(false, false, false, true);
        assert_eq!(
            resolve("left", command, Platform::Mac),
            moves(RowEdge(Backward))
        );
        assert_eq!(
            resolve("right", command, Platform::Mac),
            moves(RowEdge(Forward))
        );
        assert_eq!(
            resolve("up", command, Platform::Mac),
            moves(DocumentEdge(Backward))
        );
        assert_eq!(
            resolve("down", command, Platform::Mac),
            moves(DocumentEdge(Forward))
        );
        assert_eq!(
            resolve("backspace", command, Platform::Mac),
            Some(Edit::Delete(RowEdge(Backward)))
        );
        assert_eq!(resolve("left", command, Platform::Other), None);
    }

    #[test]
    fn home_and_end_are_the_row_edges_off_a_mac_and_the_document_edges_with_control() {
        let none = keys(false, false, false, false);
        let control = keys(false, true, false, false);
        assert_eq!(
            resolve("home", none, Platform::Other),
            moves(RowEdge(Backward))
        );
        assert_eq!(
            resolve("end", none, Platform::Other),
            moves(RowEdge(Forward))
        );
        assert_eq!(
            resolve("home", control, Platform::Other),
            moves(DocumentEdge(Backward))
        );
        assert_eq!(
            resolve("end", control, Platform::Other),
            moves(DocumentEdge(Forward))
        );
        assert_eq!(
            resolve("home", none, Platform::Mac),
            moves(DocumentEdge(Backward))
        );
    }

    #[test]
    fn shift_extends_every_movement_and_changes_no_deletion() {
        let shift = keys(true, false, false, false);
        assert_eq!(
            resolve("up", shift, Platform::Other),
            Some(Edit::Move {
                motion: Row(Backward),
                extend: true
            })
        );
        assert_eq!(
            resolve("backspace", shift, Platform::Other),
            Some(Edit::Delete(Grapheme(Backward)))
        );
    }

    #[test]
    fn option_up_and_down_cross_paragraphs_on_a_mac() {
        let option = keys(false, false, true, false);
        assert_eq!(
            resolve("up", option, Platform::Mac),
            moves(ParagraphEdge(Backward))
        );
        assert_eq!(
            resolve("down", option, Platform::Mac),
            moves(ParagraphEdge(Forward))
        );
    }

    #[test]
    fn other_keys_and_unnamed_chords_are_left_alone() {
        let none = keys(false, false, false, false);
        let chord = keys(false, true, true, true);
        assert_eq!(resolve("a", none, Platform::Mac), None);
        assert_eq!(resolve("left", chord, Platform::Mac), None);
        assert_eq!(resolve("backspace", chord, Platform::Other), None);
    }

    #[test]
    fn mac_cocoa_ctrl_shortcuts_resolve_only_on_mac() {
        let ctrl = keys(false, true, false, false);
        let ctrl_shift = keys(true, true, false, false);

        for (key, motion) in [
            ("a", LineEdge(Backward)),
            ("e", LineEdge(Forward)),
            ("b", Grapheme(Backward)),
            ("f", Grapheme(Forward)),
            ("p", Row(Backward)),
            ("n", Row(Forward)),
        ] {
            assert_eq!(
                resolve(key, ctrl, Platform::Mac),
                Some(Edit::Move {
                    motion,
                    extend: false,
                })
            );
            assert_eq!(
                resolve(key, ctrl_shift, Platform::Mac),
                Some(Edit::Move {
                    motion,
                    extend: true,
                })
            );
            assert_eq!(resolve(key, ctrl, Platform::Other), None);
            assert_eq!(resolve(key, ctrl_shift, Platform::Other), None);
        }

        for (key, edit) in [
            ("h", Edit::Delete(Grapheme(Backward))),
            ("d", Edit::Delete(Grapheme(Forward))),
            ("k", Edit::Delete(LineEdge(Forward))),
            ("o", Edit::OpenLine),
            ("t", Edit::Transpose),
        ] {
            assert_eq!(resolve(key, ctrl, Platform::Mac), Some(edit));
            assert_eq!(resolve(key, ctrl_shift, Platform::Mac), None);
            assert_eq!(resolve(key, ctrl, Platform::Other), None);
            assert_eq!(resolve(key, ctrl_shift, Platform::Other), None);
        }

        // Extra modifiers and non-Cocoa bindings stay unhandled.
        let ctrl_alt = keys(false, true, true, false);
        let ctrl_cmd = keys(false, true, false, true);
        assert_eq!(resolve("a", ctrl_alt, Platform::Mac), None);
        assert_eq!(resolve("a", ctrl_cmd, Platform::Mac), None);
        assert_eq!(resolve("e", ctrl_cmd, Platform::Mac), None);
        assert_eq!(resolve("k", ctrl_alt, Platform::Mac), None);
        assert_eq!(resolve("u", ctrl, Platform::Mac), None);
        assert_eq!(resolve("w", ctrl, Platform::Mac), None);
        assert_eq!(resolve("y", ctrl, Platform::Mac), None);
    }
}
