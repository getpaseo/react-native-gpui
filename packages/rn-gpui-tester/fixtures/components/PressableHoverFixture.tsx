import React, { useState } from 'react';
import {
  Pressable,
  type PressableStateCallbackType,
  StyleSheet,
  Text,
  View,
} from 'react-native';

type HoverState = PressableStateCallbackType & { hovered?: boolean };

export default function PressableHoverFixture() {
  const [callbackCount, setCallbackCount] = useState(0);
  const [rowHovered, setRowHovered] = useState(false);

  return (
    <View testID="pressable-hover-fixture" style={styles.root}>
      <Pressable
        testID="pressable-render-prop"
        onHoverIn={() => setCallbackCount(count => count + 1)}
        onHoverOut={() => setCallbackCount(count => count - 1)}
        style={({ hovered }: HoverState) => [
          styles.box,
          { backgroundColor: hovered ? '#22c55e' : '#3b82f6' },
        ]}
      >
        {({ hovered }: HoverState) => (
          <Text testID="pressable-render-label">
            {hovered ? 'render hovered' : 'render idle'}
          </Text>
        )}
      </Pressable>

      <Pressable
        testID="pressable-disabled"
        disabled
        style={({ hovered }: HoverState) => [
          styles.box,
          { backgroundColor: hovered ? '#22c55e' : '#3b82f6' },
        ]}
      >
        {({ hovered }: HoverState) => (
          <Text testID="pressable-disabled-label">
            {hovered ? 'disabled hovered' : 'disabled idle'}
          </Text>
        )}
      </Pressable>

      <View
        testID="pressable-parent-row"
        onPointerEnter={() => setRowHovered(true)}
        onPointerLeave={() => setRowHovered(false)}
        style={[
          styles.row,
          { backgroundColor: rowHovered ? '#22c55e' : '#3b82f6' },
        ]}
      >
        <Pressable testID="pressable-nested-child" style={styles.nestedChild}>
          <Text testID="pressable-row-label">
            {rowHovered ? 'row active' : 'row idle'}
          </Text>
        </Pressable>
      </View>

      <View testID="pressable-outside" style={styles.outside} />
      <Text testID="pressable-hover-count">{String(callbackCount)}</Text>
    </View>
  );
}

const styles = StyleSheet.create({
  root: {
    flex: 1,
    backgroundColor: '#ffffff',
    padding: 32,
    gap: 20,
  },
  box: {
    width: 220,
    height: 56,
    justifyContent: 'center',
    alignItems: 'center',
  },
  row: {
    width: 220,
    height: 56,
    justifyContent: 'center',
  },
  nestedChild: {
    width: 120,
    height: 56,
    justifyContent: 'center',
    alignItems: 'center',
  },
  outside: {
    width: 220,
    height: 56,
  },
});
