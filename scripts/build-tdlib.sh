#!/usr/bin/env bash
# Build only the TDLib JSON shared library. Keep stdout suitable for command substitution.
set -euo pipefail

readonly revision=ba53e6aefe05047ca11c476bfad519c5d580e7d5
readonly prefix="${HOME}/.local/lib/octogram/${revision}"
readonly library="${prefix}/libtdjson.so"

if [[ ! -s "$library" || ! -s "$prefix/LICENSE_1_0.txt" ]]; then
    mkdir -p "$prefix"
    work=$(mktemp -d "$prefix/build.XXXXXXXX")
    trap 'rm -rf -- "$work"' EXIT
    {
        git init -q "$work/td"
        git -C "$work/td" fetch --depth=1 --no-tags https://github.com/tdlib/td.git "$revision"
        git -C "$work/td" checkout -q --detach "$revision"

        CC="${CC:-clang}" CXX="${CXX:-clang++}" cmake -S "$work/td" -B "$work/build" -G Ninja \
            -DCMAKE_BUILD_TYPE=Release -DCMAKE_CXX_FLAGS_RELEASE="-O2 -DNDEBUG" -DTD_ENABLE_PCH=ON
        cmake --build "$work/build" --target tdjson --parallel "${CMAKE_BUILD_PARALLEL_LEVEL:-2}"

        # Publish the finished library atomically, dereferencing CMake's versioned symlink.
        install -m 0644 "$work/td/LICENSE_1_0.txt" "$prefix/"
        install -m 0755 "$work/build/libtdjson.so" "$work/libtdjson.so"
        mv -f "$work/libtdjson.so" "$library"
    } >&2
fi

printf '%s\n' "$library"
