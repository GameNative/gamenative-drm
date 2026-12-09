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

    /// The frame was put on the panel at `now_ns`: block the next period.
    ///
    /// A zero `period_ns` leaves the latch point open, so an unknown rate
    /// degrades to one publish per request instead of to a stall.
    pub fn on_published(&mut self, now_ns: u64, period_ns: u64) {
        self.published = self.published.wrapping_add(1);
        if period_ns != 0 {
            self.next_latch_ns = now_ns.saturating_add(period_ns);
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
