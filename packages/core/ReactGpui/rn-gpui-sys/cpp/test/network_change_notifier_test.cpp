#include "GpuiNetworkChangeNotifier.h"

#include <boost/asio/ip/tcp.hpp>
#include <boost/beast/core.hpp>
#include <boost/beast/websocket.hpp>
#include <react/http/platform/cxx/WebSocketClientTestAccess.h>
#include <atomic>
#include <chrono>
#include <condition_variable>
#include <cstdio>
#include <functional>
#include <memory>
#include <mutex>
#include <optional>
#include <set>
#include <string>
#include <thread>
#include <utility>

namespace {

using boost::asio::ip::tcp;
namespace beast = boost::beast;
namespace websocket = beast::websocket;

int failures = 0;

void check(bool condition, const std::string& what) {
  if (!condition) {
    ++failures;
    std::fprintf(stderr, "FAIL: %s\n", what.c_str());
  }
}

struct ScopedWsServer {
  enum class Mode { HoldOpen, Echo };

  explicit ScopedWsServer(Mode mode)
      : acceptor_(
            io_,
            tcp::endpoint(boost::asio::ip::make_address("127.0.0.1"), 0)) {
    thread_ = std::thread([this, mode] {
      try {
        tcp::socket sock(io_);
        acceptor_.accept(sock);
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

  ~ScopedWsServer() {
    {
      std::lock_guard<std::mutex> lock(mutex_);
      release_ = true;
    }
    cv_.notify_all();
    boost::system::error_code ec;
    acceptor_.close(ec);
    if (thread_.joinable()) {
      thread_.join();
    }
  }

  std::string url(const std::string& path) const {
    const auto port = std::to_string(acceptor_.local_endpoint().port());
    return "ws://127.0.0.1:" + port + path;
  }

 private:
  boost::asio::io_context io_;
  tcp::acceptor acceptor_;
  std::mutex mutex_;
  std::condition_variable cv_;
  bool release_{false};
  std::thread thread_;
};

struct FakeWatcherState {
  std::mutex mutex;
  std::condition_variable cv;
  int startCount{0};
  int stopCount{0};
  int joinCount{0};
  bool running{false};
  bool threadStarted{false};
  std::function<void()> callback;

  void fire() {
    std::function<void()> cb;
    {
      std::lock_guard<std::mutex> lock(mutex);
      cb = callback;
    }
    if (cb) {
      cb();
    }
  }
};

class ThreadedFakeOsNetworkWatcher final : public rngpui::OsNetworkWatcher {
 public:
  explicit ThreadedFakeOsNetworkWatcher(std::shared_ptr<FakeWatcherState> state)
      : state_(std::move(state)) {}

  ~ThreadedFakeOsNetworkWatcher() override {
    stop();
  }

  void start(std::function<void()> onChange) override {
    {
      std::lock_guard<std::mutex> lock(state_->mutex);
      ++state_->startCount;
      state_->running = true;
      state_->threadStarted = false;
      state_->callback = std::move(onChange);
      stopping_ = false;
    }
    thread_ = std::thread([this] {
      std::unique_lock<std::mutex> lock(state_->mutex);
      state_->threadStarted = true;
      state_->cv.notify_all();
      state_->cv.wait(lock, [this] { return stopping_; });
    });
    std::unique_lock<std::mutex> lock(state_->mutex);
    state_->cv.wait(lock, [this] { return state_->threadStarted; });
  }

  void stop() override {
    {
      std::lock_guard<std::mutex> lock(state_->mutex);
      if (stopping_ && !thread_.joinable()) {
        return;
      }
      stopping_ = true;
      ++state_->stopCount;
      state_->running = false;
      state_->callback = nullptr;
    }
    state_->cv.notify_all();
    if (thread_.joinable()) {
      thread_.join();
      std::lock_guard<std::mutex> lock(state_->mutex);
      ++state_->joinCount;
    }
  }

 private:
  std::shared_ptr<FakeWatcherState> state_;
  bool stopping_{false};
  std::thread thread_;
};

void checkMultiHostLifecycleStartsOnceAndStopsOnLastUnregister() {
  auto watcherState = std::make_shared<FakeWatcherState>();
  std::set<facebook::react::IpAddress> injectedAddresses;
  if (auto ip = facebook::react::parseIpAddress("192.0.2.10")) {
    injectedAddresses.insert(*ip);
  }

  int socketHandlerCalls = 0;
  std::set<facebook::react::IpAddress> lastSocketHandlerAddresses;

  rngpui::NetworkChangeNotifier notifier(
      [&] { return std::optional(injectedAddresses); },
      [&] {
        return std::make_unique<ThreadedFakeOsNetworkWatcher>(watcherState);
      },
      [&](const std::set<facebook::react::IpAddress>& addresses) {
        ++socketHandlerCalls;
        lastSocketHandlerAddresses = addresses;
      });

  int hostACalls = 0;
  int hostBCalls = 0;
  int hostCCalls = 0;

  auto regA = notifier.registerHost([&] { ++hostACalls; });
  check(
      watcherState->startCount == 1 && watcherState->running &&
          watcherState->threadStarted && watcherState->stopCount == 0 &&
          watcherState->joinCount == 0,
      "multi-host: first host starts watcher thread once");

  auto regB = notifier.registerHost([&] { ++hostBCalls; });
  check(
      watcherState->startCount == 1 && watcherState->running &&
          watcherState->stopCount == 0,
      "multi-host: second host reuses running watcher");

  watcherState->fire();
  check(
      socketHandlerCalls == 1 &&
          lastSocketHandlerAddresses == injectedAddresses,
      "multi-host: raw change queries addresses and notifies socket handler");
  check(
      hostACalls == 1 && hostBCalls == 1,
      "multi-host: both live hosts received networkDidChange");

  regA.reset();
  check(
      watcherState->running && watcherState->stopCount == 0 &&
          watcherState->joinCount == 0,
      "multi-host: unregistering first host keeps watcher alive");

  watcherState->fire();
  check(
      hostACalls == 1 && hostBCalls == 2,
      "multi-host: unregistered host receives no further events while live host does");

  regB.reset();
  check(
      !watcherState->running && watcherState->stopCount == 1 &&
          watcherState->joinCount == 1,
      "multi-host: unregistering last host stops and joins watcher thread");

  // Re-registering after full teardown must restart cleanly.
  auto regC = notifier.registerHost([&] { ++hostCCalls; });
  check(
      watcherState->startCount == 2 && watcherState->running &&
          watcherState->threadStarted && watcherState->stopCount == 1,
      "multi-host: registering after stop restarts watcher");
  watcherState->fire();
  check(hostCCalls == 1, "multi-host: restarted host receives events");

  regC.reset();
  check(
      !watcherState->running && watcherState->stopCount == 2 &&
          watcherState->joinCount == 2,
      "multi-host: final unregister stops and joins restarted watcher");
}

void checkUnregisterWaitsForInFlightCallbackWithZeroUaf() {
  auto watcherState = std::make_shared<FakeWatcherState>();
  rngpui::NetworkChangeNotifier notifier(
      [] { return std::optional(std::set<facebook::react::IpAddress>{}); },
      [&] {
        return std::make_unique<ThreadedFakeOsNetworkWatcher>(watcherState);
      },
      [](const std::set<facebook::react::IpAddress>&) {});

  std::mutex gateMutex;
  std::condition_variable gateCv;
  bool enteredCallback = false;
  bool unregisterStarted = false;
  bool allowExit = false;
  std::atomic<bool> hostDestroyed{false};
  std::atomic<bool> sawDestroyedHost{false};
  std::atomic<bool> unregisterFinished{false};

  auto reg = notifier.registerHost([&] {
    {
      std::lock_guard<std::mutex> lock(gateMutex);
      enteredCallback = true;
    }
    gateCv.notify_all();
    std::unique_lock<std::mutex> lock(gateMutex);
    gateCv.wait_for(lock, std::chrono::seconds(5), [&] { return allowExit; });
    if (hostDestroyed.load(std::memory_order_acquire)) {
      sawDestroyedHost.store(true, std::memory_order_release);
    }
  });

  std::thread fireThread([&] { watcherState->fire(); });
  {
    std::unique_lock<std::mutex> lock(gateMutex);
    check(
        gateCv.wait_for(
            lock, std::chrono::seconds(5), [&] { return enteredCallback; }),
        "inflight-uaf: watcher thread entered host callback");
  }

  std::thread unregisterThread([&] {
    {
      std::lock_guard<std::mutex> lock(gateMutex);
      unregisterStarted = true;
    }
    gateCv.notify_all();
    reg.reset();
    hostDestroyed.store(true, std::memory_order_release);
    unregisterFinished.store(true, std::memory_order_release);
  });

  {
    std::unique_lock<std::mutex> lock(gateMutex);
    check(
        gateCv.wait_for(
            lock, std::chrono::seconds(5), [&] { return unregisterStarted; }),
        "inflight-uaf: unregister thread started");
  }
  check(
      !unregisterFinished.load(std::memory_order_acquire) &&
          watcherState->stopCount == 0,
      "inflight-uaf: unregister waits while host callback is in flight");

  {
    std::lock_guard<std::mutex> lock(gateMutex);
    allowExit = true;
  }
  gateCv.notify_all();

  unregisterThread.join();
  fireThread.join();
  check(
      unregisterFinished.load(std::memory_order_acquire) &&
          watcherState->stopCount == 1 && watcherState->joinCount == 1,
      "inflight-uaf: unregister finished and joined watcher after callback returned");
  check(
      !sawDestroyedHost.load(std::memory_order_acquire),
      "inflight-uaf: callback completed before host destruction (zero UAF)");
}

void checkAddressQueryFailureEmitsHostEventWithoutAbortingSockets() {
  ScopedWsServer server(ScopedWsServer::Mode::Echo);

  std::mutex wsMutex;
  std::condition_variable wsCv;
  bool opened = false;
  bool closed = false;
  std::string lastMessage;

  auto client = std::make_unique<facebook::react::WebSocketClient>();
  client->setOnMessageFrameCallback([&](const std::string& msg, bool) {
    std::lock_guard<std::mutex> lock(wsMutex);
    lastMessage = msg;
    wsCv.notify_all();
  });
  client->setOnClosedFrameCallback([&](uint16_t, const std::string&) {
    std::lock_guard<std::mutex> lock(wsMutex);
    closed = true;
    wsCv.notify_all();
  });
  client->connect(server.url("/query-fail"), [&](bool ok, const std::string&) {
    std::lock_guard<std::mutex> lock(wsMutex);
    opened = ok;
    wsCv.notify_all();
  });

  {
    std::unique_lock<std::mutex> lock(wsMutex);
    check(
        wsCv.wait_for(lock, std::chrono::seconds(5), [&] { return opened; }),
        "query-fail: websocket connected");
  }

  auto watcherState = std::make_shared<FakeWatcherState>();
  std::atomic<int> hostEvents{0};
  // Default SocketChangeHandler (WebSocketClient::notifyNetworkChanged) with
  // an address provider returning std::nullopt must skip socket aborts and
  // still deliver networkDidChange to active hosts.
  rngpui::NetworkChangeNotifier notifier(
      []() -> std::optional<std::set<facebook::react::IpAddress>> {
        return std::nullopt;
      },
      [&] {
        return std::make_unique<ThreadedFakeOsNetworkWatcher>(watcherState);
      });

  auto reg = notifier.registerHost([&] { hostEvents.fetch_add(1); });
  {
    facebook::react::ScopedWebSocketLoopbackOverride nonLoopback(
        [](const facebook::react::IpAddress&) { return false; });
    watcherState->fire();

    check(
        hostEvents.load() == 1,
        "query-fail: host still received networkDidChange on query failure");
    client->send("alive-after-query-fail");
    std::unique_lock<std::mutex> lock(wsMutex);
    const bool echoed = wsCv.wait_for(lock, std::chrono::seconds(2), [&] {
      return lastMessage == "alive-after-query-fail" || closed;
    });
    check(
        echoed && !closed && lastMessage == "alive-after-query-fail",
        "query-fail: open socket was not falsely aborted (closed=" +
            std::to_string(closed) + ")");
  }

  reg.reset();
  client->close(1000, "done");
  client.reset();
}

void checkMultiHostSystemSleepAndWakeFanOut() {
  ScopedWsServer server(ScopedWsServer::Mode::HoldOpen);

  std::mutex wsMutex;
  std::condition_variable wsCv;
  bool opened = false;
  bool closed = false;
  uint16_t closedCode = 0;
  std::string closedReason;

  auto client = std::make_unique<facebook::react::WebSocketClient>();
  client->setOnClosedFrameCallback(
      [&](uint16_t code, const std::string& reason) {
        std::lock_guard<std::mutex> lock(wsMutex);
        closed = true;
        closedCode = code;
        closedReason = reason;
        wsCv.notify_all();
      });
  client->connect(server.url("/power-e2e"), [&](bool ok, const std::string&) {
    std::lock_guard<std::mutex> lock(wsMutex);
    opened = ok;
    wsCv.notify_all();
  });

  {
    std::unique_lock<std::mutex> lock(wsMutex);
    check(
        wsCv.wait_for(lock, std::chrono::seconds(5), [&] { return opened; }),
        "power-fanout: websocket connected");
  }

  auto watcherState = std::make_shared<FakeWatcherState>();
  rngpui::NetworkChangeNotifier notifier(
      [] { return std::optional(std::set<facebook::react::IpAddress>{}); },
      [&] {
        return std::make_unique<ThreadedFakeOsNetworkWatcher>(watcherState);
      });

  int hostAWakes = 0;
  int hostBWakes = 0;
  auto regA = notifier.registerHost([&] { ++hostAWakes; });
  auto regB = notifier.registerHost([&] { ++hostBWakes; });

  {
    facebook::react::ScopedWebSocketLoopbackOverride nonLoopback(
        [](const facebook::react::IpAddress&) { return false; });
    notifier.notifySystemSleep();

    std::unique_lock<std::mutex> lock(wsMutex);
    const bool gotClose =
        wsCv.wait_for(lock, std::chrono::seconds(2), [&] { return closed; });
    check(
        gotClose && closedCode == 1006 && closedReason == "System suspended",
        "power-fanout: default sleep handler aborted socket with 1006/'System suspended'");
  }
  check(
      hostAWakes == 0 && hostBWakes == 0,
      "power-fanout: sleep does not emit wake networkDidChange");

  notifier.notifySystemWake();
  check(
      hostAWakes == 1 && hostBWakes == 1,
      "power-fanout: wake notifies all active registered hosts");

  regA.reset();
  notifier.notifySystemWake();
  check(
      hostAWakes == 1 && hostBWakes == 2,
      "power-fanout: wake skips unregistered host and notifies remaining host");

  regB.reset();
  client.reset();
}

void checkEndToEndNotifierAbortsSocketAndEmitsHostEvent() {
  ScopedWsServer server(ScopedWsServer::Mode::HoldOpen);

  std::mutex wsMutex;
  std::condition_variable wsCv;
  bool opened = false;
  bool closed = false;
  uint16_t closedCode = 0;
  std::string closedReason;

  auto client = std::make_unique<facebook::react::WebSocketClient>();
  client->setOnClosedFrameCallback(
      [&](uint16_t code, const std::string& reason) {
        std::lock_guard<std::mutex> lock(wsMutex);
        closed = true;
        closedCode = code;
        closedReason = reason;
        wsCv.notify_all();
      });
  client->connect(
      server.url("/notifier-e2e"), [&](bool ok, const std::string&) {
        std::lock_guard<std::mutex> lock(wsMutex);
        opened = ok;
        wsCv.notify_all();
      });

  {
    std::unique_lock<std::mutex> lock(wsMutex);
    check(
        wsCv.wait_for(lock, std::chrono::seconds(5), [&] { return opened; }),
        "notifier-e2e: websocket connected");
  }

  auto watcherState = std::make_shared<FakeWatcherState>();
  std::atomic<int> hostEvents{0};
  // Use the production default SocketChangeHandler directly without overriding.
  rngpui::NetworkChangeNotifier notifier(
      [] {
        std::set<facebook::react::IpAddress> addrs;
        if (auto ip = facebook::react::parseIpAddress("10.20.30.40")) {
          addrs.insert(*ip);
        }
        return std::optional(std::move(addrs));
      },
      [&] {
        return std::make_unique<ThreadedFakeOsNetworkWatcher>(watcherState);
      });

  auto reg = notifier.registerHost([&] { hostEvents.fetch_add(1); });
  {
    facebook::react::ScopedWebSocketLoopbackOverride nonLoopback(
        [](const facebook::react::IpAddress&) { return false; });
    watcherState->fire();

    std::unique_lock<std::mutex> lock(wsMutex);
    const bool gotClose =
        wsCv.wait_for(lock, std::chrono::seconds(2), [&] { return closed; });
    check(
        gotClose && closedCode == 1006 && closedReason == "Network changed",
        "notifier-e2e: default socket handler aborted with 1006/'Network changed' (closed=" +
            std::to_string(gotClose) + ", code=" + std::to_string(closedCode) +
            ", reason='" + closedReason + "')");
  }
  check(
      hostEvents.load() == 1,
      "notifier-e2e: registered host received networkDidChange");

  reg.reset();
  client.reset();
}

void checkRealOsWatcherStartsStopsAndQueriesAddresses() {
  const auto addresses = rngpui::queryOsUpRunningInterfaceAddresses();
  const auto v4Loopback = facebook::react::parseIpAddress("127.0.0.1");
  const auto v6Loopback = facebook::react::parseIpAddress("::1");
  const bool hasLoopback = addresses.has_value() &&
      ((v4Loopback && addresses->contains(*v4Loopback)) ||
       (v6Loopback && addresses->contains(*v6Loopback)));
  check(
      addresses.has_value() && !addresses->empty() && hasLoopback,
      "os-watcher: queryOsUpRunningInterfaceAddresses returned live loopback (ok=" +
          std::to_string(addresses.has_value()) + ", count=" +
          std::to_string(addresses.has_value() ? addresses->size() : 0) + ")");

  // Start and cleanly stop/join the real platform OS watcher across two hosts
  // and a restart cycle with zero hang or leak.
  rngpui::NetworkChangeNotifier notifier;
  auto reg1 = notifier.registerHost([] {});
  auto reg2 = notifier.registerHost([] {});
  reg1.reset();
  reg2.reset();

  auto reg3 = notifier.registerHost([] {});
  reg3.reset();
}

} // namespace

int main() {
  checkMultiHostLifecycleStartsOnceAndStopsOnLastUnregister();
  checkUnregisterWaitsForInFlightCallbackWithZeroUaf();
  checkAddressQueryFailureEmitsHostEventWithoutAbortingSockets();
  checkMultiHostSystemSleepAndWakeFanOut();
  checkEndToEndNotifierAbortsSocketAndEmitsHostEvent();
  checkRealOsWatcherStartsStopsAndQueriesAddresses();

  if (failures != 0) {
    std::fprintf(
        stderr, "network_change_notifier_test: %d check(s) failed\n", failures);
    return 1;
  }
  std::printf("network_change_notifier_test: all checks passed\n");
  return 0;
}
