use ratatui::{
    widgets::{Block, Borders, List, ListItem, Paragraph},
    layout::{Rect, Layout, Direction, Constraint},
    style::{Color, Style},
    Frame,
};
use crate::tui::app::{App, Focus, ViewMode};
use crate::tui::components::Component;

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
                .title(" Preview ")
                .borders(Borders::ALL)
                .border_style(if app.focus == Focus::Preview { 
                    Style::default().fg(theme_color) 
                } else { 
                    Style::default() 
                });
            
            if app.preview_image.is_some() {
                app.render_image_preview(f, p_area, pb);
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
}
