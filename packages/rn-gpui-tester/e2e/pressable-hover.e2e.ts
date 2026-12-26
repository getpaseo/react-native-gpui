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
      RN_GPUI_MODULE: 'PressableHoverFixture',
      RN_GPUI_DEV_PORT: '1',
      RN_GPUI_TEST_FAKE_NATIVE_UI: '1',
    },
    disableAnimations: true,
    // Lets a test move the pointer while a hover delay is still pending.
    idleOptions: { ignore: ['timers'] },
    offscreen: true,
  });
  await app.setWindowSize(800, 1200);
  await desktopExpect(app.getByTestId('pressable-hover-fixture')).toBeVisible();
});

afterAll(() => app?.close());

async function centerOf(testID: string) {
  const [{ frame }] = await app.query('testID', testID, true);
  const point = `${frame.x + frame.width / 2}x${frame.y + frame.height / 2}`;
  return `${point} ${point}`;
}

async function backgroundOf(testID: string) {
  const [node] = await app.query('testID', testID, true);
  return (
    ((await app.getProps(node.tag)) as { backgroundColor: number })
      .backgroundColor >>> 0
  );
}

test('Pressable exposes hovered to style and children render props and fires hover callbacks', async () => {
  const target = app.getByTestId('pressable-render-prop');
  const outside = app.getByTestId('pressable-outside');

  await desktopExpect(app.getByTestId('pressable-render-label')).toHaveText(
    'render idle',
  );
  expect(await backgroundOf('pressable-render-prop')).toBe(0xff3b82f6);

  await target.hover();
  await desktopExpect(app.getByTestId('pressable-render-label')).toHaveText(
    'render hovered',
  );
  expect(await backgroundOf('pressable-render-prop')).toBe(0xff22c55e);
  await desktopExpect(app.getByTestId('pressable-hover-count')).toHaveText('1');

  await outside.hover();
  await desktopExpect(app.getByTestId('pressable-render-label')).toHaveText(
    'render idle',
  );
  expect(await backgroundOf('pressable-render-prop')).toBe(0xff3b82f6);
  await desktopExpect(app.getByTestId('pressable-hover-count')).toHaveText('0');
});

test('disabled Pressable keeps hovered false in render props', async () => {
  const [disabled] = await app.query('testID', 'pressable-disabled', true);
  const top = (await app.menuBarState()).inset;
  await app.mouseMove({
    x: disabled.frame.x + disabled.frame.width / 2,
    y: disabled.frame.y + disabled.frame.height / 2 + top,
  });
  await app.waitForIdle();
  await desktopExpect(app.getByTestId('pressable-disabled-label')).toHaveText(
    'disabled idle',
  );
  expect(await backgroundOf('pressable-disabled')).toBe(0xff3b82f6);
  await app.getByTestId('pressable-outside').hover();
});

test('parent row stays hovered when pointer moves onto a nested Pressable', async () => {
  await app.getByTestId('pressable-parent-row').hover();
  await desktopExpect(app.getByTestId('pressable-row-label')).toHaveText(
    'row active',
  );
  expect(await backgroundOf('pressable-parent-row')).toBe(0xff22c55e);

  await app.getByTestId('pressable-nested-child').hover();
  await desktopExpect(app.getByTestId('pressable-row-label')).toHaveText(
    'row active',
  );
  expect(await backgroundOf('pressable-parent-row')).toBe(0xff22c55e);

  await app.getByTestId('pressable-outside').hover();
  await desktopExpect(app.getByTestId('pressable-row-label')).toHaveText(
    'row idle',
  );
  expect(await backgroundOf('pressable-parent-row')).toBe(0xff3b82f6);
});

test('Pressable delivers its pointer enter and leave handlers', async () => {
  const log = app.getByTestId('pressable-pointer-only-log');

  await app.getByTestId('pressable-pointer-only').hover();
  await desktopExpect(log).toHaveText('enter:mouse,');

  await app.getByTestId('pressable-outside').hover();
  await desktopExpect(log).toHaveText('enter:mouse,leave:mouse,');
});

test('pointer handlers fire once alongside render props that read hovered', async () => {
  const label = app.getByTestId('pressable-pointer-state-label');
  const log = app.getByTestId('pressable-pointer-state-log');

  await app.getByTestId('pressable-pointer-state').hover();
  await desktopExpect(label).toHaveText('state hovered');
  await desktopExpect(log).toHaveText('enter:mouse,');

  await app.getByTestId('pressable-outside').hover();
  await desktopExpect(label).toHaveText('state idle');
  await desktopExpect(log).toHaveText('enter:mouse,leave:mouse,');
});

test('pointer handlers are called on enter and leave without waiting for the hover delays', async () => {
  const log = app.getByTestId('pressable-pointer-hover-log');

  await app.getByTestId('pressable-pointer-hover').hover();
  await desktopExpect(log).toHaveText('enter:mouse,');

  await app.getByTestId('pressable-outside').hover();
  await desktopExpect(log).toHaveText('enter:mouse,leave:mouse,');
});

test('delayed onHoverIn and onHoverOut call the functions from the latest render', async () => {
  const log = app.getByTestId('pressable-latest-callback-log');

  await app.getByTestId('pressable-latest-callback').hover();
  await desktopExpect(log).toHaveText('in:2,');

  await app.getByTestId('pressable-outside').hover();
  await desktopExpect(log).toHaveText('in:2,out:3,');
});

test('unmounting before delayHoverIn ends cancels onHoverIn', async () => {
  await app.getByTestId('pressable-unmounting').hover();
  await desktopExpect(app.getByTestId('pressable-unmounting-log')).toHaveText(
    'unmounted,delay over,',
  );
});

test('delayHoverIn and delayHoverOut are cancelled by leaving or returning early', async () => {
  const target = app.getByTestId('pressable-hover-delays');
  const outside = app.getByTestId('pressable-outside');
  const log = app.getByTestId('pressable-hover-delays-log');

  const entered = `in:${await centerOf('pressable-hover-delays')},`;
  const left = `out:${await centerOf('pressable-outside')},`;

  await target.hover();
  await outside.hover();
  await desktopExpect(log).toHaveText(left);

  await target.hover();
  await desktopExpect(log).toHaveText(left + entered);
  await outside.hover();
  await target.hover();
  await desktopExpect(log).toHaveText(left + entered + entered);

  await outside.hover();
  await desktopExpect(log).toHaveText(left + entered + entered + left);
});

test('hover callbacks still run when the pointer handlers throw', async () => {
  // Kept last because allowErrors persists for the rest of the file.
  // On macOS, RuntimeScheduler catches the JSError via std::exception and
  // prefixes the message with "Non-js exception: ".
  const thrownHandlerError =
    process.platform === 'darwin'
      ? /ERROR rn_gpui_sys\] \[?Error: (?:Non-js exception: )?pointer (enter|leave) handler failed\]?\s*$|ERROR rn_gpui_sys\]\s+at .+ \(.*test-e2e\.bundle(:\d+){0,2}\)/u
      : /ERROR rn_gpui_sys\] (\[?Error: )?pointer (enter|leave) handler failed\]?\s*$|ERROR rn_gpui_sys\]\s+at .+ \(.*test-e2e\.bundle(:\d+){0,2}\)/u;
  app.allowErrors(thrownHandlerError);
  const log = app.getByTestId('pressable-throwing-handlers-log');

  await app.getByTestId('pressable-throwing-handlers').hover();
  await desktopExpect(log).toHaveText('hover-in,');

  await app.getByTestId('pressable-outside').hover();
  await desktopExpect(log).toHaveText('hover-in,hover-out,');
  expect(app.readLogs()).toContain('pointer enter handler failed');
  expect(app.readLogs()).toContain('pointer leave handler failed');
});
