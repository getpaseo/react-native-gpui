/**
 * Unit tests for the `@react-native-gpui/core/desktop` `DevTools` API.
 *
 * @format
 */

import { beforeEach, describe, expect, test, vi } from 'vitest';

const listeners = new Map();
const mockNative = {
  getInspectorStatus: vi.fn(),
  startInspector: vi.fn(),
  stopInspector: vi.fn(),
  capturePerfTrace: vi.fn(),
  openTracesFolder: vi.fn(),
};
let activeNativeModule = mockNative;

vi.mock('react-native', () => ({
  DeviceEventEmitter: {
    addListener: (name, listener) => {
      const set = listeners.get(name) ?? new Set();
      set.add(listener);
      listeners.set(name, set);
      return { remove: () => set.delete(listener) };
    },
  },
  TurboModuleRegistry: {
    get: name => (name === 'GpuiDevTools' ? activeNativeModule : null),
    getEnforcing: () => {
      throw new Error('NativeGpuiDevTools must not use getEnforcing');
    },
  },
  AppRegistry: {},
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

function emit(name, payload) {
  listeners.get(name)?.forEach(listener => listener(payload));
}

let DevTools;
let DesktopError;

beforeEach(async () => {
  vi.resetModules();
  listeners.clear();
  activeNativeModule = mockNative;
  mockNative.getInspectorStatus.mockReset();
  mockNative.startInspector.mockReset();
  mockNative.stopInspector.mockReset();
  mockNative.capturePerfTrace.mockReset();
  mockNative.openTracesFolder.mockReset();
  ({ DesktopError } = await import('./src-gpui/src/private/desktop/index'));
  ({ DevTools } = await import('./src-gpui/src/private/desktop/devTools'));
});

describe('DevTools', () => {
  test('getInspectorStatus returns inspector status from native module', async () => {
    mockNative.getInspectorStatus.mockResolvedValue(stoppedStatus);
    await expect(DevTools.getInspectorStatus()).resolves.toEqual(stoppedStatus);
    expect(mockNative.getInspectorStatus).toHaveBeenCalledTimes(1);
  });

  test('startInspector forwards optional port and defaults to empty options', async () => {
    mockNative.startInspector.mockResolvedValue(runningStatus);
    await expect(DevTools.startInspector()).resolves.toEqual(runningStatus);
    expect(mockNative.startInspector).toHaveBeenLastCalledWith({});

    await expect(DevTools.startInspector({ port: 9333 })).resolves.toEqual(
      runningStatus,
    );
    expect(mockNative.startInspector).toHaveBeenLastCalledWith({ port: 9333 });
  });

  test('stopInspector calls native stopInspector', async () => {
    mockNative.stopInspector.mockResolvedValue(stoppedStatus);
    await expect(DevTools.stopInspector()).resolves.toEqual(stoppedStatus);
    expect(mockNative.stopInspector).toHaveBeenCalledTimes(1);
  });

  test('capturePerfTrace forwards optional durationMs and returns PerfTraceResult', async () => {
    mockNative.capturePerfTrace.mockResolvedValue(sampleTrace);
    await expect(DevTools.capturePerfTrace()).resolves.toEqual(sampleTrace);
    expect(mockNative.capturePerfTrace).toHaveBeenLastCalledWith({});

    await expect(
      DevTools.capturePerfTrace({ durationMs: 1000 }),
    ).resolves.toEqual(sampleTrace);
    expect(mockNative.capturePerfTrace).toHaveBeenLastCalledWith({
      durationMs: 1000,
    });
  });

  test('openTracesFolder calls native openTracesFolder', async () => {
    mockNative.openTracesFolder.mockResolvedValue(undefined);
    await expect(DevTools.openTracesFolder()).resolves.toBeUndefined();
    expect(mockNative.openTracesFolder).toHaveBeenCalledTimes(1);
  });

  test('onTraceCaptured subscribes to gpuiDesktop:traceCaptured and unsubscribes cleanly', () => {
    const received = [];
    const sub = DevTools.onTraceCaptured(event => received.push(event));
    const event = {
      ...sampleTrace,
      summary: { frameCount: 287 },
      files: {
        nativeFrames: sampleTrace.nativeFramesPath,
        jsProfile: sampleTrace.jsProfilePath,
        chromeTrace: sampleTrace.chromeTracePath,
      },
    };
    emit('gpuiDesktop:traceCaptured', event);
    expect(received).toEqual([event]);

    sub.remove();
    emit('gpuiDesktop:traceCaptured', event);
    expect(received).toHaveLength(1);
  });

  test('rejects with DesktopError("unsupported") without throwing at import when native module is absent', async () => {
    vi.resetModules();
    activeNativeModule = null;
    const { DesktopError: MissingDesktopError } =
      await import('./src-gpui/src/private/desktop/index');
    const { DevTools: MissingDevTools } =
      await import('./src-gpui/src/private/desktop/devTools');

    for (const call of [
      () => MissingDevTools.getInspectorStatus(),
      () => MissingDevTools.startInspector(),
      () => MissingDevTools.stopInspector(),
      () => MissingDevTools.capturePerfTrace(),
      () => MissingDevTools.openTracesFolder(),
    ]) {
      await expect(call()).rejects.toThrow(MissingDesktopError);
      await expect(call()).rejects.toMatchObject({ code: 'unsupported' });
    }
    expect(DesktopError).toBeDefined();
  });
});
