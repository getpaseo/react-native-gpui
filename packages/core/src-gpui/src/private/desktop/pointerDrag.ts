/**
 * Native pointer-drag capture for JS-driven drag and drop.
 *
 * Gives JavaScript parity with DOM `setPointerCapture`: calling
 * `startPointerDrag` cancels any active `Pressable` touch responder, suppresses
 * hover enter/leave updates on crossed views, and emits window-coordinate
 * pointer move, release, and cancel events on the dedicated
 * `gpuiDesktop:pointerDrag*` channel — including while the cursor is outside
 * the window bounds.
 *
 * @format
 */

import { DeviceEventEmitter } from 'react-native';
import NativeGpuiPointerDrag from '../specs/NativeGpuiPointerDrag';

export const POINTER_DRAG_MOVE_EVENT = 'gpuiDesktop:pointerDragMove' as const;
export const POINTER_DRAG_UP_EVENT = 'gpuiDesktop:pointerDragUp' as const;
export const POINTER_DRAG_CANCEL_EVENT =
  'gpuiDesktop:pointerDragCancel' as const;

export type PointerDragCancelReason = 'escape' | 'blur' | 'lost' | 'replaced';

export interface PointerDragEvent {
  /** Monotonic positive session ID returned by `startPointerDrag`. */
  sessionId: number;
  /** React tag passed to `startPointerDrag`, or `null` when omitted. */
  tag: number | null;
  /** Pointer X in window/surface coordinates (same space as `pageX` / `measureInWindow`). */
  x: number;
  /** Pointer Y in window/surface coordinates (same space as `pageY` / `measureInWindow`). */
  y: number;
  shiftKey: boolean;
  ctrlKey: boolean;
  altKey: boolean;
  metaKey: boolean;
}

export interface PointerDragCancelEvent extends PointerDragEvent {
  reason: PointerDragCancelReason;
}

export interface PointerDragHandlers {
  onMove?: (event: PointerDragEvent) => void;
  onUp?: (event: PointerDragEvent) => void;
  onCancel?: (event: PointerDragCancelEvent) => void;
}

export interface PointerDragSubscription {
  remove(): void;
}

/**
 * Starts native pointer-drag capture for an active primary-button press.
 *
 * Returns a positive monotonic session ID synchronously (`> 0`), or `0` when
 * the native `GpuiPointerDrag` module is unavailable.
 */
export function startPointerDrag(tag?: number | null): number {
  if (NativeGpuiPointerDrag == null) {
    return 0;
  }
  const normalizedTag =
    tag != null && Number.isInteger(tag) && tag >= 0 ? tag : undefined;
  return NativeGpuiPointerDrag.startPointerDrag(normalizedTag);
}

/**
 * Releases an active pointer-drag capture without emitting an up or cancel
 * event. Pass `sessionId` so a late cleanup cannot disrupt a newer drag.
 */
export function stopPointerDrag(sessionId?: number): void {
  NativeGpuiPointerDrag?.stopPointerDrag(sessionId);
}

/**
 * Subscribes to native pointer-drag capture events. When `sessionId` is
 * provided, only events matching that session are delivered.
 */
export function subscribePointerDrag(
  handlers: PointerDragHandlers,
  sessionId?: number,
): PointerDragSubscription {
  const subscriptions: Array<{ remove(): void }> = [];
  const matches = (event: PointerDragEvent) =>
    sessionId == null || event.sessionId === sessionId;

  if (handlers.onMove) {
    const onMove = handlers.onMove;
    subscriptions.push(
      DeviceEventEmitter.addListener(
        POINTER_DRAG_MOVE_EVENT,
        (event: PointerDragEvent) => {
          if (matches(event)) {
            onMove(event);
          }
        },
      ),
    );
  }

  if (handlers.onUp) {
    const onUp = handlers.onUp;
    subscriptions.push(
      DeviceEventEmitter.addListener(
        POINTER_DRAG_UP_EVENT,
        (event: PointerDragEvent) => {
          if (matches(event)) {
            onUp(event);
          }
        },
      ),
    );
  }

  if (handlers.onCancel) {
    const onCancel = handlers.onCancel;
    subscriptions.push(
      DeviceEventEmitter.addListener(
        POINTER_DRAG_CANCEL_EVENT,
        (event: PointerDragCancelEvent) => {
          if (matches(event)) {
            onCancel(event);
          }
        },
      ),
    );
  }

  return {
    remove() {
      for (const subscription of subscriptions) {
        subscription.remove();
      }
      subscriptions.length = 0;
    },
  };
}

export const PointerDrag = {
  start: startPointerDrag,
  stop: stopPointerDrag,
  subscribe: subscribePointerDrag,
  events: {
    move: POINTER_DRAG_MOVE_EVENT,
    up: POINTER_DRAG_UP_EVENT,
    cancel: POINTER_DRAG_CANCEL_EVENT,
  },
} as const;
