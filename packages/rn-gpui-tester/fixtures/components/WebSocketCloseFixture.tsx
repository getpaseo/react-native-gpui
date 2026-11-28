import React, { useEffect, useState } from 'react';
import { Text, View } from 'react-native';

type Props = {
  baseUrl?: string;
  cycles?: number;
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
      socket.close(1000, 'client done');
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

export default function WebSocketCloseFixture({ baseUrl, cycles = 12 }: Props) {
  const [status, setStatus] = useState('running');

  useEffect(() => {
    if (!baseUrl) {
      setStatus('missing baseUrl');
      return;
    }
    let cancelled = false;
    (async () => {
      for (let i = 0; i < cycles; i += 1) {
        await runReject(baseUrl);
        await runRemoteClose(baseUrl);
        await runLocalClose(baseUrl);
      }
      if (!cancelled) setStatus(`passed:${cycles}`);
    })().catch(error => {
      if (!cancelled) setStatus(`failed:${String(error)}`);
    });
    return () => {
      cancelled = true;
    };
  }, [baseUrl, cycles]);

  return (
    <View testID="websocket-close-fixture">
      <Text testID="websocket-close-status">{status}</Text>
    </View>
  );
}
