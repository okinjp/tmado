pub mod local;
pub mod cache;
pub mod onedrive;
pub mod rclone;
pub mod config;
pub mod terminal;

use async_trait::async_trait;
use std::collections::HashMap;
use std::path::PathBuf;
use anyhow::Result;
use cache::Cache;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

#[derive(Debug, Clone)]
pub enum TaskData {
    Duplicates(Vec<(String, Vec<PathBuf>)>),
    Search(Vec<PathBuf>),
    Editor(PathBuf),
}

#[derive(Debug, Clone)]
pub enum ProgressUpdate {
    Started(String),
    Running { current: u64, total: u64, message: String },
    Finished(String, Option<TaskData>),
    Error(String),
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
    async fn list_directory(&self, path: &PathBuf) -> Result<Vec<FileMetadata>>;
    async fn get_metadata(&self, path: &PathBuf) -> Result<FileMetadata>;
    async fn calculate_hash(&self, path: &PathBuf) -> Result<String>;
    async fn read_file(&self, path: &PathBuf) -> Result<Vec<u8>>;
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
        progress_tx: Option<mpsc::Sender<ProgressUpdate>>,
        cancel_token: CancellationToken,
    ) -> Result<HashMap<String, Vec<PathBuf>>> {
        let mut size_map: HashMap<u64, Vec<PathBuf>> = HashMap::new();
        let mut duplicates: HashMap<String, Vec<PathBuf>> = HashMap::new();

        if let Some(ref tx) = progress_tx {
            let _ = tx.send(ProgressUpdate::Started("Scanning files...".to_string())).await;
        }

        let mut stack = vec![root.clone()];
        let mut file_count = 0;
        while let Some(current_path) = stack.pop() {
            if cancel_token.is_cancelled() { return Ok(HashMap::new()); }
            let entries = backend.list_directory(&current_path).await?;
            for entry in entries {
                if entry.is_dir {
                    // Do not descend into symlinked directories: it can create
                    // traversal loops (e.g. a symlink pointing to an ancestor).
                    if !entry.is_symlink {
                        stack.push(entry.path);
                    }
                } else {
                    file_count += 1;
                    size_map.entry(entry.size).or_default().push(entry.path);
                    if let Some(ref tx) = progress_tx {
                        if file_count % 10 == 0 {
                            let _ = tx.send(ProgressUpdate::Running {
                                current: file_count,
                                total: 0,
                                message: format!("Found {} files", file_count),
                            }).await;
                        }
                    }
                }
            }
        }

        let potential_dupes: Vec<_> = size_map.iter().filter(|(_, p)| p.len() > 1).collect();
        let total_potential = potential_dupes.len() as u64;
        let mut processed = 0;

        for (_size, paths) in potential_dupes {
            if cancel_token.is_cancelled() { return Ok(HashMap::new()); }
            processed += 1;
            if let Some(ref tx) = progress_tx {
                let _ = tx.send(ProgressUpdate::Running {
                    current: processed,
                    total: total_potential,
                    message: format!("Hashing files (Group {}/{})", processed, total_potential),
                }).await;
            }

            for path in paths {
                if cancel_token.is_cancelled() { return Ok(HashMap::new()); }
                let meta = backend.get_metadata(path).await?;
                let hash = if let Some(cached_hash) = self.cache.get_hash(path, meta.size, meta.modified)? {
                    cached_hash
                } else {
                    let new_hash = backend.calculate_hash(path).await?;
                    self.cache.update_hash(path, meta.size, meta.modified, &new_hash)?;
                    new_hash
                };
                duplicates.entry(hash).or_default().push(path.clone());
            }
        }

        duplicates.retain(|_, p| p.len() > 1);
        let res_vec: Vec<(String, Vec<PathBuf>)> = duplicates.clone().into_iter().collect();

        if let Some(ref tx) = progress_tx {
            let _ = tx.send(ProgressUpdate::Finished(
                format!("Found {} duplicate groups", duplicates.len()),
                Some(TaskData::Duplicates(res_vec))
            )).await;
        }

        Ok(duplicates)
    }
}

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
                    if !entry.is_symlink {
                        stack.push(entry.path);
                    }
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

pub struct ActionRunner;

impl ActionRunner {
    pub fn get_placeholders(template: &str) -> Vec<(usize, String)> {
        let mut placeholders = Vec::new();
        let re = regex::Regex::new(r"\{(\d+)(?::([^}]+))?\}").unwrap();
        for cap in re.captures_iter(template) {
            let idx = cap[1].parse::<usize>().unwrap();
            if idx > 0 {
                let hint = cap.get(2).map(|m| m.as_str().to_string()).unwrap_or_else(|| format!("Argument {}", idx));
                placeholders.push((idx, hint));
            }
        }
        placeholders.sort_by_key(|p| p.0);
        placeholders.dedup_by_key(|p| p.0);
        placeholders
    }

    pub fn format_command(template: &str, selected: &[PathBuf], args: &[String]) -> String {
        let mut cmd = template.to_string();
        
        let paths_str = selected.iter()
            .map(|p| format!("\"{}\"", p.display()))
            .collect::<Vec<_>>()
            .join(" ");
        
        cmd = regex::Regex::new(r"\{0\}").unwrap().replace_all(&cmd, &paths_str).to_string();
        
        for (i, arg) in args.iter().enumerate() {
            let pattern = format!(r"\{{{}(?::[^}}]+)?\}}", i + 1);
            let re = regex::Regex::new(&pattern).unwrap();
            cmd = re.replace_all(&cmd, arg).to_string();
        }
        
        cmd
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use super::local::LocalBackend;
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

        let duplicates = detector.find_duplicates(&backend, &dir.path().to_path_buf(), None, CancellationToken::new()).await?;

        assert_eq!(duplicates.len(), 1);
        let paths = duplicates.values().next().unwrap();
        assert_eq!(paths.len(), 2);
        Ok(())
    }

    #[test]
    fn test_action_runner_format() {
        let template = "cp {0} {1}";
        let selected = vec![PathBuf::from("a.txt"), PathBuf::from("b.txt")];
        let args = vec!["/tmp".to_string()];
        let result = ActionRunner::format_command(template, &selected, &args);
        assert_eq!(result, "cp \"a.txt\" \"b.txt\" /tmp");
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
            .find_duplicates(&backend, &dir.path().to_path_buf(), None, CancellationToken::new())
            .await?;

        assert_eq!(duplicates.len(), 1);
        assert_eq!(duplicates.values().next().unwrap().len(), 2);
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

        let (tx, _rx) = mpsc::channel(10);
        let results = SearchEngine::search(
            &backend,
            &dir.path().to_path_buf(),
            "needle",
            tx,
            CancellationToken::new(),
        )
        .await?;

        assert_eq!(results.len(), 1);
        assert!(results[0].ends_with("a.txt"));
        Ok(())
    }
}
