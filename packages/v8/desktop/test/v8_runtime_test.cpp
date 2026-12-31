// Smoke test for the V8 JSI runtime: build with scripts/test-runtime.sh.
#include "V8Runtime.h"
#include "V8RuntimeInternal.h"

#include <v8-external-memory-accounter.h>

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
#include <filesystem>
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
  rngpui::v8engine::enableIdleCompaction(r, [](std::function<void()>) {}, 5000);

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
          r, reinterpret_cast<const uint8_t*>(payload.data()), payload.size());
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

struct CountingState : jsi::NativeState {
  std::shared_ptr<std::atomic<int>> destroyed;
  explicit CountingState(std::shared_ptr<std::atomic<int>> d)
      : destroyed(std::move(d)) {}
  ~CountingState() override {
    destroyed->fetch_add(1, std::memory_order_relaxed);
  }
};

struct CollectorHostObject : jsi::HostObject {
  std::shared_ptr<std::atomic<int>> destroyed;
  explicit CollectorHostObject(std::shared_ptr<std::atomic<int>> d)
      : destroyed(std::move(d)) {}
  ~CollectorHostObject() override {
    destroyed->fetch_add(1, std::memory_order_relaxed);
  }
};

struct TrackedRuntimeData {
  int value;
  std::shared_ptr<std::atomic<int>> destroyed;
  TrackedRuntimeData(int v, std::shared_ptr<std::atomic<int>> d)
      : value(v), destroyed(std::move(d)) {}
  ~TrackedRuntimeData() {
    if (destroyed) {
      destroyed->fetch_add(1, std::memory_order_relaxed);
    }
  }
};

static void testWorkletRuntime(jsi::Runtime& mainRuntime) {
  const jsi::UUID sharedKey{
      0x10203040, 0x5060, 0x7080, 0x90a0, 0xb0c0d0e0f001ULL};
  const jsi::UUID workletOnlyKey{
      0x11223344, 0x5566, 0x7788, 0x99aa, 0xbbccddeeff00ULL};

  auto mainDataDestroyed = std::make_shared<std::atomic<int>>(0);
  auto mainData = std::make_shared<TrackedRuntimeData>(100, mainDataDestroyed);
  mainRuntime.setRuntimeData(sharedKey, mainData);
  EXPECT(mainRuntime.isInspectable());

  // 1. Create a worklet runtime on a background thread (mirroring
  // GPUIWorkletsModule::initialize's prepareProxy thread), then exercise it
  // concurrently from a UI thread alongside the active main V8Runtime.
  std::unique_ptr<jsi::Runtime> workletRt;
  std::thread([&] {
    workletRt =
        rngpui::v8engine::makeV8SecondaryRuntime(/*enableMicrotaskQueue=*/true);
  }).join();
  EXPECT(workletRt != nullptr);
  EXPECT(!workletRt->isInspectable());

  // Verify small heap cap (<= 32 MiB) compared to main runtime.
  {
    v8::HeapStatistics mainStats{};
    v8::HeapStatistics workletStats{};
    rngpui::v8engine::withV8Scope(
        mainRuntime, [&](v8::Isolate* isolate, v8::Local<v8::Context>) {
          isolate->GetHeapStatistics(&mainStats);
        });
    rngpui::v8engine::withV8Scope(
        *workletRt, [&](v8::Isolate* isolate, v8::Local<v8::Context>) {
          isolate->GetHeapStatistics(&workletStats);
        });
    std::fprintf(
        stderr,
        "[v8-test] worklet heap_size_limit=%zu MiB (main=%zu MiB)\n",
        workletStats.heap_size_limit() / (1024 * 1024),
        mainStats.heap_size_limit() / (1024 * 1024));
    EXPECT(workletStats.heap_size_limit() <= 32ULL * 1024 * 1024);
    EXPECT(workletStats.heap_size_limit() < mainStats.heap_size_limit());
  }

  // Verify worklet runtime skips the main bundle code cache even when
  // RN_GPUI_V8_CODE_CACHE is set or enableCodeCache is called on a >1 MiB
  // script.
  {
    namespace fs = std::filesystem;
    const fs::path cachePath = fs::temp_directory_path() /
        ("v8-worklet-nocache-" + std::to_string(::getpid()) + ".bin");
    const fs::path cacheDir = fs::temp_directory_path() /
        ("v8-worklet-nocache-dir-" + std::to_string(::getpid()));
    std::error_code ec;
    fs::remove(cachePath, ec);
    fs::remove_all(cacheDir, ec);
    rngpui::v8engine::enableCodeCache(
        *workletRt, cacheDir, [](std::function<void()> task) { task(); });
    const char* prevEnv = std::getenv("RN_GPUI_V8_CODE_CACHE");
    const std::string prevValue = prevEnv ? prevEnv : "";
    const bool hadPrev = prevEnv != nullptr;
    ::setenv("RN_GPUI_V8_CODE_CACHE", cachePath.c_str(), 1);

    std::string bigScript;
    bigScript.reserve((1 << 20) + 8192);
    for (int i = 0; bigScript.size() < (1 << 20) + 4096; i++) {
      bigScript += "function w" + std::to_string(i) + "(x){return x+1;}\n";
    }
    bigScript += "w0(41);\n";
    EXPECT(
        workletRt
            ->evaluateJavaScript(
                std::make_shared<jsi::StringBuffer>(std::move(bigScript)),
                "worklet-bundle.js")
            .getNumber() == 42);
    EXPECT(!fs::exists(cachePath));
    EXPECT(!fs::exists(cacheDir));

    if (hadPrev) {
      ::setenv("RN_GPUI_V8_CODE_CACHE", prevValue.c_str(), 1);
    } else {
      ::unsetenv("RN_GPUI_V8_CODE_CACHE");
    }
    fs::remove(cachePath, ec);
    fs::remove_all(cacheDir, ec);
  }

  // notifyMemoryPressure works safely on a worklet runtime with no idle
  // watchdog thread.
  rngpui::v8engine::notifyMemoryPressure(*workletRt, false);

  // Concurrent execution: main isolate on main thread + worklet isolate on a
  // separate UI thread, testing eval, microtasks, HostFunction, HostObject,
  // NativeState, and isolated setRuntimeData/getRuntimeData.
  auto workletDataDestroyed = std::make_shared<std::atomic<int>>(0);
  auto workletCollectorDestroyed = std::make_shared<std::atomic<int>>(0);
  auto workletStateDestroyed = std::make_shared<std::atomic<int>>(0);
  {
    std::mutex startMutex;
    std::condition_variable startCv;
    int readyCount = 0;
    auto waitStart = [&] {
      std::unique_lock<std::mutex> lock(startMutex);
      if (++readyCount == 2) {
        startCv.notify_all();
      } else {
        startCv.wait(lock, [&] { return readyCount == 2; });
      }
    };

    std::atomic<bool> workletOk{true};
    std::thread uiThread([&] {
      jsi::Runtime& wr = *workletRt;
      waitStart();

      // Isolated runtime data under the same UUID as mainRuntime.
      wr.setRuntimeData(
          sharedKey,
          std::make_shared<TrackedRuntimeData>(200, workletDataDestroyed));
      auto overwrittenDestroyed = std::make_shared<std::atomic<int>>(0);
      wr.setRuntimeData(
          workletOnlyKey,
          std::make_shared<TrackedRuntimeData>(1, overwrittenDestroyed));
      wr.setRuntimeData(
          workletOnlyKey,
          std::make_shared<TrackedRuntimeData>(2, workletDataDestroyed));
      if (overwrittenDestroyed->load(std::memory_order_relaxed) != 1) {
        workletOk.store(false, std::memory_order_relaxed);
      }
      auto d1 = std::static_pointer_cast<TrackedRuntimeData>(
          wr.getRuntimeData(sharedKey));
      auto d2 = std::static_pointer_cast<TrackedRuntimeData>(
          wr.getRuntimeData(workletOnlyKey));
      if (!d1 || d1->value != 200 || !d2 || d2->value != 2) {
        workletOk.store(false, std::memory_order_relaxed);
      }

      // HostObject collector pinned on global (mirrors
      // WorkletRuntimeCollector).
      auto collector =
          std::make_shared<CollectorHostObject>(workletCollectorDestroyed);
      wr.global().setProperty(
          wr, "__collector", jsi::Object::createFromHostObject(wr, collector));

      // HostFunction + NativeState.
      wr.global().setProperty(
          wr,
          "mul",
          jsi::Function::createFromHostFunction(
              wr,
              jsi::PropNameID::forAscii(wr, "mul"),
              2,
              [](jsi::Runtime&,
                 const jsi::Value&,
                 const jsi::Value* args,
                 size_t count) -> jsi::Value {
                return count == 2 ? args[0].getNumber() * args[1].getNumber()
                                  : 0;
              }));
      jsi::Object nsObj(wr);
      nsObj.setNativeState(
          wr, std::make_shared<CountingState>(workletStateDestroyed));
      wr.global().setProperty(wr, "_nsObj", nsObj);
      if (!wr.global()
               .getPropertyAsObject(wr, "_nsObj")
               .hasNativeState<CountingState>(wr)) {
        workletOk.store(false, std::memory_order_relaxed);
      }

      // Explicit microtask queue: microtasks wait until drainMicrotasks().
      eval(
          wr,
          "globalThis._mt = []; Promise.resolve().then(() => _mt.push('p')); _mt.push('s');");
      if (eval(wr, "_mt.join()").getString(wr).utf8(wr) != "s") {
        workletOk.store(false, std::memory_order_relaxed);
      }
      auto qcb =
          eval(wr, "(() => { _mt.push('q'); })").getObject(wr).getFunction(wr);
      wr.queueMicrotask(qcb);
      if (eval(wr, "_mt.join()").getString(wr).utf8(wr) != "s") {
        workletOk.store(false, std::memory_order_relaxed);
      }
      wr.drainMicrotasks();
      if (eval(wr, "_mt.join()").getString(wr).utf8(wr) != "s,p,q") {
        workletOk.store(false, std::memory_order_relaxed);
      }

      // Concurrent work loop alongside main thread.
      for (int i = 0; i < 200; i++) {
        if (eval(wr, "mul(6, 7)").getNumber() != 42) {
          workletOk.store(false, std::memory_order_relaxed);
          break;
        }
        eval(wr, "Promise.resolve().then(() => 1)");
        wr.drainMicrotasks();
      }
    });

    waitStart();
    for (int i = 0; i < 200; i++) {
      EXPECT(eval(mainRuntime, "20 + 22").getNumber() == 42);
      auto md = std::static_pointer_cast<TrackedRuntimeData>(
          mainRuntime.getRuntimeData(sharedKey));
      EXPECT(md != nullptr && md->value == 100);
      EXPECT(mainRuntime.getRuntimeData(workletOnlyKey) == nullptr);
      mainRuntime.drainMicrotasks();
    }
    uiThread.join();
    EXPECT(workletOk.load(std::memory_order_relaxed));
  }

  // Teardown on another thread must finalize HostObject, NativeState, and
  // runtimeData cleanly while leaving mainRuntime completely intact.
  std::thread([&] { workletRt.reset(); }).join();
  EXPECT(workletCollectorDestroyed->load(std::memory_order_relaxed) == 1);
  EXPECT(workletStateDestroyed->load(std::memory_order_relaxed) == 1);
  EXPECT(workletDataDestroyed->load(std::memory_order_relaxed) == 2);
  EXPECT(mainDataDestroyed->load(std::memory_order_relaxed) == 0);
  {
    auto md = std::static_pointer_cast<TrackedRuntimeData>(
        mainRuntime.getRuntimeData(sharedKey));
    EXPECT(md != nullptr && md->value == 100);
    EXPECT(eval(mainRuntime, "100 + 23").getNumber() == 123);
  }

  // enableMicrotaskQueue = false: Promises auto-drain at script exit without
  // needing explicit drainMicrotasks(), and drainMicrotasks() remains safe.
  {
    auto autoRt = rngpui::v8engine::makeV8SecondaryRuntime(
        /*enableMicrotaskQueue=*/false);
    EXPECT(!autoRt->isInspectable());
    eval(
        *autoRt,
        "globalThis._autoMt = []; Promise.resolve().then(() => _autoMt.push('p')); _autoMt.push('s');");
    EXPECT(
        eval(*autoRt, "_autoMt.join()").getString(*autoRt).utf8(*autoRt) ==
        "s,p");
    EXPECT(autoRt->drainMicrotasks());
  }

  // Reload simulation: repeated worklet create/eval/destroy cycles leave the
  // main runtime healthy and leak no HostObject/NativeState/runtimeData.
  for (int cycle = 0; cycle < 5; cycle++) {
    auto collectorDone = std::make_shared<std::atomic<int>>(0);
    auto stateDone = std::make_shared<std::atomic<int>>(0);
    auto dataDone = std::make_shared<std::atomic<int>>(0);
    {
      auto rt = rngpui::v8engine::makeV8SecondaryRuntime(
          /*enableMicrotaskQueue=*/true);
      rt->setRuntimeData(
          sharedKey, std::make_shared<TrackedRuntimeData>(cycle, dataDone));
      rt->global().setProperty(
          *rt,
          "__collector",
          jsi::Object::createFromHostObject(
              *rt, std::make_shared<CollectorHostObject>(collectorDone)));
      jsi::Object o(*rt);
      o.setNativeState(*rt, std::make_shared<CountingState>(stateDone));
      rt->global().setProperty(*rt, "_state", o);
      const auto sum =
          eval(*rt, "let s = 0; for (let i = 0; i < 1000; i++) s += i; s");
      EXPECT(sum.getNumber() == 499500);
      rt->drainMicrotasks();
    }
    EXPECT(collectorDone->load(std::memory_order_relaxed) == 1);
    EXPECT(stateDone->load(std::memory_order_relaxed) == 1);
    EXPECT(dataDone->load(std::memory_order_relaxed) == 1);
    EXPECT(eval(mainRuntime, "6 * 7").getNumber() == 42);
  }
}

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
    // External memory above 32 MiB triggers even when JS heap is small.
    EXPECT(
        !policy.shouldNotify({90 * MiB, 60 * MiB, 90 * MiB, 20 * MiB}, 320000));
    EXPECT(
        !policy.shouldNotify({90 * MiB, 60 * MiB, 90 * MiB, 32 * MiB}, 320000));
    EXPECT(
        policy.shouldNotify({90 * MiB, 60 * MiB, 90 * MiB, 36 * MiB}, 320000));
    // Respects cooldown after external-memory trigger.
    EXPECT(
        !policy.shouldNotify({90 * MiB, 60 * MiB, 90 * MiB, 64 * MiB}, 379999));
    // Combined physical + external > 160 MiB triggers even when each alone is
    // below its threshold (140 MiB <= 160 MiB and 24 MiB <= 32 MiB).
    EXPECT(policy.shouldNotify(
        {140 * MiB, 110 * MiB, 140 * MiB, 24 * MiB}, 380000));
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
    rngpui::v8engine::enableIdleCompaction(r, nullptr, 0);
  }

  // External memory accounting via NativeState and setExternalMemoryPressure:
  // updates V8's ExternalMemoryAccounter accurately across attach, overwrite,
  // explicit pressure override, reset, and GC collection without drift or
  // underflow.
  {
    auto getExternalBytes = [&]() -> int64_t {
      int64_t bytes = 0;
      rngpui::v8engine::withV8Scope(
          r, [&](v8::Isolate* isolate, v8::Local<v8::Context>) {
            bytes = v8::ExternalMemoryAccounter::
                GetTotalAmountOfExternalAllocatedMemoryForTesting(isolate);
          });
      return bytes;
    };

    // Start from a clean GC baseline.
    rngpui::v8engine::notifyMemoryPressure(r, true);
    r.drainMicrotasks();
    const int64_t baseline = getExternalBytes();

    {
      jsi::Object o1(r);
      o1.setNativeState(r, std::make_shared<State>(1));
      const int64_t afterAttach = getExternalBytes();
      const int64_t defaultWeight = afterAttach - baseline;
      EXPECT(defaultWeight >= 4096);
      EXPECT(o1.hasNativeState<State>(r));

      // Replacing NativeState must not double-count.
      o1.setNativeState(r, std::make_shared<State>(2));
      EXPECT(getExternalBytes() == afterAttach);
      EXPECT(o1.getNativeState<State>(r)->value == 2);

      // Explicit setExternalMemoryPressure supersedes default weight.
      o1.setExternalMemoryPressure(r, 32768);
      EXPECT(getExternalBytes() == baseline + 32768);

      // Lowering explicit pressure adjusts downward accurately.
      o1.setExternalMemoryPressure(r, 4096);
      EXPECT(getExternalBytes() == baseline + 4096);

      // Clearing NativeState clears hasNativeState but preserves explicit
      // pressure until overwritten or collected.
      o1.setNativeState(r, nullptr);
      EXPECT(!o1.hasNativeState(r));
      EXPECT(getExternalBytes() == baseline + 4096);

      o1.setExternalMemoryPressure(r, 0);
      EXPECT(getExternalBytes() == baseline);

      // Reverse order: setExternalMemoryPressure before setNativeState must
      // not expose hasNativeState early and must not double-count later.
      jsi::Object o2(r);
      o2.setExternalMemoryPressure(r, 16384);
      EXPECT(!o2.hasNativeState(r));
      EXPECT(getExternalBytes() == baseline + 16384);
      o2.setNativeState(r, std::make_shared<State>(3));
      EXPECT(o2.hasNativeState<State>(r));
      EXPECT(getExternalBytes() == baseline + 16384);

      // Clearing default-weighted NativeState returns accounting to baseline.
      jsi::Object o3(r);
      o3.setNativeState(r, std::make_shared<State>(4));
      EXPECT(getExternalBytes() == baseline + 16384 + defaultWeight);
      o3.setNativeState(r, nullptr);
      EXPECT(!o3.hasNativeState(r));
      EXPECT(getExternalBytes() == baseline + 16384);

      // HostObject also supports setExternalMemoryPressure without appearing as
      // NativeState.
      jsi::Object ho =
          jsi::Object::createFromHostObject(r, std::make_shared<Counter>());
      ho.setExternalMemoryPressure(r, 12288);
      EXPECT(ho.isHostObject(r));
      EXPECT(!ho.hasNativeState(r));
      EXPECT(getExternalBytes() == baseline + 16384 + 12288);
      // After all JS handles drop and GC collects them, external memory must
      // return cleanly to baseline with zero drift/underflow.
    }
    rngpui::v8engine::notifyMemoryPressure(r, true);
    r.drainMicrotasks();
    EXPECT(getExternalBytes() == baseline);
    EXPECT(
        rngpui::v8engine::trackedExternalMemoryBytes(r) ==
        static_cast<size_t>(baseline));
  }

  // Unreachable NativeState objects trigger V8's automatic external-memory GC
  // long before the 384 MiB JS heap ceiling is approached.
  {
    auto destroyed = std::make_shared<std::atomic<int>>(0);
    constexpr int kTotal = 12000;
    for (int i = 0; i < kTotal; i++) {
      jsi::Object obj(r);
      obj.setNativeState(r, std::make_shared<CountingState>(destroyed));
    }
    r.drainMicrotasks();
    std::fprintf(
        stderr,
        "[v8-test] auto-GC NativeState destroyed=%d/%d\n",
        destroyed->load(std::memory_order_relaxed),
        kTotal);
    EXPECT(destroyed->load(std::memory_order_relaxed) >= 4000);
    // Clean up remaining objects so later checks start clean.
    rngpui::v8engine::notifyMemoryPressure(r, true);
    r.drainMicrotasks();
    EXPECT(destroyed->load(std::memory_order_relaxed) == kTotal);
  }

  // Idle compaction is not starved by periodic lightweight background
  // microtask ticks (e.g., 500ms housekeeping timers).
  {
    std::mutex queueMutex;
    std::vector<std::function<void()>> queue;
    std::atomic<int> idleDispatches{0};
    rngpui::v8engine::ActivePressureConfig noActiveConfig;
    noActiveConfig.checkIntervalMs = 60000;
    noActiveConfig.cooldownMs = 60000;
    rngpui::v8engine::enableIdleCompaction(
        r,
        [&](std::function<void()> task) {
          idleDispatches.fetch_add(1, std::memory_order_relaxed);
          std::lock_guard<std::mutex> lock(queueMutex);
          queue.push_back(std::move(task));
        },
        80,
        noActiveConfig);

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

    // Promote 2000 NativeState wrappers into Old Space, then drop all JS and
    // C++ handles to the holding array.
    auto oldSpaceDestroyed = std::make_shared<std::atomic<int>>(0);
    eval(
        r,
        "globalThis._bgTick = function() { let s = 0; for (let i = 0; i < 16; i++) s += i; return s; };"
        "globalThis._oldHolders = [];");
    {
      jsi::Array holders =
          r.global().getPropertyAsObject(r, "_oldHolders").getArray(r);
      jsi::Function push = holders.getPropertyAsFunction(r, "push");
      for (int i = 0; i < 2000; i++) {
        jsi::Object obj(r);
        obj.setNativeState(
            r, std::make_shared<CountingState>(oldSpaceDestroyed));
        push.callWithThis(r, holders, obj);
      }
    }
    eval(
        r,
        "for (let i = 0; i < 50000; i++) ({a: i}); globalThis._oldHolders = null;");
    r.drainMicrotasks();
    drainQueue();
    EXPECT(oldSpaceDestroyed->load(std::memory_order_relaxed) == 0);

    jsi::Function bgTick = r.global().getPropertyAsFunction(r, "_bgTick");
    // Simulate a periodic background timer firing every 15ms (< 80ms idle
    // delay) for 450ms; idle compaction must NOT be starved and must reclaim
    // the dead Old-Space NativeState objects.
    for (int i = 0; i < 30; i++) {
      bgTick.call(r);
      r.drainMicrotasks();
      drainQueue();
      if (oldSpaceDestroyed->load(std::memory_order_relaxed) == 2000) {
        break;
      }
      std::this_thread::sleep_for(std::chrono::milliseconds(15));
    }
    std::fprintf(
        stderr,
        "[v8-test] non-starved idle compaction destroyed=%d/2000 dispatches=%d\n",
        oldSpaceDestroyed->load(std::memory_order_relaxed),
        idleDispatches.load(std::memory_order_relaxed));
    EXPECT(oldSpaceDestroyed->load(std::memory_order_relaxed) == 2000);

    // Critical pressure always bypasses the 15s cooldown and invokes off-thread
    // malloc relief.
    const uint64_t reliefBeforeCritical =
        rngpui::v8engine::mallocPressureReliefCount(r);
    rngpui::v8engine::notifyMemoryPressure(r, true);
    for (int i = 0; i < 40 &&
         rngpui::v8engine::mallocPressureReliefCount(r) == reliefBeforeCritical;
         i++) {
      std::this_thread::sleep_for(std::chrono::milliseconds(5));
    }
    EXPECT(
        rngpui::v8engine::mallocPressureReliefCount(r) > reliefBeforeCritical);

    // Active-session external-memory pressure triggers compaction even while
    // JS stays continuously active and JS heap is far below 128 MiB.
    rngpui::v8engine::ActivePressureConfig extActiveConfig;
    extActiveConfig.checkIntervalMs = 20;
    extActiveConfig.cooldownMs = 50;
    extActiveConfig.minCommittedBytes = 128ULL * 1024 * 1024;
    extActiveConfig.physicalPressureBytes = 160ULL * 1024 * 1024;
    extActiveConfig.externalPressureBytes = 1ULL * 1024 * 1024;
    rngpui::v8engine::enableIdleCompaction(
        r,
        [&](std::function<void()> task) {
          std::lock_guard<std::mutex> lock(queueMutex);
          queue.push_back(std::move(task));
        },
        5000,
        extActiveConfig);

    auto activeExtDestroyed = std::make_shared<std::atomic<int>>(0);
    eval(r, "globalThis._extHolders = [];");
    {
      jsi::Array extHolders =
          r.global().getPropertyAsObject(r, "_extHolders").getArray(r);
      jsi::Function extPush = extHolders.getPropertyAsFunction(r, "push");
      for (int i = 0; i < 256; i++) {
        jsi::Object obj(r);
        obj.setNativeState(
            r, std::make_shared<CountingState>(activeExtDestroyed));
        extPush.callWithThis(r, extHolders, obj);
      }
    }
    // Promote into Old Space, then drop references (`256 * 8 KiB = 2 MiB` >
    // `1 MiB` externalPressureBytes).
    eval(
        r,
        "for (let i = 0; i < 50000; i++) ({b: i}); globalThis._extHolders = null;");
    r.drainMicrotasks();
    drainQueue();
    for (int i = 0; i < 40; i++) {
      eval(r, "1 + 1");
      r.drainMicrotasks();
      drainQueue();
      if (activeExtDestroyed->load(std::memory_order_relaxed) == 256) {
        break;
      }
      std::this_thread::sleep_for(std::chrono::milliseconds(10));
    }
    std::fprintf(
        stderr,
        "[v8-test] active external-memory pressure destroyed=%d/256\n",
        activeExtDestroyed->load(std::memory_order_relaxed));
    EXPECT(activeExtDestroyed->load(std::memory_order_relaxed) == 256);

    // Substantive JS activity (attaching NativeState) still defers idle
    // compaction so active interaction is not interrupted, and idle compaction
    // runs once substantive activity stops.
    rngpui::v8engine::ActivePressureConfig highActiveConfig;
    highActiveConfig.checkIntervalMs = 60000;
    highActiveConfig.cooldownMs = 60000;
    rngpui::v8engine::enableIdleCompaction(
        r,
        [&](std::function<void()> task) {
          std::lock_guard<std::mutex> lock(queueMutex);
          queue.push_back(std::move(task));
        },
        120,
        highActiveConfig);

    auto interactiveOldDestroyed = std::make_shared<std::atomic<int>>(0);
    eval(r, "globalThis._interactiveOld = [];");
    {
      jsi::Array arr =
          r.global().getPropertyAsObject(r, "_interactiveOld").getArray(r);
      jsi::Function arrPush = arr.getPropertyAsFunction(r, "push");
      for (int i = 0; i < 200; i++) {
        jsi::Object obj(r);
        obj.setNativeState(
            r, std::make_shared<CountingState>(interactiveOldDestroyed));
        arrPush.callWithThis(r, arr, obj);
      }
    }
    eval(
        r,
        "for (let i = 0; i < 50000; i++) ({c: i}); globalThis._interactiveOld = null;");
    r.drainMicrotasks();
    drainQueue();
    EXPECT(interactiveOldDestroyed->load(std::memory_order_relaxed) == 0);

    // Keep doing substantive NativeState work every 30ms for 240ms (> 120ms
    // idleDelayMs); idle compaction must not fire during active work.
    for (int i = 0; i < 8; i++) {
      jsi::Object interactive(r);
      interactive.setNativeState(r, std::make_shared<State>(i));
      r.drainMicrotasks();
      drainQueue();
      std::this_thread::sleep_for(std::chrono::milliseconds(30));
    }
    EXPECT(interactiveOldDestroyed->load(std::memory_order_relaxed) == 0);
    rngpui::v8engine::enableIdleCompaction(r, nullptr, 0);
  }

  // Fresh runtime: non-critical idle compaction triggers off-thread malloc
  // relief once major GC completes, and cooldown suppresses immediate repeats.
  {
    std::mutex qm;
    std::vector<std::function<void()>> q;
    auto freshRt = rngpui::v8engine::makeV8Runtime();
    jsi::Runtime& fr = *freshRt;
    rngpui::v8engine::ActivePressureConfig noActive;
    noActive.checkIntervalMs = 60000;
    noActive.cooldownMs = 60000;
    rngpui::v8engine::enableIdleCompaction(
        fr,
        [&](std::function<void()> task) {
          std::lock_guard<std::mutex> lock(qm);
          q.push_back(std::move(task));
        },
        40,
        noActive);
    auto drainQ = [&] {
      std::vector<std::function<void()>> tasks;
      {
        std::lock_guard<std::mutex> lock(qm);
        tasks.swap(q);
      }
      for (auto& task : tasks) {
        task();
      }
    };

    EXPECT(rngpui::v8engine::mallocPressureReliefCount(fr) == 0);
    eval(
        fr,
        "globalThis._tmp = []; for (let i = 0; i < 20000; i++) _tmp.push('z'.repeat(128) + i); globalThis._tmp = null;");
    fr.drainMicrotasks();
    for (int i = 0;
         i < 50 && rngpui::v8engine::mallocPressureReliefCount(fr) == 0;
         i++) {
      drainQ();
      fr.drainMicrotasks();
      std::this_thread::sleep_for(std::chrono::milliseconds(10));
    }
    EXPECT(rngpui::v8engine::mallocPressureReliefCount(fr) == 1);

    // A second immediate non-critical idle compaction within the 15s cooldown
    // must not re-run malloc relief.
    eval(
        fr,
        "globalThis._tmp2 = []; for (let i = 0; i < 20000; i++) _tmp2.push('w'.repeat(128) + i); globalThis._tmp2 = null;");
    fr.drainMicrotasks();
    for (int i = 0; i < 20; i++) {
      drainQ();
      fr.drainMicrotasks();
      std::this_thread::sleep_for(std::chrono::milliseconds(10));
    }
    EXPECT(rngpui::v8engine::mallocPressureReliefCount(fr) == 1);
    rngpui::v8engine::enableIdleCompaction(fr, nullptr, 0);
  }
  {
    struct EmptyTrackedBuffer final : jsi::MutableBuffer {
      std::atomic<bool>& destroyed;
      explicit EmptyTrackedBuffer(std::atomic<bool>& flag) : destroyed(flag) {}
      ~EmptyTrackedBuffer() override {
        destroyed.store(true, std::memory_order_release);
      }
      size_t size() const override {
        return 0;
      }
      uint8_t* data() override {
        return nullptr;
      }
    };
    std::atomic<bool> destroyed{false};
    auto ab =
        r.createArrayBuffer(std::make_shared<EmptyTrackedBuffer>(destroyed));
    EXPECT(ab.size(r) == 0);
    EXPECT(destroyed.load(std::memory_order_acquire));
  }
  testWorkletRuntime(r);
  testExitWhileRunning(argv[0]);
  std::printf("%s: %s\n", r.description().c_str(), failures ? "FAILED" : "ok");
  return failures ? 1 : 0;
}
