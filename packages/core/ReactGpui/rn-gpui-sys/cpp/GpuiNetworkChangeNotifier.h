#pragma once

#include <react/http/platform/cxx/WebSocketClient.h>
#include <cstdint>
#include <functional>
#include <memory>
#include <mutex>
#include <set>
#include <vector>

namespace rngpui {

// Queries the OS for all IPv4/IPv6 addresses currently assigned to up and
// running interfaces (IFF_UP && IFF_RUNNING on macOS/Linux; IfOperStatusUp on
// Windows), normalized via facebook::react::normalizeIpAddress().
std::set<facebook::react::IpAddress> queryOsUpRunningInterfaceAddresses();

// Platform OS watcher that invokes `onChange` whenever the OS reports an IP or
// interface change. `stop()` must stop and join any background thread before
// returning.
class OsNetworkWatcher {
 public:
  virtual ~OsNetworkWatcher() = default;
  virtual void start(std::function<void()> onChange) = 0;
  virtual void stop() = 0;
};

std::unique_ptr<OsNetworkWatcher> createOsNetworkWatcher();

class NetworkChangeNotifier;

// Move-only RAII registration token returned by
// NetworkChangeNotifier::registerHost.
class NetworkChangeRegistration {
 public:
  NetworkChangeRegistration() = default;
  NetworkChangeRegistration(
      NetworkChangeNotifier* notifier,
      uint64_t id) noexcept;
  ~NetworkChangeRegistration();

  NetworkChangeRegistration(const NetworkChangeRegistration&) = delete;
  NetworkChangeRegistration& operator=(const NetworkChangeRegistration&) =
      delete;
  NetworkChangeRegistration(NetworkChangeRegistration&& other) noexcept;
  NetworkChangeRegistration& operator=(
      NetworkChangeRegistration&& other) noexcept;

  void reset();

 private:
  NetworkChangeNotifier* notifier_{nullptr};
  uint64_t id_{0};
};

// Reference-counted, host-managed OS network change coordinator.
// First registered host starts the OS watcher thread; last host unregistration
// stops and joins it cleanly. Zero anti-churn filtering, zero snapshot diff,
// zero native debounce timer.
class NetworkChangeNotifier {
 public:
  using AddressProvider =
      std::function<std::set<facebook::react::IpAddress>()>;
  using WatcherFactory = std::function<std::unique_ptr<OsNetworkWatcher>()>;
  using SocketChangeHandler =
      std::function<void(const std::set<facebook::react::IpAddress>&)>;

  NetworkChangeNotifier();
  NetworkChangeNotifier(
      AddressProvider addressProvider,
      WatcherFactory watcherFactory,
      SocketChangeHandler socketChangeHandler);
  ~NetworkChangeNotifier();

  NetworkChangeNotifier(const NetworkChangeNotifier&) = delete;
  NetworkChangeNotifier& operator=(const NetworkChangeNotifier&) = delete;

  // Process-wide shared notifier used by GpuiHost instances.
  static NetworkChangeNotifier& shared();

  // Registers a host callback to emit "networkDidChange". Starts the OS
  // watcher on the 0 -> 1 transition.
  std::unique_ptr<NetworkChangeRegistration> registerHost(
      std::function<void()> onNetworkDidChange);

  // Handles a raw OS network-change notification: queries current up/running
  // interface addresses, forwards them to the WebSocket registry handler, and
  // notifies every active registered host.
  void handleRawNetworkChange();

 private:
  friend class NetworkChangeRegistration;

  struct ListenerEntry {
    uint64_t id{0};
    std::mutex callMutex;
    bool active{true};
    std::function<void()> onNetworkDidChange;
  };

  void unregisterHost(uint64_t id);

  AddressProvider addressProvider_;
  WatcherFactory watcherFactory_;
  SocketChangeHandler socketChangeHandler_;

  std::mutex watcherMutex_;
  std::unique_ptr<OsNetworkWatcher> watcher_;

  std::mutex listenersMutex_;
  uint64_t nextId_{1};
  std::vector<std::shared_ptr<ListenerEntry>> listeners_;
};

} // namespace rngpui
