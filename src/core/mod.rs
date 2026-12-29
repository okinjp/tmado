pub mod action;
pub mod archive;
pub mod cache;
pub mod config;
pub mod duplicate;
pub mod file_info;
pub mod file_ref;
pub mod image_format;
pub mod local;
pub mod onedrive;
pub mod paths;
pub mod previewer;
pub mod rclone;
pub mod search;
pub mod ssh;
#[cfg(unix)]
pub(crate) mod ssh_pty;
pub mod terminal;
pub mod transfer;
pub mod walk;

use anyhow::Result;
use async_trait::async_trait;
use std::path::PathBuf;
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

// Re-exports for backward compatibility and ease of use
pub use action::ActionRunner;
pub use duplicate::DuplicateDetector;
pub use file_info::{FileInfo, FileKind};
pub use file_ref::{ContentHash, FileIdentity, FileLocationId, FileRef, LocationRegistry};
pub use search::SearchEngine;
pub use walk::PathFilter;

/// Optional backend-specific identity used to detect source replacement before
/// deleting a moved source. Backends without a stable identity return `None`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TransferSourceIdentity(pub String);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PreviewPolicy {
    #[default]
    Local,
    Remote,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum BackendKind {
    Local,
    OneDrive,
    Rclone,
    Ssh,
}

impl BackendKind {
    pub fn as_str(self) -> &'static str {
        match self {
            BackendKind::Local => "local",
            BackendKind::OneDrive => "onedrive",
            BackendKind::Rclone => "rclone",
            BackendKind::Ssh => "ssh",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "local" => Some(BackendKind::Local),
            "onedrive" | "od" => Some(BackendKind::OneDrive),
            "rclone" | "rc" => Some(BackendKind::Rclone),
            "ssh" => Some(BackendKind::Ssh),
            _ => None,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            BackendKind::Local => "Local",
            BackendKind::OneDrive => "OneDrive",
            BackendKind::Rclone => "rclone",
            BackendKind::Ssh => "SSH",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum BackendOperationKind {
    Copy,
    Move,
    Rename,
    Mkdir,
    Delete,
    Chmod,
    Chown,
}

impl BackendOperationKind {
    pub fn as_str(self) -> &'static str {
        match self {
            BackendOperationKind::Copy => "copy",
            BackendOperationKind::Move => "move",
            BackendOperationKind::Rename => "rename",
            BackendOperationKind::Mkdir => "mkdir",
            BackendOperationKind::Delete => "delete",
            BackendOperationKind::Chmod => "chmod",
            BackendOperationKind::Chown => "chown",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "copy" => Some(BackendOperationKind::Copy),
            "move" => Some(BackendOperationKind::Move),
            "rename" => Some(BackendOperationKind::Rename),
            "mkdir" => Some(BackendOperationKind::Mkdir),
            "delete" => Some(BackendOperationKind::Delete),
            "chmod" => Some(BackendOperationKind::Chmod),
            "chown" => Some(BackendOperationKind::Chown),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub struct BackendCapabilities {
    pub shell: bool,
    pub posix_metadata: bool,
    pub create_dir: bool,
    pub rename: bool,
    pub copy: bool,
    pub move_items: bool,
    pub recursive_delete: bool,
    pub chmod: bool,
    pub chown: bool,
    pub elevation: bool,
}

pub type ProgressCallback = Arc<dyn Fn(u64, u64, String) + Send + Sync>;

pub type BackendInstanceId = u64;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StorageLocation {
    pub backend_instance_id: BackendInstanceId,
    pub path: PathBuf,
    pub uri: String,
}

impl StorageLocation {
    pub fn new(
        backend_instance_id: BackendInstanceId,
        backend: &dyn StorageBackend,
        path: PathBuf,
    ) -> Result<Self> {
        let uri = backend.storage_uri(&path)?;
        Ok(Self {
            backend_instance_id,
            path,
            uri,
        })
    }
}

#[derive(Clone)]
pub struct OperationContext {
    pub cancel: CancellationToken,
    pub progress: Option<ProgressCallback>,
}

impl OperationContext {
    pub fn new(cancel: CancellationToken) -> Self {
        Self {
            cancel,
            progress: None,
        }
    }

    pub fn with_progress(cancel: CancellationToken, progress: ProgressCallback) -> Self {
        Self {
            cancel,
            progress: Some(progress),
        }
    }

    pub fn report(&self, current: u64, total: u64, message: impl Into<String>) {
        if let Some(callback) = &self.progress {
            callback(current, total, message.into());
        }
    }

    pub fn check_cancel(&self) -> Result<()> {
        if self.cancel.is_cancelled() {
            anyhow::bail!("Operation cancelled");
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub struct CopyOptions {
    pub overwrite: bool,
    pub recursive: bool,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct MoveOptions {
    pub overwrite: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FileOperationArgs {
    pub mode: Option<u32>,
    pub owner: Option<String>,
    pub group: Option<String>,
    pub recursive: bool,
    pub overwrite: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeleteTarget {
    pub file: FileRef,
    pub validation: Option<crate::core::duplicate::DuplicateValidation>,
}

#[derive(Debug, Clone)]
pub enum TaskData {
    Duplicates(Vec<crate::core::duplicate::DuplicateGroup>),
    Search(Vec<PathBuf>),
    FileOperation {
        operation: BackendOperationKind,
        completed: Vec<PathBuf>,
        skipped: Vec<PathBuf>,
        errors: Vec<(PathBuf, String)>,
    },
    Deleted {
        deleted: Vec<FileRef>,
        errors: Vec<(FileRef, String)>,
    },
    SmartMark {
        marks: Vec<FileRef>,
        target_paths: Vec<FileRef>,
    },
}

#[derive(Debug, Clone)]
pub enum ProgressUpdate {
    Started(String),
    Running {
        current: u64,
        total: u64,
        message: String,
    },
}

#[derive(Debug, Clone)]
pub struct FileMetadata {
    pub path: PathBuf,
    /// Optional display label for virtual/remote entries (for example
    /// `slug[Display Name]`). UI falls back to the path file name.
    pub display_name: Option<String>,
    pub size: u64,
    pub is_dir: bool,
    pub is_symlink: bool,
    pub modified: Option<chrono::DateTime<chrono::Utc>>,
    pub hash: Option<String>,
}

pub fn expand_path(path: &std::path::Path) -> PathBuf {
    let path_str = path.to_string_lossy();
    if path_str.starts_with('~') {
        if let Ok(home) = std::env::var("HOME") {
            return PathBuf::from(path_str.replacen('~', &home, 1));
        }
    }
    path.to_path_buf()
}

pub(crate) const SEARCH_CHUNK_SIZE: u64 = 256 * 1024;

pub(crate) fn search_window_contains(tail: &[u8], chunk: &[u8], needle: &[u8]) -> bool {
    if needle.is_empty() {
        return true;
    }
    if tail.is_empty() {
        return chunk.windows(needle.len()).any(|window| window == needle);
    }
    let mut combined = Vec::with_capacity(tail.len().saturating_add(chunk.len()));
    combined.extend_from_slice(tail);
    combined.extend_from_slice(chunk);
    combined
        .windows(needle.len())
        .any(|window| window == needle)
}

pub(crate) fn update_search_tail(tail: &mut Vec<u8>, chunk: &[u8], overlap: usize) {
    if overlap == 0 {
        tail.clear();
        return;
    }
    tail.extend_from_slice(chunk);
    if tail.len() > overlap {
        let drain = tail.len() - overlap;
        tail.drain(..drain);
    }
}

#[async_trait]
pub trait TransferWriteSession: Send {
    async fn write_chunk(&mut self, data: &[u8]) -> Result<()>;
    async fn set_mode(&mut self, _mode: u32) -> Result<()> {
        anyhow::bail!("Transfer mode preservation is not supported")
    }
    async fn finish(&mut self) -> Result<()>;
    async fn abort(&mut self);
}

/// Task-scoped transfer resources. A coordinator transfer creates one source
/// and one destination session and drops or closes them when the task ends,
/// so persistent handles and connections cannot outlive the operation.
#[async_trait]
pub trait TransferSession: Send {
    async fn read_range(
        &mut self,
        path: &PathBuf,
        offset: u64,
        length: u64,
        cancel: &CancellationToken,
    ) -> Result<Vec<u8>>;
    async fn begin_write(
        &mut self,
        path: &PathBuf,
        size: u64,
        cancel: &CancellationToken,
    ) -> Result<Box<dyn TransferWriteSession>>;
    async fn close(&mut self);
}

#[async_trait]
pub trait TransferOverwriteTarget: Send + Sync {
    async fn begin(self: Box<Self>) -> Result<Box<dyn TransferWriteSession>>;
    async fn begin_sized(self: Box<Self>, _size: u64) -> Result<Box<dyn TransferWriteSession>> {
        self.begin().await
    }
}

#[async_trait]
pub trait StorageBackend: Send + Sync {
    fn storage_uri(&self, _path: &std::path::Path) -> Result<String> {
        anyhow::bail!("This backend does not provide a canonical location URI")
    }
    fn preview_policy(&self) -> PreviewPolicy {
        PreviewPolicy::Local
    }
    /// Stable namespace for persistent caches and remote identity. Local keeps
    /// the empty scope for backward compatibility with existing cache rows.
    fn scope_id(&self) -> String {
        String::new()
    }
    /// Cache namespace for a specific path. Backends that expose multiple
    /// drives (for example OneDrive + SharePoint sites) override this.
    fn scope_id_for_path(&self, _path: &std::path::Path) -> String {
        self.scope_id()
    }
    /// Whether the local notify watcher can be used for this backend.
    fn supports_local_watch(&self) -> bool {
        false
    }
    /// Optional per-file size cap for keyword search reads.
    fn max_search_file_bytes(&self) -> Option<u64> {
        None
    }
    async fn list_directory(&self, path: &PathBuf) -> Result<Vec<FileMetadata>>;
    /// Enumerate transfer sources without silently omitting unreadable entries.
    async fn list_transfer_directory(&self, path: &PathBuf) -> Result<Vec<FileMetadata>> {
        self.list_directory(path).await
    }
    /// Cancellable directory listing used by the UI loading popup. Backends
    /// that own protocol sessions or child processes should override this to
    /// clean up safely when `cancel` fires. The default simply drops the
    /// in-flight future, which is safe for local filesystem and HTTP I/O.
    async fn list_directory_cancellable(
        &self,
        path: &PathBuf,
        cancel: CancellationToken,
    ) -> Result<Vec<FileMetadata>> {
        tokio::select! {
            result = self.list_directory(path) => result,
            _ = cancel.cancelled() => anyhow::bail!("Directory loading cancelled"),
        }
    }

    /// Cancellable streaming hash used by duplicate detection.
    async fn hash_file_cancellable(
        &self,
        path: &PathBuf,
        cancel: CancellationToken,
    ) -> Result<String> {
        if cancel.is_cancelled() {
            anyhow::bail!("Operation cancelled");
        }
        let hash = self.calculate_hash(path).await?;
        if cancel.is_cancelled() {
            anyhow::bail!("Operation cancelled");
        }
        Ok(hash)
    }

    /// Canonical content hash used for cross-backend duplicate grouping.
    /// Backends whose native hash is already BLAKE3 should override this;
    /// the default streams bounded range reads into BLAKE3.
    async fn canonical_hash_cancellable(
        &self,
        path: &PathBuf,
        cancel: CancellationToken,
    ) -> Result<ContentHash> {
        if cancel.is_cancelled() {
            anyhow::bail!("Operation cancelled");
        }
        let mut hasher = blake3::Hasher::new();
        let mut offset = 0u64;
        loop {
            if cancel.is_cancelled() {
                anyhow::bail!("Operation cancelled");
            }
            let chunk = self.read_range(path, offset, 256 * 1024).await?;
            if chunk.is_empty() {
                break;
            }
            hasher.update(&chunk);
            offset = offset.saturating_add(chunk.len() as u64);
        }
        if cancel.is_cancelled() {
            anyhow::bail!("Operation cancelled");
        }
        Ok(ContentHash::blake3(hasher.finalize().to_hex().to_string()))
    }

    /// Optional stable file identity for hardlink detection.
    async fn file_identity(&self, _path: &PathBuf) -> Result<Option<FileIdentity>> {
        Ok(None)
    }

    /// Search a file for a byte query without loading the entire file into memory.
    async fn file_contains(
        &self,
        path: &PathBuf,
        query: &str,
        cancel: &CancellationToken,
    ) -> Result<bool> {
        if query.is_empty() {
            return Ok(true);
        }
        let needle = query.as_bytes();
        let overlap = needle.len().saturating_sub(1);
        let mut tail = Vec::new();
        let mut offset = 0u64;
        loop {
            if cancel.is_cancelled() {
                anyhow::bail!("Operation cancelled");
            }
            let chunk = self.read_range(path, offset, SEARCH_CHUNK_SIZE).await?;
            if chunk.is_empty() {
                return Ok(false);
            }
            if search_window_contains(&tail, &chunk, needle) {
                return Ok(true);
            }
            update_search_tail(&mut tail, &chunk, overlap);
            offset = offset.saturating_add(chunk.len() as u64);
        }
    }
    async fn get_metadata(&self, path: &PathBuf) -> Result<FileMetadata>;
    /// Optional detailed metadata for the file-info popup. Backends that do
    /// not provide POSIX metadata fall back to the basic list metadata.
    async fn get_file_info(&self, path: &PathBuf) -> Result<FileInfo> {
        let meta = self.get_metadata(path).await?;
        Ok(FileInfo::from_metadata(&meta))
    }
    async fn calculate_hash(&self, path: &PathBuf) -> Result<String>;
    async fn read_file(&self, path: &PathBuf) -> Result<Vec<u8>>;
    async fn read_range(&self, path: &PathBuf, offset: u64, length: u64) -> Result<Vec<u8>>;
    async fn read_transfer_range(
        &self,
        path: &PathBuf,
        offset: u64,
        length: u64,
        cancel: &CancellationToken,
    ) -> Result<Vec<u8>> {
        if cancel.is_cancelled() {
            anyhow::bail!("Operation cancelled");
        }
        let data = self.read_range(path, offset, length).await?;
        if cancel.is_cancelled() {
            anyhow::bail!("Operation cancelled");
        }
        Ok(data)
    }
    /// Optional task-scoped transfer session. Backends that keep persistent
    /// transfer connections or handles override this so resources are bounded
    /// to one transfer task instead of the shared backend pool.
    fn begin_transfer_session(&self) -> Option<Box<dyn TransferSession>> {
        None
    }
    async fn transfer_metadata(&self, path: &PathBuf) -> Result<FileMetadata> {
        self.get_metadata(path).await
    }
    /// Optional identity snapshot used to ensure a moved source was not
    /// replaced between copying and deletion.
    async fn transfer_source_identity(
        &self,
        _path: &PathBuf,
    ) -> Result<Option<TransferSourceIdentity>> {
        Ok(None)
    }
    async fn write_file(&self, path: &PathBuf, data: &[u8]) -> Result<()>;
    /// Begin an exclusive, bounded-memory transfer write.
    fn supports_transfer_write(&self) -> bool {
        false
    }
    async fn begin_transfer_write(&self, _path: &PathBuf) -> Result<Box<dyn TransferWriteSession>> {
        anyhow::bail!("Streaming exclusive creation is not supported by this backend")
    }
    async fn begin_transfer_write_sized(
        &self,
        path: &PathBuf,
        _size: u64,
    ) -> Result<Box<dyn TransferWriteSession>> {
        self.begin_transfer_write(path).await
    }
    /// Prepare a pinned, no-follow overwrite, or return None if unsupported.
    async fn prepare_transfer_overwrite(
        &self,
        _path: &PathBuf,
    ) -> Result<Option<Box<dyn TransferOverwriteTarget>>> {
        Ok(None)
    }
    async fn create_transfer_directory(&self, path: &PathBuf) -> Result<()> {
        self.create_dir(path, false).await
    }
    async fn transfer_mode(&self, _path: &PathBuf) -> Result<u32> {
        anyhow::bail!("Transfer mode preservation is not supported")
    }
    async fn set_transfer_directory_mode(&self, _path: &PathBuf, _mode: u32) -> Result<()> {
        anyhow::bail!("Transfer mode preservation is not supported")
    }
    async fn read_transfer_symlink(&self, _path: &PathBuf) -> Result<PathBuf> {
        anyhow::bail!("Transfer symlink preservation is not supported")
    }
    async fn create_transfer_symlink(&self, _path: &PathBuf, _target: &PathBuf) -> Result<()> {
        anyhow::bail!("Transfer symlink preservation is not supported")
    }
    async fn delete_file(&self, path: &PathBuf) -> Result<()>;

    /// Stream a backend file into a local destination with a byte limit.
    /// Used by external previewers for remote files.
    async fn copy_to_local_file(
        &self,
        path: &PathBuf,
        dest: &std::path::Path,
        max_bytes: u64,
        cancel: &CancellationToken,
        progress: Option<ProgressCallback>,
    ) -> Result<u64> {
        if cancel.is_cancelled() {
            anyhow::bail!("Operation cancelled");
        }
        let meta = self.get_metadata(path).await?;
        if max_bytes > 0 && meta.size > max_bytes {
            anyhow::bail!(
                "File too large for external preview ({} > {} bytes)",
                meta.size,
                max_bytes
            );
        }
        use tokio::io::AsyncWriteExt;
        let mut file = tokio::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .open(dest)
            .await?;
        let mut offset = 0u64;
        loop {
            if cancel.is_cancelled() {
                anyhow::bail!("Operation cancelled");
            }
            let chunk = self.read_range(path, offset, 256 * 1024).await?;
            if chunk.is_empty() {
                break;
            }
            let next = offset.saturating_add(chunk.len() as u64);
            if max_bytes > 0 && next > max_bytes {
                anyhow::bail!("File exceeds external preview input limit");
            }
            file.write_all(&chunk).await?;
            offset = next;
            if let Some(progress) = &progress {
                progress(offset, meta.size, "Loading input".to_string());
            }
        }
        file.flush().await?;
        Ok(offset)
    }

    fn kind(&self) -> BackendKind {
        BackendKind::Local
    }

    fn capabilities(&self) -> BackendCapabilities {
        BackendCapabilities::default()
    }

    async fn create_dir(&self, _path: &PathBuf, _recursive: bool) -> Result<()> {
        anyhow::bail!("create_dir is not supported by this backend")
    }

    async fn rename_entry(&self, _from: &PathBuf, _to: &PathBuf, _overwrite: bool) -> Result<()> {
        anyhow::bail!("rename is not supported by this backend")
    }

    async fn delete_entry(
        &self,
        _path: &PathBuf,
        _recursive: bool,
        _ctx: &OperationContext,
    ) -> Result<()> {
        anyhow::bail!("delete_entry is not supported by this backend")
    }

    async fn copy_entry(
        &self,
        _src: &PathBuf,
        _dest: &PathBuf,
        _options: &CopyOptions,
        _ctx: &OperationContext,
    ) -> Result<()> {
        anyhow::bail!("copy is not supported by this backend")
    }

    async fn move_entry(
        &self,
        _src: &PathBuf,
        _dest: &PathBuf,
        _options: &MoveOptions,
        _ctx: &OperationContext,
    ) -> Result<()> {
        anyhow::bail!("move is not supported by this backend")
    }

    /// Attempt an atomic move that cannot replace the destination.
    /// Returns false without modifying either path if unavailable.
    async fn try_atomic_move_no_replace(
        &self,
        _src: &PathBuf,
        _dest: &PathBuf,
        _ctx: &OperationContext,
    ) -> Result<bool> {
        Ok(false)
    }

    async fn set_mode(
        &self,
        _path: &PathBuf,
        _mode: u32,
        _recursive: bool,
        _ctx: &OperationContext,
    ) -> Result<()> {
        anyhow::bail!("chmod is not supported by this backend")
    }

    async fn set_owner(
        &self,
        _path: &PathBuf,
        _owner: Option<&str>,
        _group: Option<&str>,
        _recursive: bool,
        _ctx: &OperationContext,
    ) -> Result<()> {
        anyhow::bail!("chown is not supported by this backend")
    }
}

pub(crate) fn backup_sibling_path(path: &std::path::Path) -> PathBuf {
    use std::sync::atomic::{AtomicU64, Ordering};
    static BACKUP_SEQ: AtomicU64 = AtomicU64::new(1);
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| std::path::Path::new("."));
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or(0);
    parent.join(format!(
        ".tmado-backup-{}-{}-{}",
        std::process::id(),
        nanos,
        BACKUP_SEQ.fetch_add(1, Ordering::Relaxed)
    ))
}

pub async fn copy_between_backends(
    src_backend: &dyn StorageBackend,
    src_path: &PathBuf,
    dest_backend: &dyn StorageBackend,
    dest_path: &PathBuf,
) -> Result<()> {
    let data = src_backend.read_file(src_path).await?;
    dest_backend.write_file(dest_path, &data).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::local::LocalBackend;
    use tempfile::tempdir;
    use tokio::fs;

    #[tokio::test]
    async fn test_copy_between_backends() -> Result<()> {
        let dir = tempdir()?;
        let source = dir.path().join("source.txt");
        let dest = dir.path().join("dest.txt");
        fs::write(&source, b"copy data").await?;
        let backend = LocalBackend;
        copy_between_backends(&backend, &source, &backend, &dest).await?;
        assert_eq!(fs::read(&dest).await?, b"copy data");
        Ok(())
    }

    #[test]
    fn test_backend_preview_policy() {
        use crate::core::rclone::RcloneBackend;
        assert_eq!(LocalBackend.preview_policy(), PreviewPolicy::Local);
        assert_eq!(
            RcloneBackend::new("remote".to_string()).preview_policy(),
            PreviewPolicy::Remote
        );
    }
}
