#include "V8InspectorHost.h"
#include "V8RuntimeInternal.h"

#include <algorithm>
#include <chrono>
#include <cstdio>
#include <cstring>
#include <map>
#include <utility>

namespace jsi = facebook::jsi;

namespace rngpui::v8engine {
namespace {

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

void appendJsonString(std::string& out, std::string_view value) {
  out.push_back('"');
  for (unsigned char c : value) {
    switch (c) {
      case '"':
        out += "\\\"";
        break;
      case '\\':
        out += "\\\\";
        break;
      case '\b':
        out += "\\b";
        break;
      case '\f':
        out += "\\f";
        break;
      case '\n':
        out += "\\n";
        break;
      case '\r':
        out += "\\r";
        break;
      case '\t':
        out += "\\t";
        break;
      default:
        if (c < 0x20) {
          char buf[8];
          std::snprintf(buf, sizeof(buf), "\\u%04x", static_cast<unsigned>(c));
          out += buf;
        } else {
          out.push_back(static_cast<char>(c));
        }
        break;
    }
  }
  out.push_back('"');
}

void skipJsonWhitespace(std::string_view json, size_t& pos) {
  while (pos < json.size() &&
         (json[pos] == ' ' || json[pos] == '\t' || json[pos] == '\r' ||
          json[pos] == '\n')) {
    ++pos;
  }
}

// Advances past a JSON string literal starting at `json[pos] == '"'`.
// Returns the unquoted slice (raw bytes between quotes) and sets `ok = true`.
std::string_view
consumeJsonString(std::string_view json, size_t& pos, bool& ok) {
  ok = false;
  if (pos >= json.size() || json[pos] != '"') {
    return {};
  }
  ++pos;
  const size_t start = pos;
  while (pos < json.size()) {
    const char c = json[pos];
    if (c == '\\') {
      if (pos + 1 >= json.size()) {
        return {};
      }
      pos += 2;
      continue;
    }
    if (c == '"') {
      const size_t end = pos;
      ++pos;
      ok = true;
      return json.substr(start, end - start);
    }
    ++pos;
  }
  return {};
}

// Skips one complete JSON value (object, array, string, number, bool, null).
bool skipJsonValue(std::string_view json, size_t& pos) {
  skipJsonWhitespace(json, pos);
  if (pos >= json.size()) {
    return false;
  }
  const char c = json[pos];
  if (c == '"') {
    bool ok = false;
    consumeJsonString(json, pos, ok);
    return ok;
  }
  if (c == '{' || c == '[') {
    int depth = 0;
    while (pos < json.size()) {
      const char ch = json[pos];
      if (ch == '"') {
        bool ok = false;
        consumeJsonString(json, pos, ok);
        if (!ok) {
          return false;
        }
        continue;
      }
      if (ch == '{' || ch == '[') {
        ++depth;
      } else if (ch == '}' || ch == ']') {
        --depth;
        if (depth == 0) {
          ++pos;
          return true;
        }
      }
      ++pos;
    }
    return false;
  }
  // Primitive token (number, true, false, null).
  while (pos < json.size() && json[pos] != ',' && json[pos] != '}' &&
         json[pos] != ']' && json[pos] != ' ' && json[pos] != '\t' &&
         json[pos] != '\r' && json[pos] != '\n') {
    ++pos;
  }
  return true;
}

void collectProfileNodes(
    const v8::CpuProfileNode* node,
    std::vector<const v8::CpuProfileNode*>& out) {
  if (node == nullptr) {
    return;
  }
  out.push_back(node);
  const int childCount = node->GetChildrenCount();
  for (int i = 0; i < childCount; ++i) {
    collectProfileNodes(node->GetChild(i), out);
  }
}

} // namespace

std::string_view extractTopLevelCdpMethod(std::string_view json) {
  size_t pos = 0;
  skipJsonWhitespace(json, pos);
  if (pos >= json.size() || json[pos] != '{') {
    return {};
  }
  ++pos;
  for (;;) {
    skipJsonWhitespace(json, pos);
    if (pos >= json.size() || json[pos] == '}') {
      return {};
    }
    bool keyOk = false;
    const std::string_view key = consumeJsonString(json, pos, keyOk);
    if (!keyOk) {
      return {};
    }
    skipJsonWhitespace(json, pos);
    if (pos >= json.size() || json[pos] != ':') {
      return {};
    }
    ++pos;
    skipJsonWhitespace(json, pos);
    if (key == "method") {
      if (pos < json.size() && json[pos] == '"') {
        bool valOk = false;
        const std::string_view method = consumeJsonString(json, pos, valOk);
        return valOk ? method : std::string_view{};
      }
      return {};
    }
    if (!skipJsonValue(json, pos)) {
      return {};
    }
    skipJsonWhitespace(json, pos);
    if (pos >= json.size()) {
      return {};
    }
    if (json[pos] == ',') {
      ++pos;
      continue;
    }
    if (json[pos] == '}') {
      return {};
    }
    return {};
  }
}

bool shouldPreemptCdpMessageInInterrupt(std::string_view json) {
  const std::string_view method = extractTopLevelCdpMethod(json);
  if (method.empty()) {
    return false;
  }
  // Only break-in / non-reentrant control commands preempt inside
  // RequestInterrupt. Regular commands (Runtime.evaluate, Runtime.disable,
  // Debugger.removeBreakpoint, etc.) preserve strict per-session FIFO order
  // on MessageQueueThread and inside runMessageLoopOnPause.
  return method == "Debugger.pause" || method == "Debugger.enable" ||
      method == "Runtime.terminateExecution" || method == "Profiler.enable" ||
      method == "Profiler.start" || method == "Profiler.stop" ||
      method == "Profiler.setSamplingInterval";
}

v8_inspector::StringView toInspectorStringView(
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

std::string inspectorStringViewToUtf8(const v8_inspector::StringView& view) {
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

std::string serializeCpuProfileToJson(const v8::CpuProfile* profile) {
  if (profile == nullptr) {
    return {};
  }
  std::vector<const v8::CpuProfileNode*> nodes;
  collectProfileNodes(profile->GetTopDownRoot(), nodes);

  std::string out;
  out.reserve(
      nodes.size() * 128 +
      static_cast<size_t>(profile->GetSamplesCount()) * 16 + 128);
  out += "{\"nodes\":[";
  for (size_t i = 0; i < nodes.size(); ++i) {
    if (i > 0) {
      out.push_back(',');
    }
    const v8::CpuProfileNode* node = nodes[i];
    const int rawLine = node->GetLineNumber();
    const int rawCol = node->GetColumnNumber();
    const int lineNumber =
        rawLine != v8::CpuProfileNode::kNoLineNumberInfo && rawLine > 0
        ? rawLine - 1
        : -1;
    const int columnNumber =
        rawCol != v8::CpuProfileNode::kNoColumnNumberInfo && rawCol > 0
        ? rawCol - 1
        : -1;
    const int rawScriptId = node->GetScriptId();
    const int scriptId = rawScriptId > 0 ? rawScriptId : 0;
    const char* fnName = node->GetFunctionNameStr();
    const char* url = node->GetScriptResourceNameStr();

    out += "{\"id\":";
    out += std::to_string(node->GetNodeId());
    out += ",\"callFrame\":{\"functionName\":";
    appendJsonString(out, fnName != nullptr ? fnName : "");
    out += ",\"scriptId\":\"";
    out += std::to_string(scriptId);
    out += "\",\"url\":";
    appendJsonString(out, url != nullptr ? url : "");
    out += ",\"lineNumber\":";
    out += std::to_string(lineNumber);
    out += ",\"columnNumber\":";
    out += std::to_string(columnNumber);
    out += "},\"hitCount\":";
    out += std::to_string(node->GetHitCount());

    const int childCount = node->GetChildrenCount();
    if (childCount > 0) {
      out += ",\"children\":[";
      for (int c = 0; c < childCount; ++c) {
        if (c > 0) {
          out.push_back(',');
        }
        out += std::to_string(node->GetChild(c)->GetNodeId());
      }
      out.push_back(']');
    }

    const char* bailout = node->GetBailoutReason();
    if (bailout != nullptr && bailout[0] != '\0' &&
        std::strcmp(bailout, "no reason") != 0) {
      out += ",\"deoptReason\":";
      appendJsonString(out, bailout);
    }

    const unsigned int hitLines = node->GetHitLineCount();
    if (hitLines > 0) {
      std::vector<v8::CpuProfileNode::LineTick> ticks(hitLines);
      if (node->GetLineTicks(ticks.data(), hitLines)) {
        std::map<int, unsigned int> byLine;
        for (const auto& tick : ticks) {
          byLine[tick.line] += tick.hit_count;
        }
        if (!byLine.empty()) {
          out += ",\"positionTicks\":[";
          bool first = true;
          for (const auto& [line, count] : byLine) {
            if (!first) {
              out.push_back(',');
            }
            first = false;
            out += "{\"line\":";
            out += std::to_string(line);
            out += ",\"ticks\":";
            out += std::to_string(count);
            out.push_back('}');
          }
          out.push_back(']');
        }
      }
    }

    out.push_back('}');
  }

  const int64_t startTime = profile->GetStartTime();
  const int64_t endTime = profile->GetEndTime();
  out += "],\"startTime\":";
  out += std::to_string(startTime);
  out += ",\"endTime\":";
  out += std::to_string(endTime);

  const int sampleCount = profile->GetSamplesCount();
  out += ",\"samples\":[";
  for (int i = 0; i < sampleCount; ++i) {
    if (i > 0) {
      out.push_back(',');
    }
    const v8::CpuProfileNode* sample = profile->GetSample(i);
    out += std::to_string(sample != nullptr ? sample->GetNodeId() : 0u);
  }
  out += "],\"timeDeltas\":[";
  int64_t prevTs = startTime;
  for (int i = 0; i < sampleCount; ++i) {
    if (i > 0) {
      out.push_back(',');
    }
    const int64_t ts = profile->GetSampleTimestamp(i);
    const int64_t delta = ts >= prevTs ? (ts - prevTs) : 0;
    if (ts > prevTs) {
      prevTs = ts;
    }
    out += std::to_string(delta);
  }
  out += "]}";
  return out;
}

struct V8InspectorHost::DirectSession {
  uint64_t id{0};
  std::mutex channelMutex;
  bool disconnected{false};
  SendToClientFn onMessage;
  OnDetachedFn onDetached;

  // JS-thread-only state.
  bool inspectorAcquired{false};
  std::unique_ptr<DirectChannel> channel;
  std::shared_ptr<v8_inspector::V8InspectorSession> v8Session;
};

class V8InspectorHost::DirectChannel final
    : public v8_inspector::V8Inspector::Channel {
 public:
  explicit DirectChannel(std::shared_ptr<DirectSession> session)
      : session_(std::move(session)) {}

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
    deliver(inspectorStringViewToUtf8(message->string()));
  }

  void flushProtocolNotifications() override {}

 private:
  void deliver(std::string_view json) {
    SendToClientFn onMessage;
    {
      std::lock_guard<std::mutex> lock(session_->channelMutex);
      if (session_->disconnected || !session_->onMessage) {
        return;
      }
      onMessage = session_->onMessage;
    }
    onMessage(json);
  }

  std::shared_ptr<DirectSession> session_;
};

class V8InspectorHost::ClientImpl final
    : public v8_inspector::V8InspectorClient {
 public:
  ClientImpl(V8InspectorHost& host, v8::Isolate* isolate)
      : host_(host), isolate_(isolate) {}

  void runMessageLoopOnPause(int /*contextGroupId*/) override {
    host_.runMessageLoopOnPause();
  }

  void quitMessageLoopOnPause() override {
    host_.quitMessageLoopOnPause();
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
  V8InspectorHost& host_;
  v8::Isolate* isolate_;
};

std::shared_ptr<V8InspectorHost> V8InspectorHost::create(
    jsi::Runtime& runtime,
    DispatchFn dispatch,
    std::function<void()> onTeardown) {
  auto host = std::shared_ptr<V8InspectorHost>(
      new V8InspectorHost(runtime, std::move(dispatch), std::move(onTeardown)));
  host->installBeforeDisposeHook();
  return host;
}

V8InspectorHost::V8InspectorHost(
    jsi::Runtime& runtime,
    DispatchFn dispatch,
    std::function<void()> onTeardown)
    : runtime_(runtime),
      interruptHandle_(getV8InterruptHandle(runtime)),
      defaultDispatch_(std::move(dispatch)),
      onTeardown_(std::move(onTeardown)),
      lastDispatch_(defaultDispatch_) {}

V8InspectorHost::~V8InspectorHost() {
  teardown();
}

void V8InspectorHost::installBeforeDisposeHook() {
  setBeforeDisposeHook(
      runtime_,
      [weakSelf = std::weak_ptr(shared_from_this())](
          v8::Isolate* isolate, v8::Local<v8::Context> ctx) {
        if (auto self = weakSelf.lock()) {
          self->teardownLocked(isolate, ctx);
        }
      });
}

bool V8InspectorHost::isShuttingDown() const {
  std::lock_guard<std::mutex> lock(queueMutex_);
  return shuttingDown_;
}

void V8InspectorHost::addBeforeInspectorDestroyObserver(
    std::function<void(v8::Isolate*, v8::Local<v8::Context>)> observer) {
  if (!observer) {
    return;
  }
  std::lock_guard<std::mutex> lock(queueMutex_);
  if (shuttingDown_) {
    return;
  }
  beforeInspectorDestroyObservers_.push_back(std::move(observer));
}

v8_inspector::V8Inspector* V8InspectorHost::acquireInspectorUserLocked(
    v8::Isolate* isolate,
    v8::Local<v8::Context> ctx) {
  ++inspectorUserCount_;
  {
    std::lock_guard<std::mutex> lock(queueMutex_);
    pendingInspectorTeardown_ = false;
  }
  if (!inspector_) {
    client_ = std::make_unique<ClientImpl>(*this, isolate);
    inspector_ = v8_inspector::V8Inspector::create(isolate, client_.get());
    std::u16string nameU16;
    inspector_->contextCreated(v8_inspector::V8ContextInfo(
        ctx, kContextGroupId, toInspectorStringView("main", nameU16)));
    setForegroundTaskHook(
        runtime_, [weakSelf = std::weak_ptr(shared_from_this())] {
          if (auto self = weakSelf.lock()) {
            self->onForegroundTaskPosted();
          }
        });
    inspectorActive_.store(true, std::memory_order_release);
  }
  return inspector_.get();
}

void V8InspectorHost::destroyInspectorNowLocked(v8::Local<v8::Context> ctx) {
  setForegroundTaskHook(runtime_, nullptr);
  if (inspector_) {
    inspector_->contextDestroyed(ctx);
    inspector_.reset();
  }
  client_.reset();
  inspectorActive_.store(false, std::memory_order_release);
}

void V8InspectorHost::maybeCompleteDeferredInspectorTeardownLocked(
    v8::Local<v8::Context> ctx) {
  bool shouldDestroy = false;
  {
    std::lock_guard<std::mutex> lock(queueMutex_);
    if (pendingInspectorTeardown_ && pauseQuitFlags_.empty() &&
        inspectorUserCount_ == 0 && !shuttingDown_) {
      pendingInspectorTeardown_ = false;
      shouldDestroy = true;
    }
  }
  if (shouldDestroy) {
    destroyInspectorNowLocked(ctx);
  }
}

void V8InspectorHost::releaseInspectorUserLocked(v8::Local<v8::Context> ctx) {
  if (inspectorUserCount_ > 0) {
    --inspectorUserCount_;
  }
  if (inspectorUserCount_ > 0 || !inspector_) {
    return;
  }
  bool inPauseLoop = false;
  {
    std::lock_guard<std::mutex> lock(queueMutex_);
    inPauseLoop = !pauseQuitFlags_.empty();
    if (inPauseLoop) {
      // Never free `inspector_` or `client_` while
      // `V8Debugger::handleProgramBreak` and
      // `ClientImpl::runMessageLoopOnPause` are active on the call stack. Exit
      // all pause loops first; teardown runs once the outermost pause frame has
      // unwound.
      pendingInspectorTeardown_ = true;
      quitAllPauseLoopsLocked();
    }
  }
  if (inPauseLoop) {
    return;
  }
  destroyInspectorNowLocked(ctx);
}

void V8InspectorHost::requestInterruptDrain() {
  if (!interruptHandle_) {
    return;
  }
  interruptHandle_->request(
      [weakSelf = std::weak_ptr(shared_from_this())](
          v8::Isolate* isolate, v8::Local<v8::Context> ctx) {
        if (auto self = weakSelf.lock()) {
          self->drainTasksFromInterrupt(isolate, ctx);
        }
      });
}

bool V8InspectorHost::enqueueTask(
    TaskFn task,
    bool preemptInInterrupt,
    DispatchFn fallbackDispatch) {
  bool needQueueDrain = false;
  bool needInterrupt = false;
  DispatchFn dispatch;
  {
    std::lock_guard<std::mutex> lock(queueMutex_);
    if (shuttingDown_) {
      return false;
    }
    if (fallbackDispatch) {
      lastDispatch_ = fallbackDispatch;
    }
    tasks_.push_back(QueuedTask{std::move(task), preemptInInterrupt});
    if (!pauseQuitFlags_.empty()) {
      pauseCv_.notify_one();
      return true;
    }
    if (!drainScheduled_) {
      dispatch = defaultDispatch_ ? defaultDispatch_ : lastDispatch_;
      if (dispatch) {
        drainScheduled_ = true;
        needQueueDrain = true;
      }
    }
    if (preemptInInterrupt) {
      needInterrupt = true;
    }
  }
  if (needQueueDrain && dispatch) {
    dispatch([weakSelf = std::weak_ptr(shared_from_this())] {
      if (auto self = weakSelf.lock()) {
        self->drainTasks();
      }
    });
  }
  if (needInterrupt) {
    requestInterruptDrain();
  }
  return true;
}

void V8InspectorHost::onForegroundTaskPosted() {
  DispatchFn dispatch;
  {
    std::lock_guard<std::mutex> lock(queueMutex_);
    if (shuttingDown_ || !pauseQuitFlags_.empty() ||
        foregroundDrainScheduled_) {
      return;
    }
    dispatch = defaultDispatch_ ? defaultDispatch_ : lastDispatch_;
    if (!dispatch) {
      return;
    }
    foregroundDrainScheduled_ = true;
  }
  dispatch([weakSelf = std::weak_ptr(shared_from_this())] {
    auto self = weakSelf.lock();
    if (!self) {
      return;
    }
    {
      std::lock_guard<std::mutex> lock(self->queueMutex_);
      self->foregroundDrainScheduled_ = false;
      if (self->shuttingDown_) {
        return;
      }
    }
    self->runtime_.drainMicrotasks(0);
  });
}

void V8InspectorHost::drainTasks() {
  for (;;) {
    TaskFn task;
    bool runDeferredTeardown = false;
    bool clearInterrupt = false;
    {
      std::lock_guard<std::mutex> lock(queueMutex_);
      if (shuttingDown_) {
        drainScheduled_ = false;
        return;
      }
      if (tasks_.empty()) {
        if (pendingInspectorTeardown_ && pauseQuitFlags_.empty()) {
          runDeferredTeardown = true;
        } else {
          drainScheduled_ = false;
          clearInterrupt = true;
        }
      } else {
        task = std::move(tasks_.front().fn);
        tasks_.pop_front();
        clearInterrupt = !pendingInspectorTeardown_ &&
            std::none_of(tasks_.begin(), tasks_.end(), [](const QueuedTask& q) {
              return q.preemptInInterrupt;
            });
      }
    }
    if (clearInterrupt && interruptHandle_) {
      interruptHandle_->clearPending();
    }
    if (!task && !runDeferredTeardown) {
      return;
    }
    withV8Scope(
        runtime_,
        [this, &task, runDeferredTeardown](
            v8::Isolate* isolate, v8::Local<v8::Context> ctx) {
          if (task) {
            task(isolate, ctx, /*inInterrupt=*/false);
          }
          if (runDeferredTeardown) {
            maybeCompleteDeferredInspectorTeardownLocked(ctx);
          }
        });
  }
}

void V8InspectorHost::drainTasksFromInterrupt(
    v8::Isolate* isolate,
    v8::Local<v8::Context> ctx) {
  for (;;) {
    TaskFn task;
    bool runDeferredTeardown = false;
    {
      std::lock_guard<std::mutex> lock(queueMutex_);
      if (shuttingDown_) {
        return;
      }
      auto it =
          std::find_if(tasks_.begin(), tasks_.end(), [](const QueuedTask& q) {
            return q.preemptInInterrupt;
          });
      if (it != tasks_.end()) {
        task = std::move(it->fn);
        tasks_.erase(it);
      } else if (pendingInspectorTeardown_ && pauseQuitFlags_.empty()) {
        runDeferredTeardown = true;
      } else {
        return;
      }
    }
    if (task) {
      task(isolate, ctx, /*inInterrupt=*/true);
    }
    if (runDeferredTeardown) {
      maybeCompleteDeferredInspectorTeardownLocked(ctx);
    }
  }
}

void V8InspectorHost::runMessageLoopOnPause() {
  bool quit = false;
  std::unique_lock<std::mutex> lock(queueMutex_);
  if (shuttingDown_) {
    return;
  }
  pauseQuitFlags_.push_back(&quit);
  while (!quit && !shuttingDown_) {
    while (!tasks_.empty() && !quit && !shuttingDown_) {
      auto task = std::move(tasks_.front().fn);
      tasks_.pop_front();
      lock.unlock();
      v8::Isolate* isolate = v8::Isolate::GetCurrent();
      v8::HandleScope handleScope(isolate);
      v8::Local<v8::Context> ctx = isolate->GetCurrentContext();
      task(isolate, ctx, /*inInterrupt=*/false);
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

  // Once the outermost pause loop unwinds, schedule any deferred inspector
  // teardown or remaining tasks onto MessageQueueThread (and RequestInterrupt
  // in case JS resumed into a tight loop).
  DispatchFn dispatch;
  bool needQueueDrain = false;
  bool needInterrupt = false;
  if (pauseQuitFlags_.empty() && !shuttingDown_ &&
      (pendingInspectorTeardown_ || !tasks_.empty())) {
    if (!drainScheduled_) {
      dispatch = defaultDispatch_ ? defaultDispatch_ : lastDispatch_;
      if (dispatch) {
        drainScheduled_ = true;
        needQueueDrain = true;
      }
    }
    if (pendingInspectorTeardown_ ||
        std::any_of(tasks_.begin(), tasks_.end(), [](const QueuedTask& q) {
          return q.preemptInInterrupt;
        })) {
      needInterrupt = true;
    }
  }
  lock.unlock();

  if (needQueueDrain && dispatch) {
    dispatch([weakSelf = std::weak_ptr(shared_from_this())] {
      if (auto self = weakSelf.lock()) {
        self->drainTasks();
      }
    });
  }
  if (needInterrupt) {
    requestInterruptDrain();
  }
}

void V8InspectorHost::quitMessageLoopOnPause() {
  std::lock_guard<std::mutex> lock(queueMutex_);
  if (!pauseQuitFlags_.empty()) {
    *pauseQuitFlags_.back() = true;
    pauseCv_.notify_all();
  }
}

void V8InspectorHost::quitAllPauseLoopsLocked() {
  for (bool* flag : pauseQuitFlags_) {
    *flag = true;
  }
  if (!pauseQuitFlags_.empty()) {
    pauseCv_.notify_all();
  }
}

bool V8InspectorHost::startSamplingProfileLocked(
    v8::Isolate* isolate,
    const std::string& title,
    int samplingIntervalUs) {
  if (isolate == nullptr || title.empty()) {
    return false;
  }
  v8::Local<v8::String> v8Title;
  if (!v8::String::NewFromUtf8(
           isolate,
           title.data(),
           v8::NewStringType::kNormal,
           static_cast<int>(title.size()))
           .ToLocal(&v8Title)) {
    return false;
  }
  const bool createdNow = (cpuProfiler_ == nullptr);
  if (createdNow) {
    cpuProfiler_ = v8::CpuProfiler::New(isolate);
    if (cpuProfiler_ == nullptr) {
      return false;
    }
    cpuProfilerActive_.store(true, std::memory_order_release);
  }
  if (activeProfiles_.empty()) {
    cpuProfiler_->SetSamplingInterval(
        samplingIntervalUs > 0 ? samplingIntervalUs : 100);
  }
  const v8::CpuProfilingStatus status = cpuProfiler_->StartProfiling(
      v8Title,
      v8::CpuProfilingMode::kCallerLineNumbers,
      /*record_samples=*/true);
  if (status != v8::CpuProfilingStatus::kStarted) {
    if (activeProfiles_.empty() && cpuProfiler_ != nullptr) {
      cpuProfiler_->Dispose();
      cpuProfiler_ = nullptr;
      cpuProfilerActive_.store(false, std::memory_order_release);
    }
    return false;
  }
  activeProfiles_.insert(title);
  return true;
}

void V8InspectorHost::stopSamplingProfileLocked(
    v8::Isolate* isolate,
    const std::string& title,
    const std::function<void(const v8::CpuProfile*)>& consumer) {
  if (cpuProfiler_ == nullptr || isolate == nullptr ||
      activeProfiles_.erase(title) == 0) {
    if (consumer) {
      consumer(nullptr);
    }
    return;
  }
  v8::Local<v8::String> v8Title;
  v8::CpuProfile* raw = nullptr;
  if (v8::String::NewFromUtf8(
          isolate,
          title.data(),
          v8::NewStringType::kNormal,
          static_cast<int>(title.size()))
          .ToLocal(&v8Title)) {
    raw = cpuProfiler_->StopProfiling(v8Title);
  }
  if (consumer) {
    consumer(raw);
  }
  if (raw != nullptr) {
    raw->Delete();
  }
  if (activeProfiles_.empty()) {
    cpuProfiler_->Dispose();
    cpuProfiler_ = nullptr;
    cpuProfilerActive_.store(false, std::memory_order_release);
  }
}

void V8InspectorHost::disposeCpuProfilerLocked(v8::Isolate* isolate) {
  if (cpuProfiler_ == nullptr) {
    return;
  }
  if (isolate != nullptr) {
    for (const auto& title : activeProfiles_) {
      v8::Local<v8::String> v8Title;
      if (v8::String::NewFromUtf8(
              isolate,
              title.data(),
              v8::NewStringType::kNormal,
              static_cast<int>(title.size()))
              .ToLocal(&v8Title)) {
        if (v8::CpuProfile* raw = cpuProfiler_->StopProfiling(v8Title)) {
          raw->Delete();
        }
      }
    }
  }
  activeProfiles_.clear();
  cpuProfiler_->Dispose();
  cpuProfiler_ = nullptr;
  cpuProfilerActive_.store(false, std::memory_order_release);
}

uint64_t V8InspectorHost::connectDirectSession(
    SendToClientFn onMessage,
    OnDetachedFn onDetached) {
  auto session = std::make_shared<DirectSession>();
  session->id = nextDirectSessionId_.fetch_add(1, std::memory_order_relaxed);
  session->onMessage = std::move(onMessage);
  session->onDetached = std::move(onDetached);
  {
    std::lock_guard<std::mutex> lock(queueMutex_);
    if (shuttingDown_) {
      return 0;
    }
    directSessions_[session->id] = session;
  }

  const bool queued = enqueueTask(
      [self = shared_from_this(), session](
          v8::Isolate* isolate, v8::Local<v8::Context> ctx, bool) {
        if (self->isShuttingDown()) {
          return;
        }
        {
          std::lock_guard<std::mutex> lock(session->channelMutex);
          if (session->disconnected) {
            return;
          }
        }
        v8_inspector::V8Inspector* inspector =
            self->acquireInspectorUserLocked(isolate, ctx);
        session->inspectorAcquired = true;
        session->channel = std::make_unique<DirectChannel>(session);
        session->v8Session = inspector->connectShared(
            kContextGroupId,
            session->channel.get(),
            v8_inspector::StringView(),
            v8_inspector::V8Inspector::kFullyTrusted,
            v8_inspector::V8Inspector::kNotWaitingForDebugger);
      },
      /*preemptInInterrupt=*/true);

  if (!queued) {
    std::lock_guard<std::mutex> lock(queueMutex_);
    directSessions_.erase(session->id);
    return 0;
  }
  return session->id;
}

void V8InspectorHost::sendDirectMessage(
    uint64_t sessionId,
    std::string utf8Json) {
  std::shared_ptr<DirectSession> session;
  {
    std::lock_guard<std::mutex> lock(queueMutex_);
    if (shuttingDown_) {
      return;
    }
    auto it = directSessions_.find(sessionId);
    if (it == directSessions_.end()) {
      return;
    }
    session = it->second;
  }

  const bool preempt = shouldPreemptCdpMessageInInterrupt(utf8Json);
  enqueueTask(
      [self = shared_from_this(), session, json = std::move(utf8Json)](
          v8::Isolate*, v8::Local<v8::Context>, bool inInterrupt) {
        if (self->isShuttingDown() || !session->v8Session) {
          return;
        }
        {
          std::lock_guard<std::mutex> lock(session->channelMutex);
          if (session->disconnected) {
            return;
          }
        }
        std::u16string jsonU16;
        session->v8Session->dispatchProtocolMessage(
            toInspectorStringView(json, jsonU16));
        if (!inInterrupt) {
          self->runtime_.drainMicrotasks();
        }
      },
      preempt);
}

void V8InspectorHost::disconnectDirectSession(uint64_t sessionId) {
  std::shared_ptr<DirectSession> session;
  {
    std::lock_guard<std::mutex> lock(queueMutex_);
    auto it = directSessions_.find(sessionId);
    if (it == directSessions_.end()) {
      return;
    }
    session = std::move(it->second);
    directSessions_.erase(it);
  }
  {
    std::lock_guard<std::mutex> lock(session->channelMutex);
    session->disconnected = true;
    session->onMessage = nullptr;
    session->onDetached = nullptr;
  }
  enqueueTask(
      [self = shared_from_this(), session](
          v8::Isolate*, v8::Local<v8::Context> ctx, bool) {
        if (session->v8Session) {
          session->v8Session->stop();
          session->v8Session.reset();
        }
        session->channel.reset();
        if (session->inspectorAcquired) {
          session->inspectorAcquired = false;
          self->releaseInspectorUserLocked(ctx);
        }
      },
      /*preemptInInterrupt=*/true);
}

void V8InspectorHost::detachAllDirectSessions() {
  std::vector<std::shared_ptr<DirectSession>> sessions;
  {
    std::lock_guard<std::mutex> lock(queueMutex_);
    if (shuttingDown_) {
      return;
    }
    for (auto& [_, session] : directSessions_) {
      sessions.push_back(std::move(session));
    }
    directSessions_.clear();
  }

  std::vector<OnDetachedFn> detachCallbacks;
  detachCallbacks.reserve(sessions.size());
  for (auto& session : sessions) {
    std::lock_guard<std::mutex> lock(session->channelMutex);
    session->disconnected = true;
    session->onMessage = nullptr;
    if (session->onDetached) {
      detachCallbacks.push_back(std::move(session->onDetached));
    }
  }

  // Enqueue session teardown + pause-loop exit on the JS thread so any active
  // `runMessageLoopOnPause` unwinds cleanly before `quitSynchronous()`.
  enqueueTask(
      [self = shared_from_this(), sessions = std::move(sessions)](
          v8::Isolate*, v8::Local<v8::Context> ctx, bool) {
        for (const auto& session : sessions) {
          if (session->v8Session) {
            session->v8Session->stop();
            session->v8Session.reset();
          }
          session->channel.reset();
          if (session->inspectorAcquired) {
            session->inspectorAcquired = false;
            self->releaseInspectorUserLocked(ctx);
          }
        }
        std::lock_guard<std::mutex> lock(self->queueMutex_);
        self->quitAllPauseLoopsLocked();
      },
      /*preemptInInterrupt=*/true);

  for (auto& cb : detachCallbacks) {
    if (cb) {
      cb();
    }
  }
}

bool V8InspectorHost::startCpuProfile(
    std::string title,
    int samplingIntervalUs) {
  if (title.empty()) {
    return false;
  }
  return enqueueTask(
      [self = shared_from_this(), title = std::move(title), samplingIntervalUs](
          v8::Isolate* isolate, v8::Local<v8::Context>, bool) {
        if (self->isShuttingDown()) {
          return;
        }
        self->startSamplingProfileLocked(isolate, title, samplingIntervalUs);
      },
      /*preemptInInterrupt=*/true);
}

void V8InspectorHost::stopCpuProfile(
    std::string title,
    std::function<void(std::string)> onDone) {
  if (!onDone) {
    return;
  }
  struct DoneGuard {
    std::function<void(std::string)> fn;
    std::atomic<bool> invoked{false};
    explicit DoneGuard(std::function<void(std::string)> f) : fn(std::move(f)) {}
    void complete(std::string payload) {
      if (!invoked.exchange(true, std::memory_order_acq_rel) && fn) {
        fn(std::move(payload));
      }
    }
    ~DoneGuard() {
      // Guarantees callers never hang if the runtime tears down before this
      // task executes.
      complete({});
    }
  };
  auto guard = std::make_shared<DoneGuard>(std::move(onDone));
  const bool queued = enqueueTask(
      [self = shared_from_this(), title = std::move(title), guard](
          v8::Isolate* isolate, v8::Local<v8::Context>, bool) {
        if (self->isShuttingDown()) {
          guard->complete({});
          return;
        }
        std::string json;
        self->stopSamplingProfileLocked(
            isolate, title, [&json](const v8::CpuProfile* raw) {
              if (raw != nullptr) {
                json = serializeCpuProfileToJson(raw);
              }
            });
        guard->complete(std::move(json));
      },
      /*preemptInInterrupt=*/true);
  if (!queued) {
    guard->complete({});
  }
}

void V8InspectorHost::teardownLocked(
    v8::Isolate* isolate,
    v8::Local<v8::Context> ctx) {
  std::vector<std::shared_ptr<DirectSession>> sessions;
  std::vector<std::function<void(v8::Isolate*, v8::Local<v8::Context>)>>
      observers;
  std::deque<QueuedTask> droppedTasks;
  std::function<void()> onTeardown;
  {
    std::lock_guard<std::mutex> lock(queueMutex_);
    if (shuttingDown_) {
      return;
    }
    shuttingDown_ = true;
    pendingInspectorTeardown_ = false;
    quitAllPauseLoopsLocked();
    droppedTasks.swap(tasks_);
    lastDispatch_ = nullptr;
    for (auto& [_, session] : directSessions_) {
      sessions.push_back(std::move(session));
    }
    directSessions_.clear();
    observers.swap(beforeInspectorDestroyObservers_);
    onTeardown = std::move(onTeardown_);
  }

  if (interruptHandle_) {
    interruptHandle_->clearPending();
  }

  std::vector<OnDetachedFn> detachCallbacks;
  detachCallbacks.reserve(sessions.size());
  for (auto& session : sessions) {
    {
      std::lock_guard<std::mutex> lock(session->channelMutex);
      session->disconnected = true;
      session->onMessage = nullptr;
      if (session->onDetached) {
        detachCallbacks.push_back(std::move(session->onDetached));
      }
    }
    if (session->v8Session) {
      session->v8Session->stop();
      session->v8Session.reset();
    }
    session->channel.reset();
    session->inspectorAcquired = false;
  }

  for (auto& observer : observers) {
    if (observer) {
      observer(isolate, ctx);
    }
  }

  disposeCpuProfilerLocked(isolate);

  inspectorUserCount_ = 0;
  destroyInspectorNowLocked(ctx);

  // Drop queued tasks outside lock so any DoneGuard destructors fire cleanly.
  droppedTasks.clear();

  if (onTeardown) {
    onTeardown();
  }
  for (auto& cb : detachCallbacks) {
    if (cb) {
      cb();
    }
  }
}

void V8InspectorHost::teardown() {
  std::lock_guard<std::mutex> teardownLock(teardownMutex_);
  if (isShuttingDown()) {
    return;
  }
  withV8Scope(
      runtime_, [this](v8::Isolate* isolate, v8::Local<v8::Context> ctx) {
        teardownLocked(isolate, ctx);
      });
}

} // namespace rngpui::v8engine
