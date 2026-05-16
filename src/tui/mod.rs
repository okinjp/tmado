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

pub use app::{App, Focus, ViewMode, InputMode, SortBy, TaskStatus, TaskRecord};
use components::Component;
use components::explorer::ExplorerComponent;
use components::preview::PreviewComponent;
use components::status_bar::StatusBarComponent;
use components::action_menu::ActionMenuComponent;
use components::guide_overlay::GuideOverlayComponent;
use components::input_box::InputBoxComponent;
use components::action_form::ActionFormComponent;
use components::duplicate::DuplicateComponent;
use components::search::SearchComponent;
use crate::core::{ProgressUpdate, TaskData, ActionRunner};
use tokio_util::sync::CancellationToken;
use crate::tui::utils::{centered_rect};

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

    let mut explorer = ExplorerComponent::new();
    let mut preview = PreviewComponent::new();
    let mut status_bar = StatusBarComponent::new();
    let mut action_menu = ActionMenuComponent::new();
    let mut guide_overlay = GuideOverlayComponent::new();
    let mut input_box = InputBoxComponent::new();
    let mut action_form = ActionFormComponent::new();
    let mut duplicate = DuplicateComponent::new();
    let mut search = SearchComponent::new();

    loop {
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

        if event::poll(std::time::Duration::from_millis(50))? {
            match event::read()? {
                Event::Mouse(mouse) => {
                    app.handle_mouse_event(mouse).await?;
                }
                Event::Key(key) => {
                    if app.waiting_to_quit { match key.code { KeyCode::Char('y') | KeyCode::Char('Y') => break, KeyCode::Char('n') | KeyCode::Char('N') | KeyCode::Esc => app.waiting_to_quit = false, _ => {} } }
                    else if app.focus == Focus::Terminal && app.active_terminal.is_some() {
                        let path = app.active_terminal.as_ref().unwrap().clone();
                        let session = app.terminals.get_mut(&path).unwrap();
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
                                if let Some(input) = key_to_bytes(key) { let _ = session.send_input(&input); }
                            }
                        }
                    }
                    else if app.focus == Focus::Preview {
                        match key.code {
                            KeyCode::Char('+') | KeyCode::Char('=') => app.zoom_preview(0.1),
                            KeyCode::Char('-') | KeyCode::Char('_') => app.zoom_preview(-0.1),
                            KeyCode::Char('z') => app.zoom_preview(0.1),
                            KeyCode::Char('x') => app.zoom_preview(-0.1),
                            KeyCode::Char('m') => app.cycle_image_scale_mode(),
                            KeyCode::Char('b') => app.cycle_image_background(),
                            KeyCode::Up | KeyCode::Char('k') => app.move_selection(-1),
                            KeyCode::Down | KeyCode::Char('j') => app.move_selection(1),
                            KeyCode::Left | KeyCode::Char('h') => app.move_preview_horizontal(-1),
                            KeyCode::Right | KeyCode::Char('l') => app.move_preview_horizontal(1),
                            KeyCode::Tab => app.toggle_focus(),
                            KeyCode::Esc => { app.focus = Focus::Explorer; }
                            _ => {}
                        }
                    }
                    else if key.modifiers == KeyModifiers::CONTROL && key.code == KeyCode::Char('c') { app.cancel_task(); }
                    else if app.input_mode == InputMode::Action {
                        let field_count = app.action_placeholders.len();
                        match key.code {
                            KeyCode::Tab | KeyCode::Down => { app.action_focus_idx = (app.action_focus_idx + 1) % (field_count + 2); }
                            KeyCode::BackTab | KeyCode::Up => { app.action_focus_idx = if app.action_focus_idx == 0 { field_count + 1 } else { app.action_focus_idx - 1 }; }
                            KeyCode::Enter => {
                                if app.action_focus_idx < field_count { app.action_focus_idx += 1; }
                                else if app.action_focus_idx == field_count { 
                                    if let Err(e) = app.execute_pending_action() { app.error_message = Some(e.to_string()); } 
                                }
                                else { app.input_mode = InputMode::Normal; app.pending_action = None; }
                            }
                            KeyCode::Esc => { app.input_mode = InputMode::Normal; app.pending_action = None; }
                            KeyCode::Char(c) if app.action_focus_idx < field_count => { app.action_inputs[app.action_focus_idx].push(c); }
                            KeyCode::Backspace if app.action_focus_idx < field_count => { app.action_inputs[app.action_focus_idx].pop(); }
                            _ => {}
                        }
                    } else if app.input_mode != InputMode::Normal {
                        match key.code {
                            KeyCode::Enter => { 
                                let mode = app.input_mode; 
                                app.input_mode = InputMode::Normal; 
                                if mode == InputMode::Search { if let Err(e) = app.run_keyword_search().await { app.error_message = Some(e.to_string()); } }
                                else if mode == InputMode::Path {
                                    let path_str = app.input_value.clone();
                                    if let Err(e) = app.navigate_to(&path_str).await {
                                        app.error_message = Some(e.to_string());
                                    }
                                }
                            }
                            KeyCode::Tab if app.input_mode == InputMode::Path => { app.complete_path(); }
                            KeyCode::Esc => { app.input_mode = InputMode::Normal; app.input_value.clear(); }
                            KeyCode::Char(c) => { app.input_value.push(c); app.completions.clear(); }
                            KeyCode::Backspace => { app.input_value.pop(); app.completions.clear(); }
                            _ => {}
                        }
                    }
                    else if app.action_menu_open {
                        match key.code {
                            KeyCode::Esc | KeyCode::Char('q') => { app.action_menu_open = false; app.menu_position = None; }
                            KeyCode::Up | KeyCode::Char('k') => app.move_selection(-1),
                            KeyCode::Down | KeyCode::Char('j') => app.move_selection(1),
                            KeyCode::Enter => {
                                let idx = app.action_menu_state.selected().unwrap_or(0);
                                let action = app.config.actions.get(idx).cloned();
                                app.action_menu_open = false;
                                if let Some(a) = action {
                                    let placeholders = ActionRunner::get_placeholders(&a.command);
                                    if !a.confirm && placeholders.is_empty() {
                                        let selected: Vec<PathBuf> = if app.selected_paths.is_empty() {
                                            app.entries.get(app.table_state.selected().unwrap_or(0)).map(|e| vec![e.path.clone()]).unwrap_or_default()
                                        } else { app.selected_paths.iter().cloned().collect() };
                                        let cmd_str = ActionRunner::format_command(&a.command, &selected, &[]);
                                        let target = app.current_dir.join("__action__");
                                        if let Err(e) = app.start_terminal(target.clone(), &cmd_str, 20, 60) {
                                            app.error_message = Some(e.to_string());
                                        } else {
                                            let task_id = app.tasks.len();
                                            let token = CancellationToken::new();
                                            app.tasks.push(TaskRecord {
                                                id: task_id, description: format!("Action: {}", a.name), status: TaskStatus::Running,
                                                data: Some(TaskData::Editor(target)), timestamp: chrono::Local::now(),
                                                cwd: app.current_dir.clone(), cancel_token: Some(token),
                                            });
                                        }
                                    } else {
                                        app.pending_action = Some(a);
                                        app.action_placeholders = placeholders;
                                        app.action_inputs = vec!["".to_string(); app.action_placeholders.len()];
                                        app.action_focus_idx = 0;
                                        app.input_mode = InputMode::Action;
                                    }
                                }
                            }
                            _ => {}
                        }
                    } else {
                        match key.code {
                            KeyCode::Char('q') => if app.request_quit() { break; },
                            KeyCode::Char('?') => app.toggle_guide_overlay(),
                            KeyCode::Tab => { app.error_message = None; app.toggle_focus(); },
                            KeyCode::Char('a') if app.view_mode == ViewMode::Explorer => { app.action_menu_open = true; app.action_menu_state.select(Some(0)); app.menu_position = None; }
                            KeyCode::Char('g') => { app.input_mode = InputMode::Path; app.input_value = app.current_dir.to_string_lossy().to_string(); app.completions.clear(); }
                            KeyCode::Char('t') => { app.view_mode = ViewMode::Tasks; app.list_state.select(Some(0)); let _ = app.update_preview().await; }
                            KeyCode::Char('r') => { app.jump_to_last_result().await; }
                            KeyCode::Char('e') if app.view_mode == ViewMode::Explorer => { if let Err(e) = app.open_in_editor(20, 60) { app.error_message = Some(e.to_string()); } }
                            KeyCode::Char('s') => { app.error_message = None; app.input_mode = InputMode::Search; app.input_value.clear(); }
                            KeyCode::Char('d') if app.view_mode == ViewMode::Explorer => { app.error_message = None; if let Err(e) = app.run_duplicate_search().await { app.error_message = Some(format!("Search failed: {}", e)); } }
                            KeyCode::Char('n') if app.view_mode == ViewMode::Explorer => { app.sort_by = SortBy::Name; if let Err(e) = app.refresh().await { app.error_message = Some(e.to_string()); } }
                            KeyCode::Char('z') if app.view_mode == ViewMode::Explorer => { app.sort_by = SortBy::Size; if let Err(e) = app.refresh().await { app.error_message = Some(e.to_string()); } }
                            KeyCode::Char('D') if app.view_mode == ViewMode::Explorer => { app.sort_by = SortBy::Date; if let Err(e) = app.refresh().await { app.error_message = Some(e.to_string()); } }
                            KeyCode::Char(' ') => { app.toggle_mark(); let _ = app.update_preview().await; }
                            KeyCode::Char('A') if app.view_mode == ViewMode::Duplicates => { app.mark_all_in_group(); }
                            KeyCode::Char('I') if app.view_mode == ViewMode::Duplicates => { app.invert_marks_in_group(); }
                            KeyCode::Char('N') if app.view_mode == ViewMode::Duplicates => { let _ = app.mark_smart(true).await; }
                            KeyCode::Char('O') if app.view_mode == ViewMode::Duplicates => { let _ = app.mark_smart(false).await; }
                            KeyCode::Char('x') | KeyCode::Char('c') if app.view_mode == ViewMode::Tasks => {
                                let selected = app.list_state.selected().unwrap_or(0);
                                app.cancel_task_at(selected);
                            }
                            KeyCode::Char('x') if !app.marked_paths.is_empty() => { let _ = app.delete_marked().await; }
                            KeyCode::Esc => { 
                                app.error_message = None; 
                                if app.view_mode == ViewMode::Tasks {
                                    app.view_mode = ViewMode::Explorer;
                                    app.focus = Focus::Explorer;
                                    let _ = app.refresh().await;
                                } else if app.is_loading { 
                                    app.cancel_task(); 
                                } else if app.show_help { 
                                    app.show_help = false; 
                                } else { 
                                    app.view_mode = ViewMode::Explorer; 
                                    app.focus = Focus::Explorer; 
                                    let _ = app.refresh().await; 
                                } 
                            }
                            KeyCode::Up | KeyCode::Char('k') => { if key.modifiers == KeyModifiers::SHIFT { app.move_selection(-10); } else { app.move_selection(-1); } app.error_message = None; let _ = app.update_preview().await; }
                            KeyCode::Down | KeyCode::Char('j') => { if key.modifiers == KeyModifiers::SHIFT { app.move_selection(10); } else { app.move_selection(1); } app.error_message = None; let _ = app.update_preview().await; }
                            KeyCode::Char('K') => { app.error_message = None; app.move_selection(-10); let _ = app.update_preview().await; }
                            KeyCode::Char('J') => { app.error_message = None; app.move_selection(10); let _ = app.update_preview().await; }
                            KeyCode::PageUp => { app.error_message = None; app.move_selection(-25); let _ = app.update_preview().await; }
                            KeyCode::PageDown => { app.error_message = None; app.move_selection(25); let _ = app.update_preview().await; }
                            KeyCode::Enter | KeyCode::Right | KeyCode::Char('l') => {
                                app.error_message = None;
                                if app.view_mode == ViewMode::Tasks {
                                    let selected = app.list_state.selected().unwrap_or(0);
                                    let task_info = app.tasks.iter().rev().nth(selected).map(|t| (t.cwd.clone(), t.data.clone()));
                                    if let Some((task_cwd, Some(data))) = task_info {
                                        match data {
                                            TaskData::Duplicates(d) => { app.duplicates = d; app.view_mode = ViewMode::Duplicates; app.focus = Focus::DuplicateGroups; },
                                            TaskData::Search(s) => { app.search_results = s; app.view_mode = ViewMode::Search; app.focus = Focus::Explorer; },
                                            TaskData::Editor(p) => { 
                                                app.current_dir = task_cwd; 
                                                app.view_mode = ViewMode::Explorer;
                                                let _ = app.refresh().await; 
                                                app.active_terminal = Some(p); app.focus = Focus::Terminal; 
                                            }
                                        }
                                        app.list_state.select(Some(0));
                                        let _ = app.update_preview().await;
                                    }
                                } else if app.view_mode == ViewMode::Explorer {
                                    let selected = app.table_state.selected().unwrap_or(0);
                                    if let Some(entry) = app.entries.get(selected).cloned() {
                                        if entry.is_dir {
                                            app.current_dir = entry.path;
                                            app.refresh().await?;
                                        } else {
                                            if let Err(e) = app.open_in_editor(20, 60) { app.error_message = Some(e.to_string()); }
                                        }
                                    }
                                } else if app.view_mode == ViewMode::Search {
                                    let selected = app.list_state.selected().unwrap_or(0);
                                    if let Some(path) = app.search_results.get(selected).cloned() {
                                        if let Some(parent) = path.parent() {
                                            app.current_dir = parent.to_path_buf();
                                            app.view_mode = ViewMode::Explorer;
                                            app.refresh().await?;
                                            if let Some(idx) = app.entries.iter().position(|e| e.path == path) { app.table_state.select(Some(idx)); }
                                            let _ = app.update_preview().await;
                                        }
                                    }
                                }
                            }
                            KeyCode::Backspace | KeyCode::Left | KeyCode::Char('h') if app.view_mode == ViewMode::Explorer => { app.error_message = None; if let Err(e) = app.go_to_parent().await { app.error_message = Some(e.to_string()); } }
                            _ => {}
                        }
                    }
                }
                _ => {}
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
                }
            }
        }
        if let Some(path) = to_remove { app.terminals.remove(&path); app.active_terminal = None; if app.focus == Focus::Terminal { app.focus = Focus::Explorer; } }

        if let Some(ref mut rx) = app.progress_rx { while let Ok(update) = rx.try_recv() { app.current_progress = Some(update.clone()); match update { ProgressUpdate::Finished(_, data) => { app.is_loading = false; app.cancel_token = None; if let Some(last) = app.tasks.last_mut() { last.status = TaskStatus::Finished; last.data = data; } } ProgressUpdate::Error(e) => { app.is_loading = false; app.error_message = Some(e.clone()); app.cancel_token = None; if let Some(last) = app.tasks.last_mut() { last.status = TaskStatus::Error(e); } } _ => {} } } }
    }
    Ok(())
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
