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
      RN_GPUI_MODULE: 'RNGPUITester--popover-max-height',
      RN_GPUI_DEV_PORT: '1',
      RN_GPUI_TEST_FAKE_NATIVE_UI: '1',
    },
    disableAnimations: true,
    offscreen: true,
  });
  await app.setWindowSize(1024, 768);
  await desktopExpect(app.getByTestId('detail-popover')).toBeVisible();
});

afterAll(() => app?.close());

async function node(testID: string) {
  const [found] = await app.query('testID', testID, true);
  return found;
}

test('absolute maxHeight popovers constrain tall flex: 1 + ScrollView children and shrink short ones', async () => {
  // Initial state: SHORT detail (44 + 120 + 68 + 2 border = 234)
  expect((await node('detail-popover')).frame.height).toBe(234);
  expect((await node('detail-popover-view')).frame.height).toBe(232);
  expect((await node('detail-body')).frame.height).toBe(188);
  expect((await node('detail-scroll')).frame.height).toBe(120);
  expect((await node('detail-content')).frame.height).toBe(120);
  expect((await node('detail-footer')).frame.height).toBe(68);

  // Tall list popover (700 content clamped to 440 -> scroll viewport 438, scrollable)
  const listTallPopover = await node('list-tall-popover');
  const listTallScroll = await node('list-tall-scroll');
  const listTallContent = await node('list-tall-content');
  expect(listTallPopover.frame.height).toBe(440);
  expect(listTallScroll.frame.height).toBe(438);
  expect(listTallContent.frame.height).toBe(700);
  await app.scroll(listTallScroll.tag, 0, -120);
  await app.waitForIdle();
  expect(Number((await node('list-tall-offset')).text)).toBeGreaterThan(0);

  // Short list popover (160 + 2 border = 162)
  expect((await node('list-short-popover')).frame.height).toBe(162);
  expect((await node('list-short-scroll')).frame.height).toBe(160);
  expect((await node('list-short-content')).frame.height).toBe(160);

  // Short static popover (96 + 2 border = 98)
  expect((await node('static-short-popover')).frame.height).toBe(98);
  expect((await node('static-short-view')).frame.height).toBe(96);

  // Tall static popover (900 content clamped to 440 -> footer stays visible inside 440)
  const staticTallPopover = await node('static-tall-popover');
  const staticTallBody = await node('static-tall-body');
  const staticTallFooter = await node('static-tall-footer');
  expect(staticTallPopover.frame.height).toBe(440);
  expect(staticTallBody.frame.height).toBe(326);
  expect(
    staticTallFooter.frame.y + staticTallFooter.frame.height,
  ).toBeLessThanOrEqual(
    staticTallPopover.frame.y + staticTallPopover.frame.height,
  );
});

test('dynamic SHORT -> TALL -> SHORT transitions constrain and scroll tall detail then shrink back', async () => {
  // Transition SHORT -> TALL (content 120 -> 700)
  const tallBtn = await node('set-tall');
  await app.click(tallBtn.tag);
  await app.waitForIdle();

  const popover = await node('detail-popover');
  const popoverView = await node('detail-popover-view');
  const detailBody = await node('detail-body');
  const detailScroll = await node('detail-scroll');
  const detailContent = await node('detail-content');
  const detailFooter = await node('detail-footer');

  expect(popover.frame.height).toBe(440);
  expect(popoverView.frame.height).toBe(438);
  expect(detailBody.frame.height).toBe(394);
  expect(detailScroll.frame.height).toBe(326);
  expect(detailContent.frame.height).toBe(700);
  expect(detailScroll.frame.height).toBeLessThan(detailContent.frame.height);
  expect(detailFooter.frame.height).toBe(68);
  expect(detailFooter.frame.y + detailFooter.frame.height).toBeLessThanOrEqual(
    popover.frame.y + popover.frame.height,
  );

  // Verify the ScrollView actually scrolls (max_scroll > 0)
  await app.scroll(detailScroll.tag, 0, -150);
  await app.waitForIdle();
  expect(Number((await node('detail-offset')).text)).toBeGreaterThan(0);

  // Transition TALL -> SHORT (content 700 -> 120)
  const shortBtn = await node('set-short');
  await app.click(shortBtn.tag);
  await app.waitForIdle();

  expect((await node('detail-popover')).frame.height).toBe(234);
  expect((await node('detail-popover-view')).frame.height).toBe(232);
  expect((await node('detail-body')).frame.height).toBe(188);
  expect((await node('detail-scroll')).frame.height).toBe(120);
});
