import React, { useState } from 'react';
import { StyleSheet, Text, TextInput, View } from 'react-native';

const sizes = [13, 15, 16, 20];

// A controlled multiline input with no height of its own: its height is the
// height of the text React last committed.
function ControlledMultiline({
  testID,
  lineHeight,
}: {
  testID: string;
  lineHeight?: number;
}) {
  const [value, setValue] = useState('');
  return (
    <TextInput
      testID={testID}
      multiline
      value={value}
      onChangeText={setValue}
      style={[
        styles.multiline,
        lineHeight !== undefined
          ? { fontSize: 15, lineHeight }
          : { fontSize: 15 },
      ]}
    />
  );
}

function TextInputLineHeightFixture() {
  return (
    <View style={styles.page}>
      {sizes.map(size => (
        <View key={size} style={styles.row}>
          <Text testID={`line-text-${size}`} style={{ fontSize: size }}>
            Hxg
          </Text>
          <TextInput
            testID={`line-input-${size}`}
            defaultValue="Hxg"
            style={[styles.input, { fontSize: size }]}
          />
          <TextInput
            testID={`line-placeholder-${size}`}
            placeholder="Hxg"
            style={[styles.input, { fontSize: size }]}
          />
          <TextInput
            testID={`line-empty-${size}`}
            style={[styles.input, { fontSize: size }]}
          />
          <TextInput
            testID={`line-explicit-${size}`}
            defaultValue="Hxg"
            style={[styles.input, { fontSize: size, lineHeight: size * 2 }]}
          />
        </View>
      ))}
      <ControlledMultiline testID="line-multiline" lineHeight={20} />
      <ControlledMultiline testID="line-multiline-natural" />
    </View>
  );
}

const styles = StyleSheet.create({
  page: { flex: 1, padding: 24, gap: 12, backgroundColor: '#fff' },
  row: { flexDirection: 'row', alignItems: 'flex-start', gap: 12 },
  input: { width: 80, padding: 0 },
  multiline: { width: 200, padding: 0, backgroundColor: '#f3f4f6' },
});

export default TextInputLineHeightFixture;
