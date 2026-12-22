use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

#[derive(Debug, Serialize, Deserialize, Clone, Copy, PartialEq, Default)]
pub enum ImageScaleMode {
    #[default]
    FitAll,
    FitWidth,
    FitHeight,
    ActualSize,
}

#[derive(Debug, Serialize, Deserialize, Clone, Copy, PartialEq, Default)]
pub enum ImageBackground {
    None,
    Gray,
    #[default]
    Checkerboard,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct Config {
    #[serde(default = "default_confirm_quit")]
    pub confirm_quit: bool,
    #[serde(default = "default_reverse_scroll")]
    pub reverse_scroll: bool,
    /// Legacy top-level preview size setting. Prefer `[preview] max_size`.
    #[serde(default)]
    pub preview_max_size: Option<u64>,
    #[serde(default)]
    pub preview: PreviewConfig,
    #[serde(default = "default_preview_debounce_ms")]
    pub preview_debounce_ms: u64,
    #[serde(default = "default_theme_color")]
    pub theme_color: String,
    #[serde(default = "default_show_hidden")]
    pub show_hidden: bool,
    #[serde(default = "default_show_dotdot")]
    pub show_dotdot: bool,
    #[serde(default = "default_show_current")]
    pub show_current: bool,
    #[serde(default = "default_duplicate_preview")]
    pub duplicate_preview: bool,
    #[serde(default)]
    pub image_scale_mode: ImageScaleMode,
    #[serde(default)]
    pub image_background: ImageBackground,
    #[serde(default)]
    pub editor_command: Option<String>,
    #[serde(default)]
    pub storage: StorageConfig,
    #[serde(default = "default_actions")]
    pub actions: Vec<ActionConfig>,
    #[serde(default)]
    pub tasks: TaskConfig,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct PreviewConfig {
    #[serde(default = "default_preview_max_size")]
    pub max_size: u64,
    #[serde(default = "default_preview_protocol")]
    pub protocol: String,
}

impl Default for PreviewConfig {
    fn default() -> Self {
        Self {
            max_size: default_preview_max_size(),
            protocol: default_preview_protocol(),
        }
    }
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct TaskConfig {
    #[serde(default = "default_max_concurrent")]
    pub max_concurrent: usize,
    #[serde(default = "default_max_terminals")]
    pub max_terminals: usize,
    #[serde(default = "default_history_limit")]
    pub history_limit: usize,
    #[serde(default = "default_deduplicate")]
    pub deduplicate: bool,
}

impl Default for TaskConfig {
    fn default() -> Self {
        Self {
            max_concurrent: default_max_concurrent(),
            max_terminals: default_max_terminals(),
            history_limit: default_history_limit(),
            deduplicate: default_deduplicate(),
        }
    }
}

#[derive(Debug, Serialize, Deserialize, Clone, Default)]
pub struct StorageConfig {
    #[serde(default)]
    pub local: LocalConfig,
    #[serde(default)]
    pub onedrive: OneDriveConfig,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct LocalConfig {
    #[serde(default = "default_local_path")]
    pub default_path: PathBuf,
}

impl Default for LocalConfig {
    fn default() -> Self {
        Self { default_path: default_local_path() }
    }
}

fn default_local_path() -> PathBuf { PathBuf::from(".") }

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct OneDriveConfig {
    #[serde(default = "default_onedrive_client_id")]
    pub client_id: String,
    #[serde(default = "default_onedrive_tenant_id")]
    pub tenant_id: String,
    #[serde(default = "default_onedrive_redirect_uri")]
    pub redirect_uri: String,
}

impl Default for OneDriveConfig {
    fn default() -> Self {
        Self {
            client_id: default_onedrive_client_id(),
            tenant_id: default_onedrive_tenant_id(),
            redirect_uri: default_onedrive_redirect_uri(),
        }
    }
}

fn default_onedrive_client_id() -> String { "common".to_string() } // Placeholder
fn default_onedrive_tenant_id() -> String { "common".to_string() }
fn default_onedrive_redirect_uri() -> String { "http://localhost:8080".to_string() }

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct ActionConfig {
    pub name: String,
    pub command: String,
    pub shortcut: Option<char>,
    #[serde(default = "default_action_confirm")]
    pub confirm: bool,
    #[serde(default = "default_bulk_support")]
    pub bulk: bool,
    #[serde(default = "default_separator")]
    pub separator: String,
}

fn default_action_confirm() -> bool { false }
fn default_bulk_support() -> bool { true }
fn default_separator() -> String { " ".to_string() }

fn default_confirm_quit() -> bool { true }
fn default_reverse_scroll() -> bool { false }
fn default_preview_max_size() -> u64 { 1_048_576 } // 1MB
fn default_preview_protocol() -> String { "auto".to_string() }
fn default_preview_debounce_ms() -> u64 { 50 }
fn default_theme_color() -> String { "Yellow".to_string() }
fn default_show_hidden() -> bool { false }
fn default_show_dotdot() -> bool { true }
fn default_show_current() -> bool { true }
fn default_duplicate_preview() -> bool { true }
fn default_max_concurrent() -> usize { 2 }
fn default_max_terminals() -> usize { 4 }
fn default_history_limit() -> usize { 100 }
fn default_deduplicate() -> bool { true }

fn default_actions() -> Vec<ActionConfig> {
    vec![
        ActionConfig { name: "Copy (cp)".to_string(), command: "cp -r {0} {1:destination}".to_string(), shortcut: Some('c'), confirm: true, bulk: true, separator: " ".to_string() },
        ActionConfig { name: "Move (mv)".to_string(), command: "mv {0} {1:destination}".to_string(), shortcut: Some('m'), confirm: true, bulk: true, separator: " ".to_string() },
        ActionConfig { name: "Remove (rm)".to_string(), command: "rm -rf {0}".to_string(), shortcut: Some('x'), confirm: true, bulk: true, separator: " ".to_string() },
        ActionConfig { name: "Chmod".to_string(), command: "chmod {1:mode} {0}".to_string(), shortcut: None, confirm: true, bulk: true, separator: " ".to_string() },
        ActionConfig { name: "Chown".to_string(), command: "chown {1:owner} {0}".to_string(), shortcut: None, confirm: true, bulk: true, separator: " ".to_string() },
    ]
}

impl Default for Config {
    fn default() -> Self {
        Self {
            confirm_quit: true,
            reverse_scroll: false,
            preview_max_size: None,
            preview: PreviewConfig::default(),
            preview_debounce_ms: 50,
            theme_color: "Yellow".to_string(),
            show_hidden: false,
            show_dotdot: true,
            show_current: true,
            duplicate_preview: true,
            image_scale_mode: ImageScaleMode::default(),
            image_background: ImageBackground::default(),
            editor_command: None,
            storage: StorageConfig::default(),
            actions: default_actions(),
            tasks: TaskConfig::default(),
        }
    }
}

impl Config {
    pub fn load(path: Option<PathBuf>) -> Self {
        Self::load_with_user_path(path, Self::user_config_path())
    }

    fn load_with_user_path(path: Option<PathBuf>, user_path: Option<PathBuf>) -> Self {
        if let Some(config_path) = path {
            if let Some(config) = Self::read_config_file(&config_path) {
                return config;
            }
        }

        // Project-local configuration overrides the user-wide configuration.
        let candidates = [
            Some(PathBuf::from("dd4x.toml")),
            user_path,
        ];
        for candidate in candidates.into_iter().flatten() {
            if candidate.as_os_str().is_empty() {
                continue;
            }
            if let Some(config) = Self::read_config_file(&candidate) {
                return config;
            }
        }

        Self::default()
    }

    fn read_config_file(path: &Path) -> Option<Self> {
        let content = match std::fs::read_to_string(path) {
            Ok(content) => content,
            Err(_) => return None,
        };
        match toml::from_str(&content) {
            Ok(config) => Some(config),
            Err(error) => {
                log::warn!("Failed to parse config {:?}: {}", path, error);
                None
            }
        }
    }

    /// Returns the user-wide config path:
    /// `$XDG_CONFIG_HOME/dd4x/config.toml`, or `~/.config/dd4x/config.toml`.
    pub fn user_config_path() -> Option<PathBuf> {
        Self::user_config_path_from(
            std::env::var("XDG_CONFIG_HOME").ok().as_deref(),
            std::env::var("HOME").ok().as_deref(),
        )
    }

    fn user_config_path_from(xdg_config_home: Option<&str>, home: Option<&str>) -> Option<PathBuf> {
        if let Some(xdg) = xdg_config_home.filter(|s| !s.is_empty()) {
            return Some(PathBuf::from(xdg).join("dd4x").join("config.toml"));
        }
        if let Some(home) = home.filter(|s| !s.is_empty()) {
            return Some(
                PathBuf::from(home)
                    .join(".config")
                    .join("dd4x")
                    .join("config.toml"),
            );
        }
        None
    }

    pub fn effective_preview_max_size(&self) -> u64 {
        self.preview_max_size.unwrap_or(self.preview.max_size)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_preview_config_defaults_and_override() {
        let config = Config::default();
        assert_eq!(config.preview.max_size, 1_048_576);
        assert_eq!(config.preview.protocol, "auto");
        assert_eq!(config.effective_preview_max_size(), 1_048_576);

        let config: Config = toml::from_str(
            r#"
            [preview]
            max_size = 2048
            protocol = "halfblocks"
            "#,
        )
        .unwrap();
        assert_eq!(config.preview.max_size, 2048);
        assert_eq!(config.preview.protocol, "halfblocks");
        assert_eq!(config.effective_preview_max_size(), 2048);

        let legacy: Config = toml::from_str("preview_max_size = 4096\n").unwrap();
        assert_eq!(legacy.effective_preview_max_size(), 4096);
    }

    #[test]
    fn test_task_config_defaults() {
        let config = Config::default();
        assert_eq!(config.tasks.max_concurrent, 2);
        assert_eq!(config.tasks.max_terminals, 4);
        assert_eq!(config.tasks.history_limit, 100);
        assert!(config.tasks.deduplicate);
    }

    #[test]
    fn test_task_config_parse_override() {
        let config: Config = toml::from_str(
            r#"
            [tasks]
            max_concurrent = 3
            max_terminals = 6
            history_limit = 20
            deduplicate = false
            "#,
        )
        .unwrap();
        assert_eq!(config.tasks.max_concurrent, 3);
        assert_eq!(config.tasks.max_terminals, 6);
        assert_eq!(config.tasks.history_limit, 20);
        assert!(!config.tasks.deduplicate);
    }

    #[test]
    fn test_user_config_path_prefers_xdg() {
        let path = Config::user_config_path_from(Some("/tmp/xdg"), Some("/home/user"));
        assert_eq!(path, Some(PathBuf::from("/tmp/xdg/dd4x/config.toml")));
        let path = Config::user_config_path_from(None, Some("/home/user"));
        assert_eq!(path, Some(PathBuf::from("/home/user/.config/dd4x/config.toml")));
        assert_eq!(Config::user_config_path_from(Some(""), Some("")), None);
    }

    #[test]
    fn test_load_user_config_fallback() {
        let dir = tempfile::tempdir().unwrap();
        let xdg = dir.path().join("xdg");
        std::fs::create_dir_all(xdg.join("dd4x")).unwrap();
        let user_config = xdg.join("dd4x").join("config.toml");
        std::fs::write(&user_config, "[tasks]\nmax_terminals = 7\n").unwrap();
        let config = Config::load_with_user_path(None, Some(user_config));
        assert_eq!(config.tasks.max_terminals, 7);
        assert_eq!(config.tasks.max_concurrent, 2);
    }

    #[test]
    fn test_read_config_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, "[tasks]\nmax_concurrent = 5\n").unwrap();
        let config = Config::read_config_file(&path).unwrap();
        assert_eq!(config.tasks.max_concurrent, 5);
        assert_eq!(config.tasks.max_terminals, 4);
        assert!(Config::read_config_file(&dir.path().join("missing.toml")).is_none());
    }
}
