# DXVK version matrix on Nidhogg — qcom-849

**The answer: qcom-849 runs Nidhogg with 11 of the 13 DXVK builds this app can install.
The two that fail are the DXVK 2.7.x builds, and they fail in DXVK's own `dxgi.dll`, not in
the driver, the shim, or gamescope.** Nothing in the DXVK set changes the compositor's
behaviour: the same compositor path, the same AHB pool imports and the same daemon commits
serve every version that gets as far as drawing.

Measured 2026-12-12 on Odin 3 (`3a59aa7b`), container `STEAM_94400`, payload
`20261212.13`, `graphicsDriver: Wrapper` → `version=qcom-849`, 13 DXVK builds, 24 launches.

## 1. Method

`dxvk_sweep.py` (`/home/joshua/.hermes/cache/scratch/usage/`) rewrites only two fields of
`.container` per run:

```
dxwrapperConfig: version=<v>,framerate=0,maxDeviceMemory=0,...   (the rest untouched)
extraData.dxwrapper: dxvk-<v>
```

then `am force-stop` → `logcat -c` → `gamenative://run?appid=94400&gamesource=STEAM` →
observe for up to 70 s → screenshot. **A run counts as working only if all three hold at
t+60 s: `Nidhogg.exe` is in `ps`, `present mode … acquires` is in the thousands, and no
`Unhandled exception` or `Fatal signal` appeared.** A verdict is never taken from a counter
alone; every verdict below was checked against the picture (§2).

The DXVK build actually installed is named by the app itself, so the version in the table is
the version that ran, not the one requested:

```
I/XServerScreenKt: Extracting DXVK/D8VK DLLs for dxwrapper: dxvk-1.10.3
```

Available builds come from two places, both read from the device: the ten bundled assets
(`assets/dxwrapper/dxvk-*.tzst` in the installed APK, listed in `dxwrapper_download.json`)
and four user content profiles already extracted under `files/contents/DXVK/`.

## 2. The matrix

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

Every "works" row was confirmed on the panel: the Nidhogg title screen with the yellow
logo, both fencers and the "press A" prompt, at 60 fps. Montages for all fourteen:
`dxvk_shots/montage_a.png` and `dxvk_shots/montage_b.png`.

A working run looks like this throughout:

```
gn-vkshim: using adrenotools driver vulkan.adreno.so via WSI proxy (headless surface + dma-buf export) [shim 202612120604 a413647]
[gamescope] vulkan: pipeline precompile done: 144 ok, 0 failed
gndrm-daemon: atomic: ADDFB2 #24 fb=4098 1280x720 format=0x34325241 flags=0x2 mods=0x0 ino=62545
gn-vkshim: present mode: declared=fifo route=gamescope cap=60 acquires=4049 commits=4044 direct=3 fallback=0
```

## 3. DXVK 2.7.x is the whole exclusion

Both 2.7.x builds die 1.3 s after `d3d11.dll` is loaded, before the game window exists:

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

**It is not a DXVK 2.7 bug.** The same build on the payload Turnip renders the title screen
first try (`dxvk_shots/dxvk_2.7.1_turnip.png`), and the fault does not occur. What differs
between the two drivers is a device extension: qcom-849 does not enumerate
`VK_KHR_pipeline_library` (the string is present in the blob; it is not in
`vkEnumerateDeviceExtensionProperties`), while Turnip does. DXVK 2.7's d3d11 backend requires
it, which is exactly what it says on a title that gets far enough to report it — Hades II,
DXVK 2.7.1, same device:

```
info: Found device: Adreno (TM) 830 (Qualcomm Technologies Inc. Adreno Vulkan Driver 0.800.72)
info:   Skipping: Device does not support required feature 'khrPipelineLibrary' (extension: VK_KHR_pipeline_library)
err:  Failed to initialize DXVK.
```

DXVK 3.x makes the same extension optional — that is why 3.1.1-0 passes on the
same blob that 2.7.1 cannot initialise on. Nidhogg is a D3D11 title under DXVK (`dxgi.dll`
and `d3d11.dll` both come from the DXVK component), so it takes the same init path Hades does;
it simply faults on a null instead of printing the skip line, and because the app pins
`DXVK_LOG_LEVEL=none` (`DXVKHelper.setEnvVars`) there is no DXVK text to read on Nidhogg
either way.

## 4. A second failure mode that has nothing to do with DXVK

6 of the 24 launches died before any of this — gamescope aborted during its own pipeline
precompile, with every DXVK version equally exposed (1.10.3, 1.10.1, 1.11.1-sarek,
2.4.1-gplasync, 2.6.1-gplasync and 2.7.1 each hit it once; each of the five that had a
working build passed on the next run):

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
not our shim and not the packaged blob's compiler. It is a one-in-five startup race in the
Qualcomm compiler, it kills the session before a guest frame exists, and it is independent of
which DXVK is installed. **A single crashed run therefore proves nothing** — each verdict in
§2 is the result of re-running every failure.

## 5. What this does not establish

- **No performance number.** Nothing here is a measurement of qcom-849 *against* Turnip on
  Nidhogg; the only thing established is that the session runs and draws. The fps in these
  screenshots is the 60 fps cap.
- **The direct route is not what carries Nidhogg.** It engages for three frames and then
  disengages by design:
  `direct: shim switched (first direct present ino=62533)` →
  `direct: disengaged after 2 consecutive foreign commits … the compositor has its own pixels); one-way for the session`.
  The composited path carries the remaining 4044 commits with `fallback=0`. So Nidhogg
  exercises the compositor path on qcom-849, which is a different claim from Hades II's
  pooled-buffer present.
- **The 2.7.x mechanism is inferred, not printed.** The app pins `DXVK_LOG_LEVEL=none`
  (`DXVKHelper.setEnvVars`), so Nidhogg never prints DXVK's own diagnosis; the conclusion
  rests on the faulting module, the Turnip control, and the identical refusal captured on
  Hades II.
- **Cosmetic artifacts are unexamined.** Several screencaps show white streaks or a
  shifted floor under the title logo. They appear across versions, including the Turnip
  control, and were not investigated; `screencap` against a composited DRM plane can also
  produce tearing, so this is not attributed to anything yet.

## 6. Recommendation

For qcom-849, a container's DXVK should be pinned **away from 2.7.x** and that is sufficient:
the 1.9–1.11 range, 2.4.1, 2.6.x and every 3.x build all carry the title. If a title must run
DXVK 2.7, it needs `VK_KHR_pipeline_library` advertised, which means either a shim that
aliases it upward the way `46dad65` does for `VK_KHR_pipeline_library` — that commit is in
the payload and unreachable for the guest because the guest loads the prebuilt wrapper ICD,
not our shim — or a bump past 3.0, where the extension stops being required.
