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
      RN_GPUI_MODULE: 'RNGPUITester--measure-while-scrolling',
      RN_GPUI_DEV_PORT: '1',
      RN_GPUI_TEST_FAKE_NATIVE_UI: '1',
    },
    disableAnimations: true,
    offscreen: true,
  });
  await app.setWindowSize(1024, 768);
  await desktopExpect(app.getByTestId('measure-scroll')).toBeVisible();
});

afterAll(() => app?.close());

const readout = async () => {
  const [node] = await app.query('testID', 'measure-readout', true);
  const [restY, offsetY, measuredY] = String(node.text).split('|').map(Number);
  return { restY, offsetY, measuredY };
};

test('measureInWindow from onScroll reports where the row is at the offset onScroll reported', async () => {
  const [scroll] = await app.query('testID', 'measure-scroll', true);
  await app.scroll(scroll.tag, 0, -60);
  await app.waitForIdle();
  const { restY, offsetY, measuredY } = await readout();
  expect(offsetY).toBeGreaterThan(0);
  expect(measuredY).toBeCloseTo(restY - offsetY, 1);
});
