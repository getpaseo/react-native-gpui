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
      RN_GPUI_MODULE: 'RNGPUITester--focus-primitives',
      RN_GPUI_DEV_PORT: '1',
      RN_GPUI_TEST_FAKE_NATIVE_UI: '1',
    },
    disableAnimations: true,
    offscreen: true,
  });
  await app.setWindowSize(1024, 768);
  await desktopExpect(app.getByTestId('focus-primitives-root')).toBeVisible();
});

afterAll(() => app?.close());

async function tagOf(id: string) {
  const [node] = await app.query('testID', id, true);
  return node.tag;
}

async function waitForText(id: string, expected: string) {
  const deadline = Date.now() + 5000;
  while (Date.now() < deadline) {
    const text = (await app.getByTestId(id).textContent()) ?? '';
    if (text.includes(expected)) return text;
    await app.waitForIdle();
  }
  return (await app.getByTestId(id).textContent()) ?? '';
}

test('tabIndex={-1} skips Tab traversal, supports programmatic focus, and dynamically promotes to tabIndex={0}', async () => {
  const tabZeroTag = await tagOf('tab-zero');
  const tabNegTag = await tagOf('tab-neg');
  const inputNegTag = await tagOf('input-neg');
  const tabAfterTag = await tagOf('tab-after');

  // Focus tab-zero and press Tab: must skip tab-neg (-1) and input-neg (-1) and land on tab-after (0).
  await app.focus(tabZeroTag);
  await app.waitForIdle();
  await app.press('tab');
  await app.waitForIdle();
  expect((await app.focusReadout())?.focusedTag).toBe(tabAfterTag);
  expect(await waitForText('focus-log', 'tab-after:true')).toBe(
    'tab-after:true',
  );

  // Programmatic .focus() via ref works on tabIndex={-1} View and TextInput.
  await app.getByTestId('btn-focus-neg-view').click();
  await app.waitForIdle();
  expect((await app.focusReadout())?.focusedTag).toBe(tabNegTag);

  await app.getByTestId('btn-focus-neg-input').click();
  await app.waitForIdle();
  expect((await app.focusReadout())?.focusedTag).toBe(inputNegTag);

  // Dynamically promote tab-neg from -1 to 0: Tab from tab-zero now visits tab-neg.
  await app.getByTestId('btn-promote-neg').click();
  await app.waitForIdle();
  await app.focus(tabZeroTag);
  await app.waitForIdle();
  await app.press('tab');
  await app.waitForIdle();
  expect((await app.focusReadout())?.focusedTag).toBe(tabNegTag);
});

test('Pressable exposes focused and hovered render-prop state, ignores bubbled child focus, clears hover on bare root, and reports focusVisible', async () => {
  const tabAfterTag = await tagOf('tab-after');
  const pressableTag = await tagOf('pressable-main');
  const childTag = await tagOf('pressable-child');

  // Tab into Pressable -> focused=true and onFocus.nativeEvent.focusVisible=true.
  await app.focus(tabAfterTag);
  await app.waitForIdle();
  await app.press('tab');
  await app.waitForIdle();
  expect((await app.focusReadout())?.focusedTag).toBe(pressableTag);
  expect(await waitForText('pressable-main-state', 'focused=true')).toContain(
    'focused=true',
  );
  expect(await waitForText('focus-log', 'pressable:true')).toBe(
    'pressable:true',
  );

  // Pointer click on Pressable after focusing elsewhere -> focusVisible=false.
  await app.focus(tabAfterTag);
  await app.waitForIdle();
  await app.getByTestId('pressable-main').click();
  await app.waitForIdle();
  expect(await waitForText('focus-log', 'pressable:false')).toBe(
    'pressable:false',
  );

  // Focusing nested child Pressable must NOT mark parent Pressable focused.
  await app.focus(childTag);
  await app.waitForIdle();
  expect(await waitForText('pressable-child-state', 'child=true')).toBe(
    'child=true',
  );
  expect(await waitForText('pressable-parent-state', 'parent=false')).toBe(
    'parent=false',
  );

  // Bare-root hover clear: hovering pressable-main sets hovered=true, moving onto
  // bare root clears hovered back to false.
  await app.getByTestId('pressable-main').hover();
  await app.waitForIdle();
  expect(await waitForText('pressable-main-state', 'hovered=true')).toContain(
    'hovered=true',
  );
  await app.mouseMove({ x: 950, y: 700 });
  await app.waitForIdle();
  expect(await waitForText('pressable-main-state', 'hovered=false')).toContain(
    'hovered=false',
  );
});

test('visible Modal with no focusable children blurs background TextInput while keeping Escape -> onRequestClose and focus restoration alive', async () => {
  const inputNegTag = await tagOf('input-neg');

  // Focus background TextInput, then open empty Modal via keyboard (F2) while
  // the TextInput still holds focus, proving the Modal mount itself blurs it.
  await app.getByTestId('btn-focus-neg-input').click();
  await app.waitForIdle();
  expect((await app.focusReadout())?.focusedTag).toBe(inputNegTag);

  await app.press('f2');
  await desktopExpect(app.getByTestId('empty-modal-body')).toBeVisible();
  await app.waitForIdle();
  expect((await app.focusReadout())?.focusedTag).not.toBe(inputNegTag);
  expect(await waitForText('input-status', 'blurs=')).not.toContain('blurs=0');

  // Typing while modal is open must not go into the background TextInput.
  await app.press('a');
  await app.waitForIdle();
  expect(await app.getByTestId('input-status').textContent()).toContain(
    'text= ',
  );

  // Pressing Escape must fire Modal onRequestClose and restore focus to input-neg!
  await app.press('escape');
  await app.waitForIdle();
  expect(await waitForText('modal-status', 'open=false closes=1')).toBe(
    'open=false closes=1',
  );
  await app.waitForIdle();
  expect((await app.focusReadout())?.focusedTag).toBe(inputNegTag);
});

test('DesktopWindow.saveFocus({ takeModalRestore: true }) owns modal restoration without racing automatic Modal restore', async () => {
  const tabZeroTag = await tagOf('tab-zero');

  // Focus tab-zero via Tab, then open a JS-owned Modal.
  await app.focus(await tagOf('tab-after'));
  await app.waitForIdle();
  await app.focus(tabZeroTag);
  await app.waitForIdle();

  await app.getByTestId('btn-open-modal-js-owned').click();
  await desktopExpect(app.getByTestId('empty-modal-body')).toBeVisible();
  expect(await waitForText('save-restore-status', 'saved:true')).toBe(
    'saved:true',
  );

  // Close modal via Escape: because JS claimed modal restore, Rust must NOT auto-restore tab-zero.
  await app.press('escape');
  await app.waitForIdle();
  expect(await waitForText('modal-status', 'open=false closes=2')).toBe(
    'open=false closes=2',
  );
  expect((await app.focusReadout())?.focusedTag).not.toBe(tabZeroTag);

  // Explicit saved.restore() restores tab-zero cleanly and resolves true.
  await app.getByTestId('btn-restore-saved').click();
  await app.waitForIdle();
  expect(await waitForText('save-restore-status', 'restored:true')).toBe(
    'restored:true',
  );
  expect((await app.focusReadout())?.focusedTag).toBe(tabZeroTag);

  // Same-commit useLayoutEffect cleanup restore when closing a JS-owned Modal
  // must flush ModalFocusState and succeed immediately without returning false.
  await app.getByTestId('btn-open-modal-layout-restore').click();
  await desktopExpect(app.getByTestId('empty-modal-body')).toBeVisible();
  expect(await waitForText('save-restore-status', 'layout-saved:true')).toBe(
    'layout-saved:true',
  );
  await app.press('escape');
  await app.waitForIdle();
  expect(await waitForText('modal-status', 'open=false closes=3')).toBe(
    'open=false closes=3',
  );
  expect(await waitForText('save-restore-status', 'layout-restored:true')).toBe(
    'layout-restored:true',
  );
  expect((await app.focusReadout())?.focusedTag).toBe(tabZeroTag);
});

test('role="menuitem" does not synthesize click on Enter/Space, and suppressKeyActivation guards button Enter activation', async () => {
  const menuItemTag = await tagOf('menuitem-btn');
  const actionBtnTag = await tagOf('action-btn');

  // Menuitem receives onKeyDown on Enter/Space with zero synthesized onPress.
  await app.focus(menuItemTag);
  await app.waitForIdle();
  await app.press('enter');
  await app.press('space');
  await app.waitForIdle();
  expect(await waitForText('menuitem-counts', 'p=0 k=2')).toBe('p=0 k=2');

  // Button activates on Enter normally, does not synthesize click while suppressed, and resumes after release.
  await app.focus(actionBtnTag);
  await app.waitForIdle();
  await app.press('enter');
  await app.waitForIdle();
  expect(await waitForText('action-counts', 'p=1 k=1')).toBe('p=1 k=1');

  await app.getByTestId('btn-suppress-enter').click();
  await app.waitForIdle();
  await app.focus(actionBtnTag);
  await app.waitForIdle();
  await app.press('enter');
  await app.waitForIdle();
  expect(await waitForText('action-counts', 'p=1 k=2')).toBe('p=1 k=2');

  await app.getByTestId('btn-release-suppress').click();
  await app.waitForIdle();
  await app.focus(actionBtnTag);
  await app.waitForIdle();
  await app.press('enter');
  await app.waitForIdle();
  expect(await waitForText('action-counts', 'p=2 k=3')).toBe('p=2 k=3');
});
