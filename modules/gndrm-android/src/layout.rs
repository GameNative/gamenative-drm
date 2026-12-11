//! The session's scan-out pool layout ([`ScanoutLayout`]).
//!
//! `BGRA_8888` is the default. Android 16's Skia GLES render engine tags a
//! `BGRA_8888` buffer as `kBGRA_8888`, which GLES cannot pair with the RGBA8
//! external texture it wraps the buffer in, so `SurfaceFlinger` aborts as soon
//! as it has to draw the layer on the GPU. Those devices get `RGBA_8888`; the
//! Vulkan and Graphite render engines, and earlier releases, keep `BGRA_8888`.
//! Later releases stop aborting and leave the channel order to the GPU driver's
//! external-format import, which some drivers get wrong, so the rule stays.
//! `GNDRM_SCANOUT_LAYOUT` overrides the rule.
//!
//! The render engine is not readable by an app, so [`render_engine`] repeats
//! `SurfaceFlinger`'s own selection (`chooseRenderEngineType`) from the
//! properties and flags an app can read. The selection differs per release.
//!
//! The rule and the aconfig decoder are Android-free and have their unit tests
//! run on the host by `tests/layout.rs`; only the property and file reads below
//! them are Android-only.

use gndrm_uapi::wire::ScanoutLayout;

/// First SDK level whose Skia GLES render engine cannot wrap `BGRA_8888`.
const SDK_GLES_BGRA_ABORT: u32 = 36;

/// First SDK level whose `SurfaceFlinger` ignores the two render-engine flags
/// and selects Graphite from `ro.surface_flinger.renderengine_graphite_vulkan`.
const SDK_FLAGS_IGNORED: u32 = 37;

/// The aconfig package of the render-engine flags.
const SF_FLAGS_PACKAGE: &str = "com.android.graphics.surfaceflinger.flags";
const FLAG_VULKAN: &str = "vulkan_renderengine";
const FLAG_GRAPHITE: &str = "graphite_renderengine";

/// `parsed_flag.state` value for an enabled flag.
const FLAG_STATE_ENABLED: u64 = 1;

/// The render engine `SurfaceFlinger` composes with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RenderEngine {
    Gles,
    Vulkan,
    Graphite,
    Unknown,
}

impl RenderEngine {
    fn name(self) -> &'static str {
        match self {
            Self::Gles => "gles",
            Self::Vulkan => "vulkan",
            Self::Graphite => "graphite",
            Self::Unknown => "unknown",
        }
    }
}

/// `android::base::ParseBool`: the value of a boolean property, `None` when it
/// is unset or not one of the accepted spellings (case-sensitive).
pub(crate) fn parse_bool(value: &str) -> Option<bool> {
    match value {
        "1" | "y" | "yes" | "on" | "true" => Some(true),
        "0" | "n" | "no" | "off" | "false" => Some(false),
        _ => None,
    }
}

/// The sysprop-library boolean parser (`ro.surface_flinger.*`): `1`/`true`,
/// case-insensitive; anything else is unset.
pub(crate) fn parse_sysprop_bool(value: &str) -> bool {
    value == "1" || value.eq_ignore_ascii_case("true")
}

/// What an app can read of the inputs to `SurfaceFlinger`'s render-engine
/// selection.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct EngineInputs<'a> {
    /// `debug.renderengine.backend`.
    pub backend: &'a str,
    /// The fixed read-only `vulkan_renderengine` flag (`aconfig_flags.pb`).
    pub vulkan_flag: bool,
    /// The fixed read-only `graphite_renderengine` flag (`aconfig_flags.pb`).
    pub graphite_flag: bool,
    /// `debug.renderengine.vulkan`.
    pub debug_vulkan: Option<bool>,
    /// `debug.renderengine.graphite`.
    pub debug_graphite: Option<bool>,
    /// `ro.surface_flinger.renderengine_graphite_vulkan`.
    pub graphite_sysprop: bool,
    /// Any `debug.renderengine.graphite_*_optin` property is true. Each one
    /// selects Graphite only with its read-write rollout flag, whose live value
    /// an app cannot read.
    pub graphite_optin: bool,
    /// `ro.debuggable`.
    pub debuggable: bool,
}

/// The render engine `SurfaceFlinger` selects on SDK level `sdk` for `i`.
/// [`RenderEngine::Unknown`] when the answer depends on a rollout flag.
pub(crate) fn render_engine(sdk: u32, i: EngineInputs<'_>) -> RenderEngine {
    let backend = match i.backend {
        "skiagl" | "skiaglthreaded" => Some(RenderEngine::Gles),
        "skiavk" | "skiavkthreaded" => Some(RenderEngine::Vulkan),
        // Every other value is treated as unset.
        _ => None,
    };
    if sdk >= SDK_FLAGS_IGNORED {
        // Graphite is decided first; the backend property applies only
        // without it, and the two flags are not read.
        let forced = i.debug_graphite == Some(true)
            || (i.graphite_sysprop && !(i.debuggable && i.debug_graphite == Some(false)));
        return if forced {
            RenderEngine::Graphite
        } else if i.graphite_optin && !(i.debuggable && i.debug_graphite == Some(false)) {
            RenderEngine::Unknown
        } else {
            backend.unwrap_or(RenderEngine::Gles)
        };
    }
    if let Some(re) = backend {
        return re;
    }
    // The debug properties override their flags. A flag that is on falls back
    // to GLES when `SurfaceFlinger`'s own Vulkan check fails, which an app
    // cannot repeat; a device that ships the flag passes it.
    if i.debug_graphite.unwrap_or(i.graphite_flag) {
        RenderEngine::Graphite
    } else if i.graphite_optin {
        RenderEngine::Unknown
    } else if i.debug_vulkan.unwrap_or(i.vulkan_flag) {
        RenderEngine::Vulkan
    } else {
        RenderEngine::Gles
    }
}

/// Where a session's layout came from, for the log line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Source {
    Env,
    Rule { sdk: u32, re: RenderEngine },
}

/// A session's layout and its source.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Decision {
    pub layout: ScanoutLayout,
    pub source: Source,
}

impl core::fmt::Display for Decision {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        let layout = self.layout.as_env_value();
        match self.source {
            Source::Env => write!(f, "{}", format_args!("{layout} (env)")),
            Source::Rule { sdk, re } => write!(
                f,
                "{}",
                format_args!("{layout} (rule: sdk={sdk} re={})", re.name())
            ),
        }
    }
}

/// The layout for `env` (the parsed `GNDRM_SCANOUT_LAYOUT`), the SDK level and
/// the render engine.
pub(crate) fn decide(env: Option<ScanoutLayout>, sdk: u32, re: RenderEngine) -> Decision {
    if let Some(layout) = env {
        return Decision {
            layout,
            source: Source::Env,
        };
    }
    // An engine that cannot be determined gets the layout every engine shows
    // correctly.
    let layout =
        if sdk >= SDK_GLES_BGRA_ABORT && matches!(re, RenderEngine::Gles | RenderEngine::Unknown) {
            ScanoutLayout::Rgba8888
        } else {
            ScanoutLayout::Bgra8888
        };
    Decision {
        layout,
        source: Source::Rule { sdk, re },
    }
}

/// Read one varint at `*pos`.
fn varint(buf: &[u8], pos: &mut usize) -> Option<u64> {
    let mut v = 0u64;
    for shift in (0..64).step_by(7) {
        let b = *buf.get(*pos)?;
        *pos += 1;
        v |= u64::from(b & 0x7f) << shift;
        if b & 0x80 == 0 {
            return Some(v);
        }
    }
    None
}

/// One field of a protobuf message.
enum Field<'a> {
    Varint(u64),
    Bytes(&'a [u8]),
    Other,
}

/// Read the field at `*pos`: `(number, value)`. `None` at the end of `buf` or
/// on a malformed or group-encoded field.
fn field<'a>(buf: &'a [u8], pos: &mut usize) -> Option<(u64, Field<'a>)> {
    let key = varint(buf, pos)?;
    let value = match key & 7 {
        0 => Field::Varint(varint(buf, pos)?),
        1 | 5 => {
            let len = if key & 7 == 1 { 8 } else { 4 };
            buf.get(*pos..*pos + len)?;
            *pos += len;
            Field::Other
        }
        2 => {
            let len = usize::try_from(varint(buf, pos)?).ok()?;
            let bytes = buf.get(*pos..pos.checked_add(len)?)?;
            *pos += len;
            Field::Bytes(bytes)
        }
        _ => return None,
    };
    Some((key >> 3, value))
}

/// Whether an `aconfig_flags.pb` (`parsed_flags`) lists `package`.`name` as
/// `ENABLED`.
pub(crate) fn aconfig_flag_enabled(buf: &[u8], package: &str, name: &str) -> bool {
    let mut pos = 0;
    while let Some((number, value)) = field(buf, &mut pos) {
        let (1, Field::Bytes(flag)) = (number, value) else {
            continue;
        };
        let (mut pkg, mut flag_name, mut state) = (None, None, None);
        let mut fpos = 0;
        while let Some((n, v)) = field(flag, &mut fpos) {
            match (n, v) {
                (1, Field::Bytes(b)) => pkg = Some(b),
                (2, Field::Bytes(b)) => flag_name = Some(b),
                (6, Field::Varint(s)) => state = Some(s),
                _ => {}
            }
        }
        if pkg == Some(package.as_bytes())
            && flag_name == Some(name.as_bytes())
            && state == Some(FLAG_STATE_ENABLED)
        {
            return true;
        }
    }
    false
}

#[cfg(target_os = "android")]
mod device {
    use super::*;
    use std::sync::{Mutex, OnceLock, PoisonError};

    const ACONFIG_FILES: [&str; 4] = [
        "/system/etc/aconfig_flags.pb",
        "/system_ext/etc/aconfig_flags.pb",
        "/product/etc/aconfig_flags.pb",
        "/vendor/etc/aconfig_flags.pb",
    ];

    /// The opt-in properties of the Graphite rollout flags.
    const GRAPHITE_OPTINS: [&str; 3] = [
        "debug.renderengine.graphite_preview_optin",
        "debug.renderengine.graphite_preview2_optin",
        "debug.renderengine.graphite_desktop_optin",
    ];

    /// A system property, or an empty string when it is unset.
    fn property(name: &str) -> String {
        let Ok(name) = std::ffi::CString::new(name) else {
            return String::new();
        };
        let mut value = [0u8; 92];
        // SAFETY: `name` is NUL-terminated and `value` is PROP_VALUE_MAX bytes.
        let n = unsafe {
            libc::__system_property_get(name.as_ptr(), value.as_mut_ptr().cast::<libc::c_char>())
        };
        let n = usize::try_from(n).unwrap_or(0).min(value.len());
        String::from_utf8_lossy(&value[..n]).trim().to_owned()
    }

    /// The SDK level and render engine, read once per process.
    fn device_state() -> (u32, RenderEngine) {
        static STATE: OnceLock<(u32, RenderEngine)> = OnceLock::new();
        *STATE.get_or_init(|| {
            let sdk = property("ro.build.version.sdk").parse().unwrap_or(0);
            let backend = property("debug.renderengine.backend");
            // The two flags are fixed read-only, so the files hold their value.
            let files: Vec<Vec<u8>> = if sdk < SDK_FLAGS_IGNORED {
                ACONFIG_FILES
                    .iter()
                    .filter_map(|p| std::fs::read(p).ok())
                    .collect()
            } else {
                Vec::new()
            };
            let flag = |name| {
                files
                    .iter()
                    .any(|buf| aconfig_flag_enabled(buf, SF_FLAGS_PACKAGE, name))
            };
            let re = render_engine(
                sdk,
                EngineInputs {
                    backend: &backend,
                    vulkan_flag: flag(FLAG_VULKAN),
                    graphite_flag: flag(FLAG_GRAPHITE),
                    debug_vulkan: parse_bool(&property("debug.renderengine.vulkan")),
                    debug_graphite: parse_bool(&property("debug.renderengine.graphite")),
                    graphite_sysprop: parse_sysprop_bool(&property(
                        "ro.surface_flinger.renderengine_graphite_vulkan",
                    )),
                    graphite_optin: GRAPHITE_OPTINS
                        .iter()
                        .any(|p| parse_bool(&property(p)) == Some(true)),
                    debuggable: parse_bool(&property("ro.debuggable")) == Some(true),
                },
            );
            (sdk, re)
        })
    }

    static DECISION: Mutex<Option<Decision>> = Mutex::new(None);

    /// The session's layout, resolved on first use and cached until [`reset`].
    pub(crate) fn session_layout() -> ScanoutLayout {
        let mut slot = DECISION.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(d) = *slot {
            return d.layout;
        }
        let (sdk, re) = device_state();
        let d = decide(gndrm_daemon::scanout_layout_from_env(), sdk, re);
        crate::log_always!("{}", format_args!("gndrm-daemon: scan-out layout {d}"));
        *slot = Some(d);
        d.layout
    }

    /// Drop the cached layout so the next call re-reads the environment.
    pub(crate) fn reset() {
        *DECISION.lock().unwrap_or_else(PoisonError::into_inner) = None;
    }
}

#[cfg(target_os = "android")]
pub(crate) use device::{reset, session_layout};

#[cfg(test)]
mod tests {
    use super::*;

    const BGRA: ScanoutLayout = ScanoutLayout::Bgra8888;
    const RGBA: ScanoutLayout = ScanoutLayout::Rgba8888;

    fn varint_bytes(mut v: u64, out: &mut Vec<u8>) {
        loop {
            let b = (v & 0x7f) as u8;
            v >>= 7;
            if v == 0 {
                out.push(b);
                return;
            }
            out.push(b | 0x80);
        }
    }

    fn bytes_field(number: u64, data: &[u8], out: &mut Vec<u8>) {
        varint_bytes(number << 3 | 2, out);
        varint_bytes(data.len() as u64, out);
        out.extend_from_slice(data);
    }

    fn parsed_flag(package: &str, name: &str, state: u64) -> Vec<u8> {
        let mut f = Vec::new();
        bytes_field(1, package.as_bytes(), &mut f);
        bytes_field(2, name.as_bytes(), &mut f);
        bytes_field(3, b"namespace", &mut f);
        varint_bytes(4 << 3 | 1, &mut f);
        f.extend_from_slice(&[0; 8]);
        varint_bytes(5 << 3, &mut f);
        varint_bytes(300, &mut f);
        varint_bytes(6 << 3, &mut f);
        varint_bytes(state, &mut f);
        varint_bytes(7 << 3 | 5, &mut f);
        f.extend_from_slice(&[0; 4]);
        f
    }

    fn parsed_flags(flags: &[(&str, &str, u64)]) -> Vec<u8> {
        let mut out = Vec::new();
        varint_bytes(9 << 3, &mut out);
        varint_bytes(1, &mut out);
        for &(p, n, s) in flags {
            bytes_field(1, &parsed_flag(p, n, s), &mut out);
        }
        out
    }

    #[test]
    fn decoder_finds_enabled_flags_only() {
        let buf = parsed_flags(&[
            ("com.android.other", FLAG_VULKAN, 1),
            (SF_FLAGS_PACKAGE, "some_other_flag", 1),
            (SF_FLAGS_PACKAGE, FLAG_GRAPHITE, 2),
            (SF_FLAGS_PACKAGE, FLAG_VULKAN, 1),
        ]);
        assert!(aconfig_flag_enabled(&buf, SF_FLAGS_PACKAGE, FLAG_VULKAN));
        assert!(!aconfig_flag_enabled(&buf, SF_FLAGS_PACKAGE, FLAG_GRAPHITE));
        assert!(!aconfig_flag_enabled(&buf, SF_FLAGS_PACKAGE, "missing"));
    }

    #[test]
    fn decoder_tolerates_empty_and_truncated_input() {
        assert!(!aconfig_flag_enabled(&[], SF_FLAGS_PACKAGE, FLAG_VULKAN));
        let buf = parsed_flags(&[(SF_FLAGS_PACKAGE, FLAG_VULKAN, 1)]);
        for len in 0..buf.len() {
            assert!(!aconfig_flag_enabled(
                &buf[..len],
                SF_FLAGS_PACKAGE,
                FLAG_VULKAN
            ));
        }
        assert!(!aconfig_flag_enabled(
            &[0xff; 16],
            SF_FLAGS_PACKAGE,
            FLAG_VULKAN
        ));
        let mut group = vec![3 << 3 | 3];
        group.extend(parsed_flags(&[(SF_FLAGS_PACKAGE, FLAG_VULKAN, 1)]));
        assert!(!aconfig_flag_enabled(&group, SF_FLAGS_PACKAGE, FLAG_VULKAN));
    }

    #[test]
    fn bool_parsers() {
        for v in ["1", "y", "yes", "on", "true"] {
            assert_eq!(parse_bool(v), Some(true), "{v}");
        }
        for v in ["0", "n", "no", "off", "false"] {
            assert_eq!(parse_bool(v), Some(false), "{v}");
        }
        for v in ["", "True", "2", "enabled"] {
            assert_eq!(parse_bool(v), None, "{v}");
        }
        assert!(parse_sysprop_bool("1"));
        assert!(parse_sysprop_bool("TRUE"));
        assert!(!parse_sysprop_bool(""));
        assert!(!parse_sysprop_bool("yes"));
        assert!(!parse_sysprop_bool("0"));
    }

    #[test]
    fn render_engine_on_sdk_36() {
        use RenderEngine::*;
        let d = EngineInputs::default();
        let flags = |vulkan_flag, graphite_flag| EngineInputs {
            vulkan_flag,
            graphite_flag,
            ..d
        };
        let cases = [
            (d, Gles),
            (flags(true, false), Vulkan),
            (flags(false, true), Graphite),
            (flags(true, true), Graphite),
            (
                EngineInputs {
                    backend: "skiagl",
                    ..flags(true, true)
                },
                Gles,
            ),
            (
                EngineInputs {
                    backend: "skiaglthreaded",
                    ..d
                },
                Gles,
            ),
            (
                EngineInputs {
                    backend: "skiavk",
                    ..d
                },
                Vulkan,
            ),
            (
                EngineInputs {
                    backend: "skiavkthreaded",
                    ..d
                },
                Vulkan,
            ),
            // Not a value SurfaceFlinger knows: as if unset.
            (
                EngineInputs {
                    backend: "graphite",
                    ..d
                },
                Gles,
            ),
            (
                EngineInputs {
                    backend: "gles",
                    ..flags(true, false)
                },
                Vulkan,
            ),
            (
                EngineInputs {
                    debug_vulkan: Some(true),
                    ..d
                },
                Vulkan,
            ),
            (
                EngineInputs {
                    debug_vulkan: Some(false),
                    ..flags(true, false)
                },
                Gles,
            ),
            (
                EngineInputs {
                    debug_graphite: Some(true),
                    ..d
                },
                Graphite,
            ),
            (
                EngineInputs {
                    debug_graphite: Some(false),
                    ..flags(true, true)
                },
                Vulkan,
            ),
            (
                EngineInputs {
                    graphite_optin: true,
                    ..d
                },
                Unknown,
            ),
            (
                EngineInputs {
                    graphite_optin: true,
                    ..flags(true, false)
                },
                Unknown,
            ),
            (
                EngineInputs {
                    graphite_optin: true,
                    ..flags(false, true)
                },
                Graphite,
            ),
            (
                EngineInputs {
                    graphite_optin: true,
                    backend: "skiagl",
                    ..d
                },
                Gles,
            ),
            // Read only from SDK 37.
            (
                EngineInputs {
                    graphite_sysprop: true,
                    ..d
                },
                Gles,
            ),
        ];
        for (inputs, want) in cases {
            assert_eq!(render_engine(36, inputs), want, "{inputs:?}");
        }
    }

    #[test]
    fn render_engine_on_sdk_37() {
        use RenderEngine::*;
        let d = EngineInputs::default();
        let cases = [
            (d, Gles),
            // The two flags are not read.
            (
                EngineInputs {
                    vulkan_flag: true,
                    graphite_flag: true,
                    ..d
                },
                Gles,
            ),
            (
                EngineInputs {
                    debug_vulkan: Some(true),
                    ..d
                },
                Gles,
            ),
            (
                EngineInputs {
                    backend: "skiagl",
                    ..d
                },
                Gles,
            ),
            (
                EngineInputs {
                    backend: "skiavk",
                    ..d
                },
                Vulkan,
            ),
            (
                EngineInputs {
                    backend: "skiavkthreaded",
                    ..d
                },
                Vulkan,
            ),
            (
                EngineInputs {
                    backend: "graphite",
                    ..d
                },
                Gles,
            ),
            (
                EngineInputs {
                    graphite_sysprop: true,
                    ..d
                },
                Graphite,
            ),
            // Graphite wins over the backend property.
            (
                EngineInputs {
                    graphite_sysprop: true,
                    backend: "skiagl",
                    ..d
                },
                Graphite,
            ),
            (
                EngineInputs {
                    debug_graphite: Some(true),
                    backend: "skiagl",
                    ..d
                },
                Graphite,
            ),
            // The debug property turns Graphite off on a debuggable build only.
            (
                EngineInputs {
                    graphite_sysprop: true,
                    debug_graphite: Some(false),
                    ..d
                },
                Graphite,
            ),
            (
                EngineInputs {
                    graphite_sysprop: true,
                    debug_graphite: Some(false),
                    debuggable: true,
                    backend: "skiavk",
                    ..d
                },
                Vulkan,
            ),
            (
                EngineInputs {
                    graphite_optin: true,
                    ..d
                },
                Unknown,
            ),
            (
                EngineInputs {
                    graphite_optin: true,
                    backend: "skiavk",
                    ..d
                },
                Unknown,
            ),
            (
                EngineInputs {
                    graphite_optin: true,
                    debug_graphite: Some(false),
                    debuggable: true,
                    ..d
                },
                Gles,
            ),
        ];
        for (inputs, want) in cases {
            assert_eq!(render_engine(37, inputs), want, "{inputs:?}");
        }
    }

    #[test]
    fn rule_table() {
        use RenderEngine::*;
        let cases = [
            (None, 36, Gles, RGBA),
            (None, 37, Gles, RGBA),
            (None, 35, Gles, BGRA),
            (None, 34, Gles, BGRA),
            (None, 36, Vulkan, BGRA),
            (None, 36, Graphite, BGRA),
            (None, 36, Unknown, RGBA),
            (None, 37, Vulkan, BGRA),
            (None, 37, Graphite, BGRA),
            (None, 35, Unknown, BGRA),
            (None, 0, Gles, BGRA),
            (Some(RGBA), 34, Vulkan, RGBA),
            (Some(BGRA), 36, Gles, BGRA),
        ];
        for (env, sdk, re, want) in cases {
            let d = decide(env, sdk, re);
            assert_eq!(d.layout, want, "{env:?} {sdk} {re:?}");
            assert_eq!(d.source == Source::Env, env.is_some());
        }
    }

    #[test]
    fn decision_log_text() {
        assert_eq!(
            decide(None, 36, RenderEngine::Gles).to_string(),
            "rgba (rule: sdk=36 re=gles)"
        );
        assert_eq!(
            decide(None, 35, RenderEngine::Vulkan).to_string(),
            "bgra (rule: sdk=35 re=vulkan)"
        );
        assert_eq!(
            decide(Some(BGRA), 36, RenderEngine::Gles).to_string(),
            "bgra (env)"
        );
    }
}
