#include "GpuiHttpClient.h"
#include <react/io/BlobModule.h>
#include "GpuiNetworkConfig.h"
#include "GpuiNetworkRequest.h"

#include <curl/curl.h>

#include <folly/Uri.h>
#include <folly/io/IOBuf.h>
#include <glog/logging.h>
#include <algorithm>
#include <array>
#include <atomic>
#include <cctype>
#include <chrono>
#include <condition_variable>
#include <cstddef>
#include <cstdint>
#include <deque>
#include <limits>
#include <memory>
#include <mutex>
#include <optional>
#include <string>
#include <string_view>
#include <thread>
#include <unordered_map>
#include <utility>
#include <vector>

namespace rngpui {
namespace {
using namespace facebook::react;
using HttpClock = std::chrono::steady_clock;

// Bounded libcurl multi pool limits with per-host fairness: caps active
// transfers per host so a stalled or slow host cannot starve unrelated hosts
// or localhost APIs, while keeping total sockets and FDs tightly bounded under
// low Unix FD limits (e.g. macOS 256-FD GUI default).
constexpr size_t kMaxActivePerHost = 6;
constexpr size_t kMaxActiveTransfers = 48;
constexpr long kMaxTotalConnections = 32;
constexpr long kMaxHostConnections = 6;
constexpr long kMaxCachedConnections = 16;
constexpr int kMaxMultiPollTimeoutMs = 500;

// curl_global_init() is not thread-safe and has to run before any other libcurl
// call, so every client construction goes through call_once().
void ensureCurlInitialized() {
  static std::once_flag once;
  std::call_once(once, []() { curl_global_init(CURL_GLOBAL_DEFAULT); });
}

struct SharedCookies {
  CURLSH* handle{curl_share_init()};
  // libcurl asks for a different lock for each kind of shared data.
  std::array<std::mutex, CURL_LOCK_DATA_LAST> mutexes;

  SharedCookies() {
    curl_share_setopt(handle, CURLSHOPT_LOCKFUNC, lock);
    curl_share_setopt(handle, CURLSHOPT_UNLOCKFUNC, unlock);
    curl_share_setopt(handle, CURLSHOPT_USERDATA, this);
    curl_share_setopt(handle, CURLSHOPT_SHARE, CURL_LOCK_DATA_COOKIE);
  }
  ~SharedCookies() {
    curl_share_cleanup(handle);
  }

  static void lock(CURL*, curl_lock_data kind, curl_lock_access, void* data) {
    mutexFor(kind, data).lock();
  }
  static void unlock(CURL*, curl_lock_data kind, void* data) {
    mutexFor(kind, data).unlock();
  }

  // Aborts on an unknown kind: libcurl's C frames cannot unwind an exception.
  static std::mutex& mutexFor(curl_lock_data kind, void* data) {
    auto& mutexes = static_cast<SharedCookies*>(data)->mutexes;
    const auto index = static_cast<std::size_t>(kind);
    CHECK_LT(index, mutexes.size());
    return mutexes[index];
  }
};

// Immortal singleton: accessed by the detached multi loop thread across exit.
SharedCookies& sharedCookies() {
  static auto* cookies = new SharedCookies();
  return *cookies;
}

// Shared by the multi pool and the token handed back to the caller: cancel()
// can be called from any thread at any time.
struct CurlCancellation {
  std::atomic<bool> cancelled{false};
};

struct InFlightTracker {
  std::atomic<uint64_t> count{0};
  std::mutex mutex;
  std::unordered_map<std::string, uint64_t> urls;
};

// Immortal singleton: mutated by `~RequestActivity()` on the detached multi
// loop thread across process teardown.
InFlightTracker& inFlightTracker() {
  static auto* tracker = new InFlightTracker();
  return *tracker;
}

struct RequestActivity {
  explicit RequestActivity(const std::string& url) : url_(url) {
    auto& tracker = inFlightTracker();
    tracker.count.fetch_add(1, std::memory_order_relaxed);
    std::lock_guard<std::mutex> lock(tracker.mutex);
    ++tracker.urls[url_];
  }
  ~RequestActivity() {
    auto& tracker = inFlightTracker();
    tracker.count.fetch_sub(1, std::memory_order_relaxed);
    std::lock_guard<std::mutex> lock(tracker.mutex);
    auto it = tracker.urls.find(url_);
    if (it != tracker.urls.end() && --it->second == 0) {
      tracker.urls.erase(it);
    }
  }

 private:
  std::string url_;
};

struct UrlAuthority {
  std::string key;
  bool loopback{false};
};

UrlAuthority parseUrlAuthority(const std::string& url) {
  const auto marker = url.find("://");
  if (marker == std::string::npos) {
    return {"", false};
  }
  std::string scheme = url.substr(0, marker);
  for (char& ch : scheme) {
    ch = static_cast<char>(std::tolower(static_cast<unsigned char>(ch)));
  }
  auto rest = url.substr(marker + 3);
  rest = rest.substr(0, rest.find_first_of("/?#"));
  const auto at = rest.rfind('@');
  if (at != std::string::npos) {
    rest = rest.substr(at + 1);
  }
  std::string host;
  std::string port;
  if (!rest.empty() && rest.front() == '[') {
    const auto close = rest.find(']');
    if (close != std::string::npos) {
      host = rest.substr(1, close - 1);
      if (close + 1 < rest.size() && rest[close + 1] == ':') {
        port = rest.substr(close + 2);
      }
    } else {
      host = rest;
    }
  } else {
    const auto colon = rest.find(':');
    host = rest.substr(0, colon);
    if (colon != std::string::npos) {
      port = rest.substr(colon + 1);
    }
  }
  for (char& ch : host) {
    ch = static_cast<char>(std::tolower(static_cast<unsigned char>(ch)));
  }
  if (port.empty()) {
    port = (scheme == "https") ? "443" : "80";
  }
  const bool loopback = host == "localhost" || host == "::1" ||
      host == "127.0.0.1" || host.starts_with("127.") ||
      (host.size() > 10 &&
       host.compare(host.size() - 10, 10, ".localhost") == 0);
  return {scheme + "://" + host + ":" + port, loopback};
}

struct CurlTransfer {
  std::shared_ptr<CurlCancellation> cancellation;
  http::NetworkCallbacks callbacks;
  std::string body;
  http::Headers responseHeaders;
  int64_t receivedBytes{0};
  int64_t totalBytes{-1};
  int64_t uploadedBytes{0};
  int64_t totalUploadBytes{-1};
};

bool isCancelled(const CurlTransfer& transfer) {
  return transfer.cancellation->cancelled.load(std::memory_order_acquire);
}

// Returning a short count makes libcurl abort the transfer with
// CURLE_WRITE_ERROR, which is how cancellation interrupts a download in
// progress.
size_t writeCallback(char* data, size_t size, size_t count, void* userData) {
  auto& transfer = *static_cast<CurlTransfer*>(userData);
  if (isCancelled(transfer)) {
    return 0;
  }

  const auto length = static_cast<int64_t>(size * count);

  // `sendIncrementalUpdates` asks for the body as it arrives instead of one
  // buffer at the end; the two delivery styles are mutually exclusive.
  if (transfer.callbacks.sendIncrementalUpdates &&
      transfer.callbacks.onBodyIncremental) {
    const int64_t consumed = transfer.callbacks.onBodyIncremental(
        transfer.receivedBytes,
        transfer.totalBytes,
        folly::IOBuf::copyBuffer(data, static_cast<size_t>(length)));
    if (consumed < length) {
      return 0;
    }
  } else {
    transfer.body.append(data, static_cast<size_t>(length));
  }

  transfer.receivedBytes += length;
  if (transfer.callbacks.sendProgressUpdates &&
      transfer.callbacks.onBodyProgress) {
    transfer.callbacks.onBodyProgress(
        transfer.receivedBytes, transfer.totalBytes);
  }
  return size * count;
}

// libcurl hands the header block over one line at a time, status line first and
// a blank line last.
size_t headerCallback(char* data, size_t size, size_t count, void* userData) {
  auto& transfer = *static_cast<CurlTransfer*>(userData);
  const size_t length = size * count;
  const std::string_view line(data, length);

  if (isCancelled(transfer)) {
    return 0;
  }
  if (line.starts_with("HTTP/")) {
    // libcurl reports each redirect/interim response header block. Only the
    // final response headers belong on the Fetch Response.
    transfer.responseHeaders.clear();
  }
  if (line == "\r\n" || line == "\n") {
    return length; // End of the response header block.
  }

  const size_t colon = line.find(':');
  if (colon != std::string_view::npos) {
    std::string_view name = line.substr(0, colon);
    std::string_view value = line.substr(colon + 1);
    while (!value.empty() && (value.front() == ' ' || value.front() == '\t')) {
      value.remove_prefix(1);
    }
    while (
        !value.empty() &&
        (value.back() == '\r' || value.back() == '\n' || value.back() == ' ')) {
      value.remove_suffix(1);
    }
    transfer.responseHeaders.emplace_back(
        std::string(name), std::string(value));
  }
  return length;
}

// The callback that keeps cancellation responsive between writes and, as a
// side effect, tells us the expected body size for progress reporting.
int progressCallback(
    void* userData,
    curl_off_t dltotal,
    curl_off_t /*dlnow*/,
    curl_off_t ultotal,
    curl_off_t ulnow) {
  auto& transfer = *static_cast<CurlTransfer*>(userData);
  if (dltotal > 0) {
    transfer.totalBytes = static_cast<int64_t>(dltotal);
  }
  if (ultotal >= 0) {
    transfer.totalUploadBytes = static_cast<int64_t>(ultotal);
  }
  if (ulnow >= 0 && static_cast<int64_t>(ulnow) != transfer.uploadedBytes) {
    transfer.uploadedBytes = static_cast<int64_t>(ulnow);
    if (transfer.callbacks.onUploadProgress) {
      transfer.callbacks.onUploadProgress(
          transfer.uploadedBytes, transfer.totalUploadBytes);
    }
  }
  return isCancelled(transfer) ? 1 : 0; // Non-zero aborts the transfer.
}

struct CurlHandle {
  CURL* handle{nullptr};
  curl_slist* headers{nullptr};
  curl_mime* mime{nullptr};

  void reset() {
    // libcurl requires mime and slist headers to remain valid until after
    // curl_easy_cleanup().
    if (handle != nullptr) {
      curl_easy_cleanup(handle);
      handle = nullptr;
    }
    if (mime != nullptr) {
      curl_mime_free(mime);
      mime = nullptr;
    }
    if (headers != nullptr) {
      curl_slist_free_all(headers);
      headers = nullptr;
    }
  }

  ~CurlHandle() {
    reset();
  }
};

constexpr uint8_t kBase64Invalid = 0xff;

constexpr std::array<uint8_t, 256> makeBase64DecodeTable() {
  std::array<uint8_t, 256> table{};
  for (auto& entry : table) {
    entry = kBase64Invalid;
  }
  for (uint8_t i = 0; i < 26; ++i) {
    table[static_cast<unsigned char>('A' + i)] = i;
    table[static_cast<unsigned char>('a' + i)] = static_cast<uint8_t>(26 + i);
  }
  for (uint8_t i = 0; i < 10; ++i) {
    table[static_cast<unsigned char>('0' + i)] = static_cast<uint8_t>(52 + i);
  }
  table[static_cast<unsigned char>('+')] = 62;
  table[static_cast<unsigned char>('/')] = 63;
  return table;
}

constexpr auto kBase64DecodeTable = makeBase64DecodeTable();

} // namespace

std::optional<std::string> decodeBase64(std::string_view input) {
  std::string result;
  result.reserve(input.size() * 3 / 4);
  uint32_t value = 0;
  int bits = -8;
  for (unsigned char ch : input) {
    if (ch == '=') {
      break;
    }
    if (ch == ' ' || ch == '\r' || ch == '\n' || ch == '\t') {
      continue;
    }
    const uint8_t index = kBase64DecodeTable[ch];
    if (index == kBase64Invalid) {
      return std::nullopt;
    }
    value = (value << 6) | static_cast<uint32_t>(index);
    bits += 6;
    if (bits >= 0) {
      result.push_back(static_cast<char>((value >> bits) & 0xff));
      bits -= 8;
    }
  }
  return result;
}

namespace {

bool addFormData(curl_mime* mime, const http::FormData& fields) {
  for (const auto& field : fields) {
    auto* part = curl_mime_addpart(mime);
    curl_mime_name(part, field.fieldName.c_str());
    std::string filename;
    for (const auto& [name, value] : field.headers) {
      if (name == "Content-Type" || name == "content-type") {
        curl_mime_type(part, value.c_str());
      } else if (
          name == "Content-Disposition" || name == "content-disposition") {
        const auto filenamePos = value.find("filename=\"");
        if (filenamePos != std::string::npos) {
          const auto start = filenamePos + 10;
          const auto end = value.find('"', start);
          if (end != std::string::npos) {
            filename = value.substr(start, end - start);
          }
        }
      }
    }
    if (field.string) {
      curl_mime_data(part, field.string->data(), field.string->size());
    } else if (field.uri) {
      std::string path = *field.uri;
      if (path.starts_with("file://")) {
        path.erase(0, 7);
      }
      if (curl_mime_filedata(part, path.c_str()) != CURLE_OK) {
        return false;
      }
      if (!filename.empty()) {
        curl_mime_filename(part, filename.c_str());
      }
    }
  }
  return true;
}

struct EagerBlobResponse {
  bool invalidUrl{false};
  std::string invalidUrlError;
  std::optional<std::string> data;
};

EagerBlobResponse readBlobUrlEagerly(const std::string& url) {
  EagerBlobResponse response;
  try {
    const folly::Uri uri(url);
    auto path = uri.path();
    while (!path.empty() && path.front() == '/') {
      path.erase(path.begin());
    }
    uint64_t offset = 0;
    uint64_t size = std::numeric_limits<uint64_t>::max();
    const auto query = uri.query();
    const auto offsetKey = query.find("offset=");
    if (offsetKey != std::string::npos) {
      offset = std::stoull(query.substr(offsetKey + 7));
    }
    const auto sizeKey = query.find("size=");
    if (sizeKey != std::string::npos) {
      size = std::stoull(query.substr(sizeKey + 5));
    }
    response.data = readBlob(path, offset, size);
  } catch (const std::exception& error) {
    response.invalidUrl = true;
    response.invalidUrlError = std::string("Invalid Blob URL: ") + error.what();
  }
  return response;
}

struct CurlHttpRequest {
  CurlTransfer transfer;
  std::string method;
  std::string url;
  UrlAuthority authority;
  http::Headers requestHeaders;
  http::Body requestBody;
  std::optional<std::string> requestBodyBuffer;
  std::optional<EagerBlobResponse> eagerBlob;
  uint32_t timeout{0};
  HttpClock::time_point submittedAt{HttpClock::now()};
  size_t resolverAttempt{0};
  CurlHandle curl;
  std::unique_ptr<RequestActivity> activity;
};

void completeRequest(
    std::shared_ptr<CurlHttpRequest> req,
    std::string error,
    bool timeoutError) {
  if (req->transfer.callbacks.onResponseComplete) {
    req->transfer.callbacks.onResponseComplete(std::move(error), timeoutError);
  }
  req->activity.reset();
}

void deliverBlobRequest(std::shared_ptr<CurlHttpRequest> req) {
  if (isCancelled(req->transfer)) {
    completeRequest(std::move(req), "Request cancelled", false);
    return;
  }
  const auto& blob = *req->eagerBlob;
  if (blob.invalidUrl) {
    completeRequest(std::move(req), blob.invalidUrlError, false);
    return;
  }
  if (!blob.data) {
    if (req->transfer.callbacks.onResponse) {
      req->transfer.callbacks.onResponse(404, {}, req->url);
    }
    completeRequest(std::move(req), "Blob URL is no longer available", false);
    return;
  }
  if (req->transfer.callbacks.onResponse) {
    req->transfer.callbacks.onResponse(
        200,
        {{"Content-Length", std::to_string(blob.data->size())},
         {"Content-Type", "application/octet-stream"}},
        req->url);
  }
  if (req->transfer.callbacks.sendIncrementalUpdates &&
      req->transfer.callbacks.onBodyIncremental) {
    req->transfer.callbacks.onBodyIncremental(
        0,
        static_cast<int64_t>(blob.data->size()),
        folly::IOBuf::copyBuffer(*blob.data));
  } else if (req->transfer.callbacks.onBody) {
    req->transfer.callbacks.onBody(folly::IOBuf::copyBuffer(*blob.data));
  }
  completeRequest(std::move(req), "", false);
}

// Applies the remaining timeout budget on `req.curl.handle`, clamping to
// `long::max()` so uint32_t values > INT32_MAX never wrap negative on Windows
// LLP64. Returns false if the request's timeout has already expired.
bool applyRemainingTimeout(
    CurlHttpRequest& req,
    std::string& errorOut,
    bool& timeoutOut) {
  timeoutOut = false;
  if (req.timeout == 0) {
    return true;
  }
  const auto elapsedMs = std::chrono::duration_cast<std::chrono::milliseconds>(
                             HttpClock::now() - req.submittedAt)
                             .count();
  const int64_t remainingMs = static_cast<int64_t>(req.timeout) - elapsedMs;
  if (remainingMs <= 0) {
    errorOut = curl_easy_strerror(CURLE_OPERATION_TIMEDOUT);
    timeoutOut = true;
    return false;
  }
  const int64_t clamped = std::min<int64_t>(
      remainingMs, static_cast<int64_t>(std::numeric_limits<long>::max()));
  const long timeoutMs = std::max<long>(1L, static_cast<long>(clamped));
  if (req.curl.handle != nullptr) {
    curl_easy_setopt(req.curl.handle, CURLOPT_TIMEOUT_MS, timeoutMs);
  }
  return true;
}

bool prepareEasyHandle(
    CurlHttpRequest& req,
    std::string& errorOut,
    bool& timeoutOut) {
  timeoutOut = false;
  if (isCancelled(req.transfer)) {
    errorOut = "Request cancelled";
    return false;
  }
  if (!applyRemainingTimeout(req, errorOut, timeoutOut)) {
    return false;
  }

  req.curl.handle = curl_easy_init();
  if (req.curl.handle == nullptr) {
    errorOut = "libcurl: could not create an easy handle";
    return false;
  }

  for (const auto& [name, value] : req.requestHeaders) {
    const std::string line = name + ": " + value;
    req.curl.headers = curl_slist_append(req.curl.headers, line.c_str());
  }

  curl_easy_setopt(req.curl.handle, CURLOPT_URL, req.url.c_str());
  curl_easy_setopt(req.curl.handle, CURLOPT_USERAGENT, "react-native-gpui/0.1");
  applyNetworkConfig(req.curl.handle, req.url);
  curl_easy_setopt(req.curl.handle, CURLOPT_NOSIGNAL, 1L);
  curl_easy_setopt(req.curl.handle, CURLOPT_FOLLOWLOCATION, 1L);
  curl_easy_setopt(req.curl.handle, CURLOPT_ACCEPT_ENCODING, "");
  curl_easy_setopt(req.curl.handle, CURLOPT_SHARE, sharedCookies().handle);
  if (req.requestBody.withCredentials) {
    // Enables libcurl's in-memory cookie engine. Cookie data is shared between
    // requests for the lifetime of the process and is never written to disk.
    curl_easy_setopt(req.curl.handle, CURLOPT_COOKIEFILE, "");
  }
  curl_easy_setopt(req.curl.handle, CURLOPT_WRITEFUNCTION, writeCallback);
  curl_easy_setopt(req.curl.handle, CURLOPT_WRITEDATA, &req.transfer);
  curl_easy_setopt(req.curl.handle, CURLOPT_HEADERFUNCTION, headerCallback);
  curl_easy_setopt(req.curl.handle, CURLOPT_HEADERDATA, &req.transfer);
  curl_easy_setopt(req.curl.handle, CURLOPT_NOPROGRESS, 0L);
  curl_easy_setopt(req.curl.handle, CURLOPT_XFERINFOFUNCTION, progressCallback);
  curl_easy_setopt(req.curl.handle, CURLOPT_XFERINFODATA, &req.transfer);
  if (req.curl.headers != nullptr) {
    curl_easy_setopt(req.curl.handle, CURLOPT_HTTPHEADER, req.curl.headers);
  }
  if (req.timeout > 0) {
    // `XMLHttpRequest.timeout` is in milliseconds, 0 meaning "no timeout".
    if (!applyRemainingTimeout(req, errorOut, timeoutOut)) {
      req.curl.reset();
      return false;
    }
  } else {
    curl_easy_setopt(req.curl.handle, CURLOPT_CONNECTTIMEOUT_MS, 30000L);
  }
  curl_easy_setopt(req.curl.handle, CURLOPT_TCP_KEEPALIVE, 1L);
  if (req.method != "GET" && req.method != "get") {
    curl_easy_setopt(
        req.curl.handle, CURLOPT_CUSTOMREQUEST, req.method.c_str());
  }

  // libcurl reads CURLOPT_POSTFIELDS during the transfer, without a copy, so
  // decoded buffers live on `req` until `req.curl.reset()`.
  if (req.requestBody.formData) {
    req.curl.mime = curl_mime_init(req.curl.handle);
    if (req.curl.mime == nullptr ||
        !addFormData(req.curl.mime, *req.requestBody.formData)) {
      req.curl.reset();
      errorOut = "Invalid FormData request body";
      return false;
    }
    curl_easy_setopt(req.curl.handle, CURLOPT_MIMEPOST, req.curl.mime);
  } else if (req.requestBody.blob) {
    // `sendRequest()` eagerly copied valid blobs into `requestBody.string`; a
    // remaining `blob` means the blob was already gone before submission.
    req.curl.reset();
    errorOut = "Blob request body is no longer available";
    return false;
  } else if (req.requestBody.base64) {
    req.requestBodyBuffer = decodeBase64(*req.requestBody.base64);
    if (!req.requestBodyBuffer) {
      req.curl.reset();
      errorOut = "Invalid base64 request body";
      return false;
    }
    curl_easy_setopt(
        req.curl.handle, CURLOPT_POSTFIELDS, req.requestBodyBuffer->data());
    curl_easy_setopt(
        req.curl.handle,
        CURLOPT_POSTFIELDSIZE_LARGE,
        static_cast<curl_off_t>(req.requestBodyBuffer->size()));
  } else if (req.requestBody.string.has_value()) {
    curl_easy_setopt(
        req.curl.handle, CURLOPT_POSTFIELDS, req.requestBody.string->data());
    curl_easy_setopt(
        req.curl.handle,
        CURLOPT_POSTFIELDSIZE_LARGE,
        static_cast<curl_off_t>(req.requestBody.string->size()));
  }

  return true;
}

class CurlMultiPool {
 public:
  CurlMultiPool() {
    ensureCurlInitialized();
    multi_ = curl_multi_init();
    if (multi_ != nullptr) {
      curl_multi_setopt(
          multi_, CURLMOPT_MAX_TOTAL_CONNECTIONS, kMaxTotalConnections);
      curl_multi_setopt(
          multi_, CURLMOPT_MAX_HOST_CONNECTIONS, kMaxHostConnections);
      curl_multi_setopt(multi_, CURLMOPT_MAXCONNECTS, kMaxCachedConnections);
      curl_multi_setopt(multi_, CURLMOPT_PIPELINING, CURLPIPE_MULTIPLEX);
    }
    std::thread([this]() { runLoop(); }).detach();
  }

  void submit(std::shared_ptr<CurlHttpRequest> req) {
    {
      std::lock_guard<std::mutex> lock(queueMutex_);
      incoming_.push_back(std::move(req));
    }
    cv_.notify_one();
    if (multi_ != nullptr) {
      curl_multi_wakeup(multi_);
    }
  }

  void notifyCancel(const std::shared_ptr<CurlCancellation>& cancellation) {
    cancellation->cancelled.store(true, std::memory_order_release);
    {
      std::lock_guard<std::mutex> lock(queueMutex_);
      hasCancellations_ = true;
    }
    cv_.notify_one();
    if (multi_ != nullptr) {
      curl_multi_wakeup(multi_);
    }
  }

 private:
  void runLoop() {
    std::deque<std::shared_ptr<CurlHttpRequest>> pending;
    std::unordered_map<CURL*, std::shared_ptr<CurlHttpRequest>> active;
    std::unordered_map<std::string, size_t> activePerHost;

    for (;;) {
      bool sawCancellations = false;
      {
        std::unique_lock<std::mutex> lock(queueMutex_);
        if (active.empty() && pending.empty() && incoming_.empty() &&
            !hasCancellations_) {
          cv_.wait(lock, [this]() {
            return !incoming_.empty() || hasCancellations_;
          });
        }
        while (!incoming_.empty()) {
          pending.push_back(std::move(incoming_.front()));
          incoming_.pop_front();
        }
        sawCancellations = hasCancellations_;
        hasCancellations_ = false;
      }

      if (sawCancellations) {
        cancelActiveTransfers(active, activePerHost);
        cancelPendingTransfers(pending);
      }

      expireTimedOutPending(pending);
      promotePendingTransfers(pending, active, activePerHost);

      if (active.empty()) {
        continue;
      }

      int stillRunning = 0;
      CURLMcode mc = CURLM_OK;
      do {
        mc = curl_multi_perform(multi_, &stillRunning);
      } while (mc == CURLM_CALL_MULTI_PERFORM);
      if (mc != CURLM_OK) {
        LOG(WARNING) << "[gpui-http] curl_multi_perform failed: "
                     << curl_multi_strerror(mc);
      }

      const bool completedAny = drainCompletedTransfers(active, activePerHost);

      if (completedAny && !pending.empty()) {
        continue;
      }

      bool hasQueuedWork = false;
      {
        std::lock_guard<std::mutex> lock(queueMutex_);
        hasQueuedWork = !incoming_.empty() || hasCancellations_;
      }
      if (hasQueuedWork || active.empty()) {
        continue;
      }

      const int pollTimeoutMs = computePollTimeoutMs(pending);
      const CURLMcode pollRc =
          curl_multi_poll(multi_, nullptr, 0, pollTimeoutMs, nullptr);
      if (pollRc != CURLM_OK) {
        LOG(WARNING) << "[gpui-http] curl_multi_poll failed: "
                     << curl_multi_strerror(pollRc);
        std::this_thread::sleep_for(std::chrono::milliseconds(10));
      }
    }
  }

  static void decrementHostActive(
      std::unordered_map<std::string, size_t>& activePerHost,
      const std::string& hostKey) {
    auto it = activePerHost.find(hostKey);
    if (it != activePerHost.end() && --it->second == 0) {
      activePerHost.erase(it);
    }
  }

  void cancelActiveTransfers(
      std::unordered_map<CURL*, std::shared_ptr<CurlHttpRequest>>& active,
      std::unordered_map<std::string, size_t>& activePerHost) {
    std::vector<std::shared_ptr<CurlHttpRequest>> cancelled;
    for (auto it = active.begin(); it != active.end();) {
      if (isCancelled(it->second->transfer)) {
        curl_multi_remove_handle(multi_, it->first);
        it->second->curl.reset();
        decrementHostActive(activePerHost, it->second->authority.key);
        cancelled.push_back(std::move(it->second));
        it = active.erase(it);
      } else {
        ++it;
      }
    }
    for (auto& req : cancelled) {
      completeRequest(std::move(req), "Request cancelled", false);
    }
  }

  void cancelPendingTransfers(
      std::deque<std::shared_ptr<CurlHttpRequest>>& pending) {
    std::deque<std::shared_ptr<CurlHttpRequest>> kept;
    while (!pending.empty()) {
      auto req = std::move(pending.front());
      pending.pop_front();
      if (isCancelled(req->transfer)) {
        completeRequest(std::move(req), "Request cancelled", false);
      } else {
        kept.push_back(std::move(req));
      }
    }
    pending = std::move(kept);
  }

  void expireTimedOutPending(
      std::deque<std::shared_ptr<CurlHttpRequest>>& pending) {
    if (pending.empty()) {
      return;
    }
    const auto now = HttpClock::now();
    std::deque<std::shared_ptr<CurlHttpRequest>> kept;
    while (!pending.empty()) {
      auto req = std::move(pending.front());
      pending.pop_front();
      if (!req->eagerBlob && req->timeout > 0) {
        const auto elapsedMs =
            std::chrono::duration_cast<std::chrono::milliseconds>(
                now - req->submittedAt)
                .count();
        if (elapsedMs >= static_cast<int64_t>(req->timeout)) {
          completeRequest(
              std::move(req),
              curl_easy_strerror(CURLE_OPERATION_TIMEDOUT),
              true);
          continue;
        }
      }
      kept.push_back(std::move(req));
    }
    pending = std::move(kept);
  }

  void promotePendingTransfers(
      std::deque<std::shared_ptr<CurlHttpRequest>>& pending,
      std::unordered_map<CURL*, std::shared_ptr<CurlHttpRequest>>& active,
      std::unordered_map<std::string, size_t>& activePerHost) {
    if (pending.empty()) {
      return;
    }
    std::deque<std::shared_ptr<CurlHttpRequest>> remaining;
    while (!pending.empty()) {
      auto req = std::move(pending.front());
      pending.pop_front();

      if (isCancelled(req->transfer)) {
        completeRequest(std::move(req), "Request cancelled", false);
        continue;
      }
      // Local in-memory `blob:` reads consume zero FDs/sockets and must never
      // be blocked behind HTTP transfer limits.
      if (req->eagerBlob.has_value()) {
        deliverBlobRequest(std::move(req));
        continue;
      }

      const size_t hostActive = activePerHost[req->authority.key];
      const bool underHostCap = hostActive < kMaxActivePerHost;
      const bool underGlobalCap =
          active.size() < kMaxActiveTransfers || req->authority.loopback;
      if (!underHostCap || !underGlobalCap) {
        remaining.push_back(std::move(req));
        continue;
      }

      if (multi_ == nullptr) {
        completeRequest(
            std::move(req), "libcurl: could not create a multi handle", false);
        continue;
      }

      std::string error;
      bool timedOut = false;
      if (!prepareEasyHandle(*req, error, timedOut)) {
        completeRequest(std::move(req), std::move(error), timedOut);
        continue;
      }

      const CURLMcode addResult =
          curl_multi_add_handle(multi_, req->curl.handle);
      if (addResult != CURLM_OK) {
        req->curl.reset();
        completeRequest(std::move(req), curl_multi_strerror(addResult), false);
        continue;
      }
      ++activePerHost[req->authority.key];
      active.emplace(req->curl.handle, std::move(req));
    }
    pending = std::move(remaining);
  }

  bool drainCompletedTransfers(
      std::unordered_map<CURL*, std::shared_ptr<CurlHttpRequest>>& active,
      std::unordered_map<std::string, size_t>& activePerHost) {
    bool completedAny = false;
    int msgsLeft = 0;
    while (CURLMsg* msg = curl_multi_info_read(multi_, &msgsLeft)) {
      if (msg->msg != CURLMSG_DONE) {
        continue;
      }
      CURL* easy = msg->easy_handle;
      CURLcode result = msg->data.result;
      auto it = active.find(easy);
      if (it == active.end()) {
        continue;
      }
      auto req = std::move(it->second);
      active.erase(it);
      curl_multi_remove_handle(multi_, easy);

      // A name the DNS-over-HTTPS server could not give goes to the next
      // server, then to the system resolver, as long as nothing has come back
      // yet and the request's timeout budget has not expired.
      if (result == CURLE_COULDNT_RESOLVE_HOST &&
          req->transfer.responseHeaders.empty() && req->transfer.body.empty() &&
          !isCancelled(req->transfer) &&
          fallBackResolver(req->curl.handle, req->resolverAttempt)) {
        std::string timeoutErrorText;
        bool timedOut = false;
        if (!applyRemainingTimeout(*req, timeoutErrorText, timedOut)) {
          result = CURLE_OPERATION_TIMEDOUT;
        } else {
          const CURLMcode readd =
              curl_multi_add_handle(multi_, req->curl.handle);
          if (readd == CURLM_OK) {
            active.emplace(req->curl.handle, std::move(req));
            continue;
          }
          result = CURLE_FAILED_INIT;
        }
      }

      decrementHostActive(activePerHost, req->authority.key);
      completedAny = true;
      long responseCode = 0;
      char* effectiveUrlValue = nullptr;
      curl_easy_getinfo(
          req->curl.handle, CURLINFO_RESPONSE_CODE, &responseCode);
      curl_easy_getinfo(
          req->curl.handle, CURLINFO_EFFECTIVE_URL, &effectiveUrlValue);
      const std::string effectiveUrl =
          effectiveUrlValue == nullptr ? req->url : effectiveUrlValue;
      req->curl.reset();

      if (isCancelled(req->transfer)) {
        completeRequest(std::move(req), "Request cancelled", false);
        continue;
      }
      if (result != CURLE_OK) {
        const auto error = curl_easy_strerror(result);
        LOG(ERROR) << "[gpui-http] " << req->method << " " << req->url
                   << " failed: " << error;
        completeRequest(
            std::move(req), error, result == CURLE_OPERATION_TIMEDOUT);
        continue;
      }

      const auto statusCode = static_cast<uint16_t>(responseCode);
      if (req->transfer.callbacks.onResponse) {
        req->transfer.callbacks.onResponse(
            statusCode, req->transfer.responseHeaders, effectiveUrl);
      }
      if (req->transfer.callbacks.onBody &&
          !req->transfer.callbacks.sendIncrementalUpdates) {
        req->transfer.callbacks.onBody(
            folly::IOBuf::copyBuffer(req->transfer.body));
      }
      completeRequest(std::move(req), "", false);
    }
    return completedAny;
  }

  int computePollTimeoutMs(
      const std::deque<std::shared_ptr<CurlHttpRequest>>& pending) const {
    int pollTimeoutMs = kMaxMultiPollTimeoutMs;
    if (pending.empty()) {
      return pollTimeoutMs;
    }
    const auto now = HttpClock::now();
    for (const auto& req : pending) {
      if (req->timeout == 0) {
        continue;
      }
      const auto elapsedMs =
          std::chrono::duration_cast<std::chrono::milliseconds>(
              now - req->submittedAt)
              .count();
      const int64_t remaining = static_cast<int64_t>(req->timeout) - elapsedMs;
      if (remaining <= 0) {
        return 1;
      }
      if (remaining < pollTimeoutMs) {
        pollTimeoutMs = static_cast<int>(remaining);
      }
    }
    return pollTimeoutMs;
  }

  CURLM* multi_{nullptr};
  std::mutex queueMutex_;
  std::condition_variable cv_;
  std::deque<std::shared_ptr<CurlHttpRequest>> incoming_;
  bool hasCancellations_{false};
};

// Intentional immortal singleton: the multi loop thread is detached and must
// outlive static destructors on exit so in-flight callbacks and `cancel()`
// never touch destroyed state during shutdown.
CurlMultiPool& multiPool() {
  static auto* pool = new CurlMultiPool();
  return *pool;
}

class CurlRequestToken final : public http::IRequestToken {
 public:
  explicit CurlRequestToken(std::shared_ptr<CurlCancellation> cancellation)
      : cancellation_(std::move(cancellation)) {}

  void cancel() noexcept override {
    multiPool().notifyCancel(cancellation_);
  }

 private:
  std::shared_ptr<CurlCancellation> cancellation_;
};

class CurlHttpClient final : public IHttpClient {
 public:
  std::unique_ptr<http::IRequestToken> sendRequest(
      http::NetworkCallbacks&& callbacks,
      const std::string& method,
      const std::string& url,
      const http::Headers& headers = {},
      const http::Body& body = {},
      uint32_t timeout = 0,
      std::optional<std::string> /*loggingId*/ = std::nullopt) override {
    auto cancellation = std::make_shared<CurlCancellation>();
    auto req = std::make_shared<CurlHttpRequest>();
    req->transfer.cancellation = cancellation;
    req->transfer.callbacks = std::move(callbacks);
    req->method = method;
    req->url = url;
    req->authority = parseUrlAuthority(url);
    req->requestHeaders = headers;
    req->requestBody = body;
    req->timeout = timeout;
    req->submittedAt = HttpClock::now();
    req->activity = std::make_unique<RequestActivity>(url);

    // Read blobs eagerly before returning: JavaScript can release them right
    // after `sendRequest`, and reading here keeps the detached multi thread
    // independent of BlobModule's static state on exit.
    if (url.starts_with("blob:")) {
      req->eagerBlob = readBlobUrlEagerly(url);
    }
    if (req->requestBody.blob) {
      if (auto bytes = readBlob(
              req->requestBody.blob->blobId,
              req->requestBody.blob->offset,
              req->requestBody.blob->size)) {
        req->requestBody.string = std::move(*bytes);
        req->requestBody.blob.reset();
      }
    }

    multiPool().submit(std::move(req));
    return std::make_unique<CurlRequestToken>(std::move(cancellation));
  }
};

} // namespace

extern "C" uint64_t rn_gpui_http_requests_in_flight() noexcept {
  return inFlightTracker().count.load(std::memory_order_relaxed);
}

extern "C" uint64_t rn_gpui_http_requests_not_ignored(
    const char* newline_separated_patterns) noexcept {
  auto& tracker = inFlightTracker();
  std::lock_guard<std::mutex> lock(tracker.mutex);
  uint64_t count = 0;
  for (const auto& [url, active] : tracker.urls) {
    bool ignored = false;
    if (newline_separated_patterns != nullptr) {
      const std::string patterns(newline_separated_patterns);
      size_t start = 0;
      while (start <= patterns.size()) {
        const auto end = patterns.find('\n', start);
        const auto pattern = patterns.substr(start, end - start);
        if (!pattern.empty() && url.find(pattern) != std::string::npos) {
          ignored = true;
          break;
        }
        if (end == std::string::npos)
          break;
        start = end + 1;
      }
    }
    if (!ignored)
      count += active;
  }
  return count;
}

HttpClientFactory gpui_http_client_factory() {
  return []() -> std::unique_ptr<IHttpClient> {
    return std::make_unique<CurlHttpClient>();
  };
}

bool gpui_http_client_clear_cookies() {
  ensureCurlInitialized();
  CURL* handle = curl_easy_init();
  if (handle == nullptr) {
    return false;
  }
  curl_easy_setopt(handle, CURLOPT_SHARE, sharedCookies().handle);
  curl_easy_setopt(handle, CURLOPT_COOKIEFILE, "");
  const auto result = curl_easy_setopt(handle, CURLOPT_COOKIELIST, "ALL");
  curl_easy_cleanup(handle);
  return result == CURLE_OK;
}

} // namespace rngpui
