// Core has no built-in JS engine: an engine is an installed package that
// registers itself here.
#pragma once

#include <react/featureflags/ReactNativeFeatureFlagsOverridesOSSStable.h>

#include <jsi/jsi.h>

#include <atomic>
#include <functional>
#include <memory>
#include <optional>
#include <stdexcept>
#include <string>
#include <string_view>
#include <utility>
#include <vector>

namespace facebook::react {
class CallInvoker;
class JSRuntimeFactory;
class TurboModule;
} // namespace facebook::react

namespace rngpui {
// Set by core when the renderer provides a frame source for the backend.
inline std::atomic<bool>& sharedAnimatedBackend() {
  static std::atomic<bool> enabled{false};
  return enabled;
}

class GpuiFeatureFlagsOverrides
    : public facebook::react::ReactNativeFeatureFlagsOverridesOSSStable {
 public:
  // React Native's C++ AnimatedModule queues operations until
  // finishOperationBatch(). GPUI is neither Android nor iOS, so RN's JS helper
  // only sends those batch boundaries when this flag is enabled.
  bool cxxNativeAnimatedEnabled() override {
    return true;
  }

  // Pressability's onHoverIn/onHoverOut ride on pointer enter and leave, which
  // GPUI delivers. The mouse-event path it otherwise takes is for web.
  bool shouldPressibilityUseW3CPointerEventsForHover() override {
    return true;
  }

  // Events without a priority of their own, such as onLayout, render at
  // default priority instead of synchronously. A live resize fires them every
  // frame, and as sync work they keep React committing until it trips its
  // nested update limit.
  bool fixMappingOfEventPrioritiesBetweenFabricAndReact() override {
    return true;
  }

  // `ref.focus()` and `ref.blur()` on a View send a command to the host
  // instead of doing nothing, as `HTMLElement.focus()` moves focus.
  bool enableImperativeFocus() override {
    return true;
  }

  // The shared animation backend needs a platform frame source: only the Loom
  // renderer provides one.
  bool useSharedAnimatedBackend() override {
    return sharedAnimatedBackend().load(std::memory_order_acquire);
  }
};

struct GpuiJsEngineInfo {
  std::string name;
  std::string version;
};

struct WorkletRuntimeOptions {
  // When true, microtasks queue until `drainMicrotasks()` is called (used by
  // UI and event-loop worklet runtimes). When false, the engine may drain
  // microtasks automatically when script execution returns.
  bool enableMicrotaskQueue = true;
};

// Every capability an engine may provide. Only `info` and `makeRuntimeFactory`
// are required; core checks the optional members before use.
struct GpuiJsEngine {
  GpuiJsEngineInfo info;

  // Required. Creates the factory ReactHost uses for every (re)load.
  std::function<std::shared_ptr<facebook::react::JSRuntimeFactory>()>
      makeRuntimeFactory;

  // Optional. Creates a lightweight secondary `jsi::Runtime` for worklets
  // (such as `react-native-worklets`), sharing the engine's process-wide
  // platform without inspector, code cache, or full main-bundle heap sizing.
  // When unset, callers fall back to their own runtime creation.
  std::function<std::unique_ptr<facebook::jsi::Runtime>(
      const WorkletRuntimeOptions&)>
      makeWorkletRuntime;

  // Optional. Loading stock Node-API `.node` addons. Creating a napi_env for a
  // runtime and loading a shared library into it are VM-specific, so the
  // engine supplies a loader; everything else (path resolution, the cache,
  // error messages) is core's. When missing, `_requireNodeLibrary` still
  // exists and throws an error naming the engine.
  struct NodeAddons {
    // Called once per runtime, on the JS thread, before the app bundle runs.
    // `jsInvoker` schedules work on that same JS thread. Returns a function
    // that loads the addon at an absolute path and returns its exports, or
    // throws a jsi::JSError with a readable message.
    std::function<std::function<facebook::jsi::Value(
        facebook::jsi::Runtime&,
        const std::string& absolutePath)>(
        std::shared_ptr<facebook::react::CallInvoker> jsInvoker)>
        makeLoader;
  };
  std::optional<NodeAddons> nodeAddons;

  // Optional. Returns the feature-flag overrides core installs. An engine that
  // needs flags of its own derives from GpuiFeatureFlagsOverrides and
  // overrides only those flags, so core's survive. When unset, core installs
  // GpuiFeatureFlagsOverrides itself.
  std::function<std::unique_ptr<
      facebook::react::ReactNativeFeatureFlagsOverridesOSSStable>()>
      makeFeatureFlagsOverrides;

  // Optional. Hints the JS engine to compact and reclaim slack memory. Always
  // invoked on the JS thread when the app backgrounds, a surface stops, or OS
  // memory pressure fires.
  std::function<void(facebook::jsi::Runtime&, bool critical)> onMemoryPressure;

  // Optional. Names the app's own directory for compiled code the engine can
  // rebuild, such as V8's code cache. Called at most once, before
  // makeRuntimeFactory; never called when the app turned the cache off. The
  // directory may not exist yet, and the engine must run without it.
  std::function<void(const std::string& directory)> setCodeCacheDirectory;

  // Optional. Direct CDP session transport backed by the engine's native
  // inspector (e.g. v8_inspector::V8Inspector). Lazily initialized on first
  // connect and torn down when the last session disconnects so runtime cost
  // is zero when off.
  struct CdpInspector {
    using SessionId = uint64_t;
    using SendToClientFn = std::function<void(std::string_view utf8Json)>;
    using OnDetachedFn = std::function<void()>;

    // Opens a CDP session on the active runtime; returns 0 if no runtime is
    // active.
    std::function<SessionId(SendToClientFn onMessage, OnDetachedFn onDetached)>
        connect;
    // Dispatches a raw CDP JSON command to the session (thread-safe; uses
    // RequestInterrupt on V8 so Debugger.pause breaks into tight JS loops).
    std::function<void(SessionId sessionId, std::string utf8Json)> sendMessage;
    // Closes a session; tears down underlying inspector state when the last
    // session closes.
    std::function<void(SessionId sessionId)> disconnect;
    // Optional. Detaches all active sessions and exits any debugger pause loop
    // before ReactHost tears down the JS thread (e.g. on Reload while paused).
    std::function<void()> detachAll;
  };
  std::optional<CdpInspector> cdpInspector;

  // Optional. Standalone JS sampling CPU profiler (independent of active CDP
  // sessions).
  struct CpuProfiler {
    // Starts a named sampling profile at `samplingIntervalUs` (e.g. 100us).
    // Returns false if no runtime is active.
    std::function<bool(std::string title, int samplingIntervalUs)> start;
    // Stops `title` and invokes `onDone(cpuProfileJson)` (empty string on
    // error/reload).
    std::function<
        void(std::string title, std::function<void(std::string)> onDone)>
        stop;
  };
  std::optional<CpuProfiler> cpuProfiler;
};

// Called by engine packages from their registration function. Throws
// std::invalid_argument for an empty name, a duplicate name, or a missing
// runtime factory.
void registerJsEngine(GpuiJsEngine engine);

// Used by core. Throws std::runtime_error when no engine is registered, when
// several are registered and none was selected, or when the selected name is
// not registered.
const GpuiJsEngine& activeJsEngine();

std::vector<GpuiJsEngineInfo> registeredJsEngines();

// Chooses the engine for this run, before the host starts. An empty name
// returns to the default: the only registered engine, or an error when several
// are registered.
void selectJsEngine(std::string_view name);

} // namespace rngpui
