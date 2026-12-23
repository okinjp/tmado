pub mod local;
pub mod cache;
pub mod onedrive;
pub mod rclone;
pub mod ssh;
pub mod config;
pub mod terminal;
pub mod duplicate;
pub mod search;
pub mod action;
pub mod archive;
pub mod file_info;

use async_trait::async_trait;
use std::path::PathBuf;
use anyhow::Result;

// Re-exports for backward compatibility and ease of use
pub use duplicate::DuplicateDetector;
pub use search::SearchEngine;
pub use action::ActionRunner;
pub use file_info::{FileInfo, FileKind};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PreviewPolicy {
    #[default]
    Local,
    Remote,
}

#[derive(Debug, Clone)]
pub enum TaskData {
    Duplicates(Vec<(String, Vec<PathBuf>)>),
    Search(Vec<PathBuf>),
}

#[derive(Debug, Clone)]
pub enum ProgressUpdate {
    Started(String),
    Running { current: u64, total: u64, message: String },
}

#[derive(Debug, Clone)]
pub struct FileMetadata {
    pub path: PathBuf,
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

#[async_trait]
pub trait StorageBackend: Send + Sync {
    fn preview_policy(&self) -> PreviewPolicy {
        PreviewPolicy::Local
    }
    /// Stable namespace for persistent caches and remote identity. Local keeps
    /// the empty scope for backward compatibility with existing cache rows.
    fn scope_id(&self) -> String {
        String::new()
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
    async fn write_file(&self, path: &PathBuf, data: &[u8]) -> Result<()>;
    async fn delete_file(&self, path: &PathBuf) -> Result<()>;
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
        assert_eq!(RcloneBackend::new("remote".to_string()).preview_policy(), PreviewPolicy::Remote);
    }
}
