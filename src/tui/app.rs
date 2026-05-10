use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::collections::{HashSet, HashMap};
use anyhow::Result;
use ratatui::widgets::{TableState, ListState};
use ratatui::layout::Rect;
use syntect::parsing::SyntaxSet;
use syntect::highlighting::ThemeSet;
use tokio_util::sync::CancellationToken;
use crate::core::{
    StorageBackend, FileMetadata, ProgressUpdate, DuplicateDetector, 
    SearchEngine, TaskData, ActionRunner, 
    config::{Config, ActionConfig, ImageScaleMode, ImageBackground},
    terminal::TerminalSession,
    local::LocalBackend,
};
use sysinfo::System;
use image::GenericImageView;

pub struct App {
    pub current_dir: PathBuf,
    pub start_dir: PathBuf,
    pub entries: Vec<FileMetadata>,
    pub table_state: TableState,
    pub list_state: ListState,
    pub path_list_state: ListState,
    pub action_menu_state: ListState,
    pub backend: Arc<dyn StorageBackend>,
    pub preview_content: String,
    pub preview_scroll: u16,
    pub duplicate_detector: Arc<DuplicateDetector>,
    pub view_mode: ViewMode,
    pub duplicates: Vec<(String, Vec<PathBuf>)>,
    pub search_results: Vec<PathBuf>,
    pub is_loading: bool,
    pub sort_by: SortBy,
    pub focus: Focus,
    pub show_help: bool,
    pub progress_rx: Option<tokio::sync::mpsc::Receiver<ProgressUpdate>>,
    pub current_progress: Option<ProgressUpdate>,
    pub input_mode: InputMode,
    pub input_value: String,
    pub error_message: Option<String>,
    pub cancel_token: Option<CancellationToken>,
    pub tasks: Vec<TaskRecord>,
    pub config: Config,
    pub syntax_set: SyntaxSet,
    pub theme_set: ThemeSet,
    pub picker: Option<ratatui_image::picker::Picker>,
    pub waiting_to_quit: bool,
    pub marked_paths: HashSet<PathBuf>,
    pub selected_paths: HashSet<PathBuf>,
    pub completions: Vec<String>,
    pub completion_index: Option<usize>,
    pub action_menu_open: bool,
    pub active_terminal: Option<PathBuf>,
    pub terminals: HashMap<PathBuf, TerminalSession>,
    pub preview_image: Option<ratatui_image::protocol::Protocol>,
    pub preview_image_dims: (u32, u32),
    pub preview_zoom: f32,
    pub preview_pan: (i32, i32),
    pub image_scale_mode: ImageScaleMode,
    pub image_background: ImageBackground,
    pub show_guide_overlay: bool,
    pub total_memory: u64,
    pub esc_timer: Option<std::time::Instant>,
    pub ctrl_a_active: bool,
    pub pending_action: Option<ActionConfig>,
    pub action_inputs: Vec<String>,
    pub action_placeholders: Vec<(usize, String)>,
    pub action_focus_idx: usize,
    pub explorer_area: Rect,
    pub preview_area: Rect,
    pub last_click: Option<(std::time::Instant, u16, u16)>,
}

pub struct TaskRecord {
    pub id: usize,
    pub description: String,
    pub status: TaskStatus,
    pub data: Option<TaskData>,
    pub timestamp: chrono::DateTime<chrono::Local>,
    pub cwd: PathBuf,
    pub cancel_token: Option<CancellationToken>,
}

#[derive(PartialEq, Debug, Clone)]
pub enum TaskStatus {
    Running,
    Finished,
    Cancelled,
    Error(String),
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

#[derive(PartialEq, Clone, Copy)]
pub enum InputMode {
    Normal,
    Search,
    Path,
    Action,
}

#[derive(PartialEq)]
pub enum SortBy {
    Name,
    Size,
    Date,
}

impl App {
    pub async fn new(path: PathBuf, db_path: PathBuf, config_path: Option<PathBuf>, skip_confirm: bool) -> Result<Self> {
        let config = Config::load(config_path);
        let path_str = path.to_string_lossy();

        let (backend, start_path): (Arc<dyn StorageBackend>, PathBuf) = if path_str.starts_with("od://") {
            let relative_path = PathBuf::from(path_str.trim_start_matches("od://"));
            let token_path = crate::core::expand_path(&PathBuf::from("~/.cache/dd4x/onedrive_token.json"));
            let token_data = if token_path.exists() {
                let content = std::fs::read_to_string(&token_path)?;
                serde_json::from_str(&content)?
            } else {
                anyhow::bail!("OneDrive not authenticated. Run authentication first.")
            };
            let auth_client = crate::core::onedrive::auth::create_client(
                &config.storage.onedrive.client_id,
                &config.storage.onedrive.tenant_id,
                &config.storage.onedrive.redirect_uri
            );
            (Arc::new(crate::core::onedrive::OneDriveBackend::new(token_data, auth_client, Some(token_path))), relative_path)
        } else if path_str.starts_with("rc://") {
            let parts: Vec<&str> = path_str.trim_start_matches("rc://").splitn(2, '/').collect();
            let remote = parts[0].to_string();
            let relative_path = PathBuf::from(parts.get(1).unwrap_or(&""));
            (Arc::new(crate::core::rclone::RcloneBackend::new(remote)), relative_path)
        } else {
            let path = crate::core::expand_path(&path);
            let start_path = if path.exists() {
                std::fs::canonicalize(path)?
            } else {
                std::fs::canonicalize(std::env::current_dir()?)?
            };
            (Arc::new(LocalBackend), start_path)
        };

        let cache = crate::core::cache::Cache::new(&db_path)?;
        let mut final_config = config;
        if skip_confirm { final_config.confirm_quit = false; }

        let mut sys = System::new_all();
        sys.refresh_memory();
        let total_memory = sys.total_memory();

        let mut app = Self {
            current_dir: start_path.clone(),
            start_dir: start_path,
            entries: Vec::new(),
            table_state: TableState::default(),
            list_state: ListState::default(),
            path_list_state: ListState::default(),
            action_menu_state: ListState::default(),
            backend,
            preview_content: String::new(),
            preview_scroll: 0,
            duplicate_detector: Arc::new(DuplicateDetector::new(cache)),
            view_mode: ViewMode::Explorer,
            duplicates: Vec::new(),
            search_results: Vec::new(),
            is_loading: false,
            sort_by: SortBy::Name,
            focus: Focus::Explorer,
            show_help: false,
            progress_rx: None,
            current_progress: None,
            input_mode: InputMode::Normal,
            input_value: String::new(),
            error_message: None,
            cancel_token: None,
            tasks: Vec::new(),
            config: final_config,
            syntax_set: SyntaxSet::load_defaults_newlines(),
            theme_set: ThemeSet::load_defaults(),
            picker: ratatui_image::picker::Picker::from_query_stdio().ok(),
            waiting_to_quit: false,
            marked_paths: HashSet::new(),
            selected_paths: HashSet::new(),
            completions: Vec::new(),
            completion_index: None,
            action_menu_open: false,
            active_terminal: None,
            terminals: HashMap::new(),
            preview_image: None,
            preview_image_dims: (0, 0),
            preview_zoom: 1.0,
            preview_pan: (0, 0),
            image_scale_mode: ImageScaleMode::FitAll,
            image_background: ImageBackground::Checkerboard,
            show_guide_overlay: false,
            total_memory,
            esc_timer: None,
            ctrl_a_active: false,
            pending_action: None,
            action_inputs: Vec::new(),
            action_placeholders: Vec::new(),
            action_focus_idx: 0,
            explorer_area: Rect::default(),
            preview_area: Rect::default(),
            last_click: None,
        };
        app.refresh().await?;
        Ok(app)
    }

    fn get_highlighted_preview(&self, path: &Path, content: &str) -> String {
        let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("");
        if let Some(syntax) = self.syntax_set.find_syntax_by_extension(ext) {
            let mut h = syntect::easy::HighlightLines::new(syntax, &self.theme_set.themes["base16-ocean.dark"]);
            let mut highlighted = String::new();
            for line in content.lines().take(500) {
                if let Ok(regions) = h.highlight_line(line, &self.syntax_set) {
                    highlighted.push_str(&syntect::util::as_24_bit_terminal_escaped(&regions, false));
                    highlighted.push('\n');
                }
            }
            highlighted
        } else {
            content.lines().take(500).collect::<Vec<_>>().join("\n")
        }
    }

    fn get_hex_dump(&self, data: &[u8]) -> String {
        let mut dump = String::new();
        for chunk in data.chunks(16).take(100) {
            for b in chunk { dump.push_str(&format!("{:02x} ", b)); }
            dump.push('\n');
        }
        dump
    }

    pub async fn refresh(&mut self) -> Result<()> {
        let mut entries = self.backend.list_directory(&self.current_dir).await?;
        let mut extra = Vec::new();
        if self.config.show_dotdot {
            if let Some(parent) = self.current_dir.parent() {
                extra.push(FileMetadata { path: parent.to_path_buf(), size: 0, is_dir: true, is_symlink: false, modified: None, hash: None });
            }
        }
        if self.config.show_current {
            extra.push(FileMetadata { path: self.current_dir.clone(), size: 0, is_dir: true, is_symlink: false, modified: None, hash: None });
        }
        extra.extend(entries);
        entries = extra;

        if !self.config.show_hidden {
            entries.retain(|e| !e.path.file_name().map(|n| n.to_string_lossy().starts_with('.')).unwrap_or(false) 
                || (self.config.show_dotdot && self.current_dir.parent().map(|p| p == e.path).unwrap_or(false))
                || (self.config.show_current && e.path == self.current_dir));
        }

        self.entries = entries;
        self.sort_entries();
        if self.table_state.selected().is_none() && !self.entries.is_empty() {
            self.table_state.select(Some(0));
        }
        self.update_preview().await?;
        Ok(())
    }

    pub fn sort_entries(&mut self) {
        let skip = (if self.config.show_dotdot && self.current_dir.parent().is_some() { 1 } else { 0 })
                 + (if self.config.show_current { 1 } else { 0 });
        
        if self.entries.len() > skip {
            let to_sort = &mut self.entries[skip..];
            match self.sort_by {
                SortBy::Name => to_sort.sort_by(|a, b| a.path.file_name().cmp(&b.path.file_name())),
                SortBy::Size => to_sort.sort_by(|a, b| b.size.cmp(&a.size)),
                SortBy::Date => to_sort.sort_by(|a, b| b.modified.cmp(&a.modified)),
            }
        }
    }

    async fn handle_image_preview(&mut self, path: &Path, data: Vec<u8>) -> Result<()> {
        let mem_limit = self.total_memory / 100;
        if data.len() as u64 > mem_limit {
            self.preview_image = None;
            self.preview_content = format!("Image too large (>1% RAM, {:.1}MB)", data.len() as f64 / 1_048_576.0);
            return Ok(());
        }

        if let Some(picker) = &mut self.picker {
            match image::load_from_memory(&data) {
                Ok(mut dyn_img) => {
                    let (w, h) = dyn_img.dimensions();
                    if w > 4000 || h > 4000 { dyn_img = dyn_img.thumbnail(4000, 4000); }
                    if let Ok(protocol) = picker.new_protocol(dyn_img, Rect::new(0, 0, 1000, 1000), ratatui_image::Resize::Fit(None)) {
                        self.preview_image = Some(protocol);
                        self.preview_image_dims = (w, h);
                        self.preview_zoom = 1.0;
                        self.preview_pan = (0, 0);
                        self.image_scale_mode = ImageScaleMode::FitAll;
                        self.preview_content = format!("Image: {} ({}x{})", path.display(), w, h);
                    } else {
                        self.preview_image = None;
                        self.preview_content = "Failed to create image protocol".to_string();
                    }
                }
                Err(e) => {
                    self.preview_image = None;
                    self.preview_content = format!("Failed to load image: {}", e);
                }
            }
        } else {
            self.preview_image = None;
            self.preview_content = "Image picker not available".to_string();
        }
        Ok(())
    }

    pub async fn update_preview(&mut self) -> Result<()> {
        self.preview_scroll = 0;
        match self.view_mode {
            ViewMode::Explorer => {
                let selected = self.table_state.selected().unwrap_or(0);
                if let Some(entry) = self.entries.get(selected) {
                    if self.terminals.contains_key(&entry.path) {
                        self.active_terminal = Some(entry.path.clone());
                    } else {
                        self.active_terminal = None;
                        let is_parent = self.config.show_dotdot && self.current_dir.parent().map(|p| p == entry.path).unwrap_or(false) && selected == 0;
                        let is_current = self.config.show_current && entry.path == self.current_dir && (selected == 0 || (selected == 1 && self.config.show_dotdot));
                        self.preview_image = None;
                        if is_parent { self.preview_content = format!("Parent Directory: {}", entry.path.display()); }
                        else if is_current { self.preview_content = format!("Current Directory: {}", entry.path.display()); }
                        else if entry.is_dir {
                            if let Ok(sub_entries) = self.backend.list_directory(&entry.path).await {
                                let mut content = format!("Directory: {}\n\n", entry.path.display());
                                for sub in sub_entries.iter().take(20) {
                                    let icon = if sub.is_dir { "📁" } else { "📄" };
                                    content.push_str(&format!("{} {}\n", icon, sub.path.file_name().unwrap_or_default().to_string_lossy()));
                                }
                                if sub_entries.len() > 20 { content.push_str("..."); }
                                self.preview_content = content;
                            } else { self.preview_content = format!("Directory: {}\n\n(Failed to list contents)", entry.path.display()); }
                        } else {
                            if let Ok(data) = self.backend.read_file(&entry.path).await {
                                let path = entry.path.clone();
                                let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("").to_lowercase();
                                if ["png", "jpg", "jpeg", "gif", "webp"].contains(&ext.as_str()) {
                                    self.handle_image_preview(&path, data).await?;
                                } else if entry.size < self.config.preview_max_size {
                                    if let Ok(content) = String::from_utf8(data.clone()) {
                                        self.preview_image = None;
                                        self.preview_content = self.get_highlighted_preview(&path, &content);
                                    } else {
                                        self.preview_image = None;
                                        self.preview_content = self.get_hex_dump(&data);
                                    }
                                } else {
                                    self.preview_image = None;
                                    self.preview_content = format!("File too large to preview (>{:.1}MB)", self.config.preview_max_size as f64 / 1_048_576.0);
                                }
                            } else { self.preview_content = "Failed to read file".to_string(); }
                        }
                    }
                } else { self.preview_content = String::new(); }
            },
            _ => { self.preview_content = "Preview not implemented for this mode".to_string(); }
        }
        Ok(())
    }

    pub fn move_selection(&mut self, mut delta: i32) {
        if self.config.reverse_scroll { delta = -delta; }
        if (self.focus == Focus::Preview || self.focus == Focus::Terminal) && self.preview_image.is_none() {
            if delta > 0 { self.preview_scroll = self.preview_scroll.saturating_add(delta as u16); }
            else { self.preview_scroll = self.preview_scroll.saturating_sub(delta.unsigned_abs() as u16); }
            return;
        }
        if self.focus == Focus::Preview && self.preview_image.is_some() {
            self.preview_pan.1 += delta * 5;
            return;
        }

        let (current, max): (usize, usize) = match self.view_mode {
            ViewMode::Explorer => {
                if self.action_menu_open { (self.action_menu_state.selected().unwrap_or(0), self.config.actions.len()) }
                else if self.focus == Focus::Explorer { (self.table_state.selected().unwrap_or(0), self.entries.len()) }
                else { (0, 0) }
            },
            _ => (0, 0),
        };

        if max == 0 { return; }
        let next = if delta > 0 { (current + delta as usize).min(max.saturating_sub(1)) } 
                   else { current.saturating_sub(delta.unsigned_abs() as usize) };

        match self.view_mode {
            ViewMode::Explorer => {
                if self.action_menu_open { self.action_menu_state.select(Some(next)); }
                else if self.focus == Focus::Explorer { self.table_state.select(Some(next)); }
            },
            _ => {}
        }
    }

    pub fn toggle_focus(&mut self) {
        self.focus = match (self.view_mode, self.focus) {
            (ViewMode::Explorer, Focus::Explorer) => Focus::Preview,
            (ViewMode::Explorer, Focus::Preview) => Focus::Explorer,
            (_, f) => f,
        };
    }

    pub async fn go_to_parent(&mut self) -> Result<()> {
        if let Some(parent) = self.current_dir.parent() {
            self.current_dir = parent.to_path_buf();
            self.refresh().await?;
        }
        Ok(())
    }

    pub fn toggle_mark(&mut self) {
        if self.view_mode == ViewMode::Explorer {
            let idx = self.table_state.selected().unwrap_or(0);
            if let Some(entry) = self.entries.get(idx) {
                if self.selected_paths.contains(&entry.path) { self.selected_paths.remove(&entry.path); }
                else { self.selected_paths.insert(entry.path.clone()); }
            }
        }
    }

    pub fn start_terminal(&mut self, target_path: PathBuf, command: &str, rows: u16, cols: u16) -> Result<()> {
        let session = TerminalSession::new(command, &self.current_dir, rows, cols)?;
        self.terminals.insert(target_path.clone(), session);
        self.active_terminal = Some(target_path);
        self.focus = Focus::Terminal;
        Ok(())
    }

    pub fn move_preview_horizontal(&mut self, mut delta: i32) {
        if self.config.reverse_scroll { delta = -delta; }
        if self.focus == Focus::Preview && self.preview_image.is_some() {
            self.preview_pan.0 += delta * 5;
        }
    }

    pub fn zoom_preview(&mut self, delta: f32) {
        if self.focus == Focus::Preview && self.preview_image.is_some() {
            self.preview_zoom = (self.preview_zoom + delta).clamp(0.1, 10.0);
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
}
