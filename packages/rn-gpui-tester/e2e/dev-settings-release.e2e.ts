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
      RN_GPUI_MODULE: 'DevSettingsReleaseFixture',
      RN_GPUI_DEV_MODE: '0',
      RN_GPUI_DEV_PORT: '1',
      RN_GPUI_TEST_FAKE_NATIVE_UI: '1',
    },
    disableAnimations: true,
    offscreen: true,
  });
  await app.setWindowSize(640, 480);
  await desktopExpect(
    app.getByTestId('dev-settings-release-fixture'),
  ).toBeVisible();
});

afterAll(() => app?.close());

test('enumerating react-native exports and invoking DevSettings methods are safe no-ops in release mode', async () => {
  const tokenBefore = await app
    .getByTestId('dev-settings-instance-token')
    .textContent();

  const probeDeadline = Date.now() + 5000;
  let probe: {
    done: boolean;
    exportCount: number;
    failedExports: Array<{ name: string; error: string }>;
    devSettingsFound: boolean;
    devSettingsError: string | null;
  } = {
    done: false,
    exportCount: 0,
    failedExports: [],
    devSettingsFound: false,
    devSettingsError: null,
  };
  while (Date.now() < probeDeadline) {
    probe = JSON.parse(
      await app.getByTestId('dev-settings-probe').textContent(),
    );
    if (probe.done) break;
    await new Promise(resolve => setTimeout(resolve, 50));
  }

  expect(probe.done).toBe(true);
  expect(probe.exportCount).toBeGreaterThan(0);
  expect(probe.failedExports).toEqual([]);
  expect(probe.devSettingsFound).toBe(true);
  expect(probe.devSettingsError).toBeNull();

  await app.getByTestId('dev-settings-invoke-all').click();

  const invokeDeadline = Date.now() + 5000;
  let invoke: {
    invoked: boolean;
    error: string | null;
    events: string[];
    methods: string[];
  } = {
    invoked: false,
    error: null,
    events: [],
    methods: [],
  };
  while (Date.now() < invokeDeadline) {
    invoke = JSON.parse(
      await app.getByTestId('dev-settings-invoke').textContent(),
    );
    if (invoke.invoked) break;
    await new Promise(resolve => setTimeout(resolve, 50));
  }

  expect(invoke.invoked).toBe(true);
  expect(invoke.error).toBeNull();
  expect(invoke.methods).toEqual([
    'reload',
    'reloadWithReason',
    'onFastRefresh',
    'setHotLoadingEnabled',
    'setProfilingEnabled',
    'toggleElementInspector',
    'addMenuItem',
    'setIsShakeToShowDevMenuEnabled',
    'openDebugger',
    'addListener',
    'removeListeners',
  ]);

  // Allow any accidental async reload, menu update, or event emission to land.
  await new Promise(resolve => setTimeout(resolve, 400));

  const afterInvoke = JSON.parse(
    await app.getByTestId('dev-settings-invoke').textContent(),
  ) as { events: string[] };
  expect(afterInvoke.events).toEqual([]);

  expect(
    await app.getByTestId('dev-settings-instance-token').textContent(),
  ).toBe(tokenBefore);
  expect((await app.getPerfMonitor()).enabled).toBe(false);
  expect(JSON.stringify((await app.devMenuState()).items)).not.toContain(
    'Release Noop Item',
  );
});
