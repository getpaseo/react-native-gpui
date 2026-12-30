/**
 * `DevTools` — localhost V8 CDP inspector control and on-demand performance
 * trace capture.
 *
 * @format
 */

import NativeGpuiDevTools from '../specs/NativeGpuiDevTools';
import type {
  CapturePerfTraceOptions,
  LocalInspectorStatus,
  PerfTraceResult,
  StartInspectorOptions,
} from '../specs/NativeGpuiDevTools';
import { nativeRequest } from './index';

export type {
  CapturePerfTraceOptions,
  LocalInspectorStatus,
  PerfTraceResult,
  StartInspectorOptions,
};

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
};
