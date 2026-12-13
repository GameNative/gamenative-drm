#!/usr/bin/env bash
# build-npu-module-5.15.sh — build neuralscale/npu/5.15.123/enable_cdsp_5.15.123.ko.
#
# The Odin 3 module next door is hand-assembled (mod.c + mod_meta.S) because that GKI has
# no headers to build against. This one is the opposite case: the Retroid Pocket Nova runs
# an Android 13 / 5.15.123 kernel, and a hand-assembled image for it faults in
# flush_module_icache at insmod — the loader wants the section layout Kbuild produces. So
# this builds the module the ordinary way, against a kernel tree of the same major version,
# with the target kernel's symbol CRCs supplied through KBUILD_EXTRA_SYMBOLS.
#
# Order matters: modules_prepare has to run first, and on a host without bc the kernel's
# timeconst.h rule fails — the tree's Kbuild line has to be pointed at a python version of
# kernel/time/timeconst.bc. See docs/v1/25-neuralscale-upscaling.md for the full recipe.
#
# Usage: tools/build-npu-module-5.15.sh <kernel-tree>
#   <kernel-tree>  a configured, modules_prepare'd 5.15 arm64 tree (see the doc)
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
KVER=5.15.123
SRC="$ROOT/neuralscale/npu/$KVER/src"
OUT="$ROOT/neuralscale/npu/$KVER/enable_cdsp_$KVER.ko"
TREE="${1:?usage: $0 <kernel-tree>}"

[ -f "$TREE/include/generated/autoconf.h" ] ||
    { echo "error: $TREE is not modules_prepare'd" >&2; exit 1; }

WORK="$(mktemp -d)"
trap 'rm -rf "$WORK"' EXIT
cp -a "$SRC/." "$WORK/"

make -C "$TREE" M="$WORK" ARCH=arm64 LLVM=1 \
    KBUILD_EXTRA_SYMBOLS="$WORK/kern.symvers" modules >/dev/null

cp "$WORK/enable_cdsp_kcfi.ko" "$OUT"
printf '%s\n' "$OUT"
printf '  bytes    %s\n' "$(stat -c%s "$OUT")"
printf '  sha256   %s\n' "$(sha256sum "$OUT" | cut -d' ' -f1)"
printf '  vermagic %s\n' "$(strings -a "$OUT" | sed -n 's/^vermagic=//p')"
