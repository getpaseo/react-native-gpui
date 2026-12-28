import React, { useRef, useState } from 'react';
import { Text, TextInput, View } from 'react-native';

type KeyEvent = {
  nativeEvent: {
    key: string;
    metaKey?: boolean;
    ctrlKey?: boolean;
    shiftKey?: boolean;
  };
};

type InputRef = React.ElementRef<typeof TextInput> & {
  setNativeProps(props: {
    text?: string;
    selection?: { start: number; end: number };
  }): void;
};

const inputStyle = {
  width: 420,
  borderWidth: 1,
  borderColor: '#94a3b8',
  padding: 6,
  color: '#0f172a',
};

export default function TextInputUndoRedoFixture() {
  const multilineRef = useRef<InputRef>(null);
  const [multilineText, setMultilineText] = useState('');
  const [singleLine, setSingleLine] = useState('');
  const [upper, setUpper] = useState('');
  const [fallthroughCount, setFallthroughCount] = useState(0);

  return (
    <View style={{ flex: 1, padding: 16, gap: 10, backgroundColor: '#ffffff' }}>
      <TextInput
        testID="undo-multiline"
        accessible
        multiline
        ref={multilineRef}
        onChangeText={setMultilineText}
        onKeyPress={(event: KeyEvent) => {
          if (event.nativeEvent.key === 'F2') {
            multilineRef.current?.setNativeProps({
              text: 'check @src/app.ts ',
              selection: { start: 18, end: 18 },
            });
            setMultilineText('check @src/app.ts ');
          }
        }}
        style={[inputStyle, { height: 80 }]}
      />
      <Text testID="undo-multiline-state">{multilineText}</Text>

      <TextInput
        testID="undo-single-controlled"
        accessible
        value={singleLine}
        onChangeText={setSingleLine}
        style={[inputStyle, { height: 34 }]}
      />
      <Text testID="undo-single-controlled-state">{singleLine}</Text>

      <TextInput
        testID="undo-upper-controlled"
        accessible
        value={upper}
        onChangeText={next => setUpper(next.toUpperCase())}
        style={[inputStyle, { height: 34 }]}
      />
      <Text testID="undo-upper-controlled-state">{upper}</Text>

      <View
        testID="undo-fallthrough-target"
        accessible
        focusable
        onKeyDown={(event: KeyEvent) => {
          const { key, metaKey, ctrlKey } = event.nativeEvent;
          if (key.toLowerCase() === 'z' && (metaKey || ctrlKey)) {
            setFallthroughCount(count => count + 1);
          }
        }}
        style={{
          width: 200,
          height: 36,
          borderWidth: 1,
          borderColor: '#cbd5e1',
          justifyContent: 'center',
          paddingHorizontal: 8,
        }}
      >
        <Text testID="undo-fallthrough-count">{fallthroughCount}</Text>
      </View>
    </View>
  );
}
