# In-game upscalers (NeuralScale) in a gamescope session

Status: **plan.** Nothing here is written, measured or shipped.

This is an **in-game DLL integration**, not an upscaler of ours and not
gamescope's built-in one. The game keeps doing exactly what it does today — it
asks for DLSS, FSR or XeSS at a render percentage it chose — and the DLLs
**substitute the algorithm behind that call**, running FSR 4 on the GPU or the
Qualcomm NPU and writing into the image the game is about to present. It is not
`-F fsr|nis|sgsr`, which resamples a finished composite after compositing and
answers a different question entirely (§3), and it is not a new stage in this
repo's frame path — §2 shows the frame path does not change at all.

Our stack's role is narrow: host it, plumb it, do not step on it. Every claim
about `Winlator-NeuralScale@a0ab6b0f` is read from its tree, its README, or its
author's public replies; every claim about ours names the file it comes from.

## 1. What the studied commit is

`a0ab6b0f` ("Add multi-backend upscaler suite (FSR 4.0.2/4.1.2 NPU & GPU, XeSS 3.0
DP4a, FSR 3.1) + VRAM override fix") is 167 files and ~20 k lines added to a
Winlator fork. Two directories matter here, and the split matters because the
halves have different portability:

- `app/src/main/cpp/fsr4npu_win/` builds the Windows DLLs that do the
  intercepting: `amd_fidelityfx_vk.dll`, `amd_fidelityfx_dx12.dll`, `nvngx.dll`,
  `nvapi64.dll`, the FSR 2/3 upscaler stubs and a XeSS bridge — all x86_64 PE,
  all loaded into the game's process through `WINEDLLPATH` +
  `WINEDLLOVERRIDES`. Guest-side; our stack cannot reach in and does not need to.
- `app/src/main/cpp/fsr4npu/` builds **one** Android library,
  `libVkLayer_winlator_fsr4_npu.so`, a Khronos loader layer named
  `VK_LAYER_WINLATOR_fsr4_npu`, installed to
  `<imagefs>/share/vulkan/implicit_layer.d`. It is the *executor*: the bridge
  asks, the layer runs the passes.

The layer does three jobs, and only the third is novel. It **enables** the
Vulkan features a desktop-class upscaler needs — `VK_KHR_shader_integer_dot_product`,
`shader_float16_int8`, `8bit_storage`, `16bit_storage`, `buffer_device_address`,
`VK_EXT_descriptor_buffer`, `VK_EXT_mutable_descriptor_type`,
`VK_KHR_compute_shader_derivatives`,
`VK_ANDROID_external_memory_android_hardware_buffer` — by augmenting the game's
`vkCreateDevice`, retrying with the game's original feature list if that fails
(`fsr4_layer.c:1114`). It **spoofs** RDNA 4 or RTX 2060 so a game unlocks its
upscaler menu. And it **executes** the seam below.

### The seam

The bridge DLLs create two ordinary Vulkan objects and the layer recognises both
by shape, not by name (`fsr4_seam_proto.h`):

| object | size | recognition |
|---|---|---|
| mailbox | 8192 B (`WLFSR4_MAILBOX_BYTES`) | a mapped buffer whose first word is `WLFSR4_MAILBOX_MAGIC`, found at `vkCreateBuffer`/`vkMapMemory` |
| doorbell | 720 B (`WLFSR4_MARKER_BYTES`) | a `vkCmdUpdateBuffer` of exactly 16 B at offset 0 whose payload is `DOORBELL`/`HELLO`/`TELEMETRY` |

`WlFsr4Mailbox` carries four 256-byte `WlFsr4FrameDesc` slots (protocol version
2, `WLFSR4_SLOTS` 4) and a live-control word the UI writes into. The frame
descriptor is what a temporal upscaler needs:

```
frame     seq, flags, api_source, preset_hint, quality_mode
images    color, depth, motion, output   (VkImage + view + format + layout + w/h + aspect)
geometry  render_w/h, output_w/h
camera    jitter_x/y, mv_scale_x/y, pre_exposure, near/far/fov_y, frame_time_ms
```

The doorbell rides `vkCmdUpdateBuffer`, so it is recorded **inside the game's
command buffer**: the upscale dispatch is written into the same stream right
after the game's frame, with no CPU handshake, no extra submit and no fence. The
layer answers by storing an ack word (`seq | WORK | NPU_ACTIVE`) back into the
mailbox, which the bridge polls.

This is the design decision worth copying: the transport is a plain buffer write
the guest issues anyway, which is why it survives Wine, DXVK and vkd3d without
any of them knowing it exists.

The target image is the game's, not ours. `f.output` is filled from the FFX
call's output resource (`wl_ffx_bridge.c:531`), from NGX's `"Output"`
(`wl_ngx_bridge.c:652`), from XeSS's `pOutputTexture` (`wl_xess_bridge.c:799`).
That single fact is what §2 turns into.

Because the layer reads the mailbox's control word at every doorbell, the backend
is **switchable mid-game from the sidebar** with no restart — sync/async and
sharpness too — and the layer publishes its live state to `winlator_fsr4_ctrl`
for a HUD showing the active backend, `render → output`, and per-frame GPU and
NPU milliseconds. A per-container setting only ever *seeds* that word.

### The backends behind it

One `wl_fsr4_pipe_dispatch(p, cb, frame, cfg, out)` call picks between seven
backends (`fsr4_seam_proto.h`, `WL_FSR_BACKEND_*`):

| # | backend | where it runs | shape |
|---|---|---|---|
| 0 | FSR 3.1 | Adreno, compute | 3 passes (`fsr3_prepare`, `fsr3_accumulate`, `fsr3_rcas`), size-agnostic |
| 1 | XeSS 3.0 DP4a | guest's own `libxess.dll` | passthrough, telemetry only |
| 2 | FSR 4.0.2 INT8 | Hexagon HTP | 103-op U-Net, compiled on device by `libQnnHtpPrepare.so`, cached |
| 3 | FSR 4.1.2 Lite INT8 | HTP or Adreno | 11 passes around a 31-op network, 27 392 B weights, 25 027 392 B scratch |
| 4 | FSR 4.1.1 Full INT8 | HTP or Adreno | 28 passes, 20 880 256 B scratch |
| 5, 6 | 4.1.2 Lite / 4.1.1 Full | Adreno DP4a | as above on the GPU |

`FSR 4.1.1 Full (NPU)` is not a fourth model: without the external BananaNative
v81 pack it runs 4.1.2 Lite on the NPU. The author's ranking, from his replies in
the thread, puts 4.1.2 Lite NPU first for fidelity with no graphical issues, FSR
3.1 second on cost/quality but still artifacty in some titles, XeSS third because
it "tanks performance on some games", 4.1.1 Full GPU last.

Two properties decide most of what follows:

- **Every FSR 4 path is 1920×1080 out, fixed.** `fsr4_builtin.c` hardcodes
  `BI_OS_W/BI_OS_H` (1920/1080); `fsr412_lite.c` is `L4_OUT_W/H = 1920/1080`
  with a 960×540 network and a 645×360 minimum render size; `fsr411_full_gpu.c`
  is `F411_UW/UH = 1920/1080`. A smaller output pays one extra linear scale; a
  *render* size below the model's minimum is not representable.
- **Only FSR 3.1 is size-agnostic**, and every other path degrades to it — so an
  unsupported device or a missing extension never crashes and never goes black,
  it silently gets the weakest upscaler. That fallback is why stage 1 is
  low-risk.

Those two sizes are not the same size, and confusing them is easy because the
layer's own constants are unqualified. **Render** is what the game asks the
upscaler for — `frame->render_w/h`, the resolution the game actually draws at,
and the number the 645×360 minimum applies to. **Output** is `frame->output_w/h`,
the image the game is about to present, which in this route is its swapchain
image and therefore the size the shim can see. FSR 4 renders at a fixed 1920×1080
internally and blits to whatever the output is, so a 720p output costs one extra
linear scale and nothing else; a *render* size below the minimum is the case that
cannot be served, and only the guest knows it.

### Which devices get the NPU

The fork's README carries an explicit arch table, and it maps onto this fleet
without a surprise:

| SoC / GPU | Hexagon | NPU backends | GPU backends |
|---|---|---|---|
| 8 Elite Gen 5, Adreno 840 | v81 | out of the box (`V81` skel bundled) | yes |
| **8 Elite, Adreno 830 — Odin 3** | **v79** | **out of the box (`V79` skel bundled, graph compiled on device)** | yes |
| 8 Gen 3 / 8s Gen 4, Adreno 750 / 825 | v75 | falls back to GPU (needs a `V75` skel + stub) | yes |
| **8 Gen 2 / 8s Gen 3, Adreno 740 — Nova, RP6** | **v73** | **falls back to GPU (needs a `V73` skel + stub)** | yes |
| Adreno 730 / 6xx / Mali / Xclipse | v69 or none | falls back | needs DP4a + FP16 + INT8 |

One unit we own is a first-class NPU target (Odin 3), two are GPU-only by design
(Nova and RP6 on Adreno 740 with Turnip), and the MTK/Mali unit is not in the
table at all. `fsr4_qnn.c` hardcodes `vtcmSizeInMB = 8` and a `v81/` cache
folder, which is exactly why v73/v75 fall back; the README's contributor guide
turns closing that into a mechanical job — per-arch cache path, per-arch VTCM
cap, matching `libQnnHtpV7{3,5}Stub.so` + skel.

### What the NPU needs

`fsr4_qnn.c` is a QNN HTP runtime manager, not a shader path. It `dlopen`s
`libQnnHtp.so` (trying the `sphal` namespace first, so the vendor `libcdsprpc.so`
resolves), loads the arch stub, pushes skel and `.cat` files onto
`ADSP_LIBRARY_PATH`, and selects a power corner (`QNN_HTP_VCORNER_*`) from a
user setting. Graphs land in `filesDir/fsr4/v81/` as `nf4_k1h.bin` (2×) and
`nf4up_k1h.bin` (3×); the built-in path compiles its 103-op graph on a background
thread and caches it.

What ships in the tree is more than its own README admits: two HTP skels
(`libQnnHtpV79Skel.so` 11.7 MB, `libQnnHtpV81Skel.so` 12.6 MB), both `.wpack`
graphs, `weights.bin`, all the SPIR-V. What does *not* ship is the QNN userspace
— `libQnnHtp.so`, `libQnnSystem.so`, the stubs, the `.cat` signatures — staged
from the user's own copy into app-private storage and 0755'd, because FastRPC
will not load a skel it cannot execute.

## 2. What this changes in our frame path: nothing

The upscale writes into `frame->output`, and in our route that image is the
guest's swapchain image, which the shim already allocates from the daemon's pool
— `slot_init` calls `crate::scanout::allocate` and stores the returned `ino` and
`stride` (`icd_shim/src/proxy.rs:12448`), and `slot_init_ahb` does the same with
`allocate_ahb` (`:12760`). So the target is a buffer the presenter knows by
inode before the first frame is drawn.

That single fact removes almost everything a "stage" would normally have to
integrate with:

| concern | effect |
|---|---|
| producers | unchanged — the game's own submit does the work |
| release tickets | unchanged — no extra buffer enters or leaves `on_buffer_release` |
| ring / `SC_FRAMEGEN_IMAGES` | unchanged — no extra slot |
| pacing / latch grid | unchanged — the frame still arrives once, just later in its own command buffer |
| present mode | unchanged — the upscaler offers no opinion |
| scan-out / ASC publish | unchanged — same inode, same buffer |

What is left is plumbing, and it is all app-side: the layer manifest in the
imagefs, `WINEDLLPATH`/`WINEDLLOVERRIDES` for the bridge DLLs, the
`ADSP_LIBRARY_PATH` for the QNN half, an asset pack from user storage, and one
settings seed. None of it is written here.

The seed exists for one reason, and it is worth being precise about what it can
and cannot say. The shim sees the guest's swapchain extent, so it can report
whether the **output** matches the model's fixed 1920×1080 (§1) — a 1080p output
is a straight blit, anything else pays one linear scale. It cannot see the
**render** size, so it cannot know whether the model's minimum is respected, and
it cannot know whether the game calls an upscaler at all: that is decided inside
the guest, by a DLL the game may never load. A line saying "this session hosts an
upscaler" would therefore be a claim about a setting, not about anything running.
What the census may say is the seed and the extent.

The one thing that does change is **frame cost**, and the rule that governs it is
already this repo's: the cap is a rate, not a phase (`limits.rs`). An upscale
that lengthens the frame does not move the rate the guest acquires at, and the
limiter must not be re-derived from the measured frame time or it starts chasing
the upscaler.

## 3. The one place gamescope enters: its own device

gamescope creates its own `VkInstance` (`src/rendervulkan.cpp:3638`) and inherits
the session environment, including the `VK_LAYER_PATH` that points at the
imagefs's `implicit_layer.d` (`BionicProgramLauncherComponent.java:370`, appended
per container by `LsfgVkManager`). An implicit layer in that directory is
therefore discovered by gamescope's own instance, not only by the guest's — and
this layer's first job is augmenting `vkCreateDevice`.

That is the exact failure mode `LsfgVkManager.disableLayer()` exists for with the
X11 LSFG layer, and doc 17 records why it was banned: a failed device init took
gamescope's `vkCreateDevice` with it. Any integration either keeps the layer out
of gamescope's process or makes it inert there — probe P6, not an assumption.

That is the whole of it.

### `-F` is not this feature, and this feature is not `-F`

An earlier draft of this document claimed a second gamescope entry: that
gamescope still scales the window to the session's output, so `-F fsr|nis|sgsr`
had to go to `linear` while an upscaler was on. That was wrong, and worth
recording as wrong, because it is the confusion this feature invites.

The two are at different stages and take different inputs:

| | the game's upscaler (this integration) | gamescope's `-F` |
|---|---|---|
| where | inside the game's command buffer, at the vendor API call | after compositing, in gamescope's render pass |
| input | colour, depth, motion vectors, jitter, camera — the full frame descriptor | one finished RGBA (or YCbCr) composite |
| what it scales | render resolution → the game's own output image | the window / session output → the panel's output |
| chosen by | the game's own quality menu | the QuickMenu |

The seam does not add upscaling to a game. It **substitutes the algorithm behind
the upscaler the game already calls**: the game still picks its render percentage
and still asks for DLSS, FSR or XeSS, and what runs is FSR 4 on the GPU or the
NPU. `-F` answers a different question — how to show a window that is not the
panel's size — and would do its job identically whether the game upscaled well,
upscaled badly, or never upscaled at all.

Two consequences follow, and both cut against the rule the earlier draft
proposed:

- Where the session presents 1:1 — output size equal to the window size, which is
  what `EXTRA_OUTPUT_RESOLUTION = off` does by default — gamescope resamples
  nothing and `-F` performs no work. A "force linear" rule changes nothing there,
  which is why it looked harmless in the common case.
- Where the session's output is deliberately below the panel, gamescope's scale is
  real work the user asked for, and taking its filter away costs quality they
  chose. Forcing `linear` on a title that never calls an upscaler API would be a
  pure regression: it removes the only scaling filter the session had, on behalf
  of a feature that is not running.

So there is no rule. The two settings are independent, and a session that runs
both sharpening stages is the user's own configuration, visible in the QuickMenu.
What this integration must not do is decide it on their behalf.

## 4. The input problem, and why the DLLs are the feature

Temporal upscaling needs colour, depth, motion vectors, the projection jitter the
game applied, exposure and near/far. Of those, **only the game has jitter**, and
jitter is what makes the algorithm worth running: the resolve integrates several
sub-pixel-shifted frames into one, and a stage that invents zero jitter
accumulates history without new information.

The thread is specific about which call to intercept, and it is not FSR: Red Dead
Redemption 2 works by **spoofing DLSS and selecting DLSS in the game's own menu**,
because "FSR 2 inside RDR2 does not have the motion vectors needed". So the seam
is only as good as the vendor API the title already calls, and the ladder for MVs
is DLSS > FSR 3/4 > FSR 2 — which is what `nvngx.dll`, `nvapi64.dll` and the
`nvngx`/`nvapi` overrides are for.

This is also why there is no host-side fallback worth building. What our stack
could do without the DLLs — FSR driven from the present worker with no MVs, zero
jitter and a constant depth, or flow-derived MVs from `liblsfg_engine.so` with no
depth and no jitter — is a temporal accumulate that is sharp on static content and
smears on camera motion, i.e. worse than gamescope's FSR 1.0 at the same cost.
**The DLLs are not glue around this feature; they are the feature.** What we
integrate is the seam and the layer, and the thing we must not do is reimplement
it badly.

The corollary for scope: a title that calls no upscaler API gets nothing from
this, and that boundary is hard. Titles on FSR 2 get MVs of insufficient quality.
Titles on DLSS, FSR 3+ or XeSS are the target set.

## 5. Probes

Cheap, read-only, and each decides a branch. None is a build.

| # | question | how it is settled | if the answer is no |
|---|---|---|---|
| P1 | is the unit's Hexagon arch one the fork bundles (v79 = Odin 3, v81)? | the README's table and the unit's SoC id | NPU is the v73/v75 port, not a package |
| P2 | does QNN load in the guest process and report a device? | the fork's own log lines from `fsr4_qnn.c` | NPU backends off; GPU backends only |
| P3 | does that process hold an fd on a FastRPC node? | `/proc/<pid>/fd` while a QNN context is alive | same as P2 |
| P4 | which of the layer's nine extensions does our shim already pass to the guest? | one session, the shim's per-process feature line | the missing ones become our decision, not the layer's |
| P5 | does the guest reach our ICD with the layer in front of it? | one game, one launch, `last_gpu_us` in the mailbox | the layer cannot be used under our route at all |
| P6 | does gamescope's own `vkCreateDevice` survive the layer? | the session reaches the compositor | the layer is kept out of gamescope's process (§3) |
| P7 | does a DLL-override install survive a session and a container switch? | `WINEDLLOVERRIDES` and `WINEDLLPATH` read back from the guest env | the bridge never loads and the layer idles |

P5 and P7 are the ones that would sink this quietly: a layer that is discovered
but never doorbelled looks identical to a working install from the outside.

## 6. Staged plan

**Stage 0 — probes.** P1–P7, one session each on Odin 3, Nova and RP6 — Odin 3
first, because it is the only NPU-capable unit we own. The deliverable is a row
per device. No code.

**Stage 1 — package and plumb, do not port.** If P5 and P7 pass, the fork's two
halves ship as-is: the layer `.so` plus its manifest in `implicit_layer.d`, the
bridge DLLs into the prefix's `WINEDLLPATH` with `WINEDLLOVERRIDES`, the asset
pack from user storage, and `ADSP_LIBRARY_PATH` for the QNN half. The app-side
work is a per-container seed (backend class, sync/async, sharpness) and a way to
stage the user-supplied QNN runtime; live switching stays the layer's own control
word, because that is what the mailbox is for. Nothing in `gamenative-drm`
changes: §2's table is the whole story. Nothing in gamescope changes either —
`-F` keeps whatever the user set (§3).

**Stage 2 — contingency only.** If P5 fails — the layer cannot live above our ICD
with winevulkan in the way — the seam consumer moves into the shim instead: hook
`vkCmdUpdateBuffer`, recognise the doorbell and mailbox, and dispatch into the
guest's command buffer from there. Shape it like `liblsfg_engine.so` (leaf
library, 16-symbol allowlist, host table) for the reason doc 17 gives: the ICD's
export gate (`tools/check-exports.sh`) admits three Khronos entry points and
nothing else. This is a large cost for one benefit — not depending on layer
discovery — so it is a contingency, not a stage to start.

**Stage 3 — NPU on the Adreno 740 units.** Only if stage 1's HUD shows the GPU
backends worth having and the v73 recipe is as mechanical as the README claims.
It needs no new algorithm, and it is the only way this feature reaches more than
one unit we own.

## 7. Invariants

- **The cap is a rate, not a phase.** The upscale lengthens the frame; the gate's
  period still comes from `limits.rs` and the panel.
- **The target image stays the guest's.** No pool change, no ring change, no new
  release ticket. An integration that wants to write into a different buffer has
  stopped being an in-game upscaler.
- **One regulator, and one budget.** With LSFG on, generated frames must not each
  be upscaled by a second stage running its own grid; flow runs on the *output*
  resolution, so upscaling first raises the cost of every generated frame. The
  multiplier and the upscaler compete for the same milliseconds.
- **Present mode.** The served mode is the guest's (doc 15); an upscaler offers
  no opinion about it and must not force `MAILBOX` the way generation does.
- **One owner for feature advertisement.** The layer's nine extensions are a
  request; what the guest's device actually has is `advertise.rs`'s decision. Two
  deciders in series is how a title ends up with a feature enabled but not
  implemented.
- **gamescope's filter is the user's.** `-F` is a compositor-side resample at a
  different stage from this integration (§3). Neither the upscaler's presence nor
  its absence may change it, and the upscaler's own RCAS strength is a separate
  control with its own scale, not a second use of `--fsr-sharpness`.
- **Colour.** sRGB and the HDR path (`GNDRM_HDR`) have to reach the frame
  descriptor (`WLFSR4_FLAG_SRGB_OUT`/`HDR` exist for exactly this) or the session
  loses its colour management silently.

## 8. Settings, artifacts, licensing

| item | source | notes |
|---|---|---|
| Backend choice | per-container **seed**, live override in-session | the seven IDs are `WL_FSR_BACKEND_*`; expose three classes (off / GPU / NPU) and let the layer rank within a class |
| Sync vs async | per-container, switchable live | same-frame wait (low latency) or one frame pipelined, as `npu_sync` |
| Sharpness | the upscaler's own control | RCAS inside FSR 4, 0–1000 on the wire; gamescope's `--fsr-sharpness` stays with the QuickMenu's filter row and the two never share a value |
| Layer + manifest | shipped, if stage 1 is taken | GPL-3, same licence family as this repo |
| Bridge DLLs | built from `fsr4npu_win/` with MinGW | they are the feature, not glue |
| HTP skels, `.wpack` graphs, weights, SPIR-V | already in that tree | Qualcomm redistributables plus AMD MIT; all of it belongs in `THIRD_PARTY_NOTICES` |
| QNN userspace (`libQnnHtp.so`, `libQnnSystem.so`, stubs, `.cat`) | **user-supplied**, staged into app-private storage | not redistributable |

Permission is settled. Asked in that thread whether GameNative could take it, the
author answered "not at all! just add some credits and feel free to implement
it" — the obligations are attribution and the notices above, not a licence
negotiation.

## 9. What would make us drop it

- **P7 fails, or the override is fragile.** No bridge DLL, no seam, no feature:
  the game keeps the upscaler it ships, and nothing else in the session changes.
- P2 fails on Odin 3 — the only NPU-capable unit we own. Then this is a GPU-only
  feature, and its case rests on beating **the upscaler the game already calls**
  (DLSS, FSR 2/3, XeSS) rather than on anything about gamescope: FSR 4 Lite on
  Adreno against a title's own XeSS is a much narrower win than against nothing,
  and on some titles it is no win at all.
- P5 and P6 both fail: the layer cannot live in our route and cannot be kept out
  of gamescope, and stage 2 is the only path left. That is disproportionate to
  the benefit.
- Stage 1 ships and the measured cost at the panel's resolution on Adreno 740
  exceeds the frame time the panel leaves (doc 12): the upscaler costs the frames
  it is meant to buy.
- **Power does not fall.** The thread's sharpest objection, left unanswered: on
  Android the limit is often the package's total draw, so moving work to the NPU
  can raise total power even while it frees the GPU. One user reports a large
  heat improvement; that is one report. The deciding measurement is package power
  at matched fps, not fps at matched settings — the same discipline as every
  other rate claim in this repo.

## 10. Non-goals

- **A gamescope-side upscaler of ours.** `-F fsr|nis|sgsr` already ships and the
  app already selects it; a second spatial implementation would be a maintenance
  regression with no visible difference. It is also not a substitute for this
  feature — it scales a finished composite, which is the one thing an in-game
  upscaler cannot do, and it can see none of the inputs one needs (§3). The same
  argument covers Qualcomm's own spatial scaler, which a commenter raised and the
  author had not considered.
- Reimplementing the upscaler in this repo's frame path. Stage 2 is the only
  exception, and only as a contingency.
- An upscaler in the daemon. It has no Vulkan device and sees the composite after
  gamescope has scaled it.
- XeSS 3.0 passthrough: a telemetry-only path in the studied commit — the guest's
  own `libxess.dll` does the work, and the author's testing has it costing more
  than it returns in some titles.
- Driving the seam from DXVK or vkd3d. Neither exposes MVs, depth or jitter to
  anything below them.
- Changing the present model, the ring, or the limiter to accommodate an
  upscaler. If an integration needs one of those changed, it is no longer an
  in-game upscaler.
