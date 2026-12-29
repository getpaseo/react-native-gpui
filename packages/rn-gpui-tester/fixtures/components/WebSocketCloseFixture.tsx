import React, { useEffect, useState } from 'react';
import { Text, View } from 'react-native';

type Props = {
  baseUrl?: string;
  cycles?: number;
  blackholeCount?: number;
};

function runReject(baseUrl: string) {
  return new Promise<void>((resolve, reject) => {
    const socket = new WebSocket(`${baseUrl}/reject`);
    let settled = false;
    const finish = (fn: () => void) => {
      if (settled) return;
      settled = true;
      fn();
    };
    socket.onopen = () => finish(() => reject(new Error('unexpected open')));
    socket.onerror = () => finish(resolve);
    socket.onclose = () => finish(resolve);
  });
}

function runRemoteClose(baseUrl: string) {
  return new Promise<void>((resolve, reject) => {
    const socket = new WebSocket(`${baseUrl}/remote-close`);
    let echoed = false;
    socket.onopen = () => socket.send('ping');
    socket.onmessage = event => {
      echoed = event.data === 'ping';
    };
    socket.onerror = () => reject(new Error('remote-close errored'));
    socket.onclose = event => {
      if (!echoed) {
        reject(new Error('remote-close missed echo'));
      } else if (event.code !== 1000 || event.reason !== 'server done') {
        reject(
          new Error(
            `remote-close unexpected close: ${event.code} ${event.reason}`,
          ),
        );
      } else {
        resolve();
      }
    };
  });
}

function runLocalClose(baseUrl: string) {
  return new Promise<void>((resolve, reject) => {
    const socket = new WebSocket(`${baseUrl}/echo`);
    let echoed = false;
    socket.onopen = () => socket.send('ping');
    socket.onmessage = event => {
      echoed = event.data === 'ping';
      const t0 = Date.now();
      socket.close(1000, 'client done');
      const blockedMs = Date.now() - t0;
      if (blockedMs >= 200) {
        reject(new Error(`local-close blocked JS thread for ${blockedMs}ms`));
      }
    };
    socket.onerror = () => reject(new Error('local-close errored'));
    socket.onclose = event => {
      if (!echoed) {
        reject(new Error('local-close missed echo'));
      } else if (event.code !== 1000) {
        reject(new Error(`local-close unexpected code: ${event.code}`));
      } else {
        resolve();
      }
    };
  });
}

function runHangUpgrade(baseUrl: string) {
  return new Promise<void>((resolve, reject) => {
    const socket = new WebSocket(`${baseUrl}/hang-upgrade`);
    let timerFiredAfterClose = false;
    let settled = false;
    const finish = (fn: () => void) => {
      if (settled) return;
      settled = true;
      fn();
    };
    socket.onopen = () =>
      finish(() => reject(new Error('hang-upgrade unexpectedly opened')));
    socket.onclose = event => {
      if (event.code !== 1006) {
        finish(() =>
          reject(new Error(`hang-upgrade unexpected code: ${event.code}`)),
        );
        return;
      }
      if (!timerFiredAfterClose) {
        // Close can complete before the 20ms timer; wait for timer to confirm
        // JS timers stay live right after close().
        setTimeout(() => finish(resolve), 10);
        return;
      }
      finish(resolve);
    };
    setTimeout(() => {
      const t0 = Date.now();
      socket.close(1000, 'abort hung upgrade');
      const blockedMs = Date.now() - t0;
      if (blockedMs >= 200) {
        finish(() =>
          reject(new Error(`hang-upgrade close blocked JS for ${blockedMs}ms`)),
        );
        return;
      }
      setTimeout(() => {
        timerFiredAfterClose = true;
      }, 20);
    }, 50);
  });
}

function runBlackholeClose(baseUrl: string) {
  return new Promise<void>((resolve, reject) => {
    const socket = new WebSocket(`${baseUrl}/blackhole`);
    let tickElapsedMs: number | null = null;
    let settled = false;
    const finish = (fn: () => void) => {
      if (settled) return;
      settled = true;
      fn();
    };
    socket.onmessage = event => {
      if (event.data !== 'ready') return;
      const t0 = Date.now();
      socket.close(1000, 'liveness timeout');
      const blockedMs = Date.now() - t0;
      if (blockedMs >= 200) {
        finish(() =>
          reject(new Error(`blackhole close blocked JS for ${blockedMs}ms`)),
        );
        return;
      }
      // Prove JS event loop & timers remain live while the 3s close timeout
      // waits on the blackholed peer.
      setTimeout(() => {
        tickElapsedMs = Date.now() - t0;
      }, 20);
    };
    socket.onerror = () =>
      finish(() => reject(new Error('blackhole errored unexpectedly')));
    socket.onclose = event => {
      if (event.code !== 1006) {
        finish(() =>
          reject(new Error(`blackhole unexpected close code: ${event.code}`)),
        );
      } else if (tickElapsedMs === null || tickElapsedMs >= 1000) {
        finish(() =>
          reject(
            new Error(
              `blackhole JS timer stalled after close(): ${String(tickElapsedMs)}ms`,
            ),
          ),
        );
      } else {
        finish(resolve);
      }
    };
  });
}

export default function WebSocketCloseFixture({
  baseUrl,
  cycles = 12,
  blackholeCount = 4,
}: Props) {
  const [status, setStatus] = useState('running');

  useEffect(() => {
    if (!baseUrl) {
      setStatus('missing baseUrl');
      return;
    }
    let cancelled = false;
    (async () => {
      // Run multiple blackhole closes concurrently so the 3s close timeout
      // overlaps across sockets while still exercising FD/thread cleanup.
      await Promise.all(
        Array.from({ length: blackholeCount }, () =>
          runBlackholeClose(baseUrl),
        ),
      );
      for (let i = 0; i < cycles; i += 1) {
        await runReject(baseUrl);
        await runRemoteClose(baseUrl);
        await runLocalClose(baseUrl);
        await runHangUpgrade(baseUrl);
      }
      if (!cancelled) setStatus(`passed:${cycles}:${blackholeCount}`);
    })().catch(error => {
      if (!cancelled) setStatus(`failed:${String(error)}`);
    });
    return () => {
      cancelled = true;
    };
  }, [baseUrl, cycles, blackholeCount]);

  return (
    <View testID="websocket-close-fixture">
      <Text testID="websocket-close-status">{status}</Text>
    </View>
  );
}
