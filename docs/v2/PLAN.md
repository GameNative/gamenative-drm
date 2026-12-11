# v2 — plan for the direct present route

Execution plan for `DESIGN.md`. Steps are ordered so every one can be reverted on
its own, and so nothing is deleted before a measurement has proved it is dead.

| | step | ships | reversible | needs a build |
|---|---|---|---|---|
| E0 | measure what the estimate is missing | — | — | no |
| E1 | cache the `TEST_ONLY` verdict (composited route) | yes, on `master` | yes | yes |
| E2 | wire: `RouteNote` + `PresentRequest` | with E3 | yes | yes |
| E3 | daemon: `publish_direct` + the engagement rule | with E2 | yes | yes |
| E4 | ICD: `present_direct` + per-frame fallback | yes | yes | yes |
| E5 | **the A/B gate** | — | — | yes |
| E6 | retire what the route makes dead | only after E5 passes | yes | yes |
| E7 | compression other than UBWC | yes | yes | yes |
| E8 | docs, audits, handover | yes | — | yes |

There is no app step, because the route has no user-visible surface: it is
inferred from what gamescope does (`DESIGN.md` §4, §7.2). Nothing in
`GameNative/` changes — no new JNI, no new container extra, no predicate in
Kotlin.

E1 is first and deliberately separate: it improves the sessions that *stay* on the
composited route, needs no protocol change, and its number tells us how much of the
daemon's 3.7 pp the atomics were worth before anything is deleted.

---

## E0 — measure the one unknown

**Why.** `DESIGN.md` §9 is a range, not a number, because one quantity is
unmeasured: how much of the daemon's 3.7 pp is atomic emulation versus publish.
Everything else is measured.

**No build, no instrumentation.** Two `/proc` snapshots of the app pid, three
seconds apart, summing only `gndrm*` and `gn-*` threads. `top -H` does not work on
toybox; per-thread `/proc` does (recipe and parsing pitfalls: `gamescope-drm` skill,
`references/cpu-attribution.md`, which also names the `rsplit(')', 1)` trap when
parsing thread names).

```
adb shell "run-as app.gamenative cat /proc/<pid>/task/*/stat" > t1; sleep 3
adb shell "run-as app.gamenative cat /proc/<pid>/task/*/stat" > t2
# per tid: (utime + stime) delta x 10 ms / 3 s
```

Run it at the 120 cap, in the same scene as the capped arm, so it is comparable to
the 3.7 pp figure.

**Gate.** One number: `emulation_pp = daemon_pp − publish_pp`. If publish + release
+ gate is ≥ 2.5 pp, the route's ceiling drops to ~0.6 pts of 8 cores and **E2–E4
should not be built**. If it is 1.5–2 pp, the estimate stands.

**Result — run.** Hades II title screen, 358.6 fps, uncapped, mailbox, gate off,
panel 120.98 Hz, 30 s window on device `3a59aa7b`:

| group | pp of one core |
|---|---|
| `gndrm` (atomic emulation) | 1.03 |
| `gndrm-vsync` | 0.43 |
| `gn-release` | 0.23 |
| `gndrm-commit` (publish worker) | **0.00** |
| **daemon total** | **1.73** |
| shim (`gn-present` 1.26 + `gn-wl-dispatch` 0.30) | 1.56 |
| `gamescope` | 5.45 |
| **display stack** | **8.73** = 1.09 pts of 8 |

**Gate passed with room**: publish + release + gate is **0.23 pp**, an order of
magnitude below the 2.5 pp stop condition. Publish is not merely cheap — `gndrm-commit`
is at zero, because the ASC `apply` is one-way and the binder cost lands in
SurfaceFlinger. **Proceed to E1.**

Two caveats this run established and that E5 must respect: `gamescope`'s 5.45 pp is an
**uncapped ceiling** (353 commits/s), so a capped session's saving is nearer 0.6 pts;
and the run exposed the missing coalescing rule that §7.6 and E3 step 5 now carry.

**Revert.** None needed.

---

## E1 — cache the `TEST_ONLY` verdict

**Why.** Every *composited* frame carries two atomic requests: libliftoff
test-commits on **every** `liftoff_output_apply`, including the warm path
(`alloc.c:851`), and gamescope then commits for real (`DRMBackend.cpp:4642`). The
first is pure verification — the daemon parses, validates and returns
`DispatchResult::ok` without touching state (`commit.rs:352`–`358`).

This step is **not part of the route**. It is the one piece of work here that
improves the path the route leaves behind — effect sessions, HDR sessions, windowed
sessions — and it lands first because it is free.

**Files.** `modules/gndrm-daemon/src/commit.rs` only.

**Change.** After `validate_commit` succeeds on a non-test commit, store a digest of
the accepted request (property ids + values, **minus `FB_ID`**). A `TEST_ONLY` whose
digest matches returns `ok` immediately, skipping the parse and checks 1–3
(`commit.rs:618`–`657`). Invalidate on: mode change, connector change, client-cap
change, cursor-plane change, `ALLOW_MODESET`, `fbs` table growth, and any failed
commit.

**`FB_ID` is excluded from the digest but not from the checks.** On every hit the two
framebuffer-dependent checks still run — the cursor size limit (`commit.rs:704`–`737`)
and `foreign::publishable` (`:739`–`772`), both now in `Device::fb_checks` (`:703`). Skipping the second is what its own comment
calls "a black window": a compressed client image would pass the test, libliftoff
would keep it on the plane, and nothing would publish it. Both are table lookups into
`stores.fbs`, so a hit costs two lookups instead of a parse, four range validations
and a simulate-onto-copies pass — which the device run then priced at **nothing
measurable** (§2.1). Full reasoning: `DESIGN.md` §2.1.

Explicitly **not** a cache of "the answer is ok" — a digest of the exact request
that was validated. A request that differs in any property falls through.

**Gate.**
- `cargo test -p gndrm-daemon` — a byte-identical `TEST_ONLY` after an accepted
  commit returns `ok` without touching the stores; a one-property change does not.
- `cargo clippy --all-targets -- -D warnings`, zero warnings.
- On device: `ATOMIC heartbeat` unchanged in count (the shim still sees two),
  `hits=N misses=M` on a new ungated line, and the paint thread's wall time per
  frame down.

**Done.** Five host tests in `tests/golden.rs` (`a_repeated_test_only_is_answered…`,
`a_one_property_change_is_not_a_cache_hit`, `a_refused_commit_drops_the_verdict`,
`a_new_framebuffer_drops_the_verdict`, and the one that must never fail —
`a_cached_verdict_still_refuses_a_compressed_framebuffer`, which asserts `(1, 0)`, i.e.
the *hit* path refused it rather than a full validation). Device, composited route:
`atomic: test cache hits=11992 misses=8 (99.9% of 12000)`.

**The third gate failed, and that changes what this step is worth.** `gndrm` read
1.13 pp against E0's 1.03 at a matched 346 commits/s, with the daemon at 1.87–1.90
against 1.73 — 0.10 pp *higher*. Per-frame work added since E0 (`note_guest_ino`, one
mutex and one set insert per present mark, on the same thread) more than covers it. So
the second validation is below this measurement's resolution: E1 deletes work and buys
no measurable CPU. See `DESIGN.md` §2.1. Do not cite E1 as a performance win.

**Risk.** A stale verdict admitting an invalid state. Bounded by the invalidation
list, and by the fact that the real commit still validates — the cache answers the
*test*, never the commit.

**Revert.** One flag: `GNDRM_TEST_CACHE=0`.

---

## E2 — wire: `RouteNote` and `PresentRequest`

**Files.** `modules/gndrm-uapi/src/wire.rs` (both messages + their tests),
`icd_shim/src/scanout.rs` (a send that attaches one descriptor — `send_frame` and
`send_frame_nb` at `:163`/`:177` carry no control buffer today; the pattern is
`scanout.rs:1145`), `modules/gndrm-uapi/src/drm.rs` if a capability needs naming.
The daemon's receive side already parses `SCM_RIGHTS` and returns the descriptor
(`asc.rs:4349`), so nothing changes there.

**Change.** Two fixed-length messages, following the file's conventions exactly
(`magic:u32` first, `LEN`, `encode`/`decode` round-trip tests, doc comment naming the
ASCII magic and the direction):

```
RouteNote      "GNR1"  daemon -> shim   route:u32, seq:u32,
                                        reserved:u32                    (16 B)
PresentRequest "GNPR"  shim -> daemon   flags:u32, ino:u64, ticket:u64,
                                        id:u64                          (32 B)
                                        + optional SCM_RIGHTS fd (reserved)
```

`RouteNote` is the daemon *announcing* the route it inferred; nothing sets it from
outside. `PresentRequest` carries `ino`, `ticket` and present id, so on the direct
route it **replaces** both `PresentMark` (`wire.rs:652`) and `FrameAcquired`
(`wire.rs:581`). They are not removed in this step — that is E6, after the gate.

Add the magic-uniqueness coverage: every message's test asserts its magic against the
others (`wire.rs:1407`–`1416` is `BufferReleased`'s). **`GNR1` and `GNPR` must be
added to each of those lists**, or a future message can silently collide.

**Gate.** `cargo test -p gndrm-uapi` and the shim's own tests: the round-trip, the
magic-uniqueness, and — because the send side is new — a descriptor round trip
through the scan-out channel's `sendmsg`/`recv_msg` pair on a real socketpair
(`scanout.rs:1145` is the helper to reuse). Decoding an unknown length must fail
cleanly (`decode` returns `None`), so an older daemon skips the frame rather than
desynchronising — the rule the serve loop already follows (`asc.rs:3270`).

**Risk.** None at this step: nothing sends either message yet.

---

## E3 — daemon: `publish_direct` and the engagement rule

**Files.** `modules/gndrm-daemon/src/lib.rs` (`Presenter` trait, `Device` route
state), `modules/gndrm-daemon/src/pace.rs` (**new**: the coalescer, and the only part
of this step that can be tested on a host), `modules/gndrm-android/src/asc.rs`
(serve-loop dispatch, `AscPresenter` impl, the engagement test in `publish`, and the
IO the pace does not do — which descriptor belongs to the held frame, and the release
note that answers a dropped one).

**Change.**

1. `Presenter::publish_direct(&mut self, ino, ticket, id, fence)` with a default
   that closes the fence (mirroring `publish_cursor`'s default, `lib.rs:481`–`489`).
   **`gndrm-daemon` stays Android-free**: the trait lives there, the
   `HardwareBuffer` implementation lives in `gndrm-android`.
2. `AscPresenter::publish_direct` = resolve ino (`pool.resolve`), build the rect with
   `scanout::layer_rect(direct_crtc, mode, window)`, one
   `ASurfaceTransaction_setBuffer` + `apply`, arm the completion that queues
   `note_present_done(id, latch_ns)`, then `watch_release(ino, ticket, fence, 0)`.
   Reuse the existing `publish` body's rect arithmetic and logging, not a copy. Sets
   `last_direct = Some(ino)`.
   - **`direct_crtc` is not optional.** `layer_rect`'s first argument is the plane's
     `crtc_x/y/w/h` in mode pixels (`scanout.rs:64`), not the mode. A guest rendering
     720p into an 800p mode reaches scan-out with a plane scale; a rect computed from
     mode and window alone publishes the buffer into the wrong box at the wrong
     scale. Stash the engaging commit's plane rect in step 4 and pass it through.
   - **The latch report is load-bearing.** `PresentDone` is queued by the presenter's
     own completion (`asc.rs:644`), not by the compositor. Without it
     `vkWaitForPresentKHR` falls to the two-period grace (`present.rs:418`), i.e. a
     16.7 ms stall per wait at 120 Hz. `PresentRequest` already carries `id`.
3. Serve-loop dispatch next to `PresentMark::decode` (`asc.rs:3265`), before the
   allocator fallthrough.
4. **The engagement rule — three states, not two.** `Route::{Composited, Switching,
   Direct}` in `AscPresenter::publish`, where `pool.resolve(ino)` already happens
   (`asc.rs:1831`). `Switching` is required because the shim only stops committing
   after `RouteNote` arrives asynchronously: going straight to `Direct` compares each
   commit against `last_direct`, which the first `PresentRequest` has not yet set, and
   the rotating pool makes the very next commit name a different inode — the route
   disarms itself two frames after engaging. So:
   - `Composited` + a commit whose primary framebuffer is an inode the **guest
     presented** (`guest_presented`, fed by its `PresentMark`), no cursor plane, no
     `lsfg_pacing()` → `Switching`, stash `direct_crtc`, arm
     `ROUTE_SWITCH_MAX = 500 ms`; present as today. **The window starts when a shim is
     told, not when the route engages**: measured on device, the engage precedes the
     scan-out channel's subscribe by 3.8 s at start-up, so a clock counted from the
     engage expires with nobody able to hear it (§9.2 of `DESIGN.md`). It therefore does
     not run while no `CAP_ROUTE_NOTE` subscriber exists, and every subscribe restarts
     it — `RouteState::timeout(now, shim_waiting)` and `rearm_switch`. **Not
     `pool.resolve`**: the
     preload shim redirects gamescope's own dma-heap allocations into the same pool,
     so pool membership cannot distinguish a scan-out from a composite.
   - `Switching` + any commit → **present it**, always, whatever its ino (suppressing
     here would turn "the shim never switched" into a black screen). **The deadline is
     its only exit**: a composite while switching is the ordinary case, not evidence.
   - first `PresentRequest` served → `Direct`, `last_direct = ino`.
   - `Direct` + a commit naming `last_direct` → present nothing (the redundant
     re-commit); a commit naming a *different guest inode* → present it (the pool
     rotates, and gamescope still has commits in flight from before the switch); a
     commit naming **no guest inode** → `Composited`, present once, one-way.
   Every transition logged once, ungated. Full rules: `DESIGN.md` §7.2.
5. **`publish_direct` coalesces to the panel's latch grid** (`DESIGN.md` §7.6), and the
   rule lives in `gndrm-daemon/src/pace.rs` rather than in the presenter: `gndrm-android`
   is `#![cfg(target_os = "android")]`, so presenter code has no host build and no host
   tests. `DirectPace::admit(frame, now_ns, period_ns)` returns
   `Admit::{Publish, Hold}`; the caller reports the outcome with `on_published` /
   `on_failed`, because a failed publish must not advance the latch point.
   At most one publish per latch point, and **the newest frame wins**: a frame that has
   waited out its period is dropped for the request that just arrived, which costs no
   latency and describes the same content sooner.
   Every dropped frame is returned as `stale` and must be answered with an immediate
   `BufferReleased` for its ticket — without that note the 3-deep pool starves in three
   frames.
   This is measured, not defensive: the composited route takes 353 commits/s and
   publishes 120.8/s (`publish=1208 vsyncs=1210` on the device capture), a 2.9:1
   coalesce that `publish_direct` does not inherit. A capped session never reaches the
   path (121/s in, 121 out), so the rule is a no-op there and costs nothing; a session
   with no known panel period publishes every frame rather than guess one.
   Every refusal and every supersede answers its ticket with a `BufferReleased`
   (`RELEASE_REFUSED` / `RELEASE_SUPERSEDED`): the slot was parked on a release that
   will not come, and the park timeout is the wrong answer to a decision the daemon
   already made.
6. While `Direct`, `ioctl_atomic` for a non-test commit **always returns the flip
   event and never an error** (`DRMBackend.cpp:4718` hangs on a refusal), and
   presents nothing when the commit resolves to `last_direct`; a non-pool commit
   presents once and disengages. `TEST_ONLY` still validates normally.
7. `RouteNote` pushed on subscribe and on every change, with `seq`; the subscribe
   reply carries the route in force (`RouteState::current_note`), because the verdict
   is usually reached before the guest connects its scan-out channel — and restarts the
   switch deadline (`rearm_switch`), because that shim is being told the verdict now
   and must get the whole window from that moment.
8. Disengage on `nativeRetargetSurface` and `nativeStop`: the layer the buffers were
   fitted to is gone, and the pool is torn down.
9. Disengage when a direct publish's buffer extent no longer matches the engaged plane
   rect: `setGeometry` stretches into a frozen destination box (only the *mode*-to-window
   fit letterboxes), so a mid-session resolution change would distort the panel.
10. **Make the publishability gate route-aware** — *lower priority than step 11, which
    measured as the actual blocker: the buffer this step is about never reaches validate,
    because the allocation is refused one layer earlier.* `validate_commit` refuses a
    framebuffer `foreign::publishable` rejects, because the composited path copies rows out
    of it. The direct route copies nothing: it publishes the guest's `AHardwareBuffer` and
    lets SurfaceFlinger own the layout. So a buffer the guest presented must be **accepted**
    at validate time even when its modifier is one the row copy cannot read
    (`modifier=0x500000000000001`). Keep the refusal for every other buffer: it is what
    prevents the black window, and it must still fire when the route is not direct. `validate_commit` refuses a framebuffer
    `foreign::publishable` rejects, because the composited path copies rows out of it. The
    direct route copies nothing: it publishes the guest's `AHardwareBuffer` and lets
    SurfaceFlinger own the layout. So a buffer the guest presented must be **accepted** at
    validate time even when its modifier is one the row copy cannot read — measured as the
    single refusal that stops gamescope ever scanning out on this hardware (`DESIGN.md`
    §9.3, `modifier=0x500000000000001`). Keep the refusal for every other buffer: it is what
    prevents the black window, and it must still fire when the route is not direct.
11. **Make the guest's swapchain pool-owned.** *Superseded — do not implement.* The padded
    length was the symptom, not the cause: the guest allocated UBWC because the plane's
    `IN_FORMATS` advertised it, and with a LINEAR-only advertisement the allocation is
    `3686400 B`, mode-matches exactly and `scanout: alloc … -> mode-matched 1280x720`
    (`DESIGN.md` §9.6.1). The advertisement is now derived from the session layout rather
    than switched by an env var (§9.12). A shim-side padded match would have handed a UBWC guest a tight
    linear buffer — out-of-bounds write — which is why the version of this step that was
    written was reverted. Kept for the record and for a device where the plane must
    advertise UBWC. Original text follows. `DESIGN.md` §9.4: the guest asks dma-heap for
    `w*h*4 + metadata` (measured 3710976 B for 1280×720, i.e. +6 pages of UBWC metadata),
    which matches no connector mode exactly, so the shim sends the bare length; the daemon
    resolves lengths against `by_len`, which at swapchain-creation time holds only the mode,
    so it refuses `EINVAL` and the buffer stays a foreign dma-buf for the session. Teach the
    shim to send the geometry it already knows when a length falls in `[w*h*4, w*h*4+slack]`
    for a connector mode or `GNDRM_SCANOUT_NESTED`, so the guest's swapchain is allocated
    from the pool. **This changes what the guest renders into** — a pool `AHardwareBuffer`
    under gralloc, not its own UBWC allocation — so it needs its own run and its own abort:
    the failure mode is a guest that renders into a layout its shim cannot present, which is
    a black window. Gate: `scanout: heap alloc … -> daemon buffer` for the *guest's* frame
    size, then `guest_inos` intersecting a committed inode, then `direct: engaged`.

12. **RESOLVED — the release source was a dropped frame type.** The acceptor was alive
    (renamed `Thread-56`, not missing), the completion callback fired, and `drain_retired`
    had no branch for `PresentRequest`: every present from the guest's channel, after a
    start-up supersede moved it to the retired list, was read and discarded. Fixed by
    serving it where it arrives (`5868086`); closing the connection instead was measured
    and costs the whole route. What remains is a different defect — the panel takes 94.8 of
    120 latches/s with 27 % of intervals doubled, and a quarter of acquires still expire on
    the park bound, because publishing is not phase-locked to the latch grid. Original text
    follows.

    *This is the step that decides what the guest can run at.* `DESIGN.md` §9.7: every slot is freed by `release_note_limit_ns()` — 98.7 %
    of parks — because the previous-release fence never arrives (`sf fence: done=1` in 80 s
    at 175 presents/s). Two candidates, and the probe already exists:
    - **Find the completion.** One completion in 80 s is not "no fence available", it is
      "the callback is not being delivered". A blocked looper thread is the leading
      hypothesis: `setOnComplete` posts to the looper the presenter prepared, and if that
      thread is inside a blocking acquire the callbacks queue behind it. Test by giving the
      callback its own looper, or by counting on the shim's side whether any `BufferReleased`
      was ever sent with a fence-derived `source`.
    - **Reserve instead of park.** The daemon names the inode it latched; the shim excludes
      that slot and never waits. A 4-deep pool then leaves 2-3 slots free. Cheap, needs no
      fence, and weaker: it assumes SurfaceFlinger's hold is bounded by one period instead of
      knowing it, which is the assumption that tears.

    Gate: a session at >300 presents/s with `slot_waits` under 5 % of `acquires` and
    `park_timeouts` under 1 %. Only then is a wall-power comparison at equal frame rate
    meaningful, and only then does E5 mean anything.

**Gate.**
- `cargo test` in `gndrm-daemon` (host, no Android), one test per rule: a fake
  `Presenter` records `publish_direct`; a `PresentRequest` repeating a served ticket
  publishes nothing and closes its fence; a commit resolving to a pool inode enters
  `Switching`; **a second pool commit while `Switching` still presents and stays in
  `Switching`** — the regression a two-state design ships; a `PresentRequest` moves
  `Switching → Direct`;  `Switching` past its deadline returns to `Composited`; **a `Switching` route with no
  `CAP_ROUTE_NOTE` subscriber never expires** (the start-up ordering that spent the
  device run's only attempt) and **a late subscriber gets the full window from its
  subscribe**; a
  composite while `Switching` **stays in `Switching`** (it is the ordinary case); on
  `Direct`, a commit naming `last_direct` presents nothing **but still returns a
  flip**; a commit naming a *different pool inode* presents and **keeps** the route;
  a commit naming no pool inode presents once and leaves the device on `Composited`.
  The "always returns a flip" case is the one that hangs a session if it is wrong —
  assert it for every branch of all three states.
- Coalescing, nine cases in `pace.rs::tests` — host tests, because the presenter's own
  crate compiles to nothing on a host: a capped stream publishes every frame; an
  overproducing stream publishes at the panel's cadence within quantisation and every
  frame is accounted for as published, superseded or pending; **a three-deep pool never
  starves** (slot by slot); the newest frame wins at the latch point; a failed publish
  does not advance the latch; an unknown period publishes every frame; the first frame
  publishes at once; at most one frame ever waits; `reset` returns to the first frame.
- `check-no-libandroid.sh` passes — this is the step most likely to break it.
- On device — **the route works** (`DESIGN.md` §9.6). `dr=direct`, `commits=4` for the whole
  session, coalescing 351/s in → 107/s out (3.3:1), `gamescope` 5.45 pp → 0.20 pp, panel
  correct. It needed a LINEAR-only `IN_FORMATS` (§9.6.1, since §9.12 the derived default)
  and the absence of `GNDRM_EXPORT_AHB=1` (§9.6.2). The six runs before that, in §9.2–9.5, were the route being
  unreachable for a reason
  none of them could see until the C shim's log gate was on: the guest's frames are
  *foreign*, not pool-owned.** The pool serves the 1920×1080 allocations (gamescope's own
  output) and refuses every frame-sized request the guest makes, because the guest asks for
  `1280×720×4 + 6 pages of UBWC metadata` and neither the shim's mode-matched path nor the
  daemon's `by_len` can resolve a padded length for a geometry that is not in the table yet.
  Nothing downstream of engagement has run on hardware, and no `PresentRequest` has ever
  been served.  What is still owed is E5 plus a judder defect. The route is live and answered: every
  present gets its release note (`rnotes` 1:1 with `direct`), the guest runs at 357 fps
  and the panel is fed again. But the panel takes 94.8 of 120 latches/s, 27 % of intervals
  are doubled, and a quarter of acquires still expire on the park bound — publishing is not
  phase-locked to the latch grid (`DESIGN.md` §9.7.3). The earlier runs were:
  Run 1 (`pool.resolve`) engaged immediately and proved only that pool membership cannot
  refuse; run 2 (`guest_presented`) never engaged and its one-shot probe cannot say why.
  The switch's 500 ms deadline also expired 3.8 s before the shim's first note, now fixed
  as in steps 4/7. **The gate for the next run** is the probe: `guest_inos=` must become
  non-empty (the ICD's marks arrive) and a commit must name one of those inodes — i.e.
  gamescope actually scanning the guest's buffer out — before `direct=` can be expected
  to climb.

**Risk.** Four: a refusal hangs the compositor; a commit dropped as "redundant"
freezes the panel on an old buffer; the route engaging in a session that does need the
compositor; and `Switching` being omitted or exited too eagerly, which is the
two-frame disarm described above. Mitigated by engagement requiring a positive fact
(gamescope scanned out a pool buffer) rather than an absence, by `Switching` presenting
everything while it waits and leaving only on a deadline that belongs to the shim, and
by disengaging only on a commit the pool does not own.

**Ship it engage-capable but with `PresentRequest` unserved** — inference on, publish
off — so a regression in the inference shows as a wrong log line rather than a wrong
frame.

**Revert.** A **compile-time** constant, `FORCE_ROUTE_COMPOSITED`, which pins the
state machine at `Composited` and never pushes `RouteNote(1)`. It cannot be an
environment variable: the daemon runs inside `app.gamenative`, and no container
`GNDRM_LOG_*`-style env reaches it (that is why §8 of `DESIGN.md` makes the daemon's
log lines ungated). Two APKs from the same source, differing in that one constant, are
also what E5's control arm uses.

---

## E4 — ICD: `present_direct` and per-frame fallback

**Files.** `icd_shim/src/proxy.rs` (`present_dispatch` at `:4030`),
`icd_shim/src/scanout.rs` (a `send_present_request` with the fd, and a route flag fed
by `RouteNote`).

**Change.** The branch goes where the wl commit is, not at the top of
`present_dispatch`: in `commit_real`, after the render fence has been waited
(`proxy.rs:2485`–`2493`) and the ticket minted, a direct-route frame sends `GNPR` and
returns instead of committing to the surface. That placement is what makes the fence
question disappear — a request that arrives after the wait describes a buffer the GPU
has already finished, so **no descriptor is sent** (the `HAS_FENCE` flag stays reserved
for a producer that can export one). The ticket minting was hoisted so both routes mint
exactly one per frame; `send_present_mark` is now composited-only, because `GNPR`
carries the same three fields. It enters the same in-flight/queue discipline `present_fifo` uses
(`proxy.rs:3850`), so the park still happens in the present worker (`proxy.rs:8984`)
and the acquire side is unchanged. On any failure — send error, route not direct, ino
not pooled, or a `PresentRequest` the daemon refused — fall through to the existing
dispatch for that frame. The refusal path matters from the first day the route can
engage: the daemon disengages before the shim learns of it, so a frame already queued
as `GNPR` must degrade to the wl commit rather than be dropped.

**The wl path stays.** Both routes live in the binary; the direct one is a branch.

**Gate.**
- `cargo test -p adrenotools_gamescope` — the existing swapchain tests must pass
  unchanged; add one that a direct present with an unpooled ino falls back to the wl
  path rather than dropping the frame.
- On device with the app built `FORCE_ROUTE_COMPOSITED` (E3's revert constant): no
  `RouteNote(1)` is ever pushed, the shim never switches, and the session is identical
  to today's.
- On device with the route engaged: `proxy commit:` lines stop, the new
  `proxy direct:` line counts per second, and `wl_buffer.release` disappears from the
  census while `presented/s` still reads 120.

**Risk.** A slot parked but never unparked — the failure that freezes a session. It is
the known hazard (`park_timeouts`), and on this route the release note is the *only*
signal, so the 500 ms watchdog (`asc.rs:820`–`824`) must be proven to fire. Gate:
force a missing note and watch the session recover.

---

## E5 — the A/B gate

**STATUS: RUN, 2026-12-10 — see `DESIGN.md` §9.10.** Measured, and the answer is yes with a
caveat that changes the emphasis:

```text
                          direct        composited
gamescope CPU           0.06 pp of 8    1.89 pp of 8
GPU busy (mean of 60 s) 25.9 / 26.9 %   40.0 / 42.9 %
guest presents          120.9/s         121.1/s
```

The control did **not** need the `FORCE_ROUTE_COMPOSITED` build this section called for.
Dropping `GNDRM_SCANOUT_LINEAR_ONLY` from the container's `envVars` makes the guest's pixmap
foreign again and the route cannot engage, on the *same* binary — a better-matched control than a
second APK, at the cost of one confound (`DESIGN.md` §9.10 names it: the control also restores a
kernel-allocated compressed pixmap). The first, uncapped attempt is recorded there and
**discarded**: the direct arm presented 31 % fewer frames, so its CPU looked 1.96 pp cheaper for
the wrong reason.

**That control no longer exists** (`DESIGN.md` §9.12): the modifier set is derived from the session
layout now, so the env var is dead and dropping it changes nothing. The honest control for any
later A/B is the `FORCE_ROUTE_COMPOSITED` build, as originally written.

**Outcome against the decision rule below:** 1.83 pp of CPU and 15 points of GPU busy, frame
counts matched at 121 presents/s. That clears "≥ 0.6 pts and identical frame counts" → **E6
proceeds.** Two things the run changed:

- The prize is the **GPU**, not the CPU. The composite pass is 15 points of GPU busy at the
  panel's own rate; the CPU share is 1.83 pp, and §10 already records that CPU points this small
  have not moved a watt meter here.
- **Smoothness is a tie** (0.0 % vs 0.1 % doubled latches), so the route must be justified on
  GPU work and gamescope CPU, not on judder. The judder §9.8 chased was the direct path's own
  publishing bug.

Still open, and now the top item: at 1:1 the direct arm's parks all time out and 2.5 % of latches
are doubled (§13.5). That is the configuration a capped product ships.

**This step decides whether E6 happens.** It is a measurement, not a feature.

**The arms are two APKs, not two settings.** The daemon runs inside
`app.gamenative`, so no container env var and no per-session setting can reach it —
that is the same fact that makes `DESIGN.md` §8's daemon log lines ungated. So the
control is the compile-time constant from E3: the **same source**, two builds, one of
them arriving at `Route::Composited` and never pushing `RouteNote(1)`. The ICD binary
is byte-identical across both arms, and it cannot take the direct branch in the
control because the note never arrives. That is what makes the arms comparable: the
only difference is which route the daemon chose.

| arm | how it is produced | what it proves |
|---|---|---|
| **direct** | plain 1:1 session, route engages; shim switches | the thing being measured |
| **control** | the same commit built with `FORCE_ROUTE_COMPOSITED` | the baseline, everything else identical, including the ICD |
| **refused by nature** | a scaled or effect session on the *direct* build | that the inference refuses when it should — no build needed |

**Same payload, same APK version string, same device, same room and save.** A rebuild
between the arms makes the build the variable; if the two APKs differ in anything but
the constant, say the pair is unmatched and do not publish the delta.

**State the cap, because the answer differs by a factor of ~1.6.** E0 measured 1.09 pts
of 8 on an **uncapped** title screen, where `gamescope` costs 5.45 pp for 353 commits/s.
A capped session hands it 121/s and the per-commit share falls to roughly 3 pp, putting
the saving nearer **0.6 pts**. Run the arms at the cap the product actually ships
(120 on a 120 Hz panel) and report that one; an uncapped arm is a ceiling, not a
result. If both are run, they are two findings, not one.

Adjacent pair, plateau-gated, same room and save, 240 s each at the 120 cap, on
battery if the question is power and on the charger with a fixed order and 3
repetitions if it is CPU.

Measure, in this order:

1. **CPU busy, per process and per thread** — the headline. Expected −0.9 to
   −1.2 pts of 8 cores. Inside ±0.3 pts means the estimate was wrong.
2. **`gamescope`'s own threads while engaged** — open question 2 of `DESIGN.md` §13
   and the biggest risk to the estimate. If gamescope does not idle with no commits
   arriving (its vblank timer and `paint_all` may still run), the optimistic column
   is fiction.
3. **Presented rate and `discarded/s`** — must be identical to the control. Any rate
   difference invalidates the CPU comparison: a route that is cheaper because it
   shows fewer frames is not cheaper.
4. **`presented/s`, `commit_lat_us`, `slot_waits`, `starved`, dwell** — the census
   must read the same as the control, except that `commits=` and
   `wl_buffer.release` no longer exist.
5. **Visual**: a full-screen 1:1 scene; a scaled scene (must stay composited); a
   windowed dialog raised mid-session (must disengage once and appear, `DESIGN.md`
   §7.2); a cursor in mouse mode (must stay composited); suspend and resume.

Three more readings the arms must produce, because nothing else measures them:

- **The publish-to-vsync ratio on the direct arm.** `published` must track `vsyncs`
  ~1:1 (`DESIGN.md` §7.6). If it reads 2.9:1 the coalescing rule is missing or its
  latch never advances, and the arm is publishing the guest's rate rather than the
  panel's — which invalidates the CPU comparison outright, because that arm is doing
  2.9× the binder traffic of the control.
- **The superseded rate.** Expressible as a share of presents. It must equal the
  overproduction ratio (presents ÷ panel), not approach 100 %: all-superseded means the
  latch grid is wrong, none-superseded in an uncapped session means coalescing is off.
- **Frames presented twice during `Switching`.** The state deliberately presents
  gamescope's commit and then the daemon's direct publish for the same content, so a
  switch that never completes shows as a steady duplicate rate rather than as a fault.
  Expect a handful per session; a rate that grows across the window means the shim is
  not honouring `RouteNote`.

**Decision rule, written before the run:**

- ≥ 0.6 pts of 8 cores and identical frame counts → E6 proceeds.
- 0.3–0.6 pts → keep the route, skip E6; not worth the churn.
- < 0.3 pts, or any frame-count difference, or any visual fault → **stop, revert
  E4, keep E1**, and record why in this file.

---

## E6 — retire what the route makes dead

**Only after E5 passes.** Nothing here is required for the route to work; it is the
payoff in complexity, not in CPU.

**Status: DONE.** 6a, 6b and 6c are all shipped and verified on device (`DESIGN.md` §9.14).
One clause of 6c's gate — the composited arm — is still unrun; it is named under 6c below
rather than being folded into the "done".

Three changes, and **the order between them is not free** — the third can break
`vkWaitForPresentKHR` if it lands before the first.

**6a — `PresentMark` retires from the direct route** (`scanout.rs:662` stops sending it
there). It is subsumed by `PresentRequest` (`DESIGN.md` §7.1). Keep the message: both
routes ship in one binary and the composited route still needs it.

**6b — `FrameAcquired` becomes periodic** (`scanout.rs:641`). It is a cumulative
`{count, generated}`, so a rate carries the same information as a per-frame message;
the app's frame ring (`note_produced` → `notify_frame_published`,
`gndrm-android/src/lib.rs:317`) consumes deltas, not messages.

**DONE.** `maybe_send_frame_acquired` throttles to one report per 8 ms
(`FRAME_ACQUIRED_MIN_MS`), measured against the daemon's own 1 s liveness rule rather than
for a byte count. Both send sites call it and the census carries
`acq_rep=[sent:… skipped:…]`; on device at 1:1 that read `sent:3618 skipped:9` over 30 s
against ~3 600 acquires, i.e. the totals still arrive and the sends are gone. The one cost
is the tail: the last frame or two before the guest stops presenting are reported by nobody,
which a running count on a HUD cannot show.

**6c — `PresentDone` is rewired, then removed — in that order.** **DONE** (§9.14).
The blocker this step named was wrong: §13.5's "keep the park's ticket" fix is a no-op,
because `slot_just_freed` only reads `ticket` while the slot is still the parked one, and a
parked slot cannot be re-acquired or re-presented. `predates` is the fallback arm rejecting
older notes, which is its job.

**Step 1 DONE.** `slot_just_freed` returns `Freed::{No, ByNote(latch_ns), ByBound}` and the
acquire answers the present wait only on `ByNote`, carrying the note's `latch_ns`
(`ReleasedNote` keeps it now instead of only `at`). Additive by construction —
`record_for` is first-answer-wins — so `commit`/`fb` stay dominant and `release` only picks
up what nothing else would have answered.

**Step 2 DONE, on device (payload `20261210.4`).** Ori, HDR, 1280×720 into 1080p, route
direct: 31 s `acquires 1573 direct 1573 fallback 0`, `grace:0 timeout:0`,
`park_timeouts` 6. `commit` answers every wait and `release` stays 0 — on the gamescope route
`present_wait_answer` answers at the commit for every mode, so the rewire is **inert here and
means to be**: it removes the dependency, not the answer. No regression is the result.

**Step 3 DONE.** `PresentDone` is deleted end to end — the daemon's queue, eventfd,
`PresentChannel`, `note_present_done`, `ctx.present_id`; the shim's three decode arms,
`present::record`, and the `daemon` field of `waitans` — because a field whose producer is
gone reads as a fault. `CAP_PRESENT_ID` **stays**: it also covers `PresentMark`, and
`reset_present_marks` hangs off it. `GNPD` appears 0 times in the daemon inside the installed
APK.

**E6 is complete.** 6a, 6b and 6c are all done and verified on device.

**A earlier `6a` and a stale duplicate of this heading were removed from this section; the
sub-steps below are the original plan text and still stand.**

**6a — DONE, already in the tree before this plan step was reached.** `proxy.rs` sends
`PresentMark` only when the route is *not* direct; the message stays for the composited
route as this step requires.
1. **Rewire first.** Teach the shim's present-wait path to answer from the release
   ticket (`scanout.rs:915`, `take_released_ticket`) instead of from
   `note_present_done` (`asc.rs:644`). Both carry the ticket and `latch_ns`
   (`asc.rs:879`), so the wait's answer is the same fact from a message already sent.
2. **Verify before deleting.** In the census, `waitans=` must still report
   `commit`/`fb` for the great majority of waits. If it drifts toward
   `grace`/`release`, the rewire is wrong: `grace` at 120 Hz is a two-period fallback
   (`present.rs:418`), i.e. a 16.7 ms stall per wait, and it would look like a
   rendering problem rather than a protocol one.
3. **Then delete** the `PresentDone` send. Not before — on the direct route
   `publish_direct` is what produces the latch report (`DESIGN.md` §7.3), so removing
   the message while the wait still depends on it turns every present-wait into the
   grace path. **`CAP_PRESENT_ID` stays**: it also covers `PresentMark`, and
   `reset_present_marks` hangs off that branch — see E6's step-3 record below.

**Do not** remove any of the three messages from the *composited* route. Both routes
ship in one binary.

**Gate.** Written before the run, then corrected by it:

- `grace` and `timeout` stay at 0, the presented rate is unchanged, and `release` picks
  up only what was previously unanswered. **Not** "the same `commit`/`fb` split": `fb`
  was 0 in every session ever taken, and on the gamescope route the commit answers every
  wait for every present mode, so the honest expected result is `commit` dominant with
  `release:0`. Measured exactly that (payload `20261210.4`, 31 s: `acquires 1573`,
  `direct 1573`, `fallback 0`, `grace:0`, `timeout:0`).
- `notes=` falls with `waitans=n` and the presented rate does not, which is what proves
  the deleted messages were answering nothing rather than answering something.
- **The composited arm has never been run since the shim changed.** The clause that used
  to be here ("byte-identical in behaviour") is not something this round measured, and it
  is the one part of E6's gate still open. Its control is the *scaling filter*, not
  `GNDRM_SCANOUT_LINEAR_ONLY`: set `gamescopeScalingFilter` to `fsr` or `nearest` and
  relaunch, and check `waitans`, the presented rate and the picture.

**Risk.** The pairing key moves from `PresentMark`'s ticket to `PresentRequest`'s.
Same value, same source (`TICKET_SEQ`, `proxy.rs:2651`) — verify it in the log
(`notelag=` buckets unchanged), and treat a shift in `notelag` or `waitans` as a
regression rather than noise.

---

## E7 — compression other than UBWC

**Why.** Two reasons, one of them measured and one of them structural.

*Bandwidth.* The route has been optimised for CPU wakeups and present pacing and has
never touched the bytes. A compressed scan-out buffer is read by the display on every
frame and written by the guest on every frame; UBWC exists for exactly that traffic
("significant power savings", §9.12's vendor survey). The direct route is the first
configuration in this stack where the guest's own buffer reaches the panel, so it is the
first one where compressing it is even a question.

*Portability.* The stack names exactly **two** modifiers
(`gndrm-uapi/src/mode.rs`): `DRM_FORMAT_MOD_LINEAR` and
`DRM_FORMAT_MOD_QCOM_COMPRESSED`. Every other SoC family — Arm's AFBC, Samsung's SBWC,
MediaTek's — has no name here at all, so on such a device the plane can only ever
answer "linear", which is a claim about the allocator that the allocator has not made.

**What exists today (read from the tree, not from the design).**

| fact | where |
|---|---|
| the vocabulary is `LINEAR` + `QCOM_COMPRESSED` and nothing else | `mode.rs:343`–`:353` |
| `modifiers_for` answers `[LINEAR, UBWC]` for `R8G8B8A8` **unconditionally** | `lib.rs:3079`–`:3096` |
| a measurement may narrow to `LINEAR`; it never widens | same |
| `ADDFB2` records the modifier and never gates on it | `lib.rs:2557`–`:2565` |
| gamescope's flippable images are created with `MOD_LINEAR` **hard-coded**, discarding the client's request | `export.rs:1027` |
| the export emulation declines any create whose modifier list lacks `LINEAR` | `export.rs:592` |
| the pool is forced linear: `allocate_ahb` retries without `COMPOSER_OVERLAY` when the length is not tight | `asc.rs` `allocate_ahb` |
| an `AHardwareBuffer` already crosses daemon → shim as a **handle**, so the shim holds one for every pool buffer | `asc.rs:4512`, `scanout.rs:39`–`:48` |

The last row is the one that matters, and it is easy to miss: the shim is not limited to a
bare dma-buf. It holds an `AHardwareBuffer*` for every pool buffer and already has an import
path that takes it — `create_ahb_backed` asks the driver
`vkGetAndroidHardwareBufferPropertiesANDROID` about the buffer and lets the driver create the
image against it. That is the path `GNDRM_EXPORT_AHB=1` selects for the whole process, and it
is dead code today only because the dma-buf route has never failed on this device.

**Why "add AFBC" is not "add a constant".** A DRM modifier is not a family name; it is the
vendor's exact mode word. Arm's is `fourcc_mod_code(ARM, (type << 52) | mode)`, and `mode`
for AFBC is a **13-bit field**: block size `16x16`/`32x8`/`64x4`/`32x8_64x4`, plus `YTR`,
`SPLIT`, `SPARSE`, `CBR`, `TILED`, `SC`, `DB`, `BCH`, `USM`. There is no "AFBC modifier" to
copy — there are up to 8 192 of them, and which one a device uses is gralloc's decision.
Samsung's are single numbers (`64_32_TILE` = `fourcc_mod_code(SAMSUNG, 1)`,
`16_16_TILE` = `…(SAMSUNG, 2)`), MediaTek's `16L_32S_TILE` likewise, so the two are
nameable; AFBC is not, without a per-SoC table we would have to write by hand.

And the mode cannot be read back. `AHardwareBuffer_Desc` has no modifier field,
`AHardwareBuffer_describe` returns a stride and nothing else, and
`vkGetAndroidHardwareBufferPropertiesANDROID` — which `create_ahb_backed` already calls —
reports a format, an external format and an allocation size, never a modifier. So a
per-vendor table is not merely laborious; **nothing in the platform can confirm it is
right**, and a wrong entry produces wrong pixels rather than a refusal (§9.12).

**The two designs.**

* **(A) A per-vendor modifier table.** Extend `mode.rs` with Samsung/MediaTek/AFBC-mode
  constants, pick the family from `ro.board.platform`, stop forcing the pool linear, and
  create gamescope's images with an explicit compressed modifier. The last step needs the
  buffer's plane layout — offsets and pitches for the compressed plane — and **the NDK
  exposes no way to obtain it**. Blocked for compressed, on every vendor.
* **(B) Delegate the layout to the ICD.** The pool buffer is handed to the shim as an
  `AHardwareBuffer`, and the ICD maps it with `VK_ANDROID_external_memory_android_hardware_buffer`
  — the same private contract every Android app already relies on to write into a gralloc
  buffer. Whatever gralloc produced (UBWC, AFBC, SBWC, MediaTek) is what the driver writes,
  and what the panel reads. Nothing is named, so nothing can be named wrongly, and it is
  vendor-neutral by construction rather than by table.

**E7 takes (B).** (A) is not a smaller version of (B); it is the design that has to know a
number the platform will not tell it. Under (B), "supporting AFBC" is not code written for
AFBC — it is the *absence* of a forced layout, which is the only form of support that works
for a family whose mode word we cannot read.

**(B) is not free: the route decision is wrong for it.** `try_create_image` enters the AHB
path only after a dma-buf **failure** (`DMABUF_IMPORT`). A compressed pool buffer does not
make the explicit-`LINEAR` create fail — the driver accepts it and lays the image out
linearly inside a UBWC allocation. That is precisely the §9.12 failure mode, and it is why
`allocate_ahb` forces linear in the first place. So the decision has to key on the
**measured verdict**, not on a refusal.

**Steps, and the one reordering the work forced.**

1. **RAN. The mechanism works and the route does not survive it.** Payload `20261210.6`,
   Ori, 1280×720 into 1080p, `GNDRM_SCANOUT_LAYOUT=rgba`, HDR off. Measured:
   `fmt=1 1920x1080 len=8355840 verdict=Compressed`, `vendor=qualcomm measured=compressed
   advertised=[linear ubwc]`, `pool format 1 … kept compressed`, 2 937 slot imports through
   the `AHardwareBuffer` route, picture correct at 60 fps — and **`direct: not engaging —
   no guest-presented buffer on the plane (guest_inos=0[])` on every commit**, with the
   shim's census at `notes=0`. The one-variable control (same build, layout back to `bgra`,
   pool measured linear) carries the route again: `direct: engaged`, `direct=5511/5516`,
   `fallback=0`, `notes=5318`.

   **Corrected by the control.** The first reading blamed compression; it was wrong. A
   true one-variable A/B — same container, same `rgba` layout, only `hdrEnabled` flipped —
   routes with the 10-bit pool format and does not with the 8-bit one:

   | layout | HDR | pool AHB | plane formats | route |
   |---|---|---|---|---|
   | `bgra` | off | 5 | 5 | engaged, 3833/3838 |
   | `bgra` | on | 43 | 7 | engaged (§9.13) |
   | `rgba` | on | 43 | 5 | **engaged, 5036/5041, fallback 0** |
   | `rgba` | off | **1** | **3** | not engaging, every commit |

   So the blocker is **`AHardwareBuffer` format 1 under SDR**, not compression. `rgba` + HDR
   is linear, uncompressed, and carries every frame. The arm stays **opt-in and off**
   (`GNDRM_SCANOUT_COMPRESSED=1`), because the only pool format this device compresses is
   format 1 and format 1 is the one that does not route — compression is unreachable in any
   session that carries every frame, today.
2. **DONE. The route is a function of the verdict, not of a refusal.**
   `ScanoutAllocResp.pool` carries `SCANOUT_POOL_{UNKNOWN,LINEAR,COMPRESSED}` in the reply's
   spare byte — offset 20 of the 24-byte frame, so no message changed length, and zero means
   *unknown* rather than linear so an out-of-step pair keeps the old behaviour.
   `try_create_image` takes the AHB route when the buffer came back compressed, and declining
   the export (rather than importing it as linear rows) when no handle came with it.
3. **DONE, both halves.** `modifiers_for` gained the vendor gate:
   `modifier_family_from_props(ro.hardware, ro.board.platform)` → `Qualcomm` only for `qcom`
   / `msm…` / `sm…`, `Other` otherwise *including when both are empty*, so a new family needs
   no entry to be safe. And `allocate_ahb` keeps a compressed allocation only when
   `advertises_compressed(format)` — the plane's promise and the pool's contents are now the
   same decision, read from two sides.
4. **DONE.** The one-shot line gained `vendor=`, and the first kept-compressed allocation
   prints `asc: pool format N WxH kept compressed (len=…)` ungated — a session where the
   answer is not what the plane promised has to say so without a log variable.
5. **Revised: no constants are added.** The plan said Samsung and MediaTek tiles would get
   constants because they are single numbers. Under (B) nothing may *produce* them — the ICD
   imports the buffer and the driver knows its own layout — so a constant would be vocabulary
   without a producer, plus a test pinning our own arithmetic. The families are documented in
   `DESIGN.md` §9.15 instead, and AFBC is documented as the reason the design is (B).

**Gate — half met, and the half that failed is why the step stops here.** The probe reports
`Compressed`, the picture is correct, and the presented rate is unchanged. **The route does
not engage**, so the gate fails on its second clause and E7 is not shippable as a default.
On any other vendor the second clause holds trivially: the tree advertises `LINEAR` alone and
the session is unchanged.

**E7 status: mechanism complete and measured, default unchanged, blocked off-E7.** The
mechanism works end to end and the arm is opt-in. It cannot be *reached* in a routing session
because the blocker is a property of pool format 1 under SDR, which is older than E7 and is
named in `DESIGN.md` §9.15: gamescope composites with an 8-bit RGBA pool buffer while the same
buffer as 10-bit scans out. The instrument that would say why is dead in this fork —
`--debug-layers` sets a flag nothing reads, and `liftoff_log_scope`'s ceiling is `LOG_INFO`, so
`LIFTOFF_DEBUG` never prints. Raising that scope is a gamescope patch and wants its own round
under the two-PR rule.

**Narrowed by a second device.** On a MediaTek MT6899 / Mali-G720 (API 36, GLES), the same
`rgba` + format-1 configuration **engages the route and takes a direct present**
(`direct: shim switched (first direct present ino=1714683)`), and the vendor gate answers
`vendor=other advertised=[linear]` as designed. So the paragraph above is Adreno's behaviour,
not RGBA's, and E7's portability half is now verified on two vendors rather than argued from one.

That run also found two defects that belong to no vendor. **Both are now named, one is
fixed:** the switch handshake lost a 500 ms race against a shim whose note reader ran
~505 ms behind (the verdict arrived 4 ms after the abandon, and `spent` then blocked
re-engagement for the session) — **fixed in `5917349` + `3dcb5c5`**, because the deadline
spent wall time while the only thing that can read a note is the frame path, so the budget
now charges *drawn frames*; verified A/B on the Nova (`direct` 0/4697 → 16615/16619 on the
same container) and shipped as payload `20261211.3`, with five regression arms passing
(`4447c88`, `DESIGN.md` §9.15.3). What remains is the other one: one composite commit
disengages the route for good on a title that alternates between scanning out the guest's
buffer and compositing its own. Both are in `DESIGN.md` §9.15.

**The same finding, stated as its own problem:** `layout.rs` forces `Rgba8888` on API 36+ with
a GLES render engine (`layout.rs:98`), and `Rgba8888` with HDR off puts the pool on format 1. On
Adreno that costs the direct route outright. That is worth a step of its own and is not E7's to
fix — it is item 3 of `HANDOVER.md`, and it is a **live default on every Android 16+ Adreno**, not
a hypothetical.

**Parked (this round), deliberately and with the mechanism left in place.** The arm stays in the
tree, opt-in and off; parking it changes nothing a default session executes. It is parked because
all three of its blockers are outside E7: on Adreno compression and the route are mutually
exclusive *by pool format* (format 1 compresses, format 1 does not route); on Mali the routing
format compresses but `advertises_compressed` names Qualcomm UBWC only, so the plane cannot
describe an Arm word and a constant with no producer would advertise a layout nothing allocates;
and the instrument that would say why (libliftoff's debug scope) is dead in this fork. Reopen
when one of those changes: the Adreno pool-format rule, a source for an AFBC/SBWC mode word at
plane-build time, or `0052-A56`. The cost of parking is that the arm rots — six tests and three
steps of code that no default session runs.

**Risk, named before the run.**

* `slot_signature` (`proxy.rs:931`) returned `(0, 0, [0; 4])` for any slot whose modifier is
  not LINEAR, which on a compressed buffer reads as "the guest wrote nothing". **Fixed before
  the route changed**: it returns `Option` now and the trace prints `sig=n/a`, and it gates on
  `scanout::pool_is_compressed()` as well as the modifier.
* SurfaceFlinger must accept a compressed AHB it did not allocate. It does so for every app
  on the device, so the risk is low — but "low" is not "measured", and this is a
  whole-session arm, not a per-frame fallback.
* No gamescope patch is added by E7. If one turns out to be needed, the two-PR rule applies
  and this step is bigger than it reads.

---

## E8 — docs, audits, handover

- `docs/v1/README.md` note stays as it is; this directory is `docs/v2/` and the
  historical bare `docs/NN` citations still resolve through it.
- Audits, in the same commit as any artifact change: `check-elf-deps.sh`,
  `check-exports.sh`, `check-payload-closure.sh`, `check-no-libandroid.sh`. **No new
  artifacts** are introduced by this design, so no audit list changes — but all four
  must pass, and `check-no-libandroid.sh` is the one E3 can break.
- Two-PR rule: `gamenative-drm` (builder, the new ICD) first; `gamescope` (packager)
  second, naming the ICD it packages. **No gamescope patch** is added — the highest
  patch stays `0051-A55`.
- `GamescopePayload.VERSION` bump in the app once the packager names the new payload.
- `cargo clippy --all-targets -- -D warnings` and `cargo test` green in every crate
  touched.

### E8 progress

The portability work recorded here is the advertisement half of E7: it is what makes the
plane's answer a measurement instead of a table. It shipped before E7 was written, so it
keeps its record here rather than moving.

* **Portability of the scan-out advertisement — DONE**, and it is what
  `DESIGN.md` §9.13 records. Two of the five steps were bug fixes rather than
  portability work, which is why they are here and not in a new experiment:
  - **Keying on the AHB format** fixed a live over-advertisement (an HDR `rgba`
    session promised `QCOM_COMPRESSED` for a buffer measured tight linear).
  - **`AHardwareBuffer_isSupported` is `__INTRODUCED_IN(29)`**, absent from the API
    26/28 NDK stubs. Referencing it directly **linked** — a shared library's
    undefined symbols are not checked — and would have failed `dlopen` on an API
    28/29 device. It is dlsym'd and optional now.
  - The blobs are rebuilt when a client reads them, so the HDR intent reaches the
    advertisement without depending on when the launcher's `setenv` lands.
  - A start-up probe measures the pool per format (`PoolVerdict`), and a
    measurement may narrow the table to LINEAR but never widen it.
  - `allocate_ahb` forces a linear allocation by retrying without
    `COMPOSER_OVERLAY`, because the emulated `PRIME_FD_TO_HANDLE` describes the
    buffer as linear and a compressed one would be written in one layout and read
    in another.

  **Gates:** `gndrm-daemon` 141 lib + 42 golden + 24 uapi + 8 + 2 + 16, clippy
  `--workspace --all-targets -D warnings` clean, `build-android.sh` PASS with
  `libgamenative_drm.so` back to **91** undefined symbols (the hard `isSupported`
  import removed).

  **Verified on device** against Hades II as payload `20261210.1`, with
  `GNDRM_SCANOUT_LINEAR_ONLY` removed from the container: the probe measured both
  candidate formats at 1920x1080 before the first `IN_FORMATS` read, agreed with
  the table (`measured=linear advertised=[linear]`), the forced-linear retry did
  not fire, and the direct route engaged anyway (`dr=direct`, 95 862 of 95 867
  presents, `fallback=0`). A screenshot showed a correct picture. `DESIGN.md`
  §9.13.1 has the log.

### E8, closed at `1ac083a`

`HANDOVER.md` is the artifact: what is live per device, what shipped in which payload,
what is in the tree but in no payload, the four audits with their numbers, and the open
items in the order worth taking them. It exists because the state that costs a successor
the most is not in either long document — it is *which device is running which `.so`*.

* **Audits, all four green** against the shipped payload `20261211.3`: `check-exports.sh`
  (20 / 3 / 7 / 14 exports, all matching), `check-elf-deps.sh` (every artifact's undefined
  set provided), `check-no-libandroid.sh` (87 ELFs, none NEEDs `libandroid.so`, one
  documented exemption), `check-payload-closure.sh` (no UNRESOLVED or MISSING). No new
  artifact was introduced, so no audit list changed.
* **Gates green**: `cargo test --workspace` (144 + 2 + 13 · 158 + 42 + 8 + 1 · 5 + 4 + 9 +
  16 + 2), `cargo clippy --workspace --all-targets -D warnings` clean,
  `tools/build-android.sh` PASS. The one gate that cannot pass is cross-target clippy for
  `gndrm-android` (14 pre-existing `needless_borrow` lints that appear only when the crate
  is compiled for `aarch64-linux-android`); recorded, not fixed.
* **Two-PR rule held**: no gamescope patch was added, the highest is still `0051-A55`, and
  the next number is `0052-A56`.
* **The one artifact-level gap, stated rather than smoothed over**: the Android 17 shim fix
  (`1ac083a`, `DESIGN.md` §9.18) is committed but in **no payload** — it reached the Poco
  and the Nova by
  pushing `libadrenotools_gamescope.so` into an already-extracted payload, so a re-extract
  reverts it. Cutting `20261211.4` is the first open item in `HANDOVER.md`, and the app
  side of it is an APK rebuild that was out of scope for this round.
* **E7 parked**, with the reason and the reopen condition written into its own section
  above and into `HANDOVER.md` §5 rather than left as an unexplained inactive arm.

---

## What would make us stop

Written now, so it cannot be rationalised later:

1. **E0 shows publish + release ≥ 2.5 pp.** The ceiling is then ~0.6 pts and the
   route is not worth a new present path and an inference rule.
2. **E5 shows gamescope does not idle with no commits arriving.** Then the route
   saves ~4 pp and not ~9, and the honest number is ~0.5 pts of 8 cores — below the
   decision threshold.
3. **E5 shows any frame-count or visual difference.** A cheaper route that shows
   fewer or wrong frames is not a route.
4. **The inference proves leaky** — a session where gamescope wants the compositor
   but keeps producing pool-inode commits, so the route engages over something it
   should not show. Then `--backend headless` becomes the alternative (`DESIGN.md`
   §11), and that is a new design, not a patch to this one.

## What this plan does not do

- No build is run for E0, and no build is run in this planning turn.
- No commit, no branch, no push until a step is actually executed.
- No change to `GameNative/` at all. If a step seems to need one, the inference in
  `DESIGN.md` §4 is wrong and the design is wrong — not the plan.
- E1 is independent of everything else and can ship on its own, at any time,
  whatever happens to E2–E6.
