use ratatui::{
    widgets::{Block, Borders, Paragraph, Clear},
    layout::Rect,
    style::{Color, Style},
    Frame,
};
use crossterm::event::{Event, KeyCode};
use anyhow::Result;
use crate::tui::app::{App, InputMode};
use crate::tui::components::{Component, Message};
use crate::tui::utils::centered_rect;

pub struct InputBoxComponent;

impl InputBoxComponent {
    pub fn new() -> Self {
        Self
    }
}

impl Component for InputBoxComponent {
    fn draw(&mut self, f: &mut Frame, _area: Rect, app: &mut App) {
        if app.input_mode == InputMode::Normal || app.input_mode == InputMode::Action { return; }

        let title = match app.input_mode {
            InputMode::Search => " Search Keyword ".to_string(),
            InputMode::Path => " Navigate to Path ".to_string(),
            _ => " Input ".to_string(),
        };

        let input_area = centered_rect(50, 3, f.area());
        f.render_widget(Clear, input_area);
        f.render_widget(
            Paragraph::new(app.input_value.as_str())
                .block(Block::default().title(title).borders(Borders::ALL).border_style(Style::default().fg(Color::Cyan))), 
            input_area
        );
    }

    async fn handle_event(&mut self, event: &Event, app: &mut App) -> Result<Message> {
        if let Event::Key(key) = event {
            match key.code {
                KeyCode::Enter => { 
                    let mode = app.input_mode; 
                    app.input_mode = InputMode::Normal; 
                    if mode == InputMode::Search { 
                        if let Err(e) = app.run_keyword_search().await { return Ok(Message::Error(e.to_string())); } 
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
                    app.input_mode = InputMode::Normal; 
                    app.input_value.clear(); 
                    return Ok(Message::Consume);
                }
                KeyCode::Char(c) => { 
                    app.input_value.push(c); 
                    app.completions.clear(); 
                    return Ok(Message::Consume);
                }
                KeyCode::Backspace => { 
                    app.input_value.pop(); 
                    app.completions.clear(); 
                    return Ok(Message::Consume);
                }
                _ => {}
            }
        }
        Ok(Message::Consume)
    }
}
