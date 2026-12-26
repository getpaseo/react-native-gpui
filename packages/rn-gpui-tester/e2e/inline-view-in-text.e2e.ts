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
      RN_GPUI_MODULE: 'RNGPUITester--inline-view-in-text',
      RN_GPUI_DEV_PORT: '1',
      RN_GPUI_TEST_FAKE_NATIVE_UI: '1',
    },
    disableAnimations: true,
    offscreen: true,
  });
  await app.setWindowSize(900, 700);
  await desktopExpect(
    app.getByTestId('tester-screen-inline-view-in-text'),
  ).toBeVisible();
});

afterAll(() => app?.close());

test('inline View inside Text reserves its measured size, sits after preceding text, and is clickable', async () => {
  const [plain] = await app.query('testID', 'plain-text', true);
  const [inlineText] = await app.query('testID', 'inline-text', true);
  const [box] = await app.query('testID', 'inline-box', true);

  // Fabric's ParagraphShadowNode::getContentWithMeasuredAttachments adds 0.01
  // and ceils to the device pixel grid (<= 1pt above the style size).
  expect(box.frame.width).toBeGreaterThanOrEqual(40);
  expect(box.frame.width).toBeLessThanOrEqual(41);
  expect(box.frame.height).toBeGreaterThanOrEqual(20);
  expect(box.frame.height).toBeLessThanOrEqual(21);
  expect(box.frame.x).toBeGreaterThan(inlineText.frame.x + 20);
  expect(inlineText.frame.width).toBeGreaterThanOrEqual(plain.frame.width + 35);
  expect(inlineText.frame.height).toBeGreaterThanOrEqual(20);

  await app.getByTestId('inline-box').click();
  await desktopExpect(app.getByTestId('inline-box-clicks')).toHaveText('1');
});

test('inline row with icons and nested Text inside Text lays out and handles clicks', async () => {
  const [button] = await app.query('testID', 'marker-button', true);
  const [row] = await app.query('testID', 'marker-row', true);
  const [left] = await app.query('testID', 'marker-icon-left', true);
  const [label] = await app.query('testID', 'marker-label', true);
  const [right] = await app.query('testID', 'marker-icon-right', true);

  expect(left.frame.width).toBeCloseTo(14, 0);
  expect(left.frame.height).toBeCloseTo(14, 0);
  expect(label.frame.width).toBeGreaterThan(80);
  expect(label.frame.height).toBeGreaterThan(10);
  expect(right.frame.width).toBeCloseTo(14, 0);
  expect(right.frame.height).toBeCloseTo(14, 0);

  expect(row.frame.width).toBeGreaterThan(100);
  expect(row.frame.height).toBeGreaterThanOrEqual(14);
  expect(label.frame.x).toBeGreaterThanOrEqual(
    left.frame.x + left.frame.width + 4,
  );
  expect(right.frame.x).toBeGreaterThanOrEqual(
    label.frame.x + label.frame.width + 4,
  );
  expect(button.frame.width).toBeGreaterThan(row.frame.width + 20);

  await app.getByTestId('marker-label').click();
  await desktopExpect(app.getByTestId('marker-clicks')).toHaveText('1');
});

test('multiple inline Views wrap across lines inside a constrained Text', async () => {
  const [box1] = await app.query('testID', 'wrap-box-1', true);
  const [box2] = await app.query('testID', 'wrap-box-2', true);

  expect(box1.frame.width).toBeGreaterThanOrEqual(40);
  expect(box1.frame.width).toBeLessThanOrEqual(41);
  expect(box1.frame.height).toBeGreaterThanOrEqual(18);
  expect(box1.frame.height).toBeLessThanOrEqual(19);
  expect(box2.frame.width).toBeGreaterThanOrEqual(40);
  expect(box2.frame.width).toBeLessThanOrEqual(41);
  expect(box2.frame.height).toBeGreaterThanOrEqual(18);
  expect(box2.frame.height).toBeLessThanOrEqual(19);
  expect(box2.frame.y).toBeGreaterThan(box1.frame.y);
});

test('inline View truncated past numberOfLines is clipped while earlier inline View stays laid out', async () => {
  const [kept] = await app.query('testID', 'kept-box', true);
  expect(kept.frame.width).toBeGreaterThanOrEqual(20);
  expect(kept.frame.width).toBeLessThanOrEqual(21);
  expect(kept.frame.height).toBeGreaterThanOrEqual(16);
  expect(kept.frame.height).toBeLessThanOrEqual(17);

  const matches = await app.query('testID', 'trunc-box', true);
  expect(matches).toHaveLength(1);
  expect(matches[0].visible).toBe(false);
  expect(matches[0].frame.width).toBe(0);
  expect(matches[0].frame.height).toBe(0);
});

test('centered Text shifts its inline View horizontally', async () => {
  const [centerText] = await app.query('testID', 'center-text', true);
  const [centerBox] = await app.query('testID', 'center-box', true);

  expect(centerBox.frame.width).toBeGreaterThanOrEqual(30);
  expect(centerBox.frame.width).toBeLessThanOrEqual(31);
  expect(centerBox.frame.height).toBeGreaterThanOrEqual(16);
  expect(centerBox.frame.height).toBeLessThanOrEqual(17);
  expect(centerBox.frame.x).toBeGreaterThan(centerText.frame.x + 100);
});
