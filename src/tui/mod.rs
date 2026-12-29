use anyhow::Result;
use crossterm::{
    event::{self, EnableBracketedPaste, EnableMouseCapture, Event, KeyCode, KeyModifiers},
    execute,
    terminal::{disable_raw_mode, enable_raw_mode, EnterAlternateScreen},
};
use ratatui::{
    layout::{Constraint, Direction, Layout, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::Paragraph,
    Terminal,
};
use std::{io, path::PathBuf};
use unicode_width::UnicodeWidthStr;

mod app;
mod components;
mod events;
mod external_preview;
mod handler;
mod marquee;
mod notifications;
mod path_input;
mod preview_service;
mod ssh_auth;
mod ssh_watch;
mod task_display;
mod tasks;
mod ui;
mod utils;

use crate::core::ssh::{SshAuthBroker, SshAuthEvent, SshCliOptions, SshConnectionSpec};
use crate::tui::events::{BackendEvent, TuiEvent};
use crate::tui::handler::EventHandler;
use crate::tui::ssh_watch::SshWatcher;
use crate::tui::ui::{rect_contains, InputLayer};
pub use app::{App, Focus, InputMode, ViewMode};
use components::action_form::ActionFormComponent;
use components::action_menu::ActionMenuComponent;
use components::delete_confirm::DeleteConfirmComponent;
use components::duplicate::DuplicateComponent;
use components::explorer::ExplorerComponent;
use components::file_info::FileInfoComponent;
use components::guide_overlay::GuideOverlayComponent;
use components::input_box::InputBoxComponent;
use components::loading_popup::LoadingPopupComponent;
use components::preview::PreviewComponent;
use components::quit_confirm::QuitConfirmComponent;
use components::search::SearchComponent;
use components::status_bar::{StatusBarAction, StatusBarComponent};
use components::task::TaskComponent;
use components::{Component, Message};
use std::collections::VecDeque;
use std::io::Write;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Once};
use std::time::Duration;

pub async fn run_tui(
    path: PathBuf,
    skip_confirm: bool,
    config_path: Option<PathBuf>,
    ssh_cli: SshCliOptions,
) -> Result<()> {
    let db_path = crate::core::paths::cache_db_path();
    if let Some(path) = &db_path {
        log::debug!("Using cache database {}", path.display());
    } else {
        log::warn!("Cannot determine cache directory; continuing without persistent cache");
    }
    if config_path.is_none() {
        let _ = crate::core::config::ensure_user_config_sample();
    }
    install_panic_hook();
    let (auth, mut auth_events) = SshAuthBroker::channel();
    let app = initialize_app(
        App::new_with_auth(
            path,
            db_path,
            config_path,
            skip_confirm,
            ssh_cli,
            Some(auth),
        ),
        &mut auth_events,
    )
    .await?;
    let guard = TerminalGuard::enter()?;
    let result = run_app(app, auth_events).await;
    drop(guard);
    result
}

struct StartupAuth {
    session: ssh_auth::AuthSession,
    handler: EventHandler,
    terminal: Terminal<ratatui::backend::CrosstermBackend<io::Stdout>>,
    guard: TerminalGuard,
}

impl StartupAuth {
    fn draw(&mut self) -> Result<()> {
        self.terminal
            .draw(|frame| self.session.display.draw(frame))?;
        Ok(())
    }

    fn close(mut self) {
        self.handler.shutdown();
        drop(self.terminal);
        drop(self.guard);
    }
}

async fn initialize_app<F>(
    app: F,
    auth_events: &mut tokio::sync::mpsc::UnboundedReceiver<SshAuthEvent>,
) -> Result<App>
where
    F: std::future::Future<Output = Result<App>>,
{
    tokio::pin!(app);
    let mut startup: Option<StartupAuth> = None;
    let mut signals = AppSignals::new()?;
    loop {
        tokio::select! {
            biased;
            event = auth_events.recv() => match event {
                Some(SshAuthEvent::Started { id, destination, initial_output, input, cancel, finished }) => {
                    if finished.is_cancelled() {
                        continue;
                    }
                    let guard = TerminalGuard::enter()?;
                    let terminal = Terminal::new(ratatui::backend::CrosstermBackend::new(io::stdout()))?;
                    let handler = EventHandler::new(Duration::from_millis(50));
                    let mut state = StartupAuth {
                        session: ssh_auth::AuthSession::new(id, &destination, &initial_output, input, cancel),
                        handler,
                        terminal,
                        guard,
                    };
                    state.draw()?;
                    startup = Some(state);
                }
                Some(SshAuthEvent::Output { id, data }) => {
                    if let Some(state) = startup.as_mut().filter(|state| state.session.id == id) {
                        state.session.display.process(&data);
                        state.draw()?;
                    }
                }
                Some(SshAuthEvent::Finished { id, acknowledge }) => {
                    if startup.as_ref().is_some_and(|state| state.session.id == id) {
                        if let Some(state) = startup.take() {
                            state.close();
                        }
                    }
                    let _ = acknowledge.send(());
                }
                None => return Err(anyhow::anyhow!("SSH authentication event channel closed")),
            },
            event = async {
                match startup.as_mut() {
                    Some(state) => state.handler.next().await,
                    None => std::future::pending().await,
                }
            } => {
                if let (Some(state), Some(TuiEvent::Input(event))) = (startup.as_mut(), event) {
                    state.session.handle_input(&event);
                    state.draw()?;
                }
            }
            name = signals.recv() => return Err(anyhow::anyhow!("Terminated by {}", name)),
            result = &mut app => return result,
        }
    }
}

static TERMINAL_ACTIVE: AtomicBool = AtomicBool::new(false);
static PANIC_HOOK_INSTALLED: Once = Once::new();

const TERMINAL_RESTORE_SEQUENCE: &str =
    "\x1b_Ga=d,d=A\x1b\\\x1b[?1003l\x1b[?1002l\x1b[?1000l\x1b[?1015l\x1b[?1006l\x1b[?1005l\x1b[?1004l\x1b[?2004l\x1b[?25h\x1b[0m\x1b[2J\x1b[H\x1b[?1049l\x1b[0m\r\n";

pub(crate) fn terminal_restore_sequence() -> &'static str {
    TERMINAL_RESTORE_SEQUENCE
}

fn write_restore_sequence<W: Write>(writer: &mut W) -> std::io::Result<()> {
    writer.write_all(terminal_restore_sequence().as_bytes())?;
    writer.flush()
}

fn restore_terminal_best_effort() {
    if !TERMINAL_ACTIVE.swap(false, Ordering::SeqCst) {
        return;
    }
    let _ = disable_raw_mode();
    let mut stdout = io::stdout();
    let _ = write_restore_sequence(&mut stdout);
    #[cfg(unix)]
    unsafe {
        let _ = libc::tcflush(0, libc::TCIFLUSH);
    }
}

fn install_panic_hook() {
    PANIC_HOOK_INSTALLED.call_once(|| {
        let previous = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            restore_terminal_best_effort();
            previous(info);
        }));
    });
}

struct TerminalGuard;

impl TerminalGuard {
    fn enter() -> Result<Self> {
        enable_raw_mode()?;
        TERMINAL_ACTIVE.store(true, Ordering::SeqCst);
        let mut stdout = io::stdout();
        if let Err(error) = execute!(
            stdout,
            EnterAlternateScreen,
            EnableMouseCapture,
            EnableBracketedPaste
        ) {
            restore_terminal_best_effort();
            return Err(error.into());
        }
        Ok(Self)
    }
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        restore_terminal_best_effort();
    }
}

#[cfg(unix)]
struct AppSignals {
    terminate: tokio::signal::unix::Signal,
    hangup: tokio::signal::unix::Signal,
    interrupt: tokio::signal::unix::Signal,
    quit: tokio::signal::unix::Signal,
}

#[cfg(unix)]
impl AppSignals {
    fn new() -> Result<Self> {
        use tokio::signal::unix::{signal, SignalKind};
        Ok(Self {
            terminate: signal(SignalKind::terminate())?,
            hangup: signal(SignalKind::hangup())?,
            interrupt: signal(SignalKind::interrupt())?,
            quit: signal(SignalKind::quit())?,
        })
    }

    async fn recv(&mut self) -> &'static str {
        tokio::select! {
            _ = self.terminate.recv() => "SIGTERM",
            _ = self.hangup.recv() => "SIGHUP",
            _ = self.interrupt.recv() => "SIGINT",
            _ = self.quit.recv() => "SIGQUIT",
        }
    }
}

#[cfg(not(unix))]
struct AppSignals;

#[cfg(not(unix))]
impl AppSignals {
    fn new() -> Result<Self> {
        Ok(Self)
    }

    async fn recv(&mut self) -> &'static str {
        std::future::pending::<&'static str>().await
    }
}

async fn run_app(
    mut app: App,
    mut auth_events: tokio::sync::mpsc::UnboundedReceiver<SshAuthEvent>,
) -> Result<()> {
    let backend = ratatui::backend::CrosstermBackend::new(io::stdout());
    let mut terminal = Terminal::new(backend)?;

    let mut event_handler = EventHandler::new(Duration::from_millis(500));
    let mut app_signals = AppSignals::new()?;
    let mut last_watched_dir = if app.backend.supports_local_watch() {
        if let Err(error) = event_handler.watch(&app.current_dir) {
            app.notify(
                crate::tui::notifications::NotificationLevel::Warning,
                format!("Directory watcher unavailable: {}", error),
            );
        }
        Some(app.current_dir.clone())
    } else {
        None
    };
    app.attach_preview_service(event_handler.tx.clone());
    app.set_input_control(event_handler.input_control());
    app.update_preview().await?;

    let mut explorer = ExplorerComponent::new();
    let mut preview = PreviewComponent::new();
    let mut status_bar = StatusBarComponent::new();
    let mut action_menu = ActionMenuComponent::new();
    let mut guide_overlay = GuideOverlayComponent::new();
    let mut file_info = FileInfoComponent::new();
    let mut input_box = InputBoxComponent::new();
    let mut action_form = ActionFormComponent::new();
    let mut duplicate = DuplicateComponent::new();
    let mut search = SearchComponent::new();
    let mut task = TaskComponent::new();
    let mut quit_confirm = QuitConfirmComponent::new();
    let mut loading_popup = LoadingPopupComponent::new();
    let mut delete_confirm = DeleteConfirmComponent::new();

    let mut ssh_watcher: Option<SshWatcher> = None;
    let mut ssh_watch_key: Option<(PathBuf, SshConnectionSpec)> = None;
    let mut ssh_watch_generation = 0u64;

    let mut should_redraw = true;
    let mut motion_capture_enabled = true;
    let mut auth_session: Option<ssh_auth::AuthSession> = None;
    let mut pending_events = VecDeque::new();
    let mut auth_events_open = true;

    let run_result: Result<()> = async {
    loop {
        let wants_motion_capture = app.terminal_wants_any_motion();
        if wants_motion_capture != motion_capture_enabled {
            let io_lock = Arc::clone(&app.terminal_io_lock);
            let _io_guard = io_lock.lock().unwrap();
            let mut stdout = io::stdout();
            if wants_motion_capture {
                let _ = stdout.write_all(b"\x1b[?1003h");
            } else {
                let _ = stdout.write_all(b"\x1b[?1003l");
            }
            let _ = stdout.flush();
            motion_capture_enabled = wants_motion_capture;
        }

        if should_redraw {
            let io_lock = Arc::clone(&app.terminal_io_lock);
            let _io_guard = io_lock.lock().unwrap();
            // Track image visibility so a later restore can force a redraw of
            // the graphics-protocol cells and clear stale popup text without
            // clearing the whole terminal.
            let hiding_image = app.modal_overlay_hides_image_preview()
                && (app.has_image_preview() || app.preview_image.is_some());
            let restoring_image = app.image_preview_hidden && !hiding_image;
            if app.image_preview_hidden != hiding_image {
                app.image_preview_hidden = hiding_image;
            }
            if restoring_image {
                app.force_image_redraw = true;
            }
            terminal.draw(|f| {
                app.ui_layout.reset_frame(f.area());
                let tab_bar_height = if app::WORKSPACE_TABS_ENABLED { 1 } else { 0 };
                let workspace_chunks = Layout::default().direction(Direction::Vertical).constraints([Constraint::Length(tab_bar_height), Constraint::Min(0)]).split(f.area());
                if app::WORKSPACE_TABS_ENABLED {
                    draw_tab_bar(f, workspace_chunks[0], &mut app);
                } else {
                    app.tab_bar_hits.clear();
                }
                let main_chunks = Layout::default().direction(Direction::Vertical).constraints([Constraint::Min(0), Constraint::Length(1)]).split(workspace_chunks[1]);
                let chunks = Layout::default().direction(Direction::Horizontal).constraints([Constraint::Percentage(40), Constraint::Percentage(60)]).split(main_chunks[0]);

                app.explorer_area = chunks[0];
                app.preview_area = chunks[1];
                app.ui_layout.content = main_chunks[0];
                app.ui_layout.status = main_chunks[1];
                app.ui_layout.list = chunks[0];
                app.ui_layout.detail = chunks[1];
                app.ui_layout.preview = match app.view_mode {
                    ViewMode::Explorer | ViewMode::Search => Some(chunks[1]),
                    _ => None,
                };

                status_bar.draw(f, main_chunks[1], &mut app);

                if let Some(pending) = app.active_transfer_conflicts.and_then(|id| app.transfer_conflicts.get_mut(&id)) {
                    pending.prompt.draw(f, main_chunks[0]);
                } else { match app.view_mode {
                    ViewMode::Explorer => {
                        explorer.draw(f, chunks[0], &mut app);
                        preview.draw(f, chunks[1], &mut app);
                    }
                    ViewMode::Duplicates => {
                        duplicate.draw(f, main_chunks[0], &mut app);
                    }
                    ViewMode::Search => {
                        search.draw(f, main_chunks[0], &mut app);
                    }
                    ViewMode::Tasks => {
                        task.draw(f, main_chunks[0], &mut app);
                    }
                }
                }

                action_menu.draw(f, f.area(), &mut app);
                action_form.draw(f, f.area(), &mut app);
                input_box.draw(f, f.area(), &mut app);
                guide_overlay.draw(f, f.area(), &mut app);
                file_info.draw(f, f.area(), &mut app);
                quit_confirm.draw(f, f.area(), &mut app);
                delete_confirm.draw(f, f.area(), &mut app);
                loading_popup.draw(f, f.area(), &mut app);
                if let Some(session) = auth_session.as_mut() {
                    session.display.draw(f);
                }
                if restoring_image {
                    // Re-emit normal cells across the frame after restoring
                    // the image, without clearing the terminal first.
                    app.force_redraw_region(f, f.area());
                }
            })?;
            drop(_io_guard);
            should_redraw = false;
        }

        enum LoopEvent {
            Tui(Option<TuiEvent>),
            Auth(Option<SshAuthEvent>),
        }
        let next_event = if let Ok(event) = auth_events.try_recv() {
            LoopEvent::Auth(Some(event))
        } else if let Some(event) = pending_events.pop_front() {
            LoopEvent::Tui(Some(event))
        } else if let Some(delay) = app.next_tick_delay() {
            tokio::select! {
                biased;
                event = auth_events.recv(), if auth_events_open => LoopEvent::Auth(event),
                event = event_handler.next() => LoopEvent::Tui(event),
                _ = tokio::time::sleep(delay) => LoopEvent::Tui(Some(TuiEvent::Tick)),
                name = app_signals.recv() => {
                    return Err(anyhow::anyhow!("Terminated by {}", name));
                }
            }
        } else {
            tokio::select! {
                biased;
                event = auth_events.recv(), if auth_events_open => LoopEvent::Auth(event),
                event = event_handler.next() => LoopEvent::Tui(event),
                name = app_signals.recv() => {
                    return Err(anyhow::anyhow!("Terminated by {}", name));
                }
            }
        };
        let next_event = match next_event {
            LoopEvent::Auth(Some(SshAuthEvent::Started { id, destination, initial_output, input, cancel, finished })) => {
                if !finished.is_cancelled() {
                    auth_session = Some(ssh_auth::AuthSession::new(id, &destination, &initial_output, input, cancel));
                    app.ssh_auth_visible = true;
                    should_redraw = true;
                }
                continue;
            }
            LoopEvent::Auth(Some(SshAuthEvent::Output { id, data })) => {
                if let Some(session) = auth_session.as_mut().filter(|session| session.id == id) {
                    session.display.process(&data);
                    should_redraw = true;
                }
                continue;
            }
            LoopEvent::Auth(Some(SshAuthEvent::Finished { id, acknowledge })) => {
                if auth_session.as_ref().is_some_and(|session| session.id == id) {
                    auth_session = None;
                    app.ssh_auth_visible = false;
                    pending_events.extend(event_handler.discard_pending_input());
                    should_redraw = true;
                }
                let _ = acknowledge.send(());
                continue;
            }
            LoopEvent::Auth(None) => {
                auth_events_open = false;
                continue;
            }
            LoopEvent::Tui(event) => event,
        };
        if let Some(tui_event) = next_event {
            match tui_event {
                TuiEvent::Input(event) => {
                    if let Some(session) = auth_session.as_mut() {
                        session.handle_input(&event);
                        should_redraw = true;
                        continue;
                    }
                    log::trace!("input layer: {:?}", active_input_layer(&app));
                    let passive_mouse_move = matches!(
                        &event,
                        Event::Mouse(mouse) if matches!(mouse.kind, event::MouseEventKind::Moved | event::MouseEventKind::Drag(_))
                    );
                    if !passive_mouse_move {
                        should_redraw = true;
                    }
                    // Priority 0: Global recovery key (Ctrl+]).
                    if let Event::Key(key) = &event {
                        if is_global_escape(key) {
                            handle_global_escape(&mut app);
                            continue;
                        }
                    }
                    // Exclusive modal/input layers: all events are consumed by
                    // the active layer and never fall through to underlying views.
                    if app.loading_popup_visible() {
                        let msg = loading_popup.handle_event(&event, &mut app).await?;
                        if handle_message(&mut app, msg) {
                            break;
                        }
                        continue;
                    }
                    if app.pending_delete_confirm.is_some() {
                        let msg = delete_confirm.handle_event(&event, &mut app).await?;
                        if handle_message(&mut app, msg) {
                            break;
                        }
                        continue;
                    }
                    if app.waiting_to_quit {
                        let msg = quit_confirm.handle_event(&event, &mut app).await?;
                        if handle_message(&mut app, msg) {
                            break;
                        }
                        continue;
                    }
                    if app.show_guide_overlay {
                        let msg = guide_overlay.handle_event(&event, &mut app).await?;
                        if handle_message(&mut app, msg) {
                            break;
                        }
                        continue;
                    }
                    if app.file_info.is_some() {
                        let msg = file_info.handle_event(&event, &mut app).await?;
                        if handle_message(&mut app, msg) {
                            break;
                        }
                        continue;
                    }
                    if app.action_menu_open {
                        let msg = action_menu.handle_event(&event, &mut app).await?;
                        if handle_message(&mut app, msg) {
                            break;
                        }
                        continue;
                    }
                    if app.input_mode == InputMode::Action {
                        let msg = action_form.handle_event(&event, &mut app).await?;
                        if handle_message(&mut app, msg) {
                            break;
                        }
                        continue;
                    }
                    if app.input_mode != InputMode::Normal {
                        let msg = input_box.handle_event(&event, &mut app).await?;
                        if handle_message(&mut app, msg) {
                            break;
                        }
                        continue;
                    }
                    if app.focus != Focus::Terminal && app.active_transfer_conflicts.is_none()
                        && clear_error_on_escape(&mut app, &event)
                    {
                        should_redraw = true;
                        continue;
                    }
                    if app.focus == Focus::Terminal {
                        let msg = match &event {
                            Event::Mouse(mouse) => {
                                handle_terminal_mouse_event(&mut app, mouse)?
                            }
                            _ => handle_terminal_event(&mut app, &event).await?,
                        };
                        if handle_message(&mut app, msg) {
                            break;
                        }
                        continue;
                    }

                    if app.active_transfer_conflicts.is_some() {
                        handle_transfer_conflict_event(&mut app, &event).await?;
                        continue;
                    }

                    if handle_workspace_tab_shortcut(&mut app, &event).await? {
                        continue;
                    }

                    // Global Path Jump shortcut (not forwarded in Terminal/Edit).
                    if let Event::Key(key) = &event {
                        if app.input_mode == InputMode::Normal
                            && app.focus != Focus::Terminal
                            && key.code == KeyCode::Char('g')
                            && !key.modifiers.contains(KeyModifiers::CONTROL)
                            && !key.modifiers.contains(KeyModifiers::ALT)
                        {
                            app.start_path_input();
                            should_redraw = true;
                            continue;
                        }
                    }

                    // Global Tasks shortcut (not forwarded in Terminal/Edit).
                    if let Event::Key(key) = &event {
                        if app.input_mode == InputMode::Normal
                            && app.focus != Focus::Terminal
                            && key.code == KeyCode::Char('t')
                            && !key.modifiers.contains(KeyModifiers::CONTROL)
                            && !key.modifiers.contains(KeyModifiers::ALT)
                        {
                            app.navigate_to_tasks().await;
                            should_redraw = true;
                            continue;
                        }
                    }

                    // View layer: refresh shortcuts before component dispatch.
                    if is_refresh_shortcut(&app, &event) {
                        if let Err(error) = app.refresh_current_view().await {
                            app.notify(
                                crate::tui::notifications::NotificationLevel::Error,
                                format!("Refresh failed: {}", error),
                            );
                        }
                        continue;
                    }

                    // Mouse routing is pointer/view based, not focus based.
                    if let Event::Mouse(mouse) = &event {
                        if app::WORKSPACE_TABS_ENABLED
                            && mouse.kind == event::MouseEventKind::Down(event::MouseButton::Left)
                        {
                            if let Some(index) = app.tab_bar_hits.iter()
                                .find(|(rect, _)| rect_contains(*rect, mouse.column, mouse.row))
                                .map(|(_, index)| *index)
                            {
                                if let Err(error) = app.switch_tab(index).await {
                                    app.notify(notifications::NotificationLevel::Error, format!("{:#}", error));
                                }
                                continue;
                            }
                        }
                        match StatusBarComponent::handle_mouse(&app, mouse) {
                            StatusBarAction::OpenGuide => {
                                app.show_guide_overlay = true;
                                continue;
                            }
                            StatusBarAction::Refresh => {
                                if let Err(error) = app.refresh_current_view().await {
                                    app.notify(
                                        crate::tui::notifications::NotificationLevel::Error,
                                        format!("Refresh failed: {}", error),
                                    );
                                }
                                continue;
                            }
                            StatusBarAction::OpenPathInput => {
                                app.start_path_input();
                                should_redraw = true;
                                continue;
                            }
                            StatusBarAction::OpenConflicts => {
                                app.open_transfer_conflicts_prompt().await;
                                continue;
                            }
                            StatusBarAction::Consume => continue,
                            StatusBarAction::None => {}
                        }
                        let msg = match app.view_mode {
                            ViewMode::Explorer => {
                                if let Err(error) = app.handle_mouse_event(*mouse).await {
                                    app.notify(
                                        crate::tui::notifications::NotificationLevel::Error,
                                        error.to_string(),
                                    );
                                }
                                Message::Consume
                            }
                            ViewMode::Search => {
                                search.handle_event(&event, &mut app).await?
                            }
                            ViewMode::Tasks => {
                                task.handle_event(&event, &mut app).await?
                            }
                            ViewMode::Duplicates => {
                                duplicate.handle_event(&event, &mut app).await?
                            }
                        };
                        if handle_message(&mut app, msg) {
                            break;
                        }
                        continue;
                    }

                    // Focused component key dispatch (view mode takes precedence over
                    // Focus::Explorer for Search/Tasks and Duplicates).
                    let msg = match (app.view_mode, app.focus) {
                        (ViewMode::Search, Focus::Preview) => {
                            preview.handle_event(&event, &mut app).await?
                        }
                        (ViewMode::Search, _) => {
                            search.handle_event(&event, &mut app).await?
                        }
                        (ViewMode::Tasks, _) => {
                            task.handle_event(&event, &mut app).await?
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

                    let was_consumed = matches!(&msg, Message::Consume | Message::Quit);
                    if handle_message(&mut app, msg) {
                        break;
                    }
                    if !was_consumed {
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
                TuiEvent::Backend(backend_event) => {
                    should_redraw = true;
                    match backend_event {
                        BackendEvent::TransferConflicts { task_id, prompt, reply } => {
                            app.receive_transfer_conflicts(task_id, prompt, reply);
                        }
                        BackendEvent::SshWatcherStopped { generation } => {
                            if ssh_watch::should_report_stop(
                                generation,
                                ssh_watcher.as_ref().map(|_| ssh_watch_generation),
                                ssh_watch_key.as_ref(),
                                &app.current_dir,
                                app.ssh_connection.as_ref(),
                            ) {
                                ssh_watcher = None;
                                app.notify(
                                    crate::tui::notifications::NotificationLevel::Warning,
                                    "Remote watcher stopped; use R to refresh manually",
                                );
                            }
                        }
                        BackendEvent::FileChanged(path) => {
                            app.invalidate_preview_cache_for(&path);
                            if let Some(parent) = path.parent() {
                                if parent == app.current_dir {
                                    let target = app.current_dir.clone();
                                    if app.event_tx.is_some()
                                        && app.pending_directory_load.is_none()
                                    {
                                        let _ = app
                                            .begin_directory_load_background(
                                                target,
                                                crate::tui::app::DirectoryLoadMode::Refresh,
                                                None,
                                            )
                                            .await;
                                    } else if app.event_tx.is_none() {
                                        let _ = app.refresh().await;
                                    }
                                }
                            }
                        }
                        BackendEvent::WatcherError { message } => {
                            app.notify(
                                crate::tui::notifications::NotificationLevel::Warning,
                                format!("Directory watcher error: {}", message),
                            );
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
                        BackendEvent::FileInfoLoaded {
                            request_id,
                            path,
                            result,
                        } => {
                            app.apply_file_info_event(request_id, path, result);
                        }
                        BackendEvent::DirectoryLoaded {
                            request_id,
                            path,
                            mode,
                            result,
                            opened,
                            select_path,
                        } => {
                            app.apply_directory_loaded_event(
                                request_id, path, mode, result, opened, select_path,
                            )
                            .await;
                        }
                        BackendEvent::PathSuggestions { request_id, result } => {
                            app.apply_path_suggestions_event(request_id, result);
                        }
                        BackendEvent::PreviewStage { request_id, path, stage } => {
                            app.apply_preview_stage_event(request_id, path, stage);
                        }
                        BackendEvent::ExternalPreviewFailed { request_id, path, error } => {
                            app.handle_external_preview_failed(request_id, path, error).await;
                        }
                        BackendEvent::ProtocolChallengeDone {
                            version,
                            elapsed_ms,
                        } => {
                            app.apply_protocol_challenge_result(version, elapsed_ms);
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
                    if app.loading_animation_active() || app.directory_loading_animation_active() {
                        should_redraw = true;
                    }
                    if app.marquee_animation_active() {
                        should_redraw = true;
                    }
                }
            }
        }

        // Optional remote directory watcher helper (SSH mode only).
        let watch_mode = app.config.storage.ssh.watch_mode.to_ascii_lowercase();
        let desired_ssh_watch = if app.ssh_connection.is_some()
            && !watch_mode.is_empty()
            && watch_mode != "off"
            && watch_mode != "none"
        {
            app.ssh_connection
                .clone()
                .map(|spec| (app.current_dir.clone(), spec))
        } else {
            None
        };
        if desired_ssh_watch != ssh_watch_key {
            ssh_watcher = None;
            ssh_watch_generation = ssh_watch_generation.wrapping_add(1);
            ssh_watch_key = desired_ssh_watch.clone();
            if let Some((dir, spec)) = desired_ssh_watch {
                match SshWatcher::start(
                    spec,
                    &watch_mode,
                    app.config.storage.ssh.watch_interval_ms,
                    &dir,
                    event_handler.tx.clone(),
                    ssh_watch_generation,
                )
                .await
                {
                    Ok(watcher) => ssh_watcher = Some(watcher),
                    Err(error) => {
                        app.notify(
                            crate::tui::notifications::NotificationLevel::Warning,
                            format!("Remote watcher unavailable: {}", error),
                        );
                    }
                }
            }
        }
        let _ssh_watcher_active = ssh_watcher.as_ref().is_some();

        // Refresh local watcher only for backends that support local watching.
        if app.backend.supports_local_watch() {
            if last_watched_dir.as_ref() != Some(&app.current_dir) {
                if let Some(old) = last_watched_dir.take() {
                    if let Err(error) = event_handler.unwatch(&old) {
                        app.notify(
                            crate::tui::notifications::NotificationLevel::Warning,
                            format!("Failed to stop watching {}: {}", old.display(), error),
                        );
                    }
                }
                if let Err(error) = event_handler.watch(&app.current_dir) {
                    app.notify(
                        crate::tui::notifications::NotificationLevel::Warning,
                        format!("Directory watcher unavailable: {}", error),
                    );
                }
                last_watched_dir = Some(app.current_dir.clone());
                should_redraw = true;
            }
        } else if let Some(old) = last_watched_dir.take() {
            if let Err(error) = event_handler.unwatch(&old) {
                app.notify(
                    crate::tui::notifications::NotificationLevel::Warning,
                    format!("Failed to stop watching {}: {}", old.display(), error),
                );
            }
            should_redraw = true;
        }

        if app.tick_tasks().await {
            should_redraw = true;
        }
        app.reap_transfer_conflicts();
    }
        Ok(())
    }
    .await;
    app.shutdown_background().await;
    event_handler.shutdown();
    run_result
}

const DOUBLE_ESC_WINDOW: std::time::Duration = std::time::Duration::from_millis(500);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TerminalKeyAction {
    Forward,
    Detach,
}

fn draw_tab_bar(f: &mut ratatui::Frame, area: Rect, app: &mut App) {
    app.tab_bar_hits.clear();
    if !app::WORKSPACE_TABS_ENABLED {
        return;
    }
    let mut spans = Vec::new();
    let mut x = area.x;
    let start = app.active_tab.saturating_sub(1);
    for index in start..app.tabs.len() {
        let tab = &app.tabs[index];
        let dir = if index == app.active_tab {
            &app.current_dir
        } else {
            &tab.current_dir
        };
        let name = dir.file_name().unwrap_or(dir.as_os_str()).to_string_lossy();
        let title = format!(" {}:{} ", tab.id, name);
        let available = area.right().saturating_sub(x) as usize;
        if available == 0 {
            break;
        }
        let title = crate::tui::ui::truncate_end_width(&title, available);
        let width = title.width() as u16;
        app.tab_bar_hits
            .push((Rect::new(x, area.y, width, area.height), index));
        x = x.saturating_add(width);
        let style = if index == app.active_tab {
            Style::default()
                .fg(Color::Black)
                .bg(Color::Cyan)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(Color::Cyan)
        };
        spans.push(Span::styled(title, style));
    }
    f.render_widget(Paragraph::new(Line::from(spans)), area);
}

fn is_global_escape(key: &event::KeyEvent) -> bool {
    key.modifiers.contains(KeyModifiers::CONTROL) && matches!(key.code, KeyCode::Char(']'))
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
    app.detach_terminal_with_notice();
}

async fn handle_workspace_tab_shortcut(app: &mut App, event: &Event) -> Result<bool> {
    let Event::Key(key) = event else {
        return Ok(false);
    };
    if key.modifiers != KeyModifiers::ALT {
        return Ok(false);
    }
    if !app::WORKSPACE_TABS_ENABLED {
        // Consume the disabled tab shortcuts so Alt+arrows cannot fall
        // through to list navigation or preview movement.
        return Ok(matches!(
            key.code,
            KeyCode::Char('n') | KeyCode::Char('w') | KeyCode::Left | KeyCode::Right
        ));
    }
    let result = match key.code {
        KeyCode::Char('n') => Some(app.new_tab().await),
        KeyCode::Char('w') => Some(app.close_tab().await),
        KeyCode::Left => {
            let index = (app.active_tab + app.tabs.len() - 1) % app.tabs.len();
            Some(app.switch_tab(index).await)
        }
        KeyCode::Right => {
            let index = (app.active_tab + 1) % app.tabs.len();
            Some(app.switch_tab(index).await)
        }
        _ => None,
    };
    let Some(result) = result else {
        return Ok(false);
    };
    result?;
    Ok(true)
}

async fn handle_transfer_conflict_event(app: &mut App, event: &Event) -> Result<()> {
    let Some(id) = app.active_transfer_conflicts else {
        return Ok(());
    };
    if let Event::Mouse(mouse) = event {
        if app::WORKSPACE_TABS_ENABLED
            && mouse.kind == event::MouseEventKind::Down(event::MouseButton::Left)
        {
            if let Some(index) = app
                .tab_bar_hits
                .iter()
                .find(|(rect, _)| rect_contains(*rect, mouse.column, mouse.row))
                .map(|(_, index)| *index)
            {
                if let Err(error) = app.switch_tab(index).await {
                    app.notify(
                        notifications::NotificationLevel::Error,
                        format!("{error:#}"),
                    );
                }
                return Ok(());
            }
        }
    }
    if let Event::Key(key) = event {
        if key.code == KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL) {
            app.cancel_task_by_id(id);
            return Ok(());
        }
        if key.code == KeyCode::Char('t')
            && key.modifiers.is_empty()
            && app
                .transfer_conflicts
                .get(&id)
                .is_some_and(|pending| pending.prompt.editing_name().is_none())
        {
            app.active_transfer_conflicts = None;
            return Ok(());
        }
    }
    let action = app
        .transfer_conflicts
        .get_mut(&id)
        .map(|pending| pending.prompt.handle_event(event));
    match action {
        Some(components::transfer_conflicts::ConflictAction::Submit) => {
            if let Err(error) = app.submit_transfer_conflicts(id) {
                app.notify(notifications::NotificationLevel::Warning, error.to_string());
            }
        }
        Some(components::transfer_conflicts::ConflictAction::Cancel) => {
            app.active_transfer_conflicts = None;
        }
        _ => {}
    }
    Ok(())
}

fn active_input_layer(app: &App) -> InputLayer {
    if app.loading_popup_visible() {
        InputLayer::DirectoryLoading
    } else if app.pending_delete_confirm.is_some() {
        InputLayer::DeleteConfirm
    } else if app.waiting_to_quit {
        InputLayer::QuitConfirm
    } else if app.show_guide_overlay {
        InputLayer::Guide
    } else if app.file_info.is_some() {
        InputLayer::FileInfo
    } else if app.action_menu_open {
        InputLayer::ActionMenu
    } else if app.input_mode == InputMode::Action {
        InputLayer::ActionForm
    } else if app.input_mode != InputMode::Normal {
        InputLayer::InputBox
    } else if app.focus == Focus::Terminal {
        InputLayer::Terminal
    } else {
        InputLayer::View
    }
}

fn handle_message(app: &mut App, msg: Message) -> bool {
    match msg {
        Message::Quit => true,
        Message::Error(error) => {
            app.notify(crate::tui::notifications::NotificationLevel::Error, error);
            false
        }
        _ => false,
    }
}

fn is_refresh_shortcut(app: &App, event: &Event) -> bool {
    let Event::Key(key) = event else {
        return false;
    };
    if key.code == KeyCode::Char('R')
        && !key.modifiers.contains(KeyModifiers::CONTROL)
        && !key.modifiers.contains(KeyModifiers::ALT)
    {
        return true;
    }
    app.refresh_alt_key
        .as_ref()
        .map(|spec| spec.matches(key))
        .unwrap_or(false)
}

fn clear_error_on_escape(app: &mut App, event: &Event) -> bool {
    if let Event::Key(key) = event {
        if key.code == KeyCode::Esc && app.focus != Focus::Terminal {
            return app.notifications.dismiss_all();
        }
    }
    false
}

fn handle_global_escape(app: &mut App) {
    if app.active_transfer_conflicts.take().is_some() {
        return;
    }
    if app.loading_popup_visible() {
        app.cancel_activity();
        return;
    }
    let was_path_input = app.input_mode == InputMode::Path;
    app.pending_delete_confirm = None;
    app.waiting_to_quit = false;
    app.notifications.dismiss_all();
    let had_modal = app.show_guide_overlay
        || app.file_info.is_some()
        || app.action_menu_open
        || app.input_mode != InputMode::Normal;
    app.show_guide_overlay = false;
    app.file_info = None;
    app.action_menu_open = false;
    app.input_mode = InputMode::Normal;
    if was_path_input {
        app.input_value.clear();
        app.path_cursor = 0;
    }
    app.pending_action = None;
    app.action_elevated_now = false;
    app.action_inputs.clear();
    app.cancel_path_suggestions();
    app.path_error = None;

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
                    if let Some(key) = app.active_terminal.as_ref() {
                        if let Some(session) = app.terminals.get_mut(key) {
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
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    let alt = key.modifiers.contains(KeyModifiers::ALT);
    let mut bytes = match key.code {
        KeyCode::Char(c) => {
            if ctrl {
                let mut b = c as u8;
                if b.is_ascii_lowercase() {
                    b -= b'a' - 1;
                } else if b.is_ascii_uppercase() {
                    b -= b'A' - 1;
                } else if c == '[' {
                    b = 27;
                } else if c == '\\' {
                    b = 28;
                } else if c == ']' {
                    b = 29;
                } else if c == '^' {
                    b = 30;
                } else if c == '_' {
                    b = 31;
                }
                vec![b]
            } else {
                c.to_string().into_bytes()
            }
        }
        KeyCode::Enter => vec![b'\r'],
        KeyCode::Backspace => vec![127],
        KeyCode::Tab => vec![b'\t'],
        KeyCode::BackTab => vec![27, b'[', b'Z'],
        KeyCode::Esc => vec![27],
        KeyCode::Up => vec![27, b'[', b'A'],
        KeyCode::Down => vec![27, b'[', b'B'],
        KeyCode::Right => vec![27, b'[', b'C'],
        KeyCode::Left => vec![27, b'[', b'D'],
        KeyCode::Home => vec![27, b'[', b'H'],
        KeyCode::End => vec![27, b'[', b'F'],
        KeyCode::PageUp => vec![27, b'[', b'5', b'~'],
        KeyCode::PageDown => vec![27, b'[', b'6', b'~'],
        KeyCode::Insert => vec![27, b'[', b'2', b'~'],
        KeyCode::Delete => vec![27, b'[', b'3', b'~'],
        KeyCode::F(1) => vec![27, b'O', b'P'],
        KeyCode::F(2) => vec![27, b'O', b'Q'],
        KeyCode::F(3) => vec![27, b'O', b'R'],
        KeyCode::F(4) => vec![27, b'O', b'S'],
        KeyCode::F(5) => vec![27, b'[', b'1', b'5', b'~'],
        KeyCode::F(6) => vec![27, b'[', b'1', b'7', b'~'],
        KeyCode::F(7) => vec![27, b'[', b'1', b'8', b'~'],
        KeyCode::F(8) => vec![27, b'[', b'1', b'9', b'~'],
        KeyCode::F(9) => vec![27, b'[', b'2', b'0', b'~'],
        KeyCode::F(10) => vec![27, b'[', b'2', b'1', b'~'],
        KeyCode::F(11) => vec![27, b'[', b'2', b'3', b'~'],
        KeyCode::F(12) => vec![27, b'[', b'2', b'4', b'~'],
        _ => return None,
    };
    if alt && !key.code.eq(&KeyCode::Esc) {
        bytes.insert(0, 27);
    }
    Some(bytes)
}

fn mouse_button_code(button: event::MouseButton) -> u8 {
    match button {
        event::MouseButton::Left => 0,
        event::MouseButton::Middle => 1,
        event::MouseButton::Right => 2,
    }
}

fn mouse_modifier_bits(modifiers: KeyModifiers) -> u8 {
    let mut bits = 0;
    if modifiers.contains(KeyModifiers::SHIFT) {
        bits += 4;
    }
    if modifiers.contains(KeyModifiers::ALT) {
        bits += 8;
    }
    if modifiers.contains(KeyModifiers::CONTROL) {
        bits += 16;
    }
    bits
}

fn encode_mouse_event(
    mouse: &event::MouseEvent,
    inner: ratatui::layout::Rect,
    mode: vt100::MouseProtocolMode,
    encoding: vt100::MouseProtocolEncoding,
) -> Option<Vec<u8>> {
    if mode == vt100::MouseProtocolMode::None {
        return None;
    }
    if !rect_contains(inner, mouse.column, mouse.row) {
        return None;
    }
    let x = (mouse.column - inner.x + 1) as u32;
    let y = (mouse.row - inner.y + 1) as u32;
    let bits = mouse_modifier_bits(mouse.modifiers);
    let (code, release) = match mouse.kind {
        event::MouseEventKind::Down(button) => match mode {
            vt100::MouseProtocolMode::None => return None,
            _ => (mouse_button_code(button), false),
        },
        event::MouseEventKind::Up(button) => match mode {
            vt100::MouseProtocolMode::PressRelease
            | vt100::MouseProtocolMode::ButtonMotion
            | vt100::MouseProtocolMode::AnyMotion => (mouse_button_code(button), true),
            _ => return None,
        },
        event::MouseEventKind::Drag(button) => match mode {
            vt100::MouseProtocolMode::ButtonMotion | vt100::MouseProtocolMode::AnyMotion => {
                (mouse_button_code(button) + 32, false)
            }
            _ => return None,
        },
        event::MouseEventKind::Moved => match mode {
            vt100::MouseProtocolMode::AnyMotion => (35, false),
            _ => return None,
        },
        event::MouseEventKind::ScrollUp => (64, false),
        event::MouseEventKind::ScrollDown => (65, false),
        event::MouseEventKind::ScrollLeft => (66, false),
        event::MouseEventKind::ScrollRight => (67, false),
    };
    let code = code + bits;
    match encoding {
        vt100::MouseProtocolEncoding::Sgr => {
            let suffix = if release { 'm' } else { 'M' };
            Some(format!("\x1b[<{};{};{}{}", code, x, y, suffix).into_bytes())
        }
        vt100::MouseProtocolEncoding::Default | vt100::MouseProtocolEncoding::Utf8 => {
            let release_code = if release { 3u32 } else { code as u32 };
            let mut out = vec![27, b'[', b'M'];
            let values = [release_code + 32, x + 32, y + 32];
            if encoding == vt100::MouseProtocolEncoding::Default {
                if values.iter().any(|v| *v > 255) {
                    return None;
                }
                for v in values {
                    out.push(v as u8);
                }
            } else {
                for v in values {
                    let ch = char::from_u32(v)?;
                    let mut buf = [0u8; 4];
                    out.extend_from_slice(ch.encode_utf8(&mut buf).as_bytes());
                }
            }
            Some(out)
        }
    }
}

fn handle_terminal_mouse_event(app: &mut App, mouse: &event::MouseEvent) -> Result<Message> {
    let Some(key) = app.active_terminal.clone() else {
        return Ok(Message::Consume);
    };
    let Some(session) = app.terminals.get(&key) else {
        return Ok(Message::Consume);
    };
    let (mode, encoding) = {
        let parser = session.parser.lock().unwrap();
        let screen = parser.screen();
        (
            screen.mouse_protocol_mode(),
            screen.mouse_protocol_encoding(),
        )
    };
    let inner = app
        .ui_layout
        .terminal_inner
        .or(app.ui_layout.preview)
        .map(|r| {
            ratatui::layout::Rect::new(
                r.x.saturating_add(1),
                r.y.saturating_add(1),
                r.width.saturating_sub(2),
                r.height.saturating_sub(2),
            )
        })
        .unwrap_or_default();
    if let Some(bytes) = encode_mouse_event(mouse, inner, mode, encoding) {
        if let Some(session) = app.terminals.get_mut(&key) {
            let _ = session.send_input(&bytes);
        }
    }
    Ok(Message::Consume)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::app::{App, Focus, TerminalKey};
    use crate::tui::tasks::TaskStatus;
    use crossterm::event::{
        Event, KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
    };
    use ratatui::layout::Rect;
    use std::sync::Arc;

    struct CanonicalTempDir {
        _inner: tempfile::TempDir,
        path: std::path::PathBuf,
    }

    impl CanonicalTempDir {
        fn path(&self) -> &std::path::Path {
            &self.path
        }
    }

    fn tempdir() -> std::io::Result<CanonicalTempDir> {
        let inner = tempfile::tempdir()?;
        let path = std::fs::canonicalize(inner.path())?;
        Ok(CanonicalTempDir {
            _inner: inner,
            path,
        })
    }

    fn test_terminal_key(app: &App, path: impl Into<std::path::PathBuf>) -> TerminalKey {
        TerminalKey::new(app.backend_instance_id, path)
    }

    #[tokio::test]
    async fn workspace_tabs_restore_browsing_state_and_close_safely() -> Result<()> {
        let mut app = App::new_with_options(
            std::env::current_dir()?,
            None,
            None,
            true,
            SshCliOptions::default(),
        )
        .await?;
        let original_dir = app.current_dir.clone();
        app.sort_by = app::SortBy::Size;
        app.sort_direction = app::SortDirection::Descending;
        app.table_state.select(Some(1));
        *app.table_state.offset_mut() = 1;
        app.new_tab().await?;
        assert_eq!(app.tabs.len(), 2);
        assert_eq!(app.current_dir, original_dir);
        app.current_dir = original_dir.join("other");
        app.sort_by = app::SortBy::Date;
        app.table_state.select(Some(0));
        app.switch_tab(0).await?;
        assert_eq!(app.current_dir, original_dir);
        assert_eq!(app.sort_by, app::SortBy::Size);
        assert_eq!(app.sort_direction, app::SortDirection::Descending);
        assert_eq!(app.table_state.selected(), Some(1));
        assert_eq!(app.table_state.offset(), 1);
        app.focus = Focus::Terminal;
        assert!(app.switch_tab(1).await.is_err());
        assert!(app.new_tab().await.is_err());
        app.focus = Focus::Explorer;
        app.close_tab().await?;
        assert_eq!(app.tabs.len(), 1);
        assert!(app.close_tab().await.is_err());
        Ok(())
    }

    #[tokio::test]
    async fn action_tab_destination_pins_queued_backends() -> Result<()> {
        use crate::tui::tasks::{TaskKind, TaskManager};
        if !app::WORKSPACE_TABS_ENABLED {
            return Ok(());
        }
        let temp = tempfile::tempdir()?;
        let src = temp.path().join("src");
        let dst = temp.path().join("dst");
        std::fs::create_dir(&src)?;
        std::fs::create_dir(&dst)?;
        std::fs::write(src.join("file"), b"hello")?;
        let mut app =
            App::new_with_options(src.clone(), None, None, true, SshCliOptions::default()).await?;
        app.selected_paths.insert(src.join("file"));
        app.new_tab().await?;
        app.current_dir = dst.clone();
        app.refresh().await?;
        app.switch_tab(0).await?;
        let mut config = crate::core::config::TaskConfig::default();
        config.max_concurrent = 1;
        app.task_manager = TaskManager::new(&config);
        let (blocker, _) = app.task_manager.add_task(
            TaskKind::DuplicateSearch {
                root: "/".into(),
                options: Default::default(),
            },
            "blocker".into(),
            "/".into(),
        );
        app.task_manager.mark_running(blocker);
        let action = app
            .config
            .actions
            .iter()
            .find(|action| {
                action.operation_kind().ok().flatten()
                    == Some(crate::core::BackendOperationKind::Copy)
            })
            .unwrap()
            .clone();
        app.execute_action_task(&action, &[format!("tab://{}/", app.tabs[1].id)])?;
        let id = app.task_manager.tasks().last().unwrap().id;
        assert_eq!(app.task_manager.get(id).unwrap().status, TaskStatus::Queued);
        app.close_tab().await?;
        app.task_manager.mark_cancelled(blocker);
        app.pump_tasks();
        for _ in 0..100 {
            app.process_task_events();
            if app.task_manager.get(id).unwrap().status.is_terminal() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert_eq!(
            app.task_manager.get(id).unwrap().status,
            TaskStatus::Finished
        );
        assert_eq!(std::fs::read(dst.join("file"))?, b"hello");
        Ok(())
    }

    #[tokio::test]
    async fn action_destination_selection_and_stale_results() -> Result<()> {
        use crate::tui::components::{action_form::ActionFormComponent, Component};
        use crate::tui::path_input::PathSuggestion;
        if !app::WORKSPACE_TABS_ENABLED {
            return Ok(());
        }
        let dir = tempdir()?;
        let mut app = App::new_with_options(
            dir.path().to_path_buf(),
            None,
            None,
            true,
            SshCliOptions::default(),
        )
        .await?;
        let action = app
            .config
            .actions
            .iter()
            .find(|action| {
                action.operation_kind().ok().flatten()
                    == Some(crate::core::BackendOperationKind::Copy)
            })
            .unwrap()
            .clone();
        app.action_placeholders = action.placeholders();
        app.action_inputs = vec![String::new(); app.action_placeholders.len()];
        app.pending_action = Some(action);
        app.input_mode = app::InputMode::Action;
        app.action_focus_idx = 0;
        app.action_destination_changed();
        let stale = app.path_suggestion_request_id;
        app.action_destination_changed();
        let expected = app.path_suggestions.clone();
        app.apply_path_suggestions_event(
            stale,
            Ok(vec![PathSuggestion {
                value: "stale".into(),
                is_dir: true,
            }]),
        );
        assert_eq!(app.path_suggestions, expected);

        let mut form = ActionFormComponent::new();
        form.handle_event(&Event::Key(KeyEvent::from(KeyCode::Down)), &mut app)
            .await?;
        form.handle_event(&Event::Key(KeyEvent::from(KeyCode::Enter)), &mut app)
            .await?;
        assert!(app.action_inputs[0].starts_with("tab://1["));
        app.action_inputs[0].clear();
        app.action_destination_changed();
        let backend = ratatui::backend::TestBackend::new(120, 40);
        let mut terminal = ratatui::Terminal::new(backend)?;
        terminal.draw(|frame| form.draw(frame, frame.area(), &mut app))?;
        let row = form.suggestion_rect(0).expect("tab candidate visible");
        form.handle_event(&Event::Mouse(mouse_left_down(row.x, row.y)), &mut app)
            .await?;
        assert!(app.action_inputs[0].starts_with("tab://1["));
        Ok(())
    }

    #[tokio::test]
    async fn uri_completion_parses_remote_paths_without_connecting() -> Result<()> {
        let dir = tempdir()?;
        let app = App::new_with_options(
            dir.path().to_path_buf(),
            None,
            None,
            true,
            SshCliOptions::default(),
        )
        .await?;
        let (_, ssh, encoded) = app
            .uri_completion_target("ssh://user@example.com:2222/foo/fi%25")
            .unwrap();
        assert!(encoded);
        assert_eq!(ssh.actual_dir, PathBuf::from("/foo/"));
        assert_eq!(ssh.partial, "fi%");
        assert_eq!(ssh.display_prefix, "ssh://user@example.com:2222/foo/");
        let (_, rc, encoded) = app.uri_completion_target("rc://archive/foo/ba").unwrap();
        assert!(!encoded);
        assert_eq!(rc.actual_dir, PathBuf::from("foo/"));
        assert_eq!(rc.partial, "ba");
        assert!(app.uri_completion_target("rc://-bad/foo").is_none());
        Ok(())
    }

    #[tokio::test]
    async fn go_to_tab_uri_switches_to_selected_tab_and_path() -> Result<()> {
        let dir = tempdir()?;
        let other = dir.path().join("other");
        let child = other.join("child");
        std::fs::create_dir_all(&child)?;
        let mut app = App::new_with_options(
            dir.path().to_path_buf(),
            None,
            None,
            true,
            SshCliOptions::default(),
        )
        .await?;
        if !app::WORKSPACE_TABS_ENABLED {
            assert!(app.navigate_to("tab://1/child").await.is_err());
            return Ok(());
        }
        app.new_tab().await?;
        app.current_dir = other;
        app.refresh().await?;
        let id = app.tabs[1].id;
        app.switch_tab(0).await?;
        app.navigate_to(&format!("tab://{id}[renamed]/child"))
            .await?;
        assert_eq!(app.active_tab, 1);
        assert_eq!(app.current_dir, child);
        assert!(app
            .navigate_to(&format!("tab://{id}/../outside"))
            .await
            .is_err());
        Ok(())
    }

    #[tokio::test]
    async fn task_result_from_another_backend_does_not_change_active_view() -> Result<()> {
        use crate::core::StorageLocation;
        use crate::tui::tasks::TaskKind;
        let mut app = App::new_with_options(
            std::env::current_dir()?,
            None,
            None,
            true,
            SshCliOptions::default(),
        )
        .await?;
        let original_dir = app.current_dir.clone();
        let (id, _) = app.task_manager.add_task(
            TaskKind::Terminal {
                path: "/remote/file".into(),
                command: "true".into(),
            },
            "remote".into(),
            "/remote".into(),
        );
        app.task_manager.get_mut(id).unwrap().origin_location = Some(StorageLocation {
            backend_instance_id: u64::MAX,
            path: "/remote".into(),
            uri: "ssh://example/remote".into(),
        });
        app.open_task_at(0).await;
        assert_eq!(app.current_dir, original_dir);
        assert_ne!(app.focus, Focus::Terminal);
        Ok(())
    }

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
        let target_key = test_terminal_key(&app, target.clone());
        app.terminals.insert(target_key.clone(), session);
        app.active_terminal = Some(target_key.clone());
        app.focus = Focus::Terminal;

        // Let the child shell put the PTY into raw mode before sending input.
        tokio::time::sleep(Duration::from_millis(150)).await;
        let esc = Event::Key(KeyEvent::new(KeyCode::Esc, KeyModifiers::empty()));
        handle_terminal_event(&mut app, &esc).await?;

        for _ in 0..200 {
            if std::fs::metadata(&output)
                .map(|m| m.len() >= 1)
                .unwrap_or(false)
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(std::fs::read(&output)?, vec![27]);
        assert_eq!(app.focus, Focus::Terminal);
        assert_eq!(app.active_terminal, Some(target_key));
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
        let target_key = test_terminal_key(&app, target.clone());
        app.terminals.insert(target_key.clone(), session);
        app.active_terminal = Some(target_key.clone());
        app.focus = Focus::Terminal;

        let esc = Event::Key(KeyEvent::new(KeyCode::Esc, KeyModifiers::empty()));
        handle_terminal_event(&mut app, &esc).await?;
        assert_eq!(app.focus, Focus::Terminal);
        handle_terminal_event(&mut app, &esc).await?;
        assert_eq!(app.focus, Focus::Explorer);
        assert_eq!(app.active_terminal, None);
        assert!(app.terminals.contains_key(&target_key));

        // Reattach and verify the global Ctrl+] recovery key also detaches.
        app.active_terminal = Some(target_key.clone());
        app.focus = Focus::Terminal;
        let ctrl_bracket = KeyEvent::new(KeyCode::Char(']'), KeyModifiers::CONTROL);
        assert!(is_global_escape(&ctrl_bracket));
        handle_global_escape(&mut app);
        assert_eq!(app.focus, Focus::Explorer);
        assert_eq!(app.active_terminal, None);
        assert!(app.terminals.contains_key(&target_key));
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

        app.notify(
            crate::tui::notifications::NotificationLevel::Error,
            "Task 'x' cancelled",
        );
        assert!(clear_error_on_escape(&mut app, &esc));
        assert!(app.notifications.current().is_none());

        // Esc in terminal focus must be forwarded, not consumed to clear UI.
        app.focus = Focus::Terminal;
        app.notify(
            crate::tui::notifications::NotificationLevel::Error,
            "banner",
        );
        assert!(!clear_error_on_escape(&mut app, &esc));
        assert!(app.notifications.current().is_some());

        // Other keys do not clear it.
        app.focus = Focus::Explorer;
        let other = Event::Key(KeyEvent::new(KeyCode::Char('x'), KeyModifiers::NONE));
        assert!(!clear_error_on_escape(&mut app, &other));
        assert!(app.notifications.current().is_some());
        Ok(())
    }

    #[tokio::test]
    async fn test_app_init() -> Result<()> {
        let dir = tempdir()?;
        let db_dir = tempdir()?;
        let db_path = db_dir.path().join("test.db");
        let mut app = App::new(dir.path().to_path_buf(), db_path, None, false).await?;
        app.refresh().await?;
        assert!(app.table_state.selected().is_some());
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
        })
        .await?;
        assert_eq!(app.focus, Focus::Explorer);

        // Click preview
        app.handle_mouse_event(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: 15,
            row: 5,
            modifiers: KeyModifiers::empty(),
        })
        .await?;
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
        assert!(app
            .notifications
            .current_message()
            .unwrap_or("")
            .contains("already"));

        app.notifications.dismiss_all();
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
        let config_path = db_dir.path().join("tmado.toml");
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
        assert_eq!(
            app.task_manager.get(id).unwrap().status,
            TaskStatus::Finished
        );
        assert!(!app
            .terminals
            .contains_key(&test_terminal_key(&app, target.clone())));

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
        assert_eq!(
            app.task_manager.get(running).unwrap().status,
            TaskStatus::Cancelled
        );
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
        assert!(app.pending_delete_confirm.is_some());
        assert!(app.task_manager.tasks().is_empty());
        app.confirm_pending_delete();
        assert!(app.pending_delete_confirm.is_none());
        assert_eq!(app.task_manager.tasks().len(), 1);
        assert!(matches!(
            &app.task_manager.tasks()[0].kind,
            crate::tui::tasks::TaskKind::DeleteFiles { .. }
        ));
        for _ in 0..200 {
            app.tick_tasks().await;
            if !app.task_manager.tasks()[0].status.is_active() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }

        assert!(!file_path.exists());
        assert!(app.selected_paths.is_empty());
        assert_eq!(app.task_manager.tasks()[0].status, TaskStatus::Finished);
        assert!(app
            .notifications
            .current_message()
            .unwrap_or("")
            .contains("Deleted 1"));
        Ok(())
    }

    #[tokio::test]
    async fn test_delete_marked_partial_failure_keeps_failed_selection() -> Result<()> {
        use crate::tui::tasks::TaskKind;

        let dir = tempdir()?;
        let db_dir = tempdir()?;
        let file_path = dir.path().join("remove_me.txt");
        let missing_path = dir.path().join("missing.txt");
        std::fs::write(&file_path, b"data")?;
        let mut app = App::new(
            dir.path().to_path_buf(),
            db_dir.path().join("test.db"),
            None,
            false,
        )
        .await?;
        app.refresh().await?;
        app.selected_paths.insert(file_path.clone());
        app.selected_paths.insert(missing_path.clone());
        app.delete_marked().await?;
        app.confirm_pending_delete();
        assert!(matches!(
            &app.task_manager.tasks()[0].kind,
            TaskKind::DeleteFiles { .. }
        ));
        for _ in 0..200 {
            app.tick_tasks().await;
            if !app.task_manager.tasks()[0].status.is_active() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert!(!file_path.exists());
        assert!(!app.selected_paths.contains(&file_path));
        assert!(app.selected_paths.contains(&missing_path));
        let task = &app.task_manager.tasks()[0];
        assert!(matches!(task.status, TaskStatus::Failed(_)));
        assert!(matches!(
            task.result,
            Some(crate::core::TaskData::Deleted { .. })
        ));
        assert!(app
            .notifications
            .current_message()
            .unwrap_or("")
            .contains("Task #1"));
        Ok(())
    }

    #[tokio::test]
    async fn test_smart_mark_runs_as_task_and_applies_marks() -> Result<()> {
        use crate::core::duplicate::SmartMarkCriterion;
        use crate::tui::tasks::TaskKind;
        use std::time::{Duration, SystemTime};

        let dir = tempdir()?;
        let db_dir = tempdir()?;
        let old = dir.path().join("old.txt");
        let new = dir.path().join("new.txt");
        std::fs::write(&old, b"old")?;
        std::fs::write(&new, b"new")?;
        let old_time = SystemTime::now() - Duration::from_secs(60);
        std::fs::File::options()
            .write(true)
            .open(&old)?
            .set_modified(old_time)?;
        let mut app = App::new(
            dir.path().to_path_buf(),
            db_dir.path().join("test.db"),
            None,
            false,
        )
        .await?;
        app.refresh().await?;
        app.view_mode = ViewMode::Duplicates;
        app.focus = Focus::DuplicateGroups;
        app.duplicates = duplicate_groups(vec![("h", vec![old.clone(), new.clone()])]);
        app.list_state.select(Some(0));
        // A stale mark on the keeper must be cleared when SmartMark succeeds.
        mark_duplicate_path(&mut app, &new);
        app.mark_smart(SmartMarkCriterion::KeepNewest).await?;
        assert!(matches!(
            &app.task_manager.tasks()[0].kind,
            TaskKind::SmartMark { .. }
        ));
        for _ in 0..200 {
            app.tick_tasks().await;
            if !app.task_manager.tasks()[0].status.is_active() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(has_duplicate_mark(&app, &old));
        assert!(!has_duplicate_mark(&app, &new));
        assert_eq!(app.task_manager.tasks()[0].status, TaskStatus::Finished);
        assert_eq!(
            app.notifications.current_message(),
            Some("Smart mark: Marked 1 file(s)")
        );
        Ok(())
    }

    #[tokio::test]
    async fn test_smart_mark_scope_criteria_and_mark_replacement() -> Result<()> {
        use crate::core::duplicate::SmartMarkCriterion;
        use crate::tui::tasks::TaskKind;
        use std::time::{Duration, SystemTime};

        let dir = tempdir()?;
        let db_dir = tempdir()?;
        let group_a_old = dir.path().join("a_old.txt");
        let group_a_new = dir.path().join("a_new.txt");
        let group_b_old = dir.path().join("b_old.txt");
        let group_b_new = dir.path().join("b_new.txt");
        for path in [&group_a_old, &group_a_new, &group_b_old, &group_b_new] {
            std::fs::write(path, "same")?;
        }
        for path in [&group_a_old, &group_b_old] {
            let old_time = SystemTime::now() - Duration::from_secs(60);
            std::fs::File::options()
                .write(true)
                .open(path)?
                .set_modified(old_time)?;
        }
        let mut app = App::new(
            dir.path().to_path_buf(),
            db_dir.path().join("test.db"),
            None,
            false,
        )
        .await?;
        app.refresh().await?;
        app.view_mode = ViewMode::Duplicates;
        app.focus = Focus::DuplicateGroups;
        app.duplicates = duplicate_groups(vec![
            ("hash_a", vec![group_a_old.clone(), group_a_new.clone()]),
            ("hash_b", vec![group_b_old.clone(), group_b_new.clone()]),
        ]);
        app.list_state.select(Some(0));
        app.path_list_state.select(Some(0));

        app.mark_smart(SmartMarkCriterion::KeepOldest).await?;
        assert!(matches!(
            &app.task_manager.tasks()[0].kind,
            TaskKind::SmartMark { groups, criterion }
                if groups.len() == 2 && *criterion == SmartMarkCriterion::KeepOldest
        ));
        for _ in 0..200 {
            app.tick_tasks().await;
            if !app.task_manager.tasks()[0].status.is_active() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(has_duplicate_mark(&app, &group_a_new));
        assert!(has_duplicate_mark(&app, &group_b_new));
        assert!(!has_duplicate_mark(&app, &group_a_old));
        assert!(!has_duplicate_mark(&app, &group_b_old));

        // Paths focus limits SmartMark to the selected group and replaces its
        // marks without touching another group's marks.
        app.focus = Focus::DuplicatePaths;
        app.list_state.select(Some(0));
        app.mark_smart(SmartMarkCriterion::KeepNewest).await?;
        assert!(matches!(
            &app.task_manager.tasks()[1].kind,
            TaskKind::SmartMark { groups, criterion }
                if groups.len() == 1 && *criterion == SmartMarkCriterion::KeepNewest
        ));
        for _ in 0..200 {
            app.tick_tasks().await;
            if !app.task_manager.tasks()[1].status.is_active() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(has_duplicate_mark(&app, &group_a_old));
        assert!(!has_duplicate_mark(&app, &group_a_new));
        assert!(has_duplicate_mark(&app, &group_b_new));
        assert!(!has_duplicate_mark(&app, &group_b_old));

        // L key dispatches the longest-path criterion through the component.
        app.focus = Focus::DuplicateGroups;
        let mut duplicate = crate::tui::components::duplicate::DuplicateComponent::new();
        duplicate
            .handle_event(
                &Event::Key(KeyEvent::new(KeyCode::Char('L'), KeyModifiers::NONE)),
                &mut app,
            )
            .await?;
        assert!(matches!(
            &app.task_manager.tasks()[2].kind,
            TaskKind::SmartMark { groups, criterion }
                if groups.len() == 2 && *criterion == SmartMarkCriterion::KeepLongestPath
        ));
        let third_id = app.task_manager.tasks()[2].id;
        app.cancel_task_by_id(third_id);
        Ok(())
    }

    #[tokio::test]
    async fn test_duplicates_wheel_scrolls_hovered_pane_without_stealing_focus() -> Result<()> {
        use crate::tui::components::duplicate::DuplicateComponent;
        use crate::tui::components::Component;

        let dir = tempdir()?;
        let db_dir = tempdir()?;
        let mut app = App::new(
            dir.path().to_path_buf(),
            db_dir.path().join("test.db"),
            None,
            false,
        )
        .await?;
        app.view_mode = ViewMode::Duplicates;
        app.duplicates = duplicate_groups(vec![
            ("hash_a", vec![dir.path().join("a1"), dir.path().join("a2")]),
            ("hash_b", vec![dir.path().join("b1"), dir.path().join("b2")]),
        ]);
        app.list_state.select(Some(0));
        app.path_list_state.select(Some(0));
        app.ui_layout.list = Rect::new(0, 0, 40, 20);
        app.ui_layout.paths = Some(Rect::new(40, 0, 60, 20));
        app.ui_layout.duplicate_paths_list = Some(Rect::new(41, 2, 58, 17));
        let mut duplicate = DuplicateComponent::new();

        app.focus = Focus::DuplicatePaths;
        duplicate
            .handle_event(
                &Event::Mouse(MouseEvent {
                    kind: MouseEventKind::ScrollDown,
                    column: 2,
                    row: 2,
                    modifiers: KeyModifiers::NONE,
                }),
                &mut app,
            )
            .await?;
        assert_eq!(app.list_state.selected(), Some(1));
        assert_eq!(app.path_list_state.selected(), Some(0));
        assert_eq!(app.focus, Focus::DuplicatePaths);

        app.config.reverse_scroll = true;
        duplicate
            .handle_event(
                &Event::Mouse(MouseEvent {
                    kind: MouseEventKind::ScrollDown,
                    column: 2,
                    row: 2,
                    modifiers: KeyModifiers::NONE,
                }),
                &mut app,
            )
            .await?;
        assert_eq!(app.list_state.selected(), Some(0));

        app.config.reverse_scroll = false;
        app.focus = Focus::DuplicateGroups;
        duplicate
            .handle_event(
                &Event::Mouse(MouseEvent {
                    kind: MouseEventKind::ScrollDown,
                    column: 50,
                    row: 3,
                    modifiers: KeyModifiers::NONE,
                }),
                &mut app,
            )
            .await?;
        assert_eq!(app.path_list_state.selected(), Some(1));
        assert_eq!(app.focus, Focus::DuplicateGroups);
        Ok(())
    }

    #[tokio::test]
    async fn test_duplicate_search_completion_notification() -> Result<()> {
        use crate::core::TaskData;
        use crate::tui::tasks::{TaskEvent, TaskKind, TaskUpdate};
        let dir = tempdir()?;
        let db_dir = tempdir()?;
        let mut app = App::new(
            dir.path().to_path_buf(),
            db_dir.path().join("test.db"),
            None,
            false,
        )
        .await?;
        let root = dir.path().to_path_buf();
        let (id, _) = app.task_manager.add_task(
            TaskKind::DuplicateSearch {
                root,
                options: Default::default(),
            },
            "Duplicates".into(),
            dir.path().to_path_buf(),
        );
        app.task_manager.mark_running(id);
        app.task_manager
            .sender()
            .send(TaskEvent {
                task_id: id,
                update: TaskUpdate::Finished {
                    message: "Found 2 duplicate groups".into(),
                    data: Some(TaskData::Duplicates(vec![])),
                },
            })
            .map_err(|error| anyhow::anyhow!(error))?;
        app.process_task_events();
        let notification = app.notifications.current().expect("completion notice");
        assert_eq!(
            notification.level,
            crate::tui::notifications::NotificationLevel::Success
        );
        assert_eq!(notification.message, "Found 2 duplicate groups");
        Ok(())
    }

    #[tokio::test]
    async fn test_duplicates_prefix_mouse_jump_and_marquee() -> Result<()> {
        use crate::tui::components::duplicate::DuplicateComponent;
        use crate::tui::components::Component;
        use ratatui::backend::TestBackend;

        let dir = tempdir()?;
        let db_dir = tempdir()?;
        let common = dir
            .path()
            .join("a_very_long_common_directory_prefix_for_marquee");
        let first_dir = common.join("first_subdirectory");
        let second_dir = common.join("second_subdirectory");
        std::fs::create_dir_all(&first_dir)?;
        std::fs::create_dir_all(&second_dir)?;
        let p1 = first_dir.join("duplicate_filename_with_long_name_alpha.txt");
        let p2 = second_dir.join("duplicate_filename_with_long_name_beta.txt");
        std::fs::write(&p1, "dup")?;
        std::fs::write(&p2, "dup")?;
        let mut app = App::new(
            dir.path().to_path_buf(),
            db_dir.path().join("test.db"),
            None,
            false,
        )
        .await?;
        app.view_mode = ViewMode::Duplicates;
        app.focus = Focus::DuplicateGroups;
        app.duplicates = duplicate_groups(vec![("hash", vec![p1.clone(), p2.clone()])]);
        app.list_state.select(Some(0));
        app.path_list_state.select(Some(0));
        let mut duplicate = DuplicateComponent::new();
        let mut terminal = ratatui::Terminal::new(TestBackend::new(60, 20))?;
        terminal.draw(|f| duplicate.draw(f, Rect::new(0, 0, 60, 20), &mut app))?;
        let header = app
            .ui_layout
            .duplicate_paths_header
            .expect("common prefix header");
        let text = rendered_text(&terminal);
        assert!(text.contains("Common:"));
        assert!(app.duplicate_prefix_marquee.is_animating());
        assert!(app.marquee_animation_active());

        // Header click is consumed without changing focus or selection.
        duplicate
            .handle_event(
                &Event::Mouse(mouse_left_down(header.x + 1, header.y)),
                &mut app,
            )
            .await?;
        assert_eq!(app.focus, Focus::DuplicateGroups);
        assert_eq!(app.path_list_state.selected(), Some(0));

        // Double-clicking a path row jumps to its location in Explorer.
        let list = app.ui_layout.duplicate_paths_list.expect("paths list rect");
        let second_row = list.y + 1;
        let click = mouse_left_down(list.x + 10, second_row);
        duplicate
            .handle_event(&Event::Mouse(click), &mut app)
            .await?;
        assert_eq!(app.path_list_state.selected(), Some(1));
        duplicate
            .handle_event(&Event::Mouse(click), &mut app)
            .await?;
        assert_eq!(app.view_mode, ViewMode::Explorer);
        assert_eq!(app.current_dir, second_dir);
        assert_eq!(
            app.entries
                .get(app.table_state.selected().unwrap())
                .map(|entry| entry.path.clone()),
            Some(p2)
        );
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
        })
        .await?;
        assert_eq!(app.table_state.selected(), Some(2));
        assert_eq!(app.focus, Focus::Explorer);
        Ok(())
    }

    #[tokio::test]
    async fn test_iterm2_and_halfblocks_image_preview_render() -> Result<()> {
        use crate::tui::events::PreviewData;
        use ratatui::backend::TestBackend;
        use ratatui::widgets::{Block, Borders};
        use ratatui_image::picker::ProtocolType;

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
            app.render_image_preview(
                f,
                Rect::new(0, 0, 60, 20),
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
        assert!(symbols.contains('▀') || symbols.contains('▄'));

        // iTerm2
        let mut picker = ratatui_image::picker::Picker::halfblocks();
        picker.set_protocol_type(ProtocolType::Iterm2);
        app.picker = Some(picker);
        app.preview_protocol = Some("iTerm2");
        app.apply_preview_data(image_path.clone(), PreviewData::Image(dyn_img));
        let mut terminal = ratatui::Terminal::new(TestBackend::new(80, 24))?;
        terminal.draw(|f| {
            app.render_image_preview(
                f,
                Rect::new(0, 0, 60, 20),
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
        assert!(lines
            .iter()
            .flat_map(|l| l.spans.iter())
            .any(|s| s.style.fg.is_some()));
    }

    #[test]
    fn test_visual_fixture_images_render_with_halfblocks() -> Result<()> {
        use ratatui::buffer::Buffer;
        use ratatui::widgets::StatefulWidget;
        let fixture_dir =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/visual");
        let picker = ratatui_image::picker::Picker::halfblocks();
        let area = Rect::new(0, 0, 60, 20);
        let mut image_count = 0;
        for entry in std::fs::read_dir(&fixture_dir)? {
            let path = entry?.path();
            if !crate::core::image_format::is_image_preview(&path) {
                continue;
            }
            assert!(std::fs::metadata(&path)?.len() < 1_048_576);
            let image = image::open(&path)?;
            let mut protocol = picker.new_resize_protocol(image);
            let mut buffer = Buffer::empty(area);
            StatefulWidget::render(
                ratatui_image::StatefulImage::default(),
                area,
                &mut buffer,
                &mut protocol,
            );
            let symbols: String = buffer.content().iter().map(|c| c.symbol()).collect();
            assert!(symbols.contains('▀'), "no Halfblocks output for {:?}", path);
            image_count += 1;
        }
        assert!(image_count >= 9);
        Ok(())
    }

    #[tokio::test]
    async fn test_image_preview_fills_frame_and_zooms() -> Result<()> {
        use crate::tui::events::PreviewData;
        use ratatui::backend::TestBackend;
        use ratatui::widgets::{Block, Borders};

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
        let mut render = |app: &mut App| -> Result<ratatui::layout::Size> {
            terminal.draw(|f| {
                app.render_image_preview(
                    f,
                    Rect::new(0, 0, 60, 20),
                    Block::default().borders(Borders::ALL),
                );
            })?;
            app.preview_image
                .as_ref()
                .map(|p| p.size())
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
        assert_eq!(
            app.active_terminal,
            Some(test_terminal_key(&app, path.clone()))
        );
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
        assert!(!app.show_hidden);
        assert!(app
            .entries
            .iter()
            .all(|e| e.path.file_name().and_then(|n| n.to_str()) != Some(".hidden")));

        let visible_path = dir.path().join("visible.txt");
        select_path(&mut app, &visible_path);
        app.toggle_hidden_files().await?;
        assert!(app.show_hidden);
        assert!(!app.config.show_hidden);
        assert!(app
            .entries
            .iter()
            .any(|e| e.path.file_name().and_then(|n| n.to_str()) == Some(".hidden")));
        assert_eq!(
            app.current_preview_path().as_deref(),
            Some(visible_path.as_path())
        );
        assert_eq!(
            app.notifications.current_message(),
            Some("Hidden files: shown")
        );

        // Cached entries are rebuilt without re-reading the backend.
        std::fs::remove_dir_all(dir.path())?;
        let hidden_path = app.current_dir.join(".hidden");
        select_path(&mut app, &hidden_path);
        app.toggle_hidden_files().await?;
        assert!(!app.show_hidden);
        assert!(app
            .entries
            .iter()
            .all(|e| e.path.file_name().and_then(|n| n.to_str()) != Some(".hidden")));
        assert_eq!(
            app.current_preview_path().as_deref(),
            Some(visible_path.as_path())
        );
        assert_eq!(
            app.notifications.current_message(),
            Some("Hidden files: hidden")
        );
        Ok(())
    }

    #[tokio::test]
    async fn test_hidden_files_initial_config_filter_and_empty_entries() -> Result<()> {
        let dir = tempdir()?;
        let db_dir = tempdir()?;
        std::fs::write(dir.path().join(".hidden"), "secret")?;
        std::fs::write(dir.path().join("alpha.txt"), "a")?;
        let config_path = db_dir.path().join("config.toml");
        std::fs::write(
            &config_path,
            "show_hidden = true\nshow_dotdot = false\nshow_current = false\n",
        )?;
        let mut app = App::new(
            dir.path().to_path_buf(),
            db_dir.path().join("test.db"),
            Some(config_path),
            false,
        )
        .await?;
        assert!(app.show_hidden);
        assert!(app.config.show_hidden);
        assert!(app
            .entries
            .iter()
            .any(|entry| entry.path.ends_with(".hidden")));

        app.set_name_filter("alpha".into());
        app.toggle_hidden_files().await?;
        assert!(!app.show_hidden);
        assert!(app.config.show_hidden);
        assert!(app
            .entries
            .iter()
            .any(|entry| entry.path.ends_with("alpha.txt")));
        assert!(app
            .entries
            .iter()
            .all(|entry| !entry.path.ends_with(".hidden")));

        app.clear_name_filter();
        assert!(app
            .entries
            .iter()
            .all(|entry| !entry.path.ends_with(".hidden")));

        app.set_name_filter("hidden".into());
        assert!(app.entries.is_empty());
        app.toggle_hidden_files().await?;
        assert!(app
            .entries
            .iter()
            .any(|entry| entry.path.ends_with(".hidden")));
        app.toggle_hidden_files().await?;
        assert!(app.entries.is_empty());
        assert_eq!(app.table_state.selected(), None);
        Ok(())
    }

    #[tokio::test]
    async fn test_hidden_toggle_key_and_ui_feedback() -> Result<()> {
        use crate::tui::components::explorer::ExplorerComponent;
        use crate::tui::components::guide_overlay::GuideOverlayComponent;
        use crate::tui::components::{Component, Message};
        use ratatui::backend::TestBackend;

        let dir = tempdir()?;
        let db_dir = tempdir()?;
        std::fs::write(dir.path().join("file.txt"), "hello")?;
        let mut app = App::new(
            dir.path().to_path_buf(),
            db_dir.path().join("test.db"),
            None,
            false,
        )
        .await?;
        app.refresh().await?;
        let mut explorer = ExplorerComponent::new();
        let mut terminal = ratatui::Terminal::new(TestBackend::new(100, 50))?;
        let dot = Event::Key(KeyEvent::new(KeyCode::Char('.'), KeyModifiers::NONE));

        let msg = explorer.handle_event(&dot, &mut app).await?;
        assert!(matches!(msg, Message::Consume));
        assert!(app.show_hidden);
        terminal.draw(|f| explorer.draw(f, f.area(), &mut app))?;
        assert!(rendered_text(&terminal).contains("Files [Hidden]"));

        let mut guide = GuideOverlayComponent::new();
        app.show_guide_overlay = true;
        terminal.draw(|f| guide.draw(f, f.area(), &mut app))?;
        let text = rendered_text(&terminal);
        assert!(text.contains("Toggle hidden files"));
        assert!(text.contains("currently shown"));

        let msg = explorer.handle_event(&dot, &mut app).await?;
        assert!(matches!(msg, Message::Consume));
        assert!(!app.show_hidden);
        terminal.draw(|f| guide.draw(f, f.area(), &mut app))?;
        let text = rendered_text(&terminal);
        assert!(text.contains("currently hidden"));
        assert!(!text.contains("Files [Hidden]"));
        Ok(())
    }

    #[tokio::test]
    async fn test_files_name_filter_uses_cached_entries() -> Result<()> {
        let dir = tempdir()?;
        let db_dir = tempdir()?;
        let db_path = db_dir.path().join("test.db");
        std::fs::write(dir.path().join("alpha.txt"), "a")?;
        std::fs::write(dir.path().join("beta.txt"), "b")?;
        let mut app = App::new(dir.path().to_path_buf(), db_path, None, false).await?;
        app.refresh().await?;
        assert!(app
            .entries
            .iter()
            .any(|entry| entry.path.ends_with("alpha.txt")));
        assert!(app
            .entries
            .iter()
            .any(|entry| entry.path.ends_with("beta.txt")));

        app.set_name_filter("ALP".to_string());
        assert!(app
            .entries
            .iter()
            .any(|entry| entry.path.ends_with("alpha.txt")));
        assert!(!app
            .entries
            .iter()
            .any(|entry| entry.path.ends_with("beta.txt")));

        app.clear_name_filter();
        assert!(app
            .entries
            .iter()
            .any(|entry| entry.path.ends_with("beta.txt")));
        Ok(())
    }

    async fn dispatch_preview_event(app: &mut App, event: BackendEvent) {
        match event {
            BackendEvent::TransferConflicts {
                task_id,
                prompt,
                reply,
            } => {
                app.receive_transfer_conflicts(task_id, prompt, reply);
            }
            BackendEvent::PreviewLoaded {
                request_id,
                path,
                data,
            } => {
                app.apply_preview_event(request_id, path, data);
            }
            BackendEvent::PreviewDecoded {
                request_id,
                path,
                result,
            } => {
                app.apply_decoded_image(request_id, path, result);
            }
            BackendEvent::PreviewEncoded { key, result } => {
                app.apply_encoded_preview(key, result);
            }
            BackendEvent::PreviewHighlighted {
                request_id,
                path,
                lines,
            } => {
                app.apply_highlighted(request_id, path, lines);
            }
            BackendEvent::FileChanged(_)
            | BackendEvent::WatcherError { .. }
            | BackendEvent::SshWatcherStopped { .. } => {}
            BackendEvent::FileInfoLoaded { .. } => {}
            BackendEvent::DirectoryLoaded {
                request_id,
                path,
                mode,
                result,
                opened,
                select_path,
            } => {
                app.apply_directory_loaded_event(
                    request_id,
                    path,
                    mode,
                    result,
                    opened,
                    select_path,
                )
                .await;
            }
            BackendEvent::PathSuggestions { request_id, result } => {
                app.apply_path_suggestions_event(request_id, result);
            }
            BackendEvent::PreviewStage {
                request_id,
                path,
                stage,
            } => {
                app.apply_preview_stage_event(request_id, path, stage);
            }
            BackendEvent::ExternalPreviewFailed {
                request_id,
                path,
                error,
            } => {
                app.handle_external_preview_failed(request_id, path, error)
                    .await;
            }
            BackendEvent::ProtocolChallengeDone {
                version,
                elapsed_ms,
            } => {
                app.apply_protocol_challenge_result(version, elapsed_ms);
            }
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

    fn duplicate_group(
        hash: &str,
        paths: Vec<std::path::PathBuf>,
    ) -> crate::core::duplicate::DuplicateGroup {
        let entries = paths
            .into_iter()
            .map(|path| {
                let modified = std::fs::metadata(&path)
                    .ok()
                    .and_then(|meta| meta.modified().ok())
                    .map(chrono::DateTime::<chrono::Utc>::from);
                crate::core::duplicate::DuplicateEntry {
                    file: crate::core::FileRef {
                        location: 1,
                        scope_id: String::new(),
                        path,
                    },
                    modified,
                    identity: None,
                    display_name: None,
                }
            })
            .collect::<Vec<_>>();
        let size = entries
            .first()
            .and_then(|entry| std::fs::metadata(&entry.file.path).ok())
            .map(|meta| meta.len())
            .unwrap_or(0);
        crate::core::duplicate::DuplicateGroup {
            hash: crate::core::ContentHash::blake3(hash),
            size,
            entries,
        }
    }

    fn duplicate_groups(
        groups: Vec<(&str, Vec<std::path::PathBuf>)>,
    ) -> Vec<crate::core::duplicate::DuplicateGroup> {
        groups
            .into_iter()
            .map(|(hash, paths)| duplicate_group(hash, paths))
            .collect()
    }

    fn has_duplicate_mark(app: &App, path: &std::path::Path) -> bool {
        app.duplicate_marks.keys().any(|file| file.path == path)
    }

    fn mark_duplicate_path(app: &mut App, path: &std::path::Path) {
        if let Some((group, entry)) = app.duplicates.iter().find_map(|group| {
            group
                .entries
                .iter()
                .find(|entry| entry.file.path == path)
                .map(|entry| (group, entry))
        }) {
            let validation =
                crate::core::duplicate::DuplicateValidation::from_group_entry(group, entry);
            app.duplicate_marks.insert(entry.file.clone(), validation);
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
        assert!(
            app.preview_loading.is_some(),
            "placeholder should remain until encode completes"
        );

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
        assert_ne!(
            app.preview_render_key,
            Some(app.preview_pending_key.unwrap())
        );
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
                && app
                    .preview_service
                    .as_ref()
                    .map(|s| s.cache_entries())
                    .unwrap_or(0)
                    >= 3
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
        assert!(["| Loading", "/ Loading", "- Loading", "\\ Loading"]
            .iter()
            .any(|p| text.starts_with(p)));
        Ok(())
    }

    #[tokio::test]
    async fn test_explorer_draws_visible_rows_with_offset() -> Result<()> {
        use crate::tui::components::{explorer::ExplorerComponent, Component};
        use ratatui::backend::TestBackend;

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
        use crossterm::event::{KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
        let dir = tempdir()?;
        let db_dir = tempdir()?;
        let db_path = db_dir.path().join("test.db");
        let image_path = dir.path().join("photo.png");
        image::RgbaImage::from_pixel(32, 32, image::Rgba([10, 20, 30, 255])).save(&image_path)?;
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
        use crate::core::config::PreviewSettings;
        use crate::tui::events::{BackendEvent, PreviewData, TuiEvent};
        use crate::tui::preview_service::{
            build_decode_request, DecodeKind, HighlightRequest, ImageCacheKey, PreviewService,
        };
        use ratatui::backend::TestBackend;
        use ratatui::widgets::{Block, Borders};
        use std::time::Instant;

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
        assert!(matches!(
            worker_decode_event,
            Some(BackendEvent::PreviewDecoded { result: Ok(_), .. })
        ));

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
        assert!(matches!(
            cache_hit_event,
            Some(BackendEvent::PreviewDecoded { result: Ok(_), .. })
        ));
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
        sync_app.apply_preview_data(
            image_path.clone(),
            PreviewData::Image(image::open(&fixture)?),
        );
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
            syntax: None,
        });
        let async_highlight_request = start.elapsed();
        let start_wait = Instant::now();
        match recv_backend_event(&mut hl_rx).await {
            Some(BackendEvent::PreviewHighlighted { lines, .. }) => assert!(!lines.is_empty()),
            _ => anyhow::bail!("missing highlight event"),
        }
        let async_highlight_total = async_highlight_request + start_wait.elapsed();

        println!("=== preview performance benchmark (debug build) ===");
        println!(
            "old decode from file        : {:.2} ms",
            old_file_decode.as_secs_f64() * 1000.0
        );
        println!(
            "old decode from memory      : {:.2} ms",
            old_mem_decode.as_secs_f64() * 1000.0
        );
        println!(
            "new worker decode roundtrip : {:.2} ms",
            worker_decode.as_secs_f64() * 1000.0
        );
        println!(
            "new cache hit decode        : {:.3} ms",
            cache_hit.as_secs_f64() * 1000.0
        );
        println!(
            "  decoded={} cache_hits={}",
            service_stats.decoded, service_stats.cache_hits
        );
        println!(
            "old sync render (encode)    : {:.2} ms",
            sync_render_block.as_secs_f64() * 1000.0
        );
        println!(
            "old 10x zoom UI (blocking)  : {:.2} ms",
            sync_ten_zoom_ui.as_secs_f64() * 1000.0
        );
        println!(
            "new async render request    : {:.3} ms",
            async_render_request.as_secs_f64() * 1000.0
        );
        println!(
            "new 10x zoom UI request     : {:.3} ms",
            ten_zoom_ui.as_secs_f64() * 1000.0
        );
        println!(
            "new 10x zoom until latest   : {:.2} ms",
            ten_zoom_total.as_secs_f64() * 1000.0
        );
        println!(
            "  encoded={} superseded={} cache_bytes={}",
            app_stats.encoded,
            app_stats.encode_superseded,
            app.preview_service
                .as_ref()
                .map(|s| s.cache_bytes())
                .unwrap_or(0)
        );
        println!(
            "old sync highlight ({}KB)    : {:.2} ms",
            content_kb,
            sync_highlight.as_secs_f64() * 1000.0
        );
        println!(
            "new highlight request       : {:.3} ms",
            async_highlight_request.as_secs_f64() * 1000.0
        );
        println!(
            "new highlight roundtrip     : {:.2} ms",
            async_highlight_total.as_secs_f64() * 1000.0
        );

        // Coalescing comparison: two rapid encode requests for the same image.
        async fn rapid_encode_roundtrip(
            delay_ms: u64,
            fixture: &std::path::Path,
        ) -> Result<(
            std::time::Duration,
            crate::tui::preview_service::PreviewStatsSnapshot,
        )> {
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
        let (no_coalesce_time, no_coalesce_stats) = rapid_encode_roundtrip(0, &fixture).await?;
        let (coalesce_time, coalesce_stats) = rapid_encode_roundtrip(20, &fixture).await?;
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
            use crate::tui::preview_service::{
                encode_image, EncodeRequest, PreviewImage, PreviewRenderKey,
            };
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
            println!(
                "large 4096x2730 fit (first, builds level): {:.1} ms",
                large_fit.as_secs_f64() * 1000.0
            );
            println!(
                "large 4096x2730 fit (cached level)      : {:.1} ms",
                large_fit_cached.as_secs_f64() * 1000.0
            );
            println!(
                "large 4096x2730 zoom4 pan (new level)   : {:.1} ms",
                large_zoom_pan.as_secs_f64() * 1000.0
            );
            println!(
                "large 4096x2730 zoom4 pan (cached)      : {:.1} ms",
                large_pan_cached.as_secs_f64() * 1000.0
            );
        }
        Ok(())
    }

    fn mouse_left_down(column: u16, row: u16) -> MouseEvent {
        MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column,
            row,
            modifiers: KeyModifiers::empty(),
        }
    }

    #[tokio::test]
    async fn test_preview_edit_titles_and_image_edit_suppression() -> Result<()> {
        use crate::tui::components::preview::PreviewComponent;
        use crate::tui::events::PreviewData;
        use crossterm::event::{Event, KeyCode, KeyEvent};

        let dir = tempdir()?;
        let db_dir = tempdir()?;
        let db_path = db_dir.path().join("test.db");
        let long_name = "very_long_file_name_that_needs_truncation.txt";
        let text_path = dir.path().join(long_name);
        std::fs::write(&text_path, "hello")?;
        let image_name = "very_long_image_file_name_for_title.png";
        let image_path = dir.path().join(image_name);
        image::RgbaImage::from_pixel(8, 8, image::Rgba([1, 2, 3, 255])).save(&image_path)?;

        let mut app = App::new(dir.path().to_path_buf(), db_path, None, false).await?;
        app.picker = Some(ratatui_image::picker::Picker::halfblocks());
        app.refresh().await?;
        select_path(&mut app, &text_path);
        app.apply_preview_data(text_path.clone(), PreviewData::Text("hello".to_string()));
        let title = app.preview_title();
        assert!(title.contains("Preview: "));
        assert!(title.contains(long_name));
        assert!(!title.contains("Halfblocks"));
        assert!(!title.contains('['));
        let narrow = app.preview_title_for_width(24);
        assert!(narrow.contains('…'));
        assert!(narrow.ends_with(".txt ") || narrow.contains(".txt"));

        select_path(&mut app, &image_path);
        app.apply_preview_data(
            image_path.clone(),
            PreviewData::Image(image::open(&image_path)?),
        );
        assert!(app.is_image_preview_active());
        let image_title = app.preview_title();
        assert!(image_title.starts_with(" Preview: "));
        assert!(image_title.contains(image_name));
        assert!(image_title.contains("100%"));
        assert!(!image_title.contains("Halfblocks"));
        let narrow_image = app.preview_title_for_width(26);
        assert!(narrow_image.contains("100%"));
        assert!(narrow_image.contains('…'));

        // Edit title includes the filename and drops image zoom.
        app.active_terminal = Some(test_terminal_key(&app, image_path.clone()));
        let edit_title = app.preview_title();
        assert!(edit_title.starts_with(" Edit: "));
        assert!(edit_title.contains(image_name));
        assert!(!edit_title.contains('%'));
        app.active_terminal = None;

        // Image view forbids e/double-click Edit entry and emits Info on e.
        let task_count = app.task_manager.tasks().len();
        app.open_in_editor_for_path(&image_path)?;
        assert_eq!(app.task_manager.tasks().len(), task_count);
        assert!(app
            .notifications
            .current_message()
            .unwrap_or("")
            .contains("disabled while viewing an image"));
        app.notifications.dismiss_all();
        let mut preview = PreviewComponent::new();
        let e_key = Event::Key(KeyEvent::new(KeyCode::Char('e'), KeyModifiers::empty()));
        preview.handle_event(&e_key, &mut app).await?;
        assert_eq!(app.task_manager.tasks().len(), task_count);
        assert!(app
            .notifications
            .current_message()
            .unwrap_or("")
            .contains("disabled while viewing an image"));
        Ok(())
    }

    #[tokio::test]
    async fn test_preview_double_click_edit_requires_triple_click_from_files() -> Result<()> {
        use crossterm::event::{Event, KeyCode, KeyEvent};
        let dir = tempdir()?;
        let db_dir = tempdir()?;
        let db_path = db_dir.path().join("test.db");
        let file_path = dir.path().join("note.txt");
        std::fs::write(&file_path, "hello")?;

        let mut app = App::new(dir.path().to_path_buf(), db_path, None, false).await?;
        app.config.editor_command = Some("sh -c 'sleep 5' sh".to_string());
        app.picker = Some(ratatui_image::picker::Picker::halfblocks());
        app.refresh().await?;
        select_path(&mut app, &file_path);
        app.refresh().await?;
        app.explorer_area = Rect::new(0, 0, 40, 20);
        app.preview_area = Rect::new(40, 0, 60, 20);
        app.ui_layout.list = app.explorer_area;
        app.ui_layout.preview = Some(app.preview_area);
        app.focus = Focus::Explorer;

        let click = mouse_left_down(50, 4);
        // 1st click from Files only focuses Preview and must not arm double-click.
        app.handle_mouse_event(click).await?;
        assert_eq!(app.focus, Focus::Preview);
        assert!(app.preview_last_click.is_none());
        assert!(app.task_manager.tasks().is_empty());
        // 2nd click arms, still no Edit.
        app.handle_mouse_event(click).await?;
        assert!(app.preview_last_click.is_some());
        assert!(app.task_manager.tasks().is_empty());
        // 3rd click enters Edit and starts a terminal task.
        app.handle_mouse_event(click).await?;
        assert_eq!(app.task_manager.tasks().len(), 1);
        assert!(app.active_terminal.is_some());
        assert_eq!(app.focus, Focus::Terminal);
        assert!(app.preview_title().starts_with(" Edit: "));
        if let Some(task) = app.task_manager.tasks().last() {
            app.cancel_task_by_id(task.id);
        }

        // Disabled setting suppresses even double-click from Preview focus.
        let db_dir2 = tempdir()?;
        let mut app2 = App::new(
            dir.path().to_path_buf(),
            db_dir2.path().join("test2.db"),
            None,
            false,
        )
        .await?;
        app2.config.editor_command = Some("sh -c 'sleep 5' sh".to_string());
        app2.config.preview.double_click_to_edit = false;
        app2.picker = Some(ratatui_image::picker::Picker::halfblocks());
        app2.refresh().await?;
        select_path(&mut app2, &file_path);
        app2.refresh().await?;
        app2.focus = Focus::Preview;
        app2.preview_area = Rect::new(40, 0, 60, 20);
        app2.ui_layout.preview = Some(app2.preview_area);
        app2.handle_mouse_event(click).await?;
        app2.handle_mouse_event(click).await?;
        assert!(app2.task_manager.tasks().is_empty());
        let _ = (Event::Key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)),);
        Ok(())
    }

    #[tokio::test]
    async fn test_refresh_keys_and_configurable_alt_key() -> Result<()> {
        use crossterm::event::{Event, KeyCode, KeyEvent};
        let dir = tempdir()?;
        let db_dir = tempdir()?;
        let db_path = db_dir.path().join("test.db");
        let a_path = dir.path().join("a.txt");
        std::fs::write(&a_path, "a")?;
        let mut app = App::new(dir.path().to_path_buf(), db_path, None, false).await?;
        select_path(&mut app, &a_path);
        let selected_path = app.current_preview_path();
        app.set_sort(crate::tui::app::SortBy::Size);
        let direction = app.sort_direction;
        let b_path = dir.path().join("b_new.txt");
        std::fs::write(&b_path, "new file")?;

        let r = Event::Key(KeyEvent::new(KeyCode::Char('R'), KeyModifiers::NONE));
        let lower_r = Event::Key(KeyEvent::new(KeyCode::Char('r'), KeyModifiers::NONE));
        let f5 = Event::Key(KeyEvent::new(KeyCode::F(5), KeyModifiers::NONE));
        assert!(is_refresh_shortcut(&app, &r));
        assert!(!is_refresh_shortcut(&app, &lower_r));
        assert!(is_refresh_shortcut(&app, &f5));

        app.refresh_current_view().await?;
        assert!(app.entries.iter().any(|e| e.path == b_path));
        assert_eq!(app.current_preview_path(), selected_path);
        assert_eq!(app.sort_by, crate::tui::app::SortBy::Size);
        assert_eq!(app.sort_direction, direction);

        // Alternate key override / none / invalid fallback.
        let config_dir = tempdir()?;
        let config_f6 = config_dir.path().join("f6.toml");
        std::fs::write(&config_f6, "[input]\nrefresh_alt_key = \"F6\"\n")?;
        let app_f6 = App::new(
            dir.path().to_path_buf(),
            config_dir.path().join("f6.db"),
            Some(config_f6),
            false,
        )
        .await?;
        assert_eq!(app_f6.refresh_alt_key, Some(crate::tui::ui::KeySpec::F(6)));
        let f6 = Event::Key(KeyEvent::new(KeyCode::F(6), KeyModifiers::NONE));
        assert!(is_refresh_shortcut(&app_f6, &f6));
        assert!(!is_refresh_shortcut(&app_f6, &f5));

        let config_none = config_dir.path().join("none.toml");
        std::fs::write(&config_none, "[input]\nrefresh_alt_key = \"none\"\n")?;
        let app_none = App::new(
            dir.path().to_path_buf(),
            config_dir.path().join("none.db"),
            Some(config_none),
            false,
        )
        .await?;
        assert_eq!(app_none.refresh_alt_key, None);
        assert!(!is_refresh_shortcut(&app_none, &f5));

        let config_dot = config_dir.path().join("dot.toml");
        std::fs::write(&config_dot, "[input]\nrefresh_alt_key = \".\"\n")?;
        let app_dot = App::new(
            dir.path().to_path_buf(),
            config_dir.path().join("dot.db"),
            Some(config_dot),
            false,
        )
        .await?;
        assert_eq!(app_dot.refresh_alt_key, Some(crate::tui::ui::KeySpec::F(5)));
        Ok(())
    }

    #[tokio::test]
    async fn test_guide_sections_protocol_switch_and_mouse() -> Result<()> {
        use crate::tui::components::guide_overlay::{GuideOverlayComponent, GuideSection};
        use crossterm::event::{Event, KeyCode, KeyEvent};
        use ratatui::backend::TestBackend;
        let dir = tempdir()?;
        let db_dir = tempdir()?;
        let db_path = db_dir.path().join("test.db");
        std::fs::write(dir.path().join("file.txt"), "hello")?;
        let mut app = App::new(dir.path().to_path_buf(), db_path, None, false).await?;
        let picker = ratatui_image::picker::Picker::halfblocks();
        app.picker = Some(picker);
        app.terminal_info.detected_protocol = Some(ratatui_image::picker::ProtocolType::Halfblocks);
        app.terminal_info.current_protocol = Some(ratatui_image::picker::ProtocolType::Halfblocks);
        app.focus = Focus::Explorer;
        app.show_guide_overlay = true;
        let mut guide = GuideOverlayComponent::new();
        let mut terminal = ratatui::Terminal::new(TestBackend::new(100, 40))?;
        let draw = |guide: &mut GuideOverlayComponent,
                    app: &mut App,
                    terminal: &mut ratatui::Terminal<TestBackend>|
         -> Result<String> {
            terminal.draw(|f| guide.draw(f, f.area(), app))?;
            Ok(terminal
                .backend()
                .buffer()
                .content()
                .iter()
                .map(|c| c.symbol())
                .collect())
        };
        let text = draw(&mut guide, &mut app, &mut terminal)?;
        assert_eq!(guide.current_section(), GuideSection::Files);
        assert!(text.contains("Files: Explorer"));

        let tab = Event::Key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
        guide.handle_event(&tab, &mut app).await?;
        let text = draw(&mut guide, &mut app, &mut terminal)?;
        assert_eq!(guide.current_section(), GuideSection::PreviewEdit);
        assert!(text.contains("Preview/Edit"));

        let duplicates = Event::Key(KeyEvent::new(KeyCode::Char('3'), KeyModifiers::NONE));
        guide.handle_event(&duplicates, &mut app).await?;
        let text = draw(&mut guide, &mut app, &mut terminal)?;
        assert_eq!(guide.current_section(), GuideSection::Duplicates);
        assert!(text.contains("Files: Duplicates"));
        assert!(text.contains("keep longest / shortest path"));
        assert!(text.contains("[ Mouse ]"));

        let info = Event::Key(KeyEvent::new(KeyCode::Char('4'), KeyModifiers::NONE));
        guide.handle_event(&info, &mut app).await?;
        let text = draw(&mut guide, &mut app, &mut terminal)?;
        assert_eq!(guide.current_section(), GuideSection::Information);
        assert!(text.contains("Information"));
        assert!(text.contains("Image protocol"));
        assert!(text.contains("Halfblocks"));
        assert!(text.contains("tmado"));

        let cycle = Event::Key(KeyEvent::new(KeyCode::Char('p'), KeyModifiers::NONE));
        guide.handle_event(&cycle, &mut app).await?;
        assert_eq!(
            app.terminal_info.current_protocol,
            Some(ratatui_image::picker::ProtocolType::Sixel)
        );
        let text = draw(&mut guide, &mut app, &mut terminal)?;
        assert!(text.contains("temporary"));

        let reset_rect = guide.reset_rect().expect("reset button");
        guide
            .handle_event(
                &Event::Mouse(mouse_left_down(
                    reset_rect.x + reset_rect.width / 2,
                    reset_rect.y,
                )),
                &mut app,
            )
            .await?;
        assert_eq!(
            app.terminal_info.current_protocol,
            Some(ratatui_image::picker::ProtocolType::Halfblocks)
        );
        let _ = draw(&mut guide, &mut app, &mut terminal)?;
        let kitty_rect = guide
            .chip_rects()
            .iter()
            .find(|(proto, _)| *proto == ratatui_image::picker::ProtocolType::Kitty)
            .map(|(_, rect)| *rect)
            .expect("kitty chip");
        let chip_click = mouse_left_down(kitty_rect.x + kitty_rect.width / 2, kitty_rect.y);
        guide
            .handle_event(&Event::Mouse(chip_click), &mut app)
            .await?;
        assert_eq!(
            app.terminal_info.current_protocol,
            Some(ratatui_image::picker::ProtocolType::Kitty)
        );

        // Clicking a tab switches the section.
        let files_tab = guide
            .tab_rects()
            .iter()
            .find(|(section, _)| *section == GuideSection::Files)
            .map(|(_, rect)| *rect)
            .expect("files tab");
        guide
            .handle_event(
                &Event::Mouse(mouse_left_down(
                    files_tab.x + files_tab.width / 2,
                    files_tab.y,
                )),
                &mut app,
            )
            .await?;
        assert_eq!(guide.current_section(), GuideSection::Files);

        // Small terminal causes overflow; PageDown updates scroll offset.
        let mut small_terminal = ratatui::Terminal::new(TestBackend::new(70, 16))?;
        app.show_guide_overlay = true;
        app.focus = Focus::Explorer;
        small_terminal.draw(|f| guide.draw(f, f.area(), &mut app))?;
        let page_down = Event::Key(KeyEvent::new(KeyCode::PageDown, KeyModifiers::NONE));
        guide.handle_event(&page_down, &mut app).await?;
        assert!(guide.scroll_offset() > 0);

        // Focus-based default section on reopen.
        app.show_guide_overlay = false;
        let _ = draw(&mut guide, &mut app, &mut terminal)?;
        app.focus = Focus::Preview;
        app.show_guide_overlay = true;
        let _ = draw(&mut guide, &mut app, &mut terminal)?;
        assert_eq!(guide.current_section(), GuideSection::PreviewEdit);
        Ok(())
    }

    #[tokio::test]
    async fn test_guide_duplicates_default_and_section_order() -> Result<()> {
        use crate::tui::components::guide_overlay::{GuideOverlayComponent, GuideSection};
        use crate::tui::components::Component;
        use ratatui::backend::TestBackend;

        let dir = tempdir()?;
        let db_dir = tempdir()?;
        std::fs::write(dir.path().join("file.txt"), "hello")?;
        let mut app = App::new(
            dir.path().to_path_buf(),
            db_dir.path().join("test.db"),
            None,
            false,
        )
        .await?;
        app.view_mode = ViewMode::Duplicates;
        app.focus = Focus::DuplicateGroups;
        app.duplicates = duplicate_groups(vec![(
            "hash",
            vec![dir.path().join("a.txt"), dir.path().join("b.txt")],
        )]);
        let mut guide = GuideOverlayComponent::new();
        let mut terminal = ratatui::Terminal::new(TestBackend::new(100, 50))?;
        app.show_guide_overlay = true;
        terminal.draw(|f| guide.draw(f, f.area(), &mut app))?;
        assert_eq!(guide.current_section(), GuideSection::Duplicates);
        let sections: Vec<GuideSection> = guide.tab_rects().iter().map(|(s, _)| *s).collect();
        assert_eq!(
            sections,
            vec![
                GuideSection::Files,
                GuideSection::PreviewEdit,
                GuideSection::Duplicates,
                GuideSection::Information,
            ]
        );
        let text = rendered_text(&terminal);
        assert!(text.contains("[3 Duplicates]"));
        assert!(text.contains("[4 Information]"));
        assert!(text.contains("Smart mark"));
        assert!(text.contains("keep longest / shortest path"));

        // Preview focus inside Duplicates still defaults to Duplicates.
        app.show_guide_overlay = false;
        terminal.draw(|f| guide.draw(f, f.area(), &mut app))?;
        app.focus = Focus::Preview;
        app.show_guide_overlay = true;
        terminal.draw(|f| guide.draw(f, f.area(), &mut app))?;
        assert_eq!(guide.current_section(), GuideSection::Duplicates);

        // Compact labels retain the same order on narrow terminals.
        let mut narrow = ratatui::Terminal::new(TestBackend::new(40, 12))?;
        narrow.draw(|f| guide.draw(f, f.area(), &mut app))?;
        let text = rendered_text(&narrow);
        assert!(text.contains("[1 F]"));
        assert!(text.contains("[3 D]"));
        assert!(text.contains("[4 i]"));
        Ok(())
    }

    #[tokio::test]
    async fn test_explorer_header_click_sort_and_keyboard_toggle() -> Result<()> {
        use crate::tui::components::explorer::ExplorerComponent;
        use crate::tui::components::Component;
        use crossterm::event::{Event, KeyCode, KeyEvent};
        use ratatui::backend::TestBackend;
        let dir = tempdir()?;
        let db_dir = tempdir()?;
        let db_path = db_dir.path().join("test.db");
        std::fs::write(dir.path().join("a_small.txt"), vec![b'a'; 2])?;
        std::fs::write(dir.path().join("b_big.txt"), vec![b'b'; 20])?;
        let mut app = App::new(dir.path().to_path_buf(), db_path, None, false).await?;
        let area = Rect::new(0, 0, 60, 20);
        let mut explorer = ExplorerComponent::new();
        let mut terminal = ratatui::Terminal::new(TestBackend::new(60, 20))?;
        terminal.draw(|f| explorer.draw(f, area, &mut app))?;
        let size_col = app.ui_layout.explorer_header_columns[1];
        app.handle_mouse_event(mouse_left_down(size_col.x + size_col.width / 2, size_col.y))
            .await?;
        assert_eq!(app.sort_by, crate::tui::app::SortBy::Size);
        assert_eq!(
            app.sort_direction,
            crate::tui::app::SortDirection::Descending
        );
        let names: Vec<String> = app
            .entries
            .iter()
            .filter_map(|e| e.path.file_name().map(|n| n.to_string_lossy().to_string()))
            .filter(|name| name.ends_with(".txt"))
            .collect();
        assert_eq!(
            names,
            vec!["b_big.txt".to_string(), "a_small.txt".to_string()]
        );
        // Clicking the same header toggles direction.
        terminal.draw(|f| explorer.draw(f, area, &mut app))?;
        let size_col = app.ui_layout.explorer_header_columns[1];
        app.handle_mouse_event(mouse_left_down(size_col.x + size_col.width / 2, size_col.y))
            .await?;
        assert_eq!(
            app.sort_direction,
            crate::tui::app::SortDirection::Ascending
        );
        // Keyboard sort uses the same state and toggles on repeated press.
        let n_key = Event::Key(KeyEvent::new(KeyCode::Char('n'), KeyModifiers::NONE));
        explorer.handle_event(&n_key, &mut app).await?;
        assert_eq!(app.sort_by, crate::tui::app::SortBy::Name);
        assert_eq!(
            app.sort_direction,
            crate::tui::app::SortDirection::Ascending
        );
        explorer.handle_event(&n_key, &mut app).await?;
        assert_eq!(
            app.sort_direction,
            crate::tui::app::SortDirection::Descending
        );
        Ok(())
    }

    #[tokio::test]
    async fn test_duplicates_checkbox_mouse_and_popups_outside_noop() -> Result<()> {
        use crate::core::config::ActionConfig;
        use crate::tui::components::action_form::ActionFormComponent;
        use crate::tui::components::action_menu::ActionMenuComponent;
        use crate::tui::components::duplicate::DuplicateComponent;
        use crate::tui::components::input_box::InputBoxComponent;
        use crate::tui::components::quit_confirm::QuitConfirmComponent;
        use crate::tui::components::Component;
        use crossterm::event::Event;
        use ratatui::backend::TestBackend;

        let dir = tempdir()?;
        let db_dir = tempdir()?;
        let db_path = db_dir.path().join("test.db");
        let p1 = dir.path().join("one.txt");
        let p2 = dir.path().join("two.txt");
        std::fs::write(&p1, "one")?;
        std::fs::write(&p2, "two")?;
        let mut app = App::new(dir.path().to_path_buf(), db_path, None, false).await?;
        app.picker = Some(ratatui_image::picker::Picker::halfblocks());
        app.view_mode = ViewMode::Duplicates;
        app.duplicates = duplicate_groups(vec![("hash1234", vec![p1.clone(), p2.clone()])]);
        app.list_state.select(Some(0));
        app.path_list_state.select(Some(0));
        let mut duplicate = DuplicateComponent::new();
        let mut terminal = ratatui::Terminal::new(TestBackend::new(100, 30))?;
        terminal.draw(|f| duplicate.draw(f, Rect::new(0, 0, 100, 30), &mut app))?;
        let paths_list = app
            .ui_layout
            .duplicate_paths_list
            .expect("paths list layout");
        assert!(app.ui_layout.duplicate_paths_header.is_some());
        let marker_click = mouse_left_down(paths_list.x + 1, paths_list.y);
        duplicate
            .handle_event(&Event::Mouse(marker_click), &mut app)
            .await?;
        assert!(has_duplicate_mark(&app, &p1));
        assert_eq!(app.focus, Focus::DuplicatePaths);
        let text_click = mouse_left_down(paths_list.x + 12, paths_list.y + 1);
        duplicate
            .handle_event(&Event::Mouse(text_click), &mut app)
            .await?;
        assert_eq!(app.path_list_state.selected(), Some(1));
        assert!(!has_duplicate_mark(&app, &p2));

        // Wheel scrolling over Groups keeps the current keyboard focus.
        app.focus = Focus::DuplicatePaths;
        let groups_rect = app.ui_layout.list;
        duplicate
            .handle_event(
                &Event::Mouse(MouseEvent {
                    kind: MouseEventKind::ScrollDown,
                    column: groups_rect.x + 2,
                    row: groups_rect.y + 1,
                    modifiers: KeyModifiers::NONE,
                }),
                &mut app,
            )
            .await?;
        assert_eq!(app.focus, Focus::DuplicatePaths);

        // Quit confirm: outside click does nothing; No cancels; Yes quits.
        app.waiting_to_quit = true;
        let mut quit = QuitConfirmComponent::new();
        terminal.draw(|f| quit.draw(f, f.area(), &mut app))?;
        quit.handle_event(&Event::Mouse(mouse_left_down(0, 0)), &mut app)
            .await?;
        assert!(app.waiting_to_quit);
        let no_rect = quit.no_rect().expect("no button");
        quit.handle_event(
            &Event::Mouse(mouse_left_down(no_rect.x + no_rect.width / 2, no_rect.y)),
            &mut app,
        )
        .await?;
        assert!(!app.waiting_to_quit);
        app.waiting_to_quit = true;
        terminal.draw(|f| quit.draw(f, f.area(), &mut app))?;
        let yes_rect = quit.yes_rect().expect("yes button");
        let msg = quit
            .handle_event(
                &Event::Mouse(mouse_left_down(yes_rect.x + yes_rect.width / 2, yes_rect.y)),
                &mut app,
            )
            .await?;
        assert!(matches!(msg, Message::Quit));

        // Action menu: outside click is consumed and does nothing.
        app.action_menu_open = true;
        app.action_menu_state.select(Some(0));
        app.menu_position = Some((0, 0));
        let mut menu = ActionMenuComponent::new();
        terminal.draw(|f| menu.draw(f, f.area(), &mut app))?;
        menu.handle_event(&Event::Mouse(mouse_left_down(80, 20)), &mut app)
            .await?;
        assert!(app.action_menu_open);
        assert_eq!(app.action_menu_state.selected(), Some(0));
        let wheel = MouseEvent {
            kind: MouseEventKind::ScrollDown,
            column: 3,
            row: 3,
            modifiers: KeyModifiers::empty(),
        };
        menu.handle_event(&Event::Mouse(wheel), &mut app).await?;
        assert_eq!(app.action_menu_state.selected(), Some(1));
        app.action_menu_open = false;

        // Input box: all mouse events consumed, no state change.
        app.input_mode = InputMode::Search;
        app.input_value = "abc".to_string();
        let mut input = InputBoxComponent::new();
        input
            .handle_event(&Event::Mouse(mouse_left_down(50, 10)), &mut app)
            .await?;
        assert_eq!(app.input_mode, InputMode::Search);
        assert_eq!(app.input_value, "abc");
        app.input_mode = InputMode::Normal;

        // Action form: outside click consumed, pending form remains.
        app.pending_action = Some(ActionConfig {
            name: "Test".to_string(),
            command: "echo {0}".to_string(),
            shortcut: None,
            confirm: false,
            bulk: false,
            separator: " ".to_string(),
            elevation: crate::core::config::ElevationMode::None,
            interactive: false,
            operation: None,
            overwrite: false,
            recursive: false,
            backends: Vec::new(),
        });
        app.action_inputs = vec![String::new()];
        app.action_placeholders = vec![(0, "arg".to_string())];
        app.input_mode = InputMode::Action;
        let mut form = ActionFormComponent::new();
        terminal.draw(|f| form.draw(f, f.area(), &mut app))?;
        form.handle_event(&Event::Mouse(mouse_left_down(0, 0)), &mut app)
            .await?;
        assert_eq!(app.input_mode, InputMode::Action);
        assert!(app.pending_action.is_some());
        Ok(())
    }

    #[tokio::test]
    async fn test_status_bar_guide_click_and_notification_display() -> Result<()> {
        use crate::tui::components::status_bar::StatusBarComponent;
        use crate::tui::notifications::NotificationLevel;
        use ratatui::backend::TestBackend;
        let dir = tempdir()?;
        let db_dir = tempdir()?;
        let db_path = db_dir.path().join("test.db");
        let mut app = App::new(dir.path().to_path_buf(), db_path, None, false).await?;
        let mut bar = StatusBarComponent::new();
        let mut terminal = ratatui::Terminal::new(TestBackend::new(100, 20))?;
        terminal.draw(|f| {
            bar.draw(f, Rect::new(0, 19, 100, 1), &mut app);
        })?;
        let guide_rect = app.ui_layout.status_guide_rect.expect("guide hint rect");
        let refresh_rect = app
            .ui_layout
            .status_refresh_rect
            .expect("refresh hint rect");
        app.show_guide_overlay = false;
        assert_eq!(
            StatusBarComponent::handle_mouse(
                &app,
                &mouse_left_down(guide_rect.x + guide_rect.width / 2, guide_rect.y,)
            ),
            StatusBarAction::OpenGuide
        );
        assert_eq!(
            StatusBarComponent::handle_mouse(
                &app,
                &mouse_left_down(refresh_rect.x + refresh_rect.width / 2, refresh_rect.y,)
            ),
            StatusBarAction::Refresh
        );
        assert_eq!(
            StatusBarComponent::handle_mouse(&app, &mouse_left_down(10, 19)),
            StatusBarAction::Consume
        );

        app.notify(NotificationLevel::Error, "boom");
        terminal.draw(|f| {
            bar.draw(f, Rect::new(0, 19, 100, 1), &mut app);
        })?;
        let text: String = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|c| c.symbol())
            .collect();
        assert!(text.contains("Err: boom"));
        assert!(text.contains("Esc to clear"));
        app.focus = Focus::Terminal;
        terminal.draw(|f| {
            bar.draw(f, Rect::new(0, 19, 100, 1), &mut app);
        })?;
        let text: String = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|c| c.symbol())
            .collect();
        assert!(text.contains("Ctrl+] to clear"));
        assert!(app.ui_layout.status_refresh_rect.is_none());
        Ok(())
    }

    #[tokio::test]
    async fn test_files_wheel_moves_one_row_and_skips_reload_at_bounds() -> Result<()> {
        let dir = tempdir()?;
        let db_dir = tempdir()?;
        let db_path = db_dir.path().join("test.db");
        for i in 0..5 {
            std::fs::write(dir.path().join(format!("f{}.txt", i)), b"x")?;
        }
        let mut app = App::new(dir.path().to_path_buf(), db_path, None, false).await?;
        app.explorer_area = Rect::new(0, 0, 40, 20);
        app.preview_area = Rect::new(40, 0, 60, 20);
        app.ui_layout.list = app.explorer_area;
        app.ui_layout.preview = Some(app.preview_area);
        app.table_state.select(Some(2));
        let wheel = |kind| MouseEvent {
            kind,
            column: 10,
            row: 5,
            modifiers: KeyModifiers::empty(),
        };
        app.handle_mouse_event(wheel(MouseEventKind::ScrollDown))
            .await?;
        assert_eq!(app.table_state.selected(), Some(3));
        let request_before = app.preview_request_id;
        app.table_state.select(Some(app.entries.len() - 1));
        app.handle_mouse_event(wheel(MouseEventKind::ScrollDown))
            .await?;
        assert_eq!(app.table_state.selected(), Some(app.entries.len() - 1));
        assert_eq!(app.preview_request_id, request_before);

        app.config.reverse_scroll = true;
        app.table_state.select(Some(2));
        app.handle_mouse_event(wheel(MouseEventKind::ScrollDown))
            .await?;
        assert_eq!(app.table_state.selected(), Some(1));
        Ok(())
    }

    #[tokio::test]
    async fn test_context_menu_items_and_actions() -> Result<()> {
        use crate::tui::components::action_menu::{ActionMenuComponent, ContextMenuAction};
        use crate::tui::components::Component;
        use crossterm::event::Event;
        use ratatui::backend::TestBackend;
        let dir = tempdir()?;
        let db_dir = tempdir()?;
        let db_path = db_dir.path().join("test.db");
        let file_path = dir.path().join("note.txt");
        std::fs::write(&file_path, "data")?;
        let image_path = dir.path().join("photo.png");
        image::RgbaImage::from_pixel(4, 4, image::Rgba([1, 2, 3, 255])).save(&image_path)?;
        let mut app = App::new(dir.path().to_path_buf(), db_path, None, false).await?;
        app.picker = Some(ratatui_image::picker::Picker::halfblocks());
        app.refresh().await?;
        select_path(&mut app, &file_path);
        app.refresh().await?;

        app.action_menu_open = true;
        app.action_menu_state.select(Some(0));
        app.menu_position = Some((0, 0));
        let mut menu = ActionMenuComponent::new();
        let mut terminal = ratatui::Terminal::new(TestBackend::new(100, 30))?;
        terminal.draw(|f| menu.draw(f, f.area(), &mut app))?;
        let items = menu.items().to_vec();
        let labels: Vec<&str> = items.iter().map(|i| i.label.as_str()).collect();
        assert!(labels.contains(&"Open"));
        assert!(labels.contains(&"Edit"));
        assert!(labels.contains(&"Refresh"));
        assert!(labels.contains(&"Keyword Search"));
        assert!(labels.contains(&"Duplicate Search"));
        assert!(labels.contains(&"Go to Path"));
        assert!(labels.contains(&"Task History"));
        assert!(items.iter().any(|i| i.action == ContextMenuAction::Refresh
            && i.shortcut.as_deref().unwrap_or("").starts_with("R /")));
        let edit = items
            .iter()
            .find(|i| i.action == ContextMenuAction::Edit)
            .unwrap();
        assert!(edit.enabled);

        // ToggleMark action from menu.
        let mark_index = items
            .iter()
            .filter(|i| i.enabled)
            .position(|i| i.action == ContextMenuAction::ToggleMark)
            .unwrap();
        app.action_menu_state.select(Some(mark_index));
        menu.handle_event(
            &Event::Key(crossterm::event::KeyEvent::new(
                KeyCode::Enter,
                KeyModifiers::NONE,
            )),
            &mut app,
        )
        .await?;
        assert!(app.selected_paths.contains(&file_path));
        assert!(!app.action_menu_open);

        // Refresh action picks up a newly created file.
        let new_file = dir.path().join("new.txt");
        std::fs::write(&new_file, "new")?;
        app.action_menu_open = true;
        app.menu_position = Some((0, 0));
        terminal.draw(|f| menu.draw(f, f.area(), &mut app))?;
        let items = menu.items().to_vec();
        let refresh_index = items
            .iter()
            .filter(|i| i.enabled)
            .position(|i| i.action == ContextMenuAction::Refresh)
            .unwrap();
        app.action_menu_state.select(Some(refresh_index));
        menu.handle_event(
            &Event::Key(crossterm::event::KeyEvent::new(
                KeyCode::Enter,
                KeyModifiers::NONE,
            )),
            &mut app,
        )
        .await?;
        assert!(app.entries.iter().any(|e| e.path == new_file));

        // Keyword search action enters Search input mode.
        app.action_menu_open = true;
        app.menu_position = Some((0, 0));
        terminal.draw(|f| menu.draw(f, f.area(), &mut app))?;
        let items = menu.items().to_vec();
        let search_index = items
            .iter()
            .filter(|i| i.enabled)
            .position(|i| i.action == ContextMenuAction::KeywordSearch)
            .unwrap();
        app.action_menu_state.select(Some(search_index));
        menu.handle_event(
            &Event::Key(crossterm::event::KeyEvent::new(
                KeyCode::Enter,
                KeyModifiers::NONE,
            )),
            &mut app,
        )
        .await?;
        assert_eq!(app.input_mode, InputMode::Search);
        app.input_mode = InputMode::Normal;

        // Edit is disabled while an image preview is displayed.
        select_path(&mut app, &image_path);
        app.refresh().await?;
        app.apply_preview_data(
            image_path.clone(),
            crate::tui::events::PreviewData::Image(image::open(&image_path)?),
        );
        app.action_menu_open = true;
        app.menu_position = Some((0, 0));
        terminal.draw(|f| menu.draw(f, f.area(), &mut app))?;
        let edit = menu
            .items()
            .iter()
            .find(|i| i.action == ContextMenuAction::Edit)
            .unwrap();
        assert!(!edit.enabled);
        assert!(edit
            .disabled_reason
            .as_deref()
            .unwrap_or("")
            .contains("image"));
        app.action_menu_open = false;
        Ok(())
    }

    #[tokio::test]
    async fn test_action_menu_over_builtin_image_preview_hides_and_restores_image() -> Result<()> {
        use crate::tui::components::preview::PreviewComponent;
        use crate::tui::components::Component;
        use ratatui::backend::TestBackend;

        let dir = tempdir()?;
        let db_dir = tempdir()?;
        let image_path = dir.path().join("photo.png");
        image::RgbaImage::from_pixel(8, 8, image::Rgba([10, 20, 30, 255])).save(&image_path)?;
        let mut app = App::new(
            dir.path().to_path_buf(),
            db_dir.path().join("test.db"),
            None,
            false,
        )
        .await?;
        app.picker = Some(ratatui_image::picker::Picker::halfblocks());
        app.focus = Focus::Explorer;
        app.refresh().await?;
        let image_path = std::fs::canonicalize(&image_path)?;
        select_path(&mut app, &image_path);
        app.apply_preview_data(
            image_path.clone(),
            crate::tui::events::PreviewData::Image(image::open(&image_path)?),
        );
        app.preview_area = Rect::new(0, 0, 60, 20);
        app.ui_layout.preview = Some(app.preview_area);
        // Extremely narrow list pane: popup cannot fit on the left, so fall
        // back to suspending the image.
        app.explorer_area = Rect::new(0, 0, 6, 20);
        app.ui_layout.list = app.explorer_area;
        assert!(app.is_image_preview_active());

        let mut preview = PreviewComponent::new();
        let mut terminal = ratatui::Terminal::new(TestBackend::new(60, 20))?;
        let has_painted_image = |terminal: &ratatui::Terminal<TestBackend>| {
            terminal.backend().buffer().content().iter().any(|cell| {
                cell.bg == ratatui::style::Color::Rgb(10, 20, 30)
                    || cell.fg == ratatui::style::Color::Rgb(10, 20, 30)
            })
        };
        terminal.draw(|f| preview.draw(f, f.area(), &mut app))?;
        assert!(
            has_painted_image(&terminal),
            "expected halfblock image output"
        );

        // Opening the action menu must clear the image from the terminal cell
        // buffer so terminal graphics cannot obscure the popup, and show a
        // placeholder explaining the image is hidden.
        app.action_menu_open = true;
        app.action_menu_state.select(Some(0));
        terminal.draw(|f| preview.draw(f, f.area(), &mut app))?;
        assert!(!has_painted_image(&terminal));
        assert!(rendered_text(&terminal).contains("Image preview hidden"));
        assert!(app.is_image_preview_active());

        // Closing the modal restores the same image preview state.
        app.action_menu_open = false;
        terminal.draw(|f| preview.draw(f, f.area(), &mut app))?;
        assert!(has_painted_image(&terminal));

        app.ssh_auth_visible = true;
        terminal.draw(|f| preview.draw(f, f.area(), &mut app))?;
        assert!(!has_painted_image(&terminal));
        app.ssh_auth_visible = false;
        terminal.draw(|f| preview.draw(f, f.area(), &mut app))?;
        assert!(has_painted_image(&terminal));
        Ok(())
    }

    #[tokio::test]
    async fn test_force_redraw_region_keeps_graphics_skip_cells() -> Result<()> {
        use ratatui::backend::TestBackend;
        use ratatui::buffer::CellDiffOption;

        let dir = tempdir()?;
        let db_dir = tempdir()?;
        let app = App::new(
            dir.path().to_path_buf(),
            db_dir.path().join("test.db"),
            None,
            false,
        )
        .await?;
        let mut terminal = ratatui::Terminal::new(TestBackend::new(4, 1))?;
        terminal.draw(|f| {
            f.buffer_mut().cell_mut((0, 0)).unwrap().set_symbol("A");
            #[allow(deprecated)]
            f.buffer_mut().cell_mut((1, 0)).unwrap().set_skip(true);
            f.buffer_mut().cell_mut((2, 0)).unwrap().set_symbol("C");
            app.force_redraw_region(f, f.area());
            assert_eq!(
                f.buffer_mut().cell_mut((0, 0)).unwrap().diff_option,
                CellDiffOption::AlwaysUpdate
            );
            assert_eq!(
                f.buffer_mut().cell_mut((1, 0)).unwrap().diff_option,
                CellDiffOption::None
            );
            assert_eq!(
                f.buffer_mut().cell_mut((2, 0)).unwrap().diff_option,
                CellDiffOption::AlwaysUpdate
            );
            assert_eq!(
                f.buffer_mut().cell_mut((3, 0)).unwrap().diff_option,
                CellDiffOption::AlwaysUpdate
            );
        })?;
        Ok(())
    }

    #[tokio::test]
    async fn test_force_image_protocol_cells_targets_graphics_anchors() -> Result<()> {
        use ratatui::backend::TestBackend;
        use ratatui::buffer::CellDiffOption;
        use ratatui_image::protocol::kitty::Kitty;
        use ratatui_image::protocol::sixel::Sixel;
        use ratatui_image::protocol::Protocol;

        let image_rect = Rect::new(1, 1, 4, 3);
        let image = image::DynamicImage::ImageRgba8(image::RgbaImage::from_pixel(
            8,
            8,
            image::Rgba([10, 20, 30, 255]),
        ));

        let sixel = Protocol::Sixel(Sixel {
            data: "sixel".to_string(),
            size: image_rect.into(),
            is_tmux: false,
        });
        let kitty = Protocol::Kitty(Kitty::new(
            image.clone(),
            image_rect.into(),
            7,
            false,
            false,
        )?);
        for (protocol, expect_row_anchors) in [
            (sixel, false),
            (
                Protocol::ITerm2(ratatui_image::protocol::iterm2::Iterm2 {
                    data: "iterm".to_string(),
                    size: image_rect.into(),
                    is_tmux: false,
                }),
                false,
            ),
            (kitty, true),
        ] {
            let mut terminal = ratatui::Terminal::new(TestBackend::new(8, 6))?;
            terminal.draw(|f| {
                App::force_image_protocol_cells(f, &protocol, image_rect);
                let buffer = f.buffer_mut();
                assert_eq!(
                    buffer
                        .cell_mut((image_rect.x, image_rect.y))
                        .unwrap()
                        .diff_option,
                    CellDiffOption::AlwaysUpdate
                );
                if expect_row_anchors {
                    for y in image_rect.top()..image_rect.bottom() {
                        assert_eq!(
                            buffer.cell_mut((image_rect.x, y)).unwrap().diff_option,
                            CellDiffOption::AlwaysUpdate
                        );
                    }
                    assert_eq!(
                        buffer
                            .cell_mut((image_rect.x + 1, image_rect.y))
                            .unwrap()
                            .diff_option,
                        CellDiffOption::None
                    );
                } else {
                    assert_eq!(
                        buffer
                            .cell_mut((image_rect.x + 1, image_rect.y))
                            .unwrap()
                            .diff_option,
                        CellDiffOption::None
                    );
                }
            })?;
        }
        Ok(())
    }

    #[tokio::test]
    async fn test_action_menu_over_image_hides_preview_and_draws_menu() -> Result<()> {
        use crate::tui::components::action_menu::ActionMenuComponent;
        use crate::tui::components::preview::PreviewComponent;
        use crate::tui::components::Component;
        use ratatui::backend::TestBackend;

        let dir = tempdir()?;
        let db_dir = tempdir()?;
        let image_path = dir.path().join("photo.png");
        image::RgbaImage::from_pixel(8, 8, image::Rgba([10, 20, 30, 255])).save(&image_path)?;
        let mut app = App::new(
            dir.path().to_path_buf(),
            db_dir.path().join("test.db"),
            None,
            false,
        )
        .await?;
        app.picker = Some(ratatui_image::picker::Picker::halfblocks());
        app.focus = Focus::Explorer;
        app.refresh().await?;
        let image_path = std::fs::canonicalize(&image_path)?;
        select_path(&mut app, &image_path);
        app.apply_preview_data(
            image_path.clone(),
            crate::tui::events::PreviewData::Image(image::open(&image_path)?),
        );
        let left_pane = Rect::new(0, 0, 40, 29);
        let preview_pane = Rect::new(40, 0, 60, 29);
        app.explorer_area = left_pane;
        app.preview_area = preview_pane;
        app.ui_layout.list = left_pane;
        app.ui_layout.preview = Some(preview_pane);
        app.action_menu_open = true;
        app.action_menu_state.select(Some(0));

        let mut preview = PreviewComponent::new();
        let mut menu = ActionMenuComponent::new();
        let mut terminal = ratatui::Terminal::new(TestBackend::new(100, 30))?;
        terminal.draw(|f| {
            preview.draw(f, preview_pane, &mut app);
            menu.draw(f, f.area(), &mut app);
        })?;

        let painted = terminal.backend().buffer().content().iter().any(|cell| {
            cell.bg == ratatui::style::Color::Rgb(10, 20, 30)
                || cell.fg == ratatui::style::Color::Rgb(10, 20, 30)
        });
        assert!(!painted, "image preview should be hidden");
        let text = rendered_text(&terminal);
        assert!(text.contains("Image preview hidden"));
        assert!(text.contains("Actions & Shortcuts"));
        assert!(app.is_image_preview_active());
        Ok(())
    }

    #[tokio::test]
    async fn test_narrow_screen_popups_stay_windowed_and_clamped() -> Result<()> {
        use crate::core::config::ActionConfig;
        use crate::tui::components::action_form::ActionFormComponent;
        use crate::tui::components::action_menu::ActionMenuComponent;
        use crate::tui::components::guide_overlay::GuideOverlayComponent;
        use crate::tui::components::input_box::InputBoxComponent;
        use crate::tui::components::quit_confirm::QuitConfirmComponent;
        use crate::tui::components::Component;
        use crate::tui::ui::{popup_bounds, rect_contains};
        use ratatui::backend::TestBackend;
        let dir = tempdir()?;
        let db_dir = tempdir()?;
        let db_path = db_dir.path().join("test.db");
        std::fs::write(dir.path().join("note.txt"), "data")?;
        let mut app = App::new(dir.path().to_path_buf(), db_path, None, false).await?;
        app.picker = Some(ratatui_image::picker::Picker::halfblocks());
        app.refresh().await?;

        for (w, h) in [(40u16, 12u16), (20u16, 5u16)] {
            let frame = Rect::new(0, 0, w, h);
            let bounds = popup_bounds(frame);
            let mut terminal = ratatui::Terminal::new(TestBackend::new(w, h))?;

            app.menu_position = Some((w.saturating_sub(1), h.saturating_sub(1)));
            app.action_menu_open = true;
            let mut menu = ActionMenuComponent::new();
            terminal.draw(|f| menu.draw(f, f.area(), &mut app))?;
            let area = menu.last_area().expect("menu area");
            assert!(rect_contains(bounds, area.x, area.y));
            assert!(area.right() <= bounds.right() && area.bottom() <= bounds.bottom());
            assert!(area.bottom() <= h.saturating_sub(1) + 1 || h == 1);
            app.action_menu_open = false;

            app.waiting_to_quit = true;
            let mut quit = QuitConfirmComponent::new();
            terminal.draw(|f| quit.draw(f, f.area(), &mut app))?;
            if let Some(area) = quit.area() {
                assert!(rect_contains(bounds, area.x, area.y));
                assert!(area.right() <= bounds.right() && area.bottom() <= bounds.bottom());
            }
            app.waiting_to_quit = false;

            app.input_mode = InputMode::Search;
            app.input_value = "abcdefghijklmnopqrstuvwxyz0123456789".to_string();
            let mut input = InputBoxComponent::new();
            terminal.draw(|f| input.draw(f, f.area(), &mut app))?;
            let area = input.last_area().expect("input area");
            assert!(rect_contains(bounds, area.x, area.y));
            assert!(area.right() <= bounds.right() && area.bottom() <= bounds.bottom());
            app.input_mode = InputMode::Normal;

            app.show_guide_overlay = true;
            let mut guide = GuideOverlayComponent::new();
            terminal.draw(|f| guide.draw(f, f.area(), &mut app))?;
            let area = guide.last_area().expect("guide area");
            assert!(rect_contains(bounds, area.x, area.y));
            assert!(area.right() <= bounds.right() && area.bottom() <= bounds.bottom());
            app.show_guide_overlay = false;
            let _ = terminal.draw(|f| guide.draw(f, f.area(), &mut app));
        }

        // Guide tabs compact on a narrow terminal.
        app.show_guide_overlay = true;
        let mut guide = GuideOverlayComponent::new();
        let mut terminal = ratatui::Terminal::new(TestBackend::new(40, 12))?;
        terminal.draw(|f| guide.draw(f, f.area(), &mut app))?;
        let text: String = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|c| c.symbol())
            .collect();
        assert!(text.contains("[1 F]"));
        app.show_guide_overlay = false;

        // ActionForm with fields on a narrow/short terminal stays within bounds.
        app.pending_action = Some(ActionConfig {
            name: "Test".to_string(),
            command: "echo {0} {1}".to_string(),
            shortcut: None,
            confirm: false,
            bulk: false,
            separator: " ".to_string(),
            elevation: crate::core::config::ElevationMode::None,
            interactive: false,
            operation: None,
            overwrite: false,
            recursive: false,
            backends: Vec::new(),
        });
        app.action_placeholders = vec![(0, "first".to_string()), (1, "second".to_string())];
        app.action_inputs = vec!["a".to_string(), "b".to_string()];
        app.action_focus_idx = 1;
        app.input_mode = InputMode::Action;
        let mut form = ActionFormComponent::new();
        let mut terminal = ratatui::Terminal::new(TestBackend::new(40, 12))?;
        terminal.draw(|f| form.draw(f, f.area(), &mut app))?;
        let area = form.last_full_area().expect("form area");
        let bounds = popup_bounds(Rect::new(0, 0, 40, 12));
        assert!(rect_contains(bounds, area.x, area.y));
        assert!(area.right() <= bounds.right() && area.bottom() <= bounds.bottom());
        Ok(())
    }

    #[test]
    fn test_terminal_mouse_encoding_modes_and_encodings() {
        use vt100::{MouseProtocolEncoding as E, MouseProtocolMode as M};
        let inner = Rect::new(10, 5, 20, 10);
        let make = |kind, column, row, modifiers| MouseEvent {
            kind,
            column,
            row,
            modifiers,
        };
        let left = Event::Mouse(make(
            MouseEventKind::Down(MouseButton::Left),
            15,
            7,
            KeyModifiers::empty(),
        ));
        let mouse = match left {
            Event::Mouse(m) => m,
            _ => unreachable!(),
        };
        assert_eq!(
            encode_mouse_event(&mouse, inner, M::Press, E::Sgr),
            Some(b"\x1b[<0;6;3M".to_vec())
        );
        assert_eq!(encode_mouse_event(&mouse, inner, M::None, E::Sgr), None);
        assert_eq!(
            encode_mouse_event(&mouse, Rect::new(0, 0, 5, 5), M::Press, E::Sgr),
            None
        );
        let release = make(
            MouseEventKind::Up(MouseButton::Left),
            15,
            7,
            KeyModifiers::empty(),
        );
        assert_eq!(encode_mouse_event(&release, inner, M::Press, E::Sgr), None);
        assert_eq!(
            encode_mouse_event(&release, inner, M::PressRelease, E::Sgr),
            Some(b"\x1b[<0;6;3m".to_vec())
        );
        let ctrl_click = make(
            MouseEventKind::Down(MouseButton::Right),
            15,
            7,
            KeyModifiers::CONTROL,
        );
        assert_eq!(
            encode_mouse_event(&ctrl_click, inner, M::Press, E::Sgr),
            Some(b"\x1b[<18;6;3M".to_vec())
        );
        let wheel = make(MouseEventKind::ScrollUp, 15, 7, KeyModifiers::empty());
        assert_eq!(
            encode_mouse_event(&wheel, inner, M::Press, E::Sgr),
            Some(b"\x1b[<64;6;3M".to_vec())
        );
        let moved = make(MouseEventKind::Moved, 15, 7, KeyModifiers::empty());
        assert_eq!(
            encode_mouse_event(&moved, inner, M::ButtonMotion, E::Sgr),
            None
        );
        assert_eq!(
            encode_mouse_event(&moved, inner, M::AnyMotion, E::Sgr),
            Some(b"\x1b[<35;6;3M".to_vec())
        );
        let drag = make(
            MouseEventKind::Drag(MouseButton::Left),
            15,
            7,
            KeyModifiers::empty(),
        );
        assert_eq!(
            encode_mouse_event(&drag, inner, M::ButtonMotion, E::Sgr),
            Some(b"\x1b[<32;6;3M".to_vec())
        );
        assert_eq!(
            encode_mouse_event(&mouse, inner, M::Press, E::Default),
            Some(vec![27, b'[', b'M', 32, 38, 35])
        );
        let far = make(
            MouseEventKind::Down(MouseButton::Left),
            310,
            7,
            KeyModifiers::empty(),
        );
        let wide = Rect::new(10, 5, 400, 10);
        assert_eq!(encode_mouse_event(&far, wide, M::Press, E::Default), None);
        let utf8 = encode_mouse_event(&far, wide, M::Press, E::Utf8).unwrap();
        assert!(utf8.starts_with(&[27, b'[', b'M']));
    }

    #[tokio::test]
    async fn test_active_input_layer_priority_states() -> Result<()> {
        let dir = tempdir()?;
        let db_dir = tempdir()?;
        let mut app = App::new(
            dir.path().to_path_buf(),
            db_dir.path().join("test.db"),
            None,
            false,
        )
        .await?;
        assert_eq!(active_input_layer(&app), InputLayer::View);
        app.waiting_to_quit = true;
        assert_eq!(active_input_layer(&app), InputLayer::QuitConfirm);
        app.waiting_to_quit = false;
        app.show_guide_overlay = true;
        assert_eq!(active_input_layer(&app), InputLayer::Guide);
        app.show_guide_overlay = false;
        app.action_menu_open = true;
        assert_eq!(active_input_layer(&app), InputLayer::ActionMenu);
        app.action_menu_open = false;
        app.input_mode = InputMode::Action;
        assert_eq!(active_input_layer(&app), InputLayer::ActionForm);
        app.input_mode = InputMode::Search;
        assert_eq!(active_input_layer(&app), InputLayer::InputBox);
        app.input_mode = InputMode::Normal;
        app.focus = Focus::Terminal;
        assert_eq!(active_input_layer(&app), InputLayer::Terminal);
        Ok(())
    }

    #[test]
    fn test_ui_layout_and_scroll_window_helpers() {
        use crate::tui::ui::{list_row_at, scroll_window_for_selection, ScrollWindow};
        let area = Rect::new(0, 0, 20, 5);
        assert_eq!(list_row_at(area, 0, 10, true, 1), None);
        assert_eq!(list_row_at(area, 0, 10, true, 2), Some(0));
        assert_eq!(list_row_at(area, 5, 10, false, 1), Some(5));
        assert_eq!(list_row_at(area, 5, 10, false, 5), None);
        let w = scroll_window_for_selection(8, 0, 20, 5);
        assert_eq!(
            w,
            ScrollWindow {
                offset: 4,
                visible: 5,
                total: 20
            }
        );
        let w = scroll_window_for_selection(0, 4, 20, 5);
        assert_eq!(w.offset, 0);
    }

    #[test]
    fn test_protocol_parsing_and_terminal_version() {
        use ratatui_image::picker::ProtocolType;
        assert_eq!(App::parse_preview_protocol("auto"), None);
        assert_eq!(
            App::parse_preview_protocol("halfblocks"),
            Some(ProtocolType::Halfblocks)
        );
        assert_eq!(
            App::parse_preview_protocol("sixel"),
            Some(ProtocolType::Sixel)
        );
        assert_eq!(
            App::parse_preview_protocol("kitty"),
            Some(ProtocolType::Kitty)
        );
        assert_eq!(
            App::parse_preview_protocol("iterm2"),
            Some(ProtocolType::Iterm2)
        );
        assert_eq!(App::parse_preview_protocol("unknown"), None);
        let response = b"\x1bP>|WezTerm 20240203-110809-5046fc22\x1b\\";
        assert_eq!(
            App::parse_terminal_version_response(response).as_deref(),
            Some("WezTerm 20240203-110809-5046fc22")
        );
        assert_eq!(App::parse_terminal_version_response(b"noise"), None);
        assert!(App::query_terminal_version(10).is_none());
    }

    #[test]
    fn test_wezterm_env_detection_and_lazy_challenge_conditions() {
        use ratatui_image::picker::ProtocolType;
        assert!(App::env_indicates_wezterm(Some("WezTerm"), None, false));
        assert!(App::env_indicates_wezterm(
            Some("wezterm-nightly"),
            None,
            false
        ));
        assert!(App::env_indicates_wezterm(None, Some("WezTerm"), false));
        assert!(!App::env_indicates_wezterm(Some("iTerm.app"), None, true));
        assert!(!App::env_indicates_wezterm(Some("herdr"), None, true));
        assert!(App::env_indicates_wezterm(None, None, true));
        assert!(!App::env_indicates_wezterm(Some(""), Some(""), false));

        assert!(App::protocol_needs_wezterm_challenge(
            ProtocolType::Kitty,
            false,
            false,
            false
        ));
        assert!(App::protocol_needs_wezterm_challenge(
            ProtocolType::Sixel,
            false,
            false,
            false
        ));
        assert!(App::protocol_needs_wezterm_challenge(
            ProtocolType::Halfblocks,
            false,
            true,
            false
        ));
        assert!(!App::protocol_needs_wezterm_challenge(
            ProtocolType::Halfblocks,
            false,
            false,
            false
        ));
        assert!(!App::protocol_needs_wezterm_challenge(
            ProtocolType::Kitty,
            true,
            false,
            false
        ));
        assert!(!App::protocol_needs_wezterm_challenge(
            ProtocolType::Kitty,
            false,
            false,
            true
        ));
        assert!(!App::protocol_needs_wezterm_challenge(
            ProtocolType::Iterm2,
            false,
            true,
            false
        ));
        assert_eq!(App::challenge_timeout_ms(0), 150);
        assert_eq!(App::challenge_timeout_ms(5), 150);
        assert_eq!(App::challenge_timeout_ms(50), 200);
        assert_eq!(App::challenge_timeout_ms(200), 500);
        assert_eq!(App::challenge_timeout_ms(1000), 1000);
    }

    #[tokio::test]
    async fn test_protocol_challenge_result_switches_to_iterm2_and_reuses_state() -> Result<()> {
        use ratatui_image::picker::{Picker, ProtocolType};
        let dir = tempdir()?;
        let db_dir = tempdir()?;
        let mut app = App::new(
            dir.path().to_path_buf(),
            db_dir.path().join("test.db"),
            None,
            false,
        )
        .await?;
        app.picker = Some(Picker::halfblocks());
        app.set_image_protocol(ProtocolType::Kitty);
        app.terminal_info.detected_protocol = Some(ProtocolType::Kitty);
        app.protocol_challenge_pending = true;
        app.protocol_challenge_done = true;
        app.apply_protocol_challenge_result(
            Some("WezTerm 20240203-110809-5046fc22".to_string()),
            193,
        );
        assert!(!app.protocol_challenge_pending);
        assert_eq!(app.current_protocol_for_display(), ProtocolType::Iterm2);
        assert_eq!(
            app.terminal_info.detected_protocol,
            Some(ProtocolType::Iterm2)
        );
        assert_eq!(
            app.terminal_info.terminal_version.as_deref(),
            Some("WezTerm 20240203-110809-5046fc22")
        );

        // Non-WezTerm response leaves the current protocol unchanged.
        app.picker = Some(Picker::halfblocks());
        app.set_image_protocol(ProtocolType::Kitty);
        app.terminal_info.detected_protocol = Some(ProtocolType::Kitty);
        app.protocol_challenge_pending = true;
        app.apply_protocol_challenge_result(Some("kitty 0.34.0".to_string()), 12);
        assert_eq!(app.current_protocol_for_display(), ProtocolType::Kitty);
        assert_eq!(
            app.terminal_info.detected_protocol,
            Some(ProtocolType::Kitty)
        );
        Ok(())
    }

    #[tokio::test]
    async fn test_search_pane_focus_navigation_wheel_and_esc() -> Result<()> {
        use crate::tui::components::preview::PreviewComponent;
        use crate::tui::components::search::SearchComponent;
        use crate::tui::components::Component;
        use crossterm::event::{Event, KeyCode, KeyEvent};
        use ratatui::backend::TestBackend;

        let dir = tempdir()?;
        let db_dir = tempdir()?;
        let db_path = db_dir.path().join("test.db");
        let mut paths = Vec::new();
        for i in 0..12 {
            let p = dir.path().join(format!("f{:02}.txt", i));
            std::fs::write(&p, format!("file {}", i))?;
            paths.push(p);
        }
        let mut app = App::new(dir.path().to_path_buf(), db_path, None, false).await?;
        app.refresh().await?;
        let table_before = app.table_state.selected();
        app.enter_search_view(paths.clone()).await;
        assert_eq!(app.view_mode, ViewMode::Search);
        assert_eq!(app.focus, Focus::Explorer);
        assert_eq!(app.list_state.selected(), Some(0));

        let mut search = SearchComponent::new();
        let mut preview = PreviewComponent::new();
        let mut terminal = ratatui::Terminal::new(TestBackend::new(100, 20))?;
        terminal.draw(|f| search.draw(f, f.area(), &mut app))?;

        let key = |code| Event::Key(KeyEvent::new(code, KeyModifiers::NONE));
        // Boundary movement must not reload the preview.
        let request_id = app.preview_request_id;
        search.handle_event(&key(KeyCode::Up), &mut app).await?;
        assert_eq!(app.list_state.selected(), Some(0));
        assert_eq!(app.preview_request_id, request_id);

        search.handle_event(&key(KeyCode::Down), &mut app).await?;
        assert_eq!(app.list_state.selected(), Some(1));
        assert_eq!(app.preview_request_id, request_id + 1);

        // reverse_scroll applies to keyboard and wheel list navigation.
        app.config.reverse_scroll = true;
        app.list_state.select(Some(2));
        search.handle_event(&key(KeyCode::Down), &mut app).await?;
        assert_eq!(app.list_state.selected(), Some(1));
        app.config.reverse_scroll = false;

        search
            .handle_event(
                &Event::Key(KeyEvent::new(KeyCode::Down, KeyModifiers::SHIFT)),
                &mut app,
            )
            .await?;
        assert_eq!(app.list_state.selected(), Some(11));
        search.handle_event(&key(KeyCode::PageUp), &mut app).await?;
        assert_eq!(app.list_state.selected(), Some(0));
        search
            .handle_event(&key(KeyCode::PageDown), &mut app)
            .await?;
        assert_eq!(app.list_state.selected(), Some(11));

        // Tab switches panes; Esc in Preview returns to list without leaving Search.
        search.handle_event(&key(KeyCode::Tab), &mut app).await?;
        assert_eq!(app.focus, Focus::Preview);
        preview.handle_event(&key(KeyCode::Esc), &mut app).await?;
        assert_eq!(app.focus, Focus::Explorer);
        assert_eq!(app.view_mode, ViewMode::Search);
        search.handle_event(&key(KeyCode::Tab), &mut app).await?;
        assert_eq!(app.focus, Focus::Preview);
        preview.handle_event(&key(KeyCode::Tab), &mut app).await?;
        assert_eq!(app.focus, Focus::Explorer);

        // Hover-wheel on the list moves selection without stealing focus.
        app.list_state.select(Some(2));
        app.focus = Focus::Preview;
        terminal.draw(|f| search.draw(f, f.area(), &mut app))?;
        let list_rect = app.ui_layout.list;
        let wheel = MouseEvent {
            kind: MouseEventKind::ScrollDown,
            column: list_rect.x + 2,
            row: list_rect.y + 2,
            modifiers: KeyModifiers::empty(),
        };
        search.handle_event(&Event::Mouse(wheel), &mut app).await?;
        assert_eq!(app.list_state.selected(), Some(3));
        assert_eq!(app.focus, Focus::Preview);
        assert_eq!(app.table_state.selected(), table_before);

        // Esc on the list leaves Search for Explorer.
        app.focus = Focus::Explorer;
        search.handle_event(&key(KeyCode::Esc), &mut app).await?;
        assert_eq!(app.view_mode, ViewMode::Explorer);
        assert_eq!(app.focus, Focus::Explorer);
        Ok(())
    }

    #[tokio::test]
    async fn test_search_preview_shared_render_image_nav_and_edit_terminal() -> Result<()> {
        use crate::core::terminal::TerminalSession;
        use crate::tui::app::PreviewLoading;
        use crate::tui::components::preview::PreviewComponent;
        use crate::tui::components::search::SearchComponent;
        use crate::tui::components::Component;
        use crate::tui::events::PreviewData;
        use crossterm::event::{Event, KeyCode, KeyEvent};
        use ratatui::backend::TestBackend;

        let dir = tempdir()?;
        let db_dir = tempdir()?;
        let db_path = db_dir.path().join("test.db");
        let text_path = dir.path().join("a.txt");
        let img1 = dir.path().join("one.png");
        let img2 = dir.path().join("two.png");
        std::fs::write(&text_path, "hello")?;
        image::RgbaImage::from_pixel(4, 4, image::Rgba([1, 2, 3, 255])).save(&img1)?;
        image::RgbaImage::from_pixel(4, 4, image::Rgba([4, 5, 6, 255])).save(&img2)?;
        let mut app = App::new(dir.path().to_path_buf(), db_path, None, false).await?;
        app.picker = Some(ratatui_image::picker::Picker::halfblocks());
        app.refresh().await?;
        let table_before = app.table_state.selected();
        app.enter_search_view(vec![text_path.clone(), img1.clone(), img2.clone()])
            .await;
        app.list_state.select(Some(1));
        app.update_preview().await?;
        app.apply_preview_data(img1.clone(), PreviewData::Image(image::open(&img1)?));

        let mut preview = PreviewComponent::new();
        let key = |code| Event::Key(KeyEvent::new(code, KeyModifiers::NONE));
        preview
            .handle_event(&key(KeyCode::Char('n')), &mut app)
            .await?;
        assert_eq!(app.list_state.selected(), Some(2));
        assert_eq!(app.table_state.selected(), table_before);

        // Loading placeholder is shared with Explorer Preview.
        app.preview_loading = Some(PreviewLoading {
            path: text_path.clone(),
            started_at: std::time::Instant::now(),
        });
        app.original_image = None;
        app.preview_image = None;
        app.preview_loading = Some(PreviewLoading {
            path: text_path.clone(),
            started_at: std::time::Instant::now(),
        });
        let mut search = SearchComponent::new();
        let mut terminal = ratatui::Terminal::new(TestBackend::new(100, 20))?;
        terminal.draw(|f| search.draw(f, f.area(), &mut app))?;
        let text: String = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|c| c.symbol())
            .collect();
        assert!(text.contains("Loading"));
        app.preview_loading = None;

        // `e` on the Search list enters Edit using a shared terminal render path.
        let session = TerminalSession::new("exec sleep 5", dir.path(), 5, 20)?;
        let text_key = test_terminal_key(&app, text_path.clone());
        app.terminals.insert(text_key.clone(), session);
        app.list_state.select(Some(0));
        app.focus = Focus::Explorer;
        search
            .handle_event(&key(KeyCode::Char('e')), &mut app)
            .await?;
        assert_eq!(app.focus, Focus::Terminal);
        assert_eq!(app.active_terminal, Some(text_key));
        assert_eq!(app.view_mode, ViewMode::Search);
        terminal.draw(|f| search.draw(f, f.area(), &mut app))?;
        assert!(app.ui_layout.terminal_inner.is_some());
        app.active_terminal = None;
        app.focus = Focus::Explorer;
        Ok(())
    }

    #[tokio::test]
    async fn test_search_preview_double_click_edit_requires_three_clicks_from_results() -> Result<()>
    {
        use crate::tui::components::search::SearchComponent;
        use crate::tui::components::Component;
        use crossterm::event::Event;
        use ratatui::backend::TestBackend;

        let dir = tempdir()?;
        let db_dir = tempdir()?;
        let db_path = db_dir.path().join("test.db");
        let note = dir.path().join("note.txt");
        std::fs::write(&note, "hello")?;
        let mut app = App::new(dir.path().to_path_buf(), db_path, None, false).await?;
        app.config.editor_command = Some("sh -c 'sleep 5' sh".to_string());
        app.picker = Some(ratatui_image::picker::Picker::halfblocks());
        app.refresh().await?;
        app.enter_search_view(vec![note.clone()]).await;
        let mut search = SearchComponent::new();
        let mut terminal = ratatui::Terminal::new(TestBackend::new(100, 20))?;
        terminal.draw(|f| search.draw(f, f.area(), &mut app))?;
        let detail = app.ui_layout.detail;
        let click = mouse_left_down(detail.x + 2, detail.y + 2);

        search.handle_event(&Event::Mouse(click), &mut app).await?;
        assert_eq!(app.focus, Focus::Preview);
        assert!(app.task_manager.tasks().is_empty());
        search.handle_event(&Event::Mouse(click), &mut app).await?;
        assert!(app.task_manager.tasks().is_empty());
        search.handle_event(&Event::Mouse(click), &mut app).await?;
        assert_eq!(app.focus, Focus::Terminal);
        assert!(app.active_terminal.is_some());
        assert_eq!(app.task_manager.tasks().len(), 1);
        if let Some(task) = app.task_manager.tasks().last() {
            app.cancel_task_by_id(task.id);
        }
        Ok(())
    }

    #[tokio::test]
    async fn test_tasks_selection_identity_live_details_and_detail_keys() -> Result<()> {
        use crate::tui::components::task::TaskComponent;
        use crate::tui::components::Component;
        use crate::tui::tasks::{TaskEvent, TaskKind, TaskProgress, TaskUpdate};
        use crossterm::event::{Event, KeyCode, KeyEvent};
        use ratatui::backend::TestBackend;

        let dir = tempdir()?;
        let db_dir = tempdir()?;
        let db_path = db_dir.path().join("test.db");
        let mut app = App::new(dir.path().to_path_buf(), db_path, None, false).await?;
        let (id1, _) = app.task_manager.add_task(
            TaskKind::KeywordSearch {
                root: dir.path().to_path_buf(),
                query: "needle".into(),
            },
            "Search 'needle' in a workspace with a deliberately long description for wrapping"
                .into(),
            dir.path().to_path_buf(),
        );
        app.task_manager.mark_running(id1);
        let (id2, _) = app.task_manager.add_task(
            TaskKind::DuplicateSearch {
                root: dir.path().to_path_buf(),
                options: Default::default(),
            },
            "Duplicates".into(),
            dir.path().to_path_buf(),
        );
        let (id3, _) = app.task_manager.add_task(
            TaskKind::Terminal {
                path: dir.path().join("term"),
                command: "echo hello".into(),
            },
            "Terminal".into(),
            dir.path().to_path_buf(),
        );

        app.enter_tasks_view().await;
        assert_eq!(app.view_mode, ViewMode::Tasks);
        assert_eq!(app.focus, Focus::Explorer);
        assert_eq!(app.selected_task_id, Some(id3));

        let mut task = TaskComponent::new();
        let mut terminal = ratatui::Terminal::new(TestBackend::new(100, 20))?;
        terminal.draw(|f| task.draw(f, f.area(), &mut app))?;
        let key = |code| Event::Key(KeyEvent::new(code, KeyModifiers::NONE));
        task.handle_event(&key(KeyCode::Down), &mut app).await?;
        assert_eq!(app.selected_task_id, Some(id2));
        task.handle_event(&key(KeyCode::Down), &mut app).await?;
        assert_eq!(app.selected_task_id, Some(id1));
        assert_eq!(app.list_state.selected(), Some(2));

        // Adding a newer task preserves the selected task identity.
        let (id4, _) = app.task_manager.add_task(
            TaskKind::BulkAction {
                name: "Bulk".into(),
                commands: vec!["true".into()],
            },
            "Bulk".into(),
            dir.path().to_path_buf(),
        );
        app.sync_task_selection();
        assert_eq!(app.selected_task_id, Some(id1));
        assert_eq!(app.list_state.selected(), Some(3));
        assert!(id4 > id3);

        // Progress events update the directly rendered details.
        app.task_manager.apply_event(TaskEvent {
            task_id: id1,
            update: TaskUpdate::Progress(TaskProgress {
                phase: "Searching".into(),
                current: 5,
                total: 10,
                message: "Scanning files".into(),
            }),
        });
        let details = app.task_details_text();
        assert!(details.contains("Task #1"));
        assert!(details.contains("Keyword Search"));
        assert!(details.contains("50% (5/10)"));
        assert!(details.contains("Scanning files"));
        assert!(app.task_details_title().contains("Task #1"));
        assert!(app.task_details_title().contains("RUNNING"));

        task.handle_event(&key(KeyCode::Tab), &mut app).await?;
        assert_eq!(app.focus, Focus::Preview);
        let mut small = ratatui::Terminal::new(TestBackend::new(60, 8))?;
        small.draw(|f| task.draw(f, f.area(), &mut app))?;
        task.handle_event(&key(KeyCode::Down), &mut app).await?;
        assert_eq!(app.task_details_scroll, 1);
        task.handle_event(&key(KeyCode::PageDown), &mut app).await?;
        assert!(app.task_details_scroll > 1);
        task.handle_event(&key(KeyCode::End), &mut app).await?;
        let max_scroll = app.task_details_scroll;
        assert!(max_scroll > 1);
        task.handle_event(&key(KeyCode::Home), &mut app).await?;
        assert_eq!(app.task_details_scroll, 0);

        // Live updates keep the reader's scroll offset (clamped to max).
        app.task_details_scroll = 2;
        app.task_manager.apply_event(TaskEvent {
            task_id: id1,
            update: TaskUpdate::Progress(TaskProgress {
                phase: "Searching".into(),
                current: 7,
                total: 10,
                message: "Scanning more files".into(),
            }),
        });
        small.draw(|f| task.draw(f, f.area(), &mut app))?;
        assert_eq!(app.task_details_scroll, 2);
        assert!(app.task_details_text().contains("70% (7/10)"));

        // Preview-only keys must not leak into Tasks Details.
        let table_before = app.table_state.selected();
        let preview_request = app.preview_request_id;
        app.original_image = None;
        app.slideshow_active = false;
        for ch in ['e', 'n', 'p', 's', '+'] {
            task.handle_event(&key(KeyCode::Char(ch)), &mut app).await?;
        }
        assert_eq!(app.focus, Focus::Preview);
        assert_eq!(app.table_state.selected(), table_before);
        assert_eq!(app.preview_request_id, preview_request);
        assert_eq!(app.active_terminal, None);
        assert!(!app.slideshow_active);

        // Esc in details returns to the list; Esc again leaves Tasks.
        task.handle_event(&key(KeyCode::Esc), &mut app).await?;
        assert_eq!(app.focus, Focus::Explorer);
        assert_eq!(app.view_mode, ViewMode::Tasks);
        task.handle_event(&key(KeyCode::Esc), &mut app).await?;
        assert_eq!(app.focus, Focus::Explorer);
        assert_eq!(app.view_mode, ViewMode::Explorer);
        Ok(())
    }

    #[tokio::test]
    async fn test_tasks_open_cancel_mouse_and_empty_state() -> Result<()> {
        use crate::core::TaskData;
        use crate::tui::components::task::TaskComponent;
        use crate::tui::components::Component;
        use crate::tui::tasks::{TaskEvent, TaskKind, TaskStatus, TaskUpdate};
        use crossterm::event::{Event, KeyCode, KeyEvent};
        use ratatui::backend::TestBackend;

        let dir = tempdir()?;
        let db_dir = tempdir()?;
        let db_path = db_dir.path().join("test.db");
        let note = dir.path().join("found.txt");
        std::fs::write(&note, "hello")?;
        let mut app = App::new(dir.path().to_path_buf(), db_path, None, false).await?;
        app.refresh().await?;
        let mut task = TaskComponent::new();
        let mut terminal = ratatui::Terminal::new(TestBackend::new(100, 20))?;

        app.enter_tasks_view().await;
        terminal.draw(|f| task.draw(f, f.area(), &mut app))?;
        let text: String = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|c| c.symbol())
            .collect();
        assert!(text.contains("No tasks yet"));
        assert!(app.task_details_text().contains("No tasks yet"));

        let (id1, _) = app.task_manager.add_task(
            TaskKind::KeywordSearch {
                root: dir.path().to_path_buf(),
                query: "hello".into(),
            },
            "Search hello".into(),
            dir.path().to_path_buf(),
        );
        app.task_manager.mark_running(id1);
        app.task_manager.apply_event(TaskEvent {
            task_id: id1,
            update: TaskUpdate::Finished {
                message: "Found 1 matches".into(),
                data: Some(TaskData::Search(vec![note.clone()])),
            },
        });
        app.enter_tasks_view().await;
        terminal.draw(|f| task.draw(f, f.area(), &mut app))?;
        let list_rect = app.ui_layout.list;
        let click = mouse_left_down(list_rect.x + 2, list_rect.y + 1);
        task.handle_event(&Event::Mouse(click), &mut app).await?;
        assert_eq!(app.selected_task_id, Some(id1));
        assert_eq!(app.focus, Focus::Explorer);
        // Double click opens the Search result of a finished task.
        task.handle_event(&Event::Mouse(click), &mut app).await?;
        assert_eq!(app.view_mode, ViewMode::Search);
        assert_eq!(app.focus, Focus::Explorer);
        assert_eq!(app.search_results, vec![note]);

        // Cancel selected task with x, and Ctrl+C from Details.
        let (id2, _) = app.task_manager.add_task(
            TaskKind::KeywordSearch {
                root: dir.path().to_path_buf(),
                query: "queued".into(),
            },
            "Queued task".into(),
            dir.path().to_path_buf(),
        );
        app.enter_tasks_view().await;
        app.select_task_row(0);
        assert_eq!(app.selected_task_id, Some(id2));
        task.handle_event(
            &Event::Key(KeyEvent::new(KeyCode::Char('x'), KeyModifiers::NONE)),
            &mut app,
        )
        .await?;
        assert_eq!(
            app.task_manager.get(id2).unwrap().status,
            TaskStatus::Cancelled
        );

        let (id3, _) = app.task_manager.add_task(
            TaskKind::KeywordSearch {
                root: dir.path().to_path_buf(),
                query: "queued2".into(),
            },
            "Queued task 2".into(),
            dir.path().to_path_buf(),
        );
        app.select_task_row(0);
        assert_eq!(app.selected_task_id, Some(id3));
        app.focus = Focus::Preview;
        task.handle_event(
            &Event::Key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL)),
            &mut app,
        )
        .await?;
        assert_eq!(
            app.task_manager.get(id3).unwrap().status,
            TaskStatus::Cancelled
        );
        Ok(())
    }

    #[tokio::test]
    async fn test_status_hints_and_guide_defaults_for_search_tasks() -> Result<()> {
        use crate::tui::components::guide_overlay::{GuideOverlayComponent, GuideSection};
        use crate::tui::components::status_bar::StatusBarComponent;
        use crate::tui::components::Component;
        use ratatui::backend::TestBackend;

        let dir = tempdir()?;
        let db_dir = tempdir()?;
        let db_path = db_dir.path().join("test.db");
        let note = dir.path().join("note.txt");
        std::fs::write(&note, "hello")?;
        let mut app = App::new(dir.path().to_path_buf(), db_path, None, false).await?;
        app.refresh().await?;
        app.enter_search_view(vec![note]).await;
        let mut bar = StatusBarComponent::new();
        let mut terminal = ratatui::Terminal::new(TestBackend::new(120, 20))?;
        let draw_bar = |bar: &mut StatusBarComponent,
                        app: &mut App,
                        terminal: &mut ratatui::Terminal<TestBackend>|
         -> Result<String> {
            terminal.draw(|f| {
                bar.draw(f, Rect::new(0, 19, 120, 1), app);
            })?;
            Ok(terminal
                .backend()
                .buffer()
                .content()
                .iter()
                .map(|c| c.symbol())
                .collect())
        };
        let text = draw_bar(&mut bar, &mut app, &mut terminal)?;
        assert!(text.contains("[Enter] Jump"));
        assert!(text.contains("[Tab] Preview"));
        assert!(text.contains("Refresh"));

        app.focus = Focus::Preview;
        let text = draw_bar(&mut bar, &mut app, &mut terminal)?;
        assert!(text.contains("[Tab] List"));
        assert!(text.contains("[e] Edit"));

        app.enter_tasks_view().await;
        let text = draw_bar(&mut bar, &mut app, &mut terminal)?;
        assert!(text.contains("[x/c] Cancel"));
        assert!(text.contains("[Tab] Details"));
        assert!(text.contains("[Enter] Open"));

        app.focus = Focus::Preview;
        let text = draw_bar(&mut bar, &mut app, &mut terminal)?;
        assert!(text.contains("[Arrows] Scroll"));
        assert!(text.contains("[Tab] List"));
        assert!(!text.contains("[e] Edit"));

        let mut guide = GuideOverlayComponent::new();
        let mut guide_terminal = ratatui::Terminal::new(TestBackend::new(100, 40))?;
        app.show_guide_overlay = true;
        guide_terminal.draw(|f| guide.draw(f, f.area(), &mut app))?;
        assert_eq!(guide.current_section(), GuideSection::Files);
        app.show_guide_overlay = false;
        let _ = guide_terminal.draw(|f| guide.draw(f, f.area(), &mut app));

        app.enter_search_view(vec![dir.path().join("note.txt")])
            .await;
        app.focus = Focus::Preview;
        app.show_guide_overlay = true;
        guide_terminal.draw(|f| guide.draw(f, f.area(), &mut app))?;
        assert_eq!(guide.current_section(), GuideSection::PreviewEdit);
        Ok(())
    }

    #[tokio::test]
    async fn test_ssh_cli_validation_and_goto_restrictions() -> Result<()> {
        use crate::core::ssh::{parse_ssh_destination, SshCliOptions, SshConnectionSpec};
        let dir = tempdir()?;
        let db_dir = tempdir()?;
        let cli = SshCliOptions {
            options: vec!["ProxyJump=bastion".to_string()],
            ..SshCliOptions::default()
        };
        let err = App::new_with_options(
            dir.path().to_path_buf(),
            Some(db_dir.path().join("a.db")),
            None,
            false,
            cli,
        )
        .await
        .err()
        .expect("ssh options without ssh mode must fail");
        assert!(err.to_string().contains("require --ssh"));

        let mut app = App::new(
            dir.path().to_path_buf(),
            db_dir.path().join("b.db"),
            None,
            false,
        )
        .await?;
        app.refresh().await?;
        let spec = SshConnectionSpec::from_destination(
            parse_ssh_destination("alice@example.com:2222")?,
            &SshCliOptions::default(),
            &app.config.storage.ssh,
        )?;
        app.terminal_info.backend = format!("SSH {}", spec.display_destination());
        assert!(app
            .terminal_info
            .backend
            .contains("SSH alice@example.com:2222"));
        app.ssh_connection = Some(spec);
        app.ssh_home = Some(PathBuf::from("/home/alice"));
        let original_dir = app.current_dir.clone();
        let original_instance = app.backend_instance_id;
        let (tx, _rx) = tokio::sync::mpsc::channel(8);
        app.attach_preview_service(tx);
        app.navigate_to("ssh://other.example.com/tmp").await?;
        assert_eq!(
            app.pending_directory_load.as_ref().unwrap().target_path,
            PathBuf::from("ssh://other.example.com/tmp")
        );
        assert_eq!(app.backend_instance_id, original_instance);
        assert_eq!(app.current_dir, original_dir);
        assert!(app.cancel_activity());
        app.navigate_to("od://").await?;
        assert_eq!(
            app.pending_directory_load.as_ref().unwrap().target_path,
            PathBuf::from("od://")
        );
        assert_eq!(app.backend_instance_id, original_instance);
        assert_eq!(app.current_dir, original_dir);
        assert!(app.cancel_activity());
        Ok(())
    }

    #[tokio::test]
    async fn test_ssh_path_resolution_and_watch_defaults() -> Result<()> {
        use crate::core::ssh::{resolve_remote_path, SshCliOptions, SshConnectionSpec};
        use std::path::Path;
        let home = PathBuf::from("/home/alice");
        assert_eq!(resolve_remote_path("~", Path::new("/srv"), &home), home);
        assert_eq!(
            resolve_remote_path("sub", Path::new("/srv"), &home),
            PathBuf::from("/srv/sub")
        );
        assert_eq!(
            resolve_remote_path("/var/log", Path::new("/srv"), &home),
            PathBuf::from("/var/log")
        );
        let cfg = crate::core::config::SshConfig::default();
        assert_eq!(cfg.watch_mode, "off");
        assert_eq!(cfg.connect_timeout_ms, 10_000);
        assert_eq!(cfg.pool_size, 2);
        let dest = crate::core::ssh::parse_ssh_destination("host")?;
        let spec = SshConnectionSpec::from_destination(dest, &SshCliOptions::default(), &cfg)?;
        let args = spec.sftp_args();
        assert!(args.contains(&"-o".to_string()));
        assert!(!args.iter().any(|arg| arg.starts_with("BatchMode=")));
        assert!(args.windows(2).any(|w| w[0] == "-s" && w[1] == "host"));
        Ok(())
    }

    #[test]
    fn test_terminal_restore_sequence_and_writer() {
        let seq = terminal_restore_sequence();
        for token in [
            "?1003l", "?1002l", "?1000l", "?1015l", "?1006l", "?1005l", "?1004l", "?2004l", "?25h",
            "0m", "?1049l", "2J", "?1049l", "Ga=d",
        ] {
            assert!(
                seq.contains(token),
                "missing restore token {} in {:?}",
                token,
                seq
            );
        }
        let mut out = Vec::new();
        write_restore_sequence(&mut out).unwrap();
        assert_eq!(String::from_utf8(out).unwrap(), seq);
    }

    #[tokio::test]
    async fn test_file_info_popup_loading_loaded_error_scroll_and_close() -> Result<()> {
        use crate::core::file_info::{FileInfo, FileKind};
        use crate::tui::components::action_menu::{ActionMenuComponent, ContextMenuAction};
        use crate::tui::components::explorer::ExplorerComponent;
        use crate::tui::components::file_info::{FileInfoComponent, FileInfoLoadState};
        use crate::tui::components::Component;
        use crate::tui::ui::{popup_bounds, rect_contains};
        use crossterm::event::{Event, KeyCode, KeyEvent};
        use ratatui::backend::TestBackend;

        let dir = tempdir()?;
        let db_dir = tempdir()?;
        let db_path = db_dir.path().join("test.db");
        let file = dir.path().join("note.txt");
        std::fs::write(&file, "hello info")?;
        let mut app = App::new(dir.path().to_path_buf(), db_path, None, false).await?;
        app.refresh().await?;
        select_path(&mut app, &file);

        // Explorer `i` opens the loading state for the selected entry.
        let mut explorer = ExplorerComponent::new();
        explorer
            .handle_event(
                &Event::Key(KeyEvent::new(KeyCode::Char('i'), KeyModifiers::NONE)),
                &mut app,
            )
            .await?;
        let state = app.file_info.as_ref().expect("file info opened");
        assert_eq!(state.path, file);
        assert!(matches!(state.state, FileInfoLoadState::Loading));
        assert_eq!(active_input_layer(&app), InputLayer::FileInfo);
        let items = ActionMenuComponent::build_items(&app);
        assert!(items
            .iter()
            .any(|item| item.action == ContextMenuAction::Info && item.label == "Info"));

        let mut component = FileInfoComponent::new();
        let mut terminal = ratatui::Terminal::new(TestBackend::new(100, 25))?;
        terminal.draw(|f| component.draw(f, f.area(), &mut app))?;
        let text: String = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|c| c.symbol())
            .collect();
        assert!(text.contains("File Info: note.txt"));
        assert!(
            text.contains("[x]"),
            "file info close button missing: {}",
            text
        );
        assert!(text.contains("Loading file info"));
        let bounds = popup_bounds(Rect::new(0, 0, 100, 25));
        let area = component.last_area().expect("popup area");
        assert!(rect_contains(bounds, area.x, area.y));
        assert!(area.right() <= bounds.right() && area.bottom() <= bounds.bottom());
        // Outside click is consumed and does not close the popup.
        component
            .handle_event(&Event::Mouse(mouse_left_down(0, 0)), &mut app)
            .await?;
        assert!(app.file_info.is_some());

        let request_id = app.file_info.as_ref().unwrap().request_id;
        let info = FileInfo {
            path: file.clone(),
            kind: FileKind::File,
            size: Some(12_345),
            mode: Some(0o100640),
            uid: Some(1000),
            gid: Some(100),
            owner: Some("alice".to_string()),
            group: Some("staff".to_string()),
            nlink: Some(1),
            inode: Some(42),
            blocks: Some(8),
            modified: None,
            accessed: None,
            changed: None,
            symlink_target: None,
            hash: None,
        };
        app.apply_file_info_event(request_id, file.clone(), Ok(info));
        // Stale request id is ignored.
        app.apply_file_info_event(request_id + 100, file.clone(), Err("stale".to_string()));
        terminal.draw(|f| component.draw(f, f.area(), &mut app))?;
        let text: String = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|c| c.symbol())
            .collect();
        assert!(text.contains("12,345 bytes"));
        assert!(text.contains("-rw-r----- (0640)"));
        assert!(text.contains("alice (uid 1000)"));
        assert!(text.contains("Backend     : Local"));
        assert!(!text.contains("stale"));

        // Small popup scrolls with keys and wheel, and i closes it.
        let mut small = ratatui::Terminal::new(TestBackend::new(60, 12))?;
        small.draw(|f| component.draw(f, f.area(), &mut app))?;
        let max_scroll = component.last_max_scroll();
        assert!(max_scroll > 0, "expected scrollable content");
        component
            .handle_event(
                &Event::Key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE)),
                &mut app,
            )
            .await?;
        assert_eq!(app.file_info.as_ref().unwrap().scroll, 1);
        component
            .handle_event(
                &Event::Mouse(MouseEvent {
                    kind: MouseEventKind::ScrollDown,
                    column: 5,
                    row: 3,
                    modifiers: KeyModifiers::empty(),
                }),
                &mut app,
            )
            .await?;
        assert_eq!(app.file_info.as_ref().unwrap().scroll, 4);

        // Error state is visible on a normal window and narrow layout stays clamped.
        let error_request = app.file_info.as_ref().unwrap().request_id;
        app.apply_file_info_event(
            error_request,
            file.clone(),
            Err("permission denied".to_string()),
        );
        terminal.draw(|f| component.draw(f, f.area(), &mut app))?;
        let text: String = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|c| c.symbol())
            .collect();
        assert!(text.contains("permission denied"));
        let mut narrow = ratatui::Terminal::new(TestBackend::new(30, 8))?;
        narrow.draw(|f| component.draw(f, f.area(), &mut app))?;
        let bounds = popup_bounds(Rect::new(0, 0, 30, 8));
        let area = component.last_area().expect("narrow popup");
        assert!(rect_contains(bounds, area.x, area.y));
        assert!(area.right() <= bounds.right() && area.bottom() <= bounds.bottom());

        component
            .handle_event(
                &Event::Key(KeyEvent::new(KeyCode::Char('i'), KeyModifiers::NONE)),
                &mut app,
            )
            .await?;
        assert!(app.file_info.is_none());
        Ok(())
    }

    #[tokio::test]
    async fn test_terminal_task_failure_notifies_and_keeps_output_tail() -> Result<()> {
        let dir = tempdir()?;
        let db_dir = tempdir()?;
        let db_path = db_dir.path().join("test.db");
        let note = dir.path().join("note.txt");
        std::fs::write(&note, "hello")?;
        let mut app = App::new(dir.path().to_path_buf(), db_path, None, false).await?;
        app.refresh().await?;
        select_path(&mut app, &note);
        app.config.editor_command = Some("sh -c 'echo boom >&2; exit 7' sh".to_string());
        app.open_in_editor()?;
        assert_eq!(app.task_manager.tasks().len(), 1);
        for _ in 0..200 {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            app.poll_terminal_tasks().await;
            if !app.task_manager.tasks()[0].status.is_active() {
                break;
            }
        }
        let task = &app.task_manager.tasks()[0];
        assert_eq!(
            task.status,
            TaskStatus::Failed("Terminal exited with code 7".to_string())
        );
        let failure = task.failure.as_ref().expect("failure detail");
        assert!(failure.summary.contains("code 7"));
        assert!(failure.detail.as_deref().unwrap_or("").contains("boom"));
        assert!(app.terminals.is_empty());
        let message = app
            .notifications
            .current()
            .expect("error notification")
            .message
            .clone();
        assert!(message.contains("Task #1"));
        assert!(message.contains("failed"));
        assert!(message.contains("code 7"));
        app.enter_tasks_view().await;
        let details = app.task_details_text();
        assert!(details.contains("Terminal exited with code 7"));
        assert!(details.contains("boom"));
        Ok(())
    }

    #[tokio::test]
    async fn test_bulk_action_failure_captures_stderr_without_notification_loss() -> Result<()> {
        use crate::core::config::{ActionConfig, ElevationMode};
        let dir = tempdir()?;
        let db_dir = tempdir()?;
        let db_path = db_dir.path().join("test.db");
        let a = dir.path().join("a.txt");
        let b = dir.path().join("b.txt");
        std::fs::write(&a, "a")?;
        std::fs::write(&b, "b")?;
        let mut app = App::new(dir.path().to_path_buf(), db_path, None, false).await?;
        app.refresh().await?;
        app.selected_paths.insert(a);
        app.selected_paths.insert(b);
        let action = ActionConfig {
            name: "FailBulk".to_string(),
            command: "echo bulboom >&2; exit 3".to_string(),
            shortcut: None,
            confirm: false,
            bulk: false,
            separator: " ".to_string(),
            elevation: ElevationMode::None,
            interactive: false,
            operation: None,
            overwrite: false,
            recursive: false,
            backends: Vec::new(),
        };
        app.execute_action_task(&action, &[])?;
        assert!(matches!(
            app.task_manager.tasks()[0].kind,
            crate::tui::tasks::TaskKind::BulkAction { .. }
        ));
        for _ in 0..200 {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            app.tick_tasks().await;
            if !app.task_manager.tasks()[0].status.is_active() {
                break;
            }
        }
        let task = &app.task_manager.tasks()[0];
        let failure = task.failure.as_ref().expect("bulk failure");
        assert!(failure.detail.as_deref().unwrap_or("").contains("bulboom"));
        let message = app
            .notifications
            .current()
            .expect("error banner")
            .message
            .clone();
        assert!(message.contains("Task #1"));
        assert!(message.contains("failed"));
        assert!(message.contains("exit status: 3"));
        Ok(())
    }

    #[tokio::test]
    async fn test_optional_elevation_toggle_in_action_form_and_config_labels() -> Result<()> {
        use crate::core::config::{ActionConfig, ElevationMode};
        use crate::tui::components::action_form::ActionFormComponent;
        use crate::tui::components::action_menu::ActionMenuComponent;
        use crate::tui::components::Component;
        use crossterm::event::{Event, KeyCode, KeyEvent};
        use ratatui::backend::TestBackend;

        let dir = tempdir()?;
        let db_dir = tempdir()?;
        let mut app = App::new(
            dir.path().to_path_buf(),
            db_dir.path().join("test.db"),
            None,
            false,
        )
        .await?;
        let action = ActionConfig {
            name: "MaybeRoot".to_string(),
            command: "true".to_string(),
            shortcut: None,
            confirm: false,
            bulk: false,
            separator: " ".to_string(),
            elevation: ElevationMode::Optional,
            interactive: false,
            operation: None,
            overwrite: false,
            recursive: false,
            backends: Vec::new(),
        };
        app.config.actions = vec![action.clone()];
        let items = ActionMenuComponent::build_items(&app);
        assert!(items
            .iter()
            .any(|item| item.label.contains("[sudo optional]")));
        app.pending_action = Some(action);
        app.input_mode = InputMode::Action;
        app.action_elevated_now = false;
        app.action_placeholders.clear();
        app.action_inputs.clear();
        app.action_focus_idx = 0;
        let mut form = ActionFormComponent::new();
        let mut terminal = ratatui::Terminal::new(TestBackend::new(80, 20))?;
        terminal.draw(|f| form.draw(f, f.area(), &mut app))?;
        let text: String = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|c| c.symbol())
            .collect();
        assert!(text.contains("Run with sudo"));
        assert!(text.contains("[sudo optional]"));
        let enter = Event::Key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        form.handle_event(&enter, &mut app).await?;
        assert!(app.action_elevated_now);
        assert!(app.pending_action.is_some());
        assert_eq!(app.input_mode, InputMode::Action);
        form.handle_event(&enter, &mut app).await?;
        assert!(!app.action_elevated_now);
        form.handle_event(&enter, &mut app).await?;
        assert!(app.action_elevated_now);
        form.handle_event(
            &Event::Key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)),
            &mut app,
        )
        .await?;
        assert!(app.pending_action.is_none());
        assert!(!app.action_elevated_now);
        assert_eq!(app.input_mode, InputMode::Normal);
        Ok(())
    }

    #[tokio::test]
    async fn test_detached_interactive_task_marks_tty_and_notifies_once() -> Result<()> {
        let dir = tempdir()?;
        let db_dir = tempdir()?;
        let db_path = db_dir.path().join("test.db");
        let note = dir.path().join("note.txt");
        std::fs::write(&note, "hello")?;
        let mut app = App::new(dir.path().to_path_buf(), db_path, None, false).await?;
        app.refresh().await?;
        select_path(&mut app, &note);
        app.config.editor_command = Some("sh -c 'sleep 5' sh".to_string());
        app.open_in_editor()?;
        app.focus = Focus::Explorer;
        app.active_terminal = None;
        let (tx, _rx) = tokio::sync::mpsc::channel(4);
        app.attach_preview_service(tx);
        app.poll_terminal_tasks().await;
        let notification = app.notifications.current().expect("interactive notice");
        assert!(notification.message.contains("interactive"));
        assert!(notification.message.contains("Task #1"));
        // A second poll without new output does not repeat the notice.
        app.notifications.dismiss_all();
        app.poll_terminal_tasks().await;
        assert!(app.notifications.current().is_none());
        app.enter_tasks_view().await;
        assert!(app.task_details_text().contains("Interaction : TTY"));
        if let Some(task) = app.task_manager.tasks().last() {
            app.cancel_task_by_id(task.id);
        }
        Ok(())
    }

    #[tokio::test]
    async fn test_default_action_menu_capabilities_on_local_and_onedrive() -> Result<()> {
        use crate::core::onedrive::{auth, OneDriveBackend, TokenData};
        use crate::core::StorageBackend;
        use crate::tui::components::action_menu::ActionMenuComponent;

        let dir = tempdir()?;
        let db_dir = tempdir()?;
        let note = dir.path().join("note.txt");
        std::fs::write(&note, "hello")?;
        let mut app = App::new(
            dir.path().to_path_buf(),
            db_dir.path().join("test.db"),
            None,
            false,
        )
        .await?;
        app.refresh().await?;
        select_path(&mut app, &note);
        let items = ActionMenuComponent::build_items(&app);
        let archive = items
            .iter()
            .find(|i| i.label.starts_with("Archive"))
            .expect("archive action");
        assert!(archive.enabled, "reason: {:?}", archive.disabled_reason);
        assert!(items.iter().any(|i| i.label.starts_with("Create symlink")));
        assert!(items.iter().any(|i| i.label == "Copy" && i.enabled));
        assert!(items
            .iter()
            .any(|i| i.label.starts_with("Chmod") && i.enabled));

        // Simulate a cloud backend: shell actions and POSIX metadata actions
        // are disabled with a reason; stock operations remain available.
        let token = TokenData {
            access_token: "token".to_string(),
            refresh_token: None,
            expiry: Some(chrono::Utc::now() + chrono::Duration::hours(1)),
        };
        let backend: Arc<dyn StorageBackend> = Arc::new(OneDriveBackend::new(
            token,
            auth::create_client("id", "common", None).unwrap(),
            None,
        ));
        app.backend = backend;
        let items = ActionMenuComponent::build_items(&app);
        let archive = items
            .iter()
            .find(|i| i.label.starts_with("Archive"))
            .unwrap();
        assert!(!archive.enabled);
        assert!(archive
            .disabled_reason
            .as_deref()
            .unwrap_or("")
            .contains("Shell action is not available on OneDrive"));
        let chmod = items.iter().find(|i| i.label.starts_with("Chmod")).unwrap();
        assert!(!chmod.enabled);
        assert!(chmod
            .disabled_reason
            .as_deref()
            .unwrap_or("")
            .contains("not supported on OneDrive"));
        let chown = items.iter().find(|i| i.label.starts_with("Chown")).unwrap();
        assert!(!chown.enabled);
        let copy = items.iter().find(|i| i.label == "Copy").unwrap();
        assert!(copy.enabled, "reason: {:?}", copy.disabled_reason);
        Ok(())
    }

    #[tokio::test]
    async fn test_backend_operation_tasks_copy_and_delete_on_local() -> Result<()> {
        use crate::core::config::{ActionConfig, ElevationMode};
        use crate::core::{BackendOperationKind, TaskData};
        use crate::tui::tasks::TaskKind;

        let dir = tempdir()?;
        let db_dir = tempdir()?;
        let source = dir.path().join("source.txt");
        std::fs::write(&source, "payload")?;
        let mut app = App::new(
            dir.path().to_path_buf(),
            db_dir.path().join("test.db"),
            None,
            false,
        )
        .await?;
        app.refresh().await?;
        select_path(&mut app, &source);
        app.selected_paths.insert(source.clone());

        let copy_action = ActionConfig {
            name: "Copy".to_string(),
            command: String::new(),
            shortcut: Some('c'),
            confirm: false,
            bulk: false,
            separator: " ".to_string(),
            elevation: ElevationMode::None,
            interactive: false,
            operation: Some("copy".to_string()),
            overwrite: false,
            recursive: true,
            backends: Vec::new(),
        };
        let copied = dir.path().join("copied.txt");
        app.execute_action_task(&copy_action, &[copied.to_string_lossy().to_string()])?;
        assert!(matches!(
            app.task_manager.tasks()[0].kind,
            TaskKind::FileOperation {
                operation: BackendOperationKind::Copy,
                privileged: false,
                ..
            }
        ));
        for _ in 0..300 {
            app.tick_tasks().await;
            if app.task_manager.tasks()[0].status.is_terminal() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert_eq!(app.task_manager.tasks()[0].status, TaskStatus::Finished);
        assert_eq!(std::fs::read(&copied)?, b"payload");
        match app.task_manager.tasks()[0].result.as_ref() {
            Some(TaskData::FileOperation {
                operation,
                completed,
                skipped,
                errors,
            }) => {
                assert_eq!(*operation, BackendOperationKind::Copy);
                assert_eq!(completed.len(), 1);
                assert!(skipped.is_empty());
                assert!(errors.is_empty());
            }
            other => panic!("unexpected result: {:?}", other),
        }
        assert!(app.task_details_text().contains("copy: 1 completed"));

        // Plain-path copies keep legacy backend semantics, including overwrite.
        std::fs::write(&copied, b"old")?;
        let overwrite_action = ActionConfig {
            overwrite: true,
            ..copy_action.clone()
        };
        app.execute_action_task(&overwrite_action, &[copied.to_string_lossy().to_string()])?;
        let overwrite_id = app.task_manager.tasks().last().unwrap().id;
        for _ in 0..300 {
            app.tick_tasks().await;
            if app
                .task_manager
                .get(overwrite_id)
                .is_some_and(|task| task.status.is_terminal())
            {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert_eq!(
            app.task_manager.get(overwrite_id).unwrap().status,
            TaskStatus::Finished
        );
        assert_eq!(std::fs::read(&copied)?, b"payload");
        assert!(app.transfer_conflicts.is_empty());

        // Delete the copied file through a backend operation task and ensure
        // marks/results are cleaned up and the view refreshes.
        app.selected_paths.clear();
        app.selected_paths.insert(copied.clone());
        mark_duplicate_path(&mut app, &copied);
        app.duplicates = duplicate_groups(vec![("h", vec![copied.clone(), source.clone()])]);
        let delete_action = ActionConfig {
            name: "Delete".to_string(),
            command: String::new(),
            shortcut: Some('x'),
            confirm: false,
            bulk: false,
            separator: " ".to_string(),
            elevation: ElevationMode::None,
            interactive: false,
            operation: Some("delete".to_string()),
            overwrite: false,
            recursive: false,
            backends: Vec::new(),
        };
        app.execute_action_task(&delete_action, &[])?;
        for _ in 0..300 {
            app.tick_tasks().await;
            if app
                .task_manager
                .tasks()
                .last()
                .unwrap()
                .status
                .is_terminal()
            {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert_eq!(
            app.task_manager.tasks().last().unwrap().status,
            TaskStatus::Finished
        );
        assert!(!copied.exists());
        assert!(!has_duplicate_mark(&app, &copied));
        assert!(!app.selected_paths.contains(&copied));
        assert!(app
            .duplicates
            .iter()
            .all(|group| !group.entries.iter().any(|entry| entry.file.path == copied)));
        assert!(app.entries.iter().all(|e| e.path != copied));
        Ok(())
    }

    #[tokio::test]
    async fn test_elevated_uri_transfer_is_rejected_while_plain_path_stays_legacy() -> Result<()> {
        use crate::core::config::{ActionConfig, ElevationMode};
        use crate::core::BackendOperationKind;
        use crate::tui::tasks::TaskKind;

        let dir = tempdir()?;
        let db_dir = tempdir()?;
        let source = dir.path().join("source.txt");
        std::fs::write(&source, "payload")?;
        let mut app = App::new(
            dir.path().to_path_buf(),
            db_dir.path().join("test.db"),
            None,
            false,
        )
        .await?;
        app.refresh().await?;
        select_path(&mut app, &source);
        app.selected_paths.insert(source.clone());
        let action = ActionConfig {
            name: "Copy (sudo)".to_string(),
            command: String::new(),
            shortcut: None,
            confirm: false,
            bulk: false,
            separator: " ".to_string(),
            elevation: ElevationMode::Sudo,
            interactive: false,
            operation: Some("copy".to_string()),
            overwrite: false,
            recursive: true,
            backends: Vec::new(),
        };

        let before = app.task_manager.tasks().len();
        let error = app
            .execute_action_task(&action, &["ssh://example.com/dest.txt".to_string()])
            .expect_err("URIs must reject elevated transfers");
        assert!(
            error
                .to_string()
                .contains("Elevation is not supported for safe tab transfers"),
            "unexpected error: {:#}",
            error
        );
        assert_eq!(app.task_manager.tasks().len(), before);

        // Occupy all terminal slots so the legacy sudo task is queued without
        // spawning a real sudo/PTY process in the test environment.
        for index in 0..app.task_manager.max_terminals() {
            let (id, _) = app.task_manager.add_task(
                TaskKind::Terminal {
                    path: dir.path().join(format!("dummy-{index}")),
                    command: "true".to_string(),
                },
                "dummy".to_string(),
                dir.path().to_path_buf(),
            );
            app.task_manager.mark_running(id);
        }
        let destination = dir.path().join("dest.txt");
        app.execute_action_task(&action, &[destination.to_string_lossy().to_string()])?;
        let task = app.task_manager.tasks().last().unwrap();
        assert_eq!(task.status, TaskStatus::Queued);
        match &task.kind {
            TaskKind::FileOperation {
                operation: BackendOperationKind::Copy,
                privileged: true,
                pty_path: Some(_),
                ..
            } => {}
            other => panic!("unexpected legacy elevated task: {:?}", other),
        }
        Ok(())
    }

    #[tokio::test]
    async fn test_backend_operation_form_preview_and_optional_elevation_capability() -> Result<()> {
        use crate::core::config::{ActionConfig, ElevationMode};
        use crate::core::onedrive::{auth, OneDriveBackend, TokenData};
        use crate::core::StorageBackend;
        use crate::tui::components::action_form::ActionFormComponent;
        use crate::tui::components::Component;
        use ratatui::backend::TestBackend;

        let dir = tempdir()?;
        let db_dir = tempdir()?;
        let file = dir.path().join("a.txt");
        std::fs::write(&file, "x")?;
        let mut app = App::new(
            dir.path().to_path_buf(),
            db_dir.path().join("test.db"),
            None,
            false,
        )
        .await?;
        app.refresh().await?;
        select_path(&mut app, &file);
        let copy_action = ActionConfig {
            name: "Copy".to_string(),
            command: String::new(),
            shortcut: Some('c'),
            confirm: true,
            bulk: false,
            separator: " ".to_string(),
            elevation: ElevationMode::Optional,
            interactive: false,
            operation: Some("copy".to_string()),
            overwrite: false,
            recursive: true,
            backends: Vec::new(),
        };
        app.pending_action = Some(copy_action.clone());
        app.action_placeholders = copy_action.placeholders();
        app.action_inputs = vec!["backup".to_string()];
        app.input_mode = InputMode::Action;
        let mut form = ActionFormComponent::new();
        let mut terminal = ratatui::Terminal::new(TestBackend::new(90, 34))?;
        terminal.draw(|f| form.draw(f, f.area(), &mut app))?;
        let text: String = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|c| c.symbol())
            .collect();
        assert!(text.contains("Copy 1 item(s)"), "text was: {}", text);
        assert!(text.contains("Backend: Local"));
        assert!(text.contains("Run with sudo"));
        assert!(text.contains("[sudo optional]"));

        // OneDrive has no elevation capability: no sudo toggle or badge.
        let token = TokenData {
            access_token: "token".to_string(),
            refresh_token: None,
            expiry: Some(chrono::Utc::now() + chrono::Duration::hours(1)),
        };
        let backend: Arc<dyn StorageBackend> = Arc::new(OneDriveBackend::new(
            token,
            auth::create_client("id", "common", None).unwrap(),
            None,
        ));
        app.backend = backend;
        app.action_focus_idx = 0;
        let mut form = ActionFormComponent::new();
        let mut terminal = ratatui::Terminal::new(TestBackend::new(90, 34))?;
        terminal.draw(|f| form.draw(f, f.area(), &mut app))?;
        let text: String = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|c| c.symbol())
            .collect();
        assert!(!text.contains("Run with sudo"), "text was: {}", text);
        assert!(!text.contains("[sudo optional]"));
        assert!(text.contains("Backend: OneDrive"));
        Ok(())
    }

    #[tokio::test]
    async fn test_privileged_operation_command_quoting() -> Result<()> {
        use crate::core::{BackendOperationKind, FileOperationArgs};
        let dir = tempdir()?;
        let db_dir = tempdir()?;
        let app = App::new(
            dir.path().to_path_buf(),
            db_dir.path().join("test.db"),
            None,
            false,
        )
        .await?;
        let src = PathBuf::from("/tmp/a b");
        let dest = PathBuf::from("/tmp/c'd");
        let mut args = FileOperationArgs {
            recursive: false,
            overwrite: false,
            ..FileOperationArgs::default()
        };
        assert_eq!(
            app.build_privileged_operation_command(
                BackendOperationKind::Copy,
                std::slice::from_ref(&src),
                Some(&dest),
                &args,
            )?,
            "cp -a -n -- '/tmp/a b' '/tmp/c'\\''d'"
        );
        args.overwrite = true;
        assert_eq!(
            app.build_privileged_operation_command(
                BackendOperationKind::Move,
                std::slice::from_ref(&src),
                Some(&dest),
                &args,
            )?,
            "mv -- '/tmp/a b' '/tmp/c'\\''d'"
        );
        args.recursive = true;
        assert_eq!(
            app.build_privileged_operation_command(
                BackendOperationKind::Delete,
                std::slice::from_ref(&src),
                None,
                &args,
            )?,
            "rm -rf -- '/tmp/a b'"
        );
        args.mode = Some(0o640);
        assert_eq!(
            app.build_privileged_operation_command(
                BackendOperationKind::Chmod,
                std::slice::from_ref(&src),
                None,
                &args,
            )?,
            "chmod -R 0640 -- '/tmp/a b'"
        );
        args.owner = Some("root".to_string());
        args.group = Some("wheel".to_string());
        assert_eq!(
            app.build_privileged_operation_command(
                BackendOperationKind::Chown,
                std::slice::from_ref(&src),
                None,
                &args,
            )?,
            "chown -R 'root:wheel' -- '/tmp/a b'"
        );
        assert_eq!(
            app.build_privileged_operation_command(
                BackendOperationKind::Mkdir,
                &[],
                Some(&dest),
                &args,
            )?,
            "mkdir -p -- '/tmp/c'\\''d'"
        );
        Ok(())
    }

    #[tokio::test]
    async fn test_status_bar_narrow_task_count_and_directory_marquee() -> Result<()> {
        use crate::tui::components::status_bar::StatusBarComponent;
        use crate::tui::components::Component;
        use crate::tui::marquee::MarqueePhase;
        use crate::tui::tasks::{TaskEvent, TaskKind, TaskProgress, TaskUpdate};
        use ratatui::backend::TestBackend;

        let dir = tempdir()?;
        let db_dir = tempdir()?;
        let mut app = App::new(
            dir.path().to_path_buf(),
            db_dir.path().join("test.db"),
            None,
            false,
        )
        .await?;
        app.config.ui.marquee_start_delay_ms = 0;
        app.config.ui.marquee_step_interval_ms = 1;
        app.config.ui.marquee_max_cycles = 0;
        app.current_dir = std::path::PathBuf::from(
            "/very/long/directory/path/that/overflows/the/status/bar/space",
        );
        let (id, _) = app.task_manager.add_task(
            TaskKind::BulkAction {
                name: "Convert".into(),
                commands: vec!["magick \"/very/long/a.png\" \"/very/long/a.webp\"".into()],
            },
            "Bulk Action: Convert (1 cmds)".into(),
            app.current_dir.clone(),
        );
        app.task_manager.mark_running(id);
        app.task_manager.apply_event(TaskEvent {
            task_id: id,
            update: TaskUpdate::Progress(TaskProgress {
                phase: "Executing".into(),
                current: 2,
                total: 5,
                message: "Executing: magick \"/very/long/a.png\"".into(),
            }),
        });
        let mut bar = StatusBarComponent::new();
        let mut terminal = ratatui::Terminal::new(TestBackend::new(50, 1))?;
        terminal.draw(|f| bar.draw(f, Rect::new(0, 0, 50, 1), &mut app))?;
        let text1: String = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|c| c.symbol())
            .collect();
        assert!(text1.contains("Tasks: 1"), "text: {}", text1);
        assert!(text1.contains("Dir:"), "text: {}", text1);
        assert!(!text1.contains("magick"), "text: {}", text1);
        assert!(!text1.contains("Bulk"), "text: {}", text1);
        assert_eq!(app.status_dir_marquee.phase(), MarqueePhase::Scrolling);
        let offset_before = app.status_dir_marquee.offset();
        tokio::time::sleep(std::time::Duration::from_millis(8)).await;
        terminal.draw(|f| bar.draw(f, Rect::new(0, 0, 50, 1), &mut app))?;
        assert!(app.status_dir_marquee.offset() > offset_before);
        let text2: String = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|c| c.symbol())
            .collect();
        assert_ne!(text1, text2);
        assert!(text2.contains("Dir:"));
        Ok(())
    }

    #[tokio::test]
    async fn test_explorer_selected_filename_marquee() -> Result<()> {
        use crate::tui::components::explorer::ExplorerComponent;
        use crate::tui::components::Component;
        use ratatui::backend::TestBackend;

        let dir = tempdir()?;
        let db_dir = tempdir()?;
        let long_name = format!("{}.txt", "a".repeat(70));
        let long_path = dir.path().join(&long_name);
        std::fs::write(&long_path, "x")?;
        std::fs::write(dir.path().join("short.txt"), "y")?;
        let mut app = App::new(
            dir.path().to_path_buf(),
            db_dir.path().join("test.db"),
            None,
            false,
        )
        .await?;
        app.config.ui.marquee_start_delay_ms = 0;
        app.config.ui.marquee_step_interval_ms = 1;
        app.config.ui.marquee_max_cycles = 0;
        app.refresh().await?;
        select_path(&mut app, &long_path);
        let mut explorer = ExplorerComponent::new();
        let mut terminal = ratatui::Terminal::new(TestBackend::new(80, 10))?;
        terminal.draw(|f| explorer.draw(f, Rect::new(0, 0, 80, 10), &mut app))?;
        assert!(app.explorer_marquee.is_animating());
        let offset_before = app.explorer_marquee.offset();
        tokio::time::sleep(std::time::Duration::from_millis(8)).await;
        terminal.draw(|f| explorer.draw(f, Rect::new(0, 0, 80, 10), &mut app))?;
        assert!(app.explorer_marquee.offset() > offset_before);
        Ok(())
    }

    #[tokio::test]
    async fn test_task_details_shows_full_commands() -> Result<()> {
        use crate::tui::tasks::{TaskEvent, TaskKind, TaskProgress, TaskUpdate};
        let dir = tempdir()?;
        let db_dir = tempdir()?;
        let mut app = App::new(
            dir.path().to_path_buf(),
            db_dir.path().join("test.db"),
            None,
            false,
        )
        .await?;
        let command = "magick \"/tmp/a b.png\" \"/tmp/a b.webp\"".to_string();
        let (id, _) = app.task_manager.add_task(
            TaskKind::BulkAction {
                name: "Convert".into(),
                commands: vec![command.clone()],
            },
            "Bulk Action: Convert (1 cmds)".into(),
            dir.path().to_path_buf(),
        );
        app.task_manager.mark_running(id);
        app.task_manager.apply_event(TaskEvent {
            task_id: id,
            update: TaskUpdate::Progress(TaskProgress {
                phase: "Executing".into(),
                current: 1,
                total: 1,
                message: format!("Executing: {}", command),
            }),
        });
        app.enter_tasks_view().await;
        app.select_task_row(0);
        let details = app.task_details_text();
        assert!(details.contains("Command     :"), "{}", details);
        assert!(details.contains(&command));
        assert!(details.contains("Commands    : 1"));
        assert!(details.contains("Progress"));
        Ok(())
    }

    #[tokio::test]
    async fn test_tasks_to_search_and_duplicates_return_via_history() -> Result<()> {
        use crate::tui::components::duplicate::DuplicateComponent;
        use crate::tui::components::search::SearchComponent;
        use crate::tui::components::Component;
        use crate::tui::tasks::{TaskEvent, TaskKind, TaskUpdate};

        let dir = tempdir()?;
        let db_dir = tempdir()?;
        let note = dir.path().join("note.txt");
        std::fs::write(&note, "hello")?;
        let mut app = App::new(
            dir.path().to_path_buf(),
            db_dir.path().join("test.db"),
            None,
            false,
        )
        .await?;
        app.refresh().await?;
        let (search_id, _) = app.task_manager.add_task(
            TaskKind::KeywordSearch {
                root: dir.path().to_path_buf(),
                query: "hello".into(),
            },
            "Search hello".into(),
            dir.path().to_path_buf(),
        );
        app.task_manager.mark_running(search_id);
        app.task_manager.apply_event(TaskEvent {
            task_id: search_id,
            update: TaskUpdate::Finished {
                message: "Found 1 matches".into(),
                data: Some(crate::core::TaskData::Search(vec![note.clone()])),
            },
        });
        let (dup_id, _) = app.task_manager.add_task(
            TaskKind::DuplicateSearch {
                root: dir.path().to_path_buf(),
                options: Default::default(),
            },
            "Duplicates".into(),
            dir.path().to_path_buf(),
        );
        app.task_manager.mark_running(dup_id);
        app.task_manager.apply_event(TaskEvent {
            task_id: dup_id,
            update: TaskUpdate::Finished {
                message: "Found 1 groups".into(),
                data: Some(crate::core::TaskData::Duplicates(duplicate_groups(vec![(
                    "hash",
                    vec![note.clone()],
                )]))),
            },
        });
        app.enter_tasks_view().await;
        app.select_task_row(0);
        assert_eq!(app.selected_task_id, Some(dup_id));
        app.open_task_at(0).await;
        assert_eq!(app.view_mode, ViewMode::Duplicates);
        let mut dup = DuplicateComponent::new();
        dup.handle_event(
            &Event::Key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)),
            &mut app,
        )
        .await?;
        assert_eq!(app.view_mode, ViewMode::Tasks);
        assert_eq!(app.selected_task_id, Some(dup_id));

        app.select_task_row(1);
        assert_eq!(app.selected_task_id, Some(search_id));
        app.open_task_at(1).await;
        assert_eq!(app.view_mode, ViewMode::Search);
        assert_eq!(app.search_results, vec![note]);
        // Direct `t` path returns to the same Tasks snapshot without duplicating history.
        app.navigate_to_tasks().await;
        assert_eq!(app.view_mode, ViewMode::Tasks);
        assert_eq!(app.selected_task_id, Some(search_id));
        // Reopen search and return with Esc via SearchComponent.
        app.open_task_at(1).await;
        let mut search = SearchComponent::new();
        search
            .handle_event(
                &Event::Key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)),
                &mut app,
            )
            .await?;
        assert_eq!(app.view_mode, ViewMode::Tasks);
        assert_eq!(app.selected_task_id, Some(search_id));
        Ok(())
    }

    #[tokio::test]
    async fn test_duplicates_enter_jumps_and_back_restores() -> Result<()> {
        use crate::tui::components::duplicate::DuplicateComponent;
        use crate::tui::components::Component;

        let dir = tempdir()?;
        let db_dir = tempdir()?;
        let note = dir.path().join("note.txt");
        std::fs::write(&note, "hello")?;
        let mut app = App::new(
            dir.path().to_path_buf(),
            db_dir.path().join("test.db"),
            None,
            false,
        )
        .await?;
        app.refresh().await?;
        app.duplicates = duplicate_groups(vec![("hash", vec![note.clone(), note.clone()])]);
        app.view_mode = ViewMode::Duplicates;
        app.focus = Focus::DuplicatePaths;
        app.list_state.select(Some(0));
        app.path_list_state.select(Some(0));
        let mut dup = DuplicateComponent::new();
        dup.handle_event(
            &Event::Key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
            &mut app,
        )
        .await?;
        assert_eq!(app.view_mode, ViewMode::Explorer);
        assert_eq!(app.current_dir, dir.path().to_path_buf());
        assert_eq!(
            app.entries
                .get(app.table_state.selected().unwrap())
                .map(|e| e.path.clone()),
            Some(note.clone())
        );
        assert!(app.navigate_back().await);
        assert_eq!(app.view_mode, ViewMode::Duplicates);
        assert_eq!(app.focus, Focus::DuplicatePaths);
        Ok(())
    }

    #[tokio::test]
    async fn test_async_directory_return_and_terminal_origin() -> Result<()> {
        use crate::tui::components::task::TaskComponent;
        use crate::tui::components::Component;
        use crate::tui::events::{BackendEvent, TuiEvent};

        let dir = tempdir()?;
        let db_dir = tempdir()?;
        std::fs::write(dir.path().join("a.txt"), "data")?;
        let mut app = App::new(
            dir.path().to_path_buf(),
            db_dir.path().join("test.db"),
            None,
            false,
        )
        .await?;
        app.refresh().await?;
        let (tx, mut rx) = tokio::sync::mpsc::channel(8);
        app.event_tx = Some(tx);

        // Task History Esc switches to Files immediately and starts async refresh.
        app.enter_tasks_view().await;
        let mut task_ui = TaskComponent::new();
        task_ui
            .handle_event(
                &Event::Key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)),
                &mut app,
            )
            .await?;
        assert_eq!(app.view_mode, ViewMode::Explorer);
        assert!(app.activity.is_some());
        let event = rx.recv().await.expect("directory load event");
        match event {
            TuiEvent::Backend(BackendEvent::DirectoryLoaded {
                request_id,
                path,
                mode,
                result,
                opened,
                select_path,
            }) => {
                assert!(result.is_ok());
                assert!(opened.is_none());
                app.apply_directory_loaded_event(
                    request_id,
                    path,
                    mode,
                    result,
                    opened,
                    select_path,
                )
                .await;
            }
            _ => panic!("unexpected event"),
        }
        assert!(app.activity.is_none());
        assert!(app.entries.iter().any(|e| e.path.ends_with("a.txt")));

        // Terminal attach from Tasks is immediate and returns to Tasks on detach.
        app.config.editor_command = Some("sh -c 'sleep 5' sh".to_string());
        app.open_in_editor()?;
        let task_id = app.task_manager.tasks().last().unwrap().id;
        app.enter_tasks_view().await;
        app.select_task_row(0);
        app.open_task_at(0).await;
        assert_eq!(app.focus, Focus::Terminal);
        assert!(app.active_terminal.is_some());
        assert!(app.activity.is_some());
        app.detach_terminal_with_notice();
        assert_eq!(app.view_mode, ViewMode::Tasks);
        assert_eq!(app.selected_task_id, Some(task_id));
        assert!(app.active_terminal.is_none());
        let notification = app.notifications.current().expect("detach info");
        assert_eq!(
            notification.level,
            crate::tui::notifications::NotificationLevel::Info
        );
        assert!(notification.message.contains("Detached"));
        // Detaching explicitly must not emit the background interactive warning.
        app.poll_terminal_tasks().await;
        let notification = app.notifications.current().expect("still info");
        assert_eq!(
            notification.level,
            crate::tui::notifications::NotificationLevel::Info
        );
        app.cancel_task_by_id(task_id);
        Ok(())
    }

    async fn recv_directory_loaded(
        rx: &mut tokio::sync::mpsc::Receiver<crate::tui::events::TuiEvent>,
    ) -> Result<(
        u64,
        PathBuf,
        crate::tui::app::DirectoryLoadMode,
        std::result::Result<Vec<crate::core::FileMetadata>, String>,
        Option<crate::tui::events::OpenedBackend>,
        Option<PathBuf>,
    )> {
        use crate::tui::events::{BackendEvent, TuiEvent};
        loop {
            let event = tokio::time::timeout(Duration::from_secs(5), rx.recv())
                .await
                .map_err(|_| anyhow::anyhow!("timed out waiting for directory event"))?
                .ok_or_else(|| anyhow::anyhow!("directory event channel closed"))?;
            match event {
                TuiEvent::Backend(BackendEvent::DirectoryLoaded {
                    request_id,
                    path,
                    mode,
                    result,
                    opened,
                    select_path,
                }) => return Ok((request_id, path, mode, result, opened, select_path)),
                _ => continue,
            }
        }
    }

    #[tokio::test]
    async fn test_popup_close_buttons_and_choice_popups() -> Result<()> {
        use crate::core::config::ActionConfig;
        use crate::tui::components::action_form::ActionFormComponent;
        use crate::tui::components::action_menu::ActionMenuComponent;
        use crate::tui::components::file_info::FileInfoComponent;
        use crate::tui::components::guide_overlay::GuideOverlayComponent;
        use crate::tui::components::input_box::InputBoxComponent;
        use crate::tui::components::quit_confirm::QuitConfirmComponent;
        use crate::tui::components::Component;
        use crate::tui::ui::rect_contains;
        use ratatui::backend::TestBackend;

        let dir = tempdir()?;
        let db_dir = tempdir()?;
        let file = dir.path().join("note.txt");
        std::fs::write(&file, "hello")?;
        let mut app = App::new(
            dir.path().to_path_buf(),
            db_dir.path().join("test.db"),
            None,
            false,
        )
        .await?;
        app.refresh().await?;
        let mut terminal = ratatui::Terminal::new(TestBackend::new(100, 30))?;

        // Guide: outside click is consumed, [x] closes.
        app.show_guide_overlay = true;
        let mut guide = GuideOverlayComponent::new();
        terminal.draw(|f| guide.draw(f, f.area(), &mut app))?;
        let close = guide.close_rect().expect("guide close button");
        guide
            .handle_event(&Event::Mouse(mouse_left_down(0, 0)), &mut app)
            .await?;
        assert!(app.show_guide_overlay);
        guide
            .handle_event(
                &Event::Mouse(mouse_left_down(close.x + 1, close.y)),
                &mut app,
            )
            .await?;
        assert!(!app.show_guide_overlay);

        // FileInfo: [x] closes while outside click remains a consumed no-op.
        app.open_file_info_for_path(file.clone());
        let mut info = FileInfoComponent::new();
        terminal.draw(|f| info.draw(f, f.area(), &mut app))?;
        let close = info.close_rect().expect("file info close button");
        info.handle_event(&Event::Mouse(mouse_left_down(0, 0)), &mut app)
            .await?;
        assert!(app.file_info.is_some());
        info.handle_event(
            &Event::Mouse(mouse_left_down(close.x + 1, close.y)),
            &mut app,
        )
        .await?;
        assert!(app.file_info.is_none());

        // InputBox Search: [x] closes without running search and clears input.
        app.input_mode = InputMode::Search;
        app.input_value = "abc".to_string();
        let mut input = InputBoxComponent::new();
        terminal.draw(|f| input.draw(f, f.area(), &mut app))?;
        let close = input.close_rect().expect("input close button");
        input
            .handle_event(&Event::Mouse(mouse_left_down(0, 0)), &mut app)
            .await?;
        assert_eq!(app.input_mode, InputMode::Search);
        assert_eq!(app.input_value, "abc");
        input
            .handle_event(
                &Event::Mouse(mouse_left_down(close.x + 1, close.y)),
                &mut app,
            )
            .await?;
        assert_eq!(app.input_mode, InputMode::Normal);
        assert!(app.input_value.is_empty());

        // Filter: cancel restores the filter value present when editing began.
        app.set_name_filter("alpha".to_string());
        app.filter_original = Some("alpha".to_string());
        app.input_mode = InputMode::Filter;
        app.input_value = "alpha".to_string();
        input
            .handle_event(
                &Event::Key(KeyEvent::new(KeyCode::Char('x'), KeyModifiers::NONE)),
                &mut app,
            )
            .await?;
        assert_eq!(app.name_filter, "alphax");
        terminal.draw(|f| input.draw(f, f.area(), &mut app))?;
        let close = input.close_rect().expect("filter close button");
        input
            .handle_event(
                &Event::Mouse(mouse_left_down(close.x + 1, close.y)),
                &mut app,
            )
            .await?;
        assert_eq!(app.input_mode, InputMode::Normal);
        assert_eq!(app.name_filter, "alpha");
        assert!(app.input_value.is_empty());
        assert!(app.filter_original.is_none());
        app.clear_name_filter();
        app.refresh().await?;

        // ActionMenu: [x] closes; outside click is consumed and keeps it open.
        app.action_menu_open = true;
        app.action_menu_state.select(Some(0));
        app.menu_position = Some((0, 0));
        let mut menu = ActionMenuComponent::new();
        terminal.draw(|f| menu.draw(f, f.area(), &mut app))?;
        let close = menu.close_rect().expect("menu close button");
        menu.handle_event(&Event::Mouse(mouse_left_down(99, 29)), &mut app)
            .await?;
        assert!(app.action_menu_open);
        menu.handle_event(
            &Event::Mouse(mouse_left_down(close.x + 1, close.y)),
            &mut app,
        )
        .await?;
        assert!(!app.action_menu_open);

        // ActionForm has no [x]; outside click does not close, Cancel does.
        app.pending_action = Some(ActionConfig {
            name: "Noop".to_string(),
            command: "true".to_string(),
            shortcut: None,
            confirm: false,
            bulk: false,
            separator: " ".to_string(),
            elevation: crate::core::config::ElevationMode::None,
            interactive: false,
            operation: None,
            overwrite: false,
            recursive: false,
            backends: Vec::new(),
        });
        app.action_placeholders.clear();
        app.action_inputs.clear();
        app.action_focus_idx = 0;
        app.action_elevated_now = false;
        app.input_mode = InputMode::Action;
        let mut form = ActionFormComponent::new();
        let mut form_terminal = ratatui::Terminal::new(TestBackend::new(80, 20))?;
        form_terminal.draw(|f| form.draw(f, f.area(), &mut app))?;
        let text: String = form_terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|c| c.symbol())
            .collect();
        assert!(!text.contains("[x]"));
        form.handle_event(&Event::Mouse(mouse_left_down(0, 0)), &mut app)
            .await?;
        assert_eq!(app.input_mode, InputMode::Action);
        let cancel = form.cancel_rect().expect("cancel button");
        form.handle_event(
            &Event::Mouse(mouse_left_down(cancel.x + cancel.width / 2, cancel.y)),
            &mut app,
        )
        .await?;
        assert_eq!(app.input_mode, InputMode::Normal);
        assert!(app.pending_action.is_none());

        // QuitConfirm has no [x]; outside click keeps it open, No closes.
        app.waiting_to_quit = true;
        let mut quit = QuitConfirmComponent::new();
        form_terminal.draw(|f| quit.draw(f, f.area(), &mut app))?;
        let text: String = form_terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|c| c.symbol())
            .collect();
        assert!(!text.contains("[x]"));
        quit.handle_event(&Event::Mouse(mouse_left_down(0, 0)), &mut app)
            .await?;
        assert!(app.waiting_to_quit);
        let no = quit.no_rect().expect("no button");
        quit.handle_event(
            &Event::Mouse(mouse_left_down(no.x + no.width / 2, no.y)),
            &mut app,
        )
        .await?;
        assert!(!app.waiting_to_quit);

        // Narrow Guide keeps the close target inside the popup.
        app.show_guide_overlay = true;
        let mut guide = GuideOverlayComponent::new();
        let mut narrow = ratatui::Terminal::new(TestBackend::new(20, 5))?;
        narrow.draw(|f| guide.draw(f, f.area(), &mut app))?;
        let area = guide.last_area().expect("narrow guide area");
        if let Some(close) = guide.close_rect() {
            assert!(rect_contains(area, close.x, close.y));
            assert!(close.right() <= area.right());
            assert!(close.bottom() <= area.bottom());
        }
        Ok(())
    }

    #[tokio::test]
    async fn test_current_directory_edit_opens_shell_and_guards() -> Result<()> {
        use crate::tui::components::action_menu::{ActionMenuComponent, ContextMenuAction};
        use crate::tui::preview_service::PreviewImage;
        use crate::tui::tasks::TaskKind;

        let dir = tempdir()?;
        let db_dir = tempdir()?;
        let sub = dir.path().join("subdir");
        std::fs::create_dir_all(&sub)?;
        std::fs::write(dir.path().join("note.txt"), "hello")?;
        let mut app = App::new(
            dir.path().to_path_buf(),
            db_dir.path().join("test.db"),
            None,
            false,
        )
        .await?;
        app.refresh().await?;
        let dot_idx = app
            .entries
            .iter()
            .position(|entry| entry.path == dir.path())
            .expect("current directory entry");
        app.table_state.select(Some(dot_idx));

        let items = ActionMenuComponent::build_items(&app);
        let edit = items
            .iter()
            .find(|item| item.action == ContextMenuAction::Edit)
            .expect("edit item");
        assert_eq!(edit.label, "Shell");
        assert!(edit.enabled, "reason: {:?}", edit.disabled_reason);
        assert!(edit.disabled_reason.is_none());

        // The shell shortcut is allowed even if an image preview state is active.
        app.original_image = Some(PreviewImage::new(image::DynamicImage::ImageRgba8(
            image::RgbaImage::new(2, 2),
        )));
        assert!(app.is_image_preview_active());
        app.open_in_editor()?;
        assert!(app
            .terminals
            .contains_key(&test_terminal_key(&app, dir.path())));
        let task = app.task_manager.tasks().last().expect("terminal task");
        assert!(matches!(&task.kind, TaskKind::Terminal { path, .. } if path == dir.path()));
        assert!(
            task.description.starts_with("Shell:"),
            "{}",
            task.description
        );
        let first_id = task.id;
        let count = app.task_manager.tasks().len();
        app.open_in_editor()?;
        assert_eq!(app.task_manager.tasks().len(), count);
        assert_eq!(
            app.active_terminal.as_ref().map(|key| key.path.as_path()),
            Some(dir.path())
        );
        app.cancel_task_by_id(first_id);
        app.original_image = None;

        // Preview `e` path uses the same current-directory shell branch.
        app.focus = Focus::Preview;
        app.open_in_editor_for_path(dir.path())?;
        let task_id = app.task_manager.tasks().last().unwrap().id;
        assert!(app
            .terminals
            .contains_key(&test_terminal_key(&app, dir.path())));
        assert!(app
            .task_manager
            .tasks()
            .last()
            .unwrap()
            .description
            .starts_with("Shell:"));
        app.cancel_task_by_id(task_id);

        // Preview double-click on `.` opens the shell.
        app.focus = Focus::Preview;
        app.preview_last_click = None;
        app.preview_area = Rect::new(40, 0, 60, 20);
        app.ui_layout.preview = Some(app.preview_area);
        let click = mouse_left_down(50, 4);
        let before = app.task_manager.tasks().len();
        app.handle_mouse_event(click).await?;
        assert_eq!(app.task_manager.tasks().len(), before);
        app.handle_mouse_event(click).await?;
        assert_eq!(app.task_manager.tasks().len(), before + 1);
        let task_id = app.task_manager.tasks().last().unwrap().id;
        assert!(app
            .task_manager
            .tasks()
            .last()
            .unwrap()
            .description
            .starts_with("Shell:"));
        app.cancel_task_by_id(task_id);

        // `..` and normal directories remain non-editable.
        if let Some(parent) = dir.path().parent() {
            if let Some(idx) = app.entries.iter().position(|entry| entry.path == parent) {
                app.table_state.select(Some(idx));
                let items = ActionMenuComponent::build_items(&app);
                let edit = items
                    .iter()
                    .find(|item| item.action == ContextMenuAction::Edit)
                    .unwrap();
                assert!(!edit.enabled);
                assert_eq!(
                    edit.disabled_reason.as_deref(),
                    Some("Directory cannot be edited")
                );
            }
        }
        app.refresh().await?;
        let sub_idx = app
            .entries
            .iter()
            .position(|entry| entry.path == sub)
            .expect("subdir entry");
        app.table_state.select(Some(sub_idx));
        let items = ActionMenuComponent::build_items(&app);
        let edit = items
            .iter()
            .find(|item| item.action == ContextMenuAction::Edit)
            .unwrap();
        assert!(!edit.enabled);
        assert_eq!(
            edit.disabled_reason.as_deref(),
            Some("Directory cannot be edited")
        );

        // Virtual backends do not offer the current-directory shell.
        use crate::core::onedrive::{auth, OneDriveBackend, TokenData};
        let token = TokenData {
            access_token: "token".to_string(),
            refresh_token: None,
            expiry: Some(chrono::Utc::now() + chrono::Duration::hours(1)),
        };
        app.backend = Arc::new(OneDriveBackend::new(
            token,
            auth::create_client("id", "common", None).unwrap(),
            None,
        ));
        app.table_state.select(Some(dot_idx));
        let items = ActionMenuComponent::build_items(&app);
        let edit = items
            .iter()
            .find(|item| item.action == ContextMenuAction::Edit)
            .unwrap();
        assert_eq!(edit.label, "Shell");
        assert!(!edit.enabled);
        assert!(edit
            .disabled_reason
            .as_deref()
            .unwrap_or("")
            .contains("Shell is not available on OneDrive"));
        let count = app.task_manager.tasks().len();
        app.open_in_editor()?;
        assert_eq!(app.task_manager.tasks().len(), count);
        assert!(app
            .notifications
            .current_message()
            .unwrap_or("")
            .contains("Shell is not available on OneDrive"));
        Ok(())
    }

    #[tokio::test]
    async fn test_modal_loading_popup_cancel_apply_and_failure() -> Result<()> {
        use crate::tui::components::loading_popup::LoadingPopupComponent;
        use crate::tui::components::Component;
        use crate::tui::ui::{popup_bounds, rect_contains};
        use ratatui::backend::TestBackend;

        let dir = tempdir()?;
        let db_dir = tempdir()?;
        let sub = dir.path().join("sub");
        std::fs::create_dir_all(&sub)?;
        std::fs::write(sub.join("inside.txt"), "data")?;
        let mut app = App::new(
            dir.path().to_path_buf(),
            db_dir.path().join("test.db"),
            None,
            false,
        )
        .await?;
        app.refresh().await?;
        let (tx, mut rx) = tokio::sync::mpsc::channel(16);
        app.event_tx = Some(tx);

        let sub_idx = app
            .entries
            .iter()
            .position(|entry| entry.path == sub)
            .expect("subdir entry");
        app.table_state.select(Some(sub_idx));
        app.activate_selected_entry().await?;
        assert!(app.loading_popup_visible());
        assert!(app.pending_directory_load.is_some());
        assert_eq!(app.current_dir, dir.path().to_path_buf());
        assert_eq!(active_input_layer(&app), InputLayer::DirectoryLoading);

        let mut popup = LoadingPopupComponent::new();
        let mut terminal = ratatui::Terminal::new(TestBackend::new(80, 20))?;
        terminal.draw(|f| popup.draw(f, f.area(), &mut app))?;
        let text: String = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|c| c.symbol())
            .collect();
        assert!(text.contains("Loading"));
        let area = popup.last_area().expect("loading popup area");
        let bounds = popup_bounds(Rect::new(0, 0, 80, 20));
        assert!(rect_contains(bounds, area.x, area.y));
        let cancel = popup.cancel_rect().expect("cancel button");
        assert!(rect_contains(area, cancel.x, cancel.y));

        // Other keys are consumed and do not dismiss the modal.
        popup
            .handle_event(
                &Event::Key(KeyEvent::new(KeyCode::Char('x'), KeyModifiers::NONE)),
                &mut app,
            )
            .await?;
        assert!(app.loading_popup_visible());

        // Immediate return on cancel keeps the previous directory.
        popup
            .handle_event(
                &Event::Mouse(mouse_left_down(cancel.x + cancel.width / 2, cancel.y)),
                &mut app,
            )
            .await?;
        assert!(!app.loading_popup_visible());
        assert!(app.activity.is_none());
        assert_eq!(app.current_dir, dir.path().to_path_buf());

        // A subsequent load applies the result on success.
        app.table_state.select(Some(sub_idx));
        app.activate_selected_entry().await?;
        let (request_id, path, mode, result, opened, select_path) =
            recv_directory_loaded(&mut rx).await?;
        assert!(result.is_ok());
        app.apply_directory_loaded_event(request_id, path, mode, result, opened, select_path)
            .await;
        assert_eq!(app.current_dir, sub);
        assert!(app
            .entries
            .iter()
            .any(|entry| entry.path.ends_with("inside.txt")));
        assert!(!app.loading_popup_visible());

        // Go to parent uses the modal too; Esc cancels and preserves the dir.
        app.go_to_parent().await?;
        assert!(app.loading_popup_visible());
        assert_eq!(app.current_dir, sub);
        terminal.draw(|f| popup.draw(f, f.area(), &mut app))?;
        popup
            .handle_event(
                &Event::Key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)),
                &mut app,
            )
            .await?;
        assert!(!app.loading_popup_visible());
        assert_eq!(app.current_dir, sub);

        // Local path validation fails synchronously so the path popup can show
        // the error inline and keep the current directory unchanged.
        let before = app.current_dir.clone();
        let error = app
            .navigate_to("/definitely/not/a/real/tmado/path")
            .await
            .unwrap_err();
        assert!(error.to_string().contains("Path not found"));
        assert!(!app.loading_popup_visible());
        assert_eq!(app.current_dir, before);

        // The popup stays clamped on narrow terminals.
        let sub_idx = app
            .entries
            .iter()
            .position(|entry| entry.path == sub)
            .expect("subdir entry");
        app.table_state.select(Some(sub_idx));
        app.activate_selected_entry().await?;
        let mut narrow = ratatui::Terminal::new(TestBackend::new(20, 5))?;
        narrow.draw(|f| popup.draw(f, f.area(), &mut app))?;
        let bounds = popup_bounds(Rect::new(0, 0, 20, 5));
        let area = popup.last_area().expect("narrow loading popup");
        assert!(rect_contains(bounds, area.x, area.y));
        if let Some(cancel) = popup.cancel_rect() {
            assert!(rect_contains(area, cancel.x, cancel.y));
            assert!(cancel.right() <= area.right());
            assert!(cancel.bottom() <= area.bottom());
        }
        app.cancel_activity();
        Ok(())
    }

    #[tokio::test]
    async fn test_path_input_editing_completion_history_and_file_jump() -> Result<()> {
        use crate::tui::components::input_box::InputBoxComponent;
        use crate::tui::components::Component;
        let dir = tempdir()?;
        let db_dir = tempdir()?;
        std::fs::create_dir_all(dir.path().join("alpha"))?;
        std::fs::write(dir.path().join("alpha.txt"), "hello")?;
        std::fs::write(dir.path().join("note.txt"), "note")?;
        let mut app = App::new(
            dir.path().to_path_buf(),
            db_dir.path().join("test.db"),
            None,
            false,
        )
        .await?;
        app.refresh().await?;

        app.start_path_input();
        assert_eq!(app.input_mode, InputMode::Path);
        assert_eq!(app.input_value, app.current_path_for_input());
        assert_eq!(app.path_cursor, app.input_value.len());

        let mut input = InputBoxComponent::new();
        // Ctrl+U clears to show session recent paths.
        input
            .handle_event(
                &Event::Key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL)),
                &mut app,
            )
            .await?;
        assert!(app.input_value.is_empty());
        assert!(app
            .path_suggestions
            .iter()
            .any(|suggestion| suggestion.value == app.current_path_for_input()));

        // Relative completion resolves against the current directory, not CWD.
        for ch in ['a', 'l'] {
            input
                .handle_event(
                    &Event::Key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE)),
                    &mut app,
                )
                .await?;
        }
        let values: Vec<&str> = app
            .path_suggestions
            .iter()
            .map(|suggestion| suggestion.value.as_str())
            .collect();
        assert_eq!(values, vec!["alpha/", "alpha.txt"]);
        input
            .handle_event(
                &Event::Key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE)),
                &mut app,
            )
            .await?;
        assert_eq!(app.path_suggestion_index, Some(0));
        input
            .handle_event(
                &Event::Key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE)),
                &mut app,
            )
            .await?;
        assert_eq!(app.path_suggestion_index, Some(1));
        input
            .handle_event(
                &Event::Key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE)),
                &mut app,
            )
            .await?;
        assert_eq!(app.input_value, "alpha.txt");
        assert_eq!(app.path_cursor, app.input_value.len());

        // Cursor editing in the middle of the input.
        app.input_value = "ab".to_string();
        app.path_cursor = 0;
        app.path_input_changed();
        input
            .handle_event(
                &Event::Key(KeyEvent::new(KeyCode::End, KeyModifiers::NONE)),
                &mut app,
            )
            .await?;
        input
            .handle_event(
                &Event::Key(KeyEvent::new(KeyCode::Left, KeyModifiers::NONE)),
                &mut app,
            )
            .await?;
        input
            .handle_event(
                &Event::Key(KeyEvent::new(KeyCode::Char('X'), KeyModifiers::NONE)),
                &mut app,
            )
            .await?;
        assert_eq!(app.input_value, "aXb");
        assert_eq!(app.path_cursor, 2);
        input
            .handle_event(
                &Event::Key(KeyEvent::new(KeyCode::Delete, KeyModifiers::NONE)),
                &mut app,
            )
            .await?;
        assert_eq!(app.input_value, "aX");

        // Pasting strips line breaks and inserts at the cursor.
        input
            .handle_event(&Event::Paste("c\n".to_string()), &mut app)
            .await?;
        assert_eq!(app.input_value, "aXc");

        // Enter on a file selects the file in its parent directory.
        let file = dir.path().join("alpha.txt");
        let canonical_file = std::fs::canonicalize(&file)?;
        app.input_value = file.to_string_lossy().to_string();
        app.path_cursor = app.input_value.len();
        app.path_input_changed();
        input
            .handle_event(
                &Event::Key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
                &mut app,
            )
            .await?;
        assert_eq!(app.input_mode, InputMode::Normal);
        assert_eq!(
            app.current_preview_path().as_deref(),
            Some(canonical_file.as_path())
        );

        // Invalid path keeps the popup open with an inline error.
        app.start_path_input();
        app.input_value = "/definitely/not/a/real/tmado/path".to_string();
        app.path_cursor = app.input_value.len();
        app.path_input_changed();
        input
            .handle_event(
                &Event::Key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
                &mut app,
            )
            .await?;
        assert_eq!(app.input_mode, InputMode::Path);
        assert!(app
            .path_error
            .as_deref()
            .unwrap_or("")
            .contains("Path not found"));
        assert_eq!(app.input_value, "/definitely/not/a/real/tmado/path");

        // Esc closes and clears the path input.
        input
            .handle_event(
                &Event::Key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)),
                &mut app,
            )
            .await?;
        assert_eq!(app.input_mode, InputMode::Normal);
        assert!(app.input_value.is_empty());
        assert!(app.path_error.is_none());
        Ok(())
    }

    #[tokio::test]
    async fn test_path_suggestions_async_event_and_status_dir_click() -> Result<()> {
        use crate::core::StorageBackend;
        use crate::tui::components::input_box::InputBoxComponent;
        use crate::tui::components::status_bar::{StatusBarAction, StatusBarComponent};
        use crate::tui::components::Component;
        use ratatui::backend::TestBackend;

        let dir = tempdir()?;
        let db_dir = tempdir()?;
        std::fs::create_dir_all(dir.path().join("alpha"))?;
        std::fs::write(dir.path().join("alpha.txt"), "hello")?;
        let mut app = App::new(
            dir.path().to_path_buf(),
            db_dir.path().join("test.db"),
            None,
            false,
        )
        .await?;
        app.picker = Some(ratatui_image::picker::Picker::halfblocks());
        app.refresh().await?;

        // Status bar Dir segment is clickable and opens the path input.
        let mut bar = StatusBarComponent::new();
        let mut terminal = ratatui::Terminal::new(TestBackend::new(120, 20))?;
        terminal.draw(|f| bar.draw(f, Rect::new(0, 19, 120, 1), &mut app))?;
        let dir_rect = app.ui_layout.status_dir_rect.expect("dir rect");
        assert_eq!(
            StatusBarComponent::handle_mouse(&app, &mouse_left_down(dir_rect.x + 1, dir_rect.y)),
            StatusBarAction::OpenPathInput
        );

        // Async path suggestion event applies candidates and supports mouse click.
        let (tx, mut rx) = tokio::sync::mpsc::channel(10);
        app.event_tx = Some(tx);
        app.start_path_input();
        app.input_value = "al".to_string();
        app.path_cursor = 2;
        app.path_input_changed();
        let event = tokio::time::timeout(Duration::from_secs(2), rx.recv())
            .await?
            .expect("path suggestion event");
        match event {
            TuiEvent::Backend(BackendEvent::PathSuggestions { request_id, result }) => {
                let suggestions = result.expect("suggestions");
                assert_eq!(suggestions.len(), 2);
                app.apply_path_suggestions_event(request_id, Ok(suggestions));
            }
            _ => anyhow::bail!("unexpected event"),
        }
        let mut input = InputBoxComponent::new();
        terminal.draw(|f| input.draw(f, f.area(), &mut app))?;
        let row = input.suggestion_rect(1).expect("second suggestion row");
        input
            .handle_event(&Event::Mouse(mouse_left_down(row.x + 1, row.y)), &mut app)
            .await?;
        assert_eq!(app.input_mode, InputMode::Normal);
        let event = tokio::time::timeout(Duration::from_secs(2), rx.recv())
            .await?
            .expect("directory load event");
        match event {
            TuiEvent::Backend(BackendEvent::DirectoryLoaded {
                request_id,
                path,
                mode,
                result,
                opened,
                select_path,
            }) => {
                let entries = result.expect("directory entries");
                assert!(select_path.is_some());
                app.apply_directory_loaded_event(
                    request_id,
                    path,
                    mode,
                    Ok(entries),
                    opened,
                    select_path,
                )
                .await;
            }
            _ => anyhow::bail!("unexpected event"),
        }
        let file = std::fs::canonicalize(dir.path().join("alpha.txt"))?;
        assert_eq!(app.current_preview_path().as_deref(), Some(file.as_path()));

        // A backend file jump resolves to the parent directory and selects the file.
        let backend: Arc<dyn StorageBackend> = Arc::new(crate::core::local::LocalBackend);
        let (parent, select) = App::resolve_backend_jump_target(&backend, file.clone()).await;
        assert_eq!(parent, file.parent().unwrap());
        assert_eq!(select, Some(file));
        Ok(())
    }

    async fn drain_external_preview(
        app: &mut App,
        rx: &mut tokio::sync::mpsc::Receiver<TuiEvent>,
    ) -> Result<()> {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            if app.preview_loading.is_none() && app.external_preview_state.is_none() {
                return Ok(());
            }
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                anyhow::bail!("timed out waiting for external preview");
            }
            match tokio::time::timeout(remaining, rx.recv()).await {
                Ok(Some(TuiEvent::Backend(event))) => {
                    dispatch_preview_event(app, event).await;
                }
                Ok(Some(_)) => {}
                Ok(None) => anyhow::bail!("preview channel closed"),
                Err(_) => anyhow::bail!("timed out waiting for external preview event"),
            }
        }
    }

    fn rendered_text(terminal: &ratatui::Terminal<ratatui::backend::TestBackend>) -> String {
        terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|cell| cell.symbol())
            .collect()
    }

    #[tokio::test]
    async fn test_external_preview_project_prompt_badge_and_session_approval() -> Result<()> {
        use crate::core::previewer::PreviewerRegistry;
        use crate::core::ssh::SshCliOptions;
        use crate::tui::components::preview::PreviewComponent;
        use crate::tui::components::Component;
        use ratatui::backend::TestBackend;

        let dir = tempdir()?;
        let db_dir = tempdir()?;
        let file = dir.path().join("doc.pdf");
        std::fs::write(&file, "raw pdf bytes")?;
        let file = std::fs::canonicalize(&file)?;
        let user_config = db_dir.path().join("user.toml");
        let project_config = dir.path().join("tmado.toml");
        std::fs::write(
            &user_config,
            r#"
[preview.external]
allow_project_previewers = true
auto_load = "none"

[[previewers]]
name = "userpdf"
match = ["*.pdf"]
command = "printf 'user'"
output = "text"
syntax = "none"
"#,
        )?;
        std::fs::write(
            &project_config,
            r#"
[preview.external]
allow_project_previewers = false

[[previewers]]
name = "pdf"
match = ["*.pdf"]
command = "printf 'project pdf'"
output = "text"
text_format = "plain"
syntax = "none"
"#,
        )?;
        let registry =
            PreviewerRegistry::load_from_paths(Some(&user_config), Some(&project_config));
        let mut app = App::new_with_options(
            dir.path().to_path_buf(),
            Some(db_dir.path().join("test.db")),
            Some(user_config.clone()),
            false,
            SshCliOptions::default(),
        )
        .await?;
        app.picker = Some(ratatui_image::picker::Picker::halfblocks());
        app.previewer_registry = registry;
        let (tx, mut rx) = tokio::sync::mpsc::channel(50);
        app.event_tx = Some(tx);
        app.refresh().await?;
        select_path(&mut app, &file);
        app.refresh().await?;

        assert!(matches!(
            app.external_preview_state,
            Some(crate::tui::app::ExternalPreviewPaneState::Placeholder)
        ));
        assert!(app.matched_previewer.is_some());
        assert!(app.project_preview_badge);
        assert!(app.preview_title().contains("[Project]"));
        assert!(app.config.preview.external.allow_project_previewers);
        assert_eq!(
            app.config.preview.external.auto_load,
            crate::core::previewer::AutoLoadMode::None
        );

        let mut preview = PreviewComponent::new();
        let mut terminal = ratatui::Terminal::new(TestBackend::new(100, 30))?;
        terminal.draw(|f| preview.draw(f, f.area(), &mut app))?;
        let text = rendered_text(&terminal);
        assert!(text.contains("Source : "));
        assert!(text.contains("(project-local)"));
        assert!(text.contains("Match  : *.pdf"));
        assert!(text.contains("[Notice]"));
        assert!(text.contains("[Project]"));

        app.focus = Focus::Preview;
        app.update_preview().await?;
        let selected_yes = match app.external_preview_state {
            Some(crate::tui::app::ExternalPreviewPaneState::Prompt { selected_yes }) => {
                selected_yes
            }
            _ => anyhow::bail!("expected project-local approval prompt"),
        };
        assert!(!selected_yes);
        terminal.draw(|f| preview.draw(f, f.area(), &mut app))?;
        let text = rendered_text(&terminal);
        assert!(text.contains("Source : "));
        assert!(text.contains("(project-local)"));
        assert!(text.contains("Match  : *.pdf"));
        assert!(text.contains("[ Yes ]"));
        assert!(text.contains("[ No ]"));

        // Narrow title drops the badge, so the status bar must show it.
        let mut narrow_terminal = ratatui::Terminal::new(TestBackend::new(80, 20))?;
        let mut status_bar = crate::tui::components::status_bar::StatusBarComponent::new();
        app.preview_area = Rect::new(0, 0, 10, 10);
        narrow_terminal.draw(|f| {
            use crate::tui::components::Component;
            status_bar.draw(f, Rect::new(0, 19, 80, 1), &mut app);
        })?;
        assert!(rendered_text(&narrow_terminal).contains("[Project]"));
        app.preview_area = Rect::new(0, 0, 50, 20);

        preview
            .handle_event(
                &Event::Key(KeyEvent::new(KeyCode::Right, KeyModifiers::NONE)),
                &mut app,
            )
            .await?;
        assert!(matches!(
            app.external_preview_state,
            Some(crate::tui::app::ExternalPreviewPaneState::Prompt { selected_yes: true })
        ));
        preview
            .handle_event(
                &Event::Key(KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE)),
                &mut app,
            )
            .await?;
        let fingerprint = app.matched_previewer.as_ref().unwrap().rule.fingerprint;
        assert!(app.previewer_approvals.contains(&fingerprint));
        drain_external_preview(&mut app, &mut rx).await?;
        assert_eq!(app.preview_content, "project pdf");
        assert!(app.project_preview_badge);

        // Same fingerprint is approved for the session: no prompt again.
        app.update_preview().await?;
        assert!(!matches!(
            app.external_preview_state,
            Some(crate::tui::app::ExternalPreviewPaneState::Prompt { .. })
        ));
        drain_external_preview(&mut app, &mut rx).await?;
        assert_eq!(app.preview_content, "project pdf");
        Ok(())
    }

    #[tokio::test]
    async fn test_external_preview_trusted_placeholder_focus_run_and_decline_fallback() -> Result<()>
    {
        use crate::core::previewer::PreviewerRegistry;
        use crate::core::ssh::SshCliOptions;
        use crate::tui::components::preview::PreviewComponent;
        use crate::tui::components::Component;
        use ratatui::backend::TestBackend;

        let dir = tempdir()?;
        let db_dir = tempdir()?;
        let file = dir.path().join("note.foo");
        std::fs::write(&file, "original text")?;
        let file = std::fs::canonicalize(&file)?;
        let user_config = db_dir.path().join("user.toml");
        let project_config = dir.path().join("project.toml");
        std::fs::write(
            &user_config,
            r#"
[preview.external]
auto_load = "none"

[[previewers]]
name = "foo"
match = ["*.foo"]
command = "printf 'plugin text'"
output = "text"
text_format = "plain"
syntax = "none"
"#,
        )?;
        std::fs::write(&project_config, "")?;
        let registry =
            PreviewerRegistry::load_from_paths(Some(&user_config), Some(&project_config));
        let mut app = App::new_with_options(
            dir.path().to_path_buf(),
            Some(db_dir.path().join("test.db")),
            Some(user_config),
            false,
            SshCliOptions::default(),
        )
        .await?;
        app.picker = Some(ratatui_image::picker::Picker::halfblocks());
        app.previewer_registry = registry;
        let (tx, mut rx) = tokio::sync::mpsc::channel(50);
        app.event_tx = Some(tx);
        app.refresh().await?;
        select_path(&mut app, &file);
        app.refresh().await?;
        assert!(matches!(
            app.external_preview_state,
            Some(crate::tui::app::ExternalPreviewPaneState::Placeholder)
        ));
        assert!(!app.project_preview_badge);
        assert!(!app.preview_title().contains("[Project]"));

        app.focus = Focus::Preview;
        app.activate_external_preview_on_focus();
        assert!(app.preview_loading.is_some());
        drain_external_preview(&mut app, &mut rx).await?;
        assert_eq!(app.preview_content, "plugin text");
        assert!(!app.project_preview_badge);

        // Project-local previewer prompted and declined falls back to built-in.
        let project_config = dir.path().join("project2.toml");
        std::fs::write(
            &project_config,
            r#"
[[previewers]]
name = "project-foo"
match = ["*.foo"]
command = "printf 'should not run'"
output = "text"
syntax = "none"
"#,
        )?;
        let allow_config = db_dir.path().join("allow.toml");
        std::fs::write(
            &allow_config,
            r#"
[preview.external]
allow_project_previewers = true
auto_load = "none"
"#,
        )?;
        app.previewer_registry =
            PreviewerRegistry::load_from_paths(Some(&allow_config), Some(&project_config));
        app.config.preview.external.allow_project_previewers = true;
        app.focus = Focus::Preview;
        app.update_preview().await?;
        assert!(matches!(
            app.external_preview_state,
            Some(crate::tui::app::ExternalPreviewPaneState::Prompt {
                selected_yes: false
            })
        ));
        let mut preview = PreviewComponent::new();
        let mut terminal = ratatui::Terminal::new(TestBackend::new(100, 30))?;
        preview
            .handle_event(
                &Event::Key(KeyEvent::new(KeyCode::Char('n'), KeyModifiers::NONE)),
                &mut app,
            )
            .await?;
        drain_external_preview(&mut app, &mut rx).await?;
        assert!(app.previewer_approvals.is_empty());
        assert!(!app.project_preview_badge);
        assert!(app.preview_content.contains("original text"));
        // Avoid unused import warning for TestBackend when this branch only uses it in other tests.
        let _ = &mut terminal;
        Ok(())
    }
    #[tokio::test]
    async fn test_action_menu_key_from_preview_focus_and_wheel_outside_menu() -> Result<()> {
        use crate::tui::components::action_menu::ActionMenuComponent;
        use crate::tui::components::preview::PreviewComponent;
        use crate::tui::components::Component;
        use crossterm::event::{
            Event, KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
        };
        use ratatui::backend::TestBackend;

        let dir = tempdir()?;
        let db_dir = tempdir()?;
        let file = dir.path().join("note.txt");
        std::fs::write(&file, "hello")?;
        let image = dir.path().join("photo.png");
        image::RgbaImage::from_pixel(8, 8, image::Rgba([10, 20, 30, 255])).save(&image)?;
        let mut app = App::new(
            dir.path().to_path_buf(),
            db_dir.path().join("test.db"),
            None,
            false,
        )
        .await?;
        app.picker = Some(ratatui_image::picker::Picker::halfblocks());
        app.refresh().await?;
        let image = std::fs::canonicalize(&image)?;
        select_path(&mut app, &image);
        app.apply_preview_data(
            image.clone(),
            crate::tui::events::PreviewData::Image(image::open(&image)?),
        );
        let left_pane = Rect::new(0, 0, 40, 29);
        let preview_pane = Rect::new(40, 0, 60, 29);
        app.explorer_area = left_pane;
        app.preview_area = preview_pane;
        app.ui_layout.list = left_pane;
        app.ui_layout.preview = Some(preview_pane);
        let selected_before = app.table_state.selected().unwrap_or(0);
        app.focus = Focus::Preview;
        let mut preview = PreviewComponent::new();
        preview
            .handle_event(
                &Event::Key(KeyEvent::new(KeyCode::Char('a'), KeyModifiers::NONE)),
                &mut app,
            )
            .await?;
        assert!(app.action_menu_open);
        assert_eq!(app.focus, Focus::Explorer);
        // Opening the menu keeps the image preview state but hides it behind a
        // placeholder while the modal is open.
        assert!(app.has_image_preview());
        assert!(app.modal_overlay_hides_image_preview());
        let expected_key_position = (left_pane.x + 1, left_pane.y + 2 + selected_before as u16);
        assert_eq!(app.menu_position, Some(expected_key_position));

        // Right-click uses the same selection-first path. Clicking another
        // row moves the selection before opening the menu.
        app.action_menu_open = false;
        app.menu_position = None;
        let note_path = std::fs::canonicalize(&file)?;
        let note_idx = app
            .entries
            .iter()
            .position(|entry| entry.path == note_path)
            .expect("note entry");
        let click_pos = (left_pane.x + 1, left_pane.y + 2 + note_idx as u16);
        app.handle_mouse_event(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Right),
            column: click_pos.0,
            row: click_pos.1,
            modifiers: KeyModifiers::NONE,
        })
        .await?;
        assert!(app.action_menu_open);
        assert_eq!(app.table_state.selected(), Some(note_idx));
        assert_eq!(app.menu_position, Some(click_pos));

        let mut menu = ActionMenuComponent::new();
        let mut terminal = ratatui::Terminal::new(TestBackend::new(100, 30))?;
        terminal.draw(|f| menu.draw(f, f.area(), &mut app))?;
        let before = app.action_menu_state.selected();
        // Wheel events anywhere while the modal menu is open must move the
        // selection and redraw the highlight.
        menu.handle_event(
            &Event::Mouse(MouseEvent {
                kind: MouseEventKind::ScrollDown,
                column: 95,
                row: 25,
                modifiers: KeyModifiers::NONE,
            }),
            &mut app,
        )
        .await?;
        assert_eq!(
            app.action_menu_state.selected(),
            Some(before.unwrap_or(0) + 1)
        );
        terminal.draw(|f| menu.draw(f, f.area(), &mut app))?;
        let text = rendered_text(&terminal);
        assert!(text.contains("Actions & Shortcuts"));
        Ok(())
    }

    #[tokio::test]
    async fn task_result_restores_origin_tab_and_closed_backend() -> Result<()> {
        use crate::core::{local::LocalBackend, BackendOperationKind, TaskData};
        use crate::tui::tasks::{TaskEvent, TaskKind, TaskUpdate};
        if !app::WORKSPACE_TABS_ENABLED {
            return Ok(());
        }

        let dir = tempdir()?;
        let db = tempdir()?;
        let mut app = App::new(
            dir.path().to_path_buf(),
            db.path().join("cache.db"),
            None,
            false,
        )
        .await?;
        let original = Arc::clone(&app.backend);
        app.input_value = "needle".into();
        app.run_keyword_search().await?;
        let search = app.task_manager.tasks().last().unwrap().id;
        app.task_manager.apply_event(TaskEvent {
            task_id: search,
            update: TaskUpdate::Finished {
                message: "done".into(),
                data: Some(TaskData::Search(vec![dir.path().join("needle")])),
            },
        });
        app.new_tab().await?;
        app.backend = Arc::new(LocalBackend);
        app.backend_instance_id += 1;
        app.enter_tasks_view().await;
        app.open_task_at(0).await;
        assert!(Arc::ptr_eq(&app.backend, &original));
        assert_eq!(app.view_mode, ViewMode::Search);
        assert_eq!(app.search_results, vec![dir.path().join("needle")]);
        app.navigate_to_tasks().await;
        assert_eq!(app.view_mode, ViewMode::Tasks);

        app.close_tab().await?;
        assert!(!Arc::ptr_eq(&app.backend, &original));
        app.jump_to_last_result().await;
        assert!(Arc::ptr_eq(&app.backend, &original));
        assert_eq!(app.view_mode, ViewMode::Search);
        assert_eq!(app.current_dir, dir.path());
        assert!(matches!(
            app.task_manager.get(search).unwrap().kind,
            TaskKind::KeywordSearch { .. }
        ));
        app.run_duplicate_search().await?;
        let duplicate = app.task_manager.tasks().last().unwrap().id;
        app.task_manager.apply_event(TaskEvent {
            task_id: duplicate,
            update: TaskUpdate::Finished {
                message: "done".into(),
                data: Some(TaskData::Duplicates(duplicate_groups(vec![(
                    "hash",
                    vec![dir.path().join("needle")],
                )]))),
            },
        });
        let (operation, _) = app.task_manager.add_task(
            TaskKind::DeleteFiles {
                targets: vec![],
                verify_hash: false,
            },
            "delete".into(),
            dir.path().to_path_buf(),
        );
        app.task_manager.mark_running(operation);
        app.task_manager.apply_event(TaskEvent {
            task_id: operation,
            update: TaskUpdate::Finished {
                message: "done".into(),
                data: Some(TaskData::FileOperation {
                    operation: BackendOperationKind::Delete,
                    completed: vec![],
                    skipped: vec![],
                    errors: vec![],
                }),
            },
        });
        app.switch_tab(0).await?;
        app.jump_to_last_result().await;
        assert!(Arc::ptr_eq(&app.backend, &original));
        assert_eq!(app.view_mode, ViewMode::Duplicates);
        Ok(())
    }

    #[tokio::test]
    async fn terminal_task_reattaches_after_origin_tab_closed() -> Result<()> {
        use crate::core::local::LocalBackend;
        if !app::WORKSPACE_TABS_ENABLED {
            return Ok(());
        }

        let dir = tempdir()?;
        let db = tempdir()?;
        std::fs::write(dir.path().join("file"), "data")?;
        let mut app = App::new(
            dir.path().to_path_buf(),
            db.path().join("cache.db"),
            None,
            false,
        )
        .await?;
        app.config.editor_command = Some("sh -c 'sleep 5' sh".into());
        let file = std::fs::canonicalize(dir.path().join("file"))?;
        let row = app
            .entries
            .iter()
            .position(|entry| entry.path == file)
            .unwrap();
        app.table_state.select(Some(row));
        app.open_in_editor()?;
        let id = app.task_manager.tasks().last().unwrap().id;
        app.detach_terminal_with_notice();
        let original = Arc::clone(&app.backend);
        app.new_tab().await?;
        app.backend = Arc::new(LocalBackend);
        app.backend_instance_id += 1;
        app.switch_tab(0).await?;
        app.close_tab().await?;
        app.enter_tasks_view().await;
        app.open_task_at(0).await;
        assert!(Arc::ptr_eq(&app.backend, &original));
        assert_eq!(app.focus, Focus::Terminal);
        assert_eq!(
            app.active_terminal.as_ref(),
            Some(&test_terminal_key(&app, file.clone()))
        );
        app.cancel_task_by_id(id);
        Ok(())
    }

    #[tokio::test]
    async fn transfer_conflicts_remain_per_task_and_cancel_safely() -> Result<()> {
        use crate::core::transfer::{ConflictDecision, TransferConflict, TransferConflictPrompt};
        use crate::core::{BackendKind, BackendOperationKind, FileOperationArgs};
        use crate::tui::components::transfer_conflicts::ConflictChoice;
        use crate::tui::tasks::TaskKind;

        let mut app = App::new(".".into(), ":memory:".into(), None, false).await?;
        let kind = TaskKind::FileOperation {
            operation: BackendOperationKind::Copy,
            sources: vec!["/src/a".into()],
            destination: Some("/dst".into()),
            args: FileOperationArgs::default(),
            privileged: false,
            pty_path: None,
        };
        let (first, _) = app
            .task_manager
            .add_task(kind.clone(), "first".into(), ".".into());
        app.task_manager.mark_running(first);
        let (second, _) = app.task_manager.add_task(kind, "second".into(), ".".into());
        app.task_manager.mark_running(second);
        let (first_tx, first_rx) = tokio::sync::oneshot::channel();
        let (second_tx, second_rx) = tokio::sync::oneshot::channel();
        let conflict = || TransferConflict {
            source: "/src/a".into(),
            destination: "/dst/a".into(),
            destination_kind: BackendKind::Local,
            can_overwrite: false,
            source_is_directory: false,
            destination_is_symlink: true,
            destination_is_directory: false,
        };
        let make_prompt = || TransferConflictPrompt {
            conflicts: vec![conflict()],
            previous: None,
            message: None,
        };
        app.receive_transfer_conflicts(first, make_prompt(), first_tx);
        app.receive_transfer_conflicts(second, make_prompt(), second_tx);
        let mut bar = StatusBarComponent::new();
        let mut terminal = ratatui::Terminal::new(ratatui::backend::TestBackend::new(100, 1))?;
        terminal.draw(|f| bar.draw(f, f.area(), &mut app))?;
        let status_text: String = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|c| c.symbol())
            .collect();
        assert!(
            status_text.contains("needs conflict"),
            "status: {status_text}"
        );
        let conflict_rect = app
            .ui_layout
            .status_conflict_rect
            .expect("conflict status rect");
        assert_eq!(
            StatusBarComponent::handle_mouse(
                &app,
                &mouse_left_down(conflict_rect.x + 1, conflict_rect.y)
            ),
            StatusBarAction::OpenConflicts
        );
        // The newest notification identifies its conflict task; opening from
        // the status bar selects that task and shows its modal.
        app.open_transfer_conflicts_prompt().await;
        assert_eq!(app.view_mode, ViewMode::Tasks);
        assert_eq!(app.active_transfer_conflicts, Some(second));
        assert_eq!(app.selected_task_id, Some(second));
        // Without a matching notification, fall back to the oldest conflict.
        app.active_transfer_conflicts = None;
        app.notifications.dismiss_all();
        app.open_transfer_conflicts_prompt().await;
        assert_eq!(app.active_transfer_conflicts, Some(first));
        assert_eq!(app.selected_task_id, Some(first));
        // Without a notification, the status bar shows the conflict count.
        terminal.draw(|f| bar.draw(f, f.area(), &mut app))?;
        let status_text: String = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|c| c.symbol())
            .collect();
        assert!(
            status_text.contains("Conflicts: 2"),
            "status: {status_text}"
        );
        // Narrow status bars keep the conflict hint visible.
        let mut narrow_bar = StatusBarComponent::new();
        let mut narrow = ratatui::Terminal::new(ratatui::backend::TestBackend::new(50, 1))?;
        narrow.draw(|f| narrow_bar.draw(f, f.area(), &mut app))?;
        let narrow_text: String = narrow
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|c| c.symbol())
            .collect();
        assert!(
            narrow_text.contains("Conflicts: 2"),
            "status: {narrow_text}"
        );
        let prompt = &mut app.transfer_conflicts.get_mut(&first).unwrap().prompt;
        assert!(prompt.set_choice(0, ConflictChoice::Overwrite).is_err());
        prompt
            .set_choice(0, ConflictChoice::SaveAs("renamed".into()))
            .unwrap();
        app.active_transfer_conflicts = None;
        app.open_task_at(1).await;
        app.submit_transfer_conflicts(first)?;
        assert!(
            matches!(first_rx.await?.as_slice(), [ConflictDecision::SaveAs(path)] if path == std::path::Path::new("/dst/renamed"))
        );
        assert!(app.transfer_conflicts.contains_key(&second));
        // Ctrl+C while the conflict modal is active cancels the task and drops
        // the pending reply immediately.
        app.enter_tasks_view().await;
        app.select_task_row(0);
        app.open_task_at(0).await;
        assert_eq!(app.active_transfer_conflicts, Some(second));
        handle_transfer_conflict_event(
            &mut app,
            &Event::Key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL)),
        )
        .await?;
        assert_eq!(app.active_transfer_conflicts, None);
        assert!(!app.transfer_conflicts.contains_key(&second));
        assert!(second_rx.await.is_err());
        let (stale_tx, stale_rx) = tokio::sync::oneshot::channel();
        app.receive_transfer_conflicts(second, make_prompt(), stale_tx);
        assert!(stale_rx.await.is_err());
        assert!(!app.transfer_conflicts.contains_key(&second));
        Ok(())
    }

    #[tokio::test]
    async fn transfer_conflict_modal_consumes_shortcuts_and_restores_reprompt_state() -> Result<()>
    {
        use crate::core::transfer::{ConflictDecision, TransferConflict, TransferConflictPrompt};
        use crate::core::{BackendKind, BackendOperationKind, FileOperationArgs};
        use crate::tui::components::transfer_conflicts::ConflictChoice;
        use crate::tui::tasks::TaskKind;

        let mut app = App::new(".".into(), ":memory:".into(), None, false).await?;
        app.new_tab().await?;
        app.active_tab = 1;
        app.tab_bar_hits = vec![(Rect::new(0, 0, 10, 1), 0), (Rect::new(10, 0, 10, 1), 1)];
        let kind = TaskKind::FileOperation {
            operation: BackendOperationKind::Copy,
            sources: vec!["/src/a".into()],
            destination: Some("/dst".into()),
            args: FileOperationArgs::default(),
            privileged: false,
            pty_path: None,
        };
        let (task, _) = app.task_manager.add_task(kind, "copy".into(), ".".into());
        app.task_manager.mark_running(task);
        let conflict = || TransferConflict {
            source: "/src/a".into(),
            destination: "/dst/a".into(),
            destination_kind: BackendKind::Local,
            can_overwrite: false,
            source_is_directory: false,
            destination_is_symlink: true,
            destination_is_directory: false,
        };
        let (tx, rx) = tokio::sync::oneshot::channel();
        app.receive_transfer_conflicts(
            task,
            TransferConflictPrompt {
                conflicts: vec![conflict()],
                previous: None,
                message: None,
            },
            tx,
        );
        assert!(app
            .notifications
            .current()
            .is_some_and(|notification| notification
                .message
                .starts_with(&format!("Task #{task} needs conflict decisions"))));

        app.open_task_at(0).await;
        assert_eq!(app.active_transfer_conflicts, Some(task));
        // Alt+arrow is a global tab shortcut but must be consumed by the modal.
        handle_transfer_conflict_event(
            &mut app,
            &Event::Key(KeyEvent::new(KeyCode::Right, KeyModifiers::ALT)),
        )
        .await?;
        assert_eq!(app.active_tab, 1);
        assert_eq!(app.active_transfer_conflicts, Some(task));

        // While editing a save-as name, "t" is text and must not close the modal.
        for code in [KeyCode::Char('s'), KeyCode::Char('t')] {
            handle_transfer_conflict_event(
                &mut app,
                &Event::Key(KeyEvent::new(code, KeyModifiers::NONE)),
            )
            .await?;
        }
        assert_eq!(app.active_transfer_conflicts, Some(task));
        assert!(app
            .transfer_conflicts
            .get(&task)
            .and_then(|pending| pending.prompt.editing_name())
            .is_some_and(|name| name.ends_with('t')));
        handle_transfer_conflict_event(
            &mut app,
            &Event::Key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)),
        )
        .await?;
        assert_eq!(app.active_transfer_conflicts, Some(task));
        handle_transfer_conflict_event(
            &mut app,
            &Event::Key(KeyEvent::new(KeyCode::Char('t'), KeyModifiers::NONE)),
        )
        .await?;
        assert_eq!(app.active_transfer_conflicts, None);

        // Clicking a tab while the modal is open switches tabs and closes the
        // modal, while keeping the pending conflict available in the task.
        if app::WORKSPACE_TABS_ENABLED {
            app.open_task_at(0).await;
            assert_eq!(app.active_transfer_conflicts, Some(task));
            handle_transfer_conflict_event(
                &mut app,
                &Event::Mouse(MouseEvent {
                    kind: MouseEventKind::Down(MouseButton::Left),
                    column: 2,
                    row: 0,
                    modifiers: KeyModifiers::NONE,
                }),
            )
            .await?;
            assert_eq!(app.active_tab, 0);
            assert_eq!(app.active_transfer_conflicts, None);
            assert!(app.transfer_conflicts.contains_key(&task));
        }

        // Prompt choices survive a tab switch; reopening the task restores them.
        app.transfer_conflicts
            .get_mut(&task)
            .unwrap()
            .prompt
            .set_choice(0, ConflictChoice::Skip)
            .unwrap();
        app.switch_tab(1).await?;
        app.open_task_at(0).await;
        assert_eq!(
            app.transfer_conflicts
                .get(&task)
                .unwrap()
                .prompt
                .conflicts()[0]
                .choice(),
            &ConflictChoice::Skip
        );

        // Submitting sends the first decision set; when core rejects it and
        // re-prompts, the modal reopens with previous decisions and message.
        app.transfer_conflicts
            .get_mut(&task)
            .unwrap()
            .prompt
            .set_choice(0, ConflictChoice::SaveAs("renamed.txt".into()))
            .unwrap();
        app.submit_transfer_conflicts(task)?;
        assert!(
            matches!(rx.await?.as_slice(), [ConflictDecision::SaveAs(path)] if path == std::path::Path::new("/dst/renamed.txt"))
        );
        assert_eq!(app.reopen_transfer_conflicts, Some(task));
        let (tx2, rx2) = tokio::sync::oneshot::channel();
        app.receive_transfer_conflicts(
            task,
            TransferConflictPrompt {
                conflicts: vec![conflict()],
                previous: Some(vec![ConflictDecision::SaveAs("/dst/renamed.txt".into())]),
                message: Some("Save-as destination already exists".into()),
            },
            tx2,
        );
        assert_eq!(app.active_transfer_conflicts, Some(task));
        assert_eq!(app.reopen_transfer_conflicts, None);
        {
            let pending = app.transfer_conflicts.get(&task).unwrap();
            assert_eq!(
                pending.prompt.conflicts()[0].choice(),
                &ConflictChoice::SaveAs("renamed.txt".into())
            );
            assert_eq!(
                pending.prompt.message(),
                Some("Save-as destination already exists")
            );
        }
        app.transfer_conflicts
            .get_mut(&task)
            .unwrap()
            .prompt
            .set_choice(0, ConflictChoice::Skip)
            .unwrap();
        app.submit_transfer_conflicts(task)?;
        assert!(matches!(rx2.await?.as_slice(), [ConflictDecision::Skip]));
        assert_eq!(app.reopen_transfer_conflicts, Some(task));

        // Once the task finishes, any expectation of a new prompt is cleared.
        let tx = app.task_manager.sender();
        let _ = tx.send(crate::tui::tasks::TaskEvent {
            task_id: task,
            update: crate::tui::tasks::TaskUpdate::Finished {
                message: "done".into(),
                data: None,
            },
        });
        assert!(app.process_task_events());
        assert_eq!(app.active_transfer_conflicts, None);
        assert_eq!(app.reopen_transfer_conflicts, None);
        assert!(!app.transfer_conflicts.contains_key(&task));
        Ok(())
    }

    #[test]
    fn ssh_remote_backend_warning_only_for_remote_backend_paths() {
        let mut cli = SshCliOptions::default();
        cli.destination = Some("host".to_string());
        let od = crate::tui::app::ssh_remote_backend_warning("od://", &cli).expect("od warning");
        assert!(od.contains("OneDrive"));
        let rc =
            crate::tui::app::ssh_remote_backend_warning("rc://remote/x", &cli).expect("rc warning");
        assert!(rc.contains("rclone"));
        assert!(crate::tui::app::ssh_remote_backend_warning(".", &cli).is_none());
        assert!(crate::tui::app::ssh_remote_backend_warning("/tmp", &cli).is_none());
        cli.destination = None;
        assert!(crate::tui::app::ssh_remote_backend_warning("od://", &cli).is_none());
    }

    #[tokio::test]
    async fn single_tab_release_reattaches_local_and_remote_terminals_with_same_path() -> Result<()>
    {
        use crate::core::local::LocalBackend;

        if app::WORKSPACE_TABS_ENABLED {
            return Ok(());
        }
        let dir = tempdir()?;
        let db_dir = tempdir()?;
        let file = dir.path().join("shared.txt");
        std::fs::write(&file, "data")?;
        let mut app = App::new(
            dir.path().to_path_buf(),
            db_dir.path().join("cache.db"),
            None,
            false,
        )
        .await?;
        app.config.editor_command = Some("sh -c 'sleep 5' sh".into());
        app.refresh().await?;
        select_path(&mut app, &file);
        app.open_in_editor()?;
        let local_task = app.task_manager.tasks().last().unwrap().id;
        let local_key = test_terminal_key(&app, file.clone());
        assert_eq!(app.active_terminal.as_ref(), Some(&local_key));
        app.detach_terminal_with_notice();
        assert!(app.active_terminal.is_none());

        // Simulate a second backend instance (e.g. SSH) editing the same path
        // string. The path-only guard must not reject it anymore.
        app.backend = Arc::new(LocalBackend);
        app.backend_instance_id += 1;
        app.open_in_editor_for_path(&file)?;
        let remote_task = app.task_manager.tasks().last().unwrap().id;
        let remote_key = test_terminal_key(&app, file.clone());
        assert_ne!(remote_key, local_key);
        assert!(app.terminals.contains_key(&local_key));
        assert!(app.terminals.contains_key(&remote_key));
        assert_eq!(app.active_terminal.as_ref(), Some(&remote_key));
        app.detach_terminal_with_notice();

        let (tx, mut rx) = tokio::sync::mpsc::channel(16);
        app.event_tx = Some(tx);
        app.enter_tasks_view().await;
        app.select_task_row(1);
        app.open_task_at(1).await;
        assert_eq!(app.backend_instance_id, 1);
        assert_eq!(app.focus, Focus::Terminal);
        assert_eq!(app.active_terminal.as_ref(), Some(&local_key));

        // The async directory refresh triggered by Tasks reattach must not
        // clear the active terminal.
        let (request_id, path, mode, result, opened, select_path) =
            recv_directory_loaded(&mut rx).await?;
        app.apply_directory_loaded_event(request_id, path, mode, result, opened, select_path)
            .await;
        assert_eq!(app.active_terminal.as_ref(), Some(&local_key));
        assert_eq!(app.focus, Focus::Terminal);

        // Detaching returns to the Tasks snapshot captured before origin restore.
        app.detach_terminal_with_notice();
        assert_eq!(app.view_mode, ViewMode::Tasks);
        assert_eq!(app.selected_task_id, Some(local_task));

        // Reattaching the other backend's task uses its own key and restores it.
        app.open_task_at(0).await;
        assert_eq!(app.backend_instance_id, 2);
        assert_eq!(app.focus, Focus::Terminal);
        assert_eq!(app.active_terminal.as_ref(), Some(&remote_key));
        app.detach_terminal_with_notice();
        app.cancel_task_by_id(local_task);
        app.cancel_task_by_id(remote_task);
        Ok(())
    }

    #[tokio::test]
    async fn single_tab_release_disables_tab_entry_points() -> Result<()> {
        if app::WORKSPACE_TABS_ENABLED {
            return Ok(());
        }
        let dir = tempdir()?;
        let mut app = App::new_with_options(
            dir.path().to_path_buf(),
            None,
            None,
            true,
            SshCliOptions::default(),
        )
        .await?;
        assert_eq!(app.tabs.len(), 1);

        for key in [
            KeyEvent::new(KeyCode::Char('n'), KeyModifiers::ALT),
            KeyEvent::new(KeyCode::Char('w'), KeyModifiers::ALT),
            KeyEvent::new(KeyCode::Left, KeyModifiers::ALT),
            KeyEvent::new(KeyCode::Right, KeyModifiers::ALT),
        ] {
            assert!(handle_workspace_tab_shortcut(&mut app, &Event::Key(key)).await?);
            assert_eq!(app.tabs.len(), 1);
        }

        app.tab_bar_hits = vec![(Rect::new(0, 0, 10, 1), 0)];
        let mut terminal = ratatui::Terminal::new(ratatui::backend::TestBackend::new(80, 20))?;
        terminal.draw(|frame| draw_tab_bar(frame, frame.area(), &mut app))?;
        assert!(app.tab_bar_hits.is_empty());

        assert!(app.navigate_to("tab://1/child").await.is_err());

        let action = app
            .config
            .actions
            .iter()
            .find(|action| {
                action.operation_kind().ok().flatten()
                    == Some(crate::core::BackendOperationKind::Copy)
            })
            .unwrap()
            .clone();
        app.action_placeholders = action.placeholders();
        app.action_inputs = vec![String::new(); app.action_placeholders.len()];
        app.pending_action = Some(action.clone());
        app.input_mode = app::InputMode::Action;
        app.action_focus_idx = 0;
        app.action_destination_changed();
        assert!(app.path_suggestions.is_empty());
        app.action_inputs[0] = "tab://".into();
        app.action_destination_changed();
        assert!(app.path_suggestions.is_empty());
        app.input_mode = app::InputMode::Normal;
        app.pending_action = None;

        let file = dir.path().join("source.txt");
        std::fs::write(&file, b"data")?;
        app.selected_paths.insert(file);
        let error = app
            .execute_action_task(&action, &[format!("tab://{}/dest", app.tabs[0].id)])
            .expect_err("tab destinations must be rejected");
        assert!(
            error.to_string().contains("tab://"),
            "unexpected error: {error:#}"
        );
        Ok(())
    }

    #[tokio::test]
    async fn single_tab_release_restores_task_origin_in_place() -> Result<()> {
        use crate::core::{local::LocalBackend, TaskData};
        use crate::tui::tasks::{TaskEvent, TaskUpdate};
        if app::WORKSPACE_TABS_ENABLED {
            return Ok(());
        }
        let dir = tempdir()?;
        let db = tempdir()?;
        let mut app = App::new(
            dir.path().to_path_buf(),
            db.path().join("cache.db"),
            None,
            false,
        )
        .await?;
        let original = Arc::clone(&app.backend);
        let original_dir = app.current_dir.clone();
        app.input_value = "needle".into();
        app.run_keyword_search().await?;
        let search = app.task_manager.tasks().last().unwrap().id;
        app.task_manager.apply_event(TaskEvent {
            task_id: search,
            update: TaskUpdate::Finished {
                message: "done".into(),
                data: Some(TaskData::Search(vec![dir.path().join("needle")])),
            },
        });
        app.backend = Arc::new(LocalBackend);
        app.backend_instance_id += 1;
        app.current_dir = dir.path().join("elsewhere");
        app.enter_tasks_view().await;
        app.open_task_at(0).await;
        assert_eq!(app.tabs.len(), 1);
        assert!(Arc::ptr_eq(&app.backend, &original));
        assert_eq!(app.current_dir, original_dir);
        assert_eq!(app.view_mode, ViewMode::Search);
        assert_eq!(app.search_results, vec![dir.path().join("needle")]);
        Ok(())
    }

    #[tokio::test]
    async fn single_tab_release_ignores_stale_tab_bar_click_in_conflict_modal() -> Result<()> {
        use crate::core::transfer::{TransferConflict, TransferConflictPrompt};
        use crate::core::{BackendKind, BackendOperationKind, FileOperationArgs};
        use crate::tui::tasks::TaskKind;
        if app::WORKSPACE_TABS_ENABLED {
            return Ok(());
        }
        let mut app = App::new(".".into(), ":memory:".into(), None, false).await?;
        app.new_tab().await?;
        app.active_tab = 1;
        app.tab_bar_hits = vec![(Rect::new(0, 0, 10, 1), 0)];
        let kind = TaskKind::FileOperation {
            operation: BackendOperationKind::Copy,
            sources: vec!["/src/a".into()],
            destination: Some("/dst".into()),
            args: FileOperationArgs::default(),
            privileged: false,
            pty_path: None,
        };
        let (task, _) = app.task_manager.add_task(kind, "copy".into(), ".".into());
        app.task_manager.mark_running(task);
        let (tx, _rx) = tokio::sync::oneshot::channel();
        app.receive_transfer_conflicts(
            task,
            TransferConflictPrompt {
                conflicts: vec![TransferConflict {
                    source: "/src/a".into(),
                    destination: "/dst/a".into(),
                    destination_kind: BackendKind::Local,
                    can_overwrite: false,
                    source_is_directory: false,
                    destination_is_symlink: true,
                    destination_is_directory: false,
                }],
                previous: None,
                message: None,
            },
            tx,
        );
        app.open_task_at(0).await;
        assert_eq!(app.active_transfer_conflicts, Some(task));
        handle_transfer_conflict_event(
            &mut app,
            &Event::Mouse(MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: 2,
                row: 0,
                modifiers: KeyModifiers::NONE,
            }),
        )
        .await?;
        assert_eq!(app.active_tab, 1);
        assert_eq!(app.active_transfer_conflicts, Some(task));
        assert!(app.transfer_conflicts.contains_key(&task));
        Ok(())
    }
    #[tokio::test]
    async fn test_duplicates_sort_filter_clear_marks_and_live_filter() -> Result<()> {
        use crate::tui::components::duplicate::DuplicateComponent;
        use crate::tui::components::input_box::InputBoxComponent;
        use crate::tui::components::Component;
        use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};
        use ratatui::backend::TestBackend;

        let dir = tempdir()?;
        let db_dir = tempdir()?;
        let a1 = dir.path().join("a1.txt");
        let a2 = dir.path().join("a2.txt");
        let b1 = dir.path().join("b1.txt");
        let b2 = dir.path().join("b2.txt");
        let b3 = dir.path().join("b3.txt");
        let c1 = dir.path().join("c1.txt");
        let c2 = dir.path().join("c2.txt");
        for path in [&a1, &a2] {
            std::fs::write(path, b"a")?;
        }
        for path in [&b1, &b2, &b3] {
            std::fs::write(path, b"bb")?;
        }
        for path in [&c1, &c2] {
            std::fs::write(path, b"ccc")?;
        }
        let mut app = App::new(
            dir.path().to_path_buf(),
            db_dir.path().join("test.db"),
            None,
            false,
        )
        .await?;
        app.picker = Some(ratatui_image::picker::Picker::halfblocks());
        app.view_mode = ViewMode::Duplicates;
        app.focus = Focus::DuplicateGroups;
        app.duplicates = duplicate_groups(vec![
            ("hash_a", vec![a1.clone(), a2.clone()]),
            ("hash_b", vec![b1.clone(), b2.clone(), b3.clone()]),
            ("hash_c", vec![c1.clone(), c2.clone()]),
        ]);
        app.list_state.select(Some(0));
        app.path_list_state.select(Some(0));

        let order = |app: &App| -> Vec<String> {
            app.duplicate_group_indices()
                .into_iter()
                .map(|index| app.duplicates[index].hash.value.clone())
                .collect()
        };
        let key = |code| Event::Key(KeyEvent::new(code, KeyModifiers::NONE));
        let mut duplicate = DuplicateComponent::new();
        let mut input = InputBoxComponent::new();
        let mut terminal = ratatui::Terminal::new(TestBackend::new(100, 25))?;

        // Default: count descending. `z` switches to reclaimable size and
        // toggles direction on repeat; `n` sorts by hash; `c` returns to count.
        assert_eq!(order(&app), vec!["hash_b", "hash_a", "hash_c"]);
        terminal.draw(|f| duplicate.draw(f, f.area(), &mut app))?;
        let text = rendered_text(&terminal);
        assert!(text.contains("Groups 3"));
        assert!(text.contains("8 B"));

        duplicate
            .handle_event(&key(KeyCode::Char('z')), &mut app)
            .await?;
        assert_eq!(order(&app), vec!["hash_b", "hash_c", "hash_a"]);
        duplicate
            .handle_event(&key(KeyCode::Char('z')), &mut app)
            .await?;
        assert_eq!(order(&app), vec!["hash_a", "hash_c", "hash_b"]);
        duplicate
            .handle_event(&key(KeyCode::Char('n')), &mut app)
            .await?;
        assert_eq!(order(&app), vec!["hash_a", "hash_b", "hash_c"]);
        duplicate
            .handle_event(&key(KeyCode::Char('c')), &mut app)
            .await?;
        assert_eq!(order(&app), vec!["hash_b", "hash_a", "hash_c"]);

        // `/` filters groups live; Esc restores the previous filter.
        duplicate
            .handle_event(&key(KeyCode::Char('/')), &mut app)
            .await?;
        assert_eq!(app.input_mode, InputMode::DuplicateFilter);
        assert_eq!(app.filter_original, Some(String::new()));
        assert_eq!(app.input_value, "");
        for ch in "hash_c".chars() {
            input
                .handle_event(
                    &Event::Key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE)),
                    &mut app,
                )
                .await?;
        }
        assert_eq!(order(&app), vec!["hash_c"]);
        terminal.draw(|f| duplicate.draw(f, f.area(), &mut app))?;
        let text = rendered_text(&terminal);
        assert!(text.contains("Groups 1/3"));
        assert!(text.contains("3 B"));

        input.handle_event(&key(KeyCode::Esc), &mut app).await?;
        assert_eq!(app.input_mode, InputMode::Normal);
        assert_eq!(app.duplicate_group_filter, "");
        assert_eq!(order(&app), vec!["hash_b", "hash_a", "hash_c"]);

        // Enter keeps the filter; reopening and cancelling restores it.
        duplicate
            .handle_event(&key(KeyCode::Char('/')), &mut app)
            .await?;
        for ch in "hash_b".chars() {
            input
                .handle_event(
                    &Event::Key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE)),
                    &mut app,
                )
                .await?;
        }
        input.handle_event(&key(KeyCode::Enter), &mut app).await?;
        assert_eq!(app.input_mode, InputMode::Normal);
        assert_eq!(app.duplicate_group_filter, "hash_b");
        assert_eq!(order(&app), vec!["hash_b"]);

        duplicate
            .handle_event(&key(KeyCode::Char('/')), &mut app)
            .await?;
        assert_eq!(app.input_value, "hash_b");
        input
            .handle_event(&key(KeyCode::Char('x')), &mut app)
            .await?;
        assert_eq!(app.duplicate_group_filter, "hash_bx");
        input.handle_event(&key(KeyCode::Esc), &mut app).await?;
        assert_eq!(app.duplicate_group_filter, "hash_b");

        // C clears every duplicate mark.
        mark_duplicate_path(&mut app, &b1);
        mark_duplicate_path(&mut app, &b2);
        assert_eq!(app.duplicate_marks.len(), 2);
        duplicate
            .handle_event(&key(KeyCode::Char('C')), &mut app)
            .await?;
        assert!(app.duplicate_marks.is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn test_duplicate_search_in_selected_folder_context_menu() -> Result<()> {
        use crate::tui::components::action_menu::{ActionMenuComponent, ContextMenuAction};
        use crate::tui::components::Component;
        use crate::tui::tasks::TaskKind;
        use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};
        use ratatui::backend::TestBackend;

        let dir = tempdir()?;
        let db_dir = tempdir()?;
        let folder = dir.path().join("folder");
        std::fs::create_dir(&folder)?;
        std::fs::write(folder.join("a.txt"), "same")?;
        std::fs::write(folder.join("b.txt"), "same")?;
        let mut app = App::new(
            dir.path().to_path_buf(),
            db_dir.path().join("test.db"),
            None,
            false,
        )
        .await?;
        app.refresh().await?;
        let folder_path = app
            .entries
            .iter()
            .find(|entry| entry.path.file_name() == Some(std::ffi::OsStr::new("folder")))
            .expect("folder entry")
            .path
            .clone();
        select_path(&mut app, &folder_path);
        app.action_menu_open = true;
        app.menu_position = Some((0, 0));
        let mut menu = ActionMenuComponent::new();
        let mut terminal = ratatui::Terminal::new(TestBackend::new(100, 30))?;
        terminal.draw(|f| menu.draw(f, f.area(), &mut app))?;
        let items = menu.items().to_vec();
        let folder_item = items
            .iter()
            .find(|item| item.action == ContextMenuAction::DuplicateSearchFolder)
            .expect("folder duplicate search item");
        assert_eq!(folder_item.label, "Duplicate Search in Folder");
        let index = items
            .iter()
            .filter(|item| item.enabled)
            .position(|item| item.action == ContextMenuAction::DuplicateSearchFolder)
            .unwrap();
        app.action_menu_state.select(Some(index));
        menu.handle_event(
            &Event::Key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
            &mut app,
        )
        .await?;
        let task = app.task_manager.tasks().last().expect("task created");
        assert!(matches!(
            &task.kind,
            TaskKind::DuplicateSearch { root, .. } if root == &folder_path
        ));
        let id = task.id;
        app.cancel_task_by_id(id);
        Ok(())
    }

    #[tokio::test]
    async fn test_duplicate_delete_rejects_changed_file_and_keeps_mark() -> Result<()> {
        use crate::tui::tasks::TaskKind;

        let dir = tempdir()?;
        let db_dir = tempdir()?;
        let a = dir.path().join("a.txt");
        let b = dir.path().join("b.txt");
        std::fs::write(&a, b"same")?;
        std::fs::write(&b, b"same")?;
        let mut app = App::new(
            dir.path().to_path_buf(),
            db_dir.path().join("test.db"),
            None,
            false,
        )
        .await?;
        app.view_mode = ViewMode::Duplicates;
        app.duplicates = duplicate_groups(vec![("hash", vec![a.clone(), b.clone()])]);
        mark_duplicate_path(&mut app, &a);
        // Change the marked file after the duplicate scan.
        std::fs::write(&a, b"changed!")?;
        app.delete_marked().await?;
        assert!(app.pending_delete_confirm.is_some());
        app.confirm_pending_delete();
        assert!(matches!(
            &app.task_manager.tasks()[0].kind,
            TaskKind::DeleteFiles {
                verify_hash: true,
                ..
            }
        ));
        for _ in 0..200 {
            app.tick_tasks().await;
            if !app.task_manager.tasks()[0].status.is_active() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert!(a.exists());
        assert!(has_duplicate_mark(&app, &a));
        let task = &app.task_manager.tasks()[0];
        assert!(matches!(task.status, TaskStatus::Failed(_)));
        assert!(matches!(
            task.result,
            Some(crate::core::TaskData::Deleted { ref deleted, ref errors })
                if deleted.is_empty() && errors.len() == 1
        ));
        Ok(())
    }

    #[tokio::test]
    async fn test_search_results_long_path_scrolls_and_animates() -> Result<()> {
        use crate::tui::components::search::SearchComponent;
        use crate::tui::components::Component;
        use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};
        use ratatui::backend::TestBackend;

        let dir = tempdir()?;
        let db_dir = tempdir()?;
        let long_dir = dir
            .path()
            .join("very_long_search_result_directory_name_for_marquee");
        std::fs::create_dir_all(&long_dir)?;
        let long_path = long_dir.join("long_file_name.txt");
        let short_path = dir.path().join("b.txt");
        std::fs::write(&long_path, "long")?;
        std::fs::write(&short_path, "short")?;
        let mut app = App::new(
            dir.path().to_path_buf(),
            db_dir.path().join("test.db"),
            None,
            false,
        )
        .await?;
        app.picker = Some(ratatui_image::picker::Picker::halfblocks());
        let short_len = short_path.display().to_string().len();
        let needed_viewport = short_len + 6;
        let terminal_width = ((needed_viewport as f64 / 0.4).ceil() as u16 + 4).max(40);
        app.enter_search_view(vec![long_path, short_path]).await;
        let mut search = SearchComponent::new();
        let mut terminal = ratatui::Terminal::new(TestBackend::new(terminal_width, 12))?;
        terminal.draw(|f| search.draw(f, f.area(), &mut app))?;
        assert!(app.search_result_marquee.is_animating());
        assert!(app.marquee_animation_active());
        assert!(app.next_marquee_delay(std::time::Instant::now()).is_some());

        search
            .handle_event(
                &Event::Key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE)),
                &mut app,
            )
            .await?;
        terminal.draw(|f| search.draw(f, f.area(), &mut app))?;
        assert!(!app.search_result_marquee.is_animating());
        Ok(())
    }
}
