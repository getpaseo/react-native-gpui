/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

#pragma once

#include <react/http/platform/cxx/WebSocketClient.h>
#include <functional>
#include <optional>
#include <set>
#include <string>
#include <string_view>

namespace facebook::react {

// Internal test-only seam (friend of WebSocketClient). Production callers
// include only WebSocketClient.h and never depend on this header.
struct WebSocketClientTestAccess {
  using LoopbackAddressFn = std::function<bool(const IpAddress&)>;
  using LoopbackHostnameFn = std::function<bool(std::string_view)>;

  static void setLoopbackOverrides(
      LoopbackAddressFn isLoopbackAddr,
      LoopbackHostnameFn isLoopbackHost);
  static void clearLoopbackOverrides();

  static void simulatePhaseAndHandleNetworkChange(
      WebSocketClient& client,
      const std::string& url,
      bool isOpen,
      std::optional<IpAddress> localEndpoint,
      WebSocketClient::OnConnectCallback onConnect,
      const std::set<IpAddress>& liveAddresses);

  static void simulatePhaseAndHandleSystemSleep(
      WebSocketClient& client,
      const std::string& url,
      bool isOpen,
      std::optional<IpAddress> localEndpoint,
      WebSocketClient::OnConnectCallback onConnect);
};

class ScopedWebSocketLoopbackOverride {
 public:
  ScopedWebSocketLoopbackOverride(
      WebSocketClientTestAccess::LoopbackAddressFn isLoopbackAddr,
      WebSocketClientTestAccess::LoopbackHostnameFn isLoopbackHost = nullptr) {
    WebSocketClientTestAccess::setLoopbackOverrides(
        std::move(isLoopbackAddr), std::move(isLoopbackHost));
  }
  ~ScopedWebSocketLoopbackOverride() {
    WebSocketClientTestAccess::clearLoopbackOverrides();
  }
  ScopedWebSocketLoopbackOverride(const ScopedWebSocketLoopbackOverride&) =
      delete;
  ScopedWebSocketLoopbackOverride& operator=(
      const ScopedWebSocketLoopbackOverride&) = delete;
};

} // namespace facebook::react
