#include "V8CodeCache.h"

#include <sys/stat.h>
#include <unistd.h>

#include <algorithm>
#include <chrono>
#include <cinttypes>
#include <climits>
#include <cstdio>
#include <cstring>
#include <string>
#include <string_view>
#include <utility>

namespace rngpui::v8engine {
namespace {

namespace fs = std::filesystem;
using CachedData = v8::ScriptCompiler::CachedData;

constexpr std::string_view kFilePrefix = "bundle-";
constexpr std::string_view kFileSuffix = ".v8cache";

// V8 checks the version, the flags and the source's length, but not that the
// bytes survived the disk, so the file carries its own size and hash. The
// header keeps the data aligned for V8, which would copy it otherwise.
struct Header {
  char magic[8];
  uint64_t size;
  uint64_t hash;
  uint64_t reserved;
};
static_assert(sizeof(Header) == 32);
constexpr char kMagic[8] = {'R', 'N', 'G', 'V', '8', 'C', 'C', '1'};

// XXH64 with seed 0: a multi-megabyte bundle is hashed on every launch.
constexpr uint64_t kPrime1 = 0x9E3779B185EBCA87ULL;
constexpr uint64_t kPrime2 = 0xC2B2AE3D27D4EB4FULL;
constexpr uint64_t kPrime3 = 0x165667B19E3779F9ULL;
constexpr uint64_t kPrime4 = 0x85EBCA77C2B2AE63ULL;
constexpr uint64_t kPrime5 = 0x27D4EB2F165667C5ULL;

uint64_t rotateLeft(uint64_t value, int bits) {
  return (value << bits) | (value >> (64 - bits));
}

template <typename T>
uint64_t load(const uint8_t* bytes) {
  T value;
  std::memcpy(&value, bytes, sizeof value);
  return value;
}

uint64_t hashRound(uint64_t lane, uint64_t input) {
  return rotateLeft(lane + input * kPrime2, 31) * kPrime1;
}

uint64_t hashBytes(const uint8_t* bytes, size_t size) {
  const uint8_t* const end = bytes + size;
  uint64_t hash = kPrime5;
  if (size >= 32) {
    uint64_t lanes[4] = {kPrime1 + kPrime2, kPrime2, 0, 0 - kPrime1};
    for (; end - bytes >= 32; bytes += 32) {
      for (int i = 0; i < 4; i++) {
        lanes[i] = hashRound(lanes[i], load<uint64_t>(bytes + i * 8));
      }
    }
    hash = rotateLeft(lanes[0], 1) + rotateLeft(lanes[1], 7) +
        rotateLeft(lanes[2], 12) + rotateLeft(lanes[3], 18);
    for (const uint64_t lane : lanes) {
      hash = (hash ^ hashRound(0, lane)) * kPrime1 + kPrime4;
    }
  }
  hash += size;
  for (; end - bytes >= 8; bytes += 8) {
    hash ^= hashRound(0, load<uint64_t>(bytes));
    hash = rotateLeft(hash, 27) * kPrime1 + kPrime4;
  }
  if (end - bytes >= 4) {
    hash ^= load<uint32_t>(bytes) * kPrime1;
    hash = rotateLeft(hash, 23) * kPrime2 + kPrime3;
    bytes += 4;
  }
  for (; bytes < end; bytes++) {
    hash = rotateLeft(hash ^ (*bytes * kPrime5), 11) * kPrime1;
  }
  hash = (hash ^ (hash >> 33)) * kPrime2;
  hash = (hash ^ (hash >> 29)) * kPrime3;
  return hash ^ (hash >> 32);
}

struct FileCloser {
  void operator()(FILE* file) const {
    std::fclose(file);
  }
};
using File = std::unique_ptr<FILE, FileCloser>;

int64_t steadyNowMs() {
  return std::chrono::duration_cast<std::chrono::milliseconds>(
             std::chrono::steady_clock::now().time_since_epoch())
      .count();
}

} // namespace

CodeCacheFile CodeCacheFile::inDirectory(
    const fs::path& directory,
    const uint8_t* bundle,
    size_t bundleSize) {
  char key[32];
  std::snprintf(
      key,
      sizeof key,
      "%016" PRIx64 "-%08" PRIx32,
      hashBytes(bundle, bundleSize),
      v8::ScriptCompiler::CachedDataVersionTag());
  std::string name(kFilePrefix);
  name.append(key).append(kFileSuffix);
  return CodeCacheFile(directory / name, true);
}

CodeCacheFile CodeCacheFile::atPath(fs::path path) {
  return CodeCacheFile(std::move(path), false);
}

CodeCacheFile::Contents CodeCacheFile::read() const {
  Contents contents;
  const File file(std::fopen(path_.c_str(), "rb"));
  if (!file) {
    return contents;
  }
  contents.exists = true;
  struct stat info;
  Header header;
  if (::fstat(::fileno(file.get()), &info) != 0 ||
      std::fread(&header, sizeof header, 1, file.get()) != 1 ||
      std::memcmp(header.magic, kMagic, sizeof kMagic) != 0 ||
      header.size == 0 || header.size > INT_MAX ||
      header.size + sizeof header != static_cast<uint64_t>(info.st_size)) {
    return contents;
  }
  std::unique_ptr<uint8_t[]> bytes(new uint8_t[header.size]);
  if (std::fread(bytes.get(), 1, header.size, file.get()) != header.size ||
      hashBytes(bytes.get(), header.size) != header.hash) {
    return contents;
  }
  contents.data = std::make_unique<CachedData>(
      bytes.release(), static_cast<int>(header.size), CachedData::BufferOwned);
  return contents;
}

bool CodeCacheFile::write(const CachedData& data) const {
  std::error_code error;
  if (ownsDirectory_) {
    fs::create_directories(path_.parent_path(), error);
  }
  std::string temporary = path_.string() + ".XXXXXX";
  const int descriptor = ::mkstemp(temporary.data());
  if (descriptor < 0) {
    return false;
  }
  const size_t size = static_cast<size_t>(data.length);
  Header header{.size = size, .hash = hashBytes(data.data, size)};
  std::memcpy(header.magic, kMagic, sizeof kMagic);
  FILE* file = ::fdopen(descriptor, "wb");
  bool written = file && std::fwrite(&header, sizeof header, 1, file) == 1 &&
      std::fwrite(data.data, 1, size, file) == size;
  // Closing flushes, which is where a full disk can show.
  written = (file ? std::fclose(file) : ::close(descriptor)) == 0 && written;
  if (written) {
    fs::rename(temporary, path_, error);
    written = !error;
  }
  if (!written) {
    fs::remove(temporary, error);
    return false;
  }
  if (ownsDirectory_) {
    removeOtherCaches();
  }
  return true;
}

void CodeCacheFile::removeOtherCaches() const {
  std::error_code error;
  fs::directory_iterator entry(path_.parent_path(), error);
  for (; !error && entry != fs::directory_iterator(); entry.increment(error)) {
    const std::string name = entry->path().filename().string();
    // Also matches the temporary files a crash left behind.
    if (name.starts_with(kFilePrefix) &&
        name.find(kFileSuffix) != std::string::npos &&
        name != path_.filename()) {
      std::error_code ignored;
      fs::remove(entry->path(), ignored);
    }
  }
}

struct CodeCacheWriter::State {
  // What became of the last task sent to the JS thread.
  enum class Attempt { kNone, kTooEarly, kFinished };

  std::function<void(std::function<void()>)> dispatch;
  CodeCacheTiming timing;
  const int64_t startMs = steadyNowMs();
  std::atomic<int64_t> lastActivityMs{startMs};

  std::mutex mutex;
  std::condition_variable changed;
  bool cancelled = false;
  Attempt attempt = Attempt::kNone;
  std::unique_ptr<CachedData> data;

  // Held while `create` runs, so cancelling waits for it. Empty once cancelled.
  std::mutex createMutex;
  Create create;
};

CodeCacheWriter::CodeCacheWriter(
    CodeCacheFile file,
    std::function<void(std::function<void()>)> dispatch,
    Create create,
    CodeCacheTiming timing)
    : state_(std::make_shared<State>()) {
  state_->dispatch = std::move(dispatch);
  state_->create = std::move(create);
  state_->timing = timing;
  thread_ = std::thread(
      [state = state_, file = std::move(file)] { run(state, file); });
}

CodeCacheWriter::~CodeCacheWriter() {
  {
    std::lock_guard<std::mutex> lock(state_->mutex);
    state_->cancelled = true;
  }
  state_->changed.notify_all();
  {
    std::lock_guard<std::mutex> lock(state_->createMutex);
    state_->create = nullptr;
  }
  thread_.join();
}

void CodeCacheWriter::noteJsActivity() {
  state_->lastActivityMs.store(steadyNowMs(), std::memory_order_relaxed);
}

void CodeCacheWriter::capture() {
  std::unique_ptr<CachedData> data;
  bool finished = false;
  {
    std::lock_guard<std::mutex> createLock(state_->createMutex);
    if (state_->create) {
      auto create = std::move(state_->create);
      data = create();
      finished = true;
    }
  }
  if (!finished) {
    return;
  }
  {
    std::lock_guard<std::mutex> stateLock(state_->mutex);
    if (!state_->cancelled && state_->attempt != State::Attempt::kFinished) {
      state_->data = std::move(data);
      state_->attempt = State::Attempt::kFinished;
    }
  }
  state_->changed.notify_all();
}

void CodeCacheWriter::run(
    const std::shared_ptr<State>& state,
    const CodeCacheFile& file) {
  std::unique_lock<std::mutex> lock(state->mutex);
  const auto finishedOrCancelled = [&] {
    return state->cancelled || state->attempt == State::Attempt::kFinished;
  };
  const auto waitFor = [&](int64_t ms) {
    return state->changed.wait_for(
        lock, std::chrono::milliseconds(ms), finishedOrCancelled);
  };
  if (waitFor(state->timing.startupDelayMs) && state->cancelled) {
    return;
  }
  const int64_t deadline = state->startMs + state->timing.deadlineMs;
  while (state->attempt != State::Attempt::kFinished) {
    const int64_t lastActivity =
        state->lastActivityMs.load(std::memory_order_relaxed);
    const int64_t remaining =
        std::min(lastActivity + state->timing.quietMs, deadline) -
        steadyNowMs();
    if (remaining > 0) {
      if (waitFor(remaining)) {
        if (state->cancelled) {
          return;
        }
        break;
      }
      continue;
    }
    state->attempt = State::Attempt::kNone;
    lock.unlock();
    state->dispatch([state, lastActivity, deadline] {
      std::unique_ptr<CachedData> data;
      auto attempt = State::Attempt::kTooEarly;
      {
        std::lock_guard<std::mutex> createLock(state->createMutex);
        // JavaScript queued before this task means it was not quiet after all.
        const bool quiet = state->lastActivityMs.load(
                               std::memory_order_relaxed) == lastActivity;
        if (state->create && (quiet || steadyNowMs() >= deadline)) {
          auto create = std::move(state->create);
          data = create();
          attempt = State::Attempt::kFinished;
        }
      }
      std::lock_guard<std::mutex> stateLock(state->mutex);
      if (state->attempt != State::Attempt::kFinished) {
        state->data = std::move(data);
        state->attempt = attempt;
      }
      state->changed.notify_all();
    });
    lock.lock();
    state->changed.wait(lock, [&] {
      return state->cancelled || state->attempt != State::Attempt::kNone;
    });
    if (state->cancelled) {
      return;
    }
  }
  const std::unique_ptr<CachedData> data = std::move(state->data);
  lock.unlock();
  if (data && file.write(*data)) {
    std::fprintf(stderr, "[v8] code cache written: %d bytes\n", data->length);
  }
}

} // namespace rngpui::v8engine
