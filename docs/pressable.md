---
id: pressable
title: Pressable
---

All upstream props work as documented in the [React Native Pressable reference](https://reactnative.dev/docs/0.87/pressable). This page lists only what desktop adds or changes.

## Desktop props

None. This page has no props of its own on desktop.

## Differences

- Hovering is reported by the pointer events of the mouse, so `onHoverIn` and `onHoverOut` work. See [Mouse and keyboard input](desktop-input).
- A `style` or `children` function also receives `hovered` and `focused`.
- `onPointerEnter` and `onPointerLeave` are called as the pointer enters and leaves, without the `delayHoverIn` and `delayHoverOut` delays.
- A delayed `onHoverIn` or `onHoverOut` calls the function from the latest render.
- `hitSlop` and `pressRetentionOffset` are applied to the pointer.
