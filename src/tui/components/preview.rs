use anyhow::Result;
use crossterm::event::{Event, KeyCode};
use ratatui::{
    layout::Rect,
    style::Style,
    widgets::{Block, Borders, Paragraph},
    Frame,
};

use crate::tui::app::{App, ExternalPreviewPaneState, Focus, ViewMode};
use crate::tui::components::{Component, Message};

/// Render the shared file Preview/Edit pane used by Explorer, Search and
/// Duplicates. Task History uses its own details renderer.
pub fn render_preview_pane(f: &mut Frame, area: Rect, app: &mut App, focused: bool) {
    let border_style = if focused {
        Style::default().fg(app.theme_color())
    } else {
        Style::default()
    };
    let block = Block::default()
        .borders(Borders::ALL)
        .title(app.preview_title_for_width(area.width))
        .border_style(border_style);

    let inner_area = block.inner(area);

    app.ui_layout.preview = Some(area);
    app.ui_layout.terminal_inner = None;

    // Track transitions between "image visible" and "image hidden under a
    // popup" so the run loop can force a full terminal clear. Without this,
    // cells covered by graphics-protocol skip flags keep stale popup text.
    let hiding_image = app.modal_overlay_hides_image_preview()
        && (app.has_image_preview() || app.preview_image.is_some());
    if app.image_preview_hidden != hiding_image {
        app.image_preview_hidden = hiding_image;
        app.force_terminal_clear = true;
    }

    // Priority 1: Active Terminal (for editing/shell)
    if let Some(path) = app.active_terminal.clone() {
        if let Some(version) = app.terminals.get(&path).map(|s| s.version()) {
            app.last_terminal_version = Some((path.clone(), version));
        }
        app.ui_layout.terminal_inner = Some(inner_area);
        if let Some(session) = app.terminals.get_mut(&path) {
            f.render_widget(block, area);
            let rows = inner_area.height.max(1);
            let cols = inner_area.width.max(1);
            let current_size = {
                let parser = session.parser.lock().unwrap();
                parser.screen().size()
            };
            if current_size != (rows, cols) {
                let _ = session.resize(rows, cols);
            }
            let parser = session.parser.lock().unwrap();
            let screen = parser.screen();
            let visible_rows = rows.min(screen.size().0);
            let visible_cols = cols.min(screen.size().1);

            let mut lines = Vec::new();
            for y in 0..visible_rows {
                let mut spans = Vec::new();
                for x in 0..visible_cols {
                    let cell = screen.cell(y, x);
                    if let Some(cell) = cell {
                        let mut style = ratatui::style::Style::default();
                        let (fg, bg) = (cell.fgcolor(), cell.bgcolor());

                        let map_color = |c: vt100::Color| -> Option<ratatui::style::Color> {
                            match c {
                                vt100::Color::Default => None,
                                vt100::Color::Idx(i) => Some(ratatui::style::Color::Indexed(i)),
                                vt100::Color::Rgb(r, g, b) => {
                                    Some(ratatui::style::Color::Rgb(r, g, b))
                                }
                            }
                        };

                        if let Some(c) = map_color(fg) {
                            style = style.fg(c);
                        }
                        if let Some(c) = map_color(bg) {
                            style = style.bg(c);
                        }
                        if cell.bold() {
                            style = style.add_modifier(ratatui::style::Modifier::BOLD);
                        }
                        if cell.italic() {
                            style = style.add_modifier(ratatui::style::Modifier::ITALIC);
                        }
                        if cell.underline() {
                            style = style.add_modifier(ratatui::style::Modifier::UNDERLINED);
                        }

                        spans.push(ratatui::text::Span::styled(cell.contents(), style));
                    } else {
                        spans.push(ratatui::text::Span::raw(" "));
                    }
                }
                lines.push(ratatui::text::Line::from(spans));
            }
            f.render_widget(Paragraph::new(lines), inner_area);
            if inner_area.width > 0 && inner_area.height > 0 {
                let cursor = screen.cursor_position();
                let cx = inner_area
                    .x
                    .saturating_add(cursor.1.min(inner_area.width.saturating_sub(1)));
                let cy = inner_area
                    .y
                    .saturating_add(cursor.0.min(inner_area.height.saturating_sub(1)));
                f.set_cursor_position((cx, cy));
            }
            return;
        }
    }

    // Priority 2: External previewer placeholder or project-local approval prompt
    if app.external_preview_state.is_some() {
        f.render_widget(block, area);
        app.render_external_preview_view(f, inner_area);
        return;
    }

    // Priority 3: Image Preview / loading placeholder
    if app.modal_overlay_hides_image_preview()
        && (app.has_image_preview() || app.preview_image.is_some())
    {
        f.render_widget(block, area);
        app.render_hidden_image_preview(f, inner_area);
        return;
    }
    if app.has_image_preview() || app.preview_loading.is_some() {
        app.render_image_preview(f, area, block);
    } else {
        f.render_widget(block, area);
        // Priority 3: Text Fallback
        if !app.preview_lines.is_empty() {
            if let Some(paragraph) = app.preview_paragraph() {
                f.render_widget(paragraph, inner_area);
            }
        } else {
            f.render_widget(
                Paragraph::new(app.preview_content.as_str())
                    .scroll((app.preview_scroll, 0))
                    .wrap(ratatui::widgets::Wrap { trim: false }),
                inner_area,
            );
        }
    }
}

pub struct PreviewComponent;

impl PreviewComponent {
    pub fn new() -> Self {
        Self
    }
}

impl Component for PreviewComponent {
    fn draw(&mut self, f: &mut Frame, area: Rect, app: &mut App) {
        let focused = matches!(app.focus, Focus::Preview | Focus::Terminal);
        render_preview_pane(f, area, app, focused);
    }

    async fn handle_event(&mut self, event: &Event, app: &mut App) -> Result<Message> {
        if matches!(
            app.external_preview_state,
            Some(ExternalPreviewPaneState::Prompt { .. })
        ) {
            if let Event::Key(key) = event {
                let selected_yes = matches!(
                    app.external_preview_state,
                    Some(ExternalPreviewPaneState::Prompt { selected_yes: true })
                );
                match key.code {
                    KeyCode::Char('y') | KeyCode::Char('Y') => {
                        if let Err(error) = app.approve_external_preview().await {
                            return Ok(Message::Error(error.to_string()));
                        }
                    }
                    KeyCode::Char('n') | KeyCode::Char('N') | KeyCode::Esc => {
                        if let Err(error) = app.decline_external_preview().await {
                            return Ok(Message::Error(error.to_string()));
                        }
                    }
                    KeyCode::Left | KeyCode::Right | KeyCode::Tab | KeyCode::BackTab => {
                        app.toggle_external_prompt_selection();
                    }
                    KeyCode::Enter => {
                        if selected_yes {
                            if let Err(error) = app.approve_external_preview().await {
                                return Ok(Message::Error(error.to_string()));
                            }
                        } else if let Err(error) = app.decline_external_preview().await {
                            return Ok(Message::Error(error.to_string()));
                        }
                    }
                    _ => {}
                }
                return Ok(Message::Consume);
            }
        }
        match event {
            Event::Key(key) => match key.code {
                KeyCode::Char('+') | KeyCode::Char('=') => {
                    app.zoom_preview(0.1);
                    return Ok(Message::Consume);
                }
                KeyCode::Char('-') | KeyCode::Char('_') => {
                    app.zoom_preview(-0.1);
                    return Ok(Message::Consume);
                }
                KeyCode::Char('z') => {
                    app.zoom_preview(0.1);
                    return Ok(Message::Consume);
                }
                KeyCode::Char('x') => {
                    app.zoom_preview(-0.1);
                    return Ok(Message::Consume);
                }
                KeyCode::Char('m') => {
                    app.cycle_image_scale_mode();
                    return Ok(Message::Consume);
                }
                KeyCode::Char('b') => {
                    app.cycle_image_background();
                    return Ok(Message::Consume);
                }

                KeyCode::Char('n') => {
                    let _ = app.next_image().await;
                    return Ok(Message::Consume);
                }
                KeyCode::Char('p') => {
                    let _ = app.prev_image().await;
                    return Ok(Message::Consume);
                }
                KeyCode::Char('s') => {
                    app.toggle_slideshow();
                    return Ok(Message::Consume);
                }
                KeyCode::Char('h') | KeyCode::Char('?') => {
                    app.toggle_guide_overlay();
                    return Ok(Message::Consume);
                }
                KeyCode::Char('i') => {
                    if let Some(path) = app.current_preview_path() {
                        app.open_file_info_for_path(path);
                    }
                    return Ok(Message::Consume);
                }
                KeyCode::Char('e') => {
                    if let Some(path) = app.current_preview_path() {
                        if let Err(e) = app.open_in_editor_for_path(&path) {
                            return Ok(Message::Error(e.to_string()));
                        }
                    }
                    return Ok(Message::Consume);
                }
                KeyCode::Char('a') if app.view_mode == ViewMode::Explorer => {
                    app.open_action_menu_for_selected_row().await;
                    return Ok(Message::Consume);
                }

                KeyCode::Up => {
                    app.move_selection(-1);
                    return Ok(Message::Consume);
                }
                KeyCode::Down => {
                    app.move_selection(1);
                    return Ok(Message::Consume);
                }
                KeyCode::Left => {
                    app.move_preview_horizontal(-1);
                    return Ok(Message::Consume);
                }
                KeyCode::Right => {
                    app.move_preview_horizontal(1);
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
                    app.focus_list_pane();
                    return Ok(Message::Consume);
                }
                _ => {}
            },
            Event::Mouse(mouse) => {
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
