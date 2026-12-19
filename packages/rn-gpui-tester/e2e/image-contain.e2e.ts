import fs from 'node:fs';
import path from 'node:path';
import { PNG } from 'pngjs';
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
      RN_GPUI_MODULE: 'RNGPUITester--image-contain',
      RN_GPUI_DEV_PORT: '1',
      RN_GPUI_TEST_FAKE_NATIVE_UI: '1',
    },
    disableAnimations: true,
    offscreen: true,
  });
  await app.setWindowSize(1000, 700);
  await desktopExpect(
    app.getByTestId('tester-screen-image-contain'),
  ).toBeVisible();
});

afterAll(() => app?.close());

// The boxes are #dddddd, so anything far from grey is the picture.
const isPicture = (r: number, g: number, b: number) =>
  Math.abs(r - 0xdd) + Math.abs(g - 0xdd) + Math.abs(b - 0xdd) > 150;

/** The picture inside an image box, in the box's own pixels. */
async function picture(testID: string) {
  // The pictures load asynchronously: wait for one to appear.
  let image = PNG.sync.read(await app.getByTestId(testID).screenshot());
  for (let attempt = 0; attempt < 50; attempt += 1) {
    if (bounds(image)) break;
    await new Promise(resolve => setTimeout(resolve, 100));
    image = PNG.sync.read(await app.getByTestId(testID).screenshot());
  }
  if (process.env.RN_GPUI_IMAGE_CONTAIN_ARTIFACTS) {
    fs.mkdirSync(process.env.RN_GPUI_IMAGE_CONTAIN_ARTIFACTS, {
      recursive: true,
    });
    fs.writeFileSync(
      path.join(process.env.RN_GPUI_IMAGE_CONTAIN_ARTIFACTS, `${testID}.png`),
      PNG.sync.write(image),
    );
  }
  const found = bounds(image);
  if (!found) throw new Error(`${testID} shows no picture`);
  return { ...found, width: image.width };
}

function bounds(image: PNG) {
  let left = image.width;
  let top = image.height;
  let right = -1;
  let bottom = -1;
  for (let y = 0; y < image.height; y += 1) {
    for (let x = 0; x < image.width; x += 1) {
      const at = (y * image.width + x) * 4;
      if (isPicture(image.data[at], image.data[at + 1], image.data[at + 2])) {
        left = Math.min(left, x);
        top = Math.min(top, y);
        right = Math.max(right, x + 1);
        bottom = Math.max(bottom, y + 1);
      }
    }
  }
  return right < 0 ? undefined : { left, top, right, bottom };
}

async function expectPicture(
  testID: string,
  boxWidth: number,
  expected: [number, number, number, number],
) {
  const { left, top, right, bottom, width } = await picture(testID);
  const scale = width / boxWidth;
  const actual = [left, top, right, bottom].map(edge => edge / scale);
  actual.forEach((edge, index) => {
    expect(Math.abs(edge - expected[index])).toBeLessThanOrEqual(1.5);
  });
}

test('contain letterboxes a landscape picture in a tall box', async () => {
  await expectPicture('contain-60x60', 60, [0, 15, 60, 45]);
});

test('contain fills a box of the picture ratio', async () => {
  await expectPicture('contain-100x50', 100, [0, 0, 100, 50]);
});

test('contain pillarboxes a landscape picture in a short wide box', async () => {
  await expectPicture('contain-200x60', 200, [40, 0, 160, 60]);
});

test('contain pillarboxes a landscape picture in a very wide box', async () => {
  await expectPicture('contain-320x40', 320, [120, 0, 200, 40]);
});

test('contain pillarboxes a portrait picture in a wide box', async () => {
  await expectPicture('contain-portrait-200x100', 200, [75, 0, 125, 100]);
});

test('cover fills the box', async () => {
  await expectPicture('cover-200x60', 200, [0, 0, 200, 60]);
});

test('stretch fills the box', async () => {
  await expectPicture('stretch-60x60', 60, [0, 0, 60, 60]);
});
