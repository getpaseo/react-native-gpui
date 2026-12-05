#include "GpuiJsEngine.h"
#include "V8Runtime.h"

#include <cxxreact/MessageQueueThread.h>
#include <react/runtime/JSRuntimeFactory.h>

#include <cstdio>
#include <memory>
#include <utility>

namespace {

class V8RuntimeFactory final : public facebook::react::JSRuntimeFactory {
 public:
  std::unique_ptr<facebook::react::JSRuntime> createJSRuntime(
      std::shared_ptr<facebook::react::MessageQueueThread>
          msgQueueThread) noexcept override {
    // React Native calls this off the JS thread. V8 binds an isolate to the
    // thread that enters it, so the runtime is created on the JS thread.
    std::unique_ptr<facebook::jsi::Runtime> runtime;
    msgQueueThread->runOnQueueSync(
        [&runtime] { runtime = rngpui::v8engine::makeV8Runtime(); });
    std::fprintf(stderr, "[v8] initialized V8 %s\n", rngpui::v8engine::v8Version());
    return std::make_unique<facebook::react::JSIRuntimeHolder>(
        std::move(runtime));
  }
};

} // namespace

extern "C" void rn_gpui_register_js_engine_v8() {
  rngpui::GpuiJsEngine engine{
      .info = {.name = "v8", .version = rngpui::v8engine::v8Version()},
      .makeRuntimeFactory = [] { return std::make_shared<V8RuntimeFactory>(); },
  };
  rngpui::registerJsEngine(std::move(engine));
}
