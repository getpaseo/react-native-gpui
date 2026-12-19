import React, { useRef, useState } from 'react';
import { ScrollView, Text, View } from 'react-native';

const ROW_HEIGHT = 30;
const ANCHOR_ROW = 5;

/**
 * Measures a row from inside `onScroll`, the way a hover card follows its
 * anchor. The readout holds the row's `measureInWindow` y at rest, the scroll
 * offset that `onScroll` reported, and the y measured at that moment.
 */
export default function MeasureWhileScrollingFixture() {
  const anchor = useRef<React.ComponentRef<typeof View>>(null);
  const restY = useRef(0);
  const [readout, setReadout] = useState('');
  return (
    <View style={{ padding: 8 }}>
      <Text testID="measure-readout">{readout}</Text>
      <ScrollView
        testID="measure-scroll"
        style={{ height: 300, width: 300 }}
        scrollEventThrottle={1}
        onScroll={event => {
          const offsetY = event.nativeEvent.contentOffset.y;
          anchor.current?.measureInWindow((_x, y) =>
            setReadout(`${restY.current}|${offsetY}|${y}`),
          );
        }}
      >
        {Array.from({ length: 40 }, (_, index) => (
          <View
            key={index}
            ref={index === ANCHOR_ROW ? anchor : undefined}
            onLayout={
              index === ANCHOR_ROW
                ? () =>
                    anchor.current?.measureInWindow((_x, y) => {
                      restY.current = y;
                    })
                : undefined
            }
            style={{ height: ROW_HEIGHT }}
          >
            <Text>{`row ${index}`}</Text>
          </View>
        ))}
      </ScrollView>
    </View>
  );
}
