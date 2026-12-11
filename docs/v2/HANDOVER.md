# Handover — the direct present route, as it stands

Written at `d508ce7`, branch `rework/gamescope`. Every fact here was read from the tree or
measured on a device in this round; where a number came from a log it is quoted, not
summarised. `DESIGN.md` is the *why*, `PLAN.md` is the *what next*, this file is *what
state things are in right now and what will bite you*.

## 1. What is live, per device

| | Poco X7 Pro | Odin 3 | Retroid Pocket Nova |
|---|---|---|---|
| SoC / GPU | MT6899 / Mali-G720 MC7 | Snapdragon 8 Elite / Adreno 830 | QCS8550 / Adreno 740 |
| OS | **Android 17, SDK 37** | API 35 | API 33 |
| render engine | `skiagl` | (empty) | `debug.renderengine.backend` empty |
| scan-out layout rule | `rgba (rule: sdk=37 re=gles)` | `bgra` (SDK 35, rule — engine not re-read) | `bgra (rule: sdk=33 re=gles)` |
| payload stamp | `20261211.3` | `20261211.3` | `20261211.3` |
| ICD actually on disk | **`add72544…` (hand-pushed)** | payload's own `a1f23895…` | **`add72544…` (hand-pushed)** |
| transport | USB `QGJVS86LSWROBYEI` | wireless, **unreachable this session** | USB `97c32e85` |
| route on the last run | engaged → direct, `direct=4540/4545`, `fallback=29` | not re-run this round | engaged → direct, `published 10800`, lead 35.0 % |

**The ICD on two of the three devices is newer than the payload.** `add72544…`
(894 128 B) is the Android 17 fix (§9.18); `a1f23895…` (890 840 B) is what
`20261211.3` actually carries. It was pushed into
`files/gamescope/lib/libadrenotools_gamescope.so` via
`run-as app.gamenative sh -c 'cat > …'` so a device could be tested without an APK
build. Both originals are saved at
`/home/joshua/.hermes/cache/scratch/a17/{icd_before.so,nova_icd_before.so}`. The durable
carrier is `20261212.1` (§2), which carries a fresh build of the same commit — so the next
payload install moves both devices onto the packaged ICD, and the hand-push stops mattering.

## 2. What shipped, and what is only in the tree

| | payload | carries |
|---|---|---|
| neon image fix | `20261211.1` | `pool_buffer_serves` gates both pool paths |
| usage ladder | `20261211.2` | `pool_usage_ladder` 0xb00 / 0x300 / 0x303 |
| drawn-frame switch budget | `20261211.3` | `RouteState` charges drawn frames, not wall time |
| **Android 17 / Mali driver fix** | **`20261212.1`** | `1ac083a` — advertised up, masked down, LINEAR-tiled creates |
| **layout cache fix** | **none, and not committed** | `stash@{0}` "layout cache fix + EnvAgainstRule (pending review)" |

`20261212.1` was cut by `gamescope/android/package-gamescope.sh 20261212.1` and lands through
the app: `GameNative` PR **#2613** bumps `GamescopePayload.VERSION` and the daemon library.
**The archive is gitignored**, so the PR does not carry it — it must be published to
`downloads.gamenative.app` (or shipped in an APK built with the asset in the tree) or a clean
install has nothing to fetch.

One honest wrinkle: Rust builds of the same commit are not byte-identical run to run. The ICD
inside `20261212.1` is `058d86c7…` (894 128 B), a **fresh build of `1ac083a`**, while the
binary actually exercised on both devices was the previous build `add72544…` of that same
commit — same size, same strings for all three new branches (`proxy device: masking`, the
LINEAR-only mode line, the upward advertisement). So "verified on device" and "shipped in the
payload" are the same commit and the same code paths, not the same bytes.


`git stash list` is not empty on purpose. The layout cache work (`+172 −19` across
`modules/gndrm-android/src/layout.rs` and its tests) is correct and was measured, but it
was stashed mid-round when the Poco's OS update took the compositor down; it was never
re-reviewed. **Do not `git stash drop` it.** Restoring it also wants the app-side KDoc
fix (`GameNativeDrm.kt:51` says the layout is "valid after `nativeStart`"; both callers
ask *before*, and PR #2325's own contract says "valid **without** a session").

## 3. Audits and gates, as of `1ac083a`

```
cargo test --workspace
  144 adrenotools_gamescope lib · 2 lsfg_engine · 13 shim_integration
  158 gndrm-daemon lib · 42 golden · 8 diag · 1 present_alloc_bench
    5 layout · 4 log_policy · 9 vsync · 16 gndrm-uapi · 2 dump
cargo clippy --workspace --all-targets -- -D warnings     clean
tools/build-android.sh                                    PASS
tools/check-exports.sh    20 gamenative_drm · 3 gamescope · 7 npu · 14 shim   PASS
tools/check-elf-deps.sh   gamenative_drm 91 · gamescope 134 · dmabuf-test 89
                          wsi-test 131 · icd_probe 53 · npu 84 · xtree 55
                          scaling-mode 33 undefined, all provided            PASS
android/check-no-libandroid.sh   87 ELF(s), none NEEDs libandroid.so
                                 (1 exempt: libVkLayer_gamescope_npu.so)     PASS
android/check-payload-closure.sh 20261211.3, no UNRESOLVED/MISSING           PASS
```

The one audit that **cannot** pass is cross-target clippy for the Android-only crate:

```
cargo clippy -p gndrm-android --target aarch64-linux-android -- -D warnings
  error: this expression creates a reference which is immediately dereferenced
  (× 14, all needless_borrow, all pre-existing)
```

Host clippy is clean, so these only appear when the crate is compiled for the device
target. Mechanical to fix; not touched, because the crate was in flight.

**No gamescope patch was added.** The highest patch is still
`android/patches/gamescope/0051-A55-cursor-plane-on-gamenative-drm.patch`; the next free
number is `0052-A56`. The gamescope tree at `25bcf2e7` carries 29 dirty files — that is
the A55 train applied in place, and it must not be committed.

## 4. Open items, in the order I would take them

1. **Publish `20261212.1`.** The payload is cut and the app PR (#2613) names it, but the
   archive is gitignored, so it has to reach `downloads.gamenative.app` before that PR lands
   — otherwise a clean install fetches a 404. The devices still carry the `.3` payload with a
   hand-pushed ICD (`add72544…`); the first launch after `.1` installs replaces it.
2. **The layout cache fix.** Restore `stash@{0}`, review, commit, and correct
   `GameNativeDrm.kt:51` in the same change. Then the *second* half: even a keyed cache
   re-reads a process global, so the layout must be written once per session for both
   modes, or passed explicitly instead of through the environment.
3. **`sdk >= 36 && GLES → rgba` costs Adreno the whole route.** `layout.rs:98` forces
   `Rgba8888`; `rgba` + SDR is pool format 1; on Adreno format 1 is the one format that
   never carries the route (§9.15). This is a live default on every Android 16+ Adreno,
   not an E7 concern, and it was accepted knowingly in PR #31 (BGRA devices keep
   Xwayland scan-out, RGBA devices give it up). Either find a `bgra`-shaped pool that
   still suits SurfaceFlinger, or state the trade in the app.
4. **Should `allow_ahb` be a gamescope fallback?** `lib.rs:~354` sets
   `allow_ahb = !is_gamescope_binary() && !is_xwayland_binary()`. On the Poco the
   dma-buf route is refused by the driver and the export emulation only works because it
   falls through to the AHB path — which it reaches *despite* that flag, via
   `try_create_image`'s failure path. Making the flag per-call rather than per-process
   would let a driver change degrade instead of kill the compositor. Shim change, no app
   change.
5. **E7 is parked** (§5 below).
6. **`probe.rs`'s `measured=` is self-fulfilling.** `verdict_for` (`probe.rs:62`) calls
   `asc::allocate_ahb`, which keeps a compressed allocation only when
   `advertises_compressed(format)` (`asc.rs:4961`). So the probe reports the ladder's
   terminal rung as the measurement: on Mali `verdict=Linear` no longer means "gralloc
   refused", it means "the plane did not promise". The line is honest about the buffer
   the pool will hold and dishonest as a statement about the allocator. Fix by measuring
   with a deliberately over-advertising plane, or by naming the field `pool=`, not
   `measured=`.
7. **`--debug-layers` is dead in this fork.** `main.cpp:796` sets `g_bDebugLayers`;
   `DRMBackend.cpp:577` declares it `extern` and nothing reads it. `liftoff_log_scope`'s
   ceiling is `LOG_INFO`, so `LIFTOFF_DEBUG` never prints either. Reviving it is
   `0052-A56` under the two-PR rule.
8. **Re-measure Mali.** Every AFBC / usage-matrix number in §9.15 was taken on the
   **pre-Android-17** blob. The current driver lists no `VK_EXT_image_drm_format_modifier`
   at all, so the modifier sweep has to be redone before any Arm-family claim is made
   again.
9. **The 14 `needless_borrow` lints**, the `pushes.rs` doc-comment contradiction, and the
   park-timeout one-shot that prints `(ino,ticket)`.
10. **Remove the diagnostic binaries** (`/data/local/tmp/{gn-mod-probe,gn-usage-matrix}`
    on the Poco) when the measurements stop being useful.

Push, branch and stash cleanup are the repo owner's, not a handover step.

## 5. E7, parked

E7's mechanism is complete, measured, committed, and **off by default**
(`GNDRM_SCANOUT_COMPRESSED`, no hits in the app). Parking it costs nothing that runs
today, and it is parked for three separate reasons, none of which is a bug in it:

- **On Adreno it cannot be reached.** Only format 1 compresses and format 1 is the one
  format that does not route under SDR (§9.15). Compression and the direct route are
  mutually exclusive on that vendor, today.
- **On Mali the routing format compresses but cannot be described.**
  `advertises_compressed` names Qualcomm UBWC only; an Arm/AFBC word has no producer, and
  a constant with no producer advertises a layout nothing allocates (§9.15).
- **The instrument that would say why is dead** (item 7).

Reopen it when one of these changes: the Adreno pool-format rule, a source for an
AFBC/SBWC mode word at plane-build time, or `0052-A56`. **What parking must not do is let
the arm rot silently**: it is 3 steps of code and 6 tests that no default session
executes.

## 6. Running a session (the loop that works)

```bash
ADB=/home/joshua/Android/Sdk/platform-tools/adb
$ADB devices -l                      # never reuse a wireless address
$ADB -s <serial> shell am force-stop app.gamenative
$ADB -s <serial> shell logcat -c
$ADB -s <serial> shell input keyevent KEYCODE_WAKEUP
# the deep link MUST be one argv string or & eats the second parameter
$ADB -s <serial> shell "am start -a android.intent.action.VIEW -d 'gamenative://run?appid=<id>&gamesource=STEAM'"
```

Then grep for, in this order: `proxy prereq`, `scan-out layout=`, `export-emu: image`,
`direct: engaged`, `direct: shim switched`, `direct: published`, and the one-line counter
block (`acquires=` / `direct=` / `fallback=`). A screenshot is the only proof of picture;
counters are not.

Push an ICD without an APK build (and put it back afterwards):

```bash
$ADB -s <serial> exec-out run-as app.gamenative cat files/gamescope/lib/libadrenotools_gamescope.so > backup.so
$ADB -s <serial> shell run-as app.gamenative sh -c 'cat > files/gamescope/lib/libadrenotools_gamescope.so' < libadrenotools_gamescope.so
$ADB -s <serial> exec-out run-as app.gamenative cat files/gamescope/lib/libadrenotools_gamescope.so | md5sum
```

## 7. Traps that cost time this round

- **`mergeLegacyDebugAssets` never prunes.** A stale `*.tzst` in the merged assets dir
  ships alongside the new one; delete it by hand.
- **Your own `adb` commands land in logcat** and will match your greps.
- **The wireless Odin disappears entirely**, not just its port. A refused `adb connect` is
  evidence about the port, never about the device.
- **An OS update can remove a driver extension** and, with it, every earlier measurement
  of that vendor blob (§9.18).
- `env -u ARGV0` before any cargo command; never `cargo build --target
  aarch64-linux-android` directly (`tools/build-android.sh` owns the NDK wiring and the
  audits); check `pgrep -f '[c]argo'` for a stale lock before blaming a gate.
- `adb` is not on `PATH`. `llvm-strip` and the NDK live under
  `/home/joshua/Android/Sdk/ndk/29.0.14206865`.
- A `jniLibs` `.so` will never md5-match the tree artifact inside an APK — Gradle strips
  it. Compare `llvm-strip --strip-unneeded` of both.
