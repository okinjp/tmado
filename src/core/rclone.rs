use super::{
    BackendCapabilities, BackendKind, CopyOptions, FileMetadata, MoveOptions, OperationContext,
    StorageBackend,
};
use anyhow::{anyhow, Result};
use async_trait::async_trait;
use serde::Deserialize;
use std::path::PathBuf;
use tokio::io::AsyncReadExt;
use tokio::process::Command;
use tokio_util::sync::CancellationToken;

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
                display_name: None,
                size: if item.is_dir {
                    0
                } else {
                    item.size.max(0) as u64
                },
                is_dir: item.is_dir,
                is_symlink: false,
                modified: item.mod_time,
                hash: item.hashes.values().next().cloned(),
            });
        }
        Ok(entries)
    }

    async fn run_rclone(&self, args: &[&str]) -> Result<String> {
        let output = Command::new("rclone").args(args).output().await?;

        if output.status.success() {
            Ok(String::from_utf8_lossy(&output.stdout).to_string())
        } else {
            let err = String::from_utf8_lossy(&output.stderr);
            Err(anyhow!("rclone failed: {}", err))
        }
    }

    async fn run_rclone_output_cancellable(
        &self,
        args: &[&str],
        cancel: &CancellationToken,
    ) -> Result<Vec<u8>> {
        if cancel.is_cancelled() {
            anyhow::bail!("Directory loading cancelled");
        }
        let mut child = Command::new("rclone")
            .args(args)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true)
            .spawn()?;
        let mut stdout = child
            .stdout
            .take()
            .ok_or_else(|| anyhow!("rclone stdout unavailable"))?;
        let mut stderr = child
            .stderr
            .take()
            .ok_or_else(|| anyhow!("rclone stderr unavailable"))?;
        let stdout_task = tokio::spawn(async move {
            let mut buffer = Vec::new();
            let _ = stdout.read_to_end(&mut buffer).await;
            buffer
        });
        let stderr_task = tokio::spawn(async move {
            let mut buffer = Vec::new();
            let _ = stderr.read_to_end(&mut buffer).await;
            buffer
        });
        let status = tokio::select! {
            status = child.wait() => Some(status?),
            _ = cancel.cancelled() => {
                let _ = child.kill().await;
                let _ = child.wait().await;
                None
            }
        };
        let stdout = stdout_task.await.unwrap_or_default();
        let stderr = stderr_task.await.unwrap_or_default();
        let Some(status) = status else {
            anyhow::bail!("Directory loading cancelled");
        };
        if status.success() {
            Ok(stdout)
        } else {
            let err = String::from_utf8_lossy(&stderr);
            Err(anyhow!("rclone failed: {}", err))
        }
    }

    async fn run_rclone_cancellable(
        &self,
        args: &[String],
        ctx: &OperationContext,
    ) -> Result<String> {
        ctx.check_cancel()?;
        let mut child = Command::new("rclone")
            .args(args)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true)
            .spawn()?;
        let status = tokio::select! {
            status = child.wait() => status?,
            _ = ctx.cancel.cancelled() => {
                let _ = child.kill().await;
                let _ = child.wait().await;
                anyhow::bail!("Operation cancelled");
            }
        };
        if status.success() {
            Ok(String::new())
        } else {
            anyhow::bail!("rclone failed with status {}", status)
        }
    }

    async fn destination_exists(&self, path: &std::path::Path) -> bool {
        let full = self.full_path(path);
        Command::new("rclone")
            .args(["lsjson", "--stat", &full])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .await
            .map(|status| status.success())
            .unwrap_or(false)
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

    async fn list_directory_cancellable(
        &self,
        path: &PathBuf,
        cancel: CancellationToken,
    ) -> Result<Vec<FileMetadata>> {
        let full_path = self.full_path(path);
        let output = self
            .run_rclone_output_cancellable(&["lsjson", "--hash", &full_path], &cancel)
            .await?;
        let text = String::from_utf8_lossy(&output).to_string();
        Self::parse_lsjson(&text, path)
    }

    async fn get_metadata(&self, path: &PathBuf) -> Result<FileMetadata> {
        let parent = path.parent().unwrap_or_else(|| std::path::Path::new(""));
        let entries = self.list_directory(&parent.to_path_buf()).await?;
        entries
            .into_iter()
            .find(|e| e.path.file_name() == path.file_name())
            .ok_or_else(|| anyhow!("File not found in rclone: {:?}", path))
    }

    async fn calculate_hash(&self, path: &PathBuf) -> Result<String> {
        let meta = self.get_metadata(path).await?;
        meta.hash
            .ok_or_else(|| anyhow!("No hash available from rclone for {:?}", path))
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
            .args([
                "cat",
                "--offset",
                &offset_str,
                "--count",
                &count_str,
                &full_path,
            ])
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

    async fn copy_to_local_file(
        &self,
        path: &PathBuf,
        dest: &std::path::Path,
        max_bytes: u64,
        cancel: &CancellationToken,
        progress: Option<super::ProgressCallback>,
    ) -> Result<u64> {
        let full_path = self.full_path(path);
        let mut child = Command::new("rclone")
            .args(["cat", &full_path])
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()?;
        let mut stdout = child
            .stdout
            .take()
            .ok_or_else(|| anyhow!("rclone cat stdout unavailable"))?;
        let mut stderr = child
            .stderr
            .take()
            .ok_or_else(|| anyhow!("rclone cat stderr unavailable"))?;
        let stderr_task = tokio::spawn(async move {
            let mut output = Vec::new();
            let mut buf = [0u8; 4096];
            loop {
                match stderr.read(&mut buf).await {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        if output.len() < 8192 {
                            let take = (8192 - output.len()).min(n);
                            output.extend_from_slice(&buf[..take]);
                        }
                    }
                }
            }
            String::from_utf8_lossy(&output).to_string()
        });
        use tokio::io::AsyncWriteExt;
        let mut file = tokio::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .open(dest)
            .await?;
        let mut total = 0u64;
        let mut buf = [0u8; 64 * 1024];
        let result: Result<u64> = loop {
            tokio::select! {
                _ = cancel.cancelled() => {
                    let _ = child.kill().await;
                    let _ = child.wait().await;
                    break Err(anyhow!("Operation cancelled"));
                }
                read = stdout.read(&mut buf) => match read {
                    Ok(0) => break Ok(total),
                    Ok(n) => {
                        let next = total.saturating_add(n as u64);
                        if max_bytes > 0 && next > max_bytes {
                            let _ = child.kill().await;
                            let _ = child.wait().await;
                            break Err(anyhow!("File exceeds external preview input limit"));
                        }
                        if let Err(error) = file.write_all(&buf[..n]).await {
                            let _ = child.kill().await;
                            let _ = child.wait().await;
                            break Err(error.into());
                        }
                        total = next;
                        if let Some(progress) = &progress {
                            progress(total, 0, "Loading input".to_string());
                        }
                    }
                    Err(error) => {
                        let _ = child.kill().await;
                        let _ = child.wait().await;
                        break Err(error.into());
                    }
                }
            }
        };
        if result.is_err() {
            let _ = stderr_task.await;
            return result;
        }
        let status = child.wait().await?;
        let stderr_text = stderr_task.await.unwrap_or_default();
        if !status.success() {
            return Err(anyhow!("rclone cat failed: {}", stderr_text.trim()));
        }
        file.flush().await?;
        result
    }

    async fn delete_file(&self, path: &PathBuf) -> Result<()> {
        let full_path = format!("{}:{}", self.remote, path.to_string_lossy());
        let status = Command::new("rclone")
            .args(["deletefile", &full_path])
            .status()
            .await?;

        if status.success() {
            Ok(())
        } else {
            Err(anyhow!("rclone delete failed (status: {})", status))
        }
    }

    fn kind(&self) -> BackendKind {
        BackendKind::Rclone
    }

    fn capabilities(&self) -> BackendCapabilities {
        BackendCapabilities {
            shell: false,
            posix_metadata: false,
            create_dir: true,
            rename: true,
            copy: true,
            move_items: true,
            recursive_delete: true,
            chmod: false,
            chown: false,
            elevation: false,
        }
    }

    async fn create_dir(&self, path: &PathBuf, _recursive: bool) -> Result<()> {
        let full = self.full_path(path);
        self.run_rclone(&["mkdir", &full]).await.map(|_| ())
    }

    async fn rename_entry(&self, from: &PathBuf, to: &PathBuf, overwrite: bool) -> Result<()> {
        if from == to {
            return Ok(());
        }
        if self.destination_exists(to).await {
            if !overwrite {
                anyhow::bail!("Destination already exists: {}", to.display());
            }
            let ctx = OperationContext::new(tokio_util::sync::CancellationToken::new());
            let meta = self.get_metadata(to).await.ok();
            let op = if meta.map(|m| m.is_dir).unwrap_or(false) {
                "purge"
            } else {
                "deletefile"
            };
            let args = vec![op.to_string(), self.full_path(to)];
            self.run_rclone_cancellable(&args, &ctx).await?;
        }
        let full_from = self.full_path(from);
        let full_to = self.full_path(to);
        self.run_rclone(&["moveto", &full_from, &full_to])
            .await
            .map(|_| ())
    }

    async fn delete_entry(
        &self,
        path: &PathBuf,
        recursive: bool,
        ctx: &OperationContext,
    ) -> Result<()> {
        ctx.check_cancel()?;
        let meta = self.get_metadata(path).await.ok();
        let is_dir = meta.as_ref().map(|m| m.is_dir).unwrap_or(false);
        let op = match (is_dir, recursive) {
            (true, true) => "purge",
            (true, false) => "rmdir",
            (false, _) => "deletefile",
        };
        let args = vec![op.to_string(), self.full_path(path)];
        self.run_rclone_cancellable(&args, ctx).await?;
        ctx.report(1, 1, format!("Removing {}", path.display()));
        Ok(())
    }

    async fn copy_entry(
        &self,
        src: &PathBuf,
        dest: &PathBuf,
        options: &CopyOptions,
        ctx: &OperationContext,
    ) -> Result<()> {
        ctx.check_cancel()?;
        if src == dest {
            anyhow::bail!("Source and destination are the same: {}", src.display());
        }
        let meta = self.get_metadata(src).await?;
        if meta.is_dir && !options.recursive {
            anyhow::bail!("Directory copy requires recursive mode: {}", src.display());
        }
        if self.destination_exists(dest).await && !options.overwrite {
            anyhow::bail!("Destination already exists: {}", dest.display());
        }
        let args = vec![
            "copyto".to_string(),
            self.full_path(src),
            self.full_path(dest),
        ];
        self.run_rclone_cancellable(&args, ctx).await?;
        ctx.report(1, 1, format!("Copying {}", src.display()));
        Ok(())
    }

    async fn move_entry(
        &self,
        src: &PathBuf,
        dest: &PathBuf,
        options: &MoveOptions,
        ctx: &OperationContext,
    ) -> Result<()> {
        ctx.check_cancel()?;
        if src == dest {
            return Ok(());
        }
        if self.destination_exists(dest).await && !options.overwrite {
            anyhow::bail!("Destination already exists: {}", dest.display());
        }
        let args = vec![
            "moveto".to_string(),
            self.full_path(src),
            self.full_path(dest),
        ];
        self.run_rclone_cancellable(&args, ctx).await?;
        ctx.report(1, 1, format!("Moving {}", src.display()));
        Ok(())
    }

    async fn set_mode(
        &self,
        _path: &PathBuf,
        _mode: u32,
        _recursive: bool,
        _ctx: &OperationContext,
    ) -> Result<()> {
        anyhow::bail!("chmod is not supported by rclone")
    }

    async fn set_owner(
        &self,
        _path: &PathBuf,
        _owner: Option<&str>,
        _group: Option<&str>,
        _recursive: bool,
        _ctx: &OperationContext,
    ) -> Result<()> {
        anyhow::bail!("chown is not supported by rclone")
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
        assert_eq!(
            backend.full_path(std::path::Path::new("foo/bar")),
            "myremote:foo/bar"
        );
    }

    #[test]
    fn test_rclone_capabilities_and_kind() {
        let backend = RcloneBackend::new("myremote".to_string());
        assert_eq!(backend.kind(), BackendKind::Rclone);
        let caps = backend.capabilities();
        assert!(!caps.shell && !caps.elevation && !caps.chmod && !caps.chown);
        assert!(caps.create_dir && caps.copy && caps.move_items && caps.rename);
        assert!(caps.recursive_delete);
    }
}
