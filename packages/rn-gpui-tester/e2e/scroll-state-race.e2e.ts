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
      RN_GPUI_MODULE: 'RNGPUITester--scroll-state-race',
      RN_GPUI_DEV_PORT: '1',
      RN_GPUI_TEST_FAKE_NATIVE_UI: '1',
      // Logs every Fabric mount batch.
      RUST_LOG: 'info,rn_gpui_sys=debug',
    },
    disableAnimations: true,
    offscreen: true,
  });
  await app.setWindowSize(1024, 768);
  await desktopExpect(app.getByTestId('race-free-scroll')).toBeVisible();
  // The pinned list reports its first offset too.
  await settle();
});

afterAll(() => app?.close());

async function text(testID: string) {
  const [node] = await app.query('testID', testID, true);
  return node.text as string;
}

// Outlasts the stalled task, the debounced offset report and its commit.
async function settle() {
  await sleep(1000);
  await app.waitForIdle();
}

async function press(testID: string) {
  const [key] = await app.query('testID', testID, true);
  await app.focus(key.tag);
  await app.press('a');
  await settle();
}

async function scrollToEnd() {
  const [scroll] = await app.query('testID', 'race-free-scroll', true);
  await app.scroll(scroll.tag, 0, -10_000);
  await settle();
}

const mountBatches = () => app.readLogs().split('executeMount ').length - 1;

const pinnedReports = () =>
  [...app.readLogs().matchAll(/race-pinned (\d+\/\d+)/gu)].map(
    match => match[1],
  );

test('a pinned ScrollView keeps content committed before its offset report', async () => {
  await press('race-pinned-grow');
  expect(pinnedReports().at(-1)).toBe('600/800');
});

test('an offset report updates the offset and keeps newer content', async () => {
  await press('race-free-grow');
  await press('race-free-measure');
  expect(await text('race-free-measured')).toBe('100');
  await scrollToEnd();
  expect(await text('race-free-offset')).toBe('700/900');
});

test('an unchanged offset report keeps newer content', async () => {
  await press('race-free-stay');
  await scrollToEnd();
  expect(await text('race-free-offset')).toBe('800/1000');
});

test('an unchanged offset report does not commit', async () => {
  const [key] = await app.query('testID', 'race-free-rescroll', true);
  await app.focus(key.tag);
  await settle();
  const before = mountBatches();
  expect(before).toBeGreaterThan(0);
  await app.press('a');
  await settle();
  expect(mountBatches()).toBe(before);
});
