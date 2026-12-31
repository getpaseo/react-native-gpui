// A JSI runtime over V8. Proof of concept: enough of JSI for React Native's
// bridgeless runtime; no inspector, no Node-API, no serialization.

#include "V8Runtime.h"
#include "V8CodeCache.h"
#include "V8RuntimeInternal.h"

#include <libplatform/libplatform.h>
#include <v8-external-memory-accounter.h>
#include <v8.h>

#ifdef __APPLE__
#include <malloc/malloc.h>
#endif

#include <algorithm>
#include <atomic>
#include <chrono>
#include <condition_variable>
#include <cstdio>
#include <cstring>
#include <filesystem>
#include <functional>
#include <limits>
#include <memory>
#include <mutex>
#include <optional>
#include <string>
#include <string_view>
#include <thread>
#include <unordered_map>
#include <utility>
#include <vector>

namespace jsi = facebook::jsi;

namespace rngpui::v8engine {

struct V8InterruptHandle::State {
  std::mutex mutex;
  v8::Isolate* isolate{nullptr};
  v8::Global<v8::Context>* context{nullptr};
  bool disposing{false};
  Callback pendingCallback;
  uint64_t lastArmedScopeId{0};
  std::atomic<bool> hasPending{false};
  std::atomic<uint32_t> scopeDepth{0};
  std::atomic<uint64_t> scopeId{0};

  static void onInterrupt(v8::Isolate* isolate, void* data) {
    auto* state = static_cast<State*>(data);
    v8::HandleScope handleScope(isolate);
    Callback cb;
    v8::Local<v8::Context> ctx;
    {
      std::lock_guard<std::mutex> lock(state->mutex);
      state->lastArmedScopeId = 0;
      if (state->disposing || !state->pendingCallback ||
          state->context == nullptr) {
        return;
      }
      cb = std::move(state->pendingCallback);
      state->hasPending.store(false, std::memory_order_release);
      ctx = state->context->Get(isolate);
    }
    v8::Context::Scope contextScope(ctx);
    cb(isolate, ctx);
  }

  void armForScopeIfPending(uint64_t sid) {
    std::lock_guard<std::mutex> lock(mutex);
    if (disposing || isolate == nullptr || !pendingCallback ||
        lastArmedScopeId == sid) {
      return;
    }
    lastArmedScopeId = sid;
    isolate->RequestInterrupt(&State::onInterrupt, this);
  }

  void detach() {
    std::lock_guard<std::mutex> lock(mutex);
    disposing = true;
    pendingCallback = nullptr;
    hasPending.store(false, std::memory_order_release);
    isolate = nullptr;
    context = nullptr;
  }
};

V8InterruptHandle::V8InterruptHandle(std::shared_ptr<State> state)
    : state_(std::move(state)) {}

V8InterruptHandle::~V8InterruptHandle() = default;

void V8InterruptHandle::request(Callback callback) const {
  if (!callback || !state_) {
    return;
  }
  std::lock_guard<std::mutex> lock(state_->mutex);
  if (state_->disposing || state_->isolate == nullptr) {
    return;
  }
  state_->pendingCallback = std::move(callback);
  state_->hasPending.store(true, std::memory_order_seq_cst);
  if (state_->scopeDepth.load(std::memory_order_seq_cst) > 0) {
    const uint64_t sid = state_->scopeId.load(std::memory_order_seq_cst);
    if (state_->lastArmedScopeId != sid) {
      state_->lastArmedScopeId = sid;
      state_->isolate->RequestInterrupt(&State::onInterrupt, state_.get());
    }
  }
}

void V8InterruptHandle::clearPending() const {
  if (!state_) {
    return;
  }
  std::lock_guard<std::mutex> lock(state_->mutex);
  state_->pendingCallback = nullptr;
  state_->hasPending.store(false, std::memory_order_release);
}

namespace {

// V8 adds these to the start of its embedder tag ranges, which are small
// (15 embedder data tags), so they are offsets, not arbitrary constants.
constexpr v8::EmbedderDataTypeTag kHostObjectTag = 1;
constexpr v8::ExternalPointerTypeTag kExternalTag = 1;
// Marks an object made from the host-object template.
int kHostObjectMarker;

// Desktop default old-generation limit (384 MiB) so V8 compacts rather than
// growing committed heap toward its 4 GiB default on large-RAM machines while
// preserving ample headroom for large active workspaces.
constexpr size_t kDefaultMaxOldGenerationBytes = 384ULL * 1024 * 1024;

// Compact heap limits for secondary isolates (such as background or UI
// auxiliary runtimes), keeping RSS small while leaving headroom for animations,
// gestures, and debug unpackers.
constexpr size_t kSecondaryMaxOldGenerationBytes = 24ULL * 1024 * 1024;
constexpr size_t kSecondaryMaxYoungGenerationBytes = 2ULL * 1024 * 1024;

// Default external-memory estimate for a JSI NativeState attachment when no
// explicit `setExternalMemoryPressure` has been reported on the object.
// Fabric attaches `ShadowNodeWrapper` (~4-8+ KiB incl. cloned Yoga/child
// subtrees and Props) via `setNativeState` without calling
// `setExternalMemoryPressure`, so 8 KiB makes V8's 64 MiB external soft limit
// engage around ~8,192 wrappers without thrashing on a single workspace.
constexpr size_t kDefaultNativeStateExternalBytes = 8ULL * 1024;

// Single-turn JS allocation threshold for `drainMicrotasks()` alone to reset
// the idle compaction timer, keeping lightweight periodic timers from starving
// idle compaction indefinitely.
constexpr uint64_t kMinSubstantiveDrainAllocBytes = 64ULL * 1024;

// Cumulative JS + tracked external footprint growth since the last major GC
// that wakes a clean idle watchdog once without extending `lastActivityMs` on
// subsequent lightweight ticks.
constexpr size_t kIdleWakeupGrowthBytes = 4ULL * 1024 * 1024;

// Minimum interval between non-critical platform malloc pressure-relief passes
// (`malloc_zone_pressure_relief(nullptr, 0)` on macOS).
constexpr int64_t kMallocReliefCooldownMs = 15000;

// Cumulative finalized external bytes freed via GC that schedules a throttled
// off-thread malloc relief pass even without an explicit pressure notification.
constexpr size_t kMallocReliefFreedExternalBytes = 8ULL * 1024 * 1024;

size_t saturatingAdd(size_t a, size_t b) {
  return (std::numeric_limits<size_t>::max() - a < b)
      ? std::numeric_limits<size_t>::max()
      : a + b;
}

void relievePlatformMallocPressure() {
#ifdef __APPLE__
  ::malloc_zone_pressure_relief(nullptr, 0);
#endif
}

bool hasExplicitHeapLimitFlag(const char* flags) {
  if (!flags) {
    return false;
  }
  const std::string_view sv(flags);
  return sv.find("--max-old-space-size") != std::string_view::npos ||
      sv.find("--max_old_space_size") != std::string_view::npos ||
      sv.find("--max-heap-size") != std::string_view::npos ||
      sv.find("--max_heap_size") != std::string_view::npos;
}

int64_t steadyNowMs() {
  return std::chrono::duration_cast<std::chrono::milliseconds>(
             std::chrono::steady_clock::now().time_since_epoch())
      .count();
}

struct ForegroundTaskHookRegistry {
  struct Entry {
    std::function<void()> inspectorHook;
    std::function<void()> runtimeHook;
  };

  std::mutex mutex;
  std::unordered_map<v8::Isolate*, Entry> hooks;

  void setInspector(v8::Isolate* isolate, std::function<void()> hook) {
    std::lock_guard<std::mutex> lock(mutex);
    auto& entry = hooks[isolate];
    entry.inspectorHook = std::move(hook);
    if (!entry.inspectorHook && !entry.runtimeHook) {
      hooks.erase(isolate);
    }
  }

  void setRuntime(v8::Isolate* isolate, std::function<void()> hook) {
    std::lock_guard<std::mutex> lock(mutex);
    auto& entry = hooks[isolate];
    entry.runtimeHook = std::move(hook);
    if (!entry.inspectorHook && !entry.runtimeHook) {
      hooks.erase(isolate);
    }
  }

  void clear(v8::Isolate* isolate) {
    std::lock_guard<std::mutex> lock(mutex);
    hooks.erase(isolate);
  }

  void notify(v8::Isolate* isolate) {
    std::function<void()> inspectorCb;
    std::function<void()> runtimeCb;
    {
      std::lock_guard<std::mutex> lock(mutex);
      auto it = hooks.find(isolate);
      if (it != hooks.end()) {
        inspectorCb = it->second.inspectorHook;
        runtimeCb = it->second.runtimeHook;
      }
    }
    if (inspectorCb) {
      inspectorCb();
    }
    if (runtimeCb) {
      runtimeCb();
    }
  }
};

ForegroundTaskHookRegistry& foregroundHookRegistry() {
  // Intentionally leaked: V8 worker and MessageQueue threads can still post
  // foreground tasks while exit() runs static destructors.
  static auto* registry = new ForegroundTaskHookRegistry();
  return *registry;
}

class WrappedTaskRunner final : public v8::TaskRunner {
 public:
  WrappedTaskRunner(std::shared_ptr<v8::TaskRunner> inner, v8::Isolate* isolate)
      : inner_(std::move(inner)), isolate_(isolate) {}

  bool IdleTasksEnabled() override {
    return inner_->IdleTasksEnabled();
  }

  bool NonNestableTasksEnabled() const override {
    return inner_->NonNestableTasksEnabled();
  }

  bool NonNestableDelayedTasksEnabled() const override {
    return inner_->NonNestableDelayedTasksEnabled();
  }

 protected:
  void PostTaskImpl(
      std::unique_ptr<v8::Task> task,
      const v8::SourceLocation& location) override {
    inner_->PostTask(std::move(task), location);
    foregroundHookRegistry().notify(isolate_);
  }

  void PostNonNestableTaskImpl(
      std::unique_ptr<v8::Task> task,
      const v8::SourceLocation& location) override {
    inner_->PostNonNestableTask(std::move(task), location);
    foregroundHookRegistry().notify(isolate_);
  }

  void PostDelayedTaskImpl(
      std::unique_ptr<v8::Task> task,
      double delay_in_seconds,
      const v8::SourceLocation& location) override {
    inner_->PostDelayedTask(std::move(task), delay_in_seconds, location);
    if (delay_in_seconds <= 0.0) {
      foregroundHookRegistry().notify(isolate_);
    }
  }

  void PostNonNestableDelayedTaskImpl(
      std::unique_ptr<v8::Task> task,
      double delay_in_seconds,
      const v8::SourceLocation& location) override {
    inner_->PostNonNestableDelayedTask(
        std::move(task), delay_in_seconds, location);
    if (delay_in_seconds <= 0.0) {
      foregroundHookRegistry().notify(isolate_);
    }
  }

  void PostIdleTaskImpl(
      std::unique_ptr<v8::IdleTask> task,
      const v8::SourceLocation& location) override {
    inner_->PostIdleTask(std::move(task), location);
  }

 private:
  std::shared_ptr<v8::TaskRunner> inner_;
  v8::Isolate* isolate_;
};

class V8PlatformWrapper final : public v8::Platform {
 public:
  explicit V8PlatformWrapper(std::unique_ptr<v8::Platform> inner)
      : inner_(std::move(inner)) {}

  v8::Platform* inner() const {
    return inner_.get();
  }

  v8::PageAllocator* GetPageAllocator() override {
    return inner_->GetPageAllocator();
  }

  // Disables per-thread PKU protection keys so pre-existing embedder,
  // inspector, and teardown threads can safely lock/inspect/dispose isolates.
  v8::ThreadIsolatedAllocator* GetThreadIsolatedAllocator() override {
    return nullptr;
  }

  void OnCriticalMemoryPressure() override {
    inner_->OnCriticalMemoryPressure();
  }

  int NumberOfWorkerThreads() override {
    return inner_->NumberOfWorkerThreads();
  }

  std::shared_ptr<v8::TaskRunner> GetForegroundTaskRunner(
      v8::Isolate* isolate,
      v8::TaskPriority priority) override {
    auto runner = inner_->GetForegroundTaskRunner(isolate, priority);
    if (!runner) {
      return nullptr;
    }
    return std::make_shared<WrappedTaskRunner>(std::move(runner), isolate);
  }

  bool IdleTasksEnabled(v8::Isolate* isolate) override {
    return inner_->IdleTasksEnabled(isolate);
  }

  std::unique_ptr<v8::ScopedBoostablePriority> CreateBoostablePriorityScope()
      override {
    return inner_->CreateBoostablePriorityScope();
  }

  std::unique_ptr<v8::ScopedBlockingCall> CreateBlockingScope(
      v8::BlockingType blocking_type) override {
    return inner_->CreateBlockingScope(blocking_type);
  }

  double MonotonicallyIncreasingTime() override {
    return inner_->MonotonicallyIncreasingTime();
  }

  int64_t CurrentClockTimeMilliseconds() override {
    return inner_->CurrentClockTimeMilliseconds();
  }

  double CurrentClockTimeMillis() override {
    return inner_->CurrentClockTimeMillis();
  }

  double CurrentClockTimeMillisecondsHighResolution() override {
    return inner_->CurrentClockTimeMillisecondsHighResolution();
  }

  StackTracePrinter GetStackTracePrinter() override {
    return inner_->GetStackTracePrinter();
  }

  v8::TracingController* GetTracingController() override {
    return inner_->GetTracingController();
  }

  void DumpWithoutCrashing() override {
    inner_->DumpWithoutCrashing();
  }

  v8::HighAllocationThroughputObserver* GetHighAllocationThroughputObserver()
      override {
    return inner_->GetHighAllocationThroughputObserver();
  }

 protected:
  std::unique_ptr<v8::JobHandle> CreateJobImpl(
      v8::TaskPriority priority,
      std::unique_ptr<v8::JobTask> job_task,
      const v8::SourceLocation& location) override {
    return inner_->CreateJob(priority, std::move(job_task), location);
  }

  void PostTaskOnWorkerThreadImpl(
      v8::TaskPriority priority,
      std::unique_ptr<v8::Task> task,
      const v8::SourceLocation& location) override {
    inner_->PostTaskOnWorkerThread(priority, std::move(task), location);
  }

  void PostDelayedTaskOnWorkerThreadImpl(
      v8::TaskPriority priority,
      std::unique_ptr<v8::Task> task,
      double delay_in_seconds,
      const v8::SourceLocation& location) override {
    inner_->PostDelayedTaskOnWorkerThread(
        priority, std::move(task), delay_in_seconds, location);
  }

 private:
  std::unique_ptr<v8::Platform> inner_;
};

v8::Platform* innerPlatform() {
  // Intentionally leaked: v8::V8::InitializePlatform() keeps this pointer for
  // the life of the process without calling Dispose()/DisposePlatform(), and
  // MessageQueue/worker threads may still run V8 while exit() runs static
  // destructors.
  static V8PlatformWrapper* wrapper = nullptr;
  static std::once_flag once;
  std::call_once(once, [] {
    if (const char* flags = std::getenv("RN_GPUI_V8_FLAGS")) {
      v8::V8::SetFlagsFromString(flags);
    }
    wrapper = new V8PlatformWrapper(v8::platform::NewDefaultPlatform());
    v8::V8::InitializePlatform(wrapper);
    v8::V8::Initialize();
  });
  return wrapper->inner();
}

class V8Runtime;

struct V8PointerValue;

// React Native releases JSI values on other threads, for example a callback
// held by a native module. Hermes allows that; V8's handles may only be freed
// when the isolate lock is held. Values released without the lock wait here
// until the JS thread frees them or runtime teardown clears them before
// Isolate::Dispose().
struct ReleaseQueue {
  std::thread::id jsThread = std::this_thread::get_id();
  bool warnOffThreadRelease = true;
  std::mutex mutex;
  V8PointerValue* liveHead = nullptr;
  std::vector<V8PointerValue*> pending;
  std::atomic<bool> hasPending{false};
  std::atomic<bool> runtimeDestroyed{false};
  std::atomic<bool> reported{false};
};

struct V8PointerValue final : jsi::Runtime::PointerValue {
  V8PointerValue(
      v8::Isolate* isolate,
      std::shared_ptr<ReleaseQueue> releases,
      v8::Local<v8::Value> value)
      : isolate(isolate), releases(std::move(releases)), value(isolate, value) {
    std::lock_guard<std::mutex> lock(this->releases->mutex);
    next = this->releases->liveHead;
    if (next)
      next->prev = this;
    this->releases->liveHead = this;
  }

  ~V8PointerValue() {
    std::lock_guard<std::mutex> lock(releases->mutex);
    if (prev)
      prev->next = next;
    else if (releases->liveHead == this)
      releases->liveHead = next;
    if (next)
      next->prev = prev;
  }

  void invalidate() noexcept override {
    {
      std::lock_guard<std::mutex> lock(releases->mutex);
      if (releases->runtimeDestroyed.load(std::memory_order_acquire)) {
        // ~V8Runtime() already Reset() all Global handles before
        // Isolate::Dispose().
        goto destroy_now;
      }
      if (!v8::Locker::IsLocked(isolate)) {
        if (releases->warnOffThreadRelease &&
            std::this_thread::get_id() != releases->jsThread &&
            !releases->reported.exchange(true)) {
          std::fprintf(
              stderr,
              "[v8] a JSI value was released off the JS thread; deferring\n");
        }
        releases->pending.push_back(this);
        releases->hasPending.store(true, std::memory_order_release);
        return;
      }
    }
  destroy_now:
    delete this;
  }

  v8::Local<v8::Value> get() const {
    return value.Get(isolate);
  }
  v8::Isolate* isolate;
  std::shared_ptr<ReleaseQueue> releases;
  v8::Global<v8::Value> value;
  V8PointerValue* prev = nullptr;
  V8PointerValue* next = nullptr;
};

// Holds a buffer the engine reads as Latin-1 without copying it.
class BufferStringResource final
    : public v8::String::ExternalOneByteStringResource {
 public:
  explicit BufferStringResource(std::shared_ptr<const jsi::Buffer> buffer)
      : buffer_(std::move(buffer)) {}
  const char* data() const override {
    return reinterpret_cast<const char*>(buffer_->data());
  }
  size_t length() const override {
    return buffer_->size();
  }

 private:
  std::shared_ptr<const jsi::Buffer> buffer_;
};

struct PreparedScript final : jsi::PreparedJavaScript {
  std::shared_ptr<const jsi::Buffer> buffer;
  std::string sourceURL;
};

// Native data tied to a JS object's lifetime: freed after the object is
// collected, in V8's second-pass weak callback, so that destructors may run
// arbitrary code, or on runtime teardown before Isolate::Dispose().
struct FinalizedNode {
  virtual ~FinalizedNode() = default;
  v8::Global<v8::Object> weak;
  FinalizedNode** head = nullptr;
  FinalizedNode* prev = nullptr;
  FinalizedNode* next = nullptr;

  void unlink() {
    if (prev)
      prev->next = next;
    else if (head && *head == this)
      *head = next;
    if (next)
      next->prev = prev;
    head = nullptr;
    prev = nullptr;
    next = nullptr;
  }
};

template <typename T>
struct Finalized {
  static void attach(
      v8::Isolate* isolate,
      v8::Local<v8::Object> object,
      T* data,
      FinalizedNode*& listHead) {
    data->head = &listHead;
    data->next = listHead;
    if (listHead)
      listHead->prev = data;
    listHead = data;
    data->weak.Reset(isolate, object);
    data->weak.SetWeak(data, &firstPass, v8::WeakCallbackType::kParameter);
  }
  static void firstPass(const v8::WeakCallbackInfo<T>& info) {
    info.GetParameter()->weak.Reset();
    info.SetSecondPassCallback(&secondPass);
  }
  static void secondPass(const v8::WeakCallbackInfo<T>& info) {
    T* data = info.GetParameter();
    data->unlink();
    delete data;
  }
};

struct HostFunctionData final : FinalizedNode {
  HostFunctionData(V8Runtime* rt, jsi::HostFunctionType fn)
      : runtime(rt), function(std::move(fn)) {}
  V8Runtime* runtime;
  jsi::HostFunctionType function;
};

struct HostObjectData final : FinalizedNode {
  HostObjectData(V8Runtime* rt, std::shared_ptr<jsi::HostObject> obj)
      : runtime(rt), object(std::move(obj)) {}
  V8Runtime* runtime;
  std::shared_ptr<jsi::HostObject> object;
};

struct ExternalMemoryTotals {
  std::atomic<size_t> trackedBytes{0};
  size_t freedSinceRelief = 0;
};

struct MallocReliefState {
  std::mutex mutex;
  bool hasRun = false;
  int64_t lastReliefMs = 0;
  std::atomic<uint64_t> count{0};

  void run(bool force) {
    std::unique_lock<std::mutex> lock(mutex, std::try_to_lock);
    if (!lock.owns_lock()) {
      return;
    }
    const int64_t now = steadyNowMs();
    if (!force && hasRun && (now - lastReliefMs) < kMallocReliefCooldownMs) {
      return;
    }
    hasRun = true;
    lastReliefMs = now;
    relievePlatformMallocPressure();
    count.fetch_add(1, std::memory_order_relaxed);
  }
};

struct NativeStateData final : FinalizedNode {
  NativeStateData(v8::Isolate* isolate, ExternalMemoryTotals* totals)
      : isolate_(isolate), totals_(totals) {}

  ~NativeStateData() override {
    const size_t released = externalBytes_;
    setTrackedBytes(0);
    if (released > 0 && totals_ != nullptr) {
      totals_->freedSinceRelief =
          saturatingAdd(totals_->freedSinceRelief, released);
    }
  }

  void setState(std::shared_ptr<jsi::NativeState> nextState) {
    state = std::move(nextState);
    if (!hasExplicitExternalMemory_) {
      setTrackedBytes(state ? kDefaultNativeStateExternalBytes : 0);
    }
  }

  void setExplicitExternalMemory(size_t bytes) {
    hasExplicitExternalMemory_ = true;
    constexpr size_t kMaxExternalBytes =
        static_cast<size_t>(std::numeric_limits<int64_t>::max());
    setTrackedBytes(std::min(bytes, kMaxExternalBytes));
  }

  size_t externalBytes() const {
    return externalBytes_;
  }

  std::shared_ptr<jsi::NativeState> state;

 private:
  void setTrackedBytes(size_t nextBytes) {
    if (nextBytes == externalBytes_) {
      return;
    }
    if (nextBytes > externalBytes_) {
      const size_t delta = nextBytes - externalBytes_;
      externalMemory_.Increase(isolate_, delta);
      if (totals_ != nullptr) {
        totals_->trackedBytes.fetch_add(delta, std::memory_order_relaxed);
      }
    } else {
      const size_t delta = externalBytes_ - nextBytes;
      externalMemory_.Decrease(isolate_, delta);
      if (totals_ != nullptr) {
        const size_t current =
            totals_->trackedBytes.load(std::memory_order_relaxed);
        totals_->trackedBytes.store(
            current >= delta ? current - delta : 0, std::memory_order_relaxed);
      }
    }
    externalBytes_ = nextBytes;
  }

  v8::Isolate* isolate_;
  ExternalMemoryTotals* totals_;
  v8::ExternalMemoryAccounter externalMemory_;
  size_t externalBytes_ = 0;
  bool hasExplicitExternalMemory_ = false;
};

class V8Runtime final : public jsi::Runtime {
 public:
  struct Scope {
    v8::Locker locker;
    v8::Isolate::Scope isolateScope;
    v8::HandleScope handleScope;
    v8::Context::Scope contextScope;
    V8InterruptHandle::State* interruptState;

    explicit Scope(const V8Runtime& rt)
        : locker(rt.isolate_),
          isolateScope(rt.isolate_),
          handleScope(rt.isolate_),
          contextScope(rt.context_.Get(rt.isolate_)),
          interruptState(rt.interruptState_.get()) {
      const uint64_t sid =
          interruptState->scopeId.fetch_add(1, std::memory_order_seq_cst) + 1;
      if (interruptState->scopeDepth.fetch_add(1, std::memory_order_seq_cst) ==
              0 &&
          interruptState->hasPending.load(std::memory_order_seq_cst)) {
        interruptState->armForScopeIfPending(sid);
      }
    }

    ~Scope() {
      interruptState->scopeDepth.fetch_sub(1, std::memory_order_seq_cst);
    }
  };

  explicit V8Runtime(const V8RuntimeOptions& options = {})
      : allowCodeCache_(options.allowCodeCache),
        inspectable_(options.inspectable) {
    releases_->warnOffThreadRelease = options.warnOffThreadRelease;
    v8::Platform* p = innerPlatform();
    platform_ = p;
    allocator_.reset(v8::ArrayBuffer::Allocator::NewDefaultAllocator());
    v8::Isolate::CreateParams params;
    params.array_buffer_allocator = allocator_.get();
    if (options.maxOldGenerationBytes > 0) {
      params.constraints.ConfigureDefaultsFromHeapSize(
          0, options.maxOldGenerationBytes);
      params.constraints.set_max_old_generation_size_in_bytes(
          options.maxOldGenerationBytes);
    } else if (!hasExplicitHeapLimitFlag(std::getenv("RN_GPUI_V8_FLAGS"))) {
      params.constraints.ConfigureDefaultsFromHeapSize(
          0, kDefaultMaxOldGenerationBytes);
      params.constraints.set_max_old_generation_size_in_bytes(
          kDefaultMaxOldGenerationBytes);
    }
    if (options.maxYoungGenerationBytes > 0) {
      params.constraints.set_max_young_generation_size_in_bytes(
          options.maxYoungGenerationBytes);
    }
    isolate_ = v8::Isolate::New(params);
    isolate_->SetMicrotasksPolicy(
        options.explicitMicrotasks ? v8::MicrotasksPolicy::kExplicit
                                   : v8::MicrotasksPolicy::kAuto);
    v8::Locker locker(isolate_);
    v8::Isolate::Scope isolateScope(isolate_);
    v8::HandleScope scope(isolate_);
    v8::Local<v8::Context> context = v8::Context::New(isolate_);
    context_.Reset(isolate_, context);
    interruptState_ = std::make_shared<V8InterruptHandle::State>();
    interruptState_->isolate = isolate_;
    interruptState_->context = &context_;
    interruptHandle_ = std::make_shared<V8InterruptHandle>(interruptState_);
    v8::Context::Scope contextScope(context);
    hostFunctionKey_.Reset(
        isolate_,
        v8::Private::ForApi(isolate_, literal("rn_gpui.v8.hostFunction")));
    nativeStateKey_.Reset(
        isolate_,
        v8::Private::ForApi(isolate_, literal("rn_gpui.v8.nativeState")));
    v8::Local<v8::ObjectTemplate> hostObjectTemplate =
        v8::ObjectTemplate::New(isolate_);
    hostObjectTemplate->SetInternalFieldCount(2);
    hostObjectTemplate->SetHandler(v8::NamedPropertyHandlerConfiguration(
        &hostObjectGet,
        &hostObjectSet,
        &hostObjectQuery,
        nullptr,
        &hostObjectEnumerate));
    hostObjectTemplate->SetHandler(v8::IndexedPropertyHandlerConfiguration(
        &hostObjectGetIndex, &hostObjectSetIndex, &hostObjectQueryIndex));
    hostObjectTemplate_.Reset(isolate_, hostObjectTemplate);
    isolate_->AddGCEpilogueCallback(
        [](v8::Isolate* isolate,
           v8::GCType,
           v8::GCCallbackFlags flags,
           void* data) {
          auto* self = static_cast<V8Runtime*>(data);
          self->totalMajorCollections_++;
          // V8 does not age functions in a forced one, such as DevTools'.
          if (!(flags & v8::kGCCallbackFlagForced)) {
            self->majorCollections_++;
            if (self->codeCachePending_ &&
                self->majorCollections_ -
                        self->codeCacheCollectionsBeforeRun_ >=
                    kEarlyCodeCacheFlushCollections) {
              self->codeCacheFlushPending_ = true;
              if (!self->codeCacheInterruptRequested_) {
                self->codeCacheInterruptRequested_ = true;
                isolate->RequestInterrupt(
                    [](v8::Isolate*, void* rt) {
                      static_cast<V8Runtime*>(rt)
                          ->maybeCapturePendingCodeCache();
                    },
                    self);
              }
            }
          }
        },
        this,
        v8::kGCTypeMarkSweepCompact);
  }

  ~V8Runtime() override {
    if (interruptState_) {
      interruptState_->detach();
    }
    stopIdleCompaction();
    codeCachePending_ = false;
    codeCacheFlushPending_ = false;
    codeCacheWriter_.reset();
    {
      v8::Locker locker(isolate_);
      v8::Isolate::Scope isolateScope(isolate_);
      codeCacheScript_.Reset();
      if (beforeDisposeHook_) {
        v8::HandleScope scope(isolate_);
        v8::Local<v8::Context> ctx = context_.Get(isolate_);
        v8::Context::Scope contextScope(ctx);
        beforeDisposeHook_(isolate_, ctx);
      }
      freeReleasedValues();
      hostObjectTemplate_.Reset();
      nativeStateKey_.Reset();
      hostFunctionKey_.Reset();
      context_.Reset();
      while (finalizedHead_) {
        FinalizedNode* node = finalizedHead_;
        node->weak.Reset();
        node->unlink();
        delete node;
      }
      {
        std::unordered_map<
            jsi::UUID,
            std::pair<const void*, void (*)(const void*)>,
            jsi::UUID::Hash>
            runtimeData;
        {
          std::lock_guard<std::mutex> lock(runtimeDataMutex_);
          runtimeData.swap(runtimeData_);
        }
        for (const auto& [_, entry] : runtimeData) {
          if (entry.second != nullptr) {
            entry.second(entry.first);
          }
        }
      }
      freeReleasedValues();
      std::vector<V8PointerValue*> leftoverPending;
      {
        std::lock_guard<std::mutex> lock(releases_->mutex);
        releases_->runtimeDestroyed.store(true, std::memory_order_release);
        for (V8PointerValue* pv = releases_->liveHead; pv != nullptr;
             pv = pv->next) {
          pv->value.Reset();
        }
        leftoverPending.swap(releases_->pending);
        releases_->hasPending.store(false, std::memory_order_relaxed);
      }
      for (V8PointerValue* value : leftoverPending)
        delete value;
    }
    foregroundHookRegistry().clear(isolate_);
    v8::platform::NotifyIsolateShutdown(platform_, isolate_);
    isolate_->Dispose();
  }

  void runWithScope(
      const std::function<void(v8::Isolate*, v8::Local<v8::Context>)>& fn) {
    Scope scope(*this);
    fn(isolate_, context());
  }

  void setBeforeDisposeHook(
      std::function<void(v8::Isolate*, v8::Local<v8::Context>)> hook) {
    beforeDisposeHook_ = std::move(hook);
  }

  void setForegroundTaskHook(std::function<void()> hook) {
    foregroundHookRegistry().setInspector(isolate_, std::move(hook));
  }

  bool isLockedByCurrentThread() const {
    return v8::Locker::IsLocked(isolate_);
  }

  std::shared_ptr<V8InterruptHandle> interruptHandle() const {
    return interruptHandle_;
  }

  void pumpForegroundTasks() {
    bool runReliefInline = false;
    {
      Scope scope(*this);
      freeReleasedValues();
      for (int i = 0;
           i < 16 && v8::platform::PumpMessageLoop(platform_, isolate_);
           i++) {
      }
      maybeCapturePendingCodeCache();
      updateLastCompactedFootprint();
      runReliefInline = maybeScheduleMallocRelief(/*force=*/false);
    }
    if (runReliefInline) {
      mallocRelief_->run(/*force=*/false);
    }
  }

  void notifyMemoryPressure(bool critical) {
    bool runReliefInline = false;
    {
      Scope scope(*this);
      freeReleasedValues();
      capturePendingCodeCache();
      activePressurePolicy_.recordNotification(steadyNowMs());
      armMallocReliefAfterNextMajorGc();
      isolate_->MemoryPressureNotification(
          critical ? v8::MemoryPressureLevel::kCritical
                   : v8::MemoryPressureLevel::kModerate);
      for (int i = 0;
           i < 16 && v8::platform::PumpMessageLoop(platform_, isolate_);
           i++) {
      }
      updateLastCompactedFootprint();
      runReliefInline = maybeScheduleMallocRelief(/*force=*/critical);
    }
    if (runReliefInline) {
      mallocRelief_->run(critical);
    }
  }

  void checkActiveHeapPressure() {
    bool runReliefInline = false;
    {
      Scope scope(*this);
      freeReleasedValues();
      v8::HeapStatistics stats{};
      isolate_->GetHeapStatistics(&stats);
      const ActiveHeapSample sample{
          .totalHeapSize = stats.total_heap_size(),
          .usedHeapSize = stats.used_heap_size(),
          .totalPhysicalSize = stats.total_physical_size(),
          .externalMemory =
              externalTotals_.trackedBytes.load(std::memory_order_relaxed),
      };
      if (!activePressurePolicy_.shouldNotify(sample, steadyNowMs())) {
        return;
      }
      capturePendingCodeCache();
      armMallocReliefAfterNextMajorGc();
      isolate_->MemoryPressureNotification(v8::MemoryPressureLevel::kModerate);
      for (int i = 0;
           i < 16 && v8::platform::PumpMessageLoop(platform_, isolate_);
           i++) {
      }
      updateLastCompactedFootprint();
      runReliefInline = maybeScheduleMallocRelief(/*force=*/false);
    }
    if (runReliefInline) {
      mallocRelief_->run(/*force=*/false);
    }
  }

  size_t trackedExternalMemoryBytes() const {
    return externalTotals_.trackedBytes.load(std::memory_order_relaxed);
  }

  uint64_t mallocPressureReliefCount() const {
    return mallocRelief_->count.load(std::memory_order_relaxed);
  }

  void enableIdleCompaction(
      std::function<void(std::function<void()>)> dispatch,
      int64_t idleDelayMs,
      ActivePressureConfig activePressure = {}) {
    stopIdleCompaction();
    {
      Scope scope(*this);
      activePressurePolicy_ = ActivePressurePolicy(activePressure);
    }
    if (!dispatch || idleDelayMs <= 0) {
      return;
    }
    auto state = std::make_shared<IdleCompactionState>();
    state->runtime = this;
    state->dispatch = std::move(dispatch);
    state->idleDelayMs = idleDelayMs;
    state->activePressure = activePressure;
    state->mallocRelief = mallocRelief_;
    idleState_ = state;
    std::weak_ptr<IdleCompactionState> weak = state;
    foregroundHookRegistry().setRuntime(isolate_, [weak] {
      auto locked = weak.lock();
      if (!locked ||
          locked->pumpScheduled.exchange(true, std::memory_order_acq_rel)) {
        return;
      }
      std::function<void(std::function<void()>)> dispatchFn;
      {
        std::lock_guard<std::mutex> lock(locked->mutex);
        if (!locked->alive) {
          locked->pumpScheduled.store(false, std::memory_order_release);
          return;
        }
        dispatchFn = locked->dispatch;
      }
      if (!dispatchFn) {
        locked->pumpScheduled.store(false, std::memory_order_release);
        return;
      }
      dispatchFn([weak] {
        auto s = weak.lock();
        if (!s) {
          return;
        }
        s->pumpScheduled.store(false, std::memory_order_release);
        std::lock_guard<std::mutex> runLock(s->callbackMutex);
        if (s->runtime == nullptr) {
          return;
        }
        s->runtime->pumpForegroundTasks();
      });
    });
    idleThread_ = std::thread([state] { idleWatchdogLoop(state); });
  }

  void stopIdleCompaction() {
    foregroundHookRegistry().setRuntime(isolate_, nullptr);
    std::shared_ptr<IdleCompactionState> state = std::move(idleState_);
    if (state) {
      {
        std::lock_guard<std::mutex> lock(state->mutex);
        state->alive = false;
      }
      state->cv.notify_all();
    }
    if (idleThread_.joinable()) {
      idleThread_.join();
    }
    if (state) {
      std::lock_guard<std::mutex> runLock(state->callbackMutex);
      state->runtime = nullptr;
    }
  }

  void enableCodeCache(
      std::filesystem::path directory,
      std::function<void(std::function<void()>)> dispatch,
      CodeCacheTiming timing) {
    if (!allowCodeCache_) {
      return;
    }
    codeCacheDirectory_ = std::move(directory);
    codeCacheDispatch_ = std::move(dispatch);
    codeCacheTiming_ = timing;
  }

  void markJsActivity() {
    if (codeCacheWriter_) {
      codeCacheWriter_->noteJsActivity();
    }
    const auto& state = idleState_;
    if (!state) {
      return;
    }
    state->lastActivityMs.store(steadyNowMs(), std::memory_order_relaxed);
    if (!state->dirty.exchange(true, std::memory_order_acq_rel)) {
      std::lock_guard<std::mutex> lock(state->mutex);
      state->cv.notify_one();
    }
  }

  v8::Local<v8::Context> context() const {
    return context_.Get(isolate_);
  }

  v8::Local<v8::String> literal(const char* text) {
    return v8::String::NewFromUtf8(
               isolate_, text, v8::NewStringType::kInternalized)
        .ToLocalChecked();
  }

  // ---- conversions

  v8::Local<v8::Value> local(const jsi::Pointer& pointer) const {
    return static_cast<const V8PointerValue*>(getPointerValue(pointer))->get();
  }

  v8::Local<v8::Value> local(const jsi::Value& value) const {
    if (value.isUndefined())
      return v8::Undefined(isolate_);
    if (value.isNull())
      return v8::Null(isolate_);
    if (value.isBool())
      return v8::Boolean::New(isolate_, value.getBool());
    if (value.isNumber())
      return v8::Number::New(isolate_, value.getNumber());
    return static_cast<const V8PointerValue*>(getPointerValue(value))->get();
  }

  v8::Local<v8::Object> object(const jsi::Object& o) const {
    return local(o).As<v8::Object>();
  }

  V8PointerValue* pointer(v8::Local<v8::Value> value) {
    freeReleasedValues();
    return new V8PointerValue(isolate_, releases_, value);
  }

  void freeReleasedValues() {
    if (!releases_->hasPending.load(std::memory_order_acquire))
      return;
    std::vector<V8PointerValue*> released;
    {
      std::lock_guard<std::mutex> lock(releases_->mutex);
      released.swap(releases_->pending);
      releases_->hasPending.store(false, std::memory_order_relaxed);
    }
    for (V8PointerValue* value : released)
      delete value;
  }

  jsi::Value toJsi(v8::Local<v8::Value> value) {
    if (value.IsEmpty() || value->IsUndefined())
      return jsi::Value::undefined();
    if (value->IsNull())
      return jsi::Value::null();
    if (value->IsBoolean())
      return jsi::Value(value->IsTrue());
    if (value->IsNumber())
      return jsi::Value(value.As<v8::Number>()->Value());
    if (value->IsString())
      return make<jsi::String>(pointer(value));
    if (value->IsSymbol())
      return make<jsi::Symbol>(pointer(value));
    if (value->IsBigInt())
      return make<jsi::BigInt>(pointer(value));
    return make<jsi::Object>(pointer(value));
  }

  std::string utf8(v8::Local<v8::Value> value) {
    v8::Local<v8::String> s = value.As<v8::String>();
    size_t length = s->Utf8LengthV2(isolate_);
    std::string out(length, '\0');
    s->WriteUtf8V2(
        isolate_,
        out.data(),
        length,
        v8::String::WriteFlags::kReplaceInvalidUtf8);
    return out;
  }

  [[noreturn]] void rethrow(v8::TryCatch& tc) {
    if (!tc.CanContinue() || tc.HasTerminated()) {
      throw jsi::JSINativeException("V8 execution was terminated");
    }
    v8::Local<v8::Value> exception = tc.Exception();
    tc.Reset();
    throw jsi::JSError(*this, toJsi(exception));
  }

  template <typename T>
  v8::Local<T> check(v8::MaybeLocal<T> maybe, v8::TryCatch& tc) {
    v8::Local<T> result;
    if (!maybe.ToLocal(&result) || tc.HasCaught())
      rethrow(tc);
    return result;
  }

  void check(v8::Maybe<bool> maybe, v8::TryCatch& tc) {
    if (maybe.IsNothing() || tc.HasCaught())
      rethrow(tc);
  }

  // Turns a C++ exception from host code into a JS exception. Called only
  // inside a V8 callback, where no C++ exception may escape.
  void throwIntoJs(std::exception_ptr error) {
    try {
      std::rethrow_exception(error);
    } catch (const jsi::JSError& e) {
      isolate_->ThrowException(local(e.value()));
    } catch (const std::exception& e) {
      std::string message =
          std::string("Exception in HostFunction: ") + e.what();
      isolate_->ThrowException(v8::Exception::Error(
          v8::String::NewFromUtf8(isolate_, message.c_str()).ToLocalChecked()));
    } catch (...) {
      isolate_->ThrowException(v8::Exception::Error(
          literal("Exception in HostFunction: <unknown>")));
    }
  }

  // ---- callbacks

  static void hostFunctionCallback(
      const v8::FunctionCallbackInfo<v8::Value>& info) {
    auto* data = static_cast<HostFunctionData*>(
        info.Data().As<v8::External>()->Value(kExternalTag));
    V8Runtime& rt = *data->runtime;
    v8::HandleScope scope(rt.isolate_);
    const int count = info.Length();
    jsi::Value stackArgs[8];
    std::vector<jsi::Value> heapArgs;
    jsi::Value* args = stackArgs;
    if (count > 8) {
      heapArgs.resize(count);
      args = heapArgs.data();
    }
    for (int i = 0; i < count; i++)
      args[i] = rt.toJsi(info[i]);
    jsi::Value thisValue = rt.toJsi(info.This());
    try {
      jsi::Value result = data->function(rt, thisValue, args, count);
      info.GetReturnValue().Set(rt.local(result));
    } catch (...) {
      rt.throwIntoJs(std::current_exception());
    }
  }

  static HostObjectData* hostObjectData(v8::Local<v8::Object> holder) {
    return static_cast<HostObjectData*>(
        holder->GetAlignedPointerFromInternalField(0, kHostObjectTag));
  }

  static v8::Intercepted hostObjectGetName(
      v8::Local<v8::Value> name,
      const v8::PropertyCallbackInfo<v8::Value>& info) {
    HostObjectData* data = hostObjectData(info.HolderV2());
    V8Runtime& rt = *data->runtime;
    v8::HandleScope scope(rt.isolate_);
    try {
      jsi::Value result =
          data->object->get(rt, make<jsi::PropNameID>(rt.pointer(name)));
      info.GetReturnValue().Set(rt.local(result));
    } catch (...) {
      rt.throwIntoJs(std::current_exception());
    }
    return v8::Intercepted::kYes;
  }

  static v8::Intercepted hostObjectSetName(
      v8::Local<v8::Value> name,
      v8::Local<v8::Value> value,
      const v8::PropertyCallbackInfo<void>& info) {
    HostObjectData* data = hostObjectData(info.HolderV2());
    V8Runtime& rt = *data->runtime;
    v8::HandleScope scope(rt.isolate_);
    try {
      data->object->set(
          rt, make<jsi::PropNameID>(rt.pointer(name)), rt.toJsi(value));
    } catch (...) {
      rt.throwIntoJs(std::current_exception());
    }
    return v8::Intercepted::kYes;
  }

  // V8 asks a prototype's interceptor for attributes when a property is set
  // on an object that inherits from a host object, and without a query
  // callback it calls the getter. React Native's TurboModule::get caches each
  // method by setting it on a plain object whose prototype is the module's
  // host object, so the getter would run again from inside itself, forever.
  // While the runtime is setting a property for C++ the host object reports
  // nothing, and the property lands on the receiver as it does on Hermes.
  static v8::Intercepted hostObjectQueryName(
      v8::Local<v8::Value> name,
      const v8::PropertyCallbackInfo<v8::Integer>& info) {
    HostObjectData* data = hostObjectData(info.HolderV2());
    V8Runtime& rt = *data->runtime;
    if (rt.settingDepth_ > 0) {
      return v8::Intercepted::kNo;
    }
    v8::HandleScope scope(rt.isolate_);
    try {
      jsi::Value result =
          data->object->get(rt, make<jsi::PropNameID>(rt.pointer(name)));
      if (result.isUndefined()) {
        return v8::Intercepted::kNo;
      }
      info.GetReturnValue().Set(static_cast<int32_t>(v8::None));
    } catch (...) {
      rt.throwIntoJs(std::current_exception());
    }
    return v8::Intercepted::kYes;
  }
  static v8::Intercepted hostObjectQuery(
      v8::Local<v8::Name> name,
      const v8::PropertyCallbackInfo<v8::Integer>& info) {
    return hostObjectQueryName(name, info);
  }
  static v8::Intercepted hostObjectQueryIndex(
      uint32_t index,
      const v8::PropertyCallbackInfo<v8::Integer>& info) {
    v8::Isolate* isolate = info.GetIsolate();
    v8::Local<v8::String> name = v8::Integer::NewFromUnsigned(isolate, index)
                                     ->ToString(isolate->GetCurrentContext())
                                     .ToLocalChecked();
    return hostObjectQueryName(name, info);
  }

  static v8::Intercepted hostObjectGet(
      v8::Local<v8::Name> name,
      const v8::PropertyCallbackInfo<v8::Value>& info) {
    return hostObjectGetName(name, info);
  }
  static v8::Intercepted hostObjectSet(
      v8::Local<v8::Name> name,
      v8::Local<v8::Value> value,
      const v8::PropertyCallbackInfo<void>& info) {
    return hostObjectSetName(name, value, info);
  }
  static v8::Intercepted hostObjectGetIndex(
      uint32_t index,
      const v8::PropertyCallbackInfo<v8::Value>& info) {
    v8::Isolate* isolate = info.GetIsolate();
    v8::Local<v8::String> name = v8::Integer::NewFromUnsigned(isolate, index)
                                     ->ToString(isolate->GetCurrentContext())
                                     .ToLocalChecked();
    return hostObjectGetName(name, info);
  }
  static v8::Intercepted hostObjectSetIndex(
      uint32_t index,
      v8::Local<v8::Value> value,
      const v8::PropertyCallbackInfo<void>& info) {
    v8::Isolate* isolate = info.GetIsolate();
    v8::Local<v8::String> name = v8::Integer::NewFromUnsigned(isolate, index)
                                     ->ToString(isolate->GetCurrentContext())
                                     .ToLocalChecked();
    return hostObjectSetName(name, value, info);
  }

  static void hostObjectEnumerate(
      const v8::PropertyCallbackInfo<v8::Array>& info) {
    HostObjectData* data = hostObjectData(info.HolderV2());
    V8Runtime& rt = *data->runtime;
    v8::HandleScope scope(rt.isolate_);
    try {
      std::vector<jsi::PropNameID> names = data->object->getPropertyNames(rt);
      v8::Local<v8::Array> result =
          v8::Array::New(rt.isolate_, static_cast<int>(names.size()));
      v8::Local<v8::Context> context = rt.context();
      for (uint32_t i = 0; i < names.size(); i++) {
        result->Set(context, i, rt.local(names[i])).Check();
      }
      info.GetReturnValue().Set(result);
    } catch (...) {
      rt.throwIntoJs(std::current_exception());
    }
  }

  // ---- jsi::Runtime

  jsi::Value evaluateJavaScript(
      const std::shared_ptr<const jsi::Buffer>& buffer,
      const std::string& sourceURL) override {
    Scope scope(*this);
    v8::TryCatch tc(isolate_);
    v8::Local<v8::Context> ctx = context();
    v8::Local<v8::String> source = sourceString(buffer, tc);
    v8::ScriptOrigin origin(
        v8::String::NewFromUtf8(isolate_, sourceURL.c_str()).ToLocalChecked());
    const std::optional<CodeCacheFile> cacheFile = codeCacheFileFor(*buffer);
    CodeCacheFile::Contents cache;
    if (cacheFile) {
      cache = cacheFile->read();
    }
    const size_t cacheSize = cache.data ? cache.data->length : 0;
    const auto compileOptions = cache.data
        ? v8::ScriptCompiler::kConsumeCodeCache
        : v8::ScriptCompiler::kNoCompileOptions;
    // The source owns the cached data it is given.
    v8::ScriptCompiler::Source compileSource(
        source, origin, cache.data.release());
    v8::Local<v8::Script> script = check(
        v8::ScriptCompiler::Compile(ctx, &compileSource, compileOptions), tc);
    const v8::ScriptCompiler::CachedData* consumed =
        compileSource.GetCachedData();
    const bool accepted = consumed && !consumed->rejected;
    if (cacheFile) {
      std::fprintf(
          stderr,
          "[v8] code cache %s: %s (%zu bytes)\n",
          cacheFile->path().c_str(),
          !cache.exists  ? "none"
              : accepted ? "accepted"
                         : "rejected",
          cacheSize);
    }
    const int collectionsBeforeRun = majorCollections_;
    v8::Local<v8::Value> result = check(script->Run(ctx), tc);
    // Made after the bundle has run, so the cache also holds the functions
    // compiled during startup.
    if (cacheFile && !accepted) {
      saveCodeCache(
          *cacheFile, script->GetUnboundScript(), collectionsBeforeRun);
    }
    maybeCapturePendingCodeCache();
    markJsActivity();
    return toJsi(result);
  }

  // The code cache of `bundle`, when it is large enough to be worth one.
  // RN_GPUI_V8_CODE_CACHE names an exact file instead of the host's directory.
  std::optional<CodeCacheFile> codeCacheFileFor(
      const jsi::Buffer& bundle) const {
    if (!allowCodeCache_ || bundle.size() <= (1 << 20)) {
      return std::nullopt;
    }
    if (const char* path = codeCacheOverride()) {
      return CodeCacheFile::atPath(path);
    }
    if (codeCacheDirectory_.empty()) {
      return std::nullopt;
    }
    return CodeCacheFile::inDirectory(
        codeCacheDirectory_, bundle.data(), bundle.size());
  }

  static const char* codeCacheOverride() {
    const char* path = std::getenv("RN_GPUI_V8_CODE_CACHE");
    return path && *path ? path : nullptr;
  }

  void capturePendingCodeCache() {
    if (!codeCachePending_ || !codeCacheWriter_) {
      return;
    }
    codeCachePending_ = false;
    codeCacheFlushPending_ = false;
    codeCacheWriter_->capture();
  }

  void maybeCapturePendingCodeCache() {
    if (codeCacheFlushPending_) {
      capturePendingCodeCache();
    }
  }

  void saveCodeCache(
      const CodeCacheFile& file,
      v8::Local<v8::UnboundScript> script,
      int collectionsBeforeRun) {
    // A benchmark may quit right after the bundle has run.
    if (codeCacheOverride()) {
      const std::unique_ptr<v8::ScriptCompiler::CachedData> data(
          v8::ScriptCompiler::CreateCodeCache(script));
      if (data && file.write(*data)) {
        std::fprintf(
            stderr, "[v8] code cache written: %d bytes\n", data->length);
      }
      return;
    }
    codeCachePending_ = false;
    codeCacheFlushPending_ = false;
    codeCacheWriter_.reset();
    codeCacheScript_.Reset(isolate_, script);
    codeCacheCollectionsBeforeRun_ = collectionsBeforeRun;
    codeCachePending_ = true;
    codeCacheFlushPending_ = majorCollections_ - collectionsBeforeRun >=
        kEarlyCodeCacheFlushCollections;
    codeCacheInterruptRequested_ = false;
    codeCacheWriter_ = std::make_unique<CodeCacheWriter>(
        file,
        codeCacheDispatch_,
        [this, collectionsBeforeRun] {
          Scope scope(*this);
          codeCachePending_ = false;
          codeCacheFlushPending_ = false;
          std::unique_ptr<v8::ScriptCompiler::CachedData> data;
          if (majorCollections_ - collectionsBeforeRun <
              kCollectionsUntilBytecodeIsDiscarded) {
            data.reset(v8::ScriptCompiler::CreateCodeCache(
                codeCacheScript_.Get(isolate_)));
          } else {
            std::fprintf(
                stderr,
                "[v8] code cache not saved: startup bytecode was discarded\n");
          }
          codeCacheScript_.Reset();
          return data;
        },
        codeCacheTiming_);
    maybeCapturePendingCodeCache();
  }

  // V8 discards a function's bytecode in the sixth major collection since it
  // last ran (--bytecode-old-age). A cache made after that is missing startup
  // functions, yet V8 would accept it on every later launch.
  static constexpr int kCollectionsUntilBytecodeIsDiscarded = 6;
  // Capture early with two major collections of headroom so an automatic or
  // external-memory GC burst cannot discard startup bytecode before the cache
  // writer timer fires.
  static constexpr int kEarlyCodeCacheFlushCollections =
      kCollectionsUntilBytecodeIsDiscarded - 2;

  v8::Local<v8::String> sourceString(
      const std::shared_ptr<const jsi::Buffer>& buffer,
      v8::TryCatch& tc) {
    const uint8_t* data = buffer->data();
    const size_t size = buffer->size();
    bool ascii = true;
    for (size_t i = 0; i < size; i++) {
      if (data[i] & 0x80) {
        ascii = false;
        break;
      }
    }
    if (ascii && size > 4096) {
      return check(
          v8::String::NewExternalOneByte(
              isolate_, new BufferStringResource(buffer)),
          tc);
    }
    if (!ascii && size > (1 << 20)) {
      std::fprintf(
          stderr,
          "[v8] large script (%zu bytes) contains non-ASCII bytes; falling back to copied UTF-16 source string\n",
          size);
    }
    return check(
        v8::String::NewFromUtf8(
            isolate_,
            reinterpret_cast<const char*>(data),
            v8::NewStringType::kNormal,
            static_cast<int>(size)),
        tc);
  }

  std::shared_ptr<const jsi::PreparedJavaScript> prepareJavaScript(
      const std::shared_ptr<const jsi::Buffer>& buffer,
      std::string sourceURL) override {
    auto prepared = std::make_shared<PreparedScript>();
    prepared->buffer = buffer;
    prepared->sourceURL = std::move(sourceURL);
    return prepared;
  }

  jsi::Value evaluatePreparedJavaScript(
      const std::shared_ptr<const jsi::PreparedJavaScript>& js) override {
    auto prepared = std::static_pointer_cast<const PreparedScript>(js);
    return evaluateJavaScript(prepared->buffer, prepared->sourceURL);
  }

  void queueMicrotask(const jsi::Function& callback) override {
    Scope scope(*this);
    isolate_->EnqueueMicrotask(local(callback).As<v8::Function>());
  }

  bool drainMicrotasks(int /*maxMicrotasksHint*/) override {
    bool runReliefInline = false;
    {
      Scope scope(*this);
      freeReleasedValues();
      // Foreground tasks the platform posted (GC finalization, compile jobs)
      // run here, between JS tasks, since there is no other loop to run them.
      for (int i = 0;
           i < 4 && v8::platform::PumpMessageLoop(platform_, isolate_);
           i++) {
      }
      isolate_->PerformMicrotaskCheckpoint();
      maybeCapturePendingCodeCache();
      noteDrainActivity();
      runReliefInline = maybeScheduleMallocRelief(/*force=*/false);
    }
    if (runReliefInline) {
      mallocRelief_->run(/*force=*/false);
    }
    return true;
  }

  jsi::Object global() override {
    Scope scope(*this);
    return make<jsi::Object>(pointer(context()->Global()));
  }

  std::string description() override {
    return std::string("V8 ") + v8::V8::GetVersion();
  }

  bool isInspectable() override {
    return inspectable_;
  }

  void setRuntimeDataImpl(
      const jsi::UUID& uuid,
      const void* data,
      void (*deleter)(const void* data)) override {
    std::pair<const void*, void (*)(const void*)> previous{nullptr, nullptr};
    {
      std::lock_guard<std::mutex> lock(runtimeDataMutex_);
      auto it = runtimeData_.find(uuid);
      if (it != runtimeData_.end()) {
        previous = it->second;
        it->second = {data, deleter};
      } else {
        runtimeData_.emplace(uuid, std::make_pair(data, deleter));
      }
    }
    if (previous.second != nullptr) {
      previous.second(previous.first);
    }
  }

  const void* getRuntimeDataImpl(const jsi::UUID& uuid) override {
    std::lock_guard<std::mutex> lock(runtimeDataMutex_);
    auto it = runtimeData_.find(uuid);
    return it != runtimeData_.end() ? it->second.first : nullptr;
  }

  PointerValue* clone(const PointerValue* pv) {
    if (!pv)
      return nullptr;
    Scope scope(*this);
    return pointer(static_cast<const V8PointerValue*>(pv)->get());
  }
  PointerValue* cloneSymbol(const PointerValue* pv) override {
    return clone(pv);
  }
  PointerValue* cloneBigInt(const PointerValue* pv) override {
    return clone(pv);
  }
  PointerValue* cloneString(const PointerValue* pv) override {
    return clone(pv);
  }
  PointerValue* cloneObject(const PointerValue* pv) override {
    return clone(pv);
  }
  PointerValue* clonePropNameID(const PointerValue* pv) override {
    return clone(pv);
  }

  jsi::PropNameID createPropNameIDFromAscii(const char* str, size_t length)
      override {
    Scope scope(*this);
    return make<jsi::PropNameID>(
        pointer(v8::String::NewFromOneByte(
                    isolate_,
                    reinterpret_cast<const uint8_t*>(str),
                    v8::NewStringType::kInternalized,
                    static_cast<int>(length))
                    .ToLocalChecked()));
  }
  jsi::PropNameID createPropNameIDFromUtf8(const uint8_t* utf8, size_t length)
      override {
    Scope scope(*this);
    return make<jsi::PropNameID>(
        pointer(v8::String::NewFromUtf8(
                    isolate_,
                    reinterpret_cast<const char*>(utf8),
                    v8::NewStringType::kInternalized,
                    static_cast<int>(length))
                    .ToLocalChecked()));
  }
  jsi::PropNameID createPropNameIDFromUtf16(
      const char16_t* utf16,
      size_t length) override {
    Scope scope(*this);
    return make<jsi::PropNameID>(
        pointer(v8::String::NewFromTwoByte(
                    isolate_,
                    reinterpret_cast<const uint16_t*>(utf16),
                    v8::NewStringType::kInternalized,
                    static_cast<int>(length))
                    .ToLocalChecked()));
  }
  jsi::PropNameID createPropNameIDFromString(const jsi::String& str) override {
    Scope scope(*this);
    return make<jsi::PropNameID>(pointer(
        local(str)->ToString(context()).ToLocalChecked()->InternalizeString(
            isolate_)));
  }
  jsi::PropNameID createPropNameIDFromSymbol(const jsi::Symbol& sym) override {
    Scope scope(*this);
    return make<jsi::PropNameID>(pointer(local(sym)));
  }
  std::string utf8(const jsi::PropNameID& name) override {
    Scope scope(*this);
    v8::Local<v8::Value> v = local(name);
    if (v->IsSymbol()) {
      v8::Local<v8::Value> description =
          v.As<v8::Symbol>()->Description(isolate_);
      return description->IsString() ? utf8(description) : std::string();
    }
    return utf8(v);
  }
  bool compare(const jsi::PropNameID& a, const jsi::PropNameID& b) override {
    Scope scope(*this);
    return local(a)->StrictEquals(local(b));
  }

  std::string symbolToString(const jsi::Symbol& sym) override {
    Scope scope(*this);
    v8::Local<v8::Value> description =
        local(sym).As<v8::Symbol>()->Description(isolate_);
    return "Symbol(" +
        (description->IsString() ? utf8(description) : std::string()) + ")";
  }

  jsi::BigInt createBigIntFromInt64(int64_t value) override {
    Scope scope(*this);
    return make<jsi::BigInt>(pointer(v8::BigInt::New(isolate_, value)));
  }
  jsi::BigInt createBigIntFromUint64(uint64_t value) override {
    Scope scope(*this);
    return make<jsi::BigInt>(
        pointer(v8::BigInt::NewFromUnsigned(isolate_, value)));
  }
  bool bigintIsInt64(const jsi::BigInt& b) override {
    Scope scope(*this);
    bool lossless = false;
    local(b).As<v8::BigInt>()->Int64Value(&lossless);
    return lossless;
  }
  bool bigintIsUint64(const jsi::BigInt& b) override {
    Scope scope(*this);
    bool lossless = false;
    local(b).As<v8::BigInt>()->Uint64Value(&lossless);
    return lossless;
  }
  uint64_t truncate(const jsi::BigInt& b) override {
    Scope scope(*this);
    return local(b).As<v8::BigInt>()->Uint64Value(nullptr);
  }
  jsi::String bigintToString(const jsi::BigInt& b, int radix) override {
    Scope scope(*this);
    v8::TryCatch tc(isolate_);
    v8::Local<v8::Object> wrapper = check(local(b)->ToObject(context()), tc);
    v8::Local<v8::Value> fn =
        check(wrapper->Get(context(), literal("toString")), tc);
    v8::Local<v8::Value> arg = v8::Integer::New(isolate_, radix);
    v8::Local<v8::Value> result =
        check(fn.As<v8::Function>()->Call(context(), local(b), 1, &arg), tc);
    return make<jsi::String>(pointer(result));
  }

  jsi::String createStringFromAscii(const char* str, size_t length) override {
    Scope scope(*this);
    return make<jsi::String>(pointer(v8::String::NewFromOneByte(
                                         isolate_,
                                         reinterpret_cast<const uint8_t*>(str),
                                         v8::NewStringType::kNormal,
                                         static_cast<int>(length))
                                         .ToLocalChecked()));
  }
  jsi::String createStringFromUtf8(const uint8_t* utf8, size_t length)
      override {
    Scope scope(*this);
    return make<jsi::String>(pointer(v8::String::NewFromUtf8(
                                         isolate_,
                                         reinterpret_cast<const char*>(utf8),
                                         v8::NewStringType::kNormal,
                                         static_cast<int>(length))
                                         .ToLocalChecked()));
  }
  jsi::String createStringFromUtf16(const char16_t* utf16, size_t length)
      override {
    Scope scope(*this);
    return make<jsi::String>(
        pointer(v8::String::NewFromTwoByte(
                    isolate_,
                    reinterpret_cast<const uint16_t*>(utf16),
                    v8::NewStringType::kNormal,
                    static_cast<int>(length))
                    .ToLocalChecked()));
  }
  std::string utf8(const jsi::String& str) override {
    Scope scope(*this);
    return utf8(local(str));
  }
  size_t length(const jsi::String& str) override {
    Scope scope(*this);
    return local(str).As<v8::String>()->Length();
  }

  jsi::Value createValueFromJsonUtf8(const uint8_t* json, size_t length)
      override {
    Scope scope(*this);
    v8::TryCatch tc(isolate_);
    v8::Local<v8::String> source = check(
        v8::String::NewFromUtf8(
            isolate_,
            reinterpret_cast<const char*>(json),
            v8::NewStringType::kNormal,
            static_cast<int>(length)),
        tc);
    return toJsi(check(v8::JSON::Parse(context(), source), tc));
  }

  jsi::Object createObject() override {
    Scope scope(*this);
    return make<jsi::Object>(pointer(v8::Object::New(isolate_)));
  }

  jsi::Object createObject(std::shared_ptr<jsi::HostObject> ho) override {
    Scope scope(*this);
    v8::Local<v8::Object> obj = hostObjectTemplate_.Get(isolate_)
                                    ->NewInstance(context())
                                    .ToLocalChecked();
    auto* data = new HostObjectData(this, std::move(ho));
    obj->SetAlignedPointerInInternalField(0, data, kHostObjectTag);
    obj->SetAlignedPointerInInternalField(
        1, &kHostObjectMarker, kHostObjectTag);
    Finalized<HostObjectData>::attach(isolate_, obj, data, finalizedHead_);
    return make<jsi::Object>(pointer(obj));
  }

  bool isHostObject(v8::Local<v8::Object> obj) const {
    return obj->InternalFieldCount() == 2 &&
        obj->GetAlignedPointerFromInternalField(1, kHostObjectTag) ==
        &kHostObjectMarker;
  }

  std::shared_ptr<jsi::HostObject> getHostObject(
      const jsi::Object& o) override {
    Scope scope(*this);
    v8::Local<v8::Object> obj = object(o);
    if (!isHostObject(obj))
      return nullptr;
    return hostObjectData(obj)->object;
  }

  HostFunctionData* hostFunctionData(v8::Local<v8::Object> fn) {
    v8::Local<v8::Value> marker;
    if (!fn->GetPrivate(context(), hostFunctionKey_.Get(isolate_))
             .ToLocal(&marker) ||
        !marker->IsExternal()) {
      return nullptr;
    }
    return static_cast<HostFunctionData*>(
        marker.As<v8::External>()->Value(kExternalTag));
  }

  jsi::HostFunctionType& getHostFunction(const jsi::Function& f) override {
    Scope scope(*this);
    return hostFunctionData(object(f))->function;
  }

  bool hasNativeState(const jsi::Object& o) override {
    Scope scope(*this);
    NativeStateData* data = nativeStateData(object(o));
    return data != nullptr && data->state != nullptr;
  }

  NativeStateData* nativeStateData(v8::Local<v8::Object> obj) {
    v8::Local<v8::Value> value;
    if (!obj->GetPrivate(context(), nativeStateKey_.Get(isolate_))
             .ToLocal(&value) ||
        !value->IsExternal()) {
      return nullptr;
    }
    return static_cast<NativeStateData*>(
        value.As<v8::External>()->Value(kExternalTag));
  }

  NativeStateData* ensureNativeStateData(v8::Local<v8::Object> obj) {
    if (NativeStateData* existing = nativeStateData(obj)) {
      return existing;
    }
    auto* data = new NativeStateData(isolate_, &externalTotals_);
    v8::Maybe<bool> set = obj->SetPrivate(
        context(),
        nativeStateKey_.Get(isolate_),
        v8::External::New(isolate_, data, kExternalTag));
    if (set.IsNothing() || !set.FromJust()) {
      delete data;
      return nullptr;
    }
    Finalized<NativeStateData>::attach(isolate_, obj, data, finalizedHead_);
    return data;
  }

  std::shared_ptr<jsi::NativeState> getNativeState(
      const jsi::Object& o) override {
    Scope scope(*this);
    NativeStateData* data = nativeStateData(object(o));
    return data ? data->state : nullptr;
  }

  void setNativeState(
      const jsi::Object& o,
      std::shared_ptr<jsi::NativeState> state) override {
    Scope scope(*this);
    v8::Local<v8::Object> obj = object(o);
    NativeStateData* existing = nativeStateData(obj);
    if (!existing && !state) {
      return;
    }
    NativeStateData* data = existing ? existing : ensureNativeStateData(obj);
    if (!data) {
      return;
    }
    const bool attached = state != nullptr;
    data->setState(std::move(state));
    maybeCapturePendingCodeCache();
    if (attached) {
      noteNativeStateActivity();
    }
  }

  jsi::Object createObjectWithPrototype(const jsi::Value& prototype) override {
    Scope scope(*this);
    return make<jsi::Object>(pointer(
        v8::Object::New(isolate_, local(prototype), nullptr, nullptr, 0)));
  }

  void setPrototypeOf(const jsi::Object& o, const jsi::Value& prototype)
      override {
    Scope scope(*this);
    v8::TryCatch tc(isolate_);
    check(object(o)->SetPrototypeV2(context(), local(prototype)), tc);
  }

  jsi::Value getPrototypeOf(const jsi::Object& o) override {
    Scope scope(*this);
    return toJsi(object(o)->GetPrototypeV2());
  }

  jsi::Value get(const jsi::Object& o, v8::Local<v8::Value> key) {
    v8::HandleScope scope(isolate_);
    v8::TryCatch tc(isolate_);
    return toJsi(check(object(o)->Get(context(), key), tc));
  }
  jsi::Value getProperty(const jsi::Object& o, const jsi::PropNameID& name)
      override {
    Scope scope(*this);
    return get(o, local(name));
  }
  jsi::Value getProperty(const jsi::Object& o, const jsi::String& name)
      override {
    Scope scope(*this);
    return get(o, local(name));
  }
  jsi::Value getProperty(const jsi::Object& o, const jsi::Value& name)
      override {
    Scope scope(*this);
    return get(o, local(name));
  }

  bool has(const jsi::Object& o, v8::Local<v8::Value> key) {
    v8::TryCatch tc(isolate_);
    v8::Maybe<bool> result = object(o)->Has(context(), key);
    check(result, tc);
    return result.FromJust();
  }
  bool hasProperty(const jsi::Object& o, const jsi::PropNameID& name) override {
    Scope scope(*this);
    return has(o, local(name));
  }
  bool hasProperty(const jsi::Object& o, const jsi::String& name) override {
    Scope scope(*this);
    return has(o, local(name));
  }
  bool hasProperty(const jsi::Object& o, const jsi::Value& name) override {
    Scope scope(*this);
    return has(o, local(name));
  }

  void
  set(const jsi::Object& o, v8::Local<v8::Value> key, const jsi::Value& value) {
    v8::TryCatch tc(isolate_);
    settingDepth_++;
    v8::Maybe<bool> done = object(o)->Set(context(), key, local(value));
    settingDepth_--;
    check(done, tc);
  }
  void setPropertyValue(
      const jsi::Object& o,
      const jsi::PropNameID& name,
      const jsi::Value& value) override {
    Scope scope(*this);
    set(o, local(name), value);
  }
  void setPropertyValue(
      const jsi::Object& o,
      const jsi::String& name,
      const jsi::Value& value) override {
    Scope scope(*this);
    set(o, local(name), value);
  }
  void setPropertyValue(
      const jsi::Object& o,
      const jsi::Value& name,
      const jsi::Value& value) override {
    Scope scope(*this);
    set(o, local(name), value);
  }

  void remove(const jsi::Object& o, v8::Local<v8::Value> key) {
    v8::TryCatch tc(isolate_);
    check(object(o)->Delete(context(), key), tc);
  }
  void deleteProperty(const jsi::Object& o, const jsi::PropNameID& name)
      override {
    Scope scope(*this);
    remove(o, local(name));
  }
  void deleteProperty(const jsi::Object& o, const jsi::String& name) override {
    Scope scope(*this);
    remove(o, local(name));
  }
  void deleteProperty(const jsi::Object& o, const jsi::Value& name) override {
    Scope scope(*this);
    remove(o, local(name));
  }

  bool isArray(const jsi::Object& o) const override {
    Scope scope(*this);
    return local(o)->IsArray();
  }
  bool isArrayBuffer(const jsi::Object& o) const override {
    Scope scope(*this);
    return local(o)->IsArrayBuffer();
  }
  bool isTypedArray(const jsi::Object& o) const override {
    Scope scope(*this);
    return local(o)->IsTypedArray();
  }
  bool isUint8Array(const jsi::Object& o) const override {
    Scope scope(*this);
    return local(o)->IsUint8Array();
  }
  bool isFunction(const jsi::Object& o) const override {
    Scope scope(*this);
    return local(o)->IsFunction();
  }
  bool isHostObject(const jsi::Object& o) const override {
    Scope scope(*this);
    return isHostObject(object(o));
  }
  bool isHostFunction(const jsi::Function& f) const override {
    Scope scope(*this);
    return const_cast<V8Runtime*>(this)->hostFunctionData(object(f)) != nullptr;
  }

  jsi::Array getPropertyNames(const jsi::Object& o) override {
    Scope scope(*this);
    v8::TryCatch tc(isolate_);
    v8::Local<v8::Array> names = check(
        object(o)->GetPropertyNames(
            context(),
            v8::KeyCollectionMode::kIncludePrototypes,
            static_cast<v8::PropertyFilter>(
                v8::ONLY_ENUMERABLE | v8::SKIP_SYMBOLS),
            v8::IndexFilter::kIncludeIndices,
            v8::KeyConversionMode::kConvertToString),
        tc);
    return make<jsi::Object>(pointer(names)).getArray(*this);
  }

  jsi::WeakObject createWeakObject(const jsi::Object& o) override {
    Scope scope(*this);
    auto* pv = pointer(local(o));
    pv->value.SetWeak();
    return make<jsi::WeakObject>(pv);
  }
  jsi::Value lockWeakObject(const jsi::WeakObject& w) override {
    Scope scope(*this);
    auto* pv = static_cast<const V8PointerValue*>(getPointerValue(w));
    if (pv->value.IsEmpty())
      return jsi::Value::undefined();
    return toJsi(pv->get());
  }

  jsi::Array createArray(size_t length) override {
    Scope scope(*this);
    return make<jsi::Object>(
               pointer(v8::Array::New(isolate_, static_cast<int>(length))))
        .getArray(*this);
  }
  jsi::ArrayBuffer createArrayBuffer(
      std::shared_ptr<jsi::MutableBuffer> buffer) override {
    Scope scope(*this);
    void* data = buffer->data();
    size_t size = buffer->size();
    if (size == 0) {
      return make<jsi::Object>(pointer(v8::ArrayBuffer::New(isolate_, 0)))
          .getArrayBuffer(*this);
    }
    auto* keep = new std::shared_ptr<jsi::MutableBuffer>(std::move(buffer));
    std::unique_ptr<v8::BackingStore> store = v8::ArrayBuffer::NewBackingStore(
        data,
        size,
        [](void*, size_t, void* keep) {
          delete static_cast<std::shared_ptr<jsi::MutableBuffer>*>(keep);
        },
        keep);
    return make<jsi::Object>(
               pointer(v8::ArrayBuffer::New(isolate_, std::move(store))))
        .getArrayBuffer(*this);
  }
  size_t size(const jsi::Array& a) override {
    Scope scope(*this);
    return local(a).As<v8::Array>()->Length();
  }
  size_t size(const jsi::ArrayBuffer& b) override {
    Scope scope(*this);
    return local(b).As<v8::ArrayBuffer>()->ByteLength();
  }
  uint8_t* data(const jsi::ArrayBuffer& b) override {
    Scope scope(*this);
    return static_cast<uint8_t*>(local(b).As<v8::ArrayBuffer>()->Data());
  }
  jsi::Value getValueAtIndex(const jsi::Array& a, size_t i) override {
    Scope scope(*this);
    v8::TryCatch tc(isolate_);
    return toJsi(
        check(object(a)->Get(context(), static_cast<uint32_t>(i)), tc));
  }
  void setValueAtIndexImpl(
      const jsi::Array& a,
      size_t i,
      const jsi::Value& value) override {
    Scope scope(*this);
    v8::TryCatch tc(isolate_);
    check(
        object(a)->Set(context(), static_cast<uint32_t>(i), local(value)), tc);
  }

  jsi::Function createFunctionFromHostFunction(
      const jsi::PropNameID& name,
      unsigned int paramCount,
      jsi::HostFunctionType func) override {
    Scope scope(*this);
    auto* data = new HostFunctionData(this, std::move(func));
    v8::Local<v8::External> external =
        v8::External::New(isolate_, data, kExternalTag);
    v8::Local<v8::Function> fn = v8::Function::New(
                                     context(),
                                     &hostFunctionCallback,
                                     external,
                                     static_cast<int>(paramCount))
                                     .ToLocalChecked();
    v8::Local<v8::Value> fnName = local(name);
    if (fnName->IsString())
      fn->SetName(fnName.As<v8::String>());
    fn->SetPrivate(context(), hostFunctionKey_.Get(isolate_), external).Check();
    Finalized<HostFunctionData>::attach(isolate_, fn, data, finalizedHead_);
    return make<jsi::Object>(pointer(fn)).getFunction(*this);
  }

  jsi::Value call(
      const jsi::Function& f,
      const jsi::Value& jsThis,
      const jsi::Value* args,
      size_t count) override {
    Scope scope(*this);
    v8::TryCatch tc(isolate_);
    v8::Local<v8::Value> stackArgs[8];
    std::vector<v8::Local<v8::Value>> heapArgs;
    v8::Local<v8::Value>* argv = stackArgs;
    if (count > 8) {
      heapArgs.resize(count);
      argv = heapArgs.data();
    }
    for (size_t i = 0; i < count; i++)
      argv[i] = local(args[i]);
    v8::Local<v8::Value> result = check(
        local(f).As<v8::Function>()->Call(
            context(), local(jsThis), static_cast<int>(count), argv),
        tc);
    return toJsi(result);
  }

  jsi::Value callAsConstructor(
      const jsi::Function& f,
      const jsi::Value* args,
      size_t count) override {
    Scope scope(*this);
    v8::TryCatch tc(isolate_);
    std::vector<v8::Local<v8::Value>> argv(count);
    for (size_t i = 0; i < count; i++)
      argv[i] = local(args[i]);
    v8::Local<v8::Object> result = check(
        local(f).As<v8::Function>()->NewInstance(
            context(), static_cast<int>(count), argv.data()),
        tc);
    return toJsi(result);
  }

  bool strictEquals(const jsi::Symbol& a, const jsi::Symbol& b) const override {
    Scope scope(*this);
    return local(a)->StrictEquals(local(b));
  }
  bool strictEquals(const jsi::BigInt& a, const jsi::BigInt& b) const override {
    Scope scope(*this);
    return local(a)->StrictEquals(local(b));
  }
  bool strictEquals(const jsi::String& a, const jsi::String& b) const override {
    Scope scope(*this);
    return local(a)->StrictEquals(local(b));
  }
  bool strictEquals(const jsi::Object& a, const jsi::Object& b) const override {
    Scope scope(*this);
    return local(a)->StrictEquals(local(b));
  }

  bool instanceOf(const jsi::Object& o, const jsi::Function& f) override {
    Scope scope(*this);
    v8::TryCatch tc(isolate_);
    v8::Maybe<bool> result = local(o)->InstanceOf(context(), object(f));
    check(result, tc);
    return result.FromJust();
  }

  void setExternalMemoryPressure(const jsi::Object& o, size_t amount) override {
    Scope scope(*this);
    v8::Local<v8::Object> obj = object(o);
    NativeStateData* existing = nativeStateData(obj);
    if (!existing && amount == 0) {
      return;
    }
    NativeStateData* data = existing ? existing : ensureNativeStateData(obj);
    if (!data) {
      return;
    }
    const size_t previous = data->externalBytes();
    data->setExplicitExternalMemory(amount);
    maybeCapturePendingCodeCache();
    if (data->externalBytes() > previous) {
      noteNativeStateActivity();
    }
  }

 private:
  void noteNativeStateActivity() {
    pendingSubstantiveActivity_ = true;
    const auto& state = idleState_;
    if (state && !state->dirty.load(std::memory_order_relaxed)) {
      markJsActivity();
    }
  }

  void noteDrainActivity() {
    const bool hadNativeActivity = pendingSubstantiveActivity_;
    pendingSubstantiveActivity_ = false;

    v8::HeapStatistics stats{};
    isolate_->GetHeapStatistics(&stats);
    const uint64_t allocated = stats.total_allocated_bytes();
    const uint64_t turnAllocated = allocated >= lastDrainAllocatedBytes_
        ? (allocated - lastDrainAllocatedBytes_)
        : 0;
    lastDrainAllocatedBytes_ = allocated;

    if (hadNativeActivity || turnAllocated >= kMinSubstantiveDrainAllocBytes) {
      markJsActivity();
      return;
    }

    const auto& state = idleState_;
    if (!state || state->dirty.load(std::memory_order_relaxed) ||
        state->idleCompactionPending.load(std::memory_order_relaxed)) {
      return;
    }
    const size_t currentFootprint = saturatingAdd(
        stats.used_heap_size(),
        externalTotals_.trackedBytes.load(std::memory_order_relaxed));
    if (currentFootprint >=
        saturatingAdd(lastCompactedFootprintBytes_, kIdleWakeupGrowthBytes)) {
      markJsActivity();
    }
  }

  void updateLastCompactedFootprint() {
    v8::HeapStatistics stats{};
    isolate_->GetHeapStatistics(&stats);
    lastCompactedFootprintBytes_ = saturatingAdd(
        stats.used_heap_size(),
        externalTotals_.trackedBytes.load(std::memory_order_relaxed));
  }

  void armMallocReliefAfterNextMajorGc() {
    mallocReliefPending_ = true;
    mallocReliefTargetGc_ = totalMajorCollections_ + 1;
  }

  // Must be called while holding `Scope` right after `PumpMessageLoop`.
  // Returns true only if relief should run inline after leaving `Scope`.
  bool maybeScheduleMallocRelief(bool force) {
    if (totalMajorCollections_ != lastObservedMajorGc_) {
      lastObservedMajorGc_ = totalMajorCollections_;
      updateLastCompactedFootprint();
    }

    const bool compactionDone =
        mallocReliefPending_ && totalMajorCollections_ >= mallocReliefTargetGc_;
    const bool freedEnoughExternal =
        externalTotals_.freedSinceRelief >= kMallocReliefFreedExternalBytes;

    if (!force && !compactionDone && !freedEnoughExternal) {
      return false;
    }

    if (compactionDone || force) {
      mallocReliefPending_ = false;
    }
    externalTotals_.freedSinceRelief = 0;

    const auto& state = idleState_;
    if (state) {
      if (force) {
        state->mallocReliefForce.store(true, std::memory_order_relaxed);
      }
      if (!state->mallocReliefRequested.exchange(
              true, std::memory_order_acq_rel)) {
        std::lock_guard<std::mutex> lock(state->mutex);
        state->cv.notify_one();
      }
      return false;
    }
    return true;
  }

  struct IdleCompactionState {
    std::mutex mutex;
    std::condition_variable cv;
    bool alive = true;
    std::function<void(std::function<void()>)> dispatch;
    int64_t idleDelayMs = 15000;
    ActivePressureConfig activePressure;
    std::shared_ptr<MallocReliefState> mallocRelief;
    std::atomic<bool> dirty{false};
    std::atomic<bool> pumpScheduled{false};
    std::atomic<bool> activeCheckPending{false};
    std::atomic<bool> idleCompactionPending{false};
    std::atomic<bool> mallocReliefRequested{false};
    std::atomic<bool> mallocReliefForce{false};
    std::atomic<int64_t> lastActivityMs{0};
    // Serializes runtime callbacks against ~V8Runtime() teardown without ever
    // holding `mutex` across V8 calls.
    std::mutex callbackMutex;
    V8Runtime* runtime = nullptr;
  };

  static void idleWatchdogLoop(
      const std::shared_ptr<IdleCompactionState>& state) {
    auto drainMallocRelief = [&](std::unique_lock<std::mutex>& lock) {
      if (!state->mallocReliefRequested.exchange(
              false, std::memory_order_acq_rel)) {
        return false;
      }
      const bool force =
          state->mallocReliefForce.exchange(false, std::memory_order_acq_rel);
      auto relief = state->mallocRelief;
      lock.unlock();
      if (relief) {
        relief->run(force);
      }
      lock.lock();
      return true;
    };

    for (;;) {
      std::function<void(std::function<void()>)> dispatch;
      {
        std::unique_lock<std::mutex> lock(state->mutex);
        state->cv.wait(lock, [&] {
          return !state->alive ||
              state->dirty.load(std::memory_order_acquire) ||
              state->mallocReliefRequested.load(std::memory_order_acquire);
        });
        if (!state->alive) {
          return;
        }
        if (drainMallocRelief(lock)) {
          continue;
        }
        int64_t lastActiveCheckMs = steadyNowMs();
        const int64_t activeIntervalMs = state->activePressure.checkIntervalMs;
        while (state->alive && state->dirty.load(std::memory_order_acquire)) {
          if (drainMallocRelief(lock)) {
            continue;
          }
          const int64_t last =
              state->lastActivityMs.load(std::memory_order_relaxed);
          const int64_t now = steadyNowMs();
          const int64_t idleRemaining = (last + state->idleDelayMs) - now;
          if (idleRemaining <= 0) {
            break;
          }
          int64_t waitMs = idleRemaining;
          if (activeIntervalMs > 0) {
            const int64_t activeRemaining =
                (lastActiveCheckMs + activeIntervalMs) - now;
            if (activeRemaining <= 0) {
              lastActiveCheckMs = now;
              if (!state->activeCheckPending.exchange(
                      true, std::memory_order_acq_rel)) {
                auto activeDispatch = state->dispatch;
                lock.unlock();
                if (activeDispatch) {
                  std::weak_ptr<IdleCompactionState> weak = state;
                  activeDispatch([weak] {
                    auto locked = weak.lock();
                    if (!locked) {
                      return;
                    }
                    locked->activeCheckPending.store(
                        false, std::memory_order_release);
                    std::lock_guard<std::mutex> runLock(locked->callbackMutex);
                    if (locked->runtime == nullptr) {
                      return;
                    }
                    locked->runtime->checkActiveHeapPressure();
                  });
                } else {
                  state->activeCheckPending.store(
                      false, std::memory_order_release);
                }
                lock.lock();
              }
              continue;
            }
            if (activeRemaining < waitMs) {
              waitMs = activeRemaining;
            }
          }
          const auto timeout = std::chrono::milliseconds(waitMs);
          state->cv.wait_for(lock, timeout, [&] {
            return !state->alive ||
                state->mallocReliefRequested.load(std::memory_order_acquire);
          });
        }
        if (!state->alive) {
          return;
        }
        if (drainMallocRelief(lock)) {
          continue;
        }
        if (!state->dirty.load(std::memory_order_acquire)) {
          continue;
        }
        state->idleCompactionPending.store(true, std::memory_order_release);
        state->dirty.store(false, std::memory_order_release);
        dispatch = state->dispatch;
      }
      if (!dispatch) {
        state->idleCompactionPending.store(false, std::memory_order_release);
        return;
      }
      std::weak_ptr<IdleCompactionState> weak = state;
      dispatch([weak] {
        auto locked = weak.lock();
        if (!locked) {
          return;
        }
        locked->idleCompactionPending.store(false, std::memory_order_release);
        std::lock_guard<std::mutex> runLock(locked->callbackMutex);
        if (locked->runtime == nullptr ||
            locked->dirty.load(std::memory_order_acquire)) {
          return;
        }
        locked->runtime->notifyMemoryPressure(/*critical=*/false);
      });
    }
  }

  bool allowCodeCache_ = true;
  bool inspectable_ = true;
  v8::Platform* platform_;
  std::unique_ptr<v8::ArrayBuffer::Allocator> allocator_;
  v8::Isolate* isolate_;
  std::shared_ptr<ReleaseQueue> releases_ = std::make_shared<ReleaseQueue>();
  std::mutex runtimeDataMutex_;
  std::unordered_map<
      jsi::UUID,
      std::pair<const void*, void (*)(const void*)>,
      jsi::UUID::Hash>
      runtimeData_;
  // Nonzero while set() runs; see hostObjectQueryName.
  int settingDepth_ = 0;
  v8::Global<v8::Context> context_;
  v8::Global<v8::Private> hostFunctionKey_;
  v8::Global<v8::Private> nativeStateKey_;
  v8::Global<v8::ObjectTemplate> hostObjectTemplate_;
  ExternalMemoryTotals externalTotals_;
  std::shared_ptr<MallocReliefState> mallocRelief_ =
      std::make_shared<MallocReliefState>();
  FinalizedNode* finalizedHead_ = nullptr;
  std::function<void(v8::Isolate*, v8::Local<v8::Context>)> beforeDisposeHook_;
  std::shared_ptr<V8InterruptHandle::State> interruptState_;
  std::shared_ptr<V8InterruptHandle> interruptHandle_;
  ActivePressurePolicy activePressurePolicy_;
  std::shared_ptr<IdleCompactionState> idleState_;
  std::thread idleThread_;
  std::filesystem::path codeCacheDirectory_;
  std::function<void(std::function<void()>)> codeCacheDispatch_;
  CodeCacheTiming codeCacheTiming_;
  v8::Global<v8::UnboundScript> codeCacheScript_;
  std::unique_ptr<CodeCacheWriter> codeCacheWriter_;
  int codeCacheCollectionsBeforeRun_ = 0;
  bool codeCachePending_ = false;
  bool codeCacheFlushPending_ = false;
  bool codeCacheInterruptRequested_ = false;
  int majorCollections_ = 0;
  uint64_t totalMajorCollections_ = 0;
  uint64_t lastObservedMajorGc_ = 0;
  uint64_t mallocReliefTargetGc_ = 0;
  bool mallocReliefPending_ = false;
  bool pendingSubstantiveActivity_ = false;
  uint64_t lastDrainAllocatedBytes_ = 0;
  size_t lastCompactedFootprintBytes_ = 0;
};

} // namespace

std::unique_ptr<jsi::Runtime> makeV8Runtime(const V8RuntimeOptions& options) {
  return std::make_unique<V8Runtime>(options);
}

std::unique_ptr<jsi::Runtime> makeV8SecondaryRuntime(
    bool enableMicrotaskQueue) {
  return makeV8Runtime({
      .maxOldGenerationBytes = kSecondaryMaxOldGenerationBytes,
      .maxYoungGenerationBytes = kSecondaryMaxYoungGenerationBytes,
      .explicitMicrotasks = enableMicrotaskQueue,
      .allowCodeCache = false,
      .inspectable = false,
      .warnOffThreadRelease = false,
  });
}

const char* v8Version() {
  return v8::V8::GetVersion();
}

void withV8Scope(
    jsi::Runtime& runtime,
    const std::function<void(v8::Isolate*, v8::Local<v8::Context>)>& fn) {
  static_cast<V8Runtime&>(runtime).runWithScope(fn);
}

v8::Local<v8::Value> toV8Local(jsi::Runtime& runtime, const jsi::Value& value) {
  return static_cast<V8Runtime&>(runtime).local(value);
}

void setBeforeDisposeHook(
    jsi::Runtime& runtime,
    std::function<void(v8::Isolate*, v8::Local<v8::Context>)> hook) {
  static_cast<V8Runtime&>(runtime).setBeforeDisposeHook(std::move(hook));
}

void setForegroundTaskHook(jsi::Runtime& runtime, std::function<void()> hook) {
  static_cast<V8Runtime&>(runtime).setForegroundTaskHook(std::move(hook));
}

bool isV8LockedByCurrentThread(jsi::Runtime& runtime) {
  return static_cast<V8Runtime&>(runtime).isLockedByCurrentThread();
}

std::shared_ptr<V8InterruptHandle> getV8InterruptHandle(jsi::Runtime& runtime) {
  return static_cast<V8Runtime&>(runtime).interruptHandle();
}

void notifyMemoryPressure(jsi::Runtime& runtime, bool critical) {
  static_cast<V8Runtime&>(runtime).notifyMemoryPressure(critical);
}

size_t trackedExternalMemoryBytes(jsi::Runtime& runtime) {
  return static_cast<V8Runtime&>(runtime).trackedExternalMemoryBytes();
}

uint64_t mallocPressureReliefCount(jsi::Runtime& runtime) {
  return static_cast<V8Runtime&>(runtime).mallocPressureReliefCount();
}

ActivePressurePolicy::ActivePressurePolicy(ActivePressureConfig config)
    : config_(config) {}

bool ActivePressurePolicy::shouldNotify(
    const ActiveHeapSample& sample,
    int64_t nowMs) {
  if (lastNotificationMs_ >= 0 &&
      (nowMs - lastNotificationMs_) < config_.cooldownMs) {
    return false;
  }
  const bool bloated = sample.totalHeapSize > config_.minCommittedBytes &&
      sample.totalHeapSize > sample.usedHeapSize &&
      (sample.totalHeapSize - sample.usedHeapSize) > (sample.usedHeapSize / 2);
  const size_t combinedPhysical =
      saturatingAdd(sample.totalPhysicalSize, sample.externalMemory);
  const bool highPhysical = combinedPhysical > config_.physicalPressureBytes;
  const bool highExternal = config_.externalPressureBytes > 0 &&
      sample.externalMemory > config_.externalPressureBytes;
  if (!bloated && !highPhysical && !highExternal) {
    return false;
  }
  lastNotificationMs_ = nowMs;
  return true;
}

void ActivePressurePolicy::recordNotification(int64_t nowMs) {
  lastNotificationMs_ = nowMs;
}

void enableIdleCompaction(
    jsi::Runtime& runtime,
    std::function<void(std::function<void()>)> dispatch,
    int64_t idleDelayMs,
    ActivePressureConfig activePressure) {
  static_cast<V8Runtime&>(runtime).enableIdleCompaction(
      std::move(dispatch), idleDelayMs, activePressure);
}

void enableCodeCache(
    jsi::Runtime& runtime,
    std::filesystem::path directory,
    std::function<void(std::function<void()>)> dispatch,
    CodeCacheTiming timing) {
  static_cast<V8Runtime&>(runtime).enableCodeCache(
      std::move(directory), std::move(dispatch), timing);
}

} // namespace rngpui::v8engine
