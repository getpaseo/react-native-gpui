import React, { useCallback, useState } from 'react';
import {
  Image,
  type LayoutChangeEvent,
  Pressable,
  ScrollView,
  StyleSheet,
  Text,
  TextInput,
  View,
} from 'react-native';

const RED_2X3 =
  'data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAIAAAADCAYAAAC56t6BAAAAEUlEQVR4nGP4z8DwH4QZMBgAoXkL9U3EmgcAAAAASUVORK5CYII=';

type LayoutEntry = {
  count: number;
  keys: string[];
  layout: { x: number; y: number; width: number; height: number };
};

export default function OnLayoutFixture() {
  const [expanded, setExpanded] = useState(false);
  const [layouts, setLayouts] = useState<Record<string, LayoutEntry>>({});

  const record = useCallback((key: string, event: LayoutChangeEvent) => {
    const layout = event.nativeEvent.layout;
    const keys = Object.keys(layout).sort();
    setLayouts(previous => ({
      ...previous,
      [key]: {
        count: (previous[key]?.count ?? 0) + 1,
        keys,
        layout,
      },
    }));
  }, []);

  const onViewLayout = useCallback(
    (event: LayoutChangeEvent) => record('view', event),
    [record],
  );
  const onTextLayout = useCallback(
    (event: LayoutChangeEvent) => record('text', event),
    [record],
  );
  const onInputLayout = useCallback(
    (event: LayoutChangeEvent) => record('textInput', event),
    [record],
  );
  const onImageLayout = useCallback(
    (event: LayoutChangeEvent) => record('image', event),
    [record],
  );
  const onScrollLayout = useCallback(
    (event: LayoutChangeEvent) => record('scrollView', event),
    [record],
  );

  return (
    <View testID="on-layout-fixture" style={styles.root}>
      <Pressable
        testID="on-layout-resize"
        onPress={() => setExpanded(value => !value)}
        style={styles.button}
      >
        <Text>{expanded ? 'Shrink' : 'Expand'}</Text>
      </Pressable>
      <View
        testID="on-layout-view"
        onLayout={onViewLayout}
        style={{
          width: expanded ? 180 : 120,
          height: 24,
          backgroundColor: '#e2e8f0',
        }}
      />
      <Text testID="on-layout-text" onLayout={onTextLayout}>
        {expanded ? 'Measure a much longer text label' : 'Short label'}
      </Text>
      <TextInput
        testID="on-layout-text-input"
        onLayout={onInputLayout}
        defaultValue="hi"
        style={{
          width: expanded ? 200 : 140,
          height: 32,
          borderWidth: 1,
          borderColor: '#94a3b8',
        }}
      />
      <Image
        testID="on-layout-image"
        source={{ uri: RED_2X3 }}
        onLayout={onImageLayout}
        style={{
          width: expanded ? 96 : 64,
          height: 32,
          backgroundColor: '#cbd5e1',
        }}
      />
      <ScrollView
        testID="on-layout-scroll"
        onLayout={onScrollLayout}
        style={[styles.scroll, { width: expanded ? 210 : 150 }]}
      >
        <View style={{ width: expanded ? 210 : 150, height: 80 }} />
      </ScrollView>
      <Text testID="on-layout-results">{JSON.stringify(layouts)}</Text>
    </View>
  );
}

const styles = StyleSheet.create({
  root: {
    flex: 1,
    alignItems: 'flex-start',
    backgroundColor: '#ffffff',
    padding: 32,
    gap: 12,
  },
  button: {
    width: 160,
    height: 32,
    backgroundColor: '#cbd5e1',
    justifyContent: 'center',
    alignItems: 'center',
  },
  scroll: {
    flexGrow: 0,
    flexShrink: 0,
    height: 40,
    backgroundColor: '#e2e8f0',
  },
});
