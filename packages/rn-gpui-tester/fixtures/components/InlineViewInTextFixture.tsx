import React, { useState } from 'react';
import { Pressable, Text, View } from 'react-native';

export default function InlineViewInTextFixture() {
  const [boxClicks, setBoxClicks] = useState(0);
  const [markerClicks, setMarkerClicks] = useState(0);

  return (
    <View
      testID="inline-view-in-text-root"
      style={{
        backgroundColor: '#ffffff',
        padding: 16,
        gap: 16,
        alignItems: 'flex-start',
      }}
    >
      <Text testID="plain-text" style={{ fontSize: 14, color: '#111111' }}>
        {'before  after'}
      </Text>

      <Text testID="inline-text" style={{ fontSize: 14, color: '#111111' }}>
        {'before '}
        <Pressable
          testID="inline-box"
          onPress={() => setBoxClicks(count => count + 1)}
          style={{ width: 40, height: 20, backgroundColor: '#ef4444' }}
        />
        {' after'}
      </Text>
      <Text testID="inline-box-clicks">{String(boxClicks)}</Text>

      <Pressable
        testID="marker-button"
        onPress={() => setMarkerClicks(count => count + 1)}
        style={{
          paddingHorizontal: 12,
          paddingVertical: 6,
          borderWidth: 1,
          borderColor: '#cbd5e1',
          borderRadius: 6,
        }}
      >
        <Text testID="marker-outer-text" style={{ fontSize: 13 }}>
          <View
            testID="marker-row"
            style={{
              flexDirection: 'row',
              alignItems: 'center',
              gap: 6,
            }}
          >
            <View
              testID="marker-icon-left"
              style={{ width: 14, height: 14, backgroundColor: '#3b82f6' }}
            />
            <Text
              testID="marker-label"
              style={{ fontSize: 13, color: '#111111' }}
            >
              Switched from A to B
            </Text>
            <View
              testID="marker-icon-right"
              style={{ width: 14, height: 14, backgroundColor: '#10b981' }}
            />
          </View>
        </Text>
      </Pressable>
      <Text testID="marker-clicks">{String(markerClicks)}</Text>

      <View style={{ width: 110 }}>
        <Text testID="wrap-text" style={{ fontSize: 14, color: '#111111' }}>
          {'alpha '}
          <View
            testID="wrap-box-1"
            style={{ width: 40, height: 18, backgroundColor: '#f59e0b' }}
          />
          {' beta '}
          <View
            testID="wrap-box-2"
            style={{ width: 40, height: 18, backgroundColor: '#8b5cf6' }}
          />
          {' gamma'}
        </Text>
      </View>

      <View style={{ width: 90 }}>
        <Text
          testID="trunc-text"
          numberOfLines={1}
          style={{ fontSize: 14, color: '#111111' }}
        >
          <View
            testID="kept-box"
            style={{ width: 20, height: 16, backgroundColor: '#14b8a6' }}
          />
          {' Hello world '}
          <View
            testID="trunc-box"
            style={{ width: 40, height: 16, backgroundColor: '#06b6d4' }}
          />
          {' tail'}
        </Text>
      </View>

      <View style={{ width: 300 }}>
        <Text
          testID="center-text"
          style={{ fontSize: 14, color: '#111111', textAlign: 'center' }}
        >
          {'hi '}
          <View
            testID="center-box"
            style={{ width: 30, height: 16, backgroundColor: '#ec4899' }}
          />
        </Text>
      </View>
    </View>
  );
}
