/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

#include "WebSocketClient.h"
#include "WebSocketClientTestAccess.h"

#include <boost/asio/connect.hpp>
#include <boost/asio/ip/tcp.hpp>
#include <boost/asio/post.hpp>
#include <boost/asio/ssl.hpp>
#include <boost/asio/steady_timer.hpp>
#include <boost/beast/core.hpp>
#include <boost/beast/ssl.hpp>
#include <boost/beast/websocket.hpp>
#include <folly/Uri.h>
#include <folly/system/ThreadName.h>
#include <glog/logging.h>
#include <openssl/ssl.h>
#include <openssl/x509.h>
#include <react/debug/react_native_assert.h>
#include <algorithm>
#include <atomic>
#include <cctype>
#include <chrono>
#include <cstring>
#include <deque>
#include <mutex>
#include <optional>
#include <thread>
#include <unordered_map>
#include <utility>
#include <variant>
#include <vector>
#if defined(__APPLE__)
#include <Security/Security.h>
#endif
#if defined(_WIN32)
#include <openssl/err.h>
#include <wincrypt.h>
#include <windows.h>
#endif

namespace facebook::react {

namespace {
std::atomic<uint64_t> webSocketMessagesInFlight{0};
constexpr std::size_t kMaxWebSocketMessageBytes = 128 * 1024 * 1024;

using PlainWebSocket =
    boost::beast::websocket::stream<boost::asio::ip::tcp::socket>;
using TlsWebSocket = boost::beast::websocket::stream<
    boost::beast::ssl_stream<boost::asio::ip::tcp::socket>>;
using AnyWebSocket = std::variant<PlainWebSocket, TlsWebSocket>;

#if defined(__APPLE__)
bool verifyWithMacSystemTrust(
    const std::string& hostname,
    X509_STORE_CTX* storeContext) {
  CFMutableArrayRef certificates =
      CFArrayCreateMutable(kCFAllocatorDefault, 0, &kCFTypeArrayCallBacks);
  if (certificates == nullptr) {
    return false;
  }

  auto* chain = X509_STORE_CTX_get0_chain(storeContext);
  const int certificateCount = chain == nullptr ? 0 : sk_X509_num(chain);
  for (int index = 0; index < certificateCount; ++index) {
    auto* certificate = sk_X509_value(chain, index);
    const int encodedSize = i2d_X509(certificate, nullptr);
    if (encodedSize <= 0) {
      CFRelease(certificates);
      return false;
    }
    std::vector<unsigned char> encoded(static_cast<size_t>(encodedSize));
    auto* encodedCursor = encoded.data();
    i2d_X509(certificate, &encodedCursor);
    CFDataRef data = CFDataCreate(
        kCFAllocatorDefault,
        encoded.data(),
        static_cast<CFIndex>(encoded.size()));
    SecCertificateRef secCertificate =
        SecCertificateCreateWithData(kCFAllocatorDefault, data);
    CFRelease(data);
    if (secCertificate == nullptr) {
      CFRelease(certificates);
      return false;
    }
    CFArrayAppendValue(certificates, secCertificate);
    CFRelease(secCertificate);
  }

  CFStringRef host = CFStringCreateWithCString(
      kCFAllocatorDefault, hostname.c_str(), kCFStringEncodingUTF8);
  SecPolicyRef policy = SecPolicyCreateSSL(true, host);
  CFRelease(host);
  SecTrustRef trust = nullptr;
  const auto createStatus =
      SecTrustCreateWithCertificates(certificates, policy, &trust);
  CFRelease(policy);
  CFRelease(certificates);
  if (createStatus != errSecSuccess || trust == nullptr) {
    return false;
  }
  const bool trusted = SecTrustEvaluateWithError(trust, nullptr);
  CFRelease(trust);
  return trusted;
}
#endif

#if defined(_WIN32)
void loadWindowsSystemRoots(boost::asio::ssl::context& context) {
  const DWORD scopes[] = {
      CERT_SYSTEM_STORE_CURRENT_USER, CERT_SYSTEM_STORE_LOCAL_MACHINE};
  for (const auto scope : scopes) {
    HCERTSTORE store = CertOpenStore(
        CERT_STORE_PROV_SYSTEM_W,
        0,
        0,
        scope | CERT_STORE_OPEN_EXISTING_FLAG | CERT_STORE_READONLY_FLAG,
        L"ROOT");
    if (store == nullptr) {
      continue;
    }
    PCCERT_CONTEXT certificateContext = nullptr;
    while ((certificateContext = CertEnumCertificatesInStore(
                store, certificateContext)) != nullptr) {
      const unsigned char* encoded = certificateContext->pbCertEncoded;
      X509* certificate = d2i_X509(
          nullptr,
          &encoded,
          static_cast<long>(certificateContext->cbCertEncoded));
      if (certificate != nullptr) {
        X509_STORE_add_cert(
            SSL_CTX_get_cert_store(context.native_handle()), certificate);
        X509_free(certificate);
        ERR_clear_error(); // Ignore duplicate certificates in the store.
      }
    }
    CertCloseStore(store, 0);
  }
}
#endif

// Counts a message until it is written or dropped.
struct MessageInFlight {
  MessageInFlight() {
    webSocketMessagesInFlight.fetch_add(1, std::memory_order_relaxed);
  }
  ~MessageInFlight() {
    webSocketMessagesInFlight.fetch_sub(1, std::memory_order_relaxed);
  }
  MessageInFlight(const MessageInFlight&) = delete;
  MessageInFlight& operator=(const MessageInFlight&) = delete;
};

struct OutgoingMessage {
  std::string data;
  bool binary;
  MessageInFlight counted;

  OutgoingMessage(std::string bytes, bool isBinary)
      : data(std::move(bytes)), binary(isBinary) {}
};

// RFC 6455 close reason payloads are limited to 123 UTF-8 bytes; never split a
// multi-byte UTF-8 sequence.
std::string truncateCloseReason(const std::string& reason) {
  size_t length = std::min<size_t>(reason.size(), 123);
  while (length < reason.size() && length > 0 &&
         (static_cast<unsigned char>(reason[length]) & 0xC0) == 0x80) {
    --length;
  }
  return reason.substr(0, length);
}

IpAddress fromBoostAddress(const boost::asio::ip::address& addr) noexcept {
  IpAddress result;
  if (addr.is_v4()) {
    const auto bytes = addr.to_v4().to_bytes();
    result.isV6 = false;
    std::memcpy(result.bytes.data(), bytes.data(), 4);
    result.scopeId = 0;
  } else {
    const auto v6 = addr.to_v6();
    const auto bytes = v6.to_bytes();
    result.isV6 = true;
    std::memcpy(result.bytes.data(), bytes.data(), 16);
    result.scopeId = static_cast<uint32_t>(v6.scope_id());
  }
  return normalizeIpAddress(result);
}

} // namespace

extern "C" uint64_t rn_gpui_websocket_messages_in_flight() noexcept {
  return webSocketMessagesInFlight.load(std::memory_order_relaxed);
}

// Everything below `post` runs exclusively on the socket's I/O thread, so the
// socket, timer, resolver, and outgoing queue need no lock.
struct WebSocketClient::Impl final : public std::enable_shared_from_this<Impl> {
  explicit Impl(Timeouts timeouts) noexcept : timeouts_(timeouts) {}

  template <typename Work>
  void post(Work&& work) {
    // Weak, so work posted after the I/O thread exits cannot resurrect Impl.
    boost::asio::post(
        ioContext_,
        [weak = weak_from_this(), work = std::forward<Work>(work)]() {
          if (auto self = weak.lock()) {
            work(*self);
          }
        });
  }

  template <typename Work>
  void withSocket(Work&& work) {
    std::visit(std::forward<Work>(work), *ws_);
  }

  bool isDetached() const noexcept {
    return detached_.load(std::memory_order_acquire);
  }

  static void registerLive(const std::shared_ptr<Impl>& impl);
  static void unregisterLive(const Impl* key);
  static std::vector<std::shared_ptr<Impl>> snapshotLive();

  void send(std::shared_ptr<OutgoingMessage> message);
  void open();
  void handshake();
  void opened(boost::system::error_code ec);
  void failed(const std::string& error);
  void listen();
  void write();
  void startClose(uint16_t code, const std::string& reason);
  void sendClose();
  void abort();
  void abortWithReason(const std::string& reason);
  void closed(uint16_t code, const std::string& reason);
  void shutDown();
  void handleNetworkChange(const std::set<IpAddress>& normalizedLiveAddresses);
  void handleSystemSleep();

  // Runs `callback` unless the client is being destroyed. `~WebSocketClient()`
  // locks the same mutex and clears callbacks, so no callback runs after it
  // returns and re-entrant destroy/close inside a callback cannot deadlock.
  template <typename Callback, typename... Args>
  void notify(const Callback& callback, const Args&... args) {
    std::lock_guard<std::recursive_mutex> lock(callbacksMutex_);
    if (!isDetached() && callback) {
      // Copy first: the callback may replace itself or destroy the client.
      const Callback current = callback;
      current(args...);
    }
  }

  const Timeouts timeouts_;

  mutable std::recursive_mutex callbacksMutex_;
  std::atomic<bool> detached_{false};
  std::atomic<bool> acceptingSends_{true};
  OnConnectCallback onConnectCallback_;
  OnClosedCallback onClosedCallback_;
  OnMessageCallback onMessageCallback_;
  OnMessageFrameCallback onMessageFrameCallback_;
  OnClosedFrameCallback onClosedFrameCallback_;

  std::optional<folly::Uri> uri_;
  std::vector<std::pair<std::string, std::string>> headers_;
  std::vector<std::string> protocols_;
  std::string protocol_;

  boost::asio::io_context ioContext_;
  boost::asio::ip::tcp::resolver resolver_{ioContext_};
  boost::asio::steady_timer deadline_{ioContext_};
  boost::asio::ssl::context tlsContext_{boost::asio::ssl::context::tls_client};
  std::optional<AnyWebSocket> ws_;
  boost::beast::multi_buffer buffer_;
  boost::beast::websocket::response_type response_;

  std::deque<std::shared_ptr<OutgoingMessage>> messagesOut_;
  bool isOpen_{false};
  bool isWriting_{false};
  bool isPinging_{false};
  bool isClosing_{false};
  bool isCloseSent_{false};
  bool isClosed_{false};
  uint16_t closeCode_{1000};
  std::string closeReason_;
  std::optional<IpAddress> localEndpointAddress_;
  std::atomic<bool> started_{false};
  std::atomic<int> tcpNoDelay_{-1};
};

namespace {

struct LiveRegistryStorage {
  std::mutex mutex;
  std::unordered_map<const void*, std::weak_ptr<void>> entries;
};

LiveRegistryStorage& liveRegistryStorage() {
  static auto* storage = new LiveRegistryStorage();
  return *storage;
}

using LoopbackAddressFn = std::function<bool(const IpAddress&)>;
using LoopbackHostnameFn = std::function<bool(std::string_view)>;

struct LoopbackPolicyOverrides {
  std::mutex mutex;
  LoopbackAddressFn isLoopbackAddr;
  LoopbackHostnameFn isLoopbackHost;
};

LoopbackPolicyOverrides& loopbackPolicyOverrides() {
  static auto* overrides = new LoopbackPolicyOverrides();
  return *overrides;
}

bool classifyLoopbackAddress(const IpAddress& address) {
  LoopbackAddressFn overrideFn;
  {
    auto& overrides = loopbackPolicyOverrides();
    std::lock_guard<std::mutex> lock(overrides.mutex);
    overrideFn = overrides.isLoopbackAddr;
  }
  return overrideFn ? overrideFn(address) : isLoopbackAddress(address);
}

bool classifyLoopbackHostname(std::string_view hostname) {
  LoopbackHostnameFn overrideFn;
  {
    auto& overrides = loopbackPolicyOverrides();
    std::lock_guard<std::mutex> lock(overrides.mutex);
    overrideFn = overrides.isLoopbackHost;
  }
  return overrideFn ? overrideFn(hostname) : isLoopbackHostname(hostname);
}

} // namespace

void WebSocketClient::Impl::registerLive(const std::shared_ptr<Impl>& impl) {
  auto& storage = liveRegistryStorage();
  std::lock_guard<std::mutex> lock(storage.mutex);
  storage.entries.insert_or_assign(
      impl.get(), std::static_pointer_cast<void>(impl));
}

void WebSocketClient::Impl::unregisterLive(const Impl* key) {
  auto& storage = liveRegistryStorage();
  std::lock_guard<std::mutex> lock(storage.mutex);
  storage.entries.erase(key);
}

std::vector<std::shared_ptr<WebSocketClient::Impl>>
WebSocketClient::Impl::snapshotLive() {
  auto& storage = liveRegistryStorage();
  std::vector<std::shared_ptr<Impl>> live;
  std::lock_guard<std::mutex> lock(storage.mutex);
  live.reserve(storage.entries.size());
  for (auto it = storage.entries.begin(); it != storage.entries.end();) {
    if (auto strong = it->second.lock()) {
      live.push_back(std::static_pointer_cast<Impl>(std::move(strong)));
      ++it;
    } else {
      it = storage.entries.erase(it);
    }
  }
  return live;
}

WebSocketClient::WebSocketClient() noexcept : WebSocketClient(Timeouts{}) {}

WebSocketClient::WebSocketClient(Timeouts timeouts) noexcept
    : impl_(std::make_shared<WebSocketClient::Impl>(timeouts)) {}

WebSocketClient::~WebSocketClient() {
  impl_->acceptingSends_.store(false, std::memory_order_release);
  {
    std::lock_guard<std::recursive_mutex> lock(impl_->callbacksMutex_);
    impl_->detached_.store(true, std::memory_order_release);
    impl_->onConnectCallback_ = nullptr;
    impl_->onClosedCallback_ = nullptr;
    impl_->onMessageCallback_ = nullptr;
    impl_->onMessageFrameCallback_ = nullptr;
    impl_->onClosedFrameCallback_ = nullptr;
  }
  impl_->post([](Impl& impl) { impl.abort(); });
}

void WebSocketClient::setOnClosedCallback(
    OnClosedCallback&& callback) noexcept {
  std::lock_guard<std::recursive_mutex> lock(impl_->callbacksMutex_);
  impl_->onClosedCallback_ = std::move(callback);
}

void WebSocketClient::setOnMessageCallback(
    OnMessageCallback&& callback) noexcept {
  std::lock_guard<std::recursive_mutex> lock(impl_->callbacksMutex_);
  impl_->onMessageCallback_ = std::move(callback);
}

void WebSocketClient::setOnMessageFrameCallback(
    OnMessageFrameCallback&& callback) noexcept {
  std::lock_guard<std::recursive_mutex> lock(impl_->callbacksMutex_);
  impl_->onMessageFrameCallback_ = std::move(callback);
}

void WebSocketClient::setOnClosedFrameCallback(
    OnClosedFrameCallback&& callback) noexcept {
  std::lock_guard<std::recursive_mutex> lock(impl_->callbacksMutex_);
  impl_->onClosedFrameCallback_ = std::move(callback);
}

void WebSocketClient::setHandshake(
    std::vector<std::pair<std::string, std::string>> headers,
    std::vector<std::string> protocols) {
  impl_->headers_ = std::move(headers);
  impl_->protocols_ = std::move(protocols);
}

std::string WebSocketClient::protocol() const {
  std::lock_guard<std::recursive_mutex> lock(impl_->callbacksMutex_);
  return impl_->protocol_;
}

std::optional<bool> WebSocketClient::tcpNoDelay() const noexcept {
  const int value = impl_->tcpNoDelay_.load(std::memory_order_acquire);
  if (value < 0) {
    return std::nullopt;
  }
  return value != 0;
}

void WebSocketClient::connect(
    const std::string& url,
    OnConnectCallback&& callback) {
  if (impl_->started_.exchange(true)) {
    react_native_assert(false && "WebSocketClient::connect() called twice");
    return;
  }
  {
    std::lock_guard<std::recursive_mutex> lock(impl_->callbacksMutex_);
    impl_->onConnectCallback_ = std::move(callback);
  }

  // React Native hands its own clients http(s) URLs (Metro's HMR client opens
  // `http://host:port/hot`) and every platform's socket takes them as ws(s).
  std::string address = url;
  if (address.starts_with("http:") || address.starts_with("https:")) {
    address.replace(0, 4, "ws");
  }
  try {
    impl_->uri_ = folly::Uri{address};
  } catch (const std::exception&) {
    impl_->failed("The WebSocket URL is not valid");
    return;
  }
  if (impl_->uri_->scheme() != "ws" && impl_->uri_->scheme() != "wss") {
    impl_->failed("WebSocket URL must use ws:// or wss://");
    return;
  }
  const auto breaksLine = [](const std::string& text) {
    return text.find_first_of("\r\n") != std::string::npos;
  };
  for (const auto& [name, value] : impl_->headers_) {
    if (breaksLine(name) || breaksLine(value)) {
      impl_->failed("A WebSocket header contains a line break");
      return;
    }
  }
  for (const auto& protocol : impl_->protocols_) {
    if (breaksLine(protocol)) {
      impl_->failed("A WebSocket protocol contains a line break");
      return;
    }
  }

  Impl::registerLive(impl_);
  impl_->post([](Impl& impl) { impl.open(); });
  static std::atomic<int32_t> threadCount{0};
  std::thread([impl = impl_, id = threadCount++]() {
    folly::setThreadName("WebSocket" + std::to_string(id));
    try {
      impl->ioContext_.run();
    } catch (const std::exception& error) {
      if (!impl->isDetached()) {
        LOG(ERROR) << "[gpui-ws] " << error.what();
      }
    }
  }).detach();
}

void WebSocketClient::close(const std::string& reason) {
  close(1000, reason);
}

void WebSocketClient::close(uint16_t code, const std::string& reason) {
  impl_->acceptingSends_.store(false, std::memory_order_release);
  impl_->post([code, reason](Impl& impl) { impl.startClose(code, reason); });
}

void WebSocketClient::send(const std::string& message) {
  if (!impl_->acceptingSends_.load(std::memory_order_acquire)) {
    return;
  }
  impl_->send(std::make_shared<OutgoingMessage>(message, false));
}

void WebSocketClient::sendBinary(const std::string& bytes) {
  if (!impl_->acceptingSends_.load(std::memory_order_acquire)) {
    return;
  }
  impl_->send(std::make_shared<OutgoingMessage>(bytes, true));
}

void WebSocketClient::ping() {
  impl_->post([](Impl& impl) {
    if (!impl.isOpen_ || impl.isClosing_ || impl.isClosed_ || impl.isPinging_) {
      return;
    }
    impl.isPinging_ = true;
    impl.withSocket([self = impl.shared_from_this()](auto& socket) {
      socket.async_ping({}, [self](boost::beast::error_code ec) {
        self->isPinging_ = false;
        if (ec && !self->isClosing_ && !self->isDetached()) {
          LOG(ERROR) << "Error pinging websocket: " << ec.message();
        }
      });
    });
  });
}

void WebSocketClient::Impl::send(std::shared_ptr<OutgoingMessage> message) {
  post([message = std::move(message)](Impl& impl) {
    if (!impl.isClosing_ && !impl.isClosed_) {
      impl.messagesOut_.push_back(message);
      impl.write();
    }
  });
}

void WebSocketClient::Impl::open() {
  if (isClosing_ || isClosed_) {
    return;
  }
  deadline_.expires_after(timeouts_.connect);
  deadline_.async_wait([weak = weak_from_this()](boost::system::error_code ec) {
    if (auto self = weak.lock(); self && !ec && !self->isOpen_) {
      self->failed("The connection timed out");
    }
  });

  const bool secure = uri_->scheme() == "wss";
  const auto hostname = uri_->hostname();
  if (secure) {
    try {
      tlsContext_.set_default_verify_paths();
    } catch (const std::exception& error) {
      if (!isDetached()) {
        LOG(WARNING) << "[gpui-ws] OpenSSL default trust paths unavailable: "
                     << error.what();
      }
    }
    tlsContext_.set_verify_mode(boost::asio::ssl::verify_peer);
#if defined(_WIN32)
    loadWindowsSystemRoots(tlsContext_);
#endif
    ws_.emplace(std::in_place_type<TlsWebSocket>, ioContext_, tlsContext_);
    auto& tls = std::get<TlsWebSocket>(*ws_);
    tls.next_layer().set_verify_callback(
        [hostname](
            bool preverified, boost::asio::ssl::verify_context& verifyContext) {
          if (boost::asio::ssl::host_name_verification(hostname)(
                  preverified, verifyContext)) {
            return true;
          }
#if defined(__APPLE__)
          return verifyWithMacSystemTrust(
              hostname, verifyContext.native_handle());
#else
          return false;
#endif
        });
    if (SSL_set_tlsext_host_name(
            tls.next_layer().native_handle(), hostname.c_str()) != 1) {
      failed("Could not configure TLS server name");
      return;
    }
  } else {
    ws_.emplace(std::in_place_type<PlainWebSocket>, ioContext_);
  }

  withSocket([](auto& socket) {
    socket.read_message_max(kMaxWebSocketMessageBytes);
  });

  const auto port = uri_->port() == 0 ? (secure ? 443 : 80) : uri_->port();
  resolver_.async_resolve(
      hostname,
      std::to_string(port),
      [self = shared_from_this()](
          boost::system::error_code ec,
          const boost::asio::ip::tcp::resolver::results_type& results) {
        if (self->isClosing_ || self->isClosed_) {
          return;
        }
        if (ec) {
          self->failed("Failed to resolve host: " + ec.message());
          return;
        }
        self->withSocket([&](auto& socket) {
          boost::asio::async_connect(
              boost::beast::get_lowest_layer(socket),
              results,
              [self](boost::system::error_code connectError, const auto&) {
                if (self->isClosing_ || self->isClosed_) {
                  return;
                }
                if (connectError) {
                  self->failed("Failed to connect: " + connectError.message());
                  return;
                }
                self->withSocket([self](auto& connectedSocket) {
                  boost::system::error_code ignored;
                  auto& tcpSocket =
                      boost::beast::get_lowest_layer(connectedSocket);
                  tcpSocket.set_option(
                      boost::asio::socket_base::keep_alive(true), ignored);
                  tcpSocket.set_option(
                      boost::asio::ip::tcp::no_delay(true), ignored);
                  boost::asio::ip::tcp::no_delay noDelay(false);
                  boost::system::error_code readEc;
                  tcpSocket.get_option(noDelay, readEc);
                  self->tcpNoDelay_.store(
                      readEc ? -1 : (noDelay.value() ? 1 : 0),
                      std::memory_order_release);
                  boost::system::error_code localEpEc;
                  const auto localEp = tcpSocket.local_endpoint(localEpEc);
                  if (!localEpEc && !localEp.address().is_unspecified()) {
                    self->localEndpointAddress_ =
                        fromBoostAddress(localEp.address());
                  }
                });
                if (!std::holds_alternative<TlsWebSocket>(*self->ws_)) {
                  self->handshake();
                  return;
                }
                std::get<TlsWebSocket>(*self->ws_)
                    .next_layer()
                    .async_handshake(
                        boost::asio::ssl::stream_base::client,
                        [self](boost::system::error_code tlsError) {
                          if (self->isClosing_ || self->isClosed_) {
                            return;
                          }
                          if (tlsError) {
                            self->failed(
                                "TLS handshake failed: " + tlsError.message());
                            return;
                          }
                          self->handshake();
                        });
              });
        });
      });
}

void WebSocketClient::Impl::handshake() {
  // https://datatracker.ietf.org/doc/html/rfc6455#section-3: the resource name
  // is the path, or "/" without one, and the query.
  const auto resourceName = (uri_->path().empty() ? "/" : uri_->path()) +
      (uri_->query().empty() ? "" : "?" + uri_->query());
  const auto host = uri_->port() == 0
      ? uri_->host()
      : uri_->host() + ":" + std::to_string(uri_->port());
  withSocket([&, self = shared_from_this()](auto& socket) {
    // Capture headers/protocols by value rather than `self`: the stream stores
    // its decorator for its lifetime, so capturing `shared_ptr<Impl>` here
    // would form a reference cycle (`Impl -> ws_ -> decorator -> Impl`) and
    // leak every socket's `io_context` file descriptors.
    socket.set_option(boost::beast::websocket::stream_base::decorator(
        [headers = headers_, protocols = protocols_](
            boost::beast::websocket::request_type& request) {
          for (const auto& [name, value] : headers) {
            request.set(name, value);
          }
          std::string joined;
          for (const auto& protocol : protocols) {
            joined += (joined.empty() ? "" : ", ") + protocol;
          }
          if (!joined.empty()) {
            request.set(
                boost::beast::http::field::sec_websocket_protocol, joined);
          }
        }));
    socket.async_handshake(
        response_,
        host,
        resourceName,
        [self](boost::system::error_code ec) { self->opened(ec); });
  });
}

void WebSocketClient::Impl::opened(boost::system::error_code ec) {
  if (isClosing_ || isClosed_) {
    return;
  }
  if (ec) {
    failed("Failed to handshake: " + ec.message());
    return;
  }
  isOpen_ = true;
  deadline_.cancel();
  const auto chosen =
      response_[boost::beast::http::field::sec_websocket_protocol];
  {
    std::lock_guard<std::recursive_mutex> lock(callbacksMutex_);
    protocol_ = std::string(chosen.data(), chosen.size());
  }
  notify(onConnectCallback_, true, std::string("Connected"));
  if (isClosing_ || isClosed_ || isDetached()) {
    return;
  }
  listen();
  write();
}

void WebSocketClient::Impl::failed(const std::string& error) {
  if (isClosing_ || isClosed_) {
    return;
  }
  isClosing_ = true;
  if (!isDetached()) {
    LOG(WARNING) << "WebSocket " << (uri_ ? uri_->host() : "")
                 << " did not connect: " << error;
  }
  shutDown();
  notify(onConnectCallback_, false, error);
}

void WebSocketClient::Impl::listen() {
  if (isClosed_ || isDetached()) {
    return;
  }
  withSocket([self = shared_from_this()](auto& socket) {
    socket.async_read(
        self->buffer_,
        [self, &socket](boost::beast::error_code ec, std::size_t /*size*/) {
          if (ec) {
            const bool cleanTlsTruncated =
                ec == boost::asio::ssl::error::stream_truncated &&
                socket.reason().code !=
                    boost::beast::websocket::close_code::none;
            if (ec == boost::beast::websocket::error::closed ||
                cleanTlsTruncated) {
              const auto& reason = socket.reason();
              self->closed(
                  static_cast<uint16_t>(reason.code),
                  std::string(reason.reason.data(), reason.reason.size()));
            } else if (!self->isClosing_) {
              if (!self->isDetached()) {
                LOG(ERROR) << "Error reading from websocket: " << ec.message();
              }
              self->closed(1006, ec.message());
            }
            return;
          }
          const std::string message =
              boost::beast::buffers_to_string(self->buffer_.data());
          const bool isBinary = !socket.got_text();
          self->buffer_.consume(self->buffer_.size());
          if (!self->isClosing_ && !self->isClosed_) {
            self->notify(self->onMessageCallback_, message);
            self->notify(self->onMessageFrameCallback_, message, isBinary);
          }
          if (!self->isClosing_ && !self->isClosed_ && !self->isDetached()) {
            self->listen();
          }
        });
  });
}

void WebSocketClient::Impl::write() {
  // Beast allows one write in flight per stream.
  if (!isOpen_ || isClosed_ || isWriting_) {
    return;
  }
  if (messagesOut_.empty()) {
    if (isClosing_) {
      sendClose();
    }
    return;
  }
  isWriting_ = true;
  const auto message = messagesOut_.front();
  messagesOut_.pop_front();
  withSocket([self = shared_from_this(), message](auto& socket) {
    socket.binary(message->binary);
    socket.async_write(
        boost::asio::buffer(message->data),
        [self, message](boost::beast::error_code ec, std::size_t /*size*/) {
          self->isWriting_ = false;
          if (ec) {
            if (!self->isClosing_ && !self->isDetached()) {
              LOG(ERROR) << "Error writing to websocket: " << ec.message();
            }
            self->closed(1006, ec.message());
            return;
          }
          self->write();
        });
  });
}

void WebSocketClient::Impl::startClose(
    uint16_t code,
    const std::string& reason) {
  if (isClosing_ || isClosed_) {
    return;
  }
  isClosing_ = true;
  closeCode_ = code;
  closeReason_ = reason;
  if (!isOpen_) {
    closed(1006, reason);
    return;
  }
  deadline_.expires_after(timeouts_.close);
  deadline_.async_wait([weak = weak_from_this()](boost::system::error_code ec) {
    if (auto self = weak.lock(); self && !ec) {
      self->closed(1006, "The server did not answer the close");
    }
  });
  // What was sent before the close goes first.
  if (!isWriting_) {
    write();
  }
}

void WebSocketClient::Impl::sendClose() {
  if (isClosed_ || isCloseSent_) {
    return;
  }
  isCloseSent_ = true;
  boost::beast::websocket::close_reason reason;
  reason.code = static_cast<boost::beast::websocket::close_code>(closeCode_);
  reason.reason = truncateCloseReason(closeReason_);
  withSocket([self = shared_from_this(), &reason](auto& socket) {
    socket.async_close(reason, [self, &socket](boost::beast::error_code ec) {
      const bool cleanTlsTruncated =
          ec == boost::asio::ssl::error::stream_truncated &&
          socket.reason().code != boost::beast::websocket::close_code::none;
      self->closed(
          (!ec || cleanTlsTruncated) ? self->closeCode_ : 1006,
          self->closeReason_);
    });
  });
}

void WebSocketClient::Impl::abort() {
  isClosing_ = true;
  shutDown();
}

void WebSocketClient::Impl::abortWithReason(const std::string& reason) {
  if (!isOpen_) {
    failed(reason);
  } else {
    closed(1006, reason);
  }
}

void WebSocketClient::Impl::closed(uint16_t code, const std::string& reason) {
  if (isClosed_) {
    return;
  }
  isClosing_ = true;
  shutDown();
  notify(onClosedFrameCallback_, code, reason);
  notify(onClosedCallback_, reason);
}

// Ends what is pending, after which the I/O thread has nothing left to run.
void WebSocketClient::Impl::shutDown() {
  isClosed_ = true;
  acceptingSends_.store(false, std::memory_order_release);
  Impl::unregisterLive(this);
  deadline_.cancel();
  resolver_.cancel();
  if (ws_) {
    withSocket([](auto& socket) {
      boost::system::error_code ignored;
      boost::beast::get_lowest_layer(socket).close(ignored);
    });
  }
  messagesOut_.clear();
}

void WebSocketClient::Impl::handleNetworkChange(
    const std::set<IpAddress>& normalizedLiveAddresses) {
  if (isClosing_ || isClosed_ || isDetached()) {
    return;
  }
  if (!localEndpointAddress_.has_value()) {
    const std::string hostname = uri_ ? uri_->hostname() : std::string{};
    if (!classifyLoopbackHostname(hostname)) {
      abortWithReason("Network changed");
    }
    return;
  }
  if (classifyLoopbackAddress(*localEndpointAddress_)) {
    return;
  }
  if (normalizedLiveAddresses.contains(*localEndpointAddress_)) {
    return;
  }
  abortWithReason("Network changed");
}

void WebSocketClient::Impl::handleSystemSleep() {
  if (isClosing_ || isClosed_ || isDetached()) {
    return;
  }
  const bool loopback = localEndpointAddress_.has_value()
      ? classifyLoopbackAddress(*localEndpointAddress_)
      : classifyLoopbackHostname(uri_ ? uri_->hostname() : std::string{});
  if (loopback) {
    return;
  }
  abortWithReason("System suspended");
}

void WebSocketClientTestAccess::setLoopbackOverrides(
    LoopbackAddressFn isLoopbackAddr,
    LoopbackHostnameFn isLoopbackHost) {
  auto& overrides = loopbackPolicyOverrides();
  std::lock_guard<std::mutex> lock(overrides.mutex);
  overrides.isLoopbackAddr = std::move(isLoopbackAddr);
  overrides.isLoopbackHost = std::move(isLoopbackHost);
}

void WebSocketClientTestAccess::clearLoopbackOverrides() {
  setLoopbackOverrides(nullptr, nullptr);
}

void WebSocketClientTestAccess::simulatePhaseAndHandleNetworkChange(
    WebSocketClient& client,
    const std::string& url,
    bool isOpen,
    std::optional<IpAddress> localEndpoint,
    WebSocketClient::OnConnectCallback onConnect,
    const std::set<IpAddress>& liveAddresses) {
  {
    std::lock_guard<std::recursive_mutex> lock(client.impl_->callbacksMutex_);
    client.impl_->onConnectCallback_ = std::move(onConnect);
  }
  client.impl_->uri_ = folly::Uri{url};
  client.impl_->isOpen_ = isOpen;
  client.impl_->localEndpointAddress_ = localEndpoint.has_value()
      ? std::optional<IpAddress>(normalizeIpAddress(*localEndpoint))
      : std::nullopt;
  std::set<IpAddress> normalized;
  for (const auto& addr : liveAddresses) {
    normalized.insert(normalizeIpAddress(addr));
  }
  client.impl_->handleNetworkChange(normalized);
}

void WebSocketClientTestAccess::simulatePhaseAndHandleSystemSleep(
    WebSocketClient& client,
    const std::string& url,
    bool isOpen,
    std::optional<IpAddress> localEndpoint,
    WebSocketClient::OnConnectCallback onConnect) {
  {
    std::lock_guard<std::recursive_mutex> lock(client.impl_->callbacksMutex_);
    client.impl_->onConnectCallback_ = std::move(onConnect);
  }
  client.impl_->uri_ = folly::Uri{url};
  client.impl_->isOpen_ = isOpen;
  client.impl_->localEndpointAddress_ = localEndpoint.has_value()
      ? std::optional<IpAddress>(normalizeIpAddress(*localEndpoint))
      : std::nullopt;
  client.impl_->handleSystemSleep();
}

WebSocketClientFactory getWebSocketClientFactory() {
  return []() { return std::make_unique<WebSocketClient>(); };
}

IpAddress normalizeIpAddress(const IpAddress& address) noexcept {
  IpAddress result;
  if (!address.isV6) {
    result.isV6 = false;
    std::memcpy(result.bytes.data(), address.bytes.data(), 4);
    result.scopeId = 0;
    return result;
  }

  // Collapse IPv4-mapped IPv6 (::ffff:a.b.c.d) to canonical IPv4 (a.b.c.d).
  bool isV4Mapped = true;
  for (size_t i = 0; i < 10; ++i) {
    if (address.bytes[i] != 0) {
      isV4Mapped = false;
      break;
    }
  }
  if (isV4Mapped && address.bytes[10] == 0xff && address.bytes[11] == 0xff) {
    result.isV6 = false;
    std::memcpy(result.bytes.data(), address.bytes.data() + 12, 4);
    result.scopeId = 0;
    return result;
  }

  result = address;
  // KAME (macOS/BSD) encodes the interface scope index in bytes 2..3 of
  // link-local IPv6 addresses (fe80::/10) with sin6_scope_id == 0. Standard
  // RFC 4291 link-local addresses keep bytes 2..7 zero, so decoding embedded
  // scope here is safe across platforms and testable everywhere.
  if (result.bytes[0] == 0xfe && (result.bytes[1] & 0xc0) == 0x80) {
    const uint32_t embeddedScope =
        (static_cast<uint32_t>(result.bytes[2]) << 8) |
        static_cast<uint32_t>(result.bytes[3]);
    if (embeddedScope != 0) {
      result.bytes[2] = 0;
      result.bytes[3] = 0;
      if (result.scopeId == 0) {
        result.scopeId = embeddedScope;
      }
    }
  }
  return result;
}

std::optional<IpAddress> parseIpAddress(std::string_view text) noexcept {
  if (text.empty()) {
    return std::nullopt;
  }
  if (text.size() >= 2 && text.front() == '[' && text.back() == ']') {
    text = text.substr(1, text.size() - 2);
  }
  if (text.empty()) {
    return std::nullopt;
  }
  boost::system::error_code ec;
  const auto addr = boost::asio::ip::make_address(std::string(text), ec);
  if (ec) {
    return std::nullopt;
  }
  return fromBoostAddress(addr);
}

bool isLoopbackAddress(const IpAddress& address) noexcept {
  const auto normalized = normalizeIpAddress(address);
  if (!normalized.isV6) {
    return normalized.bytes[0] == 127;
  }
  for (size_t i = 0; i < 15; ++i) {
    if (normalized.bytes[i] != 0) {
      return false;
    }
  }
  return normalized.bytes[15] == 1;
}

bool isLoopbackHostname(std::string_view hostname) noexcept {
  if (hostname.empty()) {
    return false;
  }
  if (hostname.size() >= 2 && hostname.front() == '[' &&
      hostname.back() == ']') {
    hostname = hostname.substr(1, hostname.size() - 2);
  }
  if (!hostname.empty() && hostname.back() == '.') {
    hostname.remove_suffix(1);
  }
  if (hostname.empty()) {
    return false;
  }
  std::string lower;
  lower.reserve(hostname.size());
  for (const unsigned char ch : hostname) {
    lower.push_back(static_cast<char>(std::tolower(ch)));
  }
  if (lower == "localhost" || lower.ends_with(".localhost")) {
    return true;
  }
  if (const auto parsed = parseIpAddress(lower)) {
    return isLoopbackAddress(*parsed);
  }
  return false;
}

void WebSocketClient::notifyNetworkChanged(
    const std::set<IpAddress>& liveAddresses) {
  auto normalized = std::make_shared<std::set<IpAddress>>();
  for (const auto& addr : liveAddresses) {
    normalized->insert(normalizeIpAddress(addr));
  }
  auto live = Impl::snapshotLive();
  for (const auto& impl : live) {
    impl->post([normalized](Impl& self) {
      self.handleNetworkChange(*normalized);
    });
  }
}

void WebSocketClient::notifySystemSleep() {
  auto live = Impl::snapshotLive();
  for (const auto& impl : live) {
    impl->post([](Impl& self) { self.handleSystemSleep(); });
  }
}

} // namespace facebook::react
