// ReactHost's constructor throws unless an HttpClientFactory is in the
// ContextContainer.
#pragma once

#include <react/http/IHttpClient.h>
#include <cstdint>
#include <optional>
#include <string>
#include <string_view>

namespace rngpui {
facebook::react::HttpClientFactory gpui_http_client_factory();
bool gpui_http_client_clear_cookies();
std::optional<std::string> decodeBase64(std::string_view input);
extern "C" uint64_t rn_gpui_http_requests_in_flight() noexcept;
extern "C" uint64_t rn_gpui_http_requests_not_ignored(
    const char* newline_separated_patterns) noexcept;

} // namespace rngpui
