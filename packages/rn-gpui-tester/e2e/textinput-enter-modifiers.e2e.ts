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
      RN_GPUI_MODULE: 'RNGPUITester--textinput-enter-modifiers',
      RN_GPUI_DEV_PORT: '1',
      RN_GPUI_TEST_FAKE_NATIVE_UI: '1',
    },
    disableAnimations: true,
    offscreen: true,
  });
  await app.setWindowSize(1024, 768);
  await desktopExpect(app.getByTestId('enter-modifiers-input')).toBeVisible();
});

afterAll(() => app?.close());

test('multiline TextInput with submitBehavior="submit" handles Enter, Shift+Enter, and modified Enter', async () => {
  const input = app.getByTestId('enter-modifiers-input');
  await input.click();
  await app.waitForIdle();

  await input.type('hello');
  await app.press('shift-enter');
  await input.type('world');
  await app.waitForIdle();

  expect(
    JSON.parse(await app.getByTestId('enter-modifiers-text').textContent()),
  ).toBe('hello\nworld');
  expect(
    JSON.parse(await app.getByTestId('enter-modifiers-submits').textContent()),
  ).toEqual([]);

  await app.press('ctrl-enter');
  await app.press('alt-enter');
  await app.press('cmd-enter');
  await app.waitForIdle();

  expect(
    JSON.parse(await app.getByTestId('enter-modifiers-text').textContent()),
  ).toBe('hello\nworld');
  expect(
    JSON.parse(await app.getByTestId('enter-modifiers-submits').textContent()),
  ).toEqual([]);

  const keys = JSON.parse(
    await app.getByTestId('enter-modifiers-keys').textContent(),
  ) as string[];
  expect(keys.some(entry => entry.includes('ctrl=true'))).toBe(true);
  expect(keys.some(entry => entry.includes('alt=true'))).toBe(true);
  expect(keys.some(entry => entry.includes('meta=true'))).toBe(true);

  await app.press('enter');
  await app.waitForIdle();

  expect(
    JSON.parse(await app.getByTestId('enter-modifiers-text').textContent()),
  ).toBe('hello\nworld');
  expect(
    JSON.parse(await app.getByTestId('enter-modifiers-submits').textContent()),
  ).toEqual(['hello\nworld']);
});
