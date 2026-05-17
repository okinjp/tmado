use std::time::{Duration};
use tokio::sync::mpsc;
use crossterm::event::{self};
use crate::tui::events::{TuiEvent, BackendEvent};
use anyhow::Result;
use notify::{Watcher, RecursiveMode, RecommendedWatcher};
use std::path::Path;

pub struct EventHandler {
    pub rx: mpsc::Receiver<TuiEvent>,
    _tx: mpsc::Sender<TuiEvent>,
    _watcher: RecommendedWatcher,
}

impl EventHandler {
    pub fn new(tick_rate: Duration) -> Self {
        let (tx, rx) = mpsc::channel(100);
        let handler_tx = tx.clone();

        // Input handler task
        tokio::spawn(async move {
            loop {
                if event::poll(tick_rate).unwrap_or(false) {
                    if let Ok(event) = event::read() {
                        if let Err(_) = handler_tx.send(TuiEvent::Input(event)).await {
                            break;
                        }
                    }
                }
                if let Err(_) = handler_tx.send(TuiEvent::Tick).await {
                    break;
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
                tokio::select! {
                    Some(path) = raw_rx.recv() => {
                        pending_paths.insert(path);
                        last_event = std::time::Instant::now();
                    }
                    _ = tokio::time::sleep(Duration::from_millis(100)) => {
                        if !pending_paths.is_empty() && last_event.elapsed() >= debounce_period {
                            for path in pending_paths.drain() {
                                let _ = debounced_tx.send(TuiEvent::Input(event::Event::FocusGained)).await; 
                                // Actually, let's just send the FileChanged event
                                let _ = debounced_tx.send(TuiEvent::Backend(BackendEvent::FileChanged(path))).await;
                            }
                        }
                    }
                }
            }
        });

        Self {
            rx,
            _tx: tx,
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
