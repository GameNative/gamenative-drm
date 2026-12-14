# In-game upscalers (NeuralScale) in a gamescope session

Status: **adopted.** §6 is the placement of every artefact across the two repos;
the code lands as it is written, and hardware verification is carried as the
named debts in §5 rather than as gates.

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
  all loaded into the game's process through `WINEDLLPATH` + (as Wine builtins — §6.2)
  `WINEDLLOVERRIDES`. Guest-side; our stack cannot reach in and does not need to.
- `app/src/main/cpp/fsr4npu/` builds **one** Android library,
  `libVkLayer_gamescope_npu.so`, a Khronos loader layer named
  `VK_LAYER_GAMESCOPE_npu`, installed to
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

`WlFsr4Mailbox` carries four 336-byte `WlFsr4FrameDesc` slots (protocol version
3, `WLFSR4_SLOTS` 4) and a live-control word the UI writes into. The frame
descriptor is what a temporal upscaler needs:

```
frame     seq, flags, api_source, preset_hint, quality_mode
images    color, depth, motion, output, reactive, exposure
          (VkImage + view + format + layout + w/h + aspect + subrect origin)
geometry  render_w/h, output_w/h
camera    jitter_x/y, mv_scale_x/y, pre_exposure, near/far/fov_y, frame_time_ms
```

`reactive` and `exposure` are optional and zero when the game does not offer
them: the first is DLSS's `BiasCurrentColorMask` (or an FFX reactive mask),
which is what stops disoccluded geometry from trailing, and the second is a
1x1 exposure texture, which lets a pipeline skip deriving one. `subrect_x/y`
is the origin of the used region inside an image, because a game may pack the
upscale into the corner of a larger texture. The descriptor is 336 bytes since
protocol 3; it was 256 before, and the mailbox had to grow with it, which is
why the two numbers are only ever changed together.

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
(`wl_ngx_bridge.c:652`), or from XeSS's `pOutputTexture` (`wl_xess_bridge.c:783`).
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
| 3 | FSR 4.1.2 Lite INT8 | HTP or Adreno | 11 passes around a 31-op network, 27 392 B weights, 25 027 392 B scratch |
| 4 | FSR 4.1.1 Full INT8 | HTP or Adreno | 28 passes, 20 880 256 B scratch |
| 5, 6 | 4.1.2 Lite / 4.1.1 Full | Adreno DP4a | as above on the GPU |
| 7 | Snapdragon GSR 2 | Adreno, compute | 3 passes (`sgsr2_convert`, `sgsr2_activate`, `sgsr2_upscale`) + RCAS, size-agnostic |
| 8 | Automatic | whatever the ladder picks | see the tuning section |

Ids 1 and 2 are gaps, not backends: 1 was XeSS 3.0 and 2 was FSR 4.0.2, both retired. Neither
id is defined, so nothing can produce them. The spellings still parse — `xess` lands on FSR 3.1,
and `fsr4_0_npu` / `fsr4_npu` / `fsr4` / `npu` land on 4.1.2 Lite NPU, which superseded 4.0.2 on
every unit we serve — and the app sends any value it no longer recognises to Automatic rather
than leaving the feature silently off.

`FSR 4.1.1 Full (NPU)` is not a fourth model: without the external BananaNative
v81 pack it runs 4.1.2 Lite on the NPU. The author's ranking, from his replies in
the thread, puts 4.1.2 Lite NPU first for fidelity with no graphical issues, FSR
3.1 second on cost/quality but still artifacty in some titles, 4.1.1 Full GPU
last.

**SGSR 2 is the one backend with no fixed target.** Every FSR 4 path renders into
1920×1080 internally and blits out, so a container of any other size runs them with one
linear scale rather than not at all — above 1080p that scale only magnifies what the model
produced, which is a quality ceiling rather than a refusal; `sgsr2_gpu.c` takes `renderSize`/`displaySize` as data,
dispatches at `(dim + 7) / 8`, and rebuilds its targets in `s2_ensure_targets`
whenever a dimension changes — including mid-session, so a game that moves its
render size keeps working. It reads a reactive mask and the game's exposure
texture, which is what the proto-3 frame descriptor added. Its three passes and
the RCAS pass are 57 804 B of prebuilt SPIR-V, vendored under `neuralscale/assets/`
with no build rule in either tree.

Two properties decide most of what follows:

- **Every FSR 4 path is 1920×1080 out, fixed.** `fsr4_builtin.c` hardcodes
  `BI_OS_W/BI_OS_H` (1920/1080); `fsr412_lite.c` is `L4_OUT_W/H = 1920/1080`
  with a 960×540 network and a 640×360 minimum render size; `fsr411_full_gpu.c`
  is `F411_UW/UH = 1920/1080`. Those numbers are the network's feature-map
  dimensions, not a scaling parameter: `kL4TensorSizes` is AMD's 1080p capture,
  the model dispatch is a flat `(960·540)/64` workgroups, and the weight blob's
  length is checked against a constant. A different output size needs a graph
  recorded at that size, which upstream ships as a resolution-named pack
  (`1080/…`). A *render* size below the model's minimum is not representable.
- **Only FSR 3.1 is size-agnostic**, and every other path degrades to it — so an
  unsupported device or a missing extension never crashes and never goes black,
  it silently gets the weakest upscaler. That fallback is why stage 1 is
  low-risk.

Those two sizes are not the same size, and confusing them is easy because the
layer's own constants are unqualified. **Render** is what the game asks the
upscaler for — `frame->render_w/h`, the resolution the game actually draws at,
and the number the 640×360 minimum applies to. **Output** is `frame->output_w/h`,
the image the game is about to present, which in this route is its swapchain
image and therefore the size the shim can see. FSR 4 renders at a fixed 1920×1080
internally and blits to whatever the output is — except that when the output is
exactly 1920×1080, the image advertises `STORAGE` and its format is one the final pass
can store directly, `fsr412_lite.c` points that last pass at the game's image and the
blit disappears entirely. When the output is strictly smaller
than the render in both axes (`ow < rw && oh < rh`) the pipeline does not dispatch at
all: it drops every backend's temporal history and blits straight to the output,
reporting `no_upscale_needed`. Running the model there would cost the full 1080p
dispatch to produce an image that is then sampled back down. Equality is excluded on
purpose — a game asking for render == output is asking for native AA, and the
temporal accumulation is the entire point. A *render* size below the minimum is the
case that cannot be served, and only the guest knows it.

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

Read that table as **the fork's APK, not ours.** It is accurate for the fork, which
ships the whole QNN userspace (*What the fork actually ships*, below); our APK ships none
of it, so every row of the NPU column is closed to us until the payload in §6.3 is staged.
One unit we
own is otherwise a first-class NPU target (Odin 3), two are GPU-only by design
(Nova and RP6 on Adreno 740 with Turnip), and the MTK/Mali unit is not in the
table at all. `fsr4_qnn.c` hardcodes `vtcmSizeInMB = 8` and a `v81/` cache
folder, which is exactly why v73/v75 fall back *even with the runtime present*;
the contributor guide turns closing that into a mechanical job — per-arch cache
path, per-arch VTCM cap, matching `libQnnHtpV7{3,5}Stub.so` + skel.

### What the NPU needs

`fsr4_qnn.c` is a QNN HTP runtime manager, not a shader path. It `dlopen`s
`libQnnHtp.so` (trying the `sphal` namespace first, so the vendor `libcdsprpc.so`
resolves), loads the arch stub, pushes skel and `.cat` files onto
`ADSP_LIBRARY_PATH`, and selects a power corner (`QNN_HTP_VCORNER_*`) from a
user setting. Graphs land in `filesDir/fsr4/v81/` as `nf4_k1h.bin` (2×) and
`nf4up_k1h.bin` (3×); the built-in path compiles its 103-op graph on a background
thread and caches it.

### Switching the DSP on

Every row above assumes the CDSP is running. Neither handheld ships it that way: the
devicetree marks `32300000.remoteproc-cdsp` `status = "no"`, so nothing registers the
platform device, `qcom_q6v5_pas` never probes it and the FastRPC node the QNN runtime opens
does not exist. `neuralscale/npu/` closes that gap — a module that rewrites `status` through
the node's writable property value and calls `of_platform_device_create()`, plus two
scripts the app runs as root through the device's own pservice binder (no Magisk, no `su`).

The layout is one directory per kernel — `npu/<kernel>/enable_cdsp_<kernel>.ko`, built from
`npu/<kernel>/src/` — because each kernel's loader refuses the other's image, and so is the
build. The gate is the **symbol CRC, not the build string**: both 5.15 units (Nova and RP6)
run kernels from the same source tree and differ only in their localversion commit, so their
`__versions` tables are identical and the one 5.15 image loads on both even though its own
vermagic reads `5.15.194-…` — these vendor kernels do not enforce vermagic, while
`module_layout`'s CRC is checked. On a new device, dump the CRCs from `/vendor/lib/modules`
before building anything (`kofacts.py` in the notes does it); only a differing CRC justifies a
fourth image. The Odin 3's 6.6 GKI has no headers to build against, so its image is
hand-assembled (`6.6.87/src/mod.c` + `mod_meta.S`, which supplies the kCFI type words,
`__versions` CRCs, `__this_module` and the PLT padding modpost would normally generate). A
5.15 kernel refuses that approach: a hand-built image gets as far as `flush_module_icache`
and faults, so the Nova's image is an ordinary Kbuild product (`5.15.123/src/`, built
against a 5.15 arm64 tree with the target's CRCs handed to modpost through
`KBUILD_EXTRA_SYMBOLS`). `npu-enable.sh` derives both the directory and the file name from
`uname -r` and refuses anything else before it loads a thing.

Two device facts differ between them, and both matter to a script rather than to this
layer. 6.6 creates `/dev/fastrpc-cdsp`; 5.15's vendor FastRPC keeps one node
(`/dev/adsprpc-smd`) for every DSP and selects the CDSP by domain id 3 — `cdsprpcd` then
logs `remote_handle_open ... on domain 3` and its handles show up as
`cdsprpcd_<pid>_<n>_3` under `/sys/kernel/debug/adsprpc/`, which is the check that the NPU
side is actually reachable rather than merely powered. The module also cannot be reloaded
within a boot (a second `insmod` fails with EIO while the device it registered exists, and
`rmmod` leaves the device behind), so enabling is the module once and then the remoteproc
`state` file — that is what makes disable/enable cheap.

Turning the DSP on is necessary but not sufficient, and the gap took three things to close on a
v73 unit (Nova, RP6 — both QCS8550):

- **The arch pair.** The payload shipped stubs and skels for V79/V81 only, so QNN found no v73
  pair and `QnnDevice_create` returned `0x36b1` (14001, INVALID_CONFIG). It now carries
  `libQnnHtpV73Stub.so` and `adsp/libQnnHtpV73Skel.so` from the same QAIRT build as the host
  libraries (2.48.40.260702151143). A pair borrowed from the device's own Android 13 firmware is
  refused by this host even though the arch matches — the host validates stub against skel.
- **A linker namespace that can see both halves.** The stub's `DT_NEEDED` is the bare soname
  `libcdsprpc.so`, resolved in whichever namespace the stub is loaded from, and QNN loads the
  stub itself in the process's default namespace where `/vendor/lib64` does not exist. The layer
  now creates a SHARED namespace parented on `sphal`, with the payload directory prepended to the
  search path, and loads the core, the stub and the FastRPC client through it. ISOLATED does not
  work: it has to be granted every library the chain needs, and `libc.so` alone makes that
  impractical. A payload-local copy of `libcdsprpc.so` does not work either — it then fails on
  `vendor.qti.hardware.dsp@1.0.so`, which is the whole vendor library set.
- **`vtcmSizeInMB` and the `v81/` cache path.** These stay as they are and are harmless: they are
  the graph's tensor dimensions and its on-device compile target, not an arch gate. QNN picks the
  skel for the DSP it finds.

Verified on the Nova: `npu=1`, `npu_state=ready`, `backend_tag=FSR4.1-Lite-NPU`,
`reason=ok_fsr412_lite_npu_async`, with gameplay rendering normally. The graph runs in ~14.5 ms
there against ~5.8 ms for the Lite GPU path, so on QCS8550 the NPU is a fidelity choice rather
than a speed one, and Automatic is expected to prefer the GPU rung on frame time.

### What the fork actually ships

Its prose and its tree disagree, and the tree is what we read. Committed to git under
`Winlator-NeuralScale`, eight files, **117.3 MB**:

| file | bytes | role |
|---|---|---|
| `jniLibs/arm64-v8a/libQnnHtpPrepare.so` | 87 913 152 | on-device graph compiler |
| `assets/fsr4/adsp/libQnnHtpV81Skel.so` | 12 606 648 | Hexagon skel, v81 |
| `assets/fsr4/adsp/libQnnHtpV79Skel.so` | 11 702 104 | Hexagon skel, v79 |
| `jniLibs/arm64-v8a/libQnnSystem.so` | 4 052 904 | QNN system |
| `jniLibs/arm64-v8a/libQnnHtp.so` | 3 760 136 | QNN HTP runtime |
| `jniLibs/arm64-v8a/libQnnHtpNetRunExtensions.so` | 1 383 928 | HTP net-run extensions |
| `jniLibs/arm64-v8a/libQnnHtpV81Stub.so` | 777 848 | v81 arch stub |
| `jniLibs/arm64-v8a/libQnnHtpV79Stub.so` | 754 480 | v79 arch stub |

So the QNN userspace **does** ship — runtime, system library, both arch stubs, both
skels, and the 84 MB compiler that lets v79/v81 build graphs on device instead of
shipping a precompiled cache. What is absent is the `.cat` signature set: the `.cat`,
`libQairtHtpV81*` and `adsp/libQnnHtpV81.so` entries in
`Fsr4NpuManager.QNN_NPU_FILES` never resolve, and the fork's own availability check
(`hasNpuPackInstalled`) asks only for the `.wpack`, three SPIR-V files and one skel.

The redistribution posture is equally plain. The README carries no restriction — no
"not redistributable", no "user must supply", no QNN licence text at all — only a
credit line to the *Qualcomm AI Engine Direct SDK*, and its 55 KB
`THIRD_PARTY_NOTICES.txt` has no Qualcomm entry. **Bundling the blobs with a credit is
the fork's practice, not a permission it holds and we lack.** Our own earlier note said
otherwise and was wrong; this section replaces it.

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
the session environment. One environment per session is all this launcher can
give — `ProcessHelper.execWithOutput` takes a single `String[]` env for the whole
tree — so gamescope and the guest see the same `VK_LAYER_PATH`,
`VK_INSTANCE_LAYERS`, `GN_FSR4_*` and spoof variables. There is no way to scope
an activation variable to the guest's process from here.

That matters because this layer's first job is augmenting `vkCreateDevice`, which
is exactly the failure mode `LsfgVkManager.disableLayer()` exists for with the X11
LSFG layer: doc 17 records why it was banned after a failed device init took
gamescope's `vkCreateDevice` with it.

**So the isolation lives in the layer, not in the launcher.** `in_compositor()`
identifies the process once by its executable (`/proc/self/exe`), and in the
compositor every entry point that would touch a device is a straight
pass-through: `vkCreateDevice` calls down and returns without augmenting,
spoofing, creating a pipeline or starting a thread, and both
`vkGetPhysicalDeviceProperties` hooks skip the spoof. The guarantee is therefore
structural — a property of the code the compositor runs — rather than a property
of how the launcher happens to scope its environment, which is the part that
cannot be relied on.

That is the whole of it. It is also why the earlier draft's claim that an
*explicit* layer "takes gamescope's instance out of the question" was wrong: the
activation variable is shared, so only the guard makes it true.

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

## 5. What can be settled without a device

The adoption below does **not** wait on hardware. Every item is either answerable
from the tree, the fork's own documentation, or a static property of this repo —
and the few that genuinely need a device are carried as named debts rather than
as gates.

**Settled from the tree, no device needed.**

- *Which extensions reach the guest.* None of the layer's nine are named anywhere
  in `icd_shim`: no mask rule touches `VK_EXT_descriptor_buffer`,
  `VK_EXT_mutable_descriptor_type`, `VK_KHR_compute_shader_derivatives`,
  `VK_KHR_shader_integer_dot_product`, `VK_KHR_shader_float16_int8`,
  `VK_KHR_8bit_storage`, `VK_KHR_16bit_storage` or
  `VK_KHR_buffer_device_address`. What the driver reports is what the guest gets,
  and the layer may ask for any of them. The one that *is* conditional is
  `VK_ANDROID_external_memory_android_hardware_buffer`, which the shim only
  **adds** when `placed::enabled()`, `export::enabled()` or
  `AHB_IMPORT_ALLOWED` (`proxy.rs:11451`); a guest that asks for it itself still
  gets it forwarded, so the layer's AHB import works and the *addition* stays
  reserved for the swapchain path.
- *Which Hexagon arch a unit has.* The fork's README table is explicit and the
  fleet's SoCs are known: Adreno 830 → v79, 740 → v73, mt6899 → not in the table.
- *The model sizes.* Read from the layer's own constants (§1), including the fact
  that `render_w/h` and `output_w/h` are different numbers.

**Settled structurally.**

- *gamescope never has to be asked.* The layer does not need to be an *implicit*
  layer. Wine activates layers through `VK_INSTANCE_LAYERS`, which gamescope's
  own instance never sets, so an **explicit** layer reachable through
  `VK_LAYER_PATH` plus `VK_INSTANCE_LAYERS=VK_LAYER_GAMESCOPE_npu` on the
  guest reaches the game and leaves gamescope's `vkCreateInstance` untouched.
  That does not prove the layer is harmless in gamescope's process — it means
  gamescope's process is no longer part of the question. The fork installs it
  into `implicit_layer.d` because Winlator has no reason not to.

**Carried as debts, with the check named.**

| # | debt | the check when a device is available |
|---|---|---|
| D1 | does QNN load in the guest process and report a device? | the layer's own `HTP v81 runtime initialized` line |
| D2 | does that process hold a FastRPC fd? | `/proc/<pid>/fd` while a QNN context is alive |
| D3 | does the seam survive our ICD (the doorbell reaches the layer, `last_gpu_us` updates)? | one launch, the layer's mailbox ack |
| D4 | does a DLL-override install survive a container switch? | `WINEDLLOVERRIDES`/`WINEDLLPATH` read back from the guest env |
| D5 | does `VK_INSTANCE_LAYERS` reach winevulkan? | the layer's `vkCreateDevice attached` line in a guest log |

D5 is the one that gates the structural answer above: winevulkan is expected to
honour `VK_INSTANCE_LAYERS`, and this repo has never depended on it. If it does
not, the fallback is the fork's own arrangement (implicit layer) plus a gamescope
probe, i.e. D5 failing costs one env var and one unknown.

## 6. Adoption: every artefact, and where it lands

The instruction is to adopt the whole stack rather than gate it behind probes, so
what follows is a placement table — no stage waits for a device. What *does* wait
is verification of anything that only runs at frame time, and that is §5's debt
list.

| artefact of `a0ab6b0f` | home | why there |
|---|---|---|
| `fsr4npu/{fsr4_layer,fsr4_pipeline,fsr4_builtin,fsr412_lite,fsr411_full_gpu,fsr3_gpu,fsr4_qnn}.c` | **gamenative-drm**, `neuralscale/` | a guest-side native library with an export gate, exactly `lsfg/`'s shape (§6.1) |
| `neuralscale.map` + `tools/build-neuralscale.sh` | **gamenative-drm** | same roll as `lsfg_engine.map` and `tools/build-lsfg.sh` |
| `fsr4_seam_proto.h` | **gamenative-drm**, `neuralscale/` | it is the ABI between the DLLs and the layer; one copy, in the repo that ships the layer |
| the layer's manifest | **app**, written at launch | its `library_path` is a device path, so it cannot be a build artefact |
| `fsr4npu_win/*` (bridges) | **app**, prebuilt into the APK | MinGW/x86_64, loaded by the game; nothing in this repo can link it |
| HTP skels + QNN userspace (10 files, 129.6 MB, 37.6 MB at zstd -19) | **app**, payload (§6.3) | the fork bundles all of it; its README states no restriction and its notices carry no Qualcomm entry |
| backend / sync / sharpness / control file | **app** | per-container settings, §8 |
| the HUD's per-frame GPU/NPU milliseconds | **app**, read from the layer's status file | the layer already publishes it |

Nothing lands in gamescope, and nothing lands in the daemon (§2, §3).

### 6.1 The drm half: build the layer here

The layer is the one part of this feature that is a *native library in the guest*,
and this repo already owns that role for frame generation: `lsfg/` holds the
sources, `lsfg_engine.map` pins the export surface, and `tools/build-lsfg.sh`
builds it for both host and Android. The FSR 4 layer gets the same treatment, for
the same reasons doc 17 gives — the ICD's dynamic table is pinned to three
Khronos entry points, so anything of this size lives in a leaf library with its
own allowlist rather than inside `libadrenotools_gamescope.so`.

Concretely, as adopted:

- `neuralscale/src/` — the eight translation units and their headers
  (`fsr4_layer`, `fsr4_pipeline`, `fsr4_builtin`, `fsr412_lite`,
  `fsr411_full_gpu`, `fsr3_gpu`, `sgsr2_gpu`, `fsr4_qnn`) plus `fsr4_seam_proto.h`, taken from
  `a0ab6b0f` with their licence headers intact — GPL-3-or-later, same family as
  this repo.
- `neuralscale/shaders/` — the eight `.comp` sources, as sources: the layer reads
  compiled `.spv` at runtime from the staged directory, which the application
  populates from its own assets (§6.2).
- `neuralscale/win/` — the Windows bridge DLLs' **sources** (`wl_ffx_bridge.c`,
  `wl_fsr23_bridge.c`, `wl_ngx_bridge.c`, `wl_nvapi_shim.c`, `wl_xess_bridge.c`,
  their headers, the five `.def` files and `build_win_dlls.ps1`), which the app
  ships as prebuilt PEs. They are here because GPL-3 distributes a binary only
  alongside its corresponding source: the app carries the DLLs, and this is where
  they come from. Nothing in this repo compiles them — that is Windows, MinGW and
  the `fsr4npu_win` toolchain — and nothing links them.
- `tools/exports/libVkLayer_gamescope_npu.map` — the allowlist, and it is a
  *different* set from the ICD's three: four `vkEnumerate*LayerProperties`/
  `*ExtensionProperties` entry points, `vkGetInstanceProcAddr`,
  `vkGetDeviceProcAddr` and `vkNegotiateLoaderLayerInterfaceVersion`. The
  enumerators are what `VK_INSTANCE_LAYERS` resolves against — a build that hides
  them installs and never activates — so they are pinned, not left local.
- `tools/build-neuralscale.sh` — modelled on `build-lsfg.sh`: the version script,
  `--strip-all`, `-z max-page-size=16384`. Android only, because every
  translation unit includes `<android/log.h>` and the layer's whole job is
  AHardwareBuffer/dma-buf handoff on a device; `build-lsfg.sh` carries a host
  target because its engine has a dlopen smoke test, and this one has nothing to
  smoke. It is C, so no libc++ and no libvulkan.
  Its NEEDED set is `libandroid`, `liblog`, `libm`, `libdl`, `libc` — the
  upstream CMakeLists links `android log dl m`, and dropping either `android` or
  `m` leaves the layer with imports that no linked library provides, which links
  cleanly and then fails `dlopen` in the guest. `tools/check-elf-deps.sh` audits
  it against those five providers for exactly that reason.
  `libandroid` is the one dependency no other payload file has, and the payload's
  `check-no-libandroid.sh` gate carries a named exemption for this soname: the
  layer is loaded into the guest, which is an app process whose namespace has
  libandroid, and never into gamescope — see §3.
  The vendored sources are otherwise `a0ab6b0f`'s, with one deliberate
  divergence: every environment variable is `GN_FSR4_*` rather than
  `WINLATOR_FSR4_*`, and the asset-dir fallback (dead code when the app sets
  `GN_FSR4_DIR`, which it always does) points at this application. A re-sync from
  upstream has to re-apply both, or the layer silently reads nothing the app set.
- `tools/build-android.sh` calls it, so the layer is a sibling of the cargo
  artifacts in the same release directory; `tools/check-exports.sh` audits it as
  the fourth shipped library.
- Packaging (`gamescope`'s `android/package-gamescope.sh`) copies it to
  `lib/libVkLayer_gamescope_npu.so` in the payload, beside `libgndrm_shim.so`,
  and adds it to the existence and freshness guards the other artifacts already
  pass through. It is deliberately **not** under `share/vulkan`: see §3.

### 6.1.1 What the shim does to the layer's device

Worth recording because it is the one place the two designs touch. The layer
works by augmenting the game's `vkCreateDevice` feature chain and retrying with
the game's original list when the driver refuses. The shim intercepts that same
call:

- **The `pNext` chain passes through.** `gn_vkCreateDevice` copies
  `VkDeviceCreateInfo` and rewrites only the extension list, the loader's chain
  link, and a `strip` set drawn from `wsi_policy::stripped_feature_stypes()` plus
  the robustness2/placed structs when those are faked. A
  `VkPhysicalDeviceVulkan12Features` the layer added is not in that set, so the
  driver sees it.
- **The core feature mask does not touch this.** `advertise::mask` intersects
  eleven `VkPhysicalDeviceFeatures` bits that the X11 wrapper had lifted
  (`geometryShader`, `dualSrcBlend`, the clip/cull distances, …). `shaderInt8`,
  `shaderFloat16`, `storageBuffer8BitAccess` and
  `shaderIntegerDotProduct` live in the 1.2/1.3 feature structs, are not in that
  list, and are not in `CoreFeatures` at all — so the shim neither lifts nor
  masks them; the driver's answer is what the layer gets.
- **The one extension that is conditional** is
  `VK_ANDROID_external_memory_android_hardware_buffer`: the shim only *adds* it
  when `placed::enabled()`, `export::enabled()` or `AHB_IMPORT_ALLOWED`. A guest
  that names it itself still has it forwarded, which is the path the layer takes.

What the drm half does **not** do: run an upscaler, hook `vkCmdUpdateBuffer`,
allocate anything for it, or change the ring, the park rule, the latch grid or
the limiter. §2's table stands. If a device ever shows the seam failing (D3), the
answer is not to move the consumer into the shim pre-emptively — that was stage 2
in the earlier draft and it is exactly the kind of unverified re-architecture the
adoption instruction rules out.

### 6.2 The app half

`NeuralscaleSettings` is the whole surface: three per-container settings
(`neuralscaleBackend`, `neuralscaleSync`, `neuralscaleSharpness`), the manifest,
the launch environment, the control seed, and the asset staging. Nothing in it
runs an upscaler.

- **The manifest is written at launch**, not shipped, because its
  `library_path` is a device path. `type` is `GLOBAL` and activation is by
  `VK_INSTANCE_LAYERS`; see §3 for why it is not implicit.
- **`VK_INSTANCE_LAYERS`** is set on the guest's environment only. gamescope's
  own instance never names the layer, so it never loads it.
- **The bridges** are reached through `WINEDLLPATH` pointing at
  `files/neuralscale/dll` plus `WINEDLLOVERRIDES` entries for all twelve façade names.
  Two details decide whether that works at all, and both were wrong until they were
  checked against `Fsr4NpuManager`:

  **The DLL must be stamped as a Wine builtin.** `WINEDLLPATH` is only searched for
  builtins — `virtual.c:4102` drops anything else with "found in WINEDLLPATH but not a
  builtin, ignoring", which is what every KZ session logged. The mark is the 17 bytes
  `"Wine builtin DLL\0"` at file offset `0x40`, compared by `server/mapping.c:978`
  against the 32 bytes after the 64-byte DOS header. The packager writes it (§6.3) and
  guards the write with `e_lfanew` the way the fork does, so a PE whose header starts
  too early is refused rather than corrupted.

  **The flags must be `b,n`.** `b` asks for the builtin first and falls back to the
  title's own copy; `n,b` asks for native first, which is the game's DLL in its own
  directory, so the stamped bridge in `WINEDLLPATH` is never reached. Lookup is a
  `bsearch` (`loadorder.c:260`), so entry order does not matter but a duplicate name
  would, and an entry the container already carries is rewritten rather than trusted —
  a container holding `amd_fidelityfx_dx12=n,b` otherwise keeps native-first forever
  while the merge reports success.
- **Everything travels as one payload, nothing in the APK** (§6.3). The two halves are
  useless apart: every backend reads its shaders from `GN_FSR4_DIR` at create time —
  `wl_fsr3_gpu_create` returns NULL when `fsr3_prepare.spv` is missing — so a tree
  without them initialises no backend at all, while a tree without the QNN runtime
  silently costs the NPU class. One archive makes "installed" and "consistent" the same
  condition. `npuReady` still requires the runtime **and** an arch skel, so a payload
  built without the Qualcomm half degrades one class rather than the session.
- **The class falls back.** `effectiveBackend` answers `GPU` when the stored class is `NPU`
  and that pair is absent.
- **The control seed** is written in the layer's own grammar
  (`GN_FSR4_CTRL_FILE`: `enabled=`, `backend=` and `sharpness=` as a 0–1 float).
- **The rest of the layer's inputs are the app's to supply**, because the layer
  cannot read them: `GN_FSR4_POWER` (NPU voltage corner), `GN_FSR4_PRESET`
  (`ultraperf` forces the 3× model), `GN_FSR4_STATUS_FILE` (no default — unset
  means nothing is published for a HUD), `GN_FSR4_NATIVELIB_DIR`,
  `DM_FSR4_DIR`, `GN_FSR4_ENGINE`, `LD_LIBRARY_PATH` for the QNN
  `jni/arm64-v8a` directory, and `ADSP_LIBRARY_PATH` built with the vendor
  directories in front of the staged ones.
- **VRAM is resolved, not asked for.** The layer can rewrite the device's memory
  heaps (`GN_FSR4_VRAM_MB` + `GN_FSR4_VRAM_OVERRIDE`), but only from a number the
  app supplies — it has no access to the container. The app resolves it the way
  the rest of the UI does: `maxDeviceMemory` from the graphics-driver config
  first, then `videoMemorySize` when it is off its default, else nothing, which
  leaves the driver's real heap sizes standing.
- **The spoof tier is one axis with three settings**, not the fork's six modes:
  `off` reports the device honestly (what a title that already calls FSR 2/3 or
  XeSS needs — the bridge substitutes the algorithm, so a false vendor only risks
  tripping a real NVIDIA or AMD path), `rtx` spoofs an RTX 2060 with
  `PROTON_ENABLE_NVAPI`/`DXVK_ENABLE_NVAPI` for a DLSS-only menu, and `rdna4`
  spoofs an RX 9070 XT plus `VKD3D_SHADER_MODEL=6_8` for a title that gates
  native FSR 4 on RDNA 4. Each tier writes **both** identities — the wrapper's
  `WRAPPER_DEVICE_NAME`/`WRAPPER_VENDOR_ID`/`WRAPPER_DEVICE_ID` and DXVK's
  `dxgi.custom*` — because a title that queries both would otherwise see a split
  identity and half-apply the spoof.

The staged layout, which is the layer's own expectation and not ours:

```
files/neuralscale/
  dll/        nvngx, nvapi64, amd_fidelityfx_{vk,dx12}, ffx_*, libxess     payload
  fsr3_{prepare,accumulate,rcas}.spv                                       payload
  fsr412_lite/{0000..0013}.spv  weights.bin  fsr412_lite_zc_{s8,i8}.wpack   payload
  fsr411_full/{performance,quality}/pass-NN.spv  initializers.bin          payload
  fsr411_full/performance/fsr411_full_zc_{s8,i8}.wpack                     payload
  libQnn{Htp,HtpPrepare,System,HtpNetRunExtensions}.so                     payload
  libQnnHtpV{79,81}Stub.so                                                 payload
  adsp/libQnnHtpV{79,81}Skel.so                                            payload
  v81/nf4_k1h.bin  nf4up_k1h.bin                                           not shipped
  1080/{performance,ultraperf}/*.spv  initializers.bin                     not shipped
  layer/VK_LAYER_GAMESCOPE_npu.json                                        written
  .payload.version                                                         written
  ctrl                                                                     written
  status                                                                   written
```

The `1080/` and `v81/nf4*_k1h.bin` sets belong to **FSR 4.1 Full NPU** only, and are the
BananaNative external pack: `has_external_banana_pack` (`fsr4_layer.c:171`) probes
`1080/performance/pass-01-npu.spv`, and `wl_fsr4_qnn_init` loads `v81/nf4_k1h.bin` directly
as a prebuilt graph. The fork does not ship them and neither do we; that branch falls back
through FSR 4.1.2 Lite NPU → Lite GPU → FSR 3.1 GPU by design. The Lite graph compiles on
device from `fsr412_lite/fsr412_lite_zc_{s8,i8}.wpack` — which is what the 84 MB
`libQnnHtpPrepare.so` is for, writing its cache to a `v81/` directory that
`compile_wpack_to_cache_locked` (`fsr4_qnn.c:1331`) creates itself. A prebuilt `v81/` cache
only avoids the first compile. `fsr411_full` and `fsr412_lite` run out of the box on either
class; QNN needs the skels, and the payload supplies both.

What the app half now covers: the Graphics tab's rows are the launch-time surface (backend,
sync, sharpness, reported GPU, NPU power, Ultra Performance), and the QuickMenu's Upscaler tab
is the in-session one — it rewrites `ctrl` on every change, so backend, sync and sharpness
apply within 200 ms with no relaunch, and it renders the layer's status (backend tag,
`render → output`, GPU/NPU milliseconds, dispatches, state) from `GN_FSR4_STATUS_FILE`. The
three settings the layer reads once from the environment are marked as next-launch in the UI
rather than pretended to be live.


### 6.3 The payload: one archive, both display routes

Everything the pinned commit `a0ab6b0f` added under `assets/` and `jniLibs/` is **one
zstd -19 tzst**: 102 files, 198.4 MB extracted, 63.4 MB compressed, and it ships in the
APK at `app/src/main/assets/` exactly like `gamescope-gamenative-*.tzst`. Verified by
diffing the archive's members against
`git diff --name-only --diff-filter=A a0ab6b0f^ a0ab6b0f -- app/src/main/assets app/src/main/jniLibs`,
both directions: no extras, nothing missing.

The packager also **stamps every `.dll` in `dll/` as a Wine builtin** before writing the
archive (`"Wine builtin DLL\0"` at offset `0x40`), because `WINEDLLPATH` serves builtins
only — without the stamp the payload's bridges are found and then discarded, which is
exactly what all five KZ sessions logged before this was found in the fork's
`installBuiltinOverrideDlls`.

`tools/pack-neuralscale-payload.sh <version>` builds it. It takes no source arguments —
every path is derived from the script's own location, the same convention
`android/package-gamescope.sh` uses, with each root overridable by an env var:
`$GNDRM_DIR` (this repo), `$NS_DIR` (`Winlator-NeuralScale`), `$GN_DIR` (`GameNative`).
There is no staging directory in either repo: inputs are read in place, the tree is
assembled in a `mktemp -d`, and the only output is the archive.

**The passes and weight packs ship from this repo, not from the fork.** They live in
`neuralscale/assets/` and `neuralscale/assets.manifest.json` records their sizes and
SHA-256, so the set that goes into the payload is one we have reviewed and can diff
rather than whatever a sibling checkout happens to hold. `tools/check-neuralscale-assets.sh`
answers three questions: is the vendored tree still intact, has the fork changed anything
we ship, and has it dropped a file we load. The last one fired for real — r4 deleted
`fsr412_lite_i8.wpack`, `lite_npu_pack.spv`, `lite_npu_unpack.spv`, `fsr4_v07_i8.wpack` and
all three `fsr4_builtin_*.spv`, and replaced them with the zero-copy pair. We followed r4
there: the tree now carries `fsr412_lite_zc_{s8,i8}.wpack`, the twelve Lite shaders as r4
compiled them, and r4's `fsr3_*.spv`, and it carries neither the pack/unpack shaders nor the
`fsr4_builtin` set, because neither is loaded by anything that still builds.

One set of binaries stays outside git and is resolved before packing: Qualcomm's QNN
userspace and the Hexagon skels. They are read from `neuralscale/assets-external/` first and
from the fork second, and the packager refuses to run when neither has them.

```
neuralscale-20261130.1.tzst     66 536 201 B
sha256 6b04a2d9e58354b20d13721021bfa209f5431c19af24ea42d071ff7321207b0a
```

That is 103 members: the commit's 102 plus `layer/libVkLayer_gamescope_npu.so`, which the
packager builds here with `tools/build-neuralscale.sh`. The layer is in the payload because
it is the executor — everything the app exports describes how to reach it, so a payload
without it would leave the feature silently off while looking configured. Reaching for it
under `filesDir/gamescope/lib/`, as an earlier draft did, tied an in-game upscaler to an
unrelated payload that the X11 route never installs.

**The twelve bridge DLLs are built by the packager, not copied.** The fork's
`assets/fsr4_bridge/` holds its own builds of those names, compiled before the
`WINLATOR_FSR4_*` → `GN_FSR4_*` rename, so a payload carrying them would ignore every
setting the app exports. The packager compiles `neuralscale/win/` with mingw, deriving
the same twelve names (six binaries plus six aliases).

**Why one archive and not assets-in-APK plus a second NPU download.** The two halves are
useless apart: a tree with shaders but no QNN runtime runs the GPU class and silently
drops the NPU class the user picked, while a tree with the runtime but no shaders
initialises no backend at all. Versioning them together makes "installed" and
"consistent" the same condition, and it keeps 198 MB out of the APK.

Shape — the QNN runtime is **flat at the root**, because it is `dlopen`ed by path from
the layer rather than loaded through `System.loadLibrary`. Nesting it under
`jni/arm64-v8a/` would only mirror the fork's `jniLibs` layout, and we ship no APK assets
for it to mirror:

```
neuralscale-<version>.tzst
  dll/                                  the six façades (twelve names)
  fsr3_{prepare,accumulate,rcas}.spv
  fsr411_full/{performance,quality}/    pass-NN.spv + initializers.bin
  fsr411_full/performance/              fsr411_full_zc_{s8,i8}.wpack
  fsr412_lite/                          0000..0013.spv, weights.bin, fsr412_lite_zc_{s8,i8}.wpack
  libQnn{Htp,HtpPrepare,System,HtpNetRunExtensions}.so
  libQnnHtpV{79,81}Stub.so
  adsp/libQnnHtpV{79,81}Skel.so
  layer/libVkLayer_gamescope_npu.so
```

`readelf -d` on all six settles the flat layout rather than leaving it to argument: each
carries `RUNPATH=[$ORIGIN]` and none NEEDs another, so DT_NEEDED resolves inside the
payload wherever it is extracted. The only external NEED is `libcdsprpc.so` in the two
arch stubs, and that is vendor, reached through the sphal namespace the layer already
dlopen's into (`get_sphal_ns`, `fsr4_qnn.c:164`). That is why the app exports no
`LD_LIBRARY_PATH` entry for the QNN half — there is nothing for it to do.

`adsp/` is the one subdirectory, and it is load-bearing: `ensure_adsp_path`
(`fsr4_qnn.c:151`) prepends `<dir>/adsp` to `ADSP_LIBRARY_PATH`, and flattening the skels
would hand FastRPC the whole asset tree — every SPIR-V and `.wpack` — to scan by name. The
QNN libraries need no such treatment: `resolve_qnn_lib_path` (`fsr4_qnn.c:192`) tries
`<dir>/jni/arm64-v8a/<soname>`, then `<dir>/<soname>`, then `GN_FSR4_NATIVELIB_DIR`, then
`LD_LIBRARY_PATH`, so the flat tree lands on candidate 2.

**App side: `NeuralScalePayload`** (`app/gamenative/neuralscale/`), the same shape as
`GamescopePayload` — `VERSION`/`ARCHIVE`/`STAMP`, `directory()`, `isReady()`, `ensure()`,
and an `installBlocking()` for the launch path, which sets the guest environment
synchronously before exec. Resolution follows the gamescope order:

1. **An APK asset of the same name**, if present — a local or CI build needs no network.
2. **Download** through `SteamService.fetchFileWithFallback`, which already points at
   `downloads.gamenative.app` with an R2 fallback; the archive name is the only thing to
   upload.
3. No third step. The old `getExternalFilesDir()/neuralscale` drop-in is gone: the tree is
   one archive now, so a hand-assembled directory has nothing coherent to be.

Staging is extract-to-temp then rename, so an interrupted install never leaves a half tree
for the layer to initialise from, and `installBlocking()` answers `false` rather than
throwing: a payload that cannot be staged costs the upscaler for that launch, never the
launch. The caller only applies the environment when it answers true.

With the archive in `assets/` the download branch is a fallback, not the normal path: the
APK already carries the exact payload that was tested against this build. 63.4 MB in the
APK, 198.4 MB once extracted, and the archive is deleted after a successful extract.

**Why one archive, and not a staging tree in either repo.** The two halves are useless
apart: a tree with shaders but no QNN runtime runs the GPU class and silently drops the
NPU class the user picked, while a tree with the runtime but no shaders initialises no
backend at all. A checked-in copy of either half would also be a second source of truth
for the same bytes — the fork already tracks the shaders, and this repo already tracks
the bridge sources that build the DLLs. The archive is the only artefact.

**The payload is display-server agnostic, and that is why this decision is worth making
now.** Nothing in it names gamescope: the files land under `GN_FSR4_DIR`, and the only
variable that consumes them is `ADSP_LIBRARY_PATH` in the guest process environment. The
same archive therefore serves the X11 route unchanged. What *is* per-route is the layer's
implicit-layer manifest path and the `VK_ICD_FILENAMES` the session exports — both
app-side already (§6.1.1), both write-once-per-launch, neither carrying a QNN binary.

Two consequences worth stating in the code, not just here:

- **Absent payload degrades the upscaler, not the session.** `installBlocking` false → the
  launch proceeds with no NeuralScale environment at all.
- **`.cat` signatures are payload content, not code.** The fork ships none and its own
  availability check does not ask for one, so we do not invent a requirement. If a device
  turns out to enforce ADSP signature checks, the signatures join the same archive under a
  new version — a release, not an app change.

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
| Backend choice | per-container **seed**, live override in-session | seven values, each the layer's own ID verbatim (`auto`, `fsr3_gpu`, `fsr4_1_lite_npu`, `fsr4_1_full_npu`, `fsr4_1_lite_gpu`, `fsr4_1_full_gpu`, `sgsr2_gpu`, plus `off`), so `backend_from_str` receives what it parses and the app keeps no second mapping to drift. `fsr4_1_full_npu` and `fsr4_1_full_gpu` are retired and land on the Lite backend of the same half; any value the app does not recognise — a retired id, or a container written by a build older than this one — becomes `auto`. The NPU rows are gated on the payload's QNN runtime and an arch skel, not on a device probe — QNN reports its own failure when a unit has no compute PD |
| `auto` | the layer's own chooser, seeded per container | 30-second averages of active gameplay, a 180-frame floor before the first decision, a 60-second cooldown after any downgrade, and a per-session fault blacklist. It starts on Lite NPU where an HTP pack is installed and on FSR 3.1 elsewhere, then walks the ladder in either direction. NPU is never chosen without a pack, and the Full rungs are compiled out with `WL_ENABLE_DEPRECATED_FSR411_FULL` |
| Anti-throttling | per container, Automatic mode only, and only while an FPS cap is set | reads `thermal_headroom` and `batt_temp_c` from the control file, steps a full rung down after 30 seconds hot, and climbs back only once headroom is `<= 0.75` and the battery is `<= 39.5 C` |
| Async pipelining | fixed, not a setting | the worker runs one frame ahead and the GPU waits on `ev_async_done`, so it never blocks on an inference. The fork's switchable sync half was removed on both sides: a same-frame wait puts the whole HTP latency inside the frame, and the last release measured it slower than async on every path that had both |
| Sharpness | the upscaler's own control | RCAS inside FSR 4, 0–1000 on the wire; gamescope's `--fsr-sharpness` stays with the QuickMenu's filter row and the two never share a value |
| Layer `.so` | built here by the packager, shipped inside `neuralscale-<version>.tzst` at `layer/` (§6.3) | GPL-3-or-later, same licence family as this repo |
| Layer manifest | written by the app at launch | a device path, not a build artefact |
| Bridge DLLs | built from `fsr4npu_win/` with MinGW, shipped in the payload | they are the feature, not glue |
| AMD `.wpack` graphs, weights, SPIR-V | the same payload, read from `Winlator-NeuralScale` at pack time | AMD MIT; recorded in `THIRD_PARTY_NOTICES` |
| HTP skels + QNN userspace (10 files, 129.6 MB raw) | **payload** `neuralscale-<version>.tzst`, staged from `neuralscale/qnn/` in this repo (§6.3) | Qualcomm QAIRT redistributables; credit line only, the same posture the fork takes |

Permission is settled. Asked in that thread whether GameNative could take it, the
author answered "not at all! just add some credits and feel free to implement
it" — the obligations are attribution and the notices above, not a licence
negotiation.

## 9. What would make us drop it

Adoption is not gated, so none of these stop the work from being written; each is
a condition under which the shipped feature should be retired or its default
flipped back to off.

- **D4 shows the override is fragile.** No bridge DLL, no seam, no feature: the
  game keeps the upscaler it ships, and nothing else in the session changes.
- **D1 fails on Odin 3** — the only NPU-capable unit we own. Then this is a
  GPU-only feature, and its case rests on beating **the upscaler the game already
  calls** (DLSS, FSR 2/3, XeSS) rather than on anything about gamescope: FSR 4
  Lite on Adreno against a title's own upscaler is a much narrower win than
  against nothing, and on some titles it is no win at all.
- **D3 and D5 both fail**: the seam never reaches the layer under our ICD and the
  explicit-layer route does not work either. That combination leaves no placement
  that is both functional and safe, and the feature stops at "installed, inert".
- The measured cost at the panel's resolution on Adreno 740 exceeds the frame
  time the panel leaves (doc 12): the upscaler costs the frames it is meant to
  buy.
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
- XeSS 3.0 passthrough: the studied commit's `xess3` backend loads Intel's own
  77.8 MB `wl_xess_official.dll` and lets it do the work, reporting only
  telemetry. It is a closed binary we cannot build or verify, and the fork's
  author's own verdict is that it cannot work well. Dropped; the XeSS **seam**
  stays, so a game that calls XeSS is still served by whichever backend is
  selected.
- Driving the seam from DXVK or vkd3d. Neither exposes MVs, depth or jitter to
  anything below them.
- Changing the present model, the ring, or the limiter to accommodate an
  upscaler. If an integration needs one of those changed, it is no longer an
  in-game upscaler.
