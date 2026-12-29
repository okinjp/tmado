use crate::core::duplicate::SmartMarkCriterion;
use crate::tui::app::{App, Focus, ViewMode};
use crate::tui::components::preview::render_preview_pane;
use crate::tui::components::{Component, Message};
use crate::tui::marquee::{render_scrolling_text, MarqueeConfig};
use crate::tui::ui::{
    list_content_row_at, list_row_at, rect_contains, truncate_end_width, truncate_middle_width,
    DoubleClickTracker, LIST_WHEEL_STEP,
};
use crate::tui::utils::common_parent_prefix;
use anyhow::Result;
use crossterm::event::{Event, KeyCode, MouseButton, MouseEventKind};
use ratatui::{
    layout::{Constraint, Direction, Layout, Rect},
    style::{Color, Style},
    widgets::{Block, Borders, List, ListItem, Paragraph},
    Frame,
};
use std::path::PathBuf;
use std::time::Instant;
use unicode_width::UnicodeWidthStr;

struct DuplicatePathDisplay {
    prefix: Option<String>,
    rows: Vec<String>,
}

impl DuplicatePathDisplay {
    fn from_paths(paths: &[PathBuf]) -> Self {
        let prefix_path = if paths.len() >= 2 {
            common_parent_prefix(paths)
        } else {
            None
        };
        let prefix = prefix_path.as_ref().map(|path| path.display().to_string());
        let rows = paths
            .iter()
            .map(|path| {
                if let Some(prefix_path) = &prefix_path {
                    if let Ok(relative) = path.strip_prefix(prefix_path) {
                        if !relative.as_os_str().is_empty() {
                            return relative.display().to_string();
                        }
                    }
                }
                path.display().to_string()
            })
            .collect();
        Self { prefix, rows }
    }
}

pub struct DuplicateComponent {
    double_click: DoubleClickTracker,
}

impl DuplicateComponent {
    pub fn new() -> Self {
        Self {
            double_click: DoubleClickTracker::new(),
        }
    }

    fn open_selected_path<'a>(&self, app: &'a App) -> Option<PathBuf> {
        let _ = self;
        app.current_preview_path()
    }
}

impl Component for DuplicateComponent {
    fn draw(&mut self, f: &mut Frame, area: Rect, app: &mut App) {
        if app.view_mode != ViewMode::Duplicates {
            return;
        }

        let theme_color = match app.config.theme_color.to_lowercase().as_str() {
            "blue" => Color::Blue,
            "green" => Color::Green,
            "cyan" => Color::Cyan,
            _ => Color::Yellow,
        };

        // Split the provided area (usually the main horizontal chunk 0)
        let main_chunks = Layout::default()
            .direction(Direction::Horizontal)
            .constraints([Constraint::Percentage(40), Constraint::Percentage(60)])
            .split(area);
        app.ui_layout.content = area;
        app.ui_layout.list = main_chunks[0];
        app.ui_layout.detail = main_chunks[1];

        let groups: Vec<ListItem> = app
            .duplicates
            .iter()
            .map(|(h, p)| {
                ListItem::new(format!(
                    "Hash: {} ({} files)",
                    &h[..h.len().min(8)],
                    p.len()
                ))
            })
            .collect();

        f.render_stateful_widget(
            List::new(groups)
                .highlight_style(Style::default().bg(Color::Blue).fg(Color::White))
                .block(
                    Block::default()
                        .title(" Groups ")
                        .borders(Borders::ALL)
                        .border_style(if app.focus == Focus::DuplicateGroups {
                            Style::default().fg(theme_color)
                        } else {
                            Style::default()
                        }),
                ),
            main_chunks[0],
            &mut app.list_state,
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
        app.ui_layout.paths = Some(paths_area);
        app.ui_layout.preview = preview_area;

        let group_idx = app.list_state.selected().unwrap_or(0);
        let selected_paths: Vec<PathBuf> = app
            .duplicates
            .get(group_idx)
            .map(|(_, paths)| paths.clone())
            .unwrap_or_default();
        let display = DuplicatePathDisplay::from_paths(&selected_paths);
        let paths_block = Block::default()
            .title(" Paths ")
            .borders(Borders::ALL)
            .border_style(if app.focus == Focus::DuplicatePaths {
                Style::default().fg(theme_color)
            } else {
                Style::default()
            });
        let paths_inner = paths_block.inner(paths_area);
        f.render_widget(paths_block, paths_area);

        let now = Instant::now();
        let marquee_config = MarqueeConfig::from_ui(&app.config.ui);
        let (header_rect, list_rect) = if let Some(prefix) =
            display.prefix.as_deref().filter(|_| paths_inner.height > 0)
        {
            let header_rect = Rect::new(paths_inner.x, paths_inner.y, paths_inner.width, 1);
            let list_rect = Rect::new(
                paths_inner.x,
                paths_inner.y.saturating_add(1),
                paths_inner.width,
                paths_inner.height.saturating_sub(1),
            );
            let header_text = format!(" Common: {}", prefix);
            let header_width = header_text.width();
            let viewport = header_rect.width as usize;
            let key = format!("duplicates:prefix:{}:{}", group_idx, prefix);
            let rendered = render_scrolling_text(
                &mut app.duplicate_prefix_marquee,
                now,
                &marquee_config,
                key,
                &header_text,
                header_width,
                viewport,
                truncate_middle_width,
            );
            f.render_widget(
                Paragraph::new(rendered).style(Style::default().fg(Color::DarkGray)),
                header_rect,
            );
            (Some(header_rect), list_rect)
        } else {
            app.duplicate_prefix_marquee
                .sync(now, &marquee_config, "duplicates:prefix:none", 0, 0);
            (None, paths_inner)
        };
        app.ui_layout.duplicate_paths_header = header_rect;
        app.ui_layout.duplicate_paths_list = Some(list_rect);

        let marker_width = 4usize;
        let list_width = list_rect.width as usize;
        let viewport = list_width.saturating_sub(marker_width);
        let selected_path_idx = app.path_list_state.selected().unwrap_or(0);
        let items: Vec<ListItem> = selected_paths
            .iter()
            .enumerate()
            .map(|(idx, path)| {
                let mark = if app.marked_paths.contains(path) {
                    "[x] "
                } else {
                    "[ ] "
                };
                let row_text = display
                    .rows
                    .get(idx)
                    .map(String::as_str)
                    .unwrap_or_default();
                let rendered = if idx == selected_path_idx {
                    let key = format!(
                        "duplicates:path:{}:{}:{}",
                        group_idx,
                        path.display(),
                        viewport
                    );
                    render_scrolling_text(
                        &mut app.duplicate_path_marquee,
                        now,
                        &marquee_config,
                        key,
                        row_text,
                        row_text.width(),
                        viewport,
                        truncate_end_width,
                    )
                } else {
                    truncate_end_width(row_text, viewport)
                };
                ListItem::new(format!("{}{}", mark, rendered))
            })
            .collect();

        if list_rect.width > 0 && list_rect.height > 0 {
            f.render_stateful_widget(
                List::new(items).highlight_style(Style::default().bg(Color::Blue).fg(Color::White)),
                list_rect,
                &mut app.path_list_state,
            );
        }

        if let Some(p_area) = preview_area {
            render_preview_pane(f, p_area, app, app.focus == Focus::Preview);
        }
    }

    async fn handle_event(&mut self, event: &Event, app: &mut App) -> Result<Message> {
        match event {
            Event::Key(key) => match key.code {
                KeyCode::Up => {
                    app.move_selection(-1);
                    let _ = app.update_preview().await;
                    return Ok(Message::Consume);
                }
                KeyCode::Down => {
                    app.move_selection(1);
                    let _ = app.update_preview().await;
                    return Ok(Message::Consume);
                }
                KeyCode::Char('h') | KeyCode::Char('?') => {
                    app.toggle_guide_overlay();
                    return Ok(Message::Consume);
                }
                KeyCode::Char('t') => {
                    app.navigate_to_tasks().await;
                    return Ok(Message::Consume);
                }
                KeyCode::Char('i') => {
                    if let Some(path) = app.current_preview_path() {
                        app.open_file_info_for_path(path);
                    }
                    return Ok(Message::Consume);
                }
                KeyCode::Char(' ') => {
                    app.toggle_mark();
                    let _ = app.update_preview().await;
                    return Ok(Message::Consume);
                }
                KeyCode::Char('A') => {
                    app.mark_all_in_group();
                    return Ok(Message::Consume);
                }
                KeyCode::Char('I') => {
                    app.invert_marks_in_group();
                    return Ok(Message::Consume);
                }
                KeyCode::Char('N') => {
                    let _ = app.mark_smart(SmartMarkCriterion::KeepNewest).await;
                    return Ok(Message::Consume);
                }
                KeyCode::Char('O') => {
                    let _ = app.mark_smart(SmartMarkCriterion::KeepOldest).await;
                    return Ok(Message::Consume);
                }
                KeyCode::Char('L') => {
                    let _ = app.mark_smart(SmartMarkCriterion::KeepLongestPath).await;
                    return Ok(Message::Consume);
                }
                KeyCode::Char('S') => {
                    let _ = app.mark_smart(SmartMarkCriterion::KeepShortestPath).await;
                    return Ok(Message::Consume);
                }
                KeyCode::Char('x') => {
                    if !app.marked_paths.is_empty() {
                        let _ = app.delete_marked().await;
                    }
                    return Ok(Message::Consume);
                }
                KeyCode::Enter | KeyCode::Right => {
                    if app.focus == Focus::DuplicatePaths {
                        if let Some(path) = self.open_selected_path(app) {
                            if let Err(e) = app.open_path_location(path).await {
                                return Ok(Message::Error(e.to_string()));
                            }
                        }
                    }
                    return Ok(Message::Consume);
                }
                KeyCode::Tab => {
                    let was_preview = app.focus == Focus::Preview;
                    app.toggle_focus();
                    if !was_preview && app.focus == Focus::Preview {
                        app.activate_external_preview_on_focus();
                    }
                    return Ok(Message::Consume);
                }
                KeyCode::Esc => {
                    app.notify_clear();
                    app.slideshow_active = false;
                    let _ = app.navigate_back().await;
                    return Ok(Message::Consume);
                }
                _ => {}
            },
            Event::Mouse(mouse) => {
                let (x, y) = (mouse.column, mouse.row);
                let groups_rect = app.ui_layout.list;
                let paths_rect = app.ui_layout.paths.unwrap_or_default();
                let paths_header = app.ui_layout.duplicate_paths_header.unwrap_or_default();
                let paths_list = app.ui_layout.duplicate_paths_list.unwrap_or_default();
                let preview_rect = app.ui_layout.preview.unwrap_or_default();
                let group_idx = app.list_state.selected().unwrap_or(0);
                let paths_len = app
                    .duplicates
                    .get(group_idx)
                    .map(|(_, p)| p.len())
                    .unwrap_or(0);
                match mouse.kind {
                    MouseEventKind::Down(MouseButton::Left) => {
                        if rect_contains(groups_rect, x, y) {
                            if let Some(row) = list_row_at(
                                groups_rect,
                                app.list_state.offset(),
                                app.duplicates.len(),
                                false,
                                y,
                            ) {
                                let old_group = app.list_state.selected();
                                let old_path = app.path_list_state.selected();
                                app.list_state.select(Some(row));
                                app.path_list_state.select(Some(0));
                                app.focus = Focus::DuplicateGroups;
                                self.double_click.clear();
                                if old_group != Some(row) || old_path != Some(0) {
                                    let _ = app.update_preview().await;
                                }
                            }
                        } else if rect_contains(paths_header, x, y) {
                            // Consume clicks on the common-prefix header without
                            // changing selection or focus.
                        } else if rect_contains(paths_list, x, y) {
                            if let Some(row) = list_content_row_at(
                                paths_list,
                                app.path_list_state.offset(),
                                paths_len,
                                y,
                            ) {
                                let old_selected_path = app.current_preview_path();
                                let Some(path) = app
                                    .duplicates
                                    .get(group_idx)
                                    .and_then(|(_, paths)| paths.get(row).cloned())
                                else {
                                    return Ok(Message::Consume);
                                };
                                app.path_list_state.select(Some(row));
                                app.focus = Focus::DuplicatePaths;
                                let marker_end = paths_list.x.saturating_add(4);
                                let in_marker = x >= paths_list.x && x < marker_end;
                                if in_marker {
                                    app.toggle_mark();
                                    self.double_click.clear();
                                    if old_selected_path != app.current_preview_path() {
                                        let _ = app.update_preview().await;
                                    }
                                } else if self.double_click.is_double_click(x, y, row) {
                                    if let Err(error) = app.open_path_location(path).await {
                                        return Ok(Message::Error(error.to_string()));
                                    }
                                } else if old_selected_path != Some(path) {
                                    let _ = app.update_preview().await;
                                }
                            }
                        } else if rect_contains(preview_rect, x, y) {
                            if app.current_preview_path().is_some() {
                                app.handle_preview_pane_left_click(*mouse)?;
                            } else {
                                app.focus = Focus::Preview;
                            }
                        }
                        return Ok(Message::Consume);
                    }
                    MouseEventKind::ScrollUp | MouseEventKind::ScrollDown => {
                        let up = matches!(mouse.kind, MouseEventKind::ScrollUp);
                        let delta = if up {
                            -LIST_WHEEL_STEP
                        } else {
                            LIST_WHEEL_STEP
                        };
                        if rect_contains(groups_rect, x, y) {
                            if app.move_duplicate_group_selection(delta) {
                                let _ = app.update_preview().await;
                            }
                            self.double_click.clear();
                        } else if rect_contains(paths_rect, x, y) {
                            if app.move_duplicate_path_selection(delta) {
                                let _ = app.update_preview().await;
                            }
                            self.double_click.clear();
                        } else if rect_contains(preview_rect, x, y) {
                            app.scroll_preview_by(if up { -3 } else { 3 });
                        }
                        return Ok(Message::Consume);
                    }
                    _ => return Ok(Message::Consume),
                }
            }
            _ => {}
        }
        Ok(Message::None)
    }
}
