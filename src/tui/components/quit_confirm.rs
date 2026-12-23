use ratatui::{
    widgets::{Block, Borders, Paragraph, Clear},
    layout::{Rect, Layout, Direction, Constraint, Alignment},
    style::{Color, Style},
    Frame,
};
use crossterm::event::{Event, KeyCode, MouseEventKind, MouseButton};
use anyhow::Result;
use crate::tui::app::App;
use crate::tui::components::{Component, Message};
use crate::tui::ui::{centered_rect_in, popup_bounds, rect_contains, truncate_end_width};

pub struct QuitConfirmComponent {
    area: Option<Rect>,
    yes_rect: Option<Rect>,
    no_rect: Option<Rect>,
}

impl QuitConfirmComponent {
    pub fn new() -> Self {
        Self {
            area: None,
            yes_rect: None,
            no_rect: None,
        }
    }

    #[cfg(test)]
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

impl Component for QuitConfirmComponent {
    fn draw(&mut self, f: &mut Frame, _area: Rect, app: &mut App) {
        if !app.waiting_to_quit {
            self.area = None;
            self.yes_rect = None;
            self.no_rect = None;
            return;
        }
        let bounds = popup_bounds(f.area());
        let width = ((bounds.width as u32 * 40 / 100) as u16)
            .max(30)
            .min(bounds.width)
            .max(1);
        let height = ((bounds.height as u32 * 20 / 100) as u16)
            .max(5)
            .min(bounds.height)
            .max(1);
        let area = centered_rect_in(bounds, width, height);
        self.area = Some(area);
        f.render_widget(Clear, area);
        let block = Block::default()
            .title(" Quit ")
            .borders(Borders::ALL)
            .border_style(Style::default().fg(Color::Red));
        let inner = block.inner(area);
        f.render_widget(block, area);
        if inner.height == 0 || inner.width == 0 {
            self.yes_rect = None;
            self.no_rect = None;
            return;
        }

        let vertical_buttons = inner.width < 30;
        let (question_area, buttons_area) = if vertical_buttons {
            let buttons_height = inner.height.min(2);
            let question_height = inner.height.saturating_sub(buttons_height);
            (
                Rect::new(inner.x, inner.y, inner.width, question_height),
                Rect::new(
                    inner.x,
                    inner.y.saturating_add(question_height),
                    inner.width,
                    buttons_height,
                ),
            )
        } else {
            let buttons_height = inner.height.min(1);
            let question_height = inner.height.saturating_sub(buttons_height);
            (
                Rect::new(inner.x, inner.y, inner.width, question_height),
                Rect::new(
                    inner.x,
                    inner.y.saturating_add(question_height),
                    inner.width,
                    buttons_height,
                ),
            )
        };

        if question_area.height > 0 {
            f.render_widget(
                Paragraph::new("Are you sure you want to quit?")
                    .alignment(Alignment::Center)
                    .wrap(ratatui::widgets::Wrap { trim: false }),
                question_area,
            );
        }
        if buttons_area.height == 0 {
            self.yes_rect = None;
            self.no_rect = None;
            return;
        }
        let (yes, no) = if vertical_buttons && buttons_area.height >= 2 {
            (
                Rect::new(buttons_area.x, buttons_area.y, buttons_area.width, 1),
                Rect::new(buttons_area.x, buttons_area.y + 1, buttons_area.width, 1),
            )
        } else {
            let chunks = Layout::default()
                .direction(Direction::Horizontal)
                .constraints([Constraint::Percentage(50), Constraint::Percentage(50)])
                .split(Rect::new(
                    buttons_area.x,
                    buttons_area.y,
                    buttons_area.width,
                    1,
                ));
            (
                Rect::new(chunks[0].x, chunks[0].y, chunks[0].width, 1),
                Rect::new(chunks[1].x, chunks[1].y, chunks[1].width, 1),
            )
        };
        self.yes_rect = Some(yes);
        self.no_rect = Some(no);
        let yes_text = truncate_end_width("[ Yes (y) ]", yes.width as usize);
        let no_text = truncate_end_width("[ No (n) ]", no.width as usize);
        f.render_widget(
            Paragraph::new(yes_text)
                .alignment(Alignment::Center)
                .style(Style::default().bg(Color::Green).fg(Color::Black)),
            yes,
        );
        f.render_widget(
            Paragraph::new(no_text)
                .alignment(Alignment::Center)
                .style(Style::default().bg(Color::Red).fg(Color::White)),
            no,
        );
    }

    async fn handle_event(&mut self, event: &Event, app: &mut App) -> Result<Message> {
        match event {
            Event::Key(key) => match key.code {
                KeyCode::Char('y') | KeyCode::Char('Y') => return Ok(Message::Quit),
                KeyCode::Char('n') | KeyCode::Char('N') | KeyCode::Esc => {
                    app.waiting_to_quit = false;
                }
                _ => {}
            },
            Event::Mouse(mouse) => {
                if let MouseEventKind::Down(MouseButton::Left) = mouse.kind {
                    let (x, y) = (mouse.column, mouse.row);
                    if let Some(rect) = self.yes_rect {
                        if rect_contains(rect, x, y) {
                            return Ok(Message::Quit);
                        }
                    }
                    if let Some(rect) = self.no_rect {
                        if rect_contains(rect, x, y) {
                            app.waiting_to_quit = false;
                        }
                    }
                }
            }
            _ => {}
        }
        Ok(Message::Consume)
    }
}
