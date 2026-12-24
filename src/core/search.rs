use crate::core::{ProgressUpdate, StorageBackend};
use anyhow::Result;
use std::path::PathBuf;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

pub struct SearchEngine;

impl SearchEngine {
    pub async fn search(
        backend: &dyn StorageBackend,
        root: &PathBuf,
        query: &str,
        progress_tx: Option<mpsc::UnboundedSender<ProgressUpdate>>,
        cancel_token: CancellationToken,
    ) -> Result<Vec<PathBuf>> {
        let max_file_bytes = backend.max_search_file_bytes();
        let mut results = Vec::new();
        let mut stack = vec![root.clone()];
        let mut scanned = 0;

        if let Some(ref tx) = progress_tx {
            let _ = tx.send(ProgressUpdate::Started(format!(
                "Searching for '{}'...",
                query
            )));
        }

        while let Some(current_path) = stack.pop() {
            if cancel_token.is_cancelled() {
                return Ok(Vec::new());
            }
            let entries = backend.list_directory(&current_path).await?;
            for entry in entries {
                if entry.is_dir {
                    if !entry.is_symlink {
                        stack.push(entry.path);
                    }
                } else {
                    scanned += 1;
                    if scanned % 20 == 0 {
                        if let Some(ref tx) = progress_tx {
                            let _ = tx.send(ProgressUpdate::Running {
                                current: scanned,
                                total: 0,
                                message: format!("Searching... ({} files scanned)", scanned),
                            });
                        }
                    }

                    if entry.is_symlink {
                        continue;
                    }
                    if max_file_bytes
                        .map(|limit| limit > 0 && entry.size > limit)
                        .unwrap_or(false)
                    {
                        continue;
                    }
                    match backend
                        .file_contains(&entry.path, query, &cancel_token)
                        .await
                    {
                        Ok(true) => results.push(entry.path),
                        Ok(false) => {}
                        Err(error) => {
                            log::debug!("Search skipped {:?}: {}", entry.path, error);
                        }
                    }
                    if cancel_token.is_cancelled() {
                        return Ok(results);
                    }
                }
            }
        }

        Ok(results)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::local::LocalBackend;
    use tempfile::tempdir;
    use tokio::fs;

    #[tokio::test]
    async fn test_search_engine_finds_match() -> Result<()> {
        let dir = tempdir()?;
        let backend = LocalBackend;
        fs::write(dir.path().join("a.txt"), b"find me").await?;
        fs::write(dir.path().join("b.txt"), b"other").await?;
        let results = SearchEngine::search(
            &backend,
            &dir.path().to_path_buf(),
            "find me",
            None,
            CancellationToken::new(),
        )
        .await?;
        assert_eq!(results.len(), 1);
        assert!(results[0].ends_with("a.txt"));
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_search_engine_skips_symlink_dirs() -> Result<()> {
        let dir = tempdir()?;
        let backend = LocalBackend;
        let sub = dir.path().join("sub");
        fs::create_dir(&sub).await?;
        fs::write(dir.path().join("a.txt"), b"needle").await?;
        fs::write(sub.join("b.txt"), b"other").await?;
        std::os::unix::fs::symlink(dir.path(), sub.join("loop"))?;

        let (tx, _rx) = mpsc::unbounded_channel();
        let results = SearchEngine::search(
            &backend,
            &dir.path().to_path_buf(),
            "needle",
            Some(tx),
            CancellationToken::new(),
        )
        .await?;

        assert_eq!(results.len(), 1);
        assert!(results[0].ends_with("a.txt"));
        Ok(())
    }
    #[tokio::test]
    async fn test_search_engine_matches_across_chunk_boundary() -> Result<()> {
        let dir = tempdir()?;
        let backend = LocalBackend;
        let chunk = crate::core::SEARCH_CHUNK_SIZE as usize;
        let mut content = vec![b'a'; chunk * 2];
        let needle = b"needle-across-boundary";
        let start = chunk - 5;
        content[start..start + needle.len()].copy_from_slice(needle);
        fs::write(dir.path().join("boundary.txt"), &content).await?;
        let results = SearchEngine::search(
            &backend,
            &dir.path().to_path_buf(),
            "needle-across-boundary",
            None,
            CancellationToken::new(),
        )
        .await?;
        assert_eq!(results.len(), 1);
        assert!(results[0].ends_with("boundary.txt"));
        Ok(())
    }

    #[tokio::test]
    async fn test_search_engine_cancellation_and_binary_bytes() -> Result<()> {
        let dir = tempdir()?;
        let backend = LocalBackend;
        fs::write(dir.path().join("binary.bin"), b"\xff\xfehello\x00world\xff").await?;
        let cancel = CancellationToken::new();
        cancel.cancel();
        let results =
            SearchEngine::search(&backend, &dir.path().to_path_buf(), "hello", None, cancel)
                .await?;
        assert!(results.is_empty());

        let results = SearchEngine::search(
            &backend,
            &dir.path().to_path_buf(),
            "hello",
            None,
            CancellationToken::new(),
        )
        .await?;
        assert_eq!(results.len(), 1);
        Ok(())
    }
}
