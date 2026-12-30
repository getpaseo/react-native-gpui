import React, { useLayoutEffect, useRef, useState } from 'react';
import {
  Modal,
  Pressable,
  StyleSheet,
  Text,
  TextInput,
  View,
} from 'react-native';
import {
  useDesktopWindow,
  type DesktopFocusEventData,
  type DesktopPressableState,
  type SavedFocus,
  type Subscription,
} from '@react-native-gpui/core/desktop';

function focusVisibleOf(event: { nativeEvent: unknown }): boolean | undefined {
  return (event.nativeEvent as DesktopFocusEventData).focusVisible;
}

export default function FocusPrimitivesFixture() {
  const desktopWindow = useDesktopWindow();
  const negViewRef = useRef<React.ComponentRef<typeof View>>(null);
  const negInputRef = useRef<React.ComponentRef<typeof TextInput>>(null);
  const savedFocusRef = useRef<SavedFocus | null>(null);
  const keySuppressionRef = useRef<Subscription | null>(null);

  const [negTabIndex, setNegTabIndex] = useState<-1 | 0>(-1);
  const [focusLog, setFocusLog] = useState('none');
  const [inputText, setInputText] = useState('');
  const [inputBlurCount, setInputBlurCount] = useState(0);
  const [modalOpen, setModalOpen] = useState(false);
  const [restoreInLayoutEffect, setRestoreInLayoutEffect] = useState(false);
  const [modalRequestCloseCount, setModalRequestCloseCount] = useState(0);
  const [saveRestoreStatus, setSaveRestoreStatus] = useState('idle');
  const [menuPressCount, setMenuPressCount] = useState(0);
  const [menuKeyCount, setMenuKeyCount] = useState(0);
  const [actionPressCount, setActionPressCount] = useState(0);
  const [actionKeyCount, setActionKeyCount] = useState(0);

  useLayoutEffect(() => {
    if (!modalOpen || !restoreInLayoutEffect) {
      return;
    }
    return () => {
      const saved = savedFocusRef.current;
      savedFocusRef.current = null;
      if (saved) {
        saved.restore().then(ok => {
          setSaveRestoreStatus(`layout-restored:${String(ok)}`);
        });
      }
    };
  }, [modalOpen, restoreInLayoutEffect]);

  return (
    <View
      testID="focus-primitives-root"
      pointerEvents="box-none"
      style={styles.root}
    >
      {/* Section 1: tabIndex (-1 vs 0) + dynamic update + TextInput */}
      <View style={styles.row}>
        <View
          testID="tab-zero"
          tabIndex={0}
          style={styles.box}
          onFocus={e => setFocusLog(`tab-zero:${String(focusVisibleOf(e))}`)}
        >
          <Text style={styles.label}>tab0</Text>
        </View>
        <View
          ref={negViewRef}
          testID="tab-neg"
          tabIndex={negTabIndex}
          style={styles.box}
          onFocus={e => setFocusLog(`tab-neg:${String(focusVisibleOf(e))}`)}
        >
          <Text style={styles.label}>tab={negTabIndex}</Text>
        </View>
        <TextInput
          ref={negInputRef}
          testID="input-neg"
          tabIndex={-1}
          value={inputText}
          onChangeText={setInputText}
          onKeyDown={e => {
            if (e.nativeEvent.key === 'F2') {
              setModalOpen(true);
            }
          }}
          onFocus={e => setFocusLog(`input-neg:${String(focusVisibleOf(e))}`)}
          onBlur={() => setInputBlurCount(c => c + 1)}
          style={styles.input}
        />
        <View
          testID="tab-after"
          tabIndex={0}
          style={styles.box}
          onFocus={e => setFocusLog(`tab-after:${String(focusVisibleOf(e))}`)}
        >
          <Text style={styles.label}>after</Text>
        </View>
      </View>

      {/* Section 2: Pressable focused + hovered render props & nested child isolation */}
      <View style={styles.row}>
        <Pressable
          testID="pressable-main"
          tabIndex={0}
          onFocus={e => setFocusLog(`pressable:${String(focusVisibleOf(e))}`)}
          style={styles.pressable}
        >
          {({ focused, hovered }: DesktopPressableState) => (
            <Text testID="pressable-main-state" style={styles.label}>
              {`focused=${String(focused)} hovered=${String(hovered)}`}
            </Text>
          )}
        </Pressable>

        <Pressable
          testID="pressable-parent"
          tabIndex={0}
          style={styles.parentPressable}
        >
          {({ focused }: DesktopPressableState) => (
            <View style={styles.row}>
              <Text testID="pressable-parent-state" style={styles.label}>
                {`parent=${String(focused)}`}
              </Text>
              <Pressable
                testID="pressable-child"
                tabIndex={0}
                style={styles.childPressable}
              >
                {({ focused: childFocused }: DesktopPressableState) => (
                  <Text testID="pressable-child-state" style={styles.label}>
                    {`child=${String(childFocused)}`}
                  </Text>
                )}
              </Pressable>
            </View>
          )}
        </Pressable>
      </View>

      {/* Section 3: Narrowed role click synthesis & suppressKeyActivation */}
      <View style={styles.row}>
        <Pressable
          testID="menuitem-btn"
          role="menuitem"
          tabIndex={0}
          onPress={() => setMenuPressCount(c => c + 1)}
          onKeyDown={() => setMenuKeyCount(c => c + 1)}
          style={styles.box}
        >
          <Text testID="menuitem-counts" style={styles.label}>
            {`p=${menuPressCount} k=${menuKeyCount}`}
          </Text>
        </Pressable>

        <Pressable
          testID="action-btn"
          role="button"
          tabIndex={0}
          onPress={() => setActionPressCount(c => c + 1)}
          onKeyDown={() => setActionKeyCount(c => c + 1)}
          style={styles.box}
        >
          <Text testID="action-counts" style={styles.label}>
            {`p=${actionPressCount} k=${actionKeyCount}`}
          </Text>
        </Pressable>
      </View>

      {/* Control buttons (focusable={false}, accessible={false}, role="none" with pointerEvents="none" labels so clicking them never steals focus) */}
      <View style={styles.row} importantForAccessibility="no-hide-descendants">
        <Pressable
          testID="btn-focus-neg-view"
          focusable={false}
          accessible={false}
          role="none"
          style={styles.ctrl}
          onPress={() =>
            (negViewRef.current as unknown as { focus?: () => void })?.focus?.()
          }
        >
          <Text pointerEvents="none" style={styles.label}>
            focus neg view
          </Text>
        </Pressable>
        <Pressable
          testID="btn-focus-neg-input"
          focusable={false}
          accessible={false}
          role="none"
          style={styles.ctrl}
          onPress={() => negInputRef.current?.focus()}
        >
          <Text pointerEvents="none" style={styles.label}>
            focus neg input
          </Text>
        </Pressable>
        <Pressable
          testID="btn-promote-neg"
          focusable={false}
          accessible={false}
          role="none"
          style={styles.ctrl}
          onPress={() => setNegTabIndex(0)}
        >
          <Text pointerEvents="none" style={styles.label}>
            promote neg
          </Text>
        </Pressable>
        <Pressable
          testID="btn-open-modal"
          focusable={false}
          accessible={false}
          role="none"
          style={styles.ctrl}
          onPress={() => setModalOpen(true)}
        >
          <Text pointerEvents="none" style={styles.label}>
            open modal
          </Text>
        </Pressable>
        <Pressable
          testID="btn-open-modal-js-owned"
          focusable={false}
          accessible={false}
          role="none"
          style={styles.ctrl}
          onPress={() => {
            setRestoreInLayoutEffect(false);
            savedFocusRef.current = desktopWindow.saveFocus({
              takeModalRestore: true,
            });
            setSaveRestoreStatus(
              `saved:${String(savedFocusRef.current.hasTarget)}`,
            );
            setModalOpen(true);
          }}
        >
          <Text pointerEvents="none" style={styles.label}>
            open js modal
          </Text>
        </Pressable>
        <Pressable
          testID="btn-open-modal-layout-restore"
          focusable={false}
          accessible={false}
          role="none"
          style={styles.ctrl}
          onPress={() => {
            setRestoreInLayoutEffect(true);
            savedFocusRef.current = desktopWindow.saveFocus({
              takeModalRestore: true,
            });
            setSaveRestoreStatus(
              `layout-saved:${String(savedFocusRef.current.hasTarget)}`,
            );
            setModalOpen(true);
          }}
        >
          <Text pointerEvents="none" style={styles.label}>
            open layout modal
          </Text>
        </Pressable>
        <Pressable
          testID="btn-restore-saved"
          focusable={false}
          accessible={false}
          role="none"
          style={styles.ctrl}
          onPress={async () => {
            const ok = (await savedFocusRef.current?.restore()) ?? false;
            setSaveRestoreStatus(`restored:${String(ok)}`);
          }}
        >
          <Text pointerEvents="none" style={styles.label}>
            restore
          </Text>
        </Pressable>
        <Pressable
          testID="btn-discard-saved"
          focusable={false}
          accessible={false}
          role="none"
          style={styles.ctrl}
          onPress={() => {
            savedFocusRef.current?.discard();
            setSaveRestoreStatus('discarded');
          }}
        >
          <Text pointerEvents="none" style={styles.label}>
            discard
          </Text>
        </Pressable>
        <Pressable
          testID="btn-suppress-enter"
          focusable={false}
          accessible={false}
          role="none"
          style={styles.ctrl}
          onPress={() => {
            keySuppressionRef.current?.remove();
            keySuppressionRef.current = desktopWindow.suppressKeyActivation({
              enter: true,
            });
          }}
        >
          <Text pointerEvents="none" style={styles.label}>
            suppress enter
          </Text>
        </Pressable>
        <Pressable
          testID="btn-release-suppress"
          focusable={false}
          accessible={false}
          role="none"
          style={styles.ctrl}
          onPress={() => {
            keySuppressionRef.current?.remove();
            keySuppressionRef.current = null;
          }}
        >
          <Text pointerEvents="none" style={styles.label}>
            release suppress
          </Text>
        </Pressable>
      </View>

      {/* Readouts */}
      <View style={styles.row}>
        <Text testID="focus-log" style={styles.label}>
          {focusLog}
        </Text>
        <Text testID="input-status" style={styles.label}>
          {`text=${inputText} blurs=${inputBlurCount}`}
        </Text>
        <Text testID="modal-status" style={styles.label}>
          {`open=${String(modalOpen)} closes=${modalRequestCloseCount}`}
        </Text>
        <Text testID="save-restore-status" style={styles.label}>
          {saveRestoreStatus}
        </Text>
      </View>

      {/* Empty visible Modal (no focusable children) */}
      <Modal
        visible={modalOpen}
        transparent
        onRequestClose={() => {
          setModalRequestCloseCount(c => c + 1);
          setModalOpen(false);
        }}
      >
        <View testID="empty-modal-body" style={styles.modalBody}>
          <Text style={styles.label}>Modal with no focusable children</Text>
        </View>
      </Modal>
    </View>
  );
}

const styles = StyleSheet.create({
  root: {
    flex: 1,
    padding: 20,
    gap: 12,
    backgroundColor: '#111827',
  },
  row: {
    flexDirection: 'row',
    flexWrap: 'wrap',
    gap: 10,
    alignItems: 'center',
  },
  box: {
    width: 90,
    height: 36,
    backgroundColor: '#1f2937',
    alignItems: 'center',
    justifyContent: 'center',
    borderRadius: 6,
  },
  input: {
    width: 120,
    height: 36,
    backgroundColor: '#1f2937',
    color: '#ffffff',
    paddingHorizontal: 8,
    borderRadius: 6,
  },
  pressable: {
    width: 220,
    height: 36,
    backgroundColor: '#1f2937',
    alignItems: 'center',
    justifyContent: 'center',
    borderRadius: 6,
  },
  parentPressable: {
    padding: 6,
    backgroundColor: '#1f2937',
    borderRadius: 6,
  },
  childPressable: {
    width: 110,
    height: 30,
    backgroundColor: '#374151',
    alignItems: 'center',
    justifyContent: 'center',
    borderRadius: 4,
  },
  ctrl: {
    paddingHorizontal: 8,
    height: 30,
    backgroundColor: '#334155',
    alignItems: 'center',
    justifyContent: 'center',
    borderRadius: 4,
  },
  label: {
    color: '#f9fafb',
    fontSize: 12,
  },
  modalBody: {
    marginTop: 320,
    marginLeft: 20,
    width: 260,
    height: 80,
    backgroundColor: '#0f172a',
    alignItems: 'center',
    justifyContent: 'center',
    borderRadius: 8,
  },
});
