use crossterm::event::Event;
use std::path::PathBuf;
use crate::core::FileMetadata;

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
    PreviewLoaded { path: PathBuf, data: PreviewData },
}

#[derive(Debug, Clone)]
pub enum PreviewData {
    Text(String),
    Binary(Vec<u8>),
    Image(image::DynamicImage),
    Directory(Vec<FileMetadata>),
}
