use crate::core::config::SshConfig;
use crate::core::ssh_pty::{read_master, write_master, SshPtyProcess};
use crate::core::{
    expand_path, BackendCapabilities, BackendKind, CopyOptions, FileInfo, FileKind, FileMetadata,
    MoveOptions, OperationContext, PreviewPolicy, StorageBackend, TransferSession,
    TransferWriteSession,
};
use anyhow::{anyhow, Context, Result};
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::{ChildStdin, ChildStdout, Command};
use tokio::sync::{mpsc, oneshot, Mutex as AsyncMutex, OwnedMutexGuard};
use tokio::time::Duration;
use tokio_util::sync::CancellationToken;

const SFTP_VERSION: u32 = 3;
const SFTP_READ_CHUNK: usize = 32 * 1024;
const MAX_SFTP_PACKET: usize = 32 * 1024 * 1024;
const MAX_SSH_CONNECT_TIMEOUT_MS: u64 = i32::MAX as u64 * 1000;

/// Authentication events contain untrusted terminal data and must never be logged.
///
/// Render PTY output as terminal data, not raw escape sequences sent to the
/// user's terminal. Forward input in chunks of at most 4096 bytes. The UI must
/// keep the input sender alive until `Finished`; closing it aborts the attempt.
/// Acknowledge every `Finished`, including stale or cancelled IDs, only after
/// its terminal input reader has stopped. `finished` is cancelled immediately
/// on completion so a queued `Started` can be recognized as stale.
pub enum SshAuthEvent {
    Started {
        id: u64,
        destination: String,
        initial_output: Vec<u8>,
        input: mpsc::Sender<Vec<u8>>,
        cancel: CancellationToken,
        finished: CancellationToken,
    },
    Output {
        id: u64,
        data: Vec<u8>,
    },
    Finished {
        id: u64,
        acknowledge: oneshot::Sender<()>,
    },
}

/// One broker must be shared across backend switches and all SFTP pool slots.
/// Each attempt caps output at 256 KiB and 8192 events. A missing terminal-release
/// acknowledgement fails the connection and disables this broker after 5 s.
pub struct SshAuthBroker {
    events: mpsc::UnboundedSender<SshAuthEvent>,
    serial: Arc<AsyncMutex<()>>,
    next_id: AtomicU64,
    unavailable: AtomicBool,
}

impl SshAuthBroker {
    pub fn channel() -> (Arc<Self>, mpsc::UnboundedReceiver<SshAuthEvent>) {
        let (events, receiver) = mpsc::unbounded_channel();
        (
            Arc::new(Self {
                events,
                serial: Arc::new(AsyncMutex::new(())),
                next_id: AtomicU64::new(1),
                unavailable: AtomicBool::new(false),
            }),
            receiver,
        )
    }
}

struct SshAuthAttempt {
    broker: Option<Arc<SshAuthBroker>>,
    id: u64,
    destination: String,
    cancel: CancellationToken,
    finished: CancellationToken,
    started: bool,
    lease: Option<OwnedMutexGuard<()>>,
    pending_ack: Option<oneshot::Receiver<()>>,
}

impl SshAuthAttempt {
    fn finish(&mut self) -> std::result::Result<(), ()> {
        self.finished.cancel();
        if !self.started {
            return Ok(());
        }
        self.started = false;
        let (acknowledge, receiver) = oneshot::channel();
        let broker = self.broker.as_ref().ok_or(())?;
        if broker
            .events
            .send(SshAuthEvent::Finished {
                id: self.id,
                acknowledge,
            })
            .is_err()
        {
            broker.unavailable.store(true, Ordering::Release);
            return Err(());
        }
        self.pending_ack = Some(receiver);
        Ok(())
    }
}

impl Drop for SshAuthAttempt {
    fn drop(&mut self) {
        let _ = self.finish();
        let acknowledgement = self.pending_ack.take();
        if let (Some(acknowledgement), Some(lease)) = (acknowledgement, self.lease.take()) {
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                let broker = self.broker.clone();
                handle.spawn(async move {
                    if !matches!(
                        tokio::time::timeout(Duration::from_secs(5), acknowledgement).await,
                        Ok(Ok(()))
                    ) {
                        if let Some(broker) = broker {
                            broker.unavailable.store(true, Ordering::Release);
                        }
                    }
                    drop(lease);
                });
            }
        }
    }
}

struct AuthInputBytes(Vec<u8>);

impl Drop for AuthInputBytes {
    fn drop(&mut self) {
        self.0.fill(0);
    }
}

struct AuthInputs(mpsc::Receiver<Vec<u8>>);

impl Drop for AuthInputs {
    fn drop(&mut self) {
        self.0.close();
        while let Ok(mut bytes) = self.0.try_recv() {
            bytes.fill(0);
        }
    }
}

async fn drive_ssh_auth(
    master: &tokio::io::unix::AsyncFd<std::os::fd::OwnedFd>,
    attempt: &mut SshAuthAttempt,
) -> std::result::Result<(), SftpError> {
    let (input, inputs) = mpsc::channel::<Vec<u8>>(32);
    let mut inputs = AuthInputs(inputs);
    let mut input = Some(input);
    let cancel = attempt.cancel.clone();
    let broker = attempt.broker.clone();
    let mut total_bytes = 0usize;
    let mut chunks = 0usize;
    let mut buf = [0u8; 4096];
    loop {
        tokio::select! {
            biased;
            _ = cancel.cancelled() => {
                return Err(SftpError::Transport("SSH authentication cancelled".to_string()));
            }
            _ = async {
                match &broker {
                    Some(broker) => broker.events.closed().await,
                    None => std::future::pending::<()>().await,
                }
            } => {
                return Err(SftpError::Transport("SSH authentication UI unavailable".to_string()));
            }
            bytes = inputs.0.recv(), if attempt.started => {
                let bytes = AuthInputBytes(bytes.ok_or_else(|| {
                    SftpError::Transport("SSH authentication input closed".to_string())
                })?);
                if bytes.0.len() > 4096 {
                    return Err(SftpError::Transport("SSH authentication input limit exceeded".to_string()));
                }
                tokio::select! {
                    _ = cancel.cancelled() => return Err(SftpError::Transport("SSH authentication cancelled".to_string())),
                    result = write_master(master, &bytes.0) => result.map_err(|error| {
                        SftpError::Transport(format!("SSH authentication input failed: {}", error))
                    })?,
                }
            }
            result = read_master(master, &mut buf) => {
                let n = result.map_err(|_| {
                    SftpError::Transport("SSH authentication terminal closed".to_string())
                })?;
                if n == 0 {
                    return Err(SftpError::Transport("SSH authentication terminal closed".to_string()));
                }
                total_bytes += n;
                chunks += 1;
                if total_bytes > 256 * 1024 || chunks > 8192 {
                    return Err(SftpError::Transport("SSH authentication output limit exceeded".to_string()));
                }
                let broker = broker.as_ref().ok_or_else(|| {
                    SftpError::Transport("SSH authentication requires an interactive terminal".to_string())
                })?;
                let data = buf[..n].to_vec();
                let event = if attempt.started {
                    SshAuthEvent::Output { id: attempt.id, data }
                } else {
                    SshAuthEvent::Started {
                        id: attempt.id,
                        destination: attempt.destination.clone(),
                        initial_output: data,
                        input: input.take().expect("authentication starts once"),
                        cancel: cancel.clone(),
                        finished: attempt.finished.clone(),
                    }
                };
                broker.events.send(event).map_err(|_| {
                    SftpError::Transport("SSH authentication UI unavailable".to_string())
                })?;
                attempt.started = true;
            }
        }
    }
}

// SFTP v3 packet types
const FXP_INIT: u8 = 1;
const FXP_VERSION: u8 = 2;
const FXP_OPEN: u8 = 3;
const FXP_CLOSE: u8 = 4;
const FXP_READ: u8 = 5;
const FXP_WRITE: u8 = 6;
const FXP_LSTAT: u8 = 7;
const FXP_SETSTAT: u8 = 9;
const FXP_OPENDIR: u8 = 11;
const FXP_READDIR: u8 = 12;
const FXP_REMOVE: u8 = 13;
const FXP_MKDIR: u8 = 14;
const FXP_RMDIR: u8 = 15;
const FXP_REALPATH: u8 = 16;
const FXP_STAT: u8 = 17;
const FXP_RENAME: u8 = 18;
const FXP_READLINK: u8 = 19;
const FXP_STATUS: u8 = 101;
const FXP_HANDLE: u8 = 102;
const FXP_DATA: u8 = 103;
const FXP_NAME: u8 = 104;
const FXP_ATTRS: u8 = 105;

const FX_OK: u32 = 0;
const FX_EOF: u32 = 1;

const FXF_READ: u32 = 0x0000_0001;
const FXF_WRITE: u32 = 0x0000_0002;
const FXF_CREAT: u32 = 0x0000_0008;
const FXF_TRUNC: u32 = 0x0000_0010;
const FXF_EXCL: u32 = 0x0000_0020;

const ATTR_SIZE: u32 = 0x0000_0001;
const ATTR_UIDGID: u32 = 0x0000_0002;
const ATTR_PERMISSIONS: u32 = 0x0000_0004;
const ATTR_ACMODTIME: u32 = 0x0000_0008;
const ATTR_EXTENDED: u32 = 0x8000_0000;

const S_IFMT: u32 = 0o170000;
const S_IFREG: u32 = 0o100000;
const S_IFDIR: u32 = 0o040000;
const S_IFLNK: u32 = 0o120000;

#[derive(Clone, Debug, Default)]
pub struct SshCliOptions {
    /// Destination passed with `--ssh [user@]host[:port]`.
    pub destination: Option<String>,
    /// `--ssh-option KEY=VALUE` (repeatable, maps to `-o KEY=VALUE`).
    pub options: Vec<String>,
    /// `--ssh-arg ARG` (repeatable, single raw ssh argv token).
    pub args: Vec<String>,
    /// `--ssh-config PATH` (maps to `-F PATH`).
    pub config_file: Option<PathBuf>,
    /// `--ssh-identity PATH` (maps to `-i PATH`).
    pub identity_file: Option<PathBuf>,
    /// `--ssh-jump DEST` (maps to `-J DEST`).
    pub jump_host: Option<String>,
}

impl SshCliOptions {
    pub fn has_extra_options(&self) -> bool {
        !self.options.is_empty()
            || !self.args.is_empty()
            || self.config_file.is_some()
            || self.identity_file.is_some()
            || self.jump_host.is_some()
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SshDestination {
    pub host: String,
    pub user: Option<String>,
    pub port: Option<u16>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SshConnectionSpec {
    pub host: String,
    pub user: Option<String>,
    pub port: Option<u16>,
    /// Resolved ssh argv tokens before the destination (options/config/defaults).
    pub extra_args: Vec<String>,
}

impl SshConnectionSpec {
    pub fn from_destination(
        dest: SshDestination,
        cli: &SshCliOptions,
        config: &SshConfig,
    ) -> Result<Self> {
        let mut extra_args = Vec::new();
        if let Some(path) = &cli.config_file {
            let path = expand_path(path);
            let value = path.to_string_lossy().to_string();
            validate_local_ssh_value(&value, "ssh config path")?;
            extra_args.push("-F".to_string());
            extra_args.push(value);
        }
        if let Some(path) = &cli.identity_file {
            let path = expand_path(path);
            let value = path.to_string_lossy().to_string();
            validate_local_ssh_value(&value, "ssh identity path")?;
            extra_args.push("-i".to_string());
            extra_args.push(value);
        }
        if let Some(jump) = &cli.jump_host {
            validate_ssh_jump(jump)?;
            extra_args.push("-J".to_string());
            extra_args.push(jump.clone());
        }
        for option in &cli.options {
            validate_ssh_option(option)?;
            extra_args.push("-o".to_string());
            extra_args.push(option.clone());
        }
        for arg in &cli.args {
            validate_ssh_raw_arg(arg)?;
            extra_args.push(arg.clone());
        }
        for option in &config.options {
            validate_ssh_option(option)?;
            extra_args.push("-o".to_string());
            extra_args.push(option.clone());
        }
        // OpenSSH uses the first value obtained for a keyword, so defaults are
        // appended after user/config options and only take effect if unset.
        if config.connect_timeout_ms > MAX_SSH_CONNECT_TIMEOUT_MS {
            anyhow::bail!(
                "storage.ssh.connect_timeout_ms exceeds the maximum of {} ms",
                MAX_SSH_CONNECT_TIMEOUT_MS
            );
        }
        let connect_secs = config.connect_timeout_ms.div_ceil(1000).max(1);
        extra_args.push("-o".to_string());
        extra_args.push(format!("ConnectTimeout={}", connect_secs));
        if config.keepalive_interval_sec > 0 {
            extra_args.push("-o".to_string());
            extra_args.push(format!(
                "ServerAliveInterval={}",
                config.keepalive_interval_sec
            ));
        }
        if config.keepalive_count_max > 0 {
            extra_args.push("-o".to_string());
            extra_args.push(format!(
                "ServerAliveCountMax={}",
                config.keepalive_count_max
            ));
        }
        Ok(Self {
            host: dest.host,
            user: dest.user,
            port: dest.port,
            extra_args,
        })
    }

    pub fn destination(&self) -> String {
        match &self.user {
            Some(user) => format!("{}@{}", user, self.host),
            None => self.host.clone(),
        }
    }

    pub fn display_destination(&self) -> String {
        let host = match &self.user {
            Some(user) => format!("{}@{}", user, self.host),
            None => self.host.clone(),
        };
        match self.port {
            Some(port) => format!("{}:{}", host, port),
            None => host,
        }
    }

    pub fn scope_id(&self) -> String {
        format!(
            "ssh://{}@{}:{}",
            self.user.as_deref().unwrap_or(""),
            self.host,
            self.port.unwrap_or(22)
        )
    }

    fn port_args(&self) -> Vec<String> {
        match self.port {
            Some(port) => vec!["-p".to_string(), port.to_string()],
            None => Vec::new(),
        }
    }

    /// Arguments for `ssh` itself, excluding the executable name.
    pub fn sftp_args(&self) -> Vec<String> {
        let mut args = vec!["-T".to_string()];
        args.extend(self.port_args());
        args.extend(self.extra_args.iter().cloned());
        args.push("-s".to_string());
        args.push(self.destination());
        args.push("sftp".to_string());
        args
    }

    pub fn tty_args(&self, remote_command: &str) -> Vec<String> {
        let mut args = vec!["-tt".to_string()];
        args.extend(self.port_args());
        args.extend(self.extra_args.iter().cloned());
        args.push(self.destination());
        args.push(remote_command.to_string());
        args
    }

    pub fn non_tty_args(&self, remote_command: &str) -> Vec<String> {
        let mut args = vec!["-T".to_string()];
        args.extend(self.port_args());
        args.extend(self.extra_args.iter().cloned());
        args.push(self.destination());
        args.push(remote_command.to_string());
        args
    }

    pub fn local_pty_command(&self, remote_command: &str) -> String {
        let mut argv = vec!["ssh".to_string()];
        argv.extend(self.tty_args(remote_command));
        argv.iter()
            .map(|arg| shell_quote(arg))
            .collect::<Vec<_>>()
            .join(" ")
    }
}

/// Isolate an auxiliary command that cannot present an authentication prompt.
/// This does not alter the user's SSH configuration or its BatchMode setting.
pub fn isolate_noninteractive_ssh(command: &mut Command) {
    command
        .env("SSH_ASKPASS_REQUIRE", "never")
        .env("SSH_ASKPASS", "/bin/false");
    unsafe {
        command.pre_exec(|| {
            if libc::setsid() == -1 {
                Err(std::io::Error::last_os_error())
            } else {
                Ok(())
            }
        });
    }
}

fn validate_local_ssh_value(value: &str, label: &str) -> Result<()> {
    if value.is_empty() || value.contains('\0') || value.contains('\n') || value.contains('\r') {
        anyhow::bail!("Invalid {}: empty or contains control characters", label);
    }
    Ok(())
}

pub fn validate_ssh_option(option: &str) -> Result<()> {
    if option.contains('\0') || option.contains('\n') || option.contains('\r') {
        anyhow::bail!("Invalid --ssh-option: control characters are not allowed");
    }
    let Some((key, _value)) = option.split_once('=') else {
        anyhow::bail!(
            "Invalid --ssh-option '{}': expected KEY=VALUE (e.g. ProxyJump=bastion)",
            option
        );
    };
    if key.is_empty() || !key.chars().all(|c| c.is_ascii_alphabetic()) {
        anyhow::bail!(
            "Invalid --ssh-option key '{}': expected an OpenSSH option keyword (letters only)",
            key
        );
    }
    Ok(())
}

fn validate_ssh_jump(value: &str) -> Result<()> {
    validate_local_ssh_value(value, "ssh jump host")?;
    if value.starts_with('-') || value.chars().any(|c| c.is_whitespace()) {
        anyhow::bail!("Invalid --ssh-jump '{}'", value);
    }
    Ok(())
}

pub fn validate_ssh_raw_arg(arg: &str) -> Result<()> {
    if arg.is_empty()
        || !arg.starts_with('-')
        || arg == "--"
        || arg.contains('\0')
        || arg.contains('\n')
        || arg.contains('\r')
    {
        anyhow::bail!(
            "Invalid --ssh-arg '{}': expected a single option token starting with '-' (use attached form for values)",
            arg
        );
    }
    const SEPARATE_VALUE_FLAGS: &[&str] = &[
        "-o", "-i", "-F", "-J", "-l", "-p", "-L", "-R", "-D", "-W", "-b", "-c", "-E", "-e", "-I",
        "-m", "-O", "-Q", "-S", "-w", "-B",
    ];
    if SEPARATE_VALUE_FLAGS.contains(&arg) {
        anyhow::bail!(
            "Invalid --ssh-arg '{}': this flag requires a value; use attached form (e.g. -i/path) or --ssh-option KEY=VALUE",
            arg
        );
    }
    Ok(())
}

pub fn parse_ssh_destination(raw: &str) -> Result<SshDestination> {
    if raw.is_empty() {
        anyhow::bail!("SSH destination is empty");
    }
    if raw.starts_with('-') {
        anyhow::bail!("SSH destination must not start with '-'");
    }
    if raw.chars().any(|c| c.is_whitespace() || c.is_control()) {
        anyhow::bail!("SSH destination contains whitespace or control characters");
    }
    let (user, host_port) = match raw.split_once('@') {
        Some((user, rest)) => {
            if user.is_empty() || user.contains('@') {
                anyhow::bail!("Invalid SSH user '{}'", user);
            }
            (Some(user.to_string()), rest)
        }
        None => (None, raw),
    };
    if host_port.is_empty() || host_port.starts_with('-') {
        anyhow::bail!("Invalid SSH host '{}'", host_port);
    }
    let (host, port) = if let Some(rest) = host_port.strip_prefix('[') {
        let Some(end) = rest.find(']') else {
            anyhow::bail!("Invalid bracketed SSH host '{}'", host_port);
        };
        let host = rest[..end].to_string();
        let after = &rest[end + 1..];
        let port = if after.is_empty() {
            None
        } else if let Some(p) = after.strip_prefix(':') {
            Some(parse_port(p)?)
        } else {
            anyhow::bail!("Invalid SSH host '{}'", host_port);
        };
        (host, port)
    } else if host_port.matches(':').count() == 1 {
        let (host, port) = host_port.split_once(':').expect("colon exists");
        (host.to_string(), Some(parse_port(port)?))
    } else {
        (host_port.to_string(), None)
    };
    if host.is_empty() || host.contains('/') {
        anyhow::bail!("Invalid SSH host '{}'", host);
    }
    Ok(SshDestination { host, user, port })
}

fn parse_port(raw: &str) -> Result<u16> {
    let port: u16 = raw
        .parse()
        .map_err(|_| anyhow!("Invalid SSH port '{}'", raw))?;
    if port == 0 {
        anyhow::bail!("Invalid SSH port '{}'", raw);
    }
    Ok(port)
}

pub fn percent_decode_path(raw: &str) -> Result<String> {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            if i + 2 >= bytes.len() {
                anyhow::bail!("Invalid percent escape in SSH path");
            }
            let hex = std::str::from_utf8(&bytes[i + 1..i + 3])
                .map_err(|_| anyhow!("Invalid percent escape in SSH path"))?;
            let value = u8::from_str_radix(hex, 16)
                .map_err(|_| anyhow!("Invalid percent escape in SSH path"))?;
            out.push(value);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).map_err(|_| anyhow!("SSH path is not valid UTF-8"))
}

/// Parse `ssh://[user@]host[:port][/path]`.
/// Returns the destination and an optional percent-decoded POSIX path.
pub fn parse_ssh_uri(raw: &str) -> Result<(SshDestination, Option<String>)> {
    let Some(rest) = raw.strip_prefix("ssh://") else {
        anyhow::bail!("Not an ssh:// URI");
    };
    if rest.is_empty() {
        anyhow::bail!("SSH URI has no host");
    }
    let (authority, path) = match rest.find('/') {
        Some(idx) => (&rest[..idx], Some(percent_decode_path(&rest[idx..])?)),
        None => (rest, None),
    };
    let dest = parse_ssh_destination(authority)?;
    Ok((dest, path))
}

pub fn resolve_remote_path(input: &str, base: &Path, home: &Path) -> PathBuf {
    if input == "~" {
        home.to_path_buf()
    } else if let Some(rest) = input.strip_prefix("~/") {
        home.join(rest)
    } else if input.starts_with('/') {
        PathBuf::from(input)
    } else if input.is_empty() || input == "." {
        base.to_path_buf()
    } else {
        base.join(input)
    }
}

pub fn shell_quote(value: &str) -> String {
    if value.is_empty() {
        return "''".to_string();
    }
    let mut out = String::with_capacity(value.len() + 2);
    out.push('\'');
    for ch in value.chars() {
        if ch == '\'' {
            out.push_str("'\\''");
        } else {
            out.push(ch);
        }
    }
    out.push('\'');
    out
}

pub fn path_for_remote(path: &Path) -> String {
    let value = path.to_string_lossy().replace('\\', "/");
    if value.is_empty() {
        ".".to_string()
    } else {
        value
    }
}

pub fn sudo_wrap_command(command: &str) -> String {
    format!("sudo -- sh -c {}", shell_quote(command))
}

pub fn remote_command_in_dir(cwd: &Path, command: &str) -> String {
    format!(
        "cd -- {} && {}",
        shell_quote(&path_for_remote(cwd)),
        command
    )
}

pub fn remote_shell_command(cwd: &Path, shell_config: Option<&str>) -> String {
    let shell = shell_config.unwrap_or("\"${SHELL:-/bin/sh}\"");
    format!(
        "cd -- {} && exec {}",
        shell_quote(&path_for_remote(cwd)),
        shell
    )
}

pub fn remote_editor_command(cwd: &Path, editor_config: Option<&str>, target: &Path) -> String {
    let editor = editor_config.unwrap_or("\"${EDITOR:-vim}\"");
    format!(
        "cd -- {} && {} {}",
        shell_quote(&path_for_remote(cwd)),
        editor,
        shell_quote(&path_for_remote(target))
    )
}

// ---------------------------------------------------------------------------
// Minimal SFTP v3 client over OpenSSH `ssh -s <dest> sftp`
// ---------------------------------------------------------------------------

#[derive(Debug, thiserror::Error)]
pub enum SftpError {
    #[error("SSH/SFTP transport error: {0}")]
    Transport(String),
    #[error("SFTP protocol error: {0}")]
    Protocol(String),
    #[error("SFTP error ({code}): {message}")]
    Status { code: u32, message: String },
}

impl SftpError {
    fn is_transport(&self) -> bool {
        matches!(self, SftpError::Transport(_) | SftpError::Protocol(_))
    }
}

#[derive(Clone, Debug, Default)]
pub struct SftpAttrs {
    pub size: Option<u64>,
    pub permissions: Option<u32>,
    pub atime: Option<u32>,
    pub mtime: Option<u32>,
    pub uid: Option<u32>,
    pub gid: Option<u32>,
}

#[derive(Clone, Debug)]
pub struct SftpDirEntry {
    pub name: String,
    pub attrs: SftpAttrs,
}

#[derive(Debug)]
enum SftpResult {
    Status,
    Eof,
    Handle(Vec<u8>),
    Data(Vec<u8>),
    Entries(Vec<SftpDirEntry>),
    Attrs(SftpAttrs),
    Text(String),
}

#[derive(Debug)]
#[allow(dead_code)]
enum SftpCommand {
    RealPath(String),
    List(String),
    Lstat(String),
    Stat(String),
    Read(String),
    ReadRange(String, u64, u64),
    ReadLink(String),
    Write(String, Vec<u8>),
    Remove(String),
    Mkdir(String),
    Rmdir(String),
    Rename(String, String),
    SetStat(String, SftpAttrs),
    Hash(String),
}

impl SftpCommand {
    fn retry_clone(&self) -> Option<Self> {
        match self {
            SftpCommand::RealPath(p) => Some(SftpCommand::RealPath(p.clone())),
            SftpCommand::List(p) => Some(SftpCommand::List(p.clone())),
            SftpCommand::Lstat(p) => Some(SftpCommand::Lstat(p.clone())),
            SftpCommand::Stat(p) => Some(SftpCommand::Stat(p.clone())),
            SftpCommand::Read(p) => Some(SftpCommand::Read(p.clone())),
            SftpCommand::ReadRange(p, o, l) => Some(SftpCommand::ReadRange(p.clone(), *o, *l)),
            SftpCommand::ReadLink(p) => Some(SftpCommand::ReadLink(p.clone())),
            SftpCommand::Hash(p) => Some(SftpCommand::Hash(p.clone())),
            SftpCommand::SetStat(p, attrs) => Some(SftpCommand::SetStat(p.clone(), attrs.clone())),
            SftpCommand::Write(_, _)
            | SftpCommand::Remove(_)
            | SftpCommand::Mkdir(_)
            | SftpCommand::Rmdir(_)
            | SftpCommand::Rename(_, _) => None,
        }
    }
}

#[async_trait]
pub trait RemoteSftp: Send + Sync {
    fn supports_transfer_write(&self) -> bool {
        false
    }
    async fn begin_transfer_write(&self, _path: &str) -> Result<Box<dyn TransferWriteSession>> {
        anyhow::bail!("Streaming exclusive creation is unavailable for this SFTP transport")
    }
    async fn begin_transfer_overwrite(&self, _path: &str) -> Result<Box<dyn TransferWriteSession>> {
        anyhow::bail!("Streaming overwrite is unavailable for this SFTP transport")
    }
    fn begin_transfer_session(&self) -> Option<Box<dyn TransferSession>> {
        None
    }
    async fn realpath(&self, path: &str) -> std::result::Result<String, SftpError>;
    async fn list_dir(&self, path: &str) -> std::result::Result<Vec<SftpDirEntry>, SftpError>;
    async fn list_dir_cancellable(
        &self,
        path: &str,
        cancel: CancellationToken,
    ) -> std::result::Result<Vec<SftpDirEntry>, SftpError> {
        tokio::select! {
            result = self.list_dir(path) => result,
            _ = cancel.cancelled() => Err(SftpError::Transport("SFTP request cancelled".to_string())),
        }
    }
    async fn lstat(&self, path: &str) -> std::result::Result<SftpAttrs, SftpError>;
    async fn stat(&self, path: &str) -> std::result::Result<SftpAttrs, SftpError>;
    async fn read_file(&self, path: &str) -> std::result::Result<Vec<u8>, SftpError>;
    async fn read_range(
        &self,
        path: &str,
        offset: u64,
        length: u64,
    ) -> std::result::Result<Vec<u8>, SftpError>;
    async fn read_range_cancellable(
        &self,
        path: &str,
        offset: u64,
        length: u64,
        cancel: CancellationToken,
    ) -> std::result::Result<Vec<u8>, SftpError> {
        tokio::select! {
            result = self.read_range(path, offset, length) => result,
            _ = cancel.cancelled() => Err(SftpError::Transport("SFTP request cancelled".to_string())),
        }
    }
    async fn write_file(&self, path: &str, data: &[u8]) -> std::result::Result<(), SftpError>;
    async fn remove_file(&self, path: &str) -> std::result::Result<(), SftpError>;
    async fn mkdir(&self, _path: &str) -> std::result::Result<(), SftpError> {
        Err(SftpError::Protocol(
            "MKDIR is not supported by this SFTP transport".to_string(),
        ))
    }
    async fn rmdir(&self, _path: &str) -> std::result::Result<(), SftpError> {
        Err(SftpError::Protocol(
            "RMDIR is not supported by this SFTP transport".to_string(),
        ))
    }
    async fn rename(&self, _from: &str, _to: &str) -> std::result::Result<(), SftpError> {
        Err(SftpError::Protocol(
            "RENAME is not supported by this SFTP transport".to_string(),
        ))
    }
    async fn set_stat(
        &self,
        _path: &str,
        _attrs: &SftpAttrs,
    ) -> std::result::Result<(), SftpError> {
        Err(SftpError::Protocol(
            "SETSTAT is not supported by this SFTP transport".to_string(),
        ))
    }
    async fn hash_file(&self, path: &str) -> std::result::Result<String, SftpError>;
    async fn read_link(&self, path: &str) -> std::result::Result<String, SftpError>;
}

struct SftpReader<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> SftpReader<'a> {
    fn new(bytes: &'a [u8]) -> Self {
        Self { bytes, pos: 0 }
    }

    fn take(&mut self, n: usize) -> std::result::Result<&'a [u8], SftpError> {
        if self.pos + n > self.bytes.len() {
            return Err(SftpError::Protocol("truncated SFTP packet".to_string()));
        }
        let out = &self.bytes[self.pos..self.pos + n];
        self.pos += n;
        Ok(out)
    }

    fn u32(&mut self) -> std::result::Result<u32, SftpError> {
        let b = self.take(4)?;
        Ok(u32::from_be_bytes([b[0], b[1], b[2], b[3]]))
    }

    fn u64(&mut self) -> std::result::Result<u64, SftpError> {
        let b = self.take(8)?;
        Ok(u64::from_be_bytes([
            b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7],
        ]))
    }

    fn string(&mut self) -> std::result::Result<Vec<u8>, SftpError> {
        let len = self.u32()? as usize;
        Ok(self.take(len)?.to_vec())
    }

    fn string_lossy(&mut self) -> std::result::Result<String, SftpError> {
        Ok(String::from_utf8_lossy(&self.string()?).to_string())
    }

    fn attrs(&mut self) -> std::result::Result<SftpAttrs, SftpError> {
        let flags = self.u32()?;
        let mut attrs = SftpAttrs::default();
        if flags & ATTR_SIZE != 0 {
            attrs.size = Some(self.u64()?);
        }
        if flags & ATTR_UIDGID != 0 {
            attrs.uid = Some(self.u32()?);
            attrs.gid = Some(self.u32()?);
        }
        if flags & ATTR_PERMISSIONS != 0 {
            attrs.permissions = Some(self.u32()?);
        }
        if flags & ATTR_ACMODTIME != 0 {
            attrs.atime = Some(self.u32()?);
            attrs.mtime = Some(self.u32()?);
        }
        if flags & ATTR_EXTENDED != 0 {
            let count = self.u32()?;
            for _ in 0..count {
                let _kind = self.string()?;
                let _data = self.string()?;
            }
        }
        Ok(attrs)
    }
}

fn put_u32(buf: &mut Vec<u8>, value: u32) {
    buf.extend_from_slice(&value.to_be_bytes());
}

fn put_u64(buf: &mut Vec<u8>, value: u64) {
    buf.extend_from_slice(&value.to_be_bytes());
}

fn put_string(buf: &mut Vec<u8>, value: &[u8]) {
    put_u32(buf, value.len() as u32);
    buf.extend_from_slice(value);
}

fn put_attrs(buf: &mut Vec<u8>, attrs: &SftpAttrs) {
    let mut flags = 0u32;
    if attrs.size.is_some() {
        flags |= ATTR_SIZE;
    }
    if attrs.uid.is_some() || attrs.gid.is_some() {
        flags |= ATTR_UIDGID;
    }
    if attrs.permissions.is_some() {
        flags |= ATTR_PERMISSIONS;
    }
    if attrs.atime.is_some() || attrs.mtime.is_some() {
        flags |= ATTR_ACMODTIME;
    }
    put_u32(buf, flags);
    if let Some(size) = attrs.size {
        put_u64(buf, size);
    }
    if flags & ATTR_UIDGID != 0 {
        put_u32(buf, attrs.uid.unwrap_or(u32::MAX));
        put_u32(buf, attrs.gid.unwrap_or(u32::MAX));
    }
    if let Some(permissions) = attrs.permissions {
        put_u32(buf, permissions);
    }
    if flags & ATTR_ACMODTIME != 0 {
        put_u32(buf, attrs.atime.unwrap_or(0));
        put_u32(buf, attrs.mtime.unwrap_or(0));
    }
}

fn parse_sftp_packet(packet: &[u8]) -> std::result::Result<SftpResult, SftpError> {
    if packet.is_empty() {
        return Err(SftpError::Protocol("empty SFTP packet".to_string()));
    }
    let typ = packet[0];
    let mut reader = SftpReader::new(&packet[1..]);
    let _id = reader.u32()?;
    match typ {
        FXP_STATUS => {
            let code = reader.u32()?;
            let message = reader.string_lossy().unwrap_or_default();
            let _lang = reader.string_lossy().unwrap_or_default();
            match code {
                FX_OK => Ok(SftpResult::Status),
                FX_EOF => Ok(SftpResult::Eof),
                _ => Err(SftpError::Status { code, message }),
            }
        }
        FXP_HANDLE => Ok(SftpResult::Handle(reader.string()?)),
        FXP_DATA => Ok(SftpResult::Data(reader.string()?)),
        FXP_NAME => {
            let count = reader.u32()?;
            let mut entries = Vec::with_capacity(count.min(4096) as usize);
            for _ in 0..count {
                let name = reader.string_lossy()?;
                let _longname = reader.string_lossy()?;
                let attrs = reader.attrs()?;
                entries.push(SftpDirEntry { name, attrs });
            }
            Ok(SftpResult::Entries(entries))
        }
        FXP_ATTRS => Ok(SftpResult::Attrs(reader.attrs()?)),
        _ => Err(SftpError::Protocol(format!(
            "unexpected SFTP response type {}",
            typ
        ))),
    }
}

struct SftpClient {
    process: SshPtyProcess,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    pty_drain: Option<tokio::task::JoinHandle<()>>,
    next_id: u32,
}

impl SftpClient {
    async fn connect(
        spec: &SshConnectionSpec,
        broker: Option<Arc<SshAuthBroker>>,
    ) -> std::result::Result<Self, SftpError> {
        let mut command = Command::new("ssh");
        command.args(spec.sftp_args());
        Self::connect_command(command, spec.display_destination(), broker).await
    }

    async fn connect_command(
        command: Command,
        destination: String,
        broker: Option<Arc<SshAuthBroker>>,
    ) -> std::result::Result<Self, SftpError> {
        // Hold the broker lock for the entire handshake, including output and
        // user input, but not for the lifetime of an established connection.
        let lease = match &broker {
            Some(broker) => Some(Arc::clone(&broker.serial).lock_owned().await),
            None => None,
        };
        if broker.as_ref().is_some_and(|broker| {
            broker.unavailable.load(Ordering::Acquire) || broker.events.is_closed()
        }) {
            return Err(SftpError::Transport(
                "SSH authentication UI unavailable".to_string(),
            ));
        }
        let mut attempt = SshAuthAttempt {
            id: broker
                .as_ref()
                .map(|broker| broker.next_id.fetch_add(1, Ordering::Relaxed))
                .unwrap_or(0),
            broker: broker.clone(),
            destination,
            cancel: CancellationToken::new(),
            finished: CancellationToken::new(),
            started: false,
            lease,
            pending_ack: None,
        };
        let mut process = SshPtyProcess::spawn(command)
            .map_err(|e| SftpError::Transport(format!("failed to start ssh: {}", e)))?;
        let stdin = process
            .child
            .stdin
            .take()
            .ok_or_else(|| SftpError::Transport("ssh stdin unavailable".to_string()))?;
        let stdout = process
            .child
            .stdout
            .take()
            .ok_or_else(|| SftpError::Transport("ssh stdout unavailable".to_string()))?;
        let master = Arc::clone(&process.master);
        let mut client = Self {
            process,
            stdin,
            stdout: BufReader::new(stdout),
            pty_drain: None,
            next_id: 1,
        };
        let result = tokio::select! {
            biased;
            result = client.handshake() => result,
            result = drive_ssh_auth(&master, &mut attempt) => result,
        };
        if result.is_err() {
            client.kill().await;
        }
        attempt
            .finish()
            .map_err(|_| SftpError::Transport("SSH authentication UI unavailable".to_string()))?;
        if let Some(acknowledgement) = attempt.pending_ack.as_mut() {
            match tokio::time::timeout(Duration::from_secs(5), acknowledgement).await {
                Ok(Ok(())) => {
                    attempt.pending_ack = None;
                }
                _ => {
                    attempt.pending_ack = None;
                    if let Some(broker) = &broker {
                        broker.unavailable.store(true, Ordering::Release);
                    }
                    return Err(SftpError::Transport(
                        "SSH authentication UI did not release the terminal".to_string(),
                    ));
                }
            }
        }
        if attempt.cancel.is_cancelled() {
            return Err(SftpError::Transport(
                "SSH authentication cancelled".to_string(),
            ));
        }
        drop(attempt);
        result?;
        client.pty_drain = Some(tokio::spawn(async move {
            let mut buf = [0u8; 4096];
            while matches!(read_master(&master, &mut buf).await, Ok(n) if n > 0) {}
        }));
        Ok(client)
    }

    fn transport_error(&self, message: impl Into<String>) -> SftpError {
        SftpError::Transport(message.into())
    }

    async fn write_frame(&mut self, payload: &[u8]) -> std::result::Result<(), SftpError> {
        let mut frame = Vec::with_capacity(4 + payload.len());
        put_u32(&mut frame, payload.len() as u32);
        frame.extend_from_slice(payload);
        if let Err(e) = self.stdin.write_all(&frame).await {
            return Err(self.transport_error(format!("write failed: {}", e)));
        }
        if let Err(e) = self.stdin.flush().await {
            return Err(self.transport_error(format!("flush failed: {}", e)));
        }
        Ok(())
    }

    async fn read_packet(&mut self) -> std::result::Result<Vec<u8>, SftpError> {
        let mut len_buf = [0u8; 4];
        if let Err(e) = self.stdout.read_exact(&mut len_buf).await {
            return Err(self.transport_error(format!("read failed: {}", e)));
        }
        let len = u32::from_be_bytes(len_buf) as usize;
        if len == 0 || len > MAX_SFTP_PACKET {
            return Err(SftpError::Protocol(format!(
                "invalid SFTP packet length {}",
                len
            )));
        }
        let mut packet = vec![0u8; len];
        if let Err(e) = self.stdout.read_exact(&mut packet).await {
            return Err(self.transport_error(format!("read packet failed: {}", e)));
        }
        Ok(packet)
    }

    async fn handshake(&mut self) -> std::result::Result<(), SftpError> {
        let mut payload = Vec::new();
        payload.push(FXP_INIT);
        put_u32(&mut payload, SFTP_VERSION);
        self.write_frame(&payload).await?;
        let packet = self.read_packet().await?;
        if packet.len() < 5 || packet[0] != FXP_VERSION {
            return Err(SftpError::Protocol(
                "unexpected SFTP handshake response".to_string(),
            ));
        }
        let version = u32::from_be_bytes([packet[1], packet[2], packet[3], packet[4]]);
        if version != SFTP_VERSION {
            return Err(SftpError::Protocol(format!(
                "unsupported SFTP version {}",
                version
            )));
        }
        Ok(())
    }

    async fn request(
        &mut self,
        typ: u8,
        body: &[u8],
    ) -> std::result::Result<(u8, Vec<u8>), SftpError> {
        let id = self.next_id;
        self.next_id = self.next_id.wrapping_add(1).max(1);
        let mut payload = Vec::with_capacity(5 + body.len());
        payload.push(typ);
        put_u32(&mut payload, id);
        payload.extend_from_slice(body);
        self.write_frame(&payload).await?;
        let packet = self.read_packet().await?;
        let mut reader = SftpReader::new(&packet);
        let response_type = reader
            .take(1)
            .map_err(|_| SftpError::Protocol("empty SFTP response".to_string()))?[0];
        let response_id = reader.u32()?;
        if response_id != id {
            return Err(SftpError::Protocol(format!(
                "SFTP response id mismatch: expected {}, got {}",
                id, response_id
            )));
        }
        let body = packet[5..].to_vec();
        Ok((response_type, body))
    }

    async fn request_result(
        &mut self,
        typ: u8,
        body: &[u8],
    ) -> std::result::Result<SftpResult, SftpError> {
        let (response_type, response_body) = self.request(typ, body).await?;
        let mut packet = Vec::with_capacity(1 + 4 + response_body.len());
        packet.push(response_type);
        packet.extend_from_slice(&0u32.to_be_bytes());
        packet.extend_from_slice(&response_body);
        parse_sftp_packet(&packet)
    }

    async fn open_handle(
        &mut self,
        path: &str,
        flags: u32,
    ) -> std::result::Result<Vec<u8>, SftpError> {
        let mut body = Vec::new();
        put_string(&mut body, path.as_bytes());
        put_u32(&mut body, flags);
        put_u32(&mut body, 0); // empty attrs
        match self.request_result(FXP_OPEN, &body).await? {
            SftpResult::Handle(handle) => Ok(handle),
            other => Err(SftpError::Protocol(format!(
                "unexpected OPEN response: {:?}",
                other
            ))),
        }
    }

    async fn close_handle(&mut self, handle: &[u8]) {
        let mut body = Vec::new();
        put_string(&mut body, handle);
        let _ = self.request_result(FXP_CLOSE, &body).await;
    }

    async fn read_chunk(
        &mut self,
        handle: &[u8],
        offset: u64,
        length: u32,
    ) -> std::result::Result<Option<Vec<u8>>, SftpError> {
        let mut body = Vec::new();
        put_string(&mut body, handle);
        put_u64(&mut body, offset);
        put_u32(&mut body, length);
        match self.request_result(FXP_READ, &body).await? {
            SftpResult::Data(data) => {
                if data.is_empty() {
                    Ok(None)
                } else {
                    Ok(Some(data))
                }
            }
            SftpResult::Eof => Ok(None),
            other => Err(SftpError::Protocol(format!(
                "unexpected READ response: {:?}",
                other
            ))),
        }
    }

    async fn read_all_from_handle(
        &mut self,
        handle: &[u8],
        mut offset: u64,
        mut remaining: Option<u64>,
    ) -> std::result::Result<Vec<u8>, SftpError> {
        let mut out = Vec::new();
        loop {
            let request_len = match remaining {
                Some(0) => break,
                Some(rem) => rem.min(SFTP_READ_CHUNK as u64) as u32,
                None => SFTP_READ_CHUNK as u32,
            };
            match self.read_chunk(handle, offset, request_len).await? {
                Some(data) => {
                    offset = offset.saturating_add(data.len() as u64);
                    if let Some(rem) = remaining.as_mut() {
                        *rem = rem.saturating_sub(data.len() as u64);
                    }
                    out.extend_from_slice(&data);
                }
                None => break,
            }
        }
        Ok(out)
    }

    async fn command(&mut self, cmd: SftpCommand) -> std::result::Result<SftpResult, SftpError> {
        match cmd {
            SftpCommand::RealPath(path) => {
                let mut body = Vec::new();
                put_string(&mut body, path.as_bytes());
                match self.request_result(FXP_REALPATH, &body).await? {
                    SftpResult::Entries(entries) => entries
                        .into_iter()
                        .next()
                        .map(|e| SftpResult::Text(e.name))
                        .ok_or_else(|| SftpError::Protocol("empty REALPATH response".to_string())),
                    other => Err(SftpError::Protocol(format!(
                        "unexpected REALPATH response: {:?}",
                        other
                    ))),
                }
            }
            SftpCommand::List(path) => {
                let mut body = Vec::new();
                put_string(&mut body, path.as_bytes());
                let handle = match self.request_result(FXP_OPENDIR, &body).await? {
                    SftpResult::Handle(handle) => handle,
                    other => {
                        return Err(SftpError::Protocol(format!(
                            "unexpected OPENDIR response: {:?}",
                            other
                        )))
                    }
                };
                let mut entries = Vec::new();
                loop {
                    let mut read_body = Vec::new();
                    put_string(&mut read_body, &handle);
                    match self.request_result(FXP_READDIR, &read_body).await {
                        Ok(SftpResult::Entries(mut batch)) => entries.append(&mut batch),
                        Ok(SftpResult::Eof) => break,
                        Ok(other) => {
                            self.close_handle(&handle).await;
                            return Err(SftpError::Protocol(format!(
                                "unexpected READDIR response: {:?}",
                                other
                            )));
                        }
                        Err(e) => {
                            self.close_handle(&handle).await;
                            return Err(e);
                        }
                    }
                }
                self.close_handle(&handle).await;
                Ok(SftpResult::Entries(entries))
            }
            SftpCommand::Lstat(path) => {
                let mut body = Vec::new();
                put_string(&mut body, path.as_bytes());
                match self.request_result(FXP_LSTAT, &body).await? {
                    SftpResult::Attrs(attrs) => Ok(SftpResult::Attrs(attrs)),
                    other => Err(SftpError::Protocol(format!(
                        "unexpected LSTAT response: {:?}",
                        other
                    ))),
                }
            }
            SftpCommand::Stat(path) => {
                let mut body = Vec::new();
                put_string(&mut body, path.as_bytes());
                match self.request_result(FXP_STAT, &body).await? {
                    SftpResult::Attrs(attrs) => Ok(SftpResult::Attrs(attrs)),
                    other => Err(SftpError::Protocol(format!(
                        "unexpected STAT response: {:?}",
                        other
                    ))),
                }
            }
            SftpCommand::Read(path) => {
                let handle = self.open_handle(&path, FXF_READ).await?;
                let result = self.read_all_from_handle(&handle, 0, None).await;
                self.close_handle(&handle).await;
                result.map(SftpResult::Data)
            }
            SftpCommand::ReadRange(path, offset, length) => {
                let handle = self.open_handle(&path, FXF_READ).await?;
                let result = self
                    .read_all_from_handle(&handle, offset, Some(length))
                    .await;
                self.close_handle(&handle).await;
                result.map(SftpResult::Data)
            }
            SftpCommand::ReadLink(path) => {
                let mut body = Vec::new();
                put_string(&mut body, path.as_bytes());
                match self.request_result(FXP_READLINK, &body).await? {
                    SftpResult::Entries(entries) => entries
                        .into_iter()
                        .next()
                        .map(|entry| SftpResult::Text(entry.name))
                        .ok_or_else(|| SftpError::Protocol("empty READLINK response".to_string())),
                    other => Err(SftpError::Protocol(format!(
                        "unexpected READLINK response: {:?}",
                        other
                    ))),
                }
            }
            SftpCommand::Write(path, data) => {
                let handle = self
                    .open_handle(&path, FXF_WRITE | FXF_CREAT | FXF_TRUNC)
                    .await?;
                let mut offset = 0u64;
                let mut result = Ok(SftpResult::Status);
                for chunk in data.chunks(SFTP_READ_CHUNK) {
                    let mut body = Vec::new();
                    put_string(&mut body, &handle);
                    put_u64(&mut body, offset);
                    put_string(&mut body, chunk);
                    match self.request_result(FXP_WRITE, &body).await {
                        Ok(SftpResult::Status) => offset += chunk.len() as u64,
                        Ok(other) => {
                            result = Err(SftpError::Protocol(format!(
                                "unexpected WRITE response: {:?}",
                                other
                            )));
                            break;
                        }
                        Err(e) => {
                            result = Err(e);
                            break;
                        }
                    }
                }
                self.close_handle(&handle).await;
                result
            }
            SftpCommand::Remove(path) => {
                let mut body = Vec::new();
                put_string(&mut body, path.as_bytes());
                match self.request_result(FXP_REMOVE, &body).await? {
                    SftpResult::Status => Ok(SftpResult::Status),
                    other => Err(SftpError::Protocol(format!(
                        "unexpected REMOVE response: {:?}",
                        other
                    ))),
                }
            }
            SftpCommand::Mkdir(path) => {
                let mut body = Vec::new();
                put_string(&mut body, path.as_bytes());
                put_u32(&mut body, 0);
                match self.request_result(FXP_MKDIR, &body).await? {
                    SftpResult::Status => Ok(SftpResult::Status),
                    other => Err(SftpError::Protocol(format!(
                        "unexpected MKDIR response: {:?}",
                        other
                    ))),
                }
            }
            SftpCommand::Rmdir(path) => {
                let mut body = Vec::new();
                put_string(&mut body, path.as_bytes());
                match self.request_result(FXP_RMDIR, &body).await? {
                    SftpResult::Status => Ok(SftpResult::Status),
                    other => Err(SftpError::Protocol(format!(
                        "unexpected RMDIR response: {:?}",
                        other
                    ))),
                }
            }
            SftpCommand::Rename(from, to) => {
                let mut body = Vec::new();
                put_string(&mut body, from.as_bytes());
                put_string(&mut body, to.as_bytes());
                match self.request_result(FXP_RENAME, &body).await? {
                    SftpResult::Status => Ok(SftpResult::Status),
                    other => Err(SftpError::Protocol(format!(
                        "unexpected RENAME response: {:?}",
                        other
                    ))),
                }
            }
            SftpCommand::SetStat(path, attrs) => {
                let mut body = Vec::new();
                put_string(&mut body, path.as_bytes());
                put_attrs(&mut body, &attrs);
                match self.request_result(FXP_SETSTAT, &body).await? {
                    SftpResult::Status => Ok(SftpResult::Status),
                    other => Err(SftpError::Protocol(format!(
                        "unexpected SETSTAT response: {:?}",
                        other
                    ))),
                }
            }
            SftpCommand::Hash(path) => {
                let handle = self.open_handle(&path, FXF_READ).await?;
                let mut hasher = blake3::Hasher::new();
                let mut offset = 0u64;
                let mut result = Ok(());
                loop {
                    match self
                        .read_chunk(&handle, offset, SFTP_READ_CHUNK as u32)
                        .await
                    {
                        Ok(Some(data)) => {
                            offset = offset.saturating_add(data.len() as u64);
                            hasher.update(&data);
                        }
                        Ok(None) => break,
                        Err(e) => {
                            result = Err(e);
                            break;
                        }
                    }
                }
                self.close_handle(&handle).await;
                result.map(|_| SftpResult::Text(hasher.finalize().to_string()))
            }
        }
    }

    async fn kill(&mut self) {
        self.process.kill().await;
    }
}

impl Drop for SftpClient {
    fn drop(&mut self) {
        if let Some(task) = self.pty_drain.take() {
            task.abort();
        }
    }
}

const MAX_IDLE_TRANSFER_CONNECTIONS: usize = 2;
const MAX_CACHED_READ_HANDLES: usize = 16;

#[derive(Default)]
struct TransferReadCache {
    client: Option<SftpClient>,
    handles: HashMap<String, Vec<u8>>,
}

impl TransferReadCache {
    async fn reset(&mut self) {
        if let Some(mut client) = self.client.take() {
            client.kill().await;
        }
        self.handles.clear();
    }
}

#[derive(Clone)]
struct SftpPool {
    spec: SshConnectionSpec,
    slots: Arc<Vec<AsyncMutex<Option<SftpClient>>>>,
    next: Arc<AtomicUsize>,
    auth: Option<Arc<SshAuthBroker>>,
    #[cfg(test)]
    test_command: Option<Arc<dyn Fn() -> Command + Send + Sync>>,
}

/// Transfer-scoped resources: persistent read handles and reusable writer
/// connections belong to one coordinator transfer task and are closed with it.
struct SshTransferSession {
    pool: SftpPool,
    read: TransferReadCache,
    writers: Arc<AsyncMutex<Vec<SftpClient>>>,
}

impl SshTransferSession {
    fn new(pool: SftpPool) -> Self {
        Self {
            pool,
            read: TransferReadCache::default(),
            writers: Arc::new(AsyncMutex::new(Vec::new())),
        }
    }

    async fn read_range_remote(
        &mut self,
        path: &str,
        offset: u64,
        length: u64,
        cancel: &CancellationToken,
    ) -> std::result::Result<Vec<u8>, SftpError> {
        if cancel.is_cancelled() {
            return Err(SftpPool::cancelled_error());
        }
        if self.read.client.is_none() {
            let connected = self.pool.connect_sftp(Some(cancel)).await?;
            if cancel.is_cancelled() {
                let mut connected = connected;
                connected.kill().await;
                return Err(SftpPool::cancelled_error());
            }
            self.read.client = Some(connected);
        }
        if !self.read.handles.contains_key(path) {
            if self.read.handles.len() >= MAX_CACHED_READ_HANDLES {
                let handles: Vec<Vec<u8>> = self.read.handles.values().cloned().collect();
                for handle in handles {
                    if cancel.is_cancelled() {
                        self.read.reset().await;
                        return Err(SftpPool::cancelled_error());
                    }
                    let closed = {
                        let client = self
                            .read
                            .client
                            .as_mut()
                            .expect("read connection initialized");
                        tokio::select! {
                            _ = client.close_handle(&handle) => true,
                            _ = cancel.cancelled() => false,
                        }
                    };
                    if !closed {
                        self.read.reset().await;
                        return Err(SftpPool::cancelled_error());
                    }
                }
                self.read.handles.clear();
            }
            let opened = {
                let client = self
                    .read
                    .client
                    .as_mut()
                    .expect("read connection initialized");
                tokio::select! {
                    biased;
                    result = client.open_handle(path, FXF_READ) => Some(result),
                    _ = cancel.cancelled() => None,
                }
            };
            let opened = match opened {
                Some(result) => result,
                None => {
                    self.read.reset().await;
                    return Err(SftpPool::cancelled_error());
                }
            };
            match opened {
                Ok(handle) => {
                    self.read.handles.insert(path.to_string(), handle);
                }
                Err(error) => {
                    if error.is_transport() {
                        self.read.reset().await;
                    }
                    return Err(error);
                }
            }
        }
        let handle = self.read.handles[path].clone();
        let read = {
            let client = self
                .read
                .client
                .as_mut()
                .expect("read connection initialized");
            tokio::select! {
                biased;
                result = client.read_all_from_handle(&handle, offset, Some(length)) => Some(result),
                _ = cancel.cancelled() => None,
            }
        };
        match read {
            Some(Ok(data)) => Ok(data),
            Some(Err(error)) => {
                if error.is_transport() {
                    self.read.reset().await;
                } else {
                    self.read.handles.remove(path);
                }
                Err(error)
            }
            None => {
                self.read.reset().await;
                Err(SftpPool::cancelled_error())
            }
        }
    }

    async fn begin_write_remote(
        &mut self,
        path: &str,
        cancel: &CancellationToken,
    ) -> Result<Box<dyn TransferWriteSession>> {
        if cancel.is_cancelled() {
            return Err(SftpPool::cancelled_error().into());
        }
        let idle_client = {
            let mut writers = self.writers.lock().await;
            writers.pop()
        };
        let mut client = match idle_client {
            Some(client) => client,
            None => self.pool.connect_sftp(Some(cancel)).await?,
        };
        let handle_result = tokio::select! {
            biased;
            result = client.open_handle(path, FXF_WRITE | FXF_CREAT | FXF_EXCL) => result,
            _ = cancel.cancelled() => {
                client.kill().await;
                return Err(SftpPool::cancelled_error().into());
            }
        };
        let handle = match handle_result {
            Ok(handle) => handle,
            Err(error) => {
                client.kill().await;
                return Err(error.into());
            }
        };
        if cancel.is_cancelled() {
            let mut writer = SftpTransferWriter {
                client: Some(client),
                handle,
                offset: 0,
                path: path.to_string(),
                idle: Arc::clone(&self.writers),
                remove_on_abort: true,
            };
            writer.abort().await;
            return Err(SftpPool::cancelled_error().into());
        }
        Ok(Box::new(SftpTransferWriter {
            client: Some(client),
            handle,
            offset: 0,
            path: path.to_string(),
            idle: Arc::clone(&self.writers),
            remove_on_abort: true,
        }))
    }

    async fn begin_overwrite_remote(
        &mut self,
        path: &str,
        cancel: &CancellationToken,
    ) -> Result<Box<dyn TransferWriteSession>> {
        if cancel.is_cancelled() {
            return Err(SftpPool::cancelled_error().into());
        }
        let attrs = self.pool.lstat(path).await.map_err(anyhow::Error::from)?;
        let mode = attrs.permissions.unwrap_or(0) & S_IFMT;
        anyhow::ensure!(
            mode == S_IFREG,
            "Overwrite destination is not a regular file: {}",
            path
        );
        let idle_client = {
            let mut writers = self.writers.lock().await;
            writers.pop()
        };
        let mut client = match idle_client {
            Some(client) => client,
            None => self.pool.connect_sftp(Some(cancel)).await?,
        };
        let handle_result = tokio::select! {
            biased;
            result = client.open_handle(path, FXF_WRITE | FXF_TRUNC) => result,
            _ = cancel.cancelled() => {
                client.kill().await;
                return Err(SftpPool::cancelled_error().into());
            }
        };
        let handle = match handle_result {
            Ok(handle) => handle,
            Err(error) => {
                client.kill().await;
                return Err(error.into());
            }
        };
        if cancel.is_cancelled() {
            let mut writer = SftpTransferWriter {
                client: Some(client),
                handle,
                offset: 0,
                path: path.to_string(),
                idle: Arc::clone(&self.writers),
                remove_on_abort: false,
            };
            writer.abort().await;
            return Err(SftpPool::cancelled_error().into());
        }
        Ok(Box::new(SftpTransferWriter {
            client: Some(client),
            handle,
            offset: 0,
            path: path.to_string(),
            idle: Arc::clone(&self.writers),
            remove_on_abort: false,
        }))
    }

    async fn close_remote(&mut self) {
        self.read.reset().await;
        let clients: Vec<SftpClient> = {
            let mut writers = self.writers.lock().await;
            writers.drain(..).collect()
        };
        for mut client in clients {
            client.kill().await;
        }
    }
}

#[async_trait]
impl TransferSession for SshTransferSession {
    async fn read_range(
        &mut self,
        path: &PathBuf,
        offset: u64,
        length: u64,
        cancel: &CancellationToken,
    ) -> Result<Vec<u8>> {
        Ok(self
            .read_range_remote(&path_for_remote(path), offset, length, cancel)
            .await?)
    }

    async fn begin_write(
        &mut self,
        path: &PathBuf,
        _size: u64,
        cancel: &CancellationToken,
    ) -> Result<Box<dyn TransferWriteSession>> {
        self.begin_write_remote(&path_for_remote(path), cancel)
            .await
    }

    async fn close(&mut self) {
        self.close_remote().await;
    }
}

struct SftpTransferWriter {
    client: Option<SftpClient>,
    handle: Vec<u8>,
    offset: u64,
    path: String,
    idle: Arc<AsyncMutex<Vec<SftpClient>>>,
    /// Only exclusively created destinations are removed on abort; an
    /// overwritten destination keeps its partial contents like Local.
    remove_on_abort: bool,
}

impl Drop for SftpTransferWriter {
    fn drop(&mut self) {
        // Explicit abort/finish normally release the client; dropping an
        // unfinished writer must still tear down the SSH process and handle.
        if let Some(client) = self.client.take() {
            drop(client);
        }
        self.handle.clear();
    }
}

impl SftpTransferWriter {
    fn client_mut(&mut self) -> Result<&mut SftpClient> {
        self.client
            .as_mut()
            .ok_or_else(|| anyhow!("SFTP transfer session is closed"))
    }

    async fn release_client(&mut self) {
        let Some(client) = self.client.take() else {
            return;
        };
        let mut idle = self.idle.lock().await;
        if idle.len() < MAX_IDLE_TRANSFER_CONNECTIONS {
            idle.push(client);
        } else {
            drop(idle);
            let mut client = client;
            client.kill().await;
        }
    }
}

#[async_trait]
impl TransferWriteSession for SftpTransferWriter {
    async fn write_chunk(&mut self, data: &[u8]) -> Result<()> {
        for chunk in data.chunks(SFTP_READ_CHUNK) {
            let mut body = Vec::new();
            put_string(&mut body, &self.handle);
            put_u64(&mut body, self.offset);
            put_string(&mut body, chunk);
            match self.client_mut()?.request_result(FXP_WRITE, &body).await? {
                SftpResult::Status => self.offset += chunk.len() as u64,
                other => anyhow::bail!("Unexpected SFTP WRITE response: {:?}", other),
            }
        }
        Ok(())
    }

    async fn finish(&mut self) -> Result<()> {
        let mut body = Vec::new();
        put_string(&mut body, &self.handle);
        let result = match self.client_mut()?.request_result(FXP_CLOSE, &body).await {
            Ok(SftpResult::Status) => Ok(()),
            Ok(other) => Err(anyhow!("Unexpected SFTP CLOSE response: {:?}", other)),
            Err(error) => Err(error.into()),
        };
        if result.is_ok() {
            self.handle.clear();
            self.release_client().await;
        }
        result
    }

    async fn abort(&mut self) {
        if let Some(mut client) = self.client.take() {
            // Close the handle when the transport is still synchronized, then
            // remove the exclusively created partial destination. Ignore
            // cleanup failures because the connection is discarded below.
            let mut close = Vec::new();
            put_string(&mut close, &self.handle);
            let close_ok = matches!(
                tokio::time::timeout(
                    Duration::from_secs(1),
                    client.request_result(FXP_CLOSE, &close),
                )
                .await,
                Ok(Ok(SftpResult::Status))
            );
            if close_ok && self.remove_on_abort {
                let mut remove = Vec::new();
                put_string(&mut remove, self.path.as_bytes());
                let _ = tokio::time::timeout(
                    Duration::from_secs(1),
                    client.request_result(FXP_REMOVE, &remove),
                )
                .await;
            }
            client.kill().await;
        }
        self.handle.clear();
    }
}

impl SftpPool {
    fn new(spec: SshConnectionSpec, pool_size: usize, auth: Option<Arc<SshAuthBroker>>) -> Self {
        let size = pool_size.max(1);
        let mut slots = Vec::with_capacity(size);
        for _ in 0..size {
            slots.push(AsyncMutex::new(None));
        }
        Self {
            spec,
            slots: Arc::new(slots),
            next: Arc::new(AtomicUsize::new(0)),
            auth,
            #[cfg(test)]
            test_command: None,
        }
    }

    fn cancelled_error() -> SftpError {
        SftpError::Transport("SFTP request cancelled".to_string())
    }

    async fn connect_sftp(
        &self,
        cancel: Option<&CancellationToken>,
    ) -> std::result::Result<SftpClient, SftpError> {
        match cancel {
            Some(cancel) => {
                if cancel.is_cancelled() {
                    return Err(Self::cancelled_error());
                }
                tokio::select! {
                    result = self.connect_client() => result,
                    _ = cancel.cancelled() => Err(Self::cancelled_error()),
                }
            }
            None => self.connect_client().await,
        }
    }

    async fn connect_client(&self) -> std::result::Result<SftpClient, SftpError> {
        #[cfg(test)]
        if let Some(command) = self.test_command.as_ref() {
            return SftpClient::connect_command(
                command(),
                self.spec.display_destination(),
                self.auth.clone(),
            )
            .await;
        }
        SftpClient::connect(&self.spec, self.auth.clone()).await
    }

    async fn run_command(
        client: &mut SftpClient,
        cmd: SftpCommand,
        cancel: Option<&CancellationToken>,
    ) -> std::result::Result<std::result::Result<SftpResult, SftpError>, ()> {
        match cancel {
            Some(cancel) => {
                if cancel.is_cancelled() {
                    client.kill().await;
                    return Err(());
                }
                tokio::select! {
                    result = client.command(cmd) => Ok(result),
                    _ = cancel.cancelled() => {
                        client.kill().await;
                        Err(())
                    }
                }
            }
            None => Ok(client.command(cmd).await),
        }
    }

    async fn execute(&self, cmd: SftpCommand) -> std::result::Result<SftpResult, SftpError> {
        self.execute_inner(cmd, None).await
    }

    async fn execute_cancellable(
        &self,
        cmd: SftpCommand,
        cancel: CancellationToken,
    ) -> std::result::Result<SftpResult, SftpError> {
        self.execute_inner(cmd, Some(cancel)).await
    }

    async fn execute_inner(
        &self,
        cmd: SftpCommand,
        cancel: Option<CancellationToken>,
    ) -> std::result::Result<SftpResult, SftpError> {
        let cancel_ref = cancel.as_ref();
        if cancel_ref.map(|c| c.is_cancelled()).unwrap_or(false) {
            return Err(Self::cancelled_error());
        }
        let idx = self.next.fetch_add(1, Ordering::Relaxed) % self.slots.len();
        let mut slot = match cancel_ref {
            Some(cancel) => tokio::select! {
                slot = self.slots[idx].lock() => slot,
                _ = cancel.cancelled() => return Err(Self::cancelled_error()),
            },
            None => self.slots[idx].lock().await,
        };
        if slot.is_none() {
            *slot = Some(self.connect_sftp(cancel_ref).await?);
        }
        if cancel_ref.map(|c| c.is_cancelled()).unwrap_or(false) {
            return Err(Self::cancelled_error());
        }
        let retry = cmd.retry_clone();
        let first = {
            let client = slot.as_mut().expect("session initialized");
            Self::run_command(client, cmd, cancel_ref).await
        };
        match first {
            Err(()) => {
                *slot = None;
                Err(Self::cancelled_error())
            }
            Ok(Ok(result)) => Ok(result),
            Ok(Err(error)) if error.is_transport() => {
                if let Some(client) = slot.as_mut() {
                    client.kill().await;
                }
                *slot = None;
                if let Some(retry) = retry {
                    let mut client = self.connect_sftp(cancel_ref).await?;
                    let retried = Self::run_command(&mut client, retry, cancel_ref).await;
                    match retried {
                        Err(()) => {
                            client.kill().await;
                            Err(Self::cancelled_error())
                        }
                        Ok(Ok(result)) => {
                            *slot = Some(client);
                            Ok(result)
                        }
                        Ok(Err(error)) => {
                            client.kill().await;
                            Err(error)
                        }
                    }
                } else {
                    Err(error)
                }
            }
            Ok(Err(error)) => Err(error),
        }
    }
}
#[async_trait]
impl RemoteSftp for SftpPool {
    fn supports_transfer_write(&self) -> bool {
        true
    }

    async fn begin_transfer_write(&self, path: &str) -> Result<Box<dyn TransferWriteSession>> {
        let mut session = SshTransferSession::new(self.clone());
        session
            .begin_write_remote(path, &CancellationToken::new())
            .await
    }

    async fn begin_transfer_overwrite(&self, path: &str) -> Result<Box<dyn TransferWriteSession>> {
        let mut session = SshTransferSession::new(self.clone());
        session
            .begin_overwrite_remote(path, &CancellationToken::new())
            .await
    }

    fn begin_transfer_session(&self) -> Option<Box<dyn TransferSession>> {
        Some(Box::new(SshTransferSession::new(self.clone())))
    }

    async fn read_range_cancellable(
        &self,
        path: &str,
        offset: u64,
        length: u64,
        cancel: CancellationToken,
    ) -> std::result::Result<Vec<u8>, SftpError> {
        let mut session = SshTransferSession::new(self.clone());
        let result = session
            .read_range_remote(path, offset, length, &cancel)
            .await;
        session.close_remote().await;
        result
    }
    async fn realpath(&self, path: &str) -> std::result::Result<String, SftpError> {
        match self
            .execute(SftpCommand::RealPath(path.to_string()))
            .await?
        {
            SftpResult::Text(text) => Ok(text),
            other => Err(SftpError::Protocol(format!(
                "unexpected REALPATH result: {:?}",
                other
            ))),
        }
    }

    async fn list_dir(&self, path: &str) -> std::result::Result<Vec<SftpDirEntry>, SftpError> {
        match self.execute(SftpCommand::List(path.to_string())).await? {
            SftpResult::Entries(entries) => Ok(entries),
            other => Err(SftpError::Protocol(format!(
                "unexpected LIST result: {:?}",
                other
            ))),
        }
    }

    async fn list_dir_cancellable(
        &self,
        path: &str,
        cancel: CancellationToken,
    ) -> std::result::Result<Vec<SftpDirEntry>, SftpError> {
        match self
            .execute_cancellable(SftpCommand::List(path.to_string()), cancel)
            .await?
        {
            SftpResult::Entries(entries) => Ok(entries),
            other => Err(SftpError::Protocol(format!(
                "unexpected LIST result: {:?}",
                other
            ))),
        }
    }

    async fn lstat(&self, path: &str) -> std::result::Result<SftpAttrs, SftpError> {
        match self.execute(SftpCommand::Lstat(path.to_string())).await? {
            SftpResult::Attrs(attrs) => Ok(attrs),
            other => Err(SftpError::Protocol(format!(
                "unexpected LSTAT result: {:?}",
                other
            ))),
        }
    }

    async fn stat(&self, path: &str) -> std::result::Result<SftpAttrs, SftpError> {
        match self.execute(SftpCommand::Stat(path.to_string())).await? {
            SftpResult::Attrs(attrs) => Ok(attrs),
            other => Err(SftpError::Protocol(format!(
                "unexpected STAT result: {:?}",
                other
            ))),
        }
    }

    async fn read_file(&self, path: &str) -> std::result::Result<Vec<u8>, SftpError> {
        match self.execute(SftpCommand::Read(path.to_string())).await? {
            SftpResult::Data(data) => Ok(data),
            other => Err(SftpError::Protocol(format!(
                "unexpected READ result: {:?}",
                other
            ))),
        }
    }

    async fn read_range(
        &self,
        path: &str,
        offset: u64,
        length: u64,
    ) -> std::result::Result<Vec<u8>, SftpError> {
        match self
            .execute(SftpCommand::ReadRange(path.to_string(), offset, length))
            .await?
        {
            SftpResult::Data(data) => Ok(data),
            other => Err(SftpError::Protocol(format!(
                "unexpected READ RANGE result: {:?}",
                other
            ))),
        }
    }

    async fn write_file(&self, path: &str, data: &[u8]) -> std::result::Result<(), SftpError> {
        match self
            .execute(SftpCommand::Write(path.to_string(), data.to_vec()))
            .await?
        {
            SftpResult::Status => Ok(()),
            other => Err(SftpError::Protocol(format!(
                "unexpected WRITE result: {:?}",
                other
            ))),
        }
    }

    async fn remove_file(&self, path: &str) -> std::result::Result<(), SftpError> {
        match self.execute(SftpCommand::Remove(path.to_string())).await? {
            SftpResult::Status => Ok(()),
            other => Err(SftpError::Protocol(format!(
                "unexpected REMOVE result: {:?}",
                other
            ))),
        }
    }

    async fn mkdir(&self, path: &str) -> std::result::Result<(), SftpError> {
        match self.execute(SftpCommand::Mkdir(path.to_string())).await? {
            SftpResult::Status => Ok(()),
            other => Err(SftpError::Protocol(format!(
                "unexpected MKDIR result: {:?}",
                other
            ))),
        }
    }

    async fn rmdir(&self, path: &str) -> std::result::Result<(), SftpError> {
        match self.execute(SftpCommand::Rmdir(path.to_string())).await? {
            SftpResult::Status => Ok(()),
            other => Err(SftpError::Protocol(format!(
                "unexpected RMDIR result: {:?}",
                other
            ))),
        }
    }

    async fn rename(&self, from: &str, to: &str) -> std::result::Result<(), SftpError> {
        match self
            .execute(SftpCommand::Rename(from.to_string(), to.to_string()))
            .await?
        {
            SftpResult::Status => Ok(()),
            other => Err(SftpError::Protocol(format!(
                "unexpected RENAME result: {:?}",
                other
            ))),
        }
    }

    async fn set_stat(&self, path: &str, attrs: &SftpAttrs) -> std::result::Result<(), SftpError> {
        match self
            .execute(SftpCommand::SetStat(path.to_string(), attrs.clone()))
            .await?
        {
            SftpResult::Status => Ok(()),
            other => Err(SftpError::Protocol(format!(
                "unexpected SETSTAT result: {:?}",
                other
            ))),
        }
    }

    async fn hash_file(&self, path: &str) -> std::result::Result<String, SftpError> {
        match self.execute(SftpCommand::Hash(path.to_string())).await? {
            SftpResult::Text(text) => Ok(text),
            other => Err(SftpError::Protocol(format!(
                "unexpected HASH result: {:?}",
                other
            ))),
        }
    }

    async fn read_link(&self, path: &str) -> std::result::Result<String, SftpError> {
        match self
            .execute(SftpCommand::ReadLink(path.to_string()))
            .await?
        {
            SftpResult::Text(text) => Ok(text),
            other => Err(SftpError::Protocol(format!(
                "unexpected READLINK result: {:?}",
                other
            ))),
        }
    }
}

// ---------------------------------------------------------------------------
// StorageBackend implementation
// ---------------------------------------------------------------------------

#[derive(Clone)]
pub struct SshBackend {
    spec: SshConnectionSpec,
    ops: Arc<dyn RemoteSftp>,
    search_max_file_bytes: u64,
    resolve_remote_names: bool,
    name_cache: Arc<Mutex<HashMap<(bool, u32), Option<String>>>>,
}

impl SshBackend {
    /// Create a backend without opening a connection; the first operation connects.
    pub fn deferred(
        spec: SshConnectionSpec,
        config: &SshConfig,
        auth: Option<Arc<SshAuthBroker>>,
    ) -> Self {
        let ops: Arc<dyn RemoteSftp> =
            Arc::new(SftpPool::new(spec.clone(), config.pool_size, auth));
        Self {
            spec,
            ops,
            search_max_file_bytes: config.search_max_file_bytes,
            resolve_remote_names: true,
            name_cache: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    /// Completion must never prompt, create multiplexers, or update host keys.
    pub fn deferred_noninteractive(mut spec: SshConnectionSpec, config: &SshConfig) -> Self {
        let options = [
            "BatchMode=yes",
            "NumberOfPasswordPrompts=0",
            "StrictHostKeyChecking=yes",
            "UpdateHostKeys=no",
            "ControlMaster=no",
            "ControlPath=none",
            "ClearAllForwardings=yes",
        ];
        let mut args = Vec::new();
        for option in options {
            args.push("-o".to_string());
            args.push(option.to_string());
        }
        args.append(&mut spec.extra_args);
        spec.extra_args = args;
        Self::deferred(spec, config, None)
    }

    pub async fn connect(spec: SshConnectionSpec, config: &SshConfig) -> Result<(Self, PathBuf)> {
        Self::connect_inner(spec, config, None).await
    }

    pub async fn connect_with_auth(
        spec: SshConnectionSpec,
        config: &SshConfig,
        auth: Arc<SshAuthBroker>,
    ) -> Result<(Self, PathBuf)> {
        Self::connect_inner(spec, config, Some(auth)).await
    }

    async fn connect_inner(
        spec: SshConnectionSpec,
        config: &SshConfig,
        auth: Option<Arc<SshAuthBroker>>,
    ) -> Result<(Self, PathBuf)> {
        let ops: Arc<dyn RemoteSftp> =
            Arc::new(SftpPool::new(spec.clone(), config.pool_size, auth));
        let backend = Self {
            spec,
            ops: Arc::clone(&ops),
            search_max_file_bytes: config.search_max_file_bytes,
            resolve_remote_names: true,
            name_cache: Arc::new(Mutex::new(HashMap::new())),
        };
        let home = ops
            .realpath(".")
            .await
            .map_err(|e| anyhow!("Failed to connect SSH/SFTP: {}", e))?;
        let home = if home.is_empty() {
            PathBuf::from("/")
        } else {
            PathBuf::from(home)
        };
        Ok((backend, home))
    }

    #[cfg(test)]
    pub fn with_ops(
        spec: SshConnectionSpec,
        ops: Arc<dyn RemoteSftp>,
        search_max_file_bytes: u64,
    ) -> Self {
        Self {
            spec,
            ops,
            search_max_file_bytes,
            resolve_remote_names: false,
            name_cache: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    fn metadata_from_attrs(&self, path: &Path, attrs: &SftpAttrs) -> FileMetadata {
        let mode = attrs.permissions.unwrap_or(0);
        let file_type = mode & S_IFMT;
        let is_symlink = file_type == S_IFLNK;
        let is_dir = file_type == S_IFDIR;
        let modified = attrs
            .mtime
            .and_then(|sec| DateTime::<Utc>::from_timestamp(sec as i64, 0));
        FileMetadata {
            path: path.to_path_buf(),
            display_name: None,
            size: if is_dir { 0 } else { attrs.size.unwrap_or(0) },
            is_dir,
            is_symlink,
            modified,
            hash: None,
        }
    }

    async fn metadata_for_entry(
        &self,
        path: &Path,
        attrs: &SftpAttrs,
    ) -> std::result::Result<FileMetadata, SftpError> {
        let mut meta = self.metadata_from_attrs(path, attrs);
        if meta.is_symlink {
            if let Ok(target) = self.ops.stat(&path_for_remote(path)).await {
                let target_is_dir = (target.permissions.unwrap_or(0) & S_IFMT) == S_IFDIR;
                meta.is_dir = target_is_dir;
                if target_is_dir {
                    meta.size = 0;
                } else {
                    if let Some(size) = target.size {
                        meta.size = size;
                    }
                    if let Some(mtime) = target.mtime {
                        meta.modified = DateTime::<Utc>::from_timestamp(mtime as i64, 0);
                    }
                }
            }
        }
        Ok(meta)
    }
}

fn attrs_kind(attrs: &SftpAttrs) -> FileKind {
    match attrs.permissions.unwrap_or(0) & S_IFMT {
        S_IFDIR => FileKind::Directory,
        S_IFLNK => FileKind::Symlink,
        0o100000 => FileKind::File,
        _ => FileKind::Other,
    }
}

fn parse_getent_name(output: &str) -> Option<String> {
    let line = output.lines().next()?.trim();
    let name = line.split(':').next()?.trim();
    if name.is_empty() {
        None
    } else {
        Some(name.to_string())
    }
}

impl SshBackend {
    async fn resolve_remote_name(&self, user: bool, id: u32) -> Option<String> {
        let key = (user, id);
        if let Some(cached) = self.name_cache.lock().unwrap().get(&key) {
            return cached.clone();
        }
        if !self.resolve_remote_names {
            return None;
        }
        let remote = if user {
            format!("getent passwd {} 2>/dev/null", id)
        } else {
            format!("getent group {} 2>/dev/null", id)
        };
        let mut command = tokio::process::Command::new("ssh");
        isolate_noninteractive_ssh(&mut command);
        command
            .args(self.spec.non_tty_args(&remote))
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        let resolved =
            match tokio::time::timeout(Duration::from_millis(1500), command.output()).await {
                Ok(Ok(output)) if output.status.success() => {
                    parse_getent_name(&String::from_utf8_lossy(&output.stdout))
                }
                _ => None,
            };
        self.name_cache
            .lock()
            .unwrap()
            .insert(key, resolved.clone());
        resolved
    }
}

impl SshBackend {
    async fn resolve_remote_id(&self, name: &str, user: bool) -> Result<u32> {
        if let Ok(id) = name.trim().parse::<u32>() {
            return Ok(id);
        }
        if !self.resolve_remote_names {
            anyhow::bail!(
                "{} names require numeric ids in test mode: '{}'",
                if user { "user" } else { "group" },
                name
            );
        }
        let lookup = if user {
            format!("getent passwd {}", shell_quote(name))
        } else {
            format!("getent group {}", shell_quote(name))
        };
        let mut command = Command::new("ssh");
        isolate_noninteractive_ssh(&mut command);
        command
            .args(self.spec.non_tty_args(&lookup))
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        let output = tokio::time::timeout(Duration::from_millis(2000), command.output())
            .await
            .map_err(|_| {
                anyhow!(
                    "Timed out resolving remote {} '{}'",
                    if user { "user" } else { "group" },
                    name
                )
            })?
            .map_err(|e| anyhow!("Failed to run ssh for id lookup: {}", e))?;
        if !output.status.success() {
            if output.status.code() == Some(255) {
                anyhow::bail!(
                    "Remote {} lookup needs noninteractive SSH authentication; use a numeric ID or configure an SSH agent or ControlMaster",
                    if user { "user" } else { "group" }
                );
            }
            anyhow::bail!(
                "Unknown remote {} '{}'",
                if user { "user" } else { "group" },
                name
            );
        }
        let text = String::from_utf8_lossy(&output.stdout);
        let line = text.lines().next().unwrap_or("");
        let raw = line.split(':').nth(2);
        raw.and_then(|v| v.trim().parse::<u32>().ok())
            .ok_or_else(|| {
                anyhow!(
                    "Unknown remote {} '{}'",
                    if user { "user" } else { "group" },
                    name
                )
            })
    }

    fn is_dir_attrs(attrs: &SftpAttrs) -> bool {
        (attrs.permissions.unwrap_or(0) & S_IFMT) == S_IFDIR
    }

    async fn create_dir_recursive(&self, path: &Path, recursive: bool) -> Result<()> {
        let remote = path_for_remote(path);
        if !recursive {
            self.ops.mkdir(&remote).await.map_err(anyhow::Error::from)?;
            return Ok(());
        }
        let mut current = PathBuf::new();
        for component in path.components() {
            match component {
                std::path::Component::RootDir => current.push("/"),
                std::path::Component::Normal(part) => current.push(part),
                std::path::Component::CurDir => {}
                std::path::Component::ParentDir => current.push(".."),
                std::path::Component::Prefix(_) => {}
            }
            let candidate = current.to_string_lossy().to_string();
            if candidate.is_empty() {
                continue;
            }
            match self.ops.lstat(&candidate).await {
                Ok(attrs) if Self::is_dir_attrs(&attrs) => continue,
                Ok(_) => anyhow::bail!("Path exists and is not a directory: {}", candidate),
                Err(_) => {
                    match self.ops.mkdir(&candidate).await {
                        Ok(()) => {}
                        Err(SftpError::Status { .. }) => {
                            // Another process may have created it, or this is a
                            // server that rejects mkdir on an existing dir.
                            let attrs = self
                                .ops
                                .lstat(&candidate)
                                .await
                                .map_err(anyhow::Error::from)?;
                            if !Self::is_dir_attrs(&attrs) {
                                anyhow::bail!("Cannot create directory: {}", candidate);
                            }
                        }
                        Err(e) => return Err(e.into()),
                    }
                }
            }
        }
        Ok(())
    }

    async fn delete_recursive(
        &self,
        path: &Path,
        recursive: bool,
        ctx: &OperationContext,
        current: &mut u64,
    ) -> Result<()> {
        ctx.check_cancel()?;
        let remote = path_for_remote(path);
        let attrs = self.ops.lstat(&remote).await.map_err(anyhow::Error::from)?;
        let is_dir = Self::is_dir_attrs(&attrs);
        if is_dir && (attrs.permissions.unwrap_or(0) & S_IFMT) == S_IFLNK {
            // lstat of a symlink never reports dir, kept for clarity.
        }
        if is_dir {
            if !recursive {
                let entries = self
                    .ops
                    .list_dir(&remote)
                    .await
                    .map_err(anyhow::Error::from)?;
                let has_children = entries
                    .iter()
                    .any(|e| e.name != "." && e.name != ".." && !e.name.is_empty());
                if has_children {
                    anyhow::bail!(
                        "Directory is not empty (recursive=false): {}",
                        path.display()
                    );
                }
            } else {
                let entries = self
                    .ops
                    .list_dir(&remote)
                    .await
                    .map_err(anyhow::Error::from)?;
                for entry in entries {
                    if entry.name == "." || entry.name == ".." || entry.name.is_empty() {
                        continue;
                    }
                    let child = path.join(&entry.name);
                    Box::pin(self.delete_recursive(&child, true, ctx, current)).await?;
                }
            }
            self.ops.rmdir(&remote).await.map_err(anyhow::Error::from)?;
        } else {
            self.ops
                .remove_file(&remote)
                .await
                .map_err(anyhow::Error::from)?;
        }
        *current = current.saturating_add(1);
        ctx.report(*current, 0, format!("Removing {}", path.display()));
        Ok(())
    }

    async fn set_mode_recursive(
        &self,
        path: &Path,
        mode: u32,
        recursive: bool,
        ctx: &OperationContext,
        current: &mut u64,
    ) -> Result<()> {
        ctx.check_cancel()?;
        let remote = path_for_remote(path);
        let attrs = self.ops.lstat(&remote).await.map_err(anyhow::Error::from)?;
        let file_type = attrs.permissions.unwrap_or(0) & S_IFMT;
        self.ops
            .set_stat(
                &remote,
                &SftpAttrs {
                    permissions: Some(file_type | (mode & 0o7777)),
                    mtime: attrs.mtime,
                    atime: attrs.atime,
                    ..SftpAttrs::default()
                },
            )
            .await
            .map_err(anyhow::Error::from)?;
        *current = current.saturating_add(1);
        ctx.report(*current, 0, format!("chmod {}", path.display()));
        if recursive && Self::is_dir_attrs(&attrs) {
            let entries = self
                .ops
                .list_dir(&remote)
                .await
                .map_err(anyhow::Error::from)?;
            for entry in entries {
                if entry.name == "." || entry.name == ".." || entry.name.is_empty() {
                    continue;
                }
                Box::pin(self.set_mode_recursive(
                    &path.join(&entry.name),
                    mode,
                    true,
                    ctx,
                    current,
                ))
                .await?;
            }
        }
        Ok(())
    }

    async fn set_owner_recursive(
        &self,
        path: &Path,
        uid: Option<u32>,
        gid: Option<u32>,
        recursive: bool,
        ctx: &OperationContext,
        current: &mut u64,
    ) -> Result<()> {
        ctx.check_cancel()?;
        let remote = path_for_remote(path);
        let attrs = self.ops.lstat(&remote).await.map_err(anyhow::Error::from)?;
        self.ops
            .set_stat(
                &remote,
                &SftpAttrs {
                    uid: Some(uid.unwrap_or_else(|| attrs.uid.unwrap_or(u32::MAX))),
                    gid: Some(gid.unwrap_or_else(|| attrs.gid.unwrap_or(u32::MAX))),
                    ..SftpAttrs::default()
                },
            )
            .await
            .map_err(anyhow::Error::from)?;
        *current = current.saturating_add(1);
        ctx.report(*current, 0, format!("chown {}", path.display()));
        if recursive && Self::is_dir_attrs(&attrs) {
            let entries = self
                .ops
                .list_dir(&remote)
                .await
                .map_err(anyhow::Error::from)?;
            for entry in entries {
                if entry.name == "." || entry.name == ".." || entry.name.is_empty() {
                    continue;
                }
                Box::pin(self.set_owner_recursive(
                    &path.join(&entry.name),
                    uid,
                    gid,
                    true,
                    ctx,
                    current,
                ))
                .await?;
            }
        }
        Ok(())
    }
}

struct SshOverwriteTarget {
    ops: Arc<dyn RemoteSftp>,
    path: String,
}

#[async_trait]
impl super::TransferOverwriteTarget for SshOverwriteTarget {
    async fn begin(self: Box<Self>) -> Result<Box<dyn TransferWriteSession>> {
        self.ops.begin_transfer_overwrite(&self.path).await
    }
}

#[async_trait]
impl StorageBackend for SshBackend {
    fn storage_uri(&self, path: &Path) -> Result<String> {
        let host = if self.spec.host.contains(':') && !self.spec.host.starts_with('[') {
            format!("[{}]", self.spec.host)
        } else {
            self.spec.host.clone()
        };
        let mut uri = reqwest::Url::parse(&format!("ssh://{}/", host))?;
        if let Some(user) = &self.spec.user {
            uri.set_username(user)
                .map_err(|_| anyhow!("Invalid SSH user"))?;
        }
        uri.set_port(Some(self.spec.port.unwrap_or(22)))
            .map_err(|_| anyhow!("Invalid SSH port"))?;
        uri.set_path(&path_for_remote(path));
        Ok(uri.to_string())
    }

    fn preview_policy(&self) -> PreviewPolicy {
        PreviewPolicy::Remote
    }

    fn scope_id(&self) -> String {
        self.spec.scope_id()
    }

    fn supports_local_watch(&self) -> bool {
        false
    }

    fn max_search_file_bytes(&self) -> Option<u64> {
        if self.search_max_file_bytes == 0 {
            None
        } else {
            Some(self.search_max_file_bytes)
        }
    }

    async fn list_directory(&self, path: &PathBuf) -> Result<Vec<FileMetadata>> {
        let entries = self
            .ops
            .list_dir(&path_for_remote(path))
            .await
            .map_err(anyhow::Error::from)?;
        let mut out = Vec::new();
        for entry in entries {
            if entry.name == "." || entry.name == ".." || entry.name.is_empty() {
                continue;
            }
            let child = path.join(&entry.name);
            match self.metadata_for_entry(&child, &entry.attrs).await {
                Ok(meta) => out.push(meta),
                Err(error) => {
                    log::warn!("Skipping SSH entry {:?}: {}", child, error);
                }
            }
        }
        Ok(out)
    }

    async fn list_directory_cancellable(
        &self,
        path: &PathBuf,
        cancel: CancellationToken,
    ) -> Result<Vec<FileMetadata>> {
        if cancel.is_cancelled() {
            anyhow::bail!("Directory loading cancelled");
        }
        let entries = self
            .ops
            .list_dir_cancellable(&path_for_remote(path), cancel.clone())
            .await
            .map_err(anyhow::Error::from)?;
        let mut out = Vec::new();
        for entry in entries {
            if cancel.is_cancelled() {
                anyhow::bail!("Directory loading cancelled");
            }
            if entry.name == "." || entry.name == ".." || entry.name.is_empty() {
                continue;
            }
            let child = path.join(&entry.name);
            match self.metadata_for_entry(&child, &entry.attrs).await {
                Ok(meta) => out.push(meta),
                Err(error) => {
                    log::warn!("Skipping SSH entry {:?}: {}", child, error);
                }
            }
        }
        if cancel.is_cancelled() {
            anyhow::bail!("Directory loading cancelled");
        }
        Ok(out)
    }

    async fn get_file_info(&self, path: &PathBuf) -> Result<FileInfo> {
        let remote = path_for_remote(path);
        let attrs = self.ops.lstat(&remote).await.map_err(anyhow::Error::from)?;
        let kind = attrs_kind(&attrs);
        let symlink_target = if kind == FileKind::Symlink {
            self.ops.read_link(&remote).await.ok().map(PathBuf::from)
        } else {
            None
        };
        let owner = if let Some(uid) = attrs.uid {
            self.resolve_remote_name(true, uid).await
        } else {
            None
        };
        let group = if let Some(gid) = attrs.gid {
            self.resolve_remote_name(false, gid).await
        } else {
            None
        };
        Ok(FileInfo {
            path: path.clone(),
            kind,
            size: if kind == FileKind::Directory {
                None
            } else {
                attrs.size
            },
            mode: attrs.permissions,
            uid: attrs.uid,
            gid: attrs.gid,
            owner,
            group,
            nlink: None,
            inode: None,
            blocks: None,
            modified: attrs
                .mtime
                .and_then(|sec| DateTime::<Utc>::from_timestamp(sec as i64, 0)),
            accessed: attrs
                .atime
                .and_then(|sec| DateTime::<Utc>::from_timestamp(sec as i64, 0)),
            changed: None,
            symlink_target,
            hash: None,
        })
    }

    async fn get_metadata(&self, path: &PathBuf) -> Result<FileMetadata> {
        let attrs = self
            .ops
            .lstat(&path_for_remote(path))
            .await
            .map_err(anyhow::Error::from)?;
        self.metadata_for_entry(path, &attrs)
            .await
            .map_err(anyhow::Error::from)
    }

    async fn calculate_hash(&self, path: &PathBuf) -> Result<String> {
        self.ops
            .hash_file(&path_for_remote(path))
            .await
            .map_err(anyhow::Error::from)
    }

    async fn read_file(&self, path: &PathBuf) -> Result<Vec<u8>> {
        self.ops
            .read_file(&path_for_remote(path))
            .await
            .map_err(anyhow::Error::from)
    }

    async fn read_range(&self, path: &PathBuf, offset: u64, length: u64) -> Result<Vec<u8>> {
        self.ops
            .read_range(&path_for_remote(path), offset, length)
            .await
            .map_err(anyhow::Error::from)
    }

    async fn read_transfer_range(
        &self,
        path: &PathBuf,
        offset: u64,
        length: u64,
        cancel: &CancellationToken,
    ) -> Result<Vec<u8>> {
        Ok(self
            .ops
            .read_range_cancellable(&path_for_remote(path), offset, length, cancel.clone())
            .await?)
    }

    async fn transfer_metadata(&self, path: &PathBuf) -> Result<FileMetadata> {
        let attrs = self.ops.lstat(&path_for_remote(path)).await?;
        let mode = attrs.permissions.context("SFTP server omitted file type")? & S_IFMT;
        if mode == S_IFREG {
            anyhow::ensure!(attrs.size.is_some(), "SFTP server omitted file size");
        } else {
            anyhow::ensure!(
                mode == S_IFDIR || mode == S_IFLNK,
                "Unsupported remote file type"
            );
        }
        Ok(self.metadata_for_entry(path, &attrs).await?)
    }

    async fn write_file(&self, path: &PathBuf, data: &[u8]) -> Result<()> {
        self.ops
            .write_file(&path_for_remote(path), data)
            .await
            .map_err(anyhow::Error::from)
    }

    fn supports_transfer_write(&self) -> bool {
        self.ops.supports_transfer_write()
    }

    async fn begin_transfer_write(&self, path: &PathBuf) -> Result<Box<dyn TransferWriteSession>> {
        self.ops.begin_transfer_write(&path_for_remote(path)).await
    }

    async fn prepare_transfer_overwrite(
        &self,
        path: &PathBuf,
    ) -> Result<Option<Box<dyn super::TransferOverwriteTarget>>> {
        let remote = path_for_remote(path);
        let attrs = match self.ops.lstat(&remote).await {
            Ok(attrs) => attrs,
            Err(_) => return Ok(None),
        };
        let mode = attrs.permissions.unwrap_or(0) & S_IFMT;
        if mode != S_IFREG {
            return Ok(None);
        }
        Ok(Some(Box::new(SshOverwriteTarget {
            ops: Arc::clone(&self.ops),
            path: remote,
        })))
    }

    fn begin_transfer_session(&self) -> Option<Box<dyn TransferSession>> {
        self.ops.begin_transfer_session()
    }

    async fn delete_file(&self, path: &PathBuf) -> Result<()> {
        self.ops
            .remove_file(&path_for_remote(path))
            .await
            .map_err(anyhow::Error::from)
    }

    fn kind(&self) -> BackendKind {
        BackendKind::Ssh
    }

    fn capabilities(&self) -> BackendCapabilities {
        BackendCapabilities {
            shell: true,
            posix_metadata: true,
            create_dir: true,
            rename: true,
            copy: true,
            move_items: true,
            recursive_delete: true,
            chmod: true,
            chown: true,
            elevation: true,
        }
    }

    async fn create_dir(&self, path: &PathBuf, recursive: bool) -> Result<()> {
        self.create_dir_recursive(path, recursive).await
    }

    async fn rename_entry(&self, from: &PathBuf, to: &PathBuf, overwrite: bool) -> Result<()> {
        if from == to {
            return Ok(());
        }
        if self.ops.lstat(&path_for_remote(to)).await.is_ok() {
            if !overwrite {
                anyhow::bail!("Destination already exists: {}", to.display());
            }
            let ctx = OperationContext::new(CancellationToken::new());
            let mut current = 0;
            Box::pin(self.delete_recursive(to, true, &ctx, &mut current)).await?;
        }
        self.ops
            .rename(&path_for_remote(from), &path_for_remote(to))
            .await
            .map_err(anyhow::Error::from)
    }

    async fn delete_entry(
        &self,
        path: &PathBuf,
        recursive: bool,
        ctx: &OperationContext,
    ) -> Result<()> {
        let mut current = 0;
        self.delete_recursive(path, recursive, ctx, &mut current)
            .await
    }

    async fn copy_entry(
        &self,
        src: &PathBuf,
        dest: &PathBuf,
        options: &CopyOptions,
        ctx: &OperationContext,
    ) -> Result<()> {
        if !options.recursive && self.transfer_metadata(src).await?.is_dir {
            anyhow::bail!("Directory copy requires recursive mode: {}", src.display());
        }
        super::transfer::transfer_exact(
            Arc::new(self.clone()),
            src.clone(),
            dest.clone(),
            false,
            options.overwrite,
            ctx.clone(),
        )
        .await
    }

    async fn move_entry(
        &self,
        src: &PathBuf,
        dest: &PathBuf,
        options: &MoveOptions,
        ctx: &OperationContext,
    ) -> Result<()> {
        if src == dest {
            return Ok(());
        }
        super::transfer::transfer_exact(
            Arc::new(self.clone()),
            src.clone(),
            dest.clone(),
            true,
            options.overwrite,
            ctx.clone(),
        )
        .await
    }

    async fn set_mode(
        &self,
        path: &PathBuf,
        mode: u32,
        recursive: bool,
        ctx: &OperationContext,
    ) -> Result<()> {
        let mut current = 0;
        self.set_mode_recursive(path, mode, recursive, ctx, &mut current)
            .await
    }

    async fn set_owner(
        &self,
        path: &PathBuf,
        owner: Option<&str>,
        group: Option<&str>,
        recursive: bool,
        ctx: &OperationContext,
    ) -> Result<()> {
        let uid = match owner {
            Some(value) if !value.trim().is_empty() => {
                Some(self.resolve_remote_id(value, true).await?)
            }
            _ => None,
        };
        let gid = match group {
            Some(value) if !value.trim().is_empty() => {
                Some(self.resolve_remote_id(value, false).await?)
            }
            _ => None,
        };
        if uid.is_none() && gid.is_none() {
            anyhow::bail!("chown requires an owner or group");
        }
        let mut current = 0;
        self.set_owner_recursive(path, uid, gid, recursive, ctx, &mut current)
            .await
    }
}

pub fn build_ssh_watch_command(
    spec: &SshConnectionSpec,
    mode: &str,
    watch_dir: &Path,
    interval_ms: u64,
) -> Result<(Vec<String>, String)> {
    let dir = shell_quote(&path_for_remote(watch_dir));
    let interval = interval_ms.max(100);
    match mode {
        "inotify" => {
            let script = format!(
                "#!/bin/sh\ncommand -v inotifywait >/dev/null 2>&1 || {{ echo 'TMADO_WATCH_ERROR inotifywait not found' >&2; exit 127; }}\nexec inotifywait -m -q -e modify,attrib,create,delete,move --format '%e\t%w%f' -- {}\n",
                dir
            );
            Ok((spec.non_tty_args("sh -s"), script))
        }
        "python" => {
            let remote = format!("python3 - {} {}", dir, interval);
            Ok((
                spec.non_tty_args(&remote),
                python_watch_script().to_string(),
            ))
        }
        "poll" => {
            let script = poll_watch_script(&dir, interval);
            Ok((spec.non_tty_args("sh -s"), script))
        }
        "auto" => {
            let script = auto_watch_script(&dir, interval);
            Ok((spec.non_tty_args("sh -s"), script))
        }
        other => anyhow::bail!("Unsupported SSH watch mode '{}'", other),
    }
}

fn python_watch_script() -> &'static str {
    r#"import os
import sys
import time

root = sys.argv[1]
interval = max(0.1, int(sys.argv[2]) / 1000.0)

def snapshot():
    out = {}
    try:
        with os.scandir(root) as it:
            for e in it:
                try:
                    st = e.stat(follow_symlinks=False)
                    out[e.name] = (st.st_mtime_ns, st.st_size, st.st_mode)
                except OSError:
                    pass
    except OSError as err:
        print("ERR\t" + str(err), flush=True)
        return None
    return out

prev = snapshot()
if prev is None:
    sys.exit(1)
while True:
    time.sleep(interval)
    cur = snapshot()
    if cur is None:
        sys.exit(1)
    for name, meta in cur.items():
        if name not in prev or prev[name][:2] != meta[:2]:
            print("C\t" + name, flush=True)
    for name in prev:
        if name not in cur:
            print("D\t" + name, flush=True)
    prev = cur
"#
}

fn poll_watch_script(dir: &str, interval_ms: u64) -> String {
    let interval = (interval_ms as f64 / 1000.0).max(0.1);
    format!(
        r#"#!/bin/sh
D={dir}
INTERVAL={interval}
if stat -c '%n	%Y	%s' / >/dev/null 2>&1; then
  STAT_FMT='-c'
elif stat -f '%N	%m	%z' / >/dev/null 2>&1; then
  STAT_FMT='-f'
else
  echo 'TMADO_WATCH_ERROR stat not supported' >&2
  exit 127
fi
snapshot() {{
  if [ "$STAT_FMT" = '-c' ]; then
    find "$D" -mindepth 1 -maxdepth 1 -exec stat -c '%n	%Y	%s' {{}} + 2>/dev/null | sort
  else
    find "$D" -mindepth 1 -maxdepth 1 -exec stat -f '%N	%m	%z' {{}} + 2>/dev/null | sort
  fi
}}
prev="$(snapshot)"
while sleep "$INTERVAL"; do
  if [ ! -d "$D" ]; then echo 'ERR	directory gone' >&2; exit 1; fi
  cur="$(snapshot)"
  if [ "$cur" != "$prev" ]; then
    printf '%s\n' "$cur" | while IFS= read -r line; do
      case "$prev" in
        *"$line"*) ;;
        *) [ -n "$line" ] && printf 'C\t%s\n' "${{line%%	*}}" ;;
      esac
    done
    printf '%s\n' "$prev" | while IFS= read -r line; do
      case "$cur" in
        *"$line"*) ;;
        *) [ -n "$line" ] && printf 'D\t%s\n' "${{line%%	*}}" ;;
      esac
    done
    prev="$cur"
  fi
done
"#,
        dir = dir,
        interval = interval
    )
}

fn auto_watch_script(dir: &str, interval_ms: u64) -> String {
    let py = python_watch_script().replace('\'', "'\\''");
    let poll = poll_watch_script(dir, interval_ms);
    let poll_body = poll
        .lines()
        .skip_while(|line| line.starts_with("#!"))
        .collect::<Vec<_>>()
        .join("\n");
    format!(
        r#"#!/bin/sh
D={dir}
if command -v inotifywait >/dev/null 2>&1; then
  exec inotifywait -m -q -e modify,attrib,create,delete,move --format '%e	%w%f' -- "$D"
fi
if command -v python3 >/dev/null 2>&1; then
  exec python3 -c '{py}' "$D" {interval_ms}
fi
{poll_body}
"#,
        dir = dir,
        py = py,
        interval_ms = interval_ms.max(100),
        poll_body = poll_body
    )
}

/// Parse one line emitted by the watch helper. Returns the absolute path
/// (or a path joined with `watch_dir` for relative names).
pub fn parse_watch_line(line: &str, watch_dir: &Path) -> Option<PathBuf> {
    let line = line.trim_end_matches(['\r', '\n']);
    if line.is_empty() || line.starts_with("TMADO_WATCH_ERROR") || line.starts_with("ERR\t") {
        return None;
    }
    let (kind, rest) = line.split_once('\t')?;
    if rest.is_empty() {
        return None;
    }
    if kind == "C" || kind == "D" || kind == "M" {
        let path = PathBuf::from(rest);
        if path.is_absolute() {
            Some(path)
        } else {
            Some(watch_dir.join(path))
        }
    } else {
        // inotifywait: %e is comma-separated event list, %w%f is an absolute path.
        let path = PathBuf::from(rest);
        if path.is_absolute() {
            Some(path)
        } else {
            Some(watch_dir.join(path))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::config::SshConfig;
    use std::collections::HashMap;

    fn mock_streaming_command() -> Command {
        let mut command = Command::new("python3");
        command.args([
            "-u",
            "-c",
            r#"
import struct, sys
r, w = sys.stdin.buffer, sys.stdout.buffer
def packet():
    n = r.read(4)
    if len(n) != 4: return None
    size = struct.unpack('>I', n)[0]
    data = r.read(size)
    return data if len(data) == size else None
def send(data):
    w.write(struct.pack('>I',len(data)) + data); w.flush()
def status(i, code):
    send(bytes([101]) + i + struct.pack('>III',code,0,0))
init = packet()
if init != bytes([1,0,0,0,3]): sys.exit(1)
send(bytes([2,0,0,0,3]))
offset = 0
while True:
    p = packet()
    if p is None: break
    typ, ident = p[0], p[1:5]
    if typ == 3:
        n = struct.unpack('>I',p[5:9])[0]
        flags = struct.unpack('>I',p[9+n:13+n])[0]
        if flags != 0x2a: status(ident,4); continue
        if p[9:9+n] == b'/exists': status(ident,4); continue
        send(bytes([102]) + ident + struct.pack('>I',1) + b'h')
    elif typ == 6:
        n = struct.unpack('>I',p[5:9])[0]
        pos = 9+n
        at = struct.unpack('>Q',p[pos:pos+8])[0]
        count = struct.unpack('>I',p[pos+8:pos+12])[0]
        data = p[pos+12:]
        valid = at == offset and count == len(data) and count <= 32768 and all(x == 7 for x in data)
        if valid: offset += count
        status(ident,0 if valid else 4)
    elif typ == 4:
        status(ident,0 if offset == 100000 else 4)
        break
    else:
        status(ident,4)
"#,
        ]);
        command
    }

    #[tokio::test]
    async fn sftp_transfer_writer_uses_exclusive_open_and_bounded_chunks() -> Result<()> {
        let spec = SshConnectionSpec {
            host: "example".into(),
            user: None,
            port: None,
            extra_args: Vec::new(),
        };
        let mut pool = SftpPool::new(spec, 1, None);
        pool.test_command = Some(Arc::new(mock_streaming_command));
        let mut writer = pool.begin_transfer_write("/dest").await?;
        writer.write_chunk(&vec![7; 100000]).await?;
        writer.finish().await?;
        Ok(())
    }

    #[tokio::test]
    async fn sftp_transfer_writer_propagates_open_and_close_failures() -> Result<()> {
        let spec = SshConnectionSpec {
            host: "example".into(),
            user: None,
            port: None,
            extra_args: Vec::new(),
        };
        let mut pool = SftpPool::new(spec, 1, None);
        pool.test_command = Some(Arc::new(mock_streaming_command));
        assert!(pool.begin_transfer_write("/exists").await.is_err());
        let mut writer = pool.begin_transfer_write("/dest").await?;
        writer.write_chunk(&[7]).await?;
        assert!(writer.finish().await.is_err());
        Ok(())
    }

    fn test_ssh_spec() -> SshConnectionSpec {
        SshConnectionSpec {
            host: "example".into(),
            user: None,
            port: None,
            extra_args: Vec::new(),
        }
    }

    fn mock_transfer_session_command(marker: PathBuf) -> Command {
        let mut command = Command::new("python3");
        command.args([
            "-u",
            "-c",
            r#"
import os, struct, sys, time
marker = sys.argv[1]
def note(line):
    with open(marker, 'a') as f:
        f.write(line + '\n')
def read_str(buf, pos):
    n = struct.unpack('>I', buf[pos:pos+4])[0]
    pos += 4
    return buf[pos:pos+n], pos + n
r, w = sys.stdin.buffer, sys.stdout.buffer
def packet():
    n = r.read(4)
    if len(n) != 4: return None
    size = struct.unpack('>I', n)[0]
    data = r.read(size)
    return data if len(data) == size else None
def send(data):
    w.write(struct.pack('>I', len(data)) + data); w.flush()
def status(i, code):
    send(bytes([101]) + i + struct.pack('>III', code, 0, 0))
note('start:' + str(os.getpid()))
init = packet()
if init != bytes([1, 0, 0, 0, 3]): sys.exit(1)
send(bytes([2, 0, 0, 0, 3]))
open_path = b''
while True:
    p = packet()
    if p is None: break
    typ, ident = p[0], p[1:5]
    pos = 5
    if typ == 3:
        path, pos = read_str(p, pos)
        open_path = path
        note('open:' + path.decode(errors='replace'))
        if path == b'/exists':
            status(ident, 4)
        elif path == b'/hang':
            note('hang-open')
            time.sleep(30)
        else:
            h = b'h'
            send(bytes([102]) + ident + struct.pack('>I', len(h)) + h)
    elif typ == 6:
        h, pos = read_str(p, pos)
        at = struct.unpack('>Q', p[pos:pos+8])[0]
        pos += 8
        data, pos = read_str(p, pos)
        note('write:%d:%d' % (at, len(data)))
        status(ident, 0)
    elif typ == 4:
        if open_path == b'/hangclose':
            note('hang-close')
            time.sleep(30)
        status(ident, 0)
    elif typ == 13:
        path, pos = read_str(p, pos)
        note('remove:' + path.decode(errors='replace'))
        status(ident, 0)
    elif typ == 5:
        h, pos = read_str(p, pos)
        at = struct.unpack('>Q', p[pos:pos+8])[0]
        count = struct.unpack('>I', p[pos+8:pos+12])[0]
        note('read:%d:%d' % (at, count))
        if open_path == b'/hangread':
            note('hang-read')
            time.sleep(30)
        data = bytes([65 + (at % 26)]) * count
        send(bytes([103]) + ident + struct.pack('>I', len(data)) + data)
    else:
        status(ident, 4)
"#,
        ]);
        command.arg(marker);
        command
    }

    fn mock_hanging_connect_command(marker: PathBuf) -> Command {
        let mut command = Command::new("sh");
        command.args([
            "-c",
            &format!("echo $$ > '{}'; exec sleep 30", marker.display()),
        ]);
        command
    }

    async fn wait_for_marker(path: &std::path::Path, needle: &str) -> String {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        loop {
            if let Ok(text) = std::fs::read_to_string(path) {
                if text.contains(needle) {
                    return text;
                }
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "marker {} never contained {needle:?}",
                path.display()
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    fn marker_pid(marker_text: &str) -> i32 {
        marker_text
            .lines()
            .find_map(|line| line.strip_prefix("start:"))
            .or_else(|| marker_text.lines().next())
            .unwrap()
            .trim()
            .parse()
            .unwrap()
    }

    async fn assert_process_exited(pid: i32) {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        loop {
            let alive = unsafe { libc::kill(pid, 0) } == 0;
            if !alive {
                return;
            }
            if tokio::time::Instant::now() >= deadline {
                unsafe {
                    libc::kill(pid, libc::SIGKILL);
                }
                panic!("child process {pid} was not terminated");
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    #[tokio::test]
    async fn ssh_transfer_session_abort_removes_partial_file_and_terminates_connection(
    ) -> Result<()> {
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("marker");
        let mut pool = SftpPool::new(test_ssh_spec(), 1, None);
        let command_marker = marker.clone();
        pool.test_command = Some(Arc::new(move || {
            mock_transfer_session_command(command_marker.clone())
        }));
        let mut session = pool.begin_transfer_session().expect("ssh session");
        let cancel = CancellationToken::new();
        let mut writer = session
            .begin_write(&PathBuf::from("/partial"), 100, &cancel)
            .await?;
        writer.write_chunk(b"abc").await?;
        writer.abort().await;
        let text = wait_for_marker(&marker, "remove:/partial").await;
        assert!(text.contains("open:/partial"));
        assert!(text.contains("write:0:3"));
        let pid = marker_pid(&text);
        assert_process_exited(pid).await;
        session.close().await;
        Ok(())
    }

    #[tokio::test]
    async fn ssh_transfer_session_reuses_writer_connection_and_closes_it_with_session() -> Result<()>
    {
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("marker");
        let mut pool = SftpPool::new(test_ssh_spec(), 1, None);
        let command_marker = marker.clone();
        pool.test_command = Some(Arc::new(move || {
            mock_transfer_session_command(command_marker.clone())
        }));
        let mut session = pool.begin_transfer_session().expect("ssh session");
        let cancel = CancellationToken::new();
        for (path, data) in [("/one", b"111".as_slice()), ("/two", b"2222".as_slice())] {
            let mut writer = session
                .begin_write(&PathBuf::from(path), data.len() as u64, &cancel)
                .await?;
            writer.write_chunk(data).await?;
            writer.finish().await?;
        }
        let text = wait_for_marker(&marker, "open:/two").await;
        assert_eq!(text.matches("start:").count(), 1);
        let pid = marker_pid(&text);
        session.close().await;
        assert_process_exited(pid).await;
        Ok(())
    }

    #[tokio::test]
    async fn ssh_transfer_session_cancels_during_connect_and_terminates_process() -> Result<()> {
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("marker");
        let mut pool = SftpPool::new(test_ssh_spec(), 1, None);
        let command_marker = marker.clone();
        pool.test_command = Some(Arc::new(move || {
            mock_hanging_connect_command(command_marker.clone())
        }));
        let cancel = CancellationToken::new();
        let task_cancel = cancel.clone();
        let task = tokio::spawn(async move {
            let mut session = pool.begin_transfer_session().expect("ssh session");
            session
                .begin_write(&PathBuf::from("/dest"), 1, &task_cancel)
                .await
        });
        let text = wait_for_marker(&marker, "").await;
        let pid: i32 = text.trim().parse().unwrap();
        cancel.cancel();
        let result = tokio::time::timeout(Duration::from_secs(3), task)
            .await
            .expect("cancelled connect did not stop")
            .unwrap();
        assert!(result.is_err());
        assert_process_exited(pid).await;
        Ok(())
    }

    #[tokio::test]
    async fn ssh_transfer_session_cancels_during_open_and_terminates_process() -> Result<()> {
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("marker");
        let mut pool = SftpPool::new(test_ssh_spec(), 1, None);
        let command_marker = marker.clone();
        pool.test_command = Some(Arc::new(move || {
            mock_transfer_session_command(command_marker.clone())
        }));
        let cancel = CancellationToken::new();
        let task_cancel = cancel.clone();
        let task = tokio::spawn(async move {
            let mut session = pool.begin_transfer_session().expect("ssh session");
            session
                .begin_write(&PathBuf::from("/hang"), 1, &task_cancel)
                .await
        });
        let text = wait_for_marker(&marker, "hang-open").await;
        let pid = marker_pid(&text);
        cancel.cancel();
        let result = tokio::time::timeout(Duration::from_secs(3), task)
            .await
            .expect("cancelled open did not stop")
            .unwrap();
        assert!(result.is_err());
        assert_process_exited(pid).await;
        Ok(())
    }

    #[tokio::test]
    async fn ssh_transfer_session_reuses_read_handle_and_closes_on_session_end() -> Result<()> {
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("marker");
        let mut pool = SftpPool::new(test_ssh_spec(), 1, None);
        let command_marker = marker.clone();
        pool.test_command = Some(Arc::new(move || {
            mock_transfer_session_command(command_marker.clone())
        }));
        let mut session = pool.begin_transfer_session().expect("ssh session");
        let cancel = CancellationToken::new();
        let first = session
            .read_range(&PathBuf::from("/file"), 0, 5, &cancel)
            .await?;
        assert_eq!(first, vec![b'A'; 5]);
        let second = session
            .read_range(&PathBuf::from("/file"), 5, 3, &cancel)
            .await?;
        assert_eq!(second, vec![b'F'; 3]);
        let text = wait_for_marker(&marker, "read:5:3").await;
        assert_eq!(text.matches("open:/file").count(), 1);
        assert_eq!(text.matches("read:").count(), 2);
        let pid = marker_pid(&text);
        session.close().await;
        assert_process_exited(pid).await;
        Ok(())
    }

    #[tokio::test]
    async fn ssh_transfer_session_abort_bounds_unresponsive_cleanup() -> Result<()> {
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("marker");
        let mut pool = SftpPool::new(test_ssh_spec(), 1, None);
        let command_marker = marker.clone();
        pool.test_command = Some(Arc::new(move || {
            mock_transfer_session_command(command_marker.clone())
        }));
        let mut session = pool.begin_transfer_session().expect("ssh session");
        let cancel = CancellationToken::new();
        let mut writer = session
            .begin_write(&PathBuf::from("/hangclose"), 4, &cancel)
            .await?;
        writer.write_chunk(b"data").await?;
        let task_marker = marker.clone();
        let abort_task = tokio::spawn(async move {
            let started = tokio::time::Instant::now();
            writer.abort().await;
            started.elapsed()
        });
        let text = wait_for_marker(&task_marker, "hang-close").await;
        let pid = marker_pid(&text);
        let elapsed = tokio::time::timeout(Duration::from_secs(4), abort_task)
            .await
            .expect("abort did not time out unresponsive cleanup")
            .unwrap();
        assert!(elapsed < Duration::from_secs(3));
        assert_process_exited(pid).await;
        session.close().await;
        Ok(())
    }

    #[tokio::test]
    async fn ssh_transfer_session_cancels_during_read_and_resets_connection() -> Result<()> {
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("marker");
        let mut pool = SftpPool::new(test_ssh_spec(), 1, None);
        let command_marker = marker.clone();
        pool.test_command = Some(Arc::new(move || {
            mock_transfer_session_command(command_marker.clone())
        }));
        let cancel = CancellationToken::new();
        let task_cancel = cancel.clone();
        let task = tokio::spawn(async move {
            let mut session = pool.begin_transfer_session().expect("ssh session");
            session
                .read_range(&PathBuf::from("/hangread"), 0, 4, &task_cancel)
                .await
        });
        let text = wait_for_marker(&marker, "hang-read").await;
        let pid = marker_pid(&text);
        cancel.cancel();
        let result = tokio::time::timeout(Duration::from_secs(3), task)
            .await
            .expect("cancelled read did not stop")
            .unwrap();
        assert!(result.is_err());
        assert_process_exited(pid).await;
        Ok(())
    }

    fn mock_auth_command() -> Command {
        let mut command = Command::new("sh");
        command.args([
            "-c",
            r#"dd bs=1 count=9 of=/dev/null 2>/dev/null
stty -echo </dev/tty
printf 'Password: ' >/dev/tty
IFS= read -r answer </dev/tty
[ "$answer" = 'sensitive-value' ] || exit 2
printf 'Code: ' >/dev/tty
IFS= read -r answer </dev/tty
[ "$answer" = '123456' ] || exit 3
printf '\000\000\000\005\002\000\000\000\003'
dd bs=1 count=1 of=/dev/null 2>/dev/null
printf '\000\000\000\051\150\000\000\000\001\000\000\000\001\000\000\000\012/home/test\000\000\000\012/home/test\000\000\000\000'
"#,
        ]);
        command
    }

    async fn auth_event(receiver: &mut mpsc::UnboundedReceiver<SshAuthEvent>) -> SshAuthEvent {
        tokio::time::timeout(Duration::from_secs(5), receiver.recv())
            .await
            .expect("authentication event timed out")
            .expect("authentication channel closed")
    }

    #[tokio::test]
    async fn auth_bridge_forwards_multiple_prompts_and_waits_for_terminal_release() {
        let (broker, mut events) = SshAuthBroker::channel();
        let task = tokio::spawn(SftpClient::connect_command(
            mock_auth_command(),
            "example".to_string(),
            Some(broker),
        ));
        let (id, input, finished) = match auth_event(&mut events).await {
            SshAuthEvent::Started {
                id,
                destination,
                initial_output,
                input,
                finished,
                ..
            } => {
                assert_eq!(destination, "example");
                assert_eq!(initial_output, b"Password: ");
                (id, input, finished)
            }
            _ => panic!("expected authentication start"),
        };
        input.send(b"sensitive-value\n".to_vec()).await.unwrap();
        match auth_event(&mut events).await {
            SshAuthEvent::Output { id: actual, data } => {
                assert_eq!(actual, id);
                assert_eq!(data, b"Code: ");
            }
            _ => panic!("expected second prompt"),
        }
        input.send(b"123456\n".to_vec()).await.unwrap();
        let acknowledge = match auth_event(&mut events).await {
            SshAuthEvent::Finished {
                id: actual,
                acknowledge,
            } => {
                assert_eq!(actual, id);
                acknowledge
            }
            _ => panic!("expected authentication finish"),
        };
        assert!(finished.is_cancelled());
        assert!(!task.is_finished());
        acknowledge.send(()).unwrap();
        let client = tokio::time::timeout(Duration::from_secs(5), task)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        drop(client);
    }

    #[tokio::test]
    async fn auth_bridge_cancellation_is_serialized_until_terminal_release() {
        let (broker, mut events) = SshAuthBroker::channel();
        let first = tokio::spawn(SftpClient::connect_command(
            mock_auth_command(),
            "first".to_string(),
            Some(broker.clone()),
        ));
        let (id, cancel) = match auth_event(&mut events).await {
            SshAuthEvent::Started { id, cancel, .. } => (id, cancel),
            _ => panic!("expected authentication start"),
        };
        let second = tokio::spawn(SftpClient::connect_command(
            mock_auth_command(),
            "second".to_string(),
            Some(broker),
        ));
        cancel.cancel();
        let acknowledgement = match auth_event(&mut events).await {
            SshAuthEvent::Finished {
                id: actual,
                acknowledge,
            } => {
                assert_eq!(actual, id);
                acknowledge
            }
            _ => panic!("expected authentication finish"),
        };
        assert!(
            tokio::time::timeout(Duration::from_millis(100), events.recv())
                .await
                .is_err()
        );
        acknowledgement.send(()).unwrap();
        let failure = first.await.unwrap().err().unwrap().to_string();
        assert!(failure.contains("cancelled"));
        let cancel = match auth_event(&mut events).await {
            SshAuthEvent::Started {
                destination,
                cancel,
                ..
            } => {
                assert_eq!(destination, "second");
                cancel
            }
            _ => panic!("expected second authentication"),
        };
        cancel.cancel();
        match auth_event(&mut events).await {
            SshAuthEvent::Finished { acknowledge, .. } => acknowledge.send(()).unwrap(),
            _ => panic!("expected authentication finish"),
        }
        assert!(second.await.unwrap().is_err());
    }

    #[tokio::test]
    async fn dropped_handshake_keeps_auth_gate_until_ui_acknowledges() {
        let (broker, mut events) = SshAuthBroker::channel();
        let first = tokio::spawn(SftpClient::connect_command(
            mock_auth_command(),
            "first".to_string(),
            Some(broker.clone()),
        ));
        assert!(matches!(
            auth_event(&mut events).await,
            SshAuthEvent::Started { .. }
        ));
        first.abort();
        assert!(first.await.err().unwrap().is_cancelled());
        let acknowledgement = match auth_event(&mut events).await {
            SshAuthEvent::Finished { acknowledge, .. } => acknowledge,
            _ => panic!("expected authentication finish"),
        };
        let second = tokio::spawn(SftpClient::connect_command(
            mock_auth_command(),
            "second".to_string(),
            Some(broker),
        ));
        assert!(
            tokio::time::timeout(Duration::from_millis(100), events.recv())
                .await
                .is_err()
        );
        acknowledgement.send(()).unwrap();
        let cancel = match auth_event(&mut events).await {
            SshAuthEvent::Started { cancel, .. } => cancel,
            _ => panic!("expected second authentication"),
        };
        cancel.cancel();
        match auth_event(&mut events).await {
            SshAuthEvent::Finished { acknowledge, .. } => acknowledge.send(()).unwrap(),
            _ => panic!("expected authentication finish"),
        }
        assert!(second.await.unwrap().is_err());
    }

    #[tokio::test]
    async fn auth_bridge_fails_closed_without_a_ui() {
        let error = SftpClient::connect_command(mock_auth_command(), "example".to_string(), None)
            .await
            .err()
            .unwrap()
            .to_string();
        assert!(error.contains("interactive terminal"));
        assert!(!error.contains("sensitive-value"));
    }

    #[tokio::test]
    async fn auxiliary_ssh_is_detached_from_terminal_and_askpass() {
        let mut command = Command::new("sh");
        isolate_noninteractive_ssh(&mut command);
        command.args([
            "-c",
            r#"test "$SSH_ASKPASS_REQUIRE" = never && test "$SSH_ASKPASS" = /bin/false &&
               ! (: </dev/tty) 2>/dev/null"#,
        ]);
        assert!(command.status().await.unwrap().success());
    }

    #[tokio::test]
    async fn handshake_without_prompt_needs_no_auth_ui() {
        let mut command = Command::new("sh");
        command.args([
            "-c",
            r#"dd bs=1 count=9 of=/dev/null 2>/dev/null
printf '\000\000\000\005\002\000\000\000\003'
cat >/dev/null"#,
        ]);
        let client = tokio::time::timeout(
            Duration::from_secs(5),
            SftpClient::connect_command(command, "example".to_string(), None),
        )
        .await
        .unwrap()
        .unwrap();
        drop(client);
    }

    #[tokio::test]
    async fn missing_terminal_release_acknowledgement_disables_broker() {
        let (broker, mut events) = SshAuthBroker::channel();
        let task = tokio::spawn(SftpClient::connect_command(
            mock_auth_command(),
            "first".to_string(),
            Some(broker.clone()),
        ));
        let input = match auth_event(&mut events).await {
            SshAuthEvent::Started { input, .. } => input,
            _ => panic!("expected authentication start"),
        };
        input.send(b"sensitive-value\n".to_vec()).await.unwrap();
        assert!(matches!(
            auth_event(&mut events).await,
            SshAuthEvent::Output { .. }
        ));
        input.send(b"123456\n".to_vec()).await.unwrap();
        match auth_event(&mut events).await {
            SshAuthEvent::Finished { acknowledge, .. } => drop(acknowledge),
            _ => panic!("expected authentication finish"),
        }
        let error = task.await.unwrap().err().unwrap().to_string();
        assert!(error.contains("did not release"));
        let error =
            SftpClient::connect_command(mock_auth_command(), "second".to_string(), Some(broker))
                .await
                .err()
                .unwrap()
                .to_string();
        assert!(error.contains("unavailable"));
    }

    #[tokio::test]
    async fn auth_output_is_not_embedded_in_transport_errors() {
        let (broker, mut events) = SshAuthBroker::channel();
        let mut command = Command::new("sh");
        command.args([
            "-c",
            r#"dd bs=1 count=9 of=/dev/null 2>/dev/null
printf 'sensitive-output' >/dev/tty
IFS= read -r answer </dev/tty
exit 1"#,
        ]);
        let task = tokio::spawn(SftpClient::connect_command(
            command,
            "example".to_string(),
            Some(broker),
        ));
        let input = match auth_event(&mut events).await {
            SshAuthEvent::Started { input, .. } => input,
            _ => panic!("expected authentication start"),
        };
        input.send(b"\n".to_vec()).await.unwrap();
        loop {
            match auth_event(&mut events).await {
                SshAuthEvent::Finished { acknowledge, .. } => {
                    acknowledge.send(()).unwrap();
                    break;
                }
                SshAuthEvent::Output { .. } => {}
                _ => panic!("unexpected authentication event"),
            }
        }
        let error = task.await.unwrap().err().unwrap().to_string();
        assert!(!error.contains("sensitive-output"));
    }

    #[tokio::test]
    async fn auth_bridge_is_reused_for_pool_slots_and_reconnect() {
        let (broker, mut events) = SshAuthBroker::channel();
        let starts = Arc::new(AtomicUsize::new(0));
        let observed_starts = starts.clone();
        let ui = tokio::spawn(async move {
            let mut inputs = HashMap::new();
            while let Some(event) = events.recv().await {
                match event {
                    SshAuthEvent::Started { id, input, .. } => {
                        observed_starts.fetch_add(1, Ordering::SeqCst);
                        input.send(b"sensitive-value\n".to_vec()).await.unwrap();
                        inputs.insert(id, input);
                    }
                    SshAuthEvent::Output { id, data } => {
                        assert_eq!(data, b"Code: ");
                        inputs
                            .get(&id)
                            .unwrap()
                            .send(b"123456\n".to_vec())
                            .await
                            .unwrap();
                    }
                    SshAuthEvent::Finished { id, acknowledge } => {
                        inputs.remove(&id);
                        acknowledge.send(()).unwrap();
                    }
                }
            }
        });
        let spec = SshConnectionSpec::from_destination(
            parse_ssh_destination("example.com").unwrap(),
            &SshCliOptions::default(),
            &SshConfig::default(),
        )
        .unwrap();
        let mut pool = SftpPool::new(spec, 2, Some(broker));
        pool.test_command = Some(Arc::new(mock_auth_command));
        for _ in 0..3 {
            assert_eq!(pool.realpath(".").await.unwrap(), "/home/test");
        }
        assert_eq!(starts.load(Ordering::SeqCst), 3);
        drop(pool);
        ui.await.unwrap();
    }

    #[test]
    fn test_parse_ssh_destination_and_uri() {
        let d = parse_ssh_destination("alice@example.com:2222").unwrap();
        assert_eq!(d.user.as_deref(), Some("alice"));
        assert_eq!(d.host, "example.com");
        assert_eq!(d.port, Some(2222));
        assert!(parse_ssh_destination("-oProxyCommand=x").is_err());
        assert!(parse_ssh_destination("host:0").is_err());
        let (d, path) = parse_ssh_uri("ssh://alice@example.com:22/a%20b/c").unwrap();
        assert_eq!(d.host, "example.com");
        assert_eq!(path.as_deref(), Some("/a b/c"));
        let (_, path) = parse_ssh_uri("ssh://example.com").unwrap();
        assert!(path.is_none());
        let (_, path) = parse_ssh_uri("ssh://example.com/").unwrap();
        assert_eq!(path.as_deref(), Some("/"));
        let (d, _) = parse_ssh_uri("ssh://[::1]:2200/x").unwrap();
        assert_eq!(d.host, "::1");
        assert_eq!(d.port, Some(2200));
        assert!(parse_ssh_uri("ssh://host/%ZZ").is_err());
    }

    #[test]
    fn test_ssh_option_arguments_and_precedence() {
        let mut config = SshConfig::default();
        config.options = vec!["ProxyJump=bastion".to_string()];
        let cli = SshCliOptions {
            destination: Some("host".to_string()),
            options: vec!["ConnectTimeout=5".to_string()],
            args: vec!["-4".to_string()],
            config_file: Some(PathBuf::from("/tmp/ssh_config")),
            identity_file: Some(PathBuf::from("/tmp/key")),
            jump_host: Some("jump".to_string()),
        };
        let dest = parse_ssh_destination("alice@example.com:2222").unwrap();
        let spec = SshConnectionSpec::from_destination(dest, &cli, &config).unwrap();
        let sftp = spec.sftp_args();
        assert_eq!(&sftp[..2], ["-T", "-p"]);
        assert!(sftp.contains(&"-F".to_string()));
        assert!(sftp.contains(&"/tmp/ssh_config".to_string()));
        assert!(sftp.contains(&"-i".to_string()));
        assert!(sftp.contains(&"/tmp/key".to_string()));
        assert!(sftp.contains(&"-J".to_string()));
        assert!(sftp.contains(&"jump".to_string()));
        assert!(sftp.contains(&"-4".to_string()));
        // CLI option appears before config option and defaults.
        let cli_pos = sftp.iter().position(|a| a == "ConnectTimeout=5").unwrap();
        let cfg_pos = sftp.iter().position(|a| a == "ProxyJump=bastion").unwrap();
        let default_pos = sftp
            .iter()
            .rposition(|a| a.starts_with("ConnectTimeout="))
            .unwrap();
        assert!(cli_pos < cfg_pos && cfg_pos < default_pos);
        assert!(!sftp.iter().any(|a| a.starts_with("BatchMode=")));
        assert!(sftp.contains(&"-s".to_string()));
        assert_eq!(spec.destination(), "alice@example.com");
        assert_eq!(spec.display_destination(), "alice@example.com:2222");
        assert_eq!(spec.scope_id(), "ssh://alice@example.com:2222");

        let batch_cli = SshCliOptions {
            options: vec!["BatchMode=yes".to_string()],
            ..Default::default()
        };
        let batch_spec = SshConnectionSpec::from_destination(
            parse_ssh_destination("example.com").unwrap(),
            &batch_cli,
            &config,
        )
        .unwrap();
        assert_eq!(
            batch_spec
                .sftp_args()
                .iter()
                .filter(|arg| arg.starts_with("BatchMode="))
                .collect::<Vec<_>>(),
            vec!["BatchMode=yes"]
        );
    }

    #[test]
    fn test_ssh_connect_timeout_boundaries() -> Result<()> {
        let dest = parse_ssh_destination("example.com")?;
        let cli = SshCliOptions {
            options: vec!["ConnectTimeout=5".to_string()],
            ..Default::default()
        };
        for (millis, expected) in [
            (0, 1),
            (1, 1),
            (1000, 1),
            (1001, 2),
            (MAX_SSH_CONNECT_TIMEOUT_MS - 1, i32::MAX as u64),
            (MAX_SSH_CONNECT_TIMEOUT_MS, i32::MAX as u64),
        ] {
            let config = SshConfig {
                connect_timeout_ms: millis,
                ..Default::default()
            };
            let spec = SshConnectionSpec::from_destination(dest.clone(), &cli, &config)?;
            let override_pos = spec
                .extra_args
                .iter()
                .position(|v| v == "ConnectTimeout=5")
                .expect("CLI timeout missing");
            let expected_option = format!("ConnectTimeout={expected}");
            let default_pos = spec
                .extra_args
                .iter()
                .rposition(|v| v == &expected_option)
                .expect("default timeout missing");
            assert!(override_pos < default_pos, "timeout {millis}");
        }
        for millis in [MAX_SSH_CONNECT_TIMEOUT_MS + 1, u64::MAX] {
            let config = SshConfig {
                connect_timeout_ms: millis,
                ..Default::default()
            };
            let error = SshConnectionSpec::from_destination(dest.clone(), &cli, &config)
                .expect_err("out-of-range timeout must be rejected");
            assert!(error.to_string().contains("connect_timeout_ms"));
        }
        Ok(())
    }

    #[test]
    fn test_ssh_option_validation_and_shell_quoting() {
        assert!(validate_ssh_option("ProxyJump=bastion").is_ok());
        assert!(validate_ssh_option("ProxyJump").is_err());
        assert!(validate_ssh_option("1Bad=value").is_err());
        assert!(validate_ssh_option("Bad key=value").is_err());
        assert!(validate_ssh_option("Key=a\nb").is_err());
        assert!(validate_ssh_raw_arg("-4").is_ok());
        assert!(validate_ssh_raw_arg("-i/tmp/key").is_ok());
        assert!(validate_ssh_raw_arg("-i").is_err());
        assert!(validate_ssh_raw_arg("host").is_err());
        assert!(validate_ssh_raw_arg("--").is_err());
        assert_eq!(shell_quote("plain"), "'plain'");
        assert_eq!(shell_quote("a'b"), "'a'\\''b'");
        let cmd = remote_command_in_dir(Path::new("/tmp/a b"), "echo hi");
        assert_eq!(cmd, "cd -- '/tmp/a b' && echo hi");
        let cwd = Path::new("/srv");
        let editor = remote_editor_command(cwd, Some("vim -f"), Path::new("/srv/a b"));
        assert_eq!(editor, "cd -- '/srv' && vim -f '/srv/a b'");
        assert_eq!(
            sudo_wrap_command("echo a'b"),
            "sudo -- sh -c 'echo a'\\''b'"
        );
    }

    #[test]
    fn test_shell_quote_blocks_command_injection() {
        let quoted = shell_quote("x'; touch /tmp/pwn; echo '");
        assert!(!quoted.contains("; touch unquoted"));
        assert_eq!(quoted, "'x'\\''; touch /tmp/pwn; echo '\\'''");
    }

    #[test]
    fn test_watch_line_parsing_and_scripts() {
        assert_eq!(
            parse_watch_line("C\tfile.txt", Path::new("/srv")),
            Some(PathBuf::from("/srv/file.txt"))
        );
        assert_eq!(
            parse_watch_line("MODIFY\t/srv/a b.txt", Path::new("/srv")),
            Some(PathBuf::from("/srv/a b.txt"))
        );
        assert!(parse_watch_line("ERR\tdir gone", Path::new("/srv")).is_none());
        assert!(parse_watch_line("TMADO_WATCH_ERROR x", Path::new("/srv")).is_none());
        let config = SshConfig {
            watch_mode: "auto".to_string(),
            ..SshConfig::default()
        };
        let dest = parse_ssh_destination("host").unwrap();
        let spec =
            SshConnectionSpec::from_destination(dest, &SshCliOptions::default(), &config).unwrap();
        let (args, script) =
            build_ssh_watch_command(&spec, "auto", Path::new("/srv/x"), 1000).unwrap();
        assert!(args.contains(&"-T".to_string()));
        assert!(args.contains(&"sh -s".to_string()));
        assert!(script.contains("inotifywait"));
        assert!(script.contains("python3"));
    }

    struct MockSftp {
        files: Arc<Mutex<HashMap<String, (Vec<u8>, Option<u32>)>>>,
        dirs: Arc<Mutex<HashMap<String, Vec<String>>>>,
        symlinks: Arc<Mutex<HashMap<String, String>>>,
    }

    impl MockSftp {
        fn new() -> Self {
            Self {
                files: Arc::new(Mutex::new(HashMap::new())),
                dirs: Arc::new(Mutex::new(HashMap::new())),
                symlinks: Arc::new(Mutex::new(HashMap::new())),
            }
        }
    }

    struct MockTransferWriter {
        files: Arc<Mutex<HashMap<String, (Vec<u8>, Option<u32>)>>>,
        path: String,
    }

    #[async_trait]
    impl TransferWriteSession for MockTransferWriter {
        async fn write_chunk(&mut self, data: &[u8]) -> Result<()> {
            self.files
                .lock()
                .unwrap()
                .get_mut(&self.path)
                .unwrap()
                .0
                .extend_from_slice(data);
            Ok(())
        }
        async fn finish(&mut self) -> Result<()> {
            Ok(())
        }
        async fn abort(&mut self) {}
    }

    fn attrs_for_file(len: usize) -> SftpAttrs {
        SftpAttrs {
            size: Some(len as u64),
            permissions: Some(0o100644),
            atime: Some(1_700_000_000),
            mtime: Some(1_700_000_000),
            uid: Some(0),
            gid: Some(0),
        }
    }

    fn attrs_for_dir() -> SftpAttrs {
        SftpAttrs {
            size: Some(0),
            permissions: Some(0o040755),
            atime: Some(1_700_000_000),
            mtime: Some(1_700_000_000),
            uid: Some(0),
            gid: Some(0),
        }
    }

    #[async_trait]
    impl RemoteSftp for MockSftp {
        fn supports_transfer_write(&self) -> bool {
            true
        }
        async fn begin_transfer_write(&self, path: &str) -> Result<Box<dyn TransferWriteSession>> {
            anyhow::ensure!(
                !self.files.lock().unwrap().contains_key(path)
                    && !self.dirs.lock().unwrap().contains_key(path)
                    && !self.symlinks.lock().unwrap().contains_key(path),
                "already exists"
            );
            self.files
                .lock()
                .unwrap()
                .insert(path.to_owned(), (Vec::new(), None));
            if let Some((parent, name)) = path.rsplit_once('/') {
                if let Some(children) = self.dirs.lock().unwrap().get_mut(parent) {
                    children.push(name.to_owned());
                }
            }
            Ok(Box::new(MockTransferWriter {
                files: self.files.clone(),
                path: path.to_owned(),
            }))
        }
        async fn begin_transfer_overwrite(
            &self,
            path: &str,
        ) -> Result<Box<dyn TransferWriteSession>> {
            anyhow::ensure!(
                !self.dirs.lock().unwrap().contains_key(path)
                    && !self.symlinks.lock().unwrap().contains_key(path),
                "destination is not a regular file"
            );
            let mut files = self.files.lock().unwrap();
            let entry = files
                .get_mut(path)
                .ok_or_else(|| anyhow::anyhow!("destination does not exist"))?;
            entry.0.clear();
            drop(files);
            Ok(Box::new(MockTransferWriter {
                files: self.files.clone(),
                path: path.to_owned(),
            }))
        }
        async fn realpath(&self, _path: &str) -> std::result::Result<String, SftpError> {
            Ok("/home/test".to_string())
        }
        async fn list_dir(&self, path: &str) -> std::result::Result<Vec<SftpDirEntry>, SftpError> {
            let dirs = self.dirs.lock().unwrap();
            let mut out = Vec::new();
            if let Some(names) = dirs.get(path) {
                for name in names {
                    if let Some((data, _)) = self.files.lock().unwrap().get(&format!(
                        "{}/{}",
                        path.trim_end_matches('/'),
                        name
                    )) {
                        out.push(SftpDirEntry {
                            name: name.clone(),
                            attrs: attrs_for_file(data.len()),
                        });
                    } else if dirs.contains_key(&format!("{}/{}", path.trim_end_matches('/'), name))
                    {
                        out.push(SftpDirEntry {
                            name: name.clone(),
                            attrs: attrs_for_dir(),
                        });
                    } else if self.symlinks.lock().unwrap().contains_key(&format!(
                        "{}/{}",
                        path.trim_end_matches('/'),
                        name
                    )) {
                        let mut attrs = attrs_for_file(7);
                        attrs.permissions = Some(0o120777);
                        out.push(SftpDirEntry {
                            name: name.clone(),
                            attrs,
                        });
                    }
                }
            } else {
                return Err(SftpError::Status {
                    code: 2,
                    message: "No such file".to_string(),
                });
            }
            out.push(SftpDirEntry {
                name: ".".to_string(),
                attrs: attrs_for_dir(),
            });
            out.push(SftpDirEntry {
                name: "..".to_string(),
                attrs: attrs_for_dir(),
            });
            Ok(out)
        }
        async fn lstat(&self, path: &str) -> std::result::Result<SftpAttrs, SftpError> {
            if let Some((data, permissions)) = self.files.lock().unwrap().get(path) {
                let mut attrs = attrs_for_file(data.len());
                if let Some(permissions) = permissions {
                    attrs.permissions = Some(*permissions);
                }
                return Ok(attrs);
            }
            if self.dirs.lock().unwrap().contains_key(path) {
                return Ok(attrs_for_dir());
            }
            if self.symlinks.lock().unwrap().contains_key(path) {
                let mut attrs = attrs_for_file(7);
                attrs.permissions = Some(0o120777);
                return Ok(attrs);
            }
            Err(SftpError::Status {
                code: 2,
                message: "No such file".to_string(),
            })
        }
        async fn stat(&self, path: &str) -> std::result::Result<SftpAttrs, SftpError> {
            let path = if let Some(target) = self.symlinks.lock().unwrap().get(path).cloned() {
                target
            } else {
                path.to_string()
            };
            self.lstat(&path).await
        }
        async fn read_file(&self, path: &str) -> std::result::Result<Vec<u8>, SftpError> {
            self.files
                .lock()
                .unwrap()
                .get(path)
                .map(|(d, _)| d.clone())
                .ok_or_else(|| SftpError::Status {
                    code: 2,
                    message: "No such file".to_string(),
                })
        }
        async fn read_range(
            &self,
            path: &str,
            offset: u64,
            length: u64,
        ) -> std::result::Result<Vec<u8>, SftpError> {
            let data = self.read_file(path).await?;
            let start = offset as usize;
            if start >= data.len() {
                return Ok(Vec::new());
            }
            let end = (start + length as usize).min(data.len());
            Ok(data[start..end].to_vec())
        }
        async fn write_file(&self, path: &str, data: &[u8]) -> std::result::Result<(), SftpError> {
            self.files
                .lock()
                .unwrap()
                .insert(path.to_string(), (data.to_vec(), None));
            if let Some((parent, name)) = path.rsplit_once('/') {
                if let Some(children) = self.dirs.lock().unwrap().get_mut(parent) {
                    if !children.iter().any(|n| n == name) {
                        children.push(name.to_string());
                    }
                }
            }
            Ok(())
        }
        async fn remove_file(&self, path: &str) -> std::result::Result<(), SftpError> {
            let removed = { self.files.lock().unwrap().remove(path) };
            if removed.is_none() {
                return Err(SftpError::Status {
                    code: 2,
                    message: "No such file".to_string(),
                });
            }
            if let Some((parent, name)) = path.rsplit_once('/') {
                if let Some(children) = self.dirs.lock().unwrap().get_mut(parent) {
                    children.retain(|n| n != name);
                }
            }
            Ok(())
        }
        async fn mkdir(&self, path: &str) -> std::result::Result<(), SftpError> {
            let mut dirs = self.dirs.lock().unwrap();
            if dirs.contains_key(path) || self.files.lock().unwrap().contains_key(path) {
                return Err(SftpError::Status {
                    code: 4,
                    message: "Already exists".to_string(),
                });
            }
            dirs.insert(path.to_string(), Vec::new());
            if let Some((parent, name)) = path.rsplit_once('/') {
                if let Some(children) = dirs.get_mut(parent) {
                    children.push(name.to_string());
                }
            }
            Ok(())
        }
        async fn rmdir(&self, path: &str) -> std::result::Result<(), SftpError> {
            let mut dirs = self.dirs.lock().unwrap();
            match dirs.get(path) {
                Some(children) if children.is_empty() => {
                    dirs.remove(path);
                }
                Some(_) => {
                    return Err(SftpError::Status {
                        code: 4,
                        message: "Directory not empty".to_string(),
                    })
                }
                None => {
                    return Err(SftpError::Status {
                        code: 2,
                        message: "No such directory".to_string(),
                    })
                }
            }
            if let Some((parent, name)) = path.rsplit_once('/') {
                if let Some(children) = dirs.get_mut(parent) {
                    children.retain(|n| n != name);
                }
            }
            Ok(())
        }
        async fn rename(&self, from: &str, to: &str) -> std::result::Result<(), SftpError> {
            let removed_file = { self.files.lock().unwrap().remove(from) };
            if let Some(entry) = removed_file {
                self.files.lock().unwrap().insert(to.to_string(), entry);
                if let (Some((from_parent, from_name)), Some((to_parent, to_name))) =
                    (from.rsplit_once('/'), to.rsplit_once('/'))
                {
                    let mut dirs = self.dirs.lock().unwrap();
                    if let Some(children) = dirs.get_mut(from_parent) {
                        children.retain(|n| n != from_name);
                    }
                    if let Some(children) = dirs.get_mut(to_parent) {
                        children.push(to_name.to_string());
                    }
                }
                return Ok(());
            }
            let mut dirs = self.dirs.lock().unwrap();
            if let Some(children) = dirs.remove(from) {
                dirs.insert(to.to_string(), children);
                return Ok(());
            }
            Err(SftpError::Status {
                code: 2,
                message: "No such file".to_string(),
            })
        }
        async fn set_stat(
            &self,
            path: &str,
            attrs: &SftpAttrs,
        ) -> std::result::Result<(), SftpError> {
            let files = self.files.lock().unwrap();
            if let Some((data, _)) = files.get(path) {
                let data = data.clone();
                let existing = files.get(path).and_then(|(_, p)| *p);
                drop(files);
                let permissions = attrs.permissions.or(existing);
                self.files
                    .lock()
                    .unwrap()
                    .insert(path.to_string(), (data, permissions));
                return Ok(());
            }
            if self.dirs.lock().unwrap().contains_key(path) {
                return Ok(());
            }
            Err(SftpError::Status {
                code: 2,
                message: "No such file".to_string(),
            })
        }
        async fn hash_file(&self, path: &str) -> std::result::Result<String, SftpError> {
            let data = self.read_file(path).await?;
            Ok(blake3::hash(&data).to_string())
        }
        async fn read_link(&self, path: &str) -> std::result::Result<String, SftpError> {
            self.symlinks
                .lock()
                .unwrap()
                .get(path)
                .cloned()
                .ok_or_else(|| SftpError::Status {
                    code: 2,
                    message: "No such file".to_string(),
                })
        }
    }

    #[tokio::test]
    async fn test_ssh_backend_mapping_with_mock_sftp() -> Result<()> {
        let mock = Arc::new(MockSftp::new());
        mock.files
            .lock()
            .unwrap()
            .insert("/home/test/a.txt".to_string(), (b"hello".to_vec(), None));
        mock.files.lock().unwrap().insert(
            "/home/test/link_target".to_string(),
            (b"0123456789".to_vec(), None),
        );
        mock.dirs.lock().unwrap().insert(
            "/home/test".to_string(),
            vec!["a.txt".to_string(), "sub".to_string(), "link".to_string()],
        );
        mock.dirs
            .lock()
            .unwrap()
            .insert("/home/test/sub".to_string(), vec![]);
        mock.symlinks.lock().unwrap().insert(
            "/home/test/link".to_string(),
            "/home/test/link_target".to_string(),
        );
        let config = SshConfig::default();
        let dest = parse_ssh_destination("host").unwrap();
        let spec =
            SshConnectionSpec::from_destination(dest, &SshCliOptions::default(), &config).unwrap();
        let backend = SshBackend::with_ops(spec, mock.clone(), 1024 * 1024);
        assert_eq!(backend.preview_policy(), PreviewPolicy::Remote);
        assert!(!backend.supports_local_watch());
        assert_eq!(backend.scope_id(), "ssh://@host:22");

        let entries = backend.list_directory(&PathBuf::from("/home/test")).await?;
        assert_eq!(entries.len(), 3);
        assert!(entries.iter().all(|e| e.path != Path::new("/home/test/.")));
        let sub = entries.iter().find(|e| e.path.ends_with("sub")).unwrap();
        assert!(sub.is_dir);
        assert_eq!(sub.size, 0);
        let link = entries.iter().find(|e| e.path.ends_with("link")).unwrap();
        assert!(link.is_symlink);
        assert!(!link.is_dir);
        assert_eq!(link.size, 10);

        let meta = backend
            .get_metadata(&PathBuf::from("/home/test/a.txt"))
            .await?;
        assert_eq!(meta.size, 5);
        assert!(!meta.is_dir);
        assert!(meta.modified.is_some());

        let range = backend
            .read_range(&PathBuf::from("/home/test/a.txt"), 1, 3)
            .await?;
        assert_eq!(range, b"ell");
        backend
            .write_file(&PathBuf::from("/home/test/new.txt"), b"new")
            .await?;
        assert_eq!(
            backend
                .read_file(&PathBuf::from("/home/test/new.txt"))
                .await?,
            b"new"
        );
        assert_eq!(
            backend
                .calculate_hash(&PathBuf::from("/home/test/new.txt"))
                .await?,
            blake3::hash(b"new").to_string()
        );
        backend
            .delete_file(&PathBuf::from("/home/test/new.txt"))
            .await?;
        assert!(backend
            .read_file(&PathBuf::from("/home/test/new.txt"))
            .await
            .is_err());
        assert_eq!(backend.max_search_file_bytes(), Some(1024 * 1024));
        Ok(())
    }

    #[test]
    fn test_parse_getent_and_file_info_mapping() {
        assert_eq!(
            parse_getent_name("alice:x:1000:1000:Alice:/home/alice:/bin/bash\n"),
            Some("alice".to_string())
        );
        assert_eq!(
            parse_getent_name("staff:x:100:\n"),
            Some("staff".to_string())
        );
        assert_eq!(parse_getent_name(""), None);
        assert_eq!(parse_getent_name(":x:0:\n"), None);
    }

    #[tokio::test]
    async fn test_ssh_file_info_mapping_from_mock_sftp() -> Result<()> {
        let mock = Arc::new(MockSftp::new());
        mock.files
            .lock()
            .unwrap()
            .insert("/home/test/a.txt".to_string(), (b"hello".to_vec(), None));
        mock.symlinks.lock().unwrap().insert(
            "/home/test/link".to_string(),
            "/home/test/a.txt".to_string(),
        );
        let config = SshConfig::default();
        let dest = parse_ssh_destination("host").unwrap();
        let spec = SshConnectionSpec::from_destination(dest, &SshCliOptions::default(), &config)?;
        let backend = SshBackend::with_ops(spec, mock, 1024 * 1024);
        let info = backend
            .get_file_info(&PathBuf::from("/home/test/a.txt"))
            .await?;
        assert_eq!(info.kind, FileKind::File);
        assert_eq!(info.size, Some(5));
        assert_eq!(info.mode, Some(0o100644));
        assert_eq!(info.uid, Some(0));
        assert_eq!(info.gid, Some(0));
        assert!(info.modified.is_some());
        assert!(info.accessed.is_some());
        assert!(info.changed.is_none());
        let link = backend
            .get_file_info(&PathBuf::from("/home/test/link"))
            .await?;
        assert_eq!(link.kind, FileKind::Symlink);
        assert_eq!(link.symlink_target, Some(PathBuf::from("/home/test/a.txt")));
        Ok(())
    }

    #[test]
    fn test_sftp_response_attribute_parsing() {
        // STATUS OK packet
        let mut p = vec![FXP_STATUS];
        put_u32(&mut p, 7);
        put_u32(&mut p, FX_OK);
        put_string(&mut p, b"ok");
        put_string(&mut p, b"en");
        let res = parse_sftp_packet(&p).unwrap();
        assert!(matches!(res, SftpResult::Status));

        // ATTRS packet with size, permissions, mtime
        let mut p = vec![FXP_ATTRS];
        put_u32(&mut p, 8);
        put_u32(&mut p, ATTR_SIZE | ATTR_PERMISSIONS | ATTR_ACMODTIME);
        put_u64(&mut p, 123);
        put_u32(&mut p, 0o100644);
        put_u32(&mut p, 1000);
        put_u32(&mut p, 2000);
        match parse_sftp_packet(&p).unwrap() {
            SftpResult::Attrs(a) => {
                assert_eq!(a.size, Some(123));
                assert_eq!(a.permissions, Some(0o100644));
                assert_eq!(a.mtime, Some(2000));
            }
            _ => panic!("expected attrs"),
        }

        // NAME packet with dot entries
        let mut p = vec![FXP_NAME];
        put_u32(&mut p, 9);
        put_u32(&mut p, 1);
        put_string(&mut p, b"a.txt");
        put_string(&mut p, b"-rw-r--r-- 1 0 0 5 Jan 1 a.txt");
        put_u32(&mut p, ATTR_SIZE | ATTR_PERMISSIONS);
        put_u64(&mut p, 5);
        put_u32(&mut p, 0o100644);
        match parse_sftp_packet(&p).unwrap() {
            SftpResult::Entries(e) => {
                assert_eq!(e.len(), 1);
                assert_eq!(e[0].name, "a.txt");
                assert_eq!(e[0].attrs.size, Some(5));
            }
            _ => panic!("expected entries"),
        }
    }
    #[tokio::test]
    async fn test_ssh_backend_high_level_operations_with_mock_sftp() -> Result<()> {
        let mock = Arc::new(MockSftp::new());
        mock.dirs.lock().unwrap().insert(
            "/home/test".to_string(),
            vec!["a.txt".to_string(), "dir".to_string()],
        );
        mock.dirs
            .lock()
            .unwrap()
            .insert("/home/test/dir".to_string(), vec!["b.txt".to_string()]);
        mock.files
            .lock()
            .unwrap()
            .insert("/home/test/a.txt".to_string(), (b"hello".to_vec(), None));
        mock.files.lock().unwrap().insert(
            "/home/test/dir/b.txt".to_string(),
            (b"world".to_vec(), None),
        );
        let config = SshConfig::default();
        let dest = parse_ssh_destination("host").unwrap();
        let spec = SshConnectionSpec::from_destination(dest, &SshCliOptions::default(), &config)?;
        let backend = SshBackend::with_ops(spec, mock.clone(), 1024 * 1024);
        let caps = backend.capabilities();
        assert!(caps.shell && caps.create_dir && caps.copy && caps.move_items && caps.rename);
        assert!(caps.chmod && caps.chown && caps.elevation);
        assert_eq!(backend.kind(), BackendKind::Ssh);
        let ctx = OperationContext::new(CancellationToken::new());

        // mkdir recursive creates missing parents.
        backend
            .create_dir(&PathBuf::from("/home/test/new/child"), true)
            .await?;
        assert!(mock
            .dirs
            .lock()
            .unwrap()
            .contains_key("/home/test/new/child"));

        // copy file and directory, reject overwrite when false.
        backend
            .copy_entry(
                &PathBuf::from("/home/test/a.txt"),
                &PathBuf::from("/home/test/copy.txt"),
                &CopyOptions {
                    overwrite: false,
                    recursive: true,
                },
                &ctx,
            )
            .await?;
        assert_eq!(
            mock.files
                .lock()
                .unwrap()
                .get("/home/test/copy.txt")
                .unwrap()
                .0,
            b"hello".to_vec()
        );
        assert!(backend
            .copy_entry(
                &PathBuf::from("/home/test/a.txt"),
                &PathBuf::from("/home/test/copy.txt"),
                &CopyOptions {
                    overwrite: false,
                    recursive: true
                },
                &ctx,
            )
            .await
            .is_err());
        // Plain-path legacy overwrite updates an existing regular file.
        mock.files
            .lock()
            .unwrap()
            .insert("/home/test/copy.txt".to_string(), (b"old".to_vec(), None));
        backend
            .copy_entry(
                &PathBuf::from("/home/test/a.txt"),
                &PathBuf::from("/home/test/copy.txt"),
                &CopyOptions {
                    overwrite: true,
                    recursive: true,
                },
                &ctx,
            )
            .await?;
        assert_eq!(
            mock.files.lock().unwrap()["/home/test/copy.txt"].0,
            b"hello".to_vec()
        );
        backend
            .copy_entry(
                &PathBuf::from("/home/test/dir"),
                &PathBuf::from("/home/test/dir_copy"),
                &CopyOptions {
                    overwrite: false,
                    recursive: true,
                },
                &ctx,
            )
            .await?;
        assert!(mock
            .dirs
            .lock()
            .unwrap()
            .contains_key("/home/test/dir_copy"));
        assert!(mock
            .files
            .lock()
            .unwrap()
            .contains_key("/home/test/dir_copy/b.txt"));

        // rename and move.
        backend
            .rename_entry(
                &PathBuf::from("/home/test/copy.txt"),
                &PathBuf::from("/home/test/renamed.txt"),
                false,
            )
            .await?;
        assert!(mock
            .files
            .lock()
            .unwrap()
            .contains_key("/home/test/renamed.txt"));
        backend
            .move_entry(
                &PathBuf::from("/home/test/renamed.txt"),
                &PathBuf::from("/home/test/moved.txt"),
                &MoveOptions { overwrite: false },
                &ctx,
            )
            .await?;
        assert!(mock
            .files
            .lock()
            .unwrap()
            .contains_key("/home/test/moved.txt"));

        // chmod and chown update attributes.
        backend
            .set_mode(&PathBuf::from("/home/test/moved.txt"), 0o600, false, &ctx)
            .await?;
        assert_eq!(
            mock.lstat("/home/test/moved.txt")
                .await
                .unwrap()
                .permissions
                .unwrap()
                & 0o777,
            0o600
        );
        backend
            .set_owner(
                &PathBuf::from("/home/test/moved.txt"),
                Some("1000"),
                Some("1001"),
                false,
                &ctx,
            )
            .await?;

        // delete file, non-recursive dir rejection, recursive dir delete.
        backend
            .delete_entry(&PathBuf::from("/home/test/moved.txt"), false, &ctx)
            .await?;
        assert!(!mock
            .files
            .lock()
            .unwrap()
            .contains_key("/home/test/moved.txt"));
        assert!(backend
            .delete_entry(&PathBuf::from("/home/test/dir_copy"), false, &ctx)
            .await
            .is_err());
        backend
            .delete_entry(&PathBuf::from("/home/test/dir_copy"), true, &ctx)
            .await?;
        assert!(!mock
            .dirs
            .lock()
            .unwrap()
            .contains_key("/home/test/dir_copy"));
        Ok(())
    }

    #[tokio::test]
    async fn ssh_native_copy_and_move_reject_destination_symlink() -> Result<()> {
        let mock = Arc::new(MockSftp::new());
        mock.dirs.lock().unwrap().insert(
            "/home/test".to_string(),
            vec!["source".to_string(), "link".to_string()],
        );
        mock.files
            .lock()
            .unwrap()
            .insert("/home/test/source".to_string(), (b"source".to_vec(), None));
        mock.files
            .lock()
            .unwrap()
            .insert("/home/test/victim".to_string(), (b"victim".to_vec(), None));
        mock.files.lock().unwrap().insert(
            "/home/test/overwrite.txt".to_string(),
            (b"old".to_vec(), None),
        );
        mock.symlinks.lock().unwrap().insert(
            "/home/test/link".to_string(),
            "/home/test/victim".to_string(),
        );
        let config = SshConfig::default();
        let dest = parse_ssh_destination("host").unwrap();
        let spec = SshConnectionSpec::from_destination(dest, &SshCliOptions::default(), &config)?;
        let backend = SshBackend::with_ops(spec, mock.clone(), 1024 * 1024);
        let ctx = OperationContext::new(CancellationToken::new());
        let source = PathBuf::from("/home/test/source");
        let link = PathBuf::from("/home/test/link");
        assert!(backend
            .copy_entry(
                &source,
                &link,
                &CopyOptions {
                    overwrite: true,
                    recursive: true
                },
                &ctx
            )
            .await
            .is_err());
        assert!(backend
            .move_entry(&source, &link, &MoveOptions { overwrite: true }, &ctx)
            .await
            .is_err());
        assert!(mock
            .symlinks
            .lock()
            .unwrap()
            .contains_key("/home/test/link"));
        assert_eq!(mock.files.lock().unwrap()["/home/test/victim"].0, b"victim");
        assert!(mock.files.lock().unwrap().contains_key("/home/test/source"));

        // Overwriting a regular destination is available on the trusted
        // directory constraint; abort keeps partial overwritten contents.
        let overwrite = PathBuf::from("/home/test/overwrite.txt");
        let target = backend
            .prepare_transfer_overwrite(&overwrite)
            .await?
            .expect("regular overwrite target");
        let mut writer = target.begin().await?;
        writer.write_chunk(b"partial").await?;
        writer.abort().await;
        assert_eq!(
            mock.files.lock().unwrap()[&"/home/test/overwrite.txt".to_string()].0,
            b"partial".to_vec()
        );
        Ok(())
    }
}
