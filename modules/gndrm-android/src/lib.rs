//! # gndrm-android (`libgamenative_drm.so`)
//!
//! The in-app half of gamenative-drm (doc `02` §7): JNI entry points called
//! from GameNative's display screen, the SEQPACKET server gamescope's shim
//! connects to, and the native SurfaceControl presenter (doc `android/06`,
//! see `asc.rs`).
//!
//! JNI class: `app.gamenative.display.GameNativeDrm`.
//!
//! Lifecycle: `nativeStart(socket, surface, w, h)` → the SurfaceControl
//! layer is created on a dedicated server thread → accept the RPC and event
//! connections → `serve()`, while a second thread accepts the scan-out
//! allocator channel for as long as the session runs. `nativeStop()` shuts the
//! sockets down (unblocks accept/recv), joins the threads (presenter teardown
//! happens on the server thread), releases the window.
//!
//! A display power cycle is not a teardown. `nativeRetargetSurface(surface, w,
//! h)` rebuilds only the publish layer from the new window and re-presents
//! the retained last frame, keeping the listen sockets, the object stores and
//! the gamescope connection alive; `nativeStop()` stays the session-exit path.
//!
//! The session's vblank grid is not a caller concern. The mode's rate is the
//! display's: the app supplies it through `nativeSetPanelRefreshHz` before
//! `nativeStart`, and it is what the connector advertises. The flip events'
//! timestamps follow the display's own vsync, read from `AChoreographer` while a
//! session runs (`choreographer.rs`), with the latch grid (`vsync.rs`) as the
//! fallback and a walk of the mode's interval until either has reported.
//!
//! The mode's *size* is the other session-level input. `nativeStart` takes it
//! from the window unless the app named one through `nativeSetScanoutGeometry`
//! first, and a size below the window's is what keeps a session off the panel's
//! pixel count: gamescope composites at the mode, the presenter scales the layer
//! up into the window, and the display's compositor does the upscale. A size
//! that does not fit the window is refused and the window's is the mode.
//!
//! On non-Android targets this crate is an empty stub so host-side
//! workspace gates (fmt/clippy/test) stay green; the real gates for this
//! module are `tools/build-android.sh` and on-device runs.

#![deny(clippy::all)]
#![cfg(target_os = "android")]

mod asc;
mod choreographer;
mod dump;
pub mod ffi;
mod foreign;
mod injector;
mod layout;
#[macro_use]
mod log;
mod log_policy;
mod probe;
mod vsync;

use std::collections::HashMap;
use std::io;
use std::os::fd::RawFd;
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex, OnceLock, PoisonError, Weak};
use std::thread;
use std::time::Duration;

use jni::objects::{GlobalRef, JClass, JObject, JStaticMethodID, JString};
use jni::sys::{jboolean, jfloat, jint, jstring};
use jni::{JNIEnv, JavaVM};
use jni::signature::{Primitive, ReturnType};

use gndrm_daemon::diag;
use gndrm_daemon::server;
use gndrm_daemon::{
    reset_hdr_output_cache, reset_modifier_family, reset_scanout_layout,
    reset_scanout_pool_layouts, reset_verbose_logging, select_modifier_family, select_scanout_layout,
    select_scanout_pool_layouts, Device, FrameCap, NullPresenter, PanelDesc,
};
use gndrm_uapi::wire::LsfgConfig;

/// Return codes are negative errno-style values (`0` = success).
const E_BUSY: jint = -16;
const E_INVAL: jint = -22;
const E_FAULT: jint = -14;
const E_IO: jint = -5;
/// `nativeRetargetSurface` with no running session; the caller starts one.
const E_NOENT: jint = -2;

/// Whether the session's first frame has been committed. The booting splash
/// clears on that transition: until a frame is on the panel there is nothing
/// but the desktop behind it, which is what the splash covers.
pub(crate) static FIRST_FRAME_COMMITTED: AtomicBool = AtomicBool::new(false);

/// The session's fps cap: the target the app set, which the scan-out channel
/// hands to a subscribed shim on its subscribe and pushes again whenever it
/// changes (see [`gndrm_daemon::FrameCap`]). Written by the JNI setter, read by
/// the scan-out channel. Process-lifetime, like the panel rate: a target set
/// once survives a session restart.
pub(crate) static FRAME_CAP: Mutex<FrameCap> = Mutex::new(FrameCap::new());

/// The scan-out thread's cap-change eventfd, so
/// [`Java_app_gamenative_display_GameNativeDrm_nativeSetFpsLimit`] can wake a
/// [`asc::serve_scanout`] parked in `poll` and have it push a new target to the
/// shim. `-1` while no scan-out thread holds one.
static CAP_CHANGED_FD: AtomicI32 = AtomicI32::new(-1);

/// Frame-generation settings pushed by the app through
/// [`Java_app_gamenative_display_GameNativeDrm_nativeSetLsfgConfig`] and handed
/// to the shim when it asks on the scan-out channel. Whether the app configured a
/// session at all is [`LSFG_CONFIGURED`], not a sentinel in these fields: an
/// explicit `enabled = 0` is a real answer the shim must honour.
static LSFG_SETTINGS: Mutex<LsfgConfig> = Mutex::new(LsfgConfig {
    enabled: 0,
    multiplier: 0,
    flow_per_mille: 0,
    performance: 0,
    fps_limit: 0,
    present_mode: 0,
    dll: [0; gndrm_uapi::wire::LSFG_DLL_PATH_MAX],
    refresh_mhz: 0,
});

/// Whether the app has pushed any settings this process. A push of `enabled = 0`
/// is a real answer ("off") and must not be confused with "never configured",
/// which is what the shim falls back to the environment for.
static LSFG_CONFIGURED: AtomicBool = AtomicBool::new(false);

/// The settings the shim should use, or `None` when the app never set any.
pub(crate) fn lsfg_settings() -> Option<LsfgConfig> {
    let mut settings = *LSFG_SETTINGS.lock().unwrap_or_else(|e| e.into_inner());
    // The panel rate is the daemon's, not the app's: it arrives through
    // `nativeSetPanelRefreshHz` before the session starts. The presenter paces on
    // its own grid and only reports against this.
    settings.refresh_mhz = gndrm_daemon::advertised_refresh_mhz();
    LSFG_CONFIGURED.load(Ordering::Relaxed).then_some(settings)
}

/// Whether a presenter is placing generated frames on the panel's latch grid:
/// frame generation is on. That is when the grid's lead can be measured.
pub(crate) fn lsfg_pacing() -> bool {
    lsfg_settings().is_some_and(|s| s.enabled != 0 && s.multiplier >= 2)
}

/// The display's rate in millihertz as the app reported it, 0 when it has not. The
/// daemon owns it: it is the connector's mode, and it follows the display.
pub(crate) fn panel_refresh_mhz() -> u32 {
    gndrm_daemon::advertised_refresh_mhz()
}

/// `GameNativeDrm.nativeSetLsfgConfig(enabled, multiplier, flowPerMille,
/// performance, fpsLimit, presentMode, dllPath)`.
///
/// Called by the app before or during a session; the value is read when the
/// shim asks, so a change reaches the next device the guest creates.
#[no_mangle]
pub extern "system" fn Java_app_gamenative_display_GameNativeDrm_nativeSetLsfgConfig(
    mut env: JNIEnv,
    _class: JClass,
    enabled: jboolean,
    multiplier: jint,
    flow_per_mille: jint,
    performance: jboolean,
    fps_limit: jint,
    present_mode: jint,
    dll: JString,
) {
    // Read the string before the guarded section: `JNIEnv` is not unwind-safe.
    let dll_path = env
        .get_string(&dll)
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    if let Err(e) = std::panic::catch_unwind(|| {
        let mut settings = LSFG_SETTINGS.lock().unwrap_or_else(|e| e.into_inner());
        settings.enabled = u32::from(enabled != 0);
        settings.multiplier = multiplier.clamp(0, 4) as u32;
        settings.flow_per_mille = flow_per_mille.clamp(0, 1000) as u32;
        settings.performance = u32::from(performance != 0);
        settings.fps_limit = fps_limit.max(0) as u32;
        // The QuickMenu's present mode for generation: 1 = fifo, anything else
        // mailbox. Generation has no third option — a generated frame cannot be
        // told apart from a tear if it is flipped mid-scan — so the range is
        // pinned here rather than trusted from the caller.
        settings.present_mode = u32::from(present_mode == 1);
        // The presenter cannot read the container's environment, so the path of
        // the DLL it has to read the shaders from rides with the settings.
        settings.set_dll_path(&dll_path);
        LSFG_CONFIGURED.store(true, Ordering::Relaxed);
        // Wake a subscribed shim: it reads the pushed settings on its next
        // release, so a change made in the Quick Menu lands within a frame.
        let fd = CAP_CHANGED_FD.load(Ordering::Relaxed);
        if fd >= 0 {
            let one: u64 = 1;
            // SAFETY: the cap-change eventfd, live while a scan-out thread holds
            // it; EFD_NONBLOCK and one increment cannot fill the counter.
            unsafe { libc::write(fd, (&raw const one).cast(), 8) };
        }
    }) {
        report_panic("gndrm-lsfg", e.as_ref());
    }
}

/// The scan-out size the app asked the session to present at, supplied through
/// [`Java_app_gamenative_display_GameNativeDrm_nativeSetScanoutGeometry`] before
/// the session starts; `None` until then, and then the window's size is the mode.
///
/// It is the emulated connector's mode — what gamescope composites at, and what
/// the scan-out pool allocates — not the window's size. Below the window's it is
/// what keeps a session off the panel's pixel count: gamescope composites at this
/// size and the presenter scales the layer up into the window, so the display's
/// own compositor does the upscale. A size that does not fit the window is
/// refused at `nativeStart`, whose window is then the mode (see
/// [`scanout_geometry`]).
///
/// Session-level and read once, like the panel rate: the mode is built when
/// `nativeStart` assembles the [`PanelDesc`], so a value set afterwards does not
/// reach the running session. Process-lifetime, not reset per session.
static SCANOUT_GEOMETRY: Mutex<Option<(u32, u32)>> = Mutex::new(None);

/// The mode geometry for a window of `win_w`x`win_h`: the size the app asked for
/// when it fits, else the window's own.
///
/// A mode larger than the window would composite more pixels than the display
/// can show and then have them scaled back down, so it is refused rather than
/// clamped to an aspect nobody asked for: the connector then advertises the
/// window's size, which is the pre-setting behaviour, and gamescope's `-W/-H`
/// (the requested size) matches no mode and falls back to it.
fn scanout_geometry(win_w: u16, win_h: u16) -> (u16, u16) {
    let Some((want_w, want_h)) = *SCANOUT_GEOMETRY.lock().unwrap_or_else(|e| e.into_inner()) else {
        return (win_w, win_h);
    };
    if want_w >= 64 && want_h >= 64 && want_w <= u32::from(win_w) && want_h <= u32::from(win_h) {
        (want_w as u16, want_h as u16)
    } else {
        log_info!(
            "{}",
            format_args!("scan-out geometry {want_w}x{want_h} does not fit the {win_w}x{win_h} window; the mode is the window")
        );
        (win_w, win_h)
    }
}

/// The app's `JavaVM`, cached from the first JNI entry point (`nativeStart`).
/// Needed by the presenter and scan-out threads, which are Rust-spawned threads
/// with no `JNIEnv` of their own: they attach with
/// [`JavaVM::attach_current_thread`] to emit the app's events. Set once per
/// process; a missing VM only means the events cannot be pushed.
static JAVA_VM: OnceLock<JavaVM> = OnceLock::new();

/// Global ref to `GameNativeDrm`, resolved on a Java thread by
/// [`cache_java_vm`]. A name lookup from a Rust-spawned thread cannot work: an
/// attached native thread has no context class loader, so `FindClass` falls back
/// to the system loader, which cannot see app classes.
static CALLBACK_CLASS: OnceLock<GlobalRef> = OnceLock::new();

/// Cache the process `JavaVM` and the callback class from a JNI entry point. Best-effort: any failure
/// is logged and ignored — the rest of the daemon does not depend on it.
fn cache_java_vm(env: &mut JNIEnv) {
    match env.get_java_vm() {
        Ok(vm) => {
            if JAVA_VM.set(vm).is_ok() {
                log_info!("{}", "cached JavaVM for JNI callbacks");
            }
        }
        Err(e) => log_warn!("{}", format_args!("get_java_vm failed: {e}")),
    }
    match env.find_class("app/gamenative/display/GameNativeDrm") {
        Ok(class) => match env.new_global_ref(class) {
            Ok(global) => {
                if CALLBACK_CLASS.set(global).is_ok() {
                    log_info!(
                        "cached GameNativeDrm class for JNI callbacks"
                    );
                }
            }
            Err(e) => log_warn!(
                "{}",
                format_args!("new_global_ref(GameNativeDrm) failed: {e}")
            ),
        },
        Err(e) => {
            log_warn!(
                "{}",
                format_args!("find_class(GameNativeDrm) failed: {e}")
            );
            let _ = env.exception_clear();
        }
    }
}

/// Emit `AndroidEvent.ClearBootingSplash` on the app's event bus. Best-effort —
/// a failure to attach, a missing cached VM, or a failing call is logged and
/// swallowed; nothing on this path may panic.
pub(crate) fn clear_booting_splash() {
    let outcome = call_app_static("clearBootingSplash");
    // One-shot: the last hop of the splash-clear chain. A failure is always
    // logged — it is the only signal that the app's splash was never cleared —
    // while success is opt-in with the rest of the daemon diagnostics, so a
    // shipped session does not narrate its startup.
    {
        static LOGGED: AtomicBool = AtomicBool::new(false);
        let failed = matches!(outcome, AppCall::Failed);
        if !LOGGED.swap(true, Ordering::Relaxed) && (failed || gndrm_daemon::verbose_logging()) {
            crate::log_always!(
                "{}",
                format_args!("gndrm-daemon: splash-clear upcall clearBootingSplash outcome={}",
                    if failed { "failed" } else { "ok" })
            );
        }
    }
}

/// Tell the app's frame-time ring that the session produced one frame: one the
/// guest acquired, or one frame generation inserted.
///
/// Called from the scan-out channel, once per frame the producer reports — not
/// from the publish path. What the display latched is a different number and the
/// smaller one: the mode is the panel's own rate, so a session capped above it
/// produces more frames than the panel can show, and the ring is what makes that
/// visible. Best-effort, and a no-op on the app side when the ring is not
/// running.
pub(crate) fn notify_frame_published() {
    let _ = call_app_static("onFramePublished");
}

/// Store a new cap target and, when it changed, wake the scan-out channel so it
/// pushes the new value to a subscribed shim.
fn set_frame_cap_target(fps: u32) {
    let changed = FRAME_CAP
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .set_target_fps(fps);
    if !changed {
        return;
    }
    let fd = CAP_CHANGED_FD.load(Ordering::Relaxed);
    if fd >= 0 {
        let one: u64 = 1;
        // SAFETY: `fd` is the cap-change eventfd, created by the scan-out
        // thread and closed only after that thread is joined, so it is live
        // here; the write is non-blocking (EFD_NONBLOCK) and a single
        // increment cannot fill the counter.
        unsafe { libc::write(fd, (&raw const one).cast(), 8) };
    }
}

/// Clear the booting splash on the session's first committed frame; later
/// commits return without calling the app.
pub(crate) fn clear_booting_splash_on_first_frame() {
    if !FIRST_FRAME_COMMITTED.swap(true, Ordering::Relaxed) {
        clear_booting_splash();
    }
}

/// Outcome of a [`call_app_static`] upcall, so a caller can report the link it
/// owns instead of a failure being indistinguishable from a success.
#[derive(Clone, Copy)]
enum AppCall {
    /// The method ran to completion with no pending Java exception.
    Ok,
    /// The call could not be made (no cached VM or class, attach failed), or the
    /// method threw. The reason is logged; a thrown exception is cleared here so
    /// it cannot poison the calling thread.
    Failed,
}

/// Resolved `()V` upcall ids, so a per-frame publish does not pay a
/// `GetStaticMethodID` plus two `CString` builds for the name and signature on
/// every call. The class is cached for the process lifetime, so an entry here
/// cannot outlive the class it points into; a failure re-resolves next time.
static METHOD_IDS: Mutex<Option<HashMap<String, JStaticMethodID>>> = Mutex::new(None);

/// The id for `method` on `class`, resolved once and then reused.
fn static_method_id(
    env: &mut JNIEnv,
    class: &GlobalRef,
    method: &str,
) -> Option<JStaticMethodID> {
    {
        let cache = METHOD_IDS.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(id) = cache.as_ref().and_then(|m| m.get(method)) {
            return Some(*id);
        }
    }
    let id = env.get_static_method_id(class, method, "()V").ok()?;
    let mut cache = METHOD_IDS.lock().unwrap_or_else(PoisonError::into_inner);
    cache
        .get_or_insert_with(HashMap::new)
        .insert(method.to_owned(), id);
    Some(id)
}

/// Attach the calling thread (kept attached — a per-frame caller keeps one
/// attachment instead of re-attaching each call, and the thread dies with the
/// session), call a no-arg static method on `GameNativeDrm`. The class must be
/// resolved on a Java thread, so it comes from [`CALLBACK_CLASS`]; every failure
/// is logged and swallowed.
fn call_app_static(method: &str) -> AppCall {
    let Some(vm) = JAVA_VM.get() else {
        log_warn!(
            "{}",
            format_args!("{method}: no cached JavaVM; call skipped")
        );
        return AppCall::Failed;
    };
    let Some(class) = CALLBACK_CLASS.get() else {
        log_warn!(
            "{}",
            format_args!("{method}: GameNativeDrm class not cached; call skipped")
        );
        return AppCall::Failed;
    };
    let mut env = match vm.attach_current_thread_permanently() {
        Ok(env) => env,
        Err(e) => {
            log_warn!(
                "{}",
                format_args!("{method}: attach_current_thread failed: {e}")
            );
            return AppCall::Failed;
        }
    };
    let Some(method_id) = static_method_id(&mut env, class, method) else {
        log_warn!("{}", format_args!("{method}: no static id for ()V"));
        return AppCall::Failed;
    };
    // SAFETY: `method_id` was resolved from this same cached class and ids stay
    // valid for the life of the class, which is never unloaded here.
    let call = unsafe {
        env.call_static_method_unchecked(
            class,
            method_id,
            ReturnType::Primitive(Primitive::Void),
            &[],
        )
    };
    match call {
        Ok(_) => {
            // A `()V` call comes back `Ok` even when the Java body threw: the
            // jni crate never inspects the pending exception on its void path,
            // so the throw would be reported as a success and left pending on
            // this thread, where every later JNI call is undefined. Check it
            // here, name it, and clear it.
            if let Ok(true) = env.exception_check() {
                let _ = env.exception_describe();
                let _ = env.exception_clear();
                log_warn!("{}", format_args!("{method}: threw; exception cleared"));
                return AppCall::Failed;
            }
            log_info!("{}", format_args!("{method}: called"));
            AppCall::Ok
        }
        Err(e) => {
            log_warn!("{}", format_args!("{method}: call failed: {e}"));
            // Never leave a pending exception on this thread.
            let _ = env.exception_clear();
            AppCall::Failed
        }
    }
}

/// Client fds accepted so far (`-1` = not yet). Written by the server
/// thread right after each accept; read by `nativeStop` to unblock a
/// `serve()` stuck in `recvmsg`.
struct AcceptedFds {
    rpc: RawFd,
    event: RawFd,
    /// Current scan-out allocator channel, `-1` while no client holds one. The
    /// acceptor thread rewrites this on every (re)connection; `nativeStop` and
    /// the server thread read it to unblock a `serve_scanout` parked in
    /// `recvmsg`.
    scanout: RawFd,
}

/// Send-able window handle: the raw pointer is only dereferenced on the
/// server thread (presenter lifetime ⊂ thread lifetime) and released in
/// `nativeStop` after the thread is joined.
#[derive(Copy, Clone)]
struct WindowPtr(*mut ffi::ANativeWindow);

// SAFETY: see type docs — dereference happens on exactly one thread.
unsafe impl Send for WindowPtr {}

struct Runtime {
    name: String,
    listener: RawFd,
    /// Dedicated render-node listener (`name + "-render"`): Xwayland's
    /// glamor/dri3 open is served here, one Device per client, so it never
    /// becomes a scan-out channel on `listener` (see `server` module docs).
    render_listener: RawFd,
    /// Stops the render-listener loop in [`stop`].
    render_stop: RawFd,
    render_thread: Option<thread::JoinHandle<()>>,
    fds: Arc<Mutex<AcceptedFds>>,
    window: WindowPtr,
    /// The presenter's state, shared with the JNI thread so a display power
    /// cycle can retarget the publish layer without tearing the session down.
    /// Weak: the server thread's presenter owns the session's strong reference,
    /// so the layer and the pool are still released on the server thread when
    /// `serve` returns.
    asc: Weak<Mutex<asc::AscState>>,
    thread: Option<thread::JoinHandle<()>>,
}

static RUNTIME: Mutex<Option<Runtime>> = Mutex::new(None);

/// Log a caught panic payload, naming the subsystem that stopped. Every
/// containment site funnels through here so a contained panic is always
/// reported rather than silently swallowed.
fn report_panic(subsystem: &str, payload: &(dyn std::any::Any + Send)) {
    let msg = payload
        .downcast_ref::<&str>()
        .copied()
        .or_else(|| payload.downcast_ref::<String>().map(String::as_str))
        .unwrap_or("<non-string panic payload>");
    // UNGATED. A panic report is the only witness that a subsystem died, and the
    // subsystem it names may be the one that owns the channel another subsystem is
    // blocked on — a gated report is how `gndrm-scanout` could vanish from the
    // process without a single line saying so.
    log_always!(
        "{}",
        format_args!("{subsystem}: PANICKED: {msg}; subsystem stopped, app continues")
    );
}

/// Presenter lifetime: the SurfaceControl layer is created on the server
/// thread and released there when `serve` returns (see `asc.rs`, doc
/// `android/06`).
///
/// This is a hard panic barrier: a panic anywhere in the daemon session
/// (device bring-up, the serve loop, the presenter, teardown) stops the
/// display subsystem and is reported, but never unwinds into the JNI caller or
/// aborts the process. The spawned worker threads have their own barriers.
fn server_thread(
    listener: RawFd,
    window: WindowPtr,
    panel: PanelDesc,
    window_size: (u16, u16),
    fds: Arc<Mutex<AcceptedFds>>,
    ready: mpsc::Sender<Result<Arc<Mutex<asc::AscState>>, String>>,
) {
    let caught = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        server_thread_inner(listener, window, panel, window_size, fds, ready);
    }));
    if let Err(e) = caught {
        report_panic("gndrm server", e.as_ref());
    }
}

fn server_thread_inner(
    listener: RawFd,
    window: WindowPtr,
    panel: PanelDesc,
    window_size: (u16, u16),
    fds: Arc<Mutex<AcceptedFds>>,
    ready: mpsc::Sender<Result<Arc<Mutex<asc::AscState>>, String>>,
) {
    // 1. Build the presenter first; it is owned by this thread for the whole
    // session and released when `serve` returns. The shared handle is sent back
    // to `start` so a display power cycle can retarget the layer from JNI.
    // The present route, shared by the presenter (which infers it), the serve
    // thread (which validates commits against it) and the commit worker (which
    // publishes). One instance per session, and a session that leaves the route
    // never returns to it.
    let route = Arc::new(gndrm_daemon::RouteState::new());
    let asc_state = Arc::new(Mutex::new(asc::AscState::new(
        window.0,
        i32::from(panel.width),
        i32::from(panel.height),
        i32::from(window_size.0),
        i32::from(window_size.1),
        Arc::clone(&route),
    )));
    let presenter: Box<dyn gndrm_daemon::Presenter> =
        Box::new(asc::AscPresenter::new(Arc::clone(&asc_state)));
    let _ = ready.send(Ok(Arc::clone(&asc_state)));

    // 2. Wire contract: first connection = RPC, second = events.
    let rpc = match server::accept(listener) {
        Ok(fd) => fd,
        Err(e) => {
            log_warn!(
                "{}",
                format_args!("accept(rpc): {e} (stopped before client?)")
            );
            return;
        }
    };
    fds.lock().expect(&"fds poisoned").rpc = rpc;
    let event = match server::accept(listener) {
        Ok(fd) => fd,
        Err(e) => {
            log_warn!("{}", format_args!("accept(event): {e}"));
            // SAFETY: rpc is owned by this thread.
            unsafe { libc::close(rpc) };
            return;
        }
    };
    fds.lock().expect(&"fds poisoned").event = event;
    log_info!(
        "{}",
        format_args!("client connected (rpc={rpc} event={event})")
    );

    // 3. Third and later connections: the scan-out allocator channel (see
    // `asc.rs`). The shim asks for a buffer here and gets a dma-buf fd back,
    // because this process is the one that has to publish it and an
    // `AHardwareBuffer` cannot be obtained from a bare fd on API 33. The
    // accept is a loop, not a one-shot: a client that reconnects — after its
    // own restart, or a previous channel dying — is served without anything
    // being relaunched.
    //
    // The loop polls the listener together with a stop eventfd rather than
    // blocking in `accept()`, so teardown can end it without shutting the
    // listener down from under a pending accept.
    // SAFETY: an eventfd with no other users in this process.
    let stop_fd = match unsafe { libc::eventfd(0, libc::EFD_CLOEXEC | libc::EFD_NONBLOCK) } {
        fd if fd >= 0 => Some(fd),
        _ => {
            log_warn!(
                "eventfd for the scan-out acceptor failed; no client allocator"
            );
            None
        }
    };
    // The frame-cap push's own eventfd: `nativeSetFpsLimit` writes it when the
    // target changes, so a `serve_scanout` parked in `poll` wakes and pushes the
    // new value to a subscribed shim, which reads it on its next release. No fd
    // (creation failed) only costs the push: a target change then reaches the
    // shim when it reconnects and subscribes.
    let cap_fd = match unsafe { libc::eventfd(0, libc::EFD_CLOEXEC | libc::EFD_NONBLOCK) } {
        fd if fd >= 0 => {
            CAP_CHANGED_FD.store(fd, Ordering::Relaxed);
            fd
        }
        _ => {
            log_warn!(
                "eventfd for the frame-cap push failed; a target change reaches the shim only when it reconnects"
            );
            -1
        }
    };
    // The allocator's own handle on the pool, cloned once here: the scan-out
    // thread must never take the publish state's lock, which the presenter
    // holds across its blocking SurfaceFlinger round-trip.
    let pool = asc_state
        .lock()
        .expect(&"asc state poisoned")
        .pool();
    // The scan-out thread takes the pool Arc below, so the ADDFB2 geometry
    // sink installed further down needs its own clone.
    let addfb_pool = Arc::clone(&pool);
    // The spare-buffer worker keeps a pre-allocated buffer ready so a scan-out
    // request never has to call AHardwareBuffer_allocate on the reply path (a
    // gralloc allocation has no latency bound). It waits on the doorbell, never
    // on the pool lock.
    let doorbell = Arc::new(asc::WarmDoorbell::new());
    let warm_thread = {
        let pool = Arc::clone(&pool);
        let doorbell = Arc::clone(&doorbell);
        thread::Builder::new()
            .name("gndrm-warm".into())
            .spawn(move || {
                // A panic in the spare-buffer worker must not take the app
                // down: report it and let the worker stop (the pool simply
                // loses its pre-allocated spare).
                if let Err(e) = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    asc::warm_worker(pool, doorbell);
                })) {
                    report_panic("gndrm-warm", e.as_ref());
                }
            })
            .ok()
    };
    let scanout_thread = stop_fd.and_then(|signal| {
        let doorbell = Arc::clone(&doorbell);
        let fds = Arc::clone(&fds);
        // The acceptor serves `PresentRequest` on the same presenter state the
        // commit worker publishes through (both take the one lock), so the
        // direct route's publish and a composited publish cannot interleave.
        let asc_state = Arc::clone(&asc_state);
        thread::Builder::new()
            .name("gndrm-scanout".into())
            .spawn(move || {
                // The acceptor is a subsystem: a panic here stops scan-out
                // allocation and is reported, but the app (and the serve loop
                // on the main gndrm thread) stay alive.
                // Reused across turns: the descriptor rows move, the heap
                // objects do not (this loop runs whenever no client is served).
                let mut pfds: Vec<libc::pollfd> = Vec::with_capacity(6);
                let mut retired: Vec<RawFd> = Vec::with_capacity(4);
                let caught = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    loop {
                        // The note eventfds are watched here too: a subscriber
                        // that lost the allocator role keeps its registration,
                        // and between connections this loop is the only one that
                        // can push to it. `-1` (no eventfd yet) is ignored.
                        // Retired subscribers report while no connection is
                        // being served, so their descriptors are watched here
                        // beside the listener (see `gndrm_daemon::pushes`).
                        gndrm_daemon::pushes::fds_except_into(&mut retired, -1);
                        pfds.clear();
                        for fd in [
                            listener,
                            signal,
                            cap_fd,
                            crate::vsync::changed_fd(),
                        ] {
                            pfds.push(libc::pollfd {
                                fd,
                                events: libc::POLLIN,
                                revents: 0,
                            });
                        }
                        for fd in &retired {
                            pfds.push(libc::pollfd {
                                fd: *fd,
                                events: libc::POLLIN,
                                revents: 0,
                            });
                        }
                        // UNGATED, first only: the acceptor's own thread id, so a
                        // later absence from `/proc/<pid>/task` is a fact about
                        // this thread and not about the name it was given.
                        static UP: std::sync::atomic::AtomicBool =
                            std::sync::atomic::AtomicBool::new(false);
                        if !UP.swap(true, std::sync::atomic::Ordering::Relaxed) {
                            log_always!(
                                "{}",
                                format_args!(
                                    "scan-out acceptor up: tid={}",
                                    unsafe { libc::gettid() }
                                )
                            );
                        }
                        // UNGATED, counter-gated: proof the loop is still turning.
                        // The cap/vsync eventfds wake it constantly, so this is a
                        // liveness signal and not a per-connection one. Silence
                        // here plus requests still arriving is the signature of an
                        // acceptor that died — which is otherwise invisible,
                        // because every exit path in this loop used to be gated.
                        static POLLS: std::sync::atomic::AtomicU64 =
                            std::sync::atomic::AtomicU64::new(0);
                        let polls = POLLS.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
                        if polls.is_multiple_of(20_000) {
                            log_always!("{}", format_args!("scan-out acceptor alive: polls={polls}"));
                        }
                        // Parked waiting for a connection: this row is what proves
                        // the daemon never accepted a request a shim timed out on.
                        diag::diag().set_role(diag::Role::Scanout, diag::State::ScanoutAccepting);
                        // SAFETY: `pfds` holds live descriptors (`len` of them);
                        // a negative one is ignored by `poll`.
                        let count = u32::try_from(pfds.len()).unwrap_or(u32::MAX);
                        let n = unsafe { libc::poll(pfds.as_mut_ptr(), count, -1) };
                        if n < 0 {
                            let e = io::Error::last_os_error();
                            if e.raw_os_error() == Some(libc::EINTR) {
                                continue;
                            }
                            log_always!("{}", format_args!("scan-out acceptor poll: {e}"));
                            return;
                        }
                        if pfds[1].revents != 0 {
                            log_always!("{}", "scan-out acceptor stopping (stop fd)");
                            return;
                        }
                        // A push owes nothing to the allocator: it goes out
                        // whether or not a connection is being served.
                        if pfds[2].revents != 0 {
                            asc::flush_cap(cap_fd);
                        }
                        if pfds[3].revents != 0 {
                            asc::flush_vsync(crate::vsync::changed_fd());
                        }
                        for (i, fd) in retired.iter().enumerate() {
                            if pfds[4 + i].revents == 0 {
                                continue;
                            }
                            if !asc::drain_retired(*fd, &asc_state) {
                                let _ = gndrm_daemon::pushes::forget(*fd);
                                // SAFETY: the peer closed; the registry held the
                                // only claim on the descriptor.
                                unsafe { libc::close(*fd) };
                            }
                        }
                        if pfds[0].revents == 0 {
                            continue;
                        }
                        let fd = match server::accept_newest(listener) {
                            Ok(fd) => fd,
                            Err(e) => {
                                log_always!(
                                                                "{}",
                                                                format_args!("accept(scanout): {e}; acceptor stopping")
                                                            );
                                return;
                            }
                        };
                        fds.lock().expect(&"fds poisoned").scanout = fd;
                        log_always!(
                            "{}",
                            format_args!(
                                "scan-out channel connected (fd={fd}, peer={})",
                                gndrm_daemon::server::peer_pid_of(fd)
                            )
                        );
                        let outcome =
                            asc::serve_scanout(
                                fd,
                                listener,
                                signal,
                                cap_fd,
                                &pool,
                                &doorbell,
                                &asc_state,
                            );
                        // The channel is done with this fd: it is either gone or
                        // superseded by a newer connection. Clear the published fd
                        // BEFORE closing it, and close it exactly once here (this
                        // thread accepted it and is its only owner), so no reader is
                        // left on a closed or replaced descriptor and nothing
                        // double-closes the number.
                        if let Ok(mut guard) = fds.lock() {
                            if guard.scanout == fd {
                                guard.scanout = -1;
                            }
                        }
                        log_always!(
                            "{}",
                            format_args!(
                                "scan-out channel closed (fd={fd}, outcome={})",
                                match outcome {
                                    asc::ScanoutChannel::Closed => "closed",
                                    asc::ScanoutChannel::Superseded => "superseded",
                                    asc::ScanoutChannel::Stop => "stop",
                                }
                            )
                        );
                        // A connection that asked for pushes keeps its
                        // registration when it only lost the allocator role: the
                        // cap, the grid and the frame-generation settings are
                        // still owed to whoever gates on them, and the guest
                        // that lost the slot is usually the one that does. The
                        // registry closes it when a push finds the peer gone
                        // (`gndrm_daemon::pushes`). Everything else — a
                        // connection that never subscribed, and any teardown —
                        // is closed here, as before.
                        asc::sync_vsync_subscription();
                        if matches!(outcome, asc::ScanoutChannel::Superseded)
                            && gndrm_daemon::pushes::holds(fd)
                        {
                            log_always!(
                                "{}",
                                format_args!("scan-out channel {fd} keeps its push subscription")
                            );
                        } else {
                            let _ = gndrm_daemon::pushes::forget(fd);
                            // SAFETY: this thread accepted the fd and is its only owner.
                            unsafe { libc::close(fd) };
                        }
                        if matches!(outcome, asc::ScanoutChannel::Stop) {
                            log_always!("{}", "scan-out acceptor stopping (channel Stop)");
                            return;
                        }
                        // Closed or Superseded: loop and adopt the newest connection
                        // (Superseded left one queued on the listener, so the poll
                        // below returns immediately).
                    }
                }));
                let panicked = caught.is_err();
                if let Err(e) = caught {
                    report_panic("gndrm-scanout", e.as_ref());
                }
                // UNGATED: the loop returning is the event every counter above
                // depends on, and `panicked == false` means it returned rather
                // than unwound — which no panic report would cover.
                log_always!(
                    "{}",
                    format_args!("scan-out acceptor thread exiting (panicked={panicked})")
                );
            })
            .ok()
    });
    // The diagnostic watchdog. While a scan-out request is in flight it samples
    // the shared registry and, once that request has been stuck past the
    // warning threshold, logs exactly one snapshot naming the pool lock's
    // holder and every thread's state — the one device run that has to answer
    // "which thread or lock stopped the display". It only reads atomics, so a
    // tick cannot perturb the timing it is measuring.
    let watch_thread = thread::Builder::new()
        .name("gndrm-diag".into())
        .spawn(|| {
            let d = diag::diag();
            if let Err(e) = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                while !d.watchdog_stopped() {
                    thread::sleep(Duration::from_millis(diag::STALL_TICK_MS));
                    if d.watchdog_stopped() {
                        break;
                    }
                    if let Some(line) = d.maybe_stall_dump(diag::STALL_WARN_MS) {
                        log_warn!("{}", format_args!("asc: {line}"));
                    }
                }
            })) {
                report_panic("gndrm-diag", e.as_ref());
            }
        })
        .ok();

    // 4. Serve until the peer closes or nativeStop shuts the fds down.
    let mut dev = Device::new(panel, presenter);
    // The daemon's diagnostics are gated by `GNDRM_LOG_DAEMON` (its module
    // paths classify to `Gate::Daemon`). Installing the sink only when the gate
    // is on lets `Device::diag` skip building — and skip decoding — a line that
    // would be dropped.
    if crate::log_policy::enabled(crate::log_policy::Gate::Daemon) {
        dev.set_logger(Box::new(crate::log::daemon_info));
    }
    // The commit probe's sink is installed unconditionally: it is the one
    // daemon-side line a device pass can rely on, because no `GNDRM_LOG_*` from
    // the container reaches this process (see `Device::set_always_logger`). The
    // probe applies its own rate limit, so this costs nothing per frame.
    dev.set_always_logger(Box::new(crate::log::daemon_always));
    // The same route instance the presenter infers into: the serve thread reads
    // it to decide whether a commit is a redundant re-commit, and the commit
    // worker reads it to decide whether to publish at all.
    dev.set_route_state(Arc::clone(&route));
    // Teach the pool the geometry of every framebuffer the client registers,
    // so a length-only scan-out request for a window-sized buffer resolves
    // even before that buffer is first published. This takes the pool's own
    // lock, never `AscState`'s: the presenter holds the latter across the
    // blocking SurfaceFlinger apply, while ADDFB2 runs here on the serve
    // thread. The lock is held for one map insert. The registration is logged
    // (a bounded handful per session, one per distinct geometry) so the
    // compressed-class allocation length entering the index is visible.
    let addfb_logged = std::sync::atomic::AtomicU32::new(0);
    dev.set_addfb_geometry(Box::new(move |width, height, alloc_len| {
        if addfb_logged.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < 8 {
            log_info!(
                "{}",
                format_args!("asc: addfb geometry {width}x{height} alloc_len={alloc_len}")
            );
        }
        addfb_pool
            .lock(diag::Role::Commit)
            .note_framebuffer(width, height, alloc_len);
    }));
    let log = |msg: &str| crate::log::daemon_info(&format!("{}", format_args!("server: {msg}")));
    server::serve(&mut dev, rpc, event, &log);

    // 5. Teardown. Wake and join the scan-out acceptor first (it may be parked
    // in poll or in serve_scanout — both are signalled), so the presenter's
    // shared state ends up referenced by `dev` alone, then drop it here — the
    // SurfaceControl layer is therefore released on this thread.
    if let Some(signal) = stop_fd {
        let one: u64 = 1;
        // SAFETY: an 8-byte counter write to the eventfd created above.
        unsafe { libc::write(signal, (&raw const one).cast(), 8) };
    }
    if let Ok(f) = fds.lock() {
        if f.scanout >= 0 {
            // SAFETY: shutdown only unblocks a recvmsg; the acceptor thread
            // remains the owner that closes the descriptor.
            unsafe { libc::shutdown(f.scanout, libc::SHUT_RDWR) };
        }
    }
    if let Some(t) = scanout_thread {
        let _ = t.join();
    }
    // Stop the spare worker: its wait ends, it exits before the pool is
    // released, and any spare it still holds is returned by the presenter's
    // drop below.
    doorbell.stop();
    if let Some(t) = warm_thread {
        let _ = t.join();
    }
    // Stop the diagnostic watchdog. It reads only atomics, so it sees the
    // stopped flag within one tick; joining it before the presenter drops keeps
    // a final snapshot from racing teardown.
    diag::diag().watchdog_stop();
    if let Some(t) = watch_thread {
        let _ = t.join();
    }
    if let Some(signal) = stop_fd {
        // SAFETY: the acceptor is joined; nothing else uses this descriptor.
        unsafe { libc::close(signal) };
    }
    // The acceptor is joined: no subscriber is being served, so every push
    // registration can be closed with the session.
    gndrm_daemon::pushes::close_all();
    asc::sync_vsync_subscription();
    if cap_fd >= 0 {
        // Published before the close, so a late `nativeSetFpsLimit` never writes
        // a descriptor that has been reaped by the kernel.
        CAP_CHANGED_FD.store(-1, Ordering::Relaxed);
        // SAFETY: the acceptor is joined; nothing else uses this descriptor.
        unsafe { libc::close(cap_fd) };
    }
    drop(dev);
    if let Ok(state) = asc_state.lock() {
        log_info!(
            "{}",
            format_args!("asc: {} frames published", state.frames_presented())
        );
    }
    // SAFETY: this thread owns both descriptors; nothing else uses them.
    unsafe {
        libc::close(rpc);
        libc::close(event);
    }
    log_info!("{}", "server thread exit");
}

fn start(
    env: &mut JNIEnv,
    socket_name: &JString,
    surface: &JObject,
    width: jint,
    height: jint,
) -> jint {
    FIRST_FRAME_COMMITTED.store(false, Ordering::Relaxed);
    // Session start: drop the cached `GNDRM_HDR` verdict so this session
    // re-reads the environment. The launcher sets the variable (via
    // `Os.setenv`) after this returns and before the guest forks, so the first
    // plane query — which is what resolves the flag — sees this session's value.
    reset_hdr_output_cache();
    // Same reason: the launcher sets `GNDRM_LOG_DAEMON` per session (or not at
    // all), so the per-frame diagnostics must re-read it rather than carry the
    // previous session's verdict into this one.
    reset_verbose_logging();
    layout::reset();
    reset_scanout_layout();
    reset_scanout_pool_layouts();
    reset_modifier_family();
    select_scanout_layout(layout::session_layout());
    // The plane may name a compressed modifier only where this stack knows the
    // vendor's mode word, which is Qualcomm's UBWC and nothing else. The probe
    // below measures *that* the pool's buffer is compressed; this says *whose*
    // layout it is, and the two answers together decide both what the plane
    // promises and whether the pool is allowed to keep a compressed allocation.
    select_modifier_family(layout::modifier_family());
    // First JNI entry point to run: capture the VM so the scan-out thread can
    // push the booting-splash event when the game's window is reported.
    cache_java_vm(env);
    let name: String = match env.get_string(socket_name) {
        Ok(s) => s.to_string_lossy().into_owned(),
        Err(_) => return E_INVAL,
    };
    if width < 64 || height < 64 {
        log_error!("{}", format_args!("bad geometry {width}x{height}"));
        return E_INVAL;
    }

    let mut slot = RUNTIME.lock().expect(&"runtime poisoned");
    if slot.is_some() {
        log_warn!("{}", "nativeStart while running");
        return E_BUSY;
    }

    // SAFETY: `surface` is a live android.view.Surface jobject; the
    // acquired window is released in nativeStop.
    let raw_window =
        unsafe { ffi::ANativeWindow_fromSurface(env.get_native_interface(), surface.as_raw()) };
    if raw_window.is_null() {
        log_error!(
            "ANativeWindow_fromSurface returned null"
        );
        return E_INVAL;
    }
    let window = WindowPtr(raw_window);

    let listener = match server::listen_seqpacket(&name) {
        Ok(fd) => fd,
        Err(e) => {
            log_error!("{}", format_args!("listen({name}): {e}"));
            // SAFETY: window was acquired above and nothing else holds it.
            unsafe { ffi::ANativeWindow_release(window.0) };
            return E_IO;
        }
    };

    // Dedicated render-node listener for Xwayland's glamor/dri3 open. It must
    // NOT share the card listener: every post-primary connection there is the
    // scan-out allocator channel, so a render-node client on it would be
    // adopted and closed (the on-device EPIPE). Served by the same
    // `server::serve_render_listener` the host harness runs.
    let render_name = server::render_socket_name(&name);
    let render_listener = match server::listen_seqpacket(&render_name) {
        Ok(fd) => fd,
        Err(e) => {
            log_error!("{}", format_args!("listen({render_name}): {e}"));
            // SAFETY: listener/window acquired above; nothing else holds them.
            unsafe {
                libc::close(listener);
                ffi::ANativeWindow_release(window.0);
            }
            return E_IO;
        }
    };
    let render_stop = match server::new_stop_eventfd() {
        Ok(fd) => fd,
        Err(e) => {
            log_error!("{}", format_args!("render stop eventfd: {e}"));
            // SAFETY: listener/render_listener/window acquired above.
            unsafe {
                libc::close(listener);
                libc::close(render_listener);
                ffi::ANativeWindow_release(window.0);
            }
            return E_IO;
        }
    };

    // The window is the authority on the size actually presented into: the
    // caller's width/height can predate layout (a view measured before its
    // insets apply), which would size the emulated mode differently from the
    // surface it draws into and resample every frame.
    let (win_w, win_h) = unsafe {
        (
            ffi::ANativeWindow_getWidth(window.0),
            ffi::ANativeWindow_getHeight(window.0),
        )
    };
    let (win_w, win_h) = if win_w > 0 && win_h > 0 {
        (win_w as u16, win_h as u16)
    } else {
        (width as u16, height as u16)
    };
    // The mode is the scan-out size, which the app may have asked to be below the
    // window's so the display's compositor upscales instead of the session
    // compositing at the panel's pixels (see `SCANOUT_GEOMETRY`).
    let (panel_w, panel_h) = scanout_geometry(win_w, win_h);
    // Measure what gralloc gives the pool for every format this session could
    // allocate, before the plane advertises anything: the advertisement is a
    // promise about the pool's buffers, and on another gralloc the same format
    // may come back compressed where ours is tight, or the reverse. A probe that
    // measures nothing leaves the daemon's compiled-in table in charge.
    select_scanout_pool_layouts(&probe::pool_layouts(
        u32::from(panel_w),
        u32::from(panel_h),
        layout::session_layout(),
    ));
    // The rate is the daemon's own live state, set by `nativeSetPanelRefreshHz`:
    // the mode is built from it on every connector read, so a display change
    // reaches the running session.
    let panel = PanelDesc {
        width: panel_w,
        height: panel_h,
        mm_width: 0,
        mm_height: 0,
    };
    let fds = Arc::new(Mutex::new(AcceptedFds {
        rpc: -1,
        event: -1,
        scanout: -1,
    }));

    // Render-node clients (Xwayland) on their own thread, served by the shared
    // device-side loop. A render node has no scan-out, so a `NullPresenter` is
    // exactly right: the render Device only ever serves GEM/PRIME/syncobj and
    // the DRM_RENDER_ALLOW gate.
    let render_log: server::SharedLog = Arc::new(crate::log::daemon_info);
    let render_handle = thread::Builder::new()
        .name("gndrm-render".into())
        .spawn(move || {
            server::serve_render_listener(
                render_listener,
                render_stop,
                Arc::new(move || Device::new(panel, Box::<NullPresenter>::default())),
                render_log,
            );
        });
    let render_handle = match render_handle {
        Ok(h) => h,
        Err(e) => {
            log_error!("{}", format_args!("render thread spawn: {e}"));
            // SAFETY: nothing else can own these now.
            unsafe {
                libc::close(listener);
                libc::close(render_listener);
                libc::close(render_stop);
                ffi::ANativeWindow_release(window.0);
            }
            return E_IO;
        }
    };
    let (tx, rx) = mpsc::channel::<Result<Arc<Mutex<asc::AscState>>, String>>();
    let thread_fds = Arc::clone(&fds);
    let window_size = (win_w, win_h);
    let handle = thread::Builder::new()
        .name("gndrm".into())
        .spawn(move || server_thread(listener, window, panel, window_size, thread_fds, tx));
    let handle = match handle {
        Ok(h) => h,
        Err(e) => {
            log_error!("{}", format_args!("spawn: {e}"));
            // Stop the render thread already started above, then reclaim.
            server::signal_stop(render_stop);
            // SAFETY: nothing else can own these now.
            unsafe {
                libc::shutdown(render_listener, libc::SHUT_RDWR);
                libc::close(listener);
                libc::close(render_listener);
                libc::close(render_stop);
            }
            let _ = render_handle.join();
            // SAFETY: render thread is joined; the window is ours again.
            unsafe { ffi::ANativeWindow_release(window.0) };
            return E_IO;
        }
    };

    // Wait for the presenter bring-up handshake before reporting success. The
    // server thread hands back its shared presenter state, which is kept so a
    // display power cycle can retarget the publish layer from JNI.
    let asc = match rx.recv() {
        Ok(Ok(asc)) => asc,
        other => {
            if let Ok(Err(e)) = other {
                log_error!("{}", format_args!("server thread init: {e}"));
            }
            // Thread already exited (or is exiting); reclaim everything.
            let _ = handle.join();
            server::signal_stop(render_stop);
            // SAFETY: server thread is gone; listener/window/render still owned.
            unsafe {
                libc::shutdown(render_listener, libc::SHUT_RDWR);
                libc::close(listener);
                libc::close(render_listener);
                libc::close(render_stop);
            }
            let _ = render_handle.join();
            // SAFETY: render thread is joined; the window is ours again.
            unsafe { ffi::ANativeWindow_release(window.0) };
            return E_IO;
        }
    };

    log_info!(
        "{}",
        format_args!("started: socket={name} {panel_w}x{panel_h} into {win_w}x{win_h}")
    );
    log_info!(
        "gndrm build 20260926-1: ADDFB2_MODIFIERS + IN_FORMATS (LINEAR) on both planes"
    );
    let asc = Arc::downgrade(&asc);
    *slot = Some(Runtime {
        name,
        listener,
        render_listener,
        render_stop,
        render_thread: Some(render_handle),
        fds,
        window,
        asc,
        thread: Some(handle),
    });
    // The display's vsync, for the flip events' timestamps (see
    // `choreographer.rs`): followed while a session runs.
    choreographer::start();
    0
}

fn stop() {
    let rt = RUNTIME
        .lock()
        .expect(&"runtime poisoned")
        .take();
    let Some(mut rt) = rt else { return };
    log_info!("{}", format_args!("stopping ({})", rt.name));
    choreographer::stop();
    // Unblock accept()/recvmsg() regardless of which phase the thread is in.
    // SAFETY: fds are valid or -1; shutdown only unblocks, the thread
    // remains the owner that closes them.
    unsafe {
        libc::shutdown(rt.listener, libc::SHUT_RDWR);
        libc::close(rt.listener);
    }
    // Stop the render-node listener too: signal its poll, then shut the
    // listener down (it unblocks accept and, on the way out, shuts down every
    // live render client so its serve loop returns).
    server::signal_stop(rt.render_stop);
    // SAFETY: the render thread owns the accept side but only reads the
    // listener; shutdown unblocks it and the thread closes any accepted fds.
    unsafe {
        libc::shutdown(rt.render_listener, libc::SHUT_RDWR);
    }
    if let Some(t) = rt.render_thread.take() {
        if t.join().is_err() {
            log_error!("{}", "render thread panicked");
        }
    }
    // SAFETY: the render thread is joined; nothing else uses these now.
    unsafe {
        libc::close(rt.render_listener);
        libc::close(rt.render_stop);
    }
    if let Ok(f) = rt.fds.lock() {
        // SAFETY: as above; thread closes after serve() returns.
        unsafe {
            if f.rpc >= 0 {
                libc::shutdown(f.rpc, libc::SHUT_RDWR);
            }
            if f.event >= 0 {
                libc::shutdown(f.event, libc::SHUT_RDWR);
            }
            // Also unblocks a serve_scanout() parked in recvmsg.
            if f.scanout >= 0 {
                libc::shutdown(f.scanout, libc::SHUT_RDWR);
            }
        }
    }
    if let Some(t) = rt.thread.take() {
        if t.join().is_err() {
            log_error!("{}", "server thread panicked");
        }
    }
    // The presenter is down (dropped on the joined thread); the window is ours
    // again.
    // SAFETY: presenter no longer references the window.
    unsafe { ffi::ANativeWindow_release(rt.window.0) };
    FIRST_FRAME_COMMITTED.store(false, Ordering::Relaxed);
    log_info!("{}", "stopped");
}

/// Adopt a new display window for a RUNNING session: rebuild the publish layer
/// from `surface` and re-present the retained last frame. Nothing else is
/// touched — the listen sockets, the object stores and every gamescope
/// connection stay exactly as they are, which is what a display power cycle
/// needs (gamescope connects only once at startup, so a torn-down daemon can
/// never get it back).
///
/// Returns 0, [`E_NOENT`] when no session is running (the caller starts one),
/// or a negative code when the surface is unusable or the layer could not be
/// rebuilt (the current layer is then kept).
fn retarget(env: &mut JNIEnv, surface: &JObject, width: jint, height: jint) -> jint {
    if width < 64 || height < 64 {
        log_error!(
            "{}",
            format_args!("bad retarget geometry {width}x{height}")
        );
        return E_INVAL;
    }
    let mut slot = RUNTIME.lock().expect(&"runtime poisoned");
    let Some(rt) = slot.as_mut() else {
        log_info!("{}", "retarget: no running session");
        return E_NOENT;
    };
    // The presenter owns the session's strong reference to the shared state, so
    // a failed upgrade means the session is already shutting down.
    let Some(state) = rt.asc.upgrade() else {
        log_warn!(
            "retarget: the presenter is shutting down; no layer to rebuild"
        );
        return E_NOENT;
    };
    // SAFETY: `surface` is a live android.view.Surface jobject; the acquired
    // window is either released below or kept as the session's window.
    let raw =
        unsafe { ffi::ANativeWindow_fromSurface(env.get_native_interface(), surface.as_raw()) };
    if raw.is_null() {
        log_error!(
            "retarget: ANativeWindow_fromSurface returned null"
        );
        return E_INVAL;
    }
    let (win_w, win_h) = unsafe {
        (
            ffi::ANativeWindow_getWidth(raw),
            ffi::ANativeWindow_getHeight(raw),
        )
    };
    // The window's size, not the session's mode: retargeting rebuilds the publish
    // layer around a new window and never re-modes what gamescope is compositing at.
    let (win_w, win_h) = if win_w > 0 && win_h > 0 {
        (win_w, win_h)
    } else {
        (width, height)
    };
    // The same window means a redundant or geometry-only callback (a resize, or
    // the `surfaceChanged` that always follows `surfaceCreated`): adopt the
    // size and drop the extra reference. Rebuilding the layer would only churn
    // it — it already holds the retained frame.
    if raw == rt.window.0 {
        state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .set_window(win_w, win_h);
        // SAFETY: `raw` is the extra reference this call acquired.
        unsafe { ffi::ANativeWindow_release(raw) };
        return 0;
    }
    let rebuilt = state
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .retarget(raw, win_w, win_h);
    if !rebuilt {
        log_error!(
            "retarget: the publish layer could not be rebuilt; keeping the current window"
        );
        // SAFETY: `raw` is the extra reference this call acquired.
        unsafe { ffi::ANativeWindow_release(raw) };
        return E_IO;
    }
    let old = rt.window.0;
    rt.window = WindowPtr(raw);
    // SAFETY: the old window was acquired by `nativeStart`; the presenter now
    // builds on `raw` and nothing else references the old one.
    unsafe { ffi::ANativeWindow_release(old) };
    // The layer holds the retained frame again; ask gamescope to repaint so the
    // picture is redrawn now instead of waiting for the next guest frame (which
    // may never come if the guest is still paused).
    let _ = injector::gamescope_command("debug_force_repaint");
    log_info!(
        "{}",
        format_args!("retarget: adopted the new window {win_w}x{win_h}")
    );
    0
}

/// `GameNativeDrm.nativeStart` — see module docs. Returns 0 or a
/// negative errno-style code.
#[no_mangle]
pub extern "system" fn Java_app_gamenative_display_GameNativeDrm_nativeStart(
    mut env: JNIEnv,
    _class: JClass,
    socket_name: JString,
    surface: JObject,
    width: jint,
    height: jint,
) -> jint {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        start(&mut env, &socket_name, &surface, width, height)
    }))
    .unwrap_or(E_FAULT)
}

/// `GameNativeDrm.nativeScanoutLayout()` — the session's scan-out layout as the
/// `GNDRM_SCANOUT_LAYOUT` value (`"bgra"` or `"rgba"`) the guest must be given.
/// Valid before `nativeStart`; the same answer unless the environment changed.
#[no_mangle]
pub extern "system" fn Java_app_gamenative_display_GameNativeDrm_nativeScanoutLayout(
    env: JNIEnv,
    _class: JClass,
) -> jstring {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        match env.new_string(layout::session_layout().as_env_value()) {
            Ok(s) => s.into_raw(),
            Err(_) => std::ptr::null_mut(),
        }
    }))
    .unwrap_or(std::ptr::null_mut())
}

/// `GameNativeDrm.nativeStop`.
#[no_mangle]
pub extern "system" fn Java_app_gamenative_display_GameNativeDrm_nativeStop(
    _env: JNIEnv,
    _class: JClass,
) {
    let _ = std::panic::catch_unwind(stop);
}

/// `GameNativeDrm.nativeRetargetSurface` — adopt a new display window for a
/// running session without ending it (see [`retarget`]). Returns 0, [`E_NOENT`]
/// when no session is running (the caller starts one), or another negative code
/// on failure.
#[no_mangle]
pub extern "system" fn Java_app_gamenative_display_GameNativeDrm_nativeRetargetSurface(
    mut env: JNIEnv,
    _class: JClass,
    surface: JObject,
    width: jint,
    height: jint,
) -> jint {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        retarget(&mut env, &surface, width, height)
    }))
    .unwrap_or(E_FAULT)
}

// ---------------------------------------------------------------------------
// input injector (wayland virtual pointer/keyboard; see injector.rs)
// ---------------------------------------------------------------------------

/// `GameNativeDrm.nativeInjectorStart(xdgRuntimeDir, waylandDisplay)` —
/// starts the injector thread; it connects (with retry) to gamescope's
/// wayland socket at `<xdgRuntimeDir>/<waylandDisplay>`.
#[no_mangle]
pub extern "system" fn Java_app_gamenative_display_GameNativeDrm_nativeInjectorStart(
    mut env: JNIEnv,
    _class: JClass,
    xdg_runtime_dir: JString,
    wayland_display: JString,
) -> jint {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let dir: String = match env.get_string(&xdg_runtime_dir) {
            Ok(s) => s.to_string_lossy().into_owned(),
            Err(_) => return E_INVAL,
        };
        let display: String = match env.get_string(&wayland_display) {
            Ok(s) => s.to_string_lossy().into_owned(),
            Err(_) => return E_INVAL,
        };
        injector::start(dir, display)
    }))
    .unwrap_or(E_FAULT)
}

/// `GameNativeDrm.nativeSetPanelRefreshHz(refreshHz)` — tell the daemon the
/// panel's real refresh rate in whole hertz, before `nativeStart`. It becomes
/// the emulated mode's `clock`/`vrefresh`, i.e. the rate gamescope recomputes
/// into `g_nOutputRefresh` and advertises to clients; the session's vblank grid
/// stays the daemon's own constant. A value outside `1..=1000` Hz is rejected
/// with a log and leaves the previous setting in place. Safe to call with no
/// session running; a value set after `nativeStart` does not reach that session.
#[no_mangle]
pub extern "system" fn Java_app_gamenative_display_GameNativeDrm_nativeSetPanelRefreshHz(
    _env: JNIEnv,
    _class: JClass,
    refresh_hz: jint,
) {
    if let Err(e) = std::panic::catch_unwind(|| set_panel_refresh_hz(refresh_hz)) {
        report_panic("gndrm-refresh", e.as_ref());
    }
}

/// `GameNativeDrm.nativeSetScanoutGeometry(width, height)` — tell the daemon the
/// scan-out size the session's mode is emulated at, before `nativeStart`.
///
/// It is the size gamescope composites at and the connector advertises, so it is
/// also the size the scan-out pool allocates and the size the guest's X screen
/// and windows see. Given a size below the window's, the session stays off the
/// panel's pixel count and the presenter scales the layer up into the window.
/// A size that does not fit the window, or one below `64x64`, is refused at
/// `nativeStart` (the window's size is then the mode) — see [`scanout_geometry`].
/// Safe to call with no session running; a value set after `nativeStart` does not
/// reach that session.
#[no_mangle]
pub extern "system" fn Java_app_gamenative_display_GameNativeDrm_nativeSetScanoutGeometry(
    _env: JNIEnv,
    _class: JClass,
    width: jint,
    height: jint,
) {
    if let Err(e) = std::panic::catch_unwind(|| set_scanout_geometry(width, height)) {
        report_panic("gndrm-mode", e.as_ref());
    }
}

/// Store the scan-out geometry from
/// [`Java_app_gamenative_display_GameNativeDrm_nativeSetScanoutGeometry`], or
/// clear it for a zero axis.
///
/// Only the obviously-unusable is dropped here — a negative or sub-`64` axis on
/// its own, which would make the mode's timings nonsense. Whether the size fits
/// the window is [`scanout_geometry`]'s question, because only `nativeStart`
/// knows the window. Clearing matters because the value is process-lifetime: a
/// session whose resolution cannot be read must not inherit the previous
/// session's size.
fn set_scanout_geometry(width: jint, height: jint) {
    if width == 0 || height == 0 {
        eprintln!("gndrm-daemon: scan-out geometry cleared");
        *SCANOUT_GEOMETRY.lock().unwrap_or_else(|e| e.into_inner()) = None;
        return;
    }
    if width < 64 || height < 64 {
        log_warn!(
            "{}",
            format_args!("scan-out geometry {width}x{height} below 64x64; ignored")
        );
        return;
    }
    eprintln!("gndrm-daemon: scan-out geometry {}x{}", width, height);
    *SCANOUT_GEOMETRY.lock().unwrap_or_else(|e| e.into_inner()) =
        Some((width as u32, height as u32));
}

/// Validate and store the panel refresh rate from
/// [`Java_app_gamenative_display_GameNativeDrm_nativeSetPanelRefreshHz`].
///
/// The bounds are a plausible panel rate: anything outside `1..=1000` Hz is
/// nonsense, and a zero or negative value would leave the mode's clock at 0,
/// which gamescope reads as no mode at all — so it is dropped, not propagated.
fn set_panel_refresh_hz(refresh_hz: jint) {
    if !(1..=1000).contains(&refresh_hz) {
        log_warn!(
            "{}",
            format_args!("panel refresh {refresh_hz} Hz out of range 1..=1000; ignored")
        );
        return;
    }
    eprintln!("gndrm-daemon: panel refresh {} Hz", refresh_hz);
    // The connector's mode: gamescope re-reads it when its backend is dirtied, so
    // this is what makes a display change the mode rather than a number.
    gndrm_daemon::set_advertised_refresh_mhz(refresh_hz as u32 * 1000);
    // The presenter paces against this: a session that started before the mode was
    // known would otherwise keep an unclamped plan until the user changes a setting.
    LSFG_SETTINGS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .refresh_mhz = refresh_hz as u32 * 1000;
}

/// `GameNativeDrm.nativeReshadeSetEffect(name)` — load and enable a ReShade
/// effect from the bundled shader set. Never blocks; the injector applies it.
#[no_mangle]
pub extern "system" fn Java_app_gamenative_display_GameNativeDrm_nativeReshadeSetEffect(
    mut env: JNIEnv,
    _class: JClass,
    name: JString,
) {
    if let Err(e) = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        if let Ok(s) = env.get_string(&name) {
            injector::reshade_set_effect(&s.to_string_lossy());
        }
    })) {
        report_panic("gndrm-reshade", e.as_ref());
    }
}

/// `GameNativeDrm.nativeReshadeDisable()` — turn the loaded effect off.
#[no_mangle]
pub extern "system" fn Java_app_gamenative_display_GameNativeDrm_nativeReshadeDisable(
    _env: JNIEnv,
    _class: JClass,
) {
    if let Err(e) = std::panic::catch_unwind(injector::reshade_disable) {
        report_panic("gndrm-reshade", e.as_ref());
    }
}

/// `GameNativeDrm.nativeSetFpsLimit(fps)` — cap gamescope's frame rate for this
/// app (0 = uncapped). Never blocks.
#[no_mangle]
pub extern "system" fn Java_app_gamenative_display_GameNativeDrm_nativeSetFpsLimit(
    _env: JNIEnv,
    _class: JClass,
    fps: jint,
) {
    if let Err(e) = std::panic::catch_unwind(|| {
        let fps = fps.max(0) as u32;
        // gamescope's own limiter, for the paths that still honour it.
        injector::set_fps_limit(fps);
        // The daemon's own cap, which the ICD shim enforces through its slot
        // gate: the target is stored here too, and the scan-out channel is
        // woken so it pushes a change to a subscribed shim.
        set_frame_cap_target(fps);
    }) {
        report_panic("gndrm-fpslimit", e.as_ref());
    }
}

/// `GameNativeDrm.nativeInjectorStop()`.
#[no_mangle]
pub extern "system" fn Java_app_gamenative_display_GameNativeDrm_nativeInjectorStop(
    _env: JNIEnv,
    _class: JClass,
) {
    let _ = std::panic::catch_unwind(injector::stop);
}

/// `GameNativeDrm.nativeInjectorSetSuspended(suspended)` — mark the session
/// suspended (`true`) or resumed (`false`). A suspend freezes gamescope, so
/// while suspended the injector holds concommands and replays them on resume
/// (see `injector::set_suspended`).
#[no_mangle]
pub extern "system" fn Java_app_gamenative_display_GameNativeDrm_nativeInjectorSetSuspended(
    _env: JNIEnv,
    _class: JClass,
    suspended: jboolean,
) {
    let _ = std::panic::catch_unwind(|| {
        let suspended = suspended != 0;
        injector::set_suspended(suspended);
        // A suspended session draws nothing: no vsync callbacks for it. Resumed,
        // they come back for a session that is still running.
        if suspended {
            choreographer::stop();
        } else if RUNTIME.lock().is_ok_and(|rt| rt.is_some()) {
            choreographer::start();
        }
    });
}

/// `GameNativeDrm.nativeGamescopeCommand(command)` — run one allowlisted
/// gamescope concommand, e.g. `"scaling_filter fsr"` or `"scaling_sharpness 5"`
/// (see `injector::ALLOWED_COMMANDS`). Returns 0 when queued, [`E_INVAL`] when
/// the command name is empty or not allowlisted. Fire-and-forget: never blocks;
/// a command queued while gamescope is absent is logged and dropped.
#[no_mangle]
pub extern "system" fn Java_app_gamenative_display_GameNativeDrm_nativeGamescopeCommand(
    mut env: JNIEnv,
    _class: JClass,
    command: JString,
) -> jint {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let cmd: String = match env.get_string(&command) {
            Ok(s) => s.to_string_lossy().into_owned(),
            Err(_) => return E_INVAL,
        };
        if injector::gamescope_command(&cmd) {
            0
        } else {
            E_INVAL
        }
    }))
    .unwrap_or(E_FAULT)
}

/// `GameNativeDrm.nativeDisplayInfo()` — `feature_support` + `active_display_info`
/// as the compact string
/// `features=0x<hex>;connector=<name>;display_flags=0x<hex>;rates=<r>,<r>,...`
/// (features bit N = feature id N; rates empty when the display is fixed).
/// Reads cached values, so it never blocks and returns empty fields / 0 before
/// gamescope has answered, or while it is absent.
#[no_mangle]
pub extern "system" fn Java_app_gamenative_display_GameNativeDrm_nativeDisplayInfo(
    env: JNIEnv,
    _class: JClass,
) -> jstring {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        match env.new_string(injector::display_and_features()) {
            Ok(s) => s.into_raw(),
            Err(_) => std::ptr::null_mut(),
        }
    }))
    .unwrap_or(std::ptr::null_mut())
}

/// `GameNativeDrm.nativePointerAbsolute(x, y, width, height)`.
#[no_mangle]
pub extern "system" fn Java_app_gamenative_display_GameNativeDrm_nativePointerAbsolute(
    _env: JNIEnv,
    _class: JClass,
    x: jint,
    y: jint,
    width: jint,
    height: jint,
) {
    // Input handlers are a subsystem too: a poisoned injector lock must not
    // abort the app (see injector.rs), and anything else is contained here.
    if let Err(e) = std::panic::catch_unwind(|| injector::pointer_absolute(x, y, width, height)) {
        report_panic("gndrm-input", e.as_ref());
    }
}

/// `GameNativeDrm.nativePointerMotion(dx, dy)`.
#[no_mangle]
pub extern "system" fn Java_app_gamenative_display_GameNativeDrm_nativePointerMotion(
    _env: JNIEnv,
    _class: JClass,
    dx: jint,
    dy: jint,
) {
    if let Err(e) = std::panic::catch_unwind(|| injector::pointer_motion(dx, dy)) {
        report_panic("gndrm-input", e.as_ref());
    }
}

/// `GameNativeDrm.nativePointerButton(button, pressed)` — evdev BTN_* code.
#[no_mangle]
pub extern "system" fn Java_app_gamenative_display_GameNativeDrm_nativePointerButton(
    _env: JNIEnv,
    _class: JClass,
    button: jint,
    pressed: jboolean,
) {
    if let Err(e) = std::panic::catch_unwind(|| injector::pointer_button(button, pressed != 0)) {
        report_panic("gndrm-input", e.as_ref());
    }
}

/// `GameNativeDrm.nativePointerAxis(axis, value)` — 0 = vertical, 1 = horizontal.
#[no_mangle]
pub extern "system" fn Java_app_gamenative_display_GameNativeDrm_nativePointerAxis(
    _env: JNIEnv,
    _class: JClass,
    axis: jint,
    value: jfloat,
) {
    if let Err(e) = std::panic::catch_unwind(|| injector::pointer_axis(axis, value)) {
        report_panic("gndrm-input", e.as_ref());
    }
}

/// `GameNativeDrm.nativeText(text)` — committed text (UTF-8) typed through
/// gamescope's input method, for characters no keycode can carry.
#[no_mangle]
pub extern "system" fn Java_app_gamenative_display_GameNativeDrm_nativeText(
    mut env: JNIEnv,
    _class: JClass,
    text: JString,
) {
    let text: String = match env.get_string(&text) {
        Ok(s) => s.to_string_lossy().into_owned(),
        Err(_) => return,
    };
    if let Err(e) = std::panic::catch_unwind(|| injector::text(text)) {
        report_panic("gndrm-input", e.as_ref());
    }
}

/// `GameNativeDrm.nativeKey(keyCode, pressed)` — evdev key code.
#[no_mangle]
pub extern "system" fn Java_app_gamenative_display_GameNativeDrm_nativeKey(
    _env: JNIEnv,
    _class: JClass,
    key_code: jint,
    pressed: jboolean,
) {
    if let Err(e) = std::panic::catch_unwind(|| injector::key(key_code, pressed != 0)) {
        report_panic("gndrm-input", e.as_ref());
    }
}
