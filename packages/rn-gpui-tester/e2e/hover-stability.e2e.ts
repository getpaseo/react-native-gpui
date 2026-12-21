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
      RN_GPUI_MODULE: 'HoverStabilityFixture',
      RN_GPUI_DEV_PORT: '1',
      RN_GPUI_TEST_FAKE_NATIVE_UI: '1',
    },
    disableAnimations: true,
    offscreen: true,
  });
  await app.setWindowSize(600, 320);
  await desktopExpect(app.getByTestId('hover-stability-target')).toBeVisible();
});

afterAll(() => app?.close());

const sleep = (ms: number) => new Promise(resolve => setTimeout(resolve, ms));

test('a pointer jittering under a pointerEvents none overlay stays hovered', async () => {
  const [target] = await app.query('testID', 'hover-stability-target', true);
  const top = (await app.menuBarState()).inset;
  const x = target.frame.x + target.frame.width / 2;
  const y = target.frame.y + target.frame.height / 2 + top;
  // Longer than the highlight delay, with a move well inside it each time.
  for (let move = 0; move < 12; move += 1) {
    await app.mouseMove({ x: x + (move % 2), y });
    await sleep(50);
  }
  await app.waitForIdle();
  await desktopExpect(app.getByTestId('hover-stability-enters')).toHaveText(
    'hover-ins: 1',
  );
  await desktopExpect(app.getByTestId('hover-stability-state')).toHaveText(
    'highlighted',
  );
});

test('a scroll view with invisible hover actions scrolls smoothly with coarse boundaries', async () => {
  const [scroll] = await app.query('testID', 'hover-stability-scroll', true);
  const props = (await app.getProps(scroll.tag)) as {
    scrollStrategy: string | null;
  };
  expect(props.scrollStrategy).toBe('ManualOffset');
  await app.scroll(scroll.tag, 0, -3, 4, 'moved', 16);
  await app.waitForIdle();
  await app.layoutStats({ reset: true });
  await app.scroll(scroll.tag, 0, -3, 30, 'moved', 16);
  await app.waitForIdle();
  const stats = await app.layoutStats({ reset: true });
  expect(stats.layersDemoted).toBe(0);
  expect(stats.boundaryEntityCount).toBeLessThanOrEqual(4);
});
