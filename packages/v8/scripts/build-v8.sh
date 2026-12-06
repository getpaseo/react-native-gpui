#!/usr/bin/env bash
# Builds V8 from the Node.js v26.13.1 (V8 14.6) source tree.
#   scripts/build-v8.sh <node-source-dir> [jobs]
set -euo pipefail
node_src=$(cd "$1" && pwd)
jobs=${2:-6}
package_root=$(cd "$(dirname "$0")/.." && pwd)
cd "$node_src"

cc_bin=${CC:-clang}
cxx_bin=${CXX:-clang++}

archives=(abseil highway simdutf v8_base_without_compiler v8_compiler
  v8_initializers v8_libbase v8_libplatform v8_snapshot v8_zlib
  icui18n icuucx icudata)
case "$(uname -sm)" in
  'Darwin arm64')
    export MACOSX_DEPLOYMENT_TARGET=${MACOSX_DEPLOYMENT_TARGET:-15.0}
    platform=darwin-arm64
    library=libv8.dylib
    ;;
  'Linux x86_64')
    platform=linux-x64
    library=libv8.so
    ;;
  *)
    echo "V8 supports macOS arm64 and Linux x64" >&2
    exit 1
    ;;
esac

# --shared enables V8's shared-library TLS mode. The pointer compression
# options select the ABI used by desktop/CMakeLists.txt and test-runtime.sh.
# full-icu bundles ICU data into libv8 on both platforms so Linux binaries do
# not depend on a specific host libicu SONAME.
CC="$cc_bin" CXX="$cxx_bin" ./configure --ninja --shared --with-intl=full-icu \
  --experimental-enable-pointer-compression --v8-disable-temporal-support \
  --without-node-snapshot --without-sqlite
nice -n 19 ninja -C out/Release -j"$jobs" "${archives[@]}"
libs=()
for archive in "${archives[@]}"; do
  found=$(find out/Release -name "lib$archive.a" -type f -print -quit)
  if [[ -z $found ]]; then
    echo "Missing built archive lib$archive.a under out/Release" >&2
    exit 1
  fi
  libs+=("$found")
done
mkdir -p "$package_root/lib/$platform"
output="$package_root/lib/$platform/$library"
if [[ $platform = darwin-arm64 ]]; then
  "$cxx_bin" -dynamiclib -Wl,-install_name,@rpath/libv8.dylib -Wl,-all_load \
    -o "$output" "${libs[@]}" -framework CoreFoundation
  codesign --force --sign - "$output"
else
  "$cxx_bin" -shared -Wl,-z,defs -Wl,-Bsymbolic -Wl,-soname,libv8.so -Wl,--gc-sections -Wl,-O2 \
    -o "$output" -Wl,--whole-archive "${libs[@]}" -Wl,--no-whole-archive \
    -latomic -lpthread -ldl -lm
  strip --strip-unneeded "$output"
fi
rm -rf "$package_root/include"
cp -r deps/v8/include "$package_root/include"
ls -l "$output"
