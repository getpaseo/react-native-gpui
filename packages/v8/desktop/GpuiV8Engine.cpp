#include "GpuiJsEngine.h"
#include "V8Runtime.h"
#include "V8RuntimeInternal.h"
#include "V8RuntimeTargetDelegate.h"

#include <cxxreact/MessageQueueThread.h>
#include <react/runtime/JSRuntimeFactory.h>

#include <cstdio>
#include <memory>
#include <string>
#include <utility>

namespace {

class V8JSRuntime final : public facebook::react::JSRuntime {
 public:
  V8JSRuntime(
      std::unique_ptr<facebook::jsi::Runtime> runtime,
      std::unique_ptr<rngpui::v8engine::V8RuntimeTargetDelegate> targetDelegate)
      : runtime_(std::move(runtime)),
        targetDelegate_(std::move(targetDelegate)) {}

  facebook::jsi::Runtime& getRuntime() noexcept override {
    return *runtime_;
  }

  facebook::react::jsinspector_modern::RuntimeTargetDelegate&
  getRuntimeTargetDelegate() override {
    return *targetDelegate_;
  }

 private:
  // targetDelegate_ is destroyed before runtime_ so V8Inspector tears down
  // before the V8 isolate is disposed.
  std::unique_ptr<facebook::jsi::Runtime> runtime_;
  std::unique_ptr<rngpui::v8engine::V8RuntimeTargetDelegate> targetDelegate_;
};

class V8RuntimeFactory final : public facebook::react::JSRuntimeFactory {
 public:
  explicit V8RuntimeFactory(std::string codeCacheDirectory)
      : codeCacheDirectory_(std::move(codeCacheDirectory)) {}

  std::unique_ptr<facebook::react::JSRuntime> createJSRuntime(
      std::shared_ptr<facebook::react::MessageQueueThread>
          msgQueueThread) noexcept override {
    // React Native calls this off the JS thread. Create both the V8 runtime
    // and V8Inspector on the JS thread so V8 takes its stack limit and
    // initializes inspector state on the right thread.
    std::unique_ptr<facebook::jsi::Runtime> runtime;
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
      targetDelegate =
          std::make_unique<rngpui::v8engine::V8RuntimeTargetDelegate>(*runtime);
    });
    std::fprintf(
        stderr, "[v8] initialized V8 %s\n", rngpui::v8engine::v8Version());
    return std::make_unique<V8JSRuntime>(
        std::move(runtime), std::move(targetDelegate));
  }

 private:
  std::string codeCacheDirectory_;
};

} // namespace

extern "C" void rn_gpui_register_js_engine_v8() {
  const auto codeCacheDirectory = std::make_shared<std::string>();
  rngpui::GpuiJsEngine engine{
      .info = {.name = "v8", .version = rngpui::v8engine::v8Version()},
      .makeRuntimeFactory =
          [codeCacheDirectory] {
            return std::make_shared<V8RuntimeFactory>(*codeCacheDirectory);
          },
      .onMemoryPressure =
          [](facebook::jsi::Runtime& runtime, bool critical) {
            rngpui::v8engine::notifyMemoryPressure(runtime, critical);
          },
      .setCodeCacheDirectory =
          [codeCacheDirectory](const std::string& directory) {
            *codeCacheDirectory = directory;
          },
  };
  rngpui::registerJsEngine(std::move(engine));
}
