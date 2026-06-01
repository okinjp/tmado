use ratatui::{
    widgets::Paragraph,
    layout::{Rect, Layout, Constraint, Direction},
    style::{Color, Style},
    Frame,
};
use crate::tui::app::{App, ViewMode, Focus};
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
        let chunks = Layout::default()
            .direction(Direction::Horizontal)
            .constraints([Constraint::Min(0), Constraint::Length(40)])
            .split(area);

        let status_text = match (app.is_loading, &app.current_progress, &app.view_mode, &app.error_message) {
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
            (false, _, ViewMode::Duplicates, _) => format!(" Duplicates Mode: {} groups", app.duplicates.len()),
            (false, _, ViewMode::Search, _) => format!(" Search Results: {} matches", app.search_results.len()),
            (false, _, ViewMode::Tasks, _) => format!(" Task History: {} tasks", app.tasks.len())
        };

        let hints = match app.focus {
            Focus::Preview if app.preview_image.is_some() => {
                let ss = if app.slideshow_active { "Stop SS" } else { "Start SS" };
                format!("[n/p] Next/Prev [s] {} [h] Help ", ss)
            }
            Focus::Preview => "[Arrows] Scroll [e] Edit [Tab] Back [h] Help ".to_string(),
            Focus::Explorer if app.view_mode == ViewMode::Explorer => "[Arrows] Nav [Enter] Open [h] Help ".to_string(),
            Focus::Explorer if app.view_mode == ViewMode::Search => "[Arrows] Nav [Right] Jump [h] Help ".to_string(),
            Focus::DuplicateGroups | Focus::DuplicatePaths => "[Arrows] Nav [Space] Mark [h] Help ".to_string(),
            Focus::Terminal => "[Ctrl+a, d] Detach [Esc,Esc] Exit [h] Help ".to_string(),
            _ => "[h] Help ".to_string(),
        };

        let status_style = if app.error_message.is_some() { 
            Style::default().bg(Color::Red).fg(Color::White) 
        } else { 
            Style::default().bg(Color::White).fg(Color::Black) 
        };

        f.render_widget(Paragraph::new(status_text).style(status_style), chunks[0]);
        f.render_widget(Paragraph::new(hints).style(status_style).alignment(ratatui::layout::Alignment::Right), chunks[1]);
    }
}
