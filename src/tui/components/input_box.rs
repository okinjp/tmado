use crate::tui::app::{App, InputMode};
use crate::tui::components::{Component, Message};
use crate::tui::ui::{
    centered_rect_in, popup_bounds, popup_title_budget, rect_contains, render_popup_close_button,
    tail_for_width, truncate_end_width,
};
use anyhow::Result;
use crossterm::event::{Event, KeyCode, MouseButton, MouseEventKind};
use ratatui::{
    layout::Rect,
    style::{Color, Style},
    widgets::{Block, Borders, Clear, Paragraph},
    Frame,
};

pub struct InputBoxComponent {
    last_area: Option<Rect>,
    close_rect: Option<Rect>,
}

impl InputBoxComponent {
    pub fn new() -> Self {
        Self {
            last_area: None,
            close_rect: None,
        }
    }

    #[cfg(test)]
    pub fn last_area(&self) -> Option<Rect> {
        self.last_area
    }

    #[cfg(test)]
    pub fn close_rect(&self) -> Option<Rect> {
        self.close_rect
    }

    async fn cancel_input(&mut self, app: &mut App) {
        let was_filter = app.input_mode == InputMode::Filter;
        app.input_mode = InputMode::Normal;
        app.input_value.clear();
        if was_filter {
            let restore = app.filter_original.take().unwrap_or_default();
            app.set_name_filter(restore);
            let _ = app.update_preview().await;
        }
    }
}

impl Component for InputBoxComponent {
    fn draw(&mut self, f: &mut Frame, _area: Rect, app: &mut App) {
        if app.input_mode == InputMode::Normal || app.input_mode == InputMode::Action {
            self.last_area = None;
            self.close_rect = None;
            return;
        }

        let title = match app.input_mode {
            InputMode::Search => " Search Keyword ".to_string(),
            InputMode::Path => " Navigate to Path ".to_string(),
            InputMode::Filter => " Filter Filename ".to_string(),
            _ => " Input ".to_string(),
        };

        let bounds = popup_bounds(f.area());
        let width = ((bounds.width as u32 * 50 / 100) as u16)
            .max(1)
            .min(bounds.width);
        let height = 3u16.min(bounds.height).max(1);
        let input_area = centered_rect_in(bounds, width, height);
        self.last_area = Some(input_area);
        f.render_widget(Clear, input_area);
        let inner_width = input_area.width.saturating_sub(2) as usize;
        let display = if inner_width == 0 {
            String::new()
        } else {
            tail_for_width(&app.input_value, inner_width)
        };
        let title = truncate_end_width(&title, popup_title_budget(input_area));
        f.render_widget(
            Paragraph::new(display).block(
                Block::default()
                    .title(title)
                    .borders(Borders::ALL)
                    .border_style(Style::default().fg(Color::Cyan)),
            ),
            input_area,
        );
        self.close_rect = render_popup_close_button(f, input_area);
    }

    async fn handle_event(&mut self, event: &Event, app: &mut App) -> Result<Message> {
        if let Event::Key(key) = event {
            match key.code {
                KeyCode::Enter => {
                    let mode = app.input_mode;
                    app.input_mode = InputMode::Normal;
                    if mode == InputMode::Filter {
                        app.filter_original = None;
                        app.set_name_filter(app.input_value.clone());
                        let _ = app.update_preview().await;
                    } else if mode == InputMode::Search {
                        if let Err(e) = app.run_keyword_search().await {
                            return Ok(Message::Error(e.to_string()));
                        }
                    } else if mode == InputMode::Path {
                        let path_str = app.input_value.clone();
                        if let Err(e) = app.navigate_to(&path_str).await {
                            return Ok(Message::Error(e.to_string()));
                        }
                    }
                    return Ok(Message::Consume);
                }
                KeyCode::Tab if app.input_mode == InputMode::Path => {
                    app.complete_path();
                    return Ok(Message::Consume);
                }
                KeyCode::Esc => {
                    self.cancel_input(app).await;
                    return Ok(Message::Consume);
                }
                KeyCode::Char(c) => {
                    app.input_value.push(c);
                    app.completions.clear();
                    if app.input_mode == InputMode::Filter {
                        app.set_name_filter(app.input_value.clone());
                        let _ = app.update_preview().await;
                    }
                    return Ok(Message::Consume);
                }
                KeyCode::Backspace => {
                    app.input_value.pop();
                    app.completions.clear();
                    if app.input_mode == InputMode::Filter {
                        app.set_name_filter(app.input_value.clone());
                        let _ = app.update_preview().await;
                    }
                    return Ok(Message::Consume);
                }
                _ => {}
            }
        } else if let Event::Mouse(mouse) = event {
            if let MouseEventKind::Down(MouseButton::Left) = mouse.kind {
                if let Some(rect) = self.close_rect {
                    if rect_contains(rect, mouse.column, mouse.row) {
                        self.cancel_input(app).await;
                    }
                }
            }
        }
        Ok(Message::Consume)
    }
}
