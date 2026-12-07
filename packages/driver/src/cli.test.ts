import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { afterEach, describe, expect, it } from 'vitest';
import { runCli } from './cli.js';
import { startMockDriverServer } from './ws-test-server.js';

async function startFakeAppServer() {
  let buttonText = 'Submit';
  const server = await startMockDriverServer(parsed => {
    let result: unknown = { ok: true };
    switch (parsed.method) {
      case 'hello':
        result = { protocol: 1, platform: 'desktop', scale: 2, capture: true };
        break;
      case 'tree':
        result = {
          surface: 1,
          generation: 1,
          children: [
            {
              tag: 10,
              component: 'ScrollView',
              testID: 'scroller',
              text: '',
              role: '',
              label: '',
              interactive: true,
              contentSize: [800, 1600],
              scrollOffset: [0, 0],
              frame: [0, 0, 800, 600],
              children: [
                {
                  tag: 11,
                  component: 'TextInput',
                  testID: 'email',
                  text: 'old@test.dev',
                  role: '',
                  label: 'Email',
                  interactive: true,
                  frame: [20, 20, 200, 32],
                  children: [],
                },
                {
                  tag: 12,
                  component: 'View',
                  testID: 'submit-btn',
                  text: buttonText,
                  role: 'button',
                  label: '',
                  interactive: true,
                  frame: [20, 70, 120, 32],
                  children: [],
                },
              ],
            },
          ],
        };
        break;
      case 'focusReadout':
        result = {
          mirrorIsFocused: true,
          focusedTag: 11,
          focusedNode: {
            tag: 11,
            testID: 'email',
            component: 'TextInput',
            role: '',
            label: 'Email',
          },
        };
        break;
      case 'query':
        if (parsed.params.by === 'testID' && parsed.params.value === 'email') {
          result = [
            {
              tag: 11,
              component: 'TextInput',
              testID: 'email',
              text: 'old@test.dev',
              role: '',
              label: 'Email',
              frame: { x: 20, y: 20, width: 200, height: 32 },
              visible: true,
              enabled: true,
              state: { disabled: false, selected: false, checked: null },
            },
          ];
        } else if (
          parsed.params.by === 'text' &&
          parsed.params.value === 'Submitted'
        ) {
          result = [
            {
              tag: 12,
              component: 'View',
              testID: 'submit-btn',
              text: buttonText,
              role: 'button',
              label: '',
              frame: { x: 20, y: 70, width: 120, height: 32 },
              visible: true,
              enabled: true,
              state: { disabled: false, selected: false, checked: null },
            },
          ];
        } else {
          result = [];
        }
        break;
      case 'getProps':
        result = {
          tag: parsed.params.tag,
          component: parsed.params.tag === 11 ? 'TextInput' : 'View',
          testID: parsed.params.tag === 11 ? 'email' : 'submit-btn',
          text: parsed.params.tag === 11 ? 'old@test.dev' : buttonText,
          frame:
            parsed.params.tag === 11
              ? { x: 20, y: 20, width: 200, height: 32 }
              : { x: 20, y: 70, width: 120, height: 32 },
        };
        break;
      case 'click':
        buttonText = 'Submitted';
        result = { clicked: true };
        break;
      case 'type':
        result = { typed: true };
        break;
      case 'drag':
        result = { dragged: true, steps: 8 };
        break;
      case 'scroll':
        result = { dispatched: true };
        break;
      case 'waitForIdle':
        result = { idle: true, stableFrames: 2, busySources: [] };
        break;
      case 'getPerfMonitor':
        result = {
          enabled: true,
          uiFps: 60,
          jsFps: 60,
          memoryBytes: 1024,
          mountedViews: 3,
          lastMountMs: 1.5,
        };
        break;
      case 'layoutStats':
        result = { frames: 10, views: 3 };
        break;
      case 'logs':
        result = {
          entries: [
            {
              seq: 1,
              timestampMs: 1234,
              level: 'info',
              target: 'rn_gpui_sys',
              message: 'mounted root',
            },
          ],
          nextSeq: 2,
          dropped: 0,
        };
        break;
      case 'screenshot':
        result = { png: Buffer.from('FAKEPNG').toString('base64') };
        break;
      case 'windowClose':
        result = { closed: true };
        break;
    }
    return { jsonrpc: '2.0', id: parsed.id, result };
  });
  return {
    endpoint: server.endpoint,
    calls: server.requests,
    close: server.close,
  };
}

const cleanups: Array<() => Promise<void> | void> = [];

afterEach(async () => {
  while (cleanups.length > 0) {
    const fn = cleanups.pop();
    if (fn) await fn();
  }
});

async function invoke(argv: string[], sessionDir: string) {
  let stdout = '';
  let stderr = '';
  const code = await runCli(argv, {
    sessionDir,
    stdout: text => {
      stdout += text;
    },
    stderr: text => {
      stderr += text;
    },
  });
  return { code, stdout, stderr };
}

describe('agent-gpui CLI', () => {
  it('supports connect -> snapshot -i -> interact -> diff -> get -> logs -> perf -> screenshot -> close', async () => {
    const srv = await startFakeAppServer();
    cleanups.push(srv.close);

    const sessionDir = fs.mkdtempSync(
      path.join(os.tmpdir(), 'agent-gpui-cli-'),
    );
    cleanups.push(() =>
      fs.rmSync(sessionDir, { recursive: true, force: true }),
    );

    const rConnect = await invoke(
      ['--session', 's1', 'connect', srv.endpoint, '--token', 'tok'],
      sessionDir,
    );
    expect(rConnect.code).toBe(0);

    const rSnap = await invoke(
      ['--session', 's1', 'snapshot', '-i', '--json'],
      sessionDir,
    );
    expect(rSnap.code).toBe(0);
    const snapJson = JSON.parse(rSnap.stdout);
    expect(snapJson.refs['@e2']?.tag).toBe(11);
    expect(snapJson.refs['@e3']?.tag).toBe(12);

    const rFill = await invoke(
      ['--session', 's1', 'fill', '#email', 'new@test.dev'],
      sessionDir,
    );
    expect(rFill.code).toBe(0);

    const rKeys = await invoke(
      ['--session', 's1', 'keydown', 'Control'],
      sessionDir,
    );
    expect(rKeys.code).toBe(0);
    await invoke(['--session', 's1', 'press', 'Tab'], sessionDir);
    await invoke(['--session', 's1', 'keyup', 'Control'], sessionDir);

    const rClick = await invoke(
      ['--session', 's1', 'click', '@e3'],
      sessionDir,
    );
    expect(rClick.code).toBe(0);

    const rDiff = await invoke(
      ['--session', 's1', 'diff', 'snapshot'],
      sessionDir,
    );
    expect(rDiff.code).toBe(0);
    expect(rDiff.stdout).toContain('- @e3 [button] "Submit" #submit-btn');
    expect(rDiff.stdout).toContain('+ @e3 [button] "Submitted" #submit-btn');

    const rText = await invoke(
      ['--session', 's1', 'get', 'text', '@e3', '--json'],
      sessionDir,
    );
    expect(JSON.parse(rText.stdout).text).toBe('Submitted');

    const rBounds = await invoke(
      ['--session', 's1', 'get', 'bounds', '@e3', '--json'],
      sessionDir,
    );
    expect(JSON.parse(rBounds.stdout).bounds).toEqual({
      x: 20,
      y: 70,
      width: 120,
      height: 32,
    });

    const rFocus = await invoke(
      ['--session', 's1', 'get', 'focus', '--json'],
      sessionDir,
    );
    expect(JSON.parse(rFocus.stdout).focusedTag).toBe(11);

    const rScroll = await invoke(
      ['--session', 's1', 'scroll', 'down', '250'],
      sessionDir,
    );
    expect(rScroll.code).toBe(0);
    const scrollCall = srv.calls.find(c => c.method === 'scroll');
    expect(scrollCall?.params.tag).toBe(10);
    expect(scrollCall?.params.dy).toBe(-250);

    const rPerf = await invoke(
      ['--session', 's1', 'perf', '--json'],
      sessionDir,
    );
    expect(JSON.parse(rPerf.stdout).perfMonitor.uiFps).toBe(60);

    const rLogs = await invoke(
      ['--session', 's1', 'logs', '--limit', '5', '--json'],
      sessionDir,
    );
    expect(JSON.parse(rLogs.stdout).entries[0].message).toBe('mounted root');

    const shotPath = path.join(sessionDir, 'shot.png');
    const rShot = await invoke(
      ['--session', 's1', 'screenshot', shotPath],
      sessionDir,
    );
    expect(rShot.code).toBe(0);
    expect(fs.readFileSync(shotPath, 'utf8')).toBe('FAKEPNG');

    const rWait = await invoke(
      ['--session', 's1', 'wait', '--text', 'Submitted'],
      sessionDir,
    );
    expect(rWait.code).toBe(0);

    const rClose = await invoke(['--session', 's1', 'close'], sessionDir);
    expect(rClose.code).toBe(0);
    expect(fs.existsSync(path.join(sessionDir, 's1.json'))).toBe(false);
  });

  it('supports open with child process spawn, drag, pointer/focus commands, wait modes, and session list', async () => {
    const tmp = fs.mkdtempSync(path.join(os.tmpdir(), 'agent-gpui-open-'));
    cleanups.push(() => fs.rmSync(tmp, { recursive: true, force: true }));

    const mockExe = path.join(tmp, 'mock-gpui-app.mjs');
    const envDump = path.join(tmp, 'env.json');
    fs.writeFileSync(
      mockExe,
      `#!/usr/bin/env node
import crypto from 'node:crypto';
import fs from 'node:fs';
import http from 'node:http';

const token = process.env.RN_GPUI_TEST_DRIVER_TOKEN;
fs.writeFileSync(${JSON.stringify(envDump)}, JSON.stringify({
  driver: process.env.RN_GPUI_TEST_DRIVER,
  offscreen: process.env.RN_GPUI_TEST_OFFSCREEN,
  bundle: process.env.RN_GPUI_BUNDLE,
  custom: process.env.MY_VAR,
  args: process.argv.slice(2),
}));

const WS_GUID = '258EAFA5-E914-47DA-95CA-C5AB0DC85B11';
function encode(op, payload) {
  const len = payload.length;
  const h = len < 126 ? Buffer.from([0x80 | op, len]) : Buffer.from([0x80 | op, 126, len >> 8, len & 0xff]);
  return Buffer.concat([h, payload]);
}
function decode(buf) {
  const frames = [];
  let off = 0;
  while (off + 2 <= buf.length) {
    const op = buf[off] & 0x0f;
    const masked = (buf[off + 1] & 0x80) !== 0;
    let len = buf[off + 1] & 0x7f;
    let pos = off + 2;
    if (len === 126) { len = buf.readUInt16BE(pos); pos += 2; }
    const mask = masked ? buf.subarray(pos, pos + 4) : null;
    if (masked) pos += 4;
    if (pos + len > buf.length) break;
    const raw = Buffer.from(buf.subarray(pos, pos + len));
    if (mask) for (let i = 0; i < raw.length; i++) raw[i] ^= mask[i % 4];
    frames.push({ op, payload: raw });
    off = pos + len;
  }
  return { frames, rest: buf.subarray(off) };
}

const server = http.createServer();
server.on('upgrade', (req, sock) => {
  const accept = crypto.createHash('sha1').update(req.headers['sec-websocket-key'] + WS_GUID).digest('base64');
  sock.write('HTTP/1.1 101 Switching Protocols\\r\\nUpgrade: websocket\\r\\nConnection: Upgrade\\r\\nSec-WebSocket-Accept: ' + accept + '\\r\\n\\r\\n');
  let buf = Buffer.alloc(0);
  sock.on('data', chunk => {
    buf = Buffer.concat([buf, chunk]);
    const { frames, rest } = decode(buf);
    buf = rest;
    for (const f of frames) {
      if (f.op === 8) { sock.end(encode(8, Buffer.alloc(0))); continue; }
      if (f.op !== 1) continue;
      const msg = JSON.parse(f.payload.toString('utf8'));
      if (msg.params?.token !== token) {
        sock.write(encode(1, Buffer.from(JSON.stringify({ jsonrpc: '2.0', id: msg.id, error: { message: 'bad token' } }))));
        continue;
      }
      let result = { ok: true };
      if (msg.method === 'hello') result = { protocol: 1, platform: 'desktop', scale: 1 };
      else if (msg.method === 'waitForIdle') result = { idle: true, stableFrames: 2, busySources: [] };
      else if (msg.method === 'tree') result = { surface: 1, generation: 1, children: [{ tag: 1, component: 'View', testID: 'root', text: '', role: '', label: '', frame: [0,0,100,100], children: [{ tag: 2, component: 'View', testID: 'src', text: 'A', role: 'button', label: '', interactive: true, frame: [0,0,40,40], children: [] }, { tag: 3, component: 'View', testID: 'dst', text: 'B', role: 'button', label: '', interactive: true, frame: [50,0,40,40], children: [] }] }] };
      else if (msg.method === 'focusReadout') result = { focusedTag: null };
      else if (msg.method === 'query') result = [{ tag: msg.params.value === 'src' ? 2 : 3, component: 'View', testID: msg.params.value, text: 'A', role: 'button', label: '', frame: { x: 0, y: 0, width: 40, height: 40 }, visible: true, enabled: true, state: { disabled: false, selected: false, checked: null } }];
      else if (msg.method === 'drag') result = { dragged: true, steps: 4 };
      else if (msg.method === 'windowClose') { result = { closed: true }; setTimeout(() => process.exit(0), 20); }
      sock.write(encode(1, Buffer.from(JSON.stringify({ jsonrpc: '2.0', id: msg.id, result }))));
    }
  });
});
server.listen(0, '127.0.0.1', () => {
  const addr = server.address();
  console.log('RN_GPUI_TEST_DRIVER_PORT=' + addr.port);
});
setInterval(() => {}, 1000);
`,
      { mode: 0o755 },
    );

    const sessionDir = path.join(tmp, 'sessions');
    const logPath = path.join(tmp, 'app.log');
    const bundlePath = path.join(tmp, 'index.bundle');
    fs.writeFileSync(bundlePath, '');

    const rOpen = await invoke(
      [
        '--session',
        'spawned',
        'open',
        mockExe,
        '--bundle',
        bundlePath,
        '--env',
        'MY_VAR=hello',
        '--log',
        logPath,
        '--json',
        '--',
        '--extra-arg',
      ],
      sessionDir,
    );
    expect(rOpen.code).toBe(0);
    const openData = JSON.parse(rOpen.stdout);
    expect(openData.pid).toBeGreaterThan(0);

    const dumpedEnv = JSON.parse(fs.readFileSync(envDump, 'utf8'));
    expect(dumpedEnv.driver).toBe('1');
    expect(dumpedEnv.offscreen).toBe('1');
    expect(dumpedEnv.bundle).toBe(bundlePath);
    expect(dumpedEnv.custom).toBe('hello');
    expect(dumpedEnv.args).toEqual(['--extra-arg']);

    const rList = await invoke(['session', 'list', '--json'], sessionDir);
    expect(JSON.parse(rList.stdout).sessions).toHaveLength(1);

    await invoke(
      ['--session', 'spawned', 'snapshot', '-s', '#root'],
      sessionDir,
    );
    expect(
      (await invoke(['--session', 'spawned', 'mousedown', '@e2'], sessionDir))
        .code,
    ).toBe(0);
    expect(
      (await invoke(['--session', 'spawned', 'mouseup', '@e2'], sessionDir))
        .code,
    ).toBe(0);
    expect(
      (await invoke(['--session', 'spawned', 'hover', '@e2'], sessionDir)).code,
    ).toBe(0);
    expect(
      (await invoke(['--session', 'spawned', 'focus', '@e2'], sessionDir)).code,
    ).toBe(0);
    expect(
      (
        await invoke(
          ['--session', 'spawned', 'drag', '#src', '#dst', '--steps', '4'],
          sessionDir,
        )
      ).code,
    ).toBe(0);
    expect(
      (await invoke(['--session', 'spawned', 'wait', '--idle'], sessionDir))
        .code,
    ).toBe(0);
    expect(
      (await invoke(['--session', 'spawned', 'wait', '#src'], sessionDir)).code,
    ).toBe(0);
    expect(
      (await invoke(['--session', 'spawned', 'wait', '5'], sessionDir)).code,
    ).toBe(0);

    const rClose = await invoke(['--session', 'spawned', 'close'], sessionDir);
    expect(rClose.code).toBe(0);
  });
});
