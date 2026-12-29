use anyhow::Result;
use chrono::{DateTime, Utc};
use rusqlite::{params, Connection, OptionalExtension};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

const SCHEMA_VERSION: i64 = 2;
const PRUNE_WRITE_INTERVAL: u64 = 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CacheLimits {
    /// Maximum number of cached hash rows. 0 disables the entry cap.
    pub max_entries: usize,
    /// Delete entries unused for this many days. 0 disables expiry.
    pub max_age_days: u64,
}

impl Default for CacheLimits {
    fn default() -> Self {
        Self {
            max_entries: 100_000,
            max_age_days: 90,
        }
    }
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct PruneStats {
    pub expired: usize,
    pub evicted: usize,
}

impl PruneStats {
    pub fn total(&self) -> usize {
        self.expired + self.evicted
    }
}

pub struct Cache {
    conn: Option<Arc<Mutex<Connection>>>,
    limits: CacheLimits,
    disabled: AtomicBool,
    writes_since_prune: AtomicU64,
}

impl Cache {
    pub fn new(db_path: &Path) -> Result<Self> {
        Self::new_with_limits(db_path, CacheLimits::default())
    }

    pub fn new_with_limits(db_path: &Path, limits: CacheLimits) -> Result<Self> {
        if let Some(parent) = db_path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
        {
            std::fs::create_dir_all(parent)?;
        }
        let conn = Connection::open(db_path)?;
        conn.busy_timeout(Duration::from_secs(2))?;
        Self::init_schema(&conn)?;
        let cache = Self {
            conn: Some(Arc::new(Mutex::new(conn))),
            limits,
            disabled: AtomicBool::new(false),
            writes_since_prune: AtomicU64::new(0),
        };
        match cache.prune_at(Utc::now().timestamp(), true) {
            Ok(stats) if stats.total() > 0 => {
                log::debug!(
                    "Cache startup cleanup removed {} entries ({} expired, {} evicted)",
                    stats.total(),
                    stats.expired,
                    stats.evicted
                );
            }
            Ok(_) => {}
            Err(error) => log::warn!("Cache startup cleanup failed: {}", error),
        }
        Ok(cache)
    }

    /// Open the cache and fall back to a disabled, no-op cache on any error.
    /// Caching is an optimization and must never prevent tmado from starting.
    pub fn open_or_disabled(db_path: &Path, limits: CacheLimits) -> Self {
        match Self::new_with_limits(db_path, limits) {
            Ok(cache) => cache,
            Err(error) => {
                log::warn!(
                    "Failed to open cache at {}: {}; continuing without persistent cache",
                    db_path.display(),
                    error
                );
                Self::disabled()
            }
        }
    }

    pub fn disabled() -> Self {
        Self {
            conn: None,
            limits: CacheLimits::default(),
            disabled: AtomicBool::new(true),
            writes_since_prune: AtomicU64::new(0),
        }
    }

    fn init_schema(conn: &Connection) -> Result<()> {
        let version: i64 = conn.pragma_query_value(None, "user_version", |row| row.get(0))?;
        if version != SCHEMA_VERSION {
            // Cache data is disposable; recreate the schema instead of migrating it.
            conn.execute_batch(
                "DROP TABLE IF EXISTS file_metadata;
                 CREATE TABLE file_metadata (
                    path TEXT PRIMARY KEY,
                    size INTEGER NOT NULL,
                    modified TEXT,
                    hash TEXT NOT NULL,
                    hash_algorithm TEXT NOT NULL,
                    last_used INTEGER NOT NULL
                 );
                 CREATE INDEX idx_file_metadata_last_used ON file_metadata(last_used);
                 PRAGMA user_version = 2;",
            )?;
            conn.execute_batch("VACUUM")?;
        }
        Ok(())
    }

    fn disable_after_error(&self, context: &str, error: &anyhow::Error) {
        if !self.disabled.swap(true, Ordering::SeqCst) {
            log::warn!(
                "Cache {} failed: {}; continuing without persistent cache",
                context,
                error
            );
        }
    }

    fn with_connection<T>(
        &self,
        context: &str,
        operation: impl FnOnce(&Connection) -> Result<T>,
    ) -> Option<T> {
        if self.disabled.load(Ordering::Relaxed) {
            return None;
        }
        let conn = self.conn.as_ref()?;
        let result = (|| -> Result<T> {
            let conn = conn
                .lock()
                .map_err(|_| anyhow::anyhow!("cache mutex poisoned"))?;
            operation(&conn)
        })();
        match result {
            Ok(value) => Some(value),
            Err(error) => {
                self.disable_after_error(context, &error);
                None
            }
        }
    }

    fn cache_key(scope: &str, path: &Path) -> String {
        let path = path.to_string_lossy();
        if scope.is_empty() {
            path.to_string()
        } else {
            format!("{}:{}", scope, path)
        }
    }

    pub fn update_hash(&self, path: &Path, size: u64, modified: Option<DateTime<Utc>>, hash: &str) {
        self.update_hash_scoped("", path, size, modified, hash);
    }

    pub fn update_hash_scoped(
        &self,
        scope: &str,
        path: &Path,
        size: u64,
        modified: Option<DateTime<Utc>>,
        hash: &str,
    ) {
        self.update_hash_scoped_algorithm(scope, path, size, modified, "blake3", hash);
    }

    pub fn update_hash_scoped_algorithm(
        &self,
        scope: &str,
        path: &Path,
        size: u64,
        modified: Option<DateTime<Utc>>,
        algorithm: &str,
        hash: &str,
    ) {
        let modified_str = modified.map(|m| m.to_rfc3339());
        let key = Self::cache_key(scope, path);
        let now = Utc::now().timestamp();
        let wrote = self
            .with_connection("write", |conn| {
                conn.execute(
                    "INSERT INTO file_metadata (path, size, modified, hash, hash_algorithm, last_used)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6)
                     ON CONFLICT(path) DO UPDATE SET
                        size = excluded.size,
                        modified = excluded.modified,
                        hash = excluded.hash,
                        hash_algorithm = excluded.hash_algorithm,
                        last_used = excluded.last_used",
                    params![key, size as i64, modified_str, hash, algorithm, now],
                )?;
                Ok(())
            })
            .is_some();
        if wrote {
            self.maybe_prune_periodically();
        }
    }

    pub fn get_hash(
        &self,
        path: &Path,
        size: u64,
        modified: Option<DateTime<Utc>>,
    ) -> Option<String> {
        self.get_hash_scoped("", path, size, modified)
    }

    pub fn get_hash_scoped(
        &self,
        scope: &str,
        path: &Path,
        size: u64,
        modified: Option<DateTime<Utc>>,
    ) -> Option<String> {
        self.get_hash_scoped_algorithm(scope, path, size, modified, "blake3")
    }

    pub fn get_hash_scoped_algorithm(
        &self,
        scope: &str,
        path: &Path,
        size: u64,
        modified: Option<DateTime<Utc>>,
        algorithm: &str,
    ) -> Option<String> {
        modified?;
        let modified_str = modified.map(|m| m.to_rfc3339());
        let key = Self::cache_key(scope, path);
        let now = Utc::now().timestamp();
        self.with_connection("read", |conn| {
            let hash: Option<String> = conn
                .query_row(
                    "SELECT hash FROM file_metadata
                     WHERE path = ?1 AND size = ?2 AND modified IS ?3 AND hash_algorithm = ?4",
                    params![key, size as i64, modified_str, algorithm],
                    |row| row.get(0),
                )
                .optional()?;
            if hash.is_some() {
                conn.execute(
                    "UPDATE file_metadata SET last_used = ?1
                     WHERE path = ?2 AND size = ?3 AND modified IS ?4 AND hash_algorithm = ?5",
                    params![now, key, size as i64, modified_str, algorithm],
                )?;
            }
            Ok(hash)
        })
        .flatten()
    }

    fn maybe_prune_periodically(&self) {
        if self.disabled.load(Ordering::Relaxed) {
            return;
        }
        if self.limits.max_entries == 0 && self.limits.max_age_days == 0 {
            return;
        }
        let writes = self.writes_since_prune.fetch_add(1, Ordering::Relaxed) + 1;
        if writes < PRUNE_WRITE_INTERVAL {
            return;
        }
        self.writes_since_prune.store(0, Ordering::Relaxed);
        match self.prune_at(Utc::now().timestamp(), false) {
            Ok(stats) if stats.total() > 0 => {
                log::debug!(
                    "Cache cleanup removed {} entries ({} expired, {} evicted)",
                    stats.total(),
                    stats.expired,
                    stats.evicted
                );
            }
            Ok(_) => {}
            Err(error) => self.disable_after_error("cleanup", &error),
        }
    }

    fn prune_at(&self, now: i64, vacuum: bool) -> Result<PruneStats> {
        if self.disabled.load(Ordering::Relaxed) {
            return Ok(PruneStats::default());
        }
        let Some(conn) = &self.conn else {
            return Ok(PruneStats::default());
        };
        let conn = conn
            .lock()
            .map_err(|_| anyhow::anyhow!("cache mutex poisoned"))?;
        Self::prune_connection(&conn, self.limits, now, vacuum)
    }

    fn prune_connection(
        conn: &Connection,
        limits: CacheLimits,
        now: i64,
        vacuum: bool,
    ) -> Result<PruneStats> {
        let mut stats = PruneStats::default();
        if limits.max_age_days > 0 {
            let age_seconds = (limits.max_age_days as i64).saturating_mul(86_400);
            let cutoff = now.saturating_sub(age_seconds);
            stats.expired = conn.execute(
                "DELETE FROM file_metadata WHERE last_used < ?1",
                params![cutoff],
            )?;
        }
        if limits.max_entries > 0 {
            let count: i64 =
                conn.query_row("SELECT COUNT(*) FROM file_metadata", [], |row| row.get(0))?;
            let excess = (count.max(0) as usize).saturating_sub(limits.max_entries);
            if excess > 0 {
                stats.evicted = conn.execute(
                    "DELETE FROM file_metadata WHERE path IN (
                        SELECT path FROM file_metadata
                        ORDER BY last_used ASC, path ASC
                        LIMIT ?1
                     )",
                    params![excess as i64],
                )?;
            }
        }
        if vacuum && stats.total() > 0 {
            conn.execute_batch("VACUUM")?;
        }
        Ok(stats)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn test_cache_hash_roundtrip_and_miss() -> Result<()> {
        let dir = tempdir()?;
        let db = dir.path().join("cache.db");
        let cache = Cache::new(&db)?;
        let path = dir.path().join("a.txt");
        let modified = Utc::now();
        assert!(cache.get_hash(&path, 10, Some(modified)).is_none());
        cache.update_hash(&path, 10, Some(modified), "abc");
        assert_eq!(
            cache.get_hash(&path, 10, Some(modified)).as_deref(),
            Some("abc")
        );
        assert!(cache.get_hash(&path, 11, Some(modified)).is_none());
        cache.update_hash_scoped("ssh://alice@host:22", &path, 10, Some(modified), "remote");
        assert_eq!(
            cache
                .get_hash_scoped("ssh://alice@host:22", &path, 10, Some(modified))
                .as_deref(),
            Some("remote")
        );
        assert_eq!(
            cache.get_hash(&path, 10, Some(modified)).as_deref(),
            Some("abc")
        );
        Ok(())
    }

    #[test]
    fn test_cache_does_not_reuse_hash_without_modified_timestamp() -> Result<()> {
        let dir = tempdir()?;
        let cache = Cache::new(&dir.path().join("cache.db"))?;
        let path = dir.path().join("a.txt");
        cache.update_hash(&path, 10, None, "abc");
        assert!(cache.get_hash(&path, 10, None).is_none());
        assert!(cache.get_hash(&path, 10, Some(Utc::now())).is_none());
        Ok(())
    }

    #[test]
    fn test_cache_replaces_old_schema_without_migration() -> Result<()> {
        let dir = tempdir()?;
        let db = dir.path().join("cache.db");
        {
            let conn = Connection::open(&db)?;
            conn.execute_batch(
                "CREATE TABLE file_metadata (
                    path TEXT PRIMARY KEY,
                    size INTEGER NOT NULL,
                    modified TEXT,
                    hash TEXT
                 );
                 INSERT INTO file_metadata (path, size, modified, hash)
                 VALUES ('old', 1, NULL, 'old-hash');",
            )?;
        }
        let cache = Cache::new(&db)?;
        assert!(cache.get_hash(Path::new("old"), 1, None).is_none());
        let path = dir.path().join("a.txt");
        let modified = Utc::now();
        cache.update_hash(&path, 10, Some(modified), "abc");
        assert_eq!(
            cache.get_hash(&path, 10, Some(modified)).as_deref(),
            Some("abc")
        );
        Ok(())
    }

    #[test]
    fn test_cache_prunes_expired_and_lru_entries() -> Result<()> {
        let dir = tempdir()?;
        let db = dir.path().join("cache.db");
        let cache = Cache::new_with_limits(
            &db,
            CacheLimits {
                max_entries: 2,
                max_age_days: 10,
            },
        )?;
        let now = Utc::now().timestamp();
        let modified = Utc::now();
        for (name, last_used) in [
            ("expired", now - 20 * 86_400),
            ("old", now - 300),
            ("new", now - 100),
        ] {
            let path = dir.path().join(name);
            cache.update_hash(&path, 1, Some(modified), name);
            let key = Cache::cache_key("", &path);
            let conn = cache.conn.as_ref().unwrap().lock().unwrap();
            conn.execute(
                "UPDATE file_metadata SET last_used = ?1 WHERE path = ?2",
                params![last_used, key],
            )?;
        }

        // Keep only the cap (not expired) to verify LRU eviction in isolation.
        let stats = Cache::prune_connection(
            &cache.conn.as_ref().unwrap().lock().unwrap(),
            CacheLimits {
                max_entries: 2,
                max_age_days: 0,
            },
            now,
            false,
        )?;
        assert_eq!(stats.expired, 0);
        assert_eq!(stats.evicted, 1);
        assert!(cache
            .get_hash(&dir.path().join("expired"), 1, Some(modified))
            .is_none());
        assert!(cache
            .get_hash(&dir.path().join("old"), 1, Some(modified))
            .is_some());
        assert!(cache
            .get_hash(&dir.path().join("new"), 1, Some(modified))
            .is_some());

        // Expiry removes entries older than max_age_days.
        {
            let conn = cache.conn.as_ref().unwrap().lock().unwrap();
            conn.execute(
                "UPDATE file_metadata SET last_used = ?1 WHERE path = ?2",
                params![
                    now - 20 * 86_400,
                    Cache::cache_key("", &dir.path().join("old"))
                ],
            )?;
        }
        let stats = cache.prune_at(now, false)?;
        assert_eq!(stats.expired, 1);
        assert_eq!(stats.evicted, 0);
        assert!(cache
            .get_hash(&dir.path().join("old"), 1, Some(modified))
            .is_none());
        Ok(())
    }

    #[test]
    fn test_cache_hit_refreshes_last_used() -> Result<()> {
        let dir = tempdir()?;
        let cache = Cache::new(&dir.path().join("cache.db"))?;
        let path = dir.path().join("a.txt");
        let modified = Utc::now();
        cache.update_hash(&path, 1, Some(modified), "abc");
        let key = Cache::cache_key("", &path);
        {
            let conn = cache.conn.as_ref().unwrap().lock().unwrap();
            conn.execute(
                "UPDATE file_metadata SET last_used = 1 WHERE path = ?1",
                params![key],
            )?;
        }
        assert_eq!(
            cache.get_hash(&path, 1, Some(modified)).as_deref(),
            Some("abc")
        );
        let conn = cache.conn.as_ref().unwrap().lock().unwrap();
        let last_used: i64 = conn.query_row(
            "SELECT last_used FROM file_metadata WHERE path = ?1",
            params![key],
            |row| row.get(0),
        )?;
        assert!(last_used > 1);
        Ok(())
    }

    #[test]
    fn test_open_or_disabled_falls_back_for_unusable_path() -> Result<()> {
        let dir = tempdir()?;
        let blocker = dir.path().join("not-a-directory");
        std::fs::write(&blocker, b"x")?;
        let db_path = blocker.join("cache.db");
        assert!(Cache::new(&db_path).is_err());
        let cache = Cache::open_or_disabled(&db_path, CacheLimits::default());
        let path = dir.path().join("a.txt");
        let modified = Utc::now();
        cache.update_hash(&path, 1, Some(modified), "abc");
        assert!(cache.get_hash(&path, 1, Some(modified)).is_none());
        Ok(())
    }
}
