# @react-native-gpui/v8: V8 as a react-native-gpui JS engine (proof of concept).
#
# The V8 library and headers come from `scripts/build-v8.sh`, which builds V8
# from a Node.js source tree with the system compiler and stages
# `lib/<platform>/` and `include/` in this package.
get_filename_component(_v8_package_root "${CMAKE_CURRENT_LIST_DIR}/.." ABSOLUTE)

if(NOT RN_GPUI_V8_ROOT AND DEFINED ENV{RN_GPUI_V8_ROOT})
  set(RN_GPUI_V8_ROOT "$ENV{RN_GPUI_V8_ROOT}")
endif()
if(NOT RN_GPUI_V8_ROOT)
  set(RN_GPUI_V8_ROOT "${_v8_package_root}")
endif()

if(CMAKE_SYSTEM_NAME STREQUAL "Darwin" AND CMAKE_SYSTEM_PROCESSOR STREQUAL "arm64")
  set(_v8_library "darwin-arm64/libv8.dylib")
elseif(CMAKE_SYSTEM_NAME STREQUAL "Linux" AND CMAKE_SYSTEM_PROCESSOR MATCHES "^(x86_64|AMD64)$")
  set(_v8_library "linux-x64/libv8.so")
else()
  message(FATAL_ERROR "@react-native-gpui/v8 supports macOS arm64 and Linux x64")
endif()
set(RN_GPUI_V8_LIBRARY "${RN_GPUI_V8_ROOT}/lib/${_v8_library}")
if(NOT EXISTS "${RN_GPUI_V8_LIBRARY}" OR NOT EXISTS "${RN_GPUI_V8_ROOT}/include/v8.h")
  message(FATAL_ERROR
    "V8 not found under ${RN_GPUI_V8_ROOT}. Build it with "
    "packages/v8/scripts/build-v8.sh <node-source-dir>.")
endif()

add_library(rn-gpui-v8::v8 SHARED IMPORTED GLOBAL)
set_target_properties(rn-gpui-v8::v8 PROPERTIES
  IMPORTED_LOCATION "${RN_GPUI_V8_LIBRARY}"
  INTERFACE_INCLUDE_DIRECTORIES "${RN_GPUI_V8_ROOT}/include")

set_property(GLOBAL APPEND PROPERTY RN_GPUI_JS_ENGINE_SOURCES
  "${CMAKE_CURRENT_LIST_DIR}/GpuiV8Engine.cpp"
  "${CMAKE_CURRENT_LIST_DIR}/V8Runtime.cpp")
set_property(GLOBAL APPEND PROPERTY RN_GPUI_JS_ENGINE_INCLUDE_DIRS
  "${RN_GPUI_V8_ROOT}/include"
  "${CMAKE_CURRENT_LIST_DIR}")
# Node's pointer-compression configure option selects this ABI on both hosts.
# V8 selects pthread JIT write protection internally on macOS arm64.
set_property(GLOBAL APPEND PROPERTY RN_GPUI_JS_ENGINE_DEFINITIONS
  V8_COMPRESS_POINTERS
  V8_COMPRESS_POINTERS_IN_MULTIPLE_CAGES
  V8_31BIT_SMIS_ON_64BIT_ARCH
  V8_EXTERNAL_CODE_SPACE)
set_property(GLOBAL APPEND PROPERTY RN_GPUI_JS_ENGINE_DEPS rn-gpui-v8::v8)
