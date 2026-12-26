use anyhow::Result;
use crossterm::event::{Event, KeyCode, MouseEventKind};
use ratatui::{
    layout::Rect,
    style::{Color, Modifier, Style},
    widgets::{Block, Borders, Clear, Paragraph, Wrap},
    Frame,
};
use unicode_width::UnicodeWidthStr;

use crate::core::file_info::{sanitize_display, FileInfo};
use crate::tui::app::App;
use crate::tui::components::{Component, Message};
use crate::tui::ui::{
    centered_rect_in, popup_bounds, popup_title_budget, rect_contains, render_popup_close_button,
    render_scroll_indicator, truncate_end_width, truncate_middle_width, wrapped_line_count,
    ScrollWindow,
};

#[derive(Clone, Debug)]
pub enum FileInfoLoadState {
    Loading,
    Loaded(FileInfo),
    Error(String),
}

#[derive(Clone, Debug)]
pub struct FileInfoState {
    pub request_id: u64,
    pub path: std::path::PathBuf,
    pub state: FileInfoLoadState,
    pub scroll: u16,
}

pub struct FileInfoComponent {
    last_area: Option<Rect>,
    last_close_rect: Option<Rect>,
    last_max_scroll: u16,
    last_page: u16,
}

impl FileInfoComponent {
    pub fn new() -> Self {
        Self {
            last_area: None,
            last_close_rect: None,
            last_max_scroll: 0,
            last_page: 1,
        }
    }

    pub fn last_area(&self) -> Option<Rect> {
        self.last_area
    }

    #[cfg(test)]
    pub fn close_rect(&self) -> Option<Rect> {
        self.last_close_rect
    }

    #[cfg(test)]
    pub fn last_max_scroll(&self) -> u16 {
        self.last_max_scroll
    }

    fn scroll(&mut self, app: &mut App, mut delta: i32) {
        if app.config.reverse_scroll {
            delta = -delta;
        }
        let Some(state) = app.file_info.as_mut() else {
            return;
        };
        let next = (state.scroll as i32 + delta).clamp(0, self.last_max_scroll as i32) as u16;
        state.scroll = next;
    }
}

impl Component for FileInfoComponent {
    fn draw(&mut self, f: &mut Frame, _area: Rect, app: &mut App) {
        if app.file_info.is_none() {
            self.last_area = None;
            self.last_close_rect = None;
            self.last_max_scroll = 0;
            return;
        }
        let bounds = popup_bounds(f.area());
        let width = ((bounds.width as u32 * 70 / 100) as u16)
            .max(1)
            .min(bounds.width);
        let height = ((bounds.height as u32 * 70 / 100) as u16)
            .max(1)
            .min(bounds.height);
        let area = centered_rect_in(bounds, width, height);
        self.last_area = Some(area);
        f.render_widget(Clear, area);

        let path = app
            .file_info
            .as_ref()
            .map(|state| state.path.clone())
            .unwrap_or_default();
        let name = path
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .filter(|n| !n.is_empty())
            .unwrap_or_else(|| path.to_string_lossy().to_string());
        let title_budget = area.width.saturating_sub(18) as usize;
        let title_name = truncate_end_width(&sanitize_display(&name), title_budget);
        let title = truncate_end_width(
            &format!(" File Info: {} ", title_name),
            popup_title_budget(area),
        );
        let block = Block::default()
            .title(title)
            .borders(Borders::ALL)
            .border_style(Style::default().fg(app.theme_color()));
        let inner = block.inner(area);
        f.render_widget(block, area);
        self.last_close_rect = render_popup_close_button(f, area);
        if inner.width == 0 || inner.height == 0 {
            self.last_max_scroll = 0;
            return;
        }

        let footer_h = if inner.height >= 3 { 1 } else { 0 };
        let content = Rect::new(
            inner.x,
            inner.y,
            inner.width,
            inner.height.saturating_sub(footer_h),
        );
        let state = app.file_info.as_ref().expect("checked above");
        let mut lines: Vec<String> = Vec::new();
        match &state.state {
            FileInfoLoadState::Loading => {
                lines.push(" General".to_string());
                lines.push(format!(
                    "   Path        : {}",
                    sanitize_display(&state.path.to_string_lossy())
                ));
                lines.push(String::new());
                lines.push(" Loading file info...".to_string());
            }
            FileInfoLoadState::Error(error) => {
                lines.push(" General".to_string());
                lines.push(format!(
                    "   Path        : {}",
                    sanitize_display(&state.path.to_string_lossy())
                ));
                lines.push(String::new());
                lines.push(format!(
                    " Failed to read file info: {}",
                    sanitize_display(error)
                ));
                lines.push(String::new());
                lines.push(" Press R to retry, or Esc/q to close.".to_string());
            }
            FileInfoLoadState::Loaded(info) => {
                lines = info.display_lines(&app.terminal_info.backend);
            }
        }
        let path_prefix = "   Path        : ";
        let mut full_path = None;
        if let Some(line) = lines.iter_mut().find(|line| line.starts_with(path_prefix)) {
            if line.width() > content.width as usize {
                let path = line[path_prefix.len()..].to_string();
                *line = format!(
                    "{}{}",
                    path_prefix,
                    truncate_middle_width(
                        &path,
                        (content.width as usize).saturating_sub(path_prefix.len())
                    )
                );
                full_path = Some(path);
            }
        }
        if let Some(path) = full_path {
            lines.push(String::new());
            lines.push(" Full path".to_string());
            lines.push(format!("   {}", path));
        }
        let text = lines.join("\n");
        let max_scroll =
            wrapped_line_count(&text, content.width).saturating_sub(content.height as usize) as u16;
        self.last_max_scroll = max_scroll;
        self.last_page = content.height.saturating_sub(1).max(1);
        if let Some(state) = app.file_info.as_mut() {
            state.scroll = state.scroll.min(max_scroll);
        }
        let scroll = app
            .file_info
            .as_ref()
            .map(|state| state.scroll)
            .unwrap_or(0);
        f.render_widget(
            Paragraph::new(text)
                .wrap(Wrap { trim: false })
                .scroll((scroll, 0)),
            content,
        );
        if max_scroll > 0 {
            let window = ScrollWindow {
                offset: scroll as usize,
                visible: content.height as usize,
                total: (max_scroll as usize).saturating_add(content.height as usize),
            };
            render_scroll_indicator(f, content, window);
        }
        if footer_h > 0 {
            let footer = Rect::new(inner.x, inner.bottom().saturating_sub(1), inner.width, 1);
            let hint = " [Esc/q/i] Close  [Arrows/PgUp/PgDn] Scroll  [R] Reload ";
            f.render_widget(
                Paragraph::new(truncate_end_width(hint, footer.width as usize)).style(
                    Style::default()
                        .fg(Color::DarkGray)
                        .add_modifier(Modifier::DIM),
                ),
                footer,
            );
        }
    }

    async fn handle_event(&mut self, event: &Event, app: &mut App) -> Result<Message> {
        if app.file_info.is_none() {
            return Ok(Message::Consume);
        }
        match event {
            Event::Key(key) => match key.code {
                KeyCode::Esc | KeyCode::Char('q') | KeyCode::Char('i') => {
                    app.file_info = None;
                }
                KeyCode::Up => self.scroll(app, -1),
                KeyCode::Down => self.scroll(app, 1),
                KeyCode::PageUp => {
                    let page = self.last_page.max(1) as i32;
                    self.scroll(app, -page);
                }
                KeyCode::PageDown => {
                    let page = self.last_page.max(1) as i32;
                    self.scroll(app, page);
                }
                KeyCode::Home => {
                    if let Some(state) = app.file_info.as_mut() {
                        state.scroll = 0;
                    }
                }
                KeyCode::End => {
                    if let Some(state) = app.file_info.as_mut() {
                        state.scroll = self.last_max_scroll;
                    }
                }
                KeyCode::Char('R') => {
                    app.reload_file_info();
                }
                _ => {}
            },
            Event::Mouse(mouse) => match mouse.kind {
                MouseEventKind::Down(crossterm::event::MouseButton::Left) => {
                    let (x, y) = (mouse.column, mouse.row);
                    if let Some(rect) = self.last_close_rect {
                        if rect_contains(rect, x, y) {
                            app.file_info = None;
                            self.last_close_rect = None;
                        }
                    }
                }
                MouseEventKind::ScrollUp => self.scroll(app, -3),
                MouseEventKind::ScrollDown => self.scroll(app, 3),
                _ => {}
            },
            _ => {}
        }
        Ok(Message::Consume)
    }
}
