use crossterm::event::{self, Event, KeyCode, KeyModifiers, MouseEvent, MouseEventKind, MouseButton};
use crate::tui::app::{App, InputMode, Focus, ViewMode};
use crate::core::ActionRunner;
use anyhow::Result;

pub async fn handle_events(app: &mut App) -> Result<bool> {
    if event::poll(std::time::Duration::from_millis(16))? {
        match event::read()? {
            Event::Key(key) => {
                // Global shortcuts
                if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c') {
                    return Ok(true);
                }

                match app.input_mode {
                    InputMode::Normal => handle_normal_input(app, key).await?,
                    InputMode::Search => handle_search_input(app, key).await?,
                    _ => {}
                }
            }
            Event::Mouse(mouse) => {
                handle_mouse_event(app, mouse).await?;
            }
            _ => {}
        }
    }
    Ok(false)
}

async fn handle_mouse_event(app: &mut App, mouse: MouseEvent) -> Result<()> {
    match mouse.kind {
        MouseEventKind::Down(MouseButton::Left) => {
            let (x, y) = (mouse.column, mouse.row);
            
            // Check Explorer area
            if x >= app.explorer_area.x && x < app.explorer_area.x + app.explorer_area.width &&
               y >= app.explorer_area.y && y < app.explorer_area.y + app.explorer_area.height {
                app.focus = Focus::Explorer;
                
                // Calculate clicked row
                // 1 for border, 1 for header
                let header_height = 1;
                let border_height = 1;
                let top_offset = app.explorer_area.y + border_height + header_height;
                
                if y >= top_offset && y < app.explorer_area.y + app.explorer_area.height - border_height {
                    let clicked_row = (y - top_offset) as usize;
                    // Note: TableState offset is not directly accessible here to calculate absolute index
                    // But we can estimate it or just use the relative click if we know the scroll offset.
                    // Ratatui's TableState doesn't expose the scroll offset easily.
                    // However, we can use the fact that TableState stores the selected index.
                    // If we want to support clicking to select, we might need to track the offset ourselves
                    // or use a different approach.
                    
                    // For now, let's assume the first visible row is at index 0 for simplicity,
                    // OR try to infer the offset if we had it.
                    // Since we don't have the offset, clicking might be tricky if scrolled.
                    
                    // Actually, we can at least switch focus.
                    // To select the correct row, we'd need to know which entries are visible.
                    
                    // Let's check for double-click
                    let now = std::time::Instant::now();
                    if let Some((last_time, last_x, last_y)) = app.last_click {
                        if now.duration_since(last_time).as_millis() < 500 && x == last_x && y == last_y {
                            // Double click action
                            let selected = app.table_state.selected().unwrap_or(0);
                            if let Some(entry) = app.entries.get(selected).cloned() {
                                if entry.is_dir {
                                    app.current_dir = entry.path;
                                    app.refresh().await?;
                                }
                            }
                        }
                    }
                    app.last_click = Some((now, x, y));
                }
            }
            // Check Preview area
            else if x >= app.preview_area.x && x < app.preview_area.x + app.preview_area.width &&
                    y >= app.preview_area.y && y < app.preview_area.y + app.preview_area.height {
                app.focus = Focus::Preview;
            }
        }
        MouseEventKind::ScrollUp => {
            app.move_selection(-3);
            app.update_preview().await?;
        }
        MouseEventKind::ScrollDown => {
            app.move_selection(3);
            app.update_preview().await?;
        }
        _ => {}
    }
    Ok(())
}

async fn handle_normal_input(app: &mut App, key: event::KeyEvent) -> Result<()> {
    match key.code {
        KeyCode::Char('q') => app.waiting_to_quit = true,
        KeyCode::Char('s') => {
            app.input_mode = InputMode::Search;
            app.input_value.clear();
        }
        KeyCode::Char('j') | KeyCode::Down => {
            if app.focus == Focus::Preview { app.move_selection(1); }
            else {
                app.move_selection(1);
                app.update_preview().await?;
            }
        }
        KeyCode::Char('k') | KeyCode::Up => {
            if app.focus == Focus::Preview { app.move_selection(-1); }
            else {
                app.move_selection(-1);
                app.update_preview().await?;
            }
        }
        KeyCode::Char('l') | KeyCode::Right => {
            if app.focus == Focus::Preview { app.move_preview_horizontal(1); }
            else {
                let selected = app.table_state.selected().unwrap_or(0);
                if let Some(entry) = app.entries.get(selected).cloned() {
                    if entry.is_dir {
                        app.current_dir = entry.path;
                        app.refresh().await?;
                    }
                }
            }
        }
        KeyCode::Char('h') | KeyCode::Left => {
            if app.focus == Focus::Preview { app.move_preview_horizontal(-1); }
            else { app.go_to_parent().await?; }
        }
        KeyCode::Char('+') | KeyCode::Char('=') => app.zoom_preview(0.1),
        KeyCode::Char('-') | KeyCode::Char('_') => app.zoom_preview(-0.1),
        KeyCode::Char('m') => app.cycle_image_scale_mode(),
        KeyCode::Char('b') => app.cycle_image_background(),
        KeyCode::Enter => {
            if app.focus == Focus::Preview { app.toggle_focus(); }
            else {
                let selected = app.table_state.selected().unwrap_or(0);
                if let Some(entry) = app.entries.get(selected).cloned() {
                    if entry.is_dir {
                        app.current_dir = entry.path;
                        app.refresh().await?;
                    }
                }
            }
        }
        KeyCode::Backspace => {
            if app.focus == Focus::Preview { app.toggle_focus(); }
            else { app.go_to_parent().await?; }
        }
        KeyCode::Tab => app.toggle_focus(),
        KeyCode::Char(' ') => app.toggle_mark(),
        _ => {}
    }
    Ok(())
}

async fn handle_search_input(app: &mut App, key: event::KeyEvent) -> Result<()> {
    match key.code {
        KeyCode::Enter => {
            app.input_mode = InputMode::Normal;
            // Search logic would go here
        }
        KeyCode::Esc => {
            app.input_mode = InputMode::Normal;
        }
        KeyCode::Char(c) => {
            app.input_value.push(c);
        }
        KeyCode::Backspace => {
            app.input_value.pop();
        }
        _ => {}
    }
    Ok(())
}
