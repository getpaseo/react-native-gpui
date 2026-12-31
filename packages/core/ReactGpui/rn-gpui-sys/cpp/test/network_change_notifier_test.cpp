#include "GpuiNetworkChangeNotifier.h"

#include <boost/asio/ip/tcp.hpp>
#include <boost/beast/core.hpp>
#include <boost/beast/websocket.hpp>
#include <atomic>
#include <chrono>
#include <condition_variable>
#include <cstdio>
#include <functional>
#include <memory>
#include <mutex>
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

struct FakeWatcherState {
  std::mutex mutex;
  int startCount{0};
  int stopCount{0};
  bool running{false};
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

class FakeOsNetworkWatcher final : public rngpui::OsNetworkWatcher {
 public:
  explicit FakeOsNetworkWatcher(std::shared_ptr<FakeWatcherState> state)
      : state_(std::move(state)) {}

  void start(std::function<void()> onChange) override {
    std::lock_guard<std::mutex> lock(state_->mutex);
    ++state_->startCount;
    state_->running = true;
    state_->callback = std::move(onChange);
  }

  void stop() override {
    std::lock_guard<std::mutex> lock(state_->mutex);
    ++state_->stopCount;
    state_->running = false;
    state_->callback = nullptr;
  }

 private:
  std::shared_ptr<FakeWatcherState> state_;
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
      [&] { return injectedAddresses; },
      [&] { return std::make_unique<FakeOsNetworkWatcher>(watcherState); },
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
          watcherState->stopCount == 0,
      "multi-host: first host starts watcher once");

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
      watcherState->running && watcherState->stopCount == 0,
      "multi-host: unregistering first host keeps watcher alive");

  watcherState->fire();
  check(
      hostACalls == 1 && hostBCalls == 2,
      "multi-host: unregistered host receives no further events while live host does");

  regB.reset();
  check(
      !watcherState->running && watcherState->stopCount == 1,
      "multi-host: unregistering last host stops watcher cleanly");

  // Re-registering after full teardown must restart cleanly.
  auto regC = notifier.registerHost([&] { ++hostCCalls; });
  check(
      watcherState->startCount == 2 && watcherState->running &&
          watcherState->stopCount == 1,
      "multi-host: registering after stop restarts watcher");
  watcherState->fire();
  check(hostCCalls == 1, "multi-host: restarted host receives events");

  regC.reset();
  check(
      !watcherState->running && watcherState->stopCount == 2,
      "multi-host: final unregister stops restarted watcher");
}

void checkUnregisterWaitsForInFlightCallbackWithZeroUaf() {
  auto watcherState = std::make_shared<FakeWatcherState>();
  rngpui::NetworkChangeNotifier notifier(
      [] { return std::set<facebook::react::IpAddress>{}; },
      [&] { return std::make_unique<FakeOsNetworkWatcher>(watcherState); },
      [](const std::set<facebook::react::IpAddress>&) {});

  std::mutex gateMutex;
  std::condition_variable gateCv;
  bool enteredCallback = false;
  bool allowExit = false;
  std::atomic<bool> hostDestroyed{false};
  std::atomic<bool> sawDestroyedHost{false};

  auto reg = notifier.registerHost([&] {
    {
      std::lock_guard<std::mutex> lock(gateMutex);
      enteredCallback = true;
    }
    gateCv.notify_all();
    std::unique_lock<std::mutex> lock(gateMutex);
    gateCv.wait_for(
        lock, std::chrono::seconds(5), [&] { return allowExit; });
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

  std::atomic<bool> unregisterFinished{false};
  std::thread unregisterThread([&] {
    reg.reset();
    hostDestroyed.store(true, std::memory_order_release);
    unregisterFinished.store(true, std::memory_order_release);
  });

  // Give unregisterThread a moment to block on the in-flight callback mutex.
  std::this_thread::sleep_for(std::chrono::milliseconds(50));
  check(
      !unregisterFinished.load(std::memory_order_acquire),
      "inflight-uaf: unregister waits while host callback is in flight");

  {
    std::lock_guard<std::mutex> lock(gateMutex);
    allowExit = true;
  }
  gateCv.notify_all();

  unregisterThread.join();
  fireThread.join();
  check(
      !sawDestroyedHost.load(std::memory_order_acquire),
      "inflight-uaf: callback completed before host destruction (zero UAF)");
}

void checkEndToEndNotifierAbortsSocketAndEmitsHostEvent() {
  boost::asio::io_context io;
  tcp::acceptor acceptor(
      io, tcp::endpoint(boost::asio::ip::make_address("127.0.0.1"), 0));
  const auto port = acceptor.local_endpoint().port();
  std::mutex peerMutex;
  std::condition_variable peerCv;
  bool releasePeer = false;

  std::thread serverThread([&] {
    try {
      tcp::socket sock(io);
      acceptor.accept(sock);
      websocket::stream<tcp::socket> ws(std::move(sock));
      ws.accept();
      std::unique_lock<std::mutex> lock(peerMutex);
      peerCv.wait_for(
          lock, std::chrono::seconds(10), [&] { return releasePeer; });
    } catch (...) {
    }
  });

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
      "ws://127.0.0.1:" + std::to_string(port) + "/notifier-e2e",
      [&](bool ok, const std::string&) {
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
  rngpui::NetworkChangeNotifier notifier(
      [] {
        std::set<facebook::react::IpAddress> addrs;
        if (auto ip = facebook::react::parseIpAddress("10.20.30.40")) {
          addrs.insert(*ip);
        }
        return addrs;
      },
      [&] { return std::make_unique<FakeOsNetworkWatcher>(watcherState); },
      [](const std::set<facebook::react::IpAddress>& addrs) {
        facebook::react::WebSocketClient::notifyNetworkChanged(
            addrs, [](const facebook::react::IpAddress&) { return false; });
      });

  auto reg = notifier.registerHost([&] { hostEvents.fetch_add(1); });
  watcherState->fire();

  {
    std::unique_lock<std::mutex> lock(wsMutex);
    const bool gotClose =
        wsCv.wait_for(lock, std::chrono::seconds(2), [&] { return closed; });
    check(
        gotClose && closedCode == 1006 && closedReason == "Network changed",
        "notifier-e2e: socket aborted with 1006/'Network changed' (closed=" +
            std::to_string(gotClose) + ", code=" + std::to_string(closedCode) +
            ", reason='" + closedReason + "')");
  }
  check(
      hostEvents.load() == 1,
      "notifier-e2e: registered host received networkDidChange");

  reg.reset();
  {
    std::lock_guard<std::mutex> lock(peerMutex);
    releasePeer = true;
  }
  peerCv.notify_all();
  client.reset();
  serverThread.join();
}

void checkRealOsWatcherStartsStopsAndQueriesAddresses() {
  const auto addresses = rngpui::queryOsUpRunningInterfaceAddresses();
  const auto v4Loopback = facebook::react::parseIpAddress("127.0.0.1");
  const auto v6Loopback = facebook::react::parseIpAddress("::1");
  const bool hasLoopback =
      (v4Loopback && addresses.contains(*v4Loopback)) ||
      (v6Loopback && addresses.contains(*v6Loopback));
  check(
      !addresses.empty() && hasLoopback,
      "os-watcher: queryOsUpRunningInterfaceAddresses returned live loopback (count=" +
          std::to_string(addresses.size()) + ")");

  // Start and cleanly stop/join the real platform OS watcher thread across two
  // hosts to prove zero hang or thread leak.
  rngpui::NetworkChangeNotifier notifier;
  auto reg1 = notifier.registerHost([] {});
  auto reg2 = notifier.registerHost([] {});
  std::this_thread::sleep_for(std::chrono::milliseconds(50));
  reg1.reset();
  const auto stopStart = std::chrono::steady_clock::now();
  reg2.reset();
  const auto stopMs = std::chrono::duration_cast<std::chrono::milliseconds>(
                          std::chrono::steady_clock::now() - stopStart)
                          .count();
  check(
      stopMs < 1000,
      "os-watcher: real OS watcher stopped and joined promptly (" +
          std::to_string(stopMs) + "ms)");
}

} // namespace

int main() {
  checkMultiHostLifecycleStartsOnceAndStopsOnLastUnregister();
  checkUnregisterWaitsForInFlightCallbackWithZeroUaf();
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
