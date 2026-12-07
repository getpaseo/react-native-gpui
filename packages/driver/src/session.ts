import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import type { SessionData } from './types.js';

export const DEFAULT_SESSION_NAME = 'default';

export function resolveSessionDir(overrideDir?: string): string {
  return (
    overrideDir ??
    process.env.AGENT_GPUI_SESSION_DIR ??
    path.join(os.homedir(), '.cache', 'agent-gpui')
  );
}

function validateSessionName(name: string): string {
  if (
    !name ||
    !/^[A-Za-z0-9._-]+$/u.test(name) ||
    name === '.' ||
    name === '..'
  ) {
    throw new Error(`Invalid session name "${name}"`);
  }
  return name;
}

export class SessionStore {
  readonly dir: string;

  constructor(dir?: string) {
    this.dir = resolveSessionDir(dir);
  }

  pathFor(name = DEFAULT_SESSION_NAME): string {
    return path.join(this.dir, `${validateSessionName(name)}.json`);
  }

  load(name = DEFAULT_SESSION_NAME): SessionData | null {
    const filePath = this.pathFor(name);
    if (!fs.existsSync(filePath)) return null;
    const raw = fs.readFileSync(filePath, 'utf8');
    return JSON.parse(raw) as SessionData;
  }

  save(name = DEFAULT_SESSION_NAME, data: SessionData): string {
    const filePath = this.pathFor(name);
    fs.mkdirSync(this.dir, { recursive: true });
    fs.writeFileSync(filePath, `${JSON.stringify(data, null, 2)}\n`, 'utf8');
    return filePath;
  }

  clear(name = DEFAULT_SESSION_NAME): boolean {
    const filePath = this.pathFor(name);
    if (!fs.existsSync(filePath)) return false;
    fs.unlinkSync(filePath);
    return true;
  }

  list(): Array<{ name: string; data: SessionData }> {
    if (!fs.existsSync(this.dir)) return [];
    const results: Array<{ name: string; data: SessionData }> = [];
    for (const entry of fs.readdirSync(this.dir)) {
      if (!entry.endsWith('.json')) continue;
      const name = entry.slice(0, -5);
      try {
        const data = this.load(name);
        if (data) results.push({ name, data });
      } catch {
        // Ignore unreadable or corrupt session files during listing.
      }
    }
    return results;
  }
}
