#pragma once

#include <jsi/jsi.h>

#include <memory>

namespace rngpui::v8engine {

// Creates a JSI runtime backed by a fresh V8 isolate and context. Call it on
// the thread that will run JavaScript: the isolate stays entered on that
// thread for the runtime's lifetime, and V8 takes its stack limit from it.
std::unique_ptr<facebook::jsi::Runtime> makeV8Runtime();

// The V8 version string, for `Platform.constants.jsEngine.version`.
const char* v8Version();

} // namespace rngpui::v8engine
