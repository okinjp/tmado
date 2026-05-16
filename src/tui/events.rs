use crossterm::event::Event;
use std::path::PathBuf;

#[derive(Debug)]
pub enum TuiEvent {
    Input(Event),
    Backend(BackendEvent),
    Tick,
}

#[derive(Debug)]
pub enum BackendEvent {
    FileChanged(PathBuf),
    TaskFinished(String),
}
