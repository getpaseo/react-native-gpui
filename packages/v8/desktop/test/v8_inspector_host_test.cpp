#include "V8InspectorHost.h"
#include "V8Runtime.h"

#include <atomic>
#include <chrono>
#include <condition_variable>
#include <cstdio>
#include <deque>
#include <functional>
#include <future>
#include <memory>
#include <mutex>
#include <string>
#include <string_view>
#include <thread>
#include <vector>

namespace jsi = facebook::jsi;
using rngpui::v8engine::V8InspectorHost;

static int failures = 0;
#define EXPECT(cond)                                                      \
  do {                                                                    \
    if (!(cond)) {                                                        \
      std::fprintf(stderr, "FAIL %s:%d %s\n", __FILE__, __LINE__, #cond); \
      failures++;                                                         \
    }                                                                     \
  } while (0)

namespace {

class TestJsThread {
 public:
  TestJsThread() : thread_([this] { run(); }) {}
  ~TestJsThread() {
    stop();
  }

  void post(std::function<void()> fn) {
    {
      std::lock_guard<std::mutex> lock(mutex_);
      if (stopped_) {
        return;
      }
      queue_.push_back(std::move(fn));
    }
    cv_.notify_one();
  }

  void runSync(std::function<void()> fn) {
    if (std::this_thread::get_id() == thread_.get_id()) {
      fn();
      return;
    }
    std::promise<void> p;
    auto f = p.get_future();
    post([&] {
      fn();
      p.set_value();
    });
    f.get();
  }

  void stop() {
    {
      std::lock_guard<std::mutex> lock(mutex_);
      if (stopped_) {
        return;
      }
      stopped_ = true;
    }
    cv_.notify_all();
    if (thread_.joinable()) {
      thread_.join();
    }
  }

 private:
  void run() {
    for (;;) {
      std::function<void()> fn;
      {
        std::unique_lock<std::mutex> lock(mutex_);
        cv_.wait(lock, [this] { return stopped_ || !queue_.empty(); });
        if (stopped_ && queue_.empty()) {
          return;
        }
        fn = std::move(queue_.front());
        queue_.pop_front();
      }
      fn();
    }
  }

  std::mutex mutex_;
  std::condition_variable cv_;
  std::deque<std::function<void()>> queue_;
  bool stopped_{false};
  std::thread thread_;
};

class DirectRecorder {
 public:
  void push(std::string_view message) {
    {
      std::lock_guard<std::mutex> lock(mutex_);
      messages_.emplace_back(message);
    }
    cv_.notify_all();
  }

  std::string waitForSubstring(std::string_view needle) {
    std::unique_lock<std::mutex> lock(mutex_);
    bool ok = cv_.wait_for(lock, std::chrono::seconds(10), [&] {
      for (const auto& msg : messages_) {
        if (msg.find(needle) != std::string::npos) {
          return true;
        }
      }
      return false;
    });
    EXPECT(ok);
    if (!ok) {
      return {};
    }
    for (size_t i = 0; i < messages_.size(); ++i) {
      if (messages_[i].find(needle) != std::string::npos) {
        std::string found = std::move(messages_[i]);
        messages_.erase(messages_.begin() + static_cast<ptrdiff_t>(i));
        return found;
      }
    }
    return {};
  }

 private:
  std::mutex mutex_;
  std::condition_variable cv_;
  std::vector<std::string> messages_;
};

std::string extractJsonStringField(
    std::string_view json,
    std::string_view key) {
  std::string token = "\"";
  token.append(key);
  token += "\":\"";
  size_t pos = json.find(token);
  if (pos == std::string_view::npos) {
    return {};
  }
  pos += token.size();
  size_t end = json.find('"', pos);
  if (end == std::string_view::npos) {
    return {};
  }
  return std::string(json.substr(pos, end - pos));
}

} // namespace

int main() {
  // 1. Lazy initialization & full teardown when last session disconnects.
  {
    TestJsThread jsThread;
    std::unique_ptr<jsi::Runtime> runtime;
    std::shared_ptr<V8InspectorHost> host;
    auto dispatch = [&jsThread](std::function<void()> fn) {
      jsThread.post(std::move(fn));
    };

    jsThread.runSync([&] {
      runtime = rngpui::v8engine::makeV8Runtime();
      host = V8InspectorHost::create(*runtime, dispatch);
    });

    EXPECT(!host->isInspectorActive());
    EXPECT(!host->isCpuProfilerActive());

    DirectRecorder rec;
    std::atomic<int> detachedCount{0};
    uint64_t sid = host->connectDirectSession(
        [&rec](std::string_view msg) { rec.push(msg); },
        [&detachedCount]() { detachedCount.fetch_add(1); });
    EXPECT(sid != 0);

    host->sendDirectMessage(sid, R"({"id":1,"method":"Runtime.enable"})");
    EXPECT(!rec.waitForSubstring(R"("id":1)").empty());
    EXPECT(host->isInspectorActive());

    host->sendDirectMessage(
        sid,
        R"({"id":2,"method":"Runtime.evaluate","params":{"expression":"40 + 2"}})");
    std::string evalReply = rec.waitForSubstring(R"("id":2)");
    EXPECT(evalReply.find(R"("value":42)") != std::string::npos);

    host->disconnectDirectSession(sid);
    jsThread.runSync([] {});
    EXPECT(!host->isInspectorActive());
    EXPECT(detachedCount.load() == 0);

    // 2. Frozen-JS break-in via RequestInterrupt (even with zero inspector
    //    attached before the infinite loop begins).
    std::atomic<bool> enteredLoop{false};
    jsThread.runSync([&] {
      runtime->global().setProperty(
          *runtime,
          "__notifyLoopEntered",
          jsi::Function::createFromHostFunction(
              *runtime,
              jsi::PropNameID::forAscii(*runtime, "__notifyLoopEntered"),
              0,
              [&enteredLoop](
                  jsi::Runtime&, const jsi::Value&, const jsi::Value*, size_t)
                  -> jsi::Value {
                enteredLoop.store(true, std::memory_order_release);
                return jsi::Value::undefined();
              }));
    });

    std::promise<double> loopResult;
    auto loopFuture = loopResult.get_future();
    jsThread.post([&] {
      auto val = runtime->evaluateJavaScript(
          std::make_shared<jsi::StringBuffer>(R"(
            globalThis.__spin = true;
            (function frozenSpinLoop() {
              const localSecret = 1337;
              __notifyLoopEntered();
              while (globalThis.__spin) {
              }
              return localSecret;
            })();
          )"),
          "frozen_loop.js");
      loopResult.set_value(val.getNumber());
    });

    const auto spinWaitStart = std::chrono::steady_clock::now();
    while (!enteredLoop.load(std::memory_order_acquire)) {
      EXPECT(
          std::chrono::steady_clock::now() - spinWaitStart <
          std::chrono::seconds(5));
      std::this_thread::yield();
    }
    EXPECT(!host->isInspectorActive());

    DirectRecorder breakRec;
    uint64_t breakSid = host->connectDirectSession(
        [&breakRec](std::string_view msg) { breakRec.push(msg); }, []() {});
    EXPECT(breakSid != 0);
    host->sendDirectMessage(
        breakSid, R"({"id":10,"method":"Debugger.enable"})");
    EXPECT(!breakRec.waitForSubstring(R"("id":10)").empty());
    host->sendDirectMessage(breakSid, R"({"id":11,"method":"Debugger.pause"})");
    EXPECT(!breakRec.waitForSubstring(R"("id":11)").empty());

    std::string paused = breakRec.waitForSubstring(R"("Debugger.paused")");
    EXPECT(!paused.empty());
    EXPECT(paused.find("frozenSpinLoop") != std::string::npos);
    std::string callFrameId = extractJsonStringField(paused, "callFrameId");
    EXPECT(!callFrameId.empty());

    host->sendDirectMessage(
        breakSid,
        std::string(
            R"({"id":12,"method":"Debugger.evaluateOnCallFrame","params":{"callFrameId":")") +
            callFrameId + R"(","expression":"localSecret"}})");
    std::string secretReply = breakRec.waitForSubstring(R"("id":12)");
    EXPECT(secretReply.find(R"("value":1337)") != std::string::npos);

    host->sendDirectMessage(
        breakSid,
        std::string(
            R"({"id":13,"method":"Debugger.evaluateOnCallFrame","params":{"callFrameId":")") +
            callFrameId + R"(","expression":"globalThis.__spin = false"}})");
    EXPECT(!breakRec.waitForSubstring(R"("id":13)").empty());

    host->sendDirectMessage(
        breakSid, R"({"id":14,"method":"Debugger.resume"})");
    EXPECT(!breakRec.waitForSubstring(R"("id":14)").empty());

    EXPECT(
        loopFuture.wait_for(std::chrono::seconds(5)) ==
        std::future_status::ready);
    EXPECT(loopFuture.get() == 1337.0);

    host->disconnectDirectSession(breakSid);
    jsThread.runSync([] {});
    EXPECT(!host->isInspectorActive());

    // 3. Standalone .cpuprofile export in Release + non-collision with CDP
    //    Profiler.start / Profiler.stop.
    DirectRecorder profRec;
    uint64_t profSid = host->connectDirectSession(
        [&profRec](std::string_view msg) { profRec.push(msg); }, []() {});
    host->sendDirectMessage(profSid, R"({"id":20,"method":"Profiler.enable"})");
    EXPECT(!profRec.waitForSubstring(R"("id":20)").empty());
    host->sendDirectMessage(profSid, R"({"id":21,"method":"Profiler.start"})");
    EXPECT(!profRec.waitForSubstring(R"("id":21)").empty());

    EXPECT(!host->isCpuProfilerActive());
    EXPECT(host->startCpuProfile("rn-gpui-trace-1", 100));
    jsThread.runSync([] {});
    EXPECT(host->isCpuProfilerActive());

    jsThread.runSync([&] {
      runtime->evaluateJavaScript(
          std::make_shared<jsi::StringBuffer>(R"(
            function cpuBurnTarget(n) {
              let sum = 0;
              for (let i = 0; i < n; i++) {
                sum += (i * 7) ^ (i >> 2);
              }
              return sum;
            }
            const end = Date.now() + 45;
            while (Date.now() < end) {
              cpuBurnTarget(4000);
            }
          )"),
          "cpu_burn.js");
    });

    std::promise<std::string> profilePromise;
    auto profileFuture = profilePromise.get_future();
    host->stopCpuProfile(
        "rn-gpui-trace-1", [&profilePromise](std::string json) {
          profilePromise.set_value(std::move(json));
        });
    EXPECT(
        profileFuture.wait_for(std::chrono::seconds(5)) ==
        std::future_status::ready);
    std::string cpuProfileJson = profileFuture.get();
    EXPECT(!cpuProfileJson.empty());
    EXPECT(cpuProfileJson.find(R"("nodes":[)") != std::string::npos);
    EXPECT(cpuProfileJson.find(R"("startTime":)") != std::string::npos);
    EXPECT(cpuProfileJson.find(R"("endTime":)") != std::string::npos);
    EXPECT(cpuProfileJson.find(R"("samples":[)") != std::string::npos);
    EXPECT(cpuProfileJson.find(R"("timeDeltas":[)") != std::string::npos);
    EXPECT(cpuProfileJson.find("cpuBurnTarget") != std::string::npos);
    EXPECT(!host->isCpuProfilerActive());

    // CDP Profiler.stop still succeeds independently.
    host->sendDirectMessage(profSid, R"({"id":22,"method":"Profiler.stop"})");
    std::string cdpProfileReply = profRec.waitForSubstring(R"("id":22)");
    EXPECT(cdpProfileReply.find(R"("profile":{)") != std::string::npos);
    EXPECT(cdpProfileReply.find(R"("nodes":[)") != std::string::npos);

    host->disconnectDirectSession(profSid);
    jsThread.runSync([] {});
    EXPECT(!host->isInspectorActive());

    // 4. Standalone cpuProfiler start/stop works mid-loop via RequestInterrupt.
    std::atomic<bool> profLoopEntered{false};
    std::atomic<bool> stopProfLoop{false};
    jsThread.runSync([&] {
      runtime->global().setProperty(
          *runtime,
          "__profLoopTick",
          jsi::Function::createFromHostFunction(
              *runtime,
              jsi::PropNameID::forAscii(*runtime, "__profLoopTick"),
              0,
              [&profLoopEntered, &stopProfLoop](
                  jsi::Runtime&, const jsi::Value&, const jsi::Value*, size_t)
                  -> jsi::Value {
                profLoopEntered.store(true, std::memory_order_release);
                return jsi::Value(
                    !stopProfLoop.load(std::memory_order_acquire));
              }));
    });
    std::promise<void> profLoopDone;
    auto profLoopDoneFuture = profLoopDone.get_future();
    jsThread.post([&] {
      runtime->evaluateJavaScript(
          std::make_shared<jsi::StringBuffer>(R"(
            (function tightProfiledLoop() {
              let x = 0;
              while (__profLoopTick()) {
                for (let i = 0; i < 2000; i++) x += i;
              }
              return x;
            })();
          )"),
          "tight_profile.js");
      profLoopDone.set_value();
    });
    while (!profLoopEntered.load(std::memory_order_acquire)) {
      std::this_thread::yield();
    }
    EXPECT(host->startCpuProfile("tight-loop", 100));
    const auto activeDeadline =
        std::chrono::steady_clock::now() + std::chrono::seconds(5);
    while (!host->isCpuProfilerActive() &&
           std::chrono::steady_clock::now() < activeDeadline) {
      std::this_thread::yield();
    }
    EXPECT(host->isCpuProfilerActive());
    std::promise<std::string> tightProfilePromise;
    auto tightProfileFuture = tightProfilePromise.get_future();
    host->stopCpuProfile(
        "tight-loop", [&tightProfilePromise](std::string json) {
          tightProfilePromise.set_value(std::move(json));
        });
    EXPECT(
        tightProfileFuture.wait_for(std::chrono::seconds(5)) ==
        std::future_status::ready);
    std::string tightJson = tightProfileFuture.get();
    EXPECT(tightJson.find(R"("nodes":[)") != std::string::npos);
    EXPECT(!host->isCpuProfilerActive());
    stopProfLoop.store(true, std::memory_order_release);
    EXPECT(
        profLoopDoneFuture.wait_for(std::chrono::seconds(5)) ==
        std::future_status::ready);

    // 5. Reload teardown via beforeDisposeHook (~V8Runtime) detaches sessions
    //    cleanly without dangling pointers, and a reloaded runtime attaches
    //    new sessions cleanly.
    DirectRecorder reloadRec;
    std::promise<void> detachedPromise;
    auto detachedFuture = detachedPromise.get_future();
    uint64_t reloadSid = host->connectDirectSession(
        [&reloadRec](std::string_view msg) { reloadRec.push(msg); },
        [&detachedPromise]() { detachedPromise.set_value(); });
    host->sendDirectMessage(
        reloadSid, R"({"id":30,"method":"Runtime.enable"})");
    EXPECT(!reloadRec.waitForSubstring(R"("id":30)").empty());
    EXPECT(host->isInspectorActive());

    // Destroy V8Runtime directly while `host` is still held — exercises
    // beforeDisposeHook teardown path on reload.
    jsThread.runSync([&] { runtime.reset(); });
    EXPECT(
        detachedFuture.wait_for(std::chrono::seconds(5)) ==
        std::future_status::ready);
    EXPECT(!host->isInspectorActive());
    EXPECT(host->isShuttingDown());

    // Stale calls on the torn-down host must be safe no-ops.
    host->sendDirectMessage(
        reloadSid, R"({"id":31,"method":"Runtime.enable"})");
    host->disconnectDirectSession(reloadSid);
    EXPECT(host->connectDirectSession([](std::string_view) {}, []() {}) == 0);
    host.reset();

    // Reloaded runtime accepts a fresh session cleanly.
    jsThread.runSync([&] {
      runtime = rngpui::v8engine::makeV8Runtime();
      host = V8InspectorHost::create(*runtime, dispatch);
    });
    EXPECT(!host->isInspectorActive());
    DirectRecorder freshRec;
    uint64_t freshSid = host->connectDirectSession(
        [&freshRec](std::string_view msg) { freshRec.push(msg); }, []() {});
    EXPECT(freshSid != 0);
    host->sendDirectMessage(
        freshSid,
        R"({"id":40,"method":"Runtime.evaluate","params":{"expression":"6 * 7"}})");
    std::string freshReply = freshRec.waitForSubstring(R"("id":40)");
    EXPECT(freshReply.find(R"("value":42)") != std::string::npos);

    host->disconnectDirectSession(freshSid);
    jsThread.runSync([] {});
    EXPECT(!host->isInspectorActive());
    jsThread.stop();
    host.reset();
    runtime.reset();
  }

  std::printf("v8_inspector_host_test: %s\n", failures ? "FAILED" : "ok");
  return failures ? 1 : 0;
}
