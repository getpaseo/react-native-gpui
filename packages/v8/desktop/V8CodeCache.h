#pragma once

#include <v8.h>

#include <atomic>
#include <condition_variable>
#include <cstddef>
#include <cstdint>
#include <filesystem>
#include <functional>
#include <memory>
#include <mutex>
#include <thread>

namespace rngpui::v8engine {

// One V8 code cache on disk. No operation throws, and every failure reads as
// "no usable cache": the caller then compiles from source.
class CodeCacheFile {
 public:
  struct Contents {
    // Empty when the file is missing, unreadable or damaged.
    std::unique_ptr<v8::ScriptCompiler::CachedData> data;
    bool exists = false;
  };

  // The cache of `bundle` for the running V8 version, V8 flags and CPU. Writing
  // it removes the directory's caches of other bundles and V8 builds. V8 must
  // be initialized.
  static CodeCacheFile inDirectory(
      const std::filesystem::path& directory,
      const uint8_t* bundle,
      size_t bundleSize);

  // Exactly this file, whatever bundle it was made from.
  static CodeCacheFile atPath(std::filesystem::path path);

  const std::filesystem::path& path() const {
    return path_;
  }

  Contents read() const;

  // Replaces the file in one step, so a reader sees the old bytes or the new.
  bool write(const v8::ScriptCompiler::CachedData& data) const;

 private:
  CodeCacheFile(std::filesystem::path path, bool ownsDirectory)
      : path_(std::move(path)), ownsDirectory_(ownsDirectory) {}

  void removeOtherCaches() const;

  std::filesystem::path path_;
  bool ownsDirectory_;
};

// When a new code cache is made, counted from the end of the bundle's run.
// Making it blocks JavaScript for a moment, so it waits for `startupDelayMs`
// and then for JavaScript to be quiet for `quietMs`. JavaScript that stays busy
// is interrupted at `deadlineMs`, because V8 discards the startup functions'
// bytecode when it waits too long.
struct CodeCacheTiming {
  int64_t startupDelayMs = 5000;
  int64_t quietMs = 500;
  int64_t deadlineMs = 8000;
};

// Saves one code cache after startup. It creates the cache on the JS thread and
// writes the file on its own thread.
class CodeCacheWriter {
 public:
  // Returns null when there is nothing worth saving.
  using Create =
      std::function<std::unique_ptr<v8::ScriptCompiler::CachedData>()>;

  CodeCacheWriter(
      CodeCacheFile file,
      std::function<void(std::function<void()>)> dispatch,
      Create create,
      CodeCacheTiming timing);

  // Cancels a save that has not started. `create` is not called afterwards.
  ~CodeCacheWriter();

  CodeCacheWriter(const CodeCacheWriter&) = delete;
  CodeCacheWriter& operator=(const CodeCacheWriter&) = delete;

  void noteJsActivity();

  // Runs `create` immediately on the calling JS thread if it has not started
  // yet and wakes the writer thread to persist the result off-thread. Safe to
  // call multiple times; calls after capture or cancellation are no-ops.
  void capture();

 private:
  struct State;
  static void run(
      const std::shared_ptr<State>& state,
      const CodeCacheFile& file);

  std::shared_ptr<State> state_;
  std::thread thread_;
};

} // namespace rngpui::v8engine
