import React, {
  forwardRef,
  memo,
  useCallback,
  useEffect,
  useRef,
  useState,
} from 'react';
import NativePressable from './Pressable';

// Keep RN's press, focus and accessibility handling. Desktop also exposes hover
// state to style/children render props, as RN Web does.
//
// Hover is tracked here rather than by passing onHoverIn/onHoverOut down:
// Pressability would answer those with its own onPointerEnter/onPointerLeave,
// replacing the component's handlers.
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
  const entered = useRef(false);
  const afterHoverDelay = useHoverDelay();
  const handlePointerEnter = useCallback(
    event => {
      onPointerEnter?.(event);
      entered.current = true;
      const mouseEvent = toMouseEvent(event);
      afterHoverDelay(delayHoverIn, () => {
        setPointerInside(true);
        onHoverIn?.(mouseEvent);
      });
    },
    [onPointerEnter, onHoverIn, delayHoverIn, afterHoverDelay],
  );
  const handlePointerLeave = useCallback(
    event => {
      onPointerLeave?.(event);
      if (!entered.current) {
        return;
      }
      entered.current = false;
      const mouseEvent = toMouseEvent(event);
      afterHoverDelay(delayHoverOut, () => {
        setPointerInside(false);
        onHoverOut?.(mouseEvent);
      });
    },
    [onPointerLeave, onHoverOut, delayHoverOut, afterHoverDelay],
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
  useEffect(() => () => clearTimeout(timer.current), []);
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
