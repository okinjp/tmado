use anyhow::Result;
use rusqlite::{params, Connection};
use std::path::PathBuf;
use chrono::{DateTime, Utc};
use std::sync::{Arc, Mutex};

pub struct Cache {
    conn: Arc<Mutex<Connection>>,
}

impl Cache {
    pub fn new(db_path: &PathBuf) -> Result<Self> {
        let conn = Connection::open(db_path)?;
        conn.execute(
            "CREATE TABLE IF NOT EXISTS file_metadata (
                path TEXT PRIMARY KEY,
                size INTEGER NOT NULL,
                modified TEXT,
                hash TEXT
            )",
            [],
        )?;
        Ok(Self { conn: Arc::new(Mutex::new(conn)) })
    }

    fn cache_key(scope: &str, path: &PathBuf) -> String {
        let path = path.to_string_lossy();
        if scope.is_empty() {
            path.to_string()
        } else {
            format!("{}:{}", scope, path)
        }
    }

    pub fn update_hash(&self, path: &PathBuf, size: u64, modified: Option<DateTime<Utc>>, hash: &str) -> Result<()> {
        self.update_hash_scoped("", path, size, modified, hash)
    }

    pub fn update_hash_scoped(&self, scope: &str, path: &PathBuf, size: u64, modified: Option<DateTime<Utc>>, hash: &str) -> Result<()> {
        let modified_str = modified.map(|m| m.to_rfc3339());
        let key = Self::cache_key(scope, path);
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT OR REPLACE INTO file_metadata (path, size, modified, hash)
             VALUES (?1, ?2, ?3, ?4)",
            params![key, size, modified_str, hash],
        )?;
        Ok(())
    }

    pub fn get_hash(&self, path: &PathBuf, size: u64, modified: Option<DateTime<Utc>>) -> Result<Option<String>> {
        self.get_hash_scoped("", path, size, modified)
    }

    pub fn get_hash_scoped(&self, scope: &str, path: &PathBuf, size: u64, modified: Option<DateTime<Utc>>) -> Result<Option<String>> {
        let modified_str = modified.map(|m| m.to_rfc3339());
        let key = Self::cache_key(scope, path);
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT hash FROM file_metadata WHERE path = ?1 AND size = ?2 AND modified = ?3",
        )?;
        let mut rows = stmt.query(params![key, size, modified_str])?;

        if let Some(row) = rows.next()? {
            Ok(Some(row.get(0)?))
        } else {
            Ok(None)
        }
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
        assert!(cache.get_hash(&path, 10, Some(modified))?.is_none());
        cache.update_hash(&path, 10, Some(modified), "abc")?;
        assert_eq!(cache.get_hash(&path, 10, Some(modified))?.as_deref(), Some("abc"));
        assert!(cache.get_hash(&path, 11, Some(modified))?.is_none());
        cache.update_hash_scoped("ssh://alice@host:22", &path, 10, Some(modified), "remote")?;
        assert_eq!(cache.get_hash_scoped("ssh://alice@host:22", &path, 10, Some(modified))?.as_deref(), Some("remote"));
        assert_eq!(cache.get_hash(&path, 10, Some(modified))?.as_deref(), Some("abc"));
        Ok(())
    }
}
