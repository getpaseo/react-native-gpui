#pragma once

#include <jsi/jsi.h>

#include <memory>

namespace rngpui::v8engine {

// Creates a JSI runtime backed by a fresh V8 isolate and context. Call it on
// the thread that will run JavaScript so V8 takes its initial stack limit from
// it; subsequent accesses enter `v8::Locker` and dispose the isolate cleanly on
// teardown regardless of thread.
std::unique_ptr<facebook::jsi::Runtime> makeV8Runtime();

// The V8 version string, for `Platform.constants.jsEngine.version`.
const char* v8Version();

} // namespace rngpui::v8engine
