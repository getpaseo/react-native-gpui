import React, { useState } from 'react';
import { Pressable, ScrollView, Text, View } from 'react-native';

export default function PopoverMaxHeightFixture() {
  const [detailHeight, setDetailHeight] = useState(120);
  const [detailOffset, setDetailOffset] = useState(0);
  const [listTallOffset, setListTallOffset] = useState(0);

  return (
    <View style={{ flex: 1, backgroundColor: '#fff' }}>
      <View
        style={{
          flexDirection: 'row',
          gap: 8,
          padding: 8,
          height: 44,
          alignItems: 'center',
        }}
      >
        <Pressable
          testID="set-tall"
          onPress={() => {
            setDetailOffset(0);
            setDetailHeight(700);
          }}
          style={{ paddingHorizontal: 10, paddingVertical: 4 }}
        >
          <Text>Tall</Text>
        </Pressable>
        <Pressable
          testID="set-short"
          onPress={() => {
            setDetailOffset(0);
            setDetailHeight(120);
          }}
          style={{ paddingHorizontal: 10, paddingVertical: 4 }}
        >
          <Text>Short</Text>
        </Pressable>
        <Text testID="detail-offset">{String(Math.round(detailOffset))}</Text>
        <Text testID="list-tall-offset">
          {String(Math.round(listTallOffset))}
        </Text>
      </View>

      {/* Detail popover: absolute + maxHeight 440 + nested flex: 1 + ScrollView + footer */}
      <View
        testID="detail-popover"
        style={{
          position: 'absolute',
          top: 60,
          left: 20,
          width: 320,
          maxHeight: 440,
          borderWidth: 1,
          borderColor: '#ccc',
          overflow: 'hidden',
        }}
      >
        <View style={{ flexGrow: 1, flexShrink: 1, minHeight: 0 }}>
          <View style={{ flexGrow: 1, flexShrink: 1, minHeight: 0 }}>
            <View
              testID="detail-popover-view"
              style={{ flex: 1, minHeight: 0 }}
            >
              <View
                testID="detail-header"
                style={{ height: 44, backgroundColor: '#eef' }}
              />
              <View testID="detail-body" style={{ flex: 1, minHeight: 0 }}>
                <ScrollView
                  testID="detail-scroll"
                  style={{ flex: 1, minHeight: 0 }}
                  scrollEventThrottle={16}
                  onScroll={event =>
                    setDetailOffset(event.nativeEvent.contentOffset.y)
                  }
                >
                  <View
                    testID="detail-content"
                    style={{ height: detailHeight, backgroundColor: '#efe' }}
                  />
                </ScrollView>
                <View
                  testID="detail-footer"
                  style={{ height: 68, backgroundColor: '#fee' }}
                />
              </View>
            </View>
          </View>
        </View>
      </View>

      {/* Tall list popover */}
      <View
        testID="list-tall-popover"
        style={{
          position: 'absolute',
          top: 60,
          left: 360,
          width: 180,
          maxHeight: 440,
          borderWidth: 1,
          borderColor: '#ccc',
          overflow: 'hidden',
        }}
      >
        <ScrollView
          testID="list-tall-scroll"
          style={{ flex: 1, minHeight: 0 }}
          scrollEventThrottle={16}
          onScroll={event =>
            setListTallOffset(event.nativeEvent.contentOffset.y)
          }
        >
          <View
            testID="list-tall-content"
            style={{ height: 700, backgroundColor: '#def' }}
          />
        </ScrollView>
      </View>

      {/* Short list popover */}
      <View
        testID="list-short-popover"
        style={{
          position: 'absolute',
          top: 60,
          left: 560,
          width: 180,
          maxHeight: 440,
          borderWidth: 1,
          borderColor: '#ccc',
          overflow: 'hidden',
        }}
      >
        <ScrollView
          testID="list-short-scroll"
          style={{ flex: 1, minHeight: 0 }}
        >
          <View
            testID="list-short-content"
            style={{ height: 160, backgroundColor: '#fde' }}
          />
        </ScrollView>
      </View>

      {/* Short static popover */}
      <View
        testID="static-short-popover"
        style={{
          position: 'absolute',
          top: 260,
          left: 560,
          width: 180,
          maxHeight: 440,
          borderWidth: 1,
          borderColor: '#ccc',
          overflow: 'hidden',
        }}
      >
        <View testID="static-short-view" style={{ flex: 1, minHeight: 0 }}>
          <View style={{ height: 96, backgroundColor: '#efd' }} />
        </View>
      </View>

      {/* Tall static popover */}
      <View
        testID="static-tall-popover"
        style={{
          position: 'absolute',
          top: 60,
          left: 760,
          width: 220,
          maxHeight: 440,
          borderWidth: 1,
          borderColor: '#ccc',
          overflow: 'hidden',
        }}
      >
        <View testID="static-tall-view" style={{ flex: 1, minHeight: 0 }}>
          <View style={{ height: 44, backgroundColor: '#eef' }} />
          <View
            testID="static-tall-body"
            style={{ flex: 1, minHeight: 0, overflow: 'hidden' }}
          >
            <View style={{ height: 788, backgroundColor: '#efe' }} />
          </View>
          <View
            testID="static-tall-footer"
            style={{ height: 68, backgroundColor: '#fee' }}
          />
        </View>
      </View>
    </View>
  );
}
