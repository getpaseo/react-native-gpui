# @react-native-gpui/v8: V8 as a react-native-gpui JS engine.
#
# Prebuilt libv8 binaries and headers are downloaded on demand by
# `scripts/fetch-binaries.mjs` (or built locally via `scripts/build-v8.sh`
# from a Node.js source tree) into `lib/<platform>/` and `include/`.
get_filename_component(_v8_package_root "${CMAKE_CURRENT_LIST_DIR}/.." ABSOLUTE)

if(NOT RN_GPUI_V8_ROOT AND DEFINED ENV{RN_GPUI_V8_ROOT})
  set(RN_GPUI_V8_ROOT "$ENV{RN_GPUI_V8_ROOT}")
endif()
if(NOT RN_GPUI_V8_ROOT)
  set(RN_GPUI_V8_ROOT "${_v8_package_root}")
endif()

if(APPLE AND (CMAKE_OSX_ARCHITECTURES MATCHES "arm64|aarch64" OR (NOT CMAKE_OSX_ARCHITECTURES AND CMAKE_SYSTEM_PROCESSOR MATCHES "arm64|aarch64")))
  set(_v8_platform "darwin-arm64")
  set(_v8_library "darwin-arm64/libv8.dylib")
elseif(CMAKE_SYSTEM_NAME STREQUAL "Linux" AND CMAKE_SYSTEM_PROCESSOR MATCHES "^(x86_64|AMD64)$")
  set(_v8_platform "linux-x64")
  set(_v8_library "linux-x64/libv8.so")
else()
  message(FATAL_ERROR "@react-native-gpui/v8 supports macOS arm64 and Linux x64")
endif()
set(RN_GPUI_V8_LIBRARY "${RN_GPUI_V8_ROOT}/lib/${_v8_library}")

if(NOT EXISTS "${RN_GPUI_V8_LIBRARY}" OR NOT EXISTS "${RN_GPUI_V8_ROOT}/include/v8.h")
  set(_rn_gpui_v8_fetch_script "${_v8_package_root}/scripts/fetch-binaries.mjs")
  if(EXISTS "${_rn_gpui_v8_fetch_script}")
    message(STATUS "V8 binaries missing for ${_v8_platform}; fetching them")
    execute_process(
      COMMAND node "${_rn_gpui_v8_fetch_script}" --platform "${_v8_platform}"
      WORKING_DIRECTORY "${_v8_package_root}"
      RESULT_VARIABLE _rn_gpui_v8_fetch_result
      OUTPUT_VARIABLE _rn_gpui_v8_fetch_stdout
      ERROR_VARIABLE _rn_gpui_v8_fetch_stderr)
    if(NOT _rn_gpui_v8_fetch_result EQUAL 0)
      message(STATUS "fetch-binaries.mjs failed (${_rn_gpui_v8_fetch_result}): ${_rn_gpui_v8_fetch_stderr}")
    endif()
  endif()
endif()

if(NOT EXISTS "${RN_GPUI_V8_LIBRARY}" OR NOT EXISTS "${RN_GPUI_V8_ROOT}/include/v8.h")
  message(FATAL_ERROR
    "V8 not found under ${RN_GPUI_V8_ROOT}. Fetch prebuilt binaries with "
    "`node packages/v8/scripts/fetch-binaries.mjs` or build locally with "
    "`packages/v8/scripts/build-v8.sh <node-source-dir>`.")
endif()

add_library(rn-gpui-v8::v8 SHARED IMPORTED GLOBAL)
set_target_properties(rn-gpui-v8::v8 PROPERTIES
  IMPORTED_LOCATION "${RN_GPUI_V8_LIBRARY}"
  INTERFACE_INCLUDE_DIRECTORIES "${RN_GPUI_V8_ROOT}/include")

get_filename_component(_v8_lib_dir "${RN_GPUI_V8_LIBRARY}" DIRECTORY)

set_property(GLOBAL APPEND PROPERTY RN_GPUI_JS_ENGINE_SOURCES
  "${CMAKE_CURRENT_LIST_DIR}/GpuiV8Engine.cpp"
  "${CMAKE_CURRENT_LIST_DIR}/V8CodeCache.cpp"
  "${CMAKE_CURRENT_LIST_DIR}/V8Runtime.cpp"
  "${CMAKE_CURRENT_LIST_DIR}/V8RuntimeTargetDelegate.cpp")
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
if(CMAKE_BUILD_TYPE MATCHES Debug OR REACT_NATIVE_DEBUG_OPTIMIZED)
  set_property(GLOBAL APPEND PROPERTY RN_GPUI_JS_ENGINE_DEFINITIONS
    RN_GPUI_V8_ENABLE_INSPECTOR=1)
endif()
set_property(GLOBAL APPEND PROPERTY RN_GPUI_JS_ENGINE_DEPS rn-gpui-v8::v8)

if(TARGET jsi)
  foreach(_v8_test v8_runtime_test v8_code_cache_test)
    add_executable(${_v8_test}
      "${CMAKE_CURRENT_LIST_DIR}/test/${_v8_test}.cpp"
      "${CMAKE_CURRENT_LIST_DIR}/V8CodeCache.cpp"
      "${CMAKE_CURRENT_LIST_DIR}/V8Runtime.cpp")
    target_include_directories(${_v8_test} PRIVATE
      "${RN_GPUI_V8_ROOT}/include"
      "${CMAKE_CURRENT_LIST_DIR}")
    target_compile_definitions(${_v8_test} PRIVATE
      V8_COMPRESS_POINTERS
      V8_COMPRESS_POINTERS_IN_MULTIPLE_CAGES
      V8_31BIT_SMIS_ON_64BIT_ARCH
      V8_EXTERNAL_CODE_SPACE)
    target_link_libraries(${_v8_test} PRIVATE rn-gpui-v8::v8 jsi)
    set_target_properties(${_v8_test} PROPERTIES
      BUILD_RPATH "${_v8_lib_dir}"
      INSTALL_RPATH "${_v8_lib_dir}")
  endforeach()
  add_test(NAME v8_code_cache COMMAND v8_code_cache_test)
  add_test(NAME v8_runtime_smoke COMMAND v8_runtime_test)
  set_tests_properties(v8_runtime_smoke PROPERTIES
    ENVIRONMENT "RN_GPUI_V8_FLAGS=--allow-natives-syntax --no-concurrent-recompilation")
endif()

if(NOT RN_GPUI_PREBUILT_DIR AND TARGET jsinspector AND TARGET jsinspector_cdp AND TARGET folly_runtime AND TARGET jsi AND (CMAKE_BUILD_TYPE MATCHES Debug OR REACT_NATIVE_DEBUG_OPTIMIZED))
  add_executable(v8_inspector_test
    "${CMAKE_CURRENT_LIST_DIR}/test/v8_inspector_test.cpp"
    "${CMAKE_CURRENT_LIST_DIR}/V8CodeCache.cpp"
    "${CMAKE_CURRENT_LIST_DIR}/V8Runtime.cpp"
    "${CMAKE_CURRENT_LIST_DIR}/V8RuntimeTargetDelegate.cpp")
  target_include_directories(v8_inspector_test PRIVATE
    "${RN_GPUI_V8_ROOT}/include"
    "${CMAKE_CURRENT_LIST_DIR}"
    "${REACT_COMMON_DIR}"
    "${REACT_COMMON_DIR}/callinvoker")
  target_compile_definitions(v8_inspector_test PRIVATE
    V8_COMPRESS_POINTERS
    V8_COMPRESS_POINTERS_IN_MULTIPLE_CAGES
    V8_31BIT_SMIS_ON_64BIT_ARCH
    V8_EXTERNAL_CODE_SPACE
    RN_GPUI_V8_ENABLE_INSPECTOR=1)
  target_link_libraries(v8_inspector_test PRIVATE
    rn-gpui-v8::v8
    jsi
    jsinspector
    jsinspector_cdp
    jsinspector_network
    jsinspector_tracing
    react_featureflags
    reactperflogger
    react_utils
    runtimeexecutor
    oscompat
    folly_runtime
    glog)
  if(CMAKE_SYSTEM_NAME STREQUAL "Linux")
    target_link_libraries(v8_inspector_test PRIVATE atomic)
  endif()
  set_target_properties(v8_inspector_test PROPERTIES
    BUILD_RPATH "${_v8_lib_dir}"
    INSTALL_RPATH "${_v8_lib_dir}")
  add_test(NAME v8_inspector_cdp COMMAND v8_inspector_test)
endif()
