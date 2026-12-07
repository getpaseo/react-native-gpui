import { spawn, type ChildProcess } from 'node:child_process';
import { randomBytes } from 'node:crypto';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import type {
  ClickOptions,
  ConnectDriverOptions,
  DriverHello,
  FocusReadout,
  IdleOptions,
  IdleStatus,
  LaunchAppOptions,
  LogsResponse,
  ModifiersState,
  NodeProps,
  PerfMonitorMetrics,
  QueryMatch,
  TreeResponse,
  WheelOptions,
  WindowBounds,
} from './types.js';

type RpcResponse = {
  id: number;
  result?: unknown;
  error?: { code?: number; message?: string };
};

export class GpuiDriverError extends Error {
  readonly method?: string;
  readonly code?: number;

  constructor(message: string, options?: { method?: string; code?: number }) {
    super(message);
    this.name = 'GpuiDriverError';
    this.method = options?.method;
    this.code = options?.code;
  }
}

export class GpuiDriverClient {
  readonly endpoint: string;
  readonly token: string;
  readonly pid?: number;
  readonly logFile?: string;
  readonly hello: DriverHello;

  private readonly socket: WebSocket;
  private readonly process?: ChildProcess;
  private nextId = 1;
  private readonly pending = new Map<
    number,
    {
      resolve: (value: unknown) => void;
      reject: (error: Error) => void;
      timer: ReturnType<typeof setTimeout>;
    }
  >();

  private constructor(options: {
    endpoint: string;
    token: string;
    socket: WebSocket;
    hello: DriverHello;
    process?: ChildProcess;
    pid?: number;
    logFile?: string;
  }) {
    this.endpoint = options.endpoint;
    this.token = options.token;
    this.socket = options.socket;
    this.hello = options.hello;
    this.process = options.process;
    this.pid = options.pid ?? options.process?.pid;
    this.logFile = options.logFile;

    this.socket.addEventListener('message', event => {
      const response = JSON.parse(String(event.data)) as RpcResponse;
      const pending = this.pending.get(response.id);
      if (!pending) return;
      this.pending.delete(response.id);
      clearTimeout(pending.timer);
      if (response.error) {
        pending.reject(
          new GpuiDriverError(
            response.error.message ?? 'GPUI test-driver error',
            { code: response.error.code },
          ),
        );
      } else if (
        response.result &&
        typeof response.result === 'object' &&
        'error' in response.result
      ) {
        pending.reject(
          new GpuiDriverError(
            String((response.result as { error: unknown }).error),
          ),
        );
      } else {
        pending.resolve(response.result);
      }
    });

    this.socket.addEventListener('close', () => {
      for (const pending of this.pending.values()) {
        clearTimeout(pending.timer);
        pending.reject(
          new GpuiDriverError('GPUI test-driver connection closed'),
        );
      }
      this.pending.clear();
    });
  }

  static async connect(
    options: ConnectDriverOptions,
  ): Promise<GpuiDriverClient> {
    const timeout = options.timeout ?? 10_000;
    const socket = await openWebSocket(options.endpoint, timeout);
    const client = new GpuiDriverClient({
      endpoint: options.endpoint,
      token: options.token,
      socket,
      hello: { protocol: 0 },
    });
    try {
      const hello = await client.request<DriverHello>('hello', {}, timeout);
      if (hello.protocol !== 1) {
        throw new GpuiDriverError(
          `GPUI test-driver protocol mismatch (received ${hello.protocol ?? 'none'})`,
          { method: 'hello' },
        );
      }
      return new GpuiDriverClient({
        endpoint: options.endpoint,
        token: options.token,
        socket,
        hello,
      });
    } catch (error) {
      socket.close();
      throw error;
    }
  }

  static async launch(options: LaunchAppOptions): Promise<GpuiDriverClient> {
    if (!options.executable) {
      throw new GpuiDriverError('launchGpuiApp requires executable');
    }
    const token = randomBytes(24).toString('hex');
    const logFile =
      options.logFile ??
      path.join(
        os.tmpdir(),
        `agent-gpui-${randomBytes(6).toString('hex')}.log`,
      );
    fs.mkdirSync(path.dirname(logFile), { recursive: true });
    const logDescriptor = fs.openSync(logFile, 'w');
    const headed = Boolean(options.headed);
    const offscreen =
      options.offscreen !== undefined ? options.offscreen && !headed : !headed;
    const bundlePath = options.bundle
      ? path.resolve(options.bundle)
      : undefined;
    const child = spawn(options.executable, options.args ?? [], {
      env: {
        ...process.env,
        ...(bundlePath
          ? {
              RN_GPUI_BUNDLE: bundlePath,
              RN_GPUI_ASSETS_DIR: path.join(
                path.dirname(bundlePath),
                'assets/assets',
              ),
            }
          : {}),
        ...(bundlePath &&
        !process.env.RN_GPUI_DEV_PORT &&
        !options.env?.RN_GPUI_DEV_PORT
          ? { RN_GPUI_DEV_PORT: '1' }
          : {}),
        ...options.env,
        ...(offscreen ? { RN_GPUI_TEST_OFFSCREEN: '1' } : {}),
        ...(headed
          ? { RN_GPUI_TEST_HEADED: '1', RN_GPUI_BACKGROUND: '0' }
          : {}),
        RN_GPUI_TEST_DRIVER: '1',
        RN_GPUI_TEST_DRIVER_TOKEN: token,
      },
      detached: true,
      stdio: ['ignore', logDescriptor, logDescriptor],
    });
    fs.closeSync(logDescriptor);
    child.unref();

    const timeout = options.timeout ?? 30_000;
    let port: number;
    try {
      port = await waitForDriverPort(child, logFile, timeout);
    } catch (error) {
      try {
        child.kill('SIGTERM');
      } catch {
        // Ignore cleanup kill errors when child already exited.
      }
      throw error;
    }

    const endpoint = `ws://127.0.0.1:${port}`;
    let connected: GpuiDriverClient;
    try {
      connected = await GpuiDriverClient.connect({
        endpoint,
        token,
        timeout,
      });
    } catch (error) {
      try {
        child.kill('SIGTERM');
      } catch {
        // Ignore cleanup kill errors.
      }
      throw error;
    }

    // Re-wrap so the returned instance owns `child`, `pid`, and `logFile`
    // while sharing the single open WebSocket.
    const client = connected.withProcess(child, logFile);
    try {
      if (options.disableAnimations) {
        await client.setAnimationsEnabled(false);
      }
      await client.waitForIdle({ timeout, ...options.idleOptions });
      return client;
    } catch (error) {
      await client.close();
      throw error;
    }
  }

  private withProcess(
    processHandle: ChildProcess,
    logFile: string,
  ): GpuiDriverClient {
    return new GpuiDriverClient({
      endpoint: this.endpoint,
      token: this.token,
      socket: this.socket,
      hello: this.hello,
      process: processHandle,
      pid: processHandle.pid,
      logFile,
    });
  }

  request<T = unknown>(
    method: string,
    params: Record<string, unknown> = {},
    timeoutMs = 10_000,
  ): Promise<T> {
    if (this.socket.readyState !== WebSocket.OPEN) {
      return Promise.reject(
        new GpuiDriverError('GPUI test-driver connection is closed', {
          method,
        }),
      );
    }
    const id = this.nextId++;
    return new Promise<T>((resolve, reject) => {
      const timer = setTimeout(() => {
        this.pending.delete(id);
        reject(
          new GpuiDriverError(`GPUI test-driver request timed out: ${method}`, {
            method,
          }),
        );
      }, timeoutMs);
      this.pending.set(id, {
        resolve: value => resolve(value as T),
        reject: error => {
          if (error instanceof GpuiDriverError && !error.method) {
            reject(
              new GpuiDriverError(error.message, {
                method,
                code: error.code,
              }),
            );
          } else {
            reject(error);
          }
        },
        timer,
      });
      this.socket.send(
        JSON.stringify({
          jsonrpc: '2.0',
          id,
          method,
          params: { ...params, token: this.token },
        }),
      );
    });
  }

  tree(): Promise<TreeResponse> {
    return this.request<TreeResponse>('tree');
  }

  query(
    by: 'testID' | 'text' | 'role' | 'label',
    value: string,
    options: { exact?: boolean; name?: string; within?: number } = {},
  ): Promise<QueryMatch[]> {
    return this.request<QueryMatch[]>('query', {
      by,
      value,
      exact: options.exact ?? false,
      ...(options.name !== undefined ? { name: options.name } : {}),
      ...(options.within !== undefined ? { within: options.within } : {}),
    });
  }

  getProps(tag: number): Promise<NodeProps> {
    return this.request<NodeProps>('getProps', { tag });
  }

  focusReadout(): Promise<FocusReadout> {
    return this.request<FocusReadout>('focusReadout');
  }

  async click(tag: number, options: ClickOptions = {}): Promise<void> {
    await this.request('click', { tag, ...options });
  }

  async mouseDown(
    target: number | { x: number; y: number },
    options: ClickOptions = {},
  ): Promise<void> {
    const coords = typeof target === 'number' ? { tag: target } : target;
    await this.request('mouseDown', { ...coords, ...options });
  }

  async mouseUp(
    target: number | { x: number; y: number },
    options: ClickOptions = {},
  ): Promise<void> {
    const coords = typeof target === 'number' ? { tag: target } : target;
    await this.request('mouseUp', { ...coords, ...options });
  }

  async mouseMove(
    position: { x: number; y: number },
    options: ClickOptions = {},
  ): Promise<void> {
    await this.request('mouseMove', { ...position, ...options });
  }

  async hover(tag: number): Promise<void> {
    await this.request('hover', { tag });
  }

  async drag(
    fromTag: number,
    toTag: number,
    options: { steps?: number; duration?: number } = {},
  ): Promise<void> {
    await this.request('drag', { fromTag, toTag, ...options });
  }

  scroll(
    tag: number,
    dx = 0,
    dy = 0,
    options: WheelOptions & {
      repeat?: number;
      phase?: 'started' | 'moved' | 'ended';
      intervalMs?: number;
    } = {},
  ): Promise<Record<string, unknown>> {
    return this.request('scroll', { tag, dx, dy, ...options });
  }

  async focus(tag: number): Promise<void> {
    await this.request('focus', { tag });
  }

  async press(key: string): Promise<void> {
    await this.request('press', { key });
  }

  async keyDown(
    key: string,
    options: { isHeld?: boolean; preferCharacterInput?: boolean } = {},
  ): Promise<void> {
    await this.request('keyDown', { key, ...options });
  }

  async keyUp(key: string): Promise<void> {
    await this.request('keyUp', { key });
  }

  modifiers(
    state: ModifiersState & { capslock?: boolean },
  ): Promise<ModifiersState> {
    return this.request<ModifiersState>('modifiers', state);
  }

  async typeText(tag: number, text: string): Promise<void> {
    await this.request('type', { tag, text });
  }

  async ime(
    tag: number,
    steps: Array<{ mark: string } | { commit: string }>,
  ): Promise<void> {
    await this.request('ime', { tag, steps });
  }

  idleStatus(
    options: Pick<IdleOptions, 'ignore' | 'ignoreUrls'> = {},
  ): Promise<IdleStatus> {
    return this.request<IdleStatus>('idleStatus', {
      ignore: options.ignore ?? [],
      ignoreUrls: options.ignoreUrls ?? [],
    });
  }

  async waitForIdle(options: IdleOptions = {}): Promise<IdleStatus> {
    const timeout = options.timeout ?? 5_000;
    const result = await this.request<IdleStatus>(
      'waitForIdle',
      {
        timeout,
        ignore: options.ignore ?? [],
        ignoreUrls: options.ignoreUrls ?? [],
      },
      Math.min(35_000, timeout + 1_000),
    );
    if (!result.idle) {
      const busy =
        (result.busySources ?? [])
          .map(source => `${source.source}: ${source.detail}`)
          .join(', ') || `${result.stableFrames ?? 0}/2 stable frames`;
      throw new GpuiDriverError(
        `GPUI did not become idle after ${timeout} ms; busy: ${busy}`,
        { method: 'waitForIdle' },
      );
    }
    return result;
  }

  async setAnimationsEnabled(enabled: boolean): Promise<void> {
    await this.request('setAnimationsEnabled', { enabled });
  }

  async screenshot(tag?: number): Promise<Buffer> {
    const result = await this.request<{ png: string }>(
      'screenshot',
      tag === undefined ? {} : { tag },
    );
    return Buffer.from(result.png, 'base64');
  }

  getPerfMonitor(): Promise<PerfMonitorMetrics> {
    return this.request<PerfMonitorMetrics>('getPerfMonitor');
  }

  layoutStats(
    options: { reset?: boolean } = {},
  ): Promise<Record<string, number>> {
    return this.request<Record<string, number>>('layoutStats', options);
  }

  logs(
    options: {
      limit?: number;
      level?: string;
      afterSeq?: number;
      clear?: boolean;
    } = {},
  ): Promise<LogsResponse> {
    return this.request<LogsResponse>('logs', options);
  }

  setWindowSize(
    width: number,
    height: number,
  ): Promise<{ width: number; height: number; laidOut?: boolean }> {
    return this.request('setWindowSize', { width, height });
  }

  getWindowSize(): Promise<{ width: number; height: number }> {
    return this.request('getWindowSize');
  }

  getWindowBounds(): Promise<WindowBounds> {
    return this.request<WindowBounds>('getWindowBounds');
  }

  listWindows(): Promise<{
    windows: Array<{ windowId: number; component: string; role: string }>;
  }> {
    return this.request('listWindows');
  }

  async windowClose(windowId = 0, force = false): Promise<void> {
    await this.request('windowClose', { windowId, force });
  }

  async reload(): Promise<void> {
    await this.request('reload');
  }

  disconnect(): void {
    this.socket.close();
    this.process?.unref();
  }

  async close(options: { force?: boolean } = {}): Promise<void> {
    if (this.socket.readyState === WebSocket.OPEN) {
      try {
        await this.windowClose(0, options.force ?? false);
      } catch {
        // Window may already be closing; fall through to socket/process cleanup.
      }
    }
    this.socket.close();
    const proc = this.process;
    if (!proc) return;
    if (proc.exitCode !== null || proc.signalCode !== null) return;
    try {
      proc.kill('SIGTERM');
    } catch {
      return;
    }
    await new Promise<void>(resolve => {
      const timer = setTimeout(() => {
        try {
          proc.kill('SIGKILL');
        } catch {
          // Process already exited.
        }
        resolve();
      }, 3_000);
      proc.once('exit', () => {
        clearTimeout(timer);
        resolve();
      });
    });
  }
}

export function connectGpuiDriver(
  options: ConnectDriverOptions,
): Promise<GpuiDriverClient> {
  return GpuiDriverClient.connect(options);
}

export function launchGpuiApp(
  options: LaunchAppOptions,
): Promise<GpuiDriverClient> {
  return GpuiDriverClient.launch(options);
}

async function openWebSocket(
  endpoint: string,
  timeoutMs: number,
): Promise<WebSocket> {
  const socket = new WebSocket(endpoint);
  await new Promise<void>((resolve, reject) => {
    const timer = setTimeout(() => {
      try {
        socket.close();
      } catch {
        // Ignore close error on timed-out socket.
      }
      reject(
        new GpuiDriverError(
          `Timed out connecting to GPUI test-driver at ${endpoint}`,
        ),
      );
    }, timeoutMs);
    socket.addEventListener(
      'open',
      () => {
        clearTimeout(timer);
        resolve();
      },
      { once: true },
    );
    socket.addEventListener(
      'error',
      () => {
        clearTimeout(timer);
        reject(
          new GpuiDriverError(
            `Could not connect to GPUI test-driver at ${endpoint}`,
          ),
        );
      },
      { once: true },
    );
  });
  return socket;
}

async function waitForDriverPort(
  child: ChildProcess,
  logFile: string,
  timeoutMs: number,
): Promise<number> {
  const deadline = Date.now() + timeoutMs;
  while (Date.now() < deadline) {
    const output = fs.existsSync(logFile)
      ? fs.readFileSync(logFile, 'utf8')
      : '';
    const match = /RN_GPUI_TEST_DRIVER_PORT=(\d+)/u.exec(output);
    if (match) return Number(match[1]);
    if (child.exitCode !== null || child.signalCode !== null) {
      throw new GpuiDriverError(
        `GPUI app exited before starting test-driver:\n${output}`,
      );
    }
    await new Promise(resolve => setTimeout(resolve, 25));
  }
  const output = fs.existsSync(logFile) ? fs.readFileSync(logFile, 'utf8') : '';
  throw new GpuiDriverError(
    `Timed out waiting for RN_GPUI_TEST_DRIVER_PORT:\n${output}`,
  );
}
