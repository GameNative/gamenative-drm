#!/usr/bin/env bash
# build-android.sh — cross-build libgamenative_drm.so (the gndrm-android
# cdylib: JNI + SEQPACKET server + native SurfaceControl presenter) for
# aarch64-android.
#
# Usage:
#   ./tools/build-android.sh           # release → target/aarch64-linux-android/release/libgamenative_drm.so
#   ./tools/build-android.sh debug     # debug profile
#
# NDK resolution matches build-shim.sh / the gamescope toolchain:
# $ANDROID_NDK_HOME, then the newest ~/Android/Sdk/ndk/*.
# API level 28 (16 KB page support comes from the NDK default linker flags
# plus the workspace's max-page-size setting in the daemon binaries — for a
# cdylib loaded by the app, the NDK clang driver's defaults apply).

set -euo pipefail
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"

# Reproducibility: pin any timestamp-consuming tool to SOURCE_DATE_EPOCH (a
# caller-supplied value wins, else the tree's last commit) so identical inputs
# rebuild to identical bytes.
export SOURCE_DATE_EPOCH="${SOURCE_DATE_EPOCH:-$(git -C "$ROOT" log -1 --format=%ct 2>/dev/null || echo 0)}"

NDK="${ANDROID_NDK_HOME:-}"
if [ -z "$NDK" ]; then
    NDK="$(ls -d "$HOME"/Android/Sdk/ndk/* 2>/dev/null | sort -V | tail -1)"
fi
[ -n "$NDK" ] || { echo "error: no NDK found (set ANDROID_NDK_HOME)" >&2; exit 1; }

CLANG="$NDK/toolchains/llvm/prebuilt/linux-x86_64/bin/aarch64-linux-android28-clang"
[ -x "$CLANG" ] || { echo "error: $CLANG not found" >&2; exit 1; }

PROFILE="--release"; DIR=release
if [ "${1:-}" = "debug" ]; then PROFILE=""; DIR=debug; fi

export CARGO_TARGET_AARCH64_LINUX_ANDROID_LINKER="$CLANG"
# build.rs resolves the NDK the same way; exporting it keeps the two in step.
export ANDROID_NDK_HOME="$NDK"
# 16 KB page-size support (Google Play requirement): matches the gamescope
# toolchain flag in android/cross/aarch64-linux-android.txt.
# --remap-path-prefix keeps the build host's paths (workspace root, cargo
# registry) out of the shipped binary, so it carries no build-machine layout.
export CARGO_TARGET_AARCH64_LINUX_ANDROID_RUSTFLAGS="-C link-args=-Wl,-z,max-page-size=16384 --remap-path-prefix=$ROOT=/build/gamenative-drm --remap-path-prefix=$HOME/.cargo/registry=/build/cargo-registry"
# rust-std component for the tier-2 target must be installed (rustup).
#
# One invocation for all three packages. The profile is `lto = "fat"` with
# `codegen-units = 1`, so each cdylib ends in a serial whole-program pass; two
# sequential cargo builds pay for them one after the other, while a single
# invocation runs them side by side (16-core host: 25-31 s against 29 s + 27 s).
# The shim's .so is byte-identical either way; the daemon's .text moves by 8
# bytes, with .rodata, .data.rel.ro and the export set unchanged and each shape
# reproducible, so that is codegen scheduling rather than a feature difference.
#
# The shim and smoke-test clients are the gamescope/android C sources, ported:
# libadrenotools_gamescope.so links libwayland-client from the gamescope termux
# prefix (build.rs reads GAMESCOPE_TERMUX_PREFIX); the test binaries also
# link libvulkan from there.
cargo build $PROFILE --target aarch64-linux-android \
    -p gndrm-android -p adrenotools_gamescope -p gn-utils

# The upscaler layer is C, not Rust, so it is a sibling of the cargo artifacts
# rather than one of them; it lands in the same release directory so the payload
# picks all three up from one place.
bash "$ROOT/tools/build-neuralscale.sh"

# Export drift guard: the dynamic export set of each shipped library must match
# its allowlist (tools/exports/*.map), so a dropped JNI/ICD symbol or a newly
# leaked internal one fails the build instead of the device.
bash "$ROOT/tools/check-exports.sh"

SO="$ROOT/target/aarch64-linux-android/$DIR/libgamenative_drm.so"
REL="$ROOT/target/aarch64-linux-android/$DIR"

# Undefined-symbol audit: every import must resolve from a runtime provider
# (see tools/check-elf-deps.sh). Catches extern declarations with no home
# before they become on-device dlopen failures.
DEPS="${GAMESCOPE_TERMUX_PREFIX:-$HOME/termuxfs/aarch64/data/data/com.termux/files/usr}"
# Provider stubs model the deployment runtime (the test devices run
# Android 13 / API 33 — e.g. bionic's memfd_create exists there), not the
# API-28 link floor.
SYSROOT="$NDK/toolchains/llvm/prebuilt/linux-x86_64/sysroot/usr/lib/aarch64-linux-android/33"
BIONIC=("$SYSROOT/libc.so" "$SYSROOT/libdl.so")
bash "$ROOT/tools/check-elf-deps.sh" "$REL/libgamenative_drm.so" \
    "${BIONIC[@]}" "$SYSROOT/liblog.so" "$SYSROOT/libandroid.so"
bash "$ROOT/tools/check-elf-deps.sh" "$REL/libadrenotools_gamescope.so" \
    "${BIONIC[@]}" "$DEPS/lib/libwayland-client.so" \
    "$DEPS/lib/libxcb.so" "$DEPS/lib/libxcb-dri3.so" "$DEPS/lib/libxcb-present.so" \
    "$DEPS/lib/libxcb-sync.so"
bash "$ROOT/tools/check-elf-deps.sh" "$REL/gn-dmabuf-test" \
    "${BIONIC[@]}" "$DEPS/lib/libwayland-client.so" "$DEPS/lib/libvulkan.so"
bash "$ROOT/tools/check-elf-deps.sh" "$REL/gn-wsi-test" \
    "${BIONIC[@]}" "$DEPS/lib/libwayland-client.so" "$DEPS/lib/libvulkan.so"
bash "$ROOT/tools/check-elf-deps.sh" "$REL/icd_probe" "${BIONIC[@]}"

# The upscaler layer imports bionic only: libandroid (AHardwareBuffer for the NPU
# handoff), liblog, libm and the libc/libdl pair. Same audit as the rest, so an
# extern with no home fails here rather than as a dlopen failure inside the guest.
bash "$ROOT/tools/check-elf-deps.sh" "$REL/libVkLayer_gamescope_npu.so" \
    "${BIONIC[@]}" "$SYSROOT/liblog.so" "$SYSROOT/libandroid.so" "$SYSROOT/libm.so"

# X11 window-tree probe (guest evidence client, ships in the gamescope payload
# as bin/gn-xtree-probe). Same build/audit style as the other guest clients;
# its own script keeps the NDK/clang wiring and the ELF dep audit.
bash "$ROOT/tools/build-xtree-probe.sh"

# Live scaling-mode client (guest control client, ships in the gamescope payload
# as bin/gn-scaling-mode): sets GAMESCOPE_NEW_SCALING_SCALER on the session's X
# root so a Scaling Mode change applies without a relaunch. Same build/audit
# style as the other guest clients; its own script keeps the NDK/clang wiring
# and the ELF dep audit.
bash "$ROOT/tools/build-scaling-mode.sh"

file "$SO"
echo "built:  $SO (NDK ${NDK##*/}, API 28)"
echo "built:  $REL/libadrenotools_gamescope.so"
echo "built:  $REL/libVkLayer_gamescope_npu.so"
echo "built:  $REL/gn-dmabuf-test"
echo "built:  $REL/gn-wsi-test"
echo "built:  $REL/gn-xtree-probe"
echo "built:  $REL/gn-scaling-mode"
