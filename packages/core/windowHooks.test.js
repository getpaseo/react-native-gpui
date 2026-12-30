/**
 * `useWindowState` and `useWindowFocus` against a fake module and a minimal hook
 * runner: there is no React renderer in the unit-test environment, so the two
 * hooks run inside a harness that implements `useState` and `useEffect`.
 *
 * @format
 */

import { beforeEach, describe, expect, test, vi } from 'vitest';

const listeners = new Map();
const state = { value: null };
const windowAddKeySuppression = vi.fn(async () => undefined);
const windowRemoveKeySuppression = vi.fn(async () => undefined);
const windowSaveFocusSync = vi.fn(() => ({
  hasTarget: false,
  tag: 0,
  instanceId: 0,
  focusVisible: false,
  claimId: 0,
}));
const windowDiscardSavedFocusSync = vi.fn(() => undefined);
const windowRestoreFocus = vi.fn(async () => false);

vi.mock('react-native', () => ({
  DeviceEventEmitter: {
    addListener: (name, listener) => {
      const set = listeners.get(name) ?? new Set();
      set.add(listener);
      listeners.set(name, set);
      return { remove: () => set.delete(listener) };
    },
  },
  TurboModuleRegistry: { getEnforcing: () => ({}), get: () => ({}) },
  AppRegistry: {},
}));

vi.mock('./src-gpui/src/private/specs/NativeGpuiWindows', () => ({
  default: {
    windowGetStateSync: () => state.value,
    windowAddKeySuppression: (...args) => windowAddKeySuppression(...args),
    windowRemoveKeySuppression: (...args) =>
      windowRemoveKeySuppression(...args),
    windowSaveFocusSync: (...args) => windowSaveFocusSync(...args),
    windowDiscardSavedFocusSync: (...args) =>
      windowDiscardSavedFocusSync(...args),
    windowRestoreFocus: (...args) => windowRestoreFocus(...args),
  },
}));

vi.mock('./src-gpui/src/private/desktop/windowContext', () => ({
  useDesktopWindowId: () => 1,
}));

vi.mock('./src-gpui/src/private/desktop/index', () => ({
  nativeRequest: async (_name, run) =>
    run(mod => {
      if (!mod) throw new Error('missing');
      return mod;
    }),
}));

// A hook runner: slots persist across renders, effects run after a render.
let slots;
let cursor;
let effects;
let rerender;
vi.mock('react', () => ({
  useState: initial => {
    const index = cursor++;
    if (!(index in slots)) {
      slots[index] = typeof initial === 'function' ? initial() : initial;
    }
    return [
      slots[index],
      value => {
        slots[index] =
          typeof value === 'function' ? value(slots[index]) : value;
        rerender();
      },
    ];
  },
  useRef: initial => {
    const index = cursor++;
    if (!(index in slots)) slots[index] = { current: initial };
    return slots[index];
  },
  useEffect: (effect, deps) => {
    const index = cursor++;
    const previous = slots[index];
    if (!previous || deps.some((dep, i) => dep !== previous.deps[i])) {
      previous?.cleanup?.();
      effects.push(() => {
        slots[index] = { deps };
        slots[index].cleanup = effect();
      });
    }
  },
  createContext: () => ({}),
  useContext: () => 1,
}));

function mount(hook) {
  slots = {};
  effects = [];
  let result;
  const render = () => {
    cursor = 0;
    result = hook();
    const pending = effects;
    effects = [];
    pending.forEach(run => run());
  };
  rerender = render;
  render();
  return {
    get current() {
      return result;
    },
    unmount: () => Object.values(slots).forEach(slot => slot?.cleanup?.()),
  };
}

function emit(name, payload) {
  listeners.get(name)?.forEach(listener => listener(payload));
}

const windowState = overrides => ({
  windowId: 1,
  bounds: { x: 0, y: 0, width: 800, height: 600 },
  isMaximized: false,
  isFullscreen: false,
  isFocused: true,
  isMinimized: false,
  scaleFactor: 2,
  topInset: 0,
  ...overrides,
});

let DesktopWindow;
let useWindowState;
let useWindowFocus;

beforeEach(async () => {
  listeners.clear();
  windowAddKeySuppression.mockClear();
  windowRemoveKeySuppression.mockClear();
  windowSaveFocusSync.mockReset();
  windowSaveFocusSync.mockReturnValue({
    hasTarget: false,
    tag: 0,
    instanceId: 0,
    focusVisible: false,
    claimId: 0,
  });
  windowDiscardSavedFocusSync.mockClear();
  windowRestoreFocus.mockReset();
  windowRestoreFocus.mockResolvedValue(false);
  state.value = windowState();
  ({ DesktopWindow, useWindowState, useWindowFocus } =
    await import('./src-gpui/src/private/desktop/windows'));
});

describe('useWindowState', () => {
  test('has real values on the first render', () => {
    const hook = mount(() => useWindowState());
    expect(hook.current.bounds.width).toBe(800);
  });

  test('updates on resize and stops listening on unmount', () => {
    const hook = mount(() => useWindowState());
    state.value = windowState({
      bounds: { x: 0, y: 0, width: 400, height: 300 },
    });
    emit('gpuiDesktop:windowResize', { windowId: 1 });
    expect(hook.current.bounds.width).toBe(400);
    hook.unmount();
    expect(listeners.get('gpuiDesktop:windowResize').size).toBe(0);
  });

  test('ignores events for another window', () => {
    const hook = mount(() => useWindowState());
    state.value = windowState({ isMaximized: true });
    emit('gpuiDesktop:windowStateChange', { windowId: 2 });
    expect(hook.current.isMaximized).toBe(false);
  });
});

describe('useWindowFocus', () => {
  test('follows focus and blur and ignores moves', () => {
    const hook = mount(() => useWindowFocus());
    expect(hook.current).toBe(true);
    emit('gpuiDesktop:windowBlur', { windowId: 1 });
    expect(hook.current).toBe(false);
    emit('gpuiDesktop:windowFocus', { windowId: 1 });
    expect(hook.current).toBe(true);
    expect(listeners.get('gpuiDesktop:windowMove')?.size ?? 0).toBe(0);
  });
});

describe('DesktopWindow key suppression', () => {
  test('is a no-op when no keys are requested', () => {
    const win = new DesktopWindow(10);
    const s1 = win.suppressTabNavigation({});
    const s2 = win.suppressKeyActivation({});
    s1.remove();
    s2.remove();
    expect(windowAddKeySuppression).not.toHaveBeenCalled();
    expect(windowRemoveKeySuppression).not.toHaveBeenCalled();
  });

  test('allocates unique Rust-owned tokens per subscription and makes remove idempotent', () => {
    const win = new DesktopWindow(11);
    const tabSub = win.suppressTabNavigation({ tab: true });
    const enterSub = win.suppressKeyActivation({ enter: true, space: true });

    expect(windowAddKeySuppression).toHaveBeenCalledTimes(2);
    const [tabWin, tabToken, tab, shiftTab, tabEnter, tabSpace] =
      windowAddKeySuppression.mock.calls[0];
    expect(tabWin).toBe(11);
    expect(tab).toBe(true);
    expect(shiftTab).toBe(false);
    expect(tabEnter).toBe(false);
    expect(tabSpace).toBe(false);

    const [actWin, actToken, actTab, actShiftTab, actEnter, actSpace] =
      windowAddKeySuppression.mock.calls[1];
    expect(actWin).toBe(11);
    expect(actToken).not.toBe(tabToken);
    expect(actTab).toBe(false);
    expect(actShiftTab).toBe(false);
    expect(actEnter).toBe(true);
    expect(actSpace).toBe(true);

    tabSub.remove();
    tabSub.remove();
    expect(windowRemoveKeySuppression).toHaveBeenCalledTimes(1);
    expect(windowRemoveKeySuppression).toHaveBeenLastCalledWith(11, tabToken);

    enterSub.remove();
    expect(windowRemoveKeySuppression).toHaveBeenCalledTimes(2);
    expect(windowRemoveKeySuppression).toHaveBeenLastCalledWith(11, actToken);
  });

  test('scopes suppression tokens to their own window id', () => {
    const win1 = new DesktopWindow(21);
    const win2 = new DesktopWindow(22);

    const s1 = win1.suppressTabNavigation({ shiftTab: true });
    const s2 = win2.suppressKeyActivation({ space: true });
    const t1 = windowAddKeySuppression.mock.calls[0][1];
    const t2 = windowAddKeySuppression.mock.calls[1][1];
    expect(windowAddKeySuppression).toHaveBeenNthCalledWith(
      1,
      21,
      t1,
      false,
      true,
      false,
      false,
    );
    expect(windowAddKeySuppression).toHaveBeenNthCalledWith(
      2,
      22,
      t2,
      false,
      false,
      false,
      true,
    );

    s1.remove();
    s2.remove();
    expect(windowRemoveKeySuppression).toHaveBeenNthCalledWith(1, 21, t1);
    expect(windowRemoveKeySuppression).toHaveBeenNthCalledWith(2, 22, t2);
  });
});

describe('DesktopWindow.saveFocus', () => {
  test('saves focus synchronously, restores the captured target, and supports modal ownership claims', async () => {
    windowSaveFocusSync.mockReturnValue({
      hasTarget: true,
      tag: 42,
      instanceId: 7,
      focusVisible: true,
      claimId: 9,
    });
    windowRestoreFocus.mockResolvedValue(true);

    const win = new DesktopWindow(50);
    const saved = win.saveFocus({ takeModalRestore: true });
    expect(windowSaveFocusSync).toHaveBeenCalledWith(50, true);
    expect(saved.hasTarget).toBe(true);

    await expect(saved.restore()).resolves.toBe(true);
    expect(windowRestoreFocus).toHaveBeenCalledWith(50, 42, 7, true, 9);
    // Subsequent discard after restore is a no-op.
    saved.discard();
    expect(windowDiscardSavedFocusSync).not.toHaveBeenCalled();
  });

  test('discard releases a pending modal-restore claim idempotently', () => {
    windowSaveFocusSync.mockReturnValue({
      hasTarget: false,
      tag: 0,
      instanceId: 0,
      focusVisible: false,
      claimId: 12,
    });

    const win = new DesktopWindow(51);
    const saved = win.saveFocus({ takeModalRestore: true });
    expect(saved.hasTarget).toBe(false);
    saved.discard();
    saved.discard();
    expect(windowDiscardSavedFocusSync).toHaveBeenCalledTimes(1);
    expect(windowDiscardSavedFocusSync).toHaveBeenCalledWith(51, 12);
  });

  test('returns an empty SavedFocus handle when nothing is focused', async () => {
    const win = new DesktopWindow(52);
    const saved = win.saveFocus();
    expect(windowSaveFocusSync).toHaveBeenCalledWith(52, false);
    expect(saved.hasTarget).toBe(false);
    await expect(saved.restore()).resolves.toBe(false);
    expect(windowRestoreFocus).not.toHaveBeenCalled();
    expect(windowDiscardSavedFocusSync).not.toHaveBeenCalled();
  });
});
