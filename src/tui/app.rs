use ratatui::{
    widgets::{TableState, ListState, Block, Paragraph},
    layout::{Rect},
    style::{Color, Style, Stylize},
};
use crossterm::event::{MouseEvent, MouseEventKind, MouseButton};
use std::{io, path::{Path, PathBuf}, sync::Arc, collections::{HashSet, HashMap}, time::{Instant, Duration}};
use anyhow::Result;
use syntect::easy::HighlightLines;
use syntect::highlighting::{FontStyle, Theme, ThemeSet};
use syntect::parsing::SyntaxSet;
use syntect::util::LinesWithEndings;
use ratatui_image::picker::{Picker, ProtocolType};
use sysinfo::System;
use tokio_util::sync::CancellationToken;

use crate::core::{
    StorageBackend, local::LocalBackend, FileMetadata,
    DuplicateDetector, SearchEngine, TaskData, ActionRunner, 
    config::{Config, ActionConfig, ImageScaleMode, ImageBackground}, 
    terminal::TerminalSession
};
use crate::tui::tasks::{
    spawn_core_task, PendingTerminal, TaskClass, TaskEvent, TaskId, TaskKind,
    TaskManager, TaskProgress, TaskStatus, TaskUpdate
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PreviewRenderKey {
    generation: u64,
    width: u16,
    height: u16,
    zoom_bits: u32,
    pan_x: i32,
    pan_y: i32,
    scale_mode: u8,
}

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
    pub preview_lines: Vec<ratatui::text::Line<'static>>,
    pub preview_protocol: Option<&'static str>,
    pub preview_scroll: u16,
    pub duplicate_detector: Arc<DuplicateDetector>,
    pub view_mode: ViewMode,
    pub duplicates: Vec<(String, Vec<PathBuf>)>,
    pub search_results: Vec<PathBuf>,
    pub sort_by: SortBy,
    pub focus: Focus,
    pub input_mode: InputMode,
    pub input_value: String,
    pub error_message: Option<String>,
    pub task_manager: TaskManager,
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
    pub preview_render_key: Option<PreviewRenderKey>,
    pub preview_generation: u64,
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
            let token_path = crate::core::onedrive::default_token_path();
            let token_data = if token_path.exists() {
                crate::core::onedrive::load_token(&token_path)?
            } else {
                anyhow::bail!("OneDrive not authenticated. Run `dd4x --onedrive-auth` first.")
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

        let forced_protocol = Self::parse_preview_protocol(&final_config.preview.protocol);
        let in_multiplexer = std::env::var("TMUX").is_ok()
            || std::env::var("TERM")
                .map(|term| term.starts_with("tmux") || term.starts_with("screen"))
                .unwrap_or(false);
        let env_wezterm = std::env::var("WEZTERM_EXECUTABLE").is_ok()
            || std::env::var("TERM_PROGRAM")
                .map(|program| program.to_ascii_lowercase().contains("wezterm"))
                .unwrap_or(false);
        let detected_version = if forced_protocol.is_none() && !in_multiplexer && !env_wezterm {
            Self::query_terminal_version(250)
        } else {
            None
        };
        if let Some(version) = &detected_version {
            log::debug!("Terminal version response: {}", version);
        }
        let detected_wezterm = env_wezterm
            || detected_version
                .as_deref()
                .map(|version| version.to_ascii_lowercase().contains("wezterm"))
                .unwrap_or(false);
        let picker = if forced_protocol == Some(ProtocolType::Halfblocks) {
            Picker::halfblocks()
        } else {
            let mut picker = if in_multiplexer {
                Picker::halfblocks()
            } else {
                Picker::from_query_stdio().unwrap_or_else(|_| {
                    log::warn!("Terminal query failed, falling back to Halfblocks");
                    Picker::halfblocks()
                })
            };
            if let Some(protocol) = forced_protocol {
                picker.set_protocol_type(protocol);
            } else if detected_wezterm {
                picker.set_protocol_type(ProtocolType::Iterm2);
            }
            picker
        };
        let preview_protocol = Some(Self::protocol_label(picker.protocol_type()));
        log::debug!(
            "Preview picker: protocol={:?}, font_size={:?}",
            picker.protocol_type(),
            picker.font_size()
        );
        let task_manager = TaskManager::new(&final_config.tasks);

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
            preview_lines: Vec::new(),
            preview_protocol,
            preview_scroll: 0,
            duplicate_detector: Arc::new(DuplicateDetector::new(cache)),
            view_mode: ViewMode::Explorer,
            duplicates: Vec::new(),
            search_results: Vec::new(),
            sort_by: SortBy::Name,
            focus: Focus::Explorer,
            input_mode: InputMode::Normal,
            input_value: String::new(),
            error_message: None,
            task_manager,
            config: final_config.clone(),
            syntax_set: None,
            theme_set: None,
            picker: Some(picker),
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
            preview_render_key: None,
            preview_generation: 0,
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
            let token_path = crate::core::onedrive::default_token_path();
            let token_data = if token_path.exists() {
                crate::core::onedrive::load_token(&token_path)?
            } else {
                anyhow::bail!("OneDrive not authenticated. Run `dd4x --onedrive-auth` first.")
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

    #[cfg(unix)]
    pub(crate) fn query_terminal_version(timeout_ms: u64) -> Option<String> {
        use std::io::{IsTerminal, Write};
        if !io::stdin().is_terminal() || !io::stdout().is_terminal() {
            return None;
        }
        let mut stdout = io::stdout();
        stdout.write_all(b"\x1b[>0q").ok()?;
        stdout.flush().ok()?;

        let deadline = Instant::now() + Duration::from_millis(timeout_ms);
        let mut buffer = Vec::new();
        loop {
            let now = Instant::now();
            if now >= deadline {
                break;
            }
            let remaining = deadline.saturating_duration_since(now);
            let timeout = remaining.as_millis().min(i32::MAX as u128) as i32;
            let mut pollfd = libc::pollfd {
                fd: 0,
                events: libc::POLLIN,
                revents: 0,
            };
            let ready = unsafe { libc::poll(&mut pollfd, 1, timeout.max(1)) };
            if ready <= 0 {
                break;
            }
            if pollfd.revents & (libc::POLLIN | libc::POLLHUP) != 0 {
                let mut chunk = [0u8; 128];
                let read = unsafe {
                    libc::read(0, chunk.as_mut_ptr() as *mut libc::c_void, chunk.len())
                };
                if read <= 0 {
                    break;
                }
                buffer.extend_from_slice(&chunk[..read as usize]);
                if buffer.windows(2).any(|window| window == b"\x1b\\") || buffer.len() > 512 {
                    break;
                }
            }
        }
        Self::parse_terminal_version_response(&buffer)
    }

    #[cfg(not(unix))]
    fn query_terminal_version(_timeout_ms: u64) -> Option<String> {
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

    fn protocol_label(protocol: ProtocolType) -> &'static str {
        match protocol {
            ProtocolType::Halfblocks => "Halfblocks",
            ProtocolType::Sixel => "Sixel",
            ProtocolType::Kitty => "Kitty",
            ProtocolType::Iterm2 => "iTerm2",
        }
    }

    pub fn preview_title(&self) -> String {
        let mut title = String::from(" Preview");
        if let Some(protocol) = self.preview_protocol {
            title.push_str(&format!(" [{}]", protocol));
        }
        if self.original_image.is_some() {
            title.push_str(&format!(" {:.0}%", self.preview_zoom * 100.0));
        }
        title.push(' ');
        title
    }

    pub fn has_image_preview(&self) -> bool {
        self.original_image.is_some()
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
        let syntax = syntax_set
            .find_syntax_for_file(path)
            .ok()
            .flatten()
            .unwrap_or_else(|| syntax_set.find_syntax_plain_text());
        let theme: &Theme = theme_set
            .themes
            .get("base16-ocean.dark")
            .or_else(|| theme_set.themes.values().next())
            .expect("syntect default theme set is not empty");
        let mut highlighter = HighlightLines::new(syntax, theme);
        let mut lines = Vec::new();
        for line in LinesWithEndings::from(content) {
            let ranges = highlighter.highlight_line(line, syntax_set).unwrap_or_default();
            let mut spans = Vec::new();
            for (style, text) in ranges {
                let text = text.trim_end_matches(['\r', '\n']);
                if text.is_empty() {
                    continue;
                }
                let mut ratatui_style = Style::default().fg(Color::Rgb(
                    style.foreground.r,
                    style.foreground.g,
                    style.foreground.b,
                ));
                if style.font_style.contains(FontStyle::BOLD) {
                    ratatui_style = ratatui_style.add_modifier(ratatui::style::Modifier::BOLD);
                }
                if style.font_style.contains(FontStyle::ITALIC) {
                    ratatui_style = ratatui_style.add_modifier(ratatui::style::Modifier::ITALIC);
                }
                if style.font_style.contains(FontStyle::UNDERLINE) {
                    ratatui_style = ratatui_style.add_modifier(ratatui::style::Modifier::UNDERLINED);
                }
                spans.push(ratatui::text::Span::styled(text.to_string(), ratatui_style));
            }
            lines.push(ratatui::text::Line::from(spans));
        }
        lines
    }

    pub fn set_text_preview(&mut self, path: &Path, content: String) {
        self.preview_content = content;
        self.preview_image = None;
        self.preview_render_key = None;
        self.original_image = None;
        self.preview_lines.clear();
        // Keep very large text previews responsive.
        if self.preview_content.len() > 262_144 {
            return;
        }
        self.ensure_syntax_highlighter();
        if let (Some(syntax_set), Some(theme_set)) = (&self.syntax_set, &self.theme_set) {
            self.preview_lines = Self::highlight_content(
                syntax_set,
                theme_set,
                path,
                &self.preview_content,
            );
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

        if self.original_image.is_none() || inner.width == 0 || inner.height == 0 {
            return;
        }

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

        if self.preview_render_key != Some(key) || self.preview_image.is_none() {
            let result = if let (Some(orig), Some(picker)) =
                (self.original_image.as_ref(), self.picker.as_mut())
            {
                let (iw, ih) = (orig.width() as f32, orig.height() as f32);
                let (fw, fh) = picker.font_size();
                let fw = fw.max(1) as f32;
                let fh = fh.max(1) as f32;
                let cell_aspect = fw / fh;
                let inner_w = inner.width as f32;
                let inner_h = inner.height as f32;

                // Native image size expressed in terminal cells.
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
                let visible_w = inner_w.min(display_w);
                let visible_h = inner_h.min(display_h);

                let free_x = (display_w - inner_w).max(0.0);
                let free_y = (display_h - inner_h).max(0.0);
                let left = (free_x / 2.0 + self.preview_pan.0 as f32).clamp(0.0, free_x);
                let top = (free_y / 2.0 + self.preview_pan.1 as f32).clamp(0.0, free_y);

                let source_per_cell_x = iw / display_w;
                let source_per_cell_y = ih / display_h;
                let max_x = orig.width().saturating_sub(1);
                let max_y = orig.height().saturating_sub(1);
                let crop_x = (left * source_per_cell_x).round().clamp(0.0, max_x as f32) as u32;
                let crop_y = (top * source_per_cell_y).round().clamp(0.0, max_y as f32) as u32;
                let crop_w = ((visible_w * source_per_cell_x).round() as u32)
                    .max(1)
                    .min(orig.width().saturating_sub(crop_x))
                    .min(iw as u32);
                let crop_h = ((visible_h * source_per_cell_y).round() as u32)
                    .max(1)
                    .min(orig.height().saturating_sub(crop_y))
                    .min(ih as u32);

                if crop_w > 0 && crop_h > 0 {
                    let cropped = orig.crop_imm(crop_x, crop_y, crop_w, crop_h);
                    let resize = match self.image_scale_mode {
                        // Fit modes must fill the available frame, including tiny images;
                        // ActualSize keeps native pixel scale.
                        ImageScaleMode::ActualSize => ratatui_image::Resize::Fit(None),
                        _ => ratatui_image::Resize::Scale(None),
                    };
                    picker.new_protocol(cropped, inner, resize).ok()
                } else {
                    None
                }
            } else {
                None
            };
            self.preview_image = result;
            self.preview_render_key = Some(key);
        }

        if let Some(protocol) = &self.preview_image {
            let pa = protocol.area();
            let w = pa.width.min(inner.width);
            let h = pa.height.min(inner.height);
            let x = inner.x + inner.width.saturating_sub(w) / 2;
            let y = inner.y + inner.height.saturating_sub(h) / 2;
            f.render_widget(ratatui_image::Image::new(protocol), Rect::new(x, y, w, h));
        }
    }

    pub async fn refresh(&mut self) -> Result<()> {
        log::debug!("Refreshing directory: {:?}", self.current_dir);
        
        let selected_path = self.table_state.selected()
            .and_then(|i| self.entries.get(i))
            .map(|e| e.path.clone());

        let mut entries = self.backend.list_directory(&self.current_dir).await?;
        if !self.config.show_hidden {
            entries.retain(|e| {
                e.path
                    .file_name()
                    .map(|name| !name.to_string_lossy().starts_with('.'))
                    .unwrap_or(true)
            });
        }
        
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
                let group_idx = self.list_state.selected().unwrap_or(0);
                if let Some((_, paths)) = self.duplicates.get(group_idx) {
                    let path_idx = self.path_list_state.selected().unwrap_or(0);
                    paths.get(path_idx).cloned()
                } else {
                    None
                }
            }
            ViewMode::Tasks => None,
        }
    }

    fn task_details_text(&self) -> String {
        let selected = self.list_state.selected().unwrap_or(0);
        let Some(task) = self.task_manager.tasks().iter().rev().nth(selected) else {
            return String::new();
        };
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
        if let TaskStatus::Failed(error) = &task.status {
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
        if let Some(data) = &task.result {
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
            }
        }
        details
    }

    pub fn apply_preview_data(&mut self, path: PathBuf, data: crate::tui::events::PreviewData) {
        use crate::tui::events::PreviewData;

        if self.current_preview_path().as_ref() != Some(&path) {
            return;
        }

        self.preview_image = None;
        self.preview_render_key = None;
        self.preview_lines.clear();
        self.preview_scroll = 0;
        match data {
            PreviewData::Text(content) => {
                self.set_text_preview(&path, content);
            }
            PreviewData::Binary(data) => {
                self.original_image = None;
                self.preview_content = self.get_hex_dump(&data);
            }
            PreviewData::Image(dyn_img) => {
                let (w, h) = (dyn_img.width(), dyn_img.height());
                self.preview_lines.clear();
                self.original_image = Some(dyn_img);
                self.preview_image = None;
                self.preview_render_key = None;
                self.preview_generation = self.preview_generation.wrapping_add(1);
                self.preview_image_dims = (w, h);
                self.preview_zoom = 1.0;
                self.preview_pan = (0, 0);
                self.image_scale_mode = self.config.image_scale_mode;
                self.preview_content = format!("Image: {} ({}x{})", path.display(), w, h);
            }
            PreviewData::Directory(entries) => {
                self.original_image = None;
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
        // Cancel existing preview task.
        if let Some(token) = self.preview_token.take() {
            token.cancel();
        }
        self.preview_image = None;
        self.preview_render_key = None;
        self.original_image = None;
        self.preview_lines.clear();
        self.preview_scroll = 0;

        if self.view_mode == ViewMode::Tasks {
            self.active_terminal = None;
            self.preview_content = self.task_details_text();
            return Ok(());
        }

        let path = match self.current_preview_path() {
            Some(p) => p,
            None => {
                self.preview_content = String::new();
                self.active_terminal = None;
                return Ok(());
            }
        };

        if self.terminals.contains_key(&path) {
            self.active_terminal = Some(path.clone());
            self.preview_content = format!("Terminal active for: {}", path.display());
            return Ok(());
        }
        self.active_terminal = None;

        let token = CancellationToken::new();
        self.preview_token = Some(token.clone());
        let debounce_ms = self.config.preview_debounce_ms;

        let tx = match &self.event_tx {
            Some(tx) => tx.clone(),
            None => return Ok(()),
        };

        let backend = Arc::clone(&self.backend);
        let config = self.config.clone();
        let total_memory = self.total_memory;

        let is_parent = self.config.show_dotdot && self.current_dir.parent().map(|p| p == path).unwrap_or(false);
        let is_current = self.config.show_current && path == self.current_dir;

        tokio::spawn(async move {
            use crate::tui::events::{TuiEvent, BackendEvent, PreviewData};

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
                                // Decoding large images can be expensive; keep the
                                // memory budget bounded for UI responsiveness.
                                let mem_limit = (total_memory / 100).clamp(1_048_576, 64 * 1024 * 1024);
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
                        } else if meta.size < config.effective_preview_max_size() {
                            if let Ok(raw_data) = backend.read_file(&path).await {
                                if let Ok(text) = String::from_utf8(raw_data.clone()) {
                                    PreviewData::Text(text)
                                } else {
                                    PreviewData::Binary(raw_data)
                                }
                            } else { PreviewData::Text("Failed to read file".to_string()) }
                        } else {
                            PreviewData::Text(format!("File too large (>{:.1}MB)", config.effective_preview_max_size() as f64 / 1_048_576.0))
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
        if (self.focus == Focus::Preview || self.focus == Focus::Terminal) && self.original_image.is_none() {
            if delta > 0 { self.preview_scroll = self.preview_scroll.saturating_add(delta as u16); }
            else { self.preview_scroll = self.preview_scroll.saturating_sub(delta.unsigned_abs() as u16); }
            return;
        }
        if self.focus == Focus::Preview && self.original_image.is_some() {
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
            ViewMode::Tasks => (self.list_state.selected().unwrap_or(0), self.task_manager.tasks().len()),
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
        if self.focus == Focus::Preview && self.original_image.is_some() { self.preview_pan.0 += delta * 20; }
    }

    pub fn zoom_preview(&mut self, delta: f32) {
        if self.focus == Focus::Preview && self.original_image.is_some() {
            self.preview_zoom = (self.preview_zoom + delta).clamp(1.0, 10.0);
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

    pub fn cancel_task(&mut self) {
        self.cancel_latest_running();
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
                TaskKind::DuplicateSearch { .. }
                | TaskKind::KeywordSearch { .. }
                | TaskKind::BulkAction { .. } => {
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
        let id = self.task_manager.tasks().iter().rev().nth(index).map(|t| t.id);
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
        let Some(task) = self.task_manager.get(id) else { return; };
        let kind = task.kind.clone();
        let cwd = task.cwd.clone();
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
                        let mut groups: Vec<(String, Vec<PathBuf>)> = duplicates.into_iter().collect();
                        groups.sort_by(|a, b| b.1.len().cmp(&a.1.len()).then_with(|| a.0.cmp(&b.0)));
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
            TaskKind::BulkAction { commands, .. } => {
                let work_token = token.clone();
                tokio::spawn(async move {
                    let total = commands.len();
                    let mut final_update = TaskUpdate::Finished {
                        message: format!("Completed {} command(s)", total),
                        data: None,
                    };
                    for (i, cmd) in commands.iter().enumerate() {
                        if work_token.is_cancelled() {
                            final_update = TaskUpdate::Cancelled;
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
                        let status = tokio::process::Command::new("sh")
                            .arg("-c")
                            .arg(cmd)
                            .current_dir(&cwd)
                            .status()
                            .await;
                        match status {
                            Err(error) => {
                                final_update = TaskUpdate::Failed(format!("Command failed: {}", error));
                                break;
                            }
                            Ok(status) if !status.success() => {
                                final_update = TaskUpdate::Failed(format!(
                                    "Command failed ({}): {}",
                                    status, cmd
                                ));
                                break;
                            }
                            Ok(_) => {}
                        }
                    }
                    if work_token.is_cancelled() {
                        final_update = TaskUpdate::Cancelled;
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
        if let Some(existing) = self.task_manager.find_active_duplicate(&kind) {
            self.error_message = Some(format!("Task already running (id {})", existing));
            return Ok(());
        }
        let cwd = self.current_dir.clone();
        let (id, _) = self.task_manager.add_task(kind, description, cwd);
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
            .map(|t| (t.kind.clone(), t.result.clone()));
        if let Some((kind, Some(data))) = task_info {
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
            TaskKind::BulkAction { .. } => {
                self.error_message = Some("Bulk action has no interactive terminal".to_string());
            }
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

    pub fn open_in_editor(&mut self) -> Result<()> {
        let selected = self.table_state.selected().unwrap_or(0);
        if let Some(entry) = self.entries.get(selected) {
            let target_path = entry.path.clone();
            let (rows, cols) = self.terminal_dimensions();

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
            self.start_terminal_task(kind, description, target_path, command, cwd, rows, cols, true)?;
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

    pub fn execute_action_task(&mut self, action: &ActionConfig, args: &[String]) -> Result<()> {
        let selected: Vec<PathBuf> = if self.selected_paths.is_empty() {
            self.entries.get(self.table_state.selected().unwrap_or(0)).map(|e| vec![e.path.clone()]).unwrap_or_default()
        } else { self.selected_paths.iter().cloned().collect() };
        let commands = ActionRunner::format_command(&action.command, &selected, args, action.bulk, &action.separator);
        if commands.is_empty() { return Ok(()); }

        if commands.len() == 1 {
            let cmd_str = commands[0].clone();
            let target = self.current_dir.join(format!("__action_{}", chrono::Local::now().timestamp_micros()));
            let cwd = self.current_dir.clone();
            let (rows, cols) = self.terminal_dimensions();
            let kind = TaskKind::Action {
                path: target.clone(),
                name: action.name.clone(),
                command: cmd_str.clone(),
            };
            self.start_terminal_task(kind, format!("Action: {}", action.name), target, cmd_str, cwd, rows, cols, true)?;
        } else {
            let count = commands.len();
            let kind = TaskKind::BulkAction {
                name: action.name.clone(),
                commands,
            };
            let description = format!("Bulk Action: {} ({} cmds)", action.name, count);
            let cwd = self.current_dir.clone();
            if let Some(existing) = self.task_manager.find_active_duplicate(&kind) {
                self.error_message = Some(format!("Task already running (id {})", existing));
                return Ok(());
            }
            let (id, _) = self.task_manager.add_task(kind, description, cwd);
            self.task_manager.scan_queue.push_back(id);
            self.pump_tasks();
        }
        Ok(())
    }

    pub fn execute_pending_action(&mut self) -> Result<()> {
        if let Some(action) = self.pending_action.take() {
            let inputs = self.action_inputs.clone();
            self.execute_action_task(&action, &inputs)?;
        }
        self.input_mode = InputMode::Normal;
        Ok(())
    }

    pub fn process_task_events(&mut self) -> bool {
        let events = self.task_manager.process_events();
        let changed = !events.is_empty();
        for event in events {
            if let TaskUpdate::Failed(error) = event.update {
                self.error_message = Some(error);
            }
        }
        changed
    }

    pub async fn poll_terminal_tasks(&mut self) -> bool {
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

        let mut changed = false;
        for (id, path, success, code) in exited {
            changed = true;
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
            self.task_manager.apply_event(TaskEvent { task_id: id, update });
            if was_active {
                let _ = self.refresh().await;
            }
        }
        changed
    }

    pub async fn tick_tasks(&mut self) -> bool {
        let mut changed = self.process_task_events();
        if self.poll_terminal_tasks().await {
            changed = true;
        }
        if self.pump_tasks() {
            changed = true;
        }
        if self.process_task_events() {
            changed = true;
        }
        changed
    }

}
