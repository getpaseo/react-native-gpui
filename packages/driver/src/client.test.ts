import { afterEach, describe, expect, it } from 'vitest';
import { connectGpuiDriver } from './client.js';
import { startMockDriverServer } from './ws-test-server.js';

const cleanups: Array<() => Promise<void>> = [];

afterEach(async () => {
  while (cleanups.length > 0) {
    const fn = cleanups.pop();
    if (fn) await fn();
  }
});

describe('GpuiDriverClient', () => {
  it('connects, sends token-authenticated JSON-RPC requests, and handles hello', async () => {
    const server = await startMockDriverServer(req => {
      if (req.params.token !== 'secret-token') {
        return {
          jsonrpc: '2.0',
          id: req.id,
          error: { code: -32001, message: 'invalid test-driver token' },
        };
      }
      if (req.method === 'hello') {
        return {
          jsonrpc: '2.0',
          id: req.id,
          result: { protocol: 1, platform: 'desktop', scale: 2, capture: true },
        };
      }
      if (req.method === 'logs') {
        return {
          jsonrpc: '2.0',
          id: req.id,
          result: {
            entries: [
              {
                seq: 1,
                timestampMs: 1000,
                level: 'info',
                target: 'rn_gpui_sys',
                message: 'hello world',
              },
            ],
            nextSeq: 2,
            dropped: 0,
          },
        };
      }
      if (req.method === 'screenshot') {
        return {
          jsonrpc: '2.0',
          id: req.id,
          result: { png: Buffer.from('PNGDATA').toString('base64') },
        };
      }
      return { jsonrpc: '2.0', id: req.id, result: { dispatched: true } };
    });
    cleanups.push(server.close);

    const client = await connectGpuiDriver({
      endpoint: server.endpoint,
      token: 'secret-token',
    });
    expect(client.hello.protocol).toBe(1);
    expect(client.hello.scale).toBe(2);

    const logs = await client.logs({ limit: 10 });
    expect(logs.entries).toHaveLength(1);
    expect(logs.entries[0]?.message).toBe('hello world');

    await client.keyDown('Control');
    await client.press('Tab');
    await client.keyUp('Control');
    await client.modifiers({ shift: true });

    const png = await client.screenshot(42);
    expect(png.toString('utf8')).toBe('PNGDATA');

    client.disconnect();

    expect(server.requests.map(r => r.method)).toEqual([
      'hello',
      'logs',
      'keyDown',
      'press',
      'keyUp',
      'modifiers',
      'screenshot',
    ]);
    expect(server.requests[2]?.params).toEqual({
      key: 'Control',
      token: 'secret-token',
    });
    expect(server.requests[5]?.params).toEqual({
      shift: true,
      token: 'secret-token',
    });
  });

  it('rejects when JSON-RPC error or result.error is returned', async () => {
    const server = await startMockDriverServer(req => {
      if (req.method === 'hello') {
        return { jsonrpc: '2.0', id: req.id, result: { protocol: 1 } };
      }
      if (req.method === 'click') {
        return {
          jsonrpc: '2.0',
          id: req.id,
          result: { error: 'click target is disabled' },
        };
      }
      return {
        jsonrpc: '2.0',
        id: req.id,
        error: { code: -32601, message: 'unknown method' },
      };
    });
    cleanups.push(server.close);

    const client = await connectGpuiDriver({
      endpoint: server.endpoint,
      token: 'tok',
    });
    await expect(client.click(99)).rejects.toThrow('click target is disabled');
    await expect(client.request('nope')).rejects.toThrow('unknown method');
    client.disconnect();
  });
});
