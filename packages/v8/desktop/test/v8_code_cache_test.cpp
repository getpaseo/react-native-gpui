// Code cache test: every launch is a child process, because V8 fixes its flags
// when it starts. Build with scripts/test-runtime.sh.
#include "V8Runtime.h"
#include "V8RuntimeInternal.h"

#include <sys/stat.h>
#include <sys/wait.h>
#include <unistd.h>

#include <chrono>
#include <cstdio>
#include <cstdlib>
#include <deque>
#include <filesystem>
#include <fstream>
#include <functional>
#include <iterator>
#include <mutex>
#include <set>
#include <string>
#include <thread>

namespace jsi = facebook::jsi;
namespace fs = std::filesystem;

static int failures = 0;
#define EXPECT(cond)                                                      \
  do {                                                                    \
    if (!(cond)) {                                                        \
      std::fprintf(stderr, "FAIL %s:%d %s\n", __FILE__, __LINE__, #cond); \
      failures++;                                                         \
    }                                                                     \
  } while (0)

static std::string readFile(const fs::path& path) {
  std::ifstream in(path, std::ios::binary);
  return {std::istreambuf_iterator<char>(in), {}};
}

static void writeFile(const fs::path& path, const std::string& bytes) {
  std::ofstream(path, std::ios::binary) << bytes;
}

static std::set<fs::path> filesIn(const fs::path& directory) {
  std::set<fs::path> files;
  std::error_code error;
  for (const auto& entry : fs::directory_iterator(directory, error)) {
    files.insert(entry.path());
  }
  return files;
}

// ---- the launched app

// Unlike gc(), memory pressure makes V8 age functions as it does in an app.
static void collect(jsi::Runtime& runtime, int count, bool critical) {
  int collections = 0;
  const v8::Isolate::GCCallbackWithData counter =
      [](v8::Isolate*, v8::GCType, v8::GCCallbackFlags flags, void* data) {
        if (!(flags & v8::kGCCallbackFlagForced)) {
          ++*static_cast<int*>(data);
        }
      };
  rngpui::v8engine::withV8Scope(runtime, [&](v8::Isolate* isolate, auto) {
    isolate->AddGCEpilogueCallback(
        counter, &collections, v8::kGCTypeMarkSweepCompact);
  });
  while (collections < count) {
    rngpui::v8engine::notifyMemoryPressure(runtime, critical);
  }
  rngpui::v8engine::withV8Scope(runtime, [&](v8::Isolate* isolate, auto) {
    isolate->RemoveGCEpilogueCallback(counter, &collections);
  });
  std::printf("collections=%d\n", collections);
}

// Triggers automatic non-forced major GCs via default-weighted NativeState
// attachments (8 KiB ExternalMemoryAccounter each, matching Fabric wrappers).
static void triggerNativeStateGcs(jsi::Runtime& runtime, int count) {
  struct DummyState final : jsi::NativeState {};
  int collections = 0;
  const v8::Isolate::GCCallbackWithData counter =
      [](v8::Isolate*, v8::GCType, v8::GCCallbackFlags flags, void* data) {
        if (!(flags & v8::kGCCallbackFlagForced)) {
          ++*static_cast<int*>(data);
        }
      };
  rngpui::v8engine::withV8Scope(runtime, [&](v8::Isolate* isolate, auto) {
    isolate->AddGCEpilogueCallback(
        counter, &collections, v8::kGCTypeMarkSweepCompact);
  });
  auto state = std::make_shared<DummyState>();
  for (int i = 0; i < 400000 && collections < count; i++) {
    jsi::Object obj(runtime);
    obj.setNativeState(runtime, state);
  }
  rngpui::v8engine::withV8Scope(runtime, [&](v8::Isolate* isolate, auto) {
    isolate->RemoveGCEpilogueCallback(counter, &collections);
  });
  std::printf("native_state_collections=%d\n", collections);
}

// Triggers automatic non-forced major GCs via pure-JS allocations inside a
// single evaluateJavaScript call (no C++ NativeState or pressure calls).
static void triggerJsAllocGcs(jsi::Runtime& runtime, int count) {
  int collections = 0;
  const v8::Isolate::GCCallbackWithData counter =
      [](v8::Isolate*, v8::GCType, v8::GCCallbackFlags flags, void* data) {
        if (!(flags & v8::kGCCallbackFlagForced)) {
          ++*static_cast<int*>(data);
        }
      };
  rngpui::v8engine::withV8Scope(runtime, [&](v8::Isolate* isolate, auto) {
    isolate->AddGCEpilogueCallback(
        counter, &collections, v8::kGCTypeMarkSweepCompact);
  });
  int batches = 0;
  while (collections < count && batches < 200) {
    runtime.evaluateJavaScript(
        std::make_shared<jsi::StringBuffer>(
            "(() => {"
            "  const keep = [];"
            "  for (let i = 0; i < 100000; i++) {"
            "    keep.push({a: i, b: i + 1, c: 'x'.repeat(32)});"
            "  }"
            "  return keep.length;"
            "})();"),
        "alloc.js");
    batches++;
  }
  rngpui::v8engine::withV8Scope(runtime, [&](v8::Isolate* isolate, auto) {
    isolate->RemoveGCEpilogueCallback(counter, &collections);
  });
  std::printf("js_alloc_collections=%d\n", collections);
}

// The ways an app behaves once its bundle has run:
// `quit`                 exits at once.
// `idle`                 runs no JavaScript, until a cache file appears or is replaced.
// `busy`                 never stops running JavaScript, until the same.
// `stale`                is as busy, until it has been asked to make a cache.
// `moderate-pressure`    triggers moderate memory pressure before timer fires.
// `native-state-gc`      triggers automatic NativeState external-memory GCs before timer fires.
// `js-alloc-gc`          triggers automatic pure-JS major GCs before timer fires.
// `discarded-in-eval`    triggers 6 major GCs during bundle evaluation itself.
// COLLECTIONS is how many major collections it goes through first.
static int launchApp(
    const fs::path& directory,
    const fs::path& bundle,
    const std::string& mode) {
  using rngpui::v8engine::CodeCacheTiming;
  CodeCacheTiming timing;
  if (mode == "idle") {
    timing = {.startupDelayMs = 1, .quietMs = 1};
  } else if (mode == "moderate-pressure" || mode == "native-state-gc" ||
             mode == "js-alloc-gc") {
    // Keep the timer far out so only pre-GC capture can persist the cache.
    timing = {.startupDelayMs = 60000, .quietMs = 60000, .deadlineMs = 60000};
  } else if (mode != "quit") {
    // Quiet never comes, so only the deadline can make a cache.
    timing = {.startupDelayMs = 1, .quietMs = 3'600'000, .deadlineMs = 50};
  }
  std::mutex mutex;
  std::deque<std::function<void()>> queue;
  auto runtime = rngpui::v8engine::makeV8Runtime();
  rngpui::v8engine::enableCodeCache(
      *runtime,
      directory,
      [&](std::function<void()> task) {
        std::lock_guard<std::mutex> lock(mutex);
        queue.push_back(std::move(task));
      },
      timing);

  if (mode == "discarded-in-eval") {
    auto fn = jsi::Function::createFromHostFunction(
        *runtime,
        jsi::PropNameID::forAscii(*runtime, "__collectSix"),
        0,
        [](jsi::Runtime& rt, const jsi::Value&, const jsi::Value*, size_t) {
          collect(rt, 6, true);
          return jsi::Value::undefined();
        });
    runtime->global().setProperty(*runtime, "__collectSix", fn);
  }

  const auto snapshot = [&] {
    std::set<std::pair<std::string, ino_t>> files;
    for (const auto& path : filesIn(directory)) {
      struct stat info;
      if (path.extension() == ".v8cache" && ::stat(path.c_str(), &info) == 0) {
        files.emplace(path.string(), info.st_ino);
      }
    }
    return files;
  };
  const auto before = snapshot();
  runtime->evaluateJavaScript(
      std::make_shared<jsi::StringBuffer>(readFile(bundle)), "index.bundle");
  std::printf(
      "answer=%d\n",
      static_cast<int>(
          runtime->global().getProperty(*runtime, "answer").getNumber()));

  if (mode == "moderate-pressure") {
    collect(*runtime, 6, false);
  } else if (mode == "native-state-gc") {
    triggerNativeStateGcs(*runtime, 6);
  } else if (mode == "js-alloc-gc") {
    triggerJsAllocGcs(*runtime, 6);
  } else if (const char* collections = std::getenv("COLLECTIONS")) {
    collect(*runtime, std::atoi(collections), true);
  }

  const auto deadline =
      std::chrono::steady_clock::now() + std::chrono::seconds(5);
  bool asked = false;
  const bool waitForTimer =
      mode != "quit" && mode != "moderate-pressure" &&
      mode != "native-state-gc" && mode != "js-alloc-gc";
  while (mode != "quit" && !((mode == "stale" || mode == "discarded-in-eval") && asked) &&
         snapshot() == before && std::chrono::steady_clock::now() < deadline) {
    if (waitForTimer && mode != "idle") {
      runtime->evaluateJavaScript(
          std::make_shared<jsi::StringBuffer>("f2(1)"), "stream.js");
    }
    std::deque<std::function<void()>> tasks;
    {
      std::lock_guard<std::mutex> lock(mutex);
      tasks.swap(queue);
    }
    for (auto& task : tasks) {
      task();
      asked = true;
    }
    std::this_thread::sleep_for(std::chrono::milliseconds(1));
  }
  return 0;
}

// ---- the test

static std::string self;

struct Launch {
  int status = -1;
  std::string output;
  bool printed(const char* text) const {
    return output.find(text) != std::string::npos;
  }
};

static Launch launch(
    const fs::path& directory,
    const fs::path& bundle,
    const char* mode,
    const std::string& environment = "") {
  const std::string command = environment + " '" + self + "' " + mode + " '" +
      directory.string() + "' '" + bundle.string() + "' 2>&1";
  Launch result;
  FILE* pipe = ::popen(command.c_str(), "r");
  char chunk[4096];
  while (size_t read = std::fread(chunk, 1, sizeof chunk, pipe)) {
    result.output.append(chunk, read);
  }
  result.status = ::pclose(pipe);
  if (result.status != 0) {
    std::fprintf(stderr, "launch failed:\n%s\n", result.output.c_str());
  }
  return result;
}

// Bundles with a different one-digit answer have the same length, which is all
// V8 itself compares.
static std::string bundleWithAnswer(int answer) {
  std::string code;
  for (int i = 0; code.size() < (1 << 20) + 4096; i++) {
    code += "function f" + std::to_string(i) +
        "(a) { return a + ' some text to fill the bundle '; }\n";
  }
  return code + "f1(1); globalThis.answer = " + std::to_string(answer) + ";\n";
}

static fs::path onlyFileIn(const fs::path& directory) {
  const auto files = filesIn(directory);
  EXPECT(files.size() == 1);
  return files.empty() ? fs::path() : *files.begin();
}

static void testCache(const fs::path& root) {
  const fs::path cache = root / "missing" / "cache";
  const fs::path bundle = root / "index.bundle";
  writeFile(bundle, bundleWithAnswer(1));

  Launch run = launch(cache, bundle, "quit");
  EXPECT(run.status == 0 && run.printed("answer=1"));
  EXPECT(filesIn(cache).empty());

  run = launch(cache, bundle, "idle");
  EXPECT(run.printed(": none") && run.printed("answer=1"));
  const fs::path first = onlyFileIn(cache);

  run = launch(cache, bundle, "quit");
  EXPECT(run.printed(": accepted") && run.printed("answer=1"));

  // A new bundle never sees the old cache, and takes its place. Files that are
  // not ours stay.
  writeFile(cache / "notes.txt", "keep");
  writeFile(first.string() + ".abandoned", "left by a crash");
  writeFile(bundle, bundleWithAnswer(2));
  run = launch(cache, bundle, "idle");
  EXPECT(run.printed(": none") && run.printed("answer=2"));
  EXPECT(fs::remove(cache / "notes.txt"));
  const fs::path second = onlyFileIn(cache);
  EXPECT(second != first);

  // So does V8 with other flags.
  const std::string flags = "RN_GPUI_V8_FLAGS=--no-opt";
  run = launch(cache, bundle, "idle", flags);
  EXPECT(run.printed(": none") && run.printed("answer=2"));
  const fs::path third = onlyFileIn(cache);
  EXPECT(third != second);
  EXPECT(launch(cache, bundle, "quit", flags).printed(": accepted"));

  // A damaged file is never handed to V8, and is replaced.
  const std::string good = readFile(third);
  std::string flipped = good;
  flipped[flipped.size() / 2] ^= 1;
  for (const std::string& damaged :
       {std::string(),
        good.substr(0, 10),
        good.substr(0, good.size() / 2),
        flipped}) {
    writeFile(third, damaged);
    run = launch(cache, bundle, "idle", flags);
    EXPECT(run.status == 0);
    EXPECT(run.printed(": rejected") && run.printed("answer=2"));
    EXPECT(onlyFileIn(cache) == third);
    EXPECT(launch(cache, bundle, "quit", flags).printed(": accepted"));
  }
}

// Bytecode that has not run for six major collections is gone, and a cache made
// after that would be accepted on every launch without saving any compile time.
static void testBusyStartup(const fs::path& root) {
  const fs::path bundle = root / "index.bundle";
  std::string code = bundleWithAnswer(5);
  for (int i = 0; i < 500; i++) {
    code += "f" + std::to_string(i) + "(1);";
  }
  writeFile(bundle, code);

  const fs::path young = root / "young";
  Launch run = launch(young, bundle, "busy");
  EXPECT(run.printed(": none") && run.printed("cache written"));
  const auto fullSize = readFile(onlyFileIn(young)).size();

  // Nothing is lost yet, and the cache is still complete.
  const fs::path aged = root / "aged";
  run = launch(aged, bundle, "busy", "COLLECTIONS=5");
  EXPECT(run.printed("collections=5") && run.printed("cache written"));
  EXPECT(readFile(onlyFileIn(aged)).size() == fullSize);

  // Critical memory pressure reaching 6 major GCs preserves the startup cache
  // before bytecode is discarded instead of dropping it.
  const fs::path critical = root / "critical";
  run = launch(critical, bundle, "busy", "COLLECTIONS=6");
  EXPECT(run.status == 0 && run.printed("collections=6"));
  EXPECT(run.printed("cache written") && !run.printed("cache not saved"));
  EXPECT(readFile(onlyFileIn(critical)).size() == fullSize);

  // Moderate memory pressure (idle compaction / active pressure) before the
  // timer fires also preserves the full startup cache.
  const fs::path moderate = root / "moderate";
  run = launch(moderate, bundle, "moderate-pressure");
  EXPECT(run.status == 0 && run.printed("collections=6"));
  EXPECT(run.printed("cache written") && !run.printed("cache not saved"));
  EXPECT(readFile(onlyFileIn(moderate)).size() == fullSize);

  // Automatic external-memory major GCs from default-weighted NativeState
  // attachments (matching Fabric wrappers) before the timer fires must still
  // persist the full startup cache.
  const fs::path nativeState = root / "native-state";
  run = launch(nativeState, bundle, "native-state-gc");
  EXPECT(run.status == 0 && run.printed("native_state_collections=6"));
  EXPECT(run.printed("cache written") && !run.printed("cache not saved"));
  EXPECT(readFile(onlyFileIn(nativeState)).size() == fullSize);

  // Pure-JS allocation bursts triggering 6 major GCs before the timer fires
  // also preserve the full startup cache.
  const fs::path jsAlloc = root / "js-alloc";
  run = launch(jsAlloc, bundle, "js-alloc-gc");
  EXPECT(run.status == 0 && run.printed("js_alloc_collections=6"));
  EXPECT(run.printed("cache written") && !run.printed("cache not saved"));
  EXPECT(readFile(onlyFileIn(jsAlloc)).size() == fullSize);

  // If 6 major GCs already completed during bundle evaluation itself (before
  // the unbound script is available to snapshot), refuse to write a stale file.
  const fs::path evalBundle = root / "eval-discarded.bundle";
  writeFile(evalBundle, code + "if (globalThis.__collectSix) __collectSix();\n");
  const fs::path stale = root / "stale";
  run = launch(stale, evalBundle, "discarded-in-eval");
  EXPECT(run.status == 0 && run.printed("collections=6"));
  EXPECT(run.printed("cache not saved"));
  EXPECT(filesIn(stale).empty());
  EXPECT(launch(stale, evalBundle, "quit").printed(": none"));
}

static void testUnusableDirectory(const fs::path& root) {
  const fs::path bundle = root / "index.bundle";
  writeFile(bundle, bundleWithAnswer(3));
  writeFile(root / "file", "not a directory");
  const Launch run = launch(root / "file" / "cache", bundle, "quit");
  EXPECT(run.status == 0 && run.printed("answer=3"));
}

static void testOverride(const fs::path& root) {
  const fs::path cache = root / "cache";
  const fs::path bundle = root / "index.bundle";
  const fs::path file = root / "chosen.bin";
  const std::string environment =
      "RN_GPUI_V8_CODE_CACHE='" + file.string() + "'";
  writeFile(bundle, bundleWithAnswer(4));

  // Written as soon as the bundle has run, so a benchmark can quit at once.
  Launch run = launch(cache, bundle, "quit", environment);
  EXPECT(run.printed(": none") && run.printed("answer=4"));
  EXPECT(fs::exists(file));
  run = launch(cache, bundle, "quit", environment);
  EXPECT(run.printed(": accepted") && run.printed("answer=4"));
  EXPECT(!fs::exists(cache));
}

int main(int argc, char** argv) {
  if (argc == 4) {
    return launchApp(argv[2], argv[3], argv[1]);
  }
  self = fs::absolute(argv[0]).string();
  const auto run = [](void (*test)(const fs::path&)) {
    std::string pattern =
        (fs::temp_directory_path() / "v8-code-cache-XXXXXX").string();
    const fs::path root = ::mkdtemp(pattern.data());
    test(root);
    fs::remove_all(root);
  };
  run(testCache);
  run(testBusyStartup);
  run(testUnusableDirectory);
  run(testOverride);
  std::printf("v8 code cache: %s\n", failures ? "FAILED" : "ok");
  return failures ? 1 : 0;
}
