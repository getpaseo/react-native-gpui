#include "V8RuntimeTargetDelegate.h"
#include "V8InspectorHost.h"
#include "V8RuntimeInternal.h"

#include <folly/dynamic.h>
#include <folly/json.h>
#include <jsinspector-modern/RuntimeAgentDelegate.h>
#include <jsinspector-modern/SessionState.h>
#include <jsinspector-modern/cdp/CdpJson.h>
#include <oscompat/OSCompat.h>
#include <v8-inspector.h>
#include <v8-profiler.h>
#include <v8.h>

#include <algorithm>
#include <atomic>
#include <chrono>
#include <cmath>
#include <cstdint>
#include <deque>
#include <future>
#include <mutex>
#include <string>
#include <string_view>
#include <utility>
#include <vector>

namespace jsi = facebook::jsi;
namespace jsinspector = facebook::react::jsinspector_modern;

namespace rngpui::v8engine {
namespace {

constexpr const char* kSamplingProfileTitle = "rn-gpui-sampling";
constexpr int kSamplingIntervalUs = 100; // 10 kHz, matching Hermes.

struct StringPoolRawProfile final : jsinspector::tracing::RawRuntimeProfile {
  std::deque<std::string> strings;
  std::string_view intern(const char* str) {
    if (str == nullptr || str[0] == '\0') {
      return {};
    }
    strings.emplace_back(str);
    return strings.back();
  }
};

jsinspector::tracing::RuntimeSamplingProfile convertSamplingProfile(
    const v8::CpuProfile* raw) {
  using Profile = jsinspector::tracing::RuntimeSamplingProfile;
  using Frame = Profile::SampleCallStackFrame;
  auto pool = std::make_unique<StringPoolRawProfile>();
  const int sampleCount = raw->GetSamplesCount();
  std::vector<Profile::Sample> samples;
  samples.reserve(static_cast<size_t>(sampleCount));
  const auto threadId = static_cast<jsinspector::tracing::ThreadId>(
      facebook::react::oscompat::getCurrentThreadId());

  for (int i = 0; i < sampleCount; ++i) {
    uint64_t timestamp = static_cast<uint64_t>(raw->GetSampleTimestamp(i));
    const v8::CpuProfileNode* node = raw->GetSample(i);
    std::vector<Frame> callStack;
    while (node != nullptr && node->GetParent() != nullptr) {
      const auto sourceType = node->GetSourceType();
      Frame::Kind kind = Frame::Kind::JSFunction;
      if (sourceType == v8::CpuProfileNode::kBuiltin) {
        kind = Frame::Kind::NativeFunction;
      } else if (sourceType == v8::CpuProfileNode::kCallback) {
        kind = Frame::Kind::HostFunction;
      }
      const int rawScriptId = node->GetScriptId();
      uint32_t scriptId =
          rawScriptId > 0 ? static_cast<uint32_t>(rawScriptId) : 0;
      const int line = node->GetLineNumber();
      const int col = node->GetColumnNumber();
      std::string_view fnName = pool->intern(node->GetFunctionNameStr());
      std::string_view url = pool->intern(node->GetScriptResourceNameStr());
      callStack.push_back(
          Frame{
              .kind = kind,
              .scriptId = scriptId,
              .functionName = fnName,
              .scriptURL = url.empty() ? std::nullopt : std::optional(url),
              .lineNumber =
                  line != v8::CpuProfileNode::kNoLineNumberInfo && line > 0
                  ? std::optional<uint32_t>(static_cast<uint32_t>(line - 1))
                  : std::nullopt,
              .columnNumber =
                  col != v8::CpuProfileNode::kNoColumnNumberInfo && col > 0
                  ? std::optional<uint32_t>(static_cast<uint32_t>(col - 1))
                  : std::nullopt,
          });
      node = node->GetParent();
    }
    samples.emplace_back(timestamp, threadId, std::move(callStack));
  }

  return Profile{
      "V8",
      static_cast<jsinspector::tracing::ProcessId>(
          facebook::react::oscompat::getCurrentProcessId()),
      std::move(samples),
      std::move(pool)};
}

struct V8StackFrameData {
  std::string functionName;
  std::string sourceURL;
  int scriptId{0};
  int lineNumber{0};
  int columnNumber{0};
};

class V8StackTraceWrapper final : public jsinspector::StackTrace {
 public:
  explicit V8StackTraceWrapper(std::vector<V8StackFrameData> frames)
      : frames_(std::move(frames)) {}

  const std::vector<V8StackFrameData>& frames() const {
    return frames_;
  }

 private:
  std::vector<V8StackFrameData> frames_;
};

std::string consoleTypeName(jsinspector::ConsoleAPIType type) {
  switch (type) {
    case jsinspector::ConsoleAPIType::kLog:
      return "log";
    case jsinspector::ConsoleAPIType::kDebug:
      return "debug";
    case jsinspector::ConsoleAPIType::kInfo:
      return "info";
    case jsinspector::ConsoleAPIType::kError:
      return "error";
    case jsinspector::ConsoleAPIType::kWarning:
      return "warning";
    case jsinspector::ConsoleAPIType::kDir:
      return "dir";
    case jsinspector::ConsoleAPIType::kDirXML:
      return "dirxml";
    case jsinspector::ConsoleAPIType::kTable:
      return "table";
    case jsinspector::ConsoleAPIType::kTrace:
      return "trace";
    case jsinspector::ConsoleAPIType::kStartGroup:
      return "startGroup";
    case jsinspector::ConsoleAPIType::kStartGroupCollapsed:
      return "startGroupCollapsed";
    case jsinspector::ConsoleAPIType::kEndGroup:
      return "endGroup";
    case jsinspector::ConsoleAPIType::kClear:
      return "clear";
    case jsinspector::ConsoleAPIType::kAssert:
      return "assert";
    case jsinspector::ConsoleAPIType::kTimeEnd:
      return "timeEnd";
    case jsinspector::ConsoleAPIType::kCount:
      return "count";
  }
  return "log";
}

folly::dynamic toCdpRemoteObject(
    jsi::Runtime& runtime,
    const jsi::Value& value) {
  if (value.isUndefined()) {
    return folly::dynamic::object("type", "undefined");
  }
  if (value.isNull()) {
    return folly::dynamic::object("type", "object")("subtype", "null")(
        "value", nullptr);
  }
  if (value.isBool()) {
    return folly::dynamic::object("type", "boolean")("value", value.getBool());
  }
  if (value.isNumber()) {
    double n = value.getNumber();
    if (std::isnan(n)) {
      return folly::dynamic::object("type", "number")(
          "unserializableValue", "NaN")("description", "NaN");
    }
    if (std::isinf(n)) {
      const char* label = n > 0 ? "Infinity" : "-Infinity";
      return folly::dynamic::object("type", "number")(
          "unserializableValue", label)("description", label);
    }
    if (n == 0.0 && std::signbit(n)) {
      return folly::dynamic::object("type", "number")(
          "unserializableValue", "-0")("description", "-0");
    }
    return folly::dynamic::object("type", "number")("value", n)(
        "description", folly::to<std::string>(n));
  }
  if (value.isString()) {
    return folly::dynamic::object("type", "string")(
        "value", value.getString(runtime).utf8(runtime));
  }
  if (value.isSymbol()) {
    return folly::dynamic::object("type", "symbol")(
        "description", value.getSymbol(runtime).toString(runtime));
  }
  if (value.isBigInt()) {
    std::string str = value.getBigInt(runtime).toString(runtime).utf8(runtime);
    return folly::dynamic::object("type", "bigint")(
        "unserializableValue", str + "n")("description", str + "n");
  }
  auto obj = value.getObject(runtime);
  if (obj.isFunction(runtime)) {
    return folly::dynamic::object("type", "function")("className", "Function")(
        "description", "function() {}");
  }
  if (obj.isArray(runtime)) {
    return folly::dynamic::object("type", "object")("subtype", "array")(
        "className", "Array")("description", "Array");
  }
  return folly::dynamic::object("type", "object")("className", "Object")(
      "description", value.toString(runtime).utf8(runtime));
}

folly::dynamic serializeStackTraceDynamic(const V8StackTraceWrapper& trace) {
  folly::dynamic callFrames = folly::dynamic::array();
  for (const auto& frame : trace.frames()) {
    folly::dynamic entry =
        folly::dynamic::object("functionName", frame.functionName)(
            "scriptId", std::to_string(frame.scriptId))("url", frame.sourceURL)(
            "lineNumber", frame.lineNumber)("columnNumber", frame.columnNumber);
    callFrames.push_back(std::move(entry));
  }
  return folly::dynamic::object("callFrames", std::move(callFrames));
}

bool rewriteContextIdInDynamic(
    folly::dynamic& obj,
    const char* key,
    int32_t fromId,
    int32_t toId) {
  if (!obj.isObject() || !obj.count(key) || !obj[key].isInt()) {
    return false;
  }
  if (obj[key].asInt() == fromId) {
    obj[key] = toId;
    return true;
  }
  return false;
}

class V8ExportedState final
    : public jsinspector::RuntimeAgentDelegate::ExportedState {
 public:
  explicit V8ExportedState(std::vector<uint8_t> bytes)
      : bytes_(std::move(bytes)) {}

  const std::vector<uint8_t>& bytes() const {
    return bytes_;
  }

 private:
  std::vector<uint8_t> bytes_;
};

V8InspectorHost::DispatchFn toDispatchFn(
    const facebook::react::RuntimeExecutor& runtimeExecutor) {
  if (!runtimeExecutor) {
    return nullptr;
  }
  return [runtimeExecutor](std::function<void()> fn) {
    runtimeExecutor([fn = std::move(fn)](jsi::Runtime&) { fn(); });
  };
}

struct DelegateSessionBox;
class FuseboxChannel;

struct DelegateSharedState {
  std::shared_ptr<V8InspectorHost> host;
  std::mutex sessionsMutex;
  std::vector<std::weak_ptr<DelegateSessionBox>> sessions;
  std::atomic<bool> fuseboxConsoleActive{false};
};

struct DelegateSessionBox {
  std::shared_ptr<DelegateSharedState> shared;
  jsinspector::FrontendChannel frontendChannel;
  facebook::react::RuntimeExecutor runtimeExecutor;
  int32_t rnContextId{0};
  int32_t v8ContextId{0};
  bool runtimeDomainEnabled{false};
  std::mutex channelMutex;
  bool disconnected{false};
  bool inspectorAcquired{false};
  std::unique_ptr<FuseboxChannel> channel;
  std::shared_ptr<v8_inspector::V8InspectorSession> session;
};

class FuseboxChannel final : public v8_inspector::V8Inspector::Channel {
 public:
  explicit FuseboxChannel(std::shared_ptr<DelegateSessionBox> box)
      : box_(std::move(box)) {}

  void sendResponse(
      int callId,
      std::unique_ptr<v8_inspector::StringBuffer> message) override {
    if (callId < 0 || !message) {
      return;
    }
    deliver(inspectorStringViewToUtf8(message->string()));
  }

  void sendNotification(
      std::unique_ptr<v8_inspector::StringBuffer> message) override {
    if (!message) {
      return;
    }
    std::string utf8 = inspectorStringViewToUtf8(message->string());
    // InstanceAgent emits Runtime.executionContextCreated / Destroyed with
    // React Native's executionContextDescription.id across reloads.
    if (utf8.find("\"method\":\"Runtime.executionContextCreated\"") !=
            std::string::npos ||
        utf8.find("\"method\":\"Runtime.executionContextDestroyed\"") !=
            std::string::npos ||
        utf8.find("\"method\":\"Runtime.executionContextsCleared\"") !=
            std::string::npos) {
      return;
    }
    // RuntimeTargetConsole owns console forwarding and forwards into V8's
    // original console; drop V8's duplicate consoleAPICalled notification.
    if (box_->shared &&
        box_->shared->fuseboxConsoleActive.load(std::memory_order_acquire) &&
        utf8.find("\"method\":\"Runtime.consoleAPICalled\"") !=
            std::string::npos) {
      return;
    }
    if (box_->rnContextId > 0 && box_->v8ContextId > 0 &&
        box_->rnContextId != box_->v8ContextId &&
        utf8.find("\"executionContextId\"") != std::string::npos) {
      try {
        folly::dynamic parsed = folly::parseJson(utf8);
        if (parsed.isObject() && parsed.count("params") &&
            rewriteContextIdInDynamic(
                parsed["params"],
                "executionContextId",
                box_->v8ContextId,
                box_->rnContextId)) {
          utf8 = folly::toJson(parsed);
        }
      } catch (...) {
      }
    }
    deliver(utf8);
  }

  void flushProtocolNotifications() override {}

 private:
  void deliver(std::string_view json) {
    jsinspector::FrontendChannel channel;
    {
      std::lock_guard lock(box_->channelMutex);
      if (box_->disconnected || !box_->frontendChannel) {
        return;
      }
      channel = box_->frontendChannel;
    }
    channel(json);
  }

  std::shared_ptr<DelegateSessionBox> box_;
};

class V8RuntimeAgentDelegate final : public jsinspector::RuntimeAgentDelegate {
 public:
  V8RuntimeAgentDelegate(
      std::shared_ptr<DelegateSharedState> shared,
      jsinspector::FrontendChannel frontendChannel,
      jsinspector::SessionState& sessionState,
      std::unique_ptr<RuntimeAgentDelegate::ExportedState>
          previouslyExportedState,
      const jsinspector::ExecutionContextDescription&
          executionContextDescription,
      facebook::react::RuntimeExecutor runtimeExecutor)
      : box_(std::make_shared<DelegateSessionBox>()) {
    box_->shared = shared;
    box_->frontendChannel = std::move(frontendChannel);
    box_->runtimeExecutor = std::move(runtimeExecutor);
    box_->rnContextId = executionContextDescription.id;
    box_->runtimeDomainEnabled = sessionState.isRuntimeDomainEnabled;
    {
      std::lock_guard lock(shared->sessionsMutex);
      shared->sessions.erase(
          std::remove_if(
              shared->sessions.begin(),
              shared->sessions.end(),
              [](const std::weak_ptr<DelegateSessionBox>& w) {
                return w.expired();
              }),
          shared->sessions.end());
      shared->sessions.push_back(box_);
    }

    std::vector<uint8_t> restoredState;
    if (auto* exported =
            dynamic_cast<V8ExportedState*>(previouslyExportedState.get())) {
      restoredState = exported->bytes();
    }
    bool enableRuntime = sessionState.isRuntimeDomainEnabled;
    bool enableDebugger = sessionState.isDebuggerDomainEnabled;

    auto box = box_;
    shared->host->enqueueTask(
        [box,
         restoredState = std::move(restoredState),
         enableRuntime,
         enableDebugger](
            v8::Isolate* isolate, v8::Local<v8::Context> ctx, bool) {
          if (box->shared->host->isShuttingDown()) {
            return;
          }
          {
            std::lock_guard lock(box->channelMutex);
            if (box->disconnected) {
              return;
            }
          }
          v8_inspector::V8Inspector* inspector =
              box->shared->host->acquireInspectorUserLocked(isolate, ctx);
          box->inspectorAcquired = true;
          box->v8ContextId =
              v8_inspector::V8ContextInfo::executionContextId(ctx);
          box->channel = std::make_unique<FuseboxChannel>(box);
          v8_inspector::StringView stateView;
          if (!restoredState.empty()) {
            stateView = v8_inspector::StringView(
                restoredState.data(), restoredState.size());
          }
          box->session = inspector->connectShared(
              V8InspectorHost::kContextGroupId,
              box->channel.get(),
              stateView,
              v8_inspector::V8Inspector::kFullyTrusted,
              v8_inspector::V8Inspector::kNotWaitingForDebugger);
          if (restoredState.empty()) {
            if (enableRuntime) {
              std::u16string u16;
              box->session->dispatchProtocolMessage(toInspectorStringView(
                  R"({"id":-1,"method":"Runtime.enable"})", u16));
            }
            if (enableDebugger) {
              std::u16string u16;
              box->session->dispatchProtocolMessage(toInspectorStringView(
                  R"({"id":-2,"method":"Debugger.enable"})", u16));
            }
          }
        },
        /*interruptSafe=*/true,
        toDispatchFn(box_->runtimeExecutor));
  }

  ~V8RuntimeAgentDelegate() override {
    {
      std::lock_guard lock(box_->channelMutex);
      box_->disconnected = true;
      box_->frontendChannel = nullptr;
    }
    if (box_->shared && box_->shared->host &&
        !box_->shared->host->isShuttingDown()) {
      auto box = box_;
      box_->shared->host->enqueueTask(
          [box](v8::Isolate*, v8::Local<v8::Context> ctx, bool) {
            if (box->session) {
              box->session->stop();
              box->session.reset();
            }
            box->channel.reset();
            if (box->inspectorAcquired) {
              box->inspectorAcquired = false;
              box->shared->host->releaseInspectorUserLocked(ctx);
            }
          },
          /*interruptSafe=*/true,
          toDispatchFn(box_->runtimeExecutor));
    }
  }

  bool handleRequest(const jsinspector::cdp::PreparsedRequest& req) override {
    std::u16string methodU16;
    if (!v8_inspector::V8InspectorSession::canDispatchMethod(
            toInspectorStringView(req.method, methodU16))) {
      return false;
    }

    if (req.method == "Runtime.enable") {
      std::lock_guard lock(box_->channelMutex);
      box_->runtimeDomainEnabled = true;
    } else if (req.method == "Runtime.disable") {
      std::lock_guard lock(box_->channelMutex);
      box_->runtimeDomainEnabled = false;
    }

    auto box = box_;
    box_->shared->host->enqueueTask(
        [box, req](v8::Isolate*, v8::Local<v8::Context>, bool inInterrupt) {
          if (!box->session || box->shared->host->isShuttingDown()) {
            return;
          }
          {
            std::lock_guard lock(box->channelMutex);
            if (box->disconnected) {
              return;
            }
          }
          jsinspector::cdp::PreparsedRequest forwarded = req;
          if (box->rnContextId > 0 && box->v8ContextId > 0 &&
              box->rnContextId != box->v8ContextId &&
              forwarded.params.isObject()) {
            rewriteContextIdInDynamic(
                forwarded.params,
                "contextId",
                box->rnContextId,
                box->v8ContextId);
            rewriteContextIdInDynamic(
                forwarded.params,
                "executionContextId",
                box->rnContextId,
                box->v8ContextId);
          }
          std::string json = forwarded.toJson();
          std::u16string jsonU16;
          box->session->dispatchProtocolMessage(
              toInspectorStringView(json, jsonU16));
          if (!inInterrupt) {
            box->shared->host->runtime().drainMicrotasks();
          }
        },
        /*interruptSafe=*/req.method == "Debugger.pause" ||
            req.method == "Debugger.enable" || req.method == "Debugger.disable",
        toDispatchFn(box_->runtimeExecutor));
    return true;
  }

  std::unique_ptr<ExportedState> getExportedState() override {
    if (!box_->shared || !box_->shared->host ||
        box_->shared->host->isShuttingDown()) {
      return std::make_unique<ExportedState>();
    }
    struct Guard {
      std::promise<std::vector<uint8_t>> promise;
      bool fulfilled{false};
      ~Guard() {
        if (!fulfilled) {
          promise.set_value({});
        }
      }
      void set(std::vector<uint8_t> bytes) {
        if (!fulfilled) {
          fulfilled = true;
          promise.set_value(std::move(bytes));
        }
      }
    };
    auto guard = std::make_shared<Guard>();
    auto future = guard->promise.get_future();
    auto box = box_;
    box_->shared->host->enqueueTask(
        [box, guard](v8::Isolate*, v8::Local<v8::Context>, bool) {
          if (box->session) {
            guard->set(box->session->state());
          } else {
            guard->set({});
          }
        },
        /*interruptSafe=*/true,
        toDispatchFn(box_->runtimeExecutor));
    if (future.wait_for(std::chrono::seconds(2)) != std::future_status::ready) {
      return std::make_unique<ExportedState>();
    }
    return std::make_unique<V8ExportedState>(future.get());
  }

 private:
  std::shared_ptr<DelegateSessionBox> box_;
};

} // namespace

class V8RuntimeTargetDelegate::Impl final {
 public:
  explicit Impl(std::shared_ptr<V8InspectorHost> host, bool ownsHostLifecycle)
      : shared_(std::make_shared<DelegateSharedState>()),
        ownsHostLifecycle_(ownsHostLifecycle) {
    shared_->host = std::move(host);
    auto weakShared = std::weak_ptr(shared_);
    shared_->host->addBeforeInspectorDestroyObserver(
        [weakShared](v8::Isolate*, v8::Local<v8::Context>) {
          auto shared = weakShared.lock();
          if (!shared) {
            return;
          }
          std::vector<std::weak_ptr<DelegateSessionBox>> sessions;
          {
            std::lock_guard lock(shared->sessionsMutex);
            sessions.swap(shared->sessions);
          }
          for (const auto& weakBox : sessions) {
            if (auto box = weakBox.lock()) {
              {
                std::lock_guard lock(box->channelMutex);
                box->disconnected = true;
              }
              if (box->session) {
                box->session->stop();
                box->session.reset();
              }
              box->channel.reset();
              box->inspectorAcquired = false;
            }
          }
        });
  }

  ~Impl() {
    if (ownsHostLifecycle_ && shared_->host) {
      shared_->host->teardown();
    }
  }

  std::unique_ptr<jsinspector::RuntimeAgentDelegate> createAgentDelegate(
      jsinspector::FrontendChannel channel,
      jsinspector::SessionState& sessionState,
      std::unique_ptr<jsinspector::RuntimeAgentDelegate::ExportedState>
          previouslyExportedState,
      const jsinspector::ExecutionContextDescription&
          executionContextDescription,
      facebook::react::RuntimeExecutor runtimeExecutor) {
    return std::make_unique<V8RuntimeAgentDelegate>(
        shared_,
        std::move(channel),
        sessionState,
        std::move(previouslyExportedState),
        executionContextDescription,
        std::move(runtimeExecutor));
  }

  void addConsoleMessage(
      jsi::Runtime& runtime,
      jsinspector::ConsoleMessage message) {
    shared_->fuseboxConsoleActive.store(true, std::memory_order_release);
    std::vector<std::shared_ptr<DelegateSessionBox>> active;
    {
      std::lock_guard lock(shared_->sessionsMutex);
      if (shared_->host->isShuttingDown()) {
        return;
      }
      for (const auto& weakBox : shared_->sessions) {
        if (auto box = weakBox.lock()) {
          active.push_back(std::move(box));
        }
      }
    }
    if (active.empty()) {
      return;
    }
    folly::dynamic args = folly::dynamic::array();
    for (const auto& arg : message.args) {
      args.push_back(toCdpRemoteObject(runtime, arg));
    }
    folly::dynamic params =
        folly::dynamic::object("type", consoleTypeName(message.type))(
            "args", std::move(args))("timestamp", message.timestamp);
    if (message.stackTrace) {
      if (auto serialized = serializeStackTrace(*message.stackTrace)) {
        params["stackTrace"] = std::move(*serialized);
      }
    }
    for (const auto& box : active) {
      jsinspector::FrontendChannel channel;
      bool enabled = false;
      int32_t contextId = 1;
      {
        std::lock_guard lock(box->channelMutex);
        if (box->disconnected || !box->runtimeDomainEnabled ||
            !box->frontendChannel) {
          continue;
        }
        channel = box->frontendChannel;
        enabled = box->runtimeDomainEnabled;
        contextId = box->rnContextId > 0 ? box->rnContextId : box->v8ContextId;
      }
      if (enabled && channel) {
        folly::dynamic perSession = params;
        perSession["executionContextId"] = contextId;
        channel(
            jsinspector::cdp::jsonNotification(
                "Runtime.consoleAPICalled", std::move(perSession)));
      }
    }
  }

  bool supportsConsole() const {
    return true;
  }

  std::unique_ptr<jsinspector::StackTrace> captureStackTrace(
      jsi::Runtime& runtime,
      size_t framesToSkip) {
    if (!shared_->host->isInspectorActive()) {
      return std::make_unique<V8StackTraceWrapper>(
          std::vector<V8StackFrameData>{});
    }
    std::vector<V8StackFrameData> captured;
    withV8Scope(
        runtime,
        [this, framesToSkip, &captured](v8::Isolate*, v8::Local<v8::Context>) {
          v8_inspector::V8Inspector* inspector =
              shared_->host->inspectorIfActive();
          if (inspector == nullptr) {
            return;
          }
          std::unique_ptr<v8_inspector::V8StackTrace> trace =
              inspector->captureStackTrace(/*fullStack=*/false);
          if (!trace) {
            return;
          }
          auto frames = trace->frames();
          for (size_t i = framesToSkip; i < frames.size(); ++i) {
            const auto& frame = frames[i];
            captured.push_back(
                V8StackFrameData{
                    .functionName =
                        inspectorStringViewToUtf8(frame.functionName),
                    .sourceURL = inspectorStringViewToUtf8(frame.sourceURL),
                    .scriptId = frame.scriptId,
                    .lineNumber = frame.lineNumber,
                    .columnNumber = frame.columnNumber,
                });
          }
        });
    return std::make_unique<V8StackTraceWrapper>(std::move(captured));
  }

  void enableSamplingProfiler() {
    withV8Scope(
        shared_->host->runtime(),
        [this](v8::Isolate* isolate, v8::Local<v8::Context>) {
          shared_->host->startSamplingProfileLocked(
              isolate, kSamplingProfileTitle, kSamplingIntervalUs);
        });
  }

  void disableSamplingProfiler() {
    withV8Scope(
        shared_->host->runtime(),
        [this](v8::Isolate* isolate, v8::Local<v8::Context>) {
          shared_->host->stopSamplingProfileLocked(
              isolate,
              kSamplingProfileTitle,
              [this](const v8::CpuProfile* raw) {
                if (raw != nullptr) {
                  lastProfile_ = convertSamplingProfile(raw);
                }
              });
        });
  }

  jsinspector::tracing::RuntimeSamplingProfile collectSamplingProfile() {
    if (lastProfile_) {
      auto result = std::move(*lastProfile_);
      lastProfile_.reset();
      return result;
    }
    return jsinspector::tracing::RuntimeSamplingProfile{
        "V8",
        jsinspector::tracing::ProcessId{static_cast<uint64_t>(
            facebook::react::oscompat::getCurrentProcessId())},
        {},
        std::make_unique<jsinspector::tracing::RawRuntimeProfile>()};
  }

  std::optional<folly::dynamic> serializeStackTrace(
      const jsinspector::StackTrace& stackTrace) {
    if (const auto* wrapper =
            dynamic_cast<const V8StackTraceWrapper*>(&stackTrace)) {
      return serializeStackTraceDynamic(*wrapper);
    }
    return std::nullopt;
  }

 private:
  std::shared_ptr<DelegateSharedState> shared_;
  bool ownsHostLifecycle_{false};
  std::optional<jsinspector::tracing::RuntimeSamplingProfile> lastProfile_;
};

V8RuntimeTargetDelegate::V8RuntimeTargetDelegate(jsi::Runtime& runtime)
    : impl_(
          std::make_shared<Impl>(
              V8InspectorHost::create(runtime, nullptr),
              /*ownsHostLifecycle=*/true)) {}

V8RuntimeTargetDelegate::V8RuntimeTargetDelegate(
    std::shared_ptr<V8InspectorHost> host)
    : impl_(
          std::make_shared<Impl>(
              std::move(host),
              /*ownsHostLifecycle=*/false)) {}

V8RuntimeTargetDelegate::~V8RuntimeTargetDelegate() = default;

std::unique_ptr<jsinspector::RuntimeAgentDelegate>
V8RuntimeTargetDelegate::createAgentDelegate(
    jsinspector::FrontendChannel channel,
    jsinspector::SessionState& sessionState,
    std::unique_ptr<jsinspector::RuntimeAgentDelegate::ExportedState>
        previouslyExportedState,
    const jsinspector::ExecutionContextDescription& executionContextDescription,
    facebook::react::RuntimeExecutor runtimeExecutor) {
  return impl_->createAgentDelegate(
      std::move(channel),
      sessionState,
      std::move(previouslyExportedState),
      executionContextDescription,
      std::move(runtimeExecutor));
}

void V8RuntimeTargetDelegate::addConsoleMessage(
    jsi::Runtime& runtime,
    jsinspector::ConsoleMessage message) {
  impl_->addConsoleMessage(runtime, std::move(message));
}

bool V8RuntimeTargetDelegate::supportsConsole() const {
  return impl_->supportsConsole();
}

std::unique_ptr<jsinspector::StackTrace>
V8RuntimeTargetDelegate::captureStackTrace(
    jsi::Runtime& runtime,
    size_t framesToSkip) {
  return impl_->captureStackTrace(runtime, framesToSkip);
}

void V8RuntimeTargetDelegate::enableSamplingProfiler() {
  impl_->enableSamplingProfiler();
}

void V8RuntimeTargetDelegate::disableSamplingProfiler() {
  impl_->disableSamplingProfiler();
}

jsinspector::tracing::RuntimeSamplingProfile
V8RuntimeTargetDelegate::collectSamplingProfile() {
  return impl_->collectSamplingProfile();
}

std::optional<folly::dynamic> V8RuntimeTargetDelegate::serializeStackTrace(
    const jsinspector::StackTrace& stackTrace) {
  return impl_->serializeStackTrace(stackTrace);
}

} // namespace rngpui::v8engine
