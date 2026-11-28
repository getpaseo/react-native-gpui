// Keep the GPUI entry aligned with React Native's public JavaScript surface.
//
// The desktop-shell wrapper component is installed here: the host
// passes each window's surface `windowId` as `initialProps`, and the wrapper
// turns it into the `DesktopWindowContext` that `DesktopWindow.current()` reads.
// Doing it on the platform entry guarantees it happens before the app's own
// `AppRegistry.registerComponent` runs.
const {
  installDesktopWindowContext,
} = require('./src-gpui/src/private/desktop/windowContext');

installDesktopWindowContext();

const ReactNative = require('react-native');

// React Native 0.87 removed InteractionManager (production exports nothing;
// development installs a throwing getter). Libraries written for 0.86 still
// call it, so the desktop entry restores 0.86's stub.
Object.defineProperty(ReactNative, 'InteractionManager', {
  configurable: true,
  enumerable: true,
  get() {
    return require('./src-gpui/Libraries/Interaction/InteractionManager')
      .default;
  },
});

module.exports = ReactNative;
