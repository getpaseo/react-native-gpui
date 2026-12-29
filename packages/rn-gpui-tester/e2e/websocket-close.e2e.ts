import { Buffer } from 'node:buffer';
import { createHash } from 'node:crypto';
import fs from 'node:fs';
import http from 'node:http';
import os from 'node:os';
import path from 'node:path';
import type { Duplex } from 'node:stream';
import { afterAll, beforeAll, expect, test } from 'vitest';
import {
  launchApp,
  expect as desktopExpect,
  type DesktopApp,
} from '@react-native-gpui/testing';

const WS_GUID = '258EAFA5-E914-47DA-95CA-C5AB0DC85B11';
const CYCLES = 64;
const BLACKHOLE_COUNT = 8;

function encodeFrame(opcode: number, payload: Buffer) {
  if (payload.length >= 126) {
    throw new Error(`payload too large for test frame: ${payload.length}`);
  }
  return Buffer.concat([Buffer.from([0x80 | opcode, payload.length]), payload]);
}

function attachWebSocketPeer(server: http.Server) {
  const sockets = new Set<Duplex>();
  server.on('upgrade', (request, socket) => {
    sockets.add(socket);
    // Aborted client sockets (such as /blackhole and /hang-upgrade) reset the
    // TCP connection on Windows, emitting ECONNRESET on the server socket.
    socket.on('error', () => {});
    socket.on('close', () => sockets.delete(socket));

    if (request.url === '/reject') {
      socket.end(
        'HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\nConnection: close\r\n\r\n',
      );
      return;
    }
    if (request.url === '/hang-upgrade') {
      // Accept TCP and read the HTTP Upgrade request, but never send HTTP 101.
      socket.resume();
      return;
    }
    const key = request.headers['sec-websocket-key'];
    if (typeof key !== 'string') {
      socket.destroy();
      return;
    }
    const accept = createHash('sha1')
      .update(key + WS_GUID)
      .digest('base64');
    socket.write(
      `HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: ${accept}\r\n\r\n`,
    );

    if (request.url === '/blackhole') {
      // Send one frame to confirm open, then ignore all incoming Close frames
      // and never close TCP.
      socket.write(encodeFrame(0x1, Buffer.from('ready')));
      socket.resume();
      return;
    }

    let buffer = Buffer.alloc(0);
    socket.on('data', chunk => {
      buffer = Buffer.concat([buffer, chunk]);
      while (buffer.length >= 2) {
        const opcode = buffer[0] & 0x0f;
        const masked = (buffer[1] & 0x80) !== 0;
        const length = buffer[1] & 0x7f;
        const headerLength = 2 + (masked ? 4 : 0);
        if (length >= 126 || buffer.length < headerLength + length) return;

        const payload = Buffer.from(
          buffer.subarray(headerLength, headerLength + length),
        );
        if (masked) {
          const mask = buffer.subarray(2, 6);
          for (let i = 0; i < payload.length; i += 1) {
            payload[i] ^= mask[i % 4];
          }
        }
        buffer = buffer.subarray(headerLength + length);

        if (opcode === 0x8) {
          if (!socket.writableEnded) {
            socket.end(encodeFrame(0x8, Buffer.from([0x03, 0xe8])));
          }
          return;
        }
        if (opcode === 0x1) {
          socket.write(encodeFrame(0x1, payload));
          if (request.url === '/remote-close') {
            const closePayload = Buffer.concat([
              Buffer.from([0x03, 0xe8]),
              Buffer.from('server done'),
            ]);
            socket.end(encodeFrame(0x8, closePayload));
            return;
          }
        }
      }
    });
  });
  return () => {
    for (const socket of sockets) socket.destroy();
  };
}

let app: DesktopApp;
let server: http.Server;
let closeSockets: (() => void) | undefined;
let wrapperDir: string | undefined;

beforeAll(async () => {
  server = http.createServer();
  closeSockets = attachWebSocketPeer(server);
  await new Promise<void>(resolve => server.listen(0, '127.0.0.1', resolve));
  const address = server.address();
  if (!address || typeof address === 'string') {
    throw new Error('Missing server address');
  }
  const binary = process.env.RN_GPUI_TEST_BINARY;
  let executable = binary;
  if (binary && process.platform !== 'win32') {
    wrapperDir = fs.mkdtempSync(path.join(os.tmpdir(), 'rn-gpui-ws-limit-'));
    const wrapper = path.join(wrapperDir, 'launch.sh');
    fs.writeFileSync(
      wrapper,
      `#!/bin/sh\nulimit -n 256\nexec ${JSON.stringify(binary)} "$@"\n`,
      { mode: 0o755 },
    );
    executable = wrapper;
  }
  app = await launchApp({
    executable,
    bundle: path.resolve(
      'packages/rn-gpui-tester/desktop/build/test-e2e.bundle',
    ),
    env: {
      RN_GPUI_MODULE: 'WebSocketCloseFixture',
      RN_GPUI_DEV_PORT: '1',
      RN_GPUI_TEST_FAKE_NATIVE_UI: '1',
    },
    initialProps: {
      baseUrl: `ws://127.0.0.1:${address.port}`,
      cycles: CYCLES,
      blackholeCount: BLACKHOLE_COUNT,
    },
    disableAnimations: true,
    offscreen: true,
  });
  await app.setWindowSize(800, 600);
  await desktopExpect(app.getByTestId('websocket-close-fixture')).toBeVisible();
});

afterAll(async () => {
  await app?.close();
  closeSockets?.();
  await new Promise<void>(resolve => server?.close(() => resolve()));
  if (wrapperDir) fs.rmSync(wrapperDir, { recursive: true, force: true });
});

test('failed, hung, blackhole, remotely closed, and locally closed WebSockets release cleanly without blocking JS', async () => {
  const expected = `passed:${CYCLES}:${BLACKHOLE_COUNT}`;
  await desktopExpect(app.getByTestId('websocket-close-status')).toHaveText(
    expected,
    45_000,
  );
  expect(await app.getByTestId('websocket-close-status').textContent()).toBe(
    expected,
  );
});
