#!/usr/bin/env bash
# Builds V8 from a Node.js source tree with the system clang and stages
# lib/linux-x64/libv8.so and include/ in this package.
#
#   scripts/build-v8.sh <node-source-dir> [jobs]
#
# Tested with the node-v26.13.1 source tarball (V8 14.6). The configure flags
# set the ABI that desktop/CMakeLists.txt repeats as definitions. `--shared`
# compiles V8 with -fPIC and V8_TLS_USED_IN_LIBRARY, which a shared libv8
# needs: the default local-exec TLS model only links into an executable.
set -euo pipefail
node_src=$(cd "$1" && pwd)
jobs=${2:-10}
package_root=$(cd "$(dirname "$0")/.." && pwd)
cd "$node_src"
CC=clang CXX=clang++ ./configure --ninja --shared --with-intl=system-icu \
  --experimental-enable-pointer-compression --v8-disable-temporal-support \
  --without-node-snapshot --without-sqlite
archives=(abseil highway simdutf v8_base_without_compiler v8_compiler
  v8_initializers v8_libbase v8_libplatform v8_snapshot v8_zlib)
nice -n 19 ninja -C out/Release -j"$jobs" v8_snapshot v8_libplatform v8_libbase \
  v8_base_without_compiler v8_compiler v8_initializers v8_zlib abseil highway simdutf
libs=()
for a in "${archives[@]}"; do libs+=("out/Release/obj/tools/v8_gypfiles/lib$a.a"); done
mkdir -p "$package_root/lib/linux-x64"
# V8 is compiled with -fvisibility=hidden and BUILDING_V8_SHARED, so the
# library exports the V8 and libplatform APIs and nothing else.
clang++ -shared -Wl,-z,defs -Wl,-Bsymbolic -Wl,-soname,libv8.so -Wl,--gc-sections -Wl,-O2 \
  -o "$package_root/lib/linux-x64/libv8.so" \
  -Wl,--whole-archive "${libs[@]}" -Wl,--no-whole-archive \
  $(pkg-config --libs icu-i18n icu-uc) -latomic -lpthread -ldl -lm
strip --strip-unneeded "$package_root/lib/linux-x64/libv8.so"
rm -rf "$package_root/include"
cp -r deps/v8/include "$package_root/include"
ls -l "$package_root/lib/linux-x64/libv8.so"
