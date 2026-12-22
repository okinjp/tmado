use ratatui::{
    widgets::{Block, Borders, List, ListItem, Paragraph},
    layout::{Rect, Layout, Direction, Constraint},
    style::{Color, Style},
    Frame,
};
use crossterm::event::{Event, KeyCode};
use anyhow::Result;
use crate::tui::app::{App, Focus, ViewMode};
use crate::tui::components::{Component, Message};

pub struct DuplicateComponent;

impl DuplicateComponent {
    pub fn new() -> Self {
        Self
    }
}

impl Component for DuplicateComponent {
    fn draw(&mut self, f: &mut Frame, area: Rect, app: &mut App) {
        if app.view_mode != ViewMode::Duplicates { return; }

        let theme_color = match app.config.theme_color.to_lowercase().as_str() { 
            "blue" => Color::Blue, 
            "green" => Color::Green, 
            "cyan" => Color::Cyan, 
            _ => Color::Yellow 
        };

        // Split the provided area (usually the main horizontal chunk 0)
        let main_chunks = Layout::default()
            .direction(Direction::Horizontal)
            .constraints([Constraint::Percentage(40), Constraint::Percentage(60)])
            .split(area);

        let groups: Vec<ListItem> = app.duplicates.iter()
            .map(|(h, p)| ListItem::new(format!("Hash: {} ({} files)", &h[..8], p.len())))
            .collect();

        f.render_stateful_widget(
            List::new(groups)
                .highlight_style(Style::default().bg(Color::Blue).fg(Color::White))
                .block(Block::default()
                    .title(" Groups ")
                    .borders(Borders::ALL)
                    .border_style(if app.focus == Focus::DuplicateGroups { 
                        Style::default().fg(theme_color) 
                    } else { 
                        Style::default() 
                    })), 
            main_chunks[0], 
            &mut app.list_state
        );

        let (paths_area, preview_area) = if app.config.duplicate_preview {
            let split = Layout::default()
                .direction(Direction::Vertical)
                .constraints([Constraint::Percentage(50), Constraint::Percentage(50)])
                .split(main_chunks[1]);
            (split[0], Some(split[1]))
        } else { 
            (main_chunks[1], None) 
        };

        let group_idx = app.list_state.selected().unwrap_or(0);
        let paths: Vec<ListItem> = app.duplicates.get(group_idx).map(|(_, ps)| ps.iter().map(|p| {
            let mark = if app.marked_paths.contains(p) { "[x] " } else { "[ ] " };
            ListItem::new(format!("{}{}", mark, p.display()))
        }).collect()).unwrap_or_default();

        f.render_stateful_widget(
            List::new(paths)
                .highlight_style(Style::default().bg(Color::Blue).fg(Color::White))
                .block(Block::default()
                    .title(" Paths ")
                    .borders(Borders::ALL)
                    .border_style(if app.focus == Focus::DuplicatePaths { 
                        Style::default().fg(theme_color) 
                    } else { 
                        Style::default() 
                    })), 
            paths_area, 
            &mut app.path_list_state
        );

        if let Some(p_area) = preview_area {
            let pb = Block::default()
                .title(app.preview_title())
                .borders(Borders::ALL)
                .border_style(if app.focus == Focus::Preview { 
                    Style::default().fg(theme_color) 
                } else { 
                    Style::default() 
                });
            
            if app.has_image_preview() {
                app.render_image_preview(f, p_area, pb);
            } else if !app.preview_lines.is_empty() {
                f.render_widget(
                    Paragraph::new(app.preview_lines.clone())
                        .block(pb)
                        .scroll((app.preview_scroll, 0))
                        .wrap(ratatui::widgets::Wrap { trim: false }),
                    p_area
                );
            } else {
                f.render_widget(
                    Paragraph::new(app.preview_content.as_str())
                        .block(pb)
                        .scroll((app.preview_scroll, 0))
                        .wrap(ratatui::widgets::Wrap { trim: false }), 
                    p_area
                );
            }
        }
    }

    async fn handle_event(&mut self, event: &Event, app: &mut App) -> Result<Message> {
        match event {
            Event::Key(key) => {
                match key.code {
                    KeyCode::Up => { app.move_selection(-1); let _ = app.update_preview().await; return Ok(Message::Consume); }
                    KeyCode::Down => { app.move_selection(1); let _ = app.update_preview().await; return Ok(Message::Consume); }
                    KeyCode::Char('h') => { app.toggle_guide_overlay(); return Ok(Message::Consume); }
                    KeyCode::Char(' ') => { app.toggle_mark(); let _ = app.update_preview().await; return Ok(Message::Consume); }
                    KeyCode::Char('A') => { app.mark_all_in_group(); return Ok(Message::Consume); }
                    KeyCode::Char('I') => { app.invert_marks_in_group(); return Ok(Message::Consume); }
                    KeyCode::Char('N') => { let _ = app.mark_smart(true).await; return Ok(Message::Consume); }
                    KeyCode::Char('O') => { let _ = app.mark_smart(false).await; return Ok(Message::Consume); }
                    KeyCode::Char('x') => { if !app.marked_paths.is_empty() { let _ = app.delete_marked().await; } return Ok(Message::Consume); }
                    
                    KeyCode::Tab => { app.toggle_focus(); return Ok(Message::Consume); }
                    KeyCode::Esc => { 
                        app.view_mode = ViewMode::Explorer; 
                        app.focus = Focus::Explorer; 
                        let _ = app.refresh().await; 
                        return Ok(Message::Consume); 
                    }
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
