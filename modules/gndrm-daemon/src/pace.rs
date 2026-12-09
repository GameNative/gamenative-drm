//! Present pacing for the direct route.
//!
//! The composited route publishes once per gamescope paint, and gamescope paints
//! once per panel period however fast the guest commits: the measured session
//! took 353 commits/s and published 120.8/s. The direct route has no paint stage,
//! so without this it would publish at the guest's own rate — 2.9x the binder
//! traffic, two thirds of every frame discarded by `SurfaceFlinger`, and every
//! one of those publishes arming a release watch.
//!
//! So at most one publish per latch point, and a frame that arrives inside a
//! period already published in waits for the next one.
//!
//! **Every dropped frame must be answered.** The pool is three deep, and a slot
//! stays parked until its ticket comes back as a `BufferReleased`. A frame this
//! module replaces without reporting it therefore costs a slot for the rest of
//! the session's park timeout, and three of them starve the pool. That is why
//! [`Admit`] carries the replaced frame rather than only counting it: the caller
//! owes it a release note, and the shape of the return type is what makes that
//! impossible to forget.
//!
//! The state is deliberately free of IO, fds and clocks: the caller passes `now`
//! and the panel period, and gets a decision. That is what makes the rules
//! testable on the host, where the presenter's own crate
//! (`gndrm-android`) compiles to nothing — it is `#![cfg(target_os = "android")]`,
//! so no test in it exists on a build machine.

/// One frame the direct route wants on the panel.
///
/// No descriptor: the request is sent after the slot's render fence has been
/// waited, so the buffer is already complete (`wire::PRESENT_REQ_HAS_FENCE` is
/// reserved for a producer that can export a fence).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DirectFrame {
    /// The scan-out inode of the buffer to publish.
    pub ino: u64,
    /// The shim's ticket for this frame: the key its release note carries.
    pub ticket: u64,
    /// The guest's present id, 0 when it chained none.
    pub id: u64,
}

impl DirectFrame {
    #[must_use]
    pub fn new(ino: u64, ticket: u64, id: u64) -> Self {
        Self { ino, ticket, id }
    }
}

/// What [`DirectPace::admit`] decided about one present request.
///
/// Both variants carry `stale`: the frame this one displaced, whose slot must be
/// answered with a release note before it can come back. `None` when nothing was
/// displaced, which is every request in a capped session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Admit {
    /// Publish `frame` now; the latch point advances by one period when the
    /// caller reports the publish succeeded.
    ///
    /// `stale` was waiting for this latch point and is now too old to show —
    /// publishing it instead would add a full period of latency to every frame
    /// under overproduction, for no benefit: the newer frame is complete and
    /// describes the same pixels earlier.
    Publish {
        frame: DirectFrame,
        stale: Option<DirectFrame>,
    },
    /// Too soon: `frame` waits for the next latch point, replacing whatever was
    /// waiting. That predecessor is `stale`.
    Hold { stale: Option<DirectFrame> },
}

/// How far ahead of a latch a publish must go out.
///
/// **The measured picture, and it is not the one the first two rules assumed.**
/// Swept on Odin 3 at 120 Hz with `dumpsys SurfaceFlinger --latency` (10 s per arm,
/// 1150-1210 unique latches each, `--latency-clear` before every arm; see
/// `DESIGN.md` §9.8 for the instrument's own bugs, which had to be fixed first):
///
/// ```text
/// lead     100us  500us  1000us  2000us  3000us  4000us  5000us  6000us  7000us
/// doubled   0.0%   0.0%    0.0%    0.0%    3.7%   17.3%    0.2%   0.0%    0.0%
/// latches   121.1  121.1   121.0   120.9   116.8   103.2   120.9  121.1   121.1
/// ```
///
/// Two clean regions and one bad one, centred on `0.48 * period` and reproducible
/// (17.3 %, 17.9 %, 18.6 % on three separate arms at 4 ms). The first default was
/// `period / 2` — the middle of it — which is why a rule that looked obviously
/// right measured 19-24 % doubled latches on device.
///
/// **The mechanism is not established.** What follows from the numbers is only
/// where *not* to put the lead, so the rule stays at `period / 8`: it is in the
/// near clean region at every refresh rate a handheld uses, and it has the most
/// margin to the band on both sides (1.9 ms below it, 1.9 ms above at 120 Hz,
/// against 1.2 ms for the far clean region). Display latency does not separate the
/// two regions — `present - posted` read 13.6-15.1 ms across every arm, which is
/// more arm-to-arm noise than signal.
///
/// A second constraint that seemed obviously true — that the lead must exceed the
/// request spacing, because the pace publishes on the first request after the gate
/// — is **contradicted** by the same sweep: 1 ms of lead with a 5.4 ms request
/// spacing reads 0.0 %. The spacing is therefore not consulted.
#[must_use]
pub fn lead_ns(period_ns: u64) -> u64 {
    if period_ns == 0 {
        return 0;
    }
    // Never so long that the gate would still be open when the latch it aims at
    // arrives: at worst the publish needs a moment to be composed.
    let ceiling = period_ns.saturating_sub(period_ns / 6).max(1_000_000);
    let lead = (period_ns / 8).clamp(1_000_000, ceiling);
    // Keep clear of the dead band. `period / 8` cannot land inside it at any
    // refresh rate, but the guard is the reason a future tuning of the divisor
    // cannot reintroduce the defect: 3 ms of lead — what a 4 ms request spacing
    // used to produce — is the worst measured value.
    let band_lo = period_ns * 36 / 100;
    let band_hi = period_ns * 55 / 100;
    if (band_lo..=band_hi).contains(&lead) {
        return (period_ns * 70 / 100).clamp(1_000_000, ceiling);
    }
    lead
}

/// The instant the next publish may go out.
///
/// With a measured latch grid this is **the next latch minus [`lead_ns`]**, taken
/// from the grid rather than from the last publish. That is the whole point:
/// anchoring to the grid means a publish that lands late is corrected by the next
/// gate instead of dragging every later publish with it.
///
/// `grid` is `(anchor_ns, period_ns)` from `gndrm_daemon::vblank::display_grid`.
/// `None`, or a grid with no period, degrades to one period from `now_ns` — the
/// behaviour before the grid was consulted, and correct for a caller that has no
/// latch measurement. A zero `period_ns` means the rate is unknown: `0`, which
/// `admit` reads as "never block".
#[must_use]
pub fn gate(now_ns: u64, period_ns: u64, grid: Option<(u64, u64)>) -> u64 {
    gate_with_lead(now_ns, period_ns, lead_ns(period_ns), grid)
}

/// [`gate`] with the lead given rather than derived.
///
/// The lead is the one number that has to be found by measurement rather than
/// computed — the grid's anchor is a Choreographer deadline, not the panel's latch,
/// so how far ahead of it a publish must go is an offset nobody knows a priori.
/// Exposing it lets one build be swept from a system property instead of costing a
/// build and an install per value.
pub fn gate_with_lead(now_ns: u64, period_ns: u64, lead: u64, grid: Option<(u64, u64)>) -> u64 {
    if period_ns == 0 {
        return 0;
    }
    let Some((anchor_ns, grid_period_ns)) = grid.filter(|(_, p)| *p != 0) else {
        return now_ns.saturating_add(period_ns);
    };
    // The first grid instant at or after `now + lead`, less the lead: the publish
    // goes out before that latch with the same margin. `i128` because the offset
    // can be negative for a grid anchored in the future.
    let target = i128::from(now_ns) + i128::from(lead);
    let p = i128::from(grid_period_ns);
    let off = target - i128::from(anchor_ns);
    let k = off.div_euclid(p) + i128::from(off.rem_euclid(p) != 0);
    let latch = i128::from(anchor_ns) + k * p;
    // Strictly in the future, always. `on_published` takes a *duration*, and a
    // duration of 0 is its "the rate is unknown, never block" value — so a gate
    // that has already arrived has to be nudged rather than passed through, or
    // one on-time publish would switch the coalescer off for the session.
    let gate = ((latch - i128::from(lead)).max(0) as u64).max(now_ns.saturating_add(1));
    // And never more than one period ahead. A grid whose period disagrees with the
    // reported one — a stale anchor, a mode the grid has not caught up with — must
    // not be able to hold publishing for longer than the coalescer itself would.
    gate.min(now_ns.saturating_add(period_ns))
}

/// At most one publish per panel period, with every dropped frame reported.
///
/// Two-phase by necessity: the caller owns the publish, which can fail (no
/// publish surface, an inode the pool does not own, a transaction that could not
/// be built). [`DirectPace::admit`] therefore decides and takes the frame out of
/// the queue, and the caller reports the outcome with
/// [`DirectPace::on_published`] or [`DirectPace::on_failed`] — because a failed
/// publish must *not* advance the latch point, or one bad frame delays the next
/// good one by a period for nothing.
#[derive(Debug, Default)]
pub struct DirectPace {
    /// The frame waiting for the next latch point. Its ticket is unanswered.
    pending: Option<DirectFrame>,
    /// `CLOCK_MONOTONIC` ns of the next allowed publish; 0 before the first, and
    /// 0 forever when no panel period is known (see [`DirectPace::on_published`]).
    next_latch_ns: u64,
    /// Frames put on the panel.
    published: u64,
    /// Frames this module replaced before they could be shown. Every one of them
    /// was handed back to the caller as `stale`.
    superseded: u64,
    /// Frames whose publish the caller reported failed. Not the same as
    /// `superseded`: those reached the presenter, these did not.
    failed: u64,
}

impl DirectPace {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Forget everything: a new session, or a new layer to publish on.
    pub fn reset(&mut self) {
        *self = Self::default();
    }

    /// Decide what to do with `frame`, arriving at `now_ns`.
    ///
    /// `period_ns` is the panel's period now. **Zero means the rate is not known
    /// yet** (neither the measured latch grid nor the panel's declared rate), and
    /// this then publishes every frame rather than guess: coalescing against an
    /// invented period would drop frames on a panel it might not match, and the
    /// uncoalesced path is the behaviour the composited route already has.
    ///
    /// The frame is consumed on both arms: `Hold` keeps it, `Publish` hands it
    /// back. Neither leaves it in two places.
    pub fn admit(&mut self, frame: DirectFrame, now_ns: u64, period_ns: u64) -> Admit {
        if period_ns != 0 && now_ns < self.next_latch_ns {
            let stale = self.pending.replace(frame);
            if stale.is_some() {
                self.superseded = self.superseded.wrapping_add(1);
            }
            return Admit::Hold { stale };
        }
        let stale = self.pending.take();
        if stale.is_some() {
            self.superseded = self.superseded.wrapping_add(1);
        }
        Admit::Publish { frame, stale }
    }

    /// The frame was put on the panel at `now_ns`: block publishing for `block_ns`.
    ///
    /// A zero `block_ns` leaves the latch point open, so an unknown rate degrades
    /// to one publish per request instead of to a stall.
    ///
    /// `block_ns` is *not* the panel period when the caller knows the panel's
    /// latch grid: it is the distance from this publish to the instant the next
    /// one may go out, which [`gate`] computes. Blocking exactly one period from
    /// the publish instant — what this did before the grid was consulted — makes
    /// the lateness of every publish permanent: a frame that lands 3 ms after its
    /// latch pushes every later publish 3 ms late with it, and the panel misses a
    /// latch whenever that accumulated offset crosses a vsync.
    pub fn on_published(&mut self, now_ns: u64, block_ns: u64) {
        self.published = self.published.wrapping_add(1);
        if block_ns != 0 {
            self.next_latch_ns = now_ns.saturating_add(block_ns);
        }
    }

    /// The frame did not reach the panel.
    ///
    /// The latch point is deliberately **not** advanced: nothing went out, so the
    /// next request is free to publish at once. Advancing here would turn one
    /// bad frame into a dropped period.
    pub fn on_failed(&mut self) {
        self.failed = self.failed.wrapping_add(1);
    }

    /// The frame waiting for the next latch point, if any.
    #[must_use]
    pub fn pending(&self) -> Option<DirectFrame> {
        self.pending
    }

    /// Frames put on the panel.
    #[must_use]
    pub fn published(&self) -> u64 {
        self.published
    }

    /// Frames replaced before they could be shown.
    #[must_use]
    pub fn superseded(&self) -> u64 {
        self.superseded
    }

    /// Frames whose publish the caller reported failed.
    #[must_use]
    pub fn failed(&self) -> u64 {
        self.failed
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The panel the design is measured against: 120 Hz, 8.33 ms.
    const PERIOD: u64 = 8_333_333;
    /// One frame at the guest's measured 353/s.
    const OVERPRODUCED: u64 = 2_833_000;

    fn frame(n: u64) -> DirectFrame {
        DirectFrame::new(1_000 + n, n, 0)
    }

    /// Drive the pace over a stream, reporting every publish as successful, and
    /// return `(published, superseded, pending, stale)` — the stale frames in the
    /// order they were displaced.
    fn drive(period: u64, interval: u64, count: u64) -> (u64, u64, bool, Vec<DirectFrame>) {
        let mut pace = DirectPace::new();
        let mut stale = Vec::new();
        for n in 0..count {
            let now = n * interval;
            match pace.admit(frame(n), now, period) {
                Admit::Publish { stale: s, .. } => {
                    stale.extend(s);
                    pace.on_published(now, period);
                }
                Admit::Hold { stale: s } => stale.extend(s),
            }
        }
        (
            pace.published(),
            pace.superseded(),
            pace.pending().is_some(),
            stale,
        )
    }

    /// The panel period this module's tests use: 8.33 ms, 120 Hz.
    const GRID: u64 = 8_333_333;

    #[test]
    fn a_gate_without_a_grid_blocks_one_period() {
        assert_eq!(gate(1_000, GRID, None), 1_000 + GRID);
        assert_eq!(gate(0, 0, None), 0, "an unknown rate never blocks");
        assert_eq!(
            gate(5_000, GRID, Some((0, 0))),
            5_000 + GRID,
            "a grid with no period is no grid"
        );
    }

    #[test]
    fn a_gate_lands_a_lead_before_the_next_latch() {
        // Anchored on 0, so the latches are 0, GRID, 2*GRID...
        let lead = lead_ns(GRID);
        assert_eq!(lead, GRID / 8, "an eighth of a period when the spacing is unknown");

        // A request arriving with a lead still to spare catches this latch.
        assert_eq!(gate(0, GRID, Some((0, GRID))), GRID - lead);
        assert_eq!(gate(GRID - lead - 1, GRID, Some((0, GRID))), GRID - lead);
        // One nanosecond later that latch's window has shut, so the publish aims
        // at the next one — but it is let through at once, not a period later.
        assert_eq!(gate(GRID - lead, GRID, Some((0, GRID))), GRID - lead + 1);
        // Inside the lead window, and on a latch, both wait for the next latch.
        assert_eq!(gate(GRID - 1_000_000, GRID, Some((0, GRID))), 2 * GRID - lead);
        assert_eq!(gate(GRID, GRID, Some((0, GRID))), 2 * GRID - lead);
        assert_eq!(gate(GRID + 100_000, GRID, Some((0, GRID))), 2 * GRID - lead);
    }

    /// The gate always names an instant a lead before a latch, whatever phase the
    /// request arrives at. This is the property the fix exists for: the publish is
    /// placed relative to the panel, not relative to the previous publish.
    #[test]
    fn every_arrival_phase_gates_a_lead_before_a_latch() {
        let lead = lead_ns(GRID);
        for phase in (0..GRID).step_by(37_000) {
            let now = 3 * GRID + phase;
            let g = gate(now, GRID, Some((0, GRID)));
            let latch = g + lead;
            assert_eq!(
                latch % GRID,
                0,
                "phase {phase}: the gate is not a lead before a latch"
            );
            assert!(g > now, "phase {phase}: the gate {g} is not in the future");
        }
    }

    /// A rule that looked obviously right and was **contradicted** by measurement:
    /// the pace publishes on the first request at or after the gate, so it seemed
    /// certain the lead had to exceed the request spacing or the publish window
    /// would straddle the latch. The sweep says otherwise — 1 ms of lead with a
    /// 5.4 ms spacing reads 0.0 % doubled — so the lead does not consult it.
    ///
    /// This test pins the *conclusion*, not the reasoning: the lead is a function
    /// of the period alone.
    #[test]
    fn the_lead_does_not_depend_on_the_request_spacing() {
        let lead = lead_ns(GRID);
        assert_eq!(lead, GRID / 8);
        // Shorter than the 4.2-5.4 ms spacings this route actually sees, and still
        // the measured-best region.
        assert!(lead < 4_200_000);
    }

    /// The rule's third constraint, and the one a plausible-looking rule failed:
    /// a lead inside the dead band misses the vsync it aimed at. Every spacing a
    /// guest can plausibly produce must therefore land outside it.
    #[test]
    fn no_derived_lead_lands_in_the_dead_band() {
        let lo = GRID * 36 / 100;
        let hi = GRID * 55 / 100;
        // Every refresh rate a handheld plausibly reports.
        for period in (5_000_000..=17_000_000).step_by(250_000) {
            let lead = lead_ns(period);
            let (plo, phi) = (period * 36 / 100, period * 55 / 100);
            assert!(
                !(plo..=phi).contains(&lead),
                "period {period} gives a lead of {lead}, inside its dead band {plo}..{phi}"
            );
        }
        // And the band is real in this panel's numbers: 4 ms, the worst measured
        // value, is inside it — which is why 2 ms and 6 ms are the good answers.
        assert!((lo..=hi).contains(&4_000_000));
        assert!(!(lo..=hi).contains(&2_000_000));
        assert!(!(lo..=hi).contains(&6_000_000));
    }

    /// A lead can never be so long that the gate closes after the latch it aims
    /// at, which would make the pace wait a period for a frame it could have sent.
    #[test]
    fn the_lead_leaves_room_to_compose() {
        let lead = lead_ns(GRID);
        assert!(lead < GRID, "lead {lead} must leave a compose margin inside the period");
        assert!(lead_ns(GRID) < GRID);
        // A period too short for any margin still yields a usable lead.
        assert!(lead_ns(1_000_000) <= 1_000_000);
    }

    /// A grid that disagrees with the reported period must not be able to stall
    /// publishing for longer than one period: a stale anchor is a plausible
    /// failure and a frozen panel is the worst outcome this module can cause.
    #[test]
    fn a_disagreeing_grid_cannot_stall_publishing_past_one_period() {
        // A grid whose own period is ten times the reported one, anchored ahead.
        let now = 1_000_000;
        assert_eq!(
            gate(now, GRID, Some((now + 5 * GRID, 10 * GRID))),
            now + GRID,
            "the gate is clamped to one reported period"
        );
        // And one anchored in the far past behaves the same way.
        assert_eq!(
            gate(now, GRID, Some((0, 10 * GRID))),
            now + GRID,
        );
    }

    #[test]
    fn a_gate_never_names_the_past() {
        // A grid whose anchor is far behind still yields a future instant.
        let now = 1_000_000_000;
        let g = gate(now, GRID, Some((7, GRID)));
        assert!(g > now, "gate {g} must be after {now}");
        // And a grid anchored in the future does too.
        let g = gate(now, GRID, Some((now + 10 * GRID, GRID)));
        assert!(g > now, "gate {g} must be after {now}");
        // Every phase of a period gives a future instant.
        for d in (0..GRID).step_by(211_111) {
            let g = gate(now + d, GRID, Some((3, GRID)));
            assert!(g > now + d, "phase {d}: gate {g} is not after {}", now + d);
        }
    }

    /// The defect this function exists for: a publish that lands late must be
    /// corrected by the next gate, not inherit its lateness forever.
    #[test]
    fn a_late_publish_does_not_push_every_later_one() {
        // The grid runs at GRID from 0. Every publish lands 3 ms after its latch.
        let lateness = 3_000_000u64;
        let mut gates = Vec::new();
        for k in 0..4u64 {
            let publish = k * GRID + lateness;
            gates.push(gate(publish, GRID, Some((0, GRID))));
        }
        // Each gate is the same phase of a later period, so the lateness never
        // accumulates: every publish lands 3 ms after a latch, for ever.
        for (k, g) in gates.iter().enumerate() {
            let k = k as u64;
            assert_eq!(*g, (k + 1) * GRID - lead_ns(GRID), "gate {k} drifted");
        }
        // Period-anchored instead — `now + period` — the same publish would walk
        // 3 ms later every period until it crossed a vsync and missed a latch.
        let mut lateness_of = Vec::new();
        for k in 0..4u64 {
            let next = k * GRID + lateness + GRID;
            lateness_of.push(next - (k + 1) * GRID);
        }
        assert_eq!(
            lateness_of,
            vec![lateness; 4],
            "period anchoring keeps the lateness, which is why the grid is consulted"
        );
    }

    /// A session at exactly the panel rate publishes every frame: the cap is what
    /// the route is for, and losing a frame there would be a regression the
    /// coalescer itself caused.
    #[test]
    fn a_capped_stream_publishes_every_frame() {
        let mut pace = DirectPace::new();
        for n in 0..600u64 {
            let now = n * PERIOD;
            match pace.admit(frame(n), now, PERIOD) {
                Admit::Publish { stale, .. } => {
                    assert_eq!(stale, None, "nothing is dropped at the panel rate");
                    pace.on_published(now, PERIOD);
                }
                Admit::Hold { stale } => panic!("frame {n} was held ({stale:?}) at the panel rate"),
            }
        }
        assert_eq!(pace.published(), 600);
        assert_eq!(pace.superseded(), 0);
        assert_eq!(pace.pending(), None);
    }

    /// The measured session: 353 requests/s against a 121 Hz panel publishes
    /// about one in three, and the rest are reported, not merely counted.
    ///
    /// The achieved rate reads a little under the panel's, and that is the
    /// quantisation of the rule rather than a loss: a publish can only happen
    /// when a request arrives, and three requests span 8.50 ms against an
    /// 8.33 ms period, so the cadence lands on every third request. Nothing is
    /// dropped that could have been shown.
    #[test]
    fn an_overproducing_stream_publishes_at_the_panel_rate() {
        let count = 3_530u64;
        let (published, superseded, pending, stale) = drive(PERIOD, OVERPRODUCED, count);
        assert_eq!(
            stale.len() as u64,
            superseded,
            "every frame this module dropped was handed back"
        );
        // Nothing vanishes: each frame reached the panel, was reported, or is
        // still waiting for the next latch point (the last one, at end of stream).
        assert_eq!(published + superseded + u64::from(pending), count);

        // Coalescing happened: far fewer publishes than requests.
        assert!(
            published < count / 2,
            "published {published} of {count} — no coalescing"
        );
        // And it lands on the panel's cadence, within the quantisation above.
        let span_ns = (count - 1) * OVERPRODUCED;
        let rate_hz = published as f64 * 1e9 / span_ns as f64;
        let panel_hz = 1e9 / PERIOD as f64;
        assert!(
            (panel_hz * 0.94..=panel_hz * 1.02).contains(&rate_hz),
            "published {rate_hz:.1} Hz against a {panel_hz:.1} Hz panel"
        );
    }

    /// **The starvation rule.** A three-deep pool with a slot parked on every
    /// request: if a replaced frame were not answered, the fourth request would
    /// have nowhere to write.
    #[test]
    fn a_three_deep_pool_never_starves() {
        const POOL: usize = 3;
        let mut pace = DirectPace::new();
        let mut parked = 0usize;
        for n in 0..3_530u64 {
            let now = n * OVERPRODUCED;
            assert!(
                parked < POOL,
                "pool starved at request {n}: {parked} slots parked and none free"
            );
            parked += 1;
            match pace.admit(frame(n), now, PERIOD) {
                Admit::Publish { stale, .. } => {
                    // The publish and its replacement both come back.
                    parked -= usize::from(stale.is_some());
                    pace.on_published(now, PERIOD);
                    parked -= 1;
                }
                Admit::Hold { stale } => {
                    parked -= usize::from(stale.is_some());
                }
            }
        }
        // The frame still waiting holds its slot, and only that one.
        assert_eq!(parked, usize::from(pace.pending().is_some()));
    }

    /// The newest frame wins at the latch point. Publishing the waiting one
    /// instead would put a full period of latency on every overproduced frame.
    #[test]
    fn the_newest_frame_is_published_at_the_latch_point() {
        let mut pace = DirectPace::new();
        assert_eq!(
            pace.admit(frame(0), 0, PERIOD),
            Admit::Publish {
                frame: frame(0),
                stale: None
            }
        );
        pace.on_published(0, PERIOD);

        // Two frames inside the period: the first is replaced by the second.
        assert_eq!(
            pace.admit(frame(1), 1_000_000, PERIOD),
            Admit::Hold { stale: None }
        );
        assert_eq!(
            pace.admit(frame(2), 2_000_000, PERIOD),
            Admit::Hold {
                stale: Some(frame(1))
            }
        );
        assert_eq!(pace.pending(), Some(frame(2)));

        // The next period: the newest frame goes out, the waiting one is dropped.
        let late = PERIOD + 1;
        assert_eq!(
            pace.admit(frame(3), late, PERIOD),
            Admit::Publish {
                frame: frame(3),
                stale: Some(frame(2))
            }
        );
        assert_eq!(pace.pending(), None);
        assert_eq!(pace.superseded(), 2);
    }

    /// A publish that did not happen must not cost the next one a period: the
    /// latch point only moves when something reached the panel.
    #[test]
    fn a_failed_publish_does_not_advance_the_latch() {
        let mut pace = DirectPace::new();
        assert!(matches!(
            pace.admit(frame(0), 0, PERIOD),
            Admit::Publish { .. }
        ));
        pace.on_failed();
        assert_eq!(pace.failed(), 1);
        assert_eq!(pace.published(), 0);

        // One millisecond later — inside a period that never started.
        assert_eq!(
            pace.admit(frame(1), 1_000_000, PERIOD),
            Admit::Publish {
                frame: frame(1),
                stale: None
            },
            "a failed publish leaves the next frame free to go at once"
        );
    }

    /// An unknown panel rate publishes every frame rather than inventing a
    /// period to coalesce against.
    #[test]
    fn an_unknown_period_publishes_every_frame() {
        let mut pace = DirectPace::new();
        for n in 0..10u64 {
            let now = n * 1_000_000;
            match pace.admit(frame(n), now, 0) {
                Admit::Publish { stale, .. } => {
                    assert_eq!(stale, None);
                    pace.on_published(now, 0);
                }
                Admit::Hold { .. } => panic!("frame {n} was held with no known period"),
            }
        }
        assert_eq!(pace.published(), 10);
        assert_eq!(pace.superseded(), 0);
    }

    /// The first frame of a session publishes immediately: there is no latch
    /// point to wait for.
    #[test]
    fn the_first_frame_publishes_at_once() {
        let mut pace = DirectPace::new();
        assert_eq!(
            pace.admit(frame(0), 12_345_678_901, PERIOD),
            Admit::Publish {
                frame: frame(0),
                stale: None
            }
        );
    }

    /// Only one frame ever waits. A second arrival replaces the first rather
    /// than queueing behind it — a queue would grow without bound at 353/s.
    #[test]
    fn at_most_one_frame_waits() {
        let mut pace = DirectPace::new();
        pace.admit(frame(0), 0, PERIOD);
        pace.on_published(0, PERIOD);
        for n in 1..100u64 {
            match pace.admit(frame(n), n * 1_000, PERIOD) {
                Admit::Hold { stale } => {
                    assert_eq!(stale, (n > 1).then(|| frame(n - 1)));
                    assert_eq!(pace.pending(), Some(frame(n)));
                }
                Admit::Publish { .. } => panic!("frame {n} published inside the period"),
            }
        }
        assert_eq!(pace.pending(), Some(frame(99)));
    }

    /// A reset forgets the latch point and the queue: a new layer starts clean.
    #[test]
    fn reset_returns_to_the_first_frame() {
        let mut pace = DirectPace::new();
        pace.admit(frame(0), 0, PERIOD);
        pace.on_published(0, PERIOD);
        pace.admit(frame(1), 1_000, PERIOD);
        assert!(pace.pending().is_some());

        pace.reset();
        assert_eq!(pace.pending(), None);
        assert_eq!(pace.published(), 0);
        assert_eq!(pace.superseded(), 0);
        assert_eq!(
            pace.admit(frame(2), 1_000, PERIOD),
            Admit::Publish {
                frame: frame(2),
                stale: None
            }
        );
    }
}
