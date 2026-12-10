#!/usr/bin/env bash
# build-ahb-layout.sh — cross-build tools/check-ahb-layout.c for aarch64-android.
#
# check-ahb-layout answers one question with a measurement instead of an
# assumption: for each session scan-out layout, does gralloc hand back a tight
# linear buffer, or one carrying auxiliary (metadata) bytes? The daemon's
# `IN_FORMATS` advertisement has to match what its pool can actually allocate, so
# this is the evidence behind `primary_scanout_modifiers()`.
#
# `AHardwareBuffer_getNativeHandle` is NOT in the NDK header or the per-API stub
# libraries, so the tool resolves it with dlsym. It therefore links only against
# bionic's public AHardwareBuffer entry points, which keeps the ELF dep audit
# simple and the binary runnable as the shell user.
#
# It is not part of the gamescope payload on purpose: no session, no X
# connection, no app process. Push it to /data/local/tmp and run it there.
#
# NDK resolution matches build-android.sh / build-shim.sh: $ANDROID_NDK_HOME,
# then the newest ~/Android/Sdk/ndk/*.
#
# Usage: ./tools/build-ahb-layout.sh
# Output: target/aarch64-linux-android/release/gn-check-ahb-layout
#
# On device:
#   adb push target/aarch64-linux-android/release/gn-check-ahb-layout /data/local/tmp/
#   adb shell "chmod 755 /data/local/tmp/gn-check-ahb-layout && /data/local/tmp/gn-check-ahb-layout"

set -euo pipefail
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"

NDK="${ANDROID_NDK_HOME:-}"
if [ -z "$NDK" ]; then
    NDK="$(ls -d "$HOME"/Android/Sdk/ndk/* 2>/dev/null | sort -V | tail -1)"
fi
[ -n "$NDK" ] || { echo "error: no NDK found (set ANDROID_NDK_HOME)" >&2; exit 1; }

# API 29: AHardwareBuffer_isSupported. The deployment floor is higher, and the
# tool is a diagnostic, not a shipped library.
CLANG="$NDK/toolchains/llvm/prebuilt/linux-x86_64/bin/aarch64-linux-android29-clang"
[ -x "$CLANG" ] || { echo "error: $CLANG not found" >&2; exit 1; }

OUT="$ROOT/target/aarch64-linux-android/release/gn-check-ahb-layout"
mkdir -p "$(dirname "$OUT")"

"$CLANG" -O2 -Wall -Wextra \
    -Wl,-z,max-page-size=16384 \
    -o "$OUT" tools/check-ahb-layout.c \
    -lnativewindow -ldl

# Undefined-symbol audit, same style as the other guest clients: bionic stubs
# model the deployment runtime, and libnativewindow provides the public
# AHardwareBuffer entry points. getNativeHandle is dlsym'd, so it must NOT appear
# here — if it does, the tool has started depending on a symbol the NDK does not
# declare.
SYSROOT="$NDK/toolchains/llvm/prebuilt/linux-x86_64/sysroot/usr/lib/aarch64-linux-android/33"
BIONIC=("$SYSROOT/libc.so" "$SYSROOT/libdl.so")
bash "$ROOT/tools/check-elf-deps.sh" "$OUT" "${BIONIC[@]}" "$SYSROOT/libnativewindow.so"

file "$OUT"
echo "built:  $OUT (NDK ${NDK##*/}, API 29)"
