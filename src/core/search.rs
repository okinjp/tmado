use std::path::PathBuf;
use anyhow::Result;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use crate::core::{StorageBackend, ProgressUpdate};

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
            let _ = tx.send(ProgressUpdate::Started(format!("Searching for '{}'...", query)));
        }

        while let Some(current_path) = stack.pop() {
            if cancel_token.is_cancelled() { return Ok(Vec::new()); }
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

                    if max_file_bytes.map(|limit| limit > 0 && entry.size > limit).unwrap_or(false) {
                        continue;
                    }
                    if let Ok(content) = backend.read_file(&entry.path).await {
                        let content_str = String::from_utf8_lossy(&content);
                        if content_str.contains(query) {
                            results.push(entry.path);
                        }
                    }
                    if cancel_token.is_cancelled() { return Ok(results); }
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
}
