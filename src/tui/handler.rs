use std::time::{Duration};
use tokio::sync::mpsc;
use crossterm::event::{self};
use crate::tui::events::{TuiEvent, BackendEvent};
use anyhow::Result;
use notify::{Watcher, RecursiveMode, RecommendedWatcher};
use std::path::Path;

pub struct EventHandler {
    pub rx: mpsc::Receiver<TuiEvent>,
    pub tx: mpsc::Sender<TuiEvent>,
    _watcher: RecommendedWatcher,
}

impl EventHandler {
    pub fn new(tick_rate: Duration) -> Self {
        let (tx, rx) = mpsc::channel(100);

        // Input handler on a dedicated blocking thread (keeps tokio workers free).
        // No periodic ticks are emitted here; the main loop only requests ticks
        // while something actually needs animating or polling.
        let input_tx = tx.clone();
        std::thread::spawn(move || {
            loop {
                if event::poll(tick_rate).unwrap_or(false) {
                    if let Ok(event) = event::read() {
                        if input_tx.blocking_send(TuiEvent::Input(event)).is_err() {
                            break;
                        }
                    }
                }
            }
        });

        // Watcher setup with debouncing
        let (raw_tx, mut raw_rx) = mpsc::channel(1000);
        let watcher = notify::recommended_watcher(move |res: notify::Result<notify::Event>| {
            if let Ok(event) = res {
                if event.kind.is_modify() || event.kind.is_create() || event.kind.is_remove() {
                    for path in event.paths {
                        let _ = raw_tx.blocking_send(path);
                    }
                }
            }
        }).expect("Failed to create watcher");

        let debounced_tx = tx.clone();
        tokio::spawn(async move {
            use std::collections::HashSet;
            let mut pending_paths = HashSet::new();
            let mut last_event = std::time::Instant::now();
            let debounce_period = Duration::from_millis(300);

            loop {
                if pending_paths.is_empty() {
                    match raw_rx.recv().await {
                        Some(path) => {
                            pending_paths.insert(path);
                            last_event = std::time::Instant::now();
                        }
                        None => break,
                    }
                } else {
                    let deadline = tokio::time::Instant::from_std(last_event + debounce_period);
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
        }
    }

    pub fn watch<P: AsRef<Path>>(&mut self, path: P) -> Result<()> {
        self._watcher.watch(path.as_ref(), RecursiveMode::NonRecursive)?;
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
