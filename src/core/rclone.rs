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
    async fn list_directory(&self, path: &PathBuf) -> Result<Vec<FileMetadata>> {
        let path_str = path.to_string_lossy();
        let full_path = if path_str.is_empty() || path_str == "." || path_str == "/" {
            format!("{}:", self.remote)
        } else {
            format!("{}:{}", self.remote, path_str)
        };
        
        let output = self.run_rclone(&["lsjson", &full_path]).await?;
        let items: Vec<RcloneItem> = serde_json::from_str(&output)?;

        let mut entries = Vec::new();
        for item in items {
            entries.push(FileMetadata {
                path: path.join(&item.name),
                size: item.size,
                is_dir: item.is_dir,
                is_symlink: false,
                modified: Some(item.mod_time),
                hash: item.hashes.values().next().cloned(),
            });
        }
        Ok(entries)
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
            Err(anyhow!("rclone cat failed"))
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
            Err(anyhow!("rclone cat range failed"))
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
            Err(anyhow!("rclone rcat failed"))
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
            Err(anyhow!("rclone delete failed"))
        }
    }
}

#[derive(Deserialize)]
struct RcloneItem {
    #[serde(rename = "Name")]
    name: String,
    #[serde(rename = "Size")]
    size: u64,
    #[serde(rename = "IsDir")]
    is_dir: bool,
    #[serde(rename = "ModTime")]
    mod_time: chrono::DateTime<chrono::Utc>,
    #[serde(rename = "Hashes")]
    #[serde(default)]
    hashes: std::collections::HashMap<String, String>,
}
