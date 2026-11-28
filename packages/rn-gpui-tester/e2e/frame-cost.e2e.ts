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
      RN_GPUI_MODULE: 'RNGPUITester--frame-cost',
      RN_GPUI_DEV_PORT: '1',
      RN_GPUI_TEST_FAKE_NATIVE_UI: '1',
    },
    disableAnimations: true,
    // The spinner's native driver keeps the app busy while it turns.
    idleOptions: { ignore: ['animations'] },
    offscreen: true,
  });
  await app.setWindowSize(800, 600);
  await desktopExpect(
    app.getByTestId('tester-screen-frame-cost'),
  ).toBeVisible();
});

afterAll(() => app?.close());

async function showRows(rows: number) {
  await app.getByTestId(`frame-cost-rows-${rows}`).click();
  await desktopExpect(app.getByTestId('frame-cost-count')).toHaveText(
    `${rows} rows`,
  );
}

/** The work one tick of the spinner's animated transform costs. */
async function spinnerTick() {
  await app.getByTestId('frame-cost-spin').click();
  await new Promise(resolve => setTimeout(resolve, 300));
  await app.hostCounters({ reset: true });
  await new Promise(resolve => setTimeout(resolve, 500));
  const counters = await app.hostCounters({ reset: true });
  await app.getByTestId('frame-cost-stop').click();
  expect(counters.animatedPropsApplied).toBeGreaterThan(5);
  return {
    walked: counters.inheritedNodesWalked / counters.animatedPropsApplied,
    copied: counters.snapshotsCopied / counters.animatedPropsApplied,
  };
}

test('an animated transform tick walks only the animated node, however many nodes are mounted', async () => {
  await showRows(100);
  const small = await spinnerTick();
  await showRows(500);
  const large = await spinnerTick();
  console.log(
    `per tick: 100 rows walked ${small.walked} copied ${small.copied}; 500 rows walked ${large.walked} copied ${large.copied}`,
  );
  expect(small.walked).toBe(1);
  expect(large.walked).toBe(1);
  expect(small.copied).toBe(1);
  expect(large.copied).toBe(1);
});
