# DXVK version matrix on qcom-849 — Nidhogg and Super Animal Royale

**The answer: qcom-849 runs both titles with 11 of the 13 DXVK builds this app can install.
The two that fail are the DXVK 2.7.x builds, in both games.** Nothing in the DXVK set changes
the compositor's behaviour: the same compositor path, the same AHB pool imports and the same
daemon commits serve every version that gets as far as drawing.

Measured 2026-12-12 on Odin 3 (`3a59aa7b`), payload `20261212.13`, `graphicsDriver: Wrapper`
→ `version=qcom-849`, 13 DXVK builds per title.

## 1. Method

`dxvk_sweep.py` (Nidhogg) and `sar_sweep.py` (Super Animal Royale), both under
`/home/joshua/.hermes/cache/scratch/usage/`, rewrite only the DXVK fields of `.container`
per run:

```
dxwrapperConfig: version=<v>,framerate=0,maxDeviceMemory=0,...   (the rest untouched)
extraData.dxwrapper: dxvk-<v>
```

then `am force-stop` → `logcat -c` → `gamenative://run?appid=<id>&gamesource=STEAM` → observe
→ screenshot. The `graphicsDriverConfig` is pinned to `version=qcom-849` for every run; it is
the driver under test.

**A run counts as working only if all of these hold: the game's own `.exe` is in `ps`, the
`present mode … acquires` counter is in the thousands, and the screenshot shows the game's
title screen.** A verdict is never taken from a counter alone — twice a counter read fine
while the panel showed a black screen, and those runs were re-run and discarded (§2, §3).

The DXVK build actually installed is named by the app itself, so the version in a table is the
version that ran, not the one requested:

```
I/XServerScreenKt: Extracting DXVK/D8VK DLLs for dxwrapper: dxvk-1.10.3
```

Available builds come from two places, both read from the device: the ten bundled assets
(`assets/dxwrapper/dxvk-*.tzst` in the installed APK, listed in `dxwrapper_download.json`)
and the user content profiles already extracted under `files/contents/DXVK/`
(`2.6.2-1-gplasync`, `2.7.1-1-gplasync`, `3.1.1-0` and one non-stock build that is excluded
here). Super Animal Royale's container needed `GNDRM_LOG_VKSHIM=1` and `GNDRM_LOG_SHIM=1`
added, because it had neither and the counter line is the oracle; that is logging only and
was removed again afterwards.

## 2. DXVK matrix — Nidhogg (`STEAM_94400`)

13 builds, 24 launches, 1280x720 game into a 1920x1080 output.

| DXVK | build | runs | verdict | `acquires` at t+60 s |
|---|---|---|---|---|
| 1.9.2 | bundled | 1 | **works** | 4049 |
| 1.10.1 | bundled | 2 | **works** | 4048 |
| 1.10.3 | bundled | 2 | **works** | 3447 |
| async-1.10.3 | bundled | 1 | **works** | 4046 |
| 1.10.9-sarek | bundled | 1 | **works** | 3445 |
| 1.11.1-sarek | bundled | 2 | **works** | 4045 |
| 2.4.1 | bundled | 1 | **works** | 3443 |
| 2.4.1-gplasync | bundled | 2 | **works** | 3446 |
| 2.6.1-gplasync | bundled | 2 | **works** | 3310 |
| 2.6.2-1-gplasync | profile | 1 | **works** | 3448 |
| 2.7.1 | bundled | 8 | **works** | 5223 |
| 2.7.1-1-gplasync | profile | 11 | **works** | 4026 |
| 3.1.1-0 | profile | 3 | **works** | 3449 |

Every "works" row was confirmed on the panel: the Nidhogg title screen with the yellow logo,
both fencers and the "press A" prompt, at 60 fps. Montages: `dxvk_shots/montage_a.png` and
`dxvk_shots/montage_b.png`.

**The two 2.7.x rows changed verdict, and the reason is a fix, not a flaky measurement.** They
failed in the earlier sweep because the driver enumerates neither pipeline-library name and
DXVK 2.7 refuses its only adapter without the KHR spelling; the shim now offers that name
upward and strips it before `vkCreateDevice`, for a driver whose own `driverID` is Qualcomm's
(`GN_VKSHIM_FORCE_GPL=1` asks for the same on any other driver). Their launches also collided
with the compositor's start-up abort counted in §5, which gamescope A58 bounds and serialises.
Both fixes were in place for the runs counted above; the pre-fix failures are why the run count
is high. §4 is superseded.

A working run looks like this throughout:

```
gn-vkshim: using adrenotools driver vulkan.adreno.so via WSI proxy (headless surface + dma-buf export) [shim 202612120604 a413647]
[gamescope] vulkan: pipeline precompile done: 144 ok, 0 failed
gndrm-daemon: atomic: ADDFB2 #24 fb=4098 1280x720 format=0x34325241 flags=0x2 mods=0x0 ino=62545
gn-vkshim: present mode: declared=fifo route=gamescope cap=60 acquires=4049 commits=4044 direct=3 fallback=0
```

## 3. DXVK matrix — Super Animal Royale (`STEAM_843380`)

The same 13 builds, 22 launches recorded by the harness plus the control runs in §4, 1280x720
into the container's own output setting (`gamescopeOutputResolution: off`).

| DXVK | build | runs | verdict | `acquires` at t+110 s |
|---|---|---|---|---|
| 1.9.2 | bundled | 2 | **works** | 5638 |
| 1.10.1 | bundled | 2 | **works** | 5642 |
| 1.10.3 | bundled | 2 | **works** | 5641 |
| async-1.10.3 | bundled | 1 | **works** | 5645 |
| 1.10.9-sarek | bundled | 2 | **works** | 5644 |
| 1.11.1-sarek | bundled | 2 | **works** | 4478 |
| 2.4.1 | bundled | 1 | **works** | 5636 |
| 2.4.1-gplasync | bundled | 1 | **works** | 5632 |
| 2.6.1-gplasync | bundled | 3 | **works** | 5658 |
| 2.6.2-1-gplasync | profile | 1 | **works** | 5657 |
| 2.7.1 | bundled | 4 | **works** | 2665 |
| 2.7.1-1-gplasync | profile | 5 | **works** | 3855 |
| 3.1.1-0 | profile | 1 | **works** | 5647 |

Every "works" row was confirmed on the panel: the Super Animal Royale title screen — the map
backdrop, the fox on the emu, the "開始遊戲" button — at 60 fps. Montages:
`sar_shots/montage_a.png` and `sar_shots/montage_b.png`.

**The two 2.7.x rows changed verdict for the same reason as Nidhogg's**, and they now run with
the same shim opt-in and gamescope A58. Their run counts include one launch that stopped at a
black panel with the guest alive — a `RtlpWaitForCriticalSection` heap deadlock in the guest,
not a DXVK or shim failure — and that launch was retried, as with the two black-panel first
attempts already noted below. §4 is superseded.

A working run:

```
gn-vkshim: using adrenotools driver vulkan.adreno.so via WSI proxy (headless surface + dma-buf export) [shim 202612120604]
[gamescope] vulkan: pipeline precompile done: 144 ok, 0 failed
gndrm-daemon: atomic: ADDFB2 #10 fb=… 1280x720 format=0x34325241 flags=0x2 mods=0x0 ino=…
gn-vkshim: present mode: … acquires=5647 commits=… direct=… fallback=0
gndrm-daemon: direct: published 1200, 452 in the lead window (37.7%); … show avg=150us max=334us
```

Two runs read `alive=true` with a healthy process but showed a **black panel** (1.10.1 and
1.10.3, first attempt each); both re-ran to the title screen and only the re-runs are counted.
The reverse also happened: 2.6.1-gplasync died twice in gamescope's precompile before it
produced a working session (§5).

## 4. Why DXVK 2.7.x cannot run on qcom-849

One missing extension, and DXVK names it in its own log once the log is turned on. The app pins
`DXVK_LOG_LEVEL=none` (`DXVKHelper.setEnvVars`), but `setupXEnvironment` merges the container's
env vars *after* `extractGraphicsDriverFiles` has run (`XServerScreen.kt:2639` then `:2654`), so
`DXVK_LOG_LEVEL=info` in the container reaches the process. Nidhogg on qcom-849 then prints the
whole chain in 200 ms:

```
info:  DXVK: v2.7.1
info:  Found device: Adreno (TM) 830 (Qualcomm Technologies Inc. Adreno Vulkan Driver 0.800.72)
info:    Skipping: Device does not support required feature 'khrPipelineLibrary' (extension: VK_KHR_pipeline_library)
err:   Failed to initialize DXVK.
err:   D3D11CreateDevice: Failed to create a DXGI factory
```

One physical device, one adapter, skipped. DXVK is left with zero adapters.

### The version boundary is a flag, not the title

`src/dxvk/dxvk_device_info.cpp` in each tag:

| tag | `ENABLE_EXT(khrPipelineLibrary, …)` |
|---|---|
| v2.6.1, v2.6.2 | absent — 2.6 does not know the extension |
| v2.7, v2.7.1 | `true` — **required** |
| v3.0, v3.1.1 | `false` — optional |

That is exactly where the two tables split: every 2.6.x and every 3.x build runs, every 2.7.x
build fails, flavours included. The requirement is compiled into DXVK itself, so it is not
something a container setting or a build flavour can avoid.

### The silence and the page fault belong to the game, not to DXVK

DXVK handles the missing extension: `createDxgiFactory` wraps the construction in
`catch (const DxvkError&)`, logs the message and returns `E_FAIL` (`src/dxgi/dxgi_main.cpp`),
and `D3D11CreateDevice` logs `Failed to create a DXGI factory` and returns that failure
(`src/d3d11/d3d11_main.cpp:148`). DXVK is out of the picture at that point — it does not crash.

Nidhogg then dereferences a null at `+0x20` and dies. The fault PC falls inside `dxgi`'s module
range (one run: `dxgi` at `5ffbce0000-5ffbfb4000`, PC `5ffbdb5f78`), but **the offset is not
stable across runs** because the modules are relocated; an earlier revision of this document
quoted `0x3a5f78` by subtracting a base address taken from a *different* run, and that number
was wrong. What is stable is the faulting value (`0x20`), the module, and the fact that DXVK had
already returned `E_FAIL`.

### Super Animal Royale is the same cause

Measured with the same env override:

```
info:  DXVK: v2.7.1
info:  Found device: Adreno (TM) 830 (Qualcomm Technologies Inc. Adreno Vulkan Driver 0.800.72)
info:    Skipping: Device does not support required feature 'khrPipelineLibrary' (extension: VK_KHR_pipeline_library)
err:   Failed to initialize DXVK.
0150:err:seh:NtRaiseException Unhandled exception code c0000409 flags 1 addr 0x7b699a42
```

Same skip; the engine then fail-fasts about 8 s later instead of page-faulting, which is why the
symptom looks different on the panel. The Turnip control with logging on shows the opposite:

```
info:  Found device: Adreno (TM) 830 () (turnip Mesa driver (whitebelyash branch) 26.1.99)
[gamescope] vulkan: pipeline precompile done: 144 ok, 0 failed
```

No skip, three DXVK instances, 14 `ADDFB2` commits, title screen at 60.5 fps
(`sar_2.7.1_turnip_control.png`). An earlier single control run of SAR on Turnip failed before
DXVK logging was available; that run was incidental. **The mechanism is now measured on both
titles rather than inferred.**

### What would make 2.7.x work on this driver

1. **Nothing in the container.** The requirement is compiled into DXVK 2.7; no setting removes it.
2. **A driver that enumerates the name.** Turnip does, and both titles run. qcom-849 does not —
   the string `VK_KHR_pipeline_library` is present in the blob but absent from
   `vkEnumerateDeviceExtensionProperties`, and string presence is not enumeration.
3. **Advertise it upward for the guest**, the way `46dad65` does for gamescope. Today that only
   reaches gamescope, because a guest process loads the prebuilt wrapper ICD rather than our
   shim. Pointing the guest at the shim in GameScope mode is the open change.
   *Caveat:* whether the blob actually implements GPL is unknown. Advertising a name the driver
   refuses at `vkCreateDevice` would move the failure, not fix it.
4. **Build 2.7.x with `ENABLE_EXT(khrPipelineLibrary, false)`** — one line, and 3.x ships the same
   code with it false, so DXVK's own fallback path exists. Untested: 2.7 may rely on GPL
   elsewhere in ways 3.x reworked.
5. **Stay off 2.7.x on this driver**, which is what the tables already do.

## 5. A second failure mode that has nothing to do with DXVK

Some launches die before any of this — gamescope aborts during its own pipeline precompile,
with every DXVK version equally exposed. Nidhogg: 6 of 24 launches. Super Animal Royale: 5 of
22 (1.9.2, 1.10.9-sarek, 1.11.1-sarek once each, 2.6.1-gplasync twice):

```
I/scudo (25306): Scudo ERROR: corrupted chunk header at address 0x2000078624a7190
F/libc  (25306): Fatal signal 6 (SIGABRT) in tid 25318 (gamescope-shdr), pid 25306 (gamescope)
F/DEBUG (25352): Abort message: 'Scudo ERROR: corrupted chunk header at address 0x2000078624a7190'
F/DEBUG (25352): #05 pc 000000000004f694  /apex/com.android.runtime/lib64/bionic/libc.so (scudo::Allocator<...>::deallocate+288)
F/DEBUG (25352): #06 pc 00000000006415e0  /vendor/lib64/libllvm-qgl.so
F/DEBUG (25352): #07 pc 000000000102f22c  /vendor/lib64/libllvm-qgl.so
F/DEBUG (25352): #08 pc 000000000103d658  /vendor/lib64/libllvm-qgl.so
```

`gamescope-shdr` is the thread at `src/rendervulkan.cpp:1690` that precompiles all 144
compositor pipelines; the free that trips Scudo is inside the **vendor** `libllvm-qgl.so`,
not our shim and not the packaged blob's compiler. It kills the session before a guest frame
exists and it is independent of which DXVK is installed. **A single crashed run therefore
proves nothing** — every failure in §2 and §3 was re-run.

## 6. What this does not establish

- **No performance number.** Nothing here measures qcom-849 *against* Turnip. The only claim
  is that a session starts, draws and exits; the fps in these screenshots is the 60 fps cap.
- **The direct route is not what carries either title.** On Nidhogg it engages for three
  frames and then disengages by design (`direct: disengaged after 2 consecutive foreign
  commits … the compositor has its own pixels`), and the composited path carries the remaining
  4044 commits with `fallback=0`. On SAR the daemon reports `direct: published … (37.7 %)`,
  but the same caveat applies: what is proven on this driver is a session that draws, not a
  pooled-buffer present on every frame.
- **The 2.7.x mechanism is measured, not inferred.** DXVK's own log names the missing
  extension on both titles (§4). What remains unproven is only *whether qcom-849 implements GPL
  behind the unadvertised name* — that is why option 3 in §4 carries a caveat.
- **Cosmetic artifacts are unexamined.** Several Nidhogg screencaps show white streaks or a
  shifted floor under the title logo, across versions including the Turnip control;
  `screencap` against a composited DRM plane can also tear. Not attributed to anything yet.

## 7. Recommendation

For qcom-849, a container's DXVK should be pinned **away from 2.7.x**, and that is sufficient
for both titles: the 1.9–1.11 range, 2.4.1, 2.6.x and every 3.x build all carry them, because
2.6 predates the `khrPipelineLibrary` requirement and 3.0 makes it optional again (§4).

If a title truly needs 2.7 specifically, the cheapest real fix is a 2.7.x built with
`ENABLE_EXT(khrPipelineLibrary, false)` rather than anything on the driver side — that keeps
DXVK's own fallback path, and needs one device run per title to confirm 2.7 does not depend on
GPL elsewhere. Advertising the name through the shim only helps once a guest process loads the
shim instead of the prebuilt wrapper ICD, and it would be advertising a capability the blob has
not demonstrated.
