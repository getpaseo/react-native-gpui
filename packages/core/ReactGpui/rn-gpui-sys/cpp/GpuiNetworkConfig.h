// The proxy and DNS settings the HTTP client applies to each request.
#pragma once

#include <cstdint>
#include <string>
#include "rust/cxx.h"

namespace rngpui {

// Replaces the settings. `mode` is "system", "direct" or "fixed"; `rules` is a
// proxy URL or Chromium proxy rules and `bypass` a Chromium bypass list, both
// read only in "fixed" mode; `doh` is a list of DNS-over-HTTPS URLs, one per
// line, empty for the system resolver. Returns an error message, or an empty
// string.
rust::String rn_gpui_network_configure(
    rust::Str mode,
    rust::Str rules,
    rust::Str bypass,
    rust::Str doh);

// Trusts the certificates in the PEM file at `path` in place of the built-in
// ones, for the servers of new requests and for DNS-over-HTTPS servers. Only a
// test build calls it.
void rn_gpui_network_set_ca_file(rust::Str path);

// The proxy a request to `url` goes through, as "DIRECT" or the proxy's URL.
rust::String rn_gpui_network_proxy_for(rust::Str url);

} // namespace rngpui
