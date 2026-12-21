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
      RN_GPUI_MODULE: 'RNGPUITester--textinput-programmatic-writes',
      RN_GPUI_DEV_PORT: '1',
      RN_GPUI_TEST_FAKE_NATIVE_UI: '1',
    },
    disableAnimations: true,
    offscreen: true,
  });
  await app.setWindowSize(1024, 768);
  await desktopExpect(app.getByTestId('writes-released')).toBeVisible();
});

afterAll(() => app?.close());

/** Focuses an input without a click, which would move its caret. */
async function focusInput(testID: string) {
  const locator = app.getByTestId(testID);
  const [match] = await locator.all();
  await app.focus(match!.tag);
  await app.waitForIdle();
  return {
    /**
     * One key at a time, letting React render in between: a caret written back
     * by a render only shows on the next key.
     */
    async type(text: string) {
      for (const character of text) {
        await app.typeText(match!.tag, character);
        await app.waitForIdle();
      }
    },
    async press(key: string) {
      await app.press(key);
      await app.waitForIdle();
    },
    expectText: (text: string) => desktopExpect(locator).toHaveText(text),
  };
}

test('typing advances after setNativeProps moves the caret', async () => {
  const input = await focusInput('writes-native-selection');
  await input.type('abcdefghij12345');
  await input.press('f2');
  await input.type('required');

  await input.expectText('abcdefghij12345required');
});

test('setSelection moves the caret once', async () => {
  const input = await focusInput('writes-set-selection');
  await input.type('hello ');
  await input.press('f2');
  await input.type('XY');

  await input.expectText('heXYllo ');
});

test('setNativeProps replaces text after typing', async () => {
  const input = await focusInput('writes-native-text');
  await input.type('check @f');
  await input.press('f2');
  await input.expectText('check @src/app.ts ');

  await input.type('now');
  await input.expectText('check @src/app.ts now');
});

test('a controlled value replaces text after typing', async () => {
  const input = await focusInput('writes-controlled');
  await input.type('abc');
  await input.press('f2');
  await input.expectText('replaced');

  await input.type('!');
  await input.expectText('replaced!');
});

test('a controlled value rejects what was typed', async () => {
  const input = await focusInput('writes-rejecting');
  await input.type('a1b2c');

  await input.expectText('abc');
});

test('the selection prop applies when its value changes', async () => {
  const input = await focusInput('writes-selection-prop');
  await input.type('ab');
  await input.expectText('abworld');

  await input.press('f2');
  await input.type('cd');
  await input.expectText('abwocdrld');
});

test('clear empties the input after typing', async () => {
  const input = await focusInput('writes-clear');
  await input.type('abc');
  await input.press('f2');
  await input.type('de');

  await input.expectText('de');
});

test('an inline callback ref keeps one setNativeProps across renders', async () => {
  const input = await focusInput('writes-inline-ref');
  const width = async () =>
    (await app.query('testID', 'writes-inline-ref', true))[0]!.frame.width;
  await input.type('hello ');

  await input.press('f2');
  await expect.poll(width).toBe(300);
  await input.press('f3');
  await input.type('XY');
  await input.expectText('heXYllo ');

  await input.press('f4');
  await expect.poll(width).toBe(200);
  await input.type('!');
  await input.expectText('!heXYllo ');

  await desktopExpect(app.getByTestId('writes-inline-ref-methods')).toHaveText(
    '1',
  );
});

test('an input without a ref writes a selection once too', async () => {
  const input = await focusInput('writes-no-ref');
  await input.type('hello ');
  await input.press('f2');
  await input.type('XY');

  await input.expectText('heXYllo ');
});

test('letting go of a controlled value keeps what was typed', async () => {
  const input = await focusInput('writes-released');
  await input.type('abc');
  await input.press('f2');
  await input.type('d');

  await input.expectText('abcd');
});
