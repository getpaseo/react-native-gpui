import path from 'node:path';
import { afterAll, beforeAll, test } from 'vitest';
import {
  launchApp,
  expect as desktopExpect,
  type DesktopApp,
} from '@react-native-gpui/testing';

const isMac = process.platform === 'darwin';
const undoKey = isMac ? 'cmd-z' : 'ctrl-z';
const redoKey = isMac ? 'cmd-shift-z' : 'ctrl-shift-z';
const pasteKey = isMac ? 'cmd-v' : 'ctrl-v';

let app: DesktopApp;

beforeAll(async () => {
  app = await launchApp({
    bundle: path.resolve(
      'packages/rn-gpui-tester/desktop/build/test-e2e.bundle',
    ),
    env: {
      RN_GPUI_MODULE: 'RNGPUITester--textinput-undo-redo',
      RN_GPUI_DEV_PORT: '1',
      RN_GPUI_TEST_FAKE_NATIVE_UI: '1',
    },
    disableAnimations: true,
    offscreen: true,
  });
  await app.setWindowSize(1024, 768);
  await desktopExpect(app.getByTestId('undo-fallthrough-target')).toBeVisible();
});

afterAll(() => app?.close());

async function focusInput(testID: string) {
  const locator = app.getByTestId(testID);
  const [match] = await locator.all();
  await app.focus(match!.tag);
  await app.waitForIdle();
  return {
    /**
     * Sends a character burst without per-character `waitForIdle` round trips so
     * parallel CI load cannot split a single coalesced typing burst across the
     * 1000ms coalesce window.
     */
    async typeBurst(text: string) {
      for (const ch of text) {
        await app.typeText(match!.tag, ch);
      }
      await app.waitForIdle();
    },
    async press(key: string) {
      await app.press(key);
      await app.waitForIdle();
    },
    async pressBurst(keys: string[]) {
      for (const key of keys) {
        await app.press(key);
      }
      await app.waitForIdle();
    },
    expectText: (text: string) => desktopExpect(locator).toHaveText(text),
  };
}

test('multiline TextInput supports undo/redo across typing, paste, delete, and imperative replace', async () => {
  const input = await focusInput('undo-multiline');

  await input.typeBurst('hello ');
  await input.typeBurst('world');
  await input.expectText('hello world');

  // Word boundary undo & redo
  await input.press(undoKey);
  await input.expectText('hello ');
  await desktopExpect(app.getByTestId('undo-multiline-state')).toHaveText(
    'hello ',
  );

  await input.press(undoKey);
  await input.expectText('');

  await input.press(redoKey);
  await input.expectText('hello ');

  await input.press(redoKey);
  await input.expectText('hello world');

  // Paste is a standalone undo step
  await app.setClipboardText(' pasted');
  await input.press(pasteKey);
  await input.expectText('hello world pasted');
  await input.press(undoKey);
  await input.expectText('hello world');

  // Contiguous backspace deletes undo in one step
  await input.pressBurst(['backspace', 'backspace']);
  await input.expectText('hello wor');
  await input.press(undoKey);
  await input.expectText('hello world');

  // Imperative setNativeProps (@file insertion) is undoable in one step
  await input.press('f2');
  await input.expectText('check @src/app.ts ');
  await input.press(undoKey);
  await input.expectText('hello world');

  if (!isMac) {
    await input.press('ctrl-y');
    await input.expectText('check @src/app.ts ');
    await input.press(undoKey);
    await input.expectText('hello world');
  }
});

test('single-line controlled TextInput preserves redo across unchanged echoes', async () => {
  const input = await focusInput('undo-single-controlled');

  await input.typeBurst('rename');
  await input.expectText('rename');
  await desktopExpect(
    app.getByTestId('undo-single-controlled-state'),
  ).toHaveText('rename');

  await input.press(undoKey);
  await input.expectText('');
  await desktopExpect(
    app.getByTestId('undo-single-controlled-state'),
  ).toHaveText('');

  await input.press(redoKey);
  await input.expectText('rename');
  await desktopExpect(
    app.getByTestId('undo-single-controlled-state'),
  ).toHaveText('rename');
});

test('controlled transforming TextInput undoes cleanly without looping', async () => {
  const input = await focusInput('undo-upper-controlled');

  await input.typeBurst('a');
  await input.expectText('A');
  await desktopExpect(
    app.getByTestId('undo-upper-controlled-state'),
  ).toHaveText('A');

  await input.press(undoKey);
  await input.expectText('');
  await desktopExpect(
    app.getByTestId('undo-upper-controlled-state'),
  ).toHaveText('');

  await input.press(redoKey);
  await input.expectText('A');
});

test('Undo shortcut falls through to onKeyDown when no editable TextInput is focused', async () => {
  const target = app.getByTestId('undo-fallthrough-target');
  const [match] = await target.all();
  await app.focus(match!.tag);
  await app.waitForIdle();

  await app.press(undoKey);
  await app.waitForIdle();
  await desktopExpect(app.getByTestId('undo-fallthrough-count')).toHaveText(
    '1',
  );
});
