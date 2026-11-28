import path from 'node:path';
import { afterAll, beforeAll, expect, test } from 'vitest';
import {
  launchApp,
  expect as desktopExpect,
  type DesktopApp,
} from '@react-native-gpui/testing';

type LayoutEntry = {
  count: number;
  keys: string[];
  layout: { x: number; y: number; width: number; height: number };
};

const TARGETS = [
  ['view', 'on-layout-view'],
  ['text', 'on-layout-text'],
  ['textInput', 'on-layout-text-input'],
  ['image', 'on-layout-image'],
  ['scrollView', 'on-layout-scroll'],
] as const;

let app: DesktopApp;

beforeAll(async () => {
  app = await launchApp({
    bundle: path.resolve(
      'packages/rn-gpui-tester/desktop/build/test-e2e.bundle',
    ),
    env: {
      RN_GPUI_MODULE: 'OnLayoutFixture',
      RN_GPUI_DEV_PORT: '1',
      RN_GPUI_TEST_FAKE_NATIVE_UI: '1',
    },
    disableAnimations: true,
    offscreen: true,
  });
  await app.setWindowSize(800, 600);
  await desktopExpect(app.getByTestId('on-layout-fixture')).toBeVisible();
});

afterAll(() => app?.close());

async function readLayouts(): Promise<Record<string, LayoutEntry>> {
  const raw = await app.getByTestId('on-layout-results').textContent();
  return JSON.parse(raw);
}

async function pollUntil(check: () => Promise<boolean>, timeout = 5000) {
  const deadline = Date.now() + timeout;
  while (Date.now() < deadline) {
    if (await check()) return;
    await new Promise(resolve => setTimeout(resolve, 50));
  }
  throw new Error(
    `Timed out waiting for onLayout results: ${await app.getByTestId('on-layout-results').textContent()}`,
  );
}

test('View, Text, TextInput, Image, and ScrollView each fire onLayout once on mount with React Native layout shape', async () => {
  await pollUntil(async () => {
    const parsed = await readLayouts();
    return TARGETS.every(([key]) => (parsed[key]?.count ?? 0) >= 1);
  });

  const initial = await readLayouts();
  for (const [key, testID] of TARGETS) {
    const entry = initial[key];
    expect(entry.count, `${key} initial onLayout count`).toBe(1);
    expect(entry.keys, `${key} layout keys`).toEqual([
      'height',
      'width',
      'x',
      'y',
    ]);
    expect(entry.layout.width, `${key} width`).toBeGreaterThan(0);
    expect(entry.layout.height, `${key} height`).toBeGreaterThan(0);

    const [node] = await app.query('testID', testID, true);
    expect(node, `${testID} node`).toBeDefined();
    expect(entry.layout.x).toBeCloseTo(node.frame.x, 2);
    expect(entry.layout.y).toBeCloseTo(node.frame.y, 2);
    expect(entry.layout.width).toBeCloseTo(node.frame.width, 2);
    expect(entry.layout.height).toBeCloseTo(node.frame.height, 2);
  }

  await app.getByTestId('on-layout-resize').click();
  await pollUntil(async () => {
    const parsed = await readLayouts();
    return TARGETS.every(([key]) => (parsed[key]?.count ?? 0) >= 2);
  });

  const resized = await readLayouts();
  for (const [key] of TARGETS) {
    expect(resized[key].count, `${key} resized onLayout count`).toBe(2);
    expect(resized[key].layout.width, `${key} resized width`).toBeGreaterThan(
      initial[key].layout.width,
    );
  }
});
