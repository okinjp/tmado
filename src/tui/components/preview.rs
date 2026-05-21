use ratatui::{
    layout::Rect,
    widgets::{Block, Borders, Paragraph},
    Frame,
};
use crossterm::event::{Event, KeyCode};
use anyhow::Result;

use crate::tui::app::{App, Focus, ViewMode};
use crate::tui::components::{Component, Message};

pub struct PreviewComponent;

impl PreviewComponent {
    pub fn new() -> Self {
        Self
    }
}

impl Component for PreviewComponent {
    fn draw(&mut self, f: &mut Frame, area: Rect, app: &mut App) {
        let block = Block::default()
            .borders(Borders::ALL)
            .title(" Preview ")
            .border_style(if app.focus == Focus::Preview {
                ratatui::style::Style::default().fg(ratatui::style::Color::Yellow)
            } else {
                ratatui::style::Style::default()
            });

        let inner_area = block.inner(area);
        
        if app.preview_image.is_some() {
            app.render_image_preview(f, area, block);
        } else {
            f.render_widget(block, area);
            // Fallback to text preview
            let pb = Block::default().borders(Borders::NONE);
            match app.view_mode {
                ViewMode::Explorer => {
                    f.render_widget(
                        Paragraph::new(app.preview_content.as_str())
                            .block(pb)
                            .scroll((app.preview_scroll, 0))
                            .wrap(ratatui::widgets::Wrap { trim: false }), 
                        inner_area
                    );
                }
                ViewMode::Duplicates => {
                    f.render_widget(
                        Paragraph::new(app.preview_content.as_str())
                            .block(pb)
                            .scroll((app.preview_scroll, 0))
                            .wrap(ratatui::widgets::Wrap { trim: false }), 
                        inner_area
                    );
                }
                ViewMode::Search => {
                    f.render_widget(
                        Paragraph::new(app.preview_content.as_str())
                            .block(pb)
                            .scroll((app.preview_scroll, 0))
                            .wrap(ratatui::widgets::Wrap { trim: false }), 
                        inner_area
                    );
                }
                ViewMode::Tasks => {
                    f.render_widget(
                        Paragraph::new(app.preview_content.as_str())
                            .block(pb)
                            .scroll((app.preview_scroll, 0)), 
                        inner_area
                    );
                }
            }
        }
    }

    async fn handle_event(&mut self, event: &Event, app: &mut App) -> Result<Message> {
        match event {
            Event::Key(key) => {
                match key.code {
                    KeyCode::Char('+') | KeyCode::Char('=') => { app.zoom_preview(0.1); return Ok(Message::Consume); }
                    KeyCode::Char('-') | KeyCode::Char('_') => { app.zoom_preview(-0.1); return Ok(Message::Consume); }
                    KeyCode::Char('z') => { app.zoom_preview(0.1); return Ok(Message::Consume); }
                    KeyCode::Char('x') => { app.zoom_preview(-0.1); return Ok(Message::Consume); }
                    KeyCode::Char('m') => { app.cycle_image_scale_mode(); return Ok(Message::Consume); }
                    KeyCode::Char('b') => { app.cycle_image_background(); return Ok(Message::Consume); }
                    
                    KeyCode::Up | KeyCode::Char('k') => { app.move_selection(-1); return Ok(Message::Consume); }
                    KeyCode::Down | KeyCode::Char('j') => { app.move_selection(1); return Ok(Message::Consume); }
                    KeyCode::Left | KeyCode::Char('h') => { app.move_preview_horizontal(-1); return Ok(Message::Consume); }
                    KeyCode::Right | KeyCode::Char('l') => { app.move_preview_horizontal(1); return Ok(Message::Consume); }
                    
                    KeyCode::Tab => { app.toggle_focus(); return Ok(Message::Consume); }
                    KeyCode::Esc => { app.focus = Focus::Explorer; return Ok(Message::Consume); }
                    _ => {}
                }
            }
            Event::Mouse(mouse) => {
                if let Err(e) = app.handle_mouse_event(*mouse).await {
                    return Ok(Message::Error(e.to_string()));
                }
                return Ok(Message::Consume);
            }
            _ => {}
        }
        Ok(Message::None)
    }
}
