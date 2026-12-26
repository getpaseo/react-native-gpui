import React, {
  forwardRef,
  memo,
  useCallback,
  useInsertionEffect,
  useRef,
  useState,
} from 'react';
import NativePressable from './Pressable';

// Keep RN's press, focus and accessibility handling. Desktop also exposes hover
// state to style/children render props, as RN Web does.
//
// Hover is tracked here, from the pointer events. React Native spreads
// Pressability's handlers over the props, so the onPointerEnter/onPointerLeave
// passed below survive only while Pressability returns no key for them: pass it
// no onHoverIn/onHoverOut, and keep Pressability.desktop.js dropping the keys it
// leaves undefined.
const Pressable = forwardRef(function DesktopPressable(
  {
    style,
    children,
    disabled,
    delayHoverIn,
    delayHoverOut,
    onHoverIn,
    onHoverOut,
    onPointerEnter,
    onPointerLeave,
    ...props
  },
  ref,
) {
  const [pointerInside, setPointerInside] = useState(false);
  const hovered = pointerInside && !disabled;
  // Follows the pointer at once; pointerInside waits for the hover delays.
  const entered = useRef(false);
  // Read when a delay ends, so the latest render's callbacks are called.
  const hoverCallbacks = useRef(null);
  useInsertionEffect(() => {
    hoverCallbacks.current = { onHoverIn, onHoverOut };
  });
  const afterHoverDelay = useHoverDelay();
  const handlePointerEnter = useCallback(
    event => {
      try {
        onPointerEnter?.(event);
      } finally {
        entered.current = true;
        const mouseEvent = toMouseEvent(event);
        afterHoverDelay(delayHoverIn, () => {
          setPointerInside(true);
          hoverCallbacks.current.onHoverIn?.(mouseEvent);
        });
      }
    },
    [onPointerEnter, delayHoverIn, afterHoverDelay],
  );
  const handlePointerLeave = useCallback(
    event => {
      try {
        onPointerLeave?.(event);
      } finally {
        if (entered.current) {
          entered.current = false;
          const mouseEvent = toMouseEvent(event);
          afterHoverDelay(delayHoverOut, () => {
            setPointerInside(false);
            hoverCallbacks.current.onHoverOut?.(mouseEvent);
          });
        }
      }
    },
    [onPointerLeave, delayHoverOut, afterHoverDelay],
  );
  const renderStyle = useCallback(
    state => style({ ...state, hovered }),
    [style, hovered],
  );
  const renderChildren = useCallback(
    state => children({ ...state, hovered }),
    [children, hovered],
  );
  return (
    <NativePressable
      {...props}
      ref={ref}
      disabled={disabled}
      onPointerEnter={handlePointerEnter}
      onPointerLeave={handlePointerLeave}
      style={typeof style === 'function' ? renderStyle : style}
    >
      {typeof children === 'function' ? renderChildren : children}
    </NativePressable>
  );
});

// One hover change can be pending: entering cancels a delayed hover out, and
// leaving cancels a delayed hover in.
function useHoverDelay() {
  const timer = useRef(null);
  // As usePressability does, clear during the unmounting commit: a passive
  // effect would leave time for a due timer to run.
  useInsertionEffect(() => () => clearTimeout(timer.current), []);
  return useCallback((delay, change) => {
    clearTimeout(timer.current);
    if (delay > 0) {
      timer.current = setTimeout(change, delay);
    } else {
      change();
    }
  }, []);
}

// onHoverIn/onHoverOut take a mouse event, shaped as Pressability shapes it.
function toMouseEvent(event) {
  const { clientX, clientY } = event.nativeEvent;
  return {
    ...event,
    nativeEvent: {
      clientX,
      clientY,
      pageX: clientX,
      pageY: clientY,
      timestamp: event.timeStamp,
    },
  };
}

export default memo(Pressable);
