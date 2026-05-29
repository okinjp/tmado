use ratatui::{
    widgets::{Block, Borders, List, ListItem, Paragraph},
    layout::{Rect, Layout, Direction, Constraint},
    style::{Color, Style},
    Frame,
};
use crossterm::event::{Event, KeyCode};
use anyhow::Result;
use crate::tui::app::{App, Focus, ViewMode};
use crate::core::TaskData;
use crate::tui::components::{Component, Message};

pub struct SearchComponent;

impl SearchComponent {
    pub fn new() -> Self {
        Self
    }
}

impl Component for SearchComponent {
    fn draw(&mut self, f: &mut Frame, area: Rect, app: &mut App) {
        if app.view_mode != ViewMode::Search && app.view_mode != ViewMode::Tasks { return; }

        let theme_color = match app.config.theme_color.to_lowercase().as_str() { 
            "blue" => Color::Blue, 
            "green" => Color::Green, 
            "cyan" => Color::Cyan, 
            _ => Color::Yellow 
        };

        let main_chunks = Layout::default()
            .direction(Direction::Horizontal)
            .constraints([Constraint::Percentage(40), Constraint::Percentage(60)])
            .split(area);

        let title = match app.view_mode { 
            ViewMode::Search => " Search Results ", 
            ViewMode::Tasks => " Task History ", 
            _ => "" 
        };

        let items: Vec<ListItem> = match app.view_mode {
            ViewMode::Search => app.search_results.iter()
                .map(|p| ListItem::new(p.display().to_string()))
                .collect(),
            ViewMode::Tasks => app.tasks.iter().rev()
                .map(|t| ListItem::new(format!("[{}] {}", t.timestamp.format("%H:%M"), t.description)))
                .collect(),
            _ => Vec::new(),
        };

        f.render_stateful_widget(
            List::new(items)
                .highlight_style(Style::default().bg(Color::Blue).fg(Color::White))
                .block(Block::default()
                    .title(title)
                    .borders(Borders::ALL)
                    .border_style(if app.focus == Focus::Explorer { 
                        Style::default().fg(theme_color) 
                    } else { 
                        Style::default() 
                    })), 
            main_chunks[0], 
            &mut app.list_state
        );

        let pb = Block::default()
            .title(" Details ")
            .borders(Borders::ALL)
            .border_style(if app.focus == Focus::Preview { 
                Style::default().fg(theme_color) 
            } else { 
                Style::default() 
            });

        if app.preview_image.is_some() {
            app.render_image_preview(f, main_chunks[1], pb);
        } else {
            f.render_widget(
                Paragraph::new(app.preview_content.as_str())
                    .block(pb)
                    .scroll((app.preview_scroll, 0))
                    .wrap(ratatui::widgets::Wrap { trim: false }), 
                main_chunks[1]
            );
        }
    }

    async fn handle_event(&mut self, event: &Event, app: &mut App) -> Result<Message> {
        match event {
            Event::Key(key) => {
                match key.code {
                    KeyCode::Up => { app.move_selection(-1); let _ = app.update_preview().await; return Ok(Message::Consume); }
                    KeyCode::Down => { app.move_selection(1); let _ = app.update_preview().await; return Ok(Message::Consume); }
                    KeyCode::Char('h') => { app.toggle_guide_overlay(); return Ok(Message::Consume); }
                    KeyCode::Char('x') | KeyCode::Char('c') if app.view_mode == ViewMode::Tasks => {
                        let selected = app.list_state.selected().unwrap_or(0);
                        app.cancel_task_at(selected);
                        return Ok(Message::Consume);
                    }
                    KeyCode::Enter | KeyCode::Right => {
                        if app.view_mode == ViewMode::Tasks {
                            let selected = app.list_state.selected().unwrap_or(0);
                            let task_info = app.tasks.iter().rev().nth(selected).map(|t| (t.cwd.clone(), t.data.clone()));
                            if let Some((task_cwd, Some(data))) = task_info {
                                match data {
                                    TaskData::Duplicates(d) => { app.duplicates = d; app.view_mode = ViewMode::Duplicates; app.focus = Focus::DuplicateGroups; },
                                    TaskData::Search(s) => { app.search_results = s; app.view_mode = ViewMode::Search; app.focus = Focus::Explorer; },
                                    TaskData::Editor(p) => { 
                                        app.current_dir = task_cwd; 
                                        app.view_mode = ViewMode::Explorer;
                                        let _ = app.refresh().await; 
                                        app.active_terminal = Some(p); app.focus = Focus::Terminal; 
                                    }
                                }
                                app.list_state.select(Some(0));
                                let _ = app.update_preview().await;
                            }
                        } else if app.view_mode == ViewMode::Search {
                            let selected = app.list_state.selected().unwrap_or(0);
                            if let Some(path) = app.search_results.get(selected).cloned() {
                                if let Some(parent) = path.parent() {
                                    app.current_dir = parent.to_path_buf();
                                    app.view_mode = ViewMode::Explorer;
                                    app.refresh().await?;
                                    if let Some(idx) = app.entries.iter().position(|e| e.path == path) { app.table_state.select(Some(idx)); }
                                    let _ = app.update_preview().await;
                                }
                            }
                        }
                        return Ok(Message::Consume);
                    }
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
