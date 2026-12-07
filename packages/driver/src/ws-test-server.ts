/* eslint-disable no-bitwise */
import crypto from 'node:crypto';
import http from 'node:http';
import type { Duplex } from 'node:stream';

export type RpcRequest = {
  jsonrpc: string;
  id: number;
  method: string;
  params: Record<string, unknown>;
};

const WS_GUID = '258EAFA5-E914-47DA-95CA-C5AB0DC85B11';

function encodeWsFrame(opcode: number, payload: Buffer): Buffer {
  const len = payload.length;
  let header: Buffer;
  if (len < 126) {
    header = Buffer.from([0x80 | opcode, len]);
  } else if (len < 65536) {
    header = Buffer.alloc(4);
    header[0] = 0x80 | opcode;
    header[1] = 126;
    header.writeUInt16BE(len, 2);
  } else {
    header = Buffer.alloc(10);
    header[0] = 0x80 | opcode;
    header[1] = 127;
    header.writeBigUInt64BE(BigInt(len), 2);
  }
  return Buffer.concat([header, payload]);
}

function decodeWsFrames(buffer: Buffer): {
  frames: Array<{ opcode: number; payload: Buffer }>;
  rest: Buffer;
} {
  const frames: Array<{ opcode: number; payload: Buffer }> = [];
  let offset = 0;
  while (offset + 2 <= buffer.length) {
    const first = buffer[offset];
    const second = buffer[offset + 1];
    const opcode = first & 0x0f;
    const masked = (second & 0x80) !== 0;
    let payloadLen = second & 0x7f;
    let pos = offset + 2;
    if (payloadLen === 126) {
      if (pos + 2 > buffer.length) break;
      payloadLen = buffer.readUInt16BE(pos);
      pos += 2;
    } else if (payloadLen === 127) {
      if (pos + 8 > buffer.length) break;
      payloadLen = Number(buffer.readBigUInt64BE(pos));
      pos += 8;
    }
    const maskLen = masked ? 4 : 0;
    if (pos + maskLen + payloadLen > buffer.length) break;
    const mask = masked ? buffer.subarray(pos, pos + 4) : null;
    pos += maskLen;
    const raw = Buffer.from(buffer.subarray(pos, pos + payloadLen));
    if (mask) {
      for (let i = 0; i < raw.length; i++) raw[i] ^= mask[i % 4];
    }
    frames.push({ opcode, payload: raw });
    offset = pos + payloadLen;
  }
  return { frames, rest: buffer.subarray(offset) };
}

export async function startMockDriverServer(
  handler: (req: RpcRequest) => unknown,
): Promise<{
  endpoint: string;
  requests: RpcRequest[];
  close: () => Promise<void>;
}> {
  const requests: RpcRequest[] = [];
  const sockets = new Set<Duplex>();
  const server = http.createServer();

  server.on('upgrade', (req, socket) => {
    const key = req.headers['sec-websocket-key'];
    if (typeof key !== 'string') {
      socket.destroy();
      return;
    }
    const accept = crypto
      .createHash('sha1')
      .update(`${key}${WS_GUID}`)
      .digest('base64');
    socket.write(
      [
        'HTTP/1.1 101 Switching Protocols',
        'Upgrade: websocket',
        'Connection: Upgrade',
        `Sec-WebSocket-Accept: ${accept}`,
        '',
        '',
      ].join('\r\n'),
    );
    sockets.add(socket);
    let pending: Buffer = Buffer.alloc(0);
    socket.on('data', chunk => {
      pending = Buffer.concat([pending, chunk]);
      const decoded = decodeWsFrames(pending);
      pending = Buffer.from(decoded.rest);
      for (const frame of decoded.frames) {
        if (frame.opcode === 0x8) {
          socket.end(encodeWsFrame(0x8, Buffer.alloc(0)));
          continue;
        }
        if (frame.opcode === 0x9) {
          socket.write(encodeWsFrame(0xa, frame.payload));
          continue;
        }
        if (frame.opcode !== 0x1) continue;
        const parsed = JSON.parse(frame.payload.toString('utf8')) as RpcRequest;
        requests.push(parsed);
        const reply = handler(parsed);
        socket.write(
          encodeWsFrame(0x1, Buffer.from(JSON.stringify(reply), 'utf8')),
        );
      }
    });
    socket.on('close', () => sockets.delete(socket));
  });

  await new Promise<void>(resolve => server.listen(0, '127.0.0.1', resolve));
  const address = server.address();
  if (!address || typeof address === 'string') {
    throw new Error('Failed to bind mock WebSocket server');
  }
  return {
    endpoint: `ws://127.0.0.1:${address.port}`,
    requests,
    close: async () => {
      for (const socket of sockets) socket.destroy();
      await new Promise<void>(resolve => server.close(() => resolve()));
    },
  };
}
