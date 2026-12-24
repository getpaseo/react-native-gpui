import React, { useLayoutEffect, useRef, useState } from 'react';
import {
  ScrollView,
  Text,
  View,
  type NativeScrollEvent,
  type NativeSyntheticEvent,
  type ScrollViewInstance,
} from 'react-native';

// Fabric has a committed tree but does not mount it until the JavaScript task
// ends. Holding the task open lets the native scroll offset report, which is
// debounced on the UI thread, arrive in between.
function useStallAfterCommit(rows: number) {
  const armed = useRef(false);
  useLayoutEffect(() => {
    if (!armed.current) return;
    armed.current = false;
    const until = Date.now() + 400;
    while (Date.now() < until);
  }, [rows]);
  return () => {
    armed.current = true;
  };
}

function describe(event: NativeSyntheticEvent<NativeScrollEvent>) {
  const { contentOffset, contentSize } = event.nativeEvent;
  return `${Math.round(contentOffset.y)}/${Math.round(contentSize.height)}`;
}

function Rows({
  count,
  firstRow,
}: {
  count: number;
  firstRow?: React.Ref<React.ComponentRef<typeof View>>;
}) {
  return Array.from({ length: count }, (_, index) => (
    <View
      key={index}
      ref={index === 0 ? firstRow : undefined}
      style={{ height: 20 }}
    >
      <Text>{`row ${index}`}</Text>
    </View>
  ));
}

function Key({ testID, onPress }: { testID: string; onPress: () => void }) {
  return (
    <View testID={testID} focusable onKeyDown={onPress} style={{ height: 20 }}>
      <Text>{testID}</Text>
    </View>
  );
}

function Pinned() {
  const [rows, setRows] = useState(30);
  const stall = useStallAfterCommit(rows);
  const racing = useRef(false);
  return (
    <View>
      <Key
        testID="race-pinned-grow"
        onPress={() => {
          racing.current = true;
          setRows(35);
        }}
      />
      <ScrollView
        pinToEnd
        style={{ height: 200, width: 300 }}
        onScroll={event => {
          // Logged rather than rendered: a later commit would hide a lost one.
          console.log(`race-pinned ${describe(event)}`);
          // The pin to the first growth just moved, so its offset report is
          // pending. Grow again underneath it.
          if (racing.current && event.nativeEvent.contentSize.height === 700) {
            racing.current = false;
            stall();
            setRows(40);
          }
        }}
      >
        <Rows count={rows} />
      </ScrollView>
    </View>
  );
}

function Unpinned() {
  const [rows, setRows] = useState(30);
  const [scrolled, setScrolled] = useState('');
  const [measured, setMeasured] = useState('');
  const stall = useStallAfterCommit(rows);
  const scroll = useRef<ScrollViewInstance>(null);
  const viewport = useRef<React.ComponentRef<typeof View>>(null);
  const firstRow = useRef<React.ComponentRef<typeof View>>(null);
  const offset = useRef(0);
  const scrollThenGrow = (y: number, grownRows: number) => {
    scroll.current?.scrollTo({ y, animated: false });
    setTimeout(() => {
      stall();
      setRows(grownRows);
    }, 0);
  };
  return (
    <View>
      <Key testID="race-free-grow" onPress={() => scrollThenGrow(100, 45)} />
      <Key
        testID="race-free-stay"
        onPress={() => scrollThenGrow(offset.current, 50)}
      />
      <Key
        testID="race-free-rescroll"
        onPress={() =>
          scroll.current?.scrollTo({ y: offset.current, animated: false })
        }
      />
      <Key
        testID="race-free-measure"
        onPress={() =>
          viewport.current?.measureInWindow((_x, top) =>
            firstRow.current?.measureInWindow((_rowX, rowTop) =>
              setMeasured(String(Math.round(top - rowTop))),
            ),
          )
        }
      />
      <Text testID="race-free-offset">{scrolled}</Text>
      <Text testID="race-free-measured">{measured}</Text>
      <View ref={viewport} collapsable={false}>
        <ScrollView
          ref={scroll}
          testID="race-free-scroll"
          style={{ height: 200, width: 300 }}
          onScroll={event => {
            offset.current = event.nativeEvent.contentOffset.y;
            setScrolled(describe(event));
          }}
        >
          <Rows count={rows} firstRow={firstRow} />
        </ScrollView>
      </View>
    </View>
  );
}

export default function ScrollStateRaceFixture() {
  return (
    <View style={{ padding: 16, gap: 8 }}>
      <Pinned />
      <Unpinned />
    </View>
  );
}
