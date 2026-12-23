use super::{FileMetadata, StorageBackend};
use anyhow::{Result, anyhow};
use async_trait::async_trait;
use std::path::PathBuf;
use tokio::process::Command;
use serde::Deserialize;

pub struct RcloneBackend {
    remote: String,
}

impl RcloneBackend {
    pub fn new(remote: String) -> Self {
        Self { remote }
    }

    fn full_path(&self, path: &std::path::Path) -> String {
        let path_str = path.to_string_lossy();
        if path_str.is_empty() || path_str == "." || path_str == "/" {
            format!("{}:", self.remote)
        } else {
            format!("{}:{}", self.remote, path_str)
        }
    }

    fn parse_lsjson(output: &str, base_path: &PathBuf) -> Result<Vec<FileMetadata>> {
        let items: Vec<RcloneItem> = serde_json::from_str(output)?;
        let mut entries = Vec::new();
        for item in items {
            entries.push(FileMetadata {
                path: base_path.join(&item.name),
                size: if item.is_dir { 0 } else { item.size.max(0) as u64 },
                is_dir: item.is_dir,
                is_symlink: false,
                modified: item.mod_time,
                hash: item.hashes.values().next().cloned(),
            });
        }
        Ok(entries)
    }

    async fn run_rclone(&self, args: &[&str]) -> Result<String> {
        let output = Command::new("rclone")
            .args(args)
            .output()
            .await?;
        
        if output.status.success() {
            Ok(String::from_utf8_lossy(&output.stdout).to_string())
        } else {
            let err = String::from_utf8_lossy(&output.stderr);
            Err(anyhow!("rclone failed: {}", err))
        }
    }
}

#[async_trait]
impl StorageBackend for RcloneBackend {
    fn preview_policy(&self) -> super::PreviewPolicy {
        super::PreviewPolicy::Remote
    }

    fn scope_id(&self) -> String {
        format!("rc://{}", self.remote)
    }

    async fn list_directory(&self, path: &PathBuf) -> Result<Vec<FileMetadata>> {
        let full_path = self.full_path(path);
        let output = self.run_rclone(&["lsjson", "--hash", &full_path]).await?;
        Self::parse_lsjson(&output, path)
    }

    async fn get_metadata(&self, path: &PathBuf) -> Result<FileMetadata> {
        let parent = path.parent().unwrap_or_else(|| std::path::Path::new(""));
        let entries = self.list_directory(&parent.to_path_buf()).await?;
        entries.into_iter()
            .find(|e| {
                e.path.file_name() == path.file_name()
            })
            .ok_or_else(|| anyhow!("File not found in rclone: {:?}", path))
    }

    async fn calculate_hash(&self, path: &PathBuf) -> Result<String> {
        let meta = self.get_metadata(path).await?;
        meta.hash.ok_or_else(|| anyhow!("No hash available from rclone for {:?}", path))
    }

    async fn read_file(&self, path: &PathBuf) -> Result<Vec<u8>> {
        let full_path = format!("{}:{}", self.remote, path.to_string_lossy());
        let output = Command::new("rclone")
            .args(["cat", &full_path])
            .output()
            .await?;
        
        if output.status.success() {
            Ok(output.stdout)
        } else {
            let err = String::from_utf8_lossy(&output.stderr);
            Err(anyhow!("rclone cat failed: {}", err))
        }
    }

    async fn read_range(&self, path: &PathBuf, offset: u64, length: u64) -> Result<Vec<u8>> {
        let full_path = format!("{}:{}", self.remote, path.to_string_lossy());
        let offset_str = offset.to_string();
        let count_str = length.to_string();
        let output = Command::new("rclone")
            .args(["cat", "--offset", &offset_str, "--count", &count_str, &full_path])
            .output()
            .await?;
        if output.status.success() {
            Ok(output.stdout)
        } else {
            let err = String::from_utf8_lossy(&output.stderr);
            Err(anyhow!("rclone cat range failed: {}", err))
        }
    }

    async fn write_file(&self, path: &PathBuf, data: &[u8]) -> Result<()> {
        let full_path = format!("{}:{}", self.remote, path.to_string_lossy());
        let mut child = Command::new("rclone")
            .args(["rcat", &full_path])
            .stdin(std::process::Stdio::piped())
            .spawn()?;
        
        use tokio::io::AsyncWriteExt;
        let mut stdin = child.stdin.take().unwrap();
        stdin.write_all(data).await?;
        stdin.flush().await?;
        drop(stdin);

        let status = child.wait().await?;
        if status.success() {
            Ok(())
        } else {
            Err(anyhow!("rclone rcat failed (status: {})", status))
        }
    }

    async fn delete_file(&self, path: &PathBuf) -> Result<()> {
        let full_path = format!("{}:{}", self.remote, path.to_string_lossy());
        let status = Command::new("rclone")
            .args(["delete", &full_path])
            .status()
            .await?;
        
        if status.success() {
            Ok(())
        } else {
            Err(anyhow!("rclone delete failed (status: {})", status))
        }
    }
}

#[derive(Deserialize)]
struct RcloneItem {
    #[serde(rename = "Name")]
    name: String,
    #[serde(rename = "Size", default)]
    size: i64,
    #[serde(rename = "IsDir", default)]
    is_dir: bool,
    #[serde(rename = "ModTime")]
    mod_time: Option<chrono::DateTime<chrono::Utc>>,
    #[serde(rename = "Hashes")]
    #[serde(default)]
    hashes: std::collections::HashMap<String, String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_lsjson_handles_directories_and_hashes() -> Result<()> {
        let json = r#"[
            {"Name":"dir","Size":-1,"IsDir":true,"ModTime":"2024-01-01T00:00:00Z","Hashes":{}},
            {"Name":"file.txt","Size":5,"IsDir":false,"ModTime":"2024-01-02T00:00:00Z","Hashes":{"SHA-1":"abc123"}}
        ]"#;
        let entries = RcloneBackend::parse_lsjson(json, &PathBuf::from("parent"))?;
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].size, 0);
        assert!(entries[0].is_dir);
        assert_eq!(entries[0].path, PathBuf::from("parent/dir"));
        assert_eq!(entries[1].size, 5);
        assert_eq!(entries[1].hash.as_deref(), Some("abc123"));
        assert!(entries[1].modified.is_some());
        Ok(())
    }

    #[test]
    fn test_parse_lsjson_accepts_missing_optional_fields() -> Result<()> {
        let json = r#"[{"Name":"file.txt","Size":3,"IsDir":false}]"#;
        let entries = RcloneBackend::parse_lsjson(json, &PathBuf::from(""))?;
        assert_eq!(entries.len(), 1);
        assert!(entries[0].modified.is_none());
        assert!(entries[0].hash.is_none());
        Ok(())
    }

    #[test]
    fn test_full_path() {
        let backend = RcloneBackend::new("myremote".to_string());
        assert_eq!(backend.full_path(std::path::Path::new("/")), "myremote:");
        assert_eq!(backend.full_path(std::path::Path::new("")), "myremote:");
        assert_eq!(backend.full_path(std::path::Path::new("foo/bar")), "myremote:foo/bar");
    }
}
