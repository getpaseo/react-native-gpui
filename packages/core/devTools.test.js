/**
 * Unit tests for the `@react-native-gpui/core/desktop` `DevTools` API.
 *
 * @format
 */

import { beforeEach, describe, expect, test, vi } from 'vitest';

const getInspectorStatus = vi.fn();
const startInspector = vi.fn();
const stopInspector = vi.fn();
const capturePerfTrace = vi.fn();
const openTracesFolder = vi.fn();

vi.mock('react-native', () => ({
  DeviceEventEmitter: {
    addListener: () => ({ remove: () => {} }),
  },
  TurboModuleRegistry: {
    getEnforcing: () => ({}),
    get: () => ({}),
  },
  AppRegistry: {},
}));

vi.mock('./src-gpui/src/private/specs/NativeGpuiDevTools', () => ({
  default: {
    getInspectorStatus: (...args) => getInspectorStatus(...args),
    startInspector: (...args) => startInspector(...args),
    stopInspector: (...args) => stopInspector(...args),
    capturePerfTrace: (...args) => capturePerfTrace(...args),
    openTracesFolder: (...args) => openTracesFolder(...args),
  },
}));

vi.mock('./src-gpui/src/private/desktop/index', () => ({
  nativeRequest: async (_name, run) =>
    run(mod => {
      if (!mod) throw new Error('missing');
      return mod;
    }),
}));

const stoppedStatus = {
  running: false,
  supported: true,
  port: null,
  wsUrl: null,
  devtoolsUrl: null,
  jsonUrl: null,
  clientCount: 0,
};

const runningStatus = {
  running: true,
  supported: true,
  port: 9229,
  wsUrl: 'ws://127.0.0.1:9229/ws/abc',
  devtoolsUrl:
    'devtools://devtools/bundled/inspector.html?ws=127.0.0.1:9229/ws/abc',
  jsonUrl: 'http://127.0.0.1:9229/json/list',
  clientCount: 1,
};

const sampleTrace = {
  dir: '/tmp/traces/trace-20261230-154500',
  jsProfilePath: '/tmp/traces/trace-20261230-154500/js.cpuprofile',
  nativeFramesPath: '/tmp/traces/trace-20261230-154500/gpui-frames.json',
  chromeTracePath: '/tmp/traces/trace-20261230-154500/trace.json',
  durationMs: 5002.4,
  frameCount: 287,
  lateFrames: 14,
  maxDrawMs: 41.2,
  reloaded: false,
};

let DevTools;

beforeEach(async () => {
  getInspectorStatus.mockReset();
  startInspector.mockReset();
  stopInspector.mockReset();
  capturePerfTrace.mockReset();
  openTracesFolder.mockReset();
  ({ DevTools } = await import('./src-gpui/src/private/desktop/devTools'));
});

describe('DevTools', () => {
  test('getInspectorStatus returns inspector status from native module', async () => {
    getInspectorStatus.mockResolvedValue(stoppedStatus);
    await expect(DevTools.getInspectorStatus()).resolves.toEqual(stoppedStatus);
    expect(getInspectorStatus).toHaveBeenCalledTimes(1);
  });

  test('startInspector forwards optional port and defaults to empty options', async () => {
    startInspector.mockResolvedValue(runningStatus);
    await expect(DevTools.startInspector()).resolves.toEqual(runningStatus);
    expect(startInspector).toHaveBeenLastCalledWith({});

    await expect(DevTools.startInspector({ port: 9333 })).resolves.toEqual(
      runningStatus,
    );
    expect(startInspector).toHaveBeenLastCalledWith({ port: 9333 });
  });

  test('stopInspector calls native stopInspector', async () => {
    stopInspector.mockResolvedValue(stoppedStatus);
    await expect(DevTools.stopInspector()).resolves.toEqual(stoppedStatus);
    expect(stopInspector).toHaveBeenCalledTimes(1);
  });

  test('capturePerfTrace forwards optional durationMs and returns PerfTraceResult', async () => {
    capturePerfTrace.mockResolvedValue(sampleTrace);
    await expect(DevTools.capturePerfTrace()).resolves.toEqual(sampleTrace);
    expect(capturePerfTrace).toHaveBeenLastCalledWith({});

    await expect(
      DevTools.capturePerfTrace({ durationMs: 1000 }),
    ).resolves.toEqual(sampleTrace);
    expect(capturePerfTrace).toHaveBeenLastCalledWith({ durationMs: 1000 });
  });

  test('openTracesFolder calls native openTracesFolder', async () => {
    openTracesFolder.mockResolvedValue(undefined);
    await expect(DevTools.openTracesFolder()).resolves.toBeUndefined();
    expect(openTracesFolder).toHaveBeenCalledTimes(1);
  });
});
