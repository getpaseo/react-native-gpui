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
      RN_GPUI_MODULE: 'InteractionManagerFixture',
      RN_GPUI_DEV_PORT: '1',
      RN_GPUI_TEST_FAKE_NATIVE_UI: '1',
    },
    disableAnimations: true,
    offscreen: true,
  });
  await app.setWindowSize(640, 480);
  await desktopExpect(
    app.getByTestId('interaction-manager-fixture'),
  ).toBeVisible();
});

afterAll(() => app?.close());

test('InteractionManager.runAfterInteractions and handles work in production bundle', async () => {
  const deadline = Date.now() + 5000;
  let parsed: Record<string, unknown> = {};
  while (Date.now() < deadline) {
    const raw = await app
      .getByTestId('interaction-manager-results')
      .textContent();
    parsed = JSON.parse(raw);
    if (parsed.error || parsed.genObjRan) break;
    await new Promise(resolve => setTimeout(resolve, 50));
  }

  expect(parsed).toEqual({
    present: true,
    fnRan: true,
    runObjRan: true,
    genObjRan: true,
    cancelledRan: false,
    handleNumber: true,
    error: null,
  });
});
