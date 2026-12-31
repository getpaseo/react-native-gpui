#include "GpuiJsEngine.h"
#include "V8InspectorHost.h"
#include "V8Runtime.h"
#include "V8RuntimeInternal.h"
#include "V8RuntimeTargetDelegate.h"

#include <cxxreact/MessageQueueThread.h>
#include <react/runtime/JSRuntimeFactory.h>

#include <atomic>
#include <cstdio>
#include <memory>
#include <mutex>
#include <string>
#include <unordered_map>
#include <utility>

namespace {

struct ActiveV8HostRegistry {
  std::mutex mutex;
  std::weak_ptr<rngpui::v8engine::V8InspectorHost> activeHost;
  std::unordered_map<
      uint64_t,
      std::pair<std::weak_ptr<rngpui::v8engine::V8InspectorHost>, uint64_t>>
      directSessions;
  std::atomic<uint64_t> nextSessionId{1};
};

class V8JSRuntime final : public facebook::react::JSRuntime {
 public:
  V8JSRuntime(
      std::unique_ptr<facebook::jsi::Runtime> runtime,
      std::shared_ptr<rngpui::v8engine::V8InspectorHost> inspectorHost,
      std::unique_ptr<rngpui::v8engine::V8RuntimeTargetDelegate> targetDelegate)
      : runtime_(std::move(runtime)),
        inspectorHost_(std::move(inspectorHost)),
        targetDelegate_(std::move(targetDelegate)) {}

  facebook::jsi::Runtime& getRuntime() noexcept override {
    return *runtime_;
  }

  facebook::react::jsinspector_modern::RuntimeTargetDelegate&
  getRuntimeTargetDelegate() override {
    return *targetDelegate_;
  }

 private:
  // Members destroy in reverse order: targetDelegate_ -> inspectorHost_ ->
  // runtime_, ensuring V8Inspector and CpuProfiler tear down before isolate
  // disposal.
  std::unique_ptr<facebook::jsi::Runtime> runtime_;
  std::shared_ptr<rngpui::v8engine::V8InspectorHost> inspectorHost_;
  std::unique_ptr<rngpui::v8engine::V8RuntimeTargetDelegate> targetDelegate_;
};

class V8RuntimeFactory final : public facebook::react::JSRuntimeFactory {
 public:
  V8RuntimeFactory(
      std::string codeCacheDirectory,
      std::shared_ptr<ActiveV8HostRegistry> hostRegistry)
      : codeCacheDirectory_(std::move(codeCacheDirectory)),
        hostRegistry_(std::move(hostRegistry)) {}

  std::unique_ptr<facebook::react::JSRuntime> createJSRuntime(
      std::shared_ptr<facebook::react::MessageQueueThread>
          msgQueueThread) noexcept override {
    // React Native calls this off the JS thread. Create the V8 runtime and
    // lazy inspector host on the JS thread so V8 takes its stack limit on the
    // right thread.
    std::unique_ptr<facebook::jsi::Runtime> runtime;
    std::shared_ptr<rngpui::v8engine::V8InspectorHost> inspectorHost;
    std::unique_ptr<rngpui::v8engine::V8RuntimeTargetDelegate> targetDelegate;
    std::weak_ptr<facebook::react::MessageQueueThread> weakQueue =
        msgQueueThread;
    const auto dispatch = [weakQueue](std::function<void()> task) {
      if (auto queue = weakQueue.lock()) {
        queue->runOnQueue(std::move(task));
      }
    };
    msgQueueThread->runOnQueueSync([&] {
      runtime = rngpui::v8engine::makeV8Runtime();
      rngpui::v8engine::enableIdleCompaction(*runtime, dispatch, 15000);
      if (!codeCacheDirectory_.empty()) {
        rngpui::v8engine::enableCodeCache(
            *runtime, codeCacheDirectory_, dispatch);
      }
      auto registry = hostRegistry_;
      auto hostSlot =
          std::make_shared<std::weak_ptr<rngpui::v8engine::V8InspectorHost>>();
      inspectorHost = rngpui::v8engine::V8InspectorHost::create(
          *runtime, dispatch, [registry, hostSlot]() {
            std::lock_guard<std::mutex> lock(registry->mutex);
            if (!registry->activeHost.owner_before(*hostSlot) &&
                !hostSlot->owner_before(registry->activeHost)) {
              registry->activeHost.reset();
            }
          });
      *hostSlot = inspectorHost;
      {
        std::lock_guard<std::mutex> lock(registry->mutex);
        registry->activeHost = inspectorHost;
      }
      targetDelegate =
          std::make_unique<rngpui::v8engine::V8RuntimeTargetDelegate>(
              inspectorHost);
    });
    std::fprintf(
        stderr, "[v8] initialized V8 %s\n", rngpui::v8engine::v8Version());
    return std::make_unique<V8JSRuntime>(
        std::move(runtime),
        std::move(inspectorHost),
        std::move(targetDelegate));
  }

 private:
  std::string codeCacheDirectory_;
  std::shared_ptr<ActiveV8HostRegistry> hostRegistry_;
};

} // namespace

extern "C" void rn_gpui_register_js_engine_v8() {
  const auto codeCacheDirectory = std::make_shared<std::string>();
  const auto hostRegistry = std::make_shared<ActiveV8HostRegistry>();

  rngpui::GpuiJsEngine::CdpInspector cdpInspector{
      .connect =
          [hostRegistry](
              rngpui::GpuiJsEngine::CdpInspector::SendToClientFn onMessage,
              rngpui::GpuiJsEngine::CdpInspector::OnDetachedFn onDetached)
          -> rngpui::GpuiJsEngine::CdpInspector::SessionId {
        std::shared_ptr<rngpui::v8engine::V8InspectorHost> host;
        {
          std::lock_guard<std::mutex> lock(hostRegistry->mutex);
          host = hostRegistry->activeHost.lock();
        }
        if (!host) {
          return 0;
        }
        const uint64_t outerId =
            hostRegistry->nextSessionId.fetch_add(1, std::memory_order_relaxed);
        auto detached = std::make_shared<bool>(false);
        auto wrappedOnDetached = [hostRegistry,
                                  outerId,
                                  detached,
                                  cb = std::move(onDetached)]() mutable {
          {
            std::lock_guard<std::mutex> lock(hostRegistry->mutex);
            *detached = true;
            hostRegistry->directSessions.erase(outerId);
          }
          if (cb) {
            cb();
          }
        };
        const uint64_t innerId = host->connectDirectSession(
            std::move(onMessage), std::move(wrappedOnDetached));
        if (innerId == 0) {
          return 0;
        }
        {
          std::lock_guard<std::mutex> lock(hostRegistry->mutex);
          if (*detached) {
            return 0;
          }
          hostRegistry->directSessions[outerId] = {host, innerId};
        }
        return outerId;
      },
      .sendMessage =
          [hostRegistry](
              rngpui::GpuiJsEngine::CdpInspector::SessionId sessionId,
              std::string utf8Json) {
            std::shared_ptr<rngpui::v8engine::V8InspectorHost> host;
            uint64_t innerId = 0;
            {
              std::lock_guard<std::mutex> lock(hostRegistry->mutex);
              auto it = hostRegistry->directSessions.find(sessionId);
              if (it == hostRegistry->directSessions.end()) {
                return;
              }
              host = it->second.first.lock();
              innerId = it->second.second;
            }
            if (host) {
              host->sendDirectMessage(innerId, std::move(utf8Json));
            }
          },
      .disconnect =
          [hostRegistry](
              rngpui::GpuiJsEngine::CdpInspector::SessionId sessionId) {
            std::shared_ptr<rngpui::v8engine::V8InspectorHost> host;
            uint64_t innerId = 0;
            {
              std::lock_guard<std::mutex> lock(hostRegistry->mutex);
              auto it = hostRegistry->directSessions.find(sessionId);
              if (it == hostRegistry->directSessions.end()) {
                return;
              }
              host = it->second.first.lock();
              innerId = it->second.second;
              hostRegistry->directSessions.erase(it);
            }
            if (host) {
              host->disconnectDirectSession(innerId);
            }
          },
      .detachAll =
          [hostRegistry]() {
            std::shared_ptr<rngpui::v8engine::V8InspectorHost> host;
            {
              std::lock_guard<std::mutex> lock(hostRegistry->mutex);
              host = hostRegistry->activeHost.lock();
            }
            if (host) {
              host->detachAllDirectSessions();
            }
          },
  };

  rngpui::GpuiJsEngine::CpuProfiler cpuProfiler{
      .start = [hostRegistry](
                   std::string title, int samplingIntervalUs) -> bool {
        std::shared_ptr<rngpui::v8engine::V8InspectorHost> host;
        {
          std::lock_guard<std::mutex> lock(hostRegistry->mutex);
          host = hostRegistry->activeHost.lock();
        }
        if (!host) {
          return false;
        }
        return host->startCpuProfile(std::move(title), samplingIntervalUs);
      },
      .stop =
          [hostRegistry](
              std::string title, std::function<void(std::string)> onDone) {
            std::shared_ptr<rngpui::v8engine::V8InspectorHost> host;
            {
              std::lock_guard<std::mutex> lock(hostRegistry->mutex);
              host = hostRegistry->activeHost.lock();
            }
            if (!host) {
              if (onDone) {
                onDone({});
              }
              return;
            }
            host->stopCpuProfile(std::move(title), std::move(onDone));
          },
  };

  rngpui::GpuiJsEngine engine{
      .info = {.name = "v8", .version = rngpui::v8engine::v8Version()},
      .makeRuntimeFactory =
          [codeCacheDirectory, hostRegistry] {
            return std::make_shared<V8RuntimeFactory>(
                *codeCacheDirectory, hostRegistry);
          },
      .makeSecondaryRuntime =
          [](const rngpui::SecondaryRuntimeOptions& options) {
            return rngpui::v8engine::makeV8SecondaryRuntime(
                options.enableMicrotaskQueue);
          },
      .onMemoryPressure =
          [](facebook::jsi::Runtime& runtime, bool critical) {
            rngpui::v8engine::notifyMemoryPressure(runtime, critical);
          },
      .setCodeCacheDirectory =
          [codeCacheDirectory](const std::string& directory) {
            *codeCacheDirectory = directory;
          },
      .cdpInspector = std::move(cdpInspector),
      .cpuProfiler = std::move(cpuProfiler),
  };
  rngpui::registerJsEngine(std::move(engine));
}
