use anyhow::Result;
use crossterm::event::{Event, KeyCode, MouseButton, MouseEventKind};
use ratatui::{
    layout::Rect,
    style::{Color, Modifier, Style},
    widgets::{Block, Borders, Clear, Paragraph},
    Frame,
};

use crate::tui::app::{App, DirectoryLoadMode};
use crate::tui::components::{Component, Message};
use crate::tui::ui::{
    centered_rect_in, popup_bounds, popup_title_budget, rect_contains, truncate_end_width,
};

pub struct LoadingPopupComponent {
    last_area: Option<Rect>,
    cancel_rect: Option<Rect>,
}

impl LoadingPopupComponent {
    pub fn new() -> Self {
        Self {
            last_area: None,
            cancel_rect: None,
        }
    }

    #[cfg(test)]
    pub fn last_area(&self) -> Option<Rect> {
        self.last_area
    }

    #[cfg(test)]
    pub fn cancel_rect(&self) -> Option<Rect> {
        self.cancel_rect
    }
}

impl Component for LoadingPopupComponent {
    fn draw(&mut self, f: &mut Frame, _area: Rect, app: &mut App) {
        if !app.loading_popup_visible() {
            self.last_area = None;
            self.cancel_rect = None;
            return;
        }
        let Some(pending) = app.pending_directory_load.clone() else {
            self.last_area = None;
            self.cancel_rect = None;
            return;
        };
        let bounds = popup_bounds(f.area());
        let width = ((bounds.width as u32 * 60 / 100) as u16)
            .max(32)
            .min(bounds.width)
            .max(1);
        let height = 6u16.min(bounds.height).max(1);
        let area = centered_rect_in(bounds, width, height);
        self.last_area = Some(area);
        f.render_widget(Clear, area);
        let title = if pending.mode == DirectoryLoadMode::Refresh {
            " Refreshing "
        } else {
            " Loading "
        };
        let title = truncate_end_width(title, popup_title_budget(area));
        let block = Block::default()
            .title(title)
            .borders(Borders::ALL)
            .border_style(Style::default().fg(Color::Cyan));
        let inner = block.inner(area);
        f.render_widget(block, area);
        if inner.width == 0 || inner.height == 0 {
            self.cancel_rect = None;
            return;
        }

        let target = pending.target_path.to_string_lossy();
        let base_label = match pending.mode {
            DirectoryLoadMode::Refresh => format!("Refreshing {}...", target),
            DirectoryLoadMode::Navigate => format!("Loading {}...", target),
        };
        let label = if app.config.preview.loading_animation
            && app.config.preview.loading_animation_ms > 0
        {
            let interval = app.config.preview.loading_animation_ms.max(1);
            let idx = (pending.started_at.elapsed().as_millis() as u64 / interval) as usize;
            const FRAMES: [&str; 4] = ["|", "/", "-", "\\"];
            format!("{} {}", FRAMES[idx % FRAMES.len()], base_label)
        } else {
            base_label
        };
        let text_rect = Rect::new(inner.x, inner.y, inner.width, 1);
        f.render_widget(
            Paragraph::new(truncate_end_width(&label, inner.width as usize))
                .alignment(ratatui::layout::Alignment::Center)
                .style(Style::default().fg(Color::Gray)),
            text_rect,
        );
        if inner.height >= 3 {
            let hint_rect = Rect::new(inner.x, inner.y + 1, inner.width, 1);
            f.render_widget(
                Paragraph::new(truncate_end_width(
                    " Press Esc or [Cancel] to abort ",
                    inner.width as usize,
                ))
                .alignment(ratatui::layout::Alignment::Center)
                .style(
                    Style::default()
                        .fg(Color::DarkGray)
                        .add_modifier(Modifier::DIM),
                ),
                hint_rect,
            );
        }

        let btn_width = 10u16.min(inner.width);
        let btn_x = inner.x + inner.width.saturating_sub(btn_width) / 2;
        let btn_y = inner.y + inner.height.saturating_sub(1);
        let cancel_rect = Rect::new(btn_x, btn_y, btn_width, 1);
        self.cancel_rect = Some(cancel_rect);
        f.render_widget(
            Paragraph::new(truncate_end_width("[ Cancel ]", btn_width as usize))
                .alignment(ratatui::layout::Alignment::Center)
                .style(Style::default().fg(Color::Red).add_modifier(Modifier::BOLD)),
            cancel_rect,
        );
    }

    async fn handle_event(&mut self, event: &Event, app: &mut App) -> Result<Message> {
        if !app.loading_popup_visible() {
            return Ok(Message::Consume);
        }
        match event {
            Event::Key(key) if key.code == KeyCode::Esc => {
                app.cancel_activity();
            }
            Event::Mouse(mouse) => {
                if let MouseEventKind::Down(MouseButton::Left) = mouse.kind {
                    if let Some(rect) = self.cancel_rect {
                        if rect_contains(rect, mouse.column, mouse.row) {
                            app.cancel_activity();
                        }
                    }
                }
            }
            _ => {}
        }
        Ok(Message::Consume)
    }
}
