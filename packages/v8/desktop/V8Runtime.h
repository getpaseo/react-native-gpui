#pragma once

#include <jsi/jsi.h>

#include <cstddef>
#include <memory>

namespace rngpui::v8engine {

struct V8RuntimeOptions {
  // When nonzero, caps V8's old-generation heap instead of using the desktop
  // default (384 MiB) or RN_GPUI_V8_FLAGS heap size overrides.
  size_t maxOldGenerationBytes = 0;
  // When nonzero, caps V8's young-generation heap.
  size_t maxYoungGenerationBytes = 0;
  // When true, microtasks wait for explicit `drainMicrotasks()` calls. When
  // false, V8 drains microtasks automatically when script call depth returns
  // to zero.
  bool explicitMicrotasks = true;
  // When false, `evaluateJavaScript` never reads or writes any V8 code cache
  // (including `RN_GPUI_V8_CODE_CACHE`).
  bool allowCodeCache = true;
  // Reported by `jsi::Runtime::isInspectable()`.
  bool inspectable = true;
  // When false, releasing a JSI handle from a thread other than the creator
  // thread is expected and does not log a warning.
  bool warnOffThreadRelease = true;
};

// Creates a JSI runtime backed by a fresh V8 isolate and context. Call it on
// the thread that will run JavaScript so V8 takes its initial stack limit from
// it; subsequent accesses enter `v8::Locker` and dispose the isolate cleanly on
// teardown regardless of thread.
std::unique_ptr<facebook::jsi::Runtime> makeV8Runtime(
    const V8RuntimeOptions& options = {});

// Creates a lightweight V8 runtime configured for secondary worklet execution
// (shared process-wide V8 platform, compact old/young generation heap caps, no
// inspector, no code cache, and no idle-compaction watchdog thread).
std::unique_ptr<facebook::jsi::Runtime> makeV8WorkletRuntime(
    bool enableMicrotaskQueue = true);

// The V8 version string, for `Platform.constants.jsEngine.version`.
const char* v8Version();

} // namespace rngpui::v8engine
