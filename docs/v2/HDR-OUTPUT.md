# HDR output — the container, the two clients, and where the colour stops

What an HDR frame actually is on this platform, what each client asks for, and the
one hop that is still converting it away. Every number here is read off a device,
and every row names the process, the log line or the dump it came from.

This document supersedes the parts of `docs/v1/16-hdr-verification-and-gaps.md`
that measurement has moved past; §7 lists exactly which of its claims no longer
hold. The v1 document remains the record of how the chain was built.

## 1. Provenance

| | |
|---|---|
| device | Odin 3, `3a59aa7b`, 1080×1920 portrait panel, 120 Hz |
| app | `app.gamenative` 1.4.2, installed 2026-12-13 01:03:57 |
| drm | the APK's `lib/arm64/libgamenative_drm.so` strips to the same hash as the tree artifact built from `fix/hdr-output-color` (`22de2ba`, `a817ebe`) — so the guest-PQ rule of PR #86 is what ran |
| payload | `20261213.1` |
| sessions | The Witcher 3 `STEAM_292030` 01:10–01:13; Ori 01:04–01:05; Professor Layton `STEAM_3384600` 2026-12-12 22:08–22:10 |

## 2. The container

HDR on Android is **HDR10**: 10-bit PQ on BT.2020. One buffer, four names:

| Layer | Name | Value |
|---|---|---|
| guest, DXGI | `DXGI_FORMAT_R10G10B10A2_UNORM` + `DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020` | — |
| Vulkan | `VK_FORMAT_A2B10G10R10_UNORM_PACK32` + `VK_COLOR_SPACE_HDR10_ST2084_EXT` | `64` + `1000104008` |
| AHardwareBuffer | `AHARDWAREBUFFER_FORMAT_R10G10B10A2_UNORM` (`RGBA_1010102`) | `0x2b` = 43 |
| DRM | `DRM_FORMAT_ABGR2101010` | `0x30334241` (`AB30`) |

Pixel: one 32-bit word, little-endian, `bits 31..30` alpha (never read),
`29..20` blue, `19..10` green, `9..0` red — 1024 steps per channel, `UNORM`, no
sRGB curve because PQ *is* the transfer function. Code value is PQ-encoded
luminance (ST.2084, `m1 = 2610/16384`, `c1..c3` per the spec):

| nits | 100 | 203 | 420 | 1000 | 10 000 |
|---|---|---|---|---|---|
| PQ | 0.5081 | 0.5807 | 0.6578 | 0.7518 | 1.0000 |
| code | 520 | 594 | 673 | 769 | 1023 |

SDR white is code 520; this panel's reported 420 nits is code 673.

Dataspace `0x09c60000` = `163971072` decomposes as standard `6` (BT.2020) |
transfer `7` (ST.2084) | range `1` (full).

Absolute brightness is **not** in the buffer. It lives in the PQ codes plus the
CTA-861.3 / SMPTE-2086 static metadata sent alongside — which is why changing a
title's declared nits cannot change the pixels (§7).

scRGB is the other shape and is not reachable here: it needs
`R16G16B16A16_SFLOAT` + `EXTENDED_SRGB_LINEAR_EXT`, and the scan-out pool only
serves 8 and 10 bits.

## 3. What the shim serves, and how each client picks

`served_surface_formats()` (`icd_shim/src/proxy.rs:11883`) serves nine pairs in an
HDR session, in this order: `(A2B10G10R10, PQ)`, `(A2R10G10B10, PQ)`,
`(8-bit, PQ)`, then the same three on sRGB, then on `EXTENDED_SRGB_LINEAR`. The
10-bit PQ pair is first because a first-match client takes the first entry
carrying the colour space.

The two clients pick differently, and both land on the same container:

- **DXVK** takes the first entry carrying the requested colour space, and only
  offers `G2084_NONE_P2020` at all when the backbuffer is 10-bit
  (`dxgi_swapchain.cpp:1022-1031` returns scRGB for an FP16 backbuffer and
  refuses PQ otherwise). Since we serve no FP16, a DXVK title has exactly one
  HDR option and takes it.
- **vkd3d-proton** matches the **exact** format/colour-space pair
  (`libs/vkd3d/swapchain.c:1406`), mapping
  `DXGI_FORMAT_R10G10B10A2_UNORM` → `VK_FORMAT_A2B10G10R10_UNORM_PACK32`
  (`utils.c:69`) and `G2084_NONE_P2020` → `VK_COLOR_SPACE_HDR10_ST2084_EXT`
  (`swapchain.c:1723`). No wildcard applies once the colour space is PQ, which
  is the v1 §4 defect: the shim used to publish only the red-high layout and
  vkd3d's exact match found nothing.

Which entry point a client uses is *not* a discriminator. DXVK prefers
`vkGetPhysicalDeviceSurfaceFormats2KHR` and falls back to the plain query when
`VK_KHR_get_surface_capabilities2` is not enumerated (`dxvk_presenter.cpp:1008`);
vkd3d 3.0.1 calls the plain query unconditionally (`swapchain.c:1406,1422`). The
shim forwards the driver's answer for that extension (`wsi_policy.rs:49`), so the
choice belongs to the driver, not the client. Both titles below drove the plain
query, `fmt>0 fmt2=0` — and the `proxy hb:` counters are process-wide across
every Vulkan client sharing the shim in one wine process tree (Steam's own UI
included), so they cannot be read as a per-title signal either.

## 4. Three titles, measured

| | Prof. Layton `STEAM_3384600` | Ori | The Witcher 3 `STEAM_292030` |
|---|---|---|---|
| client | vkd3d | DXVK (D3D11) | vkd3d (D3D12, `bin\x64_dx12\witcher3.exe`) |
| requested | `fmt=64 cs=1000104008` | `fmt=64 cs=1000104008` | `fmt=64 cs=1000104008` |
| images / min | 4 / 4 | 4 / 4 | 3 / 3 |
| present mode | fifo | fifo | fifo |
| route | `dr=direct`, `commits=1` | `dr=direct`, `commits=2` | `dr=direct`, `commits=3`, `fallback=0` |
| published fourcc | `0x30334241` | `0x30334241` | `0x30334241` |
| dataspace | `BT2020_PQ` | `BT2020_PQ` | `BT2020_PQ` |

All three reach `A2B10G10R10` + PQ + an `AB30` scan-out buffer, and all three do
it on the direct route with gamescope out of the pixel path.

**The Witcher 3's toggle is visible in the swapchain stream.** Four creates in
half a second:

```
01:10:40.644  1280x720 fmt=64 cs=0           min=3 mode=2   3 images
01:10:40.933  1280x720 fmt=64 cs=0           min=3 mode=2   3 images
01:10:41.100  1280x720 fmt=64 cs=1000104008  min=3 mode=2   3 images
01:10:41.154  1280x720 fmt=64 cs=1000104008  min=3 mode=2   3 images
```

The format never changes — a DX12 title that selects the 10-bit backbuffer keeps
it in both modes. Only `imageColorSpace` moves, `0` ↔ `1000104008`. An HDR
toggle is a colour-space change on an existing 10-bit surface, not a format
change; a build that keys "HDR" off the format alone would report HDR for a
title sitting in SDR. This is v1 §6 invariant 9, now observed on a vkd3d title.

## 5. What is on screen right now

The Witcher 3, in game, HDR enabled in the title's own menu (12-13 01:12):

```
swapchain     1280x720 fmt=64 cs=1000104008 min=3 mode=2, 3 images
route         dr=direct  acquires=6615  direct=6611  commits=3  fallback=0  cap=60
daemon        atomic: ADDFB2 1280x720 format=0x30334241 flags=0x2 mods=0x0
SF buffer     RGBA_1010102  dataspace 0x09c60000   w/h 1280x720  usage 0xb00
              req fmt 43   fourcc/mod 808665665/0   dataspace 0x0
              compressed false   3600.00 KiB   (= 1280 × 720 × 4 exactly)
SF layer      gndrm-scanout   CLIENT   ROT_90
              displayFrame [0 0 1080 1920]   sourceCrop [0 0 1280 720]
metadata      asc hdr metadata cta861_3=true smpte2086=true cap=true
```

The metadata line is from 01:04:36, the Ori session. The probe fires on *entry*
into PQ, and the layer never left PQ across the session boundary — the Witcher
3's SDR creates at 01:10:40 published no frames before the PQ creates at
01:10:41 — so no second line was due. It is the same daemon in the same app
process (PID 25973) throughout.

`3600.00 KiB` at 1280×720 is 4.00 bytes per pixel: linear, uncompressed,
modifier `0`, no UBWC. The 1080×1920 fit and the 90° rotation are
SurfaceFlinger's, on the client-composition target.

## 6. Where the colour stops

**The display is in a P3 SDR mode, so the composite target is SDR and our PQ
layer is converted into it.**

```
dumpsys SurfaceFlinger
  DisplayColorSetting: Managed
  Current color mode: ColorMode::DISPLAY_P3 (9)
  colorMode=DISPLAY_P3 (9) renderIntent=COLORIMETRIC (0) dataspace=DISPLAY_P3 (143261696)
  mDataspace=DCI-P3 sRGB Full range (143261696)
```

`143261696` = `0x088A0000` decodes as standard `10` (DCI-P3), transfer `2`
(sRGB), range `1` (full): wide gamut, **SDR transfer**. That is the dataspace
SurfaceFlinger renders the client-composition target in, so the layer arriving
as `BT2020 SMPTE 2084` is tone-mapped down into it. This is the conversion the
v1 §7 item was reaching for, and it is a better description than "the panel never
enters HDR mode": the panel's own mode is a separate question, and the composite
target's dataspace is what decides the picture.

SurfaceFlinger composites our layer itself (`CLIENT`) because it is
`ROT_90` over a 1080×1920 panel — a portrait-panel landscape layer is never
HWC-overlay eligible. HWC is where a BT.2020/PQ layer could have been handed to
the display with its dataspace intact; on the client path the target format is
chosen from the display, and the display is P3/SDR.

That is a property of the presentation geometry, not of the HDR plumbing. Every
hop we own is correct and the last hop we do not own converts.

## 7. Ruled out by measurement — do not re-test

| hypothesis | test | result |
|---|---|---|
| the guest's declared nits explain the wash | `HDRDisplayOutputNits` 420 vs 1000, same frame | pixel-identical (p5 106.5→106.6, saturation 0.153→0.151) |
| layer scale forces GPU composition | container `screenSize=1920x1080`, 1:1, no `toDisplayTransform` | identical: still `CLIENT`, still PQ→SDR |
| HDR static metadata is never issued | `asc_log!` → `log_always!` on the probe | issued: `cta861_3=true smpte2086=true cap=true` |
| the dataspace is tagged from the session | A/B on the guest-PQ rule | fixed; follows `imageColorSpace` |
| EDID primaries were Rec.709 under a BT.2020 claim | fixed in `edid.rs` | correct, but invisible to the guest — it receives no EDID at all |
| content-driven HDR helps | `gamescope_hdr_content_driven=true` | worse: panel SDR while the guest presents PQ; the direct route leaves gamescope `commits=1` |
| Wine can be given the EDID through the registry | `system.reg` splice then relaunch | Wine rebuilds the key; `"BAD_EDID"=hex:` returns |
| Wine's registry can be poked live | `wine reg` / `regedit /e` / `wine cmd` | no `reg.exe`/`cmd.exe` in the prefix; `EXIT=53` |
| `screencap` statistics can localise a PQ problem | v1 §5 | instrument-mediated; they describe, they do not localise |

Two corrections this document records against its own v1:

1. **"`ASurfaceTransaction_setHdrMetadata_cta861_3` is never called" is false.**
   It is called, once per entry into PQ. The probe that said otherwise was
   `asc_log!`, keyed on `GNDRM_LOG_DAEMON` *in the app's own process*, which no
   container environment can set. A probe that must be observable in a shipped
   session has to be `log_always!`.
2. **"`mActiveColorMode=0` proves the panel is SDR"** overreached. Three
   dumps disagree about the same display (§8). The defensible claim is the one
   in §6: the composite target's dataspace is P3/SDR.

## 8. Three instruments disagree about the panel

Read in the same minute, with the Witcher 3 presenting PQ:

| instrument | reading |
|---|---|
| `dumpsys display` → `mActiveColorMode` | `0`, `mSupportedColorModes=[0, 9]`, `hdrSdrRatio not_available` |
| `dumpsys SurfaceFlinger` → display colour | `Current color mode: ColorMode::DISPLAY_P3 (9)` |
| `dumpsys SurfaceFlinger` → DPU | `Current Color Mode: gamut 12 gamma 1 intent 1 Dynamice_range HDR`, `current dynamic_range: HDR`, `HDR Panel:true`, `PanelModeCaps 0x2`, `MaxBrightness 3413` |

DisplayManager says native mode `0`; SurfaceFlinger says mode `9` (P3); the
Qualcomm DPU says its dynamic range is HDR. At least one is stale, and none is a
clean read of "the panel is in its HDR mode".

Also note `mSupportedColorModes=[0, 9]` — the display advertises **no** HDR
colour mode. On Android the HDR signal is the *layer dataspace*, not a display
mode, so this is consistent with §6 rather than contradictory: there is no mode
to request, and whether the panel is driven in HDR is decided by what reaches
it.

**The decisive one-variable test, not yet run:** with the title presenting PQ,
flip the in-game HDR switch off and re-read those three lines unchanged. If
`Dynamice_range` and `Current color mode` move with the switch, the DPU line is a
live HDR indicator and the panel does enter HDR behind a client-composited
layer; if they do not move, the DPU line is static and §6 stands as the whole
explanation. Nothing else about HDR should be concluded before that reading.

## 9. Invariants

1. **The dataspace follows the guest's swapchain, never the session.**
   `direct_dataspace_is_pq(ten_bit, guest_pq)` (`gndrm-daemon/src/lib.rs:715`)
   is `ten_bit && guest_pq`, where `guest_pq` is
   `VkSwapchainCreateInfoKHR.imageColorSpace == HDR10_ST2084_EXT`, carried in
   `PresentRequest` as `PRESENT_REQ_GUEST_PQ` (`gndrm-uapi/src/wire.rs`). A
   shim that predates the flag sends none, and the frame publishes as SDR —
   wrong in the safe direction.
2. **The dataspace describes the encoding, not the bit depth.** 10-bit sRGB
   content publishes as sRGB. The Witcher 3's `cs=0` creates are exactly this
   case.
3. **A HDR toggle is a colour-space change, not a format change** (§4). Key
   nothing off the format.
4. **The pool's AHB format and the plane's advertised format follow
   `hdr_output_enabled()` together** — v1 §6 invariant 3, unchanged.
5. **The fourcc must name the channel order the buffer actually has.**
   `A2B10G10R10` (blue high) → `ABGR2101010`; `A2R10G10B10` (red high) →
   `ARGB2101010`. A mismatch survives to the screen as swapped red and blue.
6. **No FP16 surface format is advertised.** A pair the create path cannot
   serve is a lost picture, not a larger catalogue: DXVK takes it, the create
   is refused, and the client loops on the refusal.
7. **A probe that must be seen in a shipped session is `log_always!`**, never
   `asc_log!` (§7).

## 10. Open

- **The §8 A/B.** One reading, one variable, settles whether the panel is in
  HDR. Everything else here stands either way.
- **A landscape presentation** would let the same session be HWC-overlaid and
  would test §6 directly: if a non-rotated layer on a 1920×1080-equivalent
  geometry reaches a hardware plane and keeps its dataspace, the conversion is
  confirmed as geometry-driven. This device's panel is portrait, so it needs an
  external display or a panel-rotation change.
- **The buffer's own dataspace is `0`,** while the layer is `0x09c60000`
  (`fourcc/mod 808665665/0 … dataspace 0x0`). SF falls back to the layer
  dataspace and the picture is right, but it logs
  `gatherBufferInfo: Received unknown dataspace from gralloc` once per frame.
  Setting the AHB dataspace at allocation would remove the warning and the
  per-frame doubt. Cheap, cosmetic today, and it removes an instrument that
  currently cries wolf on every frame.
- **The composite target's storage qualifier** — `src/shaders/descriptor_set.h:47`
  declares `rgba8` for an `A2B10G10R10` target (v1 §7 cites `:48`; the
  declaration is on 47). Still true, still misdescribing the image on every
  path.
- **The blit store's exposure** — LINEAR/NEAREST/INTEGER/NIS over-expose while
  FSR/SGSR are correct (v1 §7). One observation decides it: move only
  `--hdr-sdr-content-nits` and see whether both paths move together.
- **`docs/v1/16-hdr-verification-and-gaps.md`** still says the metadata is never
  issued and that `mActiveColorMode=0` is the whole panel story; §7 of this
  document is the correction.
