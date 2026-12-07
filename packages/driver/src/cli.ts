#!/usr/bin/env node
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import {
  connectGpuiDriver,
  GpuiDriverClient,
  launchGpuiApp,
} from './client.js';
import { DEFAULT_SESSION_NAME, SessionStore } from './session.js';
import { diffSnapshots, projectSnapshot } from './snapshot.js';
import { parseTarget, resolveTarget } from './target.js';
import type { SessionData, TreeNode } from './types.js';

export type CliIo = {
  sessionDir?: string;
  stdout?: (text: string) => void;
  stderr?: (text: string) => void;
};

type GlobalFlags = {
  session: string;
  json: boolean;
  help: boolean;
  rest: string[];
};

const HELP_TEXT = `agent-gpui - Drive React Native GPUI apps from the command line

Usage:
  agent-gpui [flags] <command> [args]

Session Commands:
  open <executable> [--bundle <path>] [--env K=V ...] [--headed] [--offscreen] [--log <path>] [--timeout <ms>] [--disable-animations] [-- ...args]
  connect <ws-url> --token <token>
  close
  session list

Inspection:
  snapshot [-i] [-s <target>] [-b|--bounds]
  diff snapshot
  get text <target>
  get bounds <target>
  get focus
  perf
  logs [--limit <n>] [--level <level>] [--clear]

Interaction:
  click <target> [--button left|right|middle] [--count <n>]
  mousedown <target> [--button left|right|middle]
  mouseup <target> [--button left|right|middle]
  hover <target>
  fill <target> <text>
  type <target> <text>
  press <key>
  keydown <key>
  keyup <key>
  drag <src> <dst> [--steps <n>] [--duration <ms>]
  scroll <up|down|left|right|dx,dy> [amount] [--on <target>]
  focus <target>

Wait & Capture:
  wait <target|--idle|--text <str>|<ms>> [--timeout <ms>]
  screenshot [path] [--tag <target>]

Global Flags:
  --session <name>   Session name (default: "default" or $AGENT_GPUI_SESSION)
  --json             Machine-readable JSON output
  --help, -h         Show help

Targets:
  @eN                Ref from last snapshot (e.g. @e1)
  #<testID>          Element testID (e.g. #submit-btn)
  testID:<id>        Explicit element testID
  tag:<n>            Numeric node tag (e.g. tag:42)
`;

function parseGlobalFlags(argv: string[]): GlobalFlags {
  let session = process.env.AGENT_GPUI_SESSION ?? DEFAULT_SESSION_NAME;
  let json = false;
  let help = false;
  const rest: string[] = [];

  for (let i = 0; i < argv.length; i++) {
    const arg = argv[i];
    if (arg === '--') {
      rest.push(...argv.slice(i));
      break;
    }
    if (arg === '--session') {
      const value = argv[++i];
      if (!value) throw new Error('--session requires a name');
      session = value;
    } else if (arg === '--json') {
      json = true;
    } else if (arg === '--help' || arg === '-h') {
      help = true;
    } else {
      rest.push(arg);
    }
  }
  return { session, json, help, rest };
}

function takeOption(args: string[], flag: string): string | undefined {
  const index = args.indexOf(flag);
  if (index < 0) return undefined;
  const value = args[index + 1];
  if (value === undefined) throw new Error(`${flag} requires a value`);
  args.splice(index, 2);
  return value;
}

function takeAllOptions(args: string[], flag: string): string[] {
  const values: string[] = [];
  for (;;) {
    const index = args.indexOf(flag);
    if (index < 0) break;
    const value = args[index + 1];
    if (value === undefined) throw new Error(`${flag} requires a value`);
    values.push(value);
    args.splice(index, 2);
  }
  return values;
}

function takeFlag(args: string[], ...flags: string[]): boolean {
  let found = false;
  for (const flag of flags) {
    let idx = args.indexOf(flag);
    while (idx >= 0) {
      args.splice(idx, 1);
      found = true;
      idx = args.indexOf(flag);
    }
  }
  return found;
}

function requireSession(store: SessionStore, sessionName: string): SessionData {
  const session = store.load(sessionName);
  if (!session) {
    throw new Error(
      `No active session "${sessionName}". Run "agent-gpui open <executable>" or "agent-gpui connect <ws-url> --token <token>" first.`,
    );
  }
  return session;
}

function findScrollableTag(nodes: TreeNode[]): number | null {
  for (const node of nodes) {
    if (node.component === 'ScrollView' || node.contentSize != null) {
      return node.tag;
    }
    const nested = findScrollableTag(node.children ?? []);
    if (nested !== null) return nested;
  }
  return nodes[0]?.tag ?? null;
}

function parseScrollVector(args: string[]): { dx: number; dy: number } {
  const dirOrVec = args[0];
  if (!dirOrVec) {
    throw new Error(
      'scroll requires a direction (up|down|left|right) or dx,dy',
    );
  }
  if (dirOrVec.includes(',')) {
    const [dxRaw, dyRaw] = dirOrVec.split(',');
    const dx = Number(dxRaw);
    const dy = Number(dyRaw);
    if (!Number.isFinite(dx) || !Number.isFinite(dy)) {
      throw new Error(`Invalid scroll vector "${dirOrVec}"`);
    }
    return { dx, dy };
  }
  const amount = args[1] !== undefined ? Number(args[1]) : 300;
  if (!Number.isFinite(amount)) {
    throw new Error(`Invalid scroll amount "${args[1]}"`);
  }
  switch (dirOrVec) {
    case 'down':
      return { dx: 0, dy: -amount };
    case 'up':
      return { dx: 0, dy: amount };
    case 'right':
      return { dx: -amount, dy: 0 };
    case 'left':
      return { dx: amount, dy: 0 };
    default:
      throw new Error(
        `Unknown scroll direction "${dirOrVec}". Expected up, down, left, right, or dx,dy.`,
      );
  }
}

function printOutput(
  stdout: (text: string) => void,
  jsonMode: boolean,
  payload: unknown,
  humanText: string,
): void {
  if (jsonMode) {
    stdout(`${JSON.stringify(payload, null, 2)}\n`);
  } else if (humanText) {
    stdout(humanText.endsWith('\n') ? humanText : `${humanText}\n`);
  }
}

async function withSessionClient<T>(
  store: SessionStore,
  sessionName: string,
  fn: (client: GpuiDriverClient, session: SessionData) => Promise<T>,
): Promise<T> {
  const session = requireSession(store, sessionName);
  const client = await connectGpuiDriver({
    endpoint: session.endpoint,
    token: session.token,
  });
  try {
    return await fn(client, session);
  } finally {
    client.disconnect();
  }
}

export async function runCli(argv: string[], io: CliIo = {}): Promise<number> {
  const stdout = io.stdout ?? (text => process.stdout.write(text));
  const stderr = io.stderr ?? (text => process.stderr.write(text));
  const store = new SessionStore(io.sessionDir);

  try {
    const flags = parseGlobalFlags(argv);
    if (flags.help || flags.rest.length === 0) {
      stdout(HELP_TEXT);
      return 0;
    }

    const args = [...flags.rest];
    const command = args.shift()!;

    if (command === 'open') {
      const dashDash = args.indexOf('--');
      const appArgs = dashDash >= 0 ? args.splice(dashDash).slice(1) : [];
      const executable = args.shift();
      if (!executable) {
        throw new Error('open requires <executable>');
      }
      const bundle = takeOption(args, '--bundle');
      const logFile = takeOption(args, '--log');
      const timeoutRaw = takeOption(args, '--timeout');
      const headed = takeFlag(args, '--headed');
      const offscreen = takeFlag(args, '--offscreen');
      const disableAnimations = takeFlag(args, '--disable-animations');
      const envEntries = takeAllOptions(args, '--env');
      const env: Record<string, string> = {};
      for (const entry of envEntries) {
        const eq = entry.indexOf('=');
        if (eq <= 0)
          throw new Error(`Invalid --env entry "${entry}"; expected K=V`);
        env[entry.slice(0, eq)] = entry.slice(eq + 1);
      }

      const client = await launchGpuiApp({
        executable,
        bundle,
        logFile,
        headed,
        offscreen: offscreen || !headed,
        disableAnimations,
        env,
        args: appArgs,
        timeout: timeoutRaw ? Number(timeoutRaw) : undefined,
      });
      const sessionData: SessionData = {
        endpoint: client.endpoint,
        token: client.token,
        pid: client.pid,
        logFile: client.logFile,
        executable,
        refs: {},
      };
      store.save(flags.session, sessionData);
      client.disconnect();
      printOutput(
        stdout,
        flags.json,
        {
          session: flags.session,
          endpoint: sessionData.endpoint,
          pid: sessionData.pid,
          logFile: sessionData.logFile,
          hello: client.hello,
        },
        `Connected session "${flags.session}" (${sessionData.endpoint}${sessionData.pid ? `, pid ${sessionData.pid}` : ''})`,
      );
      return 0;
    }

    if (command === 'connect') {
      const endpoint = args.shift();
      const token = takeOption(args, '--token');
      if (!endpoint || !token) {
        throw new Error('connect requires <ws-url> --token <token>');
      }
      const client = await connectGpuiDriver({ endpoint, token });
      const sessionData: SessionData = {
        endpoint,
        token,
        refs: {},
      };
      store.save(flags.session, sessionData);
      client.disconnect();
      printOutput(
        stdout,
        flags.json,
        { session: flags.session, endpoint, hello: client.hello },
        `Connected session "${flags.session}" (${endpoint})`,
      );
      return 0;
    }

    if (command === 'session') {
      const sub = args.shift();
      if (sub === 'list') {
        const sessions = store.list().map(item => ({
          session: item.name,
          endpoint: item.data.endpoint,
          pid: item.data.pid ?? null,
        }));
        printOutput(
          stdout,
          flags.json,
          { sessions },
          sessions.length === 0
            ? 'No active sessions'
            : sessions
                .map(
                  s =>
                    `${s.session}: ${s.endpoint}${s.pid ? ` (pid ${s.pid})` : ''}`,
                )
                .join('\n'),
        );
        return 0;
      }
      throw new Error(`Unknown session subcommand "${sub ?? ''}"`);
    }

    if (command === 'close') {
      const session = store.load(flags.session);
      if (session) {
        try {
          const client = await connectGpuiDriver({
            endpoint: session.endpoint,
            token: session.token,
            timeout: 2_000,
          });
          try {
            await client.windowClose(0, false);
          } catch {
            // Ignore window close errors during teardown.
          } finally {
            client.disconnect();
          }
        } catch {
          // Process may already be gone.
        }
        if (session.pid) {
          try {
            process.kill(session.pid, 'SIGTERM');
          } catch {
            // Process already exited.
          }
        }
      }
      const cleared = store.clear(flags.session);
      printOutput(
        stdout,
        flags.json,
        { session: flags.session, closed: true, cleared },
        `Closed session "${flags.session}"`,
      );
      return 0;
    }

    if (command === 'snapshot') {
      const interactive = takeFlag(args, '-i', '--interactive');
      const includeBounds = takeFlag(args, '-b', '--bounds');
      const scopeRaw = takeOption(args, '-s') ?? takeOption(args, '--scope');

      return await withSessionClient(
        store,
        flags.session,
        async (client, session) => {
          const [tree, focus] = await Promise.all([
            client.tree(),
            client.focusReadout(),
          ]);
          let scopeTag: number | undefined;
          let scopeTestId: string | undefined;
          if (scopeRaw !== undefined) {
            const parsedScope = parseTarget(scopeRaw);
            if (parsedScope.kind === 'ref') {
              scopeTag = (await resolveTarget(scopeRaw, client, session.refs))
                .tag;
            } else if (parsedScope.kind === 'tag') {
              scopeTag = parsedScope.tag;
            } else {
              scopeTestId = parsedScope.testID;
            }
          }
          const snapshotOptions = {
            interactive,
            scopeTag,
            scopeTestId,
            includeBounds,
          };
          const projected = projectSnapshot(tree, focus, snapshotOptions);
          store.save(flags.session, {
            ...session,
            refs: projected.refs,
            lastSnapshot: projected.text,
            lastSnapshotOptions: snapshotOptions,
          });
          printOutput(
            stdout,
            flags.json,
            {
              snapshot: projected.text,
              refs: projected.refs,
              nodes: projected.nodes,
            },
            projected.text || '(empty snapshot)',
          );
          return 0;
        },
      );
    }

    if (command === 'diff') {
      const sub = args.shift();
      if (sub !== 'snapshot') {
        throw new Error(`Unknown diff subcommand "${sub ?? ''}"`);
      }
      return await withSessionClient(
        store,
        flags.session,
        async (client, session) => {
          const [tree, focus] = await Promise.all([
            client.tree(),
            client.focusReadout(),
          ]);
          const current = projectSnapshot(
            tree,
            focus,
            session.lastSnapshotOptions ?? {},
          );
          const diff = diffSnapshots(session.lastSnapshot ?? '', current);
          printOutput(
            stdout,
            flags.json,
            diff,
            diff.changed ? diff.text : 'No changes',
          );
          return 0;
        },
      );
    }

    if (command === 'click') {
      const button = takeOption(args, '--button') as
        'left' | 'right' | 'middle' | undefined;
      const countRaw = takeOption(args, '--count');
      const targetRaw = args.shift();
      if (!targetRaw) throw new Error('click requires <target>');
      return await withSessionClient(
        store,
        flags.session,
        async (client, session) => {
          const { tag } = await resolveTarget(targetRaw, client, session.refs);
          await client.click(tag, {
            ...(button ? { button } : {}),
            ...(countRaw ? { clickCount: Number(countRaw) } : {}),
          });
          printOutput(
            stdout,
            flags.json,
            { clicked: true, tag },
            `Clicked ${targetRaw}`,
          );
          return 0;
        },
      );
    }

    if (command === 'mousedown' || command === 'mouseup') {
      const button = takeOption(args, '--button') as
        'left' | 'right' | 'middle' | undefined;
      const targetRaw = args.shift();
      if (!targetRaw) throw new Error(`${command} requires <target>`);
      return await withSessionClient(
        store,
        flags.session,
        async (client, session) => {
          const { tag } = await resolveTarget(targetRaw, client, session.refs);
          if (command === 'mousedown') {
            await client.mouseDown(tag, button ? { button } : {});
          } else {
            await client.mouseUp(tag, button ? { button } : {});
          }
          printOutput(
            stdout,
            flags.json,
            { dispatched: true, action: command, tag },
            `${command} ${targetRaw}`,
          );
          return 0;
        },
      );
    }

    if (command === 'hover') {
      const targetRaw = args.shift();
      if (!targetRaw) throw new Error('hover requires <target>');
      return await withSessionClient(
        store,
        flags.session,
        async (client, session) => {
          const { tag } = await resolveTarget(targetRaw, client, session.refs);
          await client.hover(tag);
          printOutput(
            stdout,
            flags.json,
            { hovered: true, tag },
            `Hovered ${targetRaw}`,
          );
          return 0;
        },
      );
    }

    if (command === 'focus') {
      const targetRaw = args.shift();
      if (!targetRaw) throw new Error('focus requires <target>');
      return await withSessionClient(
        store,
        flags.session,
        async (client, session) => {
          const { tag } = await resolveTarget(targetRaw, client, session.refs);
          await client.focus(tag);
          printOutput(
            stdout,
            flags.json,
            { focused: true, tag },
            `Focused ${targetRaw}`,
          );
          return 0;
        },
      );
    }

    if (command === 'fill' || command === 'type') {
      const targetRaw = args.shift();
      const text = args.join(' ');
      if (!targetRaw || args.length === 0) {
        throw new Error(`${command} requires <target> <text>`);
      }
      return await withSessionClient(
        store,
        flags.session,
        async (client, session) => {
          const { tag } = await resolveTarget(targetRaw, client, session.refs);
          if (command === 'fill') {
            await client.click(tag);
            await client.press('mod-a');
            await client.press('Backspace');
          }
          await client.typeText(tag, text);
          printOutput(
            stdout,
            flags.json,
            { [command === 'fill' ? 'filled' : 'typed']: true, tag, text },
            `${command === 'fill' ? 'Filled' : 'Typed'} ${targetRaw}`,
          );
          return 0;
        },
      );
    }

    if (command === 'press' || command === 'keydown' || command === 'keyup') {
      const key = args.shift();
      if (!key) throw new Error(`${command} requires <key>`);
      return await withSessionClient(store, flags.session, async client => {
        if (command === 'press') await client.press(key);
        else if (command === 'keydown') await client.keyDown(key);
        else await client.keyUp(key);
        printOutput(
          stdout,
          flags.json,
          { dispatched: true, action: command, key },
          `${command} ${key}`,
        );
        return 0;
      });
    }

    if (command === 'drag') {
      const stepsRaw = takeOption(args, '--steps');
      const durationRaw = takeOption(args, '--duration');
      const srcRaw = args.shift();
      const dstRaw = args.shift();
      if (!srcRaw || !dstRaw) throw new Error('drag requires <src> <dst>');
      return await withSessionClient(
        store,
        flags.session,
        async (client, session) => {
          const src = await resolveTarget(srcRaw, client, session.refs);
          const dst = await resolveTarget(dstRaw, client, session.refs);
          await client.drag(src.tag, dst.tag, {
            ...(stepsRaw ? { steps: Number(stepsRaw) } : {}),
            ...(durationRaw ? { duration: Number(durationRaw) } : {}),
          });
          printOutput(
            stdout,
            flags.json,
            { dragged: true, fromTag: src.tag, toTag: dst.tag },
            `Dragged ${srcRaw} -> ${dstRaw}`,
          );
          return 0;
        },
      );
    }

    if (command === 'scroll') {
      const onRaw = takeOption(args, '--on');
      const { dx, dy } = parseScrollVector(args);
      return await withSessionClient(
        store,
        flags.session,
        async (client, session) => {
          let tag: number | null;
          if (onRaw) {
            tag = (await resolveTarget(onRaw, client, session.refs)).tag;
          } else {
            const tree = await client.tree();
            tag = findScrollableTag(tree.children ?? []);
          }
          if (tag === null) {
            throw new Error('No scrollable or mounted node found to scroll');
          }
          const result = await client.scroll(tag, dx, dy);
          printOutput(
            stdout,
            flags.json,
            { scrolled: true, tag, dx, dy, ...result },
            `Scrolled tag:${tag} by (${dx}, ${dy})`,
          );
          return 0;
        },
      );
    }

    if (command === 'get') {
      const sub = args.shift();
      return await withSessionClient(
        store,
        flags.session,
        async (client, session) => {
          if (sub === 'focus') {
            const focus = await client.focusReadout();
            const summary = focus.focusedNode
              ? `tag:${focus.focusedNode.tag}${focus.focusedNode.testID ? ` #${focus.focusedNode.testID}` : ''} [${focus.focusedNode.component}]`
              : 'none';
            printOutput(stdout, flags.json, focus, summary);
            return 0;
          }
          const targetRaw = args.shift();
          if (!targetRaw) throw new Error(`get ${sub ?? ''} requires <target>`);
          const { tag } = await resolveTarget(targetRaw, client, session.refs);
          const props = await client.getProps(tag);
          if (sub === 'text') {
            printOutput(
              stdout,
              flags.json,
              { tag, text: props.text },
              props.text,
            );
            return 0;
          }
          if (sub === 'bounds') {
            printOutput(
              stdout,
              flags.json,
              { tag, bounds: props.frame },
              props.frame
                ? `${props.frame.x},${props.frame.y} ${props.frame.width}x${props.frame.height}`
                : 'null',
            );
            return 0;
          }
          throw new Error(`Unknown get subcommand "${sub ?? ''}"`);
        },
      );
    }

    if (command === 'perf') {
      return await withSessionClient(store, flags.session, async client => {
        const [perfMonitor, layoutStats] = await Promise.all([
          client.getPerfMonitor(),
          client.layoutStats(),
        ]);
        printOutput(
          stdout,
          flags.json,
          { perfMonitor, layoutStats },
          `uiFps=${perfMonitor.uiFps} jsFps=${perfMonitor.jsFps} views=${perfMonitor.mountedViews} frames=${layoutStats.frames ?? 0}`,
        );
        return 0;
      });
    }

    if (command === 'logs') {
      const limitRaw = takeOption(args, '--limit');
      const level = takeOption(args, '--level');
      const clear = takeFlag(args, '--clear');
      return await withSessionClient(store, flags.session, async client => {
        const res = await client.logs({
          limit: limitRaw ? Number(limitRaw) : undefined,
          level,
          clear,
        });
        const text = res.entries
          .map(e => `[${e.level}] ${e.target}: ${e.message}`)
          .join('\n');
        printOutput(stdout, flags.json, res, text || '(no logs)');
        return 0;
      });
    }

    if (command === 'wait') {
      const timeoutRaw = takeOption(args, '--timeout');
      const timeout = timeoutRaw ? Number(timeoutRaw) : 10_000;
      const waitIdle = takeFlag(args, '--idle');
      const waitText = takeOption(args, '--text');
      const arg = args.shift();

      if (arg && /^\d+$/u.test(arg) && !waitIdle && waitText === undefined) {
        const ms = Number(arg);
        await new Promise(resolve => setTimeout(resolve, ms));
        printOutput(stdout, flags.json, { waitedMs: ms }, `Waited ${ms}ms`);
        return 0;
      }

      return await withSessionClient(
        store,
        flags.session,
        async (client, session) => {
          if (waitIdle) {
            const status = await client.waitForIdle({ timeout });
            printOutput(stdout, flags.json, status, 'Idle');
            return 0;
          }
          if (waitText !== undefined) {
            const deadline = Date.now() + timeout;
            while (Date.now() < deadline) {
              const matches = await client.query('text', waitText, {
                exact: false,
              });
              if (matches.some(m => m.visible)) {
                printOutput(
                  stdout,
                  flags.json,
                  { matched: true, text: waitText, tag: matches[0].tag },
                  `Found text "${waitText}"`,
                );
                return 0;
              }
              await new Promise(resolve => setTimeout(resolve, 50));
            }
            throw new Error(`Timed out waiting for text "${waitText}"`);
          }
          if (!arg) {
            throw new Error('wait requires <target|--idle|--text <str>|<ms>>');
          }
          const deadline = Date.now() + timeout;
          while (Date.now() < deadline) {
            try {
              const resolved = await resolveTarget(arg, client, session.refs);
              if (resolved.match?.visible) {
                printOutput(
                  stdout,
                  flags.json,
                  { ready: true, tag: resolved.tag },
                  `Ready ${arg}`,
                );
                return 0;
              }
              const props = await client.getProps(resolved.tag);
              if (
                props.frame &&
                props.frame.width > 0 &&
                props.frame.height > 0
              ) {
                printOutput(
                  stdout,
                  flags.json,
                  { ready: true, tag: resolved.tag },
                  `Ready ${arg}`,
                );
                return 0;
              }
            } catch {
              // Keep polling until deadline.
            }
            await new Promise(resolve => setTimeout(resolve, 50));
          }
          throw new Error(`Timed out waiting for ${arg}`);
        },
      );
    }

    if (command === 'screenshot') {
      const tagRaw = takeOption(args, '--tag');
      const outPath = args.shift();
      return await withSessionClient(
        store,
        flags.session,
        async (client, session) => {
          const tag = tagRaw
            ? (await resolveTarget(tagRaw, client, session.refs)).tag
            : undefined;
          const png = await client.screenshot(tag);
          const targetPath = outPath
            ? path.resolve(outPath)
            : path.join(os.tmpdir(), `agent-gpui-${Date.now()}.png`);
          fs.mkdirSync(path.dirname(targetPath), { recursive: true });
          fs.writeFileSync(targetPath, png);
          printOutput(
            stdout,
            flags.json,
            { path: targetPath, bytes: png.length },
            targetPath,
          );
          return 0;
        },
      );
    }

    throw new Error(
      `Unknown command "${command}". Run "agent-gpui --help" for usage.`,
    );
  } catch (error) {
    const message = error instanceof Error ? error.message : String(error);
    stderr(`${message}\n`);
    return 1;
  }
}

const isEntrypoint = (() => {
  const entry = process.argv[1];
  if (!entry) return false;
  try {
    return (
      fs.realpathSync(entry) === fs.realpathSync(fileURLToPath(import.meta.url))
    );
  } catch {
    return false;
  }
})();

if (isEntrypoint) {
  runCli(process.argv.slice(2)).then(code => {
    process.exitCode = code;
  });
}
