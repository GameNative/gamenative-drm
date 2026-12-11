# v2 — the direct present route

Design record for the route a plain session takes: the guest's own pool buffer
reaches the panel without passing through gamescope or the DRM emulation layer.

Written against `gamenative-drm` `4207646` and `gamescope` `2af3b341`
(patch train through `0051-A55`). Every claim about either tree carries a file and
line reference; every number is marked **measured** (a capture in
`docs/v1/performance/`, named) or **modelled** (derived here from a measured
input, with the derivation shown).

The plan that executes this design is `PLAN.md`.

---

## 0. This is a route, and the route is inferred

A session's output travels one of two ways:

| route | who puts pixels on the panel | when |
|---|---|---|
| **composited** | gamescope composites into a pool buffer, the daemon publishes it | gamescope has work the guest's buffer cannot supply |
| **direct** | the daemon publishes the guest's buffer as the guest wrote it | gamescope has no work to do |

**There is no setting, no toggle and no public API for this.** The route is
decided by evidence the stack already produces: whether gamescope, when it paints
the game window, paints it by *scanning out the guest's own buffer* or by
*compositing into a buffer of its own*. Those two cases differ in a fact the daemon
resolves on every publish anyway — the framebuffer's provenance (`asc.rs:1831`).

So this design has no `nativeSetDirectPresent`, no app-side predicate, no new
container option and no new JNI. §4 says why that is possible; §7 says why it is
also the safer of the two designs.

**What stays:** gamescope. It keeps the connector, the mode, Xwayland, input,
focus, and every session that needs a composite. The direct route is not a
replacement for the compositor — it is what happens when the compositor has
nothing to do.

---

## 1. The measurement this design starts from

At 120 fps cap on a 120 Hz panel, 1280×720, one title, **measured** on one device
(`v1/performance/01` capped arm; per-thread split from the capture recorded in the
`gamescope-drm` skill's `references/cpu-attribution.md`):

| group | pp of one core | per shown frame |
|---|---|---|
| `gamescope`, all threads | 4.2 (6.6 in the per-thread capture) | — |
| daemon threads (`gndrm`, `gndrm-vsync`, `gn-release`) | 3.7 | — |
| shim in the guest (`gn-present`, `gn-wl-dispatch`) | 1.3 | — |
| **everything this layer owns** | **11.6 → 0.116 core** | **0.97 ms** |

against a session total of **22.9 pts of 8 cores** and a frame period of 8.33 ms.
The display stack is **12 % of the frame period** (0.97 ÷ 8.33) and **6 % of the
session's CPU** (1.45 pts of 8 cores ÷ 22.9).

Two rules about these numbers, from `v1/performance/01`:

- The per-process rows of that capture sum to 133 core-% against a measured 183.
  The missing ~50 core-% is `top`'s truncated tail — where Xwayland lives. Do not
  read the per-process table as a partition of the total.
- The daemon's cost is **threads inside the app process**, not a process. Name the
  thread; `app.gamenative` at 14.7 pp includes the HUD, SurfaceFlinger completion
  callbacks, `PresentPacer-CP` and Compose, none of which are ours.

---

## 2. What one frame costs today, and what the direct route deletes

The full 12-stage walk is `v1/performance/01` §"the frame path". The stages that
matter here:

| # | stage | anchor | direct route |
|---|---|---|---|
| 1 | guest renders, signals a semaphore | guest | **stays** |
| 2 | ICD acquires a slot (cap gate + free slot) | `proxy.rs:3600`–`3730` | **stays** |
| 3 | ICD submits; present fence on a second empty submit | `proxy.rs:4329`–`4335` | **stays** (contract) |
| 4 | ICD declares present mode, attach, damage, feedback, commit, flush | `proxy.rs:2716`–`2752` | **replaced by one message** |
| 5 | gamescope receives `wl_surface.commit`, enqueues a `ResListEntry_t` | `wlserver.cpp:165` | **gone** |
| 6 | gamescope paints: builds a `FrameInfo_t`, decides composite vs scan-out | `steamcompmgr.cpp:3138`, `DRMBackend.cpp:4047` | **gone** |
| 7 | libliftoff solves and **test-commits** | `alloc.c:851`, `:532` | **gone** |
| 8 | real atomic commit → **synchronous SEQPACKET round trip** | `DRMBackend.cpp:4642`, `gndrm_shim.c:2355` | **gone** |
| 9 | daemon serve loop: parse, validate, apply, dup fd, queue, reply | `server.rs:378`, `commit.rs:46` | **gone** |
| 10 | commit worker publishes the buffer, emits the flip event | `lib.rs:2261`, `:2290` | **stays** (the floor) |
| 11 | SurfaceFlinger composites and signals the release fence | `asc.rs:833` | **stays** |
| 12 | `uPendingFlipCount.wait` unblocks gamescope | `DRMBackend.cpp:4718` | **gone** |

Stages 6–8 are all of gamescope's 4.2 pp. Stage 9 is about half the daemon's
3.7 pp. Stage 4 is most of the shim's 1.3 pp. Stages 10–11 are 1.5–2 pp and are
irreducible.

Note what stages 7–9 being gone also implies: a session on the direct route issues
**no atomic commit at all**, so the double validation and the second half of the
daemon's RPC traffic do not exist for it. That is why §9's arithmetic needs no cache
to hold up — on this route the verdict is never asked for.

### 2.1 The double request, and the cache for the sessions this route leaves behind

A *composited* frame issues **two** atomic requests, and that is the one per-frame
cost this route deletes without replacing — so it is worth describing here even
though the fix belongs to the other route.

**The fact.** libliftoff test-commits on every `liftoff_output_apply`: the warm path
through `reuse_previous_alloc` (`alloc.c:851`) and the full solve once per candidate
step (`:532`). gamescope then commits for real itself (`DRMBackend.cpp:4642`). The
first request is pure verification — the daemon parses, validates, closes the fence
and returns `ok` without touching a store (`commit.rs:352`–`358`).

**What the test actually does.** `validate_commit` (`commit.rs:617`) is six checks:

1. an immutable property is set → `EPERM` (`:618`–`631`);
2. a modeset property without `ALLOW_MODESET` → `EINVAL` (`:633`–`642`);
3. every value in range for its property (`:644`–`657`);
4. a plane carrying an FB with no CRTC (`:661`–`672`);
5. the cursor plane's rectangle and framebuffer size, under the GNCL limit
   (`:704`–`737`);
6. the framebuffer's modifier is publishable by the row copy (`:739`–`772`).

Checks 1–3 read only the property list. **Checks 4–6 read the framebuffer.**

**The cache.** After a *real* commit passes, store a digest of the property set it set
and return `ok` on a `TEST_ONLY` whose digest matches, skipping the parse and the
validation. It is a digest of the exact request that was validated — not a stored
"the answer is ok" — so a request differing in any property falls through.

**The trap, stated because it is easy to get wrong.** `FB_ID` is what makes the hit
rate high — steady-state scan-out differs frame to frame almost only in it — and
excluding it is also what makes the cache dangerous: it would skip checks 5 and 6 on
exactly the frames where the framebuffer changed. Check 6 exists because deferring
that refusal to the presenter "turns it into a black window" (`commit.rs`
`:742`–`:746`, in its own words): a compressed client image would be admitted by the
test, kept on the plane by libliftoff, and then published by nothing.

So the split is: **digest everything except `FB_ID`, and on a hit still run checks 5
and 6** — two table lookups into `stores.fbs`. That keeps the expensive part (parse,
range validation, the simulate-onto-copies pass) off the second request and keeps the
framebuffer-dependent checks on every request. `PLAN.md` E1 specifies it this way.

**As built** (`gndrm-daemon/src/commit.rs`). `TestCache` holds one digest — the shape of
the last *accepted* commit — and `digest_atomic` computes the same value from a wire
payload before parsing. The digest covers every `(object, property, value)` triple except
the two whose value is not a value: `FB_ID` and `IN_FENCE_FD`. Of the flags only
`ALLOW_MODESET` is digested, because `TEST_ONLY` and `PAGE_FLIP_EVENT` differ *between the
two requests the cache exists to join* — digesting them would make the pair never match.
`digest_sets` reaches the same digest from an already-parsed commit, so recording costs
nothing. The verdict is dropped on a new framebuffer, a client capability, a connector
routing or mode change, and any refused commit: the things that can change a verdict
without appearing in the request. `GNDRM_TEST_CACHE=0` turns it off for a session.

**Measured on device** — Hades II menu, composited route, 346 commits/s, 120 s:

```
atomic: test cache hits=11992 misses=8 (99.9% of 12000)
```

The second validation is gone in 99.9 % of frames, and the eight misses are the session's
real transitions (framebuffer registrations, the mode set, the one refused commit).

**The CPU saving is not measurable, and that is the finding.** Three consecutive 30 s
windows read `gndrm` **1.13 pp** and the daemon **1.87–1.90 pp**, against E0's 1.03 / 1.73
at the same frame rate — 0.10 pp *higher*, not lower. Per-frame work added since E0 sits
on the same serve thread and more than covers the difference: `note_guest_ino` records
every present mark into a set behind a mutex, once per frame.

So the honest statement is stronger than "no regression" and weaker than "a win": **a
parse plus four range checks of thirteen properties is below this measurement's
resolution at 350 requests/s.** E1 is worth landing because it deletes work and costs
nothing, not because it buys CPU. On the **direct route it is worth nothing at all**,
because steps 7–8 are gone.

One caveat on the comparison: it is a run-to-run comparison against E0, not a paired A/B.
The cache's own off-arm (`GNDRM_TEST_CACHE=0`) cannot be reached from a container — the
daemon reads its environment inside `app.gamenative` — so a paired arm needs the same
one-line forwarding the scan-out modifier switch already has. Given the size of the
effect, that build is not worth it.

---

## 3. The notes: what appears, what goes, what stays

The scan-out channel carries nine message shapes today, eight of them notes rather
than allocator traffic (`wire.rs`). The direct route changes that set — **two added,
three removed, five unchanged, one out of scope** — and the change is the cleanest
single measure of how much control surface the route deletes. The table lists the
nine, plus the two the route adds.

| message | magic | direction | rate today | on the direct route | why |
|---|---|---|---|---|---|
| `ScanoutAllocReq` / `Resp` | `GNS1` | shim ↔ daemon | per allocation, per lookup | **unchanged** | the pool is still allocated and still looked up by ino (`wire.rs:320`) |
| `FrameCapSubscribe` | `GNCS` | shim → daemon | once per connection | **unchanged** | the cap is not touched (`limits.rs`) |
| `FrameCapNote` | `GNFC` | daemon → shim | on hand-out, on change | **unchanged** | same |
| `VsyncNote` | `GNVS` | daemon → shim | on grid change | **unchanged** | still what `on_panel()` snaps the gate's period to (`vsync_gate.rs:138`); the gate is untouched (§7.5) |
| `BufferReleased` | `GNBR` | daemon → shim | per frame | **unchanged — and now the only release signal** | the compositor's `wl_buffer.release` does not exist on this route, so `take_released_ticket` (`scanout.rs:915`) is the whole of release |
| `LsfgConfig` | `GNL1` | shim → daemon | once per swapchain, plus on change | **out of scope, not removed** | only a generating session asks for it, and a generating session never engages (§3.4, §7.2) |
| `PresentMark` | `GNPM` | shim → daemon | per frame | **removed** | it exists to tell the daemon which ticket a *compositor* commit belongs to; on this route there is no compositor commit |
| `FrameAcquired` | `GNAQ` | shim → daemon | per frame | **removed** | `{count, generated}` is cumulative (`wire.rs:583`) |
| `PresentDone` | `GNPD` | daemon → shim | per transaction, `CAP_PRESENT_ID` only | **kept, then removable in E6** | `publish_direct` must feed the latch report, or `vkWaitForPresentKHR` falls to the grace path (§7.3) |
| **`RouteNote`** | `GNR1` | daemon → shim | on subscribe, on change | **added** | the shim has to learn which way its frames are going |
| **`PresentRequest`** | `GNPR` | shim → daemon | per frame | **added** | the only way to ask for a publish; carries no fd, because the shim waits the render fence before sending (§7.1) |

### 3.1 Added — two messages

**`RouteNote` (`GNR1`, daemon → shim).** The daemon infers the route (§7.2); the shim
is the process that must act on it, and this is the only channel between them. It is
pushed on subscribe and on every change, never per frame, and carries a `seq` so a
stale note is ignored rather than applied out of order.

**`PresentRequest` (`GNPR`, shim → daemon).** One message per frame replacing the
present-mode declaration, the attach, the damage, the feedback object, the commit
and the flush (`proxy.rs:2716`–`2752`), with the acquire fence as `SCM_RIGHTS`. It
carries `ino`, `ticket` and present id, which is what lets it stand in for two of
the three messages it removes.

### 3.2 Removed — three messages, and what each was load-bearing for

- **`PresentMark` (`GNPM`).** Its real payload is not the present id but the
  **ticket**: the mark is what pairs a later release note with the frame that
  produced it, and `take_released_ticket` (`scanout.rs:915`) is the pairing.
  `PresentRequest` must therefore carry the same ticket, or every buffer is freed by
  the 500 ms watchdog instead of by the panel — which looks correct at a steady
  121 fps and starves the pool the moment a frame is late.
- **`FrameAcquired` (`GNAQ`).** Cumulative by construction (`wire.rs:583`), and its
  consumer is the app's frame ring — `note_produced` turns the total into a delta and
  calls `notify_frame_published` once per produced frame (`gndrm-android/src/lib.rs:317`).
  A ring needs a rate, not a per-frame message, so a periodic report carries the same
  information.
- **`PresentDone` (`GNPD`) — last, and only after a rewiring.** It reports the latch
  time of the transaction carrying a present id, and it is what answers
  `vkWaitForPresentKHR` for a guest that chains ids (`present.rs:418`).
  `BufferReleased` already carries `latch_ns` and the ticket (`asc.rs:879`), and
  `PresentRequest` carries the id, so the answer is derivable from a message that is
  sent anyway — but **not yet**. On the direct route the latch report has to keep
  working through `publish_direct`'s own completion (§7.3), and the removal is only
  safe once the wait has been rewired to the release ticket and measured. Order in
  E6: rewire, verify `waitans=` still reports `commit`/`fb` rather than `grace`,
  then delete.

All three belong to E6 in `PLAN.md`, not to the first ship. The route works with them
still flowing; deleting them is the payoff in complexity, and doing it early turns a
working route into a pool that starves under load or a present-wait that hangs on the
grace path.

### 3.3 What the change is worth, per frame

**Three messages per frame become two.** Composited: `GNPM` and `GNAQ` up, `GNBR`
down — 363 messages/s at 121 fps — plus one `GNPD` per frame for a guest that chains
present ids (the measured census chained none). Direct: `GNPR` up and `GNBR` down,
242/s, with `GNAQ` reduced to a periodic rate.

**The descriptor count does not grow.** The composited route carries one descriptor
per frame too — the acquire fence, as `IN_FENCE_FD` on the atomic commit
(`server.rs:467`). The direct route deletes that commit and carries the same fence on
`GNPR` instead: one transfer per frame, moved from the DRM channel to the scan-out
channel.

**None of this is where the CPU is.** Three sends per frame is three syscalls; the
shim's 1.3 pp is dominated by the wl present itself, not by what it says on this
channel. §9's arithmetic does not depend on this section — what this section measures
is the control surface deleted, not the CPU.

### 3.4 "Not reached" is not "removed" — the LSFG case

Frame generation is the one feature the table above puts out of scope, so it is worth
being explicit about what that means.

**Nothing is deleted.** `LsfgConfig` (`GNL1`), the `gndrm-lsfg` module, the generator
session inside the ICD, `GameNativeDrm.nativeSetLsfgConfig` and the quick-menu toggle
all stay exactly as they are. A session with generation on runs the composited route —
the one it runs today — at today's cost, with generation working as it does now.

**What the table means** is that a generating session never engages the direct route,
so `GNL1` never appears *on that route*. The reason is mechanical rather than
architectural: generated frames are committed by the generator itself, through the wl
path (`proxy.rs:1240`–`1249`), not by the ICD's present path. If the route engaged
while the generator was still committing to gamescope, the two writers would take
turns on one layer — and the first generated frame would disengage the route one-way,
for the rest of the session (§7.2).

The daemon already has the exact test, with no guessing: `lsfg_pacing()`
(`gndrm-android/src/lib.rs:136`) answers "is a presenter placing generated frames on
the panel's latch grid" from its own `LsfgConfig`, which the app pushes before the
session starts. That is what the engagement rule calls, so a generating session is
refused *before* it can engage, rather than being engaged and then dropped.

**Supporting generation on the direct route is a small, symmetric extension**, not a
redesign. `commit_generated` (`proxy.rs:1206`) does its own attach + `surface_commit`
instead of going through `present_dispatch`; converting it means sending
`PresentRequest` with the destination slot's ino in place of that commit — the same
substitution §7.4 makes on the present path, and the destination is a pool buffer, so
the daemon resolves it identically. What makes it a *later* step rather than part of
this one:

- it must land with the present-path branch, in the same release, or a generation
  session loses the route the first time a generated frame appears;
- the generator's phase comes from `VsyncNote` (§3, unchanged), so the timing path
  survives — but the generated frames bypass the ICD's pacing gate, and that
  interaction needs its own measurement before it is trusted;
- and it buys nothing for the sessions this design is aimed at: a generating session
  has a compositor-shaped problem already, and the route's saving is 0.9–1.2 pts
  against a feature whose own cost is larger.

So: **LSFG is preserved by staying on the composited route, and reaching the direct
route is an extension with a known shape, deliberately left out of E0–E8.**

---

## 4. Why the route can be inferred instead of configured

Three facts, each already in the tree.

**(a) The mode is the session's declared output size.**
`scanout_geometry` (`gndrm-android/src/lib.rs:223`) returns "the size the app asked
for when it fits, else the window's own", and its doc says the result is "the
emulated connector's mode — what gamescope composites at, and what the scan-out
pool allocates — not the window's size… gamescope composites at this size and the
presenter scales the layer up into the window" (`lib.rs:198`–`209`). There is no
separate "output resolution" the daemon must be told: the mode *is* it, and the
mode→window scale already exists and is already in use.

**(b) The daemon resolves every published framebuffer to a pool inode.**
`AscPresenter::publish` calls `pool.resolve(ino)` on every commit (`asc.rs:1831`).
That resolution is *not* a provenance test, and this is the correction §7.2 carries:
the preload shim redirects gamescope's own allocations into the same pool, so every
framebuffer — scan-out or composite — resolves. What does give provenance is the
guest's `PresentMark`, which names the inode of every buffer the guest itself
presented; the daemon keeps that set.

**(c) gamescope's scan-out path *is* "the guest's buffer, unmodified".**
When `bNeedsFullComposite` is false the backend returns `Commit(pFrameInfo)`
(`DRMBackend.cpp:4099`–`4104`) and the primary framebuffer is the guest's own
dma-buf. When any term of the composite list (`DRMBackend.cpp:4047`–`4070`) is set,
the backend draws into a gamescope-owned texture instead. Two different buffers, and
the only thing that tells them apart is whose allocation it was.

So: **a commit whose primary framebuffer is an inode the guest presented is gamescope
saying "I had nothing to do".** That is the whole qualification, and it is a fact
produced by the component being replaced — with the guest's own mark as the witness.

---

## 5. The floor

For a guest image to reach the panel and come back, the minimum is:

```
guest writes the buffer, signals an acquire fence
app publishes it to the panel layer        (one binder transaction)
app arms a watch on the release fence
panel release fence signals
app tells the guest the buffer may be reused
```

One IPC — the guest cannot call into the app for this, because an
`AHardwareBuffer` cannot be rebuilt from a bare dma-buf fd (`wire.rs:195`), so the
app must remain the process holding the `Surface` and the `HardwareBuffer` — one
binder transaction, one fence watch, one note back. **That is the entire budget the
direct route can achieve**, and it is 1.5–2 pp of one core.

---

## 6. What already exists, and the one thing missing

Four of the five pieces ship today:

1. **The pool publishes by inode.** `Presenter::publish_with_source` takes
   `ino: Option<u64>` (`lib.rs:455`) and the presenter resolves it against the pool
   (`asc.rs:1831`). `pool.resolve(ino)` yields the `PoolBuf` with its
   `HardwareBuffer` — no framebuffer id, no DRM object needed.
2. **A buffer can be looked up by inode alone.** `SCANOUT_REQ_LOOKUP_INO`
   (`wire.rs:320`) exists so a client can ask for the buffer an ino names without
   allocating.
3. **The release watch is keyed on the ticket and inode.** `watch_release(ino,
   ticket, fd, latch_ns)` → `report_release` → `BufferReleased` (`asc.rs:833`,
   `:866`, `wire.rs:807`); the shim's `take_released_ticket` (`scanout.rs:915`) is
   already how a slot is unparked.
4. **The channel's receive side takes an optional fd.** `recv_msg` (`asc.rs:4349`)
   returns `(len, Option<RawFd>)` and parses `SCM_RIGHTS` — the mechanism the DRM
   channel uses for `IN_FENCE_FD` (`server.rs:467`). The **shim→daemon direction on
   this channel has never carried one** (`send_frame`/`send_frame_nb`,
   `scanout.rs:163`, `:177`, have no control buffer), so the send side is new work;
   the pattern is the test helper at `scanout.rs:1145`.

**The missing piece:** the ICD can allocate a buffer and can mark one
(`PresentMark`, `wire.rs:652`), but there is **no message that says "publish this
ino with this fence"**. Today the publish is *caused* by gamescope's atomic commit.
That is the whole difference, and it is one message.

---

## 7. The route

### 7.1 Wire

Two new messages on the existing scan-out channel. No new socket, no new `ioctl`, no
gamescope patch, no app change.

```
RouteNote      "GNR1"  daemon -> shim   route:u32 (0 = composited, 1 = direct)
                                        seq:u32, reserved:u32            (16 B)
PresentRequest "GNPR"  shim -> daemon   flags:u32, ino:u64, ticket:u64,
                                        id:u64                           (32 B)
                                        + optional SCM_RIGHTS fd (reserved)
```

`PRESENT_REQ_HAS_FENCE` exists and the channel can carry the descriptor, but the
first implementation sends **no fd**: the shim has no way to export one. `vkGetFenceFdKHR`
is not in its device function table and needs `VK_KHR_external_fence_fd` enabled at
device creation by the app, and the slot semaphores are created binary and
non-exportable (`proxy.rs:12559`–`12561`). What it does instead is **wait the slot's
render fence before sending** — the exact wait the wl path already takes before its
commit (`proxy.rs:2485`–`2493`) — so the daemon is handed a buffer the GPU has finished
with. The flag is kept for a producer that can export a fence, and a zero-fd request is
not a hint: it means "already complete".

`RouteNote` is pushed on subscribe and on every change, so a shim that connects
after the daemon has taken over learns the route without a race. `seq` orders the
notes; a shim that sees a stale `seq` ignores it.

`PresentRequest` replaces, for one frame: the present-mode declaration, the attach,
the damage, the feedback object, the wl commit and the flush. It also subsumes
`PresentMark` (same `ino`, `ticket`, present id) and makes `FrameAcquired`
removable — not because a ticket is a count, but because the count is cumulative
(`wire.rs:583`), so a periodic message carries the same information as a per-frame
one.

Framing follows the existing convention: `magic:u32` first, fixed length per kind,
and an unrecognised frame is logged and skipped rather than fatal
(`asc.rs:3270`–`3284`) — the rule that already exists because the shim rides in the
payload and the daemon in `jniLibs`, and the two ship apart.

### 7.2 Engagement: the guest's own buffer on the plane

The daemon holds one enum, `Route::{Composited, Switching, Direct}`, starting at
`Composited`. It changes on evidence produced where the commit is already being
resolved — inside `AscPresenter::publish`, which holds the pool, the plane state and
the last publish.

**The evidence is guest provenance, and it had to be corrected on device.** The rule
this section first carried was "a commit whose primary framebuffer resolves to a scan-out
pool inode is gamescope scanning the guest's buffer out". That is false, and the reason
is the mechanism the whole design rests on: `libgndrm_shim.so` is preloaded into
gamescope and intercepts its `DMA_HEAP_IOCTL_ALLOC`, redirecting each allocation into
the *same* scan-out pool the guest allocates from (`gndrm_shim.c`, `scanout_hand_out` —
"redirecting that allocation to an AHardwareBuffer is what lets the daemon hand the very
buffer gamescope rendered into to SurfaceFlinger"). Verified on device: the live
gamescope process carries

```
LD_PRELOAD=…:/data/user/0/app.gamenative/files/gamescope/lib/libgndrm_shim.so
```

So **every** committed framebuffer resolves — the guest's swapchain image and
gamescope's composite output alike. `pool.resolve` answers *"is this a frame buffer"*,
never *"whose frame buffer"*. A verdict built on it engages unconditionally.

What does distinguish them is the guest itself. The ICD sends a `PresentMark` for every
frame it hands to the compositor (`scanout.rs:662`), naming that frame's inode, and the
daemon keeps those inodes in a bounded set (`guest_presented`, `asc.rs`). An inode the
guest never marked is not guest memory, whatever the pool says. The rule is therefore:

> the route engages when the commit's primary framebuffer is a buffer the guest
> presented, no cursor is on the layer, and frame generation is not pacing the session.

That is still a positive fact produced by the component being replaced — gamescope put
the guest's own pixels on the plane — and it still needs no list of gamescope features
kept in step, because any feature that makes gamescope draw (a look, a filter, HDR,
rotation, a second window) draws into an allocation the guest never marked.

**`Switching` is not optional, and it is the state a two-state design gets wrong.**
Engaging cannot be instantaneous: the shim only stops committing after it has received
`RouteNote` (§7.1), which is asynchronous. A design that goes straight from
`Composited` to `Direct` compares every ensuing commit against `last_direct` — and
`last_direct` is only set by the first `PresentRequest`. The pool rotates, so the very
next commit names a *different* pool inode, fails that comparison, and disarms the
route two frames after engaging it. Every session, every time.

So the rule is by **provenance, not identity**, until the switch completes:

```
on publish(fb, plane, ino, ...):
    resolved = pool.resolve(ino)        # "is this a frame buffer"; NOT "whose"
    guest    = guest_presented(ino)     # did the guest mark this ino? (provenance)

    if route == Composited:
        if guest                                    # the guest's own buffer
           and no cursor plane in this commit       # nothing on top of it
           and not lsfg_pacing()                    # the generator owns the layer
        then route = Switching                      # one-way, logged once
             switch_deadline = now + ROUTE_SWITCH_MAX
             direct_crtc = plane's crtc rect        # see §7.3
        present as today                            # the commit is still shown

    elif route == Switching:
        present as today                            # always present while switching
        # nothing else: a composite here is normal -- the shim has not switched
        # yet, so gamescope is still doing what it always does. Only the
        # deadline leaves this state.

    else:  # Direct
        if resolved.is_none()
        then route = Composited                     # the compositor has its own pixels
             present it                             # one-way for the session
        elif ino == last_direct
        then present nothing                        # gamescope re-committed what is up
        else present it                             # pool rotated: a real new frame

on PresentRequest served:
    if route == Composited
    then refuse it                                  # RouteNote(1) was revoked; §7.4 falls back
    route = Direct
    last_direct = ino

every tick (each commit, in `apply_commit`):
    if route == Switching and no shim declared CAP_ROUTE_NOTE
    then switch_deadline = now + ROUTE_SWITCH_MAX    # nobody could have acted; see below
    elif route == Switching and now > switch_deadline
    then route = Composited                         # the shim never switched; logged once

on subscribe(FrameCapSubscribe with CAP_ROUTE_NOTE):
    if route == Switching                           # it is being told the verdict now
    then switch_deadline = now + ROUTE_SWITCH_MAX   # so the window starts now
    reply current_note()                            # §7.4: which route the session is on
```

Two of those branches are the ones a plausible design gets wrong, and both were
wrong in the first draft of this section:

- **`Switching` does not leave on a composite.** While the shim is still committing,
  gamescope compositing a frame is the ordinary case, not evidence about the route.
  Leaving on it would abandon the switch before the note was even read.
- **`Direct` does not leave on a *different* pool inode.** The pool rotates, and
  gamescope still has commits in flight when the shim switches — those name the
  buffer from before it, and they are pool buffers. Comparing against `last_direct`
  spends the session's one switch a frame after it engaged.

`ROUTE_SWITCH_MAX` is 500 ms — the same order as `RELEASE_WATCH_MAX` (`asc.rs:820`),
i.e. sixty frame periods at a 120 Hz panel. A failed switch costs those frames at
today's behaviour and nothing worse; the alternative (present nothing while switching)
would freeze the panel for a shim that never switches.

**The deadline belongs to the shim, not to the engage.** That distinction is not
cosmetic: the first device run spent the session's one attempt on it. The verdict is
reached from gamescope's first scan-out commit, which happens during start-up — at
`.493` in the run recorded in §9.2 — while the guest's scan-out channel does not finish
its subscribe until `.272`, **3.8 s later**. A deadline counted from the engage therefore
expires with nobody able to hear it: the note reached no sink, the shim was never told,
and the one-way rule then left the session composited for good. So the clock only runs
while a `CAP_ROUTE_NOTE` subscriber exists, and every subscribe restarts it. Waiting
costs nothing — `Switching` presents every commit — and this is the only rule in the
state machine whose absence is invisible in the logs *and* terminal for the session.

**What `Switching` presents while it waits.** gamescope's commit, exactly as today. It
is the same content — the guest's own buffer — so a frame that is both committed by
gamescope and then requested directly publishes the same pixels twice. One extra
binder transaction, no visible effect, and it stops the moment the shim switches.
Suppressing instead would be the tempting optimisation and is the wrong trade: it
turns "the shim did not switch" from a slow session into a black screen.

Three properties follow, and they are the reason for choosing this over a
configured route:

- **Every gamescope-side feature is covered without being enumerated.** HDR, a 3D
  LUT, FSR/NIS/SGSR, ReShade, rotation, a fade, a blur, a second window — each makes
  gamescope draw into an allocation of its own, which the guest never marked, so
  `guest_presented` is false and the route never engages, or leaves. There is no list
  to keep in step with `DRMBackend.cpp:4047`–`4070`, and nothing to get wrong when that
  list grows.
- **Engagement is self-validating.** What engages the route is gamescope having
  actually taken the scan-out path with the guest's own buffer — exactly the
  configuration the direct route reproduces. If gamescope would have composited, it
  composites, and we see that.
- **Disengagement is automatic and one-way for the session.** A dialog raised
  mid-session makes gamescope composite (the game window's last buffer is still its
  surface's current buffer, so it has something to draw), the daemon sees a
  non-pool framebuffer, presents it once and leaves the route. No re-engagement for
  that session: a session that needed the compositor once will need it again, and
  flapping per frame is worse than either route alone.

**Two guests, one presenter.** `AscPresenter` sees `ino` and the pool, not the surface
a commit came from — so the route cannot tell one guest's buffer from another's. That
does not matter here, and for a reason worth writing down because the first draft of
this section got it backwards: **two surfaces are two layers, so gamescope draws both
into one allocation of its own.** That allocation is not one the guest marked, so
`guest_presented` is false and the route never engages. The engagement rule excludes
multi-window sessions before the ambiguity can arise.

The case the presenter genuinely cannot see is a mid-session **retarget** — the app
moving the layer to a different surface. That is handled where it already is: the route
disengages on a commit that is not the guest's buffer, and `nativeRetargetSurface`
disengages unconditionally (`asc.rs`, §3.2). What it does *not* do any more is disengage
on a *different guest inode*: after the shim switches, gamescope still has a few commits
in flight naming the guest buffer from before the switch. Presenting them is correct and
free; treating them as a verdict would spend the session's one switch a frame after it
engaged. A per-surface route would need the surface identity on the commit, which the
presenter does not have today; that is the extension if it ever matters.

The cursor is the one term worth spelling out, because A55 makes it subtle: with
`cv_drm_cursor_plane` on, a cursor rides its own plane and the *primary*
framebuffer is still the guest's pool buffer — so a provenance test alone would
engage the route in a session that needs a cursor, and the cursor would then never
move, because gamescope stops receiving commits. Hence the second term: a commit
that publishes a cursor plane does not engage. A direct-route session therefore has
no cursor, which is correct for a game that hides it (`MouseCursor::paint` returns
early on `m_imageEmpty || bCursorHidden`, `steamcompmgr.cpp:2410`) and honest for
one that does not: it keeps the composited route.

Generation is the other term, and it is a positive refusal rather than a prediction:
`lsfg_pacing()` (`gndrm-android/src/lib.rs:136`) is the daemon's own answer to "is a
presenter placing generated frames on the latch grid", computed from the `LsfgConfig`
the app pushed before the session started. A generating session therefore never
engages — which is what keeps `GNL1` off this route without deleting it (§3.4).

### 7.3 Daemon

One new `Presenter` method:

```rust
fn publish_direct(&mut self, ino: u64, ticket: u64, id: u64, fence: Option<RawFd>);
```

with a default that closes the fence and returns — a presenter that cannot do it
refuses by doing nothing, exactly like `publish_cursor`'s default
(`lib.rs:481`–`489`). **`gndrm-daemon` stays Android-free**: the trait lives there,
the `HardwareBuffer` implementation lives in `gndrm-android`.

`AscPresenter::publish_direct` = resolve the ino, build the dst rect, one
`ASurfaceTransaction_setBuffer` + `apply`, arm the completion that feeds the latch
report (below), then `watch_release(ino, ticket, fence, 0)`. It reuses `publish`'s
rect arithmetic and logging rather than copying them, and sets
`last_direct = Some(ino)`.

**The rect is not the mode-window fit.** `layer_rect` takes three inputs —
`(crtc rect, mode, window)` (`scanout.rs:64`) — and the first one is the box the
buffer occupies *in mode pixels*, which is the plane's `crtc_x/y/w/h` from the commit
that engaged. For a guest rendering 720p into an 800p mode, gamescope had already
placed that buffer with a plane scale; computing the rect from mode and window alone
would publish the buffer into the wrong box, at the wrong scale. So the engaging
commit stashes `direct_crtc` (§7.2), and `publish_direct` passes it to `layer_rect`
unchanged. The rect is stable for the session: the guest's swapchain extent does not
change under it, and a change re-enters `Switching` through the ordinary commit path.

**The latch report still has to be produced.** `PresentDone` is not a compositor
artefact — it is queued by the presenter's own completion callback (`asc.rs:644`,
`note_present_done`), keyed on the present id the frame carried. `publish_direct` is
handed the same `id` on `PresentRequest`, so it must feed that same callback on its
own transaction's completion; otherwise `vkWaitForPresentKHR` has nothing to answer
with on this route and falls to the two-period grace (`present.rs:418`) — a 16.7 ms
stall per wait at 120 Hz. §3.2 therefore overstates the case: `PresentDone` is not
*removed* by this route, it is kept working by it, and its removal is E6's job after
the wait is rewired to the release ticket.

The serve loop dispatches it next to `PresentMark::decode` (`asc.rs:3265`), before
the allocator fallthrough.

While the route is `Direct`, an atomic commit from gamescope is **always answered
with a flip event and never refused**. Non-negotiable: gamescope blocks in
`uPendingFlipCount.wait` (`DRMBackend.cpp:4718`), and a refusal hangs the paint
thread. What changes is only whether anything is presented.

**Duplicates.** A `PresentRequest` carrying a ticket already served is ignored, and its
fence closed. That needs no new state: `last_direct_ticket` is the same field the
engagement rule already keeps for `last_direct` (§7.2). The reason it matters is that
one buffer can only produce one release note — a second watch armed for it would be a
ticket nothing ever names, freed late by the 500 ms watchdog instead of by the panel.

Nothing else has to be deduped on this route, and that is worth stating because two
dedupes exist today:

- **gamescope's** — `already_exists` (`steamcompmgr.cpp:8398`–`8412`) ignores a buffer
  already in `w->commit_queue` and signals the frame callback anyway, "to ensure
  forward progress". It is conditional: it fires only when the commit carries neither
  swapchain feedback nor presentation feedbacks (`:8405`), so a guest using
  `VK_KHR_present_wait` arms a feedback per frame (`proxy.rs:2632`) and the
  dedupe is bypassed exactly in the sessions that wait. It is not load-bearing for us.
- **`note_present_mark`'s** — `pending.retain(|&(ino, ..)| ino != mark.ino)`
  (`asc.rs:557`) keeps one mark per inode, and it exists because the mark queue is
  drained by publishes that may not match. Remove `PresentMark` (§3.2) and there is no
  queue left to dedupe.

Neither is needed here because the **slot discipline already forbids the case**: a slot
that is pending release is parked (`proxy.rs:8984`) and `acquire_take_free` never hands
one out (`:3465`), so the shim cannot present a buffer that is still on the panel. A
same-ino publish after a release is not a duplicate — it is the pool working.

### 7.4 ICD

`present_dispatch` (`proxy.rs:4030`) gains one branch at the top: if the route is
direct, and the slot's buffer has a pooled inode, call `present_direct(sc, slot,
idx)` and return. It enters the same in-flight/queue discipline `present_fifo` uses
(`proxy.rs:3850`), so the park still happens in the present worker
(`proxy.rs:8984`) and the acquire side is unchanged.

It must **fall back per frame**: on a send error, a route that is no longer direct,
or an unpooled inode, the frame takes the existing wl path. A failure of the direct
route degrades to gamescope, never to a dropped frame. Each fallback is counted and
logged once.

**A refused `PresentRequest` is a fallback, not an error.** The daemon's route is
authoritative and the shim's flag lags it: when the daemon disengages it pushes
`RouteNote(0)`, but frames already queued can arrive as `PresentRequest` first. The
daemon refuses those (§7.2) and the shim commits that frame through the wl path
instead — the same per-frame fallback as a send error, and the reason it must exist
before the route ever engages.

The wl path stays in the binary — it is the route every other session uses.

### 7.5 Pacing and release

The cap gate is untouched (`vsync_gate.rs`, driven by `limits::limits`). The direct
route does not replace the gate; it removes the compositor from behind it.

The release path is **unchanged and load-bearing**: a slot is unparked by
`BufferReleased` from the panel's own fence (`asc.rs:866`), or by the watchdog
`RELEASE_WATCH_MAX` of 500 ms (`asc.rs:820`–`824`), and never by the compositor's
`wl_buffer.release` — which on this route does not exist. `take_released_ticket`
(`scanout.rs:915`) therefore becomes the *only* release signal, and its watchdog the
only recovery.

Consequence worth stating: on the direct route the panel paces the producer by
construction, not by measurement. A 3-deep pool backs up on the panel's own release,
which is the strongest back-pressure the stack can express.

### 7.6 Publishing at the panel's rate, not the guest's

**The rule the composited route gets for free and this one does not.** gamescope paints
only when a vblank comes, so it takes 353 commits/s and publishes 120.8/s. Measured on
device, from the daemon's own line (`vsync: check … period=8265.815us (120.980 Hz)
publishes=1208 vsyncs=1210`): the paint stage coalesces **2.9 : 1**, and that ratio is
the guest's rate divided by the panel's, i.e. it varies with the scene.

`publish_direct` has no such stage. One `PresentRequest` per present, one publish — so
on the session that was measured it would issue **353 publishes/s**, 2.9× the binder
traffic, 2.9× the release watches, and two of every three frames discarded by
SurfaceFlinger. On the most common configuration there is, the "cheaper" route would be
the more expensive one.

So the daemon coalesces, and the rule is the one it already implements for the
composited route: **at most one publish per latch point.**

```
on PresentRequest(ino, ticket, id, fence):
    if now < next_latch_ns
    then supersede: remember this frame as the pending one
                    push BufferReleased for the frame it just replaced
    else publish THIS frame,      # the newest one, not the one that was waiting
         next_latch_ns = now + panel period
         push BufferReleased for the frame that was waiting
```

`next_latch_ns` is the same grid `gndrm-vsync` already tracks for the latch stamps
(`vsync.rs`), so this adds no new clock.

**The newest frame wins at the latch point**, and that is the one choice here worth
arguing. The frame that was waiting is at least one period old by definition; showing
it instead of the request that just arrived would add a full period of latency to
every overproduced frame — 8.3 ms at 120 Hz — to display the same content that a
complete, newer buffer already describes.

Three parts matter as much as the rule:

- **A dropped request is answered immediately.** Its slot was parked on a release that
  will now never come; without a note the 3-deep pool starves within three frames. Both
  arms that drop a frame — `superseded` (replaced while waiting) and `refused` (the
  route left, or the publish failed) — push a `BufferReleased` carrying the ticket. This
  is the `discard` outcome the shim already counts (`present.rs`), so the vocabulary
  exists on both sides.
- **A capped session never reaches this path.** At the cap the guest presents at the
  panel rate already (121/s, measured), so there is nothing to coalesce and the rule is
  a no-op. It exists for the uncapped session, which is the one that would otherwise pay
  for it. `a_capped_stream_publishes_every_frame` asserts it: no frame is lost at the
  rate the product ships.
- **An unknown panel period publishes every frame** rather than inventing one to
  coalesce against. `period_now_ns` is 0 until either the latch grid is measured or the
  panel declares a rate; guessing there would drop frames on a panel it might not match.

The rule is a pure state machine in `gndrm_daemon::pace` — `DirectPace::admit`, which
takes `now` and the period and returns a decision — rather than code in the presenter.
That is not tidiness: `gndrm-android` is `#![cfg(target_os = "android")]`, so it
compiles to **nothing** on a host, and a coalescing bug is exactly the kind that a
device run reports as "some frames are missing" two days later. Nine tests cover it on
the host, including `a_three_deep_pool_never_starves`, which models the pool slot by
slot.

What coalescing costs is latency: a frame arriving just after a latch waits a period.
The composited route already pays exactly that, and it is the same trade the guest made
when it chose to run at 353 fps against a 121 Hz panel.

### 7.7 State machine

```
  session start
       |
       v
  Route::Composited  <----------------------------------------+
   ICD: wl commit (unchanged)                                  |
   gamescope: paint                                            |
        |                                                      |
        |  commit whose primary FB is a pool inode,            |
        |  no cursor plane, no generated frame                 |
        v                                                      |
  Route::Switching                                             |
   daemon: RouteNote(1) pushed to the shim                     |
   present EVERY commit as today, whatever its ino             |
   bound: ROUTE_SWITCH_MAX = 500 ms, and nothing else          |
        |                          |                          |
        | first PresentRequest     | deadline only: a         |
        | served                   | composite here is normal |
        v                          +--------------------------+
  Route::Direct                                               |
   daemon: publish_direct + watch_release + latch report      |
   gamescope: no commits, no paint                            |
        |                                                     |
        |  any commit whose primary FB is NOT a pool inode    |
        +-----------------------------------------------------+
           (once per session: presented, then never re-engaged)

  Leaving `Direct` for another reason, all one-way:
    a retargeted publish layer   (nativeRetargetSurface)
    a buffer whose extent no longer matches the engaged rect
    nativeStop
```

Four transitions matter and the first is the one a two-state design gets wrong:
`Composited → Switching` (not straight to `Direct`). The other three are the ones this
section's first draft got wrong, and they are the reason `Switching` carries no exit but
the deadline: **a composite while switching is ordinary** (the shim has not switched
yet), and **a different pool inode while direct is ordinary too** (the pool rotates and
gamescope still has commits in flight). Neither is evidence about the route.

---

## 8. Failure modes

Each needs a log line before this ships, or it cannot be diagnosed on device. The
daemon runs in the app process, which no container `GNDRM_LOG_*` reaches
(`v1/performance/01` §"the gates that would measure this are not"), so these lines
are **ungated**, written through the sink `Device::set_always_logger` installs
(`gndrm-daemon/src/lib.rs:816`, `gndrm-android/src/lib.rs:849`, `log::daemon_always`).

The mechanism is verified on device: `gndrm-daemon: vsync: check`, `sf mark` and
`sf hold` all appear in `logcat` with no gate set. The commit probe
(`gndrm-daemon: commit #N`, `commit.rs:435`) does **not** appear in the build measured
for this design even though it prints through the same sink — treat it as unproven, and
do not build an E5 reading on it until it is seen.

| symptom | cause | line | recovery |
|---|---|---|---|
| route engages then reverts within a frame or two | `Switching` missing, or a *different pool inode* treated as a verdict | `direct: engaged` immediately followed by `direct: disengaged` | the state machine in §7.2 — this is the bug a two-state design has, and the one the first draft of this section had |
| route engages, nothing changes, frames still composite | the shim never honoured `RouteNote` | `direct: switch abandoned after 500 ms` | automatic: back to `Composited`, one-way |
| black screen, guest still rendering | `Direct`, but `publish_direct` never reached the presenter | `direct: engaged but no publish (#N)` | disengage on 500 ms timeout |
| one frozen frame | published, release note never came | `direct: release watch expired ino=` | slot watchdog, 500 ms |
| stretched or squashed output | the guest changed its swapchain extent; the frozen plane rect would stretch it | `direct: disengaged (buffer WxH no longer matches the RxS plane rect)` | automatic, one-way |
| effect silently missing | engaged while gamescope had work | `direct: disengaged (commit ino= is not a buffer the guest presented)` | automatic, one-way |
| route never engages | no guest buffer ever reaches the plane (composite, or the ICD never marked) | `direct: not engaging — commit ino= is not a guest-presented buffer (guest_inos= pooled= cursor= lsfg=)` | read the named term |
| cursor will not move | engaged with a cursor layer | `direct: cursor plane committed, not engaging` | never engages |
| second window invisible | gamescope composites two surfaces, so the route never engages | `asc layer rect … drawable=` shows the composite geometry | none needed — by design |
| display power cycle leaves a stale rect | retargeted window, route still engaged | `direct: disengaged (the publish layer was retargeted to a new window)` | automatic, one-way |
| every frame falls back | shim never got `RouteNote` | `proxy direct: route=0, wl commit` (once) | none needed |
| `ENOENT` per frame | ino not pooled | `direct: ino= not pooled` | per-frame fallback |
| gamescope still paints while direct | the ICD is still committing | `direct: gamescope commit #N ignored` | check the ICD's route flag |
| pool starves while uncapped | coalescing superseded a request without answering its release | `direct: superseded ticket= for ino=` | a superseded request must push `BufferReleased` (§7.6) |
| uncapped session presents 2.9× more than the panel | coalescing missing or `next_latch_ns` never advancing | `direct: published=N vsyncs=M` (must track ~1:1) | the rule in §7.6 |
| latency up, no CPU change | coalescing too aggressive (two latch points instead of one) | `direct: superseded=N published=M ratio=` | check the ratio against the panel period |

---

## 9. The arithmetic

**Measured inputs** (`v1/performance/01` capped arm + the per-thread capture):
gamescope 4.2–6.6 pp, daemon 3.7 pp, shim 1.3 pp.

**Removed:** gamescope in full (stages 5–8, 12); the daemon's atomic emulation half
of 3.7 pp (stage 9's parse/validate/apply, the double validation, the commit
worker's two context switches); most of the shim's per-frame wl present (stage 4).
**Kept:** `publish_direct` + binder + fence watch (1.5–2.0 pp), the cap gate, the
acquire, the second submit.

| | pp of one core | pts of 8 cores | capped 22.9 → | relative | per frame |
|---|---|---|---|---|---|
| conservative (gamescope 4.2) | 7.0 | **0.88** | ~22.0 | **−3.8 %** | 0.58 ms |
| optimistic (gamescope 6.6) | 9.6 | **1.20** | ~21.7 | **−5.2 %** | 0.80 ms |

**Headline: 0.9–1.2 points of 8-core CPU, 3–5 % of the session, 0.6–0.8 ms of the
8.33 ms period.** Against the stack it deletes it is −50 to −65 % of the display
path's own CPU per frame.

`Switching` does not change these numbers: it lasts a few frames, presents what the
composited route presents anyway, and is bounded at 500 ms, so its cost is a constant
of the session rather than a rate.

### 9.1 E0, run: the split is measured

Two `/proc` snapshots 30 s apart, Hades II title screen, 358.6 fps, uncapped, mailbox,
gate off, panel measured by the daemon at 120.98 Hz. Per-thread deltas, pp of one core:

| group | pp | pts of 8 |
|---|---|---|
| `gndrm` (serve loop: parse, validate, apply, queue) | **1.03** | 0.13 |
| `gndrm-vsync` (latch grid) | 0.43 | 0.05 |
| `gn-release` (release fence watcher) | 0.23 | 0.03 |
| `gndrm-input` | 0.03 | — |
| `gndrm-commit` (the publish worker) | **0.00** | — |
| **daemon total** | **1.73** | 0.22 |
| shim in the guest (`gn-present` 1.26 + `gn-wl-dispatch` 0.30) | 1.56 | 0.20 |
| `gamescope` (xwm 3.49, wl 0.93, img 0.60, kms 0.40) | **5.45** | 0.68 |
| **display stack** | **8.73** | **1.09** |

Three results, and the first two change the design:

1. **The floor is free.** The gate was "if publish + release + gate ≥ 2.5 pp, do not
   build this". Publish + release measured **0.23 pp**. `gndrm-commit` is at zero: the
   ASC `apply` is one-way, so the binder cost lands in SurfaceFlinger, not in the
   daemon. The publish path this route keeps costs nothing measurable.
2. **60 % of the daemon is the thing the route deletes.** 1.03 of 1.73 pp is the atomic
   emulation. That is the strongest confirmation the inference targets the right code.
3. **`gamescope`'s 5.45 pp is an uncapped ceiling.** It is earned at 353 commits/s. A
   capped session hands it 121/s and would cost roughly 3 pp by per-commit
   extrapolation, which is why §8's capped-capture figure was 4.2 and this one is 5.45.
   The saving on a capped session is therefore nearer **0.6 pts** of 8, not 1.0.

Deletable on this capture: `gamescope` 5.45 + `gndrm` 1.03 + most of the shim's 1.56
≈ **7.5 pp = 0.94 pts of 8**, against a session at 22.2 % busy → **−4.2 %**. Inside the
modelled band, at its upper end because this scene is uncapped.

All of the above is one device, one title, one scene. The band stands as the estimate;
the split is now measured rather than assumed.

### 9.2 E2–E4, run: the two rules, A/B, on the same title

Hades II, payload `20261209`, app 1.4.2, `logcat -c` first so a one-shot line could not
scroll away. The two runs below differ only in the engagement rule, which makes them a
clean comparison — and the comparison is what settles §7.2.

**Run 1 — `pool.resolve`, the rule this section first carried.** It engaged on the first
commit it saw, 0.7 s after gamescope started:

```
direct: engaged (commit scanned out a pool buffer at crtc 1920x1080+(0,0)); waiting for the shim
direct: switch abandoned after 500 ms (the shim never presented); compositing for the rest of the session
```

That is not evidence the guest's buffer reached the plane. It is evidence the rule cannot
refuse: at that instant the guest had presented **nothing** — the ICD's first acquire comes
21 s later, and its first note 3.8 s after the engage — so a verdict that fired anyway was
reading pool membership, which the preload shim makes universal (its own words: it
redirects gamescope's allocation "to an AHardwareBuffer" so the daemon can hand over "the
very buffer gamescope rendered into"). Every framebuffer resolves. §7.2's correction follows
directly from this run.

**Run 2 — `guest_presented`, and the route never engaged once.** One line, then silence:

```
direct: not engaging — commit ino=5836 is not a guest-presented buffer
        (guest_inos=0 pooled=true cursor=false lsfg=false)
```

`guest_inos=0`: no inode the guest presented had been recorded when that line printed. The
line was latched on a one-shot, so it can never speak again — a defect in the probe, not
just in the run, because it fires on the first commit of the session, which is always
before the guest has presented anything. What run 2 actually established is therefore only
that the probe is useless; it did not establish that the route cannot engage.

**One bug this pair did find, and it is real.** Run 1's switch expired at `.532` with the
shim's first note arriving 3.8 s later: the deadline was counted from the engage, and at
start-up the engage always precedes the subscriber. The note reached no sink, so the session
spent its one attempt unheard and stayed composited for the remaining eight minutes
(`direct=0 dr=composited` at 351 commits/s). Fixed in §7.7: the clock runs only while a
`CAP_ROUTE_NOTE` subscriber exists, and every subscribe restarts it.

### 9.3 E2–E4, run: the route is unreachable, and the gate that blocks it is ours

The run above left two candidates: the guest's marks never arrive, or gamescope never scans
out. It is the second, and the reason is a refusal in this tree. Two more runs, with the
probe fixed and the daemon's commit refusals finally visible:

```
direct: not engaging — no guest-presented buffer on the plane
        (commit #600, guest_inos=5+[6593,6603,6607,6605...] pooled=true cursor=false lsfg=false)
atomic: refused (#1 this session) atomic: reject EINVAL primary fb=4098
        modifier=0x500000000000001 unreadable by the row copy
```

1. **The marks arrive.** `guest_inos=5+` at commit #600 and every 600 commits after it: the
   ICD is presenting, the note channel works, and the set grows. Provenance is available;
   it is simply never matched.
2. **gamescope asks exactly once, and is refused.** One `atomic: refused` in a whole
   session, at the very start, on a framebuffer whose modifier is `0x500000000000001`
   (Qualcomm UBWC). That is `validate_commit`'s publishability gate — `foreign::publishable`
   — refusing a layout the *row copy* cannot read. libliftoff answers a refused test by
   dropping the plane and testing again, so gamescope composites, and it does not ask again.
3. **The gate is right for the route it was written for, and wrong for this one.** It exists
   because the composited path copies rows out of a buffer it did not allocate; §7.5's own
   warning ("deferring the refusal turns it into a black window") is about that path. The
   direct route never copies a row: it publishes the guest's `AHardwareBuffer` to the layer
   and lets SurfaceFlinger handle the layout, which is exactly what UBWC exists for. So the
   buffer this gate refuses is the buffer the route is *for*.

**This is the design's central premise failing, and it fails for a reason §4 could not
see.** §4 argues the route is inferable because gamescope's scan-out is observable in the
commit. On this hardware the guest's scan-out buffer is compressed, the daemon refuses it
before any commit is published, and so the observable never occurs. The inference is not
wrong — it is unreachable behind a gate that predates it.

**The fix is a design change, not a typo, and it is not made here.** The publishability
check has to become route-aware: refuse a layout the row copy cannot read *unless* the
buffer is one the guest presented, in which case the direct route publishes it as an AHB and
no row copy happens. That inverts a load-bearing gate, so it needs its own run and its own
abort path — the failure mode if it is wrong is the black window the comment names.

What remains unexercised on hardware: everything downstream of engagement. No
`PresentRequest` has ever been served, so §7.5's pacing, the superseded-release rule,
`show_direct` and the extent guard have never run.

### 9.4 E2–E4, run: it is a foreign buffer, and the reason is a padded length

The ownership question §9.3 left open — is the guest's frame a daemon-pool AHB or a
client dma-buf — is decisive, because an `AHardwareBuffer` cannot be rebuilt from a bare
dma-buf fd (`wire.rs:195`). Turning on the C shim's own log gate (`GNDRM_LOG_SHIM`, which
had never been enabled in any earlier run) answers it in one screen:

```
scanout: alloc len=3710976 -> length-only request
scanout: heap alloc 8294400 B -> daemon buffer 1920x1080 fd=67 ino=6961 stride=7680
scanout: alloc len=3710976 left to kernel -> fd ino=6946
scanout: daemon allocated no 3710976 B buffer: unsupported geometry/format (errno 22)
```

**Corrected in §9.5: the guest's own buffers are pool-owned.** What is foreign is the
buffer *gamescope* would scan out, and it belongs to Xwayland, not the guest. This
paragraph's original conclusion — "the guest's frames are foreign" — was too broad; the
arithmetic below is still the reason that buffer missed the pool.

**And the cause is arithmetic, not architecture.** The guest asks for

```
3710976 B = 1280×720×4 (3686400) + 24576 (6 pages of UBWC metadata)
```

`DMA_HEAP_IOCTL_ALLOC` carries a length and nothing else. The shim's mode-matched path
compares that length to exactly `w*h*4`, so a padded allocation falls through to the
length-only path; the daemon then resolves it against `by_len`, which at start-up holds
only the 1920×1080 mode — the guest's 1280×720 framebuffer is registered *after* the
swapchain exists. `resolve_len` has a `row_padding_for` fallback, but it needs the
geometry to be in the table already, and it is not.

So the swapchain is allocated once, early, before the pool can know its geometry, and
every buffer in it is foreign for the rest of the session. The premise is not wrong; the
pool simply never learns the shape of the window in time.

**The fix is one band of arithmetic in the shim**, and it changes what the guest renders
into, so it is a design decision rather than a repair: when a dma-heap length falls in
`[w*h*4, w*h*4 + slack]` for a geometry the shim already knows (a connector mode or
`GNDRM_SCANOUT_NESTED`), send that geometry explicitly instead of the bare length. The
daemon then hands out a pool buffer, the guest's swapchain becomes pool-owned, and the
route's trigger becomes possible. The cost is that the guest would render into a pool
`AHardwareBuffer` — gralloc's layout, not its own UBWC allocation — which is exactly the
trade the pool already makes for gamescope's output, but it has never been made for the
guest's swapchain.

What remains unexercised on hardware: everything downstream of engagement. No
`PresentRequest` has ever been served, so §7.5's pacing, the superseded-release rule,
`show_direct` and the extent guard have never run.

### 9.5 E2–E4, run: the guest is on the X11 path, so the route has no buffer to take

The instrument was the join the previous section lacked: every `ADDFB2` now records its
framebuffer id, geometry, format, modifier and dma-buf inode, and the engagement probe
names the framebuffer the commit is publishing. One session, one screen:

```
atomic: ADDFB2 #1  fb=4096 1920x1080 ARGB8888 UBWC   ino=18041
atomic: ADDFB2 #2  fb=4097  256x256  ARGB8888 linear ino=18042
atomic: ADDFB2 #3  fb=4098 1920x1080 ARGB8888 UBWC   ino=18045
atomic: ADDFB2 #7  fb=4096 1280x720  ARGB8888 UBWC   ino=18052
atomic: ADDFB2 #8  fb=4099 1920x1080 XRGB8888 linear ino=18062
direct: not engaging — no guest-presented buffer on the plane
        (commit #1 fb=4099 ino=18062 …)
gn-vkshim: x11 cmd-seen: vkCmdCopyBufferToImage (guest records it through the shim)
```

Three conclusions, and the third is the one that matters:

1. **Every commit names fb=4099** — 1920×1080 `XRGB8888`, **linear**, one of a three-deep
   set (4099/4100/4101). Those are gamescope's own Vulkan output images, and they are
   pool buffers (that is why they are linear: the pool's AHBs are). So the commit that
   reaches the plane is gamescope's composite, confirmed at the framebuffer level rather
   than inferred from a log line.
2. **The only 1280×720 framebuffer is UBWC** (`fb=4096`, `ino=18052`) and is *not* a pool
   buffer. That is the buffer gamescope would scan out for the guest's window, and it is
   the one the publishability gate refused in §9.3.
3. **The guest never presents to gamescope's Wayland surface.** `x11 cmd-seen` on every
   recorded command says the ICD is on its **X11/DRI3** path: the guest's Vulkan frame goes
   to Xwayland, Xwayland owns the pixmap that gamescope imports, and that pixmap is the
   UBWC 1280×720 in (2).

So the guest's Vulkan buffers *are* pool-owned — linear 1280×720, stride 5120, and the
inodes in `guest_inos` are exactly those (`§9.4`'s "the guest's frames are foreign" was too
broad, corrected there). But they are not what reaches gamescope. **The route's engagement
rule cannot fire on this path**, because it asks whether the committed buffer is one the
*gues*t presented, and the committed buffer here would belong to *Xwayland*, which never
sends a `PresentMark`.

Two consequences, and they are the real fork in the design:

- **Publishing Xwayland's pixmap directly would need an `AHardwareBuffer` for a foreign
  dma-buf**, which is the weld `wire.rs:195` states ("an `AHardwareBuffer` cannot be
  reconstructed from a bare dma-buf fd on this platform"). If that weld can be broken —
  `AHardwareBuffer_createFromHandle` exists from API 31 and this device is SDK 35 — then
  the route stops caring whose buffer it is, and the X11 path becomes coverable. That is
  the single highest-value experiment left, and it is cheap: allocate an AHB in the daemon,
  send the fd, reconstruct it in a probe, compare the pixels.
- **Otherwise the route requires the guest to present to gamescope's Wayland surface**, so
  that the pool buffer *is* the committed buffer. That is a change of guest WSI path (Wine's
  Wayland driver), not a change to this route, and it is far larger than the route itself.

What neither run changes: nothing downstream of engagement has ever executed. §7.5's
pacing, the superseded-release rule, `show_direct` and the extent guard are still
unexercised on hardware.

### 9.6 E2–E4, run: the route works end to end

The two knobs §9.5 left open were one knob and one trap. With `GNDRM_SCANOUT_LINEAR_ONLY=1`
(§9.6.1) and *without* `GNDRM_EXPORT_AHB=1` (§9.6.2), Hades II came up on the direct route
for the first time:

```
direct: engaged (commit scanned out a buffer the guest presented, at crtc 1920x1080+(0,0))
direct: shim switched (first direct present ino=19978)
direct: superseded ticket=1041 ino=19978 (published=317 superseded=720)

present mode: … acquires=15878 commits=4 direct=15873 direct_fb=0 dr=direct
```

**The outbound half of the design is confirmed on hardware**, and the numbers are the ones
§7.6 predicted. The return half — releases — does not work yet: see §9.7 and §9.7.2, where
the acceptor that would serve it turns out to have exited.

| quantity | predicted | measured |
|---|---|---|
| guest presents/s | 353 (E0 baseline) | **351** |
| publishes/s | panel rate, ~121 | **107** |
| coalesce ratio | 2.9 : 1 | **3.3 : 1** |
| gamescope commits after the switch | should stop | **4, for the whole session** |
| `gamescope` CPU | 5.45 pp (E0) → ~0 | **0.20 pp** |
| `gndrm` serve loop | 1.03 pp → ~0 | **below the 0.05 pp floor** |

`commits=4` is the whole argument in one number: gamescope took four commits — the ones it
already had in flight — and then never committed again, because the shim stopped making
them. Its CPU fell by the same factor, 27×. The atomic emulation that was 60 % of the
daemon (§9.1) has nothing left to emulate, because nothing is committing.

The panel renders **correctly**: the title screen is intact, correctly proportioned, text
legible, no tearing or shear, no disengage, no refused request, no abandoned switch.

Aggregate readings from the on-screen overlay, same scene, same container, composited vs
direct: CPU 34 % → 8 %, GPU 52 % → 14 %, package power 8.6 W → 1.8 W. **Those are not a
matched-rate comparison** — the guest ran at 357 fps composited and 172 fps direct. The
per-thread figures above are the ones that isolate the route; the overlay figures conflate
it with the frame rate, and §9.7 shows the rate is being set by something that should not be
setting it.

**A behaviour change, and it is not the one this design intends.** On this route the guest
no longer free-runs: 357 fps → 172 fps on an uncapped menu. §9.6 originally called that the
mechanism working — slots cannot be recycled faster than the panel consumes them. That
reading was wrong: the slots are recycled by a timeout, not by the panel. See §9.7.

#### 9.6.1 `GNDRM_SCANOUT_LINEAR_ONLY=1` is what makes scan-out possible

With the plane advertising LINEAR **and** QCOM_COMPRESSED (§9.5), every client that picks
from `IN_FORMATS` allocated UBWC. With LINEAR alone:

```
ADDFB2 #1 1920x1080 mods=0x0        (was 0x500000000000001)
ADDFB2 #7 1280x720  mods=0x0
scanout: alloc len=3686400 -> mode-matched 1280x720   (was 3710976 -> refused)
atomic: refused = 0                                  (was 1, every session)
```

The padded `3710976` requests disappear entirely because a linear allocation needs no UBWC
metadata pages, so the length matches a known geometry exactly and the pool serves it. This
is the lever the whole route depended on and it has existed in the daemon all along; nothing
could reach it because the daemon reads its environment inside `app.gamenative`, where a
container's variables do not arrive. The app forwards it (§9.6.3) — and, since §9.12, the
daemon no longer needs it forwarded.

**Two corrections, both measured later (§9.12).** The flag was never a session-wide
compression trade: the pool allocates through `AHardwareBuffer_allocate` with a fixed usage
set, and for the `bgra` session layout gralloc returns a tight **linear** buffer whatever the
plane advertises, so there was no UBWC bandwidth to give up. What the advertisement changed
was the *client's* allocation — Xwayland's pixmap — and that is the only buffer whose layout
the flag ever decided. The second correction is that the knob is not needed at all: which
modifier set is honest is a function of the session layout, so §9.12 derives it instead.

#### 9.6.2 `GNDRM_EXPORT_AHB=1` is a trap on this driver

It forces `slot_init_ahb` from the first slot, and that path calls
`vkGetAndroidHardwareBufferPropertiesANDROID`. Turnip does not implement it:

```
proxy slot: driver resolves no vkGetAndroidHardwareBufferPropertiesANDROID
proxy: slot init failed: -3
vkd3d-proton: … Failed to create swapchain, vr -3.
```

331 failures in two seconds, black panel, FPS 0. The dma-buf path is the only one that works
here, so a switch that forces the AHB path can only ever wedge the session. It is worth
keeping for the drivers it was written for, but it should refuse to engage when the driver
lacks the properties entry point rather than proceed into a guaranteed failure.

#### 9.6.3 Course corrections this run forced

- **§9.5's "scan-out does not happen" was an artefact of a broken session.** The commits that
  first named a 1280×720 framebuffer belonged to the `EXPORT_AHB` run, whose swapchain had
  failed to initialise. Scan-out only became real when the trap was removed.
- **`engages` and `refused` will tell you the truth; a `commits=` count will not.** Between
  the broken and working sessions the only visible difference in the census was `commits=4`
  against a session that never reached it.
- **`logcat`'s main ring buffer is 256 KiB**, which is why the ten-second census vanished from
  earlier captures. `logcat -G 64M` before a run, and clear *before* starting the reader —
  otherwise a run's log silently contains the previous session's lines and every count is
  wrong (`§9.5`'s 331 slot failures were 0 in the session that actually ran).

### 9.7 The slot is freed by a timeout, not by a release note

§9.6 reported the route working and left three numbers unexplained. Read together they
describe a second defect, and it is the one that governs what the guest can do.

**The counters, whole-session (450 s, Hades II menu, uncapped):**

```
acquires=77197  direct=77192  commits=4  age_s=450     -> 171.5 presents/s
slot_waits=73509 (95.2 %)   notes=954   park_timeouts=76236   releases=2
proxy park timeout: slot ino=19972 parked 16738 us ago; released=[19927 19974]
sf hold: n=1 ... period=0us
```

- **`releases=2` is not a defect.** `REL_ALL_N` counts *compositor* releases, and the whole
  point of this route is that no compositor is in it. Two releases for the four in-flight
  commits is exactly right.
- **`slot_waits=73509` of 77197 acquires, and `park_timeouts=76236`, are the defect.**
  `notes=954` against 76 236 timeouts means 98.7 % of parks ended on
  `release_note_limit_ns()`, not on a note. The one-shot probe names the bound exactly:
  `parked 16738 us ago`, which is 2 panel periods at 120 Hz — the floor of that function.
- **So the guest's rate is 4 slots / 16.7 ms ≈ 171 fps**, which is what the census and the
  overlay both read. Not the panel's 120, not free-running: a *timeout* is choosing the
  frame rate.

**Where the note was supposed to come from, and why it does not.** The daemon has no
independent view of the display on this route — SurfaceFlinger owns it — so the only
end-of-use signal is the previous-release fence of the transaction that replaced the buffer,
delivered to the `ASurfaceTransaction_setOnComplete` callback. That callback is the entire
source. It does not run:

```
sf fence: done=1 +1/10s watch=0 noctl=0 nofence=1 noprev=0 dupfail=0
```

One completion in ~80 s of routing at 175 presents/s — and on that one, `previous_release`
returned `-1` (`nofence`). The control lookup succeeded (`noctl=0`), so this is not the
"stats name no surface control" branch and not a missing symbol: SurfaceFlinger is simply
not delivering completions for these transactions, and had no fence to give for the one it
did deliver. `HOLD_PERIOD_NS` is consequently 0, which is also why the hold distribution has
never had a sample to bucket.

**What this invalidates.** §7.5's rule — "the daemon's `BufferReleased`, keyed on the ticket,
is the only thing that frees the slot" — is not in force. The mechanism it names has no
source on this route. Two consequences follow:

1. **The guest's frame rate is set by `release_note_limit_ns()`,** a bound intended as a
   safety net for a missing note. Every acquire polls the channel until it expires.
2. **The power figure in §9.6 is not a saving.** 1.8 W was measured at 171 fps against
   8.6 W at 357 fps. Roughly half of that drop is fewer frames, not cheaper frames. The
   honest per-thread split is the one that isolates the route (gamescope 5.45 pp → 0.20 pp);
   the wall-power claim needs a matched-rate run and there has not been one.

#### 9.7.1 The completion path is alive; the freeze is in the accounting

The first reading of §9.7 was wrong on two counts, both found by instrumenting
rather than reasoning:

- **`sf fence: done=1` did not mean "one completion ever".** The line was gated on
  `now - last >= 10 s` and printed **exactly once per session** — the same single
  line `sf hold` produces — so a working path and a dead one looked identical. Re-gated
  on a call count, and with the arm site counted too, the same session reads
  `armed=6 done=5` two seconds in: **SurfaceFlinger does call back.** The looper
  hypothesis this cost a device cycle chasing was wrong as well, and the NDK header
  says so plainly — *"the transaction completed callback can be invoked on any
  thread"* — so `setOnComplete` never depended on the applying thread having a looper.
  (A looper is still attached per publishing thread; it is just not the mechanism.)

- **The route stops accounting for its frames.** Sampled over 60 s on a live direct
  session, with the panel visibly animating:

  ```
  T0   acquires=73772 direct=73766 notes=936 rnotes=1053 park_timeouts=72828
  T+30 acquires=78886 direct=78880 notes=936 rnotes=1053 park_timeouts=77942
  T+60 acquires=83998 direct=83992 notes=936 rnotes=1053 park_timeouts=83054
  ```

  `direct` and `park_timeouts` advance together at **170/s** — every present request
  ends in a park timeout — while `notes` and `rnotes` are **frozen at their
  two-second values**. The daemon sent no release note after the first ~320
  publishes, and the shim has been freeing every slot on `release_note_limit_ns()`
  ever since.

  `published=321` in the census is not a frozen counter: it is the last value the
  **supersede log** printed, and that line is rate-limited on `superseded`, which
  stops growing when the coalescer publishes every frame. So the numbers that would
  have shown publishing continuing were only ever printed when publishing *stopped*
  being every-frame. That is the measurement bug that hid this.

**What this means for the route's status.** §9.6's "the route works end to end" is
true of *reachability* and of the scan-out path — gamescope commits 4 frames and stops,
the guest's buffer reaches the panel, the picture is correct — but it is not true of
*recycling*. The route presently runs at 170 fps because a timeout releases each slot,
not because the panel did. Nothing about that is visible from the panel, and it is the
one number that decides whether the route is cheaper than compositing.

#### 9.7.2 The acceptor was alive all along; its name was not

The first version of this section said `gndrm-scanout` was missing from
`/proc/<pid>/task`. That was wrong, and wrong in the way that matters: the thread
**was renamed**. The acceptor logs its own tid at start-up (`scan-out acceptor up:
tid=7114`); `/proc/<pid>/task/7114` exists, sleeps in `poll`, and burns no CPU —
under the name `Thread-56`. A census that looks for a name answers a different
question than the one being asked, and "absent thread" was a conclusion drawn from
a string that no longer existed.

So the acceptor runs, polls, and reads. The defect is what it read.

#### 9.7.3 A present request on a retired connection is dropped

`drain_retired` reads the connections that lost the allocator role but kept a push
subscription. It handled `FrameAcquired`, `PresentMark` and `ScanoutAllocReq` — and
had **no branch for `PresentRequest`**. A frame type nobody decodes falls through to
`true`, which means "keep this connection", so the frame is discarded with no reply,
no counter and no log.

That is the whole defect, and it was measured on a live session:

```
scan-out acceptor up: tid=7114
scan-out channel connected (fd=326)
... 8 supersedes in 9 s, all outcome=superseded ...
direct: superseded ticket=1040 ino=21625 (published=317 superseded=720)   <- last publish

T0    acquires=19266 direct=19261 fallback=0 notes=950 park_timeouts=18309
T+20  acquires=22674 direct=22669 fallback=0 notes=950 park_timeouts=21717
```

The acceptor serves ~321 frames, the start-up supersede churn moves the guest's
*presenting* connection to the retired list, and from then on every `PresentRequest`
is read and thrown away. `fallback=0` and `direct` climbing at 170/s prove the shim's
`sendmsg` succeeds — the writes land in a socket buffer nothing drains, which is why
"the channel is alive" and "the frames are published" are different questions.

Each symptom follows from that one line: no publish → no `release_frame` and no fence
watcher → `notes` frozen → every slot parks until `release_note_limit_ns()` → the guest
is paced at 170/s by a timer → and the panel keeps the last of the 321 frames, which is
the still image the user sees. **`dumpsys SurfaceFlinger --latency` agrees**: the scanout
layer's newest latch is 961 s older than the session, with two samples 3 s apart identical.

**Going for the obvious remedy costs the whole route, and that is measured.** The alloc
branch's rule — close a connection you cannot serve — was tried first. It cures the freeze,
because the shim falls back to the wl commit for every frame and the panel comes back to
life, but it kills the direct route outright:

```
acquires=28319 commits=27250 direct=1063 direct_fb=27249 fallback=0 park_timeouts=262
```

`direct_fb` is the *fallback* counter: 27 249 present requests were attempted and every one
was refused, so every frame went to the compositor. The shim does **not** reconnect on a
send failure — it degrades to the composited path and stays there. A remedy that trades the
freeze for the route is not a remedy.

The presenter is session state, not per-connection state — `serve_scanout` and
`drain_retired` publish through the same `AscState` and the same pool — so the correct
answer is to **serve** the frame where it arrives. Closing is right for an `ScanoutAllocReq`
(the pool does belong to the served connection) and wrong for a `PresentRequest`.

**The fix, and what it does not settle.** Present requests on a retired connection are
now closed instead of dropped (`asc.rs`, `drain_retired`), so a superseded presenting
channel re-establishes itself within one frame. That addresses the freeze and the
timeout pacing, which came from the same line.

It does **not** address the start-up churn that produced a retired presenter in the
first place: nine connections superseded each other in the first nine seconds of that
session. Two clients — the guest's ICD and gamescope's own interposer — legitimately
open this channel, and `accept_newest` gives the allocator role to whichever connected
last. A presenting client that loses that race reconnects, which works but costs a
round trip per loss. Whether the allocator role should follow the *presenting* client
rather than the newest connection is the design question this revealed, and it is open.

### 9.8 The judder: publishing was period-anchored, not grid-anchored

With the route carrying every frame (§9.7.3) the panel still took **94.8 of 120
latches/s**, with 27 % of intervals doubled to 16.5 ms. Publishing was coalesced to
one per period, but *which* instant inside the period was decided by
`on_published(now, period)` — `next_latch_ns = now + period`, anchored on the last
publish. A publish that lands late therefore drags every later publish with it, and
the pace has no way back to the panel's own phase.

**Fix 1 — anchor on the latch grid.** `pace::gate(now, period, spacing, grid)` takes
the grid `gndrm_daemon::vblank::display_grid` already measures and returns the next
latch less a lead. Publishes are placed relative to the panel instead of relative to
the previous publish, so lateness is corrected by the next gate instead of inherited.
The gate is clamped to `(now, now + period]` so a stale or disagreeing grid can never
stall publishing — a frozen panel is the worst thing this module could do.

**Fix 2 — the lead has to clear the request spacing.** The pace is *request-driven*:
it publishes on the first request at or after the gate, not on a timer, so a publish
lands anywhere in `[gate, gate + spacing]`. With a fixed half-period lead (4.13 ms)
against a measured 4.2 ms request spacing, that window straddles the latch and the
publishes spread over the whole period instead of clustering before the latch:

```
to-latch [<1ms:740 1-2:668 2-4:1467 4-6:1526 >6:1599]   -> 35.6% inside the window
```

So the lead is `clamp(spacing + 1 ms, 1 ms, period - period/6)`, with `spacing` an
EWMA of the request interval measured in the presenter.

**Measured, same scene, three builds:**

| | doubled latch intervals | panel latches/s |
|---|---|---|
| period-anchored (run 23) | 27.0 % | 94.8 |
| grid-anchored, fixed lead (run 24) | 24.8 % | — |
| grid-anchored, spacing lead (run 26) | **15.9 %** | **105.3** |

Park timeouts fell with it: 24 % of acquires → **8.7 %** (1736 of 13 062 → 3449 of
17 764 across the two runs' durations). Every present is still answered by a note.

**What is left, stated as a number rather than a hope.** 15.9 % doubled is still
visible. Two components are known:

- **A floor of ~4 %** that no phase work can remove: 115 publishes/s into a 120 Hz
  panel means ~5 latches per second have nothing new to show.
- **The grid source is `choreographer-deadline`, not the latch.** The anchor is
  Choreographer's *deadline*, which sits ahead of the panel's latch, so a "lead" into
  that grid is not a lead into the latch. The `to-latch` buckets are therefore
  measured against the deadline too, which is why the 35 % in-window figure does not
  match the 16 % doubled — the instrument's frame of reference is off by an unknown
  part of a period. The right next step is a **lead sweep** against the panel's own
  latch record (`dumpsys SurfaceFlinger --latency`), which is the only clock in the
  system known to be the panel's.

### 9.9 The lead sweep: two instrument bugs, a moving band, and what survived

§9.8 left the remaining doubling unexplained and guessed at the grid's source. Finding
the rest needed the *panel's* clock, so the sweep was built. Four things came out of it,
and the last two are corrections of the first two.

**Instrument bug 1: `--latency` is a rolling buffer, not a log.** It returns the last 127
latches — about 1.2 s at 105/s. Sampling it four times inside that window re-reads the
same latches with an arbitrary overlap, so the first sweep was noise: 2 ms scored better
than 3 ms and 4 ms worse than both, with no pattern. Fixed by accumulating **unique
timestamps** across many samples into one stream, and clearing per arm.

**Instrument bug 2: one row per buffer is a sentinel.** Exactly one row is the frame still
pending, and SurfaceFlinger writes `INT64_MAX` in its present column. One such row adds a
292-year "interval": every span-derived number read `0.0/s`. Fixed by rejecting anything
`>= 2^62`.

With both fixed, arms reproduced within a session (one lead three times: 0.0 %, 0.0 %,
0.0 %, n≈1150 each), and a first sweep produced a clean-looking picture:

```text
lead     1000us  2000us  3000us  4000us  5000us  6000us  7000us
dbl(s1)   0.0%    0.0%    3.7%   17.3%    0.2%    0.0%    0.0%
```

**Correction 1: the bad region is not fixed — it moves between sessions.** The next
session measured `period / 8` (1.03 ms), the same lead that had been 0.0 %, at **21.0 %**;
and 5.2 ms / 5.8 ms stayed clean in both:

```text
lead     1033us  5200us  5786us  1033us
dbl(s2)   21.0%    3.3%    1.5%   17.7%
```

So a rule built on avoiding a *fixed* band is worthless, and the `period / 8` default
committed on session 1's evidence was wrong. It follows from the grid's anchor being a
Choreographer **deadline** rather than the panel's latch: the offset between them changes,
and a lead that only just precedes the anchor lands on the wrong side of the latch once it
does.

**Correction 2: what is stable is publishing early.** 5-7 ms of an 8.27 ms period was clean
in *both* sessions, because a long lead means the frame is queued before the vsync whatever
the anchor error is. The default is now **70 % of a period** (5.8 ms at 120 Hz, 11.7 ms at
60 Hz).

Two costs that argued against a long lead are measured and absent:

- *Latency.* `present - posted` read 13.2-15.1 ms across every arm — including two arms of
  the same lead (13.6 and 15.1) — so the spread is noise, not signal.
- *Staleness.* The pace publishes the newest frame at the gate, so a frame that waits is
  never the stale one.

A third claim, withdrawn earlier and still withdrawn: that the lead must exceed the request
spacing because the pace publishes on the first request after the gate. 1 ms of lead with a
5.4 ms spacing reads 0.0 % in session 1. The spacing is not consulted.

**Verified on the shipped rule.** The 70 % default was then measured on device against the
panel's own latch record, two arms of each, interleaved, with the override cleared so the
build's own rule was what ran:

```text
lead        doubled   cadence     arm
default        0.0%   121.1/s     s3-a      (5.79 ms at an 8.27 ms period)
4.0 ms        24.7%    97.1/s     s3-b      (the moving band, still there)
default        0.0%   121.1/s     s3-c
4.0 ms        23.7%    97.8/s     s3-d
```

Every panel latch gets a frame the rule can serve, at the panel's own 121/s, and the band
this replaced costs a quarter of them.

**The instrument needed a third correction to say that honestly.** An `adb shell` round trip
over Wi-Fi costs ~5 s while the layer's buffer holds only ~1.05 s of latches, so consecutive
samples do not overlap — the gaps *between* them are latches nobody saw, and treating them as
intervals reported a "panel cadence" of 30/s for a panel running at 122/s. Statistics are now
computed over contiguous runs only, with the unseen gaps counted separately. Any earlier
figure that came from a multi-second gap is suspect for the same reason, including this
section's own session-2 columns.

**Not claimed: the mechanism.** Nothing here explains why any particular lead loses a vsync.
The band's motion says the explanation is the deadline-vs-latch offset (§13.4), and the
measurement that would settle it is the anchor compared against `--latency`'s present column
directly — which would also let the lead be *derived* rather than swept.

### 9.10 E5, run: the route's payoff is the composite, not the smoothness

**The control needed no second APK.** E5 asked for a `FORCE_ROUTE_COMPOSITED` build. A cheaper
control exists and is better matched: engagement requires the guest's pixmap to be a pool
buffer, and `GNDRM_SCANOUT_LINEAR_ONLY` in the container's `envVars` is what makes Xwayland's
pixmap linear — hence pool-ownable. Remove that one word and restart, and the census reads
`dr=composited direct=0 commits=N` with **the same binary, the same ICD, the same daemon**. No
build, no second APK, nothing to differ but the route.

What that control confounds, stated rather than buried: dropping the flag also restored the
guest's compressed (UBWC) pixmap, so any delta contains *both* "no composite" and "linear
instead of UBWC". This measurement cannot separate them. §9.12 narrows what that confound is
— the direct arm gave up nothing, the composited arm simply held a compressed pixmap — and
removes the flag, so this control no longer exists; a later A/B needs the build after all.

**The first attempt was thrown away, because the arms were not matched.** Uncapped title
screen, 60 s per arm, all three plausible numbers:

```text
arm           app+gamescope CPU    guest presents
direct            1.65 pp of 8        245/s
composited        3.61 pp of 8        355/s
direct again      1.70 pp of 8        245/s
```

A 1.96 pp difference that reads as a win — and it is not one. The direct arm presents **31 %
fewer frames**, because its slots are handed out by the panel and the guest parks for them. E5's
own rule applies: *a route that is cheaper because it shows fewer frames is not cheaper.* The
number is discarded, and the reason is recorded here so it does not get quoted.

**`app.gamenative`'s total CPU was never a usable signal either.** Its two largest threads are
`PrefDataStore` (0.7–1.3 pp of 8 across arms) and `HeapTaskDaemon` (0.2–0.4), neither of which
touches the display path, and the process total moved from 1.6 to 8.6 pp between arms *of the
same configuration*. Only `gamescope` — a process that does nothing but display — is clean, and
it is reported on its own below.

**The matched run: a 120 cap, so both arms present at the panel's rate.**

```text
                          direct        composited
gamescope CPU           0.06 pp of 8    1.89 pp of 8
GPU busy (mean of 60 s) 25.9 / 26.9 %   40.0 / 42.9 %
guest presents          120.9/s         121.1/s
```

Two arms in each condition, interleaved, same menu, same save, `fpsLimiterTarget=120`. So at the
panel's own rate: **the composite pass costs 1.83 pp of eight cores and 15 points of GPU busy.**
That is what the direct route buys, and it is a GPU result more than a CPU one.

**Smoothness is a tie, and that corrects the earlier framing.** `--latency` over the same two
arms: direct 0.0 % doubled latches at 121.0/s, composited **0.1 %** at 120.8/s. The composited
path is not juddery. §9.8's judder was the direct path's own publishing bug — period-anchored
instead of grid-anchored — and until now the composited path had never been measured against the
panel's clock at all. The route's justification is GPU work and gamescope CPU, not smoothness.

**And the cap changed the direct arm's own behaviour, which is left open:**

```text
                      125 presents/s (uncapped)   121 presents/s (capped)
park_timeouts         3 % of acquires            99.9 % of acquires
notes received        121/s                      ~1 per 50 s
doubled latches       0.0 %                      2.5 %
```

At 1:1 the guest and the pace run at the same rate, so every present waits a full two-period
park and then times out instead of being woken by a release; at 2:1 the slots are there when the
present arrives. Why 1:1 should be *worse* than 2:1 for both CPU and lateness is open question
5 — it matters, because 1:1 is the configuration a capped product actually ships.

**Not claimed: watts.** The device was on the charger throughout, so `current_now` was charge
current, not draw, and `power_now` is not a usable figure on this platform. §10's warning stands:
a 9-point CPU change here did not move a watt meter. A 15-point GPU-busy change is a better
candidate and is **untested** — it needs an unplugged run, and until then this section reports
CPU and GPU-busy points only.

**Instrument, so the numbers can be re-derived:** CPU is `utime+stime` from `/proc/<pid>/stat`
over 60 s, summed per process, with `CLK_TCK=100` (`getconf CLK_TCK`) and 8 cores (`nproc`)
both checked on the device; GPU is the mean of one `gpu_busy_percentage` sample per second taken
by a single on-device loop, because an `adb shell` round trip over Wi-Fi is ~5 s and does not
belong inside a 1 Hz sampler. `gpubusy` is **not** monotonic on this SoC — one 60 s window
returned a delta of `14906/-7195`, i.e. −207 % — so the cumulative pair cannot be used.

### 9.11 At 1:1 the release notes were written to a socket nobody read

§9.10 left one thing open: capped at the panel's rate, the direct route parks every frame
and times out. Three counters added to the existing `sf fence` line answered it in one
session, and the answer was not the coalescer.

**Defect 1 — the notes were read by nobody, so the daemon dropped 95 % of them.**
`poll_notes()` was called from exactly two places: `on_buffer_release` (the composited
route's per-frame reader, which never fires on the direct route because there is no
`wl_buffer`) and the acquire loop's *no-free-slot* path. At 1:1 `slot_waits=0` — the guest
never waits for a slot — so neither reader ran. The daemon then found the socket full and
counted the loss:

```text
push=[sent:301 eagain:5166 nosink:6 dead:0]     shim: rnotes=0  park_timeouts=3621
```

Fixed twice over, because one fix alone would have been fragile: `poll_notes` now **drains**
up to eight pushes per call instead of sampling one (a state push repeats, a release note
does not), and the direct present path calls it once per frame, immediately before parking —
the only per-frame event that exists on that route.

**Defect 2 — a completion with no release fence produced no note at all.** `SurfaceFlinger`
reports a release fence only while the replaced buffer is still in use; when it reports
none, the buffer is free *now*. That case was counted (`nofence`) and otherwise ignored, so
the park waited out its deadline for a buffer that was already free. It now emits the note
with `RELEASE_UNWATCHED`.

**Result, same 1:1 session, 40 s window:**

```text
            before          after
rnotes      0               4844   (== acquires, exactly 1:1)
eagain      5166            0
nofence     1499 of 9599    3 of 8999
notes       0               1723   (36 % of acquires)
parks       99.9 %          64 %
```

**The remaining defect is pairing, not transport, and it is now named.** 4 844 notes arrive
per 4 844 presents and only 1 723 free a slot: `reldrop=[stale:594 predates:5257]`. A note
carries the ticket of the frame it *replaced*, and at 1:1 a slot is committed again within a
few periods — so by the time the note is read, the slot's own ticket has advanced past it and
`predates` rejects the note. The identity path (`take_released_ticket`) is exact and has no
such rule, which is why this only shows at the rate where the ring turns over fastest.
Fixing it needs the note keyed to the frame it *frees* rather than the frame it replaced, or
a park that keeps the ticket it parked on rather than re-reading it — the second is smaller
and is the next attempt.

**Also measured, and committed here: `FrameAcquired` is throttled to one report per 8 ms.**
The pair is cumulative, so a report carrying a delta of two says what two reports said, and
the app's frame ring is a running count. Verified: `acq_rep=[sent:3618 skipped:9]` — the
readers see the same totals with two orders of magnitude fewer sends than one per frame.
That is E6 step 6b.

### 9.12 The plane advertised a layout the pool could not allocate

`GNDRM_SCANOUT_LINEAR_ONLY` was load-bearing and nobody had asked what it was
actually compensating for. The answer, measured rather than reasoned, is that the
plane was making a promise it could not keep.

**The measurement.** `AHardwareBuffer_Desc` carries no modifier — only
(width, height, format, layers, usage) — so the layout gralloc chose is visible
only from the handle: `native_handle_t.data[0]` is the buffer, and a compressed
layout carries auxiliary (metadata) bytes a linear one does not. For a 4-byte
format the test is `fstat(fd0).st_size` against `width * height * 4`.
`tools/check-ahb-layout.c` does exactly that, with the pool's own usage set
(`ffi.rs`, `SCANOUT_POOL_USAGE`), on both geometries the product runs:

```text
layout  AHB format               fd0          tight        verdict
bgra    5  B8G8R8A8              8 294 400    8 294 400    linear
bgra    43 R10G10B10A2 (HDR)     8 294 400    8 294 400    linear
rgba    1  R8G8B8A8              8 355 840    8 294 400    +61 440 aux bytes
```

Same table at 1280x720 (+81 920). Three facts came out of it that no amount of
reading would have produced:

- **The format decides the layout, not the device and not the usage bits.** With
  format 5 every usage combination tried comes back tight, including
  `COMPOSER_OVERLAY`. With format 1, `COMPOSER_OVERLAY` is what adds the
  metadata; drop that bit and format 1 is tight too.
- **The pool allocates format 5 in a `bgra` session** (`scanout_layout()` defaults
  to `Bgra8888`, `served_ahb_format` passes the wire format through), which is why
  the daemon's own handle dump reads `size=8294400` — exactly `1920*1080*4`.
  So the pool was linear *before* any flag, and the flag never bought or cost
  bandwidth.
- **Every handle has two fds whether or not it is compressed** (fd1 = 28 672
  bytes in all cases), so `numFds` must never be the test — only the size
  comparison is.

**What that makes the flag.** Not a compression trade, and not an escape hatch:
it turned off an advertisement that was false. With `LINEAR + QCOM_COMPRESSED`
default, a `bgra` session's plane claimed it could scan out a compressed layout
while its pool could only ever hand out tight linear buffers, so a client that
picked the compressed entry allocated `3710976` for a `1280x720` pixmap — six
metadata pages the pool's `3686400` does not have. Teaching the length resolver
that shape does not help: the pool cannot *produce* those pages, so even a
successful match would hand back a shorter buffer than the client was promised.
That is the memory-corruption shape, which is why the shim-side padded-length
match was reverted rather than generalised.

**The derivation that replaces it.** Which modifier set is honest is a function of
the **`AHardwareBuffer` format the pool allocates**, so `modifiers_for(ahb_format)`
decides it — `LINEAR` alone for format 5 and 43, `LINEAR + QCOM_COMPRESSED` for
format 1 — and `refresh_session_blobs` derives that format from the session's
layout and HDR intent (§9.13 corrects both the key and the HDR ordering). No
environment variable, no forwarding through the app process, and a golden test pins
the pairing:

```text
the_advertised_modifiers_follow_what_the_pool_allocates   (gndrm-daemon --lib)
in_formats_blob_on_both_planes                            (golden, per layout)
```

The layout is settled before the blob exists: `gndrm-android` calls
`select_scanout_layout` in `nativeStart`, then spawns the server thread that
constructs `Device`.

**HDR was originally not consulted, and §9.13 removed that limitation.**
`hdr_output_enabled()` resolves on the first plane query, which is later than blob
creation — `start()` clears the cache and the launcher sets `GNDRM_HDR` after it
returns — so reading it at init would have cached this session's verdict from the
previous session's environment. The blob is now rebuilt when a client reads it
(`Device::refresh_session_blobs`), which is after the launcher's `setenv` and
before gamescope's first plane query, so the advertisement follows the session's
real intent and the over-advertisement below no longer happens. The rule it had to
respect still stands: advertising `LINEAR` alone where the pool *is* compressed is
the dangerous direction — the client allocates tight linear, the pool hands out a
compressed buffer of a different length, and that is wrong pixels rather than a
refusal.

**Two claims in this document are withdrawn.** §9.6.1's "session-wide trade, no
UBWC compression anywhere" is wrong — the pool's buffers are linear either way, and
the only buffer whose layout the flag ever decided is the client's pixmap. §9.10's
A/B confound is real but narrower: the composited arm differed by holding a
kernel-allocated compressed **pixmap**, not by having compression the direct arm
gave up. It also means the flag can no longer serve as that control at all — the
honest control is the `FORCE_ROUTE_COMPOSITED` build E5 originally asked for.

**Not claimed.** "Auxiliary bytes" is proof the buffer is not tight linear; it is
not proof of *which* modifier gralloc chose. `AHardwareBuffer` has no modifier
accessor, so `QCOM_COMPRESSED` is an inference from the vendor (Adreno/UBWC), and
the tool says so in its own output.

### 9.13 Portability: stop tabulating the device, measure it

The question that produced this section was "make DRM compatible with all kinds of
devices". The advertisement of §9.12 was keyed on the **session layout**, which is a
step removed from what gralloc actually decides on, and that produced one live bug
before any portability work started.

**The bug: the key was wrong, not merely narrow.** `served_ahb_format` returns
format 43 for *both* layouts when HDR output is on, so the pool's format is a
function of `(layout, hdr)` and not of `layout` alone:

```text
session     pool AHB format        measured layout   advertised (before)
bgra SDR    5  B8G8R8A8            linear            [linear]              ok
bgra HDR    43 R10G10B10A2         linear            [linear]              ok, wrong reason
rgba SDR    1  R8G8B8A8            UBWC              [linear, ubwc]        ok
rgba HDR    43 R10G10B10A2         linear            [linear, ubwc]        OVER-ADVERTISES
```

`scanout_pool_ahb_format(layout, hdr)` now names the format in one place, in
`gndrm-uapi`, and `gndrm-android`'s `AHARDWAREBUFFER_FORMAT_R10G10B10A2_UNORM`
is defined from it rather than repeating `0x2b`. `modifiers_for` takes the format,
so the HDR arm falls out of the rule instead of needing its own branch.

**Why a table was never going to be enough.** The chain is
`(format, usage, gralloc implementation) → layout`, and `AHardwareBuffer_Desc`
carries **no modifier field**: the pool cannot ask for a layout, it can only ask
for a format. Even the measured row we do have is unexplained — format 1 comes back
compressed while format 5 comes back tight under an identical usage set, and there
is no mechanism in hand for why. A correlation measured on one gralloc is a fast
path, not a law.

**What was built, in the order it was decided.**

1. **Key on the format.** `modifiers_for(ahb_format)`, and an unmeasured format gets
   `LINEAR` alone. A new device argues about formats, which is what gralloc keys on.
2. **The advertisement is rebuilt at read, not at construction.** The HDR intent is
   not knowable when `Device::new` runs (the app calls `nativeStart` from
   `SurfaceView.surfaceCreated`; the launcher sets `GNDRM_HDR` afterwards), so
   `ioctl_get_blob` rebuilds the two session-dependent blobs before answering. The
   EDID is rebuilt on the same path, because an SDR EDID on an HDR session is the
   same class of mistake.
3. **The session measures the pool instead of trusting the table.**
   `gndrm-android/src/probe.rs` allocates one throwaway buffer per candidate format
   at the session's scan-out geometry, before the server thread exists, and reports
   `PoolVerdict::{Linear, Compressed, Unsupported}`. One entry per distinct format.
   The probe reads **no environment** — asking `hdr_output_enabled` there would
   cache the previous session's answer, which is the trap §9.12 was written around.
   It goes through the same allocation path the pool uses, so its verdict describes
   what the pool will actually get.
4. **A measurement may narrow the table, never widen it.** "Measured tight" returns
   `LINEAR` alone: always safe, and exactly what a tight buffer is. "Measured
   compressed" leaves the table standing, because the only compressed modifier this
   stack can name is Qualcomm's — a device compressing in some other vendor's layout
   proves the table wrong without saying what to write instead.
5. **The allocation is forced linear.** The plane advertises LINEAR and the emulated
   DRM path tells gamescope the pool's dma-buf is linear (a `PRIME_FD_TO_HANDLE`
   here carries no modifier), so a compressed allocation would be pixels written in
   one layout and read in another. With no modifier field to ask with, the lever is
   usage: `allocate_ahb` retries with `SCANOUT_POOL_USAGE_NO_OVERLAY` when the first
   attempt was not a linear length. One extra allocation, only on a device where the
   first attempt failed, and the buffer is returned either way so a session degrades
   to the advertised truth rather than failing.
6. **The ten-bit format is withdrawn when the allocator refuses it.** Offering
   `XBGR2101010` makes gamescope scan out in it unconditionally, so a plane that
   advertises it where `R10G10B10A2` cannot be allocated would lose every scan-out
   for the whole run. `ten_bit_scanout()` gates both the format list and the EDID.

**A platform-attribution finding worth keeping.** `AHardwareBuffer_isSupported` is
`__INTRODUCED_IN(29)`, not 26 — it is absent from the API 26 and 28 NDK stubs and
appears at 30. The crate links at API 28, and a shared library's undefined symbols
are not checked at link time, so the first build **linked but would have failed to
`dlopen` on an API 28/29 device**. It is dlsym'd and optional now, like
`AHardwareBuffer_getNativeHandle`; absent, the probe allocates and finds out.

**What the session says about itself.** One ungated line, once per device, because
the container's `GNDRM_LOG_*` cannot reach the process the daemon runs in:

```text
gndrm-daemon: scan-out layout=bgra ahb=5 hdr=0 formats=5 measured=linear advertised=[linear]
```

plus one per probe:

```text
scan-out probe: fmt=5 1920x1080 len=8294400 tight=8294400 verdict=Linear
```

Supporting a new device is then "read the user's log" instead of "add another
guess".

**Tests.** `the_advertised_modifiers_follow_what_the_pool_allocates` (keyed on
format, including an unmeasured one), `the_pool_format_follows_hdr_not_just_the_layout`
(the over-advertisement, as a regression), `a_tight_measurement_narrows_the_advertisement_to_linear`,
`an_unsupported_ten_bit_pool_keeps_the_session_in_sdr`,
`reading_a_blob_rebuilds_it_for_the_hdr_intent_set_after_construction`,
`the_scan_out_line_prints_once_through_the_ungated_sink`, and in `scanout.rs`
`a_compressed_length_is_never_a_linear_one` (the measured lengths of §9.12, plus
one byte either side).

**Not claimed.** The probe distinguishes "linear" from "compressed"; it does not
name the modifier. On a non-Qualcomm device that compresses, the honest behaviour
is to make the pool allocate linearly (step 5) rather than to invent a number for
`IN_FORMATS`.

#### 9.13.1 Run: the probe agrees with the table, and the route still engages without the flag

Built as payload `20261210.1` (the archive renamed to match `GamescopePayload.VERSION`,
no repack — the payload embeds no version) and run on the Odin 3 against Hades II,
with `GNDRM_SCANOUT_LINEAR_ONLY` **removed from the container** — the flag that had
been load-bearing since §9.5. Every claim the section above makes is in this log,
in this order:

```text
15:30:13.676  gndrm-daemon: gndrm-daemon: scan-out layout bgra (rule: sdk=35 re=gles)
15:30:13.677  scan-out probe: fmt=5  1920x1080 len=8294400 tight=8294400 verdict=Linear
15:30:13.677  scan-out probe: fmt=43 1920x1080 len=8294400 tight=8294400 verdict=Linear
15:30:17.576  gndrm-daemon: scan-out layout=bgra ahb=5 hdr=0 formats=5 measured=linear advertised=[linear]
```

Four things to read out of that:

* **The probe ran before the first read, and on the session's real geometry** —
  `1920x1080`, the mode the connector advertises (`scanout_geometry`), not a
  placeholder. 3.9 s before the advertisement was consumed.
* **Both candidate formats were measured** even though the session is SDR, which is
  the deliberate choice: the HDR intent is not knowable at `nativeStart`, so
  measuring both is what lets a device that refuses the 10-bit format withdraw it
  before gamescope's first plane query.
* **`measured=linear` matched the compiled-in table**, so the probe agreed and the
  advertisement is unchanged from the derived answer. On this device the probe is
  a check, not a correction — which is the expected result and is exactly why the
  table was allowed to stay as the fallback.
* **`advertised=[linear]` for `ahb=5`** — the derived answer, with no env var.

The forced-linear retry from step 5 **did not fire** (`grep -c 'not linear under
COMPOSER_OVERLAY'` → 0), because the first attempt at format 5 is already tight.
The path exists for the device where it isn't.

**The route engages anyway.** This is the regression that mattered, since the
removed flag was what made Xwayland's pixmap linear in §9.5:

```text
direct: engaged (commit scanned out a buffer the guest presented, at crtc 1920x1080+(0,0))
gn-vkshim: scanout route: composited -> direct seq=1
```

and 90 s later, `dr=direct`, `acquires=95867`, `direct=95862`, `fallback=0` — every
present on the direct route. The flag was never the thing that made this work; the
advertisement was, and it now derives the same answer without being told.

**Picture.** A screenshot at the time of the run shows Hades II's menu with natural
skin and garment tones and legible text — no channel swap, no tiling. That is the
failure mode the whole section is arranged to prevent (a LINEAR advertisement over
a compressed buffer), so it is worth stating that it was checked rather than
inferred.

**Also noted, not fixed here:** the APK built for this run initially carried two
payloads, because `merge*Assets` in `build/intermediates` does not prune a payload
whose source was deleted. Harmless at runtime — `ARCHIVE` selects by name — but it
inflates the APK, and it means the asset directory is not the place to check which
payload an APK carries.

#### 9.13.2 Run: HDR, which the rebuild-at-read fix is what makes possible — and the route it costs

Same build, same title, container `hdrEnabled: true`, `GNDRM_SCANOUT_LINEAR_ONLY`
still absent. gamescope was started with `--hdr-enabled` (from `/proc/<pid>/cmdline`),
and the session reports:

```text
15:44:16.067  scan-out layout bgra (rule: sdk=35 re=gles)
15:44:16.068  scan-out probe: fmt=5  1920x1080 len=8294400 tight=8294400 verdict=Linear
15:44:16.068  scan-out probe: fmt=43 1920x1080 len=8294400 tight=8294400 verdict=Linear
15:44:18.740  scan-out layout=bgra ahb=43 hdr=1 formats=6 measured=linear advertised=[linear]
```

`ahb=43 hdr=1 formats=6` is the whole claim: the pool is allocating the 10-bit
format, the plane is offering six fourccs (the SDR set plus `XBGR2101010`), and the
advertisement is still LINEAR because format 43 measured tight.

**HDR reaches the display.** From `dumpsys SurfaceFlinger`, on the `gndrm-scanout`
layer:

```text
dataspace=BT2020_PQ (163971072)
RGBA_1010102                     (the buffer format, twice in the dump)
```

and the panel's own display processor logged
`ToneMappingCore::set_default_vals ... actual panel luma usage: 1`. A screenshot at
this point shows the menu with correct colour — no channel swap, no crushed
highlights — which is the failure the 10-bit format exists to avoid (§9.6.2's
`ABGR2101010` vs `ARGB2101010` mix-up produced a blue frame).

**This only works because the blob is rebuilt at read.** The blob used to be built
in `Device::new`, and `GNDRM_HDR` is set by the launcher *after* `nativeStart`
returns, while `hdr_output_enabled()` caches its first answer for the session. So
the plane's format list and the EDID were built from the **previous** session's HDR
intent: enabling HDR took effect one session late, and the first HDR session after
SDR ran 8-bit with an SDR EDID. `refresh_session_blobs` is not a tidiness fix; it is
what makes the feature work at all.

**And the direct route does not engage under HDR — but not for the reason first
written here.** Hades II's case looked structural:

```text
gn-vkshim: proxy swapchain: 1280x720 fmt 44 -> fourcc 0x34325241, 4 images;
           requested usage=0x12 ... tiling=LINEAR
gndrm-daemon: direct: not engaging — no guest-presented buffer on the plane
           (commit #43800 fb=4101 ino=28025 guest_inos=6+[27730,28048,28058,28061...] ...)
```

`fmt 44` is `VK_FORMAT_B8G8R8A8_UNORM`, so that title hands gamescope an 8-bit
source and gamescope must convert it into 10-bit BT2020/PQ — a shader, so the
scan-out buffer is gamescope's and never the guest's. **That much is a real limit
for that title: the direct route needs the guest's buffer to be what the plane
scans out.**

The first draft of this section then generalised it to "HDR and the route are
mutually exclusive in the common case", and that was wrong. **The Witcher 3, same
build, DX12 through vkd3d-proton, presents 10-bit natively:**

```text
proxy swapchain 1920x1080 fmt 64 -> fourcc 0x30334241, 3 images;
                presentMode=2 colorspace=1000104008 tiling=LINEAR
```

`fmt 64` is `VK_FORMAT_A2B10G10R10_UNORM_PACK32` → **`ABGR2101010`** (`AB30`),
and `colorspace=1000104008` is `VK_COLOR_SPACE_HDR10_ST2084_EXT`. A 10-bit guest
buffer, at the output's size, in the output's colourspace — exactly the case where
the route can carry HDR. It still never engaged (`commits=8180 direct=0`), and the
reason was ours:

```text
guest declares:  ABGR2101010 = "AB30" = 0x30334241
plane offers:    XBGR2101010 = "XB30" = 0x30334258   ← the only 10-bit entry
```

`AB30` was not in `PRIMARY_FORMATS_*_HDR`, so gamescope had no plane entry for the
guest's buffer and composited. The SDR path shows the same discriminator from the
other side — the guest declares `AR24`, `PRIMARY_FORMATS_BGRA_SDR` contains
`ARGB8888`, and the route engages. **Same inference rule both times; the fourcc
list was the whole difference.**

The old list admitted only `XBGR2101010`, on the correct reasoning that
`XRGB2101010` would exchange red and blue. That reasoning does not reach
`ABGR2101010`: it and `XBGR2101010` are the **same channel order** (R-low) and
differ only in whether the top two bits are alpha or undefined, so either is a
correct description of the pool's `R10G10B10A2` buffer — and a guest presenting a
swapchain may name it either way. Both R-low names are advertised now, and neither
B-low one ever is.

Two consequences the fix needed:

* `is_ten_bit_drm_format`, the dataspace gate in `asc.rs`, listed only `XR30` and
  `XB30`. It happened to be saved by its second clause (`served_ahb_format(...) ==
  R10G10B10A2`, true throughout an HDR session), but the predicate was wrong about
  which fourccs are 10-bit and is now correct for all four.
* `primary_formats_are_hdr_gated` asserted `hdr.len() == sdr.len() + 1`. It now
  asserts the appended slice is exactly the two R-low names, which is the property
  that matters, plus `the_hdr_formats_are_r_low_only` for the channel order.

**So the limit is per-title, not per-feature.** A title that renders 8-bit and
lets gamescope convert (Hades II) cannot go direct in HDR; a title that presents
10-bit HDR natively (The Witcher 3 under vkd3d-proton) can — once the plane
advertises the fourcc its swapchain uses. Which of the two a title is, is one log
line: `proxy swapchain … fmt NN -> fourcc 0x…`, matched against the plane's list.

#### 9.13.3 Run: HDR on the direct route

Same title, same build plus the two-fourcc fix, re-run with HDR on. The
advertisement moved from six formats to seven, and that was the entire difference:

```text
16:15:52.307  scan-out layout=bgra ahb=43 hdr=1 formats=7 measured=linear advertised=[linear]
16:16:41.309  direct: engaged (commit scanned out a buffer the guest presented,
                              at crtc 1920x1080+(0,0))
16:16:41.350  gn-vkshim: scanout route: composited -> direct seq=1
```

In-game, 40 s of steady state:

```text
acquires=7687  direct=7683  fallback=0  discarded=0  dr=direct  slot_waits=0
pace published=7708  superseded=1  pending=0
sf fence: armed=8400 done=8399 … push=[sent:13775 eagain:0 nosink:7 dead:0]
```

**`fallback=0` and `superseded=1`** are the two numbers that matter. Every present
reached the plane on the direct route, and — unlike the SDR 1:1 case in §9.11,
where the daemon superseded 63 960 times against 33 046 publishes — the daemon
published essentially every commit. The difference is the frame rate: this arm ran
under the 60 fps cap (`cap=60 gate=clock`, `commit_lat_us=19 151 µs`), so the guest
cannot outrun the panel and the three-deep pool never has to supersede.

**The HDR path survives the route.** SurfaceFlinger reports the scan-out layer at
`format: RGBA_1010102` with `dataspace=0x09c60000` (`BT2020_PQ`), and the published
buffer is still the pool's `AHardwareBuffer` (`layer: … AHardwareBuffer pid
[28994]`). A screenshot in-game is correct — natural sky, foliage and skin, no
channel exchange — which is the risk the `ABGR2101010` addition carried: it and
`XBGR2101010` are the same order, so advertising both must not let one be picked
for a buffer in the other's order. It did not.

**And the 1:1 pairing defect of §13.5 is visible here, at 21 %:**

```text
park_timeouts=1640 / 7687      reldrop=[stale:11 predates:1628 …]
```

`predates:1628` against `park_timeouts:1640` is the signature already diagnosed: the
note carries the ticket of the frame it replaced, the slot is re-committed before
the note is read, and `slot_just_freed` rejects it as predating the slot's current
ticket. So those parks run to their deadline instead of being woken. It costs
latency, not correctness — `fallback=0` and every frame is on the plane — and the
fix is the one §13.5 already names, not something this section changes.

**Not a performance claim.** This arm is 39 fps with the route carrying every frame,
against 35 fps composited in §9.13.2, both under `LIMIT GPU+HOT` at 95 % GPU and
91–96 °C. Different sessions and different scenes, so that is two observations, not
an A/B; the E5-matched cost of the composite remains the number to quote (§9.10).

#### 9.13.4 Ori, HDR on the title screen: the fourcc fix holds, and the filter was the other gate

Ori and the Will of the Wisps, HDR on, `-W 1920 -H 1080 -w 1280 -h 720` — so the
guest renders 1280×720 and the output is 1920×1080. It presents **`AB30`, the exact
fourcc §9.13.3 added**, and the plane now lists it:

```text
proxy swapchain 1280x720 fmt 64 -> fourcc 0x30334241     (ABGR2101010)
scan-out layout=bgra ahb=43 hdr=1 formats=7 measured=linear advertised=[linear]
```

HDR is live and reaches the panel — `dumpsys SurfaceFlinger` reports the scan-out
layer at `RGBA_1010102` with `dataspace BT2020_PQ (163971072)`, a title-screen
screenshot is correct, and the session runs at 59.4 fps under the 60 cap.

**At that point the route was still composited: `direct=0`, `dr=composited`, and
gamescope's own 1920×1080 buffer (the layer's `sourceCrop`) was what the plane
scanned out.** So the fourcc fix was necessary and not sufficient — there was a
second, independent gate. It was not the fourcc: the plane listed `AB30`, the session
said `formats=7`, and no commit was ever refused (`atomic: refused` → none).

The one variable that separates this session from the two that go direct:

```text
                        guest size   output      HDR   route
Hades II (SDR)          1280x720     1920x1080   off   direct
The Witcher 3 (HDR)     1920x1080    1920x1080   on    direct
Ori (HDR)               1280x720     1920x1080   on    composited
Hades II (HDR)          1280x720     1920x1080   on    composited (also 8-bit, §9.13.2)
```

**That reading was wrong, and the correction is the useful part.** It looked like
HDR × upscale was the failing cell, so this subsection named the 1:1 relaunch as the
test that would settle it. The actual cause was found for free when the filter was
changed on the device and the route engaged without a relaunch:

```text
18:19:41  gn-vkshim: scanout route: composited -> direct seq=1
          direct: publish grid=choreographer-deadline period=8259us lead=5781us
```

**The gate is the scaling filter, not HDR and not the upscale.** A shader filter
(`FSR`/`NIS`/`SGSR`/`NEAREST`/`PIXEL`) sets `bNeedsFullComposite` whenever scaling
actually happens — `needsScaling` at `steamcompmgr.cpp:3269` gates
`useFSRLayer0`/`useNISLayer0`/`useSGSRLayer0`, and `DRMBackend.cpp:4046-4077` turns
any of them, plus a non-`LINEAR` filter on a non-screen-size layer, into a composite.
The container had a filter set; setting it to `linear` removed the forced composite
and the plane took the guest's buffer. HDR was never involved — which is why the
Witcher 3 arm went direct at 1:1 (the filter was inert there) and misled the earlier
reading.

**HDR, upscale and the route all hold at once.** After the change:

```text
scan-out layer:  sourceCrop=[0 0 1280 720]  dataspace=BT2020_PQ (163971072)
                 displayFrame=[0 0 1080 1920]
```

The plane is scanning the guest's **1280×720 10-bit** buffer and SurfaceFlinger is
scaling it to 1080p — so the upscale moved from gamescope's composite shader to the
display compositor, with the HDR dataspace intact.

30 s of steady state:

```text
acquires 3030   direct 3030   fallback 0   discarded 0
slot_waits 0    park_timeouts 0    superseded 0
```

Every frame direct, and every counter that indicates trouble is zero — including the
1:1 pairing defect of §13.5, which does not appear at this frame rate.

**The cost of the composite, visible in the overlay with no instrument attached:**

```text
              composited (16:24)     direct (18:27)
FPS           59.4                   60.5
GPU           65 %                   55 %
GPU temp      61 °C                  49 °C
CPU / GPU clk 4.32 / 3.53 GHz        1.02 / 0.96 GHz
LIMIT         CAP                    --
```

Twelve degrees and 10 points of GPU on a **title screen**, and the clocks fell by
more than 4× because the GPU stopped being the bottleneck. That is not a matched
A/B — different moments, and the earlier one carried a cap-limited 59.4 — so it does
not replace §9.10's numbers. It does show the direction is large enough to see
without a harness, which is the one claim the matched measurement could not make
(it measured CPU and GPU-busy, not watts).

**What the fourcc fix still bought:** Ori presents `AB30` and would have composited
on format alone if the plane had not listed it, even with the filter off. The two
gates are independent, and both had to be open.

#### 9.13.5 Run: gameplay, HDR, upscaled, direct — and the GPU stops being the bottleneck

Same session, save loaded, in-world. 30 s of steady state:

```text
acquires 3636 (121.2/s guest presents)   direct 3636   fallback 0   discarded 0
slot_waits 0                             park_timeouts +1
plane: sourceCrop=[0 0 1280 720]  ->  displayFrame=[0 0 1080 1920]  dataspace=BT2020_PQ
```

Every guest present carried, nothing dropped, nothing refused. The guest presents at
121/s against the panel's 120 Hz while the cap publishes ~60/s, so the gate is
holding every other frame — which is the cap working, not a fault.

**The GPU figure is a 30-sample on-device 1 Hz mean, not a single overlay reading:**

```text
GPU busy   mean 53.5 %   min 50   max 57      (30 samples)
```

**And the clocks are at the floor.** The overlay reads `TUNE 1.02/0.96 GHz` in
gameplay, the same as on the menu, with `LIMIT --` and 49 °C. On the composited arm
of the same title the clocks sat at `4.32/3.53 GHz` with `LIMIT CAP` and 61 °C. So
the effect is not "the GPU does the same work faster" — with the composite gone the
GPU is not being pushed at all, and the DVFS governor has parked it near minimum
while still delivering 60.0 fps.

```text
                           GPU busy   GPU temp   clocks (CPU/GPU)   LIMIT   fps
composited, menu (16:24)   65 %       61 °C      4.32 / 3.53 GHz    CAP     59.4
direct, menu     (18:27)   55 %       49 °C      1.02 / 0.96 GHz    --      60.5
direct, gameplay (18:34)   53.5 %     49 °C      1.02 / 0.96 GHz    --      60.0
```

The composited row is a different moment, not a matched arm, so it does not replace
§9.10 — but the clock column is the part §9.10 could not see: a matched CPU/GPU-busy
measurement says nothing about whether the governor had to raise clocks to reach the
same frame rate, and here it demonstrably did not.

**The §13.5 pairing defect does not bite in gameplay.** One `park_timeout` in 3636
presents (0.03 %, against 21 % on the capped SDR arm of §9.13.3) and `slot_waits 0`.
The note and the park are far enough apart at a 60 fps publish rate that the slot's
ticket has not moved by the time `slot_just_freed` reads it. So the defect is real
but rate-dependent; it is a latency cost at 1:1 high-rate publishing, not a general
one. That narrows §13.5 rather than closing it.

**HDR survives gameplay, not just menus.** `sourceCrop=[0 0 1280 720]` with
`dataspace=BT2020_PQ` and `displayFrame=[0 0 1080 1920]` — the plane is scanning the
guest's 1280×720 10-bit buffer and SurfaceFlinger is scaling it to 1080p, in-world,
with the HUD and effects composited. A gameplay screenshot is correct: warm amber
lighting as the scene intends, readable HUD, no channel exchange, no tiling.

**Observed, not explained:** SurfaceFlinger logs
`gatherBufferInfo: Received unknown dataspace from gralloc` once per published
buffer (36 628 in this session against 38 830 guest submits). It is a warning about
the *gralloc handle's* dataspace field, which `AHardwareBuffer_allocate` leaves
unset because `AHardwareBuffer_Desc` has no dataspace field — our path declares the
dataspace on the transaction instead, and SF has it right (`BT2020_PQ` above). So it
reads as noise, but this session did not run an SDR arm to compare against, and it
is 36 k lines of log. Worth a look before it is called harmless.

### 9.14 E6 6c, done: the wait answers from the release, and the "pairing fix" was a no-op

E6's last step is "rewire the present wait onto the release ticket, verify, then delete
`PresentDone`". Starting it turned up two things: one of the plan's own prerequisites is
based on a wrong diagnosis, and a test in the shim had been blocking every workspace gate.

**The proposed pairing fix does nothing.** §13.5 said to have the park keep the ticket it
was made on instead of re-reading `(*s).ticket` in `slot_just_freed`. That read cannot see a
moved ticket:

* `slot_just_freed` returns early when `parked_ns == 0`, so it only looks at a slot that is
  *still parked*;
* it returns early again when `park_expired`, so the fallback arms only run for a live park;
* the only writer of `slot.ticket` is the present path (`proxy.rs:2656`), and a slot can only
  be presented after it is acquired, and `acquire_scan_identity` requires `!acquired &&
  (!in_flight || freed)` — a parked slot has `in_flight` set.

So while the ticket is read the slot is parked, nothing else can write it, and the value read
*is* the park's ticket. Adding a `park_ticket` field would store and load the same number.

**`predates` is not a defect either.** It is `take_released`'s fallback arm rejecting notes
for frames older than the one now parked — exactly what it is for. Its count scales with how
many notes are queued behind the matching one, which is why it is large at 1:1 (many notes,
burst drain of 8) and zero in the capped Ori session (`predates:0`, `park_timeouts` 1 in
3 636 presents). What genuinely remains at 1:1 is note **latency** against the park's 2–4
period bound, which shows up as `park_timeouts`, not as `predates`.

**What was actually built (6c step 1).** `slot_just_freed` now reports *why* a slot came back:

```rust
enum Freed { No, ByNote(u64), ByBound }
```

`ByNote` carries the note's `latch_ns`; `ByBound` is the park's deadline expiring with
nothing heard. `acquire_scan_identity` takes the slot's `wait_id` when it frees the slot and
answers the present wait **only** on `ByNote`, through the existing
`present::complete_on_release`. Two properties this buys:

* **The answer cannot be invented from a timer.** `ByBound` means the slot is reusable but
  nobody said the frame reached the panel; answering `vkWaitForPresentKHR` there would tell
  the guest yes because time passed.
* **The answer carries the panel's latch, not the moment the release was noticed.** That
  needed `ReleasedNote` to keep `latch_ns` — the daemon has always sent it
  (`BufferReleased.latch_ns`, taken from `latch_time(stats)`), and the shim used to drop it
  and keep only `at`. Without this the rewire would have reported every answered present a
  frame late, which is the one fact a presentation-timing query exists to get right.

The change is additive: `record_for` is first-answer-wins, so where the commit already
answers (every session measured so far) nothing moves, and `waitans` gains a `release`
answer only where nothing else would have answered.

**A test had been hanging the whole workspace gate.** `scanout::tests::a_present_request_carries_its_fence`
created a **blocking** eventfd, sent it over a socketpair, then `read` it — and nobody ever
wrote to it, so the read never returned. `cargo test --workspace` stalled there instead of
failing, which is why a four-hour-old `cargo test` process was found holding the cargo lock.
The test now writes one to the eventfd before dropping its own reference and asserts the
value arrives through the transferred descriptor, which is what the test claimed to check.
The shim's suite went from never finishing to **0.21 s, 141 tests**.

**Also fixed:** `apply_route` returned `false` when a note restated the route already in
force, and the test asserting the first note of a session is *adopted* could therefore never
pass. All three production callers ignore the return value; it now means "accepted", which is
what the test and the word mean.

**Step 2, verified on device (payload `20261210.4`).** Built and shipped through the
packager rather than the test-only push, because the deletion needs both sides in step: a new
shim against an old daemon would drop `PresentDone` frames into no decode arm. Ori, HDR,
1280×720 into 1080p, route direct:

```text
31 s:  acquires 1573   direct 1573   direct_fb 0   fallback 0   discarded 0
       slot_waits 0    park_timeouts 6
waitans=[n:2545 q:0 commit:3708 fb:0 grace:0 release:0 discard:0 unarmed:0
         timeout:0 nocommit:256 uncommitted:0]
plane: sourceCrop=[0 0 1280 720]  ->  displayFrame=[-1 0 1079 1920]  dataspace=BT2020_PQ
```

`grace:0` and `timeout:0` are the no-regression result the step asked for, and `commit`
answering every wait is why `release` stays 0: on the gamescope route
`present_wait_answer` answers at the commit for every mode, so the release path is a
fallback that this title never needs. **The rewire is therefore inert here and is meant to
be** — it exists so the wait does not depend on a message that is being deleted, not to
change which path answers.

**Step 3, done.** Deleting what the message owned, rather than only its send:

* the daemon's `PresentDone` queue, its eventfd, `PresentChannel`, `PRESENT_FD`,
  `PRESENT_AWARE`, `note_present_done`, and `ctx.present_id` — that field existed only to
  carry the id to the done note. `PresentMark`'s `id` stays on the wire (an older shim still
  sends it) and the daemon now ignores it.
* the shim's three `PresentDone` decode arms, `present::record`, and the `daemon` field of
  `waitans`. The field went rather than being left at 0: a counter whose producer no longer
  exists reads as "the message never arrives", which is a fault, when the truth is that
  nothing sends it.
* `CAP_PRESENT_ID` **stays**, with its doc corrected. It covered two messages, and only one
  is retired: the shim still sends `PresentMark` on the composited route, and the daemon uses
  the bit to know a connection's ticket sequence starts fresh. Removing it would have taken
  `reset_present_marks` with it.

The pollfd set lost its sixth fixed row, so retired connections start at index 5 instead of
6, and the subscribe branch keeps only the mark reset.

**Structural proof the message is gone:** `GNPD` appears **0** times in the daemon inside the
installed APK, and the built shim's suite is 141 tests green with `clippy -D warnings` clean
across the workspace.

---

### 9.15 Compression: the plane promises a layout, the ICD decides one

The route has been optimised for CPU wakeups and present pacing and has never asked for a
byte. A scan-out buffer is written by whoever renders into it and read by the display on
every frame, and that is the traffic every vendor's compression exists for. On this stack it
was also impossible by construction: the pool forced a linear allocation whenever gralloc
returned anything else.

**Why the table cannot simply grow.** A DRM modifier is not a family name, it is the vendor's
exact mode word. Arm's is `fourcc_mod_code(ARM, (type << 52) | mode)` and its AFBC `mode` is a
13-bit field — block size `16x16`/`32x8`/`64x4`/`32x8_64x4` plus `YTR`, `SPLIT`, `SPARSE`,
`CBR`, `TILED`, `SC`, `DB`, `BCH`, `USM` — so there is no "AFBC modifier" to copy: there are up
to 8 192, and which one a device uses is gralloc's decision. Samsung's and MediaTek's *are*
single numbers, which makes those two writable down and AFBC not. And nothing can read the
choice back: `AHardwareBuffer_Desc` has no modifier field, `AHardwareBuffer_describe` returns
a stride, and `vkGetAndroidHardwareBufferPropertiesANDROID` returns a format, an external
format and an allocation size. A per-vendor table is therefore not merely laborious — nothing
on the platform can confirm an entry is right, and a wrong entry produces wrong pixels rather
than a refusal, which is §9.12 again.

**So the layout is delegated instead of named.** The shim already holds an `AHardwareBuffer*`
for every pool buffer (`asc.rs` sends the handle; `ScanoutBuf.ahb` is the reference), and it
already had an import path that takes one — `create_ahb_backed`, which asks the driver
`vkGetAndroidHardwareBufferPropertiesANDROID` and lets it create the image. Whatever gralloc
produced is what the driver writes and what the panel reads. Nothing is named, so nothing can
be named wrongly, and the answer is vendor-neutral by construction rather than by table.

**What that costs, and what it needed.**

* **The route was chosen by failure, not by fact.** `try_create_image` tried the dma-buf route
  first and switched to the AHB one when that *failed*. A compressed buffer does not fail:
  the explicit-`LINEAR` create succeeds, describes a tiled allocation as tight rows, and the
  driver writes into it wrongly and silently. The route is now chosen by the buffer's
  measured layout, per buffer, before any create is attempted.
* **The measurement has to reach the shim.** The daemon is the process that allocated and
  measured; the shim is the process that has to act. `ScanoutAllocResp` gained one byte —
  `pool`, one of `SCANOUT_POOL_{UNKNOWN,LINEAR,COMPRESSED}` — encoded at offset 20 of the
  existing 24-byte reply, so no message changed length. A daemon that predates the field
  leaves it zero, and **zero means unknown rather than linear**: an unknown verdict licenses
  no new route, so an out-of-step pair behaves exactly as it did before.
* **The promise and the pool move together.** `allocate_ahb` no longer forces a linear
  allocation unconditionally. It keeps what gralloc gave only when
  `advertises_compressed(format)` is true — i.e. only when the plane's own modifier list names
  a compressed layout for that format. The two halves cannot disagree: an advertised LINEAR
  implies a linear pool (forced if need be), and an advertised UBWC implies a compressed one.
* **Only the vendor that owns the word may be named.** `modifiers_for` gained a second gate
  beside the measurement: `modifier_family()`. It is `Qualcomm` when `ro.hardware` says
  `qcom` (or `ro.board.platform` says `msm…`/`sm…`), and `Other` otherwise — including when
  neither property is set, so a new SoC family needs no entry here to be safe. On `Other` the
  plane advertises LINEAR alone and the pool forces a linear allocation, which is the
  conservative pair rather than a guess. The classification itself
  (`modifier_family_from_props`) is Android-free and unit-tested on the host; `gndrm-android`
  only reads the two properties.
* **A one-byte lie in the diagnostics had to be removed.** `slot_signature` maps a pool slot
  on the CPU and reads it row by row; on a compressed buffer that reads metadata as pixels and
  reports "every pixel is transparent", which is a false fault of exactly the kind §9.14 was
  deleted for. It now returns `None` and the trace prints `sig=n/a`, which is different from a
  signature of zero.

**Where the compression pays, and a correction to the first draft of this section.** The first
draft said the win was on the composited path only, because the direct route "scans out the
guest's own swapchain buffer, whose layout this stack does not choose". That is wrong, and
`slot_init_with_usage` is why: the guest's swapchain images are allocated *from the daemon's
pool* (`proxy.rs` calls the scan-out allocator for every slot), so the pool buffer the panel
scans out on the direct route **is** the guest's own frame. Compressing it compresses the
guest's writes and the panel's reads at once — the largest win available, on the route that
carries every frame. What the composited path adds is gamescope's render into its own flippable
images, which are pool buffers too.

**A second place the same hazard hides, found while wiring the arm up.** `slot_init_ahb`
existed but only ran when the dma-buf route had *failed*; the guest's slot path otherwise
created a `VK_IMAGE_TILING_LINEAR` external-dmabuf image over whatever the pool handed it. That
is the §9.12 failure again, one layer lower: the pool can now produce a compressed buffer, and
nothing on that path would have noticed. It now keys on the buffer's own layout —
`slot_init_ahb` was split into a wrapper and `slot_init_ahb_with`, so a caller holding an
allocation can take the AHB route without allocating a second one to find out.

**What was deliberately not added.** No AFBC mode table, no Samsung or MediaTek constant. Under
this design no code path needs to name them: the ICD imports the buffer and the driver knows
its own layout. Writing down a constant that nothing may produce would be vocabulary without a
producer, and a test would only pin our own arithmetic.

**The device arm, run — and what it says.** Payload `20261210.6`, Ori, 1280×720 into 1080p,
`GNDRM_SCANOUT_LAYOUT=rgba`, HDR off, so the pool's format is 1 and measures UBWC:

```text
scan-out probe: fmt=1 1920x1080 len=8355840 tight=8294400 verdict=Compressed
scan-out layout=rgba ahb=1 hdr=0 formats=3 vendor=qualcomm measured=compressed advertised=[linear ubwc]
asc: pool format 1 1920x1080 kept compressed (len=8355840); the plane advertises a compressed modifier for it
proxy slot: pool buffer ino=29971 is compressed; importing it as an AHardwareBuffer   (and 2 936 more)
picture: correct — no tiling, no channel swap, 60 fps
```

Every part of the mechanism works: the plane promises UBWC, the pool keeps the allocation it
was given, and the guest's slots import through the driver instead of being described as rows.

**And the route did not engage — but not for the reason the first reading gave.** The first
version of this section attributed the failure to compression, on the strength of an arm that
had `notes=0` and `guest_inos=0[]`. Both of those were artifacts of that one session, and the
control that was supposed to license the claim (layout back to `bgra`) changed *two* variables,
not one. The retraction, and the four-arm table that replaces it:

| pool layout | HDR | pool AHB format | plane formats | route |
|---|---|---|---|---|
| `bgra` | off | 5 (B8G8R8A8) | 5 | `direct: engaged`, 3833/3838 |
| `bgra` | on | 43 (R10G10B10A2) | 7 | `direct: engaged` (§9.13) |
| `rgba` | on | 43 (R10G10B10A2) | 5 | `direct: engaged`, **5036/5041**, `fallback=0` |
| `rgba` | off | **1 (R8G8B8A8)** | **3** | `direct: not engaging` on every commit |

The `rgba` pair is a true one-variable A/B: same container, same layout, same 1280×720 into
1080p, same filter, same payload, same code — only `hdrEnabled` flipped. It routes with the
10-bit pool format and does not with the 8-bit one, which is enough to kill the compression
theory: `rgba` + HDR is linear, uncompressed, and carries every frame.

That is as far as the evidence goes, and the boundary is worth stating precisely. In the failing
row **three things move together** — pool `AHardwareBuffer` format 1, a plane list of three
formats instead of five, and an 8-bit guest fourcc `AB24`. So the accurate claim is
"`AHardwareBuffer` format 1 under SDR does not route", not "eight-bit RGBA does not route" and
certainly not "the fourcc is unadvertised": `ABGR8888` **is** in that plane list and the guest
declares `AB24`, which is that entry, and gamescope composites anyway. Separating those three
needs an experiment on the plane side, not another log reading.

Two corrections to earlier statements in this thread, both measured rather than argued:

* **`notes=0` was not the mechanism.** Later `rgba` arms show `notes=5318` and
  `guest_inos=9+[37483,…]` — present traffic crossed normally. What did not happen is
  gamescope putting one of those guest buffers on the primary plane: the committed framebuffer
  stayed `fb=4101 ino=37447` for thousands of commits while the guest's own inodes were being
  imported (`ADDFB2 … ino=37503`, `37511`). Gamescope imported the frames and composited
  anyway.
* **The slot re-initialisation was the compressed arm only**, and it is a symptom of the
  compressed path, not of the route: it does not reproduce in the `rgba` SDR arm, which is
  linear and still does not route.

**Consequence beyond E7.** On a device whose pool format is 1 the direct route cannot engage in
SDR at all, and that is exactly the configuration `layout.rs` forces on Android 16 with a GLES
render engine (`SDK_GLES_BGRA_ABORT = 36` → `Rgba8888` → SDR pool format 1). So the rule that
exists to stop SurfaceFlinger aborting on `kBGRA_8888` also silently costs the route on those
devices whenever HDR is off. That is a bigger finding than the compressed arm and it is older
than E7; it wants its own step.

**The measured table behind that claim.** `tools/check-ahb-layout.c` at the pool's own usage set
(`0xb03`), and the usage sweep beside it:

```text
format     width x height   fd0 length   tight      verdict
1  R8G8B8A8   1920x1080     8 355 840    8 294 400  compressed
2  R8G8B8X8   1920x1080     8 355 840    8 294 400  compressed
5  B8G8R8A8   1920x1080     8 294 400    8 294 400  linear
5  B8G8R8A8   1920x1080     8 294 400    8 294 400  linear  (usage 0xb00, no COMPOSER_OVERLAY)
5  B8G8R8A8   1920x1080     8 294 400    8 294 400  linear  (usage 0x300, GPU only)
43 R10G10B10A2 1920x1080    8 294 400    8 294 400  linear  (HDR)
```

Format 5 is tight under **every** usage tried, so the arm cannot be reached by changing the pool's
usage set either — only formats 1 and 2 compress on this gralloc, and both are `rgba`/SDR only.

**A second vendor inverts the table, which is why the usage set cannot be a constant.** Measured
the same way on a MediaTek MT6899 / Mali-G720 device (API 36, GLES render engine), 1920×1080:

```text
format   usage   fd length   tight      verdict
5 B8G8R8A8 0xb03  8 294 400  8 294 400  linear
1 R8G8B8A8 0xb03  8 294 400  8 294 400  linear
1 R8G8B8A8 0x303  8 294 400  8 294 400  linear
1 R8G8B8A8 0x300  8 986 624  8 294 400  compressed  (+692 224 = AFBC superblock metadata)
43 R10G10B10A2 0xb03 8 294 400 8 294 400 linear
```

So on Adreno the pool's own usage set (`0xb03`) is what compresses format 1 and `0x300` is tight,
while on Mali `0xb03` is tight and `0x300` compresses. **No single `SCANOUT_POOL_USAGE` in that
sweep compresses on both**, which means E7's "keep what gralloc gives" cannot reuse one usage set
chosen for the modifier list alone.

**That sweep was missing a cell, and the missing cell is the useful one.** A later probe
(`gn-usage-matrix`, which sweeps single bits and reads the modifier back) found the set that
compresses on Mali **and keeps the overlay hint**:

```text
Mali-G720, MT6899, 1920x1080, format 1 (R8G8B8A8), gralloc sizes measured:
  usage 0xb03  CPU_READ_OFTEN | SAMPLED | COLOR_OUTPUT | OVERLAY   8 294 400  LINEAR
  usage 0xb02  CPU_READ_RARELY | SAMPLED | COLOR_OUTPUT | OVERLAY   8 294 400  LINEAR   ← what ships
  usage 0xb00  SAMPLED | COLOR_OUTPUT | OVERLAY                     8 486 912  COMPRESSED  (mod 0x…072)
  usage 0xa00  COLOR_OUTPUT | OVERLAY                              8 986 624  COMPRESSED  (mod 0x…351)
  usage 0x300  SAMPLED | COLOR_OUTPUT                              8 986 624  COMPRESSED  (mod 0x…351)
  usage 0x200  COLOR_OUTPUT alone                                  8 986 624  COMPRESSED  (mod 0x…351)
  usage 0x100  SAMPLED alone                                       8 294 400  LINEAR
  usage 0x800  OVERLAY alone                                       8 294 400  LINEAR
  usage 0x302  CPU_READ_RARELY | SAMPLED | COLOR_OUTPUT             8 294 400  LINEAR
```

Three rules fall out, and the first two are new:

* **`GPU_COLOR_OUTPUT` is necessary.** `0x100` and `0x800` are both linear; nothing compresses
  unless the buffer is a render target.
* **Any CPU-readable bit *suppresses* compression on Mali.** `0xb02` and `0xb03` differ from
  `0xb00` only in the `CPU_READ_*` field, and both are linear. This is the bit the pool carries
  **for the panel dump alone** — `AHardwareBuffer_lock` in `asc::content_sample` — and that whole
  path is already disabled unless `GNDRM_DUMP_DIR` is set.
* **`COMPOSER_OVERLAY` selects a different AFBC mode, not linear.** `0xb00` (overlay + sampled +
  color output) compresses into `0x08…0072` = `AFBC 32x8 | YTR | SPLIT | SPARSE` with **+192 512 B
  (2.3 %)**, while the overlay-less `0x300` gives `0x08…0351` = `AFBC 16x16 | YTR | SPARSE | TILED |
  SC` at **+692 224 B (8.3 %)**. The overlay hint is not what costs compression on Mali — the CPU
  read is — and the overlay-bearing mode is the **cheaper** of the two.

**The fix is a ladder, not a set, because the two vendors need opposite moves to force a tight
allocation.** `pool_usage_ladder` is, in order: `SAMP|COLOR|OVERLAY` (`0xb00`, the compressing set),
`SAMP|COLOR` (`0x300`, Adreno's linear-forcing lever), and `CPU_READ|SAMP|COLOR` (`0x303`, Mali's).
`asc::allocate_ahb` walks it, stopping at the first tight allocation, and keeps a compressed one only
when the plane names a compressed modifier for that format. The third rung is not decoration: with
`CPU_READ` dropped, rungs 1 *and* 2 both come back compressed on Mali, so without it the pool would
hold a compressed buffer while the plane advertised LINEAR — §9.12's mismatch, silently, on every
Mali session. Adding the CPU-read field back is the only remaining lever there.

Consequences worth stating plainly:

* **The pool is linear on Mali today because of a diagnostic flag.** `SCANOUT_POOL_USAGE` sets
  `CPU_READ`, and the daemon's own constant is `1 << 1` = `CPU_READ_RARELY` (2) while the NDK's
  `AHARDWAREBUFFER_USAGE_CPU_READ_OFTEN` is **3** — so the product allocates `0xb02` and every tool
  that links `<android/hardware_buffer.h>` allocates `0xb03`. Both are linear on Mali; the tables and
  the product were never the same set. Dropping the read bit when the dump is off would make the
  pool compressed on this device at 2.3 % overhead with no modifier table at all.
* **The platform *does* report the modifier on MediaTek.** `/vendor/lib64/hw/mapper.mediatek.so`
  exports `drm_modifier_from_handle(private_handle_t*)` and returns the exact word
  (`0x0800000000000072`, `0x0800000000000351`, and `0` for linear). This corrects §9.15's "nothing on
  the platform can confirm it is right" — on this SoC something can. The caveat is that it is a
  vendor-private symbol, not an NDK API, so using it makes the advertisement a measurement on
  devices that have it and a fallback elsewhere.

Two consequences worth stating while they are cheap:

* the MediaTek handle is **three descriptors** — a leading shared one that is not a dma-buf and has
  length 0, then the plane, then a 6 480-byte metadata fd. `asc.rs`'s `scanout_dmabuf_fd` already
  picks the plane by the largest-dmabuf rule (that is why the pool works there), but
  `tools/check-ahb-layout.c` read `data[0]` blindly and reported `SHORT` until it was given the
  same rule. A measurement tool that does not share the code's selection logic measures a different
  buffer than the code does.
* HDR is a *different* format (43) and is tight on both vendors, so E7's compression cannot ride on
  the HDR path on either device.

**A second SoC narrows the `rgba` claim to Adreno, and finds two route defects that belong to no
vendor.** Same payload (`20261210.6`), a MediaTek MT6899 / Mali-G720 on API 36 with the GLES render
engine, Nidhogg at 960×600 into a 1152×720 plane rect in a 1280×720 mode:

```text
scan-out layout rgba (rule: sdk=36 re=gles)
scan-out layout=rgba ahb=1 hdr=0 formats=3 vendor=other measured=linear advertised=[linear]
direct: engaged (commit scanned out a buffer the guest presented, at crtc 1152x720+(63,0))
direct: shim switched (first direct present ino=1714683)
direct: disengaged (commit ino=187119042 is not a buffer the guest presented — the
        compositor has its own pixels); one-way for the session
```

Two things follow.

* **The `rgba` blocker is Adreno's, not RGBA's.** On Mali the same 8-bit pool format engages the
  route and takes a real direct present. So the sentence above must be read as *"`AHardwareBuffer`
  format 1 on Adreno under SDR does not route"* — the earlier, broader phrasing was one device's
  behaviour generalised too far. It also shows the vendor gate working on a second vendor for the
  first time: `vendor=other` → `advertised=[linear]`, which is E7's portability half verified
  rather than argued.
* **The upscale rule reproduces.** 960×600 into a 1152×720 rect is a 1.2× scan-out, pillar-boxed,
  with the default filter — and the route engages, exactly as §9.13.4 says it must once the shader
  filter is out of the way.

**HDR works on the second vendor — and the note channel does not.** The same device, Ori with
`hdrEnabled: true`, 1280×720 into a 1280×720 plane rect:

```text
scan-out layout=rgba ahb=43 hdr=1 formats=5 vendor=other measured=linear advertised=[linear]
direct: engaged (commit scanned out a buffer the guest presented, at crtc 1280x720+(0,0))
direct: shim switched (first direct present ino=1718506)
SurfaceFlinger: dataspace=BT2020_PQ (163971072) hdr metadata types=1
47.4 fps, GPU 98 %  (GPU-bound)          ← "picture correct" was wrong, see §9.17
```

So HDR + 10-bit + the direct route is not an Adreno property either: `dr=direct`,
`direct=14506` of `14519` acquires, `commits=2` — the compositor ran twice in six minutes — and
the panel received BT2020/PQ with HDR metadata. That is the first non-Adreno HDR direct session
in this record.

**What is broken here is the release-note channel, and the sender says so.** From the daemon's
own push accounting, same session:

```text
sf fence: armed=36400 done=36399 | rel watch=36136 refused=6 report=36388
          push=[sent:45770 eagain:42848 nosink:0 dead:0] | pace published=15595 superseded=206
shim:     acquires=14519 direct=14506 commits=2 slot_waits=2479 park_timeouts=13206
          notes=1295 rnotes=14505 reldrop=[stale:12010 predates:1199 …]
          commit_lat_us=41037   notelag=[<33:128 <100:836 >100:331]
one-shot: proxy park timeout: slot ino=1718506 parked 93222 us ago; released=[1718494]
```

**`eagain:42848` of `88618` attempts (48 %) — every one dropped for a full socket** — and
`pushes.rs` is explicit that this is a loss, not a backlog ("the next note describes a different
frame"). On the Adreno device the same counter reads `eagain:0`. The consequences are exactly the
ones that counter was added to predict: 91 % of parks expire on the bound instead of on their
note, 17 % of acquires wait for a free slot (`slot_waits`, which is 0 on Adreno), commit latency
41 ms against ~8 ms, and 12 010 notes arrive too late to pair and are dropped as stale.

Frames still reach the panel — `direct=14506/14519`, `fallback=0` — so this is a slot-reuse and
pacing defect, not a route failure. It is also **the same defect as the 500 ms switch race** in
the Nidhogg run above: in both cases the shim's note reader is behind the daemon's writer, and in
both cases the first symptom was a deadline expiring rather than a message arriving. Fixing the
drain rate fixes both, and it is the highest-value item on this list.

**The comparison across vendors is not like-for-like and should not be read as one.** This device
is GPU-bound at 47 fps on a 120 Hz panel, while §9.13.5's Adreno session held 60. Per-frame phase
statistics move with the producer rate, so the 18.2 % lead-window figure here against Adreno's
35.6 % cannot be attributed to the vendor without a matched-rate arm.

**Two route defects this device exposed, neither of them vendor-specific:**

1. **The switch handshake loses a race with the shim's note reader.** Engage at `23:02:45.280`,
   abandon at `23:02:45.781` (`ROUTE_SWITCH_MAX_NS` = 500 ms, on the nose), and the shim applied
   `composited -> direct seq=1` at `23:02:45.785` — reading *both* the direct note and the
   abandoning composited note in one burst. So the shim consumed the verdict ~505 ms after it was
   published. `RouteState::timeout` then sets `spent`, so the session can never re-engage. A
   handshake that assumes the subscriber reads within half a second is a handshake that fails on a
   device where it does not; the lag is the thing to measure next, and the deadline is the thing
   that should tolerate it.
2. **One composite commit costs the session.** `a_foreign_commit_disengages_for_good` is deliberate
   — "a session that needed the compositor once will need it again" — and on this title that
   reasoning does not hold: gamescope alternates between scanning the guest's buffer out and
   compositing its own, so the first composite commit ends the route for the run. The rule is right
   for a session that *starts* composited and wrong for one that alternates, and telling those two
   apart needs a rate or a dwell, not a single observation.

Both are cheap next to E7's remaining work and both would convert whole sessions from composited to
direct on any vendor.

**Why the compressed arm still ships off.** The only pool format this device's gralloc
compresses is format 1, and format 1 under SDR is the one configuration that does not route.
Compression is therefore unreachable in any session that carries every frame, on this device,
today. `GNDRM_SCANOUT_COMPRESSED=1` keeps the arm buildable and measurable for the round that
fixes format 1 — and one switch in `modifiers_for` keeps the plane's promise and the pool's
contents in agreement whichever way it is set.

**What is not yet known**, stated so the next round does not start from scratch: why gamescope
composites with `AHardwareBuffer` format 1 on the primary plane when the same buffer as format
43 is scanned out. The daemon refuses nothing (`atomic: refused` does not appear), the plane
lists the guest's own fourcc (`ABGR8888`), `ADDFB2` accepts it with `mods=0x0`, and the picture
is correct. So it is not a refusal and not a pixel error: libliftoff declines the assignment
and gamescope falls back to its composite target. The instrument that would say why is dead —
`--debug-layers` only sets `g_bDebugLayers` in `main.cpp`, nothing in `DRMBackend.cpp` reads it,
and `liftoff_log_scope` is constructed with the default `LOG_INFO` ceiling so `LIFTOFF_DEBUG`
never prints. Raising that scope is the cheapest next step, and it is a gamescope patch, which
the two-PR rule makes its own round.

### 9.15.1 Three devices, two compression rules, and one driver that refuses BGRA

The usage sweep above was run on one device. Running it on three — Adreno 830 (Odin 3), Adreno 740
(Retroid Pocket Nova), Mali-G720 (MT6899) — separates the vendor rules, and a companion probe of
each Vulkan driver separates "gralloc compresses it" from "the guest can render into it".

**M1: the usage bit that matters is different per vendor, and it is a family trait.**

```text
format 1 (R8G8B8A8), 1920x1080, allocation length vs tight:

usage                              Adreno 830    Adreno 740    Mali-G720
0xb03 CPU_READ|SAMP|COLOR|OVERLAY  COMPRESSED    COMPRESSED    LINEAR
0xb02 CPU_READ_RARELY|SAMP|…       COMPRESSED    COMPRESSED    LINEAR   ← what ships
0xb00 SAMP|COLOR|OVERLAY           COMPRESSED    COMPRESSED    COMPRESSED
0x300 SAMP|COLOR                   LINEAR        LINEAR        COMPRESSED
0x200 COLOR alone                  LINEAR        LINEAR        COMPRESSED
0x100 SAMP alone                   LINEAR        LINEAR        LINEAR
0x800 OVERLAY alone                COMPRESSED    COMPRESSED    LINEAR
```

* **Adreno: `COMPOSER_OVERLAY` is the enabler** — `0x800` alone compresses, `0xb00` and `0xb03` both
  compress, and `0x200`/`0x300` (no overlay) are linear. Two SoCs two generations apart agree, so this
  is the family's rule, not one device's quirk.
* **Mali: `COMPOSER_OVERLAY` is irrelevant and any CPU-readable bit is fatal** — `0x800` is linear,
  `0x200`/`0x300` compress, and adding `CPU_READ_*` to a compressing set turns it linear.
* **`0xb00` compresses on all three.** That matters more than it looks: it means dropping the
  `CPU_READ` bit (which exists only for the panel dump, and only when `GNDRM_DUMP_DIR` is set) is
  safe on Adreno *and* enables compression on Mali. It is not a vendor-conditional change.
* **Compression is also geometry-dependent.** `0xb00` at 1080×2400 (stride 1088) came back **LINEAR**
  on both Adreno devices while the same set at 1920×1080 compressed. Whatever the alignment rule is,
  a session's pool can legitimately be linear at one geometry and compressed at another — which is
  why the plane must key on the *measured* verdict rather than on the usage set alone.

**M2: what the guest's own driver will accept.** A probe that asks
`vkGetPhysicalDeviceImageFormatProperties2` for a DMA-BUF image at a given modifier, with the pool's
`samples|color` usage, on the Mali-G720:

| format | advertised modifiers | ARM AFBC 32x8 | ARM AFBC 16x16 |
|---|---|---|---|
| `R8G8B8A8_UNORM` | 71 | **accepted** | **accepted** |
| `A2B10G10R10_UNORM_PACK32` | 65 | **accepted** | **accepted** |
| `B8G8R8A8_UNORM` | 7 | refused | refused |

The BGRA row is the surprise, and it is decisive for this device: its seven modifiers are all
`0x82…`, a family no DRM header names, and no AFBC word appears at all. **The Mali driver cannot put
AFBC on a `B8G8R8A8` image**, so the `bgra` pool layout can never be compressed there — the `rgba`
layout is not merely preferred on Mali, it is the only one with a compressed import path.

That inverts the obvious candidate for E7's gate. The `rgba`+SDR arm is the one that fails to route
on Adreno, and it is the only layout that refuses AFBC on Mali. The arm that satisfies everything at
once is **Mali + HDR (format 43)**: it compresses at `0xb00` (`0x08…0072`, +2.3 %), the driver
accepts both AFBC words for it, and HDR+direct is already proven on that device
(`direct=14506/14519`).

**Adreno's driver question is unresolved, and the probe that failed is instructive.** The platform
Adreno blob (830 and 740, measured through the *system* loader) advertises
`EXT_image_drm_format_modifier = 0` — but the guest does not use it: sessions run Turnip, whose
device-extension list sets `.EXT_image_drm_format_modifier = true` unconditionally
(`tu_device.cc:387`). Probing Turnip through `VK_ICD_FILENAMES` cannot work: that variable appears
**zero** times in `/system/lib64/libvulkan.so` (Android's loader ignores it, which is why the app
uses adrenotools), so the probe silently measured the blob again. The driver-side evidence for
Adreno therefore rests on the source line plus the E7 arm's own result — 2 937 AHB slot imports over
a compressed pool with a correct picture — and not on a direct query.

---

### 9.15.2 The four-arm session matrix, and why `bgra` has no compressed path

Four sessions were run in one fixed order, one device at a time, each with the
container as it stood (no edits): the point was to see what the *pool* measures and
what the plane therefore advertises on the configurations that actually ship.

| arm | device / GPU | title | HDR | pool | crtc rect | route | shim counters |
|---|---|---|---|---|---|---|---|
| 1 | Poco X7 Pro / Mali-G720 | Nidhogg | off | `rgba` ahb=1 | 1152x720+(63,0) | engaged, then disengaged | `acquires=3398 commits=3393 direct=4 dr=composited fallback=0` |
| 2 | Odin 3 / Adreno 830 | Ori | off | `bgra` ahb=5 | 1920x1080+(0,0) | direct throughout | `acquires=4523 commits=2 direct=4518 dr=direct fallback=0`, lead 38.9–41.3 % |
| 3 | Odin 3 / Adreno 830 | Witcher 3 | on | `bgra` ahb=43 | 1280x720+(0,0) | direct throughout | `acquires=4324 commits=3 direct=4320 dr=direct fallback=0`, lead 35.9–36.2 % |
| 4 | RP Nova / Adreno 740 | Dave the Diver | off | `bgra` ahb=5 | 1280x960+(0,0) | promoted, then abandoned | `acquires=12605 commits=12603 direct=0 dr=composited fallback=0` |

All four logged `measured=linear advertised=[linear]`, and all four pictures were
correct on a screencap (Nidhogg's brown cave and stick figures, Ori's sunset,
Witcher 3 in-game at Novigrad, Dave's reef menu) — so the advertisement matched the
pool in every arm, which is what the plane-probe design was for.

**Two route behaviours, one expected and one not.**

* Arm 1 is the *safety* clause firing correctly. Nidhogg presents 960x600 into a
  1280x720 output, so the plane rect is the pillarboxed 1152x720+(63,0) — a 1.2x
  scale, which gamescope can only produce by compositing. Two consecutive
  compositor commits follow, and the route leaves for the session. This is
  DESIGN's rule ("the filter and the direct route are exclusive only when
  upscaling actually happens") holding on hardware with a measured cause, not a
  defect.
* Arm 4 is the **500 ms switch race**, and this is its first hardware sighting with
  a matching screenshot: `direct: switch abandoned after 500 ms (the shim never
  presented); compositing for the rest of the session`. The daemon promoted on a
  guest-presented commit and withdrew the note 2.9 s later, before any direct
  present existed (`direct=0` for 12 605 commits). Dave had just re-created its
  swapchain and paused presenting through a load, so the window closed on a
  *cadence gap*, not on a refusal. A timer keyed to wall time cannot tell "the shim
  is not ready" from "the guest is loading", and the loss is one-way for the
  session — which is exactly what the earlier unit-test-only note predicted.

**The measurement that matters more than the route: format 5 never compresses on
Adreno, and format 43 does not either.** The per-arm probe line is the pool's own
verdict at the pool's own geometry:

```
arm 2  scan-out probe: fmt=5  1920x1080 len=8294400 tight=8294400 verdict=Linear
arm 3  scan-out probe: fmt=5  1280x720  len=3686400 tight=3686400 verdict=Linear
```

A standalone sweep on both Adreno devices at 1920x1080 says the same thing at every
usage, including the set that compresses for format 1:

```text
        usage      Adreno 830   Adreno 740   Mali-G720
fmt 1   0xb03      COMPRESSED   COMPRESSED   LINEAR
fmt 1   0xb02      COMPRESSED   COMPRESSED   LINEAR
fmt 1   0xb00      COMPRESSED   COMPRESSED   COMPRESSED
fmt 5   0xb03      LINEAR       LINEAR       LINEAR
fmt 5   0xb02      LINEAR       LINEAR       LINEAR
fmt 5   0xb00      LINEAR       LINEAR       COMPRESSED
fmt 43  0xb03      LINEAR       LINEAR       LINEAR
fmt 43  0xb00      LINEAR       LINEAR       COMPRESSED
```

* **On Adreno the compressible format is format 1 and only format 1.** `B8G8R8A8`
  (format 5) and the 10-bit format (43) come back tight at every usage the pool can
  ask for, on both an 830 and a 740. So the shipping `bgra` layout has **no
  compressed path on Adreno at all** — and neither does the HDR layout.
* **On Mali the reverse**: gralloc compresses format 5 at `0xb00` (+2.3 %), and the
  Mali driver refuses AFBC for `B8G8R8A8` (M2). So an AFBC word advertised for the
  `bgra` layout on Mali would describe a buffer the guest's own driver says it
  cannot import — the silent-corruption shape, not a refusal.
* The one cell where a compressed pool is both produced and importable is
  **Mali + format 1** at `0xb00`, which is `rgba` — the layout Adreno cannot scan
  out.

**Consequence for E7, stated as a ceiling.** "Advertise the measured modifier" has
no input on the shipping configuration: for `bgra` there is no compressed
allocation to measure on Adreno, and no importable one on Mali. The plane's
`[linear]` is not conservative, it is *correct for the buffer gralloc makes*. The
E7 gate cannot be met by changing the advertisement; it would need a different pool
format, and the only format both vendors can compress is the one Adreno cannot put
on the plane. So E7's mechanism stays unexercised on purpose, and the honest
statement is that **compression is unreachable for the layout that routes**, not
that the gate is waiting on a better modifier oracle.

**Payload confound, recorded because it limits the table.** Arms 1–4 all ran a
payload built before `51ae739` (the pool stopped taking the CPU-read field), so the
sessions allocated `0xb02`, not `0xb00`: arm 1's `measured=linear` is that build's
answer for `rgba` on Mali, and the MTK device is on `20261210.6` while the two
Adrenos are on `20261211.1`. The standalone sweep above covers `0xb00` explicitly,
which is why the format conclusions hold at the new usage, but **no session has yet
run with the ladder in place**. Arm 1 is the one worth repeating after a payload
carrying `51ae739`: it is the only arm where gralloc will produce a compressed
`rgba` pool.

---

### 9.15.3 Six arms on one payload: the ladder fires, and the 500 ms verdict is a late note read

The §9.15.2 matrix was run again, in the user's stated order, one device at a time
with every other device's `app.gamenative` confirmed stopped first, and all three
devices on payload `20261211.2` — the first payload carrying the usage ladder
(`51ae739`). Nothing else changed: same containers, same titles.

| # | device / GPU | title | HDR | pool | plane rect | fps cap | route | key counters |
|---|---|---|---|---|---|---|---|---|
| 1 | Poco X7 Pro / Mali-G720 | Nidhogg | off | `rgba` ahb=1 | 1152x720+(63,0) | 60 | composited | `direct=0/2792` |
| 2 | Odin 3 / Adreno 830 | Ori | off | `bgra` ahb=5 | 1920x1080+(0,0) | 60 | direct | `direct=3193/3198 fallback=0`, lead 36.1 % |
| 3 | Odin 3 / Adreno 830 | Witcher 3 | on | `bgra` ahb=43 | 1280x720+(0,0) | 60 | direct | `direct=4768/4772 fallback=0`, lead 36.6 % |
| 4 | Odin 3 / Adreno 830 | Hades II | off | `bgra` ahb=5 | 1920x1080+(0,0) | **off** | direct | `direct=21226/21228`, lead 36.4 %, 356 fps |
| 5 | RP Nova / Adreno 740 | Dave the Diver | off | `bgra` ahb=5 | 1280x960+(0,0) | off | composited | `direct=0/4697`, 59 fps after load |
| 6 | RP Nova / Adreno 740 | Hades II | off | `bgra` ahb=5 | 1280x960+(0,0) | 120 | direct | `published 9600`, lead 37.2 %, 119.8 fps |

All six: `measured=linear advertised=[linear]`, and every picture correct on a
screencap. Four of six carry the route. Both failures were the same verdict, and both
turn out to have been the same defect — see the drawn-frame fix below, which resolves
arm 1 as well as arm 5. `composited` in the route column means the switch
timed out and was not retried — the session is healthy and on the always-works path,
not a failure of the picture.

**The ladder is verified on hardware.** Arm 1 is the first session to print the
third rung:

```
gndrm-daemon: asc: pool format 1 1280x720 needed usage 0x303 (not 0xb00);
              the plane names no compressed modifier for it
scan-out probe: fmt=1 1280x720 len=3686400 tight=3686400 verdict=Linear
```

`0x303` is `pool_usage(true, false)` — the ladder walked past the compressing set
(`0xb00`) and past Adreno's lever (`0x300`, which compresses on Mali), and stopped
on the CPU-readable set that is tight there. The pool is `len=3686400` =
1280×720×4, i.e. exactly tight. So the guard works: **Mali can no longer end up
holding a compressed pool under a plane that says LINEAR.**

**But that is also the honest ceiling for this change.** The ladder descends
because `advertises_compressed` names only Qualcomm UBWC and Mali is
`ModifierFamily::Other`. Step 2 therefore changes nothing functional on Mali: the
pool that used to be allocated linear directly is now allocated linear after two
discarded attempts. Compression on Mali stays unreachable until the plane can name
an ARM AFBC word, which is the E7 remainder and not this change.

**The 500 ms verdict has a cause, and it is not the shim.** Arm 5's first screencap,
taken at the moment of the verdict, is Dave the Diver's load screen: black, a
pixel-art sprite, a nearly-full progress bar, `FPS 14.3`, `GPU 0%`. But the load
screen is only the trigger. The timestamps show what actually happened:

```
24.472  direct: engaged (commit scanned out a buffer the guest presented, at crtc 1280x960+(0,0))
25.920  release stall: 1 commit(s) await wl_buffer.release, none for 1454ms
26.920  wsi stall: no guest call for 2453ms last=acquire
27.250  (guest resumes drawing)
27.264  direct: switch abandoned after 500 ms (the shim never presented)
27.265  scanout route: composited -> direct seq=1
27.265  scanout route: direct -> composited seq=2
```

The note was published at 24.472 and **read at 27.265 — 2.8 s later, one millisecond
after the daemon had already given up.** Both notes then arrived in one read, and
`apply_route`'s seq ordering made `seq=2` (composited) win. The shim never refused the
route; it never heard about it in time. The session then ran composited throughout —
`direct=0` of 4697 commits — at 59 fps with a correct picture.

**Why the read was late: every `poll_notes` call site is on the frame path.** The
reader is reached from three places only — the direct present (`proxy.rs:2728`, which
cannot run before promotion, so it is circular), the acquire path when no slot is free
(`:3805`), and the wl release callback (`:9102`). The comment at the release callback
states the assumption: *"a push from the daemon is read here because a release is the
one event this shim sees on every frame."* A loading guest breaks exactly that —
`release stall … none for 1454ms`, then no releases at all — so no note reads.

So the defect is an **asymmetric clock**. The daemon measures how long the *shim* has
had to act from the moment it published. `rearm_switch` exists precisely to restart
that window and is called when a connection is handed the current note, but nothing
rearms it for a note sitting unread in a socket; `timeout()`'s `shim_waiting` check
covers "no subscriber", not "subscriber has not read".

**Fixed: the deadline now charges drawn frames.** Option 1 below is implemented —
`RouteState::timeout` charges each commit tick against a budget of
`ROUTE_SWITCH_MAX_NS` and a gap longer than `ROUTE_TICK_MAX_NS` (100 ms, a 10 fps
floor) charges nothing, so time in which the shim had no frame to act on is not
counted against it. A guest alternating stalls with drawing still expires after
500 ms of real drawing; a guest permanently below the floor never expires, which is
the intended trade because `Switching` publishes every commit exactly as `Composited`
does.

Verified on the Retroid Pocket Nova with the arm that failed, same container, payload
`20261211.2` before and `20261211.3` after:

```text
before (wall clock)                     after (drawn frames)
24.472 engaged                          16.881 engaged
25.920 release stall 1454 ms            18.333 release stall 1460 ms
26.920 wsi stall 2453 ms                19.334 wsi stall 2460 ms
27.264 switch abandoned                 19.607 composited -> direct
27.265 composited -> direct             19.610 shim switched
27.265 direct -> composited             (no abandonment)
direct = 0 / 4697                       direct = 16615 / 16619, fallback = 0
```

The stall is the same event to within 7 ms in both runs, so the A/B holds the cause
constant and changes only the deadline. Lead window 36.4–38.0 %, picture correct,
58 fps. `tests`: `a_stall_does_not_spend_the_attempt`,
`drawn_frames_alone_exhaust_the_budget`.

**Regression check on the other two devices.** Five arms were re-run on
`20261211.3`, one device at a time, every other device confirmed idle first:

| device / GPU | title | HDR | route | counters | vs `20261211.2` |
|---|---|---|---|---|---|
| Poco / Mali-G720 | Nidhogg | off | engaged → direct present → disengaged | `direct=4/414` | was abandoned; now engages |
| Odin 3 / Adreno 830 | Ori | off | direct | `direct=3224/3229 fallback=0`, lead 36.1 % | unchanged |
| Odin 3 / Adreno 830 | Witcher 3 | on | direct | `direct=3644/3648 fallback=0`, lead 35.8 % | unchanged |
| Odin 3 / Adreno 830 | Hades II | off | direct | `direct=12246/12252`, lead 36.5 % | unchanged |
| RP Nova / Adreno 740 | Hades II | off | direct | `published 6000`, lead 36.2 % | unchanged |
| RP Nova / Adreno 740 | Dave the Diver | off | direct | `direct=16615/16619` | **was `0/4697`** |

Every picture was checked on a screencap and every one was correct — Ori's sunset,
Witcher 3 in-game at Novigrad, Hades II's title art on both Adrenos, Nidhogg's menu.
The four arms that already carried the route are bit-for-bit consistent with their
`.2` counters, so the change is confined to sessions that were timing out.

**Can the route be recovered automatically? Yes, at three levels of cost.**

1. *A deadline that only advances while frames move.* Refuse to expire when the gap
   since the previous commit exceeds a period: a guest that is not presenting cannot
   be judged. Five lines in `commit.rs` and one `route_tests` case, no wire change.
   Arm 5's 2.8 s stall would never burn the attempt. Arm 1 had no stall, so this does
   not explain arm 1 on its own.
2. *Read-evidence instead of publish-evidence.* Start the clock when the shim has
   demonstrably read the note — a small `NoteAck { seq }` on the shim→daemon direction
   calling the existing `rearm_switch`, or, with no wire change, the first message
   from that connection after the publish.
3. *A reader that is not on the frame path.* Give `poll_notes` a periodic caller (a
   thread, or the present worker's idle tick) so a note is adopted within one poll
   period whatever the guest is doing. This is the root fix: the current design makes
   route adoption depend on the guest presenting, which is the one thing a loading
   guest is not doing.

**Recovery after `spent` differs by reason.** `spent` is set by two paths:
`timeout()` (nothing was presented in time) and `disengage()` (two consecutive foreign
commits — the compositor has its own pixels, e.g. upscaling or an overlay). The second
is a real verdict and should stay one-way; re-engaging it would flap every time a game
opened a menu. The first is a guess that events disproved, and it is the one worth
re-arming once the cause is a stall rather than a refusal.

**Do not simply linger in `Switching`.** It looks free — `Switching` presents every
commit exactly as `Composited` does — but the shim's direct send is only
failure-safe: `send_present_request` returning true means the frame was handed over and
the shim returns without a wl commit (`proxy.rs:2709`). If the daemon then refuses it
because the route was retired (the `request on a retired connection refused` line),
that frame is dropped. An unbounded `Switching` widens the window for exactly that
race, so the fix has to be a deadline that starts when the shim has read the note, not
no deadline at all.

**Arm 1's `.2` result was the same deadline defect, and the geometry hypothesis was
wrong.** On `20261211.1` arm 1 engaged, `shim switched`, then disengaged after two
foreign commits; on `20261211.2` the shim never presented at all. This section
originally offered two candidates — the ladder delaying slot init past the deadline,
or Nidhogg's 960×600 into 1280×720 making a direct present impossible at that
geometry. **Both were wrong**, and the drawn-frame fix settled it: on `20261211.3`
arm 1 engages, **presents directly** (`direct: shim switched`, first direct present
`ino=1747251`), and only then disengages after two foreign commits — exactly the
`.1` behaviour. So a direct frame does exist at the pillarboxed geometry, and the
`.2` abandonment was the note-read stall of §9.15.3's timeline rather than anything
about Nidhogg: the guest stalls at startup, so its note went unread past a wall
clock deadline, and the one-way rule kept it composited.

The disengage that follows is the *intended* verdict, not a defect: a 1.2× pillarbox
is upscaling, gamescope must composite it, and two foreign commits in a row are the
session saying so.

**Two arms are not comparable to each other.** Arms 4 and 6 are the same title on
two Adreno devices, but arm 4 runs uncapped (356 fps) at 1920×1080 and arm 6 is
capped at 120 (119.8 fps) at 1280×960, because the two containers carry different
`fpsLimiterEnabled` and output-resolution settings. The only like-for-like pair in
the table is arms 2 and 3 (same device, same cap, different HDR).

---

### 9.16 A black screen is a dropped copy, not a broken render

Ori on the MediaTek MT6899 / Mali-G720 with `hdrEnabled: false` renders — the guest's own counters
climb, the overlay draws, GPU sits at 78 % — and the panel shows nothing but that overlay. The
daemon says why, once, per session:

```text
foreign dma-buf ino=187785127 1280x720 fourcc=XB24 pitch=5120 offset=0
  copy FAILED (dma-buf length unknown); frames dropped
foreign dma-buf summary: copied_frames=0 buffers=0 failures=1
shim: acquires=8644 commits=8640 direct=0 fallback=28 dr=composited
```

`copied_frames=0` is the whole picture: **not one composite frame has ever been published**, so the
`SurfaceControl` layer never receives a buffer and the screen stays black underneath the app's own
overlay. The guest is fine; the presenter is refusing every frame.

**Where the refusal comes from.** With the route composited, the committed framebuffer is
gamescope's own output image, which the pool does not own, so the daemon copies it row by row into
a pool buffer (`foreign::ForeignCopy`). That copy starts by learning the source's length:

```rust
fn source_len(fd: RawFd) -> u64 {
    if fstat(fd, &mut st) == 0 && st.st_size > 0 { return st.st_size as u64; }
    let end = lseek(fd, 0, SEEK_END);     // both fail ⇒ 0
    ...
}
```

and `ForeignCopy::new` refuses on zero: `return Err("dma-buf length unknown")`. So the copy is never
attempted, and `publish` falls back to the *previous* buffer — of which there is none.

**It is not that this gralloc omits dma-buf sizes.** A scan of the app process's own descriptors on
the same device, mid-session, found **197 dma-buf fds and every one of them reported a non-zero
`st_size`** (36 shown as 3 686 400 = 1280×720×4, the rest matching their geometry). So the platform
does report lengths, and the pool's own buffers are read correctly — `scanout_dmabuf_fd` picks the
plane descriptor out of a multi-fd handle precisely because MediaTek's handles lead with a shared
non-dma-buf one. The failing fd is therefore *not* a healthy dma-buf: `fstat` either fails or returns
size 0, and `lseek(SEEK_END)` fails too, which is what an anon-inode descriptor does. Its inode
(187 785 127) sits in the same allocation range as the process's procfs/anon inodes and two orders of
magnitude away from every real dma-buf in the same process (171xxxx–172xxxx).

**Narrowed, not closed.** What is verified is: (1) the black screen is `copied_frames=0`; (2) it is
caused by `source_len()==0` on that one descriptor; (3) the platform reports dma-buf lengths
normally, so this is a per-descriptor problem and not a MediaTek or Mali limitation; (4) HDR avoids
it entirely because that session was `dr=direct` and never copied a frame. What is **not** known is
*which* descriptor the daemon ends up holding for that framebuffer and why it is not the plane's
dma-buf — the answer needs one instrumented line at GEM registration and one at `source_len`
(`st_size`, the lseek errno, and `readlink /proc/self/fd/N`), which is a daemon build.

**Why HDR off is the trigger, and it is two independent faults stacking.** On this device `hdrEnabled`
off puts the session in the `rgba` layout (API 36 + GLES) and the route does not engage, so every
frame is composited and every composite frame hits the copy. With HDR on the same device is
`dr=direct` (`direct=14506/14519`) and the copy path never runs. And the sequence is worse than a
freshly-composited session: the log shows `direct -> composited seq=3` at 23:43:08 followed by the
first failure at 23:43:40 — **a session that was carrying every frame went black the moment one
foreign commit disengaged the route**, because the one-way rule (§9.15) then keeps it composited for
the rest of the run. So the two defects compound: the disengage costs the route, and the copy failure
turns "composited" into "black".

**The copy was attempted, and the kernel said why it cannot work.** With the bound
derived from the registered geometry (below), the daemon reaches `mmap` and is refused:

```text
foreign dma-buf ino=188361481 1280x720 fourcc=XB24 pitch=5120 offset=0
  copy FAILED (mmap of 3686400 bytes failed (errno 19)); frames dropped
```

**`errno 19` is `ENODEV`, and on a dma-buf that is `dma_buf_mmap` finding no `mmap`
operation at all** — the buffer is not CPU-mappable in any size. So no row copy of *that*
buffer can ever succeed, whatever bound is computed, and the black screen is not a
length-reporting defect.

Two things follow, and they are worth separating:

* **Deriving the bound is still right.** It turns an unactionable "length unknown" into a
  precise kernel reason (it is what produced this evidence), and it fixes every device
  where a dma-buf is mappable but unsized. It cannot fix one that is unmappable.
* **The real fault is upstream of the copy.** Gamescope composites every frame for this
  title on this device, so the daemon is asked to publish a buffer it does not own and
  cannot read. The composite target's inode (`1883xxxxx`) is in the same allocator range as
  the process's anon/procfs descriptors, two orders of magnitude from every pool buffer in
  that session (`172xxxxxx`) — so it is **not a pool buffer**, i.e. gamescope's own export
  that the shim's `export-emu` did not intercept (it only claims images whose create-info
  carries a DRM-modifier list containing `LINEAR`). A composite target that *were* a pool
  buffer would be publishable directly and no copy would be needed at all, which is the
  shape the route already uses for the guest's own frames.

**Three shapes for the fix, cheapest first.** (1) Do not disengage on a single foreign commit — with
the route kept, no copy happens and the screen never goes black (§9.15's second defect, and this makes
it a correctness bug rather than a performance one). (2) When the kernel will not report a length,
derive the bound from the framebuffer geometry the client already registered (`offset +
pitch*(height-1) + width*bpp`), which is exactly what the copy needs to read and is what `ADDFB2`
already validates when it *can* learn a length. (3) Find and fix the descriptor selection, so the copy
reads the plane's dma-buf — the only one of the three that removes the guess entirely, and the one
that needs the instrumentation above.

**This is not an E7 regression.** Nothing in E7 touches the copy path, the route state machine, or the
layout rule; it changes which modifier the plane advertises and whether the pool keeps a compressed
allocation. The black screen reproduces on a container with no `GNDRM_*` variables beyond
`GNDRM_LOG_VKSHIM`.

**What shape (1) and shape (2) actually bought, measured.** `FOREIGN_COMMITS_TO_DISENGAGE = 2` and the
geometry-derived bound both shipped; neither rescues the black screen, and the second one is what
proved why. The four arms, all on the shipping payload:

| device | config | what the route did |
|---|---|---|
| Adreno 830 | Ori, HDR on, `linear`, 1280×720 | `direct=3245/3251`, `fallback=0`, `eagain=0`, `slot_waits=0` — unchanged |
| Adreno 830 | Ori, HDR on, `fsr` | `not engaging — no guest-presented buffer on the plane` from commit #1; picture correct, 60.5 fps, clocks 4.32/3.53 GHz |
| Mali-G720 | Nidhogg, HDR off, default filter | engaged, then `disengaged after 2 consecutive foreign commits`; `direct=4/3990`, picture correct |
| Mali-G720 | Ori, HDR off, `rgba` | still black: `mmap of 3686400 bytes failed (errno 19)` |

Read plainly:

* **The Adreno path is untouched**, which is what the change had to prove. Its direct session has
  `commits=2` against 3 251 acquires, so a foreign streak cannot reach 2 after engagement — the
  threshold is unreachable there, and every counter matches the pre-change baseline. With a shader
  filter the route declines before it ever engages, so the threshold does not apply either. Both
  outcomes are stronger than "one frame later": on this device B cannot fire at all.
* **The threshold does fire, and names its count.** Nidhogg raised `direct: disengaged after 2
  consecutive foreign commits`, two commits instead of one. But that session turned out to composite
  *every* frame (`declared_other=4586` of 4 591), so it exercised the safety clause — a session that
  really does composite still leaves — and **not** the alternating clause that motivated the change.
  The claim "an alternating session keeps the route" is covered by unit test only; no hardware arm has
  produced a session that actually alternates. That is the honest ceiling of this verification.
* **A cannot rescue a buffer with no `mmap`.** The bound derivation is still worth keeping — it
  converts "length unknown" into a specific kernel refusal, and it is correct for any mappable but
  unsized dma-buf — but on this descriptor `ENODEV` is the whole answer, and the fix has to be that
  the route does not need the copy: either keep it engaged, or make the composite target a pool buffer
  so it is publishable without reading it.

### 9.17 The neon image: the guest changed format, the pool did not

A direct-route session can render false colour — a warm sunset arriving as cyan and magenta —
while every counter reads healthy (`dr=direct`, `fallback=0`, 60 fps) and the Android HUD draws
perfectly. It is not colour science and it is not the vendor. It is **one format disagreement**,
and it is reproducible on demand.

**The recipe is the one a user hits without meaning to.** Set HDR *on* in the container's graphics
tab, launch a title, then turn HDR *off* in the game's own options. On Odin 3 with Ori, pressing
controller A on the in-game HDR row toggles it, and the panel flips between the two pictures:

| in-game HDR | guest swapchain (`proxy swapchain` line) | pool (`scan-out layout`) | route | picture |
|---|---|---|---|---|
| 開 on | `fmt 64 -> fourcc 0x30334241, cs=1000104008` | `ahb=43 hdr=1` (R10G10B10A2) | `dr=direct` | natural sunset |
| 關 off | `fmt 44 -> fourcc 0x34325241, cs=0` | `ahb=43 hdr=1` (R10G10B10A2) | `dr=direct` | **neon** |

The whole sequence is one swapchain object being recreated in a different format — the game does not
tear anything down, it re-creates in place, so the change lands mid-session and nothing restarts:

```text
swapchain 0xb400007b868e31b0: 1280x720 fmt 64 -> fourcc 0x30334241, 4 images; ... colorspace=1000104008
swapchain 0xb400007b868e31b0: 1280x720 fmt 44 -> fourcc 0x34325241, 4 images; ... colorspace=0
```

**Why it is allowed, exactly.** The shim's create-time guard is:

```rust
fn swapchain_format_allowed(format, layout, allow_other) -> bool {
    format == scanout_swapchain_format(layout)          // <-- Bgra8888 => B8G8R8A8_UNORM = fmt 44
        || (allow_other && format == other_eight_bit_format(layout))
        || (hdr_session() && (format == A2B10G10R10_UNORM_PACK32
                           || format == A2R10G10B10_UNORM_PACK32))
}
```

`scanout_swapchain_format` maps **layout alone** to an 8-bit `VkFormat`, so `fmt 44` passes on the
first clause. But the daemon allocates the pool from **layout *and* HDR**:

```rust
pub const fn scanout_pool_ahb_format(layout: ScanoutLayout, hdr: bool) -> u32 {
    if hdr { SCANOUT_FORMAT_R10G10B10A2_UNORM } else { scanout_ahb_format(layout) }
}
```

Two functions, two different domains — and in an HDR session they disagree by construction: the
pool is 10-bit while the guard still blesses the 8-bit name for that layout. `slot_init_ahb_with`
then builds the slot image from `(*sc).format` (the guest's 44) over an `AHardwareBuffer` whose real
format it fetched and logged but never compared (`proxy slot: AHB … format {fmt.format} (swapchain
{(*sc).format})`). Same 32 bits per pixel, different channel packing: AR24 is byte-ordered B,G,R,A,
AB30 is 2:10:10:10 with R in the low bits. The panel reads the guest's bytes as 10-bit and the
result is stable, sharp, correctly-framed false colour — which is why it reads as a colour bug.

**It needs the direct route to be visible.** On `master` every frame is composited: gamescope samples
the guest buffer *using the format the shim declared* and re-encodes to its own output, so an 8-bit
buffer in a 10-bit session is merely resampled. The false colour only appears when the guest's buffer
is scanned out 1:1 over a pool allocation it does not match — i.e. this branch does not exist on
`master` at all (`git grep RouteState master` is empty; the route is 47 commits newer).

**The fix is to make the two functions agree, and to prefer composition over a wrong scan-out.**
The route is inferred from provenance (§9.13), so the honest rule is that a guest buffer may be
scanned out only when its format *is* the pool's format; otherwise the session composites, which is
correct at the cost of the composite. Concretely: gate the 8-bit clause on `!hdr_session()` (the
shim already mirrors the daemon's 10-bit decision through `GNDRM_HDR`), and have `slot_init_ahb_with`
refuse — falling back to the composite path — when `fmt.format != (*sc).format` maps to a different
`AHardwareBuffer` format. Refusing the swapchain outright is not the fix: the 8-bit + PQ pairs are
advertised on purpose for vkd3d's DXGI wildcard, and a create that fails is worse than a composite.

**The fix, as shipped.** A guest swapchain may take a pool buffer only when the pool's format can
describe that buffer's pixels. `pool_buffer_serves(format, layout, hdr, allow_other)` answers that from
the same two inputs the allocator used, and `slot_init_with_usage` gates both pool-buffer paths on it
— the `import_ahb` route and the dma-buf route — falling through to the existing local
`dma_heap_alloc` when it says no, with `(*s).ino = 0` so the buffer is not guest memory.

The one-shot line names the decision, so a demoted swapchain cannot be mistaken for a working one:

```text
proxy slot: swapchain format 44 is not the scan-out pool's format (HDR session);
  using a local allocation, so this swapchain composites instead of scanning out
```

A local allocation is not in `GUEST_INOS`, so the route never engages for that swapchain and
gamescope composites it normally — correct, at the composite's cost, which is the honest trade for a
guest that asked for a format the pool does not have. Note the gate is on **taking a pool buffer**,
not on the swapchain create: the 8-bit + PQ pairs stay advertised, so vkd3d's DXGI wildcard still
finds its entry and no client loops on a refused create.

The SDR branch is deliberately identical to the old behaviour — `layout`'s own 8-bit format plus the
opt-in sibling — because that configuration already renders correctly and the fix must not narrow it.
Two tests pin both branches: `a_ten_bit_pool_only_serves_ten_bit_requests` and
`an_eight_bit_pool_still_serves_its_own_layout`.

**Measured: the toggle now renders correctly in both directions.** One session on Odin 3, container
HDR on, payload `20261211.1`, pressing controller A on Ori's in-game HDR row:

```text
03:03:49  direct: engaged (… at crtc 1920x1080+(0,0))    ← HDR 開, fmt 64, 10-bit pool
03:03:49  direct: shim switched (first direct present ino=43254)
          direct = 5353 frames carried on the pool buffer
03:05:24  direct: disengaged after 2 consecutive foreign commits   ← the settings screen composites
03:06:10  proxy slot: swapchain format 44 is not the scan-out pool's format (HDR session);
            using a local allocation, so this swapchain composites instead of scanning out
          (× 8 slots)  dr=composited, picture correct
```

The `開` arm keeps the direct route and its picture, which is the regression this could have caused;
the `關` arm is demoted to the composite and **renders the warm sunset instead of the neon image**.
The two pictures are the same scene at the same 60 fps, one direct and one composited.

Toggling back to `開` re-creates the swapchain at `fmt 64` and the picture stays correct — but the
route does **not** re-engage in that session, and that is the one-way rule doing its job, not this
gate: the settings screen composited twice at 03:05:24 and spent the route for the run (§9.15). So
the honest statement is that the gate is verified in both directions for the **picture**, and the
direct route for the `開` arm is verified only up to the first disengagement (`direct = 5353`). A
fresh launch would show `開` going direct again; this arm did not need one to prove the fix.

**What this explains, and what it does not.** It explains every neon frame measured so far: the Ori
arms on both SoCs were container-HDR-on with the title's own HDR off, and the Witcher 3 arm (which
was correct) held `fmt 64` for its whole session. It does not explain a neon image in an SDR
container, where the pool and the guest format agree by construction; that would need its own
measurement. And the earlier note that the Mali arm was "picture correct" was an inference from
counters, not a reading of the pixels — it is corrected in place.

---

### 9.18 An OS update deleted a driver extension, and a hard gate made that fatal

The Poco X7 Pro took an OTA from Android 16 to **Android 17 / SDK 37** between two
sessions. The next launch of a gamescope container did not composite badly — it aborted
before its first frame, three times, each time one gate further in:

```text
[1] gn-vkshim: proxy prereq: device 'Mali-G720 MC7' api 1.3.278 vendor 0x13b5 …
    gn-vkshim: proxy prereq: device lacks VK_EXT_image_drm_format_modifier
    gn-vkshim: proxy prereq: FAILED
    gn-vkshim: no driver selected [shim …]: every entry point resolves to NULL
    [gamescope] [Error] vulkan: vkCreateInstance failed (VkResult: -9)
    libc: rendervulkan.cpp:317: assertion "instance" failed            → SIGABRT

[2] gn-vkshim: proxy prereq: passed
    [gamescope] [Info] vulkan: physical device supports DRM format modifiers
    [gamescope] [Error] vulkan: vkCreateDevice failed (VkResult: -7)

[3] gn-vkshim: proxy prereq: passed
    gn-vkshim: proxy device: masking VK_EXT_image_drm_format_modifier
    gn-vkshim: export-emu: dma-buf import failed (-1000158000), importing pool buffer as AHardwareBuffer
    direct: engaged … crtc 1280x720+(0,0)
    direct: shim switched (first direct present ino=6869)              → picture correct
```

**The measurement.** The extension is gone from the new blob, not merely unadvertised:
`strings /vendor/lib64/egl/mt6899/libGLES_mali.so | grep -c VK_EXT_image_drm_format_modifier`
answers **0** on a 52 420 008-byte library (the previous blob was 52 354 720 B, vendor
build 2026-11-25), and the independent `gn-mod-probe` reports
`EXT_image_drm_format_modifier=0  EXT_external_memory_dma_buf=1`, *"no DRM format modifier
support"*. `GNDRM_SCANOUT_LAYOUT` and the layout rule are unchanged; §9.15's format
asymmetry is simply no longer reachable on this device.

**Why the first two gates were wrong to exist.** The extension is not what makes dma-buf
import work — `VK_IMAGE_TILING_LINEAR` plus a row pitch is, and that needs no extension
at all (this is the same fact §9.12 and §9.15 established for the *plane*; it applies to
the *ICD* too). So the prerequisite probe was refusing a driver that can do the job, and
the honest model is a mode:

| driver | guest (`allow_ahb`) | gamescope | why |
|---|---|---|---|
| core trio + modifier ext | `ImportMode::DmaBuf` | `DmaBuf` | full vocabulary |
| core trio only | `Ahb` | `DmaBufLinearOnly` | a guest keeps its proven AHB import; a dma-buf-only process is LINEAR |
| no core trio | `None` | `None` | genuinely unusable |

`decide_import` answers that table with no side effects, so it is a host test
(`a_driver_without_the_modifier_extension_is_still_usable`), and `modifier_ext_absent()`
records the mode for the rest of the process.

**Advertised upward, masked downward — and both are required.** gamescope sets
`m_bSupportsModifiers` **from the device extension list alone**
(`rendervulkan.cpp:485`–`:500`) and takes a different path when it is false — one that
never reaches a flippable pool image. So the shim adds the name to what it reports upward.
But gamescope also enables every name it sees (`:708`–`:712`), and a driver asked to
create a device with an extension it does not export fails the whole call: that is the
`-7` in stage [2], `VK_ERROR_EXTENSION_NOT_PRESENT`. The name therefore has to be stripped
from the list forwarded to `vkCreateDevice`. Advertising without masking is a dead
compositor, and masking without advertising is a compositor that never uses the pool.

**The creates take the LINEAR shape directly.** With the modifier absent, an
explicit-modifier create is not merely refused: a driver that ignores the node lays the
image out linearly *inside* a compressed allocation, which is §9.12's silent corruption.
Both `create_dmabuf_backed` and `try_create_image` therefore drop the explicit-modifier
node and ask for `VK_IMAGE_TILING_LINEAR`, which cannot be misread.

**What it costs, stated plainly.** This driver also refuses the dma-buf route itself —
`-1000158000` is `VK_ERROR_INVALID_DRM_FORMAT_MODIFIER_PLANE_LAYOUT_EXT` on an *external
LINEAR-tiling* image — so the session is carried by the `AHardwareBuffer` fallback, the
same route an Adreno system driver takes. There is no compressed direct route on this
device now, and the whole AFBC/usage matrix in §9.15 was measured on the **previous**
blob, so none of it applies to this driver.

**Verified.** Both devices, same container, payload `20261211.3` with `add72544…` pushed
into `files/gamescope/lib/`:

| | Poco X7 Pro / Mali-G720, A17 | RP Nova / Adreno 740, API 33 |
|---|---|---|
| probe | `no VK_EXT_image_drm_format_modifier; dma-buf import is LINEAR-only` → passed | `Turnip Adreno (TM) 740` → passed |
| new branches taken | mask, LINEAR-tiling, AHB fallback, all logged | **none** (all five strings absent from the log) |
| route | engaged, `direct=4540/4545`, `fallback=29` | engaged, `published 10800`, lead 35.0 % |
| picture | Ori title screen, warm sunset | Hades II menu, correct |

The second column is the regression arm and the more important one: on a driver that has
the extension, the fix is inert — the full dma-buf path is taken exactly as before. An
A/B on the Nova with the pre-fix ICD (`a1f23895…`) produced the same engaged route, the
same lead (36.2–36.5 % vs 35.0 %) and the same pre-existing guest
`release stall: … present=0 rel=` line, which is therefore not attributable to this change.
`show avg` differed by 81 µs (461 vs 380 µs); that is one run each and not a measurement
of the change.

**The lesson worth carrying.** A prerequisite probe that is a hard gate converts a driver
regression into a dead compositor. It should classify *how* a driver can be used.
And: an OS update can remove a driver extension, so anything measured on a vendor blob is
valid only for that blob's build.

**Packaged.** The fix ships as payload **`20261212.1`** (`package-gamescope.sh 20261212.1`,
named by `GameNative` PR #2613). The ICD inside it is a fresh build of the same commit —
Rust builds are not byte-identical run to run — so the binary exercised above (`add72544…`)
and the packaged one (`058d86c7…`) are the same code, same size, and carry the same three
new branch strings. The archive is gitignored and must be published to
`downloads.gamenative.app`, which is a release step rather than a code change.

---

## 10. What this does not buy

- **Not watts.** A 9-point CPU change on this stack produced *no* measurable watt
  change (title screen, cap on vs off: 16.1 % vs 25.1 % CPU, power inside a
  0.14–0.18 W standard error). One point is below the resolution of every power
  measurement in `docs/v1/`. Do not sell this on battery. The route's own A/B (§9.10)
  is 1.83 pp of CPU **and 15 points of GPU busy** at a matched rate; the GPU share is
  the only part of that which plausibly moves a meter on this SoC, and it is
  unmeasured — every arm so far ran on the charger.
- **Not frame rate.** The gate and the panel set the rate; this removes work inside
  the period, not the period.
- **Not the X tail.** Wine still needs an X server, so Xwayland stays, and the ~50
  core-% the per-process table cannot attribute is untouched.
- **Not latency, mostly.** It removes the gamescope paint (a thread hop and a GPU
  wait) and the atomic RPC pair, which is real headroom at 240 Hz — but the dominant
  latency term, the release-to-acquire round trip, is unchanged.

---

## 11. Alternatives considered

| option | why not |
|---|---|
| **A toggle (`nativeSetDirectPresent`) plus an app-side predicate** | Rejected. It duplicates `bNeedsFullComposite` (`DRMBackend.cpp:4047`–`4070`) in Kotlin, where it can only be kept in step by discipline: a term missed there shows a wrong frame, and every new gamescope feature needs a matching app change. The evidence test in §7.2 cannot go stale, because it asks the component being replaced what it actually did. |
| **Cache the `TEST_ONLY` verdict in the daemon** | Not this design's job, but worth landing anyway — it improves the sessions that stay on the composited route (§2.1). On the direct route the verdict is never asked for, so it is not a prerequisite. |
| **Merge the daemon into gamescope's process** | Structurally opposite: gamescope (~370 file-scope globals, `IBackend::Set<>` singleton, not restartable) would have to move, and the route that saves the most is the one where gamescope does no work at all. |
| **`dlopen` the ICD in both processes** | Co-locating code does not co-locate data; N guests to one daemon leaves the edge in place. |
| **AHB across `SCM_RIGHTS`** | Impossible (`wire.rs:195`). The app stays the allocator and publisher. |
| **A notes shared page** | Removes syscalls, not the handshake. Orthogonal. |
| **gamescope `--backend headless` + direct publish** | A cleaner single-writer story, but it discards the connector, mode and geometry plumbing the pool depends on, for no CPU. Revisit only if §7.2's arbitration proves fragile. |
| **A wlroots Android backend** | A fifth backend and a C++ rewrite of `asc.rs` without its tests. |

## 12. Non-goals

- Removing gamescope from the session. It keeps the mode, Xwayland, input, focus,
  and the composited route.
- Removing the DRM emulation layer. The composited route needs all of it.
- Changing the pool's depth, layout or ownership.
- Changing the cap. `GameNativeDrm.nativeSetFpsLimit` (`:152`) is untouched.
- Any app-side setting, JNI entry point or container option. **The route has no
  user-visible surface at all.** The one app-side knob is a compile-time constant
  (`FORCE_ROUTE_COMPOSITED`, `PLAN.md` E3) that exists only to build a control arm —
  it is not a setting, is never read at runtime, and ships in no product build.
- Anything that requires a gamescope patch. This design needs none — so it does not
  consume the `0052` patch slot and does not make the payload incompatible with a
  stock gamescope build.

## 13. Open questions to settle by measurement, not argument

1. **What fraction of the daemon's 3.7 pp is emulation?** (E0 — two `/proc`
   snapshots.) It bounds the whole estimate.
2. **Does gamescope fall to near-idle with no commits arriving?** — **yes, measured**
   (§9.10). With the route carrying the frame its CPU is 0.06 pp of 8 cores against
   1.89 pp when it composites, at the same 121 presents/s. Its vblank timer and
   `paint_all` do not keep it busy.
3. **Does SurfaceFlinger accept a layer whose buffer the guest wrote directly?** —
   **yes, measured** (§9.6, §9.9). The route carries every frame: 0.0 % doubled
   latches at 121.0/s against the panel's own record, which is the whole frame and not
   a sample of it.
4. **Why does the losing band of publish leads move between sessions?** (§9.9.) 1 ms of
   lead measured 0.0 % in one session and 21 % in the next, while 5-8 ms was clean in
   both. The band moving is the signature of a second clock: the grid's anchor is a
   Choreographer *deadline*, not the panel's latch, and the offset between them drifts.
   Settling it needs the anchor compared against `--latency`'s present column directly,
   which would also let the lead be **derived** rather than swept — and would remove the
   70 %-of-a-period heuristic this route currently ships.
5. **Why is the direct route worse at 1:1 than at 2:1?** (§9.10, answered in part by
   §9.11.) Not the coalescer: the release notes were being written to a socket nobody
   read (95 % dropped `EAGAIN`), and a completion with no release fence produced no note
   at all. Both fixed — `rnotes` now equals `acquires` exactly and the drops are zero —
   which took parks from 99.9 % to 64 %. **ANSWERED in §9.14: the "pairing" reading was
   wrong.** The proposed fix — have the park keep the ticket it parked on instead of
   re-reading `(*s).ticket` — is a **no-op**, and `predates` is the fallback arm doing its
   job, not a defect. What remains at 1:1 is note *latency* against the park's 2–4 period
   bound (`park_timeouts` 64 %), which is a different measurement from the one this entry
   asked for.
