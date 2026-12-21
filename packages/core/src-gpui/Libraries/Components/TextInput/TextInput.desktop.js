/**
 * GPUI's TextInput host uses the shared Fabric `TextInput` component. RN 0.87's
 * upstream wrapper only initializes native controls for iOS and Android, so
 * this desktop wrapper adapts the same event/value contract to GPUI.
 */
import * as React from 'react';
import { StyleSheet } from 'react-native';
import * as NativeComponentRegistry from '../../NativeComponent/NativeComponentRegistry';
import codegenNativeCommands from '../../Utilities/codegenNativeCommands';
import RCTTextInputViewConfig from './RCTTextInputViewConfig';
import TextInputState from './TextInputState';

const NativeTextInput = NativeComponentRegistry.get('TextInput', () => ({
  ...RCTTextInputViewConfig,
  uiViewClassName: 'TextInput',
}));
const Commands = codegenNativeCommands({
  supportedCommands: ['focus', 'blur', 'clear', 'setTextAndSelection'],
});

/** The `selection` prop or argument with its optional `end` filled in. */
function toRange(selection) {
  return selection == null
    ? null
    : { start: selection.start, end: selection.end ?? selection.start };
}

const TextInput = React.forwardRef(function GPUITextInput(props, ref) {
  const {
    value,
    defaultValue,
    onChange,
    onChangeText,
    onSelectionChange,
    onFocus,
    onBlur,
    selection,
    multiline = false,
    numberOfLines,
    editable = true,
    readOnly,
    autoFocus = false,
    style,
    ...nativeProps
  } = props;
  const flatStyle = StyleSheet.flatten(style) || {};
  const metric = value => (typeof value === 'number' ? value : 0);
  const fontSize =
    typeof flatStyle.fontSize === 'number' ? flatStyle.fontSize : 14;
  const lineHeight =
    typeof flatStyle.lineHeight === 'number'
      ? flatStyle.lineHeight
      : Math.max(fontSize * 1.2, fontSize * 1.4);
  const verticalPadding =
    metric(flatStyle.paddingVertical ?? flatStyle.padding) * 2 ||
    metric(flatStyle.paddingTop) + metric(flatStyle.paddingBottom);
  const verticalBorder =
    metric(flatStyle.borderTopWidth ?? flatStyle.borderWidth) +
    metric(flatStyle.borderBottomWidth ?? flatStyle.borderWidth);
  const minimumLineHeight = Math.ceil(
    lineHeight + verticalPadding + verticalBorder,
  );
  const lines = multiline && numberOfLines > 0 ? numberOfLines : 0;
  const inputStyle =
    flatStyle.height != null
      ? style
      : lines > 0
        ? [
            {
              height: Math.ceil(
                lines * lineHeight + verticalPadding + verticalBorder,
              ),
            },
            style,
          ]
        : multiline
          ? [{ minHeight: minimumLineHeight }, style]
          : style;
  const [uncontrolledValue, setUncontrolledValue] = React.useState(
    defaultValue == null ? '' : String(defaultValue),
  );
  const text = value == null ? uncontrolledValue : String(value);
  const nativeRef = React.useRef(null);
  const focusedRef = React.useRef(false);
  // The newest native edit JavaScript has seen. Native drops a write sent
  // with an older one, so it cannot undo what was typed since.
  const [mostRecentEventCount, setMostRecentEventCount] = React.useState(0);
  const eventCountRef = React.useRef(0);
  // What native last reported or was sent, to tell when a prop asks for
  // something else.
  const nativeTextRef = React.useRef(text);
  const nativeSelectionRef = React.useRef(toRange(selection));
  // Native reads the `selection` prop when it creates the input. Later values
  // are written once, by command, so they do not pin the caret.
  const [initialSelection] = React.useState(() => toRange(selection));

  const setTextAndSelection = React.useCallback((nextText, nextSelection) => {
    if (nativeRef.current == null) return;
    if (nextText != null) {
      nativeTextRef.current = nextText;
      // The `text` prop is what layout measures.
      setUncontrolledValue(nextText);
    }
    if (nextSelection != null) nativeSelectionRef.current = nextSelection;
    Commands.setTextAndSelection(
      nativeRef.current,
      eventCountRef.current,
      nextText,
      nextSelection?.start ?? -1,
      nextSelection?.end ?? -1,
    );
  }, []);

  const controlledText = value == null ? null : text;
  React.useLayoutEffect(() => {
    if (controlledText != null && controlledText !== nativeTextRef.current) {
      setTextAndSelection(controlledText, null);
    }
  }, [controlledText, mostRecentEventCount, setTextAndSelection]);

  const selectionStart = selection?.start;
  const selectionEnd = selection?.end ?? selectionStart;
  React.useLayoutEffect(() => {
    if (selectionStart == null) return;
    const current = nativeSelectionRef.current;
    if (current?.start !== selectionStart || current?.end !== selectionEnd) {
      setTextAndSelection(null, { start: selectionStart, end: selectionEnd });
    }
  }, [selectionStart, selectionEnd, setTextAndSelection]);

  React.useEffect(() => {
    if (autoFocus && nativeRef.current) Commands.focus(nativeRef.current);
  }, [autoFocus]);

  const handleChange = React.useCallback(
    event => {
      const { text: nextText, eventCount } = event.nativeEvent;
      // Recorded before the callbacks, so that a write made inside one is not
      // taken for stale.
      eventCountRef.current = eventCount;
      nativeTextRef.current = nextText;
      setMostRecentEventCount(eventCount);
      if (value == null) setUncontrolledValue(nextText);
      onChangeText?.(nextText);
      onChange?.(event);
    },
    [onChange, onChangeText, value],
  );
  const handleSelectionChange = React.useCallback(
    event => {
      nativeSelectionRef.current = event.nativeEvent.selection;
      onSelectionChange?.(event);
    },
    [onSelectionChange],
  );
  const handleFocus = React.useCallback(
    event => {
      focusedRef.current = true;
      TextInputState.focusInput(nativeRef.current);
      onFocus?.(event);
    },
    [onFocus],
  );
  const handleBlur = React.useCallback(
    event => {
      focusedRef.current = false;
      TextInputState.blurInput(nativeRef.current);
      onBlur?.(event);
    },
    [onBlur],
  );
  React.useImperativeHandle(ref, () => {
    const instance = nativeRef.current;
    if (instance == null) return null;
    const setHostNativeProps = instance.setNativeProps;
    // Preserve the native host instance (and its measure/setNativeProps
    // methods) while matching RN TextInput's imperative ref API.
    Object.assign(instance, {
      focus() {
        Commands.focus(instance);
      },
      blur() {
        Commands.blur(instance);
      },
      clear() {
        Commands.clear(instance);
      },
      isFocused() {
        return focusedRef.current;
      },
      getNativeRef() {
        return instance;
      },
      setSelection(start, end) {
        setTextAndSelection(null, { start, end });
      },
      // Fabric keeps what `setNativeProps` sets and merges it into every later
      // render, so `text` and `selection` go by command instead.
      setNativeProps({ text: nextText, selection: nextSelection, ...rest }) {
        if (nextText != null || nextSelection != null) {
          setTextAndSelection(nextText ?? null, toRange(nextSelection));
        }
        if (Object.keys(rest).length > 0) {
          setHostNativeProps.call(instance, rest);
        }
      },
    });
    return instance;
  }, [setTextAndSelection]);

  return (
    <NativeTextInput
      {...nativeProps}
      ref={nativeRef}
      text={text}
      mostRecentEventCount={mostRecentEventCount}
      selection={initialSelection}
      multiline={multiline}
      editable={readOnly !== undefined ? !readOnly : editable}
      style={inputStyle}
      onChange={handleChange}
      onSelectionChange={handleSelectionChange}
      onFocus={handleFocus}
      onBlur={handleBlur}
    />
  );
});

TextInput.displayName = 'TextInput';
export default TextInput;
