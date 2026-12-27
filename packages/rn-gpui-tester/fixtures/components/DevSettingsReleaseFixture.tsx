import React, { useCallback, useEffect, useState } from 'react';
import {
  DeviceEventEmitter,
  Pressable,
  Text,
  TurboModuleRegistry,
  View,
} from 'react-native';
import type { TurboModule } from 'react-native';

interface DevSettingsSpec extends TurboModule {
  reload(): void;
  reloadWithReason?(reason: string): void;
  onFastRefresh?(): void;
  setHotLoadingEnabled(isHotLoadingEnabled: boolean): void;
  setProfilingEnabled(isProfilingEnabled: boolean): void;
  toggleElementInspector(): void;
  addMenuItem(title: string): void;
  setIsShakeToShowDevMenuEnabled(enabled: boolean): void;
  openDebugger?(): void;
  addListener(eventName: string): void;
  removeListeners(count: number): void;
}

const INSTANCE_TOKEN = `instance-${Date.now()}-${Math.random()
  .toString(36)
  .slice(2)}`;

interface ExportProbeResult {
  done: boolean;
  exportCount: number;
  failedExports: Array<{ name: string; error: string }>;
  devSettingsFound: boolean;
  devSettingsError: string | null;
}

interface InvokeResult {
  invoked: boolean;
  error: string | null;
  events: string[];
  methods: string[];
}

function DevSettingsReleaseFixture() {
  const [probe, setProbe] = useState<ExportProbeResult>({
    done: false,
    exportCount: 0,
    failedExports: [],
    devSettingsFound: false,
    devSettingsError: null,
  });
  const [invoke, setInvoke] = useState<InvokeResult>({
    invoked: false,
    error: null,
    events: [],
    methods: [],
  });
  const [events, setEvents] = useState<string[]>([]);

  useEffect(() => {
    const subs = [
      'toggleElementInspector',
      'gpuiDesktop:fastRefresh',
      'gpuiDesktop:elementInspector',
      'didPressMenuItem',
    ].map(eventName =>
      DeviceEventEmitter.addListener(eventName, () => {
        setEvents(prev => [...prev, eventName]);
      }),
    );

    const rn = require('react-native') as Record<string, unknown>;
    const keys = Object.keys(rn);
    const failedExports: Array<{ name: string; error: string }> = [];
    const readExport = (value: unknown) => value;
    for (const key of keys) {
      try {
        readExport(rn[key]);
      } catch (cause) {
        failedExports.push({ name: key, error: String(cause) });
      }
    }

    let devSettingsFound = false;
    let devSettingsError: string | null = null;
    try {
      const mod =
        TurboModuleRegistry.getEnforcing<DevSettingsSpec>('DevSettings');
      devSettingsFound = mod != null;
    } catch (cause) {
      devSettingsError = String(cause);
    }

    setProbe({
      done: true,
      exportCount: keys.length,
      failedExports,
      devSettingsFound,
      devSettingsError,
    });

    return () => {
      for (const sub of subs) sub.remove();
    };
  }, []);

  const invokeAll = useCallback(() => {
    const methods: string[] = [];
    try {
      const mod =
        TurboModuleRegistry.getEnforcing<DevSettingsSpec>('DevSettings');
      mod.reload();
      methods.push('reload');
      mod.reloadWithReason?.('release-noop-test');
      if (mod.reloadWithReason) methods.push('reloadWithReason');
      mod.onFastRefresh?.();
      if (mod.onFastRefresh) methods.push('onFastRefresh');
      mod.setHotLoadingEnabled(true);
      methods.push('setHotLoadingEnabled');
      mod.setProfilingEnabled(true);
      methods.push('setProfilingEnabled');
      mod.toggleElementInspector();
      methods.push('toggleElementInspector');
      mod.addMenuItem('Release Noop Item');
      methods.push('addMenuItem');
      mod.setIsShakeToShowDevMenuEnabled(false);
      methods.push('setIsShakeToShowDevMenuEnabled');
      mod.openDebugger?.();
      if (mod.openDebugger) methods.push('openDebugger');
      mod.addListener('didPressMenuItem');
      methods.push('addListener');
      mod.removeListeners(1);
      methods.push('removeListeners');
      setInvoke({ invoked: true, error: null, events, methods });
    } catch (cause) {
      setInvoke({
        invoked: true,
        error: String(cause),
        events,
        methods,
      });
    }
  }, [events]);

  return (
    <View testID="dev-settings-release-fixture" style={{ padding: 16, gap: 8 }}>
      <Text testID="dev-settings-instance-token">{INSTANCE_TOKEN}</Text>
      <Text testID="dev-settings-probe">{JSON.stringify(probe)}</Text>
      <Text testID="dev-settings-invoke">
        {JSON.stringify({ ...invoke, events })}
      </Text>
      <Pressable testID="dev-settings-invoke-all" onPress={invokeAll}>
        <Text>Invoke all DevSettings methods</Text>
      </Pressable>
    </View>
  );
}

export default DevSettingsReleaseFixture;
