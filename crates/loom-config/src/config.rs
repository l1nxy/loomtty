//! Configuration loading, validation, and path resolution.

use anyhow::Result;
use garde::Validate;
use std::path::PathBuf;

pub use crate::schema::*;

impl LoomConfig {
    pub fn load() -> Result<Self> {
        let path = config_path();
        let mut config = load_from_path(&path)?;
        config.theme.resolve_preset();
        config.validate()?;
        Ok(config)
    }

    /// Load the config WITHOUT schema validation — TOML parse and theme
    /// preset resolution only. `loomtty web` uses this so it can still read
    /// and then REPAIR a config whose `[web]` is currently schema-invalid
    /// (e.g. `enabled = true` with an unusable/placeholder token) — the very
    /// state this command exists to fix; `load()` would reject it first,
    /// leaving no path to recover except hand-editing. A genuine TOML
    /// syntax/type error still errors (that can't be safely auto-repaired).
    /// The caller re-validates the effective settings before persisting, so
    /// skipping validation here doesn't let an invalid config reach runtime.
    pub fn load_lenient() -> Result<Self> {
        let mut config = load_from_path(&config_path())?;
        config.theme.resolve_preset();
        Ok(config)
    }

    /// Run schema validation on an in-memory config. For callers that
    /// build or mutate a config outside `load()` — e.g. the server's
    /// `--web-*` flag overrides — so the same invariants enforced on a
    /// TOML load (port != 0, token floor, placeholder-token rejection,
    /// non-loopback Origin policy, …) still apply. Re-exports `garde`
    /// validation so callers don't need that dependency themselves.
    pub fn validate_schema(&self) -> Result<()> {
        self.validate()?;
        Ok(())
    }
}

fn load_from_path(path: &PathBuf) -> Result<LoomConfig> {
    if path.exists() {
        let content = std::fs::read_to_string(path)?;
        Ok(toml::from_str(&content)?)
    } else {
        Ok(LoomConfig::default())
    }
}

/// Resolve a user-supplied path string against the config directory.
///
/// Rules:
/// - `~/foo` → home dir + `foo`
/// - absolute path → returned as-is
/// - relative path → joined to the config directory (so users can drop a
///   wallpaper next to `config.toml` and reference it by basename)
///
/// `~` resolution falls back to the literal path when no home directory
/// is available, matching the rest of `config_path()`'s "degenerate
/// environment, return something that won't exist" stance.
pub fn expand_config_path(path: &str) -> PathBuf {
    if let Some(rest) = path.strip_prefix("~/").or_else(|| path.strip_prefix("~\\")) {
        return dirs::home_dir()
            .map(|h| h.join(rest))
            .unwrap_or_else(|| PathBuf::from(path));
    }
    let p = PathBuf::from(path);
    if p.is_absolute() {
        return p;
    }
    config_path().parent().map(|dir| dir.join(&p)).unwrap_or(p)
}

pub fn config_path() -> PathBuf {
    // Explicit overrides let tools run an isolated instance without changing
    // the user's normal configuration (or their HOME directory).
    if let Some(path) = std::env::var_os("LOOM_CONFIG_FILE").filter(|p| !p.is_empty()) {
        return PathBuf::from(path);
    }

    #[cfg(target_os = "macos")]
    {
        if let Some(home) = dirs::home_dir() {
            let legacy = home.join(".config").join("loom").join("config.toml");
            if legacy.exists() {
                return legacy;
            }
        }
    }

    dirs::config_dir()
        .or_else(|| dirs::home_dir().map(|h| h.join(".config")))
        .map(|d| d.join("loom").join("config.toml"))
        .unwrap_or_else(|| {
            // No config dir and no home dir — truly degenerate environment.
            // Use a path that won't exist, so load() returns default config.
            log::warn!("cannot determine config directory; config will not be loaded");
            PathBuf::from(if cfg!(windows) {
                r"C:\nonexistent\.loom\config.toml"
            } else {
                "/nonexistent/.loom/config.toml"
            })
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn load_returns_defaults_when_config_is_missing() {
        let path = temp_config_path("missing");

        let config = load_from_path(&path).unwrap();

        assert_eq!(config.font.family, LoomConfig::default().font.family);
        assert_eq!(config.render.backend, LoomConfig::default().render.backend);
    }

    #[test]
    fn load_applies_overrides_and_theme_preset_resolution() {
        let path = temp_config_path("override");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(
            &path,
            r##"
                [font]
                family = "Iosevka"
                size = 17.5

                [theme]
                preset = "nord"
                accent = "#123456"

                [render]
                backend = "gl"
            "##,
        )
        .unwrap();

        let mut config = load_from_path(&path).unwrap();
        config.theme.resolve_preset();
        config.validate().unwrap();

        assert_eq!(config.font.family, "Iosevka");
        assert_eq!(config.font.size, 17.5);
        assert_eq!(config.render.backend, RenderBackend::Gl);
        assert_eq!(config.theme.preset, "nord");
        assert_eq!(config.theme.accent, "#123456");
        assert_eq!(config.theme.background, "#2E3440");
    }

    #[test]
    fn load_preserves_empty_string_theme_overrides() {
        let path = temp_config_path("empty-theme-override");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(
            &path,
            r##"
                [theme]
                preset = "nord"
                accent = ""
            "##,
        )
        .unwrap();

        let mut config = load_from_path(&path).unwrap();
        config.theme.resolve_preset();

        assert_eq!(config.theme.preset, "nord");
        assert_eq!(config.theme.accent, "");
    }

    /// Helper: mutate one field of a default config and assert validation fails.
    fn assert_validation_rejects(label: &str, mutate: fn(&mut LoomConfig)) {
        let mut config = LoomConfig::default();
        mutate(&mut config);
        assert!(
            config.validate().is_err(),
            "validation should reject {label}"
        );
    }

    /// `load_lenient` (and thus `loomtty web`) must tolerate an `[web]`
    /// section that schema validation rejects — e.g. `enabled = true` with a
    /// too-short token — so the command can read and then repair it. The
    /// deserialize path itself must succeed; only `validate()` should object.
    #[test]
    fn lenient_parse_tolerates_schema_invalid_web() {
        let toml = "[web]\nenabled = true\ntoken = \"short\"\n";
        let cfg: LoomConfig =
            toml::from_str(toml).expect("schema-invalid [web] must still deserialize");
        assert!(
            cfg.validate_schema().is_err(),
            "a too-short enabled-web token must fail schema validation",
        );
    }

    #[test]
    fn validate_rejects_out_of_range_values() {
        let cases: &[(&str, fn(&mut LoomConfig))] = &[
            ("drag_opacity=1.5", |c| c.animation.drag_opacity = 1.5),
            ("border_width=-2", |c| c.appearance.border_width = -2.0),
            ("inactive_opacity=1.5", |c| {
                c.appearance.inactive_opacity = 1.5
            }),
            ("font.size=0", |c| c.font.size = 0.0),
            ("cursor_opacity=-0.25", |c| {
                c.terminal.cursor_opacity = -0.25
            }),
            ("frame_interval_ms=0", |c| c.render.frame_interval_ms = 0),
            ("overview_zoom_fit=0", |c| {
                c.animation.overview_zoom_fit = 0.0
            }),
            ("zoom_threshold=0", |c| c.animation.zoom_threshold = 0.0),
            ("padding_ratio=-0.1", |c| c.statusbar.padding_ratio = -0.1),
            ("default_cols=0", |c| c.terminal.default_cols = 0),
            ("default_rows=0", |c| c.terminal.default_rows = 0),
            ("cursor_blink_interval_ms=0", |c| {
                c.terminal.cursor_blink_interval_ms = 0
            }),
            ("scrollback_lines=0", |c| c.terminal.scrollback_lines = 0),
            ("background_dim=-0.1", |c| {
                c.appearance.background_dim = -0.1
            }),
            ("background_dim=1.1", |c| c.appearance.background_dim = 1.1),
            ("pane_opacity=-0.1", |c| c.appearance.pane_opacity = -0.1),
            ("pane_opacity=1.1", |c| c.appearance.pane_opacity = 1.1),
        ];
        for (label, mutate) in cases {
            assert_validation_rejects(label, *mutate);
        }
    }

    #[test]
    fn expand_config_path_handles_tilde_absolute_and_relative() {
        // Tilde expands to home (or falls through if no home — assert
        // either we got a real expansion or the literal back).
        let home = dirs::home_dir();
        let expanded = expand_config_path("~/wallpapers/bg.png");
        if let Some(h) = &home {
            assert_eq!(expanded, h.join("wallpapers").join("bg.png"));
        } else {
            assert_eq!(expanded, PathBuf::from("~/wallpapers/bg.png"));
        }

        // Absolute paths pass through untouched.
        let abs = if cfg!(windows) {
            r"C:\img\bg.png"
        } else {
            "/img/bg.png"
        };
        assert_eq!(expand_config_path(abs), PathBuf::from(abs));

        // Relative paths join the config directory (so users can drop
        // an image next to config.toml and reference it by basename).
        let rel = expand_config_path("bg.png");
        let cfg_dir = config_path().parent().map(PathBuf::from);
        if let Some(dir) = cfg_dir {
            assert_eq!(rel, dir.join("bg.png"));
        }
    }

    #[test]
    fn default_config_passes_validation() {
        let config = LoomConfig::default();
        config.validate().unwrap();
    }

    fn temp_config_path(label: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        std::env::temp_dir()
            .join("loom-config-tests")
            .join(format!("{label}-{nanos}.toml"))
    }

    #[test]
    fn load_rejects_invalid_toml_syntax() {
        let path = temp_config_path("bad-syntax");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, "this is not [valid toml ===").unwrap();

        let result = load_from_path(&path);
        assert!(result.is_err());
    }

    #[test]
    fn load_ignores_unknown_fields() {
        let path = temp_config_path("unknown-fields");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(
            &path,
            r#"
                [font]
                family = "Iosevka"
                this_field_does_not_exist = 42

                [some_future_section]
                key = "value"
            "#,
        )
        .unwrap();

        let config = load_from_path(&path).unwrap();
        assert_eq!(config.font.family, "Iosevka");
        // All other fields should still be defaults
        assert_eq!(config.font.size, LoomConfig::default().font.size);
    }

    #[test]
    fn load_rejects_wrong_type_for_field() {
        let path = temp_config_path("wrong-type");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(
            &path,
            r#"
                [font]
                size = "not a number"
            "#,
        )
        .unwrap();

        let result = load_from_path(&path);
        assert!(result.is_err());
    }

    #[test]
    fn load_rejects_invalid_enum_variant() {
        let path = temp_config_path("bad-enum");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(
            &path,
            r#"
                [render]
                backend = "vulkan-9000"
            "#,
        )
        .unwrap();

        let result = load_from_path(&path);
        assert!(result.is_err());
    }

    #[test]
    fn validate_accepts_boundary_values() {
        // All fields at their exact minimum/maximum should pass
        let mut config = LoomConfig::default();
        config.font.size = 1.0;
        config.appearance.border_width = 0.0;
        config.appearance.inactive_opacity = 0.0;
        config.animation.drag_opacity = 0.0;
        config.terminal.cursor_opacity = 0.0;
        config.render.frame_interval_ms = 1;
        config.terminal.default_cols = 1;
        config.terminal.default_rows = 1;
        config.terminal.scrollback_lines = 1;
        config.terminal.cursor_blink_interval_ms = 1;
        config.validate().unwrap();

        let mut config = LoomConfig::default();
        config.font.size = 200.0;
        config.appearance.inactive_opacity = 1.0;
        config.animation.drag_opacity = 1.0;
        config.animation.overview_zoom_fit = 1.0;
        config.animation.zoom_threshold = 1.0;
        config.terminal.cursor_opacity = 1.0;
        config.validate().unwrap();
    }

    #[test]
    fn load_partial_sections_preserve_other_defaults() {
        let path = temp_config_path("partial-sections");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(
            &path,
            r#"
                [terminal]
                scrollback_lines = 50000

                [animation]
                enabled = false
            "#,
        )
        .unwrap();

        let config = load_from_path(&path).unwrap();
        let defaults = LoomConfig::default();

        assert_eq!(config.terminal.scrollback_lines, 50000);
        assert!(!config.animation.enabled);
        // Untouched sections remain default
        assert_eq!(config.font.family, defaults.font.family);
        assert_eq!(config.font.size, defaults.font.size);
        assert_eq!(config.window.width, defaults.window.width);
        assert_eq!(config.render.backend, defaults.render.backend);
        // Untouched fields within touched sections remain default
        assert_eq!(config.terminal.default_cols, defaults.terminal.default_cols);
        assert_eq!(config.animation.preset, defaults.animation.preset);
    }

    #[test]
    fn all_enum_variants_deserialize_from_toml() {
        // Verify every kebab-case enum variant parses via toml::from_str
        // (no disk I/O needed — this tests serde, not file loading)
        let cases: &[(&str, &str, &str)] = &[
            ("render", "backend", "auto"),
            ("render", "backend", "blade"),
            ("render", "backend", "gl"),
            ("render", "present_mode", "fifo"),
            ("render", "present_mode", "mailbox"),
            ("render", "present_mode", "immediate"),
            ("statusbar", "position", "top"),
            ("statusbar", "position", "bottom"),
            ("input", "mode", "prefix"),
            ("input", "mode", "sticky"),
            ("animation", "preset", "snappy"),
            ("animation", "preset", "default"),
            ("animation", "preset", "smooth"),
            ("animation", "preset", "gentle"),
            ("animation", "pane_open_style", "fade"),
            ("animation", "pane_open_style", "slide-up"),
            ("animation", "pane_open_style", "slide-down"),
            ("animation", "pane_open_style", "slide-left"),
            ("animation", "pane_open_style", "fade-slide-up"),
            ("prediction", "mode", "never"),
            ("prediction", "mode", "always"),
            ("prediction", "mode", "adaptive"),
            ("font", "disable_ligatures", "never"),
            ("font", "disable_ligatures", "cursor"),
            ("font", "disable_ligatures", "always"),
        ];
        for (section, key, value) in cases {
            let toml_str = format!("[{section}]\n{key} = \"{value}\"");
            let result: Result<LoomConfig, _> = toml::from_str(&toml_str);
            result.unwrap_or_else(|e| {
                panic!("[{section}] {key} = \"{value}\" should parse, got: {e}")
            });
        }
    }

    #[test]
    fn load_font_advanced_settings_round_trip() {
        let toml_str = r#"
            [font]
            family = "Cascadia Code"
            size = 13.0
            features = ["+ss01", "-calt", "zero=2"]
            disable_ligatures = "cursor"
            weight = 500
            adjust_cell_width = 1.05
            adjust_cell_height = 1.10
            adjust_underline_position = 2.0
            adjust_underline_thickness = 1.5
            adjust_strikethrough_position = -1.0
            adjust_strikethrough_thickness = 2.0
        "#;
        let cfg: LoomConfig = toml::from_str(toml_str).expect("parses");
        cfg.validate().expect("validates");
        assert_eq!(cfg.font.family, "Cascadia Code");
        assert_eq!(cfg.font.size, 13.0);
        assert_eq!(cfg.font.disable_ligatures, DisableLigatures::Cursor);
        assert_eq!(cfg.font.weight, Some(500));
        assert_eq!(cfg.font.adjust_cell_width, 1.05);
        assert_eq!(cfg.font.adjust_cell_height, 1.10);
        assert_eq!(cfg.font.adjust_underline_position, 2.0);
        assert_eq!(cfg.font.adjust_underline_thickness, 1.5);
        assert_eq!(cfg.font.adjust_strikethrough_position, -1.0);
        assert_eq!(cfg.font.adjust_strikethrough_thickness, 2.0);
        let parsed = cfg.font.parsed_features();
        assert_eq!(parsed.len(), 3);
        assert_eq!(parsed[0], (*b"ss01", 1));
        assert_eq!(parsed[1], (*b"calt", 0));
        assert_eq!(parsed[2], (*b"zero", 2));
    }

    #[test]
    fn load_remote_hosts_config() {
        let path = temp_config_path("remote-hosts");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(
            &path,
            r#"
                [remote]
                enabled = true
                port = 9999

                [[remote.hosts]]
                name = "dev-box"
                host = "192.168.1.100"

                [[remote.hosts]]
                name = "prod"
                host = "10.0.0.1"
                port = 8888
                ssh_port = 2222
            "#,
        )
        .unwrap();

        let config = load_from_path(&path).unwrap();
        assert!(config.remote.enabled);
        assert_eq!(config.remote.port, 9999);
        assert_eq!(config.remote.hosts.len(), 2);
        assert_eq!(config.remote.hosts[0].name, "dev-box");
        assert_eq!(config.remote.hosts[0].port, 7890); // default
        assert_eq!(config.remote.hosts[0].ssh_port, 22); // default
        assert_eq!(config.remote.hosts[1].port, 8888);
        assert_eq!(config.remote.hosts[1].ssh_port, 2222);
    }

    #[test]
    fn load_layout_preset_widths() {
        let path = temp_config_path("layout-presets");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(
            &path,
            r#"
                [layout]
                center_focused_column = "never"
                preset_widths = [
                    { proportion = 0.33 },
                    { fixed = 800.0 },
                    { proportion = 1.0 },
                ]
            "#,
        )
        .unwrap();

        let config = load_from_path(&path).unwrap();
        assert_eq!(config.layout.center_focused_column, CenterStrategy::Never);
        assert_eq!(config.layout.preset_widths.len(), 3);
        match &config.layout.preset_widths[1] {
            PresetWidth::Fixed { fixed } => assert_eq!(*fixed, 800.0),
            _ => panic!("expected Fixed variant"),
        }
    }

    #[test]
    fn remote_transport_defaults_are_safe() {
        let c = LoomConfig::default();
        assert!(!c.remote.kcp.enabled, "UDP must be opt-in on the server");
        assert_eq!(c.remote.transport, RemoteTransport::Auto);
        assert_eq!(c.remote.kcp_punch_timeout_ms, 3000);
        assert_eq!(c.remote.kcp.udp_port, 0);
        assert_eq!(c.remote.kcp.dup_delay_ms, 15);
        assert_eq!(c.remote.kcp.dup_max_bytes, 300);
        assert!(c.validate().is_ok());
    }

    #[test]
    fn peer_host_defaults_empty_and_follows_the_name_rule() {
        let c = LoomConfig::default();
        assert_eq!(c.peer.host, "");
        assert!(c.validate().is_ok());

        let cfg: LoomConfig = toml::from_str("[peer]\nhost = \"laptop\"\n").unwrap();
        assert_eq!(cfg.peer.host, "laptop");
        assert!(cfg.validate().is_ok());

        for bad in ["Laptop", "my host", "a:b", "con", "-x", "主机", "a\n---"] {
            let mut c = LoomConfig::default();
            c.peer.host = bad.to_string();
            assert!(
                c.validate().is_err(),
                "[peer] host = {bad:?} must be rejected"
            );
        }
    }

    #[test]
    fn old_remote_config_without_kcp_fields_still_parses() {
        let toml = "[remote]\nenabled = true\nport = 7890\n\n[[remote.hosts]]\nname = \"box\"\nhost = \"user@box\"\n";
        let cfg: LoomConfig = toml::from_str(toml).unwrap();
        assert!(cfg.validate().is_ok());
        assert_eq!(cfg.remote.hosts[0].transport, None);
        assert!(cfg.remote.hosts[0].udp_host.is_empty());
        assert!(!cfg.remote.kcp.enabled);
    }

    #[test]
    fn remote_kcp_fields_parse() {
        let toml = "[remote]\ntransport = \"ssh\"\nkcp_punch_timeout_ms = 1500\n\n[remote.kcp]\nenabled = true\nbind = \"100.64.0.1\"\nudp_port = 40000\ndup_delay_ms = 0\n\n[[remote.hosts]]\nname = \"box\"\nhost = \"box\"\ntransport = \"kcp\"\nudp_host = \"10.0.0.5\"\n";
        let cfg: LoomConfig = toml::from_str(toml).unwrap();
        assert!(cfg.validate().is_ok());
        assert_eq!(cfg.remote.transport, RemoteTransport::Ssh);
        assert_eq!(cfg.remote.kcp_punch_timeout_ms, 1500);
        assert!(cfg.remote.kcp.enabled);
        assert_eq!(cfg.remote.kcp.udp_port, 40000);
        assert_eq!(cfg.remote.hosts[0].transport, Some(RemoteTransport::Kcp));
        assert_eq!(cfg.remote.hosts[0].udp_host, "10.0.0.5");
        assert!(toml::from_str::<LoomConfig>("[remote]\ntransport = \"udp\"\n").is_err());
    }

    #[test]
    fn remote_kcp_validation_bounds() {
        type Mutate = fn(&mut LoomConfig);
        let cases: &[(&str, Mutate)] = &[
            ("kcp.bind=hostname", |c| {
                c.remote.kcp.bind = "example".into()
            }),
            ("kcp.bind=ipv6", |c| c.remote.kcp.bind = "::1".into()),
            ("dup_delay_ms=201", |c| c.remote.kcp.dup_delay_ms = 201),
            ("dup_max_bytes=1167", |c| c.remote.kcp.dup_max_bytes = 1167),
            ("punch_timeout=499", |c| c.remote.kcp_punch_timeout_ms = 499),
            ("punch_timeout=30001", |c| {
                c.remote.kcp_punch_timeout_ms = 30_001
            }),
            ("udp_host with space", |c| {
                c.remote
                    .hosts
                    .push(RemoteHostConfig::new("a", "a", 7890, 22));
                c.remote.hosts[0].udp_host = "a b".into();
            }),
        ];
        for (label, mutate) in cases {
            assert_validation_rejects(label, *mutate);
        }
        let mut ok = LoomConfig::default();
        ok.remote.kcp.bind = "0.0.0.0".into();
        ok.remote.kcp.dup_delay_ms = 200;
        ok.remote.kcp.dup_max_bytes = 1166;
        ok.remote.kcp_punch_timeout_ms = 500;
        ok.remote
            .hosts
            .push(RemoteHostConfig::new("a", "a", 7890, 22));
        ok.remote.hosts[0].udp_host = "fd00::1".into();
        assert!(ok.validate().is_ok());
    }

    #[test]
    fn run_section_defaults_and_bounds() {
        let c = LoomConfig::default();
        assert_eq!(c.run.session, "jobs");
        assert_eq!(c.run.keep_days, 7);
        assert!(c.run.pool);
        assert!(c.validate().is_ok());

        let cfg: LoomConfig =
            toml::from_str("[run]\nsession = \"builds\"\nkeep_days = 1\n").unwrap();
        assert_eq!(cfg.run.session, "builds");
        assert_eq!(cfg.run.keep_days, 1);
        assert!(cfg.validate().is_ok());

        let cfg: LoomConfig = toml::from_str("[run]\nkeep_days = 30\n").unwrap();
        assert_eq!(cfg.run.session, "jobs");
        assert!(cfg.run.pool);
        let cfg: LoomConfig = toml::from_str("[run]\npool = false\n").unwrap();
        assert!(!cfg.run.pool);

        type Mutate = fn(&mut LoomConfig);
        let cases: &[(&str, Mutate)] = &[
            ("keep_days=0", |c| c.run.keep_days = 0),
            ("session empty", |c| c.run.session = String::new()),
            ("session upper", |c| c.run.session = "Jobs".into()),
            ("session space", |c| c.run.session = "my jobs".into()),
            ("session dash", |c| c.run.session = "-x".into()),
        ];
        for (label, mutate) in cases {
            assert_validation_rejects(label, *mutate);
        }
    }

    #[test]
    fn remote_host_repos_parse_and_default_empty() {
        let toml = "[[remote.hosts]]\nname = \"build\"\nhost = \"build\"\n\n\
                    [remote.hosts.repos.loomtty]\nrepo = \"G:/code/loomtty\"\n\
                    builds = \"D:/builds/loomtty\"\n\
                    env = { CARGO_TARGET_DIR = \"D:/builds/loomtty/target\" }\n\n\
                    [remote.hosts.repos.web]\nrepo = \"/src/web\"\nbuilds = \"/b/web\"\n\n\
                    [[remote.hosts]]\nname = \"mac\"\nhost = \"me@mac\"\n";
        let cfg: LoomConfig = toml::from_str(toml).unwrap();
        assert!(cfg.validate().is_ok());
        let build = &cfg.remote.hosts[0];
        assert_eq!(build.repos.len(), 2);
        let loomtty = &build.repos["loomtty"];
        assert_eq!(loomtty.repo, "G:/code/loomtty");
        assert_eq!(loomtty.builds, "D:/builds/loomtty");
        assert_eq!(
            loomtty.env.get("CARGO_TARGET_DIR").map(String::as_str),
            Some("D:/builds/loomtty/target")
        );
        assert!(build.repos["web"].env.is_empty());
        assert!(cfg.remote.hosts[1].repos.is_empty());

        // A repo entry needs both paths.
        let missing = "[[remote.hosts]]\nname = \"b\"\nhost = \"b\"\n\
                       [remote.hosts.repos.x]\nrepo = \"/src\"\n";
        assert!(toml::from_str::<LoomConfig>(missing).is_err());
    }

    #[test]
    fn remote_host_repo_validation_rejects_hostile_paths() {
        fn with_repo(repo: &str, builds: &str, env: &[(&str, &str)]) -> LoomConfig {
            let mut c = LoomConfig::default();
            let mut host = RemoteHostConfig::new("b", "b", 7890, 22);
            host.repos.insert(
                "proj".to_string(),
                RunRepoConfig {
                    repo: repo.to_string(),
                    builds: builds.to_string(),
                    env: env
                        .iter()
                        .map(|(k, v)| (k.to_string(), v.to_string()))
                        .collect(),
                },
            );
            c.remote.hosts.push(host);
            c
        }

        assert!(
            with_repo("/src/proj", "/b/proj", &[("K", "")])
                .validate()
                .is_ok()
        );
        assert!(
            with_repo(r"C:\src\proj dir", "D:/b", &[])
                .validate()
                .is_ok(),
            "spaces and backslashes are fine"
        );
        assert!(
            with_repo(r"\\server\share\proj", "c:/b", &[])
                .validate()
                .is_ok(),
            "UNC paths and lower-case drives are absolute"
        );
        for (repo, builds) in [
            ("", "/b"),
            ("/src", ""),
            ("-c", "/b"),
            ("/src", "--upload-pack=x"),
            ("/src\n/x", "/b"),
            ("/src", "/b\r"),
            ("/src\0", "/b"),
            ("/it's", "/b"),
            ("/src", "/b'; rm -rf ~; '"),
            ("~/src/proj", "/b"),
            ("src/proj", "/b"),
            ("/src", "builds"),
            ("C:", "/b"),
            ("C:proj", "/b"),
        ] {
            assert!(
                with_repo(repo, builds, &[]).validate().is_err(),
                "repo={repo:?} builds={builds:?} accepted"
            );
        }
        for env in [
            &[("", "v")][..],
            &[("A=B", "v")],
            &[("A\0", "v")],
            &[("A", "v\0")],
        ] {
            assert!(
                with_repo("/src", "/b", env).validate().is_err(),
                "env {env:?} accepted"
            );
        }
    }
}
