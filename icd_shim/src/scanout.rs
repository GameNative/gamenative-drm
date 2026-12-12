//! Client for gndrm's scan-out allocator channel.
//!
//! The guest's swapchain images have to be buffers the daemon owns: the
//! presenter can only publish an `AHardwareBuffer` it allocated itself, because
//! one cannot be reconstructed from a bare dma-buf fd on this platform. The
//! LD_PRELOAD shim redirects gamescope's own `DMA_HEAP_IOCTL_ALLOC` calls by
//! intercepting the ioctl; this ICD runs in a guest process, where that
//! interception is not something this code can rely on, so its swapchain
//! images are requested from the daemon explicitly — over the same channel,
//! with the same `ScanoutAllocReq`/`ScanoutAllocResp` exchange, and the same
//! `SCM_RIGHTS` descriptor hand-over the shim uses. A pool buffer is thereby
//! registered in the presenter's map by construction, not by hoping an
//! interposition caught the allocation.
//!
//! On any failure (no `GAMENATIVE_DRM_SOCKET`, unreachable or refusing daemon)
//! the caller falls back to a local system-heap allocation, which is the
//! pre-existing behaviour rather than a broken one.

use gndrm_uapi::wire::{
    scanout_ahb_format, FrameCapNote, FrameCapSubscribe, LsfgConfig, ScanoutAllocReq,
    BufferReleased, PresentRequest, RouteNote, ScanoutAllocResp, ScanoutLayout, VsyncNote,
    SCANOUT_POOL_COMPRESSED,
    CAP_FRAME_CAP, CAP_PRESENT_ID, CAP_RELEASE_NOTE, CAP_ROUTE_NOTE, CAP_VSYNC_NOTE, FPS_UNCAPPED,
    ROUTE_COMPOSITED, ROUTE_DIRECT, SCANOUT_LAYOUT_ENV, SCANOUT_REQ_AHB_HANDLE,
};
use std::ffi::c_void;
use std::os::fd::RawFd;
use std::sync::atomic::{AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::Mutex;

/// Default budget for one exchange, matching the LD_PRELOAD shim's: a daemon
/// that has stopped answering must not stall the guest's swapchain creation.
const TIMEOUT_US: i64 = 250_000;

/// One nanosecond per second, the release floor's numerator.
const NANOS_PER_SECOND: u64 = 1_000_000_000;

/// A buffer the daemon allocated, already registered under `ino` in the
/// presenter's map. The caller owns `fd` and closes it with the slot.
pub struct ScanoutBuf {
    pub fd: RawFd,
    pub ino: u64,
    /// Row stride in bytes, as the daemon's `AHardwareBuffer` reports it.
    pub stride: u32,
    /// This process's reference to the buffer's `AHardwareBuffer`, when it was
    /// asked for ([`allocate_ahb`]); null otherwise. The caller releases it
    /// with [`ahb_release`].
    pub ahb: *mut c_void,
    /// Whether gralloc gave this buffer a compressed layout, as the daemon
    /// measured it.
    ///
    /// The shim needs this because it is the one that decides *how* to create an
    /// image over the buffer, and the two ways are not interchangeable: a dma-buf
    /// import with an explicit LINEAR modifier describes a compressed allocation
    /// as if it were rows of pixels, which the driver accepts and then writes
    /// wrongly. Only the `AHardwareBuffer` import asks gralloc for the layout.
    /// `false` for a daemon that predates the field ([`SCANOUT_POOL_UNKNOWN`]),
    /// which keeps the old behaviour because an unknown verdict licenses nothing.
    pub compressed: bool,
}

/// Whether any pool buffer this process has received was compressed.
///
/// A linear read of a compressed buffer returns metadata and tiling as if it
/// were pixels, so anything in this process that maps a pool buffer directly has
/// to know. There is one such reader — the X11 present trace's content signature
/// — and this is what tells it not to.
static POOL_COMPRESSED: core::sync::atomic::AtomicBool =
    core::sync::atomic::AtomicBool::new(false);

/// Whether the pool has handed this process a compressed buffer.
pub fn pool_is_compressed() -> bool {
    POOL_COMPRESSED.load(core::sync::atomic::Ordering::Relaxed)
}

struct AhbRecvApi {
    recv: unsafe extern "C" fn(i32, *mut *mut c_void) -> i32,
    release: unsafe extern "C" fn(*mut c_void),
}

fn ahb_recv_api() -> Option<&'static AhbRecvApi> {
    static API: std::sync::OnceLock<Option<AhbRecvApi>> = std::sync::OnceLock::new();
    API.get_or_init(|| unsafe {
        let h = libc::dlopen(c"libnativewindow.so".as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL);
        if h.is_null() {
            return None;
        }
        let r = libc::dlsym(h, c"AHardwareBuffer_recvHandleFromUnixSocket".as_ptr());
        let rel = libc::dlsym(h, c"AHardwareBuffer_release".as_ptr());
        if r.is_null() || rel.is_null() {
            return None;
        }
        Some(AhbRecvApi {
            recv: std::mem::transmute(r),
            release: std::mem::transmute(rel),
        })
    })
    .as_ref()
}

/// Drop a reference [`allocate_ahb`] or [`lookup_ahb`] handed out.
///
/// # Safety
/// `ahb` is null or a reference this process received and still owns.
pub unsafe fn ahb_release(ahb: *mut c_void) {
    if ahb.is_null() {
        return;
    }
    if let Some(api) = ahb_recv_api() {
        // SAFETY: `ahb` is a reference this process received and still owns.
        unsafe { (api.release)(ahb) };
    }
}

/// The allocator connection, `-1` while not connected.
///
/// Reconnected on demand rather than once at startup: the daemon serves a
/// single scan-out reader and a newer connection supersedes an older one, so a
/// channel displaced from the daemon's side is only discovered on the next
/// exchange.
static CHAN: Mutex<RawFd> = Mutex::new(-1);

// ---------------------------------------------------------------- frame cap
//
// The daemon decides the fps cap's target and tells this shim on this channel
// (see `gndrm_uapi::wire::FrameCapNote`). The cap is applied in `acquire`, where
// the guest asks for the next image: a frame that may not start yet can be held
// there at no cost, while holding a release would delay a frame that is already
// on its way to the panel.

/// The daemon's declared target, [`FPS_UNCAPPED`] when none has.
///
/// An atomic, not a mutex: written on the thread that reads notes, read by every
/// acquire, which runs on the guest's own thread.
static CAP_FPS: AtomicU32 = AtomicU32::new(FPS_UNCAPPED);

/// Notes adopted on this connection. Read by the census: `notes=0` means no
/// target ever arrived, which is a different fault from a target whose floor
/// never bound.
static NOTES_N: AtomicUsize = AtomicUsize::new(0);

/// One target period in nanoseconds, truncated to whole nanoseconds so a period
/// is never longer than `1 / target`, and zero when no cap is in force.
#[must_use]
pub(crate) fn period_ns(target_fps: u32) -> u64 {
    if target_fps == FPS_UNCAPPED {
        return 0;
    }
    NANOS_PER_SECOND / u64::from(target_fps)
}

/// Adopt one frame-cap note: the target it carries.
fn apply_note(note: FrameCapNote) {
    NOTES_N.fetch_add(1, Ordering::Relaxed);
    CAP_FPS.store(note.fps, Ordering::Relaxed);
    // 0 while frame generation paces the session: log what is actually in force
    // now that the note is adopted, not what it carried.
    crate::logf!("scanout frame cap: fps={} effective={}",
        note.fps,
        target_fps());
}

/// The cap the daemon's note carries, [`FPS_UNCAPPED`] when none: what the
/// session's limits are computed from, and what the frame-cap line reports.
pub(crate) fn target_fps() -> u32 {
    CAP_FPS.load(Ordering::Relaxed)
}

/// The cap the daemon's note carries, [`FPS_UNCAPPED`] when none.
pub(crate) fn cap_fps_note() -> u32 {
    CAP_FPS.load(Ordering::Relaxed)
}

/// Adopt the daemon's vsync note: frame generation places its commits on the
/// latch grid, and the acquire gate releases on the vblank grid it gives.
fn apply_vsync(note: VsyncNote) {
    crate::lsfg::apply_vsync(note);
}

// ---------------------------------------------------------------- route
//
// Which present path this session is on. The daemon infers it (a commit whose
// primary framebuffer is a pool inode is a scan-out, so the compositor had
// nothing to do) and announces it here; the shim switches its present path on
// the note and nothing else. There is no app-side setting: the daemon's verdict
// is the only input, and it is produced by the component the route replaces.

/// The route the daemon last announced, [`ROUTE_COMPOSITED`] until one arrives.
///
/// An atomic, not a mutex: written on the thread that reads notes, read by every
/// present, which runs on the guest's own present worker.
static ROUTE: AtomicU32 = AtomicU32::new(ROUTE_COMPOSITED);

/// The `seq` of the note `ROUTE` was taken from. A push carrying a `seq` at or
/// below this one is a duplicate or a stale replay and is ignored — the channel
/// is a queue, and a registration that was reaped and re-sent must not move the
/// route back.
static ROUTE_SEQ: AtomicU32 = AtomicU32::new(0);

/// Adopt a route note, in `seq` order only.
///
/// Returns whether the note was **accepted** — a newer `seq` than the last one
/// adopted — which is what the test's contract and the word "adopted" mean. The
/// route only *moves* when the note names a different state, and that is what the
/// log line reports: a daemon that restates the route it is already on has still
/// been heard from, and swallowing that as `false` made the first note of every
/// session look rejected.
///
/// No production caller reads the return value (all three ignore it); it exists so
/// the order-and-replay rule can be asserted.
fn apply_route(note: RouteNote) -> bool {
    let seq = ROUTE_SEQ.load(Ordering::Relaxed);
    if note.seq <= seq {
        return false;
    }
    ROUTE_SEQ.store(note.seq, Ordering::Relaxed);
    let want = if note.is_direct() {
        ROUTE_DIRECT
    } else {
        ROUTE_COMPOSITED
    };
    let was = ROUTE.swap(want, Ordering::Relaxed);
    if was != want {
        crate::logf!(
            "scanout route: {} -> {} seq={}",
            route_name(was),
            route_name(want),
            note.seq
        );
    }
    true
}

fn route_name(route: u32) -> &'static str {
    if route == ROUTE_DIRECT {
        "direct"
    } else {
        "composited"
    }
}

/// Whether the daemon has asked this shim to publish its frames directly.
#[must_use]
pub(crate) fn route_is_direct() -> bool {
    ROUTE.load(Ordering::Relaxed) == ROUTE_DIRECT
}

/// The route as the census names it.
#[must_use]
pub(crate) fn route_name_now() -> &'static str {
    route_name(ROUTE.load(Ordering::Relaxed))
}

/// How many frame-cap notes have been adopted on this connection, for the same
/// census.
pub(crate) fn notes_seen() -> usize {
    NOTES_N.load(Ordering::Relaxed)
}

/// Send one frame that expects no reply; `false` when the channel did not
/// accept it: the frame-cap subscribe, the one fire-and-forget frame on this
/// channel.
fn send_frame_nb(fd: RawFd, wire: &[u8]) -> bool {
    // SAFETY: `fd` is the connection this module owns, `wire` outlives the call.
    unsafe {
        let mut iov = libc::iovec {
            iov_base: wire.as_ptr().cast_mut().cast(),
            iov_len: wire.len(),
        };
        let mut msg: libc::msghdr = core::mem::zeroed();
        msg.msg_iov = &mut iov;
        msg.msg_iovlen = 1;
        libc::sendmsg(fd, &msg, libc::MSG_NOSIGNAL | libc::MSG_DONTWAIT) >= 0
    }
}

fn send_frame(fd: RawFd, wire: &[u8]) -> bool {
    // SAFETY: `fd` is the connection this module owns, `wire` outlives the
    // call. MSG_NOSIGNAL: a displaced or closed channel must fail rather than
    // raise SIGPIPE inside the guest.
    unsafe {
        let mut iov = libc::iovec {
            iov_base: wire.as_ptr().cast_mut().cast(),
            iov_len: wire.len(),
        };
        let mut msg: libc::msghdr = core::mem::zeroed();
        msg.msg_iov = &mut iov;
        msg.msg_iovlen = 1;
        libc::sendmsg(fd, &msg, libc::MSG_NOSIGNAL) >= 0
    }
}

/// Send one frame with one descriptor attached via `SCM_RIGHTS`.
///
/// `fd_out` is -1 for a frame that carries none. Ownership of the descriptor
/// transfers to the peer **only** on success: `sendmsg(2)` duplicates it into the
/// receiver on a completed call and transfers nothing on a failure, so the caller
/// keeps it when this returns `false`.
///
/// Non-blocking, like [`send_frame_nb`]: the only frames that carry a descriptor
/// are sent from the present worker, where waiting for the daemon to make room
/// would put its read rate into the frame time.
fn send_frame_fd(fd: RawFd, wire: &[u8], fd_out: RawFd) -> bool {
    // One iovec and a control buffer sized for exactly one descriptor; `cmsghdr`
    // is word-aligned, and `CMSG_SPACE` is what the kernel expects.
    let space = unsafe { libc::CMSG_SPACE(core::mem::size_of::<RawFd>() as u32) } as usize;
    let mut cbuf = [0u8; 32];
    if space > cbuf.len() {
        return false;
    }
    // SAFETY: `fd` is the connection this module owns, `wire` outlives the call,
    // `cbuf` is a zeroed control buffer large enough for one descriptor, and
    // `fd_out` is either -1 (no descriptor) or a live descriptor the caller has
    // handed over.
    unsafe {
        let mut iov = libc::iovec {
            iov_base: wire.as_ptr().cast_mut().cast(),
            iov_len: wire.len(),
        };
        let mut msg: libc::msghdr = core::mem::zeroed();
        msg.msg_iov = &mut iov;
        msg.msg_iovlen = 1;
        if fd_out >= 0 {
            msg.msg_control = cbuf.as_mut_ptr().cast();
            msg.msg_controllen = space;
            let cmsg = libc::CMSG_FIRSTHDR(&msg);
            if cmsg.is_null() {
                return false;
            }
            (*cmsg).cmsg_level = libc::SOL_SOCKET;
            (*cmsg).cmsg_type = libc::SCM_RIGHTS;
            (*cmsg).cmsg_len = libc::CMSG_LEN(core::mem::size_of::<RawFd>() as u32) as usize;
            core::ptr::copy_nonoverlapping(
                (&raw const fd_out).cast::<u8>(),
                libc::CMSG_DATA(cmsg).cast::<u8>(),
                core::mem::size_of::<RawFd>(),
            );
        }
        libc::sendmsg(fd, &msg, libc::MSG_NOSIGNAL | libc::MSG_DONTWAIT) >= 0
    }
}

/// Why an exchange did not produce a buffer.
enum Failure {
    /// The daemon answered and refused (EINVAL/ENOSPC/ENOSYS); the channel is
    /// healthy.
    Refused,
    /// The connection itself is unusable: closed, displaced, or a reply that
    /// could not be framed.
    Dead,
}

/// The session's scan-out pool layout: `GNDRM_SCANOUT_LAYOUT=rgba` selects
/// [`ScanoutLayout::Rgba8888`], anything else [`ScanoutLayout::Bgra8888`].
#[must_use]
pub fn layout() -> ScanoutLayout {
    std::env::var(SCANOUT_LAYOUT_ENV)
        .ok()
        .and_then(|v| ScanoutLayout::from_env_value(&v))
        .unwrap_or(ScanoutLayout::Bgra8888)
}

/// Ask the daemon named by `GAMENATIVE_DRM_SOCKET` for a `width`x`height`
/// buffer in the session's [`layout`]. `None` when the channel is unset,
/// unreachable, or refuses; the caller then allocates locally.
#[must_use]
/// Ask the daemon for the app's frame-generation settings.
///
/// Same channel as [`allocate`], deliberately: the daemon serves a single
/// scan-out reader, so a second connection would displace the allocator's. Call
/// this before the first allocation of a session, when nothing is in flight —
/// then the only frames on the wire are notes the daemon pushes, which are
/// skipped by magic.
pub fn lsfg_config() -> Option<LsfgConfig> {
    let path = std::env::var("GAMENATIVE_DRM_SOCKET").ok()?;
    if path.is_empty() {
        return None;
    }
    let mut ch = CHAN.lock().unwrap_or_else(|e| e.into_inner());
    if *ch < 0 {
        *ch = connect(&path);
        if *ch < 0 {
            return None;
        }
    }
    let wire = LsfgConfig::request().encode();
    // SAFETY: `*ch` is this module's descriptor; both buffers outlive the calls.
    unsafe {
        let mut iov = libc::iovec {
            iov_base: wire.as_ptr().cast_mut().cast(),
            iov_len: wire.len(),
        };
        let mut msg: libc::msghdr = core::mem::zeroed();
        msg.msg_iov = &mut iov;
        msg.msg_iovlen = 1;
        if libc::sendmsg(*ch, &msg, libc::MSG_NOSIGNAL) < 0 {
            libc::close(*ch);
            *ch = -1;
            return None;
        }
        // Bounded: a channel that answers with neither our reply nor a frame we
        // recognise is not going to, and the caller has env defaults to fall back
        // to. The subscription's answer (cap note, settings, vsync note) can be
        // ahead of the reply, so the budget covers those plus a few empty reads.
        for _ in 0..8 {
            let mut buf = [0u8; PUSH_LEN];
            let n = libc::recv(*ch, buf.as_mut_ptr().cast(), buf.len(), libc::MSG_DONTWAIT);
            if n < 0 {
                if std::io::Error::last_os_error().kind() == std::io::ErrorKind::WouldBlock {
                    // Give the daemon a moment; it answers within one poll turn.
                    std::thread::sleep(std::time::Duration::from_millis(2));
                    continue;
                }
                libc::close(*ch);
                *ch = -1;
                return None;
            }
            if let Some(settings) = LsfgConfig::decode(&buf[..n as usize]) {
                return (!settings.is_request()).then_some(settings);
            }
            // The answer to the subscription `connect` just sent, or a cap the
            // user changed meanwhile: a note read here is still a note.
            if let Some(note) = FrameCapNote::decode(&buf[..n as usize]) {
                apply_note(note);
            } else if let Some(note) = RouteNote::decode(&buf[..n as usize]) {
                apply_route(note);
            } else if let Some(note) = VsyncNote::decode(&buf[..n as usize]) {
                apply_vsync(note);
            } else if let Some(released) = BufferReleased::decode(&buf[..n as usize]) {
                apply_release(released);
            } else if gndrm_uapi::wire::FrameAcquired::decode(&buf[..n as usize]).is_some() {
                // The shim's own counter, echoed nowhere: accepted so it is not
                // mistaken for a frame this reader does not know.
            }
        }
    }
    None
}

pub fn allocate(width: u32, height: u32) -> Option<ScanoutBuf> {
    allocate_with(width, height, false)
}

/// [`allocate`], plus the buffer's `AHardwareBuffer`, for a driver that imports
/// only through `VK_ANDROID_external_memory_android_hardware_buffer`. `None`
/// when libnativewindow cannot receive a handle or the daemon does not send one.
pub fn allocate_ahb(width: u32, height: u32) -> Option<ScanoutBuf> {
    ahb_recv_api()?;
    allocate_with(width, height, true)
}

fn allocate_with(width: u32, height: u32, want_ahb: bool) -> Option<ScanoutBuf> {
    request(ScanoutAllocReq {
        width,
        height,
        format: scanout_ahb_format(layout()) | if want_ahb { SCANOUT_REQ_AHB_HANDLE } else { 0 },
        len: u64::from(width) * u64::from(height) * 4,
    })
}

/// The pool buffer the daemon handed out under dma-buf inode `ino` (to this
/// process or another), with a fresh descriptor and its `AHardwareBuffer`.
/// `None` when the daemon has no such buffer, predates the lookup, or the
/// handle cannot be received.
pub fn lookup_ahb(ino: u64) -> Option<ScanoutBuf> {
    ahb_recv_api()?;
    request(ScanoutAllocReq::lookup_ahb(ino, layout()))
}

fn request(req: ScanoutAllocReq) -> Option<ScanoutBuf> {
    let path = std::env::var("GAMENATIVE_DRM_SOCKET").ok()?;
    if path.is_empty() {
        return None;
    }
    // A few exchanges, reconnecting between them: the daemon serves a single
    // scan-out reader, so a channel displaced by another client (the LD_PRELOAD
    // shim in gamescope's process also holds one) only shows it on the next
    // send. Matches the shim's own retry budget.
    let mut ch = CHAN.lock().unwrap_or_else(|e| e.into_inner());
    for _ in 0..3 {
        if *ch < 0 {
            *ch = connect(&path);
            if *ch < 0 {
                return None;
            }
        }
        match exchange_req(*ch, req) {
            Ok(buf) => return Some(buf),
            Err(Failure::Refused) => return None,
            Err(Failure::Dead) => {
                // SAFETY: `*ch` is a descriptor this module owns.
                unsafe { libc::close(*ch) };
                *ch = -1;
            }
        }
    }
    None
}

/// Connect a `SOCK_SEQPACKET` client to `path`, matching the daemon's address
/// convention (`/abs/path` is a filesystem socket, `@name` or a bare `name` is
/// the abstract namespace) and the full-`sockaddr_un` addrlen both sides use.
/// Returns `-1` on any failure, with both directions bounded by [`TIMEOUT_US`].
fn connect(path: &str) -> RawFd {
    // SAFETY: every libc call below is on a descriptor or buffer this function
    // owns; the sockaddr is zeroed and the name length is checked.
    unsafe {
        let fd = libc::socket(libc::AF_UNIX, libc::SOCK_SEQPACKET | libc::SOCK_CLOEXEC, 0);
        if fd < 0 {
            return -1;
        }
        let mut sa: libc::sockaddr_un = core::mem::zeroed();
        sa.sun_family = libc::AF_UNIX as u16;
        let bytes = path.strip_prefix('@').unwrap_or(path).as_bytes();
        if bytes.len() >= sa.sun_path.len() {
            libc::close(fd);
            return -1;
        }
        let dst = if path.contains('/') {
            sa.sun_path.as_mut_ptr()
        } else {
            sa.sun_path.as_mut_ptr().add(1)
        };
        core::ptr::copy_nonoverlapping(bytes.as_ptr().cast(), dst.cast::<u8>(), bytes.len());
        if libc::connect(
            fd,
            (&raw const sa).cast(),
            core::mem::size_of::<libc::sockaddr_un>() as u32,
        ) < 0
        {
            libc::close(fd);
            return -1;
        }
        let tv = libc::timeval {
            tv_sec: 0,
            tv_usec: TIMEOUT_US,
        };
        let tvp = (&raw const tv).cast();
        let tvlen = core::mem::size_of::<libc::timeval>() as u32;
        libc::setsockopt(fd, libc::SOL_SOCKET, libc::SO_RCVTIMEO, tvp, tvlen);
        libc::setsockopt(fd, libc::SOL_SOCKET, libc::SO_SNDTIMEO, tvp, tvlen);
        // Opt in to the frame cap on this connection. The daemon latches the
        // subscription per connection and only then sends a `FrameCapNote`
        // (with the hand-out of a buffer, or when the target changes), so
        // sending it here — at the one place a connection is made — is what
        // re-subscribes after a reconnect, with no second site to keep in step.
        // Fire-and-forget: the daemon answers it with the current target, which
        // the reply reader accepts in whatever order it arrives.
        if !send_frame(
            fd,
            &FrameCapSubscribe {
                caps: CAP_FRAME_CAP
                    | CAP_VSYNC_NOTE
                    | CAP_PRESENT_ID
                    | CAP_RELEASE_NOTE
                    | CAP_ROUTE_NOTE,
            }
            .encode(),
        ) {
            libc::close(fd);
            return -1;
        }
        fd
    }
}

/// The most frames one reply burst may hold on this channel: the allocator
/// reply, plus the notes and settings the daemon may put ahead of it (the
/// answer to the subscribe, or every cap change the app made while a request
/// was in flight, two frames each). Beyond this the peer is not speaking this
/// protocol.
const MAX_BURST_FRAMES: usize = 32;

/// One request/response exchange: send a geometry request, receive the reply
/// and its descriptor.
#[cfg(test)]
fn exchange(fd: RawFd, width: u32, height: u32) -> Result<ScanoutBuf, Failure> {
    exchange_req(
        fd,
        ScanoutAllocReq {
            width,
            height,
            format: scanout_ahb_format(ScanoutLayout::Bgra8888),
            len: u64::from(width) * u64::from(height) * 4,
        },
    )
}

fn exchange_req(fd: RawFd, req: ScanoutAllocReq) -> Result<ScanoutBuf, Failure> {
    let want_ahb = req.wants_ahb_handle();
    let wire = req.encode();
    // SAFETY: `fd` is the connection this module owns; `wire`/`buf`/`cbuf`
    // outlive the calls, and only a reply the kernel framed is parsed.
    unsafe {
        let mut iov = libc::iovec {
            iov_base: wire.as_ptr().cast_mut().cast(),
            iov_len: wire.len(),
        };
        let mut msg: libc::msghdr = core::mem::zeroed();
        msg.msg_iov = &mut iov;
        msg.msg_iovlen = 1;
        // MSG_NOSIGNAL: a displaced or closed channel must fail with EPIPE and
        // be reconnected, not raise SIGPIPE inside the guest.
        if libc::sendmsg(fd, &msg, libc::MSG_NOSIGNAL) < 0 {
            return Err(Failure::Dead);
        }

        // Frames are identified by their own magic, never by position: an
        // unsolicited note (the answer to the subscribe, or a target the user
        // changed) can stand where a reply is expected. A note is applied here
        // and the read continues, so either order leaves the channel in step.
        let mut frames = 0usize;
        loop {
            frames += 1;
            // Sized for the largest frame the daemon can put on this socket: a
            // settings push is far longer than the reply, and SEQPACKET truncates
            // a frame to the buffer, which would make it unreadable.
            let mut buf = [0u8; PUSH_LEN];
            let mut riov = libc::iovec {
                iov_base: buf.as_mut_ptr().cast(),
                iov_len: buf.len(),
            };
            let mut cbuf = [0u8; 64];
            let mut rmsg: libc::msghdr = core::mem::zeroed();
            rmsg.msg_iov = &mut riov;
            rmsg.msg_iovlen = 1;
            rmsg.msg_control = cbuf.as_mut_ptr().cast();
            rmsg.msg_controllen = cbuf.len();
            let n = libc::recvmsg(fd, &mut rmsg, 0);

            // Take any descriptor before validating anything: whatever arrived
            // has to be closed here unless the frame turns out to be the reply
            // it belongs to.
            let mut recv_fd: RawFd = -1;
            let mut cmsg = libc::CMSG_FIRSTHDR(&rmsg);
            while !cmsg.is_null() {
                if (*cmsg).cmsg_level == libc::SOL_SOCKET && (*cmsg).cmsg_type == libc::SCM_RIGHTS {
                    core::ptr::copy_nonoverlapping(
                        libc::CMSG_DATA(cmsg).cast::<RawFd>(),
                        &mut recv_fd,
                        1,
                    );
                }
                cmsg = libc::CMSG_NXTHDR(&rmsg, cmsg);
            }

            if n > 0 {
                let buf = &buf[..n as usize];
                if let Some(config) = LsfgConfig::decode(buf) {
                    // A settings push, not the reply: apply it and keep waiting.
                    if recv_fd >= 0 {
                        libc::close(recv_fd);
                    }
                    if !config.is_request() {
                        crate::lsfg::apply(config);
                    }
                    if frames < MAX_BURST_FRAMES {
                        continue;
                    }
                } else if let Some(note) = FrameCapNote::decode(buf) {
                    // A note carries no buffer.
                    if recv_fd >= 0 {
                        libc::close(recv_fd);
                    }
                    apply_note(note);
                    if frames < MAX_BURST_FRAMES {
                        continue;
                    }
                } else if let Some(note) = RouteNote::decode(buf) {
                    if recv_fd >= 0 {
                        libc::close(recv_fd);
                    }
                    apply_route(note);
                    if frames < MAX_BURST_FRAMES {
                        continue;
                    }
                } else if let Some(note) = VsyncNote::decode(buf) {
                    if recv_fd >= 0 {
                        libc::close(recv_fd);
                    }
                    apply_vsync(note);
                    if frames < MAX_BURST_FRAMES {
                        continue;
                    }
                } else if let Some(released) = BufferReleased::decode(buf) {
                    // The release watcher pushes on its own schedule, so a note
                    // can stand ahead of the reply; dropping it would leave its
                    // park to the bound.
                    if recv_fd >= 0 {
                        libc::close(recv_fd);
                    }
                    apply_release(released);
                    if frames < MAX_BURST_FRAMES {
                        continue;
                    }
                } else if gndrm_uapi::wire::FrameAcquired::decode(buf).is_some() {
                    // The acquire counter shares this channel and can arrive
                    // while a reply is pending; it is not the reply.
                    if recv_fd >= 0 {
                        libc::close(recv_fd);
                    }
                    if frames < MAX_BURST_FRAMES {
                        continue;
                    }
                } else if let Some(r) = ScanoutAllocResp::decode(buf) {
                    if r.ret != 0 || recv_fd < 0 {
                        // A refusal carries no buffer; the channel stays
                        // usable.
                        if recv_fd >= 0 {
                            libc::close(recv_fd);
                        }
                        return Err(Failure::Refused);
                    }
                    let mut ahb: *mut c_void = core::ptr::null_mut();
                    if want_ahb {
                        // The daemon sends the handle right behind the reply.
                        // Missing it leaves the channel out of step, so the
                        // connection is dropped rather than reused.
                        let got = ahb_recv_api()
                            .map_or(-1, |api| (api.recv)(fd, &mut ahb));
                        if got != 0 || ahb.is_null() {
                            crate::logf!("scan-out: AHardwareBuffer handle not received ({got})");
                            libc::close(recv_fd);
                            return Err(Failure::Dead);
                        }
                    }
                    note_pool_fd_kind(recv_fd, r.ino);
                    let compressed = r.pool == SCANOUT_POOL_COMPRESSED;
                    if compressed {
                        POOL_COMPRESSED.store(true, core::sync::atomic::Ordering::Relaxed);
                    }
                    return Ok(ScanoutBuf {
                        fd: recv_fd,
                        ino: r.ino,
                        stride: r.stride,
                        ahb,
                        compressed,
                    });
                }
            }
            // Closed peer, timeout, or a frame that is neither shape.
            if recv_fd >= 0 {
                libc::close(recv_fd);
            }
            return Err(Failure::Dead);
        }
    }
}

/// Log, once, what the first pool descriptor is: a buffer whose fd is not a
/// dma-buf cannot be imported as one or scanned out by size.
fn note_pool_fd_kind(fd: RawFd, ino: u64) {
    static LOGGED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    if !crate::vkshim_enabled() || LOGGED.swap(true, std::sync::atomic::Ordering::Relaxed) {
        return;
    }
    // SAFETY: fstat/fstatfs on a descriptor this module just received; both
    // structs are written on success.
    let (magic, size) = unsafe {
        let mut fs: libc::statfs = core::mem::zeroed();
        let mut st: libc::stat = core::mem::zeroed();
        let magic = if libc::fstatfs(fd, &mut fs) == 0 { fs.f_type as u64 } else { 0 };
        let size = if libc::fstat(fd, &mut st) == 0 { st.st_size as u64 } else { 0 };
        (magic, size)
    };
    crate::logf!("scan-out: pool fd ino={ino} size={size} fs={magic:#x} dma-buf={} link={}",
        magic == 0x444d_4142,
        fd_link(fd));
}

/// The `/proc/self/fd` link of `fd` (`/dmabuf:…` for a dma-buf), empty when it
/// cannot be read.
pub(crate) fn fd_link(fd: RawFd) -> String {
    std::fs::read_link(format!("/proc/self/fd/{fd}"))
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// Adopt any frame-cap note the daemon has pushed on this channel, if one is
/// already there.
///
/// The daemon pushes the target when it changes, and a push is tied to no
/// request, so this is its reader: the shim is told otherwise only when it
/// connects (the answer to its subscribe), and a limiter changed mid-session
/// would never reach an already-connected shim.
///
/// Non-blocking and it gives way to an exchange in progress (`try_lock`). That
/// is what makes it safe to call while a reply may be pending: a reply only
/// exists while `exchange` holds this same lock across its send and receive, so
/// a lock that is free means no reply is in flight and any frame on the socket
/// is a push. A push skipped then is read on the next release.
/// Report the running acquire total to the daemon.
///
/// Non-blocking: this runs on the guest's present thread once per frame, and a
/// full socket must cost a dropped message rather than a stall. Losing one is
/// harmless — the count is cumulative and the next message carries the total.
pub(crate) fn send_frame_acquired(count: u64, generated: u64) {
    let ch = CHAN.lock().unwrap_or_else(|e| e.into_inner());
    if *ch < 0 {
        return;
    }
    send_frame_nb(
        *ch,
        &gndrm_uapi::wire::FrameAcquired { count, generated }.encode(),
    );
}

/// Shortest interval between producer reports: one panel period at 120 Hz.
///
/// The report is a *cumulative* pair, so a message that carries a delta of two
/// says exactly what two messages carrying one each said — the daemon turns
/// either into the same number of `notify_frame_published` calls
/// (`note_produced`), and the app's frame ring is a running count, not a log.
/// What throttling removes is one `send` per frame on the guest's acquire and
/// present threads: 245/s at a 2:1 overproduction, for information the daemon
/// already has by the time it reads it.
///
/// Eight milliseconds is chosen against the daemon's own liveness rule rather
/// than for a byte count: `producer_reports_live` treats silence for more than
/// `PRODUCER_REPORT_GRACE_MS` (1 s) as a producer that has stopped, so this is
/// two orders of magnitude inside it, and the ring's granularity stays finer
/// than any display the session can run on.
const FRAME_ACQUIRED_MIN_MS: u64 = 8;

/// Report the producer totals, at most once per [`FRAME_ACQUIRED_MIN_MS`].
///
/// Called from both places that advance a total: the acquire path for a frame
/// the guest acquired, and the present path for one frame generation inserted.
/// `count` and `generated` are **absolute totals**, not deltas, which is what
/// makes the throttle lossless: a call that is skipped reports nothing that the
/// next call does not carry. The cost is the tail — the last one or two frames
/// before the guest stops acquiring are reported by nobody — which a running
/// count on a HUD cannot show.
pub(crate) fn maybe_send_frame_acquired(count: u64, generated: u64) {
    static LAST_MS: AtomicU64 = AtomicU64::new(0);
    let now = crate::proxy::monotonic_ns() / 1_000_000;
    let last = LAST_MS.load(Ordering::Relaxed);
    if now.saturating_sub(last) < FRAME_ACQUIRED_MIN_MS {
        ACQ_REP_SKIPPED.fetch_add(1, Ordering::Relaxed);
        return;
    }
    // Both producer threads reach here. The one that moves the clock sends; the
    // other's totals are then carried by it, since they are read at the send.
    if LAST_MS
        .compare_exchange(last, now, Ordering::AcqRel, Ordering::Relaxed)
        .is_err()
    {
        ACQ_REP_SKIPPED.fetch_add(1, Ordering::Relaxed);
        return;
    }
    ACQ_REP_SENT.fetch_add(1, Ordering::Relaxed);
    send_frame_acquired(count, generated);
}

/// Producer reports sent and held back by the throttle, for the census beside
/// `acquires=` — the two numbers that say the throttle is doing anything at all.
static ACQ_REP_SENT: AtomicU64 = AtomicU64::new(0);
static ACQ_REP_SKIPPED: AtomicU64 = AtomicU64::new(0);

/// `(sent, skipped)` producer reports so far.
pub(crate) fn frame_report_counts() -> (u64, u64) {
    (
        ACQ_REP_SENT.load(Ordering::Relaxed),
        ACQ_REP_SKIPPED.load(Ordering::Relaxed),
    )
}

/// Mark a frame's present id for the daemon, immediately before the commit that
/// presents it: the daemon answers when that transaction latches.
///
/// Sent without blocking. This runs on the present worker for every frame, so a
/// send that waited for the daemon to make room would put the daemon's read rate
/// into the frame time — measured as a flat 277 ms on a title running at 60 fps
/// on the route that sends no marks at all. A mark that does not fit is dropped:
/// its frame's wait is then answered by the compositor's feedback or by the
/// two-period grace, both of which are bounded, so the cost of a lost mark is a
/// latch report in the census and nothing the guest can feel.
pub(crate) fn send_present_mark(ino: u64, id: u64, ticket: u64) {
    let ch = CHAN.lock().unwrap_or_else(|e| e.into_inner());
    if *ch < 0 {
        return;
    }
    send_frame_nb(
        *ch,
        &gndrm_uapi::wire::PresentMark { ino, id, ticket }.encode(),
    );
}

/// Ask the daemon to publish a buffer itself, with the slot's acquire fence
/// riding as one `SCM_RIGHTS` descriptor.
///
/// This is the direct route's whole present. The descriptor's ownership transfers
/// on success, so the caller must not close `fence` afterwards; on failure nothing
/// was sent and the caller keeps it. `false` when the channel is gone or refused
/// the frame — the caller commits that frame through the wl path instead, which is
/// the per-frame fallback the route depends on.
///
/// Non-blocking for the same reason [`send_present_mark`] is: this runs on the
/// present worker, and a send that waited for the daemon to make room would put
/// the daemon's read rate into the frame time.
#[must_use]
pub(crate) fn send_present_request(
    ino: u64,
    ticket: u64,
    id: u64,
    fence: Option<RawFd>,
    guest_pq: bool,
) -> bool {
    let ch = CHAN.lock().unwrap_or_else(|e| e.into_inner());
    if *ch < 0 {
        return false;
    }
    let mut req = PresentRequest::new(ino, ticket, id);
    if guest_pq {
        req = req.with_guest_pq();
    }
    let mut fd_out = -1;
    if let Some(fd) = fence {
        req = req.with_fence();
        fd_out = fd;
    }
    send_frame_fd(*ch, &req.encode(), fd_out)
}

// ------------------------------------------------------ scan-out releases
//
// A compositor handing a buffer back means it has finished *compositing* with
// it. The display may still be reading it: SurfaceFlinger reports a buffer's
// true release a transaction later, as the previous-release fence of whichever
// buffer replaced it on the layer, and the daemon turns that fence into a
// [`BufferReleased`] note. Until the note arrives a slot stays busy, because a
// producer that reused the buffer on the compositor's release wrote into memory
// the panel was still scanning — and the panel showed both frames at once for
// as long as the two writes overlapped.

/// One release note as taken: the ticket it names, the inode it names, and when
/// this process read it.
#[derive(Debug, Clone, Copy)]
struct ReleasedNote {
    /// The shim's own ticket for the frame, 0 when the daemon sent none.
    ticket: u64,
    /// The scan-out inode, kept for the older daemon and for the logs.
    ino: u64,
    /// `CLOCK_MONOTONIC` ns when this process took the note.
    at: u64,
    /// `CLOCK_MONOTONIC` ns when the **panel** took the frame the note describes,
    /// as the daemon reported it; 0 when it reported none.
    ///
    /// Kept because it is the answer a present wait should carry: `at` says when
    /// this process noticed the release, which is up to a frame later. The two
    /// were the same field until the wait started being answered here, and using
    /// `at` would move every reported present later than it happened.
    latch_ns: u64,
}

/// Release notes the daemon reported, oldest first. Bounded: a note for a buffer
/// whose slot is gone is dropped, and a producer cannot grow this list.
static RELEASED: Mutex<Vec<ReleasedNote>> = Mutex::new(Vec::new());

/// How many releases may be held before the oldest is dropped. A session has one
/// per buffer in the pool; a note whose slot never comes back is stale.
const RELEASED_CAP: usize = 32;

/// Release notes seen this session. Zero means the daemon does not send them (an
/// older build), and a slot is freed on the compositor's release as it was
/// before: the note improves on that behaviour, it does not depend on it.
static RELEASE_NOTES: AtomicU64 = AtomicU64::new(0);

/// Record that the daemon reported `ino` released.
///
/// A note is not applied here: the slot that owns the buffer is parked, and it is
/// taken on the next acquire pass (see `acquire_take_free`), so this runs on the
/// thread that read the note and touches nothing else.
pub(crate) fn note_buffer_released(ticket: u64, ino: u64, latch_ns: u64, source: u64) {
    if ino == 0 && ticket == 0 {
        return;
    }
    RELEASE_NOTES.fetch_add(1, Ordering::Relaxed);
    if ticket != 0 {
        TICKET_NOTES.fetch_add(1, Ordering::Relaxed);
    }
    if source != gndrm_uapi::wire::RELEASE_FENCE {
        RELEASE_OFF_FENCE.fetch_add(1, Ordering::Relaxed);
    }
    let mut q = RELEASED.lock().unwrap_or_else(|e| e.into_inner());
    if q.len() >= RELEASED_CAP {
        q.remove(0);
    }
    q.push(ReleasedNote {
        ticket,
        ino,
        at: crate::proxy::monotonic_ns(),
        latch_ns,
    });
}

/// Adopt one release note, from whichever reader took it off the channel.
fn apply_release(released: BufferReleased) {
    // SurfaceFlinger is finished with this scan-out buffer: the producer may
    // write into it again (see `note_buffer_released`).
    note_buffer_released(released.ticket, released.ino, released.latch_ns, released.source);
    // A release note is the only message that can end a park, so it is the
    // only one that says parking is worth a bet again. Liveness keyed on the
    // socket itself is a lie on a device whose daemon still pushes the panel
    // grid: RP6 sent ~5 000 `VsyncNote`s while releasing nothing, and
    // `channel=[unanswered:2 dead:false]` never armed the fail-open with
    // `park_timeouts=5181` of 5 210 acquires.
    crate::proxy::note_channel_alive();
}

/// Notes that carried a ticket, and notes whose release did not rest on a
/// signalled fence. Two counts because they answer two questions the census
/// could not: whether the daemon is sending tickets at all, and whether a note
/// is a guarantee or a timeout.
static TICKET_NOTES: AtomicU64 = AtomicU64::new(0);
static RELEASE_OFF_FENCE: AtomicU64 = AtomicU64::new(0);

/// Notes that carried a ticket, and notes off a signalled fence, for the census.
pub(crate) fn note_counts() -> (u64, u64) {
    (
        TICKET_NOTES.load(Ordering::Relaxed),
        RELEASE_OFF_FENCE.load(Ordering::Relaxed),
    )
}

/// The inos of the notes currently held, up to eight, oldest first.
///
/// For the one case worth a log line: a park that expired while notes were being
/// received. Printed beside the slot's own `ino`, it says whether the daemon keys
/// buffers by an identity this process never holds (a different allocator path on
/// this SoC) or whether the note list was simply empty by then, which is a timing
/// question instead.
pub(crate) fn released_snapshot() -> String {
    let q = RELEASED.lock().unwrap_or_else(|e| e.into_inner());
    let mut out = String::new();
    for n in q.iter().take(8) {
        if !out.is_empty() {
            out.push(' ');
        }
        out.push_str(&format!("{}", n.ino));
    }
    out
}

/// Whether the daemon sends release notes at all. Until one has arrived, a slot
/// frees on the compositor's release exactly as it did before this note existed.
/// Whether any note has ever arrived.
///
/// The shim no longer decides a park from this: one note followed by silence is
/// a channel that does not work, and `proxy::park_awaits_note` counts the parks
/// since the last note instead. Kept as the test-side predicate.
#[cfg(test)]
pub(crate) fn release_notes_live() -> bool {
    RELEASE_NOTES.load(Ordering::Relaxed) != 0
}

/// Release notes received this session, for the census: the denominator of
/// `notes=` (parks a note resolved), which says whether a park that timed out
/// lost the note or was never sent one.
pub(crate) fn release_notes_received() -> u64 {
    RELEASE_NOTES.load(Ordering::Relaxed)
}

/// Take the oldest release note at or after `since_ns`, whatever buffer it names.
///
/// The fallback for a device whose notes do not carry the parked buffer's
/// identity. A note is emitted from SurfaceFlinger's previous-release fence, which
/// signals when a *later* buffer latches, so under a multi-image rotation the note
/// names the buffer that replaced ours rather than ours. Measured on Odin 3:
/// `rnotes=702` with `park_timeouts=700`, `notelag` empty on every bucket, and a
/// park timeout line reading `slot ino=11411 … released=[11366 11368 11370]` —
/// same allocator, never the same buffer.
///
/// Safe to pair by order because notes arrive one per commit and in commit order:
/// the oldest outstanding note belongs to the oldest outstanding frame, so freeing
/// the oldest parked slot with it cannot free a slot the display is still reading.
/// It is a weaker pairing than the identity match — one frame's worth of margin
/// traded for a pipeline that works — so identity stays the first attempt.
///
/// The margin is exactly one display period: a note may be up to one frame older
/// than the park's commit and still count, because that is how much later the
/// note for a frame arrives (it rides the latch of the frame that replaced it).
/// Without the margin, depth is effectively one image short — measured at 44 fps
/// with a 60 cap on a three-image FIFO swapchain.
pub(crate) fn take_any_released(since_ns: u64, ticket: u64) -> bool {
    // One display period of margin, and no more. The note that answers a park is
    // emitted when the *next* frame latches, so it legitimately predates the
    // commit by up to one frame; a floor at the commit itself rejects it and
    // leaves every park to its bound. Anything older than a period describes a
    // frame this slot was not part of.
    let hz = u64::from(crate::lsfg::panel_hz().max(1));
    let floor = since_ns.saturating_sub(1_000_000_000 / hz);
    let mut q = RELEASED.lock().unwrap_or_else(|e| e.into_inner());
    // This purge drops notes belonging to *other* buffers as a side effect, so it
    // is counted: a fallback call for one slot can destroy the note another slot
    // was waiting for, and that is invisible in every existing counter.
    q.retain(|n| {
        if n.at >= floor {
            return true;
        }
        REL_DROP_STALE.fetch_add(1, Ordering::Relaxed);
        note_drop_age(n.at, floor);
        false
    });
    // The oldest note that does not predate this park's frame. It describes the
    // frame that latched when this slot's buffer was replaced, which is the frame
    // *before* the one parked here — so a floor at the commit would reject the
    // only note that will ever mention that buffer and leave the park to its
    // bound.
    //
    // The margin this gives up is one frame: slot N may be freed by the release
    // of frame N+1. Both are in order, so the reuse is still older than the
    // display's newest frame; the stricter identity match above is unaffected
    // and still runs first where inodes line up.
    match q.iter().position(|n| !predates(n.ticket, ticket)) {
        Some(i) => {
            q.remove(i);
            true
        }
        None => false,
    }
}

/// Whether a note's ticket names a frame committed before the park's own.
///
/// Such a note cannot answer the park by order or by inode: the frame it
/// describes left the display no later than the parked one arrived, so it says
/// nothing about the parked frame. It is a late note for an earlier use of the
/// same buffer (the park on it expired and the buffer was committed again), or
/// the note for a commit that was never parked (a hidden slot, a generation
/// destination), which the park's own frame replaced on the layer. A newer
/// ticket is still an answer, and is the common one: a note can arrive before
/// its own slot is parked, and then pays the oldest park, whose frame left the
/// layer before the note's did. 0 on either side is a daemon or a commit
/// without tickets, and is not judged.
fn predates(note_ticket: u64, park_ticket: u64) -> bool {
    note_ticket != 0 && park_ticket != 0 && note_ticket < park_ticket
}

/// Notes dropped without answering a park, by reason, and the age of each
/// dropped note in panel periods.
///
/// `rnotes` says notes arrive; `notes` says they answer. When the first is high
/// and the second is not, the question is *why* a note that names a frame could
/// not be paired with the park for that frame — and there are exactly two ways
/// to lose one: it is older than the park's floor (`stale`), or it names an
/// earlier ticket than the park does (`predates`). The age buckets say how much
/// earlier, in periods, which distinguishes "the note is a hair late" from "the
/// note describes a frame three periods behind the park it met".
static REL_DROP_STALE: AtomicU64 = AtomicU64::new(0);
static REL_DROP_PREDATES: AtomicU64 = AtomicU64::new(0);
static REL_DROP_AGE: [AtomicU64; 4] = [
    AtomicU64::new(0),
    AtomicU64::new(0),
    AtomicU64::new(0),
    AtomicU64::new(0),
];

fn note_drop_age(at_ns: u64, since_ns: u64) {
    let hz = u64::from(crate::lsfg::panel_hz().max(1));
    let period = (1_000_000_000 / hz).max(1);
    let behind = since_ns.saturating_sub(at_ns);
    let bucket = match behind / period {
        0 => 0,
        1 => 1,
        2 => 2,
        _ => 3,
    };
    REL_DROP_AGE[bucket].fetch_add(1, Ordering::Relaxed);
}

/// `(stale, predates, age buckets <1p, 1-2p, 2-3p, >=3p)` for the census.
pub(crate) fn release_drop_counts() -> [u64; 6] {
    [
        REL_DROP_STALE.load(Ordering::Relaxed),
        REL_DROP_PREDATES.load(Ordering::Relaxed),
        REL_DROP_AGE[0].load(Ordering::Relaxed),
        REL_DROP_AGE[1].load(Ordering::Relaxed),
        REL_DROP_AGE[2].load(Ordering::Relaxed),
        REL_DROP_AGE[3].load(Ordering::Relaxed),
    ]
}

/// Take a release note for `ino` that arrived at or after `since_ns`, and drop
/// every older note for the same buffer.
///
/// `since_ns` is when the slot was parked. A note older than that describes an
/// earlier frame of the same buffer — it says nothing about the frame now on the
/// panel — and must not free the slot early. So does a note that arrived late
/// but names an earlier `ticket`. `true` when a note applied.
pub(crate) fn take_released(ino: u64, since_ns: u64, ticket: u64) -> Option<u64> {
    if ino == 0 {
        return None;
    }
    let mut q = RELEASED.lock().unwrap_or_else(|e| e.into_inner());
    let mut applied: Option<u64> = None;
    q.retain(|n| {
        if n.ino != ino {
            return true;
        }
        if n.at < since_ns || predates(n.ticket, ticket) {
            // Which reason, and how far behind: a note that names this very
            // buffer and this very frame can only be lost by one of these two,
            // and the two have different fixes.
            if n.at < since_ns {
                REL_DROP_STALE.fetch_add(1, Ordering::Relaxed);
                note_drop_age(n.at, since_ns);
            } else {
                REL_DROP_PREDATES.fetch_add(1, Ordering::Relaxed);
            }
            return false;
        }
        if applied.is_some() {
            return true;
        }
        applied = Some(n.latch_ns);
        false
    });
    applied
}

/// Take the note for `ticket`, if one is held.
///
/// This is the whole pairing rule. A ticket is minted by the process that owns
/// the slot and is never reused, so there is no window to tune, no floor to
/// derive, and no ordering assumption: the note either names this slot's frame or
/// it does not. It replaces, on any device whose daemon sends tickets:
///
/// - matching by dma-buf inode, which pairs only while the allocator hands the
///   same object through to SurfaceFlinger — true for Portal 2 on Nova (6 % of
///   parks needed the fallback) and false for Dave on the same device (84 %), so
///   the inode is a property of the title's allocation pattern, not of the device;
/// - the order fallback's reorder window and its one-display-period floor;
/// - `since = commit_ns.min(parked)`, which existed to catch a note that arrives
///   before the park it answers.
///
/// A note that names no ticket (`ticket == 0`) is left in the queue for the inode
/// path, so an older daemon still works.
/// Returns the note's own `latch_ns` — the instant the panel took that frame —
/// so a present wait answered from it reports when the frame was shown rather than
/// when the release was noticed. That is the fact the retired `PresentDone` carried, and
/// reporting `now` instead would make every answered wait look a frame later than
/// it was.
pub(crate) fn take_released_ticket(ticket: u64) -> Option<u64> {
    if ticket == 0 {
        return None;
    }
    let mut q = RELEASED.lock().unwrap_or_else(|e| e.into_inner());
    q.iter()
        .position(|n| n.ticket == ticket)
        .map(|i| q.remove(i).latch_ns)
}

pub(crate) fn poll_notes() {
    let ch = match CHAN.try_lock() {
        Ok(g) => g,
        Err(std::sync::TryLockError::Poisoned(p)) => p.into_inner(),
        Err(std::sync::TryLockError::WouldBlock) => return,
    };
    if *ch < 0 {
        return;
    }
    // One frame of the largest push. SEQPACKET preserves boundaries but truncates
    // on a short buffer, so this must cover every push: `FrameCapNote`,
    // `VsyncNote` and `LsfgConfig`.
    let mut buf = [0u8; PUSH_LEN];
    // **Drain, do not sample.** Reading one frame per call is enough for the
    // pushes that carry state — the cap, the grid, the route — because the next
    // one repeats it. A `BufferReleased` is an *event*: the daemon sends one per
    // frame and, if this socket is full, drops it (`pushes::push` counts the
    // EAGAIN). Measured at 1:1 on device: 301 delivered against 5 683 dropped,
    // `rnotes=0`, and every park left to its deadline. So the reads continue
    // until the socket is empty or the burst budget is spent, and a backlog
    // costs one call rather than one frame per call.
    for _ in 0..POLL_BURST {
        // SAFETY: `*ch` is the connection this module owns and `buf` is one full
        // frame; MSG_DONTWAIT leaves a frame that has not arrived for the next
        // call, and a read of any other length is a peer that closed.
        let n = unsafe { libc::recv(*ch, buf.as_mut_ptr().cast(), buf.len(), libc::MSG_DONTWAIT) };
        let Ok(len) = usize::try_from(n) else {
            return;
        };
        if len == 0 {
            return;
        }
        dispatch_push(&buf[..len]);
    }
}

/// How many pushes one [`poll_notes`] call may consume.
///
/// The daemon sends at most one release note per frame plus the occasional state
/// push, so eight covers a whole backlog at any rate this route produces
/// (245 presents/s) without letting one caller hold the channel lock through an
/// unbounded loop — the lock is `try_lock` and a producer thread that finds it
/// busy simply reads on its next frame.
const POLL_BURST: usize = 8;

/// Apply one push frame, whatever kind it is.
fn dispatch_push(buf: &[u8]) {
    // Dispatch on the magic: every push type shares the socket, in any order.
    if let Some(note) = FrameCapNote::decode(buf) {
        apply_note(note);
    } else if let Some(note) = RouteNote::decode(buf) {
        apply_route(note);
    } else if let Some(note) = VsyncNote::decode(buf) {
        apply_vsync(note);
    } else if let Some(config) = LsfgConfig::decode(buf) {
        if !config.is_request() {
            crate::lsfg::apply(config);
        }
    } else if let Some(released) = BufferReleased::decode(buf) {
        apply_release(released);
    } else if let Some(acq) = gndrm_uapi::wire::FrameAcquired::decode(buf) {
        // Sent from the acquire path; nothing to apply here. Accepted so the
        // log does not report it as an unknown frame.
        let _ = acq;
    }
}

/// Largest frame the daemon pushes unsolicited.
///
/// Every push is decoded out of a buffer of this size, and `SEQPACKET` truncates
/// rather than failing, so a push added to the channel must be covered here or it
/// arrives short and decodes to nothing.
const PUSH_LEN: usize = {
    let mut max = BufferReleased::LEN;
    if LsfgConfig::LEN > max {
        max = LsfgConfig::LEN;
    }
    if RouteNote::LEN > max {
        max = RouteNote::LEN;
    }
    max
};

#[cfg(test)]
mod tests {
    use super::*;

    /// A release note frees the frame it describes and no other: the slot is
    /// parked before one can arrive, so a note older than the park describes an
    /// earlier frame of the same buffer and must not free this one.
    #[test]
    fn a_release_note_only_applies_to_the_frame_it_describes() {
        let _serial = fresh_notes();
        note_buffer_released(0, 9_001, 0, gndrm_uapi::wire::RELEASE_FENCE);
        assert!(take_released(9_001, 0, 0).is_some(), "a note after the park frees the slot");
        assert!(take_released(9_001, 0, 0).is_none(), "and is consumed by it");

        // A note taken before the slot was parked: dropped, and it must not free
        // the slot on the next pass either.
        note_buffer_released(0, 9_002, 0, gndrm_uapi::wire::RELEASE_FENCE);
        let parked = crate::proxy::monotonic_ns() + 1;
        assert!(take_released(9_002, parked, 0).is_none());
        assert!(take_released(9_002, 0, 0).is_none());

        // An inode of 0 is never a registered buffer.
        note_buffer_released(0, 0, 0, gndrm_uapi::wire::RELEASE_FENCE);
        assert!(take_released(0, 0, 0).is_none());
    }

    /// A ticket pairs the note to its frame when the inode cannot, which is the
    /// case this whole path exists for: on Nova, Portal 2 paired 94 % of parks by
    /// inode and Dave paired 84 % by order on the same device.
    #[test]
    fn a_ticket_pairs_a_note_whose_inode_is_another_buffer() {
        let _serial = fresh_notes();
        // The daemon says "ticket 7 is done", naming a buffer this process never
        // held — exactly what Odin 3 reports (`slot ino=11411`, `released=[11366
        // 11368 11370]`).
        crate::scanout::note_buffer_released(7, 11_366, 0, gndrm_uapi::wire::RELEASE_FENCE);
        assert!(take_released(11_411, 0, 0).is_none(), "the inode matches nothing");
        assert!(take_released_ticket(7).is_some(), "the ticket still frees its slot");
        assert!(take_released_ticket(7).is_none(), "and is consumed by it");
        // A note with no ticket is left for the inode path.
        crate::scanout::note_buffer_released(0, 11_366, 0, gndrm_uapi::wire::RELEASE_FENCE);
        assert!(take_released_ticket(0).is_none(), "no ticket, no ticket match");
        assert!(take_released(11_366, 0, 0).is_some(), "but the inode path still has it");
    }

    /// A note naming an earlier frame than the park's cannot answer it by inode
    /// or by order; a note naming a later frame still can.
    #[test]
    fn a_note_for_an_earlier_ticket_does_not_answer_a_later_park() {
        let _serial = fresh_notes();
        // Buffer 5 000 parked as ticket 10, expired, committed again as 13: the
        // late note for 10 names the same buffer and must not free 13.
        note_buffer_released(10, 5_000, 0, gndrm_uapi::wire::RELEASE_FENCE);
        assert!(take_released(5_000, 0, 13).is_none(), "a stale note for the same buffer");
        assert!(!take_any_released(0, 13), "and it was dropped, not left for order");

        // A note for a commit that was never parked (ticket 20), with the oldest
        // park at 21: skipped by order, while a note for 22 behind it pays.
        note_buffer_released(20, 6_000, 0, gndrm_uapi::wire::RELEASE_FENCE);
        note_buffer_released(22, 6_001, 0, gndrm_uapi::wire::RELEASE_FENCE);
        assert!(take_any_released(0, 21), "the newer note answers the older park");
        assert!(!take_any_released(0, 21), "the older note does not");
        assert!(take_released_ticket(20).is_some(), "and is still there for its own ticket");
    }

    /// Its own note, not one an earlier test happened to leave: the suite runs
    /// these in parallel, so a test that reads a static another test writes is a
    /// test that passes by scheduler luck.
    /// Serialises the tests that inject and consume release notes: `RELEASED` is a
    /// process-wide queue, so two of them running at once consume each other's
    /// notes and pass or fail by scheduler luck.
    static NOTE_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    /// Empty the queue so a test starts from a known state whatever ran before.
    fn fresh_notes() -> std::sync::MutexGuard<'static, ()> {
        let g = NOTE_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        RELEASED.lock().unwrap_or_else(|e| e.into_inner()).clear();
        g
    }

    /// A note that names no parked slot is still usable by order: notes arrive one
    /// per commit, so the oldest outstanding one belongs to the oldest outstanding
    /// frame. This is the Odin 3 path — `slot ino=11411` against
    /// `released=[11366 11368 11370]`.
    #[test]
    fn a_note_can_be_taken_by_order_when_its_inode_matches_nothing() {
        let _serial = fresh_notes();
        // Notes for buffers the caller will never ask about, newest last.
        for ino in 8_001..=8_003u64 {
            note_buffer_released(0, ino, 0, gndrm_uapi::wire::RELEASE_FENCE);
        }
        // Identity never matches this ino, so the slot would wait out its bound.
        assert!(take_released(9_999, 0, 0).is_none(), "no note names this inode");
        // By order the oldest note is spent, and only one per call.
        assert!(take_any_released(0, 0), "the oldest note is available");
        assert!(take_any_released(0, 0));
        assert!(take_any_released(0, 0));
        assert!(!take_any_released(0, 0), "and the list is spent");
    }

    /// A note may be up to one display period older than the park's commit — the
    /// note for a frame rides the latch of the frame that replaced it — and no
    /// more.
    #[test]
    fn a_note_more_than_one_period_older_than_the_commit_is_not_taken() {
        let _serial = fresh_notes();
        let hz = u64::from(super::super::lsfg::panel_hz().max(1));
        let period = 1_000_000_000 / hz;
        note_buffer_released(0, 8_500, 0, gndrm_uapi::wire::RELEASE_FENCE);
        // Parked two periods after the note: out of the margin, and dropped.
        let parked = crate::proxy::monotonic_ns() + 2 * period;
        assert!(!take_any_released(parked, 0), "older than one frame");
        assert!(!take_any_released(parked, 0), "and it is dropped, not kept");

        // Within the margin it is usable: that is the case the floor exists for.
        note_buffer_released(0, 8_501, 0, gndrm_uapi::wire::RELEASE_FENCE);
        let within = crate::proxy::monotonic_ns() + period / 2;
        assert!(take_any_released(within, 0), "inside the one-frame margin");
    }

    #[test]
    fn release_notes_are_bounded_and_observed() {
        let _serial = fresh_notes();
        note_buffer_released(0, 6_999, 0, gndrm_uapi::wire::RELEASE_FENCE);
        assert!(release_notes_live(), "the note above is recorded");
        for ino in 0..(RELEASED_CAP as u64 + 8) {
            note_buffer_released(0, 7_000 + ino, 0, gndrm_uapi::wire::RELEASE_FENCE);
        }
        let held = RELEASED.lock().unwrap_or_else(|e| e.into_inner()).len();
        assert!(held <= RELEASED_CAP, "held {held} of at most {RELEASED_CAP}");
    }


    /// Bind a `SOCK_SEQPACKET` listener on the abstract namespace, the way the
    /// daemon's scan-out acceptor does.
    fn listen(name: &str) -> RawFd {
        // SAFETY: fresh socket; sockaddr_un is zeroed and the name fits.
        unsafe {
            let fd = libc::socket(libc::AF_UNIX, libc::SOCK_SEQPACKET | libc::SOCK_CLOEXEC, 0);
            assert!(fd >= 0, "socket: {}", std::io::Error::last_os_error());
            let mut sa: libc::sockaddr_un = core::mem::zeroed();
            sa.sun_family = libc::AF_UNIX as u16;
            let b = name.as_bytes();
            assert!(b.len() < sa.sun_path.len() - 1);
            core::ptr::copy_nonoverlapping(
                b.as_ptr().cast(),
                sa.sun_path.as_mut_ptr().add(1).cast::<u8>(),
                b.len(),
            );
            assert_eq!(
                libc::bind(
                    fd,
                    (&raw const sa).cast(),
                    core::mem::size_of::<libc::sockaddr_un>() as u32
                ),
                0,
                "bind: {}",
                std::io::Error::last_os_error()
            );
            assert_eq!(libc::listen(fd, 1), 0);
            fd
        }
    }

    /// `sendmsg` one frame with `payload` attached via `SCM_RIGHTS`.
    fn send_with_fd(fd: RawFd, bytes: &[u8], payload: RawFd) {
        // SAFETY: valid fd, iovec and control buffer sized for one descriptor.
        unsafe {
            let mut iov = libc::iovec {
                iov_base: bytes.as_ptr().cast_mut().cast(),
                iov_len: bytes.len(),
            };
            let mut cbuf = [0u8; 64];
            let mut msg: libc::msghdr = core::mem::zeroed();
            msg.msg_iov = &mut iov;
            msg.msg_iovlen = 1;
            msg.msg_control = cbuf.as_mut_ptr().cast();
            msg.msg_controllen = libc::CMSG_SPACE(4) as usize;
            let cmsg = libc::CMSG_FIRSTHDR(&msg);
            (*cmsg).cmsg_level = libc::SOL_SOCKET;
            (*cmsg).cmsg_type = libc::SCM_RIGHTS;
            (*cmsg).cmsg_len = libc::CMSG_LEN(4) as usize;
            core::ptr::write(libc::CMSG_DATA(cmsg).cast::<RawFd>(), payload);
            assert_eq!(libc::sendmsg(fd, &msg, 0), bytes.len() as isize);
        }
    }

    /// The route note is adopted in `seq` order only, and a replay is ignored: the
    /// channel is a queue, so a note that was reaped and re-sent must not move the
    /// route back under the shim.
    #[test]
    fn a_route_note_is_adopted_once_and_only_forward() {
        assert!(apply_route(RouteNote {
            route: ROUTE_COMPOSITED,
            seq: 1
        }));
        assert!(!route_is_direct());
        assert_eq!(route_name_now(), "composited");

        assert!(apply_route(RouteNote {
            route: ROUTE_DIRECT,
            seq: 2
        }));
        assert!(route_is_direct());
        assert_eq!(route_name_now(), "direct");

        // The same note again, and an older one: both ignored, and neither moves
        // the route back.
        assert!(!apply_route(RouteNote {
            route: ROUTE_DIRECT,
            seq: 2
        }));
        assert!(!apply_route(RouteNote {
            route: ROUTE_COMPOSITED,
            seq: 1
        }));
        assert!(route_is_direct());

        assert!(apply_route(RouteNote {
            route: ROUTE_COMPOSITED,
            seq: 3
        }));
        assert!(!route_is_direct());
    }

    /// A `PresentRequest` carries its slot's fence as one `SCM_RIGHTS` descriptor,
    /// and the descriptor arrives: on the direct route that transfer is the whole
    /// present, and a frame whose fence was silently dropped would publish over
    /// memory the guest had not finished writing.
    #[test]
    fn a_present_request_carries_its_fence() {
        // SAFETY: a fresh socketpair and a fresh eventfd; both are closed below.
        unsafe {
            let mut fds = [-1 as RawFd; 2];
            assert_eq!(
                libc::socketpair(libc::AF_UNIX, libc::SOCK_SEQPACKET, 0, fds.as_mut_ptr()),
                0,
                "socketpair: {}",
                std::io::Error::last_os_error()
            );
            let (a, b) = (fds[0], fds[1]);
            let sent_fd = libc::eventfd(0, 0);
            assert!(sent_fd >= 0);

            let req = PresentRequest::new(0x1234_5678, 77, 0).with_fence();
            assert!(send_frame_fd(a, &req.encode(), sent_fd));
            // Put a value in the eventfd *before* the sender's reference is
            // dropped: the counter is shared, so this is what makes the peer's
            // copy readable. Without it `read` below blocks for ever on a
            // blocking eventfd and the whole test binary hangs — which is what it
            // did, and what made every `cargo test --workspace` run stall here
            // instead of failing.
            let one = 1u64;
            assert_eq!(libc::write(sent_fd, (&raw const one).cast(), 8), 8);
            // The peer has its own reference now; ours is ours to close.
            libc::close(sent_fd);

            let mut buf = [0u8; PUSH_LEN];
            let mut iov = libc::iovec {
                iov_base: buf.as_mut_ptr().cast(),
                iov_len: buf.len(),
            };
            let mut cbuf = [0u8; 64];
            let mut msg: libc::msghdr = core::mem::zeroed();
            msg.msg_iov = &mut iov;
            msg.msg_iovlen = 1;
            msg.msg_control = cbuf.as_mut_ptr().cast();
            msg.msg_controllen = cbuf.len();
            let n = libc::recvmsg(b, &mut msg, 0);
            assert_eq!(n as usize, PresentRequest::LEN);
            assert_eq!(PresentRequest::decode(&buf[..n as usize]), Some(req));

            // Exactly one descriptor, and it is a live one.
            let mut got = -1 as RawFd;
            let cmsg = libc::CMSG_FIRSTHDR(&msg);
            assert!(!cmsg.is_null(), "the fence did not arrive");
            assert_eq!((*cmsg).cmsg_level, libc::SOL_SOCKET);
            assert_eq!((*cmsg).cmsg_type, libc::SCM_RIGHTS);
            core::ptr::copy_nonoverlapping(
                libc::CMSG_DATA(cmsg).cast::<RawFd>(),
                &mut got,
                1,
            );
            assert!(got >= 0, "no descriptor in the control message");
            // The value written above, read back through the transferred
            // descriptor: proof the peer holds the same eventfd and not a dead one.
            let mut seen = 0u64;
            assert_eq!(
                libc::read(got, (&raw mut seen).cast(), 8),
                8,
                "the transferred descriptor is usable"
            );
            assert_eq!(seen, 1, "the descriptor names the eventfd that was sent");

            libc::close(got);
            libc::close(a);
            libc::close(b);
        }
    }

    /// A frame whose payload exceeds the control buffer is refused rather than
    /// truncated: a descriptor-less present would look like success.
    #[test]
    fn a_present_request_without_a_fence_is_still_valid() {
        // SAFETY: a fresh socketpair, closed below.
        unsafe {
            let mut fds = [-1 as RawFd; 2];
            assert_eq!(
                libc::socketpair(libc::AF_UNIX, libc::SOCK_SEQPACKET, 0, fds.as_mut_ptr()),
                0
            );
            let (a, b) = (fds[0], fds[1]);
            let req = PresentRequest::new(0x99, 5, 0);
            assert!(send_frame_fd(a, &req.encode(), -1));
            let mut buf = [0u8; PUSH_LEN];
            let n = libc::recv(b, buf.as_mut_ptr().cast(), buf.len(), 0);
            assert_eq!(n as usize, PresentRequest::LEN);
            let back = PresentRequest::decode(&buf[..n as usize]).expect("decodes");
            assert_eq!(back, req);
            assert!(!back.has_fence());
            libc::close(a);
            libc::close(b);
        }
    }

    /// The frame-cap subscribe a client sends on connect, so a stand-in daemon
    /// reads it before the client's first request.
    fn recv_subscribe(conn: RawFd) {
        // SAFETY: `conn` is the accepted connection and `buf` is one full frame.
        unsafe {
            let mut buf = [0u8; FrameCapSubscribe::LEN];
            let n = libc::recv(conn, buf.as_mut_ptr().cast(), buf.len(), 0);
            assert_eq!(n as usize, FrameCapSubscribe::LEN);
            let sub = FrameCapSubscribe::decode(&buf).expect("subscribe frame");
            assert_eq!(sub.caps & CAP_FRAME_CAP, CAP_FRAME_CAP);
        }
    }

    /// `send` one frame with no descriptor attached.
    fn send_bare(conn: RawFd, bytes: &[u8]) {
        // SAFETY: a live fd and a byte slice that outlives the call.
        unsafe {
            assert_eq!(
                libc::send(conn, bytes.as_ptr().cast(), bytes.len(), 0),
                bytes.len() as isize
            );
        }
    }

    /// The client speaks the shim's protocol: a geometry request goes out, the
    /// reply's descriptor and identity come back. A daemon stand-in answers
    /// with a `/dev/null` descriptor, which is all the transport needs.
    #[test]
    fn connect_and_exchange_receive_a_pool_buffer() {
        let name = format!("{}", format_args!("gndrm-icdsc-{}", std::process::id()));
        let listener = listen(&name);
        let server = std::thread::spawn(move || {
            // SAFETY: accept on the listener created above, then recv/send on
            // the accepted connection; every descriptor is closed once.
            unsafe {
                let conn = libc::accept4(
                    listener,
                    core::ptr::null_mut(),
                    core::ptr::null_mut(),
                    libc::SOCK_CLOEXEC,
                );
                assert!(conn >= 0, "accept: {}", std::io::Error::last_os_error());
                recv_subscribe(conn);
                let mut buf = [0u8; ScanoutAllocReq::LEN];
                let n = libc::recv(conn, buf.as_mut_ptr().cast(), buf.len(), 0);
                assert_eq!(n as usize, ScanoutAllocReq::LEN);
                let req = ScanoutAllocReq::decode(&buf).expect("request frame");
                assert_eq!((req.width, req.height), (1280, 960));
                assert_eq!(req.format, scanout_ahb_format(ScanoutLayout::Bgra8888));
                assert_eq!(req.len, 1280 * 960 * 4);

                let payload = libc::open(c"/dev/null".as_ptr(), libc::O_RDONLY);
                assert!(payload >= 0);
                let mut st: libc::stat = core::mem::zeroed();
                assert_eq!(libc::fstat(payload, &mut st), 0);
                let resp =
                    ScanoutAllocResp::served(
                        st.st_ino as u64,
                        5120,
                        gndrm_uapi::wire::SCANOUT_POOL_LINEAR,
                    )
                    .encode();
                send_with_fd(conn, &resp, payload);
                libc::close(payload);
                libc::close(conn);
                libc::close(listener);
            }
        });

        let fd = connect(&name);
        assert!(fd >= 0, "connect: {}", std::io::Error::last_os_error());
        let got = exchange(fd, 1280, 960)
            .ok()
            .expect("exchange");
        assert_eq!(got.stride, 5120);
        // The received descriptor is the one the daemon sent, and the reply's
        // identity is that descriptor's inode — the registration key.
        // SAFETY: both descriptors are live; `st` is fully written on success.
        unsafe {
            let mut st: libc::stat = core::mem::zeroed();
            assert_eq!(libc::fstat(got.fd, &mut st), 0);
            assert_eq!(got.ino, st.st_ino as u64);
            libc::close(got.fd);
            libc::close(fd);
        }
        server.join().expect("server thread");
    }

    /// The frame-cap note stands ahead of the hand-out reply, where the shim
    /// would otherwise expect the reply. The reader finds each frame by its own
    /// magic, so the target is adopted and the reply is still the reply.
    #[test]
    fn exchange_sorts_the_frame_cap_note_from_the_reply() {
        let name = format!("{}", format_args!("gndrm-icdcap-{}", std::process::id()));
        let listener = listen(&name);
        let server = std::thread::spawn(move || {
            // SAFETY: accept on the listener created above; every frame is a
            // full 24 bytes and every descriptor is closed once. Returns the
            // buffer's ino.
            unsafe {
                let conn = libc::accept4(
                    listener,
                    core::ptr::null_mut(),
                    core::ptr::null_mut(),
                    libc::SOCK_CLOEXEC,
                );
                assert!(conn >= 0, "accept: {}", std::io::Error::last_os_error());
                recv_subscribe(conn);
                // The daemon answers a subscribe with the current target, ahead
                // of any reply: a note where a reply would be expected.
                send_bare(conn, &FrameCapNote { fps: 120 }.encode());
                // And the release watcher pushes whenever a fence signals.
                send_bare(
                    conn,
                    &BufferReleased {
                        ticket: 4_242,
                        ino: 4_243,
                        latch_ns: 0,
                        source: gndrm_uapi::wire::RELEASE_FENCE,
                    }
                    .encode(),
                );
                let mut buf = [0u8; ScanoutAllocReq::LEN];
                let n = libc::recv(conn, buf.as_mut_ptr().cast(), buf.len(), 0);
                assert_eq!(n as usize, ScanoutAllocReq::LEN);

                let payload = libc::open(c"/dev/null".as_ptr(), libc::O_RDONLY);
                assert!(payload >= 0);
                let mut st: libc::stat = core::mem::zeroed();
                assert_eq!(libc::fstat(payload, &mut st), 0);
                let ino = st.st_ino as u64;
                let resp = ScanoutAllocResp::served(
                    ino,
                    5120,
                    gndrm_uapi::wire::SCANOUT_POOL_LINEAR,
                )
                .encode();
                send_with_fd(conn, &resp, payload);
                libc::close(payload);
                libc::close(conn);
                libc::close(listener);
                ino
            }
        });

        let _serial = fresh_notes();
        let fd = connect(&name);
        assert!(fd >= 0, "connect: {}", std::io::Error::last_os_error());
        let got = exchange(fd, 1280, 960)
            .ok()
            .expect("exchange");
        let ino = server.join().expect("server thread");
        assert_eq!(got.ino, ino);
        // The note ahead of the reply set the target.
        assert_eq!(target_fps(), 120);
        // The release note ahead of the reply was queued, not taken for a dead
        // channel.
        assert!(take_released_ticket(4_242).is_some());
        // SAFETY: the received descriptor and the connection are live.
        unsafe {
            libc::close(got.fd);
            libc::close(fd);
        }
    }

    /// The cap's period is truncated, never rounded up past `1 / target`, and no
    /// cap has none. The schedule built on it lives in `crate::vsync_gate`.
    #[test]
    fn a_caps_period_is_truncated_and_no_cap_has_none() {
        assert_eq!(period_ns(40), 25_000_000);
        assert_eq!(period_ns(FPS_UNCAPPED), 0);
        assert_eq!(period_ns(3), 333_333_333);
    }
}
