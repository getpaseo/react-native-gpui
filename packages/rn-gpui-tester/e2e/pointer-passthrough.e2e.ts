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
      RN_GPUI_MODULE: 'RNGPUITester--pointer-passthrough',
      RN_GPUI_DEV_PORT: '1',
      RN_GPUI_TEST_FAKE_NATIVE_UI: '1',
    },
    disableAnimations: true,
    offscreen: true,
  });
  await app.setWindowSize(640, 420);
  await desktopExpect(app.getByTestId('passthrough-target')).toBeVisible();
});

afterAll(() => app?.close());

test('a button in a drag region takes a click through its pointerEvents="none" label', async () => {
  await app.getByTestId('passthrough-back').click();
  await desktopExpect(app.getByTestId('passthrough-presses')).toHaveText(
    'Back pressed 1 times',
  );
});

test('a right click reaches the view under a pointerEvents="none" overlay', async () => {
  await app.getByTestId('passthrough-target').rightClick();
  await desktopExpect(app.getByTestId('passthrough-menu')).toHaveText(
    'Context menu opened',
  );
});

test('a right click reaches the text input under a pointerEvents="none" overlay', async () => {
  await app.getByTestId('passthrough-input').rightClick();
  expect((await app.getContextMenu())?.items).toBeTruthy();
});
