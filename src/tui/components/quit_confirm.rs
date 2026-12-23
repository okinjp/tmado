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
use crate::tui::ui::rect_contains;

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
}

impl QuitConfirmComponent {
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
        let area = crate::tui::utils::centered_rect(40, 20, f.area());
        let h = area.height.max(5).min(f.area().height);
        let w = area.width.max(30).min(f.area().width);
        let area = Rect::new(
            area.x.min(f.area().width.saturating_sub(w)),
            area.y.min(f.area().height.saturating_sub(h)),
            w,
            h,
        );
        self.area = Some(area);
        f.render_widget(Clear, area);
        let block = Block::default()
            .title(" Quit ")
            .borders(Borders::ALL)
            .border_style(Style::default().fg(Color::Red));
        let inner = block.inner(area);
        f.render_widget(block, area);
        if inner.height == 0 {
            self.yes_rect = None;
            self.no_rect = None;
            return;
        }
        let lines = Layout::default()
            .direction(Direction::Vertical)
            .constraints([Constraint::Min(1), Constraint::Length(1)])
            .split(inner);
        f.render_widget(
            Paragraph::new("Are you sure you want to quit?")
                .alignment(Alignment::Center),
            lines[0],
        );
        let buttons = Layout::default()
            .direction(Direction::Horizontal)
            .constraints([Constraint::Percentage(50), Constraint::Percentage(50)])
            .split(lines[1]);
        let yes = Rect::new(buttons[0].x, buttons[0].y, buttons[0].width, 1);
        let no = Rect::new(buttons[1].x, buttons[1].y, buttons[1].width, 1);
        self.yes_rect = Some(yes);
        self.no_rect = Some(no);
        f.render_widget(
            Paragraph::new("[ Yes (y) ]")
                .alignment(Alignment::Center)
                .style(Style::default().bg(Color::Green).fg(Color::Black)),
            yes,
        );
        f.render_widget(
            Paragraph::new("[ No (n) ]")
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
