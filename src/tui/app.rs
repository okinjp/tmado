use ratatui::{
    widgets::{TableState, ListState, Block, Paragraph},
    layout::{Rect},
    style::{Color, Style, Stylize},
};
use crossterm::event::{MouseEvent, MouseEventKind, MouseButton};
use std::{path::{Path, PathBuf}, sync::Arc, collections::{HashSet, HashMap}, time::{Instant, Duration}};
use anyhow::Result;
use syntect::parsing::SyntaxSet;
use syntect::highlighting::ThemeSet;
use ratatui_image::picker::Picker;
use sysinfo::System;
use tokio_util::sync::CancellationToken;

use crate::core::{
    StorageBackend, local::LocalBackend, FileMetadata, ProgressUpdate, 
    DuplicateDetector, SearchEngine, TaskData, ActionRunner, 
    config::{Config, ActionConfig, ImageScaleMode, ImageBackground}, 
    terminal::TerminalSession
};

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
    pub syntax_set: Option<Arc<SyntaxSet>>,
    pub theme_set: Option<Arc<ThemeSet>>,
    pub picker: Option<ratatui_image::picker::Picker>,
    pub waiting_to_quit: bool,
    pub marked_paths: HashSet<PathBuf>,
    pub selected_paths: HashSet<PathBuf>,
    pub completions: Vec<String>,
    pub completion_index: Option<usize>,
    pub action_menu_open: bool,
    pub active_terminal: Option<PathBuf>,
    pub terminals: HashMap<PathBuf, TerminalSession>,
    pub original_image: Option<image::DynamicImage>,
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
    pub menu_position: Option<(u16, u16)>,
    pub event_tx: Option<tokio::sync::mpsc::Sender<crate::tui::events::TuiEvent>>,
    pub preview_token: Option<CancellationToken>,
    pub slideshow_active: bool,
    pub slideshow_interval: Duration,
    pub last_slideshow_tick: Instant,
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

#[derive(PartialEq, Clone, Copy)]
pub enum SortBy {
    Name,
    Size,
    Date,
}

impl App {
    pub async fn new(path: PathBuf, db_path: PathBuf, config_path: Option<PathBuf>, skip_confirm: bool) -> Result<Self> {
        log::debug!("App::new called with path: {:?}", path);
        let path_str = path.to_string_lossy();
        let config = Config::load(config_path);
        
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
            config: final_config.clone(),
            syntax_set: None,
            theme_set: None,
            picker: Picker::from_query_stdio().ok().or_else(|| {
                log::warn!("Terminal query failed, falling back to Halfblocks");
                Some(Picker::halfblocks())
            }),
            waiting_to_quit: false,
            marked_paths: HashSet::new(),
            selected_paths: HashSet::new(),
            completions: Vec::new(),
            completion_index: None,
            action_menu_open: false,
            active_terminal: None,
            terminals: HashMap::new(),
            original_image: None,
            preview_image: None,
            preview_image_dims: (0, 0),
            preview_zoom: 1.0,
            preview_pan: (0, 0),
            image_scale_mode: final_config.image_scale_mode,
            image_background: final_config.image_background,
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
            menu_position: None,
            event_tx: None,
            preview_token: None,
            slideshow_active: false,
            slideshow_interval: Duration::from_secs(3),
            last_slideshow_tick: Instant::now(),
        };
        app.refresh().await?;
        Ok(app)
    }

    pub fn request_quit(&mut self) -> bool {
        if !self.config.confirm_quit { return true; }
        let is_first_screen = self.view_mode == ViewMode::Explorer && self.current_dir == self.start_dir;
        if is_first_screen { true } else { self.waiting_to_quit = true; false }
    }

    pub async fn navigate_to(&mut self, path_str: &str) -> Result<()> {
        log::debug!("Attempting to navigate to: {}", path_str);
        
        let (new_backend, new_dir): (Option<Arc<dyn StorageBackend>>, PathBuf) = if path_str.starts_with("od://") {
            let relative_path = PathBuf::from(path_str.trim_start_matches("od://"));
            let token_path = crate::core::expand_path(&PathBuf::from("~/.cache/dd4x/onedrive_token.json"));
            let token_data = if token_path.exists() {
                let content = std::fs::read_to_string(&token_path)?;
                serde_json::from_str(&content)?
            } else {
                anyhow::bail!("OneDrive not authenticated. Run authentication first.")
            };
            let auth_client = crate::core::onedrive::auth::create_client(
                &self.config.storage.onedrive.client_id,
                &self.config.storage.onedrive.tenant_id,
                &self.config.storage.onedrive.redirect_uri
            );
            (Some(Arc::new(crate::core::onedrive::OneDriveBackend::new(token_data, auth_client, Some(token_path)))), relative_path)
        } else if path_str.starts_with("rc://") {
            let parts: Vec<&str> = path_str.trim_start_matches("rc://").splitn(2, '/').collect();
            let remote = parts[0].to_string();
            let relative_path = PathBuf::from(parts.get(1).unwrap_or(&""));
            (Some(Arc::new(crate::core::rclone::RcloneBackend::new(remote))), relative_path)
        } else if path_str.starts_with("/") || path_str.starts_with("~") || path_str.starts_with(".") {
            let path = crate::core::expand_path(&PathBuf::from(path_str));
            if let Ok(canon) = std::fs::canonicalize(&path) {
                if canon.is_dir() {
                    (Some(Arc::new(LocalBackend)), canon)
                } else {
                    anyhow::bail!("Path is not a directory")
                }
            } else {
                anyhow::bail!("Invalid path")
            }
        } else {
            let path = self.current_dir.join(path_str);
            if let Ok(canon) = std::fs::canonicalize(&path) {
                if canon.is_dir() {
                    (None, canon)
                } else {
                    anyhow::bail!("Path is not a directory")
                }
            } else {
                anyhow::bail!("Invalid path")
            }
        };

        if let Some(backend) = new_backend {
            self.backend = backend;
        }
        self.current_dir = new_dir;
        self.refresh().await?;
        Ok(())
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

    fn get_hex_dump(&self, data: &[u8]) -> String {
        let mut out = String::new();
        for chunk in data.chunks(16) {
            for byte in chunk {
                out.push_str(&format!("{:02x} ", byte));
            }
            if chunk.len() < 16 {
                for _ in 0..(16 - chunk.len()) { out.push_str("   "); }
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

    pub fn render_image_preview(&mut self, f: &mut ratatui::Frame, area: Rect, block: Block) {
        let inner = block.inner(area);
        f.render_widget(block, area);

        if self.original_image.is_none() || self.preview_image.is_none() { return; }
        let orig = self.original_image.as_ref().unwrap();

        match self.image_background {
            ImageBackground::Gray => { f.render_widget(Block::default().bg(Color::Rgb(64, 64, 64)), inner); }
            ImageBackground::Checkerboard => {
                let mut checkerboard = Vec::new();
                for y in 0..inner.height {
                    let mut line = Vec::new();
                    for x in 0..inner.width {
                        let color = if ((inner.x + x) / 2 + (inner.y + y)) % 2 == 0 { Color::Rgb(100, 100, 100) } else { Color::Rgb(60, 60, 60) };
                        line.push(ratatui::text::Span::styled(" ", Style::default().bg(color)));
                    }
                    checkerboard.push(ratatui::text::Line::from(line));
                }
                f.render_widget(Paragraph::new(checkerboard), inner);
            }
            ImageBackground::None => {}
        }

        if let Some(picker) = &mut self.picker {
            let (iw, ih) = (orig.width() as f32, orig.height() as f32);
            let fs = picker.font_size();
            let cell_aspect = if fs.0 > 0 && fs.1 > 0 { fs.0 as f32 / fs.1 as f32 } else { 0.5 };
            let aspect = iw / ih;

            let (tw, th) = match self.image_scale_mode {
                ImageScaleMode::FitAll => {
                    let v_aspect = (inner.width as f32) / (inner.height as f32 / cell_aspect);
                    if aspect > v_aspect {
                        (inner.width as f32, inner.width as f32 / aspect * cell_aspect)
                    } else {
                        (inner.height as f32 / cell_aspect * aspect, inner.height as f32)
                    }
                }
                ImageScaleMode::FitWidth => (inner.width as f32, inner.width as f32 / aspect * cell_aspect),
                ImageScaleMode::FitHeight => (inner.height as f32 / cell_aspect * aspect, inner.height as f32),
                ImageScaleMode::ActualSize => (iw * cell_aspect, ih),
            };

            let zoom = self.preview_zoom;
            let final_tw = tw * zoom;
            let final_th = th * zoom;
            let (px, py) = self.preview_pan;
            let vx = if final_tw <= inner.width as f32 { (final_tw - inner.width as f32) / 2.0 } else { -px as f32 };
            let vy = if final_th <= inner.height as f32 { (final_th - inner.height as f32) / 2.0 } else { -py as f32 };
            let rw = iw / final_tw;
            let rh = ih / final_th;

            let crop_x = (vx * rw).max(0.0) as u32;
            let crop_y = (vy * rh).max(0.0) as u32;
            let crop_w = (inner.width as f32 * rw).min(iw - crop_x as f32) as u32;
            let crop_h = (inner.height as f32 * rh).min(ih - crop_y as f32) as u32;

            if crop_w > 0 && crop_h > 0 {
                let cropped = orig.crop_imm(crop_x, crop_y, crop_w, crop_h);
                if let Ok(new_protocol) = picker.new_protocol(cropped, inner, ratatui_image::Resize::Fit(None)) {
                    f.render_widget(ratatui_image::Image::new(&new_protocol), inner);
                }
            }
        }
    }

    pub async fn refresh(&mut self) -> Result<()> {
        log::debug!("Refreshing directory: {:?}", self.current_dir);
        
        let selected_path = self.table_state.selected()
            .and_then(|i| self.entries.get(i))
            .map(|e| e.path.clone());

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
        
        let mut default_idx = 0;
        if self.config.show_dotdot && self.current_dir.parent().is_some() { default_idx += 1; }
        if self.config.show_current { default_idx += 1; }

        for (i, e) in extra.into_iter().enumerate() {
            entries.insert(i, e);
        }

        self.entries = entries;
        self.sort_entries();
        
        if let Some(path) = selected_path {
            if let Some(new_idx) = self.entries.iter().position(|e| e.path == path) {
                self.table_state.select(Some(new_idx));
            } else {
                self.table_state.select(Some(default_idx.min(self.entries.len().saturating_sub(1))));
            }
        } else if self.table_state.selected().is_none() || self.view_mode != ViewMode::Explorer {
            self.table_state.select(Some(default_idx.min(self.entries.len().saturating_sub(1))));
        }
        
        self.update_preview().await?;
        Ok(())
    }

    pub fn sort_entries(&mut self) {
        if self.entries.is_empty() { return; }
        let mut skip = 0;
        if self.config.show_dotdot && self.current_dir.parent().is_some() { skip += 1; }
        if self.config.show_current { skip += 1; }
        if self.entries.len() > skip {
            let to_sort = &mut self.entries[skip..];
            match self.sort_by {
                SortBy::Name => to_sort.sort_by(|a, b| a.path.file_name().cmp(&b.path.file_name())),
                SortBy::Size => to_sort.sort_by(|a, b| b.size.cmp(&a.size)),
                SortBy::Date => to_sort.sort_by(|a, b| b.modified.cmp(&a.modified)),
            }
        }
    }

    pub fn apply_preview_data(&mut self, path: PathBuf, data: crate::tui::events::PreviewData) {
        use crate::tui::events::PreviewData;
        
        // Only apply if the path is still what we expect (though this is double-checked in mod.rs)
        self.preview_image = None;
        self.preview_scroll = 0;
        match data {
            PreviewData::Text(content) => {
                self.preview_content = content;
            }
            PreviewData::Binary(data) => {
                self.preview_content = self.get_hex_dump(&data);
            }
            PreviewData::Image(dyn_img) => {
                let (w, h) = (dyn_img.width(), dyn_img.height());
                self.original_image = Some(dyn_img.clone());
                if let Some(picker) = &mut self.picker {
                    let mut preview_img = dyn_img;
                    if w > 4000 || h > 4000 { preview_img = preview_img.thumbnail(4000, 4000); }
                    if let Ok(protocol) = picker.new_protocol(preview_img, Rect::new(0, 0, 1000, 1000), ratatui_image::Resize::Fit(None)) {
                        self.preview_image = Some(protocol);
                        self.preview_image_dims = (w, h);
                        self.preview_zoom = 1.0;
                        self.preview_pan = (0, 0);
                        self.image_scale_mode = self.config.image_scale_mode;
                        self.preview_content = format!("Image: {} ({}x{})", path.display(), w, h);
                    }
                }
            }
            PreviewData::Directory(entries) => {
                let mut content = format!("Directory: {}\n\n", path.display());
                for sub in entries.iter().take(20) {
                    let icon = if sub.is_dir { "📁" } else { "📄" };
                    content.push_str(&format!("{} {}\n", icon, sub.path.file_name().unwrap_or_default().to_string_lossy()));
                }
                if entries.len() > 20 { content.push_str("..."); }
                self.preview_content = content;
            }
        }
    }

    pub async fn update_preview(&mut self) -> Result<()> {
        // Cancel existing task
        if let Some(token) = self.preview_token.take() {
            token.cancel();
        }

        let selected_path = match self.view_mode {
            ViewMode::Explorer => {
                let selected = self.table_state.selected().unwrap_or(0);
                self.entries.get(selected).map(|e| e.path.clone())
            }
            ViewMode::Search => {
                let selected = self.list_state.selected().unwrap_or(0);
                self.search_results.get(selected).cloned()
            }
            ViewMode::Duplicates => {
                let group_idx = self.list_state.selected().unwrap_or(0);
                if let Some((_, paths)) = self.duplicates.get(group_idx) {
                    let path_idx = self.path_list_state.selected().unwrap_or(0);
                    paths.get(path_idx).cloned()
                } else { None }
            }
            ViewMode::Tasks => {
                let selected = self.list_state.selected().unwrap_or(0);
                if let Some(task) = self.tasks.iter().rev().nth(selected) {
                    if let Some(TaskData::Editor(ref p)) = task.data { Some(p.clone()) } else { None }
                } else { None }
            }
        };

        let path = match selected_path {
            Some(p) => p,
            None => {
                self.preview_content = String::new();
                self.preview_image = None;
                return Ok(());
            }
        };

        // Terminal check (synchronous for now as it's just a focus change)
        if self.terminals.contains_key(&path) {
            self.active_terminal = Some(path.clone());
            self.preview_content = format!("Terminal active for: {}", path.display());
            return Ok(());
        }
        self.active_terminal = None;

        // Start background load
        let token = CancellationToken::new();
        self.preview_token = Some(token.clone());
        let debounce_ms = self.config.preview_debounce_ms;
        
        let tx = match &self.event_tx {
            Some(tx) => tx.clone(),
            None => return Ok(()), // No way to report back
        };

        let backend = Arc::clone(&self.backend);
        let config = self.config.clone();
        let total_memory = self.total_memory;
        
        // Special case for parent/current dir placeholders
        let is_parent = self.config.show_dotdot && self.current_dir.parent().map(|p| p == path).unwrap_or(false);
        let is_current = self.config.show_current && path == self.current_dir;
        
        tokio::spawn(async move {
            use crate::tui::events::{TuiEvent, BackendEvent, PreviewData};
            
            // Debounce: Wait a bit before starting heavy work
            if debounce_ms > 0 {
                tokio::time::sleep(std::time::Duration::from_millis(debounce_ms)).await;
            }
            
            if token.is_cancelled() { return; }

            let data = if is_parent {
                PreviewData::Text(format!("Parent Directory: {}", path.display()))
            } else if is_current {
                PreviewData::Text(format!("Current Directory: {}", path.display()))
            } else {
                match backend.get_metadata(&path).await {
                    Ok(meta) if meta.is_dir => {
                        match backend.list_directory(&path).await {
                            Ok(entries) => PreviewData::Directory(entries),
                            Err(e) => PreviewData::Text(format!("Failed to list directory: {}", e)),
                        }
                    }
                    Ok(meta) => {
                        let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("").to_lowercase();
                        if ["png", "jpg", "jpeg", "gif", "webp"].contains(&ext.as_str()) {
                            if let Ok(raw_data) = backend.read_file(&path).await {
                                let mem_limit = total_memory / 100;
                                if raw_data.len() as u64 > mem_limit {
                                    PreviewData::Text(format!("Image too large (>{:.1}MB)", raw_data.len() as f64 / 1_048_576.0))
                                } else {
                                    match image::load_from_memory(&raw_data) {
                                        Ok(img) => PreviewData::Image(img),
                                        Err(e) => PreviewData::Text(format!("Failed to load image: {}", e)),
                                    }
                                }
                            } else { PreviewData::Text("Failed to read image file".to_string()) }
                        } else if ["zip", "tar", "gz", "tgz"].contains(&ext.as_str()) {
                            match crate::core::archive::list_archive_contents(backend.as_ref(), &path, meta.size).await {
                                Ok(content) => PreviewData::Text(content),
                                Err(e) => PreviewData::Text(format!("Failed to preview archive: {}", e)),
                            }
                        } else if meta.size < config.preview_max_size {
                            if let Ok(raw_data) = backend.read_file(&path).await {
                                if let Ok(text) = String::from_utf8(raw_data.clone()) {
                                    PreviewData::Text(text)
                                } else {
                                    PreviewData::Binary(raw_data)
                                }
                            } else { PreviewData::Text("Failed to read file".to_string()) }
                        } else {
                            PreviewData::Text(format!("File too large (>{:.1}MB)", config.preview_max_size as f64 / 1_048_576.0))
                        }
                    }
                    Err(e) => PreviewData::Text(format!("Failed to get metadata: {}", e)),
                }
            };

            if !token.is_cancelled() {
                let _ = tx.send(TuiEvent::Backend(BackendEvent::PreviewLoaded { path, data })).await;
            }
        });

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
            self.preview_pan.1 += delta * 20; 
            return;
        }
        let (current, max): (usize, usize) = match self.view_mode {
            ViewMode::Explorer => {
                if self.action_menu_open { (self.action_menu_state.selected().unwrap_or(0), self.config.actions.len()) }
                else if self.focus == Focus::Explorer { (self.table_state.selected().unwrap_or(0), self.entries.len()) }
                else { (0, 0) }
            },
            ViewMode::Duplicates => {
                if self.focus == Focus::DuplicateGroups { (self.list_state.selected().unwrap_or(0), self.duplicates.len()) }
                else if self.focus == Focus::DuplicatePaths {
                    let group_idx = self.list_state.selected().unwrap_or(0);
                    let paths_len = self.duplicates.get(group_idx).map(|(_, p)| p.len()).unwrap_or(0);
                    (self.path_list_state.selected().unwrap_or(0), paths_len)
                } else { (0, 0) }
            },
            ViewMode::Search => (self.list_state.selected().unwrap_or(0), self.search_results.len()),
            ViewMode::Tasks => (self.list_state.selected().unwrap_or(0), self.tasks.len()),
        };
        if max == 0 { return; }
        let next = if delta > 0 { (current + delta as usize).min(max.saturating_sub(1)) } 
                   else { current.saturating_sub(delta.unsigned_abs() as usize) };
        match self.view_mode {
            ViewMode::Explorer => {
                if self.action_menu_open { self.action_menu_state.select(Some(next)); }
                else if self.focus == Focus::Explorer { self.table_state.select(Some(next)); }
            },
            ViewMode::Duplicates => {
                if self.focus == Focus::DuplicateGroups { self.list_state.select(Some(next)); self.path_list_state.select(Some(0)); }
                else if self.focus == Focus::DuplicatePaths { self.path_list_state.select(Some(next)); }
            },
            ViewMode::Search | ViewMode::Tasks => self.list_state.select(Some(next)),
        }
    }

    pub fn move_preview_horizontal(&mut self, mut delta: i32) {
        if self.config.reverse_scroll { delta = -delta; }
        if self.focus == Focus::Preview && self.preview_image.is_some() { self.preview_pan.0 += delta * 20; }
    }

    pub fn zoom_preview(&mut self, delta: f32) {
        if self.focus == Focus::Preview && self.preview_image.is_some() { self.preview_zoom = (self.preview_zoom + delta).clamp(0.1, 10.0); }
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
        let header_height = 1;
        let border_height = 1;
        let top_offset = self.explorer_area.y + border_height + header_height;
        if y >= top_offset && y < self.explorer_area.y + self.explorer_area.height - border_height {
            let clicked_row = (y - top_offset) as usize;
            let offset = self.table_state.offset();
            let index = offset + clicked_row;
            if index < self.entries.len() {
                self.table_state.select(Some(index));
                let _ = self.update_preview().await;
                return true;
            }
        }
        false
    }

    pub async fn handle_mouse_event(&mut self, mouse: MouseEvent) -> Result<()> {
        match mouse.kind {
            MouseEventKind::Down(MouseButton::Left) => {
                let (x, y) = (mouse.column, mouse.row);
                if x >= self.explorer_area.x && x < self.explorer_area.x + self.explorer_area.width &&
                   y >= self.explorer_area.y && y < self.explorer_area.y + self.explorer_area.height {
                    self.focus = Focus::Explorer;
                    self.menu_position = None;
                    if self.select_at(y).await {
                        let now = std::time::Instant::now();
                        if let Some((last_time, last_x, last_y)) = self.last_click {
                            if now.duration_since(last_time).as_millis() < 500 && x == last_x && y == last_y {
                                if self.view_mode == ViewMode::Explorer {
                                    let selected = self.table_state.selected().unwrap_or(0);
                                    if let Some(entry) = self.entries.get(selected).cloned() {
                                        if entry.is_dir { self.current_dir = entry.path; self.refresh().await?; }
                                    }
                                }
                            }
                        }
                        self.last_click = Some((now, x, y));
                    }
                } else if x >= self.preview_area.x && x < self.preview_area.x + self.preview_area.width &&
                          y >= self.preview_area.y && y < self.preview_area.y + self.preview_area.height {
                    self.focus = Focus::Preview;
                    self.menu_position = None;
                }
            }
            MouseEventKind::Down(MouseButton::Right) => {
                let (x, y) = (mouse.column, mouse.row);
                if x >= self.explorer_area.x && x < self.explorer_area.x + self.explorer_area.width &&
                   y >= self.explorer_area.y && y < self.explorer_area.y + self.explorer_area.height {
                    self.focus = Focus::Explorer;
                    if self.select_at(y).await {
                        self.action_menu_open = true;
                        self.action_menu_state.select(Some(0));
                        self.menu_position = Some((x, y));
                    }
                }
            }
            MouseEventKind::ScrollUp => { self.move_selection(-3); let _ = self.update_preview().await; }
            MouseEventKind::ScrollDown => { self.move_selection(3); let _ = self.update_preview().await; }
            _ => {}
        }
        Ok(())
    }

    pub fn toggle_focus(&mut self) {
        self.focus = match (self.view_mode.clone(), self.focus) {
            (ViewMode::Explorer, Focus::Explorer) => {
                let selected = self.table_state.selected().unwrap_or(0);
                if let Some(entry) = self.entries.get(selected) {
                    if self.terminals.contains_key(&entry.path) {
                        self.active_terminal = Some(entry.path.clone());
                        Focus::Terminal
                    } else {
                        Focus::Preview
                    }
                } else {
                    Focus::Preview
                }
            }
            (ViewMode::Explorer, Focus::Preview) | (ViewMode::Explorer, Focus::Terminal) => Focus::Explorer,
            (ViewMode::Duplicates, Focus::DuplicateGroups) => Focus::DuplicatePaths,
            (ViewMode::Duplicates, Focus::DuplicatePaths) => Focus::Preview,
            (ViewMode::Duplicates, Focus::Preview) => Focus::DuplicateGroups,
            (_, f) => f,
        };
    }

    pub fn toggle_guide_overlay(&mut self) { self.show_guide_overlay = !self.show_guide_overlay; }
    pub fn toggle_help(&mut self) { self.show_help = !self.show_help; }

    pub fn is_image_file(&self, path: &Path) -> bool {
        let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("").to_lowercase();
        ["png", "jpg", "jpeg", "gif", "webp"].contains(&ext.as_str())
    }

    pub fn is_archive_file(&self, path: &Path) -> bool {
        let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("").to_lowercase();
        ["zip", "tar", "gz", "tgz"].contains(&ext.as_str())
    }

    pub async fn next_image(&mut self) -> Result<()> {
        if self.entries.is_empty() { self.slideshow_active = false; return Ok(()); }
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
        let is_current_image = self.entries.get(current).map(|e| !e.is_dir && self.is_image_file(&e.path)).unwrap_or(false);
        if is_current_image {
            self.last_slideshow_tick = Instant::now();
        } else {
            self.slideshow_active = false;
        }
        Ok(())
    }

    pub async fn prev_image(&mut self) -> Result<()> {
        if self.entries.is_empty() { self.slideshow_active = false; return Ok(()); }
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
        let is_current_image = self.entries.get(current).map(|e| !e.is_dir && self.is_image_file(&e.path)).unwrap_or(false);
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
            let parent_abs = std::fs::canonicalize(parent)?;
            self.current_dir = parent_abs;
            self.refresh().await?;
        }
        Ok(())
    }

    pub fn toggle_mark(&mut self) {
        if self.view_mode == ViewMode::Duplicates && self.focus == Focus::DuplicatePaths {
            let group_idx = self.list_state.selected().unwrap_or(0);
            let path_idx = self.path_list_state.selected().unwrap_or(0);
            if let Some((_, paths)) = self.duplicates.get(group_idx) {
                if let Some(path) = paths.get(path_idx) {
                    if self.marked_paths.contains(path) { self.marked_paths.remove(path); }
                    else { self.marked_paths.insert(path.clone()); }
                }
            }
        } else if self.view_mode == ViewMode::Explorer {
            let idx = self.table_state.selected().unwrap_or(0);
            if let Some(entry) = self.entries.get(idx) {
                if self.selected_paths.contains(&entry.path) { self.selected_paths.remove(&entry.path); }
                else { self.selected_paths.insert(entry.path.clone()); }
            }
        }
    }

    pub fn mark_all_in_group(&mut self) {
        if self.view_mode == ViewMode::Duplicates {
            let idx = self.list_state.selected().unwrap_or(0);
            if let Some((_, paths)) = self.duplicates.get(idx) {
                for p in paths { self.marked_paths.insert(p.clone()); }
            }
        }
    }

    pub fn invert_marks_in_group(&mut self) {
        if self.view_mode == ViewMode::Duplicates {
            let idx = self.list_state.selected().unwrap_or(0);
            if let Some((_, paths)) = self.duplicates.get(idx) {
                for p in paths {
                    if self.marked_paths.contains(p) { self.marked_paths.remove(p); }
                    else { self.marked_paths.insert(p.clone()); }
                }
            }
        }
    }

    pub async fn mark_smart(&mut self, leave_newest: bool) -> Result<()> {
        if self.view_mode == ViewMode::Duplicates {
            let idx = self.list_state.selected().unwrap_or(0);
            if let Some((_, paths)) = self.duplicates.get(idx) {
                let mut path_meta = Vec::new();
                for p in paths {
                    let meta = self.backend.get_metadata(p).await?;
                    path_meta.push((p.clone(), meta.modified));
                }
                path_meta.sort_by(|a, b| a.1.cmp(&b.1));
                let to_keep = if leave_newest { path_meta.last() } else { path_meta.first() };
                if let Some((keep_p, _)) = to_keep {
                    for p in paths { if p != keep_p { self.marked_paths.insert(p.clone()); } }
                }
            }
        }
        Ok(())
    }

    pub async fn delete_marked(&mut self) -> Result<()> {
        for p in self.marked_paths.drain() { let _ = self.backend.delete_file(&p).await; }
        self.error_message = Some("Marked files deleted".to_string());
        Ok(())
    }

    pub fn cancel_task(&mut self) {
        if let Some(token) = self.cancel_token.take() {
            token.cancel();
            self.is_loading = false;
            if let Some(last) = self.tasks.iter_mut().rev().find(|t| t.status == TaskStatus::Running) { last.status = TaskStatus::Cancelled; }
            self.error_message = Some("Task cancelled".to_string());
        }
    }

    pub fn cancel_task_at(&mut self, index: usize) {
        let tasks_len = self.tasks.len();
        if index < tasks_len {
            let actual_idx = tasks_len - 1 - index;
            if let Some(task) = self.tasks.get_mut(actual_idx) {
                if task.status == TaskStatus::Running {
                    if let Some(token) = task.cancel_token.take() { token.cancel(); }
                    task.status = TaskStatus::Cancelled;
                    if let Some(TaskData::Editor(ref p)) = task.data {
                        self.terminals.remove(p);
                        if self.active_terminal.as_ref() == Some(p) { self.active_terminal = None; if self.focus == Focus::Terminal { self.focus = Focus::Explorer; } }
                    }
                    self.error_message = Some(format!("Task '{}' cancelled", task.description));
                }
            }
        }
    }

    pub async fn run_duplicate_search(&mut self) -> Result<()> {
        let (tx, rx) = tokio::sync::mpsc::channel(100);
        let token = CancellationToken::new();
        self.cancel_token = Some(token.clone());
        self.progress_rx = Some(rx);
        self.is_loading = true;
        let task_id = self.tasks.len();
        self.tasks.push(TaskRecord { 
            id: task_id, description: format!("Duplicates in {}", self.current_dir.display()), 
            status: TaskStatus::Running, data: None, timestamp: chrono::Local::now(), 
            cwd: self.current_dir.clone(), cancel_token: Some(token.clone()),
        });
        let backend = Arc::clone(&self.backend);
        let detector = Arc::clone(&self.duplicate_detector);
        let root = self.current_dir.clone();
        tokio::spawn(async move { detector.find_duplicates(backend.as_ref(), &root, Some(tx), token).await });
        Ok(())
    }

    pub async fn run_keyword_search(&mut self) -> Result<()> {
        let (tx, rx) = tokio::sync::mpsc::channel(100);
        let token = CancellationToken::new();
        self.cancel_token = Some(token.clone());
        self.progress_rx = Some(rx);
        self.is_loading = true;
        let task_id = self.tasks.len();
        let query = self.input_value.clone();
        self.tasks.push(TaskRecord { 
            id: task_id, description: format!("Search '{}' in {}", query, self.current_dir.display()), 
            status: TaskStatus::Running, data: None, timestamp: chrono::Local::now(), 
            cwd: self.current_dir.clone(), cancel_token: Some(token.clone()),
        });
        let backend = Arc::clone(&self.backend);
        let root = self.current_dir.clone();
        tokio::spawn(async move { SearchEngine::search(backend.as_ref(), &root, &query, tx, token).await });
        Ok(())
    }

    pub async fn jump_to_last_result(&mut self) {
        let task_info = self.tasks.iter().rev()
            .find(|t| t.status == TaskStatus::Finished && t.data.is_some())
            .map(|t| (t.cwd.clone(), t.data.clone()));
        if let Some((task_cwd, Some(data))) = task_info {
            match data {
                TaskData::Duplicates(d) => { self.duplicates = d; self.view_mode = ViewMode::Duplicates; self.focus = Focus::DuplicateGroups; },
                TaskData::Search(s) => { self.search_results = s; self.view_mode = ViewMode::Search; self.focus = Focus::Explorer; },
                TaskData::Editor(p) => { self.current_dir = task_cwd; let _ = self.refresh().await; self.active_terminal = Some(p); self.focus = Focus::Terminal; }
            }
            self.list_state.select(Some(0));
            let _ = self.update_preview().await;
        }
    }

    pub fn start_terminal(&mut self, target_path: PathBuf, command: &str, rows: u16, cols: u16) -> Result<()> {
        let session = TerminalSession::new(command, &self.current_dir, rows, cols)?;
        self.terminals.insert(target_path.clone(), session);
        self.active_terminal = Some(target_path);
        self.focus = Focus::Terminal;
        Ok(())
    }

    pub fn open_in_editor(&mut self) -> Result<()> {
        let selected = self.table_state.selected().unwrap_or(0);
        if let Some(entry) = self.entries.get(selected) {
            let target_path = entry.path.clone();
            
            // Preview area inner size
            let rows = self.preview_area.height.saturating_sub(2);
            let cols = self.preview_area.width.saturating_sub(2);

            if let Some(session) = self.terminals.get_mut(&target_path) {
                let _ = session.resize(rows, cols);
                self.active_terminal = Some(target_path);
                self.focus = Focus::Terminal;
                return Ok(());
            }

            let is_current = self.config.show_current && target_path == self.current_dir && (selected == 0 || (selected == 1 && self.config.show_dotdot));
            let command = if is_current { std::env::var("SHELL").unwrap_or_else(|_| "/bin/bash".to_string()) }
                         else if !entry.is_dir { 
                             let editor = self.config.editor_command.clone().or_else(|| std::env::var("EDITOR").ok()).unwrap_or_else(|| "vim".to_string());
                             format!("{} \"{}\"", editor, target_path.to_string_lossy())
                         } else { return Ok(()); };
            
            self.start_terminal(target_path.clone(), &command, rows, cols)?;
            let task_id = self.tasks.len();
            let token = CancellationToken::new();
            self.tasks.push(TaskRecord {
                id: task_id, description: format!("Terminal: {}", command), status: TaskStatus::Running,
                data: Some(TaskData::Editor(target_path)), timestamp: chrono::Local::now(),
                cwd: self.current_dir.clone(), cancel_token: Some(token),
            });
        }
        Ok(())
    }

    pub fn complete_path(&mut self) {
        if self.completions.is_empty() {
            let path = PathBuf::from(&self.input_value);
            let (parent, partial) = if self.input_value.ends_with('/') { (path.clone(), "") } 
                                   else { (path.parent().unwrap_or_else(|| std::path::Path::new(".")).to_path_buf(), path.file_name().and_then(|n| n.to_str()).unwrap_or("")) };
            if let Ok(entries) = std::fs::read_dir(parent) {
                let mut matches: Vec<String> = entries.filter_map(|e| e.ok()).filter_map(|e| {
                    let name = e.file_name().to_string_lossy().to_string();
                    if name.starts_with(partial) {
                        let mut full = e.path().to_string_lossy().to_string();
                        if e.path().is_dir() { full.push('/'); }
                        Some(full)
                    } else { None }
                }).collect();
                matches.sort();
                if !matches.is_empty() { self.completions = matches; self.completion_index = Some(0); self.input_value = self.completions[0].clone(); }
            }
        } else {
            let idx = (self.completion_index.unwrap_or(0) + 1) % self.completions.len();
            self.completion_index = Some(idx);
            self.input_value = self.completions[idx].clone();
        }
    }

    pub fn execute_pending_action(&mut self) -> Result<()> {
        if let Some(a) = self.pending_action.take() {
            let selected: Vec<PathBuf> = if self.selected_paths.is_empty() {
                self.entries.get(self.table_state.selected().unwrap_or(0)).map(|e| vec![e.path.clone()]).unwrap_or_default()
            } else { self.selected_paths.iter().cloned().collect() };
            
            let commands = ActionRunner::format_command(&a.command, &selected, &self.action_inputs, a.bulk, &a.separator);
            
            if commands.is_empty() { return Ok(()); }

            if commands.len() == 1 {
                // Single command (Bulk mode or 1 file): Run in terminal
                let cmd_str = &commands[0];
                let target = self.current_dir.join("__action__");
                self.start_terminal(target.clone(), cmd_str, 20, 60)?;
                let task_id = self.tasks.len();
                let token = CancellationToken::new();
                self.tasks.push(TaskRecord {
                    id: task_id, description: format!("Action: {}", a.name), status: TaskStatus::Running,
                    data: Some(TaskData::Editor(target)), timestamp: chrono::Local::now(),
                    cwd: self.current_dir.clone(), cancel_token: Some(token),
                });
            } else {
                // Multiple commands (Parallel mode or chunked bulk): Run in background
                let (tx, rx) = tokio::sync::mpsc::channel(100);
                self.progress_rx = Some(rx);
                self.is_loading = true;
                
                let task_id = self.tasks.len();
                let token = CancellationToken::new();
                self.tasks.push(TaskRecord {
                    id: task_id, description: format!("Bulk Action: {} ({} cmds)", a.name, commands.len()), 
                    status: TaskStatus::Running, data: None, timestamp: chrono::Local::now(),
                    cwd: self.current_dir.clone(), cancel_token: Some(token.clone()),
                });

                let commands_clone = commands.clone();
                let cwd = self.current_dir.clone();
                tokio::spawn(async move {
                    use std::process::Command;
                    let total = commands_clone.len();
                    for (i, cmd) in commands_clone.iter().enumerate() {
                        if token.is_cancelled() { break; }
                        let _ = tx.send(ProgressUpdate::Running { 
                            current: (i + 1) as u64, 
                            total: total as u64, 
                            message: format!("Executing: {}", cmd) 
                        }).await;
                        
                        // Execute shell command
                        let status = if cfg!(target_os = "windows") {
                            Command::new("cmd").args(["/C", cmd]).current_dir(&cwd).status()
                        } else {
                            Command::new("sh").args(["-c", cmd]).current_dir(&cwd).status()
                        };

                        if let Err(e) = status {
                            let _ = tx.send(ProgressUpdate::Error(format!("Command failed: {}", e))).await;
                            return;
                        }
                    }
                    let _ = tx.send(ProgressUpdate::Finished("Completed all commands".to_string(), None)).await;
                });
            }
        }
        self.input_mode = InputMode::Normal;
        Ok(())
    }
}
