use crate::core::{cache::Cache, ProgressUpdate, StorageBackend};
use anyhow::Result;
use std::collections::HashMap;
use std::path::PathBuf;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

pub struct DuplicateDetector {
    cache: Cache,
}

impl DuplicateDetector {
    pub fn new(cache: Cache) -> Self {
        Self { cache }
    }

    pub async fn find_duplicates(
        &self,
        backend: &dyn StorageBackend,
        root: &PathBuf,
        progress_tx: Option<mpsc::UnboundedSender<ProgressUpdate>>,
        cancel_token: CancellationToken,
    ) -> Result<HashMap<String, Vec<PathBuf>>> {
        let mut size_map: HashMap<u64, Vec<PathBuf>> = HashMap::new();
        let mut duplicates: HashMap<String, Vec<PathBuf>> = HashMap::new();

        if let Some(ref tx) = progress_tx {
            let _ = tx.send(ProgressUpdate::Started("Scanning files...".to_string()));
        }

        let mut stack = vec![root.clone()];
        let mut file_count = 0;
        while let Some(current_path) = stack.pop() {
            if cancel_token.is_cancelled() {
                return Ok(HashMap::new());
            }
            let entries = backend.list_directory(&current_path).await?;
            for entry in entries {
                if entry.is_dir {
                    // Do not descend into symlinked directories: it can create
                    // traversal loops (e.g. a symlink pointing to an ancestor).
                    if !entry.is_symlink {
                        stack.push(entry.path);
                    }
                } else if !entry.is_symlink {
                    file_count += 1;
                    size_map.entry(entry.size).or_default().push(entry.path);
                    if let Some(ref tx) = progress_tx {
                        if file_count % 10 == 0 {
                            let _ = tx.send(ProgressUpdate::Running {
                                current: file_count,
                                total: 0,
                                message: format!("Found {} files", file_count),
                            });
                        }
                    }
                }
            }
        }

        let potential_dupes: Vec<_> = size_map.iter().filter(|(_, p)| p.len() > 1).collect();
        let total_potential = potential_dupes.len() as u64;
        let mut processed = 0;

        for (_size, paths) in potential_dupes {
            if cancel_token.is_cancelled() {
                return Ok(HashMap::new());
            }
            processed += 1;
            if let Some(ref tx) = progress_tx {
                let _ = tx.send(ProgressUpdate::Running {
                    current: processed,
                    total: total_potential,
                    message: format!("Hashing files (Group {}/{})", processed, total_potential),
                });
            }

            for path in paths {
                if cancel_token.is_cancelled() {
                    return Ok(HashMap::new());
                }
                let scope = backend.scope_id_for_path(path);
                let meta = match backend.get_metadata(path).await {
                    Ok(meta) => meta,
                    Err(error) => {
                        log::warn!("Duplicate scan skipped metadata for {:?}: {}", path, error);
                        continue;
                    }
                };
                let hash = if let Some(cached_hash) =
                    self.cache
                        .get_hash_scoped(&scope, path, meta.size, meta.modified)
                {
                    cached_hash
                } else {
                    let new_hash = match backend
                        .hash_file_cancellable(path, cancel_token.clone())
                        .await
                    {
                        Ok(hash) => hash,
                        Err(error) => {
                            if cancel_token.is_cancelled() {
                                return Ok(HashMap::new());
                            }
                            log::warn!("Duplicate scan skipped {:?}: {}", path, error);
                            continue;
                        }
                    };
                    self.cache.update_hash_scoped(
                        &scope,
                        path,
                        meta.size,
                        meta.modified,
                        &new_hash,
                    );
                    new_hash
                };
                duplicates.entry(hash).or_default().push(path.clone());
            }
        }

        duplicates.retain(|_, p| p.len() > 1);
        Ok(duplicates)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::local::LocalBackend;
    use tempfile::tempdir;
    use tokio::fs;

    #[tokio::test]
    async fn test_duplicate_detector() -> Result<()> {
        let dir = tempdir()?;
        let db_path = dir.path().join("cache.db");
        let cache = Cache::new(&db_path)?;
        let detector = DuplicateDetector::new(cache);
        let backend = LocalBackend;

        let file1 = dir.path().join("file1.txt");
        let file2 = dir.path().join("file2.txt");
        let file3 = dir.path().join("file3.txt");

        fs::write(&file1, b"duplicate content").await?;
        fs::write(&file2, b"duplicate content").await?;
        fs::write(&file3, b"unique content").await?;

        let duplicates = detector
            .find_duplicates(
                &backend,
                &dir.path().to_path_buf(),
                None,
                CancellationToken::new(),
            )
            .await?;

        assert_eq!(duplicates.len(), 1);
        let paths = duplicates.values().next().unwrap();
        assert_eq!(paths.len(), 2);
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_duplicate_detector_skips_symlink_dirs() -> Result<()> {
        let dir = tempdir()?;
        let db_path = dir.path().join("cache.db");
        let cache = Cache::new(&db_path)?;
        let detector = DuplicateDetector::new(cache);
        let backend = LocalBackend;

        let sub = dir.path().join("sub");
        fs::create_dir(&sub).await?;
        fs::write(dir.path().join("a.txt"), b"dup").await?;
        fs::write(sub.join("b.txt"), b"dup").await?;
        std::os::unix::fs::symlink(dir.path(), sub.join("loop"))?;

        let duplicates = detector
            .find_duplicates(
                &backend,
                &dir.path().to_path_buf(),
                None,
                CancellationToken::new(),
            )
            .await?;

        assert_eq!(duplicates.len(), 1);
        assert_eq!(duplicates.values().next().unwrap().len(), 2);
        Ok(())
    }
    #[cfg(unix)]
    #[tokio::test]
    async fn test_duplicate_detector_skips_symlink_files() -> Result<()> {
        let dir = tempdir()?;
        let db_path = dir.path().join("cache.db");
        let cache = Cache::new(&db_path)?;
        let detector = DuplicateDetector::new(cache);
        let backend = LocalBackend;
        let file1 = dir.path().join("file1.txt");
        let link = dir.path().join("link.txt");
        fs::write(&file1, b"same").await?;
        std::os::unix::fs::symlink(&file1, &link)?;
        let duplicates = detector
            .find_duplicates(
                &backend,
                &dir.path().to_path_buf(),
                None,
                CancellationToken::new(),
            )
            .await?;
        assert!(duplicates.is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn test_duplicate_detector_cancellation() -> Result<()> {
        let dir = tempdir()?;
        let db_path = dir.path().join("cache.db");
        let cache = Cache::new(&db_path)?;
        let detector = DuplicateDetector::new(cache);
        let backend = LocalBackend;
        fs::write(dir.path().join("a.txt"), b"same").await?;
        fs::write(dir.path().join("b.txt"), b"same").await?;
        let cancel = CancellationToken::new();
        cancel.cancel();
        let duplicates = detector
            .find_duplicates(&backend, &dir.path().to_path_buf(), None, cancel)
            .await?;
        assert!(duplicates.is_empty());
        Ok(())
    }
}
