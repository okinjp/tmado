use ratatui::{
    layout::{Constraint, Direction, Layout, Rect},
    style::{Color, Style},
    widgets::Paragraph,
    Frame,
};
use std::time::Instant;
use unicode_width::UnicodeWidthStr;

use crate::tui::app::{App, Focus, ViewMode};
use crate::tui::components::Component;
use crate::tui::marquee::MarqueeConfig;
use crate::tui::notifications::NotificationLevel;
use crate::tui::task_display::{compact_progress, compact_task_title, summarize_command};
use crate::tui::tasks::TaskKind;
use crate::tui::ui::{rect_contains, tail_for_width, truncate_end_width, truncate_middle_width};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StatusBarAction {
    None,
    Consume,
    OpenGuide,
    Refresh,
    OpenPathInput,
    OpenConflicts,
}

pub struct StatusBarComponent;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum StatusTier {
    Wide,
    Medium,
    Narrow,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PrimaryKind {
    Notification,
    Activity,
    Task,
    View,
}

impl StatusBarComponent {
    pub fn new() -> Self {
        Self
    }

    pub fn handle_mouse(app: &App, mouse: &crossterm::event::MouseEvent) -> StatusBarAction {
        let (x, y) = (mouse.column, mouse.row);
        let in_status = rect_contains(app.ui_layout.status, x, y);
        if !matches!(
            mouse.kind,
            crossterm::event::MouseEventKind::Down(crossterm::event::MouseButton::Left)
        ) {
            return if in_status {
                StatusBarAction::Consume
            } else {
                StatusBarAction::None
            };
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
        if let Some(rect) = app.ui_layout.status_dir_rect {
            if rect_contains(rect, x, y) {
                return StatusBarAction::OpenPathInput;
            }
        }
        if app
            .ui_layout
            .status_conflict_rect
            .is_some_and(|rect| rect_contains(rect, x, y))
        {
            return StatusBarAction::OpenConflicts;
        }
        if in_status {
            StatusBarAction::Consume
        } else {
            StatusBarAction::None
        }
    }

    fn tier_for_width(width: u16) -> StatusTier {
        if width >= 100 {
            StatusTier::Wide
        } else if width >= 72 {
            StatusTier::Medium
        } else {
            StatusTier::Narrow
        }
    }

    fn build_hints(app: &App) -> (String, Option<String>) {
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
            (ViewMode::Tasks, Focus::Preview) => {
                format!("[Arrows] Scroll [Tab] List {}[h] Guide ", refresh_hint)
            }
            (ViewMode::Search, Focus::Preview) if app.has_image_preview() => {
                let ss = if app.slideshow_active {
                    "Stop SS"
                } else {
                    "Start SS"
                };
                format!(
                    "[n/p] Next/Prev [s] {} [i] Info [t] Tasks [Tab] List {}[h] Guide ",
                    ss, refresh_hint
                )
            }
            (ViewMode::Search, Focus::Preview) => format!(
                "[Arrows] Scroll [e] Edit [i] Info [t] Tasks [Tab] List {}[h] Guide ",
                refresh_hint
            ),
            (ViewMode::Search, Focus::Explorer) => format!(
                "[Arrows] Nav [Enter] Jump [Tab] Preview [i] Info [t] Tasks {}[h] Guide ",
                refresh_hint
            ),
            (ViewMode::Tasks, Focus::Explorer) => format!(
                "[Arrows] Nav [Enter] Open [x/c] Cancel [Tab] Details [Esc] Back {}[h] Guide ",
                refresh_hint
            ),
            (_, Focus::Preview) if app.has_image_preview() => {
                let ss = if app.slideshow_active {
                    "Stop SS"
                } else {
                    "Start SS"
                };
                format!(
                    "[n/p] Next/Prev [s] {} [i] Info {}[h] Guide ",
                    ss, refresh_hint
                )
            }
            (_, Focus::Preview) => format!(
                "[Arrows] Scroll [e] Edit [i] Info {}[h] Guide ",
                refresh_hint
            ),
            (_, Focus::Explorer) if app.view_mode == ViewMode::Explorer => {
                format!(
                    "[Arrows] Nav [Enter] Open [i] Info [t] Tasks {}[h] Guide ",
                    refresh_hint
                )
            }
            (_, Focus::DuplicateGroups) | (_, Focus::DuplicatePaths) => {
                format!(
                    "[Arrows] Nav [Enter] Open [Space] Mark [i] Info [t] Tasks {}[h] Guide ",
                    refresh_hint
                )
            }
            (_, Focus::Terminal) => "[Ctrl+]] Detach [Esc,Esc] Detach [h] Guide ".to_string(),
            _ => format!("{}[h] Guide ", refresh_hint),
        };
        (hints, refresh_text)
    }

    fn notification_hint(app: &App) -> &'static str {
        if app.focus == Focus::Terminal {
            "(Ctrl+] to clear)"
        } else {
            "(Esc to clear)"
        }
    }

    fn build_primary(app: &App, tier: StatusTier) -> (PrimaryKind, String, Option<Style>) {
        let style_for_level = |level: NotificationLevel| match level {
            NotificationLevel::Error => Style::default().bg(Color::Red).fg(Color::White),
            NotificationLevel::Warning => Style::default().bg(Color::Yellow).fg(Color::Black),
            NotificationLevel::Success => Style::default().bg(Color::Green).fg(Color::Black),
            NotificationLevel::Info => Style::default().bg(Color::Cyan).fg(Color::Black),
        };
        if let Some(notification) = app.notifications.current() {
            let hint = if !notification.dismissible {
                ""
            } else {
                Self::notification_hint(app)
            };
            // Keep the notification message first so narrow status bars do
            // not truncate the actionable text ("needs conflict", errors).
            let text = format!(
                " {}: {} {}",
                notification.level.label(),
                notification.message,
                hint
            );
            return (
                PrimaryKind::Notification,
                text,
                Some(style_for_level(notification.level)),
            );
        }
        if !app.transfer_conflicts.is_empty() {
            return (
                PrimaryKind::Task,
                format!(" Conflicts: {} (click)", app.transfer_conflicts.len()),
                Some(style_for_level(NotificationLevel::Warning)),
            );
        }
        if let Some(activity) = &app.activity {
            return (
                PrimaryKind::Activity,
                format!(" ⠋ {}", activity.label),
                None,
            );
        }
        let running = app.task_manager.running_count();
        let queued = app.task_manager.queued_count();
        if running > 0 || queued > 0 {
            let mut text = if running > 0 {
                format!(" Tasks: {}", running)
            } else {
                " Tasks: 0".to_string()
            };
            if queued > 0 {
                text.push_str(&format!(" (+{} queued)", queued));
            }
            if let Some(task) = app.task_manager.latest_active() {
                let title = compact_task_title(task);
                let progress = compact_progress(task, 22);
                text.push_str(&format!(" | #{} {}", task.id, title));
                if !progress.is_empty() {
                    text.push(' ');
                    text.push_str(&progress);
                }
                if tier == StatusTier::Wide {
                    if let TaskKind::BulkAction { commands, .. } = &task.kind {
                        if let Some(progress) = &task.progress {
                            if progress.total > 0 && progress.current > 0 {
                                let idx = (progress.current - 1) as usize;
                                if let Some(command) = commands.get(idx) {
                                    let summary = summarize_command(command, 20);
                                    if !summary.is_empty() {
                                        text.push(' ');
                                        text.push_str(&summary);
                                    }
                                }
                            }
                        }
                    }
                }
            }
            return (PrimaryKind::Task, text, None);
        }
        let text = match app.view_mode {
            ViewMode::Explorer => {
                let selected = app.table_state.selected().unwrap_or(0);
                if let Some(entry) = app.entries.get(selected) {
                    format!(
                        " [{}/{}] {} ({})",
                        selected + 1,
                        app.entries.len(),
                        entry.path.display(),
                        if entry.is_dir { "Dir" } else { "File" }
                    )
                } else {
                    format!(" [{}] No files", app.entries.len())
                }
            }
            ViewMode::Duplicates => format!(" Duplicates Mode: {} groups", app.duplicates.len()),
            ViewMode::Search => format!(" Search Results: {} matches", app.search_results.len()),
            ViewMode::Tasks => format!(" Task History: {} tasks", app.task_manager.tasks().len()),
        };
        (PrimaryKind::View, text, None)
    }

    fn narrow_task_primary(app: &App, available_left: usize) -> (String, usize) {
        let running = app.task_manager.running_count();
        let queued = app.task_manager.queued_count();
        let short = format!(" Tasks: {}", running);
        let long = if queued > 0 {
            format!(" Tasks: {} (+{})", running, queued)
        } else {
            short.clone()
        };
        let sep_w = 3usize;
        // Prefer showing queued count if there is still room for a minimal Dir.
        if queued > 0 && long.width() + sep_w + 6 <= available_left {
            (long, 8)
        } else {
            (short, 6)
        }
    }
}

impl Component for StatusBarComponent {
    fn draw(&mut self, f: &mut Frame, area: Rect, app: &mut App) {
        let now = Instant::now();
        let tier = Self::tier_for_width(area.width);
        let (hints_raw, refresh_text) = Self::build_hints(app);
        let conflict_only =
            !app.transfer_conflicts.is_empty() && app.notifications.current().is_none();
        let max_hint_width = match tier {
            StatusTier::Wide => {
                (area.width as usize).saturating_sub(if conflict_only { 22 } else { 0 })
            }
            StatusTier::Medium => ((area.width as usize * 45) / 100).max(10),
            StatusTier::Narrow => {
                if area.width >= 40 {
                    "[h] Guide ".width()
                } else {
                    0
                }
            }
        };
        let display_hints: String = match tier {
            StatusTier::Narrow => {
                if area.width >= 40 {
                    "[h] Guide ".to_string()
                } else {
                    String::new()
                }
            }
            _ => {
                if hints_raw.width() > max_hint_width {
                    tail_for_width(&hints_raw, max_hint_width)
                } else {
                    hints_raw.clone()
                }
            }
        };
        let hint_width = display_hints.width().min(area.width as usize) as u16;
        let left_width = area.width.saturating_sub(hint_width);

        let (kind, mut primary_text, notification_style) = Self::build_primary(app, tier);
        if kind == PrimaryKind::Task && tier == StatusTier::Narrow {
            if app.transfer_conflicts.is_empty() {
                let (narrow_text, _) = Self::narrow_task_primary(app, left_width as usize);
                primary_text = narrow_text;
            } else {
                primary_text = format!(" Conflicts: {}", app.transfer_conflicts.len());
            }
        }
        let project_badge_in_title = app
            .preview_title_for_width(app.preview_area.width)
            .contains("[Project]");
        if app.project_preview_badge && !project_badge_in_title {
            primary_text = format!(" [Project]{}", primary_text);
        }
        let left = left_width as usize;
        let sep = " │ ";
        let sep_width = 3usize;
        let dir_label = "Dir: ";
        let dir_path = app.compact_current_dir();
        let path_width = dir_path.width();
        let dir_full_width = dir_label.width() + path_width;
        let mut dir_width = 0usize;

        match (kind, tier) {
            (PrimaryKind::Notification, _) => {
                let pw = primary_text.width();
                if left >= pw + sep_width + 8 {
                    dir_width = (left - pw - sep_width).min(48);
                }
            }
            (PrimaryKind::Task, StatusTier::Narrow) => {
                let pw = primary_text.width();
                if left >= pw + sep_width + 6 {
                    dir_width = left - pw - sep_width;
                }
            }
            _ => {
                let dir_min = if left >= 28 {
                    10
                } else if left >= 18 {
                    8
                } else {
                    0
                };
                if dir_min > 0 {
                    let dir_max = ((left * 40) / 100).clamp(dir_min, 48);
                    let primary_min = 12usize.min(left);
                    let available_for_dir = left.saturating_sub(primary_min + sep_width);
                    if available_for_dir >= dir_min {
                        let desired = dir_full_width.clamp(dir_min, dir_max);
                        let width = desired.min(available_for_dir);
                        if width >= dir_min {
                            dir_width = width;
                        }
                    }
                }
            }
        }

        let marquee_config = MarqueeConfig::from_ui(&app.config.ui);
        let mut dir_rect = None;
        let left_text = if dir_width > 0 && dir_width > dir_label.width() {
            let viewport = dir_width - dir_label.width();
            let key = format!("status:{}:{}:{}", dir_path, viewport, dir_label.width());
            app.status_dir_marquee
                .sync(now, &marquee_config, key, path_width, viewport);
            app.status_dir_marquee.advance(now, &marquee_config);
            let visible_path = if path_width <= viewport {
                dir_path.clone()
            } else if marquee_config.enabled {
                app.status_dir_marquee.visible(&dir_path)
            } else {
                truncate_middle_width(&dir_path, viewport)
            };
            let dir_segment = format!("{}{}", dir_label, visible_path);
            let primary_budget = left.saturating_sub(dir_width + sep_width);
            let primary_trimmed = truncate_end_width(primary_text.trim_end(), primary_budget);
            let dir_rendered = truncate_end_width(&dir_segment, dir_width);
            let prefix_width = primary_trimmed.width() + sep.width();
            let dir_rendered_width = dir_rendered.width();
            if dir_rendered_width > 0 && prefix_width < left {
                dir_rect = Some(Rect::new(
                    area.x.saturating_add(prefix_width as u16),
                    area.y,
                    dir_rendered_width as u16,
                    1,
                ));
            }
            format!("{}{}{}", primary_trimmed, sep, dir_rendered)
        } else {
            app.status_dir_marquee.sync(
                now,
                &marquee_config,
                format!("status:none:{}", dir_path),
                0,
                0,
            );
            truncate_end_width(primary_text.trim_end(), left)
        };

        let hints_width = display_hints.width() as u16;
        let hint_x = area
            .x
            .saturating_add(area.width)
            .saturating_sub(hints_width);
        let rect_for = |needle: &str| -> Option<Rect> {
            display_hints.find(needle).map(|byte_idx| {
                let col = display_hints[..byte_idx].width() as u16;
                Rect::new(hint_x.saturating_add(col), area.y, needle.width() as u16, 1)
            })
        };

        let chunks = Layout::default()
            .direction(Direction::Horizontal)
            .constraints([Constraint::Min(0), Constraint::Length(hints_width)])
            .split(area);

        app.ui_layout.status = area;
        app.ui_layout.status_guide_rect = rect_for("[h] Guide ");
        app.ui_layout.status_refresh_rect = refresh_text.as_deref().and_then(rect_for);
        app.ui_layout.status_dir_rect = dir_rect;
        app.ui_layout.status_conflict_rect = if !app.transfer_conflicts.is_empty() {
            let width = dir_rect.map_or(chunks[0].width, |rect| rect.x.saturating_sub(area.x));
            Some(Rect::new(area.x, area.y, width, area.height))
        } else {
            None
        };

        let status_style = notification_style
            .unwrap_or_else(|| Style::default().bg(Color::White).fg(Color::Black));
        f.render_widget(Paragraph::new(left_text).style(status_style), chunks[0]);
        if hints_width > 0 {
            f.render_widget(
                Paragraph::new(display_hints)
                    .style(status_style)
                    .alignment(ratatui::layout::Alignment::Right),
                chunks[1],
            );
        }
    }
}
