//! Passthrough Vulkan ICD for GameNative's GameScope mode.
//!
//! The Khronos loader in the imagefs loads exactly one ICD for the whole
//! session (VK_ICD_FILENAMES points at this library). Neither on-device guest
//! driver can be listed there directly: adrenotools driver packages only work
//! after libadrenotools' hook patching (raw load fails instance creation), and
//! the payload's termux freedreno build — while direct-loadable with the
//! wayland platform compiled in — is a fixed build the user cannot pick per
//! game. This shim sits between the loader and the real driver:
//!
//!   - every process (gamescope, Xwayland and wine/DXVK alike, whether it
//!     runs as itself or through linker64) gets the user-selected adrenotools
//!     driver, opened through libadrenotools with the same call flow
//!     libvulkan_wrapper.so uses (env-driven driver/hooks paths, temp/ dir for
//!     the patched copies). A driver advertising VK_KHR_wayland_surface is
//!     passed through directly — winewayland maps that host extension to the
//!     client VK_KHR_win32_surface DXVK requires. One without it (the whole
//!     adrenotools turnip family: no wayland platform compiled in) is driven
//!     through the WSI proxy (proxy.rs), which implements wayland
//!     presentation on top of the driver's VK_EXT_headless_surface plus a
//!     shim-owned dma-buf swapchain. If both the open and the proxy's
//!     prerequisites fail, the shim falls back to the payload freedreno
//!     build so the guest never ends up driverless.
//!   - with no /dev/kgsl-3d0 (a non-Adreno GPU) or GN_VKSHIM_SYSTEM_DRIVER=1,
//!     every process (gamescope included) gets the Android system loader
//!     (/system/lib64/libvulkan.so) driven through the WSI proxy. The proxy is
//!     required there even without a surface: the outer loader stamps the
//!     first word of every dispatchable handle, and the system loader keeps
//!     its own per-handle data in that same word.
//!
//! GN_VKSHIM_NO_ADRENOTOOLS=1 skips the adrenotools path entirely;
//! GN_VKSHIM_NO_PROXY=1 keeps the passthrough-or-fallback behavior without
//! engaging the proxy (debug escape hatches). Decisions are logged to
//! stderr, which surfaces as System.out in logcat.
//!
//! The loader-ICD interface surface is the minimal negotiated-v5 set:
//! vk_icdNegotiateLoaderICDInterfaceVersion, vk_icdGetInstanceProcAddr,
//! vk_icdGetPhysicalDeviceProcAddr. Everything else resolves through GIPA.

#![allow(clippy::missing_safety_doc)]
// A Vulkan ICD's whole job is punning resolved symbols into typed proc
// pointers (and back for dispatch); per-site transmute annotations would be
// pure noise. Sizes are always fn-pointer-sized.
#![allow(clippy::missing_transmute_annotations)]

/// Emit a `gn-vkshim:` line to stderr, unless `GNDRM_LOG_VKSHIM` is off
/// (unset, `""` or `"0"` — the default). `$e` is a ready-to-format value: a
/// call site passes `...` so the message text is decoded at
/// runtime and never lands in `.rodata`. The prefix is decoded likewise.
#[macro_export]
macro_rules! logf {
    ($($arg:tt)*) => {
        if $crate::vkshim_enabled() {
            eprintln!("{} {}", "gn-vkshim:", format_args!($($arg)*));
        }
    };
}

/// Emit a `gn-vkshim:` line to stderr whatever `GNDRM_LOG_VKSHIM` says. Kept
/// for the few one-time lines that say which driver a process got, or why it
/// got none: the launcher does not pass a container's environment to
/// gamescope, so a gated line can never be turned on there.
#[macro_export]
macro_rules! logi {
    ($($arg:tt)*) => {
        eprintln!("{} {}", "gn-vkshim:", format_args!($($arg)*))
    };
}

/// [`logi!`], and the line becomes the reason reported if the shim ends up
/// with no driver.
#[macro_export]
macro_rules! log_reason {
    ($($arg:tt)*) => {{
        let line = format!($($arg)*);
        $crate::note_reason(&line);
        eprintln!("{} {}", "gn-vkshim:", line);
    }};
}

static REASON: std::sync::Mutex<String> = std::sync::Mutex::new(String::new());

pub fn note_reason(line: &str) {
    if let Ok(mut r) = REASON.lock() {
        line.clone_into(&mut r);
    }
}

pub(crate) fn reason() -> String {
    REASON
        .lock()
        .map(|r| r.clone())
        .unwrap_or_default()
}

/// `GNDRM_LOG_VKSHIM` gate, resolved once and cached.
pub fn vkshim_enabled() -> bool {
    // 0 = unresolved, 1 = off, 2 = on.
    static GATE: AtomicU8 = AtomicU8::new(0);
    match GATE.load(Ordering::Relaxed) {
        2 => true,
        1 => false,
        _ => {
            let on = std::env::var_os("GNDRM_LOG_VKSHIM")
                .is_some_and(|v| !v.is_empty() && v != OsStr::new("0"));
            GATE.store(if on { 2 } else { 1 }, Ordering::Relaxed);
            on
        }
    }
}

pub mod advertise;
pub mod divisor;
pub mod export;
pub mod image_count;
pub(crate) mod limits;
pub mod placed;
pub mod present;
pub mod lsfg;
pub mod maint1;
pub mod proxy;
pub mod resolve_probe;
pub mod scanout;
pub mod segv;
pub mod thunk;
pub mod vk;
pub mod vk_dispatch_gen;
pub mod vsync_gate;
pub mod wsi_policy;
pub mod wlproto;
pub mod x11;

use std::ffi::{c_char, c_void, CStr, CString, OsStr};
use std::ptr;
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::Once;
use vk::{GipaFn, PFN_vkVoidFunction, VkExtensionProperties, VkInstance, VkResult, VK_SUCCESS};

type IcdGipaFn = Option<unsafe extern "C" fn(VkInstance, *const c_char) -> PFN_vkVoidFunction>;

/// Stamped into the startup line so a stale payload is never mistaken for the
/// current build (that cost a whole debugging pass). The value is emitted by
/// `build.rs` at compile time (`GN_SHIM_BUILD`); it used to be a hardcoded
/// constant that never advanced, so every rebuild reported the same date.
pub const SHIM_BUILD: &str = env!("GN_SHIM_BUILD");

/// The modifier extension the shim serves itself when a driver has none.
const MODIFIER_EXT_NAME: &str = "VK_EXT_image_drm_format_modifier";

/// The commit the shim was built from (`-dirty` with uncommitted changes).
pub const SHIM_GIT: &str = env!("GN_SHIM_GIT");

fn announce(entry: &str) {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        let comm = std::fs::read_to_string("/proc/self/comm").unwrap_or_default();
        logi!("ICD loaded [shim {} {}] pid={} comm={} first entry {}",
            SHIM_BUILD,
            SHIM_GIT,
            std::process::id(),
            comm.trim_end(),
            entry);
    });
}

/// Signature recovered from libvulkan_wrapper.so's call site: dlopen flags,
/// feature bitmask (bit0 always set, bit1 = file redirect dir present), temp
/// dir for patched copies, hooks dir, driver path, driver name, redirect dir,
/// reserved NULL. Returns a dlopen-compatible handle to the patched driver.
type AdrenotoolsOpenLibvulkanFn = unsafe extern "C" fn(
    dlopen_flags: i32,
    feature_flags: i32,
    tmp_lib_dir: *const c_char,
    hooks_dir: *const c_char,
    driver_path: *const c_char,
    driver_name: *const c_char,
    file_redirect_dir: *const c_char,
    reserved: *mut c_void,
) -> *mut c_void;

struct DriverState {
    handle: *mut c_void,
    gipa: IcdGipaFn,
    gpdpa: IcdGipaFn,
    proxy_active: bool,
}

unsafe impl Send for DriverState {}

static mut DRIVER: DriverState = DriverState {
    handle: ptr::null_mut(),
    gipa: None,
    gpdpa: None,
    proxy_active: false,
};
static INIT: Once = Once::new();

pub(crate) fn is_gamescope_process() -> bool {
    let comm = std::fs::read_to_string("/proc/self/comm").unwrap_or_default();
    comm.contains("gamescope")
}

unsafe fn resolve_gipa(handle: *mut c_void) -> IcdGipaFn {
    let mut gipa = unsafe { libc::dlsym(handle, c"vk_icdGetInstanceProcAddr".as_ptr()) };
    if gipa.is_null() {
        gipa = unsafe { libc::dlsym(handle, c"vkGetInstanceProcAddr".as_ptr()) };
    }
    if gipa.is_null() {
        return None;
    }
    Some(unsafe { std::mem::transmute(gipa) })
}

/// Fetches the driver's instance extension list.
fn driver_instance_exts(handle: *mut c_void) -> Vec<VkExtensionProperties> {
    let gipa = unsafe { resolve_gipa(handle) };
    let mut enum_ext: Option<vk::PFN_vkEnumerateInstanceExtensionProperties> =
        gipa.and_then(|g| unsafe {
            std::mem::transmute(g(
                ptr::null_mut(),
                c"vkEnumerateInstanceExtensionProperties".as_ptr(),
            ))
        });
    if enum_ext.is_none() {
        enum_ext = unsafe {
            let sym = libc::dlsym(handle, c"vkEnumerateInstanceExtensionProperties".as_ptr());
            if sym.is_null() {
                None
            } else {
                Some(std::mem::transmute(sym))
            }
        };
    }
    let Some(enum_ext) = enum_ext else {
        return Vec::new();
    };
    let mut count: u32 = 0;
    if unsafe { enum_ext(ptr::null(), &mut count, ptr::null_mut()) } != VK_SUCCESS || count == 0 {
        return Vec::new();
    }
    let mut props = vec![
        VkExtensionProperties {
            extensionName: [0; vk::VK_MAX_EXTENSION_NAME_SIZE],
            specVersion: 0,
        };
        count as usize
    ];
    if unsafe { enum_ext(ptr::null(), &mut count, props.as_mut_ptr()) } != VK_SUCCESS {
        return Vec::new();
    }
    props.truncate(count as usize);
    props
}

fn ext_list_has(props: &[VkExtensionProperties], name: &CStr) -> bool {
    props.iter().any(|p| {
        let n = unsafe { CStr::from_ptr(p.extensionName.as_ptr()) };
        n == name
    })
}

const SYSTEM_LOADER: &CStr = c"/system/lib64/libvulkan.so";

fn kgsl_present() -> bool {
    // `GN_VKSHIM_ADRENO=1` pins the Adreno path where the device node cannot be
    // the answer — a host build running the probe tests, or a system driver that
    // must still be exercised behind the payload driver. Without it the node is
    // the only evidence.
    if std::env::var_os("GN_VKSHIM_ADRENO").is_some_and(|v| v == OsStr::new("1")) {
        return true;
    }
    match std::fs::metadata("/dev/kgsl-3d0") {
        Ok(_) => true,
        Err(e) => e.kind() != std::io::ErrorKind::NotFound,
    }
}

fn system_driver_forced() -> bool {
    std::env::var_os("GN_VKSHIM_SYSTEM_DRIVER").is_some_and(|v| v == OsStr::new("1"))
}

/// gamescope runs as `linker64 .../bin/gamescope`, so comm alone can miss it.
fn is_gamescope_binary() -> bool {
    if is_gamescope_process() {
        return true;
    }
    let cmdline = std::fs::read("/proc/self/cmdline").unwrap_or_default();
    cmdline
        .split(|&b| b == 0)
        .take(2)
        .any(|a| a.rsplit(|&b| b == b'/').next() == Some(b"gamescope".as_slice()))
}

/// The guest's processes, as opposed to gamescope and its Xwayland.
pub(crate) fn is_guest_process() -> bool {
    static GUEST: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *GUEST.get_or_init(|| !is_gamescope_binary() && !is_xwayland_binary())
}

/// gamescope's Xwayland, also run through the linker. It keeps the payload
/// driver: it is not the guest and must not take the guest's driver route.
fn is_xwayland_binary() -> bool {
    let comm = std::fs::read_to_string("/proc/self/comm").unwrap_or_default();
    if comm.trim_end() == "Xwayland" {
        return true;
    }
    let cmdline = std::fs::read("/proc/self/cmdline").unwrap_or_default();
    cmdline
        .split(|&b| b == 0)
        .take(2)
        .any(|a| a.rsplit(|&b| b == b'/').next() == Some(b"Xwayland".as_slice()))
}

/// Guest-only: an ICD (the container's wrapper) to drive instead of the system loader.
fn wrapper_icd() -> Option<std::ffi::CString> {
    if is_gamescope_binary() {
        return None;
    }
    // The launcher names the driver it installed: only a wrapper has an ICD of its
    // own under `<imagefs>/usr`, which is where PREFIX points. The native drivers
    // are the system loader's business.
    if !is_wrapper_driver(&std::env::var_os("GNDRM_DRIVER_TYPE")?)? {
        return None;
    }
    let prefix = std::env::var_os("PREFIX").filter(|p| !p.is_empty())?;
    let path = wrapper_icd_in(std::path::Path::new(&prefix))?;
    std::ffi::CString::new(path.as_os_str().as_encoded_bytes()).ok()
}

/// `GNDRM_DRIVER_TYPE` is the container's `graphicsDriver` (`wrapper-gamenative`,
/// `turnip`, ...); the wrapper ids are the ones spelled `wrapper…`.
fn is_wrapper_driver(name: &std::ffi::OsStr) -> Option<bool> {
    let name = name.to_str()?.to_ascii_lowercase();
    Some(name.starts_with("wrapper"))
}

/// The ICD a wrapper driver installs under `<prefix>`, if it is there.
fn wrapper_icd_in(prefix: &std::path::Path) -> Option<std::path::PathBuf> {
    let icd = prefix.join("lib/libvulkan_wrapper.so");
    icd.is_file().then_some(icd)
}

fn negotiate_icd(h: *mut c_void) {
    let sym = unsafe { libc::dlsym(h, c"vk_icdNegotiateLoaderICDInterfaceVersion".as_ptr()) };
    if sym.is_null() {
        return;
    }
    let f: unsafe extern "C" fn(*mut u32) -> VkResult = unsafe { std::mem::transmute(sym) };
    let mut v: u32 = 5;
    let r = unsafe { f(&mut v) };
    logf!("wrapper icd: negotiated interface {v} ({r})");
}

fn try_system_driver() {
    let wrapper = wrapper_icd();
    // The design's transport is an `AHardwareBuffer`: the daemon hands the shim the handle
    // with every pool buffer and `export.rs` imports it (`STYPE_IMPORT_AHB`), falling back to
    // that path whenever a dma-buf create is refused. dma-buf import is therefore an
    // optimisation, not a prerequisite — and an Android vendor blob is entitled to skip it
    // (Qualcomm ships `VK_ANDROID_external_memory_android_hardware_buffer` and no
    // `VK_EXT_external_memory_dma_buf`).
    //
    // Gamescope was excluded here on the assumption that a process which only imports its
    // clients' buffers cannot take an AHB. Measured false: on a Mali-G720 under Android 17
    // its export emulation logged `dma-buf import failed (-1000158000), importing pool buffer
    // as AHardwareBuffer` and the route then carried 4540 of 4545 frames. Xwayland stays out
    // because it never imports a pool buffer at all.
    let allow_ahb = !is_xwayland_binary();
    let mut opened: Option<(*mut c_void, GipaFn, bool)> = None;
    if let Some(w) = wrapper.as_deref() {
        let h = unsafe { libc::dlopen(w.as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL) };
        if h.is_null() {
            logf!("wrapper icd: dlopen failed: {}",
                dlerror_str());
        } else {
            logf!("wrapper icd: driving {}",
                w.to_string_lossy());
            negotiate_icd(h);
            match unsafe { resolve_gipa(h) } {
                Some(gipa) if proxy::device_prereqs(gipa, allow_ahb) => {
                    opened = Some((h, gipa, true));
                }
                Some(_) => logf!("wrapper icd fails the proxy's prerequisite probe (see 'proxy prereq' above) — opening the system vulkan loader directly"),
                None => logf!("wrapper icd exports no vkGetInstanceProcAddr — opening the system vulkan loader directly"),
            }
        }
    }
    if opened.is_none() {
        let h = unsafe { libc::dlopen(SYSTEM_LOADER.as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL) };
        if h.is_null() {
            log_reason!("dlopen system vulkan loader failed: {}",
                dlerror_str());
            return;
        }
        let Some(gipa) = (unsafe { resolve_gipa(h) }) else {
            log_reason!("system vulkan loader exports no vkGetInstanceProcAddr");
            return;
        };
        if !proxy::device_prereqs(gipa, allow_ahb) {
            logi!("system vulkan driver fails the proxy's prerequisite probe (see 'proxy prereq' above) — not usable in GameScope mode");
            return;
        }
        opened = Some((h, gipa, false));
    }
    let Some((h, gipa, via_wrapper)) = opened else {
        return;
    };
    let gamescope = is_gamescope_binary();
    if gamescope {
        proxy::set_fake_robustness2(true);
        proxy::set_hide_device_drm(true);
        export::set_enabled(true);
    }
    // The wrapper ICD emulates VK_EXT_map_memory_placed itself.
    if !via_wrapper {
        placed::set_enabled(true);
    }
    proxy::set_real_gipa(gipa);
    proxy::set_real_handle(h);
    unsafe {
        DRIVER.proxy_active = true;
        DRIVER.handle = h;
    }
    if gamescope {
        logi!("gamescope process: using system vulkan driver via WSI proxy [shim {}]",
            SHIM_BUILD);
    } else {
        logi!("guest process: using system vulkan driver via WSI proxy [shim {}]",
            SHIM_BUILD);
    }
}

fn try_adrenotools() {
    let path = std::env::var("ADRENOTOOLS_DRIVER_PATH").ok();
    let redirect = std::env::var("ADRENOTOOLS_REDIRECT_DIR").ok();
    let name = std::env::var("ADRENOTOOLS_DRIVER_NAME").ok();
    let hooks = std::env::var("ADRENOTOOLS_HOOKS_PATH").ok().or_else(|| {
        std::env::var("PREFIX")
            .ok()
            .map(|p| format!("{}", format_args!("{p}/lib")))
    });
    let Some(hooks) = hooks else {
        logf!("ADRENOTOOLS_HOOKS_PATH unset and no PREFIX — skipping adrenotools");
        return;
    };
    let Some(path) = path else {
        logf!("ADRENOTOOLS_DRIVER_PATH unset — skipping adrenotools");
        return;
    };
    if !std::path::Path::new(&path).exists() {
        logf!("ADRENOTOOLS_DRIVER_PATH {path} not accessible — skipping adrenotools");
        return;
    }
    let at = unsafe {
        libc::dlopen(
            c"libadrenotools.so".as_ptr(),
            libc::RTLD_NOW | libc::RTLD_LOCAL,
        )
    };
    if at.is_null() {
        logf!("dlopen libadrenotools.so failed: {}",
            dlerror_str());
        return;
    }
    let open_vk: Option<AdrenotoolsOpenLibvulkanFn> = unsafe {
        let sym = libc::dlsym(at, c"adrenotools_open_libvulkan".as_ptr());
        if sym.is_null() {
            None
        } else {
            Some(std::mem::transmute(sym))
        }
    };
    let Some(open_vk) = open_vk else {
        logf!("adrenotools_open_libvulkan not exported by libadrenotools.so");
        return;
    };
    // Patched copies live in a temp/ dir beside the driver (same layout the
    // wrapper creates); libadrenotools (re)generates them as needed.
    let tmp = format!(
        "{}",
        format_args!("{path}{}temp", if path.ends_with('/') { "" } else { "/" })
    );
    let _ = std::fs::create_dir_all(&tmp);
    let c_tmp = CString::new(tmp).unwrap();
    let c_hooks = CString::new(hooks).unwrap();
    let c_path = CString::new(path.as_str()).unwrap();
    let c_name = name.as_ref().map(|n| CString::new(n.as_str()).unwrap());
    let c_redirect = redirect.as_ref().map(|r| CString::new(r.as_str()).unwrap());
    let h = unsafe {
        open_vk(
            libc::RTLD_NOW,
            if redirect.is_some() { 3 } else { 1 },
            c_tmp.as_ptr(),
            c_hooks.as_ptr(),
            c_path.as_ptr(),
            c_name.as_ref().map_or(ptr::null(), |n| n.as_ptr()),
            c_redirect.as_ref().map_or(ptr::null(), |r| r.as_ptr()),
            ptr::null_mut(),
        )
    };
    if h.is_null() {
        logf!("adrenotools_open_libvulkan failed for {}{}",
            path,
            name.as_deref().unwrap_or(""));
        return;
    }
    let exts = driver_instance_exts(h);
    let has_wayland = ext_list_has(&exts, c"VK_KHR_wayland_surface");
    let has_headless = ext_list_has(&exts, c"VK_EXT_headless_surface");
    let mut label = name.as_deref().unwrap_or(path.as_str()).to_string();
    // libadrenotools answers with the system driver when the package's library
    // fails to load (a missing symbol on this Android release, say) and still
    // returns a handle. The system driver stays as the working fallback; this
    // only says so, once and whatever the log setting.
    if let Some(n) = name.as_deref() {
        let lib = format!("{}", format_args!("{}/{n}", path.trim_end_matches('/')));
        if let Some(maps) = package_driver_check(&lib) {
            // Only on positive evidence: the package's library is absent and
            // another Vulkan driver is mapped in its place.
            if let (false, Some(system)) = (maps.loaded, maps.system.as_deref()) {
                logi!("driver package {lib} did not load on this device; {system} is running instead");
                label = format!("{}", format_args!("{system} (fallback: package {n} did not load)"));
            }
        }
    }
    if has_wayland {
        logf!("using adrenotools driver {label} (VK_KHR_wayland_surface present)");
        unsafe { DRIVER.handle = h };
        return;
    }
    // The proxy owns every surface it hands out — `gn_vkCreateWaylandSurfaceKHR` builds a
    // `GnSurface` and the shim's own libwayland presents it — so the *driver's* surface WSI
    // is not a prerequisite. An Android Qualcomm blob exposes only `VK_KHR_android_surface`
    // (which `wsi_policy::HIDDEN` hides from clients anyway) and no headless surface, yet it
    // exports dma-bufs, which is the only thing the proxy actually needs from the driver.
    // Measured: a packaged `qcom-849` blob (`vulkan.adreno.so`, Vulkan 1.4.304) was refused
    // here and every process of the session — gamescope, Xwayland, explorer.exe, the game —
    // silently fell back to the payload's freedreno, so the container's driver choice did
    // nothing at all. The memory prerequisite is `device_prereqs` below, and it is the gate.
    logf!("adrenotools driver {label}: wayland={has_wayland} headless={has_headless} (proxy presents)");
    if std::env::var_os("GN_VKSHIM_NO_PROXY").is_some() {
        logf!("adrenotools driver {label} — GN_VKSHIM_NO_PROXY set, not usable in GameScope mode");
        return;
    }

    let Some(gipa) = (unsafe { resolve_gipa(h) }) else {
        logf!("adrenotools driver {label} fails the proxy's prerequisite probe (see 'proxy prereq' above) — not usable in GameScope mode");
        return;
    };
    let gipa_fn: GipaFn = gipa;
    // Same rule as `try_system_driver`: a packaged driver (this is the `qcom-849` path) may
    // import the pool buffer as an `AHardwareBuffer` instead of a dma-buf, and gamescope —
    // which does exactly that in its export emulation — is allowed to as well. Xwayland is
    // the only process excluded, and only because it never imports a pool buffer.
    if !proxy::device_prereqs(gipa_fn, !is_xwayland_binary()) {
        logf!("adrenotools driver {label} fails the proxy's prerequisite probe (see 'proxy prereq' above) — not usable in GameScope mode");
        return;
    }
    proxy::set_real_gipa(gipa_fn);
    proxy::set_real_handle(h);
    unsafe {
        DRIVER.proxy_active = true;
        DRIVER.handle = h;
    }
    // `try_system_driver` turns the export emulation on for gamescope; this path never
    // did, and on a device with `/dev/kgsl-3d0` it is the path every session takes —
    // `qcom-849` included. With the emulation off the shim forwards the modifier query
    // raw, a driver without `VK_EXT_image_drm_format_modifier` refuses it, gamescope
    // never creates a modifier-tiled scan-out image, and the pool is unreachable: the
    // session came up, compiled 144 pipelines and imported no frame
    // (`Cannot import FB to DRM: format 0x0`). It is enabled only for a driver in that
    // state, so a driver that lists the extension — the payload's Turnip — keeps exactly
    // the behaviour it has today.
    if is_gamescope_binary() && proxy::modifier_ext_absent() {
        proxy::set_fake_robustness2(true);
        proxy::set_hide_device_drm(true);
        export::set_enabled(true);
        logf!("adrenotools driver {label}: no {MODIFIER_EXT_NAME}; export emulation on so the pool is reachable");
    }
    logf!("using adrenotools driver {label} via WSI proxy (headless surface + dma-buf export) [shim {}]",
        SHIM_BUILD);
}

/// What this process has mapped, as far as a driver package is concerned.
struct PackageMaps {
    /// The package's own library is mapped.
    loaded: bool,
    /// A Vulkan driver from outside the package that is mapped, if any.
    system: Option<String>,
}

/// Read `/proc/self/maps` for the package library `lib`. `None` when there is
/// nothing to decide from (no maps, or the library itself is gone).
fn package_driver_check(lib: &str) -> Option<PackageMaps> {
    use std::os::unix::fs::MetadataExt;
    let md = std::fs::metadata(lib).ok()?;
    let maps = std::fs::read_to_string("/proc/self/maps").ok()?;
    let id = FileId {
        major: libc::major(md.dev() as libc::dev_t) as u32,
        minor: libc::minor(md.dev() as libc::dev_t) as u32,
        inode: md.ino(),
    };
    Some(PackageMaps {
        loaded: maps_have_package_lib(&maps, lib, id),
        system: maps_other_vulkan(&maps, lib).map(str::to_string),
    })
}

#[derive(Clone, Copy, PartialEq, Debug)]
struct FileId {
    major: u32,
    minor: u32,
    inode: u64,
}

/// One `/proc/<pid>/maps` line as (device + inode, path). Lines without a
/// path (anonymous mappings) give `None`.
fn maps_entry(line: &str) -> Option<(FileId, &str)> {
    let mut it = line.splitn(6, ' ');
    let (_range, _perms, _off) = (it.next()?, it.next()?, it.next()?);
    let (dev, inode) = (it.next()?, it.next()?);
    let path = it.next()?.trim_start();
    if path.is_empty() {
        return None;
    }
    let (maj, min) = dev.split_once(':')?;
    let id = FileId {
        major: u32::from_str_radix(maj, 16).ok()?,
        minor: u32::from_str_radix(min, 16).ok()?,
        inode: inode.parse().ok()?,
    };
    Some((id, path))
}

/// The package library is mapped: the same file (device + inode), or a path
/// that ends in the library's own directory and name. The second form covers
/// the `/data/user/0/<pkg>` and `/data/data/<pkg>` spellings of one file.
fn maps_have_package_lib(maps: &str, lib: &str, id: FileId) -> bool {
    let tail = lib_tail(lib);
    maps.lines().filter_map(maps_entry).any(|(e, path)| {
        (id.inode != 0 && e == id) || tail.is_some_and(|t| path_ends_with_tail(path, t))
    })
}

/// `<dir>/<name>` of `lib`: the last two path components.
fn lib_tail(lib: &str) -> Option<&str> {
    let lib = lib.trim_end_matches('/');
    let name_at = lib.rfind('/')?;
    let dir_at = lib[..name_at].rfind('/')?;
    let tail = &lib[dir_at + 1..];
    (dir_at + 1 < name_at).then_some(tail)
}

fn path_ends_with_tail(path: &str, tail: &str) -> bool {
    path.strip_suffix(tail).is_some_and(|head| head.ends_with('/'))
}

/// A `vulkan.*.so` this process has mapped from outside the package's own
/// directory: the driver libadrenotools fell back to.
fn maps_other_vulkan<'a>(maps: &'a str, lib: &str) -> Option<&'a str> {
    let dir = lib_tail(lib).and_then(|t| t.split_once('/')).map(|(d, _)| d);
    maps.lines().filter_map(maps_entry).map(|(_, p)| p).find(|p| {
        let (parent, name) = p.rsplit_once('/').unwrap_or(("", p));
        let in_package = dir.is_some_and(|d| parent.rsplit('/').next() == Some(d));
        !in_package && name.starts_with("vulkan.") && name.ends_with(".so")
    })
}

/// The real driver .so handle the shim opened (adrenotools- or freedreno-
/// backed). The proxy uses it to resolve an entry point it intercepts but must
/// forward unchanged in a process where the proxy is not active.
pub fn driver_handle() -> *mut c_void {
    unsafe { DRIVER.handle }
}

fn dlerror_str() -> String {
    let err = unsafe { libc::dlerror() };
    if err.is_null() {
        "<unknown>".into()
    } else {
        unsafe { CStr::from_ptr(err) }
            .to_string_lossy()
            .into_owned()
    }
}

/// Runs a driver call that can tear down WSI, and puts SIGUSR2 back if it moved:
/// a driver build that installs a thread-exit SIGUSR2 handler at instance
/// teardown leaves it behind, and the host process (wine) owns that signal.
pub(crate) fn keep_sigusr2<R>(f: impl FnOnce() -> R) -> R {
    let mut old: libc::sigaction = unsafe { std::mem::zeroed() };
    let saved = unsafe { libc::sigaction(libc::SIGUSR2, ptr::null(), &mut old) } == 0;
    let r = f();
    let mut now: libc::sigaction = unsafe { std::mem::zeroed() };
    if saved
        && unsafe { libc::sigaction(libc::SIGUSR2, ptr::null(), &mut now) } == 0
        && (now.sa_sigaction != old.sa_sigaction || now.sa_flags != old.sa_flags)
    {
        unsafe { libc::sigaction(libc::SIGUSR2, &old, ptr::null_mut()) };
        logf!("the driver replaced the SIGUSR2 handler; restored the process's own");
    }
    r
}

unsafe extern "C" fn driver_create_instance(
    ci: *const vk::VkInstanceCreateInfo,
    alloc: *const vk::VkAllocationCallbacks,
    out: *mut VkInstance,
) -> VkResult {
    let real: Option<vk::PFN_vkCreateInstance> = unsafe {
        std::mem::transmute(DRIVER.gipa.and_then(|g| g(ptr::null_mut(), c"vkCreateInstance".as_ptr())))
    };
    let Some(real) = real else {
        return vk::VK_ERROR_INITIALIZATION_FAILED;
    };
    keep_sigusr2(|| unsafe { real(ci, alloc, out) })
}

unsafe extern "C" fn driver_destroy_instance(
    instance: VkInstance,
    alloc: *const vk::VkAllocationCallbacks,
) {
    let real: Option<vk::PFN_vkDestroyInstance> = unsafe {
        std::mem::transmute(DRIVER.gipa.and_then(|g| g(instance, c"vkDestroyInstance".as_ptr())))
    };
    if let Some(real) = real {
        keep_sigusr2(|| unsafe { real(instance, alloc) });
    }
}

fn driver_instance_lifetime(name: &CStr) -> PFN_vkVoidFunction {
    if name == c"vkCreateInstance" {
        Some(unsafe {
            std::mem::transmute(
                driver_create_instance
                    as unsafe extern "C" fn(
                        *const vk::VkInstanceCreateInfo,
                        *const vk::VkAllocationCallbacks,
                        *mut VkInstance,
                    ) -> VkResult,
            )
        })
    } else if name == c"vkDestroyInstance" {
        Some(unsafe {
            std::mem::transmute(
                driver_destroy_instance
                    as unsafe extern "C" fn(VkInstance, *const vk::VkAllocationCallbacks),
            )
        })
    } else {
        None
    }
}

fn init_once() {
    // Round-v diagnostic: install the chaining SIGSEGV/SIGBUS register dump
    // before any driver code runs, so it sits in front of wine's SEH handler.
    #[cfg(feature = "segv_dump")]
    crate::segv::install();
    let kgsl = kgsl_present();
    if !kgsl || system_driver_forced() {
        if kgsl {
            logi!("GN_VKSHIM_SYSTEM_DRIVER=1: using the system vulkan loader");
        } else {
            logi!("no /dev/kgsl-3d0: using the system vulkan loader");
        }
        try_system_driver();
    }
    if kgsl && unsafe { DRIVER.handle }.is_null() {
        // Xwayland's glamor (zink) stays on the payload driver: a container's
        // adrenotools Turnip leaks a dma-buf fd per imported client buffer there,
        // and a CEF client exhausts device memory within minutes.
        if std::env::var_os("GN_VKSHIM_NO_ADRENOTOOLS").is_none() && !is_xwayland_binary() {
            try_adrenotools();
        }
        // A wrapper container with no adrenotools driver is on the system
        // driver: present through it (AHardwareBuffer import) before
        // settling for the payload's own driver.
        if unsafe { DRIVER.handle }.is_null()
            && !system_driver_forced()
            && !is_gamescope_binary()
            && !is_xwayland_binary()
            && std::env::var_os("ADRENOTOOLS_DRIVER_PATH").is_none_or(|p| p.is_empty())
            && std::env::var_os("GNDRM_DRIVER_TYPE")
                .as_deref()
                .and_then(is_wrapper_driver)
                .unwrap_or(false)
        {
            logf!("wrapper driver without adrenotools: trying the system vulkan driver");
            try_system_driver();
        }
        if unsafe { DRIVER.handle }.is_null() {
            let h = unsafe {
                libc::dlopen(
                    c"libvulkan_freedreno.so".as_ptr(),
                    libc::RTLD_NOW | libc::RTLD_LOCAL,
                )
            };
            logf!("falling back to payload freedreno {}",
                if h.is_null() {
                    dlerror_str()
                } else {
                    "loaded".into()
                });
            unsafe { DRIVER.handle = h };
        }
    }
    let handle = unsafe { DRIVER.handle };
    if handle.is_null() {
        logi!("no driver selected [shim {} {}]: every entry point resolves to NULL, so the loader skips this ICD and vkCreateInstance returns VK_ERROR_INCOMPATIBLE_DRIVER; reason: {}",
            SHIM_BUILD,
            SHIM_GIT,
            reason());
        return;
    }
    unsafe {
        let drv = &raw mut DRIVER;
        (*drv).gipa = resolve_gipa(handle);
        (*drv).gpdpa = {
            let sym = libc::dlsym(handle, c"vk_icdGetPhysicalDeviceProcAddr".as_ptr());
            if sym.is_null() {
                None
            } else {
                Some(std::mem::transmute(sym))
            }
        };
        if (*drv).gipa.is_none() {
            logf!("driver exports no instance proc addr — ICD unusable");
        }
    }
}

fn ensure_init() {
    INIT.call_once(init_once);
}

/// Whether the shim is presenting through the WSI proxy, i.e. whether it hands
/// out wrapper handles at all. The dispatch policy swaps a wrapper for the real
/// handle only when wrappers exist; without the proxy every handle is the
/// driver's own and is passed straight through.
pub fn proxy_active() -> bool {
    unsafe { DRIVER.proxy_active }
}

/// # Safety: loader-ICD v5 interface (called by the Khronos loader).
#[allow(non_snake_case)]
#[no_mangle]
pub unsafe extern "C" fn vk_icdNegotiateLoaderICDInterfaceVersion(
    pSupportedVersion: *mut u32,
) -> VkResult {
    announce("vk_icdNegotiateLoaderICDInterfaceVersion");
    ensure_init();
    unsafe {
        if *pSupportedVersion > 5 {
            *pSupportedVersion = 5;
        }
    }
    VK_SUCCESS
}

/// # Safety: loader-ICD v5 interface (called by the Khronos loader).
#[allow(non_snake_case)]
#[no_mangle]
pub unsafe extern "C" fn vk_icdGetInstanceProcAddr(
    instance: VkInstance,
    pName: *const c_char,
) -> PFN_vkVoidFunction {
    announce("vk_icdGetInstanceProcAddr");
    ensure_init();
    let name = unsafe { CStr::from_ptr(pName) };
    // The loader asks this entry point for instance- and physical-device-level
    // names, but the ICD contract is that it resolves *all* names, so device
    // names are answered here too. `entrypoint_handler` serves a name the shim
    // implements, but only while the WSI proxy is active (that is the only time
    // the shim owns wrapper handles); every other name — and every name at all
    // when the proxy is inactive — is served through the one unlisted-name
    // policy (`proxy::serve_unlisted`), which returns the driver's own entry
    // point so a fallback session uses the driver's own WSI rather than the
    // shim's, whose surfaces do not exist without the proxy.
    let fnptr = proxy::entrypoint_handler(name, proxy_active());
    if fnptr.is_some() {
        return fnptr;
    }
    let Some(gipa) = (unsafe { DRIVER.gipa }) else {
        if name == c"vkCreateInstance" {
            note_null_create_instance(&format!(
                "{}",
                format_args!("no driver selected ({})", reason())
            ));
        }
        return None;
    };
    let raw = unsafe { gipa(instance, pName) };
    proxy::note_instance_miss(name, raw.is_none());
    let out = proxy::serve_unlisted(name, raw, proxy::DispatchCtx::Instance);
    if out.is_some() && !proxy_active() {
        if let wrapped @ Some(_) = driver_instance_lifetime(name) {
            return wrapped;
        }
    }
    if out.is_none() && name == c"vkCreateInstance" {
        note_null_create_instance(&format!(
            "{}",
            format_args!("the driver's vkGetInstanceProcAddr returned NULL (proxy {})",
                if proxy_active() { "active" } else { "inactive" })
        ));
    }
    out
}

/// The loader drops an ICD whose vkCreateInstance resolves to NULL and, with no
/// other ICD, fails vkCreateInstance with VK_ERROR_INCOMPATIBLE_DRIVER.
fn note_null_create_instance(why: &str) {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        logi!("vk_icdGetInstanceProcAddr(vkCreateInstance) -> NULL: {why}; the loader will report VK_ERROR_INCOMPATIBLE_DRIVER");
    });
}

/// # Safety: loader-ICD v5 interface (called by the Khronos loader).
#[allow(non_snake_case)]
#[no_mangle]
pub unsafe extern "C" fn vk_icdGetPhysicalDeviceProcAddr(
    instance: VkInstance,
    pName: *const c_char,
) -> PFN_vkVoidFunction {
    ensure_init();
    // Physical-device-level functions (surface queries) resolve through GPDPA
    // as well as GIPA — intercept on both paths, device functions too (see
    // vk_icdGetInstanceProcAddr), and serve the rest through the same
    // unlisted-name policy. Like GIPA, the handler lookup is gated on the proxy
    // being active, so a fallback session gets the driver's own surface path
    // rather than the shim's, whose surfaces only the proxy creates. GPDPA never
    // resolves device-level names, so the policy's swap branch cannot fire here.
    let name = unsafe { CStr::from_ptr(pName) };
    let fnptr = proxy::entrypoint_handler(name, proxy_active());
    if fnptr.is_some() {
        return fnptr;
    }
    let raw = unsafe {
        match DRIVER.gpdpa {
            Some(gpdpa) => gpdpa(instance, pName),
            None => DRIVER.gipa?(instance, pName),
        }
    };
    proxy::note_instance_miss(name, raw.is_none());
    proxy::serve_unlisted(name, raw, proxy::DispatchCtx::PhysicalDevice)
}

#[cfg(test)]
mod wrapper_detect_tests {
    use super::{is_wrapper_driver, wrapper_icd_in};
    use std::ffi::OsStr;

    #[test]
    fn only_a_wrapper_driver_id_drives_a_container_icd() {
        assert_eq!(is_wrapper_driver(OsStr::new("wrapper-gamenative")), Some(true));
        assert_eq!(is_wrapper_driver(OsStr::new("Wrapper-Turnip")), Some(true));
        assert_eq!(is_wrapper_driver(OsStr::new("turnip")), Some(false));
        assert_eq!(is_wrapper_driver(OsStr::new("System")), Some(false));
        assert_eq!(is_wrapper_driver(OsStr::new("")), Some(false));
    }

    #[test]
    fn an_installed_wrapper_driver_is_found_under_the_prefix() {
        let dir = std::env::temp_dir().join(format!("gn-prefix-{}", std::process::id()));
        let lib = dir.join("lib");
        std::fs::create_dir_all(&lib).unwrap();
        assert_eq!(wrapper_icd_in(&dir), None);
        let icd = lib.join("libvulkan_wrapper.so");
        std::fs::write(&icd, b"").unwrap();
        assert_eq!(wrapper_icd_in(&dir), Some(icd));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}

#[cfg(test)]
mod keep_sigusr2_tests {
    use super::keep_sigusr2;
    use std::ptr;

    extern "C" fn host_handler(_: i32) {}
    extern "C" fn driver_handler(_: i32) {}

    fn set(handler: extern "C" fn(i32), flags: i32) -> libc::sigaction {
        let mut sa: libc::sigaction = unsafe { std::mem::zeroed() };
        sa.sa_sigaction = handler as usize;
        sa.sa_flags = flags;
        let mut old: libc::sigaction = unsafe { std::mem::zeroed() };
        unsafe { libc::sigaction(libc::SIGUSR2, &sa, &mut old) };
        old
    }

    fn current() -> libc::sigaction {
        let mut sa: libc::sigaction = unsafe { std::mem::zeroed() };
        unsafe { libc::sigaction(libc::SIGUSR2, ptr::null(), &mut sa) };
        sa
    }

    #[test]
    fn a_handler_the_driver_installs_is_replaced_by_the_process_own() {
        let original = set(host_handler, libc::SA_RESTART);
        let r = keep_sigusr2(|| {
            set(driver_handler, 0);
            7
        });
        let now = current();
        unsafe { libc::sigaction(libc::SIGUSR2, &original, ptr::null_mut()) };
        assert_eq!(r, 7);
        assert_eq!(now.sa_sigaction, host_handler as *const () as usize);
        assert_eq!(now.sa_flags & libc::SA_RESTART, libc::SA_RESTART);
    }
}

#[cfg(test)]
mod package_maps_tests {
    use super::{lib_tail, maps_have_package_lib, maps_other_vulkan, FileId};

    const PKG: &str = "/data/user/0/app.gamenative/files/contents/adrenotools/qcom-849/vulkan.adreno.so";
    const OTHER: FileId = FileId { major: 0xfd, minor: 0x2e, inode: 999 };

    // What a process looks like after libadrenotools fell back: the patched hook
    // and the vendor driver, not the package's library.
    const FELL_BACK: &str = "\
7a1c000000-7a1c100000 r-xp 00000000 fd:2e 4242 /data/data/app.gamenative/files/contents/adrenotools/qcom-849/temp/0_patched.so
7a1d000000-7a1d800000 r-xp 00000000 fe:05 1717 /vendor/lib64/hw/vulkan.adreno.so
7a1e000000-7a1e001000 rw-p 00000000 00:00 0 
7a1f000000-7a1f001000 rw-p 00000000 00:00 0                          [anon:scudo]";

    #[test]
    fn a_fallback_to_the_vendor_driver_is_seen() {
        assert!(!maps_have_package_lib(FELL_BACK, PKG, OTHER));
        assert_eq!(maps_other_vulkan(FELL_BACK, PKG), Some("/vendor/lib64/hw/vulkan.adreno.so"));
    }

    /// Nothing to go on (no driver mapped yet, or only the package's own): no
    /// fallback is reported.
    #[test]
    fn no_other_driver_mapped_means_no_fallback_claim() {
        let hook_only = FELL_BACK.lines().next().unwrap();
        assert_eq!(maps_other_vulkan(hook_only, PKG), None);
        let own = "7a20000000-7a20900000 r-xp 00000000 fd:2e 5151 \
                   /data/data/app.gamenative/files/contents/adrenotools/qcom-849/vulkan.adreno.so";
        assert_eq!(maps_other_vulkan(own, PKG), None);
        let apex = "7a20000000-7a20900000 r-xp 00000000 fe:05 77 /apex/com.vendor.gpu/lib64/vulkan.adreno.so";
        assert_eq!(maps_other_vulkan(apex, PKG), Some("/apex/com.vendor.gpu/lib64/vulkan.adreno.so"));
    }

    #[test]
    fn the_package_library_is_found_under_either_data_spelling() {
        let loaded = format!(
            "{FELL_BACK}\n7a20000000-7a20900000 r-xp 00000000 fd:2e 5151 \
             /data/data/app.gamenative/files/contents/adrenotools/qcom-849/vulkan.adreno.so"
        );
        assert!(maps_have_package_lib(&loaded, PKG, OTHER));
    }

    #[test]
    fn the_package_library_is_found_by_device_and_inode() {
        let renamed = "7a20000000-7a20900000 r-xp 00000000 fd:2e 5151 /some/other/name.so";
        let id = FileId { major: 0xfd, minor: 0x2e, inode: 5151 };
        assert!(maps_have_package_lib(renamed, PKG, id));
        assert!(!maps_have_package_lib(renamed, PKG, OTHER));
    }

    #[test]
    fn the_tail_is_the_package_directory_and_name() {
        assert_eq!(lib_tail(PKG), Some("qcom-849/vulkan.adreno.so"));
        assert_eq!(lib_tail("vulkan.adreno.so"), None);
        assert_eq!(lib_tail("/vulkan.adreno.so"), None);
        // A suffix that is not a whole directory name does not count.
        let near = "7a20000000-7a20900000 r-xp 00000000 fd:2e 5151 /x/oldqcom-849/vulkan.adreno.so";
        assert!(!maps_have_package_lib(near, PKG, OTHER));
    }
}
