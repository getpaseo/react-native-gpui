/**
 * Unit tests for `PointerDrag` JS/TS bindings (`startPointerDrag`,
 * `stopPointerDrag`, `subscribePointerDrag`).
 *
 * @format
 */

import { beforeEach, describe, expect, test, vi } from 'vitest';

const { listeners, nativeMock } = vi.hoisted(() => ({
  listeners: new Map(),
  nativeMock: {
    startPointerDrag: vi.fn(),
    stopPointerDrag: vi.fn(),
  },
}));

vi.mock('react-native', () => ({
  DeviceEventEmitter: {
    addListener: (name, listener) => {
      const set = listeners.get(name) ?? new Set();
      set.add(listener);
      listeners.set(name, set);
      return { remove: () => set.delete(listener) };
    },
  },
  TurboModuleRegistry: {
    get: () => nativeMock,
    getEnforcing: () => nativeMock,
  },
}));

const emit = (name, payload) => {
  for (const listener of listeners.get(name) ?? []) {
    listener(payload);
  }
};

import {
  POINTER_DRAG_CANCEL_EVENT,
  POINTER_DRAG_MOVE_EVENT,
  POINTER_DRAG_UP_EVENT,
  PointerDrag,
  startPointerDrag,
  stopPointerDrag,
  subscribePointerDrag,
} from './src-gpui/src/private/desktop/pointerDrag';

beforeEach(() => {
  listeners.clear();
  nativeMock.startPointerDrag.mockReset();
  nativeMock.stopPointerDrag.mockReset();
});

describe('PointerDrag', () => {
  test('startPointerDrag normalizes tag and returns native sessionId', () => {
    nativeMock.startPointerDrag.mockReturnValue(7);

    expect(startPointerDrag(42)).toBe(7);
    expect(nativeMock.startPointerDrag).toHaveBeenLastCalledWith(42);

    expect(startPointerDrag(null)).toBe(7);
    expect(nativeMock.startPointerDrag).toHaveBeenLastCalledWith(undefined);

    expect(startPointerDrag(-1)).toBe(7);
    expect(nativeMock.startPointerDrag).toHaveBeenLastCalledWith(undefined);
  });

  test('stopPointerDrag forwards optional sessionId', () => {
    stopPointerDrag(7);
    expect(nativeMock.stopPointerDrag).toHaveBeenLastCalledWith(7);

    stopPointerDrag();
    expect(nativeMock.stopPointerDrag).toHaveBeenLastCalledWith(undefined);
  });

  test('subscribePointerDrag filters by sessionId and unsubscribes cleanly', () => {
    const onMove = vi.fn();
    const onUp = vi.fn();
    const onCancel = vi.fn();

    const sub = subscribePointerDrag({ onMove, onUp, onCancel }, 5);

    const base = {
      tag: 10,
      x: 100,
      y: 200,
      shiftKey: false,
      ctrlKey: false,
      altKey: false,
      metaKey: false,
    };

    emit(POINTER_DRAG_MOVE_EVENT, { ...base, sessionId: 4 });
    emit(POINTER_DRAG_MOVE_EVENT, { ...base, sessionId: 5 });
    emit(POINTER_DRAG_UP_EVENT, { ...base, sessionId: 5 });
    emit(POINTER_DRAG_CANCEL_EVENT, {
      ...base,
      sessionId: 5,
      reason: 'escape',
    });

    expect(onMove).toHaveBeenCalledTimes(1);
    expect(onMove).toHaveBeenCalledWith({ ...base, sessionId: 5 });
    expect(onUp).toHaveBeenCalledTimes(1);
    expect(onCancel).toHaveBeenCalledWith({
      ...base,
      sessionId: 5,
      reason: 'escape',
    });

    sub.remove();
    emit(POINTER_DRAG_MOVE_EVENT, { ...base, sessionId: 5 });
    expect(onMove).toHaveBeenCalledTimes(1);
    expect(PointerDrag.events).toEqual({
      move: POINTER_DRAG_MOVE_EVENT,
      up: POINTER_DRAG_UP_EVENT,
      cancel: POINTER_DRAG_CANCEL_EVENT,
    });
  });
});
