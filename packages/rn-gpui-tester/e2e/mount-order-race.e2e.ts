import path from 'node:path';
import { setTimeout as sleep } from 'node:timers/promises';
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
      RN_GPUI_MODULE: 'RNGPUITester--mount-order-race',
      RN_GPUI_DEV_PORT: '1',
      RN_GPUI_TEST_FAKE_NATIVE_UI: '1',
    },
    disableAnimations: true,
    offscreen: true,
  });
  await app.setWindowSize(1024, 768);
  await desktopExpect(app.getByTestId('mount-order-start')).toBeVisible();
});

afterAll(() => app?.close());

async function step() {
  const [node] = await app.query('testID', 'mount-order-step', true);
  return node.text as string;
}

// A resize commits and mounts on the UI thread while React commits mount on the
// JavaScript thread.
test('mount batches keep their order while the window resizes', async () => {
  const [start] = await app.query('testID', 'mount-order-start', true);
  await app.focus(start.tag);
  await app.press('a');

  // One of these resizes takes the first commit's batch while JavaScript is
  // still busy, and is slow to build it.
  let width = 1024;
  while ((await step()) !== 'expanded') {
    width = width === 1024 ? 900 : 1024;
    await app.setWindowSize(width, 768);
    await sleep(60);
  }
  await app.waitForIdle();

  // The store logs this when a view is inserted before its parent was created.
  expect(app.readLogs()).not.toContain('under unknown parent');
});
