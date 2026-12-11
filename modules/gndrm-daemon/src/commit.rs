//! `DRM_IOCTL_MODE_ATOMIC`: linearized request parsing, validation, and the
//! commit→present→event flow (doc `02` §5/§6, tasks A6/A7).
//!
//! ## Wire layout (extension after the fixed `DrmModeAtomic` struct)
//!
//! ```text
//! u32 objs[count_objs]               object ids, in commit order
//! u32 counts[count_objs]             per-object property counts
//! u32 prop_ids[sum(counts)]          property ids, flattened
//! u64 values  [sum(counts)]          property values, flattened
//! ```
//!
//! `IN_FENCE_FD` semantics: a plane value of `-1` (`u64::MAX`) means "no
//! fence" (kernel convention). Any other value means exactly one fence fd
//! rides this frame via `SCM_RIGHTS` (phase-1 contract: at most one fence per
//! commit — gamescope only ever fences the primary plane).

use std::os::fd::RawFd;

use gndrm_uapi::drm::*;
use gndrm_uapi::mode::*;
use gndrm_uapi::wire::errno;

use crate::objects::{PlaneState, CONNECTOR_ID, CRTC_ID, PLANE_CURSOR_ID, PLANE_PRIMARY_ID};
use crate::pod::*;
use crate::{props, CommitJob, CursorKey, CursorUpdate, Device, DispatchResult, Route};

/// One parsed `(obj, prop, value)` triple.
#[derive(Debug, Clone, Copy)]
struct PropSet {
    obj_id: u32,
    prop_index: usize,
    value: u64,
}

/// Parsed + validated commit, ready to apply.
#[derive(Debug)]
struct ParsedCommit {
    sets: Vec<PropSet>,
    flags: u32,
    user_data: u64,
    wants_fence: bool,
}

// ---------------------------------------------------------------------------
// TEST_ONLY cache
// ---------------------------------------------------------------------------
//
// Every *composited* frame carries two atomic requests: libliftoff test-commits
// on each `liftoff_output_apply`, and gamescope then commits for real. The test
// is pure verification — it parses, validates and returns `ok` without touching
// state — so on a session whose commit shape is steady it is the same work done
// twice, at the client's frame rate.
//
// The cache answers exactly that, and nothing more: a digest of the last
// **accepted** commit, and a `TEST_ONLY` carrying the same properties is `ok`
// without the parse and the property checks. It is not a cache of "the answer is
// ok" — a request differing in any property falls through to the real checks —
// and anything that can change a verdict without appearing in the request (a new
// framebuffer, a client cap, a mode) drops the verdict entirely.
//
// `FB_ID` is excluded from the digest, because a new buffer every frame is the
// whole point. The two framebuffer-dependent checks are therefore *not* cached:
// [`Device::fb_checks`] runs on every hit with the ids the request names.
//
// One ungated line per [`TEST_CACHE_LOG_EVERY`] test commits reports what it is
// worth; `GNDRM_TEST_CACHE=0` turns it off for a session, which is both the A/B
// arm and the revert.

/// How many `TEST_ONLY` requests between the cache's counter lines. Six
/// thousand is a little under nine seconds at two per frame and 353 fps.
const TEST_CACHE_LOG_EVERY: u64 = 6000;

/// The rule, in one place: which properties a `TEST_ONLY` verdict depends on.
///
/// `wants_fence` is kept out of the hash on purpose — an fd number is not a
/// value — but it is returned, because the fence/commit agreement check has to
/// run on a hit too.
#[derive(Debug, Clone, Copy)]
struct TestDigest {
    hash: u64,
    /// `FB_ID` of the primary plane, when the request names one.
    primary_fb: Option<u32>,
    /// `FB_ID` of the cursor plane, when the request names one.
    cursor_fb: Option<u32>,
    /// The request promises an `IN_FENCE_FD` (a value other than the `-1`
    /// sentinel), so exactly one descriptor must have arrived with it.
    wants_fence: bool,
}

/// The last accepted commit's digest, plus what the cache has been worth.
#[derive(Debug, Default)]
pub(crate) struct TestCache {
    on: bool,
    verdict: Option<u64>,
    hits: u64,
    misses: u64,
}

impl TestCache {
    /// Off unless `GNDRM_TEST_CACHE` says otherwise: unlike the log gates this
    /// one is read as a value, so `0` disables and anything else enables.
    #[must_use]
    pub(crate) fn new() -> Self {
        let on = match std::env::var_os("GNDRM_TEST_CACHE") {
            None => true,
            Some(v) => v != "0",
        };
        Self {
            on,
            ..Self::default()
        }
    }

    pub(crate) fn on(&self) -> bool {
        self.on
    }

    /// A digest matched: answer the test from it.
    pub(crate) fn hit(&mut self, digest: u64) -> bool {
        if self.verdict == Some(digest) {
            self.hits += 1;
            true
        } else {
            self.misses += 1;
            false
        }
    }

    /// A payload that could not be digested at all.
    pub(crate) fn miss(&mut self) {
        self.misses += 1;
    }

    /// Remember an accepted commit's shape.
    pub(crate) fn record(&mut self, digest: u64) {
        if self.on {
            self.verdict = Some(digest);
        }
    }

    /// Drop the verdict: anything that could change a verdict without appearing
    /// in the request goes through here.
    pub(crate) fn invalidate(&mut self) {
        self.verdict = None;
    }

    pub(crate) fn seen(&self) -> u64 {
        self.hits + self.misses
    }

    pub(crate) fn counts(&self) -> (u64, u64) {
        (self.hits, self.misses)
    }
}

/// Mix one value into a digest.
///
/// Not a cryptographic hash and does not need to be: the input is a kernel ABI
/// from a trusted client, and the failure mode of a collision is bounded by the
/// real commit still validating in full. It only has to separate requests that
/// differ in one property value.
fn mix(mut h: u64, v: u64) -> u64 {
    h ^= v.wrapping_add(0x9e37_79b9_7f4a_7c15);
    h = h.wrapping_mul(0xff51_afd7_ed55_8ccd);
    h ^= h >> 29;
    h = h.rotate_left(27).wrapping_mul(0xc4ce_b9fe_1a85_ec53);
    h ^ (h >> 32)
}

/// Digest a wire payload, and report the framebuffer ids it names.
///
/// `None` when the payload does not have the shape [`Device::parse_atomic`]
/// requires — the caller then falls through and gets the precise errno from the
/// real parse. Only the bits of `flags` that change a verdict are digested:
/// `TEST_ONLY` because the test and the commit it anticipates must match, and
/// `PAGE_FLIP_EVENT`/`NONBLOCK`/`ASYNC` because they never affect one.
fn digest_atomic(payload: &[u8], flags: u32) -> Option<TestDigest> {
    const HDR: usize = core::mem::size_of::<DrmModeAtomic>();
    let a = pod_read::<DrmModeAtomic>(payload)?;
    let n = a.count_objs as usize;
    if n == 0 || n > 64 {
        return None;
    }
    let objs_at = HDR;
    let counts_at = objs_at + 4 * n;
    let prop_ids_at = counts_at + 4 * n;
    let mut total = 0usize;
    let mut counts_off = counts_at;
    for _ in 0..n {
        let c = take_u32(payload, &mut counts_off)?;
        if c > 64 {
            return None;
        }
        total += c as usize;
    }
    let values_at = prop_ids_at + 4 * total;
    if payload.len() < values_at + 8 * total {
        return None;
    }
    let mut d = TestDigest {
        hash: mix(
            mix(0, total as u64),
            u64::from(flags & DRM_MODE_ATOMIC_ALLOW_MODESET),
        ),
        primary_fb: None,
        cursor_fb: None,
        wants_fence: false,
    };
    let mut objs_off = objs_at;
    let mut c_off = counts_at;
    let mut p_off = prop_ids_at;
    let mut v_off = values_at;
    for _ in 0..n {
        let obj_id = take_u32(payload, &mut objs_off)?;
        let count = take_u32(payload, &mut c_off)?;
        for _ in 0..count {
            let prop_id = take_u32(payload, &mut p_off)?;
            let value = take_u64(payload, &mut v_off)?;
            let index = props::resolve(obj_id, prop_id)?;
            if index == props::P_PLANE_FB_ID {
                if obj_id == PLANE_PRIMARY_ID {
                    d.primary_fb = Some(value as u32);
                } else if obj_id == PLANE_CURSOR_ID {
                    d.cursor_fb = Some(value as u32);
                }
                continue;
            }
            if index == props::P_PLANE_IN_FENCE_FD {
                d.wants_fence |= value != u64::MAX;
                continue;
            }
            d.hash = mix(mix(mix(d.hash, u64::from(obj_id)), index as u64), value);
        }
    }
    Some(d)
}

/// The same digest, from an already-parsed commit.
///
/// Two ways to reach one rule: the payload before parsing (a `TEST_ONLY` asking
/// "have I seen this?") and the parse when a commit is accepted (which costs
/// nothing, because the sets are already resolved). They must agree, so both
/// seed with the property count and both walk the request in wire order.
fn digest_sets(sets: &[PropSet], flags: u32) -> u64 {
    let mut h = mix(
        mix(0, sets.len() as u64),
        u64::from(flags & DRM_MODE_ATOMIC_ALLOW_MODESET),
    );
    for s in sets {
        if s.prop_index == props::P_PLANE_FB_ID || s.prop_index == props::P_PLANE_IN_FENCE_FD {
            continue;
        }
        h = mix(mix(mix(h, u64::from(s.obj_id)), s.prop_index as u64), s.value);
    }
    h
}


impl Device {
    pub(crate) fn ioctl_atomic(
        &mut self,
        payload: &[u8],
        mut fd_in: Option<RawFd>,
    ) -> DispatchResult {
        let Some(a) = pod_read::<DrmModeAtomic>(payload) else {
            return DispatchResult::err(errno::EINVAL);
        };
        // Unknown flag bits are a hard error, like the kernel. ASYNC is
        // accepted: our present path is asynchronous anyway (commit queues and
        // returns; the worker presents on its own thread), so "present
        // immediately" is the only behaviour we have.
        const KNOWN: u32 = DRM_MODE_ATOMIC_TEST_ONLY
            | DRM_MODE_ATOMIC_NONBLOCK
            | DRM_MODE_ATOMIC_ALLOW_MODESET
            | DRM_MODE_PAGE_FLIP_EVENT
            | DRM_MODE_PAGE_FLIP_ASYNC;
        if a.flags & !KNOWN != 0 || a.reserved != 0 {
            self.diag(|| {
                format!(
                    "{}",
                    format_args!("atomic: reject EINVAL unknown flags=0x{:x} reserved=0x{:x}",
                        a.flags,
                        a.reserved)
                )
            });
            return DispatchResult::err(errno::EINVAL);
        }
        // TEST_ONLY with an event is what the kernel rejects (a test commit
        // presents nothing).
        if a.flags & DRM_MODE_ATOMIC_TEST_ONLY != 0 && a.flags & DRM_MODE_PAGE_FLIP_EVENT != 0 {
            self.diag(|| "atomic: reject EINVAL TEST_ONLY+EVENT".to_string());
            self.test_cache.invalidate();
            return DispatchResult::err(errno::EINVAL);
        }
        // The test a client runs before the commit it is about to make. If the
        // shape is the one already accepted, the properties are known-valid and
        // only the buffers are new — answer it without parsing.
        if a.flags & DRM_MODE_ATOMIC_TEST_ONLY != 0 {
            if let Some(r) = self.test_cache_answer(payload, &a, &mut fd_in) {
                return r;
            }
        }

        let mut parsed = match self.parse_atomic(&a, payload) {
            Ok(p) => p,
            Err(e) => {
                self.test_cache.invalidate();
                return e;
            }
        };
        // An always-signalled emulated fence — our own exported sync object,
        // which is a bare eventfd — is already signalled, so as far as the
        // emulated hardware is concerned there is no fence to carry. It must
        // not be forwarded either: it is not a `sync_file`, and SurfaceFlinger
        // logs `sync_file_info returned NULL` when asked to inspect one. Treat
        // it exactly like the `-1` "no fence" sentinel.
        if fd_in.is_some_and(|fd| self.is_emulated_fence(fd)) {
            if let Some(fd) = fd_in {
                crate::close_fd(fd);
            }
            fd_in = None;
            parsed.wants_fence = false;
        }
        if parsed.wants_fence != fd_in.is_some() {
            // Fence promised but not delivered (or an unsolicited fd). Close the
            // unsolicited reference we were given either way.
            if let Some(fd) = fd_in {
                crate::close_fd(fd);
            }
            self.diag(|| {
                format!(
                    "{}",
                    format_args!("atomic: reject EINVAL fence mismatch wants={} got={}",
                        parsed.wants_fence,
                        fd_in.is_some())
                )
            });
            return DispatchResult::err(errno::EINVAL);
        }

        if let Err(e) = self.validate_commit(&parsed) {
            if let Some(fd) = fd_in {
                crate::close_fd(fd);
            }
            // A refusal is news about the state the cache's verdict was formed
            // against, so it is not carried forward.
            self.test_cache.invalidate();
            return DispatchResult::err(e);
        }
        if a.flags & DRM_MODE_ATOMIC_TEST_ONLY != 0 {
            // TEST_ONLY validates and stops here: no state change, no queue,
            // no event. The fence was never going to be consumed.
            if let Some(fd) = fd_in {
                crate::close_fd(fd);
            }
            return DispatchResult::ok(Vec::new());
        }
        // A non-blocking commit whose acquire fence has not signalled cannot
        // proceed without stalling: the kernel returns EBUSY rather than block
        // the caller (which is what a blocking commit would be allowed to do).
        if a.flags & DRM_MODE_ATOMIC_NONBLOCK != 0 {
            if let Some(fd) = fd_in {
                if !fence_ready(fd) {
                    crate::close_fd(fd);
                    self.diag(|| {
                        "atomic: reject EBUSY non-blocking commit with unsignalled in-fence"
                            .to_string()
                    });
                    return DispatchResult::err(errno::EBUSY);
                }
            }
        }

        // Apply software state synchronously (queries see it immediately), then
        // queue the present + flip event for the worker.
        let prev_primary_fb = self.primary_state().fb_id;
        self.apply_commit(&parsed, fd_in);
        // Recorded *after* the apply: the verdict says "this shape, in this
        // state", and the apply is what makes the state current — including any
        // invalidation a mode or connector change performed inside it.
        self.test_cache.record(digest_sets(&parsed.sets, parsed.flags));
        if !self.logged_first_commit {
            self.logged_first_commit = true;
            self.diag(|| {
                format!(
                    "{}",
                    format_args!("atomic: first commit queued (primary fb={}, {} props, flags=0x{:x})",
                        self.primary_state().fb_id,
                        parsed.sets.len(),
                        parsed.flags)
                )
            });
        }
        // Periodic commit geometry: what the client actually puts on the
        // primary plane. First 30 commits in full, then every 120th — this
        // is the ground truth for "stretched/misplaced frame" bugs (run 12:
        // taskbar band at top of a white screen).
        self.commit_count = self.commit_count.wrapping_add(1);
        // Opt-in (`GNDRM_LOG_DAEMON`): a shipped session must not narrate how the
        // presenter works, and the daemon shares the app's address space so no
        // container `GNDRM_LOG_*` can gate this. When it is on, a commit is
        // logged when the plane's state changes rather than once per second of
        // identical state; the first commits and a slow heartbeat keep the
        // startup sequence visible.
        let want_commit_log = crate::verbose_logging();
        let commit_state = {
            let p = self.primary_state();
            (p.fb_id, prev_primary_fb, self.crtc_state().active)
        };
        if want_commit_log
            && (self.commit_count <= 10
                || self.logged_commit_state != Some(commit_state)
                || self.commit_count.is_multiple_of(1200))
        {
            self.logged_commit_state = Some(commit_state);
            let p = self.primary_state();
            let (w, h, fmt, pitch) = self
                .stores
                .fbs
                .get(&p.fb_id)
                .map(|f| (f.width, f.height, f.pixel_format, f.pitches[0]))
                .unwrap_or((0, 0, 0, 0));
            // UNGATED sibling of the line below, on the same rate policy: the
            // commit's primary-fb id and a running commit count in one line, so
            // "commits arrive but the plane is blank (fb=0)" is separable from
            // "no commit arrives at all" (no probe line). The gated line cannot
            // serve this — the daemon runs in the app process, where no
            // `GNDRM_LOG_*` from the container can be set. `prev_fb` is the
            // publish verdict's other half: the daemon publishes only when the
            // primary fb both is non-zero and changed.
            self.always_log(|| {
                format!(
                    "{}",
                    format_args!("gndrm-daemon: commit #{} fb={} prev_fb={} crtc_on={} fbs={}",
                        self.commit_count,
                        p.fb_id,
                        prev_primary_fb,
                        self.crtc_state().active,
                        self.stores.fbs.len())
                )
            });
            self.diag(|| format!("{}", format_args!("atomic #{}: fb={} {}x{} fmt={:#010x} pitch={} src=({},{}) {}x{} crtc=({},{}) {}x{}",
                self.commit_count,
                p.fb_id,
                w,
                h,
                fmt,
                pitch,
                p.src_x >> 16,
                p.src_y >> 16,
                p.src_w >> 16,
                p.src_h >> 16,
                p.crtc_x,
                p.crtc_y,
                p.crtc_w,
                p.crtc_h,)));
        }
        // Plane census: the full plane set, on the same rate policy as the
        // `atomic #N:` line, plus every change at once — a plane that only
        // appears (or turns on/changes fb) late in a session must not be
        // missed by sampling only the first seconds. Diagnostics only, and the
        // one per-commit message built outside `diag`: the gate is tested here
        // so a diagnostics-off daemon builds (and decodes) nothing.
        if self.diag_on() {
            let census = self.plane_census_text();
            let changed = census != self.plane_census;
            if changed {
                self.plane_census = census.clone();
            }
            if changed || self.commit_count <= 30 || self.commit_count.is_multiple_of(120) {
                self.diag(|| {
                    format!(
                        "{}",
                        format_args!("planes #{}: {}", self.commit_count, census)
                    )
                });
            }
        }
        DispatchResult::ok(Vec::new())
    }

    /// One line describing every KMS plane this device exposes: object id,
    /// type, framebuffer, CRTC, z-order, alpha and the source/CRTC rects.
    /// Inactive planes (`fb_id == 0`) are included so "no plane" is
    /// distinguishable from "a plane the daemon dropped". `zpos`/`alpha` are
    /// not exposed by this device (props.rs), so they print as `-`.
    #[must_use]
    fn plane_census_text(&self) -> String {
        let planes: [(u32, &str, PlaneState); 2] = [
            (PLANE_PRIMARY_ID, "primary", self.primary_state()),
            (PLANE_CURSOR_ID, "cursor", self.cursor_state()),
        ];
        let parts: Vec<String> = planes
            .iter()
            .map(|(id, ty, p)| {
                if p.fb_id == 0 {
                    format!("{}", format_args!("[{ty} id={id} fb=0 crtc={} zpos=- alpha=- **]", p.crtc_id))
                } else {
                    format!("{}", format_args!("[{ty} id={id} fb={} crtc={} zpos=- alpha=- src={}x{}+({},{}) crtc={}x{}+({},{})]",
                        p.fb_id,
                        p.crtc_id,
                        p.src_w >> 16,
                        p.src_h >> 16,
                        p.src_x >> 16,
                        p.src_y >> 16,
                        p.crtc_w,
                        p.crtc_h,
                        p.crtc_x,
                        p.crtc_y,))
                }
            })
            .collect();
        format!(
            "{}",
            format_args!("count={} {}", planes.len(), parts.join(" "))
        )
    }

    /// Decode the linearized extension into `(obj, prop, value)` triples.
    ///
    /// The wire layout is fixed-stride, so every element's offset is a
    /// closed-form function of the header, `count_objs` and the running flat
    /// index: the four scratch arrays the obvious decoder needs (`objs`,
    /// `counts`, `prop_ids`, `values`) are never materialized, and the only
    /// allocation left is the `sets` vector this returns.
    fn parse_atomic(
        &self,
        a: &DrmModeAtomic,
        payload: &[u8],
    ) -> Result<ParsedCommit, DispatchResult> {
        const HDR: usize = core::mem::size_of::<DrmModeAtomic>();
        let n = a.count_objs as usize;
        // Kernel caps the object count; mirror with a sane bound.
        if n == 0 || n > 64 {
            return Err(DispatchResult::err(errno::EINVAL));
        }
        // Section offsets, in wire order (module docs): u32 objs[n], u32
        // counts[n], u32 prop_ids[total], u64 values[total].
        let objs_at = HDR;
        let counts_at = objs_at + 4 * n;
        // Pass one: the per-object bound the old decoder applied element by
        // element, and the flat total it needed before it could size the rest
        // of the frame. Reading the counts implies the object array is present
        // (it sits before them), so no separate pass over it is needed here.
        let mut total = 0usize;
        let mut counts_off = counts_at;
        for _ in 0..n {
            let Some(c) = take_u32(payload, &mut counts_off) else {
                return Err(DispatchResult::err(errno::EINVAL));
            };
            if c > 64 {
                return Err(DispatchResult::err(errno::EINVAL));
            }
            total += c as usize;
        }
        let prop_ids_at = counts_at + 4 * n;
        let values_at = prop_ids_at + 4 * total;
        // `n <= 64` and every count <= 64 bound `total`, so neither offset can
        // overflow, and one length test decides what four element-wise reads
        // used to: a short frame is rejected before anything is resolved.
        if payload.len() < values_at + 8 * total {
            return Err(DispatchResult::err(errno::EINVAL));
        }
        let mut sets = Vec::with_capacity(total);
        let mut wants_fence = false;
        // Pass two: resolve in commit order, straight out of the payload. Every
        // read below is inside the span just checked, so a failure here is
        // unreachable in practice and stays an errno rather than a panic.
        let mut objs_off = objs_at;
        // Rewound for the second pass: the counts were read, not consumed.
        counts_off = counts_at;
        let mut prop_off = prop_ids_at;
        let mut value_off = values_at;
        for _ in 0..n {
            let Some(obj_id) = take_u32(payload, &mut objs_off) else {
                return Err(DispatchResult::err(errno::EINVAL));
            };
            let Some(count) = take_u32(payload, &mut counts_off) else {
                return Err(DispatchResult::err(errno::EINVAL));
            };
            for _ in 0..count {
                let Some(prop_id) = take_u32(payload, &mut prop_off) else {
                    return Err(DispatchResult::err(errno::EINVAL));
                };
                let Some(value) = take_u64(payload, &mut value_off) else {
                    return Err(DispatchResult::err(errno::EINVAL));
                };
                let Some(prop_index) = props::resolve(obj_id, prop_id) else {
                    self.diag(|| {
                        format!(
                            "{}",
                            format_args!("atomic: reject ENOENT unresolved prop obj={obj_id} prop=0x{prop_id:x}")
                        )
                    });
                    return Err(DispatchResult::err(errno::ENOENT));
                };
                if prop_index == props::P_PLANE_IN_FENCE_FD && value != u64::MAX {
                    wants_fence = true;
                }
                sets.push(PropSet {
                    obj_id,
                    prop_index,
                    value,
                });
            }
        }
        Ok(ParsedCommit {
            sets,
            flags: a.flags,
            user_data: a.user_data,
            wants_fence,
        })
    }

    /// Everything the kernel would check before touching state.
    fn validate_commit(&mut self, commit: &ParsedCommit) -> Result<(), i32> {
        // Immutable props can never be set.
        for s in &commit.sets {
            let (_, _, immutable) = props::PROPS[s.prop_index];
            if immutable {
                self.reject(|| {
                    format!(
                        "{}",
                        format_args!("atomic: reject EPERM immutable prop {} (idx {})",
                            props::PROPS[s.prop_index].0,
                            s.prop_index)
                    )
                });
                return Err(errno::EPERM);
            }
        }
        // MODESET-required changes need ALLOW_MODESET.
        let modeset = commit.sets.iter().any(|s| {
            matches!(
                s.prop_index,
                props::P_CRTC_MODE_ID | props::P_CRTC_ACTIVE | props::P_CONN_CRTC_ID
            )
        });
        if modeset && commit.flags & DRM_MODE_ATOMIC_ALLOW_MODESET == 0 {
            self.reject(|| "atomic: reject EINVAL modeset props without ALLOW_MODESET".to_string());
            return Err(errno::EINVAL);
        }
        // Referenced objects must exist, and enum/numeric values must be in
        // range — the same checks the legacy `OBJ_SETPROPERTY` path makes.
        for s in &commit.sets {
            if let Err(e) = self.validate_property(s.prop_index, s.value) {
                self.reject(|| {
                    format!(
                        "{}",
                        format_args!("atomic: reject errno={} invalid prop {} (idx {}) value={}",
                            e,
                            props::PROPS[s.prop_index].0,
                            s.prop_index,
                            s.value)
                    )
                });
                return Err(e);
            }
        }
        // A plane with an FB needs a CRTC; check post-commit state by
        // simulating onto copies.
        let mut primary = self.primary_state();
        let mut cursor = self.cursor_state();
        for s in &commit.sets {
            let plane = match s.obj_id {
                PLANE_PRIMARY_ID => &mut primary,
                PLANE_CURSOR_ID => &mut cursor,
                _ => continue,
            };
            apply_plane_prop_pub(plane, s.prop_index, s.value);
        }
        for plane in [&primary, &cursor] {
            if plane.fb_id != 0 && plane.crtc_id != CRTC_ID {
                self.reject(|| {
                    format!(
                        "{}",
                        format_args!("atomic: reject EINVAL fb={} without crtc (crtc_id={})",
                            plane.fb_id,
                            plane.crtc_id)
                    )
                });
                return Err(errno::EINVAL);
            }
        }
        self.fb_checks(&primary, &cursor)
    }

    /// The framebuffer-dependent half of a commit check.
    ///
    /// Split out of [`Device::validate_commit`] because a `TEST_ONLY` cache hit
    /// skips the property checks but must still run these two. `FB_ID` is
    /// excluded from the cache's digest — a new buffer every frame is exactly
    /// what the cache is for — so the buffers are the one part of the request a
    /// hit does not already know. Both checks are table lookups into
    /// `stores.fbs`; the parse, the range validations and the
    /// simulate-onto-copies pass are what the cache actually saves.
    ///
    /// `primary` and `cursor` are the **post-commit** plane states: the caller
    /// simulates them from the request, or, on a cache hit, takes the live state
    /// (which the last accepted commit already put there) and substitutes the
    /// ids this request names.
    fn fb_checks(&mut self, primary: &PlaneState, cursor: &PlaneState) -> Result<(), i32> {
        // The cursor plane takes a cursor-sized rectangle and nothing larger.
        // A client driving the cursor layer (GNCL) is also held to a
        // cursor-sized framebuffer: a game-sized buffer with a cropped source
        // rect is refused too, so libliftoff can never park the game there.
        let limit = self.cursor_limit();
        let fb_dims = self
            .stores
            .fbs
            .get(&cursor.fb_id)
            .map_or((0, 0), |fb| (fb.width, fb.height));
        let fb_too_big = self.cursor_layer_on() && (fb_dims.0 > limit || fb_dims.1 > limit);
        if cursor.fb_id != 0
            && (cursor.src_w >> 16 > limit
                || cursor.src_h >> 16 > limit
                || cursor.crtc_w > limit as i32
                || cursor.crtc_h > limit as i32
                || fb_too_big)
        {
            self.reject(|| {
                format!(
                    "{}",
                    format_args!("atomic: reject EINVAL cursor fb={} {}x{} src={}x{} crtc={}x{} exceeds {}x{}",
                        cursor.fb_id,
                        fb_dims.0,
                        fb_dims.1,
                        cursor.src_w >> 16,
                        cursor.src_h >> 16,
                        cursor.crtc_w,
                        cursor.crtc_h,
                        limit,
                        limit)
                )
            });
            return Err(errno::EINVAL);
        }
        // A framebuffer whose modifier the presenter cannot publish — a
        // compressed (UBWC) client image — is refused here, where libliftoff
        // tests a composition, and not at publish time. libliftoff answers an
        // EINVAL test by dropping that plane and testing again, so the frame
        // falls back to the composite path that has always served it. Deferring
        // the refusal to the presenter is what turns it into a black window:
        // the row copy refuses the layout once per inode and then publishes
        // nothing for that inode for the rest of the session.
        // The line carries the buffer's identity, not just the verdict, because
        // the verdict alone could not answer the question the route turns on:
        // whether the refused buffer is one the daemon allocated (so an
        // `AHardwareBuffer` exists to publish, `wire.rs:195`) or one the client
        // allocated and only imported (so no AHB can exist and the direct route
        // is impossible for this title). The inode is what the app's own
        // `guest_inos=` sample is a list of, so the two lines can be read
        // against each other.
        let unpublishable = [(primary, "primary"), (cursor, "cursor")]
            .into_iter()
            .find_map(|(plane, name)| {
                let fb = self.stores.fbs.get(&plane.fb_id)?;
                if crate::foreign::publishable(fb) {
                    return None;
                }
                Some((name, plane.fb_id, fb.modifier[0], fb.pixel_format, fb.width, fb.height, fb.ino))
            });
        if let Some((name, fb_id, modifier, format, w, h, ino)) = unpublishable {
            self.reject(|| {
                format!(
                    "{}",
                    format_args!(
                        "atomic: reject EINVAL {name} fb={fb_id} {w}x{h} format={format:#x} \
                         modifier={modifier:#x} ino={ino} unreadable by the row copy"
                    )
                )
            });
            return Err(errno::EINVAL);
        }
        Ok(())
    }

    /// Answer a `TEST_ONLY` from the cache, or `None` to run the real checks.
    ///
    /// A hit is a request whose digest equals the last **accepted** commit's, so
    /// the properties are known-valid and the state they produce is the state
    /// the device is already in. What is left is the part that varies frame to
    /// frame — the buffers — which [`Device::fb_checks`] re-runs.
    ///
    /// `fd_in` is taken on a hit: the real path's `TEST_ONLY` branch closes the
    /// fence it was handed, and this one must not leak it.
    fn test_cache_answer(
        &mut self,
        payload: &[u8],
        a: &DrmModeAtomic,
        fd_in: &mut Option<RawFd>,
    ) -> Option<DispatchResult> {
        if !self.test_cache.on() {
            return None;
        }
        let Some(d) = digest_atomic(payload, a.flags) else {
            self.test_cache.miss();
            return None;
        };
        if !self.test_cache.hit(d.hash) {
            self.maybe_report_test_cache();
            return None;
        }
        // The fence/commit agreement check is not cached: it compares the
        // request against what actually arrived beside it.
        if d.wants_fence != fd_in.is_some() {
            if let Some(fd) = fd_in.take() {
                crate::close_fd(fd);
            }
            self.test_cache.invalidate();
            self.maybe_report_test_cache();
            return Some(DispatchResult::err(errno::EINVAL));
        }
        if let Some(fd) = fd_in.take() {
            crate::close_fd(fd);
        }
        let mut primary = self.primary_state();
        let mut cursor = self.cursor_state();
        if let Some(fb) = d.primary_fb {
            primary.fb_id = fb;
        }
        if let Some(fb) = d.cursor_fb {
            cursor.fb_id = fb;
        }
        if let Err(e) = self.fb_checks(&primary, &cursor) {
            // The verdict admitted a buffer it should not have: drop it so the
            // next attempt is validated in full and refused with its reason.
            self.test_cache.invalidate();
            self.maybe_report_test_cache();
            return Some(DispatchResult::err(e));
        }
        self.maybe_report_test_cache();
        Some(DispatchResult::ok(Vec::new()))
    }

    /// One ungated line per [`TEST_CACHE_LOG_EVERY`] test commits.
    ///
    /// Ungated for the same reason every other route probe is: the daemon runs
    /// inside `app.gamenative`, where a container's `GNDRM_LOG_*` never arrives,
    /// so a gated counter cannot be read on a device at all. `hits` is what the
    /// step is worth: a session whose requests change every frame reads near
    /// zero and the cache is doing nothing.
    fn maybe_report_test_cache(&self) {
        let seen = self.test_cache.seen();
        if seen == 0 || !seen.is_multiple_of(TEST_CACHE_LOG_EVERY) {
            return;
        }
        let (hits, misses) = self.test_cache.counts();
        let percent = (hits as f64) * 100.0 / (seen as f64);
        self.always_log(|| {
            format!(
                "{}",
                format_args!("atomic: test cache hits={hits} misses={misses} ({percent:.1}% of {seen})")
            )
        });
    }

    fn apply_commit(&mut self, commit: &ParsedCommit, fence_fd: Option<RawFd>) {
        // A switch the shim never took must not outlive its deadline. Every
        // commit is a tick, and it is the right one: the route decides whether
        // this commit presents at all, and a switch can only stall while the
        // client is still committing. A paused client stops ticking and keeps
        // its `Switching` state, which shows every commit — the same thing
        // `Composited` does — so nothing needs to expire while nothing is drawn.
        //
        // Guarded by the route itself, so the common `Composited` case is one
        // relaxed load and no clock read.
        if self.route.route() == Route::Switching {
            let (sec, usec) = self.now();
            let now_ns = u64::from(sec) * 1_000_000_000 + u64::from(usec) * 1_000;
            // Who could have acted on the verdict: a `CAP_ROUTE_NOTE`
            // subscriber. Asked here rather than inside `RouteState` so the
            // state machine stays pure and testable, and so the registry lock is
            // taken on this thread and nowhere else on the commit path.
            let shim_waiting = crate::pushes::wants(gndrm_uapi::wire::CAP_ROUTE_NOTE);
            if self.route.timeout(now_ns, shim_waiting).is_some() {
                self.always_log(|| {
                    format!(
                        "{}",
                        format_args!(
                            "direct: switch abandoned after {} ms of drawn frames (the shim \
                             never presented); compositing for the rest of the session",
                            crate::ROUTE_SWITCH_MAX_NS / 1_000_000
                        )
                    )
                });
            }
        }

        let old_primary_fb = self.primary_state().fb_id;

        for s in &commit.sets {
            self.apply_property(s.obj_id, s.prop_index, s.value);
        }
        let crtc_on = self.crtc_state().active;
        let new_fb = self.primary_state().fb_id;

        // Publish only when the primary FB changed under an active CRTC — the
        // kernel does not re-present an unchanged plane on a re-commit.
        //
        // Resolve the buffer first, because the route needs its identity to
        // decide *whether* to publish: on the direct route a commit naming the
        // buffer the route already put on the panel carries nothing new, so it
        // is answered with a flip event and no publish. That is a fully loaded
        // composer still committing at the guest's own rate (353/s on the
        // measured title) while the panel shows 121 — the coalescing gamescope
        // did at its paint stage has to happen here instead.
        let fbs = &self.stores.fbs;
        let fb = (crtc_on && new_fb != 0).then(|| fbs.get(&new_fb).cloned()).flatten();
        let gem = fb.as_ref().and_then(|fb| {
            fb.handles
                .first()
                .copied()
                .filter(|h| *h != 0)
                .and_then(|h| {
                    self.stores
                        .gems
                        .get(&h)
                        .or_else(|| self.stores.gems_closed.get(&h))
                })
        });
        let ino = gem.map(|gem| gem.ino);

        let redundant = self.route.suppresses(ino);
        let publish = fb.is_some() && new_fb != old_primary_fb && !redundant;
        if redundant && !self.route_logged_suppress {
            self.route_logged_suppress = true;
            self.always_log(|| {
                format!(
                    "{}",
                    format_args!("direct: suppressing re-commits of the published buffer (ino={ino:?})")
                )
            });
        }

        let fb = if publish { fb } else { None };
        let src_fd = gem.and_then(|gem| {
            // SAFETY: `gem.fd` is the store's live duplicate; the new
            // descriptor is owned by the job.
            let fd = unsafe { libc::fcntl(gem.fd, libc::F_DUPFD_CLOEXEC, 0) };
            (fd >= 0).then_some(fd)
        });
        // Inodes still backed by a GEM object — the presenter's retire signal
        // ("client stopped importing"). The pool reuses a retired buffer only
        // once the presenter has reported the frame's completion (see
        // `scanout`).
        // Inodes still backed by a GEM object — the presenter's retire signal
        // ("client stopped importing"). The object store keeps this set
        // reference-counted and cached (`Stores::live_inos`), so an unchanged
        // membership costs an `Arc` clone instead of a walk of both tables.
        let live_inos = self.stores.live_inos();
        let plane = self.primary_state();

        // Real GEM semantics: the buffer is in-flight from commit until its
        // flip event fires; the worker clears it when it emits the event.
        if let Some(fb) = &fb {
            self.mark_in_flight(fb.id);
        }

        // The flip event is built at commit time with its sequence and
        // user_data; the worker stamps the claimed vblank and emits it with the
        // publish.
        let event = if commit.flags & DRM_MODE_PAGE_FLIP_EVENT != 0 {
            let (sec, usec) = self.now();
            let seq = self.next_flip_sequence();
            Some(DrmEventVblank {
                base: DrmEvent {
                    ty: DRM_EVENT_FLIP_COMPLETE,
                    length: core::mem::size_of::<DrmEventVblank>() as u32,
                },
                user_data: commit.user_data,
                tv_sec: sec,
                tv_usec: usec,
                sequence: seq,
                crtc_id: CRTC_ID,
            })
        } else {
            None
        };

        let (cursor, cursor_src_fd) = self.cursor_change(crtc_on);

        self.queue_commit(CommitJob {
            fb,
            plane,
            ino,
            src_fd,
            live_inos,
            fence: fence_fd,
            event,
            cursor,
            cursor_src_fd,
        });
    }

    /// The cursor plane's change in the commit just applied, for a client
    /// driving the cursor layer: the update for the presenter plus a duplicate
    /// of the cursor buffer's dma-buf (owned by the job). `(None, None)` when
    /// the client has no cursor layer or the visible cursor did not change, so
    /// a commit that only re-flips the primary plane never touches the cursor
    /// layer and a cursor-only commit touches nothing else.
    ///
    /// The change key is the plane state plus the buffer's identity and
    /// layout: a new cursor image can reuse a freed framebuffer id, never a
    /// live dma-buf.
    fn cursor_change(&mut self, crtc_on: bool) -> (Option<CursorUpdate>, Option<RawFd>) {
        if !self.cursor_layer_on() {
            return (None, None);
        }
        let plane = self.cursor_state();
        let fb = (crtc_on && plane.fb_id != 0 && plane.crtc_id == CRTC_ID)
            .then(|| self.stores.fbs.get(&plane.fb_id).cloned())
            .flatten();
        let gem = fb.as_ref().and_then(|fb| {
            fb.handles
                .first()
                .copied()
                .filter(|h| *h != 0)
                .and_then(|h| {
                    self.stores
                        .gems
                        .get(&h)
                        .or_else(|| self.stores.gems_closed.get(&h))
                })
        });
        let ino = gem.map(|g| g.ino);
        let key = fb.as_ref().map(|fb| CursorKey {
            plane: plane.clone(),
            ino: ino.unwrap_or(0),
            layout: (
                fb.width,
                fb.height,
                fb.pixel_format,
                fb.pitches[0],
                fb.offsets[0],
            ),
        });
        if key == self.presented_cursor {
            return (None, None);
        }
        let src_fd = gem.and_then(|gem| {
            // SAFETY: `gem.fd` is the store's live duplicate; the new
            // descriptor is owned by the job.
            let fd = unsafe { libc::fcntl(gem.fd, libc::F_DUPFD_CLOEXEC, 0) };
            (fd >= 0).then_some(fd)
        });
        self.presented_cursor = key;
        (Some(CursorUpdate { fb, plane, ino }), src_fd)
    }

    /// Validate a writable property's value the way the kernel would — a
    /// referenced id must exist, an enum value must be in the list. Shared by
    /// the atomic path ([`Self::validate_commit`]) and the legacy
    /// `OBJ_SETPROPERTY` path so both reject the same input.
    ///
    /// # Errors
    /// The errno the client sees: `EINVAL` for an out-of-range enum/range
    /// value, `ENOENT` for a reference to a non-existent object.
    pub(crate) fn validate_property(&self, index: usize, value: u64) -> Result<(), i32> {
        use props::*;
        match index {
            P_CONN_COLORSPACE => {
                if enum_contains(index, value) {
                    Ok(())
                } else {
                    Err(errno::EINVAL)
                }
            }
            P_CONN_HDR_METADATA => {
                // 0 clears it; otherwise it must name a live property blob
                // (gamescope's `hdr_output_metadata`).
                if value == 0 || self.stores().blobs.contains_key(&(value as u32)) {
                    Ok(())
                } else {
                    Err(errno::ENOENT)
                }
            }
            P_CONN_CRTC_ID | P_PLANE_CRTC_ID => {
                if value == 0 || value == u64::from(CRTC_ID) {
                    Ok(())
                } else {
                    Err(errno::ENOENT)
                }
            }
            P_CRTC_MODE_ID => {
                if value == 0 || self.stores().blobs.contains_key(&(value as u32)) {
                    Ok(())
                } else {
                    Err(errno::ENOENT)
                }
            }
            P_PLANE_FB_ID => {
                if value == 0 || self.stores().fbs.contains_key(&(value as u32)) {
                    Ok(())
                } else {
                    Err(errno::ENOENT)
                }
            }
            P_CRTC_ACTIVE => {
                if value > 1 {
                    Err(errno::EINVAL)
                } else {
                    Ok(())
                }
            }
            _ => Ok(()),
        }
    }

    /// Apply one already-validated property to software state.
    pub(crate) fn apply_property(&mut self, obj_id: u32, index: usize, value: u64) {
        use props::*;
        match obj_id {
            CONNECTOR_ID => match index {
                P_CONN_CRTC_ID => self.set_conn_crtc(value as u32),
                P_CONN_COLORSPACE => self.set_conn_colorspace(value),
                P_CONN_HDR_METADATA => self.set_conn_hdr_metadata(value),
                _ => {}
            },
            CRTC_ID => match index {
                P_CRTC_ACTIVE => self.set_crtc_active(value != 0),
                P_CRTC_MODE_ID => self.set_crtc_mode(value as u32),
                _ => {}
            },
            PLANE_PRIMARY_ID | PLANE_CURSOR_ID => {
                let idx = usize::from(obj_id == PLANE_CURSOR_ID);
                self.apply_plane(idx, index, value);
            }
            _ => {}
        }
    }
}

/// Apply one property to a plane state (shared by validate/apply paths).
pub(crate) fn apply_plane_prop_pub(
    plane: &mut crate::objects::PlaneState,
    index: usize,
    value: u64,
) {
    use props::*;
    match index {
        P_PLANE_FB_ID => plane.fb_id = value as u32,
        P_PLANE_CRTC_ID => plane.crtc_id = value as u32,
        P_PLANE_SRC_X => plane.src_x = value as u32,
        P_PLANE_SRC_Y => plane.src_y = value as u32,
        P_PLANE_SRC_W => plane.src_w = value as u32,
        P_PLANE_SRC_H => plane.src_h = value as u32,
        P_PLANE_CRTC_X => plane.crtc_x = value as u32 as i32,
        P_PLANE_CRTC_Y => plane.crtc_y = value as u32 as i32,
        P_PLANE_CRTC_W => plane.crtc_w = value as u32 as i32,
        P_PLANE_CRTC_H => plane.crtc_h = value as u32 as i32,
        P_PLANE_IN_FENCE_FD => {} // consumed, not state
        _ => {}
    }
}

/// Is `fd` poll-ready (readable)? Used to honour the NONBLOCK contract without
/// stalling the serve thread: a signalled fence is an eventfd holding a count,
/// and any regular fd (a sync_file) is readable once its fence fires.
fn fence_ready(fd: RawFd) -> bool {
    let mut pfd = libc::pollfd {
        fd,
        events: libc::POLLIN,
        revents: 0,
    };
    // SAFETY: one valid pollfd, zero timeout.
    let n = unsafe { libc::poll(&mut pfd, 1, 0) };
    n > 0 && pfd.revents & libc::POLLIN != 0
}
