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
#include <cstring>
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

// `idle` stays up until a cache file appears or is replaced, `quit` exits as
// soon as the bundle has run.
static int
launchApp(const fs::path& directory, const fs::path& bundle, bool idle) {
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
      idle
          ? rngpui::v8engine::CodeCacheTiming{.startupDelayMs = 1, .quietMs = 1}
          : rngpui::v8engine::CodeCacheTiming{});

  const auto snapshot = [&] {
    std::set<std::pair<std::string, ino_t>> files;
    for (const auto& path : filesIn(directory)) {
      struct stat info{};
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

  const auto deadline =
      std::chrono::steady_clock::now() + std::chrono::seconds(20);
  while (idle && snapshot() == before &&
         std::chrono::steady_clock::now() < deadline) {
    std::deque<std::function<void()>> tasks;
    {
      std::lock_guard<std::mutex> lock(mutex);
      tasks.swap(queue);
    }
    for (auto& task : tasks) {
      task();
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
    return launchApp(argv[2], argv[3], std::strcmp(argv[1], "idle") == 0);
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
  run(testUnusableDirectory);
  run(testOverride);
  std::printf("v8 code cache: %s\n", failures ? "FAILED" : "ok");
  return failures ? 1 : 0;
}
