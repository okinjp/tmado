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
mod tasks;
mod preview_service;

pub use app::{App, Focus, ViewMode, InputMode};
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

    let mut event_handler = EventHandler::new(Duration::from_millis(500));
    let _ = event_handler.watch(&app.current_dir);
    let mut last_watched_dir = app.current_dir.clone();
    app.attach_preview_service(event_handler.tx.clone());
    app.update_preview().await?;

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

        let next_event = if let Some(delay) = app.next_tick_delay() {
            tokio::select! {
                event = event_handler.next() => event,
                _ = tokio::time::sleep(delay) => Some(TuiEvent::Tick),
            }
        } else {
            event_handler.next().await
        };
        if let Some(tui_event) = next_event {
            match tui_event {
                TuiEvent::Input(event) => {
                    should_redraw = true;
                    // Priority 0: Global recovery key (Ctrl+]) works in every
                    // state, including terminal/editor focus and modal overlays.
                    if let Event::Key(key) = &event {
                        if is_global_escape(key) {
                            handle_global_escape(&mut app);
                            continue;
                        }
                    }
                    // Esc clears the status/error banner except while a child
                    // terminal/editor owns keyboard input.
                    if clear_error_on_escape(&mut app, &event) {
                        should_redraw = true;
                    }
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

                    // Priority 5: Focused Component (view mode takes precedence over
                    // Focus::Explorer for Search/Tasks and Duplicates).
                    let msg = match (app.view_mode, app.focus) {
                        (ViewMode::Search | ViewMode::Tasks, Focus::Preview) => {
                            preview.handle_event(&event, &mut app).await?
                        }
                        (ViewMode::Search | ViewMode::Tasks, _) => {
                            search.handle_event(&event, &mut app).await?
                        }
                        (ViewMode::Duplicates, Focus::Preview) => {
                            preview.handle_event(&event, &mut app).await?
                        }
                        (ViewMode::Duplicates, _) => {
                            duplicate.handle_event(&event, &mut app).await?
                        }
                        (_, Focus::Terminal) => handle_terminal_event(&mut app, &event).await?,
                        (_, Focus::Preview) => preview.handle_event(&event, &mut app).await?,
                        (_, Focus::Explorer) => explorer.handle_event(&event, &mut app).await?,
                        (_, _) => Message::None,
                    };

                    match msg {
                        Message::Quit => break,
                        Message::Consume => {}
                        Message::Error(e) => app.error_message = Some(e),
                        _ => {
                            if let Event::Key(key) = &event {
                                if key.modifiers == KeyModifiers::CONTROL && key.code == KeyCode::Char('c') {
                                    if app.view_mode == ViewMode::Tasks {
                                        let selected = app.list_state.selected().unwrap_or(0);
                                        app.cancel_task_at(selected);
                                    } else {
                                        app.cancel_task();
                                    }
                                    should_redraw = true;
                                }
                            }
                        }
                    }
                }
                TuiEvent::Backend(backend_event) => {
                    should_redraw = true;
                    match backend_event {
                        BackendEvent::FileChanged(path) => {
                            app.invalidate_preview_cache_for(&path);
                            if let Some(parent) = path.parent() {
                                if parent == app.current_dir {
                                    let _ = app.refresh().await;
                                }
                            }
                        }
                        BackendEvent::PreviewLoaded { request_id, path, data } => {
                            app.apply_preview_event(request_id, path, data);
                        }
                        BackendEvent::PreviewDecoded { request_id, path, result } => {
                            app.apply_decoded_image(request_id, path, result);
                        }
                        BackendEvent::PreviewEncoded { key, result } => {
                            app.apply_encoded_preview(key, result);
                        }
                        BackendEvent::PreviewHighlighted { request_id, path, lines } => {
                            app.apply_highlighted(request_id, path, lines);
                        }
                    }
                }
                TuiEvent::Tick => {
                    // Slideshow logic
                    if app.slideshow_active && app.last_slideshow_tick.elapsed() >= app.slideshow_interval {
                        let _ = app.next_image().await;
                        should_redraw = true;
                    }

                    // Redraw if tasks are active (for progress bar) or a terminal produced output
                    if app.task_manager.running_count() > 0
                        || app.task_manager.queued_count() > 0
                    {
                        should_redraw = true;
                    }
                    if app.active_terminal.is_some() && app.active_terminal_changed() {
                        should_redraw = true;
                    }
                    if app.loading_animation_active() {
                        should_redraw = true;
                    }
                }
            }
        }

        // Refresh watcher if dir changed
        if app.current_dir != last_watched_dir {
            let _ = event_handler.unwatch(&last_watched_dir);
            let _ = event_handler.watch(&app.current_dir);
            last_watched_dir = app.current_dir.clone();
            should_redraw = true;
        }

        if app.tick_tasks().await {
            should_redraw = true;
        }
    }
    Ok(())
}


const DOUBLE_ESC_WINDOW: std::time::Duration = std::time::Duration::from_millis(500);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TerminalKeyAction {
    Forward,
    Detach,
}

fn is_global_escape(key: &event::KeyEvent) -> bool {
    key.modifiers.contains(KeyModifiers::CONTROL)
        && matches!(key.code, KeyCode::Char(']'))
}

fn terminal_key_action(
    key: &event::KeyEvent,
    last_esc: &mut Option<std::time::Instant>,
    now: std::time::Instant,
) -> TerminalKeyAction {
    if key.code == KeyCode::Esc {
        if let Some(last) = *last_esc {
            if now.duration_since(last) <= DOUBLE_ESC_WINDOW {
                *last_esc = None;
                return TerminalKeyAction::Detach;
            }
        }
        *last_esc = Some(now);
        TerminalKeyAction::Forward
    } else {
        // Any other key cancels the double-Esc sequence.
        *last_esc = None;
        TerminalKeyAction::Forward
    }
}

fn detach_terminal(app: &mut App) {
    app.focus = Focus::Explorer;
    app.active_terminal = None;
    app.esc_timer = None;
}

fn clear_error_on_escape(app: &mut App, event: &Event) -> bool {
    if let Event::Key(key) = event {
        if key.code == KeyCode::Esc && app.focus != Focus::Terminal {
            return app.error_message.take().is_some();
        }
    }
    false
}

fn handle_global_escape(app: &mut App) {
    app.waiting_to_quit = false;
    app.error_message = None;
    let had_modal = app.show_guide_overlay
        || app.action_menu_open
        || app.input_mode != InputMode::Normal;
    app.show_guide_overlay = false;
    app.action_menu_open = false;
    app.input_mode = InputMode::Normal;
    app.pending_action = None;
    app.action_inputs.clear();
    app.completions.clear();
    app.completion_index = None;

    if app.focus == Focus::Terminal {
        detach_terminal(app);
        return;
    }
    if had_modal {
        app.focus = Focus::Explorer;
        return;
    }
    if app.focus == Focus::Preview {
        app.focus = Focus::Explorer;
        return;
    }
    if app.view_mode != ViewMode::Explorer {
        app.view_mode = ViewMode::Explorer;
        app.focus = Focus::Explorer;
        return;
    }
    if matches!(app.focus, Focus::DuplicateGroups | Focus::DuplicatePaths) {
        app.focus = Focus::Explorer;
    }
}

async fn handle_terminal_event(app: &mut App, event: &Event) -> Result<Message> {
    if let Event::Key(key) = event {
        if app.active_terminal.is_none() {
            return Ok(Message::None);
        }
        if is_global_escape(key) {
            detach_terminal(app);
            return Ok(Message::Consume);
        }
        match terminal_key_action(key, &mut app.esc_timer, std::time::Instant::now()) {
            TerminalKeyAction::Detach => {
                detach_terminal(app);
            }
            TerminalKeyAction::Forward => {
                if let Some(input) = key_to_bytes(*key) {
                    if let Some(path) = app.active_terminal.as_ref() {
                        if let Some(session) = app.terminals.get_mut(path) {
                            let _ = session.send_input(&input);
                        }
                    }
                }
            }
        }
        return Ok(Message::Consume);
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
            } else { Some(c.to_string().into_bytes()) }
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
    use crate::tui::tasks::TaskStatus;

    #[test]
    fn test_terminal_esc_forward_and_double_esc_detach_logic() {
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        let esc = KeyEvent::new(KeyCode::Esc, KeyModifiers::empty());
        let ctrl_a = KeyEvent::new(KeyCode::Char('a'), KeyModifiers::CONTROL);
        let ctrl_bracket = KeyEvent::new(KeyCode::Char(']'), KeyModifiers::CONTROL);
        let t0 = std::time::Instant::now();
        let mut last = None;

        // First Esc is forwarded immediately.
        assert_eq!(
            terminal_key_action(&esc, &mut last, t0),
            TerminalKeyAction::Forward
        );
        assert_eq!(last, Some(t0));
        assert_eq!(key_to_bytes(esc), Some(vec![27]));

        // Second Esc outside the 500ms window is another normal Esc.
        let t_late = t0 + Duration::from_millis(600);
        assert_eq!(
            terminal_key_action(&esc, &mut last, t_late),
            TerminalKeyAction::Forward
        );
        assert_eq!(last, Some(t_late));

        // Any other key cancels the pending Esc sequence and is forwarded.
        let t_other = t_late + Duration::from_millis(50);
        assert_eq!(
            terminal_key_action(&ctrl_a, &mut last, t_other),
            TerminalKeyAction::Forward
        );
        assert_eq!(last, None);
        assert_eq!(key_to_bytes(ctrl_a), Some(vec![1]));

        // Esc followed quickly by Esc detaches; the second Esc is not forwarded.
        assert_eq!(
            terminal_key_action(&esc, &mut last, t0),
            TerminalKeyAction::Forward
        );
        assert_eq!(
            terminal_key_action(&esc, &mut last, t0 + Duration::from_millis(100)),
            TerminalKeyAction::Detach
        );
        assert_eq!(last, None);

        assert!(is_global_escape(&ctrl_bracket));
        assert!(!is_global_escape(&esc));
    }

    #[tokio::test]
    async fn test_esc_is_forwarded_to_terminal_child() -> Result<()> {
        use crate::core::terminal::TerminalSession;
        use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};

        let dir = tempdir()?;
        let db_dir = tempdir()?;
        let db_path = db_dir.path().join("test.db");
        let output = dir.path().join("esc.bin");
        let cmd = format!(
            "stty raw -echo; dd bs=1 count=1 of='{}' 2>/dev/null",
            output.display()
        );
        let session = TerminalSession::new(&cmd, dir.path(), 5, 20)?;
        let target = dir.path().join("target.txt");
        let mut app = App::new(dir.path().to_path_buf(), db_path, None, false).await?;
        app.terminals.insert(target.clone(), session);
        app.active_terminal = Some(target.clone());
        app.focus = Focus::Terminal;

        // Let the child shell put the PTY into raw mode before sending input.
        tokio::time::sleep(Duration::from_millis(150)).await;
        let esc = Event::Key(KeyEvent::new(KeyCode::Esc, KeyModifiers::empty()));
        handle_terminal_event(&mut app, &esc).await?;

        for _ in 0..200 {
            if std::fs::metadata(&output).map(|m| m.len() >= 1).unwrap_or(false) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(std::fs::read(&output)?, vec![27]);
        assert_eq!(app.focus, Focus::Terminal);
        assert_eq!(app.active_terminal, Some(target));
        Ok(())
    }

    #[tokio::test]
    async fn test_double_esc_and_ctrl_bracket_detach_without_killing_child() -> Result<()> {
        use crate::core::terminal::TerminalSession;
        use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};

        let dir = tempdir()?;
        let db_dir = tempdir()?;
        let db_path = db_dir.path().join("test.db");
        let target = dir.path().join("sleep_target.txt");
        let session = TerminalSession::new("exec sleep 5", dir.path(), 5, 20)?;
        let mut app = App::new(dir.path().to_path_buf(), db_path, None, false).await?;
        app.terminals.insert(target.clone(), session);
        app.active_terminal = Some(target.clone());
        app.focus = Focus::Terminal;

        let esc = Event::Key(KeyEvent::new(KeyCode::Esc, KeyModifiers::empty()));
        handle_terminal_event(&mut app, &esc).await?;
        assert_eq!(app.focus, Focus::Terminal);
        handle_terminal_event(&mut app, &esc).await?;
        assert_eq!(app.focus, Focus::Explorer);
        assert_eq!(app.active_terminal, None);
        assert!(app.terminals.contains_key(&target));

        // Reattach and verify the global Ctrl+] recovery key also detaches.
        app.active_terminal = Some(target.clone());
        app.focus = Focus::Terminal;
        let ctrl_bracket = KeyEvent::new(KeyCode::Char(']'), KeyModifiers::CONTROL);
        assert!(is_global_escape(&ctrl_bracket));
        handle_global_escape(&mut app);
        assert_eq!(app.focus, Focus::Explorer);
        assert_eq!(app.active_terminal, None);
        assert!(app.terminals.contains_key(&target));
        Ok(())
    }

    #[tokio::test]
    async fn test_esc_clears_error_banner_except_when_terminal_focused() -> Result<()> {
        use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};
        let dir = tempdir()?;
        let db_dir = tempdir()?;
        let db_path = db_dir.path().join("test.db");
        let mut app = App::new(dir.path().to_path_buf(), db_path, None, false).await?;
        let esc = Event::Key(KeyEvent::new(KeyCode::Esc, KeyModifiers::empty()));

        app.error_message = Some("Task 'x' cancelled".to_string());
        assert!(clear_error_on_escape(&mut app, &esc));
        assert!(app.error_message.is_none());

        // Esc in terminal focus must be forwarded, not consumed to clear UI.
        app.focus = Focus::Terminal;
        app.error_message = Some("banner".to_string());
        assert!(!clear_error_on_escape(&mut app, &esc));
        assert!(app.error_message.is_some());

        // Other keys do not clear it.
        app.focus = Focus::Explorer;
        let other = Event::Key(KeyEvent::new(KeyCode::Char('x'), KeyModifiers::NONE));
        assert!(!clear_error_on_escape(&mut app, &other));
        assert!(app.error_message.is_some());
        Ok(())
    }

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

    async fn wait_for_all_tasks(app: &mut App) {
        for _ in 0..300 {
            app.tick_tasks().await;
            let all_done = app
                .task_manager
                .tasks()
                .iter()
                .all(|t| t.status.is_terminal());
            if all_done {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        panic!("tasks did not finish in time");
    }

    #[tokio::test]
    async fn test_parallel_scan_tasks_and_dedup() -> Result<()> {
        let dir = tempdir()?;
        let db_dir = tempdir()?;
        let db_path = db_dir.path().join("test.db");
        std::fs::write(dir.path().join("a.txt"), "needle one")?;
        std::fs::write(dir.path().join("b.txt"), "needle two")?;

        let mut app = App::new(dir.path().to_path_buf(), db_path, None, false).await?;
        app.input_value = "needle one".to_string();
        app.run_keyword_search().await?;
        assert_eq!(app.task_manager.tasks().len(), 1);
        assert_eq!(app.task_manager.tasks()[0].status, TaskStatus::Running);

        app.run_keyword_search().await?;
        assert_eq!(app.task_manager.tasks().len(), 1);
        assert!(app.error_message.as_deref().unwrap_or("").contains("already"));

        app.error_message = None;
        app.input_value = "needle two".to_string();
        app.run_keyword_search().await?;
        assert_eq!(app.task_manager.tasks().len(), 2);
        assert_eq!(app.task_manager.running_count(), 2);

        wait_for_all_tasks(&mut app).await;
        assert_eq!(app.task_manager.tasks()[0].status, TaskStatus::Finished);
        assert_eq!(app.task_manager.tasks()[1].status, TaskStatus::Finished);
        Ok(())
    }

    #[tokio::test]
    async fn test_scan_task_concurrency_limit_queues() -> Result<()> {
        let dir = tempdir()?;
        let db_dir = tempdir()?;
        let db_path = db_dir.path().join("test.db");
        let config_path = db_dir.path().join("dd4x.toml");
        std::fs::write(&config_path, "[tasks]\nmax_concurrent = 1\n")?;
        std::fs::write(dir.path().join("a.txt"), "needle one")?;

        let mut app = App::new(dir.path().to_path_buf(), db_path, Some(config_path), false).await?;
        app.input_value = "needle one".to_string();
        app.run_keyword_search().await?;
        app.input_value = "missing".to_string();
        app.run_keyword_search().await?;

        assert_eq!(app.task_manager.tasks()[0].status, TaskStatus::Running);
        assert_eq!(app.task_manager.tasks()[1].status, TaskStatus::Queued);

        wait_for_all_tasks(&mut app).await;
        assert_eq!(app.task_manager.tasks()[0].status, TaskStatus::Finished);
        assert_eq!(app.task_manager.tasks()[1].status, TaskStatus::Finished);
        Ok(())
    }

    #[tokio::test]
    async fn test_terminal_task_lifecycle_and_cancel() -> Result<()> {
        use crate::tui::tasks::TaskKind;
        let dir = tempdir()?;
        let db_dir = tempdir()?;
        let db_path = db_dir.path().join("test.db");
        std::fs::write(dir.path().join("a.txt"), "data")?;
        let mut app = App::new(dir.path().to_path_buf(), db_path, None, false).await?;
        app.refresh().await?;
        app.config.editor_command = Some("sh -c 'exit 0' sh".to_string());
        app.open_in_editor()?;
        assert_eq!(app.task_manager.tasks().len(), 1);
        let id = app.task_manager.tasks()[0].id;
        let target = match &app.task_manager.tasks()[0].kind {
            TaskKind::Terminal { path, .. } => path.clone(),
            other => panic!("unexpected task kind: {:?}", other),
        };
        assert_eq!(app.task_manager.tasks()[0].status, TaskStatus::Running);
        assert_eq!(app.focus, Focus::Terminal);
        let mut finished = false;
        for _ in 0..300 {
            app.tick_tasks().await;
            if app.task_manager.get(id).unwrap().status.is_terminal() {
                finished = true;
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert!(finished);
        assert_eq!(app.task_manager.get(id).unwrap().status, TaskStatus::Finished);
        assert!(!app.terminals.contains_key(&target));

        // Cancel a long-running terminal task.
        let target2 = dir.path().join("b.txt");
        std::fs::write(&target2, "data2")?;
        app.refresh().await?;
        app.config.editor_command = Some("sh -c 'sleep 5' sh".to_string());
        if let Some(idx) = app.entries.iter().position(|e| e.path == target2) {
            app.table_state.select(Some(idx));
        }
        app.open_in_editor()?;
        let running = app
            .task_manager
            .tasks()
            .iter()
            .rev()
            .find(|t| t.status == TaskStatus::Running)
            .unwrap()
            .id;
        app.cancel_task_by_id(running);
        assert_eq!(app.task_manager.get(running).unwrap().status, TaskStatus::Cancelled);
        Ok(())
    }

    #[tokio::test]
    async fn test_delete_marked_deletes_explorer_selection() -> Result<()> {
        let dir = tempdir()?;
        let db_dir = tempdir()?;
        let db_path = db_dir.path().join("test.db");
        let file_path = dir.path().join("remove_me.txt");
        std::fs::write(&file_path, b"data")?;

        let mut app = App::new(dir.path().to_path_buf(), db_path, None, false).await?;
        app.refresh().await?;
        app.selected_paths.insert(file_path.clone());
        app.delete_marked().await?;

        assert!(!file_path.exists());
        assert!(app.selected_paths.is_empty());
        assert!(app.error_message.as_deref().unwrap_or("").contains("Deleted 1"));
        Ok(())
    }

    #[tokio::test]
    async fn test_mouse_click_selects_file() -> Result<()> {
        let dir = tempdir()?;
        let db_dir = tempdir()?;
        let db_path = db_dir.path().join("test.db");
        std::fs::write(dir.path().join("a.txt"), "hello a")?;
        std::fs::write(dir.path().join("b.txt"), "hello b")?;

        let mut app = App::new(dir.path().to_path_buf(), db_path, None, false).await?;
        app.explorer_area = Rect::new(0, 0, 40, 20);
        app.preview_area = Rect::new(40, 0, 60, 20);
        app.handle_mouse_event(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: 3,
            row: 4,
            modifiers: KeyModifiers::empty(),
        }).await?;
        assert_eq!(app.table_state.selected(), Some(2));
        assert_eq!(app.focus, Focus::Explorer);
        Ok(())
    }

    #[tokio::test]
    async fn test_iterm2_and_halfblocks_image_preview_render() -> Result<()> {
        use ratatui::backend::TestBackend;
        use ratatui::widgets::{Block, Borders};
        use ratatui_image::picker::ProtocolType;
        use crate::tui::events::PreviewData;

        let dir = tempdir()?;
        let db_dir = tempdir()?;
        let db_path = db_dir.path().join("test.db");
        let image_path = dir.path().join("a.png");
        let mut png = image::RgbaImage::new(8, 8);
        for (x, y, pixel) in png.enumerate_pixels_mut() {
            *pixel = image::Rgba([(x * 30) as u8, (y * 30) as u8, 128, 255]);
        }
        png.save(&image_path)?;
        let dyn_img = image::open(&image_path)?;

        let mut app = App::new(dir.path().to_path_buf(), db_path, None, false).await?;
        app.refresh().await?;

        // Halfblocks
        app.picker = Some(ratatui_image::picker::Picker::halfblocks());
        app.preview_protocol = Some("Halfblocks");
        app.apply_preview_data(image_path.clone(), PreviewData::Image(dyn_img.clone()));
        assert!(app.has_image_preview());
        let mut terminal = ratatui::Terminal::new(TestBackend::new(80, 24))?;
        terminal.draw(|f| {
            app.render_image_preview(f, Rect::new(0, 0, 60, 20), Block::default().borders(Borders::ALL));
        })?;
        let symbols: String = terminal.backend().buffer().content().iter().map(|c| c.symbol()).collect();
        assert!(symbols.contains('▀') || symbols.contains('▄'));

        // iTerm2
        let mut picker = ratatui_image::picker::Picker::halfblocks();
        picker.set_protocol_type(ProtocolType::Iterm2);
        app.picker = Some(picker);
        app.preview_protocol = Some("iTerm2");
        app.apply_preview_data(image_path.clone(), PreviewData::Image(dyn_img));
        let mut terminal = ratatui::Terminal::new(TestBackend::new(80, 24))?;
        terminal.draw(|f| {
            app.render_image_preview(f, Rect::new(0, 0, 60, 20), Block::default().borders(Borders::ALL));
        })?;
        let symbols: String = terminal.backend().buffer().content().iter().map(|c| c.symbol()).collect();
        assert!(symbols.contains("\x1b]1337;File=inline=1;"));
        Ok(())
    }

    #[tokio::test]
    async fn test_zoom_pan_and_scale_controls() -> Result<()> {
        let dir = tempdir()?;
        let db_dir = tempdir()?;
        let db_path = db_dir.path().join("test.db");
        let image_path = dir.path().join("a.png");
        image::RgbaImage::from_pixel(4, 4, image::Rgba([1, 2, 3, 255])).save(&image_path)?;
        let dyn_img = image::open(&image_path)?;
        let mut app = App::new(dir.path().to_path_buf(), db_path, None, false).await?;
        app.refresh().await?;
        app.apply_preview_data(image_path, crate::tui::events::PreviewData::Image(dyn_img));
        app.focus = Focus::Preview;
        app.zoom_preview(0.1);
        assert!((app.preview_zoom - 1.1).abs() < 0.001);
        app.zoom_preview(100.0);
        assert_eq!(app.preview_zoom, 10.0);
        app.zoom_preview(-100.0);
        assert_eq!(app.preview_zoom, 1.0);
        app.preview_zoom = 4.0;
        app.preview_area = Rect::new(0, 0, 60, 20);
        app.move_preview_horizontal(2);
        assert_ne!(app.preview_pan.0, 0);
        let (max_x, max_y) = app.preview_pan_bounds();
        app.preview_pan = (9999, -9999);
        app.zoom_preview(0.0);
        assert_eq!(app.preview_pan, (max_x, -max_y));
        let old = app.image_scale_mode;
        app.cycle_image_scale_mode();
        assert_ne!(app.image_scale_mode, old);
        app.cycle_image_background();
        Ok(())
    }

    #[test]
    fn test_syntax_highlighting_produces_styled_lines() {
        let syntax_set = syntect::parsing::SyntaxSet::load_defaults_newlines();
        let theme_set = syntect::highlighting::ThemeSet::load_defaults();
        let lines = App::highlight_content(
            &syntax_set,
            &theme_set,
            std::path::Path::new("main.rs"),
            "fn main() {}\n",
        );
        assert!(!lines.is_empty());
        assert!(lines.iter().flat_map(|l| l.spans.iter()).any(|s| s.style.fg.is_some()));
    }

    #[test]
    fn test_visual_fixture_images_render_with_halfblocks() -> Result<()> {
        use ratatui::buffer::Buffer;
        use ratatui::widgets::StatefulWidget;
        let fixture_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/visual");
        let picker = ratatui_image::picker::Picker::halfblocks();
        let area = Rect::new(0, 0, 60, 20);
        let mut image_count = 0;
        for entry in std::fs::read_dir(&fixture_dir)? {
            let path = entry?.path();
            let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("").to_lowercase();
            if !["png", "jpg", "jpeg", "gif", "webp"].contains(&ext.as_str()) { continue; }
            assert!(std::fs::metadata(&path)?.len() < 1_048_576);
            let image = image::open(&path)?;
            let mut protocol = picker.new_resize_protocol(image);
            let mut buffer = Buffer::empty(area);
            StatefulWidget::render(ratatui_image::StatefulImage::default(), area, &mut buffer, &mut protocol);
            let symbols: String = buffer.content().iter().map(|c| c.symbol()).collect();
            assert!(symbols.contains('▀'), "no Halfblocks output for {:?}", path);
            image_count += 1;
        }
        assert!(image_count >= 9);
        Ok(())
    }

    #[tokio::test]
    async fn test_image_preview_fills_frame_and_zooms() -> Result<()> {
        use ratatui::backend::TestBackend;
        use ratatui::widgets::{Block, Borders};
        use crate::tui::events::PreviewData;

        let dir = tempdir()?;
        let db_dir = tempdir()?;
        let db_path = db_dir.path().join("test.db");
        let image_path = dir.path().join("a.png");
        // Small 64x48 image that must be scaled up to fill the preview frame.
        let mut png = image::RgbaImage::new(64, 48);
        for (x, y, pixel) in png.enumerate_pixels_mut() {
            *pixel = image::Rgba([(x * 4) as u8, (y * 5) as u8, 120, 255]);
        }
        png.save(&image_path)?;
        let dyn_img = image::open(&image_path)?;

        let mut app = App::new(dir.path().to_path_buf(), db_path, None, false).await?;
        app.picker = Some(ratatui_image::picker::Picker::halfblocks());
        app.refresh().await?;
        app.apply_preview_data(image_path, PreviewData::Image(dyn_img));

        let inner = Rect::new(0, 0, 58, 18);
        let mut terminal = ratatui::Terminal::new(TestBackend::new(60, 20))?;
        let mut render = |app: &mut App| -> Result<Rect> {
            terminal.draw(|f| {
                app.render_image_preview(f, Rect::new(0, 0, 60, 20), Block::default().borders(Borders::ALL));
            })?;
            app.preview_image
                .as_ref()
                .map(|p| p.area())
                .ok_or_else(|| anyhow::anyhow!("no protocol rendered"))
        };

        let fitted = render(&mut app)?;
        // Aspect-fit image must fill at least one dimension of the preview frame.
        assert!(
            fitted.width >= inner.width - 1 || fitted.height >= inner.height - 1,
            "image was not scaled to fill preview: {:?}",
            fitted
        );

        app.focus = Focus::Preview;
        app.zoom_preview(0.5);
        let zoomed = render(&mut app)?;
        assert!(
            zoomed.width >= fitted.width && zoomed.height >= fitted.height,
            "zoom did not enlarge image: fitted={:?}, zoomed={:?}",
            fitted,
            zoomed
        );
        assert!(
            zoomed.width >= inner.width - 1 && zoomed.height >= inner.height - 1,
            "zoomed image should fill the frame: {:?}",
            zoomed
        );
        Ok(())
    }

    #[tokio::test]
    async fn test_open_task_at_restores_terminal_focus() -> Result<()> {
        use crate::tui::tasks::TaskKind;
        let dir = tempdir()?;
        let db_dir = tempdir()?;
        let db_path = db_dir.path().join("test.db");
        std::fs::write(dir.path().join("a.txt"), "data")?;
        let mut app = App::new(dir.path().to_path_buf(), db_path, None, false).await?;
        app.refresh().await?;
        app.config.editor_command = Some("sh -c 'sleep 5' sh".to_string());
        app.open_in_editor()?;
        let task_id = app.task_manager.tasks()[0].id;
        let path = match &app.task_manager.tasks()[0].kind {
            TaskKind::Terminal { path, .. } => path.clone(),
            other => panic!("unexpected kind: {:?}", other),
        };
        app.view_mode = ViewMode::Tasks;
        app.list_state.select(Some(0));
        app.open_task_at(0).await;
        assert_eq!(app.view_mode, ViewMode::Explorer);
        assert_eq!(app.focus, Focus::Terminal);
        assert_eq!(app.active_terminal, Some(path));
        app.cancel_task_by_id(task_id);
        Ok(())
    }

    #[tokio::test]
    async fn test_hidden_files_respect_show_hidden() -> Result<()> {
        let dir = tempdir()?;
        let db_dir = tempdir()?;
        let db_path = db_dir.path().join("test.db");
        std::fs::write(dir.path().join(".hidden"), "secret")?;
        std::fs::write(dir.path().join("visible.txt"), "public")?;
        let mut app = App::new(dir.path().to_path_buf(), db_path, None, false).await?;
        app.refresh().await?;
        assert!(app.entries.iter().all(|e| e.path.file_name().and_then(|n| n.to_str()) != Some(".hidden")));

        app.config.show_hidden = true;
        app.refresh().await?;
        assert!(app.entries.iter().any(|e| e.path.file_name().and_then(|n| n.to_str()) == Some(".hidden")));
        Ok(())
    }

    async fn dispatch_preview_event(app: &mut App, event: BackendEvent) {
        match event {
            BackendEvent::PreviewLoaded { request_id, path, data } => {
                app.apply_preview_event(request_id, path, data);
            }
            BackendEvent::PreviewDecoded { request_id, path, result } => {
                app.apply_decoded_image(request_id, path, result);
            }
            BackendEvent::PreviewEncoded { key, result } => {
                app.apply_encoded_preview(key, result);
            }
            BackendEvent::PreviewHighlighted { request_id, path, lines } => {
                app.apply_highlighted(request_id, path, lines);
            }
            BackendEvent::FileChanged(_) => {}
        }
    }

    async fn wait_for_preview(
        app: &mut App,
        rx: &mut tokio::sync::mpsc::Receiver<TuiEvent>,
        mut predicate: impl FnMut(&App) -> bool,
    ) -> Result<()> {
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            if predicate(app) {
                return Ok(());
            }
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                anyhow::bail!("timed out waiting for preview event");
            }
            match tokio::time::timeout(remaining, rx.recv()).await {
                Ok(Some(TuiEvent::Backend(event))) => dispatch_preview_event(app, event).await,
                Ok(Some(_)) | Err(_) => {}
                Ok(None) => anyhow::bail!("preview event channel closed"),
            }
        }
    }

    fn select_path(app: &mut App, path: &std::path::Path) {
        if let Some(idx) = app.entries.iter().position(|e| e.path == path) {
            app.table_state.select(Some(idx));
        }
    }

    #[tokio::test]
    async fn test_async_preview_worker_and_nonblocking_zoom() -> Result<()> {
        use ratatui::backend::TestBackend;
        use ratatui::widgets::{Block, Borders};

        let dir = tempdir()?;
        let db_dir = tempdir()?;
        let db_path = db_dir.path().join("test.db");
        let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/visual/photo_mona_lisa.jpg");
        let image_path = dir.path().join("photo.jpg");
        std::fs::copy(&fixture, &image_path)?;

        let mut app = App::new(dir.path().to_path_buf(), db_path, None, false).await?;
        app.config.preview.delay_ms = 0;
        app.config.preview.loading_animation = false;
        app.picker = Some(ratatui_image::picker::Picker::halfblocks());
        app.preview_protocol = Some("Halfblocks");
        let (tx, mut rx) = tokio::sync::mpsc::channel(100);
        app.attach_preview_service(tx);
        select_path(&mut app, &image_path);
        app.update_preview().await?;
        assert!(app.preview_loading.is_some());

        wait_for_preview(&mut app, &mut rx, |app| app.original_image.is_some()).await?;
        assert!(app.has_image_preview());
        assert!(app.preview_loading.is_some(), "placeholder should remain until encode completes");

        let mut terminal = ratatui::Terminal::new(TestBackend::new(60, 20))?;
        let started = std::time::Instant::now();
        terminal.draw(|f| {
            app.render_image_preview(
                f,
                Rect::new(0, 0, 60, 20),
                Block::default().borders(Borders::ALL),
            );
        })?;
        assert!(app.preview_pending_key.is_some());
        assert!(
            started.elapsed() < std::time::Duration::from_millis(150),
            "rendering must not block on image encoding: {:?}",
            started.elapsed()
        );

        wait_for_preview(&mut app, &mut rx, |app| {
            app.preview_image.is_some() && app.preview_pending_key.is_none()
        })
        .await?;
        assert!(app.preview_loading.is_none());
        let first_key = app.preview_render_key.unwrap();

        app.focus = Focus::Preview;
        app.zoom_preview(0.1);
        let started = std::time::Instant::now();
        terminal.draw(|f| {
            app.render_image_preview(
                f,
                Rect::new(0, 0, 60, 20),
                Block::default().borders(Borders::ALL),
            );
        })?;
        assert!(app.preview_pending_key.is_some());
        assert_ne!(app.preview_render_key, Some(app.preview_pending_key.unwrap()));
        assert!(
            started.elapsed() < std::time::Duration::from_millis(150),
            "zoom render must not block on encoding: {:?}",
            started.elapsed()
        );
        assert_eq!(app.preview_render_key, Some(first_key));

        wait_for_preview(&mut app, &mut rx, |app| {
            app.preview_pending_key.is_none() && app.preview_render_key != Some(first_key)
        })
        .await?;
        assert!(app.preview_image.is_some());
        let encoded_before = app.service_stats_for_test().encoded;
        assert!(encoded_before >= 2);

        // Returning to a previously encoded state hits the encoded-protocol LRU.
        app.preview_zoom = 1.0;
        terminal.draw(|f| {
            app.render_image_preview(
                f,
                Rect::new(0, 0, 60, 20),
                Block::default().borders(Borders::ALL),
            );
        })?;
        assert_eq!(app.preview_render_key, Some(first_key));
        assert!(app.preview_pending_key.is_none());
        assert_eq!(app.service_stats_for_test().encoded, encoded_before);
        Ok(())
    }

    #[tokio::test]
    async fn test_preview_delay_skips_intermediate_images_and_prefetches_neighbors() -> Result<()> {
        let dir = tempdir()?;
        let db_dir = tempdir()?;
        let db_path = db_dir.path().join("test.db");
        let make_png = |name: &str, color: [u8; 4]| -> Result<PathBuf> {
            let path = dir.path().join(name);
            image::RgbaImage::from_pixel(32, 24, image::Rgba(color)).save(&path)?;
            Ok(path)
        };
        let img1 = make_png("01.png", [255, 0, 0, 255])?;
        let img2 = make_png("02.png", [0, 255, 0, 255])?;
        let img3 = make_png("03.png", [0, 0, 255, 255])?;

        let mut app = App::new(dir.path().to_path_buf(), db_path, None, false).await?;
        app.config.preview.delay_ms = 80;
        app.config.preview.loading_animation = false;
        app.config.preview.prefetch_neighbors = 2;
        app.config.preview.prefetch_idle_delay_ms = 10;
        app.picker = Some(ratatui_image::picker::Picker::halfblocks());
        let (tx, mut rx) = tokio::sync::mpsc::channel(100);
        app.attach_preview_service(tx);

        // Move away before the delay expires: the first image must never decode.
        select_path(&mut app, &img1);
        app.update_preview().await?;
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        select_path(&mut app, &img3);
        app.update_preview().await?;
        wait_for_preview(&mut app, &mut rx, |app| app.original_image.is_some()).await?;
        assert_eq!(app.service_stats_for_test().decoded, 1);
        assert_eq!(app.current_preview_path().as_deref(), Some(img3.as_path()));

        // Prefetch neighbors after the encode completes.
        let mut terminal = ratatui::Terminal::new(ratatui::backend::TestBackend::new(60, 20))?;
        terminal.draw(|f| {
            app.render_image_preview(
                f,
                Rect::new(0, 0, 60, 20),
                ratatui::widgets::Block::default().borders(ratatui::widgets::Borders::ALL),
            );
        })?;
        wait_for_preview(&mut app, &mut rx, |app| app.preview_image.is_some()).await?;

        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            if app.service_stats_for_test().prefetched >= 2
                && app.preview_service.as_ref().map(|s| s.cache_entries()).unwrap_or(0) >= 3
            {
                break;
            }
            if tokio::time::Instant::now() >= deadline {
                anyhow::bail!("prefetch did not complete");
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        let decoded_before = app.service_stats_for_test().decoded;

        // img1 was prefetched: selecting it should hit the cache without decoding.
        select_path(&mut app, &img1);
        app.update_preview().await?;
        wait_for_preview(&mut app, &mut rx, |app| {
            app.original_image.is_some()
                && app
                    .current_preview_path()
                    .map(|p| p == img1)
                    .unwrap_or(false)
        })
        .await?;
        let stats = app.service_stats_for_test();
        assert_eq!(stats.decoded, decoded_before);
        assert!(stats.cache_hits >= 1);
        let _ = img2;
        Ok(())
    }

    #[tokio::test]
    async fn test_prefetch_skips_large_files() -> Result<()> {
        use ratatui::backend::TestBackend;
        use ratatui::widgets::{Block, Borders};

        let dir = tempdir()?;
        let db_dir = tempdir()?;
        let db_path = db_dir.path().join("test.db");
        let small = dir.path().join("01_small.png");
        image::RgbaImage::from_pixel(16, 16, image::Rgba([10, 20, 30, 255])).save(&small)?;
        let large = dir.path().join("02_large.png");
        let large_file = std::fs::File::create(&large)?;
        large_file.set_len(8 * 1024 * 1024 + 1)?;

        let mut app = App::new(dir.path().to_path_buf(), db_path, None, false).await?;
        app.config.preview.delay_ms = 0;
        app.config.preview.loading_animation = false;
        app.config.preview.prefetch_neighbors = 1;
        app.config.preview.prefetch_idle_delay_ms = 0;
        app.config.preview.encode_delay_ms = 0;
        app.picker = Some(ratatui_image::picker::Picker::halfblocks());
        let (tx, mut rx) = tokio::sync::mpsc::channel(100);
        app.attach_preview_service(tx);
        select_path(&mut app, &small);
        app.update_preview().await?;
        wait_for_preview(&mut app, &mut rx, |app| app.original_image.is_some()).await?;
        let mut terminal = ratatui::Terminal::new(TestBackend::new(60, 20))?;
        terminal.draw(|f| {
            app.render_image_preview(
                f,
                Rect::new(0, 0, 60, 20),
                Block::default().borders(Borders::ALL),
            );
        })?;
        wait_for_preview(&mut app, &mut rx, |app| {
            app.preview_image.is_some() && app.preview_pending_key.is_none()
        })
        .await?;
        tokio::time::sleep(std::time::Duration::from_millis(80)).await;
        assert_eq!(app.service_stats_for_test().prefetched, 0);
        assert_eq!(
            app.preview_service.as_ref().unwrap().cache_entries(),
            1,
            "large neighbor must not be prefetched"
        );
        Ok(())
    }

    #[tokio::test]
    async fn test_loading_placeholder_and_animation_setting() -> Result<()> {
        use ratatui::backend::TestBackend;
        use ratatui::widgets::{Block, Borders};

        let dir = tempdir()?;
        let db_dir = tempdir()?;
        let db_path = db_dir.path().join("test.db");
        let image_path = dir.path().join("loading_me.png");
        image::RgbaImage::from_pixel(8, 8, image::Rgba([1, 2, 3, 255])).save(&image_path)?;
        let mut app = App::new(dir.path().to_path_buf(), db_path, None, false).await?;
        app.config.preview.loading_animation = false;
        app.preview_loading = Some(crate::tui::app::PreviewLoading {
            path: image_path.clone(),
            started_at: std::time::Instant::now(),
        });
        let expected = format!("Loading {}", image_path.display());
        assert_eq!(app.loading_text().as_deref(), Some(expected.as_str()));
        assert!(app.next_tick_delay().is_none());

        let mut terminal = ratatui::Terminal::new(TestBackend::new(60, 12))?;
        terminal.draw(|f| {
            app.render_image_preview(
                f,
                Rect::new(0, 0, 60, 12),
                Block::default().borders(Borders::ALL),
            );
        })?;
        let symbols: String = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|c| c.symbol())
            .collect();
        assert!(symbols.contains("Loading"));
        assert!(symbols.contains("loading_me.png"));

        app.config.preview.loading_animation = true;
        assert!(app.next_tick_delay().is_some());
        let text = app.loading_text().unwrap();
        assert!(text.ends_with(&format!("Loading {}", image_path.display())));
        assert!(["| Loading", "/ Loading", "- Loading", "\\ Loading"].iter().any(|p| text.starts_with(p)));
        Ok(())
    }

    #[tokio::test]
    async fn test_explorer_draws_visible_rows_with_offset() -> Result<()> {
        use ratatui::backend::TestBackend;
        use crate::tui::components::{explorer::ExplorerComponent, Component};

        let dir = tempdir()?;
        let db_dir = tempdir()?;
        let db_path = db_dir.path().join("test.db");
        for i in 0..40 {
            std::fs::write(dir.path().join(format!("file_{:02}.txt", i)), b"x")?;
        }
        let mut app = App::new(dir.path().to_path_buf(), db_path, None, false).await?;
        let idx = app
            .entries
            .iter()
            .position(|e| e.path.file_name().and_then(|n| n.to_str()) == Some("file_35.txt"))
            .expect("file entry");
        app.table_state.select(Some(idx));
        let mut explorer = ExplorerComponent::new();
        let area = Rect::new(0, 0, 60, 12);
        let mut terminal = ratatui::Terminal::new(TestBackend::new(60, 12))?;
        terminal.draw(|f| explorer.draw(f, area, &mut app))?;
        assert!(app.table_state.offset() > 0);
        let symbols: String = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|c| c.symbol())
            .collect();
        assert!(symbols.contains("file_35.txt"));
        Ok(())
    }

    #[tokio::test]
    async fn test_wheel_in_preview_pans_without_reloading() -> Result<()> {
        use crossterm::event::{MouseButton, MouseEvent, MouseEventKind, KeyModifiers};
        let dir = tempdir()?;
        let db_dir = tempdir()?;
        let db_path = db_dir.path().join("test.db");
        let image_path = dir.path().join("photo.png");
        image::RgbaImage::from_pixel(32, 32, image::Rgba([10, 20, 30, 255]))
            .save(&image_path)?;
        let mut app = App::new(dir.path().to_path_buf(), db_path, None, false).await?;
        app.picker = Some(ratatui_image::picker::Picker::halfblocks());
        app.refresh().await?;
        app.apply_preview_data(
            image_path,
            crate::tui::events::PreviewData::Image(image::open(dir.path().join("photo.png"))?),
        );
        app.focus = Focus::Preview;
        app.preview_area = Rect::new(40, 0, 60, 20);
        app.preview_zoom = 3.0;
        let generation = app.preview_generation;
        let old_pan = app.preview_pan;
        app.handle_mouse_event(MouseEvent {
            kind: MouseEventKind::ScrollDown,
            column: 50,
            row: 5,
            modifiers: KeyModifiers::empty(),
        })
        .await?;
        assert_ne!(app.preview_pan.1, old_pan.1);
        assert_eq!(app.preview_zoom, 3.0);
        assert_eq!(app.preview_generation, generation);
        assert!(app.original_image.is_some());
        assert!(app.preview_loading.is_none());

        // Text preview scrolling also must not reload the preview.
        app.original_image = None;
        app.preview_content = "line1\nline2\nline3\nline4".to_string();
        app.preview_lines = vec![ratatui::text::Line::from("line1")];
        app.preview_paragraph_cache = None;
        app.preview_scroll = 0;
        app.handle_mouse_event(MouseEvent {
            kind: MouseEventKind::ScrollDown,
            column: 50,
            row: 5,
            modifiers: KeyModifiers::empty(),
        })
        .await?;
        assert!(app.preview_scroll > 0);
        assert!(app.preview_content.starts_with("line1"));
        let _ = MouseButton::Left;
        Ok(())
    }

    #[tokio::test]
    async fn test_syntax_highlight_runs_in_worker() -> Result<()> {
        let dir = tempdir()?;
        let db_dir = tempdir()?;
        let db_path = db_dir.path().join("test.db");
        let file_path = dir.path().join("main.rs");
        std::fs::write(&file_path, "fn main() { println!(\"hi\"); }\n")?;
        let mut app = App::new(dir.path().to_path_buf(), db_path, None, false).await?;
        app.config.preview.delay_ms = 0;
        app.config.preview.loading_animation = false;
        let (tx, mut rx) = tokio::sync::mpsc::channel(100);
        app.attach_preview_service(tx);
        select_path(&mut app, &file_path);
        app.update_preview().await?;
        wait_for_preview(&mut app, &mut rx, |app| {
            !app.preview_lines.is_empty() && app.preview_loading.is_none()
        })
        .await?;
        assert!(app
            .preview_lines
            .iter()
            .flat_map(|l| l.spans.iter())
            .any(|s| s.style.fg.is_some()));
        assert_eq!(app.service_stats_for_test().highlighted, 1);
        Ok(())
    }

    #[tokio::test]
    #[ignore = "manual performance comparison benchmark"]
    async fn bench_preview_speed_comparison() -> Result<()> {
        use std::time::Instant;
        use ratatui::backend::TestBackend;
        use ratatui::widgets::{Block, Borders};
        use crate::tui::events::{BackendEvent, PreviewData, TuiEvent};
        use crate::core::config::PreviewSettings;
        use crate::tui::preview_service::{
            build_decode_request, DecodeKind, HighlightRequest, ImageCacheKey, PreviewService,
        };

        async fn recv_backend_event(
            rx: &mut tokio::sync::mpsc::Receiver<TuiEvent>,
        ) -> Option<BackendEvent> {
            loop {
                match rx.recv().await {
                    Some(TuiEvent::Backend(event)) => return Some(event),
                    Some(_) => continue,
                    None => return None,
                }
            }
        }

        let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/visual/photo_mona_lisa.jpg");
        let bytes = std::fs::read(&fixture)?;

        // Baseline: old decode paths.
        let start = Instant::now();
        let old_file_image = image::open(&fixture)?;
        let old_file_decode = start.elapsed();
        drop(old_file_image);
        let start = Instant::now();
        let old_mem_image = image::load_from_memory(&bytes)?;
        let old_mem_decode = start.elapsed();
        drop(old_mem_image);

        // New worker decode + cache hit (round-trip including event delivery).
        let settings = PreviewSettings {
            delay_ms: 0,
            prefetch_neighbors: 0,
            prefetch_idle_delay_ms: 0,
            max_pixels: 67_108_864,
            max_dimension: 4096,
            cache_bytes: 64 * 1024 * 1024,
            encode_cache_entries: 4,
        };
        let (tx, mut rx) = tokio::sync::mpsc::channel(100);
        let service = PreviewService::new(tx);
        let cache_key = ImageCacheKey::new(PathBuf::from("bench.jpg"), bytes.len() as u64, None);
        service.begin_selection(1);
        let start = Instant::now();
        service
            .request_decode(build_decode_request(
                1,
                DecodeKind::Active,
                PathBuf::from("bench.jpg"),
                cache_key.clone(),
                bytes.clone(),
                &settings,
            ))
            .await;
        let worker_decode_event = recv_backend_event(&mut rx).await;
        let worker_decode = start.elapsed();
        assert!(matches!(worker_decode_event, Some(BackendEvent::PreviewDecoded { result: Ok(_), .. })));

        service.begin_selection(2);
        let start = Instant::now();
        service
            .request_decode(build_decode_request(
                2,
                DecodeKind::Active,
                PathBuf::from("bench.jpg"),
                cache_key.clone(),
                bytes.clone(),
                &settings,
            ))
            .await;
        let cache_hit_event = recv_backend_event(&mut rx).await;
        let cache_hit = start.elapsed();
        assert!(matches!(cache_hit_event, Some(BackendEvent::PreviewDecoded { result: Ok(_), .. })));
        let service_stats = service.stats();

        // Baseline: synchronous encode during render (old behavior).
        let work_dir = tempdir()?;
        let image_path = work_dir.path().join("photo.jpg");
        std::fs::copy(&fixture, &image_path)?;
        let db_dir = tempdir()?;
        let mut sync_app = App::new(
            work_dir.path().to_path_buf(),
            db_dir.path().join("sync.db"),
            None,
            false,
        )
        .await?;
        sync_app.picker = Some(ratatui_image::picker::Picker::halfblocks());
        sync_app.apply_preview_data(image_path.clone(), PreviewData::Image(image::open(&fixture)?));
        let mut sync_terminal = ratatui::Terminal::new(TestBackend::new(60, 20))?;
        let start = Instant::now();
        sync_terminal.draw(|f| {
            sync_app.render_image_preview(
                f,
                Rect::new(0, 0, 60, 20),
                Block::default().borders(Borders::ALL),
            );
        })?;
        let sync_render_block = start.elapsed();
        sync_app.focus = Focus::Preview;
        let start = Instant::now();
        for _ in 0..10 {
            sync_app.zoom_preview(0.1);
            sync_terminal.draw(|f| {
                sync_app.render_image_preview(
                    f,
                    Rect::new(0, 0, 60, 20),
                    Block::default().borders(Borders::ALL),
                );
            })?;
        }
        let sync_ten_zoom_ui = start.elapsed();

        // New: async render request, then 10 rapid zoom updates.
        let mut app = App::new(
            work_dir.path().to_path_buf(),
            db_dir.path().join("async.db"),
            None,
            false,
        )
        .await?;
        app.config.preview.delay_ms = 0;
        app.config.preview.loading_animation = false;
        app.picker = Some(ratatui_image::picker::Picker::halfblocks());
        let (app_tx, mut app_rx) = tokio::sync::mpsc::channel(100);
        app.attach_preview_service(app_tx);
        select_path(&mut app, &image_path);
        app.update_preview().await?;
        wait_for_preview(&mut app, &mut app_rx, |app| app.original_image.is_some()).await?;
        let mut terminal = ratatui::Terminal::new(TestBackend::new(60, 20))?;
        let start = Instant::now();
        terminal.draw(|f| {
            app.render_image_preview(
                f,
                Rect::new(0, 0, 60, 20),
                Block::default().borders(Borders::ALL),
            );
        })?;
        let async_render_request = start.elapsed();
        wait_for_preview(&mut app, &mut app_rx, |app| {
            app.preview_image.is_some() && app.preview_pending_key.is_none()
        })
        .await?;

        app.focus = Focus::Preview;
        let start = Instant::now();
        for _ in 0..10 {
            app.zoom_preview(0.1);
            terminal.draw(|f| {
                app.render_image_preview(
                    f,
                    Rect::new(0, 0, 60, 20),
                    Block::default().borders(Borders::ALL),
                );
            })?;
        }
        let ten_zoom_ui = start.elapsed();
        let expected_key = app.preview_pending_key.expect("zoom should request encode");
        let start_wait = Instant::now();
        wait_for_preview(&mut app, &mut app_rx, |app| {
            app.preview_pending_key.is_none() && app.preview_render_key == Some(expected_key)
        })
        .await?;
        let ten_zoom_total = ten_zoom_ui + start_wait.elapsed();
        let app_stats = app.service_stats_for_test();

        // Syntax highlighting: synchronous UI work vs worker request/roundtrip.
        let mut content = String::new();
        for i in 0..2500 {
            content.push_str(&format!("fn f{}() {{ let x = {}; }}\n", i, i));
        }
        let _ = crate::tui::preview_service::highlight_with_default_sets(
            std::path::Path::new("big.rs"),
            "fn warm() {}\n",
        );
        let content_kb = content.len() / 1024;
        let start = Instant::now();
        let sync_lines = crate::tui::preview_service::highlight_with_default_sets(
            std::path::Path::new("big.rs"),
            &content,
        );
        let sync_highlight = start.elapsed();
        assert!(!sync_lines.is_empty());

        let (hl_tx, mut hl_rx) = tokio::sync::mpsc::channel(100);
        let hl_service = PreviewService::new(hl_tx);
        hl_service.begin_selection(10);
        let start = Instant::now();
        hl_service.request_highlight(HighlightRequest {
            request_id: 10,
            path: PathBuf::from("big.rs"),
            content,
        });
        let async_highlight_request = start.elapsed();
        let start_wait = Instant::now();
        match recv_backend_event(&mut hl_rx).await {
            Some(BackendEvent::PreviewHighlighted { lines, .. }) => assert!(!lines.is_empty()),
            _ => anyhow::bail!("missing highlight event"),
        }
        let async_highlight_total = async_highlight_request + start_wait.elapsed();

        println!("=== preview performance benchmark (debug build) ===");
        println!("old decode from file        : {:.2} ms", old_file_decode.as_secs_f64() * 1000.0);
        println!("old decode from memory      : {:.2} ms", old_mem_decode.as_secs_f64() * 1000.0);
        println!("new worker decode roundtrip : {:.2} ms", worker_decode.as_secs_f64() * 1000.0);
        println!("new cache hit decode        : {:.3} ms", cache_hit.as_secs_f64() * 1000.0);
        println!("  decoded={} cache_hits={}", service_stats.decoded, service_stats.cache_hits);
        println!("old sync render (encode)    : {:.2} ms", sync_render_block.as_secs_f64() * 1000.0);
        println!("old 10x zoom UI (blocking)  : {:.2} ms", sync_ten_zoom_ui.as_secs_f64() * 1000.0);
        println!("new async render request    : {:.3} ms", async_render_request.as_secs_f64() * 1000.0);
        println!("new 10x zoom UI request     : {:.3} ms", ten_zoom_ui.as_secs_f64() * 1000.0);
        println!("new 10x zoom until latest   : {:.2} ms", ten_zoom_total.as_secs_f64() * 1000.0);
        println!("  encoded={} superseded={} cache_bytes={}", app_stats.encoded, app_stats.encode_superseded, app.preview_service.as_ref().map(|s| s.cache_bytes()).unwrap_or(0));
        println!("old sync highlight ({}KB)    : {:.2} ms", content_kb, sync_highlight.as_secs_f64() * 1000.0);
        println!("new highlight request       : {:.3} ms", async_highlight_request.as_secs_f64() * 1000.0);
        println!("new highlight roundtrip     : {:.2} ms", async_highlight_total.as_secs_f64() * 1000.0);

        // Coalescing comparison: two rapid encode requests for the same image.
        async fn rapid_encode_roundtrip(
            delay_ms: u64,
            fixture: &std::path::Path,
        ) -> Result<(std::time::Duration, crate::tui::preview_service::PreviewStatsSnapshot)> {
            use crate::core::config::ImageScaleMode;
            use crate::tui::preview_service::{EncodeRequest, PreviewImage, PreviewRenderKey};
            let (tx, mut rx) = tokio::sync::mpsc::channel(100);
            let service = PreviewService::new(tx);
            service.set_encode_delay_ms(delay_ms);
            service.set_picker(ratatui_image::picker::Picker::halfblocks());
            let image = PreviewImage::new(image::open(fixture)?);
            let area = Rect::new(0, 0, 58, 18);
            let key = |zoom: f32| PreviewRenderKey {
                generation: 1,
                width: 58,
                height: 18,
                zoom_bits: zoom.to_bits(),
                pan_x: 0,
                pan_y: 0,
                scale_mode: 0,
            };
            let start = Instant::now();
            service.request_encode(EncodeRequest {
                key: key(1.0),
                image: image.clone(),
                area,
                scale_mode: ImageScaleMode::FitAll,
                zoom: 1.0,
                pan: (0, 0),
            });
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            service.request_encode(EncodeRequest {
                key: key(1.1),
                image,
                area,
                scale_mode: ImageScaleMode::FitAll,
                zoom: 1.1,
                pan: (0, 0),
            });
            loop {
                match recv_backend_event(&mut rx).await {
                    Some(BackendEvent::PreviewEncoded { key: got, result }) => {
                        assert!(result.is_ok());
                        assert_eq!(got, key(1.1));
                        break;
                    }
                    Some(_) => continue,
                    None => anyhow::bail!("encode channel closed"),
                }
            }
            Ok((start.elapsed(), service.stats()))
        }
        let (no_coalesce_time, no_coalesce_stats) =
            rapid_encode_roundtrip(0, &fixture).await?;
        let (coalesce_time, coalesce_stats) =
            rapid_encode_roundtrip(20, &fixture).await?;
        println!(
            "rapid 2 encodes, no coalesce: {:.1} ms (encoded={}, superseded={})",
            no_coalesce_time.as_secs_f64() * 1000.0,
            no_coalesce_stats.encoded,
            no_coalesce_stats.encode_superseded
        );
        println!(
            "rapid 2 encodes, coalesce 20ms: {:.1} ms (encoded={}, superseded={})",
            coalesce_time.as_secs_f64() * 1000.0,
            coalesce_stats.encoded,
            coalesce_stats.encode_superseded
        );

        // Large-image encode with lazy pyramid levels (4096x2730, Halfblocks).
        {
            use crate::core::config::ImageScaleMode;
            use crate::tui::preview_service::{encode_image, EncodeRequest, PreviewImage, PreviewRenderKey};
            let picker = ratatui_image::picker::Picker::halfblocks();
            let large_image = PreviewImage::new(image::DynamicImage::new_rgb8(4096, 2730));
            let area = Rect::new(0, 0, 58, 18);
            let make_req = |zoom: f32, pan_y: i32| EncodeRequest {
                key: PreviewRenderKey {
                    generation: 1,
                    width: 58,
                    height: 18,
                    zoom_bits: zoom.to_bits(),
                    pan_x: 0,
                    pan_y,
                    scale_mode: 0,
                },
                image: large_image.clone(),
                area,
                scale_mode: ImageScaleMode::FitAll,
                zoom,
                pan: (0, pan_y),
            };
            let start = Instant::now();
            let _ = encode_image(make_req(1.0, 0), &picker).expect("encode large image");
            let large_fit = start.elapsed();
            let start = Instant::now();
            let _ = encode_image(make_req(1.0, 0), &picker).expect("encode large image");
            let large_fit_cached = start.elapsed();
            let start = Instant::now();
            let _ = encode_image(make_req(4.0, 20), &picker).expect("encode large image");
            let large_zoom_pan = start.elapsed();
            let start = Instant::now();
            let _ = encode_image(make_req(4.0, 40), &picker).expect("encode large image");
            let large_pan_cached = start.elapsed();
            println!("large 4096x2730 fit (first, builds level): {:.1} ms", large_fit.as_secs_f64() * 1000.0);
            println!("large 4096x2730 fit (cached level)      : {:.1} ms", large_fit_cached.as_secs_f64() * 1000.0);
            println!("large 4096x2730 zoom4 pan (new level)   : {:.1} ms", large_zoom_pan.as_secs_f64() * 1000.0);
            println!("large 4096x2730 zoom4 pan (cached)      : {:.1} ms", large_pan_cached.as_secs_f64() * 1000.0);
        }
        Ok(())
    }


    #[test]
    fn test_protocol_parsing_and_terminal_version() {
        use ratatui_image::picker::ProtocolType;
        assert_eq!(App::parse_preview_protocol("auto"), None);
        assert_eq!(App::parse_preview_protocol("halfblocks"), Some(ProtocolType::Halfblocks));
        assert_eq!(App::parse_preview_protocol("sixel"), Some(ProtocolType::Sixel));
        assert_eq!(App::parse_preview_protocol("kitty"), Some(ProtocolType::Kitty));
        assert_eq!(App::parse_preview_protocol("iterm2"), Some(ProtocolType::Iterm2));
        assert_eq!(App::parse_preview_protocol("unknown"), None);
        let response = b"\x1bP>|WezTerm 20240203-110809-5046fc22\x1b\\";
        assert_eq!(
            App::parse_terminal_version_response(response).as_deref(),
            Some("WezTerm 20240203-110809-5046fc22")
        );
        assert_eq!(App::parse_terminal_version_response(b"noise"), None);
        assert!(App::query_terminal_version(10).is_none());
    }
}
