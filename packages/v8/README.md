# @react-native-gpui/v8

Pinned V8 engine (V8 14.6 from Node.js v26.13.1) for `react-native-gpui`, supporting macOS arm64 and Linux x64 with bundled full ICU data.

## Prebuilt binaries

CMake automatically fetches the pinned prebuilt archive (`lib/<platform>/libv8.*` and `include/`) during configure, or you can fetch and verify it manually:

```sh
node packages/v8/scripts/fetch-binaries.mjs
node packages/v8/scripts/fetch-binaries.mjs --verify
```

## Building from source

To build `libv8` locally from the unpacked Node.js v26.13.1 source with clang, Python, and Ninja:

```sh
packages/v8/scripts/build-v8.sh /path/to/node-v26.13.1 6
packages/v8/scripts/test-runtime.sh /path/to/node_modules/react-native .artifacts/v8-runtime
```

On macOS, `libv8.dylib` uses the install name `@rpath/libv8.dylib` and ad-hoc signing. On Linux, `libv8.so` uses `-Wl,-soname,libv8.so` with bundled ICU data and no external ICU shared-library dependencies.

Select the engine with `RN_GPUI_JS_ENGINE=v8` and pass a Metro JavaScript bundle. The engine executes source directly.
