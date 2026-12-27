use crate::core::ssh::{build_ssh_watch_command, parse_watch_line, SshConnectionSpec};
use crate::tui::events::{BackendEvent, TuiEvent};
use anyhow::Result;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, Command};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

const WATCH_DEBOUNCE_MS: u64 = 200;

pub fn should_report_stop(
    generation: u64,
    active_generation: Option<u64>,
    watch_key: Option<&(PathBuf, SshConnectionSpec)>,
    current_dir: &Path,
    current_spec: Option<&SshConnectionSpec>,
) -> bool {
    active_generation == Some(generation)
        && watch_key.is_some_and(|(dir, spec)| dir == current_dir && Some(spec) == current_spec)
}

pub struct SshWatcher {
    handle: JoinHandle<()>,
}

impl SshWatcher {
    pub async fn start(
        spec: SshConnectionSpec,
        mode: &str,
        interval_ms: u64,
        watch_dir: &Path,
        tx: mpsc::Sender<TuiEvent>,
        generation: u64,
    ) -> Result<Self> {
        let (args, script) = build_ssh_watch_command(&spec, mode, watch_dir, interval_ms)?;
        let mut command = Command::new("ssh");
        crate::core::ssh::isolate_noninteractive_ssh(&mut command);
        command.args(args);
        Self::spawn_command(
            command,
            Some(script),
            watch_dir.to_path_buf(),
            tx,
            WATCH_DEBOUNCE_MS,
            generation,
        )
        .await
    }

    async fn spawn_command(
        mut command: Command,
        script: Option<String>,
        watch_dir: PathBuf,
        tx: mpsc::Sender<TuiEvent>,
        debounce_ms: u64,
        generation: u64,
    ) -> Result<Self> {
        command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        let mut child = command.spawn()?;
        if let Some(script) = script {
            let mut stdin = child
                .stdin
                .take()
                .ok_or_else(|| anyhow::anyhow!("watcher stdin unavailable"))?;
            stdin.write_all(script.as_bytes()).await?;
            stdin.flush().await?;
            drop(stdin);
        } else if let Some(stdin) = child.stdin.take() {
            drop(stdin);
        }
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| anyhow::anyhow!("watcher stdout unavailable"))?;
        if let Some(mut stderr) = child.stderr.take() {
            tokio::spawn(async move {
                let mut buf = [0u8; 1024];
                loop {
                    match stderr.read(&mut buf).await {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            let text = String::from_utf8_lossy(&buf[..n]);
                            log::debug!("ssh watcher stderr: {}", text.trim());
                        }
                    }
                }
            });
        }

        let (line_tx, mut line_rx) = mpsc::unbounded_channel::<PathBuf>();
        let error_tx = tx.clone();
        let reader_dir = watch_dir.clone();
        tokio::spawn(async move {
            let mut lines = BufReader::new(stdout).lines();
            let mut last_error: Option<String> = None;
            loop {
                match lines.next_line().await {
                    Ok(Some(line)) => {
                        if line.starts_with("TMADO_WATCH_ERROR") || line.starts_with("ERR\t") {
                            log::warn!("ssh watcher error: {}", line);
                            if last_error.as_deref() != Some(line.as_str()) {
                                let _ = error_tx.try_send(TuiEvent::Backend(
                                    BackendEvent::WatcherError {
                                        message: format!("remote watcher: {}", line),
                                    },
                                ));
                                last_error = Some(line);
                            }
                            continue;
                        }
                        if let Some(path) = parse_watch_line(&line, &reader_dir) {
                            last_error = None;
                            if line_tx.send(path).is_err() {
                                break;
                            }
                        }
                    }
                    Ok(None) => break,
                    Err(error) => {
                        log::debug!("ssh watcher stdout failed: {}", error);
                        break;
                    }
                }
            }
        });

        let handle = tokio::spawn(async move {
            let _child: Child = child;
            let mut pending: HashSet<PathBuf> = HashSet::new();
            let mut pending_since: Option<std::time::Instant> = None;
            let mut deadline: Option<tokio::time::Instant> = None;
            let debounce = Duration::from_millis(debounce_ms.max(1));
            loop {
                if let Some(when) = deadline {
                    tokio::select! {
                        item = line_rx.recv() => {
                            match item {
                                Some(path) => {
                                    pending.insert(path);
                                    let now = std::time::Instant::now();
                                    let first = *pending_since.get_or_insert(now);
                                    deadline = Some(tokio::time::Instant::from_std(
                                        crate::tui::handler::bounded_debounce_deadline(
                                            first,
                                            now,
                                            debounce,
                                            crate::tui::handler::MAX_WATCH_DEBOUNCE_WAIT,
                                        ),
                                    ));
                                }
                                None => break,
                            }
                        }
                        _ = tokio::time::sleep_until(when) => {
                            for path in pending.drain() {
                                if tx.send(TuiEvent::Backend(BackendEvent::FileChanged(path))).await.is_err() {
                                    return;
                                }
                            }
                            pending_since = None;
                            deadline = None;
                        }
                    }
                } else {
                    match line_rx.recv().await {
                        Some(path) => {
                            pending.insert(path);
                            let now = std::time::Instant::now();
                            pending_since = Some(now);
                            deadline = Some(tokio::time::Instant::from_std(
                                crate::tui::handler::bounded_debounce_deadline(
                                    now,
                                    now,
                                    debounce,
                                    crate::tui::handler::MAX_WATCH_DEBOUNCE_WAIT,
                                ),
                            ));
                        }
                        None => break,
                    }
                }
            }
            for path in pending.drain() {
                let _ = tx
                    .send(TuiEvent::Backend(BackendEvent::FileChanged(path)))
                    .await;
            }
            let _ = tx
                .send(TuiEvent::Backend(BackendEvent::SshWatcherStopped {
                    generation,
                }))
                .await;
        });
        Ok(Self { handle })
    }

    #[cfg(test)]
    pub async fn start_test_command(
        command: Command,
        watch_dir: PathBuf,
        tx: mpsc::Sender<TuiEvent>,
        debounce_ms: u64,
        generation: u64,
    ) -> Result<Self> {
        Self::spawn_command(command, None, watch_dir, tx, debounce_ms, generation).await
    }
}

impl Drop for SshWatcher {
    fn drop(&mut self) {
        self.handle.abort();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;
    use tokio::time::timeout;

    #[cfg(unix)]
    #[tokio::test]
    async fn dropping_watcher_kills_child_process() -> Result<()> {
        let dir = tempdir()?;
        let marker = dir.path().join("pid");
        let mut command = Command::new("sh");
        command
            .arg("-c")
            .arg(format!("echo $$ > '{}'; exec sleep 30", marker.display()));
        let (tx, _rx) = mpsc::channel(4);
        let watcher =
            SshWatcher::start_test_command(command, PathBuf::from("/remote"), tx, 30, 1).await?;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        let pid = loop {
            if let Ok(text) = std::fs::read_to_string(&marker) {
                if let Ok(pid) = text.trim().parse::<i32>() {
                    break pid;
                }
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "watcher child did not start"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        };
        drop(watcher);
        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        loop {
            if unsafe { libc::kill(pid, 0) } != 0 {
                break;
            }
            if tokio::time::Instant::now() >= deadline {
                unsafe {
                    libc::kill(pid, libc::SIGKILL);
                }
                panic!("watcher child {pid} survived watcher drop");
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        Ok(())
    }

    #[tokio::test]
    async fn test_ssh_watcher_debounces_events_and_maps_paths() -> Result<()> {
        let dir = tempdir()?;
        let watch_dir = dir.path().to_path_buf();
        let mut command = Command::new("sh");
        command.arg("-c").arg(
            "printf 'C\\tfirst.txt\\nC\\tsecond.txt\\n'; sleep 0.05; printf 'MODIFY\\t/tmp/abs.txt\\n'",
        );
        let (tx, mut rx) = mpsc::channel(16);
        let watcher = SshWatcher::start_test_command(command, watch_dir.clone(), tx, 30, 1).await?;
        let mut seen = HashSet::new();
        for _ in 0..3 {
            let event = timeout(Duration::from_secs(3), rx.recv())
                .await?
                .ok_or_else(|| anyhow::anyhow!("watch channel closed"))?;
            if let TuiEvent::Backend(BackendEvent::FileChanged(path)) = event {
                seen.insert(path);
            }
            if seen.len() >= 3 {
                break;
            }
        }
        assert!(seen.contains(&watch_dir.join("first.txt")));
        assert!(seen.contains(&watch_dir.join("second.txt")));
        assert!(seen.contains(&PathBuf::from("/tmp/abs.txt")));
        drop(watcher);
        Ok(())
    }

    #[tokio::test]
    async fn unexpected_exit_reports_once_after_pending_changes() -> Result<()> {
        let mut command = Command::new("sh");
        command.arg("-c").arg("printf 'C\\tfile.txt\\n'; exit 1");
        let (tx, mut rx) = mpsc::channel(16);
        let _watcher =
            SshWatcher::start_test_command(command, PathBuf::from("/remote"), tx.clone(), 200, 42)
                .await?;
        assert!(matches!(
            timeout(Duration::from_secs(3), rx.recv()).await?,
            Some(TuiEvent::Backend(BackendEvent::FileChanged(path))) if path == Path::new("/remote/file.txt")
        ));
        assert!(matches!(
            timeout(Duration::from_secs(3), rx.recv()).await?,
            Some(TuiEvent::Backend(BackendEvent::SshWatcherStopped {
                generation: 42
            }))
        ));
        assert!(timeout(Duration::from_millis(100), rx.recv())
            .await
            .is_err());
        Ok(())
    }

    #[tokio::test]
    async fn repeated_watcher_error_is_reported_once() -> Result<()> {
        let mut command = Command::new("sh");
        command
            .arg("-c")
            .arg("printf 'TMADO_WATCH_ERROR\\tboom\\nTMADO_WATCH_ERROR\\tboom\\n'; sleep 0.05");
        let (tx, mut rx) = mpsc::channel(16);
        let _watcher =
            SshWatcher::start_test_command(command, PathBuf::from("/remote"), tx, 30, 7).await?;
        let mut errors = 0;
        loop {
            let event = timeout(Duration::from_secs(3), rx.recv())
                .await?
                .ok_or_else(|| anyhow::anyhow!("watch channel closed"))?;
            match event {
                TuiEvent::Backend(BackendEvent::WatcherError { message }) => {
                    assert!(message.contains("boom"));
                    errors += 1;
                }
                TuiEvent::Backend(BackendEvent::SshWatcherStopped { generation }) => {
                    assert_eq!(generation, 7);
                    break;
                }
                _ => {}
            }
        }
        assert_eq!(errors, 1);
        Ok(())
    }

    #[tokio::test]
    async fn intentional_stop_does_not_report_failure() -> Result<()> {
        let mut command = Command::new("sh");
        command.arg("-c").arg("exec sleep 30");
        let (tx, mut rx) = mpsc::channel(16);
        let watcher =
            SshWatcher::start_test_command(command, PathBuf::from("/remote"), tx.clone(), 30, 1)
                .await?;
        drop(watcher);
        assert!(timeout(Duration::from_millis(200), rx.recv())
            .await
            .is_err());
        Ok(())
    }

    #[test]
    fn stop_notification_requires_current_watcher() -> Result<()> {
        let dest = crate::core::ssh::parse_ssh_destination("host")?;
        let spec = SshConnectionSpec::from_destination(
            dest,
            &crate::core::ssh::SshCliOptions::default(),
            &crate::core::config::SshConfig::default(),
        )?;
        let key = (PathBuf::from("/remote"), spec);
        assert!(should_report_stop(
            2,
            Some(2),
            Some(&key),
            Path::new("/remote"),
            Some(&key.1)
        ));
        assert!(!should_report_stop(
            1,
            Some(2),
            Some(&key),
            Path::new("/remote"),
            Some(&key.1)
        ));
        assert!(!should_report_stop(
            2,
            None,
            Some(&key),
            Path::new("/remote"),
            Some(&key.1)
        ));
        assert!(!should_report_stop(
            2,
            Some(2),
            Some(&key),
            Path::new("/other"),
            Some(&key.1)
        ));
        assert!(!should_report_stop(
            2,
            Some(2),
            Some(&key),
            Path::new("/remote"),
            None
        ));
        Ok(())
    }
}
