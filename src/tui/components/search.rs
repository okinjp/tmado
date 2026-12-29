use crate::tui::app::{App, Focus, ViewMode};
use crate::tui::components::preview::render_preview_pane;
use crate::tui::components::{Component, Message};
use crate::tui::marquee::{render_scrolling_text, MarqueeConfig};
use crate::tui::ui::{
    list_row_at, rect_contains, truncate_end_width, DoubleClickTracker, LIST_WHEEL_STEP,
};
use anyhow::Result;
use crossterm::event::{Event, KeyCode, KeyModifiers, MouseButton, MouseEventKind};
use ratatui::{
    layout::{Constraint, Direction, Layout, Rect},
    style::{Color, Style},
    widgets::{Block, Borders, List, ListItem, Paragraph, Wrap},
    Frame,
};
use std::time::Instant;
use unicode_width::UnicodeWidthStr;
pub struct SearchComponent {
    last_click: DoubleClickTracker,
}

impl SearchComponent {
    pub fn new() -> Self {
        Self {
            last_click: DoubleClickTracker::new(),
        }
    }
}

impl Component for SearchComponent {
    fn draw(&mut self, f: &mut Frame, area: Rect, app: &mut App) {
        if app.view_mode != ViewMode::Search {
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
        app.ui_layout.paths = None;

        let list_block = Block::default()
            .title(" Search Results ")
            .borders(Borders::ALL)
            .border_style(if app.is_list_pane_focused() {
                Style::default().fg(theme_color)
            } else {
                Style::default()
            });

        if app.search_results.is_empty() {
            let inner = list_block.inner(main_chunks[0]);
            f.render_widget(list_block, main_chunks[0]);
            f.render_widget(
                Paragraph::new(
                    " No matches.\n\n Press s in Explorer to start a search,\n or Esc to go back.",
                )
                .wrap(Wrap { trim: false }),
                inner,
            );
        } else {
            let now = Instant::now();
            let marquee_config = MarqueeConfig::from_ui(&app.config.ui);
            let viewport = main_chunks[0].width.saturating_sub(2) as usize;
            let selected = app.list_state.selected().unwrap_or(0);
            let items: Vec<ListItem> = app
                .search_results
                .iter()
                .enumerate()
                .map(|(index, path)| {
                    let text = path.display().to_string();
                    let rendered = if index == selected {
                        let key = format!("search:{}:{}", text, viewport);
                        render_scrolling_text(
                            &mut app.search_result_marquee,
                            now,
                            &marquee_config,
                            key,
                            &text,
                            text.width(),
                            viewport,
                            truncate_end_width,
                        )
                    } else {
                        truncate_end_width(&text, viewport)
                    };
                    ListItem::new(rendered)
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

        let focused = matches!(app.focus, Focus::Preview | Focus::Terminal);
        render_preview_pane(f, main_chunks[1], app, focused);
    }

    async fn handle_event(&mut self, event: &Event, app: &mut App) -> Result<Message> {
        match event {
            Event::Key(key) => match key.code {
                KeyCode::Up => {
                    let delta = if key.modifiers.contains(KeyModifiers::SHIFT) {
                        -10
                    } else {
                        -1
                    };
                    if app.move_selection(delta) {
                        let _ = app.update_preview().await;
                    }
                    return Ok(Message::Consume);
                }
                KeyCode::Down => {
                    let delta = if key.modifiers.contains(KeyModifiers::SHIFT) {
                        10
                    } else {
                        1
                    };
                    if app.move_selection(delta) {
                        let _ = app.update_preview().await;
                    }
                    return Ok(Message::Consume);
                }
                KeyCode::PageUp => {
                    if app.move_selection(-25) {
                        let _ = app.update_preview().await;
                    }
                    return Ok(Message::Consume);
                }
                KeyCode::PageDown => {
                    if app.move_selection(25) {
                        let _ = app.update_preview().await;
                    }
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
                    let selected = app.list_state.selected().unwrap_or(0);
                    if let Some(path) = app.search_results.get(selected).cloned() {
                        app.open_file_info_for_path(path);
                    }
                    return Ok(Message::Consume);
                }
                KeyCode::Char('e') => {
                    let selected = app.list_state.selected().unwrap_or(0);
                    if let Some(path) = app.search_results.get(selected).cloned() {
                        if let Err(e) = app.open_in_editor_for_path(&path) {
                            return Ok(Message::Error(e.to_string()));
                        }
                    }
                    return Ok(Message::Consume);
                }
                KeyCode::Enter | KeyCode::Right => {
                    let selected = app.list_state.selected().unwrap_or(0);
                    if let Some(path) = app.search_results.get(selected).cloned() {
                        if let Err(e) = app.open_search_result_location(path).await {
                            return Ok(Message::Error(e.to_string()));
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
                let list_rect = app.ui_layout.list;
                let detail_rect = app.ui_layout.detail;
                let total = app.search_results.len();
                match mouse.kind {
                    MouseEventKind::Down(MouseButton::Left) => {
                        if rect_contains(list_rect, x, y) {
                            if let Some(row) =
                                list_row_at(list_rect, app.list_state.offset(), total, false, y)
                            {
                                let old_selected = app.list_state.selected();
                                app.focus = Focus::Explorer;
                                app.list_state.select(Some(row));
                                if old_selected != Some(row) {
                                    let _ = app.update_preview().await;
                                }
                                if self.last_click.is_double_click(x, y, row) {
                                    if let Some(path) = app.search_results.get(row).cloned() {
                                        if let Err(e) = app.open_search_result_location(path).await
                                        {
                                            return Ok(Message::Error(e.to_string()));
                                        }
                                    }
                                }
                            }
                        } else if rect_contains(detail_rect, x, y) {
                            if app.current_preview_path().is_some() {
                                app.handle_preview_pane_left_click(*mouse)?;
                            } else {
                                app.focus_detail_pane();
                            }
                        }
                        return Ok(Message::Consume);
                    }
                    MouseEventKind::ScrollUp | MouseEventKind::ScrollDown => {
                        let up = matches!(mouse.kind, MouseEventKind::ScrollUp);
                        if rect_contains(list_rect, x, y) {
                            let delta = if up {
                                -LIST_WHEEL_STEP
                            } else {
                                LIST_WHEEL_STEP
                            };
                            if app.move_list_selection(delta) {
                                let _ = app.update_preview().await;
                            }
                        } else if rect_contains(detail_rect, x, y) {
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
