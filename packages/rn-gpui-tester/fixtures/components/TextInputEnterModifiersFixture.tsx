import React, { useRef, useState } from 'react';
import { Text, TextInput, View } from 'react-native';

type KeyPressEvent = {
  nativeEvent: {
    key: string;
    shiftKey?: boolean;
    ctrlKey?: boolean;
    altKey?: boolean;
    metaKey?: boolean;
  };
};

export default function TextInputEnterModifiersFixture() {
  const [text, setText] = useState('');
  const [submits, setSubmits] = useState<string[]>([]);
  const [keyPresses, setKeyPresses] = useState<string[]>([]);
  const keyLog = useRef<string[]>([]);
  const submitLog = useRef<string[]>([]);

  return (
    <View style={{ flex: 1, padding: 16, gap: 12, backgroundColor: '#ffffff' }}>
      <TextInput
        testID="enter-modifiers-input"
        accessible
        multiline
        submitBehavior="submit"
        value={text}
        onChangeText={setText}
        onSubmitEditing={event => {
          submitLog.current = [...submitLog.current, event.nativeEvent.text];
          setSubmits(submitLog.current);
        }}
        onKeyPress={(event: KeyPressEvent) => {
          const e = event.nativeEvent;
          if (e.key === 'Enter' || e.key === 'enter') {
            keyLog.current = [
              ...keyLog.current,
              `${e.key}:shift=${Boolean(e.shiftKey)}:ctrl=${Boolean(e.ctrlKey)}:alt=${Boolean(e.altKey)}:meta=${Boolean(e.metaKey)}`,
            ];
            setKeyPresses(keyLog.current);
          }
        }}
        style={{
          height: 120,
          borderWidth: 1,
          borderColor: '#94a3b8',
          padding: 8,
          color: '#0f172a',
        }}
      />
      <Text testID="enter-modifiers-text">{JSON.stringify(text)}</Text>
      <Text testID="enter-modifiers-submits">{JSON.stringify(submits)}</Text>
      <Text testID="enter-modifiers-keys">{JSON.stringify(keyPresses)}</Text>
    </View>
  );
}
