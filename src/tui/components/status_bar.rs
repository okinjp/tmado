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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StatusBarAction {
    None,
    Consume,
    OpenGuide,
    Refresh,
}

pub struct StatusBarComponent;

impl StatusBarComponent {
    pub fn new() -> Self {
        Self
    }

    pub fn handle_mouse(app: &App, mouse: &crossterm::event::MouseEvent) -> StatusBarAction {
        let (x, y) = (mouse.column, mouse.row);
        let in_status = rect_contains(app.ui_layout.status, x, y);
        if !matches!(mouse.kind, crossterm::event::MouseEventKind::Down(crossterm::event::MouseButton::Left)) {
            return if in_status { StatusBarAction::Consume } else { StatusBarAction::None };
        }
        if let Some(rect) = app.ui_layout.status_refresh_rect {
            if rect_contains(rect, x, y) {
                return StatusBarAction::Refresh;
            }
        }
        if let Some(rect) = app.ui_layout.status_guide_rect {
            if rect_contains(rect, x, y) {
                return StatusBarAction::OpenGuide;
            }
        }
        if in_status {
            StatusBarAction::Consume
        } else {
            StatusBarAction::None
        }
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
                        let pct = (progress.current.min(progress.total) as f64
                            / progress.total as f64
                            * 100.0)
                            .round();
                        line.push_str(&format!(
                            " [{}] {:.0}% ({}/{}) {}",
                            crate::tui::ui::progress_bar(progress.current, progress.total, 8),
                            pct,
                            progress.current,
                            progress.total,
                            progress.message
                        ));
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
        let refresh_text = if app.focus == Focus::Terminal {
            None
        } else if alt_label.is_empty() {
            Some("[R] Refresh ".to_string())
        } else {
            Some(format!("[R/{}] Refresh ", alt_label))
        };
        let refresh_hint = refresh_text.clone().unwrap_or_default();

        let hints = match (app.view_mode, app.focus) {
            (ViewMode::Tasks, Focus::Preview) => format!(
                "[Arrows] Scroll [Tab] List {}[h] Guide ",
                refresh_hint
            ),
            (ViewMode::Search, Focus::Preview) if app.has_image_preview() => {
                let ss = if app.slideshow_active { "Stop SS" } else { "Start SS" };
                format!(
                    "[n/p] Next/Prev [s] {} [i] Info [Tab] List {}[h] Guide ",
                    ss, refresh_hint
                )
            }
            (ViewMode::Search, Focus::Preview) => format!(
                "[Arrows] Scroll [e] Edit [i] Info [Tab] List {}[h] Guide ",
                refresh_hint
            ),
            (ViewMode::Search, Focus::Explorer) => format!(
                "[Arrows] Nav [Enter] Jump [Tab] Preview [i] Info {}[h] Guide ",
                refresh_hint
            ),
            (ViewMode::Tasks, Focus::Explorer) => format!(
                "[Arrows] Nav [Enter] Open [x/c] Cancel [Tab] Details {}[h] Guide ",
                refresh_hint
            ),
            (_, Focus::Preview) if app.has_image_preview() => {
                let ss = if app.slideshow_active { "Stop SS" } else { "Start SS" };
                format!("[n/p] Next/Prev [s] {} [i] Info {}[h] Guide ", ss, refresh_hint)
            }
            (_, Focus::Preview) => format!("[Arrows] Scroll [e] Edit [i] Info {}[h] Guide ", refresh_hint),
            (_, Focus::Explorer) if app.view_mode == ViewMode::Explorer => {
                format!("[Arrows] Nav [Enter] Open [i] Info {}[h] Guide ", refresh_hint)
            }
            (_, Focus::DuplicateGroups) | (_, Focus::DuplicatePaths) => {
                format!("[Arrows] Nav [Space] Mark [i] Info {}[h] Guide ", refresh_hint)
            }
            (_, Focus::Terminal) => "[Ctrl+]] Detach [Esc,Esc] Detach [h] Guide ".to_string(),
            _ => format!("{}[h] Guide ", refresh_hint),
        };

        let guide_text = "[h] Guide ";
        let max_hint_width = area.width;
        let total_hint_width = hints.chars().count() as u16;
        let hint_width = total_hint_width.min(max_hint_width);
        let display_hints: String = if total_hint_width > max_hint_width {
            let skip = (total_hint_width - max_hint_width) as usize;
            hints.chars().skip(skip).collect()
        } else {
            hints.clone()
        };
        let hint_x = area.x.saturating_add(area.width).saturating_sub(hint_width);
        let rect_for = |needle: &str| -> Option<Rect> {
            display_hints.find(needle).map(|byte_idx| {
                let char_idx = display_hints[..byte_idx].chars().count() as u16;
                Rect::new(
                    hint_x.saturating_add(char_idx),
                    area.y,
                    needle.chars().count() as u16,
                    1,
                )
            })
        };

        let chunks = Layout::default()
            .direction(Direction::Horizontal)
            .constraints([Constraint::Min(0), Constraint::Length(hint_width)])
            .split(area);

        app.ui_layout.status = area;
        app.ui_layout.status_guide_rect = rect_for(guide_text);
        app.ui_layout.status_refresh_rect =
            refresh_text.as_deref().and_then(|text| rect_for(text));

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
