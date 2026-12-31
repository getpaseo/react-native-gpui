#include <react/io/BlobModule.h>
#include <react/io/WebSocketModule.h>
#include <react/utils/Base64.h>

#include <ReactCommon/CallInvoker.h>
#include <jsi/jsi.h>

#include <algorithm>
#include <cstdint>
#include <cstdio>
#include <cstdlib>
#include <cstring>
#include <functional>
#include <memory>
#include <string>
#include <string_view>
#include <unordered_map>
#include <utility>
#include <vector>

namespace {

namespace jsi = facebook::jsi;
using facebook::react::CallFunc;
using facebook::react::CallInvoker;
using facebook::react::IWebSocketClient;
using facebook::react::WebSocketModule;

int failures = 0;

void check(bool condition, const std::string& what) {
  if (!condition) {
    ++failures;
    std::fprintf(stderr, "FAIL: %s\n", what.c_str());
  }
}

class FakeWebSocketClient final : public IWebSocketClient {
 public:
  void setOnClosedCallback(OnClosedCallback&& cb) noexcept override {
    onClosed_ = std::move(cb);
  }
  void setOnMessageCallback(OnMessageCallback&& cb) noexcept override {
    onMessage_ = std::move(cb);
  }
  void setOnMessageFrameCallback(
      OnMessageFrameCallback&& cb) noexcept override {
    onMessageFrame_ = std::move(cb);
  }
  void setOnClosedFrameCallback(OnClosedFrameCallback&& cb) noexcept override {
    onClosedFrame_ = std::move(cb);
  }
  void connect(const std::string&, OnConnectCallback&& cb) override {
    if (cb) {
      cb(true, "Connected");
    }
  }
  void close(const std::string&) override {}
  void close(uint16_t, const std::string&) override {}
  void send(const std::string& message) override {
    sentText.push_back(message);
  }
  void sendBinary(const std::string& bytes) override {
    sentBinary.push_back(bytes);
  }
  void ping() override {}

  void emitFrame(const std::string& payload, bool isBinary) {
    if (onMessageFrame_) {
      onMessageFrame_(payload, isBinary);
    }
  }

  std::vector<std::string> sentText;
  std::vector<std::string> sentBinary;

 private:
  OnClosedCallback onClosed_;
  OnMessageCallback onMessage_;
  OnMessageFrameCallback onMessageFrame_;
  OnClosedFrameCallback onClosedFrame_;
};

// Minimal JSI runtime sufficient to exercise WebSocketModule::connect,
// WebSocketModule::sendBinary, and TurboModule::emitDeviceEvent with real
// jsi::Object, jsi::String, and jsi::ArrayBuffer values.
class FakeJsiRuntime final : public jsi::Runtime {
 public:
  struct StrVal final : PointerValue {
    std::string text;
    explicit StrVal(std::string s) : text(std::move(s)) {}
    void invalidate() noexcept override {
      delete this;
    }
  };

  struct ObjVal final : PointerValue {
    std::unordered_map<std::string, std::shared_ptr<void>> props;
    enum class Kind { Object, Array, ArrayBuffer, Function } kind{Kind::Object};
    std::shared_ptr<jsi::MutableBuffer> buffer;
    std::vector<std::shared_ptr<void>> arrayItems;
    jsi::HostFunctionType hostFn;
    void invalidate() noexcept override {
      delete this;
    }
  };

  struct CapturedVal {
    enum class Kind {
      Undefined,
      Null,
      Bool,
      Number,
      String,
      Object
    } kind{Kind::Undefined};
    bool boolVal{false};
    double numberVal{0.0};
    std::string strVal;
    std::shared_ptr<ObjVal> objOwner;
  };

  struct StoredObj final : PointerValue {
    std::shared_ptr<ObjVal> inner;
    explicit StoredObj(std::shared_ptr<ObjVal> o) : inner(std::move(o)) {}
    void invalidate() noexcept override {
      delete this;
    }
  };

  struct PropVal final : PointerValue {
    std::string name;
    explicit PropVal(std::string n) : name(std::move(n)) {}
    void invalidate() noexcept override {
      delete this;
    }
  };

  struct CapturedEvent {
    std::string eventName;
    std::shared_ptr<ObjVal> payload;
  };

  FakeJsiRuntime() : global_(std::make_shared<ObjVal>()) {
    auto emitter = std::make_shared<ObjVal>();
    auto emitFn = std::make_shared<ObjVal>();
    emitFn->kind = ObjVal::Kind::Function;
    emitFn->hostFn = [this](
                         jsi::Runtime&,
                         const jsi::Value&,
                         const jsi::Value* args,
                         size_t count) -> jsi::Value {
      CapturedEvent ev;
      if (count >= 1 && args[0].isString()) {
        ev.eventName = args[0].getString(*this).utf8(*this);
      }
      if (count >= 2 && args[1].isObject()) {
        ev.payload = asObj(args[1].getObject(*this));
      }
      events.push_back(std::move(ev));
      return jsi::Value::undefined();
    };
    setProp(emitter, "emit", wrapObj(emitFn));
    setProp(global_, "__rctDeviceEventEmitter", wrapObj(emitter));
  }

  std::vector<CapturedEvent> events;

  static std::string getStringProp(
      const std::shared_ptr<ObjVal>& obj,
      const char* key) {
    auto it = obj->props.find(key);
    if (it == obj->props.end()) {
      return {};
    }
    auto val = std::static_pointer_cast<CapturedVal>(it->second);
    return val->kind == CapturedVal::Kind::String ? val->strVal : std::string{};
  }

  static std::shared_ptr<CapturedVal> getPropVal(
      const std::shared_ptr<ObjVal>& obj,
      const char* key) {
    auto it = obj->props.find(key);
    return it == obj->props.end()
        ? nullptr
        : std::static_pointer_cast<CapturedVal>(it->second);
  }

  jsi::Object global() override {
    return make<jsi::Object>(new StoredObj(global_));
  }

  jsi::Value evaluateJavaScript(
      const std::shared_ptr<const jsi::Buffer>&,
      const std::string&) override {
    std::abort();
  }
  std::shared_ptr<const jsi::PreparedJavaScript> prepareJavaScript(
      const std::shared_ptr<const jsi::Buffer>&,
      std::string) override {
    std::abort();
  }
  jsi::Value evaluatePreparedJavaScript(
      const std::shared_ptr<const jsi::PreparedJavaScript>&) override {
    std::abort();
  }
  void queueMicrotask(const jsi::Function&) override {
    std::abort();
  }
  bool drainMicrotasks(int) override {
    return true;
  }
  std::string description() override {
    return "FakeJsiRuntime";
  }
  bool isInspectable() override {
    return false;
  }
  jsi::Instrumentation& instrumentation() override {
    std::abort();
  }
  jsi::ICast* castInterface(const jsi::UUID&) override {
    return nullptr;
  }
  void setRuntimeData(const jsi::UUID&, const std::shared_ptr<void>&) override {
  }
  std::shared_ptr<void> getRuntimeData(const jsi::UUID&) override {
    return nullptr;
  }
  void setRuntimeDataImpl(const jsi::UUID&, const void*, void (*)(const void*))
      override {}
  const void* getRuntimeDataImpl(const jsi::UUID&) override {
    return nullptr;
  }

  PointerValue* cloneSymbol(const IRuntime::PointerValue*) override {
    std::abort();
  }
  PointerValue* cloneBigInt(const IRuntime::PointerValue*) override {
    std::abort();
  }
  PointerValue* cloneString(const IRuntime::PointerValue* pv) override {
    return new StrVal(static_cast<const StrVal*>(pv)->text);
  }
  PointerValue* cloneObject(const IRuntime::PointerValue* pv) override {
    return new StoredObj(static_cast<const StoredObj*>(pv)->inner);
  }
  PointerValue* clonePropNameID(const IRuntime::PointerValue* pv) override {
    return new PropVal(static_cast<const PropVal*>(pv)->name);
  }

  jsi::PropNameID createPropNameIDFromAscii(const char* str, size_t length)
      override {
    return make<jsi::PropNameID>(new PropVal(std::string(str, length)));
  }
  jsi::PropNameID createPropNameIDFromUtf8(const uint8_t* utf8, size_t length)
      override {
    return make<jsi::PropNameID>(
        new PropVal(std::string(reinterpret_cast<const char*>(utf8), length)));
  }
  jsi::PropNameID createPropNameIDFromUtf16(const char16_t*, size_t) override {
    std::abort();
  }
  jsi::PropNameID createPropNameIDFromString(const jsi::String& str) override {
    return make<jsi::PropNameID>(new PropVal(utf8(str)));
  }
  jsi::PropNameID createPropNameIDFromSymbol(const jsi::Symbol&) override {
    std::abort();
  }
  std::string utf8(const jsi::PropNameID& id) override {
    return static_cast<const PropVal*>(getPointerValue(id))->name;
  }
  bool compare(const jsi::PropNameID& a, const jsi::PropNameID& b) override {
    return utf8(a) == utf8(b);
  }
  std::string symbolToString(const jsi::Symbol&) override {
    std::abort();
  }
  jsi::BigInt createBigIntFromInt64(int64_t) override {
    std::abort();
  }
  jsi::BigInt createBigIntFromUint64(uint64_t) override {
    std::abort();
  }
  bool bigintIsInt64(const jsi::BigInt&) override {
    std::abort();
  }
  bool bigintIsUint64(const jsi::BigInt&) override {
    std::abort();
  }
  uint64_t truncate(const jsi::BigInt&) override {
    std::abort();
  }
  jsi::String bigintToString(const jsi::BigInt&, int) override {
    std::abort();
  }

  jsi::String createStringFromAscii(const char* str, size_t length) override {
    return make<jsi::String>(new StrVal(std::string(str, length)));
  }
  jsi::String createStringFromUtf8(const uint8_t* utf8, size_t length)
      override {
    return make<jsi::String>(
        new StrVal(std::string(reinterpret_cast<const char*>(utf8), length)));
  }
  jsi::String createStringFromUtf16(const char16_t*, size_t) override {
    std::abort();
  }
  std::string utf8(const jsi::String& s) override {
    return static_cast<const StrVal*>(getPointerValue(s))->text;
  }
  jsi::Value createValueFromJsonUtf8(const uint8_t*, size_t) override {
    std::abort();
  }

  jsi::Object createObject() override {
    return make<jsi::Object>(new StoredObj(std::make_shared<ObjVal>()));
  }
  jsi::Object createObject(std::shared_ptr<jsi::HostObject>) override {
    std::abort();
  }
  std::shared_ptr<jsi::HostObject> getHostObject(const jsi::Object&) override {
    std::abort();
  }
  jsi::HostFunctionType& getHostFunction(const jsi::Function& fn) override {
    return asObj(fn)->hostFn;
  }
  jsi::Object createObjectWithPrototype(const jsi::Value&) override {
    std::abort();
  }
  bool hasNativeState(const jsi::Object&) override {
    return false;
  }
  std::shared_ptr<jsi::NativeState> getNativeState(
      const jsi::Object&) override {
    std::abort();
  }
  void setNativeState(const jsi::Object&, std::shared_ptr<jsi::NativeState>)
      override {
    std::abort();
  }
  void setPrototypeOf(const jsi::Object&, const jsi::Value&) override {
    std::abort();
  }
  jsi::Value getPrototypeOf(const jsi::Object&) override {
    std::abort();
  }

  jsi::Value getProperty(const jsi::Object& obj, const jsi::PropNameID& name)
      override {
    return getPropByName(asObj(obj), utf8(name));
  }
  jsi::Value getProperty(const jsi::Object& obj, const jsi::String& name)
      override {
    return getPropByName(asObj(obj), utf8(name));
  }
  jsi::Value getProperty(const jsi::Object& obj, const jsi::Value& name)
      override {
    return getPropByName(asObj(obj), name.toString(*this).utf8(*this));
  }
  bool hasProperty(const jsi::Object& obj, const jsi::PropNameID& name)
      override {
    return asObj(obj)->props.count(utf8(name)) > 0;
  }
  bool hasProperty(const jsi::Object& obj, const jsi::String& name) override {
    return asObj(obj)->props.count(utf8(name)) > 0;
  }
  bool hasProperty(const jsi::Object& obj, const jsi::Value& name) override {
    return asObj(obj)->props.count(name.toString(*this).utf8(*this)) > 0;
  }
  void setPropertyValue(
      const jsi::Object& obj,
      const jsi::PropNameID& name,
      const jsi::Value& value) override {
    setProp(asObj(obj), utf8(name), capture(value));
  }
  void setPropertyValue(
      const jsi::Object& obj,
      const jsi::String& name,
      const jsi::Value& value) override {
    setProp(asObj(obj), utf8(name), capture(value));
  }
  void setPropertyValue(
      const jsi::Object& obj,
      const jsi::Value& name,
      const jsi::Value& value) override {
    setProp(asObj(obj), name.toString(*this).utf8(*this), capture(value));
  }
  void deleteProperty(const jsi::Object& obj, const jsi::PropNameID& name)
      override {
    asObj(obj)->props.erase(utf8(name));
  }
  void deleteProperty(const jsi::Object& obj, const jsi::String& name)
      override {
    asObj(obj)->props.erase(utf8(name));
  }
  void deleteProperty(const jsi::Object& obj, const jsi::Value& name) override {
    asObj(obj)->props.erase(name.toString(*this).utf8(*this));
  }

  bool isArray(const jsi::Object& obj) const override {
    return asObj(obj)->kind == ObjVal::Kind::Array;
  }
  bool isArrayBuffer(const jsi::Object& obj) const override {
    return asObj(obj)->kind == ObjVal::Kind::ArrayBuffer;
  }
  bool isTypedArray(const jsi::Object&) const override {
    return false;
  }
  bool isUint8Array(const jsi::Object&) const override {
    return false;
  }
  bool isFunction(const jsi::Object& obj) const override {
    return asObj(obj)->kind == ObjVal::Kind::Function;
  }
  bool isHostObject(const jsi::Object&) const override {
    return false;
  }
  bool isHostFunction(const jsi::Function& fn) const override {
    return asObj(fn)->kind == ObjVal::Kind::Function;
  }
  jsi::Array getPropertyNames(const jsi::Object&) override {
    return createArray(0);
  }
  jsi::WeakObject createWeakObject(const jsi::Object&) override {
    std::abort();
  }
  jsi::Value lockWeakObject(const jsi::WeakObject&) override {
    std::abort();
  }
  jsi::Array createArray(size_t length) override {
    auto arr = std::make_shared<ObjVal>();
    arr->kind = ObjVal::Kind::Array;
    arr->arrayItems.resize(length);
    return make<jsi::Object>(new StoredObj(arr)).getArray(*this);
  }
  jsi::ArrayBuffer createArrayBuffer(
      std::shared_ptr<jsi::MutableBuffer> buffer) override {
    // Match strict engine invariants: never dereference null on 0-byte buffers.
    if (buffer->size() > 0 && buffer->data() == nullptr) {
      check(
          false, "createArrayBuffer received non-empty buffer with null data");
    }
    auto ab = std::make_shared<ObjVal>();
    ab->kind = ObjVal::Kind::ArrayBuffer;
    ab->buffer = std::move(buffer);
    return make<jsi::Object>(new StoredObj(ab)).getArrayBuffer(*this);
  }
  size_t size(const jsi::Array& arr) override {
    return asObj(arr)->arrayItems.size();
  }
  size_t size(const jsi::ArrayBuffer& ab) override {
    return asObj(ab)->buffer ? asObj(ab)->buffer->size() : 0;
  }
  uint8_t* data(const jsi::ArrayBuffer& ab) override {
    return asObj(ab)->buffer ? asObj(ab)->buffer->data() : nullptr;
  }
  bool detached(const jsi::ArrayBuffer&) override {
    return false;
  }
  jsi::Value getValueAtIndex(const jsi::Array&, size_t) override {
    std::abort();
  }
  void setValueAtIndexImpl(const jsi::Array&, size_t, const jsi::Value&)
      override {
    std::abort();
  }
  size_t push(const jsi::Array&, const jsi::Value*, size_t) override {
    std::abort();
  }
  jsi::Function createFunctionFromHostFunction(
      const jsi::PropNameID&,
      unsigned int,
      jsi::HostFunctionType func) override {
    auto fn = std::make_shared<ObjVal>();
    fn->kind = ObjVal::Kind::Function;
    fn->hostFn = std::move(func);
    return make<jsi::Object>(new StoredObj(fn)).getFunction(*this);
  }
  jsi::Value call(
      const jsi::Function& fn,
      const jsi::Value& jsThis,
      const jsi::Value* args,
      size_t count) override {
    return asObj(fn)->hostFn(*this, jsThis, args, count);
  }
  jsi::Value callAsConstructor(const jsi::Function&, const jsi::Value*, size_t)
      override {
    std::abort();
  }
  ScopeState* pushScope() override {
    return nullptr;
  }
  void popScope(ScopeState*) override {}
  bool strictEquals(const jsi::Symbol&, const jsi::Symbol&) const override {
    return false;
  }
  bool strictEquals(const jsi::BigInt&, const jsi::BigInt&) const override {
    return false;
  }
  bool strictEquals(const jsi::String& a, const jsi::String& b) const override {
    return static_cast<const StrVal*>(getPointerValue(a))->text ==
        static_cast<const StrVal*>(getPointerValue(b))->text;
  }
  bool strictEquals(const jsi::Object& a, const jsi::Object& b) const override {
    return asObj(a) == asObj(b);
  }
  bool instanceOf(const jsi::Object&, const jsi::Function&) override {
    return false;
  }
  void setExternalMemoryPressure(const jsi::Object&, size_t) override {}
  std::u16string utf16(const jsi::String&) override {
    std::abort();
  }
  std::u16string utf16(const jsi::PropNameID&) override {
    std::abort();
  }
  void getStringData(
      const jsi::String&,
      void*,
      void (*)(void*, bool, const void*, size_t)) override {
    std::abort();
  }
  void getPropNameIdData(
      const jsi::PropNameID&,
      void*,
      void (*)(void*, bool, const void*, size_t)) override {
    std::abort();
  }
  std::shared_ptr<jsi::MutableBuffer> tryGetMutableBuffer(
      const jsi::ArrayBuffer& ab) override {
    return asObj(ab)->buffer;
  }
  jsi::ArrayBuffer buffer(const jsi::TypedArray&) override {
    std::abort();
  }
  size_t byteOffset(const jsi::TypedArray&) override {
    std::abort();
  }
  size_t byteLength(const jsi::TypedArray&) override {
    std::abort();
  }
  size_t length(const jsi::TypedArray&) override {
    std::abort();
  }
  jsi::Uint8Array createUint8Array(size_t) override {
    std::abort();
  }
  jsi::Uint8Array createUint8Array(const jsi::ArrayBuffer&, size_t, size_t)
      override {
    std::abort();
  }
  jsi::Value createError(const jsi::String&) override {
    std::abort();
  }
  jsi::Value createEvalError(const jsi::String&) override {
    std::abort();
  }
  jsi::Value createRangeError(const jsi::String&) override {
    std::abort();
  }
  jsi::Value createReferenceError(const jsi::String&) override {
    std::abort();
  }
  jsi::Value createSyntaxError(const jsi::String&) override {
    std::abort();
  }
  jsi::Value createTypeError(const jsi::String&) override {
    std::abort();
  }
  jsi::Value createURIError(const jsi::String&) override {
    std::abort();
  }
  size_t length(const jsi::String& s) override {
    return utf8(s).size();
  }

 private:
  static std::shared_ptr<ObjVal> asObj(const jsi::Pointer& p) {
    return static_cast<const StoredObj*>(getPointerValue(p))->inner;
  }

  static std::shared_ptr<CapturedVal> wrapObj(std::shared_ptr<ObjVal> o) {
    auto v = std::make_shared<CapturedVal>();
    v->kind = CapturedVal::Kind::Object;
    v->objOwner = std::move(o);
    return v;
  }

  std::shared_ptr<CapturedVal> capture(const jsi::Value& value) {
    auto v = std::make_shared<CapturedVal>();
    if (value.isUndefined()) {
      v->kind = CapturedVal::Kind::Undefined;
    } else if (value.isNull()) {
      v->kind = CapturedVal::Kind::Null;
    } else if (value.isBool()) {
      v->kind = CapturedVal::Kind::Bool;
      v->boolVal = value.getBool();
    } else if (value.isNumber()) {
      v->kind = CapturedVal::Kind::Number;
      v->numberVal = value.getNumber();
    } else if (value.isString()) {
      v->kind = CapturedVal::Kind::String;
      v->strVal = value.getString(*this).utf8(*this);
    } else if (value.isObject()) {
      v->kind = CapturedVal::Kind::Object;
      v->objOwner = asObj(value.getObject(*this));
    }
    return v;
  }

  void setProp(
      const std::shared_ptr<ObjVal>& obj,
      std::string key,
      std::shared_ptr<CapturedVal> val) {
    obj->props[std::move(key)] = std::move(val);
  }

  jsi::Value getPropByName(
      const std::shared_ptr<ObjVal>& obj,
      const std::string& key) {
    auto it = obj->props.find(key);
    if (it == obj->props.end()) {
      return jsi::Value::undefined();
    }
    auto v = std::static_pointer_cast<CapturedVal>(it->second);
    switch (v->kind) {
      case CapturedVal::Kind::Undefined:
        return jsi::Value::undefined();
      case CapturedVal::Kind::Null:
        return jsi::Value::null();
      case CapturedVal::Kind::Bool:
        return jsi::Value(v->boolVal);
      case CapturedVal::Kind::Number:
        return jsi::Value(v->numberVal);
      case CapturedVal::Kind::String:
        return jsi::String::createFromUtf8(*this, v->strVal);
      case CapturedVal::Kind::Object:
        return make<jsi::Object>(new StoredObj(v->objOwner));
    }
    return jsi::Value::undefined();
  }

  std::shared_ptr<ObjVal> global_;
};

class SyncCallInvoker final : public CallInvoker {
 public:
  explicit SyncCallInvoker(jsi::Runtime& rt) : rt_(rt) {}
  void invokeAsync(CallFunc&& func) noexcept override {
    func(rt_);
  }
  void invokeSync(CallFunc&& func) override {
    func(rt_);
  }

 private:
  jsi::Runtime& rt_;
};

void checkInboundArrayBufferDelivery() {
  FakeJsiRuntime rt;
  auto invoker = std::make_shared<SyncCallInvoker>(rt);
  FakeWebSocketClient* rawClient = nullptr;
  auto module = std::make_shared<WebSocketModule>(invoker, [&]() {
    auto client = std::make_unique<FakeWebSocketClient>();
    rawClient = client.get();
    return client;
  });

  module->connect(rt, "ws://127.0.0.1:9999/", std::nullopt, jsi::Object(rt), 7);
  check(rawClient != nullptr, "ws-module: client created");
  rt.events.clear();

  const auto expectBinary = [&](const std::string& payload,
                                const std::string& label) {
    rt.events.clear();
    rawClient->emitFrame(payload, true);
    check(rt.events.size() == 1, label + ": emitted exactly 1 event");
    if (rt.events.size() != 1) {
      return;
    }
    const auto& ev = rt.events[0];
    check(ev.eventName == "websocketMessage", label + ": event name");
    const auto type = FakeJsiRuntime::getStringProp(ev.payload, "type");
    check(
        type == "arraybuffer",
        label + ": type == 'arraybuffer' (got '" + type + "')");
    const auto dataProp = FakeJsiRuntime::getPropVal(ev.payload, "data");
    check(
        dataProp != nullptr &&
            dataProp->kind == FakeJsiRuntime::CapturedVal::Kind::Object &&
            dataProp->objOwner != nullptr &&
            dataProp->objOwner->kind ==
                FakeJsiRuntime::ObjVal::Kind::ArrayBuffer,
        label + ": data is jsi::ArrayBuffer");
    if (dataProp != nullptr && dataProp->objOwner != nullptr &&
        dataProp->objOwner->buffer != nullptr) {
      auto& buf = *dataProp->objOwner->buffer;
      check(
          buf.size() == payload.size(),
          label + ": byteLength matches (expected=" +
              std::to_string(payload.size()) +
              ", actual=" + std::to_string(buf.size()) + ")");
      if (payload.empty()) {
        check(buf.size() == 0, label + ": empty ArrayBuffer has size 0");
      } else if (buf.size() == payload.size() && buf.data() != nullptr) {
        check(
            std::memcmp(buf.data(), payload.data(), payload.size()) == 0,
            label + ": exact byte-for-byte parity");
      } else {
        check(false, label + ": non-empty ArrayBuffer had null data");
      }
    }
  };

  expectBinary("", "inbound-empty");
  expectBinary(std::string("hi\x00\xff", 4), "inbound-small");

  std::string allBytes;
  allBytes.reserve(256);
  for (int i = 0; i < 256; ++i) {
    allBytes.push_back(static_cast<char>(i));
  }
  expectBinary(allBytes, "inbound-all-256-bytes");

  constexpr std::size_t kMultiMiB = 4 * 1024 * 1024;
  std::string largePayload(kMultiMiB, '\0');
  for (std::size_t i = 0; i < kMultiMiB; ++i) {
    largePayload[i] = static_cast<char>((i * 131 + 17) & 0xFF);
  }
  expectBinary(largePayload, "inbound-4mib");

  // Text messages remain type "string".
  rt.events.clear();
  rawClient->emitFrame("hello-utf8", false);
  check(rt.events.size() == 1, "inbound-text: emitted 1 event");
  if (rt.events.size() == 1) {
    check(
        FakeJsiRuntime::getStringProp(rt.events[0].payload, "type") == "string",
        "inbound-text: type == 'string'");
    check(
        FakeJsiRuntime::getStringProp(rt.events[0].payload, "data") ==
            "hello-utf8",
        "inbound-text: data matches");
  }

  // Blob mode remains type "blob".
  facebook::react::setBlobWebSocketHandler(7, true);
  rt.events.clear();
  rawClient->emitFrame("blob-bytes", true);
  facebook::react::setBlobWebSocketHandler(7, false);
  check(rt.events.size() == 1, "inbound-blob: emitted 1 event");
  if (rt.events.size() == 1) {
    check(
        FakeJsiRuntime::getStringProp(rt.events[0].payload, "type") == "blob",
        "inbound-blob: type == 'blob'");
    const auto dataProp =
        FakeJsiRuntime::getPropVal(rt.events[0].payload, "data");
    check(
        dataProp != nullptr && dataProp->objOwner != nullptr &&
            FakeJsiRuntime::getStringProp(dataProp->objOwner, "type") ==
                "application/octet-stream",
        "inbound-blob: blob descriptor populated");
    if (dataProp != nullptr && dataProp->objOwner != nullptr) {
      const auto blobId =
          FakeJsiRuntime::getStringProp(dataProp->objOwner, "blobId");
      const auto offsetProp =
          FakeJsiRuntime::getPropVal(dataProp->objOwner, "offset");
      const auto sizeProp =
          FakeJsiRuntime::getPropVal(dataProp->objOwner, "size");
      check(!blobId.empty(), "inbound-blob: blobId is non-empty");
      check(
          offsetProp != nullptr &&
              offsetProp->kind == FakeJsiRuntime::CapturedVal::Kind::Number &&
              offsetProp->numberVal == 0.0,
          "inbound-blob: offset == 0");
      check(
          sizeProp != nullptr &&
              sizeProp->kind == FakeJsiRuntime::CapturedVal::Kind::Number &&
              sizeProp->numberVal == 10.0,
          "inbound-blob: size == 10");
      const auto stored = facebook::react::readBlob(blobId, 0, 10);
      check(
          stored.has_value() && *stored == "blob-bytes",
          "inbound-blob: stored blob bytes match 'blob-bytes'");
      facebook::react::eraseBlob(blobId);
    }
  }
}

void checkSendBinaryBase64LutParity() {
  FakeJsiRuntime rt;
  auto invoker = std::make_shared<SyncCallInvoker>(rt);
  FakeWebSocketClient* rawClient = nullptr;
  auto module = std::make_shared<WebSocketModule>(invoker, [&]() {
    auto client = std::make_unique<FakeWebSocketClient>();
    rawClient = client.get();
    return client;
  });

  module->connect(rt, "ws://127.0.0.1:9999/", std::nullopt, jsi::Object(rt), 9);
  check(rawClient != nullptr, "sendBinary: client created");

  const auto expectSent = [&](std::string_view b64,
                              const std::string& expected,
                              const std::string& label) {
    rawClient->sentBinary.clear();
    module->sendBinary(rt, std::string(b64), 9);
    check(
        rawClient->sentBinary.size() == 1,
        label + ": sent exactly 1 binary frame");
    if (rawClient->sentBinary.size() == 1) {
      check(
          rawClient->sentBinary[0] == expected,
          label + ": decoded bytes match (expected size=" +
              std::to_string(expected.size()) + ", actual size=" +
              std::to_string(rawClient->sentBinary[0].size()) + ")");
    }
  };

  expectSent("", "", "sendBinary-empty");
  expectSent("Zg==", "f", "sendBinary-1-byte-pad");
  expectSent("Zm8=", "fo", "sendBinary-2-byte-pad");
  expectSent("Zm9v", "foo", "sendBinary-3-byte-unpadded");
  expectSent("Zm9vYg==", "foob", "sendBinary-4-byte-pad");
  expectSent("Zm9vYmE=", "fooba", "sendBinary-5-byte-pad");
  expectSent("Zm9vYmFy", "foobar", "sendBinary-6-byte-unpadded");
  expectSent(
      " Z\tm\r9\nv!Y-\x80\xffg==", "foob", "sendBinary-skips-non-base64");
  expectSent("Z", "", "sendBinary-truncated-1-char");
  expectSent("Zm", "f", "sendBinary-truncated-2-chars");
  expectSent("Zm9", "fo", "sendBinary-truncated-3-chars");
  expectSent("Zm9v=garbage", "foo", "sendBinary-stops-at-padding");

  std::string allBytes;
  allBytes.reserve(256);
  for (int i = 0; i < 256; ++i) {
    allBytes.push_back(static_cast<char>(i));
  }
  expectSent(
      facebook::react::base64Encode(allBytes),
      allBytes,
      "sendBinary-all-256-bytes");
}

} // namespace

int main() {
  checkInboundArrayBufferDelivery();
  checkSendBinaryBase64LutParity();

  if (failures != 0) {
    std::fprintf(
        stderr, "websocket_module_test: %d check(s) failed\n", failures);
    return 1;
  }
  std::printf("websocket_module_test: all checks passed\n");
  return 0;
}
