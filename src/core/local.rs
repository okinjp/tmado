use super::{FileMetadata, StorageBackend};
use anyhow::Result;
use async_trait::async_trait;
use std::path::PathBuf;
use tokio::fs;

pub struct LocalBackend;

#[async_trait]
impl StorageBackend for LocalBackend {
    fn supports_local_watch(&self) -> bool {
        true
    }

    async fn list_directory(&self, path: &PathBuf) -> Result<Vec<FileMetadata>> {
        log::debug!("Listing directory: {:?}", path);
        let mut entries = Vec::new();
        let mut read_dir = match fs::read_dir(path).await {
            Ok(rd) => rd,
            Err(e) => {
                log::error!("Failed to read directory {:?}: {}", path, e);
                return Err(e.into());
            }
        };

        while let Some(entry) = match read_dir.next_entry().await {
            Ok(e) => e,
            Err(e) => {
                log::error!("next_entry failed in {:?}: {}", path, e);
                return Err(e.into());
            }
        } {
            log::debug!("Processing entry: {:?}", entry.path());
            let metadata = match self.get_metadata(&entry.path()).await {
                Ok(m) => m,
                Err(e) => {
                    log::warn!("Skipping entry due to metadata error for {:?}: {}", entry.path(), e);
                    continue; // Skip instead of failing the whole listing
                }
            };
            entries.push(metadata);
        }

        Ok(entries)
    }

    async fn get_metadata(&self, path: &PathBuf) -> Result<FileMetadata> {
        let metadata = match fs::symlink_metadata(path).await {
            Ok(m) => m,
            Err(e) => {
                log::error!("fs::symlink_metadata failed for {:?}: {}", path, e);
                return Err(e.into());
            }
        };
        let is_symlink = metadata.file_type().is_symlink();
        let is_dir = if is_symlink {
            // For symlinks, we might want to know if the target is a directory
            fs::metadata(path).await.map(|m| m.is_dir()).unwrap_or(false)
        } else {
            metadata.is_dir()
        };
        let size = metadata.len();
        let modified = metadata.modified().ok().map(|t| t.into());

        Ok(FileMetadata {
            path: path.clone(),
            size,
            is_dir,
            is_symlink,
            modified,
            hash: None,
        })
    }

    async fn calculate_hash(&self, path: &PathBuf) -> Result<String> {
        let content = fs::read(path).await?;
        let hash = blake3::hash(&content).to_string();
        Ok(hash)
    }

    async fn read_file(&self, path: &PathBuf) -> Result<Vec<u8>> {
        Ok(fs::read(path).await?)
    }

    async fn read_range(&self, path: &PathBuf, offset: u64, length: u64) -> Result<Vec<u8>> {
        use tokio::io::{AsyncReadExt, AsyncSeekExt};
        let mut file = fs::File::open(path).await?;
        file.seek(std::io::SeekFrom::Start(offset)).await?;
        let mut buffer = vec![0; length as usize];
        let n = file.read(&mut buffer).await?;
        buffer.truncate(n);
        Ok(buffer)
    }

    async fn write_file(&self, path: &PathBuf, data: &[u8]) -> Result<()> {
        fs::write(path, data).await?;
        Ok(())
    }

    async fn delete_file(&self, path: &PathBuf) -> Result<()> {
        fs::remove_file(path).await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;
    use tokio::io::AsyncWriteExt;

    #[tokio::test]
    async fn test_local_backend_list_directory() -> Result<()> {
        let dir = tempdir()?;
        let file_path = dir.path().join("test.txt");
        let mut file = fs::File::create(&file_path).await?;
        file.write_all(b"hello").await?;

        let backend = LocalBackend;
        let entries = backend.list_directory(&dir.path().to_path_buf()).await?;

        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].path, file_path);
        assert_eq!(entries[0].size, 5);
        assert!(!entries[0].is_dir);
        assert!(!entries[0].is_symlink);

        Ok(())
    }

    #[tokio::test]
    async fn test_local_backend_file_operations() -> Result<()> {
        let dir = tempdir()?;
        let file_path = dir.path().join("ops.txt");
        let backend = LocalBackend;
        backend.write_file(&file_path, b"0123456789").await?;
        let meta = backend.get_metadata(&file_path).await?;
        assert_eq!(meta.size, 10);
        assert!(!meta.is_dir);
        assert_eq!(backend.read_range(&file_path, 2, 4).await?, b"2345");
        backend.delete_file(&file_path).await?;
        assert!(!file_path.exists());
        Ok(())
    }

    #[tokio::test]
    async fn test_local_backend_calculate_hash() -> Result<()> {
        let dir = tempdir()?;
        let file_path = dir.path().join("test_hash.txt");
        {
            let mut file = fs::File::create(&file_path).await?;
            file.write_all(b"hello").await?;
            file.flush().await?;
        }

        let backend = LocalBackend;
        let hash = backend.calculate_hash(&file_path).await?;
        assert_eq!(hash, blake3::hash(b"hello").to_string());

        Ok(())
    }
}
