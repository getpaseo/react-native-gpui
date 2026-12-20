import React, { useRef, useState } from 'react';
import { Pressable, ScrollView, StyleSheet, Text, View } from 'react-native';

const HIGHLIGHT_DELAY_MS = 300;

export default function HoverStabilityFixture() {
  const [highlighted, setHighlighted] = useState(false);
  const [enters, setEnters] = useState(0);
  const timer = useRef<ReturnType<typeof setTimeout>>(undefined);

  return (
    <View style={styles.screen}>
      <ScrollView testID="hover-stability-scroll" style={styles.scroll}>
        {Array.from({ length: 40 }, (_, index) => (
          <View key={index} style={styles.row}>
            <Text>{`row ${index}`}</Text>
            <View style={styles.hiddenActions}>
              <View style={styles.action}>
                <Text>rename</Text>
              </View>
            </View>
          </View>
        ))}
      </ScrollView>
      <Pressable
        testID="hover-stability-target"
        style={[styles.target, highlighted && styles.highlighted]}
        onHoverIn={() => {
          setEnters(count => count + 1);
          timer.current = setTimeout(
            () => setHighlighted(true),
            HIGHLIGHT_DELAY_MS,
          );
        }}
        onHoverOut={() => {
          clearTimeout(timer.current);
          setHighlighted(false);
        }}
      >
        <Text testID="hover-stability-state">
          {highlighted ? 'highlighted' : 'waiting'}
        </Text>
        <Text testID="hover-stability-enters">{`hover-ins: ${enters}`}</Text>
      </Pressable>
      <View pointerEvents="none" style={StyleSheet.absoluteFill}>
        <View style={StyleSheet.absoluteFill} />
      </View>
    </View>
  );
}

const styles = StyleSheet.create({
  screen: {
    flex: 1,
    flexDirection: 'row',
    gap: 16,
    padding: 16,
    backgroundColor: '#ffffff',
  },
  scroll: { width: 240, height: 240, backgroundColor: '#f1f5f9' },
  row: {
    height: 32,
    flexDirection: 'row',
    justifyContent: 'space-between',
    alignItems: 'center',
    paddingHorizontal: 8,
  },
  hiddenActions: { opacity: 0 },
  action: { paddingHorizontal: 6, backgroundColor: '#cbd5e1' },
  target: {
    width: 180,
    height: 80,
    alignItems: 'center',
    justifyContent: 'center',
    backgroundColor: '#e2e8f0',
  },
  highlighted: { backgroundColor: '#22c55e' },
});
