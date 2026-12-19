#include "V8RuntimeTargetDelegate.h"
#include "V8RuntimeInternal.h"

#include <folly/dynamic.h>
#include <folly/json.h>
#include <jsinspector-modern/FallbackRuntimeTargetDelegate.h>
#include <jsinspector-modern/RuntimeAgentDelegate.h>
#include <jsinspector-modern/SessionState.h>
#include <jsinspector-modern/cdp/CdpJson.h>
#include <oscompat/OSCompat.h>
#ifdef RN_GPUI_V8_ENABLE_INSPECTOR
#include <v8-inspector.h>
#endif
#include <v8-profiler.h>
#include <v8.h>

#include <algorithm>
#include <atomic>
#include <chrono>
#include <cmath>
#include <condition_variable>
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

#ifdef RN_GPUI_V8_ENABLE_INSPECTOR
constexpr int kContextGroupId = 1;

v8_inspector::StringView toStringView(
    std::string_view utf8,
    std::u16string& utf16Storage) {
  bool ascii = true;
  for (unsigned char c : utf8) {
    if (c >= 0x80) {
      ascii = false;
      break;
    }
  }
  if (ascii) {
    return v8_inspector::StringView(
        reinterpret_cast<const uint8_t*>(utf8.data()), utf8.size());
  }

  utf16Storage.clear();
  utf16Storage.reserve(utf8.size());
  const auto* bytes = reinterpret_cast<const uint8_t*>(utf8.data());
  size_t i = 0;
  const size_t len = utf8.size();
  while (i < len) {
    uint32_t cp = 0;
    uint8_t b0 = bytes[i];
    if (b0 < 0x80) {
      cp = b0;
      i += 1;
    } else if (
        (b0 & 0xE0) == 0xC0 && i + 1 < len && (bytes[i + 1] & 0xC0) == 0x80) {
      cp = ((b0 & 0x1F) << 6) | (bytes[i + 1] & 0x3F);
      if (cp < 0x80)
        cp = 0xFFFD;
      i += 2;
    } else if (
        (b0 & 0xF0) == 0xE0 && i + 2 < len && (bytes[i + 1] & 0xC0) == 0x80 &&
        (bytes[i + 2] & 0xC0) == 0x80) {
      cp = ((b0 & 0x0F) << 12) | ((bytes[i + 1] & 0x3F) << 6) |
          (bytes[i + 2] & 0x3F);
      if (cp < 0x800 || (cp >= 0xD800 && cp <= 0xDFFF))
        cp = 0xFFFD;
      i += 3;
    } else if (
        (b0 & 0xF8) == 0xF0 && i + 3 < len && (bytes[i + 1] & 0xC0) == 0x80 &&
        (bytes[i + 2] & 0xC0) == 0x80 && (bytes[i + 3] & 0xC0) == 0x80) {
      cp = ((b0 & 0x07) << 18) | ((bytes[i + 1] & 0x3F) << 12) |
          ((bytes[i + 2] & 0x3F) << 6) | (bytes[i + 3] & 0x3F);
      if (cp < 0x10000 || cp > 0x10FFFF)
        cp = 0xFFFD;
      i += 4;
    } else {
      cp = 0xFFFD;
      i += 1;
    }

    if (cp <= 0xFFFF) {
      utf16Storage.push_back(static_cast<char16_t>(cp));
    } else {
      cp -= 0x10000;
      utf16Storage.push_back(static_cast<char16_t>(0xD800 + (cp >> 10)));
      utf16Storage.push_back(static_cast<char16_t>(0xDC00 + (cp & 0x3FF)));
    }
  }
  return v8_inspector::StringView(
      reinterpret_cast<const uint16_t*>(utf16Storage.data()),
      utf16Storage.size());
}

void appendUtf8CodePoint(std::string& out, uint32_t cp) {
  if (cp <= 0x7F) {
    out.push_back(static_cast<char>(cp));
  } else if (cp <= 0x7FF) {
    out.push_back(static_cast<char>(0xC0 | (cp >> 6)));
    out.push_back(static_cast<char>(0x80 | (cp & 0x3F)));
  } else if (cp <= 0xFFFF) {
    out.push_back(static_cast<char>(0xE0 | (cp >> 12)));
    out.push_back(static_cast<char>(0x80 | ((cp >> 6) & 0x3F)));
    out.push_back(static_cast<char>(0x80 | (cp & 0x3F)));
  } else {
    out.push_back(static_cast<char>(0xF0 | (cp >> 18)));
    out.push_back(static_cast<char>(0x80 | ((cp >> 12) & 0x3F)));
    out.push_back(static_cast<char>(0x80 | ((cp >> 6) & 0x3F)));
    out.push_back(static_cast<char>(0x80 | (cp & 0x3F)));
  }
}

std::string toUtf8(const v8_inspector::StringView& view) {
  std::string out;
  const size_t len = view.length();
  if (len == 0) {
    return out;
  }
  if (view.is8Bit()) {
    out.reserve(len);
    const uint8_t* chars = view.characters8();
    for (size_t i = 0; i < len; ++i) {
      appendUtf8CodePoint(out, chars[i]);
    }
    return out;
  }

  out.reserve(len);
  const uint16_t* chars = view.characters16();
  for (size_t i = 0; i < len; ++i) {
    uint32_t c = chars[i];
    if (c >= 0xD800 && c <= 0xDBFF && i + 1 < len) {
      uint32_t low = chars[i + 1];
      if (low >= 0xDC00 && low <= 0xDFFF) {
        c = 0x10000 + (((c - 0xD800) << 10) | (low - 0xDC00));
        ++i;
      } else {
        c = 0xFFFD;
      }
    } else if (c >= 0xD800 && c <= 0xDFFF) {
      c = 0xFFFD;
    }
    appendUtf8CodePoint(out, c);
  }
  return out;
}
#endif // RN_GPUI_V8_ENABLE_INSPECTOR

class V8SamplingProfilerHelper {
 public:
  explicit V8SamplingProfilerHelper(jsi::Runtime& runtime)
      : runtime_(runtime) {}

  void disposeLocked() {
    if (cpuProfiler_ == nullptr) {
      return;
    }
    if (active_) {
      v8::Isolate* isolate = v8::Isolate::GetCurrent();
      if (isolate != nullptr) {
        v8::Local<v8::String> title =
            v8::String::NewFromUtf8(isolate, kSamplingProfileTitle)
                .ToLocalChecked();
        if (v8::CpuProfile* profile = cpuProfiler_->StopProfiling(title)) {
          profile->Delete();
        }
      }
      active_ = false;
    }
    cpuProfiler_->Dispose();
    cpuProfiler_ = nullptr;
  }

  void start() {
    withV8Scope(runtime_, [this](v8::Isolate* isolate, v8::Local<v8::Context>) {
      if (cpuProfiler_ == nullptr) {
        cpuProfiler_ = v8::CpuProfiler::New(isolate);
        cpuProfiler_->SetSamplingInterval(kSamplingIntervalUs);
      }
      v8::Local<v8::String> title =
          v8::String::NewFromUtf8(isolate, kSamplingProfileTitle)
              .ToLocalChecked();
      cpuProfiler_->StartProfiling(
          title, v8::CpuProfilingMode::kCallerLineNumbers, true);
      active_ = true;
    });
  }

  void stop() {
    withV8Scope(runtime_, [this](v8::Isolate* isolate, v8::Local<v8::Context>) {
      if (cpuProfiler_ == nullptr || !active_) {
        return;
      }
      v8::Local<v8::String> title =
          v8::String::NewFromUtf8(isolate, kSamplingProfileTitle)
              .ToLocalChecked();
      v8::CpuProfile* raw = cpuProfiler_->StopProfiling(title);
      active_ = false;
      if (raw != nullptr) {
        lastProfile_ = convertProfile(raw);
        raw->Delete();
      }
    });
  }

  jsinspector::tracing::RuntimeSamplingProfile collect() {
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

 private:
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

  static jsinspector::tracing::RuntimeSamplingProfile convertProfile(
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
        callStack.push_back(Frame{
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

  jsi::Runtime& runtime_;
  v8::CpuProfiler* cpuProfiler_{nullptr};
  bool active_{false};
  std::optional<jsinspector::tracing::RuntimeSamplingProfile> lastProfile_;
};

} // namespace

#ifdef RN_GPUI_V8_ENABLE_INSPECTOR

namespace {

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

struct SessionBox;
class V8Channel;

class V8InspectorState final
    : public std::enable_shared_from_this<V8InspectorState> {
 public:
  explicit V8InspectorState(jsi::Runtime& runtime)
      : runtime_(runtime), samplingProfiler_(runtime) {}

  void initializeLocked(v8::Isolate* isolate, v8::Local<v8::Context> ctx);

  void teardownLocked(v8::Isolate* isolate, v8::Local<v8::Context> ctx);
  void teardown();

  void enqueueTask(
      const facebook::react::RuntimeExecutor& runtimeExecutor,
      std::function<void(v8::Isolate*, v8::Local<v8::Context>)> task);

  void onForegroundTaskPosted();
  void drainTasks();

  void runMessageLoopOnPause();
  void quitMessageLoopOnPause();

  v8_inspector::V8Inspector* inspector() const {
    return inspector_.get();
  }

  jsi::Runtime& runtime() {
    return runtime_;
  }

  V8SamplingProfilerHelper& samplingProfiler() {
    return samplingProfiler_;
  }

  void trackSession(const std::shared_ptr<SessionBox>& box);
  void broadcastConsoleMessage(const folly::dynamic& params);

  void setAlive(bool alive) {
    std::lock_guard lock(queueMutex_);
    alive_ = alive;
  }

  bool isShuttingDown() {
    std::lock_guard lock(queueMutex_);
    return shuttingDown_;
  }

  void markFuseboxConsoleActive() {
    fuseboxConsoleActive_.store(true, std::memory_order_release);
  }

  bool isFuseboxConsoleActive() const {
    return fuseboxConsoleActive_.load(std::memory_order_acquire);
  }

  std::mutex queueMutex_;
  std::condition_variable pauseCv_;
  std::deque<std::function<void(v8::Isolate*, v8::Local<v8::Context>)>>
      inspectorTasks_;
  std::vector<bool*> pauseQuitFlags_;
  facebook::react::RuntimeExecutor lastRuntimeExecutor_;
  bool drainScheduled_{false};
  bool foregroundDrainScheduled_{false};
  bool shuttingDown_{false};
  bool alive_{true};
  std::atomic<bool> fuseboxConsoleActive_{false};

 private:
  jsi::Runtime& runtime_;
  V8SamplingProfilerHelper samplingProfiler_;
  std::unique_ptr<v8_inspector::V8InspectorClient> client_;
  std::unique_ptr<v8_inspector::V8Inspector> inspector_;
  std::vector<std::weak_ptr<SessionBox>> sessions_;
};

class V8InspectorClientImpl final : public v8_inspector::V8InspectorClient {
 public:
  V8InspectorClientImpl(V8InspectorState& state, v8::Isolate* isolate)
      : state_(state), isolate_(isolate) {}

  void runMessageLoopOnPause(int /*contextGroupId*/) override {
    state_.runMessageLoopOnPause();
  }

  void quitMessageLoopOnPause() override {
    state_.quitMessageLoopOnPause();
  }

  v8::Local<v8::Context> ensureDefaultContextInGroup(
      int contextGroupId) override {
    if (contextGroupId == kContextGroupId) {
      return isolate_->GetCurrentContext();
    }
    return v8::Local<v8::Context>();
  }

  double currentTimeMS() override {
    return std::chrono::duration<double, std::milli>(
               std::chrono::system_clock::now().time_since_epoch())
        .count();
  }

 private:
  V8InspectorState& state_;
  v8::Isolate* isolate_;
};

struct SessionBox {
  std::shared_ptr<V8InspectorState> state;
  jsinspector::FrontendChannel frontendChannel;
  facebook::react::RuntimeExecutor runtimeExecutor;
  int32_t rnContextId{0};
  int32_t v8ContextId{0};
  bool runtimeDomainEnabled{false};
  std::mutex channelMutex;
  bool disconnected{false};
  std::unique_ptr<V8Channel> channel;
  std::shared_ptr<v8_inspector::V8InspectorSession> session;
};

class V8Channel final : public v8_inspector::V8Inspector::Channel {
 public:
  explicit V8Channel(std::shared_ptr<SessionBox> box) : box_(std::move(box)) {}

  void sendResponse(
      int callId,
      std::unique_ptr<v8_inspector::StringBuffer> message) override {
    if (callId < 0 || !message) {
      return;
    }
    deliver(toUtf8(message->string()));
  }

  void sendNotification(
      std::unique_ptr<v8_inspector::StringBuffer> message) override {
    if (!message) {
      return;
    }
    std::string utf8 = toUtf8(message->string());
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
    if (box_->state && box_->state->isFuseboxConsoleActive() &&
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

  std::shared_ptr<SessionBox> box_;
};

void V8InspectorState::initializeLocked(
    v8::Isolate* isolate,
    v8::Local<v8::Context> ctx) {
  client_ = std::make_unique<V8InspectorClientImpl>(*this, isolate);
  inspector_ = v8_inspector::V8Inspector::create(isolate, client_.get());
  std::u16string nameU16;
  inspector_->contextCreated(v8_inspector::V8ContextInfo(
      ctx, kContextGroupId, toStringView("main", nameU16)));
  setForegroundTaskHook(
      runtime_, [weakSelf = std::weak_ptr(shared_from_this())] {
        if (auto self = weakSelf.lock()) {
          self->onForegroundTaskPosted();
        }
      });
}

void V8InspectorState::teardownLocked(
    v8::Isolate* /*isolate*/,
    v8::Local<v8::Context> ctx) {
  std::vector<std::weak_ptr<SessionBox>> sessions;
  {
    std::lock_guard lock(queueMutex_);
    if (shuttingDown_) {
      return;
    }
    shuttingDown_ = true;
    alive_ = false;
    for (bool* quit : pauseQuitFlags_) {
      *quit = true;
    }
    pauseCv_.notify_all();
    inspectorTasks_.clear();
    lastRuntimeExecutor_ = nullptr;
    sessions.swap(sessions_);
  }

  setForegroundTaskHook(runtime_, nullptr);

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
    }
  }

  samplingProfiler_.disposeLocked();

  if (inspector_) {
    inspector_->contextDestroyed(ctx);
    inspector_.reset();
  }
  client_.reset();
}

void V8InspectorState::teardown() {
  bool alreadyDown = false;
  {
    std::lock_guard lock(queueMutex_);
    alreadyDown = shuttingDown_ || !alive_;
  }
  if (alreadyDown) {
    return;
  }
  withV8Scope(
      runtime_, [this](v8::Isolate* isolate, v8::Local<v8::Context> ctx) {
        teardownLocked(isolate, ctx);
      });
}

void V8InspectorState::enqueueTask(
    const facebook::react::RuntimeExecutor& runtimeExecutor,
    std::function<void(v8::Isolate*, v8::Local<v8::Context>)> task) {
  bool needSchedule = false;
  {
    std::lock_guard lock(queueMutex_);
    if (shuttingDown_) {
      return;
    }
    if (runtimeExecutor) {
      lastRuntimeExecutor_ = runtimeExecutor;
    }
    inspectorTasks_.push_back(std::move(task));
    if (!pauseQuitFlags_.empty()) {
      pauseCv_.notify_one();
      return;
    }
    if (!drainScheduled_) {
      drainScheduled_ = true;
      needSchedule = true;
    }
  }
  if (needSchedule && runtimeExecutor) {
    runtimeExecutor(
        [weakSelf = std::weak_ptr(shared_from_this())](jsi::Runtime&) {
          if (auto self = weakSelf.lock()) {
            self->drainTasks();
          }
        });
  }
}

void V8InspectorState::onForegroundTaskPosted() {
  facebook::react::RuntimeExecutor executor;
  {
    std::lock_guard lock(queueMutex_);
    if (shuttingDown_ || !pauseQuitFlags_.empty() ||
        foregroundDrainScheduled_ || !lastRuntimeExecutor_) {
      return;
    }
    foregroundDrainScheduled_ = true;
    executor = lastRuntimeExecutor_;
  }
  executor([weakSelf = std::weak_ptr(shared_from_this())](jsi::Runtime& rt) {
    if (auto self = weakSelf.lock()) {
      std::lock_guard lock(self->queueMutex_);
      self->foregroundDrainScheduled_ = false;
      if (self->shuttingDown_) {
        return;
      }
    }
    rt.drainMicrotasks(0);
  });
}

void V8InspectorState::drainTasks() {
  for (;;) {
    std::function<void(v8::Isolate*, v8::Local<v8::Context>)> task;
    {
      std::lock_guard lock(queueMutex_);
      if (shuttingDown_ || inspectorTasks_.empty()) {
        drainScheduled_ = false;
        return;
      }
      task = std::move(inspectorTasks_.front());
      inspectorTasks_.pop_front();
    }
    withV8Scope(
        runtime_, [&task](v8::Isolate* isolate, v8::Local<v8::Context> ctx) {
          task(isolate, ctx);
        });
  }
}

void V8InspectorState::runMessageLoopOnPause() {
  bool quit = false;
  std::unique_lock lock(queueMutex_);
  if (shuttingDown_) {
    return;
  }
  pauseQuitFlags_.push_back(&quit);
  while (!quit && !shuttingDown_) {
    while (!inspectorTasks_.empty() && !quit && !shuttingDown_) {
      auto task = std::move(inspectorTasks_.front());
      inspectorTasks_.pop_front();
      lock.unlock();
      // Already on JS thread inside V8 Scope; use isolate's current context.
      v8::Isolate* isolate = v8::Isolate::GetCurrent();
      v8::HandleScope handleScope(isolate);
      v8::Local<v8::Context> ctx = isolate->GetCurrentContext();
      task(isolate, ctx);
      lock.lock();
    }
    if (quit || shuttingDown_) {
      break;
    }
    pauseCv_.wait(lock);
  }
  auto it = std::find(pauseQuitFlags_.begin(), pauseQuitFlags_.end(), &quit);
  if (it != pauseQuitFlags_.end()) {
    pauseQuitFlags_.erase(it);
  }
}

void V8InspectorState::quitMessageLoopOnPause() {
  std::lock_guard lock(queueMutex_);
  if (!pauseQuitFlags_.empty()) {
    *pauseQuitFlags_.back() = true;
    pauseCv_.notify_all();
  }
}

void V8InspectorState::trackSession(const std::shared_ptr<SessionBox>& box) {
  std::lock_guard lock(queueMutex_);
  sessions_.erase(
      std::remove_if(
          sessions_.begin(),
          sessions_.end(),
          [](const std::weak_ptr<SessionBox>& w) { return w.expired(); }),
      sessions_.end());
  sessions_.push_back(box);
}

void V8InspectorState::broadcastConsoleMessage(const folly::dynamic& params) {
  std::vector<std::shared_ptr<SessionBox>> active;
  {
    std::lock_guard lock(queueMutex_);
    if (shuttingDown_) {
      return;
    }
    for (const auto& weakBox : sessions_) {
      if (auto box = weakBox.lock()) {
        active.push_back(std::move(box));
      }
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
      channel(jsinspector::cdp::jsonNotification(
          "Runtime.consoleAPICalled", std::move(perSession)));
    }
  }
}

class V8RuntimeAgentDelegate final : public jsinspector::RuntimeAgentDelegate {
 public:
  V8RuntimeAgentDelegate(
      std::shared_ptr<V8InspectorState> state,
      jsinspector::FrontendChannel frontendChannel,
      jsinspector::SessionState& sessionState,
      std::unique_ptr<RuntimeAgentDelegate::ExportedState>
          previouslyExportedState,
      const jsinspector::ExecutionContextDescription&
          executionContextDescription,
      facebook::react::RuntimeExecutor runtimeExecutor)
      : box_(std::make_shared<SessionBox>()) {
    box_->state = state;
    box_->frontendChannel = std::move(frontendChannel);
    box_->runtimeExecutor = std::move(runtimeExecutor);
    box_->rnContextId = executionContextDescription.id;
    box_->runtimeDomainEnabled = sessionState.isRuntimeDomainEnabled;
    state->trackSession(box_);

    std::vector<uint8_t> restoredState;
    if (auto* exported =
            dynamic_cast<V8ExportedState*>(previouslyExportedState.get())) {
      restoredState = exported->bytes();
    }
    bool enableRuntime = sessionState.isRuntimeDomainEnabled;
    bool enableDebugger = sessionState.isDebuggerDomainEnabled;

    auto box = box_;
    state->enqueueTask(
        box_->runtimeExecutor,
        [box,
         restoredState = std::move(restoredState),
         enableRuntime,
         enableDebugger](v8::Isolate*, v8::Local<v8::Context> ctx) {
          if (box->state->isShuttingDown()) {
            return;
          }
          {
            std::lock_guard lock(box->channelMutex);
            if (box->disconnected) {
              return;
            }
          }
          v8_inspector::V8Inspector* inspector = box->state->inspector();
          if (inspector == nullptr) {
            return;
          }
          box->v8ContextId =
              v8_inspector::V8ContextInfo::executionContextId(ctx);
          box->channel = std::make_unique<V8Channel>(box);
          v8_inspector::StringView stateView;
          if (!restoredState.empty()) {
            stateView = v8_inspector::StringView(
                restoredState.data(), restoredState.size());
          }
          box->session = inspector->connectShared(
              kContextGroupId,
              box->channel.get(),
              stateView,
              v8_inspector::V8Inspector::kFullyTrusted,
              v8_inspector::V8Inspector::kNotWaitingForDebugger);
          if (restoredState.empty()) {
            if (enableRuntime) {
              std::u16string u16;
              box->session->dispatchProtocolMessage(
                  toStringView(R"({"id":-1,"method":"Runtime.enable"})", u16));
            }
            if (enableDebugger) {
              std::u16string u16;
              box->session->dispatchProtocolMessage(
                  toStringView(R"({"id":-2,"method":"Debugger.enable"})", u16));
            }
          }
        });
  }

  ~V8RuntimeAgentDelegate() override {
    {
      std::lock_guard lock(box_->channelMutex);
      box_->disconnected = true;
      box_->frontendChannel = nullptr;
    }
    if (box_->state && !box_->state->isShuttingDown()) {
      auto box = box_;
      box_->state->enqueueTask(
          box_->runtimeExecutor, [box](v8::Isolate*, v8::Local<v8::Context>) {
            if (box->session) {
              box->session->stop();
              box->session.reset();
            }
            box->channel.reset();
          });
    }
  }

  bool handleRequest(const jsinspector::cdp::PreparsedRequest& req) override {
    std::u16string methodU16;
    if (!v8_inspector::V8InspectorSession::canDispatchMethod(
            toStringView(req.method, methodU16))) {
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
    box_->state->enqueueTask(
        box_->runtimeExecutor,
        [box, req](v8::Isolate*, v8::Local<v8::Context>) {
          if (!box->session || box->state->isShuttingDown()) {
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
          box->session->dispatchProtocolMessage(toStringView(json, jsonU16));
          box->state->runtime().drainMicrotasks();
        });
    return true;
  }

  std::unique_ptr<ExportedState> getExportedState() override {
    if (!box_->state || box_->state->isShuttingDown()) {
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
    box_->state->enqueueTask(
        box_->runtimeExecutor,
        [box, guard](v8::Isolate*, v8::Local<v8::Context>) {
          if (box->session) {
            guard->set(box->session->state());
          } else {
            guard->set({});
          }
        });
    if (future.wait_for(std::chrono::seconds(2)) != std::future_status::ready) {
      return std::make_unique<ExportedState>();
    }
    return std::make_unique<V8ExportedState>(future.get());
  }

 private:
  std::shared_ptr<SessionBox> box_;
};

} // namespace

class V8RuntimeTargetDelegate::Impl final {
 public:
  explicit Impl(jsi::Runtime& runtime)
      : state_(std::make_shared<V8InspectorState>(runtime)) {
    withV8Scope(
        runtime, [this](v8::Isolate* isolate, v8::Local<v8::Context> ctx) {
          state_->initializeLocked(isolate, ctx);
        });
    setBeforeDisposeHook(
        runtime,
        [weakState = std::weak_ptr(state_)](
            v8::Isolate* isolate, v8::Local<v8::Context> ctx) {
          if (auto s = weakState.lock()) {
            s->teardownLocked(isolate, ctx);
          }
        });
  }

  ~Impl() {
    state_->teardown();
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
        state_,
        std::move(channel),
        sessionState,
        std::move(previouslyExportedState),
        executionContextDescription,
        std::move(runtimeExecutor));
  }

  void addConsoleMessage(
      jsi::Runtime& runtime,
      jsinspector::ConsoleMessage message) {
    state_->markFuseboxConsoleActive();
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
    state_->broadcastConsoleMessage(params);
  }

  bool supportsConsole() const {
    return true;
  }

  std::unique_ptr<jsinspector::StackTrace> captureStackTrace(
      jsi::Runtime& runtime,
      size_t framesToSkip) {
    std::vector<V8StackFrameData> captured;
    withV8Scope(
        runtime,
        [this, framesToSkip, &captured](v8::Isolate*, v8::Local<v8::Context>) {
          v8_inspector::V8Inspector* inspector = state_->inspector();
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
            captured.push_back(V8StackFrameData{
                .functionName = toUtf8(frame.functionName),
                .sourceURL = toUtf8(frame.sourceURL),
                .scriptId = frame.scriptId,
                .lineNumber = frame.lineNumber,
                .columnNumber = frame.columnNumber,
            });
          }
        });
    return std::make_unique<V8StackTraceWrapper>(std::move(captured));
  }

  void enableSamplingProfiler() {
    state_->samplingProfiler().start();
  }

  void disableSamplingProfiler() {
    state_->samplingProfiler().stop();
  }

  jsinspector::tracing::RuntimeSamplingProfile collectSamplingProfile() {
    return state_->samplingProfiler().collect();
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
  std::shared_ptr<V8InspectorState> state_;
};

#else

class V8RuntimeTargetDelegate::Impl final
    : public jsinspector::FallbackRuntimeTargetDelegate {
 public:
  explicit Impl(jsi::Runtime& runtime)
      : jsinspector::FallbackRuntimeTargetDelegate(runtime.description()),
        samplingProfiler_(std::make_shared<V8SamplingProfilerHelper>(runtime)) {
    auto weakProfiler = std::weak_ptr(samplingProfiler_);
    setBeforeDisposeHook(
        runtime, [weakProfiler](v8::Isolate*, v8::Local<v8::Context>) {
          if (auto profiler = weakProfiler.lock()) {
            profiler->disposeLocked();
          }
        });
  }

  void enableSamplingProfiler() override {
    samplingProfiler_->start();
  }

  void disableSamplingProfiler() override {
    samplingProfiler_->stop();
  }

  jsinspector::tracing::RuntimeSamplingProfile collectSamplingProfile()
      override {
    return samplingProfiler_->collect();
  }

 private:
  std::shared_ptr<V8SamplingProfilerHelper> samplingProfiler_;
};

#endif // RN_GPUI_V8_ENABLE_INSPECTOR

V8RuntimeTargetDelegate::V8RuntimeTargetDelegate(jsi::Runtime& runtime)
    : impl_(std::make_shared<Impl>(runtime)) {}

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
