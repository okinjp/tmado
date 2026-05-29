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
            .border_style(if app.focus == Focus::Preview || app.focus == Focus::Terminal {
                ratatui::style::Style::default().fg(ratatui::style::Color::Yellow)
            } else {
                ratatui::style::Style::default()
            });

        let inner_area = block.inner(area);
        
        // Priority 1: Active Terminal (for editing/shell)
        if let Some(path) = &app.active_terminal {
            if let Some(session) = app.terminals.get(path) {
                f.render_widget(block, area);
                let parser = session.parser.lock().unwrap();
                let screen = parser.screen();
                
                let mut lines = Vec::new();
                for y in 0..inner_area.height {
                    let mut spans = Vec::new();
                    for x in 0..inner_area.width {
                        let cell = screen.cell(y, x);
                        if let Some(cell) = cell {
                            let mut style = ratatui::style::Style::default();
                            let (fg, bg) = (cell.fgcolor(), cell.bgcolor());
                            
                            // Map VT100 colors to Ratatui colors
                            let map_color = |c: vt100::Color| -> Option<ratatui::style::Color> {
                                match c {
                                    vt100::Color::Default => None,
                                    vt100::Color::Idx(i) => Some(ratatui::style::Color::Indexed(i)),
                                    vt100::Color::Rgb(r, g, b) => Some(ratatui::style::Color::Rgb(r, g, b)),
                                }
                            };

                            if let Some(c) = map_color(fg) { style = style.fg(c); }
                            if let Some(c) = map_color(bg) { style = style.bg(c); }
                            if cell.bold() { style = style.add_modifier(ratatui::style::Modifier::BOLD); }
                            if cell.italic() { style = style.add_modifier(ratatui::style::Modifier::ITALIC); }
                            if cell.underline() { style = style.add_modifier(ratatui::style::Modifier::UNDERLINED); }
                            
                            spans.push(ratatui::text::Span::styled(cell.contents(), style));
                        } else {
                            spans.push(ratatui::text::Span::raw(" "));
                        }
                    }
                    lines.push(ratatui::text::Line::from(spans));
                }
                f.render_widget(Paragraph::new(lines), inner_area);
                return;
            }
        }

        // Priority 2: Image Preview
        if app.preview_image.is_some() {
            app.render_image_preview(f, area, block);
        } else {
            f.render_widget(block, area);
            // Priority 3: Text Fallback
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
                    
                    KeyCode::Char('n') => { let _ = app.next_image().await; return Ok(Message::Consume); }
                    KeyCode::Char('p') => { let _ = app.prev_image().await; return Ok(Message::Consume); }
                    KeyCode::Char('s') => { app.toggle_slideshow(); return Ok(Message::Consume); }
                    KeyCode::Char('h') => { app.toggle_guide_overlay(); return Ok(Message::Consume); }
                    KeyCode::Char('e') => { if let Err(e) = app.open_in_editor() { return Ok(Message::Error(e.to_string())); } return Ok(Message::Consume); }
                    
                    KeyCode::Up => { app.move_selection(-1); return Ok(Message::Consume); }
                    KeyCode::Down => { app.move_selection(1); return Ok(Message::Consume); }
                    KeyCode::Left => { app.move_preview_horizontal(-1); return Ok(Message::Consume); }
                    KeyCode::Right => { app.move_preview_horizontal(1); return Ok(Message::Consume); }
                    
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
