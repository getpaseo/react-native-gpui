/**
 * `pointerEvents="none"` views laid over and inside things that take the
 * pointer: a right press under an overlay, and a title bar button whose label is
 * drawn in front of it.
 *
 * @format
 */

import React, { useState } from 'react';
import { Pressable, StyleSheet, Text, TextInput, View } from 'react-native';

function PointerPassthroughFixture() {
  const [presses, setPresses] = useState(0);
  const [menuOpened, setMenuOpened] = useState(false);

  return (
    <View style={styles.page}>
      <View desktopDragRegion style={styles.titleBar}>
        <View style={styles.back}>
          <Pressable
            testID="passthrough-back"
            style={styles.highlight}
            onPress={() => setPresses(count => count + 1)}
          />
          <View pointerEvents="none" style={styles.backLabel}>
            <View>
              <Text>Back</Text>
            </View>
          </View>
        </View>
        <Text testID="passthrough-presses">{`Back pressed ${presses} times`}</Text>
      </View>

      <View style={styles.area}>
        <View
          testID="passthrough-target"
          style={styles.target}
          onContextMenu={() => setMenuOpened(true)}
        >
          <Text>Right-click me</Text>
        </View>
        <TextInput
          testID="passthrough-input"
          defaultValue="Right-click this text input"
          style={styles.input}
        />
        <View pointerEvents="none" style={styles.overlay}>
          <View style={styles.tint}>
            <Text>{'pointerEvents="none" overlay'}</Text>
          </View>
        </View>
      </View>

      <View style={styles.menu}>
        <Text testID="passthrough-menu">
          {menuOpened ? 'Context menu opened' : 'No context menu yet'}
        </Text>
      </View>
    </View>
  );
}

const styles = StyleSheet.create({
  page: { flex: 1, backgroundColor: '#ffffff' },
  titleBar: {
    flexDirection: 'row',
    alignItems: 'center',
    gap: 24,
    height: 48,
    paddingHorizontal: 16,
    backgroundColor: '#e4e4e7',
  },
  back: { width: 120, height: 32 },
  highlight: { ...StyleSheet.absoluteFill, backgroundColor: '#bfdbfe' },
  backLabel: {
    ...StyleSheet.absoluteFill,
    alignItems: 'center',
    justifyContent: 'center',
  },
  area: { margin: 16, width: 360, height: 140 },
  target: { height: 80, padding: 12, backgroundColor: '#dcfce7' },
  input: {
    marginTop: 12,
    height: 40,
    borderWidth: 1,
    borderColor: '#a1a1aa',
    paddingHorizontal: 8,
  },
  overlay: { ...StyleSheet.absoluteFill },
  tint: {
    flex: 1,
    alignItems: 'flex-end',
    padding: 8,
    backgroundColor: 'rgba(244, 63, 94, 0.18)',
  },
  menu: { marginHorizontal: 16 },
});

export default PointerPassthroughFixture;
