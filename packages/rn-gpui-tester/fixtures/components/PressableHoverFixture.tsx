import React, { useState } from 'react';
import {
  type MouseEvent,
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

function describeMouseEvent({ nativeEvent: e }: MouseEvent) {
  const stamp = e.timestamp > 0 ? '' : ' without timestamp';
  return `${e.clientX}x${e.clientY} ${e.pageX}x${e.pageY}${stamp}`;
}

export default function PressableHoverFixture() {
  const [callbackCount, setCallbackCount] = useState(0);
  const [rowHovered, setRowHovered] = useState(false);
  const pointerOnly = useEventLog();
  const pointerAndState = useEventLog();
  const pointerAndHover = useEventLog();
  const delayed = useEventLog();
  const latest = useEventLog();
  const unmounting = useEventLog();
  const throwing = useEventLog();
  const [version, setVersion] = useState(1);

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
        // Longer than any assertion waits.
        delayHoverIn={60_000}
        delayHoverOut={60_000}
        onHoverIn={() => pointerAndHover.append('hover-in')}
        onHoverOut={() => pointerAndHover.append('hover-out')}
        style={styles.box}
      >
        <Text testID="pressable-pointer-hover-log">{pointerAndHover.log}</Text>
      </Pressable>

      <Pressable
        testID="pressable-hover-delays"
        delayHoverIn={1000}
        delayHoverOut={1000}
        onHoverIn={event => delayed.append(`in:${describeMouseEvent(event)}`)}
        onHoverOut={event => delayed.append(`out:${describeMouseEvent(event)}`)}
        style={styles.box}
      >
        <Text testID="pressable-hover-delays-log">{delayed.log}</Text>
      </Pressable>

      <Pressable
        testID="pressable-latest-callback"
        delayHoverIn={200}
        delayHoverOut={200}
        onPointerEnter={() => setVersion(2)}
        onPointerLeave={() => setVersion(3)}
        onHoverIn={() => latest.append(`in:${version}`)}
        onHoverOut={() => latest.append(`out:${version}`)}
        style={styles.box}
      >
        <Text testID="pressable-latest-callback-log">{latest.log}</Text>
      </Pressable>

      <Pressable
        testID="pressable-throwing-handlers"
        onPointerEnter={() => {
          throw new Error('pointer enter handler failed');
        }}
        onPointerLeave={() => {
          throw new Error('pointer leave handler failed');
        }}
        onHoverIn={() => throwing.append('hover-in')}
        onHoverOut={() => throwing.append('hover-out')}
        style={styles.box}
      >
        <Text testID="pressable-throwing-handlers-log">{throwing.log}</Text>
      </Pressable>

      {unmounting.log === '' && (
        <Pressable
          testID="pressable-unmounting"
          delayHoverIn={200}
          onPointerEnter={() => {
            unmounting.append('unmounted');
            setTimeout(() => unmounting.append('delay over'), 400);
          }}
          onHoverIn={() => unmounting.append('hover-in')}
          style={styles.box}
        />
      )}
      <Text testID="pressable-unmounting-log">{unmounting.log}</Text>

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
