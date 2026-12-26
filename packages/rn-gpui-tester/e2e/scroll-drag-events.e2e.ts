import path from 'node:path';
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
      RN_GPUI_MODULE: 'RNGPUITester--scroll-drag-events',
      RN_GPUI_DEV_PORT: '1',
      RN_GPUI_TEST_FAKE_NATIVE_UI: '1',
      RN_GPUI_SCROLLER_STYLE: 'overlay',
    },
    disableAnimations: true,
    offscreen: true,
  });
  await app.setWindowSize(1024, 768);
  await desktopExpect(app.getByTestId('drag-events-scroll')).toBeVisible();
});

afterAll(() => app?.close());

const sleep = (ms: number) => new Promise(resolve => setTimeout(resolve, ms));

async function readText(testID: string) {
  const [node] = await app.query('testID', testID, true);
  return (node.text as string) ?? '';
}

async function reset() {
  await app.getByTestId('drag-events-reset').click();
  await app.waitForIdle();
  expect(await readText('drag-events-log')).toBe('');
}

test('wheel scroll delivers onScrollBeginDrag and onScrollEndDrag through Fabric', async () => {
  await reset();
  const [scroll] = await app.query('testID', 'drag-events-scroll', true);
  await app.scroll(scroll.tag, 0, -60);
  await sleep(250);
  await app.waitForIdle();
  expect(Number(await readText('drag-events-offset'))).toBeGreaterThan(0);
  expect(await readText('drag-events-log')).toBe('begin,end');
});

test('scrollbar thumb drag held past 500 ms still delivers onScrollEndDrag on release', async () => {
  await reset();
  const [scroll] = await app.query('testID', 'drag-events-scroll', true);
  const top = (await app.menuBarState()).inset;
  const thumbX = scroll.frame.x + scroll.frame.width - 8;
  const thumbY = scroll.frame.y + top + 14;

  // Reveal the overlay scrollbar by hovering over the right-edge strip.
  await app.mouseMove({ x: thumbX, y: thumbY });
  await app.waitForIdle();

  // Press the thumb, initiate the drag, then move off the hover strip.
  await app.mouseDown({ x: thumbX, y: thumbY });
  await app.mouseMove({ x: thumbX, y: thumbY + 20 });
  await app.mouseMove({ x: scroll.frame.x + 80, y: thumbY + 50 });
  await app.waitForIdle();

  const offsetWhileHeld = Number(await readText('drag-events-offset'));
  expect(offsetWhileHeld).toBeGreaterThan(0);
  expect(await readText('drag-events-log')).toBe('begin');

  // Hold the thumb still past both autoHideDelay (200 ms) and FrameHook's
  // 500 ms activity window, then release.
  await sleep(650);
  await app.waitForIdle();
  expect(await readText('drag-events-log')).toBe('begin');

  await app.mouseUp({ x: scroll.frame.x + 80, y: thumbY + 50 });
  await app.waitForIdle();
  expect(await readText('drag-events-log')).toBe('begin,end');
});

test('scrollbar track press delivers begin and end drag events', async () => {
  await reset();
  const [scroll] = await app.query('testID', 'drag-events-scroll', true);
  const top = (await app.menuBarState()).inset;
  const trackX = scroll.frame.x + scroll.frame.width - 8;
  const trackY = scroll.frame.y + top + scroll.frame.height - 20;

  await app.mouseMove({ x: trackX, y: trackY });
  await app.waitForIdle();
  await app.mouseDown({ x: trackX, y: trackY });
  await app.mouseUp({ x: trackX, y: trackY });
  await app.waitForIdle();

  expect(Number(await readText('drag-events-offset'))).toBeGreaterThan(100);
  expect(await readText('drag-events-log')).toBe('begin,end');
});
