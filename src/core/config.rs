use super::previewer::{ExternalPreviewConfig, PreviewerConfig};
use super::{BackendKind, BackendOperationKind, PreviewPolicy};
use anyhow::Context as _;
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
    pub previewers: Vec<PreviewerConfig>,
    #[serde(default)]
    pub preview: PreviewConfig,
    /// Legacy alias for `[preview] delay_ms`.
    #[serde(default)]
    pub preview_debounce_ms: Option<u64>,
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
    pub duplicates: DuplicateConfig,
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
    pub extra_actions: Vec<ActionConfig>,
    #[serde(default)]
    pub tasks: TaskConfig,
    #[serde(default)]
    pub input: InputConfig,
    #[serde(default)]
    pub cache: CacheConfig,
    #[serde(default)]
    pub ui: UiConfig,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct CacheConfig {
    /// Maximum number of cached file hashes. 0 disables the entry cap.
    #[serde(default = "default_cache_max_entries")]
    pub max_entries: usize,
    /// Delete cache entries unused for this many days. 0 disables expiry.
    #[serde(default = "default_cache_max_age_days")]
    pub max_age_days: u64,
}

impl Default for CacheConfig {
    fn default() -> Self {
        Self {
            max_entries: default_cache_max_entries(),
            max_age_days: default_cache_max_age_days(),
        }
    }
}

fn default_cache_max_entries() -> usize {
    100_000
}
fn default_cache_max_age_days() -> u64 {
    90
}

#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct DuplicateConfig {
    #[serde(default = "default_duplicate_include_hidden")]
    pub include_hidden: bool,
    #[serde(default = "default_duplicate_min_size")]
    pub min_size: u64,
    /// 0 disables the upper size limit.
    #[serde(default)]
    pub max_size: u64,
    #[serde(default)]
    pub include_extensions: Vec<String>,
    #[serde(default)]
    pub exclude_extensions: Vec<String>,
    #[serde(default)]
    pub include_globs: Vec<String>,
    #[serde(default)]
    pub exclude_globs: Vec<String>,
    #[serde(default = "default_duplicate_hash_concurrency")]
    pub hash_concurrency: usize,
    #[serde(default = "default_duplicate_verify_hash")]
    pub verify_hash: bool,
}

impl Default for DuplicateConfig {
    fn default() -> Self {
        Self {
            include_hidden: default_duplicate_include_hidden(),
            min_size: default_duplicate_min_size(),
            max_size: 0,
            include_extensions: Vec::new(),
            exclude_extensions: Vec::new(),
            include_globs: Vec::new(),
            exclude_globs: Vec::new(),
            hash_concurrency: default_duplicate_hash_concurrency(),
            verify_hash: default_duplicate_verify_hash(),
        }
    }
}

fn default_duplicate_include_hidden() -> bool {
    false
}
fn default_duplicate_min_size() -> u64 {
    1
}
fn default_duplicate_hash_concurrency() -> usize {
    2
}
fn default_duplicate_verify_hash() -> bool {
    true
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct PreviewConfig {
    #[serde(default = "default_preview_max_size")]
    pub max_size: u64,
    #[serde(default = "default_preview_protocol")]
    pub protocol: String,
    #[serde(default = "default_preview_delay_ms")]
    pub delay_ms: u64,
    #[serde(default = "default_loading_animation")]
    pub loading_animation: bool,
    #[serde(default = "default_loading_animation_ms")]
    pub loading_animation_ms: u64,
    #[serde(default = "default_prefetch_neighbors")]
    pub prefetch_neighbors: usize,
    #[serde(default = "default_prefetch_idle_delay_ms")]
    pub prefetch_idle_delay_ms: u64,
    #[serde(default = "default_max_pixels")]
    pub max_pixels: u64,
    #[serde(default = "default_max_dimension")]
    pub max_dimension: u32,
    #[serde(default = "default_cache_bytes")]
    pub cache_bytes: u64,
    #[serde(default = "default_encode_cache_entries")]
    pub encode_cache_entries: usize,
    /// Trailing delay before starting an encode, used to coalesce rapid
    /// zoom/pan/resize changes. 0 disables coalescing.
    #[serde(default = "default_encode_delay_ms")]
    pub encode_delay_ms: u64,
    /// Double-clicking the Preview pane enters Edit mode. Can be disabled.
    #[serde(default = "default_double_click_to_edit")]
    pub double_click_to_edit: bool,
    #[serde(default)]
    pub remote: RemotePreviewConfig,
    #[serde(default)]
    pub external: ExternalPreviewConfig,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct InputConfig {
    /// Alternate refresh key in addition to the fixed `R` key.
    /// `"none"` or an empty value disables the alternate key.
    #[serde(default = "default_refresh_alt_key")]
    pub refresh_alt_key: String,
}

impl Default for InputConfig {
    fn default() -> Self {
        Self {
            refresh_alt_key: default_refresh_alt_key(),
        }
    }
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct UiConfig {
    #[serde(default = "default_marquee_enabled")]
    pub marquee_enabled: bool,
    #[serde(default = "default_marquee_start_delay_ms")]
    pub marquee_start_delay_ms: u64,
    #[serde(default = "default_marquee_step_interval_ms")]
    pub marquee_step_interval_ms: u64,
    #[serde(default = "default_marquee_end_pause_ms")]
    pub marquee_end_pause_ms: u64,
    #[serde(default = "default_marquee_gap_columns")]
    pub marquee_gap_columns: usize,
    #[serde(default = "default_marquee_max_cycles")]
    pub marquee_max_cycles: u32,
}

impl Default for UiConfig {
    fn default() -> Self {
        Self {
            marquee_enabled: default_marquee_enabled(),
            marquee_start_delay_ms: default_marquee_start_delay_ms(),
            marquee_step_interval_ms: default_marquee_step_interval_ms(),
            marquee_end_pause_ms: default_marquee_end_pause_ms(),
            marquee_gap_columns: default_marquee_gap_columns(),
            marquee_max_cycles: default_marquee_max_cycles(),
        }
    }
}

fn default_marquee_enabled() -> bool {
    true
}
fn default_marquee_start_delay_ms() -> u64 {
    1500
}
fn default_marquee_step_interval_ms() -> u64 {
    200
}
fn default_marquee_end_pause_ms() -> u64 {
    1500
}
fn default_marquee_gap_columns() -> usize {
    4
}
fn default_marquee_max_cycles() -> u32 {
    2
}

impl Default for PreviewConfig {
    fn default() -> Self {
        Self {
            max_size: default_preview_max_size(),
            protocol: default_preview_protocol(),
            delay_ms: default_preview_delay_ms(),
            loading_animation: default_loading_animation(),
            loading_animation_ms: default_loading_animation_ms(),
            prefetch_neighbors: default_prefetch_neighbors(),
            prefetch_idle_delay_ms: default_prefetch_idle_delay_ms(),
            max_pixels: default_max_pixels(),
            max_dimension: default_max_dimension(),
            cache_bytes: default_cache_bytes(),
            encode_cache_entries: default_encode_cache_entries(),
            encode_delay_ms: default_encode_delay_ms(),
            double_click_to_edit: default_double_click_to_edit(),
            remote: RemotePreviewConfig::default(),
            external: ExternalPreviewConfig::default(),
        }
    }
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct RemotePreviewConfig {
    #[serde(default = "default_remote_delay_ms")]
    pub delay_ms: u64,
    #[serde(default = "default_remote_prefetch_neighbors")]
    pub prefetch_neighbors: usize,
    #[serde(default = "default_prefetch_idle_delay_ms")]
    pub prefetch_idle_delay_ms: u64,
    #[serde(default = "default_remote_max_pixels")]
    pub max_pixels: u64,
    #[serde(default = "default_remote_max_dimension")]
    pub max_dimension: u32,
    #[serde(default = "default_remote_cache_bytes")]
    pub cache_bytes: u64,
    #[serde(default = "default_remote_encode_cache_entries")]
    pub encode_cache_entries: usize,
}

impl Default for RemotePreviewConfig {
    fn default() -> Self {
        Self {
            delay_ms: default_remote_delay_ms(),
            prefetch_neighbors: default_remote_prefetch_neighbors(),
            prefetch_idle_delay_ms: default_prefetch_idle_delay_ms(),
            max_pixels: default_remote_max_pixels(),
            max_dimension: default_remote_max_dimension(),
            cache_bytes: default_remote_cache_bytes(),
            encode_cache_entries: default_remote_encode_cache_entries(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PreviewSettings {
    pub delay_ms: u64,
    pub prefetch_neighbors: usize,
    pub prefetch_idle_delay_ms: u64,
    pub max_pixels: u64,
    pub max_dimension: u32,
    pub cache_bytes: u64,
    pub encode_cache_entries: usize,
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
    #[serde(default)]
    pub ssh: SshConfig,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct LocalConfig {
    #[serde(default = "default_local_path")]
    pub default_path: PathBuf,
}

impl Default for LocalConfig {
    fn default() -> Self {
        Self {
            default_path: default_local_path(),
        }
    }
}

fn default_local_path() -> PathBuf {
    PathBuf::from(".")
}

#[derive(Debug, Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum OneDriveAuthMethod {
    #[default]
    #[serde(alias = "device", alias = "device_code")]
    DeviceFlow,
}

impl OneDriveAuthMethod {
    pub fn as_str(self) -> &'static str {
        match self {
            OneDriveAuthMethod::DeviceFlow => "device_flow",
        }
    }
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct OneDriveConfig {
    #[serde(default)]
    pub auth_method: OneDriveAuthMethod,
    #[serde(default = "default_onedrive_client_id")]
    pub client_id: String,
    #[serde(default = "default_onedrive_tenant_id")]
    pub tenant_id: String,
    /// Optional; not used by the device flow. Kept for future
    /// authorization-code/browser flows.
    #[serde(default)]
    pub redirect_uri: Option<String>,
    /// Backoff applied after a transient token-refresh failure. Retry-After
    /// from the OAuth server takes precedence when present.
    #[serde(default = "default_onedrive_refresh_backoff_secs")]
    pub refresh_backoff_secs: u64,
}

impl Default for OneDriveConfig {
    fn default() -> Self {
        Self {
            auth_method: OneDriveAuthMethod::default(),
            client_id: default_onedrive_client_id(),
            tenant_id: default_onedrive_tenant_id(),
            redirect_uri: None,
            refresh_backoff_secs: default_onedrive_refresh_backoff_secs(),
        }
    }
}

fn default_onedrive_refresh_backoff_secs() -> u64 {
    30
}

fn default_onedrive_client_id() -> String {
    String::new()
}
fn default_onedrive_tenant_id() -> String {
    "common".to_string()
}

impl OneDriveConfig {
    /// Returns a configured Azure AD application (client) ID, rejecting empty
    /// values and the placeholder values shipped in sample configs.
    pub fn configured_client_id(&self) -> Option<&str> {
        let value = self.client_id.trim();
        if value.is_empty()
            || value.eq_ignore_ascii_case("common")
            || value == "00000000-0000-0000-0000-000000000000"
            || value.eq_ignore_ascii_case("your-microsoft-client-id")
        {
            None
        } else {
            Some(value)
        }
    }

    /// Returns a non-empty configured redirect URI. Empty values are treated
    /// as unset so existing sample configs can keep an optional key.
    pub fn configured_redirect_uri(&self) -> Option<&str> {
        self.redirect_uri
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
    }
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct SshConfig {
    #[serde(default = "default_ssh_path")]
    pub default_path: String,
    #[serde(default = "default_ssh_connect_timeout_ms")]
    pub connect_timeout_ms: u64,
    #[serde(default = "default_ssh_keepalive_interval_sec")]
    pub keepalive_interval_sec: u64,
    #[serde(default = "default_ssh_keepalive_count_max")]
    pub keepalive_count_max: u32,
    #[serde(default = "default_ssh_pool_size")]
    pub pool_size: usize,
    #[serde(default = "default_ssh_max_preview_download_bytes")]
    pub max_preview_download_bytes: u64,
    #[serde(default = "default_ssh_search_max_file_bytes")]
    pub search_max_file_bytes: u64,
    #[serde(default)]
    pub options: Vec<String>,
    #[serde(default)]
    pub shell_command: Option<String>,
    #[serde(default)]
    pub editor_command: Option<String>,
    #[serde(default = "default_ssh_watch_mode")]
    pub watch_mode: String,
    #[serde(default = "default_ssh_watch_interval_ms")]
    pub watch_interval_ms: u64,
}

impl Default for SshConfig {
    fn default() -> Self {
        Self {
            default_path: default_ssh_path(),
            connect_timeout_ms: default_ssh_connect_timeout_ms(),
            keepalive_interval_sec: default_ssh_keepalive_interval_sec(),
            keepalive_count_max: default_ssh_keepalive_count_max(),
            pool_size: default_ssh_pool_size(),
            max_preview_download_bytes: default_ssh_max_preview_download_bytes(),
            search_max_file_bytes: default_ssh_search_max_file_bytes(),
            options: Vec::new(),
            shell_command: None,
            editor_command: None,
            watch_mode: default_ssh_watch_mode(),
            watch_interval_ms: default_ssh_watch_interval_ms(),
        }
    }
}

fn default_ssh_path() -> String {
    ".".to_string()
}
fn default_ssh_connect_timeout_ms() -> u64 {
    10_000
}
fn default_ssh_keepalive_interval_sec() -> u64 {
    15
}
fn default_ssh_keepalive_count_max() -> u32 {
    3
}
fn default_ssh_pool_size() -> usize {
    2
}
fn default_ssh_max_preview_download_bytes() -> u64 {
    32 * 1024 * 1024
}
fn default_ssh_search_max_file_bytes() -> u64 {
    1024 * 1024
}
fn default_ssh_watch_mode() -> String {
    "off".to_string()
}
fn default_ssh_watch_interval_ms() -> u64 {
    1000
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ElevationMode {
    #[default]
    None,
    Sudo,
    Optional,
}

impl ElevationMode {
    pub fn as_str(self) -> &'static str {
        match self {
            ElevationMode::None => "none",
            ElevationMode::Sudo => "sudo",
            ElevationMode::Optional => "optional",
        }
    }

    pub fn parse(value: &str) -> Self {
        match value.trim().to_ascii_lowercase().as_str() {
            "sudo" => ElevationMode::Sudo,
            "optional" => ElevationMode::Optional,
            "none" | "" => ElevationMode::None,
            other => {
                log::warn!("Unknown action elevation '{}'; using none", other);
                ElevationMode::None
            }
        }
    }
}

impl Serialize for ElevationMode {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for ElevationMode {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let value = String::deserialize(deserializer)?;
        Ok(ElevationMode::parse(&value))
    }
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct ActionConfig {
    pub name: String,
    #[serde(default)]
    pub command: String,
    pub shortcut: Option<char>,
    #[serde(default = "default_action_confirm")]
    pub confirm: bool,
    #[serde(default = "default_bulk_support")]
    pub bulk: bool,
    #[serde(default = "default_separator")]
    pub separator: String,
    #[serde(default)]
    pub elevation: ElevationMode,
    #[serde(default)]
    pub interactive: bool,
    /// Backend operation name ("copy", "move", "rename", "mkdir", "delete",
    /// "chmod", "chown"). None means a legacy Shell Action.
    #[serde(default)]
    pub operation: Option<String>,
    #[serde(default)]
    pub overwrite: bool,
    #[serde(default)]
    pub recursive: bool,
    /// Optional backend filter ("local", "onedrive", "rclone", "ssh").
    #[serde(default)]
    pub backends: Vec<String>,
}

impl ActionConfig {
    pub fn is_backend_operation(&self) -> bool {
        self.operation
            .as_deref()
            .map(|value| !value.trim().is_empty())
            .unwrap_or(false)
    }

    pub fn operation_kind(&self) -> std::result::Result<Option<BackendOperationKind>, String> {
        let Some(raw) = self
            .operation
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            return Ok(None);
        };
        BackendOperationKind::parse(raw)
            .map(Some)
            .ok_or_else(|| format!("Unknown action operation '{}'", raw))
    }

    pub fn backends_allowed(&self, kind: BackendKind) -> bool {
        self.backends.is_empty()
            || self
                .backends
                .iter()
                .filter_map(|value| BackendKind::parse(value))
                .any(|allowed| allowed == kind)
    }

    pub fn operation_placeholders(&self) -> Vec<(usize, String)> {
        let Ok(Some(operation)) = self.operation_kind() else {
            return Vec::new();
        };
        let labels: Vec<&str> = match operation {
            BackendOperationKind::Copy | BackendOperationKind::Move => vec!["destination"],
            BackendOperationKind::Rename => vec!["new name"],
            BackendOperationKind::Mkdir => vec!["directory name"],
            BackendOperationKind::Delete => Vec::new(),
            BackendOperationKind::Chmod => vec!["mode (octal, e.g. 0644)"],
            BackendOperationKind::Chown => vec!["owner", "group"],
        };
        labels
            .into_iter()
            .enumerate()
            .map(|(idx, label)| (idx + 1, label.to_string()))
            .collect()
    }

    pub fn placeholders(&self) -> Vec<(usize, String)> {
        if self.is_backend_operation() {
            self.operation_placeholders()
        } else {
            crate::core::ActionRunner::get_placeholders(&self.command)
        }
    }

    pub fn validation_error(&self) -> Option<String> {
        if self.is_backend_operation() {
            if let Err(error) = self.operation_kind() {
                return Some(error);
            }
            None
        } else if self.command.trim().is_empty() {
            Some("Shell action has an empty command".to_string())
        } else if let Err(error) =
            crate::core::ActionRunner::validate_template(&self.command, self.bulk)
        {
            Some(error.to_string())
        } else {
            None
        }
    }
}

fn default_action_confirm() -> bool {
    false
}
fn default_bulk_support() -> bool {
    true
}
fn default_separator() -> String {
    " ".to_string()
}

fn default_confirm_quit() -> bool {
    true
}
fn default_reverse_scroll() -> bool {
    false
}
fn default_preview_max_size() -> u64 {
    1_048_576
} // 1MB
fn default_preview_protocol() -> String {
    "auto".to_string()
}
fn default_preview_delay_ms() -> u64 {
    100
}
fn default_loading_animation() -> bool {
    true
}
fn default_loading_animation_ms() -> u64 {
    120
}
fn default_prefetch_neighbors() -> usize {
    1
}
fn default_prefetch_idle_delay_ms() -> u64 {
    100
}
fn default_max_pixels() -> u64 {
    67_108_864
} // 64MP (covers 48MP photos/8K)
fn default_max_dimension() -> u32 {
    4096
}
fn default_cache_bytes() -> u64 {
    64 * 1024 * 1024
}
fn default_encode_cache_entries() -> usize {
    4
}
fn default_encode_delay_ms() -> u64 {
    20
}
fn default_double_click_to_edit() -> bool {
    true
}
fn default_refresh_alt_key() -> String {
    "F5".to_string()
}
fn default_remote_delay_ms() -> u64 {
    350
}
fn default_remote_prefetch_neighbors() -> usize {
    0
}
fn default_remote_max_pixels() -> u64 {
    16_777_216
} // 16MP
fn default_remote_max_dimension() -> u32 {
    2560
}
fn default_remote_cache_bytes() -> u64 {
    32 * 1024 * 1024
}
fn default_remote_encode_cache_entries() -> usize {
    2
}
fn default_theme_color() -> String {
    "Yellow".to_string()
}
fn default_show_hidden() -> bool {
    false
}
fn default_show_dotdot() -> bool {
    true
}
fn default_show_current() -> bool {
    true
}
fn default_duplicate_preview() -> bool {
    true
}
fn default_max_concurrent() -> usize {
    2
}
fn default_max_terminals() -> usize {
    4
}
fn default_history_limit() -> usize {
    100
}
fn default_deduplicate() -> bool {
    true
}

fn default_actions() -> Vec<ActionConfig> {
    let shell = |name: &str, command: &str| ActionConfig {
        name: name.to_string(),
        command: command.to_string(),
        shortcut: None,
        confirm: true,
        bulk: false,
        separator: " ".to_string(),
        elevation: ElevationMode::None,
        interactive: false,
        operation: None,
        overwrite: false,
        recursive: false,
        backends: vec!["local".to_string(), "ssh".to_string()],
    };
    let operation =
        |name: &str, operation: &str, shortcut: Option<char>, overwrite: bool, recursive: bool| {
            ActionConfig {
                name: name.to_string(),
                command: String::new(),
                shortcut,
                confirm: true,
                bulk: false,
                separator: " ".to_string(),
                elevation: ElevationMode::None,
                interactive: false,
                operation: Some(operation.to_string()),
                overwrite,
                recursive,
                backends: Vec::new(),
            }
        };
    let mut actions = vec![
        operation("Copy", "copy", Some('c'), false, true),
        operation("Move", "move", Some('m'), false, true),
        operation("Delete", "delete", Some('x'), false, true),
        operation("Chmod", "chmod", None, false, false),
        operation("Chown", "chown", None, false, false),
        shell("Archive (tar.gz)", "tar -czf {0}.tar.gz -- {0}"),
        shell("Create symlink", "ln -s {0} {1:link path}"),
    ];
    // Common POSIX metadata operations can be retried with sudo from the same
    // action definition; non-POSIX backends simply hide the toggle.
    actions[3].elevation = ElevationMode::Optional;
    actions[4].elevation = ElevationMode::Optional;
    actions
}

impl Default for Config {
    fn default() -> Self {
        Self {
            confirm_quit: true,
            reverse_scroll: false,
            preview_max_size: None,
            preview: PreviewConfig::default(),
            previewers: Vec::new(),
            preview_debounce_ms: None,
            theme_color: "Yellow".to_string(),
            show_hidden: false,
            show_dotdot: true,
            show_current: true,
            duplicate_preview: true,
            duplicates: DuplicateConfig::default(),
            image_scale_mode: ImageScaleMode::default(),
            image_background: ImageBackground::default(),
            editor_command: None,
            storage: StorageConfig::default(),
            actions: default_actions(),
            extra_actions: Vec::new(),
            tasks: TaskConfig::default(),
            input: InputConfig::default(),
            cache: CacheConfig::default(),
            ui: UiConfig::default(),
        }
    }
}

pub const CONFIG_SAMPLE_TEMPLATE: &str = include_str!("config_template.toml");

/// Create a commented user config sample on first launch when no explicit or
/// project config and no existing user config are present.
pub fn ensure_user_config_sample() -> Option<PathBuf> {
    let disabled = std::env::var("TMADO_NO_CONFIG_SAMPLE")
        .map(|v| matches!(v.as_str(), "1" | "true" | "TRUE" | "yes"))
        .unwrap_or(false);
    let project_exists = std::path::Path::new("tmado.toml").exists();
    let user_path = Config::user_config_path();
    match ensure_user_config_sample_with(false, project_exists, user_path.as_deref(), disabled) {
        Ok(path) => path,
        Err(error) => {
            log::warn!("Failed to create user config sample: {}", error);
            None
        }
    }
}

pub fn ensure_user_config_sample_with(
    explicit_config: bool,
    project_config_exists: bool,
    user_path: Option<&std::path::Path>,
    disabled: bool,
) -> std::io::Result<Option<PathBuf>> {
    if explicit_config || project_config_exists || disabled {
        return Ok(None);
    }
    let Some(path) = user_path else {
        return Ok(None);
    };
    if path.exists() {
        return Ok(None);
    }
    let Some(parent) = path.parent() else {
        return Ok(None);
    };
    std::fs::create_dir_all(parent)?;
    let tmp = parent.join(format!(
        ".{}.tmp.{}",
        path.file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_else(|| "config.toml".to_string()),
        std::process::id()
    ));
    let _ = std::fs::remove_file(&tmp);
    {
        use std::io::Write;
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp)?;
        file.write_all(CONFIG_SAMPLE_TEMPLATE.as_bytes())?;
        file.flush()?;
        let _ = file.sync_all();
    }
    let result = match std::fs::hard_link(&tmp, path) {
        Ok(()) => Ok(Some(path.to_path_buf())),
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => Ok(None),
        Err(error) => Err(error),
    };
    let _ = std::fs::remove_file(&tmp);
    result
}

impl Config {
    pub fn load(path: Option<PathBuf>) -> anyhow::Result<Self> {
        Self::load_with_user_path(path, Self::user_config_path())
    }

    fn load_with_user_path(
        path: Option<PathBuf>,
        user_path: Option<PathBuf>,
    ) -> anyhow::Result<Self> {
        if let Some(config_path) = path {
            let config = Self::read_explicit_config_file(&config_path)?;
            return Ok(config);
        }

        // Project-local configuration overrides the user-wide configuration.
        let candidates = [Some(PathBuf::from("tmado.toml")), user_path];
        for candidate in candidates.into_iter().flatten() {
            if candidate.as_os_str().is_empty() {
                continue;
            }
            if let Some(config) = Self::read_config_file(&candidate) {
                return Ok(config);
            }
        }

        Ok(Self::default())
    }

    fn parse_config(content: &str) -> std::result::Result<Self, toml::de::Error> {
        let mut config = toml::from_str::<Config>(content)?;
        config
            .actions
            .extend(std::mem::take(&mut config.extra_actions));
        Ok(config)
    }

    fn read_explicit_config_file(path: &Path) -> anyhow::Result<Self> {
        let content = std::fs::read_to_string(path)
            .with_context(|| format!("Failed to read config {}", path.display()))?;
        Self::parse_config(&content)
            .with_context(|| format!("Failed to parse config {}", path.display()))
    }

    fn read_config_file(path: &Path) -> Option<Self> {
        let content = match std::fs::read_to_string(path) {
            Ok(content) => content,
            Err(error) => {
                if error.kind() != std::io::ErrorKind::NotFound {
                    log::warn!("Failed to read config {:?}: {}", path, error);
                }
                return None;
            }
        };
        match Self::parse_config(&content) {
            Ok(config) => Some(config),
            Err(error) => {
                log::warn!("Failed to parse config {:?}: {}", path, error);
                None
            }
        }
    }

    /// Returns the user-wide config path:
    /// `$XDG_CONFIG_HOME/tmado/config.toml`, or `~/.config/tmado/config.toml`.
    pub fn user_config_path() -> Option<PathBuf> {
        Self::user_config_path_from(
            std::env::var("XDG_CONFIG_HOME").ok().as_deref(),
            std::env::var("HOME").ok().as_deref(),
        )
    }

    fn user_config_path_from(xdg_config_home: Option<&str>, home: Option<&str>) -> Option<PathBuf> {
        if let Some(xdg) = xdg_config_home.filter(|s| !s.is_empty()) {
            return Some(PathBuf::from(xdg).join("tmado").join("config.toml"));
        }
        if let Some(home) = home.filter(|s| !s.is_empty()) {
            return Some(
                PathBuf::from(home)
                    .join(".config")
                    .join("tmado")
                    .join("config.toml"),
            );
        }
        None
    }

    pub fn effective_preview_max_size(&self) -> u64 {
        self.preview_max_size.unwrap_or(self.preview.max_size)
    }

    pub fn preview_settings(&self, policy: PreviewPolicy) -> PreviewSettings {
        let delay_ms = self.preview_debounce_ms.unwrap_or(self.preview.delay_ms);
        match policy {
            PreviewPolicy::Local => PreviewSettings {
                delay_ms,
                prefetch_neighbors: self.preview.prefetch_neighbors,
                prefetch_idle_delay_ms: self.preview.prefetch_idle_delay_ms,
                max_pixels: self.preview.max_pixels,
                max_dimension: self.preview.max_dimension,
                cache_bytes: self.preview.cache_bytes,
                encode_cache_entries: self.preview.encode_cache_entries,
            },
            PreviewPolicy::Remote => {
                let r = &self.preview.remote;
                PreviewSettings {
                    delay_ms: r.delay_ms,
                    prefetch_neighbors: r.prefetch_neighbors,
                    prefetch_idle_delay_ms: r.prefetch_idle_delay_ms,
                    max_pixels: r.max_pixels,
                    max_dimension: r.max_dimension,
                    cache_bytes: r.cache_bytes,
                    encode_cache_entries: r.encode_cache_entries,
                }
            }
        }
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
    fn test_duplicate_config_defaults_and_partial_override() {
        let config = Config::default();
        assert!(!config.duplicates.include_hidden);
        assert_eq!(config.duplicates.min_size, 1);
        assert_eq!(config.duplicates.max_size, 0);
        assert!(config.duplicates.include_extensions.is_empty());
        assert!(config.duplicates.exclude_extensions.is_empty());
        assert!(config.duplicates.include_globs.is_empty());
        assert!(config.duplicates.exclude_globs.is_empty());
        assert_eq!(config.duplicates.hash_concurrency, 2);
        assert!(config.duplicates.verify_hash);

        let config: Config = toml::from_str(
            r#"
            [duplicates]
            include_hidden = true
            min_size = 0
            max_size = 4096
            include_extensions = ["jpg", ".PNG"]
            exclude_extensions = ["tmp"]
            include_globs = ["**/*.jpg"]
            exclude_globs = ["*~"]
            hash_concurrency = 4
            verify_hash = false
            "#,
        )
        .unwrap();
        assert!(config.duplicates.include_hidden);
        assert_eq!(config.duplicates.min_size, 0);
        assert_eq!(config.duplicates.max_size, 4096);
        assert_eq!(config.duplicates.include_extensions, vec!["jpg", ".PNG"]);
        assert_eq!(config.duplicates.exclude_extensions, vec!["tmp"]);
        assert_eq!(config.duplicates.include_globs, vec!["**/*.jpg"]);
        assert_eq!(config.duplicates.exclude_globs, vec!["*~"]);
        assert_eq!(config.duplicates.hash_concurrency, 4);
        assert!(!config.duplicates.verify_hash);

        let partial: Config = toml::from_str("[duplicates]\nmin_size = 10\n").unwrap();
        assert_eq!(partial.duplicates.min_size, 10);
        assert_eq!(partial.duplicates.max_size, 0);
        assert_eq!(partial.duplicates.hash_concurrency, 2);
        assert!(partial.duplicates.verify_hash);
    }

    #[test]
    fn test_sample_config_parses() {
        let config: Config = toml::from_str(include_str!("../../tmado.toml.sample")).unwrap();
        assert!(!config.duplicates.include_hidden);
        assert_eq!(config.duplicates.min_size, 1);
        assert!(config.duplicates.verify_hash);
        assert_eq!(config.storage.local.default_path, PathBuf::from("."));
    }

    #[test]
    fn test_user_config_path_prefers_xdg() {
        let path = Config::user_config_path_from(Some("/tmp/xdg"), Some("/home/user"));
        assert_eq!(path, Some(PathBuf::from("/tmp/xdg/tmado/config.toml")));
        let path = Config::user_config_path_from(None, Some("/home/user"));
        assert_eq!(
            path,
            Some(PathBuf::from("/home/user/.config/tmado/config.toml"))
        );
        assert_eq!(Config::user_config_path_from(Some(""), Some("")), None);
    }

    #[test]
    fn test_load_user_config_fallback() {
        let dir = tempfile::tempdir().unwrap();
        let xdg = dir.path().join("xdg");
        std::fs::create_dir_all(xdg.join("tmado")).unwrap();
        let user_config = xdg.join("tmado").join("config.toml");
        std::fs::write(&user_config, "[tasks]\nmax_terminals = 7\n").unwrap();
        let config = Config::load_with_user_path(None, Some(user_config)).unwrap();
        assert_eq!(config.tasks.max_terminals, 7);
        assert_eq!(config.tasks.max_concurrent, 2);
    }

    #[test]
    fn test_explicit_config_errors_fail_fast() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("missing.toml");
        let error = Config::load_with_user_path(Some(missing), None).unwrap_err();
        assert!(format!("{:#}", error).contains("Failed to read config"));

        let malformed = dir.path().join("malformed.toml");
        std::fs::write(&malformed, "[tasks\nmax_concurrent = 1\n").unwrap();
        let error = Config::load_with_user_path(Some(malformed), None).unwrap_err();
        assert!(format!("{:#}", error).contains("Failed to parse config"));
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

    #[test]
    fn test_preview_performance_defaults_and_remote_policy() {
        let config = Config::default();
        let local = config.preview_settings(PreviewPolicy::Local);
        assert_eq!(local.delay_ms, 100);
        assert_eq!(local.prefetch_neighbors, 1);
        assert_eq!(local.max_pixels, 67_108_864);
        assert_eq!(local.max_dimension, 4096);
        assert_eq!(local.cache_bytes, 64 * 1024 * 1024);
        assert_eq!(local.encode_cache_entries, 4);
        let remote = config.preview_settings(PreviewPolicy::Remote);
        assert_eq!(remote.delay_ms, 350);
        assert_eq!(remote.prefetch_neighbors, 0);
        assert_eq!(remote.max_pixels, 16_777_216);
        assert_eq!(remote.max_dimension, 2560);
        assert_eq!(remote.cache_bytes, 32 * 1024 * 1024);
        assert_eq!(remote.encode_cache_entries, 2);
        assert!(config.preview.loading_animation);
        assert_eq!(config.preview.loading_animation_ms, 120);
        assert_eq!(config.preview.encode_delay_ms, 20);
    }

    #[test]
    fn test_preview_performance_override_and_legacy_alias() {
        let config: Config = toml::from_str(
            r#"
            preview_debounce_ms = 42
            [preview]
            delay_ms = 150
            loading_animation = false
            prefetch_neighbors = 2
            max_pixels = 1000
            max_dimension = 512
            cache_bytes = 2048
            encode_cache_entries = 6
            [preview.remote]
            delay_ms = 500
            prefetch_neighbors = 1
            "#,
        )
        .unwrap();
        let local = config.preview_settings(PreviewPolicy::Local);
        assert_eq!(local.delay_ms, 42); // legacy alias wins when supplied
        assert!(!config.preview.loading_animation);
        assert_eq!(local.prefetch_neighbors, 2);
        assert_eq!(local.max_pixels, 1000);
        assert_eq!(local.max_dimension, 512);
        assert_eq!(local.cache_bytes, 2048);
        assert_eq!(local.encode_cache_entries, 6);
        let remote = config.preview_settings(PreviewPolicy::Remote);
        assert_eq!(remote.delay_ms, 500);
        assert_eq!(remote.prefetch_neighbors, 1);
        assert_eq!(remote.max_pixels, 16_777_216);
    }

    #[test]
    fn test_onedrive_auth_config_defaults_and_override() {
        let config = Config::default();
        assert_eq!(
            config.storage.onedrive.auth_method,
            OneDriveAuthMethod::DeviceFlow
        );
        assert_eq!(config.storage.onedrive.auth_method.as_str(), "device_flow");
        assert!(config.storage.onedrive.redirect_uri.is_none());
        assert_eq!(config.storage.onedrive.configured_redirect_uri(), None);
        assert_eq!(config.storage.onedrive.refresh_backoff_secs, 30);

        let parsed: Config = toml::from_str(
            r#"
            [storage.onedrive]
            auth_method = "device_flow"
            client_id = "client-id"
            tenant_id = "common"
            redirect_uri = "http://localhost:8080"
            refresh_backoff_secs = 5
            "#,
        )
        .unwrap();
        assert_eq!(parsed.storage.onedrive.refresh_backoff_secs, 5);
        assert_eq!(
            parsed.storage.onedrive.auth_method,
            OneDriveAuthMethod::DeviceFlow
        );
        assert_eq!(
            parsed.storage.onedrive.configured_redirect_uri(),
            Some("http://localhost:8080")
        );

        let alias: Config = toml::from_str(
            r#"
            [storage.onedrive]
            auth_method = "device_code"
            "#,
        )
        .unwrap();
        assert_eq!(
            alias.storage.onedrive.auth_method,
            OneDriveAuthMethod::DeviceFlow
        );

        let empty_redirect: Config = toml::from_str(
            r#"
            [storage.onedrive]
            redirect_uri = "   "
            "#,
        )
        .unwrap();
        assert_eq!(
            empty_redirect.storage.onedrive.configured_redirect_uri(),
            None
        );

        assert!(toml::from_str::<Config>(
            r#"
            [storage.onedrive]
            auth_method = "unknown"
            "#,
        )
        .is_err());
    }

    #[test]
    fn test_onedrive_configured_client_id_rejects_placeholders() {
        let mut config = OneDriveConfig::default();
        assert_eq!(config.configured_client_id(), None);
        for placeholder in [
            "common",
            "  ",
            "00000000-0000-0000-0000-000000000000",
            "your-microsoft-client-id",
        ] {
            config.client_id = placeholder.to_string();
            assert_eq!(
                config.configured_client_id(),
                None,
                "placeholder: {placeholder}"
            );
        }
        config.client_id = " 12345678-1234-1234-1234-123456789abc ".to_string();
        assert_eq!(
            config.configured_client_id(),
            Some("12345678-1234-1234-1234-123456789abc")
        );
    }

    #[test]
    fn test_cache_config_defaults_and_override() {
        let config = Config::default();
        assert_eq!(config.cache.max_entries, 100_000);
        assert_eq!(config.cache.max_age_days, 90);
        let parsed: Config = toml::from_str(
            r#"
            [cache]
            max_entries = 500
            max_age_days = 0
            "#,
        )
        .unwrap();
        assert_eq!(parsed.cache.max_entries, 500);
        assert_eq!(parsed.cache.max_age_days, 0);
    }

    #[test]
    fn test_ui_marquee_config_defaults_and_override() {
        let config = Config::default();
        assert!(config.ui.marquee_enabled);
        assert_eq!(config.ui.marquee_start_delay_ms, 1500);
        assert_eq!(config.ui.marquee_step_interval_ms, 200);
        assert_eq!(config.ui.marquee_end_pause_ms, 1500);
        assert_eq!(config.ui.marquee_gap_columns, 4);
        assert_eq!(config.ui.marquee_max_cycles, 2);
        let parsed: Config = toml::from_str(
            r#"
            [ui]
            marquee_enabled = false
            marquee_start_delay_ms = 500
            marquee_step_interval_ms = 1500
            marquee_end_pause_ms = 800
            marquee_gap_columns = 2
            marquee_max_cycles = 0
            "#,
        )
        .unwrap();
        assert!(!parsed.ui.marquee_enabled);
        assert_eq!(parsed.ui.marquee_start_delay_ms, 500);
        assert_eq!(parsed.ui.marquee_step_interval_ms, 1500);
        assert_eq!(parsed.ui.marquee_end_pause_ms, 800);
        assert_eq!(parsed.ui.marquee_gap_columns, 2);
        assert_eq!(parsed.ui.marquee_max_cycles, 0);
    }

    #[test]
    fn test_double_click_and_refresh_alt_config() {
        let config = Config::default();
        assert!(config.preview.double_click_to_edit);
        assert_eq!(config.input.refresh_alt_key, "F5");
        let config: Config = toml::from_str(
            r#"
            [preview]
            double_click_to_edit = false
            [input]
            refresh_alt_key = "F6"
            "#,
        )
        .unwrap();
        assert!(!config.preview.double_click_to_edit);
        assert_eq!(config.input.refresh_alt_key, "F6");
    }

    #[test]
    fn test_ssh_config_defaults_and_override() {
        let config = Config::default();
        assert_eq!(config.storage.ssh.default_path, ".");
        assert_eq!(config.storage.ssh.connect_timeout_ms, 10_000);
        assert_eq!(config.storage.ssh.keepalive_interval_sec, 15);
        assert_eq!(config.storage.ssh.keepalive_count_max, 3);
        assert_eq!(config.storage.ssh.pool_size, 2);
        assert_eq!(config.storage.ssh.max_preview_download_bytes, 33554432);
        assert_eq!(config.storage.ssh.search_max_file_bytes, 1048576);
        assert_eq!(config.storage.ssh.watch_mode, "off");
        assert_eq!(config.storage.ssh.watch_interval_ms, 1000);
        assert!(config.storage.ssh.options.is_empty());

        let parsed: Config = toml::from_str(
            r#"
            [storage.ssh]
            default_path = "/srv"
            connect_timeout_ms = 5000
            pool_size = 3
            options = ["ProxyJump=bastion", "IdentitiesOnly=yes"]
            editor_command = "nvim"
            watch_mode = "auto"
            watch_interval_ms = 500
            "#,
        )
        .unwrap();
        assert_eq!(parsed.storage.ssh.default_path, "/srv");
        assert_eq!(parsed.storage.ssh.connect_timeout_ms, 5000);
        assert_eq!(parsed.storage.ssh.pool_size, 3);
        assert_eq!(parsed.storage.ssh.options.len(), 2);
        assert_eq!(parsed.storage.ssh.editor_command.as_deref(), Some("nvim"));
        assert_eq!(parsed.storage.ssh.watch_mode, "auto");
        assert_eq!(parsed.storage.ssh.watch_interval_ms, 500);
    }

    #[test]
    fn test_default_actions_include_backend_operations_and_shell_examples() {
        let actions = default_actions();
        let names: Vec<&str> = actions.iter().map(|a| a.name.as_str()).collect();
        assert_eq!(
            names,
            vec![
                "Copy",
                "Move",
                "Delete",
                "Chmod",
                "Chown",
                "Archive (tar.gz)",
                "Create symlink",
            ]
        );
        for name in ["Copy", "Move", "Delete", "Chmod", "Chown"] {
            let action = actions.iter().find(|a| a.name == name).unwrap();
            assert!(action.is_backend_operation());
            assert!(action.operation_kind().unwrap().is_some());
        }
        let archive = actions
            .iter()
            .find(|a| a.name == "Archive (tar.gz)")
            .unwrap();
        assert!(!archive.is_backend_operation());
        assert_eq!(archive.command, "tar -czf {0}.tar.gz -- {0}");
        assert_eq!(archive.backends, vec!["local", "ssh"]);
        assert!(archive.confirm);
        let symlink = actions.iter().find(|a| a.name == "Create symlink").unwrap();
        assert_eq!(symlink.command, "ln -s {0} {1:link path}");
        assert_eq!(
            symlink
                .placeholders()
                .iter()
                .map(|p| p.0)
                .collect::<Vec<_>>(),
            vec![1]
        );
    }

    #[test]
    fn test_action_operation_config_validation_and_backends() {
        let parsed: Config = toml::from_str(
            r#"
            [[actions]]
            name = "Copy overwrite"
            operation = "copy"
            overwrite = true
            recursive = false
            backends = ["local", "ssh"]
            confirm = true
            "#,
        )
        .unwrap();
        assert_eq!(parsed.actions.len(), 1);
        let action = &parsed.actions[0];
        assert!(action.is_backend_operation());
        assert_eq!(
            action.operation_kind().unwrap(),
            Some(BackendOperationKind::Copy)
        );
        assert!(action.overwrite);
        assert!(!action.recursive);
        assert!(action.backends_allowed(BackendKind::Local));
        assert!(action.backends_allowed(BackendKind::Ssh));
        assert!(!action.backends_allowed(BackendKind::OneDrive));
        assert_eq!(action.placeholders().len(), 1);
        assert_eq!(action.placeholders()[0].1, "destination");
        assert!(action.validation_error().is_none());

        let parsed: Config = toml::from_str(
            r#"
            [[actions]]
            name = "Broken"
            operation = "teleport"
            "#,
        )
        .unwrap();
        assert!(parsed.actions[0]
            .validation_error()
            .unwrap()
            .contains("Unknown"));

        let parsed: Config = toml::from_str(
            r#"
            [[actions]]
            name = "Empty shell"
            command = "   "
            "#,
        )
        .unwrap();
        assert!(parsed.actions[0].validation_error().is_some());
    }

    #[test]
    fn test_extra_actions_append_to_default_actions() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(
            &path,
            r#"
            [[extra_actions]]
            name = "Convert to WebP"
            command = "magick {0} {0}.webp"
            confirm = false
            bulk = false
            backends = ["local", "ssh"]
            "#,
        )
        .unwrap();
        let config = Config::read_config_file(&path).unwrap();
        assert_eq!(config.actions.len(), default_actions().len() + 1);
        let last = config.actions.last().unwrap();
        assert_eq!(last.name, "Convert to WebP");
        assert!(!last.is_backend_operation());
        assert_eq!(last.backends, vec!["local", "ssh"]);
    }

    #[test]
    fn test_config_sample_generation_conditions_and_roundtrip() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("config").join("config.toml");
        let created = ensure_user_config_sample_with(false, false, Some(&target), false)
            .unwrap()
            .expect("sample path");
        assert_eq!(created, target);
        let content = std::fs::read_to_string(&target).unwrap();
        assert!(content.contains("generated on first launch"));
        assert!(content.contains("[[extra_actions]]"));
        assert!(content.contains("Convert to WebP"));
        assert!(content.contains("Archive (tar.gz)"));
        // The generated sample is comment-only and parses as defaults.
        let parsed: Config = toml::from_str(&content).unwrap();
        assert_eq!(parsed.actions.len(), default_actions().len());
        assert_eq!(parsed.tasks.max_concurrent, 2);
        assert_eq!(parsed.storage.ssh.pool_size, 2);

        // Existing files are never overwritten.
        std::fs::write(&target, "theme_color = \"Blue\"\n").unwrap();
        let second = ensure_user_config_sample_with(false, false, Some(&target), false).unwrap();
        assert_eq!(second, None);
        assert_eq!(
            std::fs::read_to_string(&target).unwrap(),
            "theme_color = \"Blue\"\n"
        );

        // Explicit config, project config, opt-out, and missing path do nothing.
        let other = dir.path().join("other.toml");
        assert_eq!(
            ensure_user_config_sample_with(true, false, Some(&other), false).unwrap(),
            None
        );
        assert_eq!(
            ensure_user_config_sample_with(false, true, Some(&other), false).unwrap(),
            None
        );
        assert_eq!(
            ensure_user_config_sample_with(false, false, Some(&other), true).unwrap(),
            None
        );
        assert_eq!(
            ensure_user_config_sample_with(false, false, None, false).unwrap(),
            None
        );
        assert!(!other.exists());
    }

    #[test]
    fn test_action_elevation_and_interactive_config() {
        let parsed: Config = toml::from_str(
            r#"
            [[actions]]
            name = "Deploy"
            command = "systemctl restart app"
            elevation = "optional"
            interactive = true
            "#,
        )
        .unwrap();
        assert_eq!(parsed.actions.len(), 1);
        assert_eq!(parsed.actions[0].elevation, ElevationMode::Optional);
        assert!(parsed.actions[0].interactive);
        let parsed: Config = toml::from_str(
            r#"
            [[actions]]
            name = "Bad"
            command = "true"
            elevation = "unknown"
            "#,
        )
        .unwrap();
        assert_eq!(parsed.actions[0].elevation, ElevationMode::None);
        assert_eq!(ElevationMode::parse("sudo"), ElevationMode::Sudo);
        assert_eq!(ElevationMode::parse("optional"), ElevationMode::Optional);
    }
}
