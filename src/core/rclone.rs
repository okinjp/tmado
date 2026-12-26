use super::{
    BackendCapabilities, BackendKind, CopyOptions, FileMetadata, MoveOptions, OperationContext,
    StorageBackend,
};
use anyhow::{anyhow, Result};
use async_trait::async_trait;
use serde::Deserialize;
use std::path::PathBuf;
use tokio::io::AsyncReadExt;
use tokio::process::{Child, Command};
use tokio_util::sync::CancellationToken;

pub struct RcloneBackend {
    remote: String,
    binary: PathBuf,
}

/// Kills a spawned rclone process on every early return or dropped future.
struct ChildGuard(Option<Child>);

impl ChildGuard {
    fn new(child: Child) -> Self {
        Self(Some(child))
    }

    fn child_mut(&mut self) -> &mut Child {
        self.0.as_mut().expect("child already reaped")
    }

    async fn wait(&mut self) -> std::io::Result<std::process::ExitStatus> {
        let status = self.child_mut().wait().await?;
        self.0 = None;
        Ok(status)
    }

    async fn kill_and_wait(&mut self) {
        if let Some(mut child) = self.0.take() {
            let _ = child.kill().await;
            let _ = child.wait().await;
        }
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if let Some(child) = self.0.as_mut() {
            let _ = child.start_kill();
        }
    }
}

impl RcloneBackend {
    pub fn new(remote: String) -> Self {
        Self {
            remote,
            binary: PathBuf::from("rclone"),
        }
    }

    #[cfg(test)]
    fn with_binary(remote: String, binary: PathBuf) -> Self {
        Self { remote, binary }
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

    fn base_command<I, S>(&self, args: I) -> Command
    where
        I: IntoIterator<Item = S>,
        S: AsRef<std::ffi::OsStr>,
    {
        let mut command = Command::new(&self.binary);
        command
            .args(args)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true);
        command
    }

    async fn run_output(
        &self,
        args: &[String],
        cancel: Option<&CancellationToken>,
        cancel_message: &str,
    ) -> Result<(std::process::ExitStatus, Vec<u8>, Vec<u8>)> {
        if cancel.is_some_and(|cancel| cancel.is_cancelled()) {
            anyhow::bail!("{}", cancel_message);
        }
        let mut command = self.base_command(args);
        let child = command.spawn()?;
        let mut guard = ChildGuard::new(child);
        let mut stdout = guard
            .child_mut()
            .stdout
            .take()
            .ok_or_else(|| anyhow!("rclone stdout unavailable"))?;
        let mut stderr = guard
            .child_mut()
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
        let outcome = match cancel {
            Some(cancel) => {
                tokio::select! {
                    biased;
                    result = guard.wait() => result.map(Some).map_err(anyhow::Error::from),
                    _ = cancel.cancelled() => {
                        guard.kill_and_wait().await;
                        Ok(None)
                    }
                }
            }
            None => guard.wait().await.map(Some).map_err(anyhow::Error::from),
        };
        let outcome = match outcome {
            Ok(Some(status)) => Ok(status),
            Ok(None) => Err(anyhow!("{}", cancel_message)),
            Err(error) => {
                guard.kill_and_wait().await;
                Err(error)
            }
        };
        let stdout = stdout_task.await.unwrap_or_default();
        let stderr = stderr_task.await.unwrap_or_default();
        Ok((outcome?, stdout, stderr))
    }

    async fn run_rclone(&self, args: &[&str]) -> Result<String> {
        let args: Vec<String> = args.iter().map(|arg| (*arg).to_string()).collect();
        let (status, stdout, stderr) = self.run_output(&args, None, "").await?;
        if status.success() {
            Ok(String::from_utf8_lossy(&stdout).to_string())
        } else {
            let err = String::from_utf8_lossy(&stderr);
            Err(anyhow!("rclone failed: {}", err))
        }
    }

    async fn run_rclone_output_cancellable(
        &self,
        args: &[&str],
        cancel: &CancellationToken,
    ) -> Result<Vec<u8>> {
        let args: Vec<String> = args.iter().map(|arg| (*arg).to_string()).collect();
        let (status, stdout, stderr) = self
            .run_output(&args, Some(cancel), "Directory loading cancelled")
            .await?;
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
        let (status, _stdout, stderr) = self
            .run_output(args, Some(&ctx.cancel), "Operation cancelled")
            .await?;
        if status.success() {
            Ok(String::new())
        } else if stderr.is_empty() {
            anyhow::bail!("rclone failed with status {}", status)
        } else {
            anyhow::bail!(
                "rclone failed with status {}: {}",
                status,
                String::from_utf8_lossy(&stderr).trim()
            )
        }
    }

    async fn destination_exists(&self, path: &std::path::Path) -> bool {
        let full = self.full_path(path);
        let mut command = self.base_command(["lsjson", "--stat", &full]);
        command
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        let Ok(child) = command.spawn() else {
            return false;
        };
        let mut guard = ChildGuard::new(child);
        guard
            .wait()
            .await
            .map(|status| status.success())
            .unwrap_or(false)
    }
}

#[async_trait]
impl StorageBackend for RcloneBackend {
    fn storage_uri(&self, path: &std::path::Path) -> Result<String> {
        let mut uri = reqwest::Url::parse("rc://placeholder/")?;
        uri.set_host(Some(&self.remote))
            .map_err(|_| anyhow!("Invalid rclone remote name"))?;
        uri.set_path(&format!(
            "/{}",
            path.to_string_lossy().trim_start_matches('/')
        ));
        Ok(uri.to_string())
    }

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
        let args = vec!["cat".to_string(), full_path];
        let (status, stdout, stderr) = self.run_output(&args, None, "").await?;
        if status.success() {
            Ok(stdout)
        } else {
            let err = String::from_utf8_lossy(&stderr);
            Err(anyhow!("rclone cat failed: {}", err))
        }
    }

    async fn read_range(&self, path: &PathBuf, offset: u64, length: u64) -> Result<Vec<u8>> {
        let full_path = format!("{}:{}", self.remote, path.to_string_lossy());
        let offset_str = offset.to_string();
        let count_str = length.to_string();
        let args = vec![
            "cat".to_string(),
            "--offset".to_string(),
            offset_str,
            "--count".to_string(),
            count_str,
            full_path,
        ];
        let (status, stdout, stderr) = self.run_output(&args, None, "").await?;
        if status.success() {
            Ok(stdout)
        } else {
            let err = String::from_utf8_lossy(&stderr);
            Err(anyhow!("rclone cat range failed: {}", err))
        }
    }

    async fn write_file(&self, path: &PathBuf, data: &[u8]) -> Result<()> {
        let full_path = format!("{}:{}", self.remote, path.to_string_lossy());
        let mut command = self.base_command(["rcat", &full_path]);
        command.stdin(std::process::Stdio::piped());
        let child = command.spawn()?;
        let mut guard = ChildGuard::new(child);
        use tokio::io::AsyncWriteExt;
        let mut stdin = guard
            .child_mut()
            .stdin
            .take()
            .ok_or_else(|| anyhow!("rclone rcat stdin unavailable"))?;
        let write_result = async {
            stdin.write_all(data).await?;
            stdin.flush().await?;
            Ok::<(), std::io::Error>(())
        }
        .await;
        drop(stdin);
        if let Err(error) = write_result {
            guard.kill_and_wait().await;
            return Err(error.into());
        }
        let status = match guard.wait().await {
            Ok(status) => status,
            Err(error) => {
                guard.kill_and_wait().await;
                return Err(error.into());
            }
        };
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
        let mut command = self.base_command(["cat", &full_path]);
        let child = command.spawn()?;
        let mut guard = ChildGuard::new(child);
        let mut stdout = guard
            .child_mut()
            .stdout
            .take()
            .ok_or_else(|| anyhow!("rclone cat stdout unavailable"))?;
        let mut stderr = guard
            .child_mut()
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
                    guard.kill_and_wait().await;
                    break Err(anyhow!("Operation cancelled"));
                }
                read = stdout.read(&mut buf) => match read {
                    Ok(0) => break Ok(total),
                    Ok(n) => {
                        let next = total.saturating_add(n as u64);
                        if max_bytes > 0 && next > max_bytes {
                            guard.kill_and_wait().await;
                            break Err(anyhow!("File exceeds external preview input limit"));
                        }
                        if let Err(error) = file.write_all(&buf[..n]).await {
                            guard.kill_and_wait().await;
                            break Err(error.into());
                        }
                        total = next;
                        if let Some(progress) = &progress {
                            progress(total, 0, "Loading input".to_string());
                        }
                    }
                    Err(error) => {
                        guard.kill_and_wait().await;
                        break Err(error.into());
                    }
                }
            }
        };
        if result.is_err() {
            let _ = stderr_task.await;
            return result;
        }
        let status = match guard.wait().await {
            Ok(status) => status,
            Err(error) => {
                guard.kill_and_wait().await;
                let _ = stderr_task.await;
                return Err(error.into());
            }
        };
        let stderr_text = stderr_task.await.unwrap_or_default();
        if !status.success() {
            return Err(anyhow!("rclone cat failed: {}", stderr_text.trim()));
        }
        file.flush().await?;
        result
    }

    async fn delete_file(&self, path: &PathBuf) -> Result<()> {
        let full_path = format!("{}:{}", self.remote, path.to_string_lossy());
        let args = vec!["deletefile".to_string(), full_path];
        let (status, _stdout, _stderr) = self.run_output(&args, None, "").await?;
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

    #[cfg(unix)]
    fn write_sleeping_script(dir: &std::path::Path, marker_name: &str) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let marker = dir.join(marker_name);
        let script = dir.join("fake-rclone");
        let body = format!(
            "#!/bin/sh\necho $$ > '{}'\nexec sleep 30\n",
            marker.display()
        );
        std::fs::write(&script, body).unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        script
    }

    #[cfg(unix)]
    async fn wait_for_pid_file(path: &std::path::Path) -> i32 {
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(3);
        loop {
            if let Ok(text) = std::fs::read_to_string(path) {
                if let Ok(pid) = text.trim().parse::<i32>() {
                    return pid;
                }
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "fake rclone did not record its pid"
            );
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    }

    #[cfg(unix)]
    async fn assert_process_exited(pid: i32) {
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(3);
        loop {
            let alive = unsafe { libc::kill(pid, 0) } == 0;
            if !alive {
                return;
            }
            if tokio::time::Instant::now() >= deadline {
                // Clean up before failing so the test runner does not leak it.
                unsafe {
                    libc::kill(pid, libc::SIGKILL);
                }
                panic!("child process {pid} was not terminated");
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn cancellable_rclone_directory_load_kills_child_process() {
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("pid");
        let script = write_sleeping_script(dir.path(), "pid");
        let backend = RcloneBackend::with_binary("remote".into(), script);
        let cancel = CancellationToken::new();
        let task = tokio::spawn({
            let cancel = cancel.clone();
            async move {
                backend
                    .list_directory_cancellable(&PathBuf::from("/dir"), cancel)
                    .await
            }
        });
        let pid = wait_for_pid_file(&marker).await;
        cancel.cancel();
        let result = tokio::time::timeout(std::time::Duration::from_secs(3), task)
            .await
            .expect("cancellable rclone call did not stop")
            .unwrap();
        assert!(result.is_err());
        assert_process_exited(pid).await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn copy_to_local_file_cancellation_kills_child_process() {
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("pid");
        let script = write_sleeping_script(dir.path(), "pid");
        let backend = RcloneBackend::with_binary("remote".into(), script);
        let cancel = CancellationToken::new();
        let destination = dir.path().join("out");
        let task = tokio::spawn({
            let cancel = cancel.clone();
            let destination = destination.clone();
            async move {
                backend
                    .copy_to_local_file(&PathBuf::from("/file"), &destination, 1024, &cancel, None)
                    .await
            }
        });
        let pid = wait_for_pid_file(&marker).await;
        cancel.cancel();
        let result = tokio::time::timeout(std::time::Duration::from_secs(3), task)
            .await
            .expect("copy_to_local_file did not observe cancellation")
            .unwrap();
        assert!(result.is_err());
        assert_process_exited(pid).await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn dropping_rclone_write_future_kills_child_process() {
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("pid");
        let script = write_sleeping_script(dir.path(), "pid");
        let backend = std::sync::Arc::new(RcloneBackend::with_binary("remote".into(), script));
        let destination = PathBuf::from("/file");
        let task = tokio::spawn({
            let backend = std::sync::Arc::clone(&backend);
            async move {
                let data = vec![0u8; 64 * 1024];
                backend.write_file(&destination, &data).await
            }
        });
        let pid = wait_for_pid_file(&marker).await;
        task.abort();
        let _ = task.await;
        assert_process_exited(pid).await;
    }
}
