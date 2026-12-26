import React, { useRef, useState } from 'react';
import { Pressable, ScrollView, Text, View } from 'react-native';
import type { ScrollViewInstance } from 'react-native';
import { ScrollBar } from '@react-native-gpui/core/desktop';

export default function ScrollDragEventsFixture() {
  const scroll = useRef<ScrollViewInstance>(null);
  const [events, setEvents] = useState<string[]>([]);
  const [offset, setOffset] = useState(0);

  return (
    <View style={{ padding: 16, gap: 8 }}>
      <Pressable
        testID="drag-events-reset"
        onPress={() => {
          setEvents([]);
          setOffset(0);
          scroll.current?.scrollTo({ y: 0, animated: false });
        }}
        style={{ height: 24, width: 100, backgroundColor: '#ddd' }}
      >
        <Text>Reset</Text>
      </Pressable>
      <Text testID="drag-events-log">{events.join(',')}</Text>
      <Text testID="drag-events-offset">{String(Math.round(offset))}</Text>
      <ScrollView
        ref={scroll}
        testID="drag-events-scroll"
        style={{ height: 200, width: 300 }}
        scrollEventThrottle={16}
        onScrollBeginDrag={() => setEvents(prev => [...prev, 'begin'])}
        onScrollEndDrag={() => setEvents(prev => [...prev, 'end'])}
        onScroll={event => setOffset(event.nativeEvent.contentOffset.y)}
      >
        {Array.from({ length: 40 }, (_, index) => (
          <View
            key={index}
            style={{ height: 40, backgroundColor: index % 2 ? '#ddd' : '#eee' }}
          >
            <Text>{`row ${index}`}</Text>
          </View>
        ))}
        <ScrollBar
          visibility="auto"
          autoHideDelay={200}
          thickness={12}
          margin={2}
        />
      </ScrollView>
    </View>
  );
}
