#pragma once

#include <jsi/jsi.h>
#include <v8.h>

#include "V8CodeCache.h"

#include <cstddef>
#include <cstdint>
#include <filesystem>
#include <functional>

namespace rngpui::v8engine {

struct ActiveHeapSample {
  size_t totalHeapSize = 0;
  size_t usedHeapSize = 0;
  size_t totalPhysicalSize = 0;
};

struct ActivePressureConfig {
  int64_t checkIntervalMs = 30000;
  int64_t cooldownMs = 60000;
  size_t minCommittedBytes = 128ULL * 1024 * 1024;
  size_t physicalPressureBytes = 160ULL * 1024 * 1024;
};

class ActivePressurePolicy {
 public:
  explicit ActivePressurePolicy(ActivePressureConfig config = {});

  bool shouldNotify(const ActiveHeapSample& sample, int64_t nowMs);
  void recordNotification(int64_t nowMs);
  const ActivePressureConfig& config() const {
    return config_;
  }

 private:
  ActivePressureConfig config_;
  int64_t lastNotificationMs_ = -1;
};

// Runs `fn` inside `v8::Locker`, `v8::Isolate::Scope`, `v8::HandleScope`, and
// `v8::Context::Scope` for the given V8 JSI runtime.
void withV8Scope(
    facebook::jsi::Runtime& runtime,
    const std::function<void(v8::Isolate*, v8::Local<v8::Context>)>& fn);

// Converts a `jsi::Value` owned by `runtime` into a `v8::Local<v8::Value>`.
// Must be called from inside `withV8Scope`.
v8::Local<v8::Value> toV8Local(
    facebook::jsi::Runtime& runtime,
    const facebook::jsi::Value& value);

// Registers a teardown hook invoked on `~V8Runtime()` inside `withV8Scope`
// before persistent handles and the isolate are disposed.
void setBeforeDisposeHook(
    facebook::jsi::Runtime& runtime,
    std::function<void(v8::Isolate*, v8::Local<v8::Context>)> hook);

// Registers a callback invoked (from arbitrary threads) whenever V8 posts a
// foreground task for this runtime's isolate.
void setForegroundTaskHook(
    facebook::jsi::Runtime& runtime,
    std::function<void()> hook);

// Returns true when the calling thread currently holds the V8 isolate lock.
bool isV8LockedByCurrentThread(facebook::jsi::Runtime& runtime);

// Requests V8 to invoke `callback` on the JS thread at the next interrupt
// check, without acquiring `v8::Locker`. Safe to call from any thread while JS
// is running; no-op once runtime teardown begins.
void requestV8Interrupt(
    facebook::jsi::Runtime& runtime,
    std::function<void(v8::Isolate*, v8::Local<v8::Context>)> callback);

// Hints V8 to compact and reclaim slack heap pages. Must be called safely on
// the JS thread (acquires the V8 isolate lock internally).
void notifyMemoryPressure(facebook::jsi::Runtime& runtime, bool critical);

// Starts an idle watchdog that dispatches a moderate memory-pressure
// notification via `dispatch` after `idleDelayMs` milliseconds of JS quiet
// following activity, and periodically checks heap bloat during active
// sessions according to `activePressure`.
void enableIdleCompaction(
    facebook::jsi::Runtime& runtime,
    std::function<void(std::function<void()>)> dispatch,
    int64_t idleDelayMs,
    ActivePressureConfig activePressure = {});

// Keeps V8's code cache for the app bundle in `directory`, one file for each
// bundle and V8 build. `dispatch` runs a task on the JS thread. Call it before
// the bundle is evaluated.
void enableCodeCache(
    facebook::jsi::Runtime& runtime,
    std::filesystem::path directory,
    std::function<void(std::function<void()>)> dispatch,
    CodeCacheTiming timing = {});

} // namespace rngpui::v8engine
