#include "V8Runtime.h"
#include "V8RuntimeTargetDelegate.h"

#include <folly/dynamic.h>
#include <folly/json.h>
#include <jsinspector-modern/RuntimeAgent.h>
#include <jsinspector-modern/RuntimeTarget.h>
#include <jsinspector-modern/SessionState.h>
#include <jsinspector-modern/cdp/CdpJson.h>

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
#include <thread>
#include <vector>

namespace jsi = facebook::jsi;
namespace jsinspector = facebook::react::jsinspector_modern;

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
      std::lock_guard lock(mutex_);
      if (stopped_)
        return;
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
      std::lock_guard lock(mutex_);
      if (stopped_)
        return;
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
        std::unique_lock lock(mutex_);
        cv_.wait(lock, [this] { return stopped_ || !queue_.empty(); });
        if (stopped_ && queue_.empty())
          return;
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

class MessageRecorder {
 public:
  jsinspector::FrontendChannel channel() {
    return [this](std::string_view message) {
      folly::dynamic parsed = folly::parseJson(message);
      {
        std::lock_guard lock(mutex_);
        messages_.push_back(std::move(parsed));
      }
      cv_.notify_all();
    };
  }

  folly::dynamic waitForResponse(jsinspector::cdp::RequestId id) {
    std::unique_lock lock(mutex_);
    bool ok = cv_.wait_for(lock, std::chrono::seconds(10), [&] {
      for (const auto& m : messages_) {
        if (m.count("id") && m["id"].isInt() && m["id"].asInt() == id) {
          return true;
        }
      }
      return false;
    });
    EXPECT(ok);
    if (!ok)
      return folly::dynamic::object();
    for (size_t i = 0; i < messages_.size(); ++i) {
      if (messages_[i].count("id") && messages_[i]["id"].isInt() &&
          messages_[i]["id"].asInt() == id) {
        auto res = std::move(messages_[i]);
        messages_.erase(messages_.begin() + static_cast<ptrdiff_t>(i));
        return res;
      }
    }
    return folly::dynamic::object();
  }

  folly::dynamic waitForNotification(const std::string& method) {
    std::unique_lock lock(mutex_);
    bool ok = cv_.wait_for(lock, std::chrono::seconds(10), [&] {
      for (const auto& m : messages_) {
        if (m.count("method") && m["method"].isString() &&
            m["method"].asString() == method) {
          return true;
        }
      }
      return false;
    });
    EXPECT(ok);
    if (!ok)
      return folly::dynamic::object();
    for (size_t i = 0; i < messages_.size(); ++i) {
      if (messages_[i].count("method") && messages_[i]["method"].isString() &&
          messages_[i]["method"].asString() == method) {
        auto res = std::move(messages_[i]);
        messages_.erase(messages_.begin() + static_cast<ptrdiff_t>(i));
        return res;
      }
    }
    return folly::dynamic::object();
  }

  std::vector<folly::dynamic> drainNotifications(const std::string& method) {
    std::lock_guard lock(mutex_);
    std::vector<folly::dynamic> out;
    for (auto it = messages_.begin(); it != messages_.end();) {
      if (it->count("method") && (*it)["method"].isString() &&
          (*it)["method"].asString() == method) {
        out.push_back(std::move(*it));
        it = messages_.erase(it);
      } else {
        ++it;
      }
    }
    return out;
  }

 private:
  std::mutex mutex_;
  std::condition_variable cv_;
  std::vector<folly::dynamic> messages_;
};

jsinspector::cdp::PreparsedRequest makeReq(
    jsinspector::cdp::RequestId id,
    const std::string& method,
    folly::dynamic params = folly::dynamic::object()) {
  return jsinspector::cdp::PreparsedRequest{
      .id = id,
      .method = method,
      .params = std::move(params),
  };
}

} // namespace

int main() {
  TestJsThread jsThread;
  std::unique_ptr<jsi::Runtime> runtime;
  std::unique_ptr<rngpui::v8engine::V8RuntimeTargetDelegate> delegate;

  jsThread.runSync([&] {
    runtime = rngpui::v8engine::makeV8Runtime();
    delegate =
        std::make_unique<rngpui::v8engine::V8RuntimeTargetDelegate>(*runtime);
  });

  auto executor = [&jsThread,
                   &runtime](std::function<void(jsi::Runtime&)>&& cb) {
    jsThread.post([&runtime, cb = std::move(cb)]() mutable {
      if (runtime) {
        cb(*runtime);
      }
    });
  };

  MessageRecorder recorder;
  jsinspector::SessionState sessionState;
  jsinspector::ExecutionContextDescription ctxDesc{
      .id = 1,
      .origin = "",
      .name = "main",
      .uniqueId = std::nullopt,
  };

  auto agent = delegate->createAgentDelegate(
      recorder.channel(), sessionState, nullptr, ctxDesc, executor);
  EXPECT(agent != nullptr);

  // Unknown/host domains must fall through (return false).
  EXPECT(!agent->handleRequest(makeReq(900, "Log.enable")));
  EXPECT(!agent->handleRequest(makeReq(901, "Network.enable")));
  EXPECT(!agent->handleRequest(makeReq(902, "Foobar.unknownMethod")));

  // 1. Runtime.enable + Runtime.evaluate (math + UTF-8)
  sessionState.isRuntimeDomainEnabled = true;
  EXPECT(agent->handleRequest(makeReq(1, "Runtime.enable")));
  auto r1 = recorder.waitForResponse(1);
  EXPECT(r1.count("result") != 0 && !r1.count("error"));

  EXPECT(agent->handleRequest(makeReq(
      2,
      "Runtime.evaluate",
      folly::dynamic::object("expression", "1 + 1")("contextId", 1))));
  auto r2 = recorder.waitForResponse(2);
  EXPECT(r2["result"]["result"]["type"] == "number");
  EXPECT(r2["result"]["result"]["value"] == 2);

  EXPECT(agent->handleRequest(makeReq(
      3,
      "Runtime.evaluate",
      folly::dynamic::object("expression", "'héllo 🚀'"))));
  auto r3 = recorder.waitForResponse(3);
  EXPECT(r3["result"]["result"]["type"] == "string");
  EXPECT(r3["result"]["result"]["value"] == "héllo 🚀");

  // 2. Profiler (CPU flamegraph)
  EXPECT(agent->handleRequest(makeReq(4, "Profiler.enable")));
  EXPECT(!recorder.waitForResponse(4).count("error"));
  EXPECT(agent->handleRequest(makeReq(5, "Profiler.start")));
  EXPECT(!recorder.waitForResponse(5).count("error"));

  jsThread.runSync([&] {
    runtime->evaluateJavaScript(
        std::make_shared<jsi::StringBuffer>(R"(
        function v8CpuBurnWork(n) {
          let acc = 0;
          for (let i = 0; i < n; i++) {
            acc += (i * 3) ^ (i >> 1);
          }
          return acc;
        }
        const deadline = Date.now() + 40;
        while (Date.now() < deadline) {
          v8CpuBurnWork(5000);
        }
      )"),
        "cpu_test.js");
  });

  EXPECT(agent->handleRequest(makeReq(6, "Profiler.stop")));
  auto r6 = recorder.waitForResponse(6);
  EXPECT(!r6.count("error"));
  EXPECT(r6["result"]["profile"]["nodes"].isArray());
  EXPECT(r6["result"]["profile"]["nodes"].size() > 0);
  EXPECT(r6["result"]["profile"]["samples"].isArray());
  EXPECT(r6["result"]["profile"]["samples"].size() > 0);

  // 3. HeapProfiler (heap snapshot streaming + allocation sampling)
  EXPECT(agent->handleRequest(makeReq(7, "HeapProfiler.enable")));
  EXPECT(!recorder.waitForResponse(7).count("error"));

  jsThread.runSync([&] {
    runtime->evaluateJavaScript(
        std::make_shared<jsi::StringBuffer>(
            "globalThis.__heapTest = Array.from({length: 500}, (_, i) => ({k: i}));"),
        "heap_test.js");
  });

  EXPECT(agent->handleRequest(makeReq(
      8,
      "HeapProfiler.takeHeapSnapshot",
      folly::dynamic::object("reportProgress", false))));
  auto r8 = recorder.waitForResponse(8);
  EXPECT(!r8.count("error"));
  auto chunks =
      recorder.drainNotifications("HeapProfiler.addHeapSnapshotChunk");
  EXPECT(!chunks.empty());
  std::string snapshotJson;
  for (const auto& chunk : chunks) {
    snapshotJson += chunk["params"]["chunk"].asString();
  }
  folly::dynamic parsedSnapshot = folly::parseJson(snapshotJson);
  EXPECT(parsedSnapshot.isObject());
  EXPECT(parsedSnapshot.count("snapshot") != 0);
  EXPECT(parsedSnapshot.count("nodes") != 0);
  EXPECT(parsedSnapshot.count("edges") != 0);
  EXPECT(parsedSnapshot.count("strings") != 0);

  // 4. Debugger pause / evaluateOnCallFrame / resume (no deadlock!)
  sessionState.isDebuggerDomainEnabled = true;
  EXPECT(agent->handleRequest(makeReq(9, "Debugger.enable")));
  EXPECT(!recorder.waitForResponse(9).count("error"));

  std::promise<double> resumedValue;
  auto resumedFuture = resumedValue.get_future();
  jsThread.post([&] {
    auto val = runtime->evaluateJavaScript(
        std::make_shared<jsi::StringBuffer>(R"(
        (function testPauseFn() {
          const secret = 41;
          debugger;
          return secret + 1;
        })()
      )"),
        "debug_test.js");
    resumedValue.set_value(val.getNumber());
  });

  auto paused = recorder.waitForNotification("Debugger.paused");
  EXPECT(paused["params"]["callFrames"].isArray());
  EXPECT(paused["params"]["callFrames"].size() > 0);
  std::string callFrameId =
      paused["params"]["callFrames"][0]["callFrameId"].asString();

  EXPECT(agent->handleRequest(makeReq(
      10,
      "Debugger.evaluateOnCallFrame",
      folly::dynamic::object("callFrameId", callFrameId)(
          "expression", "secret + 100"))));
  auto r10 = recorder.waitForResponse(10);
  EXPECT(r10["result"]["result"]["value"] == 141);

  EXPECT(agent->handleRequest(makeReq(11, "Debugger.resume")));
  EXPECT(!recorder.waitForResponse(11).count("error"));
  EXPECT(resumedFuture.get() == 42.0);

  // 5. Sampling profiler (called off the JS thread, matching RuntimeTarget)
  EXPECT(delegate->supportsConsole());
  delegate->enableSamplingProfiler();
  jsThread.runSync([&] {
    runtime->evaluateJavaScript(
        std::make_shared<jsi::StringBuffer>(R"(
        function sampleFn() {
          let s = 0;
          for (let i = 0; i < 10000; i++) s += i;
          return s;
        }
        const until = Date.now() + 30;
        while (Date.now() < until) sampleFn();
      )"),
        "sampling_test.js");
  });
  delegate->disableSamplingProfiler();
  auto profile = delegate->collectSamplingProfile();
  EXPECT(profile.runtimeName == "V8");
  EXPECT(!profile.samples.empty());

  // 6. ExportedState + reload with new contextId (2), torn down off the JS
  // thread
  auto exported = agent->getExportedState();
  EXPECT(exported != nullptr);
  agent.reset();

  jsThread.stop();
  delegate.reset();
  runtime.reset();

  // Reload simulation with ExecutionContextDescription.id = 2 + RuntimeTarget
  TestJsThread jsThread2;
  jsThread2.runSync([&] {
    runtime = rngpui::v8engine::makeV8Runtime();
    delegate =
        std::make_unique<rngpui::v8engine::V8RuntimeTargetDelegate>(*runtime);
  });
  auto executor2 = [&jsThread2,
                    &runtime](std::function<void(jsi::Runtime&)>&& cb) {
    jsThread2.post([&runtime, cb = std::move(cb)]() mutable {
      if (runtime) {
        cb(*runtime);
      }
    });
  };
  MessageRecorder recorder2;
  jsinspector::ExecutionContextDescription ctxDesc2{
      .id = 2,
      .origin = "",
      .name = "main",
      .uniqueId = std::nullopt,
  };
  auto agent2 = delegate->createAgentDelegate(
      recorder2.channel(),
      sessionState,
      std::move(exported),
      ctxDesc2,
      executor2);
  EXPECT(agent2->handleRequest(makeReq(
      12,
      "Runtime.evaluate",
      folly::dynamic::object("expression", "21 * 2")("contextId", 2))));
  auto r12 = recorder2.waitForResponse(12);
  EXPECT(r12["result"]["result"]["value"] == 42);
  // V8's duplicate Runtime.executionContextCreated must be suppressed.
  EXPECT(
      recorder2.drainNotifications("Runtime.executionContextCreated").empty());
  agent2.reset();

  // 7. Full RuntimeTarget integration (console forwarding without duplicates)
  std::shared_ptr<jsinspector::RuntimeTarget> runtimeTarget;
  auto selfExecutor = [&jsThread2, &runtimeTarget](std::function<void()>&& cb) {
    jsThread2.post([weakTarget = std::weak_ptr(runtimeTarget),
                    cb = std::move(cb)]() mutable {
      if (!weakTarget.expired()) {
        cb();
      }
    });
  };
  runtimeTarget = jsinspector::RuntimeTarget::create(
      ctxDesc2, *delegate, executor2, selfExecutor);
  jsThread2.runSync([] {});

  MessageRecorder recorder3;
  jsinspector::SessionState sessionState3;
  auto runtimeAgent =
      runtimeTarget->createAgent(recorder3.channel(), sessionState3);
  EXPECT(runtimeAgent != nullptr);
  EXPECT(runtimeAgent->handleRequest(makeReq(20, "Runtime.enable")));
  auto r20 = recorder3.waitForResponse(20);
  EXPECT(!r20.count("error"));

  jsThread2.runSync([&] {
    runtime->evaluateJavaScript(
        std::make_shared<jsi::StringBuffer>("console.log('hi v8', 42);"),
        "console_test.js");
  });
  auto firstConsole = recorder3.waitForNotification("Runtime.consoleAPICalled");
  EXPECT(firstConsole["params"]["type"] == "log");
  EXPECT(firstConsole["params"]["args"].isArray());
  EXPECT(firstConsole["params"]["args"].size() == 2);
  EXPECT(firstConsole["params"]["args"][0]["value"] == "hi v8");
  EXPECT(firstConsole["params"]["args"][1]["value"] == 42);
  EXPECT(firstConsole["params"].count("stackTrace") != 0);
  // Ensure no second duplicate Runtime.consoleAPICalled notification was sent.
  jsThread2.runSync([] {});
  EXPECT(recorder3.drainNotifications("Runtime.consoleAPICalled").empty());

  runtimeAgent.reset();
  runtimeTarget.reset();
  jsThread2.stop();
  delegate.reset();
  runtime.reset();

  std::printf("v8_inspector_test: %s\n", failures ? "FAILED" : "ok");
  return failures ? 1 : 0;
}
