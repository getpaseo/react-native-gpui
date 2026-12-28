#!/usr/bin/env bash
# Builds and runs the V8 JSI runtime tests against a React Native checkout.
#   scripts/test-runtime.sh <react-native-dir> <out-dir>
set -euo pipefail
rn=$(cd "$1" && pwd)
out=$2
pkg=$(cd "$(dirname "$0")/.." && pwd)
case "$(uname -sm)" in
  'Darwin arm64')
    export MACOSX_DEPLOYMENT_TARGET=${MACOSX_DEPLOYMENT_TARGET:-15.0}
    platform=darwin-arm64
    ;;
  'Linux x86_64') platform=linux-x64 ;;
  *) echo "V8 supports macOS arm64 and Linux x64" >&2; exit 1 ;;
esac
lib="$pkg/lib/$platform"
mkdir -p "$out"
cxx_bin=${CXX:-clang++}
build_test() {
  "$cxx_bin" -std=c++20 -O2 -g -DV8_COMPRESS_POINTERS -DV8_COMPRESS_POINTERS_IN_MULTIPLE_CAGES \
    -DV8_31BIT_SMIS_ON_64BIT_ARCH -DV8_EXTERNAL_CODE_SPACE \
    -I"$pkg/include" -I"$pkg/desktop" -I"$rn/ReactCommon/jsi" \
    "$pkg/desktop/test/$1.cpp" "$pkg/desktop/V8Runtime.cpp" "$pkg/desktop/V8CodeCache.cpp" \
    "$rn/ReactCommon/jsi/jsi/jsi.cpp" \
    -L"$lib" -lv8 -Wl,-rpath,"$lib" -o "$out/$1"
  if [[ $platform = darwin-arm64 ]]; then
    codesign --force --sign - "$out/$1"
  fi
}
build_test v8_runtime_test &
runtime_test=$!
build_test v8_code_cache_test
wait "$runtime_test"
RN_GPUI_V8_FLAGS='--allow-natives-syntax --no-concurrent-recompilation' "$out/v8_runtime_test"
"$out/v8_code_cache_test"
