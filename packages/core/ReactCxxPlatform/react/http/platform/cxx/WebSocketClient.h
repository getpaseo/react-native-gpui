/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

#pragma once

#include <react/http/IWebSocketClient.h>
#include <array>
#include <chrono>
#include <compare>
#include <cstdint>
#include <functional>
#include <memory>
#include <optional>
#include <set>
#include <string>
#include <string_view>
#include <utility>
#include <vector>

namespace facebook::react {

struct IpAddress {
  bool isV6{false};
  std::array<uint8_t, 16> bytes{};
  uint32_t scopeId{0};

  auto operator<=>(const IpAddress &) const = default;
};

// Normalizes IPv4-mapped IPv6 (::ffff:a.b.c.d -> a.b.c.d) and platform
// link-local scope encodings into a canonical comparable form.
IpAddress normalizeIpAddress(const IpAddress &address) noexcept;
std::optional<IpAddress> parseIpAddress(std::string_view text) noexcept;
bool isLoopbackAddress(const IpAddress &address) noexcept;
bool isLoopbackHostname(std::string_view hostname) noexcept;

class WebSocketClient : public IWebSocketClient {
 public:
  using LoopbackAddressPredicate = std::function<bool(const IpAddress &)>;
  using LoopbackHostnamePredicate = std::function<bool(std::string_view)>;

  struct Timeouts {
    std::chrono::milliseconds connect{std::chrono::seconds{30}};
    std::chrono::milliseconds close{std::chrono::seconds{3}};
  };

  WebSocketClient() noexcept;
  explicit WebSocketClient(Timeouts timeouts) noexcept;
  ~WebSocketClient() override;
  WebSocketClient(WebSocketClient &other) = delete;
  WebSocketClient &operator=(WebSocketClient &other) = delete;
  WebSocketClient(WebSocketClient &&other) = delete;
  WebSocketClient &operator=(WebSocketClient &&other) = delete;

  void setOnClosedCallback(OnClosedCallback &&callback) noexcept override;

  void setOnMessageCallback(OnMessageCallback &&callback) noexcept override;
  void setOnMessageFrameCallback(OnMessageFrameCallback &&callback) noexcept override;
  void setOnClosedFrameCallback(OnClosedFrameCallback &&callback) noexcept override;

  void setHandshake(
      std::vector<std::pair<std::string, std::string>> headers,
      std::vector<std::string> protocols) override;
  std::string protocol() const override;

  void connect(const std::string &url, OnConnectCallback &&onConnectCallback = nullptr) override;

  void close(const std::string &reason) override;
  void close(uint16_t code, const std::string &reason) override;

  void send(const std::string &message) override;
  void sendBinary(const std::string &bytes) override;

  void ping() override;

  // Reports the connected socket's kernel TCP_NODELAY option, or std::nullopt
  // before connect or if reading the option failed.
  std::optional<bool> tcpNoDelay() const noexcept;

  // Evaluates every live socket on its own io_context thread against
  // `liveAddresses`. Non-loopback sockets whose local endpoint is absent from
  // `liveAddresses` (or that have no local endpoint yet) abort with
  // "Network changed" (`failed` if not yet open, `closed(1006, ...)` if open).
  static void notifyNetworkChanged(
      const std::set<IpAddress> &liveAddresses,
      LoopbackAddressPredicate isLoopbackAddr = nullptr,
      LoopbackHostnamePredicate isLoopbackHost = nullptr);

  // Aborts every live non-loopback socket on its own io_context thread with
  // "System suspended" (`failed` if not yet open, `closed(1006, ...)` if open).
  static void notifySystemSleep(
      LoopbackAddressPredicate isLoopbackAddr = nullptr,
      LoopbackHostnamePredicate isLoopbackHost = nullptr);

 private:
  struct Impl;

  // Shared with the detached I/O thread, which can outlive the client while a
  // connection closes or aborts.
  const std::shared_ptr<Impl> impl_;
};

} // namespace facebook::react
