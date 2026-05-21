use ratatui::{
    widgets::{Block, Borders, Paragraph},
    layout::Rect,
    style::{Color, Modifier, Style, Stylize},
    Frame,
};
use crossterm::event::{Event, KeyCode};
use anyhow::Result;
use crate::tui::app::{App, Focus, ViewMode};
use crate::tui::components::{Component, Message};
use crate::tui::utils::map_color;

pub struct PreviewComponent;

impl PreviewComponent {
    pub fn new() -> Self {
        Self
    }
}

impl Component for PreviewComponent {
    fn draw(&mut self, f: &mut Frame, area: Rect, app: &mut App) {
        let theme_color = match app.config.theme_color.to_lowercase().as_str() { 
            "blue" => Color::Blue, 
            "green" => Color::Green, 
            "cyan" => Color::Cyan, 
            _ => Color::Yellow 
        };

        let preview_title = if let Some(ref p) = app.active_terminal { 
            format!(" Terminal in {} ", p.display()) 
        } else { 
            " Preview ".to_string() 
        };

        let pb = Block::default()
            .title(preview_title)
            .borders(Borders::ALL)
            .border_style(if app.focus == Focus::Preview || app.focus == Focus::Terminal { 
                Style::default().fg(theme_color) 
            } else { 
                Style::default() 
            });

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
                f.render_widget(Paragraph::new(lines).block(pb), area);
                
                // Set cursor position for terminal
                let cursor = screen.cursor_position();
                f.set_cursor_position((area.x + 1 + cursor.1, area.y + 1 + cursor.0));
            }
        } else {
            match app.view_mode {
                ViewMode::Explorer | ViewMode::Search | ViewMode::Duplicates => {
                    if app.preview_image.is_some() {
                        app.render_image_preview(f, area, pb);
                    } else {
                        f.render_widget(
                            Paragraph::new(app.preview_content.as_str())
                                .block(pb)
                                .scroll((app.preview_scroll, 0))
                                .wrap(ratatui::widgets::Wrap { trim: false }), 
                            area
                        );
                    }
                }
                ViewMode::Tasks => {
                    f.render_widget(
                        Paragraph::new(app.preview_content.as_str())
                            .block(pb)
                            .scroll((app.preview_scroll, 0)), 
                        area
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
