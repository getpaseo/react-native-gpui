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
      RN_GPUI_MODULE: 'RNGPUITester--input-line-height',
      RN_GPUI_DEV_PORT: '1',
      RN_GPUI_TEST_FAKE_NATIVE_UI: '1',
    },
    disableAnimations: true,
    offscreen: true,
  });
  await app.setWindowSize(1024, 768);
  await desktopExpect(app.getByTestId('line-text-15')).toBeVisible();
});

afterAll(() => app?.close());

async function height(testID: string) {
  const [node] = await app.query('testID', testID, true);
  return node.frame.height;
}

test.each([13, 15, 16, 20])(
  'a %ipx single-line input is as tall as a line of text',
  async size => {
    const text = await height(`line-text-${size}`);
    expect(await height(`line-input-${size}`)).toBe(text);
    expect(await height(`line-placeholder-${size}`)).toBe(text);
    expect(await height(`line-empty-${size}`)).toBe(text);
  },
);

test.each([13, 15, 16, 20])(
  'an explicit lineHeight sets a %ipx single-line input height',
  async size => {
    expect(await height(`line-explicit-${size}`)).toBe(size * 2);
  },
);

test('a multiline input takes the height of its text as soon as the text changes', async () => {
  const input = app.getByTestId('line-multiline');
  const oneRow = await height('line-multiline');
  await input.type('one');
  expect(await height('line-multiline')).toBe(oneRow);
  await input.press('enter');
  expect(await height('line-multiline')).toBe(oneRow * 2);
  await input.press('backspace');
  expect(await height('line-multiline')).toBe(oneRow);
});

test('a multiline input without lineHeight grows by one full row on each enter', async () => {
  const input = app.getByTestId('line-multiline-natural');
  const [node] = await app.query('testID', 'line-multiline-natural', true);
  const oneRow = await height('line-text-15');
  const hEmpty = await height('line-multiline-natural');
  await input.type('a');
  const hOneChar = await height('line-multiline-natural');
  await input.press('enter');
  const hOneEnter = await height('line-multiline-natural');
  await input.press('enter');
  const hTwoEnters = await height('line-multiline-natural');
  await app.typeText(node.tag, 't');
  await app.waitForIdle();
  const hAfterT = await height('line-multiline-natural');
  expect(hOneChar).toBe(hEmpty);
  expect(hOneEnter).toBe(oneRow * 2);
  expect(hTwoEnters).toBe(oneRow * 3);
  expect(hAfterT).toBe(oneRow * 3);
});
