import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { afterEach, describe, expect, it } from 'vitest';
import { SessionStore } from './session.js';

const tempDirs: string[] = [];

function makeTempDir(): string {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'agent-gpui-session-'));
  tempDirs.push(dir);
  return dir;
}

afterEach(() => {
  while (tempDirs.length > 0) {
    const dir = tempDirs.pop();
    if (dir) fs.rmSync(dir, { recursive: true, force: true });
  }
});

describe('SessionStore', () => {
  it('saves, loads, lists, and clears session JSON files', () => {
    const dir = makeTempDir();
    const store = new SessionStore(dir);

    expect(store.load()).toBeNull();

    store.save('default', {
      endpoint: 'ws://127.0.0.1:4567',
      token: 'tok-1',
      pid: 1234,
      refs: {
        '@e1': {
          ref: '@e1',
          tag: 55,
          component: 'View',
          testID: 'ok',
          role: 'button',
          label: 'OK',
          text: 'OK',
          focused: false,
          disabled: false,
          selected: false,
          checked: null,
        },
      },
      lastSnapshot: '@e1 [button] "OK" #ok',
    });

    const loaded = store.load();
    expect(loaded?.endpoint).toBe('ws://127.0.0.1:4567');
    expect(loaded?.refs['@e1']?.tag).toBe(55);

    store.save('agent2', {
      endpoint: 'ws://127.0.0.1:4568',
      token: 'tok-2',
      refs: {},
    });

    expect(
      store
        .list()
        .map(item => item.name)
        .sort(),
    ).toEqual(['agent2', 'default']);

    expect(store.clear('default')).toBe(true);
    expect(store.load('default')).toBeNull();
    expect(store.clear('default')).toBe(false);
  });

  it('uses AGENT_GPUI_SESSION_DIR when no explicit dir is passed', () => {
    const dir = makeTempDir();
    const prev = process.env.AGENT_GPUI_SESSION_DIR;
    process.env.AGENT_GPUI_SESSION_DIR = dir;
    try {
      const store = new SessionStore();
      expect(store.dir).toBe(dir);
    } finally {
      if (prev === undefined) delete process.env.AGENT_GPUI_SESSION_DIR;
      else process.env.AGENT_GPUI_SESSION_DIR = prev;
    }
  });

  it('rejects invalid session names with path separators', () => {
    const store = new SessionStore(makeTempDir());
    expect(() => store.load('../evil')).toThrow(/Invalid session name/);
    expect(() => store.load('a/b')).toThrow(/Invalid session name/);
  });
});
