#pragma once

#include <jsi/jsi.h>
#include <v8-inspector.h>
#include <v8-profiler.h>
#include <v8.h>

#include <atomic>
#include <condition_variable>
#include <cstdint>
#include <deque>
#include <functional>
#include <memory>
#include <mutex>
#include <string>
#include <string_view>
#include <unordered_map>
#include <unordered_set>
#include <vector>

namespace rngpui::v8engine {

class V8InterruptHandle;

v8_inspector::StringView toInspectorStringView(
    std::string_view utf8,
    std::u16string& utf16Storage);

std::string inspectorStringViewToUtf8(const v8_inspector::StringView& view);

// Extracts the top-level `"method"` string value from a CDP JSON command
// object, ignoring nested objects/arrays and string contents. Returns empty
// view when malformed or absent.
std::string_view extractTopLevelCdpMethod(std::string_view json);

// True only for break-in / non-reentrant CDP commands that may preempt inside
// `v8::Isolate::RequestInterrupt` while JS is executing a tight loop.
bool shouldPreemptCdpMessageInInterrupt(std::string_view json);

// Serializes a `v8::CpuProfile` into standard Chrome DevTools `.cpuprofile`
// JSON (`nodes`, `startTime`, `endTime`, `samples`, `timeDeltas`).
std::string serializeCpuProfileToJson(const v8::CpuProfile* profile);

// Shared lazy owner of `v8_inspector::V8Inspector`, the pause message loop,
// `v8::Isolate::RequestInterrupt` break-in, and `v8::CpuProfiler` for one
// `V8Runtime`.
//
// Zero runtime overhead when idle: neither `V8Inspector`, `foregroundTaskHook`,
// nor `CpuProfiler` is created until a direct CDP session connects, a
// `V8RuntimeTargetDelegate` session attaches, or a CPU profile starts. All
// inspector/profiler state is torn down as soon as the last consumer detaches
// or stops (deferred until after `runMessageLoopOnPause` unwinds if detached
// while paused).
class V8InspectorHost final
    : public std::enable_shared_from_this<V8InspectorHost> {
 public:
  using DispatchFn = std::function<void(std::function<void()>)>;
  using TaskFn = std::function<
      void(v8::Isolate*, v8::Local<v8::Context>, bool inInterrupt)>;
  using SendToClientFn = std::function<void(std::string_view utf8Json)>;
  using OnDetachedFn = std::function<void()>;

  static constexpr int kContextGroupId = 1;

  static std::shared_ptr<V8InspectorHost> create(
      facebook::jsi::Runtime& runtime,
      DispatchFn dispatch,
      std::function<void()> onTeardown = nullptr);

  ~V8InspectorHost();

  V8InspectorHost(const V8InspectorHost&) = delete;
  V8InspectorHost& operator=(const V8InspectorHost&) = delete;

  // --- Shared primitives for V8RuntimeTargetDelegate ---

  facebook::jsi::Runtime& runtime() {
    return runtime_;
  }

  // Schedules `task` on the JS thread. When `preemptInInterrupt` is true, also
  // requests a coalesced V8 interrupt so break-in / lifecycle tasks run even if
  // JS is stuck in a tight loop (without re-entering JS execution).
  bool enqueueTask(
      TaskFn task,
      bool preemptInInterrupt = false,
      DispatchFn fallbackDispatch = nullptr);

  // Must be called on the JS thread inside a V8 scope.
  v8_inspector::V8Inspector* acquireInspectorUserLocked(
      v8::Isolate* isolate,
      v8::Local<v8::Context> ctx);
  void releaseInspectorUserLocked(v8::Local<v8::Context> ctx);

  // Returns the active `V8Inspector` if at least one session is attached, or
  // `nullptr` when idle (never triggers lazy creation).
  v8_inspector::V8Inspector* inspectorIfActive() const {
    return inspector_.get();
  }

  // Standalone / Fusebox sampling profiler primitives (share one lazy
  // `v8::CpuProfiler` per isolate, keyed by profile title).
  bool startSamplingProfileLocked(
      v8::Isolate* isolate,
      const std::string& title,
      int samplingIntervalUs);
  void stopSamplingProfileLocked(
      v8::Isolate* isolate,
      const std::string& title,
      const std::function<void(const v8::CpuProfile*)>& consumer);

  // --- Direct localhost CDP session API (GpuiJsEngine::CdpInspector) ---

  uint64_t connectDirectSession(
      SendToClientFn onMessage,
      OnDetachedFn onDetached);
  void sendDirectMessage(uint64_t sessionId, std::string utf8Json);
  void disconnectDirectSession(uint64_t sessionId);

  // Detaches all active direct sessions and exits any active pause loop so
  // `MessageQueueThread::quitSynchronous()` can complete cleanly on reload.
  void detachAllDirectSessions();

  // --- Standalone .cpuprofile API (GpuiJsEngine::CpuProfiler) ---

  bool startCpuProfile(std::string title, int samplingIntervalUs);
  void stopCpuProfile(
      std::string title,
      std::function<void(std::string)> onDone);

  // Registers a callback run on the JS thread during `teardownLocked` right
  // before `V8Inspector` is destroyed, so delegate sessions are stopped first.
  void addBeforeInspectorDestroyObserver(
      std::function<void(v8::Isolate*, v8::Local<v8::Context>)> observer);

  // --- Lifecycle & introspection ---

  void teardownLocked(v8::Isolate* isolate, v8::Local<v8::Context> ctx);
  void teardown();

  bool isShuttingDown() const;
  bool isInspectorActive() const {
    return inspectorActive_.load(std::memory_order_acquire);
  }
  bool isCpuProfilerActive() const {
    return cpuProfilerActive_.load(std::memory_order_acquire);
  }

  // Used internally by V8InspectorClientImpl.
  void runMessageLoopOnPause();
  void quitMessageLoopOnPause();

 private:
  struct QueuedTask {
    TaskFn fn;
    bool preemptInInterrupt{false};
  };

  struct DirectSession;
  class DirectChannel;
  class ClientImpl;

  V8InspectorHost(
      facebook::jsi::Runtime& runtime,
      DispatchFn dispatch,
      std::function<void()> onTeardown);

  void installBeforeDisposeHook();
  void onForegroundTaskPosted();
  void drainTasks();
  void drainTasksFromInterrupt(
      v8::Isolate* isolate,
      v8::Local<v8::Context> ctx);
  void destroyInspectorNowLocked(v8::Local<v8::Context> ctx);
  void maybeCompleteDeferredInspectorTeardownLocked(v8::Local<v8::Context> ctx);
  void quitAllPauseLoopsLocked();
  void requestInterruptDrain();
  void disposeCpuProfilerLocked(v8::Isolate* isolate);

  facebook::jsi::Runtime& runtime_;
  std::shared_ptr<V8InterruptHandle> interruptHandle_;
  DispatchFn defaultDispatch_;
  std::function<void()> onTeardown_;

  mutable std::mutex queueMutex_;
  std::mutex teardownMutex_;
  std::condition_variable pauseCv_;
  std::deque<QueuedTask> tasks_;
  std::vector<bool*> pauseQuitFlags_;
  DispatchFn lastDispatch_;
  bool drainScheduled_{false};
  bool foregroundDrainScheduled_{false};
  bool shuttingDown_{false};
  bool pendingInspectorTeardown_{false};

  std::atomic<uint64_t> nextDirectSessionId_{1};
  std::unordered_map<uint64_t, std::shared_ptr<DirectSession>> directSessions_;
  std::vector<std::function<void(v8::Isolate*, v8::Local<v8::Context>)>>
      beforeInspectorDestroyObservers_;

  // JS-thread-owned inspector & profiler state.
  size_t inspectorUserCount_{0};
  std::unique_ptr<v8_inspector::V8InspectorClient> client_;
  std::unique_ptr<v8_inspector::V8Inspector> inspector_;
  std::atomic<bool> inspectorActive_{false};

  v8::CpuProfiler* cpuProfiler_{nullptr};
  std::unordered_set<std::string> activeProfiles_;
  std::atomic<bool> cpuProfilerActive_{false};
};

} // namespace rngpui::v8engine
