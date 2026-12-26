import type { CodegenTypes, TurboModule } from 'react-native';
import { TurboModuleRegistry } from 'react-native';

export interface Spec extends TurboModule {
  startPointerDrag(
    tag?: CodegenTypes.Int32,
    windowId?: CodegenTypes.Int32,
  ): number;
  stopPointerDrag(sessionId: number): boolean;

  addListener(eventName: string): void;
  removeListeners(count: number): void;
}

export default TurboModuleRegistry.get<Spec>('GpuiPointerDrag');
