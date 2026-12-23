use ratatui::{
    layout::{Constraint, Direction, Layout, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Borders, List, ListItem, Paragraph, Wrap},
    Frame,
};
use crossterm::event::{Event, KeyCode, KeyModifiers, MouseButton, MouseEventKind};
use anyhow::Result;
use std::time::{Duration, Instant};
use unicode_width::UnicodeWidthStr;

use crate::tui::app::{App, Focus, ViewMode};
use crate::tui::components::{Component, Message};
use crate::tui::tasks::TaskStatus;
use crate::tui::ui::{
    list_row_at, progress_bar, rect_contains, truncate_end_width, wrapped_line_count,
    LIST_WHEEL_STEP,
};

pub struct TaskComponent {
    last_click: Option<(Instant, u16, u16, usize)>,
    last_max_scroll: u16,
    last_page: u16,
}

impl TaskComponent {
    pub fn new() -> Self {
        Self {
            last_click: None,
            last_max_scroll: 0,
            last_page: 1,
        }
    }

    fn status_color(status: &TaskStatus) -> Color {
        match status {
            TaskStatus::Queued => Color::Yellow,
            TaskStatus::Running => Color::Cyan,
            TaskStatus::Cancelling => Color::Magenta,
            TaskStatus::Finished => Color::Green,
            TaskStatus::Cancelled => Color::DarkGray,
            TaskStatus::Failed(_) => Color::Red,
        }
    }

    fn scroll_details(&mut self, app: &mut App, mut delta: i32) {
        if app.config.reverse_scroll {
            delta = -delta;
        }
        let next = (app.task_details_scroll as i32 + delta)
            .clamp(0, self.last_max_scroll as i32) as u16;
        app.task_details_scroll = next;
    }

    async fn handle_list_key(&mut self, key: &crossterm::event::KeyEvent, app: &mut App) -> Result<Message> {
        match key.code {
            KeyCode::Up => {
                let delta = if key.modifiers.contains(KeyModifiers::SHIFT) { -10 } else { -1 };
                app.move_selection(delta);
            }
            KeyCode::Down => {
                let delta = if key.modifiers.contains(KeyModifiers::SHIFT) { 10 } else { 1 };
                app.move_selection(delta);
            }
            KeyCode::PageUp => {
                app.move_selection(-25);
            }
            KeyCode::PageDown => {
                app.move_selection(25);
            }
            KeyCode::Enter | KeyCode::Right => {
                let selected = app.list_state.selected().unwrap_or(0);
                app.open_task_at(selected).await;
            }
            KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                let selected = app.list_state.selected().unwrap_or(0);
                app.cancel_task_at(selected);
            }
            KeyCode::Char('x') | KeyCode::Char('c') => {
                let selected = app.list_state.selected().unwrap_or(0);
                app.cancel_task_at(selected);
            }
            KeyCode::Char('h') | KeyCode::Char('?') => {
                app.toggle_guide_overlay();
            }
            KeyCode::Tab => {
                app.toggle_focus();
            }
            KeyCode::Esc => {
                app.notify_clear();
                app.view_mode = ViewMode::Explorer;
                app.focus = Focus::Explorer;
                app.slideshow_active = false;
                if let Err(e) = app.refresh().await {
                    return Ok(Message::Error(e.to_string()));
                }
            }
            _ => {}
        }
        Ok(Message::Consume)
    }

    fn handle_detail_key(&mut self, key: &crossterm::event::KeyEvent, app: &mut App) -> Message {
        match key.code {
            KeyCode::Up => self.scroll_details(app, -1),
            KeyCode::Down => self.scroll_details(app, 1),
            KeyCode::PageUp => {
                let page = self.last_page.max(1) as i32;
                self.scroll_details(app, -page);
            }
            KeyCode::PageDown => {
                let page = self.last_page.max(1) as i32;
                self.scroll_details(app, page);
            }
            KeyCode::Home => app.task_details_scroll = 0,
            KeyCode::End => app.task_details_scroll = self.last_max_scroll,
            KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                let selected = app.list_state.selected().unwrap_or(0);
                app.cancel_task_at(selected);
            }
            KeyCode::Char('h') | KeyCode::Char('?') => app.toggle_guide_overlay(),
            KeyCode::Tab => app.toggle_focus(),
            KeyCode::Esc => app.focus_list_pane(),
            _ => {}
        }
        Message::Consume
    }
}

impl Component for TaskComponent {
    fn draw(&mut self, f: &mut Frame, area: Rect, app: &mut App) {
        if app.view_mode != ViewMode::Tasks {
            return;
        }
        let theme_color = app.theme_color();
        let main_chunks = Layout::default()
            .direction(Direction::Horizontal)
            .constraints([Constraint::Percentage(40), Constraint::Percentage(60)])
            .split(area);
        app.ui_layout.content = area;
        app.ui_layout.list = main_chunks[0];
        app.ui_layout.detail = main_chunks[1];
        app.ui_layout.preview = None;
        app.ui_layout.paths = None;

        let list_block = Block::default()
            .title(" Task History ")
            .borders(Borders::ALL)
            .border_style(if app.is_list_pane_focused() {
                Style::default().fg(theme_color)
            } else {
                Style::default()
            });

        let tasks: Vec<&crate::tui::tasks::TaskRecord> =
            app.task_manager.tasks().iter().rev().collect();
        if tasks.is_empty() {
            let inner = list_block.inner(main_chunks[0]);
            f.render_widget(list_block, main_chunks[0]);
            f.render_widget(
                Paragraph::new(
                    " No tasks yet.\n\n Start a keyword search with s,\n duplicate search with d, open an editor\n with e, or run an action with a.",
                )
                .wrap(Wrap { trim: false }),
                inner,
            );
        } else {
            let available = main_chunks[0].width.saturating_sub(2) as usize;
            let items: Vec<ListItem> = tasks
                .iter()
                .map(|task| {
                    let tty_marker = if task.kind.is_interactive_terminal() {
                        "[TTY] "
                    } else {
                        ""
                    };
                    let prefix = format!(
                        "#{} {} {:<10} {}{}",
                        task.id,
                        task.timestamp.format("%H:%M"),
                        task.status.label(),
                        tty_marker,
                        ""
                    );
                    let suffix = task
                        .progress
                        .as_ref()
                        .map(|p| {
                            if p.total > 0 {
                                let pct = (p.current.min(p.total) as f64
                                    / p.total as f64
                                    * 100.0)
                                    .round();
                                format!(
                                    " [{}] {:.0}% ({}/{})",
                                    progress_bar(p.current, p.total, 8),
                                    pct,
                                    p.current,
                                    p.total
                                )
                            } else if !p.message.is_empty() {
                                format!(" {}", p.message)
                            } else {
                                String::new()
                            }
                        })
                        .unwrap_or_default();
                    let desc_budget = available
                        .saturating_sub(prefix.width() + suffix.width() + 1);
                    let desc = truncate_end_width(&task.description, desc_budget);
                    let status_style = Style::default()
                        .fg(Self::status_color(&task.status))
                        .add_modifier(Modifier::BOLD);
                    let line = Line::from(vec![
                        Span::styled(prefix, status_style),
                        Span::raw(desc),
                        Span::styled(suffix, Style::default().fg(Color::Gray)),
                    ]);
                    ListItem::new(line)
                })
                .collect();
            f.render_stateful_widget(
                List::new(items)
                    .highlight_style(Style::default().bg(Color::Blue).fg(Color::White))
                    .block(list_block),
                main_chunks[0],
                &mut app.list_state,
            );
        }

        let detail_block = Block::default()
            .title(app.task_details_title())
            .borders(Borders::ALL)
            .border_style(if app.focus == Focus::Preview {
                Style::default().fg(theme_color)
            } else {
                Style::default()
            });
        let inner = detail_block.inner(main_chunks[1]);
        let text = app.task_details_text();
        let max_scroll = wrapped_line_count(&text, inner.width)
            .saturating_sub(inner.height as usize) as u16;
        self.last_max_scroll = max_scroll;
        self.last_page = inner.height.saturating_sub(1).max(1);
        app.task_details_scroll = app.task_details_scroll.min(max_scroll);
        f.render_widget(
            Paragraph::new(text)
                .block(detail_block)
                .wrap(Wrap { trim: false })
                .scroll((app.task_details_scroll, 0)),
            main_chunks[1],
        );
    }

    async fn handle_event(&mut self, event: &Event, app: &mut App) -> Result<Message> {
        if app.view_mode != ViewMode::Tasks {
            return Ok(Message::Consume);
        }
        match event {
            Event::Key(key) => {
                if app.is_detail_pane_focused() {
                    return Ok(self.handle_detail_key(key, app));
                }
                self.handle_list_key(key, app).await
            }
            Event::Mouse(mouse) => {
                let (x, y) = (mouse.column, mouse.row);
                let list_rect = app.ui_layout.list;
                let detail_rect = app.ui_layout.detail;
                let total = app.task_manager.tasks().len();
                match mouse.kind {
                    MouseEventKind::Down(MouseButton::Left) => {
                        if rect_contains(list_rect, x, y) {
                            if let Some(row) = list_row_at(
                                list_rect,
                                app.list_state.offset(),
                                total,
                                false,
                                y,
                            ) {
                                app.focus = Focus::Explorer;
                                app.select_task_row(row);
                                let now = Instant::now();
                                let double = self
                                    .last_click
                                    .as_ref()
                                    .map(|(t, lx, ly, lrow)| {
                                        *lrow == row
                                            && *lx == x
                                            && *ly == y
                                            && now.duration_since(*t) <= Duration::from_millis(500)
                                    })
                                    .unwrap_or(false);
                                if double {
                                    self.last_click = None;
                                    app.open_task_at(row).await;
                                } else {
                                    self.last_click = Some((now, x, y, row));
                                }
                            }
                        } else if rect_contains(detail_rect, x, y) {
                            app.focus_detail_pane();
                        }
                        return Ok(Message::Consume);
                    }
                    MouseEventKind::ScrollUp | MouseEventKind::ScrollDown => {
                        let up = matches!(mouse.kind, MouseEventKind::ScrollUp);
                        if rect_contains(list_rect, x, y) {
                            let delta = if up { -LIST_WHEEL_STEP } else { LIST_WHEEL_STEP };
                            app.move_list_selection(delta);
                        } else if rect_contains(detail_rect, x, y) {
                            self.scroll_details(app, if up { -3 } else { 3 });
                        }
                        return Ok(Message::Consume);
                    }
                    _ => return Ok(Message::Consume),
                }
            }
            _ => Ok(Message::Consume),
        }
    }
}
