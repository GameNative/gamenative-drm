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
| **2.7.1** | bundled | 4 | **fails** | — |
| **2.7.1-1-gplasync** | profile | 2 | **fails** | — |
| 3.1.1-0 | profile | 3 | **works** | 3449 |

Every "works" row was confirmed on the panel: the Nidhogg title screen with the yellow logo,
both fencers and the "press A" prompt, at 60 fps. Montages: `dxvk_shots/montage_a.png` and
`dxvk_shots/montage_b.png`.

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
| **2.7.1** | bundled | 2 | **fails** | — |
| **2.7.1-1-gplasync** | profile | 2 | **fails** | — |
| 3.1.1-0 | profile | 1 | **works** | 5647 |

Every "works" row was confirmed on the panel: the Super Animal Royale title screen — the map
backdrop, the fox on the emu, the "開始遊戲" button — at 60 fps. Montages:
`sar_shots/montage_a.png` and `sar_shots/montage_b.png`.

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

## 4. DXVK 2.7.x fails in both titles

**Nidhogg.** Both 2.7.x builds die 1.3 s after `d3d11.dll` is loaded, before the game window
exists:

```
trace:loaddll:build_module Loaded L"C:\windows\system32\dxgi.dll" at 0000005FFBA10000: native
trace:loaddll:build_module Loaded L"C:\windows\system32\d3d11.dll" at 0000005FFBE40000: native
Unhandled exception: page fault on read access to 0x0000000000000020 in 64-bit code (0x00005ffbdb5f78).
launch: Primary child shut down!
```

The faulting PC is inside **DXVK's `dxgi.dll`** — `0x5ffbdb5f78 − 0x5ffba10000 = 0x3a5f78`,
3.8 MB into a 4.3 MB module — i.e. adapter enumeration. It reproduces at the identical
address every time for a given build (2.7.1: `0x5ffbdb5f78`, 3/3; 2.7.1-1-gplasync:
`0x5ffbe4e230`, 2/2), so it is a deterministic path, not a race. `Nidhogg.exe` never starts.

**It is not a Nidhogg-specific fault.** The same build on the payload Turnip renders the
title screen first try (`dxvk_shots/dxvk_2.7.1_turnip.png`). What differs between the two
drivers is a device extension: qcom-849 does not enumerate `VK_KHR_pipeline_library` (the
string is present in the blob; it is not in `vkEnumerateDeviceExtensionProperties`), while
Turnip does. DXVK 2.7's d3d11 backend requires it, which is what it says on a title that gets
far enough to report it — Hades II, DXVK 2.7.1, same device:

```
info: Found device: Adreno (TM) 830 (Qualcomm Technologies Inc. Adreno Vulkan Driver 0.800.72)
info:   Skipping: Device does not support required feature 'khrPipelineLibrary' (extension: VK_KHR_pipeline_library)
err:  Failed to initialize DXVK.
```

DXVK 3.x makes the same extension optional, which is why 3.1.1-0 passes on the blob that 2.7.1
cannot initialise on.

**Super Animal Royale.** The same two builds fail, but earlier and with a different signature:
the game never launches, the panel stays on GameNative's "Logging in to Steam…" splash, and
the guest raises a fail-fast about 13 s after the DXVK DLLs are staged:

```
XServerScreenKt: Extracting DXVK/D8VK DLLs for dxwrapper: dxvk-2.7.1
0150:err:seh:NtRaiseException Unhandled exception code c0000409 flags 1 addr 0x7b699a42
```

`addfb2` stops at 7 and no `present mode` line is ever emitted. **For SAR the same build also
failed on the payload Turnip in the one control run made** (gamescope reported
`driver pipeline-library names: VK_EXT_graphics_pipeline_library=true VK_KHR_pipeline_library=true`,
then `failed to read Wayland events: Broken pipe` 20 s in), so **on this title the 2.7.x
failure is not proven to be the missing extension** — only that 2.7.x is the excluded range on
both drivers tested. One run is not a verdict; this is recorded as an open question, not a
conclusion.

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
- **The 2.7.x mechanism is inferred for Nidhogg, open for SAR.** The app pins
  `DXVK_LOG_LEVEL=none` (`DXVKHelper.setEnvVars`), so neither title prints DXVK's own
  diagnosis; the Nidhogg conclusion rests on the faulting module, the Turnip control and the
  identical refusal captured on Hades II. SAR's single Turnip control run failed too, so its
  exclusion is empirical.
- **Cosmetic artifacts are unexamined.** Several Nidhogg screencaps show white streaks or a
  shifted floor under the title logo, across versions including the Turnip control;
  `screencap` against a composited DRM plane can also tear. Not attributed to anything yet.

## 7. Recommendation

For qcom-849, a container's DXVK should be pinned **away from 2.7.x**, and that is sufficient
for both titles: the 1.9–1.11 range, 2.4.1, 2.6.x and every 3.x build all carry them. A title
that must run DXVK 2.7 needs `VK_KHR_pipeline_library` to survive, which means either a shim
that aliases it upward — `46dad65` does exactly that, but the guest loads the prebuilt wrapper
ICD rather than the shim, so it only reaches gamescope — or a bump past 3.0, where the
extension stops being required.
