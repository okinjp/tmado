use crate::core::{cache::Cache, ProgressUpdate, StorageBackend};
use anyhow::Result;
use chrono::{DateTime, Utc};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use unicode_width::UnicodeWidthStr;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SmartMarkCriterion {
    KeepNewest,
    KeepOldest,
    KeepLongestPath,
    KeepShortestPath,
}

impl SmartMarkCriterion {
    pub fn label(self) -> &'static str {
        match self {
            SmartMarkCriterion::KeepNewest => "keep newest",
            SmartMarkCriterion::KeepOldest => "keep oldest",
            SmartMarkCriterion::KeepLongestPath => "keep longest path",
            SmartMarkCriterion::KeepShortestPath => "keep shortest path",
        }
    }

    pub fn needs_modified(self) -> bool {
        matches!(
            self,
            SmartMarkCriterion::KeepNewest | SmartMarkCriterion::KeepOldest
        )
    }
}

fn path_display_width(path: &Path) -> usize {
    UnicodeWidthStr::width(path.to_string_lossy().as_ref())
}

fn choose_smart_mark_keeper<'a>(
    paths: &'a [PathBuf],
    criterion: SmartMarkCriterion,
    modified: &HashMap<PathBuf, Option<DateTime<Utc>>>,
) -> Option<&'a PathBuf> {
    let use_modified = criterion.needs_modified()
        && paths.iter().all(|path| {
            modified
                .get(path)
                .and_then(|value| value.as_ref())
                .is_some()
        });
    let mut candidates: Vec<&PathBuf> = paths.iter().collect();
    candidates.sort_by(|a, b| {
        let ordering = if use_modified {
            let modified_a = modified
                .get(a.as_path())
                .and_then(|value| value.as_ref())
                .copied();
            let modified_b = modified
                .get(b.as_path())
                .and_then(|value| value.as_ref())
                .copied();
            match criterion {
                SmartMarkCriterion::KeepNewest => modified_b.cmp(&modified_a),
                SmartMarkCriterion::KeepOldest => modified_a.cmp(&modified_b),
                _ => std::cmp::Ordering::Equal,
            }
        } else if criterion == SmartMarkCriterion::KeepLongestPath {
            path_display_width(b).cmp(&path_display_width(a))
        } else {
            path_display_width(a).cmp(&path_display_width(b))
        };
        ordering
            .then_with(|| path_display_width(a).cmp(&path_display_width(b)))
            .then_with(|| a.cmp(b))
    });
    candidates.first().copied()
}

/// Choose one keeper per group and return all other paths as SmartMark
/// targets. Groups with fewer than two paths are ignored. For newest/oldest
/// criteria, if any path lacks a modified timestamp the group falls back to
/// the deterministic path order used by the path-length criteria.
pub fn select_smart_mark_marks(
    groups: &[Vec<PathBuf>],
    criterion: SmartMarkCriterion,
    modified: &HashMap<PathBuf, Option<DateTime<Utc>>>,
) -> Vec<PathBuf> {
    let mut marks = Vec::new();
    for group in groups {
        if group.len() < 2 {
            continue;
        }
        let Some(keeper) = choose_smart_mark_keeper(group, criterion, modified) else {
            continue;
        };
        marks.extend(group.iter().filter(|path| *path != keeper).cloned());
    }
    marks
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

            'paths: for path in paths {
                if cancel_token.is_cancelled() {
                    return Ok(HashMap::new());
                }
                let scope = backend.scope_id_for_path(path);
                for attempt in 0..2 {
                    let meta = match backend.get_metadata(path).await {
                        Ok(meta) => meta,
                        Err(error) => {
                            log::warn!("Duplicate scan skipped metadata for {:?}: {}", path, error);
                            continue 'paths;
                        }
                    };
                    if let Some(cached_hash) =
                        self.cache
                            .get_hash_scoped(&scope, path, meta.size, meta.modified)
                    {
                        duplicates
                            .entry(cached_hash)
                            .or_default()
                            .push(path.clone());
                        continue 'paths;
                    }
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
                            continue 'paths;
                        }
                    };
                    let after = match backend.get_metadata(path).await {
                        Ok(after) => after,
                        Err(error) => {
                            if attempt == 1 {
                                log::warn!(
                                    "Duplicate scan skipped metadata after hashing {:?}: {}",
                                    path,
                                    error
                                );
                            }
                            continue;
                        }
                    };
                    if meta.size == after.size && meta.modified == after.modified {
                        self.cache.update_hash_scoped(
                            &scope,
                            path,
                            meta.size,
                            meta.modified,
                            &new_hash,
                        );
                        duplicates.entry(new_hash).or_default().push(path.clone());
                        continue 'paths;
                    }
                    if attempt == 1 {
                        log::warn!(
                            "Duplicate scan skipped {:?}: file changed while hashing",
                            path
                        );
                    }
                }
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
    use async_trait::async_trait;
    use std::sync::atomic::{AtomicBool, Ordering};
    use tempfile::tempdir;
    use tokio::fs;

    fn modified_at(seconds: i64) -> Option<DateTime<Utc>> {
        DateTime::from_timestamp(seconds, 0)
    }

    #[test]
    fn smart_mark_selects_one_keeper_per_group() {
        let groups = vec![
            vec![PathBuf::from("/a/older.txt"), PathBuf::from("/a/newer.txt")],
            vec![
                PathBuf::from("/b/newest.txt"),
                PathBuf::from("/b/oldest.txt"),
            ],
        ];
        let mut modified = HashMap::new();
        modified.insert(PathBuf::from("/a/older.txt"), modified_at(10));
        modified.insert(PathBuf::from("/a/newer.txt"), modified_at(20));
        modified.insert(PathBuf::from("/b/newest.txt"), modified_at(30));
        modified.insert(PathBuf::from("/b/oldest.txt"), modified_at(5));

        let marks = select_smart_mark_marks(&groups, SmartMarkCriterion::KeepNewest, &modified);
        assert_eq!(
            marks,
            vec![
                PathBuf::from("/a/older.txt"),
                PathBuf::from("/b/oldest.txt"),
            ]
        );
        let marks = select_smart_mark_marks(&groups, SmartMarkCriterion::KeepOldest, &modified);
        assert_eq!(
            marks,
            vec![
                PathBuf::from("/a/newer.txt"),
                PathBuf::from("/b/newest.txt"),
            ]
        );
    }

    #[test]
    fn smart_mark_path_length_and_tie_breaks() {
        let paths = vec![
            PathBuf::from("/a/b/c.txt"),
            PathBuf::from("/a/c.txt"),
            PathBuf::from("/a/d.txt"),
        ];
        let groups = vec![paths.clone()];
        let modified = HashMap::new();

        let longest =
            select_smart_mark_marks(&groups, SmartMarkCriterion::KeepLongestPath, &modified);
        assert!(!longest.contains(&PathBuf::from("/a/b/c.txt")));
        assert_eq!(longest.len(), 2);

        let shortest =
            select_smart_mark_marks(&groups, SmartMarkCriterion::KeepShortestPath, &modified);
        // Equal length path tie-break keeps the lexicographically first path.
        assert!(!shortest.contains(&PathBuf::from("/a/c.txt")));
        assert!(shortest.contains(&PathBuf::from("/a/b/c.txt")));
        assert!(shortest.contains(&PathBuf::from("/a/d.txt")));
    }

    #[test]
    fn smart_mark_missing_modified_falls_back_to_path_order() {
        let groups = vec![vec![
            PathBuf::from("/a/long/name.txt"),
            PathBuf::from("/a/x.txt"),
        ]];
        let mut modified = HashMap::new();
        modified.insert(PathBuf::from("/a/long/name.txt"), modified_at(100));
        modified.insert(PathBuf::from("/a/x.txt"), None);

        let newest = select_smart_mark_marks(&groups, SmartMarkCriterion::KeepNewest, &modified);
        let oldest = select_smart_mark_marks(&groups, SmartMarkCriterion::KeepOldest, &modified);
        assert_eq!(newest, vec![PathBuf::from("/a/long/name.txt")]);
        assert_eq!(oldest, vec![PathBuf::from("/a/long/name.txt")]);
    }

    #[test]
    fn smart_mark_skips_single_file_groups() {
        let groups = vec![vec![PathBuf::from("/only/one.txt")]];
        let marks =
            select_smart_mark_marks(&groups, SmartMarkCriterion::KeepNewest, &HashMap::new());
        assert!(marks.is_empty());
    }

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

    struct MutatingBackend {
        target: PathBuf,
        changed: AtomicBool,
    }

    #[async_trait]
    impl StorageBackend for MutatingBackend {
        async fn list_directory(&self, path: &PathBuf) -> Result<Vec<crate::core::FileMetadata>> {
            LocalBackend.list_directory(path).await
        }

        async fn get_metadata(&self, path: &PathBuf) -> Result<crate::core::FileMetadata> {
            LocalBackend.get_metadata(path).await
        }

        async fn calculate_hash(&self, path: &PathBuf) -> Result<String> {
            LocalBackend.calculate_hash(path).await
        }

        async fn hash_file_cancellable(
            &self,
            path: &PathBuf,
            cancel: CancellationToken,
        ) -> Result<String> {
            let hash = LocalBackend.hash_file_cancellable(path, cancel).await?;
            if path == &self.target && !self.changed.swap(true, Ordering::SeqCst) {
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                fs::write(path, b"zzzz").await?;
            }
            Ok(hash)
        }

        async fn read_file(&self, path: &PathBuf) -> Result<Vec<u8>> {
            LocalBackend.read_file(path).await
        }

        async fn read_range(&self, path: &PathBuf, offset: u64, length: u64) -> Result<Vec<u8>> {
            LocalBackend.read_range(path, offset, length).await
        }

        async fn write_file(&self, path: &PathBuf, data: &[u8]) -> Result<()> {
            LocalBackend.write_file(path, data).await
        }

        async fn delete_file(&self, path: &PathBuf) -> Result<()> {
            LocalBackend.delete_file(path).await
        }
    }

    #[tokio::test]
    async fn test_duplicate_detector_discards_hash_when_file_changes() -> Result<()> {
        let dir = tempdir()?;
        let file1 = dir.path().join("a.txt");
        let file2 = dir.path().join("b.txt");
        fs::write(&file1, b"aaaa").await?;
        fs::write(&file2, b"aaaa").await?;
        let cache = Cache::new(&dir.path().join("cache.db"))?;
        let detector = DuplicateDetector::new(cache);
        let backend = MutatingBackend {
            target: file1,
            changed: AtomicBool::new(false),
        };
        let duplicates = detector
            .find_duplicates(
                &backend,
                &dir.path().to_path_buf(),
                None,
                CancellationToken::new(),
            )
            .await?;
        assert!(
            duplicates.is_empty(),
            "changed file must not be reported from the old hash: {duplicates:?}"
        );
        Ok(())
    }
}
