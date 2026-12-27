use crate::tui::events::{BackendEvent, TuiEvent};
use anyhow::Result;
use crossterm::event::{self};
use notify::{RecommendedWatcher, RecursiveMode, Watcher};
use std::collections::VecDeque;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::Duration;
use tokio::sync::mpsc;

pub(crate) const MAX_WATCH_DEBOUNCE_WAIT: Duration = Duration::from_secs(1);

/// Compute a debounce deadline without letting continuous events postpone a
/// directory refresh forever.
pub(crate) fn bounded_debounce_deadline(
    first_event: std::time::Instant,
    last_event: std::time::Instant,
    debounce: Duration,
    max_wait: Duration,
) -> std::time::Instant {
    let quiet = last_event.checked_add(debounce).unwrap_or(last_event);
    let cap = first_event.checked_add(max_wait).unwrap_or(first_event);
    quiet.min(cap)
}

#[derive(Clone)]
pub struct InputControl {
    paused: Arc<AtomicBool>,
    lock: Arc<Mutex<()>>,
}

struct InputSuspendGuard<'a> {
    paused: &'a AtomicBool,
    _lock: MutexGuard<'a, ()>,
}

impl Drop for InputSuspendGuard<'_> {
    fn drop(&mut self) {
        self.paused.store(false, Ordering::SeqCst);
    }
}

impl InputControl {
    /// Temporarily stop the crossterm input thread from reading stdin while
    /// `f` runs (used for one-shot terminal capability queries).
    pub fn with_input_suspended<F: FnOnce()>(&self, f: F) {
        self.paused.store(true, Ordering::SeqCst);
        let lock = self
            .lock
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let _guard = InputSuspendGuard {
            paused: &self.paused,
            _lock: lock,
        };
        f();
    }
}

pub struct EventHandler {
    pub rx: mpsc::Receiver<TuiEvent>,
    pub tx: mpsc::Sender<TuiEvent>,
    _watcher: RecommendedWatcher,
    stop_input: Arc<AtomicBool>,
    input_handle: Option<JoinHandle<()>>,
    input_control: InputControl,
}

impl EventHandler {
    pub fn new(tick_rate: Duration) -> Self {
        let (tx, rx) = mpsc::channel(100);

        // Input handler on a dedicated blocking thread (keeps tokio workers free).
        // No periodic ticks are emitted here; the main loop only requests ticks
        // while something actually needs animating or polling.
        let input_tx = tx.clone();
        let stop_input = Arc::new(AtomicBool::new(false));
        let stop_input_thread = Arc::clone(&stop_input);
        let poll_slice = tick_rate
            .min(Duration::from_millis(50))
            .max(Duration::from_millis(5));
        let input_control = InputControl {
            paused: Arc::new(AtomicBool::new(false)),
            lock: Arc::new(Mutex::new(())),
        };
        let input_paused = Arc::clone(&input_control.paused);
        let input_lock = Arc::clone(&input_control.lock);
        let input_handle = std::thread::spawn(move || {
            while !stop_input_thread.load(Ordering::Acquire) {
                if input_paused.load(Ordering::Acquire) {
                    std::thread::sleep(Duration::from_millis(2));
                    continue;
                }
                let guard = input_lock.lock().unwrap();
                if stop_input_thread.load(Ordering::Acquire) {
                    break;
                }
                if input_paused.load(Ordering::Acquire) {
                    drop(guard);
                    std::thread::sleep(Duration::from_millis(2));
                    continue;
                }
                match event::poll(poll_slice) {
                    Ok(true) => {
                        if !input_paused.load(Ordering::Acquire) {
                            if let Ok(event) = event::read() {
                                if input_tx.blocking_send(TuiEvent::Input(event)).is_err() {
                                    break;
                                }
                            }
                        }
                    }
                    Ok(false) => {}
                    Err(_) => break,
                }
                drop(guard);
            }
        });

        // Watcher setup with debouncing
        let (raw_tx, mut raw_rx) = mpsc::channel(1000);
        let watcher_tx = tx.clone();
        let watcher =
            notify::recommended_watcher(move |res: notify::Result<notify::Event>| match res {
                Ok(event) => {
                    if event.kind.is_modify() || event.kind.is_create() || event.kind.is_remove() {
                        for path in event.paths {
                            let _ = raw_tx.blocking_send(path);
                        }
                    }
                }
                Err(error) => {
                    log::warn!("Local directory watcher error: {}", error);
                    let _ = watcher_tx.try_send(TuiEvent::Backend(BackendEvent::WatcherError {
                        message: format!("local watcher: {}", error),
                    }));
                }
            })
            .expect("Failed to create watcher");

        let debounced_tx = tx.clone();
        tokio::spawn(async move {
            use std::collections::HashSet;
            let mut pending_paths = HashSet::new();
            let mut first_event = std::time::Instant::now();
            let mut last_event = first_event;
            let debounce_period = Duration::from_millis(300);

            loop {
                if pending_paths.is_empty() {
                    match raw_rx.recv().await {
                        Some(path) => {
                            pending_paths.insert(path);
                            first_event = std::time::Instant::now();
                            last_event = first_event;
                        }
                        None => break,
                    }
                } else {
                    let deadline_at = bounded_debounce_deadline(
                        first_event,
                        last_event,
                        debounce_period,
                        MAX_WATCH_DEBOUNCE_WAIT,
                    );
                    let deadline = tokio::time::Instant::from_std(deadline_at);
                    tokio::select! {
                        maybe_path = raw_rx.recv() => {
                            match maybe_path {
                                Some(path) => {
                                    pending_paths.insert(path);
                                    last_event = std::time::Instant::now();
                                }
                                None => break,
                            }
                        }
                        _ = tokio::time::sleep_until(deadline) => {
                            for path in pending_paths.drain() {
                                let _ = debounced_tx.send(TuiEvent::Backend(BackendEvent::FileChanged(path))).await;
                            }
                        }
                    }
                }
            }
        });

        Self {
            rx,
            tx,
            _watcher: watcher,
            stop_input,
            input_handle: Some(input_handle),
            input_control,
        }
    }

    pub fn input_control(&self) -> InputControl {
        self.input_control.clone()
    }

    /// Stop the input polling thread and discard queued input events.
    pub fn shutdown(&mut self) {
        self.stop_input.store(true, Ordering::Release);
        if let Some(handle) = self.input_handle.take() {
            let _ = handle.join();
        }
        while self.rx.try_recv().is_ok() {}
    }

    pub fn discard_pending_input(&mut self) -> VecDeque<TuiEvent> {
        let control = self.input_control.clone();
        let mut retained = VecDeque::new();
        control.with_input_suspended(|| {
            while let Ok(event) = self.rx.try_recv() {
                if !matches!(event, TuiEvent::Input(_)) {
                    retained.push_back(event);
                }
            }
            #[cfg(unix)]
            unsafe {
                libc::tcflush(0, libc::TCIFLUSH);
            }
        });
        retained
    }

    pub fn watch<P: AsRef<Path>>(&mut self, path: P) -> Result<()> {
        self._watcher
            .watch(path.as_ref(), RecursiveMode::NonRecursive)?;
        Ok(())
    }

    pub fn unwatch<P: AsRef<Path>>(&mut self, path: P) -> Result<()> {
        self._watcher.unwatch(path.as_ref())?;
        Ok(())
    }

    pub async fn next(&mut self) -> Option<TuiEvent> {
        self.rx.recv().await
    }
}

impl Drop for EventHandler {
    fn drop(&mut self) {
        self.shutdown();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};

    #[tokio::test]
    async fn test_event_handler_shutdown_stops_input_thread() {
        let mut handler = EventHandler::new(Duration::from_millis(50));
        let start = std::time::Instant::now();
        handler.shutdown();
        assert!(handler.input_handle.is_none());
        assert!(start.elapsed() < Duration::from_millis(500));
        // Calling shutdown again is a no-op.
        handler.shutdown();
    }

    #[test]
    fn test_with_input_suspended_restores_state_after_panic() {
        let control = InputControl {
            paused: Arc::new(AtomicBool::new(false)),
            lock: Arc::new(Mutex::new(())),
        };
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            control.with_input_suspended(|| panic!("injected failure"));
        }));
        assert!(result.is_err());
        assert!(!control.paused.load(Ordering::SeqCst));
        // The poisoned mutex is recovered instead of panicking on reuse.
        control.with_input_suspended(|| {});
        assert!(!control.paused.load(Ordering::SeqCst));
    }

    #[test]
    fn test_bounded_debounce_deadline_caps_continuous_events() {
        let start = std::time::Instant::now();
        let debounce = Duration::from_millis(300);
        let max_wait = Duration::from_secs(1);
        let quiet = bounded_debounce_deadline(
            start,
            start + Duration::from_millis(100),
            debounce,
            max_wait,
        );
        assert_eq!(quiet, start + Duration::from_millis(400));
        let capped = bounded_debounce_deadline(
            start,
            start + Duration::from_millis(900),
            debounce,
            max_wait,
        );
        assert_eq!(capped, start + max_wait);
    }

    #[tokio::test]
    async fn discard_auth_input_preserves_backend_events() {
        let mut handler = EventHandler::new(Duration::from_millis(50));
        handler
            .tx
            .try_send(TuiEvent::Input(Event::Key(KeyEvent::new(
                KeyCode::Char('x'),
                KeyModifiers::NONE,
            ))))
            .unwrap();
        handler
            .tx
            .try_send(TuiEvent::Backend(BackendEvent::SshWatcherStopped {
                generation: 7,
            }))
            .unwrap();
        let retained = handler.discard_pending_input();
        assert!(matches!(
            retained.front(),
            Some(TuiEvent::Backend(BackendEvent::SshWatcherStopped {
                generation: 7
            }))
        ));
        assert_eq!(retained.len(), 1);
    }
}
