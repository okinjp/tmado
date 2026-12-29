use crate::core::walk::{walk_files, FileVisitor, PathFilter};
use crate::core::{FileMetadata, ProgressUpdate, StorageBackend};
use anyhow::Result;
use async_trait::async_trait;
use std::path::{Path, PathBuf};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

pub struct SearchEngine;

struct SearchVisitor<'a> {
    backend: &'a dyn StorageBackend,
    query: &'a str,
    max_file_bytes: Option<u64>,
    progress_tx: Option<mpsc::UnboundedSender<ProgressUpdate>>,
    cancel_token: CancellationToken,
    results: Vec<PathBuf>,
    scanned: u64,
}

#[async_trait]
impl FileVisitor for SearchVisitor<'_> {
    async fn visit_file(&mut self, path: &PathBuf, meta: &FileMetadata) -> Result<()> {
        self.scanned += 1;
        if self.scanned % 20 == 0 {
            if let Some(tx) = &self.progress_tx {
                let _ = tx.send(ProgressUpdate::Running {
                    current: self.scanned,
                    total: 0,
                    message: format!("Searching... ({} files scanned)", self.scanned),
                });
            }
        }
        if self
            .max_file_bytes
            .is_some_and(|limit| limit > 0 && meta.size > limit)
        {
            return Ok(());
        }
        match self
            .backend
            .file_contains(path, self.query, &self.cancel_token)
            .await
        {
            Ok(true) => self.results.push(path.clone()),
            Ok(false) => {}
            Err(error) => log::debug!("Search skipped {:?}: {}", path, error),
        }
        Ok(())
    }
}

impl SearchEngine {
    pub async fn search(
        backend: &dyn StorageBackend,
        root: &Path,
        query: &str,
        progress_tx: Option<mpsc::UnboundedSender<ProgressUpdate>>,
        cancel_token: CancellationToken,
    ) -> Result<Vec<PathBuf>> {
        if let Some(tx) = &progress_tx {
            let _ = tx.send(ProgressUpdate::Started(format!(
                "Searching for '{}'...",
                query
            )));
        }
        let mut visitor = SearchVisitor {
            backend,
            query,
            max_file_bytes: backend.max_search_file_bytes(),
            progress_tx,
            cancel_token: cancel_token.clone(),
            results: Vec::new(),
            scanned: 0,
        };
        let filter = PathFilter::allow_all();
        walk_files(backend, root, &filter, &cancel_token, &mut visitor).await?;
        Ok(visitor.results)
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
