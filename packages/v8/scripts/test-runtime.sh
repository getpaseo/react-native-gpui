#!/usr/bin/env bash
# Builds and runs the V8 JSI runtime smoke test against a React Native checkout.
#   scripts/test-runtime.sh <react-native-dir> <out-dir>
set -euo pipefail
rn=$(cd "$1" && pwd)
out=$2
pkg=$(cd "$(dirname "$0")/.." && pwd)
mkdir -p "$out"
clang++ -std=c++20 -O2 -g -DV8_COMPRESS_POINTERS -DV8_COMPRESS_POINTERS_IN_MULTIPLE_CAGES \
  -DV8_31BIT_SMIS_ON_64BIT_ARCH -DV8_EXTERNAL_CODE_SPACE \
  -I"$pkg/include" -I"$pkg/desktop" -I"$rn/ReactCommon/jsi" \
  "$pkg/desktop/test/v8_runtime_test.cpp" "$pkg/desktop/V8Runtime.cpp" "$rn/ReactCommon/jsi/jsi/jsi.cpp" \
  -L"$pkg/lib/linux-x64" -lv8 -Wl,-rpath,"$pkg/lib/linux-x64" -o "$out/v8_runtime_test"
"$out/v8_runtime_test"
