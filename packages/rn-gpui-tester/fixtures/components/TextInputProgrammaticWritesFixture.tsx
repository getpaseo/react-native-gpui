import React, { useRef, useState } from 'react';
import { Text, TextInput, View } from 'react-native';

type KeyPressEvent = { nativeEvent: { key: string }; target: unknown };

type InputRef = React.ElementRef<typeof TextInput> & {
  setNativeProps(props: {
    text?: string;
    selection?: { start: number; end: number };
    style?: { width: number };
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

/** Runs an action on its key, so the input keeps its focus and caret. */
function onKey(actions: Record<string, (event: KeyPressEvent) => void>) {
  return (event: KeyPressEvent) => actions[event.nativeEvent.key]?.(event);
}

export default function TextInputProgrammaticWritesFixture() {
  const nativeSelection = useRef<InputRef>(null);
  const command = useRef<InputRef>(null);
  const replace = useRef<InputRef>(null);
  const cleared = useRef<InputRef>(null);
  const [controlled, setControlled] = useState('');
  const [lettersOnly, setLettersOnly] = useState('');
  const [selection, setSelection] = useState({ start: 0, end: 0 });
  const inline = useRef<InputRef | null>(null);
  /** Every `setNativeProps` the inline ref has been handed. */
  const inlineMethods = useRef(new Set<unknown>());
  const [inlineMethodCount, setInlineMethodCount] = useState(0);
  const [, setInlineDraft] = useState('');
  const [released, setReleased] = useState(false);
  const [held, setHeld] = useState('');

  const writeInline = (props: Parameters<InputRef['setNativeProps']>[0]) => {
    inline.current?.setNativeProps(props);
    setInlineMethodCount(inlineMethods.current.size);
  };

  return (
    <View style={{ flex: 1, padding: 16, gap: 8, backgroundColor: '#ffffff' }}>
      <TextInput
        testID="writes-native-selection"
        accessible
        ref={nativeSelection}
        style={style}
        onKeyPress={onKey({
          F2: () =>
            nativeSelection.current?.setNativeProps({
              selection: { start: 15, end: 15 },
            }),
        })}
      />
      <TextInput
        testID="writes-set-selection"
        accessible
        ref={command}
        style={style}
        onKeyPress={onKey({ F2: () => command.current?.setSelection?.(2, 2) })}
      />
      <TextInput
        testID="writes-native-text"
        accessible
        ref={replace}
        style={style}
        onKeyPress={onKey({
          F2: () =>
            replace.current?.setNativeProps({
              text: 'check @src/app.ts ',
              selection: { start: 18, end: 18 },
            }),
        })}
      />
      <TextInput
        testID="writes-controlled"
        accessible
        style={style}
        value={controlled}
        onChangeText={setControlled}
        onKeyPress={onKey({ F2: () => setControlled('replaced') })}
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
        onKeyPress={onKey({ F2: () => setSelection({ start: 4, end: 4 }) })}
      />
      <TextInput
        testID="writes-clear"
        accessible
        ref={cleared}
        style={style}
        onKeyPress={onKey({ F2: () => cleared.current?.clear() })}
      />
      <TextInput
        testID="writes-inline-ref"
        accessible
        // A new function on every render, and typing renders this component.
        ref={node => {
          inline.current = node as InputRef | null;
          if (node)
            inlineMethods.current.add((node as InputRef).setNativeProps);
        }}
        style={style}
        onChangeText={setInlineDraft}
        onKeyPress={onKey({
          F2: () => writeInline({ style: { width: 300 } }),
          F3: () => writeInline({ selection: { start: 2, end: 2 } }),
          F4: () =>
            writeInline({
              selection: { start: 0, end: 0 },
              style: { width: 200 },
            }),
        })}
      />
      <Text testID="writes-inline-ref-methods">{inlineMethodCount}</Text>
      <TextInput
        testID="writes-no-ref"
        accessible
        style={style}
        onKeyPress={onKey({
          F2: event =>
            (event.target as InputRef).setNativeProps({
              selection: { start: 2, end: 2 },
            }),
        })}
      />
      <TextInput
        testID="writes-released"
        accessible
        style={style}
        value={released ? undefined : held}
        onChangeText={setHeld}
        onKeyPress={onKey({ F2: () => setReleased(true) })}
      />
    </View>
  );
}
