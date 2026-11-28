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
      RN_GPUI_MODULE: 'DeepTreeDispatchFixture',
      RN_GPUI_DEV_PORT: '1',
      RN_GPUI_TEST_FAKE_NATIVE_UI: '1',
    },
    disableAnimations: true,
    offscreen: true,
  });
  await app.setWindowSize(640, 480);
  await desktopExpect(
    app.getByTestId('deep-tree-dispatch-fixture'),
  ).toBeVisible();
});

afterAll(() => app?.close());

test('commits mount and update diffs across a 450-level View tree on the dispatch thread', async () => {
  await desktopExpect(app.getByTestId('deep-tree-label')).toHaveText(
    'depth:450:initial',
  );
  await app.getByTestId('deep-tree-toggle').click();
  await desktopExpect(app.getByTestId('deep-tree-label')).toHaveText(
    'depth:450:updated',
  );
  const [leaf] = await app.query('testID', 'deep-tree-leaf', true);
  expect(leaf).toBeDefined();
});
