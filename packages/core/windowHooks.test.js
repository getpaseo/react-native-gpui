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
const windowSetTabNavigationSuppressed = vi.fn(async () => undefined);
const windowSetKeyActivationSuppressed = vi.fn(async () => undefined);
const windowSaveFocusSync = vi.fn(() => null);
const windowRestoreFocus = vi.fn(async () => false);
const windowBlurFocus = vi.fn(async () => undefined);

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
    windowSetTabNavigationSuppressed: (...args) =>
      windowSetTabNavigationSuppressed(...args),
    windowSetKeyActivationSuppressed: (...args) =>
      windowSetKeyActivationSuppressed(...args),
    windowSaveFocusSync: (...args) => windowSaveFocusSync(...args),
    windowRestoreFocus: (...args) => windowRestoreFocus(...args),
    windowBlurFocus: (...args) => windowBlurFocus(...args),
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
  windowSetTabNavigationSuppressed.mockClear();
  windowSetKeyActivationSuppressed.mockClear();
  windowSaveFocusSync.mockReset();
  windowSaveFocusSync.mockReturnValue(null);
  windowRestoreFocus.mockReset();
  windowRestoreFocus.mockResolvedValue(false);
  windowBlurFocus.mockClear();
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

describe('DesktopWindow.suppressTabNavigation', () => {
  test('is a no-op when neither tab nor shiftTab is requested', () => {
    const win = new DesktopWindow(10);
    const sub = win.suppressTabNavigation({});
    sub.remove();
    expect(windowSetTabNavigationSuppressed).not.toHaveBeenCalled();
  });

  test('ref-counts overlapping subscriptions and makes remove idempotent', () => {
    const win = new DesktopWindow(11);
    const a = win.suppressTabNavigation({ tab: true });
    expect(windowSetTabNavigationSuppressed).toHaveBeenLastCalledWith(
      11,
      true,
      false,
    );
    expect(windowSetTabNavigationSuppressed).toHaveBeenCalledTimes(1);

    const b = win.suppressTabNavigation({ tab: true, shiftTab: true });
    expect(windowSetTabNavigationSuppressed).toHaveBeenLastCalledWith(
      11,
      true,
      true,
    );
    expect(windowSetTabNavigationSuppressed).toHaveBeenCalledTimes(2);

    // Removing a leaves b's tab and shiftTab active -> no native call.
    a.remove();
    expect(windowSetTabNavigationSuppressed).toHaveBeenCalledTimes(2);
    // Calling remove() a second time is idempotent and does not decrement b.
    a.remove();
    expect(windowSetTabNavigationSuppressed).toHaveBeenCalledTimes(2);

    const c = win.suppressTabNavigation({ shiftTab: true });
    expect(windowSetTabNavigationSuppressed).toHaveBeenCalledTimes(2);

    // Removing b drops tab to 0 while shiftTab stays active via c.
    b.remove();
    expect(windowSetTabNavigationSuppressed).toHaveBeenLastCalledWith(
      11,
      false,
      true,
    );
    expect(windowSetTabNavigationSuppressed).toHaveBeenCalledTimes(3);

    // Removing c restores both to false.
    c.remove();
    expect(windowSetTabNavigationSuppressed).toHaveBeenLastCalledWith(
      11,
      false,
      false,
    );
    expect(windowSetTabNavigationSuppressed).toHaveBeenCalledTimes(4);
  });

  test('tracks suppression counts independently per window', () => {
    const win1 = new DesktopWindow(21);
    const win2 = new DesktopWindow(22);

    const s1 = win1.suppressTabNavigation({ tab: true });
    const s2 = win2.suppressTabNavigation({ tab: true });
    expect(windowSetTabNavigationSuppressed).toHaveBeenNthCalledWith(
      1,
      21,
      true,
      false,
    );
    expect(windowSetTabNavigationSuppressed).toHaveBeenNthCalledWith(
      2,
      22,
      true,
      false,
    );

    s1.remove();
    expect(windowSetTabNavigationSuppressed).toHaveBeenNthCalledWith(
      3,
      21,
      false,
      false,
    );
    expect(windowSetTabNavigationSuppressed).toHaveBeenCalledTimes(3);

    s2.remove();
    expect(windowSetTabNavigationSuppressed).toHaveBeenNthCalledWith(
      4,
      22,
      false,
      false,
    );
  });
});

describe('DesktopWindow.suppressKeyActivation', () => {
  test('is a no-op when neither enter nor space is requested', () => {
    const win = new DesktopWindow(30);
    const sub = win.suppressKeyActivation({});
    sub.remove();
    expect(windowSetKeyActivationSuppressed).not.toHaveBeenCalled();
  });

  test('ref-counts overlapping subscriptions and makes remove idempotent', () => {
    const win = new DesktopWindow(31);
    const a = win.suppressKeyActivation({ enter: true });
    expect(windowSetKeyActivationSuppressed).toHaveBeenLastCalledWith(
      31,
      true,
      false,
    );
    expect(windowSetKeyActivationSuppressed).toHaveBeenCalledTimes(1);

    const b = win.suppressKeyActivation({ enter: true, space: true });
    expect(windowSetKeyActivationSuppressed).toHaveBeenLastCalledWith(
      31,
      true,
      true,
    );
    expect(windowSetKeyActivationSuppressed).toHaveBeenCalledTimes(2);

    a.remove();
    expect(windowSetKeyActivationSuppressed).toHaveBeenCalledTimes(2);
    a.remove();
    expect(windowSetKeyActivationSuppressed).toHaveBeenCalledTimes(2);

    const c = win.suppressKeyActivation({ space: true });
    expect(windowSetKeyActivationSuppressed).toHaveBeenCalledTimes(2);

    b.remove();
    expect(windowSetKeyActivationSuppressed).toHaveBeenLastCalledWith(
      31,
      false,
      true,
    );
    expect(windowSetKeyActivationSuppressed).toHaveBeenCalledTimes(3);

    c.remove();
    expect(windowSetKeyActivationSuppressed).toHaveBeenLastCalledWith(
      31,
      false,
      false,
    );
    expect(windowSetKeyActivationSuppressed).toHaveBeenCalledTimes(4);
  });

  test('tracks key activation suppression counts independently per window', () => {
    const win1 = new DesktopWindow(41);
    const win2 = new DesktopWindow(42);

    const s1 = win1.suppressKeyActivation({ enter: true });
    const s2 = win2.suppressKeyActivation({ space: true });
    expect(windowSetKeyActivationSuppressed).toHaveBeenNthCalledWith(
      1,
      41,
      true,
      false,
    );
    expect(windowSetKeyActivationSuppressed).toHaveBeenNthCalledWith(
      2,
      42,
      false,
      true,
    );

    s1.remove();
    expect(windowSetKeyActivationSuppressed).toHaveBeenNthCalledWith(
      3,
      41,
      false,
      false,
    );
    s2.remove();
    expect(windowSetKeyActivationSuppressed).toHaveBeenNthCalledWith(
      4,
      42,
      false,
      false,
    );
  });
});

describe('DesktopWindow focus save/restore and blur', () => {
  test('saves focus synchronously and restores the captured target', async () => {
    windowSaveFocusSync.mockReturnValue({
      tag: 42,
      instanceId: 7,
      focusVisible: true,
    });
    windowRestoreFocus.mockResolvedValue(true);

    const win = new DesktopWindow(50);
    const saved = win.saveFocus();
    expect(windowSaveFocusSync).toHaveBeenCalledWith(50);
    expect(saved.hasTarget).toBe(true);

    await expect(saved.restore()).resolves.toBe(true);
    expect(windowRestoreFocus).toHaveBeenCalledWith(50, 42, 7, true);
  });

  test('returns an empty SavedFocus handle when nothing is focused', async () => {
    windowSaveFocusSync.mockReturnValue(null);

    const win = new DesktopWindow(51);
    const saved = win.saveFocus();
    expect(saved.hasTarget).toBe(false);
    await expect(saved.restore()).resolves.toBe(false);
    expect(windowRestoreFocus).not.toHaveBeenCalled();
  });

  test('blurFocus delegates to windowBlurFocus', async () => {
    const win = new DesktopWindow(52);
    await win.blurFocus();
    expect(windowBlurFocus).toHaveBeenCalledWith(52);
  });
});
