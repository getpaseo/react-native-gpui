# Changelog

All notable changes to `@react-native-gpui/v8` are listed here. Each version's section becomes the notes of its GitHub release.

## Unreleased

- Bound V8 isolate old-generation heap size to 512 MiB by default on desktop (preserving explicit `--max-old-space-size` / `--max-heap-size` overrides in `RN_GPUI_V8_FLAGS`), warn when a large script falls off the zero-copy ASCII `NewExternalOneByte` path, pump V8 background-posted foreground tasks on the JS thread in release builds, and wire `MemoryPressureNotification` on 15-second idle quiet periods, app backgrounding, surface stop, and OS memory pressure.
- Add full V8 Inspector (CDP) integration via `V8RuntimeTargetDelegate` for debug and `REACT_NATIVE_DEBUG_OPTIMIZED` builds (`Runtime`, `Debugger`, `Profiler`, `HeapProfiler`, console forwarding, and `v8::CpuProfiler` sampling profiler trace capture); release builds use React Native's `FallbackRuntimeTargetDelegate` with zero inspector overhead.
- Enter V8 isolate/context locks (`v8::Locker`, `v8::Isolate::Scope`, `v8::Context::Scope`) cleanly per JSI/inspector operation and disable V8's Linux PKU thread-isolated allocator so pre-existing embedder, inspector, and teardown threads can safely inspect and dispose isolates.

## 0.87.0-alpha.0 - 2026-12-06

- First publishable release.
- V8 14.6 (built from Node.js v26.13.1) for macOS arm64 and Linux x64 with bundled full ICU data and automatic prebuilt binary fetching via `scripts/fetch-binaries.mjs`. Engine build 0.1.0.
