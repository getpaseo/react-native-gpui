import React, { useState } from 'react';
import { Pressable, Text, View } from 'react-native';
import { useDesktopWindow } from '@react-native-gpui/core/desktop';

const slot = {
  width: 100,
  height: 100,
  backgroundColor: '#ffffff',
  alignItems: 'center',
  justifyContent: 'center',
} as const;

const box = {
  width: 60,
  height: 60,
  backgroundColor: '#dddddd',
  outlineColor: '#ff0000',
  outlineWidth: 4,
  outlineOffset: 2,
} as const;

export default function OutlineRadiusFixture() {
  const desktopWindow = useDesktopWindow();
  const [tabLog, setTabLog] = useState('');
  const [status, setStatus] = useState('idle');

  const logTab = (event: {
    nativeEvent?: { key?: string; shiftKey?: boolean; ctrlKey?: boolean };
  }) => {
    const key = event.nativeEvent?.key ?? '';
    if (key === 'Tab') {
      const prefix = event.nativeEvent?.ctrlKey
        ? 'Ctrl+'
        : event.nativeEvent?.shiftKey
          ? 'Shift+'
          : '';
      setTabLog(prev => `${prev}[${prefix}${key}]`);
    }
  };

  return (
    <View
      style={{ padding: 16, flexDirection: 'row', flexWrap: 'wrap', gap: 12 }}
    >
      <View testID="outline-square" style={slot}>
        <View style={box} />
      </View>
      <View testID="outline-rounded" style={slot}>
        <View style={[box, { borderRadius: 10 }]} />
      </View>
      <View testID="outline-round-corners" style={slot}>
        <View
          style={[
            box,
            {
              borderTopLeftRadius: 10,
              borderBottomRightRadius: 10,
            },
          ]}
        />
      </View>
      <View testID="focus-rounded" style={slot}>
        <View
          testID="focus-rounded-box"
          focusable
          accessibilityRole="button"
          onKeyDown={logTab as never}
          style={{
            width: 60,
            height: 60,
            backgroundColor: '#dddddd',
            borderRadius: 10,
          }}
        />
      </View>
      <View testID="focus-square" style={slot}>
        <View
          testID="focus-square-box"
          focusable
          accessibilityRole="button"
          onKeyDown={logTab as never}
          style={{ width: 60, height: 60, backgroundColor: '#dddddd' }}
        />
      </View>
      <View testID="focus-inset" style={slot}>
        <View
          testID="focus-inset-box"
          focusable
          accessibilityRole="button"
          style={{
            width: 60,
            height: 60,
            backgroundColor: '#dddddd',
            outlineOffset: -2,
          }}
        />
      </View>
      <View testID="focus-toolbar-slot" style={slot}>
        <View
          style={{
            width: 80,
            height: 40,
            overflow: 'hidden',
            flexDirection: 'row',
          }}
        >
          <View
            testID="focus-toolbar-btn"
            focusable
            accessibilityRole="button"
            style={{ width: 40, height: 40, backgroundColor: '#dddddd' }}
          />
          <View style={{ width: 40, height: 40, backgroundColor: '#222222' }} />
        </View>
      </View>
      <View testID="focus-plain" style={slot}>
        <View
          testID="focus-plain-box"
          focusable
          style={{ width: 60, height: 60, backgroundColor: '#dddddd' }}
        />
      </View>
      <View testID="outline-dashed" style={slot}>
        <View style={[box, { borderRadius: 10, outlineStyle: 'dashed' }]} />
      </View>
      <View
        style={{
          width: '100%',
          flexDirection: 'row',
          flexWrap: 'wrap',
          gap: 8,
          marginTop: 8,
        }}
      >
        <Pressable
          testID="btn-ring-green"
          focusable={false}
          onPress={async () => {
            await desktopWindow.setFocusRingColor('#20744a');
            setStatus('ring-green');
          }}
          style={{ padding: 6, backgroundColor: '#e5e7eb' }}
        >
          <Text>Green Ring</Text>
        </Pressable>
        <Pressable
          testID="btn-ring-reset"
          focusable={false}
          onPress={async () => {
            await desktopWindow.setFocusRingColor(null);
            setStatus('ring-reset');
          }}
          style={{ padding: 6, backgroundColor: '#e5e7eb' }}
        >
          <Text>Reset Ring</Text>
        </Pressable>
        <Pressable
          testID="btn-suppress-tab"
          focusable={false}
          onPress={async () => {
            await desktopWindow.setTabNavigationSuppressed({ tab: true });
            setStatus('suppress-tab');
          }}
          style={{ padding: 6, backgroundColor: '#e5e7eb' }}
        >
          <Text>Suppress Tab</Text>
        </Pressable>
        <Pressable
          testID="btn-suppress-shift-tab"
          focusable={false}
          onPress={async () => {
            await desktopWindow.setTabNavigationSuppressed({ shiftTab: true });
            setStatus('suppress-shift-tab');
          }}
          style={{ padding: 6, backgroundColor: '#e5e7eb' }}
        >
          <Text>Suppress Shift+Tab</Text>
        </Pressable>
        <Pressable
          testID="btn-suppress-none"
          focusable={false}
          onPress={async () => {
            await desktopWindow.setTabNavigationSuppressed({});
            setStatus('suppress-none');
          }}
          style={{ padding: 6, backgroundColor: '#e5e7eb' }}
        >
          <Text>Restore Tab</Text>
        </Pressable>
        <Text testID="focus-api-status">{status}</Text>
        <Text testID="focus-tab-log">{tabLog}</Text>
      </View>
    </View>
  );
}
