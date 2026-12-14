#!/usr/bin/env bash
# build-npu-module.sh — build neuralscale/npu/6.6.87/enable_cdsp_6.6.87.ko from source.
#
# The module switches the Odin 3 Portal's Hexagon NPU on: it finds
# /soc/remoteproc-cdsp@32300000, rewrites the node's `status` to "okay" through a writable
# .data pointer, and calls of_platform_device_create() so remoteproc registers it. Kernel
# 6.6.87 GKI has CONFIG_MODVERSIONS, CONFIG_ARM64_MODULE_PLTS and CONFIG_CFI_CLANG, and the
# image has no headers to build against, so this is a hand-assembled out-of-tree module:
# mod.c is freestanding (it declares its own structs and externs), mod_meta.S supplies what
# modpost would normally generate — the kCFI type hashes in front of init_module and
# cleanup_module, the .modinfo strings, __this_module, the symbol CRCs in __versions, and
# the non-empty .plt/sections that keep the ARM64 PLT loader from running off the end.
#
# Both sources are vendored from yantalibal-null/Nexagon-sm8750 (`src/mod.c` and the
# `mod_meta.S` printed in AYN_Odin3_Ultra_Hexagon_NPU_Guide.md), unmodified, GPL-2.0. They
# are checked in rather than fetched because a payload has to be reproducible from this
# checkout alone, and because GPL-2 requires the source to travel with the binary anyway.
#
# One directory per kernel (neuralscale/npu/6.6.87/), and the image is named after the
# kernel it loads on: npu-enable.sh picks both the directory and the file from `uname -r`,
# so a name that drifts from the kernel it was built for is a module that never loads.
#
# The build is byte-reproducible, but only with the toolchain that produced the image tested
# on an Odin 3: clang/lld/objcopy 23.1.5 (host LLVM), pinned in DEVICE_TESTED below. Any
# other LLVM emits the same module with different code — an NDK clang 14 build is 56 bytes
# larger and orders the init text differently — so this refuses to write the tree when the
# result does not match, instead of leaving a payload that says "the device-tested module"
# next to bytes nobody has run. `--allow-unverified` writes it anyway, for the case where a
# new image is being brought up and will be tested next.
#
# Usage: tools/build-npu-module.sh [--check]
#   --check   build into the temp dir and compare, without writing the tree
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
KVER=6.6.87
SRC="$ROOT/neuralscale/npu/$KVER/src"
OUT="$ROOT/neuralscale/npu/$KVER/enable_cdsp_$KVER.ko"

# The module this source builds, as tested on the device. npu-enable.sh carries the same
# value and refuses to load a file that does not match it.
DEVICE_TESTED=a06279d165713227cb8ee0e36967ccb83309278d814de34979953e5253815c1c

CLANG="${CLANG:-clang}"
LLD="${LLD:-ld.lld}"
OBJCOPY="${OBJCOPY:-llvm-objcopy}"
for tool in "$CLANG" "$LLD" "$OBJCOPY"; do
    command -v "$tool" >/dev/null || { echo "error: missing $tool" >&2; exit 1; }
done

WORK="$(mktemp -d)"
trap 'rm -rf "$WORK"' EXIT

# --target=aarch64-linux-gnu: the kernel-side ABI, not Bionic. -ffreestanding because the
# file includes nothing; -fno-stack-protector and -fno-builtin because there is no libc and
# no stack guard to call into.
#
# Compiled from inside the source directory with bare file names, because clang records the
# path it was given as the object's STT_FILE symbol: an absolute path would put this
# checkout's layout into a non-allocated section and change the archive's hash for a source
# that did not change. Relative names are what keeps the build byte-reproducible from any
# directory.
(
    cd "$SRC"
    "$CLANG" --target=aarch64-linux-gnu -ffreestanding -fno-builtin -fno-stack-protector -O2 \
        -c mod.c -o "$WORK/mod.o"
    "$CLANG" --target=aarch64-linux-gnu -c mod_meta.S -o "$WORK/mod_meta.o"
)
"$LLD" -r "$WORK/mod_meta.o" "$WORK/mod.o" -o "$WORK/enable_cdsp_kcfi.ko"

# .llvm_addrsig/.comment/.note.GNU-stack are LLVM bookkeeping the kernel module loader does
# not expect; toybox insmod walks the headers and faults on them.
"$OBJCOPY" --remove-section=.llvm_addrsig --remove-section=.comment \
    --remove-section=.note.GNU-stack "$WORK/enable_cdsp_kcfi.ko" "$WORK/enable_cdsp_own.ko"

SHA="$(sha256sum "$WORK/enable_cdsp_own.ko" | cut -d' ' -f1)"
BYTES="$(stat -c%s "$WORK/enable_cdsp_own.ko")"
TOOLCHAIN="$("$CLANG" --version | head -1)"

verify() {
    [ "$SHA" = "$DEVICE_TESTED" ] && return 0
    printf 'error: rebuilt image does not match the device-tested one\n' >&2
    printf '  built      %s (%s B)\n' "$SHA" "$BYTES" >&2
    printf '  tested     %s\n' "$DEVICE_TESTED" >&2
    printf '  toolchain  %s\n' "$TOOLCHAIN" >&2
    return 1
}

if [ "${1:-}" = "--check" ]; then
    printf 'built   %s (%s B, %s)\n' "$SHA" "$BYTES" "$TOOLCHAIN"
    printf 'tree    %s\n' "$(sha256sum "$OUT" 2>/dev/null | cut -d' ' -f1 || echo missing)"
    verify || exit 1
    exit 0
fi

if [ "${1:-}" != "--allow-unverified" ] && ! verify; then
    printf '  note       nothing written; pass --allow-unverified to write it anyway\n' >&2
    exit 1
fi

cp "$WORK/enable_cdsp_own.ko" "$OUT"
printf '%s\n' "$OUT"
printf '  bytes    %s\n' "$BYTES"
printf '  sha256   %s\n' "$SHA"
if [ "$SHA" = "$DEVICE_TESTED" ]; then
    printf '  matches  the device-tested module\n'
else
    printf '  note     %s\n' "unverified: npu-enable.sh still checks $DEVICE_TESTED"
fi
