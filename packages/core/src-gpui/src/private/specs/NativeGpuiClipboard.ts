import type { TurboModule } from 'react-native';
import { TurboModuleRegistry } from 'react-native';

export type ClipboardImageFormat = 'png' | 'jpeg';

export type ClipboardImage = {
  readonly data: string;
  readonly mimeType: string;
  readonly width: number;
  readonly height: number;
};

export interface Spec extends TurboModule {
  readonly getConstants: () => {};
  readonly getString: () => Promise<string>;
  readonly setString: (content: string) => void;
  readonly hasImage: () => Promise<boolean>;
  readonly getImage: (
    format?: ClipboardImageFormat,
  ) => Promise<ClipboardImage | null>;
  readonly setImage: (base64Image: string) => Promise<void>;
  readonly setImageFromUri: (uri: string) => Promise<void>;
  readonly saveImageFromUri: (
    uri: string,
    suggestedName?: string | null,
  ) => Promise<string | null>;
}

export default TurboModuleRegistry.getEnforcing<Spec>('Clipboard');
