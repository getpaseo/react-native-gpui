import React, { useEffect, useState } from 'react';
import { StyleSheet, Text, View } from 'react-native';

type InteractionTask =
  (() => void) | { name?: string; run?: () => void; gen?: () => Promise<void> };

type InteractionManagerLike = {
  runAfterInteractions(task: InteractionTask): {
    then: Promise<void>['then'];
    cancel(): void;
  };
  createInteractionHandle(): number;
  clearInteractionHandle(handle: number): void;
};

const InteractionManager: InteractionManagerLike | undefined = (
  require('react-native') as { InteractionManager?: InteractionManagerLike }
).InteractionManager;

type Results = {
  present: boolean;
  fnRan: boolean;
  runObjRan: boolean;
  genObjRan: boolean;
  cancelledRan: boolean;
  handleNumber: boolean;
  error: string | null;
};

export default function InteractionManagerFixture() {
  const [results, setResults] = useState<Results>({
    present: Boolean(InteractionManager),
    fnRan: false,
    runObjRan: false,
    genObjRan: false,
    cancelledRan: false,
    handleNumber: false,
    error: null,
  });

  useEffect(() => {
    let fnRan = false;
    let runObjRan = false;
    let genObjRan = false;
    let cancelledRan = false;
    let handleNumber = false;

    try {
      const handle = InteractionManager!.createInteractionHandle();
      handleNumber = typeof handle === 'number';
      InteractionManager!.clearInteractionHandle(handle);

      const cancelled = InteractionManager!.runAfterInteractions(() => {
        cancelledRan = true;
      });
      cancelled.cancel();

      const tasks = [
        InteractionManager!.runAfterInteractions(() => {
          fnRan = true;
        }),
        InteractionManager!.runAfterInteractions({
          name: 'object-run-task',
          run: () => {
            runObjRan = true;
          },
        }),
        InteractionManager!.runAfterInteractions({
          name: 'object-gen-task',
          gen: async () => {
            genObjRan = true;
          },
        }),
      ];

      Promise.all(tasks.map(task => Promise.resolve(task))).then(
        () => {
          setResults({
            present: true,
            fnRan,
            runObjRan,
            genObjRan,
            cancelledRan,
            handleNumber,
            error: null,
          });
        },
        (err: unknown) => {
          setResults(prev => ({
            ...prev,
            error: err instanceof Error ? err.message : String(err),
          }));
        },
      );
    } catch (err) {
      setResults(prev => ({
        ...prev,
        error: err instanceof Error ? err.message : String(err),
      }));
    }
  }, []);

  return (
    <View testID="interaction-manager-fixture" style={styles.root}>
      <Text testID="interaction-manager-results">
        {JSON.stringify(results)}
      </Text>
    </View>
  );
}

const styles = StyleSheet.create({
  root: {
    flex: 1,
    padding: 24,
    backgroundColor: '#ffffff',
  },
});
