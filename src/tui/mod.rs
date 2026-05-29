use ratatui::{
    widgets::{Block, Borders, Paragraph, Clear},
    layout::{Layout, Constraint, Direction},
    Terminal,
    style::{Color, Style},
};
use crossterm::{
    event::{self, DisableMouseCapture, EnableMouseCapture, Event, KeyCode, KeyModifiers},
    execute,
    terminal::{disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen},
};
use std::{io, path::{PathBuf}};
use anyhow::Result;

mod app;
mod components;
mod utils;
mod events;
mod handler;

pub use app::{App, Focus, ViewMode, InputMode, TaskStatus};
use components::{Component, Message};
use components::explorer::ExplorerComponent;
use components::preview::PreviewComponent;
use components::status_bar::StatusBarComponent;
use components::action_menu::ActionMenuComponent;
use components::guide_overlay::GuideOverlayComponent;
use components::input_box::InputBoxComponent;
use components::action_form::ActionFormComponent;
use components::duplicate::DuplicateComponent;
use components::search::SearchComponent;
use crate::core::{ProgressUpdate, TaskData};
use crate::tui::utils::{centered_rect};
use crate::tui::events::{TuiEvent, BackendEvent};
use crate::tui::handler::EventHandler;
use std::time::Duration;

pub async fn run_tui(path: PathBuf, skip_confirm: bool, config_path: Option<PathBuf>) -> Result<()> {
    setup_terminal()?;
    let result = run_app(path, skip_confirm, config_path).await;
    restore_terminal()?;
    result
}

fn setup_terminal() -> Result<()> {
    enable_raw_mode()?;
    let mut stdout = io::stdout();
    execute!(stdout, EnterAlternateScreen, EnableMouseCapture)?;
    Ok(())
}

fn restore_terminal() -> Result<()> {
    disable_raw_mode()?;
    let mut stdout = io::stdout();
    execute!(stdout, LeaveAlternateScreen, DisableMouseCapture)?;
    Ok(())
}

async fn run_app(path: PathBuf, skip_confirm: bool, config_path: Option<PathBuf>) -> Result<()> {
    let backend = ratatui::backend::CrosstermBackend::new(io::stdout());
    let mut terminal = Terminal::new(backend)?;

    let db_path = crate::core::expand_path(&PathBuf::from("~/.cache/dd4x/metadata.db"));
    if let Some(parent) = db_path.parent() { std::fs::create_dir_all(parent)?; }

    let mut app = match App::new(path, db_path, config_path, skip_confirm).await {
        Ok(a) => a,
        Err(e) => {
            log::error!("Failed to initialize App: {:?}", e);
            return Err(e);
        }
    };

    let mut event_handler = EventHandler::new(Duration::from_millis(20));
    let _ = event_handler.watch(&app.current_dir);
    let mut last_watched_dir = app.current_dir.clone();
    app.event_tx = Some(event_handler.tx.clone());

    let mut explorer = ExplorerComponent::new();
    let mut preview = PreviewComponent::new();
    let mut status_bar = StatusBarComponent::new();
    let mut action_menu = ActionMenuComponent::new();
    let mut guide_overlay = GuideOverlayComponent::new();
    let mut input_box = InputBoxComponent::new();
    let mut action_form = ActionFormComponent::new();
    let mut duplicate = DuplicateComponent::new();
    let mut search = SearchComponent::new();

    let mut should_redraw = true;

    loop {
        if should_redraw {
            terminal.draw(|f| {
                let main_chunks = Layout::default().direction(Direction::Vertical).constraints([Constraint::Min(0), Constraint::Length(1)]).split(f.area());
                let chunks = Layout::default().direction(Direction::Horizontal).constraints([Constraint::Percentage(40), Constraint::Percentage(60)]).split(main_chunks[0]);
                
                app.explorer_area = chunks[0];
                app.preview_area = chunks[1];

                status_bar.draw(f, main_chunks[1], &mut app);

                match app.view_mode {
                    ViewMode::Explorer => {
                        explorer.draw(f, chunks[0], &mut app);
                        preview.draw(f, chunks[1], &mut app);
                    }
                    ViewMode::Duplicates => {
                        duplicate.draw(f, main_chunks[0], &mut app);
                    }
                    ViewMode::Search | ViewMode::Tasks => {
                        search.draw(f, main_chunks[0], &mut app);
                    }
                }

                action_menu.draw(f, f.area(), &mut app);
                action_form.draw(f, f.area(), &mut app);
                input_box.draw(f, f.area(), &mut app);
                guide_overlay.draw(f, f.area(), &mut app);

                if app.waiting_to_quit {
                    let confirm_area = centered_rect(40, 20, f.area());
                    f.render_widget(Clear, confirm_area);
                    f.render_widget(Paragraph::new("\n Are you sure you want to quit? \n\n (y)es / (n)o ").block(Block::default().borders(Borders::ALL).border_style(Style::default().fg(Color::Red))).alignment(ratatui::layout::Alignment::Center), confirm_area);
                }
            })?;
            should_redraw = false;
        }

        if let Some(tui_event) = event_handler.next().await {
            match tui_event {
                TuiEvent::Input(event) => {
                    should_redraw = true;
                    // Priority 1: Waiting to quit
                    if app.waiting_to_quit {
                        if let Event::Key(key) = &event {
                            match key.code {
                                KeyCode::Char('y') | KeyCode::Char('Y') => break,
                                KeyCode::Char('n') | KeyCode::Char('N') | KeyCode::Esc => app.waiting_to_quit = false,
                                _ => {}
                            }
                        }
                        continue;
                    }

                    // Priority 2: Guide Overlay
                    if app.show_guide_overlay {
                        if let Message::Consume = guide_overlay.handle_event(&event, &mut app).await? {
                            continue;
                        }
                    }

                    // Priority 3: Action Menu
                    if app.action_menu_open {
                        if let Message::Consume = action_menu.handle_event(&event, &mut app).await? {
                            continue;
                        }
                    }

                    // Priority 4: Input Overlays
                    if app.input_mode == InputMode::Action {
                        if let Message::Consume = action_form.handle_event(&event, &mut app).await? {
                            continue;
                        }
                    } else if app.input_mode != InputMode::Normal {
                        if let Message::Consume = input_box.handle_event(&event, &mut app).await? {
                            continue;
                        }
                    }

                    // Priority 5: Focused Component
                    let msg = match app.focus {
                        Focus::Explorer => explorer.handle_event(&event, &mut app).await?,
                        Focus::Preview => preview.handle_event(&event, &mut app).await?,
                        Focus::Terminal => handle_terminal_event(&mut app, &event).await?,
                        Focus::DuplicateGroups | Focus::DuplicatePaths => duplicate.handle_event(&event, &mut app).await?,
                    };

                    match msg {
                        Message::Quit => break,
                        Message::Consume => {}
                        Message::Error(e) => app.error_message = Some(e),
                        _ => {
                            if let Event::Key(key) = &event {
                                if key.modifiers == KeyModifiers::CONTROL && key.code == KeyCode::Char('c') {
                                    app.cancel_task();
                                }
                            }
                        }
                    }
                }
                TuiEvent::Backend(backend_event) => {
                    should_redraw = true;
                    match backend_event {
                        BackendEvent::FileChanged(path) => {
                            if let Some(parent) = path.parent() {
                                if parent == app.current_dir {
                                    let _ = app.refresh().await;
                                }
                            }
                        }
                        BackendEvent::TaskFinished(msg) => {
                            app.error_message = Some(format!("Task Finished: {}", msg));
                        }
                        BackendEvent::PreviewLoaded { path, data } => {
                            app.apply_preview_data(path, data);
                        }
                    }
                }
                TuiEvent::Tick => {
                    // Slideshow logic
                    if app.slideshow_active && app.last_slideshow_tick.elapsed() >= app.slideshow_interval {
                        let _ = app.next_image().await;
                        should_redraw = true;
                    }

                    // Redraw if loading (for progress bar) or terminal is active (for blink/output)
                    if app.is_loading || app.active_terminal.is_some() {
                        should_redraw = true;
                    }
                    // Refresh watcher if dir changed
                    if app.current_dir != last_watched_dir {
                        let _ = event_handler.unwatch(&last_watched_dir);
                        let _ = event_handler.watch(&app.current_dir);
                        last_watched_dir = app.current_dir.clone();
                        should_redraw = true;
                    }
                }
            }
        }
        
        // Terminal Auto-Focus check
        let mut to_remove = None;
        if let Some(path) = app.active_terminal.clone() {
            if let Some(session) = app.terminals.get_mut(&path) {
                if !session.is_alive() {
                    to_remove = Some(path);
                    if let Some(last) = app.tasks.iter_mut().rev().find(|t| matches!(t.data, Some(TaskData::Editor(_)))) {
                        last.status = TaskStatus::Finished;
                    }
                    should_redraw = true;
                }
            }
        }
        if let Some(path) = to_remove { app.terminals.remove(&path); app.active_terminal = None; if app.focus == Focus::Terminal { app.focus = Focus::Explorer; } should_redraw = true; }

        if let Some(ref mut rx) = app.progress_rx { 
            while let Ok(update) = rx.try_recv() { 
                app.current_progress = Some(update.clone()); 
                should_redraw = true;
                match update { 
                    ProgressUpdate::Finished(_, data) => { app.is_loading = false; app.cancel_token = None; if let Some(last) = app.tasks.last_mut() { last.status = TaskStatus::Finished; last.data = data; } } 
                    ProgressUpdate::Error(e) => { app.is_loading = false; app.error_message = Some(e.clone()); app.cancel_token = None; if let Some(last) = app.tasks.last_mut() { last.status = TaskStatus::Error(e); } } 
                    _ => {} 
                } 
            } 
        }
    }
    Ok(())
}


async fn handle_terminal_event(app: &mut App, event: &Event) -> Result<Message> {
    if let Event::Key(key) = event {
        if let Some(path) = app.active_terminal.clone() {
            if let Some(session) = app.terminals.get_mut(&path) {
                match key.code {
                    KeyCode::Char('a') if key.modifiers == KeyModifiers::CONTROL => { app.ctrl_a_active = true; }
                    KeyCode::Char('d') if app.ctrl_a_active => { app.ctrl_a_active = false; app.focus = Focus::Explorer; }
                    KeyCode::Esc => {
                        if let Some(last) = app.esc_timer {
                            if last.elapsed() < std::time::Duration::from_millis(300) { app.focus = Focus::Explorer; }
                            else { app.esc_timer = Some(std::time::Instant::now()); }
                        } else { app.esc_timer = Some(std::time::Instant::now()); }
                    }
                    _ => {
                        app.ctrl_a_active = false;
                        if let Some(input) = key_to_bytes(*key) { let _ = session.send_input(&input); }
                    }
                }
                return Ok(Message::Consume);
            }
        }
    }
    Ok(Message::None)
}

fn key_to_bytes(key: event::KeyEvent) -> Option<Vec<u8>> {
    match key.code {
        KeyCode::Char(c) => {
            if key.modifiers == KeyModifiers::CONTROL {
                let mut b = c as u8;
                if b >= b'a' && b <= b'z' { b -= b'a' - 1; Some(vec![b]) }
                else { Some(vec![b]) }
            } else { Some(vec![c as u8]) }
        }
        KeyCode::Enter => Some(vec![b'\r']),
        KeyCode::Backspace => Some(vec![127]),
        KeyCode::Tab => Some(vec![b'\t']),
        KeyCode::Esc => Some(vec![27]),
        KeyCode::Up => Some(vec![27, b'[', b'A']),
        KeyCode::Down => Some(vec![27, b'[', b'B']),
        KeyCode::Right => Some(vec![27, b'[', b'C']),
        KeyCode::Left => Some(vec![27, b'[', b'D']),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;
    use crate::tui::app::{App, Focus};
    use ratatui::layout::Rect;
    use crossterm::event::{MouseEvent, MouseEventKind, MouseButton, KeyModifiers};

    #[tokio::test]
    async fn test_app_init() -> Result<()> {
        let dir = tempdir()?;
        let db_dir = tempdir()?;
        let db_path = db_dir.path().join("test.db");
        let mut app = App::new(dir.path().to_path_buf(), db_path, None, false).await?;
        app.refresh().await?;
        assert_eq!(app.table_state.selected().is_some(), true);
        Ok(())
    }

    #[tokio::test]
    async fn test_app_mouse_focus() -> Result<()> {
        let dir = tempdir()?;
        let db_dir = tempdir()?;
        let db_path = db_dir.path().join("test.db");
        let mut app = App::new(dir.path().to_path_buf(), db_path, None, false).await?;
        
        app.explorer_area = Rect::new(0, 0, 10, 10);
        app.preview_area = Rect::new(10, 0, 10, 10);
        
        // Click explorer
        app.handle_mouse_event(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: 5,
            row: 5,
            modifiers: KeyModifiers::empty(),
        }).await?;
        assert_eq!(app.focus, Focus::Explorer);
        
        // Click preview
        app.handle_mouse_event(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: 15,
            row: 5,
            modifiers: KeyModifiers::empty(),
        }).await?;
        assert_eq!(app.focus, Focus::Preview);
        
        Ok(())
    }
}
