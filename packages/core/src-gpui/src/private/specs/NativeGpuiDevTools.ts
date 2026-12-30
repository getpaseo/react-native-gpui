import type { TurboModule } from 'react-native';
import { TurboModuleRegistry } from 'react-native';

export type LocalInspectorStatus = {
  running: boolean;
  supported: boolean;
  port: number | null;
  wsUrl: string | null;
  devtoolsUrl: string | null;
  jsonUrl: string | null;
  clientCount: number;
};

export type PerfTraceResult = {
  dir: string;
  jsProfilePath: string | null;
  nativeFramesPath: string;
  chromeTracePath: string;
  durationMs: number;
  frameCount: number;
  lateFrames: number;
  maxDrawMs: number;
  reloaded: boolean;
};

export type StartInspectorOptions = {
  port?: number;
};

export type CapturePerfTraceOptions = {
  durationMs?: number;
};

export interface Spec extends TurboModule {
  getInspectorStatus(): Promise<LocalInspectorStatus>;
  startInspector(options: StartInspectorOptions): Promise<LocalInspectorStatus>;
  stopInspector(): Promise<LocalInspectorStatus>;
  capturePerfTrace(options: CapturePerfTraceOptions): Promise<PerfTraceResult>;
  openTracesFolder(): Promise<void>;

  addListener(eventName: string): void;
  removeListeners(count: number): void;
}

export default TurboModuleRegistry.getEnforcing<Spec>('GpuiDevTools');
