import React, { useEffect, useState } from 'react';
import { Pressable, StyleSheet, Text, View } from 'react-native';

const decoratedExtraDataKey = 'RN$ErrorExtraDataKey';

function errorWithUndefinedEngine(message: string): Error & {
  jsEngine?: string;
  [key: string]: unknown;
} {
  const err = new Error(message) as Error & {
    jsEngine?: string;
    [key: string]: unknown;
  };
  err.jsEngine = undefined;
  return err;
}

interface BoundaryState {
  hasError: boolean;
}

class LoggingErrorBoundary extends React.Component<
  { children: React.ReactNode },
  BoundaryState
> {
  state: BoundaryState = { hasError: false };

  static getDerivedStateFromError(): BoundaryState {
    return { hasError: true };
  }

  componentDidCatch(error: Error): void {
    // Match V8 / non-Hermes errors where jsEngine is undefined on Error instances.
    (error as { jsEngine?: string }).jsEngine = undefined;
    console.error(error);
  }

  render(): React.ReactNode {
    if (this.state.hasError) {
      return (
        <View testID="error-boundary-fallback" style={styles.fallback}>
          <Text testID="error-boundary-fallback-text" style={styles.label}>
            ErrorBoundary fallback
          </Text>
        </View>
      );
    }
    return this.props.children;
  }
}

function ThrowOnRender(): React.ReactNode {
  throw errorWithUndefinedEngine('ConsoleErrorFixture: render crash');
}

function EffectLogger({
  mode,
  onDone,
}: {
  mode: 'none' | 'undefined-engine' | 'decorated';
  onDone: (label: string) => void;
}): React.ReactNode {
  useEffect(() => {
    if (mode === 'undefined-engine') {
      console.error(
        errorWithUndefinedEngine('ConsoleErrorFixture: undefined jsEngine'),
      );
      onDone('undefined-engine-ok');
    } else if (mode === 'decorated') {
      const err = errorWithUndefinedEngine(
        'ConsoleErrorFixture: decorated error',
      );
      err[decoratedExtraDataKey] = {
        jsBuild: 42,
        nested: { ok: true },
        tags: ['a', 1],
      };
      console.error(err);
      onDone('decorated-ok');
    }
  }, [mode, onDone]);
  return null;
}

export default function ConsoleErrorFixture(): React.ReactNode {
  const [effectMode, setEffectMode] = useState<
    'none' | 'undefined-engine' | 'decorated'
  >('none');
  const [status, setStatus] = useState('idle');
  const [shouldThrow, setShouldThrow] = useState(false);

  const reportAsExceptions = String(
    (console as { reportErrorsAsExceptions?: boolean })
      .reportErrorsAsExceptions !== false,
  );

  return (
    <LoggingErrorBoundary>
      <View testID="console-error-root" style={styles.page}>
        <Text testID="console-error-report-flag" style={styles.label}>
          {reportAsExceptions}
        </Text>
        <Text testID="console-error-status" style={styles.label}>
          {status}
        </Text>
        <Pressable
          testID="console-error-effect-btn"
          accessibilityRole="button"
          onPress={() => setEffectMode('undefined-engine')}
          style={styles.button}
        >
          <Text style={styles.buttonText}>Log undefined jsEngine</Text>
        </Pressable>
        <Pressable
          testID="console-error-decorated-btn"
          accessibilityRole="button"
          onPress={() => setEffectMode('decorated')}
          style={styles.button}
        >
          <Text style={styles.buttonText}>Log decorated error</Text>
        </Pressable>
        <Pressable
          testID="console-error-boundary-btn"
          accessibilityRole="button"
          onPress={() => setShouldThrow(true)}
          style={styles.button}
        >
          <Text style={styles.buttonText}>Trigger boundary</Text>
        </Pressable>
        <EffectLogger mode={effectMode} onDone={setStatus} />
        {shouldThrow ? <ThrowOnRender /> : null}
      </View>
    </LoggingErrorBoundary>
  );
}

const styles = StyleSheet.create({
  page: { flex: 1, padding: 24, gap: 12, backgroundColor: '#f5f5f5' },
  fallback: { flex: 1, padding: 24, backgroundColor: '#fef2f2' },
  label: { fontSize: 16, color: '#111' },
  button: {
    alignSelf: 'flex-start',
    paddingVertical: 8,
    paddingHorizontal: 14,
    borderRadius: 6,
    backgroundColor: '#1f2937',
  },
  buttonText: { color: '#fff' },
});
