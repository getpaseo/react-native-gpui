import React, { useEffect, useLayoutEffect, useState } from 'react';
import { Text, View } from 'react-native';
import { FixtureBadge } from '@react-native-gpui/fixture-component-module';

// Mounts a view and then, in a commit of its own, a child inside it. The badge
// makes the first commit's mount batch slow to build.
export default function MountOrderRaceFixture() {
  const [step, setStep] = useState<'idle' | 'mounted' | 'expanded'>('idle');
  // Fabric does not mount a commit until the JavaScript task ends. Holding the
  // task open lets a window resize on the UI thread take the batch instead.
  useLayoutEffect(() => {
    if (step !== 'mounted') return;
    const until = Date.now() + 300;
    while (Date.now() < until);
  }, [step]);
  useEffect(() => {
    if (step !== 'mounted') return;
    const timer = setTimeout(() => setStep('expanded'), 0);
    return () => clearTimeout(timer);
  }, [step]);

  return (
    <View style={{ flex: 1 }}>
      <View
        testID="mount-order-start"
        focusable
        onKeyDown={() => setStep('mounted')}
        style={{ height: 20 }}
      >
        <Text>start</Text>
      </View>
      <Text testID="mount-order-step">{step}</Text>
      {step === 'idle' ? null : (
        <>
          <View collapsable={false}>
            {step === 'expanded' ? (
              <View collapsable={false} style={{ height: 4 }} />
            ) : null}
          </View>
          <FixtureBadge
            label="slow-to-mount"
            style={{ width: 20, height: 20 }}
          />
        </>
      )}
    </View>
  );
}
