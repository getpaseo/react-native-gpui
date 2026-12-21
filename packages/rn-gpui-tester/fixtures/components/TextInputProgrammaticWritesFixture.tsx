import React, { useRef, useState } from 'react';
import { TextInput, View } from 'react-native';

type KeyPressEvent = { nativeEvent: { key: string } };

type InputRef = React.ElementRef<typeof TextInput> & {
  setNativeProps(props: {
    text?: string;
    selection?: { start: number; end: number };
  }): void;
};

const style = {
  height: 32,
  width: 400,
  borderWidth: 1,
  borderColor: '#94a3b8',
  padding: 4,
  color: '#0f172a',
};

/** Runs `action` when F2 is pressed, so the input keeps its focus and caret. */
function onF2(action: () => void) {
  return (event: KeyPressEvent) => {
    if (event.nativeEvent.key === 'F2') action();
  };
}

export default function TextInputProgrammaticWritesFixture() {
  const nativeSelection = useRef<InputRef>(null);
  const command = useRef<InputRef>(null);
  const replace = useRef<InputRef>(null);
  const cleared = useRef<InputRef>(null);
  const [controlled, setControlled] = useState('');
  const [lettersOnly, setLettersOnly] = useState('');
  const [selection, setSelection] = useState({ start: 0, end: 0 });

  return (
    <View style={{ flex: 1, padding: 16, gap: 8, backgroundColor: '#ffffff' }}>
      <TextInput
        testID="writes-native-selection"
        accessible
        ref={nativeSelection}
        style={style}
        onKeyPress={onF2(() =>
          nativeSelection.current?.setNativeProps({
            selection: { start: 15, end: 15 },
          }),
        )}
      />
      <TextInput
        testID="writes-set-selection"
        accessible
        ref={command}
        style={style}
        onKeyPress={onF2(() => command.current?.setSelection?.(2, 2))}
      />
      <TextInput
        testID="writes-native-text"
        accessible
        ref={replace}
        style={style}
        onKeyPress={onF2(() =>
          replace.current?.setNativeProps({
            text: 'check @src/app.ts ',
            selection: { start: 18, end: 18 },
          }),
        )}
      />
      <TextInput
        testID="writes-controlled"
        accessible
        style={style}
        value={controlled}
        onChangeText={setControlled}
        onKeyPress={onF2(() => setControlled('replaced'))}
      />
      <TextInput
        testID="writes-rejecting"
        accessible
        style={style}
        value={lettersOnly}
        onChangeText={next => setLettersOnly(next.replace(/[0-9]/g, ''))}
      />
      <TextInput
        testID="writes-selection-prop"
        accessible
        style={style}
        defaultValue="world"
        // A new object on every render, as inline props are.
        selection={{ start: selection.start, end: selection.end }}
        onKeyPress={onF2(() => setSelection({ start: 4, end: 4 }))}
      />
      <TextInput
        testID="writes-clear"
        accessible
        ref={cleared}
        style={style}
        onKeyPress={onF2(() => cleared.current?.clear())}
      />
    </View>
  );
}
