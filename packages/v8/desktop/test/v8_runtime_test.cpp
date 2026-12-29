// Smoke test for the V8 JSI runtime: build with scripts/test-runtime.sh.
#include "V8Runtime.h"
#include "V8RuntimeInternal.h"

#include <sys/wait.h>
#include <unistd.h>

#include <atomic>
#include <cassert>
#include <cerrno>
#include <chrono>
#include <condition_variable>
#include <cstdio>
#include <cstdlib>
#include <cstring>
#include <mutex>
#include <string>
#include <thread>
#include <vector>

namespace jsi = facebook::jsi;

static int failures = 0;
#define EXPECT(cond)                                                      \
  do {                                                                    \
    if (!(cond)) {                                                        \
      std::fprintf(stderr, "FAIL %s:%d %s\n", __FILE__, __LINE__, #cond); \
      failures++;                                                         \
    }                                                                     \
  } while (0)

static jsi::Value eval(jsi::Runtime& rt, const char* code) {
  return rt.evaluateJavaScript(
      std::make_shared<jsi::StringBuffer>(code), "test.js");
}

static int runExitWhileRunningChild() {
  // Match production V8 flags so concurrent marking and recompilation run
  // alongside the main thread during std::exit().
  ::unsetenv("RN_GPUI_V8_FLAGS");

  // Intentionally leak the runtime across std::exit(0), mirroring macOS
  // -[NSApplication terminate:] exiting while MessageQueue still runs V8.
  auto* rt = rngpui::v8engine::makeV8Runtime().release();
  jsi::Runtime& r = *rt;

  // Register hooks after platform init so ForegroundTaskHookRegistry constructs
  // after V8PlatformWrapper and would be destroyed before it at exit if stored
  // as a function-local static with a non-trivial destructor.
  rngpui::v8engine::setForegroundTaskHook(r, [] {});
  rngpui::v8engine::enableIdleCompaction(
      r, [](std::function<void()>) {}, 5000);

  std::atomic<int> iterations{0};
  std::mutex readyMutex;
  std::condition_variable readyCv;
  bool ready = false;

  std::thread worker([&] {
    std::string payload = "{\"items\":[";
    for (int i = 0; i < 64; i++) {
      if (i > 0) {
        payload += ",";
      }
      payload += "{\"id\":" + std::to_string(i) + ",\"text\":\"abcdefghij\"}";
    }
    payload += "]}";
    eval(
        r,
        "function hot(n) {"
        "  let acc = 0;"
        "  for (let i = 0; i < n; i++) acc += (i * 3) ^ (i >> 1);"
        "  return acc;"
        "}"
        "globalThis._keep = [];");
    for (;;) {
      eval(
          r,
          "for (let i = 0; i < 200; i++) {"
          "  _keep.push({i, s: 'x'.repeat(128) + i});"
          "}"
          "if (_keep.length > 2000) _keep.length = 0;"
          "hot(500);");
      jsi::Value::createFromJsonUtf8(
          r,
          reinterpret_cast<const uint8_t*>(payload.data()),
          payload.size());
      r.drainMicrotasks(0);
      if (iterations.fetch_add(1, std::memory_order_release) == 2) {
        {
          std::lock_guard<std::mutex> lock(readyMutex);
          ready = true;
        }
        readyCv.notify_one();
      }
    }
  });
  worker.detach();

  {
    std::unique_lock<std::mutex> lock(readyMutex);
    readyCv.wait(lock, [&] { return ready; });
  }
  std::exit(0);
}

static void testExitWhileRunning(char* selfPath) {
  constexpr int kIterations = 10;
  int crashed = 0;
  for (int i = 0; i < kIterations; i++) {
    const pid_t pid = ::fork();
    EXPECT(pid >= 0);
    if (pid < 0) {
      return;
    }
    if (pid == 0) {
      char flag[] = "--exit-while-running";
      char* args[] = {selfPath, flag, nullptr};
      ::execv(selfPath, args);
      std::_Exit(127);
    }
    int status = 0;
    pid_t waited = -1;
    do {
      waited = ::waitpid(pid, &status, 0);
    } while (waited == -1 && errno == EINTR);
    EXPECT(waited == pid);
    if (WIFSIGNALED(status)) {
      std::fprintf(
          stderr,
          "[v8-test] exit-while-running iter %d killed by signal %d (%s)\n",
          i,
          WTERMSIG(status),
          ::strsignal(WTERMSIG(status)));
      crashed++;
    } else if (!WIFEXITED(status) || WEXITSTATUS(status) != 0) {
      std::fprintf(
          stderr,
          "[v8-test] exit-while-running iter %d exited with status %d\n",
          i,
          WIFEXITED(status) ? WEXITSTATUS(status) : -1);
      crashed++;
    }
  }
  std::fprintf(
      stderr,
      "[v8-test] exit-while-running: %d/%d clean exits\n",
      kIterations - crashed,
      kIterations);
  EXPECT(crashed == 0);
}

struct Counter : jsi::HostObject {
  int n = 0;
  jsi::Value get(jsi::Runtime& rt, const jsi::PropNameID& name) override {
    if (name.utf8(rt) == "n")
      return n;
    if (name.utf8(rt) == "0")
      return 42;
    return jsi::Value::undefined();
  }
  void set(jsi::Runtime& rt, const jsi::PropNameID& name, const jsi::Value& v)
      override {
    if (name.utf8(rt) == "n")
      n = static_cast<int>(v.getNumber());
  }
  std::vector<jsi::PropNameID> getPropertyNames(jsi::Runtime& rt) override {
    return jsi::PropNameID::names(rt, "n");
  }
};

struct State : jsi::NativeState {
  int value;
  explicit State(int v) : value(v) {}
};

// TurboModule's shape: get() caches each value on a plain object whose
// prototype is this host object.
struct CachingModule : jsi::HostObject {
  std::unique_ptr<jsi::Object> representation;
  int gets = 0;
  jsi::Value get(jsi::Runtime& rt, const jsi::PropNameID& name) override {
    gets++;
    jsi::Value value(rt, jsi::String::createFromUtf8(rt, "v:" + name.utf8(rt)));
    representation->setProperty(rt, name, value);
    return value;
  }
};

int main(int argc, char** argv) {
  if (argc == 2 && std::strcmp(argv[1], "--exit-while-running") == 0) {
    return runExitWhileRunningChild();
  }
  auto rt = rngpui::v8engine::makeV8Runtime();
  jsi::Runtime& r = *rt;
  EXPECT(eval(r, "1 + 2").getNumber() == 3);
  EXPECT(eval(r, R"(
    function addOne(n) { return n + 1; }
    %PrepareFunctionForOptimization(addOne);
    addOne(1);
    addOne(2);
    %OptimizeFunctionOnNextCall(addOne);
    addOne(41) === 42 && %ActiveTierIsTurbofan(addOne);
  )")
             .getBool());
  EXPECT(eval(r, "'héllo'").getString(r).utf8(r) == "héllo");
  // host function
  auto add = jsi::Function::createFromHostFunction(
      r,
      jsi::PropNameID::forAscii(r, "add"),
      2,
      [](jsi::Runtime& rt, const jsi::Value&, const jsi::Value* a, size_t n)
          -> jsi::Value {
        if (n < 2)
          throw jsi::JSError(rt, "need two");
        return a[0].getNumber() + a[1].getNumber();
      });
  r.global().setProperty(r, "add", add);
  EXPECT(eval(r, "add(2, 5)").getNumber() == 7);
  EXPECT(
      eval(r, "try { add(1) } catch (e) { e.message }").getString(r).utf8(r) ==
      "need two");
  EXPECT(add.isHostFunction(r));
  EXPECT(
      !eval(r, "(function(){})").getObject(r).getFunction(r).isHostFunction(r));
  // JS error into C++
  bool threw = false;
  try {
    eval(r, "throw new TypeError('boom')");
  } catch (const jsi::JSError& e) {
    threw = true;
    EXPECT(std::string(e.getMessage()).find("boom") != std::string::npos);
  }
  EXPECT(threw);
  // host object
  auto counter = std::make_shared<Counter>();
  r.global().setProperty(
      r, "counter", jsi::Object::createFromHostObject(r, counter));
  eval(r, "counter.n = 5");
  EXPECT(counter->n == 5);
  EXPECT(eval(r, "counter.n + counter[0]").getNumber() == 47);
  EXPECT(eval(r, "Object.keys(counter).join()").getString(r).utf8(r) == "n");
  EXPECT(
      r.global().getPropertyAsObject(r, "counter").getHostObject<Counter>(r) ==
      counter);
  // native state
  jsi::Object o(r);
  o.setNativeState(r, std::make_shared<State>(9));
  EXPECT(o.hasNativeState<State>(r));
  EXPECT(o.getNativeState<State>(r)->value == 9);
  // microtasks
  eval(
      r,
      "globalThis.order = []; Promise.resolve().then(() => order.push('p')); order.push('s');");
  r.drainMicrotasks();
  EXPECT(eval(r, "order.join()").getString(r).utf8(r) == "s,p");
  auto cb = eval(r, "(() => { order.push('q') })").getObject(r).getFunction(r);
  r.queueMicrotask(cb);
  r.drainMicrotasks();
  EXPECT(eval(r, "order.join()").getString(r).utf8(r) == "s,p,q");
  // arrays, json, bigint, weak, prototype
  auto arr = eval(r, "[1, 'a', {x: 1}]").getObject(r).getArray(r);
  EXPECT(arr.size(r) == 3);
  EXPECT(arr.getValueAtIndex(r, 1).getString(r).utf8(r) == "a");
  auto json = jsi::Value::createFromJsonUtf8(
      r, reinterpret_cast<const uint8_t*>("{\"a\":[1,2]}"), 11);
  EXPECT(
      json.getObject(r).getProperty(r, "a").getObject(r).getArray(r).size(r) ==
      2);
  EXPECT(jsi::BigInt::fromInt64(r, -5).getInt64(r) == -5);
  EXPECT(jsi::BigInt::fromUint64(r, 255).toString(r, 16).utf8(r) == "ff");
  jsi::WeakObject weak(r, o);
  EXPECT(weak.lock(r).isObject());
  auto names = eval(r, "({a: 1, b: 2})").getObject(r).getPropertyNames(r);
  EXPECT(names.size(r) == 2);
  EXPECT(
      eval(
          r,
          "typeof Intl.DateTimeFormat === 'function' && new Intl.NumberFormat('en-US').format(1234.5)")
          .getString(r)
          .utf8(r) == "1,234.5");
  EXPECT(
      eval(
          r,
          "new Intl.DateTimeFormat('fr-FR', {month: 'long', timeZone: 'UTC'}).format(0)")
          .getString(r)
          .utf8(r) == "janvier");
  {
    auto module = std::make_shared<CachingModule>();
    module->representation = std::make_unique<jsi::Object>(r);
    jsi::Object host = jsi::Object::createFromHostObject(r, module);
    module->representation->setProperty(r, "__proto__", host);
    r.global().setProperty(r, "cachingModule", *module->representation);
    EXPECT(
        eval(r, "cachingModule.foo + ',' + cachingModule.foo")
            .getString(r)
            .utf8(r) == "v:foo,v:foo");
    EXPECT(module->gets == 1);
    module->representation.reset();
  }
  {
    // Released on another thread: freed later on this one.
    std::vector<jsi::Object> objects;
    for (int i = 0; i < 1000; i++)
      objects.emplace_back(r);
    std::thread([moved = std::move(objects)]() mutable {
      moved.clear();
    }).join();
    EXPECT(eval(r, "({a: 1}).a").getNumber() == 1);
    r.drainMicrotasks();
  }
  // GC with host objects alive and dead
  for (int i = 0; i < 20000; i++) {
    jsi::Object::createFromHostObject(r, std::make_shared<Counter>());
    jsi::Object x(r);
    x.setNativeState(r, std::make_shared<State>(i));
  }
  eval(r, "let a = []; for (let i = 0; i < 200000; i++) a.push({i}); a.length");
  // Default desktop isolate bounds old generation instead of using the 4 GB
  // default, unless overridden via RN_GPUI_V8_FLAGS.
  {
    v8::HeapStatistics stats{};
    rngpui::v8engine::withV8Scope(
        r, [&](v8::Isolate* isolate, v8::Local<v8::Context>) {
          isolate->GetHeapStatistics(&stats);
        });
    std::fprintf(
        stderr,
        "[v8-test] heap_size_limit=%zu MiB, total_heap_size=%zu KiB\n",
        stats.heap_size_limit() / (1024 * 1024),
        stats.total_heap_size() / 1024);
    const char* flags = std::getenv("RN_GPUI_V8_FLAGS");
    const bool hasOverride = flags &&
        (std::strstr(flags, "--max-old-space-size") ||
         std::strstr(flags, "--max_old_space_size"));
    if (!hasOverride) {
      EXPECT(stats.heap_size_limit() <= 512ULL * 1024 * 1024);
    } else {
      EXPECT(stats.heap_size_limit() > 640ULL * 1024 * 1024);
    }
  }
  // Active-session pressure heuristic: triggers kModerate once per cooldown for
  // bloated or high-physical heaps, and ignores small, tight, or in-cooldown
  // heaps.
  {
    constexpr size_t MiB = 1024ULL * 1024;
    rngpui::v8engine::ActivePressurePolicy policy;
    // Small heap even with 3x bloat must not trigger.
    EXPECT(!policy.shouldNotify({96 * MiB, 32 * MiB, 96 * MiB}, 10000));
    // Exactly at floor must not trigger.
    EXPECT(!policy.shouldNotify({128 * MiB, 64 * MiB, 128 * MiB}, 10000));
    // Above floor but tight (140 / 110 = 1.27x <= 1.5x) and physical <= 160 MiB
    // must not trigger.
    EXPECT(!policy.shouldNotify({140 * MiB, 110 * MiB, 140 * MiB}, 10000));
    // Above floor and bloated (140 / 80 = 1.75x > 1.5x) triggers.
    EXPECT(policy.shouldNotify({140 * MiB, 80 * MiB, 130 * MiB}, 10000));
    // Within 60s cooldown must not trigger again.
    EXPECT(!policy.shouldNotify({180 * MiB, 80 * MiB, 180 * MiB}, 69999));
    // Once cooldown elapses, bloated heap triggers again.
    EXPECT(policy.shouldNotify({140 * MiB, 80 * MiB, 130 * MiB}, 70000));
    // Tight heap with physical size > 160 MiB triggers after cooldown.
    EXPECT(!policy.shouldNotify({170 * MiB, 165 * MiB, 170 * MiB}, 129999));
    EXPECT(policy.shouldNotify({170 * MiB, 165 * MiB, 170 * MiB}, 130000));
    // External compaction notification resets cooldown.
    policy.recordNotification(200000);
    EXPECT(!policy.shouldNotify({180 * MiB, 80 * MiB, 180 * MiB}, 259999));
    EXPECT(policy.shouldNotify({180 * MiB, 80 * MiB, 180 * MiB}, 260000));
  }
  // MemoryPressureNotification compacts garbage and idle compaction dispatches
  // cleanly onto the caller's queue without racing teardown.
  {
    std::mutex queueMutex;
    std::vector<std::function<void()>> queue;
    std::atomic<int> dispatched{0};
    rngpui::v8engine::enableIdleCompaction(
        r,
        [&](std::function<void()> task) {
          dispatched.fetch_add(1, std::memory_order_relaxed);
          std::lock_guard<std::mutex> lock(queueMutex);
          queue.push_back(std::move(task));
        },
        30);

    auto drainQueue = [&] {
      std::vector<std::function<void()>> tasks;
      {
        std::lock_guard<std::mutex> lock(queueMutex);
        tasks.swap(queue);
      }
      for (auto& task : tasks) {
        task();
      }
    };

    eval(
        r,
        "globalThis._junk = []; for (let i = 0; i < 40000; i++) _junk.push('x'.repeat(256) + i); globalThis._junk = null;");
    v8::HeapStatistics before{};
    rngpui::v8engine::withV8Scope(
        r, [&](v8::Isolate* isolate, v8::Local<v8::Context>) {
          isolate->GetHeapStatistics(&before);
        });
    rngpui::v8engine::notifyMemoryPressure(r, false);
    // Allow V8's background concurrent marking worker to post its foreground
    // finalization task, then drain it on this thread like MessageQueueThread.
    v8::HeapStatistics after{};
    for (int i = 0; i < 50; i++) {
      drainQueue();
      rngpui::v8engine::withV8Scope(
          r, [&](v8::Isolate* isolate, v8::Local<v8::Context>) {
            isolate->GetHeapStatistics(&after);
          });
      if (after.used_heap_size() < before.used_heap_size()) {
        break;
      }
      std::this_thread::sleep_for(std::chrono::milliseconds(10));
    }
    std::fprintf(
        stderr,
        "[v8-test] used_heap_size before=%zu KiB after=%zu KiB\n",
        before.used_heap_size() / 1024,
        after.used_heap_size() / 1024);
    EXPECT(after.used_heap_size() < before.used_heap_size());

    const int beforeIdle = dispatched.load(std::memory_order_relaxed);
    eval(r, "1 + 1");
    for (int i = 0;
         i < 40 && dispatched.load(std::memory_order_relaxed) == beforeIdle;
         i++) {
      std::this_thread::sleep_for(std::chrono::milliseconds(10));
    }
    drainQueue();
    EXPECT(dispatched.load(std::memory_order_relaxed) > beforeIdle);

    // Active-session compaction: continuous JS activity keeps resetting the
    // 250ms idle timer, yet the periodic active-session check still dispatches
    // and compacts a bloated heap once per cooldown.
    rngpui::v8engine::ActivePressureConfig activeConfig;
    activeConfig.checkIntervalMs = 20;
    activeConfig.cooldownMs = 150;
    activeConfig.minCommittedBytes = 2ULL * 1024 * 1024;
    activeConfig.physicalPressureBytes = 4ULL * 1024 * 1024;
    rngpui::v8engine::enableIdleCompaction(
        r,
        [&](std::function<void()> task) {
          dispatched.fetch_add(1, std::memory_order_relaxed);
          std::lock_guard<std::mutex> lock(queueMutex);
          queue.push_back(std::move(task));
        },
        250,
        activeConfig);
    eval(
        r,
        "globalThis._stream = []; for (let i = 0; i < 40000; i++) _stream.push('y'.repeat(256) + i); globalThis._stream = null;");
    drainQueue();
    const int beforeActiveDispatched =
        dispatched.load(std::memory_order_relaxed);
    // Keep JS continuously active every 10ms (never letting the 250ms idle
    // timer expire) for 100ms; active checks must still dispatch.
    for (int i = 0; i < 10; i++) {
      eval(r, "1 + 1");
      drainQueue();
      std::this_thread::sleep_for(std::chrono::milliseconds(10));
    }
    const int afterActiveDispatched =
        dispatched.load(std::memory_order_relaxed);
    std::fprintf(
        stderr,
        "[v8-test] active streaming dispatches before=%d after=%d\n",
        beforeActiveDispatched,
        afterActiveDispatched);
    EXPECT(afterActiveDispatched > beforeActiveDispatched);
  }
  testExitWhileRunning(argv[0]);
  std::printf("%s: %s\n", r.description().c_str(), failures ? "FAILED" : "ok");
  return failures ? 1 : 0;
}
