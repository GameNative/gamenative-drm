#!/usr/bin/env bash
# build-neuralscale.sh — build libVkLayer_gamescope_npu.so: the FSR 4
# upscaler layer the in-game bridges hand their frames to.
#
# Usage:
#   ./tools/build-neuralscale.sh
#
# Android only, and deliberately: every translation unit includes
# <android/log.h> and the layer's whole job is AHardwareBuffer/dma-buf handoff on
# a device, so a host build would need a stub log header and a stubbed QNN to
# compile into something that cannot run. build-lsfg.sh carries a host target
# because its engine has a dlopen smoke test; this one has nothing to smoke.
#
# Why this is here rather than in the app: it is a guest-side native library with
# a loader entry-point contract, which is lsfg/'s situation exactly. The ICD's
# dynamic table is pinned to three Khronos ICD entry points and this layer needs
# none of them, so it is a leaf library with its own allowlist
# (tools/exports/libVkLayer_gamescope_npu.map) and its own audit line in
# check-exports.sh.
#
# What it does NOT need: libc++ (it is C), libvulkan (it resolves everything
# through the loader's chain), or any part of the daemon. Its only Android
# dependency is liblog.
#
# The shaders under neuralscale/shaders are sources, not inputs: the layer reads
# .spv files from GN_FSR4_DIR at runtime, and those are staged by the app.

set -euo pipefail
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
SRC="$ROOT/neuralscale/src"

SOURCES=(
    fsr4_layer
    fsr4_pipeline
    fsr412_lite
    fsr411_full_gpu
    fsr3_gpu
    sgsr2_gpu
    fsr4_qnn
)

NDK="${ANDROID_NDK_HOME:-}"
if [ -z "$NDK" ]; then
    NDK="$(ls -d "$HOME"/Android/Sdk/ndk/* 2>/dev/null | sort -V | tail -1)"
fi
[ -n "$NDK" ] || { echo "error: no NDK found (set ANDROID_NDK_HOME)" >&2; exit 1; }
BIN="$NDK/toolchains/llvm/prebuilt/linux-x86_64/bin"
CC="$BIN/aarch64-linux-android28-clang"
OUT="$ROOT/target/aarch64-linux-android/release"
CFLAGS=(-fPIC -O3 -DNDEBUG)
DEFINES=(-DANDROID -DVK_USE_PLATFORM_ANDROID_KHR=1)
# No -landroid. AHardwareBuffer_* are resolved with dlsym at first use (fsr4_qnn.c), so the
# layer carries no DT_NEEDED on libandroid.so: a NEEDED there is a load-time obligation the
# guest's namespace has to satisfy before any of our code runs, and not every device does.
# With the imports gone the AHB tier reports itself unavailable and qnn_ahb_alloc falls
# through to rpcmem, which is a GPU-path session rather than a layer that will not load.
# -lm: log2 and friends. Both it and -llog are in the upstream CMakeLists' link line
# (`android log dl m`), and dropping either leaves dangling imports that a
# host-side readelf spot-check does not show -- tools/check-elf-deps.sh does.
LINK_EXTRA=(-Wl,--strip-all -Wl,-z,max-page-size=16384 -llog -lm)

# -Wall -Wextra, and exactly the two exemptions the vendored code's own CMakeLists
# takes: Vulkan structs are initialised positionally to their first members
# everywhere in this code, and one NPU helper is kept for the v81 pack path that
# the backend ranking does not call yet. Both are the upstream tree's own
# build flags, not a local opinion; everything else has to be clean.
CFLAGS+=(-Wall -Wextra -Wno-missing-field-initializers -Wno-unused-function)

# The Vulkan headers come from the NDK's sysroot; a host build against a system
# vulkan-headers package is the same contract, so no vendored copy is carried.
INCLUDES=(-I"$SRC")

OBJ="$OUT/obj"
rm -rf "$OBJ"
mkdir -p "$OBJ" "$OUT"

OBJECTS=()
for name in "${SOURCES[@]}"; do
    obj="$OBJ/$name.o"
    "$CC" "${CFLAGS[@]}" "${DEFINES[@]}" "${INCLUDES[@]}" -c "$SRC/$name.c" -o "$obj"
    OBJECTS+=("$obj")
done

"$CC" -shared -o "$OUT/libVkLayer_gamescope_npu.so" \
    "${OBJECTS[@]}" \
    -Wl,--version-script="$ROOT/tools/exports/libVkLayer_gamescope_npu.map" \
    "${LINK_EXTRA[@]}"

echo
echo "=== artifact ==="
file "$OUT/libVkLayer_gamescope_npu.so"
ls -l "$OUT/libVkLayer_gamescope_npu.so"
