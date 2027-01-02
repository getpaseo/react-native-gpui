/**
 * Unit tests for desktop `Pressable` (`focused` alongside `pressed` and
 * `hovered`) and desktop `View` (`tabIndex` forwarding).
 *
 * `Pressable.desktop.js` and `View.desktop.js` import their upstream sibling
 * modules via relative paths (`./Pressable`, `./ViewNativeComponent`), which
 * Metro rewrites to `react-native`'s originals while Vitest's `.desktop.js`
 * extension priority would resolve back to the desktop override. Loading them
 * through a small CommonJS module loader lets us test the real component code
 * against minimal fake React/host implementations.
 *
 * @format
 */

import { readFileSync } from 'node:fs';
import { createRequire } from 'node:module';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import { runInNewContext } from 'node:vm';
import { transformSync } from 'esbuild';
import { beforeEach, describe, expect, test, vi } from 'vitest';

const coreDir = path.dirname(fileURLToPath(import.meta.url));
const localRequire = createRequire(import.meta.url);

// Minimal synchronous hook runner supporting forwardRef/memo components.
let slots;
let cursor;
let insertionEffects;
let currentRender;
let textAncestorValue = false;

const fakeReact = {
  forwardRef: render => render,
  memo: comp => comp,
  use: () => textAncestorValue,
  useState: initial => {
    const index = cursor++;
    if (!(index in slots)) {
      slots[index] = typeof initial === 'function' ? initial() : initial;
    }
    return [
      slots[index],
      value => {
        const next = typeof value === 'function' ? value(slots[index]) : value;
        if (!Object.is(slots[index], next)) {
          slots[index] = next;
          currentRender();
        }
      },
    ];
  },
  useRef: initial => {
    const index = cursor++;
    if (!(index in slots)) slots[index] = { current: initial };
    return slots[index];
  },
  useCallback: fn => fn,
  useInsertionEffect: (effect, deps) => {
    const index = cursor++;
    const previous = slots[index];
    if (!previous || !deps || deps.some((dep, i) => dep !== previous.deps[i])) {
      previous?.cleanup?.();
      insertionEffects.push(() => {
        slots[index] = { deps };
        slots[index].cleanup = effect();
      });
    }
  },
  createElement: (type, props, ...children) => {
    const mergedProps =
      children.length === 0
        ? props
        : children.length === 1
          ? { ...props, children: children[0] }
          : { ...props, children };
    if (typeof type === 'function') {
      return type(mergedProps ?? {}, mergedProps?.ref ?? null);
    }
    return { type, props: mergedProps };
  },
};

function loadDesktopModule(relativePath, mocks) {
  const filename = path.join(coreDir, relativePath);
  const source = readFileSync(filename, 'utf8');
  const { code } = transformSync(source, {
    loader: 'jsx',
    format: 'cjs',
    jsx: 'transform',
    jsxFactory: 'React.createElement',
    jsxFragment: 'React.Fragment',
    sourcefile: filename,
  });
  const mod = { exports: {} };
  const customRequire = id => {
    if (id === 'react') {
      return { default: fakeReact, ...fakeReact, __esModule: true };
    }
    if (Object.prototype.hasOwnProperty.call(mocks, id)) {
      return mocks[id];
    }
    return localRequire(id);
  };
  runInNewContext(
    code,
    {
      require: customRequire,
      module: mod,
      exports: mod.exports,
      setTimeout,
      clearTimeout,
    },
    { filename },
  );
  return mod.exports.default ?? mod.exports;
}

function mountComponent(Component, initialProps) {
  slots = {};
  insertionEffects = [];
  let props = initialProps;
  let tree;
  const render = () => {
    cursor = 0;
    tree = Component(props, null);
    const pending = insertionEffects;
    insertionEffects = [];
    pending.forEach(run => run());
  };
  currentRender = render;
  render();
  return {
    get tree() {
      return tree;
    },
    rerender(nextProps) {
      props = nextProps;
      render();
    },
    unmount() {
      Object.values(slots).forEach(slot => slot?.cleanup?.());
    },
  };
}

let lastNativePressableProps = null;
let lastNativeViewProps = null;
let Pressable;

beforeEach(() => {
  lastNativePressableProps = null;
  lastNativeViewProps = null;
  textAncestorValue = false;
  Pressable = loadDesktopModule(
    'src-gpui/Libraries/Components/Pressable/Pressable.desktop.js',
    {
      './Pressable': {
        __esModule: true,
        default: function FakeNativePressable(props) {
          lastNativePressableProps = props;
          return {
            type: 'NativePressable',
            props,
            styleResult:
              typeof props.style === 'function'
                ? props.style({ pressed: false })
                : props.style,
            childrenResult:
              typeof props.children === 'function'
                ? props.children({ pressed: false })
                : props.children,
          };
        },
      },
    },
  );
});

describe('Pressable.desktop', () => {
  test('exposes focused alongside pressed and hovered in style and children render props', () => {
    const seenStyleStates = [];
    const seenChildStates = [];
    const mounted = mountComponent(Pressable, {
      style: state => {
        seenStyleStates.push(state);
        return { opacity: state.focused ? 1 : 0.5 };
      },
      children: state => {
        seenChildStates.push(state);
        return state.focused ? 'focused' : 'idle';
      },
    });

    expect(seenStyleStates.at(-1)).toEqual({
      pressed: false,
      hovered: false,
      focused: false,
    });
    expect(seenChildStates.at(-1)).toEqual({
      pressed: false,
      hovered: false,
      focused: false,
    });

    const node = { id: 'btn' };
    lastNativePressableProps.onFocus({
      target: node,
      currentTarget: node,
      nativeEvent: { target: 1, focusVisible: true },
    });

    expect(seenStyleStates.at(-1)).toEqual({
      pressed: false,
      hovered: false,
      focused: true,
    });
    expect(seenChildStates.at(-1)).toEqual({
      pressed: false,
      hovered: false,
      focused: true,
    });

    lastNativePressableProps.onBlur({
      target: node,
      currentTarget: node,
      nativeEvent: { target: 1 },
    });

    expect(seenStyleStates.at(-1)).toEqual({
      pressed: false,
      hovered: false,
      focused: false,
    });
    expect(seenChildStates.at(-1)).toEqual({
      pressed: false,
      hovered: false,
      focused: false,
    });

    mounted.unmount();
  });

  test('forwards onFocus/onBlur including focusVisible even when caller throws', () => {
    const onFocus = vi.fn(() => {
      throw new Error('focus boom');
    });
    const onBlur = vi.fn(() => {
      throw new Error('blur boom');
    });
    const states = [];
    const mounted = mountComponent(Pressable, {
      onFocus,
      onBlur,
      style: state => {
        states.push(state);
        return {};
      },
    });

    const node = { id: 'btn' };
    const focusEvent = {
      target: node,
      currentTarget: node,
      nativeEvent: { target: 1, focusVisible: true },
    };
    expect(() => lastNativePressableProps.onFocus(focusEvent)).toThrow(
      'focus boom',
    );
    expect(onFocus).toHaveBeenCalledWith(focusEvent);
    expect(states.at(-1).focused).toBe(true);

    const blurEvent = {
      target: node,
      currentTarget: node,
      nativeEvent: { target: 1 },
    };
    expect(() => lastNativePressableProps.onBlur(blurEvent)).toThrow(
      'blur boom',
    );
    expect(onBlur).toHaveBeenCalledWith(blurEvent);
    expect(states.at(-1).focused).toBe(false);

    mounted.unmount();
  });

  test('clears focused when disabled and ignores bubbled child focus events', () => {
    const states = [];
    const onFocus = vi.fn();
    const mounted = mountComponent(Pressable, {
      disabled: false,
      onFocus,
      style: state => {
        states.push(state);
        return {};
      },
    });

    const parent = { id: 'parent' };
    const child = { id: 'child' };
    // Bubbled focus from a descendant must forward to onFocus but not mark parent focused.
    lastNativePressableProps.onFocus({
      target: child,
      currentTarget: parent,
      nativeEvent: { target: 2, focusVisible: true },
    });
    expect(onFocus).toHaveBeenCalledTimes(1);
    expect(states.at(-1).focused).toBe(false);

    // Null or targetless synthetic events must not flip focused state.
    lastNativePressableProps.onFocus(undefined);
    expect(states.at(-1).focused).toBe(false);
    lastNativePressableProps.onFocus({ nativeEvent: {} });
    expect(states.at(-1).focused).toBe(false);

    // Direct focus sets focused, and disabled suppresses it.
    lastNativePressableProps.onFocus({
      target: parent,
      currentTarget: parent,
      nativeEvent: { target: 1, focusVisible: false },
    });
    expect(states.at(-1).focused).toBe(true);

    // Null or targetless blur events must not clear focused state.
    lastNativePressableProps.onBlur(undefined);
    expect(states.at(-1).focused).toBe(true);
    lastNativePressableProps.onBlur({ nativeEvent: {} });
    expect(states.at(-1).focused).toBe(true);

    mounted.rerender({
      disabled: true,
      onFocus,
      style: state => {
        states.push(state);
        return {};
      },
    });
    expect(states.at(-1).focused).toBe(false);

    mounted.unmount();
  });
});

describe('View.desktop tabIndex forwarding', () => {
  test('preserves tabIndex={-1} and tabIndex={0} without clobbering focusable', () => {
    const View = loadDesktopModule(
      'src-gpui/Libraries/Components/View/View.desktop.js',
      {
        './ViewNativeComponent': {
          __esModule: true,
          default: function FakeViewNativeComponent(props) {
            lastNativeViewProps = props;
            return { type: 'RCTView', props };
          },
        },
        '../../Text/TextAncestorContext': {
          __esModule: true,
          default: function FakeTextAncestorContext(props) {
            return props.children;
          },
        },
      },
    );

    mountComponent(View, { tabIndex: -1 });
    expect(lastNativeViewProps.tabIndex).toBe(-1);
    expect(lastNativeViewProps.focusable).toBeUndefined();

    mountComponent(View, { tabIndex: 0 });
    expect(lastNativeViewProps.tabIndex).toBe(0);
    expect(lastNativeViewProps.focusable).toBeUndefined();

    mountComponent(View, { focusable: false });
    expect(lastNativeViewProps.tabIndex).toBeUndefined();
    expect(lastNativeViewProps.focusable).toBe(false);
  });

  test('maps aria-modal to accessibilityViewIsModal', () => {
    const View = loadDesktopModule(
      'src-gpui/Libraries/Components/View/View.desktop.js',
      {
        './ViewNativeComponent': {
          __esModule: true,
          default: function FakeViewNativeComponent(props) {
            lastNativeViewProps = props;
            return { type: 'RCTView', props };
          },
        },
        '../../Text/TextAncestorContext': {
          __esModule: true,
          default: function FakeTextAncestorContext(props) {
            return props.children;
          },
        },
      },
    );

    mountComponent(View, { 'aria-modal': true });
    expect(lastNativeViewProps.accessibilityViewIsModal).toBe(true);
    expect(lastNativeViewProps['aria-modal']).toBeUndefined();

    mountComponent(View, {
      'aria-modal': false,
      accessibilityViewIsModal: true,
    });
    expect(lastNativeViewProps.accessibilityViewIsModal).toBe(false);
    expect(lastNativeViewProps['aria-modal']).toBeUndefined();

    mountComponent(View, { accessibilityViewIsModal: true });
    expect(lastNativeViewProps.accessibilityViewIsModal).toBe(true);

    mountComponent(View, {
      'aria-modal': null,
      accessibilityViewIsModal: true,
    });
    expect(lastNativeViewProps.accessibilityViewIsModal).toBe(true);
    expect(lastNativeViewProps['aria-modal']).toBeUndefined();
  });
});
