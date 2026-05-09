use crossterm::event::{self, Event, KeyCode, KeyModifiers};
use crate::tui::app::{App, InputMode, Focus, ViewMode};
use crate::core::ActionRunner;
use anyhow::Result;

pub async fn handle_events(app: &mut App) -> Result<bool> {
    if event::poll(std::time::Duration::from_millis(16))? {
        if let Event::Key(key) = event::read()? {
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
    }
    Ok(false)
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
