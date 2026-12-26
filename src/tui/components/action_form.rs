use crate::core::config::ElevationMode;
use crate::core::{ssh, ActionRunner};
use crate::tui::app::{App, InputMode};
use crate::tui::components::{Component, Message};
use crate::tui::ui::{centered_rect_in, popup_bounds, truncate_end_width};
use anyhow::Result;
use crossterm::event::{Event, KeyCode, MouseButton, MouseEventKind};
use ratatui::{
    layout::{Constraint, Direction, Layout, Rect},
    style::{Color, Style},
    widgets::{Block, Borders, Clear, Paragraph},
    Frame,
};

pub struct ActionFormComponent {
    input_areas: Vec<(usize, Rect)>,
    toggle_area: Option<Rect>,
    run_area: Option<Rect>,
    cancel_area: Option<Rect>,
    last_full_area: Option<Rect>,
    suggestion_areas: Vec<(usize, Rect)>,
}

impl ActionFormComponent {
    pub fn new() -> Self {
        Self {
            input_areas: Vec::new(),
            toggle_area: None,
            run_area: None,
            cancel_area: None,
            last_full_area: None,
            suggestion_areas: Vec::new(),
        }
    }

    pub fn last_full_area(&self) -> Option<Rect> {
        self.last_full_area
    }

    #[cfg(test)]
    pub fn cancel_rect(&self) -> Option<Rect> {
        self.cancel_area
    }

    #[cfg(test)]
    pub fn suggestion_rect(&self, index: usize) -> Option<Rect> {
        self.suggestion_areas
            .iter()
            .find(|(i, _)| *i == index)
            .map(|(_, rect)| *rect)
    }

    fn has_optional_toggle(action: &crate::core::config::ActionConfig, app: &App) -> bool {
        action.elevation == ElevationMode::Optional && app.backend.capabilities().elevation
    }

    fn focus_indices(optional: bool, field_count: usize) -> (usize, usize, usize) {
        let toggle_count = if optional { 1 } else { 0 };
        let run = field_count + toggle_count;
        (run, run + 1, field_count + toggle_count + 2)
    }

    fn elevated_now(action: &crate::core::config::ActionConfig, app: &App) -> bool {
        match action.elevation {
            ElevationMode::Sudo => true,
            ElevationMode::Optional => app.action_elevated_now,
            ElevationMode::None => false,
        }
    }
}

impl Component for ActionFormComponent {
    fn draw(&mut self, f: &mut Frame, _area: Rect, app: &mut App) {
        self.suggestion_areas.clear();
        if app.input_mode != InputMode::Action || app.pending_action.is_none() {
            self.last_full_area = None;
            self.input_areas.clear();
            self.toggle_area = None;
            self.run_area = None;
            self.cancel_area = None;
            return;
        }

        let action = app.pending_action.as_ref().unwrap().clone();
        let optional = Self::has_optional_toggle(&action, app);
        let elevated = Self::elevated_now(&action, app);
        let bounds = popup_bounds(f.area());
        let width = ((bounds.width as u32 * 70 / 100) as u16)
            .max(1)
            .min(bounds.width);
        let height = ((bounds.height as u32 * 60 / 100) as u16)
            .max(1)
            .min(bounds.height);
        let area = centered_rect_in(bounds, width, height);
        self.last_full_area = Some(area);
        f.render_widget(Clear, area);

        let flag = if action.elevation == ElevationMode::Sudo || (optional && elevated) {
            " [sudo]"
        } else if optional {
            " [sudo optional]"
        } else if action.interactive && !action.is_backend_operation() {
            " [interactive]"
        } else {
            ""
        };
        let block = Block::default()
            .title(format!(" Action: {}{} ", action.name, flag))
            .borders(Borders::ALL)
            .border_style(Style::default().fg(Color::Cyan));
        let inner = block.inner(area);
        f.render_widget(block, area);
        self.input_areas.clear();
        self.toggle_area = None;
        if inner.width == 0 || inner.height == 0 {
            self.run_area = None;
            self.cancel_area = None;
            return;
        }

        let field_count = app.action_placeholders.len();
        let inner_h = inner.height;
        let btn_h: u16 = if inner_h >= 5 {
            3
        } else if inner_h >= 1 {
            1
        } else {
            0
        };
        let toggle_h: u16 = if optional && inner_h > btn_h { 1 } else { 0 };
        let content_h = inner_h.saturating_sub(btn_h).saturating_sub(toggle_h);
        let all_fields_height = (field_count as u16).saturating_mul(3);
        let field_start;
        let visible_fields;
        let field_height: u16;
        let preview_height: u16;
        if field_count == 0 {
            field_start = 0;
            visible_fields = 0;
            field_height = 0;
            preview_height = content_h;
        } else if all_fields_height <= content_h {
            field_start = 0;
            visible_fields = field_count;
            field_height = 3;
            let remaining = content_h.saturating_sub(all_fields_height);
            preview_height = if remaining >= 3 { remaining } else { 0 };
        } else {
            field_height = if content_h >= 3 { 3 } else { 1 };
            let per_field = field_height;
            let max_visible = (content_h / per_field).max(1) as usize;
            let mut start = 0usize;
            if app.action_focus_idx < field_count {
                let selected = app.action_focus_idx;
                if selected >= max_visible {
                    start = selected + 1 - max_visible;
                }
            }
            start = start.min(field_count.saturating_sub(max_visible));
            field_start = start;
            visible_fields = field_count.min(max_visible);
            preview_height = 0;
        }

        for slot in 0..visible_fields {
            let idx = field_start + slot;
            let Some((_, hint)) = app.action_placeholders.get(idx) else {
                continue;
            };
            let y = inner.y.saturating_add(slot as u16 * field_height);
            if y >= inner.bottom() {
                break;
            }
            let h = field_height.min(inner.bottom().saturating_sub(y));
            let rect = Rect::new(inner.x, y, inner.width, h);
            let style = if app.action_focus_idx == idx {
                Style::default().fg(Color::Yellow)
            } else {
                Style::default()
            };
            let input = app.action_inputs.get(idx).map(|s| s.as_str()).unwrap_or("");
            if field_height >= 3 && h >= 3 {
                f.render_widget(
                    Paragraph::new(input).block(
                        Block::default()
                            .title(format!(" {} ", hint))
                            .borders(Borders::ALL)
                            .border_style(style),
                    ),
                    rect,
                );
            } else {
                let line = format!(" {}: {}", hint, input);
                f.render_widget(
                    Paragraph::new(truncate_end_width(&line, rect.width as usize)).style(style),
                    rect,
                );
            }
            self.input_areas.push((idx, rect));
        }

        let fields_used = if visible_fields == 0 {
            0
        } else {
            visible_fields as u16 * field_height
        };
        if preview_height > 0 {
            let preview_rect = Rect::new(
                inner.x,
                inner.y.saturating_add(fields_used),
                inner.width,
                preview_height.min(
                    inner
                        .bottom()
                        .saturating_sub(inner.y.saturating_add(fields_used)),
                ),
            );
            if preview_rect.height > 0 {
                if app.action_destination_focused() && !app.path_suggestions.is_empty() {
                    let rows = preview_rect.height as usize;
                    let selected = app.path_suggestion_index.unwrap_or(0);
                    let start = selected.saturating_add(1).saturating_sub(rows);
                    for (row, (index, suggestion)) in app
                        .path_suggestions
                        .iter()
                        .enumerate()
                        .skip(start)
                        .take(rows)
                        .enumerate()
                    {
                        let rect = Rect::new(
                            preview_rect.x,
                            preview_rect.y + row as u16,
                            preview_rect.width,
                            1,
                        );
                        let style = if app.path_suggestion_index == Some(index) {
                            Style::default().fg(Color::Black).bg(Color::Cyan)
                        } else {
                            Style::default().fg(Color::Cyan)
                        };
                        f.render_widget(
                            Paragraph::new(truncate_end_width(
                                &suggestion.value,
                                rect.width as usize,
                            ))
                            .style(style),
                            rect,
                        );
                        self.suggestion_areas.push((index, rect));
                    }
                } else {
                    let (preview_body, preview_title) = if app.action_destination_focused()
                        && app.path_error.is_some()
                    {
                        (app.path_error.clone().unwrap_or_default(), " Completion ")
                    } else if action.is_backend_operation() {
                        let summary =
                            app.backend_operation_preview(&action, &app.action_inputs, elevated);
                        let title = if elevated {
                            " Operation [sudo] "
                        } else {
                            " Operation "
                        };
                        (summary, title)
                    } else {
                        let selected_paths = app.selected_action_paths();
                        let cmd_preview = match ActionRunner::format_command(
                            &action.command,
                            &selected_paths,
                            &app.action_inputs,
                            action.bulk,
                            &action.separator,
                        ) {
                            Ok(commands) => {
                                let display_commands: Vec<String> = if elevated {
                                    commands
                                        .iter()
                                        .map(|cmd| ssh::sudo_wrap_command(cmd))
                                        .collect()
                                } else {
                                    commands
                                };
                                if display_commands.len() > 5 {
                                    format!(
                                        "{} commands generated (e.g. {})",
                                        display_commands.len(),
                                        display_commands[0]
                                    )
                                } else {
                                    display_commands.join("\n")
                                }
                            }
                            Err(error) => format!("Invalid template: {}", error),
                        };
                        let title = if elevated {
                            " Preview [sudo] "
                        } else {
                            " Preview "
                        };
                        (format!("Command:\n{}", cmd_preview), title)
                    };
                    f.render_widget(
                        Paragraph::new(preview_body)
                            .block(
                                Block::default()
                                    .title(preview_title)
                                    .borders(Borders::ALL)
                                    .border_style(Style::default().dim()),
                            )
                            .wrap(ratatui::widgets::Wrap { trim: false }),
                        preview_rect,
                    );
                }
            }
        }

        if toggle_h > 0 {
            let toggle_rect = Rect::new(inner.x, inner.y.saturating_add(content_h), inner.width, 1);
            let focused = app.action_focus_idx == field_count;
            let marker = if app.action_elevated_now {
                "[x]"
            } else {
                "[ ]"
            };
            let line = format!(" Run with sudo: {} (password prompt on terminal)", marker);
            f.render_widget(
                Paragraph::new(truncate_end_width(&line, toggle_rect.width as usize)).style(
                    if focused {
                        Style::default().fg(Color::Yellow)
                    } else {
                        Style::default()
                    },
                ),
                toggle_rect,
            );
            self.toggle_area = Some(toggle_rect);
        }

        if btn_h == 0 {
            self.run_area = None;
            self.cancel_area = None;
            return;
        }
        let (run_idx, cancel_idx, _) = Self::focus_indices(optional, field_count);
        let buttons_rect = Rect::new(
            inner.x,
            inner.bottom().saturating_sub(btn_h),
            inner.width,
            btn_h,
        );
        let btn_chunks = Layout::default()
            .direction(Direction::Horizontal)
            .constraints([Constraint::Percentage(50), Constraint::Percentage(50)])
            .split(buttons_rect);
        let run_style = if app.action_focus_idx == run_idx {
            Style::default().bg(Color::Green).fg(Color::Black)
        } else {
            Style::default().fg(Color::Green)
        };
        let cancel_style = if app.action_focus_idx == cancel_idx {
            Style::default().bg(Color::Red).fg(Color::Black)
        } else {
            Style::default().fg(Color::Red)
        };
        if btn_h >= 3 {
            f.render_widget(
                Paragraph::new(" [ Run ] ")
                    .block(
                        Block::default()
                            .title(" Enter ")
                            .borders(Borders::ALL)
                            .border_style(run_style),
                    )
                    .alignment(ratatui::layout::Alignment::Center),
                btn_chunks[0],
            );
            f.render_widget(
                Paragraph::new(" [ Cancel ] ")
                    .block(
                        Block::default()
                            .title(" Esc ")
                            .borders(Borders::ALL)
                            .border_style(cancel_style),
                    )
                    .alignment(ratatui::layout::Alignment::Center),
                btn_chunks[1],
            );
        } else {
            let run_line = truncate_end_width("[ Run ]", btn_chunks[0].width as usize);
            let cancel_line = truncate_end_width("[ Cancel ]", btn_chunks[1].width as usize);
            f.render_widget(
                Paragraph::new(run_line)
                    .style(run_style)
                    .alignment(ratatui::layout::Alignment::Center),
                Rect::new(btn_chunks[0].x, btn_chunks[0].y, btn_chunks[0].width, 1),
            );
            f.render_widget(
                Paragraph::new(cancel_line)
                    .style(cancel_style)
                    .alignment(ratatui::layout::Alignment::Center),
                Rect::new(btn_chunks[1].x, btn_chunks[1].y, btn_chunks[1].width, 1),
            );
        }
        self.run_area = Some(btn_chunks[0]);
        self.cancel_area = Some(btn_chunks[1]);
    }

    async fn handle_event(&mut self, event: &Event, app: &mut App) -> Result<Message> {
        match event {
            Event::Key(key) => {
                let Some(action) = app.pending_action.clone() else {
                    return Ok(Message::Consume);
                };
                let optional = Self::has_optional_toggle(&action, app);
                let field_count = app.action_placeholders.len();
                let (run_idx, cancel_idx, total) = Self::focus_indices(optional, field_count);
                let toggle_idx = if optional { Some(field_count) } else { None };
                match key.code {
                    KeyCode::Down
                        if app.action_destination_focused() && !app.path_suggestions.is_empty() =>
                    {
                        app.move_path_suggestion(1);
                        return Ok(Message::Consume);
                    }
                    KeyCode::Up
                        if app.action_destination_focused()
                            && app.path_suggestion_index.is_some() =>
                    {
                        app.move_path_suggestion(-1);
                        return Ok(Message::Consume);
                    }
                    KeyCode::Tab | KeyCode::Enter
                        if app.action_destination_focused()
                            && app.path_suggestion_index.is_some() =>
                    {
                        app.complete_action_destination();
                        return Ok(Message::Consume);
                    }
                    KeyCode::Tab | KeyCode::Down => {
                        app.action_focus_idx = (app.action_focus_idx + 1) % total;
                        app.action_destination_changed();
                        return Ok(Message::Consume);
                    }
                    KeyCode::BackTab | KeyCode::Up => {
                        app.action_focus_idx = if app.action_focus_idx == 0 {
                            total - 1
                        } else {
                            app.action_focus_idx - 1
                        };
                        app.action_destination_changed();
                        return Ok(Message::Consume);
                    }
                    KeyCode::Enter => {
                        if app.action_focus_idx < field_count {
                            app.action_focus_idx += 1;
                            app.action_destination_changed();
                        } else if Some(app.action_focus_idx) == toggle_idx {
                            app.action_elevated_now = !app.action_elevated_now;
                        } else if app.action_focus_idx == run_idx {
                            app.cancel_path_suggestions();
                            if let Err(e) = app.execute_pending_action() {
                                return Ok(Message::Error(e.to_string()));
                            }
                        } else if app.action_focus_idx == cancel_idx {
                            app.cancel_path_suggestions();
                            app.input_mode = InputMode::Normal;
                            app.pending_action = None;
                            app.action_elevated_now = false;
                        }
                        return Ok(Message::Consume);
                    }
                    KeyCode::Char(' ') if Some(app.action_focus_idx) == toggle_idx => {
                        app.action_elevated_now = !app.action_elevated_now;
                        return Ok(Message::Consume);
                    }
                    KeyCode::Esc => {
                        app.cancel_path_suggestions();
                        app.input_mode = InputMode::Normal;
                        app.pending_action = None;
                        app.action_elevated_now = false;
                        return Ok(Message::Consume);
                    }
                    KeyCode::Char(c) if app.action_focus_idx < field_count => {
                        app.action_inputs[app.action_focus_idx].push(c);
                        app.action_destination_changed();
                        return Ok(Message::Consume);
                    }
                    KeyCode::Backspace if app.action_focus_idx < field_count => {
                        app.action_inputs[app.action_focus_idx].pop();
                        app.action_destination_changed();
                        return Ok(Message::Consume);
                    }
                    _ => {}
                }
            }
            Event::Mouse(mouse) => {
                let (x, y) = (mouse.column, mouse.row);
                let Some(action) = app.pending_action.clone() else {
                    return Ok(Message::Consume);
                };
                let optional = Self::has_optional_toggle(&action, app);
                let field_count = app.action_placeholders.len();
                let (run_idx, _, _) = Self::focus_indices(optional, field_count);
                let toggle_idx = if optional { Some(field_count) } else { None };

                for (index, area) in &self.suggestion_areas {
                    if x >= area.x && x < area.right() && y >= area.y && y < area.bottom() {
                        if let MouseEventKind::Down(MouseButton::Left) = mouse.kind {
                            app.path_suggestion_index = Some(*index);
                            app.complete_action_destination();
                        }
                        return Ok(Message::Consume);
                    }
                }
                for (i, area) in &self.input_areas {
                    if x >= area.x
                        && x < area.x + area.width
                        && y >= area.y
                        && y < area.y + area.height
                    {
                        if let MouseEventKind::Down(MouseButton::Left) = mouse.kind {
                            app.action_focus_idx = *i;
                            app.action_destination_changed();
                        }
                        return Ok(Message::Consume);
                    }
                }

                if let Some(area) = self.toggle_area {
                    if x >= area.x
                        && x < area.x + area.width
                        && y >= area.y
                        && y < area.y + area.height
                    {
                        if let MouseEventKind::Down(MouseButton::Left) = mouse.kind {
                            if let Some(idx) = toggle_idx {
                                app.action_focus_idx = idx;
                            }
                            app.action_elevated_now = !app.action_elevated_now;
                        }
                        return Ok(Message::Consume);
                    }
                }

                if let Some(area) = self.run_area {
                    if x >= area.x
                        && x < area.x + area.width
                        && y >= area.y
                        && y < area.y + area.height
                    {
                        if let MouseEventKind::Down(MouseButton::Left) = mouse.kind {
                            app.action_focus_idx = run_idx;
                            app.cancel_path_suggestions();
                            if let Err(e) = app.execute_pending_action() {
                                return Ok(Message::Error(e.to_string()));
                            }
                        }
                        return Ok(Message::Consume);
                    }
                }

                if let Some(area) = self.cancel_area {
                    if x >= area.x
                        && x < area.x + area.width
                        && y >= area.y
                        && y < area.y + area.height
                    {
                        if let MouseEventKind::Down(MouseButton::Left) = mouse.kind {
                            app.cancel_path_suggestions();
                            app.input_mode = InputMode::Normal;
                            app.pending_action = None;
                            app.action_elevated_now = false;
                        }
                        return Ok(Message::Consume);
                    }
                }

                if let Some(area) = self.last_full_area {
                    if x >= area.x
                        && x < area.x + area.width
                        && y >= area.y
                        && y < area.y + area.height
                    {
                        return Ok(Message::Consume);
                    }
                }
            }
            _ => {}
        }
        Ok(Message::Consume)
    }
}
