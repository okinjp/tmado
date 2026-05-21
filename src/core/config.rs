use serde::{Deserialize, Serialize};
use std::path::PathBuf;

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
    #[serde(default = "default_preview_max_size")]
    pub preview_max_size: u64,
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
fn default_preview_debounce_ms() -> u64 { 50 }

fn default_theme_color() -> String { "Yellow".to_string() }
fn default_show_hidden() -> bool { false }
fn default_show_dotdot() -> bool { true }
fn default_show_current() -> bool { true }
fn default_duplicate_preview() -> bool { true }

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
            preview_max_size: 1_048_576,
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
        }
    }
}

impl Config {
    pub fn load(path: Option<PathBuf>) -> Self {
        if let Some(config_path) = path {
            if let Ok(content) = std::fs::read_to_string(config_path) {
                if let Ok(config) = toml::from_str(&content) {
                    return config;
                }
            }
        }
        
        let local_path = PathBuf::from("dd4x.toml");
        if let Ok(content) = std::fs::read_to_string(local_path) {
            if let Ok(config) = toml::from_str(&content) {
                return config;
            }
        }
        
        Self::default()
    }
}
