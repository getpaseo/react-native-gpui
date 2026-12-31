/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

#pragma once

#include <array>
#include <cstdint>
#include <optional>
#include <string>
#include <string_view>

namespace facebook::react {

namespace detail {

constexpr uint8_t kBase64Invalid = 0xff;

constexpr std::array<uint8_t, 256> makeBase64DecodeTable() {
  std::array<uint8_t, 256> table{};
  for (auto& entry : table) {
    entry = kBase64Invalid;
  }
  for (uint8_t i = 0; i < 26; ++i) {
    table[static_cast<unsigned char>('A' + i)] = i;
    table[static_cast<unsigned char>('a' + i)] = static_cast<uint8_t>(26 + i);
  }
  for (uint8_t i = 0; i < 10; ++i) {
    table[static_cast<unsigned char>('0' + i)] = static_cast<uint8_t>(52 + i);
  }
  table[static_cast<unsigned char>('+')] = 62;
  table[static_cast<unsigned char>('/')] = 63;
  return table;
}

constexpr auto kBase64DecodeTable = makeBase64DecodeTable();

} // namespace detail

// Decodes standard base64, stopping at '=' and skipping any non-alphabet byte
// (matching WebSocketModule::sendBinary).
inline std::string base64DecodeLenient(std::string_view input) {
  std::string decoded;
  decoded.reserve(input.size() * 3 / 4);
  uint32_t value = 0;
  int bits = -8;
  for (unsigned char ch : input) {
    if (ch == '=') {
      break;
    }
    const uint8_t index = detail::kBase64DecodeTable[ch];
    if (index == detail::kBase64Invalid) {
      continue;
    }
    value = (value << 6) | static_cast<uint32_t>(index);
    bits += 6;
    if (bits >= 0) {
      decoded.push_back(static_cast<char>((value >> bits) & 0xff));
      bits -= 8;
    }
  }
  return decoded;
}

// Decodes standard base64, stopping at '=', skipping ASCII whitespace
// (' ', '\r', '\n', '\t'), and returning std::nullopt on any other
// non-alphabet byte (matching GpuiHttpClient base64 request bodies).
inline std::optional<std::string> base64DecodeStrict(std::string_view input) {
  std::string decoded;
  decoded.reserve(input.size() * 3 / 4);
  uint32_t value = 0;
  int bits = -8;
  for (unsigned char ch : input) {
    if (ch == '=') {
      break;
    }
    if (ch == ' ' || ch == '\r' || ch == '\n' || ch == '\t') {
      continue;
    }
    const uint8_t index = detail::kBase64DecodeTable[ch];
    if (index == detail::kBase64Invalid) {
      return std::nullopt;
    }
    value = (value << 6) | static_cast<uint32_t>(index);
    bits += 6;
    if (bits >= 0) {
      decoded.push_back(static_cast<char>((value >> bits) & 0xff));
      bits -= 8;
    }
  }
  return decoded;
}

} // namespace facebook::react
