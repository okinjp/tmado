use anyhow::{Context, Result};
use crossterm::event::{MouseButton, MouseEvent, MouseEventKind};
use ratatui::{
    buffer::CellDiffOption,
    layout::Rect,
    style::{Color, Style, Stylize},
    widgets::{Block, ListState, Paragraph, TableState},
};
use ratatui_image::picker::{Picker, ProtocolType};
use std::io::IsTerminal;
use std::{
    collections::{HashMap, HashSet, VecDeque},
    io,
    num::NonZeroU16,
    path::{Path, PathBuf},
    sync::atomic::{AtomicBool, Ordering},
    sync::{Arc, Mutex as StdMutex},
    time::{Duration, Instant},
};
use syntect::highlighting::ThemeSet;
use syntect::parsing::SyntaxSet;
use tokio::io::AsyncReadExt;
use tokio_util::sync::CancellationToken;
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use crate::core::previewer::{MatchedPreviewer, PreviewerRegistry};
use crate::core::ssh::{
    self, SshAuthBroker, SshBackend, SshCliOptions, SshConnectionSpec, SshDestination,
};
use crate::core::{
    config::{
        ActionConfig, Config, ElevationMode, ImageBackground, ImageScaleMode, PreviewSettings,
    },
    duplicate::{
        select_smart_mark_marks, validate_delete_target, DuplicateEntry, DuplicateGroup,
        DuplicateValidation, SmartMarkCriterion,
    },
    local::LocalBackend,
    terminal::TerminalSession,
    ActionRunner, BackendKind, BackendOperationKind, CopyOptions, DeleteTarget, DuplicateDetector,
    FileMetadata, FileOperationArgs, FileRef, LocationRegistry, MoveOptions, OperationContext,
    PathFilter, ProgressUpdate, SearchEngine, StorageBackend, StorageLocation, TaskData,
};
use crate::tui::events::PreviewStage;
use crate::tui::handler::InputControl;
use crate::tui::marquee::{MarqueeConfig, MarqueeState};
use crate::tui::notifications::{NotificationCenter, NotificationLevel};
use crate::tui::path_input::{
    backend_path_suggestions, bounded_completion, build_path_query, clamp_char_boundary,
    input_cursor_layout, local_path_suggestions, next_char_boundary, parse_tab_path,
    prev_char_boundary, recent_path_suggestions, record_recent_path, ssh_host_suggestions,
    tab_label, PathSuggestion,
};
use crate::tui::preview_service::{
    build_decode_request, DecodeKind, EncodeRequest, HighlightRequest, ImageCacheKey, PreviewImage,
    PreviewRenderKey, PreviewService, MAX_SYNTAX_HIGHLIGHT_BYTES,
};
use crate::tui::tasks::{
    spawn_core_task, PendingTerminal, TaskClass, TaskEvent, TaskFailure, TaskId, TaskKind,
    TaskManager, TaskProgress, TaskRecord, TaskStatus, TaskUpdate,
};
use crate::tui::ui::{rect_contains, truncate_end_width, KeySpec, UiLayout};

/// v0.1.4 ships with a single fixed workspace tab. The workspace-tab
/// implementation remains compiled so v0.2.0 can enable it without a merge of
/// unrelated UI rewrites.
pub const WORKSPACE_TABS_ENABLED: bool = false;

/// Terminal sessions are identified by their originating backend instance as
/// well as their path so Local/SSH (or other backends) can use the same path
/// string concurrently without colliding.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct TerminalKey {
    pub backend_instance_id: u64,
    pub path: PathBuf,
}

impl TerminalKey {
    pub fn new(backend_instance_id: u64, path: impl Into<PathBuf>) -> Self {
        Self {
            backend_instance_id,
            path: path.into(),
        }
    }
}

fn task_backend_instance_id(task: &TaskRecord, fallback: u64) -> u64 {
    task.origin_context
        .as_ref()
        .map(|origin| origin.backend_instance_id)
        .or_else(|| {
            task.origin_location
                .as_ref()
                .map(|location| location.backend_instance_id)
        })
        .unwrap_or(fallback)
}

fn task_terminal_key(task: &TaskRecord, path: &Path, fallback: u64) -> TerminalKey {
    TerminalKey::new(task_backend_instance_id(task, fallback), path.to_path_buf())
}

#[derive(Clone, Debug)]
pub enum ExternalPreviewPaneState {
    Placeholder,
    Prompt { selected_yes: bool },
}

pub struct PreviewLoading {
    pub path: PathBuf,
    pub started_at: Instant,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DirectoryLoadMode {
    Navigate,
    Refresh,
}

#[derive(Clone, Debug)]
pub struct PendingDirectoryLoad {
    pub activity_id: u64,
    pub target_path: PathBuf,
    pub previous_dir: PathBuf,
    pub mode: DirectoryLoadMode,
    pub modal: bool,
    pub started_at: Instant,
    pub cancel: CancellationToken,
}

struct DirectoryJobOutcome {
    path: PathBuf,
    result: std::result::Result<Vec<FileMetadata>, String>,
    opened: Option<crate::tui::events::OpenedBackend>,
    select_path: Option<PathBuf>,
}

#[derive(Clone, Debug)]
pub struct ActivityState {
    pub id: u64,
    pub label: String,
    pub started_at: Instant,
}

#[derive(Clone, Debug)]
pub struct ViewSnapshot {
    pub view_mode: ViewMode,
    pub focus: Focus,
    pub current_dir: PathBuf,
    pub table_selected: Option<usize>,
    pub list_selected: Option<usize>,
    pub path_selected: Option<usize>,
    pub selected_task_id: Option<TaskId>,
    pub search_results: Vec<PathBuf>,
    pub duplicates: Vec<DuplicateGroup>,
    pub entries: Vec<FileMetadata>,
    pub slideshow_active: bool,
}

/// Avoid spending CPU/memory on prefetching unusually large image files; the
/// active selection is still decoded and resource-limited by the worker.
const PREFETCH_MAX_FILE_BYTES: u64 = 8 * 1024 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SortDirection {
    Ascending,
    Descending,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProtocolSource {
    Config,
    AutoQuery,
    EnvHint,
    MultiplexerFallback,
    QueryFallback,
    SshFallback,
    VersionFallback,
}

impl ProtocolSource {
    pub fn label(self) -> &'static str {
        match self {
            ProtocolSource::Config => "config",
            ProtocolSource::AutoQuery => "auto query",
            ProtocolSource::EnvHint => "env",
            ProtocolSource::MultiplexerFallback => "multiplexer",
            ProtocolSource::QueryFallback => "query fallback",
            ProtocolSource::SshFallback => "ssh fallback",
            ProtocolSource::VersionFallback => "version query",
        }
    }
}

#[derive(Clone, Debug)]
pub struct TerminalInfo {
    pub term: Option<String>,
    pub term_program: Option<String>,
    pub multiplexer: Option<String>,
    pub terminal_version: Option<String>,
    pub detected_protocol: Option<ProtocolType>,
    pub detected_source: ProtocolSource,
    pub current_protocol: Option<ProtocolType>,
    pub font_size: (u16, u16),
    pub backend: String,
    pub app_version: &'static str,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PreviewPaneMode {
    Preview,
    Edit,
}

#[derive(Clone)]
pub struct WorkspaceTab {
    pub id: u64,
    pub backend_instance_id: u64,
    pub backend: Arc<dyn StorageBackend>,
    pub current_dir: PathBuf,
    pub start_dir: PathBuf,
    pub ssh_connection: Option<SshConnectionSpec>,
    pub ssh_home: Option<PathBuf>,
    pub backend_label: String,
    pub entries: Vec<FileMetadata>,
    pub directory_entries: Vec<FileMetadata>,
    pub directory_entries_dir: Option<PathBuf>,
    pub name_filter: String,
    pub table_state: TableState,
    pub selected_paths: HashSet<PathBuf>,
    pub duplicate_marks: HashMap<FileRef, DuplicateValidation>,
    pub sort_by: SortBy,
    pub sort_direction: SortDirection,
    dirty: bool,
}

struct QueuedBackend {
    backend: Arc<dyn StorageBackend>,
    ssh: Option<SshConnectionSpec>,
    location_id: u64,
}

struct TabTransfer {
    destination: Arc<dyn StorageBackend>,
    directory: PathBuf,
    move_items: bool,
}

pub struct PendingTransferConflicts {
    pub(crate) conflicts: Vec<crate::core::transfer::TransferConflict>,
    pub(crate) prompt: crate::tui::components::transfer_conflicts::TransferConflicts,
    pub(crate) reply: tokio::sync::oneshot::Sender<Vec<crate::core::transfer::ConflictDecision>>,
}

pub struct App {
    pub tabs: Vec<WorkspaceTab>,
    pub active_tab: usize,
    next_tab_id: u64,
    pub backend_instance_id: u64,
    next_backend_instance_id: u64,
    pub tab_bar_hits: Vec<(Rect, usize)>,
    queued_backends: HashMap<TaskId, QueuedBackend>,
    pending_transfers: HashMap<TaskId, TabTransfer>,
    pub(crate) transfer_conflicts: HashMap<TaskId, PendingTransferConflicts>,
    pub(crate) active_transfer_conflicts: Option<TaskId>,
    pub(crate) reopen_transfer_conflicts: Option<TaskId>,
    task_origins: HashMap<TaskId, u64>,
    task_destinations: HashMap<TaskId, u64>,
    pub current_dir: PathBuf,
    pub start_dir: PathBuf,
    pub entries: Vec<FileMetadata>,
    pub directory_entries: Vec<FileMetadata>,
    pub directory_entries_dir: Option<PathBuf>,
    pub name_filter: String,
    pub explorer_revision: u64,
    pub table_state: TableState,
    pub list_state: ListState,
    pub path_list_state: ListState,
    pub action_menu_state: ListState,
    pub backend: Arc<dyn StorageBackend>,
    pub locations: LocationRegistry,
    pub ssh_connection: Option<SshConnectionSpec>,
    pub ssh_home: Option<PathBuf>,
    pub ssh_cli: SshCliOptions,
    ssh_auth: Option<Arc<SshAuthBroker>>,
    pub preview_content: String,
    pub preview_lines: Vec<ratatui::text::Line<'static>>,
    pub preview_paragraph_cache: Option<ratatui::widgets::Paragraph<'static>>,
    pub preview_protocol: Option<&'static str>,
    pub terminal_info: TerminalInfo,
    pub refresh_alt_key: Option<KeySpec>,
    pub ui_layout: UiLayout,
    pub preview_last_click: Option<(Instant, u16, u16, PathBuf)>,
    pub preview_scroll: u16,
    pub duplicate_detector: Arc<DuplicateDetector>,
    pub view_mode: ViewMode,
    pub duplicates: Vec<DuplicateGroup>,
    pub duplicate_marks: HashMap<FileRef, DuplicateValidation>,
    pub duplicate_sort_by: DuplicateSortBy,
    pub duplicate_sort_direction: SortDirection,
    pub duplicate_group_filter: String,
    pub search_results: Vec<PathBuf>,
    pub sort_by: SortBy,
    pub sort_direction: SortDirection,
    pub show_hidden: bool,
    pub focus: Focus,
    pub input_mode: InputMode,
    pub input_value: String,
    pub filter_original: Option<String>,
    pub notifications: NotificationCenter,
    pub task_manager: TaskManager,
    pub selected_task_id: Option<TaskId>,
    pub task_details_scroll: u16,
    pub interactive_attention: HashSet<TaskId>,
    pub terminal_output_versions: HashMap<TaskId, u64>,
    pub config: Config,
    pub syntax_set: Option<Arc<SyntaxSet>>,
    pub theme_set: Option<Arc<ThemeSet>>,
    pub picker: Option<ratatui_image::picker::Picker>,
    pub waiting_to_quit: bool,
    pub pending_delete_confirm: Option<Vec<DeleteTarget>>,
    pub selected_paths: HashSet<PathBuf>,
    pub path_cursor: usize,
    pub path_suggestions: Vec<PathSuggestion>,
    pub path_suggestion_index: Option<usize>,
    pub path_suggestion_request_id: u64,
    pub path_suggestion_cancel: Option<CancellationToken>,
    pub path_suggestions_loading: bool,
    pub path_error: Option<String>,
    pub recent_paths: Vec<String>,
    pub action_menu_open: bool,
    pub active_terminal: Option<TerminalKey>,
    pub terminals: HashMap<TerminalKey, TerminalSession>,
    pub original_image: Option<Arc<PreviewImage>>,
    pub preview_image: Option<Arc<ratatui_image::protocol::Protocol>>,
    pub image_preview_hidden: bool,
    pub(crate) ssh_auth_visible: bool,
    pub force_image_redraw: bool,
    pub preview_render_key: Option<PreviewRenderKey>,
    pub preview_pending_key: Option<PreviewRenderKey>,
    pub preview_encoded_cache: VecDeque<(PreviewRenderKey, Arc<ratatui_image::protocol::Protocol>)>,
    pub preview_generation: u64,
    pub preview_request_id: u64,
    pub preview_loading: Option<PreviewLoading>,
    pub previewer_registry: PreviewerRegistry,
    pub previewer_approvals: HashSet<[u8; 32]>,
    pub matched_previewer: Option<MatchedPreviewer>,
    pub external_preview_state: Option<ExternalPreviewPaneState>,
    pub project_preview_badge: bool,
    pub preview_external_stage: Option<PreviewStage>,
    pub preview_external_progress: Option<(u64, u64)>,
    pub external_prompt_yes_rect: Option<Rect>,
    pub external_prompt_no_rect: Option<Rect>,
    pub preview_image_dims: (u32, u32),
    pub preview_zoom: f32,
    pub preview_pan: (i32, i32),
    pub image_scale_mode: ImageScaleMode,
    pub image_background: ImageBackground,
    pub show_guide_overlay: bool,
    pub esc_timer: Option<std::time::Instant>,
    pub pending_action: Option<ActionConfig>,
    pub pending_refresh: bool,
    pub status_dir_marquee: MarqueeState,
    pub explorer_marquee: MarqueeState,
    pub duplicate_prefix_marquee: MarqueeState,
    pub duplicate_path_marquee: MarqueeState,
    pub search_result_marquee: MarqueeState,
    pub activity: Option<ActivityState>,
    pub activity_id: u64,
    pub pending_directory_load: Option<PendingDirectoryLoad>,
    pub view_history: Vec<ViewSnapshot>,
    pub terminal_origin: Option<ViewSnapshot>,
    pub file_info: Option<crate::tui::components::file_info::FileInfoState>,
    pub file_info_request_id: u64,
    pub action_elevated_now: bool,
    pub input_control: Option<crate::tui::handler::InputControl>,
    pub protocol_challenge_done: bool,
    pub protocol_challenge_pending: bool,
    pub protocol_challenge_timeout_ms: u64,
    pub protocol_challenge_cancel: Arc<AtomicBool>,
    pub protocol_challenge_handle: Option<tokio::task::JoinHandle<()>>,
    pub terminal_io_lock: Arc<StdMutex<()>>,
    pub action_inputs: Vec<String>,
    pub action_placeholders: Vec<(usize, String)>,
    pub action_focus_idx: usize,
    pub explorer_area: Rect,
    pub preview_area: Rect,
    pub last_click: Option<(std::time::Instant, u16, u16)>,
    pub menu_position: Option<(u16, u16)>,
    pub event_tx: Option<tokio::sync::mpsc::Sender<crate::tui::events::TuiEvent>>,
    pub preview_service: Option<PreviewService>,
    pub preview_token: Option<CancellationToken>,
    pub preview_prefetch_token: Option<CancellationToken>,
    pub last_terminal_version: Option<(TerminalKey, u64)>,
    pub slideshow_active: bool,
    pub slideshow_interval: Duration,
    pub last_slideshow_tick: Instant,
}

#[derive(PartialEq, Debug, Clone, Copy)]
pub enum Focus {
    Explorer,
    Preview,
    DuplicateGroups,
    DuplicatePaths,
    Terminal,
}

#[derive(PartialEq, Clone, Copy, Debug)]
pub enum ViewMode {
    Explorer,
    Duplicates,
    Search,
    Tasks,
}

#[derive(PartialEq, Clone, Copy, Debug)]
pub enum InputMode {
    Normal,
    Search,
    Path,
    Filter,
    DuplicateFilter,
    Action,
}

#[derive(PartialEq, Clone, Copy, Debug)]
pub enum SortBy {
    Name,
    Size,
    Date,
}

#[derive(PartialEq, Clone, Copy, Debug)]
pub enum DuplicateSortBy {
    Count,
    ReclaimableSize,
    Hash,
}

fn truncate_middle_width(text: &str, max_width: usize) -> String {
    if max_width == 0 {
        return String::new();
    }
    if text.width() <= max_width {
        return text.to_string();
    }
    if max_width == 1 {
        return "…".to_string();
    }
    let budget = max_width - 1;
    if let Some(ext_start) = text.rfind('.').filter(|i| *i > 0) {
        let ext = &text[ext_start..];
        let ext_width = ext.width();
        if ext_width + 1 < budget {
            let prefix_budget = budget - ext_width;
            let mut prefix = String::new();
            let mut used = 0;
            for ch in text[..ext_start].chars() {
                let w = ch.width().unwrap_or(0);
                if used + w > prefix_budget {
                    break;
                }
                used += w;
                prefix.push(ch);
            }
            if !prefix.is_empty() {
                return format!("{}…{}", prefix, ext);
            }
        }
    }
    let left_budget = budget / 2;
    let right_budget = budget - left_budget;
    let mut left = String::new();
    let mut used = 0;
    for ch in text.chars() {
        let w = ch.width().unwrap_or(0);
        if used + w > left_budget {
            break;
        }
        used += w;
        left.push(ch);
    }
    let mut right_chars: Vec<char> = Vec::new();
    let mut used_right = 0;
    for ch in text.chars().rev() {
        let w = ch.width().unwrap_or(0);
        if used_right + w > right_budget {
            break;
        }
        used_right += w;
        right_chars.push(ch);
    }
    right_chars.reverse();
    let right: String = right_chars.into_iter().collect();
    format!("{}…{}", left, right)
}

struct OpenedLocation {
    backend: Arc<dyn StorageBackend>,
    start_path: PathBuf,
    label: String,
    ssh_connection: Option<SshConnectionSpec>,
    ssh_home: Option<PathBuf>,
}

fn open_non_ssh_location(path_str: &str, config: &Config) -> Result<OpenedLocation> {
    open_non_ssh_location_impl(path_str, config)
}

fn open_non_ssh_location_impl(path_str: &str, config: &Config) -> Result<OpenedLocation> {
    let (backend, start_path, label): (Arc<dyn StorageBackend>, PathBuf, String) = if path_str
        .starts_with("od://")
    {
        let trimmed = path_str.trim_start_matches("od://").trim_start_matches('/');
        let relative_path = if trimmed.is_empty() {
            PathBuf::from("/")
        } else {
            PathBuf::from("/").join(trimmed)
        };
        let token_path = crate::core::onedrive::existing_token_path().ok_or_else(|| {
            anyhow::anyhow!("Cannot determine OneDrive token path (set XDG_STATE_HOME or HOME)")
        })?;
        let token_data = if token_path.exists() {
            crate::core::onedrive::load_token(&token_path)?
        } else {
            anyhow::bail!("OneDrive not authenticated. Run `tmado --onedrive-auth` first.")
        };
        let token_save_path =
            Some(crate::core::onedrive::default_token_path().unwrap_or_else(|| token_path.clone()));
        let auth_client = crate::core::onedrive::auth::create_client(
            config
                .storage
                .onedrive
                .configured_client_id()
                .ok_or_else(|| anyhow::anyhow!("OneDrive client_id is not configured; set [storage.onedrive] client_id in tmado.toml or the user config"))?,
            &config.storage.onedrive.tenant_id,
            config.storage.onedrive.configured_redirect_uri()
        )?;
        (
            Arc::new(
                crate::core::onedrive::OneDriveBackend::new(
                    token_data,
                    auth_client,
                    token_save_path,
                )
                .with_refresh_backoff_secs(config.storage.onedrive.refresh_backoff_secs),
            ),
            relative_path,
            "OneDrive".to_string(),
        )
    } else if path_str.starts_with("rc://") {
        let parts: Vec<&str> = path_str
            .trim_start_matches("rc://")
            .splitn(2, '/')
            .collect();
        let remote = parts[0].to_string();
        anyhow::ensure!(
            !remote.is_empty()
                && !remote.starts_with('-')
                && !remote.contains(':')
                && !remote.chars().any(char::is_control),
            "Invalid rclone remote"
        );
        let relative_path = PathBuf::from(parts.get(1).unwrap_or(&""));
        (
            Arc::new(crate::core::rclone::RcloneBackend::new(remote)),
            relative_path,
            "rclone".to_string(),
        )
    } else {
        let path = crate::core::expand_path(&PathBuf::from(path_str));
        let start_path = if path.exists() {
            std::fs::canonicalize(path)?
        } else {
            std::fs::canonicalize(std::env::current_dir()?)?
        };
        (Arc::new(LocalBackend), start_path, "Local".to_string())
    };
    Ok(OpenedLocation {
        backend,
        start_path,
        label,
        ssh_connection: None,
        ssh_home: None,
    })
}

fn resolve_local_jump_target(
    input: &str,
    current_dir: &Path,
) -> Result<(PathBuf, Option<PathBuf>)> {
    if input.is_empty() {
        anyhow::bail!("Path is empty");
    }
    let input_path = Path::new(input);
    let target = if input.starts_with('~') {
        crate::core::expand_path(input_path)
    } else if input_path.is_absolute() {
        input_path.to_path_buf()
    } else {
        current_dir.join(input_path)
    };
    let metadata = std::fs::metadata(&target).map_err(|error| match error.kind() {
        std::io::ErrorKind::NotFound => anyhow::anyhow!("Path not found: {}", input),
        std::io::ErrorKind::PermissionDenied => {
            anyhow::anyhow!("Permission denied: {}", target.display())
        }
        _ => anyhow::anyhow!("Cannot access {}: {}", target.display(), error),
    })?;
    if metadata.is_dir() {
        let canonical = std::fs::canonicalize(&target)
            .map_err(|error| anyhow::anyhow!("Cannot access {}: {}", target.display(), error))?;
        return Ok((canonical, None));
    }
    if metadata.is_file() {
        let Some(file_name) = target.file_name() else {
            anyhow::bail!("Invalid file path: {}", input);
        };
        let parent = target
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("/"));
        let canonical_parent = std::fs::canonicalize(parent)
            .map_err(|error| anyhow::anyhow!("Cannot access {}: {}", parent.display(), error))?;
        let select = canonical_parent.join(file_name);
        return Ok((canonical_parent, Some(select)));
    }
    anyhow::bail!("Path is not a file or directory: {}", input)
}

async fn open_ssh_location(
    dest: SshDestination,
    explicit_path: Option<String>,
    from_uri: bool,
    config: &Config,
    cli: &SshCliOptions,
    auth: Option<Arc<SshAuthBroker>>,
) -> Result<OpenedLocation> {
    let spec = SshConnectionSpec::from_destination(dest, cli, &config.storage.ssh)?;
    let (backend, home) = match auth {
        Some(auth) => {
            SshBackend::connect_with_auth(spec.clone(), &config.storage.ssh, auth).await?
        }
        None => SshBackend::connect(spec.clone(), &config.storage.ssh).await?,
    };
    let start_path = if let Some(path) = explicit_path {
        if path == "." {
            let default = config.storage.ssh.default_path.trim();
            if default.is_empty() || default == "." {
                home.clone()
            } else {
                ssh::resolve_remote_path(default, &home, &home)
            }
        } else {
            ssh::resolve_remote_path(&path, &home, &home)
        }
    } else if from_uri {
        home.clone()
    } else {
        let default = config.storage.ssh.default_path.trim();
        if default.is_empty() || default == "." {
            home.clone()
        } else {
            ssh::resolve_remote_path(default, &home, &home)
        }
    };
    let label = format!("SSH {}", spec.display_destination());
    Ok(OpenedLocation {
        backend: Arc::new(backend),
        start_path,
        label,
        ssh_connection: Some(spec),
        ssh_home: Some(home),
    })
}

pub(crate) fn ssh_remote_backend_warning(
    path_str: &str,
    ssh_cli: &SshCliOptions,
) -> Option<String> {
    if ssh_cli.destination.is_none() {
        return None;
    }
    let backend = if path_str.starts_with("od://") {
        "OneDrive"
    } else if path_str.starts_with("rc://") {
        "rclone"
    } else {
        return None;
    };
    Some(format!(
        "--ssh is set: treating {} as an SSH remote path, not {}",
        path_str, backend
    ))
}

async fn open_start_location(
    path_str: &str,
    config: &Config,
    ssh_cli: &SshCliOptions,
    auth: Option<Arc<SshAuthBroker>>,
) -> Result<OpenedLocation> {
    let uri = if path_str.starts_with("ssh://") {
        Some(ssh::parse_ssh_uri(path_str)?)
    } else {
        None
    };
    if ssh_cli.destination.is_some() || uri.is_some() {
        let (dest, explicit_path, from_uri) = match (ssh_cli.destination.as_deref(), uri) {
            (Some(dest_str), Some((uri_dest, uri_path))) => {
                let cli_dest = ssh::parse_ssh_destination(dest_str)?;
                if cli_dest != uri_dest {
                    anyhow::bail!("--ssh destination and ssh:// URI host differ");
                }
                (uri_dest, uri_path, true)
            }
            (Some(dest_str), None) => {
                let dest = ssh::parse_ssh_destination(dest_str)?;
                let explicit = if path_str.is_empty() || path_str == "." {
                    None
                } else {
                    Some(path_str.to_string())
                };
                (dest, explicit, false)
            }
            (None, Some((uri_dest, uri_path))) => (uri_dest, uri_path, true),
            (None, None) => unreachable!(),
        };
        return open_ssh_location(dest, explicit_path, from_uri, config, ssh_cli, auth).await;
    }
    if ssh_cli.has_extra_options() {
        anyhow::bail!("--ssh-option/--ssh-arg/--ssh-config/--ssh-identity/--ssh-jump require --ssh or an ssh:// URI");
    }
    open_non_ssh_location(path_str, config)
}

struct CapturedCommand {
    status: Option<std::process::ExitStatus>,
    stdout: String,
    stderr: String,
}

async fn read_capped<R: tokio::io::AsyncRead + Unpin>(mut reader: Option<R>, cap: usize) -> String {
    let Some(reader) = reader.as_mut() else {
        return String::new();
    };
    let mut buffer = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        match reader.read(&mut chunk).await {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                buffer.extend_from_slice(&chunk[..n]);
                if buffer.len() > cap {
                    let start = buffer.len() - cap;
                    buffer.drain(..start);
                }
            }
        }
    }
    String::from_utf8_lossy(&buffer).to_string()
}

async fn run_captured_command(
    mut command: tokio::process::Command,
    token: &CancellationToken,
) -> std::io::Result<CapturedCommand> {
    command
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    let mut child = command.spawn()?;
    let out_handle = tokio::spawn(read_capped(child.stdout.take(), 8192));
    let err_handle = tokio::spawn(read_capped(child.stderr.take(), 8192));
    let status = if token.is_cancelled() {
        let _ = child.kill().await;
        let _ = child.wait().await;
        None
    } else {
        tokio::select! {
            status = child.wait() => Some(status?),
            _ = token.cancelled() => {
                let _ = child.kill().await;
                let _ = child.wait().await;
                None
            }
        }
    };
    let stdout = out_handle.await.unwrap_or_default();
    let stderr = err_handle.await.unwrap_or_default();
    Ok(CapturedCommand {
        status,
        stdout,
        stderr,
    })
}

fn captured_output_detail(command: &str, captured: &CapturedCommand) -> Option<String> {
    let mut parts = vec![format!("Command: {}", command)];
    let stderr = captured.stderr.trim_end();
    let stdout = captured.stdout.trim_end();
    if !stderr.is_empty() {
        parts.push(format!("stderr:\n{}", stderr));
    }
    if !stdout.is_empty() {
        parts.push(format!("stdout:\n{}", stdout));
    }
    Some(parts.join("\n"))
}

impl App {
    #[allow(dead_code)]
    pub async fn new(
        path: PathBuf,
        db_path: PathBuf,
        config_path: Option<PathBuf>,
        skip_confirm: bool,
    ) -> Result<Self> {
        Self::new_with_options(
            path,
            Some(db_path),
            config_path,
            skip_confirm,
            SshCliOptions::default(),
        )
        .await
    }

    pub async fn new_with_options(
        path: PathBuf,
        db_path: Option<PathBuf>,
        config_path: Option<PathBuf>,
        skip_confirm: bool,
        ssh_cli: SshCliOptions,
    ) -> Result<Self> {
        Self::new_with_auth(path, db_path, config_path, skip_confirm, ssh_cli, None).await
    }

    pub(crate) async fn new_with_auth(
        path: PathBuf,
        db_path: Option<PathBuf>,
        config_path: Option<PathBuf>,
        skip_confirm: bool,
        ssh_cli: SshCliOptions,
        ssh_auth: Option<Arc<SshAuthBroker>>,
    ) -> Result<Self> {
        log::debug!("App::new called with path: {:?}", path);
        let path_str = path.to_string_lossy().to_string();
        let startup_warning = ssh_remote_backend_warning(&path_str, &ssh_cli);
        let previewer_registry = PreviewerRegistry::load(
            config_path.as_deref(),
            Config::user_config_path().as_deref(),
            Some(Path::new("tmado.toml")),
        );
        crate::tui::external_preview::cleanup_stale_preview_temps();
        let mut config = Config::load(config_path)?;
        // `[preview.external]` trust/auto_load/limits are trusted-config only.
        // Project-local tmado.toml may not alter them, even though other
        // settings can still override user config.
        config.preview.external = previewer_registry.external.clone();
        let cache_limits = crate::core::cache::CacheLimits {
            max_entries: config.cache.max_entries,
            max_age_days: config.cache.max_age_days,
        };
        let cache = match db_path {
            Some(db_path) => crate::core::cache::Cache::open_or_disabled(&db_path, cache_limits),
            None => {
                log::warn!("No cache directory available; continuing without persistent cache");
                crate::core::cache::Cache::disabled()
            }
        };
        let opened = open_start_location(&path_str, &config, &ssh_cli, ssh_auth.clone()).await?;
        let backend = opened.backend;
        let start_path = opened.start_path;
        let backend_label = opened.label;
        let ssh_connection = opened.ssh_connection;
        let ssh_home = opened.ssh_home;

        let mut final_config = config;
        if skip_confirm {
            final_config.confirm_quit = false;
        }
        let term_env = std::env::var("TERM").ok();
        let term_program = std::env::var("TERM_PROGRAM")
            .ok()
            .or_else(|| std::env::var("LC_TERMINAL").ok());
        let multiplexer = if std::env::var("TMUX").is_ok() {
            Some("tmux".to_string())
        } else if term_env
            .as_deref()
            .map(|term| term.starts_with("screen"))
            .unwrap_or(false)
        {
            Some("screen".to_string())
        } else if term_env
            .as_deref()
            .map(|term| term.starts_with("tmux"))
            .unwrap_or(false)
        {
            Some("tmux".to_string())
        } else {
            None
        };
        let forced_protocol = Self::parse_preview_protocol(&final_config.preview.protocol);
        let in_multiplexer = multiplexer.is_some();
        let lc_terminal = std::env::var("LC_TERMINAL").ok();
        let wezterm_env_present = std::env::var("WEZTERM_EXECUTABLE")
            .map(|v| !v.is_empty())
            .unwrap_or(false)
            || std::env::var("WEZTERM_PANE")
                .map(|v| !v.is_empty())
                .unwrap_or(false);
        let env_wezterm = Self::env_indicates_wezterm(
            std::env::var("TERM_PROGRAM").ok().as_deref(),
            lc_terminal.as_deref(),
            wezterm_env_present,
        );
        log::debug!(
            "Terminal detection env: TERM={:?} TERM_PROGRAM={:?} LC_TERMINAL={:?} WEZTERM_EXECUTABLE={:?} WEZTERM_PANE={:?} SSH_CONNECTION={:?} SSH_TTY={:?} TMUX={:?} env_wezterm={}",
            term_env,
            term_program,
            lc_terminal,
            std::env::var("WEZTERM_EXECUTABLE").ok(),
            std::env::var("WEZTERM_PANE").ok(),
            std::env::var("SSH_CONNECTION").ok(),
            std::env::var("SSH_TTY").ok(),
            std::env::var("TMUX").ok(),
            env_wezterm,
        );
        let mut detected_source = ProtocolSource::AutoQuery;
        let terminal_version: Option<String> = None;
        let mut picker_query_elapsed_ms = 0u64;
        let picker = if forced_protocol == Some(ProtocolType::Halfblocks) {
            detected_source = ProtocolSource::Config;
            Picker::halfblocks()
        } else {
            let mut picker = if in_multiplexer {
                detected_source = ProtocolSource::MultiplexerFallback;
                Picker::halfblocks()
            } else {
                let query_started = Instant::now();
                let result = Picker::from_query_stdio();
                picker_query_elapsed_ms = query_started.elapsed().as_millis() as u64;
                match result {
                    Ok(picker) => picker,
                    Err(_) => {
                        detected_source = ProtocolSource::QueryFallback;
                        log::warn!("Terminal query failed, falling back to Halfblocks");
                        Picker::halfblocks()
                    }
                }
            };
            if let Some(protocol) = forced_protocol {
                detected_source = ProtocolSource::Config;
                picker.set_protocol_type(protocol);
            } else if env_wezterm {
                detected_source = ProtocolSource::EnvHint;
                picker.set_protocol_type(ProtocolType::Iterm2);
            }
            picker
        };
        let protocol_challenge_done = forced_protocol.is_some() || env_wezterm;
        let protocol_challenge_timeout_ms = Self::challenge_timeout_ms(picker_query_elapsed_ms);
        let preview_protocol = Some(Self::protocol_label(picker.protocol_type()));
        let picker_font_size = picker.font_size();
        let terminal_info = TerminalInfo {
            term: term_env,
            term_program,
            multiplexer,
            terminal_version,
            detected_protocol: Some(picker.protocol_type()),
            detected_source,
            current_protocol: Some(picker.protocol_type()),
            font_size: (picker_font_size.width, picker_font_size.height),
            backend: backend_label,
            app_version: env!("CARGO_PKG_VERSION"),
        };
        let refresh_alt_key = KeySpec::parse_refresh_alt(&final_config.input.refresh_alt_key);
        log::debug!(
            "Preview picker: protocol={:?}, source={:?}, font_size={:?}, challenge_done={}, query_elapsed_ms={}, challenge_timeout_ms={}",
            picker.protocol_type(),
            detected_source,
            picker.font_size(),
            protocol_challenge_done,
            picker_query_elapsed_ms,
            protocol_challenge_timeout_ms,
        );
        let task_manager = TaskManager::new(&final_config.tasks);

        let mut app = Self {
            tabs: Vec::new(),
            active_tab: 0,
            next_tab_id: 2,
            backend_instance_id: 1,
            next_backend_instance_id: 2,
            tab_bar_hits: Vec::new(),
            queued_backends: HashMap::new(),
            pending_transfers: HashMap::new(),
            transfer_conflicts: HashMap::new(),
            active_transfer_conflicts: None,
            reopen_transfer_conflicts: None,
            task_origins: HashMap::new(),
            task_destinations: HashMap::new(),
            current_dir: start_path.clone(),
            start_dir: start_path,
            entries: Vec::new(),
            directory_entries: Vec::new(),
            directory_entries_dir: None,
            name_filter: String::new(),
            explorer_revision: 0,
            table_state: TableState::default(),
            list_state: ListState::default(),
            path_list_state: ListState::default(),
            action_menu_state: ListState::default(),
            locations: {
                let mut locations = LocationRegistry::new();
                locations.insert(1, Arc::clone(&backend), terminal_info.backend.clone());
                locations
            },
            backend,
            ssh_connection,
            ssh_home,
            ssh_cli,
            ssh_auth,
            preview_content: String::new(),
            preview_lines: Vec::new(),
            preview_paragraph_cache: None,
            preview_protocol,
            terminal_info,
            refresh_alt_key,
            ui_layout: UiLayout::default(),
            preview_last_click: None,
            preview_scroll: 0,
            duplicate_detector: Arc::new(DuplicateDetector::new(cache)),
            view_mode: ViewMode::Explorer,
            duplicates: Vec::new(),
            duplicate_marks: HashMap::new(),
            duplicate_sort_by: DuplicateSortBy::Count,
            duplicate_sort_direction: SortDirection::Descending,
            duplicate_group_filter: String::new(),
            search_results: Vec::new(),
            sort_by: SortBy::Name,
            sort_direction: SortDirection::Ascending,
            show_hidden: final_config.show_hidden,
            focus: Focus::Explorer,
            input_mode: InputMode::Normal,
            input_value: String::new(),
            filter_original: None,
            path_cursor: 0,
            path_suggestions: Vec::new(),
            path_suggestion_index: None,
            path_suggestion_request_id: 0,
            path_suggestion_cancel: None,
            path_suggestions_loading: false,
            path_error: None,
            recent_paths: Vec::new(),
            notifications: NotificationCenter::new(),
            task_manager,
            selected_task_id: None,
            task_details_scroll: 0,
            interactive_attention: HashSet::new(),
            terminal_output_versions: HashMap::new(),
            config: final_config.clone(),
            syntax_set: None,
            theme_set: None,
            picker: Some(picker),
            waiting_to_quit: false,
            pending_delete_confirm: None,
            selected_paths: HashSet::new(),
            action_menu_open: false,
            active_terminal: None,
            terminals: HashMap::new(),
            original_image: None,
            preview_image: None,
            image_preview_hidden: false,
            ssh_auth_visible: false,
            force_image_redraw: false,
            preview_render_key: None,
            preview_pending_key: None,
            preview_encoded_cache: VecDeque::new(),
            preview_generation: 0,
            preview_request_id: 0,
            preview_loading: None,
            previewer_registry,
            previewer_approvals: HashSet::new(),
            matched_previewer: None,
            external_preview_state: None,
            project_preview_badge: false,
            preview_external_stage: None,
            preview_external_progress: None,
            external_prompt_yes_rect: None,
            external_prompt_no_rect: None,
            preview_image_dims: (0, 0),
            preview_zoom: 1.0,
            preview_pan: (0, 0),
            image_scale_mode: final_config.image_scale_mode,
            image_background: final_config.image_background,
            show_guide_overlay: false,
            esc_timer: None,
            pending_action: None,
            pending_refresh: false,
            status_dir_marquee: MarqueeState::new(),
            explorer_marquee: MarqueeState::new(),
            duplicate_prefix_marquee: MarqueeState::new(),
            duplicate_path_marquee: MarqueeState::new(),
            search_result_marquee: MarqueeState::new(),
            activity: None,
            activity_id: 0,
            pending_directory_load: None,
            view_history: Vec::new(),
            terminal_origin: None,
            file_info: None,
            file_info_request_id: 0,
            action_elevated_now: false,
            input_control: None,
            protocol_challenge_done,
            protocol_challenge_pending: false,
            protocol_challenge_timeout_ms,
            protocol_challenge_cancel: Arc::new(AtomicBool::new(false)),
            protocol_challenge_handle: None,
            terminal_io_lock: Arc::new(StdMutex::new(())),
            action_inputs: Vec::new(),
            action_placeholders: Vec::new(),
            action_focus_idx: 0,
            explorer_area: Rect::default(),
            preview_area: Rect::default(),
            last_click: None,
            menu_position: None,
            event_tx: None,
            preview_service: None,
            preview_token: None,
            preview_prefetch_token: None,
            last_terminal_version: None,
            slideshow_active: false,
            slideshow_interval: Duration::from_secs(3),
            last_slideshow_tick: Instant::now(),
        };
        app.refresh_entries().await?;
        if let Some(warning) = startup_warning {
            app.notify(NotificationLevel::Warning, warning);
        }
        app.tabs.push(app.snapshot_tab(1));
        Ok(app)
    }

    fn snapshot_tab(&self, id: u64) -> WorkspaceTab {
        WorkspaceTab {
            id,
            backend_instance_id: self.backend_instance_id,
            backend: Arc::clone(&self.backend),
            current_dir: self.current_dir.clone(),
            start_dir: self.start_dir.clone(),
            ssh_connection: self.ssh_connection.clone(),
            ssh_home: self.ssh_home.clone(),
            backend_label: self.terminal_info.backend.clone(),
            entries: self.entries.clone(),
            directory_entries: self.directory_entries.clone(),
            directory_entries_dir: self.directory_entries_dir.clone(),
            name_filter: self.name_filter.clone(),
            table_state: self.table_state.clone(),
            selected_paths: self.selected_paths.clone(),
            duplicate_marks: self.duplicate_marks.clone(),
            sort_by: self.sort_by,
            sort_direction: self.sort_direction,
            dirty: self
                .tabs
                .get(self.active_tab)
                .map(|tab| tab.dirty)
                .unwrap_or(false),
        }
    }

    fn save_active_tab(&mut self) {
        let id = self.tabs[self.active_tab].id;
        self.tabs[self.active_tab] = self.snapshot_tab(id);
    }

    pub async fn new_tab(&mut self) -> Result<()> {
        if self.focus == Focus::Terminal {
            anyhow::bail!("Detach the terminal before creating a tab");
        }
        self.save_active_tab();
        let mut tab = self.tabs[self.active_tab].clone();
        tab.id = self.next_tab_id;
        self.next_tab_id += 1;
        self.tabs.push(tab);
        self.switch_tab(self.tabs.len() - 1).await
    }

    pub async fn switch_tab(&mut self, index: usize) -> Result<()> {
        if self.focus == Focus::Terminal {
            anyhow::bail!("Detach the terminal before switching tabs");
        }
        if index >= self.tabs.len() || index == self.active_tab {
            return Ok(());
        }
        self.active_transfer_conflicts = None;
        self.reopen_transfer_conflicts = None;
        self.cancel_activity();
        self.save_active_tab();
        self.active_tab = index;
        let tab = self.tabs[index].clone();
        let dirty = tab.dirty;
        self.backend = tab.backend;
        self.backend_instance_id = tab.backend_instance_id;
        self.current_dir = tab.current_dir;
        self.start_dir = tab.start_dir;
        self.ssh_connection = tab.ssh_connection;
        self.ssh_home = tab.ssh_home;
        self.terminal_info.backend = tab.backend_label;
        self.register_current_location();
        self.entries = tab.entries;
        self.directory_entries = tab.directory_entries;
        self.directory_entries_dir = tab.directory_entries_dir;
        self.name_filter = tab.name_filter;
        self.table_state = tab.table_state;
        self.selected_paths = tab.selected_paths;
        self.duplicate_marks = tab.duplicate_marks;
        self.sort_by = tab.sort_by;
        self.sort_direction = tab.sort_direction;
        self.explorer_revision = self.explorer_revision.wrapping_add(1);
        self.view_mode = ViewMode::Explorer;
        self.focus = Focus::Explorer;
        self.view_history.clear();
        self.slideshow_active = false;
        self.update_preview().await?;
        if dirty {
            self.begin_directory_load_background(
                self.current_dir.clone(),
                DirectoryLoadMode::Refresh,
                self.current_preview_path(),
            )
            .await?;
        }
        Ok(())
    }

    pub async fn close_tab(&mut self) -> Result<()> {
        if self.focus == Focus::Terminal {
            anyhow::bail!("Detach the terminal before closing tabs");
        }
        if self.tabs.len() == 1 {
            anyhow::bail!("The last tab cannot be closed");
        }
        let old = self.active_tab;
        let next = if old + 1 < self.tabs.len() {
            old + 1
        } else {
            old - 1
        };
        self.switch_tab(next).await?;
        self.tabs.remove(old);
        if old < self.active_tab {
            self.active_tab -= 1;
        }
        Ok(())
    }

    fn register_current_location(&mut self) {
        self.locations.insert(
            self.backend_instance_id,
            Arc::clone(&self.backend),
            self.terminal_info.backend.clone(),
        );
    }

    fn remember_queued_backend(&mut self, id: TaskId) {
        self.queued_backends.insert(
            id,
            QueuedBackend {
                backend: Arc::clone(&self.backend),
                ssh: self.ssh_connection.clone(),
                location_id: self.backend_instance_id,
            },
        );
        self.remember_task_origin(id);
    }

    fn remember_task_origin(&mut self, id: TaskId) {
        let tab_id = self.tabs[self.active_tab].id;
        let location = StorageLocation::new(
            self.backend_instance_id,
            self.backend.as_ref(),
            self.current_dir.clone(),
        )
        .ok();
        let context = crate::tui::tasks::TaskOriginContext {
            backend: Arc::clone(&self.backend),
            backend_instance_id: self.backend_instance_id,
            current_dir: self.current_dir.clone(),
            start_dir: self.start_dir.clone(),
            ssh_connection: self.ssh_connection.clone(),
            ssh_home: self.ssh_home.clone(),
            backend_label: self.terminal_info.backend.clone(),
        };
        self.task_origins.insert(id, tab_id);
        if let Some(task) = self.task_manager.get_mut(id) {
            task.origin_tab = Some(tab_id);
            task.origin_location = location;
            task.origin_context = Some(context);
        }
    }

    pub fn attach_preview_service(
        &mut self,
        tx: tokio::sync::mpsc::Sender<crate::tui::events::TuiEvent>,
    ) {
        self.event_tx = Some(tx.clone());
        let service = PreviewService::new(tx);
        if let Some(picker) = self.picker.clone() {
            service.set_picker(picker);
        }
        service.set_encode_delay_ms(self.config.preview.encode_delay_ms);
        self.preview_service = Some(service);
    }

    pub fn request_quit(&mut self) -> bool {
        if !self.config.confirm_quit {
            return true;
        }
        let is_first_screen =
            self.view_mode == ViewMode::Explorer && self.current_dir == self.start_dir;
        if is_first_screen {
            true
        } else {
            self.waiting_to_quit = true;
            false
        }
    }

    fn path_input_home(&self) -> Option<PathBuf> {
        if self.ssh_connection.is_some() {
            self.ssh_home.clone()
        } else if self.backend.kind() == BackendKind::Local {
            std::env::var("HOME")
                .ok()
                .filter(|value| !value.is_empty())
                .map(PathBuf::from)
        } else {
            None
        }
    }

    pub fn current_path_for_input(&self) -> String {
        self.compact_current_dir()
    }

    fn uses_current_backend_for_input(&self, input: &str) -> bool {
        if self.backend.kind() == BackendKind::Local {
            return false;
        }
        if !input.starts_with('/') && !input.starts_with('~') {
            return true;
        }
        let current = self.current_path_for_input();
        let with_slash = format!("{}/", current.trim_end_matches('/'));
        if input == current || input.starts_with(&with_slash) {
            return true;
        }
        if self.backend.kind() == BackendKind::OneDrive {
            if input == "/" {
                return true;
            }
            for root in ["/onedrive", "/sites", "/shared"] {
                if input == root || input.starts_with(&format!("{}/", root)) {
                    return true;
                }
            }
        }
        false
    }

    pub(crate) async fn resolve_backend_jump_target(
        backend: &Arc<dyn StorageBackend>,
        target: PathBuf,
    ) -> (PathBuf, Option<PathBuf>) {
        if target.as_os_str().is_empty() || target == Path::new("/") {
            return (target, None);
        }
        if let Ok(metadata) = backend.get_metadata(&target).await {
            if !metadata.is_dir {
                let parent = target
                    .parent()
                    .filter(|parent| !parent.as_os_str().is_empty())
                    .unwrap_or_else(|| Path::new("/"))
                    .to_path_buf();
                let select = target.file_name().map(|name| parent.join(name));
                return (parent, select);
            }
        }
        (target, None)
    }

    pub async fn navigate_to(&mut self, path_str: &str) -> Result<()> {
        log::debug!("Attempting to navigate to: {}", path_str);
        if path_str.is_empty() {
            anyhow::bail!("Path is empty");
        }
        if path_str.starts_with("tab://") {
            anyhow::ensure!(
                WORKSPACE_TABS_ENABLED,
                "tab:// navigation is disabled in this release"
            );
            let (id, suffix) = parse_tab_path(path_str).map_err(anyhow::Error::msg)?;
            let index = self
                .tabs
                .iter()
                .position(|tab| tab.id == id)
                .context("Destination tab no longer exists")?;
            self.switch_tab(index).await?;
            if suffix.is_empty() {
                return Ok(());
            }
            let target = self.current_dir.join(suffix);
            let previous_dir = self.current_dir.clone();
            let backend = Arc::clone(&self.backend);
            let cancel = CancellationToken::new();
            let job_cancel = cancel.clone();
            let job = async move {
                let (dir, select_path) = App::resolve_backend_jump_target(&backend, target).await;
                let result = backend
                    .list_directory_cancellable(&dir, job_cancel)
                    .await
                    .map_err(|error| format!("{:#}", error));
                DirectoryJobOutcome {
                    path: dir,
                    result,
                    opened: None,
                    select_path,
                }
            };
            return self
                .begin_custom_directory_load(
                    PathBuf::from(path_str),
                    DirectoryLoadMode::Navigate,
                    None,
                    previous_dir,
                    true,
                    cancel,
                    job,
                )
                .await;
        }

        let switching_backend = if let Some(current) = &self.ssh_connection {
            if path_str.starts_with("ssh://") {
                let (dest, _) = ssh::parse_ssh_uri(path_str)?;
                dest.host != current.host || dest.user != current.user || dest.port != current.port
            } else {
                path_str.starts_with("od://") || path_str.starts_with("rc://")
            }
        } else {
            false
        };
        if let Some(current) = self.ssh_connection.clone().filter(|_| !switching_backend) {
            let home = self.ssh_home.clone().unwrap_or_else(|| PathBuf::from("/"));
            let target_path = if path_str.starts_with("ssh://") {
                let (dest, path_opt) = ssh::parse_ssh_uri(path_str)?;
                if dest.host != current.host
                    || dest.user != current.user
                    || dest.port != current.port
                {
                    anyhow::bail!(
                        "SSH mode cannot switch hosts; start a new tmado for {}",
                        path_str
                    );
                }
                match path_opt {
                    Some(path) => ssh::resolve_remote_path(&path, &self.current_dir, &home),
                    None => home,
                }
            } else if path_str.starts_with("od://") || path_str.starts_with("rc://") {
                anyhow::bail!("SSH mode cannot switch to another backend; start a new tmado");
            } else {
                ssh::resolve_remote_path(path_str, &self.current_dir, &home)
            };
            let previous_dir = self.current_dir.clone();
            let display = PathBuf::from(path_str);
            let cancel = CancellationToken::new();
            let cancel_for_job = cancel.clone();
            let backend = Arc::clone(&self.backend);
            let target_for_job = target_path.clone();
            let job = async move {
                let (dir, select_path) =
                    App::resolve_backend_jump_target(&backend, target_for_job).await;
                let result = backend
                    .list_directory_cancellable(&dir, cancel_for_job)
                    .await
                    .map_err(|error| format!("{:#}", error));
                DirectoryJobOutcome {
                    path: dir,
                    result,
                    opened: None,
                    select_path,
                }
            };
            return self
                .begin_custom_directory_load(
                    display,
                    DirectoryLoadMode::Navigate,
                    None,
                    previous_dir,
                    true,
                    cancel,
                    job,
                )
                .await;
        }

        if path_str.starts_with("ssh://") {
            let (dest, path_opt) = ssh::parse_ssh_uri(path_str)?;
            let cancel = CancellationToken::new();
            let cancel_for_job = cancel.clone();
            let config = self.config.clone();
            let cli = self.ssh_cli.clone();
            let auth = self.ssh_auth.clone();
            let display = PathBuf::from(path_str);
            let display_for_job = display.clone();
            let previous_dir = self.current_dir.clone();
            let job = async move {
                let opened = tokio::select! {
                    result = open_ssh_location(dest, path_opt, true, &config, &cli, auth) => result,
                    _ = cancel_for_job.cancelled() => Err(anyhow::anyhow!("Directory loading cancelled")),
                };
                match opened {
                    Ok(opened) => {
                        let (dir, select_path) = App::resolve_backend_jump_target(
                            &opened.backend,
                            opened.start_path.clone(),
                        )
                        .await;
                        let result = opened
                            .backend
                            .list_directory_cancellable(&dir, cancel_for_job.clone())
                            .await
                            .map_err(|error| format!("{:#}", error));
                        DirectoryJobOutcome {
                            path: dir,
                            result,
                            opened: Some(crate::tui::events::OpenedBackend {
                                backend: opened.backend,
                                ssh_connection: opened.ssh_connection,
                                ssh_home: opened.ssh_home,
                                label: opened.label,
                            }),
                            select_path,
                        }
                    }
                    Err(error) => DirectoryJobOutcome {
                        path: display_for_job,
                        result: Err(format!("{:#}", error)),
                        opened: None,
                        select_path: None,
                    },
                }
            };
            return self
                .begin_custom_directory_load(
                    display,
                    DirectoryLoadMode::Navigate,
                    None,
                    previous_dir,
                    true,
                    cancel,
                    job,
                )
                .await;
        }

        if path_str.starts_with("od://") || path_str.starts_with("rc://") {
            let cancel = CancellationToken::new();
            let cancel_for_job = cancel.clone();
            let path_str_owned = path_str.to_string();
            let config = self.config.clone();
            let display = PathBuf::from(path_str);
            let display_for_job = display.clone();
            let previous_dir = self.current_dir.clone();
            let job = async move {
                let opened = match open_non_ssh_location(&path_str_owned, &config) {
                    Ok(opened) => opened,
                    Err(error) => {
                        return DirectoryJobOutcome {
                            path: display_for_job,
                            result: Err(format!("{:#}", error)),
                            opened: None,
                            select_path: None,
                        };
                    }
                };
                let (dir, select_path) =
                    App::resolve_backend_jump_target(&opened.backend, opened.start_path.clone())
                        .await;
                let result = opened
                    .backend
                    .list_directory_cancellable(&dir, cancel_for_job.clone())
                    .await
                    .map_err(|error| format!("{:#}", error));
                DirectoryJobOutcome {
                    path: dir,
                    result,
                    opened: Some(crate::tui::events::OpenedBackend {
                        backend: opened.backend,
                        ssh_connection: opened.ssh_connection,
                        ssh_home: opened.ssh_home,
                        label: opened.label,
                    }),
                    select_path,
                }
            };
            return self
                .begin_custom_directory_load(
                    display,
                    DirectoryLoadMode::Navigate,
                    None,
                    previous_dir,
                    true,
                    cancel,
                    job,
                )
                .await;
        }

        let current_is_local = self.backend.kind() == BackendKind::Local;
        let use_current_backend =
            !current_is_local && self.uses_current_backend_for_input(path_str);
        let local_target = current_is_local
            || (!use_current_backend && (path_str.starts_with('/') || path_str.starts_with('~')));
        if local_target {
            let previous_dir = self.current_dir.clone();
            let (target_dir, select_path) = resolve_local_jump_target(path_str, &self.current_dir)?;
            if current_is_local {
                return self
                    .begin_directory_load_with_presentation(
                        target_dir,
                        DirectoryLoadMode::Navigate,
                        select_path,
                        previous_dir,
                        true,
                    )
                    .await;
            }
            let backend: Arc<dyn StorageBackend> = Arc::new(LocalBackend);
            let backend_for_job = Arc::clone(&backend);
            let cancel = CancellationToken::new();
            let cancel_for_job = cancel.clone();
            let target_for_job = target_dir.clone();
            let display = target_dir.clone();
            let job = async move {
                let result = backend_for_job
                    .list_directory_cancellable(&target_for_job, cancel_for_job)
                    .await
                    .map_err(|error| format!("{:#}", error));
                DirectoryJobOutcome {
                    path: target_for_job,
                    result,
                    opened: Some(crate::tui::events::OpenedBackend {
                        backend,
                        ssh_connection: None,
                        ssh_home: None,
                        label: "Local".to_string(),
                    }),
                    select_path: None,
                }
            };
            return self
                .begin_custom_directory_load(
                    display,
                    DirectoryLoadMode::Navigate,
                    select_path,
                    previous_dir,
                    true,
                    cancel,
                    job,
                )
                .await;
        }

        let backend = Arc::clone(&self.backend);
        let target = if path_str.starts_with('/') {
            PathBuf::from(path_str)
        } else {
            self.current_dir.join(path_str)
        };
        let cancel = CancellationToken::new();
        let cancel_for_job = cancel.clone();
        let display = PathBuf::from(path_str);
        let previous_dir = self.current_dir.clone();
        let job = async move {
            let (dir, select_path) = App::resolve_backend_jump_target(&backend, target).await;
            let result = backend
                .list_directory_cancellable(&dir, cancel_for_job)
                .await
                .map_err(|error| format!("{:#}", error));
            DirectoryJobOutcome {
                path: dir,
                result,
                opened: None,
                select_path,
            }
        };
        self.begin_custom_directory_load(
            display,
            DirectoryLoadMode::Navigate,
            None,
            previous_dir,
            true,
            cancel,
            job,
        )
        .await
    }

    pub(crate) fn parse_terminal_version_response(bytes: &[u8]) -> Option<String> {
        let text = String::from_utf8_lossy(bytes);
        let start = text.find("P>|")? + 3;
        let rest = &text[start..];
        let end = rest
            .find('\x1b')
            .or_else(|| rest.find('\x07'))
            .unwrap_or(rest.len());
        let value = rest[..end].trim();
        if value.is_empty() {
            None
        } else {
            Some(value.to_string())
        }
    }

    pub(crate) fn env_indicates_wezterm(
        term_program: Option<&str>,
        lc_terminal: Option<&str>,
        wezterm_env_present: bool,
    ) -> bool {
        let program = term_program
            .filter(|value| !value.is_empty())
            .or_else(|| lc_terminal.filter(|value| !value.is_empty()));
        if let Some(program) = program {
            return program.to_ascii_lowercase().contains("wezterm");
        }
        wezterm_env_present
    }

    pub(crate) fn is_ssh_session() -> bool {
        std::env::var_os("SSH_CONNECTION").is_some() || std::env::var_os("SSH_TTY").is_some()
    }

    pub(crate) fn protocol_needs_wezterm_challenge(
        protocol: ProtocolType,
        in_multiplexer: bool,
        is_ssh: bool,
        env_hint_wezterm: bool,
    ) -> bool {
        if in_multiplexer || env_hint_wezterm {
            return false;
        }
        match protocol {
            ProtocolType::Kitty | ProtocolType::Sixel => true,
            ProtocolType::Halfblocks => is_ssh,
            ProtocolType::Iterm2 => false,
        }
    }

    pub(crate) fn challenge_timeout_ms(query_elapsed_ms: u64) -> u64 {
        query_elapsed_ms
            .saturating_mul(2)
            .saturating_add(100)
            .clamp(150, 1000)
    }

    pub fn set_input_control(&mut self, control: InputControl) {
        self.input_control = Some(control);
    }

    /// Launch the one-shot terminal protocol challenge asynchronously so that
    /// image fetch/decode/encode can proceed in parallel. Only the first image
    /// preview in a session triggers it.
    fn maybe_start_protocol_challenge(&mut self) {
        if self.protocol_challenge_done {
            log::debug!("Protocol challenge skipped: already done");
            return;
        }
        self.protocol_challenge_done = true;
        if !io::stdin().is_terminal() || !io::stdout().is_terminal() {
            log::debug!("Protocol challenge skipped: stdio is not a terminal");
            return;
        }
        let protocol = self.current_protocol_for_display();
        let in_multiplexer = self.terminal_info.multiplexer.is_some();
        let is_ssh = Self::is_ssh_session();
        let env_hint_wezterm = self.terminal_info.detected_source == ProtocolSource::EnvHint;
        if !Self::protocol_needs_wezterm_challenge(
            protocol,
            in_multiplexer,
            is_ssh,
            env_hint_wezterm,
        ) {
            log::debug!(
                "Protocol challenge skipped: protocol={:?} multiplexer={} ssh={} env_hint_wezterm={}",
                protocol,
                in_multiplexer,
                is_ssh,
                env_hint_wezterm,
            );
            return;
        }
        let Some(tx) = self.event_tx.clone() else {
            log::debug!("Protocol challenge skipped: no event channel");
            return;
        };
        let timeout_ms = self.protocol_challenge_timeout_ms;
        let control = self.input_control.clone();
        let output_lock = Arc::clone(&self.terminal_io_lock);
        let cancel = Arc::clone(&self.protocol_challenge_cancel);
        cancel.store(false, Ordering::SeqCst);
        self.protocol_challenge_pending = true;
        log::debug!(
            "Starting async protocol challenge (current={:?}, ssh={}, timeout={}ms)",
            protocol,
            is_ssh,
            timeout_ms
        );
        let handle = tokio::task::spawn_blocking(move || {
            if cancel.load(Ordering::SeqCst) {
                return;
            }
            let start = Instant::now();
            let version = if let Some(control) = control {
                let mut result = None;
                control.with_input_suspended(|| {
                    if !cancel.load(Ordering::SeqCst) {
                        result = Self::query_terminal_version_with_lock(
                            timeout_ms,
                            Some(output_lock.as_ref()),
                            Some(cancel.as_ref()),
                        );
                    }
                });
                result
            } else {
                Self::query_terminal_version_with_lock(
                    timeout_ms,
                    Some(output_lock.as_ref()),
                    Some(cancel.as_ref()),
                )
            };
            if cancel.load(Ordering::SeqCst) {
                log::debug!("Async protocol challenge cancelled");
                return;
            }
            let elapsed_ms = start.elapsed().as_millis() as u64;
            log::debug!(
                "Async protocol challenge finished (elapsed={}ms, version={:?})",
                elapsed_ms,
                version
            );
            let _ = tx.blocking_send(crate::tui::events::TuiEvent::Backend(
                crate::tui::events::BackendEvent::ProtocolChallengeDone {
                    version,
                    elapsed_ms,
                },
            ));
        });
        self.protocol_challenge_handle = Some(handle);
    }

    /// Cancel and join the background terminal protocol challenge before the
    /// terminal is restored. This prevents late query output/response bytes
    /// from leaking into the shell after tmado exits.
    pub async fn shutdown_background(&mut self) {
        self.protocol_challenge_cancel.store(true, Ordering::SeqCst);
        if let Some(handle) = self.protocol_challenge_handle.take() {
            let _ = handle.await;
        }
    }

    pub fn apply_protocol_challenge_result(&mut self, version: Option<String>, elapsed_ms: u64) {
        self.protocol_challenge_pending = false;
        if let Some(version) = &version {
            log::debug!(
                "Protocol challenge response ({}ms): {}",
                elapsed_ms,
                version
            );
            self.terminal_info.terminal_version = Some(version.clone());
        } else {
            log::debug!(
                "Protocol challenge got no XTVERSION response ({}ms)",
                elapsed_ms
            );
        }
        if version
            .as_deref()
            .map(|value| value.to_ascii_lowercase().contains("wezterm"))
            .unwrap_or(false)
        {
            self.set_image_protocol(ProtocolType::Iterm2);
            self.terminal_info.detected_protocol = Some(ProtocolType::Iterm2);
            self.terminal_info.detected_source = if Self::is_ssh_session() {
                ProtocolSource::SshFallback
            } else {
                ProtocolSource::VersionFallback
            };
            log::debug!("WezTerm detected by XTVERSION; switched to iTerm2 protocol");
        }
        // The provisional encode may have been produced while the challenge was
        // pending. Re-render using the cached decoded image; the generation
        // increment in set_image_protocol invalidates stale encoded protocols.
        if self.original_image.is_some() {
            self.preview_pending_key = None;
            self.preview_render_key = None;
            self.preview_image = None;
            if self.preview_loading.is_none() {
                let path = self
                    .current_preview_path()
                    .unwrap_or_else(|| PathBuf::from("image"));
                self.preview_loading = Some(PreviewLoading {
                    path,
                    started_at: Instant::now(),
                });
            }
        }
    }

    #[cfg(unix)]
    pub(crate) fn query_terminal_version(timeout_ms: u64) -> Option<String> {
        Self::query_terminal_version_with_lock(timeout_ms, None, None)
    }

    #[cfg(unix)]
    pub(crate) fn query_terminal_version_with_lock(
        timeout_ms: u64,
        output_lock: Option<&StdMutex<()>>,
        cancel: Option<&AtomicBool>,
    ) -> Option<String> {
        use std::io::Write;
        if !io::stdin().is_terminal() || !io::stdout().is_terminal() {
            return None;
        }
        if cancel
            .map(|flag| flag.load(Ordering::SeqCst))
            .unwrap_or(false)
        {
            return None;
        }
        {
            let _output_guard = output_lock.map(|lock| lock.lock().unwrap());
            let mut stdout = io::stdout();
            // Send DA1 after XTVERSION as well: some terminals/proxies only flush
            // their response path once another query follows.
            stdout.write_all(b"\x1b[>0q\x1b[c").ok()?;
            stdout.flush().ok()?;
        }
        let start = Instant::now();
        log::debug!("Sent XTVERSION+DA1 query (timeout={}ms)", timeout_ms);

        let deadline = start + Duration::from_millis(timeout_ms);
        let mut buffer = Vec::new();
        let mut last_data_at: Option<Instant> = None;
        loop {
            let now = Instant::now();
            if now >= deadline {
                break;
            }
            let text = String::from_utf8_lossy(&buffer);
            let saw_version = text
                .find("P>|")
                .map(|idx| text[idx..].contains("\x1b\\"))
                .unwrap_or(false);
            let saw_da = text
                .find("\x1b[")
                .map(|idx| text[idx..].contains('c'))
                .unwrap_or(false);
            if saw_version && saw_da {
                break;
            }
            if saw_version {
                if let Some(last) = last_data_at {
                    if now.saturating_duration_since(last) >= Duration::from_millis(50) {
                        break;
                    }
                }
            }
            let remaining = deadline.saturating_duration_since(now);
            let slice_ms = remaining.as_millis().clamp(1, 25) as i32;
            let mut pollfd = libc::pollfd {
                fd: 0,
                events: libc::POLLIN,
                revents: 0,
            };
            let ready = unsafe { libc::poll(&mut pollfd, 1, slice_ms) };
            if ready < 0 {
                break;
            }
            if ready == 0 {
                continue;
            }
            if pollfd.revents & (libc::POLLIN | libc::POLLHUP) != 0 {
                let mut chunk = [0u8; 256];
                let read =
                    unsafe { libc::read(0, chunk.as_mut_ptr() as *mut libc::c_void, chunk.len()) };
                if read <= 0 {
                    break;
                }
                buffer.extend_from_slice(&chunk[..read as usize]);
                last_data_at = Some(Instant::now());
                if buffer.len() > 1024 {
                    break;
                }
            }
        }
        // Drain any bytes that arrived right at the deadline so a late
        // XTVERSION/DA response is not consumed as keyboard input after resume.
        loop {
            let mut pollfd = libc::pollfd {
                fd: 0,
                events: libc::POLLIN,
                revents: 0,
            };
            let ready = unsafe { libc::poll(&mut pollfd, 1, 0) };
            if ready <= 0 || pollfd.revents & (libc::POLLIN | libc::POLLHUP) == 0 {
                break;
            }
            let mut chunk = [0u8; 256];
            let read =
                unsafe { libc::read(0, chunk.as_mut_ptr() as *mut libc::c_void, chunk.len()) };
            if read <= 0 {
                break;
            }
            buffer.extend_from_slice(&chunk[..read as usize]);
            if buffer.len() > 2048 {
                break;
            }
        }
        log::debug!(
            "XTVERSION raw response ({} bytes, {}ms): {}",
            buffer.len(),
            start.elapsed().as_millis(),
            String::from_utf8_lossy(&buffer).escape_debug()
        );
        Self::parse_terminal_version_response(&buffer)
    }

    #[cfg(not(unix))]
    fn query_terminal_version(_timeout_ms: u64) -> Option<String> {
        None
    }

    #[cfg(not(unix))]
    fn query_terminal_version_with_lock(
        _timeout_ms: u64,
        _output_lock: Option<&StdMutex<()>>,
        _cancel: Option<&AtomicBool>,
    ) -> Option<String> {
        None
    }

    pub(crate) fn parse_preview_protocol(value: &str) -> Option<ProtocolType> {
        match value.trim().to_ascii_lowercase().as_str() {
            "halfblocks" => Some(ProtocolType::Halfblocks),
            "sixel" => Some(ProtocolType::Sixel),
            "kitty" => Some(ProtocolType::Kitty),
            "iterm2" | "iterm" => Some(ProtocolType::Iterm2),
            "auto" | "" => None,
            other => {
                log::warn!("Unknown preview protocol '{}'; using auto detection", other);
                None
            }
        }
    }

    pub(crate) fn protocol_label(protocol: ProtocolType) -> &'static str {
        match protocol {
            ProtocolType::Halfblocks => "Halfblocks",
            ProtocolType::Sixel => "Sixel",
            ProtocolType::Kitty => "Kitty",
            ProtocolType::Iterm2 => "iTerm2",
        }
    }

    pub fn preview_pane_mode(&self) -> PreviewPaneMode {
        if self.active_terminal.is_some() {
            PreviewPaneMode::Edit
        } else {
            PreviewPaneMode::Preview
        }
    }

    /// True while a modal or popup is drawn above the normal panes. Image
    /// previews are suspended in that state so terminal graphics protocols
    /// cannot cover the popup or leave stale cells behind.
    pub fn modal_overlay_open(&self) -> bool {
        self.action_menu_open
            || self.show_guide_overlay
            || self.file_info.is_some()
            || self.waiting_to_quit
            || self.pending_delete_confirm.is_some()
            || self.loading_popup_visible()
            || self.ssh_auth_visible
            || self.input_mode != InputMode::Normal
    }

    /// Whether the active overlay overlaps the image preview area and needs
    /// the image temporarily suspended.
    pub fn modal_overlay_hides_image_preview(&self) -> bool {
        self.modal_overlay_open()
    }

    fn textual_clear_area_sequence(&self, inner: Rect) -> Option<String> {
        let protocol = self.preview_image.as_deref()?;
        let is_tmux = match protocol {
            ratatui_image::protocol::Protocol::Sixel(proto) => proto.is_tmux,
            ratatui_image::protocol::Protocol::ITerm2(proto) => proto.is_tmux,
            _ => return None,
        };
        Some(image_clear_sequence(inner.width, inner.height, is_tmux))
    }

    /// Clear the terminal image and show a placeholder explaining that the
    /// preview is temporarily hidden while a modal/popup is open.
    pub fn render_hidden_image_preview(&self, f: &mut ratatui::Frame, inner: Rect) {
        if inner.width == 0 || inner.height == 0 {
            return;
        }
        let clear_sequence = self.textual_clear_area_sequence(inner);
        {
            let buffer = f.buffer_mut();
            for y in inner.top()..inner.bottom() {
                for x in inner.left()..inner.right() {
                    if let Some(cell) = buffer.cell_mut((x, y)) {
                        cell.reset();
                    }
                }
            }
        }
        let line1 = "Image preview hidden";
        let line2 = "(menu open)";
        // Keep the notice in the bottom of the preview pane so a centered
        // popup over the full frame does not cover it.
        let base_y = inner.bottom().saturating_sub(2);
        let style = Style::default().fg(Color::Gray);
        f.render_widget(
            Paragraph::new(truncate_end_width(line1, inner.width as usize))
                .alignment(ratatui::layout::Alignment::Center)
                .style(style),
            Rect::new(inner.x, base_y, inner.width, 1),
        );
        if inner.height >= 3 {
            f.render_widget(
                Paragraph::new(truncate_end_width(line2, inner.width as usize))
                    .alignment(ratatui::layout::Alignment::Center)
                    .style(style),
                Rect::new(inner.x, base_y.saturating_add(1), inner.width, 1),
            );
        }
        if let Some(sequence) = clear_sequence {
            if let Some(cell) = f.buffer_mut().cell_mut((inner.x, inner.y)) {
                // Keep the erase sequence in one cell while telling ratatui
                // that the cursor still advances exactly one column.
                cell.set_symbol(&sequence);
                if let Some(one) = NonZeroU16::new(1) {
                    cell.set_diff_option(CellDiffOption::ForcedWidth(one));
                }
            }
        }
    }

    pub fn theme_color(&self) -> Color {
        match self.config.theme_color.to_lowercase().as_str() {
            "blue" => Color::Blue,
            "green" => Color::Green,
            "cyan" => Color::Cyan,
            _ => Color::Yellow,
        }
    }

    /// Select the row at `y` and open the action menu anchored at the click
    /// position. Shared by right-click and keyboard opening so both paths
    /// select first, update the preview, and then show the menu.
    pub async fn open_action_menu_at(&mut self, x: u16, y: u16) -> bool {
        self.focus = Focus::Explorer;
        if self.select_at(y).await {
            self.action_menu_open = true;
            self.action_menu_state.select(Some(0));
            self.menu_position = Some((x, y));
            true
        } else {
            false
        }
    }

    /// Open the action menu for the currently selected file as if the user
    /// right-clicked at the beginning of its row.
    pub async fn open_action_menu_for_selected_row(&mut self) -> bool {
        let Some((x, y, offset)) = self.selected_explorer_row_click_position() else {
            return false;
        };
        *self.table_state.offset_mut() = offset;
        self.open_action_menu_at(x, y).await
    }

    fn selected_explorer_row_click_position(&self) -> Option<(u16, u16, usize)> {
        let area = if self.ui_layout.list.width > 0 {
            self.ui_layout.list
        } else {
            self.explorer_area
        };
        if area.width < 2 || area.height < 3 {
            return None;
        }
        let total = self.entries.len();
        if total == 0 {
            return None;
        }
        let selected = self.table_state.selected().unwrap_or(0).min(total - 1);
        let visible_height = area.height.saturating_sub(3) as usize;
        if visible_height == 0 {
            return None;
        }
        let mut offset = self.table_state.offset().min(total);
        if selected < offset {
            offset = selected;
        } else if selected >= offset.saturating_add(visible_height) {
            offset = selected.saturating_add(1).saturating_sub(visible_height);
        }
        offset = offset.min(total.saturating_sub(visible_height));
        let row_in_view = selected.saturating_sub(offset);
        if row_in_view >= visible_height {
            return None;
        }
        let bottom = area.y.saturating_add(area.height.saturating_sub(1));
        let x = area.x.saturating_add(1);
        let y = area.y.saturating_add(2).saturating_add(row_in_view as u16);
        if x >= area.x.saturating_add(area.width.saturating_sub(1)) || y >= bottom {
            return None;
        }
        Some((x, y, offset))
    }

    pub fn focus_list_pane(&mut self) {
        self.focus = match self.view_mode {
            ViewMode::Duplicates => Focus::DuplicateGroups,
            _ => Focus::Explorer,
        };
    }

    pub fn focus_detail_pane(&mut self) {
        self.focus = Focus::Preview;
    }

    pub fn is_list_pane_focused(&self) -> bool {
        self.focus == Focus::Explorer
            || matches!(self.focus, Focus::DuplicateGroups | Focus::DuplicatePaths)
    }

    pub fn is_detail_pane_focused(&self) -> bool {
        self.focus == Focus::Preview
    }

    fn preview_target_path(&self) -> Option<PathBuf> {
        if let Some(terminal) = &self.active_terminal {
            Some(terminal.path.clone())
        } else {
            self.current_preview_path()
        }
    }

    fn preview_display_name(&self) -> String {
        let Some(path) = self.preview_target_path() else {
            return "(none)".to_string();
        };
        let raw = path
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_default();
        if raw.is_empty() || raw.starts_with("__action_") {
            let target_path = &path;
            let active_backend = self
                .active_terminal
                .as_ref()
                .map(|key| key.backend_instance_id);
            if let Some(task) = self.task_manager.tasks().iter().rev().find(|t| {
                let same_backend = active_backend.is_none_or(|backend| {
                    task_backend_instance_id(t, self.backend_instance_id) == backend
                });
                same_backend
                    && match &t.kind {
                        TaskKind::Terminal { path, .. } | TaskKind::Action { path, .. } => {
                            path == target_path
                        }
                        TaskKind::FileOperation {
                            pty_path: Some(path),
                            ..
                        } => path == target_path,
                        _ => false,
                    }
            }) {
                if let TaskKind::Action { name, .. } = &task.kind {
                    return name.clone();
                }
                if let TaskKind::FileOperation { operation, .. } = &task.kind {
                    return format!("{} (sudo)", operation.as_str());
                }
            }
            return "Terminal".to_string();
        }
        raw
    }

    #[cfg(test)]
    pub fn preview_title(&self) -> String {
        let mode = match self.preview_pane_mode() {
            PreviewPaneMode::Preview => "Preview",
            PreviewPaneMode::Edit => "Edit",
        };
        let name = self.preview_display_name();
        let mut suffix = String::new();
        if self.preview_pane_mode() == PreviewPaneMode::Preview && self.original_image.is_some() {
            suffix = format!(" {:.0}%", self.preview_zoom * 100.0);
        }
        let badge = if self.project_preview_badge {
            " [Project]"
        } else {
            ""
        };
        format!(" {}: {}{}{} ", mode, name, suffix, badge)
    }

    pub fn preview_title_for_width(&self, width: u16) -> String {
        let mode = match self.preview_pane_mode() {
            PreviewPaneMode::Preview => "Preview",
            PreviewPaneMode::Edit => "Edit",
        };
        let name = self.preview_display_name();
        let suffix = if self.preview_pane_mode() == PreviewPaneMode::Preview
            && self.original_image.is_some()
        {
            format!(" {:.0}%", self.preview_zoom * 100.0)
        } else {
            String::new()
        };
        let badge = if self.project_preview_badge {
            " [Project]"
        } else {
            ""
        };
        let prefix = format!(" {}: ", mode);
        let usable = (width as usize).saturating_sub(2);
        let fixed = prefix.width() + suffix.width() + badge.width() + 1;
        if usable <= fixed + 1 {
            let compact = format!("{}{}{} ", mode, badge, suffix);
            if compact.width() < usable {
                return compact;
            }
            return format!("{} ", mode);
        }
        let name_budget = usable - fixed;
        let truncated = truncate_middle_width(&name, name_budget);
        format!("{}{}{}{} ", prefix, truncated, suffix, badge)
    }

    pub fn has_image_preview(&self) -> bool {
        self.original_image.is_some()
    }

    pub fn is_image_preview_active(&self) -> bool {
        if self.preview_pane_mode() != PreviewPaneMode::Preview {
            return false;
        }
        self.original_image.is_some()
            || self
                .current_preview_path()
                .map(|path| self.is_image_file(&path))
                .unwrap_or(false)
    }

    pub fn notify(&mut self, level: NotificationLevel, message: impl Into<String>) {
        self.notifications.push(level, message);
    }

    pub fn notify_clear(&mut self) {
        self.notifications.dismiss_all();
    }

    pub fn compact_current_dir(&self) -> String {
        let home = if let Some(home) = &self.ssh_home {
            Some(home.clone())
        } else if self.ssh_connection.is_none() {
            std::env::var("HOME").ok().map(PathBuf::from)
        } else {
            None
        };
        if let Some(home) = home {
            if self.current_dir == home {
                return "~".to_string();
            }
            if let Ok(rest) = self.current_dir.strip_prefix(&home) {
                let rest = rest.to_string_lossy();
                if rest.is_empty() {
                    return "~".to_string();
                }
                return format!("~/{}", rest);
            }
        }
        let raw = self.current_dir.to_string_lossy().to_string();
        if raw.is_empty() {
            ".".to_string()
        } else {
            raw
        }
    }

    pub fn marquee_config(&self) -> MarqueeConfig {
        MarqueeConfig::from_ui(&self.config.ui)
    }

    pub fn marquee_animation_active(&self) -> bool {
        let config = self.marquee_config();
        if !config.enabled || self.marquee_modal_open() {
            return false;
        }
        let status_active = self.status_dir_marquee.is_animating();
        let explorer_active = self.view_mode == ViewMode::Explorer
            && self.focus != Focus::Terminal
            && self.explorer_marquee.is_animating();
        let duplicate_active = self.view_mode == ViewMode::Duplicates
            && self.focus != Focus::Terminal
            && (self.duplicate_prefix_marquee.is_animating()
                || self.duplicate_path_marquee.is_animating());
        let search_active = self.view_mode == ViewMode::Search
            && self.focus != Focus::Terminal
            && self.search_result_marquee.is_animating();
        status_active || explorer_active || duplicate_active || search_active
    }

    fn marquee_modal_open(&self) -> bool {
        self.waiting_to_quit
            || self.show_guide_overlay
            || self.file_info.is_some()
            || self.action_menu_open
            || self.input_mode != InputMode::Normal
    }

    pub fn next_marquee_delay(&self, now: Instant) -> Option<Duration> {
        let config = self.marquee_config();
        if !config.enabled || self.marquee_modal_open() {
            return None;
        }
        let status = self.status_dir_marquee.next_deadline(now, &config);
        let explorer = if self.view_mode == ViewMode::Explorer && self.focus != Focus::Terminal {
            self.explorer_marquee.next_deadline(now, &config)
        } else {
            None
        };
        let (duplicate_prefix, duplicate_path) =
            if self.view_mode == ViewMode::Duplicates && self.focus != Focus::Terminal {
                (
                    self.duplicate_prefix_marquee.next_deadline(now, &config),
                    self.duplicate_path_marquee.next_deadline(now, &config),
                )
            } else {
                (None, None)
            };
        let search = if self.view_mode == ViewMode::Search && self.focus != Focus::Terminal {
            self.search_result_marquee.next_deadline(now, &config)
        } else {
            None
        };
        [status, explorer, duplicate_prefix, duplicate_path, search]
            .into_iter()
            .flatten()
            .min()
    }

    pub fn set_image_protocol(&mut self, protocol: ProtocolType) {
        self.protocol_challenge_done = true;
        let Some(picker) = self.picker.as_mut() else {
            return;
        };
        if picker.protocol_type() == protocol
            && self.terminal_info.detected_protocol == Some(protocol)
        {
            return;
        }
        picker.set_protocol_type(protocol);
        let picker_copy = picker.clone();
        let label = Self::protocol_label(protocol);
        if let Some(service) = &self.preview_service {
            service.set_picker(picker_copy);
        }
        self.preview_protocol = Some(label);
        self.terminal_info.current_protocol = Some(protocol);
        self.preview_encoded_cache.clear();
        self.preview_image = None;
        self.preview_render_key = None;
        self.preview_pending_key = None;
        self.preview_generation = self.preview_generation.wrapping_add(1);
        if self.original_image.is_some() {
            let path = self
                .current_preview_path()
                .unwrap_or_else(|| PathBuf::from("image"));
            self.preview_loading = Some(PreviewLoading {
                path,
                started_at: Instant::now(),
            });
        }
    }

    pub fn reset_image_protocol(&mut self) {
        if let Some(detected) = self.terminal_info.detected_protocol {
            self.set_image_protocol(detected);
        }
    }

    pub fn cycle_image_protocol(&mut self, forward: bool) {
        let current = self.current_protocol_for_display();
        let order = [
            ProtocolType::Halfblocks,
            ProtocolType::Sixel,
            ProtocolType::Kitty,
            ProtocolType::Iterm2,
        ];
        let idx = order.iter().position(|p| *p == current).unwrap_or(0);
        let next = if forward {
            (idx + 1) % order.len()
        } else {
            (idx + order.len() - 1) % order.len()
        };
        self.set_image_protocol(order[next]);
    }

    pub fn current_protocol_for_display(&self) -> ProtocolType {
        self.picker
            .as_ref()
            .map(|p| p.protocol_type())
            .unwrap_or(ProtocolType::Halfblocks)
    }

    pub fn ensure_syntax_highlighter(&mut self) {
        if self.syntax_set.is_none() {
            log::debug!("Loading syntax set...");
            self.syntax_set = Some(Arc::new(SyntaxSet::load_defaults_newlines()));
        }
        if self.theme_set.is_none() {
            log::debug!("Loading theme set...");
            self.theme_set = Some(Arc::new(ThemeSet::load_defaults()));
        }
    }

    pub(crate) fn highlight_content(
        syntax_set: &SyntaxSet,
        theme_set: &ThemeSet,
        path: &Path,
        content: &str,
    ) -> Vec<ratatui::text::Line<'static>> {
        crate::tui::preview_service::highlight_content(syntax_set, theme_set, path, content)
    }

    pub fn set_external_text_preview(
        &mut self,
        path: &Path,
        content: String,
        syntax: Option<String>,
    ) {
        self.preview_content = content;
        self.preview_image = None;
        self.preview_render_key = None;
        self.preview_pending_key = None;
        self.original_image = None;
        self.clear_preview_lines();
        if syntax.as_deref() == Some("none")
            || self.preview_content.len() > MAX_SYNTAX_HIGHLIGHT_BYTES
        {
            self.preview_loading = None;
            return;
        }
        if let Some(service) = self.preview_service.clone() {
            if self.preview_loading.is_none() {
                self.preview_loading = Some(PreviewLoading {
                    path: path.to_path_buf(),
                    started_at: Instant::now(),
                });
            }
            service.request_highlight(HighlightRequest {
                request_id: self.preview_request_id,
                path: path.to_path_buf(),
                content: self.preview_content.clone(),
                syntax,
            });
            return;
        }
        self.ensure_syntax_highlighter();
        if let (Some(syntax_set), Some(theme_set)) = (&self.syntax_set, &self.theme_set) {
            self.preview_lines = crate::tui::preview_service::highlight_content_with_syntax(
                syntax_set,
                theme_set,
                path,
                &self.preview_content,
                syntax.as_deref(),
            );
            self.preview_paragraph_cache = None;
        }
        self.preview_loading = None;
    }

    pub fn set_text_preview(&mut self, path: &Path, content: String) {
        self.preview_content = content;
        self.preview_image = None;
        self.preview_render_key = None;
        self.preview_pending_key = None;
        self.original_image = None;
        self.clear_preview_lines();
        // Keep very large text previews responsive.
        if self.preview_content.len() > MAX_SYNTAX_HIGHLIGHT_BYTES {
            self.preview_loading = None;
            return;
        }
        if let Some(service) = self.preview_service.clone() {
            if self.preview_loading.is_none() {
                self.preview_loading = Some(PreviewLoading {
                    path: path.to_path_buf(),
                    started_at: Instant::now(),
                });
            }
            service.request_highlight(HighlightRequest {
                request_id: self.preview_request_id,
                path: path.to_path_buf(),
                content: self.preview_content.clone(),
                syntax: None,
            });
            return;
        }
        self.ensure_syntax_highlighter();
        if let (Some(syntax_set), Some(theme_set)) = (&self.syntax_set, &self.theme_set) {
            self.preview_lines =
                Self::highlight_content(syntax_set, theme_set, path, &self.preview_content);
            self.preview_paragraph_cache = None;
        }
        self.preview_loading = None;
    }

    pub fn clear_preview_lines(&mut self) {
        self.preview_lines.clear();
        self.preview_paragraph_cache = None;
    }

    /// Returns a cached Paragraph with the current scroll offset. The cached
    /// wrapper is moved rather than cloned, so scrolling does not duplicate all
    /// highlighted lines every frame.
    pub fn preview_paragraph(&mut self) -> Option<&ratatui::widgets::Paragraph<'static>> {
        if !self.preview_lines.is_empty() && self.preview_paragraph_cache.is_none() {
            self.preview_paragraph_cache = Some(
                ratatui::widgets::Paragraph::new(self.preview_lines.clone())
                    .wrap(ratatui::widgets::Wrap { trim: false }),
            );
        }
        if let Some(paragraph) = self.preview_paragraph_cache.take() {
            self.preview_paragraph_cache = Some(paragraph.scroll((self.preview_scroll, 0)));
        }
        self.preview_paragraph_cache.as_ref()
    }

    fn get_hex_dump(&self, data: &[u8]) -> String {
        let mut out = String::new();
        for chunk in data.chunks(16) {
            for byte in chunk {
                out.push_str(&format!("{:02x} ", byte));
            }
            if chunk.len() < 16 {
                for _ in 0..(16 - chunk.len()) {
                    out.push_str("   ");
                }
            }
            out.push_str(" | ");
            for byte in chunk {
                if byte.is_ascii_graphic() || *byte == b' ' {
                    out.push(*byte as char);
                } else {
                    out.push('.');
                }
            }
            out.push('\n');
        }
        out
    }

    #[cfg(test)]
    pub fn service_stats_for_test(&self) -> crate::tui::preview_service::PreviewStatsSnapshot {
        self.preview_service
            .as_ref()
            .map(|s| s.stats())
            .unwrap_or_default()
    }

    pub fn effective_preview_settings(&self) -> PreviewSettings {
        self.config.preview_settings(self.backend.preview_policy())
    }

    pub fn loading_animation_active(&self) -> bool {
        self.preview_loading.is_some()
            && self.config.preview.loading_animation
            && self.config.preview.loading_animation_ms > 0
    }

    pub fn directory_loading_animation_active(&self) -> bool {
        self.loading_popup_visible()
            && self.config.preview.loading_animation
            && self.config.preview.loading_animation_ms > 0
    }

    pub fn loading_text(&self) -> Option<String> {
        let loading = self.preview_loading.as_ref()?;
        let frame = if self.loading_animation_active() {
            let interval = self.config.preview.loading_animation_ms.max(1);
            let frame_idx = (loading.started_at.elapsed().as_millis() as u64 / interval) as usize;
            const FRAMES: [&str; 4] = ["|", "/", "-", "\\"];
            format!("{} ", FRAMES[frame_idx % FRAMES.len()])
        } else {
            String::new()
        };
        if let Some(stage) = &self.preview_external_stage {
            let label = match stage {
                PreviewStage::LoadingInput { downloaded, total } => {
                    if let Some((downloaded, total)) = self
                        .preview_external_progress
                        .or(Some((*downloaded, *total)))
                    {
                        if total > 0 {
                            let percent = (downloaded.min(total) as f64 / total as f64 * 100.0)
                                .round() as u64;
                            format!(
                                "Loading input... {:.1} / {:.1} MiB ({}%)",
                                downloaded as f64 / 1_048_576.0,
                                total as f64 / 1_048_576.0,
                                percent
                            )
                        } else {
                            format!(
                                "Loading input... {:.1} MiB",
                                downloaded as f64 / 1_048_576.0
                            )
                        }
                    } else {
                        "Loading input...".to_string()
                    }
                }
                PreviewStage::Converting { previewer } => {
                    format!("Converting with '{}'...", previewer)
                }
                PreviewStage::DecodingImage => "Decoding image...".to_string(),
            };
            return Some(format!("{}{}", frame, label));
        }
        let path = loading.path.display();
        Some(format!("{}Loading {}", frame, path))
    }

    fn render_loading_placeholder(&self, f: &mut ratatui::Frame, inner: Rect) {
        if let Some(text) = self.loading_text() {
            let y = inner.y + inner.height / 2;
            let rect = Rect::new(
                inner.x,
                y.min(inner.bottom().saturating_sub(1)),
                inner.width,
                1,
            );
            f.render_widget(
                Paragraph::new(crate::tui::ui::truncate_middle_width(
                    &text,
                    inner.width as usize,
                ))
                .alignment(ratatui::layout::Alignment::Center)
                .style(Style::default().fg(Color::Gray)),
                rect,
            );
        }
    }

    pub fn next_tick_delay(&self) -> Option<Duration> {
        let loading_delay = if self.loading_animation_active() {
            self.preview_loading.as_ref().map(|loading| {
                let interval = self.config.preview.loading_animation_ms.max(1);
                let elapsed = loading.started_at.elapsed().as_millis() as u64;
                Duration::from_millis((interval - (elapsed % interval)).max(1))
            })
        } else {
            None
        };
        let directory_loading_delay = if self.directory_loading_animation_active() {
            self.pending_directory_load.as_ref().map(|pending| {
                let interval = self.config.preview.loading_animation_ms.max(1);
                let elapsed = pending.started_at.elapsed().as_millis() as u64;
                Duration::from_millis((interval - (elapsed % interval)).max(1))
            })
        } else {
            None
        };
        let notification_delay = self.notifications.next_deadline(Instant::now());
        let loading_delay = match (loading_delay, directory_loading_delay) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (Some(a), None) => Some(a),
            (None, Some(b)) => Some(b),
            (None, None) => None,
        };
        let loading_delay = match (loading_delay, notification_delay) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (Some(a), None) => Some(a),
            (None, Some(b)) => Some(b),
            (None, None) => None,
        };

        let marquee_delay = self.next_marquee_delay(Instant::now());
        let loading_delay = match (loading_delay, marquee_delay) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (Some(a), None) => Some(a),
            (None, Some(b)) => Some(b),
            (None, None) => None,
        };
        if self.task_manager.running_count() > 0
            || self.task_manager.queued_count() > 0
            || self.active_terminal.is_some()
        {
            let busy = Duration::from_millis(20);
            return Some(loading_delay.map(|d| d.min(busy)).unwrap_or(busy));
        }
        if self.slideshow_active {
            let remaining = self
                .slideshow_interval
                .saturating_sub(self.last_slideshow_tick.elapsed())
                .max(Duration::from_millis(1));
            return Some(loading_delay.map(|d| d.min(remaining)).unwrap_or(remaining));
        }
        loading_delay
    }

    pub fn terminal_wants_any_motion(&self) -> bool {
        if self.focus != Focus::Terminal {
            return false;
        }
        let Some(key) = &self.active_terminal else {
            return false;
        };
        let Some(session) = self.terminals.get(key) else {
            return false;
        };
        let parser = session.parser.lock().unwrap();
        parser.screen().mouse_protocol_mode() == vt100::MouseProtocolMode::AnyMotion
    }

    pub fn active_terminal_changed(&self) -> bool {
        if let Some(key) = &self.active_terminal {
            if let Some(session) = self.terminals.get(key) {
                return self.last_terminal_version.as_ref()
                    != Some(&(key.clone(), session.version()));
            }
        }
        false
    }

    pub fn render_image_preview(&mut self, f: &mut ratatui::Frame, area: Rect, block: Block) {
        let inner = block.inner(area);
        f.render_widget(block, area);

        if inner.width == 0 || inner.height == 0 {
            return;
        }
        if self.original_image.is_none() {
            if self.preview_loading.is_some() {
                self.render_loading_placeholder(f, inner);
            }
            return;
        }

        let scale_mode = match self.image_scale_mode {
            ImageScaleMode::FitAll => 0,
            ImageScaleMode::FitWidth => 1,
            ImageScaleMode::FitHeight => 2,
            ImageScaleMode::ActualSize => 3,
        };
        let key = PreviewRenderKey {
            generation: self.preview_generation,
            width: inner.width,
            height: inner.height,
            zoom_bits: self.preview_zoom.to_bits(),
            pan_x: self.preview_pan.0,
            pan_y: self.preview_pan.1,
            scale_mode,
        };

        if self.protocol_challenge_pending {
            // Warm the encode cache/protocol output in parallel while the
            // terminal identity challenge is in flight, but keep showing the
            // loading placeholder so a broken Kitty output is not committed
            // to a WezTerm screen. The decoded image and resize levels are
            // reused if the challenge switches the protocol.
            if let Some(service) = self.preview_service.clone() {
                if self.preview_pending_key != Some(key) {
                    if let Some(orig) = self.original_image.as_ref() {
                        service.request_encode(EncodeRequest {
                            key,
                            image: orig.clone(),
                            area: inner,
                            scale_mode: self.image_scale_mode,
                            zoom: self.preview_zoom,
                            pan: self.preview_pan,
                        });
                        self.preview_pending_key = Some(key);
                    }
                }
            }
            self.render_loading_placeholder(f, inner);
            return;
        }

        if self.preview_render_key != Some(key) || self.preview_image.is_none() {
            if let Some(cached) = self.preview_cache_get(&key) {
                self.preview_image = Some(cached);
                self.preview_render_key = Some(key);
                self.preview_pending_key = None;
                self.preview_loading = None;
                self.schedule_prefetch();
            } else if let Some(service) = self.preview_service.clone() {
                if self.preview_pending_key != Some(key) {
                    if let Some(orig) = self.original_image.as_ref() {
                        service.request_encode(EncodeRequest {
                            key,
                            image: orig.clone(),
                            area: inner,
                            scale_mode: self.image_scale_mode,
                            zoom: self.preview_zoom,
                            pan: self.preview_pan,
                        });
                        self.preview_pending_key = Some(key);
                    }
                }
            } else if let (Some(orig), Some(picker)) =
                (self.original_image.as_ref(), self.picker.as_ref())
            {
                let result = crate::tui::preview_service::encode_image(
                    EncodeRequest {
                        key,
                        image: orig.clone(),
                        area: inner,
                        scale_mode: self.image_scale_mode,
                        zoom: self.preview_zoom,
                        pan: self.preview_pan,
                    },
                    picker,
                )
                .ok()
                .map(Arc::new);
                self.preview_image = result;
                self.preview_render_key = Some(key);
            }
        }

        if self.preview_loading.is_some() && self.preview_image.is_none() {
            self.render_loading_placeholder(f, inner);
            return;
        }

        match self.image_background {
            ImageBackground::Gray => {
                f.render_widget(Block::default().bg(Color::Rgb(64, 64, 64)), inner);
            }
            ImageBackground::Checkerboard => {
                // Paint cells directly instead of allocating a Vec<Line> every frame.
                let buffer = f.buffer_mut();
                for y in inner.top()..inner.bottom() {
                    for x in inner.left()..inner.right() {
                        let color = if ((inner.x + x) / 2 + (inner.y + y)) % 2 == 0 {
                            Color::Rgb(100, 100, 100)
                        } else {
                            Color::Rgb(60, 60, 60)
                        };
                        if let Some(cell) = buffer.cell_mut((x, y)) {
                            cell.set_symbol(" ");
                            cell.set_style(Style::default().bg(color));
                        }
                    }
                }
            }
            ImageBackground::None => {}
        }

        if let Some(protocol) = &self.preview_image {
            let pa = protocol.size();
            let w = pa.width.min(inner.width);
            let h = pa.height.min(inner.height);
            let x = inner.x + inner.width.saturating_sub(w) / 2;
            let y = inner.y + inner.height.saturating_sub(h) / 2;
            f.render_widget(
                ratatui_image::Image::new(protocol.as_ref()),
                Rect::new(x, y, w, h),
            );
        }

        // After restoring a previously-hidden image, make sure the terminal
        // protocol cells are emitted again. Sixel/iTerm2 carry their own
        // clear-area sequence in the origin cell, while Kitty rewrites each
        // image row from the leftmost placeholder cell.
        if self.force_image_redraw {
            if let Some(protocol) = self.preview_image.as_deref() {
                let pa = protocol.size();
                let w = pa.width.min(inner.width);
                let h = pa.height.min(inner.height);
                let x = inner.x + inner.width.saturating_sub(w) / 2;
                let y = inner.y + inner.height.saturating_sub(h) / 2;
                Self::force_image_protocol_cells(f, protocol, Rect::new(x, y, w, h));
            }
            self.force_image_redraw = false;
        }
    }

    pub(crate) fn force_image_protocol_cells(
        f: &mut ratatui::Frame,
        protocol: &ratatui_image::protocol::Protocol,
        image_rect: Rect,
    ) {
        use ratatui_image::protocol::Protocol;
        if image_rect.width == 0 || image_rect.height == 0 {
            return;
        }
        let buffer = f.buffer_mut();
        match protocol {
            Protocol::Halfblocks(_) => {
                for y in image_rect.top()..image_rect.bottom() {
                    for x in image_rect.left()..image_rect.right() {
                        if let Some(cell) = buffer.cell_mut((x, y)) {
                            cell.set_diff_option(CellDiffOption::AlwaysUpdate);
                        }
                    }
                }
            }
            Protocol::Sixel(_) | Protocol::ITerm2(_) => {
                if let Some(cell) = buffer.cell_mut((image_rect.x, image_rect.y)) {
                    cell.set_diff_option(CellDiffOption::AlwaysUpdate);
                }
            }
            Protocol::Kitty(_) => {
                for y in image_rect.top()..image_rect.bottom() {
                    if let Some(cell) = buffer.cell_mut((image_rect.x, y)) {
                        cell.set_diff_option(CellDiffOption::AlwaysUpdate);
                    }
                }
            }
        }
    }

    /// Force the next diff to emit every normal text cell in `area`. Cells
    /// covered by a graphics protocol keep their skip flag so the protocol's
    /// own image redraw can clear them without punching holes in the image.
    #[allow(deprecated)]
    pub fn force_redraw_region(&self, f: &mut ratatui::Frame, area: Rect) {
        if area.width == 0 || area.height == 0 {
            return;
        }
        let buffer = f.buffer_mut();
        for y in area.top()..area.bottom() {
            for x in area.left()..area.right() {
                if let Some(cell) = buffer.cell_mut((x, y)) {
                    if matches!(cell.diff_option, CellDiffOption::Skip) || cell.skip {
                        continue;
                    }
                    cell.set_diff_option(CellDiffOption::AlwaysUpdate);
                }
            }
        }
    }

    fn preview_cache_get(
        &mut self,
        key: &PreviewRenderKey,
    ) -> Option<Arc<ratatui_image::protocol::Protocol>> {
        let pos = self
            .preview_encoded_cache
            .iter()
            .position(|(k, _)| k == key)?;
        let entry = self.preview_encoded_cache.remove(pos)?;
        let protocol = entry.1.clone();
        self.preview_encoded_cache.push_back(entry);
        Some(protocol)
    }

    fn preview_cache_insert(
        &mut self,
        key: PreviewRenderKey,
        protocol: Arc<ratatui_image::protocol::Protocol>,
    ) {
        if let Some(pos) = self
            .preview_encoded_cache
            .iter()
            .position(|(k, _)| *k == key)
        {
            self.preview_encoded_cache.remove(pos);
        }
        self.preview_encoded_cache.push_back((key, protocol));
        let max_entries = self
            .effective_preview_settings()
            .encode_cache_entries
            .max(1);
        while self.preview_encoded_cache.len() > max_entries {
            self.preview_encoded_cache.pop_front();
        }
    }

    async fn refresh_entries(&mut self) -> Result<()> {
        log::debug!("Refreshing directory: {:?}", self.current_dir);

        let old_selection = self.table_state.selected();
        let selected_path = self
            .table_state
            .selected()
            .and_then(|i| self.entries.get(i))
            .map(|e| e.path.clone());

        let raw_entries = self.backend.list_directory(&self.current_dir).await?;
        if self.directory_entries_dir.as_deref() != Some(self.current_dir.as_path()) {
            self.name_filter.clear();
            self.filter_original = None;
            self.directory_entries_dir = Some(self.current_dir.clone());
        }
        self.directory_entries = raw_entries;
        self.sort_directory_entries();
        let entries = self.prepare_directory_entries(&self.current_dir);

        let mut default_idx = 0;
        if self.config.show_dotdot && self.current_dir.parent().is_some() {
            default_idx += 1;
        }
        if self.config.show_current {
            default_idx += 1;
        }

        self.entries = entries;
        let recent = self.current_path_for_input();
        record_recent_path(&mut self.recent_paths, recent);
        self.explorer_revision = self.explorer_revision.wrapping_add(1);

        if let Some(path) = selected_path {
            if let Some(new_idx) = self.entries.iter().position(|e| e.path == path) {
                self.table_state.select(Some(new_idx));
            } else {
                let old_idx = old_selection.unwrap_or(default_idx);
                self.table_state
                    .select(Some(old_idx.min(self.entries.len().saturating_sub(1))));
            }
        } else if self.table_state.selected().is_none() || self.view_mode != ViewMode::Explorer {
            self.table_state
                .select(Some(default_idx.min(self.entries.len().saturating_sub(1))));
        }

        Ok(())
    }

    pub async fn refresh(&mut self) -> Result<()> {
        self.refresh_entries().await?;
        self.update_preview().await?;
        Ok(())
    }

    pub async fn refresh_current_view(&mut self) -> Result<()> {
        if self.view_mode == ViewMode::Tasks {
            self.sync_task_selection();
            return Ok(());
        }
        if self.view_mode == ViewMode::Explorer && self.event_tx.is_some() {
            let target = self.current_dir.clone();
            let previous_dir = self.current_dir.clone();
            return self
                .begin_directory_load_with_presentation(
                    target,
                    DirectoryLoadMode::Refresh,
                    None,
                    previous_dir,
                    true,
                )
                .await;
        }
        if let Some(path) = self.current_preview_path() {
            self.invalidate_preview_cache_for(&path);
        }
        let result = self.refresh_entries().await;
        if result.is_ok() {
            self.update_preview().await?;
        }
        result
    }

    fn prepare_directory_entries(&self, dir: &Path) -> Vec<FileMetadata> {
        let show_hidden = self.show_hidden;
        let needle = self.name_filter.trim().to_lowercase();
        let mut entries: Vec<FileMetadata> = self
            .directory_entries
            .iter()
            .filter(|e| {
                if !show_hidden
                    && e.path
                        .file_name()
                        .map(|name| name.to_string_lossy().starts_with('.'))
                        .unwrap_or(false)
                {
                    return false;
                }
                if needle.is_empty() {
                    return true;
                }
                let file_name = e
                    .path
                    .file_name()
                    .map(|name| name.to_string_lossy().to_lowercase())
                    .unwrap_or_default();
                let display = e.display_name.as_deref().unwrap_or("").to_lowercase();
                file_name.contains(&needle) || display.contains(&needle)
            })
            .cloned()
            .collect();
        // directory_entries is kept sorted; filtering preserves order. Prepend
        // the virtual entries without re-sorting the whole filtered list.
        let mut extra = Vec::new();
        if self.config.show_dotdot {
            if let Some(parent) = dir.parent() {
                extra.push(FileMetadata {
                    path: parent.to_path_buf(),
                    display_name: None,
                    size: 0,
                    is_dir: true,
                    is_symlink: false,
                    modified: None,
                    hash: None,
                });
            }
        }
        if self.config.show_current {
            extra.push(FileMetadata {
                path: dir.to_path_buf(),
                display_name: None,
                size: 0,
                is_dir: true,
                is_symlink: false,
                modified: None,
                hash: None,
            });
        }
        for (i, e) in extra.into_iter().enumerate() {
            entries.insert(i, e);
        }
        entries
    }

    fn apply_directory_entries(
        &mut self,
        dir: PathBuf,
        mode: DirectoryLoadMode,
        raw_entries: Vec<FileMetadata>,
        select_path: Option<PathBuf>,
    ) {
        if let Some(tab) = self.tabs.get_mut(self.active_tab) {
            tab.dirty = false;
        }
        let old_selection = self.table_state.selected();
        let selected_path = if mode == DirectoryLoadMode::Refresh {
            self.table_state
                .selected()
                .and_then(|i| self.entries.get(i))
                .map(|e| e.path.clone())
        } else {
            None
        };
        if self.current_dir != dir {
            self.name_filter.clear();
            self.filter_original = None;
        }
        self.directory_entries_dir = Some(dir.clone());
        self.directory_entries = raw_entries;
        self.sort_directory_entries();
        let entries = self.prepare_directory_entries(&dir);
        self.current_dir = dir;
        let recent = self.current_path_for_input();
        record_recent_path(&mut self.recent_paths, recent);
        self.entries = entries;
        self.explorer_revision = self.explorer_revision.wrapping_add(1);
        let mut default_idx = 0;
        if self.config.show_dotdot && self.current_dir.parent().is_some() {
            default_idx += 1;
        }
        if self.config.show_current {
            default_idx += 1;
        }
        if let Some(path) = select_path {
            if let Some(idx) = self.entries.iter().position(|e| e.path == path) {
                self.table_state.select(Some(idx));
                return;
            }
        }
        if let Some(path) = selected_path {
            if let Some(new_idx) = self.entries.iter().position(|e| e.path == path) {
                self.table_state.select(Some(new_idx));
                return;
            }
        }
        if mode == DirectoryLoadMode::Refresh {
            if let Some(old_idx) = old_selection {
                if !self.entries.is_empty() {
                    self.table_state
                        .select(Some(old_idx.min(self.entries.len().saturating_sub(1))));
                    return;
                }
            }
        }
        self.table_state
            .select(Some(default_idx.min(self.entries.len().saturating_sub(1))));
    }

    pub fn loading_popup_visible(&self) -> bool {
        self.pending_directory_load
            .as_ref()
            .map(|pending| pending.modal)
            .unwrap_or(false)
    }

    pub async fn begin_directory_load(
        &mut self,
        target: PathBuf,
        mode: DirectoryLoadMode,
        select_path: Option<PathBuf>,
    ) -> Result<()> {
        let previous_dir = self.current_dir.clone();
        self.begin_directory_load_with_presentation(target, mode, select_path, previous_dir, true)
            .await
    }

    pub async fn begin_directory_load_background(
        &mut self,
        target: PathBuf,
        mode: DirectoryLoadMode,
        select_path: Option<PathBuf>,
    ) -> Result<()> {
        let previous_dir = self.current_dir.clone();
        self.begin_directory_load_with_presentation(target, mode, select_path, previous_dir, false)
            .await
    }

    async fn begin_directory_load_with_presentation(
        &mut self,
        target: PathBuf,
        mode: DirectoryLoadMode,
        select_path: Option<PathBuf>,
        previous_dir: PathBuf,
        modal: bool,
    ) -> Result<()> {
        let cancel = CancellationToken::new();
        let cancel_for_job = cancel.clone();
        let backend = Arc::clone(&self.backend);
        let target_for_job = target.clone();
        let job = async move {
            let result = backend
                .list_directory_cancellable(&target_for_job, cancel_for_job)
                .await
                .map_err(|e| format!("{:#}", e));
            DirectoryJobOutcome {
                path: target_for_job,
                result,
                opened: None,
                select_path: None,
            }
        };
        self.begin_custom_directory_load(
            target,
            mode,
            select_path,
            previous_dir,
            modal,
            cancel,
            job,
        )
        .await
    }

    async fn begin_custom_directory_load<F>(
        &mut self,
        display_target: PathBuf,
        mode: DirectoryLoadMode,
        select_path: Option<PathBuf>,
        previous_dir: PathBuf,
        modal: bool,
        cancel: CancellationToken,
        job: F,
    ) -> Result<()>
    where
        F: std::future::Future<Output = DirectoryJobOutcome> + Send + 'static,
    {
        if self.event_tx.is_none() {
            let outcome = job.await;
            let entries = outcome
                .result
                .map_err(|error| anyhow::anyhow!("{}", error))?;
            if let Some(opened) = outcome.opened {
                self.apply_opened_backend(opened);
            }
            let preview_before = self.current_preview_path();
            let final_select_path = outcome.select_path.or(select_path);
            self.apply_directory_entries(outcome.path, mode, entries, final_select_path);
            if let Some(preview) = preview_before {
                self.invalidate_preview_cache_for(&preview);
            }
            self.update_preview().await?;
            return Ok(());
        }
        if let Some(previous) = self.pending_directory_load.take() {
            previous.cancel.cancel();
        }
        let id = self.activity_id.wrapping_add(1);
        self.activity_id = id;
        let started_at = Instant::now();
        let display = display_target.to_string_lossy();
        let label = match mode {
            DirectoryLoadMode::Refresh => format!("Refreshing {}...", display),
            DirectoryLoadMode::Navigate => format!("Loading {}...", display),
        };
        self.activity = Some(ActivityState {
            id,
            label,
            started_at,
        });
        self.pending_directory_load = Some(PendingDirectoryLoad {
            activity_id: id,
            target_path: display_target,
            previous_dir,
            mode: mode.clone(),
            modal,
            started_at,
            cancel: cancel.clone(),
        });
        let tx = self.event_tx.clone().expect("checked above");
        let fallback_select_path = select_path;
        tokio::spawn(async move {
            let outcome = job.await;
            if cancel.is_cancelled() {
                return;
            }
            let select_path = outcome.select_path.or(fallback_select_path);
            let _ = tx
                .send(crate::tui::events::TuiEvent::Backend(
                    crate::tui::events::BackendEvent::DirectoryLoaded {
                        request_id: id,
                        path: outcome.path,
                        mode,
                        result: outcome.result,
                        opened: outcome.opened,
                        select_path,
                    },
                ))
                .await;
        });
        Ok(())
    }

    fn apply_opened_backend(&mut self, opened: crate::tui::events::OpenedBackend) {
        self.backend = opened.backend;
        self.backend_instance_id = self.next_backend_instance_id;
        self.next_backend_instance_id += 1;
        self.ssh_connection = opened.ssh_connection;
        self.ssh_home = opened.ssh_home;
        self.terminal_info.backend = opened.label;
        self.register_current_location();
        self.active_terminal = None;
        self.recent_paths.clear();
        self.cancel_path_suggestions();
        if let Some(service) = &self.preview_service {
            service.clear_cache();
        }
    }

    pub fn cancel_activity(&mut self) -> bool {
        if self.activity.is_some() || self.pending_directory_load.is_some() {
            self.activity_id = self.activity_id.wrapping_add(1);
            self.activity = None;
            if let Some(pending) = self.pending_directory_load.take() {
                pending.cancel.cancel();
            }
            true
        } else {
            false
        }
    }

    pub async fn apply_directory_loaded_event(
        &mut self,
        request_id: u64,
        path: PathBuf,
        mode: DirectoryLoadMode,
        result: std::result::Result<Vec<FileMetadata>, String>,
        opened: Option<crate::tui::events::OpenedBackend>,
        select_path: Option<PathBuf>,
    ) {
        let Some(pending) = self.pending_directory_load.as_ref() else {
            return;
        };
        if pending.activity_id != request_id {
            return;
        }
        let previous_dir = pending.previous_dir.clone();
        self.pending_directory_load = None;
        self.activity = None;
        match result {
            Ok(entries) => {
                if let Some(opened) = opened {
                    self.apply_opened_backend(opened);
                }
                let preview_before = self.current_preview_path();
                self.apply_directory_entries(path, mode, entries, select_path);
                if let Some(preview) = preview_before {
                    self.invalidate_preview_cache_for(&preview);
                }
                let _ = self.update_preview().await;
            }
            Err(error) => {
                if mode == DirectoryLoadMode::Navigate {
                    self.current_dir = previous_dir;
                }
                self.notify(
                    NotificationLevel::Error,
                    format!("Failed to load {}: {}", path.display(), error),
                );
            }
        }
    }

    pub fn make_view_snapshot(&self) -> ViewSnapshot {
        ViewSnapshot {
            view_mode: self.view_mode,
            focus: self.focus,
            current_dir: self.current_dir.clone(),
            table_selected: self.table_state.selected(),
            list_selected: self.list_state.selected(),
            path_selected: self.path_list_state.selected(),
            selected_task_id: self.selected_task_id,
            search_results: self.search_results.clone(),
            duplicates: self.duplicates.clone(),
            entries: self.entries.clone(),
            slideshow_active: self.slideshow_active,
        }
    }

    pub fn push_view_snapshot(&mut self) {
        let snapshot = self.make_view_snapshot();
        if self.view_history.len() >= 8 {
            self.view_history.remove(0);
        }
        self.view_history.push(snapshot);
    }

    pub fn restore_view_snapshot(&mut self, snapshot: ViewSnapshot) {
        self.view_mode = snapshot.view_mode;
        self.focus = snapshot.focus;
        self.current_dir = snapshot.current_dir;
        self.table_state.select(snapshot.table_selected);
        self.list_state.select(snapshot.list_selected);
        self.path_list_state.select(snapshot.path_selected);
        self.selected_task_id = snapshot.selected_task_id;
        self.search_results = snapshot.search_results;
        self.duplicates = snapshot.duplicates;
        self.entries = snapshot.entries;
        self.slideshow_active = snapshot.slideshow_active;
        self.explorer_revision = self.explorer_revision.wrapping_add(1);
        self.active_terminal = None;
        self.esc_timer = None;
        if self.view_mode == ViewMode::Tasks {
            self.sync_task_selection();
        }
    }

    pub async fn navigate_back(&mut self) -> bool {
        if let Some(snapshot) = self.view_history.pop() {
            let restore_explorer_refresh =
                snapshot.view_mode == ViewMode::Explorer && self.event_tx.is_some();
            let target_dir = snapshot.current_dir.clone();
            let mode = if restore_explorer_refresh {
                Some(DirectoryLoadMode::Refresh)
            } else {
                None
            };
            self.restore_view_snapshot(snapshot);
            if let Some(mode) = mode {
                let _ = self.begin_directory_load(target_dir, mode, None).await;
            } else {
                let _ = self.update_preview().await;
            }
            return true;
        }
        if self.view_mode != ViewMode::Explorer {
            self.view_mode = ViewMode::Explorer;
            self.focus = Focus::Explorer;
            self.slideshow_active = false;
            let target = self.current_dir.clone();
            if self.event_tx.is_some() {
                let _ = self
                    .begin_directory_load(target, DirectoryLoadMode::Refresh, None)
                    .await;
            } else {
                let _ = self.refresh().await;
            }
            return true;
        }
        false
    }

    fn default_sort_direction(by: SortBy) -> SortDirection {
        match by {
            SortBy::Name => SortDirection::Ascending,
            SortBy::Size | SortBy::Date => SortDirection::Descending,
        }
    }

    pub async fn toggle_hidden_files(&mut self) -> Result<()> {
        let old_index = self.table_state.selected().unwrap_or(0);
        let selected_path = self
            .table_state
            .selected()
            .and_then(|index| self.entries.get(index))
            .map(|entry| entry.path.clone());
        self.show_hidden = !self.show_hidden;
        self.entries = self.prepare_directory_entries(&self.current_dir);
        self.explorer_revision = self.explorer_revision.wrapping_add(1);
        let new_selected_path = if let Some(path) = selected_path.as_ref() {
            if let Some(index) = self.entries.iter().position(|entry| &entry.path == path) {
                self.table_state.select(Some(index));
                Some(path.clone())
            } else if self.entries.is_empty() {
                self.table_state.select(None);
                None
            } else {
                let index = old_index.min(self.entries.len().saturating_sub(1));
                self.table_state.select(Some(index));
                self.entries.get(index).map(|entry| entry.path.clone())
            }
        } else if self.entries.is_empty() {
            self.table_state.select(None);
            None
        } else {
            let mut index = 0;
            if self.config.show_dotdot && self.current_dir.parent().is_some() {
                index += 1;
            }
            if self.config.show_current {
                index += 1;
            }
            let index = index.min(self.entries.len().saturating_sub(1));
            self.table_state.select(Some(index));
            self.entries.get(index).map(|entry| entry.path.clone())
        };
        let state = if self.show_hidden { "shown" } else { "hidden" };
        self.notify(NotificationLevel::Info, format!("Hidden files: {}", state));
        if selected_path != new_selected_path {
            self.update_preview().await?;
        }
        Ok(())
    }

    pub fn set_sort(&mut self, by: SortBy) {
        if self.sort_by == by {
            self.sort_direction = match self.sort_direction {
                SortDirection::Ascending => SortDirection::Descending,
                SortDirection::Descending => SortDirection::Ascending,
            };
        } else {
            self.sort_by = by;
            self.sort_direction = Self::default_sort_direction(by);
        }
        self.sort_directory_entries();
        self.resort_preserving_selection();
    }

    pub fn set_sort_column(&mut self, column: usize) {
        let by = match column {
            0 => SortBy::Name,
            1 => SortBy::Size,
            _ => SortBy::Date,
        };
        self.set_sort(by);
    }

    pub fn set_name_filter(&mut self, filter: String) {
        if self.name_filter == filter {
            return;
        }
        let selected_path = self
            .table_state
            .selected()
            .and_then(|index| self.entries.get(index))
            .map(|entry| entry.path.clone());
        self.name_filter = filter;
        let entries = self.prepare_directory_entries(&self.current_dir);
        self.entries = entries;
        self.explorer_revision = self.explorer_revision.wrapping_add(1);
        let mut default_idx = 0;
        if self.config.show_dotdot && self.current_dir.parent().is_some() {
            default_idx += 1;
        }
        if self.config.show_current {
            default_idx += 1;
        }
        if let Some(path) = selected_path {
            if let Some(index) = self.entries.iter().position(|entry| entry.path == path) {
                self.table_state.select(Some(index));
                return;
            }
        }
        if self.entries.is_empty() {
            self.table_state.select(None);
        } else {
            let index = default_idx.min(self.entries.len().saturating_sub(1));
            self.table_state.select(Some(index));
        }
    }

    pub fn clear_name_filter(&mut self) {
        self.set_name_filter(String::new());
    }

    fn resort_preserving_selection(&mut self) {
        let selected_path = self
            .table_state
            .selected()
            .and_then(|i| self.entries.get(i))
            .map(|e| e.path.clone());
        let old_index = self.table_state.selected().unwrap_or(0);
        self.sort_entries();
        self.explorer_revision = self.explorer_revision.wrapping_add(1);
        if let Some(path) = selected_path {
            if let Some(idx) = self.entries.iter().position(|e| e.path == path) {
                self.table_state.select(Some(idx));
                return;
            }
        }
        if !self.entries.is_empty() {
            self.table_state
                .select(Some(old_index.min(self.entries.len() - 1)));
        }
    }

    fn sort_file_slice(&self, to_sort: &mut [FileMetadata]) {
        if to_sort.is_empty() {
            return;
        }
        let dir = self.sort_direction;
        match self.sort_by {
            SortBy::Name => to_sort.sort_by(|a, b| {
                let name_a = a
                    .display_name
                    .as_deref()
                    .map(std::ffi::OsStr::new)
                    .unwrap_or_else(|| a.path.file_name().unwrap_or_default());
                let name_b = b
                    .display_name
                    .as_deref()
                    .map(std::ffi::OsStr::new)
                    .unwrap_or_else(|| b.path.file_name().unwrap_or_default());
                let primary = name_a.cmp(name_b);
                let primary = if dir == SortDirection::Ascending {
                    primary
                } else {
                    primary.reverse()
                };
                primary.then_with(|| a.path.cmp(&b.path))
            }),
            SortBy::Size => to_sort.sort_by(|a, b| {
                let primary = b.size.cmp(&a.size);
                let primary = if dir == SortDirection::Descending {
                    primary
                } else {
                    primary.reverse()
                };
                primary.then_with(|| a.path.cmp(&b.path))
            }),
            SortBy::Date => to_sort.sort_by(|a, b| {
                let primary = b.modified.cmp(&a.modified);
                let primary = if dir == SortDirection::Descending {
                    primary
                } else {
                    primary.reverse()
                };
                primary.then_with(|| a.path.cmp(&b.path))
            }),
        }
    }

    fn sort_directory_entries(&mut self) {
        if self.directory_entries.is_empty() {
            return;
        }
        let mut entries = std::mem::take(&mut self.directory_entries);
        self.sort_file_slice(&mut entries);
        self.directory_entries = entries;
    }

    pub fn sort_entries(&mut self) {
        if self.entries.is_empty() {
            return;
        }
        let mut skip = 0;
        if self.config.show_dotdot && self.current_dir.parent().is_some() {
            skip += 1;
        }
        if self.config.show_current {
            skip += 1;
        }
        if self.entries.len() > skip {
            let mut entries = std::mem::take(&mut self.entries);
            self.sort_file_slice(&mut entries[skip..]);
            self.entries = entries;
        }
    }

    pub fn current_preview_path(&self) -> Option<PathBuf> {
        match self.view_mode {
            ViewMode::Explorer => {
                let selected = self.table_state.selected().unwrap_or(0);
                self.entries.get(selected).map(|e| e.path.clone())
            }
            ViewMode::Search => {
                let selected = self.list_state.selected().unwrap_or(0);
                self.search_results.get(selected).cloned()
            }
            ViewMode::Duplicates => {
                let group_idx = self.selected_duplicate_group_index()?;
                let entry_idx = self.path_list_state.selected().unwrap_or(0);
                self.duplicates
                    .get(group_idx)
                    .and_then(|group| group.entries.get(entry_idx))
                    .map(|entry| entry.file.path.clone())
            }
            ViewMode::Tasks => None,
        }
    }

    pub fn selected_task(&self) -> Option<&crate::tui::tasks::TaskRecord> {
        let selected = self.list_state.selected().unwrap_or(0);
        self.task_manager.tasks().iter().rev().nth(selected)
    }

    pub fn task_details_text(&self) -> String {
        let Some(task) = self.selected_task() else {
            return "No tasks yet.\n\nStart a keyword search with s, duplicate search with d, open an editor with e, or run an action with a from Explorer.".to_string();
        };
        let type_label = match &task.kind {
            TaskKind::DuplicateSearch { .. } => "Duplicate Search",
            TaskKind::KeywordSearch { .. } => "Keyword Search",
            TaskKind::DeleteFiles { .. } => "Delete Files",
            TaskKind::SmartMark { .. } => "Smart Mark",
            TaskKind::Terminal { .. } => "Terminal",
            TaskKind::Action { .. } => "Action",
            TaskKind::BulkAction { .. } => "Bulk Action",
            TaskKind::FileOperation {
                operation,
                privileged,
                ..
            } => {
                if *privileged {
                    match operation {
                        BackendOperationKind::Copy => "Copy (sudo)",
                        BackendOperationKind::Move => "Move (sudo)",
                        BackendOperationKind::Rename => "Rename (sudo)",
                        BackendOperationKind::Mkdir => "Mkdir (sudo)",
                        BackendOperationKind::Delete => "Delete (sudo)",
                        BackendOperationKind::Chmod => "Chmod (sudo)",
                        BackendOperationKind::Chown => "Chown (sudo)",
                    }
                } else {
                    match operation {
                        BackendOperationKind::Copy => "Copy",
                        BackendOperationKind::Move => "Move",
                        BackendOperationKind::Rename => "Rename",
                        BackendOperationKind::Mkdir => "Mkdir",
                        BackendOperationKind::Delete => "Delete",
                        BackendOperationKind::Chmod => "Chmod",
                        BackendOperationKind::Chown => "Chown",
                    }
                }
            }
        };
        let mut details = format!(
            " Task #{}\n Type        : {}\n Description : {}\n Status      : {}\n Started     : {}\n",
            task.id,
            type_label,
            task.description,
            task.status.label(),
            task.timestamp.format("%Y-%m-%d %H:%M:%S")
        );
        if self.transfer_conflicts.contains_key(&task.id) {
            details.push_str(" Interaction : Transfer conflicts (Enter to resolve)\n");
        }
        if task.kind.is_interactive_terminal() {
            details.push_str(" Interaction : TTY (Enter in Tasks list to attach)\n");
        }
        if let Some(finished) = task.finished_at {
            let duration = finished
                .signed_duration_since(task.timestamp)
                .num_seconds()
                .max(0);
            details.push_str(&format!(
                " Finished    : {} (elapsed {}s)\n",
                finished.format("%Y-%m-%d %H:%M:%S"),
                duration
            ));
        } else if task.status.is_active() {
            let elapsed = chrono::Local::now()
                .signed_duration_since(task.timestamp)
                .num_seconds()
                .max(0);
            details.push_str(&format!(" Elapsed     : {}s\n", elapsed));
        }
        details.push_str(&format!(" CWD         : {}\n", task.cwd.display()));
        match &task.kind {
            TaskKind::BulkAction { commands, .. } => {
                if let Some(progress) = &task.progress {
                    if progress.total > 0 && progress.current > 0 {
                        let idx = (progress.current - 1) as usize;
                        if let Some(command) = commands.get(idx) {
                            details.push_str(&format!(" Command     : {}\n", command));
                        }
                    }
                }
                details.push_str(&format!(" Commands    : {}\n", commands.len()));
                for (idx, command) in commands.iter().take(20).enumerate() {
                    details.push_str(&format!("   [{}] {}\n", idx + 1, command));
                }
                if commands.len() > 20 {
                    details.push_str(&format!(
                        "   ... and {} more commands\n",
                        commands.len() - 20
                    ));
                }
            }
            TaskKind::Action { command, .. } | TaskKind::Terminal { command, .. } => {
                details.push_str(&format!(" Command     : {}\n", command));
            }
            _ => {}
        }
        if task.status == TaskStatus::Queued {
            let queue_pos = if task.kind.class() == TaskClass::Terminal {
                self.task_manager
                    .terminal_queue
                    .iter()
                    .position(|job| job.id == task.id)
                    .map(|pos| (pos + 1, self.task_manager.max_terminals()))
            } else {
                self.task_manager
                    .scan_queue
                    .iter()
                    .position(|id| *id == task.id)
                    .map(|pos| (pos + 1, self.task_manager.max_concurrent()))
            };
            if let Some((pos, limit)) = queue_pos {
                details.push_str(&format!(
                    " Queue       : position #{} ({} running max)\n",
                    pos, limit
                ));
            }
        }
        if task.status == TaskStatus::Cancelling {
            details.push_str(" Cancellation requested; waiting for worker to stop...\n");
        }
        if let Some(failure) = &task.failure {
            details.push_str(&format!(" Error       : {}\n", failure.summary));
            if let Some(detail) = &failure.detail {
                if !detail.is_empty() {
                    details.push_str(" Detail      :\n");
                    for line in detail.lines() {
                        details.push_str(&format!("   {}\n", line));
                    }
                }
            }
        } else if let TaskStatus::Failed(error) = &task.status {
            details.push_str(&format!(" Error       : {}\n", error));
        }
        if let Some(progress) = &task.progress {
            details.push_str("\n Progress\n");
            details.push_str(&format!("   {}\n", progress.message));
            if progress.total > 0 {
                let pct = (progress.current.min(progress.total) as f64 / progress.total as f64
                    * 100.0)
                    .round();
                details.push_str(&format!(
                    "   [{}] {:.0}% ({}/{}) {}\n",
                    crate::tui::ui::progress_bar(progress.current, progress.total, 12),
                    pct,
                    progress.current,
                    progress.total,
                    progress.phase
                ));
            }
        }
        details.push_str("\n Result\n");
        if let Some(message) = &task.result_message {
            details.push_str(&format!("   {}\n", message));
        } else {
            details.push_str("   (no result message yet)\n");
        }
        details.push_str("\n Results Summary\n");
        if let Some(data) = &task.result {
            match data {
                TaskData::Duplicates(groups) => {
                    let reclaimable: u64 =
                        groups.iter().map(|group| group.reclaimable_bytes()).sum();
                    details.push_str(&format!(
                        "   {} duplicate groups found ({} reclaimable).\n",
                        groups.len(),
                        crate::tui::utils::format_size(reclaimable)
                    ));
                    for group in groups.iter().take(5) {
                        details.push_str(&format!(
                            "   - {}...: {} files ({})\n",
                            group.hash.short(),
                            group.entries.len(),
                            crate::tui::utils::format_size(group.reclaimable_bytes())
                        ));
                    }
                    if groups.len() > 5 {
                        details.push_str(&format!("   ... and {} more groups\n", groups.len() - 5));
                    }
                }
                TaskData::Search(matches) => {
                    details.push_str(&format!("   {} matches found.\n", matches.len()));
                    for p in matches.iter().take(10) {
                        details.push_str(&format!("   - {}\n", p.display()));
                    }
                    if matches.len() > 10 {
                        details
                            .push_str(&format!("   ... and {} more matches\n", matches.len() - 10));
                    }
                }
                TaskData::FileOperation {
                    operation,
                    completed,
                    skipped,
                    errors,
                } => {
                    details.push_str(&format!(
                        "   {}: {} completed, {} skipped, {} failed.\n",
                        operation.as_str(),
                        completed.len(),
                        skipped.len(),
                        errors.len()
                    ));
                    for p in completed.iter().take(10) {
                        details.push_str(&format!("   - ok: {}\n", p.display()));
                    }
                    if completed.len() > 10 {
                        details.push_str(&format!(
                            "   ... and {} more completed\n",
                            completed.len() - 10
                        ));
                    }
                    for p in skipped.iter().take(10) {
                        details.push_str(&format!("   - skipped (source kept): {}\n", p.display()));
                    }
                    if skipped.len() > 10 {
                        details
                            .push_str(&format!("   ... and {} more skipped\n", skipped.len() - 10));
                    }
                    for (p, error) in errors.iter().take(10) {
                        details.push_str(&format!("   - failed: {}: {}\n", p.display(), error));
                    }
                    if errors.len() > 10 {
                        details
                            .push_str(&format!("   ... and {} more failed\n", errors.len() - 10));
                    }
                }
                TaskData::Deleted { deleted, errors } => {
                    details.push_str(&format!(
                        "   {} deleted, {} failed.\n",
                        deleted.len(),
                        errors.len()
                    ));
                    for p in deleted.iter().take(10) {
                        details.push_str(&format!("   - deleted: {}\n", p.path.display()));
                    }
                    if deleted.len() > 10 {
                        details
                            .push_str(&format!("   ... and {} more deleted\n", deleted.len() - 10));
                    }
                    for (p, error) in errors.iter().take(10) {
                        details.push_str(&format!(
                            "   - failed: {}: {}\n",
                            p.path.display(),
                            error
                        ));
                    }
                    if errors.len() > 10 {
                        details
                            .push_str(&format!("   ... and {} more failed\n", errors.len() - 10));
                    }
                }
                TaskData::SmartMark { marks, .. } => {
                    details.push_str(&format!("   {} path(s) marked.\n", marks.len()));
                    for p in marks.iter().take(10) {
                        details.push_str(&format!("   - {}\n", p.path.display()));
                    }
                    if marks.len() > 10 {
                        details.push_str(&format!("   ... and {} more marked\n", marks.len() - 10));
                    }
                }
            }
        } else {
            details.push_str("   (pending)\n");
        }
        details
    }

    pub fn task_details_title(&self) -> String {
        match self.selected_task() {
            Some(task) => format!(" Task #{} - {} ", task.id, task.status.label()),
            None => " Task Details ".to_string(),
        }
    }

    pub fn select_task_row(&mut self, row: usize) {
        let total = self.task_manager.tasks().len();
        if total == 0 {
            self.list_state.select(None);
            self.selected_task_id = None;
            self.task_details_scroll = 0;
            return;
        }
        let row = row.min(total - 1);
        let old_id = self.selected_task_id;
        self.list_state.select(Some(row));
        let id = self
            .task_manager
            .tasks()
            .iter()
            .rev()
            .nth(row)
            .map(|t| t.id);
        self.selected_task_id = id;
        if old_id != id {
            self.task_details_scroll = 0;
        }
    }

    pub fn sync_task_selection(&mut self) -> bool {
        if self.view_mode != ViewMode::Tasks {
            return false;
        }
        let total = self.task_manager.tasks().len();
        let old_selected = self.list_state.selected();
        let old_id = self.selected_task_id;
        if total == 0 {
            self.list_state.select(None);
            self.selected_task_id = None;
            let changed =
                old_selected.is_some() || old_id.is_some() || self.task_details_scroll != 0;
            self.task_details_scroll = 0;
            return changed;
        }
        let found = self.selected_task_id.and_then(|id| {
            self.task_manager
                .tasks()
                .iter()
                .rev()
                .position(|t| t.id == id)
        });
        let row = found.unwrap_or_else(|| old_selected.unwrap_or(0).min(total - 1));
        let id = self
            .task_manager
            .tasks()
            .iter()
            .rev()
            .nth(row)
            .map(|t| t.id);
        let changed = old_selected != Some(row) || old_id != id;
        if old_id != id {
            self.task_details_scroll = 0;
        }
        self.list_state.select(Some(row));
        self.selected_task_id = id;
        changed
    }

    pub async fn enter_tasks_view(&mut self) {
        self.view_mode = ViewMode::Tasks;
        self.focus = Focus::Explorer;
        self.slideshow_active = false;
        if self
            .selected_task_id
            .and_then(|id| self.task_manager.get(id))
            .is_none()
        {
            self.selected_task_id = self.task_manager.tasks().last().map(|t| t.id);
        }
        self.sync_task_selection();
        let _ = self.update_preview().await;
    }

    pub async fn navigate_to_tasks(&mut self) {
        if self
            .view_history
            .last()
            .map(|s| s.view_mode == ViewMode::Tasks)
            .unwrap_or(false)
        {
            if let Some(snapshot) = self.view_history.pop() {
                self.restore_view_snapshot(snapshot);
                let _ = self.update_preview().await;
                return;
            }
        }
        if self.view_mode != ViewMode::Tasks {
            self.push_view_snapshot();
        }
        self.enter_tasks_view().await;
    }

    pub async fn enter_search_view(&mut self, results: Vec<PathBuf>) {
        if self.view_mode != ViewMode::Search {
            self.push_view_snapshot();
        }
        self.view_mode = ViewMode::Search;
        self.focus = Focus::Explorer;
        self.slideshow_active = false;
        self.search_results = results;
        self.search_result_marquee = MarqueeState::new();
        self.preview_last_click = None;
        self.last_click = None;
        if self.search_results.is_empty() {
            self.list_state.select(None);
        } else {
            self.list_state.select(Some(0));
        }
        self.preview_scroll = 0;
        let _ = self.update_preview().await;
    }

    pub async fn enter_duplicates_view(&mut self, groups: Vec<DuplicateGroup>) {
        if self.view_mode != ViewMode::Duplicates {
            self.push_view_snapshot();
        }
        self.duplicates = groups;
        self.reconcile_duplicate_marks();
        self.view_mode = ViewMode::Duplicates;
        self.focus = Focus::DuplicateGroups;
        self.slideshow_active = false;
        self.duplicate_group_filter.clear();
        self.list_state.select(Some(0));
        self.path_list_state.select(Some(0));
        self.preview_last_click = None;
        self.last_click = None;
        self.duplicate_prefix_marquee = MarqueeState::new();
        self.duplicate_path_marquee = MarqueeState::new();
        let _ = self.update_preview().await;
    }

    fn reconcile_duplicate_marks(&mut self) {
        let mut valid: HashMap<FileRef, DuplicateValidation> = HashMap::new();
        for group in &self.duplicates {
            for entry in &group.entries {
                valid.insert(
                    entry.file.clone(),
                    DuplicateValidation::from_group_entry(group, entry),
                );
            }
        }
        let before = self.duplicate_marks.len();
        self.duplicate_marks.retain(|file, validation| {
            valid.get(file).is_some_and(|current| current == validation)
        });
        if self.duplicate_marks.len() < before {
            self.notify(
                NotificationLevel::Warning,
                format!(
                    "Removed {} stale duplicate mark(s)",
                    before - self.duplicate_marks.len()
                ),
            );
        }
    }

    pub async fn open_path_location(&mut self, path: PathBuf) -> Result<()> {
        let Some(parent) = path.parent() else {
            return Ok(());
        };
        if self.view_mode != ViewMode::Explorer {
            self.push_view_snapshot();
        }
        let target_dir = parent.to_path_buf();
        let previous_dir = self.current_dir.clone();
        self.view_mode = ViewMode::Explorer;
        self.focus = Focus::Explorer;
        self.slideshow_active = false;
        self.menu_position = None;
        self.preview_last_click = None;
        self.last_click = None;
        self.begin_directory_load_with_presentation(
            target_dir,
            DirectoryLoadMode::Navigate,
            Some(path),
            previous_dir,
            true,
        )
        .await
    }

    pub async fn open_search_result_location(&mut self, path: PathBuf) -> Result<()> {
        self.open_path_location(path).await
    }

    #[cfg(test)]
    pub fn apply_preview_data(&mut self, path: PathBuf, data: crate::tui::events::PreviewData) {
        let request_id = self.preview_request_id;
        self.apply_preview_data_inner(request_id, path, data);
    }

    pub fn apply_preview_event(
        &mut self,
        request_id: u64,
        path: PathBuf,
        data: crate::tui::events::PreviewData,
    ) {
        if request_id != self.preview_request_id {
            return;
        }
        self.apply_preview_data_inner(request_id, path, data);
    }

    fn apply_preview_data_inner(
        &mut self,
        _request_id: u64,
        path: PathBuf,
        data: crate::tui::events::PreviewData,
    ) {
        use crate::tui::events::PreviewData;

        if self.current_preview_path().as_ref() != Some(&path) {
            return;
        }

        self.preview_external_stage = None;
        self.preview_external_progress = None;
        self.preview_image = None;
        self.preview_render_key = None;
        self.preview_pending_key = None;
        self.clear_preview_lines();
        self.preview_scroll = 0;
        match data {
            PreviewData::Text(content) => {
                self.set_text_preview(&path, content);
            }
            PreviewData::ExternalText { content, syntax } => {
                self.set_external_text_preview(&path, content, syntax);
            }
            PreviewData::StyledText(lines) => {
                self.original_image = None;
                self.preview_loading = None;
                self.preview_content.clear();
                self.preview_lines = lines;
                self.preview_paragraph_cache = None;
            }
            PreviewData::Binary(data) => {
                self.original_image = None;
                self.preview_loading = None;
                self.preview_content = self.get_hex_dump(&data);
            }
            PreviewData::Image(dyn_img) => {
                self.apply_image(PreviewImage::new(dyn_img), &path, false);
            }
            PreviewData::Directory(entries) => {
                self.original_image = None;
                self.preview_loading = None;
                let mut content = format!("Directory: {}\n\n", path.display());
                for sub in entries.iter().take(20) {
                    let icon = if sub.is_dir { "📁" } else { "📄" };
                    content.push_str(&format!(
                        "{} {}\n",
                        icon,
                        sub.path.file_name().unwrap_or_default().to_string_lossy()
                    ));
                }
                if entries.len() > 20 {
                    content.push_str("...");
                }
                self.preview_content = content;
            }
        }
    }

    fn apply_image(&mut self, image: Arc<PreviewImage>, path: &Path, keep_loading: bool) {
        let (w, h) = (image.base().width(), image.base().height());
        self.clear_preview_lines();
        self.original_image = Some(image);
        self.preview_image = None;
        self.preview_render_key = None;
        self.preview_pending_key = None;
        self.preview_generation = self.preview_generation.wrapping_add(1);
        self.preview_image_dims = (w, h);
        self.preview_zoom = 1.0;
        self.preview_pan = (0, 0);
        self.image_scale_mode = self.config.image_scale_mode;
        self.preview_content = format!("Image: {} ({}x{})", path.display(), w, h);
        if keep_loading {
            if self.preview_loading.is_none() {
                self.preview_loading = Some(PreviewLoading {
                    path: path.to_path_buf(),
                    started_at: Instant::now(),
                });
            }
        } else {
            self.preview_loading = None;
        }
    }

    pub fn apply_decoded_image(
        &mut self,
        request_id: u64,
        path: PathBuf,
        result: Result<Arc<PreviewImage>, String>,
    ) -> bool {
        if request_id != self.preview_request_id {
            return false;
        }
        if self.current_preview_path().as_ref() != Some(&path) {
            return false;
        }
        match result {
            Ok(image) => {
                self.apply_image(image, &path, true);
                true
            }
            Err(error) => {
                self.original_image = None;
                self.preview_image = None;
                self.preview_render_key = None;
                self.preview_pending_key = None;
                self.preview_loading = None;
                self.clear_preview_lines();
                self.preview_content = error;
                true
            }
        }
    }

    pub fn apply_encoded_preview(
        &mut self,
        key: PreviewRenderKey,
        result: Result<Arc<ratatui_image::protocol::Protocol>, String>,
    ) -> bool {
        if key.generation != self.preview_generation {
            return false;
        }
        match result {
            Ok(protocol) => {
                self.preview_cache_insert(key, protocol.clone());
                if self.protocol_challenge_pending {
                    if self.preview_pending_key == Some(key) {
                        self.preview_pending_key = None;
                    }
                    return false;
                }
                if self.preview_pending_key == Some(key) {
                    self.preview_pending_key = None;
                    self.preview_image = Some(protocol);
                    self.preview_render_key = Some(key);
                    self.preview_loading = None;
                    self.schedule_prefetch();
                    return true;
                }
                false
            }
            Err(error) => {
                if self.protocol_challenge_pending {
                    if self.preview_pending_key == Some(key) {
                        self.preview_pending_key = None;
                    }
                    return false;
                }
                if self.preview_pending_key == Some(key) {
                    self.preview_pending_key = None;
                    self.preview_loading = None;
                    self.original_image = None;
                    self.preview_image = None;
                    self.preview_render_key = None;
                    self.preview_content = format!("Failed to encode image: {}", error);
                    return true;
                }
                false
            }
        }
    }

    pub fn apply_highlighted(
        &mut self,
        request_id: u64,
        path: PathBuf,
        lines: Vec<ratatui::text::Line<'static>>,
    ) -> bool {
        if request_id != self.preview_request_id {
            return false;
        }
        if self.current_preview_path().as_ref() != Some(&path) {
            return false;
        }
        self.preview_lines = lines;
        self.preview_paragraph_cache = None;
        self.preview_scroll = 0;
        if self
            .preview_loading
            .as_ref()
            .map(|l| l.path == path)
            .unwrap_or(false)
        {
            self.preview_loading = None;
        }
        true
    }

    pub fn invalidate_preview_cache_for(&mut self, path: &Path) {
        if let Some(service) = &self.preview_service {
            service.invalidate_path(path);
        }
        self.preview_encoded_cache.clear();
    }

    fn schedule_prefetch(&mut self) {
        if let Some(token) = self.preview_prefetch_token.take() {
            token.cancel();
        }
        let settings = self.effective_preview_settings();
        if settings.prefetch_neighbors == 0 || self.original_image.is_none() {
            return;
        }
        let Some(service) = self.preview_service.clone() else {
            return;
        };
        if self.view_mode != ViewMode::Explorer {
            return;
        }
        let selected = self.table_state.selected().unwrap_or(0);
        let len = self.entries.len();
        let n = settings.prefetch_neighbors;
        let mut neighbors: Vec<(PathBuf, u64, Option<chrono::DateTime<chrono::Utc>>)> = Vec::new();
        let mut left_count = 0;
        for offset in 1..len {
            if selected < offset {
                break;
            }
            if let Some(entry) = self.entries.get(selected - offset) {
                if !entry.is_dir
                    && self.is_image_file(&entry.path)
                    && entry.size <= PREFETCH_MAX_FILE_BYTES
                {
                    neighbors.push((entry.path.clone(), entry.size, entry.modified));
                    left_count += 1;
                    if left_count >= n {
                        break;
                    }
                }
            }
        }
        let mut right_count = 0;
        for offset in 1..len {
            let Some(idx) = selected.checked_add(offset) else {
                break;
            };
            let Some(entry) = self.entries.get(idx) else {
                break;
            };
            if !entry.is_dir
                && self.is_image_file(&entry.path)
                && entry.size <= PREFETCH_MAX_FILE_BYTES
            {
                neighbors.push((entry.path.clone(), entry.size, entry.modified));
                right_count += 1;
                if right_count >= n {
                    break;
                }
            }
        }
        if neighbors.is_empty() {
            return;
        }

        let token = CancellationToken::new();
        self.preview_prefetch_token = Some(token.clone());
        let request_id = self.preview_request_id;
        let backend = Arc::clone(&self.backend);
        let delay = settings.prefetch_idle_delay_ms;
        tokio::spawn(async move {
            if delay > 0 {
                tokio::time::sleep(Duration::from_millis(delay)).await;
            }
            if token.is_cancelled() {
                return;
            }
            for (path, size, modified) in neighbors {
                if token.is_cancelled() {
                    return;
                }
                let cache_key = ImageCacheKey::new_scoped(
                    backend.scope_id_for_path(&path),
                    path.clone(),
                    size,
                    modified,
                );
                if service.cached(&cache_key).is_some() {
                    continue;
                }
                if let Ok(bytes) = backend.read_file(&path).await {
                    if token.is_cancelled() {
                        return;
                    }
                    service.request_prefetch(build_decode_request(
                        request_id,
                        DecodeKind::Prefetch,
                        path,
                        cache_key,
                        bytes,
                        &settings,
                    ));
                }
            }
        });
    }

    fn external_preview_geometry(&self) -> (u32, u32) {
        let font = self
            .picker
            .as_ref()
            .map(|picker| picker.font_size())
            .unwrap_or_else(|| ratatui_image::FontSize::new(8, 16));
        let (cells_w, cells_h) = if self.preview_area.width > 2 && self.preview_area.height > 2 {
            (
                self.preview_area.width.saturating_sub(2),
                self.preview_area.height.saturating_sub(2),
            )
        } else {
            (80, 24)
        };
        (
            (cells_w as u32 * font.width.max(1) as u32).max(1),
            (cells_h as u32 * font.height.max(1) as u32).max(1),
        )
    }

    fn spawn_external_preview_for_current(&mut self) -> Result<()> {
        let Some(matched) = self.matched_previewer.clone() else {
            return Ok(());
        };
        let Some(path) = self.current_preview_path() else {
            return Ok(());
        };
        let Some(tx) = self.event_tx.clone() else {
            return Ok(());
        };
        let token = self.preview_token.clone().unwrap_or_else(|| {
            let token = CancellationToken::new();
            self.preview_token = Some(token.clone());
            token
        });
        let settings = self.effective_preview_settings();
        let (width_px, height_px) = self.external_preview_geometry();
        let request_id = self.preview_request_id;
        self.preview_loading = Some(PreviewLoading {
            path: path.clone(),
            started_at: Instant::now(),
        });
        self.preview_external_stage = Some(PreviewStage::LoadingInput {
            downloaded: 0,
            total: 0,
        });
        self.preview_external_progress = None;
        self.external_preview_state = None;
        let backend = Arc::clone(&self.backend);
        let rule = matched.rule.clone();
        let external_config = self.config.preview.external.clone();
        tokio::spawn(async move {
            crate::tui::external_preview::execute_external_preview(
                request_id,
                path,
                rule,
                backend,
                external_config,
                settings.max_pixels,
                settings.max_dimension,
                width_px,
                height_px,
                tx,
                token,
            )
            .await;
        });
        Ok(())
    }

    pub fn activate_external_preview_on_focus(&mut self) {
        if self.focus != Focus::Preview {
            return;
        }
        let Some(matched) = self.matched_previewer.clone() else {
            return;
        };
        if !matches!(
            self.external_preview_state,
            Some(ExternalPreviewPaneState::Placeholder)
        ) {
            return;
        }
        if matched.rule.source.is_project_local()
            && !self.previewer_approvals.contains(&matched.rule.fingerprint)
        {
            self.external_preview_state = Some(ExternalPreviewPaneState::Prompt {
                selected_yes: false,
            });
            self.preview_loading = None;
            return;
        }
        if let Err(error) = self.spawn_external_preview_for_current() {
            log::debug!("Failed to start external preview: {}", error);
        }
    }

    pub fn toggle_external_prompt_selection(&mut self) {
        if let Some(ExternalPreviewPaneState::Prompt { selected_yes }) =
            self.external_preview_state.as_mut()
        {
            *selected_yes = !*selected_yes;
        }
    }

    pub async fn approve_external_preview(&mut self) -> Result<()> {
        let Some(matched) = self.matched_previewer.clone() else {
            return Ok(());
        };
        if !matches!(
            self.external_preview_state,
            Some(ExternalPreviewPaneState::Prompt { .. })
        ) {
            return Ok(());
        }
        self.previewer_approvals.insert(matched.rule.fingerprint);
        self.external_preview_state = None;
        self.spawn_external_preview_for_current()?;
        Ok(())
    }

    pub async fn decline_external_preview(&mut self) -> Result<()> {
        if !matches!(
            self.external_preview_state,
            Some(ExternalPreviewPaneState::Prompt { .. })
        ) {
            return Ok(());
        }
        self.external_preview_state = None;
        self.matched_previewer = None;
        self.project_preview_badge = false;
        self.fallback_to_builtin_preview().await?;
        Ok(())
    }

    pub fn apply_preview_stage_event(
        &mut self,
        request_id: u64,
        path: PathBuf,
        stage: PreviewStage,
    ) {
        if request_id != self.preview_request_id {
            return;
        }
        if self.current_preview_path().as_ref() != Some(&path) {
            return;
        }
        if let PreviewStage::LoadingInput { downloaded, total } = &stage {
            self.preview_external_progress = Some((*downloaded, *total));
        } else {
            self.preview_external_progress = None;
        }
        self.preview_external_stage = Some(stage);
    }

    pub async fn handle_external_preview_failed(
        &mut self,
        request_id: u64,
        path: PathBuf,
        error: String,
    ) {
        if request_id != self.preview_request_id {
            return;
        }
        if self.current_preview_path().as_ref() != Some(&path) {
            return;
        }
        log::debug!("External preview failed for {}: {}", path.display(), error);
        self.external_preview_state = None;
        self.matched_previewer = None;
        self.project_preview_badge = false;
        let _ = self.fallback_to_builtin_preview().await;
    }

    fn sanitize_display_template(template: &str) -> String {
        template
            .chars()
            .map(|ch| match ch {
                '\n' | '\r' | '\t' => ' ',
                ch if ch.is_control() => ' ',
                ch => ch,
            })
            .collect()
    }

    pub fn render_external_preview_view(&mut self, f: &mut ratatui::Frame, inner: Rect) {
        use ratatui::style::Modifier;
        self.external_prompt_yes_rect = None;
        self.external_prompt_no_rect = None;
        if inner.width == 0 || inner.height == 0 {
            return;
        }
        let Some(matched) = self.matched_previewer.clone() else {
            return;
        };
        let state = self
            .external_preview_state
            .clone()
            .unwrap_or(ExternalPreviewPaneState::Placeholder);
        let rule = &matched.rule;
        let match_text = rule.config.match_patterns.join(", ");
        let mut lines: Vec<(String, Style)> = Vec::new();
        let kind = if rule.source.is_project_local() {
            "project-local"
        } else {
            "trusted config"
        };
        lines.push((
            format!("External previewer: {} ({})", rule.config.name, kind),
            Style::default().fg(Color::Cyan),
        ));
        if let Some(user_name) = &matched.overrides_user {
            lines.push((
                format!(
                    "[Notice] Project-local previewer '{}' overrides user config previewer '{}' (match: {})",
                    rule.config.name, user_name, match_text
                ),
                Style::default().fg(Color::Yellow),
            ));
        }
        let output = match rule.config.output {
            crate::core::previewer::PreviewerOutput::Text => match rule.config.text_format {
                crate::core::previewer::PreviewerTextFormat::Plain => "text (plain)",
                crate::core::previewer::PreviewerTextFormat::Ansi => "text (ansi)",
            },
            crate::core::previewer::PreviewerOutput::Image => "image",
        };
        lines.push((format!("  Output : {}", output), Style::default()));
        lines.push((
            format!("  Source : {}", rule.source.label()),
            Style::default(),
        ));
        lines.push((format!("  Match  : {}", match_text), Style::default()));
        lines.push((
            format!(
                "  Command: {}",
                Self::sanitize_display_template(&rule.config.command)
            ),
            Style::default(),
        ));
        let prompt = matches!(state, ExternalPreviewPaneState::Prompt { .. });
        if prompt {
            lines.push((String::new(), Style::default()));
        } else if rule.source.is_project_local() {
            lines.push((
                "This command will not run without confirmation.".to_string(),
                Style::default().fg(Color::Yellow),
            ));
            lines.push((String::new(), Style::default()));
            lines.push((
                "Press Tab to focus Preview and review the request.".to_string(),
                Style::default().fg(Color::Gray),
            ));
        } else {
            lines.push((String::new(), Style::default()));
            lines.push((
                "Press Tab to focus Preview and generate.".to_string(),
                Style::default().fg(Color::Gray),
            ));
        }
        let width = inner.width as usize;
        let mut row = inner.y;
        let bottom = inner.bottom();
        for (text, style) in lines {
            if row >= bottom {
                break;
            }
            let text = if text.starts_with("  Match  : ") {
                crate::tui::ui::truncate_middle_width(&text, width)
            } else {
                crate::tui::ui::truncate_end_width(&text, width)
            };
            f.render_widget(
                Paragraph::new(text).style(style),
                Rect::new(inner.x, row, inner.width, 1),
            );
            row = row.saturating_add(1);
        }
        if !prompt || row >= bottom {
            return;
        }
        let selected_yes = match state {
            ExternalPreviewPaneState::Prompt { selected_yes } => selected_yes,
            _ => false,
        };
        let prompt_label = "Run this command for this session?";
        let yes_label = "[ Yes ]";
        let no_label = "[ No ]";
        let prompt_text = crate::tui::ui::truncate_end_width(prompt_label, width);
        f.render_widget(
            Paragraph::new(prompt_text.clone()).style(Style::default().fg(Color::White)),
            Rect::new(inner.x, row, inner.width, 1),
        );
        let gap = 2usize;
        let total_buttons = yes_label.width() + gap + no_label.width();
        let same_line_x = inner
            .x
            .saturating_add((prompt_text.width() + gap).min(inner.width as usize) as u16);
        let same_line_fits = inner.right().saturating_sub(same_line_x) as usize >= total_buttons;
        let (button_row, yes_x) = if same_line_fits {
            (row, same_line_x)
        } else {
            let next_row = row.saturating_add(1);
            if next_row >= bottom || inner.width as usize <= total_buttons + 1 {
                return;
            }
            (next_row, inner.x.saturating_add(1))
        };
        let yes_rect = Rect::new(yes_x, button_row, yes_label.width() as u16, 1);
        let no_x = yes_rect.right().saturating_add(gap as u16);
        let no_rect = Rect::new(no_x, button_row, no_label.width() as u16, 1);
        let yes_style = if selected_yes {
            Style::default()
                .fg(Color::White)
                .bg(Color::Blue)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(Color::Cyan)
        };
        let no_style = if !selected_yes {
            Style::default()
                .fg(Color::White)
                .bg(Color::Blue)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(Color::Cyan)
        };
        f.render_widget(Paragraph::new(yes_label).style(yes_style), yes_rect);
        f.render_widget(Paragraph::new(no_label).style(no_style), no_rect);
        self.external_prompt_yes_rect = Some(yes_rect);
        self.external_prompt_no_rect = Some(no_rect);
    }

    pub async fn update_preview(&mut self) -> Result<()> {
        self.update_preview_inner(false).await
    }

    pub async fn fallback_to_builtin_preview(&mut self) -> Result<()> {
        self.update_preview_inner(true).await
    }

    async fn update_preview_inner(&mut self, skip_external: bool) -> Result<()> {
        // Directory refreshes can complete while the user has re-attached to a
        // terminal from Tasks; do not detach or replace that active terminal.
        if self.active_terminal.is_some() && self.focus == Focus::Terminal {
            return Ok(());
        }
        // Cancel existing preview and prefetch work.
        if let Some(token) = self.preview_token.take() {
            token.cancel();
        }
        if let Some(token) = self.preview_prefetch_token.take() {
            token.cancel();
        }
        self.preview_request_id = self.preview_request_id.wrapping_add(1);
        let request_id = self.preview_request_id;
        if let Some(service) = &self.preview_service {
            service.begin_selection(request_id);
        }
        self.preview_image = None;
        self.preview_render_key = None;
        self.preview_pending_key = None;
        self.original_image = None;
        self.clear_preview_lines();
        self.preview_scroll = 0;
        self.preview_loading = None;
        self.matched_previewer = None;
        self.external_preview_state = None;
        self.project_preview_badge = false;
        self.preview_external_stage = None;
        self.preview_external_progress = None;
        self.external_prompt_yes_rect = None;
        self.external_prompt_no_rect = None;

        if self.view_mode == ViewMode::Tasks {
            self.active_terminal = None;
            self.preview_content.clear();
            return Ok(());
        }

        let path = match self.current_preview_path() {
            Some(p) => p,
            None => {
                self.preview_content = if self.view_mode == ViewMode::Search {
                    "No matches.\n\nPress s in Explorer to start a search, or Esc to go back."
                        .to_string()
                } else {
                    String::new()
                };
                self.active_terminal = None;
                return Ok(());
            }
        };

        let terminal_key = TerminalKey::new(self.backend_instance_id, path.clone());
        if self.terminals.contains_key(&terminal_key) {
            self.active_terminal = Some(terminal_key);
            self.preview_content = format!("Terminal active for: {}", path.display());
            return Ok(());
        }
        self.active_terminal = None;

        if self.is_image_file(&path) && !self.protocol_challenge_done {
            self.maybe_start_protocol_challenge();
        }

        self.preview_loading = Some(PreviewLoading {
            path: path.clone(),
            started_at: Instant::now(),
        });

        let token = CancellationToken::new();
        self.preview_token = Some(token.clone());
        let settings = self.effective_preview_settings();
        let delay_ms = settings.delay_ms;

        let tx = match &self.event_tx {
            Some(tx) => tx.clone(),
            None => {
                self.preview_loading = None;
                return Ok(());
            }
        };

        let backend = Arc::clone(&self.backend);
        let scope = self.backend.scope_id_for_path(&path);
        let ssh_max_download = if self.ssh_connection.is_some() {
            Some(self.config.storage.ssh.max_preview_download_bytes)
        } else {
            None
        };
        let config = self.config.clone();
        let service = self.preview_service.clone();
        // Explorer entries already carry metadata from directory listing;
        // reuse it instead of issuing another stat/remote API call.
        let known_meta = if self.view_mode == ViewMode::Explorer {
            let selected = self.table_state.selected().unwrap_or(0);
            self.entries
                .get(selected)
                .filter(|entry| entry.path == path)
                .cloned()
        } else {
            None
        };

        let is_parent = self.config.show_dotdot
            && self
                .current_dir
                .parent()
                .map(|p| p == path)
                .unwrap_or(false);
        let is_current = self.config.show_current && path == self.current_dir;

        if !skip_external
            && !is_parent
            && !is_current
            && !known_meta.as_ref().map(|meta| meta.is_dir).unwrap_or(false)
        {
            if let Some(matched) = self.previewer_registry.match_for(&path, backend.kind()) {
                let project_local = matched.rule.source.is_project_local();
                self.matched_previewer = Some(matched.clone());
                self.project_preview_badge = project_local;
                let should_run = self.focus == Focus::Preview
                    || self
                        .previewer_registry
                        .should_auto_run(&matched, backend.kind());
                if !should_run {
                    self.external_preview_state = Some(ExternalPreviewPaneState::Placeholder);
                    self.preview_loading = None;
                    self.preview_content.clear();
                    return Ok(());
                }
                if project_local && !self.previewer_approvals.contains(&matched.rule.fingerprint) {
                    self.external_preview_state = Some(ExternalPreviewPaneState::Prompt {
                        selected_yes: false,
                    });
                    self.preview_loading = None;
                    self.preview_content.clear();
                    return Ok(());
                }
                let (width_px, height_px) = self.external_preview_geometry();
                self.preview_loading = Some(PreviewLoading {
                    path: path.clone(),
                    started_at: Instant::now(),
                });
                self.preview_external_stage = Some(PreviewStage::LoadingInput {
                    downloaded: 0,
                    total: known_meta.as_ref().map(|meta| meta.size).unwrap_or(0),
                });
                self.external_preview_state = None;
                let backend_for_job = Arc::clone(&backend);
                let rule = matched.rule.clone();
                let external_config = self.config.preview.external.clone();
                let tx_for_job = tx.clone();
                let token_for_job = token.clone();
                let path_for_job = path.clone();
                let max_pixels = settings.max_pixels;
                let max_dimension = settings.max_dimension;
                tokio::spawn(async move {
                    crate::tui::external_preview::execute_external_preview(
                        request_id,
                        path_for_job,
                        rule,
                        backend_for_job,
                        external_config,
                        max_pixels,
                        max_dimension,
                        width_px,
                        height_px,
                        tx_for_job,
                        token_for_job,
                    )
                    .await;
                });
                return Ok(());
            }
        }

        tokio::spawn(async move {
            use crate::tui::events::{BackendEvent, PreviewData, TuiEvent};

            if delay_ms > 0 {
                tokio::time::sleep(Duration::from_millis(delay_ms)).await;
            }
            if token.is_cancelled() {
                return;
            }

            let data = if is_parent {
                PreviewData::Text(format!("Parent Directory: {}", path.display()))
            } else if is_current {
                PreviewData::Text(format!("Current Directory: {}", path.display()))
            } else {
                let meta_result = match known_meta {
                    Some(meta) => Ok(meta),
                    None => backend.get_metadata(&path).await,
                };
                match meta_result {
                    Ok(meta) if meta.is_dir => match backend.list_directory(&path).await {
                        Ok(entries) => PreviewData::Directory(entries),
                        Err(e) => PreviewData::Text(format!("Failed to list directory: {}", e)),
                    },
                    Ok(meta) => {
                        if crate::core::image_format::is_image_preview(&path) {
                            if let Some(limit) =
                                ssh_max_download.filter(|limit| *limit > 0 && meta.size > *limit)
                            {
                                PreviewData::Text(format!(
                                    "File too large for remote preview ({} > {:.1}MB)",
                                    meta.size,
                                    limit as f64 / 1_048_576.0
                                ))
                            } else {
                                match backend.read_file(&path).await {
                                    Ok(raw_data) => {
                                        if token.is_cancelled() {
                                            return;
                                        }
                                        let image_format =
                                            crate::core::image_format::image_format_for_path(&path);
                                        if let Some(service) = service {
                                            let cache_key = ImageCacheKey::new_scoped(
                                                scope.clone(),
                                                path.clone(),
                                                meta.size,
                                                meta.modified,
                                            );
                                            let req = build_decode_request(
                                                request_id,
                                                DecodeKind::Active,
                                                path,
                                                cache_key,
                                                raw_data,
                                                &settings,
                                            );
                                            service.request_decode(req).await;
                                            return;
                                        }
                                        match crate::tui::preview_service::decode_image_bytes_with_format(
                                            &raw_data,
                                            settings.max_pixels,
                                            settings.max_dimension,
                                            image_format,
                                        ) {
                                            Ok(img) => PreviewData::Image(img),
                                            Err(e) => PreviewData::Text(e),
                                        }
                                    }
                                    Err(_) => {
                                        PreviewData::Text("Failed to read image file".to_string())
                                    }
                                }
                            }
                        } else if crate::core::archive::is_archive_preview(&path) {
                            match crate::core::archive::list_archive_contents_cancellable(
                                backend.as_ref(),
                                &path,
                                meta.size,
                                &token,
                            )
                            .await
                            {
                                Ok(content) => PreviewData::Text(content),
                                Err(e) => {
                                    PreviewData::Text(format!("Failed to preview archive: {}", e))
                                }
                            }
                        } else if meta.size < config.effective_preview_max_size() {
                            if let Ok(raw_data) = backend.read_file(&path).await {
                                if let Ok(text) = String::from_utf8(raw_data.clone()) {
                                    PreviewData::Text(text)
                                } else {
                                    PreviewData::Binary(raw_data)
                                }
                            } else {
                                PreviewData::Text("Failed to read file".to_string())
                            }
                        } else {
                            PreviewData::Text(format!(
                                "File too large (>{:.1}MB)",
                                config.effective_preview_max_size() as f64 / 1_048_576.0
                            ))
                        }
                    }
                    Err(e) => PreviewData::Text(format!("Failed to get metadata: {}", e)),
                }
            };

            if !token.is_cancelled() {
                let _ = tx
                    .send(TuiEvent::Backend(BackendEvent::PreviewLoaded {
                        request_id,
                        path,
                        data,
                    }))
                    .await;
            }
        });

        Ok(())
    }

    pub fn move_selection(&mut self, mut delta: i32) -> bool {
        if self.config.reverse_scroll {
            delta = -delta;
        }
        if (self.focus == Focus::Preview || self.focus == Focus::Terminal)
            && self.original_image.is_none()
        {
            let old = self.preview_scroll;
            if delta > 0 {
                self.preview_scroll = self.preview_scroll.saturating_add(delta as u16);
            } else {
                self.preview_scroll = self
                    .preview_scroll
                    .saturating_sub(delta.unsigned_abs() as u16);
            }
            return self.preview_scroll != old;
        }
        if self.focus == Focus::Preview && self.original_image.is_some() {
            let (_, step_y) = self.preview_pan_step();
            let old = self.preview_pan.1;
            self.preview_pan.1 += delta * step_y;
            self.clamp_preview_pan();
            return self.preview_pan.1 != old;
        }
        self.move_list_selection_raw(delta)
    }

    /// Move the list selection in the current view regardless of which pane
    /// currently has keyboard focus (used for hover-wheel scrolling).
    pub fn move_list_selection(&mut self, mut delta: i32) -> bool {
        if self.config.reverse_scroll {
            delta = -delta;
        }
        self.move_list_selection_raw(delta)
    }

    /// Move the duplicate group selection for hover-wheel scrolling without
    /// changing keyboard focus.
    pub fn move_duplicate_group_selection(&mut self, mut delta: i32) -> bool {
        if self.config.reverse_scroll {
            delta = -delta;
        }
        let max = self.duplicate_group_indices().len();
        if max == 0 {
            return false;
        }
        let current = self.list_state.selected().unwrap_or(0).min(max - 1);
        let next = if delta > 0 {
            current.saturating_add(delta as usize).min(max - 1)
        } else {
            current.saturating_sub(delta.unsigned_abs() as usize)
        };
        if next == current {
            return false;
        }
        self.list_state.select(Some(next));
        self.path_list_state.select(Some(0));
        true
    }

    /// Move the duplicate path selection for hover-wheel scrolling without
    /// changing keyboard focus.
    pub fn move_duplicate_path_selection(&mut self, mut delta: i32) -> bool {
        if self.config.reverse_scroll {
            delta = -delta;
        }
        let paths_len = self
            .selected_duplicate_group()
            .map(|group| group.entries.len())
            .unwrap_or(0);
        if paths_len == 0 {
            return false;
        }
        let current = self
            .path_list_state
            .selected()
            .unwrap_or(0)
            .min(paths_len - 1);
        let next = if delta > 0 {
            current.saturating_add(delta as usize).min(paths_len - 1)
        } else {
            current.saturating_sub(delta.unsigned_abs() as usize)
        };
        if next == current {
            return false;
        }
        self.path_list_state.select(Some(next));
        true
    }

    fn move_list_selection_raw(&mut self, delta: i32) -> bool {
        let (current, max): (usize, usize) = match self.view_mode {
            ViewMode::Explorer => {
                if self.action_menu_open {
                    (
                        self.action_menu_state.selected().unwrap_or(0),
                        self.config.actions.len(),
                    )
                } else if self.focus == Focus::Explorer {
                    (self.table_state.selected().unwrap_or(0), self.entries.len())
                } else {
                    (0, 0)
                }
            }
            ViewMode::Duplicates => {
                if self.focus == Focus::DuplicateGroups {
                    (
                        self.list_state.selected().unwrap_or(0),
                        self.duplicate_group_indices().len(),
                    )
                } else if self.focus == Focus::DuplicatePaths {
                    let paths_len = self
                        .selected_duplicate_group()
                        .map(|group| group.entries.len())
                        .unwrap_or(0);
                    (self.path_list_state.selected().unwrap_or(0), paths_len)
                } else {
                    (0, 0)
                }
            }
            ViewMode::Search => (
                self.list_state.selected().unwrap_or(0),
                self.search_results.len(),
            ),
            ViewMode::Tasks => (
                self.list_state.selected().unwrap_or(0),
                self.task_manager.tasks().len(),
            ),
        };
        if max == 0 {
            return false;
        }
        let next = if delta > 0 {
            (current + delta as usize).min(max.saturating_sub(1))
        } else {
            current.saturating_sub(delta.unsigned_abs() as usize)
        };
        if next == current {
            return false;
        }
        match self.view_mode {
            ViewMode::Explorer => {
                if self.action_menu_open {
                    self.action_menu_state.select(Some(next));
                } else if self.focus == Focus::Explorer {
                    self.table_state.select(Some(next));
                }
            }
            ViewMode::Duplicates => {
                if self.focus == Focus::DuplicateGroups {
                    self.list_state.select(Some(next));
                    self.path_list_state.select(Some(0));
                } else if self.focus == Focus::DuplicatePaths {
                    self.path_list_state.select(Some(next));
                }
            }
            ViewMode::Search => self.list_state.select(Some(next)),
            ViewMode::Tasks => {
                let old_id = self.selected_task_id;
                self.list_state.select(Some(next));
                let id = self
                    .task_manager
                    .tasks()
                    .iter()
                    .rev()
                    .nth(next)
                    .map(|t| t.id);
                self.selected_task_id = id;
                if old_id != id {
                    self.task_details_scroll = 0;
                }
            }
        }
        true
    }

    pub fn move_preview_horizontal(&mut self, mut delta: i32) {
        if self.config.reverse_scroll {
            delta = -delta;
        }
        if self.focus == Focus::Preview && self.original_image.is_some() {
            let (step_x, _) = self.preview_pan_step();
            self.preview_pan.0 += delta * step_x;
            self.clamp_preview_pan();
        }
    }

    fn preview_inner_size(&self) -> (f32, f32) {
        let width = self.preview_area.width.saturating_sub(2);
        let height = self.preview_area.height.saturating_sub(2);
        if width == 0 || height == 0 {
            (58.0, 18.0)
        } else {
            (width as f32, height as f32)
        }
    }

    fn preview_pan_step(&self) -> (i32, i32) {
        let (inner_w, inner_h) = self.preview_inner_size();
        let step_x = ((inner_w * 0.1).round() as i32).max(1);
        let step_y = ((inner_h * 0.1).round() as i32).max(1);
        (step_x, step_y)
    }

    pub fn preview_pan_bounds(&self) -> (i32, i32) {
        let Some(image) = self.original_image.as_ref() else {
            return (0, 0);
        };
        let Some(picker) = self.picker.as_ref() else {
            return (0, 0);
        };
        let font = picker.font_size();
        let fw = font.width.max(1) as f32;
        let fh = font.height.max(1) as f32;
        let (iw, ih) = (image.base().width() as f32, image.base().height() as f32);
        let (inner_w, inner_h) = self.preview_inner_size();
        let native_w = (iw / fw).max(1.0);
        let native_h = (ih / fh).max(1.0);
        let (base_w, base_h) = match self.image_scale_mode {
            ImageScaleMode::FitAll => {
                let scale = (inner_w / native_w).min(inner_h / native_h);
                (native_w * scale, native_h * scale)
            }
            ImageScaleMode::FitWidth => {
                let scale = inner_w / native_w;
                (inner_w, native_h * scale)
            }
            ImageScaleMode::FitHeight => {
                let scale = inner_h / native_h;
                (native_w * scale, inner_h)
            }
            ImageScaleMode::ActualSize => (native_w, native_h),
        };
        let zoom = self.preview_zoom.max(1.0);
        let display_w = (base_w * zoom).max(1.0);
        let display_h = (base_h * zoom).max(1.0);
        let free_x = (display_w - inner_w).max(0.0);
        let free_y = (display_h - inner_h).max(0.0);
        ((free_x / 2.0).ceil() as i32, (free_y / 2.0).ceil() as i32)
    }

    fn clamp_preview_pan(&mut self) {
        let (max_x, max_y) = self.preview_pan_bounds();
        self.preview_pan.0 = self.preview_pan.0.clamp(-max_x, max_x);
        self.preview_pan.1 = self.preview_pan.1.clamp(-max_y, max_y);
    }

    pub fn zoom_preview(&mut self, delta: f32) {
        if self.focus == Focus::Preview && self.original_image.is_some() {
            self.preview_zoom = (self.preview_zoom + delta).clamp(1.0, 10.0);
            self.clamp_preview_pan();
        }
    }

    pub fn cycle_image_scale_mode(&mut self) {
        self.image_scale_mode = match self.image_scale_mode {
            ImageScaleMode::FitAll => ImageScaleMode::FitWidth,
            ImageScaleMode::FitWidth => ImageScaleMode::FitHeight,
            ImageScaleMode::FitHeight => ImageScaleMode::ActualSize,
            ImageScaleMode::ActualSize => ImageScaleMode::FitAll,
        };
        self.preview_zoom = 1.0;
        self.preview_pan = (0, 0);
    }

    pub fn cycle_image_background(&mut self) {
        self.image_background = match self.image_background {
            ImageBackground::None => ImageBackground::Gray,
            ImageBackground::Gray => ImageBackground::Checkerboard,
            ImageBackground::Checkerboard => ImageBackground::None,
        };
    }

    async fn select_at(&mut self, y: u16) -> bool {
        let list_area = if self.ui_layout.list.width > 0 {
            self.ui_layout.list
        } else {
            self.explorer_area
        };
        if let Some(index) = crate::tui::ui::list_row_at(
            list_area,
            self.table_state.offset(),
            self.entries.len(),
            true,
            y,
        ) {
            if self.table_state.selected() != Some(index) {
                self.table_state.select(Some(index));
                let _ = self.update_preview().await;
            }
            return true;
        }
        false
    }

    pub fn scroll_preview_by(&mut self, mut delta: i32) {
        if self.config.reverse_scroll {
            delta = -delta;
        }
        if self.original_image.is_some() {
            let (_, step_y) = self.preview_pan_step();
            self.preview_pan.1 += delta * step_y;
            self.clamp_preview_pan();
        } else if delta > 0 {
            self.preview_scroll = self.preview_scroll.saturating_add(delta as u16);
        } else {
            self.preview_scroll = self
                .preview_scroll
                .saturating_sub(delta.unsigned_abs() as u16);
        }
    }

    pub fn shell_open_available(&self) -> bool {
        self.backend.capabilities().shell
            && matches!(self.backend.kind(), BackendKind::Local | BackendKind::Ssh)
    }

    fn is_current_dir_entry_path(&self, path: &Path) -> bool {
        self.config.show_current && path == self.current_dir.as_path()
    }

    fn shell_unavailable_message(&self) -> String {
        format!("Shell is not available on {}", self.backend.kind().label())
    }

    fn preview_target_is_shell_openable(&self, path: &Path) -> bool {
        self.is_current_dir_entry_path(path) && self.shell_open_available()
    }

    fn preview_target_is_regular_editable(&self, path: &Path) -> bool {
        if matches!(
            path.file_name().and_then(|n| n.to_str()),
            Some(".") | Some("..")
        ) {
            return false;
        }
        if self.is_image_file(path) || self.is_archive_file(path) {
            return false;
        }
        let is_dir = self
            .entries
            .iter()
            .find(|entry| entry.path == path)
            .map(|entry| entry.is_dir)
            .unwrap_or_else(|| {
                if self.ssh_connection.is_some() {
                    path == self.current_dir.as_path()
                } else {
                    std::fs::metadata(path).map(|m| m.is_dir()).unwrap_or(false)
                }
            });
        !is_dir
    }

    pub fn handle_preview_pane_left_click(&mut self, mouse: MouseEvent) -> Result<()> {
        let (x, y) = (mouse.column, mouse.row);
        let now = Instant::now();
        let was_preview_focus = self.focus == Focus::Preview;
        self.focus = Focus::Preview;
        self.menu_position = None;
        if !was_preview_focus {
            // Switching focus from Files/Explorer must not arm the double-click.
            self.preview_last_click = None;
            return Ok(());
        }
        let Some(path) = self.current_preview_path() else {
            self.preview_last_click = None;
            return Ok(());
        };
        let shell_openable = self.preview_target_is_shell_openable(&path);
        let can_edit = self.config.preview.double_click_to_edit
            && self.preview_pane_mode() == PreviewPaneMode::Preview
            && (shell_openable
                || (!self.is_image_preview_active()
                    && self.preview_target_is_regular_editable(&path)));
        if !can_edit {
            self.preview_last_click = None;
            return Ok(());
        }
        let is_double = self
            .preview_last_click
            .as_ref()
            .map(|(last_time, last_x, last_y, last_path)| {
                last_path == &path
                    && now.duration_since(*last_time) <= Duration::from_millis(500)
                    && *last_x == x
                    && *last_y == y
            })
            .unwrap_or(false);
        if is_double {
            self.preview_last_click = None;
            self.open_in_editor_for_path(&path)?;
        } else {
            self.preview_last_click = Some((now, x, y, path));
        }
        Ok(())
    }

    pub async fn handle_mouse_event(&mut self, mouse: MouseEvent) -> Result<()> {
        let (x, y) = (mouse.column, mouse.row);
        if let MouseEventKind::Down(MouseButton::Left) = mouse.kind {
            if matches!(
                self.external_preview_state,
                Some(ExternalPreviewPaneState::Prompt { .. })
            ) {
                if self
                    .external_prompt_yes_rect
                    .map(|rect| rect_contains(rect, x, y))
                    .unwrap_or(false)
                {
                    self.approve_external_preview().await?;
                } else if self
                    .external_prompt_no_rect
                    .map(|rect| rect_contains(rect, x, y))
                    .unwrap_or(false)
                {
                    self.decline_external_preview().await?;
                }
                return Ok(());
            }
        }
        match mouse.kind {
            MouseEventKind::Down(MouseButton::Left) => {
                if self.view_mode == ViewMode::Explorer {
                    for (idx, col_rect) in self.ui_layout.explorer_header_columns.iter().enumerate()
                    {
                        if rect_contains(*col_rect, x, y) {
                            self.set_sort_column(idx);
                            return Ok(());
                        }
                    }
                }
                let explorer_rect = if self.ui_layout.list.width > 0 {
                    self.ui_layout.list
                } else {
                    self.explorer_area
                };
                let preview_rect = if self.ui_layout.preview.unwrap_or_default().width > 0 {
                    self.ui_layout.preview.unwrap()
                } else {
                    self.preview_area
                };
                if rect_contains(explorer_rect, x, y) {
                    if self.focus == Focus::Preview {
                        self.cancel_external_preview_if_loading();
                    }
                    self.focus = Focus::Explorer;
                    self.menu_position = None;
                    if self.select_at(y).await {
                        let now = std::time::Instant::now();
                        if let Some((last_time, last_x, last_y)) = self.last_click {
                            if now.duration_since(last_time).as_millis() < 500
                                && x == last_x
                                && y == last_y
                                && self.view_mode == ViewMode::Explorer
                            {
                                let selected = self.table_state.selected().unwrap_or(0);
                                if let Some(entry) = self.entries.get(selected).cloned() {
                                    if entry.is_dir {
                                        let previous_dir = self.current_dir.clone();
                                        self.begin_directory_load_with_presentation(
                                            entry.path,
                                            DirectoryLoadMode::Navigate,
                                            None,
                                            previous_dir,
                                            true,
                                        )
                                        .await?;
                                    }
                                }
                            }
                        }
                        self.last_click = Some((now, x, y));
                    }
                } else if rect_contains(preview_rect, x, y) {
                    let was_preview_focus = self.focus == Focus::Preview;
                    self.handle_preview_pane_left_click(mouse)?;
                    if !was_preview_focus && self.focus == Focus::Preview {
                        self.activate_external_preview_on_focus();
                    }
                }
            }
            MouseEventKind::Down(MouseButton::Right) => {
                let explorer_rect = if self.ui_layout.list.width > 0 {
                    self.ui_layout.list
                } else {
                    self.explorer_area
                };
                if rect_contains(explorer_rect, x, y) {
                    self.open_action_menu_at(x, y).await;
                }
            }
            MouseEventKind::ScrollUp | MouseEventKind::ScrollDown => {
                let preview_rect = if self.ui_layout.preview.unwrap_or_default().width > 0 {
                    self.ui_layout.preview.unwrap()
                } else {
                    self.preview_area
                };
                let over_preview = rect_contains(preview_rect, x, y);
                if self.focus == Focus::Preview || over_preview {
                    let preview_delta = if matches!(mouse.kind, MouseEventKind::ScrollUp) {
                        -3
                    } else {
                        3
                    };
                    self.scroll_preview_by(preview_delta);
                } else {
                    let delta = if matches!(mouse.kind, MouseEventKind::ScrollUp) {
                        -crate::tui::ui::LIST_WHEEL_STEP
                    } else {
                        crate::tui::ui::LIST_WHEEL_STEP
                    };
                    if self.move_selection(delta) {
                        let _ = self.update_preview().await;
                    }
                }
            }
            _ => {}
        }
        Ok(())
    }

    pub fn cancel_external_preview_if_loading(&mut self) {
        let has_prompt = matches!(
            self.external_preview_state,
            Some(ExternalPreviewPaneState::Prompt { .. })
        );
        if self.matched_previewer.is_none()
            || (self.preview_external_stage.is_none() && !has_prompt)
        {
            return;
        }
        if let Some(token) = self.preview_token.take() {
            token.cancel();
        }
        self.preview_loading = None;
        self.preview_external_stage = None;
        self.preview_external_progress = None;
        self.preview_content.clear();
        self.clear_preview_lines();
        self.external_prompt_yes_rect = None;
        self.external_prompt_no_rect = None;
        if self.matched_previewer.is_some() {
            // Leaving Preview discards an unconfirmed request and cancels an
            // in-flight job; returning to Preview offers it again.
            self.external_preview_state = Some(ExternalPreviewPaneState::Placeholder);
        }
    }

    pub fn toggle_focus(&mut self) {
        let previous_focus = self.focus;
        let next_focus = match (self.view_mode, self.focus) {
            (ViewMode::Explorer, Focus::Explorer) => {
                let selected = self.table_state.selected().unwrap_or(0);
                if let Some(entry) = self.entries.get(selected) {
                    let key = TerminalKey::new(self.backend_instance_id, entry.path.clone());
                    if self.terminals.contains_key(&key) {
                        self.active_terminal = Some(key);
                        Focus::Terminal
                    } else {
                        Focus::Preview
                    }
                } else {
                    Focus::Preview
                }
            }
            (ViewMode::Explorer, Focus::Preview) | (ViewMode::Explorer, Focus::Terminal) => {
                Focus::Explorer
            }
            (ViewMode::Search | ViewMode::Tasks, Focus::Explorer) => Focus::Preview,
            (ViewMode::Search | ViewMode::Tasks, Focus::Preview) => Focus::Explorer,
            (ViewMode::Duplicates, Focus::DuplicateGroups) => Focus::DuplicatePaths,
            (ViewMode::Duplicates, Focus::DuplicatePaths) => Focus::Preview,
            (ViewMode::Duplicates, Focus::Preview) => Focus::DuplicateGroups,
            (_, f) => f,
        };
        if previous_focus == Focus::Preview && next_focus != Focus::Preview {
            self.cancel_external_preview_if_loading();
        }
        self.focus = next_focus;
    }

    pub fn toggle_guide_overlay(&mut self) {
        self.show_guide_overlay = !self.show_guide_overlay;
    }

    pub fn is_image_file(&self, path: &Path) -> bool {
        crate::core::image_format::is_image_preview(path)
    }

    pub fn is_archive_file(&self, path: &Path) -> bool {
        crate::core::archive::is_archive_preview(path)
    }

    pub async fn next_image(&mut self) -> Result<()> {
        if self.view_mode == ViewMode::Search {
            if self.search_results.is_empty() {
                self.slideshow_active = false;
                return Ok(());
            }
            let current = self
                .list_state
                .selected()
                .unwrap_or(0)
                .min(self.search_results.len() - 1);
            let len = self.search_results.len();
            for i in 1..len {
                let idx = (current + i) % len;
                if self.is_image_file(&self.search_results[idx]) {
                    self.list_state.select(Some(idx));
                    self.update_preview().await?;
                    self.last_slideshow_tick = Instant::now();
                    return Ok(());
                }
            }
            let is_current_image = self
                .search_results
                .get(current)
                .map(|p| self.is_image_file(p))
                .unwrap_or(false);
            if is_current_image {
                self.last_slideshow_tick = Instant::now();
            } else {
                self.slideshow_active = false;
            }
            return Ok(());
        }
        if self.entries.is_empty() {
            self.slideshow_active = false;
            return Ok(());
        }
        let current = self.table_state.selected().unwrap_or(0);
        let len = self.entries.len();

        for i in 1..len {
            let idx = (current + i) % len;
            if let Some(entry) = self.entries.get(idx) {
                if !entry.is_dir && self.is_image_file(&entry.path) {
                    self.table_state.select(Some(idx));
                    self.update_preview().await?;
                    self.last_slideshow_tick = Instant::now();
                    return Ok(());
                }
            }
        }
        // If we're here, no OTHER image was found.
        // If the current one is an image, just stay and update tick.
        // Otherwise, stop slideshow.
        let is_current_image = self
            .entries
            .get(current)
            .map(|e| !e.is_dir && self.is_image_file(&e.path))
            .unwrap_or(false);
        if is_current_image {
            self.last_slideshow_tick = Instant::now();
        } else {
            self.slideshow_active = false;
        }
        Ok(())
    }

    pub async fn prev_image(&mut self) -> Result<()> {
        if self.view_mode == ViewMode::Search {
            if self.search_results.is_empty() {
                self.slideshow_active = false;
                return Ok(());
            }
            let current = self
                .list_state
                .selected()
                .unwrap_or(0)
                .min(self.search_results.len() - 1);
            let len = self.search_results.len();
            for i in 1..len {
                let idx = (current + len - i) % len;
                if self.is_image_file(&self.search_results[idx]) {
                    self.list_state.select(Some(idx));
                    self.update_preview().await?;
                    self.last_slideshow_tick = Instant::now();
                    return Ok(());
                }
            }
            let is_current_image = self
                .search_results
                .get(current)
                .map(|p| self.is_image_file(p))
                .unwrap_or(false);
            if is_current_image {
                self.last_slideshow_tick = Instant::now();
            } else {
                self.slideshow_active = false;
            }
            return Ok(());
        }
        if self.entries.is_empty() {
            self.slideshow_active = false;
            return Ok(());
        }
        let current = self.table_state.selected().unwrap_or(0);
        let len = self.entries.len();

        for i in 1..len {
            let idx = (current + len - i) % len;
            if let Some(entry) = self.entries.get(idx) {
                if !entry.is_dir && self.is_image_file(&entry.path) {
                    self.table_state.select(Some(idx));
                    self.update_preview().await?;
                    self.last_slideshow_tick = Instant::now();
                    return Ok(());
                }
            }
        }
        let is_current_image = self
            .entries
            .get(current)
            .map(|e| !e.is_dir && self.is_image_file(&e.path))
            .unwrap_or(false);
        if is_current_image {
            self.last_slideshow_tick = Instant::now();
        } else {
            self.slideshow_active = false;
        }
        Ok(())
    }

    pub fn toggle_slideshow(&mut self) {
        self.slideshow_active = !self.slideshow_active;
        self.last_slideshow_tick = Instant::now();
    }

    pub async fn go_to_parent(&mut self) -> Result<()> {
        if let Some(parent) = self.current_dir.parent() {
            // Avoid std::fs::canonicalize here: cloud backends use virtual
            // paths that do not exist on the local filesystem.
            let target = parent.to_path_buf();
            let previous_dir = self.current_dir.clone();
            self.begin_directory_load_with_presentation(
                target,
                DirectoryLoadMode::Navigate,
                None,
                previous_dir,
                true,
            )
            .await?;
        }
        Ok(())
    }

    pub fn duplicate_group_indices(&self) -> Vec<usize> {
        let needle = self.duplicate_group_filter.trim().to_lowercase();
        let mut indices: Vec<usize> = self
            .duplicates
            .iter()
            .enumerate()
            .filter(|(_, group)| {
                if needle.is_empty() {
                    return true;
                }
                group.hash.value.to_lowercase().contains(&needle)
                    || group.entries.iter().any(|entry| {
                        entry
                            .file
                            .path
                            .to_string_lossy()
                            .to_lowercase()
                            .contains(&needle)
                            || entry
                                .display_name
                                .as_deref()
                                .is_some_and(|name| name.to_lowercase().contains(&needle))
                    })
            })
            .map(|(index, _)| index)
            .collect();
        indices.sort_by(|a, b| {
            let group_a = &self.duplicates[*a];
            let group_b = &self.duplicates[*b];
            let primary = match self.duplicate_sort_by {
                DuplicateSortBy::Count => group_a.entries.len().cmp(&group_b.entries.len()),
                DuplicateSortBy::ReclaimableSize => group_a
                    .reclaimable_bytes()
                    .cmp(&group_b.reclaimable_bytes()),
                DuplicateSortBy::Hash => group_a.hash.value.cmp(&group_b.hash.value),
            };
            let primary = if self.duplicate_sort_direction == SortDirection::Descending {
                primary.reverse()
            } else {
                primary
            };
            primary.then_with(|| group_a.hash.value.cmp(&group_b.hash.value))
        });
        indices
    }

    pub fn selected_duplicate_group_index(&self) -> Option<usize> {
        let view = self.duplicate_group_indices();
        let row = self.list_state.selected().unwrap_or(0);
        view.get(row).copied()
    }

    pub fn selected_duplicate_group(&self) -> Option<&DuplicateGroup> {
        let index = self.selected_duplicate_group_index()?;
        self.duplicates.get(index)
    }

    pub fn selected_duplicate_entry(&self) -> Option<&DuplicateEntry> {
        let group = self.selected_duplicate_group()?;
        let index = self.path_list_state.selected().unwrap_or(0);
        group.entries.get(index)
    }

    pub fn duplicate_validation_for_file(&self, file: &FileRef) -> Option<DuplicateValidation> {
        for group in &self.duplicates {
            if let Some(entry) = group.entries.iter().find(|entry| &entry.file == file) {
                return Some(DuplicateValidation::from_group_entry(group, entry));
            }
        }
        None
    }

    pub fn clear_duplicate_marks(&mut self) {
        self.duplicate_marks.clear();
        self.explorer_revision = self.explorer_revision.wrapping_add(1);
    }

    pub fn set_duplicate_sort(&mut self, by: DuplicateSortBy) {
        if self.duplicate_sort_by == by {
            self.duplicate_sort_direction = match self.duplicate_sort_direction {
                SortDirection::Ascending => SortDirection::Descending,
                SortDirection::Descending => SortDirection::Ascending,
            };
        } else {
            self.duplicate_sort_by = by;
            self.duplicate_sort_direction = match by {
                DuplicateSortBy::Count | DuplicateSortBy::ReclaimableSize => {
                    SortDirection::Descending
                }
                DuplicateSortBy::Hash => SortDirection::Ascending,
            };
        }
        self.list_state.select(Some(0));
        self.path_list_state.select(Some(0));
        self.explorer_revision = self.explorer_revision.wrapping_add(1);
    }

    pub fn set_duplicate_group_filter(&mut self, filter: String) {
        if self.duplicate_group_filter == filter {
            return;
        }
        self.duplicate_group_filter = filter;
        self.list_state.select(Some(0));
        self.path_list_state.select(Some(0));
        self.explorer_revision = self.explorer_revision.wrapping_add(1);
    }

    pub fn toggle_mark(&mut self) {
        self.explorer_revision = self.explorer_revision.wrapping_add(1);
        if self.view_mode == ViewMode::Duplicates && self.focus == Focus::DuplicatePaths {
            if let Some(entry) = self.selected_duplicate_entry().cloned() {
                if let Some(group) = self.selected_duplicate_group().cloned() {
                    let validation = DuplicateValidation::from_group_entry(&group, &entry);
                    if self.duplicate_marks.contains_key(&entry.file) {
                        self.duplicate_marks.remove(&entry.file);
                    } else {
                        self.duplicate_marks.insert(entry.file, validation);
                    }
                }
            }
        } else if self.view_mode == ViewMode::Explorer {
            let idx = self.table_state.selected().unwrap_or(0);
            if let Some(entry) = self.entries.get(idx) {
                if self.selected_paths.contains(&entry.path) {
                    self.selected_paths.remove(&entry.path);
                } else {
                    self.selected_paths.insert(entry.path.clone());
                }
            }
        }
    }

    pub fn mark_all_in_group(&mut self) {
        self.explorer_revision = self.explorer_revision.wrapping_add(1);
        if self.view_mode == ViewMode::Duplicates {
            let Some(group) = self.selected_duplicate_group().cloned() else {
                return;
            };
            for entry in &group.entries {
                self.duplicate_marks.insert(
                    entry.file.clone(),
                    DuplicateValidation::from_group_entry(&group, entry),
                );
            }
        }
    }

    pub fn invert_marks_in_group(&mut self) {
        self.explorer_revision = self.explorer_revision.wrapping_add(1);
        if self.view_mode == ViewMode::Duplicates {
            let Some(group) = self.selected_duplicate_group().cloned() else {
                return;
            };
            for entry in &group.entries {
                if self.duplicate_marks.contains_key(&entry.file) {
                    self.duplicate_marks.remove(&entry.file);
                } else {
                    self.duplicate_marks.insert(
                        entry.file.clone(),
                        DuplicateValidation::from_group_entry(&group, entry),
                    );
                }
            }
        }
    }

    pub async fn mark_smart(&mut self, criterion: SmartMarkCriterion) -> Result<()> {
        if self.view_mode != ViewMode::Duplicates {
            return Ok(());
        }
        let (groups, scope_label) = match self.focus {
            Focus::DuplicateGroups => (
                self.duplicates
                    .iter()
                    .map(|group| {
                        group
                            .entries
                            .iter()
                            .map(|entry| entry.file.clone())
                            .collect::<Vec<_>>()
                    })
                    .collect::<Vec<_>>(),
                "all groups",
            ),
            Focus::DuplicatePaths => {
                let Some(group) = self.selected_duplicate_group() else {
                    return Ok(());
                };
                (
                    vec![group
                        .entries
                        .iter()
                        .map(|entry| entry.file.clone())
                        .collect::<Vec<_>>()],
                    "selected group",
                )
            }
            _ => return Ok(()),
        };
        let groups: Vec<Vec<FileRef>> = groups
            .into_iter()
            .filter(|group| group.len() >= 2)
            .collect();
        if groups.is_empty() {
            return Ok(());
        }
        let target_paths: HashSet<FileRef> = groups.iter().flatten().cloned().collect();
        if let Some(task) = self.task_manager.tasks().iter().find(|task| {
            task.status.is_active()
                && matches!(
                    &task.kind,
                    TaskKind::SmartMark { groups: active, .. }
                        if active.iter().flatten().any(|path| target_paths.contains(path))
                )
        }) {
            self.notify(
                NotificationLevel::Error,
                format!("Smart mark task already running (id {})", task.id),
            );
            return Ok(());
        }
        let kind = TaskKind::SmartMark {
            groups: groups.clone(),
            criterion,
        };
        let host = self
            .ssh_connection
            .as_ref()
            .map(|s| format!(" on {}", s.display_destination()))
            .unwrap_or_default();
        let file_count: usize = groups.iter().map(Vec::len).sum();
        let description = format!(
            "Smart mark {} file(s) in {} group(s) [{} / {}]{}",
            file_count,
            groups.len(),
            scope_label,
            criterion.label(),
            host
        );
        self.submit_scan_task(kind, description)
    }

    pub async fn delete_marked(&mut self) -> Result<()> {
        let mut targets: Vec<DeleteTarget> = self
            .duplicate_marks
            .iter()
            .map(|(file, validation)| DeleteTarget {
                file: file.clone(),
                validation: Some(validation.clone()),
            })
            .collect();
        if self.view_mode == ViewMode::Explorer {
            targets.extend(
                self.selected_paths
                    .iter()
                    .cloned()
                    .map(|path| DeleteTarget {
                        file: FileRef::from_backend(
                            self.backend_instance_id,
                            self.backend.as_ref(),
                            path,
                        ),
                        validation: None,
                    }),
            );
        }
        targets.sort_by(|a, b| {
            a.file
                .path
                .cmp(&b.file.path)
                .then_with(|| a.file.location.cmp(&b.file.location))
        });
        targets.dedup_by(|a, b| a.file == b.file);
        if targets.is_empty() {
            return Ok(());
        }
        let target_files: HashSet<FileRef> = targets.iter().map(|t| t.file.clone()).collect();
        if let Some(task) = self.task_manager.tasks().iter().find(|task| {
            task.status.is_active()
                && matches!(
                    &task.kind,
                    TaskKind::DeleteFiles { targets: active, .. }
                        if active.iter().any(|t| target_files.contains(&t.file))
                )
        }) {
            self.notify(
                NotificationLevel::Error,
                format!("Delete task already running (id {})", task.id),
            );
            return Ok(());
        }
        self.pending_delete_confirm = Some(targets);
        Ok(())
    }

    pub fn confirm_pending_delete(&mut self) {
        let Some(targets) = self.pending_delete_confirm.take() else {
            return;
        };
        if targets.is_empty() {
            return;
        }
        let target_files: HashSet<FileRef> = targets.iter().map(|t| t.file.clone()).collect();
        if let Some(task) = self.task_manager.tasks().iter().find(|task| {
            task.status.is_active()
                && matches!(
                    &task.kind,
                    TaskKind::DeleteFiles { targets: active, .. }
                        if active.iter().any(|t| target_files.contains(&t.file))
                )
        }) {
            self.notify(
                NotificationLevel::Error,
                format!("Delete task already running (id {})", task.id),
            );
            return;
        }
        let host = self
            .ssh_connection
            .as_ref()
            .map(|s| format!(" on {}", s.display_destination()))
            .unwrap_or_default();
        let description = format!("Delete {} marked file(s){}", targets.len(), host);
        if let Err(error) = self.submit_scan_task(
            TaskKind::DeleteFiles {
                targets,
                verify_hash: self.config.duplicates.verify_hash,
            },
            description,
        ) {
            self.notify(NotificationLevel::Error, error.to_string());
        }
    }

    pub fn cancel_task(&mut self) {
        self.cancel_latest_running();
    }

    pub(crate) fn receive_transfer_conflicts(
        &mut self,
        task_id: TaskId,
        request: crate::core::transfer::TransferConflictPrompt,
        reply: tokio::sync::oneshot::Sender<Vec<crate::core::transfer::ConflictDecision>>,
    ) {
        use crate::tui::components::transfer_conflicts::{
            EntryType, TransferConflict, TransferConflicts,
        };
        let conflicts = request.conflicts;
        if reply.is_closed()
            || conflicts.is_empty()
            || self.transfer_conflicts.contains_key(&task_id)
            || !self.task_manager.get(task_id).is_some_and(|task| {
                task.status == TaskStatus::Running
                    && matches!(task.kind, TaskKind::FileOperation { .. })
            })
        {
            return;
        }
        let entries = conflicts
            .iter()
            .map(|conflict| {
                TransferConflict::new(
                    conflict.source.clone(),
                    conflict.destination.clone(),
                    conflict.destination_kind,
                    if conflict.source_is_directory {
                        EntryType::Directory
                    } else {
                        EntryType::File
                    },
                    if conflict.destination_is_symlink {
                        EntryType::Symlink
                    } else if conflict.destination_is_directory {
                        EntryType::Directory
                    } else {
                        EntryType::File
                    },
                    conflict.can_overwrite,
                )
            })
            .collect();
        let mut prompt = TransferConflicts::new(entries);
        if let Some(previous) = request.previous.as_deref() {
            prompt.restore_decisions(previous, request.message);
        } else if request.message.is_some() {
            prompt.set_message(request.message.unwrap_or_default());
        }
        self.transfer_conflicts.insert(
            task_id,
            PendingTransferConflicts {
                conflicts,
                prompt,
                reply,
            },
        );
        if self.reopen_transfer_conflicts.take() == Some(task_id) {
            self.active_transfer_conflicts = Some(task_id);
        }
        self.notify(
            NotificationLevel::Warning,
            format!("Task #{task_id} needs conflict decisions; open Tasks (t)"),
        );
    }

    pub(crate) fn submit_transfer_conflicts(&mut self, task_id: TaskId) -> Result<()> {
        use crate::core::transfer::{validate_transfer_basename, ConflictDecision};
        use crate::tui::components::transfer_conflicts::ConflictChoice;

        let pending = self
            .transfer_conflicts
            .get_mut(&task_id)
            .ok_or_else(|| anyhow::anyhow!("Conflict request is no longer active"))?;
        let active = !pending.reply.is_closed()
            && self
                .task_manager
                .get(task_id)
                .is_some_and(|task| task.status == TaskStatus::Running);
        if !active {
            pending
                .prompt
                .set_message("Conflict request is no longer active");
            anyhow::bail!("Conflict request is no longer active");
        }
        let result = (|| -> Result<Vec<ConflictDecision>> {
            let mut destinations = HashSet::new();
            let mut decisions = Vec::with_capacity(pending.conflicts.len());
            anyhow::ensure!(
                pending.prompt.conflicts().len() == pending.conflicts.len(),
                "Invalid conflict decisions"
            );
            for (conflict, entry) in pending.conflicts.iter().zip(pending.prompt.conflicts()) {
                let (decision, destination) = match entry.choice() {
                    ConflictChoice::Unresolved => {
                        anyhow::bail!("Resolve every conflict before submitting")
                    }
                    ConflictChoice::Skip => (ConflictDecision::Skip, None),
                    ConflictChoice::Overwrite => {
                        anyhow::ensure!(
                            conflict.can_overwrite,
                            "Overwrite is not supported for {}",
                            conflict.destination.display()
                        );
                        (
                            ConflictDecision::Overwrite,
                            Some(conflict.destination.clone()),
                        )
                    }
                    ConflictChoice::SaveAs(name) => {
                        validate_transfer_basename(
                            conflict.destination_kind,
                            std::ffi::OsStr::new(name),
                        )
                        .map_err(|message| anyhow::anyhow!(message))?;
                        let parent = conflict
                            .destination
                            .parent()
                            .ok_or_else(|| anyhow::anyhow!("Destination has no parent"))?;
                        let target = parent.join(name);
                        anyhow::ensure!(
                            target != conflict.destination
                                && !pending
                                    .conflicts
                                    .iter()
                                    .any(|other| other.destination == target),
                            "Save-as name conflicts with an existing destination"
                        );
                        (ConflictDecision::SaveAs(target.clone()), Some(target))
                    }
                };
                if let Some(destination) = destination {
                    anyhow::ensure!(
                        destinations.insert(destination),
                        "Multiple conflicts have the same destination"
                    );
                }
                decisions.push(decision);
            }
            Ok(decisions)
        })();
        let decisions = match result {
            Ok(decisions) => decisions,
            Err(error) => {
                pending.prompt.set_message(error.to_string());
                return Err(error);
            }
        };
        let pending = self
            .transfer_conflicts
            .remove(&task_id)
            .expect("pending conflict");
        self.active_transfer_conflicts = None;
        self.reopen_transfer_conflicts = Some(task_id);
        if pending.reply.send(decisions).is_err() {
            self.reopen_transfer_conflicts = None;
            anyhow::bail!("Conflict request is no longer active");
        }
        Ok(())
    }

    pub async fn open_transfer_conflicts_prompt(&mut self) {
        let Some(id) = self
            .notifications
            .current()
            .and_then(|notification| {
                self.transfer_conflicts.keys().copied().find(|id| {
                    notification
                        .message
                        .starts_with(&format!("Task #{id} needs conflict decisions"))
                })
            })
            .or_else(|| self.transfer_conflicts.keys().copied().min())
        else {
            return;
        };
        self.navigate_to_tasks().await;
        if let Some(index) = self
            .task_manager
            .tasks()
            .iter()
            .rev()
            .position(|task| task.id == id)
        {
            self.select_task_row(index);
            self.open_task_at(index).await;
        }
    }

    pub(crate) fn reap_transfer_conflicts(&mut self) {
        self.transfer_conflicts.retain(|id, pending| {
            !pending.reply.is_closed()
                && self
                    .task_manager
                    .get(*id)
                    .is_some_and(|task| task.status == TaskStatus::Running)
        });
        if self
            .active_transfer_conflicts
            .is_some_and(|id| !self.transfer_conflicts.contains_key(&id))
        {
            self.active_transfer_conflicts = None;
        }
        if self
            .reopen_transfer_conflicts
            .is_some_and(|id| !self.transfer_conflicts.contains_key(&id))
        {
            self.reopen_transfer_conflicts = None;
        }
    }

    pub fn cancel_task_by_id(&mut self, id: TaskId) {
        let Some(task) = self.task_manager.get(id) else {
            return;
        };
        let status = task.status.clone();
        let kind = task.kind.clone();
        let description = task.description.clone();
        let terminal_key = task
            .kind
            .terminal_path()
            .map(|path| task_terminal_key(task, path, self.backend_instance_id));
        match status {
            TaskStatus::Queued => {
                self.task_manager.scan_queue.retain(|qid| *qid != id);
                self.task_manager.terminal_queue.retain(|job| job.id != id);
                self.queued_backends.remove(&id);
                self.pending_transfers.remove(&id);
                self.task_origins.remove(&id);
                self.task_destinations.remove(&id);
                self.task_manager.mark_cancelled(id);
                self.notify(
                    NotificationLevel::Info,
                    format!("Task '{}' cancelled", description),
                );
                self.pump_tasks();
            }
            TaskStatus::Running => match kind {
                TaskKind::DuplicateSearch { .. }
                | TaskKind::KeywordSearch { .. }
                | TaskKind::DeleteFiles { .. }
                | TaskKind::SmartMark { .. }
                | TaskKind::BulkAction { .. }
                | TaskKind::FileOperation {
                    privileged: false, ..
                } => {
                    self.task_manager.mark_cancelling(id);
                    self.notify(
                        NotificationLevel::Info,
                        format!("Cancelling task '{}'", description),
                    );
                }
                TaskKind::Terminal { .. }
                | TaskKind::Action { .. }
                | TaskKind::FileOperation {
                    privileged: true,
                    pty_path: Some(_),
                    ..
                } => {
                    if let Some(key) = terminal_key.as_ref() {
                        if let Some(mut session) = self.terminals.remove(key) {
                            let _ = session.kill();
                        }
                        if self.active_terminal.as_ref() == Some(key) {
                            self.active_terminal = None;
                            if self.focus == Focus::Terminal {
                                self.focus = Focus::Explorer;
                            }
                        }
                    }
                    self.task_manager.mark_cancelled(id);
                    self.notify(
                        NotificationLevel::Info,
                        format!("Task '{}' cancelled", description),
                    );
                    self.pump_tasks();
                }
                TaskKind::FileOperation { .. } => {}
            },
            _ => {}
        }
        self.transfer_conflicts.remove(&id);
        if self.active_transfer_conflicts == Some(id) {
            self.active_transfer_conflicts = None;
        }
        if self.reopen_transfer_conflicts == Some(id) {
            self.reopen_transfer_conflicts = None;
        }
    }

    pub fn cancel_task_at(&mut self, index: usize) {
        let id = self
            .task_manager
            .tasks()
            .iter()
            .rev()
            .nth(index)
            .map(|t| t.id);
        if let Some(id) = id {
            self.cancel_task_by_id(id);
        }
    }

    pub fn cancel_latest_running(&mut self) {
        let id = self
            .task_manager
            .tasks()
            .iter()
            .rev()
            .find(|t| t.status.is_active())
            .map(|t| t.id);
        if let Some(id) = id {
            self.cancel_task_by_id(id);
        }
    }

    pub fn pump_tasks(&mut self) -> bool {
        let scans = self.start_queued_scans();
        let terminals = self.start_queued_terminals();
        scans || terminals
    }

    fn start_queued_scans(&mut self) -> bool {
        let mut started = false;
        loop {
            if self.task_manager.active_count(TaskClass::Scan) >= self.task_manager.max_concurrent()
            {
                break;
            }
            let Some(id) = self.task_manager.scan_queue.pop_front() else {
                break;
            };
            let is_queued = self
                .task_manager
                .get(id)
                .map(|t| t.status == TaskStatus::Queued)
                .unwrap_or(false);
            if !is_queued {
                continue;
            }
            self.launch_scan_task(id);
            started = true;
        }
        started
    }

    fn start_queued_terminals(&mut self) -> bool {
        let mut started = false;
        loop {
            if self.task_manager.active_count(TaskClass::Terminal)
                >= self.task_manager.max_terminals()
            {
                break;
            }
            let Some(job) = self.task_manager.terminal_queue.pop_front() else {
                break;
            };
            let is_queued = self
                .task_manager
                .get(job.id)
                .map(|t| t.status == TaskStatus::Queued)
                .unwrap_or(false);
            if !is_queued {
                continue;
            }
            self.launch_terminal_job(job, false);
            started = true;
        }
        started
    }

    fn launch_scan_task(&mut self, id: TaskId) {
        let Some(task) = self.task_manager.get(id) else {
            return;
        };
        let kind = task.kind.clone();
        let cwd = task.cwd.clone();
        let Some(token) = self.task_manager.cancel_token(id) else {
            return;
        };
        self.task_manager.mark_running(id);
        let event_tx = self.task_manager.sender();
        let queued = self.queued_backends.remove(&id);
        let backend = queued
            .as_ref()
            .map(|queued| Arc::clone(&queued.backend))
            .unwrap_or_else(|| Arc::clone(&self.backend));
        let queued_ssh = queued.as_ref().and_then(|queued| queued.ssh.clone());
        let queued_location_id = queued
            .as_ref()
            .map(|queued| queued.location_id)
            .unwrap_or(self.backend_instance_id);
        let detector = Arc::clone(&self.duplicate_detector);
        if let Some(transfer) = self.pending_transfers.remove(&id) {
            let resolver: Option<crate::core::transfer::ConflictResolver> =
                self.event_tx.clone().map(|tx| {
                    Arc::new(move |prompt| {
                        let tx = tx.clone();
                        Box::pin(async move {
                            let (reply, response) = tokio::sync::oneshot::channel();
                            tx.send(crate::tui::events::TuiEvent::Backend(
                                crate::tui::events::BackendEvent::TransferConflicts {
                                    task_id: id,
                                    prompt,
                                    reply,
                                },
                            ))
                            .await
                            .map_err(|_| anyhow::anyhow!("Conflict selection is unavailable"))?;
                            response
                                .await
                                .map_err(|_| anyhow::anyhow!("Conflict selection was cancelled"))
                        })
                            as std::pin::Pin<
                                Box<
                                    dyn std::future::Future<
                                            Output = Result<
                                                Vec<crate::core::transfer::ConflictDecision>,
                                            >,
                                        > + Send,
                                >,
                            >
                    }) as crate::core::transfer::ConflictResolver
                });
            if let TaskKind::FileOperation {
                operation, sources, ..
            } = kind
            {
                spawn_core_task(
                    id,
                    token,
                    event_tx,
                    move |progress_tx, work_token| async move {
                        let callback = Arc::new(move |current, total, message| {
                            let _ = progress_tx.send(ProgressUpdate::Running {
                                current,
                                total,
                                message,
                            });
                        });
                        let ctx = OperationContext::with_progress(work_token, callback);
                        let report = crate::core::transfer::transfer_with_resolver(
                            backend,
                            transfer.destination,
                            sources.clone(),
                            transfer.directory,
                            transfer.move_items,
                            ctx,
                            resolver,
                        )
                        .await?;
                        Ok(TaskData::FileOperation {
                            operation,
                            completed: report.completed_sources,
                            skipped: report.skipped_sources,
                            errors: Vec::new(),
                        })
                    },
                );
            }
            return;
        }
        match kind {
            TaskKind::DuplicateSearch { root, options } => {
                let location_id = queued_location_id;
                spawn_core_task(
                    id,
                    token,
                    event_tx,
                    move |progress_tx, work_token| async move {
                        let groups = detector
                            .find_duplicates(
                                backend,
                                location_id,
                                &root,
                                &options,
                                Some(progress_tx),
                                work_token,
                            )
                            .await?;
                        Ok(TaskData::Duplicates(groups))
                    },
                );
            }
            TaskKind::KeywordSearch { root, query } => {
                spawn_core_task(
                    id,
                    token,
                    event_tx,
                    move |progress_tx, work_token| async move {
                        let results = SearchEngine::search(
                            backend.as_ref(),
                            &root,
                            &query,
                            Some(progress_tx),
                            work_token,
                        )
                        .await?;
                        Ok(TaskData::Search(results))
                    },
                );
            }
            TaskKind::FileOperation {
                operation,
                sources,
                destination,
                args,
                privileged: false,
                ..
            } => {
                spawn_core_task(
                    id,
                    token,
                    event_tx,
                    move |progress_tx, work_token| async move {
                        let progress_tx_clone = progress_tx.clone();
                        let total_items = if operation == BackendOperationKind::Mkdir {
                            1u64
                        } else {
                            sources.len().max(1) as u64
                        };
                        let ctx = OperationContext::with_progress(
                            work_token.clone(),
                            Arc::new(move |current, total, message| {
                                let _ = progress_tx_clone.send(ProgressUpdate::Running {
                                    current,
                                    total: total.max(total_items),
                                    message,
                                });
                            }),
                        );
                        let _ = progress_tx.send(ProgressUpdate::Started(format!(
                            "Running {} on {} item(s)...",
                            operation.as_str(),
                            sources.len()
                        )));
                        let mut completed = Vec::new();
                        let mut errors: Vec<(PathBuf, String)> = Vec::new();
                        if operation == BackendOperationKind::Mkdir {
                            let dest = destination.ok_or_else(|| {
                                anyhow::anyhow!("mkdir requires a directory path")
                            })?;
                            match backend.create_dir(&dest, args.recursive).await {
                                Ok(()) => completed.push(dest),
                                Err(error) => errors.push((dest, format!("{:#}", error))),
                            }
                        } else {
                            let dest = destination.clone();
                            let multi_copy = matches!(
                                operation,
                                BackendOperationKind::Copy | BackendOperationKind::Move
                            ) && sources.len() > 1;
                            if multi_copy {
                                let dest = dest.as_ref().ok_or_else(|| {
                                    anyhow::anyhow!("operation requires a destination")
                                })?;
                                let meta = backend.get_metadata(dest).await.map_err(|error| {
                                    anyhow::anyhow!(
                                        "Destination must be an existing directory for multiple items ({}): {:#}",
                                        dest.display(),
                                        error
                                    )
                                })?;
                                if !meta.is_dir {
                                    anyhow::bail!(
                                        "Destination must be an existing directory for multiple items: {}",
                                        dest.display()
                                    );
                                }
                            }
                            for src in &sources {
                                if work_token.is_cancelled() {
                                    anyhow::bail!("Operation cancelled");
                                }
                                let result: Result<()> = match operation {
                                    BackendOperationKind::Copy => {
                                        async {
                                            let dest = dest.as_ref().ok_or_else(|| {
                                                anyhow::anyhow!("copy requires a destination")
                                            })?;
                                            let target = if sources.len() > 1
                                                || backend
                                                    .get_metadata(dest)
                                                    .await
                                                    .map(|m| m.is_dir)
                                                    .unwrap_or(false)
                                            {
                                                let name = src.file_name().ok_or_else(|| {
                                                    anyhow::anyhow!(
                                                        "Source has no file name: {}",
                                                        src.display()
                                                    )
                                                })?;
                                                dest.join(name)
                                            } else {
                                                dest.clone()
                                            };
                                            backend
                                                .copy_entry(
                                                    src,
                                                    &target,
                                                    &CopyOptions {
                                                        overwrite: args.overwrite,
                                                        recursive: args.recursive,
                                                    },
                                                    &ctx,
                                                )
                                                .await
                                        }
                                        .await
                                    }
                                    BackendOperationKind::Move => {
                                        async {
                                            let dest = dest.as_ref().ok_or_else(|| {
                                                anyhow::anyhow!("move requires a destination")
                                            })?;
                                            let target = if sources.len() > 1
                                                || backend
                                                    .get_metadata(dest)
                                                    .await
                                                    .map(|m| m.is_dir)
                                                    .unwrap_or(false)
                                            {
                                                let name = src.file_name().ok_or_else(|| {
                                                    anyhow::anyhow!(
                                                        "Source has no file name: {}",
                                                        src.display()
                                                    )
                                                })?;
                                                dest.join(name)
                                            } else {
                                                dest.clone()
                                            };
                                            backend
                                                .move_entry(
                                                    src,
                                                    &target,
                                                    &MoveOptions {
                                                        overwrite: args.overwrite,
                                                    },
                                                    &ctx,
                                                )
                                                .await
                                        }
                                        .await
                                    }
                                    BackendOperationKind::Rename => {
                                        async {
                                            let dest = dest.as_ref().ok_or_else(|| {
                                                anyhow::anyhow!("rename requires a destination")
                                            })?;
                                            backend.rename_entry(src, dest, args.overwrite).await
                                        }
                                        .await
                                    }
                                    BackendOperationKind::Delete => {
                                        backend.delete_entry(src, args.recursive, &ctx).await
                                    }
                                    BackendOperationKind::Chmod => {
                                        let mode = args.mode.ok_or_else(|| {
                                            anyhow::anyhow!("chmod requires a mode")
                                        })?;
                                        backend.set_mode(src, mode, args.recursive, &ctx).await
                                    }
                                    BackendOperationKind::Chown => {
                                        backend
                                            .set_owner(
                                                src,
                                                args.owner.as_deref(),
                                                args.group.as_deref(),
                                                args.recursive,
                                                &ctx,
                                            )
                                            .await
                                    }
                                    BackendOperationKind::Mkdir => unreachable!(),
                                };
                                match result {
                                    Ok(()) => completed.push(src.clone()),
                                    Err(error) => {
                                        errors.push((src.clone(), format!("{:#}", error)))
                                    }
                                }
                            }
                        }
                        if completed.is_empty() && !errors.is_empty() {
                            let detail = errors
                                .iter()
                                .map(|(path, error)| format!("{}: {}", path.display(), error))
                                .collect::<Vec<_>>()
                                .join("\n");
                            anyhow::bail!("{}", detail);
                        }
                        Ok(TaskData::FileOperation {
                            operation,
                            completed,
                            skipped: Vec::new(),
                            errors,
                        })
                    },
                );
            }
            TaskKind::DeleteFiles {
                targets,
                verify_hash,
            } => {
                let work_token = token.clone();
                let locations = self.locations.clone();
                let fallback_location = queued_location_id;
                let fallback_backend = Arc::clone(&backend);
                tokio::spawn(async move {
                    let total = targets.len();
                    let mut deleted: Vec<FileRef> = Vec::new();
                    let mut errors: Vec<(FileRef, String)> = Vec::new();
                    let _ = event_tx.send(TaskEvent {
                        task_id: id,
                        update: TaskUpdate::Progress(TaskProgress {
                            phase: "Deleting".to_string(),
                            current: 0,
                            total: total as u64,
                            message: format!("Deleting {} file(s)...", total),
                        }),
                    });
                    for (idx, target) in targets.iter().enumerate() {
                        if work_token.is_cancelled() {
                            break;
                        }
                        let _ = event_tx.send(TaskEvent {
                            task_id: id,
                            update: TaskUpdate::Progress(TaskProgress {
                                phase: "Deleting".to_string(),
                                current: (idx + 1) as u64,
                                total: total as u64,
                                message: format!("Deleting {}", target.file.path.display()),
                            }),
                        });
                        let target_backend = match locations.resolve(&target.file) {
                            Some(location) if location.id == target.file.location => {
                                Arc::clone(&location.backend)
                            }
                            None if target.file.location == fallback_location => {
                                Arc::clone(&fallback_backend)
                            }
                            _ => {
                                errors.push((
                                    target.file.clone(),
                                    format!(
                                        "Backend location {} is unavailable",
                                        target.file.location
                                    ),
                                ));
                                continue;
                            }
                        };
                        if let Err(error) = validate_delete_target(
                            target_backend.as_ref(),
                            target,
                            verify_hash,
                            work_token.clone(),
                        )
                        .await
                        {
                            if work_token.is_cancelled() {
                                break;
                            }
                            errors.push((target.file.clone(), format!("{:#}", error)));
                            continue;
                        }
                        match target_backend.delete_file(&target.file.path).await {
                            Ok(()) => deleted.push(target.file.clone()),
                            Err(error) => {
                                errors.push((target.file.clone(), format!("{:#}", error)));
                            }
                        }
                    }
                    let data = TaskData::Deleted { deleted, errors };
                    let update = if work_token.is_cancelled() {
                        TaskUpdate::Cancelled { data: Some(data) }
                    } else {
                        match &data {
                            TaskData::Deleted { deleted, errors } if errors.is_empty() => {
                                TaskUpdate::Finished {
                                    message: format!("Deleted {} file(s)", deleted.len()),
                                    data: Some(data),
                                }
                            }
                            TaskData::Deleted { deleted, errors } => {
                                let detail = errors
                                    .iter()
                                    .map(|(file, error)| {
                                        format!("{}: {}", file.path.display(), error)
                                    })
                                    .collect::<Vec<_>>()
                                    .join("\n");
                                TaskUpdate::Failed {
                                    failure: TaskFailure::new(
                                        format!(
                                            "Deleted {}/{}; {} failed",
                                            deleted.len(),
                                            total,
                                            errors.len()
                                        ),
                                        (!detail.is_empty()).then_some(detail),
                                    ),
                                    data: Some(data),
                                }
                            }
                            _ => unreachable!(),
                        }
                    };
                    let _ = event_tx.send(TaskEvent {
                        task_id: id,
                        update,
                    });
                });
            }
            TaskKind::SmartMark { groups, criterion } => {
                let work_token = token.clone();
                tokio::spawn(async move {
                    let target_paths: Vec<FileRef> = groups.iter().flatten().cloned().collect();
                    let total = target_paths.len();
                    let _ = event_tx.send(TaskEvent {
                        task_id: id,
                        update: TaskUpdate::Progress(TaskProgress {
                            phase: "SmartMark".to_string(),
                            current: 0,
                            total: total as u64,
                            message: format!("Calculating smart marks (0/{})...", total),
                        }),
                    });
                    let mut modified: HashMap<PathBuf, Option<chrono::DateTime<chrono::Utc>>> =
                        HashMap::new();
                    let mut errors: Vec<(FileRef, String)> = Vec::new();
                    if criterion.needs_modified() {
                        for (idx, file) in target_paths.iter().enumerate() {
                            if work_token.is_cancelled() {
                                break;
                            }
                            let _ = event_tx.send(TaskEvent {
                                task_id: id,
                                update: TaskUpdate::Progress(TaskProgress {
                                    phase: "SmartMark".to_string(),
                                    current: (idx + 1) as u64,
                                    total: total as u64,
                                    message: format!(
                                        "Calculating smart marks ({}/{})...",
                                        idx + 1,
                                        total
                                    ),
                                }),
                            });
                            match backend.get_metadata(&file.path).await {
                                Ok(meta) => {
                                    modified.insert(file.path.clone(), meta.modified);
                                }
                                Err(error) => {
                                    errors.push((file.clone(), format!("{:#}", error)));
                                }
                            }
                        }
                    } else if total > 0 {
                        let _ = event_tx.send(TaskEvent {
                            task_id: id,
                            update: TaskUpdate::Progress(TaskProgress {
                                phase: "SmartMark".to_string(),
                                current: total as u64,
                                total: total as u64,
                                message: format!(
                                    "Calculating smart marks ({}/{})...",
                                    total, total
                                ),
                            }),
                        });
                    }
                    let update = if work_token.is_cancelled() {
                        TaskUpdate::Cancelled { data: None }
                    } else if !errors.is_empty() {
                        let detail = errors
                            .iter()
                            .map(|(file, error)| format!("{}: {}", file.path.display(), error))
                            .collect::<Vec<_>>()
                            .join("\n");
                        TaskUpdate::Failed {
                            failure: TaskFailure::new(
                                format!("Smart mark failed for {} path(s)", errors.len()),
                                Some(detail),
                            ),
                            data: None,
                        }
                    } else {
                        let path_groups: Vec<Vec<PathBuf>> = groups
                            .iter()
                            .map(|group| {
                                group
                                    .iter()
                                    .map(|file| file.path.clone())
                                    .collect::<Vec<_>>()
                            })
                            .collect();
                        let marked_paths =
                            select_smart_mark_marks(&path_groups, criterion, &modified);
                        let marks: Vec<FileRef> = target_paths
                            .iter()
                            .filter(|file| marked_paths.iter().any(|path| path == &file.path))
                            .cloned()
                            .collect();
                        TaskUpdate::Finished {
                            message: format!("Marked {} file(s)", marks.len()),
                            data: Some(TaskData::SmartMark {
                                marks,
                                target_paths,
                            }),
                        }
                    };
                    let _ = event_tx.send(TaskEvent {
                        task_id: id,
                        update,
                    });
                });
            }
            TaskKind::BulkAction { commands, .. } => {
                let work_token = token.clone();
                let ssh_spec = queued_ssh;
                tokio::spawn(async move {
                    let total = commands.len();
                    let mut final_update = TaskUpdate::Finished {
                        message: format!("Completed {} command(s)", total),
                        data: None,
                    };
                    for (i, cmd) in commands.iter().enumerate() {
                        if work_token.is_cancelled() {
                            final_update = TaskUpdate::Cancelled { data: None };
                            break;
                        }
                        let _ = event_tx.send(TaskEvent {
                            task_id: id,
                            update: TaskUpdate::Progress(TaskProgress {
                                phase: "Executing".to_string(),
                                current: (i + 1) as u64,
                                total: total as u64,
                                message: format!("Executing: {}", cmd),
                            }),
                        });
                        let command = if let Some(spec) = &ssh_spec {
                            let remote = ssh::remote_command_in_dir(&cwd, cmd);
                            let mut command = tokio::process::Command::new("ssh");
                            ssh::isolate_noninteractive_ssh(&mut command);
                            command.args(spec.non_tty_args(&remote));
                            command
                        } else {
                            let mut command = tokio::process::Command::new("sh");
                            command.arg("-c").arg(cmd).current_dir(&cwd);
                            command
                        };
                        match run_captured_command(command, &work_token).await {
                            Err(error) => {
                                final_update = TaskUpdate::Failed {
                                    failure: TaskFailure::new(
                                        format!("Command failed to start: {}", error),
                                        Some(format!("Command: {}", cmd)),
                                    ),
                                    data: None,
                                };
                                break;
                            }
                            Ok(captured) if captured.status.is_none() => {
                                final_update = TaskUpdate::Cancelled { data: None };
                                break;
                            }
                            Ok(captured) => {
                                let status = captured.status.expect("checked above");
                                if !status.success() {
                                    let detail = captured_output_detail(cmd, &captured);
                                    final_update = TaskUpdate::Failed {
                                        failure: TaskFailure::new(
                                            format!("Command failed ({}): {}", status, cmd),
                                            detail,
                                        ),
                                        data: None,
                                    };
                                    break;
                                }
                            }
                        }
                    }
                    if work_token.is_cancelled() {
                        final_update = TaskUpdate::Cancelled { data: None };
                    }
                    let _ = event_tx.send(TaskEvent {
                        task_id: id,
                        update: final_update,
                    });
                });
            }
            _ => {}
        }
    }

    fn submit_scan_task(&mut self, kind: TaskKind, description: String) -> Result<()> {
        if let Some(existing) = self
            .task_manager
            .find_active_duplicate(&kind)
            .filter(|id| self.task_origins.get(id) == Some(&self.tabs[self.active_tab].id))
        {
            self.notify(
                NotificationLevel::Error,
                format!("Task already running (id {})", existing),
            );
            return Ok(());
        }
        let cwd = self.current_dir.clone();
        let (id, _) = self.task_manager.add_task(kind, description, cwd);
        self.remember_queued_backend(id);
        self.task_manager.scan_queue.push_back(id);
        self.pump_tasks();
        Ok(())
    }

    pub async fn run_duplicate_search(&mut self) -> Result<()> {
        let root = self.current_dir.clone();
        self.run_duplicate_search_at(root).await
    }

    pub async fn run_duplicate_search_at(&mut self, root: PathBuf) -> Result<()> {
        PathFilter::from_duplicate_config(&self.config.duplicates)?;
        let kind = TaskKind::DuplicateSearch {
            root: root.clone(),
            options: self.config.duplicates.clone(),
        };
        let host = self
            .ssh_connection
            .as_ref()
            .map(|s| format!(" on {}", s.display_destination()))
            .unwrap_or_default();
        let description = format!("Duplicates in {}{}", root.display(), host);
        self.submit_scan_task(kind, description)
    }

    pub async fn run_keyword_search(&mut self) -> Result<()> {
        let query = self.input_value.clone();
        let root = self.current_dir.clone();
        let kind = TaskKind::KeywordSearch {
            root: root.clone(),
            query: query.clone(),
        };
        let host = self
            .ssh_connection
            .as_ref()
            .map(|s| format!(" on {}", s.display_destination()))
            .unwrap_or_default();
        let description = format!("Search '{}' in {}{}", query, root.display(), host);
        self.submit_scan_task(kind, description)
    }

    pub async fn jump_to_last_result(&mut self) {
        let index = self.task_manager.tasks().iter().rev().position(|t| {
            t.status == TaskStatus::Finished
                && matches!(
                    (&t.kind, &t.result),
                    (
                        TaskKind::DuplicateSearch { .. },
                        Some(TaskData::Duplicates(_))
                    ) | (TaskKind::KeywordSearch { .. }, Some(TaskData::Search(_)))
                )
        });
        if let Some(index) = index {
            self.open_task_at(index).await;
        }
    }

    async fn activate_task_origin(&mut self, id: TaskId) -> Result<()> {
        let task = self.task_manager.get(id).expect("task exists");
        let Some(origin) = task.origin_context.clone() else {
            anyhow::ensure!(
                task.origin_location.as_ref().is_none_or(|location| {
                    location.backend_instance_id == self.backend_instance_id
                }),
                "Task's original backend is unavailable"
            );
            return Ok(());
        };
        if self.backend_instance_id == origin.backend_instance_id
            && self.current_dir == origin.current_dir
        {
            return Ok(());
        }
        if !WORKSPACE_TABS_ENABLED {
            // Single-tab release: restore the task origin in place instead of
            // creating or switching to a hidden second tab.
            let id = self.tabs[self.active_tab].id;
            let sort_by = self.sort_by;
            let sort_direction = self.sort_direction;
            self.tabs[self.active_tab] = WorkspaceTab {
                id,
                backend_instance_id: origin.backend_instance_id,
                backend: Arc::clone(&origin.backend),
                current_dir: origin.current_dir.clone(),
                start_dir: origin.start_dir.clone(),
                ssh_connection: origin.ssh_connection.clone(),
                ssh_home: origin.ssh_home.clone(),
                backend_label: origin.backend_label.clone(),
                entries: Vec::new(),
                directory_entries: Vec::new(),
                directory_entries_dir: None,
                name_filter: String::new(),
                table_state: TableState::default(),
                selected_paths: HashSet::new(),
                duplicate_marks: HashMap::new(),
                sort_by,
                sort_direction,
                dirty: true,
            };
            self.active_transfer_conflicts = None;
            self.reopen_transfer_conflicts = None;
            self.cancel_activity();
            self.backend = origin.backend;
            self.backend_instance_id = origin.backend_instance_id;
            self.current_dir = origin.current_dir;
            self.start_dir = origin.start_dir;
            self.ssh_connection = origin.ssh_connection;
            self.ssh_home = origin.ssh_home;
            self.terminal_info.backend = origin.backend_label;
            self.register_current_location();
            self.entries.clear();
            self.directory_entries.clear();
            self.directory_entries_dir = None;
            self.name_filter.clear();
            self.table_state = TableState::default();
            self.selected_paths.clear();
            self.duplicate_marks.clear();
            self.explorer_revision = self.explorer_revision.wrapping_add(1);
            self.view_mode = ViewMode::Explorer;
            self.focus = Focus::Explorer;
            self.view_history.clear();
            self.slideshow_active = false;
            self.update_preview().await?;
            if self.event_tx.is_some() {
                self.begin_directory_load_background(
                    self.current_dir.clone(),
                    DirectoryLoadMode::Refresh,
                    self.current_preview_path(),
                )
                .await?;
            }
            return Ok(());
        }
        let origin_tab = task.origin_tab;
        let matches = |index: usize, tab: &WorkspaceTab| {
            if index == self.active_tab {
                self.backend_instance_id == origin.backend_instance_id
                    && self.current_dir == origin.current_dir
            } else {
                tab.backend_instance_id == origin.backend_instance_id
                    && tab.current_dir == origin.current_dir
            }
        };
        let index = self
            .tabs
            .iter()
            .enumerate()
            .find(|(i, tab)| Some(tab.id) == origin_tab && matches(*i, tab))
            .or_else(|| {
                self.tabs
                    .iter()
                    .enumerate()
                    .find(|(i, tab)| matches(*i, tab))
            })
            .map(|(i, _)| i);
        let index = match index {
            Some(index) => index,
            None => {
                let id = self.next_tab_id;
                self.next_tab_id += 1;
                self.tabs.push(WorkspaceTab {
                    id,
                    backend_instance_id: origin.backend_instance_id,
                    backend: origin.backend,
                    current_dir: origin.current_dir,
                    start_dir: origin.start_dir,
                    ssh_connection: origin.ssh_connection,
                    ssh_home: origin.ssh_home,
                    backend_label: origin.backend_label,
                    entries: Vec::new(),
                    directory_entries: Vec::new(),
                    directory_entries_dir: None,
                    name_filter: String::new(),
                    table_state: TableState::default(),
                    selected_paths: HashSet::new(),
                    duplicate_marks: HashMap::new(),
                    sort_by: self.sort_by,
                    sort_direction: self.sort_direction,
                    dirty: true,
                });
                self.tabs.len() - 1
            }
        };
        let was_tasks = self.view_mode == ViewMode::Tasks;
        self.switch_tab(index).await?;
        if was_tasks {
            self.selected_task_id = Some(id);
            self.enter_tasks_view().await;
        }
        Ok(())
    }

    pub async fn open_task_at(&mut self, index: usize) {
        let Some(task) = self.task_manager.tasks().iter().rev().nth(index) else {
            return;
        };
        let kind = task.kind.clone();
        let id = task.id;
        let status = task.status.clone();
        if status == TaskStatus::Running && self.transfer_conflicts.contains_key(&id) {
            self.selected_task_id = Some(id);
            self.view_mode = ViewMode::Tasks;
            self.focus = Focus::Explorer;
            self.active_transfer_conflicts = Some(id);
            return;
        }
        let cwd = task.cwd.clone();
        let result = task.result.clone();
        let terminal_key = kind
            .terminal_path()
            .map(|path| task_terminal_key(task, path, self.backend_instance_id));
        let opens_result = matches!(
            (&kind, &status, &result),
            (
                TaskKind::DuplicateSearch { .. },
                TaskStatus::Finished,
                Some(TaskData::Duplicates(_))
            ) | (
                TaskKind::KeywordSearch { .. },
                TaskStatus::Finished,
                Some(TaskData::Search(_))
            )
        );
        let opens_terminal = kind.is_interactive_terminal()
            && matches!(status, TaskStatus::Running | TaskStatus::Cancelling)
            && terminal_key
                .as_ref()
                .is_some_and(|key| self.terminals.contains_key(key));
        let terminal_origin = if opens_terminal && self.view_mode == ViewMode::Tasks {
            Some(self.make_view_snapshot())
        } else {
            None
        };
        if opens_result || opens_terminal {
            if let Err(error) = self.activate_task_origin(id).await {
                self.notify(
                    NotificationLevel::Error,
                    format!("Cannot open task: {error:#}"),
                );
                return;
            }
            if let Some(snapshot) = terminal_origin {
                self.terminal_origin = Some(snapshot);
            }
        }
        match kind {
            TaskKind::DuplicateSearch { .. } => {
                if status == TaskStatus::Finished {
                    if let Some(TaskData::Duplicates(d)) = result {
                        self.enter_duplicates_view(d).await;
                    }
                } else if status.is_terminal() {
                    self.notify(NotificationLevel::Info, "See Task Details for the outcome");
                } else {
                    self.notify(NotificationLevel::Info, "Task is still running or queued");
                }
            }
            TaskKind::KeywordSearch { .. } => {
                if status == TaskStatus::Finished {
                    if let Some(TaskData::Search(s)) = result {
                        self.enter_search_view(s).await;
                    }
                } else if status.is_terminal() {
                    self.notify(NotificationLevel::Info, "See Task Details for the outcome");
                } else {
                    self.notify(NotificationLevel::Info, "Task is still running or queued");
                }
            }
            TaskKind::Terminal { .. }
            | TaskKind::Action { .. }
            | TaskKind::FileOperation {
                privileged: true,
                pty_path: Some(_),
                ..
            } => {
                if opens_terminal {
                    let key = terminal_key.expect("terminal key exists");
                    let target_cwd = cwd.clone();
                    let previous_dir = self.current_dir.clone();
                    self.current_dir = target_cwd.clone();
                    self.view_mode = ViewMode::Explorer;
                    self.active_terminal = Some(key);
                    self.focus = Focus::Terminal;
                    self.menu_position = None;
                    self.preview_last_click = None;
                    self.last_click = None;
                    if self.event_tx.is_some() {
                        let _ = self
                            .begin_directory_load_with_presentation(
                                target_cwd,
                                DirectoryLoadMode::Refresh,
                                None,
                                previous_dir,
                                false,
                            )
                            .await;
                    }
                } else {
                    self.notify(NotificationLevel::Error, "Terminal is no longer running");
                }
            }
            TaskKind::BulkAction { .. }
            | TaskKind::FileOperation { .. }
            | TaskKind::DeleteFiles { .. }
            | TaskKind::SmartMark { .. } => {
                self.notify(
                    NotificationLevel::Info,
                    "Task result is shown in Task Details",
                );
            }
        }
    }

    pub fn detach_terminal_with_notice(&mut self) {
        let key = self.active_terminal.clone();
        let mut task_id = None;
        if let Some(key) = &key {
            if let Some(version) = self.terminals.get(key).map(|session| session.version()) {
                if let Some(task) = self.task_manager.tasks().iter().rev().find(|task| {
                    task.kind.terminal_path() == Some(&key.path)
                        && task_backend_instance_id(task, self.backend_instance_id)
                            == key.backend_instance_id
                }) {
                    self.terminal_output_versions.insert(task.id, version);
                    self.interactive_attention.remove(&task.id);
                    task_id = Some(task.id);
                }
            }
        }
        let message = match task_id {
            Some(id) => format!("Detached; Task #{} continues in background", id),
            None => "Detached".to_string(),
        };
        self.notify(NotificationLevel::Info, message);
        self.active_terminal = None;
        self.esc_timer = None;
        if let Some(snapshot) = self.terminal_origin.take() {
            self.cancel_activity();
            self.restore_view_snapshot(snapshot);
        } else {
            self.focus = Focus::Explorer;
        }
    }

    fn terminal_dimensions(&self) -> (u16, u16) {
        let rows = self.preview_area.height.saturating_sub(2);
        let cols = self.preview_area.width.saturating_sub(2);
        if rows > 0 && cols > 0 {
            (rows, cols)
        } else {
            (20, 60)
        }
    }

    fn start_terminal_task(
        &mut self,
        kind: TaskKind,
        description: String,
        target_path: PathBuf,
        command: String,
        cwd: PathBuf,
        rows: u16,
        cols: u16,
        focus_on_start: bool,
    ) -> Result<TaskId> {
        let backend_instance_id = self.backend_instance_id;
        let (id, _) = self.task_manager.add_task(kind, description, cwd.clone());
        self.remember_task_origin(id);
        let job = PendingTerminal {
            id,
            backend_instance_id,
            target_path,
            command,
            local_cwd: if self.ssh_connection.is_some() {
                std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."))
            } else {
                cwd.clone()
            },
            rows,
            cols,
        };
        if self.task_manager.active_count(TaskClass::Terminal) < self.task_manager.max_terminals() {
            self.launch_terminal_job(job, focus_on_start);
        } else {
            self.task_manager.terminal_queue.push_back(job);
            self.notify(
                NotificationLevel::Info,
                format!(
                    "Terminal queued (max {})",
                    self.task_manager.max_terminals()
                ),
            );
        }
        Ok(id)
    }

    fn launch_terminal_job(&mut self, job: PendingTerminal, focus_on_start: bool) {
        match TerminalSession::new(&job.command, &job.local_cwd, job.rows, job.cols) {
            Ok(session) => {
                let key = TerminalKey::new(job.backend_instance_id, job.target_path);
                self.terminals.insert(key.clone(), session);
                self.task_manager.mark_running(job.id);
                if focus_on_start {
                    self.active_terminal = Some(key);
                    self.focus = Focus::Terminal;
                }
            }
            Err(error) => {
                let failure = TaskFailure::new(
                    format!("Failed to start terminal: {}", error),
                    Some(error.to_string()),
                );
                self.apply_task_event(TaskEvent {
                    task_id: job.id,
                    update: TaskUpdate::Failed {
                        failure,
                        data: None,
                    },
                });
            }
        }
    }

    pub async fn activate_selected_entry(&mut self) -> Result<()> {
        let selected = self.table_state.selected().unwrap_or(0);
        if let Some(entry) = self.entries.get(selected).cloned() {
            if entry.is_dir {
                let previous_dir = self.current_dir.clone();
                self.begin_directory_load_with_presentation(
                    entry.path,
                    DirectoryLoadMode::Navigate,
                    None,
                    previous_dir,
                    true,
                )
                .await?;
            } else if self.is_archive_file(&entry.path) {
                self.focus = Focus::Preview;
            } else {
                self.open_in_editor()?;
            }
        }
        Ok(())
    }

    pub fn open_in_editor(&mut self) -> Result<()> {
        let selected = self.table_state.selected().unwrap_or(0);
        if let Some(entry) = self.entries.get(selected).cloned() {
            let is_current = self.is_current_dir_entry_path(&entry.path);
            if is_current {
                if !self.shell_open_available() {
                    let message = self.shell_unavailable_message();
                    self.notify(NotificationLevel::Info, message);
                    return Ok(());
                }
                self.open_editor_target(entry.path, true, entry.is_dir)?;
                return Ok(());
            }
            if self.is_image_preview_active() {
                self.notify(
                    NotificationLevel::Info,
                    "Edit is disabled while viewing an image",
                );
                return Ok(());
            }
            self.open_editor_target(entry.path, false, entry.is_dir)?;
        }
        Ok(())
    }

    pub fn open_in_editor_for_path(&mut self, target_path: &Path) -> Result<()> {
        let is_current = self.is_current_dir_entry_path(target_path);
        if is_current {
            if !self.shell_open_available() {
                let message = self.shell_unavailable_message();
                self.notify(NotificationLevel::Info, message);
                return Ok(());
            }
            return self.open_editor_target(target_path.to_path_buf(), true, true);
        }
        if self.is_image_preview_active() {
            self.notify(
                NotificationLevel::Info,
                "Edit is disabled while viewing an image",
            );
            return Ok(());
        }
        let entry = self
            .entries
            .iter()
            .find(|entry| entry.path == target_path)
            .cloned();
        let is_dir = entry.as_ref().map(|e| e.is_dir).unwrap_or_else(|| {
            if self.ssh_connection.is_some() {
                target_path == self.current_dir.as_path()
            } else {
                std::fs::metadata(target_path)
                    .map(|m| m.is_dir())
                    .unwrap_or(false)
            }
        });
        self.open_editor_target(target_path.to_path_buf(), false, is_dir)
    }

    fn open_editor_target(
        &mut self,
        target_path: PathBuf,
        is_current: bool,
        is_dir: bool,
    ) -> Result<()> {
        if is_current && !self.shell_open_available() {
            let message = self.shell_unavailable_message();
            self.notify(NotificationLevel::Info, message);
            return Ok(());
        }
        let (rows, cols) = self.terminal_dimensions();
        let key = TerminalKey::new(self.backend_instance_id, target_path.clone());
        if self.terminals.contains_key(&key) {
            self.active_terminal = Some(key);
            self.focus = Focus::Terminal;
            return Ok(());
        }
        let (remote_command, pty_command, description) =
            if let Some(spec) = self.ssh_connection.clone() {
                let remote = if is_current {
                    ssh::remote_shell_command(
                        &self.current_dir,
                        self.config.storage.ssh.shell_command.as_deref(),
                    )
                } else if !is_dir {
                    ssh::remote_editor_command(
                        &self.current_dir,
                        self.config.storage.ssh.editor_command.as_deref(),
                        &target_path,
                    )
                } else {
                    return Ok(());
                };
                let pty = spec.local_pty_command(&remote);
                let desc = if is_current {
                    format!(
                        "Shell [SSH {}]: {}",
                        spec.display_destination(),
                        self.current_dir.display()
                    )
                } else {
                    format!("Terminal [SSH {}]: {}", spec.display_destination(), remote)
                };
                (remote, pty, desc)
            } else {
                let command = if is_current {
                    std::env::var("SHELL")
                        .ok()
                        .filter(|value| !value.is_empty())
                        .unwrap_or_else(|| "/bin/bash".to_string())
                } else if !is_dir {
                    let editor = self
                        .config
                        .editor_command
                        .clone()
                        .or_else(|| std::env::var("EDITOR").ok())
                        .unwrap_or_else(|| "vim".to_string());
                    format!("{} \"{}\"", editor, target_path.to_string_lossy())
                } else {
                    return Ok(());
                };
                let desc = if is_current {
                    format!("Shell: {}", self.current_dir.display())
                } else {
                    format!("Terminal: {}", command)
                };
                (command.clone(), command, desc)
            };
        let kind = TaskKind::Terminal {
            path: target_path.clone(),
            command: remote_command,
        };
        let cwd = self.current_dir.clone();
        self.start_terminal_task(
            kind,
            description,
            target_path,
            pty_command,
            cwd,
            rows,
            cols,
            true,
        )?;
        Ok(())
    }

    pub fn start_path_input(&mut self) {
        self.notify_clear();
        self.input_mode = InputMode::Path;
        self.input_value = self.current_path_for_input();
        self.path_cursor = self.input_value.len();
        self.path_error = None;
        self.path_suggestions.clear();
        self.path_suggestion_index = None;
        self.path_suggestions_loading = false;
        self.request_path_suggestions();
    }

    pub fn cancel_path_suggestions(&mut self) {
        if let Some(token) = self.path_suggestion_cancel.take() {
            token.cancel();
        }
        self.path_suggestion_request_id = self.path_suggestion_request_id.wrapping_add(1);
        self.path_suggestions.clear();
        self.path_suggestion_index = None;
        self.path_suggestions_loading = false;
    }

    pub fn cancel_path_input(&mut self) {
        self.cancel_path_suggestions();
        self.input_mode = InputMode::Normal;
        self.input_value.clear();
        self.path_cursor = 0;
        self.path_error = None;
    }

    pub fn finish_path_input(&mut self) {
        self.cancel_path_suggestions();
        self.input_mode = InputMode::Normal;
        self.input_value.clear();
        self.path_cursor = 0;
        self.path_error = None;
        self.view_mode = ViewMode::Explorer;
        self.focus = Focus::Explorer;
        self.slideshow_active = false;
    }

    pub async fn submit_path_input(&mut self, target: String) -> Result<()> {
        match self.navigate_to(&target).await {
            Ok(()) => {
                self.finish_path_input();
                Ok(())
            }
            Err(error) => {
                self.path_error = Some(format!("{:#}", error));
                Err(error)
            }
        }
    }

    pub fn path_input_changed(&mut self) {
        self.path_error = None;
        self.path_suggestion_index = None;
        self.request_path_suggestions();
    }

    pub fn request_path_suggestions(&mut self) {
        self.request_suggestions_for(self.input_value.clone());
    }

    pub fn action_destination_changed(&mut self) {
        self.path_error = None;
        if self.action_destination_focused() {
            self.request_suggestions_for(self.action_inputs[0].clone());
        } else {
            self.cancel_path_suggestions();
        }
    }

    pub fn action_destination_focused(&self) -> bool {
        self.input_mode == InputMode::Action
            && self.action_focus_idx == 0
            && !self.action_inputs.is_empty()
            && self
                .pending_action
                .as_ref()
                .and_then(|a| a.operation_kind().ok().flatten())
                .is_some_and(|op| {
                    matches!(op, BackendOperationKind::Copy | BackendOperationKind::Move)
                })
    }

    pub(crate) fn uri_completion_target(
        &self,
        input: &str,
    ) -> Option<(
        Arc<dyn StorageBackend>,
        crate::tui::path_input::PathQuery,
        bool,
    )> {
        let scheme_len = if input.starts_with("ssh://") || input.starts_with("od://") {
            if input.starts_with("ssh://") {
                6
            } else {
                5
            }
        } else if input.starts_with("rc://") {
            5
        } else {
            return None;
        };
        let rest = &input[scheme_len..];
        let (prefix, partial) = match rest.rfind('/') {
            Some(index) => (&input[..scheme_len + index + 1], &rest[index + 1..]),
            None if input.starts_with("od://") => ("od://", rest),
            None => return None,
        };
        if input.starts_with("ssh://") {
            let (dest, path) = ssh::parse_ssh_uri(input).ok()?;
            let (_, dir) = ssh::parse_ssh_uri(prefix).ok()?;
            let spec =
                SshConnectionSpec::from_destination(dest, &self.ssh_cli, &self.config.storage.ssh)
                    .ok()?;
            let backend: Arc<dyn StorageBackend> = Arc::new(SshBackend::deferred_noninteractive(
                spec,
                &self.config.storage.ssh,
            ));
            let decoded = path?;
            let partial = decoded.rsplit('/').next().unwrap_or("").to_string();
            return Some((
                backend,
                crate::tui::path_input::PathQuery {
                    actual_dir: PathBuf::from(dir?),
                    partial,
                    display_prefix: prefix.to_string(),
                },
                true,
            ));
        }
        let opened = open_non_ssh_location_impl(prefix, &self.config).ok()?;
        Some((
            opened.backend,
            crate::tui::path_input::PathQuery {
                actual_dir: opened.start_path,
                partial: partial.to_string(),
                display_prefix: prefix.to_string(),
            },
            false,
        ))
    }

    fn request_suggestions_for(&mut self, input: String) {
        if let Some(token) = self.path_suggestion_cancel.take() {
            token.cancel();
        }
        let request_id = self.path_suggestion_request_id.wrapping_add(1);
        self.path_suggestion_request_id = request_id;
        self.path_suggestion_index = None;
        self.path_suggestions.clear();
        self.path_suggestions_loading = false;

        if input.is_empty() {
            if self.input_mode == InputMode::Path {
                self.path_suggestions = recent_path_suggestions(&self.recent_paths);
            } else if self.action_destination_focused() && WORKSPACE_TABS_ENABLED {
                self.path_suggestions = self
                    .tabs
                    .iter()
                    .map(|tab| PathSuggestion {
                        value: tab_label(tab.id, &tab.backend_label),
                        is_dir: true,
                    })
                    .collect();
            }
            return;
        }

        if input.starts_with("tab://") {
            if !WORKSPACE_TABS_ENABLED || input["tab://".len()..].contains('/') {
                return;
            }
            self.path_suggestions = self
                .tabs
                .iter()
                .map(|tab| PathSuggestion {
                    value: tab_label(tab.id, &tab.backend_label),
                    is_dir: true,
                })
                .filter(|item| item.value.starts_with(&input))
                .collect();
            return;
        }

        if input.starts_with("ssh://") && !input["ssh://".len()..].contains('/') {
            let config_path = std::env::var_os("HOME")
                .map(PathBuf::from)
                .map(|home| home.join(".ssh").join("config"));
            if let Some(tx) = self.event_tx.clone() {
                let token = CancellationToken::new();
                self.path_suggestion_cancel = Some(token.clone());
                self.path_suggestions_loading = true;
                tokio::spawn(async move {
                    let child = token.child_token();
                    let work = async move {
                        tokio::task::spawn_blocking(move || {
                            let text =
                                config_path.and_then(|path| std::fs::read_to_string(path).ok());
                            ssh_host_suggestions(&input, text.as_deref())
                        })
                        .await
                        .map_err(|error| error.to_string())
                    };
                    if let Some(result) =
                        bounded_completion(&token, &child, Duration::from_secs(3), work).await
                    {
                        if !token.is_cancelled() {
                            let _ = tx
                                .send(crate::tui::events::TuiEvent::Backend(
                                    crate::tui::events::BackendEvent::PathSuggestions {
                                        request_id,
                                        result,
                                    },
                                ))
                                .await;
                        }
                    }
                });
            } else {
                let config_text = config_path.and_then(|path| std::fs::read_to_string(path).ok());
                self.path_suggestions = ssh_host_suggestions(&input, config_text.as_deref());
            }
            return;
        }

        let home = self.path_input_home();
        let mut backend = Arc::clone(&self.backend);
        let mut is_local_fs =
            self.ssh_connection.is_none() && self.backend.kind() == BackendKind::Local;
        let mut ssh_uri = false;
        let mut open_onedrive_backend = false;
        let query = if input.starts_with("tab://") {
            if !WORKSPACE_TABS_ENABLED {
                return;
            }
            let Ok((id, suffix)) = parse_tab_path(&input) else {
                return;
            };
            let Some((index, tab)) = self.tabs.iter().enumerate().find(|(_, tab)| tab.id == id)
            else {
                return;
            };
            backend = Arc::clone(&tab.backend);
            if backend.kind() == BackendKind::Ssh {
                let Some(spec) = tab.ssh_connection.clone() else {
                    return;
                };
                backend = Arc::new(SshBackend::deferred_noninteractive(
                    spec,
                    &self.config.storage.ssh,
                ));
            }
            is_local_fs = backend.kind() == BackendKind::Local;
            let base = if index == self.active_tab {
                &self.current_dir
            } else {
                &tab.current_dir
            };
            let relative = if suffix.is_empty() { "./" } else { suffix };
            let Some(mut query) = build_path_query(relative, base, None) else {
                return;
            };
            let authority_end = input["tab://".len()..].find('/').unwrap() + "tab://".len() + 1;
            let prefix = &input[..authority_end];
            if suffix.is_empty() {
                query.display_prefix.clear();
            }
            query.display_prefix = format!("{}{}", prefix, query.display_prefix);
            Some(query)
        } else if let Some(rest) = input.strip_prefix("od://") {
            let (dir, partial) = rest
                .rsplit_once('/')
                .map_or(("", rest), |(dir, partial)| (dir, partial));
            let display_prefix = if dir.is_empty() {
                "od://".to_string()
            } else {
                format!("od://{dir}/")
            };
            is_local_fs = false;
            open_onedrive_backend = true;
            Some(crate::tui::path_input::PathQuery {
                actual_dir: PathBuf::from("/").join(dir),
                partial: partial.to_string(),
                display_prefix,
            })
        } else if input.starts_with("ssh://") || input.starts_with("rc://") {
            let Some((uri_backend, query, is_ssh)) = self.uri_completion_target(&input) else {
                return;
            };
            backend = uri_backend;
            is_local_fs = false;
            ssh_uri = is_ssh;
            Some(query)
        } else {
            if backend.kind() == BackendKind::Ssh {
                let Some(spec) = self.ssh_connection.clone() else {
                    return;
                };
                backend = Arc::new(SshBackend::deferred_noninteractive(
                    spec,
                    &self.config.storage.ssh,
                ));
            }
            build_path_query(&input, &self.current_dir, home.as_deref())
        };
        let Some(query) = query else {
            return;
        };
        let Some(tx) = self.event_tx.clone() else {
            if is_local_fs {
                match local_path_suggestions(&query) {
                    Ok(suggestions) => self.path_suggestions = suggestions,
                    Err(error) => {
                        log::debug!("Path completion failed: {}", error);
                    }
                }
            }
            return;
        };
        self.path_suggestions_loading = true;
        let token = CancellationToken::new();
        self.path_suggestion_cancel = Some(token.clone());
        let config = self.config.clone();
        tokio::spawn(async move {
            let debounce_ms = if is_local_fs { 70 } else { 120 };
            tokio::select! {
                _ = tokio::time::sleep(Duration::from_millis(debounce_ms)) => {}
                _ = token.cancelled() => return,
            }
            if token.is_cancelled() {
                return;
            }
            let work_cancel = token.child_token();
            let work = async {
                if is_local_fs {
                    let query_for_job = query.clone();
                    match tokio::task::spawn_blocking(move || {
                        local_path_suggestions(&query_for_job)
                    })
                    .await
                    {
                        Ok(result) => result,
                        Err(error) => Err(format!("Path completion failed: {}", error)),
                    }
                } else {
                    let backend = if open_onedrive_backend {
                        match tokio::task::spawn_blocking(move || {
                            open_non_ssh_location_impl("od://", &config)
                        })
                        .await
                        {
                            Ok(Ok(opened)) => opened.backend,
                            Ok(Err(error)) => return Err(format!("{:#}", error)),
                            Err(error) => {
                                return Err(format!("Completion setup failed: {}", error))
                            }
                        }
                    } else {
                        backend
                    };
                    match backend
                        .list_directory_cancellable(&query.actual_dir, work_cancel.clone())
                        .await
                    {
                        Ok(entries) => {
                            let mut suggestions = backend_path_suggestions(&query, &entries);
                            if ssh_uri {
                                for suggestion in &mut suggestions {
                                    if let Some(suffix) =
                                        suggestion.value.strip_prefix(&query.display_prefix)
                                    {
                                        suggestion.value = format!(
                                            "{}{}",
                                            query.display_prefix,
                                            suffix.replace('%', "%25")
                                        );
                                    }
                                }
                            }
                            Ok(suggestions)
                        }
                        Err(error) => {
                            if crate::core::onedrive::is_suppressed_token_error(&error) {
                                Ok(Vec::new())
                            } else {
                                let text = format!("{:#}", error);
                                let lower = text.to_ascii_lowercase();
                                if lower.contains("no such file") || lower.contains("not found") {
                                    Ok(Vec::new())
                                } else {
                                    Err(text)
                                }
                            }
                        }
                    }
                }
            };
            let Some(result) =
                bounded_completion(&token, &work_cancel, Duration::from_secs(3), work).await
            else {
                return;
            };
            if token.is_cancelled() {
                return;
            }
            let _ = tx
                .send(crate::tui::events::TuiEvent::Backend(
                    crate::tui::events::BackendEvent::PathSuggestions { request_id, result },
                ))
                .await;
        });
    }

    pub fn apply_path_suggestions_event(
        &mut self,
        request_id: u64,
        result: std::result::Result<Vec<PathSuggestion>, String>,
    ) {
        if request_id != self.path_suggestion_request_id {
            return;
        }
        self.path_suggestion_cancel = None;
        self.path_suggestions_loading = false;
        match result {
            Ok(suggestions) => {
                self.path_suggestions = suggestions;
                self.path_suggestion_index = None;
            }
            Err(error) => {
                self.path_suggestions.clear();
                self.path_suggestion_index = None;
                self.path_error = Some(format!("Cannot list directory: {}", error));
            }
        }
    }

    pub fn move_path_suggestion(&mut self, delta: isize) {
        if self.path_suggestions.is_empty() {
            self.path_suggestion_index = None;
            return;
        }

        let len = self.path_suggestions.len() as isize;
        let index = match self.path_suggestion_index {
            Some(current) => (current as isize + delta).rem_euclid(len) as usize,
            None => {
                if delta >= 0 {
                    0
                } else {
                    (len - 1) as usize
                }
            }
        };
        self.path_suggestion_index = Some(index);
    }

    pub fn complete_action_destination(&mut self) {
        let suggestion = self
            .path_suggestion_index
            .and_then(|index| self.path_suggestions.get(index))
            .or_else(|| self.path_suggestions.first())
            .cloned();
        if let Some(suggestion) = suggestion {
            self.action_inputs[0] = suggestion.value;
            self.action_destination_changed();
        }
    }

    pub fn selected_path_target(&self) -> String {
        self.path_suggestion_index
            .and_then(|index| self.path_suggestions.get(index))
            .map(|suggestion| suggestion.value.clone())
            .unwrap_or_else(|| self.input_value.clone())
    }

    pub fn complete_path(&mut self) {
        let suggestion = self
            .path_suggestion_index
            .and_then(|index| self.path_suggestions.get(index))
            .or_else(|| self.path_suggestions.first())
            .cloned();
        let Some(suggestion) = suggestion else {
            return;
        };
        self.input_value = suggestion.value;
        self.path_cursor = self.input_value.len();
        self.path_error = None;
        self.request_path_suggestions();
    }

    pub fn path_cursor_left(&mut self) {
        self.path_cursor = prev_char_boundary(&self.input_value, self.path_cursor);
    }

    pub fn path_cursor_right(&mut self) {
        self.path_cursor = next_char_boundary(&self.input_value, self.path_cursor);
    }

    pub fn path_cursor_home(&mut self) {
        self.path_cursor = 0;
    }

    pub fn path_cursor_end(&mut self) {
        self.path_cursor = self.input_value.len();
    }

    pub fn path_insert_text(&mut self, text: &str) {
        let cursor = clamp_char_boundary(&self.input_value, self.path_cursor);
        self.input_value.insert_str(cursor, text);
        self.path_cursor = cursor + text.len();
        self.path_input_changed();
    }

    pub fn path_backspace(&mut self) {
        let cursor = clamp_char_boundary(&self.input_value, self.path_cursor);
        let previous = prev_char_boundary(&self.input_value, cursor);
        if previous != cursor {
            self.input_value.drain(previous..cursor);
            self.path_cursor = previous;
            self.path_input_changed();
        }
    }

    pub fn path_delete(&mut self) {
        let cursor = clamp_char_boundary(&self.input_value, self.path_cursor);
        let next = next_char_boundary(&self.input_value, cursor);
        if next != cursor {
            self.input_value.drain(cursor..next);
            self.path_cursor = cursor;
            self.path_input_changed();
        }
    }

    pub fn path_clear(&mut self) {
        self.input_value.clear();
        self.path_cursor = 0;
        self.path_input_changed();
    }

    pub fn path_delete_word(&mut self) {
        let cursor = clamp_char_boundary(&self.input_value, self.path_cursor);
        if cursor == 0 {
            return;
        }
        let mut start = cursor;
        while start > 0 {
            let previous = prev_char_boundary(&self.input_value, start);
            let ch = self.input_value[previous..start].chars().next();
            if !ch.map(|c| c.is_whitespace()).unwrap_or(false) {
                break;
            }
            start = previous;
        }
        while start > 0 {
            let previous = prev_char_boundary(&self.input_value, start);
            let ch = self.input_value[previous..start].chars().next();
            if ch.map(|c| c.is_whitespace()).unwrap_or(false) {
                break;
            }
            start = previous;
        }
        self.input_value.drain(start..cursor);
        self.path_cursor = start;
        self.path_input_changed();
    }

    pub fn path_input_cursor_layout(&self, width: usize) -> (String, String, String) {
        input_cursor_layout(&self.input_value, self.path_cursor, width)
    }

    pub fn open_file_info_for_path(&mut self, path: PathBuf) {
        self.file_info_request_id = self.file_info_request_id.wrapping_add(1);
        let request_id = self.file_info_request_id;
        self.file_info = Some(crate::tui::components::file_info::FileInfoState {
            request_id,
            path: path.clone(),
            state: crate::tui::components::file_info::FileInfoLoadState::Loading,
            scroll: 0,
        });
        if let Some(tx) = self.event_tx.clone() {
            let backend = Arc::clone(&self.backend);
            tokio::spawn(async move {
                let result = backend
                    .get_file_info(&path)
                    .await
                    .map_err(|error| error.to_string());
                let _ = tx
                    .send(crate::tui::events::TuiEvent::Backend(
                        crate::tui::events::BackendEvent::FileInfoLoaded {
                            request_id,
                            path,
                            result,
                        },
                    ))
                    .await;
            });
        }
    }

    pub fn reload_file_info(&mut self) {
        if let Some(path) = self.file_info.as_ref().map(|state| state.path.clone()) {
            self.open_file_info_for_path(path);
        }
    }

    pub fn apply_file_info_event(
        &mut self,
        request_id: u64,
        path: PathBuf,
        result: std::result::Result<crate::core::FileInfo, String>,
    ) {
        let Some(state) = self.file_info.as_mut() else {
            return;
        };
        if state.request_id != request_id || state.path != path {
            return;
        }
        state.scroll = 0;
        state.state = match result {
            Ok(info) => crate::tui::components::file_info::FileInfoLoadState::Loaded(info),
            Err(error) => crate::tui::components::file_info::FileInfoLoadState::Error(error),
        };
    }

    pub fn selected_action_paths(&self) -> Vec<PathBuf> {
        if !self.selected_paths.is_empty() {
            let mut paths: Vec<PathBuf> = self.selected_paths.iter().cloned().collect();
            paths.sort();
            return paths;
        }
        if self.view_mode == ViewMode::Duplicates && !self.duplicate_marks.is_empty() {
            let mut paths: Vec<PathBuf> = self
                .duplicate_marks
                .keys()
                .map(|file| file.path.clone())
                .collect();
            paths.sort();
            return paths;
        }
        self.current_preview_path().into_iter().collect()
    }

    pub fn action_disabled_reason(&self, action: &ActionConfig) -> Option<String> {
        if let Some(error) = action.validation_error() {
            return Some(error);
        }
        let kind = self.backend.kind();
        let caps = self.backend.capabilities();
        if action.is_backend_operation() {
            let Ok(Some(operation)) = action.operation_kind() else {
                return Some("Unknown backend operation".to_string());
            };
            if !action.backends_allowed(kind) {
                return Some(format!(
                    "{} is not enabled for {}",
                    action.name,
                    kind.label()
                ));
            }
            let supported = match operation {
                BackendOperationKind::Copy => caps.copy,
                BackendOperationKind::Move => caps.move_items,
                BackendOperationKind::Rename => caps.rename,
                BackendOperationKind::Mkdir => caps.create_dir,
                BackendOperationKind::Delete => caps.recursive_delete,
                BackendOperationKind::Chmod => caps.chmod,
                BackendOperationKind::Chown => caps.chown,
            };
            if !supported {
                return Some(format!(
                    "{} is not supported on {}",
                    operation.as_str(),
                    kind.label()
                ));
            }
            if action.elevation == ElevationMode::Sudo && !caps.elevation {
                return Some(format!("Elevation is not supported on {}", kind.label()));
            }
            let count = self.selected_action_paths().len();
            match operation {
                BackendOperationKind::Mkdir => {}
                BackendOperationKind::Rename if count != 1 => {
                    return Some("Rename requires exactly one selected item".to_string());
                }
                _ if count == 0 => {
                    return Some("No selection".to_string());
                }
                _ => {}
            }
            None
        } else {
            if !caps.shell || !matches!(kind, BackendKind::Local | BackendKind::Ssh) {
                return Some(format!("Shell action is not available on {}", kind.label()));
            }
            if !action.backends_allowed(kind) {
                return Some(format!(
                    "{} is not enabled for {}",
                    action.name,
                    kind.label()
                ));
            }
            if action.elevation == ElevationMode::Sudo && !caps.elevation {
                return Some(format!("Elevation is not supported on {}", kind.label()));
            }
            if self.selected_action_paths().is_empty() {
                return Some("No selection".to_string());
            }
            None
        }
    }

    pub fn backend_operation_preview(
        &self,
        action: &ActionConfig,
        inputs: &[String],
        elevated: bool,
    ) -> String {
        let Ok(Some(operation)) = action.operation_kind() else {
            return "Unknown backend operation".to_string();
        };
        let sources = self.selected_action_paths();
        let first = inputs.first().map(|s| s.trim()).unwrap_or("");
        let destination = if first.is_empty() {
            self.current_dir.display().to_string()
        } else {
            first.to_string()
        };
        let mut summary = match operation {
            BackendOperationKind::Copy => {
                format!("Copy {} item(s) -> {}", sources.len(), destination)
            }
            BackendOperationKind::Move => {
                format!("Move {} item(s) -> {}", sources.len(), destination)
            }
            BackendOperationKind::Rename => {
                let src = sources
                    .first()
                    .map(|p| p.display().to_string())
                    .unwrap_or_else(|| "(none)".to_string());
                format!("Rename \"{}\" -> \"{}\"", src, first)
            }
            BackendOperationKind::Mkdir => format!("Create directory {}", destination),
            BackendOperationKind::Delete => format!(
                "Delete {} item(s){}",
                sources.len(),
                if action.recursive { " (recursive)" } else { "" }
            ),
            BackendOperationKind::Chmod => format!(
                "Change mode {} on {} item(s){}",
                if first.is_empty() { "(mode)" } else { first },
                sources.len(),
                if action.recursive { " (recursive)" } else { "" }
            ),
            BackendOperationKind::Chown => {
                let owner = inputs.first().map(|s| s.trim()).unwrap_or("");
                let group = inputs.get(1).map(|s| s.trim()).unwrap_or("");
                let spec = match (owner.is_empty(), group.is_empty()) {
                    (false, false) => format!("{}:{}", owner, group),
                    (false, true) => owner.to_string(),
                    (true, false) => format!(":{}", group),
                    (true, true) => "(owner/group)".to_string(),
                };
                format!(
                    "Change owner {} on {} item(s){}",
                    spec,
                    sources.len(),
                    if action.recursive { " (recursive)" } else { "" }
                )
            }
        };
        summary.push_str(&format!("\nBackend: {}", self.backend.kind().label()));
        if elevated {
            summary.push_str("\nExecution: sudo (PTY)");
        }
        summary
    }

    fn resolve_action_path(&self, raw: &str) -> Result<PathBuf> {
        let raw = raw.trim();
        if raw.starts_with("tab://") {
            anyhow::ensure!(
                WORKSPACE_TABS_ENABLED,
                "tab:// navigation is disabled in this release"
            );
            return Ok(self.resolve_tab_destination(raw)?.2);
        }
        if raw.starts_with("ssh://") {
            let (_, path) = ssh::parse_ssh_uri(raw)?;
            let path = PathBuf::from(path.unwrap_or_else(|| ".".to_string()));
            anyhow::ensure!(
                !path
                    .components()
                    .any(|part| matches!(part, std::path::Component::ParentDir)),
                "Destination path must not contain '..'"
            );
            return Ok(path);
        }
        if raw.starts_with("od://") || raw.starts_with("rc://") {
            let opened = open_non_ssh_location(raw, &self.config)?;
            anyhow::ensure!(
                !opened
                    .start_path
                    .components()
                    .any(|part| matches!(part, std::path::Component::ParentDir)),
                "Destination path must not contain '..'"
            );
            return Ok(opened.start_path);
        }
        anyhow::ensure!(!raw.contains("://"), "Destination URI requires an open tab");
        if raw.is_empty() {
            return Ok(self.current_dir.clone());
        }
        if raw == "~" {
            if let Some(home) = &self.ssh_home {
                return Ok(home.clone());
            }
            return Ok(crate::core::expand_path(std::path::Path::new(raw)));
        }
        if let Some(rest) = raw.strip_prefix("~/") {
            if let Some(home) = &self.ssh_home {
                return Ok(home.join(rest));
            }
            return Ok(crate::core::expand_path(std::path::Path::new(raw)));
        }
        let path = PathBuf::from(raw);
        if path.is_absolute() {
            Ok(path)
        } else {
            Ok(self.current_dir.join(path))
        }
    }

    fn resolve_tab_destination(
        &self,
        raw: &str,
    ) -> Result<(u64, Arc<dyn StorageBackend>, PathBuf, bool)> {
        anyhow::ensure!(
            WORKSPACE_TABS_ENABLED,
            "tab:// destinations are disabled in this release"
        );
        let (id, suffix) = parse_tab_path(raw).map_err(anyhow::Error::msg)?;
        let (index, tab) = self
            .tabs
            .iter()
            .enumerate()
            .find(|(_, tab)| tab.id == id)
            .context("Destination tab no longer exists")?;
        let base = if index == self.active_tab {
            &self.current_dir
        } else {
            &tab.current_dir
        };
        Ok((
            id,
            Arc::clone(&tab.backend),
            base.join(suffix),
            tab.backend_instance_id == self.backend_instance_id,
        ))
    }

    fn parse_backend_operation_inputs(
        &self,
        action: &ActionConfig,
        inputs: &[String],
    ) -> Result<(
        BackendOperationKind,
        Vec<PathBuf>,
        Option<PathBuf>,
        FileOperationArgs,
    )> {
        let operation = action
            .operation_kind()
            .map_err(|e| anyhow::anyhow!(e))?
            .ok_or_else(|| anyhow::anyhow!("Action is not a backend operation"))?;
        let sources = self.selected_action_paths();
        let first = inputs
            .first()
            .map(|s| s.trim().to_string())
            .unwrap_or_default();
        let second = inputs
            .get(1)
            .map(|s| s.trim().to_string())
            .unwrap_or_default();
        let mut args = FileOperationArgs {
            mode: None,
            owner: None,
            group: None,
            recursive: action.recursive,
            overwrite: action.overwrite,
        };
        let destination = match operation {
            BackendOperationKind::Copy | BackendOperationKind::Move => {
                if sources.is_empty() {
                    anyhow::bail!("No items selected");
                }
                Some(self.resolve_action_path(&first)?)
            }
            BackendOperationKind::Rename => {
                if sources.len() != 1 {
                    anyhow::bail!("Rename requires exactly one selected item");
                }
                if first.is_empty() {
                    anyhow::bail!("Rename requires a new name");
                }
                if first == "." || first == ".." || first.contains('/') || first.contains('\\') {
                    anyhow::bail!("New name must not contain path separators");
                }
                let parent = sources[0]
                    .parent()
                    .map(|p| p.to_path_buf())
                    .unwrap_or_else(|| self.current_dir.clone());
                Some(parent.join(&first))
            }
            BackendOperationKind::Mkdir => {
                if first.is_empty() {
                    anyhow::bail!("Create directory requires a directory name");
                }
                Some(self.resolve_action_path(&first)?)
            }
            BackendOperationKind::Delete => {
                if sources.is_empty() {
                    anyhow::bail!("No items selected");
                }
                None
            }
            BackendOperationKind::Chmod => {
                if sources.is_empty() {
                    anyhow::bail!("No items selected");
                }
                let raw = first.trim_start_matches("0o").trim_start_matches("0O");
                if raw.len() < 3 || raw.len() > 4 || !raw.chars().all(|c| matches!(c, '0'..='7')) {
                    anyhow::bail!("Mode must be 3 or 4 octal digits (e.g. 0644)");
                }
                let mode = u32::from_str_radix(raw, 8)
                    .map_err(|_| anyhow::anyhow!("Invalid octal mode"))?;
                args.mode = Some(mode & 0o7777);
                None
            }
            BackendOperationKind::Chown => {
                if sources.is_empty() {
                    anyhow::bail!("No items selected");
                }
                if !first.is_empty() {
                    args.owner = Some(first);
                }
                if !second.is_empty() {
                    args.group = Some(second);
                }
                if args.owner.is_none() && args.group.is_none() {
                    anyhow::bail!("Chown requires an owner or group");
                }
                None
            }
        };
        Ok((operation, sources, destination, args))
    }

    pub(crate) fn build_privileged_operation_command(
        &self,
        operation: BackendOperationKind,
        sources: &[PathBuf],
        destination: Option<&PathBuf>,
        args: &FileOperationArgs,
    ) -> Result<String> {
        let quote = |p: &PathBuf| ssh::shell_quote(&p.to_string_lossy());
        let quoted_sources = sources.iter().map(&quote).collect::<Vec<_>>().join(" ");
        let command = match operation {
            BackendOperationKind::Copy => {
                let dest =
                    destination.ok_or_else(|| anyhow::anyhow!("copy requires a destination"))?;
                let flags = if args.overwrite { "-a" } else { "-a -n" };
                format!("cp {} -- {} {}", flags, quoted_sources, quote(dest))
            }
            BackendOperationKind::Move => {
                let dest =
                    destination.ok_or_else(|| anyhow::anyhow!("move requires a destination"))?;
                format!("mv -- {} {}", quoted_sources, quote(dest))
            }
            BackendOperationKind::Rename => {
                let dest =
                    destination.ok_or_else(|| anyhow::anyhow!("rename requires a destination"))?;
                let src = sources
                    .first()
                    .ok_or_else(|| anyhow::anyhow!("rename requires a source"))?;
                format!("mv -- {} {}", quote(src), quote(dest))
            }
            BackendOperationKind::Mkdir => {
                let dest =
                    destination.ok_or_else(|| anyhow::anyhow!("mkdir requires a destination"))?;
                format!("mkdir -p -- {}", quote(dest))
            }
            BackendOperationKind::Delete => {
                let flags = if args.recursive { "-rf" } else { "-f" };
                format!("rm {} -- {}", flags, quoted_sources)
            }
            BackendOperationKind::Chmod => {
                let mode = args
                    .mode
                    .ok_or_else(|| anyhow::anyhow!("chmod requires a mode"))?;
                let recursive = if args.recursive { "-R " } else { "" };
                format!("chmod {}{:04o} -- {}", recursive, mode, quoted_sources)
            }
            BackendOperationKind::Chown => {
                let owner = args.owner.as_deref().unwrap_or("");
                let group = args.group.as_deref().unwrap_or("");
                let spec = match (owner.is_empty(), group.is_empty()) {
                    (false, false) => format!("{}:{}", owner, group),
                    (false, true) => owner.to_string(),
                    (true, false) => format!(":{}", group),
                    (true, true) => anyhow::bail!("chown requires an owner or group"),
                };
                let recursive = if args.recursive { "-R " } else { "" };
                format!(
                    "chown {}{} -- {}",
                    recursive,
                    ssh::shell_quote(&spec),
                    quoted_sources
                )
            }
        };
        Ok(command)
    }

    fn execute_backend_operation(
        &mut self,
        action: &ActionConfig,
        args: &[String],
        elevated: bool,
    ) -> Result<()> {
        let raw = args.first().map(|s| s.trim()).unwrap_or("");
        let target = if raw.starts_with("tab://") {
            anyhow::ensure!(
                WORKSPACE_TABS_ENABLED,
                "tab:// destinations are disabled in this release"
            );
            let (id, backend, path, _) = self.resolve_tab_destination(raw)?;
            Some((Some(id), backend, path))
        } else if raw.starts_with("ssh://") {
            let (dest, _) = ssh::parse_ssh_uri(raw)?;
            let spec =
                SshConnectionSpec::from_destination(dest, &self.ssh_cli, &self.config.storage.ssh)?;
            let same = self
                .ssh_connection
                .as_ref()
                .is_some_and(|current| current.scope_id() == spec.scope_id());
            let backend: Arc<dyn StorageBackend> = if same {
                Arc::clone(&self.backend)
            } else {
                Arc::new(SshBackend::deferred(
                    spec,
                    &self.config.storage.ssh,
                    self.ssh_auth.clone(),
                ))
            };
            Some((None, backend, self.resolve_action_path(raw)?))
        } else if raw.starts_with("od://") || raw.starts_with("rc://") {
            let opened = open_non_ssh_location(raw, &self.config)?;
            let same = self.backend.kind() == opened.backend.kind()
                && self.backend.scope_id() == opened.backend.scope_id();
            let backend = if same {
                Arc::clone(&self.backend)
            } else {
                opened.backend
            };
            Some((None, backend, self.resolve_action_path(raw)?))
        } else {
            None
        };
        let (operation, sources, destination, op_args) =
            self.parse_backend_operation_inputs(action, args)?;
        if let Some((tab_id, target, directory)) = target {
            anyhow::ensure!(
                matches!(
                    operation,
                    BackendOperationKind::Copy | BackendOperationKind::Move
                ),
                "URI destinations are supported only for copy and move"
            );
            anyhow::ensure!(
                !elevated,
                "Elevation is not supported for safe tab transfers"
            );
            anyhow::ensure!(
                operation != BackendOperationKind::Copy || op_args.recursive,
                "Safe tab copies require recursive mode"
            );
            anyhow::ensure!(
                target.supports_transfer_write(),
                "Destination backend does not support safe exclusive creation"
            );
            let count = sources.len();
            let kind = TaskKind::FileOperation {
                operation,
                sources,
                destination: Some(directory.clone()),
                args: op_args,
                privileged: false,
                pty_path: None,
            };
            let (id, _) = self.task_manager.add_task(
                kind,
                format!("{}: {} item(s)", action.name, count),
                self.current_dir.clone(),
            );
            self.remember_queued_backend(id);
            if let Some(tab_id) = tab_id {
                self.task_destinations.insert(id, tab_id);
            }
            self.pending_transfers.insert(
                id,
                TabTransfer {
                    destination: target,
                    directory,
                    move_items: operation == BackendOperationKind::Move,
                },
            );
            self.task_manager.scan_queue.push_back(id);
            self.pump_tasks();
            return Ok(());
        }
        if elevated && !self.backend.capabilities().elevation {
            anyhow::bail!(
                "Elevation is not supported on {}",
                self.backend.kind().label()
            );
        }
        if elevated {
            let fixed = self.build_privileged_operation_command(
                operation,
                &sources,
                destination.as_ref(),
                &op_args,
            )?;
            let effective = ssh::sudo_wrap_command(&fixed);
            let target = self
                .current_dir
                .join(format!("__op_{}", chrono::Local::now().timestamp_micros()));
            let cwd = self.current_dir.clone();
            let (rows, cols) = self.terminal_dimensions();
            let (pty_command, description) = if let Some(spec) = self.ssh_connection.clone() {
                let remote = ssh::remote_command_in_dir(&cwd, &effective);
                let pty = spec.local_pty_command(&remote);
                (
                    pty,
                    format!(
                        "Action [sudo] [SSH {}]: {}",
                        spec.display_destination(),
                        action.name
                    ),
                )
            } else {
                (effective.clone(), format!("Action [sudo]: {}", action.name))
            };
            let kind = TaskKind::FileOperation {
                operation,
                sources,
                destination,
                args: op_args,
                privileged: true,
                pty_path: Some(target.clone()),
            };
            self.start_terminal_task(
                kind,
                description,
                target,
                pty_command,
                cwd,
                rows,
                cols,
                true,
            )?;
        } else {
            let count = if operation == BackendOperationKind::Mkdir {
                1
            } else {
                sources.len()
            };
            let kind = TaskKind::FileOperation {
                operation,
                sources,
                destination,
                args: op_args,
                privileged: false,
                pty_path: None,
            };
            let description = format!("{}: {} item(s)", action.name, count);
            let cwd = self.current_dir.clone();
            let (id, _) = self.task_manager.add_task(kind, description, cwd);
            self.remember_queued_backend(id);
            self.task_manager.scan_queue.push_back(id);
            self.pump_tasks();
        }
        Ok(())
    }

    fn action_is_elevated(&self, action: &ActionConfig) -> bool {
        match action.elevation {
            crate::core::config::ElevationMode::Sudo => true,
            crate::core::config::ElevationMode::Optional => self.action_elevated_now,
            crate::core::config::ElevationMode::None => false,
        }
    }

    fn action_desc_with_flags(
        &self,
        _action: &ActionConfig,
        elevated: bool,
        interactive: bool,
    ) -> String {
        let mut flags = Vec::new();
        if elevated {
            flags.push("sudo");
        }
        if interactive {
            flags.push("interactive");
        }
        if flags.is_empty() {
            String::new()
        } else {
            format!(" [{}]", flags.join(","))
        }
    }

    pub fn execute_action_task(&mut self, action: &ActionConfig, args: &[String]) -> Result<()> {
        if let Some(reason) = self.action_disabled_reason(action) {
            anyhow::bail!(reason);
        }
        let elevated = self.action_is_elevated(action);
        self.action_elevated_now = false;
        if action.is_backend_operation() {
            return self.execute_backend_operation(action, args, elevated);
        }
        let selected = self.selected_action_paths();
        let commands =
            if action.command.contains("{source.") || action.command.contains("{destination.") {
                let sources = selected
                    .iter()
                    .map(|path| {
                        StorageLocation::new(
                            self.backend_instance_id,
                            self.backend.as_ref(),
                            path.clone(),
                        )
                    })
                    .collect::<Result<Vec<_>>>()?;
                let other_tabs: Vec<_> = self
                    .tabs
                    .iter()
                    .enumerate()
                    .filter(|(index, _)| *index != self.active_tab)
                    .map(|(_, tab)| tab)
                    .collect();
                let destination = if other_tabs.len() == 1 {
                    let tab = other_tabs[0];
                    Some(StorageLocation::new(
                        tab.backend_instance_id,
                        tab.backend.as_ref(),
                        tab.current_dir.clone(),
                    )?)
                } else {
                    None
                };
                ActionRunner::format_command_with_locations(
                    &action.command,
                    &sources,
                    destination.as_ref(),
                    self.backend_instance_id,
                    args,
                    action.bulk,
                    &action.separator,
                )?
            } else {
                ActionRunner::format_command(
                    &action.command,
                    &selected,
                    args,
                    action.bulk,
                    &action.separator,
                )?
            };
        if commands.is_empty() {
            return Ok(());
        }

        let needs_pty = commands.len() == 1 || action.interactive || elevated;
        if needs_pty {
            let target = self.current_dir.join(format!(
                "__action_{}",
                chrono::Local::now().timestamp_micros()
            ));
            let cwd = self.current_dir.clone();
            let (rows, cols) = self.terminal_dimensions();
            let interactive_pty = commands.len() > 1 || action.interactive;
            let raw_command = if commands.len() == 1 {
                commands[0].clone()
            } else {
                let mut script = String::new();
                for cmd in &commands {
                    let effective = if elevated {
                        ssh::sudo_wrap_command(cmd)
                    } else {
                        cmd.clone()
                    };
                    script.push_str(&format!(
                        "sh -c {} || exit $?\n",
                        ssh::shell_quote(&effective)
                    ));
                }
                script
            };
            let effective_command = if commands.len() == 1 && elevated {
                ssh::sudo_wrap_command(&raw_command)
            } else {
                raw_command
            };
            let (remote_command, pty_command, description) =
                if let Some(spec) = self.ssh_connection.clone() {
                    let remote = ssh::remote_command_in_dir(&cwd, &effective_command);
                    let pty = spec.local_pty_command(&remote);
                    let flags = self.action_desc_with_flags(action, elevated, interactive_pty);
                    let desc = format!(
                        "Action{} [SSH {}]: {}",
                        flags,
                        spec.display_destination(),
                        action.name
                    );
                    (remote, pty, desc)
                } else {
                    let flags = self.action_desc_with_flags(action, elevated, interactive_pty);
                    let desc = format!("Action{}: {}", flags, action.name);
                    (effective_command.clone(), effective_command.clone(), desc)
                };
            let kind = TaskKind::Action {
                path: target.clone(),
                name: action.name.clone(),
                command: remote_command,
            };
            let desc = if commands.len() > 1 {
                format!("{} ({} cmds)", description, commands.len())
            } else {
                description
            };
            self.start_terminal_task(kind, desc, target, pty_command, cwd, rows, cols, true)?;
        } else {
            let count = commands.len();
            let kind = TaskKind::BulkAction {
                name: action.name.clone(),
                commands,
            };
            let description = format!("Bulk Action: {} ({} cmds)", action.name, count);
            let cwd = self.current_dir.clone();
            if let Some(existing) = self.task_manager.find_active_duplicate(&kind) {
                self.notify(
                    NotificationLevel::Error,
                    format!("Task already running (id {})", existing),
                );
                return Ok(());
            }
            let (id, _) = self.task_manager.add_task(kind, description, cwd);
            self.remember_queued_backend(id);
            self.task_manager.scan_queue.push_back(id);
            self.pump_tasks();
        }
        Ok(())
    }

    pub fn execute_pending_action(&mut self) -> Result<()> {
        if let Some(action) = self.pending_action.clone() {
            let inputs = self.action_inputs.clone();
            self.execute_action_task(&action, &inputs)?;
            self.pending_action = None;
        }
        self.action_elevated_now = false;
        self.input_mode = InputMode::Normal;
        Ok(())
    }

    fn notify_task_failure(&mut self, task_id: TaskId, failure: &TaskFailure) {
        let description = self
            .task_manager
            .get(task_id)
            .map(|task| task.description.clone())
            .unwrap_or_default();
        let summary = failure.summary.lines().next().unwrap_or("").trim();
        let summary = if summary.chars().count() > 140 {
            let mut truncated: String = summary.chars().take(139).collect();
            truncated.push('…');
            truncated
        } else {
            summary.to_string()
        };
        self.notify(
            NotificationLevel::Error,
            format!("Task #{} ({}) failed: {}", task_id, description, summary),
        );
    }

    fn apply_task_event(&mut self, event: TaskEvent) -> bool {
        let finished = !matches!(&event.update, TaskUpdate::Progress(_));
        let failure = match &event.update {
            TaskUpdate::Failed { failure, .. } => Some(failure.clone()),
            _ => None,
        };
        let task_id = event.task_id;
        let changed = self.task_manager.apply_event(event);
        if changed {
            if finished {
                self.task_origins.remove(&task_id);
            }
            if let Some(failure) = failure {
                self.notify_task_failure(task_id, &failure);
            }
        }
        changed
    }

    fn apply_task_result_data(&mut self, data: &TaskData) {
        match data {
            TaskData::FileOperation {
                operation,
                completed,
                errors,
                ..
            } => {
                let completed_set: HashSet<PathBuf> = completed.iter().cloned().collect();
                if *operation == BackendOperationKind::Delete {
                    self.duplicate_marks
                        .retain(|file, _| !completed_set.contains(&file.path));
                    self.selected_paths.retain(|p| !completed_set.contains(p));
                    for group in &mut self.duplicates {
                        group
                            .entries
                            .retain(|entry| !completed_set.contains(&entry.file.path));
                    }
                    self.duplicates.retain(|group| group.entries.len() > 1);
                    self.search_results.retain(|p| !completed_set.contains(p));
                } else if matches!(
                    operation,
                    BackendOperationKind::Move | BackendOperationKind::Rename
                ) {
                    self.duplicate_marks
                        .retain(|file, _| !completed_set.contains(&file.path));
                    self.selected_paths.retain(|p| !completed_set.contains(p));
                }
                if !errors.is_empty() {
                    let summary = errors
                        .iter()
                        .take(3)
                        .map(|(path, error)| format!("{}: {}", path.display(), error))
                        .collect::<Vec<_>>()
                        .join("; ");
                    let suffix = if errors.len() > 3 { " ..." } else { "" };
                    self.notify(
                        NotificationLevel::Warning,
                        format!(
                            "{} partially failed: {} failed ({}{})",
                            operation.as_str(),
                            errors.len(),
                            summary,
                            suffix
                        ),
                    );
                }
                self.pending_refresh = true;
            }
            TaskData::Deleted { deleted, .. } => {
                let deleted_files: HashSet<FileRef> = deleted.iter().cloned().collect();
                let deleted_paths: HashSet<PathBuf> =
                    deleted.iter().map(|file| file.path.clone()).collect();
                self.duplicate_marks
                    .retain(|file, _| !deleted_files.contains(file));
                self.selected_paths.retain(|p| !deleted_paths.contains(p));
                for group in &mut self.duplicates {
                    group
                        .entries
                        .retain(|entry| !deleted_files.contains(&entry.file));
                }
                self.duplicates.retain(|group| group.entries.len() > 1);
                self.search_results.retain(|p| !deleted_paths.contains(p));
                self.pending_refresh = true;
            }
            TaskData::SmartMark {
                marks,
                target_paths,
            } => {
                for path in target_paths {
                    self.duplicate_marks.remove(path);
                }
                for path in marks {
                    if let Some(validation) = self.duplicate_validation_for_file(path) {
                        self.duplicate_marks.insert(path.clone(), validation);
                    }
                }
                self.explorer_revision = self.explorer_revision.wrapping_add(1);
            }
            TaskData::Duplicates(_) | TaskData::Search(_) => {}
        }
    }

    pub fn process_task_events(&mut self) -> bool {
        let events = self.task_manager.process_events();
        let changed = !events.is_empty();
        for event in events {
            let finished = !matches!(&event.update, TaskUpdate::Progress(_));
            let origin = self.task_origins.get(&event.task_id).copied();
            let active_tab_id = self.tabs[self.active_tab].id;
            if finished {
                if let Some(destination) = self.task_destinations.remove(&event.task_id) {
                    if let Some(tab) = self.tabs.iter_mut().find(|tab| tab.id == destination) {
                        tab.dirty = true;
                        if destination == active_tab_id {
                            self.pending_refresh = true;
                        }
                    }
                }
            }
            let finished_deleted = match &event.update {
                TaskUpdate::Finished {
                    data: Some(TaskData::Deleted { deleted, errors }),
                    ..
                } if errors.is_empty() => Some(deleted.len()),
                _ => None,
            };
            let completion_notice = match (
                &event.update,
                self.task_manager.get(event.task_id).map(|task| &task.kind),
            ) {
                (TaskUpdate::Finished { message, .. }, Some(TaskKind::DuplicateSearch { .. })) => {
                    Some(message.clone())
                }
                (TaskUpdate::Finished { message, .. }, Some(TaskKind::SmartMark { .. })) => {
                    Some(format!("Smart mark: {}", message))
                }
                _ => None,
            };
            let result_data = match &event.update {
                TaskUpdate::Finished { data, .. }
                | TaskUpdate::Failed { data, .. }
                | TaskUpdate::Cancelled { data } => data.clone(),
                TaskUpdate::Progress(_) => None,
            };
            if let Some(data) = result_data.as_ref() {
                if origin.is_none() || origin == Some(active_tab_id) {
                    self.apply_task_result_data(data);
                } else if let Some(tab) = self.tabs.iter_mut().find(|tab| Some(tab.id) == origin) {
                    tab.dirty = true;
                    if let TaskData::FileOperation {
                        operation,
                        completed,
                        ..
                    } = data
                    {
                        if matches!(
                            operation,
                            BackendOperationKind::Move
                                | BackendOperationKind::Delete
                                | BackendOperationKind::Rename
                        ) {
                            let completed_set: HashSet<&PathBuf> = completed.iter().collect();
                            tab.selected_paths
                                .retain(|path| !completed_set.contains(path));
                            tab.duplicate_marks
                                .retain(|file, _| !completed_set.contains(&file.path));
                        }
                    }
                }
            }
            if let TaskUpdate::Failed { failure, .. } = &event.update {
                self.notify_task_failure(event.task_id, failure);
            }
            if let Some(deleted) = finished_deleted {
                self.notify(
                    NotificationLevel::Success,
                    format!("Deleted {} file(s)", deleted),
                );
            }
            if let Some(message) = completion_notice {
                self.notify(NotificationLevel::Success, message);
            }
            if finished {
                self.transfer_conflicts.remove(&event.task_id);
                if self.active_transfer_conflicts == Some(event.task_id) {
                    self.active_transfer_conflicts = None;
                }
                if self.reopen_transfer_conflicts == Some(event.task_id) {
                    self.reopen_transfer_conflicts = None;
                }
                self.task_origins.remove(&event.task_id);
            }
        }
        changed
    }

    pub async fn poll_terminal_tasks(&mut self) -> bool {
        let running: Vec<(TaskId, TerminalKey)> = self
            .task_manager
            .tasks()
            .iter()
            .filter(|t| t.status == TaskStatus::Running)
            .filter_map(|t| {
                t.kind
                    .terminal_path()
                    .map(|p| (t.id, task_terminal_key(t, p, self.backend_instance_id)))
            })
            .collect();

        // Mark interactive terminal tasks that are detached and have produced
        // output (or started in the background) so the user can attach to prompts.
        let interactive_snapshot: Vec<(TaskId, TerminalKey, u64, bool)> = running
            .iter()
            .filter_map(|(id, key)| {
                let session = self.terminals.get(key)?;
                let interactive = self
                    .task_manager
                    .get(*id)
                    .map(|task| task.kind.is_interactive_terminal())
                    .unwrap_or(false);
                Some((*id, key.clone(), session.version(), interactive))
            })
            .collect();
        for (id, key, version, interactive) in interactive_snapshot {
            let is_active = self.active_terminal.as_ref() == Some(&key);
            if is_active {
                self.interactive_attention.remove(&id);
            } else if interactive {
                let previous = self.terminal_output_versions.insert(id, version);
                if previous != Some(version) && self.interactive_attention.insert(id) {
                    let desc = self
                        .task_manager
                        .get(id)
                        .map(|task| task.description.clone())
                        .unwrap_or_default();
                    self.notify(
                        NotificationLevel::Warning,
                        format!(
                            "Task #{} ({}) is interactive; open Tasks (t) and press Enter to attach",
                            id, desc
                        ),
                    );
                }
            }
        }

        let mut exited: Vec<(TaskId, TerminalKey, bool, u32)> = Vec::new();
        for (id, key) in running {
            let status = match self.terminals.get_mut(&key) {
                Some(session) => match session.check_exit() {
                    Some((success, code)) => Some((success, code)),
                    None => continue,
                },
                None => Some((false, 1)),
            };
            if let Some((success, code)) = status {
                exited.push((id, key, success, code));
            }
        }

        // Give the terminal reader thread a brief chance to drain output
        // after child exit before capturing the failure tail.
        for (_, key, _, _) in &exited {
            for _ in 0..25 {
                let done = self
                    .terminals
                    .get(key)
                    .map(|session| session.output_finished())
                    .unwrap_or(true);
                if done {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
        }
        let mut changed = false;
        for (id, key, success, code) in exited {
            changed = true;
            self.interactive_attention.remove(&id);
            self.terminal_output_versions.remove(&id);
            let was_active = self.active_terminal.as_ref() == Some(&key);
            let tail = self
                .terminals
                .get(&key)
                .map(|session| session.screen_tail(30, 8192))
                .unwrap_or_default();
            self.terminals.remove(&key);
            if was_active {
                self.active_terminal = None;
                if let Some(snapshot) = self.terminal_origin.take() {
                    self.cancel_activity();
                    self.restore_view_snapshot(snapshot);
                } else if self.focus == Focus::Terminal {
                    self.focus = Focus::Explorer;
                }
            }
            let task_kind = self.task_manager.get(id).map(|task| task.kind.clone());
            let privileged_operation = match task_kind {
                Some(TaskKind::FileOperation {
                    operation,
                    privileged: true,
                    ..
                }) => Some(operation),
                _ => None,
            };
            if privileged_operation.is_some() {
                self.pending_refresh = true;
            }
            let update = if success {
                TaskUpdate::Finished {
                    message: match privileged_operation {
                        Some(operation) => format!("{} completed", operation.as_str()),
                        None => "Terminal exited".to_string(),
                    },
                    data: None,
                }
            } else {
                let detail = if tail.trim().is_empty() {
                    None
                } else {
                    Some(format!("Terminal output (tail):\n{}", tail))
                };
                TaskUpdate::Failed {
                    failure: TaskFailure::new(
                        format!("Terminal exited with code {}", code),
                        detail,
                    ),
                    data: None,
                }
            };
            self.apply_task_event(TaskEvent {
                task_id: id,
                update,
            });
            if was_active {
                let _ = self.refresh().await;
            }
        }
        changed
    }

    pub async fn tick_tasks(&mut self) -> bool {
        let mut changed = self.notifications.expire();
        if self.process_task_events() {
            changed = true;
        }
        if self.pending_refresh {
            self.pending_refresh = false;
            if self.view_mode == ViewMode::Explorer
                && self.event_tx.is_some()
                && self.pending_directory_load.is_none()
            {
                let target = self.current_dir.clone();
                if self
                    .begin_directory_load_background(target, DirectoryLoadMode::Refresh, None)
                    .await
                    .is_ok()
                {
                    changed = true;
                }
            } else if self.refresh_current_view().await.is_ok() {
                changed = true;
            }
        }
        if self.poll_terminal_tasks().await {
            changed = true;
        }
        if self.pump_tasks() {
            changed = true;
        }
        if self.process_task_events() {
            changed = true;
        }
        if self.view_mode == ViewMode::Tasks && self.sync_task_selection() {
            changed = true;
        }
        changed
    }
}

fn image_clear_sequence(width: u16, height: u16, is_tmux: bool) -> String {
    use std::fmt::Write;
    let (start, escape, end) =
        ratatui_image::picker::cap_parser::Parser::tmux_start_escape_end(is_tmux);
    let mut sequence = String::from(start);
    if height <= 1 {
        let _ = write!(sequence, "{escape}[{width}X");
    } else {
        for _ in 0..height {
            let _ = write!(sequence, "{escape}[{width}X{escape}[1B");
        }
        let _ = write!(sequence, "{escape}[{height}A");
    }
    sequence.push_str(end);
    // Leave the cursor where a normal one-cell print would end.
    sequence.push(' ');
    sequence
}

impl Drop for App {
    fn drop(&mut self) {
        if let Some(token) = self.preview_token.take() {
            token.cancel();
        }
        if let Some(token) = self.preview_prefetch_token.take() {
            token.cancel();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[tokio::test]
    async fn captured_command_cancellation_kills_child_process() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let marker = dir.path().join("pid");
        let mut command = tokio::process::Command::new("sh");
        command
            .arg("-c")
            .arg(format!("echo $$ > '{}'; exec sleep 30", marker.display()));
        let token = CancellationToken::new();
        let task_token = token.clone();
        let task = tokio::spawn(async move { run_captured_command(command, &task_token).await });
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(3);
        let pid = loop {
            if let Ok(text) = std::fs::read_to_string(&marker) {
                if let Ok(pid) = text.trim().parse::<i32>() {
                    break pid;
                }
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "captured command did not start"
            );
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        };
        token.cancel();
        let captured = tokio::time::timeout(std::time::Duration::from_secs(2), task)
            .await
            .expect("captured command cancellation hung")
            .expect("captured command task panicked")?;
        assert!(captured.status.is_none());
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(3);
        loop {
            if unsafe { libc::kill(pid, 0) } != 0 {
                break;
            }
            if tokio::time::Instant::now() >= deadline {
                unsafe {
                    libc::kill(pid, libc::SIGKILL);
                }
                panic!("captured command child {pid} survived cancellation");
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        Ok(())
    }
}
