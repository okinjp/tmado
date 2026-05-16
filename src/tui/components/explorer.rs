use ratatui::{
    widgets::{Block, Borders, Table, Row, Cell},
    layout::{Constraint, Rect},
    style::{Color, Modifier, Style},
    Frame,
};
use crate::tui::app::{App, Focus};
use crate::tui::components::Component;
use crate::tui::utils::format_size;

pub struct ExplorerComponent;

impl ExplorerComponent {
    pub fn new() -> Self {
        Self
    }
}

impl Component for ExplorerComponent {
    fn draw(&mut self, f: &mut Frame, area: Rect, app: &mut App) {
        let theme_color = match app.config.theme_color.to_lowercase().as_str() { 
            "blue" => Color::Blue, 
            "green" => Color::Green, 
            "cyan" => Color::Cyan, 
            _ => Color::Yellow 
        };

        let rows: Vec<Row> = app.entries.iter().map(|e| {
            let name = if app.config.show_dotdot && app.current_dir.parent().map(|p| p == e.path).unwrap_or(false) { 
                "..".to_string() 
            } else if app.config.show_current && e.path == app.current_dir { 
                ".".to_string() 
            } else { 
                e.path.file_name().unwrap_or_default().to_string_lossy().to_string() 
            };
            let icon = if e.is_dir { "📁" } else { "📄" };
            let mark = if app.selected_paths.contains(&e.path) { "[x] " } else { "" };
            let size = if e.is_dir { "-".to_string() } else { format_size(e.size) };
            let date = e.modified.map(|m| m.format("%Y-%m-%d %H:%M").to_string()).unwrap_or_default();
            
            Row::new(vec![
                Cell::from(format!("{} {}{}", icon, mark, name)),
                Cell::from(size),
                Cell::from(date)
            ])
        }).collect();

        let block = Block::default()
            .title(" Files ")
            .borders(Borders::ALL)
            .border_style(if app.focus == Focus::Explorer { 
                Style::default().fg(theme_color) 
            } else { 
                Style::default() 
            });

        let table = Table::new(rows, [
            Constraint::Percentage(55),
            Constraint::Percentage(15),
            Constraint::Percentage(30),
        ])
        .header(Row::new(vec!["Name", "Size", "Modified"])
            .style(Style::default().add_modifier(Modifier::BOLD)))
        .row_highlight_style(Style::default().bg(Color::Blue).fg(Color::White))
        .block(block);

        f.render_stateful_widget(table, area, &mut app.table_state);
    }
}
