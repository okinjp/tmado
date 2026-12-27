use crate::core::{ssh::SshConnectionSpec, FileInfo, FileMetadata, StorageBackend};
use crate::tui::app::DirectoryLoadMode;
use crate::tui::path_input::PathSuggestion;
use crate::tui::preview_service::{PreviewImage, PreviewRenderKey};
use crossterm::event::Event;
use std::path::PathBuf;
use std::sync::Arc;

pub enum TuiEvent {
    Input(Event),
    Backend(BackendEvent),
    Tick,
}

#[derive(Clone)]
pub struct OpenedBackend {
    pub backend: Arc<dyn StorageBackend>,
    pub ssh_connection: Option<SshConnectionSpec>,
    pub ssh_home: Option<PathBuf>,
    pub label: String,
}

pub enum BackendEvent {
    TransferConflicts {
        task_id: crate::tui::tasks::TaskId,
        prompt: crate::core::transfer::TransferConflictPrompt,
        reply: tokio::sync::oneshot::Sender<Vec<crate::core::transfer::ConflictDecision>>,
    },
    FileChanged(PathBuf),
    WatcherError {
        message: String,
    },
    SshWatcherStopped {
        generation: u64,
    },
    /// Non-image preview result (text, binary, directory, archive, error text).
    PreviewLoaded {
        request_id: u64,
        path: PathBuf,
        data: PreviewData,
    },
    /// Image decoded (or failed to decode) in the preview decode worker.
    PreviewDecoded {
        request_id: u64,
        path: PathBuf,
        result: Result<Arc<PreviewImage>, String>,
    },
    /// Encoded image protocol generated in the encode worker.
    PreviewEncoded {
        key: PreviewRenderKey,
        result: Result<Arc<ratatui_image::protocol::Protocol>, String>,
    },
    /// Syntax-highlighted lines generated in the text worker.
    PreviewHighlighted {
        request_id: u64,
        path: PathBuf,
        lines: Vec<ratatui::text::Line<'static>>,
    },
    /// Detailed metadata for the file-info popup.
    FileInfoLoaded {
        request_id: u64,
        path: PathBuf,
        result: Result<FileInfo, String>,
    },
    /// One-shot terminal protocol challenge result (XTVERSION/DA1 query).
    ProtocolChallengeDone {
        version: Option<String>,
        elapsed_ms: u64,
    },
    /// Two-stage progress for external previewers.
    PreviewStage {
        request_id: u64,
        path: PathBuf,
        stage: PreviewStage,
    },
    /// External previewer failed/timed out; fall back to built-in preview.
    ExternalPreviewFailed {
        request_id: u64,
        path: PathBuf,
        error: String,
    },
    /// Asynchronous path completion result for the Go to Path input.
    PathSuggestions {
        request_id: u64,
        result: Result<Vec<PathSuggestion>, String>,
    },
    /// Asynchronous directory load result for backends where listing may block.
    DirectoryLoaded {
        request_id: u64,
        path: PathBuf,
        mode: DirectoryLoadMode,
        result: Result<Vec<FileMetadata>, String>,
        opened: Option<OpenedBackend>,
        select_path: Option<PathBuf>,
    },
}

#[derive(Debug, Clone)]
pub enum PreviewStage {
    LoadingInput { downloaded: u64, total: u64 },
    Converting { previewer: String },
    DecodingImage,
}

#[derive(Debug, Clone)]
pub enum PreviewData {
    Text(String),
    ExternalText {
        content: String,
        syntax: Option<String>,
    },
    StyledText(Vec<ratatui::text::Line<'static>>),
    Binary(Vec<u8>),
    Image(image::DynamicImage),
    Directory(Vec<FileMetadata>),
}
