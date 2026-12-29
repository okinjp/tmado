use anyhow::Result;
use crossterm::event::{Event, KeyCode, MouseButton, MouseEventKind};
use ratatui::{
    layout::{Alignment, Constraint, Direction, Layout, Rect},
    style::{Color, Style},
    widgets::{Block, Borders, Clear, Paragraph},
    Frame,
};

use crate::tui::app::App;
use crate::tui::components::{Component, Message};
use crate::tui::ui::{
    centered_rect_in, popup_bounds, popup_title_budget, rect_contains, render_popup_close_button,
    truncate_end_width,
};

pub struct DeleteConfirmComponent {
    area: Option<Rect>,
    yes_rect: Option<Rect>,
    no_rect: Option<Rect>,
    close_rect: Option<Rect>,
}

impl DeleteConfirmComponent {
    pub fn new() -> Self {
        Self {
            area: None,
            yes_rect: None,
            no_rect: None,
            close_rect: None,
        }
    }

    pub fn area(&self) -> Option<Rect> {
        self.area
    }

    #[cfg(test)]
    pub fn yes_rect(&self) -> Option<Rect> {
        self.yes_rect
    }

    #[cfg(test)]
    pub fn no_rect(&self) -> Option<Rect> {
        self.no_rect
    }
}

impl Component for DeleteConfirmComponent {
    fn draw(&mut self, f: &mut Frame, _area: Rect, app: &mut App) {
        let Some(paths) = app.pending_delete_confirm.as_ref() else {
            self.area = None;
            self.yes_rect = None;
            self.no_rect = None;
            self.close_rect = None;
            return;
        };
        let count = paths.len();
        let bounds = popup_bounds(f.area());
        let width = ((bounds.width as u32 * 45 / 100) as u16)
            .max(34)
            .min(bounds.width)
            .max(1);
        let height = 6u16.min(bounds.height).max(1);
        let area = centered_rect_in(bounds, width, height);
        self.area = Some(area);
        f.render_widget(Clear, area);
        let title = truncate_end_width(" Delete ", popup_title_budget(area));
        let block = Block::default()
            .title(title)
            .borders(Borders::ALL)
            .border_style(Style::default().fg(Color::Red));
        let inner = block.inner(area);
        f.render_widget(block, area);
        self.close_rect = render_popup_close_button(f, area);
        if inner.width == 0 || inner.height == 0 {
            self.yes_rect = None;
            self.no_rect = None;
            return;
        }
        let marked_bytes: u64 = paths
            .iter()
            .filter_map(|target| target.validation.as_ref().map(|validation| validation.size))
            .sum();
        let question = if marked_bytes > 0 {
            format!(
                "Delete {} file(s)? ({} duplicate data)",
                count,
                crate::tui::utils::format_size(marked_bytes)
            )
        } else {
            format!("Delete {} selected/marked file(s)?", count)
        };
        let question_area = Rect::new(
            inner.x,
            inner.y,
            inner.width,
            inner.height.saturating_sub(1),
        );
        f.render_widget(
            Paragraph::new(truncate_end_width(&question, question_area.width as usize))
                .alignment(Alignment::Center)
                .wrap(ratatui::widgets::Wrap { trim: false }),
            question_area,
        );
        let buttons = Rect::new(inner.x, inner.bottom().saturating_sub(1), inner.width, 1);
        let chunks = Layout::default()
            .direction(Direction::Horizontal)
            .constraints([Constraint::Percentage(50), Constraint::Percentage(50)])
            .split(buttons);
        let yes = Rect::new(chunks[0].x, chunks[0].y, chunks[0].width, 1);
        let no = Rect::new(chunks[1].x, chunks[1].y, chunks[1].width, 1);
        self.yes_rect = Some(yes);
        self.no_rect = Some(no);
        f.render_widget(
            Paragraph::new(truncate_end_width("[ Delete (y) ]", yes.width as usize))
                .alignment(Alignment::Center)
                .style(Style::default().bg(Color::Red).fg(Color::White)),
            yes,
        );
        f.render_widget(
            Paragraph::new(truncate_end_width("[ Cancel (n) ]", no.width as usize))
                .alignment(Alignment::Center)
                .style(Style::default().bg(Color::Green).fg(Color::Black)),
            no,
        );
    }

    async fn handle_event(&mut self, event: &Event, app: &mut App) -> Result<Message> {
        if app.pending_delete_confirm.is_none() {
            return Ok(Message::Consume);
        }
        match event {
            Event::Key(key) => match key.code {
                KeyCode::Char('y') | KeyCode::Char('Y') => app.confirm_pending_delete(),
                KeyCode::Char('n') | KeyCode::Char('N') | KeyCode::Esc => {
                    app.pending_delete_confirm = None
                }
                _ => {}
            },
            Event::Mouse(mouse) => {
                if let MouseEventKind::Down(MouseButton::Left) = mouse.kind {
                    let (x, y) = (mouse.column, mouse.row);
                    if let Some(rect) = self.close_rect {
                        if rect_contains(rect, x, y) {
                            app.pending_delete_confirm = None;
                            return Ok(Message::Consume);
                        }
                    }
                    if let Some(rect) = self.yes_rect {
                        if rect_contains(rect, x, y) {
                            app.confirm_pending_delete();
                            return Ok(Message::Consume);
                        }
                    }
                    if let Some(rect) = self.no_rect {
                        if rect_contains(rect, x, y) {
                            app.pending_delete_confirm = None;
                            return Ok(Message::Consume);
                        }
                    }
                }
            }
            _ => {}
        }
        Ok(Message::Consume)
    }
}
