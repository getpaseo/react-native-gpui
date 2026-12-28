import path from 'node:path';
import { PNG } from 'pngjs';
import { afterAll, beforeAll, expect, test } from 'vitest';
import {
  launchApp,
  expect as desktopExpect,
  type DesktopApp,
} from '@react-native-gpui/testing';

let app: DesktopApp;

beforeAll(async () => {
  app = await launchApp({
    bundle: path.resolve(
      'packages/rn-gpui-tester/desktop/build/test-e2e.bundle',
    ),
    env: {
      RN_GPUI_MODULE: 'RNGPUITester--outline-radius',
      RN_GPUI_DEV_PORT: '1',
      RN_GPUI_TEST_FAKE_NATIVE_UI: '1',
    },
    disableAnimations: true,
    offscreen: true,
  });
  await app.setWindowSize(1024, 768);
  await desktopExpect(app.getByTestId('outline-square')).toBeVisible();
});

afterAll(() => app?.close());

async function pixel(id: string, x: number, y: number) {
  const image = PNG.sync.read(await app.getByTestId(id).screenshot());
  const scale = image.width / 100;
  const o = (Math.floor(y * scale) * image.width + Math.floor(x * scale)) * 4;
  return [image.data[o], image.data[o + 1], image.data[o + 2]] as const;
}

async function red(id: string, x: number, y: number) {
  const [r, g, b] = await pixel(id, x, y);
  return r > 200 && g < 80 && b < 80;
}

async function blue(id: string, x: number, y: number) {
  const [r, g, b] = await pixel(id, x, y);
  return r < 140 && g > 140 && b > 220;
}

async function green(id: string, x: number, y: number) {
  const [r, g, b] = await pixel(id, x, y);
  return (
    Math.abs(r - 0x20) <= 10 &&
    Math.abs(g - 0x74) <= 10 &&
    Math.abs(b - 0x4a) <= 10
  );
}

async function tagOf(id: string) {
  const [node] = await app.query('testID', id, true);
  return node.tag;
}

async function waitForText(id: string, expected: string) {
  const deadline = Date.now() + 5000;
  while (Date.now() < deadline) {
    const text = (await app.getByTestId(id).textContent()) ?? '';
    if (text.includes(expected)) return text;
    await app.waitForIdle();
  }
  return (await app.getByTestId(id).textContent()) ?? '';
}

test('a square outline is painted into every corner', async () => {
  expect(await red('outline-square', 14.5, 14.5)).toBe(true);
  expect(await red('outline-square', 85.5, 85.5)).toBe(true);
  expect(await red('outline-square', 50, 15)).toBe(true);
  expect(await red('outline-square', 15, 50)).toBe(true);
});

test('the outline of a rounded view is rounded: its corner pixels are not painted', async () => {
  expect(await red('outline-rounded', 14.5, 14.5)).toBe(false);
  expect(await red('outline-rounded', 85.5, 14.5)).toBe(false);
  expect(await red('outline-rounded', 14.5, 85.5)).toBe(false);
  expect(await red('outline-rounded', 85.5, 85.5)).toBe(false);
  expect(await red('outline-rounded', 50, 15)).toBe(true);
  expect(await red('outline-rounded', 85, 50)).toBe(true);
});

test('only the corners that have a radius are rounded', async () => {
  expect(await red('outline-round-corners', 14.5, 14.5)).toBe(false);
  expect(await red('outline-round-corners', 85.5, 85.5)).toBe(false);
  expect(await red('outline-round-corners', 85.5, 14.5)).toBe(true);
  expect(await red('outline-round-corners', 14.5, 85.5)).toBe(true);
});

test('the ring is as wide as outlineWidth and starts outlineOffset from the edge', async () => {
  expect(await red('outline-rounded', 50, 15.5)).toBe(true);
  expect(await red('outline-rounded', 50, 19.5)).toBe(false);
  expect(await red('outline-rounded', 50, 18.5)).toBe(false);
  expect(await red('outline-rounded', 50, 13.5)).toBe(false);
});

test('a dashed outline keeps its square dashes', async () => {
  expect(await red('outline-dashed', 14.5, 14.5)).toBe(true);
});

test('the keyboard focus ring follows borderRadius, honors outlineOffset, escapes overflow:hidden, and skips non-control Views', async () => {
  // Start from the second control and Shift+Tab to focus-rounded-box via keyboard navigation.
  await app.focus(await tagOf('focus-square-box'));
  await app.waitForIdle();
  await app.press('shift-tab');
  await app.waitForIdle();
  expect((await app.focusReadout())?.focusedTag).toBe(
    await tagOf('focus-rounded-box'),
  );
  expect(await blue('focus-rounded', 50, 19)).toBe(true);
  expect(await blue('focus-rounded', 18.5, 18.5)).toBe(false);
  expect(await blue('focus-rounded', 81.5, 81.5)).toBe(false);

  // Tab -> focus-square-box.
  await app.press('tab');
  await app.waitForIdle();
  expect((await app.focusReadout())?.focusedTag).toBe(
    await tagOf('focus-square-box'),
  );
  expect(await blue('focus-square', 50, 19)).toBe(true);
  expect(await blue('focus-square', 18.5, 18.5)).toBe(true);
  expect(await blue('focus-square', 81.5, 81.5)).toBe(true);

  // Tab -> focus-inset-box (outlineOffset: -2 insets ring inside 20..80 box).
  await app.press('tab');
  await app.waitForIdle();
  expect((await app.focusReadout())?.focusedTag).toBe(
    await tagOf('focus-inset-box'),
  );
  expect(await blue('focus-inset', 50, 21)).toBe(true);
  expect(await blue('focus-inset', 50, 19)).toBe(false);

  // Tab -> focus-toolbar-btn inside overflow:hidden wrapper next to opaque sibling.
  // Slot is 100x100 centered around 80x40 toolbar -> toolbar at x=10..90, y=30..70,
  // button at x=10..50, y=30..70, sibling at x=50..90, y=30..70.
  await app.press('tab');
  await app.waitForIdle();
  expect((await app.focusReadout())?.focusedTag).toBe(
    await tagOf('focus-toolbar-btn'),
  );
  expect(await blue('focus-toolbar-slot', 30, 29)).toBe(true);
  expect(await blue('focus-toolbar-slot', 51, 50)).toBe(true);

  // Tab -> focus-plain-box (plain focusable View with no control role: no default ring).
  await app.press('tab');
  await app.waitForIdle();
  expect((await app.focusReadout())?.focusedTag).toBe(
    await tagOf('focus-plain-box'),
  );
  expect(await blue('focus-plain', 50, 19)).toBe(false);
});

test('DesktopWindow.setFocusRingColor changes and resets the default focus ring color', async () => {
  await app.getByTestId('btn-ring-green').click();
  expect(await waitForText('focus-api-status', 'ring-green')).toBe(
    'ring-green',
  );

  await app.focus(await tagOf('focus-square-box'));
  await app.waitForIdle();
  await app.press('shift-tab');
  await app.waitForIdle();
  expect(await green('focus-rounded', 50, 19)).toBe(true);
  expect(await blue('focus-rounded', 50, 19)).toBe(false);

  await app.getByTestId('btn-ring-reset').click();
  expect(await waitForText('focus-api-status', 'ring-reset')).toBe(
    'ring-reset',
  );
  await app.focus(await tagOf('focus-square-box'));
  await app.waitForIdle();
  await app.press('shift-tab');
  await app.waitForIdle();
  expect(await blue('focus-rounded', 50, 19)).toBe(true);
});

test('DesktopWindow.suppressTabNavigation composes subscriptions and lets JS receive Tab/Shift+Tab without moving focus', async () => {
  const roundedTag = await tagOf('focus-rounded-box');
  const squareTag = await tagOf('focus-square-box');

  await app.getByTestId('btn-suppress-tab').click();
  expect(await waitForText('focus-api-status', 'suppress-tab')).toBe(
    'suppress-tab',
  );

  // Overlapping subscription: releasing the first subscription leaves the second active.
  await app.getByTestId('btn-suppress-both').click();
  expect(await waitForText('focus-api-status', 'suppress-both')).toBe(
    'suppress-both',
  );
  await app.getByTestId('btn-release-tab').click();
  expect(await waitForText('focus-api-status', 'release-tab')).toBe(
    'release-tab',
  );

  await app.focus(roundedTag);
  await app.waitForIdle();
  await app.press('tab');
  await app.waitForIdle();
  expect((await app.focusReadout())?.focusedTag).toBe(roundedTag);
  expect(await waitForText('focus-tab-log', '[Tab]')).toContain('[Tab]');

  // Ctrl+Tab never advances focus even when unsuppressed.
  await app.getByTestId('btn-suppress-none').click();
  expect(await waitForText('focus-api-status', 'suppress-none')).toBe(
    'suppress-none',
  );
  await app.focus(roundedTag);
  await app.waitForIdle();
  await app.press('ctrl-tab');
  await app.waitForIdle();
  expect((await app.focusReadout())?.focusedTag).toBe(roundedTag);

  // Suppress Shift+Tab only: Shift+Tab stays put, plain Tab advances cleanly.
  await app.getByTestId('btn-suppress-shift-tab').click();
  expect(await waitForText('focus-api-status', 'suppress-shift-tab')).toBe(
    'suppress-shift-tab',
  );
  await app.focus(squareTag);
  await app.waitForIdle();
  await app.press('shift-tab');
  await app.waitForIdle();
  expect((await app.focusReadout())?.focusedTag).toBe(squareTag);
  expect(await waitForText('focus-tab-log', '[Shift+Tab]')).toContain(
    '[Shift+Tab]',
  );

  await app.focus(roundedTag);
  await app.waitForIdle();
  await app.press('tab');
  await app.waitForIdle();
  expect((await app.focusReadout())?.focusedTag).toBe(squareTag);

  await app.getByTestId('btn-suppress-none').click();
  expect(await waitForText('focus-api-status', 'suppress-none')).toBe(
    'suppress-none',
  );
});
