use super::{
    BackendCapabilities, BackendKind, CopyOptions, FileMetadata, MoveOptions, OperationContext,
    StorageBackend, TransferOverwriteTarget, TransferSession, TransferWriteSession,
};
use anyhow::{anyhow, bail, Context, Result};
use async_trait::async_trait;
use serde::Deserialize;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

static RCLONE_STAGING_SEQ: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Existence {
    Exists,
    NotFound,
}

#[derive(Clone)]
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
            // start_kill succeeds even when the process already exited; wait
            // always reaps it. This also handles finishing a streamed child.
            let _ = child.start_kill();
            let _ = child.wait().await;
        }
    }
}

async fn read_stderr_capped(mut stderr: tokio::process::ChildStderr) -> String {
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
}

struct RcloneReadProcess {
    path: PathBuf,
    offset: u64,
    guard: ChildGuard,
    stdout: ChildStdout,
    stderr_task: Option<JoinHandle<String>>,
}

impl RcloneReadProcess {
    fn spawn(backend: &RcloneBackend, path: &PathBuf, offset: u64) -> Result<Self> {
        let full = backend.full_path(path);
        let mut command = if offset == 0 {
            backend.base_command(["cat", full.as_str()])
        } else {
            let offset_str = offset.to_string();
            backend.base_command(["cat", "--offset", offset_str.as_str(), full.as_str()])
        };
        command.stdout(std::process::Stdio::piped());
        command.stderr(std::process::Stdio::piped());
        let mut child = command.spawn()?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| anyhow!("rclone cat stdout unavailable"))?;
        let stderr = child
            .stderr
            .take()
            .ok_or_else(|| anyhow!("rclone cat stderr unavailable"))?;
        let stderr_task = tokio::spawn(read_stderr_capped(stderr));
        Ok(Self {
            path: path.clone(),
            offset,
            guard: ChildGuard::new(child),
            stdout,
            stderr_task: Some(stderr_task),
        })
    }

    async fn wait_success(&mut self) -> Result<()> {
        let status = self.guard.wait().await?;
        let stderr = match self.stderr_task.take() {
            Some(task) => task.await.unwrap_or_default(),
            None => String::new(),
        };
        if status.success() {
            Ok(())
        } else {
            bail!("rclone cat failed: {}", stderr.trim())
        }
    }

    async fn stop(mut self) {
        self.guard.kill_and_wait().await;
        if let Some(task) = self.stderr_task.take() {
            task.abort();
        }
    }
}

struct RcloneTransferSession {
    backend: RcloneBackend,
    read: Option<RcloneReadProcess>,
}

impl RcloneTransferSession {
    fn new(backend: RcloneBackend) -> Self {
        Self {
            backend,
            read: None,
        }
    }

    async fn close_read(&mut self) {
        if let Some(process) = self.read.take() {
            process.stop().await;
        }
    }

    async fn read_range_remote(
        &mut self,
        path: &PathBuf,
        offset: u64,
        length: u64,
        cancel: &CancellationToken,
    ) -> Result<Vec<u8>> {
        if cancel.is_cancelled() {
            bail!("Operation cancelled");
        }
        let reuse = self
            .read
            .as_ref()
            .is_some_and(|process| &process.path == path && process.offset == offset);
        if !reuse {
            self.close_read().await;
            if cancel.is_cancelled() {
                bail!("Operation cancelled");
            }
            let process = tokio::select! {
                biased;
                _ = cancel.cancelled() => bail!("Operation cancelled"),
                result = async { RcloneReadProcess::spawn(&self.backend, path, offset) } => result?,
            };
            if cancel.is_cancelled() {
                process.stop().await;
                bail!("Operation cancelled");
            }
            self.read = Some(process);
        }
        let mut process = self.read.take().expect("read process initialized");
        let mut out = Vec::with_capacity(length.min(64 * 1024) as usize);
        let result: Result<bool> = async {
            while (out.len() as u64) < length {
                let remaining = length - out.len() as u64;
                let mut buf = vec![0u8; remaining.min(64 * 1024) as usize];
                let read = tokio::select! {
                    biased;
                    _ = cancel.cancelled() => return Err(anyhow!("Operation cancelled")),
                    result = process.stdout.read(&mut buf) => result,
                };
                match read {
                    Ok(0) => {
                        process.wait_success().await?;
                        return Ok(true);
                    }
                    Ok(n) => {
                        process.offset = process.offset.saturating_add(n as u64);
                        out.extend_from_slice(&buf[..n]);
                    }
                    Err(error) => return Err(error.into()),
                }
            }
            Ok(false)
        }
        .await;
        match result {
            Ok(true) => Ok(out),
            Ok(false) => {
                self.read = Some(process);
                Ok(out)
            }
            Err(error) => {
                process.stop().await;
                Err(error)
            }
        }
    }

    async fn begin_write_remote(
        &mut self,
        path: &PathBuf,
        overwrite: bool,
        cancel: &CancellationToken,
    ) -> Result<Box<dyn TransferWriteSession>> {
        if cancel.is_cancelled() {
            bail!("Operation cancelled");
        }
        if !overwrite {
            let backend = self.backend.clone();
            let exists = tokio::select! {
                biased;
                _ = cancel.cancelled() => bail!("Operation cancelled"),
                result = backend.destination_exists(path) => result?,
            };
            if exists == Existence::Exists {
                bail!("Destination already exists: {}", path.display());
            }
        }
        let staging_path = staging_path_for(path);
        let staging_full = self.backend.full_path(&staging_path);
        let mut command = self.backend.base_command(["rcat", staging_full.as_str()]);
        command
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::piped());
        let mut child = command.spawn()?;
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| anyhow!("rclone rcat stdin unavailable"))?;
        let stderr = child
            .stderr
            .take()
            .ok_or_else(|| anyhow!("rclone rcat stderr unavailable"))?;
        let stderr_task = tokio::spawn(read_stderr_capped(stderr));
        if cancel.is_cancelled() {
            let mut guard = ChildGuard::new(child);
            guard.kill_and_wait().await;
            stderr_task.abort();
            let _ = tokio::time::timeout(
                Duration::from_secs(5),
                self.backend.delete_file(&staging_path),
            )
            .await;
            bail!("Operation cancelled");
        }
        Ok(Box::new(RcloneTransferWriter {
            backend: self.backend.clone(),
            guard: Some(ChildGuard::new(child)),
            stdin: Some(stdin),
            stderr_task: Some(stderr_task),
            staging_path,
            final_path: path.clone(),
            committed: false,
        }))
    }

    async fn close_remote(&mut self) {
        self.close_read().await;
    }
}

fn staging_path_for(path: &Path) -> PathBuf {
    let sequence = RCLONE_STAGING_SEQ.fetch_add(1, Ordering::Relaxed);
    let name = format!(".tmado-part-{}-{}.tmp", std::process::id(), sequence);
    path.parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .map(|parent| parent.join(&name))
        .unwrap_or_else(|| PathBuf::from(name))
}

struct RcloneTransferWriter {
    backend: RcloneBackend,
    guard: Option<ChildGuard>,
    stdin: Option<ChildStdin>,
    stderr_task: Option<JoinHandle<String>>,
    staging_path: PathBuf,
    final_path: PathBuf,
    committed: bool,
}

impl RcloneTransferWriter {
    async fn cleanup_staging(&self) {
        let _ = tokio::time::timeout(
            Duration::from_secs(5),
            self.backend.delete_file(&self.staging_path),
        )
        .await;
    }
}

#[async_trait]
impl TransferWriteSession for RcloneTransferWriter {
    async fn write_chunk(&mut self, data: &[u8]) -> Result<()> {
        let stdin = self
            .stdin
            .as_mut()
            .ok_or_else(|| anyhow!("rclone transfer writer is closed"))?;
        stdin.write_all(data).await?;
        stdin.flush().await?;
        Ok(())
    }

    async fn finish(&mut self) -> Result<()> {
        if self.committed {
            return Ok(());
        }
        drop(self.stdin.take());
        let Some(mut guard) = self.guard.take() else {
            bail!("rclone rcat process is unavailable");
        };
        let status = match guard.wait().await {
            Ok(status) => status,
            Err(error) => {
                guard.kill_and_wait().await;
                self.cleanup_staging().await;
                bail!("rclone rcat failed: {}", error);
            }
        };
        let stderr = match self.stderr_task.take() {
            Some(task) => task.await.unwrap_or_default(),
            None => String::new(),
        };
        if !status.success() {
            self.cleanup_staging().await;
            bail!("rclone rcat failed (status: {}): {}", status, stderr.trim());
        }
        let args = vec![
            "moveto".to_string(),
            self.backend.full_path(&self.staging_path),
            self.backend.full_path(&self.final_path),
        ];
        let commit = match self.backend.run_output(&args, None, "").await {
            Ok((status, _stdout, stderr)) => {
                if status.success() {
                    Ok(())
                } else {
                    Err(anyhow!(
                        "rclone moveto failed (status: {}): {}",
                        status,
                        String::from_utf8_lossy(&stderr).trim()
                    ))
                }
            }
            Err(error) => Err(error),
        };
        if let Err(error) = commit {
            self.cleanup_staging().await;
            return Err(error);
        }
        self.committed = true;
        Ok(())
    }

    async fn abort(&mut self) {
        drop(self.stdin.take());
        if let Some(mut guard) = self.guard.take() {
            guard.kill_and_wait().await;
        }
        if let Some(task) = self.stderr_task.take() {
            task.abort();
        }
        if !self.committed {
            self.cleanup_staging().await;
        }
    }
}

struct RcloneOverwriteTarget {
    backend: RcloneBackend,
    path: PathBuf,
}

#[async_trait]
impl TransferOverwriteTarget for RcloneOverwriteTarget {
    async fn begin(self: Box<Self>) -> Result<Box<dyn TransferWriteSession>> {
        let mut session = RcloneTransferSession::new(self.backend);
        session
            .begin_write_remote(&self.path, true, &CancellationToken::new())
            .await
    }
}

#[async_trait]
impl TransferSession for RcloneTransferSession {
    async fn read_range(
        &mut self,
        path: &PathBuf,
        offset: u64,
        length: u64,
        cancel: &CancellationToken,
    ) -> Result<Vec<u8>> {
        self.read_range_remote(path, offset, length, cancel).await
    }

    async fn begin_write(
        &mut self,
        path: &PathBuf,
        _size: u64,
        cancel: &CancellationToken,
    ) -> Result<Box<dyn TransferWriteSession>> {
        self.begin_write_remote(path, false, cancel).await
    }

    async fn close(&mut self) {
        self.close_remote().await;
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

    async fn destination_exists(&self, path: &std::path::Path) -> Result<Existence> {
        let full = self.full_path(path);
        let mut command = self.base_command(["lsjson", "--stat", &full]);
        command
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        let child = command.spawn()?;
        let mut guard = ChildGuard::new(child);
        let status = guard.wait().await?;
        match status.code() {
            Some(0) => Ok(Existence::Exists),
            Some(2..=4) => Ok(Existence::NotFound),
            _ => bail!(
                "rclone destination check failed for {} with status {}",
                path.display(),
                status
            ),
        }
    }

    async fn run_with_destination_backup(
        &self,
        destination: &Path,
        existing: bool,
        args: &[String],
        ctx: &OperationContext,
    ) -> Result<()> {
        if !existing {
            self.run_rclone_cancellable(args, ctx).await?;
            return Ok(());
        }
        let backup = crate::core::backup_sibling_path(destination);
        let full_destination = self.full_path(destination);
        let full_backup = self.full_path(&backup);
        self.run_rclone(&["moveto", &full_destination, &full_backup])
            .await
            .with_context(|| {
                format!(
                    "Failed to move existing destination {} aside before overwrite",
                    destination.display()
                )
            })?;
        match self.run_rclone_cancellable(args, ctx).await {
            Ok(_) => {
                let cleanup_ctx = OperationContext::new(CancellationToken::new());
                if let Err(error) = self
                    .delete_entry(&backup.to_path_buf(), true, &cleanup_ctx)
                    .await
                {
                    log::warn!(
                        "Failed to remove overwrite backup {}; manual cleanup may be required: {:#}",
                        backup.display(),
                        error
                    );
                }
                Ok(())
            }
            Err(error) => match self
                .run_rclone(&["moveto", &full_backup, &full_destination])
                .await
            {
                Ok(_) => Err(error),
                Err(restore_error) => Err(error.context(format!(
                    "Failed to restore previous destination; backup remains at {}: {:#}",
                    backup.display(),
                    restore_error
                ))),
            },
        }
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

    fn supports_transfer_write(&self) -> bool {
        true
    }

    async fn begin_transfer_write(&self, path: &PathBuf) -> Result<Box<dyn TransferWriteSession>> {
        let mut session = RcloneTransferSession::new(self.clone());
        session
            .begin_write_remote(path, false, &CancellationToken::new())
            .await
    }

    async fn prepare_transfer_overwrite(
        &self,
        path: &PathBuf,
    ) -> Result<Option<Box<dyn TransferOverwriteTarget>>> {
        let Ok(meta) = self.get_metadata(path).await else {
            return Ok(None);
        };
        if meta.is_dir {
            return Ok(None);
        }
        Ok(Some(Box::new(RcloneOverwriteTarget {
            backend: self.clone(),
            path: path.clone(),
        })))
    }

    fn begin_transfer_session(&self) -> Option<Box<dyn TransferSession>> {
        Some(Box::new(RcloneTransferSession::new(self.clone())))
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
        let existing = self.destination_exists(to).await? == Existence::Exists;
        if existing && !overwrite {
            anyhow::bail!("Destination already exists: {}", to.display());
        }
        let ctx = OperationContext::new(tokio_util::sync::CancellationToken::new());
        let args = vec![
            "moveto".to_string(),
            self.full_path(from),
            self.full_path(to),
        ];
        self.run_with_destination_backup(to, existing, &args, &ctx)
            .await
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
        let existing = self.destination_exists(dest).await? == Existence::Exists;
        if existing && !options.overwrite {
            anyhow::bail!("Destination already exists: {}", dest.display());
        }
        let args = vec![
            "copyto".to_string(),
            self.full_path(src),
            self.full_path(dest),
        ];
        self.run_with_destination_backup(dest, existing, &args, ctx)
            .await?;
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
        let existing = self.destination_exists(dest).await? == Existence::Exists;
        if existing && !options.overwrite {
            anyhow::bail!("Destination already exists: {}", dest.display());
        }
        let args = vec![
            "moveto".to_string(),
            self.full_path(src),
            self.full_path(dest),
        ];
        self.run_with_destination_backup(dest, existing, &args, ctx)
            .await?;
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

    #[cfg(unix)]
    fn write_fake_rclone_script(
        dir: &std::path::Path,
        root: &std::path::Path,
        log: &std::path::Path,
    ) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let script = dir.join("fake-rclone-fs.py");
        let body = format!(
            r#"#!/usr/bin/env python3
import json, os, pathlib, shutil, sys
ROOT = pathlib.Path({root:?})
LOG = pathlib.Path({log:?})

def log(args):
    with open(LOG, 'a') as f:
        f.write('|'.join(args) + chr(10))

def map_path(spec):
    if ':' not in spec:
        raise SystemExit(2)
    _, rel = spec.split(':', 1)
    rel = rel.lstrip('/')
    return ROOT / rel if rel else ROOT

args = sys.argv[1:]
log(args)
if not args:
    raise SystemExit(2)
cmd = args[0]
if cmd == 'cat':
    off = 0
    count = None
    path = None
    i = 1
    while i < len(args):
        a = args[i]
        if a == '--offset':
            off = int(args[i + 1]); i += 2
        elif a == '--count':
            count = int(args[i + 1]); i += 2
        else:
            path = map_path(a); i += 1
    data = path.read_bytes()
    end = None if count is None else off + count
    sys.stdout.buffer.write(data[off:end])
    sys.stdout.buffer.flush()
elif cmd == 'rcat':
    p = map_path(args[1])
    p.parent.mkdir(parents=True, exist_ok=True)
    with open(p, 'wb') as f:
        while True:
            b = os.read(0, 4096)
            if not b:
                break
            f.write(b)
            f.flush()
elif cmd == 'deletefile':
    p = map_path(args[1])
    if p.exists() or p.is_symlink():
        p.unlink()
    else:
        raise SystemExit(3)
elif cmd == 'mkdir':
    map_path(args[1]).mkdir(parents=True, exist_ok=True)
elif cmd == 'purge':
    p = map_path(args[1])
    if p.is_dir() and not p.is_symlink():
        shutil.rmtree(p)
    elif p.exists() or p.is_symlink():
        p.unlink()
    else:
        raise SystemExit(3)
elif cmd == 'rmdir':
    p = map_path(args[1])
    try:
        p.rmdir()
    except FileNotFoundError:
        raise SystemExit(3)
elif cmd == 'moveto':
    src = map_path(args[1])
    dst = map_path(args[2])
    if 'inject-fail-src' in src.name:
        raise SystemExit(1)
    dst.parent.mkdir(parents=True, exist_ok=True)
    os.replace(src, dst)
elif cmd == 'copyto':
    src = map_path(args[1])
    dst = map_path(args[2])
    if 'inject-fail-src' in src.name:
        raise SystemExit(1)
    dst.parent.mkdir(parents=True, exist_ok=True)
    if src.is_dir():
        shutil.copytree(src, dst, dirs_exist_ok=True)
    else:
        shutil.copyfile(src, dst)
elif cmd == 'lsjson':
    stat = False
    path = None
    i = 1
    while i < len(args):
        a = args[i]
        if a == '--hash':
            i += 1
        elif a == '--stat':
            stat = True; i += 1
        else:
            path = map_path(a); i += 1
    if path is None or not path.exists():
        raise SystemExit(3)
    if stat:
        print(json.dumps({{'Name': path.name, 'Size': path.stat().st_size if path.is_file() else -1, 'IsDir': path.is_dir(), 'ModTime': '2024-01-01T00:00:00Z', 'Hashes': {{}}}}))
    else:
        items = []
        if path.is_file():
            items.append({{'Name': path.name, 'Size': path.stat().st_size, 'IsDir': False, 'ModTime': '2024-01-01T00:00:00Z', 'Hashes': {{}}}})
        else:
            for child in sorted(path.iterdir(), key=lambda x: x.name):
                items.append({{'Name': child.name, 'Size': child.stat().st_size if child.is_file() else -1, 'IsDir': child.is_dir(), 'ModTime': '2024-01-01T00:00:00Z', 'Hashes': {{}}}})
        print(json.dumps(items))
else:
    raise SystemExit(2)
"#,
            root = root.to_string_lossy(),
            log = log.to_string_lossy(),
        );
        std::fs::write(&script, body).unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        script
    }

    #[cfg(unix)]
    fn fake_backend(dir: &std::path::Path) -> (RcloneBackend, PathBuf, PathBuf) {
        let root = dir.join("root");
        std::fs::create_dir_all(&root).unwrap();
        let log = dir.join("rclone.log");
        let script = write_fake_rclone_script(dir, &root, &log);
        (
            RcloneBackend::with_binary("remote".into(), script),
            root,
            log,
        )
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn rclone_destination_check_distinguishes_not_found_and_errors() -> Result<()> {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let (backend, _root, _log) = fake_backend(dir.path());
        assert_eq!(
            backend
                .destination_exists(std::path::Path::new("/missing"))
                .await?,
            Existence::NotFound
        );

        let script = dir.path().join("failing-rclone");
        std::fs::write(&script, "#!/bin/sh\nexit 1\n").unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        let failing = RcloneBackend::with_binary("remote".into(), script);
        let error = failing
            .destination_exists(std::path::Path::new("/out.txt"))
            .await
            .unwrap_err();
        assert!(format!("{:#}", error).contains("destination check failed"));
        assert!(failing
            .rename_entry(
                &PathBuf::from("/src.txt"),
                &PathBuf::from("/out.txt"),
                false,
            )
            .await
            .is_err());
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn rclone_overwrite_failure_restores_existing_destination() -> Result<()> {
        let dir = tempfile::tempdir().unwrap();
        let (backend, root, _log) = fake_backend(dir.path());
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::create_dir_all(root.join("out")).unwrap();
        std::fs::write(root.join("src/inject-fail-src.txt"), b"new").unwrap();
        std::fs::write(root.join("out/old.txt"), b"old").unwrap();
        let result = backend
            .rename_entry(
                &PathBuf::from("/src/inject-fail-src.txt"),
                &PathBuf::from("/out/old.txt"),
                true,
            )
            .await;
        assert!(result.is_err());
        assert_eq!(std::fs::read(root.join("out/old.txt"))?, b"old");
        assert_eq!(std::fs::read(root.join("src/inject-fail-src.txt"))?, b"new");
        let entries: Vec<_> = std::fs::read_dir(root.join("out"))
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(entries, vec![std::ffi::OsString::from("old.txt")]);
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn rclone_copy_overwrite_replaces_destination_and_removes_backup() -> Result<()> {
        let dir = tempfile::tempdir().unwrap();
        let (backend, root, _log) = fake_backend(dir.path());
        std::fs::create_dir_all(root.join("out")).unwrap();
        std::fs::write(root.join("src.txt"), b"new").unwrap();
        std::fs::write(root.join("out/old.txt"), b"old").unwrap();
        let ctx = OperationContext::new(CancellationToken::new());
        backend
            .copy_entry(
                &PathBuf::from("/src.txt"),
                &PathBuf::from("/out/old.txt"),
                &CopyOptions {
                    overwrite: true,
                    recursive: false,
                },
                &ctx,
            )
            .await?;
        assert_eq!(std::fs::read(root.join("out/old.txt"))?, b"new");
        assert_eq!(std::fs::read(root.join("src.txt"))?, b"new");
        let entries: Vec<_> = std::fs::read_dir(root.join("out"))
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(entries, vec![std::ffi::OsString::from("old.txt")]);
        Ok(())
    }

    #[cfg(unix)]
    async fn wait_for_log_line(path: &std::path::Path, needle: &str) -> String {
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(3);
        loop {
            if let Ok(text) = std::fs::read_to_string(path) {
                if text.contains(needle) {
                    return text;
                }
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "rclone log never contained {needle:?}"
            );
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn rclone_transfer_session_reuses_read_process_and_ranges() -> Result<()> {
        let dir = tempfile::tempdir().unwrap();
        let (backend, root, log) = fake_backend(dir.path());
        std::fs::write(root.join("file.txt"), b"0123456789").unwrap();
        let mut session = backend.begin_transfer_session().expect("rclone session");
        let cancel = CancellationToken::new();
        let path = PathBuf::from("/file.txt");
        assert_eq!(session.read_range(&path, 0, 4, &cancel).await?, b"0123");
        assert_eq!(session.read_range(&path, 4, 4, &cancel).await?, b"4567");
        assert_eq!(session.read_range(&path, 8, 4, &cancel).await?, b"89");
        let logged = std::fs::read_to_string(&log)?;
        assert_eq!(
            logged
                .lines()
                .filter(|line| line.starts_with("cat|"))
                .count(),
            1,
            "log: {logged}"
        );
        session.close().await;
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn rclone_transfer_writer_stages_and_commits() -> Result<()> {
        let dir = tempfile::tempdir().unwrap();
        let (backend, root, log) = fake_backend(dir.path());
        let mut session = backend.begin_transfer_session().expect("rclone session");
        let cancel = CancellationToken::new();
        let target = PathBuf::from("/out/file.txt");
        let mut writer = session.begin_write(&target, 6, &cancel).await?;
        writer.write_chunk(b"abc").await?;
        let logged = wait_for_log_line(&log, "rcat|remote:/out/.tmado-part-").await;
        assert!(logged.contains("rcat"));
        assert!(!root.join("out/file.txt").exists());
        writer.write_chunk(b"def").await?;
        writer.finish().await?;
        assert_eq!(std::fs::read(root.join("out/file.txt"))?, b"abcdef");
        let entries: Vec<_> = std::fs::read_dir(root.join("out"))
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(entries, vec![std::ffi::OsString::from("file.txt")]);
        session.close().await;
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn rclone_transfer_writer_rejects_existing_and_aborts_staging() -> Result<()> {
        let dir = tempfile::tempdir().unwrap();
        let (backend, root, log) = fake_backend(dir.path());
        let cancel = CancellationToken::new();
        let target = PathBuf::from("/out.txt");
        std::fs::write(root.join("out.txt"), b"old").unwrap();
        let mut session = backend.begin_transfer_session().expect("rclone session");
        assert!(session.begin_write(&target, 3, &cancel).await.is_err());

        let overwrite = backend
            .prepare_transfer_overwrite(&target)
            .await?
            .expect("regular overwrite target");
        let mut writer = overwrite.begin().await?;
        writer.write_chunk(b"part").await?;
        wait_for_log_line(&log, "rcat|remote:/.tmado-part-").await;
        writer.abort().await;
        assert_eq!(std::fs::read(root.join("out.txt"))?, b"old");
        let entries: Vec<_> = std::fs::read_dir(&root)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert!(
            entries.iter().all(|name| !name.starts_with(".tmado-part-")),
            "staging left behind: {entries:?}"
        );
        drop(writer);
        session.close().await;
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn rclone_transfer_writer_overwrites_only_on_finish() -> Result<()> {
        let dir = tempfile::tempdir().unwrap();
        let (backend, root, _log) = fake_backend(dir.path());
        let target = PathBuf::from("/out.txt");
        std::fs::write(root.join("out.txt"), b"old").unwrap();
        let overwrite = backend
            .prepare_transfer_overwrite(&target)
            .await?
            .expect("regular overwrite target");
        let mut writer = overwrite.begin_sized(3).await?;
        writer.write_chunk(b"new").await?;
        assert_eq!(std::fs::read(root.join("out.txt"))?, b"old");
        writer.finish().await?;
        assert_eq!(std::fs::read(root.join("out.txt"))?, b"new");
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn rclone_destination_transfer_creates_and_overwrites_via_coordinator() -> Result<()> {
        use crate::core::local::LocalBackend;
        use crate::core::transfer::{
            transfer, transfer_with_resolver, ConflictDecision, ConflictResolver,
        };
        use std::sync::Arc;

        let dir = tempfile::tempdir().unwrap();
        let (backend, root, _log) = fake_backend(dir.path());
        std::fs::create_dir_all(root.join("out")).unwrap();
        let src_dir = dir.path().join("src");
        std::fs::create_dir_all(&src_dir).unwrap();
        let src = src_dir.join("file.txt");
        std::fs::write(&src, b"first").unwrap();

        let source: Arc<dyn StorageBackend> = Arc::new(LocalBackend);
        let destination: Arc<dyn StorageBackend> = Arc::new(backend);
        transfer(
            Arc::clone(&source),
            Arc::clone(&destination),
            vec![src.clone()],
            PathBuf::from("/out"),
            false,
            OperationContext::new(CancellationToken::new()),
        )
        .await?;
        assert_eq!(std::fs::read(root.join("out/file.txt"))?, b"first");

        std::fs::write(&src, b"second-longer").unwrap();
        let resolver: ConflictResolver = Arc::new(|prompt| {
            Box::pin(async move {
                assert_eq!(prompt.conflicts.len(), 1);
                assert!(prompt.conflicts[0].can_overwrite);
                Ok(vec![ConflictDecision::Overwrite])
            })
        });
        transfer_with_resolver(
            source,
            destination,
            vec![src],
            PathBuf::from("/out"),
            false,
            OperationContext::new(CancellationToken::new()),
            Some(resolver),
        )
        .await?;
        assert_eq!(std::fs::read(root.join("out/file.txt"))?, b"second-longer");
        Ok(())
    }

    #[cfg(unix)]
    fn write_hanging_rcat_script(dir: &std::path::Path, marker: &std::path::Path) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let script = dir.join("fake-rclone-hang-rcat");
        let body = format!(
            "#!/bin/sh\ncase \"$*\" in\n  *rcat*) echo $$ > '{}'; exec sleep 30 ;;\n  *lsjson*) exit 3 ;;\n  *) exit 0 ;;\nesac\n",
            marker.display()
        );
        std::fs::write(&script, body).unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        script
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn rclone_transfer_writer_abort_kills_rcat_child() -> Result<()> {
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("pid");
        let script = write_hanging_rcat_script(dir.path(), &marker);
        let backend = RcloneBackend::with_binary("remote".into(), script);
        let mut session = backend.begin_transfer_session().expect("rclone session");
        let cancel = CancellationToken::new();
        let target = PathBuf::from("/out.txt");
        let mut writer = session.begin_write(&target, 3, &cancel).await?;
        let pid = wait_for_pid_file(&marker).await;
        writer.write_chunk(b"abc").await?;
        writer.abort().await;
        assert_process_exited(pid).await;
        session.close().await;
        Ok(())
    }
}
