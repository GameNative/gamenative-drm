//! Measure what gralloc actually hands the scan-out pool.
//!
//! The plane's `IN_FORMATS` advertisement is a promise about the pool's buffers,
//! and the pool cannot choose their layout: `AHardwareBuffer_Desc` carries no
//! modifier field, so it asks for a *format* and gralloc picks the layout from
//! `(format, usage)`. The compiled-in table in the daemon says what that produced
//! on the device it was measured on; a different gralloc can answer differently
//! for the same format — or refuse it outright — and the plane would then promise
//! something the pool does not hold. That is a wrong-pixels failure, not a
//! refusal, so the session measures instead of assuming.
//!
//! One throwaway allocation per format the pool could use, at the geometry the
//! pool will use, released immediately: no pool state, nothing published, no
//! session yet. The verdicts reach the daemon before the first client can read
//! `IN_FORMATS`, because `nativeStart` runs this before it spawns the server
//! thread that constructs the device.
//!
//! The probe reads no environment. In particular it must not consult
//! [`gndrm_daemon::hdr_output_enabled`] — that caches its first answer for the
//! session, and `nativeStart` runs before the launcher has set `GNDRM_HDR`. It
//! probes the 10-bit format unconditionally instead, because the format is what
//! gralloc keys on and the answer is needed whichever way the session goes.

use gndrm_daemon::PoolVerdict;
use gndrm_uapi::wire::{scanout_pool_ahb_format, ScanoutLayout};

/// What the allocator produces for `format` at `width`x`height` with the pool's
/// usage set, or `None` when the answer is not knowable (no surface-control API to
/// export the handle, or an allocation failure that is not a refusal).
fn verdict_for(
    api: crate::ffi::ScApi,
    width: u32,
    height: u32,
    format: u32,
) -> Option<PoolVerdict> {
    // Ask before allocating when the platform can answer: a format the allocator
    // will not produce at all has to be withdrawn from the plane, not merely
    // advertised as linear. `AHardwareBuffer_isSupported` is API 29 and optional;
    // on 28 the allocation below is what finds out.
    let desc = crate::ffi::AHardwareBufferDesc {
        width,
        height,
        layers: 1,
        format,
        // The same set `asc::allocate_ahb` allocates with, so the verdict this
        // probe records is a verdict about the buffer the session will really
        // hold — including whether the CPU-read field is absent, which is what
        // decides compression on Mali (DESIGN §9.15.1).
        usage: gndrm_daemon::usage::pool_usage(crate::asc::pool_cpu_readable(), true),
        ..Default::default()
    };
    if let Some(is_supported) = api.ahb_is_supported {
        // SAFETY: `desc` is a live stack value the call only reads.
        if unsafe { is_supported(&desc) } == 0 {
            crate::log_always!(
                "{}",
                format_args!("scan-out probe: fmt={format} {width}x{height} verdict=unsupported")
            );
            return Some(PoolVerdict::Unsupported);
        }
    }

    let (buffer, ahb) = match crate::asc::allocate_ahb(api, width, height, format) {
        Ok(allocated) => allocated,
        Err(e) => {
            log_warn!(
                "{}",
                format_args!("scan-out probe: format {format} {width}x{height} refused ({e})")
            );
            return None;
        }
    };
    let tight = u64::from(width) * u64::from(height) * 4;
    // The same predicate the pool and the plane use: a row-padded linear layout is
    // longer than `tight` and still linear, so a bare length comparison would call
    // it compressed.
    let verdict = if gndrm_daemon::scanout::is_linear_len(width, height, buffer.size) {
        PoolVerdict::Linear
    } else {
        PoolVerdict::Compressed
    };
    crate::log_always!(
        "{}",
        format_args!(
            "scan-out probe: fmt={format} {width}x{height} len={} tight={tight} verdict={verdict:?}",
            buffer.size,
        )
    );
    // The verdict describes what the *pool* will get, retry included, because the
    // probe goes through the same allocation path the pool does.
    crate::asc::release_scanout(&buffer, ahb);
    Some(verdict)
}

/// The measured verdict for every format the pool could allocate this session, at
/// the session's scan-out geometry.
///
/// One entry per distinct format (`scanout_pool_ahb_format` can return the same
/// format for both HDR states, and then it is measured once).
///
/// Both the SDR and the 10-bit format are probed even when the session has not
/// asked for HDR: the launcher sets `GNDRM_HDR` *after* `nativeStart` returns, so
/// the intent is not knowable here, and a session whose allocator refuses the
/// 10-bit format has to find out before gamescope's first plane query rather than
/// after its first refused scan-out.
pub(crate) fn pool_layouts(
    width: u32,
    height: u32,
    layout: ScanoutLayout,
) -> Vec<(u32, PoolVerdict)> {
    let Some(api) = crate::ffi::ScApi::load() else {
        log_warn!(
            "{}",
            "scan-out probe: no surface-control API; the plane keeps its compiled-in table"
        );
        return Vec::new();
    };
    let mut out: Vec<(u32, PoolVerdict)> = Vec::new();
    for hdr in [false, true] {
        let format = scanout_pool_ahb_format(layout, hdr);
        if out.iter().any(|(f, _)| *f == format) {
            continue;
        }
        if let Some(verdict) = verdict_for(api, width, height, format) {
            out.push((format, verdict));
        }
    }
    out
}
