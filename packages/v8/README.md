# V8 engine for React Native GPUI

The V8 proof of concept supports macOS arm64 and Linux x64. Build it from
the unpacked Node.js v26.13.1 source with clang, Python, and Ninja.

```sh
packages/v8/scripts/build-v8.sh /path/to/node-v26.13.1 6
packages/v8/scripts/test-runtime.sh /path/to/node_modules/react-native .artifacts/v8-runtime
```

On macOS, the library includes the full ICU data from the Node.js source
tarball and uses the install name `@rpath/libv8.dylib`. The smoke test uses
standard ad-hoc signing and exercises the optimizing JIT through JSI.
Linux links against system ICU via pkg-config.

Select the engine with `RN_GPUI_JS_ENGINE=v8` and pass a Metro JavaScript
bundle. The engine executes source directly.
