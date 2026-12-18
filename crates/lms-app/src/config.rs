//! Loading, migrating and atomically saving `config.toml`.
//!
//! Pure helpers take the environment as parameters so tests never mutate the
//! process environment. All file I/O here runs on a worker thread or once at
//! startup, never from `App::ui`.

use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use lms_canvas::ThemeId;
use lms_types::config::{AppConfig, CONFIG_VERSION};

/// Fallback vault used when neither the env nor the config points at one.
pub const DEFAULT_VAULT: &str = r"C:\dev\test-vault";

/// Where the config file was found (and will be written back).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigSource {
    pub path: PathBuf,
    /// `config.toml` sits next to the executable.
    pub portable: bool,
}

/// Result of reading the configuration file.
#[derive(Debug)]
pub struct Loaded {
    pub config: AppConfig,
    pub source: Option<ConfigSource>,
    pub warning: Option<String>,
}

/// Pick the config path by priority: env → portable → appdata → xdg → home.
pub fn pick_config_path(
    env_override: Option<&OsStr>,
    exe_dir: Option<&Path>,
    appdata: Option<&OsStr>,
    xdg_config: Option<&OsStr>,
    home: Option<&OsStr>,
) -> Option<ConfigSource> {
    if let Some(raw) = env_override.filter(|value| !value.is_empty()) {
        return Some(ConfigSource {
            path: PathBuf::from(raw),
            portable: false,
        });
    }
    if let Some(dir) = exe_dir {
        let path = dir.join("config.toml");
        if path.is_file() {
            return Some(ConfigSource {
                path,
                portable: true,
            });
        }
    }
    if let Some(appdata) = appdata.filter(|value| !value.is_empty()) {
        return Some(ConfigSource {
            path: PathBuf::from(appdata)
                .join("low-multi-space")
                .join("config.toml"),
            portable: false,
        });
    }
    if let Some(xdg) = xdg_config.filter(|value| !value.is_empty()) {
        return Some(ConfigSource {
            path: PathBuf::from(xdg)
                .join("low-multi-space")
                .join("config.toml"),
            portable: false,
        });
    }
    home.filter(|value| !value.is_empty())
        .map(|home| ConfigSource {
            path: PathBuf::from(home)
                .join(".config")
                .join("low-multi-space")
                .join("config.toml"),
            portable: false,
        })
}

/// Read the config. Missing files are not an error; broken ones are preserved
/// as `config.toml.invalid` and replaced by defaults in memory.
pub fn load(source: Option<&ConfigSource>) -> Loaded {
    let Some(source) = source else {
        return Loaded {
            config: AppConfig::default(),
            source: None,
            warning: None,
        };
    };
    let path = &source.path;
    let text = match fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Loaded {
                config: AppConfig::default(),
                source: Some(source.clone()),
                warning: None,
            };
        }
        Err(error) => {
            // Do not keep a source we cannot read: a later save must not
            // overwrite a file we failed to understand.
            return Loaded {
                config: AppConfig::default(),
                source: None,
                warning: Some(format!("не удалось прочитать {}: {error}", path.display())),
            };
        }
    };
    let text = text.trim_start_matches('\u{feff}');
    match toml::from_str::<AppConfig>(text) {
        Ok(config) if config.version <= CONFIG_VERSION => Loaded {
            config,
            source: Some(source.clone()),
            warning: None,
        },
        Ok(config) => reject(
            source,
            format!(
                "config.toml: версия {} новее поддерживаемой {}",
                config.version, CONFIG_VERSION
            ),
        ),
        Err(error) => reject(source, format!("config.toml повреждён: {error}")),
    }
}

/// Load from the real environment and the current executable location.
pub fn load_from_env() -> Loaded {
    let env_override: Option<OsString> = std::env::var_os("LMS_CONFIG");
    let appdata = std::env::var_os("APPDATA");
    let xdg = std::env::var_os("XDG_CONFIG_HOME");
    let home = std::env::var_os("HOME");
    let exe_dir = std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(Path::to_path_buf));
    let source = pick_config_path(
        env_override.as_deref(),
        exe_dir.as_deref(),
        appdata.as_deref(),
        xdg.as_deref(),
        home.as_deref(),
    );
    load(source.as_ref())
}

/// Serialize and replace the config atomically (same directory, fsync, rename).
pub fn save_atomic(path: &Path, config: &AppConfig) -> Result<(), String> {
    static SAVE_SEQ: AtomicU64 = AtomicU64::new(0);

    let mut text = toml::to_string_pretty(config)
        .map_err(|error| format!("config.toml serialize: {error}"))?;
    if !text.ends_with('\n') {
        text.push('\n');
    }

    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)
                .map_err(|error| format!("создать {}: {error}", parent.display()))?;
        }
    }

    let file_name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "config.toml".to_owned());
    let sequence = SAVE_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = path.with_file_name(format!(
        ".{file_name}.{}.{sequence}.tmp",
        std::process::id()
    ));

    let write_result = (|| -> std::io::Result<()> {
        let mut file = fs::File::create(&tmp)?;
        file.write_all(text.as_bytes())?;
        file.flush()?;
        file.sync_all()?;
        Ok(())
    })();
    if let Err(error) = write_result {
        let _ = fs::remove_file(&tmp);
        return Err(format!("записать {}: {error}", tmp.display()));
    }

    if let Err(rename_error) = fs::rename(&tmp, path) {
        // Windows cannot replace an open file; mirror Vault::write_atomic.
        let fallback = fs::remove_file(path).and_then(|()| fs::rename(&tmp, path));
        if let Err(error) = fallback {
            let _ = fs::remove_file(&tmp);
            return Err(format!(
                "заменить {}: {rename_error}; повтор: {error}",
                path.display()
            ));
        }
    }
    Ok(())
}

fn reject(source: &ConfigSource, reason: String) -> Loaded {
    let mut invalid = source.path.clone();
    invalid.set_extension("toml.invalid");
    let note = if invalid.exists() {
        let _ = fs::remove_file(&invalid);
        fs::rename(&source.path, &invalid)
    } else {
        fs::rename(&source.path, &invalid)
    };
    let warning = match note {
        Ok(()) => format!("{reason}; файл сохранён как {}", invalid.display()),
        Err(error) => format!("{reason}; переименовать не удалось: {error}"),
    };
    Loaded {
        config: AppConfig::default(),
        source: Some(source.clone()),
        warning: Some(warning),
    }
}

/// Theme priority: `LMS_THEME` → config → legacy `theme.txt` → default.
pub fn pick_theme(env: Option<&str>, config: Option<&str>, legacy: Option<&str>) -> ThemeId {
    env.and_then(|value| ThemeId::from_id(value.trim()))
        .or_else(|| config.and_then(|value| ThemeId::from_id(value.trim())))
        .or_else(|| legacy.and_then(|value| ThemeId::from_id(value.trim())))
        .unwrap_or_default()
}

/// Resolved vault root plus the config path that was skipped because it is gone.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VaultRoot {
    pub path: PathBuf,
    pub missing: Option<PathBuf>,
}

/// Vault priority: env → existing config root → default → current directory.
pub fn pick_vault_root(
    env: Option<&OsStr>,
    config_root: Option<&Path>,
    config_is_dir: bool,
    fallback: &Path,
    fallback_is_dir: bool,
    cwd: &Path,
) -> VaultRoot {
    if let Some(raw) = env.filter(|value| !value.is_empty()) {
        return VaultRoot {
            path: PathBuf::from(raw),
            missing: None,
        };
    }
    let mut missing = None;
    if let Some(root) = config_root {
        if config_is_dir {
            return VaultRoot {
                path: root.to_path_buf(),
                missing: None,
            };
        }
        missing = Some(root.to_path_buf());
    }
    if fallback_is_dir {
        return VaultRoot {
            path: fallback.to_path_buf(),
            missing,
        };
    }
    VaultRoot {
        path: cwd.to_path_buf(),
        missing,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn source(path: PathBuf) -> ConfigSource {
        ConfigSource {
            path,
            portable: false,
        }
    }

    #[test]
    fn config_path_order() {
        let temp = tempfile::tempdir().expect("tempdir");
        let exe_dir = temp.path().join("app");
        fs::create_dir_all(&exe_dir).expect("exe dir");
        let portable = exe_dir.join("config.toml");
        fs::write(&portable, "").expect("portable");

        // Env override wins even when portable exists.
        let picked = pick_config_path(
            Some(OsStr::new("D:/custom/lms.toml")),
            Some(&exe_dir),
            Some(OsStr::new("C:/AppData")),
            Some(OsStr::new("C:/xdg")),
            Some(OsStr::new("C:/home")),
        )
        .expect("env source");
        assert_eq!(picked.path, PathBuf::from("D:/custom/lms.toml"));
        assert!(!picked.portable);

        // Portable config next to the exe.
        let picked = pick_config_path(
            None,
            Some(&exe_dir),
            Some(OsStr::new("C:/AppData")),
            Some(OsStr::new("C:/xdg")),
            Some(OsStr::new("C:/home")),
        )
        .expect("portable");
        assert_eq!(picked.path, portable);
        assert!(picked.portable);

        // Appdata when there is no portable file.
        let picked = pick_config_path(
            None,
            Some(temp.path()),
            Some(OsStr::new("C:/AppData")),
            Some(OsStr::new("C:/xdg")),
            Some(OsStr::new("C:/home")),
        )
        .expect("appdata");
        assert_eq!(
            picked.path,
            PathBuf::from("C:/AppData/low-multi-space/config.toml")
        );
        assert!(!picked.portable);

        // XDG when APPDATA is absent.
        let picked = pick_config_path(
            None,
            None,
            None,
            Some(OsStr::new("C:/xdg")),
            Some(OsStr::new("C:/home")),
        )
        .expect("xdg");
        assert_eq!(
            picked.path,
            PathBuf::from("C:/xdg/low-multi-space/config.toml")
        );

        // Home fallback.
        let picked =
            pick_config_path(None, None, None, None, Some(OsStr::new("C:/home"))).expect("home");
        assert_eq!(
            picked.path,
            PathBuf::from("C:/home/.config/low-multi-space/config.toml")
        );

        // Nothing to pick.
        assert!(pick_config_path(None, None, Some(OsStr::new("")), None, None).is_none());
    }

    #[test]
    fn missing_file_is_not_an_error() {
        let temp = tempfile::tempdir().expect("tempdir");
        let source = source(temp.path().join("config.toml"));
        let loaded = load(Some(&source));
        assert_eq!(loaded.config, AppConfig::default());
        assert!(loaded.warning.is_none());
        assert_eq!(loaded.source, Some(source));
    }

    #[test]
    fn invalid_file_is_renamed_and_reported() {
        let temp = tempfile::tempdir().expect("tempdir");
        let path = temp.path().join("config.toml");
        fs::write(&path, "this is not toml = [").expect("write broken");
        let source = source(path.clone());
        let loaded = load(Some(&source));
        assert_eq!(loaded.config, AppConfig::default());
        let warning = loaded.warning.expect("warning");
        assert!(warning.contains("повреждён"), "{warning}");
        let invalid = path.with_extension("toml.invalid");
        assert!(invalid.is_file(), "invalid file must be preserved");
        assert!(!path.exists(), "broken file must be moved away");
        assert_eq!(loaded.source, Some(source), "defaults can be written back");
    }

    #[test]
    fn future_version_is_rejected() {
        let temp = tempfile::tempdir().expect("tempdir");
        let path = temp.path().join("config.toml");
        fs::write(&path, format!("version = {}\n", CONFIG_VERSION + 1)).expect("write");
        let loaded = load(Some(&source(path.clone())));
        assert_eq!(loaded.config, AppConfig::default());
        assert!(
            loaded
                .warning
                .as_deref()
                .is_some_and(|warning| warning.contains("новее"))
        );
        assert!(path.with_extension("toml.invalid").is_file());
    }

    #[test]
    fn empty_and_partial_files_yield_defaults() {
        let temp = tempfile::tempdir().expect("tempdir");
        let path = temp.path().join("config.toml");

        fs::write(&path, "").expect("empty");
        let loaded = load(Some(&source(path.clone())));
        assert_eq!(loaded.config, AppConfig::default());
        assert!(loaded.warning.is_none());

        fs::write(
            &path,
            "onboarding_completed = true\n[ui]\ntheme = \"linen\"\n",
        )
        .expect("partial");
        let loaded = load(Some(&source(path.clone())));
        assert!(loaded.config.onboarding_completed);
        assert_eq!(loaded.config.version, CONFIG_VERSION);
        assert_eq!(loaded.config.ui.theme.as_deref(), Some("linen"));
        assert_eq!(loaded.config.sync.udp_port, 44555);
        assert_eq!(loaded.config.sync.tcp_port, 44556);
        assert!(loaded.config.profile.node_id.is_none());
    }

    #[test]
    fn save_is_atomic_and_round_trips() {
        let temp = tempfile::tempdir().expect("tempdir");
        let path = temp.path().join("nested").join("config.toml");
        let mut config = AppConfig::default();
        config.ui.theme = Some("bronze".to_owned());
        config.vault.root = Some(PathBuf::from("C:/vaults/work"));
        config.sync.udp_port = 45000;
        save_atomic(&path, &config).expect("save");
        assert!(path.is_file());

        let loaded = load(Some(&source(path.clone())));
        assert_eq!(loaded.config, config);
        assert!(loaded.warning.is_none());

        let names: Vec<String> = fs::read_dir(path.parent().expect("parent"))
            .expect("read dir")
            .filter_map(Result::ok)
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, vec!["config.toml".to_owned()], "no temp files");

        let text = fs::read_to_string(&path).expect("text");
        assert!(!text.contains("api_key"), "secrets stay out of the file");
    }

    #[test]
    fn theme_priority() {
        // Env wins over everything.
        assert_eq!(
            pick_theme(Some("linen"), Some("bronze"), Some("willow")),
            ThemeId::Linen
        );
        // Invalid env falls through to the config.
        assert_eq!(
            pick_theme(Some("nope"), Some("bronze"), Some("willow")),
            ThemeId::Bronze
        );
        // Invalid config falls through to the legacy file.
        assert_eq!(
            pick_theme(None, Some("nope"), Some("willow")),
            ThemeId::Willow
        );
        // Legacy with whitespace.
        assert_eq!(pick_theme(None, None, Some("  indigo \n")), ThemeId::Indigo);
        // Nothing set: default.
        assert_eq!(pick_theme(None, None, None), ThemeId::default());
    }

    #[test]
    fn vault_root_priority() {
        let cwd = Path::new("C:/cwd");
        let fallback = Path::new("C:/dev/test-vault");
        let config = Path::new("C:/vaults/config");

        // Env wins.
        let choice = pick_vault_root(
            Some(OsStr::new("C:/vaults/env")),
            Some(config),
            true,
            fallback,
            true,
            cwd,
        );
        assert_eq!(choice.path, PathBuf::from("C:/vaults/env"));
        assert!(choice.missing.is_none());

        // Existing config root.
        let choice = pick_vault_root(None, Some(config), true, fallback, true, cwd);
        assert_eq!(choice.path, PathBuf::from("C:/vaults/config"));
        assert!(choice.missing.is_none());

        // Config root is gone: fall back and remember it for the status line.
        let choice = pick_vault_root(None, Some(config), false, fallback, true, cwd);
        assert_eq!(choice.path, PathBuf::from("C:/dev/test-vault"));
        assert_eq!(choice.missing, Some(PathBuf::from("C:/vaults/config")));

        // Nothing exists: current directory, still reporting the missing root.
        let choice = pick_vault_root(None, Some(config), false, fallback, false, cwd);
        assert_eq!(choice.path, PathBuf::from("C:/cwd"));
        assert_eq!(choice.missing, Some(PathBuf::from("C:/vaults/config")));

        // No config root at all.
        let choice = pick_vault_root(None, None, false, fallback, false, cwd);
        assert_eq!(choice.path, PathBuf::from("C:/cwd"));
        assert!(choice.missing.is_none());
    }
}
