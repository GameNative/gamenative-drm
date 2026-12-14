#!/usr/bin/env bash
# pack-neuralscale-payload.sh — produce the NeuralScale asset payload archive.
#
#   <GameNative>/app/src/main/assets/neuralscale-<version>.tzst
#
# Same convention as android/package-gamescope.sh in the gamescope repo: the sibling
# projects are expected next to this checkout, each overridable by the env var named
# beside it, and the archive is written straight into the app's assets so it ships in
# the APK and NeuralScalePayload.copyFromAssets finds it with no network round trip.
#
# Inputs, and nothing else:
#   $GNDRM_DIR/neuralscale/win/                     the twelve bridge DLLs, built here
#   $GNDRM_DIR/neuralscale/assets/                  passes and weight packs, vendored here
#   $GNDRM_DIR/neuralscale/qnn/                     the QNN userspace, stubs and skels
#
# The bridge DLLs are **built, not copied**. The fork ships its own builds of those
# names with the pre-rename `WINLATOR_FSR4_*` environment names, so a payload carrying
# them would ignore every setting the app exports.
#
# Layout is flat at the root for the QNN runtime (it is dlopen'ed by path from the
# layer, never through System.loadLibrary) with two subdirectories kept: `adsp/` for the
# skels, because fsr4_qnn.c:ensure_adsp_path prepends <dir>/adsp to ADSP_LIBRARY_PATH and
# flattening them would hand FastRPC the whole asset tree to scan by name, and `npu/` for
# the Odin 3 CDSP module and the two scripts that switch it, which the app runs as root
# through the vendor pserver binder.
#
# Normalised tar (sorted, fixed mtime, uid/gid 0) so identical inputs give a
# byte-identical archive and the printed SHA-256 is stable across rebuilds.
#
# Only one archive is ever live (NeuralScalePayload.ARCHIVE names exactly one
# version), so every neuralscale-*.tzst in the assets directory is dropped when a
# new one is written, the way android/package-gamescope.sh prunes its own.
#
# Usage: tools/pack-neuralscale-payload.sh <version>
#   e.g. tools/pack-neuralscale-payload.sh 20261130.1
set -euo pipefail

GD_DIR="$(cd "$(dirname "$0")/.." && pwd)"
WS_DIR="$(dirname "$GD_DIR")"
GN_DIR="${GN_DIR:-$WS_DIR/GameNative}"

VERSION="${1:?usage: $0 <version>   e.g. 20261130.1}"
NAME="neuralscale-${VERSION}.tzst"
OUT_DIR="$GN_DIR/app/src/main/assets"

# The app names exactly one version, and the prune below leaves exactly one archive
# on disk — so a mismatch here does not fail the build, it makes every launch try to
# download that version instead of reading the asset. Warn, do not refuse: bumping
# the Kotlin constant is a separate edit in the other repo.
KT="$GN_DIR/app/src/main/java/app/gamenative/neuralscale/NeuralScalePayload.kt"
if [ -f "$KT" ]; then
    KT_VER="$(sed -n 's/.*const val VERSION *= *"\([^"]*\)".*/\1/p' "$KT" | head -n1)"
    if [ -n "$KT_VER" ] && [ "$KT_VER" != "$VERSION" ]; then
        echo "warning: NeuralScalePayload.VERSION is $KT_VER, packing $VERSION" >&2
        echo "warning: the asset is unreachable until that constant matches" >&2
    fi
fi

WIN="$GD_DIR/neuralscale/win"

for d in "$WIN" "$GD_DIR/neuralscale/assets" "$GD_DIR/neuralscale/qnn/adsp"; do
    [ -d "$d" ] || { echo "missing input tree: $d" >&2; exit 1; }
done

CC="${CC:-x86_64-w64-mingw32-gcc}"
command -v "$CC" >/dev/null || { echo "missing compiler: $CC" >&2; exit 1; }

STAGE="$(mktemp -d)"
trap 'rm -rf "$STAGE"' EXIT
mkdir -p "$STAGE/dll"

# ---- 1. The twelve bridge DLLs, built from our own sources -------------------
# Our builds carry the post-rename GN_FSR4_* names and the ../src include fix, so the
# payload never depends on what the fork committed under assets/fsr4_bridge.
# `--no-insert-timestamp` zeroes the PE header's TimeDateStamp, which MinGW otherwise
# fills with the link time. `--disable-auto-image-base` stops binutils picking a
# pseudo-random preferred base per link (that choice shifts every relocated address, so
# it showed up as ~980 differing bytes spread through .text). Both are needed before the
# archive can be byte-reproducible, and the app pins the archive's SHA-256.
CF="-O2 -shared -Wall -Wextra -Wno-unused-function -static-libgcc -Wl,--no-insert-timestamp -Wl,--disable-auto-image-base -I$WIN"
build() { # <source> <def> <out> [extra ldflags]
    local src="$1" def="$2" out="$3" extra="${4:-}"
    # shellcheck disable=SC2086
    "$CC" $CF "$WIN/$src" "$WIN/$def" $extra -o "$STAGE/dll/$out"
}
build wl_ffx_bridge.c   wl_ffx_bridge.def        amd_fidelityfx_vk.dll     -lm
build wl_xess_bridge.c  libxess.def              libxess.dll               -lm
build wl_fsr23_bridge.c ffx_fsr3upscaler_x64.def ffx_fsr3upscaler_x64.dll  -lm
build wl_fsr23_bridge.c ffx_fsr2_api_x64.def     ffx_fsr2_api_x64.dll      -lm
build wl_ngx_bridge.c   nvngx.def                nvngx.dll                 -lm
build wl_nvapi_shim.c   nvapi64.def              nvapi64.dll
# The shipped aliases: byte-identical copies of the six binaries above.
for a in amd_fidelityfx_dx12.dll amd_fidelityfx_upscaler_vk.dll \
         amd_fidelityfx_upscaler_dx12.dll amd_fidelityfx_loader_dx12.dll; do
    cp "$STAGE/dll/amd_fidelityfx_vk.dll" "$STAGE/dll/$a"
done
for a in _nvngx.dll nvngx_dlss.dll; do cp "$STAGE/dll/nvngx.dll" "$STAGE/dll/$a"; done

# ---- 2. Passes, weight packs, and the adsp skels -----------------------------
# The passes and weight packs are staged from THIS repo, not from the fork: the layer
# loads them by relative path, so the set that ships has to be the set we have reviewed
# and can diff. neuralscale/assets/ is that set, and tools/check-neuralscale-assets.sh
# reports what has moved in the fork since it was taken.
#
cp -a "$GD_DIR/neuralscale/assets/." "$STAGE/"
mkdir -p "$STAGE/adsp"
cp "$GD_DIR/neuralscale/qnn/adsp/." "$STAGE/adsp/" -r

# ---- 2b. The handheld NPU switch (modules + scripts) -------------------------
# Each enable_cdsp_<kernel>.ko registers the CDSP platform device the vendor ships disabled;
# the scripts switch it with remoteproc's state file and start/stop Qualcomm's cdsprpcd.
# neuralscale/npu/<kernel>/src/ stays behind: it is in the repository, and the device has no
# use for it.
#
# The per-kernel directories travel into the payload as they are, because npu-enable.sh
# derives both of them from `uname -r` — npu/<kernel>/enable_cdsp_<kernel>.ko. The 6.6
# image is rebuilt here; the 5.15 one is a Kbuild product and is committed
# (tools/build-npu-module-5.15.sh rebuilds it against a matching tree).
echo "building the NPU module..." >&2
"$GD_DIR/tools/build-npu-module.sh" >/dev/null
mkdir -p "$STAGE/npu"
for k in "$GD_DIR/neuralscale/npu"/[0-9]*; do
    [ -d "$k" ] || continue
    kver=$(basename "$k")
    mkdir -p "$STAGE/npu/$kver"
    cp "$k/enable_cdsp_$kver.ko" "$STAGE/npu/$kver/"
done
cp "$GD_DIR/neuralscale/npu/npu-enable.sh" "$GD_DIR/neuralscale/npu/npu-disable.sh" "$STAGE/npu/"

# ---- 3. The QNN userspace, flat at the root ----------------------------------
# Sourced from neuralscale/qnn/ in this repo rather than the fork. The set is byte-
# identical for QAIRT 2.48.40 — that is what makes it safe to have taken it from the
# SDK — and keeping it here means the payload has one source of truth per file, with
# the stubs and skels pinned to the host libs they are validated against.
for n in libQnnHtp.so libQnnHtpPrepare.so libQnnHtpNetRunExtensions.so \
         libQnnSystem.so libQnnHtpV73Stub.so libQnnHtpV79Stub.so libQnnHtpV81Stub.so; do
    cp "$GD_DIR/neuralscale/qnn/$n" "$STAGE/$n"
done

# neuralscale/qnn/ carries three arches because the fleet has three: v73 (QCS8550 — Nova,
# RP6), v79 (8 Elite / Odin 3) and v81 (8 Elite Gen 5). All of it is QAIRT
# 2.48.40.260702151143, the build of the libQnnHtp.so beside it, and the tree is the only
# source: nothing here is fetched from the fork or from an SDK install.
#
# The pairing is the thing to keep intact. This host refuses a v73 stub/skel borrowed from
# the Android 13 firmware (deviceCreate 0x36b1 = 14001, INVALID_CONFIG) and accepts only a
# pair from its own distribution, so replacing one file of an arch without the other turns
# a working payload into one that fails on the handheld instead of here.

# ---- 4. The Vulkan layer, so the payload is self-contained -------------------
# Without it the app has nothing to point VK_LAYER_PATH at, and NeuralScale is
# silently off — the layer used to be reached through the *gamescope* payload's lib/
# directory, which made this feature depend on an unrelated payload being installed
# (and impossible on the X11 route, where there is no gamescope payload at all).
# The layer and its manifest share layer/, so VK_LAYER_PATH is that one directory.
echo "building the layer..." >&2
"$GD_DIR/tools/build-neuralscale.sh" >/dev/null
mkdir -p "$STAGE/layer"
cp "$GD_DIR/target/aarch64-linux-android/release/libVkLayer_gamescope_npu.so" "$STAGE/layer/"

# ---- 5. Stamp the DLLs as Wine builtins ---------------------------------------
# A DLL found in WINEDLLPATH that is not marked a builtin is discarded:
# virtual.c:4102 "found in WINEDLLPATH but not a builtin, ignoring" -> STATUS_DLL_NOT_FOUND.
# The mark is the 17 bytes "Wine builtin DLL\0" at file offset 0x40, which is what
# server/mapping.c:978 memcmps against mz.buffer (the 32 bytes after the 64-byte DOS
# header). Wine's own builtin DLLs carry it; a raw MinGW link does not.
#
# This is the whole difference between the bridges loading and not: without the stamp
# WINEDLLPATH is searched, the file is found, and the loader drops it. The fork does the
# same thing at install time (Fsr4NpuManager.installBuiltinOverrideDlls); doing it here
# means the extracted tree matches the archive byte for byte.
#
# Guarded by e_lfanew like the fork: 0x40+17 must sit below the PE header, or the write
# would corrupt it.
python3 - "$STAGE/dll" <<'PYSTAMP'
import struct, sys, pathlib
SIG = b"Wine builtin DLL\0"          # 17 bytes, NUL included: sizeof(builtin_signature)
for f in sorted(pathlib.Path(sys.argv[1]).glob("*.dll")):
    b = bytearray(f.read_bytes())
    e_lfanew = struct.unpack_from("<I", b, 0x3C)[0]
    if e_lfanew < 0x40 + len(SIG) or e_lfanew >= len(b):
        sys.exit(f"{f.name}: e_lfanew {e_lfanew:#x} leaves no room for the stamp")
    b[0x40:0x40 + len(SIG)] = SIG
    f.write_bytes(b)
    print(f"  stamped {f.name}", file=sys.stderr)
PYSTAMP

find "$STAGE" -type f \( -name '*.so' -o -name '*.dll' -o -name '*.sh' \) -exec chmod 0755 {} +
find "$STAGE" -type f -name '*.ko' -exec chmod 0644 {} +

mkdir -p "$OUT_DIR"

# Zip to a dotfile first so a failed or full-disk run cannot cost the archive that
# is already there: the prune below runs only once a complete archive exists.
PART="$OUT_DIR/.$NAME.part"
# A run killed mid-zstd leaves a .part behind, and the asset merger would package it.
rm -f "$OUT_DIR"/.neuralscale-*.tzst.part
(
    cd "$STAGE"
    tar --sort=name --mtime='@0' --owner=0 --group=0 --numeric-owner \
        --format=gnu -cf - . | zstd -19 -T0 -q -f -o "$PART"
)
# Only one payload is ever live, so drop stale archives before this one lands.
# Without this two builds a day apart both sit in the tree, and the APK carries
# 66 MB nothing can reach.
rm -f "$OUT_DIR"/neuralscale-*.tzst
mv "$PART" "$OUT_DIR/$NAME"

echo "$OUT_DIR/$NAME"
printf '  bytes    %s\n' "$(stat -c%s "$OUT_DIR/$NAME")"
printf '  sha256   %s\n' "$(sha256sum "$OUT_DIR/$NAME" | cut -d' ' -f1)"
printf '  members  %s\n' "$(tar --use-compress-program=unzstd -tf "$OUT_DIR/$NAME" | grep -vc '/$')"
