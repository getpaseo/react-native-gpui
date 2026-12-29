/**
 * `Clipboard` — system clipboard text/image access and native image saving.
 *
 * @format
 */

import NativeGpuiClipboard from '../specs/NativeGpuiClipboard';
import type {
  ClipboardImage,
  ClipboardImageFormat,
} from '../specs/NativeGpuiClipboard';
import { nativeRequest } from './index';

export type { ClipboardImage, ClipboardImageFormat };

function request<T>(
  run: (native: NonNullable<typeof NativeGpuiClipboard>) => Promise<T>,
): Promise<T> {
  return nativeRequest('Clipboard', check => run(check(NativeGpuiClipboard)));
}

export const Clipboard = {
  getString(): Promise<string> {
    return request(native => native.getString());
  },

  setString(content: string): void {
    NativeGpuiClipboard.setString(content);
  },

  hasImage(): Promise<boolean> {
    return request(native => native.hasImage());
  },

  getImage(format?: ClipboardImageFormat): Promise<ClipboardImage | null> {
    return request(native => native.getImage(format));
  },

  setImage(base64Image: string): Promise<void> {
    return request(native => native.setImage(base64Image));
  },

  setImageFromUri(uri: string): Promise<void> {
    return request(native => native.setImageFromUri(uri));
  },

  saveImageFromUri(
    uri: string,
    suggestedName?: string | null,
  ): Promise<string | null> {
    return request(native => native.saveImageFromUri(uri, suggestedName));
  },
};
