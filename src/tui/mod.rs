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

    let mut event_handler = EventHandler::new(Duration::from_millis(20));
    let _ = event_handler.watch(&app.current_dir);
    let mut last_watched_dir = app.current_dir.clone();
    app.event_tx = Some(event_handler.tx.clone());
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
                            if let Some(parent) = path.parent() {
                                if parent == app.current_dir {
                                    let _ = app.refresh().await;
                                }
                            }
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

                    // Redraw if tasks are active (for progress bar) or a terminal is active
                    if app.task_manager.running_count() > 0
                        || app.task_manager.queued_count() > 0
                        || app.active_terminal.is_some()
                    {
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
        
        if app.tick_tasks().await {
            should_redraw = true;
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
        app.move_preview_horizontal(2);
        assert_ne!(app.preview_pan.0, 0);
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
