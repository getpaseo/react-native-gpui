---
id: textinput
title: TextInput
---

All upstream props work as documented in the [React Native TextInput reference](https://reactnative.dev/docs/0.87/textinput). This page lists only what desktop adds or changes.

## Desktop props

- `onPaste`: called with `{ nativeEvent: { files } }` when the user pastes a clipboard image (via `Cmd/Ctrl+V`, `Edit > Paste`, or right-click `Paste`) while the clipboard contains an image and no non-empty text. Each entry in `files` carries `{ uri, type, fileName, fileSize, width, height }`, where `uri` is a `file://` URI pointing to the materialized image file (non-web raster formats such as TIFF or BMP are transcoded to PNG).

## Differences

- `contextMenuHidden` suppresses the context menu on right click.
- A `selection` prop moves the caret or selection when its `start` or `end` changes. It is not put back after the user moves it.
- `submitBehavior` decides whether Enter submits, blurs or inserts a newline.
- A single-line input with no `height` is as tall as a line of `Text` in the same font and size, plus its padding and border: the line box is the font's ascent and descent each rounded to a device pixel, or the `lineHeight` when one is set. An empty input with no placeholder has the same height.

## Keyboard and mouse

A multiline input wraps its text and moves, selects and measures by the wrapped rows, so `onContentSizeChange` follows the wrapped height as the user types, pastes and deletes.

| Action                             | macOS                                      | Windows and Linux                      |
| ---------------------------------- | ------------------------------------------ | -------------------------------------- |
| Move by character                  | Left, Right                                | Left, Right                            |
| Move by word, delete by word       | Option+Left/Right, Option+Backspace/Delete | Ctrl+Left/Right, Ctrl+Backspace/Delete |
| Start or end of the row            | Cmd+Left/Right                             | Home, End                              |
| Delete to the start of the row     | Cmd+Backspace                              |                                        |
| Start or end of the text           | Cmd+Up/Down, Home, End                     | Ctrl+Home, Ctrl+End                    |
| Start or end of the paragraph      | Option+Up/Down                             |                                        |
| Row up or down, keeping the column | Up, Down                                   | Up, Down                               |

Shift with any movement extends the selection from the end that stays put, and the selection keeps its direction. Characters are whole grapheme clusters, so an emoji sequence or a letter with a combining mark moves and deletes as one.

A double click selects the word and a triple click the paragraph. Dragging selects across wrapped rows, and keeps selecting while the pointer is outside the input.

During input method composition the marked text is underlined, and the candidate window is placed at it.
