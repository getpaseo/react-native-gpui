/**
 * Unit tests for `PointerDrag` desktop bindings.
 *
 * @format
 */

import { beforeEach, describe, expect, test, vi } from 'vitest';

const MOVE_EVENT = 'gpuiDesktop:pointerDragMove';
const UP_EVENT = 'gpuiDesktop:pointerDragUp';
const CANCEL_EVENT = 'gpuiDesktop:pointerDragCancel';

const { listeners, nativeState } = vi.hoisted(() => ({
  listeners: new Map(),
  nativeState: {
    current: {
      startPointerDrag: vi.fn(),
      stopPointerDrag: vi.fn(),
    },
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
    get: () => nativeState.current,
    getEnforcing: () => nativeState.current,
  },
}));

const emit = (name, payload) => {
  for (const listener of [...(listeners.get(name) ?? [])]) {
    listener(payload);
  }
};

const listenerCount = () => {
  let total = 0;
  for (const set of listeners.values()) {
    total += set.size;
  }
  return total;
};

import { PointerDrag } from './src-gpui/src/private/desktop/pointerDrag';

beforeEach(() => {
  listeners.clear();
  nativeState.current.startPointerDrag.mockReset();
  nativeState.current.stopPointerDrag.mockReset();
});

const baseEvent = {
  windowId: 1,
  tag: 10,
  x: 100,
  y: 200,
  shiftKey: false,
  ctrlKey: false,
  altKey: false,
  metaKey: false,
};

describe('PointerDrag', () => {
  test('returns null and registers no listeners when native module is unavailable', async () => {
    vi.resetModules();
    const saved = nativeState.current;
    nativeState.current = null;
    try {
      const mod = await import('./src-gpui/src/private/desktop/pointerDrag');
      expect(mod.PointerDrag.start({ onMove: vi.fn() }, { tag: 10 })).toBe(
        null,
      );
      expect(listenerCount()).toBe(0);
    } finally {
      nativeState.current = saved;
    }
  });

  test('normalizes tag and windowId, filters by sessionId, and auto-cleans up on up', () => {
    nativeState.current.startPointerDrag.mockReturnValue(5);
    const onMove = vi.fn();
    const onUp = vi.fn();
    const onCancel = vi.fn();

    const handle = PointerDrag.start(
      { onMove, onUp, onCancel },
      { tag: 42, windowId: 2 },
    );
    expect(handle?.sessionId).toBe(5);
    expect(nativeState.current.startPointerDrag).toHaveBeenCalledWith(42, 2);
    expect(listenerCount()).toBe(3);

    emit(MOVE_EVENT, { ...baseEvent, sessionId: 4 });
    emit(MOVE_EVENT, { ...baseEvent, sessionId: 5, windowId: 2 });
    emit(UP_EVENT, { ...baseEvent, sessionId: 5, windowId: 2 });
    emit(MOVE_EVENT, { ...baseEvent, sessionId: 5, windowId: 2 });

    expect(onMove).toHaveBeenCalledTimes(1);
    expect(onMove).toHaveBeenCalledWith({
      ...baseEvent,
      sessionId: 5,
      windowId: 2,
    });
    expect(onUp).toHaveBeenCalledTimes(1);
    expect(onCancel).not.toHaveBeenCalled();
    expect(listenerCount()).toBe(0);

    // Stopping after terminal up is a no-op.
    handle?.stop();
    expect(nativeState.current.stopPointerDrag).not.toHaveBeenCalled();
  });

  test('attaches listeners before native start so immediate cancel is never missed and auto-cleans up', () => {
    nativeState.current.startPointerDrag.mockImplementation(() => {
      emit(CANCEL_EVENT, {
        ...baseEvent,
        sessionId: 9,
        reason: 'lost',
      });
      return 9;
    });
    const onCancel = vi.fn();

    const handle = PointerDrag.start({ onCancel }, { tag: -1, windowId: 0 });
    expect(handle?.sessionId).toBe(9);
    expect(nativeState.current.startPointerDrag).toHaveBeenCalledWith(
      undefined,
      undefined,
    );
    expect(onCancel).toHaveBeenCalledTimes(1);
    expect(onCancel).toHaveBeenCalledWith({
      ...baseEvent,
      sessionId: 9,
      reason: 'lost',
    });
    expect(listenerCount()).toBe(0);
  });

  test('handle.stop() cleans up listeners immediately and calls stopPointerDrag once with sessionId', () => {
    nativeState.current.startPointerDrag.mockReturnValue(12);
    const onMove = vi.fn();
    const onCancel = vi.fn();

    const handle = PointerDrag.start({ onMove, onCancel });
    expect(listenerCount()).toBe(3);

    handle?.stop();
    handle?.stop();

    expect(nativeState.current.stopPointerDrag).toHaveBeenCalledTimes(1);
    expect(nativeState.current.stopPointerDrag).toHaveBeenCalledWith(12);
    expect(listenerCount()).toBe(0);

    emit(MOVE_EVENT, { ...baseEvent, sessionId: 12 });
    emit(CANCEL_EVENT, { ...baseEvent, sessionId: 12, reason: 'blur' });
    expect(onMove).not.toHaveBeenCalled();
    expect(onCancel).not.toHaveBeenCalled();
  });
});
