use std::path::PathBuf;
use anyhow::Result;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use crate::core::{StorageBackend, ProgressUpdate, TaskData};

pub struct SearchEngine;

impl SearchEngine {
    pub async fn search(
        backend: &dyn StorageBackend,
        root: &PathBuf,
        query: &str,
        progress_tx: mpsc::Sender<ProgressUpdate>,
        cancel_token: CancellationToken,
    ) -> Result<Vec<PathBuf>> {
        let mut results = Vec::new();
        let mut stack = vec![root.clone()];
        let mut scanned = 0;

        let _ = progress_tx.send(ProgressUpdate::Started(format!("Searching for '{}'...", query))).await;

        while let Some(current_path) = stack.pop() {
            if cancel_token.is_cancelled() { return Ok(Vec::new()); }
            let entries = backend.list_directory(&current_path).await?;
            for entry in entries {
                if entry.is_dir {
                    stack.push(entry.path);
                } else {
                    scanned += 1;
                    if scanned % 20 == 0 {
                        let _ = progress_tx.send(ProgressUpdate::Running {
                            current: scanned,
                            total: 0,
                            message: format!("Searching... ({} files scanned)", scanned),
                        }).await;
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

        let _ = progress_tx.send(ProgressUpdate::Finished(
            format!("Found {} matches", results.len()),
            Some(TaskData::Search(results.clone()))
        )).await;
        Ok(results)
    }
}
