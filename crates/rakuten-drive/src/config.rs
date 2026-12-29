//! Layered on-disk configuration and fixed XDG/platform paths shared by the CLI,
//! MCP server, and desktop UI.
//!
//! Resolution precedence for the default download directory (`Config::target_dir`):
//!   1. Explicit CLI flag (`--out <DIR>`) or per-call MCP `out_dir`
//!   2. User config (`<config_dir>/rakuten-rs/config.toml`)
//!   3. Per-user declarative layer (`<config_dir>/rakuten-rs/defaults.toml`, e.g. home-manager)
//!   4. Per-machine declarative layer (`/etc/rakuten-rs/config.toml`, e.g. NixOS)
//!   5. Caller fallback (`.` for CLI/MCP, `~/Downloads` for GUI)
//!
//! Declarative layers are read alongside the user's file and never serialized back into it,
//! so a declarative default never becomes stale in user state when a system generation changes.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum ConfigError {
    #[error("storage error: {0}")]
    Storage(String),
    #[error("invalid config format: {0}")]
    Format(String),
}

pub type Result<T> = std::result::Result<T, ConfigError>;

/// Platform-standard config and state locations for `rakuten-rs`.
#[derive(Debug, Clone)]
pub struct Paths {
    pub config_dir: PathBuf,
    pub state_dir: PathBuf,
    /// User-owned config file (`<config_dir>/rakuten-rs/config.toml`).
    pub config_file: PathBuf,
    /// Per-user declarative layer (`<config_dir>/rakuten-rs/defaults.toml`),
    /// owned by an installer such as home-manager and never written by the app.
    pub defaults_file: PathBuf,
    /// Per-machine declarative layer (`/etc/rakuten-rs/config.toml` on Unix,
    /// `%PROGRAMDATA%\rakuten-rs\config.toml` on Windows).
    pub system_config_file: PathBuf,
}

impl Paths {
    /// Resolve XDG / OS-standard locations once.
    pub fn resolve() -> Result<Self> {
        let config_dir = dirs::config_dir()
            .map(|d| d.join("rakuten-rs"))
            .ok_or_else(|| ConfigError::Storage("no config directory".to_string()))?;
        let state_dir = dirs::state_dir()
            .map(|d| d.join("rakuten-rs"))
            .unwrap_or_else(|| config_dir.join("state"));
        Ok(Self {
            config_file: config_dir.join("config.toml"),
            defaults_file: config_dir.join("defaults.toml"),
            system_config_file: system_config_path(),
            config_dir,
            state_dir,
        })
    }

    pub fn create_all(&self) -> Result<()> {
        for dir in [&self.config_dir, &self.state_dir] {
            std::fs::create_dir_all(dir)
                .map_err(|e| ConfigError::Storage(format!("{}: {e}", dir.display())))?;
        }
        Ok(())
    }
}

fn system_config_path() -> PathBuf {
    #[cfg(windows)]
    {
        std::env::var("PROGRAMDATA")
            .map(PathBuf::from)
            .map(|d| d.join("rakuten-rs").join("config.toml"))
            .unwrap_or_else(|_| PathBuf::from(r"C:\ProgramData\rakuten-rs\config.toml"))
    }
    #[cfg(not(windows))]
    {
        PathBuf::from("/etc/rakuten-rs/config.toml")
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Defaults {
    /// Default output directory when `--out` is omitted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_dir: Option<PathBuf>,
}

/// Declarative installer layers (`defaults.toml` and `/etc/rakuten-rs/config.toml`).
/// `deny_unknown_fields` ensures generated files cannot drift silently from the schema.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Declarative {
    #[serde(default)]
    pub defaults: DeclarativeDefaults,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DeclarativeDefaults {
    #[serde(default)]
    pub target_dir: Option<PathBuf>,
}

impl Declarative {
    fn load(paths: &Paths) -> Result<Self> {
        let user = Self::read_one(&paths.defaults_file)?;
        let machine = Self::read_one(&paths.system_config_file)?;
        Ok(user.filled_from(machine))
    }

    fn read_one(file: &Path) -> Result<Self> {
        match std::fs::read_to_string(file) {
            Ok(text) => toml::from_str(&text)
                .map_err(|e| ConfigError::Format(format!("{}: {e}", file.display()))),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(ConfigError::Storage(format!("{}: {e}", file.display()))),
        }
    }

    fn filled_from(mut self, lower: Self) -> Self {
        self.defaults.target_dir = self.defaults.target_dir.or(lower.defaults.target_dir);
        self
    }

    pub fn target_dir(&self) -> Option<PathBuf> {
        self.defaults.target_dir.clone()
    }
}

/// Effective configuration loaded from user `config.toml` + declarative layers.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Config {
    #[serde(default)]
    pub defaults: Defaults,
    /// Declarative layers read alongside `config.toml`; never written back by `save`.
    #[serde(skip, default)]
    pub declarative: Declarative,
}

impl Config {
    /// Load from standard platform paths.
    pub fn load() -> Result<Self> {
        let paths = Paths::resolve()?;
        Self::load_from(&paths)
    }

    /// Load from explicit paths (used by tests and callers with custom roots).
    pub fn load_from(paths: &Paths) -> Result<Self> {
        let mut cfg = match std::fs::read_to_string(&paths.config_file) {
            Ok(text) => toml::from_str::<Config>(&text).map_err(|e| {
                ConfigError::Format(format!("{}: {e}", paths.config_file.display()))
            })?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Config::default(),
            Err(e) => {
                return Err(ConfigError::Storage(format!(
                    "{}: {e}",
                    paths.config_file.display()
                )));
            }
        };
        cfg.declarative = Declarative::load(paths)?;
        Ok(cfg)
    }

    /// Save the user-owned layer to `paths.config_file` (never includes `declarative`).
    pub fn save_to(&self, paths: &Paths) -> Result<()> {
        if let Some(parent) = paths.config_file.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| ConfigError::Storage(format!("{}: {e}", parent.display())))?;
        }
        let text = toml::to_string_pretty(self)
            .map_err(|e| ConfigError::Format(format!("serialize config: {e}")))?;
        std::fs::write(&paths.config_file, text)
            .map_err(|e| ConfigError::Storage(format!("{}: {e}", paths.config_file.display())))
    }

    /// Effective default download directory: user `config.toml` beats declarative layers.
    pub fn target_dir(&self) -> Option<PathBuf> {
        self.defaults
            .target_dir
            .clone()
            .or_else(|| self.declarative.target_dir())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_paths(dir: &Path) -> Paths {
        Paths {
            config_dir: dir.to_path_buf(),
            state_dir: dir.join("state"),
            config_file: dir.join("config.toml"),
            defaults_file: dir.join("defaults.toml"),
            system_config_file: dir.join("system.toml"),
        }
    }

    #[test]
    fn missing_files_produce_empty_config() {
        let tmp = tempfile::tempdir().unwrap();
        let cfg = Config::load_from(&test_paths(tmp.path())).unwrap();
        assert_eq!(cfg.target_dir(), None);
    }

    #[test]
    fn precedence_user_beats_defaults_beats_system() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = test_paths(tmp.path());

        std::fs::write(
            &paths.system_config_file,
            "[defaults]\ntarget_dir = \"/srv/system\"\n",
        )
        .unwrap();
        assert_eq!(
            Config::load_from(&paths).unwrap().target_dir(),
            Some(PathBuf::from("/srv/system"))
        );

        std::fs::write(
            &paths.defaults_file,
            "[defaults]\ntarget_dir = \"/srv/home-manager\"\n",
        )
        .unwrap();
        assert_eq!(
            Config::load_from(&paths).unwrap().target_dir(),
            Some(PathBuf::from("/srv/home-manager"))
        );

        std::fs::write(
            &paths.config_file,
            "[defaults]\ntarget_dir = \"/srv/user\"\n",
        )
        .unwrap();
        assert_eq!(
            Config::load_from(&paths).unwrap().target_dir(),
            Some(PathBuf::from("/srv/user"))
        );
    }

    #[test]
    fn save_does_not_persist_declarative_layer() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = test_paths(tmp.path());
        std::fs::write(
            &paths.system_config_file,
            "[defaults]\ntarget_dir = \"/srv/system\"\n",
        )
        .unwrap();

        let cfg = Config::load_from(&paths).unwrap();
        assert_eq!(cfg.target_dir(), Some(PathBuf::from("/srv/system")));
        cfg.save_to(&paths).unwrap();

        let written = std::fs::read_to_string(&paths.config_file).unwrap();
        assert!(!written.contains("/srv/system"));
    }

    #[test]
    fn declarative_rejects_unknown_fields() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = test_paths(tmp.path());
        std::fs::write(&paths.defaults_file, "[defaults]\nunknown = \"x\"\n").unwrap();
        let err = Config::load_from(&paths).unwrap_err();
        assert!(matches!(err, ConfigError::Format(_)));
    }
}
