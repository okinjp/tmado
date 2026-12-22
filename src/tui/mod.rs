use ratatui::{
    backend::CrosstermBackend,
    widgets::{Block, Borders, List, ListItem, Paragraph, Table, Row, Cell, TableState, ListState, Clear},
    layout::{Layout, Constraint, Direction, Rect},
    Terminal,
    style::{Color, Modifier, Style, Stylize},
};
use crossterm::{
    event::{self, DisableMouseCapture, EnableMouseCapture, Event, KeyCode, KeyModifiers},
    execute,
    terminal::{disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen},
};
use std::{io, path::{Path, PathBuf}, sync::Arc, collections::{HashSet, HashMap}};
use anyhow::Result;
use syntect::parsing::SyntaxSet;
use syntect::highlighting::ThemeSet;
use ratatui_image::{picker::Picker, protocol::StatefulProtocol};
use crate::core::{StorageBackend, local::LocalBackend, FileMetadata, DuplicateDetector, SearchEngine, TaskData, ActionRunner, config::{Config, ActionConfig}, terminal::TerminalSession};
use tasks::{TaskClass, TaskEvent, TaskId, TaskKind, TaskManager, TaskStatus, TaskUpdate, PendingTerminal, spawn_core_task};

mod tasks;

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
    pub sort_by: SortBy,
    pub focus: Focus,
    pub show_help: bool,
    pub input_mode: InputMode,
    pub input_value: String,
    pub error_message: Option<String>,
    pub task_manager: TaskManager,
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
    pub active_terminal: Option<PathBuf>, // Key to terminals map
    pub terminals: HashMap<PathBuf, TerminalSession>,
    pub preview_image: Option<StatefulProtocol>,
    pub esc_timer: Option<std::time::Instant>,
    pub ctrl_a_active: bool,
    pub pending_action: Option<ActionConfig>,
    pub action_inputs: Vec<String>,
    pub action_placeholders: Vec<(usize, String)>,
    pub action_focus_idx: usize,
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
        
        let picker = if std::env::var("TMUX").is_ok()
            || std::env::var("TERM")
                .map(|term| term.starts_with("tmux") || term.starts_with("screen"))
                .unwrap_or(false)
        {
            // A detached/outer-multiplexer terminal may not answer capability
            // queries; fall back to halfblocks without risking the query
            // timeout leaving a stdin reader that swallows the first key.
            Picker::halfblocks()
        } else {
            Picker::from_query_stdio().unwrap_or_else(|_| Picker::halfblocks())
        };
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
            sort_by: SortBy::Name,
            focus: Focus::Explorer,
            show_help: false,
            input_mode: InputMode::Normal,
            input_value: String::new(),
            error_message: None,
            task_manager: TaskManager::new(&final_config.tasks),
            config: final_config,
            syntax_set: SyntaxSet::load_defaults_newlines(),
            theme_set: ThemeSet::load_defaults(),
            picker: Some(picker),
            waiting_to_quit: false,
            marked_paths: HashSet::new(),
            selected_paths: HashSet::new(),
            completions: Vec::new(),
            completion_index: None,
            action_menu_open: false,
            active_terminal: None,
            terminals: HashMap::new(),
            preview_image: None,
            esc_timer: None,
            ctrl_a_active: false,
            pending_action: None,
            action_inputs: Vec::new(),
            action_placeholders: Vec::new(),
            action_focus_idx: 0,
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
            // Assume relative to current if no prefix and not absolute
            let path = self.current_dir.join(path_str);
            if let Ok(canon) = std::fs::canonicalize(&path) {
                if canon.is_dir() {
                    (None, canon) // Keep current backend
                } else {
                    anyhow::bail!("Path is not a directory")
                }
            } else {
                // If it's a cloud path, it might not be canonicalizable locally
                // but we handled those with prefixes already.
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

    fn get_highlighted_preview(&self, _path: &Path, content: &str) -> String {
        // Simple plain text for now, but syntax set is loaded and ready for mapping colors later.
        content.to_string()
    }

    pub async fn refresh(&mut self) -> Result<()> {
        log::debug!("Refreshing directory: {:?}", self.current_dir);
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
        
        if self.table_state.selected().is_none() || self.view_mode != ViewMode::Explorer {
            self.table_state.select(Some(default_idx.min(self.entries.len().saturating_sub(1))));
        }
        
        self.update_preview().await?;
        Ok(())
    }

    fn sort_entries(&mut self) {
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
                        } else if entry.size < self.config.preview_max_size {
                            if let Ok(data) = self.backend.read_file(&entry.path).await {
                                let ext = entry.path.extension().and_then(|e| e.to_str()).unwrap_or("").to_lowercase();
                                if ["png", "jpg", "jpeg", "gif", "webp"].contains(&ext.as_str()) {
                                    let mut image_loaded = false;
                                    if let Some(picker) = &self.picker {
                                        if let Ok(dyn_img) = image::load_from_memory(&data) {
                                            self.preview_image = Some(picker.new_resize_protocol(dyn_img));
                                            self.preview_content = format!("Image: {}", entry.path.display());
                                            image_loaded = true;
                                        }
                                    }
                                    if !image_loaded {
                                        self.preview_image = None;
                                        self.preview_content = self.get_hex_dump(&data);
                                    }
                                } else if let Ok(content) = String::from_utf8(data.clone()) {
                                    self.preview_image = None;
                                    self.preview_content = self.get_highlighted_preview(&entry.path, &content);
                                } else {
                                    self.preview_image = None;
                                    self.preview_content = self.get_hex_dump(&data);
                                }
                            } else { self.preview_content = "Failed to read file".to_string(); }
                        } else { self.preview_content = format!("File too large to preview (>{:.1}MB)", self.config.preview_max_size as f64 / 1_048_576.0); }
                    }
                } else { self.preview_content = String::new(); }
            },
            ViewMode::Search => {
                let selected = self.list_state.selected().unwrap_or(0);
                if let Some(path) = self.search_results.get(selected) {
                    if self.terminals.contains_key(path) {
                        self.active_terminal = Some(path.clone());
                    } else {
                        self.active_terminal = None;
                        if let Ok(data) = self.backend.read_file(path).await {
                            if let Ok(content) = String::from_utf8(data.clone()) {
                                self.preview_content = self.get_highlighted_preview(path, &content);
                            } else {
                                self.preview_content = self.get_hex_dump(&data);
                            }
                        } else { self.preview_content = "Failed to read file".to_string(); }
                    }
                }
            },
            ViewMode::Duplicates => {
                let group_idx = self.list_state.selected().unwrap_or(0);
                if let Some((_, paths)) = self.duplicates.get(group_idx) {
                    let path_idx = self.path_list_state.selected().unwrap_or(0);
                    if let Some(path) = paths.get(path_idx) {
                        if self.terminals.contains_key(path) {
                            self.active_terminal = Some(path.clone());
                        } else {
                            self.active_terminal = None;
                            if self.config.duplicate_preview {
                                if let Ok(data) = self.backend.read_file(path).await {
                                    if let Ok(content) = String::from_utf8(data.clone()) {
                                        self.preview_content = self.get_highlighted_preview(path, &content);
                                    } else {
                                        self.preview_content = self.get_hex_dump(&data);
                                    }
                                } else { self.preview_content = "Failed to read file".to_string(); }
                            } else { self.preview_content = format!("Selected Path: {}", path.display()); }
                        }
                    }
                }
            },

            ViewMode::Tasks => {
                let selected = self.list_state.selected().unwrap_or(0);
                if let Some(task) = self.task_manager.tasks().iter().rev().nth(selected) {
                    let mut details = format!(
                        "Description: {}\nStatus: {}\nStarted: {}\nCWD: {}\n",
                        task.description,
                        task.status.label(),
                        task.timestamp.format("%Y-%m-%d %H:%M:%S"),
                        task.cwd.display()
                    );
                    if let Some(finished) = task.finished_at {
                        details.push_str(&format!(
                            "Finished: {}\n",
                            finished.format("%Y-%m-%d %H:%M:%S")
                        ));
                    }
                    if let Some(TaskStatus::Failed(error)) = Some(&task.status) {
                        details.push_str(&format!("Error: {}\n", error));
                    }
                    if let Some(progress) = &task.progress {
                        details.push_str(&format!("Progress: {}\n", progress.message));
                        if progress.total > 0 {
                            details.push_str(&format!(
                                "  {}/{} ({})\n",
                                progress.current, progress.total, progress.phase
                            ));
                        }
                    }
                    if let Some(message) = &task.result_message {
                        details.push_str(&format!("Result: {}\n", message));
                    }
                    details.push_str("\nResults Summary:\n");
                    if let Some(ref data) = task.result {
                        match data {
                            TaskData::Duplicates(groups) => {
                                details.push_str(&format!("{} duplicate groups found.\n", groups.len()));
                                for (h, p) in groups.iter().take(5) {
                                    details.push_str(&format!(
                                        "  - {}...: {} files\n",
                                        &h[..h.len().min(8)],
                                        p.len()
                                    ));
                                }
                            }
                            TaskData::Search(matches) => {
                                details.push_str(&format!("{} matches found.\n", matches.len()));
                                for p in matches.iter().take(10) {
                                    details.push_str(&format!("  - {}\n", p.display()));
                                }
                            }
                            TaskData::Editor(p) => {
                                details.push_str(&format!("Editor/Terminal open for: {}\n", p.display()));
                            }
                        }
                    }
                    self.preview_content = details;
                }
            }
        }
        Ok(())
    }

    pub fn move_selection(&mut self, delta: i32) {
        let (current, max): (usize, usize) = match self.view_mode {
            ViewMode::Explorer => {
                if self.action_menu_open { (self.action_menu_state.selected().unwrap_or(0), self.config.actions.len()) }
                else if self.focus == Focus::Explorer { (self.table_state.selected().unwrap_or(0), self.entries.len()) }
                else { (self.preview_scroll as usize, 1000) }
            },
            ViewMode::Duplicates => {
                if self.focus == Focus::DuplicateGroups { (self.list_state.selected().unwrap_or(0), self.duplicates.len()) }
                else if self.focus == Focus::DuplicatePaths {
                    let group_idx = self.list_state.selected().unwrap_or(0);
                    let paths_len = self.duplicates.get(group_idx).map(|(_, p)| p.len()).unwrap_or(0);
                    (self.path_list_state.selected().unwrap_or(0), paths_len)
                } else { (self.preview_scroll as usize, 1000) }
            },
            ViewMode::Search => (self.list_state.selected().unwrap_or(0), self.search_results.len()),
            ViewMode::Tasks => (self.list_state.selected().unwrap_or(0), self.task_manager.tasks().len()),
        };

        if self.focus == Focus::Preview || self.focus == Focus::Terminal {
            if delta > 0 { self.preview_scroll = self.preview_scroll.saturating_add(delta as u16); }
            else { self.preview_scroll = self.preview_scroll.saturating_sub(delta.unsigned_abs() as u16); }
            return;
        }

        if max == 0 { return; }
        let next = if delta > 0 { (current + delta as usize).min(max.saturating_sub(1)) } 
                   else { current.saturating_sub(delta.unsigned_abs() as usize) };

        match self.view_mode {
            ViewMode::Explorer => {
                if self.action_menu_open { self.action_menu_state.select(Some(next)); }
                else { self.table_state.select(Some(next)); }
            },
            ViewMode::Duplicates => {
                if self.focus == Focus::DuplicateGroups { self.list_state.select(Some(next)); self.path_list_state.select(Some(0)); }
                else { self.path_list_state.select(Some(next)); }
            },
            ViewMode::Search | ViewMode::Tasks => self.list_state.select(Some(next)),
        }
    }

    pub fn toggle_focus(&mut self) {
        self.focus = match (self.view_mode.clone(), self.focus) {
            (ViewMode::Explorer, Focus::Explorer) => Focus::Preview,
            (ViewMode::Explorer, Focus::Preview) => Focus::Explorer,
            (ViewMode::Duplicates, Focus::DuplicateGroups) => Focus::DuplicatePaths,
            (ViewMode::Duplicates, Focus::DuplicatePaths) => Focus::Preview,
            (ViewMode::Duplicates, Focus::Preview) => Focus::DuplicateGroups,
            (_, f) => f,
        };
    }

    pub fn toggle_help(&mut self) { self.show_help = !self.show_help; }

    pub async fn move_selection_and_update_preview(&mut self, delta: i32) {
        let should_update_preview = self.focus != Focus::Preview
            && self.focus != Focus::Terminal
            && !self.action_menu_open;
        self.move_selection(delta);
        if should_update_preview {
            let _ = self.update_preview().await;
        }
    }

    pub async fn go_to_parent(&mut self) -> Result<()> {
        if let Some(parent) = self.current_dir.parent() {
            // Avoid std::fs::canonicalize here: cloud backends use virtual
            // paths that do not exist on the local filesystem.
            self.current_dir = parent.to_path_buf();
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
        let mut paths: HashSet<PathBuf> = self.marked_paths.drain().collect();
        if self.view_mode == ViewMode::Explorer {
            paths.extend(self.selected_paths.drain());
        }
        if paths.is_empty() {
            return Ok(());
        }

        let total = paths.len();
        let mut deleted = HashSet::new();
        let mut errors = Vec::new();
        for p in paths {
            match self.backend.delete_file(&p).await {
                Ok(()) => { deleted.insert(p); }
                Err(e) => { errors.push(format!("{}: {}", p.display(), e)); }
            }
        }

        for (_, dup_paths) in &mut self.duplicates {
            dup_paths.retain(|p| !deleted.contains(p));
        }
        self.duplicates.retain(|(_, dup_paths)| dup_paths.len() > 1);

        if errors.is_empty() {
            self.error_message = Some(format!("Deleted {} file(s)", deleted.len()));
        } else {
            self.error_message = Some(format!(
                "Deleted {}/{}; failed: {}",
                deleted.len(),
                total,
                errors.join("; ")
            ));
        }
        let _ = self.refresh().await;
        Ok(())
    }

    pub fn cancel_task_by_id(&mut self, id: TaskId) {
        let Some(task) = self.task_manager.get(id) else { return; };
        let status = task.status.clone();
        let kind = task.kind.clone();
        let description = task.description.clone();
        match status {
            TaskStatus::Queued => {
                self.task_manager.scan_queue.retain(|qid| *qid != id);
                self.task_manager.terminal_queue.retain(|job| job.id != id);
                self.task_manager.mark_cancelled(id);
                self.error_message = Some(format!("Task '{}' cancelled", description));
                self.pump_tasks();
            }
            TaskStatus::Running => match kind {
                TaskKind::DuplicateSearch { .. } | TaskKind::KeywordSearch { .. } => {
                    self.task_manager.mark_cancelling(id);
                    self.error_message = Some(format!("Cancelling task '{}'", description));
                }
                TaskKind::Terminal { path, .. } | TaskKind::Action { path, .. } => {
                    if let Some(mut session) = self.terminals.remove(&path) {
                        let _ = session.kill();
                    }
                    if self.active_terminal.as_ref() == Some(&path) {
                        self.active_terminal = None;
                        if self.focus == Focus::Terminal {
                            self.focus = Focus::Explorer;
                        }
                    }
                    self.task_manager.mark_cancelled(id);
                    self.error_message = Some(format!("Task '{}' cancelled", description));
                    self.pump_tasks();
                }
            },
            _ => {}
        }
    }

    pub fn cancel_task_at(&mut self, index: usize) {
        // index is from reversed tasks list in UI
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

    pub fn pump_tasks(&mut self) {
        self.start_queued_scans();
        self.start_queued_terminals();
    }

    fn start_queued_scans(&mut self) {
        loop {
            if self.task_manager.active_count(TaskClass::Scan)
                >= self.task_manager.max_concurrent()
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
        }
    }

    fn start_queued_terminals(&mut self) {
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
        }
    }

    fn launch_scan_task(&mut self, id: TaskId) {
        let Some(task) = self.task_manager.get(id) else { return; };
        let kind = task.kind.clone();
        let Some(token) = self.task_manager.cancel_token(id) else { return; };
        self.task_manager.mark_running(id);
        let event_tx = self.task_manager.sender();
        let backend = Arc::clone(&self.backend);
        let detector = Arc::clone(&self.duplicate_detector);
        match kind {
            TaskKind::DuplicateSearch { root } => {
                spawn_core_task(
                    id,
                    token,
                    event_tx,
                    move |progress_tx, work_token| async move {
                        let duplicates = detector
                            .find_duplicates(backend.as_ref(), &root, Some(progress_tx), work_token)
                            .await?;
                        let mut groups: Vec<(String, Vec<PathBuf>)> =
                            duplicates.into_iter().collect();
                        groups.sort_by(|a, b| {
                            b.1.len().cmp(&a.1.len()).then_with(|| a.0.cmp(&b.0))
                        });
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
            _ => {}
        }
    }

    fn submit_scan_task(&mut self, kind: TaskKind, description: String) -> Result<()> {
        log::debug!("submit_scan_task: {}", description);
        if let Some(existing) = self.task_manager.find_active_duplicate(&kind) {
            self.error_message = Some(format!("Task already running (id {})", existing));
            return Ok(());
        }
        let cwd = self.current_dir.clone();
        let (id, _) = self.task_manager.add_task(kind, description, cwd);
        log::debug!("scan task added: id={}", id);
        self.task_manager.scan_queue.push_back(id);
        self.pump_tasks();
        Ok(())
    }

    pub async fn run_duplicate_search(&mut self) -> Result<()> {
        let root = self.current_dir.clone();
        let kind = TaskKind::DuplicateSearch { root: root.clone() };
        let description = format!("Duplicates in {}", root.display());
        self.submit_scan_task(kind, description)
    }

    pub async fn run_keyword_search(&mut self) -> Result<()> {
        let query = self.input_value.clone();
        let root = self.current_dir.clone();
        let kind = TaskKind::KeywordSearch {
            root: root.clone(),
            query: query.clone(),
        };
        let description = format!("Search '{}' in {}", query, root.display());
        self.submit_scan_task(kind, description)
    }

    pub async fn jump_to_last_result(&mut self) {
        let task_info = self
            .task_manager
            .tasks()
            .iter()
            .rev()
            .find(|t| t.status == TaskStatus::Finished && t.result.is_some())
            .map(|t| (t.cwd.clone(), t.kind.clone(), t.result.clone()));

        if let Some((task_cwd, kind, Some(data))) = task_info {
            match (kind, data) {
                (TaskKind::DuplicateSearch { .. }, TaskData::Duplicates(d)) => {
                    self.duplicates = d;
                    self.view_mode = ViewMode::Duplicates;
                    self.focus = Focus::DuplicateGroups;
                }
                (TaskKind::KeywordSearch { .. }, TaskData::Search(s)) => {
                    self.search_results = s;
                    self.view_mode = ViewMode::Search;
                    self.focus = Focus::Explorer;
                }
                (_, TaskData::Editor(p)) => {
                    self.current_dir = task_cwd;
                    let _ = self.refresh().await;
                    self.active_terminal = Some(p);
                    self.focus = Focus::Terminal;
                }
                _ => return,
            }
            self.list_state.select(Some(0));
            let _ = self.update_preview().await;
        }
    }

    pub async fn open_task_at(&mut self, index: usize) {
        let Some(task) = self.task_manager.tasks().iter().rev().nth(index) else {
            return;
        };
        let kind = task.kind.clone();
        let status = task.status.clone();
        let cwd = task.cwd.clone();
        let result = task.result.clone();
        match kind {
            TaskKind::DuplicateSearch { .. } => {
                if status == TaskStatus::Finished {
                    if let Some(TaskData::Duplicates(d)) = result {
                        self.duplicates = d;
                        self.view_mode = ViewMode::Duplicates;
                        self.focus = Focus::DuplicateGroups;
                        self.list_state.select(Some(0));
                        self.path_list_state.select(Some(0));
                        let _ = self.update_preview().await;
                    }
                } else {
                    self.error_message = Some("Task is still running".to_string());
                }
            }
            TaskKind::KeywordSearch { .. } => {
                if status == TaskStatus::Finished {
                    if let Some(TaskData::Search(s)) = result {
                        self.search_results = s;
                        self.view_mode = ViewMode::Search;
                        self.focus = Focus::Explorer;
                        self.list_state.select(Some(0));
                        let _ = self.update_preview().await;
                    }
                } else {
                    self.error_message = Some("Task is still running".to_string());
                }
            }
            TaskKind::Terminal { path, .. } | TaskKind::Action { path, .. } => {
                if self.terminals.contains_key(&path) {
                    self.current_dir = cwd;
                    self.view_mode = ViewMode::Explorer;
                    let _ = self.refresh().await;
                    self.active_terminal = Some(path);
                    self.focus = Focus::Terminal;
                } else {
                    self.error_message = Some("Terminal is no longer running".to_string());
                }
            }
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
        let (id, _) = self.task_manager.add_task(kind, description, cwd.clone());
        let job = PendingTerminal {
            id,
            target_path,
            command,
            cwd,
            rows,
            cols,
        };
        if self.task_manager.active_count(TaskClass::Terminal)
            < self.task_manager.max_terminals()
        {
            self.launch_terminal_job(job, focus_on_start);
        } else {
            self.task_manager.terminal_queue.push_back(job);
            self.error_message = Some(format!(
                "Terminal queued (max {})",
                self.task_manager.max_terminals()
            ));
        }
        Ok(id)
    }

    fn launch_terminal_job(&mut self, job: PendingTerminal, focus_on_start: bool) {
        match TerminalSession::new(&job.command, &job.cwd, job.rows, job.cols) {
            Ok(session) => {
                self.terminals.insert(job.target_path.clone(), session);
                self.task_manager.mark_running(job.id);
                if focus_on_start {
                    self.active_terminal = Some(job.target_path);
                    self.focus = Focus::Terminal;
                }
            }
            Err(error) => {
                self.task_manager.apply_event(TaskEvent {
                    task_id: job.id,
                    update: TaskUpdate::Failed(error.to_string()),
                });
                self.error_message = Some(format!("Failed to start terminal: {}", error));
            }
        }
    }

    pub fn open_in_editor(&mut self, rows: u16, cols: u16) -> Result<()> {
        let selected = self.table_state.selected().unwrap_or(0);
        if let Some(entry) = self.entries.get(selected) {
            let target_path = entry.path.clone();
            if self.terminals.contains_key(&target_path) {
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
            let description = format!("Terminal: {}", command);
            let kind = TaskKind::Terminal {
                path: target_path.clone(),
                command: command.clone(),
            };
            let cwd = self.current_dir.clone();
            self.start_terminal_task(
                kind,
                description,
                target_path,
                command,
                cwd,
                rows,
                cols,
                true,
            )?;
        }
        Ok(())
    }

    fn run_action_task(&mut self, action: &ActionConfig, rows: u16, cols: u16) -> Result<TaskId> {
        let selected: Vec<PathBuf> = if self.selected_paths.is_empty() {
            self.entries
                .get(self.table_state.selected().unwrap_or(0))
                .map(|e| vec![e.path.clone()])
                .unwrap_or_default()
        } else {
            self.selected_paths.iter().cloned().collect()
        };
        let cmd_str = ActionRunner::format_command(&action.command, &selected, &self.action_inputs);
        let target = self.current_dir.join(format!(
            "__action_{}",
            chrono::Local::now().timestamp_micros()
        ));
        let cwd = self.current_dir.clone();
        let kind = TaskKind::Action {
            path: target.clone(),
            name: action.name.clone(),
            command: cmd_str.clone(),
        };
        let description = format!("Action: {}", action.name);
        self.start_terminal_task(
            kind,
            description,
            target,
            cmd_str,
            cwd,
            rows,
            cols,
            true,
        )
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
        if let Some(action) = self.pending_action.take() {
            self.run_action_task(&action, 20, 60)?;
        }
        self.input_mode = InputMode::Normal;
        Ok(())
    }

    pub async fn poll_terminal_tasks(&mut self) {
        let running: Vec<(TaskId, PathBuf)> = self
            .task_manager
            .tasks()
            .iter()
            .filter(|t| t.status == TaskStatus::Running)
            .filter_map(|t| t.kind.terminal_path().map(|p| (t.id, p.clone())))
            .collect();

        let mut exited: Vec<(TaskId, PathBuf, bool, u32)> = Vec::new();
        for (id, path) in running {
            let status = match self.terminals.get_mut(&path) {
                Some(session) => match session.check_exit() {
                    Some((success, code)) => Some((success, code)),
                    None => continue,
                },
                None => Some((false, 1)),
            };
            if let Some((success, code)) = status {
                exited.push((id, path, success, code));
            }
        }

        for (id, path, success, code) in exited {
            let was_active = self.active_terminal.as_ref() == Some(&path);
            self.terminals.remove(&path);
            if was_active {
                self.active_terminal = None;
                if self.focus == Focus::Terminal {
                    self.focus = Focus::Explorer;
                }
            }
            let update = if success {
                TaskUpdate::Finished {
                    message: "Terminal exited".to_string(),
                    data: None,
                }
            } else {
                TaskUpdate::Failed(format!("Terminal exited with code {}", code))
            };
            self.task_manager.apply_event(TaskEvent {
                task_id: id,
                update,
            });
            if was_active {
                let _ = self.refresh().await;
            }
        }
    }
}

pub async fn run_tui(path: PathBuf, skip_confirm: bool, config_path: Option<PathBuf>) -> Result<()> {
    setup_terminal()?;
    let result = run_app(path, skip_confirm, config_path).await;
    restore_terminal()?;
    result
}

fn setup_terminal() -> Result<()> {
    enable_raw_mode()?;
    execute!(io::stdout(), EnterAlternateScreen, EnableMouseCapture)?;
    Ok(())
}

pub fn restore_terminal() -> Result<()> {
    disable_raw_mode()?;
    execute!(io::stdout(), LeaveAlternateScreen, DisableMouseCapture)?;
    Ok(())
}

async fn run_app(path: PathBuf, skip_confirm: bool, config_path: Option<PathBuf>) -> Result<()> {
    let mut terminal = Terminal::new(CrosstermBackend::new(io::stdout()))?;
    let mut db_path = std::env::current_dir()?;
    db_path.push("dd4x_cache.db");
    let mut app = match App::new(path, db_path, config_path, skip_confirm).await {
        Ok(a) => a,
        Err(e) => {
            log::error!("Failed to initialize App: {:?}", e);
            return Err(e);
        }
    };
    let theme_color = match app.config.theme_color.to_lowercase().as_str() { "blue" => Color::Blue, "green" => Color::Green, "cyan" => Color::Cyan, _ => Color::Yellow };

    loop {
        terminal.draw(|f| {
            let main_chunks = Layout::default().direction(Direction::Vertical).constraints([Constraint::Min(0), Constraint::Length(1)]).split(f.area());
            let chunks = Layout::default().direction(Direction::Horizontal).constraints([Constraint::Percentage(40), Constraint::Percentage(60)]).split(main_chunks[0]);


            let mut task_prefix = String::new();
            let running_tasks = app.task_manager.running_count();
            let queued_tasks = app.task_manager.queued_count();
            if running_tasks > 0 || queued_tasks > 0 {
                task_prefix.push_str(&format!(" Tasks: {}", running_tasks));
                if queued_tasks > 0 {
                    task_prefix.push_str(&format!(" ({} queued)", queued_tasks));
                }
                if let Some(task) = app.task_manager.latest_active() {
                    task_prefix.push_str(&format!(" | {}", task.description));
                    if let Some(progress) = &task.progress {
                        if progress.total > 0 {
                            task_prefix.push_str(&format!(
                                " [{}/{}] {}",
                                progress.current, progress.total, progress.message
                            ));
                        } else {
                            task_prefix.push_str(&format!(" {}", progress.message));
                        }
                    }
                }
                task_prefix.push_str(" |");
            }
            let base_status = match app.view_mode {
                ViewMode::Explorer => format!(" Explorer | {} | {} selected | s: Search, d: Dups, a: Actions, q: Quit", app.current_dir.display(), app.selected_paths.len()),
                ViewMode::Duplicates => format!(" Duplicates | {} marked | Space: Mark, x: Delete, Esc: Back", app.marked_paths.len()),
                ViewMode::Tasks => " Tasks | x/c: Cancel selected, Enter: Open, Esc: Back".to_string(),
                _ => format!(" {:?} | Esc: Back", app.view_mode),
            };
            let status_bar = if let Some(err) = &app.error_message {
                format!(" ERROR: {}", err)
            } else {
                format!("{}{}", task_prefix, base_status)
            };
            let status_style = if app.error_message.is_some() { Style::default().bg(Color::Red).fg(Color::White) } else { Style::default().bg(Color::White).fg(Color::Black) };
            f.render_widget(Paragraph::new(status_bar).style(status_style), main_chunks[1]);

            match app.view_mode {
                ViewMode::Explorer => {
                    let rows: Vec<Row> = app.entries.iter().enumerate().map(|(_, e)| {
                        let name = if app.config.show_dotdot && app.current_dir.parent().map(|p| p == e.path).unwrap_or(false) { "..".to_string() }
                                   else if app.config.show_current && e.path == app.current_dir { ".".to_string() }
                                   else { e.path.file_name().unwrap_or_default().to_string_lossy().to_string() };
                        let icon = if e.is_dir { "📁" } else { "📄" };
                        let mark = if app.selected_paths.contains(&e.path) { "[x] " } else { "" };
                        let size = if e.is_dir { "-".to_string() } else { format_size(e.size) };
                        let date = e.modified.map(|m| m.format("%Y-%m-%d %H:%M").to_string()).unwrap_or_default();
                        Row::new(vec![Cell::from(format!("{} {}{}", icon, mark, name)), Cell::from(size), Cell::from(date)])
                    }).collect();
                    let b = Block::default().title(" Files ").borders(Borders::ALL).border_style(if app.focus == Focus::Explorer { Style::default().fg(theme_color) } else { Style::default() });
                    f.render_stateful_widget(Table::new(rows, [Constraint::Percentage(55), Constraint::Percentage(15), Constraint::Percentage(30)]).header(Row::new(vec!["Name", "Size", "Modified"]).style(Style::default().add_modifier(Modifier::BOLD))).row_highlight_style(Style::default().bg(Color::Blue).fg(Color::White)).block(b), chunks[0], &mut app.table_state);
                    
                    let preview_title = if let Some(ref p) = app.active_terminal { format!(" Terminal in {} ", p.display()) } else { " Preview ".to_string() };
                    let pb = Block::default().title(preview_title).borders(Borders::ALL).border_style(if app.focus == Focus::Preview || app.focus == Focus::Terminal { Style::default().fg(theme_color) } else { Style::default() });
                    
                    if app.focus == Focus::Terminal && app.active_terminal.is_some() {
                        let path = app.active_terminal.as_ref().unwrap();
                        if let Some(session) = app.terminals.get(path) {
                            let parser = session.parser.lock().unwrap();
                            let screen = parser.screen();
                            let mut lines = Vec::new();
                            for row in 0..screen.size().0 {
                                let mut line = Vec::new();
                                for col in 0..screen.size().1 {
                                    if let Some(cell) = screen.cell(row, col) {
                                        let mut style = Style::default();
                                        if let Some(fg) = map_color(cell.fgcolor()) { style = style.fg(fg); }
                                        if let Some(bg) = map_color(cell.bgcolor()) { style = style.bg(bg); }
                                        if cell.bold() { style = style.add_modifier(Modifier::BOLD); }
                                        line.push(ratatui::text::Span::styled(cell.contents(), style));
                                    }
                                }
                                lines.push(ratatui::text::Line::from(line));
                            }
                            f.render_widget(Paragraph::new(lines).block(pb), chunks[1]);
                            let cursor = screen.cursor_position();
                            f.set_cursor_position((chunks[1].x + 1 + cursor.1, chunks[1].y + 1 + cursor.0));
                        }
                    } else if let Some(path) = &app.active_terminal {
                        if let Some(_) = app.terminals.get(path) {
                            f.render_widget(Paragraph::new(format!("Terminal active for: {}\n\nFocus with Tab or switch to terminal.", path.display())).block(pb), chunks[1]);
                        }
                    } else if let Some(img_protocol) = app.preview_image.as_mut() {
                        let inner = pb.inner(chunks[1]);
                        f.render_widget(pb, chunks[1]);
                        f.render_stateful_widget(ratatui_image::StatefulImage::default(), inner, img_protocol);
                    } else {
                        f.render_widget(Paragraph::new(app.preview_content.as_str()).block(pb).scroll((app.preview_scroll, 0)).wrap(ratatui::widgets::Wrap { trim: false }), chunks[1]);
                    }
                }
                ViewMode::Duplicates => {
                    let groups: Vec<ListItem> = app.duplicates.iter().map(|(h, p)| ListItem::new(format!("Hash: {} ({} files)", &h[..8], p.len()))).collect();
                    f.render_stateful_widget(List::new(groups).highlight_style(Style::default().bg(Color::Blue).fg(Color::White)).block(Block::default().title(" Groups ").borders(Borders::ALL).border_style(if app.focus == Focus::DuplicateGroups { Style::default().fg(theme_color) } else { Style::default() })), chunks[0], &mut app.list_state);
                    let (paths_area, preview_area) = if app.config.duplicate_preview {
                        let split = Layout::default().direction(Direction::Vertical).constraints([Constraint::Percentage(50), Constraint::Percentage(50)]).split(chunks[1]);
                        (split[0], Some(split[1]))
                    } else { (chunks[1], None) };
                    let group_idx = app.list_state.selected().unwrap_or(0);
                    let paths: Vec<ListItem> = app.duplicates.get(group_idx).map(|(_, ps)| ps.iter().map(|p| {
                        let mark = if app.marked_paths.contains(p) { "[x] " } else { "[ ] " };
                        ListItem::new(format!("{}{}", mark, p.display()))
                    }).collect()).unwrap_or_default();
                    f.render_stateful_widget(List::new(paths).highlight_style(Style::default().bg(Color::Blue).fg(Color::White)).block(Block::default().title(" Paths ").borders(Borders::ALL).border_style(if app.focus == Focus::DuplicatePaths { Style::default().fg(theme_color) } else { Style::default() })), paths_area, &mut app.path_list_state);
                    if let Some(p_area) = preview_area { f.render_widget(Paragraph::new(app.preview_content.as_str()).block(Block::default().title(" Preview ").borders(Borders::ALL).border_style(if app.focus == Focus::Preview { Style::default().fg(theme_color) } else { Style::default() })).scroll((app.preview_scroll, 0)).wrap(ratatui::widgets::Wrap { trim: false }), p_area); }
                }
                ViewMode::Search | ViewMode::Tasks => {
                    let title = match app.view_mode { ViewMode::Search => " Search Results ", ViewMode::Tasks => " Task History ", _ => "" };
                    let items: Vec<ListItem> = match app.view_mode {
                        ViewMode::Search => app.search_results.iter().map(|p| ListItem::new(p.display().to_string())).collect(),
                        ViewMode::Tasks => app.task_manager.tasks().iter().rev().map(|t| {
                            let progress = t.progress.as_ref().map(|p| {
                                if p.total > 0 { format!(" [{}/{}]", p.current, p.total) } else { String::new() }
                            }).unwrap_or_default();
                            ListItem::new(format!("[{}] {:<10} {}{}", t.timestamp.format("%H:%M"), t.status.label(), t.description, progress))
                        }).collect(),
                        _ => Vec::new(),
                    };
                    f.render_stateful_widget(List::new(items).highlight_style(Style::default().bg(Color::Blue).fg(Color::White)).block(Block::default().title(title).borders(Borders::ALL).border_style(if app.focus == Focus::Explorer { Style::default().fg(theme_color) } else { Style::default() })), chunks[0], &mut app.list_state);
                    f.render_widget(Paragraph::new(app.preview_content.as_str()).block(Block::default().title(" Details ").borders(Borders::ALL)).scroll((app.preview_scroll, 0)).wrap(ratatui::widgets::Wrap { trim: false }), chunks[1]);
                }
            }

            if app.action_menu_open {
                let items: Vec<ListItem> = app.config.actions.iter().map(|a| {
                    let shortcut = a.shortcut.map(|c| format!("({}) ", c)).unwrap_or_default();
                    ListItem::new(format!("{}{}", shortcut, a.name))
                }).collect();
                let menu_area = centered_rect(30, 40, f.area());
                f.render_widget(Clear, menu_area);
                f.render_stateful_widget(List::new(items).highlight_style(Style::default().bg(Color::Cyan).fg(Color::Black)).block(Block::default().title(" Actions ").borders(Borders::ALL)), menu_area, &mut app.action_menu_state);
            }

            if app.input_mode == InputMode::Action && app.pending_action.is_some() {
                let action = app.pending_action.as_ref().unwrap();
                let area = centered_rect(70, 60, f.area());
                f.render_widget(Clear, area);
                let block = Block::default().title(format!(" Action: {} ", action.name)).borders(Borders::ALL).border_style(Style::default().fg(Color::Cyan));
                let inner = block.inner(area);
                f.render_widget(block, area);

                let field_count = app.action_placeholders.len();
                let mut constraints = vec![Constraint::Length(3); field_count];
                constraints.push(Constraint::Min(3)); // For preview and buttons
                let field_chunks = Layout::default().direction(Direction::Vertical).constraints(constraints).split(inner);

                for (i, (_, hint)) in app.action_placeholders.iter().enumerate() {
                    let style = if app.action_focus_idx == i { Style::default().fg(Color::Yellow) } else { Style::default() };
                    let input = app.action_inputs.get(i).map(|s| s.as_str()).unwrap_or("");
                    f.render_widget(Paragraph::new(input).block(Block::default().title(format!(" {} ", hint)).borders(Borders::ALL).border_style(style)), field_chunks[i]);
                }

                let bottom_area = *field_chunks.last().unwrap();
                let bottom_chunks = Layout::default().direction(Direction::Vertical).constraints([Constraint::Min(3), Constraint::Length(3)]).split(bottom_area);
                
                let selected_paths: Vec<PathBuf> = if app.selected_paths.is_empty() {
                    app.entries.get(app.table_state.selected().unwrap_or(0)).map(|e| vec![e.path.clone()]).unwrap_or_default()
                } else { app.selected_paths.iter().cloned().collect() };
                let cmd_preview = ActionRunner::format_command(&action.command, &selected_paths, &app.action_inputs);
                f.render_widget(Paragraph::new(format!("Command: {}", cmd_preview)).block(Block::default().title(" Preview ").borders(Borders::ALL).border_style(Style::default().dim())).wrap(ratatui::widgets::Wrap { trim: false }), bottom_chunks[0]);

                let btn_chunks = Layout::default().direction(Direction::Horizontal).constraints([Constraint::Percentage(50), Constraint::Percentage(50)]).split(bottom_chunks[1]);
                let run_style = if app.action_focus_idx == field_count { Style::default().bg(Color::Green).fg(Color::Black) } else { Style::default().fg(Color::Green) };
                let cancel_style = if app.action_focus_idx == field_count + 1 { Style::default().bg(Color::Red).fg(Color::Black) } else { Style::default().fg(Color::Red) };
                f.render_widget(Paragraph::new(" [ Run ] ").block(Block::default().borders(Borders::ALL).border_style(run_style)).alignment(ratatui::layout::Alignment::Center), btn_chunks[0]);
                f.render_widget(Paragraph::new(" [ Cancel ] ").block(Block::default().borders(Borders::ALL).border_style(cancel_style)).alignment(ratatui::layout::Alignment::Center), btn_chunks[1]);
            } else if app.input_mode != InputMode::Normal {
                let title = match app.input_mode {
                    InputMode::Search => " Search Keyword ".to_string(),
                    InputMode::Path => " Navigate to Path ".to_string(),
                    _ => " Input ".to_string(),
                };
                let input_area = centered_rect(50, 3, f.area());
                f.render_widget(Clear, input_area);
                f.render_widget(Paragraph::new(app.input_value.as_str()).block(Block::default().title(title).borders(Borders::ALL).border_style(Style::default().fg(Color::Cyan))), input_area);
            }

            if app.show_help {
                let help_area = centered_rect(60, 60, f.area());
                f.render_widget(Clear, help_area);
                f.render_widget(Paragraph::new("\nq: Quit  ?: Help  Tab: Focus\nj/k: Move  h/l: Back/Enter\nSpace: Select/Mark  a: Actions\ne: Edit File  g: Go to Path\n").block(Block::default().title(" Help ").borders(Borders::ALL).bg(Color::Black)), help_area);
            }

            if app.waiting_to_quit {
                let confirm_area = centered_rect(40, 20, f.area());
                f.render_widget(Clear, confirm_area);
                f.render_widget(Paragraph::new("\n Are you sure you want to quit? \n\n (y)es / (n)o ").block(Block::default().borders(Borders::ALL).border_style(Style::default().fg(Color::Red))).alignment(ratatui::layout::Alignment::Center), confirm_area);
            }
        })?;

        if event::poll(std::time::Duration::from_millis(50))? {
            if let Event::Key(key) = event::read()? {
                if app.waiting_to_quit { match key.code { KeyCode::Char('y') | KeyCode::Char('Y') => break, KeyCode::Char('n') | KeyCode::Char('N') | KeyCode::Esc => app.waiting_to_quit = false, _ => {} } }
                else if app.focus == Focus::Terminal && app.active_terminal.is_some() {
                    let path = app.active_terminal.as_ref().unwrap().clone();
                    let session = app.terminals.get_mut(&path).unwrap();
                    match key.code {
                        KeyCode::Char('a') if key.modifiers == KeyModifiers::CONTROL => { app.ctrl_a_active = true; }
                        KeyCode::Char('d') if app.ctrl_a_active => { app.ctrl_a_active = false; app.focus = Focus::Explorer; }
                        KeyCode::Esc => {
                            if let Some(last) = app.esc_timer {
                                if last.elapsed() < std::time::Duration::from_millis(300) { app.focus = Focus::Explorer; }
                                else { app.esc_timer = Some(std::time::Instant::now()); }
                            } else { app.esc_timer = Some(std::time::Instant::now()); }
                        }
                        _ => {
                            app.ctrl_a_active = false;
                            if let Some(input) = key_to_bytes(key) { let _ = session.send_input(&input); }
                        }
                    }
                }
                else if key.modifiers == KeyModifiers::CONTROL && key.code == KeyCode::Char('c') {
                    if app.view_mode == ViewMode::Tasks {
                        let selected = app.list_state.selected().unwrap_or(0);
                        app.cancel_task_at(selected);
                    } else {
                        app.cancel_latest_running();
                    }
                }
                else if app.input_mode == InputMode::Action {
                    let field_count = app.action_placeholders.len();
                    match key.code {
                        KeyCode::Tab | KeyCode::Down => { app.action_focus_idx = (app.action_focus_idx + 1) % (field_count + 2); }
                        KeyCode::BackTab | KeyCode::Up => { app.action_focus_idx = if app.action_focus_idx == 0 { field_count + 1 } else { app.action_focus_idx - 1 }; }
                        KeyCode::Enter => {
                            if app.action_focus_idx < field_count { app.action_focus_idx += 1; }
                            else if app.action_focus_idx == field_count { 
                                if let Err(e) = app.execute_pending_action() { app.error_message = Some(e.to_string()); } 
                            }
                            else { app.input_mode = InputMode::Normal; app.pending_action = None; }
                        }
                        KeyCode::Esc => { app.input_mode = InputMode::Normal; app.pending_action = None; }
                        KeyCode::Char(c) if app.action_focus_idx < field_count => { app.action_inputs[app.action_focus_idx].push(c); }
                        KeyCode::Backspace if app.action_focus_idx < field_count => { app.action_inputs[app.action_focus_idx].pop(); }
                        _ => {}
                    }
                } else if app.input_mode != InputMode::Normal {
                    match key.code {
                        KeyCode::Enter => { 
                            let mode = app.input_mode; 
                            app.input_mode = InputMode::Normal; 
                            if mode == InputMode::Search { if let Err(e) = app.run_keyword_search().await { app.error_message = Some(e.to_string()); } }
                            else if mode == InputMode::Path {
                                let path_str = app.input_value.clone();
                                if let Err(e) = app.navigate_to(&path_str).await {
                                    app.error_message = Some(e.to_string());
                                }
                            }
                        }
                        KeyCode::Tab if app.input_mode == InputMode::Path => { app.complete_path(); }
                        KeyCode::Esc => { app.input_mode = InputMode::Normal; app.input_value.clear(); }
                        KeyCode::Char(c) => { app.input_value.push(c); app.completions.clear(); }
                        KeyCode::Backspace => { app.input_value.pop(); app.completions.clear(); }
                        _ => {}
                    }
                }
 else if app.action_menu_open {
                    match key.code {
                        KeyCode::Esc | KeyCode::Char('q') => app.action_menu_open = false,
                        KeyCode::Up | KeyCode::Char('k') => app.move_selection(-1),
                        KeyCode::Down | KeyCode::Char('j') => app.move_selection(1),
                        KeyCode::Enter => {
                            let idx = app.action_menu_state.selected().unwrap_or(0);
                            let action = app.config.actions.get(idx).cloned();
                            app.action_menu_open = false;
                            if let Some(a) = action {
                                let placeholders = ActionRunner::get_placeholders(&a.command);
                                if !a.confirm && placeholders.is_empty() {
                                    if let Err(e) = app.run_action_task(&a, 20, 60) {
                                        app.error_message = Some(e.to_string());
                                    }
                                } else {
                                    app.pending_action = Some(a);
                                    app.action_placeholders = placeholders;
                                    app.action_inputs = vec!["".to_string(); app.action_placeholders.len()];
                                    app.action_focus_idx = 0;
                                    app.input_mode = InputMode::Action;
                                }
                            }
                        }
                        _ => {}
                    }
                } else {
                    match key.code {
                        KeyCode::Char('q') => if app.request_quit() { break; },
                        KeyCode::Char('?') => app.toggle_help(),
                        KeyCode::Tab => { app.error_message = None; app.toggle_focus(); },
                        KeyCode::Char('a') if app.view_mode == ViewMode::Explorer => { app.action_menu_open = true; app.action_menu_state.select(Some(0)); }
                        KeyCode::Char('g') => { app.input_mode = InputMode::Path; app.input_value = app.current_dir.to_string_lossy().to_string(); app.completions.clear(); }
                        KeyCode::Char('t') => { app.view_mode = ViewMode::Tasks; app.list_state.select(Some(0)); let _ = app.update_preview().await; }
                        KeyCode::Char('r') => { app.jump_to_last_result().await; }
                        KeyCode::Char('e') if app.view_mode == ViewMode::Explorer => { if let Err(e) = app.open_in_editor(20, 60) { app.error_message = Some(e.to_string()); } }
                        KeyCode::Char('s') => { app.error_message = None; app.input_mode = InputMode::Search; app.input_value.clear(); }
                        KeyCode::Char('d') if app.view_mode == ViewMode::Explorer => { app.error_message = None; if let Err(e) = app.run_duplicate_search().await { app.error_message = Some(format!("Search failed: {}", e)); } }
                        KeyCode::Char('n') if app.view_mode == ViewMode::Explorer => { app.sort_by = SortBy::Name; if let Err(e) = app.refresh().await { app.error_message = Some(e.to_string()); } }
                        KeyCode::Char('z') if app.view_mode == ViewMode::Explorer => { app.sort_by = SortBy::Size; if let Err(e) = app.refresh().await { app.error_message = Some(e.to_string()); } }
                        KeyCode::Char('D') if app.view_mode == ViewMode::Explorer => { app.sort_by = SortBy::Date; if let Err(e) = app.refresh().await { app.error_message = Some(e.to_string()); } }
                        KeyCode::Char(' ') => { app.toggle_mark(); let _ = app.update_preview().await; }
                        KeyCode::Char('A') if app.view_mode == ViewMode::Duplicates => { app.mark_all_in_group(); }
                        KeyCode::Char('I') if app.view_mode == ViewMode::Duplicates => { app.invert_marks_in_group(); }
                        KeyCode::Char('N') if app.view_mode == ViewMode::Duplicates => { let _ = app.mark_smart(true).await; }
                        KeyCode::Char('O') if app.view_mode == ViewMode::Duplicates => { let _ = app.mark_smart(false).await; }
                        KeyCode::Char('x') | KeyCode::Char('c') if app.view_mode == ViewMode::Tasks => {
                            let selected = app.list_state.selected().unwrap_or(0);
                            app.cancel_task_at(selected);
                        }
                        KeyCode::Char('x') if !app.marked_paths.is_empty() || !app.selected_paths.is_empty() => { let _ = app.delete_marked().await; }
                        KeyCode::Esc => { 
                            app.error_message = None; 
                            if app.show_help {
                                app.show_help = false;
                            } else if app.view_mode == ViewMode::Tasks {
                                app.view_mode = ViewMode::Explorer;
                                app.focus = Focus::Explorer;
                                let _ = app.refresh().await;
                            } else { 
                                app.view_mode = ViewMode::Explorer; 
                                app.focus = Focus::Explorer; 
                                let _ = app.refresh().await; 
                            } 
                        }
                        KeyCode::Up | KeyCode::Char('k') => { let delta = if key.modifiers == KeyModifiers::SHIFT { -10 } else { -1 }; app.error_message = None; app.move_selection_and_update_preview(delta).await; }
                        KeyCode::Down | KeyCode::Char('j') => { let delta = if key.modifiers == KeyModifiers::SHIFT { 10 } else { 1 }; app.error_message = None; app.move_selection_and_update_preview(delta).await; }
                        KeyCode::Char('K') => { app.error_message = None; app.move_selection_and_update_preview(-10).await; }
                        KeyCode::Char('J') => { app.error_message = None; app.move_selection_and_update_preview(10).await; }
                        KeyCode::PageUp => { app.error_message = None; app.move_selection_and_update_preview(-25).await; }
                        KeyCode::PageDown => { app.error_message = None; app.move_selection_and_update_preview(25).await; }
                        KeyCode::Enter | KeyCode::Right | KeyCode::Char('l') => {
                            app.error_message = None;
                            if app.view_mode == ViewMode::Tasks {
                                let selected = app.list_state.selected().unwrap_or(0);
                                app.open_task_at(selected).await;
                            } else if app.view_mode == ViewMode::Explorer {
                                let selected = app.table_state.selected().unwrap_or(0);
                                if let Some(entry) = app.entries.get(selected) {
                                    if app.config.show_dotdot && entry.path == app.current_dir.parent().unwrap_or(&entry.path) && selected == 0 { if let Err(e) = app.go_to_parent().await { app.error_message = Some(e.to_string()); } }
                                    else if entry.is_dir { app.current_dir = entry.path.clone(); if let Err(e) = app.refresh().await { app.error_message = Some(e.to_string()); if let Some(p) = app.current_dir.parent() { app.current_dir = p.to_path_buf(); } } }
                                }
                            }
                        }
                        KeyCode::Backspace | KeyCode::Left | KeyCode::Char('h') if app.view_mode == ViewMode::Explorer => { app.error_message = None; if let Err(e) = app.go_to_parent().await { app.error_message = Some(e.to_string()); } }
                        _ => {}
                    }
                }
            }
        }
        
        app.poll_terminal_tasks().await;
        app.task_manager.process_events();
        app.pump_tasks();
    }
    Ok(())
}

fn format_size(size: u64) -> String {
    if size < 1024 { format!("{} B", size) }
    else if size < 1024 * 1024 { format!("{:.1} KB", size as f64 / 1024.0) }
    else if size < 1024 * 1024 * 1024 { format!("{:.1} MB", size as f64 / (1024.0 * 1024.0)) }
    else { format!("{:.1} GB", size as f64 / (1024.0 * 1024.0 * 1024.0)) }
}

fn centered_rect(percent_x: u16, percent_y: u16, r: Rect) -> Rect {
    let popup_layout = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Percentage((100 - percent_y) / 2),
            Constraint::Percentage(percent_y),
            Constraint::Percentage((100 - percent_y) / 2),
        ])
        .split(r);

    Layout::default()
        .direction(Direction::Horizontal)
        .constraints([
            Constraint::Percentage((100 - percent_x) / 2),
            Constraint::Percentage(percent_x),
            Constraint::Percentage((100 - percent_x) / 2),
        ])
        .split(popup_layout[1])[1]
}

fn map_color(color: vt100::Color) -> Option<Color> {
    match color {
        vt100::Color::Default => None,
        vt100::Color::Idx(i) => Some(Color::Indexed(i)),
        vt100::Color::Rgb(r, g, b) => Some(Color::Rgb(r, g, b)),
    }
}

fn key_to_bytes(key: event::KeyEvent) -> Option<Vec<u8>> {
    match key.code {
        KeyCode::Char(c) => {
            if key.modifiers == KeyModifiers::CONTROL {
                let mut b = c as u8;
                if b >= b'a' && b <= b'z' { b -= b'a' - 1; Some(vec![b]) }
                else { Some(vec![b]) }
            } else { Some(c.to_string().into_bytes()) }
        }
        KeyCode::Enter => Some(vec![b'\r']),
        KeyCode::Backspace => Some(vec![127]),
        KeyCode::Tab => Some(vec![b'\t']),
        KeyCode::Esc => Some(vec![27]),
        KeyCode::Up => Some(vec![27, b'[', b'A']),
        KeyCode::Down => Some(vec![27, b'[', b'B']),
        KeyCode::Right => Some(vec![27, b'[', b'C']),
        KeyCode::Left => Some(vec![27, b'[', b'D']),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;
    #[tokio::test]
    async fn test_app_new() -> Result<()> {
        let dir = tempdir()?;
        let db_dir = tempdir()?;
        let db_path = db_dir.path().join("test.db");
        let app = App::new(dir.path().to_path_buf(), db_path, None, false).await?;
        assert_eq!(app.focus, Focus::Explorer);
        assert!(!app.show_help);
        Ok(())
    }
    #[tokio::test]
    async fn test_app_move_selection() -> Result<()> {
        let dir = tempdir()?;
        let db_dir = tempdir()?;
        let db_path = db_dir.path().join("test.db");
        std::fs::File::create(dir.path().join("a"))?;
        std::fs::File::create(dir.path().join("b"))?;
        let mut app = App::new(dir.path().to_path_buf(), db_path, None, false).await?;
        app.refresh().await?;
        assert_eq!(app.table_state.selected().is_some(), true);
        Ok(())
    }

    #[tokio::test]
    async fn test_image_preview_is_loaded() -> Result<()> {
        let dir = tempdir()?;
        let db_dir = tempdir()?;
        let db_path = db_dir.path().join("test.db");
        let image_path = dir.path().join("a.png");
        let image = image::RgbaImage::from_pixel(4, 4, image::Rgba([255, 0, 0, 255]));
        image.save(&image_path)?;

        let mut app = App::new(dir.path().to_path_buf(), db_path, None, false).await?;
        app.picker = Some(Picker::halfblocks());
        app.refresh().await?;

        assert_eq!(app.table_state.selected(), Some(2));
        assert!(app.preview_image.is_some());
        assert!(app.preview_content.starts_with("Image:"));
        Ok(())
    }

    #[tokio::test]
    async fn test_delete_marked_deletes_explorer_selection() -> Result<()> {
        let dir = tempdir()?;
        let db_dir = tempdir()?;
        let db_path = db_dir.path().join("test.db");
        let file_path = dir.path().join("remove_me.txt");
        std::fs::write(&file_path, b"data")?;

        let mut app = App::new(dir.path().to_path_buf(), db_path, None, false).await?;
        app.refresh().await?;
        app.selected_paths.insert(file_path.clone());

        app.delete_marked().await?;

        assert!(!file_path.exists());
        assert!(app.selected_paths.is_empty());
        assert!(app.error_message.as_deref().unwrap_or("").contains("Deleted 1"));
        Ok(())
    }

    #[tokio::test]
    async fn test_preview_scroll_not_reset_when_preview_focused() -> Result<()> {
        let dir = tempdir()?;
        let db_dir = tempdir()?;
        let db_path = db_dir.path().join("test.db");
        std::fs::write(dir.path().join("a.txt"), "line1\nline2\nline3")?;

        let mut app = App::new(dir.path().to_path_buf(), db_path, None, false).await?;
        app.refresh().await?;
        app.focus = Focus::Preview;
        app.preview_scroll = 5;

        app.move_selection_and_update_preview(1).await;

        assert_eq!(app.preview_scroll, 6);
        Ok(())
    }

    async fn wait_for_all_tasks(app: &mut App) {
        for _ in 0..200 {
            app.task_manager.process_events();
            app.pump_tasks();
            let all_done = app
                .task_manager
                .tasks()
                .iter()
                .all(|t| t.status.is_terminal());
            if all_done {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        panic!("tasks did not finish in time");
    }

    #[tokio::test]
    async fn test_parallel_scan_tasks_and_dedup() -> Result<()> {
        let dir = tempdir()?;
        let db_dir = tempdir()?;
        let db_path = db_dir.path().join("test.db");
        std::fs::write(dir.path().join("a.txt"), "needle one")?;
        std::fs::write(dir.path().join("b.txt"), "needle two")?;

        let mut app = App::new(dir.path().to_path_buf(), db_path, None, false).await?;
        app.input_value = "needle one".to_string();
        app.run_keyword_search().await?;
        assert_eq!(app.task_manager.tasks().len(), 1);
        assert_eq!(app.task_manager.tasks()[0].status, TaskStatus::Running);

        // Same scan is rejected while active.
        app.run_keyword_search().await?;
        assert_eq!(app.task_manager.tasks().len(), 1);
        assert!(app.error_message.as_deref().unwrap_or("").contains("already"));

        app.error_message = None;
        app.input_value = "needle two".to_string();
        app.run_keyword_search().await?;
        assert_eq!(app.task_manager.tasks().len(), 2);
        assert_eq!(app.task_manager.running_count(), 2);

        wait_for_all_tasks(&mut app).await;
        assert_eq!(app.task_manager.tasks()[0].status, TaskStatus::Finished);
        assert_eq!(app.task_manager.tasks()[1].status, TaskStatus::Finished);
        Ok(())
    }

    #[tokio::test]
    async fn test_scan_task_concurrency_limit_queues() -> Result<()> {
        let dir = tempdir()?;
        let db_dir = tempdir()?;
        let db_path = db_dir.path().join("test.db");
        let config_path = db_dir.path().join("dd4x.toml");
        std::fs::write(&config_path, "[tasks]\nmax_concurrent = 1\n")?;
        std::fs::write(dir.path().join("a.txt"), "needle one")?;

        let mut app = App::new(dir.path().to_path_buf(), db_path, Some(config_path), false).await?;
        app.input_value = "needle one".to_string();
        app.run_keyword_search().await?;
        app.input_value = "missing".to_string();
        app.run_keyword_search().await?;

        assert_eq!(app.task_manager.tasks()[0].status, TaskStatus::Running);
        assert_eq!(app.task_manager.tasks()[1].status, TaskStatus::Queued);

        wait_for_all_tasks(&mut app).await;
        assert_eq!(app.task_manager.tasks()[0].status, TaskStatus::Finished);
        assert_eq!(app.task_manager.tasks()[1].status, TaskStatus::Finished);
        Ok(())
    }

    #[tokio::test]
    async fn test_terminal_task_lifecycle_and_cancel() -> Result<()> {
        let dir = tempdir()?;
        let db_dir = tempdir()?;
        let db_path = db_dir.path().join("test.db");
        let mut app = App::new(dir.path().to_path_buf(), db_path, None, false).await?;

        // Normal process completion updates task status and clears the terminal.
        let target = dir.path().join("term-ok");
        let command = "exec sh -c 'exit 0'".to_string();
        let id = app.start_terminal_task(
            TaskKind::Terminal {
                path: target.clone(),
                command: command.clone(),
            },
            "terminal ok".to_string(),
            target.clone(),
            command,
            dir.path().to_path_buf(),
            10,
            40,
            true,
        )?;
        assert_eq!(app.task_manager.get(id).unwrap().status, TaskStatus::Running);
        assert_eq!(app.focus, Focus::Terminal);

        let mut finished = false;
        for _ in 0..200 {
            app.poll_terminal_tasks().await;
            if app.task_manager.get(id).unwrap().status.is_terminal() {
                finished = true;
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert!(finished);
        assert_eq!(app.task_manager.get(id).unwrap().status, TaskStatus::Finished);
        assert!(!app.terminals.contains_key(&target));
        assert!(app.active_terminal.is_none());

        // Cancelling a running terminal task kills the process and marks it cancelled.
        let target2 = dir.path().join("term-sleep");
        let command2 = "exec sleep 30".to_string();
        let id2 = app.start_terminal_task(
            TaskKind::Terminal {
                path: target2.clone(),
                command: command2.clone(),
            },
            "terminal sleep".to_string(),
            target2.clone(),
            command2,
            dir.path().to_path_buf(),
            10,
            40,
            true,
        )?;
        app.cancel_task_by_id(id2);
        assert_eq!(app.task_manager.get(id2).unwrap().status, TaskStatus::Cancelled);
        assert!(!app.terminals.contains_key(&target2));
        Ok(())
    }
}
