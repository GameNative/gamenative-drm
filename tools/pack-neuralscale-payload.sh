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
#   $NS_DIR/app/src/main/assets/fsr4/               passes, weight packs, adsp skels
#   $NS_DIR/app/src/main/assets/fsr4_bridge/wl_xess_official.dll
#   $NS_DIR/app/src/main/jniLibs/arm64-v8a/libQnn*.so
#
# The bridge DLLs are **built, not copied**. The fork ships its own builds of those
# twelve names with the pre-rename `WINLATOR_FSR4_*` environment names, so a payload
# carrying them would ignore every setting the app exports. Only Intel's runtime is
# taken as a binary, because it is Intel's and cannot be rebuilt here.
#
# Layout is flat at the root for the QNN runtime (it is dlopen'ed by path from the
# layer, never through System.loadLibrary) with `adsp/` the one subdirectory kept:
# fsr4_qnn.c:ensure_adsp_path prepends <dir>/adsp to ADSP_LIBRARY_PATH, and flattening
# the skels would hand FastRPC the whole asset tree to scan by name.
#
# Normalised tar (sorted, fixed mtime, uid/gid 0) so identical inputs give a
# byte-identical archive and the printed SHA-256 is stable across rebuilds.
#
# Usage: tools/pack-neuralscale-payload.sh <version>
#   e.g. tools/pack-neuralscale-payload.sh 20261130.1
set -euo pipefail

GD_DIR="$(cd "$(dirname "$0")/.." && pwd)"
WS_DIR="$(dirname "$GD_DIR")"
GN_DIR="${GN_DIR:-$WS_DIR/GameNative}"
NS_DIR="${NS_DIR:-$WS_DIR/Winlator-NeuralScale}"

VERSION="${1:?usage: $0 <version>   e.g. 20261130.1}"
NAME="neuralscale-${VERSION}.tzst"
OUT_DIR="$GN_DIR/app/src/main/assets"

WIN="$GD_DIR/neuralscale/win"
NS_ASSETS="$NS_DIR/app/src/main/assets"
NS_JNI="$NS_DIR/app/src/main/jniLibs/arm64-v8a"

for d in "$WIN" "$NS_ASSETS/fsr4" "$NS_JNI"; do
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
CF="-O2 -shared -Wall -Wextra -Wno-unused-function -static-libgcc -I$WIN"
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

# Intel's XeSS 3.0 runtime, taken as a binary: our libxess.dll LoadLibraryA's it when
# the xess3 backend is selected (wl_xess3_direct.h:149), and it carries the Intel name
# so it can coexist with the facade that intercepts libxess.dll.
cp "$NS_ASSETS/fsr4_bridge/wl_xess_official.dll" "$STAGE/dll/"

# ---- 2. Passes, weight packs, and the adsp skels -----------------------------
# Copied wholesale: the layer walks GN_FSR4_DIR by name, so the tree must keep the
# fork's exact relative paths (fsr411_full/<preset>/pass-NN.spv, fsr412_lite/...).
# This also brings adsp/*Skel.so, which is why there is no separate skel step.
cp -a "$NS_ASSETS/fsr4/." "$STAGE/"

# ---- 3. The QNN userspace, flat at the root ----------------------------------
for n in libQnnHtp.so libQnnHtpPrepare.so libQnnHtpNetRunExtensions.so \
         libQnnSystem.so libQnnHtpV79Stub.so libQnnHtpV81Stub.so; do
    cp "$NS_JNI/$n" "$STAGE/$n"
done

find "$STAGE" -type f \( -name '*.so' -o -name '*.dll' \) -exec chmod 0755 {} +

mkdir -p "$OUT_DIR"
(
    cd "$STAGE"
    tar --sort=name --mtime='@0' --owner=0 --group=0 --numeric-owner \
        --format=gnu -cf - . | zstd -19 -T0 -q -o "$OUT_DIR/$NAME"
)

echo "$OUT_DIR/$NAME"
printf '  bytes    %s\n' "$(stat -c%s "$OUT_DIR/$NAME")"
printf '  sha256   %s\n' "$(sha256sum "$OUT_DIR/$NAME" | cut -d' ' -f1)"
printf '  members  %s\n' "$(tar --use-compress-program=unzstd -tf "$OUT_DIR/$NAME" | grep -vc '/$')"
