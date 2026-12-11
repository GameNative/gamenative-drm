//! The `AHardwareBuffer` usage bits the scan-out pool allocates with.
//!
//! These live here rather than beside the FFI declarations so the decision they
//! encode is host-testable: `gndrm-android` is `#![cfg(target_os = "android")]`
//! and cannot be built on the host, and the choice of bits is the thing that
//! decides whether gralloc hands back a compressed allocation or a tight one —
//! a per-vendor behaviour that has already surprised this stack twice.
//!
//! **Measured, three devices, format 1 at 1920×1080** (DESIGN §9.15.1):
//!
//! | usage | Adreno 830 | Adreno 740 | Mali-G720 |
//! |---|---|---|---|
//! | [`AHB_USAGE_CPU_READ_OFTEN`] \| sampled \| color \| overlay | compressed | compressed | **linear** |
//! | sampled \| color \| overlay ([`pool_usage`] with `cpu_readable = false`) | compressed | compressed | compressed |
//! | sampled \| color | linear | linear | compressed |
//! | overlay alone | compressed | compressed | linear |
//!
//! Two consequences the bits encode:
//!
//! * **Adreno's enabler is `COMPOSER_OVERLAY`**, Mali's is the absence of any
//!   `CPU_READ_*` value. The one set that compresses on all three is
//!   `sampled | color | overlay` with no CPU-read field.
//! * **A CPU-readable pool buffer is a diagnostic requirement, not a functional
//!   one.** Both callers that lock the pool — `asc::content_sample` (inside the
//!   `GNDRM_LOG_DAEMON` per-frame line) and `asc::dump_published`
//!   (`GNDRM_DUMP_DIR`) — exist only to inspect frames. Nothing the session
//!   needs depends on the pixels being CPU-visible: gamescope maps the raw
//!   dma-buf, which does not go through the lock.

/// `AHARDWAREBUFFER_USAGE_CPU_READ_*` is a four-bit field, not a bit flag
/// (`AHARDWAREBUFFER_USAGE_CPU_READ_MASK` is `0xF`): `0` never, `2` rarely,
/// `3` often.
///
/// This was `1 << 1` — that is `CPU_READ_RARELY` (2), not `OFTEN` (3). The
/// mistake was invisible because both values are CPU-readable and both produced
/// the same layout on every device measured, but it meant the pool allocated
/// `0xb02` while every tool linking the NDK header allocated `0xb03`: the usage
/// tables and the product were never the same set.
pub const AHB_USAGE_CPU_READ_OFTEN: u64 = 3;

/// `AHARDWAREBUFFER_USAGE_CPU_READ_MASK`: the bits [`AHB_USAGE_CPU_READ_OFTEN`]
/// occupies. Anything in this field makes a buffer CPU-visible.
pub const AHB_USAGE_CPU_READ_MASK: u64 = 0xF;

/// `AHARDWAREBUFFER_USAGE_CPU_WRITE_OFTEN` (`3 << 4`). Only the foreign-buffer
/// copy targets carry it: the daemon writes their pixels on the CPU.
pub const AHB_USAGE_CPU_WRITE_OFTEN: u64 = 3 << 4;

/// `AHARDWAREBUFFER_USAGE_GPU_SAMPLED_IMAGE`.
pub const AHB_USAGE_GPU_SAMPLED_IMAGE: u64 = 1 << 8;
/// `AHARDWAREBUFFER_USAGE_GPU_COLOR_OUTPUT` (a.k.a. `GPU_FRAMEBUFFER`).
pub const AHB_USAGE_GPU_COLOR_OUTPUT: u64 = 1 << 9;
/// `AHARDWAREBUFFER_USAGE_COMPOSER_OVERLAY`: the hint that lets SurfaceFlinger
/// hand the layer to the display instead of compositing it on the GPU. On
/// Adreno it is also what licenses a compressed allocation.
pub const AHB_USAGE_COMPOSER_OVERLAY: u64 = 1 << 11;

/// The scan-out pool's usage.
///
/// `cpu_readable` is true only when a diagnostic needs the pixels on the CPU
/// (see [`pool_cpu_readable`]); with it false the set is the one measured to
/// compress on every device, and the pool is smaller and cheaper for the
/// display to read. `overlay` is the retry lever: dropping `COMPOSER_OVERLAY`
/// is what forces some grallocs back to a tight allocation.
#[must_use]
pub const fn pool_usage(cpu_readable: bool, overlay: bool) -> u64 {
    let mut usage = AHB_USAGE_GPU_SAMPLED_IMAGE | AHB_USAGE_GPU_COLOR_OUTPUT;
    if overlay {
        usage |= AHB_USAGE_COMPOSER_OVERLAY;
    }
    if cpu_readable {
        usage |= AHB_USAGE_CPU_READ_OFTEN;
    }
    usage
}

/// Whether the pool must be CPU-readable this session.
///
/// Both reasons are diagnostics and both are opt-in per session, so a shipped
/// session allocates without the CPU-read field — which is what lets Mali
/// compress the pool at all (DESIGN §9.15.1).
#[must_use]
pub const fn pool_cpu_readable(dump_dir_set: bool, verbose_log: bool) -> bool {
    dump_dir_set || verbose_log
}

/// The usage sets to try, in order, when the plane **cannot** describe a
/// compressed buffer.
///
/// Each rung is one measured linear-forcing lever, and there is one per vendor
/// family, so a single ladder covers both without asking the allocator which SoC
/// it is on:
///
/// 1. the compressing set — kept as-is when the plane *can* name a compressed
///    modifier, and the starting point otherwise;
/// 2. drop `COMPOSER_OVERLAY` — Adreno's lever (`0x300` is tight there);
/// 3. add the CPU-read field — Mali's lever (`0x300` compresses there and any
///    CPU-readable value is tight).
///
/// Rung 3 is what keeps the invariant when rungs 1 and 2 both come back
/// compressed on Mali: the pool may not hold a compressed buffer that the plane
/// has described as LINEAR, so the ladder has to end somewhere linear.
#[must_use]
pub const fn pool_usage_ladder(cpu_readable: bool) -> [u64; 3] {
    [
        pool_usage(cpu_readable, true),
        pool_usage(cpu_readable, false),
        // Forced CPU-readable: the pool is linear at the cost of a CPU mapping
        // nobody asked for, which is strictly better than a layout mismatch.
        pool_usage(true, false),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The set that compresses on all three measured devices. Spelled as a
    /// literal because that is how the measurement is recorded, and a change to
    /// the bit constants must fail here rather than silently alter a table.
    #[test]
    fn the_universally_compressed_set_is_0xb00() {
        assert_eq!(pool_usage(false, true), 0xb00);
        assert_eq!(pool_usage(false, true) & AHB_USAGE_CPU_READ_MASK, 0);
    }

    /// The set the pool allocated with before this change (`0xb02`), and the
    /// set an NDK-linking tool allocated (`0xb03`). Both are CPU-readable, and
    /// on Mali both are linear — which is why the CPU-read field has to be
    /// absent, not merely smaller.
    #[test]
    fn any_cpu_read_value_is_inside_the_mask_field() {
        assert_eq!(pool_usage(true, true), 0xb03);
        assert_ne!(pool_usage(true, true) & AHB_USAGE_CPU_READ_MASK, 0);
        assert_eq!(pool_usage(true, true) & !AHB_USAGE_CPU_READ_MASK, 0xb00);
        // 2 was the old constant: CPU_READ_RARELY, still inside the field.
        assert_eq!(2 & AHB_USAGE_CPU_READ_MASK, 2);
    }

    /// Dropping the overlay hint is the linear-forcing retry, and it must not
    /// disturb the CPU-read decision.
    #[test]
    fn the_no_overlay_retry_only_clears_the_overlay_bit() {
        for cpu in [false, true] {
            let with = pool_usage(cpu, true);
            let without = pool_usage(cpu, false);
            assert_eq!(with & !AHB_USAGE_COMPOSER_OVERLAY, without);
            assert_eq!(without & AHB_USAGE_COMPOSER_OVERLAY, 0);
            assert_eq!(
                without & AHB_USAGE_CPU_READ_MASK != 0,
                cpu,
                "the retry must not change whether the buffer is CPU-readable"
            );
        }
    }

    /// A shipped session has neither diagnostic on, so it allocates the
    /// compressing set. This is the whole point of the change.
    #[test]
    fn a_session_without_diagnostics_is_not_cpu_readable() {
        assert!(!pool_cpu_readable(false, false));
        assert!(pool_cpu_readable(true, false));
        assert!(pool_cpu_readable(false, true));
    }

    /// The ladder must end somewhere linear on both vendors' measured rules,
    /// or the pool can end up holding a compressed buffer the plane described
    /// as LINEAR — the §9.12 mismatch.
    ///
    /// Adreno: overlay is the enabler, so the no-overlay rung is tight and the
    /// third rung is never reached. Mali: nothing without the overlay is tight,
    /// and only the CPU-read field forces linearity — so rung 3 has to carry it.
    #[test]
    fn the_ladder_ends_on_a_set_that_forces_linearity_on_both_vendors() {
        let ladder = pool_usage_ladder(false);
        assert_eq!(ladder[0], 0xb00);
        assert_eq!(ladder[1], 0x300);
        // CPU_READ_OFTEN is 3, so the field reads 0x303 — the value the NDK-linking
        // tools allocated, and the one measured tight on Mali.
        assert_eq!(ladder[2], 0x303);
        // Adreno's lever: the second rung clears the overlay bit.
        assert_eq!(ladder[1] & AHB_USAGE_COMPOSER_OVERLAY, 0);
        // Mali's lever: the last rung restores the CPU-read field.
        assert_ne!(ladder[2] & AHB_USAGE_CPU_READ_MASK, 0);
        // And every rung is a legal pool set: sampled | color are always there.
        for usage in ladder {
            assert_eq!(usage & (AHB_USAGE_GPU_SAMPLED_IMAGE | AHB_USAGE_GPU_COLOR_OUTPUT),
                       AHB_USAGE_GPU_SAMPLED_IMAGE | AHB_USAGE_GPU_COLOR_OUTPUT);
        }
    }

    /// When a diagnostic already forced CPU-read, the ladder's last rung is the
    /// same set as the second — the allocator must not spin on a duplicate.
    #[test]
    fn a_cpu_readable_session_reaches_the_same_set_twice() {
        let ladder = pool_usage_ladder(true);
        assert_eq!(ladder[0], 0xb03);
        assert_eq!(ladder[1], 0x303);
        assert_eq!(ladder[2], 0x303);
    }
}
