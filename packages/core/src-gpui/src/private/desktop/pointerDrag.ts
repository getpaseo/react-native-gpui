/**
 * Native pointer-drag capture for JS-driven drag and drop.
 *
 * Gives JavaScript parity with DOM `setPointerCapture`: calling
 * `PointerDrag.start` atomically subscribes to session events and starts native
 * capture, cancelling the active `Pressable` touch responder and competing
 * press interactions, suppressing hover enter/leave updates on crossed views,
 * and delivering window-coordinate move, release, and cancel events — including
 * while the cursor is outside the window bounds.
 *
 * @format
 */

import { DeviceEventEmitter } from 'react-native';
import NativeGpuiPointerDrag from '../specs/NativeGpuiPointerDrag';

const POINTER_DRAG_MOVE_EVENT = 'gpuiDesktop:pointerDragMove';
const POINTER_DRAG_UP_EVENT = 'gpuiDesktop:pointerDragUp';
const POINTER_DRAG_CANCEL_EVENT = 'gpuiDesktop:pointerDragCancel';

export type PointerDragCancelReason = 'escape' | 'blur' | 'lost' | 'replaced';

export interface PointerDragEvent {
  /** Monotonic positive session ID for this capture. */
  sessionId: number;
  /** Desktop window ID owning the capture (`1` for the main window). */
  windowId: number;
  /** React tag passed to `PointerDrag.start`, or `null` when omitted. */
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

export interface PointerDragStartOptions {
  /** React tag of the view starting the drag, when known. */
  tag?: number | null;
  /** Desktop window ID owning the press, when known. */
  windowId?: number;
}

export interface PointerDragHandle {
  readonly sessionId: number;
  /** Ends this capture session without emitting `onUp` or `onCancel`. */
  stop(): void;
}

function normalizeInt(
  value: number | null | undefined,
  min: number,
): number | undefined {
  return value != null && Number.isInteger(value) && value >= min
    ? value
    : undefined;
}

type BufferedEvent =
  | { kind: 'move'; event: PointerDragEvent }
  | { kind: 'up'; event: PointerDragEvent }
  | { kind: 'cancel'; event: PointerDragCancelEvent };

export const PointerDrag = {
  /**
   * Atomically subscribes to capture events and starts native pointer-drag
   * capture for an active primary-button press.
   *
   * Returns a handle whose `stop()` ends only this session without emitting
   * `onUp` or `onCancel`, or `null` when the native module is unavailable.
   * Listeners are attached before invoking native and auto-removed on `onUp`,
   * `onCancel`, or `handle.stop()`.
   */
  start(
    handlers: PointerDragHandlers,
    options?: PointerDragStartOptions,
  ): PointerDragHandle | null {
    if (NativeGpuiPointerDrag == null) {
      return null;
    }

    let sessionId: number | null = null;
    let active = true;
    const buffered: BufferedEvent[] = [];
    const subscriptions: Array<{ remove(): void }> = [];

    const cleanup = () => {
      if (!active) {
        return;
      }
      active = false;
      for (const subscription of subscriptions) {
        subscription.remove();
      }
      subscriptions.length = 0;
    };

    const deliver = (item: BufferedEvent) => {
      if (!active) {
        return;
      }
      if (sessionId === null) {
        buffered.push(item);
        return;
      }
      if (item.event.sessionId !== sessionId) {
        return;
      }
      if (item.kind === 'move') {
        handlers.onMove?.(item.event);
      } else if (item.kind === 'up') {
        cleanup();
        handlers.onUp?.(item.event);
      } else {
        cleanup();
        handlers.onCancel?.(item.event);
      }
    };

    subscriptions.push(
      DeviceEventEmitter.addListener(
        POINTER_DRAG_MOVE_EVENT,
        (event: PointerDragEvent) => deliver({ kind: 'move', event }),
      ),
      DeviceEventEmitter.addListener(
        POINTER_DRAG_UP_EVENT,
        (event: PointerDragEvent) => deliver({ kind: 'up', event }),
      ),
      DeviceEventEmitter.addListener(
        POINTER_DRAG_CANCEL_EVENT,
        (event: PointerDragCancelEvent) => deliver({ kind: 'cancel', event }),
      ),
    );

    const tag = normalizeInt(options?.tag, 0);
    const windowId = normalizeInt(options?.windowId, 1);

    let startedId: number;
    try {
      startedId = NativeGpuiPointerDrag.startPointerDrag(tag, windowId);
    } catch (error) {
      cleanup();
      throw error;
    }

    if (!Number.isInteger(startedId) || startedId < 1) {
      cleanup();
      return null;
    }

    sessionId = startedId;
    for (const item of buffered) {
      deliver(item);
    }
    buffered.length = 0;

    return {
      sessionId: startedId,
      stop() {
        if (!active) {
          return;
        }
        cleanup();
        NativeGpuiPointerDrag?.stopPointerDrag(startedId);
      },
    };
  },
};
