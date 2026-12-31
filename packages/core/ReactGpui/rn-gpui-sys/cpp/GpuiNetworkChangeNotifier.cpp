#include "GpuiNetworkChangeNotifier.h"

#if defined(_WIN32)
// clang-format off
// winsock2.h must precede windows.h, iphlpapi.h, and glog/logging.h on Windows.
#include <winsock2.h>
#include <ws2tcpip.h>
#include <iphlpapi.h>
#include <windows.h>
// clang-format on
#elif defined(__APPLE__)
#include <CoreFoundation/CoreFoundation.h>
#include <SystemConfiguration/SystemConfiguration.h>
#include <ifaddrs.h>
#include <net/if.h>
#include <netinet/in.h>
#include <sys/socket.h>
#elif defined(__linux__)
#include <ifaddrs.h>
#include <linux/netlink.h>
#include <linux/rtnetlink.h>
#include <net/if.h>
#include <netinet/in.h>
#include <poll.h>
#include <sys/eventfd.h>
#include <sys/socket.h>
#include <unistd.h>
#endif

#include <glog/logging.h>
#include <algorithm>
#include <atomic>
#include <cerrno>
#include <condition_variable>
#include <cstring>
#include <optional>
#include <thread>
#include <utility>

namespace rngpui {
namespace {

using facebook::react::IpAddress;
using facebook::react::normalizeIpAddress;

#if defined(__APPLE__) || defined(__linux__) || defined(_WIN32)
std::optional<IpAddress> ipAddressFromSockaddr(const sockaddr* addr) noexcept {
  if (addr == nullptr) {
    return std::nullopt;
  }
  if (addr->sa_family == AF_INET) {
    const auto* sin = reinterpret_cast<const sockaddr_in*>(addr);
    IpAddress ip;
    ip.isV6 = false;
    std::memcpy(ip.bytes.data(), &sin->sin_addr, 4);
    ip.scopeId = 0;
    return normalizeIpAddress(ip);
  }
  if (addr->sa_family == AF_INET6) {
    const auto* sin6 = reinterpret_cast<const sockaddr_in6*>(addr);
    IpAddress ip;
    ip.isV6 = true;
    std::memcpy(ip.bytes.data(), &sin6->sin6_addr, 16);
    ip.scopeId = static_cast<uint32_t>(sin6->sin6_scope_id);
    return normalizeIpAddress(ip);
  }
  return std::nullopt;
}
#endif

#if defined(__APPLE__)

class MacOsNetworkWatcher final : public OsNetworkWatcher {
 public:
  ~MacOsNetworkWatcher() override {
    stop();
  }

  void start(std::function<void()> onChange) override {
    onChange_ = std::move(onChange);
    stopRequested_.store(false, std::memory_order_release);
    ready_ = false;
    thread_ = std::thread([this] { run(); });
  }

  void stop() override {
    stopRequested_.store(true, std::memory_order_release);
    if (!thread_.joinable()) {
      return;
    }
    {
      std::unique_lock<std::mutex> lock(stateMutex_);
      stateCv_.wait(lock, [this] { return ready_; });
      if (stopSource_ != nullptr && runLoop_ != nullptr) {
        CFRunLoopSourceSignal(stopSource_);
        CFRunLoopWakeUp(runLoop_);
        CFRunLoopStop(runLoop_);
      }
    }
    thread_.join();
  }

 private:
  static void onDynamicStoreChanged(
      SCDynamicStoreRef /*store*/,
      CFArrayRef /*changedKeys*/,
      void* info) {
    auto* self = static_cast<MacOsNetworkWatcher*>(info);
    if (self != nullptr &&
        !self->stopRequested_.load(std::memory_order_acquire) &&
        self->onChange_) {
      self->onChange_();
    }
  }

  static void onStopSourcePerform(void* /*info*/) {
    CFRunLoopStop(CFRunLoopGetCurrent());
  }

  void run() {
    SCDynamicStoreContext context{};
    context.info = this;

    SCDynamicStoreRef store = SCDynamicStoreCreate(
        kCFAllocatorDefault,
        CFSTR("react-native-gpui-network-change"),
        &MacOsNetworkWatcher::onDynamicStoreChanged,
        &context);
    if (store == nullptr) {
      LOG(WARNING) << "[gpui-net] SCDynamicStoreCreate failed";
      markReadyAndExit();
      return;
    }

    const void* keyValues[] = {
        CFSTR("State:/Network/Global/IPv4"),
        CFSTR("State:/Network/Global/IPv6"),
    };
    CFArrayRef keys = CFArrayCreate(
        kCFAllocatorDefault, keyValues, 2, &kCFTypeArrayCallBacks);
    const void* patternValues[] = {
        CFSTR("State:/Network/Interface/[^/]+/IPv[46]"),
    };
    CFArrayRef patterns = CFArrayCreate(
        kCFAllocatorDefault, patternValues, 1, &kCFTypeArrayCallBacks);
    const Boolean subscribed =
        SCDynamicStoreSetNotificationKeys(store, keys, patterns);
    CFRelease(keys);
    CFRelease(patterns);
    if (!subscribed) {
      LOG(WARNING) << "[gpui-net] SCDynamicStoreSetNotificationKeys failed";
      CFRelease(store);
      markReadyAndExit();
      return;
    }

    CFRunLoopSourceRef storeSource =
        SCDynamicStoreCreateRunLoopSource(kCFAllocatorDefault, store, 0);
    if (storeSource == nullptr) {
      LOG(WARNING) << "[gpui-net] SCDynamicStoreCreateRunLoopSource failed";
      CFRelease(store);
      markReadyAndExit();
      return;
    }

    CFRunLoopSourceContext stopContext{};
    stopContext.perform = &MacOsNetworkWatcher::onStopSourcePerform;
    CFRunLoopSourceRef stopSource =
        CFRunLoopSourceCreate(kCFAllocatorDefault, 0, &stopContext);
    if (stopSource == nullptr) {
      LOG(WARNING) << "[gpui-net] CFRunLoopSourceCreate failed";
      CFRelease(storeSource);
      CFRelease(store);
      markReadyAndExit();
      return;
    }

    CFRunLoopRef currentLoop = CFRunLoopGetCurrent();
    CFRunLoopAddSource(currentLoop, storeSource, kCFRunLoopCommonModes);
    CFRunLoopAddSource(currentLoop, stopSource, kCFRunLoopCommonModes);

    bool shouldRun = false;
    {
      std::lock_guard<std::mutex> lock(stateMutex_);
      runLoop_ = static_cast<CFRunLoopRef>(CFRetain(currentLoop));
      stopSource_ = static_cast<CFRunLoopSourceRef>(CFRetain(stopSource));
      ready_ = true;
      shouldRun = !stopRequested_.load(std::memory_order_acquire);
    }
    stateCv_.notify_all();

    if (shouldRun) {
      CFRunLoopRun();
    }

    CFRunLoopRemoveSource(currentLoop, stopSource, kCFRunLoopCommonModes);
    CFRunLoopRemoveSource(currentLoop, storeSource, kCFRunLoopCommonModes);
    {
      std::lock_guard<std::mutex> lock(stateMutex_);
      if (stopSource_ != nullptr) {
        CFRelease(stopSource_);
        stopSource_ = nullptr;
      }
      if (runLoop_ != nullptr) {
        CFRelease(runLoop_);
        runLoop_ = nullptr;
      }
    }
    CFRelease(stopSource);
    CFRelease(storeSource);
    CFRelease(store);
  }

  void markReadyAndExit() {
    {
      std::lock_guard<std::mutex> lock(stateMutex_);
      ready_ = true;
    }
    stateCv_.notify_all();
  }

  std::function<void()> onChange_;
  std::atomic<bool> stopRequested_{false};
  std::mutex stateMutex_;
  std::condition_variable stateCv_;
  bool ready_{false};
  CFRunLoopRef runLoop_{nullptr};
  CFRunLoopSourceRef stopSource_{nullptr};
  std::thread thread_;
};

#elif defined(__linux__)

class LinuxOsNetworkWatcher final : public OsNetworkWatcher {
 public:
  ~LinuxOsNetworkWatcher() override {
    stop();
  }

  void start(std::function<void()> onChange) override {
    onChange_ = std::move(onChange);
    stopRequested_.store(false, std::memory_order_release);

    stopEventFd_ = ::eventfd(0, EFD_CLOEXEC | EFD_NONBLOCK);
    if (stopEventFd_ < 0) {
      LOG(WARNING) << "[gpui-net] eventfd failed: " << std::strerror(errno);
      return;
    }

    netlinkFd_ = ::socket(
        AF_NETLINK, SOCK_RAW | SOCK_CLOEXEC | SOCK_NONBLOCK, NETLINK_ROUTE);
    if (netlinkFd_ < 0) {
      LOG(WARNING) << "[gpui-net] netlink socket failed: "
                   << std::strerror(errno);
      closeFds();
      return;
    }

    sockaddr_nl addr{};
    addr.nl_family = AF_NETLINK;
    addr.nl_groups = RTMGRP_IPV4_IFADDR | RTMGRP_IPV6_IFADDR | RTMGRP_LINK;
    const auto* bindAddr = reinterpret_cast<const sockaddr*>(&addr);
    if (::bind(netlinkFd_, bindAddr, sizeof(addr)) < 0) {
      LOG(WARNING) << "[gpui-net] netlink bind failed: "
                   << std::strerror(errno);
      closeFds();
      return;
    }

    thread_ = std::thread([this] { run(); });
  }

  void stop() override {
    stopRequested_.store(true, std::memory_order_release);
    if (stopEventFd_ >= 0) {
      const uint64_t one = 1;
      const ssize_t written = ::write(stopEventFd_, &one, sizeof(one));
      (void)written;
    }
    if (thread_.joinable()) {
      thread_.join();
    }
    closeFds();
  }

 private:
  void closeFds() {
    if (netlinkFd_ >= 0) {
      ::close(netlinkFd_);
      netlinkFd_ = -1;
    }
    if (stopEventFd_ >= 0) {
      ::close(stopEventFd_);
      stopEventFd_ = -1;
    }
  }

  void run() {
    alignas(nlmsghdr) char buffer[8192];
    while (!stopRequested_.load(std::memory_order_acquire)) {
      pollfd fds[2]{};
      fds[0].fd = netlinkFd_;
      fds[0].events = POLLIN;
      fds[1].fd = stopEventFd_;
      fds[1].events = POLLIN;

      const int ready = ::poll(fds, 2, -1);
      if (ready < 0) {
        if (errno == EINTR) {
          continue;
        }
        LOG(WARNING) << "[gpui-net] poll failed: " << std::strerror(errno);
        break;
      }
      if (stopRequested_.load(std::memory_order_acquire) ||
          (fds[1].revents & (POLLIN | POLLERR | POLLHUP | POLLNVAL)) != 0) {
        break;
      }
      if ((fds[0].revents & (POLLERR | POLLHUP | POLLNVAL)) != 0) {
        break;
      }
      if ((fds[0].revents & POLLIN) == 0) {
        continue;
      }

      bool relevantChange = false;
      for (;;) {
        const ssize_t bytesRead =
            ::recv(netlinkFd_, buffer, sizeof(buffer), MSG_DONTWAIT);
        if (bytesRead < 0) {
          if (errno == EAGAIN || errno == EWOULDBLOCK) {
            break;
          }
          if (errno == EINTR) {
            continue;
          }
          if (errno == ENOBUFS) {
            relevantChange = true;
            continue;
          }
          break;
        }
        if (bytesRead == 0) {
          break;
        }
        size_t remaining = static_cast<size_t>(bytesRead);
        for (const auto* hdr = reinterpret_cast<const nlmsghdr*>(buffer);
             NLMSG_OK(hdr, remaining);
             hdr = NLMSG_NEXT(hdr, remaining)) {
          if (hdr->nlmsg_type == RTM_NEWADDR ||
              hdr->nlmsg_type == RTM_DELADDR ||
              hdr->nlmsg_type == RTM_NEWLINK ||
              hdr->nlmsg_type == RTM_DELLINK) {
            relevantChange = true;
          }
        }
      }

      if (relevantChange && !stopRequested_.load(std::memory_order_acquire) &&
          onChange_) {
        onChange_();
      }
    }
  }

  std::function<void()> onChange_;
  std::atomic<bool> stopRequested_{false};
  int netlinkFd_{-1};
  int stopEventFd_{-1};
  std::thread thread_;
};

#elif defined(_WIN32)

class WindowsOsNetworkWatcher final : public OsNetworkWatcher {
 public:
  ~WindowsOsNetworkWatcher() override {
    stop();
  }

  void start(std::function<void()> onChange) override {
    onChange_ = std::move(onChange);
    stopRequested_.store(false, std::memory_order_release);
    stopEvent_ = CreateEventW(nullptr, TRUE, FALSE, nullptr);
    if (stopEvent_ == nullptr) {
      LOG(WARNING) << "[gpui-net] CreateEventW(stop) failed: "
                   << GetLastError();
      return;
    }
    thread_ = std::thread([this] { run(); });
  }

  void stop() override {
    stopRequested_.store(true, std::memory_order_release);
    if (stopEvent_ != nullptr) {
      SetEvent(stopEvent_);
    }
    if (thread_.joinable()) {
      thread_.join();
    }
    if (stopEvent_ != nullptr) {
      CloseHandle(stopEvent_);
      stopEvent_ = nullptr;
    }
  }

 private:
  void run() {
    HANDLE changeEvent = CreateEventW(nullptr, TRUE, FALSE, nullptr);
    if (changeEvent == nullptr) {
      LOG(WARNING) << "[gpui-net] CreateEventW(change) failed: "
                   << GetLastError();
      return;
    }

    OVERLAPPED overlapped{};
    overlapped.hEvent = changeEvent;

    while (!stopRequested_.load(std::memory_order_acquire)) {
      ResetEvent(changeEvent);
      HANDLE notifyHandle = nullptr;
      const DWORD status = NotifyAddrChange(&notifyHandle, &overlapped);
      if (status == NO_ERROR) {
        if (!stopRequested_.load(std::memory_order_acquire) && onChange_) {
          onChange_();
        }
        continue;
      }
      if (status != ERROR_IO_PENDING) {
        LOG(WARNING) << "[gpui-net] NotifyAddrChange failed: " << status;
        break;
      }

      HANDLE waitHandles[2] = {stopEvent_, changeEvent};
      const DWORD waitResult =
          WaitForMultipleObjects(2, waitHandles, FALSE, INFINITE);
      if (waitResult == WAIT_OBJECT_0) {
        CancelIPChangeNotify(&overlapped);
        break;
      }
      if (waitResult == WAIT_OBJECT_0 + 1) {
        if (stopRequested_.load(std::memory_order_acquire) ||
            WaitForSingleObject(stopEvent_, 0) == WAIT_OBJECT_0) {
          break;
        }
        if (onChange_) {
          onChange_();
        }
        continue;
      }
      CancelIPChangeNotify(&overlapped);
      break;
    }

    CloseHandle(changeEvent);
  }

  std::function<void()> onChange_;
  std::atomic<bool> stopRequested_{false};
  HANDLE stopEvent_{nullptr};
  std::thread thread_;
};

#else

class NoopOsNetworkWatcher final : public OsNetworkWatcher {
 public:
  void start(std::function<void()>) override {}
  void stop() override {}
};

#endif

} // namespace

std::set<facebook::react::IpAddress> queryOsUpRunningInterfaceAddresses() {
  std::set<facebook::react::IpAddress> addresses;

#if defined(__APPLE__) || defined(__linux__)
  ifaddrs* head = nullptr;
  if (::getifaddrs(&head) != 0 || head == nullptr) {
    return addresses;
  }
  for (const ifaddrs* cursor = head; cursor != nullptr;
       cursor = cursor->ifa_next) {
    if (cursor->ifa_addr == nullptr) {
      continue;
    }
    const unsigned int requiredFlags = IFF_UP | IFF_RUNNING;
    if ((cursor->ifa_flags & requiredFlags) != requiredFlags) {
      continue;
    }
    if (const auto ip = ipAddressFromSockaddr(cursor->ifa_addr)) {
      addresses.insert(*ip);
    }
  }
  ::freeifaddrs(head);

#elif defined(_WIN32)
  constexpr ULONG flags = GAA_FLAG_SKIP_ANYCAST | GAA_FLAG_SKIP_MULTICAST |
      GAA_FLAG_SKIP_DNS_SERVER;
  ULONG bufferSize = 16 * 1024;
  std::vector<uint8_t> buffer;
  ULONG status = ERROR_BUFFER_OVERFLOW;
  for (int attempt = 0; attempt < 4 && status == ERROR_BUFFER_OVERFLOW;
       ++attempt) {
    buffer.resize(bufferSize);
    status = GetAdaptersAddresses(
        AF_UNSPEC,
        flags,
        nullptr,
        reinterpret_cast<IP_ADAPTER_ADDRESSES*>(buffer.data()),
        &bufferSize);
  }
  if (status != ERROR_SUCCESS) {
    return addresses;
  }
  const auto* adapter =
      reinterpret_cast<const IP_ADAPTER_ADDRESSES*>(buffer.data());
  for (; adapter != nullptr; adapter = adapter->Next) {
    if (adapter->OperStatus != IfOperStatusUp) {
      continue;
    }
    for (const auto* unicast = adapter->FirstUnicastAddress; unicast != nullptr;
         unicast = unicast->Next) {
      if (const auto ip = ipAddressFromSockaddr(unicast->Address.lpSockaddr)) {
        addresses.insert(*ip);
      }
    }
  }
#endif

  return addresses;
}

std::unique_ptr<OsNetworkWatcher> createOsNetworkWatcher() {
#if defined(__APPLE__)
  return std::make_unique<MacOsNetworkWatcher>();
#elif defined(__linux__)
  return std::make_unique<LinuxOsNetworkWatcher>();
#elif defined(_WIN32)
  return std::make_unique<WindowsOsNetworkWatcher>();
#else
  return std::make_unique<NoopOsNetworkWatcher>();
#endif
}

NetworkChangeRegistration::NetworkChangeRegistration(
    NetworkChangeNotifier* notifier,
    uint64_t id) noexcept
    : notifier_(notifier), id_(id) {}

NetworkChangeRegistration::~NetworkChangeRegistration() {
  reset();
}

NetworkChangeRegistration::NetworkChangeRegistration(
    NetworkChangeRegistration&& other) noexcept
    : notifier_(other.notifier_), id_(other.id_) {
  other.notifier_ = nullptr;
  other.id_ = 0;
}

NetworkChangeRegistration& NetworkChangeRegistration::operator=(
    NetworkChangeRegistration&& other) noexcept {
  if (this != &other) {
    reset();
    notifier_ = other.notifier_;
    id_ = other.id_;
    other.notifier_ = nullptr;
    other.id_ = 0;
  }
  return *this;
}

void NetworkChangeRegistration::reset() {
  if (notifier_ != nullptr && id_ != 0) {
    auto* notifier = notifier_;
    const uint64_t id = id_;
    notifier_ = nullptr;
    id_ = 0;
    notifier->unregisterHost(id);
  } else {
    notifier_ = nullptr;
    id_ = 0;
  }
}

NetworkChangeNotifier::NetworkChangeNotifier()
    : NetworkChangeNotifier(
          &queryOsUpRunningInterfaceAddresses,
          &createOsNetworkWatcher,
          [](const std::set<facebook::react::IpAddress>& addresses) {
            facebook::react::WebSocketClient::notifyNetworkChanged(addresses);
          }) {}

NetworkChangeNotifier::NetworkChangeNotifier(
    AddressProvider addressProvider,
    WatcherFactory watcherFactory,
    SocketChangeHandler socketChangeHandler)
    : addressProvider_(std::move(addressProvider)),
      watcherFactory_(std::move(watcherFactory)),
      socketChangeHandler_(std::move(socketChangeHandler)) {}

NetworkChangeNotifier::~NetworkChangeNotifier() {
  std::vector<std::shared_ptr<ListenerEntry>> remaining;
  {
    std::lock_guard<std::mutex> lock(listenersMutex_);
    remaining.swap(listeners_);
  }
  for (const auto& entry : remaining) {
    std::lock_guard<std::mutex> callLock(entry->callMutex);
    entry->active = false;
    entry->onNetworkDidChange = nullptr;
  }
  std::lock_guard<std::mutex> watcherLock(watcherMutex_);
  if (watcher_) {
    watcher_->stop();
    watcher_.reset();
  }
}

NetworkChangeNotifier& NetworkChangeNotifier::shared() {
  static auto* instance = new NetworkChangeNotifier();
  return *instance;
}

std::unique_ptr<NetworkChangeRegistration> NetworkChangeNotifier::registerHost(
    std::function<void()> onNetworkDidChange) {
  std::lock_guard<std::mutex> watcherLock(watcherMutex_);
  uint64_t assignedId = 0;
  {
    std::lock_guard<std::mutex> listenersLock(listenersMutex_);
    assignedId = nextId_++;
    auto entry = std::make_shared<ListenerEntry>();
    entry->id = assignedId;
    entry->onNetworkDidChange = std::move(onNetworkDidChange);
    listeners_.push_back(std::move(entry));
  }
  if (!watcher_ && watcherFactory_) {
    watcher_ = watcherFactory_();
    if (watcher_) {
      watcher_->start([this] { handleRawNetworkChange(); });
    }
  }
  return std::make_unique<NetworkChangeRegistration>(this, assignedId);
}

void NetworkChangeNotifier::unregisterHost(uint64_t id) {
  std::shared_ptr<ListenerEntry> removed;
  {
    std::lock_guard<std::mutex> listenersLock(listenersMutex_);
    auto it = std::find_if(
        listeners_.begin(),
        listeners_.end(),
        [id](const std::shared_ptr<ListenerEntry>& entry) {
          return entry->id == id;
        });
    if (it != listeners_.end()) {
      removed = std::move(*it);
      listeners_.erase(it);
    }
  }
  if (removed) {
    // Wait for any in-flight callback on this host to finish and prevent any
    // future invocation before returning to ~GpuiHost().
    std::lock_guard<std::mutex> callLock(removed->callMutex);
    removed->active = false;
    removed->onNetworkDidChange = nullptr;
  }

  std::lock_guard<std::mutex> watcherLock(watcherMutex_);
  bool shouldStop = false;
  {
    std::lock_guard<std::mutex> listenersLock(listenersMutex_);
    shouldStop = listeners_.empty();
  }
  if (shouldStop && watcher_) {
    watcher_->stop();
    watcher_.reset();
  }
}

void NetworkChangeNotifier::handleRawNetworkChange() {
  const auto liveAddresses = addressProvider_
      ? addressProvider_()
      : queryOsUpRunningInterfaceAddresses();
  if (socketChangeHandler_) {
    socketChangeHandler_(liveAddresses);
  }

  std::vector<std::shared_ptr<ListenerEntry>> snapshot;
  {
    std::lock_guard<std::mutex> listenersLock(listenersMutex_);
    snapshot = listeners_;
  }
  for (const auto& entry : snapshot) {
    std::lock_guard<std::mutex> callLock(entry->callMutex);
    if (entry->active && entry->onNetworkDidChange) {
      entry->onNetworkDidChange();
    }
  }
}

} // namespace rngpui
