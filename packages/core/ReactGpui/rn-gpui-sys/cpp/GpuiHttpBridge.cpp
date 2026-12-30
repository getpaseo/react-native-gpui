#include "GpuiHttpBridge.h"

#include <react/http/IHttpClient.h>

// The completion callback's declaration, exactly as cxx emits it.
//
// Hand-writing it is what broke the Windows build: this file has to declare
// `rngpui::rn_gpui_http_complete` so the call below links, and a hand-written
// version without `noexcept` is a different function when MSVC sees both in one
// unity translation unit — C2382. macOS and Linux compile this file alone and
// never met the generated declaration, so only Windows refused.
#include "rn-gpui-sys/src/lib.rs.h" // rn_gpui_http_complete

#include <map>
#include <memory>
#include <mutex>
#include <string>

#include "GpuiHttpClient.h"

namespace rngpui {

namespace {

/// The HTTP interface lives under `facebook::react`, like the rest of the C++
/// runtime; the alias keeps the body readable.
namespace http = facebook::react::http;
using facebook::react::IHttpClient;

/// One response, assembled from the client's callbacks.
struct HttpBridgeResult {
  int status{0};
  http::Headers headers;
  std::string body;
};

/// The handle a cancelled request is found by.
struct HttpBridgeInFlight {
  std::mutex mutex;
  bool cancelled{false};
  bool completed{false};
  std::unique_ptr<http::IRequestToken> token;
};

struct HttpBridgeRegistry {
  std::mutex mutex;
  std::map<std::uint64_t, std::shared_ptr<HttpBridgeInFlight>> requests;
};

// Immortal singleton: `onResponseComplete` runs on the detached `CURLM` thread
// and may outlive normal C++ static destructors at exit.
HttpBridgeRegistry& bridgeRegistry() {
  static auto* registry = new HttpBridgeRegistry();
  return *registry;
}

/// "name: value" lines, newline separated. One string rather than a cxx struct:
/// header maps are small and this crosses the boundary rarely.
http::Headers parseHeaders(const std::string& text) {
  http::Headers headers;
  std::size_t start = 0;
  while (start <= text.size() && !text.empty()) {
    const auto end = text.find('\n', start);
    const auto line = text.substr(
        start, end == std::string::npos ? std::string::npos : end - start);
    const auto colon = line.find(':');
    if (colon != std::string::npos) {
      std::string value = line.substr(colon + 1);
      while (!value.empty() &&
             (value.front() == ' ' || value.front() == '\t')) {
        value.erase(value.begin());
      }
      while (!value.empty() && (value.back() == '\r' || value.back() == ' ')) {
        value.pop_back();
      }
      // `Headers` is a vector of pairs, not a map: React Native preserves the
      // order the server sent, and a map would sort them.
      headers.emplace_back(line.substr(0, colon), std::move(value));
    }
    if (end == std::string::npos) {
      break;
    }
    start = end + 1;
  }
  return headers;
}

std::string serializeHeaders(const http::Headers& headers) {
  std::string text;
  for (const auto& [name, value] : headers) {
    if (!text.empty()) {
      text.push_back('\n');
    }
    text += name;
    text += ": ";
    text += value;
  }
  return text;
}

} // namespace

void rn_gpui_http_request(
    std::uint64_t request_id,
    ::rust::Str method,
    ::rust::Str url,
    ::rust::Str headers,
    ::rust::Str body) {
  auto state = std::make_shared<HttpBridgeInFlight>();
  {
    auto& registry = bridgeRegistry();
    std::lock_guard<std::mutex> lock(registry.mutex);
    registry.requests[request_id] = state;
  }

  const std::string methodText(method.data(), method.size());
  const std::string urlText(url.data(), url.size());
  const std::string headersText(headers.data(), headers.size());
  const std::string bodyText(body.data(), body.size());

  auto result = std::make_shared<HttpBridgeResult>();

  http::NetworkCallbacks callbacks;
  callbacks.onResponse = [result](
                             uint16_t code,
                             http::Headers responseHeaders,
                             std::string /*responseUrl*/) {
    result->status = code;
    result->headers = std::move(responseHeaders);
  };
  callbacks.onBody = [result](std::unique_ptr<folly::IOBuf> data) {
    if (!data) {
      return;
    }
    for (const auto& range : *data) {
      result->body.append(
          reinterpret_cast<const char*>(range.data()), range.size());
    }
  };
  callbacks.onResponseComplete = [request_id, state, result](
                                     std::string error, bool /*timeoutError*/) {
    {
      auto& registry = bridgeRegistry();
      std::lock_guard<std::mutex> lock(registry.mutex);
      registry.requests.erase(request_id);
    }
    bool wasCancelled = false;
    std::unique_ptr<http::IRequestToken> tokenToDrop;
    {
      std::lock_guard<std::mutex> lock(state->mutex);
      wasCancelled = state->cancelled;
      state->completed = true;
      tokenToDrop = std::move(state->token);
    }
    tokenToDrop.reset();
    if (wasCancelled) {
      return;
    }
    const auto serialized = serializeHeaders(result->headers);
    // `rust::Slice` for the body: it is raw response bytes, and an image
    // response is not UTF-8.
    rn_gpui_http_complete(
        request_id,
        result->status,
        ::rust::Str(serialized.data(), serialized.size()),
        ::rust::Slice<const std::uint8_t>(
            reinterpret_cast<const std::uint8_t*>(result->body.data()),
            result->body.size()),
        ::rust::Str(error.data(), error.size()));
  };

  // An empty string body still sets CURLOPT_POSTFIELDS, which turns a GET into
  // a POST.
  http::Body requestBody;
  if (!bodyText.empty()) {
    requestBody.string = bodyText;
  }

  auto client = gpui_http_client_factory()();
  auto token = client->sendRequest(
      std::move(callbacks),
      methodText,
      urlText,
      parseHeaders(headersText),
      std::move(requestBody));

  bool cancelNow = false;
  {
    std::lock_guard<std::mutex> lock(state->mutex);
    if (state->completed) {
      // Already finished on the multi thread; let `token` drop outside lock.
    } else if (state->cancelled) {
      cancelNow = true;
    } else {
      state->token = std::move(token);
    }
  }
  if (cancelNow && token) {
    token->cancel();
  }
}

void rn_gpui_http_request_cancel(std::uint64_t request_id) {
  std::shared_ptr<HttpBridgeInFlight> state;
  {
    auto& registry = bridgeRegistry();
    std::lock_guard<std::mutex> lock(registry.mutex);
    const auto it = registry.requests.find(request_id);
    if (it != registry.requests.end()) {
      state = it->second;
      registry.requests.erase(it);
    }
  }
  if (!state) {
    return;
  }
  std::unique_ptr<http::IRequestToken> token;
  {
    std::lock_guard<std::mutex> lock(state->mutex);
    state->cancelled = true;
    token = std::move(state->token);
  }
  if (token) {
    token->cancel();
  }
}

} // namespace rngpui
