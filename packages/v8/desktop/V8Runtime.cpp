// A JSI runtime over V8. Proof of concept: enough of JSI for React Native's
// bridgeless runtime; no inspector, no Node-API, no serialization.

#include "V8Runtime.h"

#include <libplatform/libplatform.h>
#include <v8.h>

#include <atomic>
#include <cstdio>
#include <cstring>
#include <mutex>
#include <thread>
#include <string>
#include <vector>

namespace jsi = facebook::jsi;

namespace rngpui::v8engine {
namespace {

// V8 adds these to the start of its embedder tag ranges, which are small
// (15 embedder data tags), so they are offsets, not arbitrary constants.
constexpr v8::EmbedderDataTypeTag kHostObjectTag = 1;
constexpr v8::ExternalPointerTypeTag kExternalTag = 1;
// Marks an object made from the host-object template.
int kHostObjectMarker;

v8::Platform* platform() {
  static std::unique_ptr<v8::Platform> instance;
  static std::once_flag once;
  std::call_once(once, [] {
    if (const char* flags = std::getenv("RN_GPUI_V8_FLAGS")) {
      v8::V8::SetFlagsFromString(flags);
    }
    instance = v8::platform::NewDefaultPlatform();
    v8::V8::InitializePlatform(instance.get());
    v8::V8::Initialize();
  });
  return instance.get();
}

class V8Runtime;

struct V8PointerValue;

// React Native releases JSI values on other threads, for example a callback
// held by a native module. Hermes allows that; V8's handles may only be freed
// on the thread that owns the isolate. Values released elsewhere wait here
// until the JS thread frees them. Never freed: values can outlive the runtime.
struct ReleaseQueue {
  std::thread::id jsThread = std::this_thread::get_id();
  std::mutex mutex;
  std::vector<V8PointerValue*> pending;
  std::atomic<bool> hasPending{false};
  std::atomic<bool> reported{false};
};

struct V8PointerValue final : jsi::Runtime::PointerValue {
  V8PointerValue(v8::Isolate* isolate, ReleaseQueue* releases, v8::Local<v8::Value> value)
      : isolate(isolate), releases(releases), value(isolate, value) {}
  void invalidate() noexcept override {
    if (std::this_thread::get_id() == releases->jsThread) {
      delete this;
      return;
    }
    if (!releases->reported.exchange(true)) {
      std::fprintf(stderr, "[v8] a JSI value was released off the JS thread; deferring\n");
    }
    std::lock_guard<std::mutex> lock(releases->mutex);
    releases->pending.push_back(this);
    releases->hasPending.store(true, std::memory_order_release);
  }
  v8::Local<v8::Value> get() const {
    return value.Get(isolate);
  }
  v8::Isolate* isolate;
  ReleaseQueue* releases;
  v8::Global<v8::Value> value;
};

// Holds a buffer the engine reads as Latin-1 without copying it.
class BufferStringResource final
    : public v8::String::ExternalOneByteStringResource {
 public:
  explicit BufferStringResource(std::shared_ptr<const jsi::Buffer> buffer)
      : buffer_(std::move(buffer)) {}
  const char* data() const override {
    return reinterpret_cast<const char*>(buffer_->data());
  }
  size_t length() const override {
    return buffer_->size();
  }

 private:
  std::shared_ptr<const jsi::Buffer> buffer_;
};

struct PreparedScript final : jsi::PreparedJavaScript {
  std::shared_ptr<const jsi::Buffer> buffer;
  std::string sourceURL;
};

// Native data tied to a JS object's lifetime: freed after the object is
// collected, in V8's second-pass weak callback, so that destructors may run
// arbitrary code.
template <typename T>
struct Finalized {
  static void attach(v8::Isolate* isolate, v8::Local<v8::Object> object, T* data) {
    data->weak.Reset(isolate, object);
    data->weak.SetWeak(data, &firstPass, v8::WeakCallbackType::kParameter);
  }
  static void firstPass(const v8::WeakCallbackInfo<T>& info) {
    info.GetParameter()->weak.Reset();
    info.SetSecondPassCallback(&secondPass);
  }
  static void secondPass(const v8::WeakCallbackInfo<T>& info) {
    delete info.GetParameter();
  }
};

struct HostFunctionData {
  V8Runtime* runtime;
  jsi::HostFunctionType function;
  v8::Global<v8::Object> weak;
};

struct HostObjectData {
  V8Runtime* runtime;
  std::shared_ptr<jsi::HostObject> object;
  v8::Global<v8::Object> weak;
};

struct NativeStateData {
  std::shared_ptr<jsi::NativeState> state;
  v8::Global<v8::Object> weak;
};

class V8Runtime final : public jsi::Runtime {
 public:
  V8Runtime() {
    v8::Platform* p = platform();
    platform_ = p;
    allocator_.reset(v8::ArrayBuffer::Allocator::NewDefaultAllocator());
    v8::Isolate::CreateParams params;
    params.array_buffer_allocator = allocator_.get();
    isolate_ = v8::Isolate::New(params);
    isolate_->SetMicrotasksPolicy(v8::MicrotasksPolicy::kExplicit);
    isolate_->Enter();
    v8::HandleScope scope(isolate_);
    v8::Local<v8::Context> context = v8::Context::New(isolate_);
    context_.Reset(isolate_, context);
    context->Enter();
    hostFunctionKey_.Reset(
        isolate_,
        v8::Private::ForApi(
            isolate_, literal("rn_gpui.v8.hostFunction")));
    nativeStateKey_.Reset(
        isolate_,
        v8::Private::ForApi(isolate_, literal("rn_gpui.v8.nativeState")));
    v8::Local<v8::ObjectTemplate> hostObjectTemplate =
        v8::ObjectTemplate::New(isolate_);
    hostObjectTemplate->SetInternalFieldCount(2);
    hostObjectTemplate->SetHandler(v8::NamedPropertyHandlerConfiguration(
        &hostObjectGet, &hostObjectSet, &hostObjectQuery, nullptr,
        &hostObjectEnumerate));
    hostObjectTemplate->SetHandler(v8::IndexedPropertyHandlerConfiguration(
        &hostObjectGetIndex, &hostObjectSetIndex, &hostObjectQueryIndex));
    hostObjectTemplate_.Reset(isolate_, hostObjectTemplate);
  }

  // The isolate is left alive: React Native destroys the runtime off the JS
  // thread, where V8 cannot be entered without a Locker. A release app keeps
  // one runtime for its lifetime.
  ~V8Runtime() override = default;

  v8::Local<v8::Context> context() const {
    return context_.Get(isolate_);
  }

  v8::Local<v8::String> literal(const char* text) {
    return v8::String::NewFromUtf8(isolate_, text, v8::NewStringType::kInternalized)
        .ToLocalChecked();
  }

  // ---- conversions

  v8::Local<v8::Value> local(const jsi::Pointer& pointer) const {
    return static_cast<const V8PointerValue*>(getPointerValue(pointer))->get();
  }

  v8::Local<v8::Value> local(const jsi::Value& value) const {
    if (value.isUndefined()) return v8::Undefined(isolate_);
    if (value.isNull()) return v8::Null(isolate_);
    if (value.isBool()) return v8::Boolean::New(isolate_, value.getBool());
    if (value.isNumber()) return v8::Number::New(isolate_, value.getNumber());
    return static_cast<const V8PointerValue*>(getPointerValue(value))->get();
  }

  v8::Local<v8::Object> object(const jsi::Object& o) const {
    return local(o).As<v8::Object>();
  }

  V8PointerValue* pointer(v8::Local<v8::Value> value) {
    freeReleasedValues();
    return new V8PointerValue(isolate_, releases_, value);
  }

  void freeReleasedValues() {
    if (!releases_->hasPending.load(std::memory_order_acquire)) return;
    std::vector<V8PointerValue*> released;
    {
      std::lock_guard<std::mutex> lock(releases_->mutex);
      released.swap(releases_->pending);
      releases_->hasPending.store(false, std::memory_order_relaxed);
    }
    for (V8PointerValue* value : released) delete value;
  }

  jsi::Value toJsi(v8::Local<v8::Value> value) {
    if (value.IsEmpty() || value->IsUndefined()) return jsi::Value::undefined();
    if (value->IsNull()) return jsi::Value::null();
    if (value->IsBoolean()) return jsi::Value(value->IsTrue());
    if (value->IsNumber()) return jsi::Value(value.As<v8::Number>()->Value());
    if (value->IsString()) return make<jsi::String>(pointer(value));
    if (value->IsSymbol()) return make<jsi::Symbol>(pointer(value));
    if (value->IsBigInt()) return make<jsi::BigInt>(pointer(value));
    return make<jsi::Object>(pointer(value));
  }

  std::string utf8(v8::Local<v8::Value> value) {
    v8::Local<v8::String> s = value.As<v8::String>();
    size_t length = s->Utf8LengthV2(isolate_);
    std::string out(length, '\0');
    s->WriteUtf8V2(isolate_, out.data(), length,
                   v8::String::WriteFlags::kReplaceInvalidUtf8);
    return out;
  }

  [[noreturn]] void rethrow(v8::TryCatch& tc) {
    if (!tc.CanContinue() || tc.HasTerminated()) {
      throw jsi::JSINativeException("V8 execution was terminated");
    }
    v8::Local<v8::Value> exception = tc.Exception();
    tc.Reset();
    throw jsi::JSError(*this, toJsi(exception));
  }

  template <typename T>
  v8::Local<T> check(v8::MaybeLocal<T> maybe, v8::TryCatch& tc) {
    v8::Local<T> result;
    if (!maybe.ToLocal(&result) || tc.HasCaught()) rethrow(tc);
    return result;
  }

  void check(v8::Maybe<bool> maybe, v8::TryCatch& tc) {
    if (maybe.IsNothing() || tc.HasCaught()) rethrow(tc);
  }

  // Turns a C++ exception from host code into a JS exception. Called only
  // inside a V8 callback, where no C++ exception may escape.
  void throwIntoJs(std::exception_ptr error) {
    try {
      std::rethrow_exception(error);
    } catch (const jsi::JSError& e) {
      isolate_->ThrowException(local(e.value()));
    } catch (const std::exception& e) {
      std::string message = std::string("Exception in HostFunction: ") + e.what();
      isolate_->ThrowException(v8::Exception::Error(
          v8::String::NewFromUtf8(isolate_, message.c_str()).ToLocalChecked()));
    } catch (...) {
      isolate_->ThrowException(v8::Exception::Error(
          literal("Exception in HostFunction: <unknown>")));
    }
  }

  // ---- callbacks

  static void hostFunctionCallback(const v8::FunctionCallbackInfo<v8::Value>& info) {
    auto* data = static_cast<HostFunctionData*>(
        info.Data().As<v8::External>()->Value(kExternalTag));
    V8Runtime& rt = *data->runtime;
    v8::HandleScope scope(rt.isolate_);
    const int count = info.Length();
    jsi::Value stackArgs[8];
    std::vector<jsi::Value> heapArgs;
    jsi::Value* args = stackArgs;
    if (count > 8) {
      heapArgs.resize(count);
      args = heapArgs.data();
    }
    for (int i = 0; i < count; i++) args[i] = rt.toJsi(info[i]);
    jsi::Value thisValue = rt.toJsi(info.This());
    try {
      jsi::Value result = data->function(rt, thisValue, args, count);
      info.GetReturnValue().Set(rt.local(result));
    } catch (...) {
      rt.throwIntoJs(std::current_exception());
    }
  }

  static HostObjectData* hostObjectData(v8::Local<v8::Object> holder) {
    return static_cast<HostObjectData*>(
        holder->GetAlignedPointerFromInternalField(0, kHostObjectTag));
  }

  static v8::Intercepted hostObjectGetName(
      v8::Local<v8::Value> name,
      const v8::PropertyCallbackInfo<v8::Value>& info) {
    HostObjectData* data = hostObjectData(info.HolderV2());
    V8Runtime& rt = *data->runtime;
    v8::HandleScope scope(rt.isolate_);
    try {
      jsi::Value result = data->object->get(rt, make<jsi::PropNameID>(rt.pointer(name)));
      info.GetReturnValue().Set(rt.local(result));
    } catch (...) {
      rt.throwIntoJs(std::current_exception());
    }
    return v8::Intercepted::kYes;
  }

  static v8::Intercepted hostObjectSetName(
      v8::Local<v8::Value> name,
      v8::Local<v8::Value> value,
      const v8::PropertyCallbackInfo<void>& info) {
    HostObjectData* data = hostObjectData(info.HolderV2());
    V8Runtime& rt = *data->runtime;
    v8::HandleScope scope(rt.isolate_);
    try {
      data->object->set(rt, make<jsi::PropNameID>(rt.pointer(name)), rt.toJsi(value));
    } catch (...) {
      rt.throwIntoJs(std::current_exception());
    }
    return v8::Intercepted::kYes;
  }

  // V8 asks a prototype's interceptor for attributes when a property is set
  // on an object that inherits from a host object, and without a query
  // callback it calls the getter. React Native's TurboModule::get caches each
  // method by setting it on a plain object whose prototype is the module's
  // host object, so the getter would run again from inside itself, forever.
  // While the runtime is setting a property for C++ the host object reports
  // nothing, and the property lands on the receiver as it does on Hermes.
  static v8::Intercepted hostObjectQueryName(
      v8::Local<v8::Value> name,
      const v8::PropertyCallbackInfo<v8::Integer>& info) {
    HostObjectData* data = hostObjectData(info.HolderV2());
    V8Runtime& rt = *data->runtime;
    if (rt.settingDepth_ > 0) {
      return v8::Intercepted::kNo;
    }
    v8::HandleScope scope(rt.isolate_);
    try {
      jsi::Value result = data->object->get(rt, make<jsi::PropNameID>(rt.pointer(name)));
      if (result.isUndefined()) {
        return v8::Intercepted::kNo;
      }
      info.GetReturnValue().Set(static_cast<int32_t>(v8::None));
    } catch (...) {
      rt.throwIntoJs(std::current_exception());
    }
    return v8::Intercepted::kYes;
  }
  static v8::Intercepted hostObjectQuery(
      v8::Local<v8::Name> name,
      const v8::PropertyCallbackInfo<v8::Integer>& info) {
    return hostObjectQueryName(name, info);
  }
  static v8::Intercepted hostObjectQueryIndex(
      uint32_t index,
      const v8::PropertyCallbackInfo<v8::Integer>& info) {
    v8::Isolate* isolate = info.GetIsolate();
    v8::Local<v8::String> name =
        v8::Integer::NewFromUnsigned(isolate, index)
            ->ToString(isolate->GetCurrentContext())
            .ToLocalChecked();
    return hostObjectQueryName(name, info);
  }

  static v8::Intercepted hostObjectGet(
      v8::Local<v8::Name> name,
      const v8::PropertyCallbackInfo<v8::Value>& info) {
    return hostObjectGetName(name, info);
  }
  static v8::Intercepted hostObjectSet(
      v8::Local<v8::Name> name,
      v8::Local<v8::Value> value,
      const v8::PropertyCallbackInfo<void>& info) {
    return hostObjectSetName(name, value, info);
  }
  static v8::Intercepted hostObjectGetIndex(
      uint32_t index,
      const v8::PropertyCallbackInfo<v8::Value>& info) {
    v8::Isolate* isolate = info.GetIsolate();
    v8::Local<v8::String> name =
        v8::Integer::NewFromUnsigned(isolate, index)
            ->ToString(isolate->GetCurrentContext())
            .ToLocalChecked();
    return hostObjectGetName(name, info);
  }
  static v8::Intercepted hostObjectSetIndex(
      uint32_t index,
      v8::Local<v8::Value> value,
      const v8::PropertyCallbackInfo<void>& info) {
    v8::Isolate* isolate = info.GetIsolate();
    v8::Local<v8::String> name =
        v8::Integer::NewFromUnsigned(isolate, index)
            ->ToString(isolate->GetCurrentContext())
            .ToLocalChecked();
    return hostObjectSetName(name, value, info);
  }

  static void hostObjectEnumerate(const v8::PropertyCallbackInfo<v8::Array>& info) {
    HostObjectData* data = hostObjectData(info.HolderV2());
    V8Runtime& rt = *data->runtime;
    try {
      std::vector<jsi::PropNameID> names = data->object->getPropertyNames(rt);
      v8::Local<v8::Array> result = v8::Array::New(rt.isolate_, static_cast<int>(names.size()));
      v8::Local<v8::Context> context = rt.context();
      for (uint32_t i = 0; i < names.size(); i++) {
        result->Set(context, i, rt.local(names[i])).Check();
      }
      info.GetReturnValue().Set(result);
    } catch (...) {
      rt.throwIntoJs(std::current_exception());
    }
  }

  // ---- jsi::Runtime

  jsi::Value evaluateJavaScript(
      const std::shared_ptr<const jsi::Buffer>& buffer,
      const std::string& sourceURL) override {
    v8::HandleScope scope(isolate_);
    v8::TryCatch tc(isolate_);
    v8::Local<v8::Context> ctx = context();
    v8::Local<v8::String> source = sourceString(buffer, tc);
    v8::ScriptOrigin origin(
        v8::String::NewFromUtf8(isolate_, sourceURL.c_str()).ToLocalChecked());
    // RN_GPUI_V8_CODE_CACHE=<file>: compile with V8's code cache, the analogue
    // of shipping bytecode. A missing or rejected cache is written after the
    // bundle has run, so it also holds the functions compiled during startup.
    const char* cachePath = buffer->size() > (1 << 20) ? std::getenv("RN_GPUI_V8_CODE_CACHE") : nullptr;
    std::string cacheBytes;
    if (cachePath) {
      if (FILE* f = std::fopen(cachePath, "rb")) {
        std::fseek(f, 0, SEEK_END);
        cacheBytes.resize(static_cast<size_t>(std::ftell(f)));
        std::fseek(f, 0, SEEK_SET);
        cacheBytes.resize(std::fread(cacheBytes.data(), 1, cacheBytes.size(), f));
        std::fclose(f);
      }
    }
    v8::ScriptCompiler::CachedData* cached = cacheBytes.empty()
        ? nullptr
        : new v8::ScriptCompiler::CachedData(
              reinterpret_cast<const uint8_t*>(cacheBytes.data()),
              static_cast<int>(cacheBytes.size()));
    v8::ScriptCompiler::Source compileSource(source, origin, cached);
    v8::Local<v8::Script> script = check(
        v8::ScriptCompiler::Compile(
            ctx, &compileSource,
            cached ? v8::ScriptCompiler::kConsumeCodeCache : v8::ScriptCompiler::kNoCompileOptions),
        tc);
    const bool rejected = cached && compileSource.GetCachedData()->rejected;
    if (cachePath) {
      std::fprintf(stderr, "[v8] code cache %s: %s (%zu bytes)\n", cachePath,
                   !cached ? "none" : rejected ? "rejected" : "accepted", cacheBytes.size());
    }
    v8::Local<v8::Value> result = check(script->Run(ctx), tc);
    if (cachePath && (!cached || rejected)) {
      std::unique_ptr<v8::ScriptCompiler::CachedData> data(
          v8::ScriptCompiler::CreateCodeCache(script->GetUnboundScript()));
      if (data) {
        if (FILE* f = std::fopen(cachePath, "wb")) {
          std::fwrite(data->data, 1, static_cast<size_t>(data->length), f);
          std::fclose(f);
          std::fprintf(stderr, "[v8] code cache written: %d bytes\n", data->length);
        }
      }
    }
    return toJsi(result);
  }

  v8::Local<v8::String> sourceString(
      const std::shared_ptr<const jsi::Buffer>& buffer,
      v8::TryCatch& tc) {
    const uint8_t* data = buffer->data();
    const size_t size = buffer->size();
    bool ascii = true;
    for (size_t i = 0; i < size; i++) {
      if (data[i] & 0x80) {
        ascii = false;
        break;
      }
    }
    if (ascii && size > 4096) {
      return check(v8::String::NewExternalOneByte(
                       isolate_, new BufferStringResource(buffer)),
                   tc);
    }
    return check(
        v8::String::NewFromUtf8(isolate_, reinterpret_cast<const char*>(data),
                                v8::NewStringType::kNormal, static_cast<int>(size)),
        tc);
  }

  std::shared_ptr<const jsi::PreparedJavaScript> prepareJavaScript(
      const std::shared_ptr<const jsi::Buffer>& buffer,
      std::string sourceURL) override {
    auto prepared = std::make_shared<PreparedScript>();
    prepared->buffer = buffer;
    prepared->sourceURL = std::move(sourceURL);
    return prepared;
  }

  jsi::Value evaluatePreparedJavaScript(
      const std::shared_ptr<const jsi::PreparedJavaScript>& js) override {
    auto prepared = std::static_pointer_cast<const PreparedScript>(js);
    return evaluateJavaScript(prepared->buffer, prepared->sourceURL);
  }

  void queueMicrotask(const jsi::Function& callback) override {
    v8::HandleScope scope(isolate_);
    isolate_->EnqueueMicrotask(local(callback).As<v8::Function>());
  }

  bool drainMicrotasks(int /*maxMicrotasksHint*/) override {
    freeReleasedValues();
    // Foreground tasks the platform posted (GC finalization, compile jobs)
    // run here, between JS tasks, since there is no other loop to run them.
    for (int i = 0; i < 4 && v8::platform::PumpMessageLoop(platform_, isolate_); i++) {
    }
    isolate_->PerformMicrotaskCheckpoint();
    return true;
  }

  jsi::Object global() override {
    v8::HandleScope scope(isolate_);
    return make<jsi::Object>(pointer(context()->Global()));
  }

  std::string description() override {
    return std::string("V8 ") + v8::V8::GetVersion();
  }

  bool isInspectable() override {
    return false;
  }

  PointerValue* clone(const PointerValue* pv) {
    if (!pv) return nullptr;
    v8::HandleScope scope(isolate_);
    return pointer(static_cast<const V8PointerValue*>(pv)->get());
  }
  PointerValue* cloneSymbol(const PointerValue* pv) override { return clone(pv); }
  PointerValue* cloneBigInt(const PointerValue* pv) override { return clone(pv); }
  PointerValue* cloneString(const PointerValue* pv) override { return clone(pv); }
  PointerValue* cloneObject(const PointerValue* pv) override { return clone(pv); }
  PointerValue* clonePropNameID(const PointerValue* pv) override { return clone(pv); }

  jsi::PropNameID createPropNameIDFromAscii(const char* str, size_t length) override {
    v8::HandleScope scope(isolate_);
    return make<jsi::PropNameID>(pointer(
        v8::String::NewFromOneByte(isolate_, reinterpret_cast<const uint8_t*>(str),
                                   v8::NewStringType::kInternalized, static_cast<int>(length))
            .ToLocalChecked()));
  }
  jsi::PropNameID createPropNameIDFromUtf8(const uint8_t* utf8, size_t length) override {
    v8::HandleScope scope(isolate_);
    return make<jsi::PropNameID>(pointer(
        v8::String::NewFromUtf8(isolate_, reinterpret_cast<const char*>(utf8),
                                v8::NewStringType::kInternalized, static_cast<int>(length))
            .ToLocalChecked()));
  }
  jsi::PropNameID createPropNameIDFromUtf16(const char16_t* utf16, size_t length) override {
    v8::HandleScope scope(isolate_);
    return make<jsi::PropNameID>(pointer(
        v8::String::NewFromTwoByte(isolate_, reinterpret_cast<const uint16_t*>(utf16),
                                   v8::NewStringType::kInternalized, static_cast<int>(length))
            .ToLocalChecked()));
  }
  jsi::PropNameID createPropNameIDFromString(const jsi::String& str) override {
    v8::HandleScope scope(isolate_);
    return make<jsi::PropNameID>(pointer(local(str)->ToString(context()).ToLocalChecked()->InternalizeString(isolate_)));
  }
  jsi::PropNameID createPropNameIDFromSymbol(const jsi::Symbol& sym) override {
    v8::HandleScope scope(isolate_);
    return make<jsi::PropNameID>(pointer(local(sym)));
  }
  std::string utf8(const jsi::PropNameID& name) override {
    v8::HandleScope scope(isolate_);
    v8::Local<v8::Value> v = local(name);
    if (v->IsSymbol()) {
      v8::Local<v8::Value> description = v.As<v8::Symbol>()->Description(isolate_);
      return description->IsString() ? utf8(description) : std::string();
    }
    return utf8(v);
  }
  bool compare(const jsi::PropNameID& a, const jsi::PropNameID& b) override {
    v8::HandleScope scope(isolate_);
    return local(a)->StrictEquals(local(b));
  }

  std::string symbolToString(const jsi::Symbol& sym) override {
    v8::HandleScope scope(isolate_);
    v8::Local<v8::Value> description = local(sym).As<v8::Symbol>()->Description(isolate_);
    return "Symbol(" + (description->IsString() ? utf8(description) : std::string()) + ")";
  }

  jsi::BigInt createBigIntFromInt64(int64_t value) override {
    v8::HandleScope scope(isolate_);
    return make<jsi::BigInt>(pointer(v8::BigInt::New(isolate_, value)));
  }
  jsi::BigInt createBigIntFromUint64(uint64_t value) override {
    v8::HandleScope scope(isolate_);
    return make<jsi::BigInt>(pointer(v8::BigInt::NewFromUnsigned(isolate_, value)));
  }
  bool bigintIsInt64(const jsi::BigInt& b) override {
    v8::HandleScope scope(isolate_);
    bool lossless = false;
    local(b).As<v8::BigInt>()->Int64Value(&lossless);
    return lossless;
  }
  bool bigintIsUint64(const jsi::BigInt& b) override {
    v8::HandleScope scope(isolate_);
    bool lossless = false;
    local(b).As<v8::BigInt>()->Uint64Value(&lossless);
    return lossless;
  }
  uint64_t truncate(const jsi::BigInt& b) override {
    v8::HandleScope scope(isolate_);
    return local(b).As<v8::BigInt>()->Uint64Value(nullptr);
  }
  jsi::String bigintToString(const jsi::BigInt& b, int radix) override {
    v8::HandleScope scope(isolate_);
    v8::TryCatch tc(isolate_);
    v8::Local<v8::Object> wrapper = check(local(b)->ToObject(context()), tc);
    v8::Local<v8::Value> fn = check(wrapper->Get(context(), literal("toString")), tc);
    v8::Local<v8::Value> arg = v8::Integer::New(isolate_, radix);
    v8::Local<v8::Value> result = check(fn.As<v8::Function>()->Call(context(), local(b), 1, &arg), tc);
    return make<jsi::String>(pointer(result));
  }

  jsi::String createStringFromAscii(const char* str, size_t length) override {
    v8::HandleScope scope(isolate_);
    return make<jsi::String>(pointer(
        v8::String::NewFromOneByte(isolate_, reinterpret_cast<const uint8_t*>(str),
                                   v8::NewStringType::kNormal, static_cast<int>(length))
            .ToLocalChecked()));
  }
  jsi::String createStringFromUtf8(const uint8_t* utf8, size_t length) override {
    v8::HandleScope scope(isolate_);
    return make<jsi::String>(pointer(
        v8::String::NewFromUtf8(isolate_, reinterpret_cast<const char*>(utf8),
                                v8::NewStringType::kNormal, static_cast<int>(length))
            .ToLocalChecked()));
  }
  jsi::String createStringFromUtf16(const char16_t* utf16, size_t length) override {
    v8::HandleScope scope(isolate_);
    return make<jsi::String>(pointer(
        v8::String::NewFromTwoByte(isolate_, reinterpret_cast<const uint16_t*>(utf16),
                                   v8::NewStringType::kNormal, static_cast<int>(length))
            .ToLocalChecked()));
  }
  std::string utf8(const jsi::String& str) override {
    v8::HandleScope scope(isolate_);
    return utf8(local(str));
  }
  size_t length(const jsi::String& str) override {
    v8::HandleScope scope(isolate_);
    return local(str).As<v8::String>()->Length();
  }

  jsi::Value createValueFromJsonUtf8(const uint8_t* json, size_t length) override {
    v8::HandleScope scope(isolate_);
    v8::TryCatch tc(isolate_);
    v8::Local<v8::String> source = check(
        v8::String::NewFromUtf8(isolate_, reinterpret_cast<const char*>(json),
                                v8::NewStringType::kNormal, static_cast<int>(length)),
        tc);
    return toJsi(check(v8::JSON::Parse(context(), source), tc));
  }

  jsi::Object createObject() override {
    v8::HandleScope scope(isolate_);
    return make<jsi::Object>(pointer(v8::Object::New(isolate_)));
  }

  jsi::Object createObject(std::shared_ptr<jsi::HostObject> ho) override {
    v8::HandleScope scope(isolate_);
    v8::Local<v8::Object> obj =
        hostObjectTemplate_.Get(isolate_)->NewInstance(context()).ToLocalChecked();
    auto* data = new HostObjectData{this, std::move(ho), {}};
    obj->SetAlignedPointerInInternalField(0, data, kHostObjectTag);
    obj->SetAlignedPointerInInternalField(1, &kHostObjectMarker, kHostObjectTag);
    Finalized<HostObjectData>::attach(isolate_, obj, data);
    return make<jsi::Object>(pointer(obj));
  }

  bool isHostObject(v8::Local<v8::Object> obj) const {
    return obj->InternalFieldCount() == 2 &&
        obj->GetAlignedPointerFromInternalField(1, kHostObjectTag) == &kHostObjectMarker;
  }

  std::shared_ptr<jsi::HostObject> getHostObject(const jsi::Object& o) override {
    v8::HandleScope scope(isolate_);
    v8::Local<v8::Object> obj = object(o);
    if (!isHostObject(obj)) return nullptr;
    return hostObjectData(obj)->object;
  }

  HostFunctionData* hostFunctionData(v8::Local<v8::Object> fn) {
    v8::Local<v8::Value> marker;
    if (!fn->GetPrivate(context(), hostFunctionKey_.Get(isolate_)).ToLocal(&marker) ||
        !marker->IsExternal()) {
      return nullptr;
    }
    return static_cast<HostFunctionData*>(marker.As<v8::External>()->Value(kExternalTag));
  }

  jsi::HostFunctionType& getHostFunction(const jsi::Function& f) override {
    v8::HandleScope scope(isolate_);
    return hostFunctionData(object(f))->function;
  }

  bool hasNativeState(const jsi::Object& o) override {
    v8::HandleScope scope(isolate_);
    return nativeStateData(object(o)) != nullptr;
  }

  NativeStateData* nativeStateData(v8::Local<v8::Object> obj) {
    v8::Local<v8::Value> value;
    if (!obj->GetPrivate(context(), nativeStateKey_.Get(isolate_)).ToLocal(&value) ||
        !value->IsExternal()) {
      return nullptr;
    }
    return static_cast<NativeStateData*>(value.As<v8::External>()->Value(kExternalTag));
  }

  std::shared_ptr<jsi::NativeState> getNativeState(const jsi::Object& o) override {
    v8::HandleScope scope(isolate_);
    NativeStateData* data = nativeStateData(object(o));
    return data ? data->state : nullptr;
  }

  void setNativeState(const jsi::Object& o, std::shared_ptr<jsi::NativeState> state) override {
    v8::HandleScope scope(isolate_);
    v8::Local<v8::Object> obj = object(o);
    if (NativeStateData* existing = nativeStateData(obj)) {
      existing->state = std::move(state);
      return;
    }
    auto* data = new NativeStateData{std::move(state), {}};
    obj->SetPrivate(context(), nativeStateKey_.Get(isolate_),
                    v8::External::New(isolate_, data, kExternalTag))
        .Check();
    Finalized<NativeStateData>::attach(isolate_, obj, data);
  }

  jsi::Object createObjectWithPrototype(const jsi::Value& prototype) override {
    v8::HandleScope scope(isolate_);
    return make<jsi::Object>(pointer(
        v8::Object::New(isolate_, local(prototype), nullptr, nullptr, 0)));
  }

  void setPrototypeOf(const jsi::Object& o, const jsi::Value& prototype) override {
    v8::HandleScope scope(isolate_);
    v8::TryCatch tc(isolate_);
    check(object(o)->SetPrototypeV2(context(), local(prototype)), tc);
  }

  jsi::Value getPrototypeOf(const jsi::Object& o) override {
    v8::HandleScope scope(isolate_);
    return toJsi(object(o)->GetPrototypeV2());
  }

  jsi::Value get(const jsi::Object& o, v8::Local<v8::Value> key) {
    v8::HandleScope scope(isolate_);
    v8::TryCatch tc(isolate_);
    return toJsi(check(object(o)->Get(context(), key), tc));
  }
  jsi::Value getProperty(const jsi::Object& o, const jsi::PropNameID& name) override {
    v8::HandleScope scope(isolate_);
    return get(o, local(name));
  }
  jsi::Value getProperty(const jsi::Object& o, const jsi::String& name) override {
    v8::HandleScope scope(isolate_);
    return get(o, local(name));
  }
  jsi::Value getProperty(const jsi::Object& o, const jsi::Value& name) override {
    v8::HandleScope scope(isolate_);
    return get(o, local(name));
  }

  bool has(const jsi::Object& o, v8::Local<v8::Value> key) {
    v8::TryCatch tc(isolate_);
    v8::Maybe<bool> result = object(o)->Has(context(), key);
    check(result, tc);
    return result.FromJust();
  }
  bool hasProperty(const jsi::Object& o, const jsi::PropNameID& name) override {
    v8::HandleScope scope(isolate_);
    return has(o, local(name));
  }
  bool hasProperty(const jsi::Object& o, const jsi::String& name) override {
    v8::HandleScope scope(isolate_);
    return has(o, local(name));
  }
  bool hasProperty(const jsi::Object& o, const jsi::Value& name) override {
    v8::HandleScope scope(isolate_);
    return has(o, local(name));
  }

  void set(const jsi::Object& o, v8::Local<v8::Value> key, const jsi::Value& value) {
    v8::TryCatch tc(isolate_);
    settingDepth_++;
    v8::Maybe<bool> done = object(o)->Set(context(), key, local(value));
    settingDepth_--;
    check(done, tc);
  }
  void setPropertyValue(const jsi::Object& o, const jsi::PropNameID& name, const jsi::Value& value) override {
    v8::HandleScope scope(isolate_);
    set(o, local(name), value);
  }
  void setPropertyValue(const jsi::Object& o, const jsi::String& name, const jsi::Value& value) override {
    v8::HandleScope scope(isolate_);
    set(o, local(name), value);
  }
  void setPropertyValue(const jsi::Object& o, const jsi::Value& name, const jsi::Value& value) override {
    v8::HandleScope scope(isolate_);
    set(o, local(name), value);
  }

  void remove(const jsi::Object& o, v8::Local<v8::Value> key) {
    v8::TryCatch tc(isolate_);
    check(object(o)->Delete(context(), key), tc);
  }
  void deleteProperty(const jsi::Object& o, const jsi::PropNameID& name) override {
    v8::HandleScope scope(isolate_);
    remove(o, local(name));
  }
  void deleteProperty(const jsi::Object& o, const jsi::String& name) override {
    v8::HandleScope scope(isolate_);
    remove(o, local(name));
  }
  void deleteProperty(const jsi::Object& o, const jsi::Value& name) override {
    v8::HandleScope scope(isolate_);
    remove(o, local(name));
  }

  bool isArray(const jsi::Object& o) const override {
    v8::HandleScope scope(isolate_);
    return local(o)->IsArray();
  }
  bool isArrayBuffer(const jsi::Object& o) const override {
    v8::HandleScope scope(isolate_);
    return local(o)->IsArrayBuffer();
  }
  bool isTypedArray(const jsi::Object& o) const override {
    v8::HandleScope scope(isolate_);
    return local(o)->IsTypedArray();
  }
  bool isUint8Array(const jsi::Object& o) const override {
    v8::HandleScope scope(isolate_);
    return local(o)->IsUint8Array();
  }
  bool isFunction(const jsi::Object& o) const override {
    v8::HandleScope scope(isolate_);
    return local(o)->IsFunction();
  }
  bool isHostObject(const jsi::Object& o) const override {
    v8::HandleScope scope(isolate_);
    return isHostObject(object(o));
  }
  bool isHostFunction(const jsi::Function& f) const override {
    v8::HandleScope scope(isolate_);
    return const_cast<V8Runtime*>(this)->hostFunctionData(object(f)) != nullptr;
  }

  jsi::Array getPropertyNames(const jsi::Object& o) override {
    v8::HandleScope scope(isolate_);
    v8::TryCatch tc(isolate_);
    v8::Local<v8::Array> names = check(
        object(o)->GetPropertyNames(
            context(), v8::KeyCollectionMode::kIncludePrototypes,
            static_cast<v8::PropertyFilter>(v8::ONLY_ENUMERABLE | v8::SKIP_SYMBOLS),
            v8::IndexFilter::kIncludeIndices, v8::KeyConversionMode::kConvertToString),
        tc);
    return make<jsi::Object>(pointer(names)).getArray(*this);
  }

  jsi::WeakObject createWeakObject(const jsi::Object& o) override {
    v8::HandleScope scope(isolate_);
    auto* pv = pointer(local(o));
    pv->value.SetWeak();
    return make<jsi::WeakObject>(pv);
  }
  jsi::Value lockWeakObject(const jsi::WeakObject& w) override {
    v8::HandleScope scope(isolate_);
    auto* pv = static_cast<const V8PointerValue*>(getPointerValue(w));
    if (pv->value.IsEmpty()) return jsi::Value::undefined();
    return toJsi(pv->get());
  }

  jsi::Array createArray(size_t length) override {
    v8::HandleScope scope(isolate_);
    return make<jsi::Object>(pointer(v8::Array::New(isolate_, static_cast<int>(length))))
        .getArray(*this);
  }
  jsi::ArrayBuffer createArrayBuffer(std::shared_ptr<jsi::MutableBuffer> buffer) override {
    v8::HandleScope scope(isolate_);
    void* data = buffer->data();
    size_t size = buffer->size();
    auto* keep = new std::shared_ptr<jsi::MutableBuffer>(std::move(buffer));
    std::unique_ptr<v8::BackingStore> store = v8::ArrayBuffer::NewBackingStore(
        data, size,
        [](void*, size_t, void* keep) {
          delete static_cast<std::shared_ptr<jsi::MutableBuffer>*>(keep);
        },
        keep);
    return make<jsi::Object>(pointer(v8::ArrayBuffer::New(isolate_, std::move(store))))
        .getArrayBuffer(*this);
  }
  size_t size(const jsi::Array& a) override {
    v8::HandleScope scope(isolate_);
    return local(a).As<v8::Array>()->Length();
  }
  size_t size(const jsi::ArrayBuffer& b) override {
    v8::HandleScope scope(isolate_);
    return local(b).As<v8::ArrayBuffer>()->ByteLength();
  }
  uint8_t* data(const jsi::ArrayBuffer& b) override {
    v8::HandleScope scope(isolate_);
    return static_cast<uint8_t*>(local(b).As<v8::ArrayBuffer>()->Data());
  }
  jsi::Value getValueAtIndex(const jsi::Array& a, size_t i) override {
    v8::HandleScope scope(isolate_);
    v8::TryCatch tc(isolate_);
    return toJsi(check(object(a)->Get(context(), static_cast<uint32_t>(i)), tc));
  }
  void setValueAtIndexImpl(const jsi::Array& a, size_t i, const jsi::Value& value) override {
    v8::HandleScope scope(isolate_);
    v8::TryCatch tc(isolate_);
    check(object(a)->Set(context(), static_cast<uint32_t>(i), local(value)), tc);
  }

  jsi::Function createFunctionFromHostFunction(
      const jsi::PropNameID& name,
      unsigned int paramCount,
      jsi::HostFunctionType func) override {
    v8::HandleScope scope(isolate_);
    auto* data = new HostFunctionData{this, std::move(func), {}};
    v8::Local<v8::External> external = v8::External::New(isolate_, data, kExternalTag);
    v8::Local<v8::Function> fn =
        v8::Function::New(context(), &hostFunctionCallback, external,
                          static_cast<int>(paramCount))
            .ToLocalChecked();
    v8::Local<v8::Value> fnName = local(name);
    if (fnName->IsString()) fn->SetName(fnName.As<v8::String>());
    fn->SetPrivate(context(), hostFunctionKey_.Get(isolate_), external).Check();
    Finalized<HostFunctionData>::attach(isolate_, fn, data);
    return make<jsi::Object>(pointer(fn)).getFunction(*this);
  }

  jsi::Value call(
      const jsi::Function& f,
      const jsi::Value& jsThis,
      const jsi::Value* args,
      size_t count) override {
    v8::HandleScope scope(isolate_);
    v8::TryCatch tc(isolate_);
    v8::Local<v8::Value> stackArgs[8];
    std::vector<v8::Local<v8::Value>> heapArgs;
    v8::Local<v8::Value>* argv = stackArgs;
    if (count > 8) {
      heapArgs.resize(count);
      argv = heapArgs.data();
    }
    for (size_t i = 0; i < count; i++) argv[i] = local(args[i]);
    v8::Local<v8::Value> result = check(
        local(f).As<v8::Function>()->Call(context(), local(jsThis),
                                          static_cast<int>(count), argv),
        tc);
    return toJsi(result);
  }

  jsi::Value callAsConstructor(const jsi::Function& f, const jsi::Value* args, size_t count) override {
    v8::HandleScope scope(isolate_);
    v8::TryCatch tc(isolate_);
    std::vector<v8::Local<v8::Value>> argv(count);
    for (size_t i = 0; i < count; i++) argv[i] = local(args[i]);
    v8::Local<v8::Object> result = check(
        local(f).As<v8::Function>()->NewInstance(context(), static_cast<int>(count), argv.data()),
        tc);
    return toJsi(result);
  }

  bool strictEquals(const jsi::Symbol& a, const jsi::Symbol& b) const override {
    v8::HandleScope scope(isolate_);
    return local(a)->StrictEquals(local(b));
  }
  bool strictEquals(const jsi::BigInt& a, const jsi::BigInt& b) const override {
    v8::HandleScope scope(isolate_);
    return local(a)->StrictEquals(local(b));
  }
  bool strictEquals(const jsi::String& a, const jsi::String& b) const override {
    v8::HandleScope scope(isolate_);
    return local(a)->StrictEquals(local(b));
  }
  bool strictEquals(const jsi::Object& a, const jsi::Object& b) const override {
    v8::HandleScope scope(isolate_);
    return local(a)->StrictEquals(local(b));
  }

  bool instanceOf(const jsi::Object& o, const jsi::Function& f) override {
    v8::HandleScope scope(isolate_);
    v8::TryCatch tc(isolate_);
    v8::Maybe<bool> result = local(o)->InstanceOf(context(), object(f));
    check(result, tc);
    return result.FromJust();
  }

  void setExternalMemoryPressure(const jsi::Object&, size_t) override {}

 private:
  v8::Platform* platform_;
  std::unique_ptr<v8::ArrayBuffer::Allocator> allocator_;
  v8::Isolate* isolate_;
  ReleaseQueue* releases_ = new ReleaseQueue();
  // Nonzero while set() runs; see hostObjectQueryName.
  int settingDepth_ = 0;
  v8::Global<v8::Context> context_;
  v8::Global<v8::Private> hostFunctionKey_;
  v8::Global<v8::Private> nativeStateKey_;
  v8::Global<v8::ObjectTemplate> hostObjectTemplate_;
};

} // namespace

std::unique_ptr<jsi::Runtime> makeV8Runtime() {
  return std::make_unique<V8Runtime>();
}

const char* v8Version() {
  return v8::V8::GetVersion();
}

} // namespace rngpui::v8engine
