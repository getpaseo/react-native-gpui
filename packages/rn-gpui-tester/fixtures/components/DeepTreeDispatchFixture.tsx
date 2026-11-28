import React, { useState } from 'react';
import { Pressable, StyleSheet, Text, View } from 'react-native';

const TREE_DEPTH = 450;

function DeepBranch({
  remaining,
  phase,
}: {
  remaining: number;
  phase: 'initial' | 'updated';
}) {
  if (remaining <= 0) {
    return (
      <View
        testID="deep-tree-leaf"
        style={[
          styles.leaf,
          phase === 'updated' ? styles.leafUpdated : styles.leafInitial,
        ]}
      >
        <Text testID="deep-tree-label">{`depth:${TREE_DEPTH}:${phase}`}</Text>
      </View>
    );
  }
  return (
    <View collapsable={false}>
      <DeepBranch remaining={remaining - 1} phase={phase} />
    </View>
  );
}

export default function DeepTreeDispatchFixture() {
  const [phase, setPhase] = useState<'initial' | 'updated'>('initial');

  return (
    <View testID="deep-tree-dispatch-fixture" style={styles.root}>
      <Pressable
        testID="deep-tree-toggle"
        onPress={() =>
          setPhase(current => (current === 'initial' ? 'updated' : 'initial'))
        }
        style={styles.button}
      >
        <Text>Mutate deep tree</Text>
      </Pressable>
      <DeepBranch remaining={TREE_DEPTH} phase={phase} />
    </View>
  );
}

const styles = StyleSheet.create({
  root: {
    flex: 1,
    padding: 24,
    backgroundColor: '#ffffff',
  },
  button: {
    width: 180,
    height: 36,
    backgroundColor: '#cbd5e1',
    justifyContent: 'center',
    alignItems: 'center',
    marginBottom: 12,
  },
  leaf: {
    padding: 8,
  },
  leafInitial: {
    backgroundColor: '#e2e8f0',
  },
  leafUpdated: {
    backgroundColor: '#bbf7d0',
  },
});
