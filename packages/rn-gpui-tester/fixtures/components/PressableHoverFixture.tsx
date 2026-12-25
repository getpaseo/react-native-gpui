import React, { useState } from 'react';
import {
  type PointerEvent,
  Pressable,
  type PressableStateCallbackType,
  StyleSheet,
  Text,
  View,
} from 'react-native';

type HoverState = PressableStateCallbackType & { hovered?: boolean };

function useEventLog() {
  const [log, setLog] = useState('');
  const append = (entry: string) => setLog(previous => `${previous}${entry},`);
  const pointerHandlers = {
    onPointerEnter: (event: PointerEvent) =>
      append(`enter:${event.nativeEvent.pointerType}`),
    onPointerLeave: (event: PointerEvent) =>
      append(`leave:${event.nativeEvent.pointerType}`),
  };
  return { log, append, pointerHandlers };
}

export default function PressableHoverFixture() {
  const [callbackCount, setCallbackCount] = useState(0);
  const [rowHovered, setRowHovered] = useState(false);
  const pointerOnly = useEventLog();
  const pointerAndState = useEventLog();
  const pointerAndHover = useEventLog();
  const delayed = useEventLog();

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

      <Pressable
        testID="pressable-pointer-only"
        {...pointerOnly.pointerHandlers}
        style={styles.box}
      >
        <Text testID="pressable-pointer-only-log">{pointerOnly.log}</Text>
      </Pressable>

      <Pressable
        testID="pressable-pointer-state"
        {...pointerAndState.pointerHandlers}
        style={styles.box}
      >
        {({ hovered }: HoverState) => (
          <>
            <Text testID="pressable-pointer-state-label">
              {hovered ? 'state hovered' : 'state idle'}
            </Text>
            <Text testID="pressable-pointer-state-log">
              {pointerAndState.log}
            </Text>
          </>
        )}
      </Pressable>

      <Pressable
        testID="pressable-pointer-hover"
        {...pointerAndHover.pointerHandlers}
        delayHoverIn={200}
        onHoverIn={() => pointerAndHover.append('hover-in')}
        onHoverOut={() =>
          // Tells the callback of the latest render from an earlier one.
          pointerAndHover.append(
            pointerAndHover.log.includes('hover-in')
              ? 'hover-out'
              : 'stale-hover-out',
          )
        }
        style={styles.box}
      >
        <Text testID="pressable-pointer-hover-log">{pointerAndHover.log}</Text>
      </Pressable>

      <Pressable
        testID="pressable-hover-delays"
        delayHoverIn={1000}
        delayHoverOut={1000}
        onHoverIn={event =>
          delayed.append(`in:${typeof event.nativeEvent.pageX}`)
        }
        onHoverOut={event =>
          delayed.append(`out:${typeof event.nativeEvent.pageX}`)
        }
        style={styles.box}
      >
        <Text testID="pressable-hover-delays-log">{delayed.log}</Text>
      </Pressable>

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
