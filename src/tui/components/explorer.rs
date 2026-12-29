use crate::tui::app::{App, Focus, InputMode, SortBy, SortDirection, ViewMode};
use crate::tui::components::{Component, Message};
use crate::tui::marquee::MarqueeConfig;
use crate::tui::ui::truncate_end_width;
use crate::tui::utils::format_size;
use anyhow::Result;
use crossterm::event::{Event, KeyCode, KeyModifiers};
use ratatui::{
    layout::{Constraint, Direction, Layout, Rect},
    style::{Color, Modifier, Style},
    widgets::{Block, Borders, Cell, Row, Table, TableState},
    Frame,
};
use std::time::Instant;
use unicode_width::UnicodeWidthStr;

struct ExplorerRow {
    path: std::path::PathBuf,
    prefix: String,
    name: String,
    size: String,
    date: String,
}

pub struct ExplorerComponent {
    cached_rows: Vec<ExplorerRow>,
    cache_key: Option<(u64, bool, bool)>,
}

impl ExplorerComponent {
    pub fn new() -> Self {
        Self {
            cached_rows: Vec::new(),
            cache_key: None,
        }
    }

    fn refresh_rows_cache(&mut self, app: &App) {
        let key = (
            app.explorer_revision,
            app.config.show_dotdot,
            app.config.show_current,
        );
        if self.cache_key == Some(key) {
            return;
        }
        self.cached_rows = app
            .entries
            .iter()
            .map(|e| {
                let name = if app.config.show_dotdot
                    && app
                        .current_dir
                        .parent()
                        .map(|p| p == e.path)
                        .unwrap_or(false)
                {
                    "..".to_string()
                } else if app.config.show_current && e.path == app.current_dir {
                    ".".to_string()
                } else {
                    e.display_name.clone().unwrap_or_else(|| {
                        e.path
                            .file_name()
                            .unwrap_or_default()
                            .to_string_lossy()
                            .to_string()
                    })
                };
                let icon = if e.is_dir { "📁" } else { "📄" };
                let mark = if app.selected_paths.contains(&e.path) {
                    "[x] "
                } else {
                    ""
                };
                let size = if e.is_dir {
                    "-".to_string()
                } else {
                    format_size(e.size)
                };
                let date = e
                    .modified
                    .map(|m| m.format("%Y-%m-%d %H:%M").to_string())
                    .unwrap_or_default();
                ExplorerRow {
                    path: e.path.clone(),
                    prefix: format!("{} {}", icon, mark),
                    name,
                    size,
                    date,
                }
            })
            .collect();
        self.cache_key = Some(key);
    }
}

impl Component for ExplorerComponent {
    fn draw(&mut self, f: &mut Frame, area: Rect, app: &mut App) {
        if app.view_mode != ViewMode::Explorer {
            return;
        }

        let theme_color = match app.config.theme_color.to_lowercase().as_str() {
            "blue" => Color::Blue,
            "green" => Color::Green,
            "cyan" => Color::Cyan,
            _ => Color::Yellow,
        };

        self.refresh_rows_cache(app);
        app.ui_layout.list = area;
        let header_rect = Rect::new(
            area.x.saturating_add(1),
            area.y.saturating_add(1),
            area.width.saturating_sub(2),
            1,
        );
        let header_cols = Layout::default()
            .direction(Direction::Horizontal)
            .constraints([
                Constraint::Percentage(55),
                Constraint::Percentage(15),
                Constraint::Percentage(30),
            ])
            .split(header_rect);
        if header_cols.len() == 3 {
            app.ui_layout.explorer_header_columns =
                [header_cols[0], header_cols[1], header_cols[2]];
        }
        let total = self.cached_rows.len();
        // Borders (2 rows) + table header (1 row).
        let visible_height = area.height.saturating_sub(3) as usize;
        let selected = app.table_state.selected().unwrap_or(0);
        let mut offset = app.table_state.offset().min(total);
        if visible_height > 0 {
            if selected < offset {
                offset = selected;
            } else if selected >= offset.saturating_add(visible_height) {
                offset = selected.saturating_add(1).saturating_sub(visible_height);
            }
            offset = offset.min(total.saturating_sub(visible_height));
        }
        let end = offset.saturating_add(visible_height).min(total);
        let name_col_width = if header_cols.len() == 3 {
            header_cols[0].width as usize
        } else {
            ((area.width as usize * 55) / 100).saturating_sub(2)
        };
        let marquee_config = MarqueeConfig::from_ui(&app.config.ui);
        let now = Instant::now();
        let mut rows: Vec<Row> = Vec::new();
        for (local_idx, row_data) in self.cached_rows[offset.min(total)..end].iter().enumerate() {
            let row_idx = offset + local_idx;
            let is_selected = row_idx == selected;
            let name_cell = if is_selected {
                let prefix_width = row_data.prefix.width();
                let viewport = name_col_width.saturating_sub(prefix_width);
                let name_width = row_data.name.width();
                let key = format!(
                    "explorer:{}:{}:{}:{}",
                    row_data.path.display(),
                    row_data.prefix,
                    name_col_width,
                    viewport
                );
                app.explorer_marquee
                    .sync(now, &marquee_config, key, name_width, viewport);
                app.explorer_marquee.advance(now, &marquee_config);
                if viewport == 0 {
                    truncate_end_width(
                        &format!("{}{}", row_data.prefix, row_data.name),
                        name_col_width,
                    )
                } else if name_width <= viewport {
                    format!("{}{}", row_data.prefix, row_data.name)
                } else if marquee_config.enabled {
                    format!(
                        "{}{}",
                        row_data.prefix,
                        app.explorer_marquee.visible(&row_data.name)
                    )
                } else {
                    format!(
                        "{}{}",
                        row_data.prefix,
                        truncate_end_width(&row_data.name, viewport)
                    )
                }
            } else {
                truncate_end_width(
                    &format!("{}{}", row_data.prefix, row_data.name),
                    name_col_width,
                )
            };
            rows.push(Row::new(vec![
                Cell::from(name_cell),
                Cell::from(row_data.size.as_str()),
                Cell::from(row_data.date.as_str()),
            ]));
        }

        let pending_status =
            app.pending_directory_load
                .as_ref()
                .map(|pending| match pending.mode {
                    crate::tui::app::DirectoryLoadMode::Refresh => "Refreshing...",
                    crate::tui::app::DirectoryLoadMode::Navigate => "Loading...",
                });
        let title = match (app.show_hidden, pending_status) {
            (true, Some(status)) => format!(" Files [Hidden] [{}] ", status),
            (true, None) => " Files [Hidden] ".to_string(),
            (false, Some(status)) => format!(" Files [{}] ", status),
            (false, None) => " Files ".to_string(),
        };
        let block = Block::default()
            .title(title)
            .borders(Borders::ALL)
            .border_style(if app.focus == Focus::Explorer {
                Style::default().fg(theme_color)
            } else {
                Style::default()
            });

        let marker = |by: SortBy| -> &'static str {
            if app.sort_by == by {
                match app.sort_direction {
                    SortDirection::Ascending => " ▲",
                    SortDirection::Descending => " ▼",
                }
            } else {
                ""
            }
        };
        let header = Row::new(vec![
            format!("Name{}", marker(SortBy::Name)),
            format!("Size{}", marker(SortBy::Size)),
            format!("Modified{}", marker(SortBy::Date)),
        ])
        .style(Style::default().add_modifier(Modifier::BOLD));
        let table = Table::new(
            rows,
            [
                Constraint::Percentage(55),
                Constraint::Percentage(15),
                Constraint::Percentage(30),
            ],
        )
        .header(header)
        .row_highlight_style(Style::default().bg(Color::Blue).fg(Color::White))
        .block(block);

        *app.table_state.offset_mut() = offset;
        let mut render_state = TableState::default();
        render_state.select(if end > offset && selected >= offset {
            Some(selected.saturating_sub(offset).min(end - offset - 1))
        } else {
            None
        });
        f.render_stateful_widget(table, area, &mut render_state);
    }

    async fn handle_event(&mut self, event: &Event, app: &mut App) -> Result<Message> {
        match event {
            Event::Key(key) => match key.code {
                KeyCode::Down => {
                    if key.modifiers == KeyModifiers::SHIFT {
                        app.move_selection(10);
                    } else {
                        app.move_selection(1);
                    }
                    let _ = app.update_preview().await;
                    return Ok(Message::Consume);
                }
                KeyCode::Up => {
                    if key.modifiers == KeyModifiers::SHIFT {
                        app.move_selection(-10);
                    } else {
                        app.move_selection(-1);
                    }
                    let _ = app.update_preview().await;
                    return Ok(Message::Consume);
                }
                KeyCode::PageUp => {
                    app.move_selection(-25);
                    let _ = app.update_preview().await;
                    return Ok(Message::Consume);
                }
                KeyCode::PageDown => {
                    app.move_selection(25);
                    let _ = app.update_preview().await;
                    return Ok(Message::Consume);
                }

                KeyCode::Left | KeyCode::Backspace => {
                    if let Err(e) = app.go_to_parent().await {
                        return Ok(Message::Error(e.to_string()));
                    }
                    return Ok(Message::Consume);
                }
                KeyCode::Right | KeyCode::Enter => {
                    if let Err(e) = app.activate_selected_entry().await {
                        return Ok(Message::Error(e.to_string()));
                    }
                    return Ok(Message::Consume);
                }

                KeyCode::Char('h') | KeyCode::Char('?') => {
                    app.toggle_guide_overlay();
                    return Ok(Message::Consume);
                }
                KeyCode::Char('i') => {
                    let selected = app.table_state.selected().unwrap_or(0);
                    if let Some(entry) = app.entries.get(selected).cloned() {
                        app.open_file_info_for_path(entry.path);
                    }
                    return Ok(Message::Consume);
                }

                KeyCode::Char('n') => {
                    app.set_sort(SortBy::Name);
                    return Ok(Message::Consume);
                }
                KeyCode::Char('z') => {
                    app.set_sort(SortBy::Size);
                    return Ok(Message::Consume);
                }
                KeyCode::Char('D') => {
                    app.set_sort(SortBy::Date);
                    return Ok(Message::Consume);
                }

                KeyCode::Char('.') => {
                    if let Err(e) = app.toggle_hidden_files().await {
                        return Ok(Message::Error(e.to_string()));
                    }
                    return Ok(Message::Consume);
                }
                KeyCode::Char(' ') => {
                    app.toggle_mark();
                    let _ = app.update_preview().await;
                    return Ok(Message::Consume);
                }

                KeyCode::Char('/') => {
                    app.notify_clear();
                    app.input_mode = InputMode::Filter;
                    app.filter_original = Some(app.name_filter.clone());
                    app.input_value = app.name_filter.clone();
                    return Ok(Message::Consume);
                }
                KeyCode::Char('a') => {
                    app.open_action_menu_for_selected_row().await;
                    return Ok(Message::Consume);
                }
                KeyCode::Char('s') => {
                    app.notify_clear();
                    app.input_mode = InputMode::Search;
                    app.input_value.clear();
                    return Ok(Message::Consume);
                }
                KeyCode::Char('g') => {
                    app.start_path_input();
                    return Ok(Message::Consume);
                }
                KeyCode::Char('t') => {
                    app.navigate_to_tasks().await;
                    return Ok(Message::Consume);
                }
                KeyCode::Char('d') => {
                    app.notify_clear();
                    if let Err(e) = app.run_duplicate_search().await {
                        return Ok(Message::Error(format!("Search failed: {}", e)));
                    }
                    return Ok(Message::Consume);
                }
                KeyCode::Char('r') => {
                    app.jump_to_last_result().await;
                    return Ok(Message::Consume);
                }
                KeyCode::Char('e') => {
                    if let Err(e) = app.open_in_editor() {
                        return Ok(Message::Error(e.to_string()));
                    }
                    return Ok(Message::Consume);
                }
                KeyCode::Char('q') => {
                    if app.request_quit() {
                        return Ok(Message::Quit);
                    }
                    return Ok(Message::Consume);
                }
                KeyCode::Esc => {
                    if !app.name_filter.is_empty() {
                        app.clear_name_filter();
                        app.input_value.clear();
                        let _ = app.update_preview().await;
                        return Ok(Message::Consume);
                    }
                    if app.cancel_activity() {
                        return Ok(Message::Consume);
                    }
                    app.notify_clear();
                    let _ = app.navigate_back().await;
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

                _ => {}
            },
            Event::Mouse(mouse) => {
                // We can reuse the logic from App::handle_mouse_event or move it here.
                // For now, let's call the existing app method but eventually move it.
                if let Err(e) = app.handle_mouse_event(*mouse).await {
                    return Ok(Message::Error(e.to_string()));
                }
                return Ok(Message::Consume);
            }
            _ => {}
        }
        Ok(Message::None)
    }
}
