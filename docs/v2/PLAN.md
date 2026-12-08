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
| E7 | docs, audits, handover | yes | — | yes |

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

**Revert.** None needed.

---

## E1 — cache the `TEST_ONLY` verdict

**Why.** Every *composited* frame carries two atomic requests: libliftoff
test-commits on **every** `liftoff_output_apply`, including the warm path
(`alloc.c:851`), and gamescope then commits for real (`DRMBackend.cpp:4642`). The
first is pure verification — the daemon parses, validates and returns
`DispatchResult::ok` without touching state (`commit.rs:121`–`127`).

This step is **not part of the route**. It is the one piece of work here that
improves the path the route leaves behind — effect sessions, HDR sessions, windowed
sessions — and it lands first because it is free.

**Files.** `modules/gndrm-daemon/src/commit.rs` only.

**Change.** After `validate_commit` succeeds on a non-test commit, store a digest of
the accepted request (property ids + values, **minus `FB_ID`**). A `TEST_ONLY` whose
digest matches returns `ok` immediately, skipping the parse and checks 1–3
(`commit.rs:385`–`426`). Invalidate on: mode change, connector change, client-cap
change, cursor-plane change, `ALLOW_MODESET`, `fbs` table growth, and any failed
commit.

**`FB_ID` is excluded from the digest but not from the checks.** On every hit the two
framebuffer-dependent checks still run — the cursor size limit (`commit.rs:452`–`477`)
and `foreign::publishable` (`:489`–`503`). Skipping the second is what its own comment
calls "a black window": a compressed client image would pass the test, libliftoff
would keep it on the plane, and nothing would publish it. Both are table lookups into
`stores.fbs`, so a hit costs two lookups instead of a parse, four range validations
and a simulate-onto-copies pass. Full reasoning: `DESIGN.md` §2.1.

Explicitly **not** a cache of "the answer is ok" — a digest of the exact request
that was validated. A request that differs in any property falls through.

**Gate.**
- `cargo test -p gndrm-daemon` — a byte-identical `TEST_ONLY` after an accepted
  commit returns `ok` without touching the stores; a one-property change does not.
- `cargo clippy --all-targets -- -D warnings`, zero warnings.
- On device: `ATOMIC heartbeat` unchanged in count (the shim still sees two),
  `hits=N misses=M` on a new ungated line, and the paint thread's wall time per
  frame down.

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
RouteNote      "GNR1"  daemon -> shim   route:u32, seq:u32              (12 B)
PresentRequest "GNPR"  shim -> daemon   flags:u32, ino:u64, ticket:u64,
                                        id:u64                          (32 B)
                                        + optional SCM_RIGHTS fd (fence)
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
state), `modules/gndrm-android/src/asc.rs` (serve-loop dispatch, `AscPresenter`
impl, and the engagement test in `publish`).

**Change.**

1. `Presenter::publish_direct(&mut self, ino, ticket, id, fence)` with a default
   that closes the fence (mirroring `publish_cursor`'s default, `lib.rs:481`–`489`).
   **`gndrm-daemon` stays Android-free**: the trait lives there, the
   `HardwareBuffer` implementation lives in `gndrm-android`.
2. `AscPresenter::publish_direct` = resolve ino (`pool.resolve`), build the rect from
   mode and window (`scanout::layer_rect`), one `ASurfaceTransaction_setBuffer` +
   `apply`, then `watch_release(ino, ticket, fence, 0)`. Reuse the existing `publish`
   body's rect and logging, not a copy. Sets `last_direct = Some(ino)`.
3. Serve-loop dispatch next to `PresentMark::decode` (`asc.rs:3265`), before the
   allocator fallthrough.
4. **The engagement rule**, in `AscPresenter::publish` where `pool.resolve(ino)`
   already happens (`asc.rs:1831`): engage `Direct` on the first commit that
   resolves to a pool inode **and** carries no cursor plane **and** has no generated
   frame in flight; disengage when, on `Direct`, a commit resolves to something other
   than `last_direct`. Both transitions logged once, ungated. Full rules:
   `DESIGN.md` §7.2.
5. While `Direct`, `ioctl_atomic` for a non-test commit **always returns the flip
   event and never an error** (`DRMBackend.cpp:4718` hangs on a refusal), and
   presents nothing when the commit resolves to `last_direct`; otherwise it presents
   once and disengages. `TEST_ONLY` still validates normally.
6. `RouteNote` pushed on subscribe and on every change, with `seq`.
7. Disengage on `nativeRetargetSurface` and `nativeStop`: the layer the buffers were
   fitted to is gone, and the pool is torn down.

**Gate.**
- `cargo test` in `gndrm-daemon` (host, no Android), one test per rule: a fake
  `Presenter` records `publish_direct`; a `PresentRequest` repeating a served ticket
  publishes nothing and closes its fence; a commit resolving to a pool inode engages;
  a commit that does not, never engages; a cursor-plane commit does not engage; on
  `Direct`, a commit naming `last_direct` presents nothing **but still returns a
  flip**; a commit naming anything else presents once and leaves the device on
  `Composited`. The "always returns a flip" case is the one that hangs a session if
  it is wrong — assert it for every branch.
- `check-no-libandroid.sh` passes — this is the step most likely to break it.
- On device, before E4 lands: the ICD still takes the wl path, the route may engage
  (the daemon sees gamescope scanning out a pool buffer) but `PresentRequest` never
  arrives, and the session is otherwise unchanged. This is the state that proves the
  inference without changing what anyone sees.

**Risk.** Three: a refusal hangs the compositor; a commit dropped as "redundant"
freezes the panel on an old buffer; and the route engaging in a session that does
need the compositor. Mitigated by the fact that engagement requires a positive fact
(gamescope scanned out a pool buffer) rather than an absence, and by disengaging on
the first contrary commit. **Ship it engage-capable but with `PresentRequest` unserved**
— i.e. inference on, publish off — so a regression in the inference is visible as a
wrong log line rather than a wrong frame.

**Revert.** `GNDRM_DIRECT=0` (diagnostic, see E5) forces `Composited` for the whole
session; a build that never engages is the old code plus an idle message handler.

---

## E4 — ICD: `present_direct` and per-frame fallback

**Files.** `icd_shim/src/proxy.rs` (`present_dispatch` at `:4030`),
`icd_shim/src/scanout.rs` (a `send_present_request` with the fd, and a route flag fed
by `RouteNote`).

**Change.** At the top of `present_dispatch`, if the route is direct and the slot's
inode is pooled: `present_direct(sc, slot, idx)` → send `GNPR` with the slot's fence
and return. It enters the same in-flight/queue discipline `present_fifo` uses
(`proxy.rs:3850`), so the park still happens in the present worker (`proxy.rs:8984`)
and the acquire side is unchanged. On any failure — send error, route not direct, ino
not pooled — fall through to the existing dispatch for that frame.

**The wl path stays.** Both routes live in the binary; the direct one is a branch.

**Gate.**
- `cargo test -p adrenotools_gamescope` — the existing swapchain tests must pass
  unchanged; add one that a direct present with an unpooled ino falls back to the wl
  path rather than dropping the frame.
- On device with the route forced to `Composited` by `GNDRM_DIRECT=0`: identical to
  today's session.
- On device with the route engaged: `proxy commit:` lines stop, the new
  `proxy direct:` line counts per second, and `wl_buffer.release` disappears from the
  census while `presented/s` still reads 120.

**Risk.** A slot parked but never unparked — the failure that freezes a session. It is
the known hazard (`park_timeouts`), and on this route the release note is the *only*
signal, so the 500 ms watchdog (`asc.rs:820`–`824`) must be proven to fire. Gate:
force a missing note and watch the session recover.

---

## E5 — the A/B gate

**This step decides whether E6 happens.** It is a measurement, not a feature: the
arms differ only by `GNDRM_DIRECT`, which exists as a **diagnostic** env var — the
same class as `GNDRM_LOG_*`, documented as diagnostic-only, never surfaced in the app
and never a container option.

Two control arms, because one is not enough:

| arm | how it is produced | what it proves |
|---|---|---|
| **direct** | a plain 1:1 session, route engages | the thing being measured |
| **composited, same session** | `GNDRM_DIRECT=0` | the baseline, with everything else identical |
| **composited by nature** | a scaled or effect session | that the inference refuses when it should |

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

**Decision rule, written before the run:**

- ≥ 0.6 pts of 8 cores and identical frame counts → E6 proceeds.
- 0.3–0.6 pts → keep the route, skip E6; not worth the churn.
- < 0.3 pts, or any frame-count difference, or any visual fault → **stop, revert
  E4, keep E1**, and record why in this file.

---

## E6 — retire what the route makes dead

**Only after E5 passes.** Nothing here is required for the route to work; it is the
payoff in complexity, not in CPU.

On the direct route, `PresentMark` and `FrameAcquired` are subsumed by
`PresentRequest` (`DESIGN.md` §7.1):

- `scanout.rs` no longer sends `PresentMark` on the direct route (`:662`);
- `FrameAcquired` (`:641`) becomes a periodic counter instead of a per-frame message
  — it is a cumulative `{count, generated}`, so a rate is enough;
- the daemon's `note_present_mark` / `note_produced` stay for the composited route.

**Do not** remove the messages. Both routes ship in one binary and the composited
route needs them.

**Gate.** The census on the direct route reads the same presented rate with `notes=`
reduced; the composited route is byte-identical in behaviour.

**Risk.** The pairing key changes: today a release is paired by `ticket` from
`PresentMark`, tomorrow by `ticket` from `PresentRequest`. Same value, same source —
verify it in the log (`notelag=` buckets unchanged).

---

## E7 — docs, audits, handover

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
