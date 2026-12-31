#include "GpuiHttpBridge.h"
#include "GpuiHttpClient.h"
#include "GpuiNetworkRequest.h"
#include "rn-gpui-sys/src/lib.rs.h"

#include <react/io/BlobModule.h>

#include <boost/asio/ip/tcp.hpp>
#include <boost/asio/read.hpp>
#include <boost/asio/read_until.hpp>
#include <boost/asio/streambuf.hpp>
#include <boost/asio/write.hpp>
#include <atomic>
#include <chrono>
#include <condition_variable>
#include <cstdint>
#include <cstdio>
#include <cstdlib>
#include <mutex>
#include <optional>
#include <string>
#include <thread>
#include <unordered_map>
#include <vector>

#if !defined(_WIN32)
#include <dirent.h>
#include <sys/resource.h>
#endif

extern "C" uint64_t rn_gpui_http_requests_in_flight() noexcept;

// Minimal stubs for symbols GpuiHttpClient / GpuiHttpBridge call outside the
// HTTP layer itself.
namespace rust::cxxbridge1 {
Str::Str(const char* s, std::size_t len)
    : repr{reinterpret_cast<std::uintptr_t>(s), len} {}
const char* Str::data() const noexcept {
  return reinterpret_cast<const char*>(repr[0]);
}
std::size_t Str::size() const noexcept {
  return repr[1];
}
void sliceInit(void* self, const void* ptr, std::size_t len) noexcept {
  auto* words = static_cast<std::uintptr_t*>(self);
  words[0] = reinterpret_cast<std::uintptr_t>(ptr);
  words[1] = len;
}
} // namespace rust::cxxbridge1

namespace facebook::react {
namespace {
std::mutex g_blobsMutex;
std::unordered_map<std::string, std::string> g_blobs;
} // namespace

void testStoreBlob(std::string blobId, std::string bytes) {
  std::lock_guard<std::mutex> lock(g_blobsMutex);
  g_blobs[std::move(blobId)] = std::move(bytes);
}

void testEraseBlob(const std::string& blobId) {
  std::lock_guard<std::mutex> lock(g_blobsMutex);
  g_blobs.erase(blobId);
}

std::optional<std::string>
readBlob(const std::string& blobId, uint64_t offset, uint64_t size) {
  std::lock_guard<std::mutex> lock(g_blobsMutex);
  const auto it = g_blobs.find(blobId);
  if (it == g_blobs.end() || offset > it->second.size()) {
    return std::nullopt;
  }
  const size_t available = it->second.size() - static_cast<size_t>(offset);
  const size_t length =
      size < available ? static_cast<size_t>(size) : available;
  return it->second.substr(static_cast<size_t>(offset), length);
}
} // namespace facebook::react

namespace rngpui {
void applyNetworkConfig(CURL*, const std::string&) {}
bool fallBackResolver(CURL*, size_t&) {
  return false;
}

namespace {
std::mutex g_bridgeCompleteMutex;
std::atomic<int> g_bridgeCompletions{0};
} // namespace

void rn_gpui_http_complete(
    std::uint64_t,
    std::int32_t,
    ::rust::Str,
    ::rust::Slice<const std::uint8_t>,
    ::rust::Str) noexcept {
  std::lock_guard<std::mutex> lock(g_bridgeCompleteMutex);
  g_bridgeCompletions.fetch_add(1);
}
} // namespace rngpui

namespace {

using boost::asio::ip::tcp;
using Clock = std::chrono::steady_clock;

int failures = 0;

void check(bool condition, const std::string& what) {
  if (!condition) {
    ++failures;
    std::fprintf(stderr, "FAIL: %s\n", what.c_str());
  }
}

std::string encodeBase64(const std::string& input) {
  static constexpr char kAlphabet[] =
      "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
  std::string out;
  out.reserve(((input.size() + 2) / 3) * 4);
  for (size_t i = 0; i < input.size(); i += 3) {
    const uint32_t b0 = static_cast<unsigned char>(input[i]);
    const uint32_t b1 =
        (i + 1 < input.size()) ? static_cast<unsigned char>(input[i + 1]) : 0;
    const uint32_t b2 =
        (i + 2 < input.size()) ? static_cast<unsigned char>(input[i + 2]) : 0;
    const uint32_t triple = (b0 << 16) | (b1 << 8) | b2;
    out.push_back(kAlphabet[(triple >> 18) & 0x3F]);
    out.push_back(kAlphabet[(triple >> 12) & 0x3F]);
    out.push_back(
        (i + 1 < input.size()) ? kAlphabet[(triple >> 6) & 0x3F] : '=');
    out.push_back((i + 2 < input.size()) ? kAlphabet[triple & 0x3F] : '=');
  }
  return out;
}

// 1. timeout=200ms against a hung loopback HTTP server must time out in <1s
//    (regression: CURLOPT_TIMEOUT interpreted 200 as 200 seconds!).
void checkTimeoutIsMilliseconds() {
  boost::asio::io_context io;
  tcp::acceptor acceptor(
      io, tcp::endpoint(boost::asio::ip::make_address("127.0.0.1"), 0));
  const uint16_t port = acceptor.local_endpoint().port();

  std::mutex peerMutex;
  std::condition_variable peerCv;
  bool releasePeer = false;

  std::thread serverThread([&] {
    try {
      tcp::socket sock(io);
      acceptor.accept(sock);
      std::unique_lock<std::mutex> lock(peerMutex);
      peerCv.wait_for(
          lock, std::chrono::seconds(10), [&] { return releasePeer; });
    } catch (...) {
    }
  });

  std::mutex mutex;
  std::condition_variable cv;
  bool done = false;
  bool timedOut = false;
  std::string errorText;

  auto client = rngpui::gpui_http_client_factory()();
  facebook::react::http::NetworkCallbacks callbacks;
  callbacks.onResponseComplete = [&](std::string err, bool isTimeout) {
    std::lock_guard<std::mutex> lock(mutex);
    errorText = std::move(err);
    timedOut = isTimeout;
    done = true;
    cv.notify_all();
  };

  const auto start = Clock::now();
  auto token = client->sendRequest(
      std::move(callbacks),
      "GET",
      "http://127.0.0.1:" + std::to_string(port) + "/hang",
      {},
      {},
      200);

  bool finishedInTime = false;
  {
    std::unique_lock<std::mutex> lock(mutex);
    finishedInTime = cv.wait_for(
        lock, std::chrono::milliseconds(1000), [&] { return done; });
  }
  const auto elapsedMs = std::chrono::duration_cast<std::chrono::milliseconds>(
                             Clock::now() - start)
                             .count();

  check(
      finishedInTime,
      "http-timeout: timeout=200ms aborts in <1s (elapsed=" +
          std::to_string(elapsedMs) + "ms)");
  if (finishedInTime) {
    check(
        timedOut,
        "http-timeout: onResponseComplete reports timeoutError=true (err=" +
            errorText + ")");
  } else {
    token->cancel();
  }

  {
    std::lock_guard<std::mutex> lock(peerMutex);
    releasePeer = true;
  }
  peerCv.notify_all();
  serverThread.join();
}

// 2. Base64 POST body must stay alive across curl_easy_perform() and arrive
//    byte-for-byte intact (regression: decoded temporary UAF).
void checkBase64PostBodyArrivesIntact() {
  boost::asio::io_context io;
  tcp::acceptor acceptor(
      io, tcp::endpoint(boost::asio::ip::make_address("127.0.0.1"), 0));
  const uint16_t port = acceptor.local_endpoint().port();

  // Large enough (>SSO) to live on the heap and trigger UAF if freed early.
  std::string expectedBody;
  expectedBody.reserve(4096);
  for (int i = 0; i < 4096; ++i) {
    expectedBody.push_back(static_cast<char>((i * 37 + 11) & 0xFF));
  }

  std::string receivedBody;
  std::thread serverThread([&] {
    try {
      tcp::socket sock(io);
      acceptor.accept(sock);
      boost::asio::streambuf buf;
      boost::asio::read_until(sock, buf, "\r\n\r\n");
      std::string data(
          boost::asio::buffers_begin(buf.data()),
          boost::asio::buffers_end(buf.data()));
      const auto headerEnd = data.find("\r\n\r\n");
      std::string headers = data.substr(0, headerEnd);
      receivedBody = data.substr(headerEnd + 4);

      size_t contentLength = 0;
      const std::string key = "Content-Length:";
      auto pos = headers.find(key);
      if (pos == std::string::npos) {
        pos = headers.find("content-length:");
      }
      if (pos != std::string::npos) {
        contentLength = std::stoull(headers.substr(pos + key.size()));
      }
      while (receivedBody.size() < contentLength) {
        char chunk[1024];
        const size_t n = sock.read_some(boost::asio::buffer(chunk));
        if (n == 0) {
          break;
        }
        receivedBody.append(chunk, n);
      }
      const std::string reply =
          "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok";
      boost::asio::write(sock, boost::asio::buffer(reply));
    } catch (...) {
    }
  });

  std::mutex mutex;
  std::condition_variable cv;
  bool done = false;
  uint16_t status = 0;
  std::string errorText;

  auto client = rngpui::gpui_http_client_factory()();
  facebook::react::http::NetworkCallbacks callbacks;
  callbacks.onResponse = [&](uint16_t code,
                             facebook::react::http::Headers,
                             std::string) { status = code; };
  callbacks.onResponseComplete = [&](std::string err, bool) {
    std::lock_guard<std::mutex> lock(mutex);
    errorText = std::move(err);
    done = true;
    cv.notify_all();
  };

  facebook::react::http::Body body;
  body.base64 = encodeBase64(expectedBody);

  auto token = client->sendRequest(
      std::move(callbacks),
      "POST",
      "http://127.0.0.1:" + std::to_string(port) + "/upload",
      {{"Content-Type", "application/octet-stream"}},
      std::move(body),
      5000);

  {
    std::unique_lock<std::mutex> lock(mutex);
    const bool ok =
        cv.wait_for(lock, std::chrono::seconds(5), [&] { return done; });
    check(ok, "http-base64: request completed");
  }
  serverThread.join();

  check(
      status == 200 && errorText.empty(),
      "http-base64: status=200 and no error (status=" + std::to_string(status) +
          ", err=" + errorText + ")");
  check(
      receivedBody == expectedBody,
      "http-base64: received body matches expected 4096 bytes (got " +
          std::to_string(receivedBody.size()) + " bytes)");
}

void checkBase64DecodeLutParity() {
  const auto expectDecoded = [](std::string_view input,
                                const std::optional<std::string>& expected,
                                const std::string& label) {
    const auto actual = rngpui::decodeBase64(input);
    check(actual == expected, "http-base64-decode: " + label);
  };

  expectDecoded("", std::string(""), "empty");
  expectDecoded("Zg==", std::string("f"), "1 byte with ==");
  expectDecoded("Zm8=", std::string("fo"), "2 bytes with =");
  expectDecoded("Zm9v", std::string("foo"), "3 bytes unpadded");
  expectDecoded("Zm9vYg==", std::string("foob"), "4 bytes with ==");
  expectDecoded("Zm9vYmE=", std::string("fooba"), "5 bytes with =");
  expectDecoded("Zm9vYmFy", std::string("foobar"), "6 bytes unpadded");
  expectDecoded(
      " Z\tm\r9\nv\nY\tg\t=\r=", std::string("foob"), "whitespace skipped");
  expectDecoded("Z", std::string(""), "truncated 1 char");
  expectDecoded("Zm", std::string("f"), "truncated 2 chars without padding");
  expectDecoded("Zm9", std::string("fo"), "truncated 3 chars without padding");
  expectDecoded("Zm9v!", std::nullopt, "invalid ASCII char rejected");
  expectDecoded("Zm-v", std::nullopt, "URL-safe '-' rejected");
  expectDecoded("Zm_v", std::nullopt, "URL-safe '_' rejected");
  expectDecoded(std::string("\x80\xff", 2), std::nullopt, "non-ASCII rejected");

  std::string allBytes;
  allBytes.reserve(256);
  for (int i = 0; i < 256; ++i) {
    allBytes.push_back(static_cast<char>(i));
  }
  expectDecoded(
      encodeBase64(allBytes), allBytes, "all 256 byte values round-trip");
}

// 3. Blob POST body must be read eagerly inside sendRequest() so erasing the
//    blob immediately after sendRequest() returns still delivers the full body.
void checkBlobPostBodyEagerReadArrivesIntact() {
  boost::asio::io_context io;
  tcp::acceptor acceptor(
      io, tcp::endpoint(boost::asio::ip::make_address("127.0.0.1"), 0));
  const uint16_t port = acceptor.local_endpoint().port();

  std::string expectedBody;
  expectedBody.reserve(4096);
  for (int i = 0; i < 4096; ++i) {
    expectedBody.push_back(static_cast<char>((i * 53 + 7) & 0xFF));
  }

  std::string receivedBody;
  std::thread serverThread([&] {
    try {
      tcp::socket sock(io);
      acceptor.accept(sock);
      boost::asio::streambuf buf;
      boost::asio::read_until(sock, buf, "\r\n\r\n");
      std::string data(
          boost::asio::buffers_begin(buf.data()),
          boost::asio::buffers_end(buf.data()));
      const auto headerEnd = data.find("\r\n\r\n");
      std::string headers = data.substr(0, headerEnd);
      receivedBody = data.substr(headerEnd + 4);

      size_t contentLength = 0;
      const std::string key = "Content-Length:";
      auto pos = headers.find(key);
      if (pos == std::string::npos) {
        pos = headers.find("content-length:");
      }
      if (pos != std::string::npos) {
        contentLength = std::stoull(headers.substr(pos + key.size()));
      }
      while (receivedBody.size() < contentLength) {
        char chunk[1024];
        const size_t n = sock.read_some(boost::asio::buffer(chunk));
        if (n == 0) {
          break;
        }
        receivedBody.append(chunk, n);
      }
      const std::string reply =
          "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok";
      boost::asio::write(sock, boost::asio::buffer(reply));
    } catch (...) {
    }
  });

  std::mutex mutex;
  std::condition_variable cv;
  bool done = false;
  uint16_t status = 0;
  std::string errorText;

  const std::string blobId = "eager-blob-1";
  facebook::react::testStoreBlob(blobId, expectedBody);

  auto client = rngpui::gpui_http_client_factory()();
  facebook::react::http::NetworkCallbacks callbacks;
  callbacks.onResponse = [&](uint16_t code,
                             facebook::react::http::Headers,
                             std::string) { status = code; };
  callbacks.onResponseComplete = [&](std::string err, bool) {
    std::lock_guard<std::mutex> lock(mutex);
    errorText = std::move(err);
    done = true;
    cv.notify_all();
  };

  facebook::react::http::Body body;
  body.blob = facebook::react::http::BlobReference{
      blobId, 0, static_cast<uint64_t>(expectedBody.size())};

  auto token = client->sendRequest(
      std::move(callbacks),
      "POST",
      "http://127.0.0.1:" + std::to_string(port) + "/upload-blob",
      {{"Content-Type", "application/octet-stream"}},
      std::move(body),
      5000);

  // Release the blob immediately after sendRequest() returns, mimicking JS
  // releasing the Blob while the worker thread transfers the body.
  facebook::react::testEraseBlob(blobId);

  {
    std::unique_lock<std::mutex> lock(mutex);
    const bool ok =
        cv.wait_for(lock, std::chrono::seconds(5), [&] { return done; });
    check(ok, "http-blob: request completed");
  }
  serverThread.join();

  check(
      status == 200 && errorText.empty(),
      "http-blob: status=200 and no error (status=" + std::to_string(status) +
          ", err=" + errorText + ")");
  check(
      receivedBody == expectedBody,
      "http-blob: received body matches expected 4096 bytes (got " +
          std::to_string(receivedBody.size()) + " bytes)");
}

// 4. Canceling an in-flight GpuiHttpBridge request against a hung server must
//    abort libcurl promptly instead of leaking threads forever.
void checkHttpBridgeCancelAbortsCurl() {
  boost::asio::io_context io;
  tcp::acceptor acceptor(
      io, tcp::endpoint(boost::asio::ip::make_address("127.0.0.1"), 0));
  const uint16_t port = acceptor.local_endpoint().port();

  std::mutex peerMutex;
  std::condition_variable peerCv;
  bool accepted = false;
  bool releasePeer = false;

  std::thread serverThread([&] {
    try {
      tcp::socket sock(io);
      acceptor.accept(sock);
      {
        std::lock_guard<std::mutex> lock(peerMutex);
        accepted = true;
      }
      peerCv.notify_all();
      std::unique_lock<std::mutex> lock(peerMutex);
      peerCv.wait_for(
          lock, std::chrono::seconds(10), [&] { return releasePeer; });
    } catch (...) {
    }
  });

  const std::string url =
      "http://127.0.0.1:" + std::to_string(port) + "/bridge-hang";
  const uint64_t requestId = 42;
  const int completionsBefore = rngpui::g_bridgeCompletions.load();
  rngpui::rn_gpui_http_request(
      requestId,
      ::rust::Str("GET", 3),
      ::rust::Str(url.data(), url.size()),
      ::rust::Str("", 0),
      ::rust::Str("", 0));

  {
    std::unique_lock<std::mutex> lock(peerMutex);
    const bool ok = peerCv.wait_for(
        lock, std::chrono::seconds(5), [&] { return accepted; });
    check(ok, "http-bridge-cancel: server accepted request");
  }

  const auto start = Clock::now();
  rngpui::rn_gpui_http_request_cancel(requestId);

  bool aborted = false;
  // libcurl's curl_easy_perform invokes XFERINFOFUNCTION at least once per
  // second while waiting for response headers.
  while (Clock::now() - start < std::chrono::milliseconds(2500)) {
    if (rn_gpui_http_requests_in_flight() == 0) {
      aborted = true;
      break;
    }
    std::this_thread::sleep_for(std::chrono::milliseconds(20));
  }
  const auto elapsedMs = std::chrono::duration_cast<std::chrono::milliseconds>(
                             Clock::now() - start)
                             .count();
  check(
      aborted,
      "http-bridge-cancel: libcurl aborted promptly after cancel (elapsed=" +
          std::to_string(elapsedMs) + "ms, in_flight=" +
          std::to_string(rn_gpui_http_requests_in_flight()) + ")");
  check(
      rngpui::g_bridgeCompletions.load() == completionsBefore,
      "http-bridge-cancel: cancelled request did not invoke completion");

  {
    std::lock_guard<std::mutex> lock(peerMutex);
    releasePeer = true;
  }
  peerCv.notify_all();
  serverThread.join();
}

#if !defined(_WIN32)
size_t countOpenFds() {
#if defined(__APPLE__)
  const char* dirPath = "/dev/fd";
#else
  const char* dirPath = "/proc/self/fd";
#endif
  DIR* dir = opendir(dirPath);
  if (dir == nullptr) {
    return 0;
  }
  size_t count = 0;
  while (struct dirent* entry = readdir(dir)) {
    if (entry->d_name[0] != '.') {
      ++count;
    }
  }
  closedir(dir);
  return count > 0 ? count - 1 : 0;
}
#endif

// 5. Burst 100 concurrent HTTP requests under RLIMIT_NOFILE=256 (Unix):
//    100/100 must succeed, connections must be pooled/reused, and peak FDs
//    must stay tightly bounded.
void checkBurst100ConcurrentRequestsUnderLowFdLimit() {
#if !defined(_WIN32)
  struct rlimit prevLimit {};
  bool loweredLimit = false;
  if (getrlimit(RLIMIT_NOFILE, &prevLimit) == 0) {
    const rlim_t target = prevLimit.rlim_max < 256 ? prevLimit.rlim_max : 256;
    if (target < prevLimit.rlim_cur) {
      struct rlimit lowLimit {
        target, prevLimit.rlim_max
      };
      if (setrlimit(RLIMIT_NOFILE, &lowLimit) == 0) {
        loweredLimit = true;
      }
    }
  }
#endif

  constexpr int kBurstCount = 100;
  boost::asio::io_context io;
  tcp::acceptor acceptor(
      io, tcp::endpoint(boost::asio::ip::make_address("127.0.0.1"), 0));
  const uint16_t port = acceptor.local_endpoint().port();

  std::atomic<bool> stopping{false};
  std::atomic<int> acceptedConnections{0};
  std::atomic<int> servedRequests{0};
  std::mutex socketsMutex;
  std::vector<std::shared_ptr<tcp::socket>> acceptedSockets;
  std::vector<std::thread> workers;

  std::thread acceptThread([&] {
    while (!stopping.load()) {
      boost::system::error_code ec;
      auto sock = std::make_shared<tcp::socket>(io);
      acceptor.accept(*sock, ec);
      if (ec || stopping.load()) {
        break;
      }
      acceptedConnections.fetch_add(1);
      {
        std::lock_guard<std::mutex> lock(socketsMutex);
        acceptedSockets.push_back(sock);
      }
      workers.emplace_back([sock, &servedRequests] {
        try {
          boost::asio::streambuf buf;
          for (;;) {
            boost::system::error_code readEc;
            boost::asio::read_until(*sock, buf, "\r\n\r\n", readEc);
            if (readEc) {
              break;
            }
            const auto headerEnd = std::string(
                                       boost::asio::buffers_begin(buf.data()),
                                       boost::asio::buffers_end(buf.data()))
                                       .find("\r\n\r\n");
            buf.consume(headerEnd + 4);
            servedRequests.fetch_add(1);
            std::this_thread::sleep_for(std::chrono::milliseconds(5));
            const std::string reply =
                "HTTP/1.1 200 OK\r\nContent-Length: 4\r\nConnection: keep-alive\r\n\r\npong";
            boost::asio::write(*sock, boost::asio::buffer(reply), readEc);
            if (readEc) {
              break;
            }
          }
        } catch (...) {
        }
      });
    }
  });

#if !defined(_WIN32)
  const size_t baselineFds = countOpenFds();
  std::atomic<size_t> peakFds{baselineFds};
  std::atomic<bool> stopSampler{false};
  std::thread sampler([&] {
    while (!stopSampler.load()) {
      const size_t open = countOpenFds();
      size_t prev = peakFds.load();
      while (open > prev && !peakFds.compare_exchange_weak(prev, open)) {
      }
      std::this_thread::sleep_for(std::chrono::milliseconds(1));
    }
  });
#endif

  std::mutex mutex;
  std::condition_variable cv;
  int completed = 0;
  int succeeded = 0;

  auto client = rngpui::gpui_http_client_factory()();
  std::vector<std::unique_ptr<facebook::react::http::IRequestToken>> tokens;
  tokens.reserve(kBurstCount);

  for (int i = 0; i < kBurstCount; ++i) {
    auto status = std::make_shared<uint16_t>(0);
    auto bodyText = std::make_shared<std::string>();
    facebook::react::http::NetworkCallbacks callbacks;
    callbacks.onResponse =
        [status](uint16_t code, facebook::react::http::Headers, std::string) {
          *status = code;
        };
    callbacks.onBody = [bodyText](std::unique_ptr<folly::IOBuf> buf) {
      if (buf) {
        *bodyText = buf->moveToFbString().toStdString();
      }
    };
    callbacks.onResponseComplete = [&, status, bodyText](
                                       std::string err, bool) {
      std::lock_guard<std::mutex> lock(mutex);
      ++completed;
      if (err.empty() && *status == 200 && *bodyText == "pong") {
        ++succeeded;
      }
      if (completed == kBurstCount) {
        cv.notify_all();
      }
    };
    tokens.push_back(client->sendRequest(
        std::move(callbacks),
        "GET",
        "http://127.0.0.1:" + std::to_string(port) + "/img/" +
            std::to_string(i),
        {},
        {},
        10000));
  }

  {
    std::unique_lock<std::mutex> lock(mutex);
    const bool allDone = cv.wait_for(lock, std::chrono::seconds(15), [&] {
      return completed == kBurstCount;
    });
    check(
        allDone,
        "http-burst: all 100 concurrent requests completed (completed=" +
            std::to_string(completed) + ")");
  }

#if !defined(_WIN32)
  stopSampler.store(true);
  sampler.join();
#endif

  stopping.store(true);
  {
    boost::system::error_code ec;
    tcp::socket wake(io);
    wake.connect(
        tcp::endpoint(boost::asio::ip::make_address("127.0.0.1"), port), ec);
  }
  acceptThread.join();
  {
    std::lock_guard<std::mutex> lock(socketsMutex);
    for (auto& sock : acceptedSockets) {
      boost::system::error_code ec;
      sock->shutdown(tcp::socket::shutdown_both, ec);
      sock->close(ec);
    }
  }
  for (auto& w : workers) {
    w.join();
  }

#if !defined(_WIN32)
  if (loweredLimit) {
    setrlimit(RLIMIT_NOFILE, &prevLimit);
  }
  const size_t peakDelta =
      peakFds.load() > baselineFds ? peakFds.load() - baselineFds : 0;
  std::printf(
      "http-burst: %d/%d ok, connections=%d, baseline_fds=%zu, peak_fds=%zu, delta=%zu\n",
      succeeded,
      kBurstCount,
      acceptedConnections.load(),
      baselineFds,
      peakFds.load(),
      peakDelta);
  check(
      peakDelta <= 96,
      "http-burst: peak FD delta stays bounded <= 96 (delta=" +
          std::to_string(peakDelta) + ")");
#endif

  check(
      succeeded == kBurstCount,
      "http-burst: 100/100 requests succeeded (got " +
          std::to_string(succeeded) + ")");
  check(
      acceptedConnections.load() <= 24,
      "http-burst: connections reused via CURLM pool (accepted=" +
          std::to_string(acceptedConnections.load()) + ")");
}

// 6. Incremental streaming callbacks must deliver chunks incrementally as they
//    arrive (server waits for chunk 1 callback before sending chunk 2).
void checkIncrementalStreamingDeliversChunks() {
  boost::asio::io_context io;
  tcp::acceptor acceptor(
      io, tcp::endpoint(boost::asio::ip::make_address("127.0.0.1"), 0));
  const uint16_t port = acceptor.local_endpoint().port();

  std::mutex chunkMutex;
  std::condition_variable chunkCv;
  bool firstChunkReceived = false;

  std::thread serverThread([&] {
    try {
      tcp::socket sock(io);
      acceptor.accept(sock);
      boost::asio::streambuf buf;
      boost::asio::read_until(sock, buf, "\r\n\r\n");
      const std::string hdr =
          "HTTP/1.1 200 OK\r\nContent-Length: 10\r\nConnection: close\r\n\r\n";
      boost::asio::write(sock, boost::asio::buffer(hdr));
      boost::asio::write(sock, boost::asio::buffer("hello", 5));
      {
        std::unique_lock<std::mutex> lock(chunkMutex);
        chunkCv.wait_for(
            lock, std::chrono::seconds(5), [&] { return firstChunkReceived; });
      }
      boost::asio::write(sock, boost::asio::buffer("world", 5));
    } catch (...) {
    }
  });

  std::mutex mutex;
  std::condition_variable cv;
  bool done = false;
  std::string streamed;
  int chunks = 0;
  std::string errorText;

  auto client = rngpui::gpui_http_client_factory()();
  facebook::react::http::NetworkCallbacks callbacks;
  callbacks.sendIncrementalUpdates = true;
  callbacks.onBodyIncremental =
      [&](int64_t, int64_t, std::unique_ptr<folly::IOBuf> chunk) -> int64_t {
    const std::string piece = chunk->moveToFbString().toStdString();
    streamed += piece;
    ++chunks;
    if (streamed.size() >= 5) {
      std::lock_guard<std::mutex> lock(chunkMutex);
      firstChunkReceived = true;
      chunkCv.notify_all();
    }
    return static_cast<int64_t>(piece.size());
  };
  callbacks.onResponseComplete = [&](std::string err, bool) {
    std::lock_guard<std::mutex> lock(mutex);
    errorText = std::move(err);
    done = true;
    cv.notify_all();
  };

  auto token = client->sendRequest(
      std::move(callbacks),
      "GET",
      "http://127.0.0.1:" + std::to_string(port) + "/stream",
      {},
      {},
      5000);

  {
    std::unique_lock<std::mutex> lock(mutex);
    const bool ok =
        cv.wait_for(lock, std::chrono::seconds(5), [&] { return done; });
    check(ok, "http-stream: incremental request completed");
  }
  serverThread.join();

  check(
      errorText.empty() && streamed == "helloworld" && chunks >= 2,
      "http-stream: delivered incrementally in >=2 chunks (streamed=" +
          streamed + ", chunks=" + std::to_string(chunks) +
          ", err=" + errorText + ")");
}

// 7. 24 stalled requests to Host A must NOT starve Host B or local `blob:`
//    requests, and queued Host A requests must honor cancel and timeout.
void checkCrossHostFairnessAndBlobUnblockedUnderSaturation() {
  boost::asio::io_context ioA;
  tcp::acceptor acceptorA(
      ioA, tcp::endpoint(boost::asio::ip::make_address("127.0.0.1"), 0));
  const uint16_t portA = acceptorA.local_endpoint().port();

  boost::asio::io_context ioB;
  tcp::acceptor acceptorB(
      ioB, tcp::endpoint(boost::asio::ip::make_address("127.0.0.1"), 0));
  const uint16_t portB = acceptorB.local_endpoint().port();

  std::atomic<bool> stopA{false};
  std::mutex socketsAMutex;
  std::vector<std::shared_ptr<tcp::socket>> socketsA;
  std::thread serverA([&] {
    while (!stopA.load()) {
      boost::system::error_code ec;
      auto sock = std::make_shared<tcp::socket>(ioA);
      acceptorA.accept(*sock, ec);
      if (ec || stopA.load()) {
        break;
      }
      // Accept TCP and stall without replying.
      std::lock_guard<std::mutex> lock(socketsAMutex);
      socketsA.push_back(std::move(sock));
    }
  });

  std::thread serverB([&] {
    try {
      tcp::socket sock(ioB);
      acceptorB.accept(sock);
      boost::asio::streambuf buf;
      boost::asio::read_until(sock, buf, "\r\n\r\n");
      const std::string reply =
          "HTTP/1.1 200 OK\r\nContent-Length: 4\r\nConnection: close\r\n\r\nfast";
      boost::asio::write(sock, boost::asio::buffer(reply));
    } catch (...) {
    }
  });

  auto client = rngpui::gpui_http_client_factory()();

  // Saturate Host A with 24 hung requests (6 active + 18 queued on Host A).
  std::vector<std::unique_ptr<facebook::react::http::IRequestToken>> hungTokens;
  hungTokens.reserve(24);
  for (int i = 0; i < 24; ++i) {
    hungTokens.push_back(client->sendRequest(
        {},
        "GET",
        "http://127.0.0.1:" + std::to_string(portA) + "/hang/" +
            std::to_string(i),
        {},
        {},
        0));
  }

  // (a) Host B must complete promptly without waiting on Host A.
  {
    std::mutex mutex;
    std::condition_variable cv;
    bool done = false;
    uint16_t status = 0;
    std::string bodyText;
    std::string errText;

    facebook::react::http::NetworkCallbacks callbacks;
    callbacks.onResponse = [&](uint16_t code,
                               facebook::react::http::Headers,
                               std::string) { status = code; };
    callbacks.onBody = [&](std::unique_ptr<folly::IOBuf> buf) {
      if (buf) {
        bodyText = buf->moveToFbString().toStdString();
      }
    };
    callbacks.onResponseComplete = [&](std::string err, bool) {
      std::lock_guard<std::mutex> lock(mutex);
      errText = std::move(err);
      done = true;
      cv.notify_all();
    };

    const auto start = Clock::now();
    auto tokenB = client->sendRequest(
        std::move(callbacks),
        "GET",
        "http://127.0.0.1:" + std::to_string(portB) + "/fast",
        {},
        {},
        5000);
    std::unique_lock<std::mutex> lock(mutex);
    const bool ok =
        cv.wait_for(lock, std::chrono::seconds(2), [&] { return done; });
    const auto elapsedMs =
        std::chrono::duration_cast<std::chrono::milliseconds>(
            Clock::now() - start)
            .count();
    check(
        ok && status == 200 && bodyText == "fast" && errText.empty(),
        "http-fairness: Host B unblocked by 24 hung Host A requests (ok=" +
            std::to_string(ok) + ", elapsed=" + std::to_string(elapsedMs) +
            "ms, err=" + errText + ")");
  }

  // (b) Local `blob:` GET must complete promptly even while Host A is busy.
  {
    const std::string blobId = "fairness-blob-1";
    facebook::react::testStoreBlob(blobId, "blob-payload");

    std::mutex mutex;
    std::condition_variable cv;
    bool done = false;
    uint16_t status = 0;
    std::string bodyText;
    std::string errText;

    facebook::react::http::NetworkCallbacks callbacks;
    callbacks.onResponse = [&](uint16_t code,
                               facebook::react::http::Headers,
                               std::string) { status = code; };
    callbacks.onBody = [&](std::unique_ptr<folly::IOBuf> buf) {
      if (buf) {
        bodyText = buf->moveToFbString().toStdString();
      }
    };
    callbacks.onResponseComplete = [&](std::string err, bool) {
      std::lock_guard<std::mutex> lock(mutex);
      errText = std::move(err);
      done = true;
      cv.notify_all();
    };

    auto blobToken = client->sendRequest(
        std::move(callbacks), "GET", "blob://gpui.local/" + blobId, {}, {}, 0);
    // Erase immediately after sendRequest to verify eager blob URL read too.
    facebook::react::testEraseBlob(blobId);

    std::unique_lock<std::mutex> lock(mutex);
    const bool ok =
        cv.wait_for(lock, std::chrono::seconds(1), [&] { return done; });
    check(
        ok && status == 200 && bodyText == "blob-payload" && errText.empty(),
        "http-fairness: blob: GET unblocked while HTTP saturated (ok=" +
            std::to_string(ok) + ", body=" + bodyText + ", err=" + errText +
            ")");
  }

  // (c) Cancelling a queued request on saturated Host A completes promptly.
  {
    std::mutex mutex;
    std::condition_variable cv;
    bool done = false;
    std::string errText;

    facebook::react::http::NetworkCallbacks callbacks;
    callbacks.onResponseComplete = [&](std::string err, bool) {
      std::lock_guard<std::mutex> lock(mutex);
      errText = std::move(err);
      done = true;
      cv.notify_all();
    };
    auto queuedToken = client->sendRequest(
        std::move(callbacks),
        "GET",
        "http://127.0.0.1:" + std::to_string(portA) + "/queued-cancel",
        {},
        {},
        0);
    queuedToken->cancel();

    std::unique_lock<std::mutex> lock(mutex);
    const bool ok =
        cv.wait_for(lock, std::chrono::seconds(1), [&] { return done; });
    check(
        ok && errText == "Request cancelled",
        "http-queued-cancel: queued request aborted promptly (ok=" +
            std::to_string(ok) + ", err=" + errText + ")");
  }

  // (d) A queued request on saturated Host A with timeout=150ms expires on
  // time.
  {
    std::mutex mutex;
    std::condition_variable cv;
    bool done = false;
    bool timedOut = false;

    facebook::react::http::NetworkCallbacks callbacks;
    callbacks.onResponseComplete = [&](std::string, bool isTimeout) {
      std::lock_guard<std::mutex> lock(mutex);
      timedOut = isTimeout;
      done = true;
      cv.notify_all();
    };
    auto queuedTimeoutToken = client->sendRequest(
        std::move(callbacks),
        "GET",
        "http://127.0.0.1:" + std::to_string(portA) + "/queued-timeout",
        {},
        {},
        150);

    std::unique_lock<std::mutex> lock(mutex);
    const bool ok =
        cv.wait_for(lock, std::chrono::seconds(1), [&] { return done; });
    check(
        ok && timedOut,
        "http-queued-timeout: queued request timed out on budget (ok=" +
            std::to_string(ok) + ", timedOut=" + std::to_string(timedOut) +
            ")");
  }

  for (auto& token : hungTokens) {
    token->cancel();
  }
  const auto cleanupStart = Clock::now();
  while (rn_gpui_http_requests_in_flight() > 0 &&
         Clock::now() - cleanupStart < std::chrono::seconds(2)) {
    std::this_thread::sleep_for(std::chrono::milliseconds(10));
  }
  check(
      rn_gpui_http_requests_in_flight() == 0,
      "http-fairness: all cancelled hung requests drained (in_flight=" +
          std::to_string(rn_gpui_http_requests_in_flight()) + ")");

  stopA.store(true);
  {
    boost::system::error_code ec;
    tcp::socket wake(ioA);
    wake.connect(
        tcp::endpoint(boost::asio::ip::make_address("127.0.0.1"), portA), ec);
  }
  serverA.join();
  serverB.join();
  {
    std::lock_guard<std::mutex> lock(socketsAMutex);
    for (auto& sock : socketsA) {
      boost::system::error_code ec;
      sock->shutdown(tcp::socket::shutdown_both, ec);
      sock->close(ec);
    }
  }
}

// 8. Re-entering sendRequest() and cancel() synchronously from inside
//    onResponseComplete must never deadlock the multi loop.
void checkCallbackReentrancyDoesNotDeadlock() {
  boost::asio::io_context io;
  tcp::acceptor acceptor(
      io, tcp::endpoint(boost::asio::ip::make_address("127.0.0.1"), 0));
  const uint16_t port = acceptor.local_endpoint().port();

  std::thread serverThread([&] {
    try {
      for (int i = 0; i < 2; ++i) {
        tcp::socket sock(io);
        acceptor.accept(sock);
        boost::asio::streambuf buf;
        boost::asio::read_until(sock, buf, "\r\n\r\n");
        const std::string reply =
            "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok";
        boost::asio::write(sock, boost::asio::buffer(reply));
      }
    } catch (...) {
    }
  });

  auto client = rngpui::gpui_http_client_factory()();
  std::mutex mutex;
  std::condition_variable cv;
  bool secondDone = false;
  std::string secondErr;
  std::unique_ptr<facebook::react::http::IRequestToken> nestedToken;
  std::unique_ptr<facebook::react::http::IRequestToken> cancelledNestedToken;

  facebook::react::http::NetworkCallbacks firstCallbacks;
  firstCallbacks.onResponseComplete = [&](std::string, bool) {
    facebook::react::http::NetworkCallbacks secondCallbacks;
    secondCallbacks.onResponseComplete = [&](std::string err, bool) {
      std::lock_guard<std::mutex> lock(mutex);
      secondErr = std::move(err);
      secondDone = true;
      cv.notify_all();
    };
    nestedToken = client->sendRequest(
        std::move(secondCallbacks),
        "GET",
        "http://127.0.0.1:" + std::to_string(port) + "/second",
        {},
        {},
        5000);
    cancelledNestedToken = client->sendRequest(
        {},
        "GET",
        "http://127.0.0.1:" + std::to_string(port) + "/cancel-nested",
        {},
        {},
        5000);
    cancelledNestedToken->cancel();
  };

  auto firstToken = client->sendRequest(
      std::move(firstCallbacks),
      "GET",
      "http://127.0.0.1:" + std::to_string(port) + "/first",
      {},
      {},
      5000);

  {
    std::unique_lock<std::mutex> lock(mutex);
    const bool ok =
        cv.wait_for(lock, std::chrono::seconds(5), [&] { return secondDone; });
    check(
        ok && secondErr.empty(),
        "http-reentrancy: nested sendRequest + cancel completed without deadlock (ok=" +
            std::to_string(ok) + ", err=" + secondErr + ")");
  }
  serverThread.join();
}

} // namespace

int main() {
  checkBase64DecodeLutParity();
  checkTimeoutIsMilliseconds();
  checkBase64PostBodyArrivesIntact();
  checkBlobPostBodyEagerReadArrivesIntact();
  checkHttpBridgeCancelAbortsCurl();
  checkBurst100ConcurrentRequestsUnderLowFdLimit();
  checkIncrementalStreamingDeliversChunks();
  checkCrossHostFairnessAndBlobUnblockedUnderSaturation();
  checkCallbackReentrancyDoesNotDeadlock();

  if (failures != 0) {
    std::fprintf(
        stderr, "gpui_http_client_test: %d check(s) failed\n", failures);
    std::_Exit(1);
  }
  std::printf("gpui_http_client_test: all checks passed\n");
  return 0;
}
