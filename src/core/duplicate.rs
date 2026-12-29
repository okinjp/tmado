use crate::core::config::DuplicateConfig;
use crate::core::walk::{walk_files, FileVisitor, PathFilter};
use crate::core::{
    cache::Cache, ContentHash, DeleteTarget, FileIdentity, FileLocationId, FileMetadata, FileRef,
    ProgressUpdate, StorageBackend,
};
use anyhow::Result;
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use futures::stream::{self, StreamExt};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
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

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DuplicateEntry {
    pub file: FileRef,
    pub modified: Option<DateTime<Utc>>,
    pub identity: Option<FileIdentity>,
    pub display_name: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DuplicateGroup {
    pub hash: ContentHash,
    pub size: u64,
    pub entries: Vec<DuplicateEntry>,
}

impl DuplicateGroup {
    pub fn reclaimable_bytes(&self) -> u64 {
        self.size
            .saturating_mul(self.entries.len().saturating_sub(1) as u64)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DuplicateValidation {
    pub group_hash: ContentHash,
    pub size: u64,
    pub modified: Option<DateTime<Utc>>,
    pub identity: Option<FileIdentity>,
}

impl DuplicateValidation {
    pub fn from_group_entry(group: &DuplicateGroup, entry: &DuplicateEntry) -> Self {
        Self {
            group_hash: group.hash.clone(),
            size: group.size,
            modified: entry.modified,
            identity: entry.identity,
        }
    }

    pub fn matches_metadata(&self, meta: &FileMetadata, identity: Option<FileIdentity>) -> bool {
        !meta.is_dir
            && !meta.is_symlink
            && meta.size == self.size
            && meta.modified == self.modified
            && identity == self.identity
    }
}

/// Revalidate a duplicate deletion target before removing it. Metadata
/// mismatches always block deletion; `verify_hash` additionally re-reads the
/// content and compares its canonical BLAKE3 hash with the scan result.
pub async fn validate_delete_target(
    backend: &dyn StorageBackend,
    target: &DeleteTarget,
    verify_hash: bool,
    cancel: CancellationToken,
) -> Result<()> {
    let Some(validation) = &target.validation else {
        return Ok(());
    };
    if cancel.is_cancelled() {
        anyhow::bail!("Operation cancelled");
    }
    let current = backend.get_metadata(&target.file.path).await?;
    let identity = backend.file_identity(&target.file.path).await?;
    if !validation.matches_metadata(&current, identity) {
        anyhow::bail!("file changed since duplicate scan");
    }
    if verify_hash {
        let hash = backend
            .canonical_hash_cancellable(&target.file.path, cancel)
            .await?;
        if hash != validation.group_hash {
            anyhow::bail!("content changed since duplicate scan");
        }
    }
    Ok(())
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

struct CollectVisitor {
    files: Vec<FileMetadata>,
    progress_tx: Option<mpsc::UnboundedSender<ProgressUpdate>>,
    scanned: u64,
}

#[async_trait]
impl FileVisitor for CollectVisitor {
    async fn visit_file(&mut self, _path: &PathBuf, meta: &FileMetadata) -> Result<()> {
        self.files.push(meta.clone());
        self.scanned += 1;
        if let Some(tx) = &self.progress_tx {
            if self.scanned % 10 == 0 {
                let _ = tx.send(ProgressUpdate::Running {
                    current: self.scanned,
                    total: 0,
                    message: format!("Found {} files", self.scanned),
                });
            }
        }
        Ok(())
    }
}

struct HashedCandidate {
    meta: FileMetadata,
    identity: Option<FileIdentity>,
    scope_id: String,
    hash: ContentHash,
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
        backend: Arc<dyn StorageBackend>,
        location: FileLocationId,
        root: &Path,
        options: &DuplicateConfig,
        progress_tx: Option<mpsc::UnboundedSender<ProgressUpdate>>,
        cancel_token: CancellationToken,
    ) -> Result<Vec<DuplicateGroup>> {
        let filter = PathFilter::from_duplicate_config(options)?;
        if let Some(ref tx) = progress_tx {
            let _ = tx.send(ProgressUpdate::Started("Scanning files...".to_string()));
        }
        let mut visitor = CollectVisitor {
            files: Vec::new(),
            progress_tx: progress_tx.clone(),
            scanned: 0,
        };
        walk_files(backend.as_ref(), root, &filter, &cancel_token, &mut visitor).await?;
        if cancel_token.is_cancelled() {
            return Ok(Vec::new());
        }

        let mut size_map: HashMap<u64, Vec<FileMetadata>> = HashMap::new();
        for meta in visitor.files {
            size_map.entry(meta.size).or_default().push(meta);
        }

        let mut candidates: Vec<(FileMetadata, Option<FileIdentity>, String)> = Vec::new();
        for (_size, entries) in size_map {
            if entries.len() < 2 {
                continue;
            }
            let mut seen_identities = HashSet::new();
            let mut group_candidates = Vec::new();
            for entry in entries {
                if cancel_token.is_cancelled() {
                    return Ok(Vec::new());
                }
                let identity = match backend.file_identity(&entry.path).await {
                    Ok(identity) => identity,
                    Err(error) => {
                        log::warn!(
                            "Duplicate scan skipped identity for {:?}: {}",
                            entry.path,
                            error
                        );
                        None
                    }
                };
                if let Some(identity) = identity {
                    if !seen_identities.insert(identity) {
                        continue;
                    }
                }
                let scope_id = backend.scope_id_for_path(&entry.path);
                group_candidates.push((entry, identity, scope_id));
            }
            if group_candidates.len() >= 2 {
                candidates.extend(group_candidates);
            }
        }

        let total_candidates = candidates.len() as u64;
        if total_candidates > 0 {
            if let Some(ref tx) = progress_tx {
                let _ = tx.send(ProgressUpdate::Running {
                    current: 0,
                    total: total_candidates,
                    message: format!("Hashing files (0/{})", total_candidates),
                });
            }
        }
        let done = Arc::new(AtomicU64::new(0));
        let concurrency = options.hash_concurrency.max(1);
        let cache = &self.cache;
        let cancel = cancel_token.clone();
        let progress_for_hash = progress_tx.clone();
        let hashed: Vec<HashedCandidate> = stream::iter(candidates.into_iter().map(
            |(listing_meta, identity, scope_id)| {
                let backend = Arc::clone(&backend);
                let cancel = cancel.clone();
                let cache = cache;
                let progress_for_hash = progress_for_hash.clone();
                let done = Arc::clone(&done);
                async move {
                    if cancel.is_cancelled() {
                        return None;
                    }
                    let path = listing_meta.path.clone();
                    let current = match backend.get_metadata(&path).await {
                        Ok(meta) => meta,
                        Err(error) => {
                            log::warn!("Duplicate scan skipped metadata for {:?}: {}", path, error);
                            return None;
                        }
                    };
                    let mut hash_value = cache.get_hash_scoped_algorithm(
                        &scope_id,
                        &path,
                        current.size,
                        current.modified,
                        "blake3",
                    );
                    if hash_value.is_none() {
                        let hash = match backend
                            .canonical_hash_cancellable(&path, cancel.clone())
                            .await
                        {
                            Ok(hash) => hash,
                            Err(error) => {
                                if cancel.is_cancelled() {
                                    return None;
                                }
                                log::warn!("Duplicate scan skipped {:?}: {}", path, error);
                                return None;
                            }
                        };
                        let after = match backend.get_metadata(&path).await {
                            Ok(after) => after,
                            Err(error) => {
                                log::warn!(
                                    "Duplicate scan skipped metadata after hashing {:?}: {}",
                                    path,
                                    error
                                );
                                return None;
                            }
                        };
                        if current.size != after.size || current.modified != after.modified {
                            log::warn!(
                                "Duplicate scan skipped {:?}: file changed while hashing",
                                path
                            );
                            return None;
                        }
                        cache.update_hash_scoped_algorithm(
                            &scope_id,
                            &path,
                            current.size,
                            current.modified,
                            hash.algorithm.label(),
                            &hash.value,
                        );
                        hash_value = Some(hash.value);
                    }
                    let finished = done.fetch_add(1, Ordering::Relaxed) + 1;
                    if let Some(tx) = &progress_for_hash {
                        if finished == total_candidates || finished % 10 == 0 {
                            let _ = tx.send(ProgressUpdate::Running {
                                current: finished,
                                total: total_candidates,
                                message: format!(
                                    "Hashing files ({}/{})",
                                    finished, total_candidates
                                ),
                            });
                        }
                    }
                    hash_value.map(|value| HashedCandidate {
                        meta: current,
                        identity,
                        scope_id,
                        hash: ContentHash::blake3(value),
                    })
                }
            },
        ))
        .buffer_unordered(concurrency)
        .filter_map(|item| async move { item })
        .collect()
        .await;
        if cancel_token.is_cancelled() {
            return Ok(Vec::new());
        }

        let mut grouped: HashMap<(u64, String), (u64, ContentHash, Vec<DuplicateEntry>)> =
            HashMap::new();
        for item in hashed {
            let key = (item.meta.size, item.hash.value.clone());
            let file = FileRef {
                location,
                scope_id: item.scope_id,
                path: item.meta.path.clone(),
            };
            let entry = DuplicateEntry {
                file,
                modified: item.meta.modified,
                identity: item.identity,
                display_name: item.meta.display_name.clone(),
            };
            grouped
                .entry(key)
                .or_insert_with(|| (item.meta.size, item.hash, Vec::new()))
                .2
                .push(entry);
        }

        let mut groups: Vec<DuplicateGroup> = grouped
            .into_values()
            .filter_map(|(size, hash, mut entries)| {
                if entries.len() < 2 {
                    return None;
                }
                entries.sort_by(|a, b| a.file.path.cmp(&b.file.path));
                Some(DuplicateGroup {
                    hash,
                    size,
                    entries,
                })
            })
            .collect();
        groups.sort_by(|a, b| {
            b.entries
                .len()
                .cmp(&a.entries.len())
                .then_with(|| a.hash.value.cmp(&b.hash.value))
        });
        Ok(groups)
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

    fn duplicate_config() -> DuplicateConfig {
        DuplicateConfig::default()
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
        let backend: Arc<dyn StorageBackend> = Arc::new(LocalBackend);

        let file1 = dir.path().join("file1.txt");
        let file2 = dir.path().join("file2.txt");
        let file3 = dir.path().join("file3.txt");

        fs::write(&file1, b"duplicate content").await?;
        fs::write(&file2, b"duplicate content").await?;
        fs::write(&file3, b"unique content").await?;

        let duplicates = detector
            .find_duplicates(
                Arc::clone(&backend),
                1,
                dir.path(),
                &duplicate_config(),
                None,
                CancellationToken::new(),
            )
            .await?;

        assert_eq!(duplicates.len(), 1);
        assert_eq!(duplicates[0].entries.len(), 2);
        assert_eq!(duplicates[0].size, b"duplicate content".len() as u64);
        assert_eq!(
            duplicates[0].reclaimable_bytes(),
            b"duplicate content".len() as u64
        );
        Ok(())
    }

    #[tokio::test]
    async fn test_duplicate_detector_filters_and_zero_byte() -> Result<()> {
        let dir = tempdir()?;
        let cache = Cache::new(&dir.path().join("cache.db"))?;
        let detector = DuplicateDetector::new(cache);
        let backend: Arc<dyn StorageBackend> = Arc::new(LocalBackend);
        fs::write(dir.path().join("a.txt"), b"same").await?;
        fs::write(dir.path().join("b.txt"), b"same").await?;
        fs::write(dir.path().join(".a.txt"), b"same").await?;
        fs::write(dir.path().join("empty1"), b"").await?;
        fs::write(dir.path().join("empty2"), b"").await?;
        fs::write(dir.path().join("skip.tmp"), b"same").await?;

        let groups = detector
            .find_duplicates(
                Arc::clone(&backend),
                1,
                dir.path(),
                &duplicate_config(),
                None,
                CancellationToken::new(),
            )
            .await?;
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].entries.len(), 3); // a.txt, b.txt, skip.tmp
        assert!(groups[0]
            .entries
            .iter()
            .all(|entry| entry.file.path.file_name().unwrap() != ".a.txt"));

        let mut exclude = duplicate_config();
        exclude.exclude_globs = vec!["*.tmp".into()];
        let groups = detector
            .find_duplicates(
                Arc::clone(&backend),
                1,
                dir.path(),
                &exclude,
                None,
                CancellationToken::new(),
            )
            .await?;
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].entries.len(), 2);

        let mut include_empty = duplicate_config();
        include_empty.min_size = 0;
        let groups = detector
            .find_duplicates(
                backend,
                1,
                dir.path(),
                &include_empty,
                None,
                CancellationToken::new(),
            )
            .await?;
        assert!(groups
            .iter()
            .any(|group| group.size == 0 && group.entries.len() == 2));
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_duplicate_detector_collapses_hardlinks() -> Result<()> {
        let dir = tempdir()?;
        let cache = Cache::new(&dir.path().join("cache.db"))?;
        let detector = DuplicateDetector::new(cache);
        let backend: Arc<dyn StorageBackend> = Arc::new(LocalBackend);
        let a = dir.path().join("a.txt");
        let b = dir.path().join("b.txt");
        fs::write(&a, b"same").await?;
        std::fs::hard_link(&a, &b)?;
        let groups = detector
            .find_duplicates(
                Arc::clone(&backend),
                1,
                dir.path(),
                &duplicate_config(),
                None,
                CancellationToken::new(),
            )
            .await?;
        assert!(groups.is_empty());
        let c = dir.path().join("c.txt");
        fs::write(&c, b"same").await?;
        let groups = detector
            .find_duplicates(
                backend,
                1,
                dir.path(),
                &duplicate_config(),
                None,
                CancellationToken::new(),
            )
            .await?;
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].entries.len(), 2);
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_duplicate_detector_skips_symlink_dirs() -> Result<()> {
        let dir = tempdir()?;
        let cache = Cache::new(&dir.path().join("cache.db"))?;
        let detector = DuplicateDetector::new(cache);
        let backend: Arc<dyn StorageBackend> = Arc::new(LocalBackend);

        let sub = dir.path().join("sub");
        fs::create_dir(&sub).await?;
        fs::write(dir.path().join("a.txt"), b"dup").await?;
        fs::write(sub.join("b.txt"), b"dup").await?;
        std::os::unix::fs::symlink(dir.path(), sub.join("loop"))?;

        let duplicates = detector
            .find_duplicates(
                Arc::clone(&backend),
                1,
                dir.path(),
                &duplicate_config(),
                None,
                CancellationToken::new(),
            )
            .await?;

        assert_eq!(duplicates.len(), 1);
        assert_eq!(duplicates[0].entries.len(), 2);
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_duplicate_detector_skips_symlink_files() -> Result<()> {
        let dir = tempdir()?;
        let cache = Cache::new(&dir.path().join("cache.db"))?;
        let detector = DuplicateDetector::new(cache);
        let backend: Arc<dyn StorageBackend> = Arc::new(LocalBackend);
        let file1 = dir.path().join("file1.txt");
        let link = dir.path().join("link.txt");
        fs::write(&file1, b"same").await?;
        std::os::unix::fs::symlink(&file1, &link)?;
        let duplicates = detector
            .find_duplicates(
                backend,
                1,
                dir.path(),
                &duplicate_config(),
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
        let cache = Cache::new(&dir.path().join("cache.db"))?;
        let detector = DuplicateDetector::new(cache);
        let backend: Arc<dyn StorageBackend> = Arc::new(LocalBackend);
        fs::write(dir.path().join("a.txt"), b"same").await?;
        fs::write(dir.path().join("b.txt"), b"same").await?;
        let cancel = CancellationToken::new();
        cancel.cancel();
        let duplicates = detector
            .find_duplicates(backend, 1, dir.path(), &duplicate_config(), None, cancel)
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
        async fn list_directory(&self, path: &PathBuf) -> Result<Vec<FileMetadata>> {
            LocalBackend.list_directory(path).await
        }

        async fn get_metadata(&self, path: &PathBuf) -> Result<FileMetadata> {
            LocalBackend.get_metadata(path).await
        }

        async fn calculate_hash(&self, path: &PathBuf) -> Result<String> {
            LocalBackend.calculate_hash(path).await
        }

        async fn canonical_hash_cancellable(
            &self,
            path: &PathBuf,
            cancel: CancellationToken,
        ) -> Result<ContentHash> {
            let hash = LocalBackend
                .canonical_hash_cancellable(path, cancel)
                .await?;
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
        let backend: Arc<dyn StorageBackend> = Arc::new(MutatingBackend {
            target: file1,
            changed: AtomicBool::new(false),
        });
        let duplicates = detector
            .find_duplicates(
                backend,
                1,
                dir.path(),
                &duplicate_config(),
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
    #[tokio::test]
    async fn test_validate_delete_target_checks_metadata_and_optional_hash() -> Result<()> {
        let dir = tempdir()?;
        let file = dir.path().join("a.txt");
        let other = dir.path().join("b.txt");
        fs::write(&file, b"same").await?;
        fs::write(&other, b"same").await?;
        let cache = Cache::new(&dir.path().join("cache.db"))?;
        let detector = DuplicateDetector::new(cache);
        let backend: Arc<dyn StorageBackend> = Arc::new(LocalBackend);
        let groups = detector
            .find_duplicates(
                Arc::clone(&backend),
                1,
                dir.path(),
                &duplicate_config(),
                None,
                CancellationToken::new(),
            )
            .await?;
        let group = &groups[0];
        let entry = group
            .entries
            .iter()
            .find(|entry| entry.file.path == file)
            .unwrap()
            .clone();
        let target = DeleteTarget {
            file: entry.file.clone(),
            validation: Some(DuplicateValidation::from_group_entry(group, &entry)),
        };
        validate_delete_target(backend.as_ref(), &target, true, CancellationToken::new()).await?;

        // Same size and timestamp: metadata-only validation still accepts the
        // file, while verify_hash detects the altered content.
        let original_mtime = std::fs::metadata(&file)?.modified()?;
        fs::write(&file, b"zzzz").await?;
        std::fs::File::options()
            .write(true)
            .open(&file)?
            .set_modified(original_mtime)?;
        validate_delete_target(backend.as_ref(), &target, false, CancellationToken::new()).await?;
        let error =
            validate_delete_target(backend.as_ref(), &target, true, CancellationToken::new())
                .await
                .unwrap_err();
        assert!(error.to_string().contains("content changed"));
        assert!(
            validate_delete_target(backend.as_ref(), &target, false, CancellationToken::new(),)
                .await
                .is_ok()
        );

        // A size or timestamp change is always rejected.
        fs::write(&file, b"zzzzz").await?;
        let error =
            validate_delete_target(backend.as_ref(), &target, false, CancellationToken::new())
                .await
                .unwrap_err();
        assert!(error.to_string().contains("file changed"));
        Ok(())
    }
}
