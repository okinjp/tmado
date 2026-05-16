use ratatui::{
    widgets::{Block, Borders, List, ListItem, Paragraph},
    layout::{Rect, Layout, Direction, Constraint},
    style::{Color, Style},
    Frame,
};
use crate::tui::app::{App, Focus, ViewMode};
use crate::tui::components::Component;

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
}
