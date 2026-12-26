---
id: scrollview
title: ScrollView
---

All upstream props work as documented in the [React Native ScrollView reference](https://reactnative.dev/docs/0.87/scrollview). This page lists only what desktop adds or changes.

## Desktop props

### `pinToEnd`

```tsx
<ScrollView pinToEnd />
```

When `true`, the scroll view mounts at the end of its main axis (`maxScroll`) on the very first frame and stays pinned to the end across content and viewport size changes without waiting for a JavaScript `onLayout` → `scrollTo` round-trip. Any user wheel/trackpad scroll that moves away from the end, scrollbar thumb drag, explicit `scrollTo` call, or setting `pinToEnd` to `false` immediately releases the pin so the scroller never fights the user. Toggling `pinToEnd` from `false` to `true` re-arms the pin.

### `onScrollBarDragStart`, `onScrollBarDrag`, `onScrollBarDragEnd`

```tsx
<ScrollView
  onScrollBarDragEnd={event => save(event.nativeEvent.contentOffset.y)}
/>
```

Called when the scrollbar's thumb is dragged with the pointer: the first move, each move, and the release. The event's `nativeEvent.contentOffset` is the scroll offset, `{ x, y }`. They are props of every scroll view, so `FlatList`, `SectionList` and `VirtualizedList` pass them on. A thumb can be dragged without any handler set. Style the scrollbar with the `ScrollBar` component below; its own `onDrag*` props report the same drags.

## ScrollBar

[`ScrollBar`](scrollbar) styles the scrollbar of the nearest `ScrollView`. Put it among the scroll view's children. It draws nothing itself, and without one the default bar is used.

## Differences

- A horizontal scroll view scrolls with a sideways trackpad swipe, and with a vertical wheel while shift is held, as a browser's does. A vertical wheel alone does not move it. A vertical scroll view takes only the vertical axis, so one inside a horizontal scroll view scrolls up and down while a sideways swipe over it moves the outer one.

- `decelerationRate` applies to a touchpad flick on Windows and Linux: the fraction of its speed it keeps each millisecond, `0.998` for `'normal'` and `0.99` for `'fast'`. A mouse wheel has no momentum. On macOS the momentum comes from the system and the value has no effect.
- `onMomentumScrollEnd` is sent once, when the momentum stops: a flick has slowed down or reached the end of the content, or a new trackpad scroll, a mouse wheel scroll or a scroll bar during a flick, or a `scrollTo` took over. A mouse wheel scroll during or within 120 ms after a trackpad gesture does not end momentum.
- `onScrollBeginDrag` and `onScrollEndDrag` are also sent for a mouse wheel, a touchpad without gesture phases (Linux) and the scroll bar. A wheel or touchpad scroll does not say when it stops, so its end is sent 120 ms after the last movement, or just before `onMomentumScrollBegin` when a flick carries on. A thumb drag ends when the thumb is released, however long it is held still, and a track press ends at once. A scroll the app asks for sends neither. A mouse wheel scroll during a trackpad gesture, its momentum, or the 120 ms after it sends no drag events of its own.
- `snapToInterval`, `snapToOffsets`, `snapToStart`, `snapToEnd` and `pagingEnabled` settle on the nearest point once a wheel, trackpad or drag scroll comes to rest, on the vertical and on the horizontal axis (`horizontal` with `pagingEnabled` rests on whole pages). `snapToAlignment` is `start`, `center` or `end`.
- `scrollEventThrottle` above one frame sends one event per interval, and the last one carries the offset the scroll ended at. A value of one frame or less, such as `16`, sends at most one event per display frame. Without it every wheel event sends one.
- `onPointerEnter` and `onPointerLeave` of views moving under a still pointer are sent once a wheel or trackpad scroll comes to rest, not on each frame of it.
- The scroll indicator appears when the pointer reaches the edge of a scrollable view, and its thumb can be dragged. It is hidden at rest and shown while the user scrolls, for about 1.2 seconds afterwards and while the pointer is at the edge, as an overlay scrollbar is. A scroll the app asks for with `scrollTo` or `scrollToEnd` does not show it; `flashScrollIndicators()` does. A `ScrollBar` child sets `visibility` and `autoHideDelay`.
- On macOS, when the system draws scrollers the legacy way (System Settings, Appearance, "Show scroll bars: Always", or "Automatically" with a mouse connected), the bar is always shown, 12 points wide on a light track, unless a `ScrollBar` sets `visibility` or `thickness`. The app follows the setting as it changes. The bar takes 12 points from the content on the scroll axis, as AppKit's and Chromium's classic scroll bars do: the content container is that much narrower (vertical) or shorter (horizontal), and the layout follows the setting as it changes. A scroll view with `showsVerticalScrollIndicator={false}` (or the horizontal prop) or `scrollEnabled={false}` keeps its full width. A `ScrollBar` child with a `thickness` prop reserves that thickness instead of 12. `RN_GPUI_SCROLLER_STYLE=legacy` or `overlay` forces the style on any platform, for tests. `showsVerticalScrollIndicator` and `showsHorizontalScrollIndicator` turn it off.
- `RefreshControl` shows progress but has no pull gesture.
