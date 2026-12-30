/**
 * `DevTools` — localhost V8 CDP inspector control and on-demand performance
 * trace capture.
 *
 * @format
 */

import { DeviceEventEmitter } from 'react-native';
import NativeGpuiDevTools from '../specs/NativeGpuiDevTools';
import type {
  CapturePerfTraceOptions,
  LocalInspectorStatus,
  PerfTraceResult,
  StartInspectorOptions,
} from '../specs/NativeGpuiDevTools';
import { nativeRequest } from './index';
import type { Subscription } from './windows';

export type {
  CapturePerfTraceOptions,
  LocalInspectorStatus,
  PerfTraceResult,
  StartInspectorOptions,
};

export interface PerfTraceCapturedFiles {
  nativeFrames: string;
  jsProfile: string | null;
  chromeTrace: string;
}

export interface PerfTraceCapturedEvent extends PerfTraceResult {
  summary: Record<string, unknown>;
  files: PerfTraceCapturedFiles;
}

const TRACE_CAPTURED_EVENT = 'gpuiDesktop:traceCaptured';

function request<T>(
  run: (native: NonNullable<typeof NativeGpuiDevTools>) => Promise<T>,
): Promise<T> {
  return nativeRequest('GpuiDevTools', check => run(check(NativeGpuiDevTools)));
}

export const DevTools = {
  getInspectorStatus(): Promise<LocalInspectorStatus> {
    return request(native => native.getInspectorStatus());
  },

  startInspector(
    options?: StartInspectorOptions,
  ): Promise<LocalInspectorStatus> {
    return request(native => native.startInspector(options ?? {}));
  },

  stopInspector(): Promise<LocalInspectorStatus> {
    return request(native => native.stopInspector());
  },

  capturePerfTrace(
    options?: CapturePerfTraceOptions,
  ): Promise<PerfTraceResult> {
    return request(native => native.capturePerfTrace(options ?? {}));
  },

  openTracesFolder(): Promise<void> {
    return request(native => native.openTracesFolder());
  },

  onTraceCaptured(
    handler: (event: PerfTraceCapturedEvent) => void,
  ): Subscription {
    const subscription = DeviceEventEmitter.addListener(
      TRACE_CAPTURED_EVENT,
      (event: PerfTraceCapturedEvent) => {
        if (event != null) {
          handler(event);
        }
      },
    );
    return { remove: () => subscription.remove() };
  },
};
