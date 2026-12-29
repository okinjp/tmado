use crate::core::config::ElevationMode;
use crate::tui::app::{App, Focus, InputMode};
use crate::tui::components::{Component, Message};
use crate::tui::ui::{
    centered_rect_in, clamp_popup_rect, page_step, popup_bounds, popup_title_budget, rect_contains,
    render_popup_close_button, render_scroll_indicator, truncate_end_width, ScrollWindow,
};
use anyhow::Result;
use crossterm::event::{Event, KeyCode, MouseButton, MouseEventKind};
use ratatui::{
    layout::Rect,
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Borders, Clear, List, ListItem},
    Frame,
};
use unicode_width::UnicodeWidthStr;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ContextMenuAction {
    Open,
    Edit,
    FocusPreview,
    Info,
    ToggleMark,
    Refresh,
    KeywordSearch,
    DuplicateSearch,
    DuplicateSearchFolder,
    GoToPath,
    TaskHistory,
    ConfiguredAction(usize),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ContextMenuItem {
    pub group: &'static str,
    pub label: String,
    pub shortcut: Option<String>,
    pub enabled: bool,
    pub disabled_reason: Option<String>,
    pub action: ContextMenuAction,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum MenuRow {
    Header(&'static str),
    Item(usize),
}

pub struct ActionMenuComponent {
    last_area: Option<Rect>,
    last_close_rect: Option<Rect>,
    last_window: Option<ScrollWindow>,
    last_rows: Vec<MenuRow>,
    selectable_rows: Vec<usize>,
    items: Vec<ContextMenuItem>,
}

impl ActionMenuComponent {
    pub fn new() -> Self {
        Self {
            last_area: None,
            last_close_rect: None,
            last_window: None,
            last_rows: Vec::new(),
            selectable_rows: Vec::new(),
            items: Vec::new(),
        }
    }

    pub fn items(&self) -> &[ContextMenuItem] {
        &self.items
    }

    pub fn last_area(&self) -> Option<Rect> {
        self.last_area
    }

    #[cfg(test)]
    pub fn close_rect(&self) -> Option<Rect> {
        self.last_close_rect
    }

    fn display_label(item: &ContextMenuItem) -> String {
        if item.enabled {
            item.label.clone()
        } else if let Some(reason) = &item.disabled_reason {
            format!("{} ({})", item.label, reason)
        } else {
            item.label.clone()
        }
    }

    pub fn build_items(app: &App) -> Vec<ContextMenuItem> {
        let selected = app.table_state.selected().unwrap_or(0);
        let entry = app.entries.get(selected);
        let exists = entry.is_some();
        let is_dir = entry.map(|e| e.is_dir).unwrap_or(true);
        let path = entry.map(|e| e.path.clone());
        let is_current = app.config.show_current
            && path
                .as_ref()
                .map(|p| p == app.current_dir.as_path())
                .unwrap_or(false);
        let shell_openable = app.shell_open_available();
        let is_image = path.as_ref().map(|p| app.is_image_file(p)).unwrap_or(false);
        let is_archive = path
            .as_ref()
            .map(|p| app.is_archive_file(p))
            .unwrap_or(false);
        let image_guard = app.is_image_preview_active();
        let marked = path
            .as_ref()
            .map(|p| app.selected_paths.contains(p))
            .unwrap_or(false);
        let alt_label = app
            .refresh_alt_key
            .as_ref()
            .map(|k| k.label())
            .unwrap_or_default();
        let refresh_shortcut = if alt_label.is_empty() {
            "R".to_string()
        } else {
            format!("R / {}", alt_label)
        };

        let edit_enabled = if is_current {
            shell_openable
        } else {
            exists && !is_dir && !is_archive && !image_guard && !is_image
        };
        let edit_reason = if !exists {
            Some("No selection".to_string())
        } else if is_current {
            if shell_openable {
                None
            } else {
                Some(format!(
                    "Shell is not available on {}",
                    app.backend.kind().label()
                ))
            }
        } else if is_dir {
            Some("Directory cannot be edited".to_string())
        } else if is_archive {
            Some("Archive preview cannot enter Edit".to_string())
        } else if image_guard || is_image {
            Some("image preview".to_string())
        } else {
            None
        };
        let edit_label = if is_current { "Shell" } else { "Edit" };

        let mut items = vec![
            ContextMenuItem {
                group: "File",
                label: "Open".to_string(),
                shortcut: Some("Enter".to_string()),
                enabled: exists,
                disabled_reason: if exists {
                    None
                } else {
                    Some("No selection".to_string())
                },
                action: ContextMenuAction::Open,
            },
            ContextMenuItem {
                group: "File",
                label: edit_label.to_string(),
                shortcut: Some("e".to_string()),
                enabled: edit_enabled,
                disabled_reason: edit_reason,
                action: ContextMenuAction::Edit,
            },
            ContextMenuItem {
                group: "File",
                label: "Preview".to_string(),
                shortcut: Some("Tab".to_string()),
                enabled: exists,
                disabled_reason: if exists {
                    None
                } else {
                    Some("No selection".to_string())
                },
                action: ContextMenuAction::FocusPreview,
            },
            ContextMenuItem {
                group: "File",
                label: "Info".to_string(),
                shortcut: Some("i".to_string()),
                enabled: exists,
                disabled_reason: if exists {
                    None
                } else {
                    Some("No selection".to_string())
                },
                action: ContextMenuAction::Info,
            },
            ContextMenuItem {
                group: "File",
                label: if marked { "Unmark" } else { "Mark" }.to_string(),
                shortcut: Some("Space".to_string()),
                enabled: exists,
                disabled_reason: if exists {
                    None
                } else {
                    Some("No selection".to_string())
                },
                action: ContextMenuAction::ToggleMark,
            },
            ContextMenuItem {
                group: "Tools",
                label: "Refresh".to_string(),
                shortcut: Some(refresh_shortcut),
                enabled: true,
                disabled_reason: None,
                action: ContextMenuAction::Refresh,
            },
            ContextMenuItem {
                group: "Tools",
                label: "Keyword Search".to_string(),
                shortcut: Some("s".to_string()),
                enabled: true,
                disabled_reason: None,
                action: ContextMenuAction::KeywordSearch,
            },
            ContextMenuItem {
                group: "Tools",
                label: "Duplicate Search".to_string(),
                shortcut: Some("d".to_string()),
                enabled: true,
                disabled_reason: None,
                action: ContextMenuAction::DuplicateSearch,
            },
        ];
        if entry.is_some_and(|entry| entry.is_dir) {
            items.push(ContextMenuItem {
                group: "Tools",
                label: "Duplicate Search in Folder".to_string(),
                shortcut: None,
                enabled: true,
                disabled_reason: None,
                action: ContextMenuAction::DuplicateSearchFolder,
            });
        }
        items.extend([
            ContextMenuItem {
                group: "Tools",
                label: "Go to Path".to_string(),
                shortcut: Some("g".to_string()),
                enabled: true,
                disabled_reason: None,
                action: ContextMenuAction::GoToPath,
            },
            ContextMenuItem {
                group: "Tools",
                label: "Task History".to_string(),
                shortcut: Some("t".to_string()),
                enabled: true,
                disabled_reason: None,
                action: ContextMenuAction::TaskHistory,
            },
        ]);
        let elevation_supported = app.backend.capabilities().elevation;
        for (idx, action) in app.config.actions.iter().enumerate() {
            let mut flags = Vec::new();
            match action.elevation {
                ElevationMode::Sudo => flags.push("sudo"),
                ElevationMode::Optional if elevation_supported => flags.push("sudo optional"),
                ElevationMode::Optional | ElevationMode::None => {}
            }
            if action.interactive && !action.is_backend_operation() {
                flags.push("interactive");
            }
            let label = if flags.is_empty() {
                action.name.clone()
            } else {
                format!("{} [{}]", action.name, flags.join(","))
            };
            let disabled_reason = app.action_disabled_reason(action);
            items.push(ContextMenuItem {
                group: "Actions",
                label,
                shortcut: action.shortcut.map(|c| c.to_string()),
                enabled: disabled_reason.is_none(),
                disabled_reason,
                action: ContextMenuAction::ConfiguredAction(idx),
            });
        }
        items
    }

    fn sync_items(&mut self, app: &mut App) {
        self.items = Self::build_items(app);
        self.last_rows.clear();
        self.selectable_rows.clear();
        let mut current_group = "";
        for (idx, item) in self.items.iter().enumerate() {
            if item.group != current_group {
                current_group = item.group;
                self.last_rows.push(MenuRow::Header(current_group));
            }
            let row_idx = self.last_rows.len();
            self.last_rows.push(MenuRow::Item(idx));
            if item.enabled {
                self.selectable_rows.push(row_idx);
            }
        }
        if self.selectable_rows.is_empty() {
            app.action_menu_state.select(None);
        } else {
            let selected = app
                .action_menu_state
                .selected()
                .unwrap_or(0)
                .min(self.selectable_rows.len() - 1);
            app.action_menu_state.select(Some(selected));
        }
    }

    fn move_selection(&mut self, app: &mut App, delta: i32) {
        if self.selectable_rows.is_empty() {
            return;
        }
        let total = self.selectable_rows.len();
        let current = app.action_menu_state.selected().unwrap_or(0) as i32;
        let next = (current + delta).clamp(0, total as i32 - 1) as usize;
        app.action_menu_state.select(Some(next));
    }

    fn selected_item(&self, app: &App) -> Option<ContextMenuItem> {
        let selected = app.action_menu_state.selected()?;
        let row_idx = *self.selectable_rows.get(selected)?;
        let item_idx = match self.last_rows.get(row_idx) {
            Some(MenuRow::Item(idx)) => *idx,
            _ => return None,
        };
        self.items.get(item_idx).cloned()
    }

    async fn execute_configured_action(&mut self, app: &mut App, idx: usize) -> Message {
        let Some(action) = app.config.actions.get(idx).cloned() else {
            return Message::Consume;
        };
        if let Some(reason) = app.action_disabled_reason(&action) {
            return Message::Error(reason);
        }
        let placeholders = action.placeholders();
        let optional_elevation =
            action.elevation == ElevationMode::Optional && app.backend.capabilities().elevation;
        let needs_form = action.confirm || !placeholders.is_empty() || optional_elevation;
        if !needs_form {
            if let Err(e) = app.execute_action_task(&action, &[]) {
                return Message::Error(e.to_string());
            }
        } else {
            app.pending_action = Some(action);
            app.action_placeholders = placeholders;
            app.action_inputs = vec!["".to_string(); app.action_placeholders.len()];
            app.action_focus_idx = 0;
            app.action_elevated_now = false;
            app.input_mode = InputMode::Action;
            app.action_destination_changed();
        }
        Message::Consume
    }

    async fn execute_selected(&mut self, app: &mut App) -> Result<Message> {
        self.sync_items(app);
        let Some(item) = self.selected_item(app) else {
            return Ok(Message::Consume);
        };
        if !item.enabled {
            return Ok(Message::Consume);
        }
        app.action_menu_open = false;
        app.menu_position = None;
        let msg = match item.action {
            ContextMenuAction::Open => match app.activate_selected_entry().await {
                Ok(()) => Message::Consume,
                Err(e) => Message::Error(e.to_string()),
            },
            ContextMenuAction::Edit => match app.open_in_editor() {
                Ok(()) => Message::Consume,
                Err(e) => Message::Error(e.to_string()),
            },
            ContextMenuAction::FocusPreview => {
                let was_preview = app.focus == Focus::Preview;
                if app.focus == Focus::Explorer {
                    app.toggle_focus();
                } else {
                    app.focus = Focus::Preview;
                }
                if !was_preview && app.focus == Focus::Preview {
                    app.activate_external_preview_on_focus();
                }
                Message::Consume
            }
            ContextMenuAction::Info => {
                let selected = app.table_state.selected().unwrap_or(0);
                if let Some(entry) = app.entries.get(selected).cloned() {
                    app.open_file_info_for_path(entry.path);
                }
                Message::Consume
            }
            ContextMenuAction::ToggleMark => {
                app.toggle_mark();
                let _ = app.update_preview().await;
                Message::Consume
            }
            ContextMenuAction::Refresh => match app.refresh_current_view().await {
                Ok(()) => Message::Consume,
                Err(e) => Message::Error(e.to_string()),
            },
            ContextMenuAction::KeywordSearch => {
                app.notify_clear();
                app.input_mode = InputMode::Search;
                app.input_value.clear();
                Message::Consume
            }
            ContextMenuAction::DuplicateSearch => {
                app.notify_clear();
                match app.run_duplicate_search().await {
                    Ok(()) => Message::Consume,
                    Err(e) => Message::Error(format!("Search failed: {}", e)),
                }
            }
            ContextMenuAction::DuplicateSearchFolder => {
                let selected = app.table_state.selected().unwrap_or(0);
                let Some(root) = app.entries.get(selected).map(|entry| entry.path.clone()) else {
                    return Ok(Message::Consume);
                };
                app.notify_clear();
                match app.run_duplicate_search_at(root).await {
                    Ok(()) => Message::Consume,
                    Err(e) => Message::Error(format!("Search failed: {}", e)),
                }
            }
            ContextMenuAction::GoToPath => {
                app.start_path_input();
                Message::Consume
            }
            ContextMenuAction::TaskHistory => {
                app.navigate_to_tasks().await;
                Message::Consume
            }
            ContextMenuAction::ConfiguredAction(idx) => {
                self.execute_configured_action(app, idx).await
            }
        };
        Ok(msg)
    }
}

impl Component for ActionMenuComponent {
    fn draw(&mut self, f: &mut Frame, _area: Rect, app: &mut App) {
        if !app.action_menu_open {
            self.last_area = None;
            self.last_close_rect = None;
            self.last_window = None;
            self.last_rows.clear();
            self.selectable_rows.clear();
            self.items.clear();
            return;
        }
        self.sync_items(app);
        let frame_area = f.area();
        let bounds = popup_bounds(frame_area);
        let content_width_available = bounds.width.saturating_sub(4).max(1) as usize;

        let max_label_width = self
            .items
            .iter()
            .map(|item| Self::display_label(item).width())
            .max()
            .unwrap_or(1);
        let max_shortcut_width = self
            .items
            .iter()
            .filter_map(|item| item.shortcut.as_ref().map(|s| s.width()))
            .max()
            .unwrap_or(0);
        let full_width = max_label_width + 2 + max_shortcut_width;
        let show_shortcuts = full_width <= content_width_available;
        let needed_content = if show_shortcuts {
            full_width
        } else {
            max_label_width
        };
        let width = (needed_content + 4).min(bounds.width as usize).max(1) as u16;

        let max_visible_rows = 12usize.min(bounds.height.saturating_sub(2).max(1) as usize);
        let desired_rows = self.last_rows.len().min(max_visible_rows).max(1);
        let height = (desired_rows as u16 + 2).min(bounds.height.max(1)).max(1);
        let preferred = if let Some((x, y)) = app.menu_position {
            Rect::new(x, y, width, height)
        } else {
            centered_rect_in(bounds, width, height)
        };
        let menu_area = clamp_popup_rect(bounds, preferred);
        self.last_area = Some(menu_area);

        let inner = Rect::new(
            menu_area.x.saturating_add(1),
            menu_area.y.saturating_add(1),
            menu_area.width.saturating_sub(2),
            menu_area.height.saturating_sub(2),
        );
        let visible = inner.height as usize;
        let selected = app.action_menu_state.selected().unwrap_or(0);
        let selected_row = self.selectable_rows.get(selected).copied().unwrap_or(0);
        let total_rows = self.last_rows.len();
        let window = if total_rows == 0 || visible == 0 {
            ScrollWindow {
                offset: 0,
                visible: 0,
                total: total_rows,
            }
        } else {
            let mut offset = app
                .action_menu_state
                .offset()
                .min(total_rows.saturating_sub(1));
            if selected_row < offset {
                offset = selected_row;
            } else if selected_row >= offset.saturating_add(visible) {
                offset = selected_row.saturating_add(1).saturating_sub(visible);
            }
            offset = offset.min(total_rows.saturating_sub(visible.min(total_rows)));
            ScrollWindow {
                offset,
                visible: visible.min(total_rows),
                total: total_rows,
            }
        };
        self.last_window = Some(window);

        let content_width = inner.width as usize;
        let start = window.offset;
        let end = window.end();
        let rows: Vec<ListItem> = self
            .last_rows
            .iter()
            .skip(start)
            .take(end.saturating_sub(start))
            .map(|row| match row {
                MenuRow::Header(name) => ListItem::new(Line::from(vec![Span::styled(
                    format!("─ {} ", name),
                    Style::default()
                        .fg(Color::DarkGray)
                        .add_modifier(Modifier::DIM),
                )])),
                MenuRow::Item(idx) => {
                    let item = &self.items[*idx];
                    let style = if item.enabled {
                        Style::default()
                    } else {
                        Style::default().fg(Color::DarkGray)
                    };
                    let display_label = Self::display_label(item);
                    let label = display_label.as_str();
                    if show_shortcuts {
                        let shortcut = item.shortcut.as_deref().unwrap_or("");
                        let used = label.width() + shortcut.width();
                        let pad = content_width.saturating_sub(used);
                        let line = if pad >= 1 && !shortcut.is_empty() {
                            Line::from(vec![
                                Span::styled(label.to_string(), style),
                                Span::raw(" ".repeat(pad)),
                                Span::styled(
                                    shortcut.to_string(),
                                    Style::default().fg(Color::Gray),
                                ),
                            ])
                        } else if !shortcut.is_empty()
                            && content_width > label.width() + shortcut.width()
                        {
                            Line::from(vec![
                                Span::styled(label.to_string(), style),
                                Span::raw(" "),
                                Span::styled(
                                    shortcut.to_string(),
                                    Style::default().fg(Color::Gray),
                                ),
                            ])
                        } else {
                            Line::from(Span::styled(
                                truncate_end_width(label, content_width),
                                style,
                            ))
                        };
                        ListItem::new(line)
                    } else {
                        ListItem::new(Line::from(Span::styled(
                            truncate_end_width(label, content_width),
                            style,
                        )))
                    }
                }
            })
            .collect();

        let title = if window.can_scroll() {
            format!(
                " Actions & Shortcuts ({}-{}/{}) ",
                start + 1,
                end.max(start + 1),
                total_rows
            )
        } else {
            " Actions & Shortcuts ".to_string()
        };
        f.render_widget(Clear, menu_area);
        let mut render_state = ratatui::widgets::ListState::default();
        render_state.select(
            if window.visible > 0 && selected_row >= start && selected_row < end {
                Some(selected_row - start)
            } else {
                None
            },
        );
        let title = truncate_end_width(&title, popup_title_budget(menu_area));
        f.render_stateful_widget(
            List::new(rows)
                .highlight_style(Style::default().bg(Color::Cyan).fg(Color::Black))
                .block(Block::default().title(title).borders(Borders::ALL)),
            menu_area,
            &mut render_state,
        );
        self.last_close_rect = render_popup_close_button(f, menu_area);
        *app.action_menu_state.offset_mut() = window.offset;
        if window.can_scroll() {
            render_scroll_indicator(f, inner, window);
        }
    }

    async fn handle_event(&mut self, event: &Event, app: &mut App) -> Result<Message> {
        if !app.action_menu_open {
            return Ok(Message::Consume);
        }
        self.sync_items(app);
        match event {
            Event::Key(key) => match key.code {
                KeyCode::Esc | KeyCode::Char('q') => {
                    app.action_menu_open = false;
                    app.menu_position = None;
                }
                KeyCode::Up => self.move_selection(app, -1),
                KeyCode::Down => self.move_selection(app, 1),
                KeyCode::Home => self.move_selection(app, i16::MIN as i32),
                KeyCode::End => self.move_selection(app, i16::MAX as i32),
                KeyCode::PageUp => {
                    let step = self
                        .last_window
                        .map(|w| page_step(w.visible) as i32)
                        .unwrap_or(5);
                    self.move_selection(app, -step);
                }
                KeyCode::PageDown => {
                    let step = self
                        .last_window
                        .map(|w| page_step(w.visible) as i32)
                        .unwrap_or(5);
                    self.move_selection(app, step);
                }
                KeyCode::Enter => return self.execute_selected(app).await,
                _ => {}
            },
            Event::Mouse(mouse) => {
                let (x, y) = (mouse.column, mouse.row);
                // The action menu is modal: wheel events adjust the selection
                // regardless of where the pointer is, so keyboard-opened menus
                // can also be navigated with the mouse wheel.
                match mouse.kind {
                    MouseEventKind::ScrollUp => {
                        self.move_selection(app, -1);
                        return Ok(Message::Consume);
                    }
                    MouseEventKind::ScrollDown => {
                        self.move_selection(app, 1);
                        return Ok(Message::Consume);
                    }
                    _ => {}
                }
                if let MouseEventKind::Down(MouseButton::Left) = mouse.kind {
                    if let Some(rect) = self.last_close_rect {
                        if rect_contains(rect, x, y) {
                            app.action_menu_open = false;
                            app.menu_position = None;
                            self.last_close_rect = None;
                            return Ok(Message::Consume);
                        }
                    }
                }
                if let Some(area) = self.last_area {
                    if rect_contains(area, x, y) {
                        if let MouseEventKind::Down(MouseButton::Left) = mouse.kind {
                            let offset = self.last_window.map(|w| w.offset).unwrap_or(0);
                            let inner_y = area.y.saturating_add(1);
                            if y >= inner_y {
                                let row_idx = offset + y.saturating_sub(inner_y) as usize;
                                if let Some(MenuRow::Item(item_idx)) = self.last_rows.get(row_idx) {
                                    let item = &self.items[*item_idx];
                                    if item.enabled {
                                        if let Some(selectable) =
                                            self.selectable_rows.iter().position(|r| *r == row_idx)
                                        {
                                            app.action_menu_state.select(Some(selectable));
                                            return self.execute_selected(app).await;
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
                return Ok(Message::Consume);
            }
            _ => return Ok(Message::Consume),
        }
        Ok(Message::Consume)
    }
}
