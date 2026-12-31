#include <react/http/platform/cxx/WebSocketClient.h>
#include <react/http/platform/cxx/WebSocketClientTestAccess.h>

#include <boost/asio/ip/tcp.hpp>
#include <boost/asio/read.hpp>
#include <boost/asio/write.hpp>
#include <boost/beast/core.hpp>
#include <boost/beast/websocket.hpp>
#include <atomic>
#include <chrono>
#include <condition_variable>
#include <cstdint>
#include <cstdio>
#include <cstdlib>
#include <functional>
#include <memory>
#include <mutex>
#include <string>
#include <thread>
#include <utility>
#include <vector>

extern "C" uint64_t rn_gpui_websocket_messages_in_flight() noexcept;

namespace {

using boost::asio::ip::tcp;
namespace beast = boost::beast;
namespace websocket = beast::websocket;
using Clock = std::chrono::steady_clock;

int failures = 0;
bool hungDetected = false;

void check(bool condition, const std::string& what) {
  if (!condition) {
    ++failures;
    std::fprintf(stderr, "FAIL: %s\n", what.c_str());
  }
}

struct LoopbackServer {
  boost::asio::io_context io;
  tcp::acceptor acceptor{
      io,
      tcp::endpoint(boost::asio::ip::make_address("127.0.0.1"), 0)};

  uint16_t port() const {
    return acceptor.local_endpoint().port();
  }

  std::string url(const std::string& path = "/") const {
    return "ws://127.0.0.1:" + std::to_string(port()) + path;
  }
};

// Runs `fn` on a helper thread and returns its duration, or -1ms if it hangs
// past `limit`. On hang, the helper thread is detached so the test can fail
// promptly instead of deadlocking CI.
int64_t runBoundedMs(
    std::function<void()> fn,
    std::chrono::milliseconds limit) {
  struct State {
    std::mutex mutex;
    std::condition_variable cv;
    bool done{false};
    int64_t elapsedMs{-1};
  };
  auto state = std::make_shared<State>();
  std::thread([state, fn = std::move(fn)]() {
    const auto start = Clock::now();
    fn();
    const auto elapsed = std::chrono::duration_cast<std::chrono::milliseconds>(
                             Clock::now() - start)
                             .count();
    {
      std::lock_guard<std::mutex> lock(state->mutex);
      state->elapsedMs = elapsed;
      state->done = true;
    }
    state->cv.notify_all();
  }).detach();

  std::unique_lock<std::mutex> lock(state->mutex);
  if (!state->cv.wait_for(lock, limit, [&] { return state->done; })) {
    hungDetected = true;
    return -1;
  }
  return state->elapsedMs;
}

// Reproduces the live Paseo GPUI hang: peer completes TCP + WS upgrade, sends
// a frame, then blackholes everything (never answers Close, never closes TCP).
void checkBlackholePeerCloseIsNonBlocking() {
  LoopbackServer server;
  std::atomic<bool> releasePeer{false};
  std::mutex peerMutex;
  std::condition_variable peerCv;

  std::thread serverThread([&] {
    try {
      tcp::socket sock(server.io);
      server.acceptor.accept(sock);
      websocket::stream<tcp::socket> ws(std::move(sock));
      ws.accept();
      ws.write(boost::asio::buffer(std::string("ready")));
      // Hold the socket open silently until test cleanup.
      std::unique_lock<std::mutex> lock(peerMutex);
      peerCv.wait_for(
          lock, std::chrono::seconds(10), [&] { return releasePeer.load(); });
    } catch (...) {
    }
  });

  std::mutex mutex;
  std::condition_variable cv;
  bool gotReady = false;
  bool gotClosed = false;
  uint16_t closedCode = 0;

  facebook::react::WebSocketClient::Timeouts fastTimeouts;
  fastTimeouts.connect = std::chrono::milliseconds(2000);
  fastTimeouts.close = std::chrono::milliseconds(250);
  auto client =
      std::make_unique<facebook::react::WebSocketClient>(fastTimeouts);
  client->setOnMessageFrameCallback([&](const std::string& msg, bool) {
    if (msg == "ready") {
      std::lock_guard<std::mutex> lock(mutex);
      gotReady = true;
      cv.notify_all();
    }
  });
  client->setOnClosedFrameCallback([&](uint16_t code, const std::string&) {
    std::lock_guard<std::mutex> lock(mutex);
    closedCode = code;
    gotClosed = true;
    cv.notify_all();
  });

  client->connect(server.url("/blackhole"), [&](bool, const std::string&) {});

  {
    std::unique_lock<std::mutex> lock(mutex);
    const bool ready =
        cv.wait_for(lock, std::chrono::seconds(5), [&] { return gotReady; });
    check(ready, "blackhole: received initial ready message");
  }

  const int64_t closeMs = runBoundedMs(
      [&] { client->close(1000, "liveness timeout"); },
      std::chrono::milliseconds(1000));
  check(
      closeMs >= 0 && closeMs < 50,
      "blackhole: close() returns immediately (<50ms), actual=" +
          std::to_string(closeMs) + "ms");

  if (closeMs >= 0) {
    std::unique_lock<std::mutex> lock(mutex);
    const bool closed =
        cv.wait_for(lock, std::chrono::seconds(2), [&] { return gotClosed; });
    check(closed, "blackhole: onClosed fires after close timeout");
    check(
        closedCode == 1006,
        "blackhole: onClosed reports 1006, actual=" +
            std::to_string(closedCode));
    check(
        rn_gpui_websocket_messages_in_flight() == 0,
        "blackhole: webSocketMessagesInFlight returns to 0");
  }

  {
    std::lock_guard<std::mutex> lock(peerMutex);
    releasePeer = true;
  }
  peerCv.notify_all();
  client.reset();
  serverThread.join();
}

// Early close() while peer accepted TCP but never sends HTTP 101 upgrade.
void checkEarlyCloseDuringHungHandshake() {
  LoopbackServer server;
  std::atomic<bool> accepted{false};
  std::atomic<bool> releasePeer{false};
  std::mutex peerMutex;
  std::condition_variable peerCv;

  std::thread serverThread([&] {
    try {
      tcp::socket sock(server.io);
      server.acceptor.accept(sock);
      {
        std::lock_guard<std::mutex> lock(peerMutex);
        accepted = true;
      }
      peerCv.notify_all();
      std::unique_lock<std::mutex> lock(peerMutex);
      peerCv.wait_for(
          lock, std::chrono::seconds(10), [&] { return releasePeer.load(); });
    } catch (...) {
    }
  });

  std::mutex mutex;
  std::condition_variable cv;
  bool gotClosed = false;
  uint16_t closedCode = 0;

  facebook::react::WebSocketClient::Timeouts fastTimeouts;
  fastTimeouts.connect = std::chrono::milliseconds(2000);
  fastTimeouts.close = std::chrono::milliseconds(250);
  auto client =
      std::make_unique<facebook::react::WebSocketClient>(fastTimeouts);
  client->setOnClosedFrameCallback([&](uint16_t code, const std::string&) {
    std::lock_guard<std::mutex> lock(mutex);
    closedCode = code;
    gotClosed = true;
    cv.notify_all();
  });
  client->connect(
      server.url("/hang-upgrade"), [&](bool, const std::string&) {});

  {
    std::unique_lock<std::mutex> lock(peerMutex);
    const bool ok = peerCv.wait_for(
        lock, std::chrono::seconds(5), [&] { return accepted.load(); });
    check(ok, "hung-handshake: server accepted TCP");
  }

  const int64_t closeMs = runBoundedMs(
      [&] { client->close(1000, "abort connect"); },
      std::chrono::milliseconds(1000));
  check(
      closeMs >= 0 && closeMs < 50,
      "hung-handshake: close() returns immediately (<50ms), actual=" +
          std::to_string(closeMs) + "ms");

  if (closeMs >= 0) {
    std::unique_lock<std::mutex> lock(mutex);
    const bool closed =
        cv.wait_for(lock, std::chrono::seconds(2), [&] { return gotClosed; });
    check(closed, "hung-handshake: onClosed fires promptly");
    check(
        closedCode == 1006,
        "hung-handshake: onClosed reports 1006, actual=" +
            std::to_string(closedCode));
  }

  {
    std::lock_guard<std::mutex> lock(peerMutex);
    releasePeer = true;
  }
  peerCv.notify_all();
  client.reset();
  serverThread.join();
}

// ~WebSocketClient() against a blackhole peer must return immediately (<50ms),
// drop the TCP socket immediately (peer sees EOF), and fire zero callbacks
// after destruction.
void checkDestructorAgainstBlackholePeer() {
  LoopbackServer server;
  std::atomic<bool> peerSawEof{false};
  std::mutex peerMutex;
  std::condition_variable peerCv;

  std::thread serverThread([&] {
    try {
      tcp::socket sock(server.io);
      server.acceptor.accept(sock);
      websocket::stream<tcp::socket> ws(std::move(sock));
      ws.accept();
      ws.write(boost::asio::buffer(std::string("ready")));
      // Wait for client's underlying TCP close/EOF.
      beast::flat_buffer buf;
      boost::system::error_code ec;
      ws.read(buf, ec);
      {
        std::lock_guard<std::mutex> lock(peerMutex);
        peerSawEof = static_cast<bool>(ec);
      }
      peerCv.notify_all();
    } catch (...) {
      std::lock_guard<std::mutex> lock(peerMutex);
      peerSawEof = true;
      peerCv.notify_all();
    }
  });

  std::mutex mutex;
  std::condition_variable cv;
  bool gotReady = false;
  std::atomic<bool> destroyed{false};
  std::atomic<int> callbacksAfterDestroy{0};

  // Use default 3s close timeout so peer EOF <500ms proves ~WebSocketClient()
  // aborts immediately rather than waiting on a graceful close handshake.
  auto client = std::make_unique<facebook::react::WebSocketClient>();
  client->setOnMessageFrameCallback([&](const std::string& msg, bool) {
    if (destroyed.load()) {
      callbacksAfterDestroy.fetch_add(1);
      return;
    }
    if (msg == "ready") {
      std::lock_guard<std::mutex> lock(mutex);
      gotReady = true;
      cv.notify_all();
    }
  });
  client->setOnClosedFrameCallback([&](uint16_t, const std::string&) {
    if (destroyed.load()) {
      callbacksAfterDestroy.fetch_add(1);
    }
  });
  client->connect(server.url("/dtor"), [&](bool, const std::string&) {
    if (destroyed.load()) {
      callbacksAfterDestroy.fetch_add(1);
    }
  });

  {
    std::unique_lock<std::mutex> lock(mutex);
    const bool ready =
        cv.wait_for(lock, std::chrono::seconds(5), [&] { return gotReady; });
    check(ready, "dtor: received initial ready message");
  }

  const int64_t dtorMs = runBoundedMs(
      [&] {
        client.reset();
        destroyed.store(true);
      },
      std::chrono::milliseconds(1000));
  check(
      dtorMs >= 0 && dtorMs < 50,
      "dtor: ~WebSocketClient() returns immediately (<50ms), actual=" +
          std::to_string(dtorMs) + "ms");

  if (dtorMs >= 0) {
    std::unique_lock<std::mutex> lock(peerMutex);
    const bool eof = peerCv.wait_for(lock, std::chrono::milliseconds(500), [&] {
      return peerSawEof.load();
    });
    check(eof, "dtor: peer observes immediate socket EOF (<500ms, not 3s)");
    check(
        callbacksAfterDestroy.load() == 0,
        "dtor: zero callbacks fired after destruction");
  }

  if (dtorMs >= 0) {
    serverThread.join();
  } else {
    serverThread.detach();
  }
}

// Re-entrant close() and destroy from inside onMessage must not deadlock or
// call std::terminate().
void checkReentrantCloseAndDestroyFromCallback() {
  LoopbackServer server;
  std::thread serverThread([&] {
    try {
      tcp::socket sock(server.io);
      server.acceptor.accept(sock);
      websocket::stream<tcp::socket> ws(std::move(sock));
      ws.accept();
      ws.write(boost::asio::buffer(std::string("trigger")));
      beast::flat_buffer buf;
      boost::system::error_code ec;
      ws.read(buf, ec);
    } catch (...) {
    }
  });

  std::mutex mutex;
  std::condition_variable cv;
  bool callbackDone = false;

  facebook::react::WebSocketClient::Timeouts fastTimeouts;
  fastTimeouts.connect = std::chrono::milliseconds(2000);
  fastTimeouts.close = std::chrono::milliseconds(250);
  auto client =
      std::make_unique<facebook::react::WebSocketClient>(fastTimeouts);
  client->setOnMessageFrameCallback([&](const std::string& msg, bool) {
    if (msg == "trigger") {
      client->close(1000, "reentrant");
      client.reset();
      std::lock_guard<std::mutex> lock(mutex);
      callbackDone = true;
      cv.notify_all();
    }
  });
  client->connect(server.url("/reentrant"), [&](bool, const std::string&) {});

  {
    std::unique_lock<std::mutex> lock(mutex);
    const bool done = cv.wait_for(
        lock, std::chrono::seconds(3), [&] { return callbackDone; });
    check(done, "reentrant: close() + destroy inside onMessage completed");
    if (!done) {
      hungDetected = true;
    }
  }

  if (callbackDone) {
    serverThread.join();
  } else {
    serverThread.detach();
  }
}

// Concurrent send() + rapid double ping() + close() must not assert or leak
// webSocketMessagesInFlight.
void checkConcurrentSendDoublePingAndClose() {
  LoopbackServer server;
  std::thread serverThread([&] {
    try {
      tcp::socket sock(server.io);
      server.acceptor.accept(sock);
      websocket::stream<tcp::socket> ws(std::move(sock));
      ws.accept();
      beast::flat_buffer buf;
      boost::system::error_code ec;
      while (ws.read(buf, ec)) {
        ws.text(ws.got_text());
        ws.write(buf.data(), ec);
        buf.consume(buf.size());
        if (ec) {
          break;
        }
      }
    } catch (...) {
    }
  });

  std::mutex mutex;
  std::condition_variable cv;
  bool opened = false;
  bool closed = false;

  facebook::react::WebSocketClient::Timeouts fastTimeouts;
  fastTimeouts.connect = std::chrono::milliseconds(2000);
  fastTimeouts.close = std::chrono::milliseconds(250);
  auto client =
      std::make_unique<facebook::react::WebSocketClient>(fastTimeouts);
  client->setOnClosedFrameCallback([&](uint16_t, const std::string&) {
    std::lock_guard<std::mutex> lock(mutex);
    closed = true;
    cv.notify_all();
  });
  client->connect(server.url("/stress"), [&](bool ok, const std::string&) {
    std::lock_guard<std::mutex> lock(mutex);
    opened = ok;
    cv.notify_all();
  });

  {
    std::unique_lock<std::mutex> lock(mutex);
    const bool ok =
        cv.wait_for(lock, std::chrono::seconds(5), [&] { return opened; });
    check(ok, "stress: connected");
  }

  for (int i = 0; i < 32; ++i) {
    client->send("msg-" + std::to_string(i));
    client->ping();
    client->ping();
  }
  const int64_t closeMs = runBoundedMs(
      [&] { client->close(1000, "done"); }, std::chrono::milliseconds(1000));
  check(
      closeMs >= 0 && closeMs < 50,
      "stress: close() returns immediately (<50ms), actual=" +
          std::to_string(closeMs) + "ms");

  if (closeMs >= 0) {
    std::unique_lock<std::mutex> lock(mutex);
    const bool done =
        cv.wait_for(lock, std::chrono::seconds(5), [&] { return closed; });
    check(done, "stress: closed cleanly");
    check(
        rn_gpui_websocket_messages_in_flight() == 0,
        "stress: webSocketMessagesInFlight == 0 after close");
  }

  client.reset();
  if (closeMs >= 0) {
    serverThread.join();
  } else {
    serverThread.detach();
  }
}

// Connect timeout on a blackhole handshake (server accepts TCP, never sends
// HTTP 101) must fire onConnect(false, ...) when the connect deadline expires.
void checkConnectTimeoutOnBlackholeHandshake() {
  LoopbackServer server;
  std::atomic<bool> releasePeer{false};
  std::mutex peerMutex;
  std::condition_variable peerCv;

  std::thread serverThread([&] {
    try {
      tcp::socket sock(server.io);
      server.acceptor.accept(sock);
      std::unique_lock<std::mutex> lock(peerMutex);
      peerCv.wait_for(
          lock, std::chrono::seconds(10), [&] { return releasePeer.load(); });
    } catch (...) {
    }
  });

  std::mutex mutex;
  std::condition_variable cv;
  bool callbackFired = false;
  bool connected = true;
  std::string message;

  facebook::react::WebSocketClient::Timeouts fastTimeouts;
  fastTimeouts.connect = std::chrono::milliseconds(250);
  fastTimeouts.close = std::chrono::milliseconds(250);
  auto client =
      std::make_unique<facebook::react::WebSocketClient>(fastTimeouts);
  const auto start = Clock::now();
  client->connect(server.url("/timeout"), [&](bool ok, const std::string& err) {
    std::lock_guard<std::mutex> lock(mutex);
    connected = ok;
    message = err;
    callbackFired = true;
    cv.notify_all();
  });

  {
    std::unique_lock<std::mutex> lock(mutex);
    const bool ok = cv.wait_for(
        lock, std::chrono::seconds(2), [&] { return callbackFired; });
    const auto elapsedMs =
        std::chrono::duration_cast<std::chrono::milliseconds>(
            Clock::now() - start)
            .count();
    check(
        ok && !connected,
        "connect-timeout: onConnect(false) fired promptly (elapsed=" +
            std::to_string(elapsedMs) + "ms, msg=" + message + ")");
  }

  {
    std::lock_guard<std::mutex> lock(peerMutex);
    releasePeer = true;
  }
  peerCv.notify_all();
  client.reset();
  serverThread.join();
}

// Re-entrant close() / destroy inside onConnect (both success and invalid-URL
// failure) must not deadlock or crash.
void checkReentrantDestroyInsideOnConnect() {
  // Invalid URL synchronous error delivery + destroy inside callback.
  {
    bool fired = false;
    auto client = std::make_unique<facebook::react::WebSocketClient>();
    client->connect("ftp://invalid.example", [&](bool ok, const std::string&) {
      fired = !ok;
      client->close(1000, "reentrant-fail");
      client.reset();
    });
    check(fired, "reentrant-onconnect: invalid URL callback destroyed client");
  }

  // CRLF injection in handshake subprotocols must be rejected before connect.
  {
    bool rejected = false;
    std::string errorMsg;
    auto client = std::make_unique<facebook::react::WebSocketClient>();
    client->setHandshake({}, {"chat.v1", "bad\r\nX-Injected: 1"});
    client->connect(
        "ws://127.0.0.1:1/never", [&](bool ok, const std::string& msg) {
          rejected = !ok;
          errorMsg = msg;
        });
    check(
        rejected,
        "handshake: CRLF in protocol rejected (msg=" + errorMsg + ")");
  }

  // Successful connect + destroy inside onConnect callback.
  LoopbackServer server;
  std::thread serverThread([&] {
    try {
      tcp::socket sock(server.io);
      server.acceptor.accept(sock);
      websocket::stream<tcp::socket> ws(std::move(sock));
      ws.accept();
      beast::flat_buffer buf;
      boost::system::error_code ec;
      ws.read(buf, ec);
    } catch (...) {
    }
  });

  std::mutex mutex;
  std::condition_variable cv;
  bool done = false;
  auto client = std::make_unique<facebook::react::WebSocketClient>();
  client->connect(
      server.url("/reentrant-open"), [&](bool ok, const std::string&) {
        if (ok) {
          client->close(1000, "reentrant-open");
          client.reset();
        }
        std::lock_guard<std::mutex> lock(mutex);
        done = ok;
        cv.notify_all();
      });

  {
    std::unique_lock<std::mutex> lock(mutex);
    const bool ok =
        cv.wait_for(lock, std::chrono::seconds(3), [&] { return done; });
    check(ok, "reentrant-onconnect: destroy inside onConnect(true) succeeded");
  }
  serverThread.join();
}

// Handshake headers + subprotocol negotiation + UTF-8-safe 123-byte close
// reason truncation.
void checkHandshakeHeadersProtocolAndUtf8CloseReason() {
  LoopbackServer server;
  std::string receivedAuth;
  std::string receivedProtocol;
  std::string receivedCloseReason;

  std::thread serverThread([&] {
    try {
      tcp::socket sock(server.io);
      server.acceptor.accept(sock);
      websocket::stream<tcp::socket> ws(std::move(sock));
      boost::beast::http::request<boost::beast::http::string_body> req;
      beast::flat_buffer reqBuf;
      boost::beast::http::read(ws.next_layer(), reqBuf, req);
      receivedAuth = std::string(req["Authorization"]);
      receivedProtocol = std::string(req["Sec-WebSocket-Protocol"]);
      ws.set_option(
          websocket::stream_base::decorator([](websocket::response_type& res) {
            res.set(
                boost::beast::http::field::sec_websocket_protocol, "chat.v2");
          }));
      ws.accept(req);
      beast::flat_buffer buf;
      boost::system::error_code ec;
      ws.read(buf, ec);
      receivedCloseReason =
          std::string(ws.reason().reason.data(), ws.reason().reason.size());
    } catch (...) {
    }
  });

  std::mutex mutex;
  std::condition_variable cv;
  bool opened = false;
  bool closed = false;
  std::string negotiatedProtocol;

  auto client = std::make_unique<facebook::react::WebSocketClient>();
  client->setHandshake(
      {{"Authorization", "Bearer tok-123"}}, {"chat.v1", "chat.v2"});
  client->setOnClosedFrameCallback([&](uint16_t, const std::string&) {
    std::lock_guard<std::mutex> lock(mutex);
    closed = true;
    cv.notify_all();
  });
  client->connect(server.url("/proto"), [&](bool ok, const std::string&) {
    std::lock_guard<std::mutex> lock(mutex);
    opened = ok;
    negotiatedProtocol = client->protocol();
    cv.notify_all();
  });

  {
    std::unique_lock<std::mutex> lock(mutex);
    check(
        cv.wait_for(lock, std::chrono::seconds(5), [&] { return opened; }),
        "handshake: connected with headers/protocols");
  }

  // 122 ASCII bytes + a 3-byte UTF-8 euro sign ("€", 0xE2 0x82 0xAC) = 125
  // bytes. Safe truncation must cut before the 3-byte char -> 122 bytes, not
  // 123.
  const std::string longReason = std::string(122, 'a') + "\xE2\x82\xAC";
  client->close(1000, longReason);

  {
    std::unique_lock<std::mutex> lock(mutex);
    check(
        cv.wait_for(lock, std::chrono::seconds(5), [&] { return closed; }),
        "handshake: closed cleanly after UTF-8 truncation");
  }
  client.reset();
  serverThread.join();

  check(
      receivedAuth == "Bearer tok-123",
      "handshake: server received Authorization header");
  check(
      receivedProtocol == "chat.v1, chat.v2",
      "handshake: server received Sec-WebSocket-Protocol list");
  check(
      negotiatedProtocol == "chat.v2",
      "handshake: client->protocol() returned negotiated subprotocol");
  check(
      receivedCloseReason.size() == 122 &&
          receivedCloseReason == std::string(122, 'a'),
      "handshake: close reason truncated safely on UTF-8 boundary (len=" +
          std::to_string(receivedCloseReason.size()) + ")");
}

void checkTcpNoDelayEnabledOnConnect() {
  LoopbackServer server;
  std::mutex peerMutex;
  std::condition_variable peerCv;
  bool releasePeer = false;

  std::thread serverThread([&] {
    try {
      tcp::socket sock(server.io);
      server.acceptor.accept(sock);
      websocket::stream<tcp::socket> ws(std::move(sock));
      ws.accept();
      std::unique_lock<std::mutex> lock(peerMutex);
      peerCv.wait_for(
          lock, std::chrono::seconds(10), [&] { return releasePeer; });
    } catch (...) {
    }
  });

  std::mutex mutex;
  std::condition_variable cv;
  bool opened = false;
  bool connectDone = false;

  auto client = std::make_unique<facebook::react::WebSocketClient>();
  client->connect(server.url("/nodelay"), [&](bool ok, const std::string&) {
    std::lock_guard<std::mutex> lock(mutex);
    opened = ok;
    connectDone = true;
    cv.notify_all();
  });

  {
    std::unique_lock<std::mutex> lock(mutex);
    check(
        cv.wait_for(lock, std::chrono::seconds(5), [&] { return connectDone; }),
        "tcp-nodelay: connect completed");
    check(opened, "tcp-nodelay: connected");
  }

  const auto noDelay = client->tcpNoDelay();
  check(
      noDelay.has_value() && *noDelay,
      "tcp-nodelay: TCP_NODELAY enabled on connected client socket (actual=" +
          (noDelay.has_value() ? std::to_string(*noDelay ? 1 : 0) : "unset") +
          ")");

  {
    std::lock_guard<std::mutex> lock(peerMutex);
    releasePeer = true;
  }
  peerCv.notify_all();
  client->close(1000, "done");
  client.reset();
  {
    boost::system::error_code closeEc;
    server.acceptor.close(closeEc);
  }
  serverThread.join();
}

void checkLargeTextAndBinaryFramesRoundTrip() {
  constexpr std::size_t kPayloadSize = 20 * 1024 * 1024;
  std::string textPayload(kPayloadSize, 'x');
  for (std::size_t i = 0; i < kPayloadSize; i += 4096) {
    textPayload[i] = static_cast<char>('a' + ((i / 4096) % 26));
  }
  std::string binaryPayload(kPayloadSize, '\0');
  for (std::size_t i = 0; i < kPayloadSize; ++i) {
    binaryPayload[i] = static_cast<char>(i & 0xFF);
  }

  LoopbackServer server;
  std::string serverReceivedText;
  std::string serverReceivedBinary;
  std::string serverError;

  std::thread serverThread([&] {
    try {
      tcp::socket sock(server.io);
      server.acceptor.accept(sock);
      websocket::stream<tcp::socket> ws(std::move(sock));
      ws.read_message_max(128 * 1024 * 1024);
      ws.accept();

      ws.text(true);
      ws.write(boost::asio::buffer(textPayload));
      {
        beast::flat_buffer buf;
        ws.read(buf);
        serverReceivedText = beast::buffers_to_string(buf.data());
      }

      ws.binary(true);
      ws.write(boost::asio::buffer(binaryPayload));
      {
        beast::flat_buffer buf;
        ws.read(buf);
        serverReceivedBinary = beast::buffers_to_string(buf.data());
      }

      ws.close(websocket::close_code::normal);
    } catch (const std::exception& error) {
      serverError = error.what();
    }
  });

  std::mutex mutex;
  std::condition_variable cv;
  bool opened = false;
  bool connectDone = false;
  bool gotText = false;
  bool gotBinary = false;
  bool gotClosed = false;
  uint16_t closedCode = 0;
  std::string closedReason;
  bool textWasBinary = true;
  bool binaryWasBinary = false;
  std::string clientReceivedText;
  std::string clientReceivedBinary;

  auto client = std::make_unique<facebook::react::WebSocketClient>();
  client->setOnMessageFrameCallback([&](const std::string& msg, bool isBinary) {
    std::lock_guard<std::mutex> lock(mutex);
    if (!gotText) {
      gotText = true;
      textWasBinary = isBinary;
      clientReceivedText = msg;
      cv.notify_all();
    } else if (!gotBinary) {
      gotBinary = true;
      binaryWasBinary = isBinary;
      clientReceivedBinary = msg;
      cv.notify_all();
    }
  });
  client->setOnClosedFrameCallback(
      [&](uint16_t code, const std::string& reason) {
        std::lock_guard<std::mutex> lock(mutex);
        gotClosed = true;
        closedCode = code;
        closedReason = reason;
        cv.notify_all();
      });

  client->connect(server.url("/large"), [&](bool ok, const std::string&) {
    std::lock_guard<std::mutex> lock(mutex);
    opened = ok;
    connectDone = true;
    cv.notify_all();
  });

  {
    std::unique_lock<std::mutex> lock(mutex);
    check(
        cv.wait_for(lock, std::chrono::seconds(5), [&] { return connectDone; }),
        "large-ws: connect completed");
    check(opened, "large-ws: connected");
  }

  bool textOk = false;
  bool binaryOk = false;
  bool gotTextSnap = false;
  bool textWasBinarySnap = true;
  std::string textSnap;
  bool gotBinarySnap = false;
  bool binaryWasBinarySnap = false;
  std::string binarySnap;
  {
    std::unique_lock<std::mutex> lock(mutex);
    const bool done = cv.wait_for(
        lock, std::chrono::seconds(30), [&] { return gotText || gotClosed; });
    gotTextSnap = gotText;
    textWasBinarySnap = textWasBinary;
    if (gotText) {
      textSnap = clientReceivedText;
    }
    check(
        done && gotText,
        "large-ws: received 20 MiB text frame without close (closed=" +
            std::to_string(gotClosed) + ", code=" + std::to_string(closedCode) +
            ", reason=" + closedReason + ")");
    textOk = done && gotText;
  }
  if (gotTextSnap) {
    check(!textWasBinarySnap, "large-ws: 20 MiB text frame had isBinary=false");
    check(
        textSnap == textPayload,
        "large-ws: client received exact 20 MiB text payload (size=" +
            std::to_string(textSnap.size()) + ")");
    client->send(textSnap);

    {
      std::unique_lock<std::mutex> lock(mutex);
      const bool done = cv.wait_for(lock, std::chrono::seconds(30), [&] {
        return gotBinary || gotClosed;
      });
      gotBinarySnap = gotBinary;
      binaryWasBinarySnap = binaryWasBinary;
      if (gotBinary) {
        binarySnap = clientReceivedBinary;
      }
      check(
          done && gotBinary,
          "large-ws: received 20 MiB binary frame without close (closed=" +
              std::to_string(gotClosed) + ", code=" +
              std::to_string(closedCode) + ", reason=" + closedReason + ")");
      binaryOk = done && gotBinary;
    }
    if (gotBinarySnap) {
      check(
          binaryWasBinarySnap,
          "large-ws: 20 MiB binary frame had isBinary=true");
      check(
          binarySnap == binaryPayload,
          "large-ws: client received exact 20 MiB binary payload (size=" +
              std::to_string(binarySnap.size()) + ")");
      client->sendBinary(binarySnap);
    }
  }

  {
    std::unique_lock<std::mutex> lock(mutex);
    const bool done =
        cv.wait_for(lock, std::chrono::seconds(30), [&] { return gotClosed; });
    check(
        done && closedCode == 1000,
        "large-ws: closed cleanly with code 1000 after round-trip (done=" +
            std::to_string(done) + ", code=" + std::to_string(closedCode) +
            ", reason=" + closedReason + ")");
  }
  client.reset();
  {
    boost::system::error_code closeEc;
    server.acceptor.close(closeEc);
  }
  serverThread.join();

  check(
      serverError.empty(),
      "large-ws: server completed without error (" + serverError + ")");
  if (textOk) {
    check(
        serverReceivedText == textPayload,
        "large-ws: server received exact 20 MiB text echo (size=" +
            std::to_string(serverReceivedText.size()) + ")");
  }
  if (binaryOk) {
    check(
        serverReceivedBinary == binaryPayload,
        "large-ws: server received exact 20 MiB binary echo (size=" +
            std::to_string(serverReceivedBinary.size()) + ")");
  }
}

struct ScopedPeerServer {
  enum class Mode { HoldOpen, HungHandshake, Echo };

  explicit ScopedPeerServer(Mode mode) {
    thread_ = std::thread([this, mode] {
      try {
        tcp::socket sock(server_.io);
        server_.acceptor.accept(sock);
        if (mode == Mode::HungHandshake) {
          {
            std::lock_guard<std::mutex> lock(mutex_);
            accepted_ = true;
          }
          cv_.notify_all();
          std::unique_lock<std::mutex> lock(mutex_);
          cv_.wait_for(
              lock, std::chrono::seconds(10), [&] { return release_; });
          return;
        }
        websocket::stream<tcp::socket> ws(std::move(sock));
        ws.accept();
        if (mode == Mode::HoldOpen) {
          std::unique_lock<std::mutex> lock(mutex_);
          cv_.wait_for(
              lock, std::chrono::seconds(10), [&] { return release_; });
          return;
        }
        beast::flat_buffer buf;
        boost::system::error_code ec;
        while (ws.read(buf, ec)) {
          ws.text(ws.got_text());
          ws.write(buf.data(), ec);
          buf.consume(buf.size());
          if (ec) {
            break;
          }
        }
      } catch (...) {
      }
    });
  }

  ~ScopedPeerServer() {
    {
      std::lock_guard<std::mutex> lock(mutex_);
      release_ = true;
    }
    cv_.notify_all();
    boost::system::error_code ec;
    server_.acceptor.close(ec);
    if (thread_.joinable()) {
      thread_.join();
    }
  }

  std::string url(const std::string& path) const {
    return server_.url(path);
  }

  bool waitAccepted(std::chrono::seconds timeout = std::chrono::seconds(5)) {
    std::unique_lock<std::mutex> lock(mutex_);
    return cv_.wait_for(lock, timeout, [&] { return accepted_; });
  }

 private:
  LoopbackServer server_;
  std::mutex mutex_;
  std::condition_variable cv_;
  bool accepted_{false};
  bool release_{false};
  std::thread thread_;
};

bool waitForLocalEndpointBound(
    const facebook::react::WebSocketClient& client,
    std::chrono::milliseconds timeout = std::chrono::seconds(2)) {
  const auto deadline = Clock::now() + timeout;
  while (Clock::now() < deadline) {
    if (client.tcpNoDelay().has_value()) {
      return true;
    }
    std::this_thread::yield();
  }
  return client.tcpNoDelay().has_value();
}

void checkIpNormalizationAndLoopbackClassification() {
  const auto v4Loopback = facebook::react::parseIpAddress("127.0.0.1");
  const auto v4LoopbackOther = facebook::react::parseIpAddress("127.42.0.9");
  const auto v6Loopback = facebook::react::parseIpAddress("::1");
  const auto v4MappedLoopback =
      facebook::react::parseIpAddress("::ffff:127.0.0.1");
  const auto v4MappedLoopbackOther =
      facebook::react::parseIpAddress("::ffff:127.99.0.1");
  const auto v4Lan = facebook::react::parseIpAddress("10.0.0.2");
  const auto v4MappedLan = facebook::react::parseIpAddress("::ffff:10.0.0.2");
  const auto v6Global = facebook::react::parseIpAddress("2001:db8::1");
  const auto v4Unspecified = facebook::react::parseIpAddress("0.0.0.0");
  const auto v6Unspecified = facebook::react::parseIpAddress("::");

  check(v4Loopback.has_value(), "ip: parsed 127.0.0.1");
  check(v4LoopbackOther.has_value(), "ip: parsed 127.42.0.9");
  check(v6Loopback.has_value(), "ip: parsed ::1");
  check(v4MappedLoopback.has_value(), "ip: parsed ::ffff:127.0.0.1");
  check(v4MappedLoopbackOther.has_value(), "ip: parsed ::ffff:127.99.0.1");
  check(v4Lan.has_value(), "ip: parsed 10.0.0.2");
  check(v4MappedLan.has_value(), "ip: parsed ::ffff:10.0.0.2");
  check(v6Global.has_value(), "ip: parsed 2001:db8::1");
  check(v4Unspecified.has_value(), "ip: parsed 0.0.0.0");
  check(v6Unspecified.has_value(), "ip: parsed ::");

  if (v4Loopback && v4MappedLoopback && v4Lan && v4MappedLan) {
    check(
        facebook::react::normalizeIpAddress(*v4MappedLoopback) ==
            facebook::react::normalizeIpAddress(*v4Loopback),
        "ip: ::ffff:127.0.0.1 normalizes to 127.0.0.1");
    check(
        facebook::react::normalizeIpAddress(*v4MappedLan) ==
            facebook::react::normalizeIpAddress(*v4Lan),
        "ip: ::ffff:10.0.0.2 normalizes to 10.0.0.2");
  }
  if (v4Loopback && v4LoopbackOther && v6Loopback && v4MappedLoopback &&
      v4MappedLoopbackOther && v4Lan && v4MappedLan && v6Global &&
      v4Unspecified && v6Unspecified) {
    check(
        facebook::react::isLoopbackAddress(*v4Loopback),
        "ip: 127.0.0.1 is loopback");
    check(
        facebook::react::isLoopbackAddress(*v4LoopbackOther),
        "ip: 127.42.0.9 is loopback");
    check(
        facebook::react::isLoopbackAddress(*v6Loopback), "ip: ::1 is loopback");
    check(
        facebook::react::isLoopbackAddress(*v4MappedLoopback),
        "ip: ::ffff:127.0.0.1 is loopback");
    check(
        facebook::react::isLoopbackAddress(*v4MappedLoopbackOther),
        "ip: ::ffff:127.99.0.1 is loopback");
    check(
        !facebook::react::isLoopbackAddress(*v4Lan),
        "ip: 10.0.0.2 is not loopback");
    check(
        !facebook::react::isLoopbackAddress(*v4MappedLan),
        "ip: ::ffff:10.0.0.2 is not loopback");
    check(
        !facebook::react::isLoopbackAddress(*v6Global),
        "ip: 2001:db8::1 is not loopback");
    check(
        !facebook::react::isLoopbackAddress(*v4Unspecified),
        "ip: 0.0.0.0 is not loopback");
    check(
        !facebook::react::isLoopbackAddress(*v6Unspecified),
        "ip: :: is not loopback");
  }

  // Verify macOS/BSD KAME link-local embedded scope normalization
  // (fe80:0004::1 with scopeId=0 -> fe80::1 with scopeId=4).
  facebook::react::IpAddress kameLinkLocal;
  kameLinkLocal.isV6 = true;
  kameLinkLocal.bytes = {
      0xfe, 0x80, 0x00, 0x04, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0x01};
  kameLinkLocal.scopeId = 0;

  facebook::react::IpAddress standardLinkLocalScope4;
  standardLinkLocalScope4.isV6 = true;
  standardLinkLocalScope4.bytes = {
      0xfe, 0x80, 0x00, 0x00, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0x01};
  standardLinkLocalScope4.scopeId = 4;

  facebook::react::IpAddress standardLinkLocalScope5 = standardLinkLocalScope4;
  standardLinkLocalScope5.scopeId = 5;

  const auto normalizedKame =
      facebook::react::normalizeIpAddress(kameLinkLocal);
  check(
      normalizedKame == standardLinkLocalScope4,
      "ip: KAME link-local fe80:0004::1 normalizes to fe80::1%4");
  check(
      normalizedKame != standardLinkLocalScope5,
      "ip: KAME link-local preserves distinct interface scope ID");

  check(
      facebook::react::isLoopbackHostname("localhost"),
      "host: localhost is loopback");
  check(
      facebook::react::isLoopbackHostname("LOCALHOST"),
      "host: LOCALHOST is loopback");
  check(
      facebook::react::isLoopbackHostname("localhost."),
      "host: localhost. is loopback");
  check(
      facebook::react::isLoopbackHostname("app.localhost"),
      "host: app.localhost is loopback");
  check(
      facebook::react::isLoopbackHostname("127.0.0.1"),
      "host: 127.0.0.1 is loopback");
  check(
      facebook::react::isLoopbackHostname("127.5.6.7"),
      "host: 127.5.6.7 is loopback");
  check(facebook::react::isLoopbackHostname("::1"), "host: ::1 is loopback");
  check(
      facebook::react::isLoopbackHostname("[::1]"), "host: [::1] is loopback");
  check(
      facebook::react::isLoopbackHostname("::ffff:127.0.0.1"),
      "host: ::ffff:127.0.0.1 is loopback");
  check(
      facebook::react::isLoopbackHostname("[::ffff:127.0.0.1]"),
      "host: [::ffff:127.0.0.1] is loopback");
  check(
      !facebook::react::isLoopbackHostname("relay.paseo.sh"),
      "host: relay.paseo.sh is not loopback");
  check(
      !facebook::react::isLoopbackHostname("localhost.example.com"),
      "host: localhost.example.com is not loopback");
  check(
      !facebook::react::isLoopbackHostname("notlocalhost"),
      "host: notlocalhost is not loopback");
  check(
      !facebook::react::isLoopbackHostname("10.0.0.1"),
      "host: 10.0.0.1 is not loopback");
  check(
      !facebook::react::isLoopbackHostname(""),
      "host: empty string is not loopback");
}

void checkPreConnectAndUnsetEndpointTransitions() {
  // 1. Pre-connect (no local_endpoint yet, !isOpen_) non-loopback hostname ->
  // fails with "Network changed" / "System suspended".
  {
    bool fired = false;
    bool ok = true;
    std::string msg;
    bool closedFired = false;
    facebook::react::WebSocketClient client;
    client.setOnClosedFrameCallback(
        [&](uint16_t, const std::string&) { closedFired = true; });
    facebook::react::WebSocketClientTestAccess::
        simulatePhaseAndHandleNetworkChange(
            client,
            "wss://relay.paseo.sh/ws",
            /*isOpen=*/false,
            /*localEndpoint=*/std::nullopt,
            [&](bool connected, const std::string& reason) {
              fired = true;
              ok = connected;
              msg = reason;
            },
            {});
    check(
        fired && !ok && msg == "Network changed" && !closedFired,
        "pre-connect: non-loopback fails on network change (msg='" + msg +
            "')");
  }
  {
    bool fired = false;
    bool ok = true;
    std::string msg;
    bool closedFired = false;
    facebook::react::WebSocketClient client;
    client.setOnClosedFrameCallback(
        [&](uint16_t, const std::string&) { closedFired = true; });
    facebook::react::WebSocketClientTestAccess::
        simulatePhaseAndHandleSystemSleep(
            client,
            "wss://relay.paseo.sh/ws",
            /*isOpen=*/false,
            /*localEndpoint=*/std::nullopt,
            [&](bool connected, const std::string& reason) {
              fired = true;
              ok = connected;
              msg = reason;
            });
    check(
        fired && !ok && msg == "System suspended" && !closedFired,
        "pre-connect: non-loopback fails on system sleep (msg='" + msg + "')");
  }

  // 2. Pre-connect loopback hostnames are spared on both network change and
  // sleep.
  for (const std::string& url : {
           std::string("ws://localhost:6768/ws"),
           std::string("ws://app.localhost:6768/ws"),
           std::string("ws://[::1]:6768/ws"),
       }) {
    bool netFired = false;
    bool sleepFired = false;
    facebook::react::WebSocketClient client;
    facebook::react::WebSocketClientTestAccess::
        simulatePhaseAndHandleNetworkChange(
            client,
            url,
            /*isOpen=*/false,
            /*localEndpoint=*/std::nullopt,
            [&](bool, const std::string&) { netFired = true; },
            {});
    facebook::react::WebSocketClientTestAccess::
        simulatePhaseAndHandleSystemSleep(
            client,
            url,
            /*isOpen=*/false,
            /*localEndpoint=*/std::nullopt,
            [&](bool, const std::string&) { sleepFired = true; });
    check(
        !netFired && !sleepFired,
        "pre-connect: loopback URL spared on network change & sleep (" + url +
            ")");
  }

  // 3. Already-open socket with unset local_endpoint still delivers
  // closed(1006, ...) rather than failed(...).
  {
    bool connectFired = false;
    bool closedFired = false;
    uint16_t closedCode = 0;
    std::string closedReason;
    facebook::react::WebSocketClient client;
    client.setOnClosedFrameCallback(
        [&](uint16_t code, const std::string& reason) {
          closedFired = true;
          closedCode = code;
          closedReason = reason;
        });
    facebook::react::WebSocketClientTestAccess::
        simulatePhaseAndHandleNetworkChange(
            client,
            "wss://relay.paseo.sh/ws",
            /*isOpen=*/true,
            /*localEndpoint=*/std::nullopt,
            [&](bool, const std::string&) { connectFired = true; },
            {});
    check(
        !connectFired && closedFired && closedCode == 1006 &&
            closedReason == "Network changed",
        "open-unset-endpoint: delivers closed(1006, 'Network changed')");
  }
}

void checkNetworkChangeAbortsOpenSocketWhenLocalIpGone() {
  ScopedPeerServer server(ScopedPeerServer::Mode::HoldOpen);

  std::mutex mutex;
  std::condition_variable cv;
  bool opened = false;
  bool gotClosed = false;
  uint16_t closedCode = 0;
  std::string closedReason;

  auto client = std::make_unique<facebook::react::WebSocketClient>();
  client->setOnClosedFrameCallback(
      [&](uint16_t code, const std::string& reason) {
        std::lock_guard<std::mutex> lock(mutex);
        gotClosed = true;
        closedCode = code;
        closedReason = reason;
        cv.notify_all();
      });
  client->connect(
      server.url("/net-gone-open"), [&](bool ok, const std::string&) {
        std::lock_guard<std::mutex> lock(mutex);
        opened = ok;
        cv.notify_all();
      });

  {
    std::unique_lock<std::mutex> lock(mutex);
    check(
        cv.wait_for(lock, std::chrono::seconds(5), [&] { return opened; }),
        "net-gone-open: connected");
  }

  std::set<facebook::react::IpAddress> otherAddresses;
  if (auto other = facebook::react::parseIpAddress("10.0.0.2")) {
    otherAddresses.insert(*other);
  }
  {
    facebook::react::ScopedWebSocketLoopbackOverride nonLoopback(
        [](const facebook::react::IpAddress&) { return false; });
    facebook::react::WebSocketClient::notifyNetworkChanged(otherAddresses);

    std::unique_lock<std::mutex> lock(mutex);
    const bool closed =
        cv.wait_for(lock, std::chrono::seconds(2), [&] { return gotClosed; });
    check(
        closed,
        "net-gone-open: open socket closed via websocketClosed (not silent abort)");
    check(
        closedCode == 1006,
        "net-gone-open: close code is 1006, actual=" +
            std::to_string(closedCode));
    check(
        closedReason == "Network changed",
        "net-gone-open: close reason is 'Network changed', actual='" +
            closedReason + "'");
  }

  client.reset();
}

void checkNetworkChangeFailsConnectingSocketWhenLocalIpGone() {
  ScopedPeerServer server(ScopedPeerServer::Mode::HungHandshake);

  std::mutex mutex;
  std::condition_variable cv;
  bool connectCallbackFired = false;
  bool connectSucceeded = true;
  std::string connectMessage;
  bool closedCallbackFired = false;

  auto client = std::make_unique<facebook::react::WebSocketClient>();
  client->setOnClosedFrameCallback([&](uint16_t, const std::string&) {
    std::lock_guard<std::mutex> lock(mutex);
    closedCallbackFired = true;
  });
  client->connect(
      server.url("/net-gone-connecting"), [&](bool ok, const std::string& msg) {
        std::lock_guard<std::mutex> lock(mutex);
        connectCallbackFired = true;
        connectSucceeded = ok;
        connectMessage = msg;
        cv.notify_all();
      });

  check(server.waitAccepted(), "net-gone-connecting: server accepted TCP");
  check(
      waitForLocalEndpointBound(*client),
      "net-gone-connecting: client bound local endpoint before handshake");

  std::set<facebook::react::IpAddress> otherAddresses;
  if (auto other = facebook::react::parseIpAddress("10.0.0.2")) {
    otherAddresses.insert(*other);
  }
  {
    facebook::react::ScopedWebSocketLoopbackOverride nonLoopback(
        [](const facebook::react::IpAddress&) { return false; },
        [](std::string_view) { return false; });
    facebook::react::WebSocketClient::notifyNetworkChanged(otherAddresses);

    std::unique_lock<std::mutex> lock(mutex);
    const bool done = cv.wait_for(
        lock, std::chrono::seconds(2), [&] { return connectCallbackFired; });
    check(
        done && !connectSucceeded,
        "net-gone-connecting: connecting socket failed via websocketFailed");
    check(
        connectMessage == "Network changed",
        "net-gone-connecting: failure reason is 'Network changed', actual='" +
            connectMessage + "'");
    check(
        !closedCallbackFired,
        "net-gone-connecting: did not emit websocketClosed for unopened socket");
  }

  client.reset();
}

void checkNetworkChangePreservesOpenSocketWhenLocalIpSurvives() {
  ScopedPeerServer server(ScopedPeerServer::Mode::Echo);

  std::mutex mutex;
  std::condition_variable cv;
  bool opened = false;
  bool gotClosed = false;
  std::string lastMessage;

  auto client = std::make_unique<facebook::react::WebSocketClient>();
  client->setOnMessageFrameCallback([&](const std::string& msg, bool) {
    std::lock_guard<std::mutex> lock(mutex);
    lastMessage = msg;
    cv.notify_all();
  });
  client->setOnClosedFrameCallback([&](uint16_t, const std::string&) {
    std::lock_guard<std::mutex> lock(mutex);
    gotClosed = true;
    cv.notify_all();
  });
  client->connect(server.url("/net-survive"), [&](bool ok, const std::string&) {
    std::lock_guard<std::mutex> lock(mutex);
    opened = ok;
    cv.notify_all();
  });

  {
    std::unique_lock<std::mutex> lock(mutex);
    check(
        cv.wait_for(lock, std::chrono::seconds(5), [&] { return opened; }),
        "net-survive: connected");
  }

  // Pass IPv4-mapped IPv6 form to prove normalization matches IPv4
  // local_endpoint.
  std::set<facebook::react::IpAddress> survivingAddresses;
  if (auto mapped = facebook::react::parseIpAddress("::ffff:127.0.0.1")) {
    survivingAddresses.insert(*mapped);
  }
  {
    facebook::react::ScopedWebSocketLoopbackOverride nonLoopback(
        [](const facebook::react::IpAddress&) { return false; });
    facebook::react::WebSocketClient::notifyNetworkChanged(survivingAddresses);

    client->send("still-alive");
    std::unique_lock<std::mutex> lock(mutex);
    const bool echoed = cv.wait_for(lock, std::chrono::seconds(2), [&] {
      return lastMessage == "still-alive" || gotClosed;
    });
    check(
        echoed && !gotClosed && lastMessage == "still-alive",
        "net-survive: socket stayed open and echoed message (closed=" +
            std::to_string(gotClosed) + ", msg='" + lastMessage + "')");
  }

  client->close(1000, "done");
  client.reset();
}

void checkLoopbackSocketSparedOnNetworkChangeAndSystemSleep() {
  ScopedPeerServer server(ScopedPeerServer::Mode::Echo);

  std::mutex mutex;
  std::condition_variable cv;
  bool opened = false;
  bool gotClosed = false;
  std::string lastMessage;

  auto client = std::make_unique<facebook::react::WebSocketClient>();
  client->setOnMessageFrameCallback([&](const std::string& msg, bool) {
    std::lock_guard<std::mutex> lock(mutex);
    lastMessage = msg;
    cv.notify_all();
  });
  client->setOnClosedFrameCallback([&](uint16_t, const std::string&) {
    std::lock_guard<std::mutex> lock(mutex);
    gotClosed = true;
    cv.notify_all();
  });
  client->connect(
      server.url("/loopback-spared"), [&](bool ok, const std::string&) {
        std::lock_guard<std::mutex> lock(mutex);
        opened = ok;
        cv.notify_all();
      });

  {
    std::unique_lock<std::mutex> lock(mutex);
    check(
        cv.wait_for(lock, std::chrono::seconds(5), [&] { return opened; }),
        "loopback-spared: connected");
  }

  // Empty live address set with default loopback classifier must spare
  // 127.0.0.1.
  facebook::react::WebSocketClient::notifyNetworkChanged({});
  client->send("after-net-change");
  {
    std::unique_lock<std::mutex> lock(mutex);
    const bool echoed = cv.wait_for(lock, std::chrono::seconds(2), [&] {
      return lastMessage == "after-net-change" || gotClosed;
    });
    check(
        echoed && !gotClosed && lastMessage == "after-net-change",
        "loopback-spared: survived network change with empty address set");
  }

  // Default loopback classifier must also spare 127.0.0.1 on system sleep.
  facebook::react::WebSocketClient::notifySystemSleep();
  client->send("after-sleep");
  {
    std::unique_lock<std::mutex> lock(mutex);
    const bool echoed = cv.wait_for(lock, std::chrono::seconds(2), [&] {
      return lastMessage == "after-sleep" || gotClosed;
    });
    check(
        echoed && !gotClosed && lastMessage == "after-sleep",
        "loopback-spared: survived system sleep");
  }

  client->close(1000, "done");
  client.reset();
}

void checkSystemSleepAbortsNonLoopbackOpenAndConnectingSockets() {
  ScopedPeerServer openServer(ScopedPeerServer::Mode::HoldOpen);
  ScopedPeerServer connectingServer(ScopedPeerServer::Mode::HungHandshake);

  std::mutex mutex;
  std::condition_variable cv;
  bool openReady = false;
  bool openClosed = false;
  uint16_t openClosedCode = 0;
  std::string openClosedReason;
  bool connectingDone = false;
  bool connectingOk = true;
  std::string connectingMsg;

  auto openClient = std::make_unique<facebook::react::WebSocketClient>();
  openClient->setOnClosedFrameCallback(
      [&](uint16_t code, const std::string& reason) {
        std::lock_guard<std::mutex> lock(mutex);
        openClosed = true;
        openClosedCode = code;
        openClosedReason = reason;
        cv.notify_all();
      });
  openClient->connect(
      openServer.url("/sleep-open"), [&](bool ok, const std::string&) {
        std::lock_guard<std::mutex> lock(mutex);
        openReady = ok;
        cv.notify_all();
      });

  auto connectingClient = std::make_unique<facebook::react::WebSocketClient>();
  connectingClient->connect(
      connectingServer.url("/sleep-connecting"),
      [&](bool ok, const std::string& msg) {
        std::lock_guard<std::mutex> lock(mutex);
        connectingDone = true;
        connectingOk = ok;
        connectingMsg = msg;
        cv.notify_all();
      });

  {
    std::unique_lock<std::mutex> lock(mutex);
    check(
        cv.wait_for(lock, std::chrono::seconds(5), [&] { return openReady; }),
        "sleep: open socket connected");
  }
  check(
      connectingServer.waitAccepted(), "sleep: connecting socket TCP accepted");
  check(
      waitForLocalEndpointBound(*connectingClient),
      "sleep: connecting client bound local endpoint before handshake");

  {
    facebook::react::ScopedWebSocketLoopbackOverride nonLoopback(
        [](const facebook::react::IpAddress&) { return false; },
        [](std::string_view) { return false; });
    facebook::react::WebSocketClient::notifySystemSleep();

    std::unique_lock<std::mutex> lock(mutex);
    const bool done = cv.wait_for(lock, std::chrono::seconds(2), [&] {
      return openClosed && connectingDone;
    });
    check(done, "sleep: both open and connecting sockets aborted promptly");
    check(
        openClosedCode == 1006,
        "sleep: open socket closed with 1006, actual=" +
            std::to_string(openClosedCode));
    check(
        openClosedReason == "System suspended",
        "sleep: open socket reason is 'System suspended', actual='" +
            openClosedReason + "'");
    check(!connectingOk, "sleep: connecting socket reported connect failure");
    check(
        connectingMsg == "System suspended",
        "sleep: connecting socket reason is 'System suspended', actual='" +
            connectingMsg + "'");
  }

  openClient.reset();
  connectingClient.reset();
}

} // namespace

int main() {
  checkBlackholePeerCloseIsNonBlocking();
  if (!hungDetected) {
    checkEarlyCloseDuringHungHandshake();
  }
  if (!hungDetected) {
    checkDestructorAgainstBlackholePeer();
  }
  if (!hungDetected) {
    checkReentrantCloseAndDestroyFromCallback();
  }
  if (!hungDetected) {
    checkConcurrentSendDoublePingAndClose();
  }
  if (!hungDetected) {
    checkConnectTimeoutOnBlackholeHandshake();
  }
  if (!hungDetected) {
    checkReentrantDestroyInsideOnConnect();
  }
  if (!hungDetected) {
    checkHandshakeHeadersProtocolAndUtf8CloseReason();
  }
  if (!hungDetected) {
    checkTcpNoDelayEnabledOnConnect();
  }
  if (!hungDetected) {
    checkLargeTextAndBinaryFramesRoundTrip();
  }
  if (!hungDetected) {
    checkIpNormalizationAndLoopbackClassification();
  }
  if (!hungDetected) {
    checkPreConnectAndUnsetEndpointTransitions();
  }
  if (!hungDetected) {
    checkNetworkChangeAbortsOpenSocketWhenLocalIpGone();
  }
  if (!hungDetected) {
    checkNetworkChangeFailsConnectingSocketWhenLocalIpGone();
  }
  if (!hungDetected) {
    checkNetworkChangePreservesOpenSocketWhenLocalIpSurvives();
  }
  if (!hungDetected) {
    checkLoopbackSocketSparedOnNetworkChangeAndSystemSleep();
  }
  if (!hungDetected) {
    checkSystemSleepAbortsNonLoopbackOpenAndConnectingSockets();
  }

  if (failures != 0) {
    std::fprintf(
        stderr, "websocket_client_test: %d check(s) failed\n", failures);
    if (hungDetected) {
      std::_Exit(1);
    }
    return 1;
  }
  std::printf("websocket_client_test: all checks passed\n");
  return 0;
}
