/**
 * A long list in a ScrollView with a spinner in its first row: what a frame
 * costs while the list scrolls or the spinner turns, as the list grows.
 *
 * @format
 */

import React, { useEffect, useRef, useState } from 'react';
import {
  Animated,
  Easing,
  Pressable,
  ScrollView,
  Text,
  View,
} from 'react-native';

function Spinner({ spinning }: { spinning: boolean }) {
  const turn = useRef(new Animated.Value(0)).current;
  useEffect(() => {
    if (!spinning) return;
    // Native loops do not reset the value on start, so restarting from 1 would
    // interpolate 1 -> 1 and stop applying updates.
    turn.setValue(0);
    const loop = Animated.loop(
      Animated.timing(turn, {
        toValue: 1,
        duration: 1000,
        easing: Easing.linear,
        useNativeDriver: true,
      }),
    );
    loop.start();
    return () => loop.stop();
  }, [spinning, turn]);
  const rotate = turn.interpolate({
    inputRange: [0, 1],
    outputRange: ['0deg', '360deg'],
  });
  return (
    <Animated.View
      testID="frame-cost-spinner"
      style={{
        width: 14,
        height: 14,
        borderRadius: 9999,
        borderWidth: 1.5,
        borderColor: 'transparent',
        borderTopColor: '#5caaf6',
        transform: [{ rotate }],
      }}
    />
  );
}

function Row({ index }: { index: number }) {
  return (
    <View
      style={{
        height: 32,
        flexDirection: 'row',
        alignItems: 'center',
        gap: 8,
        paddingHorizontal: 12,
      }}
    >
      <View
        style={{
          width: 8,
          height: 8,
          borderRadius: 4,
          backgroundColor: index % 3 === 0 ? '#10b981' : '#94a3b8',
        }}
      />
      <Text style={{ fontSize: 13, color: '#111827' }}>Row {index}</Text>
      <Text style={{ fontSize: 12, color: '#111827', opacity: 0.6 }}>
        meta {index}
      </Text>
    </View>
  );
}

export default function FrameCostFixture() {
  const [rows, setRows] = useState(100);
  const [spinning, setSpinning] = useState(false);
  const button = (id: string, label: string, onPress: () => void) => (
    <Pressable
      testID={id}
      onPress={onPress}
      style={{ padding: 6, backgroundColor: '#e5e7eb', borderRadius: 4 }}
    >
      <Text>{label}</Text>
    </Pressable>
  );
  return (
    <View style={{ flex: 1, padding: 12, gap: 8, backgroundColor: '#ffffff' }}>
      <View style={{ flexDirection: 'row', gap: 8 }}>
        {button('frame-cost-rows-100', '100 rows', () => setRows(100))}
        {button('frame-cost-rows-500', '500 rows', () => setRows(500))}
        {button('frame-cost-spin', 'Spin', () => setSpinning(true))}
        {button('frame-cost-stop', 'Stop', () => setSpinning(false))}
        <Text testID="frame-cost-count">{rows} rows</Text>
      </View>
      <ScrollView testID="frame-cost-list" style={{ height: 360, flexGrow: 0 }}>
        <View
          style={{
            height: 32,
            flexDirection: 'row',
            alignItems: 'center',
            paddingHorizontal: 12,
          }}
        >
          <Spinner spinning={spinning} />
        </View>
        {Array.from({ length: rows }, (_, index) => (
          <Row key={index} index={index} />
        ))}
      </ScrollView>
    </View>
  );
}
