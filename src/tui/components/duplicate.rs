use crate::tui::app::{App, Focus, ViewMode};
use crate::tui::components::preview::render_preview_pane;
use crate::tui::components::{Component, Message};
use crate::tui::ui::{list_row_at, rect_contains};
use anyhow::Result;
use crossterm::event::{Event, KeyCode, MouseButton, MouseEventKind};
use ratatui::{
    layout::{Constraint, Direction, Layout, Rect},
    style::{Color, Style},
    widgets::{Block, Borders, List, ListItem},
    Frame,
};

pub struct DuplicateComponent;

impl DuplicateComponent {
    pub fn new() -> Self {
        Self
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
            .map(|(h, p)| ListItem::new(format!("Hash: {} ({} files)", &h[..8], p.len())))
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
        let paths: Vec<ListItem> = app
            .duplicates
            .get(group_idx)
            .map(|(_, ps)| {
                ps.iter()
                    .map(|p| {
                        let mark = if app.marked_paths.contains(p) {
                            "[x] "
                        } else {
                            "[ ] "
                        };
                        ListItem::new(format!("{}{}", mark, p.display()))
                    })
                    .collect()
            })
            .unwrap_or_default();

        f.render_stateful_widget(
            List::new(paths)
                .highlight_style(Style::default().bg(Color::Blue).fg(Color::White))
                .block(
                    Block::default()
                        .title(" Paths ")
                        .borders(Borders::ALL)
                        .border_style(if app.focus == Focus::DuplicatePaths {
                            Style::default().fg(theme_color)
                        } else {
                            Style::default()
                        }),
                ),
            paths_area,
            &mut app.path_list_state,
        );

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
                    let _ = app.mark_smart(true).await;
                    return Ok(Message::Consume);
                }
                KeyCode::Char('O') => {
                    let _ = app.mark_smart(false).await;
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
                        if let Some(path) = app.current_preview_path() {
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
                                app.list_state.select(Some(row));
                                app.path_list_state.select(Some(0));
                                app.focus = Focus::DuplicateGroups;
                                let _ = app.update_preview().await;
                            }
                        } else if rect_contains(paths_rect, x, y) {
                            if let Some(row) = list_row_at(
                                paths_rect,
                                app.path_list_state.offset(),
                                paths_len,
                                false,
                                y,
                            ) {
                                app.path_list_state.select(Some(row));
                                app.focus = Focus::DuplicatePaths;
                                let marker_end = paths_rect.x.saturating_add(1).saturating_add(4);
                                if x >= paths_rect.x.saturating_add(1) && x < marker_end {
                                    if let Some((_, paths)) = app.duplicates.get(group_idx) {
                                        if let Some(path) = paths.get(row).cloned() {
                                            if app.marked_paths.contains(&path) {
                                                app.marked_paths.remove(&path);
                                            } else {
                                                app.marked_paths.insert(path);
                                            }
                                        }
                                    }
                                }
                                let _ = app.update_preview().await;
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
                        if rect_contains(groups_rect, x, y) {
                            app.focus = Focus::DuplicateGroups;
                            let delta = if up {
                                -crate::tui::ui::LIST_WHEEL_STEP
                            } else {
                                crate::tui::ui::LIST_WHEEL_STEP
                            };
                            if app.move_selection(delta) {
                                app.path_list_state.select(Some(0));
                                let _ = app.update_preview().await;
                            }
                        } else if rect_contains(paths_rect, x, y) {
                            let group_idx = app.list_state.selected().unwrap_or(0);
                            let paths_len = app
                                .duplicates
                                .get(group_idx)
                                .map(|(_, p)| p.len())
                                .unwrap_or(0);
                            let current = app.path_list_state.selected().unwrap_or(0);
                            if paths_len > 0 {
                                let mut delta = if up {
                                    -crate::tui::ui::LIST_WHEEL_STEP
                                } else {
                                    crate::tui::ui::LIST_WHEEL_STEP
                                };
                                if app.config.reverse_scroll {
                                    delta = -delta;
                                }
                                let next = if delta > 0 {
                                    current.saturating_add(delta as usize).min(paths_len - 1)
                                } else {
                                    current.saturating_sub(delta.unsigned_abs() as usize)
                                };
                                if next != current {
                                    app.path_list_state.select(Some(next));
                                    app.focus = Focus::DuplicatePaths;
                                    let _ = app.update_preview().await;
                                }
                            }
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
