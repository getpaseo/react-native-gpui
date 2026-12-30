# Changelog

All notable changes to `@react-native-gpui/v8` are listed here. Each version's section becomes the notes of its GitHub release.

## Unreleased

- Always compile `v8_inspector` and `v8::CpuProfiler` support via a shared lazy `V8InspectorHost`, wiring `GpuiJsEngine::cdpInspector` and `GpuiJsEngine::cpuProfiler` (standard `.cpuprofile` JSON export) with zero overhead when off, `v8::Isolate::RequestInterrupt` break-in for frozen JS loops, and clean reload teardown.
- Fixed a quit-time `SIGABRT`/`SIGSEGV` crash caused by static destructors tearing down the process-wide V8 platform wrapper and foreground task hook registry while JS or V8 worker threads are still running during `exit()`.
- V8's code cache is now on by default, in the directory the host provides (`DesktopAppConfig::code_cache_dir`), instead of only with `RN_GPUI_V8_CODE_CACHE`. Files are named by the bundle's contents and by the V8 version, flags and CPU features, so an app update, a V8 upgrade or a flag change never reads an old one. A missing, damaged or rejected file means a normal compile and a new file. The new file is made once startup is over and JavaScript is quiet, or eight seconds after the bundle has run if JavaScript stays busy, and not at all once V8 has discarded startup bytecode. It is written off the JS thread, put in place in one step, and replaces the caches of earlier bundles. `RN_GPUI_V8_CODE_CACHE=<file>` still names an exact file and still writes it as soon as the bundle has run; files written by earlier versions are replaced on first use.
- Added periodic active-session heap pressure checks (every 30 s while JS remains active, dispatched non-blockingly onto the JS thread) so continuous streaming no longer starves V8 compaction: when committed heap exceeds 128 MiB with >1.5x unused bloat or physical heap exceeds 160 MiB, V8 receives `MemoryPressureNotification(kModerate)` at most once per 60 s cooldown. Lowered the desktop default old-generation heap cap from 512 MiB to 384 MiB (still respecting explicit `--max-old-space-size` / `--max-heap-size` overrides in `RN_GPUI_V8_FLAGS`).
- Bound V8 isolate old-generation heap size to 512 MiB by default on desktop (preserving explicit `--max-old-space-size` / `--max-heap-size` overrides in `RN_GPUI_V8_FLAGS`), warn when a large script falls off the zero-copy ASCII `NewExternalOneByte` path, pump V8 background-posted foreground tasks on the JS thread in release builds, and wire `MemoryPressureNotification` on 15-second idle quiet periods, app backgrounding, surface stop, and OS memory pressure.
- Add full V8 Inspector (CDP) integration via `V8RuntimeTargetDelegate` for debug and `REACT_NATIVE_DEBUG_OPTIMIZED` builds (`Runtime`, `Debugger`, `Profiler`, `HeapProfiler`, console forwarding, and `v8::CpuProfiler` sampling profiler trace capture); release builds use React Native's `FallbackRuntimeTargetDelegate` with zero inspector overhead.
- Enter V8 isolate/context locks (`v8::Locker`, `v8::Isolate::Scope`, `v8::Context::Scope`) cleanly per JSI/inspector operation and disable V8's Linux PKU thread-isolated allocator so pre-existing embedder, inspector, and teardown threads can safely inspect and dispose isolates.

## 0.87.0-alpha.0 - 2026-12-06

- First publishable release.
- V8 14.6 (built from Node.js v26.13.1) for macOS arm64 and Linux x64 with bundled full ICU data and automatic prebuilt binary fetching via `scripts/fetch-binaries.mjs`. Engine build 0.1.0.
