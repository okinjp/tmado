use ratatui::{
    widgets::Paragraph,
    layout::{Rect, Layout, Constraint, Direction},
    style::{Color, Style},
    Frame,
};
use crate::tui::app::{App, ViewMode, Focus};
use crate::tui::components::Component;
use crate::tui::notifications::NotificationLevel;
use crate::tui::ui::rect_contains;

pub struct StatusBarComponent;

impl StatusBarComponent {
    pub fn new() -> Self {
        Self
    }

    pub fn handle_mouse(app: &mut App, mouse: &crossterm::event::MouseEvent) -> bool {
        if !matches!(mouse.kind, crossterm::event::MouseEventKind::Down(crossterm::event::MouseButton::Left)) {
            return rect_contains(app.ui_layout.status, mouse.column, mouse.row);
        }
        if let Some(rect) = app.ui_layout.status_guide_rect {
            if rect_contains(rect, mouse.column, mouse.row) {
                app.show_guide_overlay = true;
                return true;
            }
        }
        rect_contains(app.ui_layout.status, mouse.column, mouse.row)
    }
}

impl Component for StatusBarComponent {
    fn draw(&mut self, f: &mut Frame, area: Rect, app: &mut App) {
        let running = app.task_manager.running_count();
        let queued = app.task_manager.queued_count();
        let active_task = app.task_manager.latest_active();
        let status_text = if let Some(notification) = app.notifications.current() {
            let hint = if !notification.dismissible {
                ""
            } else if app.focus == Focus::Terminal {
                "(Ctrl+] to clear)"
            } else {
                "(Esc to clear)"
            };
            format!(" {}: {} {}", notification.level.label(), notification.message, hint)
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

        let alt_label = app
            .refresh_alt_key
            .as_ref()
            .map(|k| k.label())
            .unwrap_or_default();
        let refresh_hint = if app.focus == Focus::Terminal || alt_label.is_empty() {
            "[R] Refresh ".to_string()
        } else {
            format!("[R/{}] Refresh ", alt_label)
        };

        let hints = match app.focus {
            Focus::Preview if app.has_image_preview() => {
                let ss = if app.slideshow_active { "Stop SS" } else { "Start SS" };
                format!("[n/p] Next/Prev [s] {} {}[h] Guide ", ss, refresh_hint)
            }
            Focus::Preview => format!("[Arrows] Scroll [e] Edit {}[h] Guide ", refresh_hint),
            Focus::Explorer if app.view_mode == ViewMode::Explorer => {
                format!("[Arrows] Nav [Enter] Open {}[h] Guide ", refresh_hint)
            }
            Focus::Explorer if app.view_mode == ViewMode::Search => {
                format!("[Arrows] Nav [Right] Jump {}[h] Guide ", refresh_hint)
            }
            Focus::Explorer if app.view_mode == ViewMode::Tasks => {
                format!("[Arrows] Nav [x/c] Cancel [Enter] Open [h] Guide ")
            }
            Focus::DuplicateGroups | Focus::DuplicatePaths => {
                format!("[Arrows] Nav [Space] Mark {}[h] Guide ", refresh_hint)
            }
            Focus::Terminal => "[Ctrl+]] Detach [Esc,Esc] Detach [h] Guide ".to_string(),
            _ => "[h] Guide ".to_string(),
        };

        let guide_text = "[h] Guide ";
        let guide_width = guide_text.chars().count() as u16;
        let max_hint_width = area.width;
        let total_hint_width = hints.chars().count() as u16;
        let hint_width = total_hint_width.min(max_hint_width);
        let display_hints: String = if total_hint_width > max_hint_width {
            let skip = (total_hint_width - max_hint_width) as usize;
            hints.chars().skip(skip).collect()
        } else {
            hints.clone()
        };

        let chunks = Layout::default()
            .direction(Direction::Horizontal)
            .constraints([Constraint::Min(0), Constraint::Length(hint_width)])
            .split(area);

        app.ui_layout.status = area;
        app.ui_layout.status_guide_rect = if hint_width >= guide_width {
            Some(Rect::new(
                area.x.saturating_add(area.width).saturating_sub(guide_width),
                area.y,
                guide_width,
                1,
            ))
        } else {
            None
        };

        let style_for_level = |level: NotificationLevel| match level {
            NotificationLevel::Error => Style::default().bg(Color::Red).fg(Color::White),
            NotificationLevel::Warning => Style::default().bg(Color::Yellow).fg(Color::Black),
            NotificationLevel::Success => Style::default().bg(Color::Green).fg(Color::Black),
            NotificationLevel::Info => Style::default().bg(Color::Cyan).fg(Color::Black),
        };
        let status_style = app
            .notifications
            .current()
            .map(|n| style_for_level(n.level))
            .unwrap_or_else(|| Style::default().bg(Color::White).fg(Color::Black));

        f.render_widget(Paragraph::new(status_text).style(status_style), chunks[0]);
        f.render_widget(
            Paragraph::new(display_hints)
                .style(status_style)
                .alignment(ratatui::layout::Alignment::Right),
            chunks[1],
        );
    }
}
