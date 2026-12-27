import path from 'node:path';
import { afterEach, beforeEach, expect, test } from 'vitest';
import {
  launchApp,
  expect as desktopExpect,
  type DesktopApp,
} from '@react-native-gpui/testing';

let app: DesktopApp;

beforeEach(async () => {
  app = await launchApp({
    bundle: path.resolve(
      'packages/rn-gpui-tester/desktop/build/test-e2e.bundle',
    ),
    env: {
      RN_GPUI_MODULE: 'RNGPUITester--console-error',
      RN_GPUI_DEV_PORT: '1',
      RN_GPUI_TEST_FAKE_NATIVE_UI: '1',
    },
    disableAnimations: true,
    offscreen: true,
  });
  // Allow this fixture's intentional console.error messages and stack frames;
  // bridging errors such as "expected a String" remain unexpected.
  app.allowErrors(/ConsoleErrorFixture/u);
  app.allowErrors(/ERROR rn_gpui_sys\]\s+at /u);
  await app.setWindowSize(1024, 768);
  await desktopExpect(app.getByTestId('console-error-root')).toBeVisible();
  expect(await app.getByTestId('console-error-report-flag').textContent()).toBe(
    'true',
  );
});

afterEach(() => app?.close());

test('console.error with undefined jsEngine in an effect logs without throwing', async () => {
  await app.getByTestId('console-error-effect-btn').click();
  await app.waitForIdle();

  expect(await app.getByTestId('console-error-status').textContent()).toBe(
    'undefined-engine-ok',
  );
  await desktopExpect(app.getByTestId('console-error-root')).toBeVisible();
  expect(app.readLogs()).not.toContain('expected a String');
});

test('console.error with non-string extraData logs without throwing', async () => {
  await app.getByTestId('console-error-decorated-btn').click();
  await app.waitForIdle();

  expect(await app.getByTestId('console-error-status').textContent()).toBe(
    'decorated-ok',
  );
  await desktopExpect(app.getByTestId('console-error-root')).toBeVisible();
  expect(app.readLogs()).not.toContain('expected a String');
});

test('an ErrorBoundary that calls console.error keeps its fallback UI mounted', async () => {
  await app.getByTestId('console-error-boundary-btn').click();
  await app.waitForIdle();

  await desktopExpect(
    app.getByTestId('error-boundary-fallback-text'),
  ).toBeVisible();
  expect(
    await app.getByTestId('error-boundary-fallback-text').textContent(),
  ).toBe('ErrorBoundary fallback');
  expect(app.readLogs()).not.toContain('expected a String');
});
