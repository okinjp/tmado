use ratatui::{
    widgets::Paragraph,
    layout::Rect,
    style::{Color, Style},
    Frame,
};
use crate::tui::app::{App, TaskStatus, ViewMode};
use crate::core::ProgressUpdate;
use crate::tui::components::Component;

pub struct StatusBarComponent;

impl StatusBarComponent {
    pub fn new() -> Self {
        Self
    }
}

impl Component for StatusBarComponent {
    fn draw(&mut self, f: &mut Frame, area: Rect, app: &mut App) {
        let status_bar = match (app.is_loading, &app.current_progress, &app.view_mode, &app.error_message) {
            (_, _, _, Some(e)) => format!(" Error: {} (Esc to clear)", e),
            (true, Some(ProgressUpdate::Running { current, total, message }), _, _) => {
                if *total > 0 { format!(" [{}/{}] {}", current, total, message) } 
                else { format!(" [{}] {}", current, message) }
            },
            (true, Some(ProgressUpdate::Started(msg)), _, _) => format!(" {}", msg),
            (true, _, _, _) => " Processing... (Esc to cancel)".to_string(),
            (false, _, ViewMode::Explorer, _) => {
                let selected = app.table_state.selected().unwrap_or(0);
                if let Some(entry) = app.entries.get(selected) {
                    format!(" [{}/{}] {} ({})", selected + 1, app.entries.len(), entry.path.display(), if entry.is_dir { "Dir" } else { "File" })
                } else { format!(" [{}] No files", app.entries.len()) }
            },
            (false, _, ViewMode::Duplicates, _) => {
                format!(" Duplicates Mode: {} groups found", app.duplicates.len())
            },
            (false, _, ViewMode::Search, _) => {
                format!(" Search Results: {} matches", app.search_results.len())
            },
            (false, _, ViewMode::Tasks, _) => {
                let running = app.tasks.iter().filter(|t| t.status == TaskStatus::Running).count();
                format!(" Task History: {} tasks ({} running)", app.tasks.len(), running)
            }
        };

        let status_style = if app.error_message.is_some() { 
            Style::default().bg(Color::Red).fg(Color::White) 
        } else { 
            Style::default().bg(Color::White).fg(Color::Black) 
        };

        f.render_widget(Paragraph::new(status_bar).style(status_style), area);
    }
}
