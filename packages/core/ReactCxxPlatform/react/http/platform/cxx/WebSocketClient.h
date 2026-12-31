/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

#pragma once

#include <react/http/IWebSocketClient.h>
#include <chrono>
#include <memory>
#include <optional>
#include <string>
#include <utility>
#include <vector>

namespace facebook::react {

class WebSocketClient : public IWebSocketClient {
 public:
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

 private:
  struct Impl;

  // Shared with the detached I/O thread, which can outlive the client while a
  // connection closes or aborts.
  const std::shared_ptr<Impl> impl_;
};

} // namespace facebook::react
