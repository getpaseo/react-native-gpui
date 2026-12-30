#pragma once

#include <ReactCommon/RuntimeExecutor.h>
#include <jsi/jsi.h>
#include <jsinspector-modern/RuntimeTarget.h>

#include <memory>

namespace facebook::react::jsinspector_modern {
struct SessionState;
} // namespace facebook::react::jsinspector_modern

namespace rngpui::v8engine {

class V8InspectorHost;

// Bridges React Native's `jsinspector_modern::RuntimeTargetDelegate` to V8's
// shared lazy `V8InspectorHost` (`v8_inspector::V8Inspector` /
// `V8InspectorSession` and `v8::CpuProfiler`).
class V8RuntimeTargetDelegate final
    : public facebook::react::jsinspector_modern::RuntimeTargetDelegate {
 public:
  explicit V8RuntimeTargetDelegate(facebook::jsi::Runtime& runtime);
  explicit V8RuntimeTargetDelegate(std::shared_ptr<V8InspectorHost> host);
  ~V8RuntimeTargetDelegate() override;

  V8RuntimeTargetDelegate(const V8RuntimeTargetDelegate&) = delete;
  V8RuntimeTargetDelegate& operator=(const V8RuntimeTargetDelegate&) = delete;
  V8RuntimeTargetDelegate(V8RuntimeTargetDelegate&&) = delete;
  V8RuntimeTargetDelegate& operator=(V8RuntimeTargetDelegate&&) = delete;

  std::unique_ptr<facebook::react::jsinspector_modern::RuntimeAgentDelegate>
  createAgentDelegate(
      facebook::react::jsinspector_modern::FrontendChannel channel,
      facebook::react::jsinspector_modern::SessionState& sessionState,
      std::unique_ptr<facebook::react::jsinspector_modern::
                          RuntimeAgentDelegate::ExportedState>
          previouslyExportedState,
      const facebook::react::jsinspector_modern::ExecutionContextDescription&
          executionContextDescription,
      facebook::react::RuntimeExecutor runtimeExecutor) override;

  void addConsoleMessage(
      facebook::jsi::Runtime& runtime,
      facebook::react::jsinspector_modern::ConsoleMessage message) override;

  bool supportsConsole() const override;

  std::unique_ptr<facebook::react::jsinspector_modern::StackTrace>
  captureStackTrace(facebook::jsi::Runtime& runtime, size_t framesToSkip)
      override;

  void enableSamplingProfiler() override;
  void disableSamplingProfiler() override;
  facebook::react::jsinspector_modern::tracing::RuntimeSamplingProfile
  collectSamplingProfile() override;

  std::optional<folly::dynamic> serializeStackTrace(
      const facebook::react::jsinspector_modern::StackTrace& stackTrace)
      override;

 private:
  class Impl;
  std::shared_ptr<Impl> impl_;
};

} // namespace rngpui::v8engine
