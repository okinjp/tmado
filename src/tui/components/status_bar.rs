use ratatui::{
    widgets::Paragraph,
    layout::{Rect, Layout, Constraint, Direction},
    style::{Color, Style},
    Frame,
};
use crate::tui::app::{App, ViewMode, Focus};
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

        let running = app.task_manager.running_count();
        let queued = app.task_manager.queued_count();
        let active_task = app.task_manager.latest_active();
        let status_text = if let Some(error) = &app.error_message {
            format!(" Error: {} (Esc to clear)", error)
        } else if running > 0 || queued > 0 {
            let mut line = format!(" Tasks: {}", running);
            if queued > 0 {
                line.push_str(&format!(" ({} queued)", queued));
            }
            if let Some(task) = active_task {
                line.push_str(&format!(" | {}", task.description));
                if let Some(progress) = &task.progress {
                    if progress.total > 0 {
                        line.push_str(&format!(" [{}/{}] {}", progress.current, progress.total, progress.message));
                    } else {
                        line.push_str(&format!(" {}", progress.message));
                    }
                }
            }
            line
        } else {
            match app.view_mode {
                ViewMode::Explorer => {
                    let selected = app.table_state.selected().unwrap_or(0);
                    if let Some(entry) = app.entries.get(selected) {
                        format!(" [{}/{}] {} ({})", selected + 1, app.entries.len(), entry.path.display(), if entry.is_dir { "Dir" } else { "File" })
                    } else { format!(" [{}] No files", app.entries.len()) }
                }
                ViewMode::Duplicates => format!(" Duplicates Mode: {} groups", app.duplicates.len()),
                ViewMode::Search => format!(" Search Results: {} matches", app.search_results.len()),
                ViewMode::Tasks => format!(" Task History: {} tasks", app.task_manager.tasks().len()),
            }
        };

        let hints = match app.focus {
            Focus::Preview if app.has_image_preview() => {
                let ss = if app.slideshow_active { "Stop SS" } else { "Start SS" };
                format!("[n/p] Next/Prev [s] {} [h] Guide ", ss)
            }
            Focus::Preview => "[Arrows] Scroll [e] Edit [Tab] Back [h] Guide ".to_string(),
            Focus::Explorer if app.view_mode == ViewMode::Explorer => "[Arrows] Nav [Enter] Open [h] Guide ".to_string(),
            Focus::Explorer if app.view_mode == ViewMode::Search => "[Arrows] Nav [Right] Jump [h] Guide ".to_string(),
            Focus::Explorer if app.view_mode == ViewMode::Tasks => "[Arrows] Nav [x/c] Cancel [Enter] Open ".to_string(),
            Focus::DuplicateGroups | Focus::DuplicatePaths => "[Arrows] Nav [Space] Mark [h] Guide ".to_string(),
            Focus::Terminal => "[Ctrl+a, d] Detach [Esc,Esc] Exit [h] Guide ".to_string(),
            _ => "[h] Guide ".to_string(),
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
